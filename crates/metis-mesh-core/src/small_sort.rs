//! Flash-lean stable sort for short lists.
//!
//! Each `slice::sort_by` call site monomorphizes the std driftsort/quicksort
//! machinery (about 3–4 KiB of flash per element type on Xtensa). For lists
//! of at most a few hundred items (scan results, app lists, findings), this
//! insertion sort costs ~100 bytes per call site and is fast enough.

use core::cmp::Ordering;

/// Stable in-place insertion sort. O(n²): keep `v` short (≲ 500 items).
pub fn insertion_sort_by<T>(v: &mut [T], mut cmp: impl FnMut(&T, &T) -> Ordering) {
    for i in 1..v.len() {
        let mut j = i;
        while j > 0 && cmp(&v[j - 1], &v[j]) == Ordering::Greater {
            v.swap(j - 1, j);
            j -= 1;
        }
    }
}

/// [`insertion_sort_by`] on a key.
pub fn insertion_sort_by_key<T, K: Ord>(v: &mut [T], mut key: impl FnMut(&T) -> K) {
    insertion_sort_by(v, |a, b| key(a).cmp(&key(b)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn sorts_and_is_stable() {
        let mut v = vec![(3, 'a'), (1, 'b'), (3, 'c'), (2, 'd'), (1, 'e')];
        insertion_sort_by_key(&mut v, |p| p.0);
        assert_eq!(v, vec![(1, 'b'), (1, 'e'), (2, 'd'), (3, 'a'), (3, 'c')]);
        let mut d = vec![5, -1, 9, 0];
        insertion_sort_by(&mut d, |a, b| b.cmp(a));
        assert_eq!(d, vec![9, 5, 0, -1]);
        let mut empty: [u8; 0] = [];
        insertion_sort_by(&mut empty, |a, b| a.cmp(b));
    }
}
