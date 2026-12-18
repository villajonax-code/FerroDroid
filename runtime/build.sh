#!/bin/sh
# Builds runtime/ferro-rt.elf: the guest-side runtime (this file's rt.c + musl libc).
# Needs clang, ld.lld and Rust's aarch64-unknown-linux-musl target (for musl's libc.a
# and compiler-builtins). The output is committed, so normal builds don't need this.
set -e
cd "$(dirname "$0")"
SYSROOT=$(rustc --print sysroot)/lib/rustlib/aarch64-unknown-linux-musl/lib
SC=$SYSROOT/self-contained
TMP=$(mktemp -d)
( cd "$TMP" && llvm-ar x "$(ls $SYSROOT/libcompiler_builtins-*.rlib | head -1)" && rm -f lib.rmeta && llvm-ar rcs libbuiltins.a *.o )
clang --target=aarch64-linux-musl -O2 -fPIE -ffreestanding -nostdinc \
  -isystem "$(clang -print-resource-dir)/include" -Wall -Wno-unused-function \
  -fno-stack-protector -c rt.c -o "$TMP/rt.o"
ld.lld -static -pie --no-dynamic-linker -o ferro-rt.elf \
  $SC/rcrt1.o $SC/crti.o $SC/crtbeginS.o "$TMP/rt.o" \
  --whole-archive $SC/libc.a --no-whole-archive "$TMP/libbuiltins.a" \
  $SC/crtendS.o $SC/crtn.o
llvm-objcopy-18 --strip-debug ferro-rt.elf 2>/dev/null || llvm-objcopy --strip-debug ferro-rt.elf
rm -rf "$TMP"
ls -l ferro-rt.elf
