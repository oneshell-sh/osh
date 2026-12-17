//! Zero-heap-allocation stack-backed buffers for short-lived `invoke_osr_ext` frames.

use std::ops::{Deref, DerefMut};

use osh_core::SmallBytes;

/// Fixed-capacity stack buffer that spills to a heap `Vec` only when `len > N`.
pub(super) enum StackOrVec<T, const N: usize> {
    Stack { buf: [T; N], len: usize },
    Heap(Vec<T>),
}

impl<T: Copy, const N: usize> StackOrVec<T, N> {
    #[inline]
    pub(super) fn filled(val: T, len: usize) -> Self {
        if len <= N {
            Self::Stack { buf: [val; N], len }
        } else {
            Self::Heap(vec![val; len])
        }
    }
}

impl<T, const N: usize> StackOrVec<T, N> {
    #[inline]
    pub(super) fn from_iter_exact<I>(iter: I, default_val: T) -> Self
    where
        T: Copy,
        I: ExactSizeIterator<Item = T>,
    {
        let len = iter.len();
        if len <= N {
            let mut buf = [default_val; N];
            for (dst, item) in buf.iter_mut().zip(iter) {
                *dst = item;
            }
            Self::Stack { buf, len }
        } else {
            Self::Heap(iter.collect())
        }
    }
}

impl<T, const N: usize> Deref for StackOrVec<T, N> {
    type Target = [T];

    #[inline]
    fn deref(&self) -> &[T] {
        match self {
            Self::Stack { buf, len } => &buf[..*len],
            Self::Heap(v) => v.as_slice(),
        }
    }
}

impl<T, const N: usize> DerefMut for StackOrVec<T, N> {
    #[inline]
    fn deref_mut(&mut self) -> &mut [T] {
        match self {
            Self::Stack { buf, len } => &mut buf[..*len],
            Self::Heap(v) => v.as_mut_slice(),
        }
    }
}

/// Stack-backed `SmallBytes` slot buffer spilling to a heap `Vec` only when `len > N`.
pub(super) enum SmallBytesBuf<const N: usize> {
    Empty,
    Inline { buf: [SmallBytes; N], len: usize },
    Heap(Vec<SmallBytes>),
}

impl<const N: usize> SmallBytesBuf<N> {
    #[inline]
    pub(super) fn empty() -> Self {
        Self::Empty
    }

    #[inline]
    pub(super) fn filled_empty(len: usize) -> Self {
        if len == 0 {
            Self::Empty
        } else if len <= N {
            Self::Inline {
                buf: std::array::from_fn(|_| SmallBytes::empty()),
                len,
            }
        } else {
            Self::Heap(vec![SmallBytes::empty(); len])
        }
    }

    #[inline]
    pub(super) fn as_mut_slice(&mut self) -> &mut [SmallBytes] {
        match self {
            Self::Empty => &mut [],
            Self::Inline { buf, len } => &mut buf[..*len],
            Self::Heap(v) => v.as_mut_slice(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stack_or_vec_handles_stack_and_heap_spill() {
        let mut s = StackOrVec::<u32, 4>::filled(7, 3);
        assert_eq!(&*s, &[7, 7, 7]);
        s[1] = 9;
        assert_eq!(&*s, &[7, 9, 7]);

        let h = StackOrVec::<u32, 4>::filled(5, 6);
        assert_eq!(&*h, &[5, 5, 5, 5, 5, 5]);

        let it = StackOrVec::<u32, 4>::from_iter_exact([1, 2].into_iter(), 0);
        assert_eq!(&*it, &[1, 2]);
        let it_h = StackOrVec::<u32, 2>::from_iter_exact([1, 2, 3].into_iter(), 0);
        assert_eq!(&*it_h, &[1, 2, 3]);
    }

    #[test]
    fn small_bytes_buf_handles_empty_inline_and_heap() {
        let mut e = SmallBytesBuf::<4>::empty();
        assert!(e.as_mut_slice().is_empty());

        let mut i = SmallBytesBuf::<4>::filled_empty(3);
        i.as_mut_slice()[1] = SmallBytes::from("abc");
        assert_eq!(i.as_mut_slice()[1].as_bytes(), b"abc");

        let mut h = SmallBytesBuf::<2>::filled_empty(5);
        h.as_mut_slice()[4] = SmallBytes::from("xyz");
        assert_eq!(h.as_mut_slice()[4].as_bytes(), b"xyz");
    }
}
