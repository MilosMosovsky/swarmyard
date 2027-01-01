//! Unified diff renderer for `swarmyard install --dry-run`.

use crate::install::{Change, ChangeKind, CreatedLink, InstallError};
use std::fmt::Write as FmtWrite;
use std::io::Write;
use std::path::Path;

impl Change {
    pub(crate) fn write_diff(&self, home: &Path, out: &mut dyn Write) -> Result<(), InstallError> {
        let (before, after) = match &self.kind {
            ChangeKind::File { before, after, .. } => (before.as_deref(), after.as_slice()),
            ChangeKind::Delete { before, .. } => (Some(before.as_slice()), &[][..]),
            ChangeKind::Unlink { .. } => {
                writeln!(out, "remove link {}", home.join(&self.path).display())?;
                return Ok(());
            }
            ChangeKind::Symlink { display_target, .. } => {
                let created = CreatedLink {
                    link: home.join(&self.path),
                    target: home.join(display_target),
                };
                writeln!(out, "{created}")?;
                return Ok(());
            }
            ChangeKind::Replace { summary, .. } => {
                // Never print instruction file contents; show the plain-words summary only.
                writeln!(out, "{summary}")?;
                return Ok(());
            }
        };
        let path = home.join(&self.path);
        // Even three lines of diff context can disclose private instructions
        // when a dry run is redirected to a log.
        if before.is_some() && super::originals::GLOBAL_INSTRUCTIONS.contains(&self.path.as_str()) {
            writeln!(out, "Update Swarmyard's instructions in {}", path.display())?;
            if let Some(added) = after.strip_prefix(before.unwrap_or_default())
                && added.trim_ascii() == super::DISPATCH_IMPORT_LINE.as_bytes()
            {
                writeln!(out, "+{}", super::DISPATCH_IMPORT_LINE)?;
            }
            return Ok(());
        }
        let path_str = path.display().to_string();
        let source = if before.is_none() {
            "/dev/null"
        } else {
            path_str.as_str()
        };
        let old_lines = split_lines(before.unwrap_or_default());
        let new_lines = split_lines(after);

        let mut prefix = 0usize;
        while prefix < old_lines.len().min(new_lines.len())
            && old_lines[prefix] == new_lines[prefix]
        {
            prefix += 1;
        }
        let mut old_end = old_lines.len();
        let mut new_end = new_lines.len();
        while old_end > prefix
            && new_end > prefix
            && old_lines[old_end - 1] == new_lines[new_end - 1]
        {
            old_end -= 1;
            new_end -= 1;
        }

        let start = prefix.saturating_sub(3);
        let end = (new_end + 3).min(new_lines.len());

        let mut diff = String::new();
        let _ = writeln!(diff, "--- {source}");
        let _ = writeln!(diff, "+++ {path_str}");
        let _ = writeln!(
            diff,
            "@@ -{} +{} @@",
            line_range(start, old_end + end - new_end),
            line_range(start, end)
        );
        write_diff_lines(&mut diff, " ", &new_lines[start..prefix]);
        write_diff_lines(&mut diff, "-", &old_lines[prefix..old_end]);
        write_diff_lines(&mut diff, "+", &new_lines[prefix..new_end]);
        write_diff_lines(&mut diff, " ", &new_lines[new_end..end]);
        out.write_all(diff.as_bytes())?;
        Ok(())
    }
}

pub(crate) fn split_lines(data: &[u8]) -> Vec<String> {
    if data.is_empty() {
        return Vec::new();
    }
    String::from_utf8_lossy(data)
        .split_inclusive('\n')
        .map(str::to_string)
        .collect()
}

fn line_range(start: usize, end: usize) -> String {
    if start == end {
        format!("{start},0")
    } else {
        format!("{},{}", start + 1, end - start)
    }
}

fn write_diff_lines(out: &mut String, prefix: &str, lines: &[String]) {
    for line in lines {
        out.push_str(prefix);
        out.push_str(line);
        if !line.ends_with('\n') {
            out.push_str("\n\\ No newline at end of file\n");
        }
    }
}
