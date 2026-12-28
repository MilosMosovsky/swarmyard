//! The one matcher for "the user asked for a swarm": used by the prompt hook
//! (adds a note) and by the guard (refuses a native subagent
//! call once). Words in code, URLs, paths, quotes and pasted blocks do not count.

use crate::config::{Config, SwarmKeywordsConfig};
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::Path;

/// Which agent CLI a hook or session belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Host {
    Claude,
    Codex,
    Agy,
}

impl Host {
    pub const ALL: [Host; 3] = [Host::Claude, Host::Codex, Host::Agy];

    pub fn as_str(self) -> &'static str {
        match self {
            Host::Claude => "claude",
            Host::Codex => "codex",
            Host::Agy => "agy",
        }
    }

    pub fn parse(s: &str) -> Option<Host> {
        match s {
            "claude" => Some(Host::Claude),
            "codex" => Some(Host::Codex),
            "agy" => Some(Host::Agy),
            _ => None,
        }
    }

    /// The CLI behind the name an MCP client gives itself.
    pub fn of_client(name: &str) -> Option<Host> {
        let name = name.to_lowercase();
        if name.contains("claude") {
            Some(Host::Claude)
        } else if name.contains("codex") {
            Some(Host::Codex)
        } else if ["antigravity", "agy", "gemini"]
            .iter()
            .any(|n| name.contains(n))
        {
            Some(Host::Agy)
        } else {
            None
        }
    }

    /// The name people use for it.
    pub fn display(self) -> &'static str {
        match self {
            Host::Claude => "Claude Code",
            Host::Codex => "Codex",
            Host::Agy => "Antigravity",
        }
    }
}

/// Claude's setting for its own "ultracode" keyword. `false` hands the word to Swarmyard.
pub const CLAUDE_KEYWORD_KEY: &str = "workflowKeywordTriggerEnabled";

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Strength {
    /// swarm, ultraswarm, ultracode, ultracook, megacook, "run subagents", "parallel agents",
    /// "zerg it": a note, and the guard when the request is clear.
    Strong,
    /// "nuke it", "zerg" alone, parallelize, "in parallel", "autonomous coding", "agentic coding", "agentic way":
    /// a note only, because the words may be about the code and not about agents.
    Weak,
}

/// One built-in trigger word or phrase that users can switch off in `swarm.keywords.off`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuiltInKeyword {
    pub word: &'static str,
    pub strength: Strength,
}

pub const BUILT_IN_KEYWORDS: &[BuiltInKeyword] = &[
    BuiltInKeyword {
        word: "swarm",
        strength: Strength::Strong,
    },
    BuiltInKeyword {
        word: "ultracode",
        strength: Strength::Strong,
    },
    BuiltInKeyword {
        word: "ultraswarm",
        strength: Strength::Strong,
    },
    BuiltInKeyword {
        word: "ultracook",
        strength: Strength::Strong,
    },
    BuiltInKeyword {
        word: "megacook",
        strength: Strength::Strong,
    },
    BuiltInKeyword {
        word: "run subagents",
        strength: Strength::Strong,
    },
    BuiltInKeyword {
        word: "parallel agents",
        strength: Strength::Strong,
    },
    BuiltInKeyword {
        word: "zerg it",
        strength: Strength::Strong,
    },
    // "Zerg" is also a race in a game, so alone it is only a hint.
    BuiltInKeyword {
        word: "zerg",
        strength: Strength::Weak,
    },
    // "Nuke it" also means "delete it", so it is never a go-ahead by itself.
    BuiltInKeyword {
        word: "nuke it",
        strength: Strength::Weak,
    },
    BuiltInKeyword {
        word: "parallelize",
        strength: Strength::Weak,
    },
    BuiltInKeyword {
        word: "in parallel",
        strength: Strength::Weak,
    },
    BuiltInKeyword {
        word: "autonomous coding",
        strength: Strength::Weak,
    },
    BuiltInKeyword {
        word: "agentic coding",
        strength: Strength::Weak,
    },
    BuiltInKeyword {
        word: "agentic way",
        strength: Strength::Weak,
    },
];

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct BuiltInKeywordView {
    pub word: &'static str,
    pub on: bool,
    pub strength: Strength,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct KeywordsView {
    pub built_in: Vec<BuiltInKeywordView>,
    pub added: Vec<String>,
}

impl Default for KeywordsView {
    fn default() -> Self {
        keywords_view(&SwarmKeywordsConfig::default())
    }
}

fn normalize_keyword_phrase(raw: &str) -> String {
    raw.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

pub fn is_builtin_keyword(word: &str) -> bool {
    let norm = normalize_keyword_phrase(word);
    BUILT_IN_KEYWORDS.iter().any(|k| k.word == norm)
}

pub fn keywords_view(cfg: &SwarmKeywordsConfig) -> KeywordsView {
    let off: BTreeSet<String> = cfg
        .off
        .iter()
        .map(|w| normalize_keyword_phrase(w))
        .filter(|w| !w.is_empty())
        .collect();
    let built_in = BUILT_IN_KEYWORDS
        .iter()
        .map(|k| BuiltInKeywordView {
            word: k.word,
            on: !off.contains(k.word),
            strength: k.strength,
        })
        .collect();
    let mut seen_added = BTreeSet::new();
    let mut added = Vec::new();
    for w in &cfg.add {
        let norm = normalize_keyword_phrase(w);
        if !norm.is_empty() && !is_builtin_keyword(&norm) && seen_added.insert(norm.clone()) {
            added.push(norm);
        }
    }
    KeywordsView { built_in, added }
}

/// Active keyword overrides from `swarm.keywords`: switched-off built-in words
/// and pre-tokenized user-added strong words or phrases.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Keywords {
    off: BTreeSet<String>,
    added: Vec<(String, Vec<String>)>,
}

impl Keywords {
    pub fn from_config(cfg: &SwarmKeywordsConfig) -> Self {
        let off = cfg
            .off
            .iter()
            .map(|w| normalize_keyword_phrase(w))
            .filter(|w| !w.is_empty())
            .collect();
        let mut seen = BTreeSet::new();
        let mut added = Vec::new();
        for w in &cfg.add {
            let norm = normalize_keyword_phrase(w);
            if norm.is_empty() || is_builtin_keyword(&norm) || !seen.insert(norm.clone()) {
                continue;
            }
            let words: Vec<String> = tokenize(&norm).into_iter().map(|t| t.text).collect();
            if !words.is_empty() {
                added.push((norm, words));
            }
        }
        // Match longer custom phrases before shorter prefixes.
        added.sort_by_key(|a| std::cmp::Reverse(a.1.len()));
        Self { off, added }
    }

    pub fn is_off(&self, builtin: &str) -> bool {
        self.off.contains(builtin)
    }
}

/// Loads `swarm.keywords` from the config file named by `get_env`, falling back
/// to the built-in list when the file does not exist or has any error.
pub fn keywords_from_env<F>(get_env: &F) -> Keywords
where
    F: Fn(&str) -> Option<OsString>,
{
    let Some(path) = crate::config::path_from_env(get_env) else {
        return Keywords::default();
    };
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return Keywords::default();
    };
    // Fast path for hooks: a file without `keywords` uses the built-in list whether valid or not.
    if !raw.contains("keywords") {
        return Keywords::default();
    }
    match Config::from_yaml(&raw, &path.display().to_string()) {
        Ok(cfg) => Keywords::from_config(&cfg.swarm.keywords),
        Err(_) => Keywords::default(),
    }
}

/// What matched, for the wording of the note.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    pub strength: Strength,
    pub word: String,
    /// The sentence plainly asks for it, not only as a subject.
    /// Anything less gets a note, and `swarm_start` asks the user first.
    pub clear: bool,
}

/// Where the matcher runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    /// Whether the word "ultracode" is ours here. In Claude Code it is Claude's own
    /// workflow keyword unless the user switched that off.
    pub ultracode: bool,
    pub keywords: Keywords,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            ultracode: true,
            keywords: Keywords::default(),
        }
    }
}

/// Longest prompt text looked at; a hook must stay fast on a pasted book.
const SCAN_LIMIT: usize = 64 * 1024;

/// A long message often carries pasted text the CLI did not mark, so there only
/// its first and last words count as the user's own request.
const LONG_PROMPT: usize = 2000;
const PROMPT_EDGE: usize = 400;

pub fn find(prompt: &str) -> Option<Strength> {
    find_with(prompt, &Options::default()).map(|h| h.strength)
}

pub fn find_with(prompt: &str, options: &Options) -> Option<Hit> {
    let cleaned = strip_ignored(clip(prompt));
    let mut best: Option<Hit> = None;
    let mut refused = false;
    for sentence in sentences(&cleaned) {
        let tokens = tokenize(sentence);
        if tokens.is_empty() || is_definition_question(&tokens) {
            continue;
        }
        let at = sentence.as_ptr() as usize - cleaned.as_ptr() as usize;
        let own_words = cleaned.len() <= LONG_PROMPT
            || at < PROMPT_EDGE
            || at + sentence.len() + PROMPT_EDGE > cleaned.len();
        let (hits, declined) = hits_in(&tokens, options);
        refused |= declined;
        for mut hit in hits {
            hit.clear &= own_words;
            let rank = |h: &Hit| (h.strength == Strength::Strong, h.clear);
            if best.as_ref().is_none_or(|b| rank(&hit) > rank(b)) {
                best = Some(hit);
            }
        }
    }
    // "Use a swarm. No, don't swarm it": the user has to say which.
    if let Some(hit) = &mut best {
        hit.clear &= !refused;
    }
    best
}

/// True when the user said, in so many words, to use Claude's own workflow or
/// subagents: the guard then lets the native call through.
pub fn wants_native(prompt: &str) -> bool {
    let cleaned = strip_ignored(clip(prompt));
    let text = normalize_text(&cleaned);
    const PHRASES: [&str; 9] = [
        "own workflow",
        "claude workflow",
        "claude's workflow",
        "built-in workflow",
        "builtin workflow",
        "native workflow",
        "native subagent",
        "own subagent",
        "claude's subagent",
    ];
    PHRASES.iter().any(|p| text.contains(p))
}

/// Reads Claude's keyword setting: user file, then the project's, then its local one.
/// Returns whether "ultracode" still belongs to Claude's own workflow.
pub fn claude_keeps_ultracode(config_dir: &Path, project: Option<&Path>) -> bool {
    let mut files = vec![config_dir.join("settings.json")];
    if let Some(p) = project {
        files.push(p.join(".claude/settings.json"));
        files.push(p.join(".claude/settings.local.json"));
    }
    let mut enabled = true;
    for f in files {
        let Ok(raw) = std::fs::read(&f) else { continue };
        let Ok(v) = serde_json::from_slice::<serde_json::Value>(&raw) else {
            continue;
        };
        if let Some(b) = v.get(CLAUDE_KEYWORD_KEY).and_then(|b| b.as_bool()) {
            enabled = b;
        }
    }
    enabled
}

fn clip(s: &str) -> &str {
    if s.len() <= SCAN_LIMIT {
        return s;
    }
    let mut end = SCAN_LIMIT;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn normalize_text(s: &str) -> String {
    s.to_lowercase()
        .replace(['\u{2019}', '\u{2018}'], "'")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Tags whose content is somebody else's text, not the user's request.
const IGNORED_TAGS: [&str; 9] = [
    "pasted_content",
    "paste",
    "pasted",
    "system-reminder",
    "swarmyard-messages",
    "task-notification",
    "command-output",
    "local-command-stdout",
    "user-attachment",
];

/// Removes everything that is not the user's own words: tagged blocks, code
/// fences, indented code, quoted lines, inline code and URLs.
fn strip_ignored(text: &str) -> String {
    let without_tags = strip_tags(text);
    let mut out = String::with_capacity(without_tags.len());
    let mut in_fence = false;
    let mut prev_blank = true;
    let mut prev_code = false;
    for line in without_tags.lines() {
        let trimmed = line.trim_start();
        let lead = line.len() - trimmed.len();
        if lead <= 3 && (trimmed.starts_with("```") || trimmed.starts_with("~~~")) {
            in_fence = !in_fence;
            out.push('\n');
            prev_blank = false;
            prev_code = true;
            continue;
        }
        if in_fence {
            out.push('\n');
            continue;
        }
        let indented = line.starts_with('\t') || line.starts_with("    ");
        if trimmed.starts_with('>') || (indented && (prev_blank || prev_code)) {
            out.push('\n');
            prev_blank = false;
            prev_code = indented;
            continue;
        }
        prev_code = false;
        prev_blank = trimmed.is_empty();
        out.push_str(&strip_inline(line));
        out.push('\n');
    }
    out
}

fn strip_tags(text: &str) -> String {
    let lower = text.to_lowercase();
    // Lowercasing can change byte lengths for a few scripts; give up on tags then.
    if lower.len() != text.len() {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    'outer: while at < text.len() {
        let rest = &lower[at..];
        let Some(open) = rest.find('<') else { break };
        let open_at = at + open;
        for tag in IGNORED_TAGS {
            let head = format!("<{tag}");
            if lower[open_at..].starts_with(&head)
                && lower[open_at + head.len()..]
                    .chars()
                    .next()
                    .is_some_and(|c| c == '>' || c == ' ' || c == '\n' || c == '/')
            {
                out.push_str(&text[at..open_at]);
                let close = format!("</{tag}>");
                match lower[open_at..].find(&close) {
                    Some(c) => at = open_at + c + close.len(),
                    None => at = text.len(),
                }
                out.push('\n');
                continue 'outer;
            }
        }
        out.push_str(&text[at..=open_at]);
        at = open_at + 1;
    }
    if at < text.len() {
        out.push_str(&text[at..]);
    }
    out
}

/// Inline code in backticks (a run closes with a run of the same length) and URLs.
fn strip_inline(line: &str) -> String {
    let chars: Vec<char> = line.chars().collect();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '`' {
            let mut n = 0;
            while i + n < chars.len() && chars[i + n] == '`' {
                n += 1;
            }
            // Find the closing run of the same length.
            let mut j = i + n;
            let mut close = None;
            while j < chars.len() {
                if chars[j] == '`' {
                    let mut m = 0;
                    while j + m < chars.len() && chars[j + m] == '`' {
                        m += 1;
                    }
                    if m == n {
                        close = Some(j + m);
                        break;
                    }
                    j += m;
                } else {
                    j += 1;
                }
            }
            if let Some(end) = close {
                out.push(' ');
                i = end;
                continue;
            }
            out.extend(std::iter::repeat_n('`', n));
            i += n;
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    // URLs: drop whitespace-separated tokens that are or contain one.
    out.split(' ')
        .map(|tok| {
            let l = tok.to_lowercase();
            if l.contains("://") || l.starts_with("www.") || l.starts_with("mailto:") {
                ""
            } else {
                tok
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Sentences end at a newline, or at . ! ? followed by a space or the end, so
/// a file name such as `swarm.rs` stays in one piece.
fn sentences(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        let ends = match c {
            '\n' => true,
            '.' | '!' | '?' => chars.peek().is_none_or(|(_, n)| n.is_whitespace()),
            _ => false,
        };
        if ends {
            out.push(&text[start..i]);
            start = i + c.len_utf8();
        }
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}

#[derive(Debug, Clone)]
struct Token {
    text: String,
    /// A comma followed it: a pause, so a refusal before it does not reach the next words.
    pause: bool,
}

fn tokenize(sentence: &str) -> Vec<Token> {
    sentence
        .split(|c: char| c.is_whitespace() || matches!(c, '\u{2014}' | '\u{2013}' | '\u{2026}'))
        .filter_map(|raw| {
            let pause = raw.ends_with(',') || raw.ends_with(';') || raw.ends_with(':');
            let text = raw
                .trim_matches(|c: char| {
                    matches!(
                        c,
                        '(' | ')'
                            | '['
                            | ']'
                            | '{'
                            | '}'
                            | '"'
                            | '\''
                            | '\u{201c}'
                            | '\u{201d}'
                            | '\u{2018}'
                            | '\u{2019}'
                            | '*'
                            | '_'
                            | ','
                            | ';'
                            | ':'
                            | '<'
                            | '>'
                    )
                })
                .to_lowercase()
                .replace('\u{2019}', "'");
            if text.is_empty() {
                None
            } else {
                Some(Token { text, pause })
            }
        })
        .collect()
}

/// "What does swarm mean?", "define ultracode": about the word, not a request.
fn is_definition_question(tokens: &[Token]) -> bool {
    if tokens.len() > 8 {
        return false;
    }
    let first = tokens[0].text.as_str();
    let second = tokens.get(1).map(|t| t.text.as_str()).unwrap_or("");
    matches!(
        (first, second),
        ("what", "is" | "are" | "does" | "do")
            | ("what's", _)
            | ("whats", _)
            | ("define", _)
            | ("meaning", "of")
            | ("explain", "what")
            | ("how", "do" | "does")
            | ("is", _)
            | ("why", _)
    ) && !tokens.iter().any(|t| {
        matches!(
            t.text.as_str(),
            "start" | "run" | "launch" | "use" | "spawn" | "create" | "do"
        ) && t.text != first
    })
}

/// A word right before or after that makes the hit about something else.
const SKIP_BEFORE: [&str; 15] = [
    "word",
    "term",
    "keyword",
    "phrase",
    "name",
    "called",
    "named",
    "docker",
    "particle",
    "ethereum",
    "bee",
    "bees",
    "honeybee",
    "honey",
    "kubernetes",
];
const SKIP_AFTER: [&str; 17] = [
    "intelligence",
    "mode",
    "robotics",
    "robot",
    "robots",
    "optimization",
    "optimisation",
    "algorithm",
    "algorithms",
    "keyword",
    "word",
    "term",
    "trigger",
    "triggers",
    "matcher",
    "kit",
    "manager",
];
/// What makes the word only the first half of something else: "make the swarm popup nicer".
const PARTS: [&str; 16] = [
    "name",
    "names",
    "creation",
    "page",
    "popup",
    "card",
    "notification",
    "notifications",
    "tool",
    "tools",
    "skill",
    "app",
    "feature",
    "plan",
    "id",
    "ui",
];
/// A refusal: the user does not want what follows.
const NEGATIONS: [&str; 9] = [
    "no", "not", "without", "don't", "dont", "never", "avoid", "skip", "instead",
];

/// Stopping, or talking about one that ran: never a request for a new one.
const ENDING: [&str; 17] = [
    "stop",
    "stopped",
    "cancel",
    "cancelled",
    "abort",
    "pause",
    "paused",
    "kill",
    "end",
    "ended",
    "finished",
    "failed",
    "status",
    "progress",
    "last",
    "previous",
    "yesterday",
];
/// Somebody's existing thing: "our swarm cluster".
const POSSESSIVES: [&str; 5] = ["our", "your", "their", "its", "my"];
/// Words that ask for the thing named after them.
const REQUESTS: [&str; 18] = [
    "use", "using", "run", "start", "launch", "spawn", "create", "dispatch", "make", "do", "go",
    "try", "with", "via", "want", "need", "needs", "by",
];
/// What may stand between a request and the thing: "use a small swarm", but not
/// "needs the name of a swarm".
const LINKS: [&str; 23] = [
    "a",
    "an",
    "the",
    "this",
    "that",
    "another",
    "one",
    "some",
    "few",
    "new",
    "small",
    "little",
    "big",
    "quick",
    "test",
    "real",
    "more",
    "me",
    "us",
    "swarmyard",
    "multiple",
    "several",
    "parallel",
];
/// What follows a bare word that is used as a verb: "swarm this".
const OBJECTS: [&str; 16] = [
    "this",
    "that",
    "these",
    "those",
    "it",
    "them",
    "everything",
    "the",
    "all",
    "every",
    "each",
    "my",
    "on",
    "over",
    "across",
    "please",
];
/// What an order ends with: "swarm it hard".
const THINGS: [&str; 7] = ["it", "this", "that", "these", "those", "them", "everything"];
const HOW: [&str; 9] = [
    "hard", "harder", "now", "please", "pls", "again", "all", "bro", "chat",
];
/// What may stand before a request that opens the sentence: "ok, please swarm this".
const OPENERS: [&str; 14] = [
    "please", "pls", "ok", "okay", "yes", "now", "and", "then", "so", "just", "let's", "lets",
    "hey", "no",
];

fn refuses(word: &str) -> bool {
    NEGATIONS.contains(&word) || word.ends_with("n't") || word == "cannot"
}

/// "Fix the login bug, just swarm it": an order of its own at the end of a
/// sentence or between pauses. "The just swarm it trend" is none.
fn orders(tokens: &[Token], at: usize) -> bool {
    let word = |i: usize| tokens.get(i).map_or("", |t| t.text.as_str());
    const VERBS: [&str; 9] = [
        "swarm",
        "zerg",
        "cook",
        "ultraswarm",
        "ultra-swarm",
        "ultracook",
        "ultra-cook",
        "megacook",
        "mega-cook",
    ];
    if !VERBS.contains(&word(at)) || !THINGS.contains(&word(at + 1)) {
        return false;
    }
    let mut end = at + 1;
    while !tokens[end].pause && HOW.contains(&word(end + 1)) {
        end += 1;
    }
    let mut from = at;
    while from > 0 && !tokens[from - 1].pause && OPENERS.contains(&word(from - 1)) {
        from -= 1;
    }
    let asked = from >= 2 && word(from - 1) == "you" && matches!(word(from - 2), "can" | "could");
    let joined = matches!(word(from), "and" | "then" | "so");
    (tokens[end].pause || end + 1 == tokens.len())
        && (from == 0 || tokens[from - 1].pause || asked || joined)
}

/// Whether the words around a hit at `start..end` plainly ask for it.
fn plainly_asked(tokens: &[Token], start: usize, at: usize, end: usize) -> bool {
    let word = |t: &Token| t.text.trim_end_matches(['!', '?', '.']).to_string();
    let unsure = tokens.iter().enumerate().any(|(i, t)| {
        let w = word(t);
        // "No, use a swarm": the refusal is about something else.
        let answers = i == 0 && t.pause && w == "no";
        ENDING.contains(&w.as_str()) || (refuses(&w) && !answers)
    });
    if unsure || at > 0 && POSSESSIVES.contains(&tokens[at - 1].text.as_str()) {
        return false;
    }
    if orders(tokens, at) {
        return true;
    }
    let part = |t: &Token| PARTS.contains(&word(t).as_str());
    if !tokens[end - 1].pause && tokens.get(end).is_some_and(part) {
        return false;
    }
    let opens = tokens[..start]
        .iter()
        .all(|t| OPENERS.contains(&t.text.as_str()))
        // "Swarm creation needs a name" opens with the word, but asks for nothing.
        && (start < at
            || tokens[end - 1].pause
            || (tokens.get(end)).is_none_or(|t| OBJECTS.contains(&t.text.as_str())));
    // "Launch agents" are also a part of macOS.
    if tokens[at].text == "agents" && at > 0 && tokens[at - 1].text == "launch" {
        return false;
    }
    let linked =
        |t: &&Token| LINKS.contains(&t.text.as_str()) || t.text.chars().all(|c| c.is_ascii_digit());
    let verb = tokens[..at].iter().rev().find(|t| !linked(t));
    let asked = start < at || verb.is_some_and(|t| REQUESTS.contains(&t.text.as_str()));
    let last = end == tokens.len();
    // "Zerg it" is an order or nothing.
    if tokens[at].text == "zerg" {
        return false;
    }
    // "Fix all of it, ultracode": these words mean nothing else.
    let made_up = |t: &Token| t.text.contains("ultra") || t.text.starts_with("mega");
    opens || asked || (last && tokens[start..end].iter().any(made_up))
}

/// Asking for agents: one of these shortly before "subagents".
const ASKS: [&str; 16] = [
    "run", "running", "use", "using", "spawn", "start", "launch", "dispatch", "create", "send",
    "with", "via", "fan", "parallel", "multiple", "several",
];
/// "Agents" alone is an everyday word, so it takes a verb that only fits starting them.
const AGENT_ASKS: [&str; 4] = ["spawn", "launch", "dispatch", "parallel"];
/// The CLI's own subagents, asked for by name.
const NATIVE: [&str; 4] = ["native", "own", "built-in", "claude's"];

/// Where a request for agents that ends at token `i` begins, or `None` when the
/// words only mention agents ("the subagents page").
fn asks_for_agents(tokens: &[Token], i: usize, asks: &[&str]) -> Option<usize> {
    let from = i.saturating_sub(3);
    let near = &tokens[from..i];
    if near.iter().any(|t| NATIVE.contains(&t.text.as_str())) {
        return None;
    }
    near.iter()
        .position(|t| asks.contains(&t.text.as_str()) && !t.pause)
        .map(|p| from + p)
}

fn match_added_keyword(tokens: &[Token], at: usize, words: &[String]) -> bool {
    if at + words.len() > tokens.len() {
        return false;
    }
    for (offset, expected) in words.iter().enumerate() {
        let tok = &tokens[at + offset];
        let text = tok.text.as_str();
        let bare = text.strip_suffix("'s").unwrap_or(text);
        if text != expected && bare != expected {
            return false;
        }
        if offset + 1 < words.len() && tok.pause {
            return false;
        }
    }
    true
}

/// The hits of one sentence, and whether it declines one ("don't use a swarm").
fn hits_in(tokens: &[Token], options: &Options) -> (Vec<Hit>, bool) {
    let kw = &options.keywords;
    let mut hits = Vec::new();
    let mut declined = false;
    let mut i = 0;
    while i < tokens.len() {
        let t = tokens[i].text.as_str();
        let t = t.strip_suffix("'s").unwrap_or(t);
        let next = tokens.get(i + 1).map(|t| t.text.as_str());
        // Where the request begins, for a refusal in front of it ("don't run subagents").
        let mut start = i;
        let mut agents = |asks: &[&str], word: &str, len| {
            start = asks_for_agents(tokens, i, asks)?;
            Some((Strength::Strong, word.to_string(), len))
        };
        let custom = kw
            .added
            .iter()
            .find(|(_, words)| match_added_keyword(tokens, i, words))
            .map(|(phrase, words)| (Strength::Strong, phrase.clone(), words.len()));
        let found: Option<(Strength, String, usize)> = custom.or_else(|| match t {
            "subagents" | "sub-agents" if !kw.is_off("run subagents") => {
                agents(&ASKS, "subagents", 1)
            }
            "sub" if !kw.is_off("run subagents") && next == Some("agents") => {
                agents(&ASKS, "subagents", 2)
            }
            "agents"
                if !kw.is_off("parallel agents")
                    && next == Some("in")
                    && tokens.get(i + 2).is_some_and(|t| t.text == "parallel") =>
            {
                Some((Strength::Strong, "agents in parallel".to_string(), 3))
            }
            "agents" if !kw.is_off("parallel agents") => agents(&AGENT_ASKS, "agents", 1),
            "parallelize" | "parallelise" | "paralelize" | "paralelise" | "paralellize"
            | "parallellize"
                if !kw.is_off("parallelize") =>
            {
                Some((Strength::Weak, "parallelize".to_string(), 1))
            }
            "in" if !kw.is_off("in parallel") && next == Some("parallel") => {
                Some((Strength::Weak, "in parallel".to_string(), 2))
            }
            "swarm" | "swarming" if !kw.is_off("swarm") => Some((
                Strength::Strong,
                if t == "swarm" {
                    "swarm".to_string()
                } else {
                    "swarming".to_string()
                },
                1,
            )),
            // Switched off, "zerg it" is not a hint either.
            "zerg" if !tokens[i].pause && next == Some("it") => {
                (!kw.is_off("zerg it")).then(|| (Strength::Strong, "zerg it".to_string(), 2))
            }
            "zerg" if !kw.is_off("zerg") => Some((Strength::Weak, "zerg".to_string(), 1)),
            "ultraswarm" | "ultra-swarm" if !kw.is_off("ultraswarm") => {
                Some((Strength::Strong, "ultraswarm".to_string(), 1))
            }
            "ultra" if !kw.is_off("ultraswarm") && next == Some("swarm") => {
                Some((Strength::Strong, "ultraswarm".to_string(), 2))
            }
            "ultracook" | "ultra-cook" if !kw.is_off("ultracook") => {
                Some((Strength::Strong, "ultracook".to_string(), 1))
            }
            "ultra" if !kw.is_off("ultracook") && next == Some("cook") => {
                Some((Strength::Strong, "ultracook".to_string(), 2))
            }
            "megacook" | "mega-cook" if !kw.is_off("megacook") => {
                Some((Strength::Strong, "megacook".to_string(), 1))
            }
            "mega" if !kw.is_off("megacook") && next == Some("cook") => {
                Some((Strength::Strong, "megacook".to_string(), 2))
            }
            "nuke" if !kw.is_off("nuke it") && next == Some("it") => {
                Some((Strength::Weak, "nuke it".to_string(), 2))
            }
            "ultracode" | "ultra-code" if options.ultracode && !kw.is_off("ultracode") => {
                Some((Strength::Strong, "ultracode".to_string(), 1))
            }
            "ultra" if options.ultracode && !kw.is_off("ultracode") && next == Some("code") => {
                Some((Strength::Strong, "ultra code".to_string(), 2))
            }
            "autonomous-coding" if !kw.is_off("autonomous coding") => {
                Some((Strength::Weak, "autonomous coding".to_string(), 1))
            }
            "agentic-coding" if !kw.is_off("agentic coding") => {
                Some((Strength::Weak, "agentic coding".to_string(), 1))
            }
            "autonomous" if !kw.is_off("autonomous coding") && next == Some("coding") => {
                Some((Strength::Weak, "autonomous coding".to_string(), 2))
            }
            "agentic" if !kw.is_off("agentic coding") && next == Some("coding") => {
                Some((Strength::Weak, "agentic coding".to_string(), 2))
            }
            "agentic" if !kw.is_off("agentic way") && next == Some("way") => {
                Some((Strength::Weak, "agentic way".to_string(), 2))
            }
            _ => None,
        });
        let Some((strength, word, len)) = found else {
            i += 1;
            continue;
        };
        let before = i.checked_sub(1).map(|p| tokens[p].text.as_str());
        let after = tokens.get(i + len).map(|t| t.text.as_str());
        let skip_before = before.is_some_and(|b| SKIP_BEFORE.contains(&b));
        let skip_after = after.is_some_and(|a| SKIP_AFTER.contains(&a));
        // A refusal reaches the words after it up to a pause, and stopping one is no request.
        let negated = (0..i)
            .any(|n| refuses(&tokens[n].text) && !tokens[n..i].iter().any(|t| t.pause))
            || tokens[..start.max(i.saturating_sub(3))]
                .iter()
                .rev()
                .take(3)
                .any(|t| ENDING[..8].contains(&t.text.as_str()));
        declined |= negated;
        if !(skip_before || skip_after || negated) {
            let clear = strength == Strength::Strong && plainly_asked(tokens, start, i, i + len);
            hits.push(Hit {
                strength,
                word,
                clear,
            });
        }
        i += len;
    }
    (hits, declined)
}

#[cfg(test)]
mod tests {
    use super::*;
    use Strength::{Strong, Weak};

    fn claude_own() -> Options {
        Options {
            ultracode: false,
            ..Options::default()
        }
    }

    #[test]
    fn prompts_that_should_and_should_not_match() {
        let cases: &[(&str, Option<Strength>)] = &[
            ("refactor the parser, nuke it", Some(Weak)),
            ("megacook this migration", Some(Strong)),
            ("mega-cook the parser", Some(Strong)),
            ("fix the login bug, ultracook", Some(Strong)),
            ("ultraswarm the whole repo", Some(Strong)),
            ("zerg this repo", Some(Weak)),
            ("don't megacook it", None),
            ("don't zerg this", None),
            ("nuke the build folder", None),
            ("don't nuke it", None),
            // Plain requests.
            ("Use a swarm to review the auth code", Some(Strong)),
            ("swarm: find every race condition in src/", Some(Strong)),
            ("Run a SWARM over this repo", Some(Strong)),
            ("let's go swarming on the failing tests", Some(Strong)),
            ("ultracode this migration please", Some(Strong)),
            ("Ultracode: fix all the flaky tests", Some(Strong)),
            ("start the swarm", Some(Strong)),
            ("(swarm) audit the payments module", Some(Strong)),
            ("Please use **swarm** for the audit.", Some(Strong)),
            ("review the diff with a swarm, then summarise", Some(Strong)),
            ("This needs a swarm\u{2026}", Some(Strong)),
            (
                "do this swarm\u{2014}no wait, one at a time is fine, but still swarm it",
                Some(Strong),
            ),
            // Dictation.
            ("ultra code the whole refactor", Some(Strong)),
            ("please ultra-code this", Some(Strong)),
            ("ULTRA CODE review of the api", Some(Strong)),
            ("ultra   code this", Some(Strong)),
            ("this is ultra important code", None),
            // Weak phrases.
            ("I want autonomous coding for this ticket", Some(Weak)),
            ("do it the agentic way", Some(Weak)),
            ("try agentic coding on the backlog", Some(Weak)),
            ("Autonomous-coding run on the repo please", Some(Weak)),
            ("an autonomous agent that reads code", None),
            ("agentic workflows are a trend", None),
            ("the agentic loop in our product needs a retry", None),
            // Strong beats weak.
            ("autonomous coding with a swarm", Some(Strong)),
            // Questions about the word.
            ("What does swarm mean?", None),
            ("what is ultracode", None),
            ("What's a swarm?", None),
            ("define swarm", None),
            ("explain what ultracode means", None),
            ("the word swarm is in my notes", None),
            ("the keyword ultracode is not working", None),
            (
                "what is the best way to start a swarm on this repo",
                Some(Strong),
            ),
            // Other uses of the word.
            ("docker swarm init fails on the node", None),
            ("set up a Docker Swarm cluster", None),
            ("particle swarm optimization in python", None),
            ("swarm intelligence papers", None),
            ("swarm mode is enabled in the compose file", None),
            ("no, use a swarm", Some(Strong)),
            ("I do not know, a swarm would be fine", Some(Strong)),
            ("a bee swarm landed on the car", None),
            ("the swarm trigger fires too often", None),
            // Declined.
            ("don't use a swarm for this", None),
            ("no swarm, just fix the typo", None),
            ("do it without a swarm", None),
            ("never ultracode this", None),
            // Code, URLs, paths.
            ("find every file that mentions `swarm`", None),
            ("rename ``swarm`` to crew", None),
            ("```\nswarm start\n```\nthat is the log", None),
            ("see https://example.com/swarm for details", None),
            ("open src/swarm/engine.rs and read it", None),
            ("the file is swarm.rs", None),
            ("run swarm-run --help", None),
            ("the function swarm_start returns an id", None),
            ("~/Projects/swarm is where it lives", None),
            // Pasted blocks and quotes.
            (
                "fix this:\n<pasted_content>\nuse a swarm\n</pasted_content>",
                None,
            ),
            ("<system-reminder>swarm</system-reminder> hello", None),
            (
                "<task-notification>swarm finished</task-notification>",
                None,
            ),
            ("> use a swarm\nwhat does the quote say?", None),
            (
                "The log:\n\n    swarm started\n    swarm done\n\nwhy?",
                None,
            ),
            (
                "fix this:\n<pasted_content>\nold\n</pasted_content>\nand use a swarm",
                Some(Strong),
            ),
            // Other languages: the English word inside another language still counts.
            (
                "Pou\u{17e}i swarm na kontrolu bezpe\u{10d}nosti",
                Some(Strong),
            ),
            ("Mach das bitte mit einem swarm", Some(Strong)),
            ("Schwarm von Bienen", None),
            ("Schwarmintelligenz im Alltag", None),
            ("D\u{e9}ploie un swarm pour auditer le code", Some(Strong)),
            // Nothing at all.
            ("", None),
            ("fix the typo in the readme", None),
            ("   \n\n  ", None),
        ];
        for (prompt, want) in cases {
            assert_eq!(find(prompt), *want, "prompt {prompt:?}");
        }
        assert!(cases.len() >= 60, "{} cases", cases.len());
    }

    #[test]
    fn ultracode_is_not_ours_where_claude_keeps_it() {
        let own = claude_own();
        assert_eq!(find_with("ultracode this", &own), None);
        assert_eq!(find_with("ultra code this", &own), None);
        assert_eq!(
            find_with("use a swarm", &own).map(|h| h.strength),
            Some(Strong)
        );
        assert_eq!(
            find_with("ultracode this", &Options::default())
                .as_ref()
                .map(|h| h.word.as_str()),
            Some("ultracode")
        );
    }

    #[test]
    fn hit_names_the_word_used() {
        let hit = |p: &str| find_with(p, &Options::default()).map(|h| h.word);
        assert_eq!(hit("start a swarm").as_deref(), Some("swarm"));
        assert_eq!(hit("ultra code it").as_deref(), Some("ultra code"));
        assert_eq!(hit("agentic way").as_deref(), Some("agentic way"));
    }

    #[test]
    fn explicit_native_requests_are_recognised() {
        assert!(wants_native(
            "swarm is fine but use Claude's own workflow here"
        ));
        assert!(wants_native("use the built-in workflow, not a swarm"));
        assert!(wants_native("USE CLAUDE\u{2019}S OWN WORKFLOW"));
        assert!(!wants_native("use a swarm"));
        assert!(!wants_native("what is `own workflow`?"));
    }

    #[test]
    fn huge_prompts_stay_fast_and_bounded() {
        let big = "word ".repeat(400_000);
        let started = std::time::Instant::now();
        assert_eq!(find(&big), None);
        let tail = format!("{big} swarm");
        assert_eq!(find(&tail), None, "text past the scan limit is not read");
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        let multibyte = "\u{e9}".repeat(SCAN_LIMIT);
        assert_eq!(find(&multibyte), None);
    }

    #[test]
    fn claude_setting_decides_who_owns_ultracode() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("cfg");
        std::fs::create_dir_all(&cfg).unwrap();
        assert!(claude_keeps_ultracode(&cfg, None), "no file: Claude's own");
        std::fs::write(
            cfg.join("settings.json"),
            r#"{"workflowKeywordTriggerEnabled":false}"#,
        )
        .unwrap();
        assert!(!claude_keeps_ultracode(&cfg, None));
        let project = dir.path().join("proj");
        std::fs::create_dir_all(project.join(".claude")).unwrap();
        std::fs::write(
            project.join(".claude/settings.local.json"),
            r#"{"workflowKeywordTriggerEnabled":true}"#,
        )
        .unwrap();
        assert!(
            claude_keeps_ultracode(&cfg, Some(&project)),
            "the project's own file wins"
        );
        std::fs::write(cfg.join("settings.json"), "{not json").unwrap();
        assert!(
            claude_keeps_ultracode(&cfg, None),
            "unreadable settings: Claude's own"
        );
    }

    #[test]
    fn asking_for_agents_or_parallel_work_is_a_request() {
        for strong in [
            "run subagents",
            "please run 3 sub-agents on this",
            "use sub agents for the review",
            "spawn agents for each file",
            "split it between parallel agents",
            "let the agents in parallel check every module",
        ] {
            assert_eq!(find(strong), Some(Strength::Strong), "{strong}");
        }
        for weak in [
            "parallelize this",
            "can you paralelize the work",
            "parallelise the review",
            "do all of it in parallel",
        ] {
            assert_eq!(find(weak), Some(Strength::Weak), "{weak}");
        }
        for none in [
            "don't run subagents",
            "do this without using any sub-agents",
            "never parallelize this",
            // One helper is the CLI's own business.
            "use a subagent to read the logs",
            "the subagents page is broken",
            "our support agents need a login",
            "use claude's subagents",
            "fix `parallelize` in pool.rs",
        ] {
            assert_eq!(find(none), None, "{none}");
        }
    }

    #[test]
    fn custom_keywords_add_strong_matches_and_switch_builtins_off() {
        let kw = Keywords::from_config(&SwarmKeywordsConfig {
            add: vec!["Fan Out".to_string(), "all hands".to_string()],
            off: vec![
                "swarm".to_string(),
                "run subagents".to_string(),
                "parallelize".to_string(),
            ],
        });
        let opts = Options {
            ultracode: true,
            keywords: kw,
        };
        assert_eq!(find_with("use a swarm here", &opts), None);
        assert_eq!(find_with("run subagents on this", &opts), None);
        assert_eq!(find_with("parallelize this", &opts), None);
        assert_eq!(
            find_with("ultracode this", &opts)
                .as_ref()
                .map(|h| h.strength),
            Some(Strength::Strong)
        );
        let fan = find_with("please fan out over the crates", &opts).unwrap();
        assert_eq!(
            (fan.strength, fan.word.as_str()),
            (Strength::Strong, "fan out")
        );
        assert_eq!(find_with("don't fan out on this", &opts), None);
        assert_eq!(find_with("fix `fan out` in runner.rs", &opts), None);
        assert_eq!(find_with("fan, out of time", &opts), None);
    }

    #[test]
    fn broken_or_missing_config_falls_back_to_builtin_keywords() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("config.yaml");
        let get_env =
            |k: &str| (k == crate::CONFIG_ENV).then(|| OsString::from(cfg_path.as_os_str()));
        // Missing file -> built-in keywords.
        assert_eq!(keywords_from_env(&get_env), Keywords::default());

        // Broken YAML that mentions keywords -> still built-in keywords (never half-loaded).
        std::fs::write(
            &cfg_path,
            "providers: {}\nswarm:\n  keywords:\n    off: [swarm]\n",
        )
        .unwrap();
        assert_eq!(keywords_from_env(&get_env), Keywords::default());

        // Valid config -> loads custom keywords.
        std::fs::write(
            &cfg_path,
            "providers: {claude: {}}\nmodels: {}\nlevels: {light: [], standard: [], frontier: []}\nkinds: {docs: light}\nswarm:\n  keywords:\n    add: [fan out]\n    off: [swarm]\n",
        )
        .unwrap();
        let loaded = keywords_from_env(&get_env);
        assert!(loaded.is_off("swarm"));
        let opts = Options {
            ultracode: true,
            keywords: loaded,
        };
        assert_eq!(find_with("use a swarm", &opts), None);
        assert_eq!(
            find_with("fan out across src", &opts).map(|h| h.strength),
            Some(Strength::Strong)
        );
    }

    #[test]
    fn a_new_word_that_is_off_says_nothing() {
        let off = |word: &str| Options {
            keywords: Keywords::from_config(&SwarmKeywordsConfig {
                off: vec![word.to_string()],
                ..SwarmKeywordsConfig::default()
            }),
            ..Options::default()
        };
        for (word, prompt) in [
            ("zerg it", "port the old tests, then zerg it"),
            ("zerg", "zerg this repo"),
            ("megacook", "mega cook this repo"),
            ("ultracook", "ultra-cook this repo"),
            ("ultraswarm", "ultraswarm this repo"),
        ] {
            assert!(find(prompt).is_some(), "{prompt}");
            assert_eq!(find_with(prompt, &off(word)), None, "{prompt}");
        }
        assert_eq!(find("the zerg, it broke"), Some(Weak));
        assert_eq!(find("cook this repo"), None);
    }

    #[test]
    fn only_a_plain_request_is_a_go_ahead() {
        let clear = |p: &str| find_with(p, &Options::default()).is_some_and(|h| h.clear);
        for yes in [
            "start the swarm",
            "Use a swarm to review the auth code",
            "can you run a swarm on this repo?",
            "swarm: find every race condition in src/",
            "ok, please swarm this",
            "no, use a swarm",
            "ultracode this migration please",
            "fix all of it, ultracode",
            "review the diff with a swarm, then summarise",
            "please run 3 sub-agents on this",
            "spawn agents for each file",
            "launch 5 agents on the tests",
            "I want a swarm for this",
            "just swarm it",
            "Just swarm it!",
            "fix the login bug, just swarm it",
            "Review the parser. Just swarm it.",
            "just swarm it: review the parser",
            "fix the parser and swarm it hard",
            "can you just swarm it?",
            "swarm everything",
            "port the old tests, then zerg it",
            "zerg it",
            "megacook it",
            "fix the login bug, megacook",
            "ultracook this repo",
            "ok, ultraswarm it",
            "fix the login bug, mega-cook",
            "fix the login bug, mega cook",
            "fix the login bug, ultra-cook it",
            "ultra cook this repo",
            "ultra swarm this",
            "mega cook it",
        ] {
            assert!(clear(yes), "{yes}");
        }
        for no in [
            "I don't want to use a swarm, just fix it yourself",
            "I really do not think we should use a swarm",
            "this doesn't need a swarm",
            "we can't run a swarm here",
            "run the tests in parallel",
            "parallelize this",
            "stop the swarm",
            "please cancel that swarm",
            "what is the status of the swarm",
            "the last swarm failed",
            "our swarm cluster is slow",
            "use our swarm cluster",
            "launch agents keep restarting after login",
            "the plist for launch agents is wrong",
            "Use a swarm for this.\nNo, don't use a swarm.",
            "fix it with a swarm, don't touch the tests",
            "the swarm page needs a new title",
            "the tool needs to require what it works on (so swarm creation needs name of swarm + project id)",
            "swarm-name (task)",
            "so swarm creation is broken",
            "we need to explain what a swarm is",
            "use the name of the swarm as the title",
            "make the swarm popup nicer",
            "open swarmyard",
            "run swarmyard install",
            "start Swarmyard again",
            "don't just swarm it",
            "do not zerg it",
            "should I just swarm it?",
            "everybody says just swarm it these days",
            "I would like to join this just swarm it hype train",
            "can you research the hype behind \"just swarm it\" and add it as a motto",
            "put the just swarm it motto into the readme",
            "the zerg it clip is funny",
            "zerg this repo",
            "add the zerg units to the game",
            "what does megacook mean?",
            "do not ultracook it",
            "the build folder is broken, nuke it",
        ] {
            assert!(!clear(no), "{no}");
        }
        // In the middle of a long text the words may be somebody else's.
        let filler = "some text from a log that says nothing.\n".repeat(80);
        assert!(!clear(&format!("{filler}use a swarm\n{filler}")));
        assert!(clear(&format!("{filler}use a swarm")));
        assert!(clear(&format!("use a swarm on this:\n{filler}")));
    }
}
