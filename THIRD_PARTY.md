# Third-party components

FerroDroid itself is MIT OR Apache-2.0. It includes or links these components,
all under licenses compatible with that choice.

## Inside the guest runtime (`runtime/ferro-rt.elf`)

| Component | License | Notes |
|---|---|---|
| musl libc (`libc.a` from Rust's `aarch64-unknown-linux-musl` target) | MIT | Statically linked into the guest runtime. Copyright © 2005-2020 Rich Felker et al. The full text is musl's COPYRIGHT file. |
| compiler-builtins (from the same Rust target) | MIT OR Apache-2.0 (with LLVM exception for the compiler-rt parts) | Statically linked. |

## Rust crates in the `ferrodroid` binary

| Crate | License |
|---|---|
| miniz_oxide | MIT OR Zlib OR Apache-2.0 |
| adler2 | 0BSD OR MIT OR Apache-2.0 |
| serde_json, serde, serde_core | MIT OR Apache-2.0 |
| itoa | MIT OR Apache-2.0 |
| memchr | Unlicense OR MIT |
| zmij | MIT |

Build-time only (not shipped in the binary): serde_derive, proc-macro2, quote,
syn (MIT OR Apache-2.0) and unicode-ident ((MIT OR Apache-2.0) AND Unicode-3.0).

## Not included

QEMU was used during development only as a reference to check instruction
results. No QEMU code is part of FerroDroid.

Phone specifications in `src/profile.rs` were compiled from the makers' public
spec sheets and spec databases such as GSMArena; each profile names its source.
They were not each verified on a real phone.
