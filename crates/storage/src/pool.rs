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
use crate::page::{NULL_PAGE_ID, PAGE_SIZE, PageError, PageHeader, PageId, PageType, RawPage};

#[derive(Debug, thiserror::Error)]
pub enum BufferPoolError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Page(#[from] PageError),
    #[error("no free frames available")]
    NoFreeFrames,
    #[error("page {0} is out of bounds")]
    PageOutOfBounds(PageId),
    #[error("page {0} is still pinned")]
    PageStillPinned(PageId),
}

/// Buffer pool manages the pages and keeps track of the freelist.
/// A freelist is a list of page ids which were freed that can be reused to store data.
/// TODO: Make it work with Disk IO
pub struct BufferPool {
    pages: Vec<RawPage>,
    freelist: Vec<PageId>,
}

impl BufferPool {
    pub fn new() -> Self {
        Self {
            pages: Vec::new(),
            freelist: Vec::new(),
        }
    }

    /// Allocate a new page
    pub fn alloc(&mut self, page_type: PageType) -> PageId {
        let header = PageHeader::new(page_type);

        if let Some(page_id) = self.freelist.pop() {
            let page = self.get_mut(page_id);

            assert_ne!(
                header.page_type(),
                PageType::Free,
                "double free on page id {page_id}"
            );

            #[cfg(debug_assertions)]
            page.fill(0);
            header.write(page);

            return page_id;
        }

        let page_id = self.pages.len() as PageId;
        assert_ne!(page_id, NULL_PAGE_ID, "page id collides with NULL_PAGE_ID");

        let mut page = RawPage::<PAGE_SIZE>::new();
        header.write(&mut page);
        self.pages.push(page);

        page_id
    }

    /// Gets readonly reference to the raw page from page_id
    pub fn get(&self, page_id: PageId) -> &RawPage {
        &self.pages[page_id as usize]
    }

    /// Gets mutable reference to the raw page for a given page_id
    pub fn get_mut(&mut self, page_id: PageId) -> &mut RawPage {
        &mut self.pages[page_id as usize]
    }

    /// Gets a mutable reference to two pages at once
    pub fn get_two_mut(&mut self, page_a: PageId, page_b: PageId) -> (&mut RawPage, &mut RawPage) {
        assert_ne!(page_a, page_b, "page id must be different");

        let page_a = page_a as usize;
        let page_b = page_b as usize;

        if page_a < page_b {
            let (left, right) = self.pages.split_at_mut(page_b);
            (&mut left[page_a], &mut right[0])
        } else {
            let (left, right) = self.pages.split_at_mut(page_a);
            (&mut right[0], &mut left[page_b])
        }
    }

    /// Frees the page and makes it available in freelist so that the page can be reused
    pub fn free(&mut self, page_id: PageId) -> Result<(), BufferPoolError> {
        assert_ne!(page_id, NULL_PAGE_ID, "cannot free NULL_PAGE_ID");

        let page = self.get_mut(page_id);
        let header = PageHeader::read_mut(page)?;

        assert_ne!(
            header.page_type(),
            PageType::Free,
            "double free on page id {page_id}"
        );
        header.page_type = PageType::Free as u8;

        self.freelist.push(page_id);
        Ok(())
    }

    pub fn page_count(&self) -> usize {
        self.pages.len()
    }
}
