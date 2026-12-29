//! Brings this command up to the latest release on GitHub.
//!
//! A release is trusted for its signature, not for where it came from: the list
//! of checksums is signed with a key that is not on GitHub's side of a download,
//! and it names the version of every file, so an old release cannot pass for a
//! new one. The app updates itself with the same key (`desktop/src/update.rs`).

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// The public half of the release key, as Tauri writes it.
pub const PUBLIC_KEY: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IERENUM3N0RFMzYxRTNEOEEKUldTS1BSNDIzbmRjM2JVd3AySVlBZzM5N3ZONEQwMGcyTHI1ZEVsVlkyNlhCTUM4eUltYmVUT0EK";
const RELEASES: &str = "https://github.com/MilosMosovsky/swarmyard/releases";
/// What the newest release is. The app reads the same file.
pub const LATEST: &str =
    "https://github.com/MilosMosovsky/swarmyard/releases/latest/download/latest.json";
const SMALL: u64 = 256 * 1024;
const LARGE: u64 = 200 * 1024 * 1024;
const DEADLINE: Duration = Duration::from_secs(300);

#[derive(Deserialize)]
struct Latest {
    version: String,
}

/// Gets a file of at most so many bytes.
type Fetch<'a> = &'a dyn Fn(&str, u64) -> Result<Vec<u8>, String>;

/// The release that is newer than `current`, if there is one.
pub fn newer(current: &str) -> Result<Option<Version>, String> {
    newer_with(&download, current)
}

fn newer_with(fetch: Fetch, current: &str) -> Result<Option<Version>, String> {
    let raw = fetch(LATEST, SMALL)?;
    let latest: Latest =
        serde_json::from_slice(&raw).map_err(|e| format!("read the latest version: {e}"))?;
    let parse = |v: &str| {
        Version::parse(v.trim_start_matches('v')).map_err(|e| format!("version {v:?}: {e}"))
    };
    let latest = parse(&latest.version)?;
    Ok((latest > parse(current)?).then_some(latest))
}

/// Replaces `target` with the program of that release.
pub fn install(version: &Version, target: &Path) -> Result<(), String> {
    let program = release(&download, PUBLIC_KEY, version)?;
    replace(&program, target, |new| {
        let out = Command::new(new)
            .arg("--version")
            .output()
            .map_err(|e| format!("the new version does not start: {e}"))?;
        let said = String::from_utf8_lossy(&out.stdout);
        if out.status.success() && said.trim() == format!("{} {version}", crate::APP_NAME) {
            Ok(())
        } else {
            Err(format!("the new version does not work: {}", said.trim()))
        }
    })
}

/// The program file to replace, or why it is not ours to replace.
pub fn target() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| format!("find this program: {e}"))?;
    let exe = exe
        .canonicalize()
        .map_err(|e| format!("find this program: {e}"))?;
    replaceable(&exe)?;
    Ok(exe)
}

/// Check the resolved program path before asking it to update itself.
pub fn replaceable(exe: &Path) -> Result<(), String> {
    if exe.file_name().is_none_or(|n| n != crate::APP_NAME) {
        return Err(format!("{} is not the swarmyard command", exe.display()));
    }
    // `cargo build` puts it there: somebody's work in progress.
    if exe.iter().any(|part| part == "target") {
        return Err(format!("{} was built from source", exe.display()));
    }
    let homebrew = |part: &std::ffi::OsStr| part == "Cellar" || part == "Caskroom";
    if exe.iter().any(homebrew) {
        return Err("Homebrew manages this command. Run `brew upgrade swarmyard`.".into());
    }
    Ok(())
}

fn archive(version: &Version) -> Result<String, String> {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        "linux" => "linux",
        other => return Err(format!("there are no releases for {other}")),
    };
    let arch = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "amd64",
        other => return Err(format!("there are no releases for {other}")),
    };
    Ok(format!("swarmyard_{version}_{os}_{arch}.tar.gz"))
}

/// The program in a release, after its signature and checksum held.
fn release(fetch: Fetch, key: &str, version: &Version) -> Result<Vec<u8>, String> {
    let file = archive(version)?;
    let url = |name: &str| format!("{RELEASES}/download/v{version}/{name}");
    let sums = fetch(&url("checksums.txt"), SMALL)?;
    let signature = fetch(&url("checksums.txt.sig"), SMALL)?;
    verify(key, &sums, &signature)?;
    let sums = String::from_utf8(sums).map_err(|_| "the checksums are not text".to_string())?;
    let expected = sums
        .lines()
        .filter_map(|line| line.split_once("  "))
        .find(|(_, name)| *name == file)
        .map(|(sum, _)| sum)
        .ok_or_else(|| format!("{file} is not in the signed list"))?;
    let packed = fetch(&url(&file), LARGE)?;
    if checksum(&packed) != expected {
        return Err(format!("{file} is not the file that was signed"));
    }
    unpack(&packed)
}

fn checksum(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Both halves are wrapped in base64 once more, the way Tauri writes them.
fn verify(key: &str, data: &[u8], signature: &[u8]) -> Result<(), String> {
    let text = |raw: &[u8]| -> Result<String, String> {
        let raw = STANDARD
            .decode(raw.trim_ascii())
            .map_err(|_| "the signature cannot be read".to_string())?;
        String::from_utf8(raw).map_err(|_| "the signature cannot be read".to_string())
    };
    let key = minisign_verify::PublicKey::decode(&text(key.as_bytes())?)
        .map_err(|e| format!("release key: {e}"))?;
    let signature = minisign_verify::Signature::decode(&text(signature)?)
        .map_err(|e| format!("release signature: {e}"))?;
    key.verify(data, &signature, false)
        .map_err(|_| "the release is not signed by Swarmyard; nothing was changed".to_string())
}

fn unpack(packed: &[u8]) -> Result<Vec<u8>, String> {
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(packed));
    let entries = tar
        .entries()
        .map_err(|e| format!("open the release: {e}"))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("open the release: {e}"))?;
        let ours = entry.path().is_ok_and(|p| p == Path::new(crate::APP_NAME));
        if ours && entry.header().entry_type().is_file() {
            let mut program = Vec::new();
            entry
                .take(LARGE)
                .read_to_end(&mut program)
                .map_err(|e| format!("open the release: {e}"))?;
            return Ok(program);
        }
    }
    Err("the release has no program in it".into())
}

/// In one step, so there is always a whole program. Running ones keep the old.
fn replace(
    program: &[u8],
    target: &Path,
    works: impl Fn(&Path) -> Result<(), String>,
) -> Result<(), String> {
    let dir = target.parent().ok_or("the program has no folder")?;
    let fail = |e: std::io::Error| format!("write to {}: {e}", dir.display());
    let mut file = tempfile::Builder::new()
        .prefix(".swarmyard-update-")
        .tempfile_in(dir)
        .map_err(fail)?;
    file.write_all(program).map_err(fail)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::Permissions::from_mode(0o755);
        file.as_file().set_permissions(mode).map_err(fail)?;
    }
    file.as_file().sync_all().map_err(fail)?;
    // Closed first: Linux does not start a program that is open for writing.
    let path = file.into_temp_path();
    works(&path)?;
    path.persist(target).map_err(|e| fail(e.error))
}

fn download(url: &str, most: u64) -> Result<Vec<u8>, String> {
    let get = async {
        let client = reqwest::Client::builder()
            .https_only(true)
            .timeout(DEADLINE)
            .user_agent(concat!("swarmyard/", env!("CARGO_PKG_VERSION")))
            .build()?;
        let mut answer = client.get(url).send().await?.error_for_status()?;
        let mut body = Vec::new();
        while let Some(chunk) = answer.chunk().await? {
            body.extend_from_slice(&chunk);
            if body.len() as u64 > most {
                return Ok(None);
            }
        }
        Ok::<_, reqwest::Error>(Some(body))
    };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("start the download: {e}"))?
        .block_on(get)
        .map_err(|e| format!("download: {e}"))?
        .ok_or_else(|| format!("{url} is larger than expected"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::Cursor;

    struct Release {
        key: String,
        files: HashMap<String, Vec<u8>>,
    }

    fn wrapped(text: impl ToString) -> String {
        STANDARD.encode(text.to_string())
    }

    fn v(s: &str) -> Version {
        Version::parse(s).unwrap()
    }

    fn at(version: &str, name: &str) -> String {
        format!("{RELEASES}/download/v{version}/{name}")
    }

    /// A signed release of `version`, offered at the address of `offered`.
    fn release_of(version: &str, offered: &str) -> Release {
        let pair = minisign::KeyPair::generate_unencrypted_keypair(minisign::KeyAlgorithm::Ed25519)
            .unwrap();
        let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::fast(),
        ));
        for (name, text) in [("README.md", "read me"), ("swarmyard", "the program")] {
            let mut head = tar::Header::new_gnu();
            head.set_size(text.len() as u64);
            head.set_mode(0o755);
            head.set_cksum();
            tar.append_data(&mut head, name, text.as_bytes()).unwrap();
        }
        let packed = tar.into_inner().unwrap().finish().unwrap();
        let name = archive(&v(version)).unwrap();
        let sums = format!("{}  {name}\n", checksum(&packed));
        let signature =
            minisign::sign(None, &pair.sk, Cursor::new(sums.as_bytes()), None, None).unwrap();
        let files = HashMap::from([
            (at(offered, &name), packed),
            (at(offered, "checksums.txt"), sums.into_bytes()),
            (
                at(offered, "checksums.txt.sig"),
                wrapped(signature.into_string()).into_bytes(),
            ),
        ]);
        Release {
            key: wrapped(pair.pk.to_box().unwrap()),
            files,
        }
    }

    fn get(r: &Release, key: &str, version: &str) -> Result<Vec<u8>, String> {
        let fetch = |url: &str, _| r.files.get(url).cloned().ok_or(format!("no {url}"));
        release(&fetch, key, &v(version))
    }

    #[test]
    fn a_signed_release_gives_its_program() {
        let r = release_of("1.2.3", "1.2.3");
        assert_eq!(get(&r, &r.key, "1.2.3").unwrap(), b"the program");
    }

    #[test]
    fn another_key_is_refused() {
        let r = release_of("1.2.3", "1.2.3");
        let said = get(&r, PUBLIC_KEY, "1.2.3").unwrap_err();
        assert!(said.contains("not signed by Swarmyard"), "{said}");
    }

    #[test]
    fn a_changed_file_or_list_is_refused() {
        let file = at("1.2.3", &archive(&v("1.2.3")).unwrap());
        let mut r = release_of("1.2.3", "1.2.3");
        r.files.get_mut(&file).unwrap().push(0);
        let said = get(&r, &r.key, "1.2.3").unwrap_err();
        assert!(said.contains("not the file that was signed"), "{said}");

        let mut r = release_of("1.2.3", "1.2.3");
        let sums = r.files.get_mut(&at("1.2.3", "checksums.txt")).unwrap();
        sums[0] ^= 1;
        let said = get(&r, &r.key, "1.2.3").unwrap_err();
        assert!(said.contains("not signed by Swarmyard"), "{said}");
    }

    #[test]
    fn an_old_release_does_not_pass_for_a_new_one() {
        let r = release_of("1.0.0", "1.2.3");
        let said = get(&r, &r.key, "1.2.3").unwrap_err();
        assert!(said.contains("not in the signed list"), "{said}");
    }

    #[test]
    fn only_a_higher_version_is_newer() {
        let latest = |text: &'static str| move |_: &str, _| Ok(text.as_bytes().to_vec());
        let found = |text, current| newer_with(&latest(text), current);
        let v2 = r#"{"version":"v0.10.0","platforms":{}}"#;
        assert_eq!(found(v2, "0.9.0").unwrap(), Some(v("0.10.0")));
        assert_eq!(found(v2, "0.10.0").unwrap(), None);
        assert_eq!(found(v2, "0.11.0").unwrap(), None);
        assert!(found("<html>", "0.9.0").is_err());
    }

    #[test]
    fn a_program_that_does_not_work_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("swarmyard");
        std::fs::write(&target, "old").unwrap();
        replace(b"new", &target, |_| Err("no".into())).unwrap_err();
        assert_eq!(std::fs::read(&target).unwrap(), b"old");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        replace(b"new", &target, |_| Ok(())).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn only_our_own_command_is_replaced() {
        assert!(replaceable(Path::new("/home/me/.local/bin/swarmyard")).is_ok());
        for no in [
            "/opt/homebrew/Cellar/swarmyard/1.0.0/bin/swarmyard",
            "/home/me/src/swarmyard/target/release/swarmyard",
            "/Applications/Swarmyard.app/Contents/MacOS/swarmyard-desktop",
        ] {
            assert!(replaceable(Path::new(no)).is_err(), "{no}");
        }
    }

    #[test]
    fn the_built_in_key_can_be_read() {
        let said = verify(PUBLIC_KEY, b"", wrapped("x").as_bytes()).unwrap_err();
        assert!(said.starts_with("release signature"), "{said}");
    }

    /// The release workflow runs this on the files it has just built.
    #[test]
    #[ignore = "needs a built release"]
    fn the_built_release_is_signed() {
        let dir = std::env::var_os("SWARMYARD_RELEASE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("target/release-app"));
        let key = std::env::var("SWARMYARD_RELEASE_KEY").unwrap_or_else(|_| PUBLIC_KEY.into());
        let read = |name: &str| {
            let path = dir.join(name);
            std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
        };
        let sums = read("checksums.txt");
        verify(&key, &sums, &read("checksums.txt.sig")).unwrap();

        let latest: serde_json::Value = serde_json::from_slice(&read("latest.json")).unwrap();
        for (platform, file) in latest["platforms"].as_object().unwrap() {
            let name = file["url"].as_str().unwrap().rsplit('/').next().unwrap();
            let app = read(name);
            let signature = file["signature"].as_str().unwrap();
            verify(&key, &app, signature.as_bytes()).expect(platform);
            let line = format!("{}  {name}", checksum(&app));
            let sums = std::str::from_utf8(&sums).unwrap();
            assert!(sums.lines().any(|l| l == line), "{name} is not in the list");
        }
    }
}
