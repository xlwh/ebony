//! 一层前缀命名空间（M4，DD-109）。
//!
//! # 为什么"只是一层前缀"
//!
//! 独立 namespace 概念要付出三种代价：每个 namespace 一套 manifest/WAL、
//! 跨 namespace 事务、后台线程按 namespace 调度。业务真正需要的是
//! "**同名 key 不互相踩** + 能整体删掉"，这用一层 key 前缀就能做到，而且
//! 写路径、读路径、compaction、TTL、备份**全部零改动**。
//!
//! ```text
//! 数据 key：  [0x01][name_len][name][user_key]
//! 元数据 key：\x00ebony/ns/<name>   （存在 = 命名空间已创建）
//! ```
//!
//! 首字节 `0x00`/`0x01` 是保留前缀：公开写接口拒绝用户 key 以它们开头
//! （[`crate::db::RESERVED_KEY_BYTES`]），内部写走 `*_internal` 入口。
//!
//! # 边界（诚实声明）
//!
//! - **只有一层**：`a/b` 是名字里带斜杠，不是嵌套命名空间；
//! - 不隔离 TTL / 压缩策略 / 配额，它们仍是库级参数；
//! - `drop` 是物理删除（DD-096）：不可回滚、不产生墓碑，也不受快照影响
//!   （活着的游标可能看到已删数据，这是 drop 的既有语义）。

use crate::db::{now_unix_ms, DropOutcome, Error, KeyValue, DB, NS_META_PREFIX};

/// 命名空间数据 key 的首字节。
pub const NS_DATA_BYTE: u8 = 0x01;

/// 命名空间名的长度上限（前缀里的长度只占 1 字节）。
pub const NS_NAME_MAX: usize = 255;

fn validate_name(name: &[u8]) -> Result<(), Error> {
    if name.is_empty() {
        return Err(Error::InvalidOptions("命名空间名不能为空".into()));
    }
    if name.len() > NS_NAME_MAX {
        return Err(Error::InvalidOptions(format!(
            "命名空间名过长（{} > {NS_NAME_MAX}）",
            name.len()
        )));
    }
    Ok(())
}

/// 命名空间元数据 key：`\x00ebony/ns/<name>`。
pub(crate) fn meta_key(name: &[u8]) -> Result<Vec<u8>, Error> {
    validate_name(name)?;
    let mut k = Vec::with_capacity(NS_META_PREFIX.len() + name.len());
    k.extend_from_slice(NS_META_PREFIX);
    k.extend_from_slice(name);
    Ok(k)
}

/// 命名空间数据前缀：`[0x01][len][name]`。
pub(crate) fn data_prefix(name: &[u8]) -> Result<Vec<u8>, Error> {
    validate_name(name)?;
    let mut p = Vec::with_capacity(2 + name.len());
    p.push(NS_DATA_BYTE);
    p.push(name.len() as u8);
    p.extend_from_slice(name);
    Ok(p)
}

/// `prefix` 的排他上界：把最后一个非 `0xFF` 字节 +1 后截断。
///
/// 用于把"前缀扫描"表达成普通区间扫描（[`DB::scan_range`] 的 `hi` 不含）。
pub(crate) fn prefix_upper(prefix: &[u8]) -> Option<Vec<u8>> {
    let mut p = prefix.to_vec();
    while let Some(last) = p.pop() {
        if last != 0xFF {
            p.push(last + 1);
            return Some(p);
        }
    }
    None
}

/// 一个命名空间的薄视图（生命周期绑定在 [`DB`] 上）。
///
/// 所有方法都直接落到普通读写路径，没有额外的缓存或句柄。
pub struct Namespace<'a> {
    db: &'a DB,
    name: Vec<u8>,
    prefix: Vec<u8>,
}

impl<'a> Namespace<'a> {
    /// 打开（不存在则创建）。创建时写一条元数据 key，便于 `list_namespaces`
    /// 与 `exists` 在不扫数据的情况下回答。
    pub(crate) fn open(db: &'a DB, name: &[u8]) -> Result<Self, Error> {
        let prefix = data_prefix(name)?;
        let ns = Namespace {
            db,
            name: name.to_vec(),
            prefix,
        };
        if !ns.exists()? {
            let meta = meta_key(name)?;
            let value = format!("{{\"created_at\":{}}}", now_unix_ms());
            db.put_internal(&meta, value.as_bytes())?;
        }
        Ok(ns)
    }

    pub fn name(&self) -> &[u8] {
        &self.name
    }

    /// 数据 key 的前缀（`[0x01][len][name]`），可直接用于 `db.drop_prefix`。
    pub fn prefix(&self) -> &[u8] {
        &self.prefix
    }

    fn encode(&self, key: &[u8]) -> Vec<u8> {
        let mut k = Vec::with_capacity(self.prefix.len() + key.len());
        k.extend_from_slice(&self.prefix);
        k.extend_from_slice(key);
        k
    }

    fn strip<'k>(&self, key: &'k [u8]) -> &'k [u8] {
        &key[self.prefix.len()..]
    }

    pub fn put(&self, key: &[u8], value: &[u8]) -> Result<(), Error> {
        self.db.put_internal(&self.encode(key), value)
    }

    pub fn delete(&self, key: &[u8]) -> Result<(), Error> {
        self.db.delete_internal(&self.encode(key))
    }

    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, Error> {
        self.db.get_internal(&self.encode(key))
    }

    /// 元数据是否还在（`drop` 之后为 `false`，即便后来又写过同名 key）。
    pub fn exists(&self) -> Result<bool, Error> {
        Ok(self.db.get_internal(&meta_key(&self.name)?)?.is_some())
    }

    /// 扫全命名空间（key 已剥掉前缀，按字节序）。
    pub fn scan(&self) -> Result<Vec<KeyValue>, Error> {
        let hi = prefix_upper(&self.prefix)
            .ok_or_else(|| Error::InvalidOptions("命名空间前缀全为 0xFF".into()))?;
        let rows = self.db.scan_internal(&self.prefix, &hi)?;
        Ok(rows
            .into_iter()
            .map(|(k, v)| (self.strip(&k).to_vec(), v))
            .collect())
    }

    /// 扫 `[lo, hi)` 子区间（边界是**用户 key**，不含命名空间前缀）。
    pub fn scan_range(&self, lo: &[u8], hi: &[u8]) -> Result<Vec<KeyValue>, Error> {
        let lo = self.encode(lo);
        let hi = self.encode(hi);
        let rows = self.db.scan_internal(&lo, &hi)?;
        Ok(rows
            .into_iter()
            .map(|(k, v)| (self.strip(&k).to_vec(), v))
            .collect())
    }

    /// 命名空间内的自增序列（序列名自动带上 `<ns>/` 前缀）。
    pub fn next_sequence(&self, name: &[u8], step: u64) -> Result<u64, Error> {
        let mut full = Vec::with_capacity(self.name.len() + 1 + name.len());
        full.extend_from_slice(&self.name);
        full.push(b'/');
        full.extend_from_slice(name);
        self.db.next_sequence(&full, step)
    }

    /// 物理删除整个命名空间（`drop_prefix` + 删元数据）。
    pub fn drop(&self) -> Result<DropOutcome, Error> {
        let out = self.db.drop_prefix(&self.prefix)?;
        self.db.delete_internal(&meta_key(&self.name)?)?;
        Ok(out)
    }
}
