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
use crate::datastore::TreeInfo;
use crate::page::{PageId, RawPage};
use crate::pool::frame::BufferFrame;
use parking_lot::{ArcRwLockReadGuard, RawRwLock};
use std::ops::{Deref, DerefMut};
use std::sync::atomic::Ordering;

pub struct SharedGuard<'a> {
    pub(crate) frame: &'a BufferFrame,
}

impl Deref for SharedGuard<'_> {
    type Target = RawPage;

    #[inline]
    fn deref(&self) -> &Self::Target {
        // SAFETY: Shared latch prevents any exclusive writer or eviction.
        unsafe { &*self.frame.data.get() }
    }
}

impl Drop for SharedGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        self.frame.latch.unlock_shared();
    }
}

impl<'a> SharedGuard<'a> {
    #[inline]
    pub fn page_id(&self) -> PageId {
        self.frame.page_id()
    }

    #[inline]
    pub fn frame_index(&self) -> usize {
        self.frame.index
    }

    #[inline]
    pub fn try_upgrade(self) -> Result<ExclusiveGuard<'a>, Self> {
        if self.frame.latch.try_upgrade() {
            let frame = self.frame;
            frame.track_write(frame.last_access());
            std::mem::forget(self);
            Ok(ExclusiveGuard { frame })
        } else {
            Err(self)
        }
    }
}

pub struct ExclusiveGuard<'a> {
    pub(crate) frame: &'a BufferFrame,
}

impl Deref for ExclusiveGuard<'_> {
    type Target = RawPage;

    #[inline]
    fn deref(&self) -> &Self::Target {
        unsafe { &*self.frame.data.get() }
    }
}

impl DerefMut for ExclusiveGuard<'_> {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.mark_dirty();
        unsafe { &mut *self.frame.data.get() }
    }
}

impl Drop for ExclusiveGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        self.frame.latch.unlock_exclusive();
    }
}

impl<'a> ExclusiveGuard<'a> {
    #[inline]
    pub fn page_id(&self) -> PageId {
        self.frame.page_id()
    }

    #[inline]
    pub fn frame_index(&self) -> usize {
        self.frame.index
    }

    #[inline]
    pub fn mark_dirty(&self) {
        self.frame.dirty.store(true, Ordering::Release);
    }
}

impl ExclusiveGuard<'_> {
    #[inline]
    pub fn swizzled_children(&self) -> u32 {
        self.frame.swizzled_children.load(Ordering::Acquire)
    }
}

pub enum ValueGuard<'a> {
    Inline {
        guard: SharedGuard<'a>,
        range: std::ops::Range<usize>,
    },
    Overflow(Vec<u8>),
}

impl Deref for ValueGuard<'_> {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &[u8] {
        match self {
            ValueGuard::Inline { guard, range } => &guard[range.clone()],
            ValueGuard::Overflow(buf) => buf.as_slice(),
        }
    }
}

pub struct TreeValueGuard<'a> {
    pub(crate) inner: ValueGuard<'a>,
    pub(crate) _tree_lock: ArcRwLockReadGuard<RawRwLock, TreeInfo>,
}

impl Deref for TreeValueGuard<'_> {
    type Target = [u8];
    #[inline]
    fn deref(&self) -> &[u8] {
        &self.inner
    }
}
