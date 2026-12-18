//! Host implementations of the Java methods that native code calls through
//! JNI. There is no Java VM: each call arrives with its class, name, signature
//! and decoded arguments, and the handful of Java classes that games actually
//! depend on are implemented here (Godot's file and directory access over the
//! APK's assets and the app's storage, device info). Everything else returns
//! 0/null/false and is counted in the report.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::rc::Rc;

use super::Runtime;
use crate::machine::Machine;

pub const JR_NULL: u64 = 0;
pub const JR_VALUE: u64 = 1;
pub const JR_STRING: u64 = 2;
pub const JR_EMPTY_ARRAY: u64 = 3;
pub const JR_STRING_ARRAY: u64 = 5;

pub enum JFile {
    Asset { data: Rc<Vec<u8>>, pos: u64 },
    Host { file: std::fs::File, eof: bool },
}

#[derive(Default)]
pub struct JavaState {
    files: HashMap<i64, JFile>,
    dirs: HashMap<i64, (Vec<(String, bool)>, usize)>,
    next_id: i64,
}

/// Guest jobject layout (runtime/rt.c `struct jobj`).
fn jobj_kind(m: &Machine, o: u64) -> i32 {
    if o == 0 {
        return 0;
    }
    m.mem.r32(o).unwrap_or(0) as i32
}
fn jstring(m: &Machine, o: u64) -> Option<String> {
    if jobj_kind(m, o) != 2 {
        return None;
    }
    Some(m.mem.cstr_lossy(m.mem.r64(o + 16).ok()?))
}
/// (data pointer, length) of a guest byte array / direct ByteBuffer.
fn jbuffer(m: &Machine, o: u64) -> Option<(u64, u64)> {
    if jobj_kind(m, o) != 3 {
        return None;
    }
    let len = m.mem.r32(o + 4).ok()? as i32;
    let data = m.mem.r64(o + 24).ok()?;
    Some((data, len.max(0) as u64))
}

fn asset_path(p: &str) -> String {
    let p = p.strip_prefix("res://").unwrap_or(p);
    let p = p.strip_prefix("/android_asset/").unwrap_or(p);
    p.trim_start_matches('/').trim_end_matches('/').to_string()
}

/// Host folder backing an app-storage path (inside the run's data folder).
pub fn host_path(m: &Machine, guest: &str) -> Option<PathBuf> {
    let root = m.rootfs.as_ref()?;
    let rel = guest.strip_prefix("user://").unwrap_or(guest).trim_start_matches('/');
    if rel.split('/').any(|c| c == "..") {
        return None;
    }
    Some(root.join(rel))
}

fn is_asset_access(kind: i64, path: &str) -> bool {
    kind == 0 || path.starts_with("res://") || path.starts_with("/android_asset/")
}

pub struct Ret {
    pub kind: u64,
    pub value: u64,
    pub text: String,
}
impl Ret {
    fn null() -> Ret {
        Ret { kind: JR_NULL, value: 0, text: String::new() }
    }
    fn int(v: i64) -> Ret {
        Ret { kind: JR_VALUE, value: v as u64, text: String::new() }
    }
    fn bool(b: bool) -> Ret {
        Ret::int(b as i64)
    }
    fn string(s: impl Into<String>) -> Ret {
        Ret { kind: JR_STRING, value: 0, text: s.into() }
    }
    fn strings(v: &[String]) -> Ret {
        let mut t = String::new();
        for s in v {
            t.push_str(s);
            t.push('\n');
        }
        Ret { kind: JR_STRING_ARRAY, value: 0, text: t }
    }
    fn float(f: f64) -> Ret {
        Ret { kind: JR_VALUE, value: f.to_bits(), text: String::new() }
    }
}

fn ret_type(sig: &str) -> &str {
    sig.rsplit(')').next().unwrap_or("V")
}

/// Handles one Java call. `args` are already decoded (ints/longs as values,
/// floats/doubles as f64 bits, objects as guest jobject pointers).
pub fn call(m: &mut Machine, r: &mut Runtime, cls: &str, name: &str, sig: &str, args: &[u64]) -> Ret {
    let a = |k: usize| args.get(k).copied().unwrap_or(0);
    let ai = |k: usize| a(k) as i64 as i32 as i64;
    let s = |m: &Machine, k: usize| jstring(m, a(k)).unwrap_or_default();
    let short = cls.rsplit('/').next().unwrap_or(cls);
    // Godot's handlers come with and without a leading access-type int.
    let int_first = sig.starts_with("(I");
    let (kind_arg, p0) = if int_first { (ai(0), 1) } else { (-1, 0) };
    let apk = r.apk.clone();
    let st = &mut r.java;
    match (short, name) {
        // ------------------------------------------------ Godot DirectoryAccessHandler
        ("DirectoryAccessHandler", "fileExists") | ("DirectoryAccessHandler", "dirExists") => {
            let (kind, p) = (kind_arg, s(m, p0));
            let want_dir = name == "dirExists";
            if is_asset_access(kind, &p) {
                let ap = asset_path(&p);
                let Some(apk) = apk else { return Ret::bool(false) };
                if want_dir {
                    Ret::bool(ap.is_empty() || !apk.asset_children(&ap).is_empty())
                } else {
                    Ret::bool(apk.zip.get(&format!("assets/{ap}")).is_some())
                }
            } else {
                let hp = host_path(m, &p);
                Ret::bool(hp.map_or(false, |h| if want_dir { h.is_dir() } else { h.is_file() }))
            }
        }
        ("DirectoryAccessHandler", "dirOpen") => {
            let (kind, p) = (kind_arg, s(m, p0));
            let entries: Option<Vec<(String, bool)>> = if is_asset_access(kind, &p) {
                apk.and_then(|apk| {
                    let ap = asset_path(&p);
                    let ch = apk.asset_children(&ap);
                    if ch.is_empty() && !ap.is_empty() {
                        return None;
                    }
                    Some(
                        ch.into_iter()
                            .map(|c| {
                                let full = if ap.is_empty() { format!("assets/{c}") } else { format!("assets/{ap}/{c}") };
                                let is_dir = apk.zip.get(&full).is_none();
                                (c, is_dir)
                            })
                            .collect(),
                    )
                })
            } else {
                host_path(m, &p).and_then(|h| std::fs::read_dir(h).ok()).map(|rd| {
                    rd.flatten().map(|e| (e.file_name().to_string_lossy().into_owned(), e.path().is_dir())).collect()
                })
            };
            match entries {
                Some(mut v) => {
                    v.sort();
                    st.next_id += 1;
                    st.dirs.insert(st.next_id, (v, 0));
                    Ret::int(st.next_id)
                }
                None => Ret::int(-1),
            }
        }
        ("DirectoryAccessHandler", "dirNext") => {
            let id = ai(1);
            match st.dirs.get_mut(&id) {
                Some((v, k)) if *k < v.len() => {
                    *k += 1;
                    Ret::string(v[*k - 1].0.clone())
                }
                _ => Ret::string(""),
            }
        }
        ("DirectoryAccessHandler", "dirIsDir") => {
            let id = ai(1);
            Ret::bool(st.dirs.get(&id).map_or(false, |(v, k)| *k > 0 && v[*k - 1].1))
        }
        ("DirectoryAccessHandler", "isCurrentHidden") => {
            let id = ai(1);
            Ret::bool(st.dirs.get(&id).map_or(false, |(v, k)| *k > 0 && v[*k - 1].0.starts_with('.')))
        }
        ("DirectoryAccessHandler", "dirClose") => {
            st.dirs.remove(&ai(1));
            Ret::null()
        }
        ("DirectoryAccessHandler", "getDriveCount") => Ret::int(0),
        ("DirectoryAccessHandler", "getDrive") => Ret::string(""),
        ("DirectoryAccessHandler", "getSpaceLeft") => Ret::int(8 << 30),
        ("DirectoryAccessHandler", "makeDir") => {
            let (kind, p) = (kind_arg, s(m, p0));
            if is_asset_access(kind, &p) {
                return Ret::bool(false);
            }
            Ret::bool(host_path(m, &p).map_or(false, |h| std::fs::create_dir_all(h).is_ok()))
        }
        ("DirectoryAccessHandler", "remove") => {
            let (kind, p) = (kind_arg, s(m, p0));
            if is_asset_access(kind, &p) {
                return Ret::bool(false);
            }
            Ret::bool(host_path(m, &p).map_or(false, |h| std::fs::remove_file(&h).or_else(|_| std::fs::remove_dir(&h)).is_ok()))
        }
        ("DirectoryAccessHandler", "rename") => {
            let (kind, from, to) = (kind_arg, s(m, p0), s(m, p0 + 1));
            if is_asset_access(kind, &from) {
                return Ret::bool(false);
            }
            match (host_path(m, &from), host_path(m, &to)) {
                (Some(f), Some(t)) => Ret::bool(std::fs::rename(f, t).is_ok()),
                _ => Ret::bool(false),
            }
        }
        // ------------------------------------------------ Godot FileAccessHandler
        ("FileAccessHandler", "fileExists") => {
            let p = s(m, 0);
            if is_asset_access(-1, &p) {
                Ret::bool(apk.map_or(false, |a| a.zip.get(&format!("assets/{}", asset_path(&p))).is_some()))
            } else {
                Ret::bool(host_path(m, &p).map_or(false, |h| h.is_file()))
            }
        }
        ("FileAccessHandler", "fileOpen") => {
            // fileOpen(String path, int modeFlags) or fileOpen(String, FileAccessFlags)
            let p = s(m, 0);
            let mode = ai(1);
            // Godot ModeFlags: READ=1 WRITE=2 READ_WRITE=3 WRITE_READ=7
            let write = mode & 2 != 0;
            let f = if is_asset_access(-1, &p) {
                if write {
                    None
                } else {
                    apk.and_then(|a| a.zip.read_name(&format!("assets/{}", asset_path(&p)))).map(|d| JFile::Asset { data: Rc::new(d), pos: 0 })
                }
            } else {
                host_path(m, &p).and_then(|h| {
                    if write {
                        if let Some(d) = h.parent() {
                            let _ = std::fs::create_dir_all(d);
                        }
                    }
                    let mut o = std::fs::OpenOptions::new();
                    o.read(mode & 1 != 0 || mode == 7).write(write);
                    if mode == 2 || mode == 7 {
                        o.create(true).truncate(true);
                    }
                    o.open(h).ok().map(|file| JFile::Host { file, eof: false })
                })
            };
            match f {
                Some(f) => {
                    st.next_id += 1;
                    st.files.insert(st.next_id, f);
                    Ret::int(st.next_id)
                }
                None => Ret::int(-1), // FILE_NOT_FOUND
            }
        }
        ("FileAccessHandler", "fileClose") => {
            st.files.remove(&ai(0));
            Ret::null()
        }
        ("FileAccessHandler", "fileGetSize") => match st.files.get_mut(&ai(0)) {
            Some(JFile::Asset { data, .. }) => Ret::int(data.len() as i64),
            Some(JFile::Host { file, .. }) => Ret::int(file.metadata().map(|x| x.len() as i64).unwrap_or(0)),
            None => Ret::int(0),
        },
        ("FileAccessHandler", "fileGetPosition") => match st.files.get_mut(&ai(0)) {
            Some(JFile::Asset { pos, .. }) => Ret::int(*pos as i64),
            Some(JFile::Host { file, .. }) => Ret::int(file.stream_position().map(|x| x as i64).unwrap_or(0)),
            None => Ret::int(0),
        },
        ("FileAccessHandler", "isFileEof") => match st.files.get_mut(&ai(0)) {
            Some(JFile::Asset { data, pos }) => Ret::bool(*pos >= data.len() as u64),
            Some(JFile::Host { eof, .. }) => Ret::bool(*eof),
            None => Ret::bool(true),
        },
        ("FileAccessHandler", "fileSeek") | ("FileAccessHandler", "fileSeekFromEnd") => {
            let from_end = name == "fileSeekFromEnd";
            let off = a(1) as i64;
            match st.files.get_mut(&ai(0)) {
                Some(JFile::Asset { data, pos }) => {
                    let p = if from_end { data.len() as i64 + off } else { off };
                    *pos = p.clamp(0, data.len() as i64) as u64;
                }
                Some(JFile::Host { file, eof }) => {
                    let _ = file.seek(if from_end { SeekFrom::End(off) } else { SeekFrom::Start(off.max(0) as u64) });
                    *eof = false;
                }
                None => {}
            }
            Ret::null()
        }
        ("FileAccessHandler", "fileRead") => {
            let Some((dst, cap)) = jbuffer(m, a(1)) else { return Ret::int(-1) };
            let mut buf = vec![0u8; cap as usize];
            let n = match st.files.get_mut(&ai(0)) {
                Some(JFile::Asset { data, pos }) => {
                    let start = (*pos as usize).min(data.len());
                    let n = (data.len() - start).min(buf.len());
                    buf[..n].copy_from_slice(&data[start..start + n]);
                    *pos += n as u64;
                    n
                }
                Some(JFile::Host { file, eof }) => {
                    let mut got = 0;
                    while got < buf.len() {
                        match file.read(&mut buf[got..]) {
                            Ok(0) => {
                                *eof = true;
                                break;
                            }
                            Ok(k) => got += k,
                            Err(_) => break,
                        }
                    }
                    got
                }
                None => return Ret::int(-1),
            };
            let _ = m.mem.write_bytes(dst, &buf[..n]);
            Ret::int(n as i64)
        }
        ("FileAccessHandler", "fileWrite") => {
            let Some((src, len)) = jbuffer(m, a(1)) else { return Ret::bool(false) };
            let data = m.mem.read_bytes(src, len).unwrap_or_default();
            match st.files.get_mut(&ai(0)) {
                Some(JFile::Host { file, .. }) => Ret::bool(file.write_all(&data).is_ok()),
                _ => Ret::bool(false),
            }
        }
        ("FileAccessHandler", "fileFlush") => {
            if let Some(JFile::Host { file, .. }) = st.files.get_mut(&ai(0)) {
                let _ = file.flush();
            }
            Ret::null()
        }
        ("FileAccessHandler", "setFileLength") | ("FileAccessHandler", "fileResize") => match st.files.get_mut(&ai(0)) {
            Some(JFile::Host { file, .. }) => Ret::int(if file.set_len(a(1)).is_ok() { 0 } else { 1 }),
            _ => Ret::int(1),
        },
        ("FileAccessHandler", "fileLastModified") | ("FileAccessHandler", "fileLastAccessed") => {
            let p = s(m, 0);
            let t = host_path(m, &p)
                .and_then(|h| h.metadata().ok())
                .and_then(|md| md.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            Ret::int(t)
        }
        ("FileAccessHandler", "fileSize") => {
            let p = s(m, 0);
            Ret::int(host_path(m, &p).and_then(|h| h.metadata().ok()).map(|md| md.len() as i64).unwrap_or(-1))
        }
        // ------------------------------------------------ Godot native bridge / IO
        ("GodotNativeBridge", "getGDExtensionConfigFiles") | ("Godot", "getGDExtensionConfigFiles") => {
            let v: Vec<String> = apk
                .map(|a| {
                    a.zip
                        .entries
                        .iter()
                        .filter(|e| e.name.starts_with("assets/") && e.name.ends_with(".gdextension"))
                        .map(|e| format!("res://{}", &e.name["assets/".len()..]))
                        .collect()
                })
                .unwrap_or_default();
            Ret::strings(&v)
        }
        (_, "forceQuit") | (_, "onGodotTerminating") => {
            r.stop = true;
            Ret::bool(true)
        }
        (_, "getModel") => Ret::string(m.profile.name.trim_start_matches(&format!("{} ", m.profile.maker)).to_string()),
        (_, "getManufacturer") => Ret::string(m.profile.maker.clone()),
        (_, "getScreenDPI") => Ret::int(m.profile.dpi as i64),
        (_, "getScaledDensity") | (_, "getScreenDensity") => Ret::float(m.profile.dpi as f64 / 160.0),
        (_, "getScreenRefreshRate") => Ret::float(m.profile.refresh_hz as f64),
        (_, "getLocale") => Ret::string("en_US"),
        (_, "getUniqueID") => Ret::string(format!("ferrodroid-{}", m.profile.id)),
        (_, "getSystemDir") => Ret::string(format!("/storage/emulated/0/{}", "Documents")),
        (_, "getCacheDir") => Ret::string(format!("/data/user/0/{}/cache", r.app.package)),
        (_, "getTempDir") => Ret::string(format!("/data/user/0/{}/cache", r.app.package)),
        (_, n) if (n.contains("Dir") || n.contains("Path")) && ret_type(sig) == "Ljava/lang/String;" => Ret::string(r.app.data_dir.clone()),
        _ => {
            let rt_ty = ret_type(sig);
            if rt_ty.starts_with('[') {
                Ret { kind: JR_EMPTY_ARRAY, value: 0, text: String::new() }
            } else if rt_ty == "Ljava/lang/String;" {
                Ret::string("")
            } else {
                Ret::null()
            }
        }
    }
}
