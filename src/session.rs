//! One emulated run: builds the machine for an APK (or a bare .so / static ELF),
//! drives it, injects input, and collects metrics into a JSON report.

use crate::blob::Blob;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Instant;

use serde_json::{json, Value};

use crate::apk::{Apk, AppKind};
use crate::hle::{self, AppConfig, InputEvent, Runtime};
use crate::machine::{Machine, Stop};
use crate::profile::{self, Profile};

#[derive(Clone, Debug)]
pub struct ScheduledInput {
    /// device time (seconds since start) at which to inject
    pub at_s: f64,
    pub ev: InputEvent,
}

#[derive(Clone, Debug)]
pub struct RunOptions {
    pub profile: String,
    /// stop after this many presented frames (0 = no limit)
    pub frames: u64,
    /// stop after this much emulated device time
    pub max_device_s: f64,
    /// stop after this much host (wall-clock) time
    pub max_host_s: f64,
    pub vsync: bool,
    pub args: Vec<String>,
    pub entry: String,
    pub echo_log: bool,
    pub input: Vec<ScheduledInput>,
    pub data_root: Option<PathBuf>,
    pub extra_libs: Vec<PathBuf>,
    pub thermal: bool,
}

impl Default for RunOptions {
    fn default() -> Self {
        RunOptions {
            profile: "moto-g60s".into(),
            frames: 0,
            max_device_s: 10.0,
            max_host_s: 600.0,
            vsync: true,
            args: Vec::new(),
            entry: String::new(),
            echo_log: false,
            input: Vec::new(),
            data_root: None,
            extra_libs: Vec::new(),
            thermal: true,
        }
    }
}

pub struct Session {
    pub m: Machine,
    pub opts: RunOptions,
    pub target: String,
    pub apk_info: Option<crate::apk::ApkInfo>,
    pub host_start: Instant,
    pub host_cpu_start: f64,
    pub stop: Option<Stop>,
    pub stop_reason: String,
    input_next: usize,
}

pub enum Target {
    Apk(Blob),
    SharedObject(String, Vec<u8>),
    StaticElf(Vec<u8>),
}

pub fn detect(path: &str, data: Blob) -> Result<Target, String> {
    if data.starts_with(b"PK") {
        Ok(Target::Apk(data))
    } else if data.starts_with(b"\x7fELF") {
        let elf = crate::elf::Elf::parse(data.to_vec())?;
        let has_interp = elf.phdrs.iter().any(|p| p.ty == 3);
        let is_so = elf.ty == crate::elf::ET_DYN && elf.phdrs.iter().any(|p| p.ty == 2) && (has_interp || elf.entry == 0 || path.ends_with(".so"));
        let name = path.rsplit('/').next().unwrap_or(path).to_string();
        if is_so {
            Ok(Target::SharedObject(name, elf.data))
        } else {
            Ok(Target::StaticElf(elf.data))
        }
    } else {
        Err(format!("{path}: not an APK, a shared object or an ELF executable"))
    }
}

/// Host process CPU time (user+system) in seconds.
pub fn host_cpu_seconds() -> f64 {
    #[cfg(target_os = "linux")]
    {
        if let Ok(s) = std::fs::read_to_string("/proc/self/stat") {
            if let Some(rest) = s.rsplit(')').next() {
                let f: Vec<&str> = rest.split_whitespace().collect();
                if f.len() > 13 {
                    let ut: f64 = f[11].parse().unwrap_or(0.0);
                    let st: f64 = f[12].parse().unwrap_or(0.0);
                    return (ut + st) / 100.0;
                }
            }
        }
    }
    0.0
}

/// (current RSS, peak RSS) of this process in KiB.
pub fn host_rss_kib() -> (u64, u64) {
    let mut cur = 0;
    let mut peak = 0;
    #[cfg(target_os = "linux")]
    if let Ok(s) = std::fs::read_to_string("/proc/self/status") {
        for l in s.lines() {
            let v = || l.split_whitespace().nth(1).and_then(|x| x.parse().ok()).unwrap_or(0);
            if l.starts_with("VmRSS:") {
                cur = v();
            } else if l.starts_with("VmHWM:") {
                peak = v();
            }
        }
    }
    (cur, peak)
}

/// Resident memory split into the emulator's own memory (anonymous) and
/// pages of mapped files such as the APK, which the OS can drop at any time.
pub fn host_rss_split_kib() -> (u64, u64) {
    let (mut anon, mut file) = (0, 0);
    #[cfg(target_os = "linux")]
    if let Ok(s) = std::fs::read_to_string("/proc/self/status") {
        for l in s.lines() {
            let v = || l.split_whitespace().nth(1).and_then(|x| x.parse().ok()).unwrap_or(0);
            if l.starts_with("RssAnon:") {
                anon = v();
            } else if l.starts_with("RssFile:") {
                file = v();
            }
        }
    }
    (anon, file)
}

impl Session {
    pub fn new(path: &str, data: Blob, opts: RunOptions) -> Result<Session, String> {
        let prof: Profile = profile::find(&opts.profile).ok_or_else(|| format!("unknown profile \"{}\" (see `ferrodroid profiles`)", opts.profile))?;
        let mut m = Machine::new(prof);
        m.echo_stdout = opts.echo_log;
        m.thermal = opts.thermal;
        let target = detect(path, data)?;
        let mut apk_info = None;
        match target {
            Target::StaticElf(bytes) => {
                m.load_static(bytes, &[path.to_string()], &["HOME=/".into()])?;
            }
            Target::SharedObject(name, bytes) => {
                let app = AppConfig {
                    kind: 3,
                    main_lib: name.clone(),
                    package: "com.ferrodroid.so".into(),
                    data_dir: "/data/user/0/com.ferrodroid.so/files".into(),
                    entry: opts.entry.clone(),
                    args: opts.args.clone(),
                    frames: opts.frames,
                };
                Runtime::boot(&mut m, app, None)?;
                let r = hle::runtime_mut(&mut m).unwrap();
                r.extra_libs.insert(name, Rc::new(bytes));
            }
            Target::Apk(bytes) => {
                let apk = Apk::open(bytes)?;
                let info = apk.info.clone();
                let kind = match info.kind {
                    AppKind::NativeActivity | AppKind::Godot => hle::app_kind_code(&info.kind),
                    AppKind::JavaOnly => {
                        return Err(format!(
                            "{}: this APK has only Java/Kotlin code ({} dex file(s)). FerroDroid runs native (NDK) code; a Dalvik/ART VM is not implemented yet.",
                            info.package,
                            info.dex_files.len()
                        ))
                    }
                    AppKind::NativeUnknown => {
                        if opts.entry.is_empty() {
                            return Err(format!(
                                "{}: has native libraries but no NativeActivity and is not a Godot app; its entry point is in Java, which FerroDroid can't run yet. Use --lib and --entry to call a native function directly.",
                                info.package
                            ));
                        }
                        3
                    }
                };
                // Godot exports keep their command line in assets/_cl_
                // (int32 count, then int32 length + utf8 per argument).
                let mut args = Vec::new();
                if info.kind == AppKind::Godot {
                    if let Some(cl) = apk.zip.read_name("assets/_cl_") {
                        args = parse_godot_cl(&cl);
                    }
                }
                args.extend(opts.args.iter().cloned());
                let main_lib = if kind == 3 {
                    info.libs_arm64.first().cloned().unwrap_or_default()
                } else {
                    info.main_lib.clone().unwrap_or_default()
                };
                let app = AppConfig {
                    kind,
                    main_lib,
                    package: info.package.clone(),
                    data_dir: format!("/data/user/0/{}/files", info.package),
                    entry: opts.entry.clone(),
                    args,
                    frames: opts.frames,
                };
                Runtime::boot(&mut m, app, Some(Rc::new(apk)))?;
                apk_info = Some(info);
            }
        }
        if let Some(r) = hle::runtime_mut(&mut m) {
            r.echo_logcat = opts.echo_log;
            r.vsync = opts.vsync;
            for p in &opts.extra_libs {
                let name = p.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                let b = std::fs::read(p).map_err(|e| format!("{}: {e}", p.display()))?;
                r.extra_libs.insert(name, Rc::new(b));
            }
        }
        let root = match &opts.data_root {
            Some(r) => r.clone(),
            None => std::env::temp_dir().join(format!("ferrodroid-{}-{}", std::process::id(), m.profile.id)),
        };
        let _ = std::fs::create_dir_all(&root);
        m.rootfs = Some(root);
        Ok(Session {
            m,
            opts,
            target: path.to_string(),
            apk_info,
            host_start: Instant::now(),
            host_cpu_start: host_cpu_seconds(),
            stop: None,
            stop_reason: String::new(),
            input_next: 0,
        })
    }

    pub fn device_s(&self) -> f64 {
        self.m.device_time_ns() / 1e9
    }

    /// Runs up to `chunk` guest instructions. Returns true when the run is over.
    pub fn step(&mut self, chunk: u64) -> bool {
        if self.stop.is_some() {
            return true;
        }
        // scheduled input
        while self.input_next < self.opts.input.len() && self.opts.input[self.input_next].at_s <= self.device_s() {
            let ev = self.opts.input[self.input_next].ev;
            self.inject(ev);
            self.input_next += 1;
        }
        let r = self.m.run(chunk);
        let over = match &r {
            Stop::Budget => {
                if self.opts.max_device_s > 0.0 && self.device_s() >= self.opts.max_device_s {
                    self.stop_reason = format!("device time limit ({} s) reached", self.opts.max_device_s);
                    true
                } else if self.host_start.elapsed().as_secs_f64() >= self.opts.max_host_s {
                    self.stop_reason = format!("host time limit ({} s) reached", self.opts.max_host_s);
                    true
                } else {
                    false
                }
            }
            Stop::Paused => {
                let done = hle::runtime(&self.m).map(|r| r.stop).unwrap_or(true);
                if done {
                    self.stop_reason = format!("{} frames presented", self.opts.frames);
                }
                done
            }
            Stop::Exited(c) => {
                self.stop_reason = format!("app exited with code {c}");
                true
            }
            Stop::Deadlock => {
                self.stop_reason = "all app threads are blocked (deadlock or waiting for something FerroDroid doesn't provide)".into();
                true
            }
            Stop::Crash(e) => {
                self.stop_reason = format!("crash: {e}");
                true
            }
        };
        if over {
            self.stop = Some(r);
        }
        over
    }

    pub fn stop_reason(&self) -> &str {
        &self.stop_reason
    }
    pub fn stop_reason_opt(&self) -> Option<&str> {
        if self.stop.is_some() {
            Some(&self.stop_reason)
        } else {
            None
        }
    }
    pub fn profile(&self) -> &Profile {
        &self.m.profile
    }
    pub fn frames_presented(&self) -> usize {
        hle::runtime(&self.m).map(|r| r.frames.len()).unwrap_or(0)
    }
    /// Device CPU time the app spent on its latest frame.
    pub fn last_frame_cpu_ms(&self) -> Option<f64> {
        hle::runtime(&self.m).and_then(|r| r.frames.last()).map(|f| f.work_ns / 1e6)
    }
    pub fn logcat_tail(&self, n: usize) -> Vec<String> {
        hle::runtime(&self.m).map(|r| r.logcat.iter().rev().take(n).rev().cloned().collect()).unwrap_or_default()
    }

    pub fn run_to_end(&mut self) {
        while !self.step(5_000_000) {}
    }

    pub fn inject(&mut self, ev: InputEvent) {
        if let Some(r) = hle::runtime_mut(&mut self.m) {
            r.input.push_back(ev);
        }
    }

    pub fn tap(&mut self, x: f32, y: f32) {
        self.inject(InputEvent { ty: 2, action: 0, keycode: 0, x, y });
        self.inject(InputEvent { ty: 2, action: 1, keycode: 0, x, y });
    }

    pub fn last_frame(&self) -> Option<&(u32, u32, Vec<u8>)> {
        hle::runtime(&self.m).and_then(|r| r.last_frame.as_ref())
    }

    pub fn screenshot_png(&self) -> Option<Vec<u8>> {
        self.last_frame().map(|(w, h, px)| crate::png::encode_rgba(*w, *h, px))
    }

    pub fn report(&self) -> Value {
        let m = &self.m;
        let host_s = self.host_start.elapsed().as_secs_f64();
        let host_cpu = host_cpu_seconds() - self.host_cpu_start;
        let (rss, peak) = host_rss_kib();
        let r = hle::runtime(m);
        let mut frames_json = json!(null);
        if let Some(r) = r {
            let f = &r.frames;
            if f.len() >= 2 {
                let mut iv: Vec<f64> = f.windows(2).map(|w| (w[1].t_ns - w[0].t_ns) / 1e6).collect();
                let mut work: Vec<f64> = f.iter().skip(1).map(|x| x.work_ns / 1e6).collect();
                let span_ms = (f[f.len() - 1].t_ns - f[0].t_ns) / 1e6;
                let period = 1000.0 / m.profile.refresh_hz as f64;
                let janky = iv.iter().filter(|&&x| x > period * 1.5).count();
                iv.sort_by(|a, b| a.partial_cmp(b).unwrap());
                work.sort_by(|a, b| a.partial_cmp(b).unwrap());
                let pct = |v: &Vec<f64>, p: f64| v[((v.len() - 1) as f64 * p).round() as usize];
                frames_json = json!({
                    "presented": f.len(),
                    "avg_fps": (f.len() - 1) as f64 / (span_ms / 1000.0),
                    "frame_interval_ms": {"p50": pct(&iv, 0.5), "p95": pct(&iv, 0.95), "p99": pct(&iv, 0.99), "max": iv[iv.len()-1]},
                    "frame_cpu_ms": {"p50": pct(&work, 0.5), "p95": pct(&work, 0.95), "p99": pct(&work, 0.99), "max": work[work.len()-1]},
                    "janky_frames": janky,
                    "first_frame_ms": f[0].t_ns / 1e6,
                    "vsync": r.vsync,
                });
            } else {
                frames_json = json!({"presented": f.len()});
            }
        }
        let counts = m.instructions_by_class();
        let mix: serde_json::Map<String, Value> =
            crate::cpu::class::NAMES.iter().zip(counts.iter()).map(|(n, c)| (n.to_string(), json!(c))).collect();
        let threads: Vec<Value> = m
            .threads
            .iter()
            .map(|t| {
                let mut j = json!({"tid": t.tid, "cluster": m.profile.clusters[t.core.min(m.profile.clusters.len()-1)].name, "busy_ms": t.busy_ns / 1e6, "device_ms": t.vtime / 1e6, "state": format!("{:?}", t.state)});
                if std::env::var_os("FERRODROID_BACKTRACE").is_some() {
                    let name = |a: u64| crate::hle::symbolize(m, a).unwrap_or_else(|| format!("{a:#x}"));
                    let mut bt = vec![name(t.cpu.pc), name(t.cpu.x[30])];
                    let mut fp = t.cpu.x[29];
                    for _ in 0..24 {
                        if fp == 0 || fp & 7 != 0 { break; }
                        let (Ok(nfp), Ok(lr)) = (m.mem.r64(fp), m.mem.r64(fp + 8)) else { break };
                        if lr == 0 { break; }
                        bt.push(name(lr));
                        if nfp <= fp { break; }
                        fp = nfp;
                    }
                    j["backtrace"] = json!(bt);
                }
                j
            })
            .collect();
        let mut out = json!({
            "ferrodroid": env!("CARGO_PKG_VERSION"),
            "target": self.target,
            "profile": m.profile.id,
            "device": m.profile.name,
            "result": self.stop_reason,
            "ok": matches!(self.stop, Some(Stop::Exited(0)) | Some(Stop::Paused) | Some(Stop::Budget)),
            "device_time_s": self.device_s(),
            "thermal": {"modelled": m.thermal, "lowest_clock_fraction": m.min_freq_factor},
            "estimate_note": "Times are estimates from an instruction-cost model of this phone's CPU cores, not measurements on the phone. Calibration factor in 'profile.calibration'.",
            "frames": frames_json,
            "guest": {
                "instructions": m.total_insns,
                "instruction_mix": mix,
                "threads": threads,
                "peak_mapped_mb": m.peak_mapped as f64 / 1048576.0,
            },
            "host": {
                "wall_s": host_s,
                "cpu_s": host_cpu,
                "cpu_pct_of_one_core": if host_s > 0.0 { 100.0 * host_cpu / host_s } else { 0.0 },
                "rss_mb": rss as f64 / 1024.0,
                "peak_rss_mb": peak as f64 / 1024.0,
                "rss_own_mb": host_rss_split_kib().0 as f64 / 1024.0,
                "rss_mapped_files_mb": host_rss_split_kib().1 as f64 / 1024.0,
                "guest_mips": m.total_insns as f64 / host_s.max(1e-9) / 1e6,
            },
            "profile_detail": m.profile.to_json(),
        });
        if !m.profile.android {
            out["warning"] = json!(m.profile.notes);
        }
        if let Some(info) = &self.apk_info {
            out["apk"] = json!({
                "package": info.package, "version": info.version_name, "kind": format!("{:?}", info.kind),
                "main_lib": info.main_lib, "abis": info.abis, "libs": info.libs_arm64,
                "min_sdk": info.min_sdk, "target_sdk": info.target_sdk,
            });
        }
        if let Some(r) = r {
            out["libraries"] = json!(r.libs.iter().map(|l| json!({"name": l.name, "base": format!("{:#x}", l.base), "size": l.end - l.base})).collect::<Vec<_>>());
            out["imports"] = json!({
                "bound": r.imports_bound,
                "missing_bound": r.missing_bound.len(),
                "missing_list": r.missing_bound.keys().collect::<Vec<_>>(),
                "missing_called": r.missing,
            });
            out["load_errors"] = json!(r.load_errors);
            out["marks"] = json!(r.marks.iter().map(|(n, t, i)| json!({"mark": n, "device_ms": t / 1e6, "instructions": i})).collect::<Vec<_>>());
            if !r.java_calls.is_empty() {
                out["java_calls"] = json!(r.java_calls);
            }
            let tail: Vec<&String> = r.logcat.iter().rev().take(40).collect::<Vec<_>>().into_iter().rev().collect();
            out["logcat_tail"] = json!(tail);
            out["logcat_lines"] = json!(r.logcat.len());
            if let Some((a, b)) = r.exit_reason {
                out["exit_reason"] = json!([a, b]);
            }
        }
        out
    }
}

/// Parses Godot's exported command line file (assets/_cl_).
pub fn parse_godot_cl(d: &[u8]) -> Vec<String> {
    let rd = |o: usize| d.get(o..o + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize);
    let mut out = Vec::new();
    let Some(n) = rd(0) else { return out };
    let mut o = 4;
    for _ in 0..n.min(256) {
        let Some(len) = rd(o) else { break };
        o += 4;
        let Some(b) = d.get(o..o + len) else { break };
        out.push(String::from_utf8_lossy(b).into_owned());
        o += len;
    }
    out
}
