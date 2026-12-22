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
    NULL_PAGE_ID, PAGE_HEADER_SIZE, PAGE_SIZE, PageError, PageId, PageType, RawPage,
};
use crate::pod::Pod;

#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub(crate) struct PageHeader {
    pub(crate) checksum: u32,          // 4 bytes
    pub(crate) slot_count: u16,        // 2 bytes
    pub(crate) tombstone_count: u16,   // 2 bytes
    pub(crate) next_page: PageId,      // 8 bytes
    pub(crate) previous_page: PageId,  // 8 bytes
    pub(crate) leftmost_child: PageId, // 8 bytes
    pub(crate) page_lsn: u64,          // 8 bytes
    pub(crate) free_start: u16,        // 2 bytes
    pub(crate) free_end: u16,          // 2 bytes
    pub(crate) page_type: u8,          // 1 byte
    _reserved: u8,                     // 1 byte
    pub(crate) live_bytes: u16,        // 2 bytes
}

unsafe impl Pod for PageHeader {}

const _: () = {
    assert!(size_of::<PageHeader>() == PAGE_HEADER_SIZE);
    assert!(align_of::<PageHeader>() == 8);
};

impl PageHeader {
    pub(crate) const LEFTMOST_CHILD_OFFSET: usize =
        std::mem::offset_of!(PageHeader, leftmost_child);

    pub(crate) fn new(page_type: PageType) -> Self {
        Self::with_page_size(page_type, PAGE_SIZE)
    }

    pub(crate) fn with_page_size(page_type: PageType, page_size: usize) -> Self {
        Self {
            checksum: 0,
            page_type: page_type as u8,
            tombstone_count: 0,
            next_page: NULL_PAGE_ID,
            previous_page: NULL_PAGE_ID,
            leftmost_child: NULL_PAGE_ID,
            page_lsn: 0,
            slot_count: 0,
            free_start: PAGE_HEADER_SIZE as u16,
            free_end: page_size as u16,
            _reserved: 0,
            live_bytes: 0,
        }
    }

    #[inline(always)]
    pub fn page_type(&self) -> PageType {
        PageType::try_from(self.page_type)
            .expect("page type is validated in PageHeader::read and PageHeader::read_mut")
    }

    #[inline]
    fn validate<const CAPACITY: usize>(header: &Self) -> Result<(), PageError> {
        PageType::try_from(header.page_type)?;
        let (start, end) = (header.free_start as usize, header.free_end as usize);
        if start < PAGE_HEADER_SIZE || start > end || end > CAPACITY {
            return Err(PageError::CorruptedHeader);
        }
        Ok(())
    }

    #[inline]
    pub(crate) fn read<const CAPACITY: usize>(buf: &RawPage<CAPACITY>) -> Result<&Self, PageError> {
        let header = Self::from_bytes::<Self>(&buf[..PAGE_HEADER_SIZE]);

        PageHeader::validate::<CAPACITY>(header)?;

        Ok(header)
    }

    #[inline]
    pub(crate) fn read_mut<const CAPACITY: usize>(
        buf: &mut RawPage<CAPACITY>,
    ) -> Result<&mut Self, PageError> {
        let header = Self::from_bytes_mut::<Self>(&mut buf[..PAGE_HEADER_SIZE]);

        PageHeader::validate::<CAPACITY>(header)?;

        Ok(header)
    }

    #[inline]
    pub(crate) fn write<const CAPACITY: usize>(&self, buf: &mut RawPage<CAPACITY>) {
        *Self::from_bytes_mut::<Self>(&mut buf[..PAGE_HEADER_SIZE]) = *self;
    }
}
