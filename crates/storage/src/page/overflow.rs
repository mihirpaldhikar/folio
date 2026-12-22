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
use std::ops::{Deref, DerefMut};

pub(crate) const OVERFLOW_REF_SIZE: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OverflowRef {
    pub total_len: u64,
    pub head: PageId,
}

impl OverflowRef {
    #[inline]
    pub fn to_bytes(self) -> [u8; OVERFLOW_REF_SIZE] {
        let mut out = [0u8; OVERFLOW_REF_SIZE];
        out[..8].copy_from_slice(&self.total_len.to_le_bytes());
        out[8..16].copy_from_slice(&self.head.to_le_bytes());
        out
    }

    #[inline]
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, PageError> {
        if bytes.len() != OVERFLOW_REF_SIZE {
            return Err(PageError::CorruptedPage);
        }
        Ok(Self {
            total_len: u64::from_le_bytes(bytes[..8].try_into().unwrap()),
            head: PageId::from_le_bytes(bytes[8..16].try_into().unwrap()),
        })
    }
}

#[derive(Debug, Copy, Clone)]
pub(crate) struct OverflowPage<P, const CAPACITY: usize = PAGE_SIZE>(pub(crate) P);

impl<P, const CAPACITY: usize> OverflowPage<P, CAPACITY> {
    pub(crate) const USABLE: usize = CAPACITY - PAGE_HEADER_SIZE;
    pub(crate) const MAX_KEY_SIZE: usize = Self::USABLE / 4;
    pub(crate) const MAX_INLINE_VAL_SIZE: usize = Self::USABLE / 2 - SLOT_SIZE - Self::MAX_KEY_SIZE;

    const _CHECKS: () = {
        assert!(SLOT_SIZE + Self::MAX_KEY_SIZE + Self::MAX_INLINE_VAL_SIZE <= Self::USABLE / 2);
        assert!(CAPACITY <= u16::MAX as usize);
    };
}

impl<P: Deref<Target = RawPage<CAPACITY>>, const CAPACITY: usize> Deref
    for OverflowPage<P, CAPACITY>
{
    type Target = RawPage<CAPACITY>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<P: DerefMut<Target = RawPage<CAPACITY>>, const CAPACITY: usize> DerefMut
    for OverflowPage<P, CAPACITY>
{
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl<P: Deref<Target = RawPage<CAPACITY>>, const CAPACITY: usize> OverflowPage<P, CAPACITY> {
    pub(crate) fn open(raw: P) -> Result<Self, PageError> {
        if PageHeader::read(&*raw)?.page_type() != PageType::Overflow {
            return Err(PageError::InvalidPageType);
        }

        Ok(Self(raw))
    }

    #[inline(always)]
    pub(crate) fn header(&self) -> &PageHeader {
        PageHeader::from_bytes(&self[..PAGE_HEADER_SIZE])
    }

    #[inline(always)]
    pub(crate) fn payload(&self, len: usize) -> &[u8] {
        debug_assert!(len <= Self::USABLE);
        &self[PAGE_HEADER_SIZE..PAGE_HEADER_SIZE + len]
    }
}

impl<P: DerefMut<Target = RawPage<CAPACITY>>, const CAPACITY: usize> OverflowPage<P, CAPACITY> {
    #[inline(always)]
    pub(crate) fn header_mut(&mut self) -> &mut PageHeader {
        PageHeader::from_bytes_mut(&mut self[..PAGE_HEADER_SIZE])
    }

    pub(crate) fn init(raw: P, next_page: PageId, chunk: &[u8]) -> Self {
        debug_assert!(chunk.len() <= Self::USABLE);
        let mut page = Self(raw);
        let mut hdr = PageHeader::with_page_size(PageType::Overflow, CAPACITY);
        hdr.next_page = next_page;
        hdr.write(&mut *page);
        page[PAGE_HEADER_SIZE..PAGE_HEADER_SIZE + chunk.len()].copy_from_slice(chunk);
        page
    }
}
