//! `swarmyard uninstall`: takes out exactly what Swarmyard put in.
//!
//! When a file is still byte-for-byte what sync wrote, the backup sync made of
//! it is put back (or the file is deleted if sync created it). When somebody
//! else has changed it since, only Swarmyard's own entries are taken out. The
//! result is published all or nothing, with a backup of every file it replaces.

use crate::install::manifest::{Area, FileRecord, Manifest, sha256_hex};
use crate::install::originals;
use crate::install::{
    AGY_HOOKS, AGY_PROMPT_KEY, AGY_SERVER, AGY_SETTINGS, CLAUDE_SETTINGS, CODEX_CONFIG, Change,
    ChangeKind, DISPATCH, InstallError, InstallReport, USER_CONFIG, UninstallOptions, agy, codex,
    format_utc_stamp, hooks, manifest, publish_all, random_token, read_manifest, skills,
    state_change, write_new,
};
use crate::install::{check_parent_dirs, npx_skill, skill_name, skill_paths};
use crate::runner::codex::TRUST_FILE;
use cap_std::fs::Dir;
use jiff::Timestamp;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub(crate) struct RemoveAdapters<'a> {
    pub(crate) claude_mcp_remove: &'a dyn Fn(&Path) -> Result<(), InstallError>,
}

pub(crate) enum Outcome {
    Keep,
    Write(Vec<u8>),
    Delete,
}

struct Ctx {
    home: PathBuf,
    root: Arc<Dir>,
    manifest: Option<Manifest>,
    changes: Vec<Change>,
    /// Parallel to `changes`: whether the bytes being replaced need a backup. A file
    /// that is exactly what sync wrote holds nothing of anyone else's.
    backup: Vec<bool>,
    says: Vec<String>,
    notes: Vec<String>,
}

impl Ctx {
    fn record(&self, path: &str) -> Option<&FileRecord> {
        self.manifest.as_ref()?.file(Area::Home, path)
    }

    /// The current content of a regular file, or `None` when there is none.
    fn read(&mut self, path: &str) -> Option<(Vec<u8>, u32)> {
        let mut c = Change {
            root: Some(self.root.clone()),
            base: self.home.clone(),
            path: path.to_string(),
            kind: ChangeKind::File {
                before: None,
                after: Vec::new(),
                mode: 0o600,
            },
        };
        match c.read_from(&self.root.clone()) {
            Ok(()) => match c.kind {
                ChangeKind::File {
                    before: Some(data),
                    mode,
                    ..
                } => Some((data, mode)),
                _ => None,
            },
            Err(e) => {
                self.notes.push(format!("Left ~/{path} alone: {e}"));
                None
            }
        }
    }

    /// What sync recorded about `path`, when the file is still exactly what it wrote.
    fn restore_from_record(&self, path: &str, cur: &[u8]) -> Option<Outcome> {
        let rec = self.record(path)?;
        if sha256_hex(cur) != rec.after_sha {
            return None;
        }
        if !rec.existed {
            return Some(Outcome::Delete);
        }
        let dir = Path::new(path).parent().unwrap_or_else(|| Path::new(""));
        let backup = self.root.read(dir.join(rec.backup.as_ref()?)).ok()?;
        (Some(sha256_hex(&backup)) == rec.before_sha).then_some(Outcome::Write(backup))
    }

    fn apply(
        &mut self,
        path: &str,
        cur: Vec<u8>,
        mode: u32,
        outcome: Outcome,
        why: &str,
        backup: bool,
    ) {
        let kind = match outcome {
            Outcome::Keep => return,
            Outcome::Write(after) if after == cur => return,
            Outcome::Write(after) => {
                self.says.push(format!("{why} (~/{path})"));
                ChangeKind::File {
                    before: Some(cur),
                    after,
                    mode,
                }
            }
            Outcome::Delete => {
                self.says.push(format!("Remove ~/{path}"));
                ChangeKind::Delete { before: cur, mode }
            }
        };
        self.push(
            Change {
                root: Some(self.root.clone()),
                base: self.home.clone(),
                path: path.to_string(),
                kind,
            },
            backup,
        );
    }

    fn push(&mut self, change: Change, backup: bool) {
        self.changes.push(change);
        self.backup.push(backup);
    }

    /// Restores from the record when it applies, else removes entries structurally.
    /// A restored original can itself hold an older Swarmyard install (a home synced
    /// before the record existed), so the same remover runs over it.
    fn handle(
        &mut self,
        path: &str,
        why: &str,
        structural: impl FnOnce(&[u8], bool) -> Result<Outcome, InstallError>,
    ) {
        let Some((cur, mode)) = self.read(path) else {
            return;
        };
        let created_by_us = self.record(path).is_some_and(|r| !r.existed);
        let (outcome, backup) = match self.restore_from_record(path, &cur) {
            Some(Outcome::Write(original)) => {
                let outcome = match structural(&original, false) {
                    Ok(Outcome::Write(cleaned)) => Outcome::Write(cleaned),
                    Ok(Outcome::Delete) => Outcome::Delete,
                    _ => Outcome::Write(original),
                };
                (outcome, false)
            }
            Some(other) => (other, false),
            None => match structural(&cur, created_by_us) {
                Ok(o) => (o, true),
                Err(e) => {
                    self.notes.push(format!("Left ~/{path} alone: {e}"));
                    return;
                }
            },
        };
        self.apply(path, cur, mode, outcome, why, backup);
    }
}

/// JSON edited by us: a file we created that ends up empty goes away entirely.
fn json_outcome(cur: &[u8], data: Vec<u8>, created_by_us: bool) -> Outcome {
    if data == cur {
        return Outcome::Keep;
    }
    let empty = crate::install::json::parse_object(&data).is_ok_and(|o| o.is_empty());
    if created_by_us && empty {
        Outcome::Delete
    } else {
        Outcome::Write(data)
    }
}

pub(crate) fn remove_dispatch_block(text: &str, created_by_us: bool) -> Outcome {
    let Some(block) = super::dispatch::section(text).filter(|s| !s.is_empty()) else {
        return Outcome::Keep;
    };
    let (head, after) = text.split_once(block).expect("section came from text");
    let after = after.trim_start_matches('\n');
    let head_blank = head.trim().is_empty();
    let tail_blank = after.trim().is_empty();
    if head_blank && tail_blank && (created_by_us || head.is_empty()) {
        return Outcome::Delete;
    }
    let mut out = String::new();
    if !head_blank {
        out.push_str(head.trim_end_matches('\n'));
        out.push('\n');
        if !tail_blank {
            out.push('\n');
        }
    }
    if !tail_blank {
        out.push_str(after);
    }
    Outcome::Write(out.into_bytes())
}

/// Takes Swarmyard out of the user's files and the state folder.
pub(crate) fn uninstall_with(
    home: &Path,
    db: &Path,
    now: Timestamp,
    diff: Option<&mut dyn Write>,
    adapters: &RemoveAdapters<'_>,
    opts: UninstallOptions,
) -> Result<InstallReport, InstallError> {
    let home = crate::install::abs_path(home)?;
    let state_dir = crate::install::abs_path(db)?
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| InstallError::Message("database path has no parent".to_string()))?;
    let Some(root) = crate::install::install_root(&home, true)? else {
        return Ok(InstallReport {
            notices: vec![format!(
                "{} does not exist; nothing to remove",
                home.display()
            )],
            ..InstallReport::default()
        });
    };
    let manifest = read_manifest(&state_dir);
    let mut ctx = Ctx {
        home: home.clone(),
        root,
        manifest,
        changes: Vec::new(),
        backup: Vec::new(),
        says: Vec::new(),
        notes: Vec::new(),
    };
    if ctx.manifest.is_none() {
        ctx.notes.push(
            "No record of an earlier sync was found, so only Swarmyard's own entries are removed; instruction links and Claude's \"ultracode\" setting are left as they are"
                .to_string(),
        );
    }

    // Skills.
    for dir in [".claude", ".codex", ".gemini"] {
        for (rel, text) in skills::all() {
            let path = format!("{dir}/{rel}");
            if npx_skill(&ctx.root, &home, &path).is_some() {
                continue;
            }
            let text = text.to_string();
            // Copies from before there was a record are known by their name. Newer skills
            // always have a record, and someone else may use a plain name like theirs.
            let named = matches!(skill_name(&path), "swarmyard" | "swarm")
                .then(|| format!("---\nname: {}\n", skill_name(&path)));
            ctx.handle(&path, "Remove Swarmyard's skill", move |cur, _| {
                let old = named.is_some_and(|n| cur.starts_with(n.as_bytes()));
                Ok(if cur == text.as_bytes() || old {
                    Outcome::Delete
                } else {
                    Outcome::Keep
                })
            });
        }
    }

    // The shared instructions.
    ctx.handle(
        DISPATCH,
        "Take Swarmyard's run instructions out",
        |cur, made| Ok(remove_dispatch_block(&String::from_utf8_lossy(cur), made)),
    );

    // The user's own instructions, where sync added to them.
    for target in crate::install::INSTRUCTIONS_TARGETS {
        // An older installation may have no file record. Remove a marked
        // section in that case, but never claim an unrecorded import line.
        let recorded = ctx.record(target.path).is_some();
        if recorded
            || (check_parent_dirs(&ctx.root, target.path).is_ok()
                && ctx
                    .root
                    .symlink_metadata(target.path)
                    .is_ok_and(|m| m.is_file()))
        {
            ctx.handle(
                target.path,
                &format!("Take Swarmyard's lines out of ~/{}", target.path),
                |cur, _| {
                    let Ok(text) = std::str::from_utf8(cur) else {
                        return Ok(Outcome::Keep);
                    };
                    if !recorded && !originals::has_dispatch_block(cur) {
                        return Ok(Outcome::Keep);
                    }
                    let rest = crate::install::without_dispatch(target.path, text);
                    Ok(match rest == text {
                        true => Outcome::Keep,
                        false => Outcome::Write(rest.into_bytes()),
                    })
                },
            );
        }
    }

    // An untouched config created at first install is removed; any user edit is kept.
    ctx.handle(USER_CONFIG, "Remove Swarmyard's initial config", |_, _| {
        Ok(Outcome::Keep)
    });

    // Claude Code.
    let switch_record = ctx.manifest.as_ref().and_then(|m| m.ultracode.clone());
    ctx.handle(
        CLAUDE_SETTINGS,
        "Take Swarmyard's entries out of Claude Code's settings",
        |cur, made| {
            let removed = hooks::remove_groups(
                cur,
                "hooks",
                &[
                    "PreToolUse",
                    "PostToolUse",
                    "UserPromptSubmit",
                    "Stop",
                    "SubagentStop",
                ],
                &["guard", "hook claude", "prompt claude"],
                true,
            )?;
            let mut data = removed.data;
            if let Some(rec) = &switch_record {
                let mut settings = crate::install::json::parse_object(&data)?;
                if hooks::read_switch(&settings)? == rec.set && rec.set != rec.previous {
                    hooks::write_switch(&mut settings, rec.previous)?;
                    data = settings.render()?;
                }
            }
            Ok(json_outcome(cur, data, made))
        },
    );

    // Antigravity.
    ctx.handle(
        AGY_SERVER,
        "Remove Swarmyard's tools from Antigravity",
        |cur, made| {
            Ok(match agy::remove_agy_server(cur)? {
                Some(data) => json_outcome(cur, data, made),
                None => Outcome::Keep,
            })
        },
    );
    ctx.handle(
        AGY_HOOKS,
        "Take Swarmyard's entries out of Antigravity",
        |cur, made| {
            let guard = hooks::remove_groups(
                cur,
                "swarmyard-guard",
                &["PreToolUse"],
                &["guard agy"],
                true,
            )?;
            let (data, _) =
                hooks::remove_flat(&guard.data, AGY_PROMPT_KEY, "PreInvocation", "prompt agy")?;
            Ok(json_outcome(cur, data, made))
        },
    );
    ctx.handle(
        AGY_SETTINGS,
        "Stop pre-approving Swarmyard's tools in Antigravity",
        |cur, made| {
            Ok(match agy::remove_agy_permission(cur)? {
                Some(data) => json_outcome(cur, data, made),
                None => Outcome::Keep,
            })
        },
    );

    codex_pair(&mut ctx);

    // Links Swarmyard made.
    if let Some(m) = ctx.manifest.clone() {
        for link in &m.links {
            let meta = ctx.root.symlink_metadata(&link.path);
            let still_ours = meta.is_ok_and(|m| m.file_type().is_symlink())
                && ctx
                    .root
                    .read_link_contents(&link.path)
                    .is_ok_and(|t| t == Path::new(&link.target));
            if still_ours {
                ctx.says.push(format!("Remove the link ~/{}", link.path));
                let change = Change {
                    root: Some(ctx.root.clone()),
                    base: home.clone(),
                    path: link.path.clone(),
                    kind: ChangeKind::Unlink {
                        target: link.target.clone(),
                    },
                };
                ctx.push(change, false);
            } else {
                ctx.notes.push(format!(
                    "Left ~/{} alone: it is no longer the link Swarmyard made",
                    link.path
                ));
            }
        }
    }

    // Swarmyard's own state files go last, the record of what was done last of all.
    let mut state_changes = Vec::new();
    for name in [
        TRUST_FILE,
        crate::install::sync::CACHE_FILE,
        manifest::MANIFEST_FILE,
    ] {
        let full = state_dir.join(name);
        if let Ok(mut c) = state_change(&home, &Some(ctx.root.clone()), &full, true)
            && c.root.is_some()
            && c.read().is_ok()
            && let ChangeKind::File {
                before: Some(data),
                mode,
                ..
            } = &c.kind
        {
            c.kind = ChangeKind::Delete {
                before: data.clone(),
                mode: *mode,
            };
            state_changes.push(c);
        }
    }

    let mut report = InstallReport {
        links: Vec::new(),
        notices: ctx.notes.clone(),
        changes: ctx.says.clone(),
    };
    let mut changes = std::mem::take(&mut ctx.changes);
    let mut wants_backup = std::mem::take(&mut ctx.backup);

    let dry = diff.is_some();
    let loaded_originals = match originals::load_originals(&home, &state_dir) {
        Ok(loaded) => loaded,
        Err(e) if opts.reset_instructions => return Err(e),
        Err(e) => {
            report.notices.push(format!(
                "Could not read saved original instruction files: {e}"
            ));
            None
        }
    };

    let mut before_reset_items = Vec::new();
    let mut trailing_notices = Vec::new();

    if opts.reset_instructions {
        match &loaded_originals {
            None => {
                report.notices.push(format!(
                    "No saved original instruction files were found in {} (this installation predates instruction backups); doing normal removal only",
                    state_dir.join(originals::ORIGINALS_DIR).display()
                ));
            }
            Some(loaded) => {
                let reset_plan = originals::plan_reset(loaded, &home, &ctx.root, &changes, dry)?;
                for action in reset_plan.actions {
                    if let Some(rel) = action.supersedes_home_path {
                        if let Some(idx) =
                            changes.iter().position(|c| c.base == home && c.path == rel)
                        {
                            changes.remove(idx);
                            wants_backup.remove(idx);
                        }
                        let needle_paren = format!("(~/{rel})");
                        let needle_rm = format!("Remove ~/{rel}");
                        let needle_link = format!("Remove the link ~/{rel}");
                        report.changes.retain(|line| {
                            !line.contains(&needle_paren)
                                && line != &needle_rm
                                && line != &needle_link
                        });
                    }
                    report.changes.push(action.summary);
                    changes.push(action.change);
                    wants_backup.push(false);
                }
                before_reset_items = reset_plan.backups;
                if dry && !before_reset_items.is_empty() {
                    trailing_notices.push(format!(
                        "Would save replaced instruction files in {}",
                        originals::before_reset_preview_path(&state_dir, now).display()
                    ));
                }
                trailing_notices.push(format!(
                    "Original instruction files are kept in {}",
                    loaded.dir.display()
                ));
            }
        }
    } else if let Some(loaded) = &loaded_originals {
        let differing = originals::differing_after_normal(loaded, &ctx.root, &changes);
        trailing_notices.push(format!(
            "Original instruction files are kept in {}",
            loaded.dir.display()
        ));
        if !differing.is_empty() {
            trailing_notices.push(originals::format_differs_notice(&differing));
        }
    }

    let remove_mcp = ctx.manifest.as_ref().is_some_and(|m| m.claude_mcp);
    if let Some(out) = diff {
        report.notices.extend(trailing_notices);
        for c in changes.iter().chain(&state_changes) {
            c.write_diff(&c.base, out)
                .map_err(|e| InstallError::Message(format!("show diff for {}: {e}", c.path)))?;
        }
        if remove_mcp {
            writeln!(out, "run: claude mcp remove --scope user swarmyard")
                .map_err(|e| InstallError::Message(format!("show command: {e}")))?;
        }
        report
            .write_notices(out)
            .map_err(|e| InstallError::Message(format!("show notice: {e}")))?;
        return Ok(report);
    }

    // Keep what is replaced before replacing it.
    let stamp = format_utc_stamp(now);
    for (c, wanted) in changes.iter().zip(&wants_backup) {
        if !wanted {
            continue;
        }
        let before = match &c.kind {
            ChangeKind::File {
                before: Some(b),
                mode,
                ..
            }
            | ChangeKind::Delete { before: b, mode } => Some((b, *mode)),
            _ => None,
        };
        let Some((before, mode)) = before else {
            continue;
        };
        let backup = format!("{}.{stamp}.{}.bak", c.path, random_token());
        let root = c
            .root
            .as_ref()
            .ok_or_else(|| InstallError::Message(format!("missing root handle for {}", c.path)))?;
        write_new(root, &backup, before, mode)
            .map_err(|e| InstallError::Message(format!("back up {}: {e}", c.path)))?;
    }

    let before_reset_dir = originals::write_before_reset(&state_dir, now, &before_reset_items)?;

    changes.extend(state_changes);
    if let Err(e) = publish_all(&changes) {
        if let Some(dir) = &before_reset_dir {
            originals::remove_before_reset(dir);
        }
        return Err(e);
    }

    // Folders sync made, now empty, and the skill folders.
    let mut dirs: Vec<PathBuf> = ctx
        .manifest
        .as_ref()
        .map(|m| m.dirs.iter().map(PathBuf::from).collect())
        .unwrap_or_default();
    for dir in [".claude", ".codex", ".gemini"] {
        for path in skill_paths(dir) {
            dirs.extend(home.join(path).parent().map(Path::to_path_buf));
        }
    }
    dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
    for dir in dirs {
        // Only inside the home folder and not through a link: that would be someone else's.
        let Ok(rel) = dir.strip_prefix(&home) else {
            continue;
        };
        let plain = rel.to_str().is_some_and(|r| {
            !r.is_empty() && check_parent_dirs(&ctx.root, &format!("{r}/x")).is_ok()
        });
        if plain {
            let _ = ctx.root.remove_dir(rel);
        }
    }

    if remove_mcp {
        if let Err(e) = (adapters.claude_mcp_remove)(&home) {
            report.notices.push(format!(
                "Swarmyard's tools entry is still in Claude Code; remove it with `claude mcp remove --scope user swarmyard` ({e})"
            ));
        } else {
            report.changes.push(
                "Remove Swarmyard's tools from Claude Code (ran `claude mcp remove`)".to_string(),
            );
        }
    }
    if let Some(dir) = before_reset_dir {
        report.notices.push(format!(
            "Saved replaced instruction files in {}",
            dir.display()
        ));
    }
    report.notices.extend(trailing_notices);
    Ok(report)
}

/// Where a Codex file's new content comes from.
enum Source {
    Delete,
    Bytes(Vec<u8>),
}

/// `hooks.json` and `config.toml` go together: a group's position is part of its trust key.
fn codex_pair(ctx: &mut Ctx) {
    let hooks_path = ctx
        .home
        .join(codex::CODEX_HOOKS)
        .to_string_lossy()
        .into_owned();
    let hooks = ctx.read(codex::CODEX_HOOKS);
    let config = ctx.read(CODEX_CONFIG);

    // Both exactly as sync left them: start from the originals it kept. Otherwise
    // start from what is there now. Either way the same remover runs, so an older
    // Swarmyard install inside an original goes too.
    let restored = match (&hooks, &config) {
        (Some((h, _)), Some((c, _))) => ctx
            .restore_from_record(codex::CODEX_HOOKS, h)
            .zip(ctx.restore_from_record(CODEX_CONFIG, c)),
        _ => None,
    };
    let from_record = restored.is_some();
    let source = |o: Outcome| match o {
        Outcome::Write(b) => Source::Bytes(b),
        _ => Source::Delete,
    };
    let (h_src, c_src) = match (restored, &hooks, &config) {
        (Some((h, c)), _, _) => (Some(source(h)), Some(source(c))),
        (None, h, c) => (
            h.as_ref().map(|(b, _)| Source::Bytes(b.clone())),
            c.as_ref().map(|(b, _)| Source::Bytes(b.clone())),
        ),
    };

    let mut removed_snake: Vec<(String, usize)> = Vec::new();
    let mut hooks_outcome = None;
    if let (Some((cur, mode)), Some(src)) = (&hooks, h_src) {
        let created = ctx.record(codex::CODEX_HOOKS).is_some_and(|r| !r.existed);
        match src {
            Source::Delete => hooks_outcome = Some((Outcome::Delete, cur.clone(), *mode)),
            Source::Bytes(bytes) => {
                match hooks::remove_groups(
                    &bytes,
                    "hooks",
                    &["PreToolUse", "UserPromptSubmit"],
                    &["guard codex", "prompt codex"],
                    false,
                ) {
                    Ok(r) => {
                        for (event, idx) in &r.groups {
                            let snake = if event == "PreToolUse" {
                                "pre_tool_use"
                            } else {
                                "user_prompt_submit"
                            };
                            removed_snake.push((snake.to_string(), *idx));
                        }
                        if r.shared_kept > 0 {
                            ctx.notes.push(format!(
                                "Left Swarmyard's entry in a group it shares with another tool in ~/{}, so Codex keeps trusting that tool; remove it by hand",
                                codex::CODEX_HOOKS
                            ));
                        }
                        hooks_outcome =
                            Some((json_outcome(cur, r.data, created), cur.clone(), *mode));
                    }
                    Err(e) => {
                        ctx.notes
                            .push(format!("Left ~/{} alone: {e}", codex::CODEX_HOOKS));
                        return; // its groups and the trust of the others must stay in step
                    }
                }
            }
        }
    }
    let mut config_outcome = None;
    if let (Some((cur, mode)), Some(src)) = (&config, c_src) {
        match src {
            Source::Delete => config_outcome = Some((Outcome::Delete, cur.clone(), *mode)),
            Source::Bytes(bytes) => {
                match codex::remove_codex_config(&bytes, &hooks_path, &removed_snake) {
                    Ok(r) => {
                        ctx.notes.extend(r.notes);
                        let out = if r.data == *cur {
                            Outcome::Keep
                        } else {
                            Outcome::Write(r.data)
                        };
                        config_outcome = Some((out, cur.clone(), *mode));
                    }
                    Err(e) => {
                        ctx.notes.push(format!("Left ~/{CODEX_CONFIG} alone: {e}"));
                        if !removed_snake.is_empty() {
                            ctx.notes.push(format!(
                                "Left Swarmyard's groups in ~/{} too, so that Codex keeps trusting the other tools' entries",
                                codex::CODEX_HOOKS
                            ));
                            return;
                        }
                    }
                }
            }
        }
    }
    if let Some((o, cur, mode)) = hooks_outcome {
        ctx.apply(
            codex::CODEX_HOOKS,
            cur,
            mode,
            o,
            "Take Swarmyard's entries out of Codex",
            !from_record,
        );
    }
    if let Some((o, cur, mode)) = config_outcome {
        ctx.apply(
            CODEX_CONFIG,
            cur,
            mode,
            o,
            "Take Swarmyard out of Codex's configuration",
            !from_record,
        );
    }
}
