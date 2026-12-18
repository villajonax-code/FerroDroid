//! Minimal ELF64 (AArch64) parser and loader.

use crate::mem::Mem;

pub const PT_LOAD: u32 = 1;
pub const PT_DYNAMIC: u32 = 2;
pub const PT_TLS: u32 = 7;
pub const ET_DYN: u16 = 3;

#[derive(Debug, Clone)]
pub struct Phdr {
    pub ty: u32,
    pub flags: u32,
    pub offset: u64,
    pub vaddr: u64,
    pub filesz: u64,
    pub memsz: u64,
    pub align: u64,
}

#[derive(Debug, Clone)]
pub struct Sym {
    pub name: String,
    pub value: u64,
    pub size: u64,
    pub info: u8,
    pub shndx: u16,
}

impl Sym {
    pub fn is_func(&self) -> bool {
        self.info & 0xf == 2 || self.info & 0xf == 10
    }
    pub fn is_weak(&self) -> bool {
        self.info >> 4 == 2
    }
    pub fn is_tls(&self) -> bool {
        self.info & 0xf == 6
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Rela {
    pub offset: u64,
    pub ty: u32,
    pub sym: u32,
    pub addend: i64,
}

pub struct Elf {
    pub data: Vec<u8>,
    pub ty: u16,
    pub machine: u16,
    pub entry: u64,
    pub phoff: u64,
    pub phnum: u16,
    pub phdrs: Vec<Phdr>,
}

fn u16le(d: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([d[o], d[o + 1]])
}
fn u32le(d: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(d[o..o + 4].try_into().unwrap())
}
fn u64le(d: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(d[o..o + 8].try_into().unwrap())
}

pub struct Dynamic {
    pub needed: Vec<String>,
    pub soname: Option<String>,
    pub symbols: Vec<Sym>,
    pub relas: Vec<Rela>,
    pub init: Option<u64>,
    pub init_array: Vec<u64>,
    pub init_array_vaddr: u64,
    pub fini_array: Vec<u64>,
}

impl Elf {
    pub fn parse(data: Vec<u8>) -> Result<Elf, String> {
        if data.len() < 64 || &data[0..4] != b"\x7fELF" {
            return Err("not an ELF file".into());
        }
        if data[4] != 2 || data[5] != 1 {
            return Err("only 64-bit little-endian ELF is supported".into());
        }
        let ty = u16le(&data, 16);
        let machine = u16le(&data, 18);
        if machine != 183 {
            return Err(format!("ELF machine {machine} is not AArch64 (183)"));
        }
        let entry = u64le(&data, 24);
        let phoff = u64le(&data, 32);
        let phentsize = u16le(&data, 54) as u64;
        let phnum = u16le(&data, 56);
        let mut phdrs = Vec::new();
        for k in 0..phnum as u64 {
            let o = (phoff + k * phentsize) as usize;
            if o + 56 > data.len() {
                return Err("truncated program headers".into());
            }
            phdrs.push(Phdr {
                ty: u32le(&data, o),
                flags: u32le(&data, o + 4),
                offset: u64le(&data, o + 8),
                vaddr: u64le(&data, o + 16),
                filesz: u64le(&data, o + 32),
                memsz: u64le(&data, o + 40),
                align: u64le(&data, o + 48),
            });
        }
        Ok(Elf { data, ty, machine, entry, phoff, phnum, phdrs })
    }

    /// Lowest and highest virtual address covered by PT_LOAD segments.
    pub fn span(&self) -> (u64, u64) {
        let mut lo = u64::MAX;
        let mut hi = 0;
        for p in self.phdrs.iter().filter(|p| p.ty == PT_LOAD) {
            lo = lo.min(p.vaddr & !0xfff);
            hi = hi.max(p.vaddr + p.memsz);
        }
        (lo, (hi + 0xfff) & !0xfff)
    }

    /// Copies all PT_LOAD segments into guest memory at `bias`.
    pub fn load(&self, mem: &mut Mem, bias: u64) -> Result<(), String> {
        for p in self.phdrs.iter().filter(|p| p.ty == PT_LOAD) {
            let start = bias + p.vaddr;
            let end = (p.offset + p.filesz) as usize;
            if end > self.data.len() {
                return Err("segment outside file".into());
            }
            mem.write_bytes(start, &self.data[p.offset as usize..end])
                .map_err(|f| format!("segment does not fit in guest memory at {:#x}", f.addr))?;
            if p.memsz > p.filesz {
                mem.fill(start + p.filesz, 0, p.memsz - p.filesz).map_err(|_| "bss does not fit".to_string())?;
            }
        }
        Ok(())
    }

    fn vaddr_to_off(&self, va: u64) -> Option<usize> {
        for p in self.phdrs.iter().filter(|p| p.ty == PT_LOAD) {
            if va >= p.vaddr && va < p.vaddr + p.filesz {
                return Some((va - p.vaddr + p.offset) as usize);
            }
        }
        None
    }

    pub fn tls(&self) -> Option<&Phdr> {
        self.phdrs.iter().find(|p| p.ty == PT_TLS)
    }

    /// Parses the dynamic section (symbols, relocations, needed libraries).
    pub fn dynamic(&self) -> Result<Dynamic, String> {
        let dynp = match self.phdrs.iter().find(|p| p.ty == PT_DYNAMIC) {
            Some(p) => p.clone(),
            None => {
                return Ok(Dynamic {
                    needed: vec![],
                    soname: None,
                    symbols: vec![],
                    relas: vec![],
                    init: None,
                    init_array: vec![],
                    init_array_vaddr: 0,
                    fini_array: vec![],
                })
            }
        };
        let d = &self.data;
        let mut entries = Vec::new();
        let mut o = dynp.offset as usize;
        while o + 16 <= d.len() {
            let tag = u64le(d, o);
            let val = u64le(d, o + 8);
            if tag == 0 {
                break;
            }
            entries.push((tag, val));
            o += 16;
        }
        let get = |t: u64| entries.iter().find(|e| e.0 == t).map(|e| e.1);
        let strtab = get(5).and_then(|v| self.vaddr_to_off(v)).ok_or("no DT_STRTAB")?;
        let symtab = get(6).and_then(|v| self.vaddr_to_off(v)).ok_or("no DT_SYMTAB")?;
        let cstr = |off: usize| -> String {
            let s = &d[strtab + off..];
            let e = s.iter().position(|&b| b == 0).unwrap_or(0);
            String::from_utf8_lossy(&s[..e]).into_owned()
        };
        // number of symbols: DT_HASH nchain, or derived from DT_GNU_HASH
        let mut nsyms = 0usize;
        if let Some(h) = get(4).and_then(|v| self.vaddr_to_off(v)) {
            nsyms = u32le(d, h + 4) as usize;
        } else if let Some(h) = get(0x6fff_fef5).and_then(|v| self.vaddr_to_off(v)) {
            let nbuckets = u32le(d, h) as usize;
            let symoffset = u32le(d, h + 4) as usize;
            let bloom_size = u32le(d, h + 8) as usize;
            let buckets = h + 16 + bloom_size * 8;
            let chains = buckets + nbuckets * 4;
            let mut maxb = 0usize;
            for b in 0..nbuckets {
                maxb = maxb.max(u32le(d, buckets + b * 4) as usize);
            }
            if maxb >= symoffset {
                let mut idx = maxb;
                loop {
                    let c = u32le(d, chains + (idx - symoffset) * 4);
                    if c & 1 == 1 {
                        break;
                    }
                    idx += 1;
                }
                nsyms = idx + 1;
            } else {
                nsyms = symoffset;
            }
        }
        let mut symbols = Vec::with_capacity(nsyms);
        for k in 0..nsyms {
            let o = symtab + k * 24;
            if o + 24 > d.len() {
                break;
            }
            symbols.push(Sym {
                name: cstr(u32le(d, o) as usize),
                info: d[o + 4],
                shndx: u16le(d, o + 6),
                value: u64le(d, o + 8),
                size: u64le(d, o + 16),
            });
        }
        let mut relas = Vec::new();
        let mut read_relas = |addr: Option<u64>, size: Option<u64>| {
            if let (Some(a), Some(sz)) = (addr, size) {
                if let Some(off) = self.vaddr_to_off(a) {
                    for k in 0..(sz / 24) as usize {
                        let o = off + k * 24;
                        let info = u64le(d, o + 8);
                        relas.push(Rela {
                            offset: u64le(d, o),
                            ty: (info & 0xffff_ffff) as u32,
                            sym: (info >> 32) as u32,
                            addend: u64le(d, o + 16) as i64,
                        });
                    }
                }
            }
        };
        read_relas(get(7), get(8));
        read_relas(get(23), get(2));
        // Android packed relocations (DT_ANDROID_RELA) and RELR
        if let (Some(a), Some(sz)) = (get(0x6000_0011), get(0x6000_0012)) {
            if let Some(off) = self.vaddr_to_off(a) {
                relas.extend(decode_android_packed(&d[off..off + sz as usize])?);
            }
        }
        if let (Some(a), Some(sz)) = (get(36).or(get(0x6fff_e000)), get(35).or(get(0x6fff_e001))) {
            if let Some(off) = self.vaddr_to_off(a) {
                let mut base = 0u64;
                for k in 0..(sz / 8) as usize {
                    let e = u64le(d, off + k * 8);
                    if e & 1 == 0 {
                        relas.push(Rela { offset: e, ty: 1027, sym: 0, addend: i64::MIN });
                        base = e + 8;
                    } else {
                        let mut bitmap = e >> 1;
                        let mut a = base;
                        while bitmap != 0 {
                            if bitmap & 1 == 1 {
                                relas.push(Rela { offset: a, ty: 1027, sym: 0, addend: i64::MIN });
                            }
                            bitmap >>= 1;
                            a += 8;
                        }
                        base += 63 * 8;
                    }
                }
            }
        }
        let needed = entries.iter().filter(|e| e.0 == 1).map(|e| cstr(e.1 as usize)).collect();
        let soname = get(14).map(|v| cstr(v as usize));
        let read_array = |addr: Option<u64>, size: Option<u64>| -> Vec<u64> {
            let mut v = Vec::new();
            if let (Some(a), Some(sz)) = (addr, size) {
                if let Some(off) = self.vaddr_to_off(a) {
                    for k in 0..(sz / 8) as usize {
                        v.push(u64le(d, off + k * 8));
                    }
                }
            }
            v
        };
        Ok(Dynamic {
            needed,
            soname,
            symbols,
            relas,
            init: get(12),
            init_array: read_array(get(25), get(27)),
            init_array_vaddr: get(25).unwrap_or(0),
            fini_array: read_array(get(26), get(28)),
        })
    }
}

/// Decodes Android's "APS2" packed relocation format (SLEB128 groups).
fn decode_android_packed(d: &[u8]) -> Result<Vec<Rela>, String> {
    if d.len() < 4 || &d[0..4] != b"APS2" {
        return Err("unknown packed relocation format".into());
    }
    let mut pos = 4;
    let mut sleb = || -> i64 {
        let mut result: i64 = 0;
        let mut shift = 0;
        loop {
            let b = d[pos];
            pos += 1;
            result |= ((b & 0x7f) as i64) << shift;
            shift += 7;
            if b & 0x80 == 0 {
                if shift < 64 && b & 0x40 != 0 {
                    result |= -1i64 << shift;
                }
                return result;
            }
        }
    };
    let count = sleb();
    let mut offset = sleb() as u64;
    let mut out = Vec::with_capacity(count as usize);
    let mut info: u64 = 0;
    let mut addend: i64 = 0;
    let mut left = count;
    while left > 0 {
        let group = sleb();
        let flags = sleb();
        let by_info = flags & 1 != 0;
        let by_delta = flags & 2 != 0;
        let by_addend = flags & 4 != 0;
        let has_addend = flags & 8 != 0;
        let delta = if by_delta { sleb() as u64 } else { 0 };
        if by_info {
            info = sleb() as u64;
        }
        if has_addend && by_addend {
            addend = addend.wrapping_add(sleb());
        } else if !has_addend {
            addend = 0;
        }
        for _ in 0..group {
            if by_delta {
                offset = offset.wrapping_add(delta);
            } else {
                offset = offset.wrapping_add(sleb() as u64);
            }
            if !by_info {
                info = sleb() as u64;
            }
            if has_addend && !by_addend {
                addend = addend.wrapping_add(sleb());
            }
            out.push(Rela { offset, ty: (info & 0xffff_ffff) as u32, sym: (info >> 32) as u32, addend });
        }
        left -= group;
    }
    Ok(out)
}

impl Elf {
    /// Reads the static symbol table (.symtab), if the file has one.
    pub fn symtab(&self) -> Vec<Sym> {
        let d = &self.data;
        if d.len() < 64 {
            return Vec::new();
        }
        let shoff = u64le(d, 40) as usize;
        let shentsize = u16le(d, 58) as usize;
        let shnum = u16le(d, 60) as usize;
        if shoff == 0 || shentsize < 64 || shoff + shnum * shentsize > d.len() {
            return Vec::new();
        }
        let sh = |k: usize| shoff + k * shentsize;
        let mut out = Vec::new();
        for k in 0..shnum {
            let o = sh(k);
            if u32le(d, o + 4) != 2 {
                continue; // SHT_SYMTAB
            }
            let off = u64le(d, o + 24) as usize;
            let size = u64le(d, o + 32) as usize;
            let link = u32le(d, o + 40) as usize;
            if link >= shnum {
                continue;
            }
            let so = sh(link);
            let stroff = u64le(d, so + 24) as usize;
            let strsize = u64le(d, so + 32) as usize;
            let mut p = off;
            while p + 24 <= off + size && p + 24 <= d.len() {
                let name_off = u32le(d, p) as usize;
                let info = d[p + 4];
                let shndx = u16le(d, p + 6);
                let value = u64le(d, p + 8);
                let sz = u64le(d, p + 16);
                p += 24;
                if name_off == 0 || name_off >= strsize {
                    continue;
                }
                let s = stroff + name_off;
                let e = d[s..].iter().position(|&b| b == 0).map(|n| s + n).unwrap_or(d.len());
                out.push(Sym { name: String::from_utf8_lossy(&d[s..e]).into_owned(), value, size: sz, info, shndx });
            }
        }
        out
    }
}
