#!/bin/sh
# Builds libbench.so for the benchmark with clang (Android-style AArch64 shared object)
# and packs it into demo.apk with `ferrodroid pack`.
set -e
cd "$(dirname "$0")"
T=$(mktemp -d)
for l in c m log android; do
  echo "" | clang --target=aarch64-linux-android24 -x c - -shared -nostdlib -fuse-ld=lld -Wl,-soname,lib$l.so -o "$T/lib$l.so"
done
clang --target=aarch64-linux-android24 -O2 -fPIC -shared -nostdlib -fuse-ld=lld \
  -ffreestanding -nostdinc -isystem "$(clang -print-resource-dir)/include" \
  -fvisibility=hidden -Wl,-soname,libmain.so -Wl,-z,relro -Wl,-z,now \
  main.c -L"$T" -lc -lm -llog -landroid -o libmain.so -lm
rm -rf "$T"
ls -l libmain.so
