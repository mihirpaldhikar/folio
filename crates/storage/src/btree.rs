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
use crate::page;
use crate::page::{
    InternalPage, LeafPage, LeafSlot, MAX_INLINE_VAL_SIZE, MAX_KEY_SIZE, MERGE_LIMIT, MIN_FILL,
    NULL_PAGE_ID, OverflowPage, OverflowRef, PAGE_HEADER_SIZE, PAGE_SIZE, Page, PageError,
    PageHeader, PageId, PageStore, PageType, RawPage, SCRATCH_SIZE, SLOT_SIZE,
};
use crate::pool::{BufferError, BufferPool, ExclusiveGuard, SharedGuard, ValueGuard};
use std::collections::VecDeque;
use std::io;
use std::marker::PhantomData;
use std::ops::{Bound, Deref, RangeBounds};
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

pub(crate) enum ValueReaderInner<'a, S: PageStore> {
    Inline {
        guard: SharedGuard<'a>,
        range: std::ops::Range<usize>,
        pos: usize,
    },
    Overflow {
        pool: &'a BufferPool<S>,
        total_len: usize,
        remaining: usize,
        next_page: PageId,
        cur_guard: Option<SharedGuard<'a>>,
        pos_in_page: usize,
        page_valid_len: usize,
        limit: u64,
        hops: u64,
    },
}

impl<'a, S: PageStore> ValueReaderInner<'a, S> {
    pub fn len(&self) -> usize {
        match self {
            Self::Inline { range, .. } => range.len(),
            Self::Overflow { total_len, .. } => *total_len,
        }
    }

    pub fn for_each_chunk(
        &mut self,
        mut f: impl FnMut(&[u8]) -> Result<(), BTreeError>,
    ) -> Result<(), BTreeError> {
        match self {
            Self::Inline { guard, range, pos } => {
                if *pos < range.len() {
                    f(&guard[range.start + *pos..range.end])?;
                    *pos = range.len();
                }
                Ok(())
            }
            Self::Overflow {
                pool,
                remaining,
                next_page,
                cur_guard,
                pos_in_page,
                page_valid_len,
                limit,
                hops,
                ..
            } => {
                if let Some(g) = cur_guard.take() {
                    if *pos_in_page < *page_valid_len {
                        f(&g[PAGE_HEADER_SIZE + *pos_in_page..PAGE_HEADER_SIZE + *page_valid_len])?;
                        *pos_in_page = *page_valid_len;
                    }
                }

                while *remaining > 0 {
                    *hops += 1;
                    if *next_page == NULL_PAGE_ID || *next_page >= *limit || *hops > *limit {
                        return Err(BTreeError::Page(PageError::CorruptedPage));
                    }
                    let guard = pool.pin_shared(*next_page)?;
                    let page = OverflowPage::open(&*guard)?;
                    let take = (*remaining).min(OverflowPage::<&RawPage>::USABLE);
                    f(page.payload(take))?;
                    *remaining -= take;
                    *next_page = page.header().next_page;
                }

                if *next_page != NULL_PAGE_ID {
                    return Err(BTreeError::Page(PageError::CorruptedPage));
                }
                Ok(())
            }
        }
    }
}

impl<S: PageStore> io::Read for ValueReaderInner<'_, S> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        match self {
            Self::Inline { guard, range, pos } => {
                let avail = &guard[range.start + *pos..range.end];
                let n = avail.len().min(buf.len());
                buf[..n].copy_from_slice(&avail[..n]);
                *pos += n;
                Ok(n)
            }
            Self::Overflow {
                pool,
                remaining,
                next_page,
                cur_guard,
                pos_in_page,
                page_valid_len,
                limit,
                hops,
                ..
            } => {
                let mut written = 0usize;
                while written < buf.len() {
                    if *pos_in_page == *page_valid_len {
                        *cur_guard = None;
                        if *remaining == 0 {
                            if *next_page != NULL_PAGE_ID {
                                return Err(io::Error::new(
                                    io::ErrorKind::InvalidData,
                                    "corrupted overflow chain tail",
                                ));
                            }
                            break;
                        }
                        *hops += 1;
                        if *next_page == NULL_PAGE_ID || *next_page >= *limit || *hops > *limit {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "corrupted overflow chain",
                            ));
                        }
                        let guard = pool
                            .pin_shared(*next_page)
                            .map_err(|e| io::Error::new(io::ErrorKind::Other, e))?;
                        let page = OverflowPage::open(&*guard)
                            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                        let take = (*remaining).min(OverflowPage::<&RawPage>::USABLE);
                        *next_page = page.header().next_page;
                        *remaining -= take;
                        *pos_in_page = 0;
                        *page_valid_len = take;
                        *cur_guard = Some(guard);
                    }

                    let g = cur_guard.as_ref().unwrap();
                    let n = (*page_valid_len - *pos_in_page).min(buf.len() - written);
                    buf[written..written + n].copy_from_slice(
                        &g[PAGE_HEADER_SIZE + *pos_in_page..PAGE_HEADER_SIZE + *pos_in_page + n],
                    );
                    *pos_in_page += n;
                    written += n;
                }
                Ok(written)
            }
        }
    }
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

impl<'a, S: PageStore> BTree<&'a BufferPool<S>> {
    pub(crate) fn get_guard_in(
        pool: &'a BufferPool<S>,
        root: PageId,
        key: &[u8],
    ) -> Result<Option<ValueGuard<'a>>, BTreeError> {
        let mut guard = pool.pin_root_shared(root)?;
        loop {
            let offset = match Page::open(&*guard)? {
                Page::Meta(_) | Page::Overflow(_) => {
                    return Err(BTreeError::Page(PageError::InvalidPageType));
                }
                Page::Leaf(leaf) => {
                    let Some((range, is_ovf)) = leaf.val_entry_of(key) else {
                        return Ok(None);
                    };
                    if !is_ovf {
                        return Ok(Some(ValueGuard::Inline { guard, range }));
                    }
                    let ovf = OverflowRef::from_bytes(&guard[range])?;
                    drop(guard);
                    return Ok(Some(ValueGuard::Overflow(read_overflow_chain(pool, ovf)?)));
                }
                Page::Internal(internal) => internal.lookup_child_offset(key),
            };
            guard = pool.resolve_swip(guard, offset)?;
        }
    }

    pub(crate) fn get_in(
        pool: &'a BufferPool<S>,
        root: PageId,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>, BTreeError> {
        Ok(Self::get_guard_in(pool, root, key)?.map(|v| v.to_vec()))
    }

    pub(crate) fn scan_in<K, R>(
        pool: &'a BufferPool<S>,
        root: PageId,
        range: R,
    ) -> Result<BTreeIter<'a, S, K, R>, BTreeError>
    where
        K: AsRef<[u8]> + ?Sized,
        R: RangeBounds<K>,
    {
        if root == NULL_PAGE_ID {
            return Ok(BTreeIter {
                pool,
                buf: VecDeque::new(),
                next_leaf: NULL_PAGE_ID,
                hops: 0,
                finished: true,
                range,
                err: None,
                _marker: PhantomData,
            });
        }

        let mut guard = pool.pin_root_shared(root)?;
        let mut depth = 0;

        let (guard, slot_idx) = loop {
            depth += 1;
            if depth > MAX_DEPTH {
                return Err(BTreeError::Page(PageError::CorruptedPage));
            }

            let offset = match Page::open(&*guard)? {
                Page::Meta(_) | Page::Overflow(_) => {
                    return Err(BTreeError::Page(PageError::InvalidPageType));
                }
                Page::Internal(internal) => match range.start_bound() {
                    Bound::Included(k) | Bound::Excluded(k) => {
                        internal.lookup_child_offset(k.as_ref())
                    }
                    Bound::Unbounded => PageHeader::LEFTMOST_CHILD_OFFSET,
                },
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
                    break (guard, slot_idx);
                }
            };
            guard = pool.resolve_swip(guard, offset)?;
        };

        let mut iter = BTreeIter {
            pool,
            buf: VecDeque::new(),
            next_leaf: NULL_PAGE_ID,
            hops: 0,
            finished: false,
            range,
            err: None,
            _marker: PhantomData,
        };
        iter.drain_leaf(guard, slot_idx)?;
        Ok(iter)
    }

    pub(crate) fn get_reader_in(
        pool: &'a BufferPool<S>,
        root: PageId,
        key: &[u8],
    ) -> Result<Option<ValueReaderInner<'a, S>>, BTreeError> {
        let mut guard = pool.pin_root_shared(root)?;
        loop {
            let offset = match Page::open(&*guard)? {
                Page::Meta(_) | Page::Overflow(_) => {
                    return Err(BTreeError::Page(PageError::InvalidPageType));
                }
                Page::Leaf(leaf) => {
                    let Some((range, is_ovf)) = leaf.val_entry_of(key) else {
                        return Ok(None);
                    };
                    if !is_ovf {
                        return Ok(Some(ValueReaderInner::Inline {
                            guard,
                            range,
                            pos: 0,
                        }));
                    }
                    let ovf = OverflowRef::from_bytes(&guard[range])?;
                    drop(guard);
                    let total_len = usize::try_from(ovf.total_len)
                        .map_err(|_| BTreeError::Page(PageError::CorruptedPage))?;
                    return Ok(Some(ValueReaderInner::Overflow {
                        pool,
                        total_len,
                        remaining: total_len,
                        next_page: ovf.head,
                        cur_guard: None,
                        pos_in_page: 0,
                        page_valid_len: 0,
                        limit: pool.page_count(),
                        hops: 0,
                    }));
                }
                Page::Internal(internal) => internal.lookup_child_offset(key),
            };
            guard = pool.resolve_swip(guard, offset)?;
        }
    }

    pub(crate) fn get_into_in(
        pool: &'a BufferPool<S>,
        root: PageId,
        key: &[u8],
        dst: &mut Vec<u8>,
    ) -> Result<bool, BTreeError> {
        dst.clear();
        let Some(mut reader) = Self::get_reader_in(pool, root, key)? else {
            return Ok(false);
        };
        dst.reserve(reader.len());
        reader.for_each_chunk(|chunk| {
            dst.extend_from_slice(chunk);
            Ok(())
        })?;
        Ok(true)
    }
}

impl<S: PageStore, P: Deref<Target = BufferPool<S>>> BTree<P> {
    #[inline]
    pub fn root(&self) -> PageId {
        match self.location {
            RootLocation::Catalog => self.pool.catalog_root(),
            RootLocation::Tree(r) => r,
        }
    }

    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, BTreeError> {
        BTree::<&BufferPool<S>>::get_in(&*self.pool, self.root(), key)
    }

    pub fn scan<K, R>(&self, range: R) -> Result<BTreeIter<'_, S, K, R>, BTreeError>
    where
        K: AsRef<[u8]> + ?Sized,
        R: RangeBounds<K>,
    {
        BTree::<&BufferPool<S>>::scan_in(&*self.pool, self.root(), range)
    }

    pub fn iter(&self) -> BTreeIter<'_, S, [u8], RangeFull> {
        self.into_iter()
    }

    pub fn collect_pages(&self) -> Result<Vec<PageId>, BTreeError> {
        let limit = self.pool.page_count();
        let mut out = Vec::new();
        let mut stack = vec![self.root()];
        while let Some(id) = stack.pop() {
            if page::is_meta_page(id) || id >= limit || out.len() as u64 >= limit {
                return Err(BTreeError::Page(PageError::CorruptedPage));
            }
            out.push(id);
            let guard = self.pool.pin_shared(id)?;
            match Page::open(&*guard)? {
                Page::Leaf(leaf) => {
                    for slot in leaf.slots() {
                        if !slot.is_tombstone() && slot.is_overflow() {
                            let ovf = OverflowRef::from_bytes(&guard[slot.val_range()])?;
                            collect_overflow_chain(&*self.pool, ovf.head, &mut out)?;
                        }
                    }
                }
                Page::Internal(node) => {
                    stack.push(self.pool.swip_page_id(node.leftmost_child()));
                    for i in 0..node.slot_count() {
                        stack.push(self.pool.swip_page_id(node.child_at(i)));
                    }
                }
                _ => {
                    unimplemented!()
                }
            }
        }
        Ok(out)
    }

    pub(crate) fn set_root(&mut self, root: PageId) {
        match &mut self.location {
            RootLocation::Catalog => self.pool.set_catalog_root(root),
            RootLocation::Tree(r) => *r = root,
        }
    }
    pub fn insert(&mut self, key: &[u8], val: &[u8]) -> Result<(), BTreeError> {
        if key.len() > MAX_KEY_SIZE {
            return Err(BTreeError::Page(PageError::EntryTooLarge));
        }

        let is_overflow = val.len() > MAX_INLINE_VAL_SIZE;
        let uncommitted_ovf = if is_overflow {
            Some(write_overflow_chain(&*self.pool, val)?)
        } else {
            None
        };
        let ovf_bytes = uncommitted_ovf.map(OverflowRef::to_bytes);
        let stored_val: &[u8] = match &ovf_bytes {
            Some(b) => b.as_slice(),
            None => val,
        };

        self.insert_prepared(key, stored_val, is_overflow, uncommitted_ovf)
    }

    pub fn insert_reader(
        &mut self,
        key: &[u8],
        total_len: u64,
        reader: &mut impl std::io::Read,
    ) -> Result<(), BTreeError> {
        if key.len() > MAX_KEY_SIZE {
            return Err(BTreeError::Page(PageError::EntryTooLarge));
        }

        if total_len <= MAX_INLINE_VAL_SIZE as u64 {
            let mut inline_buf = [0u8; MAX_INLINE_VAL_SIZE];
            let len = total_len as usize;
            reader
                .read_exact(&mut inline_buf[..len])
                .map_err(BufferError::Io)?;
            return self.insert_prepared(key, &inline_buf[..len], false, None);
        }

        let ovf = write_overflow_stream(&*self.pool, total_len, reader)?;
        let ovf_bytes = ovf.to_bytes();
        self.insert_prepared(key, &ovf_bytes, true, Some(ovf))
    }

    fn insert_prepared(
        &mut self,
        key: &[u8],
        stored_val: &[u8],
        is_overflow: bool,
        mut uncommitted_ovf: Option<OverflowRef>,
    ) -> Result<(), BTreeError> {
        let res: Result<(), BTreeError> = (|| {
            let mut path = [NULL_PAGE_ID; MAX_DEPTH];
            let mut depth = 0usize;

            let (curr, insert_res) = {
                let mut guard = self.pool.pin_root_shared(self.root())?;
                loop {
                    if depth >= MAX_DEPTH {
                        return Err(BTreeError::Page(PageError::CorruptedPage));
                    }
                    let offset = match Page::open(&*guard)? {
                        Page::Meta(_) | Page::Overflow(_) => {
                            return Err(BTreeError::Page(PageError::InvalidPageType));
                        }
                        Page::Internal(internal) => {
                            path[depth] = guard.page_id();
                            depth += 1;
                            internal.lookup_child_offset(key)
                        }
                        Page::Leaf(_) => break,
                    };
                    guard = self.pool.resolve_swip(guard, offset)?;
                }

                let curr = guard.page_id();
                let mut leaf_guard = match guard.try_upgrade() {
                    Ok(g) => g,
                    Err(g) => {
                        drop(g);
                        self.pool.pin_exclusive(curr)?
                    }
                };
                let mut leaf = Page::open(&mut *leaf_guard)?.into_leaf()?;
                (curr, leaf.insert_entry(key, stored_val, is_overflow))
            };

            match insert_res {
                Ok(old_ovf) => {
                    uncommitted_ovf = None;
                    if let Some(old) = old_ovf {
                        free_overflow_chain(&*self.pool, old.head)?;
                    }
                    return Ok(());
                }
                Err(PageError::PageFull) => {}
                Err(e) => return Err(BTreeError::Page(e)),
            }

            let split_out = self.split_leaf(curr, key, stored_val, is_overflow)?;
            uncommitted_ovf = None;

            let mut carry = Some(split_out);
            while let Some((separator_key, right_id)) = carry.take() {
                let parent_id = depth.checked_sub(1).map(|d| {
                    depth = d;
                    path[d]
                });

                match parent_id {
                    None => {
                        let old_root = self.root();
                        let new_root = {
                            let mut root_guard = self.pool.alloc_pinned(PageType::Internal)?;
                            let new_root_id = root_guard.page_id();
                            let mut root_page = InternalPage::open(&mut *root_guard)?;
                            root_page.set_leftmost_child(old_root);
                            root_page
                                .insert(&separator_key, right_id)
                                .expect("fresh root always fits one key");
                            new_root_id
                        };
                        self.set_root(new_root);
                    }
                    Some(parent_id) => {
                        let insert_res = {
                            let mut parent_guard = self.pool.pin_exclusive(parent_id)?;
                            unswizzle_internal(&*self.pool, &mut parent_guard)?;
                            let mut parent = InternalPage::open(&mut *parent_guard)?;
                            parent.insert(&separator_key, right_id)
                        };

                        match insert_res {
                            Ok(()) => {}
                            Err(PageError::PageFull) => {
                                carry = Some(self.split_internal(
                                    parent_id,
                                    &separator_key,
                                    right_id,
                                )?);
                            }
                            Err(e) => return Err(BTreeError::Page(e)),
                        }
                    }
                }
            }

            Ok(())
        })();

        if res.is_err() {
            if let Some(ovf) = uncommitted_ovf {
                let _ = free_overflow_chain(&*self.pool, ovf.head);
            }
        }
        res
    }

    pub fn delete(&mut self, key: &[u8]) -> Result<bool, BTreeError> {
        if key.len() > MAX_KEY_SIZE {
            return Ok(false); // such a key cannot exist
        }

        let mut path = [(NULL_PAGE_ID, 0usize); MAX_DEPTH];
        let mut depth = 0usize;

        let (underfull, old_ovf) = {
            let mut guard = self.pool.pin_root_shared(self.root())?;
            let slot_idx = loop {
                if depth >= MAX_DEPTH {
                    return Err(BTreeError::Page(PageError::CorruptedPage));
                }
                let offset = match Page::open(&*guard)? {
                    Page::Meta(_) | Page::Overflow(_) => {
                        return Err(BTreeError::Page(PageError::InvalidPageType));
                    }
                    Page::Internal(internal) => {
                        let pos = internal.child_pos(key);
                        path[depth] = (guard.page_id(), pos);
                        depth += 1;
                        internal.child_offset_at_pos(pos)
                    }
                    Page::Leaf(leaf) => match leaf.binary_search(key) {
                        Ok(idx) if !leaf.read_slot(idx).is_tombstone() => break idx,
                        _ => return Ok(false),
                    },
                };
                guard = self.pool.resolve_swip(guard, offset)?;
            };

            let curr = guard.page_id();
            let mut leaf_guard = match guard.try_upgrade() {
                Ok(g) => g,
                Err(g) => {
                    drop(g);
                    self.pool.pin_exclusive(curr)?
                }
            };
            let mut leaf = LeafPage(&mut *leaf_guard);
            let old_ovf = if leaf.read_slot(slot_idx).is_overflow() {
                Some(OverflowRef::from_bytes(leaf.val_at(slot_idx))?)
            } else {
                None
            };
            let removed = leaf.delete_at(slot_idx);
            debug_assert!(removed);
            (leaf.live_bytes() < MIN_FILL, old_ovf)
        };

        if let Some(ovf) = old_ovf {
            free_overflow_chain(&*self.pool, ovf.head)?;
        }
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
        is_overflow: bool,
    ) -> Result<(StackKey, PageId), BTreeError> {
        struct Plan {
            at: usize,
            new_to_right: bool,
            append: bool,
        }

        let plan: Option<Plan> = {
            let left_guard = self.pool.pin_shared(left_id)?;
            let left = LeafPage::open(&*left_guard)?;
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
            return self.split_leaf_via_scratch(left_id, key, val, is_overflow);
        };

        let right_id = self.pool.alloc(PageType::Leaf)?;
        let (separator_key, old_next) = {
            let (mut left_raw, mut right_raw) = self.pool.pin_two_exclusive(left_id, right_id)?;
            let mut left = LeafPage::open(&mut *left_raw)?;
            let old_next = left.header().next_page;

            let mut right_header = PageHeader::with_page_size(PageType::Leaf, PAGE_SIZE);
            right_header.previous_page = left_id;
            right_header.next_page = old_next;
            right_header.write(&mut *right_raw);
            let mut right = LeafPage::open(&mut *right_raw)?;

            left.split_off(plan.at, &mut right);
            left.header_mut().next_page = right_id;

            let flags = if is_overflow {
                LeafSlot::FLAG_OVERFLOW
            } else {
                0
            };
            let inserted = if plan.append {
                right.append_with_flags(key, val, flags)
            } else if plan.new_to_right {
                right.insert_entry(key, val, is_overflow).map(|_| ())
            } else {
                left.insert_entry(key, val, is_overflow).map(|_| ())
            };
            inserted.expect("destination half was checked to fit");

            (StackKey::new(right.key_at(0))?, old_next)
        };

        if old_next != NULL_PAGE_ID {
            let mut next_guard = self.pool.pin_exclusive(old_next)?;
            PageHeader::read_mut(&mut *next_guard)?.previous_page = right_id;
        }

        Ok((separator_key, right_id))
    }

    fn split_leaf_via_scratch(
        &mut self,
        left_id: PageId,
        key: &[u8],
        val: &[u8],
        is_overflow: bool,
    ) -> Result<(StackKey, PageId), BTreeError> {
        let mut scratch_raw = RawPage::<SCRATCH_SIZE>::new();
        let mut scratch = {
            PageHeader::with_page_size(PageType::Leaf, SCRATCH_SIZE).write(&mut scratch_raw);
            LeafPage::open(&mut scratch_raw)?
        };

        let (old_prev, old_next) = {
            let left_guard = self.pool.pin_shared(left_id)?;
            let left = LeafPage::open(&*left_guard)?;
            let header = left.header();
            for (i, slot) in left.slots().iter().enumerate() {
                if slot.is_tombstone() {
                    continue;
                }

                scratch
                    .insert_entry(left.key_at(i), left.val_at(i), slot.is_overflow())
                    .expect("scratch page always fits");
            }
            (header.previous_page, header.next_page)
        };

        scratch.insert_entry(key, val, is_overflow)?;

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

        let right_id = self.pool.alloc(PageType::Leaf)?;
        {
            let (mut left_raw, mut right_raw) = self.pool.pin_two_exclusive(left_id, right_id)?;

            left_raw.fill(0);
            let mut left_header = PageHeader::with_page_size(PageType::Leaf, PAGE_SIZE);
            left_header.previous_page = old_prev;
            left_header.next_page = right_id;
            left_header.write(&mut *left_raw);

            right_raw.fill(0);
            let mut right_header = PageHeader::with_page_size(PageType::Leaf, PAGE_SIZE);
            right_header.previous_page = left_id;
            right_header.next_page = old_next;
            right_header.write(&mut *right_raw);

            let mut left = LeafPage::open(&mut *left_raw)?;
            for i in 0..mid {
                let ovf = scratch.read_slot(i).is_overflow();
                left.insert_entry(scratch.key_at(i), scratch.val_at(i), ovf)
                    .expect("left half must fit");
            }

            let mut right = LeafPage::open(&mut *right_raw)?;
            for i in mid..count {
                let ovf = scratch.read_slot(i).is_overflow();
                right
                    .insert_entry(scratch.key_at(i), scratch.val_at(i), ovf)
                    .expect("right half must fit");
            }
        }

        if old_next != NULL_PAGE_ID {
            let mut next_raw = self.pool.pin_exclusive(old_next)?;
            let next_header = PageHeader::read_mut(&mut *next_raw)?;
            next_header.previous_page = right_id;
        }

        Ok((separator_key, right_id))
    }

    fn split_internal(
        &mut self,
        left_id: PageId,
        separator_key: &[u8],
        right_child: PageId,
    ) -> Result<(StackKey, PageId), BTreeError> {
        let mut scratch_raw = RawPage::<SCRATCH_SIZE>::new();
        let mut scratch = {
            PageHeader::with_page_size(PageType::Internal, SCRATCH_SIZE).write(&mut scratch_raw);
            InternalPage::open(&mut scratch_raw)?
        };

        let old_leftmost = {
            let mut left_guard = self.pool.pin_exclusive(left_id)?;
            unswizzle_internal(&*self.pool, &mut left_guard)?;
            let left = InternalPage::open(&*left_guard)?;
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

        let right_id = self.pool.alloc(PageType::Internal)?;
        {
            let (mut left_raw, mut right_raw) = self.pool.pin_two_exclusive(left_id, right_id)?;
            unswizzle_internal(&*self.pool, &mut left_raw)?;

            left_raw.fill(0);
            let mut left_header = PageHeader::with_page_size(PageType::Internal, PAGE_SIZE);
            left_header.leftmost_child = old_leftmost;
            left_header.write(&mut *left_raw);

            right_raw.fill(0);
            let mut right_header = PageHeader::with_page_size(PageType::Internal, PAGE_SIZE);
            right_header.leftmost_child = right_leftmost;
            right_header.write(&mut *right_raw);

            let mut left = InternalPage::open(&mut *left_raw)?;
            for i in 0..mid {
                left.insert(scratch.key_at(i), scratch.child_at(i))
                    .expect("left half must fit");
            }

            let mut right = InternalPage::open(&mut *right_raw)?;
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
                let p_guard = self.pool.pin_shared(parent_id)?;
                let p = InternalPage::open(&*p_guard)?;
                (p.slot_count(), p.used_bytes())
            };

            if level == 0 {
                if slots == 0 {
                    let only_child = {
                        let mut p_guard = self.pool.pin_exclusive(parent_id)?;
                        unswizzle_internal(&*self.pool, &mut p_guard)?;
                        InternalPage::open(&*p_guard)?.leftmost_child()
                    };
                    self.set_root(only_child);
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
        let slot_count = {
            let p_guard = self.pool.pin_shared(parent_id)?;
            InternalPage::open(&*p_guard)?.slot_count()
        };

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
            let p_guard = self.pool.pin_shared(parent_id)?;
            let parent = InternalPage::open(&*p_guard)?;
            (
                self.pool.swip_page_id(parent.child_at_pos(sep_idx)),
                self.pool.swip_page_id(parent.child_at_pos(sep_idx + 1)),
                StackKey::new(parent.key_at(sep_idx))?,
            )
        };

        let (left_is_leaf, left_size) = {
            let lg = self.pool.pin_shared(left_id)?;
            match Page::open(&*lg)? {
                Page::Leaf(l) => (true, l.live_bytes()),
                Page::Internal(l) => (false, l.used_bytes()),
                Page::Meta(_) | Page::Overflow(_) => {
                    return Err(BTreeError::Page(PageError::InvalidPageType));
                }
            }
        };
        let (right_is_leaf, right_size) = {
            let rg = self.pool.pin_shared(right_id)?;
            match Page::open(&*rg)? {
                Page::Leaf(r) => (true, r.live_bytes()),
                Page::Internal(r) => (false, r.used_bytes()),
                Page::Meta(_) | Page::Overflow(_) => {
                    return Err(BTreeError::Page(PageError::InvalidPageType));
                }
            }
        };

        let fits = match (left_is_leaf, right_is_leaf) {
            (true, true) => left_size + right_size <= MERGE_LIMIT,
            (false, false) => left_size + right_size + SLOT_SIZE + sep.len() <= MERGE_LIMIT,
            _ => return Err(BTreeError::Page(PageError::CorruptedPage)),
        };

        if !fits {
            return Ok(false);
        }

        let leaf_next = {
            let (mut left_raw, mut right_raw) = self.pool.pin_two_exclusive(left_id, right_id)?;
            if !left_is_leaf {
                unswizzle_internal(&*self.pool, &mut left_raw)?;
                unswizzle_internal(&*self.pool, &mut right_raw)?;
            }

            match Page::open(&mut *left_raw)? {
                Page::Meta(_) | Page::Overflow(_) => {
                    return Err(BTreeError::Page(PageError::InvalidPageType));
                }
                Page::Leaf(mut left) => {
                    let right = LeafPage::open(&*right_raw)?;
                    left.compact();
                    for i in 0..right.slot_count() {
                        let slot = *right.read_slot(i);
                        if slot.is_tombstone() {
                            continue;
                        }
                        left.append_with_flags(right.key_at(i), right.val_at(i), slot.flags)
                            .expect("live bytes were checked to fit");
                    }
                    let next = right.header().next_page;
                    left.header_mut().next_page = next;
                    Some(next)
                }
                Page::Internal(mut left) => {
                    let right = InternalPage::open(&*right_raw)?;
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

        {
            let mut parent_guard = self.pool.pin_exclusive(parent_id)?;
            unswizzle_internal(&*self.pool, &mut parent_guard)?;
            InternalPage::open(&mut *parent_guard)?.delete_slot(sep_idx);
        }

        if let Some(next) = leaf_next {
            if next != NULL_PAGE_ID {
                let mut next_guard = self.pool.pin_exclusive(next)?;
                PageHeader::read_mut(&mut *next_guard)?.previous_page = left_id;
            }
        }

        self.pool.free(right_id)?;
        Ok(true)
    }
}

fn unswizzle_internal<S: PageStore>(
    pool: &BufferPool<S>,
    guard: &mut ExclusiveGuard<'_>,
) -> Result<(), BTreeError> {
    if guard.swizzled_children() == 0 {
        return Ok(());
    }
    let slot_count = InternalPage::open(&**guard)?.slot_count();
    for pos in (0..=slot_count).rev() {
        if guard.swizzled_children() == 0 {
            break;
        }
        let offset = InternalPage::open(&**guard)?.child_offset_at_pos(pos);
        pool.unswizzle_child(guard, offset)?;
    }
    Ok(())
}

fn write_overflow_chain<S: PageStore>(
    pool: &BufferPool<S>,
    val: &[u8],
) -> Result<OverflowRef, BTreeError> {
    const CHUNK: usize = OverflowPage::<&RawPage>::USABLE;
    const BULK_THRESHOLD: usize = 32;

    let total_len = val.len() as u64;
    let total_chunks = val.len().div_ceil(CHUNK);

    let mut tail_next = NULL_PAGE_ID;
    let mut freelist_used = 0usize;

    if pool.metadata().freelist_count > 0 {
        for chunk in val.chunks(CHUNK).rev() {
            let Some(mut guard) = pool
                .try_alloc_freelist_pinned(PageType::Overflow)
                .inspect_err(|_| {
                    let _ = free_overflow_chain(pool, tail_next);
                })?
            else {
                break;
            };
            OverflowPage::init(&mut *guard, tail_next, chunk);
            tail_next = guard.page_id();
            freelist_used += 1;
        }
    }

    let remaining_chunks = total_chunks - freelist_used;
    if remaining_chunks == 0 {
        return Ok(OverflowRef {
            total_len,
            head: tail_next,
        });
    }

    let remaining_bytes = if freelist_used == 0 {
        val
    } else {
        &val[..remaining_chunks * CHUNK]
    };

    if remaining_chunks >= BULK_THRESHOLD {
        let start_pid = match pool.alloc_contiguous_pages(remaining_chunks as u64) {
            Ok(id) => id,
            Err(e) => {
                let _ = free_overflow_chain(pool, tail_next);
                return Err(e.into());
            }
        };

        if let Err(e) = pool.write_bulk_overflow(start_pid, tail_next, remaining_bytes, CHUNK) {
            for offset in 0..remaining_chunks as u64 {
                let _ = pool.free(start_pid + offset);
            }
            let _ = free_overflow_chain(pool, tail_next);
            return Err(e.into());
        }

        return Ok(OverflowRef {
            total_len,
            head: start_pid,
        });
    }

    for chunk in remaining_bytes.chunks(CHUNK).rev() {
        let mut guard = match pool.alloc_pinned(PageType::Overflow) {
            Ok(g) => g,
            Err(e) => {
                let _ = free_overflow_chain(pool, tail_next);
                return Err(e.into());
            }
        };
        OverflowPage::init(&mut *guard, tail_next, chunk);
        tail_next = guard.page_id();
    }

    Ok(OverflowRef {
        total_len,
        head: tail_next,
    })
}

fn write_overflow_stream<S: PageStore>(
    pool: &BufferPool<S>,
    total_len: u64,
    reader: &mut impl io::Read,
) -> Result<OverflowRef, BTreeError> {
    const CHUNK: usize = OverflowPage::<&RawPage>::USABLE;
    const BULK_THRESHOLD: usize = 32;

    let total_chunks = usize::try_from(total_len.div_ceil(CHUNK as u64))
        .map_err(|_| BTreeError::Page(PageError::EntryTooLarge))?;

    let mut head = NULL_PAGE_ID;
    let mut prev_guard: Option<ExclusiveGuard<'_>> = None;
    let mut freelist_used = 0usize;
    let mut remaining = total_len;
    let mut chunk_buf = [0u8; CHUNK];

    if pool.metadata().freelist_count > 0 {
        while freelist_used < total_chunks {
            let Some(mut guard) = pool.try_alloc_freelist_pinned(PageType::Overflow)? else {
                break;
            };
            let take = remaining.min(CHUNK as u64) as usize;
            if let Err(e) = reader.read_exact(&mut chunk_buf[..take]) {
                let pid = guard.page_id();
                drop(guard);
                drop(prev_guard);
                let _ = pool.free(pid);
                if head != NULL_PAGE_ID {
                    let _ = free_overflow_chain(pool, head);
                }
                return Err(BufferError::Io(e).into());
            }

            let pid = guard.page_id();
            OverflowPage::init(&mut *guard, NULL_PAGE_ID, &chunk_buf[..take]);
            if let Some(mut prev) = prev_guard.take() {
                OverflowPage(&mut *prev).header_mut().next_page = pid;
            } else {
                head = pid;
            }
            prev_guard = Some(guard);
            freelist_used += 1;
            remaining -= take as u64;
        }
    }

    let remaining_chunks = total_chunks - freelist_used;
    if remaining_chunks == 0 {
        return Ok(OverflowRef { total_len, head });
    }

    if remaining_chunks >= BULK_THRESHOLD {
        let start_pid = match pool.alloc_contiguous_pages(remaining_chunks as u64) {
            Ok(id) => id,
            Err(e) => {
                drop(prev_guard);
                if head != NULL_PAGE_ID {
                    let _ = free_overflow_chain(pool, head);
                }
                return Err(e.into());
            }
        };

        if let Err(e) =
            pool.write_bulk_overflow_reader(start_pid, NULL_PAGE_ID, remaining, CHUNK, reader)
        {
            drop(prev_guard);
            if head != NULL_PAGE_ID {
                let _ = free_overflow_chain(pool, head);
            }
            return Err(e.into());
        }

        if let Some(mut prev) = prev_guard.take() {
            OverflowPage(&mut *prev).header_mut().next_page = start_pid;
        } else {
            head = start_pid;
        }
        return Ok(OverflowRef { total_len, head });
    }

    for _ in 0..remaining_chunks {
        let take = remaining.min(CHUNK as u64) as usize;
        if let Err(e) = reader.read_exact(&mut chunk_buf[..take]) {
            drop(prev_guard);
            if head != NULL_PAGE_ID {
                let _ = free_overflow_chain(pool, head);
            }
            return Err(BufferError::Io(e).into());
        }
        let mut guard = match pool.alloc_pinned(PageType::Overflow) {
            Ok(g) => g,
            Err(e) => {
                drop(prev_guard);
                if head != NULL_PAGE_ID {
                    let _ = free_overflow_chain(pool, head);
                }
                return Err(e.into());
            }
        };
        let pid = guard.page_id();
        OverflowPage::init(&mut *guard, NULL_PAGE_ID, &chunk_buf[..take]);
        if let Some(mut prev) = prev_guard.take() {
            OverflowPage(&mut *prev).header_mut().next_page = pid;
        } else {
            head = pid;
        }
        prev_guard = Some(guard);
        remaining -= take as u64;
    }

    Ok(OverflowRef { total_len, head })
}

fn read_overflow_chain<S: PageStore>(
    pool: &BufferPool<S>,
    ovf: OverflowRef,
) -> Result<Vec<u8>, BTreeError> {
    let total =
        usize::try_from(ovf.total_len).map_err(|_| BTreeError::Page(PageError::CorruptedPage))?;
    let mut out = Vec::with_capacity(total);
    let mut curr = ovf.head;
    let mut remaining = total;
    let limit = pool.page_count();
    let mut hops = 0u64;

    while remaining > 0 {
        hops += 1;
        if curr == NULL_PAGE_ID || curr >= limit || hops > limit {
            return Err(BTreeError::Page(PageError::CorruptedPage));
        }
        let guard = pool.pin_shared(curr)?;
        let page = OverflowPage::open(&*guard)?;
        let take = remaining.min(OverflowPage::<&RawPage>::USABLE);
        out.extend_from_slice(page.payload(take));
        remaining -= take;
        curr = page.header().next_page;
    }

    if curr != NULL_PAGE_ID {
        return Err(BTreeError::Page(PageError::CorruptedPage));
    }
    Ok(out)
}

fn collect_overflow_chain<S: PageStore>(
    pool: &BufferPool<S>,
    head: PageId,
    out: &mut Vec<PageId>,
) -> Result<(), BTreeError> {
    let limit = pool.page_count();
    let mut curr = head;
    while curr != NULL_PAGE_ID {
        if page::is_meta_page(curr) || curr >= limit || out.len() as u64 >= limit {
            return Err(BTreeError::Page(PageError::CorruptedPage));
        }
        out.push(curr);
        let guard = pool.pin_shared(curr)?;
        let page = OverflowPage::open(&*guard)?;
        curr = page.header().next_page;
    }
    Ok(())
}

fn free_overflow_chain<S: PageStore>(pool: &BufferPool<S>, head: PageId) -> Result<(), BTreeError> {
    let mut ids = Vec::new();
    collect_overflow_chain(pool, head, &mut ids)?;
    for id in ids {
        pool.free(id)?;
    }
    Ok(())
}

pub struct BTreeIter<'a, S: PageStore, K: ?Sized, R> {
    pool: &'a BufferPool<S>,
    buf: VecDeque<(Vec<u8>, Vec<u8>)>,
    next_leaf: PageId,
    hops: u64,
    finished: bool,
    range: R,
    err: Option<BTreeError>,
    _marker: PhantomData<K>,
}

impl<'a, S, K, R> BTreeIter<'a, S, K, R>
where
    S: PageStore,
    K: AsRef<[u8]> + ?Sized,
    R: RangeBounds<K>,
{
    fn drain_leaf(&mut self, guard: SharedGuard<'a>, start_slot: usize) -> Result<(), BTreeError> {
        let header = PageHeader::read(&*guard)?;
        self.next_leaf = header.next_page;

        let Page::Leaf(leaf) = Page::open(&*guard)? else {
            return Err(BTreeError::Page(PageError::InvalidPageType));
        };

        let slot_count = leaf.slot_count();
        for idx in start_slot..slot_count {
            let Some((k, v, is_overflow)) = leaf.entry_at_with_flags(idx) else {
                continue;
            };
            let in_end = match self.range.end_bound() {
                Bound::Included(end) => k <= end.as_ref(),
                Bound::Excluded(end) => k < end.as_ref(),
                Bound::Unbounded => true,
            };
            if !in_end {
                self.finished = true;
                return Ok(());
            }
            let val = if is_overflow {
                let ovf = OverflowRef::from_bytes(v)?;
                read_overflow_chain(self.pool, ovf)?
            } else {
                v.to_vec()
            };

            self.buf.push_back((k.to_vec(), val));
        }

        if self.next_leaf == NULL_PAGE_ID {
            self.finished = true;
        }
        Ok(())
    }

    fn refill(&mut self) -> Result<(), BTreeError> {
        while self.buf.is_empty() && !self.finished {
            if self.next_leaf == NULL_PAGE_ID {
                self.finished = true;
                return Ok(());
            }
            self.hops += 1;
            if self.hops > self.pool.page_count() {
                return Err(BTreeError::Page(PageError::CorruptedPage));
            }
            let guard = self.pool.pin_shared(self.next_leaf)?;
            self.drain_leaf(guard, 0)?;
        }
        Ok(())
    }
}

impl<M, K, R> Iterator for BTreeIter<'_, M, K, R>
where
    M: PageStore,
    K: AsRef<[u8]> + ?Sized,
    R: RangeBounds<K>,
{
    type Item = Result<(Vec<u8>, Vec<u8>), BTreeError>;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(e) = self.err.take() {
            return Some(Err(e));
        }
        if self.buf.is_empty() {
            if let Err(e) = self.refill() {
                self.finished = true;
                return Some(Err(e));
            }
        }
        self.buf.pop_front().map(Ok)
    }
}

impl<'a, S: PageStore + 'a, P: Deref<Target = BufferPool<S>>> IntoIterator for &'a BTree<P> {
    type Item = Result<(Vec<u8>, Vec<u8>), BTreeError>;
    type IntoIter = BTreeIter<'a, S, [u8], RangeFull>;

    fn into_iter(self) -> Self::IntoIter {
        match self.scan::<[u8], _>(..) {
            Ok(iter) => iter,
            Err(err) => BTreeIter {
                pool: &*self.pool,
                buf: VecDeque::new(),
                next_leaf: NULL_PAGE_ID,
                hops: 0,
                finished: true,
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
    use crate::page::MemoryStore;
    use std::collections::BTreeMap;

    fn init() -> (
        BTree<Box<BufferPool<MemoryStore>>>,
        BTreeMap<Vec<u8>, Vec<u8>>,
    ) {
        let pool = Box::new(BufferPool::open(MemoryStore::new(), 64).unwrap());
        let root = pool.catalog_root();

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

        assert_eq!(
            btree.get(b"hello").unwrap().as_deref(),
            Some(b"world".as_slice())
        );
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
