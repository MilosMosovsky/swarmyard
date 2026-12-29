#!/bin/sh
# Checks scripts/release-files.sh with small stand-in inputs and a throwaway
# signing key in a temporary folder. Never reads a real key or edits CHANGELOG.md.
set -eu

repo="$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)"
tmpdir="${TMPDIR:-/tmp}"
tmp="$(mktemp -d "${tmpdir%/}/swarmyard-release-test.XXXXXX")"
trap 'rm -rf "$tmp"' EXIT INT TERM

die() { printf 'fail: %s\n' "$*" >&2; exit 1; }

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{ print $1 }'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | awk '{ print $1 }'
  else
    die "need sha256sum or shasum"
  fi
}

version="1.2.3"
work="$tmp/work"
built="$tmp/built"
out="$tmp/out"
mkdir -p "$work" "$built/app"

cp "$repo/LICENSE" "$repo/README.md" "$work/"
cat > "$work/CHANGELOG.md" <<'EOF'
# Changelog

## 1.2.3

- Test release notes.

## 1.2.2

- Older notes.
EOF

# Stand-in tool programs without the executable bit, as uploaded artifacts arrive.
for target in \
  aarch64-apple-darwin \
  x86_64-apple-darwin \
  aarch64-unknown-linux-musl \
  x86_64-unknown-linux-musl
do
  mkdir -p "$built/swarmyard-$target"
  printf 'program for %s\n' "$target" > "$built/swarmyard-$target/swarmyard"
  chmod 644 "$built/swarmyard-$target/swarmyard"
done
printf 'stand-in app archive\n' > "$built/app/Swarmyard.app.tar.gz"
printf 'stand-in disk image\n' > "$built/app/Swarmyard_${version}_universal.dmg"

# Throwaway key pair so no real signing key is ever touched.
password="test-password"
bunx @tauri-apps/cli@2.13.1 signer generate --ci -w "$tmp/key" -p "$password" </dev/null >/dev/null
key="$(cat "$tmp/key")"
pubkey="$(cat "$tmp/key.pub")"

(
  cd "$work"
  TAURI_SIGNING_PRIVATE_KEY="$key" \
  TAURI_SIGNING_PRIVATE_KEY_PASSWORD="$password" \
  sh "$repo/scripts/release-files.sh" "$version" "$built" "$out"
)

# Output folder must contain only the nine release files.
expected_files="$(printf '%s\n' \
  "Swarmyard_${version}_universal.app.tar.gz" \
  "Swarmyard_${version}_universal.dmg" \
  "checksums.txt" \
  "checksums.txt.sig" \
  "latest.json" \
  "swarmyard_${version}_darwin_amd64.tar.gz" \
  "swarmyard_${version}_darwin_arm64.tar.gz" \
  "swarmyard_${version}_linux_amd64.tar.gz" \
  "swarmyard_${version}_linux_arm64.tar.gz")"
actual_files="$(ls -A "$out" | LC_ALL=C sort)"
[ "$actual_files" = "$expected_files" ] || die "unexpected files in output:
$actual_files"

# Release notes sit beside the output folder.
[ -f "$out.notes.md" ] || die "missing $out.notes.md"
grep -q "Test release notes." "$out.notes.md" || die "notes missing 1.2.3 section"
! grep -q "Older notes." "$out.notes.md" || die "notes included 1.2.2 section"

# Each tool archive holds only LICENSE, README.md and an executable swarmyard.
expected_entries="$(printf '%s\n' LICENSE README.md swarmyard)"
check_archive() {
  target="$1"
  archive="$2"
  entries="$(tar -tzf "$out/$archive" | LC_ALL=C sort)"
  [ "$entries" = "$expected_entries" ] || die "$archive has unexpected entries:
$entries"
  extract="$tmp/extract/$target"
  mkdir -p "$extract"
  tar -xzf "$out/$archive" -C "$extract" swarmyard
  [ -x "$extract/swarmyard" ] || die "$archive swarmyard is not executable"
  [ "$(cat "$extract/swarmyard")" = "program for $target" ] || die "$archive holds wrong program"
}
check_archive aarch64-apple-darwin "swarmyard_${version}_darwin_arm64.tar.gz"
check_archive x86_64-apple-darwin "swarmyard_${version}_darwin_amd64.tar.gz"
check_archive aarch64-unknown-linux-musl "swarmyard_${version}_linux_arm64.tar.gz"
check_archive x86_64-unknown-linux-musl "swarmyard_${version}_linux_amd64.tar.gz"

# checksums.txt covers the six archives with checksum, two spaces and file name.
expected_sums="$(printf '%s\n' \
  "Swarmyard_${version}_universal.app.tar.gz" \
  "Swarmyard_${version}_universal.dmg" \
  "swarmyard_${version}_darwin_amd64.tar.gz" \
  "swarmyard_${version}_darwin_arm64.tar.gz" \
  "swarmyard_${version}_linux_amd64.tar.gz" \
  "swarmyard_${version}_linux_arm64.tar.gz")"
[ "$(wc -l < "$out/checksums.txt" | tr -d ' ')" -eq 6 ] || die "checksums.txt must have 6 lines"
: > "$tmp/sum-names"
while IFS= read -r line; do
  case "$line" in
    *"  "*"  "*) die "checksums.txt line has extra spaces: $line" ;;
    *"  "*) ;;
    *) die "checksums.txt line must use two spaces: $line" ;;
  esac
  sum="${line%%  *}"
  name="${line#*  }"
  case "$sum" in
    *[!0-9a-f]*) die "checksums.txt has invalid hex: $line" ;;
  esac
  [ "${#sum}" -eq 64 ] || die "checksums.txt has wrong checksum length: $line"
  case "$name" in
    *" "*|*/*) die "checksums.txt has unexpected file name: $name" ;;
  esac
  [ -f "$out/$name" ] || die "checksums.txt names missing file: $name"
  [ "$sum" = "$(sha256_of "$out/$name")" ] || die "checksum mismatch for $name"
  printf '%s\n' "$name" >> "$tmp/sum-names"
done < "$out/checksums.txt"
[ "$(LC_ALL=C sort "$tmp/sum-names")" = "$expected_sums" ] || die "checksums.txt covers wrong files"

# latest.json names both macOS platforms with the same address and signature.
jq -e \
  --arg version "$version" \
  --arg url "https://github.com/MilosMosovsky/swarmyard/releases/download/v${version}/Swarmyard_${version}_universal.app.tar.gz" \
  '
  .version == $version
  and (.pub_date | type == "string" and length > 0)
  and (.platforms | keys | sort == ["darwin-aarch64", "darwin-x86_64"])
  and .platforms["darwin-aarch64"].url == $url
  and .platforms["darwin-aarch64"] == .platforms["darwin-x86_64"]
  and (.platforms["darwin-aarch64"].signature | type == "string" and length > 0)
  ' "$out/latest.json" >/dev/null || die "latest.json has unexpected shape"

# Verify both signatures with the same Rust test the release workflow runs.
(
  cd "$repo"
  SWARMYARD_RELEASE_DIR="$out" \
  SWARMYARD_RELEASE_KEY="$pubkey" \
  cargo test --locked --lib update::tests::the_built_release_is_signed -- --ignored
)

# A missing Linux program must fail and name the missing file.
missing_built="$tmp/built-missing"
cp -R "$built" "$missing_built"
missing_file="$missing_built/swarmyard-x86_64-unknown-linux-musl/swarmyard"
rm "$missing_file"
if (
  cd "$work"
  TAURI_SIGNING_PRIVATE_KEY="$key" \
  TAURI_SIGNING_PRIVATE_KEY_PASSWORD="$password" \
  sh "$repo/scripts/release-files.sh" "$version" "$missing_built" "$tmp/out-missing"
) >"$tmp/missing.log" 2>&1; then
  die "expected failure for missing Linux program"
fi
grep -q "swarmyard-x86_64-unknown-linux-musl/swarmyard" "$tmp/missing.log" \
  || die "missing-program error did not name the file: $(cat "$tmp/missing.log")"

# A version without a changelog section must fail.
cp "$built/app/Swarmyard_${version}_universal.dmg" "$built/app/Swarmyard_9.9.9_universal.dmg"
if (
  cd "$work"
  TAURI_SIGNING_PRIVATE_KEY="$key" \
  TAURI_SIGNING_PRIVATE_KEY_PASSWORD="$password" \
  sh "$repo/scripts/release-files.sh" 9.9.9 "$built" "$tmp/out-no-log"
) >"$tmp/nolog.log" 2>&1; then
  die "expected failure for missing changelog section"
fi
grep -q "CHANGELOG.md" "$tmp/nolog.log" \
  || die "missing-changelog error did not mention CHANGELOG.md: $(cat "$tmp/nolog.log")"
grep -q "9.9.9" "$tmp/nolog.log" \
  || die "missing-changelog error did not mention version: $(cat "$tmp/nolog.log")"

echo "ok: release-files checks passed"
