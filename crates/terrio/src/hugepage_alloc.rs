//! [`HugePageAllocator`], the allocator that backs large buffers with transparent huge pages.

use std::alloc::{GlobalAlloc, Layout, System};

/// The system allocator, with buffers of 4 MiB or more advised to use transparent huge pages
/// (`madvise(MADV_HUGEPAGE)`) on Linux, as NumPy advises its arrays; elsewhere, the system
/// allocator alone.
///
/// Under THP's `madvise` mode (`/sys/kernel/mm/transparent_hugepage/enabled`, the default of
/// some distributions), a raster buffer otherwise takes a page fault every 4 KiB on first write:
/// filling 170 MB took 0.048 s with 4 KiB pages and 0.019 s with huge pages. terrio's Python
/// package and its `terrio` command use this allocator on Linux; a library does not choose its
/// program's allocator, so a Rust program opts in:
///
/// ```
/// #[global_allocator]
/// static ALLOCATOR: terrio::HugePageAllocator = terrio::HugePageAllocator;
/// ```
///
/// With glibc it also asks malloc to keep up to 16 MiB of free memory at the top of each heap
/// (`mallopt(M_TOP_PAD)`) when the program has not set `MALLOC_TOP_PAD_`. Decoding a chunked array
/// allocates and frees a few hundred KiB per chunk; with the default, each free handed the pages
/// back to the kernel and the next allocation faulted them in again: 22,700 page faults and 30 ms
/// of the 75 ms of a one-thread whole read of a 64 MB Zarr array with Zstandard chunks (GDAL
/// 53 ms; 55 ms with the setting, 770 faults).
///
/// The release of a null pointer is ignored, as C's `free` ignores it. Elsewhere than Linux it is
/// the system allocator. Programs that read JPEG 2000 in WebAssembly need
/// [`NullSafeAllocator`](crate::NullSafeAllocator) instead (see its docs).
pub struct HugePageAllocator;

/// The free memory glibc keeps at the top of a heap instead of returning it to the kernel.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
const TOP_PAD: libc::c_int = 16 << 20;

/// Sets glibc's top pad once, unless the program's environment chose one.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn tune() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        // SAFETY: getenv and mallopt allocate nothing through this allocator (mallopt only sets a
        // parameter of glibc's malloc); the name is NUL-terminated; the blocks are released with
        // the layout they were allocated with.
        unsafe {
            if libc::getenv(c"MALLOC_TOP_PAD_".as_ptr()).is_null() {
                libc::mallopt(libc::M_TOP_PAD, TOP_PAD);
                // The main heap, already started, grows by the pad only when a request outgrows
                // it, and a request of the mmap threshold or more is then mapped instead: two
                // blocks just below the threshold outgrow it, so the heap takes the pad now.
                let layout = Layout::new::<[u8; 120 << 10]>();
                let (a, b) = (std::hint::black_box(System.alloc(layout)), std::hint::black_box(System.alloc(layout)));
                for p in [b, a] {
                    if !p.is_null() {
                        System.dealloc(p, layout);
                    }
                }
            }
        }
    });
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn tune() {}

/// The smallest buffer advised.
#[cfg(target_os = "linux")]
const MIN_SIZE: usize = 4 << 20;

/// Advises the whole pages of `size` bytes from `p` to use huge pages.
#[cfg(target_os = "linux")]
fn advise(p: *mut u8, size: usize) {
    if p.is_null() || size < MIN_SIZE {
        return;
    }
    // SAFETY: sysconf reads a constant of the system (glibc takes it from the auxiliary vector).
    let page = match unsafe { libc::sysconf(libc::_SC_PAGESIZE) } {
        n if n > 0 && (n as usize).is_power_of_two() => n as usize,
        _ => return,
    };
    let start = (p as usize).next_multiple_of(page);
    let end = (p as usize + size) & !(page - 1);
    if end <= start {
        return;
    }
    // SAFETY: the range is whole pages of a live allocation; the advice changes how the kernel
    // backs them, not their contents. An error (no THP support) leaves them as they were.
    unsafe { libc::madvise(start as *mut libc::c_void, end - start, libc::MADV_HUGEPAGE) };
}

#[cfg(not(target_os = "linux"))]
fn advise(_p: *mut u8, _size: usize) {}

// SAFETY: every call is forwarded to `System`, which upholds `GlobalAlloc`'s contract.
unsafe impl GlobalAlloc for HugePageAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        tune();
        // SAFETY: forwarded with the caller's guarantees.
        let p = unsafe { System.alloc(layout) };
        advise(p, layout.size());
        p
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        tune();
        // SAFETY: forwarded with the caller's guarantees.
        let p = unsafe { System.alloc_zeroed(layout) };
        advise(p, layout.size());
        p
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: forwarded with the caller's guarantees.
        let p = unsafe { System.realloc(ptr, layout, new_size) };
        advise(p, new_size);
        p
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // A null pointer is ignored, as C's `free` ignores it: openjp2 0.6 deallocates a code
        // block's `decoded_data` whether or not it was allocated, and `System::dealloc`'s
        // precondition check aborts on null in a debug build.
        if ptr.is_null() {
            return;
        }
        // SAFETY: forwarded with the caller's guarantees.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    /// The `VmFlags` of the mapping of `/proc/self/smaps` that holds `addr`.
    fn vm_flags(addr: usize) -> Option<String> {
        let smaps = std::fs::read_to_string("/proc/self/smaps").ok()?;
        let mut inside = false;
        for line in smaps.lines() {
            let range = line.split_once(' ').and_then(|(r, _)| r.split_once('-'));
            if let Some((a, b)) = range
                && let (Ok(a), Ok(b)) = (usize::from_str_radix(a, 16), usize::from_str_radix(b, 16))
            {
                inside = (a..b).contains(&addr);
            } else if inside && let Some(flags) = line.strip_prefix("VmFlags:") {
                return Some(flags.to_owned());
            }
        }
        None
    }

    #[test]
    fn large_allocation_is_advised_to_use_huge_pages() {
        if !std::path::Path::new("/sys/kernel/mm/transparent_hugepage/enabled").exists() {
            return; // a kernel without THP refuses the advice
        }
        let layout = Layout::from_size_align(8 << 20, 1).unwrap();
        // SAFETY: a nonzero size, released below with the same layout.
        let p = unsafe { HugePageAllocator.alloc(layout) };
        assert!(!p.is_null());
        // The middle of the block: its first bytes can share a page with the allocator's header,
        // which is not advised.
        let flags = vm_flags(p as usize + layout.size() / 2);
        // SAFETY: allocated above with this layout.
        unsafe { HugePageAllocator.dealloc(p, layout) };
        let flags = flags.expect("the block's mapping in /proc/self/smaps");
        assert!(flags.split_whitespace().any(|f| f == "hg"), "VmFlags:{flags}");
    }
}
