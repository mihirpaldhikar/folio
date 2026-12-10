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

#[derive(Debug, Copy, Clone)]
#[repr(align(64))]
pub struct RawPage<const CAPACITY: usize = PAGE_SIZE>([u8; CAPACITY]);

impl<const CAPACITY: usize> RawPage<CAPACITY> {
    pub fn new() -> Self {
        Self([0u8; CAPACITY])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
