//! `--ui`: a window on the emulated phone, served as a small web page on
//! 127.0.0.1 so it works the same on Linux, macOS, Windows and remote
//! machines with no GUI libraries. The page shows the screen live, sends
//! mouse/touch and keys to the app, and shows FPS, frame CPU and the
//! emulator's own CPU and RAM. The emulator runs in real time: when the app
//! is lighter than the phone it sleeps, so an idle app costs almost nothing.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

use serde_json::json;

use crate::hle::InputEvent;
use crate::session::{self, Session};

const PAGE: &str = r#"<!doctype html><html><head><meta charset="utf-8"><title>FerroDroid</title>
<meta name="viewport" content="width=device-width,initial-scale=1">
<style>body{margin:0;background:#111;color:#ddd;font:13px system-ui,sans-serif;display:flex;gap:16px;padding:12px}
#s{background:#000;border-radius:18px;border:6px solid #333;touch-action:none;max-height:92vh;cursor:crosshair}
pre{margin:0;white-space:pre-wrap;line-height:1.5}button{margin:2px}</style></head><body>
<img id="s" draggable="false"><div><b id="t">FerroDroid</b><pre id="st"></pre>
<button onclick="k(4)">Back</button><button onclick="fetch('/pause')">Pause / resume</button>
<button onclick="location='/frame.png?full=1'">Screenshot</button><pre id="log"></pre></div>
<script>
let W=1,H=1,last=-1,busy=false;const s=document.getElementById('s');
function pos(e){const r=s.getBoundingClientRect();return [Math.round((e.clientX-r.left)/r.width*W),Math.round((e.clientY-r.top)/r.height*H)]}
let down=false;
s.onpointerdown=e=>{down=true;s.setPointerCapture(e.pointerId);const[x,y]=pos(e);fetch(`/input?a=0&x=${x}&y=${y}`)};
s.onpointermove=e=>{if(!down)return;const[x,y]=pos(e);fetch(`/input?a=2&x=${x}&y=${y}`)};
s.onpointerup=e=>{down=false;const[x,y]=pos(e);fetch(`/input?a=1&x=${x}&y=${y}`)};
function k(c){fetch(`/key?code=${c}`)}
document.onkeydown=e=>{const m={Escape:4,Backspace:67,Enter:66,ArrowUp:19,ArrowDown:20,ArrowLeft:21,ArrowRight:22,' ':62};if(m[e.key])k(m[e.key])};
async function tick(){try{const st=await (await fetch('/stats')).json();W=st.width||1;H=st.height||1;
document.getElementById('t').textContent=st.device;document.getElementById('st').textContent=st.text;
document.getElementById('log').textContent=st.log;
if(st.frame!==last&&!busy){busy=true;last=st.frame;const im=new Image();im.onload=()=>{s.src=im.src;busy=false};im.onerror=()=>busy=false;im.src='/frame.png?n='+st.frame}}catch(e){}
setTimeout(tick,33)}tick();
</script></body></html>"#;

struct Rate {
    t0: Instant,
    frames0: usize,
    fps: f64,
}

pub fn run(mut s: Session, port: u16) -> serde_json::Value {
    let listener = match TcpListener::bind(("127.0.0.1", port)) {
        Ok(l) => l,
        Err(e) => return json!({"ok": false, "error": format!("can't open 127.0.0.1:{port}: {e}")}),
    };
    listener.set_nonblocking(true).ok();
    eprintln!("FerroDroid UI: open http://127.0.0.1:{port}/ in a browser (Ctrl+C to stop)");
    let wall0 = Instant::now();
    let mut device_at_wall0 = 0.0;
    let mut paused = false;
    let mut over = false;
    let mut png_cache: Option<(usize, bool, Vec<u8>)> = None;
    let mut rate = Rate { t0: Instant::now(), frames0: 0, fps: 0.0 };
    let mut cpu_rate = (Instant::now(), session::host_cpu_seconds(), 0.0f64);
    let mut slept_from = Instant::now();
    loop {
        // run the phone, at most at real-time speed
        if !over && !paused {
            let ahead = s.device_s() - device_at_wall0 - wall0.elapsed().as_secs_f64();
            if ahead > 0.002 {
                std::thread::sleep(Duration::from_secs_f64(ahead.min(0.01)));
            } else {
                over = s.step(1_000_000);
                if over {
                    eprintln!("FerroDroid UI: the app stopped ({}). The page stays open; Ctrl+C to quit.", s.stop_reason());
                }
            }
        } else {
            std::thread::sleep(Duration::from_millis(5));
            // keep device time and wall time aligned while paused
            device_at_wall0 = s.device_s() - wall0.elapsed().as_secs_f64();
        }
        let frames = s.frames_presented();
        if rate.t0.elapsed().as_secs_f64() >= 1.0 {
            rate.fps = (frames - rate.frames0) as f64 / rate.t0.elapsed().as_secs_f64();
            rate.t0 = Instant::now();
            rate.frames0 = frames;
            let cpu = session::host_cpu_seconds();
            cpu_rate.2 = (cpu - cpu_rate.1) / cpu_rate.0.elapsed().as_secs_f64() * 100.0;
            cpu_rate = (Instant::now(), cpu, cpu_rate.2);
        }
        let _ = slept_from;
        slept_from = Instant::now();
        // serve the page
        while let Ok((stream, _)) = listener.accept() {
            let behind = s.device_s() - device_at_wall0 - wall0.elapsed().as_secs_f64();
            if let Some(action) = serve(stream, &mut s, &mut png_cache, &rate, cpu_rate.2, behind, frames) {
                match action {
                    Action::TogglePause => paused = !paused,
                }
            }
        }
    }
}

enum Action {
    TogglePause,
}

fn param(q: &str, k: &str) -> Option<f32> {
    q.split('&').find_map(|kv| kv.split_once('=').filter(|(a, _)| *a == k).and_then(|(_, v)| v.parse().ok()))
}

fn serve(mut st: TcpStream, s: &mut Session, cache: &mut Option<(usize, bool, Vec<u8>)>, rate: &Rate, cpu_pct: f64, behind_s: f64, frames: usize) -> Option<Action> {
    st.set_nonblocking(false).ok();
    st.set_read_timeout(Some(Duration::from_millis(200))).ok();
    let mut buf = [0u8; 4096];
    let n = st.read(&mut buf).unwrap_or(0);
    let req = String::from_utf8_lossy(&buf[..n]);
    let target = req.split_whitespace().nth(1).unwrap_or("/");
    let (path, q) = target.split_once('?').unwrap_or((target, ""));
    let mut action = None;
    let (ctype, body): (&str, Vec<u8>) = match path {
        "/" => ("text/html; charset=utf-8", PAGE.as_bytes().to_vec()),
        "/frame.png" => {
            let full = q.contains("full=1");
            match cache {
                Some((f, fl, png)) if *f == frames && *fl == full => ("image/png", png.clone()),
                _ => match s.last_frame() {
                    Some((w, h, px)) => {
                        let png = if full { crate::png::encode_rgba(*w, *h, px) } else { half_png(*w, *h, px) };
                        *cache = Some((frames, full, png.clone()));
                        ("image/png", png)
                    }
                    None => ("text/plain", b"no frame yet".to_vec()),
                },
            }
        }
        "/stats" => {
            let p = s.profile();
            let (w, h) = s.last_frame().map(|f| (f.0, f.1)).unwrap_or((p.screen_w, p.screen_h));
            let (own, _) = session::host_rss_split_kib();
            let speed = if behind_s < -0.25 { "slower than the real phone (the emulator can't keep up)" } else { "real time" };
            let text = format!(
                "device time   {:.2} s ({speed})\nframes        {frames}\nFPS           {:.1}\nframe CPU     {}\nemulator CPU  {:.0}% of one host core\nemulator RAM  {:.1} MB\n{}",
                s.device_s(),
                rate.fps,
                s.last_frame_cpu_ms().map(|v| format!("{v:.2} ms")).unwrap_or("-".into()),
                cpu_pct,
                own as f64 / 1024.0,
                s.stop_reason_opt().map(|r| format!("\nstopped: {r}")).unwrap_or_default()
            );
            let log = s.logcat_tail(12).join("\n");
            let v = json!({"device": format!("{} — {}", p.name, p.cpu_summary()), "width": w, "height": h, "frame": frames, "text": text, "log": log});
            ("application/json", v.to_string().into_bytes())
        }
        "/input" => {
            let (a, x, y) = (param(q, "a").unwrap_or(0.0) as i32, param(q, "x").unwrap_or(0.0), param(q, "y").unwrap_or(0.0));
            s.inject(InputEvent { ty: 2, action: a, keycode: 0, x, y });
            ("text/plain", b"ok".to_vec())
        }
        "/key" => {
            let code = param(q, "code").unwrap_or(0.0) as i32;
            s.inject(InputEvent { ty: 1, action: 0, keycode: code, x: 0.0, y: 0.0 });
            s.inject(InputEvent { ty: 1, action: 1, keycode: code, x: 0.0, y: 0.0 });
            ("text/plain", b"ok".to_vec())
        }
        "/pause" => {
            action = Some(Action::TogglePause);
            ("text/plain", b"ok".to_vec())
        }
        "/report" => ("application/json", serde_json::to_vec_pretty(&s.report()).unwrap_or_default()),
        _ => ("text/plain", b"not found".to_vec()),
    };
    let head = format!("HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n", body.len());
    let _ = st.write_all(head.as_bytes());
    let _ = st.write_all(&body);
    action
}

/// Half-size PNG for the live view (a quarter of the pixels to encode).
fn half_png(w: u32, h: u32, px: &[u8]) -> Vec<u8> {
    let (hw, hh) = ((w / 2).max(1), (h / 2).max(1));
    let mut out = vec![0u8; (hw * hh * 4) as usize];
    for y in 0..hh {
        for x in 0..hw {
            let si = (((y * 2) * w + x * 2) * 4) as usize;
            let di = ((y * hw + x) * 4) as usize;
            if si + 4 <= px.len() {
                out[di..di + 4].copy_from_slice(&px[si..si + 4]);
            }
        }
    }
    crate::png::encode_rgba_level(hw, hh, &out, 1)
}
