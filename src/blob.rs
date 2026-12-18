//! Read-only file contents, memory-mapped where the OS allows it so that a
//! 400 MB APK costs only the pages that are actually read, and shared between
//! parallel runs without copying.

use std::ops::Deref;
use std::sync::Arc;

enum Inner {
    Owned(Vec<u8>),
    #[cfg(unix)]
    Mapped { ptr: *const u8, len: usize },
}

// The mapping is read-only and never changes after creation.
unsafe impl Send for Inner {}
unsafe impl Sync for Inner {}

#[cfg(unix)]
mod os {
    extern "C" {
        pub fn mmap(addr: *mut u8, len: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut u8;
        pub fn munmap(addr: *mut u8, len: usize) -> i32;
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Inner::Mapped { ptr, len } = *self {
            unsafe {
                os::munmap(ptr as *mut u8, len);
            }
        }
    }
}

#[derive(Clone)]
pub struct Blob(Arc<Inner>);

impl Blob {
    pub fn open(path: &str) -> std::io::Result<Blob> {
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            let f = std::fs::File::open(path)?;
            let len = f.metadata()?.len() as usize;
            if len > 0 {
                // PROT_READ = 1, MAP_PRIVATE = 2
                let p = unsafe { os::mmap(std::ptr::null_mut(), len, 1, 2, f.as_raw_fd(), 0) };
                if p as isize != -1 && !p.is_null() {
                    return Ok(Blob(Arc::new(Inner::Mapped { ptr: p, len })));
                }
            }
        }
        Ok(Blob::from(std::fs::read(path)?))
    }
}

impl From<Vec<u8>> for Blob {
    fn from(v: Vec<u8>) -> Blob {
        Blob(Arc::new(Inner::Owned(v)))
    }
}

impl Deref for Blob {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match &*self.0 {
            Inner::Owned(v) => v,
            #[cfg(unix)]
            Inner::Mapped { ptr, len } => unsafe { std::slice::from_raw_parts(*ptr, *len) },
        }
    }
}
