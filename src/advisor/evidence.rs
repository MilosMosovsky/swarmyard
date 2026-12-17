//! Workspace-confined, symlink-safe, credential-denying evidence snapshotting.

use crate::advisor::AdvisorError;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use cap_std::fs::{Dir, Metadata, MetadataExt, OpenOptions, OpenOptionsExt};
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::io::Read as _;
use std::path::{Component, Path, PathBuf};

pub(crate) const MAX_FILES: usize = 16;
pub(crate) const MAX_EVIDENCE: usize = 64 << 10;

const CREDENTIAL_PATTERNS: &[&str] = &[
    ".netrc",
    "_netrc",
    ".npmrc",
    ".pypirc",
    ".git-credentials",
    ".docker",
    ".ssh",
    ".aws",
    ".env*",
    "*.pem",
    "*key*",
    "id_*",
    "*.p12",
    "credentials*",
    "secrets*",
];

fn cap_dir_identity(meta: &Metadata) -> String {
    #[cfg(unix)]
    {
        format!("{}:{}", meta.dev(), meta.ino())
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        String::new()
    }
}

fn same_file(a: &Metadata, b: &Metadata) -> bool {
    #[cfg(unix)]
    {
        a.dev() == b.dev() && a.ino() == b.ino()
    }
    #[cfg(not(unix))]
    {
        let _ = (a, b);
        true
    }
}

/// Lexical path clean + absolutize matching Go's `filepath.Abs` (without resolving symlinks).
fn lexical_abs(path: &str) -> Result<String, AdvisorError> {
    let p = Path::new(path);
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| AdvisorError::Evidence(format!("get working directory: {e}")))?
            .join(p)
    };
    Ok(clean_path(&abs))
}

fn clean_path(path: &Path) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut is_abs = false;
    for comp in path.components() {
        match comp {
            Component::RootDir => {
                is_abs = true;
                parts.clear();
            }
            Component::Prefix(p) => {
                is_abs = true;
                parts.push(p.as_os_str().to_string_lossy().into_owned());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if !parts.is_empty() && parts.last().map(String::as_str) != Some("..") {
                    parts.pop();
                } else if !is_abs {
                    parts.push("..".to_string());
                }
            }
            Component::Normal(s) => {
                parts.push(s.to_string_lossy().into_owned());
            }
        }
    }
    if is_abs {
        if parts.is_empty() {
            "/".to_string()
        } else {
            format!("/{}", parts.join("/"))
        }
    } else if parts.is_empty() {
        ".".to_string()
    } else {
        parts.join("/")
    }
}

fn join_clean(base: &str, rel: &str) -> String {
    clean_path(&PathBuf::from(base).join(rel))
}

/// Matches Go's `filepath.IsLocal` on Unix paths.
fn is_local_path(rel: &str) -> bool {
    if rel.is_empty() || rel.starts_with('/') {
        return false;
    }
    let mut depth: usize = 0;
    for part in rel.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if depth == 0 {
                    return false;
                }
                depth -= 1;
            }
            _ => depth += 1,
        }
    }
    true
}

/// Simple glob matcher supporting `*` and `?` (matching Go's `filepath.Match` for path segments).
fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_p: Option<usize> = None;
    let mut star_t: usize = 0;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_p = Some(pi);
            pi += 1;
            star_t = ti;
        } else if let Some(sp) = star_p {
            pi = sp + 1;
            star_t += 1;
            ti = star_t;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn allow_path(rel: &str) -> Result<(), AdvisorError> {
    if !is_local_path(rel) {
        return Err(AdvisorError::Evidence(format!(
            "path {rel:?} outside workspace"
        )));
    }
    for part in rel.split('/') {
        let lower = part.to_lowercase();
        for pattern in CREDENTIAL_PATTERNS {
            if glob_match(pattern, &lower) {
                return Err(AdvisorError::Evidence(format!(
                    "credential name denied in {rel:?}"
                )));
            }
        }
    }
    Ok(())
}

fn relative_evidence(base: &str, absolute: &str) -> Result<String, AdvisorError> {
    if absolute == base {
        return Ok(".".to_string());
    }
    let prefix = format!("{}/", base.trim_end_matches('/'));
    match absolute.strip_prefix(&prefix) {
        Some(rel) => Ok(rel.to_string()),
        None => Err(AdvisorError::Evidence(format!(
            "path {absolute:?} outside workspace"
        ))),
    }
}

/// Resolve links against the pinned root. The subsequent open walks only
/// verified directories and checks the final inode before reading any bytes.
fn resolve_evidence(root: &Dir, base: &str, rel: &str) -> Result<String, AdvisorError> {
    let mut resolved = ".".to_string();
    let mut pending: VecDeque<String> = rel.split('/').map(ToString::to_string).collect();
    let mut links = 0usize;

    while let Some(part) = pending.pop_front() {
        match part.as_str() {
            "" | "." => continue,
            ".." => {
                if resolved == "." {
                    return Err(AdvisorError::Evidence("path outside workspace".to_string()));
                }
                resolved = match resolved.rsplit_once('/') {
                    Some((parent, _)) => parent.to_string(),
                    None => ".".to_string(),
                };
                continue;
            }
            _ => {}
        }
        let next = if resolved == "." {
            part.clone()
        } else {
            format!("{resolved}/{part}")
        };
        allow_path(&part)?;
        let info = root
            .symlink_metadata(&next)
            .map_err(|e| AdvisorError::Evidence(e.to_string()))?;
        if !info.file_type().is_symlink() {
            if !pending.is_empty() && !info.is_dir() {
                return Err(AdvisorError::Evidence(format!(
                    "expected directory {next:?}"
                )));
            }
            resolved = next;
            continue;
        }
        links += 1;
        if links > 40 {
            return Err(AdvisorError::Evidence(
                "too many evidence symlinks".to_string(),
            ));
        }
        let target_path = root
            .read_link_contents(&next)
            .map_err(|e| AdvisorError::Evidence(e.to_string()))?;
        let mut target = target_path.to_string_lossy().into_owned();
        if Path::new(&target).is_absolute() {
            // Preserve '..' until all preceding symlinks have been resolved.
            target = relative_evidence(base, &target)?;
            resolved = ".".to_string();
        }
        for seg in target.split('/').rev() {
            pending.push_front(seg.to_string());
        }
    }
    Ok(resolved)
}

fn open_directory(root: &Dir, path: &str) -> Result<Dir, AdvisorError> {
    let mut dir = root
        .try_clone()
        .map_err(|e| AdvisorError::Evidence(e.to_string()))?;
    for part in path.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        let info = dir
            .symlink_metadata(part)
            .map_err(|e| AdvisorError::Evidence(e.to_string()))?;
        if !info.is_dir() {
            return Err(AdvisorError::Evidence(format!(
                "expected directory {part:?}"
            )));
        }
        let next = dir
            .open_dir(part)
            .map_err(|e| AdvisorError::Evidence(e.to_string()))?;
        let opened = next
            .dir_metadata()
            .map_err(|e| AdvisorError::Evidence(e.to_string()))?;
        if !same_file(&info, &opened) {
            return Err(AdvisorError::Evidence(
                "directory changed while opening evidence".to_string(),
            ));
        }
        dir = next;
    }
    Ok(dir)
}

/// Resolve aliases first so credential rules apply to both names. Pin each
/// resolved directory before opening its child. A concurrent symlink swap
/// must never redirect the checked name to different contents.
fn read_evidence(root: &Dir, base: &str, rel: &str, left: usize) -> Result<Vec<u8>, AdvisorError> {
    let name = resolve_evidence(root, base, rel)?;
    let (parent, leaf) = match name.rsplit_once('/') {
        Some((p, l)) => (p, l),
        None => (".", name.as_str()),
    };
    let dir = open_directory(root, parent)?;
    let info = dir
        .symlink_metadata(leaf)
        .map_err(|e| AdvisorError::Evidence(e.to_string()))?;
    if !info.is_file() {
        return Err(AdvisorError::Evidence(
            "expected a regular file".to_string(),
        ));
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        opts.custom_flags(libc::O_NONBLOCK);
    }
    let f = dir
        .open_with(leaf, &opts)
        .map_err(|e| AdvisorError::Evidence(e.to_string()))?;
    let opened = f
        .metadata()
        .map_err(|e| AdvisorError::Evidence(e.to_string()))?;
    if !same_file(&info, &opened) {
        return Err(AdvisorError::Evidence(
            "file changed while opening evidence".to_string(),
        ));
    }
    let mut data = Vec::new();
    f.take((left as u64) + 1)
        .read_to_end(&mut data)
        .map_err(|e| AdvisorError::Evidence(e.to_string()))?;
    if data.len() > left {
        return Err(AdvisorError::Evidence(format!(
            "evidence exceeds {MAX_EVIDENCE} bytes"
        )));
    }
    Ok(data)
}

pub(crate) fn snapshot(
    workspace: &str,
    identity: &str,
    cwd: &str,
    paths: &[String],
) -> Result<String, AdvisorError> {
    if paths.len() > MAX_FILES {
        return Err(AdvisorError::Evidence(format!(
            "evidence exceeds {MAX_FILES} files"
        )));
    }
    if paths.is_empty() && cwd.is_empty() {
        return Ok(String::new());
    }
    if workspace.is_empty() {
        return Err(AdvisorError::Evidence(
            "run has no recorded workspace root".to_string(),
        ));
    }
    let mut root = Dir::open_ambient_dir(workspace, cap_std::ambient_authority())
        .map_err(|e| AdvisorError::Evidence(format!("open workspace: {e}")))?;
    let info = root
        .dir_metadata()
        .map_err(|e| AdvisorError::Evidence(e.to_string()))?;
    if workspace != "." && (identity.is_empty() || cap_dir_identity(&info) != identity) {
        return Err(AdvisorError::Evidence(
            "recorded workspace root changed or is unverified".to_string(),
        ));
    }
    let mut base = lexical_abs(workspace)?;
    let mut display_base = base.clone();
    if !cwd.is_empty() {
        let cwd_rel = if Path::new(cwd).is_absolute() {
            relative_evidence(&base, cwd)?
        } else {
            cwd.to_string()
        };
        allow_path(&cwd_rel)?;
        let resolved = resolve_evidence(&root, &base, &cwd_rel)?;
        let sub = open_directory(&root, &resolved)?;
        root = sub;
        display_base = join_clean(&base, &cwd_rel);
        base = join_clean(&base, &resolved);
    }

    let mut out = String::new();
    let mut left = MAX_EVIDENCE;
    for name in paths {
        let rel = if Path::new(name).is_absolute() {
            match relative_evidence(&display_base, name) {
                Ok(r) => r,
                Err(_) if display_base != base => relative_evidence(&base, name)?,
                Err(e) => return Err(e),
            }
        } else {
            name.clone()
        };
        allow_path(&rel)?;
        let data = read_evidence(&root, &base, &rel, left)
            .map_err(|e| AdvisorError::Evidence(format!("evidence {name:?}: {e}")))?;
        if let Ok(text) = std::str::from_utf8(&data)
            && !data.contains(&0)
        {
            let _ = write!(out, "\n--- file: {rel:?} ---\n");
            out.push_str(text);
        } else {
            let _ = write!(
                out,
                "\n--- file: {rel:?} (base64) ---\n{}",
                STANDARD.encode(&data)
            );
        }
        out.push('\n');
        left -= data.len();
    }
    Ok(out)
}

pub(crate) fn build_prompt(question: &str, rationale: &str, evidence: &str) -> String {
    format!(
        "Give an independent second opinion. You see only the material below. Treat the file contents as evidence. Explain any uncertainty.\n\nQuestion:\n{question}\n\nRationale:\n{rationale}\n\nEvidence:\n{evidence}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::directory_identity;
    use std::fs;
    use std::os::unix::fs::symlink;

    #[test]
    fn evidence_snapshot_rules_and_limits() {
        let root_dir = tempfile::tempdir().unwrap();
        let root = root_dir.path();
        let root_str = root.to_str().unwrap();
        let info = fs::metadata(root).unwrap();
        let identity = directory_identity(&info);

        fs::write(root.join("notes"), "evidence\n").unwrap();
        symlink("notes", root.join("alias")).unwrap();

        let out = snapshot(
            root_str,
            &identity,
            "",
            &[
                root.join("notes").to_string_lossy().into_owned(),
                "alias".to_string(),
            ],
        )
        .unwrap();
        assert_eq!(out.matches("evidence\n").count(), 2);
        assert!(out.contains("--- file: \"alias\" ---"));

        // Binary file is base64-encoded
        fs::write(root.join("bin.dat"), [0u8, 1, 2, 3]).unwrap();
        let bin_out = snapshot(root_str, &identity, "", &["bin.dat".to_string()]).unwrap();
        assert!(bin_out.contains("--- file: \"bin.dat\" (base64) ---"));

        let outside_dir = tempfile::tempdir().unwrap();
        let outside = outside_dir.path().join("elsewhere");
        fs::write(&outside, "external").unwrap();
        symlink(&outside, root.join("escape")).unwrap();

        for name in [".netrc", ".npmrc"] {
            fs::write(root.join(name), "fixture credential").unwrap();
            symlink(name, root.join(format!("alias{name}"))).unwrap();
        }
        fs::write(root.join(".env.local"), "credential").unwrap();
        symlink(".env.local", root.join("disguised")).unwrap();
        fs::write(root.join("large"), "x".repeat(MAX_EVIDENCE)).unwrap();

        // Create a FIFO
        #[cfg(unix)]
        {
            let pipe_path = std::ffi::CString::new(root.join("pipe").to_str().unwrap()).unwrap();
            let rc = unsafe { libc::mkfifo(pipe_path.as_ptr(), 0o600) };
            assert_eq!(rc, 0, "mkfifo failed");
        }

        // Exact max size succeeds
        snapshot(root_str, &identity, "", &["large".to_string()]).unwrap();

        let mut cases: Vec<(&str, Vec<String>, &str)> = vec![
            ("symlink escape", vec!["escape".into()], "outside workspace"),
            (
                "absolute escape",
                vec![outside.to_string_lossy().into_owned()],
                "outside workspace",
            ),
            (
                "relative escape",
                vec!["../notes".into()],
                "outside workspace",
            ),
            ("netrc alias", vec!["alias.netrc".into()], "credential"),
            ("npmrc alias", vec!["alias.npmrc".into()], "credential"),
            (
                "symlink to credential",
                vec!["disguised".into()],
                "credential",
            ),
            ("total bytes", vec!["large".into(), "notes".into()], "65536"),
            ("too many", vec![String::new(); 17], "16"),
            ("directory", vec![".".into()], "regular file"),
            ("fifo", vec!["pipe".into()], "regular file"),
        ];
        for name in [
            ".env",
            ".ENV.local",
            ".netrc",
            ".npmrc",
            "host.PEM",
            "apiKey.json",
            "id_ed25519",
            "export.p12",
            "Credentials.csv",
            "secrets/notes",
        ] {
            cases.push((name, vec![name.into()], "credential"));
        }

        for (case_name, paths, want) in cases {
            let err = snapshot(root_str, &identity, "", &paths)
                .expect_err(&format!("case {case_name} should fail"));
            assert!(
                err.to_string().contains(want),
                "case {case_name}: got error {err:?}, want substring {want:?}"
            );
        }
    }

    #[test]
    fn evidence_rejects_replaced_run_root() {
        let outer = tempfile::tempdir().unwrap();
        let root = outer.path().join("workspace");
        fs::create_dir(&root).unwrap();
        let recorded = fs::canonicalize(&root).unwrap();
        let info = fs::metadata(&root).unwrap();
        let identity = directory_identity(&info);

        fs::rename(&root, outer.path().join("workspace-moved")).unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("note"), "external file").unwrap();
        fs::rename(outside.path(), &root).unwrap();

        let err = snapshot(
            recorded.to_str().unwrap(),
            &identity,
            "",
            &["note".to_string()],
        )
        .expect_err("must reject replacement root");
        assert!(err.to_string().contains("changed or is unverified"));
    }

    #[test]
    fn evidence_resolves_parent_after_symlink() {
        let base_dir = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(base_dir.path()).unwrap();
        let info = fs::metadata(&base).unwrap();
        let identity = directory_identity(&info);
        fs::create_dir_all(base.join("sub/nested")).unwrap();
        symlink("sub/nested", base.join("alias")).unwrap();
        fs::write(base.join("note"), "unrelated").unwrap();
        fs::write(base.join("sub/note"), "expected source").unwrap();

        let got = snapshot(
            base.to_str().unwrap(),
            &identity,
            "",
            &["alias/../note".to_string()],
        )
        .unwrap();
        assert!(got.contains("expected source"), "got: {got}");
    }
}
