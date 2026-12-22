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
mod header;
mod internal;
mod leaf;
mod meta;
mod overflow;
mod store;

use crate::pod::Pod;
pub(crate) use header::PageHeader;
pub(crate) use internal::InternalPage;
pub(crate) use leaf::{LeafPage, LeafSlot};
pub(crate) use meta::{
    INITIAL_CATALOG_ROOT, META_PAGE_A, META_PAGE_B, MetaData, MetaPage, is_meta_page,
};
pub(crate) use overflow::{OVERFLOW_REF_SIZE, OverflowPage, OverflowRef};
use std::ops::{Deref, DerefMut};
pub use store::{DiskStore, MemoryStore, PageStore};

pub const PAGE_SIZE: usize = 4096;

/// A scratch page is twice that of the PAGE_SIZE
/// so that all the contents of the page are guaranteed to be fit while performing operations.
pub const SCRATCH_SIZE: usize = 2 * PAGE_SIZE;

/// Represents the size occupied by the page header in the page.
pub const PAGE_HEADER_SIZE: usize = 48;

/// Represents the version of the page. Breaking changes must bump the version.
pub const FILE_VERSION: u32 = 1;

pub const FILE_MAGIC: [u8; 8] = *b"FOLIO_DB";

/// Represents a pointer to the page.
pub type PageId = u64;

/// Represents the NULL page.
pub const NULL_PAGE_ID: PageId = PageId::MAX;

pub(crate) const META_PAGE_ID: PageId = 0;

/// Represents the size of the slot entry in a slotted page.
pub const SLOT_SIZE: usize = 16;

pub(crate) const MAX_KEY_SIZE: usize = LeafPage::<&'static RawPage, PAGE_SIZE>::MAX_KEY_SIZE;
pub(crate) const MAX_INLINE_VAL_SIZE: usize =
    LeafPage::<&'static RawPage, PAGE_SIZE>::MAX_INLINE_VAL_SIZE;
pub(crate) const USABLE: usize = LeafPage::<&'static RawPage, PAGE_SIZE>::USABLE;
pub(crate) const MIN_FILL: usize = USABLE / 4;
pub(crate) const MERGE_LIMIT: usize = USABLE * 3 / 4;

const CHECKSUM_START: usize = std::mem::offset_of!(PageHeader, checksum);
const CHECKSUM_END: usize = CHECKSUM_START + size_of::<u32>();

pub(crate) const METADATA_SIZE: usize = 72;
pub(crate) const METADATA_START: usize = PAGE_HEADER_SIZE;
pub(crate) const METADATA_END: usize = METADATA_START + METADATA_SIZE;

const _: () = {
    assert!(
        LeafPage::<RawPage<PAGE_SIZE>, PAGE_SIZE>::MAX_KEY_SIZE
            == InternalPage::<RawPage<PAGE_SIZE>, PAGE_SIZE>::MAX_KEY_SIZE
    );
    assert!(MAX_KEY_SIZE <= u16::MAX as usize);
};

/// RawPage holds the actual page bytes. It doesn't know what those bytes represent.
#[derive(Debug, Copy, Clone)]
#[repr(C, align(4096))]
pub struct RawPage<const CAPACITY: usize = PAGE_SIZE>([u8; CAPACITY]);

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

impl<const CAPACITY: usize> RawPage<CAPACITY> {
    pub fn new() -> Self {
        Self([0u8; CAPACITY])
    }
}

impl<const CAPACITY: usize> RawPage<CAPACITY> {
    const _CHECKSUM_BOUNDS: () = {
        assert!(CHECKSUM_END <= PAGE_HEADER_SIZE);
        assert!(PAGE_HEADER_SIZE <= CAPACITY);
    };

    #[inline]
    pub(crate) fn compute_checksum(&self) -> u32 {
        let head = crc32c::crc32c(&self[..CHECKSUM_START]);
        crc32c::crc32c_append(head, &self[CHECKSUM_END..])
    }

    #[inline]
    pub(crate) fn update_checksum(&mut self) {
        let crc = self.compute_checksum();
        PageHeader::from_bytes_mut::<PageHeader>(&mut self[..PAGE_HEADER_SIZE]).checksum = crc;
    }

    #[inline]
    pub(crate) fn verify_checksum(&self) -> Result<(), PageError> {
        let expected = PageHeader::from_bytes::<PageHeader>(&self[..PAGE_HEADER_SIZE]).checksum;
        if expected != self.compute_checksum() {
            return Err(PageError::CorruptedPage);
        }
        Ok(())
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
    /// Meta page holds the metadata
    Meta = 3,
    /// Overflow page holds data that doesn't fit in the available space
    Overflow = 4,
}

#[derive(Debug, thiserror::Error)]
pub enum PageError {
    #[error("page header appears to corrupted")]
    CorruptedHeader,
    #[error("page appears to corrupted")]
    CorruptedPage,
    #[error("file has invalid magic number")]
    BadMagic,
    #[error("page has invalid page type")]
    InvalidPageType,
    #[error("required file version is {required}, but received {received}")]
    UnsupportedVersion { required: u32, received: u32 },
    #[error("no space left in the page")]
    PageFull,
    #[error("entry too large")]
    EntryTooLarge,
    #[error("required page size is {required}, but received {received}")]
    PageSizeMismatch { required: usize, received: usize },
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
            3 => Ok(PageType::Meta),
            4 => Ok(PageType::Overflow),
            _ => Err(PageError::InvalidPageType),
        }
    }
}

pub(crate) enum Page<P> {
    Leaf(LeafPage<P>),
    Internal(InternalPage<P>),
    Meta(MetaPage<P>),
    Overflow(OverflowPage<P>),
}

impl<P: Deref<Target = RawPage>> Page<P> {
    pub(crate) fn open(raw: P) -> Result<Self, PageError> {
        let header = PageHeader::read(&*raw)?;
        match header.page_type() {
            PageType::Leaf => Ok(Page::Leaf(LeafPage(raw))),
            PageType::Internal => Ok(Page::Internal(InternalPage(raw))),
            PageType::Meta => Ok(Page::Meta(MetaPage(raw))),
            PageType::Overflow => Ok(Page::Overflow(OverflowPage(raw))),
            PageType::Free => Err(PageError::InvalidPageType),
        }
    }
}

impl<P> Page<P> {
    pub(crate) fn into_leaf(self) -> Result<LeafPage<P>, PageError> {
        match self {
            Page::Leaf(leaf) => Ok(leaf),
            Page::Internal(_) | Page::Meta(_) | Page::Overflow(_) => {
                Err(PageError::InvalidPageType)
            }
        }
    }

    pub(crate) fn into_internal(self) -> Result<InternalPage<P>, PageError> {
        match self {
            Page::Internal(internal) => Ok(internal),
            Page::Leaf(_) | Page::Meta(_) | Page::Overflow(_) => Err(PageError::InvalidPageType),
        }
    }

    pub(crate) fn into_meta(self) -> Result<MetaPage<P>, PageError> {
        match self {
            Page::Meta(meta) => Ok(meta),
            Page::Leaf(_) | Page::Internal(_) | Page::Overflow(_) => {
                Err(PageError::InvalidPageType)
            }
        }
    }

    pub(crate) fn into_overflow(self) -> Result<OverflowPage<P>, PageError> {
        match self {
            Page::Overflow(meta) => Ok(meta),
            Page::Leaf(_) | Page::Internal(_) | Page::Meta(_) => Err(PageError::InvalidPageType),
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

    #[test]
    fn page_checksum_catches_corruption() {
        let mut raw_leaf = RawPage::<PAGE_SIZE>::new();
        let header = PageHeader::new(PageType::Leaf);
        header.write(&mut raw_leaf);
        let mut leaf = LeafPage(&mut raw_leaf);
        leaf.insert(b"key1", b"val1").unwrap();
        leaf.update_checksum();
        assert!(leaf.verify_checksum().is_ok());

        // Flip 1 bit in the payload area
        raw_leaf[PAGE_SIZE - 1] ^= 0x01;
        assert!(matches!(
            raw_leaf.verify_checksum(),
            Err(PageError::CorruptedPage)
        ));

        let mut raw_internal = RawPage::<PAGE_SIZE>::new();
        let header = PageHeader::new(PageType::Internal);
        header.write(&mut raw_internal);
        let mut internal = InternalPage(&mut raw_internal);
        internal.set_leftmost_child(1);
        internal.insert(b"sep1", 2).unwrap();
        internal.update_checksum();
        assert!(internal.verify_checksum().is_ok());

        // Flip 1 bit in the slot area
        raw_internal[PAGE_HEADER_SIZE] ^= 0x80;
        assert!(matches!(
            raw_internal.verify_checksum(),
            Err(PageError::CorruptedPage)
        ));
    }
}
