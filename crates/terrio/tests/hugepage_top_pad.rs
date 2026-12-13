//! Chunk-sized buffers allocated and freed in turn, as a chunked array's decoding does, are
//! served from memory the allocator kept, not faulted in again after each release to the kernel
//! (glibc's default trim), when the program allocates through `HugePageAllocator`. It runs on the
//! process's main thread (no test harness), whose heap is glibc's main arena.

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[global_allocator]
static ALLOCATOR: terrio::HugePageAllocator = terrio::HugePageAllocator;

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn minor_faults() -> i64 {
    // SAFETY: getrusage fills the zeroed struct it is given.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) }, 0);
    usage.ru_minflt
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn main() {}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn main() {
    if std::env::var_os("MALLOC_TOP_PAD_").is_some() {
        return; // the environment chose its own top pad
    }
    let chunk = |fill: u8| {
        let mut v = vec![0u8; 240 << 10];
        for page in v.chunks_mut(4096) {
            page[0] = fill;
        }
        std::hint::black_box(v)
    };
    // The first rounds grow the heap to its steady size.
    for i in 0..8 {
        drop([chunk(i), chunk(i), chunk(i), chunk(i)]);
    }
    let before = minor_faults();
    for i in 0..300 {
        drop([chunk(i as u8), chunk(i as u8), chunk(i as u8), chunk(i as u8)]);
    }
    let faults = minor_faults() - before;
    // Faulting the buffers in each round is 300 x 240 = 72,000 faults.
    assert!(faults < 6_000, "{faults} page faults for 300 rounds of four 240 KiB buffers");
}
