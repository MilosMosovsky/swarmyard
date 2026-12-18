//! Files that act without being asked for: a program starts them, or takes its
//! orders from them, when somebody opens the project, commits, installs, builds,
//! tests or pushes. Whoever takes over a worker's branch reads these first.

/// Everything below a folder with one of these names.
const FOLDERS: &[&str] = &[
    // AI tools.
    ".agent",
    ".agents",
    ".claude",
    ".codex",
    ".cursor",
    ".gemini",
    "_agent",
    "_agents",
    // Editors.
    ".devcontainer",
    ".fleet",
    ".idea",
    ".vscode",
    ".zed",
    // Git hooks.
    ".githooks",
    ".husky",
    // Build servers.
    ".buildkite",
    ".circleci",
    ".github",
    ".gitlab",
    ".tekton",
    // Build tools.
    ".cargo",
    ".mvn",
    ".yarn",
    "buildsrc",
];

const NAMES: &[&str] = &[
    // AI tools.
    ".cursorrules",
    ".mcp.json",
    ".windsurfrules",
    "agents.md",
    "agents.override.md",
    "claude.local.md",
    "claude.md",
    "gemini.md",
    "mcp.json",
    // Git, and what it runs under these names from any folder of hooks.
    ".gitmodules",
    ".lefthook.yml",
    ".pre-commit-config.yaml",
    "applypatch-msg",
    "commit-msg",
    "lefthook.yml",
    "post-applypatch",
    "post-checkout",
    "post-commit",
    "post-merge",
    "post-rewrite",
    "pre-applypatch",
    "pre-auto-gc",
    "pre-commit",
    "pre-merge-commit",
    "pre-push",
    "pre-rebase",
    "prepare-commit-msg",
    "reference-transaction",
    // Build servers.
    ".gitlab-ci.yml",
    ".travis.yml",
    "azure-pipelines.yml",
    "bitbucket-pipelines.yml",
    "jenkinsfile",
    // Shells.
    ".bash_profile",
    ".bashrc",
    ".envrc",
    ".mise.toml",
    ".profile",
    ".tool-versions",
    ".zprofile",
    ".zshenv",
    ".zshrc",
    "mise.toml",
    // Installing, building and testing.
    ".pnp.cjs",
    ".pnpmfile.cjs",
    ".yarnrc.yml",
    "build.rs",
    "build.xml",
    "build.zig",
    "bunfig.toml",
    "cargo.toml",
    "cmakelists.txt",
    "compose.yaml",
    "compose.yml",
    "configure",
    "conftest.py",
    "deno.json",
    "deno.jsonc",
    "dockerfile",
    "gemfile",
    "gnumakefile",
    "gradlew",
    "gradlew.bat",
    "gradle-wrapper.jar",
    "gradle-wrapper.properties",
    "justfile",
    "makefile",
    "meson.build",
    "mix.exs",
    "mvnw",
    "mvnw.cmd",
    "noxfile.py",
    "package.json",
    "package.swift",
    "podfile",
    "pom.xml",
    "pyproject.toml",
    "rakefile",
    "setup.cfg",
    "setup.py",
    "sitecustomize.py",
    "taskfile.yaml",
    "taskfile.yml",
    "tox.ini",
    "vagrantfile",
];

const ENDINGS: &[&str] = &[
    ".cmake",
    ".code-workspace",
    ".csproj",
    ".gemspec",
    ".gradle",
    ".gradle.kts",
    ".mk",
    ".pbxproj",
    ".podspec",
    ".pth",
    ".sbt",
    ".targets",
    ".xcscheme",
];

/// Settings that are programs, such as `vite.config.ts`.
const SCRIPTS: &[&str] = &["js", "cjs", "mjs", "ts", "cts", "mts"];

pub(crate) fn acts_by_itself(path: &str) -> bool {
    // As a Mac compares names: `ſ` is an `s` to it, and lower case alone keeps it.
    let path = path.to_uppercase().to_lowercase();
    let mut folders: Vec<&str> = path.split('/').collect();
    let name = folders.pop().unwrap_or_default();
    let is_script = || {
        let (stem, ending) = name.rsplit_once('.').unwrap_or_default();
        let is_settings =
            stem.ends_with(".config") || (stem.starts_with('.') && stem.ends_with("rc"));
        is_settings && SCRIPTS.contains(&ending)
    };
    folders.iter().any(|f| FOLDERS.contains(f))
        || NAMES.contains(&name)
        || name.starts_with("docker-compose.")
        || name.starts_with("dockerfile.")
        || ENDINGS.iter().any(|e| name.ends_with(e))
        || is_script()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_that_act_by_themselves_are_known_by_name() {
        for path in [
            ".claude/settings.local.json",
            "app/.Claude/hooks/x.sh",
            ".hu\u{17f}ky/pre-push",
            ".mcp.json",
            ".github/workflows/ci.yml",
            "hooks/post-checkout",
            ".vscode/tasks.json",
            "web/package.json",
            "Makefile",
            "crates/a/build.rs",
            "vite.config.ts",
            ".eslintrc.cjs",
            "App.xcodeproj/project.pbxproj",
            "AGENTS.md",
        ] {
            assert!(acts_by_itself(path), "{path}");
        }
        for path in [
            "src/main.rs",
            "README.md",
            "docs/claude/notes.md",
            "src/config.ts",
            "src/package.rs",
            "run.sh",
        ] {
            assert!(!acts_by_itself(path), "{path}");
        }
    }
}
