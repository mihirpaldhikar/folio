/*
 * Copyright (c) Mihir Paldhikar
 *
 * Permission is hereby granted, free of charge, to any person obtaining a copy
 * of this software and associated documentation files (the “Software”), to deal
 * in the Software without restriction, including without limitation the rights
 * to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
 * copies of the Software, and to permit persons to whom the Software is
 * furnished to do so, subject to the following conditions:
 *
 * The above copyright notice and this permission notice shall be included in all
 * copies or substantial portions of the Software.
 *
 * THE SOFTWARE IS PROVIDED “AS IS”, WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
 * IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
 * FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
 * AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
 * LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
 * OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
 * SOFTWARE.
 */

mod btree;
mod page;
mod pod;
mod pool;

pub use btree::{BTree, BTreeIter};

pub trait HasKeyHead {
    fn key_head(&self) -> u32;
    fn key_range(&self) -> std::ops::Range<usize>;

    #[inline(always)]
    fn make_key_head(key: &[u8]) -> u32 {
        assert!(key.len() >= 4, "key len must be >= 4");
        u32::from_be_bytes([key[0], key[1], key[2], key[3]])
    }
}

#[inline]
fn branchless_lower_bound_head<S: HasKeyHead>(slots: &[S], target_head: u32) -> usize {
    if slots.is_empty() {
        return 0;
    }
    let mut base = 0usize;
    let mut len = slots.len();
    while len > 1 {
        let half = len / 2;
        let mid = base + half;
        base = std::hint::select_unpredictable(slots[mid].key_head() < target_head, mid, base);
        len -= half;
    }
    base + usize::from(slots[base].key_head() < target_head)
}

#[inline]
pub fn branchless_binary_search<S: HasKeyHead>(
    slots: &[S],
    bytes: &[u8],
    key: &[u8],
) -> Result<usize, usize> {
    let target_head = S::make_key_head(key);
    let idx = branchless_lower_bound_head(slots, target_head);

    if idx >= slots.len() || slots[idx].key_head() != target_head {
        return Err(idx);
    }

    match bytes[slots[idx].key_range()].cmp(key) {
        std::cmp::Ordering::Equal => return Ok(idx),
        std::cmp::Ordering::Greater => return Err(idx),
        std::cmp::Ordering::Less => {}
    }

    let mut lo = idx + 1;
    if lo >= slots.len() || slots[lo].key_head() != target_head {
        return Err(lo);
    }

    let mut hi = slots.len();
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if slots[mid].key_head() != target_head {
            hi = mid;
            continue;
        }
        match bytes[slots[mid].key_range()].cmp(key) {
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
            std::cmp::Ordering::Equal => return Ok(mid),
        }
    }

    Err(lo)
}
