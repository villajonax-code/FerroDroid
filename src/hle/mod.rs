//! High-level emulation of the Android app environment.
//!
//! The guest runs `ferro-rt` (runtime/rt.c + musl libc), which provides libc
//! and the NDK APIs as real ARM64 code. This module is the host half: it loads
//! the APK's native libraries into guest memory, binds their imports (to other
//! APK libraries, to ferro-rt, or to "missing" stubs that return 0 and are
//! counted), and answers the runtime's host calls (`svc #0xF000`): app info,
//! logcat, frame presentation, input, system properties, libdl, assets.

pub mod java;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::rc::Rc;

use crate::apk::{Apk, AppKind};
use crate::elf::{Elf, ET_DYN, PT_LOAD};
use crate::machine::{Machine, HLE_CODE, HLE_CODE_SIZE, LIB_BASE, MMAP_BASE, PIE_BASE};

pub const HOSTCALL: u16 = 0xF000;

/// The guest runtime, built by runtime/build.sh.
pub static RUNTIME_ELF: &[u8] = include_bytes!("../../runtime/ferro-rt.elf");

const SYS_LIBS: &[&str] = &[
    "libc.so", "libm.so", "libdl.so", "liblog.so", "libandroid.so", "libEGL.so", "libGLESv1_CM.so", "libGLESv2.so",
    "libGLESv3.so", "libOpenSLES.so", "libjnigraphics.so", "libz.so", "libmediandk.so", "libcamera2ndk.so",
    "libaaudio.so", "libnativewindow.so", "libsync.so", "libstdc++.so",
];
const SYS_HANDLE: u64 = 0x7FFF_0000;

pub struct Lib {
    pub name: String,
    pub base: u64,
    pub end: u64,
    pub phdr: u64,
    pub phnum: u16,
    pub needed: Vec<String>,
    pub exports: HashMap<String, u64>,
    pub sorted: Vec<(u64, u64, String)>,
    pub name_addr: u64,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct InputEvent {
    pub ty: i32,
    pub action: i32,
    pub keycode: i32,
    pub x: f32,
    pub y: f32,
}

#[derive(Clone, Debug)]
pub struct FrameRecord {
    /// virtual device time when the frame was presented (ns)
    pub t_ns: f64,
    /// guest instructions retired up to this frame
    pub insns: u64,
    /// device time the presenting thread spent since its previous frame (ns)
    pub work_ns: f64,
}

pub struct AppConfig {
    pub kind: i64,
    pub main_lib: String,
    pub package: String,
    pub data_dir: String,
    pub entry: String,
    pub args: Vec<String>,
    pub frames: u64,
}

pub struct Runtime {
    pub libs: Vec<Lib>,
    pub rt_exports: HashMap<String, u64>,
    pub rt_sorted: Vec<(u64, u64, String)>,
    pub rt_phdr: u64,
    pub rt_phnum: u16,
    pub rt_name_addr: u64,
    pub pending_inits: VecDeque<u64>,
    next_base: u64,
    pub apk: Option<Rc<Apk>>,
    /// extra .so files given on the command line (name -> bytes)
    pub extra_libs: HashMap<String, Rc<Vec<u8>>>,
    pub app: AppConfig,
    pub missing: BTreeMap<String, u64>,
    pub missing_bound: BTreeMap<String, String>,
    missing_stubs: HashMap<String, u64>,
    pub java_calls: BTreeMap<String, u64>,
    pub java: java::JavaState,
    pub dlerror: Option<String>,
    pub frames: Vec<FrameRecord>,
    pub marks: Vec<(String, f64, u64)>,
    pub input: VecDeque<InputEvent>,
    pub last_frame: Option<(u32, u32, Vec<u8>)>,
    pub new_frame: bool,
    pub stop: bool,
    pub logcat: Vec<String>,
    pub echo_logcat: bool,
    pub exit_reason: Option<(i64, i64)>,
    pub load_errors: Vec<String>,
    pub props: BTreeMap<String, String>,
    pub relocs_applied: u64,
    pub imports_bound: u64,
    /// model the display's vsync: a present waits for the next refresh
    pub vsync: bool,
    last_present_end: f64,
}

fn rt(m: &Machine) -> Option<&Runtime> {
    m.ext.as_ref().and_then(|e| e.downcast_ref::<Runtime>())
}

fn with_rt<T>(m: &mut Machine, f: impl FnOnce(&mut Machine, &mut Runtime) -> T) -> Option<T> {
    let mut ext = m.ext.take()?;
    let r = match ext.downcast_mut::<Runtime>() {
        Some(r) => Some(f(m, r)),
        None => None,
    };
    m.ext = Some(ext);
    r
}

fn sorted_syms(syms: impl Iterator<Item = (u64, u64, String)>) -> Vec<(u64, u64, String)> {
    let mut v: Vec<_> = syms.filter(|s| s.0 != 0).collect();
    v.sort_by_key(|s| s.0);
    v
}

fn lookup_sorted(v: &[(u64, u64, String)], addr: u64) -> Option<(u64, &str)> {
    let k = v.partition_point(|s| s.0 <= addr);
    if k == 0 {
        return None;
    }
    let (a, size, name) = &v[k - 1];
    if *size == 0 && addr - a > 0x10000 {
        return None;
    }
    if *size != 0 && addr >= a + size + 0x1000 {
        return None;
    }
    Some((*a, name.as_str()))
}

impl Runtime {
    pub fn props_for(m: &Machine) -> BTreeMap<String, String> {
        let p = &m.profile;
        let mut props = BTreeMap::new();
        let (manu, model, device) = match p.id.as_str() {
            "moto-g60s" => ("motorola", "moto g60s", "hawaiip"),
            _ => ("FerroDroid", p.name.as_str(), p.id.as_str()),
        };
        for (k, v) in [
            ("ro.product.manufacturer", manu),
            ("ro.product.brand", manu),
            ("ro.product.model", model),
            ("ro.product.name", device),
            ("ro.product.device", device),
            ("ro.product.cpu.abi", "arm64-v8a"),
            ("ro.product.cpu.abilist", "arm64-v8a"),
            ("ro.hardware", p.soc.as_str()),
            ("ro.board.platform", p.soc.as_str()),
            ("ro.build.version.release", p.android_version.as_str()),
            ("ro.build.type", "user"),
            ("ro.debuggable", "0"),
            ("ro.sf.lcd_density", ""),
            ("ro.ferrodroid", "1"),
        ] {
            props.insert(k.to_string(), v.to_string());
        }
        props.insert("ro.build.version.sdk".into(), p.sdk.to_string());
        props.insert("ro.sf.lcd_density".into(), p.dpi.to_string());
        props
    }

    /// Loads the runtime into the machine and returns the Runtime state.
    pub fn boot(m: &mut Machine, app: AppConfig, apk: Option<Rc<Apk>>) -> Result<(), String> {
        let elf = Elf::parse(RUNTIME_ELF.to_vec())?;
        let syms = elf.symtab();
        let (lo, _) = elf.span();
        let bias = if elf.ty == ET_DYN { PIE_BASE - lo } else { 0 };
        let mut rt_exports = HashMap::new();
        for s in &syms {
            let bind = s.info >> 4;
            if s.shndx != 0 && (bind == 1 || bind == 2) && s.value != 0 {
                rt_exports.insert(s.name.clone(), s.value + bias);
            }
        }
        let rt_sorted = sorted_syms(
            syms.iter().filter(|s| s.shndx != 0 && s.is_func()).map(|s| (s.value + bias, s.size, s.name.clone())),
        );
        let rt_phdr = bias + lo + elf.phoff;
        let rt_phnum = elf.phnum;
        let argv = vec!["/system/bin/app_process64".to_string()];
        let envp = vec![
            "ANDROID_ROOT=/system".to_string(),
            "ANDROID_DATA=/data".to_string(),
            format!("HOME={}", app.data_dir),
            "TMPDIR=/data/local/tmp".to_string(),
        ];
        m.load_static(RUNTIME_ELF.to_vec(), &argv, &envp)?;
        let name_addr = alloc_str(m, "/system/lib64/ferro-rt");
        let props = Runtime::props_for(m);
        let r = Runtime {
            libs: Vec::new(),
            rt_exports,
            rt_sorted,
            rt_phdr,
            rt_phnum,
            rt_name_addr: name_addr,
            pending_inits: VecDeque::new(),
            next_base: LIB_BASE,
            apk,
            extra_libs: HashMap::new(),
            app,
            missing: BTreeMap::new(),
            missing_bound: BTreeMap::new(),
            missing_stubs: HashMap::new(),
            java_calls: BTreeMap::new(),
            java: java::JavaState::default(),
            dlerror: None,
            frames: Vec::new(),
            marks: Vec::new(),
            input: VecDeque::new(),
            last_frame: None,
            new_frame: false,
            stop: false,
            logcat: Vec::new(),
            echo_logcat: false,
            exit_reason: None,
            load_errors: Vec::new(),
            props,
            relocs_applied: 0,
            imports_bound: 0,
            vsync: true,
            last_present_end: 0.0,
        };
        m.ext = Some(Box::new(r));
        Ok(())
    }

    fn find_lib_bytes(&self, name: &str) -> Option<Rc<Vec<u8>>> {
        if let Some(b) = self.extra_libs.get(name) {
            return Some(b.clone());
        }
        let apk = self.apk.as_ref()?;
        apk.zip.read_name(&format!("lib/arm64-v8a/{name}")).map(Rc::new)
    }

    fn runtime_symbol(&self, name: &str) -> Option<u64> {
        if let Some(a) = self.rt_exports.get(&format!("bionic_{name}")) {
            return Some(*a);
        }
        let alias = match name {
            "sigsetjmp" => "setjmp",
            "siglongjmp" => "longjmp",
            "__errno" => "__errno_location",
            _ => name,
        };
        // internal runtime symbols are not part of the bionic ABI
        if alias == "main" || alias.starts_with("bionic_") || alias == "rust_eh_personality" {
            return None;
        }
        self.rt_exports.get(alias).copied()
    }

    /// Resolution order: the library itself, then its dependency tree (BFS) where
    /// system libraries mean ferro-rt, then every other loaded library.
    fn resolve(&self, from: usize, name: &str) -> Option<u64> {
        if let Some(a) = self.libs[from].exports.get(name) {
            return Some(*a);
        }
        let mut seen: HashSet<String> = HashSet::new();
        let mut queue: VecDeque<String> = self.libs[from].needed.iter().cloned().collect();
        let mut rt_checked = false;
        while let Some(n) = queue.pop_front() {
            if !seen.insert(n.clone()) {
                continue;
            }
            if let Some(k) = self.libs.iter().position(|l| l.name == n) {
                if let Some(a) = self.libs[k].exports.get(name) {
                    return Some(*a);
                }
                queue.extend(self.libs[k].needed.iter().cloned());
            } else if !rt_checked {
                rt_checked = true;
                if let Some(a) = self.runtime_symbol(name) {
                    return Some(a);
                }
            }
        }
        if !rt_checked {
            if let Some(a) = self.runtime_symbol(name) {
                return Some(a);
            }
        }
        self.libs.iter().find_map(|l| l.exports.get(name).copied())
    }

    fn handle_of(&self, k: usize) -> u64 {
        0x7000_0000 + 16 * k as u64
    }
    fn lib_of_handle(&self, h: u64) -> Option<usize> {
        if (0x7000_0000..0x7000_0000 + 16 * self.libs.len() as u64).contains(&h) && h % 16 == 0 {
            Some(((h - 0x7000_0000) / 16) as usize)
        } else {
            None
        }
    }

    fn missing_stub(&mut self, m: &mut Machine, name: &str) -> u64 {
        if let Some(a) = self.missing_stubs.get(name) {
            return *a;
        }
        let a = m.register_hle(name, missing_called);
        self.missing_stubs.insert(name.to_string(), a);
        a
    }

    /// Loads a library (and its dependencies). Returns its handle.
    pub fn load_lib(&mut self, m: &mut Machine, raw_name: &str) -> Result<u64, String> {
        let name = raw_name.rsplit('/').next().unwrap_or(raw_name).to_string();
        if let Some(k) = self.libs.iter().position(|l| l.name == name) {
            return Ok(self.handle_of(k));
        }
        let bytes = match self.find_lib_bytes(&name) {
            Some(b) => b,
            None => {
                if SYS_LIBS.contains(&name.as_str()) {
                    return Ok(SYS_HANDLE);
                }
                return Err(format!("library \"{name}\" not found"));
            }
        };
        let elf = Elf::parse(bytes.to_vec())?;
        if elf.machine != 183 {
            return Err(format!("{name}: not an AArch64 library"));
        }
        let (lo, hi) = elf.span();
        let base = (self.next_base + 0xFFFF) & !0xFFFF;
        let bias = base - lo;
        if bias + hi > MMAP_BASE {
            return Err(format!("{name}: no room in the library area"));
        }
        elf.load(&mut m.mem, bias)?;
        m.mapped_bytes += hi - lo;
        m.peak_mapped = m.peak_mapped.max(m.mapped_bytes);
        self.next_base = bias + hi + 0x10000;
        let dynm = elf.dynamic()?;
        let phdr = elf
            .phdrs
            .iter()
            .find(|p| p.ty == 6)
            .map(|p| bias + p.vaddr)
            .or_else(|| {
                elf.phdrs
                    .iter()
                    .find(|p| p.ty == PT_LOAD && p.offset <= elf.phoff && elf.phoff < p.offset + p.filesz)
                    .map(|p| bias + p.vaddr + (elf.phoff - p.offset))
            })
            .unwrap_or(0);
        let mut exports = HashMap::new();
        for s in &dynm.symbols {
            let bind = s.info >> 4;
            if s.shndx != 0 && (bind == 1 || bind == 2) && !s.is_tls() {
                exports.entry(s.name.clone()).or_insert(bias + s.value);
            }
        }
        let sorted = sorted_syms(
            dynm.symbols.iter().filter(|s| s.shndx != 0 && s.is_func()).map(|s| (bias + s.value, s.size, s.name.clone())),
        );
        let name_addr = alloc_str(m, &format!("/data/app/{}/lib/arm64/{}", self.app.package, name));
        let idx = self.libs.len();
        self.libs.push(Lib {
            name: name.clone(),
            base: bias,
            end: bias + hi,
            phdr,
            phnum: elf.phnum,
            needed: dynm.needed.clone(),
            exports,
            sorted,
            name_addr,
        });
        for n in &dynm.needed {
            if let Err(e) = self.load_lib(m, n) {
                self.load_errors.push(format!("{name}: dependency {e}"));
            }
        }
        // relocate
        for r in &dynm.relas {
            let at = bias + r.offset;
            let sym_val = |this: &mut Runtime, m: &mut Machine| -> u64 {
                let s = &dynm.symbols[r.sym as usize];
                if s.shndx != 0 {
                    return bias + s.value;
                }
                if let Some(a) = this.resolve(idx, &s.name) {
                    this.imports_bound += 1;
                    return a;
                }
                if s.is_weak() {
                    return 0;
                }
                this.missing_bound.entry(s.name.clone()).or_insert_with(|| name.clone());
                this.missing_stub(m, &s.name)
            };
            match r.ty {
                1027 => {
                    let v = if r.addend == i64::MIN { m.mem.r64(at).unwrap_or(0) as i64 } else { r.addend };
                    let _ = m.mem.w64(at, bias.wrapping_add(v as u64));
                }
                257 | 1025 => {
                    let s = if r.sym == 0 { 0 } else { sym_val(self, m) };
                    let _ = m.mem.w64(at, s.wrapping_add(r.addend as u64));
                }
                1026 => {
                    let s = sym_val(self, m);
                    let _ = m.mem.w64(at, s.wrapping_add(r.addend as u64));
                }
                0 => {}
                t => self.load_errors.push(format!("{name}: unsupported relocation type {t}")),
            }
            self.relocs_applied += 1;
        }
        if let Some(i) = dynm.init {
            self.pending_inits.push_back(bias + i);
        }
        for k in 0..dynm.init_array.len() as u64 {
            let f = m.mem.r64(bias + dynm.init_array_vaddr + 8 * k).unwrap_or(0);
            if f != 0 && f != u64::MAX {
                self.pending_inits.push_back(f);
            }
        }
        Ok(self.handle_of(idx))
    }

    pub fn dlsym(&self, handle: i64, name: &str) -> Option<u64> {
        match handle {
            0 | -1 | -2 => self.libs.iter().find_map(|l| l.exports.get(name).copied()).or_else(|| self.runtime_symbol(name)),
            h if h as u64 == SYS_HANDLE => self.runtime_symbol(name),
            h => {
                let k = self.lib_of_handle(h as u64)?;
                self.libs[k].exports.get(name).copied().or_else(|| self.resolve(k, name))
            }
        }
    }

    pub fn symbolize(&self, addr: u64) -> Option<String> {
        for l in &self.libs {
            if addr >= l.base && addr < l.end {
                return Some(match lookup_sorted(&l.sorted, addr) {
                    Some((a, n)) => format!("{n}+{:#x} ({})", addr - a, l.name),
                    None => format!("{}+{:#x}", l.name, addr - l.base),
                });
            }
        }
        if addr >= PIE_BASE && addr < LIB_BASE {
            if let Some((a, n)) = lookup_sorted(&self.rt_sorted, addr) {
                return Some(format!("{n}+{:#x} (ferro-rt)", addr - a));
            }
        }
        None
    }
}

fn alloc_str(m: &mut Machine, s: &str) -> u64 {
    let a = m.alloc_hle_data(s.len() as u64 + 1, 8);
    let _ = m.mem.write_bytes(a, s.as_bytes());
    let _ = m.mem.w8(a + s.len() as u64, 0);
    a
}

fn write_cstr(m: &mut Machine, at: u64, cap: u64, s: &str) {
    if cap == 0 {
        return;
    }
    let b = s.as_bytes();
    let n = (b.len() as u64).min(cap - 1);
    let _ = m.mem.write_bytes(at, &b[..n as usize]);
    let _ = m.mem.w8(at + n, 0);
}

/// Called when the guest calls an import that nothing provides.
fn missing_called(m: &mut Machine) -> Result<(), String> {
    let idx = m.hle_cur as usize;
    let name = m.hle_table.get(idx.wrapping_sub(1)).map(|e| e.0.clone()).unwrap_or_default();
    with_rt(m, |_, r| {
        let c = r.missing.entry(name.clone()).or_insert(0);
        *c += 1;
        if *c == 1 && r.echo_logcat {
            eprintln!("[ferrodroid] missing function called: {name} (returns 0)");
        }
    });
    m.set_ret(0);
    m.cpu().q[0] = 0;
    // charge a little time, like a real (cheap) call
    m.cur_thread().vtime += 20.0;
    Ok(())
}

/// Returns "symbol+offset (library)" for a guest address when known.
pub fn symbolize(m: &Machine, addr: u64) -> Option<String> {
    if (HLE_CODE..HLE_CODE + HLE_CODE_SIZE).contains(&addr) {
        // stubs are two instructions (svc; ret) after the 4-byte return trampoline
        if addr < HLE_CODE + 4 {
            return Some("[host return trampoline]".into());
        }
        let idx = ((addr - HLE_CODE - 4) / 8) as usize;
        if let Some((n, _)) = m.hle_table.get(idx) {
            return Some(format!("[missing/hle] {n}"));
        }
    }
    rt(m).and_then(|r| r.symbolize(addr))
}

/// Files the HLE layer serves: APK entries under /ferrodroid/apk/.
pub fn open_virtual_file(m: &Machine, path: &str) -> Option<Vec<u8>> {
    let r = rt(m)?;
    let entry = path.strip_prefix("/ferrodroid/apk/")?;
    r.apk.as_ref()?.zip.read_name(entry)
}

// ------------------------------------------------------------------ host calls

const OP_LOAD_LIB: u64 = 1;
const OP_NEXT_INIT: u64 = 2;
const OP_APP_INFO: u64 = 3;
const OP_LOG: u64 = 4;
const OP_PRESENT: u64 = 5;
const OP_INPUT_POLL: u64 = 6;
const OP_PROP_GET: u64 = 7;
const OP_DLSYM: u64 = 8;
const OP_DLADDR: u64 = 9;
const OP_DL_ITER: u64 = 10;
const OP_ASSET_LIST: u64 = 11;
const OP_SHOULD_STOP: u64 = 12;
const OP_MARK: u64 = 13;
const OP_JAVA_CALL: u64 = 14;
const OP_DLERROR: u64 = 15;
const OP_EXIT_REASON: u64 = 16;

pub fn host_call(m: &mut Machine) -> Result<(), String> {
    let op = m.arg(8);
    let a = [m.arg(0), m.arg(1), m.arg(2), m.arg(3)];
    let r = with_rt(m, |m, r| host_op(m, r, op, a)).ok_or("host call without a runtime")??;
    m.set_ret(r);
    m.cur_thread().vtime += 30.0;
    Ok(())
}

fn host_op(m: &mut Machine, r: &mut Runtime, op: u64, a: [u64; 4]) -> Result<u64, String> {
    Ok(match op {
        OP_APP_INFO => {
            let p = a[0];
            let prof = m.profile.clone();
            let vals = [
                r.app.kind,
                prof.screen_w as i64,
                prof.screen_h as i64,
                prof.dpi as i64,
                prof.sdk as i64,
                prof.refresh_hz as i64,
                r.app.frames as i64,
            ];
            for (k, v) in vals.iter().enumerate() {
                let _ = m.mem.w64(p + 8 * k as u64, *v as u64);
            }
            let props = r.props.clone();
            write_cstr(m, p + 56, 128, &r.app.main_lib);
            write_cstr(m, p + 184, 128, &r.app.package);
            write_cstr(m, p + 312, 256, &r.app.data_dir);
            write_cstr(m, p + 568, 128, &r.app.entry);
            write_cstr(m, p + 696, 1024, &r.app.args.join("\n"));
            write_cstr(m, p + 1720, 64, props.get("ro.product.model").map(|s| s.as_str()).unwrap_or(""));
            write_cstr(m, p + 1784, 64, props.get("ro.product.manufacturer").map(|s| s.as_str()).unwrap_or(""));
            0
        }
        OP_LOAD_LIB => {
            let name = m.mem.cstr_lossy(a[0]);
            match r.load_lib(m, &name) {
                Ok(h) => h,
                Err(e) => {
                    if a[1] == 0 || r.echo_logcat {
                        eprintln!("[ferrodroid] load {name}: {e}");
                    }
                    r.load_errors.push(e.clone());
                    r.dlerror = Some(e);
                    0
                }
            }
        }
        OP_NEXT_INIT => r.pending_inits.pop_front().unwrap_or(0),
        OP_LOG => {
            let tag = m.mem.cstr_lossy(a[1]);
            let msg = m.mem.cstr_lossy(a[2]);
            let p = b"??VDIWEF".get(a[0] as usize).copied().unwrap_or(b'?') as char;
            let t = m.now_ns() / 1e9;
            for line in msg.lines() {
                let s = format!("{t:10.4} {p}/{tag}: {line}");
                if r.echo_logcat {
                    eprintln!("{s}");
                }
                if r.logcat.len() < 200_000 {
                    r.logcat.push(s);
                }
            }
            1
        }
        OP_PRESENT => {
            let mut t = m.now_ns();
            let work = (t - r.last_present_end).max(0.0);
            if r.vsync {
                let period = 1e9 / m.profile.refresh_hz.max(1) as f64;
                let next = (t / period).ceil() * period;
                t = next.max(t);
                m.cur_thread().vtime = t;
            }
            r.last_present_end = t;
            r.frames.push(FrameRecord { t_ns: t, insns: m.total_insns, work_ns: work });
            if a[0] != 0 {
                let (bits, w, h) = (a[0], a[1] as u32, a[2] as u32);
                let stride = (a[3] & 0xFFFF_FFFF) as u64;
                let fmt = a[3] >> 32;
                let bpp = if fmt == 4 { 2 } else { 4 };
                let mut out = vec![0u8; (w * h * 4) as usize];
                for y in 0..h as u64 {
                    if let Ok(row) = m.mem.read_bytes(bits + y * stride * bpp, w as u64 * bpp) {
                        let o = (y * w as u64 * 4) as usize;
                        if bpp == 4 {
                            out[o..o + row.len()].copy_from_slice(&row);
                            if fmt == 2 {
                                for x in 0..w as usize {
                                    out[o + 4 * x + 3] = 255;
                                }
                            }
                        } else {
                            for x in 0..w as usize {
                                let v = u16::from_le_bytes([row[2 * x], row[2 * x + 1]]);
                                out[o + 4 * x] = ((v >> 11) as u8) << 3;
                                out[o + 4 * x + 1] = (((v >> 5) & 63) as u8) << 2;
                                out[o + 4 * x + 2] = ((v & 31) as u8) << 3;
                                out[o + 4 * x + 3] = 255;
                            }
                        }
                    }
                }
                // composition is done by the system compositor/GPU on a phone,
                // so it isn't charged to the app's threads
                r.last_frame = Some((w, h, out));
            }
            r.new_frame = true;
            r.last_present_end = m.now_ns();
            if r.app.frames > 0 && r.frames.len() as u64 >= r.app.frames {
                r.stop = true;
                m.stop_request = true;
            }
            r.stop as u64
        }
        OP_INPUT_POLL => match r.input.pop_front() {
            Some(e) => {
                let p = a[0];
                let _ = m.mem.w32(p, e.ty as u32);
                let _ = m.mem.w32(p + 4, e.action as u32);
                let _ = m.mem.w32(p + 8, e.keycode as u32);
                let _ = m.mem.w32(p + 12, 1);
                let _ = m.mem.w32(p + 16, e.x.to_bits());
                let _ = m.mem.w32(p + 20, e.y.to_bits());
                let _ = m.mem.w64(p + 24, m.now_ns() as u64);
                let _ = m.mem.w32(p + 32, if e.ty == 2 { 0x1002 } else { 0x101 });
                1
            }
            None => 0,
        },
        OP_PROP_GET => {
            let name = m.mem.cstr_lossy(a[0]);
            let v = r.props.get(&name).cloned().unwrap_or_default();
            write_cstr(m, a[1], 92, &v);
            v.len() as u64
        }
        OP_DLSYM => {
            let name = m.mem.cstr_lossy(a[1]);
            match r.dlsym(a[0] as i64, &name) {
                Some(v) => v,
                None => {
                    r.dlerror = Some(format!("undefined symbol: {name}"));
                    0
                }
            }
        }
        OP_DLERROR => match r.dlerror.take() {
            Some(e) => {
                write_cstr(m, a[0], a[1], &e);
                1
            }
            None => 0,
        },
        OP_DLADDR => {
            let addr = a[0];
            let found = r.libs.iter().find(|l| addr >= l.base && addr < l.end).map(|l| {
                (l.name_addr, l.base, lookup_sorted(&l.sorted, addr).map(|(s, n)| (s, n.to_string())))
            });
            match found {
                Some((fname, fbase, sym)) => {
                    let _ = m.mem.w64(a[1], fname);
                    let _ = m.mem.w64(a[1] + 8, fbase);
                    let (sname, saddr) = match sym {
                        Some((s, n)) => {
                            write_cstr(m, a[2], a[3], &n);
                            (a[2], s)
                        }
                        None => (0, 0),
                    };
                    let _ = m.mem.w64(a[1] + 16, sname);
                    let _ = m.mem.w64(a[1] + 24, saddr);
                    1
                }
                None => 0,
            }
        }
        OP_DL_ITER => {
            let k = a[0] as usize;
            let (addr, name, phdr, phnum) = if k == 0 {
                (PIE_BASE, r.rt_name_addr, r.rt_phdr, r.rt_phnum)
            } else if let Some(l) = r.libs.get(k - 1) {
                (l.base, l.name_addr, l.phdr, l.phnum)
            } else {
                return Ok(0);
            };
            let p = a[1];
            let _ = m.mem.fill(p, 0, 64);
            let _ = m.mem.w64(p, addr);
            let _ = m.mem.w64(p + 8, name);
            let _ = m.mem.w64(p + 16, phdr);
            let _ = m.mem.w16(p + 24, phnum);
            let _ = m.mem.w64(p + 32, 1 + r.libs.len() as u64);
            1
        }
        OP_ASSET_LIST => {
            let dir = m.mem.cstr_lossy(a[0]);
            let Some(apk) = r.apk.clone() else { return Ok(0) };
            let prefix = if dir.is_empty() { "assets/".to_string() } else { format!("assets/{}/", dir.trim_end_matches('/')) };
            let files: Vec<String> = apk
                .asset_children(&dir)
                .into_iter()
                .filter(|c| apk.zip.get(&format!("{prefix}{c}")).is_some())
                .collect();
            match files.get(a[1] as usize) {
                Some(f) => {
                    write_cstr(m, a[2], a[3], f);
                    1
                }
                None => 0,
            }
        }
        OP_SHOULD_STOP => r.stop as u64,
        OP_MARK => {
            let name = m.mem.cstr_lossy(a[0]);
            let t = m.now_ns();
            r.marks.push((name, t, m.total_insns));
            0
        }
        OP_JAVA_CALL => {
            // a[0] = struct jcall { jmeth *m; long nargs; long args[16]; long rv; long cap; char ret[] }
            // jmeth { const char *name; const char *sig; const char *cls }
            let jc = a[0];
            let meth = m.mem.r64(jc).unwrap_or(0);
            let name = m.mem.cstr_lossy(m.mem.r64(meth).unwrap_or(0));
            let sig = m.mem.cstr_lossy(m.mem.r64(meth + 8).unwrap_or(0));
            let cls = m.mem.cstr_lossy(m.mem.r64(meth + 16).unwrap_or(0));
            let nargs = (m.mem.r64(jc + 8).unwrap_or(0) as usize).min(16);
            let args: Vec<u64> = (0..nargs).map(|k| m.mem.r64(jc + 16 + 8 * k as u64).unwrap_or(0)).collect();
            *r.java_calls.entry(format!("{cls}.{name}{sig}")).or_insert(0) += 1;
            let ret = java::call(m, r, &cls, &name, &sig, &args);
            let _ = m.mem.w64(jc + 144, ret.value);
            if !ret.text.is_empty() || ret.kind == java::JR_STRING || ret.kind == java::JR_STRING_ARRAY {
                let cap = m.mem.r64(jc + 152).unwrap_or(0) as usize;
                let mut b = ret.text.into_bytes();
                b.truncate(cap.saturating_sub(1));
                b.push(0);
                let _ = m.mem.write_bytes(jc + 160, &b);
            }
            ret.kind
        }
        OP_EXIT_REASON => {
            r.exit_reason = Some((a[0] as i64, a[1] as i64));
            0
        }
        _ => return Err(format!("unknown host call {op}")),
    })
}

/// Public accessors for the CLI / agent server.
pub fn runtime(m: &Machine) -> Option<&Runtime> {
    rt(m)
}
pub fn runtime_mut(m: &mut Machine) -> Option<&mut Runtime> {
    m.ext.as_mut().and_then(|e| e.downcast_mut::<Runtime>())
}

pub fn app_kind_code(k: &AppKind) -> i64 {
    match k {
        AppKind::NativeActivity => 1,
        AppKind::Godot => 2,
        _ => 3,
    }
}
