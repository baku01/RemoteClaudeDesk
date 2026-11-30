#!/usr/bin/env bash
# Packages a release build into dist/:
#   RemoteClaudeDesk-<version>-<label>.zip      what people download (.app on macOS, .exe on Windows)
#   remote-claude-desk-<target>[.exe]           the bare executable the in-app updater installs
#   remote-claude-desk-<target>[.exe].sha256    its checksum, verified before installing
#
# Usage: scripts/package.sh <target triple> <label> <version>
set -euo pipefail

target="$1"
label="$2"
version="$3"
bin=remote-claude-desk
root="$(pwd)"
dist="$root/dist"
mkdir -p "$dist"
staging="$(mktemp -d)"

checksum() {
  # $1: file name inside dist/
  (cd "$dist" && if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1"; else shasum -a 256 "$1"; fi) |
    awk '{print $1}' > "$dist/$1.sha256.tmp"
  printf '%s  %s\n' "$(cat "$dist/$1.sha256.tmp")" "$1" > "$dist/$1.sha256"
  rm "$dist/$1.sha256.tmp"
}

case "$target" in
  *windows*)
    exe="target/$target/release/$bin.exe"
    cp "$exe" "$dist/$bin-$target.exe"
    checksum "$bin-$target.exe"
    mkdir "$staging/RemoteClaudeDesk"
    cp "$exe" "$staging/RemoteClaudeDesk/RemoteClaudeDesk.exe"
    cp README.md "$staging/RemoteClaudeDesk/"
    (cd "$staging" && 7z a -tzip "$dist/RemoteClaudeDesk-$version-$label.zip" RemoteClaudeDesk >/dev/null)
    ;;
  *apple-darwin*)
    exe="target/$target/release/$bin"
    # Apple Silicon only runs signed code; an ad-hoc signature is enough for a downloaded app
    # that the user opens once with right-click > Open.
    codesign --force --sign - "$exe"
    cp "$exe" "$dist/$bin-$target"
    checksum "$bin-$target"
    app="$staging/RemoteClaudeDesk.app"
    mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
    cp "$exe" "$app/Contents/MacOS/$bin"
    cp packaging/macos/AppIcon.icns "$app/Contents/Resources/AppIcon.icns"
    printf 'APPL????' > "$app/Contents/PkgInfo"
    sed "s/__VERSION__/$version/g" packaging/macos/Info.plist > "$app/Contents/Info.plist"
    plutil -lint "$app/Contents/Info.plist"
    # Sign the bundle as a whole too: Gatekeeper verifies it (Info.plist included) on first open.
    codesign --force --sign - "$app"
    codesign --verify --strict "$app"
    # No extended attributes: they would show up in the zip as ._* files.
    ditto -c -k --norsrc --noextattr --noqtn --keepParent "$app" "$dist/RemoteClaudeDesk-$version-$label.zip"
    ;;
  *)
    echo "unsupported target: $target" >&2
    exit 1
    ;;
esac

rm -rf "$staging"
ls -l "$dist"
