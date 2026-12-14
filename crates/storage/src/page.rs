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
use crate::pod::Pod;
use std::ops::{Deref, DerefMut};

/// Page size for debug builds.
///
/// Lower page size helps in visualizing the layout.
#[cfg(debug_assertions)]
pub const PAGE_SIZE: usize = 128;

/// Page size for release builds.
#[cfg(not(debug_assertions))]
pub const PAGE_SIZE: usize = 4096;

/// A scratch page is twice that of the PAGE_SIZE
/// so that all the contents of the page are guaranteed to be fit while performing operations.
pub const SCRATCH_SIZE: usize = 2 * PAGE_SIZE;

/// Represents the size occupied by the page header in the page.
pub const PAGE_HEADER_SIZE: usize = 24;

/// Represents the version of the page. Breaking changes must bump the version.
pub const PAGE_VERSION: usize = 1;

pub const PAGE_MAGIC: [u8; 4] = *b"FLPG";

/// Represents a pointer to the page.
pub type PageId = u32;

/// Represents the NULL page.
pub const NULL_PAGE_ID: u32 = u32::MAX;

/// Represents the size of the slot entry in a slotted page.
pub const SLOT_SIZE: usize = 12;

pub(crate) const MAX_KEY_SIZE: usize = LeafPage::<&'static RawPage, PAGE_SIZE>::MAX_KEY_SIZE;
pub(crate) const MAX_INLINE_VAL_SIZE: usize =
    LeafPage::<&'static RawPage, PAGE_SIZE>::MAX_INLINE_VAL_SIZE;

const _: () = {
    assert!(
        LeafPage::<RawPage<PAGE_SIZE>, PAGE_SIZE>::MAX_KEY_SIZE
            == InternalPage::<RawPage<PAGE_SIZE>, PAGE_SIZE>::MAX_KEY_SIZE
    );
    assert!(MAX_KEY_SIZE <= u16::MAX as usize);
};

/// RawPage holds the actual page bytes. It doesn't know what those bytes represent.
#[derive(Debug, Copy, Clone)]
#[repr(align(64))]
pub struct RawPage<const CAPACITY: usize = PAGE_SIZE>([u8; CAPACITY]);

impl<const CAPACITY: usize> RawPage<CAPACITY> {
    pub fn new() -> Self {
        Self([0u8; CAPACITY])
    }
}

impl<const CAPACITY: usize> Deref for RawPage<CAPACITY> {
    type Target = [u8; CAPACITY];

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<const CAPACITY: usize> DerefMut for RawPage<CAPACITY> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

/// Represents the type of the page in BTree
#[repr(u8)]
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum PageType {
    /// Internal page holds keys
    Internal = 0,
    /// Leaf page holds key and value.
    Leaf = 1,
    /// Free page is a page that is available for reuse.
    Free = 2,
}

#[derive(Debug, thiserror::Error)]
pub enum PageError {
    #[error("page header appears to corrupted")]
    CorruptedHeader,
    #[error("page appears to corrupted")]
    CorruptedPage,
    #[error("page has invalid magic number")]
    InvalidPageMagic,
    #[error("page has invalid page type")]
    InvalidPageType,
    #[error("required page version is {required}, but received {received}")]
    VersionMismatch { required: usize, received: usize },
    #[error("no space left in the page")]
    PageFull,
    #[error("entry too large")]
    EntryTooLarge,
}

impl From<PageType> for u8 {
    fn from(value: PageType) -> Self {
        value as u8
    }
}

impl TryFrom<u8> for PageType {
    type Error = PageError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(PageType::Internal),
            1 => Ok(PageType::Leaf),
            2 => Ok(PageType::Free),
            _ => Err(PageError::InvalidPageType),
        }
    }
}

#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub(crate) struct PageHeader {
    pub(crate) next_page: PageId,      // 4 bytes
    pub(crate) previous_page: PageId,  // 4 bytes
    pub(crate) leftmost_child: PageId, // 4 bytes
    pub(crate) slot_count: u16,        // 2 bytes
    pub(crate) tombstone_count: u16,   // 2 bytes
    pub(crate) free_start: u16,        // 2 bytes
    pub(crate) free_end: u16,          // 2 bytes
    pub(crate) page_type: u8,          // 1 byte
    _reserved: [u8; 3],                // 3 bytes
}

unsafe impl Pod for PageHeader {}

const _: () = {
    assert!(size_of::<PageHeader>() == PAGE_HEADER_SIZE);
    assert!(align_of::<PageHeader>() == 4);
};

impl PageHeader {
    pub(crate) fn new(page_type: PageType) -> Self {
        Self::with_page_size(page_type, PAGE_SIZE)
    }

    pub(crate) fn with_page_size(page_type: PageType, page_size: usize) -> Self {
        Self {
            page_type: page_type as u8,
            tombstone_count: 0,
            next_page: NULL_PAGE_ID,
            previous_page: NULL_PAGE_ID,
            leftmost_child: NULL_PAGE_ID,
            slot_count: 0,
            free_start: PAGE_HEADER_SIZE as u16,
            free_end: page_size as u16,
            _reserved: [0u8; 3],
        }
    }

    #[inline(always)]
    pub fn page_type(&self) -> PageType {
        PageType::try_from(self.page_type)
            .expect("page type is validated in PageHeader::read and PageHeader::read_mut")
    }

    #[inline]
    pub(crate) fn read<const CAPACITY: usize>(buf: &RawPage<CAPACITY>) -> Result<&Self, PageError> {
        let header = Self::from_bytes::<Self>(&buf[..PAGE_HEADER_SIZE]);

        PageType::try_from(header.page_type)?;

        if header.free_start >= header.free_end {
            return Err(PageError::CorruptedHeader);
        }

        Ok(header)
    }

    #[inline]
    pub(crate) fn read_mut<const CAPACITY: usize>(
        buf: &mut RawPage<CAPACITY>,
    ) -> Result<&mut Self, PageError> {
        let header = Self::from_bytes_mut::<Self>(&mut buf[..PAGE_HEADER_SIZE]);

        PageType::try_from(header.page_type)?;

        Ok(header)
    }

    #[inline]
    pub(crate) fn write<const CAPACITY: usize>(&self, buf: &mut RawPage<CAPACITY>) {
        *Self::from_bytes_mut::<Self>(&mut buf[..PAGE_HEADER_SIZE]) = *self;
    }
}

#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub(crate) struct LeafSlot {
    key_prefix: u32, // 4 bytes
    offset: u16,     // 2 bytes
    key_len: u16,    // 2 bytes
    val_len: u16,    // 2 bytes
    flags: u8,       // 1 byte
    _reserved: u8,   // 1 byte
}

const _: () = {
    assert!(size_of::<LeafSlot>() == SLOT_SIZE);
    assert!(align_of::<LeafSlot>() == 4);
};

unsafe impl Pod for LeafSlot {}

impl LeafSlot {
    const FLAG_TOMBSTONE: u8 = 1 << 0;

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

#[inline(always)]
fn make_key_prefix(key: &[u8]) -> u32 {
    assert!(key.len() >= 4, "key len must be >= 4");
    let mut buf = [0u8; 4];
    let n = key.len().min(4);
    buf[..n].copy_from_slice(&key[..n]);
    u32::from_be_bytes(buf)
}

/// Leaf page contains key-value pair organized as a slotted page
#[derive(Debug, Copy, Clone)]
pub(crate) struct LeafPage<P, const CAPACITY: usize = PAGE_SIZE>(P);

impl<P, const CAPACITY: usize> LeafPage<P, CAPACITY> {
    const USABLE: usize = CAPACITY - PAGE_HEADER_SIZE;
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
        let target_head = make_key_prefix(key);
        self.slots().binary_search_by(|slot| {
            slot.key_prefix
                .cmp(&target_head)
                .then_with(|| self[slot.key_range()].cmp(key))
        })
    }

    pub(crate) fn get(&self, key: &[u8]) -> Option<&[u8]> {
        let idx = self.binary_search(key).ok()?;

        if self.read_slot(idx).is_tombstone() {
            return None;
        }

        Some(self.val_at(idx))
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
    fn reset(&mut self) {
        let h = self.header_mut();
        h.slot_count = 0;
        h.tombstone_count = 0;
        h.free_start = PAGE_HEADER_SIZE as u16;
        h.free_end = CAPACITY as u16;
    }

    pub(crate) fn insert(&mut self, key: &[u8], val: &[u8]) -> Result<(), PageError> {
        if key.len() > Self::MAX_KEY_SIZE || val.len() > Self::MAX_INLINE_VAL_SIZE {
            return Err(PageError::EntryTooLarge);
        }

        let payload_len = key.len() + val.len();

        match self.binary_search(key) {
            Ok(mut idx) => {
                let old = *self.read_slot(idx);
                let was_tombstone = old.is_tombstone();

                if val.len() <= old.val_len as usize {
                    let start = old.offset as usize + old.key_len as usize;
                    self[start..start + val.len()].copy_from_slice(val);

                    let slot = self.slot_mut(idx);
                    slot.val_len = val.len() as u16;
                    slot.unmark_tombstone();

                    if was_tombstone {
                        self.header_mut().tombstone_count -= 1;
                    }
                    return Ok(());
                }

                if self.free_space() < payload_len {
                    self.compact();

                    if was_tombstone {
                        return self.insert(key, val);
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

                if was_tombstone {
                    self.header_mut().tombstone_count -= 1;
                }
                Ok(())
            }
            Err(mut idx) => {
                let needed = SLOT_SIZE + payload_len;

                if self.free_space() < needed {
                    self.compact();

                    if self.free_space() < needed {
                        return Err(PageError::PageFull);
                    }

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
                        key_prefix: make_key_prefix(key),
                        offset: offset as u16,
                        key_len: key.len() as u16,
                        val_len: val.len() as u16,
                        flags: 0,
                        _reserved: 0,
                    },
                );
                Ok(())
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

    pub(crate) fn delete(&mut self, key: &[u8]) -> bool {
        let idx = match self.binary_search(key) {
            Ok(idx) => idx,
            Err(_) => return false,
        };

        let slot = self.slot_mut(idx);
        if slot.is_tombstone() {
            return false;
        }

        slot.mark_tombstone();

        let header = self.header_mut();
        header.tombstone_count += 1;

        if header.tombstone_count == header.slot_count {
            self.reset();
        }

        true
    }

    pub(crate) fn compact(&mut self) {
        const { assert!(CAPACITY <= u16::MAX as usize) };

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

#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub(crate) struct InternalSlot {
    offset: u16,   // 2bytes
    key_len: u16,  // 2bytes
    child: PageId, // 4bytes
    key_head: u32, // 4bytes
}

const _: () = {
    assert!(size_of::<InternalSlot>() == SLOT_SIZE);
    assert!(align_of::<InternalSlot>() == 4);
};

unsafe impl Pod for InternalSlot {}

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
pub(crate) struct InternalPage<P, const CAPACITY: usize = PAGE_SIZE>(P);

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
        LeafSlot::slice_from_bytes(&self[PAGE_HEADER_SIZE..end])
    }

    #[inline(always)]
    pub(crate) fn read_slot(&self, idx: usize) -> &InternalSlot {
        LeafSlot::from_bytes(&self[InternalSlot::range(idx)])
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
        let mut lo = 0;
        let mut hi = self.slot_count();
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            match self.key_at(mid).cmp(key) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => return Ok(mid),
            }
        }
        Err(lo)
    }

    pub(crate) fn leftmost_child(&self) -> PageId {
        self.header().leftmost_child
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
                key_head: make_key_prefix(key),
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

pub(crate) enum Page<P> {
    Leaf(LeafPage<P>),
    Internal(InternalPage<P>),
}

impl<P: Deref<Target = RawPage>> Page<P> {
    pub(crate) fn open(raw: P) -> Result<Self, PageError> {
        let header = PageHeader::read(&*raw)?;
        match header.page_type() {
            PageType::Leaf => Ok(Page::Leaf(LeafPage(raw))),
            PageType::Internal => Ok(Page::Internal(InternalPage(raw))),
            PageType::Free => Err(PageError::InvalidPageType),
        }
    }
}

impl<P> Page<P> {
    pub(crate) fn into_leaf(self) -> Result<LeafPage<P>, PageError> {
        match self {
            Page::Leaf(leaf) => Ok(leaf),
            Page::Internal(_) => Err(PageError::InvalidPageType),
        }
    }

    pub(crate) fn into_internal(self) -> Result<InternalPage<P>, PageError> {
        match self {
            Page::Internal(internal) => Ok(internal),
            Page::Leaf(_) => Err(PageError::InvalidPageType),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_header() -> PageHeader {
        PageHeader::new(PageType::Leaf)
    }

    #[test]
    fn check_raw_page_size() {
        let raw_page = RawPage::<PAGE_SIZE>::new();
        assert_eq!(
            raw_page.0.len(),
            PAGE_SIZE,
            "raw page is not of size {PAGE_SIZE}"
        )
    }

    #[test]
    fn check_raw_scratch_size() {
        let scratch_page = RawPage::<SCRATCH_SIZE>::new();
        assert_eq!(
            scratch_page.0.len(),
            SCRATCH_SIZE,
            "scratch page is not of size {SCRATCH_SIZE}"
        )
    }

    #[test]
    fn test_valid_page_header() {
        let header = valid_header();

        assert_eq!(header.next_page, NULL_PAGE_ID);
        assert_eq!(header.previous_page, NULL_PAGE_ID);
        assert_eq!(header.slot_count, 0);
    }
}
