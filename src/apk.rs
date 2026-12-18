//! APK files: ZIP reading/writing and Android binary XML (AndroidManifest.xml).

use std::collections::BTreeMap;

// ------------------------------------------------------------------ zip

#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub method: u16,
    pub comp_size: u64,
    pub size: u64,
    pub local_offset: u64,
    pub crc: u32,
}

pub struct Zip {
    pub data: crate::blob::Blob,
    pub entries: Vec<Entry>,
    pub index: BTreeMap<String, usize>,
}

fn r16(d: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([d[o], d[o + 1]])
}
fn r32(d: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([d[o], d[o + 1], d[o + 2], d[o + 3]])
}

impl Zip {
    pub fn open(data: crate::blob::Blob) -> Result<Zip, String> {
        if data.len() < 22 {
            return Err("not a zip file (too small)".into());
        }
        let start = data.len().saturating_sub(22 + 65535);
        let eocd = (start..=data.len() - 22)
            .rev()
            .find(|&o| r32(&data, o) == 0x0605_4b50)
            .ok_or("not a zip/APK file (no end of central directory)")?;
        let mut count = r16(&data, eocd + 10) as u64;
        let mut cd_off = r32(&data, eocd + 16) as u64;
        // zip64
        if (cd_off == 0xFFFF_FFFF || count == 0xFFFF) && eocd >= 20 && r32(&data, eocd - 20) == 0x0706_4b50 {
            let z64 = u64::from_le_bytes(data[eocd - 12..eocd - 4].try_into().unwrap()) as usize;
            if z64 + 56 <= data.len() && r32(&data, z64) == 0x0606_4b50 {
                count = u64::from_le_bytes(data[z64 + 32..z64 + 40].try_into().unwrap());
                cd_off = u64::from_le_bytes(data[z64 + 48..z64 + 56].try_into().unwrap());
            }
        }
        let mut entries = Vec::new();
        let mut p = cd_off as usize;
        for _ in 0..count {
            if p + 46 > data.len() || r32(&data, p) != 0x0201_4b50 {
                return Err("corrupt zip central directory".into());
            }
            let method = r16(&data, p + 10);
            let crc = r32(&data, p + 16);
            let mut comp_size = r32(&data, p + 20) as u64;
            let mut size = r32(&data, p + 24) as u64;
            let nlen = r16(&data, p + 28) as usize;
            let xlen = r16(&data, p + 30) as usize;
            let clen = r16(&data, p + 32) as usize;
            let mut local_offset = r32(&data, p + 42) as u64;
            let name = String::from_utf8_lossy(&data[p + 46..p + 46 + nlen]).into_owned();
            // zip64 extra field
            let mut x = p + 46 + nlen;
            let xend = x + xlen;
            while x + 4 <= xend {
                let id = r16(&data, x);
                let len = r16(&data, x + 2) as usize;
                if id == 1 {
                    let mut q = x + 4;
                    let mut take = |v: &mut u64| {
                        if *v == 0xFFFF_FFFF && q + 8 <= x + 4 + len {
                            *v = u64::from_le_bytes(data[q..q + 8].try_into().unwrap());
                            q += 8;
                        }
                    };
                    take(&mut size);
                    take(&mut comp_size);
                    take(&mut local_offset);
                }
                x += 4 + len;
            }
            entries.push(Entry { name, method, comp_size, size, local_offset, crc });
            p += 46 + nlen + xlen + clen;
        }
        let index = entries.iter().enumerate().map(|(k, e)| (e.name.clone(), k)).collect();
        Ok(Zip { data, entries, index })
    }

    pub fn get(&self, name: &str) -> Option<&Entry> {
        self.index.get(name).map(|&k| &self.entries[k])
    }

    pub fn read(&self, e: &Entry) -> Result<Vec<u8>, String> {
        let o = e.local_offset as usize;
        if o + 30 > self.data.len() || r32(&self.data, o) != 0x0403_4b50 {
            return Err(format!("{}: bad local header", e.name));
        }
        let start = o + 30 + r16(&self.data, o + 26) as usize + r16(&self.data, o + 28) as usize;
        let end = start + e.comp_size as usize;
        if end > self.data.len() {
            return Err(format!("{}: truncated", e.name));
        }
        let raw = &self.data[start..end];
        match e.method {
            0 => Ok(raw.to_vec()),
            8 => miniz_oxide::inflate::decompress_to_vec_with_limit(raw, e.size as usize + 1)
                .map_err(|err| format!("{}: inflate failed: {err:?}", e.name)),
            m => Err(format!("{}: unsupported compression method {m}", e.name)),
        }
    }

    pub fn read_name(&self, name: &str) -> Option<Vec<u8>> {
        self.get(name).and_then(|e| self.read(e).ok())
    }
}

pub fn crc32(data: &[u8]) -> u32 {
    let mut table = [0u32; 256];
    for i in 0..256u32 {
        let mut c = i;
        for _ in 0..8 {
            c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
        }
        table[i as usize] = c;
    }
    let mut c = 0xFFFF_FFFFu32;
    for &b in data {
        c = table[((c ^ b as u32) & 0xff) as usize] ^ (c >> 8);
    }
    !c
}

/// Writes a zip file. Native libraries are stored uncompressed and 4 KiB
/// aligned, like `zipalign -p` does for APKs.
pub fn write_zip(files: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::new();
    let mut central: Vec<u8> = Vec::new();
    for (name, data) in files {
        let crc = crc32(data);
        let store = name.ends_with(".so") || data.len() < 64;
        let comp = if store { data.clone() } else { miniz_oxide::deflate::compress_to_vec(data, 6) };
        let (method, comp) = if !store && comp.len() < data.len() { (8u16, comp) } else { (0u16, data.clone()) };
        let mut extra = Vec::new();
        if method == 0 && name.ends_with(".so") {
            let data_start = out.len() + 30 + name.len() + 4;
            let pad = (4096 - data_start % 4096) % 4096;
            extra.extend_from_slice(&0xD935u16.to_le_bytes());
            extra.extend_from_slice(&(pad as u16).to_le_bytes());
            extra.resize(4 + pad, 0);
        }
        let off = out.len() as u32;
        let hdr = |v: &mut Vec<u8>, central: bool| {
            if central {
                v.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
                v.extend_from_slice(&20u16.to_le_bytes());
            } else {
                v.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            }
            v.extend_from_slice(&20u16.to_le_bytes());
            v.extend_from_slice(&0u16.to_le_bytes());
            v.extend_from_slice(&method.to_le_bytes());
            v.extend_from_slice(&0u16.to_le_bytes());
            v.extend_from_slice(&0x21u16.to_le_bytes());
            v.extend_from_slice(&crc.to_le_bytes());
            v.extend_from_slice(&(comp.len() as u32).to_le_bytes());
            v.extend_from_slice(&(data.len() as u32).to_le_bytes());
            v.extend_from_slice(&(name.len() as u16).to_le_bytes());
            v.extend_from_slice(&(if central { 0 } else { extra.len() as u16 }).to_le_bytes());
        };
        hdr(&mut out, false);
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(&extra);
        out.extend_from_slice(&comp);
        hdr(&mut central, true);
        central.extend_from_slice(&[0; 6]); // comment len, disk, int attr
        central.extend_from_slice(&0u32.to_le_bytes()); // ext attr
        central.extend_from_slice(&off.to_le_bytes());
        central.extend_from_slice(name.as_bytes());
    }
    let cd_off = out.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&(files.len() as u16).to_le_bytes());
    out.extend_from_slice(&(files.len() as u16).to_le_bytes());
    out.extend_from_slice(&(central.len() as u32).to_le_bytes());
    out.extend_from_slice(&cd_off.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

// ------------------------------------------------------------------ binary XML

#[derive(Clone, Debug)]
pub struct XmlElement {
    pub name: String,
    pub depth: usize,
    pub attrs: Vec<(String, String)>,
}

impl XmlElement {
    pub fn attr(&self, n: &str) -> Option<&str> {
        self.attrs.iter().find(|(k, _)| k == n).map(|(_, v)| v.as_str())
    }
}

const ATTR_IDS: &[(u32, &str)] = &[
    (0x0101_0001, "label"),
    (0x0101_0003, "name"),
    (0x0101_0024, "value"),
    (0x0101_020c, "minSdkVersion"),
    (0x0101_0270, "targetSdkVersion"),
    (0x0101_021b, "versionCode"),
    (0x0101_021c, "versionName"),
    (0x0101_001f, "screenOrientation"),
    (0x0101_000c, "hasCode"),
];

fn string_pool(d: &[u8], o: usize) -> Vec<String> {
    let count = r32(d, o + 8) as usize;
    let flags = r32(d, o + 16);
    let strings_start = o + r32(d, o + 20) as usize;
    let utf8 = flags & 0x100 != 0;
    let mut out = Vec::with_capacity(count);
    for k in 0..count {
        let mut p = strings_start + r32(d, o + 28 + 4 * k) as usize;
        if p >= d.len() {
            out.push(String::new());
            continue;
        }
        if utf8 {
            let skip = |p: &mut usize| {
                let b = d[*p];
                *p += if b & 0x80 != 0 { 2 } else { 1 };
            };
            skip(&mut p); // utf16 length
            let mut len = d[p] as usize;
            if len & 0x80 != 0 {
                len = ((len & 0x7f) << 8) | d[p + 1] as usize;
                p += 2;
            } else {
                p += 1;
            }
            let end = (p + len).min(d.len());
            out.push(String::from_utf8_lossy(&d[p..end]).into_owned());
        } else {
            let mut len = r16(d, p) as usize;
            p += 2;
            if len & 0x8000 != 0 {
                len = ((len & 0x7fff) << 16) | r16(d, p) as usize;
                p += 2;
            }
            let units: Vec<u16> = (0..len).filter(|i| p + 2 * i + 1 < d.len()).map(|i| r16(d, p + 2 * i)).collect();
            out.push(String::from_utf16_lossy(&units));
        }
    }
    out
}

/// Parses Android binary XML into a flat list of elements.
pub fn parse_axml(d: &[u8]) -> Result<Vec<XmlElement>, String> {
    if d.len() < 8 || r16(d, 0) != 3 {
        return Err("not an Android binary XML file".into());
    }
    let mut strings = Vec::new();
    let mut resmap: Vec<u32> = Vec::new();
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut p = r16(d, 2) as usize;
    while p + 8 <= d.len() {
        let ty = r16(d, p);
        let hsize = r16(d, p + 2) as usize;
        let size = r32(d, p + 4) as usize;
        if size < 8 || p + size > d.len() {
            break;
        }
        match ty {
            0x0001 => strings = string_pool(d, p),
            0x0180 => resmap = (0..(size - hsize) / 4).map(|k| r32(d, p + hsize + 4 * k)).collect(),
            0x0102 => {
                let s = |i: u32| strings.get(i as usize).cloned().unwrap_or_default();
                let name = s(r32(d, p + 20));
                let attr_start = r16(d, p + 24) as usize;
                let attr_size = r16(d, p + 26) as usize;
                let attr_count = r16(d, p + 28) as usize;
                let mut attrs = Vec::new();
                for k in 0..attr_count {
                    let a = p + hsize + attr_start + k * attr_size;
                    if a + 20 > d.len() {
                        break;
                    }
                    let name_idx = r32(d, a + 4);
                    let mut an = s(name_idx);
                    if an.is_empty() {
                        if let Some(id) = resmap.get(name_idx as usize) {
                            an = ATTR_IDS.iter().find(|(i, _)| i == id).map(|(_, n)| n.to_string()).unwrap_or_default();
                        }
                    }
                    let raw = r32(d, a + 8);
                    let dtype = d[a + 15];
                    let data = r32(d, a + 16);
                    let v = if raw != 0xFFFF_FFFF {
                        s(raw)
                    } else {
                        match dtype {
                            0x03 => s(data),
                            0x10 => (data as i32).to_string(),
                            0x11 => format!("0x{data:x}"),
                            0x12 => (data != 0).to_string(),
                            0x01 => format!("@0x{data:08x}"),
                            _ => format!("0x{data:x}"),
                        }
                    };
                    attrs.push((an, v));
                }
                out.push(XmlElement { name, depth, attrs });
                depth += 1;
            }
            0x0103 => depth = depth.saturating_sub(1),
            _ => {}
        }
        p += size;
    }
    Ok(out)
}

/// Writes a minimal Android binary XML document. Elements are given as
/// (depth, name, attributes) in document order; attributes are android: attributes
/// with string values, except that values parsing as integers are written as ints.
pub fn write_axml(elements: &[(usize, &str, Vec<(&str, String)>)]) -> Vec<u8> {
    const NS: &str = "http://schemas.android.com/apk/res/android";
    // android attribute names first (to line up with the resource map)
    let mut strings: Vec<String> = Vec::new();
    let mut attr_names: Vec<&str> = Vec::new();
    for (_, _, attrs) in elements {
        for (n, _) in attrs {
            if !attr_names.contains(n) {
                attr_names.push(n);
            }
        }
    }
    for n in &attr_names {
        strings.push(n.to_string());
    }
    let mut intern = |s: &str, strings: &mut Vec<String>| -> u32 {
        if let Some(k) = strings.iter().position(|x| x == s) {
            return k as u32;
        }
        strings.push(s.to_string());
        (strings.len() - 1) as u32
    };
    let ns_uri = intern(NS, &mut strings);
    let ns_prefix = intern("android", &mut strings);
    let mut body: Vec<u8> = Vec::new();
    let chunk = |v: &mut Vec<u8>, ty: u16, hsize: u16, payload: &[u8]| {
        v.extend_from_slice(&ty.to_le_bytes());
        v.extend_from_slice(&hsize.to_le_bytes());
        v.extend_from_slice(&((8 + payload.len()) as u32).to_le_bytes());
        v.extend_from_slice(payload);
    };
    let mut ns_payload = Vec::new();
    for x in [1u32, 0xFFFF_FFFF, ns_prefix, ns_uri] {
        ns_payload.extend_from_slice(&x.to_le_bytes());
    }
    chunk(&mut body, 0x0100, 16, &ns_payload);
    let mut stack: Vec<u32> = Vec::new();
    let close = |body: &mut Vec<u8>, name: u32| {
        let mut pl = Vec::new();
        for x in [1u32, 0xFFFF_FFFF, 0xFFFF_FFFF, name] {
            pl.extend_from_slice(&x.to_le_bytes());
        }
        chunk(body, 0x0103, 16, &pl);
    };
    for (depth, name, attrs) in elements {
        while stack.len() > *depth {
            let n = stack.pop().unwrap();
            close(&mut body, n);
        }
        let name_idx = intern(name, &mut strings);
        let mut pl = Vec::new();
        for x in [1u32, 0xFFFF_FFFF, 0xFFFF_FFFF, name_idx] {
            pl.extend_from_slice(&x.to_le_bytes());
        }
        pl.extend_from_slice(&20u16.to_le_bytes());
        pl.extend_from_slice(&20u16.to_le_bytes());
        pl.extend_from_slice(&(attrs.len() as u16).to_le_bytes());
        pl.extend_from_slice(&[0; 6]);
        for (an, av) in attrs {
            let an_idx = attr_names.iter().position(|x| x == an).unwrap() as u32;
            pl.extend_from_slice(&ns_uri.to_le_bytes());
            pl.extend_from_slice(&an_idx.to_le_bytes());
            if let Ok(i) = av.parse::<i32>() {
                pl.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
                pl.extend_from_slice(&8u16.to_le_bytes());
                pl.push(0);
                pl.push(0x10);
                pl.extend_from_slice(&(i as u32).to_le_bytes());
            } else {
                let vi = intern(av, &mut strings);
                pl.extend_from_slice(&vi.to_le_bytes());
                pl.extend_from_slice(&8u16.to_le_bytes());
                pl.push(0);
                pl.push(0x03);
                pl.extend_from_slice(&vi.to_le_bytes());
            }
        }
        chunk(&mut body, 0x0102, 16, &pl);
        stack.push(name_idx);
    }
    while let Some(n) = stack.pop() {
        close(&mut body, n);
    }
    chunk(&mut body, 0x0101, 16, &ns_payload);
    // string pool (UTF-16)
    let mut sdata = Vec::new();
    let mut offs = Vec::new();
    for s in &strings {
        offs.push(sdata.len() as u32);
        let u: Vec<u16> = s.encode_utf16().collect();
        sdata.extend_from_slice(&(u.len() as u16).to_le_bytes());
        for c in u {
            sdata.extend_from_slice(&c.to_le_bytes());
        }
        sdata.extend_from_slice(&[0, 0]);
    }
    while sdata.len() % 4 != 0 {
        sdata.push(0);
    }
    let mut sp = Vec::new();
    sp.extend_from_slice(&(strings.len() as u32).to_le_bytes());
    sp.extend_from_slice(&0u32.to_le_bytes());
    sp.extend_from_slice(&0u32.to_le_bytes());
    sp.extend_from_slice(&((28 + 4 * offs.len()) as u32).to_le_bytes());
    sp.extend_from_slice(&0u32.to_le_bytes());
    for o in &offs {
        sp.extend_from_slice(&o.to_le_bytes());
    }
    sp.extend_from_slice(&sdata);
    let mut pool = Vec::new();
    chunk(&mut pool, 0x0001, 28, &sp);
    let mut rm = Vec::new();
    for n in &attr_names {
        let id = ATTR_IDS.iter().find(|(_, x)| x == n).map(|(i, _)| *i).unwrap_or(0);
        rm.extend_from_slice(&id.to_le_bytes());
    }
    let mut resmap = Vec::new();
    chunk(&mut resmap, 0x0180, 8, &rm);
    let mut all = Vec::new();
    all.extend_from_slice(&pool);
    all.extend_from_slice(&resmap);
    all.extend_from_slice(&body);
    let mut out = Vec::new();
    chunk(&mut out, 0x0003, 8, &all);
    out
}

// ------------------------------------------------------------------ APK summary

#[derive(Debug, Clone, PartialEq)]
pub enum AppKind {
    NativeActivity,
    Godot,
    /// Only Java/Kotlin (dex) code: needs a Dalvik/ART VM, which FerroDroid does not have yet.
    JavaOnly,
    /// Has native libraries but no entry point FerroDroid knows how to start.
    NativeUnknown,
}

#[derive(Debug, Clone)]
pub struct ApkInfo {
    pub package: String,
    pub version_name: String,
    pub min_sdk: Option<u32>,
    pub target_sdk: Option<u32>,
    pub label: String,
    pub activities: Vec<String>,
    pub native_lib_name: Option<String>,
    pub abis: Vec<String>,
    pub libs_arm64: Vec<String>,
    pub dex_files: Vec<(String, u64)>,
    pub asset_count: usize,
    pub asset_bytes: u64,
    pub kind: AppKind,
    pub main_lib: Option<String>,
    pub uncompressed_bytes: u64,
    pub file_count: usize,
}

pub struct Apk {
    pub zip: Zip,
    pub info: ApkInfo,
}

impl Apk {
    pub fn open(data: crate::blob::Blob) -> Result<Apk, String> {
        let zip = Zip::open(data)?;
        let manifest = zip.read_name("AndroidManifest.xml").ok_or("APK has no AndroidManifest.xml")?;
        let els = parse_axml(&manifest)?;
        let mut info = ApkInfo {
            package: String::new(),
            version_name: String::new(),
            min_sdk: None,
            target_sdk: None,
            label: String::new(),
            activities: Vec::new(),
            native_lib_name: None,
            abis: Vec::new(),
            libs_arm64: Vec::new(),
            dex_files: Vec::new(),
            asset_count: 0,
            asset_bytes: 0,
            kind: AppKind::JavaOnly,
            main_lib: None,
            uncompressed_bytes: zip.entries.iter().map(|e| e.size).sum(),
            file_count: zip.entries.len(),
        };
        let mut in_native_activity = false;
        let mut na_depth = 0;
        for e in &els {
            if in_native_activity && e.depth <= na_depth {
                in_native_activity = false;
            }
            match e.name.as_str() {
                "manifest" => {
                    info.package = e.attr("package").unwrap_or("").to_string();
                    info.version_name = e.attr("versionName").unwrap_or("").to_string();
                }
                "uses-sdk" => {
                    info.min_sdk = e.attr("minSdkVersion").and_then(|v| v.parse().ok());
                    info.target_sdk = e.attr("targetSdkVersion").and_then(|v| v.parse().ok());
                }
                "application" => info.label = e.attr("label").unwrap_or("").to_string(),
                "activity" | "activity-alias" => {
                    let n = e.attr("name").unwrap_or("").to_string();
                    if n == "android.app.NativeActivity" {
                        in_native_activity = true;
                        na_depth = e.depth;
                        info.native_lib_name.get_or_insert_with(|| "main".into());
                    }
                    info.activities.push(n);
                }
                "meta-data" if in_native_activity => {
                    if e.attr("name") == Some("android.app.lib_name") {
                        info.native_lib_name = e.attr("value").map(|s| s.to_string());
                    }
                }
                _ => {}
            }
        }
        for ent in &zip.entries {
            if let Some(rest) = ent.name.strip_prefix("lib/") {
                if let Some((abi, file)) = rest.split_once('/') {
                    if !info.abis.iter().any(|a| a == abi) {
                        info.abis.push(abi.to_string());
                    }
                    if abi == "arm64-v8a" && file.ends_with(".so") {
                        info.libs_arm64.push(file.to_string());
                    }
                }
            } else if ent.name.ends_with(".dex") && !ent.name.contains('/') {
                info.dex_files.push((ent.name.clone(), ent.size));
            } else if ent.name.starts_with("assets/") {
                info.asset_count += 1;
                info.asset_bytes += ent.size;
            }
        }
        if let Some(n) = &info.native_lib_name {
            info.kind = AppKind::NativeActivity;
            info.main_lib = Some(format!("lib{n}.so"));
        } else if info.libs_arm64.iter().any(|l| l == "libgodot_android.so") {
            info.kind = AppKind::Godot;
            info.main_lib = Some("libgodot_android.so".into());
        } else if !info.libs_arm64.is_empty() {
            info.kind = AppKind::NativeUnknown;
        }
        Ok(Apk { zip, info })
    }

    /// Lists the direct children (files and folders) of an assets/ folder.
    pub fn asset_children(&self, dir: &str) -> Vec<String> {
        let prefix = if dir.is_empty() { "assets/".to_string() } else { format!("assets/{}/", dir.trim_end_matches('/')) };
        let mut out: Vec<String> = Vec::new();
        for e in &self.zip.entries {
            if let Some(rest) = e.name.strip_prefix(&prefix) {
                let first = rest.split('/').next().unwrap_or("");
                if !first.is_empty() && !out.iter().any(|x| x == first) {
                    out.push(first.to_string());
                }
            }
        }
        out
    }
}
