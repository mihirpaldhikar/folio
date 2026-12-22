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
    OVERFLOW_REF_SIZE, OverflowRef, PAGE_HEADER_SIZE, PAGE_SIZE, PageError, PageHeader, PageType,
    RawPage, SLOT_SIZE,
};
use crate::pod::Pod;
use crate::{HasKeyHead, branchless_binary_search};
use std::ops::{Deref, DerefMut};

#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub(crate) struct LeafSlot {
    key_head: u64,        // 8 bytes
    offset: u16,          // 2 bytes
    key_len: u16,         // 2 bytes
    val_len: u16,         // 2 bytes
    pub(crate) flags: u8, // 1 byte
    _reserved: u8,        // 1 byte
}

const _: () = {
    assert!(size_of::<LeafSlot>() == SLOT_SIZE);
    assert!(align_of::<LeafSlot>() == 8);
};

unsafe impl Pod for LeafSlot {}

impl HasKeyHead for LeafSlot {
    type Head = u64;

    #[inline(always)]
    fn key_head(&self) -> u64 {
        self.key_head
    }
    #[inline(always)]
    fn key_range(&self) -> std::ops::Range<usize> {
        self.key_range()
    }
}

impl LeafSlot {
    const FLAG_TOMBSTONE: u8 = 1 << 0;
    pub(crate) const FLAG_OVERFLOW: u8 = 1 << 1;

    pub(crate) fn is_tombstone(&self) -> bool {
        self.flags & LeafSlot::FLAG_TOMBSTONE != 0
    }

    #[inline(always)]
    pub(crate) fn mark_tombstone(&mut self) {
        self.flags |= LeafSlot::FLAG_TOMBSTONE;
    }
    #[inline(always)]
    pub(crate) fn unmark_tombstone(&mut self) {
        self.flags &= !LeafSlot::FLAG_TOMBSTONE;
    }

    #[inline(always)]
    pub(crate) fn is_overflow(&self) -> bool {
        self.flags & LeafSlot::FLAG_OVERFLOW != 0
    }

    #[inline(always)]
    pub(crate) fn set_overflow(&mut self, is_overflow: bool) {
        if is_overflow {
            self.flags |= LeafSlot::FLAG_OVERFLOW;
        } else {
            self.flags &= !LeafSlot::FLAG_OVERFLOW;
        }
    }

    #[inline(always)]
    pub(crate) fn range(idx: usize) -> std::ops::Range<usize> {
        let start = PAGE_HEADER_SIZE + idx * SLOT_SIZE;
        let end = start + SLOT_SIZE;
        start..end
    }

    #[inline(always)]
    pub(crate) fn key_range(&self) -> std::ops::Range<usize> {
        let start = self.offset as usize;
        let end = start + self.key_len as usize;
        start..end
    }
    #[inline(always)]
    pub(crate) fn val_range(&self) -> std::ops::Range<usize> {
        let start = self.offset as usize + self.key_len as usize;
        let end = start + self.val_len as usize;
        start..end
    }

    #[inline(always)]
    pub(crate) fn payload_len(&self) -> usize {
        self.key_len as usize + self.val_len as usize
    }

    #[inline(always)]
    pub(crate) fn key_val_range(&self) -> std::ops::Range<usize> {
        let payload_len = self.payload_len();
        let start = self.offset as usize;
        let end = start + payload_len;
        start..end
    }
}

/// Leaf page contains key-value pair organized as a slotted page
#[derive(Debug, Copy, Clone)]
pub(crate) struct LeafPage<P, const CAPACITY: usize = PAGE_SIZE>(pub(crate) P);

impl<P, const CAPACITY: usize> LeafPage<P, CAPACITY> {
    pub(crate) const USABLE: usize = CAPACITY - PAGE_HEADER_SIZE;
    pub(crate) const MAX_KEY_SIZE: usize = Self::USABLE / 4;
    pub(crate) const MAX_INLINE_VAL_SIZE: usize = Self::USABLE / 2 - SLOT_SIZE - Self::MAX_KEY_SIZE;

    const _CHECKS: () = {
        assert!(SLOT_SIZE + Self::MAX_KEY_SIZE + Self::MAX_INLINE_VAL_SIZE <= Self::USABLE / 2);
        assert!(CAPACITY <= u16::MAX as usize);
    };
}

impl<P: Deref<Target = RawPage<CAPACITY>>, const CAPACITY: usize> Deref for LeafPage<P, CAPACITY> {
    type Target = RawPage<CAPACITY>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<P: DerefMut<Target = RawPage<CAPACITY>>, const CAPACITY: usize> DerefMut
    for LeafPage<P, CAPACITY>
{
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl<'a> LeafPage<&'a RawPage> {
    pub(crate) fn into_val(self, key: &[u8]) -> Option<&'a [u8]> {
        let idx = self.binary_search(key).ok()?;

        let slot = *self.read_slot(idx);
        if slot.is_tombstone() {
            return None;
        }

        let page: &'a RawPage = self.0;
        Some(&page[slot.val_range()])
    }

    pub(crate) fn into_entry(self, idx: usize) -> Option<(&'a [u8], &'a [u8])> {
        let slot = *self.read_slot(idx);

        if slot.is_tombstone() {
            return None;
        }

        let page: &'a RawPage = self.0;
        Some((&page[slot.key_range()], &page[slot.val_range()]))
    }

    #[inline]
    pub(crate) fn entry_at(&self, idx: usize) -> Option<(&'a [u8], &'a [u8])> {
        let slot = *self.read_slot(idx);

        if slot.is_tombstone() {
            return None;
        }

        let page: &'a RawPage = self.0;
        Some((&page[slot.key_range()], &page[slot.val_range()]))
    }

    #[inline]
    pub(crate) fn val_range_of(&self, key: &[u8]) -> Option<std::ops::Range<usize>> {
        let idx = self.binary_search(key).ok()?;
        let slot = *self.read_slot(idx);
        if slot.is_tombstone() {
            return None;
        }
        Some(slot.val_range())
    }

    #[inline]
    pub(crate) fn entry_at_with_flags(&self, idx: usize) -> Option<(&'a [u8], &'a [u8], bool)> {
        let slot = *self.read_slot(idx);
        if slot.is_tombstone() {
            return None;
        }
        let page: &'a RawPage = self.0;
        Some((
            &page[slot.key_range()],
            &page[slot.val_range()],
            slot.is_overflow(),
        ))
    }

    #[inline]
    pub(crate) fn val_entry_of(&self, key: &[u8]) -> Option<(std::ops::Range<usize>, bool)> {
        let idx = self.binary_search(key).ok()?;
        let slot = *self.read_slot(idx);
        if slot.is_tombstone() {
            return None;
        }
        Some((slot.val_range(), slot.is_overflow()))
    }
}

impl<P: Deref<Target = RawPage<CAPACITY>>, const CAPACITY: usize> LeafPage<P, CAPACITY> {
    pub(crate) fn open(raw: P) -> Result<Self, PageError> {
        if PageHeader::read(&*raw)?.page_type() != PageType::Leaf {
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
    pub(crate) fn live_slot_count(&self) -> usize {
        let header = self.header();
        header.slot_count as usize - header.tombstone_count as usize
    }

    #[inline(always)]
    pub(crate) fn live_bytes(&self) -> usize {
        debug_assert_eq!(self.header().live_bytes as usize, self.scan_live_bytes());
        self.header().live_bytes as usize
    }

    pub(crate) fn scan_live_bytes(&self) -> usize {
        self.slots()
            .iter()
            .filter(|s| !s.is_tombstone())
            .map(|s| SLOT_SIZE + s.payload_len())
            .sum()
    }

    #[inline(always)]
    pub(crate) fn slots(&self) -> &[LeafSlot] {
        let end = PAGE_HEADER_SIZE + self.slot_count() * SLOT_SIZE;
        LeafSlot::slice_from_bytes(&self[PAGE_HEADER_SIZE..end])
    }

    #[inline(always)]
    pub(crate) fn read_slot(&self, idx: usize) -> &LeafSlot {
        LeafSlot::from_bytes(&self[LeafSlot::range(idx)])
    }

    pub(crate) fn free_space(&self) -> usize {
        let header = self.header();
        header.free_end as usize - header.free_start as usize
    }

    pub(crate) fn key_at(&self, idx: usize) -> &[u8] {
        let slot = self.read_slot(idx);
        &self[slot.key_range()]
    }

    pub(crate) fn val_at(&self, idx: usize) -> &[u8] {
        let slot = self.read_slot(idx);
        &self[slot.val_range()]
    }

    pub(crate) fn binary_search(&self, key: &[u8]) -> Result<usize, usize> {
        branchless_binary_search(self.slots(), &self[..], key)
    }

    pub(crate) fn get(&self, key: &[u8]) -> Option<&[u8]> {
        let idx = self.binary_search(key).ok()?;

        if self.read_slot(idx).is_tombstone() {
            return None;
        }

        Some(self.val_at(idx))
    }

    pub(crate) fn split_slot_for_balance(&self) -> (usize, usize) {
        let slots = self.slots();
        let first = slots
            .iter()
            .position(|s| !s.is_tombstone())
            .expect("page has live entries");
        let last = slots
            .iter()
            .rposition(|s| !s.is_tombstone())
            .expect("page has live entries");
        debug_assert!(first < last);

        let total = self.live_bytes();
        let (mut acc, mut best) = (0usize, usize::MAX);
        let (mut at, mut at_bytes) = (last, 0usize);

        for (i, s) in slots[..last].iter().enumerate() {
            if !s.is_tombstone() {
                acc += SLOT_SIZE + s.payload_len();
            }
            if i < first {
                continue;
            }
            let worst = acc.max(total - acc);
            if worst < best {
                best = worst;
                at = i + 1;
                at_bytes = acc;
            } else if acc * 2 >= total {
                break;
            }
        }
        (at, at_bytes)
    }
}

impl<P: DerefMut<Target = RawPage<CAPACITY>>, const CAPACITY: usize> LeafPage<P, CAPACITY> {
    #[inline(always)]
    pub(crate) fn header_mut(&mut self) -> &mut PageHeader {
        PageHeader::from_bytes_mut(&mut self[..PAGE_HEADER_SIZE])
    }

    #[inline(always)]
    pub(crate) fn write_slot(&mut self, idx: usize, slot: LeafSlot) {
        *LeafSlot::from_bytes_mut::<LeafSlot>(&mut self[LeafSlot::range(idx)]) = slot;
    }

    #[inline(always)]
    pub(crate) fn slot_mut(&mut self, idx: usize) -> &mut LeafSlot {
        LeafSlot::from_bytes_mut::<LeafSlot>(&mut self[LeafSlot::range(idx)])
    }

    #[inline(always)]
    fn adjust_live(&mut self, add: usize, sub: usize) {
        let h = self.header_mut();
        let v = h.live_bytes as usize + add;
        debug_assert!(v >= sub && v - sub <= Self::USABLE);
        h.live_bytes = (v - sub) as u16;
    }

    pub(crate) fn recompute_live_bytes(&mut self) {
        let v = self.scan_live_bytes();
        self.header_mut().live_bytes = v as u16;
    }

    #[inline(always)]
    fn reset(&mut self) {
        let h = self.header_mut();
        h.slot_count = 0;
        h.tombstone_count = 0;
        h.free_start = PAGE_HEADER_SIZE as u16;
        h.free_end = CAPACITY as u16;
        h.live_bytes = 0;
    }

    pub(crate) fn append_with_flags(
        &mut self,
        key: &[u8],
        val: &[u8],
        flags: u8,
    ) -> Result<(), PageError> {
        let needed = SLOT_SIZE + key.len() + val.len();
        if self.free_space() < needed {
            return Err(PageError::PageFull);
        }
        debug_assert!(
            self.slot_count() == 0 || self.key_at(self.slot_count() - 1) < key,
            "append requires strictly increasing keys"
        );

        let offset = self.push_payload(key, val);
        let idx = self.slot_count();

        let header = self.header_mut();
        header.slot_count += 1;
        header.free_start += SLOT_SIZE as u16;

        self.write_slot(
            idx,
            LeafSlot {
                key_head: LeafSlot::make_key_head(key),
                offset: offset as u16,
                key_len: key.len() as u16,
                val_len: val.len() as u16,
                flags,
                _reserved: 0,
            },
        );
        self.adjust_live(needed, 0);
        Ok(())
    }

    pub(crate) fn append(&mut self, key: &[u8], val: &[u8]) -> Result<(), PageError> {
        self.append_with_flags(key, val, 0)
    }

    pub(crate) fn split_off<Q>(&mut self, at: usize, right: &mut LeafPage<Q, CAPACITY>)
    where
        Q: DerefMut<Target = RawPage<CAPACITY>>,
    {
        debug_assert_eq!(right.slot_count(), 0);
        let n = self.slot_count();
        debug_assert!(at <= n);

        let (mut moved_tombs, mut moved_live) = (0usize, 0usize);
        for i in at..n {
            let slot = *self.read_slot(i);
            if slot.is_tombstone() {
                moved_tombs += 1;
                continue;
            }
            moved_live += SLOT_SIZE + slot.payload_len();
            right
                .append_with_flags(self.key_at(i), self.val_at(i), slot.flags)
                .expect("half a page always fits in an empty page");
        }

        let h = self.header_mut();
        h.slot_count = at as u16;
        h.tombstone_count -= moved_tombs as u16;
        h.free_start = (PAGE_HEADER_SIZE + at * SLOT_SIZE) as u16;
        h.live_bytes -= moved_live as u16;
    }

    pub(crate) fn insert(&mut self, key: &[u8], val: &[u8]) -> Result<(), PageError> {
        self.insert_entry(key, val, false).map(|_| ())
    }

    pub(crate) fn insert_entry(
        &mut self,
        key: &[u8],
        val: &[u8],
        is_overflow: bool,
    ) -> Result<Option<OverflowRef>, PageError> {
        if key.len() > Self::MAX_KEY_SIZE {
            return Err(PageError::EntryTooLarge);
        }
        if is_overflow {
            debug_assert_eq!(val.len(), OVERFLOW_REF_SIZE);
        } else if val.len() > Self::MAX_INLINE_VAL_SIZE {
            return Err(PageError::EntryTooLarge);
        }

        let payload_len = key.len() + val.len();

        match self.binary_search(key) {
            Ok(mut idx) => {
                let old = *self.read_slot(idx);
                let was_tombstone = old.is_tombstone();
                let old_ovf = if !was_tombstone && old.is_overflow() {
                    Some(OverflowRef::from_bytes(&self[old.val_range()])?)
                } else {
                    None
                };

                let (add, sub) = if was_tombstone {
                    (SLOT_SIZE + payload_len, 0)
                } else {
                    (val.len(), old.val_len as usize)
                };

                if val.len() <= old.val_len as usize {
                    let start = old.offset as usize + old.key_len as usize;
                    self[start..start + val.len()].copy_from_slice(val);

                    let slot = self.slot_mut(idx);
                    slot.val_len = val.len() as u16;
                    slot.unmark_tombstone();
                    slot.set_overflow(is_overflow);

                    if was_tombstone {
                        self.header_mut().tombstone_count -= 1;
                    }
                    self.adjust_live(add, sub);
                    return Ok(old_ovf);
                }

                if self.free_space() < payload_len {
                    self.compact();
                    if was_tombstone {
                        return self.insert_entry(key, val, is_overflow);
                    }
                    if self.free_space() < payload_len {
                        return Err(PageError::PageFull);
                    }
                    idx = self
                        .binary_search(key)
                        .expect("live key must survive compaction");
                }

                let offset = self.push_payload(key, val);

                let slot = self.slot_mut(idx);
                slot.offset = offset as u16;
                slot.val_len = val.len() as u16;
                slot.unmark_tombstone();
                slot.set_overflow(is_overflow);

                if was_tombstone {
                    self.header_mut().tombstone_count -= 1;
                }
                self.adjust_live(add, sub);
                Ok(old_ovf)
            }
            Err(mut idx) => {
                let needed = SLOT_SIZE + payload_len;

                if self.free_space() < needed {
                    if Self::USABLE - self.live_bytes() < needed {
                        return Err(PageError::PageFull);
                    }
                    self.compact();
                    idx = self
                        .binary_search(key)
                        .expect_err("key must still be absent");
                }

                let offset = self.push_payload(key, val);

                let slot_count = self.header().slot_count as usize;
                if idx < slot_count {
                    let start = PAGE_HEADER_SIZE + idx * SLOT_SIZE;
                    let end = PAGE_HEADER_SIZE + slot_count * SLOT_SIZE;
                    self.copy_within(start..end, start + SLOT_SIZE);
                }

                let header = self.header_mut();
                header.slot_count += 1;
                header.free_start += SLOT_SIZE as u16;

                self.write_slot(
                    idx,
                    LeafSlot {
                        key_head: LeafSlot::make_key_head(key),
                        offset: offset as u16,
                        key_len: key.len() as u16,
                        val_len: val.len() as u16,
                        flags: if is_overflow {
                            LeafSlot::FLAG_OVERFLOW
                        } else {
                            0
                        },
                        _reserved: 0,
                    },
                );
                self.adjust_live(needed, 0);
                Ok(None)
            }
        }
    }

    fn push_payload(&mut self, key: &[u8], val: &[u8]) -> usize {
        let old_free_end = self.header().free_end as usize;
        let new_free_end = old_free_end - key.len() - val.len();

        self[new_free_end..new_free_end + key.len()].copy_from_slice(key);
        self[new_free_end + key.len()..old_free_end].copy_from_slice(val);

        self.header_mut().free_end = new_free_end as u16;
        new_free_end
    }

    pub(crate) fn delete_at(&mut self, idx: usize) -> bool {
        let slot = self.slot_mut(idx);
        if slot.is_tombstone() {
            return false;
        }
        let freed = SLOT_SIZE + slot.payload_len();
        slot.mark_tombstone();
        self.adjust_live(0, freed);

        let header = self.header_mut();
        header.tombstone_count += 1;
        if header.tombstone_count == header.slot_count {
            self.reset();
        }
        true
    }

    pub(crate) fn delete(&mut self, key: &[u8]) -> bool {
        match self.binary_search(key) {
            Ok(idx) => self.delete_at(idx),
            Err(_) => false,
        }
    }

    pub(crate) fn compact(&mut self) {
        const { assert!(CAPACITY <= u16::MAX as usize) };

        let used = (self.header().free_start as usize - PAGE_HEADER_SIZE)
            + (CAPACITY - self.header().free_end as usize);
        if used == self.live_bytes() {
            return;
        }

        let mut scratch = RawPage::<CAPACITY>::new();
        let mut write_end = CAPACITY;
        let mut write_slot_idx = 0usize;

        {
            let old_bytes: &[u8] = &self[..];
            for old_slot in self.slots() {
                if old_slot.is_tombstone() {
                    continue;
                }

                let payload_len = old_slot.payload_len();
                scratch[write_end - payload_len..write_end]
                    .copy_from_slice(&old_bytes[old_slot.key_val_range()]);
                write_end -= payload_len;

                let new_slot = LeafSlot {
                    offset: write_end as u16,
                    ..*old_slot
                };

                scratch[LeafSlot::range(write_slot_idx)].copy_from_slice(new_slot.as_bytes());
                write_slot_idx += 1;
            }
        }

        let free_start = PAGE_HEADER_SIZE + write_slot_idx * SLOT_SIZE;
        debug_assert!(free_start <= write_end);

        let header = self.header_mut();
        header.slot_count = write_slot_idx as u16;
        header.tombstone_count = 0;
        header.free_start = free_start as u16;
        header.free_end = write_end as u16;

        self[PAGE_HEADER_SIZE..].copy_from_slice(&scratch[PAGE_HEADER_SIZE..]);
    }
}
