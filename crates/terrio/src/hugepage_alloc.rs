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
/// The release of a null pointer is ignored, as C's `free` ignores it. Elsewhere than Linux it is
/// the system allocator. Programs that read JPEG 2000 in WebAssembly need
/// [`NullSafeAllocator`](crate::NullSafeAllocator) instead (see its docs).
pub struct HugePageAllocator;

/// The smallest buffer advised.
#[cfg(target_os = "linux")]
const MIN_SIZE: usize = 4 << 20;

/// Advises the pages that hold the `size` bytes from `p` to use huge pages, the first and the last
/// too, though the block may not fill them. Without these, the kernel splits the block's mapping, and
/// the C library, which enlarges a large block by moving its mapping, has to copy it instead.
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
    let start = p as usize & !(page - 1);
    let end = (p as usize + size).next_multiple_of(page);
    // SAFETY: each page of the range holds bytes of a live allocation, so it is mapped; the advice
    // changes how the kernel backs the pages, not their contents, those of a neighbouring block
    // included. An error (no THP support) leaves them as they were.
    unsafe { libc::madvise(start as *mut libc::c_void, end - start, libc::MADV_HUGEPAGE) };
}

#[cfg(not(target_os = "linux"))]
fn advise(_p: *mut u8, _size: usize) {}

/// The smallest buffer that [`populate`] asks pages for: a smaller one takes few faults.
#[cfg(target_os = "linux")]
const MIN_POPULATED: usize = 256 << 10;

thread_local! {
    /// Whether [`populate`] asks for pages on this thread.
    static POPULATES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// While it lives, [`populate`] asks for pages on this thread: for a read that this thread does alone. The
/// threads of a read of several tiles would wait for one another in the kernel, and fault in the pages of
/// the output that they share out sooner than one of them gets them all.
pub(crate) struct Populating(bool);

impl Populating {
    pub(crate) fn new() -> Self {
        Self(POPULATES.replace(true))
    }
}

impl Drop for Populating {
    fn drop(&mut self) {
        POPULATES.set(self.0);
    }
}

/// Asks for the pages of `buffer`'s capacity at once (`madvise(MADV_POPULATE_WRITE)`), for one that is
/// about to be written whole, within a [`Populating`]: a page fault for each 4 KiB takes about twice as
/// long, 0.16 ms rather than 0.09 ms for 768 KiB. Not one of [`MIN_SIZE`] or more, which has huge pages.
#[cfg(target_os = "linux")]
pub(crate) fn populate<T>(buffer: &mut Vec<T>) {
    if !POPULATES.get() {
        return;
    }
    let size = buffer.capacity().saturating_mul(size_of::<T>());
    if !(MIN_POPULATED..MIN_SIZE).contains(&size) {
        return;
    }
    // SAFETY: sysconf reads a constant of the system.
    let page = match unsafe { libc::sysconf(libc::_SC_PAGESIZE) } {
        n if n > 0 && (n as usize).is_power_of_two() => n as usize,
        _ => return,
    };
    let start = (buffer.as_mut_ptr() as usize).next_multiple_of(page);
    let end = (buffer.as_ptr() as usize + size) & !(page - 1);
    if end <= start {
        return;
    }
    // SAFETY: the range is whole pages of the vector's own allocation, which the kernel makes writable
    // without changing what they hold. An error (before Linux 5.14) leaves them to be faulted in.
    unsafe { libc::madvise(start as *mut libc::c_void, end - start, libc::MADV_POPULATE_WRITE) };
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn populate<T>(_buffer: &mut Vec<T>) {}

// SAFETY: every call is forwarded to `System`, which upholds `GlobalAlloc`'s contract.
unsafe impl GlobalAlloc for HugePageAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: forwarded with the caller's guarantees.
        let p = unsafe { System.alloc(layout) };
        advise(p, layout.size());
        p
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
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

    /// The mapping of `/proc/self/smaps` that holds `addr`, and its `VmFlags`.
    fn mapping(addr: usize) -> Option<(std::ops::Range<usize>, String)> {
        let smaps = std::fs::read_to_string("/proc/self/smaps").ok()?;
        let mut inside = None;
        for line in smaps.lines() {
            let range = line.split_once(' ').and_then(|(r, _)| r.split_once('-'));
            if let Some((a, b)) = range
                && let (Ok(a), Ok(b)) = (usize::from_str_radix(a, 16), usize::from_str_radix(b, 16))
            {
                inside = Some(a..b).filter(|r| r.contains(&addr));
            } else if let Some(flags) = line.strip_prefix("VmFlags:")
                && let Some(range) = inside.take()
            {
                return Some((range, flags.to_owned()));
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
        let found = mapping(p as usize + layout.size() / 2);
        // SAFETY: allocated above with this layout.
        unsafe { HugePageAllocator.dealloc(p, layout) };
        let (_, flags) = found.expect("the block's mapping in /proc/self/smaps");
        assert!(flags.split_whitespace().any(|f| f == "hg"), "VmFlags:{flags}");
    }

    /// A large block is in one mapping, which the C library moves when the block grows: it would copy
    /// a block in several. A vector that a reader enlarges a page at a time was copied for each page.
    #[cfg(target_env = "gnu")]
    #[test]
    fn a_large_block_stays_in_one_mapping_as_it_grows() {
        // Over 32 MiB, glibc maps each block on its own.
        let mut layout = Layout::from_size_align(40 << 20, 4).unwrap();
        // SAFETY: a nonzero size, released below with its last layout.
        let mut p = unsafe { HugePageAllocator.alloc(layout) };
        assert!(!p.is_null());
        let mut split = Vec::new();
        for grown in [0, 1 << 20, (1 << 20) + 4, 32 << 20] {
            let size = layout.size() + grown;
            // SAFETY: allocated with `layout`; the new size is not zero.
            p = unsafe { HugePageAllocator.realloc(p, layout, size) };
            assert!(!p.is_null());
            layout = Layout::from_size_align(size, 4).unwrap();
            // One look at the mappings: those of other tests may join this one between two.
            let found = mapping(p as usize);
            if !found.as_ref().is_some_and(|(range, _)| range.contains(&(p as usize + size - 1))) {
                split.push((size, found));
            }
        }
        // SAFETY: allocated above, last with this layout.
        unsafe { HugePageAllocator.dealloc(p, layout) };
        assert!(split.is_empty(), "blocks in several mappings: {split:x?}");
    }

    /// The pages of a buffer are there before it is written, and what it holds is kept.
    #[test]
    fn a_populated_buffer_keeps_its_contents() {
        let _populating = Populating::new();
        drop(Populating::new());
        assert!(POPULATES.get(), "the outer one still lives");
        for size in [0, 1, MIN_POPULATED - 1, MIN_POPULATED, (1 << 20) + 5, MIN_SIZE] {
            let mut buffer: Vec<u8> = Vec::with_capacity(size);
            buffer.extend((0..size / 2).map(|i| (i % 251) as u8));
            populate(&mut buffer);
            assert_eq!(buffer.len(), size / 2);
            assert!(buffer.iter().enumerate().all(|(i, v)| *v == (i % 251) as u8));
            buffer.resize(size, 7);
            assert!(buffer[size / 2..].iter().all(|v| *v == 7));
        }
    }
}
