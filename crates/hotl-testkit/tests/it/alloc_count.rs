use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

struct Counting;

#[global_allocator]
static COUNTING: Counting = Counting;

thread_local! {
    static ARMED: Cell<bool> = const { Cell::new(false) };
}

static BYTES: AtomicU64 = AtomicU64::new(0);
static COUNT: AtomicU64 = AtomicU64::new(0);
static LARGE: AtomicU64 = AtomicU64::new(0);
static LARGE_BYTES: AtomicU64 = AtomicU64::new(0);
static LARGE_FLOOR: AtomicU64 = AtomicU64::new(u64::MAX);

static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

fn record(size: usize) {
    if !ARMED.try_with(Cell::get).unwrap_or(false) {
        return;
    }
    let size = size as u64;
    BYTES.fetch_add(size, Ordering::Relaxed);
    COUNT.fetch_add(1, Ordering::Relaxed);
    if size >= LARGE_FLOOR.load(Ordering::Relaxed) {
        LARGE.fetch_add(1, Ordering::Relaxed);
        LARGE_BYTES.fetch_add(size, Ordering::Relaxed);
    }
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if new_size > layout.size() {
            record(new_size);
        }
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Counts {
    pub allocations: u64,
    pub bytes: u64,
    pub large: u64,
    pub large_bytes: u64,
}

fn read() -> Counts {
    Counts {
        allocations: COUNT.load(Ordering::Relaxed),
        bytes: BYTES.load(Ordering::Relaxed),
        large: LARGE.load(Ordering::Relaxed),
        large_bytes: LARGE_BYTES.load(Ordering::Relaxed),
    }
}

pub(crate) fn arm_this_thread() {
    ARMED.with(|a| a.set(true));
}

pub(crate) fn measure<T>(large_floor: usize, work: impl FnOnce() -> T) -> (T, Counts) {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    LARGE_FLOOR.store(large_floor as u64, Ordering::Relaxed);
    let before = read();
    arm_this_thread();
    let out = work();
    ARMED.with(|a| a.set(false));
    let after = read();
    LARGE_FLOOR.store(u64::MAX, Ordering::Relaxed);
    (
        out,
        Counts {
            allocations: after.allocations - before.allocations,
            bytes: after.bytes - before.bytes,
            large: after.large - before.large,
            large_bytes: after.large_bytes - before.large_bytes,
        },
    )
}

pub(crate) fn armed_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .on_thread_start(arm_this_thread)
        .build()
        .expect("runtime")
}
