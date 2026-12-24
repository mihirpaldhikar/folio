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
use parking_lot::Mutex;
use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;

pub trait WalStore: Send + Sync {
    const ENABLED: bool = true;

    fn append(&self, bytes: &[u8]) -> io::Result<()>;
    fn sync(&self) -> io::Result<()>;
    fn len(&self) -> io::Result<u64>;
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize>;
    fn truncate(&self, len: u64) -> io::Result<()>;
}

pub struct NoWal;

impl WalStore for NoWal {
    const ENABLED: bool = false;
    fn append(&self, _: &[u8]) -> io::Result<()> {
        Ok(())
    }
    fn sync(&self) -> io::Result<()> {
        Ok(())
    }
    fn len(&self) -> io::Result<u64> {
        Ok(0)
    }
    fn read_at(&self, _: u64, _: &mut [u8]) -> io::Result<usize> {
        Ok(0)
    }
    fn truncate(&self, _: u64) -> io::Result<()> {
        Ok(())
    }
}

pub struct MemoryWal {
    buf: Mutex<Vec<u8>>,
}

impl MemoryWal {
    pub fn new() -> Self {
        Self {
            buf: Mutex::new(Vec::new()),
        }
    }

    #[cfg(test)]
    pub(crate) fn raw_bytes_mut(&self) -> parking_lot::MutexGuard<'_, Vec<u8>> {
        self.buf.lock()
    }
}

impl WalStore for MemoryWal {
    fn append(&self, bytes: &[u8]) -> io::Result<()> {
        self.buf.lock().extend_from_slice(bytes);
        Ok(())
    }

    fn sync(&self) -> io::Result<()> {
        Ok(())
    }

    fn len(&self) -> io::Result<u64> {
        Ok(self.buf.lock().len() as u64)
    }

    fn read_at(&self, offset: u64, dst: &mut [u8]) -> io::Result<usize> {
        let buf = self.buf.lock();
        let off = offset as usize;
        if off >= buf.len() {
            return Ok(0);
        }
        let n = (buf.len() - off).min(dst.len());
        dst[..n].copy_from_slice(&buf[off..off + n]);
        Ok(n)
    }

    fn truncate(&self, len: u64) -> io::Result<()> {
        self.buf.lock().truncate(len as usize);
        Ok(())
    }
}

struct DiskWalInner {
    file: File,
    len: u64,
}

pub struct DiskWal {
    inner: Mutex<DiskWalInner>,
}

impl DiskWal {
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(path)?;
        let len = file.metadata()?.len();
        Ok(Self {
            inner: Mutex::new(DiskWalInner { file, len }),
        })
    }
}

impl WalStore for DiskWal {
    fn append(&self, bytes: &[u8]) -> io::Result<()> {
        let mut inner = self.inner.lock();
        let offset = inner.len;

        #[cfg(unix)]
        let res = {
            use std::os::unix::fs::FileExt;
            inner.file.write_all_at(bytes, offset)
        };
        #[cfg(not(unix))]
        let res = {
            use std::io::{Seek, SeekFrom, Write};
            inner.file.seek(SeekFrom::Start(offset))?;
            inner.file.write_all(bytes)
        };

        if let Err(e) = res {
            let _ = inner.file.set_len(offset);
            return Err(e);
        }
        inner.len += bytes.len() as u64;
        Ok(())
    }

    fn sync(&self) -> io::Result<()> {
        self.inner.lock().file.sync_data()
    }

    fn len(&self) -> io::Result<u64> {
        Ok(self.inner.lock().len)
    }

    fn read_at(&self, offset: u64, dst: &mut [u8]) -> io::Result<usize> {
        let mut inner = self.inner.lock();
        if offset >= inner.len {
            return Ok(0);
        }
        let max_read = ((inner.len - offset) as usize).min(dst.len());
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;
            let _ = &mut inner;
            let mut total = 0;
            while total < max_read {
                let n = inner
                    .file
                    .read_at(&mut dst[total..max_read], offset + total as u64)?;
                if n == 0 {
                    break;
                }
                total += n;
            }
            Ok(total)
        }
        #[cfg(not(unix))]
        {
            use std::io::{Read, Seek, SeekFrom};
            inner.file.seek(SeekFrom::Start(offset))?;
            let mut total = 0;
            while total < max_read {
                let n = inner.file.read(&mut dst[total..max_read])?;
                if n == 0 {
                    break;
                }
                total += n;
            }
            Ok(total)
        }
    }

    fn truncate(&self, len: u64) -> io::Result<()> {
        let mut inner = self.inner.lock();
        inner.file.set_len(len)?;
        inner.len = len;
        Ok(())
    }
}

impl<W: WalStore> WalStore for std::sync::Arc<W> {
    const ENABLED: bool = W::ENABLED;
    fn append(&self, bytes: &[u8]) -> io::Result<()> {
        (**self).append(bytes)
    }
    fn sync(&self) -> io::Result<()> {
        (**self).sync()
    }
    fn len(&self) -> io::Result<u64> {
        (**self).len()
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        (**self).read_at(offset, buf)
    }
    fn truncate(&self, len: u64) -> io::Result<()> {
        (**self).truncate(len)
    }
}
