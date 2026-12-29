#!/bin/sh
# Turns the built release files into the exact nine signed files in <out>, with
# release notes in <out>.notes.md beside it. Run from the repository root:
#   scripts/release-files.sh <version> <built> <out>
set -eu

die() { printf 'error: %s\n' "$*" >&2; exit 1; }

[ "$#" -eq 3 ] || die "usage: $0 <version> <built> <out>"
version="$1"
built="$2"
out="$3"

# Strip trailing slashes so <out>.notes.md lands beside <out>, not inside it.
while [ "${built%/}" != "$built" ] && [ "$built" != "/" ]; do built="${built%/}"; done
while [ "${out%/}" != "$out" ] && [ "$out" != "/" ]; do out="${out%/}"; done
[ -n "$version" ] || die "version must not be empty"
[ -n "$built" ] || die "built folder must not be empty"
case "$out" in ""|/) die "invalid output folder: $out" ;; esac

app="Swarmyard_${version}_universal.app.tar.gz"
dmg="Swarmyard_${version}_universal.dmg"
app_in="$built/app/Swarmyard.app.tar.gz"
dmg_in="$built/app/$dmg"

require_file() {
  [ -f "$1" ] || die "missing input file: $1"
}

require_file "LICENSE"
require_file "README.md"
require_file "CHANGELOG.md"
for target in \
  aarch64-apple-darwin \
  x86_64-apple-darwin \
  aarch64-unknown-linux-musl \
  x86_64-unknown-linux-musl
do
  require_file "$built/swarmyard-$target/swarmyard"
done
require_file "$app_in"
require_file "$dmg_in"

tmpdir="${TMPDIR:-/tmp}"
stage="$(mktemp -d "${tmpdir%/}/swarmyard-release.XXXXXX")"
trap 'rm -rf "$stage"' EXIT INT TERM

# Extract this version's section before touching <out> so a missing section leaves nothing behind.
awk -v v="## $version" '$0 == v || index($0, v " ") == 1 { on = 1; next } /^## / { on = 0 } on' \
  CHANGELOG.md > "$stage/notes.md"
[ -s "$stage/notes.md" ] || die "CHANGELOG.md has no section for $version"

[ -n "${TAURI_SIGNING_PRIVATE_KEY:-}" ] || die "TAURI_SIGNING_PRIVATE_KEY is not set"

if command -v sha256sum >/dev/null 2>&1; then
  hasher="sha256sum"
elif command -v shasum >/dev/null 2>&1; then
  hasher="shasum"
else
  die "need sha256sum or shasum"
fi

rm -rf "$out"
mkdir -p "$out"
cp "$stage/notes.md" "$out.notes.md"
cp "$app_in" "$out/$app"
cp "$dmg_in" "$out/$dmg"

# Stage each archive so entry names stay at the root without a leading ./ or
# macOS metadata, and the tool is executable even if the artifact lost its mode.
pack_tool() {
  target="$1"
  os="$2"
  arch="$3"
  dir="$stage/$target"
  archive="$out/swarmyard_${version}_${os}_${arch}.tar.gz"
  mkdir -p "$dir"
  cp LICENSE README.md "$dir/"
  cp "$built/swarmyard-$target/swarmyard" "$dir/swarmyard"
  chmod 755 "$dir/swarmyard"
  case "$(tar --version 2>/dev/null || true)" in
    *bsdtar*)
      COPYFILE_DISABLE=1 tar --no-mac-metadata --no-xattrs -C "$dir" -czf "$archive" LICENSE README.md swarmyard
      ;;
    *)
      COPYFILE_DISABLE=1 tar -C "$dir" -czf "$archive" LICENSE README.md swarmyard
      ;;
  esac
}

pack_tool aarch64-apple-darwin darwin arm64
pack_tool x86_64-apple-darwin darwin amd64
pack_tool aarch64-unknown-linux-musl linux arm64
pack_tool x86_64-unknown-linux-musl linux amd64

# Tauri binds the app version into the updater signature; only latest.json keeps it.
bunx @tauri-apps/cli@2.13.1 signer sign --app-version "$version" "$out/$app"
[ -s "$out/$app.sig" ] || die "signing did not produce $out/$app.sig"
jq -n --arg version "$version" \
  --arg date "$(date -u +%Y-%m-%dT%H:%M:%SZ)" \
  --arg url "https://github.com/MilosMosovsky/swarmyard/releases/download/v$version/$app" \
  --arg signature "$(cat "$out/$app.sig")" \
  '{url: $url, signature: $signature} as $file
   | {version: $version, pub_date: $date,
      platforms: {"darwin-aarch64": $file, "darwin-x86_64": $file}}' > "$out/latest.json"
rm -f "$out/$app.sig"

# Run inside <out> so each line has only the hash, two spaces and the file name.
(
  cd "$out"
  set -- \
    "$app" \
    "$dmg" \
    "swarmyard_${version}_darwin_amd64.tar.gz" \
    "swarmyard_${version}_darwin_arm64.tar.gz" \
    "swarmyard_${version}_linux_amd64.tar.gz" \
    "swarmyard_${version}_linux_arm64.tar.gz"
  if [ "$hasher" = "sha256sum" ]; then
    sha256sum "$@" > checksums.txt
  else
    shasum -a 256 "$@" > checksums.txt
  fi
)

bunx @tauri-apps/cli@2.13.1 signer sign "$out/checksums.txt"
[ -s "$out/checksums.txt.sig" ] || die "signing did not produce $out/checksums.txt.sig"
