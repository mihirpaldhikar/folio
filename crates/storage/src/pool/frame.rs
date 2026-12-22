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
use crate::page::{NULL_PAGE_ID, PageId, RawPage};
use crate::pool::latch::HybridLatch;
use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};

const WATT_ACCESS_LEN: usize = 8;
const WATT_WRITE_LEN: usize = 4;

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameState {
    Free = 0,
    Hot = 1,
    Cool = 2,
    Evicting = 3,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct ParentSwip {
    pub frame_idx: usize,
    pub byte_offset: usize,
}

#[repr(C, align(64))]
pub struct BufferFrame {
    pub(crate) latch: HybridLatch,
    pub(crate) page_id: AtomicU64,
    pub(crate) cool_gen: AtomicU64,
    pub(crate) page_lsn: AtomicU64,
    pub(crate) index: usize,
    pub(crate) swizzled_children: AtomicU32,
    pub(crate) last_access: AtomicU32,
    pub(crate) last_write: AtomicU32,
    pub(crate) state: AtomicU8,
    pub(crate) dirty: AtomicBool,
    pub(crate) access_head: AtomicU8,
    pub(crate) write_head: AtomicU8,
    _pad: [u8; 16],
    pub(crate) access_log: [AtomicU32; WATT_ACCESS_LEN],
    pub(crate) write_log: [AtomicU32; WATT_WRITE_LEN],
    pub(crate) parent: UnsafeCell<Option<ParentSwip>>,
    pub(crate) data: UnsafeCell<RawPage>,
}

// SAFETY: BufferFrame.data is guarded by HybridLatch
unsafe impl Send for BufferFrame {}
unsafe impl Sync for BufferFrame {}

impl BufferFrame {
    pub(crate) fn new(index: usize) -> Self {
        Self {
            latch: HybridLatch::new(),
            page_id: AtomicU64::new(NULL_PAGE_ID),
            cool_gen: AtomicU64::new(0),
            page_lsn: AtomicU64::new(0),
            index,
            swizzled_children: AtomicU32::new(0),
            last_access: AtomicU32::new(0),
            last_write: AtomicU32::new(0),
            state: AtomicU8::new(FrameState::Free as u8),
            dirty: AtomicBool::new(false),
            access_head: AtomicU8::new(0),
            write_head: AtomicU8::new(0),
            _pad: [0; 16],
            access_log: [const { AtomicU32::new(0) }; WATT_ACCESS_LEN],
            write_log: [const { AtomicU32::new(0) }; WATT_WRITE_LEN],
            parent: UnsafeCell::new(None),
            data: UnsafeCell::new(RawPage::new()),
        }
    }

    #[inline]
    pub fn index(&self) -> usize {
        self.index
    }

    #[inline]
    pub fn version(&self) -> u64 {
        self.latch.optimistic_begin()
    }

    #[inline]
    pub(crate) fn state(&self) -> FrameState {
        match self.state.load(Ordering::Acquire) {
            0 => FrameState::Free,
            1 => FrameState::Hot,
            2 => FrameState::Cool,
            _ => FrameState::Evicting,
        }
    }

    #[inline]
    pub(crate) fn set_state(&self, s: FrameState) {
        self.state.store(s as u8, Ordering::Release);
    }

    #[inline]
    pub(crate) fn page_id(&self) -> PageId {
        self.page_id.load(Ordering::Acquire)
    }

    #[inline]
    pub(crate) fn set_page_id(&self, id: PageId) {
        self.page_id.store(id, Ordering::Release);
    }

    pub(crate) fn watt_reset(&self, now: u32, is_write: bool) {
        self.last_access.store(now, Ordering::Relaxed);
        self.access_head.store(1, Ordering::Relaxed);
        self.access_log[0].store(now, Ordering::Relaxed);
        for slot in &self.access_log[1..] {
            slot.store(0, Ordering::Relaxed);
        }

        if is_write {
            self.last_write.store(now, Ordering::Relaxed);
            self.write_head.store(1, Ordering::Relaxed);
            self.write_log[0].store(now, Ordering::Relaxed);
            for slot in &self.write_log[1..] {
                slot.store(0, Ordering::Relaxed);
            }
        } else {
            self.last_write.store(0, Ordering::Relaxed);
            self.write_head.store(0, Ordering::Relaxed);
            for slot in &self.write_log {
                slot.store(0, Ordering::Relaxed);
            }
        }
    }

    #[inline]
    pub(crate) fn last_access(&self) -> u32 {
        self.last_access.load(Ordering::Relaxed)
    }

    #[inline]
    pub(crate) fn track_access(&self, now: u32) {
        let last = self.last_access.load(Ordering::Relaxed);
        if last == now {
            return;
        }
        if self
            .last_access
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        {
            let idx =
                (self.access_head.fetch_add(1, Ordering::Relaxed) as usize) & (WATT_ACCESS_LEN - 1);
            self.access_log[idx].store(now, Ordering::Relaxed);
        }
    }

    #[inline]
    pub(crate) fn track_write(&self, now: u32) {
        self.track_access(now);
        let last = self.last_write.load(Ordering::Relaxed);
        if last == now {
            return;
        }
        if self
            .last_write
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        {
            let idx =
                (self.write_head.fetch_add(1, Ordering::Relaxed) as usize) & (WATT_WRITE_LEN - 1);
            self.write_log[idx].store(now, Ordering::Relaxed);
        }
    }

    #[inline]
    pub(crate) fn page_value(&self, now: u32, write_weight: f32) -> f32 {
        let pv_access = Self::max_subfrequency(&self.access_log, &self.access_head, now);
        if write_weight == 0.0 {
            return pv_access;
        }
        let pv_write = Self::max_subfrequency(&self.write_log, &self.write_head, now);
        pv_access + write_weight * pv_write
    }

    #[inline]
    fn max_subfrequency<const N: usize>(log: &[AtomicU32; N], head: &AtomicU8, now: u32) -> f32 {
        let h = head.load(Ordering::Relaxed) as usize;
        let mut best = 0.0f32;
        for i in 1..=N {
            let idx = h.wrapping_sub(i) & (N - 1);
            let ts = log[idx].load(Ordering::Relaxed);
            if ts == 0 {
                break;
            }
            let dt = now.wrapping_sub(ts).max(1) as f32;
            let sf = (i as f32) / dt;
            if sf > best {
                best = sf;
            }
        }
        best
    }
}
