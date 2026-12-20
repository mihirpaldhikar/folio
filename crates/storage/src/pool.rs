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
mod swip;
mod latch;
mod frame;
mod guard;

use crate::page::{
    META_PAGE_ID, MetaData, MetaPage, NULL_PAGE_ID, PAGE_SIZE, PageError, PageHeader, PageId,
    PageType, RawPage,
};

#[derive(Debug, thiserror::Error)]
pub enum BufferError {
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
    meta: MetaData,
    meta_dirty: bool,
}

impl BufferPool {
    pub fn new() -> Self {
        let mut pages = Vec::with_capacity(10);

        pages.push(RawPage::new());

        let mut catalog_root = RawPage::new();
        PageHeader::new(PageType::Leaf).write(&mut catalog_root);
        pages.push(catalog_root);

        let mut pool = Self {
            pages,
            meta: MetaData::new::<PAGE_SIZE>(),
            meta_dirty: true,
        };

        debug_assert_eq!(pool.pages.len() as u64, pool.meta.page_count);
        pool.commit().expect("fresh meta is valid");
        pool
    }

    /// Allocate a new page
    pub fn alloc(&mut self, page_type: PageType) -> PageId {
        assert!(
            !matches!(page_type, PageType::Free | PageType::Meta),
            "alloc of {page_type:?} is not allowed"
        );
        let header = PageHeader::new(page_type);

        let head = self.meta.freelist_head;
        let page_id = if head != NULL_PAGE_ID {
            let page = &mut self.pages[head as usize];
            let old = PageHeader::read(&*page).expect("free page header is valid");
            assert_eq!(
                old.page_type(),
                PageType::Free,
                "freelist corrupted at {head}"
            );
            let next = old.next_page;

            page.fill(0);
            header.write(page);

            self.meta.freelist_head = next;
            self.meta.freelist_count -= 1;
            head
        } else {
            let id = self.pages.len() as PageId;
            assert_ne!(id, NULL_PAGE_ID, "page id collides with NULL_PAGE_ID");

            let mut page = RawPage::new();
            header.write(&mut page);
            self.pages.push(page);

            self.meta.page_count += 1;
            id
        };

        self.meta_dirty = true;
        page_id
    }

    /// Gets readonly reference to the raw page from page_id
    #[inline]
    pub fn get(&self, page_id: PageId) -> &RawPage {
        debug_assert_ne!(
            page_id, META_PAGE_ID,
            "page 0 is only accessed through the pool's meta API"
        );
        &self.pages[page_id as usize]
    }

    /// Gets mutable reference to the raw page for a given page_id
    #[inline]
    pub fn get_mut(&mut self, page_id: PageId) -> &mut RawPage {
        debug_assert_ne!(
            page_id, META_PAGE_ID,
            "page 0 is only accessed through the pool's meta API"
        );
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
    pub fn free(&mut self, page_id: PageId) -> Result<(), BufferError> {
        assert_ne!(page_id, NULL_PAGE_ID, "cannot free NULL_PAGE_ID");
        assert_ne!(page_id, META_PAGE_ID, "cannot free the meta page");
        assert_ne!(
            page_id, self.meta.catalog_root,
            "cannot free the catalog root"
        );

        let next = self.meta.freelist_head;
        let header = PageHeader::read_mut(&mut self.pages[page_id as usize])?;
        assert_ne!(
            header.page_type(),
            PageType::Free,
            "double free on page id {page_id}"
        );

        header.page_type = PageType::Free as u8;
        header.next_page = next;
        header.previous_page = NULL_PAGE_ID;

        self.meta.freelist_head = page_id;
        self.meta.freelist_count += 1;
        self.meta_dirty = true;
        Ok(())
    }
}

impl BufferPool {
    pub fn page_count(&self) -> usize {
        self.pages.len()
    }

    pub(crate) fn metadata(&self) -> &MetaData {
        &self.meta
    }

    pub fn catalog_root(&self) -> PageId {
        self.meta.catalog_root
    }

    pub fn set_catalog_root(&mut self, root: PageId) {
        assert!(root != META_PAGE_ID && root < self.meta.page_count);
        self.meta.catalog_root = root;
        self.meta_dirty = true;
    }

    pub fn next_tree_id(&mut self) -> u64 {
        let id = self.meta.next_tree_id;
        self.meta.next_tree_id += 1;
        self.meta_dirty = true;
        id
    }

    pub fn commit(&mut self) -> Result<(), BufferError> {
        debug_assert_eq!(self.pages.len() as u64, self.meta.page_count);
        if self.meta_dirty {
            self.meta.sequence += 1;
            self.meta.check_invariants()?;
            MetaPage::create(&mut self.pages[META_PAGE_ID as usize], self.meta);
            self.meta_dirty = false;
        }
        Ok(())
    }
}
