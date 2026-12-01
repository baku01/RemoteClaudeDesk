#!/usr/bin/env bash
# Packages a release build into dist/:
#   RemoteClaudeDesk-<version>-<label>.zip      what people download (.app on macOS, .exe on Windows)
#   remote-claude-desk-<target>[.exe]           the bare executable the in-app updater installs
#   remote-claude-desk-<target>[.exe].sha256    its checksum, verified before installing
#   remote-claude-desk-<target>.app.zip[.sha256]  macOS: the whole signed .app, which the
#                                               updater installs instead of the executable
#
# macOS releases are signed with packaging/macos/release-cert.pem; the private key comes from
# MACOS_SIGNING_KEY (PEM) and `rcodesign` from RCODESIGN. macOS ties the Accessibility and
# Screen Recording permissions to the designated requirement, which then names that
# certificate instead of the hash of one build, so they survive updates. Without the key the
# signature is ad hoc (fine for local packaging; CI refuses).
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
trap 'rm -rf "$staging"' EXIT

# $1: the .app. `codesign` only signs with a trusted certificate, and trusting one on a CI
# runner needs an interactive prompt; `rcodesign` signs with the key file directly.
sign_release() {
  local app="$1" cert="$root/packaging/macos/release-cert.pem" id leaf requirement
  : "${RCODESIGN:?RCODESIGN must point to rcodesign}"
  id=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$app/Contents/Info.plist")
  leaf=$(openssl x509 -in "$cert" -outform DER | shasum -a 1 | awk '{print $1}')
  requirement="identifier \"$id\" and certificate leaf = H\"$leaf\""
  (umask 077 && printf '%s\n' "$MACOS_SIGNING_KEY" > "$staging/key.pem")
  csreq -r "=$requirement" -b "$staging/designated.req"
  "$RCODESIGN" sign --pem-file "$staging/key.pem" --pem-file "$cert" \
    --code-requirements-file "$staging/designated.req" --timestamp-url none "$app"
  rm -f "$staging/key.pem"
  # Exactly this requirement, or the permissions would again belong to one build only.
  codesign --verify --strict -R "=$requirement" "$app"
  codesign --display -r- "$app"
}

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
    # Apple Silicon only runs signed code. The bare executable is only for updaters from
    # before the .app was installed whole; an ad-hoc signature does there.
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
    # Sign the bundle as a whole: Gatekeeper verifies it (Info.plist included) on first open.
    if [ -n "${MACOS_SIGNING_KEY:-}" ]; then
      sign_release "$app"
    elif [ "${CI:-}" = true ]; then
      echo "MACOS_SIGNING_KEY is not set: a release signed ad hoc would lose the screen permissions on every update" >&2
      exit 1
    else
      codesign --force --sign - "$app"
    fi
    codesign --verify --strict "$app"
    # No extended attributes: they would show up in the zip as ._* files.
    ditto -c -k --norsrc --noextattr --noqtn --keepParent "$app" "$dist/RemoteClaudeDesk-$version-$label.zip"
    cp "$dist/RemoteClaudeDesk-$version-$label.zip" "$dist/$bin-$target.app.zip"
    checksum "$bin-$target.app.zip"
    ;;
  *)
    echo "unsupported target: $target" >&2
    exit 1
    ;;
esac

rm -rf "$staging"
ls -l "$dist"
