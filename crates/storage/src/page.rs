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
    pub(crate) page_type: PageType,   // 1 byte
    _padding: [u8; 2],                // 2 bytes
    pub(crate) next_page: PageId,     // 4 bytes
    pub(crate) previous_page: PageId, // 4 bytes
    pub(crate) slot_count: u16,       // 2 bytes
    pub(crate) free_start: u16,       // 2 bytes
    pub(crate) free_end: u16,         // 2 bytes
    _reserved: [u8; 10],              // 10 bytes
}

const _: () = {
    assert!(size_of::<PageHeader>() == PAGE_HEADER_SIZE);
    assert!(align_of::<PageHeader>() == 4);
};

impl PageHeader {
    pub(crate) fn new(page_type: PageType) -> Self {
        Self {
            magic: PAGE_MAGIC,
            version: PAGE_VERSION as u8,
            page_type,
            _padding: [0u8; 2],
            next_page: NULL_PAGE_ID,
            previous_page: NULL_PAGE_ID,
            slot_count: 0,
            free_start: PAGE_HEADER_SIZE as u16,
            free_end: PAGE_SIZE as u16,
            _reserved: [0u8; 10],
        }
    }

    pub(crate) fn write(&self, buf: &mut RawPage) {
        buf[0..4].copy_from_slice(&PAGE_MAGIC);
        buf[4] = PAGE_VERSION as u8;
        buf[5] = self.page_type as u8;
        buf[6..8].copy_from_slice(&self._padding);
        buf[8..12].copy_from_slice(&self.next_page.to_le_bytes());
        buf[12..16].copy_from_slice(&self.previous_page.to_le_bytes());
        buf[16..18].copy_from_slice(&self.slot_count.to_le_bytes());
        buf[18..20].copy_from_slice(&self.free_start.to_le_bytes());
        buf[20..22].copy_from_slice(&self.free_end.to_le_bytes());
        buf[22..32].copy_from_slice(&self._reserved);
    }

    pub(crate) fn read(buf: &RawPage) -> Result<Self, PageError> {
        let magic: [u8; 4] = buf[0..4]
            .try_into()
            .map_err(|_| PageError::CorruptedHeader)?;
        if magic != PAGE_MAGIC {
            return Err(PageError::InvalidPageMagic);
        }

        let version = buf[4];
        if version as usize != PAGE_VERSION {
            return Err(PageError::VersionMismatch {
                required: PAGE_VERSION,
                received: version as usize,
            });
        }

        Ok(Self {
            magic,
            version,
            page_type: PageType::try_from(buf[5])?,
            _padding: buf[6..8]
                .try_into()
                .map_err(|_| PageError::CorruptedHeader)?,
            next_page: u32::from_le_bytes(
                buf[8..12]
                    .try_into()
                    .map_err(|_| PageError::CorruptedHeader)?,
            ),
            previous_page: u32::from_le_bytes(
                buf[12..16]
                    .try_into()
                    .map_err(|_| PageError::CorruptedHeader)?,
            ),
            slot_count: u16::from_le_bytes(
                buf[16..18]
                    .try_into()
                    .map_err(|_| PageError::CorruptedHeader)?,
            ),
            free_start: u16::from_le_bytes(
                buf[18..20]
                    .try_into()
                    .map_err(|_| PageError::CorruptedHeader)?,
            ),
            free_end: u16::from_le_bytes(
                buf[20..22]
                    .try_into()
                    .map_err(|_| PageError::CorruptedHeader)?,
            ),
            _reserved: buf[22..32]
                .try_into()
                .map_err(|_| PageError::CorruptedHeader)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_header() -> PageHeader {
        PageHeader {
            magic: PAGE_MAGIC,
            version: PAGE_VERSION as u8,
            page_type: PageType::Leaf,
            _padding: [0; 2],
            next_page: NULL_PAGE_ID,
            previous_page: NULL_PAGE_ID,
            slot_count: 0,
            free_start: PAGE_HEADER_SIZE as u16,
            free_end: PAGE_SIZE as u16,
            _reserved: [0; 10],
        }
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
