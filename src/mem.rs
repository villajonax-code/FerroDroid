//! Flat guest memory. The whole guest address space lives in one host
//! allocation (default 4 GiB, lazily backed by the OS), so a guest address is
//! simply an offset into it. The first 64 KiB are a guard area: any access
//! there is reported as a null-pointer fault.

#[cfg(not(unix))]
use std::alloc::{alloc_zeroed, dealloc, Layout};

#[cfg(unix)]
mod os {
    extern "C" {
        pub fn mmap(addr: *mut u8, len: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut u8;
        pub fn munmap(addr: *mut u8, len: usize) -> i32;
        pub fn madvise(addr: *mut u8, len: usize, advice: i32) -> i32;
    }
    pub const PROT_RW: i32 = 3;
    #[cfg(target_os = "linux")]
    pub const MAP_FLAGS: i32 = 0x02 | 0x20 | 0x4000; // PRIVATE | ANONYMOUS | NORESERVE
    #[cfg(not(target_os = "linux"))]
    pub const MAP_FLAGS: i32 = 0x02 | 0x1000; // PRIVATE | ANON (BSD/macOS)
    #[cfg(target_os = "linux")]
    pub const MADV_DONTNEED: i32 = 4;
    #[cfg(not(target_os = "linux"))]
    pub const MADV_DONTNEED: i32 = 4;
}

pub const GUARD: u64 = 0x1_0000;

#[derive(Debug, Clone, Copy)]
pub struct Fault {
    pub addr: u64,
    pub write: bool,
}

pub struct Mem {
    base: *mut u8,
    size: u64,
}

unsafe impl Send for Mem {}

impl Drop for Mem {
    fn drop(&mut self) {
        #[cfg(unix)]
        unsafe {
            os::munmap(self.base, self.size as usize);
        }
        #[cfg(not(unix))]
        unsafe {
            dealloc(self.base, Layout::from_size_align(self.size as usize, 4096).unwrap())
        }
    }
}

macro_rules! rw {
    ($rd:ident, $wr:ident, $t:ty, $n:expr) => {
        #[inline(always)]
        pub fn $rd(&self, a: u64) -> Result<$t, Fault> {
            if a.wrapping_sub(GUARD) > self.size - GUARD - $n {
                return Err(Fault { addr: a, write: false });
            }
            Ok(unsafe { (self.base.add(a as usize) as *const $t).read_unaligned() })
        }
        #[inline(always)]
        pub fn $wr(&mut self, a: u64, v: $t) -> Result<(), Fault> {
            if a.wrapping_sub(GUARD) > self.size - GUARD - $n {
                return Err(Fault { addr: a, write: true });
            }
            unsafe { (self.base.add(a as usize) as *mut $t).write_unaligned(v) }
            Ok(())
        }
    };
}

impl Mem {
    pub fn new(size: u64) -> Mem {
        // Reserve the address space only: pages cost host RAM once the guest
        // touches them.
        #[cfg(unix)]
        let base = {
            let p = unsafe { os::mmap(std::ptr::null_mut(), size as usize, os::PROT_RW, os::MAP_FLAGS, -1, 0) };
            assert!(p as isize != -1 && !p.is_null(), "could not reserve guest address space");
            p
        };
        #[cfg(not(unix))]
        let base = {
            let layout = Layout::from_size_align(size as usize, 4096).expect("layout");
            let b = unsafe { alloc_zeroed(layout) };
            assert!(!b.is_null(), "could not reserve guest address space");
            b
        };
        Mem { base, size }
    }
    pub fn size(&self) -> u64 {
        self.size
    }
    rw!(r8, w8, u8, 1);
    rw!(r16, w16, u16, 2);
    rw!(r32, w32, u32, 4);
    rw!(r64, w64, u64, 8);
    rw!(r128, w128, u128, 16);

    #[inline(always)]
    pub fn check(&self, a: u64, n: u64, write: bool) -> Result<(), Fault> {
        if n == 0 {
            return Ok(());
        }
        if a < GUARD || a.checked_add(n).map_or(true, |e| e > self.size) {
            return Err(Fault { addr: a, write });
        }
        Ok(())
    }
    pub fn slice(&self, a: u64, n: u64) -> Result<&[u8], Fault> {
        self.check(a, n, false)?;
        Ok(unsafe { std::slice::from_raw_parts(self.base.add(a as usize), n as usize) })
    }
    pub fn slice_mut(&mut self, a: u64, n: u64) -> Result<&mut [u8], Fault> {
        self.check(a, n, true)?;
        Ok(unsafe { std::slice::from_raw_parts_mut(self.base.add(a as usize), n as usize) })
    }
    pub fn write_bytes(&mut self, a: u64, data: &[u8]) -> Result<(), Fault> {
        self.slice_mut(a, data.len() as u64)?.copy_from_slice(data);
        Ok(())
    }
    pub fn read_bytes(&self, a: u64, n: u64) -> Result<Vec<u8>, Fault> {
        Ok(self.slice(a, n)?.to_vec())
    }
    pub fn fill(&mut self, a: u64, v: u8, n: u64) -> Result<(), Fault> {
        self.slice_mut(a, n)?.fill(v);
        Ok(())
    }
    /// Reads a NUL-terminated string (at most `max` bytes).
    pub fn cstr(&self, a: u64, max: u64) -> Result<Vec<u8>, Fault> {
        let mut out = Vec::new();
        let mut p = a;
        while (out.len() as u64) < max {
            let b = self.r8(p)?;
            if b == 0 {
                break;
            }
            out.push(b);
            p += 1;
        }
        Ok(out)
    }
    pub fn cstr_lossy(&self, a: u64) -> String {
        match self.cstr(a, 1 << 20) {
            Ok(v) => String::from_utf8_lossy(&v).into_owned(),
            Err(_) => String::from("<bad pointer>"),
        }
    }
    /// Returns the length of a C string at `a`.
    pub fn strlen(&self, a: u64) -> Result<u64, Fault> {
        let mut p = a;
        loop {
            // Fast path over whole bytes of the backing slice.
            self.check(p, 1, false)?;
            let avail = (self.size - p).min(4096);
            let s = unsafe { std::slice::from_raw_parts(self.base.add(p as usize), avail as usize) };
            if let Some(i) = s.iter().position(|&b| b == 0) {
                return Ok(p + i as u64 - a);
            }
            p += avail;
        }
    }
    /// Releases the host pages behind a range (guest sees zeros afterwards).
    pub fn discard(&mut self, a: u64, n: u64) {
        // zero the unaligned edges, give whole pages back to the OS
        let start = (a + 0xFFF) & !0xFFF;
        let end = (a + n) & !0xFFF;
        if end <= start {
            if let Ok(s) = self.slice_mut(a, n) {
                s.fill(0);
            }
            return;
        }
        if let Ok(s) = self.slice_mut(a, start - a) {
            s.fill(0);
        }
        if let Ok(s) = self.slice_mut(end, a + n - end) {
            s.fill(0);
        }
        if self.slice_mut(start, end - start).is_ok() {
            #[cfg(unix)]
            unsafe {
                os::madvise(self.base.add(start as usize), (end - start) as usize, os::MADV_DONTNEED);
            }
            #[cfg(not(unix))]
            if let Ok(s) = self.slice_mut(start, end - start) {
                s.fill(0);
            }
        }
    }
}
