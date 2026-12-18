#!/usr/bin/env bash
# Rebuild the checked-in Web and Android VT engines. Run from any directory
# with Zig 0.15.2, Python 3, and the Android NDK r27b. No shared Zig cache.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
[ "$(zig version)" = 0.15.2 ] || { echo "Expected Zig 0.15.2" >&2; exit 1; }
: "${ANDROID_NDK_HOME:?Set ANDROID_NDK_HOME to NDK r27b}"
grep -Fqx 'Pkg.Revision = 27.1.12297006' "$ANDROID_NDK_HOME/source.properties" || {
  echo 'Expected Android NDK r27b (27.1.12297006)' >&2
  exit 1
}
case "$(uname -s)" in
  Darwin) host=darwin-x86_64 ;;
  Linux) host=linux-x86_64 ;;
  *) echo 'Build on Linux or macOS' >&2; exit 1 ;;
esac
llvm=$(cd "$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/$host/bin" && pwd -P)
work=$(cd "$(mktemp -d /tmp/launcher-vt.XXXXXXXX)" && pwd -P)
trap 'rm -rf "$work"' EXIT
export ZIG_GLOBAL_CACHE_DIR="$work/zig-cache"
cd "$work"
fetch() {
  curl -fsSL --retry 3 --proto '=https' "$1" -o "$2"
  echo "$3  $2" | shasum -a 256 -c -
}
unpack() {
  mkdir "$2"
  tar xzf "$1" -C "$2" --strip-components=1
}

fetch https://codeload.github.com/vercel-labs/wterm/tar.gz/v0.6.1 wterm.tar.gz \
  11b8eb6b8c3ac868e950433b6290a89abb1628c7ea9d6c76eea2ebcb74821667
fetch https://codeload.github.com/ghostty-org/ghostty/tar.gz/v1.3.1 web.tar.gz \
  265837d3026b433f0e6b4e49d43153b915b0a19513f7edd8a8e693c559bd415b
fetch https://codeload.github.com/ghostty-org/ghostty/tar.gz/b0947378349eff70f7030dda0e6d022fae1e6fbd android.tar.gz \
  88b4ed23c7bda897e5e4fa2b1419912aab46e9d2b4ee8f4d2cd3503ff332e539
unpack wterm.tar.gz wterm
unpack android.tar.gz android
wrapper="$work/wterm/packages/@wterm/ghostty"
# Zig verifies the dependency hashes in the manifests. Use curl to support
# the same proxies and TLS roots as the archive downloads above.
for file in "$wrapper/zig/build.zig.zon" android/build.zig.zon; do
  url=$(grep -E 'https://deps.files.ghostty.org/(uucode|wuffs)-' "$file" | cut -d'"' -f2)
  curl -fsSL --retry 3 --proto '=https' "$url" -o "${url##*/}"
  zig fetch "$work/${url##*/}"
done
hash=$(zig fetch "$work/web.tar.gz")
grep -Fq "$hash" "$wrapper/zig/build.zig.zon"
web="$ZIG_GLOBAL_CACHE_DIR/p/$hash"
bash "$wrapper/scripts/patch-ghostty-wasm.sh" "$web"
for source in "$web" android; do
  python3 "$root/scripts/patch-ghostty-vt.py" "$source"
done
(cd "$wrapper/zig" && zig build -j3 -Doptimize=ReleaseSmall --prefix "$work/webout")

for abi in arm64-v8a x86_64; do
  arch=$abi
  if [ "$abi" = arm64-v8a ]; then arch=aarch64; fi
  (cd android && zig build -j3 -Demit-lib-vt -Dtarget="$arch-linux-android" \
    -Dsimd=false -Doptimize=ReleaseFast -Dstrip=true --prefix "$work/$abi")
  # Drop debug info and absolute build cache paths from the archive members.
  (cd "$abi"
   "$llvm/llvm-strip" --strip-debug -o stripped.a lib/libghostty-vt.a
   "$llvm/llvm-ar" x stripped.a
   "$llvm/llvm-ar" rcsD libghostty-vt.a libghostty-vt-static_zcu.o compiler_rt.o)
done
python3 - <<'PY'
from pathlib import Path
import gzip
import tarfile

with gzip.GzipFile("android-vt.tar.gz", "wb", mtime=0) as out:
    with tarfile.open(fileobj=out, mode="w") as archive:
        for abi in ("arm64-v8a", "x86_64"):
            lib = Path(abi, "libghostty-vt.a")
            entry = tarfile.TarInfo(lib.as_posix())
            entry.size = lib.stat().st_size
            with lib.open("rb") as src:
                archive.addfile(entry, src)
PY
install -m 644 webout/bin/ghostty-vt.wasm "$root/apps/web/src/lib/ghostty-vt.wasm"
cp android-vt.tar.gz "$root/resources/terminal/"
shasum -a 256 webout/bin/ghostty-vt.wasm android-vt.tar.gz
