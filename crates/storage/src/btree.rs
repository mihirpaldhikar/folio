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
use crate::page::{Page, PageError, PageId, PageType};
use crate::pool::BufferPool;

pub struct BTree {
    pool: BufferPool,
    root: PageId,
}

impl BTree {
    pub fn new() -> Self {
        let mut pool = BufferPool::new();
        let root = pool.alloc(PageType::Leaf);

        Self { pool, root }
    }

    pub fn get(&self, key: &[u8]) -> Result<Option<&[u8]>, PageError> {
        let mut current = self.root;

        loop {
            match Page::open(self.pool.get(current))? {
                Page::Leaf(leaf) => return Ok(leaf.into_val(key)),
                Page::Internal(internal) => current = internal.lookup_child(key),
            }
        }
    }
}
