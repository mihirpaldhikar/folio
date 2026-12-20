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
    PAGE_HEADER_SIZE, PAGE_SIZE, PageError, PageHeader, PageId, PageType, RawPage, SLOT_SIZE,
};
use crate::pod::Pod;
use crate::{HasKeyHead, branchless_binary_search};
use std::ops::{Deref, DerefMut};

#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub(crate) struct InternalSlot {
    offset: u16,   // 2 bytes
    key_len: u16,  // 2 bytes
    key_head: u32, // 4 bytes
    child: PageId, // 8 bytes
}

const _: () = {
    assert!(size_of::<InternalSlot>() == SLOT_SIZE);
    assert!(align_of::<InternalSlot>() == 8);
};

unsafe impl Pod for InternalSlot {}

impl HasKeyHead for InternalSlot {
    type Head = u32;

    #[inline(always)]
    fn key_head(&self) -> u32 {
        self.key_head
    }
    #[inline(always)]
    fn key_range(&self) -> std::ops::Range<usize> {
        self.key_range()
    }
}

impl InternalSlot {
    #[inline(always)]
    pub(crate) fn range(idx: usize) -> std::ops::Range<usize> {
        let start = PAGE_HEADER_SIZE + idx * SLOT_SIZE;
        let end = start + SLOT_SIZE;
        start..end
    }

    #[inline(always)]
    pub(crate) fn payload_len(&self) -> usize {
        self.key_len as usize
    }

    #[inline(always)]
    pub(crate) fn key_range(&self) -> std::ops::Range<usize> {
        let start = self.offset as usize;
        let end = start + self.payload_len();
        start..end
    }
}

/// Internal page contains key and the page id referencing its childrens.
#[derive(Debug, Copy, Clone)]
pub(crate) struct InternalPage<P, const CAPACITY: usize = PAGE_SIZE>(pub(crate) P);

impl<P, const CAPACITY: usize> InternalPage<P, CAPACITY> {
    const USABLE: usize = CAPACITY - PAGE_HEADER_SIZE;
    pub(crate) const MAX_KEY_SIZE: usize = Self::USABLE / 4;

    const _CHECKS: () = {
        assert!(CAPACITY <= u16::MAX as usize);
    };
}

impl<P: Deref<Target = RawPage<CAPACITY>>, const CAPACITY: usize> Deref
    for InternalPage<P, CAPACITY>
{
    type Target = RawPage<CAPACITY>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<P: DerefMut<Target = RawPage<CAPACITY>>, const CAPACITY: usize> DerefMut
    for InternalPage<P, CAPACITY>
{
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl<P: Deref<Target = RawPage<CAPACITY>>, const CAPACITY: usize> InternalPage<P, CAPACITY> {
    pub(crate) fn open(raw: P) -> Result<Self, PageError> {
        if PageHeader::read(&*raw)?.page_type() != PageType::Internal {
            return Err(PageError::InvalidPageType);
        }

        Ok(Self(raw))
    }

    #[inline(always)]
    pub(crate) fn header(&self) -> &PageHeader {
        PageHeader::from_bytes(&self[..PAGE_HEADER_SIZE])
    }

    #[inline(always)]
    pub(crate) fn slot_count(&self) -> usize {
        self.header().slot_count as usize
    }

    #[inline(always)]
    pub(crate) fn slots(&self) -> &[InternalSlot] {
        let end = PAGE_HEADER_SIZE + self.slot_count() * SLOT_SIZE;
        InternalSlot::slice_from_bytes(&self[PAGE_HEADER_SIZE..end])
    }

    #[inline(always)]
    pub(crate) fn read_slot(&self, idx: usize) -> &InternalSlot {
        InternalSlot::from_bytes(&self[InternalSlot::range(idx)])
    }

    pub(crate) fn free_space(&self) -> usize {
        let header = self.header();
        header.free_end as usize - header.free_start as usize
    }

    pub(crate) fn key_at(&self, idx: usize) -> &[u8] {
        let slot = self.read_slot(idx);
        &self[slot.key_range()]
    }

    pub(crate) fn binary_search(&self, key: &[u8]) -> Result<usize, usize> {
        branchless_binary_search(self.slots(), &self[..], key)
    }

    pub(crate) fn leftmost_child(&self) -> PageId {
        self.header().leftmost_child
    }

    #[inline]
    pub(crate) fn child_offset_at_pos(&self, pos: usize) -> usize {
        if pos == 0 {
            PageHeader::LEFTMOST_CHILD_OFFSET
        } else {
            InternalSlot::range(pos - 1).start + std::mem::offset_of!(InternalSlot, child)
        }
    }

    #[inline]
    pub(crate) fn lookup_child_offset(&self, key: &[u8]) -> usize {
        self.child_offset_at_pos(self.child_pos(key))
    }

    pub(crate) fn child_at(&self, idx: usize) -> PageId {
        self.read_slot(idx).child
    }

    pub(crate) fn lookup_child(&self, key: &[u8]) -> PageId {
        match self.binary_search(key) {
            Ok(idx) => self.child_at(idx),
            Err(0) => self.leftmost_child(),
            Err(idx) => self.child_at(idx - 1),
        }
    }

    pub(crate) fn child_pos(&self, key: &[u8]) -> usize {
        match self.binary_search(key) {
            Ok(i) => i + 1,
            Err(i) => i,
        }
    }

    pub(crate) fn child_at_pos(&self, pos: usize) -> PageId {
        if pos == 0 {
            self.leftmost_child()
        } else {
            self.child_at(pos - 1)
        }
    }

    pub(crate) fn used_bytes(&self) -> usize {
        self.slots()
            .iter()
            .map(|s| SLOT_SIZE + s.payload_len())
            .sum()
    }
}

impl<P: DerefMut<Target = RawPage<CAPACITY>>, const CAPACITY: usize> InternalPage<P, CAPACITY> {
    #[inline(always)]
    pub(crate) fn header_mut(&mut self) -> &mut PageHeader {
        PageHeader::from_bytes_mut(&mut self[..PAGE_HEADER_SIZE])
    }

    #[inline(always)]
    pub(crate) fn write_slot(&mut self, idx: usize, slot: InternalSlot) {
        *InternalSlot::from_bytes_mut::<InternalSlot>(&mut self[InternalSlot::range(idx)]) = slot;
    }

    #[inline(always)]
    pub(crate) fn slot_mut(&mut self, idx: usize) -> &mut InternalSlot {
        InternalSlot::from_bytes_mut::<InternalSlot>(&mut self[InternalSlot::range(idx)])
    }

    #[inline(always)]
    pub(crate) fn set_leftmost_child(&mut self, child: PageId) {
        let header = self.header_mut();
        header.leftmost_child = child;
    }

    pub(crate) fn insert(&mut self, key: &[u8], right_child: PageId) -> Result<(), PageError> {
        if key.len() > Self::MAX_KEY_SIZE {
            return Err(PageError::EntryTooLarge);
        }

        let needed = SLOT_SIZE + key.len();
        if self.free_space() < needed {
            self.compact();
            if self.free_space() < needed {
                return Err(PageError::PageFull);
            }
        }

        let idx = self
            .binary_search(key)
            .expect_err("duplicate separator key in internal page");

        let old_slot_count = self.header().slot_count as usize;
        let new_free_end = self.header().free_end as usize - key.len();
        self[new_free_end..new_free_end + key.len()].copy_from_slice(key);

        if idx < old_slot_count {
            let start = PAGE_HEADER_SIZE + idx * SLOT_SIZE;
            let end = PAGE_HEADER_SIZE + old_slot_count * SLOT_SIZE;
            self.copy_within(start..end, start + SLOT_SIZE);
        }

        self.write_slot(
            idx,
            InternalSlot {
                offset: new_free_end as u16,
                key_len: key.len() as u16,
                child: right_child,
                key_head: InternalSlot::make_key_head(key),
            },
        );

        let header = self.header_mut();
        header.slot_count += 1;
        header.free_start += SLOT_SIZE as u16;
        header.free_end = new_free_end as u16;

        Ok(())
    }

    pub(crate) fn delete_slot(&mut self, idx: usize) {
        let slot_count = self.slot_count();
        assert!(idx < slot_count);

        let (removed_offset, removed_key_len) = {
            let s = self.read_slot(idx);
            (s.offset, s.key_len)
        };

        let start = PAGE_HEADER_SIZE + (idx + 1) * SLOT_SIZE;
        let end = PAGE_HEADER_SIZE + slot_count * SLOT_SIZE;
        self.copy_within(start..end, start - SLOT_SIZE);
        self[end - SLOT_SIZE..end].fill(0);

        let header = self.header_mut();
        header.slot_count -= 1;
        header.free_start -= SLOT_SIZE as u16;

        if header.slot_count == 0 {
            header.free_end = CAPACITY as u16;
        } else if removed_offset == header.free_end {
            header.free_end += removed_key_len;
        }
    }

    pub(crate) fn delete_child(&mut self, child: PageId) {
        debug_assert!(self.slot_count() > 0, "cannot remove the only child");

        if self.leftmost_child() == child {
            let first_child = self.read_slot(0).child;
            self.set_leftmost_child(first_child);
            self.delete_slot(0);
            return;
        }

        let idx = (0..self.slot_count())
            .find(|&i| self.child_at(i) == child)
            .expect("child must exist in parent");
        self.delete_slot(idx);
    }

    pub(crate) fn compact(&mut self) {
        const { assert!(CAPACITY <= u16::MAX as usize) };

        let mut scratch = RawPage::<CAPACITY>::new();
        let mut write_end = CAPACITY;
        let mut write_slot_idx = 0usize;

        {
            let old_bytes: &[u8] = &self[..];
            for old_slot in self.slots() {
                let payload_len = old_slot.payload_len();
                scratch[write_end - payload_len..write_end]
                    .copy_from_slice(&old_bytes[old_slot.key_range()]);
                write_end -= payload_len;

                let new_slot = InternalSlot {
                    offset: write_end as u16,
                    ..*old_slot
                };

                scratch[InternalSlot::range(write_slot_idx)].copy_from_slice(new_slot.as_bytes());
                write_slot_idx += 1;
            }
        }

        let free_start = PAGE_HEADER_SIZE + write_slot_idx * SLOT_SIZE;
        debug_assert!(free_start <= write_end);

        let header = self.header_mut();
        header.slot_count = write_slot_idx as u16;
        header.free_start = free_start as u16;
        header.free_end = write_end as u16;

        self[PAGE_HEADER_SIZE..].copy_from_slice(&scratch[PAGE_HEADER_SIZE..]);
    }
}
