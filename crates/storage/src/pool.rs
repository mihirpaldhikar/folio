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

use crate::page::{
    META_PAGE_ID, MetaData, MetaPage, NULL_PAGE_ID, PAGE_SIZE, PageError, PageHeader, PageId,
    PageStore, PageType, RawPage,
};
use crate::pool::frame::{BufferFrame, FrameState, ParentSwip};
pub(crate) use crate::pool::guard::{ExclusiveGuard, SharedGuard, TreeValueGuard, ValueGuard};
use crate::pool::swip::Swip;
use hashbrown::HashMap;
use parking_lot::Mutex;
use rustc_hash::FxHasher;
use std::collections::VecDeque;
use std::hash::BuildHasherDefault;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU64, Ordering};

const ROOT_CACHE_SIZE: usize = 64;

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
    cool_queue: VecDeque<usize>,
    clock_hand: usize,
    cool_target: usize,
    meta: MetaData,
    meta_dirty: bool,
    soft_hits: u64,
    hard_misses: u64,
    evictions: u64,
}

/// Buffer pool manages the pages and keeps track of the freelist.
/// A freelist is a list of page ids which were freed that can be reused to store data.
pub struct BufferPool<S: PageStore> {
    medium: S,
    frames: Box<[BufferFrame]>,
    root_cache: [AtomicU64; ROOT_CACHE_SIZE],
    state: Mutex<PoolState>,
    freelist_lock: Mutex<()>,
}

impl<S: PageStore> BufferPool<S> {
    pub fn open(store: S, capacity: usize) -> Result<Self, BufferError> {
        assert!(
            capacity >= 4,
            "buffer pool capacity must be at least 4 frames"
        );

        let frames: Box<[BufferFrame]> = (0..capacity).map(BufferFrame::new).collect();
        let cool_target = (capacity / 5).max(1);

        let existing_pages = store.page_count();
        let (meta, meta_dirty, init_catalog) = if existing_pages == 0 {
            let meta_id = store.allocate_page()?;
            debug_assert_eq!(meta_id, META_PAGE_ID);
            let cat_id = store.allocate_page()?;
            let m = MetaData::new::<PAGE_SIZE>();
            debug_assert_eq!(cat_id, m.catalog_root);
            debug_assert_eq!(m.page_count, 2);
            m.check_invariants()?;
            (m, true, true)
        } else {
            let mut raw = RawPage::new();
            store.read_page(META_PAGE_ID, &mut raw)?;
            raw.verify_checksum()?;
            let m = *MetaPage::open(&raw)?.metadata();
            m.check_invariants()?;
            assert_eq!(
                m.page_count, existing_pages,
                "medium page count ({existing_pages}) != metadata ({})",
                m.page_count
            );
            (m, false, false)
        };

        let free_frames: Vec<usize> = (0..capacity).rev().collect();
        let pool = Self {
            medium: store,
            frames,
            root_cache: [const { AtomicU64::new(0) }; ROOT_CACHE_SIZE],
            state: Mutex::new(PoolState {
                free_frames,
                hot_table: HashMap::with_capacity_and_hasher(
                    capacity,
                    BuildHasherDefault::default(),
                ),
                cool_table: HashMap::with_capacity_and_hasher(
                    cool_target * 2,
                    BuildHasherDefault::default(),
                ),
                cool_queue: VecDeque::with_capacity(cool_target * 2),
                clock_hand: 0,
                cool_target,
                meta,
                meta_dirty,
                soft_hits: 0,
                hard_misses: 0,
                evictions: 0,
            }),
            freelist_lock: Mutex::new(()),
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
        assert!(
            !matches!(page_type, PageType::Free | PageType::Meta),
            "alloc of {page_type:?} is not allowed"
        );
        let _fl = self.freelist_lock.lock();
        let header = PageHeader::new(page_type);

        let head = {
            let st = self.state.lock();
            st.meta.freelist_head
        };

        let page_id = if head != NULL_PAGE_ID {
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
            header.write(&mut *page);

            let mut st = self.state.lock();
            st.meta.freelist_head = next;
            st.meta.freelist_count -= 1;
            st.meta_dirty = true;
            head
        } else {
            let id = self.medium.allocate_page()?;
            assert_ne!(id, NULL_PAGE_ID, "page id collides with NULL_PAGE_ID");
            assert_eq!(
                (id & Swip::UNSWIZZLED_BIT),
                0,
                "page id {id} exceeds 63-bit swip space"
            );

            {
                let mut st = self.state.lock();
                st.meta.page_count += 1;
                st.meta_dirty = true;
            }

            let mut page = self.pin_exclusive_new(id)?;
            page.fill(0);
            header.write(&mut *page);
            id
        };

        Ok(page_id)
    }

    pub fn free(&self, page_id: PageId) -> Result<(), BufferError> {
        assert_ne!(page_id, NULL_PAGE_ID, "cannot free NULL_PAGE_ID");
        assert_ne!(page_id, META_PAGE_ID, "cannot free the meta page");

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
        let mut child_patches: HashMap<usize, Vec<(usize, PageId)>> = HashMap::new();
        {
            let _st = self.state.lock();
            for f in self.frames.iter() {
                if unsafe { f.state() } == FrameState::Hot {
                    if let Some(p) = unsafe { *f.parent.get() } {
                        if self.frames[p.frame_idx].dirty.load(Ordering::Acquire) {
                            child_patches
                                .entry(p.frame_idx)
                                .or_default()
                                .push((p.byte_offset, unsafe { f.page_id() }));
                        }
                    }
                }
            }
        }

        let mut scratch = RawPage::new();
        for f in self.frames.iter() {
            if !f.dirty.load(Ordering::Acquire) {
                continue;
            }
            f.latch.lock_shared();
            if f.dirty.load(Ordering::Acquire) && f.state() != FrameState::Free {
                let page_id = f.page_id();
                let data = unsafe { &*f.data.get() };

                scratch.copy_from_slice(&**data);
                if let Some(patches) = child_patches.get(&f.index) {
                    for &(offset, child_pid) in patches {
                        let _ = write_swip_raw(&mut scratch, offset, Swip::from_page_id(child_pid));
                    }
                }
                scratch.update_checksum();

                if let Err(e) = self.medium.write_page(page_id, &scratch) {
                    f.latch.unlock_shared();
                    return Err(e.into());
                }
                f.dirty.store(false, Ordering::Release);
            }
            f.latch.unlock_shared();
        }

        {
            let mut st = self.state.lock();
            if st.meta_dirty {
                st.meta.sequence += 1;
                st.meta.check_invariants()?;
                let mut meta_raw = RawPage::new();
                MetaPage::create(&mut meta_raw, st.meta);
                meta_raw.update_checksum();
                self.medium.write_page(META_PAGE_ID, &meta_raw)?;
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
    pub(crate) fn metadata(&self) -> MetaData {
        self.state.lock().meta
    }

    pub(crate) fn catalog_root(&self) -> PageId {
        self.state.lock().meta.catalog_root
    }

    pub(crate) fn set_catalog_root(&self, root: PageId) {
        let mut st = self.state.lock();
        assert!(root != META_PAGE_ID && root < st.meta.page_count);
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
        let frame = self.fetch_frame(page_id, None)?;
        Ok(SharedGuard { frame })
    }

    pub(crate) fn pin_exclusive(&self, page_id: PageId) -> Result<ExclusiveGuard<'_>, BufferError> {
        let frame = self.fetch_frame_exclusive(page_id, None)?;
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
    fn resolve_swip_shared(
        &self,
        parent: &SharedGuard<'_>,
        byte_offset: usize,
    ) -> Result<SharedGuard<'_>, BufferError> {
        let swip = read_swip(parent, byte_offset)?;

        if let Some(frame_ptr) = swip.as_frame() {
            let frame = unsafe { frame_ptr.as_ref() };
            frame.latch.lock_shared();
            return Ok(SharedGuard { frame });
        }

        let page_id = swip.as_page_id().expect("non-swizzled swip has page_id");
        self.pin_shared(page_id)
    }

    fn resolve_swip_exclusive(
        &self,
        parent: &mut ExclusiveGuard<'_>,
        byte_offset: usize,
    ) -> Result<ExclusiveGuard<'_>, BufferError> {
        let swip = read_swip(parent, byte_offset)?;

        if let Some(frame_ptr) = swip.as_frame() {
            let frame = unsafe { frame_ptr.as_ref() };
            frame.latch.lock_exclusive();
            return Ok(ExclusiveGuard { frame });
        }

        let page_id = swip.as_page_id().expect("non-swizzled swip has page_id");
        let parent_link = ParentSwip {
            frame_idx: parent.frame_index(),
            byte_offset,
        };
        let frame = self.fetch_frame_exclusive(page_id, Some(parent_link))?;

        let ptr = NonNull::from(frame);
        write_swip_raw(
            unsafe { &mut *parent.frame.data.get() },
            byte_offset,
            Swip::from_frame(ptr),
        )?;
        parent
            .frame
            .swizzled_children
            .fetch_add(1, Ordering::AcqRel);

        Ok(ExclusiveGuard { frame })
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

    fn relocate_swip(
        &self,
        new_parent: &mut ExclusiveGuard<'_>,
        new_byte_offset: usize,
    ) -> Result<(), BufferError> {
        let swip = read_swip(new_parent, new_byte_offset)?;
        if let Some(frame_ptr) = swip.as_frame() {
            let child = unsafe { frame_ptr.as_ref() };
            let _guard = self.state.lock();
            let old_parent = unsafe { *child.parent.get() };
            if let Some(old) = old_parent {
                if old.frame_idx != new_parent.frame_index() {
                    self.frames[old.frame_idx]
                        .swizzled_children
                        .fetch_sub(1, Ordering::AcqRel);
                    new_parent
                        .frame
                        .swizzled_children
                        .fetch_add(1, Ordering::AcqRel);
                }
            } else {
                new_parent
                    .frame
                    .swizzled_children
                    .fetch_add(1, Ordering::AcqRel);
            }
            unsafe {
                *child.parent.get() = Some(ParentSwip {
                    frame_idx: new_parent.frame_index(),
                    byte_offset: new_byte_offset,
                });
            }
        }
        Ok(())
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
    fn fetch_frame(
        &self,
        page_id: PageId,
        parent: Option<ParentSwip>,
    ) -> Result<&BufferFrame, BufferError> {
        self.fetch_frame_inner(page_id, parent, false)
    }

    fn fetch_frame_exclusive(
        &self,
        page_id: PageId,
        parent: Option<ParentSwip>,
    ) -> Result<&BufferFrame, BufferError> {
        self.fetch_frame_inner(page_id, parent, true)
    }

    fn pin_exclusive_new(&self, page_id: PageId) -> Result<ExclusiveGuard<'_>, BufferError> {
        let frame_idx = self.acquire_free_frame()?;
        let frame = &self.frames[frame_idx];
        frame.latch.lock_exclusive();

        {
            let mut st = self.state.lock();
            unsafe {
                frame.set_page_id(page_id);
                frame.set_state(FrameState::Hot);
                *frame.parent.get() = None;
            }
            frame.dirty.store(true, Ordering::Release);
            frame.swizzled_children.store(0, Ordering::Release);
            st.hot_table.insert(page_id, frame_idx);
        }

        Ok(ExclusiveGuard { frame })
    }

    fn fetch_frame_inner(
        &self,
        page_id: PageId,
        parent: Option<ParentSwip>,
        exclusive: bool,
    ) -> Result<&BufferFrame, BufferError> {
        debug_assert_ne!(
            page_id, META_PAGE_ID,
            "page 0 is only accessed through the pool's meta API"
        );

        loop {
            let mut st = self.state.lock();
            if page_id >= st.meta.page_count {
                return Err(BufferError::PageOutOfBounds(page_id));
            }

            if let Some(&idx) = st.hot_table.get(&page_id) {
                let frame = &self.frames[idx];
                if let Some(p) = parent {
                    if unsafe { (*frame.parent.get()).is_none() } {
                        unsafe { *frame.parent.get() = Some(p) };
                    }
                }
                drop(st);
                Self::latch_frame(frame, exclusive);
                if unsafe { frame.state() } == FrameState::Hot
                    && unsafe { frame.page_id() } == page_id
                {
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
                if let Some(p) = parent {
                    if unsafe { (*frame.parent.get()).is_none() } {
                        unsafe { *frame.parent.get() = Some(p) };
                    }
                }
                st.hot_table.insert(page_id, idx);
                st.soft_hits += 1;
                drop(st);

                Self::latch_frame(frame, exclusive);
                if frame.state() == FrameState::Hot && frame.page_id() == page_id {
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

                unsafe {
                    frame.set_page_id(page_id);
                    frame.set_state(FrameState::Hot);
                    *frame.parent.get() = parent;
                }
                frame.dirty.store(false, Ordering::Release);
                frame.swizzled_children.store(0, Ordering::Release);
                st.hot_table.insert(page_id, idx);
            }

            let read_res: Result<(), BufferError> = (|| {
                let buf = unsafe { &mut *frame.data.get() };
                self.medium.read_page(page_id, buf)?;
                buf.verify_checksum()?;
                Ok(())
            })();

            if let Err(err) = read_res {
                let mut st = self.state.lock();
                st.hot_table.remove(&page_id);
                unsafe {
                    frame.set_page_id(NULL_PAGE_ID);
                    frame.set_state(FrameState::Free);
                    *frame.parent.get() = None;
                }
                st.free_frames.push(idx);
                drop(st);
                frame.latch.unlock_exclusive();
                return Err(err.into());
            }

            if !exclusive {
                frame.latch.downgrade();
                if frame.state() != FrameState::Hot || frame.page_id() != page_id {
                    frame.latch.unlock_shared();
                    continue;
                }
            }
            return Ok(frame);
        }
    }

    fn acquire_free_frame(&self) -> Result<usize, BufferError> {
        loop {
            let mut st = self.state.lock();
            if let Some(idx) = st.free_frames.pop() {
                if st.cool_queue.len() < st.cool_target && !st.hot_table.is_empty() {
                    let _ = self.cool_one_locked(&mut st);
                }
                return Ok(idx);
            }

            while st.cool_queue.len() < st.cool_target {
                if !self.cool_one_locked(&mut st) {
                    break;
                }
            }

            let Some(victim_idx) = st.cool_queue.pop_front() else {
                return Err(BufferError::NoFreeFrames);
            };
            let victim = &self.frames[victim_idx];

            if unsafe { victim.state() } != FrameState::Cool {
                continue;
            }
            if !victim.latch.try_lock_exclusive() {
                st.cool_queue.push_back(victim_idx);
                drop(st);
                std::thread::yield_now();
                continue;
            }

            let victim_pid = victim.page_id();
            let is_dirty = victim.dirty.load(Ordering::Acquire);
            victim.set_state(FrameState::Evicting);
            st.evictions += 1;
            drop(st);

            if is_dirty {
                let data = unsafe { &mut *victim.data.get() };
                data.update_checksum();
                if let Err(err) = self.medium.write_page(victim_pid, data) {
                    let mut st = self.state.lock();
                    victim.set_state(FrameState::Cool);
                    st.cool_queue.push_back(victim_idx);
                    drop(st);
                    victim.latch.unlock_exclusive();
                    return Err(err.into());
                }
                victim.dirty.store(false, Ordering::Release);
            }

            {
                let mut st = self.state.lock();
                st.cool_table.remove(&victim_pid);
            }
            victim.set_page_id(NULL_PAGE_ID);
            victim.set_state(FrameState::Free);
            unsafe { *victim.parent.get() = None };
            victim.latch.unlock_exclusive();
            return Ok(victim_idx);
        }
    }

    fn cool_one_locked(&self, st: &mut PoolState) -> bool {
        let len = self.frames.len();
        for _ in 0..(len * 2) {
            let idx = st.clock_hand;
            st.clock_hand = (st.clock_hand + 1) % len;
            let frame = &self.frames[idx];

            if unsafe { frame.state() } != FrameState::Hot {
                continue;
            }
            if frame.swizzled_children.load(Ordering::Acquire) > 0 {
                continue;
            }
            if !frame.latch.try_lock_exclusive() {
                continue;
            }

            if unsafe { frame.state() } != FrameState::Hot
                || frame.swizzled_children.load(Ordering::Acquire) > 0
            {
                frame.latch.unlock_exclusive();
                continue;
            }

            let pid = unsafe { frame.page_id() };

            if let Some(p) = unsafe { *frame.parent.get() } {
                let parent_frame = &self.frames[p.frame_idx];
                if !parent_frame.latch.try_lock_exclusive() {
                    frame.latch.unlock_exclusive();
                    continue;
                }
                if parent_frame.state() == FrameState::Hot {
                    let parent_data = unsafe { &mut *parent_frame.data.get() };
                    let expected = Swip::from_frame(NonNull::from(frame));
                    if let Ok(cur) = read_swip(parent_data, p.byte_offset) {
                        if cur == expected {
                            let _ =
                                write_swip_raw(parent_data, p.byte_offset, Swip::from_page_id(pid));
                            parent_frame
                                .swizzled_children
                                .fetch_sub(1, Ordering::AcqRel);
                        }
                    }
                }
                parent_frame.latch.unlock_exclusive();
                unsafe { *frame.parent.get() = None };
            }

            st.hot_table.remove(&pid);
            self.invalidate_root_cache(pid, frame);
            frame.set_state(FrameState::Cool);
            st.cool_table.insert(pid, idx);
            st.cool_queue.push_back(idx);

            frame.latch.unlock_exclusive();
            return true;
        }
        false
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
            return Ok(SharedGuard { frame: child });
        }

        let child_pid = swip.as_page_id().expect("non-swizzled swip has page_id");
        let parent_frame = parent.frame;
        let parent_pid = parent.page_id();
        drop(parent);

        let child = self.fetch_frame(child_pid, None)?;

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
