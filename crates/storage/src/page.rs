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
pub const PAGE_HEADER_SIZE: usize = 32;

/// Represents the version of the page. Breaking changes must bump the version.
pub const PAGE_VERSION: usize = 1;

pub const PAGE_MAGIC: [u8; 4] = *b"FLPG";

/// Represents a pointer to the page.
pub type PageId = u32;

/// Represents the NULL page.
pub const NULL_PAGE_ID: u32 = u32::MAX;

/// Represents the size of the slot entry in a slotted page.
pub const SLOT_SIZE: usize = 12;
const MAX_KEY_SIZE: usize = (PAGE_SIZE - PAGE_HEADER_SIZE) / 4;
const MAX_INLINE_VAL_SIZE: usize = (PAGE_SIZE - PAGE_HEADER_SIZE) / 2 - SLOT_SIZE - MAX_KEY_SIZE;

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
    #[error("page has invalid magic number")]
    InvalidPageMagic,
    #[error("page has invalid page type")]
    InvalidPageType,
    #[error("required page version is {required}, but received {received}")]
    VersionMismatch { required: usize, received: usize },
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
    magic: [u8; 4],                   // 4 bytes
    version: u8,                      // 1 byte
    pub(crate) page_type: u8,         // 1 byte
    _padding: [u8; 2],                // 2 bytes
    pub(crate) next_page: PageId,     // 4 bytes
    pub(crate) previous_page: PageId, // 4 bytes
    pub(crate) slot_count: u16,       // 2 bytes
    pub(crate) free_start: u16,       // 2 bytes
    pub(crate) free_end: u16,         // 2 bytes
    _reserved: [u8; 10],              // 10 bytes
}

unsafe impl Pod for PageHeader {}

const _: () = {
    assert!(size_of::<PageHeader>() == PAGE_HEADER_SIZE);
    assert!(align_of::<PageHeader>() == 4);
};

impl PageHeader {
    pub(crate) fn new(page_type: PageType) -> Self {
        Self {
            magic: PAGE_MAGIC,
            version: PAGE_VERSION as u8,
            page_type: page_type as u8,
            _padding: [0u8; 2],
            next_page: NULL_PAGE_ID,
            previous_page: NULL_PAGE_ID,
            slot_count: 0,
            free_start: PAGE_HEADER_SIZE as u16,
            free_end: PAGE_SIZE as u16,
            _reserved: [0u8; 10],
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
        if header.magic != PAGE_MAGIC {
            return Err(PageError::InvalidPageMagic);
        }

        let version = header.version as usize;
        if version != PAGE_VERSION {
            return Err(PageError::VersionMismatch {
                required: PAGE_VERSION,
                received: version,
            });
        }

        PageType::try_from(header.page_type)?;

        if header.free_end >= header.free_start {
            return Err(PageError::CorruptedHeader);
        }

        Ok(header)
    }

    #[inline]
    pub(crate) fn read_mut<const CAPACITY: usize>(
        buf: &mut RawPage<CAPACITY>,
    ) -> Result<&mut Self, PageError> {
        let header = Self::from_bytes_mut::<Self>(&mut buf[..PAGE_HEADER_SIZE]);
        if header.magic != PAGE_MAGIC {
            return Err(PageError::InvalidPageMagic);
        }

        let version = header.version as usize;
        if version != PAGE_VERSION {
            return Err(PageError::VersionMismatch {
                required: PAGE_VERSION,
                received: version,
            });
        }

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

unsafe impl Pod for LeafSlot {}

impl LeafSlot {
    const FLAG_TOMBSTONE: u8 = 1 << 0;

    pub(crate) fn is_tombstone(&self) -> bool {
        self.flags & LeafSlot::FLAG_TOMBSTONE != 0
    }

    pub(crate) fn mark_tombstone(&mut self) {
        self.flags |= LeafSlot::FLAG_TOMBSTONE;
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
}

const _: () = {
    assert!(size_of::<LeafSlot>() == SLOT_SIZE);
    assert!(align_of::<LeafSlot>() == 4);
};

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
    pub(crate) fn slots(&self) -> &[LeafSlot] {
        let end = PAGE_HEADER_SIZE + self.slot_count() * SLOT_SIZE;
        LeafSlot::slice_from_bytes(&self[PAGE_HEADER_SIZE..end])
    }

    #[inline(always)]
    pub(crate) fn read_slot(&self, idx: usize) -> &LeafSlot {
        let end = PAGE_HEADER_SIZE + idx * SLOT_SIZE;
        LeafSlot::from_bytes(&self[idx..end])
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

    pub(crate) fn insert(&mut self, key: &[u8], val: &[u8]) -> Result<(), PageError> {
        todo!()
    }

    pub(crate) fn delete(&mut self, key: &[u8]) -> bool {
        todo!()
    }

    pub(crate) fn compact(&mut self) {
        todo!()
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

        assert_eq!(header.magic, PAGE_MAGIC);
        assert_eq!(header.version, PAGE_VERSION as u8);
        assert_eq!(header.next_page, NULL_PAGE_ID);
        assert_eq!(header.previous_page, NULL_PAGE_ID);
        assert_eq!(header.slot_count, 0);
    }
}
