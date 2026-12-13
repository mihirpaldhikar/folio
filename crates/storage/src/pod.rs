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

/// SAFETY: Implementor MUST be `#[repr(C)]`, have ZERO padding bytes,
/// and accept all bit patterns (no enums, `bool`, `char`, or references).
pub unsafe trait Pod: Copy + 'static {
    #[inline]
    fn from_bytes<T: Pod>(bytes: &[u8]) -> &T {
        assert_eq!(bytes.len(), size_of::<T>());
        let ptr = bytes.as_ptr().cast::<T>();
        assert!(ptr.is_aligned(), "unaligned from_bytes");
        unsafe { &*ptr }
    }

    #[inline]
    fn from_bytes_mut<T: Pod>(bytes: &mut [u8]) -> &mut T {
        assert_eq!(bytes.len(), size_of::<T>());
        let ptr = bytes.as_mut_ptr().cast::<T>();
        assert!(ptr.is_aligned(), "unaligned from_bytes_mut");
        unsafe { &mut *ptr }
    }

    #[inline]
    fn slice_from_bytes<T: Pod>(bytes: &[u8]) -> &[T] {
        if bytes.is_empty() {
            return &[];
        }
        assert_eq!(bytes.len() % size_of::<T>(), 0);
        let ptr = bytes.as_ptr().cast::<T>();
        assert!(ptr.is_aligned(), "unaligned slice_from_bytes");
        unsafe { std::slice::from_raw_parts(ptr, bytes.len() / size_of::<T>()) }
    }

    #[inline]
    fn slice_from_bytes_mut<T: Pod>(bytes: &mut [u8]) -> &mut [T] {
        if bytes.is_empty() {
            return &mut [];
        }
        assert_eq!(bytes.len() % size_of::<T>(), 0);
        let ptr = bytes.as_mut_ptr().cast::<T>();
        assert!(ptr.is_aligned(), "unaligned slice_from_bytes_mut");
        unsafe { std::slice::from_raw_parts_mut(ptr, bytes.len() / size_of::<T>()) }
    }

    #[inline]
    fn as_bytes(&self) -> &[u8] {
        // SAFETY: Pod guarantees no padding and no invalid bit patterns,
        // so every byte is initialized and valid to read as u8.
        unsafe { std::slice::from_raw_parts((self as *const Self).cast::<u8>(), size_of::<Self>()) }
    }

    #[inline]
    fn as_bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: any byte pattern is a valid Self for a Pod type.
        unsafe {
            std::slice::from_raw_parts_mut((self as *mut Self).cast::<u8>(), size_of::<Self>())
        }
    }

    #[inline]
    fn to_bytes(self) -> Vec<u8> {
        self.as_bytes().to_vec()
    }
}
