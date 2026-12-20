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
use crate::page::{NULL_PAGE_ID, PageId};
use crate::pool::frame::BufferFrame;
use std::ptr::NonNull;

/// 64-bit Swizzled Pointer is used to convert persistent references (disk-based references)
/// into direct memory pointers when database pages or objects are loaded into RAM.
/// - `0` => null (`NULL_PAGE_ID`)
/// - bit 63 == 1 => unswizzled
/// - bit 63 == 0 => swizzled
#[repr(transparent)]
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub(crate) struct Swip(u64);

impl Swip {
    pub(crate) const UNSWIZZLED_BIT: u64 = 1u64 << 63;

    #[inline]
    pub(crate) fn null() -> Self {
        Self(0)
    }

    #[inline]
    pub(crate) const fn raw(&self) -> u64 {
        self.0
    }

    #[inline]
    pub(crate) const fn from_raw(raw: u64) -> Self {
        Self(raw)
    }

    #[inline]
    pub const fn to_le_bytes(self) -> [u8; 8] {
        self.0.to_le_bytes()
    }

    #[inline]
    pub const fn from_le_bytes(bytes: [u8; 8]) -> Self {
        Self(u64::from_le_bytes(bytes))
    }

    #[inline]
    pub const fn is_null(self) -> bool {
        self.0 == 0
    }

    #[inline]
    pub const fn is_swizzled(self) -> bool {
        self.0 != 0 && (self.0 & Swip::UNSWIZZLED_BIT) == 0
    }

    pub(crate) fn from_page_id(page_id: PageId) -> Self {
        if page_id == NULL_PAGE_ID {
            Self(0)
        } else {
            assert_eq!(
                page_id & Swip::UNSWIZZLED_BIT,
                0,
                "page id {page_id} collides with Swip::SWIZZLED"
            );
            Self(page_id | Swip::UNSWIZZLED_BIT)
        }
    }

    #[inline]
    pub(crate) const fn as_page_id(&self) -> Option<PageId> {
        if self.is_null() {
            Some(NULL_PAGE_ID)
        } else if (self.0 & Swip::UNSWIZZLED_BIT) != 0 {
            Some(self.0 & !Swip::UNSWIZZLED_BIT)
        } else {
            None
        }
    }

    pub(crate) fn from_ptr<T>(ptr: NonNull<T>) -> Self {
        let addr = ptr.as_ptr() as usize as u64;

        assert_eq!(
            addr & Self::UNSWIZZLED_BIT,
            0,
            "pointer cannot be represented"
        );

        Self(addr)
    }

    pub(crate) fn as_ptr<T>(self) -> Option<NonNull<T>> {
        if self.is_swizzled() {
            NonNull::new(self.0 as usize as *mut T)
        } else {
            None
        }
    }

    #[inline]
    pub fn from_frame(frame: NonNull<BufferFrame>) -> Self {
        let addr = frame.as_ptr() as u64;
        debug_assert!(addr != 0 && (addr & Self::UNSWIZZLED_BIT) == 0);
        Self(addr)
    }

    #[inline]
    pub fn as_frame(self) -> Option<NonNull<BufferFrame>> {
        if self.is_swizzled() {
            NonNull::new(self.0 as *mut BufferFrame)
        } else {
            None
        }
    }
}
