#!/bin/zsh
# One pinned Swift/C ABI for the macOS build and the iOS Expo module.
set -euo pipefail
export LC_ALL=C
root=${0:A:h:h}
platform=${1:?expected macos, ios or resources}
destination=${2:A}
[[ -n "${2:-}" && "$destination" != / ]] || exit 2
cache="$root/.launcher-cache/ghostty"
mkdir -p "$cache" "${destination:h}"
stage=$(mktemp -d "${destination:h}/.ghostty-XXXXXX")
trap 'rm -rf "$stage"' EXIT
version=2.2.2026121401
display=3.0.1
if [[ $platform == resources && ${3:-} == debug && ! -f "$cache/libghostty-spm-$version.tgz" ]]; then
    exit 0 # Offline debug fallback without the terminal.
fi

# Never compile an unverified cache entry. Only an unavailable download may
# select the debug fallback in build.rs. Integrity and extraction errors fail.
fetch() {
    local url=$1 name=$2 sha=$3
    if [[ ! -f "$cache/$name" ]]; then
        if [[ ${CARGO_NET_OFFLINE:-false} == true ]]; then exit 77; fi
        curl --fail --silent --show-error --location --proto '=https' --retry 2 \
            --connect-timeout 10 --max-time 180 "$url" -o "$stage/$name" || exit 77
        (cd "$stage"; echo "$sha  $name" | shasum -a 256 --check)
        mv -f "$stage/$name" "$cache/$name"
    else
        (cd "$cache"; echo "$sha  $name" | shasum -a 256 --check)
    fi
}

vendor="$stage/vendor"
mkdir -p "$vendor"
fetch "https://codeload.github.com/Lakr233/libghostty-spm/tar.gz/refs/tags/$version" \
    "libghostty-spm-$version.tgz" e190297152331fcbf31b8303271a135b65d0ed66e511c50e803e115751bb4ffd
tar -xzf "$cache/libghostty-spm-$version.tgz" -C "$vendor" --strip-components=2 \
    "libghostty-spm-$version/Sources/GhosttyKit" "libghostty-spm-$version/Sources/GhosttyTerminal"

cp -R "$root/resources/terminal/"*.lproj "$vendor/GhosttyTerminal/Resources/Localization/"
if [[ $platform == resources ]]; then
    # Match the SwiftPM resource layout in a flat bundle under Contents/Resources.
    resources="$vendor/GhosttyTerminal/Resources"
    mkdir -p "$stage/bundle"
    mv "$resources/Ghostty" "$resources/terminfo" "$resources/Localization/"*.lproj "$stage/bundle/"
    mv "$stage/bundle" "$destination"
    exit 0
fi

fetch "https://codeload.github.com/Lakr233/DisplayLink/tar.gz/refs/tags/$display" \
    "DisplayLink-$display.tgz" dc8f221e2fbd7fd56f66d8af055574892a95065e9094be1c046f523d6707136f
tar -xzf "$cache/DisplayLink-$display.tgz" -C "$vendor" --strip-components=2 "DisplayLink-$display/Sources/DisplayLink"
fetch 'https://github.com/Lakr233/libghostty-spm/releases/download/upstream.e92100b9874c/GhosttyKit.xcframework.zip' \
    'GhosttyKit-e92100b9874c.zip' a80aeef0fe520f19d394a0cb692ec02070e7a63987d6fc3305d7bb1ca6dc97aa
cp "$root/resources/terminal/LauncherClipboard.swift" "$vendor/GhosttyTerminal/"
mkdir -p "$vendor/Frameworks"
case $platform in
    macos)
        unzip -qo "$cache/GhosttyKit-e92100b9874c.zip" 'GhosttyKit.xcframework/macos-arm64_x86_64/*' -d "$vendor/Frameworks"
        ;;
    ios)
        unzip -qo "$cache/GhosttyKit-e92100b9874c.zip" -d "$vendor/Frameworks"
        ;;
    *) exit 2 ;;
esac
# Replacing just the generated trees keeps CocoaPods privacy and license files.
mkdir -p "$destination"
for item in GhosttyKit GhosttyTerminal DisplayLink Frameworks; do
    rm -rf "$destination/$item"
    mv "$vendor/$item" "$destination/"
done
