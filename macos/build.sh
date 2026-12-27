#!/bin/bash
# Run on an arm64 Mac with Xcode. --check builds without registering any domains.
set -euo pipefail
cd "$(dirname "$0")/.."
[[ $(uname -s) = Darwin && $(uname -m) = arm64 ]] || { echo "Requires an Apple Silicon Mac"; exit 1; }
export MACOSX_DEPLOYMENT_TARGET=15.0
export ARC_BUNDLE_ID="${ARC_BUNDLE_ID:-io.github.fengchendian.ArcSync}"
if [[ ${1:-} = --check ]]; then
    export ARC_TEAM_ID=TESTTEAM01
    identity=-
    profile=debug
    mode=--profile=dev
else
    : "${ARC_TEAM_ID:?Missing team ID}" "${ARC_SIGN_IDENTITY:?Missing Developer ID Application identity}"
    : "${ARC_APP_PROFILE:?Missing application profile}" "${ARC_EXTENSION_PROFILE:?Missing extension profile}"
    identity="$ARC_SIGN_IDENTITY"
    profile=release
    mode=--release
fi
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"
target=aarch64-apple-darwin
out="$CARGO_TARGET_DIR/$target/$profile"
work=$(mktemp -d "${TMPDIR:-/tmp}/arc-bundle.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
app="$work/Arc.app"
ext="$app/Contents/PlugIns/ArcFileProvider.appex"
export ARC_NATIVE_DIR="$out/native"
mkdir -p "$ARC_NATIVE_DIR" "$app/Contents/"{MacOS,Resources,Frameworks} "$ext/Contents/"{MacOS,Frameworks}
version=$(awk -F '"' '/^version = / {print $2; exit}' Cargo.toml)
python3 macos/bundle.py "$app" "$version"
cargo build --locked --target "$target" "$mode" --bin arc --example arc_provider
cp "$out/arc" "$app/Contents/MacOS/Arc"
cp "$out/examples/libarc_provider.dylib" "$ext/Contents/Frameworks/"
for bundle in "$app" "$ext"; do
    cp "$ARC_NATIVE_DIR/libArcPlatform.dylib" "$bundle/Contents/Frameworks/"
    plutil -lint "$bundle/Contents/Info.plist"
done
xcrun --sdk macosx swiftc -swift-version 5 -target arm64-apple-macosx15.0 \
    -application-extension -parse-as-library -emit-executable -module-name ArcFileProvider \
    -import-objc-header macos/ArcProvider.h macos/Provider.swift \
    -L "$ext/Contents/Frameworks" -larc_provider -framework FileProvider -framework Foundation \
    -Xlinker -e -Xlinker _NSExtensionMain -Xlinker -rpath -Xlinker @executable_path/../Frameworks \
    -o "$ext/Contents/MacOS/ArcFileProvider"
mkdir "$work/Arc.iconset"
for n in 16 32 128 256 512; do
    for scale in 1 2; do
        suffix=""; if [[ $scale = 2 ]]; then suffix=@2x; fi
        sips -s format png -z "$((n*scale))" "$((n*scale))" assets/icon.ico \
            --out "$work/Arc.iconset/icon_${n}x${n}${suffix}.png" >/dev/null
    done
done
iconutil -c icns "$work/Arc.iconset" -o "$app/Contents/Resources/Arc.icns"
if [[ $identity != - ]]; then
    cp "$ARC_APP_PROFILE" "$app/Contents/embedded.provisionprofile"
    cp "$ARC_EXTENSION_PROFILE" "$ext/Contents/embedded.provisionprofile"
fi
for library in "$ext"/Contents/Frameworks/*.dylib "$app"/Contents/Frameworks/*.dylib; do
    codesign --force --options runtime --sign "$identity" "$library"
done
for bundle in "$ext" "$app"; do
    name=$(basename "$bundle"); name=${name%.*}
    lipo -verify_arch arm64 "$bundle/Contents/MacOS/$name"
    codesign --force --options runtime --sign "$identity" --entitlements "$work/$name.entitlements" "$bundle"
done
codesign --verify --deep --strict --verbose=2 "$app"
if [[ $identity = - ]]; then
    echo "arm64 build verified. No domain registered."
    exit 0
fi
image="$out/Arc-$version-arm64.dmg"
mkdir "$work/image"
mv "$app" "$work/image/"
ln -s /Applications "$work/image/Applications"
hdiutil create -ov -format UDZO -volname Arc -srcfolder "$work/image" "$image"
codesign --force --sign "$identity" "$image"
if [[ -n ${ARC_NOTARY_PROFILE:-} ]]; then
    xcrun notarytool submit "$image" --keychain-profile "$ARC_NOTARY_PROFILE" --wait
    xcrun stapler staple "$image"
fi
echo "$image"
