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

pub(crate) use header::PageHeader;
pub(crate) use internal::InternalPage;
pub(crate) use leaf::LeafPage;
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
pub(crate) const USABLE: usize = LeafPage::<&'static RawPage, PAGE_SIZE>::USABLE;
pub(crate) const MIN_FILL: usize = USABLE / 4;
pub(crate) const MERGE_LIMIT: usize = USABLE * 3 / 4;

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

#[inline(always)]
fn make_key_prefix(key: &[u8]) -> u32 {
    assert!(key.len() >= 4, "key len must be >= 4");
    let mut buf = [0u8; 4];
    let n = key.len().min(4);
    buf[..n].copy_from_slice(&key[..n]);
    u32::from_be_bytes(buf)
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
