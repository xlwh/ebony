//! 集成测试共用的夹具。
//!
//! 各测试文件通过 `mod common;` + `use common::TempDir;` 引入。
//! 本模块只服务于测试目标，允许存在个别文件未用到的条目。
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// 临时目录守卫：构造时在系统临时目录下建一个**唯一**子目录，
/// 析构时递归删除它（`Drop` 清理，忽略错误，避免影响用例结果）。
pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    /// tag 只用于让目录名可读，唯一性由 pid + 自增序号保证。
    ///
    /// 目录名形如 `ebony-<pid>-<tag>-<seq>`；创建前先尝试 `remove_dir_all`
    /// （忽略错误，兼容上次运行的残留），创建失败直接 panic 并带出路径。
    pub fn new(tag: &str) -> Self {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "ebony-{}-{}-{}",
            std::process::id(),
            tag,
            n
        ));
        let _ = std::fs::remove_dir_all(&path);
        if let Err(e) = std::fs::create_dir_all(&path) {
            panic!("创建临时目录失败 {}: {e}", path.display());
        }
        TempDir { path }
    }

    /// 临时目录路径（目录在守卫析构时删除）。
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}