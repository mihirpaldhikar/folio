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
mod frame;
mod guard;
mod latch;
mod swip;

use crate::page;
use crate::page::{
    INITIAL_CATALOG_ROOT, META_PAGE_A, META_PAGE_B, MetaData, MetaPage, NULL_PAGE_ID,
    PAGE_HEADER_SIZE, PAGE_SIZE, PageError, PageHeader, PageId, PageStore, PageType, RawPage,
};
use crate::pool::frame::{BufferFrame, FrameState, ParentSwip};
pub(crate) use crate::pool::guard::{ExclusiveGuard, SharedGuard, TreeValueGuard, ValueGuard};
use crate::pool::swip::Swip;
use hashbrown::HashMap;
use parking_lot::Mutex;
use rustc_hash::FxHasher;
use std::collections::VecDeque;
use std::hash::BuildHasherDefault;
use std::ops::{Deref, DerefMut};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

const ROOT_CACHE_SIZE: usize = 64;

#[repr(align(64))]
struct CachePadded<T>(T);

impl<T> Deref for CachePadded<T> {
    type Target = T;
    #[inline(always)]
    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T> DerefMut for CachePadded<T> {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut T {
        &mut self.0
    }
}

#[derive(Debug, thiserror::Error)]
pub enum BufferError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Page(#[from] PageError),
    #[error("no free frames available")]
    NoFreeFrames,
    #[error("page {0} is out of bounds")]
    PageOutOfBounds(PageId),
    #[error("page {0} is still pinned")]
    PageStillPinned(PageId),
    #[error("invalid swip offset {0}")]
    InvalidSwipOffset(usize),
}

#[derive(Debug, Default, Clone, Copy)]
pub struct PoolStats {
    pub capacity: usize,
    pub free_frames: usize,
    pub hot_frames: usize,
    pub cool_frames: usize,
    pub soft_hits: u64,
    pub hard_misses: u64,
    pub evictions: u64,
}

struct PoolState {
    free_frames: Vec<usize>,
    hot_table: HashMap<PageId, usize, BuildHasherDefault<FxHasher>>,
    cool_table: HashMap<PageId, usize, BuildHasherDefault<FxHasher>>,
    cool_queue: VecDeque<(usize, u64)>,
    cool_target: usize,
    meta: MetaData,
    meta_dirty: bool,
    soft_hits: u64,
    hard_misses: u64,
    evictions: u64,
    rng_state: u64,
}

impl PoolState {
    #[inline]
    fn rng_next(&mut self) -> u64 {
        let mut x = self.rng_state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng_state = x;
        x
    }
}

/// Buffer pool manages the pages and keeps track of the freelist.
/// A freelist is a list of page ids which were freed that can be reused to store data.
pub struct BufferPool<S: PageStore> {
    medium: S,
    frames: Box<[BufferFrame]>,
    watt_tick_interval: u64,
    write_weight: f32,
    watt_clock: CachePadded<AtomicU32>,
    root_cache: CachePadded<[AtomicU64; ROOT_CACHE_SIZE]>,
    watt_ops: CachePadded<AtomicU64>,
    state: CachePadded<Mutex<PoolState>>,
    freelist_lock: CachePadded<Mutex<()>>,
}

impl<S: PageStore> BufferPool<S> {
    pub fn open(store: S, capacity: usize) -> Result<Self, BufferError> {
        Self::open_with_write_weight(store, capacity, 2.0)
    }

    pub fn open_with_write_weight(
        store: S,
        capacity: usize,
        write_weight: f32,
    ) -> Result<Self, BufferError> {
        assert!(
            capacity >= 4,
            "buffer pool capacity must be at least 4 frames"
        );
        assert!(
            write_weight >= 0.0 && write_weight.is_finite(),
            "write_weight must be finite and non-negative"
        );

        let frames: Box<[BufferFrame]> = (0..capacity).map(BufferFrame::new).collect();
        let cool_target = (capacity / 20).clamp(1, 64);

        let existing_pages = store.page_count();
        let (meta, meta_dirty, init_catalog) = if existing_pages == 0 {
            let start = store.allocate_pages(3)?;
            debug_assert_eq!(start, 0);

            let mut m = MetaData::new::<PAGE_SIZE>();
            debug_assert_eq!(m.catalog_root, INITIAL_CATALOG_ROOT);
            debug_assert_eq!(m.page_count, 3);
            m.sequence = 1;
            m.check_invariants()?;

            let mut raw = RawPage::new();
            MetaPage::create(&mut raw, m);
            raw.update_checksum();
            store.write_page(Self::meta_slot_for_sequence(m.sequence), &raw)?;

            (m, true, true)
        } else {
            let m = Self::load_latest_meta(&store)?;
            assert!(
                existing_pages >= m.page_count,
                "medium page count ({existing_pages}) < metadata ({})",
                m.page_count
            );
            (m, false, false)
        };

        let free_frames: Vec<usize> = (0..capacity).rev().collect();
        let pool = Self {
            medium: store,
            frames,
            watt_tick_interval: (capacity as u64 / 8).max(1),
            write_weight,
            watt_clock: CachePadded(AtomicU32::new(1)),
            root_cache: CachePadded([const { AtomicU64::new(0) }; ROOT_CACHE_SIZE]),
            watt_ops: CachePadded(AtomicU64::new(0)),
            state: CachePadded(Mutex::new(PoolState {
                free_frames,
                rng_state: 0x9E37_79B9_7F4A_7C15,
                hot_table: HashMap::with_capacity_and_hasher(
                    capacity,
                    BuildHasherDefault::default(),
                ),
                cool_table: HashMap::with_capacity_and_hasher(
                    cool_target * 2,
                    BuildHasherDefault::default(),
                ),
                cool_queue: VecDeque::with_capacity(cool_target * 2),
                cool_target,
                meta,
                meta_dirty,
                soft_hits: 0,
                hard_misses: 0,
                evictions: 0,
            })),
            freelist_lock: CachePadded(Mutex::new(())),
        };

        if init_catalog {
            {
                let mut cat = pool.pin_exclusive_new(pool.catalog_root())?;
                PageHeader::new(PageType::Leaf).write(&mut *cat);
            }
            pool.commit()?;
        }

        Ok(pool)
    }

    pub fn alloc(&self, page_type: PageType) -> Result<PageId, BufferError> {
        Ok(self.alloc_pinned(page_type)?.page_id())
    }

    pub fn free(&self, page_id: PageId) -> Result<(), BufferError> {
        assert_ne!(page_id, NULL_PAGE_ID, "cannot free NULL_PAGE_ID");
        assert!(!page::is_meta_page(page_id), "cannot free the meta page");

        let _fl = self.freelist_lock.lock();

        let (catalog_root, next_head) = {
            let st = self.state.lock();
            (st.meta.catalog_root, st.meta.freelist_head)
        };
        assert_ne!(page_id, catalog_root, "cannot free the catalog root");

        let mut page = self.pin_exclusive(page_id)?;
        if page.frame.swizzled_children.load(Ordering::Acquire) > 0 {
            return Err(BufferError::PageStillPinned(page_id));
        }

        self.invalidate_root_cache(page_id, page.frame);
        self.detach_from_parent(page.frame);

        let header = PageHeader::read_mut(&mut *page)?;
        assert_ne!(
            header.page_type(),
            PageType::Free,
            "double free on page id {page_id}"
        );
        header.page_type = PageType::Free as u8;
        header.next_page = next_head;
        header.previous_page = NULL_PAGE_ID;

        let mut st = self.state.lock();
        st.meta.freelist_head = page_id;
        st.meta.freelist_count += 1;
        st.meta_dirty = true;
        Ok(())
    }

    pub fn commit(&self) -> Result<(), BufferError> {
        const COMMIT_BATCH: usize = 64;

        let mut child_patches: HashMap<usize, Vec<(usize, PageId)>> = HashMap::new();
        {
            let _st = self.state.lock();
            for f in self.frames.iter() {
                if f.state() == FrameState::Hot {
                    if let Some(p) = unsafe { *f.parent.get() } {
                        if self.frames[p.frame_idx as usize]
                            .dirty
                            .load(Ordering::Acquire)
                        {
                            child_patches
                                .entry(p.frame_idx as usize)
                                .or_default()
                                .push((p.byte_offset as usize, f.page_id()));
                        }
                    }
                }
            }
        }

        let mut batch: Vec<(PageId, RawPage)> = Vec::with_capacity(COMMIT_BATCH);
        let mut flushed_frames: Vec<usize> = Vec::with_capacity(COMMIT_BATCH);

        let flush_batch = |batch: &mut Vec<(PageId, RawPage)>,
                           flushed: &mut Vec<usize>|
         -> Result<(), BufferError> {
            if batch.is_empty() {
                return Ok(());
            }
            batch.sort_unstable_by_key(|&(pid, _)| pid);
            let refs: Vec<(PageId, &RawPage)> = batch.iter().map(|(pid, p)| (*pid, p)).collect();
            self.medium.write_pages(&refs)?;
            for &idx in flushed.iter() {
                self.frames[idx].dirty.store(false, Ordering::Release);
            }
            batch.clear();
            flushed.clear();
            Ok(())
        };

        for f in self.frames.iter() {
            if !f.dirty.load(Ordering::Acquire) {
                continue;
            }
            f.latch.lock_shared();
            if f.dirty.load(Ordering::Acquire) && f.state() != FrameState::Free {
                let page_id = f.page_id();
                let data = unsafe { &*f.data.get() };
                let mut copy = RawPage::new();
                copy.copy_from_slice(&**data);
                if let Some(patches) = child_patches.get(&f.index) {
                    for &(offset, child_pid) in patches {
                        let _ = write_swip_raw(&mut copy, offset, Swip::from_page_id(child_pid));
                    }
                }
                PageHeader::read_mut(&mut copy)?.page_lsn = f.page_lsn.load(Ordering::Acquire);
                copy.update_checksum();
                batch.push((page_id, copy));
                flushed_frames.push(f.index);
            }
            f.latch.unlock_shared();

            if batch.len() >= COMMIT_BATCH {
                flush_batch(&mut batch, &mut flushed_frames)?;
            }
        }
        flush_batch(&mut batch, &mut flushed_frames)?;

        {
            let mut st = self.state.lock();
            if st.meta_dirty {
                st.meta.sequence += 1;
                st.meta.check_invariants()?;
                let mut meta_raw = RawPage::new();
                MetaPage::create(&mut meta_raw, st.meta);
                meta_raw.update_checksum();
                let target = Self::meta_slot_for_sequence(st.meta.sequence);
                self.medium.write_page(target, &meta_raw)?;
                st.meta_dirty = false;
            }
        }

        self.medium.sync()?;
        Ok(())
    }

    pub fn page_count(&self) -> u64 {
        self.state.lock().meta.page_count
    }

    pub fn stats(&self) -> PoolStats {
        let st = self.state.lock();
        PoolStats {
            capacity: self.frames.len(),
            free_frames: st.free_frames.len(),
            hot_frames: st.hot_table.len(),
            cool_frames: st.cool_table.len(),
            soft_hits: st.soft_hits,
            hard_misses: st.hard_misses,
            evictions: st.evictions,
        }
    }
}

impl<S: PageStore> BufferPool<S> {
    pub(crate) fn try_alloc_freelist_pinned(
        &self,
        page_type: PageType,
    ) -> Result<Option<ExclusiveGuard<'_>>, BufferError> {
        assert!(!matches!(page_type, PageType::Free | PageType::Meta));
        let _fl = self.freelist_lock.lock();
        let head = self.state.lock().meta.freelist_head;
        if head == NULL_PAGE_ID {
            return Ok(None);
        }

        let mut page = self.pin_exclusive(head)?;
        let next = {
            let old = PageHeader::read(&*page)?;
            assert_eq!(
                old.page_type(),
                PageType::Free,
                "freelist corrupted at {head}"
            );
            old.next_page
        };
        page.fill(0);
        PageHeader::new(page_type).write(&mut *page);

        {
            let mut st = self.state.lock();
            st.meta.freelist_head = next;
            st.meta.freelist_count -= 1;
            st.meta_dirty = true;
        }
        Ok(Some(page))
    }

    pub(crate) fn alloc_pinned(
        &self,
        page_type: PageType,
    ) -> Result<ExclusiveGuard<'_>, BufferError> {
        assert!(!matches!(page_type, PageType::Free | PageType::Meta));
        let _fl = self.freelist_lock.lock();
        let head = self.state.lock().meta.freelist_head;

        if head != NULL_PAGE_ID {
            let mut page = self.pin_exclusive(head)?;
            let next = {
                let old = PageHeader::read(&*page)?;
                assert_eq!(
                    old.page_type(),
                    PageType::Free,
                    "freelist corrupted at {head}"
                );
                old.next_page
            };
            page.fill(0);
            PageHeader::new(page_type).write(&mut *page);

            let mut st = self.state.lock();
            st.meta.freelist_head = next;
            st.meta.freelist_count -= 1;
            st.meta_dirty = true;
            return Ok(page);
        }

        let id = self.medium.allocate_page()?;
        assert_ne!(id, NULL_PAGE_ID);
        assert_eq!(id & Swip::UNSWIZZLED_BIT, 0);
        {
            let mut st = self.state.lock();
            st.meta.page_count += 1;
            st.meta_dirty = true;
        }
        let mut page = self.pin_exclusive_new(id)?;
        page.fill(0);
        PageHeader::new(page_type).write(&mut *page);
        Ok(page)
    }

    pub(crate) fn alloc_contiguous_pages(&self, count: u64) -> Result<PageId, BufferError> {
        assert!(count > 0);
        let _fl = self.freelist_lock.lock();
        let start_id = self.medium.allocate_pages(count)?;
        let last_id = start_id + count - 1;
        assert_ne!(last_id, NULL_PAGE_ID);
        assert_eq!(last_id & Swip::UNSWIZZLED_BIT, 0);

        let mut st = self.state.lock();
        st.meta.page_count += count;
        st.meta_dirty = true;
        Ok(start_id)
    }

    pub(crate) fn write_bulk_overflow(
        &self,
        start_pid: PageId,
        tail_next: PageId,
        bytes: &[u8],
        chunk_size: usize,
    ) -> Result<(), BufferError> {
        const BATCH: usize = 64;
        let total_pages = bytes.len().div_ceil(chunk_size);
        let mut staging: Vec<(PageId, RawPage)> = Vec::with_capacity(BATCH.min(total_pages));

        for (i, chunk) in bytes.chunks(chunk_size).enumerate() {
            let pid = start_pid + i as u64;
            let next_page = if i + 1 < total_pages {
                pid + 1
            } else {
                tail_next
            };

            let mut raw = RawPage::new();
            let mut hdr = PageHeader::with_page_size(PageType::Overflow, PAGE_SIZE);
            hdr.next_page = next_page;
            hdr.write(&mut raw);
            raw[PAGE_HEADER_SIZE..PAGE_HEADER_SIZE + chunk.len()].copy_from_slice(chunk);
            raw.update_checksum();
            staging.push((pid, raw));

            if staging.len() >= BATCH {
                let refs: Vec<(PageId, &RawPage)> =
                    staging.iter().map(|(id, p)| (*id, p)).collect();
                self.medium.write_pages(&refs)?;
                staging.clear();
            }
        }

        if !staging.is_empty() {
            let refs: Vec<(PageId, &RawPage)> = staging.iter().map(|(id, p)| (*id, p)).collect();
            self.medium.write_pages(&refs)?;
        }

        Ok(())
    }

    pub(crate) fn write_bulk_overflow_reader(
        &self,
        start_pid: PageId,
        tail_next: PageId,
        total_bytes: u64,
        chunk_size: usize,
        reader: &mut impl std::io::Read,
    ) -> Result<(), BufferError> {
        const BATCH: usize = 64;
        let total_pages = usize::try_from(total_bytes.div_ceil(chunk_size as u64))
            .map_err(|_| BufferError::Page(PageError::EntryTooLarge))?;
        let mut staging: Vec<(PageId, RawPage)> = Vec::with_capacity(BATCH.min(total_pages));
        let mut remaining = total_bytes;
        let mut flushed_pages = 0usize;

        let res: Result<(), BufferError> = (|| {
            for i in 0..total_pages {
                let pid = start_pid + i as u64;
                let next_page = if i + 1 < total_pages {
                    pid + 1
                } else {
                    tail_next
                };

                let take = remaining.min(chunk_size as u64) as usize;
                let mut raw = RawPage::new();
                let mut hdr = PageHeader::with_page_size(PageType::Overflow, PAGE_SIZE);
                hdr.next_page = next_page;
                hdr.write(&mut raw);

                reader.read_exact(&mut raw[PAGE_HEADER_SIZE..PAGE_HEADER_SIZE + take])?;
                raw.update_checksum();
                remaining -= take as u64;

                staging.push((pid, raw));

                if staging.len() >= BATCH {
                    let refs: Vec<(PageId, &RawPage)> =
                        staging.iter().map(|(id, p)| (*id, p)).collect();
                    self.medium.write_pages(&refs)?;
                    flushed_pages += staging.len();
                    staging.clear();
                }
            }

            if !staging.is_empty() {
                let refs: Vec<(PageId, &RawPage)> =
                    staging.iter().map(|(id, p)| (*id, p)).collect();
                self.medium.write_pages(&refs)?;
                flushed_pages += staging.len();
                staging.clear();
            }

            Ok(())
        })();

        if res.is_err() {
            for offset in 0..flushed_pages as u64 {
                let _ = self.free(start_pid + offset);
            }
            let _ = self.free_unwritten_range(
                start_pid + flushed_pages as u64,
                total_pages as u64 - flushed_pages as u64,
            );
        }

        res
    }

    fn free_unwritten_range(&self, start_pid: PageId, count: u64) -> Result<(), BufferError> {
        if count == 0 {
            return Ok(());
        }
        const BATCH: usize = 64;
        let _fl = self.freelist_lock.lock();
        let old_head = self.state.lock().meta.freelist_head;

        let mut staging: Vec<(PageId, RawPage)> = Vec::with_capacity(BATCH.min(count as usize));
        for i in 0..count {
            let pid = start_pid + i;
            let next = if i + 1 < count { pid + 1 } else { old_head };
            let mut raw = RawPage::new();
            let mut hdr = PageHeader::new(PageType::Free);
            hdr.next_page = next;
            hdr.previous_page = NULL_PAGE_ID;
            hdr.write(&mut raw);
            raw.update_checksum();
            staging.push((pid, raw));

            if staging.len() >= BATCH {
                let refs: Vec<(PageId, &RawPage)> =
                    staging.iter().map(|(id, p)| (*id, p)).collect();
                self.medium.write_pages(&refs)?;
                staging.clear();
            }
        }
        if !staging.is_empty() {
            let refs: Vec<(PageId, &RawPage)> = staging.iter().map(|(id, p)| (*id, p)).collect();
            self.medium.write_pages(&refs)?;
        }

        let mut st = self.state.lock();
        st.meta.freelist_head = start_pid;
        st.meta.freelist_count += count;
        st.meta_dirty = true;
        Ok(())
    }
}

impl<S: PageStore> BufferPool<S> {
    pub(crate) fn metadata(&self) -> MetaData {
        self.state.lock().meta
    }

    pub(crate) fn catalog_root(&self) -> PageId {
        self.state.lock().meta.catalog_root
    }

    pub(crate) fn set_catalog_root(&self, root: PageId) {
        let mut st = self.state.lock();
        assert!(!page::is_meta_page(root) && root < st.meta.page_count);
        st.meta.catalog_root = root;
        st.meta_dirty = true;
    }

    pub(crate) fn next_tree_id(&self) -> u64 {
        let mut st = self.state.lock();
        let id = st.meta.next_tree_id;
        st.meta.next_tree_id += 1;
        st.meta_dirty = true;
        id
    }
}

impl<S: PageStore> BufferPool<S> {
    pub(crate) fn pin_shared(&self, page_id: PageId) -> Result<SharedGuard<'_>, BufferError> {
        let frame = self.fetch_frame(page_id)?;
        Ok(SharedGuard { frame })
    }

    pub(crate) fn pin_exclusive(&self, page_id: PageId) -> Result<ExclusiveGuard<'_>, BufferError> {
        let frame = self.fetch_frame_exclusive(page_id)?;
        Ok(ExclusiveGuard { frame })
    }

    pub(crate) fn pin_two_exclusive(
        &self,
        page_a: PageId,
        page_b: PageId,
    ) -> Result<(ExclusiveGuard<'_>, ExclusiveGuard<'_>), BufferError> {
        assert_ne!(page_a, page_b, "page id must be different");
        if page_a < page_b {
            let ga = self.pin_exclusive(page_a)?;
            let gb = self.pin_exclusive(page_b)?;
            Ok((ga, gb))
        } else {
            let gb = self.pin_exclusive(page_b)?;
            let ga = self.pin_exclusive(page_a)?;
            Ok((ga, gb))
        }
    }
}

impl<S: PageStore> BufferPool<S> {
    #[inline]
    fn watt_now(&self) -> u32 {
        self.watt_clock.load(Ordering::Relaxed)
    }

    #[inline]
    fn watt_tick(&self) {
        let n = self.watt_ops.fetch_add(1, Ordering::Relaxed) + 1;
        if n % self.watt_tick_interval == 0 {
            let _ = self
                .watt_clock
                .try_update(Ordering::Release, Ordering::Relaxed, |c| {
                    Some(if c == u32::MAX { 1 } else { c + 1 })
                });
        }
    }

    pub(crate) fn unswizzle_child(
        &self,
        parent: &mut ExclusiveGuard<'_>,
        byte_offset: usize,
    ) -> Result<PageId, BufferError> {
        let swip = read_swip(&**parent, byte_offset)?;
        let Some(frame_ptr) = swip.as_frame() else {
            return Ok(swip.as_page_id().unwrap_or(NULL_PAGE_ID));
        };

        let child = unsafe { frame_ptr.as_ref() };
        let _st = self.state.lock();
        let child_page_id = child.page_id();
        write_swip_raw(
            unsafe { &mut *parent.frame.data.get() },
            byte_offset,
            Swip::from_page_id(child_page_id),
        )?;
        unsafe { *child.parent.get() = None };
        parent
            .frame
            .swizzled_children
            .fetch_sub(1, Ordering::AcqRel);
        Ok(child_page_id)
    }
}

impl<S: PageStore> BufferPool<S> {
    #[inline]
    fn latch_frame(frame: &BufferFrame, exclusive: bool) {
        if exclusive {
            frame.latch.lock_exclusive();
        } else {
            frame.latch.lock_shared();
        }
    }

    #[inline]
    fn unlock_frame(frame: &BufferFrame, exclusive: bool) {
        if exclusive {
            frame.latch.unlock_exclusive();
        } else {
            frame.latch.unlock_shared();
        }
    }
}

impl<S: PageStore> BufferPool<S> {
    fn load_latest_meta(store: &S) -> Result<MetaData, BufferError> {
        let mut best: Option<MetaData> = None;

        for meta_pid in [META_PAGE_A, META_PAGE_B] {
            let mut raw = RawPage::new();
            if store.read_page(meta_pid, &mut raw).is_err() {
                continue;
            }
            if raw.verify_checksum().is_err() {
                continue;
            }
            let Ok(mut page) = MetaPage::open(&raw) else {
                continue;
            };
            let meta = *page.metadata();
            if meta.check_invariants().is_err() {
                continue;
            }
            if best.map_or(true, |cur| meta.sequence > cur.sequence) {
                best = Some(meta);
            }
        }

        best.ok_or(BufferError::Page(PageError::CorruptedPage))
    }

    #[inline]
    fn meta_slot_for_sequence(sequence: u64) -> PageId {
        if (sequence & 1) == 0 {
            META_PAGE_A
        } else {
            META_PAGE_B
        }
    }

    fn fetch_frame(&self, page_id: PageId) -> Result<&BufferFrame, BufferError> {
        self.fetch_frame_inner(page_id, false)
    }

    fn fetch_frame_exclusive(&self, page_id: PageId) -> Result<&BufferFrame, BufferError> {
        self.fetch_frame_inner(page_id, true)
    }

    fn pin_exclusive_new(&self, page_id: PageId) -> Result<ExclusiveGuard<'_>, BufferError> {
        let frame_idx = self.acquire_free_frame()?;
        let frame = &self.frames[frame_idx];
        frame.latch.lock_exclusive();

        self.watt_tick();
        frame.watt_reset(self.watt_now(), true);

        {
            let mut st = self.state.lock();
            frame.set_page_id(page_id);
            frame.set_state(FrameState::Hot);
            unsafe { *frame.parent.get() = None };
            frame.dirty.store(true, Ordering::Release);
            frame.page_lsn.store(0, Ordering::Release);
            frame.swizzled_children.store(0, Ordering::Release);
            st.hot_table.insert(page_id, frame_idx);
        }

        Ok(ExclusiveGuard { frame })
    }

    fn fetch_frame_inner(
        &self,
        page_id: PageId,
        exclusive: bool,
    ) -> Result<&BufferFrame, BufferError> {
        debug_assert!(
            !page::is_meta_page(page_id),
            "page 0 is only accessed through the pool's meta API"
        );

        loop {
            let mut st = self.state.lock();
            if page_id >= st.meta.page_count {
                return Err(BufferError::PageOutOfBounds(page_id));
            }

            if let Some(&idx) = st.hot_table.get(&page_id) {
                let frame = &self.frames[idx];
                drop(st);
                Self::latch_frame(frame, exclusive);
                if frame.state() == FrameState::Hot && frame.page_id() == page_id {
                    let now = self.watt_now();
                    if exclusive {
                        frame.track_write(now);
                    } else {
                        frame.track_access(now);
                    }
                    return Ok(frame);
                }
                Self::unlock_frame(frame, exclusive);
                continue;
            }

            if let Some(&idx) = st.cool_table.get(&page_id) {
                let frame = &self.frames[idx];
                if frame.state() == FrameState::Evicting {
                    drop(st);
                    Self::latch_frame(frame, exclusive);
                    Self::unlock_frame(frame, exclusive);
                    continue;
                }

                st.cool_table.remove(&page_id);
                frame.set_state(FrameState::Hot);
                frame.cool_gen.fetch_add(1, Ordering::Relaxed);
                st.hot_table.insert(page_id, idx);
                st.soft_hits += 1;
                drop(st);

                Self::latch_frame(frame, exclusive);
                if frame.state() == FrameState::Hot && frame.page_id() == page_id {
                    let now = self.watt_now();
                    if exclusive {
                        frame.track_write(now);
                    } else {
                        frame.track_access(now);
                    }
                    return Ok(frame);
                }
                Self::unlock_frame(frame, exclusive);
                continue;
            }

            st.hard_misses += 1;
            drop(st);

            let idx = self.acquire_free_frame()?;
            let frame = &self.frames[idx];
            frame.latch.lock_exclusive();

            {
                let mut st = self.state.lock();
                if st.hot_table.contains_key(&page_id) || st.cool_table.contains_key(&page_id) {
                    st.free_frames.push(idx);
                    drop(st);
                    frame.latch.unlock_exclusive();
                    continue;
                }

                frame.set_page_id(page_id);
                frame.set_state(FrameState::Hot);
                unsafe { *frame.parent.get() = None };
                frame.dirty.store(false, Ordering::Release);
                frame.swizzled_children.store(0, Ordering::Release);
                st.hot_table.insert(page_id, idx);
            }

            let read_res: Result<(), BufferError> = (|| {
                let buf = unsafe { &mut *frame.data.get() };
                self.medium.read_page(page_id, buf)?;
                buf.verify_checksum()?;
                frame
                    .page_lsn
                    .store(PageHeader::read(buf)?.page_lsn, Ordering::Release);
                Ok(())
            })();

            if let Err(err) = read_res {
                let mut st = self.state.lock();
                st.hot_table.remove(&page_id);
                frame.set_page_id(NULL_PAGE_ID);
                frame.set_state(FrameState::Free);
                unsafe { *frame.parent.get() = None };
                st.free_frames.push(idx);
                drop(st);
                frame.latch.unlock_exclusive();
                return Err(err);
            }

            self.watt_tick();
            frame.watt_reset(self.watt_now(), exclusive);

            if !exclusive {
                frame.latch.downgrade();
            }
            return Ok(frame);
        }
    }

    fn acquire_free_frame(&self) -> Result<usize, BufferError> {
        const MAX_EVICT_BATCH: usize = 32;

        struct Victim {
            idx: usize,
            genn: u64,
            pid: PageId,
            dirty: bool,
        }

        loop {
            let mut batch: Vec<Victim> = Vec::with_capacity(MAX_EVICT_BATCH);
            let mut contended = false;

            {
                let mut st = self.state.lock();
                if let Some(idx) = st.free_frames.pop() {
                    if st.cool_table.len() < st.cool_target && !st.hot_table.is_empty() {
                        let _ = self.cool_one_locked(&mut st);
                    }
                    return Ok(idx);
                }

                while st.cool_table.len() < st.cool_target {
                    if !self.cool_one_locked(&mut st) {
                        break;
                    }
                }

                let batch_target = st.cool_target.min(MAX_EVICT_BATCH).max(1);
                while batch.len() < batch_target {
                    let Some((victim_idx, expected_gen)) = st.cool_queue.pop_front() else {
                        break;
                    };
                    let victim = &self.frames[victim_idx];

                    if victim.state() != FrameState::Cool
                        || victim.cool_gen.load(Ordering::Relaxed) != expected_gen
                    {
                        continue;
                    }
                    if !victim.latch.try_lock_exclusive() {
                        st.cool_queue.push_back((victim_idx, expected_gen));
                        contended = batch.is_empty();
                        break;
                    }

                    let pid = victim.page_id();
                    let dirty = victim.dirty.load(Ordering::Acquire);
                    victim.set_state(FrameState::Evicting);
                    st.evictions += 1;
                    batch.push(Victim {
                        idx: victim_idx,
                        genn: expected_gen,
                        pid,
                        dirty,
                    });
                }

                if batch.is_empty() {
                    if !contended && st.cool_queue.is_empty() && st.cool_table.is_empty() {
                        return Err(BufferError::NoFreeFrames);
                    }
                    drop(st);
                    if contended {
                        std::thread::yield_now();
                    }
                    continue;
                }
            }

            let mut dirty_pages: Vec<(PageId, &RawPage)> = Vec::with_capacity(batch.len());
            for v in &batch {
                if v.dirty {
                    let data = unsafe { &mut *self.frames[v.idx].data.get() };
                    PageHeader::read_mut(data)?.page_lsn =
                        self.frames[v.idx].page_lsn.load(Ordering::Acquire);
                    data.update_checksum();
                    dirty_pages.push((v.pid, &*data));
                }
            }

            if !dirty_pages.is_empty() {
                dirty_pages.sort_unstable_by_key(|&(pid, _)| pid);
                if let Err(err) = self.medium.write_pages(&dirty_pages) {
                    let mut st = self.state.lock();
                    for v in &batch {
                        let frame = &self.frames[v.idx];
                        frame.set_state(FrameState::Cool);
                        st.cool_queue.push_back((v.idx, v.genn));
                    }
                    drop(st);
                    for v in &batch {
                        self.frames[v.idx].latch.unlock_exclusive();
                    }
                    return Err(err.into());
                }
                for v in &batch {
                    if v.dirty {
                        self.frames[v.idx].dirty.store(false, Ordering::Release);
                    }
                }
            }

            {
                let mut st = self.state.lock();
                for v in &batch {
                    st.cool_table.remove(&v.pid);
                    let frame = &self.frames[v.idx];
                    frame.set_page_id(NULL_PAGE_ID);
                    frame.set_state(FrameState::Free);
                    unsafe { *frame.parent.get() = None };
                }
                for v in &batch[1..] {
                    st.free_frames.push(v.idx);
                }
            }

            for v in &batch {
                self.frames[v.idx].latch.unlock_exclusive();
            }
            return Ok(batch[0].idx);
        }
    }

    fn cool_one_locked(&self, st: &mut PoolState) -> bool {
        const WATT_SAMPLE_SIZE: usize = 16;

        let len = self.frames.len();
        let max_probes = len.min(WATT_SAMPLE_SIZE * 4).max(16);
        let now = self.watt_now();

        let mut best_idx: Option<usize> = None;
        let mut best_pv = f32::INFINITY;
        let mut sampled = 0usize;

        for _ in 0..max_probes {
            let idx = (st.rng_next() as usize) % len;
            let frame = &self.frames[idx];

            if frame.state() != FrameState::Hot {
                continue;
            }
            if frame.swizzled_children.load(Ordering::Acquire) > 0 {
                continue;
            }

            let pv = frame.page_value(now, self.write_weight);
            sampled += 1;
            if pv < best_pv {
                best_pv = pv;
                best_idx = Some(idx);
            }
            if sampled >= WATT_SAMPLE_SIZE {
                break;
            }
        }

        if let Some(idx) = best_idx {
            if self.try_cool_frame_locked(st, idx) {
                return true;
            }
        }

        let start = (st.rng_next() as usize) % len;
        for offset in 0..len {
            let idx = (start + offset) % len;
            if self.try_cool_frame_locked(st, idx) {
                return true;
            }
        }
        false
    }

    fn try_cool_frame_locked(&self, st: &mut PoolState, idx: usize) -> bool {
        let frame = &self.frames[idx];
        if frame.state() != FrameState::Hot {
            return false;
        }
        if frame.swizzled_children.load(Ordering::Acquire) > 0 {
            return false;
        }
        if !frame.latch.try_lock_exclusive() {
            return false;
        }
        if frame.state() != FrameState::Hot || frame.swizzled_children.load(Ordering::Acquire) > 0 {
            frame.latch.unlock_exclusive();
            return false;
        }

        let pid = frame.page_id();

        if let Some(p) = unsafe { *frame.parent.get() } {
            let parent_frame = &self.frames[p.frame_idx];
            if !parent_frame.latch.try_lock_exclusive() {
                frame.latch.unlock_exclusive();
                return false;
            }
            if parent_frame.state() == FrameState::Hot {
                let parent_data = unsafe { &mut *parent_frame.data.get() };
                let expected = Swip::from_frame(NonNull::from(frame));
                if let Ok(cur) = read_swip(parent_data, p.byte_offset) {
                    if cur == expected {
                        let _ = write_swip_raw(parent_data, p.byte_offset, Swip::from_page_id(pid));
                        parent_frame
                            .swizzled_children
                            .fetch_sub(1, Ordering::AcqRel);
                    }
                }
            }
            parent_frame.latch.unlock_exclusive();
            unsafe { *frame.parent.get() = None };
        }

        self.invalidate_root_cache(pid, frame);
        st.hot_table.remove(&pid);
        frame.set_state(FrameState::Cool);
        let genn = frame.cool_gen.fetch_add(1, Ordering::Relaxed) + 1;
        st.cool_table.insert(pid, idx);
        st.cool_queue.push_back((idx, genn));

        frame.latch.unlock_exclusive();
        true
    }

    fn detach_from_parent(&self, frame: &BufferFrame) {
        let _st = self.state.lock();
        if let Some(p) = unsafe { *frame.parent.get() } {
            let parent_frame = &self.frames[p.frame_idx];
            if parent_frame.latch.try_lock_exclusive() {
                let pid = frame.page_id();
                let parent_data = unsafe { &mut *parent_frame.data.get() };
                if let Ok(cur) = read_swip(parent_data, p.byte_offset) {
                    if cur == Swip::from_frame(NonNull::from(frame)) {
                        let _ = write_swip_raw(parent_data, p.byte_offset, Swip::from_page_id(pid));
                        parent_frame
                            .swizzled_children
                            .fetch_sub(1, Ordering::AcqRel);
                    }
                }
                parent_frame.latch.unlock_exclusive();
            }
            unsafe { *frame.parent.get() = None };
        }
    }
}

impl<P: PageStore> BufferPool<P> {
    pub(crate) fn resolve_swip<'a>(
        &'a self,
        parent: SharedGuard<'a>,
        byte_offset: usize,
    ) -> Result<SharedGuard<'a>, BufferError> {
        let swip = read_swip(&*parent, byte_offset)?;

        if let Some(frame_ptr) = swip.as_frame() {
            let child = unsafe { frame_ptr.as_ref() };
            child.latch.lock_shared();
            drop(parent);
            child.track_access(self.watt_now());
            return Ok(SharedGuard { frame: child });
        }

        let child_pid = swip.as_page_id().expect("non-swizzled swip has page_id");
        let parent_frame = parent.frame;
        let parent_pid = parent.page_id();
        drop(parent);

        let child = self.fetch_frame(child_pid)?;

        {
            let _st = self.state.lock();
            if parent_frame.state() == FrameState::Hot
                && parent_frame.page_id() == parent_pid
                && unsafe { (*child.parent.get()).is_none() }
                && parent_frame.latch.try_lock_exclusive()
            {
                let parent_data = unsafe { &mut *parent_frame.data.get() };
                if read_swip(parent_data, byte_offset).ok() == Some(Swip::from_page_id(child_pid)) {
                    let _ = write_swip_raw(
                        parent_data,
                        byte_offset,
                        Swip::from_frame(NonNull::from(child)),
                    );
                    unsafe {
                        *child.parent.get() = Some(ParentSwip {
                            frame_idx: parent_frame.index,
                            byte_offset,
                        });
                    }
                    parent_frame
                        .swizzled_children
                        .fetch_add(1, Ordering::AcqRel);
                }
                parent_frame.latch.unlock_exclusive();
            }
        }

        Ok(SharedGuard { frame: child })
    }

    #[inline]
    pub(crate) fn swip_page_id(&self, raw_swip: u64) -> PageId {
        let swip = Swip::from_raw(raw_swip);
        match swip.as_frame() {
            Some(ptr) => unsafe { ptr.as_ref().page_id() },
            None => swip.as_page_id().unwrap_or(NULL_PAGE_ID),
        }
    }
}

impl<S: PageStore> BufferPool<S> {
    pub fn pin_root_shared(&self, root_id: PageId) -> Result<SharedGuard<'_>, BufferError> {
        let slot = (root_id as usize) & (ROOT_CACHE_SIZE - 1);
        let raw = self.root_cache[slot].load(Ordering::Acquire);
        if raw != 0 {
            if let Some(ptr) = Swip::from_raw(raw).as_frame() {
                let frame = unsafe { ptr.as_ref() };
                frame.latch.lock_shared();
                if frame.state() == FrameState::Hot && frame.page_id() == root_id {
                    frame.track_access(self.watt_now());
                    return Ok(SharedGuard { frame });
                }
                frame.latch.unlock_shared();
            }
        }

        let guard = self.pin_shared(root_id)?;
        let swip = Swip::from_frame(NonNull::from(guard.frame)).raw();
        self.root_cache[slot].store(swip, Ordering::Release);
        Ok(guard)
    }

    #[inline]
    fn invalidate_root_cache(&self, page_id: PageId, frame: &BufferFrame) {
        let slot = (page_id as usize) & (ROOT_CACHE_SIZE - 1);
        let expected = Swip::from_frame(NonNull::from(frame)).raw();
        let _ = self.root_cache[slot].compare_exchange(
            expected,
            0,
            Ordering::Release,
            Ordering::Relaxed,
        );
    }
}

#[inline]
fn read_swip(page: &RawPage, byte_offset: usize) -> Result<Swip, BufferError> {
    let end = byte_offset
        .checked_add(8)
        .filter(|&e| e <= PAGE_SIZE)
        .ok_or(BufferError::InvalidSwipOffset(byte_offset))?;
    let bytes: [u8; 8] = page[byte_offset..end].try_into().unwrap();
    Ok(Swip::from_le_bytes(bytes))
}

#[inline]
fn write_swip_raw(page: &mut RawPage, byte_offset: usize, swip: Swip) -> Result<(), BufferError> {
    let end = byte_offset
        .checked_add(8)
        .filter(|&e| e <= PAGE_SIZE)
        .ok_or(BufferError::InvalidSwipOffset(byte_offset))?;
    page[byte_offset..end].copy_from_slice(&swip.to_le_bytes());
    Ok(())
}
