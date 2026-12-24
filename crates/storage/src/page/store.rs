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
use crate::page::{PAGE_SIZE, PageId, RawPage};
use parking_lot::{Mutex, RwLock};
use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

pub trait PageStore: Send + Sync {
    /// Total number of pages currently backed by this medium.
    fn page_count(&self) -> u64;

    /// Extend the underlying medium by one page and return its PageId.
    fn allocate_page(&self) -> io::Result<PageId>;

    fn allocate_pages(&self, count: u64) -> io::Result<PageId> {
        if count == 0 {
            return Ok(self.page_count());
        }
        let first = self.allocate_page()?;
        for _ in 1..count {
            self.allocate_page()?;
        }
        Ok(first)
    }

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

    /// Truncate the pages
    fn truncate_pages(&self, _new_page_count: u64) -> io::Result<()> {
        Ok(())
    }
}

pub struct MemoryStore {
    pages: RwLock<Vec<RawPage>>,
}

impl MemoryStore {
    pub fn new() -> Self {
        Self {
            pages: RwLock::new(Vec::new()),
        }
    }
}

impl PageStore for MemoryStore {
    fn page_count(&self) -> u64 {
        self.pages.read().len() as u64
    }

    fn allocate_page(&self) -> io::Result<PageId> {
        let mut pages = self.pages.write();
        let id = pages.len() as PageId;
        pages.push(RawPage::new());
        Ok(id)
    }

    fn allocate_pages(&self, count: u64) -> io::Result<PageId> {
        let n = usize::try_from(count)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "page count overflow"))?;
        let mut pages = self.pages.write();
        let len = pages.len();
        let id = len as PageId;
        pages.reserve(n);
        pages.resize_with(len + n, RawPage::new);
        Ok(id)
    }

    fn read_page(&self, page_id: PageId, buf: &mut RawPage) -> io::Result<()> {
        let pages = self.pages.read();
        let src = pages.get(page_id as usize).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("read out of bounds: page {page_id}"),
            )
        })?;
        buf.copy_from_slice(&**src);
        Ok(())
    }

    fn write_page(&self, page_id: PageId, buf: &RawPage) -> io::Result<()> {
        let mut pages = self.pages.write();
        let dst = pages.get_mut(page_id as usize).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("write out of bounds: page {page_id}"),
            )
        })?;
        dst.copy_from_slice(&**buf);
        Ok(())
    }

    fn sync(&self) -> io::Result<()> {
        Ok(())
    }

    fn write_pages(&self, pages: &[(PageId, &RawPage)]) -> io::Result<()> {
        let mut dst_pages = self.pages.write();
        for &(page_id, buf) in pages {
            let dst = dst_pages.get_mut(page_id as usize).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("write out of bounds: page {page_id}"),
                )
            })?;
            dst.copy_from_slice(&**buf);
        }
        Ok(())
    }

    fn truncate_pages(&self, new_page_count: u64) -> io::Result<()> {
        self.pages.write().truncate(new_page_count as usize);
        Ok(())
    }
}

pub struct DiskStore {
    file: File,
    page_count: AtomicU64,
    physical_pages: AtomicU64,
    alloc_lock: Mutex<()>,
    #[cfg(not(unix))]
    seek_lock: Mutex<()>,
}

impl DiskStore {
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(path)?;

        let len = file.metadata()?.len();
        if len % PAGE_SIZE as u64 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("file size {len} is not a multiple of PAGE_SIZE ({PAGE_SIZE})"),
            ));
        }

        Ok(Self {
            file,
            page_count: AtomicU64::new(len / PAGE_SIZE as u64),
            physical_pages: AtomicU64::new(len / PAGE_SIZE as u64),
            alloc_lock: Mutex::new(()),
            #[cfg(not(unix))]
            seek_lock: Mutex::new(()),
        })
    }

    fn check_bounds(&self, page_id: PageId) -> io::Result<u64> {
        let count = self.page_count.load(Ordering::Acquire);
        if page_id >= count {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("page {page_id} out of bounds (page_count={count})"),
            ));
        }
        Ok(page_id * PAGE_SIZE as u64)
    }
}

impl PageStore for DiskStore {
    fn page_count(&self) -> u64 {
        self.page_count.load(Ordering::Acquire)
    }

    fn allocate_page(&self) -> io::Result<PageId> {
        let _guard = self.alloc_lock.lock();
        let id = self.page_count.load(Ordering::Acquire);
        let phys = self.physical_pages.load(Ordering::Relaxed);

        if id >= phys {
            const CHUNK: u64 = 256;
            let new_phys = id + CHUNK;
            let new_len = new_phys
                .checked_mul(PAGE_SIZE as u64)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "file size overflow"))?;
            self.file.set_len(new_len)?;
            self.physical_pages.store(new_phys, Ordering::Relaxed);
        }

        self.page_count.store(id + 1, Ordering::Release);
        Ok(id)
    }

    fn allocate_pages(&self, count: u64) -> io::Result<PageId> {
        if count == 0 {
            return Ok(self.page_count.load(Ordering::Acquire));
        }
        let _guard = self.alloc_lock.lock();
        let id = self.page_count.load(Ordering::Acquire);
        let new_count = id
            .checked_add(count)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "page count overflow"))?;
        let phys = self.physical_pages.load(Ordering::Relaxed);

        if new_count > phys {
            const CHUNK: u64 = 256;
            let new_phys = if count >= CHUNK {
                new_count
            } else {
                new_count.max(id + CHUNK)
            };
            let new_len = new_phys
                .checked_mul(PAGE_SIZE as u64)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "file size overflow"))?;
            self.file.set_len(new_len)?;
            self.physical_pages.store(new_phys, Ordering::Relaxed);
        }

        self.page_count.store(new_count, Ordering::Release);
        Ok(id)
    }

    fn read_page(&self, page_id: PageId, buf: &mut RawPage) -> io::Result<()> {
        let offset = self.check_bounds(page_id)?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;
            self.file.read_exact_at(&mut **buf, offset)
        }
        #[cfg(not(unix))]
        {
            use std::io::{Read, Seek, SeekFrom};
            let _guard = self.seek_lock.lock().unwrap();
            let mut f = &self.file;
            f.seek(SeekFrom::Start(offset))?;
            f.read_exact(&mut **buf)
        }
    }

    fn write_page(&self, page_id: PageId, buf: &RawPage) -> io::Result<()> {
        let offset = self.check_bounds(page_id)?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;
            self.file.write_all_at(&**buf, offset)
        }
        #[cfg(not(unix))]
        {
            use std::io::{Seek, SeekFrom, Write};
            let _guard = self.seek_lock.lock().unwrap();
            let mut f = &self.file;
            f.seek(SeekFrom::Start(offset))?;
            f.write_all(&**buf)
        }
    }

    fn sync(&self) -> io::Result<()> {
        {
            let _guard = self.alloc_lock.lock();
            let logical = self.page_count.load(Ordering::Acquire);
            let phys = self.physical_pages.load(Ordering::Relaxed);
            if phys != logical {
                self.file.set_len(logical * PAGE_SIZE as u64)?;
                self.physical_pages.store(logical, Ordering::Relaxed);
            }
        }
        self.file.sync_data()
    }

    fn write_pages(&self, pages: &[(PageId, &RawPage)]) -> io::Result<()> {
        if pages.is_empty() {
            return Ok(());
        }

        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;

            const MAX_IOV: usize = 64;
            let fd = self.file.as_raw_fd();
            let mut i = 0;

            while i < pages.len() {
                let start_pid = pages[i].0;
                let start_offset = self.check_bounds(start_pid)?;

                let mut iovs = [libc::iovec {
                    iov_base: std::ptr::null_mut(),
                    iov_len: 0,
                }; MAX_IOV];
                let mut count = 0usize;

                while i + count < pages.len() && count < MAX_IOV {
                    let (pid, buf) = pages[i + count];
                    if count > 0 && pid != start_pid + count as u64 {
                        break;
                    }
                    self.check_bounds(pid)?;
                    iovs[count] = libc::iovec {
                        iov_base: buf.as_ptr() as *mut libc::c_void,
                        iov_len: PAGE_SIZE,
                    };
                    count += 1;
                }

                let mut iov_idx = 0usize;
                let mut cur_offset = start_offset;
                while iov_idx < count {
                    let n = unsafe {
                        libc::pwritev(
                            fd,
                            iovs[iov_idx..count].as_ptr(),
                            (count - iov_idx) as libc::c_int,
                            cur_offset as libc::off_t,
                        )
                    };
                    if n < 0 {
                        let err = io::Error::last_os_error();
                        if err.kind() == io::ErrorKind::Interrupted {
                            continue;
                        }
                        return Err(err);
                    }
                    if n == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::WriteZero,
                            "pwritev wrote 0 bytes",
                        ));
                    }

                    let mut remaining = n as usize;
                    cur_offset += remaining as u64;
                    while remaining > 0 && iov_idx < count {
                        let len = iovs[iov_idx].iov_len;
                        if remaining >= len {
                            remaining -= len;
                            iov_idx += 1;
                        } else {
                            iovs[iov_idx].iov_base =
                                unsafe { iovs[iov_idx].iov_base.add(remaining) };
                            iovs[iov_idx].iov_len = len - remaining;
                            remaining = 0;
                        }
                    }
                }

                i += count;
            }
            Ok(())
        }

        #[cfg(not(unix))]
        {
            for &(pid, buf) in pages {
                self.write_page(pid, buf)?;
            }
            Ok(())
        }
    }

    fn truncate_pages(&self, new_page_count: u64) -> io::Result<()> {
        let _guard = self.alloc_lock.lock();
        let new_len = new_page_count
            .checked_mul(PAGE_SIZE as u64)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "file size overflow"))?;
        self.file.set_len(new_len)?;
        self.page_count.store(new_page_count, Ordering::Release);
        self.physical_pages.store(new_page_count, Ordering::Relaxed);
        Ok(())
    }
}
