#!/bin/sh
# swarmyard installer:
#   curl -fsSL https://raw.githubusercontent.com/MilosMosovsky/swarmyard/main/scripts/install.sh | sh
# With the menu bar app (macOS):
#   curl -fsSL https://raw.githubusercontent.com/MilosMosovsky/swarmyard/main/scripts/install.sh | sh -s -- --app
# Env: SWARMYARD_VERSION (e.g. v0.1.0, default latest), SWARMYARD_BIN_DIR (default ~/.local/bin).
# SWARMYARD_APP_DIR (default /Applications). Run `swarmyard install` afterwards to set up skills and hooks.
set -eu

REPO="MilosMosovsky/swarmyard"
BIN_DIR="${SWARMYARD_BIN_DIR:-$HOME/.local/bin}"
APP_DIR="${SWARMYARD_APP_DIR:-/Applications}"

say() { printf '%s\n' "$*"; }
die() { printf 'error: %s\n' "$*" >&2; exit 1; }
have() { command -v "$1" >/dev/null 2>&1; }

app=false
case "${1:-}" in
  "") ;;
  --app) app=true ;;
  *) die "unknown option: $1 (only --app)" ;;
esac

have curl || die "curl is required"
have tar || die "tar is required"

case "$(uname -s)" in
  Darwin) os=darwin ;;
  Linux) os=linux ;;
  *) die "unsupported OS: $(uname -s) (macOS and Linux only)" ;;
esac
if $app && [ "$os" != darwin ]; then die "the app is for macOS only"; fi
case "$(uname -m)" in
  arm64|aarch64) arch=arm64 ;;
  x86_64|amd64) arch=amd64 ;;
  *) die "unsupported architecture: $(uname -m)" ;;
esac

version="${SWARMYARD_VERSION:-}"
if [ -z "$version" ]; then
  version="$(curl -fsSL "https://api.github.com/repos/$REPO/releases/latest" |
    sed -n 's/.*"tag_name": *"\([^"]*\)".*/\1/p' | head -n 1)"
  [ -n "$version" ] || die "could not determine the latest release; set SWARMYARD_VERSION"
fi
case "$version" in v*) ;; *) version="v$version" ;; esac
plain="${version#v}"

archive="swarmyard_${plain}_${os}_${arch}.tar.gz"
base="https://github.com/$REPO/releases/download/$version"

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT INT TERM

# Downloads a file of the release and compares it with the list of checksums.
fetch() {
  say "Downloading $1"
  curl -fsSL -o "$tmp/$1" "$base/$1" || die "download failed: $base/$1"
  expected="$(awk -v f="$1" '$2 == f { print $1 }' "$tmp/checksums.txt")"
  [ -n "$expected" ] || die "$1 not listed in checksums.txt"
  if have shasum; then
    actual="$(shasum -a 256 "$tmp/$1" | awk '{ print $1 }')"
  elif have sha256sum; then
    actual="$(sha256sum "$tmp/$1" | awk '{ print $1 }')"
  else
    die "need shasum or sha256sum to verify the download"
  fi
  [ "$expected" = "$actual" ] || die "checksum mismatch for $1"
}

curl -fsSL -o "$tmp/checksums.txt" "$base/checksums.txt" || die "download failed: $base/checksums.txt"
fetch "$archive"

tar -xzf "$tmp/$archive" -C "$tmp" swarmyard
mkdir -p "$BIN_DIR"
chmod 755 "$tmp/swarmyard"
# Beside the old one first, so a running copy is never half overwritten.
mv "$tmp/swarmyard" "$BIN_DIR/.swarmyard.new"
mv -f "$BIN_DIR/.swarmyard.new" "$BIN_DIR/swarmyard"
# Unsigned binary: let macOS run it without the Gatekeeper prompt.
[ "$os" = darwin ] && xattr -d com.apple.quarantine "$BIN_DIR/swarmyard" 2>/dev/null || true

say "Installed $BIN_DIR/swarmyard"

if $app; then
  bundle="Swarmyard_${plain}_universal.app.tar.gz"
  fetch "$bundle"
  mkdir "$tmp/app"
  tar -xzf "$tmp/$bundle" -C "$tmp/app"
  mkdir -p "$APP_DIR"
  [ -w "$APP_DIR" ] || die "cannot write to $APP_DIR; set SWARMYARD_APP_DIR to another folder"
  if [ -e "$APP_DIR/Swarmyard.app" ]; then mv "$APP_DIR/Swarmyard.app" "$tmp/old.app"; fi
  mv "$tmp/app/Swarmyard.app" "$APP_DIR/Swarmyard.app"
  say "Installed $APP_DIR/Swarmyard.app"
fi
case ":$PATH:" in
  *":$BIN_DIR:"*) ;;
  *) say "Note: $BIN_DIR is not on your PATH. Add this to your shell profile:"
     say "  export PATH=\"$BIN_DIR:\$PATH\"" ;;
esac

say ""
say "Next:"
say "  swarmyard install --dry-run   preview skills, hooks, and MCP setup changes"
say "  swarmyard install             install skills, hooks, dispatch instructions, and Codex trust"
say "  swarmyard status              show current quota pacing and reset advice"
