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

pub struct BufferFrame {
    pub(crate) index: usize,
    pub(crate) latch: HybridLatch,
    pub(crate) data: UnsafeCell<RawPage>,
    pub(crate) dirty: AtomicBool,
    pub(crate) swizzled_children: AtomicU32,
    pub(crate) page_id: AtomicU64,
    pub(crate) state: AtomicU8,
    pub(crate) parent: UnsafeCell<Option<ParentSwip>>,
}

// SAFETY: BufferFrame.data is guarded by HybridLatch
unsafe impl Send for BufferFrame {}
unsafe impl Sync for BufferFrame {}

impl BufferFrame {
    pub(crate) fn new(index: usize) -> Self {
        Self {
            index,
            latch: HybridLatch::new(),
            data: UnsafeCell::new(RawPage::new()),
            dirty: AtomicBool::new(false),
            swizzled_children: AtomicU32::new(0),
            page_id: AtomicU64::new(NULL_PAGE_ID),
            state: AtomicU8::new(FrameState::Free as u8),
            parent: UnsafeCell::new(None),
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
}
