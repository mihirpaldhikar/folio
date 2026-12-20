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
use crate::page::{PageId, RawPage};
use std::io;

pub trait PageStore: Send + Sync {
    /// Total number of pages currently backed by this medium.
    fn page_count(&self) -> u64;

    /// Extend the underlying medium by one page and return its PageId.
    fn allocate_page(&self) -> io::Result<PageId>;

    /// Read the contents of `page_id` into `buf`.
    fn read_page(&self, page_id: PageId, buf: &mut RawPage) -> io::Result<()>;

    /// Write `buf` to `page_id`.
    fn write_page(&self, page_id: PageId, buf: &RawPage) -> io::Result<()>;

    /// Flush buffered OS writes to durable storage
    fn sync(&self) -> io::Result<()>;

    /// Batch write hook
    fn write_pages(&self, pages: &[(PageId, &RawPage)]) -> io::Result<()> {
        for &(page_id, buf) in pages {
            self.write_page(page_id, buf)?;
        }
        Ok(())
    }
}
