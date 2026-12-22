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
use crate::btree::{BTreeError, ValueReaderInner};
use crate::page::{MAX_KEY_SIZE, META_PAGE_ID, MetaData, PageError, PageId, PageStore, PageType};
use crate::pod::Pod;
use crate::pool::TreeValueGuard;
use crate::{BTree, BTreeIter, BufferError, BufferPool};
use hashbrown::{HashMap, HashSet};
use parking_lot::{ArcRwLockReadGuard, Mutex, RawRwLock, RwLock};
use rustc_hash::FxHasher;
use std::hash::BuildHasherDefault;
use std::io;
use std::ops::{RangeBounds, RangeFull};
use std::sync::Arc;

const MAX_TREE_NAME: usize = 255;
const _: () = assert!(MAX_TREE_NAME <= MAX_KEY_SIZE);
const TREE_INFO_SIZE: usize = 24;

pub struct ValueReader<'a, S: PageStore> {
    inner: ValueReaderInner<'a, S>,
    _tree_lock: ArcRwLockReadGuard<RawRwLock, TreeInfo>,
}

impl<S: PageStore> ValueReader<'_, S> {
    #[inline]
    pub fn len(&self) -> usize {
        self.inner.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.inner.len() == 0
    }

    #[inline]
    pub fn for_each_chunk(
        &mut self,
        f: impl FnMut(&[u8]) -> Result<(), BTreeError>,
    ) -> Result<(), BTreeError> {
        self.inner.for_each_chunk(f)
    }
}

impl<S: PageStore> io::Read for ValueReader<'_, S> {
    #[inline]
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf)
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeKind {
    Table = 0,
    Index = 1,
}

impl From<TreeKind> for u8 {
    fn from(value: TreeKind) -> Self {
        value as u8
    }
}

#[repr(C)]
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub(crate) struct TreeInfo {
    pub(crate) id: u64,
    pub(crate) root: u64,
    pub(crate) kind: u8,
    pub(crate) flags: u8,
}

unsafe impl Pod for TreeInfo {}

impl TreeInfo {
    fn decode(b: &[u8]) -> Result<Self, PageError> {
        if b.len() != TREE_INFO_SIZE || b[18..].iter().any(|&x| x != 0) {
            return Err(PageError::CorruptedPage);
        }
        Ok(Self {
            id: u64::from_le_bytes(b[0..8].try_into().unwrap()),
            root: PageId::from_le_bytes(b[8..16].try_into().unwrap()),
            kind: b[16],
            flags: b[17],
        })
    }

    fn encode(&self) -> [u8; TREE_INFO_SIZE] {
        let mut b = [0u8; TREE_INFO_SIZE];
        b[0..8].copy_from_slice(&self.id.to_le_bytes());
        b[8..16].copy_from_slice(&self.root.to_le_bytes());
        b[16] = self.kind;
        b[17] = self.flags;
        b
    }

    #[inline(always)]
    fn validate(&self, metadata: MetaData) -> bool {
        self.id != 0
            && self.id < metadata.next_tree_id
            && self.root != META_PAGE_ID
            && self.root < metadata.page_count
    }
}

const _: () = {
    assert!(size_of::<TreeInfo>() == TREE_INFO_SIZE);
    assert!(align_of::<TreeInfo>() == 8);
};

pub struct TreeIter<'a, S: PageStore, K: ?Sized, R> {
    inner: BTreeIter<'a, S, K, R>,
    _tree_lock: ArcRwLockReadGuard<RawRwLock, TreeInfo>,
}

impl<S: PageStore, K: AsRef<[u8]> + ?Sized, R: RangeBounds<K>> Iterator for TreeIter<'_, S, K, R> {
    type Item = Result<(Vec<u8>, Vec<u8>), BTreeError>;
    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        self.inner.next()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum DataStoreError {
    #[error(transparent)]
    BTree(#[from] BTreeError),
    #[error(transparent)]
    Buffer(#[from] BufferError),
    #[error(transparent)]
    Page(#[from] PageError),
    #[error("datastore is corrupted")]
    Corrupted,
    #[error("tree name: {0} is invalid")]
    InvalidTreeName(String),
    #[error("tree {0} not found in the catalog")]
    TreeNotFound(String),
    #[error("tree {0} already exists in the catalog")]
    TreeExists(String),
}

#[inline(always)]
fn validate_tree_name(name: &str) -> Result<(), DataStoreError> {
    if name.is_empty() || name.len() > MAX_TREE_NAME || name.starts_with("__") {
        return Err(DataStoreError::InvalidTreeName(name.to_owned()));
    }
    Ok(())
}

pub struct DataStore<S: PageStore> {
    pool: BufferPool<S>,
    trees: RwLock<HashMap<String, Arc<RwLock<TreeInfo>>, BuildHasherDefault<FxHasher>>>,
    catalog_lock: Mutex<()>,
}

impl<S: PageStore> DataStore<S> {
    pub fn open(medium: S, pool_capacity: usize) -> Result<Self, DataStoreError> {
        let pool = BufferPool::open(medium, pool_capacity)?;
        Self::from_pool(pool)
    }

    pub fn commit(&self) -> Result<(), DataStoreError> {
        Ok(self.pool.commit()?)
    }

    pub(crate) fn from_pool(pool: BufferPool<S>) -> Result<Self, DataStoreError> {
        let meta = pool.metadata();
        let mut trees = HashMap::with_hasher(BuildHasherDefault::default());
        let mut ids = HashSet::new();

        for entry in &BTree::catalog(&pool) {
            let (k, v) = entry?;
            let name = std::str::from_utf8(&k).map_err(|_| DataStoreError::Corrupted)?;
            let info = TreeInfo::decode(&v)?;
            let ok = info.validate(meta) && ids.insert(info.id);
            if !ok {
                return Err(DataStoreError::Corrupted);
            }
            trees.insert(name.to_owned(), Arc::new(RwLock::new(info)));
        }
        Ok(Self {
            pool,
            trees: RwLock::new(trees),
            catalog_lock: Mutex::new(()),
        })
    }
}

impl<S: PageStore> DataStore<S> {
    fn tree_entry(&self, name: &str) -> Result<Arc<RwLock<TreeInfo>>, DataStoreError> {
        self.trees
            .read()
            .get(name)
            .cloned()
            .ok_or_else(|| DataStoreError::TreeNotFound(name.to_owned()))
    }

    pub fn get(&self, tree: &str, key: &[u8]) -> Result<Option<Vec<u8>>, DataStoreError> {
        let trees = self.trees.read();
        let entry = trees
            .get(tree)
            .ok_or_else(|| DataStoreError::TreeNotFound(tree.to_owned()))?;
        let info = entry.read();
        Ok(BTree::get_in(&self.pool, info.root, key)?)
    }

    pub fn get_ref(
        &self,
        tree: &str,
        key: &[u8],
    ) -> Result<Option<TreeValueGuard<'_>>, DataStoreError> {
        let entry = self.tree_entry(tree)?;
        let tree_lock = RwLock::read_arc(&entry);
        let root = tree_lock.root;
        Ok(
            BTree::get_guard_in(&self.pool, root, key)?.map(|inner| TreeValueGuard {
                inner,
                _tree_lock: tree_lock,
            }),
        )
    }

    pub fn get_with<R>(
        &self,
        tree: &str,
        key: &[u8],
        f: impl FnOnce(&[u8]) -> R,
    ) -> Result<Option<R>, DataStoreError> {
        let trees = self.trees.read();
        let entry = trees
            .get(tree)
            .ok_or_else(|| DataStoreError::TreeNotFound(tree.to_owned()))?;
        let info = entry.read();
        Ok(BTree::get_guard_in(&self.pool, info.root, key)?.map(|v| f(&v)))
    }

    pub fn get_into(
        &self,
        tree: &str,
        key: &[u8],
        dst: &mut Vec<u8>,
    ) -> Result<bool, DataStoreError> {
        let trees = self.trees.read();
        let entry = trees
            .get(tree)
            .ok_or_else(|| DataStoreError::TreeNotFound(tree.to_owned()))?;
        let info = entry.read();
        Ok(BTree::get_into_in(&self.pool, info.root, key, dst)?)
    }

    pub fn get_reader(
        &self,
        tree: &str,
        key: &[u8],
    ) -> Result<Option<ValueReader<'_, S>>, DataStoreError> {
        let entry = self.tree_entry(tree)?;
        let tree_lock = RwLock::read_arc(&entry);
        let root = tree_lock.root;
        Ok(
            BTree::get_reader_in(&self.pool, root, key)?.map(|inner| ValueReader {
                inner,
                _tree_lock: tree_lock,
            }),
        )
    }

    pub fn scan<K, R>(&self, tree: &str, range: R) -> Result<TreeIter<'_, S, K, R>, DataStoreError>
    where
        K: AsRef<[u8]> + ?Sized,
        R: RangeBounds<K>,
    {
        let entry = self.tree_entry(tree)?;
        let tree_lock = RwLock::read_arc(&entry);
        let root = tree_lock.root;
        let inner = BTree::scan_in(&self.pool, root, range)?;
        Ok(TreeIter {
            inner,
            _tree_lock: tree_lock,
        })
    }

    pub fn iter(&self, tree: &str) -> Result<TreeIter<'_, S, [u8], RangeFull>, DataStoreError> {
        self.scan(tree, ..)
    }
}

impl<S: PageStore> DataStore<S> {
    pub fn create_tree(&self, name: &str, kind: TreeKind) -> Result<u64, DataStoreError> {
        validate_tree_name(name)?;
        let mut trees = self.trees.write();
        if trees.contains_key(name) {
            return Err(DataStoreError::TreeExists(name.to_owned()));
        }

        let root = self.pool.alloc(PageType::Leaf)?;
        let id = self.pool.next_tree_id();
        let info = TreeInfo {
            id,
            root,
            kind: kind as u8,
            flags: 0,
        };

        let res = {
            let _cat = self.catalog_lock.lock();
            BTree::catalog(&self.pool).insert(name.as_bytes(), &info.encode())
        };
        if let Err(e) = res {
            self.pool.free(root)?;
            return Err(e.into());
        }

        trees.insert(name.to_owned(), Arc::new(RwLock::new(info)));
        Ok(id)
    }

    pub fn insert(&self, tree: &str, key: &[u8], val: &[u8]) -> Result<(), DataStoreError> {
        self.with_tree(tree, |t| t.insert(key, val))??;
        Ok(())
    }

    pub fn insert_reader(
        &self,
        tree: &str,
        key: &[u8],
        total_len: u64,
        reader: &mut impl io::Read,
    ) -> Result<(), DataStoreError> {
        self.with_tree(tree, |t| t.insert_reader(key, total_len, reader))??;
        Ok(())
    }

    pub fn delete(&self, tree: &str, key: &[u8]) -> Result<(), DataStoreError> {
        self.with_tree(tree, |t| t.delete(key))??;
        Ok(())
    }

    pub fn rename_tree(&self, from: &str, to: &str) -> Result<(), DataStoreError> {
        validate_tree_name(to)?;
        let mut trees = self.trees.write();
        if trees.contains_key(to) {
            return Err(DataStoreError::TreeExists(to.to_owned()));
        }
        let entry = trees
            .get(from)
            .cloned()
            .ok_or_else(|| DataStoreError::TreeNotFound(from.to_owned()))?;

        let info = *entry.write();
        {
            let _cat = self.catalog_lock.lock();
            let mut cat = BTree::catalog(&self.pool);
            cat.insert(to.as_bytes(), &info.encode())?;
            cat.delete(from.as_bytes())?;
        }

        trees.remove(from);
        trees.insert(to.to_owned(), entry);
        Ok(())
    }

    pub fn drop_tree(&self, name: &str) -> Result<(), DataStoreError> {
        let entry = {
            let mut trees = self.trees.write();
            trees
                .remove(name)
                .ok_or_else(|| DataStoreError::TreeNotFound(name.to_owned()))?
        };

        let info = entry.write();
        let pages = BTree::open(&self.pool, info.root).collect_pages()?;
        {
            let _cat = self.catalog_lock.lock();
            BTree::catalog(&self.pool).delete(name.as_bytes())?;
        }
        for id in pages {
            self.pool.free(id)?;
        }
        Ok(())
    }
}

impl<S: PageStore> DataStore<S> {
    fn with_tree<R>(
        &self,
        name: &str,
        f: impl FnOnce(&mut BTree<&BufferPool<S>>) -> R,
    ) -> Result<R, DataStoreError> {
        let trees = self.trees.read();
        let entry = trees
            .get(name)
            .ok_or_else(|| DataStoreError::TreeNotFound(name.to_owned()))?;
        let mut info = entry.write();

        let mut bt = BTree::open(&self.pool, info.root);
        let out = f(&mut bt);
        let new_root = bt.root();
        drop(bt);

        if new_root != info.root {
            info.root = new_root;
            let encoded = info.encode();
            let _cat = self.catalog_lock.lock();
            BTree::catalog(&self.pool).insert(name.as_bytes(), &encoded)?;
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MemoryStore;
    #[test]
    fn concurrent_multi_tree_stress() {
        use std::sync::Arc;
        use std::thread;

        let store = Arc::new(DataStore::open(MemoryStore::new(), 2 * THREADS).unwrap());
        const THREADS: usize = 120;
        const OPS: u32 = 10_000;

        for t in 0..THREADS {
            store
                .create_tree(&format!("t_{t}"), TreeKind::Table)
                .unwrap();
        }

        thread::scope(|s| {
            for t in 0..THREADS {
                let store = Arc::clone(&store);
                s.spawn(move || {
                    let name = format!("t_{t}");
                    for i in 0..OPS {
                        let k = i.to_be_bytes();
                        store.insert(&name, &k, &k).unwrap();
                        if i % 5 == 0 {
                            let peer = format!("t_{}", (t + 1) % THREADS);
                            let _ = store.get_ref(&peer, &k).unwrap();
                        }
                    }
                    for i in (0..OPS).step_by(2) {
                        store.delete(&name, &i.to_be_bytes()).unwrap();
                    }
                });
            }
        });

        store.commit().unwrap();
        for t in 0..THREADS {
            let name = format!("t_{t}");
            for i in 0..OPS {
                let k = i.to_be_bytes();
                let got = store.get(&name, &k).unwrap();
                if i % 2 == 0 {
                    assert_eq!(got, None);
                } else {
                    assert_eq!(got.as_deref(), Some(k.as_slice()));
                }
            }
        }
    }

    #[test]
    fn overflow_250mb_memory_medium() {
        const SIZE: usize = 250 * 1024 * 1024;
        const TREE: &str = "blobs";
        const KEY: &[u8] = b"blob_250mb";

        #[inline]
        fn pattern(i: usize) -> u8 {
            ((i.wrapping_mul(31)) ^ (i >> 13)) as u8
        }

        struct PatternReader {
            pos: usize,
            len: usize,
        }

        impl io::Read for PatternReader {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let n = (self.len - self.pos).min(buf.len());
                for (i, slot) in buf[..n].iter_mut().enumerate() {
                    *slot = pattern(self.pos + i);
                }
                self.pos += n;
                Ok(n)
            }
        }

        let store = DataStore::open(MemoryStore::new(), 256).unwrap();
        store.create_tree(TREE, TreeKind::Table).unwrap();

        {
            let mut stream = PatternReader { pos: 0, len: SIZE };
            store
                .insert_reader(TREE, KEY, SIZE as u64, &mut stream)
                .unwrap();
        }

        let total_pages = store.pool.page_count();
        assert!(
            total_pages > 60_000,
            "expected >60k overflow pages, got {total_pages}"
        );

        {
            let mut reader = store
                .get_reader(TREE, KEY)
                .unwrap()
                .expect("key must exist");
            assert_eq!(reader.len(), SIZE);

            let mut offset = 0usize;
            reader
                .for_each_chunk(|chunk| {
                    for &b in chunk {
                        if b != pattern(offset) {
                            panic!(
                                "corruption at byte {offset}: got {b}, expected {}",
                                pattern(offset)
                            );
                        }
                        offset += 1;
                    }
                    Ok(())
                })
                .unwrap();
            assert_eq!(offset, SIZE);
        }

        store.delete(TREE, KEY).unwrap();
        assert_eq!(store.get(TREE, KEY).unwrap(), None);
        assert!(
            store.pool.metadata().freelist_count > 60_000,
            "overflow pages were leaked on delete"
        );
    }
}
