# Using FerroDroid from an AI agent

This file is for AI agents (and scripts) that test Android apps and games with
FerroDroid. Everything is plain command line or JSON over stdin/stdout.

## 1. Build once

```sh
cargo build --release          # needs a stable Rust toolchain, nothing else
BIN=./target/release/ferrodroid
```

The guest runtime (`runtime/ferro-rt.elf`) is committed, so a normal build needs
no cross compiler. Rebuilding it is only needed if you change `runtime/rt.c`
(see `runtime/build.sh`).

## 2. Check the APK first

```sh
$BIN inspect game.apk
```

It prints JSON: the APK's ABIs, its kind (NativeActivity, Godot, …), its native
libraries and which Android functions they need that FerroDroid lacks. FerroDroid runs native
code only: an app made only of Java or Kotlin cannot run.

## 3. Pick phones

```sh
$BIN profiles                     # all 61 profiles
$BIN profiles --category baja     # low | mid | high | flagship (or baja | media | alta | tope)
$BIN profiles --json              # full specs and the source of each profile
```

A good default set for "low, mid, high": `galaxy-j7-2015,moto-g60s,pixel-8`.
Add `galaxy-s24` for a current flagship. `iphone-*` profiles are CPU-only
estimates (marked `perf-only`).

## 4. Run and read the report

```sh
$BIN run game.apk --profile moto-g60s --seconds 10 --report out.json --screenshot last.png
$BIN run game.apk --profiles galaxy-j7-2015,moto-g60s,galaxy-s24 --seconds 10 --report all.json --screenshot shot.png
```

With `--profiles`, the phones run in parallel and isolated, and the report is
`{"runs": [...], "host_total": {...}}`. Use `host_total` for the emulator's own
CPU and RAM, because all phones share one process.

Fields worth reading in each run:

| Field | Meaning |
|---|---|
| `ok`, `result` | Whether the run ended normally, and why it stopped |
| `frames.presented`, `frames.avg_fps` | Frames shown and average FPS over the run |
| `frames.first_frame_ms` | Device time until the first frame |
| `frames.frame_cpu_ms.p50/p95/p99/max` | CPU time per frame on the emulated phone |
| `frames.janky_frames` | Frames that missed the display refresh |
| `thermal.lowest_clock_fraction` | How far the modelled clock dropped from heat |
| `guest.threads` | Per-thread state, cluster (big or little core) and busy time |
| `imports.missing_called` | Android functions the app called that FerroDroid does not provide |
| `logcat_tail`, `logcat_lines` | Last log lines from the app |
| `host` / `host_total` | The emulator's own wall time, CPU and RAM on the host |

Device numbers are estimates (see README). Compare phones with each other and
runs with earlier runs; do not present them as measurements of a real phone.

## 5. Godot games

Godot 4 Android exports work in headless mode only, because GPU drawing is not
emulated:

```sh
$BIN run my_godot_game.apk --arg --headless --seconds 15 --report godot.json
```

Godot's own command line from the export (`assets/_cl_`) is applied first, then
your `--arg` values. Game logic, physics, scripts and GDExtension libraries run;
the frame time is logic only. Loading a big project is slow on the host: the
interpreter runs about 160 to 210 million instructions per second.

## 6. Input

```sh
$BIN run game.apk --tap 2.0:540,1200 --tap 3.5:200,300
$BIN run game.apk --input script.txt
```

`script.txt` lines: `<device seconds> tap X Y`, `<s> down X Y`, `<s> move X Y`,
`<s> up X Y`, `<s> key KEYCODE` (Android key codes, 4 = Back).

## 7. Step-by-step control: JSON-RPC

`ferrodroid serve` reads one JSON-RPC 2.0 request per line on stdin and writes
one response per line on stdout.

```json
{"jsonrpc":"2.0","id":1,"method":"open","params":{"path":"game.apk","profile":"moto-g60s"}}
{"jsonrpc":"2.0","id":2,"method":"advance","params":{"session":1,"seconds":1}}
{"jsonrpc":"2.0","id":3,"method":"tap","params":{"session":1,"x":540,"y":1200}}
{"jsonrpc":"2.0","id":4,"method":"advance","params":{"session":1,"frames":10}}
{"jsonrpc":"2.0","id":5,"method":"screenshot","params":{"session":1,"path":"shot.png"}}
{"jsonrpc":"2.0","id":6,"method":"logcat","params":{"session":1}}
{"jsonrpc":"2.0","id":7,"method":"report","params":{"session":1}}
{"jsonrpc":"2.0","id":8,"method":"close","params":{"session":1}}
```

Methods:

| Method | Params | Result |
|---|---|---|
| `profiles` | `category?` | list of profiles |
| `inspect` | `path` | inspection report |
| `run` | `path`, `profile` or `profiles`, `seconds?`, `frames?`, `screenshot?`, `args?`, `taps?` (`[{at,x,y}]`) | report, or `{runs}` for several phones |
| `open` | `path`, `profile?`, `args?` | `{session}` |
| `advance` | `session`, `seconds?` or `frames?` | `{device_time_s, frames, finished, result}` |
| `tap` | `session`, `x`, `y` | `{queued}` |
| `touch` | `session`, `action` (`down`, `move`, `up`), `x`, `y` | `{queued}` |
| `key` | `session`, `code` | `{queued}` |
| `screenshot` | `session`, `path` | `{path, width, height}` |
| `logcat` | `session`, `since?` | `{lines, next}` |
| `report` | `session` | report |
| `close` | `session` | `{closed}` |

Coordinates are in the phone's screen pixels.

## 8. Watching it live

```sh
$BIN run game.apk --ui 8642     # then open http://127.0.0.1:8642
```

The page shows the screen, takes mouse and keyboard as touch and keys, and shows
live FPS, frame time and the emulator's CPU and RAM. It runs in real time until
stopped.

## 9. Debugging a stuck app

- `--log` prints the app's log while it runs.
- `FERRODROID_BACKTRACE=1` adds a backtrace for every thread to the report.
- `FERRODROID_TRACE=1` prints every system call (very verbose).
- `FERRODROID_TRACE_FILES=1` prints every file the app opens.
- `FERRODROID_TRACE_FUTEX=lo-hi` (hex addresses) prints futex calls in a range.

## 10. Making a test APK from a native library

```sh
$BIN pack test.apk --lib libmain.so --assets assets/ --package com.example.test --label "Test"
```

`examples/native-demo` and `examples/bench` show complete NativeActivity apps
(the bench is a CPU ray tracing and physics benchmark that prints `RESULT`
lines to the log).
