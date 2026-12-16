//! A caught formatting panic frees its payload: repeated `bids[0]` panics on
//! an empty book leave no allocation behind.
use statevec_api::debug_line::format_line;
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicIsize, Ordering};

struct Counting;
static LIVE_BYTES: AtomicIsize = AtomicIsize::new(0);

// SAFETY: forwards to the system allocator and only counts sizes.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        LIVE_BYTES.fetch_add(layout.size() as isize, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE_BYTES.fetch_sub(layout.size() as isize, Ordering::Relaxed);
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

#[test]
fn repeated_caught_panics_leave_no_allocation_behind() {
    // The hook would print 1,000 traces; it is not under test.
    std::panic::set_hook(Box::new(|_| {}));
    let bids: Vec<u64> = Vec::new();
    let empty_book = || format_line(&|out| write!(out, "best bid={}", bids[0]));
    // The first panic initializes process-lifetime state.
    assert!(empty_book().failed());
    let before = LIVE_BYTES.load(Ordering::Relaxed);
    for _ in 0..1_000 {
        assert!(empty_book().failed());
    }
    assert_eq!(LIVE_BYTES.load(Ordering::Relaxed) - before, 0);
}
