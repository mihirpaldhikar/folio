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
use crate::page::{
    InternalPage, LeafPage, MAX_INLINE_VAL_SIZE, MAX_KEY_SIZE, MERGE_LIMIT, META_PAGE_ID, MIN_FILL,
    NULL_PAGE_ID, PAGE_HEADER_SIZE, PAGE_SIZE, Page, PageError, PageHeader, PageId, PageType,
    RawPage, SCRATCH_SIZE, SLOT_SIZE,
};
use crate::pool::{BufferError, BufferPool};
use std::marker::PhantomData;
use std::ops::{Bound, Deref, DerefMut, RangeBounds};
use std::range::RangeFull;

const MAX_DEPTH: usize = 32;

struct StackKey {
    buf: [u8; MAX_KEY_SIZE],
    len: u16,
}

impl StackKey {
    pub(crate) fn new(key: &[u8]) -> Result<Self, PageError> {
        if key.len() > MAX_KEY_SIZE {
            return Err(PageError::EntryTooLarge);
        }
        let mut buf = [0u8; MAX_KEY_SIZE];
        buf[..key.len()].copy_from_slice(key);
        Ok(Self {
            buf,
            len: key.len() as u16,
        })
    }
}

impl Deref for StackKey {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &[u8] {
        &self.buf[..self.len as usize]
    }
}

impl AsRef<[u8]> for StackKey {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self
    }
}

impl TryFrom<&[u8]> for StackKey {
    type Error = PageError;

    fn try_from(key: &[u8]) -> Result<Self, PageError> {
        Self::new(key)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum BTreeError {
    #[error(transparent)]
    Page(#[from] PageError),
    #[error(transparent)]
    BufferPool(#[from] BufferError),
}

pub(crate) enum RootLocation {
    Catalog,
    Tree(PageId),
}

pub struct BTree<P> {
    pool: P,
    location: RootLocation,
}

impl<P> BTree<P> {
    pub fn catalog(pool: P) -> Self {
        Self {
            pool,
            location: RootLocation::Catalog,
        }
    }

    pub fn open(pool: P, root: PageId) -> Self {
        Self {
            pool,
            location: RootLocation::Tree(root),
        }
    }
}

impl<'a> BTree<&'a BufferPool> {
    pub(crate) fn get_in(
        pool: &'a BufferPool,
        root: PageId,
        key: &[u8],
    ) -> Result<Option<&'a [u8]>, BTreeError> {
        let mut current = root;
        loop {
            match Page::open(pool.get(current))? {
                Page::Meta(_) => return Err(BTreeError::Page(PageError::InvalidPageType)),
                Page::Leaf(leaf) => return Ok(leaf.into_val(key)),
                Page::Internal(internal) => current = internal.lookup_child(key),
            }
        }
    }

    pub(crate) fn scan_in<K, R>(
        pool: &'a BufferPool,
        root: PageId,
        range: R,
    ) -> Result<BTreeIter<'a, K, R>, BTreeError>
    where
        K: AsRef<[u8]> + ?Sized,
        R: RangeBounds<K>,
    {
        if root == NULL_PAGE_ID {
            return Ok(BTreeIter {
                pool,
                leaf: None,
                slot_idx: 0,
                hops: 0,
                slot_count: 0,
                range,
                err: None,
                _marker: PhantomData,
            });
        }

        let mut curr = root;
        let mut depth = 0;

        let (leaf, slot_idx) = loop {
            depth += 1;
            if depth > MAX_DEPTH || curr == NULL_PAGE_ID {
                return Err(BTreeError::Page(PageError::CorruptedPage));
            }

            match Page::open(pool.get(curr))? {
                Page::Meta(_) => return Err(BTreeError::Page(PageError::InvalidPageType)),
                Page::Internal(internal) => {
                    curr = match range.start_bound() {
                        Bound::Included(k) | Bound::Excluded(k) => {
                            internal.lookup_child(k.as_ref())
                        }
                        Bound::Unbounded => internal.leftmost_child(),
                    };
                }
                Page::Leaf(leaf) => {
                    let slot_idx = match range.start_bound() {
                        Bound::Included(k) => match leaf.binary_search(k.as_ref()) {
                            Ok(idx) | Err(idx) => idx,
                        },
                        Bound::Excluded(k) => match leaf.binary_search(k.as_ref()) {
                            Ok(idx) => idx + 1,
                            Err(idx) => idx,
                        },
                        Bound::Unbounded => 0,
                    };
                    break (leaf, slot_idx);
                }
            }
        };

        Ok(BTreeIter {
            pool,
            leaf: Some(leaf),
            slot_idx,
            hops: 0,
            slot_count: leaf.slot_count(),
            range,
            err: None,
            _marker: PhantomData,
        })
    }
}

impl<P: Deref<Target = BufferPool>> BTree<P> {
    #[inline]
    pub fn root(&self) -> PageId {
        match self.location {
            RootLocation::Catalog => self.pool.catalog_root(),
            RootLocation::Tree(r) => r,
        }
    }

    pub fn get(&self, key: &[u8]) -> Result<Option<&[u8]>, BTreeError> {
        BTree::<&BufferPool>::get_in(&*self.pool, self.root(), key)
    }

    pub fn scan<K, R>(&self, range: R) -> Result<BTreeIter<'_, K, R>, BTreeError>
    where
        K: AsRef<[u8]> + ?Sized,
        R: RangeBounds<K>,
    {
        BTree::<&BufferPool>::scan_in(&*self.pool, self.root(), range)
    }

    pub fn iter(&self) -> BTreeIter<'_, [u8], RangeFull> {
        self.into_iter()
    }

    pub fn collect_pages(&self) -> Result<Vec<PageId>, BTreeError> {
        let limit = self.pool.page_count();
        let mut out = Vec::new();
        let mut stack = vec![self.root()];
        while let Some(id) = stack.pop() {
            if id == META_PAGE_ID || id as usize >= limit || out.len() >= limit {
                return Err(BTreeError::Page(PageError::CorruptedPage));
            }
            out.push(id);
            if let Page::Internal(node) = Page::open(self.pool.get(id))? {
                stack.push(node.leftmost_child());
                for i in 0..node.slot_count() {
                    stack.push(node.child_at(i));
                }
            }
        }
        Ok(out)
    }
}

impl<P: DerefMut<Target = BufferPool>> BTree<P> {
    pub(crate) fn set_root(&mut self, root: PageId) {
        match &mut self.location {
            RootLocation::Catalog => self.pool.set_catalog_root(root),
            RootLocation::Tree(r) => *r = root,
        }
    }

    pub fn insert(&mut self, key: &[u8], val: &[u8]) -> Result<(), BTreeError> {
        if key.len() > MAX_KEY_SIZE || val.len() > MAX_INLINE_VAL_SIZE {
            return Err(BTreeError::Page(PageError::EntryTooLarge));
        }

        let mut path = [NULL_PAGE_ID; MAX_DEPTH];
        let mut depth = 0usize;

        let mut curr = self.root();
        loop {
            if depth >= MAX_DEPTH {
                return Err(BTreeError::Page(PageError::CorruptedPage));
            }
            match Page::open(self.pool.get(curr))? {
                Page::Meta(_) => return Err(BTreeError::Page(PageError::InvalidPageType)),
                Page::Internal(internal) => {
                    path[depth] = curr;
                    depth += 1;
                    curr = internal.lookup_child(key);
                }
                Page::Leaf(_) => break,
            }
        }

        {
            let mut leaf = Page::open(self.pool.get_mut(curr))?.into_leaf()?;
            match leaf.insert(key, val) {
                Ok(()) => return Ok(()),
                Err(PageError::PageFull) => {}
                Err(e) => return Err(BTreeError::Page(e)),
            }
        }

        let mut carry = Some(self.split_leaf(curr, key, val)?);
        while let Some((separator_key, right_id)) = carry.take() {
            let parent_id = depth.checked_sub(1).map(|d| {
                depth = d;
                path[d]
            });

            match parent_id {
                None => {
                    let old_root = self.root();
                    let new_root = self.pool.alloc(PageType::Internal);
                    {
                        let mut root_page = InternalPage::open(self.pool.get_mut(new_root))?;
                        root_page.set_leftmost_child(old_root);
                        root_page
                            .insert(&separator_key, right_id)
                            .expect("fresh root always fits one key");
                    }
                    self.set_root(new_root);
                }
                Some(parent_id) => {
                    let mut parent = InternalPage::open(self.pool.get_mut(parent_id))?;
                    match parent.insert(&separator_key, right_id) {
                        Ok(()) => {}
                        Err(PageError::PageFull) => {
                            carry =
                                Some(self.split_internal(parent_id, &separator_key, right_id)?);
                        }
                        Err(e) => return Err(BTreeError::Page(e)),
                    }
                }
            }
        }

        Ok(())
    }

    pub fn delete(&mut self, key: &[u8]) -> Result<bool, BTreeError> {
        if key.len() > MAX_KEY_SIZE {
            return Ok(false); // such a key cannot exist
        }

        let mut path = [(NULL_PAGE_ID, 0usize); MAX_DEPTH];
        let mut depth = 0usize;
        let mut curr = self.root();
        let slot_idx = loop {
            if depth >= MAX_DEPTH {
                return Err(BTreeError::Page(PageError::CorruptedPage));
            }
            match Page::open(self.pool.get(curr))? {
                Page::Meta(_) => return Err(BTreeError::Page(PageError::InvalidPageType)),
                Page::Internal(internal) => {
                    let pos = internal.child_pos(key);
                    path[depth] = (curr, pos);
                    depth += 1;
                    curr = internal.child_at_pos(pos);
                }
                Page::Leaf(leaf) => match leaf.binary_search(key) {
                    Ok(idx) if !leaf.read_slot(idx).is_tombstone() => break idx,
                    _ => return Ok(false),
                },
            }
        };

        let underfull = {
            let mut leaf = LeafPage(self.pool.get_mut(curr));
            let removed = leaf.delete_at(slot_idx);
            debug_assert!(removed);
            leaf.live_bytes() < MIN_FILL
        };

        if underfull && depth > 0 {
            self.rebalance_up(&path[..depth])?;
        }
        Ok(true)
    }

    fn split_leaf(
        &mut self,
        left_id: PageId,
        key: &[u8],
        val: &[u8],
    ) -> Result<(StackKey, PageId), PageError> {
        struct Plan {
            at: usize,
            new_to_right: bool,
            append: bool,
        }

        let plan: Option<Plan> = {
            let left = LeafPage::open(self.pool.get(left_id))?;
            let n = left.slot_count();

            if n > 0 && left.header().next_page == NULL_PAGE_ID && left.key_at(n - 1) < key {
                Some(Plan {
                    at: n,
                    new_to_right: true,
                    append: true,
                })
            } else if left.live_slot_count() >= 2 {
                let (at, left_bytes) = left.split_slot_for_balance();

                let right_first = (at..n)
                    .find(|&i| !left.read_slot(i).is_tombstone())
                    .expect("right half keeps a live entry");
                let new_to_right = key >= left.key_at(right_first);

                let total = left.live_bytes();
                let dest = if new_to_right {
                    total - left_bytes
                } else {
                    left_bytes
                };
                let fits = dest + SLOT_SIZE + key.len() + val.len() <= PAGE_SIZE - PAGE_HEADER_SIZE;

                fits.then_some(Plan {
                    at,
                    new_to_right,
                    append: false,
                })
            } else {
                None
            }
        };

        let Some(plan) = plan else {
            return self.split_leaf_via_scratch(left_id, key, val);
        };

        let right_id = self.pool.alloc(PageType::Leaf);
        let (separator_key, old_next) = {
            let (left_raw, right_raw) = self.pool.get_two_mut(left_id, right_id);
            let mut left = LeafPage::open(left_raw)?;
            let old_next = left.header().next_page;

            let mut right_header = PageHeader::with_page_size(PageType::Leaf, PAGE_SIZE);
            right_header.previous_page = left_id;
            right_header.next_page = old_next;
            right_header.write(right_raw);
            let mut right = LeafPage::open(right_raw)?;

            left.split_off(plan.at, &mut right);
            left.header_mut().next_page = right_id;

            let inserted = if plan.append {
                right.append(key, val)
            } else if plan.new_to_right {
                right.insert(key, val)
            } else {
                left.insert(key, val)
            };
            inserted.expect("destination half was checked to fit");

            (StackKey::new(right.key_at(0))?, old_next)
        };

        if old_next != NULL_PAGE_ID {
            PageHeader::read_mut(self.pool.get_mut(old_next))?.previous_page = right_id;
        }

        Ok((separator_key, right_id))
    }

    fn split_leaf_via_scratch(
        &mut self,
        left_id: PageId,
        key: &[u8],
        val: &[u8],
    ) -> Result<(StackKey, PageId), PageError> {
        let mut scratch_raw = RawPage::<SCRATCH_SIZE>::new();
        let mut scratch = {
            PageHeader::with_page_size(PageType::Leaf, SCRATCH_SIZE).write(&mut scratch_raw);
            LeafPage::open(&mut scratch_raw)?
        };

        let (old_prev, old_next) = {
            let left = LeafPage::open(self.pool.get(left_id))?;
            let header = left.header();
            for (i, slot) in left.slots().iter().enumerate() {
                if slot.is_tombstone() {
                    continue;
                }

                scratch
                    .insert(left.key_at(i), left.val_at(i))
                    .expect("scratch page always fits");
            }
            (header.previous_page, header.next_page)
        };

        scratch.insert(key, val)?;

        let count = scratch.slot_count();
        debug_assert!(count >= 2);

        let size = |i: usize| SLOT_SIZE + scratch.read_slot(i).payload_len();
        let total: usize = (0..count).map(size).sum();

        let mut left_bytes = 0;
        let mut mid = 1;
        let mut best = usize::MAX;
        for i in 1..count {
            left_bytes += size(i - 1);
            let worst = left_bytes.max(total - left_bytes);
            if worst < best {
                best = worst;
                mid = i;
            }
        }

        let separator_key = StackKey::new(scratch.key_at(mid))?;

        let right_id = self.pool.alloc(PageType::Leaf);
        {
            let (left_raw, right_raw) = self.pool.get_two_mut(left_id, right_id);

            left_raw.fill(0);
            let mut left_header = PageHeader::with_page_size(PageType::Leaf, PAGE_SIZE);
            left_header.previous_page = old_prev;
            left_header.next_page = right_id;
            left_header.write(left_raw);

            right_raw.fill(0);
            let mut right_header = PageHeader::with_page_size(PageType::Leaf, PAGE_SIZE);
            right_header.previous_page = left_id;
            right_header.next_page = old_next;
            right_header.write(right_raw);

            let mut left = LeafPage::open(left_raw)?;
            for i in 0..mid {
                left.insert(scratch.key_at(i), scratch.val_at(i))
                    .expect("left half must fit");
            }

            let mut right = LeafPage::open(right_raw)?;
            for i in mid..count {
                right
                    .insert(scratch.key_at(i), scratch.val_at(i))
                    .expect("right half must fit");
            }
        }

        if old_next != NULL_PAGE_ID {
            let next_raw = self.pool.get_mut(old_next);
            let next_header = PageHeader::read_mut(next_raw)?;
            next_header.previous_page = right_id;
        }

        Ok((separator_key, right_id))
    }

    fn split_internal(
        &mut self,
        left_id: PageId,
        separator_key: &[u8],
        right_child: PageId,
    ) -> Result<(StackKey, PageId), PageError> {
        let mut scratch_raw = RawPage::<SCRATCH_SIZE>::new();
        let mut scratch = {
            PageHeader::with_page_size(PageType::Internal, SCRATCH_SIZE).write(&mut scratch_raw);
            InternalPage::open(&mut scratch_raw)?
        };

        let old_leftmost = {
            let left = InternalPage::open(self.pool.get(left_id))?;
            for i in 0..left.slot_count() {
                scratch
                    .insert(left.key_at(i), left.child_at(i))
                    .expect("scratch page always fits");
            }

            left.leftmost_child()
        };

        scratch.insert(separator_key, right_child)?;

        let count = scratch.slot_count();
        debug_assert!(count >= 3);

        let size = |i: usize| SLOT_SIZE + scratch.read_slot(i).payload_len();
        let total: usize = (0..count).map(size).sum();

        let mut left_bytes = size(0);
        let mut mid = 1;
        let mut best = usize::MAX;
        for i in 1..count - 1 {
            let right_bytes = total - left_bytes - size(i);
            let worst = left_bytes.max(right_bytes);
            if worst < best {
                best = worst;
                mid = i;
            }
            left_bytes += size(i);
        }
        debug_assert!(best <= PAGE_SIZE - PAGE_HEADER_SIZE);

        let promoted_key = StackKey::new(scratch.key_at(mid))?;
        let right_leftmost = scratch.child_at(mid);

        let right_id = self.pool.alloc(PageType::Internal);
        {
            let (left_raw, right_raw) = self.pool.get_two_mut(left_id, right_id);

            left_raw.fill(0);
            let mut left_header = PageHeader::with_page_size(PageType::Internal, PAGE_SIZE);
            left_header.leftmost_child = old_leftmost;
            left_header.write(left_raw);

            right_raw.fill(0);
            let mut right_header = PageHeader::with_page_size(PageType::Internal, PAGE_SIZE);
            right_header.leftmost_child = right_leftmost;
            right_header.write(right_raw);

            let mut left = InternalPage::open(left_raw)?;
            for i in 0..mid {
                left.insert(scratch.key_at(i), scratch.child_at(i))
                    .expect("left half must fit");
            }

            let mut right = InternalPage::open(right_raw)?;
            for i in mid + 1..count {
                right
                    .insert(scratch.key_at(i), scratch.child_at(i))
                    .expect("right half must fit");
            }
        }

        Ok((promoted_key, right_id))
    }

    fn rebalance_up(&mut self, path: &[(PageId, usize)]) -> Result<(), BTreeError> {
        let mut level = path.len();
        while level > 0 {
            level -= 1;
            let (parent_id, pos) = path[level];

            if !self.try_merge_child(parent_id, pos)? {
                return Ok(());
            }

            let (slots, used) = {
                let p = InternalPage::open(self.pool.get(parent_id))?;
                (p.slot_count(), p.used_bytes())
            };

            if level == 0 {
                if slots == 0 {
                    let only = InternalPage::open(self.pool.get(parent_id))?.leftmost_child();
                    self.set_root(only);
                    self.pool.free(parent_id)?;
                }
                return Ok(());
            }

            if used >= MIN_FILL {
                return Ok(());
            }
        }
        Ok(())
    }

    fn try_merge_child(&mut self, parent_id: PageId, pos: usize) -> Result<bool, BTreeError> {
        let slot_count = InternalPage::open(self.pool.get(parent_id))?.slot_count();

        let candidates = [pos.checked_sub(1), (pos < slot_count).then_some(pos)];
        for sep_idx in candidates.into_iter().flatten() {
            if self.merge_pair(parent_id, sep_idx)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn merge_pair(&mut self, parent_id: PageId, sep_idx: usize) -> Result<bool, BTreeError> {
        let (left_id, right_id, sep) = {
            let parent = InternalPage::open(self.pool.get(parent_id))?;
            (
                parent.child_at_pos(sep_idx),
                parent.child_at_pos(sep_idx + 1),
                StackKey::new(parent.key_at(sep_idx))?,
            )
        };

        let fits = match (
            Page::open(self.pool.get(left_id))?,
            Page::open(self.pool.get(right_id))?,
        ) {
            (Page::Leaf(l), Page::Leaf(r)) => l.live_bytes() + r.live_bytes() <= MERGE_LIMIT,
            (Page::Internal(l), Page::Internal(r)) => {
                l.used_bytes() + r.used_bytes() + SLOT_SIZE + sep.len() <= MERGE_LIMIT
            }
            _ => return Err(BTreeError::Page(PageError::CorruptedPage)),
        };
        if !fits {
            return Ok(false);
        }

        let leaf_next = {
            let (left_raw, right_raw) = self.pool.get_two_mut(left_id, right_id);
            match Page::open(left_raw)? {
                Page::Meta(_) => return Err(BTreeError::Page(PageError::InvalidPageType)),
                Page::Leaf(mut left) => {
                    let right = LeafPage::open(right_raw)?;
                    left.compact();
                    for i in 0..right.slot_count() {
                        if right.read_slot(i).is_tombstone() {
                            continue;
                        }
                        left.append(right.key_at(i), right.val_at(i))
                            .expect("live bytes were checked to fit");
                    }
                    let next = right.header().next_page;
                    left.header_mut().next_page = next;
                    Some(next)
                }
                Page::Internal(mut left) => {
                    let right = InternalPage::open(right_raw)?;
                    left.insert(&sep, right.leftmost_child())
                        .expect("used bytes were checked to fit");
                    for i in 0..right.slot_count() {
                        left.insert(right.key_at(i), right.child_at(i))
                            .expect("used bytes were checked to fit");
                    }
                    None
                }
            }
        };

        InternalPage::open(self.pool.get_mut(parent_id))?.delete_slot(sep_idx);

        if let Some(next) = leaf_next {
            if next != NULL_PAGE_ID {
                PageHeader::read_mut(self.pool.get_mut(next))?.previous_page = left_id;
            }
        }

        self.pool.free(right_id)?;
        Ok(true)
    }
}

pub struct BTreeIter<'a, K: ?Sized, R> {
    pool: &'a BufferPool,
    leaf: Option<LeafPage<&'a RawPage>>,
    slot_idx: usize,
    slot_count: usize,
    hops: usize,
    range: R,
    err: Option<BTreeError>,
    _marker: PhantomData<fn(&K)>,
}

impl<'a, K, R> Iterator for BTreeIter<'a, K, R>
where
    K: AsRef<[u8]> + ?Sized,
    R: RangeBounds<K>,
{
    type Item = Result<(&'a [u8], &'a [u8]), BTreeError>;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(err) = self.err.take() {
            return Some(Err(err));
        }
        let pool = self.pool;

        loop {
            let leaf = self.leaf?;

            if self.slot_idx >= self.slot_count {
                let next = leaf.header().next_page;
                self.slot_idx = 0;
                self.slot_count = 0;
                self.leaf = None;
                if next != NULL_PAGE_ID {
                    self.hops += 1;
                    if self.hops > pool.page_count() {
                        return Some(Err(BTreeError::Page(PageError::CorruptedPage)));
                    }
                    match LeafPage::open(pool.get(next)) {
                        Ok(l) => {
                            self.slot_count = l.slot_count();
                            self.leaf = Some(l);
                        }
                        Err(e) => return Some(Err(BTreeError::Page(e))),
                    }
                }
                continue;
            }

            let idx = self.slot_idx;
            self.slot_idx += 1;

            let Some((k, v)) = leaf.into_entry(idx) else {
                continue;
            };

            let in_bounds = match self.range.end_bound() {
                Bound::Included(end) => k <= end.as_ref(),
                Bound::Excluded(end) => k < end.as_ref(),
                Bound::Unbounded => true,
            };

            if !in_bounds {
                self.leaf = None;
                return None;
            }

            return Some(Ok((k, v)));
        }
    }
}

impl<'a, P: Deref<Target = BufferPool>> IntoIterator for &'a BTree<P> {
    type Item = Result<(&'a [u8], &'a [u8]), BTreeError>;
    type IntoIter = BTreeIter<'a, [u8], RangeFull>;

    fn into_iter(self) -> Self::IntoIter {
        match self.scan(..) {
            Ok(iter) => iter,
            Err(err) => BTreeIter {
                pool: &*self.pool,
                leaf: None,
                slot_idx: 0,
                hops: 0,
                slot_count: 0,
                range: ..,
                err: Some(err),
                _marker: PhantomData,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn init() -> (BTree<Box<BufferPool>>, BTreeMap<Vec<u8>, Vec<u8>>) {
        let pool = Box::new(BufferPool::new());
        let root = 1;

        let mut btree = BTree::open(pool, root);
        let mut std_btree = BTreeMap::<Vec<u8>, Vec<u8>>::new();

        for i in 0usize..20_000 {
            let key = i.to_be_bytes();
            let value = i.to_be_bytes();

            btree.insert(&key, &value).unwrap();
            std_btree.insert(key.to_vec(), value.to_vec());
        }

        (btree, std_btree)
    }

    #[test]
    fn oracle_test() {
        let (mut btree, mut std_btree) = init();

        btree.insert(b"hello", b"world").unwrap();
        std_btree.insert(b"hello".to_vec(), b"world".to_vec());

        for (tree_kv, std_tree_kv) in btree.iter().zip(std_btree) {
            let key = std_tree_kv.0;
            assert_eq!(
                std_tree_kv.1,
                tree_kv.unwrap().1,
                "Mismatch for key: {:?}",
                key
            );
        }

        assert_eq!(btree.get(b"missing").unwrap(), None);

        assert_eq!(btree.get(b"hello").unwrap(), Some(b"world".as_slice()));
    }

    #[test]
    fn delete_test() {
        let (mut btree, _) = init();

        for i in 0usize..20_000 {
            let key = i.to_be_bytes();
            btree.delete(&key).unwrap();
        }

        for i in 0usize..20_000 {
            let key = i.to_be_bytes();
            let val = btree.get(&key).unwrap();
            assert!(val.is_none(), "entry for key {i} must not exist")
        }
    }
}
