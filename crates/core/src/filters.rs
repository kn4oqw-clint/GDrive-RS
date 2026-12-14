//! Per-job filter rules, rendering to an rclone `--filters-file`, parsing the
//! advanced editor's text back into rules, and an rclone-compatible matcher the
//! file watcher uses to ignore excluded paths.
//!
//! rclone evaluates filter lines top to bottom and the first match wins. Files are
//! matched by their path relative to the sync root; directories are matched with a
//! trailing `/`. A pattern starting with `/` is anchored at the root, otherwise it
//! may match any trailing run of path segments.

use regex::Regex;
use serde::{Deserialize, Serialize};

/// Whether the job syncs everything except the rules, or only what the rules include.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum FilterMode {
    /// Everything is synced except explicit `-` rules (the default).
    #[default]
    Exclude,
    /// Only `+` rules are synced; a final `- **` excludes everything else.
    Include,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Include,
    Exclude,
}

impl Action {
    pub fn prefix(self) -> char {
        match self {
            Action::Include => '+',
            Action::Exclude => '-',
        }
    }
}

/// What a rule targets. Paths are relative to the sync root, `/`-separated, with no
/// leading slash, and stored unescaped; escaping happens when rendering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum RuleTarget {
    /// One specific file.
    File(String),
    /// One specific folder and everything below it.
    Folder(String),
    /// A raw rclone glob pattern such as `*.tmp` or `**/node_modules/**`.
    Pattern(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilterRule {
    pub action: Action,
    pub target: RuleTarget,
}

impl FilterRule {
    pub fn exclude_file(path: &str) -> Self {
        Self {
            action: Action::Exclude,
            target: RuleTarget::File(normalize_rel(path)),
        }
    }
    pub fn exclude_folder(path: &str) -> Self {
        Self {
            action: Action::Exclude,
            target: RuleTarget::Folder(normalize_rel(path)),
        }
    }
    pub fn include_file(path: &str) -> Self {
        Self {
            action: Action::Include,
            target: RuleTarget::File(normalize_rel(path)),
        }
    }
    pub fn include_folder(path: &str) -> Self {
        Self {
            action: Action::Include,
            target: RuleTarget::Folder(normalize_rel(path)),
        }
    }
    pub fn pattern(action: Action, pattern: &str) -> Self {
        Self {
            action,
            target: RuleTarget::Pattern(pattern.trim().to_string()),
        }
    }

    /// The rclone glob this rule renders to (without the `+ `/`- ` prefix).
    pub fn glob(&self) -> String {
        match &self.target {
            RuleTarget::File(p) => format!("/{}", escape_glob(p)),
            RuleTarget::Folder(p) => format!("/{}/**", escape_glob(p)),
            RuleTarget::Pattern(p) => p.clone(),
        }
    }

    /// The full filter-file line, e.g. `- /Photos/raw/**`.
    pub fn line(&self) -> String {
        format!("{} {}", self.action.prefix(), self.glob())
    }

    /// Short human description for rule lists.
    pub fn describe(&self) -> String {
        let verb = match self.action {
            Action::Include => "Include",
            Action::Exclude => "Exclude",
        };
        match &self.target {
            RuleTarget::File(p) => format!("{verb} file /{p}"),
            RuleTarget::Folder(p) => format!("{verb} folder /{p}/"),
            RuleTarget::Pattern(p) => format!("{verb} pattern {p}"),
        }
    }
}

fn normalize_rel(path: &str) -> String {
    path.trim().trim_matches('/').to_string()
}

const GLOB_SPECIAL: &[char] = &['\\', '*', '?', '[', ']', '{', '}'];

/// Escape a literal path so rclone treats every character literally.
pub fn escape_glob(literal: &str) -> String {
    let mut out = String::with_capacity(literal.len());
    for c in literal.chars() {
        if GLOB_SPECIAL.contains(&c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Undo [`escape_glob`]. Returns `None` if the text contains an unescaped glob character.
fn unescape_literal(glob: &str) -> Option<String> {
    let mut out = String::with_capacity(glob.len());
    let mut chars = glob.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => out.push(chars.next()?),
            c if GLOB_SPECIAL.contains(&c) => return None,
            c => out.push(c),
        }
    }
    Some(out)
}

/// Render the complete filter file for a job.
///
/// The check file used by `--check-access` is always included first so no rule can
/// hide it; hiding it would make every run fail the access check.
pub fn render_filter_file(
    job_id: &str,
    mode: FilterMode,
    rules: &[FilterRule],
    check_filename: &str,
) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "# rclone filter file for job \"{job_id}\"\n\
         # Generated by rclone-gdrive-manager. Edit rules in the app, not here:\n\
         # this file is rewritten on every change. First matching rule wins.\n\
         # Mode: {}\n",
        match mode {
            FilterMode::Exclude => "exclude (sync everything except the rules below)",
            FilterMode::Include => "include (sync only what the rules below include)",
        }
    ));
    out.push_str(&format!("+ /{}\n", escape_glob(check_filename)));
    for rule in rules {
        out.push_str(&rule.line());
        out.push('\n');
    }
    if mode == FilterMode::Include {
        out.push_str("- **\n");
    }
    out
}

/// Render rules as the advanced editor's text (one `+`/`-` line per rule).
pub fn rules_to_text(rules: &[FilterRule]) -> String {
    rules.iter().map(|r| r.line() + "\n").collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    pub line: usize,
    pub message: String,
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "line {}: {}", self.line, self.message)
    }
}

/// Parse the advanced editor's text back into rules. Blank lines and `#` comments are
/// skipped. Anchored literal paths become File/Folder rules so they display nicely.
pub fn parse_rules_text(text: &str) -> Result<Vec<FilterRule>, ParseError> {
    let mut rules = Vec::new();
    for (idx, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let err = |message: &str| ParseError {
            line: idx + 1,
            message: message.to_string(),
        };
        let (action, rest) = match line.chars().next() {
            Some('+') => (Action::Include, &line[1..]),
            Some('-') => (Action::Exclude, &line[1..]),
            _ => {
                return Err(err(
                    "each rule must start with '+ ' (include) or '- ' (exclude)",
                ))
            }
        };
        if !rest.starts_with(' ') {
            return Err(err("put a space after the '+' or '-'"));
        }
        let pattern = rest.trim();
        if pattern.is_empty() {
            return Err(err("missing pattern"));
        }
        if pattern == "!" {
            return Err(err("'!' (clear rules) is not supported here"));
        }
        if let Err(e) = glob_to_regex(pattern) {
            return Err(err(&format!("invalid pattern: {e}")));
        }
        rules.push(classify_pattern(action, pattern));
    }
    Ok(rules)
}

fn classify_pattern(action: Action, pattern: &str) -> FilterRule {
    if let Some(anchored) = pattern.strip_prefix('/') {
        if let Some(dir) = anchored.strip_suffix("/**") {
            if let Some(lit) = unescape_literal(dir).filter(|l| !l.is_empty()) {
                return FilterRule {
                    action,
                    target: RuleTarget::Folder(lit),
                };
            }
        } else if let Some(lit) =
            unescape_literal(anchored).filter(|l| !l.is_empty() && !l.ends_with('/'))
        {
            return FilterRule {
                action,
                target: RuleTarget::File(lit),
            };
        }
    }
    FilterRule::pattern(action, pattern)
}

/// Translate an rclone glob into an anchored regex, following rclone's
/// `globToRegexp`: `**` matches anything, `*` and `?` stop at `/`, `{a,b}` are
/// alternatives, `[...]` are character classes and `\x` escapes x.
pub fn glob_to_regex(glob: &str) -> Result<Regex, String> {
    let mut re = String::from("(?s)");
    let body = if let Some(stripped) = glob.strip_prefix('/') {
        re.push('^');
        stripped
    } else {
        re.push_str("(^|/)");
        glob
    };
    let chars: Vec<char> = body.chars().collect();
    let mut i = 0;
    let mut brace_depth = 0usize;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '\\' => {
                i += 1;
                let next = *chars.get(i).ok_or("pattern ends with a lone backslash")?;
                re.push_str(&regex::escape(&next.to_string()));
            }
            '*' if chars.get(i + 1) == Some(&'*') => {
                re.push_str(".*");
                i += 1;
            }
            '*' => re.push_str("[^/]*"),
            '?' => re.push_str("[^/]"),
            '[' => {
                let mut j = i + 1;
                let mut class = String::from("[");
                if chars.get(j) == Some(&'!') || chars.get(j) == Some(&'^') {
                    class.push('^');
                    j += 1;
                }
                let start = j;
                while j < chars.len() && (chars[j] != ']' || j == start) {
                    if chars[j] == '\\' {
                        class.push('\\');
                        j += 1;
                        if j >= chars.len() {
                            break;
                        }
                    }
                    class.push(chars[j]);
                    j += 1;
                }
                if j >= chars.len() {
                    return Err("unclosed '['".into());
                }
                class.push(']');
                re.push_str(&class);
                i = j;
            }
            '{' => {
                brace_depth += 1;
                re.push_str("(?:");
            }
            '}' if brace_depth > 0 => {
                brace_depth -= 1;
                re.push(')');
            }
            ',' if brace_depth > 0 => re.push('|'),
            '}' => return Err("unmatched '}'".into()),
            c => re.push_str(&regex::escape(&c.to_string())),
        }
        i += 1;
    }
    if brace_depth > 0 {
        return Err("unclosed '{'".into());
    }
    re.push('$');
    Regex::new(&re).map_err(|e| e.to_string())
}

struct CompiledRule {
    include: bool,
    regex: Regex,
    dir_only: bool,
    /// The trailing `- **` of include mode. Not applied to ancestor directories,
    /// because rclone descends into a directory when an include could match inside it.
    catch_all: bool,
}

/// The folder globs leading to an include glob, deepest first: `/A/B/**` gives
/// `/A/B/` and `/A/`. Parts containing `**` are skipped (they match any folder).
fn parent_dir_globs(glob: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut g = glob;
    while let Some(i) = g.rfind('/') {
        g = &g[..i];
        if g.is_empty() {
            break;
        }
        if !g.contains("**") {
            out.push(format!("{g}/"));
        }
    }
    out
}

/// Decides whether a relative path is excluded by a job's filter rules.
pub struct FilterMatcher {
    rules: Vec<CompiledRule>,
}

impl FilterMatcher {
    pub fn new(mode: FilterMode, rules: &[FilterRule], check_filename: &str) -> Self {
        let mut compiled = Vec::new();
        let mut push = |include: bool, glob: &str, catch_all: bool| {
            if let Ok(regex) = glob_to_regex(glob) {
                compiled.push(CompiledRule {
                    include,
                    regex,
                    dir_only: glob.ends_with('/'),
                    catch_all,
                });
            }
        };
        push(true, &format!("/{}", escape_glob(check_filename)), false);
        for r in rules {
            let glob = r.glob();
            if r.action == Action::Include {
                // Like rclone's addDirGlobs: an include also includes the folders
                // leading to it, so rclone descends into an otherwise excluded parent.
                for dir in parent_dir_globs(&glob) {
                    push(true, &dir, false);
                }
            }
            push(r.action == Action::Include, &glob, false);
        }
        if mode == FilterMode::Include {
            push(false, "**", true);
        }
        Self { rules: compiled }
    }

    fn first_match(&self, candidate: &str, is_dir: bool, skip_catch_all: bool) -> Option<bool> {
        for r in &self.rules {
            if (r.catch_all && skip_catch_all) || (r.dir_only && !is_dir) {
                continue;
            }
            if r.regex.is_match(candidate) {
                return Some(r.include);
            }
        }
        None
    }

    /// `rel` is relative to the sync root, `/`-separated, without a leading slash.
    pub fn is_excluded(&self, rel: &str, is_dir: bool) -> bool {
        let rel = rel.trim_matches('/');
        if rel.is_empty() {
            return false;
        }
        // An excluded ancestor directory hides everything below it.
        let parts: Vec<&str> = rel.split('/').collect();
        for depth in 1..parts.len() {
            let dir = format!("{}/", parts[..depth].join("/"));
            if self.first_match(&dir, true, true) == Some(false) {
                return true;
            }
        }
        let candidate = if is_dir {
            format!("{rel}/")
        } else {
            rel.to_string()
        };
        self.first_match(&candidate, is_dir, is_dir) == Some(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_exclude_mode_with_check_file_first() {
        let rules = vec![
            FilterRule::exclude_file("Docs/secret.txt"),
            FilterRule::exclude_folder("Photos/raw"),
            FilterRule::pattern(Action::Exclude, "*.tmp"),
        ];
        let text = render_filter_file("work", FilterMode::Exclude, &rules, "RCLONE_TEST");
        let lines: Vec<&str> = text.lines().filter(|l| !l.starts_with('#')).collect();
        assert_eq!(
            lines,
            vec![
                "+ /RCLONE_TEST",
                "- /Docs/secret.txt",
                "- /Photos/raw/**",
                "- *.tmp"
            ]
        );
    }

    #[test]
    fn include_mode_appends_catch_all() {
        let rules = vec![FilterRule::include_folder("Projects")];
        let text = render_filter_file("j", FilterMode::Include, &rules, "RCLONE_TEST");
        assert!(text.trim_end().ends_with("+ /Projects/**\n- **"));
    }

    #[test]
    fn escapes_glob_characters_in_literal_paths() {
        let r = FilterRule::exclude_file("Weird [draft] {v2}*?.txt");
        assert_eq!(r.line(), r"- /Weird \[draft\] \{v2\}\*\?.txt");
        let parsed = parse_rules_text(&r.line()).unwrap();
        assert_eq!(parsed, vec![r]);
    }

    #[test]
    fn text_roundtrip_classifies_paths_and_patterns() {
        let text =
            "# comment\n- /a/b.txt\n\n- /dir/sub/**\n+ /keep/**\n- **/node_modules/**\n- *.tmp\n";
        let rules = parse_rules_text(text).unwrap();
        assert_eq!(rules[0], FilterRule::exclude_file("a/b.txt"));
        assert_eq!(rules[1], FilterRule::exclude_folder("dir/sub"));
        assert_eq!(rules[2], FilterRule::include_folder("keep"));
        assert_eq!(
            rules[3],
            FilterRule::pattern(Action::Exclude, "**/node_modules/**")
        );
        assert_eq!(rules[4], FilterRule::pattern(Action::Exclude, "*.tmp"));
        assert_eq!(parse_rules_text(&rules_to_text(&rules)).unwrap(), rules);
    }

    #[test]
    fn parse_errors_name_the_line() {
        let e = parse_rules_text("- ok\nbad line").unwrap_err();
        assert_eq!(e.line, 2);
        assert!(parse_rules_text("-nospace").is_err());
        assert!(parse_rules_text("- [unclosed").is_err());
        assert!(parse_rules_text("- {a,b").is_err());
    }

    #[test]
    fn matcher_handles_files_folders_and_patterns() {
        let rules = vec![
            FilterRule::exclude_file("Docs/secret.txt"),
            FilterRule::exclude_folder("Photos/raw"),
            FilterRule::pattern(Action::Exclude, "*.tmp"),
            FilterRule::pattern(Action::Exclude, "**/node_modules/**"),
            FilterRule::pattern(Action::Exclude, "*.{bak,swp}"),
        ];
        let m = FilterMatcher::new(FilterMode::Exclude, &rules, "RCLONE_TEST");
        assert!(m.is_excluded("Docs/secret.txt", false));
        assert!(!m.is_excluded("Docs/secret.txt.old", false));
        assert!(
            !m.is_excluded("Other/Docs/secret.txt", false),
            "anchored rule must not match deeper"
        );
        assert!(m.is_excluded("Photos/raw", true));
        assert!(m.is_excluded("Photos/raw/2024/img.cr2", false));
        assert!(!m.is_excluded("Photos/rawness.jpg", false));
        assert!(m.is_excluded("a/b/c.tmp", false));
        assert!(m.is_excluded("x.tmp", false));
        assert!(m.is_excluded("web/node_modules/react/index.js", false));
        assert!(m.is_excluded("notes.swp", false));
        assert!(!m.is_excluded("notes.txt", false));
        assert!(!m.is_excluded("RCLONE_TEST", false));
    }

    #[test]
    fn matcher_include_mode() {
        let rules = vec![
            FilterRule::include_folder("Projects"),
            FilterRule::include_file("todo.md"),
        ];
        let m = FilterMatcher::new(FilterMode::Include, &rules, "RCLONE_TEST");
        assert!(!m.is_excluded("Projects/a/b.rs", false));
        assert!(!m.is_excluded("Projects", true));
        assert!(!m.is_excluded("todo.md", false));
        assert!(!m.is_excluded("RCLONE_TEST", false));
        assert!(m.is_excluded("Music/song.mp3", false));
        assert!(m.is_excluded("other.md", false));
    }

    #[test]
    fn matcher_follows_rclone_for_reincluded_children() {
        // Checked against rclone 1.60: the deeper include wins because it comes first
        // and implies its parent folders.
        let rules = vec![
            FilterRule::include_folder("Documents/Invoices"),
            FilterRule::exclude_folder("Documents"),
        ];
        let m = FilterMatcher::new(FilterMode::Exclude, &rules, "RCLONE_TEST");
        assert!(!m.is_excluded("Documents/Invoices/a.pdf", false));
        assert!(!m.is_excluded("Documents/Invoices", true));
        assert!(m.is_excluded("Documents/Drafts/b.txt", false));
        assert!(m.is_excluded("Documents/Drafts", true));
        assert!(m.is_excluded("Documents/x.txt", false));
        assert!(!m.is_excluded("Archive/c", false));
        assert_eq!(
            parent_dir_globs("/A/B/**"),
            vec!["/A/B/".to_string(), "/A/".to_string()]
        );
        assert!(parent_dir_globs("*.pdf").is_empty());
    }

    #[test]
    fn check_file_cannot_be_excluded() {
        let rules = vec![FilterRule::pattern(Action::Exclude, "*")];
        let m = FilterMatcher::new(FilterMode::Exclude, &rules, "RCLONE_TEST");
        assert!(!m.is_excluded("RCLONE_TEST", false));
        assert!(m.is_excluded("anything", false));
    }

    #[test]
    fn glob_regex_semantics() {
        let r = glob_to_regex("/a/*/c").unwrap();
        assert!(r.is_match("a/b/c"));
        assert!(!r.is_match("a/b/x/c"));
        let r = glob_to_regex("/a/**/c").unwrap();
        assert!(r.is_match("a/b/x/c"));
        let r = glob_to_regex("file?.[ch]").unwrap();
        assert!(r.is_match("src/file1.c"));
        assert!(!r.is_match("src/file12.c"));
        let r = glob_to_regex("dir/").unwrap();
        assert!(r.is_match("x/dir/"));
    }
}
