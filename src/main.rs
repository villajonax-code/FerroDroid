mod apk;
mod blob;
mod cpu;
mod elf;
mod hle;
mod machine;
mod mem;
mod png;
mod profile;
mod session;
mod ui;

use serde_json::{json, Value};
use session::{RunOptions, ScheduledInput, Session};

const USAGE: &str = "FerroDroid - lightweight Android app/game emulator for testing and performance estimates

USAGE:
  ferrodroid profiles [--category low|mid|high|flagship|baja|media|alta|tope] [--json]
                                                   list device profiles
  ferrodroid inspect <app.apk>                     what the APK is and whether FerroDroid can run it
  ferrodroid run <app.apk|lib.so|elf> [options]    run it and print a JSON report
  ferrodroid pack <out.apk> --lib libmain.so [--assets DIR] [--package P] [--label L]
                                                   wrap a NativeActivity .so into a test APK
  ferrodroid serve                                 JSON-RPC over stdin/stdout (for agents)

RUN OPTIONS:
  --profile ID          device to emulate (default moto-g60s)
  --profiles A,B,C      run on several devices at once, in parallel and isolated
  --frames N            stop after N presented frames
  --seconds S           stop after S seconds of emulated device time (default 10)
  --host-timeout S      stop after S real seconds (default 600)
  --no-vsync            don't wait for the display refresh when presenting
  --no-thermal          don't model thermal throttling
  --screenshot F.png    save the last frame (with --profiles: F-<profile>.png)
  --report F.json       write the JSON report to a file
  --tap S:X,Y           tap at (X,Y) pixels at device second S (repeatable)
  --input FILE          input script: lines '<sec> tap|down|move|up X Y' or '<sec> key CODE'
  --arg A               extra argument passed to the app (repeatable; Godot command line)
  --entry SYMBOL        for a bare .so: function to call (void fn(void) or int main())
  --lib FILE            extra .so to make available to dlopen (repeatable)
  --log                 print logcat to stderr while running
  --data-dir DIR        host folder that backs the app's writable storage
  --ui [PORT]           show the phone live in a browser page on 127.0.0.1 (default
                        port 8642), with touch/keys and live FPS, CPU and RAM. Runs in
                        real time until Ctrl+C. Without --ui FerroDroid runs headless.
";

fn die(msg: impl AsRef<str>) -> ! {
    eprintln!("ferrodroid: {}", msg.as_ref());
    std::process::exit(2)
}

fn parse_input_line(line: &str) -> Option<Vec<ScheduledInput>> {
    let line = line.split('#').next()?.trim();
    if line.is_empty() {
        return Some(vec![]);
    }
    let w: Vec<&str> = line.split_whitespace().collect();
    let at_s: f64 = w.first()?.parse().ok()?;
    let f = |i: usize| w.get(i).and_then(|v| v.parse::<f32>().ok());
    let ev = |action: i32, x: f32, y: f32| ScheduledInput { at_s, ev: hle::InputEvent { ty: 2, action, keycode: 0, x, y } };
    Some(match *w.get(1)? {
        "tap" => vec![ev(0, f(2)?, f(3)?), ScheduledInput { at_s: at_s + 0.05, ..ev(1, f(2)?, f(3)?) }],
        "down" => vec![ev(0, f(2)?, f(3)?)],
        "move" => vec![ev(2, f(2)?, f(3)?)],
        "up" => vec![ev(1, f(2)?, f(3)?)],
        "key" => {
            let code: i32 = w.get(2)?.parse().ok()?;
            vec![
                ScheduledInput { at_s, ev: hle::InputEvent { ty: 1, action: 0, keycode: code, x: 0.0, y: 0.0 } },
                ScheduledInput { at_s: at_s + 0.05, ev: hle::InputEvent { ty: 1, action: 1, keycode: code, x: 0.0, y: 0.0 } },
            ]
        }
        _ => return None,
    })
}

struct Cli {
    target: Option<String>,
    opts: RunOptions,
    profiles: Vec<String>,
    screenshot: Option<String>,
    report: Option<String>,
    rest: Vec<(String, String)>,
    ui: Option<u16>,
    seconds_given: bool,
}

fn parse_run_args(args: &[String]) -> Cli {
    let mut c = Cli { target: None, opts: RunOptions::default(), profiles: vec![], screenshot: None, report: None, rest: vec![], ui: None, seconds_given: false };
    let mut i = 0;
    let need = |i: usize| -> String { args.get(i + 1).cloned().unwrap_or_else(|| die(format!("{} needs a value", args[i]))) };
    while i < args.len() {
        let a = args[i].as_str();
        let mut took = true;
        match a {
            "--profile" => c.opts.profile = need(i),
            "--profiles" => c.profiles = need(i).split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect(),
            "--frames" => c.opts.frames = need(i).parse().unwrap_or_else(|_| die("--frames: not a number")),
            "--seconds" => {
                c.opts.max_device_s = need(i).parse().unwrap_or_else(|_| die("--seconds: not a number"));
                c.seconds_given = true;
            }
            "--ui" => {
                match args.get(i + 1).and_then(|v| v.parse::<u16>().ok()) {
                    Some(p) => c.ui = Some(p),
                    None => {
                        c.ui = Some(8642);
                        took = false;
                    }
                }
            }
            "--host-timeout" => c.opts.max_host_s = need(i).parse().unwrap_or_else(|_| die("--host-timeout: not a number")),
            "--screenshot" => c.screenshot = Some(need(i)),
            "--report" => c.report = Some(need(i)),
            "--arg" => c.opts.args.push(need(i)),
            "--entry" => c.opts.entry = need(i),
            "--lib" => c.opts.extra_libs.push(need(i).into()),
            "--data-dir" => c.opts.data_root = Some(need(i).into()),
            "--tap" => {
                let v = need(i);
                let (t, xy) = v.split_once(':').unwrap_or_else(|| die("--tap S:X,Y"));
                let (x, y) = xy.split_once(',').unwrap_or_else(|| die("--tap S:X,Y"));
                let line = format!("{t} tap {x} {y}");
                c.opts.input.extend(parse_input_line(&line).unwrap_or_else(|| die("--tap S:X,Y")));
            }
            "--input" => {
                let f = need(i);
                let text = std::fs::read_to_string(&f).unwrap_or_else(|e| die(format!("{f}: {e}")));
                for (n, l) in text.lines().enumerate() {
                    c.opts.input.extend(parse_input_line(l).unwrap_or_else(|| die(format!("{f}:{}: can't parse '{l}'", n + 1))));
                }
            }
            "--no-thermal" => {
                c.opts.thermal = false;
                took = false;
            }
            "--no-vsync" => {
                c.opts.vsync = false;
                took = false;
            }
            "--log" => {
                c.opts.echo_log = true;
                took = false;
            }
            _ if a.starts_with("--") => {
                c.rest.push((a.to_string(), need(i)));
            }
            _ => {
                if c.target.is_none() {
                    c.target = Some(a.to_string());
                } else {
                    die(format!("unexpected argument '{a}'"))
                }
                took = false;
            }
        }
        i += if took { 2 } else { 1 };
    }
    c.opts.input.sort_by(|a, b| a.at_s.partial_cmp(&b.at_s).unwrap());
    c
}

fn run_one(target: &str, data: blob::Blob, opts: RunOptions, screenshot: Option<String>) -> Value {
    match Session::new(target, data, opts) {
        Err(e) => json!({"ok": false, "error": e}),
        Ok(mut s) => {
            s.run_to_end();
            let mut rep = s.report();
            if let Some(path) = screenshot {
                match s.screenshot_png() {
                    Some(png) => match std::fs::write(&path, png) {
                        Ok(_) => rep["screenshot"] = json!(path),
                        Err(e) => rep["screenshot_error"] = json!(e.to_string()),
                    },
                    None => rep["screenshot_error"] = json!("the app never presented a frame"),
                }
            }
            rep
        }
    }
}

fn cmd_run(args: &[String]) {
    let c = parse_run_args(args);
    if let Some((k, _)) = c.rest.first() {
        die(format!("unknown option {k}"));
    }
    let target = c.target.clone().unwrap_or_else(|| die("run: missing the APK/.so/ELF to run"));
    let data = blob::Blob::open(&target).unwrap_or_else(|e| die(format!("{target}: {e}")));
    if let Some(port) = c.ui {
        let mut opts = c.opts.clone();
        if !c.seconds_given {
            opts.max_device_s = 0.0;
        }
        opts.max_host_s = f64::INFINITY;
        let s = Session::new(&target, data, opts).unwrap_or_else(|e| die(e));
        let out = ui::run(s, port);
        println!("{}", serde_json::to_string_pretty(&out).unwrap());
        return;
    }
    let out = if c.profiles.len() > 1 {
        let t0 = std::time::Instant::now();
        let cpu0 = session::host_cpu_seconds();
        let shared = data;
        let handles: Vec<_> = c
            .profiles
            .iter()
            .map(|p| {
                let mut opts = c.opts.clone();
                opts.profile = p.clone();
                let data = shared.clone();
                let target = target.clone();
                let shot = c.screenshot.as_ref().map(|s| match s.rsplit_once('.') {
                    Some((a, b)) => format!("{a}-{p}.{b}"),
                    None => format!("{s}-{p}"),
                });
                std::thread::Builder::new()
                    .name(format!("dev-{p}"))
                    .stack_size(64 << 20)
                    .spawn(move || run_one(&target, data, opts, shot))
                    .expect("spawn")
            })
            .collect();
        let runs: Vec<Value> = handles.into_iter().map(|h| h.join().unwrap_or_else(|_| json!({"ok": false, "error": "run panicked"}))).collect();
        let (rss, peak) = session::host_rss_kib();
        let wall = t0.elapsed().as_secs_f64();
        json!({
            "parallel_runs": runs.len(),
            "runs": runs,
            "host_total": {"wall_s": wall, "cpu_s": session::host_cpu_seconds() - cpu0, "rss_mb": rss as f64/1024.0, "peak_rss_mb": peak as f64/1024.0,
                           "note": "per-run host figures inside 'runs' are for the whole process, since all devices share it; use these totals"},
        })
    } else {
        let mut opts = c.opts.clone();
        if let Some(p) = c.profiles.first() {
            opts.profile = p.clone();
        }
        run_one(&target, data, opts, c.screenshot.clone())
    };
    let text = serde_json::to_string_pretty(&out).unwrap();
    if let Some(r) = &c.report {
        std::fs::write(r, &text).unwrap_or_else(|e| die(format!("{r}: {e}")));
    }
    println!("{text}");
}

fn cmd_profiles(args: &[String]) {
    let mut cat: Option<String> = None;
    let mut as_json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--category" => {
                cat = args.get(i + 1).cloned();
                i += 1;
            }
            "--json" => as_json = true,
            _ => {}
        }
        i += 1;
    }
    let list: Vec<profile::Profile> = profile::builtin()
        .into_iter()
        .filter(|p| cat.as_deref().map_or(true, |c| p.category.eq_ignore_ascii_case(c) || p.category_es.eq_ignore_ascii_case(c)))
        .collect();
    if as_json {
        println!("{}", serde_json::to_string_pretty(&Value::Array(list.iter().map(|p| p.to_json()).collect())).unwrap());
        return;
    }
    println!("{:<22} {:<5} {:<9} {:<34} {}", "ID", "YEAR", "TIER", "NAME", "CPU (GHz)");
    for p in &list {
        let cpu = p.cpu_summary();
        let flag = if p.android { "" } else { "  [perf-only]" };
        println!("{:<22} {:<5} {:<9} {:<34} {}{}", p.id, p.year, p.category, p.name, cpu, flag);
    }
    println!("\n{} profiles. Details and sources: ferrodroid profiles --json", list.len());
}

fn cmd_inspect(args: &[String]) {
    let target = args.first().unwrap_or_else(|| die("inspect: missing the APK"));
    let data = blob::Blob::open(target).unwrap_or_else(|e| die(format!("{target}: {e}")));
    let out = inspect(target, data);
    println!("{}", serde_json::to_string_pretty(&out).unwrap());
}

/// Loads the app's libraries (running nothing but their relocation) and reports
/// what FerroDroid can and can't provide.
fn inspect(target: &str, data: blob::Blob) -> Value {
    let info = if data.starts_with(b"PK") {
        match apk::Apk::open(data.clone()) {
            Ok(a) => Some(a.info),
            Err(e) => return json!({"ok": false, "error": e}),
        }
    } else {
        None
    };
    let mut opts = RunOptions::default();
    opts.frames = 1;
    opts.max_device_s = 0.0;
    opts.max_host_s = 120.0;
    let mut out = json!({"target": target});
    if let Some(i) = &info {
        out["package"] = json!(i.package);
        out["version"] = json!(i.version_name);
        out["label"] = json!(i.label);
        out["min_sdk"] = json!(i.min_sdk);
        out["target_sdk"] = json!(i.target_sdk);
        out["kind"] = json!(format!("{:?}", i.kind));
        out["main_lib"] = json!(i.main_lib);
        out["abis"] = json!(i.abis);
        out["arm64_libs"] = json!(i.libs_arm64);
        out["dex_files"] = json!(i.dex_files);
        out["assets"] = json!({"count": i.asset_count, "bytes": i.asset_bytes});
        out["activities"] = json!(i.activities);
        out["files"] = json!(i.file_count);
        out["uncompressed_bytes"] = json!(i.uncompressed_bytes);
    }
    match Session::new(target, data, opts) {
        Err(e) => {
            out["runnable"] = json!(false);
            out["why"] = json!(e);
        }
        Ok(mut s) => {
            // run only until the main library and its dependencies are loaded
            loop {
                let loaded = hle::runtime(&s.m).map_or(false, |r| r.marks.iter().any(|m| m.0 == "boot:init_array"));
                if loaded || s.step(200_000) {
                    break;
                }
            }
            let r = s.report();
            out["runnable"] = json!(r.get("load_errors").and_then(|v| v.as_array()).map_or(true, |a| a.is_empty()));
            for k in ["libraries", "imports", "load_errors"] {
                out[k] = r[k].clone();
            }
            if let Some(rt) = hle::runtime(&s.m) {
                let mut by_lib = serde_json::Map::new();
                for (sym, lib) in &rt.missing_bound {
                    by_lib.entry(lib.clone()).or_insert_with(|| json!([])).as_array_mut().unwrap().push(json!(sym));
                }
                out["imports"]["missing_by_library"] = Value::Object(by_lib);
                out["note"] = json!("Missing imports are bound to stubs that return 0; they only matter if the app actually calls them (see 'missing_called' in a run report).");
            }
        }
    }
    out
}

fn cmd_pack(args: &[String]) {
    let out = args.first().cloned().unwrap_or_else(|| die("pack: missing output .apk"));
    let mut lib = None;
    let mut assets = None;
    let mut package = "com.ferrodroid.test".to_string();
    let mut label = "FerroDroid test".to_string();
    let mut i = 1;
    while i + 1 < args.len() + 1 && i < args.len() {
        let v = args.get(i + 1).cloned().unwrap_or_else(|| die(format!("{} needs a value", args[i])));
        match args[i].as_str() {
            "--lib" => lib = Some(v),
            "--assets" => assets = Some(v),
            "--package" => package = v,
            "--label" => label = v,
            o => die(format!("pack: unknown option {o}")),
        }
        i += 2;
    }
    let lib = lib.unwrap_or_else(|| die("pack: --lib libmain.so is required"));
    let so = std::fs::read(&lib).unwrap_or_else(|e| die(format!("{lib}: {e}")));
    let file = lib.rsplit('/').next().unwrap().to_string();
    let lib_name = file.trim_start_matches("lib").trim_end_matches(".so").to_string();
    let manifest = apk::write_axml(&[
        (0, "manifest", vec![("package", package.clone()), ("versionCode", "1".into()), ("versionName", "1.0".into())]),
        (1, "uses-sdk", vec![("minSdkVersion", "24".into()), ("targetSdkVersion", "30".into())]),
        (1, "application", vec![("label", label), ("hasCode", "false".into())]),
        (2, "activity", vec![("name", "android.app.NativeActivity".into()), ("exported", "true".into())]),
        (3, "meta-data", vec![("name", "android.app.lib_name".into()), ("value", lib_name)]),
    ]);
    let mut files = vec![("AndroidManifest.xml".to_string(), manifest), (format!("lib/arm64-v8a/{file}"), so)];
    if let Some(dir) = assets {
        fn walk(base: &std::path::Path, d: &std::path::Path, out: &mut Vec<(String, Vec<u8>)>) {
            let mut ents: Vec<_> = std::fs::read_dir(d).map(|r| r.flatten().collect()).unwrap_or_default();
            ents.sort_by_key(|e| e.path());
            for e in ents {
                let p = e.path();
                if p.is_dir() {
                    walk(base, &p, out);
                } else if let Ok(b) = std::fs::read(&p) {
                    let rel = p.strip_prefix(base).unwrap().to_string_lossy().replace('\\', "/");
                    out.push((format!("assets/{rel}"), b));
                }
            }
        }
        let base = std::path::PathBuf::from(&dir);
        walk(&base, &base, &mut files);
    }
    let z = apk::write_zip(&files);
    std::fs::write(&out, &z).unwrap_or_else(|e| die(format!("{out}: {e}")));
    println!("{out}: {} bytes, {} files, package {package} (unsigned test APK; not installable on a real phone)", z.len(), files.len());
}

fn cmd_run_elf(args: &[String]) {
    let prof = profile::find("moto-g60s").unwrap();
    let mut m = machine::Machine::new(prof);
    let data = std::fs::read(&args[0]).unwrap_or_else(|e| die(format!("{}: {e}", args[0])));
    m.load_static(data, args, &["HOME=/".into()]).unwrap_or_else(|e| die(e));
    let t0 = std::time::Instant::now();
    let r = m.run(u64::MAX);
    let el = t0.elapsed().as_secs_f64();
    eprintln!(
        "\n[ferrodroid] {:?} insns={} host={:.3}s MIPS={:.1} device_ms={:.3}",
        r,
        m.total_insns,
        el,
        m.total_insns as f64 / el / 1e6,
        m.device_time_ns() / 1e6
    );
    if let machine::Stop::Exited(c) = r {
        std::process::exit(c)
    }
    std::process::exit(1);
}

mod serve;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let cmd = args.get(1).map(|s| s.as_str()).unwrap_or("help");
    let rest = if args.len() > 2 { &args[2..] } else { &[][..] };
    match cmd {
        "run" => cmd_run(rest),
        "profiles" => cmd_profiles(rest),
        "inspect" => cmd_inspect(rest),
        "pack" => cmd_pack(rest),
        "serve" => serve::serve(),
        "run-elf" if !rest.is_empty() => cmd_run_elf(rest),
        "version" | "--version" | "-V" => println!("ferrodroid {}", env!("CARGO_PKG_VERSION")),
        _ => {
            print!("{USAGE}");
            if cmd != "help" && cmd != "--help" && cmd != "-h" {
                std::process::exit(2);
            }
        }
    }
}

