//! Stops a test program that takes too much memory, and says which code asked for it. In simulated
//! time nothing else ends a loop that goes wrong: it once took 254 GB in six minutes.
use std::{
    alloc::{GlobalAlloc, Layout, System},
    backtrace::Backtrace,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
};

/// For all tests of a program together. On 24 threads they run at once and need over 2 GiB.
const MOST: usize = 6 << 30;
static USED: AtomicUsize = AtomicUsize::new(0);
static OVER: AtomicBool = AtomicBool::new(false);

struct Limited;
#[global_allocator]
static MEMORY: Limited = Limited;

fn more(n: usize) {
    // Printing needs memory too, so only the first one gets here.
    if USED.fetch_add(n, Relaxed) + n > MOST && !OVER.swap(true, Relaxed) {
        let name = std::thread::current().name().unwrap_or("?").to_owned();
        eprintln!("{name}: more than {} MiB of memory\n{}", MOST >> 20, Backtrace::force_capture());
        std::process::abort();
    }
}
// SAFETY: every call goes unchanged to the system's allocator; only sizes are counted here.
unsafe impl GlobalAlloc for Limited {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        more(l.size());
        // SAFETY: the caller keeps the same promises to us.
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        USED.fetch_sub(l.size(), Relaxed);
        // SAFETY: `p` came from `System` with this layout.
        unsafe { System.dealloc(p, l) }
    }
}
