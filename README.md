# FerroDroid

A tiny Android app and game emulator written in Rust, made for AI agents and
programmers who want to test native Android apps and games on many phone
models and get performance numbers back.

- Single static binary of about 2 MB. No Android system image, no SDK, no GPU needed.
- 61 ready-made phone profiles, from the Samsung Galaxy J7 (2015) to the
  Galaxy S24, Pixel 8 and the iPhone line (iPhones as CPU-only estimates).
- Runs headless by default, or with a live browser view (`--ui`).
- Runs the same app on several phones at once, each isolated, in one process.
- Reports FPS, frame times, threads, memory and the
  emulator's own CPU and RAM as JSON.

> Español más abajo.

## What it is, honestly

FerroDroid is a **high-level emulator** (HLE). It runs the app's own ARM64
machine code in an interpreter and replaces Android's libraries (libc, the NDK,
a small fake Java layer) with its own small implementations. That is why it is
so small, and also why it cannot run everything:

| Works | Does not work (yet) |
|---|---|
| NativeActivity apps and games (C/C++ NDK) | Apps written in Java or Kotlin (there is no ART/Dalvik) |
| Godot 4 Android exports, **headless** (game logic, physics, GDExtensions) | GPU rendering: OpenGL ES and Vulkan calls are stubs, so Godot runs with `--headless` |
| Software-drawn frames (ANativeWindow), screenshots, touch and keys | Audio output, camera, sensors, network |
| ARM64 (`arm64-v8a`) libraries | 32-bit ARM, x86 |

Performance numbers are **estimates**. Each phone profile has its real core
layout and clock speeds from public spec sheets; per-core speed (IPC) and
thermal throttling are FerroDroid's own estimates and are not calibrated
against real phones. Use them to compare phones and to spot regressions, not
as exact device numbers. GPU work is not modelled at all.

The interpreter runs about 160 to 210 million guest instructions per second
on one host core, so heavy games run slower than real time (a Godot project
took about 13 host seconds per device second in our tests). The reported
device time and FPS are not affected by host speed.

## Quick start

```sh
cargo build --release
./target/release/ferrodroid profiles --category media
./target/release/ferrodroid inspect game.apk
./target/release/ferrodroid run game.apk --profile moto-g60s --seconds 10 --report out.json --screenshot last.png
./target/release/ferrodroid run game.apk --profiles galaxy-j7-2015,moto-g60s,galaxy-s24 --seconds 10
./target/release/ferrodroid run game.apk --ui          # open http://127.0.0.1:8642
./target/release/ferrodroid run godot_game.apk --arg --headless --seconds 10
```

Agents can also drive it over JSON-RPC on stdin/stdout with `ferrodroid serve`.
See [AGENTS.md](AGENTS.md) for the full guide for AI agents: report fields,
the JSON-RPC methods, Godot, input scripts and debugging.

Touch input: `--tap 2.5:540,1200` or an input script with `--input FILE`
(lines like `1.0 tap 540 1200`, `2.0 key 4`).

## Measured on a 4-core cloud machine without a GPU

All numbers below were measured with the included examples.

| Test | Result |
|---|---|
| Binary size | about 1.9 MB |
| Demo app, headless, 60 frames | 12.8 MB RAM (9.1 MB of its own) |
| Demo app with the browser view, 10 s | about 35% of one host core, 9.1 MB RAM of its own |
| Ray tracing + physics benchmark on 4 phones at once | 98 s, peak 38.5 MB RAM for all four |

Benchmark (`examples/bench`, CPU ray tracing at half the screen resolution,
20,000-sphere physics with 8 substeps per frame), estimated device numbers:

| Phone (tier) | Ray tracing ms/frame | Million rays/s | Physics ms/frame |
|---|---|---|---|
| Galaxy J7 2015 (low) | 38.2 | 19.2 | 41.0 |
| Moto G60s (mid) | 63.1 | 33.3 | 20.9 |
| Pixel 8 (high) | 31.2 | 65.7 | 11.6 |
| Galaxy S24 (flagship) | 21.3 | 93.8 | 8.6 |

The ray tracing here runs on the CPU, because FerroDroid does not emulate GPUs;
it is not a measure of hardware ray tracing.

## How time is modelled

Every instruction has a cost in cycles by instruction class, scaled by the
core type's relative IPC, at the cluster's clock speed. Threads are placed on
the phone's big and little cores by a small scheduler, sleep and futex waits
advance virtual time, frames snap to the display's refresh rate, and sustained
load lowers the clock following a simple thermal curve. All of this is in
`src/profile.rs` and `src/machine.rs`.

## Layout

- `src/cpu/`: ARM64 + NEON interpreter
- `src/elf.rs`, `src/hle/`: ELF loader, dynamic linker, NDK and fake Java layer
- `src/machine.rs`: memory, threads, syscalls, scheduler
- `src/profile.rs`: the phone catalog, with a source note on every profile
- `runtime/rt.c`: the guest-side runtime (built against musl)
- `examples/`: a demo app and the benchmark

## License

Dual-licensed under MIT or Apache-2.0, at your option. See `LICENSE-MIT`,
`LICENSE-APACHE` and `THIRD_PARTY.md` for the components it includes.

Android is a trademark of Google LLC. iPhone is a trademark of Apple Inc.
Phone names are used only to describe the hardware a profile imitates;
FerroDroid is not affiliated with any phone maker.

---

## Español

FerroDroid es un emulador de Android muy liviano, escrito en Rust, pensado para
que agentes de IA y programadores prueben apps y juegos nativos en muchos
modelos de celular y obtengan números de rendimiento.

- Un solo binario de unos 2 MB, sin imagen de Android ni GPU.
- 61 perfiles listos, del Galaxy J7 (2015) al Galaxy S24, Pixel 8 y los
  iPhone (estos solo como estimación de CPU). Se filtran por gama:
  `ferrodroid profiles --category baja|media|alta|tope`.
- Sin pantalla por defecto, o con vista en vivo en el navegador (`--ui`).
- Corre la misma app en varios celulares a la vez, aislados (`--profiles a,b,c`).

Qué corre: apps y juegos nativos (NDK, NativeActivity) y proyectos de Godot 4
en modo `--headless` (lógica, físicas, GDExtension). Qué no corre todavía: apps
en Java o Kotlin, el dibujo por GPU (OpenGL ES y Vulkan), audio, cámara y red.

Los números de rendimiento son estimaciones: la cantidad de núcleos y sus
frecuencias salen de las fichas técnicas públicas, pero la velocidad por núcleo
y el calentamiento son estimaciones de FerroDroid sin calibrar con celulares
reales. Sirven para comparar celulares entre sí y detectar empeoramientos.

La guía para agentes de IA está en [AGENTS.md](AGENTS.md).

Licencia: MIT o Apache-2.0, a elección.
