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
    FILE_MAGIC, FILE_VERSION, METADATA_END, METADATA_SIZE, METADATA_START, NULL_PAGE_ID,
    PAGE_HEADER_SIZE, PAGE_SIZE, PageError, PageHeader, PageId, PageType, RawPage,
};
use crate::pod::Pod;
use std::ops::{Deref, DerefMut};

pub const META_PAGE_A: PageId = 0;
pub const META_PAGE_B: PageId = 1;
pub const INITIAL_CATALOG_ROOT: PageId = 2;

#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub(crate) struct MetaData {
    pub(crate) magic: [u8; 8],        // 8 bytes
    pub(crate) version: u32,          // 4 bytes
    pub(crate) page_size: u32,        // 4 bytes
    pub(crate) sequence: u64,         // 8 bytes
    pub(crate) checkpoint_lsn: u64,   // 8 bytes
    pub(crate) catalog_root: PageId,  // 8 bytes
    pub(crate) freelist_head: PageId, // 8 bytes
    pub(crate) freelist_count: u64,   // 8 bytes
    pub(crate) page_count: u64,       // 8 bytes
    pub(crate) next_tree_id: u64,     // 8 bytes
}

unsafe impl Pod for MetaData {}

const _: () = {
    assert!(size_of::<MetaData>() == METADATA_SIZE);
    assert!(align_of::<MetaData>() == 8);
};

impl MetaData {
    pub(crate) fn new<const CAPACITY: usize>() -> Self {
        Self {
            magic: FILE_MAGIC,
            version: FILE_VERSION,
            page_size: CAPACITY as u32,
            sequence: 0,
            checkpoint_lsn: 0,
            catalog_root: INITIAL_CATALOG_ROOT,
            freelist_head: NULL_PAGE_ID,
            freelist_count: 0,
            page_count: 3,
            next_tree_id: 1,
        }
    }

    #[inline]
    pub(crate) fn read<const CAPACITY: usize>(buf: &RawPage<CAPACITY>) -> Result<&Self, PageError> {
        let metadata = Self::from_bytes::<Self>(&buf[METADATA_START..METADATA_END]);
        metadata.check_identity::<CAPACITY>()?;
        metadata.check_invariants()?;
        Ok(metadata)
    }

    #[inline]
    pub(crate) fn read_mut<const CAPACITY: usize>(
        buf: &mut RawPage<CAPACITY>,
    ) -> Result<&mut Self, PageError> {
        let metadata = Self::from_bytes_mut::<Self>(&mut buf[METADATA_START..METADATA_END]);
        metadata.check_identity::<CAPACITY>()?;
        metadata.check_invariants()?;

        Ok(metadata)
    }

    #[inline]
    pub(crate) fn write<const CAPACITY: usize>(&self, buf: &mut RawPage<CAPACITY>) {
        *Self::from_bytes_mut::<Self>(&mut buf[METADATA_START..METADATA_END]) = *self;
    }
}

impl MetaData {
    pub(crate) fn check_identity<const CAPACITY: usize>(&self) -> Result<(), PageError> {
        if self.magic != FILE_MAGIC {
            return Err(PageError::BadMagic);
        }
        if self.version != FILE_VERSION {
            return Err(PageError::UnsupportedVersion {
                required: FILE_VERSION,
                received: self.version,
            });
        }
        if self.page_size as usize != CAPACITY {
            return Err(PageError::PageSizeMismatch {
                required: CAPACITY,
                received: self.page_size as usize,
            });
        }
        Ok(())
    }

    pub(crate) fn check_invariants(&self) -> Result<(), PageError> {
        let ok = self.sequence >= 1
            && self.page_count >= 3
            && self.catalog_root != NULL_PAGE_ID
            && !is_meta_page(self.catalog_root)
            && self.catalog_root < self.page_count
            && (self.freelist_head == NULL_PAGE_ID
                || (self.freelist_head != 0
                    && self.freelist_head != self.catalog_root
                    && self.freelist_head < self.page_count))
            && self.freelist_count < self.page_count
            && (self.freelist_head == NULL_PAGE_ID) == (self.freelist_count == 0)
            && self.next_tree_id >= 1;
        ok.then_some(()).ok_or(PageError::CorruptedHeader)
    }
}

#[derive(Debug, Copy, Clone)]
pub(crate) struct MetaPage<P, const CAPACITY: usize = PAGE_SIZE>(pub(crate) P);

#[inline]
pub(crate) const fn is_meta_page(id: PageId) -> bool {
    id == META_PAGE_A || id == META_PAGE_B
}

impl<P, const CAPACITY: usize> MetaPage<P, CAPACITY> {
    pub(crate) const USABLE: usize = CAPACITY - PAGE_HEADER_SIZE;

    const _CHECKS: () = {
        assert!(CAPACITY <= u16::MAX as usize);
    };
}

impl<P: Deref<Target = RawPage<CAPACITY>>, const CAPACITY: usize> Deref for MetaPage<P, CAPACITY> {
    type Target = RawPage<CAPACITY>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<P: DerefMut<Target = RawPage<CAPACITY>>, const CAPACITY: usize> DerefMut
    for MetaPage<P, CAPACITY>
{
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl<P: Deref<Target = RawPage<CAPACITY>>, const CAPACITY: usize> MetaPage<P, CAPACITY> {
    pub(crate) fn open(raw: P) -> Result<Self, PageError> {
        let metadata = MetaData::from_bytes::<MetaData>(&raw[METADATA_START..METADATA_END]);
        metadata.check_identity::<CAPACITY>()?;

        if PageHeader::read(&*raw)?.page_type() != PageType::Meta {
            return Err(PageError::InvalidPageType);
        }

        metadata.check_invariants()?;

        Ok(Self(raw))
    }

    #[inline(always)]
    pub(crate) fn header(&self) -> &PageHeader {
        PageHeader::from_bytes(&self[..PAGE_HEADER_SIZE])
    }

    #[inline(always)]
    pub(crate) fn metadata(&mut self) -> &MetaData {
        MetaData::from_bytes(&self[METADATA_START..METADATA_END])
    }
}

impl<P: DerefMut<Target = RawPage<CAPACITY>>, const CAPACITY: usize> MetaPage<P, CAPACITY> {
    pub(crate) fn create(mut raw: P, data: MetaData) -> Self {
        raw.fill(0);
        PageHeader::with_page_size(PageType::Meta, CAPACITY).write(&mut raw);
        data.write(&mut raw);
        Self(raw)
    }

    #[inline(always)]
    pub(crate) fn header_mut(&mut self) -> &mut PageHeader {
        PageHeader::from_bytes_mut(&mut self[..PAGE_HEADER_SIZE])
    }

    #[inline(always)]
    pub(crate) fn metadata_mut(&mut self) -> &mut MetaData {
        MetaData::from_bytes_mut(&mut self[METADATA_START..METADATA_END])
    }
}
