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

vendor="$output/vendor"
zsh "$root/scripts/ghostty-apple.sh" macos "$vendor"

# Compile the adapter in the GhosttyTerminal module for access to its surface.
# Statically link one target slice, with no private framework to sign.
arch=${CARGO_CFG_TARGET_ARCH/aarch64/arm64}
args=(-target "$arch-apple-macosx13.0" -swift-version 6 -parse-as-library
      -module-cache-path "$output/cache" -I "$vendor/$slice/Headers" -I "$output"
      -whole-module-optimization -emit-object -emit-module)
if [[ ${PROFILE:-debug} == release ]]; then args+=(-O); fi
if [[ ${1:-} == --test ]]; then args+=(-enable-testing); fi
for module in GhosttyKit DisplayLink GhosttyTerminal; do
    files=("$vendor/$module"/**/*.swift)
    files=(${files:#*/Platform/UIKit/*})
    if [[ "$module" == GhosttyTerminal ]]; then
        files+=("$root/resources/terminal/LauncherTerminal.swift")
    fi
    xcrun swiftc "${args[@]}" -module-name "$module" -emit-module-path "$module.swiftmodule" \
        -o "$module.o" "${files[@]}"
done
xcrun libtool -static -arch_only "$arch" -o liblauncher_ghostty.a \
    GhosttyTerminal.o GhosttyKit.o DisplayLink.o "$vendor/$slice/libghostty.a"

if [[ ${1:-} == --test ]]; then
    xcrun swiftc -target "$arch-apple-macosx13.0" -swift-version 6 -module-cache-path "$output/cache" \
        -I "$output" -I "$vendor/$slice/Headers" "$root/scripts/test-ghostty.swift" \
        liblauncher_ghostty.a -lc++ -framework Metal -framework AppKit -framework Carbon \
        -framework IOKit -framework MetalKit -o test-ghostty
    rm -rf Launcher_GhosttyTerminal.bundle
    zsh "$root/scripts/ghostty-apple.sh" resources "$output/Launcher_GhosttyTerminal.bundle"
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
