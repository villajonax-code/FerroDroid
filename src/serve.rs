//! JSON-RPC 2.0 over stdin/stdout, one request per line. Meant for AI agents
//! and test scripts that want to drive an app step by step.
//!
//! Methods:
//!   profiles {category?}                      -> [profile]
//!   inspect {path}                            -> inspection report
//!   run {path, profile? | profiles?, frames?, seconds?, screenshot?, args?, taps?}
//!                                             -> report (or {runs:[...]} for several profiles, run in parallel)
//!   open {path, profile?, args?, frames?}     -> {session}
//!   advance {session, seconds? , frames?}     -> {device_time_s, frames, finished, result}
//!   tap {session, x, y} | touch {session, action: down|move|up, x, y} | key {session, code}
//!   screenshot {session, path}                -> {path, width, height}
//!   logcat {session, since?}                  -> {lines, next}
//!   report {session}                          -> report
//!   close {session}

use std::collections::HashMap;
use std::io::{BufRead, Write};

use serde_json::{json, Value};

use crate::hle::{self, InputEvent};
use crate::session::{RunOptions, Session};

fn opts_from(p: &Value) -> RunOptions {
    let mut o = RunOptions::default();
    if let Some(v) = p["profile"].as_str() {
        o.profile = v.into();
    }
    if let Some(v) = p["frames"].as_u64() {
        o.frames = v;
    }
    if let Some(v) = p["seconds"].as_f64() {
        o.max_device_s = v;
    }
    if let Some(v) = p["host_timeout"].as_f64() {
        o.max_host_s = v;
    }
    if let Some(v) = p["vsync"].as_bool() {
        o.vsync = v;
    }
    if let Some(v) = p["thermal"].as_bool() {
        o.thermal = v;
    }
    if let Some(a) = p["args"].as_array() {
        o.args = a.iter().filter_map(|x| x.as_str().map(String::from)).collect();
    }
    if let Some(v) = p["entry"].as_str() {
        o.entry = v.into();
    }
    if let Some(a) = p["taps"].as_array() {
        for t in a {
            let (s, x, y) = (t["at"].as_f64().unwrap_or(0.0), t["x"].as_f64().unwrap_or(0.0) as f32, t["y"].as_f64().unwrap_or(0.0) as f32);
            o.input.push(crate::session::ScheduledInput { at_s: s, ev: InputEvent { ty: 2, action: 0, keycode: 0, x, y } });
            o.input.push(crate::session::ScheduledInput { at_s: s + 0.05, ev: InputEvent { ty: 2, action: 1, keycode: 0, x, y } });
        }
        o.input.sort_by(|a, b| a.at_s.partial_cmp(&b.at_s).unwrap());
    }
    o
}

struct Server {
    sessions: HashMap<u64, Session>,
    next: u64,
}

impl Server {
    fn sess(&mut self, p: &Value) -> Result<&mut Session, String> {
        let id = p["session"].as_u64().ok_or("missing 'session'")?;
        self.sessions.get_mut(&id).ok_or_else(|| format!("no session {id}"))
    }

    fn call(&mut self, method: &str, p: &Value) -> Result<Value, String> {
        match method {
            "profiles" => {
                let cat = p["category"].as_str();
                Ok(Value::Array(
                    crate::profile::builtin()
                        .iter()
                        .filter(|x| cat.map_or(true, |c| x.category.eq_ignore_ascii_case(c) || x.category_es.eq_ignore_ascii_case(c)))
                        .map(|x| x.to_json())
                        .collect(),
                ))
            }
            "inspect" => {
                let path = p["path"].as_str().ok_or("missing 'path'")?;
                let data = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
                Ok(crate::inspect(path, data))
            }
            "run" => {
                let path = p["path"].as_str().ok_or("missing 'path'")?.to_string();
                let data = std::fs::read(&path).map_err(|e| format!("{path}: {e}"))?;
                let base = opts_from(p);
                let profiles: Vec<String> = p["profiles"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
                let shot = p["screenshot"].as_str().map(String::from);
                if profiles.len() > 1 {
                    let data = std::sync::Arc::new(data);
                    let hs: Vec<_> = profiles
                        .iter()
                        .map(|pr| {
                            let mut o = base.clone();
                            o.profile = pr.clone();
                            let (d, path) = (data.clone(), path.clone());
                            let shot = shot.as_ref().map(|s| match s.rsplit_once('.') {
                                Some((a, b)) => format!("{a}-{pr}.{b}"),
                                None => format!("{s}-{pr}"),
                            });
                            std::thread::Builder::new().stack_size(64 << 20).spawn(move || crate::run_one(&path, (*d).clone(), o, shot)).unwrap()
                        })
                        .collect();
                    Ok(json!({"runs": hs.into_iter().map(|h| h.join().unwrap_or(json!({"ok": false, "error": "run panicked"}))).collect::<Vec<_>>()}))
                } else {
                    Ok(crate::run_one(&path, data, base, shot))
                }
            }
            "open" => {
                let path = p["path"].as_str().ok_or("missing 'path'")?;
                let data = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
                let mut o = opts_from(p);
                o.max_device_s = 0.0;
                o.max_host_s = f64::INFINITY;
                let s = Session::new(path, data, o)?;
                self.next += 1;
                self.sessions.insert(self.next, s);
                Ok(json!({"session": self.next}))
            }
            "advance" => {
                let secs = p["seconds"].as_f64();
                let frames = p["frames"].as_u64();
                let s = self.sess(p)?;
                let t_end = s.device_s() + secs.unwrap_or(if frames.is_some() { f64::INFINITY } else { 1.0 });
                let f0 = hle::runtime(&s.m).map_or(0, |r| r.frames.len() as u64);
                let host0 = std::time::Instant::now();
                let mut finished = false;
                while s.device_s() < t_end {
                    if let Some(n) = frames {
                        if hle::runtime(&s.m).map_or(0, |r| r.frames.len() as u64) >= f0 + n {
                            break;
                        }
                    }
                    if host0.elapsed().as_secs_f64() > 600.0 {
                        break;
                    }
                    if s.step(1_000_000) {
                        finished = true;
                        break;
                    }
                }
                let fr = hle::runtime(&s.m).map_or(0, |r| r.frames.len());
                Ok(json!({"device_time_s": s.device_s(), "frames": fr, "finished": finished, "result": s.stop_reason}))
            }
            "tap" | "touch" | "key" => {
                let action = match p["action"].as_str().unwrap_or("") {
                    "down" => 0,
                    "up" => 1,
                    "move" => 2,
                    _ => -1,
                };
                let (x, y) = (p["x"].as_f64().unwrap_or(0.0) as f32, p["y"].as_f64().unwrap_or(0.0) as f32);
                let code = p["code"].as_i64().unwrap_or(0) as i32;
                let s = self.sess(p)?;
                match method {
                    "tap" => s.tap(x, y),
                    "touch" => s.inject(InputEvent { ty: 2, action: action.max(0), keycode: 0, x, y }),
                    _ => {
                        s.inject(InputEvent { ty: 1, action: 0, keycode: code, x: 0.0, y: 0.0 });
                        s.inject(InputEvent { ty: 1, action: 1, keycode: code, x: 0.0, y: 0.0 });
                    }
                }
                Ok(json!({"queued": true}))
            }
            "screenshot" => {
                let path = p["path"].as_str().ok_or("missing 'path'")?.to_string();
                let s = self.sess(p)?;
                let (w, h) = s.last_frame().map(|f| (f.0, f.1)).ok_or("no frame presented yet")?;
                std::fs::write(&path, s.screenshot_png().unwrap()).map_err(|e| e.to_string())?;
                Ok(json!({"path": path, "width": w, "height": h}))
            }
            "logcat" => {
                let since = p["since"].as_u64().unwrap_or(0) as usize;
                let s = self.sess(p)?;
                let l = hle::runtime(&s.m).map(|r| r.logcat.clone()).unwrap_or_default();
                Ok(json!({"lines": l.get(since..).unwrap_or(&[]), "next": l.len()}))
            }
            "report" => Ok(self.sess(p)?.report()),
            "close" => {
                let id = p["session"].as_u64().ok_or("missing 'session'")?;
                Ok(json!({"closed": self.sessions.remove(&id).is_some()}))
            }
            _ => Err(format!("unknown method '{method}'")),
        }
    }
}

pub fn serve() {
    let mut srv = Server { sessions: HashMap::new(), next: 0 };
    let stdin = std::io::stdin();
    let mut out = std::io::stdout();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<Value>(&line) {
            Err(e) => json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": e.to_string()}}),
            Ok(req) => {
                let id = req["id"].clone();
                let method = req["method"].as_str().unwrap_or("");
                match srv.call(method, &req["params"]) {
                    Ok(r) => json!({"jsonrpc": "2.0", "id": id, "result": r}),
                    Err(e) => json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32000, "message": e}}),
                }
            }
        };
        let _ = writeln!(out, "{}", resp);
        let _ = out.flush();
    }
}
