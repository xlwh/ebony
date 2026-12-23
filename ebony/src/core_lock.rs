//! `CoreLock`（P1-1b）：给 `DB.core` 用的"大读者"读写锁。
//!
//! # 为什么不用 `std::sync::RwLock`
//!
//! `std::sync::RwLock` 的读计数在同一缓存行上做原子加/减：多核并发点查时，
//! 每次读都要抢同一条 cache line，核数越多退化越明显。这里把读者计数按线程
//! 拆到 128 个缓存行对齐的槽位（每线程固定绑定一个槽），快路径只碰本线程的
//! 槽位，写者进入时扫一遍所有槽位等待归零（写很少，慢一点无所谓）。
//!
//! # 锁序
//!
//! 对外的层级仍是 L3 `db-core`；内部的等待互斥 + 条件变量是 L13 `core-wait`，
//! 只在读者回退等待 / 写者进出时短持，不包任何业务代码，也不会在持有它时取
//! 其它锁。

use std::cell::Cell;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};

/// 读者计数的槽位数（每个槽独占一条缓存行）。
const SLOTS: usize = 128;

#[repr(align(64))]
struct Slot {
    count: AtomicUsize,
}

static NEXT_SLOT: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static SLOT_ID: Cell<usize> = const { Cell::new(usize::MAX) };
}

fn my_slot() -> usize {
    SLOT_ID.with(|c| {
        let v = c.get();
        if v != usize::MAX {
            return v;
        }
        let id = NEXT_SLOT.fetch_add(1, Ordering::Relaxed) % SLOTS;
        c.set(id);
        id
    })
}

fn lock_wait(m: &Mutex<()>) -> MutexGuard<'_, ()> {
    // LOCK-ORDER: L13 core-wait
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// 大读者读写锁（见模块文档）。
pub(crate) struct CoreLock<T> {
    data: std::cell::UnsafeCell<T>,
    slots: Box<[Slot]>,
    /// 有写者正在独占或等待独占（写者优先，避免写饥饿）。
    writer_active: AtomicBool,
    /// 读者回退等待 / 写者等待读者归零用的互斥与条件变量（L13）。
    wait_mu: Mutex<()>,
    cv: Condvar,
}

// SAFETY: `data` 的独占访问由 `writer_active` + 槽位计数保证：写者置位后等
// 所有读者计数归零才拿到写守卫，读者只在 `writer_active == false` 时拿到读守卫。
unsafe impl<T: Send> Send for CoreLock<T> {}
// SAFETY: 同上，共享引用只允许并发读或独占写，与 `RwLock<T>` 的约束一致。
unsafe impl<T: Send + Sync> Sync for CoreLock<T> {}

impl<T> CoreLock<T> {
    pub(crate) fn new(v: T) -> Self {
        let slots = (0..SLOTS)
            .map(|_| Slot {
                count: AtomicUsize::new(0),
            })
            .collect::<Vec<_>>()
            .into_boxed_slice();
        CoreLock {
            data: std::cell::UnsafeCell::new(v),
            slots,
            writer_active: AtomicBool::new(false),
            wait_mu: Mutex::new(()),
            cv: Condvar::new(),
        }
    }

    pub(crate) fn read(&self) -> CoreReadGuard<'_, T> {
        let slot = my_slot();
        loop {
            self.slots[slot].count.fetch_add(1, Ordering::SeqCst);
            if !self.writer_active.load(Ordering::SeqCst) {
                return CoreReadGuard { lock: self, slot };
            }
            self.slots[slot].count.fetch_sub(1, Ordering::SeqCst);
            // 有写者在独占 / 等待：挂到条件变量上，等写者退出后再试。
            //
            // 必须先 notify：写者扫槽位时可能恰好看到上面"先加后减"的瞬时计数，
            // 于是进入 `cv.wait` 等归零；这里不叫醒它就会双睡死锁。
            let mut g = lock_wait(&self.wait_mu);
            self.cv.notify_all();
            while self.writer_active.load(Ordering::SeqCst) {
                g = self.cv.wait(g).unwrap_or_else(|e| e.into_inner());
            }
            drop(g);
        }
    }

    pub(crate) fn write(&self) -> CoreWriteGuard<'_, T> {
        let mut g = lock_wait(&self.wait_mu);
        // 同一时刻只允许一个写者（写者互斥也由这把条件变量串行化）。
        while self.writer_active.load(Ordering::SeqCst) {
            g = self.cv.wait(g).unwrap_or_else(|e| e.into_inner());
        }
        self.writer_active.store(true, Ordering::SeqCst);
        // 等所有槽位的读者退出（持 `wait_mu` 防止丢失唤醒）。
        loop {
            let mut total = 0usize;
            for s in self.slots.iter() {
                total += s.count.load(Ordering::SeqCst);
            }
            if total == 0 {
                break;
            }
            g = self.cv.wait(g).unwrap_or_else(|e| e.into_inner());
        }
        drop(g);
        CoreWriteGuard { lock: self }
    }

    pub(crate) fn into_inner(self) -> T {
        self.data.into_inner()
    }
}

pub(crate) struct CoreReadGuard<'a, T> {
    lock: &'a CoreLock<T>,
    slot: usize,
}

impl<T> Deref for CoreReadGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: 持有读守卫期间 `writer_active` 为假，写者不会拿到独占引用。
        unsafe { &*self.lock.data.get() }
    }
}

impl<T> Drop for CoreReadGuard<'_, T> {
    fn drop(&mut self) {
        let prev = self.lock.slots[self.slot].count.fetch_sub(1, Ordering::SeqCst);
        if prev == 1 && self.lock.writer_active.load(Ordering::SeqCst) {
            // 可能是写者在等最后一个读者：拿一下等待锁再通知，避免丢失唤醒。
            let _g = lock_wait(&self.lock.wait_mu);
            self.lock.cv.notify_all();
        }
    }
}

pub(crate) struct CoreWriteGuard<'a, T> {
    lock: &'a CoreLock<T>,
}

impl<T> Deref for CoreWriteGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: 写守卫持有期间独占访问权（所有读者计数已归零）。
        unsafe { &*self.lock.data.get() }
    }
}

impl<T> DerefMut for CoreWriteGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: 写守卫持有期间独占访问权（所有读者计数已归零）。
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<T> Drop for CoreWriteGuard<'_, T> {
    fn drop(&mut self) {
        let _g = lock_wait(&self.lock.wait_mu);
        self.lock.writer_active.store(false, Ordering::SeqCst);
        self.lock.cv.notify_all();
    }
}

impl<T> std::fmt::Debug for CoreLock<T>
where
    T: std::fmt::Debug,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let g = self.read();
        std::fmt::Debug::fmt(&*g, f)
    }
}

/// 短临界区自旋互斥（写快路径的 L14/L15/L16/L17 用）。
///
/// `std::sync::Mutex` 在争用时直接进 futex 睡眠/唤醒：写路径这些临界区只有
/// 几十~几百纳秒（改偏移、拷几 KB、追加一条 WAL），睡眠唤醒比干活还贵，8 线程
/// 下 futex 交接会把吞吐压在单线程水平。
///
/// 采用**票号锁（FIFO）**而不是"谁先抢到谁拿"：所有等待者只做一次 `fetch_add`
/// 取号，随后只读 `serving` 自旋，锁释放时按票号顺序交接。旧实现（cas 抢锁）
/// 在释放瞬间会让所有等待者同时发 `cmpxchg` 抢同一缓存行，输了再重来，8 线程
/// 下一条锁行的争用风暴会把吞吐拖到单线程的 2 倍左右。票号锁消除了这种惊群。
/// 自旋很久仍未轮到则让出一次 CPU（防极端超卖下饿死）。
/// 64 字节对齐：`shard_locks` 是 `Vec<SpinMutex<()>>`，若相邻锁共享一条缓存行，
/// 一个线程自旋就会把其它分片的锁行反复失效（伪共享），实测占满核心也提不上去。
/// 独占一条缓存行的 8 字节槽位（把票号锁的 `next` 与 `serving` 隔开）。
#[repr(align(64))]
struct AlignedAtomic(AtomicUsize);

#[repr(align(64))]
pub(crate) struct SpinMutex<T> {
    /// 取号计数（每次加锁做 RMW 写）。
    next: AlignedAtomic,
    /// 叫号计数（等待者只读自旋；必须与 `next` 分处不同缓存行，否则取号的
    /// RMW 会把所有等待者的缓存行反复打失效，实测 8 线程下自旋占比可到 40%）。
    serving: AlignedAtomic,
    data: std::cell::UnsafeCell<T>,
}

// SAFETY: `locked` 保证同一时刻只有一个守卫能访问 `data`，等价于 `Mutex<T>`。
unsafe impl<T: Send> Sync for SpinMutex<T> {}
// SAFETY: 守卫不给 `&mut T` 以外的跨线程所有权，`T: Send` 即可随互斥整体移动。
unsafe impl<T: Send> Send for SpinMutex<T> {}

pub(crate) struct SpinGuard<'a, T> {
    m: &'a SpinMutex<T>,
}

impl<T> SpinMutex<T> {
    pub(crate) const fn new(v: T) -> Self {
        SpinMutex {
            next: AlignedAtomic(AtomicUsize::new(0)),
            serving: AlignedAtomic(AtomicUsize::new(0)),
            data: std::cell::UnsafeCell::new(v),
        }
    }

    pub(crate) fn lock(&self) -> SpinGuard<'_, T> {
        let ticket = self.next.0.fetch_add(1, Ordering::Relaxed);
        let mut spins = 0u32;
        while self.serving.0.load(Ordering::Acquire) != ticket {
            std::hint::spin_loop();
            spins += 1;
            if spins >= 2048 {
                std::thread::yield_now();
                spins = 0;
            }
        }
        SpinGuard { m: self }
    }

    /// 借用内部数据的可变引用。
    ///
    /// 调用方必须已持有独占访问（例如慢路径已拿到 `&mut VlogWriter`，此时
    /// core 写守卫排除了所有快路径并发），因此不需要真的上锁。
    pub(crate) fn get_mut(&mut self) -> &mut T {
        // SAFETY: `&mut self` 已保证独占访问，不存在并发持锁者。
        unsafe { &mut *self.data.get() }
    }
}

impl<T> std::ops::Deref for SpinGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: 持有守卫期间独占（互斥已被本线程置位），可安全共享引用。
        unsafe { &*self.m.data.get() }
    }
}

impl<T> std::ops::DerefMut for SpinGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: 持有守卫期间独占（互斥已被本线程置位），可安全独占引用。
        unsafe { &mut *self.m.data.get() }
    }
}

impl<T> Drop for SpinGuard<'_, T> {
    fn drop(&mut self) {
        // `serving` 只有持锁者会写（同一时刻至多一个守卫），无需 RMW：
        // 读旧值再 `Release` 存新值即可，省掉一次 `lock xadd`。
        let next = self.m.serving.0.load(Ordering::Relaxed) + 1;
        self.m.serving.0.store(next, Ordering::Release);
    }
}
