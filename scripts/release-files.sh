#!/bin/sh
# Puts the files of the built app into one folder, with `latest.json`, which the
# app and the command read to find a newer version, and the release notes.
# Used by .github/workflows/release.yml: release-files.sh <version> <folder>
set -eu

version="$1"
out="$2"
built="target/universal-apple-darwin/release/bundle"
app="Swarmyard_${version}_universal.app.tar.gz"

rm -rf "$out"
mkdir -p "$out"
cp "$built/macos/Swarmyard.app.tar.gz" "$out/$app"
cp "$built/dmg/Swarmyard_${version}_universal.dmg" "$out/"

# The section of this version in the changelog.
awk -v v="## $version" '$0 == v || index($0, v " ") == 1 { on = 1; next } /^## / { on = 0 } on' \
  CHANGELOG.md > "$out/notes.md"
[ -s "$out/notes.md" ] || { echo "CHANGELOG.md has no section for $version" >&2; exit 1; }

jq -n --arg version "$version" \
  --arg date "$(date -u +%Y-%m-%dT%H:%M:%SZ)" \
  --arg url "https://github.com/MilosMosovsky/swarmyard/releases/download/v$version/$app" \
  --arg signature "$(cat "$built/macos/Swarmyard.app.tar.gz.sig")" \
  '{url: $url, signature: $signature} as $file
   | {version: $version, pub_date: $date,
      platforms: {"darwin-aarch64": $file, "darwin-x86_64": $file}}' > "$out/latest.json"
