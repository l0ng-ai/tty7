use std::borrow::Cow;
use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::core::shell_quote::{Quoting, unquote_word};

use super::signature::{self, Arg, CmdNode, Signature};

struct WordCand {
    text: String,
    kind: CandidateKind,
    description: Option<String>,
    icon: Option<String>,
}

impl WordCand {
    fn plain(text: String, kind: CandidateKind) -> Self {
        Self {
            text,
            kind,
            description: None,
            icon: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidateKind {
    Command,
    Dir,
    File,
    Flag,
    Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub text: String,
    pub kind: CandidateKind,
    pub start: usize,
    pub end: usize,
    pub description: Option<String>,
    pub icon: Option<String>,
}

impl Candidate {
    pub fn is_dir(&self) -> bool {
        matches!(self.kind, CandidateKind::Dir)
    }
}

#[derive(Debug)]
pub struct Completion {
    pub candidates: Vec<Candidate>,
    pub pending: Vec<PendingGenerator>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingGenerator {
    pub script: String,
}

const BUILTINS: &[&str] = &[
    "cd", "echo", "exit", "export", "pwd", "alias", "unalias", "source", "set", "unset", "history",
    "jobs", "fg", "bg", "kill", "which", "type", "read", "local", "return", "eval", "exec", "test",
    "true", "false", "printf", "let", "declare", "typeset", "shift", "trap", "wait", "umask",
];

const MAX_CANDIDATES: usize = 400;

const DIR_ONLY_COMMANDS: &[&str] = &["cd", "pushd", "popd", "rmdir"];

/// Where the pipeline segment holding the cursor begins. `foo | bar baz` is two
/// segments, and each one starts a fresh command position.
///
/// Quoting counts: in `git commit -m "fix bug; retry ` the `;` is part of the
/// message, not a new command, and treating it as one turned the file
/// completion the next word wants into a list of every binary on PATH.
fn segment_start(prefix: &str) -> usize {
    let mut start = 0;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (i, c) in prefix.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match (quote, c) {
            // A backslash escapes the next character everywhere but inside
            // single quotes, where the shell takes it literally.
            (None, '\\') | (Some('"'), '\\') => escaped = true,
            (None, '\'' | '"') => quote = Some(c),
            (Some(q), _) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '|' | '&' | ';' | '\n' | '(') => start = i + c.len_utf8(),
            (None, _) => {}
        }
    }
    start
}

/// True when the word being completed is the first word of its segment, so it
/// names a command rather than an argument. `ls | gre` completes `grep`, not
/// files called `gre*` — every shell does it this way.
fn at_command_position(chars: &[char], word_start: usize) -> bool {
    let prefix: String = chars[..word_start].iter().collect();
    prefix[segment_start(&prefix)..]
        .chars()
        .all(char::is_whitespace)
}

fn current_command(chars: &[char], word_start: usize) -> Option<String> {
    let prefix: String = chars[..word_start].iter().collect();
    let seg_start = segment_start(&prefix);
    let cmd = prefix[seg_start..].split_whitespace().next()?;
    let base = cmd
        .rfind(std::path::is_separator)
        .map(|i| &cmd[i + 1..])
        .unwrap_or(cmd);
    (!base.is_empty()).then(|| base.to_string())
}

/// `shell` is the pane's shell binary, which decides how the word under the
/// cursor is quoted — above all whether a backslash in it is an escape
/// character or a path separator. Get it wrong on Windows and every native
/// path loses its separators before the lookup, so no directory ever resolves.
pub fn complete(
    line: &str,
    cursor: usize,
    cwd: Option<&Path>,
    shell: Option<&str>,
) -> Option<Completion> {
    complete_inner(
        line,
        cursor,
        cwd,
        cwd.is_some(),
        shell,
        crate::core::shell_quote::quoting_for(shell),
    )
}

/// Completion for a pane whose filesystem this process can only reach through
/// a translated Windows path — a WSL pane's `\\wsl$` share. Paths complete
/// against `cwd` exactly like a local pane's, but everything that would
/// consult *this machine* instead of the share stays off: the command
/// position offers no PATH binaries (this process's PATH names the wrong
/// machine's commands) and generator scripts do not run (they would launch
/// Windows tools against a Linux checkout).
pub fn complete_foreign(line: &str, cursor: usize, cwd: &Path) -> Option<Completion> {
    // A WSL pane runs a Linux shell over Linux paths, so a backslash is an
    // escape there whatever this machine happens to be.
    complete_inner(line, cursor, Some(cwd), false, None, Quoting::Posix)
}

fn complete_inner(
    line: &str,
    cursor: usize,
    cwd: Option<&Path>,
    this_machine: bool,
    shell: Option<&str>,
    quoting: Quoting,
) -> Option<Completion> {
    let chars: Vec<char> = line.chars().collect();
    let cursor = cursor.min(chars.len());
    let word_start = shell_word_start(&chars, cursor);
    let word: String = chars[word_start..cursor].iter().collect();

    let is_command = at_command_position(&chars, word_start);
    let (word_cands, pending) = if is_command && !word.contains('/') {
        (complete_command(&word, this_machine, shell), Vec::new())
    } else {
        match complete_signature(&chars, word_start, &word, cwd, this_machine, quoting) {
            Some(sig) => (sig.cands, sig.pending),
            None => match cwd {
                None => (Vec::new(), Vec::new()),
                // `~` is the *shell's* home; on a foreign pane resolve_dir
                // would expand it to this machine's, so leave the word to the
                // shell instead of listing the wrong home.
                Some(_) if !this_machine && word.starts_with('~') => (Vec::new(), Vec::new()),
                Some(cwd) => {
                    let filter = if current_command(&chars, word_start)
                        .is_some_and(|c| DIR_ONLY_COMMANDS.contains(&c.as_str()))
                    {
                        PathFilter::DirsOnly
                    } else {
                        PathFilter::All
                    };
                    let home = if this_machine {
                        HomeExpansion::Local
                    } else {
                        HomeExpansion::Disabled
                    };
                    (complete_path(&word, cwd, filter, home, quoting), Vec::new())
                }
            },
        }
    };
    let candidates: Vec<Candidate> = word_cands
        .into_iter()
        .take(MAX_CANDIDATES)
        .map(|wc| Candidate {
            text: wc.text,
            kind: wc.kind,
            start: word_start,
            end: cursor,
            description: wc.description,
            icon: wc.icon,
        })
        .collect();
    if candidates.is_empty() && pending.is_empty() {
        None
    } else {
        Some(Completion {
            candidates,
            pending,
        })
    }
}

/// Finds the start of the shell word at `cursor`.
///
/// A space only ends the word when the shell would treat it as a separator, so
/// this has to track quoting: a path candidate goes in as `'My Documents'/`,
/// and a user who typed `My\ Documents` by hand means the same thing. The scan
/// runs forward, the same way [`segment_start`] does, because the word under
/// the cursor is usually still being typed and its closing quote does not
/// exist yet — there is nothing for a backward scan to match against.
fn shell_word_start(chars: &[char], cursor: usize) -> usize {
    let end = cursor.min(chars.len());
    let mut start = 0;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (i, &c) in chars[..end].iter().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        match (quote, c) {
            // As in `segment_start`: a backslash escapes the next character
            // everywhere but inside single quotes. A Windows path's separators
            // survive this — the character after one is never a quote or a
            // space, so swallowing it changes nothing.
            (None, '\\') | (Some('"'), '\\') => escaped = true,
            (None, '\'' | '"') => quote = Some(c),
            (Some(q), _) if c == q => quote = None,
            (Some(_), _) => {}
            (None, c) if c.is_whitespace() => start = i + 1,
            (None, _) => {}
        }
    }
    start
}

fn shell_commands_filename(shell: Option<&str>) -> Option<&'static str> {
    let fallback;
    let program = match shell.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => s,
        None => {
            fallback = crate::core::shells::login_shell();
            fallback.as_str()
        }
    };
    let base = program.rsplit(['/', '\\']).next().unwrap_or(program);
    let base = match base
        .len()
        .checked_sub(4)
        .and_then(|cut| base.get(..cut).zip(base.get(cut..)))
    {
        Some((head, tail)) if tail.eq_ignore_ascii_case(".exe") => head,
        _ => base,
    };
    if base.eq_ignore_ascii_case("zsh") {
        Some("shell-commands-zsh")
    } else if base.eq_ignore_ascii_case("bash") {
        Some("shell-commands-bash")
    } else {
        None
    }
}

const MAX_SHELL_COMMANDS_BYTES: usize = 256 * 1024;

fn read_shell_commands_from(path: &Path, word: &str, set: &mut BTreeSet<String>) {
    let Ok(file) = std::fs::File::open(path) else {
        return;
    };
    let mut buf = Vec::new();
    if std::io::Read::take(file, (MAX_SHELL_COMMANDS_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .is_err()
    {
        return;
    }
    if buf.len() > MAX_SHELL_COMMANDS_BYTES {
        match buf[..MAX_SHELL_COMMANDS_BYTES]
            .iter()
            .rposition(|&b| b == b'\n')
        {
            Some(nl) => buf.truncate(nl),
            None => return,
        }
    }
    let Ok(contents) = std::str::from_utf8(&buf) else {
        return;
    };
    for line in contents.lines() {
        if set.len() >= MAX_CANDIDATES {
            break;
        }
        let name = line.trim();
        if name.is_empty() || name.starts_with('_') || name.chars().any(char::is_whitespace) {
            continue;
        }
        if name.starts_with(word) {
            set.insert(name.to_string());
        }
    }
}

fn complete_command(word: &str, local: bool, shell: Option<&str>) -> Vec<WordCand> {
    if word.is_empty() {
        return Vec::new();
    }
    let mut set = BTreeSet::new();
    for b in BUILTINS {
        if b.starts_with(word) {
            set.insert((*b).to_string());
        }
    }
    if local
        && let Some(path) =
            shell_commands_filename(shell).and_then(crate::core::config::config_path)
    {
        read_shell_commands_from(&path, word, &mut set);
    }
    if let Some(path) = std::env::var_os("PATH").filter(|_| local) {
        for dir in std::env::split_paths(&path) {
            if set.len() >= MAX_CANDIDATES {
                break;
            }
            let Ok(rd) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in rd.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with(word) {
                    set.insert(name);
                    if set.len() >= MAX_CANDIDATES {
                        break;
                    }
                }
            }
        }
    }
    let mut out: Vec<String> = set.into_iter().take(MAX_CANDIDATES).collect();
    sort_by_closeness(&mut out);
    out.into_iter()
        .map(|t| WordCand::plain(t, CandidateKind::Command))
        .collect()
}

fn sort_by_closeness(items: &mut [String]) {
    items.sort_by(|a, b| {
        a.chars()
            .count()
            .cmp(&b.chars().count())
            .then_with(|| a.cmp(b))
    });
}

fn sort_candidates_by_closeness(cands: &mut [Candidate]) {
    cands.sort_by(|a, b| {
        a.text
            .chars()
            .count()
            .cmp(&b.text.chars().count())
            .then_with(|| a.text.cmp(&b.text))
    });
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemotePathRequest {
    pub dir: String,
    pub prefix: String,
    pub dir_part: String,
    pub word_start: usize,
    pub cursor: usize,
    pub dirs_only: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteEntry {
    pub name: String,
    pub is_dir: bool,
}

pub fn remote_path_request(
    line: &str,
    cursor: usize,
    remote_cwd: &str,
) -> Option<RemotePathRequest> {
    if !remote_cwd.starts_with('/') {
        return None;
    }
    let chars: Vec<char> = line.chars().collect();
    let cursor = cursor.min(chars.len());
    let word_start = shell_word_start(&chars, cursor);
    let word: String = chars[word_start..cursor].iter().collect();

    let is_command = at_command_position(&chars, word_start);
    if is_command && !word.contains('/') {
        return None;
    }
    if word.starts_with('~') {
        return None;
    }

    // The far end of a remote pane is always POSIX — a backslash there is an
    // escape, never a separator.
    let word = unquote_word(&word, Quoting::Posix);
    let (dir_part, prefix) = match word.rfind('/') {
        Some(i) => (&word[..=i], &word[i + 1..]),
        None => ("", word.as_str()),
    };
    let dir = if dir_part.starts_with('/') {
        dir_part.to_string()
    } else if dir_part.is_empty() {
        remote_cwd.to_string()
    } else {
        format!("{}/{dir_part}", remote_cwd.trim_end_matches('/'))
    };

    Some(RemotePathRequest {
        dir,
        prefix: prefix.to_string(),
        dir_part: dir_part.to_string(),
        word_start,
        cursor,
        dirs_only: current_command(&chars, word_start)
            .is_some_and(|c| DIR_ONLY_COMMANDS.contains(&c.as_str())),
    })
}

fn starts_with_ignore_case(text: &str, prefix: &str) -> bool {
    let mut t = text.chars().flat_map(char::to_lowercase);
    let mut p = prefix.chars().flat_map(char::to_lowercase);
    loop {
        match (p.next(), t.next()) {
            (None, _) => return true,
            (Some(_), None) => return false,
            (Some(pc), Some(tc)) if pc == tc => {}
            (Some(_), Some(_)) => return false,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PathFilter {
    All,
    DirsOnly,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HomeExpansion {
    Local,
    Disabled,
}

struct PathMatchSpec<'a> {
    dir_part: &'a str,
    prefix: &'a str,
    filter: PathFilter,
}

fn collect_path_matches<T>(
    entries: impl IntoIterator<Item = T>,
    spec: &PathMatchSpec<'_>,
    mut entry_name: impl FnMut(&T) -> Cow<'_, str>,
    mut entry_is_dir: impl FnMut(&T) -> bool,
) -> Vec<(String, CandidateKind)> {
    let mut exact: Vec<(String, CandidateKind)> = Vec::new();
    let mut folded: Vec<(String, CandidateKind)> = Vec::new();
    for entry in entries {
        let name = entry_name(&entry);
        if name == "." || name == ".." {
            continue;
        }
        if name.starts_with('.') && !spec.prefix.starts_with('.') {
            continue;
        }
        let is_exact = name.starts_with(spec.prefix);
        let is_folded = !is_exact
            && exact.is_empty()
            && !spec.prefix.is_empty()
            && folded.len() < MAX_CANDIDATES
            && starts_with_ignore_case(&name, spec.prefix);
        if !is_exact && !is_folded {
            continue;
        }
        let is_dir = entry_is_dir(&entry);
        if spec.filter == PathFilter::DirsOnly && !is_dir {
            continue;
        }
        let kind = if is_dir {
            CandidateKind::Dir
        } else {
            CandidateKind::File
        };
        let text = format!("{}{name}", spec.dir_part);
        if is_exact {
            exact.push((text, kind));
            if exact.len() >= MAX_CANDIDATES {
                break;
            }
        } else {
            folded.push((text, kind));
        }
    }
    let mut out = if !exact.is_empty() { exact } else { folded };
    if spec.prefix == ".." && out.len() < MAX_CANDIDATES {
        let parent = format!("{}..", spec.dir_part);
        if !out.iter().any(|(text, _)| text == &parent) {
            out.push((parent, CandidateKind::Dir));
        }
    }
    out.sort_by(|a, b| {
        a.0.chars()
            .count()
            .cmp(&b.0.chars().count())
            .then_with(|| a.0.cmp(&b.0))
    });
    out
}

/// Builds path completion candidates from a remote directory listing.
///
/// Exact-case prefix matches take precedence; if none pass the directory filter,
/// non-empty prefixes fall back to case-insensitive matches. A successful
/// listing has a parent candidate even when the directory itself is empty.
pub fn remote_path_candidates(req: &RemotePathRequest, entries: &[RemoteEntry]) -> Vec<Candidate> {
    let spec = PathMatchSpec {
        dir_part: &req.dir_part,
        prefix: &req.prefix,
        filter: if req.dirs_only {
            PathFilter::DirsOnly
        } else {
            PathFilter::All
        },
    };
    collect_path_matches(
        entries,
        &spec,
        |entry| Cow::Borrowed(entry.name.as_str()),
        |entry| entry.is_dir,
    )
    .into_iter()
    .map(|(text, kind)| Candidate {
        text,
        kind,
        start: req.word_start,
        end: req.cursor,
        description: None,
        icon: None,
    })
    .collect()
}

fn complete_path(
    word: &str,
    cwd: &Path,
    filter: PathFilter,
    home: HomeExpansion,
    quoting: Quoting,
) -> Vec<WordCand> {
    if home == HomeExpansion::Local && word == "~" && home_dir().is_some() {
        return vec![WordCand::plain("~".to_string(), CandidateKind::Dir)];
    }
    // Candidates are emitted unquoted and quoted at insertion time. Undo the
    // corresponding quoting for lookup, so a second Tab after inserting
    // `'My Documents'/` still enters the real directory.
    let expand_home = home == HomeExpansion::Local && word.starts_with('~');
    let word = unquote_word(word, quoting);
    // Unquoting may reveal a tilde even when the raw word starts with
    // a quote or escape. Never resolve that against the local home.
    if !expand_home && word.starts_with("~/") {
        return Vec::new();
    }
    let (dir_part, prefix) = match word.rfind(std::path::is_separator) {
        Some(i) => (&word[..=i], &word[i + 1..]),
        None => ("", word.as_str()),
    };
    let base = resolve_dir(dir_part, cwd);

    let Ok(rd) = std::fs::read_dir(&base) else {
        return Vec::new();
    };
    let spec = PathMatchSpec {
        dir_part,
        prefix,
        filter,
    };
    collect_path_matches(
        rd.flatten(),
        &spec,
        |entry| Cow::Owned(entry.file_name().to_string_lossy().into_owned()),
        |entry| {
            entry
                .file_type()
                .is_ok_and(|t| t.is_dir() || (t.is_symlink() && entry.path().is_dir()))
        },
    )
    .into_iter()
    .map(|(text, kind)| WordCand::plain(text, kind))
    .collect()
}

struct SigResult {
    cands: Vec<WordCand>,
    pending: Vec<PendingGenerator>,
}

fn complete_signature(
    chars: &[char],
    word_start: usize,
    word: &str,
    cwd: Option<&Path>,
    this_machine: bool,
    quoting: Quoting,
) -> Option<SigResult> {
    let prefix: String = chars[..word_start].iter().collect();
    let tokens: Vec<&str> = prefix[segment_start(&prefix)..]
        .split_whitespace()
        .collect();
    let cmd = tokens.first()?;
    let sig = signature::signature(cmd)?;

    let (node, pending_value) = walk_signature(&sig, &tokens[1..]);

    if word.starts_with('-') {
        let mut out = Vec::new();
        for opt in node.options() {
            if opt.hidden {
                continue;
            }
            for name in &opt.names {
                if name.starts_with(word) {
                    out.push(WordCand {
                        text: name.clone(),
                        kind: CandidateKind::Flag,
                        description: opt.description.clone(),
                        icon: opt.icon.clone(),
                    });
                }
            }
        }
        return Some(SigResult {
            cands: finish(out),
            pending: Vec::new(),
        });
    }

    if let Some(arg) = pending_value {
        let mut out = Vec::new();
        push_arg_suggestions(&mut out, arg, word);
        if let Some(cwd) = cwd
            && arg.wants_paths()
            && (this_machine || !word.starts_with('~'))
        {
            let filter = if arg.wants_dirs_only() {
                PathFilter::DirsOnly
            } else {
                PathFilter::All
            };
            let home = if this_machine {
                HomeExpansion::Local
            } else {
                HomeExpansion::Disabled
            };
            out.extend(complete_path(word, cwd, filter, home, quoting));
        }
        let pending = if this_machine && cwd.is_some() {
            collect_generators(arg)
        } else {
            Vec::new()
        };
        if out.is_empty() && pending.is_empty() && arg.suggestions.is_empty() {
            return None;
        }
        return Some(SigResult {
            cands: out,
            pending,
        });
    }

    let mut out = Vec::new();
    for sub in node.subcommands() {
        if sub.hidden {
            continue;
        }
        for name in &sub.names {
            if name.starts_with(word) {
                out.push(WordCand {
                    text: name.clone(),
                    kind: CandidateKind::Value,
                    description: sub.description.clone(),
                    icon: sub.icon.clone(),
                });
            }
        }
    }
    let mut pending = Vec::new();
    let mut claims_slot = false;
    if let Some(arg) = node.args().first() {
        push_arg_suggestions(&mut out, arg, word);
        if let Some(cwd) = cwd
            && arg.wants_paths()
            && (this_machine || !word.starts_with('~'))
        {
            let filter = if arg.wants_dirs_only() {
                PathFilter::DirsOnly
            } else {
                PathFilter::All
            };
            let home = if this_machine {
                HomeExpansion::Local
            } else {
                HomeExpansion::Disabled
            };
            out.extend(complete_path(word, cwd, filter, home, quoting));
        }
        if this_machine && cwd.is_some() {
            pending = collect_generators(arg);
        }
        claims_slot = !arg.suggestions.is_empty() || !pending.is_empty();
    }
    if out.is_empty() && !claims_slot {
        None
    } else {
        Some(SigResult {
            cands: finish(out),
            pending,
        })
    }
}

fn collect_generators(arg: &Arg) -> Vec<PendingGenerator> {
    arg.generators
        .iter()
        .filter(|g| !g.script.is_empty())
        .map(|g| PendingGenerator {
            script: g.script.join(" "),
        })
        .collect()
}

fn walk_signature<'a>(sig: &'a Signature, rest: &[&str]) -> (&'a dyn CmdNode, Option<&'a Arg>) {
    let mut node: &dyn CmdNode = sig;
    let mut i = 0;
    while i < rest.len() {
        let tok = rest[i];
        if tok.starts_with('-') {
            if node.find_option(tok).is_some_and(|o| o.takes_arg()) && !tok.contains('=') {
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if let Some(sub) = node.find_subcommand(tok) {
            node = sub;
        }
        i += 1;
    }

    let pending = rest.last().and_then(|last| {
        (last.starts_with('-') && !last.contains('='))
            .then(|| node.find_option(last))
            .flatten()
            .filter(|o| o.takes_arg())
            .and_then(|o| o.args.first())
    });
    (node, pending)
}

fn push_arg_suggestions(out: &mut Vec<WordCand>, arg: &Arg, word: &str) {
    for sug in &arg.suggestions {
        for name in &sug.names {
            if name.starts_with(word) {
                out.push(WordCand {
                    text: name.clone(),
                    kind: CandidateKind::Value,
                    description: sug.description.clone(),
                    icon: sug.icon.clone(),
                });
            }
        }
    }
}

fn finish(mut out: Vec<WordCand>) -> Vec<WordCand> {
    out.sort_by(|a, b| {
        a.text
            .chars()
            .count()
            .cmp(&b.text.chars().count())
            .then_with(|| a.text.cmp(&b.text))
    });
    out.dedup_by(|a, b| a.text == b.text);
    out
}

fn resolve_dir(dir_part: &str, cwd: &Path) -> PathBuf {
    if dir_part.is_empty() {
        return cwd.to_path_buf();
    }
    if dir_part == "~" || dir_part == "~/" {
        if let Some(home) = home_dir() {
            return home;
        }
    }
    if let Some(rest) = dir_part.strip_prefix("~/") {
        if let Some(home) = home_dir() {
            return home.join(rest);
        }
    }
    let p = PathBuf::from(dir_part);
    if p.is_absolute() { p } else { cwd.join(p) }
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

pub(super) struct CompletionSession {
    pub(super) word_start: usize,
    pub(super) open_word: String,
    pub(super) all: Vec<Candidate>,
    pub(super) filtered: Vec<usize>,
    pub(super) index: Option<usize>,
    pub(super) pending_generators: usize,
}

pub(super) struct Replacement {
    pub(super) orig: String,
    pub(super) start: usize,
    pub(super) end: usize,
    pub(super) text: String,
}

impl Replacement {
    pub(super) fn apply(&self) -> (String, usize) {
        let mut chars: Vec<char> = self.orig.chars().collect();
        let start = self.start.min(chars.len());
        let end = self.end.min(chars.len()).max(start);
        let ins: Vec<char> = self.text.chars().collect();
        let new_cursor = start + ins.len();
        chars.splice(start..end, ins);
        (chars.into_iter().collect(), new_cursor)
    }
}

impl CompletionSession {
    pub(super) fn new(
        word_start: usize,
        open_word: String,
        all: Vec<Candidate>,
        pending_generators: usize,
    ) -> Self {
        let filtered = (0..all.len()).collect();
        Self {
            word_start,
            open_word,
            all,
            filtered,
            index: Some(0),
            pending_generators,
        }
    }

    pub(super) fn generator_answered(&mut self) {
        self.pending_generators = self.pending_generators.saturating_sub(1);
    }

    pub(super) fn is_spent(&self) -> bool {
        self.pending_generators == 0 && self.filtered.is_empty()
    }

    pub(super) fn selected(&self) -> Option<&Candidate> {
        self.index
            .and_then(|i| self.filtered.get(i))
            .map(|&i| &self.all[i])
    }

    pub(super) fn select(&mut self, forward: bool) {
        let n = self.filtered.len();
        if n == 0 {
            return;
        }
        self.index = Some(match self.index {
            None if forward => 0,
            None => n - 1,
            Some(i) if forward => (i + 1) % n,
            Some(i) => (i + n - 1) % n,
        });
    }

    fn matching_indices(&self, word: &str) -> Vec<usize> {
        let exact: Vec<_> = (0..self.all.len())
            .filter(|&i| self.all[i].text.starts_with(word))
            .collect();
        if !exact.is_empty() {
            return exact;
        }
        (0..self.all.len())
            .filter(|&i| {
                let c = &self.all[i];
                matches!(c.kind, CandidateKind::File | CandidateKind::Dir)
                    && starts_with_ignore_case(&c.text, word)
            })
            .collect()
    }

    pub(super) fn refilter(&mut self, word: &str) -> bool {
        if !starts_with_ignore_case(word, self.open_word.as_str()) {
            return false;
        }
        let selected_all = self.index.and_then(|i| self.filtered.get(i)).copied();
        self.filtered = self.matching_indices(word);
        if self.filtered.is_empty() {
            return false;
        }
        let kept = selected_all.and_then(|a| self.filtered.iter().position(|&i| i == a));
        self.index = Some(kept.unwrap_or(0));
        true
    }

    pub(super) fn merge(&mut self, new: Vec<Candidate>, live_word: &str) {
        let selected_text = self
            .index
            .and_then(|i| self.filtered.get(i))
            .map(|&i| self.all[i].text.clone());

        let mut seen: BTreeSet<String> = self.all.iter().map(|c| c.text.clone()).collect();
        let fresh: Vec<Candidate> = new
            .into_iter()
            .filter(|c| seen.insert(c.text.clone()))
            .collect();
        self.all.extend(fresh);
        sort_candidates_by_closeness(&mut self.all);

        self.filtered = self.matching_indices(live_word);
        self.index = if self.filtered.is_empty() {
            None
        } else {
            let kept = selected_text
                .and_then(|t| self.filtered.iter().position(|&i| self.all[i].text == t));
            Some(kept.unwrap_or(0))
        };
    }

    pub(super) fn common_prefix(&self) -> Option<String> {
        let mut texts = self.filtered.iter().map(|&i| self.all[i].text.as_str());
        let mut lcp: Vec<char> = texts.next()?.chars().collect();
        for t in texts {
            let shared = lcp
                .iter()
                .zip(t.chars())
                .take_while(|(a, b)| **a == *b)
                .count();
            lcp.truncate(shared);
            if lcp.is_empty() {
                break;
            }
        }
        Some(lcp.into_iter().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cand(text: &str, kind: CandidateKind, start: usize, end: usize) -> Candidate {
        Candidate {
            text: text.into(),
            kind,
            start,
            end,
            description: None,
            icon: None,
        }
    }

    fn texts(line: &str) -> Vec<String> {
        complete(
            line,
            line.chars().count(),
            Some(Path::new("/")),
            Some("zsh"),
        )
        .map(|c| c.candidates.into_iter().map(|c| c.text).collect())
        .unwrap_or_default()
    }

    #[test]
    fn the_word_after_a_pipe_completes_as_a_command() {
        // `ls |ech` — no space — stays a path lookup: `shell_word_start` only
        // breaks words on whitespace, so the word is `|ech`. Teaching it to
        // break on metacharacters too would have to respect quoting first, or
        // `grep "a|b"` would start completing `b"`.
        for line in ["ls | ech", "ls && ech", "ls; ech"] {
            let t = texts(line);
            assert!(
                t.iter().any(|s| s == "echo"),
                "{line} should reach commands: {t:?}"
            );
        }
    }

    #[test]
    fn an_argument_after_a_pipe_still_completes_as_a_path() {
        // Only the *first* word of the segment is a command position; every word
        // after it keeps the path fallback it always had. The cwd is a tree we
        // built rather than `/`, which holds nothing predictable on Windows.
        let dir = temp_tree("after-pipe", &[("etc", true)]);
        let c = complete("ls | grep et", 12, Some(&dir), Some("zsh")).unwrap();
        assert!(
            c.candidates
                .iter()
                .all(|c| c.kind != CandidateKind::Command),
            "path candidates, not commands: {:?}",
            c.candidates
        );
        assert!(c.candidates.iter().any(|c| c.text.starts_with("etc")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_command_position_never_asks_the_remote_for_a_listing() {
        // Each request is an SSH round trip; asking for `gre*` in the remote cwd
        // when the user is typing `grep` is both wrong and slow.
        assert!(remote_path_request("ls | gre", 8, "/home/me").is_none());
        assert!(remote_path_request("ls | grep /et", 13, "/home/me").is_some());
    }

    #[test]
    fn a_metacharacter_inside_quotes_does_not_start_a_new_command() {
        // `;` in a commit message is text. Reading it as a pipeline separator
        // put the next word in command position, so the menu filled with every
        // binary on PATH instead of the files the argument wants.
        let quoted = r#"git commit -m "fix bug; retry" ~/no"#;
        assert!(!at_command_position(
            &quoted.chars().collect::<Vec<_>>(),
            quoted.chars().count() - 4
        ));
        let unterminated = r#"git commit -m "fix bug; retry "#;
        let chars: Vec<char> = unterminated.chars().collect();
        assert!(!at_command_position(&chars, chars.len()));
        // An escaped one outside quotes is text too.
        let escaped = r"echo a\; ";
        let chars: Vec<char> = escaped.chars().collect();
        assert!(!at_command_position(&chars, chars.len()));
        // A real separator still starts a command.
        let piped = "ls | gre";
        assert!(at_command_position(&piped.chars().collect::<Vec<_>>(), 5));
        // …including the remote path request, which returns nothing there.
        assert!(
            remote_path_request(unterminated, unterminated.chars().count(), "/home/me").is_some()
        );
    }

    #[test]
    fn signature_offers_subcommands_after_command() {
        let t = texts("git ");
        assert!(t.iter().any(|s| s == "commit"), "git subcommands: {t:?}");
        assert!(t.iter().any(|s| s == "status"));
        let c = complete("git ", 4, Some(Path::new("/")), Some("zsh")).unwrap();
        let commit = c.candidates.iter().find(|c| c.text == "commit").unwrap();
        assert_eq!(commit.kind, CandidateKind::Value);
        assert!(commit.description.is_some());
    }

    #[test]
    fn signature_narrows_subcommands_by_prefix() {
        let t = texts("git comm");
        assert!(t.iter().any(|s| s == "commit"));
        assert!(t.iter().all(|s| s.starts_with("comm")), "only comm*: {t:?}");
    }

    #[test]
    fn signature_offers_flags_for_the_active_subcommand() {
        let c = complete("git commit --", 13, Some(Path::new("/")), Some("zsh")).unwrap();
        let msg = c.candidates.iter().find(|c| c.text == "--message").unwrap();
        assert_eq!(msg.kind, CandidateKind::Flag);
        assert_eq!(
            msg.description.as_deref(),
            Some("Use the given message as the commit message")
        );
    }

    #[test]
    fn signature_resolves_nested_subcommands() {
        let t = texts("docker compose ");
        assert!(
            t.iter().any(|s| s == "up"),
            "docker compose subcommands: {t:?}"
        );
    }

    #[test]
    fn generator_arg_pends_scripts_and_suppresses_path_fallback() {
        let dir = temp_tree("gen-checkout", &[("sentinel.txt", false), ("subdir", true)]);
        let line = "git checkout ";
        let c = complete(line, line.chars().count(), Some(dir.as_path()), Some("zsh"))
            .expect("generator slot is a completion");
        assert!(
            !c.pending.is_empty(),
            "the branch/tag generators ride along as pending scripts"
        );
        assert!(
            c.pending
                .iter()
                .any(|p| p.script.contains("branch") && p.script.starts_with("git ")),
            "one pending script is the joined git-branch listing: {:?}",
            c.pending
        );
        assert!(
            c.candidates
                .iter()
                .all(|cand| cand.text != "sentinel.txt" && cand.text != "subdir"),
            "no path fallback: {:?}",
            c.candidates
        );
    }

    #[test]
    fn generator_script_tokens_join_with_single_spaces() {
        let c = complete("git checkout ", 13, Some(Path::new("/")), Some("zsh")).unwrap();
        let branch = c
            .pending
            .iter()
            .find(|p| p.script.contains("branch"))
            .unwrap();
        assert_eq!(
            branch.script,
            "git --no-optional-locks branch -a --no-color --sort=-committerdate"
        );
    }

    #[test]
    fn merge_dedupes_resorts_and_refilters_to_live_word() {
        let mut s = CompletionSession::new(
            0,
            "f".into(),
            vec![cand("feature", CandidateKind::Value, 0, 1)],
            0,
        );
        let new = vec![
            cand("feature", CandidateKind::Value, 0, 1),
            cand("fix", CandidateKind::Value, 0, 1),
            cand("main", CandidateKind::Value, 0, 1),
        ];
        s.merge(new, "f");
        let texts: Vec<&str> = s.filtered.iter().map(|&i| s.all[i].text.as_str()).collect();
        assert_eq!(texts, vec!["fix", "feature"]);
        assert_eq!(s.selected().unwrap().text, "feature");
    }

    #[test]
    fn merge_preserves_a_surviving_highlight() {
        let mut s = CompletionSession::new(
            0,
            "b".into(),
            vec![
                cand("branch-a", CandidateKind::Value, 0, 1),
                cand("branch-b", CandidateKind::Value, 0, 1),
            ],
            0,
        );
        s.select(true);
        assert_eq!(s.selected().unwrap().text, "branch-b");
        s.merge(vec![cand("bugfix", CandidateKind::Value, 0, 1)], "b");
        assert_eq!(s.selected().unwrap().text, "branch-b");
    }

    #[test]
    fn dir_only_commands_complete_only_directories() {
        let dir = temp_tree("dironly", &[("target", true), ("tar.gz", false)]);
        let only_dirs = |line: &str| {
            complete(line, line.chars().count(), Some(dir.as_path()), Some("zsh"))
                .map(|c| c.candidates.into_iter().map(|c| c.text).collect::<Vec<_>>())
                .unwrap_or_default()
        };
        assert_eq!(only_dirs("cd tar"), vec!["target"]);
        assert_eq!(only_dirs("pushd tar"), vec!["target"]);
        assert_eq!(only_dirs("/bin/rmdir tar"), vec!["target"]);
        assert_eq!(only_dirs("foo | cd tar"), vec!["target"]);
        assert_eq!(only_dirs("cd "), vec!["target"]);
        let both = only_dirs("frobnicate tar");
        assert!(both.contains(&"tar.gz".to_string()), "{both:?}");
        assert!(both.contains(&"target".to_string()), "{both:?}");
    }

    #[test]
    fn unknown_command_falls_back_to_paths() {
        let dir = temp_tree("fallback", &[("readme.md", false)]);
        let c = complete(
            "frobnicate read",
            "frobnicate read".chars().count(),
            Some(dir.as_path()),
            Some("zsh"),
        )
        .unwrap();
        assert_eq!(c.candidates[0].text, "readme.md");
    }

    #[test]
    fn replacement_splices_over_the_char_range() {
        let (line, cursor) = Replacement {
            orig: "cd sr".into(),
            start: 3,
            end: 5,
            text: "src/".into(),
        }
        .apply();
        assert_eq!(line, "cd src/");
        assert_eq!(cursor, 7);
    }

    #[test]
    fn replacement_clamps_out_of_range_offsets_without_panicking() {
        let (line, cursor) = Replacement {
            orig: "ab".into(),
            start: 5,
            end: 9,
            text: "X".into(),
        }
        .apply();
        assert_eq!(line, "abX");
        assert_eq!(cursor, 3);
    }

    fn session(words: &[&str]) -> CompletionSession {
        let cands = words
            .iter()
            .map(|w| cand(w, CandidateKind::Command, 0, 1))
            .collect();
        CompletionSession::new(0, "a".into(), cands, 0)
    }

    #[test]
    fn select_moves_the_highlight_and_wraps_without_touching_candidates() {
        let mut s = session(&["aa", "ab", "ac"]);
        assert_eq!(s.index, Some(0));
        s.select(true);
        assert_eq!(s.index, Some(1));
        s.select(true);
        s.select(true);
        assert_eq!(s.index, Some(0));
        s.select(false);
        assert_eq!(s.index, Some(2));
        assert_eq!(s.selected().unwrap().text, "ac");
    }

    #[test]
    fn refilter_narrows_keeps_surviving_highlight_and_closes_when_stale() {
        let mut s = session(&["aa", "ab", "abc"]);
        s.select(true);
        assert!(s.refilter("ab"));
        assert_eq!(s.filtered.len(), 2);
        assert_eq!(s.selected().unwrap().text, "ab");
        assert!(!s.refilter(""));
        let mut s = session(&["aa", "ab"]);
        assert!(!s.refilter("az"));
    }

    #[test]
    fn refilter_falls_back_to_the_top_when_the_highlight_is_filtered_away() {
        let mut s = session(&["aa", "ab", "abc"]);
        assert_eq!(s.selected().unwrap().text, "aa");
        assert!(s.refilter("ab"));
        assert_eq!(s.selected().unwrap().text, "ab");
    }

    #[test]
    fn common_prefix_spans_the_filtered_candidates() {
        let mut s = session(&["apple.txt", "apply.sh", "apricot"]);
        assert_eq!(s.common_prefix().unwrap(), "ap");
        assert!(s.refilter("app"));
        assert_eq!(s.common_prefix().unwrap(), "appl");
    }

    fn temp_tree(tag: &str, entries: &[(&str, bool)]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tty7-comp-{}-{}", std::process::id(), tag));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for (name, is_dir) in entries {
            if *is_dir {
                std::fs::create_dir_all(dir.join(name)).unwrap();
            } else {
                let path = dir.join(name);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, b"").unwrap();
            }
        }
        dir
    }

    #[test]
    fn command_position_offers_builtins_with_word_range() {
        let c = complete("ech", 3, Some(Path::new("/")), Some("zsh")).unwrap();
        let echo = c.candidates.iter().find(|c| c.text == "echo").unwrap();
        assert_eq!(echo.kind, CandidateKind::Command);
        assert_eq!((echo.start, echo.end), (0, 3));
    }

    #[test]
    fn path_completion_matches_prefix_and_flags_dirs() {
        let dir = temp_tree(
            "paths",
            &[("apple.txt", false), ("apply.sh", false), ("assets", true)],
        );
        let line = "cat a";
        let c = complete(line, line.chars().count(), Some(dir.as_path()), Some("zsh")).unwrap();
        let names: Vec<&str> = c.candidates.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(names, vec!["assets", "apply.sh", "apple.txt"]);
        let assets = c.candidates.iter().find(|c| c.text == "assets").unwrap();
        assert!(assets.is_dir());
        assert_eq!((assets.start, assets.end), (4, 5));
    }

    #[test]
    fn completion_reenters_a_directory_inserted_with_an_escaped_space() {
        let dir = temp_tree("escaped-path", &[("My Documents/notes.txt", false)]);
        let line = r"cat My\ Documents/no";
        let c = complete(line, line.chars().count(), Some(dir.as_path()), Some("zsh")).unwrap();
        assert_eq!(c.candidates[0].text, "My Documents/notes.txt");
        assert_eq!(
            (c.candidates[0].start, c.candidates[0].end),
            (4, line.chars().count())
        );
    }

    #[test]
    fn path_completion_keeps_dir_prefix_in_candidate() {
        let dir = temp_tree("nested", &[("sub", true)]);
        std::fs::write(dir.join("sub/file.rs"), b"").unwrap();
        let line = "cat sub/f";
        let c = complete(line, line.chars().count(), Some(dir.as_path()), Some("zsh")).unwrap();
        assert_eq!(c.candidates[0].text, "sub/file.rs");
        assert_eq!(c.candidates[0].start, 4);
    }

    #[test]
    fn hidden_files_only_with_dot_prefix() {
        let dir = temp_tree("hidden", &[(".secret", false), ("visible", false)]);
        let c = complete("ls v", 4, Some(dir.as_path()), Some("zsh")).unwrap();
        assert!(c.candidates.iter().all(|c| !c.text.starts_with('.')));
        let c = complete("ls .", 4, Some(dir.as_path()), Some("zsh")).unwrap();
        assert!(c.candidates.iter().any(|c| c.text == ".secret"));
    }

    #[test]
    fn candidates_ordered_by_closeness_then_alpha() {
        let dir = temp_tree(
            "closeness",
            &[
                ("xy", false),
                ("xyz", false),
                ("xa", false),
                ("xyzzy", false),
            ],
        );
        let line = "cat x";
        let c = complete(line, line.chars().count(), Some(dir.as_path()), Some("zsh")).unwrap();
        let names: Vec<&str> = c.candidates.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(names, vec!["xa", "xy", "xyz", "xyzzy"]);
    }

    #[test]
    fn a_remote_pane_completes_commands_but_never_local_paths() {
        let dir = temp_tree("remote", &[("only-here.txt", false), ("subdir", true)]);

        let c = complete("cat only", 8, Some(dir.as_path()), Some("zsh"))
            .expect("local pane completes paths");
        assert!(c.candidates.iter().any(|c| c.text.starts_with("only-here")));

        assert!(complete("cat only", 8, None, Some("zsh")).is_none());
        assert!(complete("cat ", 4, None, Some("zsh")).is_none());

        let c = complete("ech", 3, None, Some("zsh")).expect("command completion needs no cwd");
        assert!(c.candidates.iter().any(|c| c.text == "echo"));
    }

    #[test]
    fn a_remote_pane_offers_builtins_but_never_this_machines_binaries() {
        let remote: Vec<String> = complete("l", 1, None, Some("zsh"))
            .map(|c| c.candidates.into_iter().map(|c| c.text).collect())
            .unwrap_or_default();
        assert!(
            remote.iter().all(|n| BUILTINS.contains(&n.as_str())),
            "a builtin is true on any POSIX shell, but a PATH scan reads *this* machine \
             and its names do not exist on the remote: {remote:?}"
        );

        #[cfg(unix)]
        {
            let local: Vec<String> = complete("l", 1, Some(Path::new("/")), Some("zsh"))
                .map(|c| c.candidates.into_iter().map(|c| c.text).collect())
                .unwrap_or_default();
            assert!(
                local.iter().any(|n| n == "ls"),
                "a local pane still scans PATH: {local:?}"
            );
            assert!(!remote.iter().any(|n| n == "ls"));
        }
    }

    /// A WSL pane's completion: paths list like a local pane's (the cwd is a
    /// translated `\\wsl$` spelling std::fs can read), but the command
    /// position and generator scripts stay off this machine.
    #[test]
    fn a_foreign_pane_lists_paths_but_never_runs_this_machine() {
        let dir = temp_tree("foreign", &[("apple.txt", false), ("apricot", true)]);
        let line = "cat ap";
        let c = complete_foreign(line, line.chars().count(), dir.as_path())
            .expect("the share lists like any directory");
        let names: Vec<&str> = c.candidates.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(names, vec!["apricot", "apple.txt"]);

        let commands: Vec<String> = complete_foreign("l", 1, dir.as_path())
            .map(|c| c.candidates.into_iter().map(|c| c.text).collect())
            .unwrap_or_default();
        assert!(
            commands.iter().all(|n| BUILTINS.contains(&n.as_str())),
            "this process's PATH names the wrong machine's commands: {commands:?}"
        );

        let line = "git checkout ";
        if let Some(c) = complete_foreign(line, line.chars().count(), dir.as_path()) {
            assert!(
                c.pending.is_empty(),
                "a generator would run Windows tools against a Linux checkout: {:?}",
                c.pending
            );
        }

        // `~` is the distro's home, not this machine's — leave it to the shell.
        assert!(complete_foreign("cat ~/ap", 8, dir.as_path()).is_none());
    }

    #[cfg(windows)]
    #[test]
    fn an_absolute_word_stays_inside_the_wsl_share() {
        // The share spelling is a UNC prefix, and Windows `join` semantics
        // keep the prefix when a rooted path lands on it — which is exactly
        // what makes `ls /etc/<Tab>` list the *distro's* /etc instead of the
        // local drive's. This pins the std behaviour the WSL completion
        // route relies on.
        let share = Path::new(r"\\wsl$\Ubuntu-24.04\home\me");
        assert_eq!(
            resolve_dir("/etc/", share),
            PathBuf::from(r"\\wsl$\Ubuntu-24.04\etc")
        );
        assert_eq!(
            resolve_dir("sub/", share),
            PathBuf::from(r"\\wsl$\Ubuntu-24.04\home\me\sub")
        );
    }

    #[test]
    fn a_remote_pane_still_gets_a_signatures_static_candidates() {
        let c = complete("git ", 4, None, Some("zsh")).expect("subcommands need no filesystem");
        assert!(c.candidates.iter().any(|c| c.text == "commit"));
        assert!(c.candidates.iter().any(|c| c.text == "push"));

        let c = complete("git ch", 6, None, Some("zsh")).expect("subcommands need no filesystem");
        assert!(c.candidates.iter().any(|c| c.text == "checkout"));
        assert!(!c.candidates.iter().any(|c| c.text == "commit"));

        let c = complete("git commit --", 13, None, Some("zsh")).expect("flags need no filesystem");
        assert!(c.candidates.iter().any(|c| c.text == "--message"));
    }

    #[test]
    fn a_remote_pane_never_runs_a_generator() {
        let local = complete("git checkout ", 13, Some(Path::new("/")), Some("zsh")).unwrap();
        assert!(
            !local.pending.is_empty(),
            "expected the local branch generator to still be declared"
        );

        if let Some(remote) = complete("git checkout ", 13, None, Some("zsh")) {
            assert!(
                remote.pending.is_empty(),
                "a remote pane scheduled local generators: {:?}",
                remote.pending
            );
        }
    }

    #[test]
    fn remote_path_request_splits_the_word_and_resolves_against_the_remote_cwd() {
        let r = remote_path_request("cat fi", 6, "/home/me").unwrap();
        assert_eq!(
            (r.dir.as_str(), r.prefix.as_str(), r.dir_part.as_str()),
            ("/home/me", "fi", "")
        );
        assert_eq!((r.word_start, r.cursor), (4, 6));
        assert!(!r.dirs_only);

        let r = remote_path_request("cat sub/fi", 10, "/home/me").unwrap();
        assert_eq!(r.dir, "/home/me/sub/");
        assert_eq!((r.prefix.as_str(), r.dir_part.as_str()), ("fi", "sub/"));

        let r = remote_path_request("cat /etc/pa", 11, "/home/me").unwrap();
        assert_eq!(r.dir, "/etc/");
        assert_eq!(r.prefix, "pa");

        let r = remote_path_request("cat sub/", 8, "/").unwrap();
        assert_eq!(r.dir, "/sub/");

        assert!(
            remote_path_request("cd pro", 6, "/home/me")
                .unwrap()
                .dirs_only
        );

        let r = remote_path_request(r"cat a\b", 7, "/home/me").unwrap();
        assert_eq!((r.dir.as_str(), r.prefix.as_str()), ("/home/me", "ab"));
    }

    #[test]
    fn remote_path_request_declines_where_a_listing_cannot_help() {
        assert!(remote_path_request("ls", 2, "/home/me").is_none());
        assert!(remote_path_request("", 0, "/home/me").is_none());
        assert!(remote_path_request("./scr", 5, "/home/me").is_some());

        assert!(remote_path_request("cat ~/pro", 9, "/home/me").is_none());

        assert!(remote_path_request("cat fi", 6, "").is_none());
        assert!(remote_path_request("cat fi", 6, "relative/dir").is_none());
    }

    #[test]
    fn remote_path_candidates_mirror_the_local_path_rules() {
        let entries = |names: &[(&str, bool)]| -> Vec<RemoteEntry> {
            names
                .iter()
                .map(|(n, d)| RemoteEntry {
                    name: (*n).to_string(),
                    is_dir: *d,
                })
                .collect()
        };
        let all = entries(&[
            (".", true),
            ("..", true),
            (".hidden", false),
            ("src", true),
            ("setup.py", false),
            ("s", false),
            ("other", false),
        ]);
        let texts =
            |cands: Vec<Candidate>| -> Vec<String> { cands.into_iter().map(|c| c.text).collect() };

        let req = remote_path_request("cat s", 5, "/home/me").unwrap();
        let got = texts(remote_path_candidates(&req, &all));
        assert_eq!(
            got,
            vec!["s", "src", "setup.py"],
            "prefix-matched, shortest first; `.`/`..`/hidden/non-matching dropped"
        );

        let cands = remote_path_candidates(&req, &all);
        assert!(cands.iter().find(|c| c.text == "src").unwrap().is_dir());
        assert!(!cands.iter().find(|c| c.text == "s").unwrap().is_dir());

        let req = remote_path_request("cat sub/s", 9, "/home/me").unwrap();
        let c = &remote_path_candidates(&req, &all)[0];
        assert_eq!(c.text, "sub/s");
        assert_eq!((c.start, c.end), (4, 9));

        let req = remote_path_request("cat .h", 6, "/home/me").unwrap();
        let got = texts(remote_path_candidates(&req, &all));
        assert_eq!(got, vec![".hidden"]);

        let req = remote_path_request("cd s", 4, "/home/me").unwrap();
        let got = texts(remote_path_candidates(&req, &all));
        assert_eq!(got, vec!["src"]);
    }

    #[test]
    fn no_candidates_returns_none() {
        let dir = temp_tree("empty", &[("zzz", false)]);
        assert!(complete("cat q", 5, Some(dir.as_path()), Some("zsh")).is_none());
        assert!(complete("", 0, Some(dir.as_path()), Some("zsh")).is_none());
        assert!(complete("   ", 3, Some(dir.as_path()), Some("zsh")).is_none());
    }

    #[test]
    fn mid_line_cursor_completes_only_the_word_before_it() {
        let dir = temp_tree("midline", &[("apple.txt", false)]);
        let c = complete("cat ap x.log", 6, Some(dir.as_path()), Some("zsh")).unwrap();
        let apple = c.candidates.iter().find(|c| c.text == "apple.txt").unwrap();
        assert_eq!((apple.start, apple.end), (4, 6));
        let (line, cursor) = Replacement {
            orig: "cat ap x.log".into(),
            start: apple.start,
            end: apple.end,
            text: apple.text.clone(),
        }
        .apply();
        assert_eq!(line, "cat apple.txt x.log");
        assert_eq!(cursor, 13);
    }

    #[test]
    fn sort_by_closeness_orders_by_length_then_alpha() {
        let mut items = vec![
            "xyzzy".to_string(),
            "xa".to_string(),
            "xyz".to_string(),
            "xb".to_string(),
        ];
        sort_by_closeness(&mut items);
        assert_eq!(items, vec!["xa", "xb", "xyz", "xyzzy"]);
    }

    #[test]
    fn resolve_dir_handles_empty_absolute_and_relative() {
        let cwd = Path::new("/work/proj");
        assert_eq!(resolve_dir("", cwd), PathBuf::from("/work/proj"));
        assert_eq!(resolve_dir("/etc/", cwd), PathBuf::from("/etc/"));
        assert_eq!(resolve_dir("src/", cwd), PathBuf::from("/work/proj/src/"));
    }

    #[test]
    fn resolve_dir_expands_tilde_to_home() {
        if let Some(home) = home_dir() {
            let cwd = Path::new("/work");
            assert_eq!(resolve_dir("~", cwd), home);
            assert_eq!(resolve_dir("~/", cwd), home.clone());
            assert_eq!(resolve_dir("~/dev/", cwd), home.join("dev/"));
        }
    }

    fn temp_dir_with(entries: &[(&str, bool)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        for (name, is_dir) in entries {
            if *is_dir {
                std::fs::create_dir_all(dir.path().join(name)).unwrap();
            } else {
                let path = dir.path().join(name);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, b"").unwrap();
            }
        }
        dir
    }

    #[test]
    fn path_completion_falls_back_to_case_insensitive_when_no_exact_match() {
        let dir = temp_dir_with(&[
            ("README.md", false),
            ("README.zh-CN.md", false),
            ("Documents", true),
            ("docs.txt", false),
            (".Env", false),
        ]);
        let c = complete("cat readme", 10, Some(dir.path()), Some("zsh"))
            .expect("case-insensitive fallback should match README*");
        let names: Vec<&str> = c.candidates.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(names, vec!["README.md", "README.zh-CN.md"]);

        let cd = complete("cd doc", 6, Some(dir.path()), Some("zsh"))
            .expect("cd should match Documents case-insensitively");
        let cd_names: Vec<&str> = cd.candidates.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(cd_names, vec!["Documents"]);

        assert!(
            complete("cat e", 5, Some(dir.path()), Some("zsh")).is_none(),
            "hidden .Env must stay hidden without a leading dot"
        );
        let dot = complete("cat .e", 6, Some(dir.path()), Some("zsh"))
            .expect("leading dot should match .Env case-insensitively");
        assert_eq!(dot.candidates[0].text, ".Env");

        let mixed = temp_dir_with(&[("readme.txt", false), ("README.md", false)]);
        let exact = complete("cat readme", 10, Some(mixed.path()), Some("zsh"))
            .expect("exact case match should succeed");
        let exact_names: Vec<&str> = exact.candidates.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(exact_names, vec!["readme.txt"]);
    }

    #[test]
    fn path_completion_completes_parent_dir_and_bare_tilde() {
        let dir = temp_dir_with(&[("sub", true)]);
        let parent = complete("cd ..", 5, Some(dir.path()), Some("zsh"))
            .expect("cd .. should offer parent dir candidate");
        assert_eq!(parent.candidates.len(), 1);
        assert_eq!(parent.candidates[0].text, "..");
        assert!(parent.candidates[0].is_dir());

        let nested = complete("cd sub/..", 9, Some(dir.path()), Some("zsh"))
            .expect("cd sub/.. should offer sub/..");
        assert_eq!(nested.candidates.len(), 1);
        assert_eq!(nested.candidates[0].text, "sub/..");
        assert!(nested.candidates[0].is_dir());

        assert!(
            complete("cd nonexistent/..", 17, Some(dir.path()), Some("zsh")).is_none(),
            "nonexistent parent dir must not produce a candidate"
        );

        if home_dir().is_some() {
            let tilde = complete("cd ~", 4, Some(dir.path()), Some("zsh"))
                .expect("cd ~ should offer ~ dir candidate");
            assert_eq!(tilde.candidates.len(), 1);
            assert_eq!(tilde.candidates[0].text, "~");
            assert!(tilde.candidates[0].is_dir());

            assert!(
                complete(r"cat \~", 6, Some(dir.path()), Some("zsh")).is_none(),
                "escaped tilde is literal, not home"
            );
            assert!(
                complete("cat '~'", 7, Some(dir.path()), Some("zsh")).is_none(),
                "quoted tilde is literal, not home"
            );
            assert!(
                complete_foreign("cd ~", 4, dir.path()).is_none(),
                "foreign pane must not expand local home for bare ~"
            );
            assert!(
                complete_foreign("nvim ~/a", 8, dir.path()).is_none(),
                "foreign pane must not expand local home inside signature path args"
            );
        }
    }

    #[test]
    fn remote_path_candidates_supports_case_insensitive_fallback_and_parent_dir() {
        let entries = |names: &[(&str, bool)]| -> Vec<RemoteEntry> {
            names
                .iter()
                .map(|(n, d)| RemoteEntry {
                    name: (*n).to_string(),
                    is_dir: *d,
                })
                .collect()
        };
        let all = entries(&[
            (".", true),
            ("..", true),
            (".Env", false),
            ("README.md", false),
            ("README.zh-CN.md", false),
        ]);
        let req = remote_path_request("cat readme", 10, "/home/me").unwrap();
        let got: Vec<String> = remote_path_candidates(&req, &all)
            .into_iter()
            .map(|c| c.text)
            .collect();
        assert_eq!(got, vec!["README.md", "README.zh-CN.md"]);

        let hidden_req = remote_path_request("cat e", 5, "/home/me").unwrap();
        assert!(remote_path_candidates(&hidden_req, &all).is_empty());

        let exact_all = entries(&[("readme.txt", false), ("README.md", false)]);
        let exact_got: Vec<String> = remote_path_candidates(&req, &exact_all)
            .into_iter()
            .map(|c| c.text)
            .collect();
        assert_eq!(exact_got, vec!["readme.txt"]);

        let parent_req = remote_path_request("cd ..", 5, "/home/me").unwrap();
        let parent_got = remote_path_candidates(&parent_req, &all);
        assert_eq!(parent_got.len(), 1);
        assert_eq!(parent_got[0].text, "..");
        assert!(parent_got[0].is_dir());

        assert_eq!(remote_path_candidates(&parent_req, &[]), parent_got);
    }

    #[test]
    fn refilter_preserves_case_insensitive_session_with_and_without_lcp() {
        let mut s = CompletionSession::new(
            4,
            "readme".into(),
            vec![
                cand("README.md", CandidateKind::File, 4, 10),
                cand("README.zh-CN.md", CandidateKind::File, 4, 10),
            ],
            0,
        );
        assert!(s.refilter("README.m"));
        assert_eq!(s.filtered.len(), 1);
        assert_eq!(s.selected().unwrap().text, "README.md");
        assert!(!s.refilter("read"));

        let mut no_lcp = CompletionSession::new(
            4,
            "read".into(),
            vec![
                cand("README.md", CandidateKind::File, 4, 8),
                cand("ReadOnly.txt", CandidateKind::File, 4, 8),
            ],
            0,
        );
        assert!(no_lcp.refilter("readm"));
        assert_eq!(no_lcp.filtered.len(), 1);
        assert_eq!(no_lcp.selected().unwrap().text, "README.md");
    }

    #[test]
    fn generator_results_keep_folded_paths_but_flags_remain_case_sensitive() {
        let mut s = CompletionSession::new(
            4,
            "read".into(),
            vec![cand("README.md", CandidateKind::File, 4, 8)],
            1,
        );
        s.merge(vec![cand("ReadOnly", CandidateKind::Value, 4, 8)], "read");
        assert_eq!(s.filtered.len(), 1);
        assert_eq!(s.selected().unwrap().text, "README.md");
        let mut flags = CompletionSession::new(
            4,
            "-".into(),
            vec![cand("-A", CandidateKind::Flag, 4, 5)],
            0,
        );
        assert!(!flags.refilter("-a"));
    }

    #[test]
    fn shell_commands_filename_maps_zsh_and_bash_variants() {
        assert_eq!(
            shell_commands_filename(Some("/bin/zsh")),
            Some("shell-commands-zsh")
        );
        assert_eq!(
            shell_commands_filename(Some("zsh")),
            Some("shell-commands-zsh")
        );
        assert_eq!(
            shell_commands_filename(Some("/opt/homebrew/bin/bash")),
            Some("shell-commands-bash")
        );
        assert_eq!(
            shell_commands_filename(Some("bash.exe")),
            Some("shell-commands-bash")
        );
        assert_eq!(shell_commands_filename(Some("fish")), None);
    }

    #[test]
    fn read_shell_commands_from_matches_prefix_and_filters_internal_names() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("shell-commands-zsh");
        std::fs::write(&file, "gst\ngco\nll\n_internal\n__tty7_precmd\nbad name\n").unwrap();

        let mut set = BTreeSet::new();
        read_shell_commands_from(&file, "g", &mut set);
        let got: Vec<String> = set.into_iter().collect();
        assert_eq!(got, vec!["gco", "gst"]);

        let mut underscore = BTreeSet::new();
        read_shell_commands_from(&file, "_", &mut underscore);
        assert!(underscore.is_empty());
    }

    #[test]
    fn read_shell_commands_from_caps_oversized_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("shell-commands-zsh");

        let mut content = String::from("good_early\n");
        let pad_line = "pad_cmd_name_0123456789\n";
        while content.len() + "good_boundary_split".len() <= MAX_SHELL_COMMANDS_BYTES {
            content.push_str(pad_line);
        }
        // Straddles MAX_SHELL_COMMANDS_BYTES so truncation must drop this partial line.
        content.push_str("good_boundary_split\ngood_late\n");
        assert!(content.len() > MAX_SHELL_COMMANDS_BYTES);
        std::fs::write(&file, content).unwrap();

        let mut set = BTreeSet::new();
        read_shell_commands_from(&file, "good_", &mut set);
        let got: Vec<String> = set.into_iter().collect();
        assert_eq!(got, vec!["good_early"]);
    }

    #[test]
    fn command_completion_reads_reported_shell_commands_for_local_panes_only() {
        struct RemoveOnDrop(PathBuf);
        impl Drop for RemoveOnDrop {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }

        crate::core::config::pin_test_config_dir();
        let path = crate::core::config::config_path("shell-commands-zsh")
            .expect("pinned config dir resolves shell-commands-zsh");
        let _cleanup = RemoveOnDrop(path.clone());
        std::fs::write(&path, "tty7testalias\n").unwrap();

        let local = complete("tty7testa", 9, Some(Path::new("/")), Some("/bin/zsh"))
            .expect("local pane should complete reported shell alias");
        assert!(
            local
                .candidates
                .iter()
                .any(|c| c.text == "tty7testalias" && c.kind == CandidateKind::Command),
            "expected tty7testalias command candidate, got {:?}",
            local.candidates
        );

        assert!(
            complete("tty7testa", 9, None, Some("/bin/zsh")).is_none(),
            "remote pane must not read local shell-commands-zsh"
        );
    }
}
