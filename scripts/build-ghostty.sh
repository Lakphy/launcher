#!/bin/zsh
# Invoked by build.rs on macOS. The desktop needs only the Apple sources and
# the macOS archive. No npm install scripts or mobile build tools are involved.
set -euo pipefail
export LC_ALL=C
root=${0:A:h:h}
if [[ ${1:-} == --test ]]; then
    OUT_DIR=${OUT_DIR:-$root/target/ghostty-test}
    CARGO_CFG_TARGET_ARCH=$(uname -m)
fi
output=${OUT_DIR:A}/ghostty
slice=Frameworks/GhosttyKit.xcframework/macos-arm64_x86_64
mkdir -p "$output"
cd "$output"

# expo-libghostty 0.8.1 vendors libghostty-spm 1.2.11 and MSDisplayLink 2.1.0.
# Verify the actual compiler inputs even if they came from node_modules.
# The iOS-only Return-key patch never enters the macOS build.
verified() (
    [[ -f "$1/$slice/libghostty.a" ]] || return 1
    cd "$1"
    local -a files=(GhosttyKit/**/*.swift(N) GhosttyTerminal/**/*.swift(N) MSDisplayLink/**/*.swift(N))
    files=(${files:#*/Platform/UIKit/*})
    [[ ${#files} -gt 0 ]] || return 1
    [[ $(shasum -a 256 "${files[@]}" | shasum -a 256) == '85d1d6c6c67f0235dfa52edeb8fc3da022725e9295afbb30b375cbf4fc40980e  -' ]] || return 1
    cd "$slice"
    [[ $(shasum -a 256 Headers/**/*(.) libghostty.a | shasum -a 256) == 'c7614d94f13a07392b3e9f8cd3ec39984812360d4a998b2b5c992ad2b5537ba6  -' ]]
)

# Only a missing download allows the debug fallback. A hash mismatch, bad
# archive, compiler error, or unresolved library is always a build failure.
fetch() {
    if [[ ${CARGO_NET_OFFLINE:-false} == true ]]; then exit 77; fi
    curl --fail --silent --show-error --location --proto '=https' --retry 1 \
        --connect-timeout 10 --max-time 120 "$1" -o "$2" || exit 77
    echo "$3  $2" | shasum -a 256 --check
}

vendor="$root/node_modules/expo-libghostty/ios/vendor"
if ! verified "$vendor"; then
    vendor="$output/package/ios/vendor"
    if ! verified "$vendor"; then
        fetch 'https://registry.npmjs.org/expo-libghostty/-/expo-libghostty-0.8.1.tgz' sources.tgz \
            e3ec6b1eb5c4edb02a895a847e3141bbf407dfd89376b25aafbe8d5998865e1e
        fetch 'https://github.com/Lakr233/libghostty-spm/releases/download/storage.1.2.11/GhosttyKit.xcframework.zip' GhosttyKit.zip \
            584773c3aae93fe231e6aa553032f4ac1a9c4f507538b012f72774ca1354fcd1
        tar -xzf sources.tgz package/ios/vendor
        mkdir -p "$vendor/Frameworks"
        unzip -oq GhosttyKit.zip 'GhosttyKit.xcframework/macos-arm64_x86_64/*' -d "$vendor/Frameworks"
        rm sources.tgz GhosttyKit.zip
        verified "$vendor" || { echo "Ghostty compiler input checksum mismatch" >&2; exit 1; }
    fi
fi

# Compile the adapter in GhosttyTerminal's module to access the session's
# output queue barrier. Statically link the Swift objects and the one target
# slice into Launcher, leaving no private framework to copy, load or sign.
arch=${CARGO_CFG_TARGET_ARCH/aarch64/arm64}
args=(-target "$arch-apple-macosx13.0" -swift-version 6 -parse-as-library
      -module-cache-path "$output/cache" -I "$vendor/$slice/Headers" -I "$output"
      -whole-module-optimization -emit-object -emit-module)
if [[ ${PROFILE:-debug} == release ]]; then args+=(-O); fi
for module in GhosttyKit MSDisplayLink GhosttyTerminal; do
    files=("$vendor/$module"/**/*.swift)
    files=(${files:#*/Platform/UIKit/*})
    if [[ "$module" == GhosttyTerminal ]]; then
        files+=("$root/resources/terminal/LauncherTerminal.swift")
    fi
    xcrun swiftc "${args[@]}" -module-name "$module" -emit-module-path "$module.swiftmodule" \
        -o "$module.o" "${files[@]}"
done
xcrun libtool -static -arch_only "$arch" -o liblauncher_ghostty.a \
    GhosttyTerminal.o GhosttyKit.o MSDisplayLink.o "$vendor/$slice/libghostty.a"

if [[ ${1:-} == --test ]]; then
    xcrun swiftc -target "$arch-apple-macosx13.0" -swift-version 6 -module-cache-path "$output/cache" \
        -I "$output" -I "$vendor/$slice/Headers" "$root/scripts/test-ghostty.swift" \
        liblauncher_ghostty.a -lc++ -framework Metal -framework AppKit -framework Carbon \
        -framework IOKit -framework MetalKit -o test-ghostty
    exec ./test-ghostty
fi

# rustc calls clang rather than swiftc for the final link. Supply Swift's
# library paths and the compatibility archive for the macOS 13 target.
swiftc=$(xcrun --find swiftc)
sdk=$(xcrun --sdk macosx --show-sdk-path)
echo "cargo:rustc-link-search=native=$output"
echo "cargo:rustc-link-search=native=${swiftc:h:h}/lib/swift/macosx"
echo "cargo:rustc-link-search=native=$sdk/usr/lib/swift"
echo "cargo:rustc-link-lib=static=launcher_ghostty"
echo "cargo:rustc-link-lib=static=swiftCompatibilityPacks"
echo "cargo:rustc-link-lib=c++"
for framework in Metal CoreText QuartzCore AppKit Carbon IOKit MetalKit; do
    echo "cargo:rustc-link-lib=framework=$framework"
done
echo 'cargo:rustc-link-arg=-Wl,-rpath,/usr/lib/swift'
