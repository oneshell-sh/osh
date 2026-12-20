//! Where the stack of the current thread ends.

use std::ops::Range;

/// The addresses that the stack of the current thread can use, or `None` if the system does not
/// say. The stack grows down, towards the start of the range.
#[cfg(target_os = "linux")]
#[must_use]
pub fn stack_bounds() -> Option<Range<usize>> {
    let mut attr = std::mem::MaybeUninit::<libc::pthread_attr_t>::uninit();
    // SAFETY: `attr` is writable storage, which the call initializes if it returns 0.
    if unsafe { libc::pthread_getattr_np(libc::pthread_self(), attr.as_mut_ptr()) } != 0 {
        return None;
    }
    let mut start = std::ptr::null_mut();
    let mut size = 0;
    // SAFETY: `pthread_getattr_np` initialized `attr`, and `start` and `size` are writable.
    let rc = unsafe { libc::pthread_attr_getstack(attr.as_ptr(), &raw mut start, &raw mut size) };
    // SAFETY: `attr` is initialized and not used afterwards.
    unsafe { libc::pthread_attr_destroy(attr.as_mut_ptr()) };
    let start = start as usize;
    (rc == 0).then(|| start..start.saturating_add(size))
}

/// The addresses that the stack of the current thread can use, or `None` if the system does not
/// say. The stack grows down, towards the start of the range.
#[cfg(target_os = "macos")]
#[must_use]
pub fn stack_bounds() -> Option<Range<usize>> {
    // SAFETY: Both calls only read the attributes of the current thread.
    let (end, size) = unsafe {
        let thread = libc::pthread_self();
        (
            libc::pthread_get_stackaddr_np(thread) as usize,
            libc::pthread_get_stacksize_np(thread),
        )
    };
    Some(end.checked_sub(size)?..end)
}

/// Not known on this system.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
#[must_use]
pub fn stack_bounds() -> Option<Range<usize>> {
    None
}

#[cfg(test)]
mod tests {
    use super::stack_bounds;

    #[test]
    fn locals_lie_within_the_bounds_of_their_thread() {
        let check = || {
            let local = 0u8;
            let bounds = stack_bounds().expect("stack bounds");
            assert!(bounds.contains(&(&raw const local as usize)));
            bounds.len()
        };
        check();
        let size = 1 << 20;
        let seen = std::thread::Builder::new()
            .stack_size(size)
            .spawn(check)
            .expect("spawn thread")
            .join()
            .expect("join thread");
        assert!((size..4 * size).contains(&seen), "{seen}");
    }
}
