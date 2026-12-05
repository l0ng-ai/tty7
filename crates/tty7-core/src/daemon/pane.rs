use std::collections::VecDeque;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread::JoinHandle;
use std::time::Duration;

use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};

use crate::core::clipboard::{
    ClipboardSniffer, Event as ClipboardEvent, Segment as ClipboardSegment,
    Sniffed as ClipboardSniffed,
};
use crate::core::kitty_graphics::{GraphicsSniffer, Segment, Sniffed};
use crate::core::osc::OscTokenizer;
use crate::core::term_modes::{Query, TerminalModes};
use crate::daemon::protocol::{
    AuthResponse, DaemonMsg, LeaseRequest, MAX_FRAME, NativeSshSpec, PaneInfo, RemoteContext,
    RemoteKind, ShellSpec, WinSize,
};
use crate::daemon::shell_integration;

#[cfg(windows)]
fn default_prog() -> CommandBuilder {
    CommandBuilder::new(crate::core::shells::windows_default_shell())
}

#[cfg(not(windows))]
fn default_prog() -> CommandBuilder {
    default_prog_with_override(detected_shell_override())
}

#[cfg(not(windows))]
fn default_prog_with_override(shell_override: Option<String>) -> CommandBuilder {
    let cmd = CommandBuilder::new_default_prog();
    let portable_shell = cmd.get_shell();
    if let Some(shell) = shell_override.filter(|shell| shell != &portable_shell) {
        return CommandBuilder::new(&shell);
    }
    cmd
}

#[cfg(not(windows))]
fn detected_shell_override() -> Option<String> {
    let path = std::env::var_os(crate::daemon::DETECTED_SHELL_ENV)?;
    usable_shell_path(path)
}

#[cfg(not(windows))]
fn usable_shell_path(path: std::ffi::OsString) -> Option<String> {
    let path = PathBuf::from(path);
    if path.as_os_str().is_empty() || !path.is_file() {
        return None;
    }
    path.into_os_string().into_string().ok()
}

#[cfg(windows)]
fn default_shell_name(_cmd: &CommandBuilder) -> String {
    crate::core::shells::windows_default_shell().to_string()
}

/// The shell `cmd` will actually run. `get_shell` names the login shell
/// whatever `cmd` holds, and the detected-shell override swaps the program
/// for another one: tty7 launched from bash with zsh as the login shell ran
/// bash with zsh's integration, which is none at all.
#[cfg(not(windows))]
fn default_shell_name(cmd: &CommandBuilder) -> String {
    match cmd.get_argv().first() {
        Some(program) if !cmd.is_default_prog() => program.to_string_lossy().into_owned(),
        _ => cmd.get_shell(),
    }
}

#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
struct ChosenShell {
    program: String,
    args: Vec<String>,
    args_are_tty7_defaults: bool,
}

fn has_custom_args(chosen: Option<&ChosenShell>) -> bool {
    chosen.is_some_and(|c| !c.args.is_empty() && !c.args_are_tty7_defaults)
}

fn choose_shell(
    spawn_override: Option<ShellSpec>,
    configured: Option<(String, Vec<String>)>,
) -> Option<ChosenShell> {
    spawn_override
        .map(|s| ChosenShell {
            program: s.program,
            args: s.args,
            args_are_tty7_defaults: s.args_are_tty7_defaults,
        })
        .or_else(|| {
            configured.map(|(program, args)| ChosenShell {
                program,
                args,
                args_are_tty7_defaults: false,
            })
        })
}

fn apply_shell_integration(
    cmd: &mut CommandBuilder,
    resolved_program: &str,
    integration: &shell_integration::Injection,
) {
    if integration.replaces_argv || (cmd.is_default_prog() && !integration.args.is_empty()) {
        *cmd = CommandBuilder::new(resolved_program);
    }
    cmd.args(&integration.args);
    for (k, v) in &integration.env {
        cmd.env(k, v);
    }
}

struct SpawnConfig {
    cmd: CommandBuilder,
    initial_cwd: Option<PathBuf>,
    integration_dir: Option<PathBuf>,
    remote: Option<RemoteContext>,
    /// The shell this pane actually got, after the override and the config have
    /// been resolved against each other. Recorded so the machine tree can name
    /// it — see [`crate::core::machine::PaneRecord::shell`].
    shell: Option<ShellSpec>,
}

/// Why a configured shell cannot be run, in one sentence, before anything
/// tries. Without it a missing program arrives at the window wrapped four
/// deep — "daemon refused Spawn: spawn failed: Unable to spawn … (ENOENT: No
/// such file or directory)" — and the one fact that matters is buried in it.
///
/// Only a program given as a path can be checked here; a bare name is resolved
/// through PATH by the OS, and guessing at that would be worse than silence.
fn shell_program_problem(program: &str) -> Option<String> {
    let path = std::path::Path::new(program);
    if path.components().count() < 2 {
        return None;
    }
    let Ok(meta) = std::fs::metadata(path) else {
        return Some(format!("no such shell on this machine: {program}"));
    };
    if meta.is_dir() {
        return Some(format!("the configured shell is a directory: {program}"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 == 0 {
            return Some(format!("the configured shell is not executable: {program}"));
        }
    }
    None
}

fn build_spawn_config(
    pane: u64,
    cwd: Option<PathBuf>,
    shell: Option<ShellSpec>,
    workspace: Option<&str>,
) -> anyhow::Result<SpawnConfig> {
    let initial_cwd = initial_working_directory(cwd);
    let configured = choose_shell(shell, crate::core::config::shell_command());
    if let Some(problem) = configured
        .as_ref()
        .and_then(|c| shell_program_problem(&c.program))
    {
        anyhow::bail!(problem);
    }
    let remote = wsl_remote_context(configured.as_ref());
    // Taken before the chosen shell is consumed by the command builder: what
    // goes in the tree is what was resolved here, not the possibly-empty
    // override the caller sent.
    let shell = configured.as_ref().map(|c| ShellSpec {
        program: c.program.clone(),
        args: c.args.clone(),
        args_are_tty7_defaults: c.args_are_tty7_defaults,
    });
    let (cmd, integration_dir) = build_shell_command(configured, &initial_cwd, pane, workspace)?;
    Ok(SpawnConfig {
        cmd,
        initial_cwd,
        integration_dir,
        remote,
        shell,
    })
}

fn wsl_remote_context(shell: Option<&ChosenShell>) -> Option<RemoteContext> {
    if !cfg!(windows) {
        return None;
    }
    let chosen = shell?;
    let base = std::path::Path::new(&chosen.program)
        .file_name()?
        .to_str()?
        .to_ascii_lowercase();
    if base.strip_suffix(".exe").unwrap_or(&base) != "wsl" {
        return None;
    }
    Some(RemoteContext {
        kind: RemoteKind::Wsl,
        argv: Vec::new(),
        // No `--distribution` means wsl.exe launches the default distro —
        // name it here, so every consumer of the context (the `\\wsl$`
        // completion route, paste-path rewriting, host labels) gets a real
        // distro instead of an empty placeholder.
        target: shell_integration::wsl_distro(&chosen.args)
            .or_else(crate::core::shells::default_wsl_distro)
            .unwrap_or_default(),
    })
}

fn build_shell_command(
    configured: Option<ChosenShell>,
    initial_cwd: &Option<PathBuf>,
    pane: u64,
    workspace: Option<&str>,
) -> anyhow::Result<(CommandBuilder, Option<PathBuf>)> {
    let mut cmd = match &configured {
        Some(chosen) => {
            let mut c = CommandBuilder::new(&chosen.program);
            c.args(&chosen.args);
            c
        }
        None => default_prog(),
    };
    let resolved_program = match &configured {
        Some(chosen) => chosen.program.clone(),
        None => default_shell_name(&cmd),
    };

    let integration = shell_integration::setup(
        Some(&resolved_program),
        configured.as_ref().map_or(&[][..], |c| c.args.as_slice()),
        has_custom_args(configured.as_ref()),
    );
    if let Some(integration) = &integration {
        apply_shell_integration(&mut cmd, &resolved_program, integration);
    }
    let integration_dir = integration.as_ref().and_then(|i| i.dir.clone());
    let launched = launched_shell_program(&cmd, &resolved_program);
    apply_common_command_setup(&mut cmd, initial_cwd, pane, workspace, &launched);
    Ok((cmd, integration_dir))
}

/// The program the pane is really about to exec.
///
/// `resolved_program` is what tty7 *decided* to run before shell integration
/// had its say, and for a default-prog builder that decision is
/// `CommandBuilder::get_shell()` — the passwd entry — even when
/// `default_prog()` swapped the builder for the shell that launched the daemon.
/// argv survives every rewrite on the way here, including the one an
/// argv-replacing injection performs, so it is the honest answer. An empty argv
/// means the builder is still the untouched default prog, which is precisely
/// the case `resolved_program` already describes.
fn launched_shell_program(cmd: &CommandBuilder, resolved_program: &str) -> String {
    cmd.get_argv()
        .first()
        .map(|argv0| argv0.to_string_lossy().into_owned())
        .unwrap_or_else(|| resolved_program.to_string())
}

fn initial_working_directory(cwd: Option<PathBuf>) -> Option<PathBuf> {
    let fallback = std::env::current_dir()
        .ok()
        .filter(|d| d != std::path::Path::new("/"))
        .or_else(|| std::env::var_os("HOME").map(std::path::PathBuf::from));
    let forced = crate::core::config::working_directory_base();
    // A configured "Start in" path that is not a directory can never win the
    // pick below, so every new pane silently lands on the fallback and the
    // mistyped path reads as a tty7 bug (#601). Settings refuses to save one
    // now, but a hand-edited config.json can still hold one — name it, with
    // the reason, at the moment it actually costs something (an explicit cwd
    // that resolves never consults the config, so that case stays quiet).
    if let Some(dir) = &forced {
        if !dir.is_dir() && cwd.as_ref().is_none_or(|d| !d.is_dir()) {
            log::warn!(
                "configured working directory {} is not a directory; new panes fall back",
                dir.display()
            );
        }
    }
    [cwd, forced, fallback]
        .into_iter()
        .flatten()
        .find(|d| d.is_dir())
}

#[cfg(any(target_os = "macos", test))]
fn locale_fallback_is_needed(
    extra_env: &std::collections::HashMap<String, String>,
    mut inherited: impl FnMut(&str) -> Option<String>,
) -> bool {
    ["LC_ALL", "LC_CTYPE", "LANG"].iter().all(|key| {
        !extra_env.contains_key(*key) && inherited(key).as_deref().is_none_or(str::is_empty)
    })
}

#[cfg(target_os = "macos")]
const LOCALE_DEFINITION_DIR: &str = "/usr/share/locale";

#[cfg(any(target_os = "macos", test))]
const FALLBACK_CHARACTER_LOCALES: [&str; 2] = ["C.UTF-8", "en_US.UTF-8"];

/// The variable the locale fallback sets.
///
/// It has to be one a shell consults for *every* category. `LC_CTYPE` alone
/// fixes character handling and leaves collation, time and numbers at `C`; a
/// shell that then asks `setlocale(LC_COLLATE, "")` finds no variable to read
/// and bash warns `setlocale: LC_COLLATE: cannot change locale ()` once per
/// category. (zsh and fish swallow the failure, so they look fine while being
/// just as half-configured.) `LC_ALL` would also cover everything, but it wins
/// over every `LC_*` the user's own rc files set afterwards — `LANG` loses to
/// them, which is what a fallback should do.
#[cfg(any(target_os = "macos", test))]
const LOCALE_FALLBACK_KEY: &str = "LANG";

#[cfg(any(target_os = "macos", test))]
fn character_locale(identifier: Option<&str>, exists: impl Fn(&str) -> bool) -> Option<String> {
    identifier
        .and_then(posix_locale_stem)
        .map(|stem| format!("{stem}.UTF-8"))
        .into_iter()
        .chain(FALLBACK_CHARACTER_LOCALES.iter().map(|s| (*s).to_string()))
        .find(|candidate| exists(candidate))
}

#[cfg(any(target_os = "macos", test))]
fn posix_locale_stem(identifier: &str) -> Option<String> {
    let base = identifier.split('@').next()?;
    let mut parts = base.split(['_', '-']).filter(|s| !s.is_empty());
    let language = parts
        .next()
        .filter(|l| (2..=3).contains(&l.len()) && l.chars().all(|c| c.is_ascii_alphabetic()))?;
    let region = parts.next_back().filter(|r| {
        (r.len() == 2 && r.chars().all(|c| c.is_ascii_alphabetic()))
            || (r.len() == 3 && r.chars().all(|c| c.is_ascii_digit()))
    })?;
    Some(format!(
        "{}_{}",
        language.to_ascii_lowercase(),
        region.to_ascii_uppercase()
    ))
}

#[cfg(target_os = "macos")]
fn system_locale_identifier() -> Option<String> {
    use core_foundation::base::TCFType;
    use core_foundation::string::{CFString, CFStringRef};
    use std::os::raw::c_void;

    type CFLocaleRef = *const c_void;
    unsafe extern "C" {
        fn CFLocaleCopyCurrent() -> CFLocaleRef;
        fn CFLocaleGetIdentifier(locale: CFLocaleRef) -> CFStringRef;
        fn CFRelease(cf: *const c_void);
    }

    unsafe {
        let locale = CFLocaleCopyCurrent();
        if locale.is_null() {
            return None;
        }
        let identifier = CFLocaleGetIdentifier(locale);
        let out =
            (!identifier.is_null()).then(|| CFString::wrap_under_get_rule(identifier).to_string());
        CFRelease(locale);
        out
    }
}

const TERM_PROGRAM_NAME: &str = "tty7";

/// The config dir this server runs on, not a socket path.
///
/// A client needs *two* endpoints — control and pane — and they are derived
/// from the config dir by rules that already live in this crate
/// (`control_socket_path`, `transport::socket_path_for`), including a hashed
/// fallback when the directory is too long for `sun_path`. Publishing one
/// socket path and letting the client reconstruct the other from it means a
/// second, independent derivation that can and did disagree with the first.
/// Publishing the directory instead means a CLI in this shell resolves both
/// endpoints with the very same functions the server used to open them.
const TTY7_CONFIG_DIR_ENV: &str = "TTY7_CONFIG_DIR";
pub(crate) const TTY7_PANE_ENV: &str = "TTY7_PANE";
const TTY7_WS_ENV: &str = "TTY7_WS";

fn config_dir_env() -> Option<String> {
    crate::core::config::config_dir_path().map(|p| p.display().to_string())
}

/// The shell the pane is running, not the one the passwd entry names.
///
/// Everything that spawns "the user's shell" — tmux's `default-shell`, `sudo
/// -s`, an editor's `!` escape, a coding agent picking a quoting dialect —
/// reads `$SHELL`. A GUI launch inherits the login session's snapshot of it,
/// so a pane told to run fish still advertised `/bin/zsh` and every one of
/// those consumers walked off into the wrong shell (#342). Inside a pane, the
/// shell tty7 was told to run *is* the user's shell, so that is what we name.
///
/// Note this is the opposite direction from `shells::login_shell()`, which
/// deliberately ignores `$SHELL` in favour of passwd: that answers "which
/// shell did the user log in with", which is still the login shell. This
/// answers "which shell is this pane", which is not the same question.
const SHELL_ENV: &str = "SHELL";

/// The absolute path to name in `$SHELL`, or `None` when there is none to
/// promise.
///
/// `$SHELL` is a POSIX contract, so the path rules here are POSIX ones rather
/// than the host's — this only ever describes a pane on a unix daemon (see the
/// caller), and hard-coding them keeps the resolution testable on any host.
///
/// A configured command may be bare (`fish`), because a bare command is what
/// the shell inventory keeps when it wants PATH to decide which install wins.
/// Consumers of `$SHELL` exec it directly, and many of them do so with a PATH
/// of their own, so a bare name there is not the same binary the pane runs.
/// Resolve it the way exec would, against the PATH the pane will inherit, and
/// leave `$SHELL` untouched when that finds nothing — a stale but honest login
/// shell beats a name that resolves somewhere else.
fn shell_env_path(
    program: &str,
    path_var: impl FnOnce() -> Option<String>,
    is_file: impl Fn(&str) -> bool,
) -> Option<String> {
    let program = program.trim();
    if program.is_empty() {
        return None;
    }
    if program.starts_with('/') {
        return Some(program.to_string());
    }
    // Anything else with a separator is relative to a working directory, and
    // the reader's is not necessarily the pane's. Only a bare name is worth
    // resolving.
    if program.contains('/') {
        return None;
    }
    path_var()?
        .split(':')
        .filter(|dir| dir.starts_with('/'))
        .map(|dir| format!("{}/{program}", dir.trim_end_matches('/')))
        .find(|candidate| is_file(candidate))
}

const CAPABILITY_ENV: [&str; 2] = ["TERM", "COLORTERM"];

fn names_capability_env(key: &str) -> bool {
    CAPABILITY_ENV.iter().any(|cap| {
        if cfg!(windows) {
            key.eq_ignore_ascii_case(cap)
        } else {
            key == *cap
        }
    })
}

fn pane_environment(
    extra_env: &std::collections::HashMap<String, String>,
    // Only Windows has a use for it — see the `COLORFGBG` block below.
    #[cfg_attr(not(windows), allow(unused_variables))] dark: bool,
    pane: u64,
    workspace: Option<&str>,
    shell: &str,
) -> Vec<(String, String)> {
    let version = env!("CARGO_PKG_VERSION");
    let mut env = vec![
        ("TERM".to_string(), "xterm-256color".to_string()),
        ("COLORTERM".to_string(), "truecolor".to_string()),
        (
            crate::core::agent_hooks::TTY7_ENV_MARKER.to_string(),
            version.to_string(),
        ),
        ("TERM_PROGRAM".to_string(), TERM_PROGRAM_NAME.to_string()),
        ("TERM_PROGRAM_VERSION".to_string(), version.to_string()),
        // tty7 renders OSC 8 links, but `supports-hyperlinks` (Claude Code,
        // most Node CLIs) only trusts a fixed TERM_PROGRAM list and strips
        // them otherwise; this is the override it honours. It is checked
        // before the isTTY test, so such a tool now writes OSC 8 into
        // `> file` and `| less` too. `FORCE_HYPERLINK=0` in the `env` config
        // or the shell's rc turns it back off.
        ("FORCE_HYPERLINK".to_string(), "1".to_string()),
        // The other half of that problem: a CLI that picks its *rendering*
        // features from a fixed TERM_PROGRAM allowlist instead of probing the
        // terminal. Pi does exactly that — unknown terminal, no images and no
        // OSC 8 — and ships documented overrides for the case
        // (`docs/environment-variables.md`). tty7 renders OSC 8 and speaks the
        // kitty graphics protocol, so the two answers are true here; naming
        // them keeps `TERM_PROGRAM` tty7's own honest name rather than
        // impersonating kitty to get past a string check. A user override in
        // `env` still wins, below.
        ("PI_HYPERLINKS".to_string(), "1".to_string()),
        ("PI_IMAGE_PROTOCOL".to_string(), "kitty".to_string()),
        (TTY7_PANE_ENV.to_string(), pane.to_string()),
    ];
    #[cfg(windows)]
    if !extra_env
        .keys()
        .any(|key| key.eq_ignore_ascii_case("COLORFGBG"))
    {
        // The bundled ConPTY forwards OSC 11 queries, so this is no longer the
        // only answer a Windows pane gets — but the in-box conhost still
        // swallows them, and that is what a build without `conpty.dll` beside
        // it runs on. Keep the conventional fallback hint for that case, and
        // for applications that never learned to ask. An explicit user override
        // still wins, below.
        let colorfgbg = if dark { "15;0" } else { "0;15" };
        env.push(("COLORFGBG".to_string(), colorfgbg.to_string()));
    }
    if let Some(ws) = workspace {
        env.push((TTY7_WS_ENV.to_string(), ws.to_string()));
    }
    if let Some(dir) = config_dir_env() {
        env.push((TTY7_CONFIG_DIR_ENV.to_string(), dir));
    }
    // Names the pane's own history file; the integration snippet is what
    // decides to use it, once the user's rc has said where their history was.
    if let Some((key, value)) = crate::daemon::history::env_for(pane, shell) {
        env.push((key, value));
    }
    // Windows is deliberately left out. `SHELL` is not a native concept there —
    // neither cmd nor PowerShell reads it — and the tools that do read it are
    // the POSIX emulations: MSYS/Git Bash, Cygwin, and WSL, which take `WSLENV`
    // exports as Linux paths. All of them want a POSIX path, and every shell
    // this branch could name is a Windows one, so setting it would point them
    // at something they cannot exec. That also covers the WSL pane, whose
    // program is `wsl.exe` rather than a shell at all: the distro's own login
    // shell is the right answer inside it, and leaving `SHELL` alone is how
    // that answer survives.
    //
    // Resolution runs against the PATH the pane will actually inherit, so a
    // user who redirects PATH in their `env` block gets the binary that PATH
    // resolves rather than the daemon's.
    if !cfg!(windows)
        && let Some(path) = shell_env_path(
            shell,
            || {
                extra_env
                    .get("PATH")
                    .cloned()
                    .or_else(|| std::env::var("PATH").ok())
            },
            |candidate| std::path::Path::new(candidate).is_file(),
        )
    {
        env.push((SHELL_ENV.to_string(), path));
    }
    env.extend(
        extra_env
            .iter()
            .filter(|(k, _)| !names_capability_env(k))
            .map(|(k, v)| (k.clone(), v.clone())),
    );
    env
}

/// zsh integration works by pointing `ZDOTDIR` at tty7's redirector dir, which
/// then sources the user's own startup files from `TTY7_USER_ZDOTDIR`. A
/// `ZDOTDIR` in the configured `env` block is applied after that and used to
/// win outright: zsh read the user's files directly and the pane came up with
/// no prompt marks, no editor, no suggestions. When the redirector is in
/// place, the configured value is where the user's files live, so it goes
/// where the redirector looks for them instead.
fn reroute_configured_zdotdir(
    env: Vec<(String, String)>,
    zsh_integration: bool,
) -> Vec<(String, String)> {
    if !zsh_integration {
        return env;
    }
    env.into_iter()
        .map(|(k, v)| {
            if k == "ZDOTDIR" {
                ("TTY7_USER_ZDOTDIR".to_string(), v)
            } else {
                (k, v)
            }
        })
        .collect()
}

fn apply_common_command_setup(
    cmd: &mut CommandBuilder,
    initial_cwd: &Option<PathBuf>,
    pane: u64,
    workspace: Option<&str>,
    shell: &str,
) {
    if let Some(dir) = initial_cwd {
        cmd.cwd(dir);
        // A new pane inherits the directory the last one *reported*, which is
        // the logical path its shell was showing — `/tmp/x`, not the
        // `/private/tmp/x` the kernel resolves it to. Handing that to `cwd()`
        // alone loses the distinction: the child starts in the resolved
        // directory and its shell falls back to `getcwd()`, so one tab read
        // `/tmp/x` while every tab opened from it read `/private/tmp/x` — the
        // same directory under two names, side by side in the sidebar.
        //
        // `PWD` is how a shell is told which of a directory's names it arrived
        // by; it is what `cd` sets, and what Terminal.app and iTerm2 pass for
        // this reason. POSIX has the shell verify it — a `PWD` that does not
        // name the directory the process is really in is discarded, confirmed
        // here against zsh, bash, sh and fish — so this can correct the name
        // and cannot invent one.
        //
        // Unix only: a Windows shell that reads `PWD` at all wants it in its
        // own idiom (`/c/x` under Git Bash), so a native path would just be
        // discarded by the same check.
        #[cfg(unix)]
        cmd.env("PWD", dir);
    }
    // The AppImage runtime exports `ARGV0` (the path the image was launched
    // by) into tty7's own environment, and the pane would inherit it. zsh
    // treats an exported `ARGV0` as the argv[0] of every external command it
    // runs, so each program in the pane is told it is `tty7-….AppImage` — and
    // multiplexers like Volta's shims, which pick the tool from argv[0], fail
    // with "Could not find executable" (#1100). Nothing outside a single
    // command line ever wants it set, so the pane starts without it; the
    // configured `env` block, applied below, can still put it back.
    cmd.env_remove("ARGV0");

    let extra_env = crate::core::config::extra_env();

    // Windows hands every process a private copy of the environment at spawn
    // time and never updates it, so a daemon that has been running since before
    // an installer touched `HKCU\Environment` would give a brand-new pane its
    // startup `PATH` (#333). Re-read both hives here and pin the merge onto the
    // command; the pane-specific variables below (and the configured overrides
    // they carry) are applied afterwards and still win.
    #[cfg(windows)]
    for (k, v) in crate::daemon::windows_env::refreshed_pane_environment(&extra_env) {
        cmd.env(k, v);
    }

    let dark = crate::core::machine::appearance().dark;
    let injected_zdotdir = cmd
        .get_env("ZDOTDIR")
        .and_then(|z| z.to_str())
        .filter(|z| shell_integration::is_our_zdotdir(z))
        .map(str::to_owned);
    for (k, v) in reroute_configured_zdotdir(
        pane_environment(&extra_env, dark, pane, workspace, shell),
        injected_zdotdir.is_some(),
    ) {
        cmd.env(k, v);
    }

    #[cfg(target_os = "macos")]
    if locale_fallback_is_needed(&extra_env, |key| std::env::var(key).ok())
        && let Some(locale) = character_locale(system_locale_identifier().as_deref(), |name| {
            std::path::Path::new(LOCALE_DEFINITION_DIR)
                .join(name)
                .is_dir()
        })
    {
        cmd.env(LOCALE_FALLBACK_KEY, locale);
    }
}

const RING_CAP: usize = 8 * 1024 * 1024;

const MAX_RING_SEGMENTS: usize = 64;
const REMOTE_CONTEXT_POLL_INTERVAL: Duration = Duration::from_millis(500);

pub struct OutputGate {
    queued: AtomicI64,
    drained_bytes: AtomicI64,
    park: Mutex<()>,
    drained: Condvar,
}

impl OutputGate {
    const HIGH_WATER: i64 = 16 * 1024 * 1024;
    const MAX_WAIT: Duration = Duration::from_secs(2);

    pub(crate) fn new() -> Self {
        Self {
            queued: AtomicI64::new(0),
            drained_bytes: AtomicI64::new(0),
            park: Mutex::new(()),
            drained: Condvar::new(),
        }
    }

    fn add(&self, n: usize) {
        self.queued.fetch_add(n as i64, Ordering::Relaxed);
    }

    pub fn sub(&self, n: usize) {
        let prev = self.queued.fetch_sub(n as i64, Ordering::SeqCst);
        // Publish the credit before reducing the replay allowance. A budget
        // check that observes the latter must also observe the former.
        self.drained_bytes.fetch_add(n as i64, Ordering::SeqCst);
        if prev >= Self::HIGH_WATER && prev - (n as i64) < Self::HIGH_WATER {
            let _park = self.park.lock().unwrap();
            self.drained.notify_all();
        }
    }

    fn reset(&self) {
        self.queued.store(0, Ordering::Relaxed);
        self.drained_bytes.store(0, Ordering::Relaxed);
        let _park = self.park.lock().unwrap();
        self.drained.notify_all();
    }

    pub(crate) fn queued_bytes(&self) -> i64 {
        self.queued.load(Ordering::Relaxed)
    }

    fn wait_below_high_water(&self) {
        if self.queued.load(Ordering::Relaxed) < Self::HIGH_WATER {
            return;
        }
        let deadline = std::time::Instant::now() + Self::MAX_WAIT;
        let mut park = self.park.lock().unwrap();
        while self.queued.load(Ordering::Relaxed) >= Self::HIGH_WATER {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return;
            }
            let (guard, _) = self.drained.wait_timeout(park, left).unwrap();
            park = guard;
        }
    }
}

/// Live bytes an observer may queue in addition to its undrained replay.
/// A replay can include images larger than the text ring, so its remaining
/// bytes are accounted separately in the observer's budget check.
pub(crate) const OBSERVER_BUDGET: i64 = 2 * RING_CAP as i64;

/// What an observer dropped at its budget is told, last on its stream.
pub(crate) const OBSERVER_BEHIND: &str =
    "fell behind this pane's output; open it again to catch up";

/// The bytes a message counts against its stream's [`OutputGate`]: charged
/// when it is queued, credited back by the writer once it is on the wire. The
/// two sides must use this one measure, or a gate drifts until it throttles a
/// stream or drops an observer that has nothing queued.
pub(crate) fn gated_len(msg: &DaemonMsg) -> usize {
    match msg {
        DaemonMsg::Output(b) | DaemonMsg::Snapshot(b) => b.len(),
        // Lifted from the same PTY read as the output around them.
        DaemonMsg::Image(b) | DaemonMsg::PlaceImage(b) | DaemonMsg::ClipboardWrite(b) => b.len(),
        DaemonMsg::GraphicsAnchor { frame, .. } => frame.len(),
        _ => 0,
    }
}

/// How long the death path will chase a child's exit status before giving up
/// and reporting `Exited { code: None }`. The pty hits EOF when the last slave
/// fd closes, which can land a few milliseconds ahead of the child becoming
/// reapable — that race is all this window exists to cover. Everything past it
/// is a pane that looks frozen to every attached client, so it stays short.
const EXIT_CODE_PROBE_WINDOW: Duration = Duration::from_millis(500);

const EXIT_CODE_PROBE_INTERVAL: Duration = Duration::from_millis(10);

struct Observer {
    id: u64,
    tx: Sender<DaemonMsg>,
    gate: Arc<OutputGate>,
    replay_bytes: i64,
}

/// An observer showing the pane at its own size — a phone, typically, while
/// its user is away from the desk.
///
/// The pty runs at the observer's size and the observers see it; the
/// controller keeps its own grid, is told who holds the pane, and is the only
/// one that can end it early ([`LeaseRequest::TakeBack`]). What the controller
/// asks for meanwhile is kept, not applied, and is what the pane goes back to.
struct SizeLease {
    observer: u64,
    by: String,
    desk: WinSize,
}

struct PaneState {
    id: u64,
    ring: ReplayRing,
    subscriber: Option<Sender<DaemonMsg>>,
    subscriber_epoch: u64,
    allow_remote_clipboard_write: bool,
    /// A native ssh pane's answer belongs to the profile that dialled the
    /// host, and the client attaching to it never sees that spec: a window
    /// reopening onto a pane it outlived attaches by id and sends `false`
    /// because it has nothing better to send. Pinning the spec's answer keeps
    /// the permission in one place. `None` means "no spec of our own", which
    /// is every pane on a remote `tty7-server` — there the controlling client
    /// is the only one holding the profile's answer, so its word is taken.
    clipboard_write_from_spec: Option<bool>,
    observers: Vec<Observer>,
    observer_seq: u64,
    lease: Option<SizeLease>,
    /// The controller asked to hear about leases: it can say
    /// [`DaemonMsg::Lease`], which a client from before them cannot decode.
    /// Reset with every new controller.
    lease_watch: bool,
    cwd: Option<PathBuf>,
    /// The last title the pane reported over OSC 0/2, for the machine tree to
    /// record. See [`crate::core::machine::PaneRecord::osc_title`].
    osc_title: Option<String>,
    shell: ShellState,
    /// Whether a prompt mark has arrived since `remote` was last set.
    ///
    /// The near shell cannot be at a prompt while a connection owns its pty,
    /// so a mark that says "at a prompt" on a remote pane can only be the far
    /// shell's — and that is the proof that the far side runs tty7's shell
    /// integration. Until it lands, the newest mark on the pane is the near
    /// shell's own "I started `ssh`", which says nothing about the far side
    /// and will never be superseded. Cleared whenever `remote` changes, so a
    /// second hop is proved on its own terms.
    remote_prompt_seen: bool,
    /// A native SSH pane's connection phase, as last sent. Status frames go
    /// only to whoever is attached at the time, so a window reattaching to a
    /// live session learned nothing and drew it as an unknown remote — no
    /// "connected" dot, and no warning before closing it.
    ssh_phase: Option<crate::daemon::protocol::SshPhase>,
    /// The private modes the pane's output has switched on — the alternate
    /// screen and mouse reporting above all. Folded from the same bytes the
    /// ring gets, because the ring cannot be trusted to still hold them: a
    /// full-screen tool sets them once at startup and the ring drops its front
    /// (#774). See [`TerminalModes`].
    modes: TerminalModes,
    /// What this pane is running, for the machine tree to record. Distinct from
    /// `shell` above, which is the shell-integration state.
    shell_spec: Option<ShellSpec>,
    remote: Option<RemoteContext>,
    agent: Option<crate::core::cli_agent::CLIAgent>,
    agent_argv: Option<Vec<String>>,
    agent_session: Option<crate::core::cli_agent::AgentSessionState>,
    agent_clock: AgentClock,
    alive: bool,
    exit_code: Option<i32>,
    /// When a reattach last made the program on this pane repaint; see
    /// [`redraw_nudge`].
    last_redraw_nudge: Option<std::time::Instant>,
}

/// When the agent session last heard from the agent, for the two conclusions
/// tty7 draws from silence: a turn the user interrupted, and a turn whose end
/// was lost.
#[derive(Default)]
struct AgentClock {
    /// Bumped by every hook event and every session reset, so a pending
    /// interrupt can tell whether anything spoke after the key it was armed by.
    generation: u64,
    /// The last hook event, or when the sweep first saw a turn it had no
    /// event time for (a pane carried across a daemon handoff).
    last_event: Option<std::time::Instant>,
    /// An interrupt key is already waiting out [`INTERRUPT_SETTLE`].
    interrupt_pending: bool,
}

/// How long after an interrupt key a real hook event still gets to speak
/// first. Agents that do report an interrupt (Kimi's `Interrupt`, a `Stop`
/// racing the key) do it well inside this.
const INTERRUPT_SETTLE: Duration = Duration::from_millis(1000);

/// How long a turn may stay on working with no hook event at all before the
/// status is given up on. Far past any single quiet stretch a live turn has:
/// Claude's longest tool call is capped at ten minutes, and every other event
/// — a tool finishing, a permission prompt — resets the clock.
pub(crate) const AGENT_STALE_AFTER: Duration = Duration::from_secs(30 * 60);

/// Whether one input write is the user asking a running agent to stop: a bare
/// <kbd>Esc</kbd> or <kbd>Ctrl+C</kbd>, in the legacy encoding or in the
/// kitty keyboard protocol and xterm `modifyOtherKeys` forms a TUI may have
/// switched the terminal into. Only a whole write counts — the key arrives on
/// its own, and a paste that happens to hold `0x03` is not a keypress.
#[cfg(test)]
fn is_interrupt_key(bytes: &[u8]) -> bool {
    interrupt_key(bytes).is_some()
}

/// Which interrupt key one input write is — see [`is_interrupt_key`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InterruptKey {
    Escape,
    CtrlC,
}

/// Whether `bytes` stops `agent`'s turn. Grok Build takes only Ctrl+C for
/// that: its Esc leaves a running turn running, and counting it would call
/// the turn over while it still works.
fn interrupts(agent: Option<crate::core::cli_agent::CLIAgent>, bytes: &[u8]) -> bool {
    match interrupt_key(bytes) {
        Some(InterruptKey::Escape) => agent != Some(crate::core::cli_agent::CLIAgent::Grok),
        Some(InterruptKey::CtrlC) => true,
        None => false,
    }
}

fn interrupt_key(bytes: &[u8]) -> Option<InterruptKey> {
    match bytes {
        b"\x1b" => return Some(InterruptKey::Escape),
        b"\x03" | b"\x1b[27;5;99~" => return Some(InterruptKey::CtrlC),
        _ => {}
    }
    let body = bytes
        .strip_prefix(b"\x1b[")
        .and_then(|b| b.strip_suffix(b"u"))
        .and_then(|b| std::str::from_utf8(b).ok())?;
    let mut fields = body.split(';');
    let code = fields
        .next()
        .and_then(|f| f.split(':').next())
        .and_then(|c| c.parse::<u32>().ok())?;
    let mut modifiers = fields.next().unwrap_or("1").split(':');
    let mods = modifiers
        .next()
        .and_then(|m| m.parse::<u32>().ok())
        .unwrap_or(1);
    let event = modifiers.next().map_or(Some(1), |e| e.parse::<u32>().ok());
    if event != Some(1) {
        return None;
    }
    // Caps Lock and Num Lock ride along in the mask without changing the key.
    const LOCKS: u32 = 64 | 128;
    let mods = mods.saturating_sub(1) & !LOCKS;
    match (code, mods) {
        (27, 0) => Some(InterruptKey::Escape),
        (99, 4) => Some(InterruptKey::CtrlC),
        _ => None,
    }
}

fn notify(st: &mut PaneState, msg: DaemonMsg) {
    if let Some(sub) = &st.subscriber {
        let _ = sub.send(msg.clone());
    }
    // Status traffic is charged the same budget as output. These messages are
    // small, but an agent pane emits AgentStatus often enough that an observer
    // which stopped draining would still queue without bound. Being over the
    // line already disqualifies it; the message is not sized individually.
    st.observers.retain(|obs| send_to_observer(obs, &msg, 0));
}

/// One message to an observer, within its budget. One past it is told why and
/// let go. Its sender was the stream's last, so the stream then ends, and the
/// client opens the pane again for a fresh replay instead of watching a
/// screen that will never move again.
fn send_to_observer(obs: &Observer, msg: &DaemonMsg, len: usize) -> bool {
    let replay_left = (obs.replay_bytes - obs.gate.drained_bytes.load(Ordering::SeqCst)).max(0);
    if obs.gate.queued_bytes() + len as i64 > OBSERVER_BUDGET + replay_left {
        let _ = obs.tx.send(DaemonMsg::Error(OBSERVER_BEHIND.to_string()));
        return false;
    }
    if obs.tx.send(msg.clone()).is_err() {
        return false;
    }
    obs.gate.add(len);
    true
}

/// Apply a resize to the pane's shared state: seal the replay ring's segment
/// and tell every connected client the new geometry.
///
/// The controller's `Size` echo has to be sent while the state lock is held —
/// output is fanned out under the same lock, so the frame lands in the stream
/// after every byte produced at the old size and before the repaint the PTY
/// emits once it is actually resized (which happens after the lock is
/// released). A client that speaks `FEATURE_RESIZE_ECHO` defers its grid
/// reflow to this marker instead of reflowing the moment its window changed:
/// the channel can hold megabytes of old-width output (the pane gate allows
/// 16 MiB), and reflowing ahead of it parsed old-width bytes into a new-width
/// grid, garbling the pane on maximize during a burst of output.
///
/// The marker is deliberately not airtight. Old-width bytes the reader thread
/// has read but not yet fanned out — and bytes still sitting in the kernel
/// pipe, which conhost keeps producing until it processes the resize — land
/// after the echo and parse at the new width. That residue is bounded by one
/// 64 KiB read plus the pipe, cannot be attributed to a geometry from here
/// (the bytes carry no tags and ConPTY emits no sync marker of its own), and
/// is the same ambiguity every ConPTY terminal accepts on a mid-output
/// resize. The echo exists to close the 16 MiB window, not that one.
fn resize_state(st: &mut PaneState, size: WinSize) {
    st.ring.resize(size);
    if let Some(sub) = &st.subscriber {
        let _ = sub.send(DaemonMsg::Size(size));
    }
    st.observers
        .retain(|obs| obs.tx.send(DaemonMsg::Size(size)).is_ok());
}

fn tell_observer(st: &mut PaneState, observer: u64, msg: DaemonMsg) {
    if let Some(obs) = st.observers.iter().find(|obs| obs.id == observer) {
        let _ = obs.tx.send(msg);
    }
}

fn tell_controller_lease(st: &PaneState) {
    if !st.lease_watch {
        return;
    }
    if let Some(sub) = &st.subscriber {
        let _ = sub.send(DaemonMsg::Lease(st.lease.as_ref().map(|l| l.by.clone())));
    }
}

/// An observer takes the pane at `size`, or changes the size it holds it at.
/// Returns the size to put the pty at, once the state lock is let go.
///
/// A second observer taking it over displaces the first, who is told, and the
/// size the desk asked for carries over, so ending the lease still restores
/// the desk rather than the first observer's size.
fn lease_take(st: &mut PaneState, observer: u64, size: WinSize, by: String) -> Option<WinSize> {
    if !st.observers.iter().any(|obs| obs.id == observer) {
        return None;
    }
    let desk = match st.lease.take() {
        Some(prev) => {
            if prev.observer != observer {
                tell_observer(st, prev.observer, DaemonMsg::Lease(None));
            }
            prev.desk
        }
        None => st.ring.size(),
    };
    st.lease = Some(SizeLease {
        observer,
        by: by.clone(),
        desk,
    });
    tell_controller_lease(st);
    // The observers see the pane at the leased size, sealed into the ring so
    // a replay does too. The controller keeps its grid and gets no Size: a
    // client that is told its pane changed size resizes back to fit its
    // window, and the two would take turns.
    st.ring.resize(size);
    st.observers
        .retain(|obs| obs.tx.send(DaemonMsg::Size(size)).is_ok());
    tell_observer(st, observer, DaemonMsg::Lease(Some(by)));
    Some(size)
}

/// Ends the lease, whoever holds it, and puts the pane back at the size the
/// desk last asked for. Returns that size for the pty, or `None` if there was
/// no lease.
fn lease_end(st: &mut PaneState) -> Option<WinSize> {
    let lease = st.lease.take()?;
    tell_observer(st, lease.observer, DaemonMsg::Lease(None));
    tell_controller_lease(st);
    resize_state(st, lease.desk);
    Some(lease.desk)
}

/// Ends the lease if `observer` holds it: it let go, or it went away.
fn lease_release(st: &mut PaneState, observer: u64) -> Option<WinSize> {
    if st.lease.as_ref()?.observer != observer {
        return None;
    }
    lease_end(st)
}

/// The controller's resize. Under a lease it is only remembered, for when the
/// lease ends, and echoed to the controller alone so it reflows its own grid.
/// Returns the size for the pty if it is to change now.
fn controller_resize(st: &mut PaneState, size: WinSize) -> Option<WinSize> {
    if let Some(lease) = &mut st.lease {
        lease.desk = size;
        if let Some(sub) = &st.subscriber {
            let _ = sub.send(DaemonMsg::Size(size));
        }
        return None;
    }
    resize_state(st, size);
    Some(size)
}

/// One gated message to the controller and to every observer.
///
/// A send error just means that client is gone; ignore it and let the next
/// attach install a new sender. Successful sends are counted against the
/// pane gate, and the connection's writer thread credits them back. Observers
/// each carry their own gate and their own budget: one that has stopped
/// draining is dropped rather than allowed to hold the pane's output forever.
fn fan_out_one(st: &mut PaneState, msg: DaemonMsg, len: usize, gate: &OutputGate) {
    if let Some(sub) = &st.subscriber {
        if sub.send(msg.clone()).is_ok() {
            gate.add(len);
        }
    }
    st.observers.retain(|obs| send_to_observer(obs, &msg, len));
}

/// Fan one PTY read out to the controller and every observer.
///
/// On the no-graphics fast path `frames` is empty and the whole passthrough
/// goes as a single `Output`. When a chunk carried graphics the frames are
/// forwarded in stream order instead, so an image lands at the same cursor cell
/// the sender drew it at. Each `Output` is gated on its own length; an image
/// frame is gated too (it rode the same PTY read); a delete is tiny and
/// ungated, matching the drain accounting in `server.rs`.
fn fan_out_output(st: &mut PaneState, bytes: &[u8], frames: Vec<GraphicsFrame>, gate: &OutputGate) {
    if frames.is_empty() {
        if !bytes.is_empty() {
            fan_out_one(st, DaemonMsg::Output(bytes.to_vec()), bytes.len(), gate);
        }
        return;
    }
    for frame in frames {
        match frame {
            GraphicsFrame::Output(b) => {
                if !b.is_empty() {
                    let len = b.len();
                    fan_out_one(st, DaemonMsg::Output(b), len, gate);
                }
            }
            GraphicsFrame::Image(frame) => {
                let len = frame.len();
                fan_out_one(st, DaemonMsg::Image(frame), len, gate);
            }
            // A placement is geometry only — the client already holds the pixels
            // — so it rides the stream like a delete rather than a frame: same
            // ordering guarantee, no pixel charge against the gate.
            GraphicsFrame::Place(frame) => {
                let len = frame.len();
                fan_out_one(st, DaemonMsg::PlaceImage(frame), len, gate);
            }
            // Ungated, and `notify` already holds observers to their budget.
            GraphicsFrame::Delete(sel) => notify(st, DaemonMsg::DeleteImage(sel)),
            // Clipboard writes are side effects for the controlling GUI only.
            // Observers must never overwrite their own machine's clipboard just
            // because they are watching this pane.
            GraphicsFrame::ClipboardWrite(frame) => {
                let len = frame.len();
                if let Some(sub) = &st.subscriber
                    && sub.send(DaemonMsg::ClipboardWrite(frame)).is_ok()
                {
                    gate.add(len);
                }
            }
        }
    }
}

enum PaneBackend {
    Pty(PtyBackend),
    NativeSsh(NativeSshBackend),
}

struct ForegroundProbes {
    /// The pty's foreground process group: one ioctl, cheap enough to ask on
    /// every read, and a change in it is what says the probes below would now
    /// answer differently.
    group: Box<dyn Fn() -> Option<i32> + Send>,
    remote: Box<dyn Fn() -> Option<RemoteContext> + Send>,
    agent: Box<dyn Fn() -> Option<Option<(crate::core::cli_agent::CLIAgent, Vec<String>)>> + Send>,
    cwd: Box<dyn Fn() -> Option<PathBuf> + Send>,
}

struct PtyBackend {
    /// Owns the PTY master until the pane is closed.
    ///
    /// Windows takes this value when the shell process exits. Dropping the
    /// ConPTY master calls `ClosePseudoConsole`, which closes the output side
    /// only after its pending bytes can be consumed by the dedicated reader.
    /// Keeping the slot optional lets that monitor end the stream without
    /// racing the reader for ownership of the exit notification.
    master: Arc<Mutex<Option<Box<dyn MasterPty + Send>>>>,
    child: Arc<Mutex<Box<dyn Child + Send + Sync>>>,
    #[cfg_attr(windows, allow(dead_code))]
    shell_pid: Option<u32>,
    integration_dir: Option<PathBuf>,
}

/// The pty half of a pane, before it is wired up: opened and spawned into by
/// [`DaemonPane::spawn`], inherited across an `exec` by [`DaemonPane::adopt`].
struct PtyParts {
    master: Box<dyn MasterPty + Send>,
    child: Arc<Mutex<Box<dyn Child + Send + Sync>>>,
    shell_pid: Option<u32>,
    integration_dir: Option<PathBuf>,
    reader_handle: Box<dyn Read + Send>,
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
}

struct NativeSshBackend {
    handle: Arc<crate::daemon::ssh::SshSessionHandle>,
    connection: crate::daemon::ssh::SharedConnection,
}

pub struct DaemonPane {
    pub id: u64,
    owner: Option<String>,
    backend: PaneBackend,
    /// The input side (keyboard input / pasted text): the PTY writer, or the
    /// native-SSH channel writer. Behind a `Mutex` because writes can arrive from
    /// different connection threads. `Arc`-shared so the reader thread can write
    /// kitty-graphics query replies (`\x1b_G…;OK\x1b\\`) back to the PTY inline
    /// with the sniff, without routing through `write_input`.
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    /// Set during teardown so the reader doesn't emit a spurious exit.
    shutting_down: Arc<AtomicBool>,
    gate: Arc<OutputGate>,
    state: Arc<Mutex<PaneState>>,
    reader: Mutex<Option<JoinHandle<()>>>,
    broker: Option<Arc<crate::daemon::ssh::PromptBroker>>,
}

struct DeathReporter {
    reported: AtomicBool,
    on_dead: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    exit_code: Mutex<Option<Box<dyn FnMut() -> Option<i32> + Send>>>,
}

impl DeathReporter {
    fn new(on_dead: impl FnOnce() + Send + 'static) -> Self {
        Self {
            reported: AtomicBool::new(false),
            on_dead: Mutex::new(Some(Box::new(on_dead))),
            exit_code: Mutex::new(None),
        }
    }

    fn probe_exit_code(&self, probe: impl FnMut() -> Option<i32> + Send + 'static) {
        *self.exit_code.lock().unwrap() = Some(Box::new(probe));
    }

    #[cfg(windows)]
    fn has_reported(&self) -> bool {
        self.reported.load(Ordering::SeqCst)
    }

    fn report(&self, state: &Mutex<PaneState>, shutting_down: &AtomicBool) {
        if self.reported.swap(true, Ordering::SeqCst) {
            return;
        }
        let code = self
            .exit_code
            .lock()
            .unwrap()
            .as_mut()
            .and_then(|probe| probe());
        let mut st = state.lock().unwrap();
        st.alive = false;
        st.exit_code = code;
        let pane = st.id;
        log::info!(
            "pane {pane} exited; exit_code={code:?} shutdown_requested={}",
            shutting_down.load(Ordering::SeqCst)
        );
        if shutting_down.load(Ordering::SeqCst) {
            drop(st);
            crate::core::machine::observe_pane(pane, |p| p.live = false);
            return;
        }
        let subscribed = st.subscriber.is_some();
        drop_agent_prompt(&mut st);
        notify(&mut st, DaemonMsg::Exited { code });
        drop(st);
        crate::core::machine::observe_pane(pane, |p| p.live = false);
        if subscribed {
            return;
        }
        if let Some(on_dead) = self.on_dead.lock().unwrap().take() {
            on_dead();
        }
    }
}

/// Releases the PTY master without holding its slot mutex during destruction.
///
/// `ClosePseudoConsole` may wait while the output pipe is drained, and the same
/// slot is what `resize` locks. Dropping the master only after releasing the
/// mutex keeps a concurrent resize from parking behind a close that is itself
/// waiting on the reader.
#[cfg(windows)]
fn close_pty_master(master: &Mutex<Option<Box<dyn MasterPty + Send>>>) {
    let owned = master.lock().ok().and_then(|mut slot| slot.take());
    drop(owned);
}

/// How long the Windows exit monitor lets the reader announce the death on its
/// own before doing it itself.
///
/// The reader is the better reporter: it publishes `Exited` only after it has
/// forwarded every byte that preceded EOF, which is what keeps a short-lived
/// command's final frame ahead of its exit. But EOF is not guaranteed. A
/// grandchild that inherited the ConPTY output pipe holds it open after the
/// shell is gone — `cmd /c start …` is enough — and `ClosePseudoConsole` then
/// never completes. Without this window such a pane would read as alive
/// forever to every attached client.
#[cfg(windows)]
const EXIT_DRAIN_WINDOW: Duration = Duration::from_secs(2);

#[cfg(windows)]
const EXIT_DRAIN_POLL: Duration = Duration::from_millis(10);

/// Releases the pseudoconsole, then reports the pane's death — preferring the
/// reader's EOF-ordered report and falling back to its own after `window`.
///
/// Must run on a background thread: both halves block.
#[cfg(windows)]
fn drain_then_report(
    master: Arc<Mutex<Option<Box<dyn MasterPty + Send>>>>,
    state: Arc<Mutex<PaneState>>,
    shutting_down: Arc<AtomicBool>,
    death: Arc<DeathReporter>,
    window: Duration,
) {
    // `ClosePseudoConsole` can block until the reader drains the pipe, so it
    // cannot run on the thread that owns the deadline below.
    std::thread::Builder::new()
        .name("tty7-daemon-pane-pty-close".to_string())
        .spawn(move || close_pty_master(&master))
        .expect("spawn daemon pane pty close thread");

    let deadline = std::time::Instant::now() + window;
    while !death.has_reported() && std::time::Instant::now() < deadline {
        std::thread::sleep(EXIT_DRAIN_POLL);
    }
    // `DeathReporter` is idempotent, so this is a no-op whenever the reader
    // already got there — which is the ordinary case.
    death.report(&state, &shutting_down);
}

/// One out-of-band frame the reader forwards to the subscriber, kept in stream
/// order so a kitty image lands at the cursor cell the sender drew it at: a chunk
/// carrying graphics splits into `Output` runs interleaved with `Image`/`Delete`
/// frames, and they must reach the client in that same order. `Output` becomes a
/// `DaemonMsg::Output`, `Image` an encoded image frame, `Delete` a compact
/// selector — see the reader loop's `sniff` handling.
enum GraphicsFrame {
    Output(Vec<u8>),
    Image(Vec<u8>),
    Delete(Vec<u8>),
    Place(Vec<u8>),
    ClipboardWrite(Vec<u8>),
}

/// Queue an encoded image frame for the subscriber, dropping any frame larger
/// than [`MAX_FRAME`]. The writer's `write_frame` rejects an oversize payload
/// with an error the writer loop treats as *fatal* — it would tear the client
/// off an otherwise-healthy pane. A single image that won't fit is not worth
/// that: drop it here so the rest of the stream keeps flowing. The inline
/// `t=d` path is bounded by `MAX_TRANSMISSION_BASE64` but that still admits
/// ~72 MiB of raw pixels, and the local shm/file path has no cap of its own,
/// so both can land here over the limit.
fn push_image_frame(frames: &mut Vec<GraphicsFrame>, frame: Vec<u8>) {
    if frame.len() <= MAX_FRAME {
        frames.push(GraphicsFrame::Image(frame));
    }
}

fn process_graphics_output(
    sniffed: Sniffed<'_>,
    ordered: bool,
    pass: &mut Vec<u8>,
    frames: &mut Vec<GraphicsFrame>,
    writer: &Arc<Mutex<Box<dyn Write + Send>>>,
) {
    match sniffed {
        Sniffed::Plain(bytes) => {
            pass.extend_from_slice(bytes);
            if ordered && !bytes.is_empty() {
                frames.push(GraphicsFrame::Output(bytes.to_vec()));
            }
        }
        Sniffed::Segments(segments) => {
            for segment in segments {
                match segment {
                    Segment::Output(bytes) => {
                        pass.extend_from_slice(&bytes);
                        frames.push(GraphicsFrame::Output(bytes));
                    }
                    Segment::Query(reply) => {
                        if let Ok(mut writer) = writer.lock() {
                            let _ = writer.write_all(&reply);
                            let _ = writer.flush();
                        }
                    }
                    Segment::Image(image) => {
                        push_image_frame(frames, image.encode_frame());
                    }
                    Segment::ImageFromMedium(transfer) => {
                        if let Some(image) = transfer.resolve() {
                            push_image_frame(frames, image.encode_frame());
                        }
                    }
                    Segment::Delete(delete) => {
                        frames.push(GraphicsFrame::Delete(delete.encode()));
                    }
                    Segment::Place(placement) => {
                        frames.push(GraphicsFrame::Place(placement.encode_frame()));
                    }
                }
            }
        }
    }
}

/// Strip OSC 5522 clipboard writes and Kitty graphics out of one PTY read
/// before anything else sees it. On the common path the original slice is
/// borrowed unchanged; protocol payloads are decoded into out-of-band frames
/// and do not enter the text replay ring; graphics frames are retained separately.
///
/// `frames` receives the ordered list of out-of-band frames to forward *in
/// stream position*: a kitty image anchors to the cursor cell as it stood when
/// its command appeared, so the client must apply the text before an image,
/// then the image, then the text after it, in that order. On the no-graphics
/// fast path `frames` stays empty and the whole chunk is sent as one `Output`;
/// only a chunk with graphics splits into interleaved frames.
fn lift_out_of_band<'a>(
    raw: &'a [u8],
    clipboard: &mut ClipboardSniffer,
    graphics: &mut GraphicsSniffer,
    has_controller: bool,
    writer: &Arc<Mutex<Box<dyn Write + Send>>>,
    frames: &mut Vec<GraphicsFrame>,
) -> std::borrow::Cow<'a, [u8]> {
    match clipboard.sniff(raw) {
        ClipboardSniffed::Plain(b) => match graphics.sniff(b) {
            Sniffed::Plain(b) => std::borrow::Cow::Borrowed(b),
            sniffed @ Sniffed::Segments(_) => {
                let mut pass = Vec::new();
                process_graphics_output(sniffed, false, &mut pass, frames, writer);
                std::borrow::Cow::Owned(pass)
            }
        },
        ClipboardSniffed::Segments(segs) => {
            let mut pass = Vec::new();
            for seg in segs {
                match seg {
                    ClipboardSegment::Output(b) => {
                        let sniffed = graphics.sniff(&b);
                        process_graphics_output(sniffed, true, &mut pass, frames, writer);
                    }
                    ClipboardSegment::Event(ClipboardEvent::Reply(reply)) => {
                        if let Ok(mut w) = writer.lock() {
                            let _ = w.write_all(&reply);
                            let _ = w.flush();
                        }
                    }
                    ClipboardSegment::Event(ClipboardEvent::Write(write)) => {
                        if has_controller {
                            frames.push(GraphicsFrame::ClipboardWrite(write.encode_frame()));
                        } else if let Ok(mut w) = writer.lock() {
                            let reply =
                                crate::core::clipboard::response(write.id.as_deref(), "EBUSY");
                            let _ = w.write_all(&reply);
                            let _ = w.flush();
                        }
                    }
                }
            }
            std::borrow::Cow::Owned(pass)
        }
    }
}

/// A live pane, reduced to what survives an `exec` plus what has to be written
/// down because it does not.
///
/// The descriptor number and the child pid are the half the kernel keeps for
/// us. Everything else here was in memory, and memory is exactly what `exec`
/// replaces — so a pane's screen, its cwd, its prompt state and its agent are
/// carried across by hand or not at all. See `daemon::handoff`.
#[cfg(unix)]
pub struct Carried {
    pub id: u64,
    pub owner: Option<String>,
    pub master_fd: std::os::fd::RawFd,
    pub child_pid: u32,
    pub integration_dir: Option<PathBuf>,
    pub size: WinSize,
    pub ring: Vec<crate::daemon::scrollback::Segment>,
    pub cwd: Option<PathBuf>,
    pub osc_title: Option<String>,
    /// What the pane is running. Nothing on the other side of the exec can work
    /// it out again — the command line belongs to a child this image never
    /// spawned — so a handoff that dropped it would leave the tree naming no
    /// shell for a pane that plainly has one.
    pub shell_spec: Option<ShellSpec>,
    pub shell_active: bool,
    pub at_prompt: bool,
    pub last_exit: Option<i32>,
    pub remote: Option<RemoteContext>,
    pub agent: Option<crate::core::cli_agent::CLIAgent>,
    pub agent_argv: Option<Vec<String>>,
    pub agent_session: Option<crate::core::cli_agent::AgentSessionState>,
    /// The modes the ring dropped off its front, as bytes that switch them
    /// back on. A program sets them once at startup, so after an `exec` a
    /// long-running TUI would otherwise lose its alternate screen, mouse, 2031
    /// and kitty keyboard flags for good.
    pub head_modes: Option<Vec<u8>>,
}

/// A pty master this process inherited from its own previous image.
///
/// `portable-pty` can only hand out a master it opened, and after an `exec`
/// there is nothing left of the one it opened except the descriptor number. The
/// operations a pane actually performs on a master are few enough — resize, ask
/// the size, clone a reader, take a writer, ask which process group is in the
/// foreground — and all of them are ioctls on that descriptor.
#[cfg(unix)]
struct AdoptedMaster {
    fd: std::os::fd::OwnedFd,
}

#[cfg(unix)]
impl AdoptedMaster {
    fn from_fd(fd: std::os::fd::RawFd) -> anyhow::Result<Self> {
        use std::os::fd::FromRawFd as _;

        // A descriptor that no longer refers to a terminal is one the previous
        // image did not really hold — a number reused after a close, or a blob
        // that named the wrong one. Adopting it would produce a pane whose
        // every ioctl fails in a different way; refusing produces a pane that
        // is simply gone, which is a thing the client already handles.
        if unsafe { libc::isatty(fd) } != 1 {
            anyhow::bail!("descriptor {fd} is not a terminal");
        }
        // Crossing the exec required stripping close-on-exec; being across is
        // when it goes back on. Children this daemon spawns from here — shells,
        // `lsof`, ssh transports — must not inherit another pane's master: a
        // child holding one keeps the pty open after this pane closes it, and
        // the hangup the shell should see never comes.
        if let Err(e) = crate::daemon::handoff::close_on_exec_again(fd) {
            log::warn!("could not restore close-on-exec on adopted pty {fd}: {e}");
        }
        Ok(Self {
            fd: unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) },
        })
    }

    fn dup(&self) -> std::io::Result<std::fs::File> {
        Ok(std::fs::File::from(self.fd.try_clone()?))
    }
}

#[cfg(unix)]
impl MasterPty for AdoptedMaster {
    fn resize(&self, size: PtySize) -> anyhow::Result<()> {
        use std::os::fd::AsRawFd as _;

        let ws = libc::winsize {
            ws_row: size.rows,
            ws_col: size.cols,
            ws_xpixel: size.pixel_width,
            ws_ypixel: size.pixel_height,
        };
        if unsafe { libc::ioctl(self.fd.as_raw_fd(), libc::TIOCSWINSZ, &ws as *const _) } != 0 {
            anyhow::bail!("TIOCSWINSZ failed: {}", std::io::Error::last_os_error());
        }
        Ok(())
    }

    fn get_size(&self) -> anyhow::Result<PtySize> {
        use std::os::fd::AsRawFd as _;

        let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
        if unsafe { libc::ioctl(self.fd.as_raw_fd(), libc::TIOCGWINSZ, &mut ws as *mut _) } != 0 {
            anyhow::bail!("TIOCGWINSZ failed: {}", std::io::Error::last_os_error());
        }
        Ok(PtySize {
            rows: ws.ws_row,
            cols: ws.ws_col,
            pixel_width: ws.ws_xpixel,
            pixel_height: ws.ws_ypixel,
        })
    }

    fn try_clone_reader(&self) -> anyhow::Result<Box<dyn Read + Send>> {
        Ok(Box::new(self.dup()?))
    }

    /// Deliberately a plain `File`, unlike the writer `portable-pty` hands out:
    /// that one sends EOF to the shell when it is dropped. Correct for a pty
    /// whose pane is being closed, wrong for one whose pane is only changing
    /// which program serves it.
    fn take_writer(&self) -> anyhow::Result<Box<dyn Write + Send>> {
        Ok(Box::new(self.dup()?))
    }

    fn as_raw_fd(&self) -> Option<std::os::fd::RawFd> {
        use std::os::fd::AsRawFd as _;
        Some(self.fd.as_raw_fd())
    }

    fn process_group_leader(&self) -> Option<libc::pid_t> {
        use std::os::fd::AsRawFd as _;
        match unsafe { libc::tcgetpgrp(self.fd.as_raw_fd()) } {
            pid if pid > 0 => Some(pid),
            _ => None,
        }
    }
}

/// A child this process inherited from its own previous image.
///
/// Still genuinely our child — `exec` keeps the process, so the kernel's
/// parent-child bookkeeping is untouched and `waitpid` works. What was lost is
/// the `Child` value that knew how to ask.
#[cfg(unix)]
#[derive(Debug)]
struct AdoptedChild {
    pid: libc::pid_t,
    exited: Option<portable_pty::ExitStatus>,
}

#[cfg(unix)]
impl AdoptedChild {
    fn new(pid: u32) -> Self {
        Self {
            pid: pid as libc::pid_t,
            exited: None,
        }
    }

    fn reap(&mut self, flags: libc::c_int) -> std::io::Result<Option<portable_pty::ExitStatus>> {
        if let Some(status) = &self.exited {
            return Ok(Some(status.clone()));
        }
        let mut raw: libc::c_int = 0;
        let seen = unsafe { libc::waitpid(self.pid, &mut raw, flags) };
        if seen == 0 {
            return Ok(None);
        }
        if seen < 0 {
            let e = std::io::Error::last_os_error();
            // ECHILD means someone already reaped it, or it was never ours.
            // Either way there is no status left to collect and no point in
            // asking again — reporting an exit of zero is what an unknown but
            // finished child amounts to.
            if e.raw_os_error() == Some(libc::ECHILD) {
                let status = portable_pty::ExitStatus::with_exit_code(0);
                self.exited = Some(status.clone());
                return Ok(Some(status));
            }
            return Err(e);
        }
        let code = if libc::WIFEXITED(raw) {
            libc::WEXITSTATUS(raw) as u32
        } else if libc::WIFSIGNALED(raw) {
            128 + libc::WTERMSIG(raw) as u32
        } else {
            0
        };
        let status = portable_pty::ExitStatus::with_exit_code(code);
        self.exited = Some(status.clone());
        Ok(Some(status))
    }
}

#[cfg(unix)]
impl portable_pty::Child for AdoptedChild {
    fn try_wait(&mut self) -> std::io::Result<Option<portable_pty::ExitStatus>> {
        self.reap(libc::WNOHANG)
    }

    fn wait(&mut self) -> std::io::Result<portable_pty::ExitStatus> {
        loop {
            if let Some(status) = self.reap(0)? {
                return Ok(status);
            }
        }
    }

    fn process_id(&self) -> Option<u32> {
        Some(self.pid as u32)
    }
}

#[cfg(unix)]
#[derive(Debug)]
struct AdoptedKiller {
    pid: libc::pid_t,
}

#[cfg(unix)]
impl portable_pty::ChildKiller for AdoptedChild {
    fn kill(&mut self) -> std::io::Result<()> {
        AdoptedKiller { pid: self.pid }.kill()
    }

    fn clone_killer(&self) -> Box<dyn portable_pty::ChildKiller + Send + Sync> {
        Box::new(AdoptedKiller { pid: self.pid })
    }
}

#[cfg(unix)]
impl portable_pty::ChildKiller for AdoptedKiller {
    fn kill(&mut self) -> std::io::Result<()> {
        if unsafe { libc::kill(self.pid, libc::SIGKILL) } != 0 {
            let e = std::io::Error::last_os_error();
            // Already gone is the outcome kill was asked for.
            if e.raw_os_error() != Some(libc::ESRCH) {
                return Err(e);
            }
        }
        Ok(())
    }

    fn clone_killer(&self) -> Box<dyn portable_pty::ChildKiller + Send + Sync> {
        Box::new(AdoptedKiller { pid: self.pid })
    }
}

/// The screen a restored pane opens with.
///
/// `segments` is what some earlier pane — the one this one replaces after a
/// daemon died without handing off — last had on it. `banner` is the sentence
/// that says so, supplied by the client because the daemon has no locale of its
/// own. Both are decoration over a shell that is unambiguously new: nothing
/// here revives a process.
pub struct Restore {
    pub segments: Vec<crate::daemon::scrollback::Segment>,
    pub banner: Option<String>,
    /// The pane's last OSC title, carried beside the bytes rather than in them:
    /// the OSC that set it was usually emitted screens ago and trimmed out of
    /// the capped snapshot, so replaying the segments alone brings the screen
    /// back under the default name.
    pub title: Option<String>,
}

/// The OSC that puts a restored pane's title back.
///
/// BEL-terminated rather than ST so the sequence contains no ESC of its own,
/// and the title is stripped of control bytes — a BEL or ESC inside it would
/// end the sequence early and leak the rest into the terminal as input.
pub fn retitle(title: &str) -> Vec<u8> {
    let mut out = b"\x1b]0;".to_vec();
    out.extend(
        title
            .chars()
            .filter(|c| !c.is_control())
            .collect::<String>()
            .as_bytes(),
    );
    out.push(0x07);
    out
}

/// The bytes that separate restored output from the new shell's own.
///
/// The resets are not cosmetic. A snapshot is trimmed at the front, so it can
/// begin in the middle of anything: an SGR run whose reset was cut, a hidden
/// cursor, a disabled autowrap, an alternate screen whose `?1049h` survived but
/// whose `?1049l` never came because the daemon died while `vim` was open.
/// Replaying that leaves the emulator in a state the incoming shell did not ask
/// for and cannot see. Leaving the alternate screen also does the useful thing
/// in the common case: the primary buffer still holds the pre-`vim` scrollback
/// from earlier in the same snapshot.
///
/// The same argument reaches further than the four resets it started with, and
/// [`INPUT_MODE_RESETS`] is the rest of it: a snapshot that ends inside a
/// full-screen program replays that program's `?1002h` and nothing to undo it,
/// and the emulator then reports every pointer move into a shell that never
/// asked (#850).
///
/// On Windows it ends by scrolling the restored screen out of the viewport
/// ([`SCROLL_RESTORED_AWAY`]), which is a correctness requirement rather than a
/// matter of taste — see that constant.
pub fn restore_preamble(banner: Option<&str>) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"\x1b[?1049l\x1b[?25h\x1b[?7h\x1b[0m");
    out.extend_from_slice(INPUT_MODE_RESETS);
    if let Some(banner) = banner.map(str::trim).filter(|b| !b.is_empty()) {
        out.extend_from_slice(b"\r\n\x1b[2m\xe2\x94\x80\xe2\x94\x80 ");
        // A newline inside the banner would be a client writing multiple lines
        // through a one-line hole; the rest of the sequence assumes one line.
        out.extend_from_slice(banner.replace(['\r', '\n'], " ").as_bytes());
        out.extend_from_slice(b" \xe2\x94\x80\xe2\x94\x80\x1b[0m\r\n");
    }
    if cfg!(windows) {
        out.extend_from_slice(SCROLL_RESTORED_AWAY);
    }
    out
}

/// Turn off every mode that makes a terminal *send* bytes on its own, or encode
/// keys in a way the incoming shell cannot read.
///
/// A restored pane is a snapshot of a dead process replayed at a brand-new
/// shell. The process that switched these on was killed by a hangup with no
/// grace period, so it never emitted its own `l` counterparts, and the snapshot
/// was photographed before it could have anyway. What is left is a byte stream
/// whose last word on mouse reporting is "on", replayed verbatim into an
/// emulator that obeys it: the pointer crossing the pane types SGR reports into
/// the shell's line, and the line grows for as long as the pointer is there
/// (#850).
///
/// Unconditional on purpose. The state to land in is not "whatever the dead
/// program had" but a constant — the new shell asked for none of these, and it
/// is not running yet, so there is nothing here to preserve. Switching off a
/// mode that is already off is a no-op in every emulator, which makes the blunt
/// version the one that cannot fail: a fold over the snapshot's bytes that
/// misreads one sequence leaves the mode on and the bug exactly as it is today.
///
/// - `9`/`1000`/`1002`/`1003` are the mouse reporting level, `1005`/`1006`/
///   `1015`/`1016` its encodings. Our own emulator knows `1000`, `1002`, `1003`,
///   `1005` and `1006` and ignores the rest; `9`, `1015` and `1016` are here for
///   the terminals downstream of a CLI consumer replaying the same ring, which
///   do know them.
/// - `1004` is focus reporting — the other mode that makes the terminal write
///   into the pty unprompted, on every window activation. `2031` is the same
///   for a theme change.
/// - `2004` is bracketed paste: a paste into a shell that does not know the
///   protocol arrives with `ESC[200~` typed around it.
/// - `1` is DECCKM, which sends the arrow keys as `ESC O A` instead of `ESC[A`.
/// - `CSI = 0 ; 1 u` sets the kitty keyboard flags in effect to none. It
///   leaves their stacks alone — no sequence clears those — so a pop could
///   still bring a dead program's flags back; the new shell's first prompt
///   mark is what clears the stacks (`Term::reset_keyboard_modes` in the
///   client, `TerminalModes` here).
///
/// Deliberately absent: `1007` (alternate scroll), which this emulator has *on*
/// by default, so clearing it would walk away from the default rather than back
/// to it; and `2026` (synchronised update), which the client's processor closes
/// out itself the moment a replayed frame ends inside one.
pub const INPUT_MODE_RESETS: &[u8] = b"\x1b[?9l\x1b[?1000l\x1b[?1002l\x1b[?1003l\
\x1b[?1005l\x1b[?1006l\x1b[?1015l\x1b[?1016l\x1b[?1004l\x1b[?2031l\x1b[?2004l\x1b[?1l\x1b[=0;1u";

/// Push the restored screen into the client's scrollback and put the cursor
/// back at the top-left, so the incoming shell starts on a blank viewport.
///
/// A pty on unix hands the terminal a stream; a ConPTY hands it a *rendering of
/// a screen buffer it owns*. That buffer starts blank with its cursor at the
/// top-left, and conhost addresses it absolutely: PSReadLine redrawing the line
/// being typed emits `ESC[6;20H`, meaning row 6 of conhost's buffer, and every
/// frame conhost paints is positioned the same way. Those row numbers are only
/// correct if the client's viewport is conhost's buffer, row for row.
///
/// Restored output breaks exactly that. It is output conhost never produced and
/// knows nothing about, so leaving it on screen puts the shell's first prompt
/// some rows below where conhost believes it is, and the first keystroke
/// repaints the input line *over the restored text* — the prompt stops
/// responding and the old screen fills with fragments of what is being typed.
/// Nothing the client can do fixes that after the fact: the offset is not a
/// constant (the screen scrolls) and it would have to be unpicked from every
/// absolute address in the stream.
///
/// So the restored screen goes where it can be kept without claiming a row:
/// `ESC[2J` on the primary screen scrolls the viewport into history rather than
/// erasing it, so it is a scroll away, and `ESC[H` leaves the cursor where a
/// fresh ConPTY expects to find it.
///
/// Not done on unix, where the shell positions itself relatively and the
/// restored screen can simply stay where the user can see it.
pub const SCROLL_RESTORED_AWAY: &[u8] = b"\x1b[2J\x1b[H";

impl DaemonPane {
    pub fn spawn(
        id: u64,
        cwd: Option<PathBuf>,
        size: WinSize,
        shell: Option<ShellSpec>,
        owner: Option<String>,
        workspace: Option<String>,
        restore: Option<Restore>,
        allow_remote_clipboard_write: bool,
        on_dead: impl FnOnce() + Send + 'static,
    ) -> anyhow::Result<Arc<Self>> {
        let pty_size = pty_size(size);

        // Before the shell exists, not after: a ConPTY child inherits the
        // "ignore Ctrl+C" state of whoever created it, and the daemon can be
        // carrying it from its own launch. Leaving it on costs the pane every
        // Ctrl+C it will ever be sent (#451, #314).
        #[cfg(windows)]
        crate::daemon::winproc::allow_ctrl_c_in_children();

        let pair = native_pty_system().openpty(pty_size)?;
        let spawn = build_spawn_config(id, cwd, shell, workspace.as_deref())?;

        let child = pair.slave.spawn_command(spawn.cmd)?;
        let shell_pid = child.process_id();
        log::info!("pane {id} child started; child_pid={shell_pid:?}");
        let child = Arc::new(Mutex::new(child));

        drop(pair.slave);

        let reader_handle = pair.master.try_clone_reader()?;
        let writer = Arc::new(Mutex::new(pair.master.take_writer()?));

        let (ring, restored_title) = match restore {
            Some(restore) => {
                let mut ring = ReplayRing::seeded(restore.segments, size);
                if let Some(title) = restore.title.as_deref() {
                    ring.append(&retitle(title));
                }
                ring.append(&restore_preamble(restore.banner.as_deref()));
                (ring, restore.title)
            }
            None => (ReplayRing::new(size), None),
        };

        Ok(Self::over_pty(
            PtyParts {
                master: pair.master,
                child,
                shell_pid,
                integration_dir: spawn.integration_dir,
                reader_handle,
                writer,
            },
            PaneState {
                id,
                ring,
                subscriber: None,
                subscriber_epoch: 0,
                allow_remote_clipboard_write,
                clipboard_write_from_spec: None,
                observers: Vec::new(),
                observer_seq: 0,
                lease: None,
                lease_watch: false,
                cwd: spawn.initial_cwd,
                osc_title: restored_title,
                shell: ShellState::default(),
                remote_prompt_seen: false,
                ssh_phase: None,
                modes: TerminalModes::default(),
                shell_spec: spawn.shell.clone(),
                remote: spawn.remote.clone(),
                agent: None,
                agent_session: None,
                agent_argv: None,
                agent_clock: AgentClock::default(),
                alive: true,
                exit_code: None,
                last_redraw_nudge: None,
            },
            owner,
            on_dead,
        ))
    }

    /// Wire a pty, a child and a starting state into a running pane.
    ///
    /// Shared by the two ways a pty-backed pane comes to exist — one that opens
    /// a pty and starts a shell in it, and one that inherits both from the
    /// image it replaced. Everything below this line is identical for them, and
    /// it is the part where getting it subtly wrong shows up as a pane that
    /// never reports its death or never sees its own output.
    fn over_pty(
        parts: PtyParts,
        state: PaneState,
        owner: Option<String>,
        on_dead: impl FnOnce() + Send + 'static,
    ) -> Arc<Self> {
        let PtyParts {
            master,
            child,
            shell_pid,
            integration_dir,
            reader_handle,
            writer,
        } = parts;

        let id = state.id;
        let state = Arc::new(Mutex::new(state));
        let shutting_down = Arc::new(AtomicBool::new(false));
        let gate = Arc::new(OutputGate::new());
        let master = Arc::new(Mutex::new(Some(master)));

        let pane = Arc::new(Self {
            id,
            owner,
            backend: PaneBackend::Pty(PtyBackend {
                master: master.clone(),
                child: child.clone(),
                shell_pid,
                integration_dir,
            }),
            writer: writer.clone(),
            shutting_down: shutting_down.clone(),
            gate: gate.clone(),
            state: state.clone(),
            reader: Mutex::new(None),
            broker: None,
        });

        let death = Arc::new(DeathReporter::new(on_dead));
        death.probe_exit_code({
            let child = child.clone();
            move || {
                let deadline = std::time::Instant::now() + EXIT_CODE_PROBE_WINDOW;
                loop {
                    // try_lock, never lock: DaemonPane::drop holds this very
                    // mutex across a blocking child.wait(), and this probe runs
                    // on the reader thread on its way to announcing the death.
                    // Blocking for the lock would park the Exited notification
                    // behind a wait() with no bound of its own; the deadline
                    // below is the only thing clients should ever wait on.
                    if let Ok(mut child) = child.try_lock() {
                        match child.try_wait() {
                            Ok(Some(status)) => return Some(status.exit_code() as i32),
                            Ok(None) => {}
                            Err(_) => return None,
                        }
                    }
                    if std::time::Instant::now() >= deadline {
                        return None;
                    }
                    std::thread::sleep(EXIT_CODE_PROBE_INTERVAL);
                }
            }
        });

        #[cfg(windows)]
        Self::spawn_exit_monitor(
            shell_pid,
            master.clone(),
            state.clone(),
            pane.shutting_down.clone(),
            death.clone(),
        );

        let fg_master = master.clone();
        let group_master = master.clone();
        let remote_master = master.clone();
        let agent_master = master.clone();
        let cwd_master = master.clone();
        let reader = Self::spawn_reader(
            state,
            shutting_down,
            gate,
            reader_handle,
            writer.clone(),
            move || foreground_command_running(&fg_master, shell_pid),
            ForegroundProbes {
                group: Box::new(move || pty_foreground_pgid(&group_master)),
                remote: Box::new(move || foreground_remote_context(&remote_master)),
                agent: Box::new(move || foreground_agent(&agent_master)),
                cwd: Box::new(move || foreground_cwd(&cwd_master, shell_pid)),
            },
            death,
        );
        *pane.reader.lock().unwrap() = Some(reader);

        pane
    }

    /// Reduce a live pane to what can be handed to another program image.
    ///
    /// Nothing is taken: the descriptor number is copied out, not the
    /// descriptor, and the pane keeps serving exactly as before. That is what
    /// lets the caller stage a whole handoff and then abandon it — an `exec`
    /// that fails costs a log line, not a machine's worth of shells.
    ///
    /// `None` for a native-SSH pane. Its session lives in this process's
    /// memory, not in a descriptor, and no amount of copying descriptor numbers
    /// would let the new image speak on the wire the old one had encrypted.
    #[cfg(unix)]
    pub fn carry(&self) -> Option<crate::daemon::pane::Carried> {
        let PaneBackend::Pty(pty) = &self.backend else {
            return None;
        };
        let master_fd = pty
            .master
            .lock()
            .ok()?
            .as_ref()
            .and_then(|master| master.as_raw_fd())?;
        let st = self.state.lock().unwrap();
        Some(Carried {
            id: self.id,
            owner: self.owner.clone(),
            master_fd,
            child_pid: pty.shell_pid?,
            integration_dir: pty.integration_dir.clone(),
            size: st.ring.tail_size(),
            ring: st.ring.snapshot(),
            cwd: st.cwd.clone(),
            osc_title: st.osc_title.clone(),
            shell_spec: st.shell_spec.clone(),
            shell_active: st.shell.active,
            at_prompt: st.shell.at_prompt,
            last_exit: st.shell.last_exit_code,
            remote: st.remote.clone(),
            agent: st.agent,
            agent_argv: st.agent_argv.clone(),
            agent_session: st.agent_session.clone(),
            head_modes: st.ring.head_modes.restore_bytes(),
        })
    }

    /// Rebuild a pane around a pty this process already holds.
    ///
    /// The descriptor and the child pid came through an `exec`, so both are
    /// still ours in the only sense that matters: the kernel still has us down
    /// as the pty's owner and the shell's parent. What is gone is everything
    /// that was in memory, which is why the ring and the pane's status come
    /// back from the handoff blob rather than from the shell.
    #[cfg(unix)]
    pub fn adopt(
        carried: crate::daemon::pane::Carried,
        on_dead: impl FnOnce() + Send + 'static,
    ) -> anyhow::Result<Arc<Self>> {
        let master = AdoptedMaster::from_fd(carried.master_fd)?;
        let reader_handle = master.try_clone_reader()?;
        let writer = Arc::new(Mutex::new(master.take_writer()?));
        let shell_pid = carried.child_pid;
        // The size the pty is actually at is the kernel's to answer, and it is
        // the truth: nobody resized it while we were not running. The carried
        // size only says where the ring's tail was cut.
        let size = master
            .get_size()
            .map(|s| WinSize {
                cols: s.cols,
                rows: s.rows,
                cell_w: carried.size.cell_w,
                cell_h: carried.size.cell_h,
            })
            .unwrap_or(carried.size);

        let (mut ring, modes) =
            ReplayRing::adopted(carried.ring, size, carried.head_modes.as_deref());
        // Not a restore banner: nothing was lost, so there is nothing to
        // announce and nothing to reset. The shell below these bytes is the
        // same shell that wrote them.
        ring.resize(size);

        Ok(Self::over_pty(
            PtyParts {
                master: Box::new(master),
                child: Arc::new(Mutex::new(Box::new(AdoptedChild::new(shell_pid)))),
                shell_pid: Some(shell_pid),
                integration_dir: carried.integration_dir,
                reader_handle,
                writer,
            },
            PaneState {
                id: carried.id,
                ring,
                subscriber: None,
                subscriber_epoch: 0,
                allow_remote_clipboard_write: false,
                clipboard_write_from_spec: None,
                observers: Vec::new(),
                observer_seq: 0,
                lease: None,
                lease_watch: false,
                cwd: carried.cwd,
                osc_title: carried.osc_title,
                shell_spec: carried.shell_spec,
                shell: ShellState {
                    active: carried.shell_active,
                    at_prompt: carried.at_prompt,
                    last_exit_code: carried.last_exit,
                    command: None,
                    // Not carried: the handoff record is a wire format shared
                    // with older images, and a pane mid-`ssh` that comes back
                    // claiming a prompt it cannot vouch for would be worse
                    // than one that says it does not know. It re-latches on
                    // the far side's next prompt.
                    mark_at_prompt: false,
                },
                remote_prompt_seen: false,
                ssh_phase: None,
                modes,
                remote: carried.remote,
                agent: carried.agent,
                agent_session: carried.agent_session,
                agent_argv: carried.agent_argv,
                agent_clock: AgentClock::default(),
                alive: true,
                exit_code: None,
                last_redraw_nudge: None,
            },
            carried.owner,
            on_dead,
        ))
    }

    /// A pane bridged to a shell channel on `spec`'s host.
    ///
    /// `remote_start_dir` is a directory on that host for the shell to start
    /// in. The pane's own `cwd` is deliberately left unknown until the far
    /// shell reports one: the `cd` that takes it there can quietly fail, and a
    /// guess recorded now would be persisted as fact.
    pub fn spawn_native_ssh(
        id: u64,
        size: WinSize,
        spec: Box<NativeSshSpec>,
        remote_start_dir: Option<String>,
        on_dead: impl FnOnce() + Send + 'static,
    ) -> anyhow::Result<Arc<Self>> {
        let allow_remote_clipboard_write = spec.remote_clipboard_write;
        let bridge = crate::daemon::ssh::session::make_bridge();
        let reader_handle: Box<dyn Read + Send> = Box::new(bridge.reader);
        let writer: Arc<Mutex<Box<dyn Write + Send>>> =
            Arc::new(Mutex::new(Box::new(bridge.writer)));
        // The connect task fills this once authenticated; the pane exposes it to
        // WS4/WS5 via `ssh_connection()`.
        let connection: crate::daemon::ssh::SharedConnection = Arc::new(Mutex::new(Weak::new()));

        let target = spec
            .display_name
            .clone()
            .unwrap_or_else(|| format!("{}@{}", spec.user, spec.host));
        let remote = RemoteContext {
            kind: RemoteKind::NativeSsh,
            argv: Vec::new(),
            target,
        };

        let state = Arc::new(Mutex::new(PaneState {
            id,
            ring: ReplayRing::new(size),
            subscriber: None,
            subscriber_epoch: 0,
            allow_remote_clipboard_write,
            clipboard_write_from_spec: Some(allow_remote_clipboard_write),
            observers: Vec::new(),
            observer_seq: 0,
            lease: None,
            lease_watch: false,
            // A native ssh pane is not running a shell of this machine's; what
            // it is, `ssh_spec` already says.
            shell_spec: None,
            cwd: None,
            osc_title: None,
            shell: ShellState::default(),
            remote_prompt_seen: false,
            ssh_phase: None,
            modes: TerminalModes::default(),
            remote: Some(remote),
            agent: None,
            agent_session: None,
            agent_argv: None,
            agent_clock: AgentClock::default(),
            alive: true,
            exit_code: None,
            last_redraw_nudge: None,
        }));
        let shutting_down = Arc::new(AtomicBool::new(false));
        let gate = Arc::new(OutputGate::new());

        let broker = {
            let state = state.clone();
            crate::daemon::ssh::PromptBroker::new(Box::new(move |msg: DaemonMsg| {
                let mut st = state.lock().unwrap();
                if let DaemonMsg::SshStatus { phase } = &msg {
                    st.ssh_phase = Some(phase.clone());
                }
                match &st.subscriber {
                    Some(sub) => sub.send(msg).is_ok(),
                    None => false,
                }
            }))
        };

        let pane = Arc::new(Self {
            id,
            owner: None,
            backend: PaneBackend::NativeSsh(NativeSshBackend {
                handle: bridge.handle,
                connection: connection.clone(),
            }),
            writer: writer.clone(),
            shutting_down: shutting_down.clone(),
            gate: gate.clone(),
            state: state.clone(),
            reader: Mutex::new(None),
            broker: Some(broker.clone()),
        });

        let death = Arc::new(DeathReporter::new(on_dead));

        let reader = Self::spawn_reader(
            state,
            shutting_down,
            gate,
            reader_handle,
            writer.clone(),
            || false,
            ForegroundProbes {
                group: Box::new(|| None),
                remote: Box::new(|| None),
                agent: Box::new(|| None),
                cwd: Box::new(|| None),
            },
            death,
        );
        *pane.reader.lock().unwrap() = Some(reader);

        crate::daemon::ssh::SshManager::global().spawn_native_session(
            id,
            spec,
            remote_start_dir,
            size,
            broker,
            bridge.data_tx,
            bridge.cmd_rx,
            connection,
        );

        Ok(pane)
    }

    pub fn deliver_auth_response(&self, request_id: u64, response: AuthResponse) {
        if let Some(broker) = &self.broker {
            broker.deliver(request_id, response);
        }
    }

    #[allow(dead_code)]
    pub fn ssh_connection(&self) -> Option<Arc<crate::daemon::ssh::SshConnection>> {
        match &self.backend {
            PaneBackend::NativeSsh(b) => b.connection.lock().unwrap().upgrade(),
            PaneBackend::Pty(_) => None,
        }
    }

    fn spawn_reader(
        state: Arc<Mutex<PaneState>>,
        shutting_down: Arc<AtomicBool>,
        gate: Arc<OutputGate>,
        mut reader: Box<dyn Read + Send>,
        // The pane's input side, shared so the reader can write kitty-graphics
        // query replies (`\x1b_G…;OK\x1b\\`) straight back to the PTY — see the
        // graphics sniff in the loop below.
        writer: Arc<Mutex<Box<dyn Write + Send>>>,
        foreground_running: impl Fn() -> bool + Send + 'static,
        probes: ForegroundProbes,
        death: Arc<DeathReporter>,
    ) -> JoinHandle<()> {
        let ForegroundProbes {
            group: foreground_group,
            remote: foreground_remote,
            agent: foreground_agent_fn,
            cwd: foreground_cwd_fn,
        } = probes;
        std::thread::Builder::new()
            .name("tty7-daemon-pane-reader".to_string())
            .spawn(move || {
                crate::core::threads::promote_to_user_interactive();
                let mut sniffer = OscSniffer::new();
                let mut clipboard = ClipboardSniffer::default();
                // Kitty graphics interception (issue #213): lifts image
                // sequences out of the stream *before* the ring/subscriber see
                // them. Binary graphics frames are retained separately for replay,
                // so the client's VT parser never chews through base64 pixels.
                // The common no-graphics chunk stays zero-copy in the sniffer.
                //
                // File/shm transfer (`t=s`/`t=f`/`t=t`) is honored only while the
                // pane is *local*: the object/path names resolve on this host, and
                // reading them can't leak across an SSH tunnel. A pane that starts
                // local can `ssh` out mid-session, so the flag is refreshed from
                // the same remote-context poll below. Seed it from the pane's
                // current context so the first probe answers correctly.
                let starts_local = state.lock().unwrap().remote.is_none();
                let mut graphics = GraphicsSniffer::new_local(starts_local);
                let mut buf = [0u8; 65536];

                let trace = std::env::var("TTY7_TRACE").is_ok_and(|v| !v.is_empty() && v != "0");
                let mut tr_last = std::time::Instant::now();
                let mut tr_bytes: u64 = 0;
                let mut tr_reads: u32 = 0;
                let mut tr_read_t = std::time::Duration::ZERO;
                let mut tr_disp_t = std::time::Duration::ZERO;
                let mut next_remote_check = std::time::Instant::now();
                let mut last_group = None;

                loop {
                    if trace && tr_last.elapsed() >= std::time::Duration::from_secs(1) {
                        // Not `eprintln!`: a daemon can be running without any
                        // standard error at all (see `daemon::server`), and a
                        // failed write there would panic the reader thread.
                        let _ = writeln!(
                            std::io::stderr(),
                            "[trace daemon] {:.1} MB/s | {} reads ({} B/read) | pty wait {:?} dispatch {:?}",
                            tr_bytes as f64 / tr_last.elapsed().as_secs_f64() / 1e6,
                            tr_reads,
                            if tr_reads > 0 { tr_bytes / tr_reads as u64 } else { 0 },
                            tr_read_t,
                            tr_disp_t,
                        );
                        tr_last = std::time::Instant::now();
                        tr_bytes = 0;
                        tr_reads = 0;
                        tr_read_t = std::time::Duration::ZERO;
                        tr_disp_t = std::time::Duration::ZERO;
                    }
                    gate.wait_below_high_water();
                    let tr0 = trace.then(std::time::Instant::now);
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            if let Some(tr0) = tr0 {
                                tr_read_t += tr0.elapsed();
                                tr_reads += 1;
                                tr_bytes += n as u64;
                            }
                            let raw = &buf[..n];
                            let (controller, allowed) = state
                                .lock()
                                .map(|st| {
                                    (
                                        st.subscriber.as_ref().map(|_| st.subscriber_epoch),
                                        st.allow_remote_clipboard_write,
                                    )
                                })
                                .unwrap_or((None, false));
                            clipboard.set_controller(controller, allowed);
                            let mut frames: Vec<GraphicsFrame> = Vec::new();
                            let passthrough = lift_out_of_band(
                                raw,
                                &mut clipboard,
                                &mut graphics,
                                controller.is_some(),
                                &writer,
                                &mut frames,
                            );
                            let bytes: &[u8] = &passthrough;
                            // Sniff first (cheap, over the same bytes); collect any
                            // cwd/prompt change to emit while we hold the lock.
                            let mut signals = sniffer.feed(bytes);

                            // `any` first: `foreground_running` is a syscall,
                            // and most reads carry no prompt mark at all.
                            if signals.shell.iter().any(|s| s.at_prompt) && foreground_running() {
                                suppress_relayed_prompt_marks(&mut signals.shell);
                            }

                            // A prompt mark that survived the suppression above
                            // is the shell saying the command it ran is over, so
                            // the foreground has just gone back to being the
                            // shell itself. Probe right then rather than waiting
                            // out the interval: the probe is what clears the
                            // remote context an `ssh` left behind, and the
                            // interval alone can miss it forever. Polling only
                            // runs on output, and the prompt the shell just drew
                            // is the last output a pane produces until the user
                            // types again — so a pane whose `ssh` exited inside
                            // the interval kept reporting itself as remote, and
                            // everything keyed off that (the history scope ↑
                            // reads, most visibly) stayed on the far end until
                            // some unrelated output arrived (#817).
                            let back_at_prompt = signals.shell.iter().any(|s| s.at_prompt);
                            // A new foreground group is a new program in front
                            // — probe for it on its first output. The interval
                            // alone missed an agent that drew its whole first
                            // screen within it of the prompt it was typed at
                            // and then sat waiting for a key: a launch that
                            // types the command the moment the shell is up
                            // did that every time, and the pane never learned
                            // it was running an agent until something else
                            // printed.
                            let group = foreground_group();
                            let group_changed = group != last_group;
                            last_group = group;
                            let poll_now = back_at_prompt
                                || group_changed
                                || std::time::Instant::now() >= next_remote_check;
                            if poll_now {
                                next_remote_check =
                                    std::time::Instant::now() + REMOTE_CONTEXT_POLL_INTERVAL;
                            }
                            let remote = if poll_now {
                                let managed = {
                                    let st = state.lock().unwrap();
                                    st.remote
                                        .as_ref()
                                        .is_some_and(|remote| remote.kind != RemoteKind::Ssh)
                                };
                                (!managed).then(&foreground_remote)
                            } else {
                                None
                            };
                            let agent = poll_now.then(&foreground_agent_fn).flatten();
                            let probed_cwd = poll_now.then(&foreground_cwd_fn).flatten();

                            let tr1 = trace.then(std::time::Instant::now);
                            let may_change_facts = signals.cwd.is_some()
                                || signals.title.is_some()
                                || !signals.agent_events.is_empty()
                                || signals.notification.is_some()
                                || !signals.shell.is_empty()
                                || remote.is_some()
                                || agent.is_some()
                                || probed_cwd.is_some();
                            // Read off `signals` before `apply_signals` consumes
                            // it; spent after the hop below — see the function.
                            let saw_prompt_mark =
                                signals.shell.iter().any(|s| s.mark_at_prompt);
                            let mut st = state.lock().unwrap();
                            let facts_before = may_change_facts.then(|| observed_facts(&st));
                            record_ordered_output(&mut st, bytes, &frames);
                            fan_out_output(&mut st, bytes, frames, &gate);
                            let (owed, size) = owed_queries(&mut st);
                            apply_signals(&mut st, signals);
                            if let Some(remote) = remote {
                                apply_remote_context(&mut st, remote);
                            }
                            latch_remote_prompt(&mut st, saw_prompt_mark);
                            // Keep kitty file/shm transfer gated on the pane's
                            // *current* locality: an `ssh` that just took the PTY
                            // must stop us honoring host-local object names. Cheap
                            // and only meaningful when a probe follows.
                            graphics.set_local(st.remote.is_none());
                            if let Some(agent) = agent {
                                apply_agent(&mut st, agent);
                            }
                            apply_probed_cwd(&mut st, probed_cwd);
                            if let Some(tr1) = tr1 {
                                tr_disp_t += tr1.elapsed();
                            }
                            let pane = st.id;
                            let alive = st.alive;
                            let facts_after = may_change_facts.then(|| observed_facts(&st));
                            drop(st);
                            answer_queries(&writer, &owed, size);
                            if !shutting_down.load(Ordering::SeqCst)
                                && let (Some(before), Some(after)) = (facts_before, facts_after)
                                && facts_changed(&before, &after)
                            {
                                publish_facts(pane, alive, after);
                            }
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }

                death.report(&state, &shutting_down);
            })
            .expect("spawn daemon pane reader thread")
    }

    pub fn attach(&self, subscriber: Sender<DaemonMsg>) -> u64 {
        self.attach_with_permissions(subscriber, false)
    }

    pub fn attach_with_permissions(
        &self,
        subscriber: Sender<DaemonMsg>,
        allow_remote_clipboard_write: bool,
    ) -> u64 {
        // Asked before the state lock, not under it: the probe takes the pty
        // master's lock, and every other caller that holds both takes them in
        // this order.
        let foreground_command = self.has_foreground_command();
        let mut st = self.state.lock().unwrap();
        let epoch = attach_subscriber_with_permissions(
            &mut st,
            subscriber,
            &self.gate,
            allow_remote_clipboard_write,
            foreground_command,
        );
        let nudge = redraw_nudge(
            &mut st,
            self.runs_foreground_program(foreground_command),
            std::time::Instant::now(),
        );
        drop(st);
        if let Some(transient) = nudge {
            self.nudge_redraw(transient);
        }
        epoch
    }

    /// Whether a program other than the shell is in the foreground, for
    /// [`redraw_nudge`]. A native ssh pane has no local pty to ask, and its
    /// alternate screen can only be the far program's.
    fn runs_foreground_program(&self, foreground_command: bool) -> bool {
        match &self.backend {
            PaneBackend::Pty(_) => foreground_command,
            PaneBackend::NativeSsh(_) => true,
        }
    }

    /// Puts the pty at `transient` now and back at the pane's size a moment
    /// later, which the program in the foreground hears as two `SIGWINCH`es
    /// and answers with a full repaint. See [`redraw_nudge`].
    ///
    /// Only the pty moves: the ring keeps its segment and no client is told a
    /// new size, so nothing a client or a lease holds changes. The size put
    /// back is read when it is put back, so a real resize that lands in
    /// between is what the pane ends up at.
    fn nudge_redraw(&self, transient: WinSize) {
        let resize: Box<dyn Fn(WinSize) + Send> = match &self.backend {
            PaneBackend::Pty(p) => {
                let master = Arc::clone(&p.master);
                Box::new(move |size| {
                    if let Ok(master) = master.lock()
                        && let Some(master) = master.as_ref()
                    {
                        let _ = master.resize(pty_size(size));
                    }
                })
            }
            PaneBackend::NativeSsh(b) => {
                let handle = Arc::clone(&b.handle);
                Box::new(move |size| handle.resize(size))
            }
        };
        let state = Arc::clone(&self.state);
        let _ = run_redraw_nudge(transient, REDRAW_NUDGE_SETTLE, resize, move || {
            let st = state.lock().unwrap();
            st.alive.then(|| st.ring.size())
        });
    }

    /// Whether something other than the pane's own shell owns the terminal.
    ///
    /// Answered by the kernel (`tcgetpgrp`), not by the pane's stored shell
    /// state, which is why it can contradict `st.shell.at_prompt` — see
    /// [`replayed_at_prompt`]. A pane with no pty to ask (native ssh, and
    /// every pane on Windows, where the pty has no foreground process group)
    /// answers "no", which is what the live suppression already assumes.
    fn has_foreground_command(&self) -> bool {
        match &self.backend {
            PaneBackend::Pty(pty) => foreground_command_running(&pty.master, pty.shell_pid),
            PaneBackend::NativeSsh(_) => false,
        }
    }

    pub fn detach(&self, epoch: u64) -> bool {
        let mut st = self.state.lock().unwrap();
        if st.subscriber_epoch == epoch {
            st.subscriber = None;
            set_clipboard_permission(&mut st, false);
            self.gate.reset();
        }
        !st.alive && st.subscriber.is_none()
    }

    pub fn observe(&self, observer: Sender<DaemonMsg>, gate: Arc<OutputGate>) -> u64 {
        let foreground_command = self.has_foreground_command();
        let mut st = self.state.lock().unwrap();
        let id = observe_subscriber(&mut st, observer, gate, foreground_command);
        let nudge = redraw_nudge(
            &mut st,
            self.runs_foreground_program(foreground_command),
            std::time::Instant::now(),
        );
        drop(st);
        if let Some(transient) = nudge {
            self.nudge_redraw(transient);
        }
        id
    }

    /// A message for one observer alone, such as a refusal of what it sent.
    /// False once the pane has let it go.
    pub fn tell_observer(&self, observer_id: u64, msg: DaemonMsg) -> bool {
        let st = self.state.lock().unwrap();
        st.observers
            .iter()
            .find(|obs| obs.id == observer_id)
            .is_some_and(|obs| obs.tx.send(msg).is_ok())
    }

    pub fn unobserve(&self, observer_id: u64) {
        let restore = {
            let mut st = self.state.lock().unwrap();
            let restore = lease_release(&mut st, observer_id);
            st.observers.retain(|obs| obs.id != observer_id);
            restore
        };
        if let Some(size) = restore {
            self.resize_pty(size);
        }
    }

    /// An observer's [`LeaseRequest`]: take the pane at its size, or let go.
    pub fn observer_lease(&self, observer_id: u64, request: LeaseRequest) {
        let apply = {
            let mut st = self.state.lock().unwrap();
            match request {
                LeaseRequest::Take { size, by } => lease_take(&mut st, observer_id, size, by),
                LeaseRequest::Release => lease_release(&mut st, observer_id),
                LeaseRequest::Watch | LeaseRequest::TakeBack => None,
            }
        };
        if let Some(size) = apply {
            self.resize_pty(size);
        }
    }

    /// The controller's [`LeaseRequest`]: hear about leases, or end one.
    pub fn controller_lease(&self, request: LeaseRequest) {
        let apply = {
            let mut st = self.state.lock().unwrap();
            match request {
                LeaseRequest::Watch => {
                    st.lease_watch = true;
                    if st.lease.is_some() {
                        tell_controller_lease(&st);
                    }
                    None
                }
                LeaseRequest::TakeBack => lease_end(&mut st),
                LeaseRequest::Take { .. } | LeaseRequest::Release => None,
            }
        };
        if let Some(size) = apply {
            self.resize_pty(size);
        }
    }

    pub fn controls(&self, epoch: u64) -> bool {
        self.state.lock().unwrap().subscriber_epoch == epoch
    }

    pub fn agent_state(&self) -> Option<crate::daemon::control::PaneAgentState> {
        agent_state_snapshot(&self.state.lock().unwrap())
    }

    /// See [`expire_stale_agent`].
    pub fn expire_stale_agent(&self) {
        expire_stale_agent(&mut self.state.lock().unwrap(), std::time::Instant::now());
    }

    /// Apply an agent hook's report that came over the socket rather than
    /// through the pane's output (`ClientMsg::AgentEvent`), exactly as if the
    /// reader had found it there — once `pid`, the hook, is shown to run
    /// under this pane's shell. The pane id the hook named came from its
    /// environment, and a detached `tmux` server or the like carries that
    /// into processes this pane does not own.
    pub fn report_agent_event(&self, pid: u32, body: &str) -> Result<(), String> {
        let shell = self
            .pty()
            .and_then(|pty| pty.shell_pid)
            .ok_or_else(|| format!("pane {} runs no local process", self.id))?;
        let event = crate::core::cli_agent::parse_agent_event_body(body.as_bytes())
            .ok_or_else(|| "not an agent event".to_string())?;
        let running = self.state.lock().unwrap().agent;
        if !crate::daemon::procinfo::descends_from(pid, shell)
            && !owns_detached_report(event.agent, running)
        {
            return Err(format!("process {pid} does not run in pane {}", self.id));
        }
        self.apply_reported_agent_event(event)
    }

    /// Apply a hook's report this pane was found to own some other way than
    /// by where the hook runs — see [`codex_report_target`].
    pub fn apply_reported_agent_event(
        &self,
        event: crate::core::cli_agent::AgentEvent,
    ) -> Result<(), String> {
        let mut st = self.state.lock().unwrap();
        if !st.alive {
            return Err(format!("pane {} is not running", self.id));
        }
        let before = observed_facts(&st);
        apply_agent_signals(&mut st, vec![event], None);
        let after = observed_facts(&st);
        drop(st);
        if !self.shutting_down.load(Ordering::SeqCst) && facts_changed(&before, &after) {
            publish_facts(self.id, true, after);
        }
        Ok(())
    }

    /// This pane as a report from `agent`'s shared server sees it, for
    /// [`codex_report_target`].
    pub fn codex_candidate(&self, agent: crate::core::cli_agent::CLIAgent) -> CodexCandidate {
        let st = self.state.lock().unwrap();
        CodexCandidate {
            pane: self.id,
            runs_codex: st.alive && st.agent == Some(agent),
            cwd: st.cwd.clone(),
            session: st.agent_session.as_ref().and_then(|s| s.session_id.clone()),
        }
    }

    pub fn gate(&self) -> Arc<OutputGate> {
        self.gate.clone()
    }

    pub fn write_input(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let agent = self.state.lock().unwrap().agent;
        if interrupts(agent, bytes) {
            arm_interrupt(&self.state);
        }
        if let Ok(mut writer) = self.writer.lock() {
            let _ = writer.write_all(bytes);
            let _ = writer.flush();
        }
    }

    pub fn procs(&self) -> crate::daemon::protocol::PaneProcs {
        let mut out = match self.pty().and_then(|pty| {
            pty.shell_pid
                .map(|pid| crate::daemon::procinfo::snapshot(pid, pty_foreground_pgid(&pty.master)))
        }) {
            Some(procs) => procs,
            None => Default::default(),
        };
        out.context = Some(self.context());
        out
    }

    /// What the pane knows about itself beyond its process list.
    ///
    /// Always filled, including on the branches above that have no tree to
    /// walk — a native-SSH pane's empty `procs` is exactly the answer this has
    /// to qualify, and returning `Default::default()` there would have said
    /// "nothing is running" in the same shape as "we could not look".
    fn context(&self) -> crate::daemon::protocol::PaneContext {
        let st = self.state.lock().unwrap();
        crate::daemon::protocol::PaneContext {
            // The cached value only. `remote_context()` falls back to probing
            // the pty, and this is answered on a poll: paying a `/proc` walk
            // per tick for a fact the reader already refreshes on every prompt
            // would put the cost on the wrong side.
            remote: st.remote.clone(),
            local_pty: matches!(self.backend, PaneBackend::Pty(_)),
            at_prompt: st.shell.active.then_some(st.shell.mark_at_prompt),
            remote_prompt_seen: st.remote_prompt_seen,
            bracketed_paste: Some(st.modes.is_on(crate::core::term_modes::BRACKETED_PASTE)),
        }
    }

    fn pty(&self) -> Option<&PtyBackend> {
        match &self.backend {
            PaneBackend::Pty(p) => Some(p),
            PaneBackend::NativeSsh(_) => None,
        }
    }

    /// The controller's resize; see [`controller_resize`] for what a lease
    /// makes of it.
    pub fn resize(&self, size: WinSize) {
        if let Some(size) = controller_resize(&mut self.state.lock().unwrap(), size) {
            self.resize_pty(size);
        }
    }

    fn resize_pty(&self, size: WinSize) {
        match &self.backend {
            PaneBackend::Pty(p) => {
                if let Ok(master) = p.master.lock() {
                    if let Some(master) = master.as_ref() {
                        let _ = master.resize(pty_size(size));
                    }
                }
            }
            PaneBackend::NativeSsh(b) => b.handle.resize(size),
        }
    }

    pub fn alive(&self) -> bool {
        self.state.lock().unwrap().alive
    }

    pub fn info(&self) -> PaneInfo {
        let (cwd, osc_title, alive) = {
            let st = self.state.lock().unwrap();
            (st.cwd.clone(), st.osc_title.clone(), st.alive)
        };
        PaneInfo {
            pane_id: self.id,
            cwd: cwd.or_else(|| self.foreground_cwd()),
            title: self.foreground_title(),
            osc_title,
            alive,
            owner: self.owner.clone(),
        }
    }

    pub(crate) fn remote_context(&self) -> Option<RemoteContext> {
        let cached = self.state.lock().unwrap().remote.clone();
        cached.or_else(|| self.foreground_remote_context())
    }

    /// The pane's screen, capped for storage, with the mark that says how much
    /// output it had produced when the copy was taken.
    ///
    /// Both come from one acquisition of the state lock. Reading them apart
    /// would let output land in between, and the writer would then record a
    /// mark that claims to cover bytes its snapshot does not have — a pane
    /// that stopped producing at that moment would keep the stale copy for
    /// good, because its mark would never move again.
    /// The mark alone, for deciding whether a snapshot is worth taking:
    /// [`scrollback_snapshot`](Self::scrollback_snapshot) clones the whole
    /// ring under the state lock, which is a lot to pay every tick for the
    /// answer "nothing changed". A pane that moves between this read and the
    /// snapshot is fine — the snapshot returns its own mark, and that pair is
    /// what gets recorded.
    pub fn scrollback_mark(&self) -> u64 {
        self.state.lock().unwrap().ring.appended
    }

    pub fn scrollback_snapshot(
        &self,
    ) -> (Vec<crate::daemon::scrollback::Segment>, Option<String>, u64) {
        let st = self.state.lock().unwrap();
        let mut segments = st.ring.snapshot();
        crate::daemon::scrollback::trim_to(&mut segments, crate::daemon::scrollback::SNAPSHOT_CAP);
        (segments, st.osc_title.clone(), st.ring.appended)
    }

    pub fn kill(&self) {
        self.hangup();
    }

    fn hangup(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
        match &self.backend {
            PaneBackend::Pty(p) => {
                #[cfg(unix)]
                Self::signal_group(p, libc::SIGHUP);
                #[cfg(windows)]
                Self::kill_descendants(p);
                if let Ok(mut child) = p.child.lock() {
                    let _ = child.kill();
                }
                #[cfg(unix)]
                Self::signal_group(p, libc::SIGKILL);
            }
            PaneBackend::NativeSsh(b) => b.handle.close(),
        }
    }

    #[cfg(windows)]
    fn kill_descendants(pty: &PtyBackend) {
        if let Some(pid) = pty.shell_pid {
            let procs = crate::daemon::winproc::snapshot();
            for target in crate::daemon::winproc::descendants(&procs, pid) {
                crate::daemon::winproc::terminate(target);
            }
        }
    }

    #[cfg(windows)]
    fn spawn_exit_monitor(
        shell_pid: Option<u32>,
        master: Arc<Mutex<Option<Box<dyn MasterPty + Send>>>>,
        state: Arc<Mutex<PaneState>>,
        shutting_down: Arc<AtomicBool>,
        death: Arc<DeathReporter>,
    ) {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{
            INFINITE, OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
        };

        let Some(pid) = shell_pid else { return };
        let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
        if handle.is_null() {
            // The process may have exited before OpenProcess ran, so go
            // straight to the close-and-report path — off this thread, since
            // pane construction is what calls us.
            std::thread::Builder::new()
                .name("tty7-daemon-pane-exit-fallback".to_string())
                .spawn(move || {
                    drain_then_report(master, state, shutting_down, death, EXIT_DRAIN_WINDOW);
                })
                .expect("spawn daemon pane exit fallback thread");
            return;
        }
        let handle = handle as isize;
        std::thread::Builder::new()
            .name("tty7-daemon-pane-exit-monitor".to_string())
            .spawn(move || {
                let handle = handle as windows_sys::Win32::Foundation::HANDLE;
                unsafe {
                    WaitForSingleObject(handle, INFINITE);
                    CloseHandle(handle);
                }
                drain_then_report(master, state, shutting_down, death, EXIT_DRAIN_WINDOW);
            })
            .expect("spawn daemon pane exit monitor thread");
    }

    #[cfg(unix)]
    fn signal_group(pty: &PtyBackend, sig: libc::c_int) {
        if let Some(pid) = pty.shell_pid {
            unsafe {
                libc::killpg(pid as libc::pid_t, sig);
            }
        }
        let fg = pty
            .master
            .lock()
            .ok()
            .and_then(|m| m.as_ref().and_then(|m| m.process_group_leader()));
        if let Some(fg) = fg {
            if Some(fg as u32) != pty.shell_pid {
                unsafe {
                    libc::killpg(fg, sig);
                }
            }
        }
    }

    fn foreground_cwd(&self) -> Option<PathBuf> {
        let pty = self.pty()?;
        foreground_cwd(&pty.master, pty.shell_pid)
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn foreground_title(&self) -> String {
        let Some(pty) = self.pty() else {
            return String::new();
        };
        pty.master
            .lock()
            .ok()
            .and_then(|m| m.as_ref().and_then(|m| m.process_group_leader()))
            .and_then(super::procinfo::proc_name)
            .unwrap_or_default()
    }

    #[cfg(windows)]
    fn foreground_title(&self) -> String {
        let Some(pty) = self.pty() else {
            return String::new();
        };
        let Some(pid) = pty.shell_pid else {
            return String::new();
        };
        let procs = crate::daemon::winproc::snapshot();
        crate::daemon::winproc::foreground_name(&procs, pid).unwrap_or_default()
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    fn foreground_title(&self) -> String {
        String::new()
    }

    fn foreground_remote_context(&self) -> Option<RemoteContext> {
        match &self.backend {
            PaneBackend::Pty(p) => foreground_remote_context(&p.master),
            PaneBackend::NativeSsh(_) => None,
        }
    }
}

impl Drop for DaemonPane {
    fn drop(&mut self) {
        if matches!(self.backend, PaneBackend::NativeSsh(_)) {
            crate::daemon::ssh::SshManager::global().teardown_pane_forwards(self.id);
        }
        self.hangup();
        if let PaneBackend::Pty(p) = &self.backend {
            if let Ok(mut child) = p.child.lock() {
                match child.wait() {
                    Ok(status) => log::info!(
                        "pane {} child exited; child_pid={:?} status={status}",
                        self.id,
                        p.shell_pid
                    ),
                    Err(e) => log::warn!("pane {} child wait failed: {e}", self.id),
                }
            }
        }
        if let Some(handle) = self.reader.lock().unwrap().take() {
            join_bounded(handle, Duration::from_secs(2));
        }
        if let PaneBackend::Pty(p) = &mut self.backend {
            if let Some(dir) = p.integration_dir.take() {
                let _ = std::fs::remove_dir_all(&dir);
            }
        }
        // The pane is over — by a kill, by the shell exiting, or by the daemon
        // shutting down — so whatever it typed goes back to the history file it
        // was seeded from. A handoff does not come through here: nothing is
        // dropped across an `exec`, which is exactly right, because the pane on
        // the other side is the same pane and still owns its file.
        crate::daemon::history::retire(self.id);
    }
}

fn join_bounded(handle: JoinHandle<()>, timeout: Duration) -> bool {
    let (tx, rx) = mpsc::channel();
    if std::thread::Builder::new()
        .name("tty7-daemon-pane-join".to_string())
        .spawn(move || {
            let _ = handle.join();
            let _ = tx.send(());
        })
        .is_err()
    {
        return false;
    }
    rx.recv_timeout(timeout).is_ok()
}

fn pty_size(size: WinSize) -> PtySize {
    PtySize {
        rows: size.rows.max(1),
        cols: size.cols.max(1),
        pixel_width: size.cols.saturating_mul(size.cell_w),
        pixel_height: size.rows.saturating_mul(size.cell_h),
    }
}

struct ReplayRing {
    graphics: crate::daemon::graphics_replay::GraphicsReplay,
    text_end: u64,
    segments: VecDeque<RingSegment>,
    len: usize,
    /// Bytes ever appended, never reset — the mark the scrollback writer uses to
    /// tell a ring that has moved from one that has not. Comparing lengths would
    /// not do it: a ring at its cap stays exactly `RING_CAP` long no matter how
    /// much output flows through it, which is precisely the busy pane whose
    /// snapshot is most stale.
    appended: u64,
    /// Where the front of the ring stands in the escape grammar: every
    /// evicted byte is folded through it, so it is the state a parser that had
    /// read the whole stream would be in at the first byte still held.
    head: HeadCut,
    /// The terminal state at the same point: every evicted byte is folded
    /// through this too, so it holds what a client replaying the ring has to
    /// be put in before the first byte still held. See
    /// [`TerminalModes::replay_prelude`].
    head_modes: TerminalModes,
}

struct RingSegment {
    size: WinSize,
    bytes: VecDeque<u8>,
}

impl RingSegment {
    fn empty(size: WinSize) -> Self {
        Self {
            size,
            bytes: VecDeque::new(),
        }
    }

    fn to_vec(&self) -> Vec<u8> {
        let (a, b) = self.bytes.as_slices();
        let mut out = Vec::with_capacity(self.bytes.len());
        out.extend_from_slice(a);
        out.extend_from_slice(b);
        out
    }
}

/// Just enough of the VT escape grammar to tell whether a byte stands inside a
/// sequence — the state transitions `vte` makes, minus everything it
/// dispatches. A string (OSC, DCS, SOS, PM, APC) ends at an `ESC`, which also
/// opens whatever follows it (a `\` makes that ST); an OSC also ends at BEL;
/// CAN and SUB abort anything.
#[derive(Default, Clone, Copy, PartialEq, Eq, Debug)]
enum HeadCut {
    #[default]
    Ground,
    Esc,
    EscIntermediate,
    Csi,
    Str {
        osc: bool,
    },
}

impl HeadCut {
    fn step(&mut self, b: u8) {
        *self = match (*self, b) {
            (_, 0x18 | 0x1a) => Self::Ground,
            (_, 0x1b) => Self::Esc,
            (Self::Ground, _) => Self::Ground,
            (Self::Esc, b'[') => Self::Csi,
            (Self::Esc, b']') => Self::Str { osc: true },
            (Self::Esc, b'P' | b'X' | b'^' | b'_') => Self::Str { osc: false },
            (Self::Esc | Self::EscIntermediate, 0x20..=0x2f) => Self::EscIntermediate,
            // C0 controls execute without ending the sequence, as in `vte`.
            (state @ (Self::Esc | Self::EscIntermediate | Self::Csi), 0x00..=0x1f | 0x7f) => state,
            (Self::Esc | Self::EscIntermediate, _) => Self::Ground,
            (Self::Csi, 0x40..=0x7e) => Self::Ground,
            (Self::Csi, _) => Self::Csi,
            (Self::Str { osc: true }, 0x07) => Self::Ground,
            (state @ Self::Str { .. }, _) => state,
        };
    }

    /// Whether a replay could start at `next`: outside every sequence, and not
    /// on a UTF-8 continuation byte, which never begins a character.
    fn at_boundary(self, next: u8) -> bool {
        self == Self::Ground && !(0x80..=0xbf).contains(&next)
    }
}

impl ReplayRing {
    fn new(size: WinSize) -> Self {
        let mut graphics = crate::daemon::graphics_replay::GraphicsReplay::new();
        graphics.resize(size);
        Self {
            graphics,
            text_end: 0,
            segments: VecDeque::from([RingSegment::empty(size)]),
            len: 0,
            appended: 0,
            head: HeadCut::default(),
            head_modes: TerminalModes::new(),
        }
    }

    /// A ring that starts with output some earlier pane produced.
    ///
    /// Used when a pane is restored from disk: the saved segments go in ahead
    /// of anything the new shell writes, so a client attaching sees the screen
    /// it lost and then the new prompt below it. The seeded bytes are counted
    /// into `len` — they are subject to the same cap as live output, and the
    /// cap is far above what a snapshot can hold — but not into `appended`,
    /// which exists to answer "has this pane produced anything since the last
    /// snapshot?" and would otherwise answer yes for a pane that never ran.
    fn seeded(segments: Vec<crate::daemon::scrollback::Segment>, size: WinSize) -> Self {
        let mut ring = Self::new(size);
        if segments.is_empty() {
            return ring;
        }
        ring.segments.clear();
        for seg in segments {
            ring.graphics.resize(seg.size);
            ring.graphics.append_text(&seg.bytes);
            ring.text_end += seg.bytes.len() as u64;
            ring.len += seg.bytes.len();
            ring.segments.push_back(RingSegment {
                size: seg.size,
                bytes: seg.bytes.into(),
            });
        }
        // Whatever the shell writes from here was written at *this* pane's
        // size, which is not necessarily the size the snapshot was taken at.
        ring.resize(size);
        ring
    }

    /// A ring carried across a handoff, with the pane's modes folded back
    /// from it: `head` is the carried [`Self::head_modes`], and the pane's
    /// modes are that plus every byte the ring still holds.
    #[cfg(any(unix, test))]
    fn adopted(
        segments: Vec<crate::daemon::scrollback::Segment>,
        size: WinSize,
        head: Option<&[u8]>,
    ) -> (Self, TerminalModes) {
        let mut ring = Self::seeded(segments, size);
        if let Some(bytes) = head {
            ring.head_modes.feed(bytes);
            ring.graphics =
                crate::daemon::graphics_replay::GraphicsReplay::with_head_prelude(bytes);
            for segment in &ring.segments {
                ring.graphics.resize(segment.size);
                let (a, b) = segment.bytes.as_slices();
                ring.graphics.append_text(a);
                ring.graphics.append_text(b);
            }
        }
        let modes = ring.modes_from(ring.head_modes.clone());
        (ring, modes)
    }

    /// The geometry new output would be recorded at.
    #[cfg(unix)]
    fn tail_size(&self) -> WinSize {
        self.segments
            .back()
            .map(|seg| seg.size)
            .expect("ring always has a tail")
    }

    fn snapshot(&self) -> Vec<crate::daemon::scrollback::Segment> {
        self.segments
            .iter()
            .filter(|seg| !seg.bytes.is_empty())
            .map(|seg| crate::daemon::scrollback::Segment {
                size: seg.size,
                bytes: seg.to_vec(),
            })
            .collect()
    }

    fn tail(&mut self) -> &mut RingSegment {
        self.segments.back_mut().expect("ring always has a tail")
    }

    /// The size the pane is at now: the newest segment's.
    fn size(&self) -> WinSize {
        self.segments.back().expect("ring always has a tail").size
    }

    fn resize(&mut self, size: WinSize) {
        self.graphics.resize(size);
        let tail = self.tail();
        if tail.size == size {
            return;
        }
        if tail.bytes.is_empty() {
            tail.size = size;
            return;
        }
        if self.segments.len() >= MAX_RING_SEGMENTS {
            let old = self.segments.pop_front().expect("len >= cap");
            let head = self.segments.front_mut().expect("cap >= 2");
            let mut merged = old.bytes;
            merged.extend(head.bytes.drain(..));
            head.bytes = merged;
        }
        self.segments.push_back(RingSegment::empty(size));
    }

    fn append(&mut self, bytes: &[u8]) {
        if bytes.len() >= RING_CAP {
            // Process large writes in bounded pieces so graphics at the old
            // head are folded before the corresponding text is discarded.
            for chunk in bytes.chunks(RING_CAP / 2) {
                self.append(chunk);
            }
            return;
        }
        self.graphics.append_text(bytes);
        self.text_end += bytes.len() as u64;
        self.appended = self.appended.saturating_add(bytes.len() as u64);
        self.tail().bytes.extend(bytes);
        self.len += bytes.len();
        let overflow = self.len.saturating_sub(RING_CAP);
        if overflow > 0 {
            self.evict(overflow);
        }
    }

    /// Drop `n` bytes from the front, then keep dropping until the front is a
    /// place a parser can start from (#857).
    ///
    /// The cap alone falls wherever it falls — through an OSC, a CSI, or the
    /// middle of a three-byte CJK character — and a replay starts the client's
    /// emulator in its ground state, so the tail of a sequence was painted as
    /// text (`33;C` out of `ESC ] 133;C BEL`) and half a character as a
    /// replacement glyph. Moving on to the end of the sequence costs nothing
    /// visible: the client would not have painted any of it.
    fn evict(&mut self, mut n: usize) {
        loop {
            let head = &mut self.head;
            let Some(front) = self.segments.front_mut() else {
                return;
            };
            let mut take = 0;
            for &b in front.bytes.iter() {
                if n == 0 && head.at_boundary(b) {
                    break;
                }
                head.step(b);
                n = n.saturating_sub(1);
                take += 1;
            }
            let (a, b) = front.bytes.as_slices();
            let in_a = take.min(a.len());
            let front_pos = self.text_end - self.len as u64;
            let skip = self.graphics.head_position().saturating_sub(front_pos) as usize;
            if skip < take {
                let first = skip.min(in_a);
                self.graphics.evict_text(&a[first..in_a]);
                let second = skip.saturating_sub(in_a).min(take - in_a);
                self.graphics.evict_text(&b[second..take - in_a]);
            }
            self.head_modes.feed(&a[..in_a]);
            self.head_modes.feed(&b[..take - in_a]);
            // Long since asked; kept, they would pile up for the pane's life.
            self.head_modes.take_queries();
            front.bytes.drain(..take);
            self.len -= take;
            if !front.bytes.is_empty() || self.segments.len() == 1 {
                return;
            }
            self.segments.pop_front();
        }
    }

    fn record_graphics(&mut self, msg: DaemonMsg) {
        let size = self.size();
        let mut pending = msg;
        while let Err(msg) = self.graphics.event(pending, size) {
            let target = self
                .graphics
                .oldest_event_position()
                .expect("graphics frame fits replay budget");
            let head = self.text_end - self.len as u64;
            let mut skip = self.graphics.head_position().saturating_sub(head) as usize;
            let mut remaining = (target - self.graphics.head_position()) as usize;
            for segment in &self.segments {
                let (a, b) = segment.bytes.as_slices();
                for part in [a, b] {
                    let n = skip.min(part.len());
                    skip -= n;
                    let take = remaining.min(part.len() - n);
                    self.graphics.evict_text(&part[n..n + take]);
                    remaining -= take;
                }
            }
            assert_eq!(remaining, 0);
            assert!(self.graphics.fold_oldest_at_boundary());
            pending = *msg;
        }
    }

    fn replay(&self, send: &mut impl FnMut(DaemonMsg)) {
        let checkpoint = self.graphics.head_position();
        let mut events: Vec<_> = self
            .graphics
            .seeds()
            .into_iter()
            .map(|msg| (checkpoint, None, msg))
            .collect();
        events.extend(
            self.graphics
                .events()
                .into_iter()
                .map(|(pos, size, msg)| (pos, Some(size), msg)),
        );
        let mut events = events.into_iter().peekable();
        let mut pos = self.text_end - self.len as u64;
        for seg in &self.segments {
            send(DaemonMsg::Size(seg.size));
            let mut active_size = seg.size;
            let bytes = seg.to_vec();
            let end = pos + bytes.len() as u64;
            let mut start = 0;
            while events.peek().is_some_and(|event| event.0 <= end) {
                let (at, size, msg) = events.next().unwrap();
                let offset = at.saturating_sub(pos).min(bytes.len() as u64) as usize;
                if offset > start {
                    if active_size != seg.size {
                        send(DaemonMsg::Size(seg.size));
                        active_size = seg.size;
                    }
                    send(DaemonMsg::Snapshot(bytes[start..offset].to_vec()));
                }
                if let Some(size) = size
                    && active_size != size
                {
                    send(DaemonMsg::Size(size));
                    active_size = size;
                }
                send(msg);
                start = offset;
            }
            if start < bytes.len() || bytes.is_empty() {
                if active_size != seg.size {
                    send(DaemonMsg::Size(seg.size));
                }
                send(DaemonMsg::Snapshot(bytes[start..].to_vec()));
            }
            pos = end;
        }
        for msg in self.graphics.snapshot() {
            send(msg);
        }
    }

    /// The modes a replay of this ring switches on by itself — the same fold
    /// the pane keeps, over the bytes that are actually left.
    ///
    /// Folded rather than remembered per mode because the front of the ring
    /// moves: a `?1049h` the cap fell through is evicted whole (see
    /// [`Self::evict`]), and the answer here has to be the one the client's
    /// emulator will reach from what is left.
    fn modes(&self) -> TerminalModes {
        self.modes_from(TerminalModes::new())
    }

    /// `start` with every byte the ring holds folded into it.
    fn modes_from(&self, mut modes: TerminalModes) -> TerminalModes {
        for seg in &self.segments {
            // Both halves of the deque, in order: `feed` carries a sequence
            // across calls, so the split is invisible to the fold.
            let (a, b) = seg.bytes.as_slices();
            modes.feed(a);
            modes.feed(b);
        }
        // Asked long ago: a pane adopting these would answer them again.
        modes.take_queries();
        modes
    }

    #[cfg(test)]
    fn flatten(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.len);
        for seg in &self.segments {
            out.extend(seg.to_vec());
        }
        out
    }
}

/// Everything the pane remembers about a chunk of output: the bytes
/// themselves, and the modes they switched on. One function so the two can
/// never drift apart — the modes are only worth anything if they were folded
/// from exactly the bytes the ring was given.
fn record_ordered_output(st: &mut PaneState, bytes: &[u8], frames: &[GraphicsFrame]) {
    if frames.is_empty() {
        record_output(st, bytes);
        return;
    }
    for frame in frames {
        match frame {
            GraphicsFrame::Output(bytes) => record_output(st, bytes),
            GraphicsFrame::Image(frame) => st.ring.record_graphics(DaemonMsg::Image(frame.clone())),
            GraphicsFrame::Place(frame) => st
                .ring
                .record_graphics(DaemonMsg::PlaceImage(frame.clone())),
            GraphicsFrame::Delete(frame) => st
                .ring
                .record_graphics(DaemonMsg::DeleteImage(frame.clone())),
            GraphicsFrame::ClipboardWrite(_) => {}
        }
    }
}

fn record_output(st: &mut PaneState, bytes: &[u8]) {
    st.ring.append(bytes);
    st.modes.feed(bytes);
}

/// A pane with no client attached has nobody to answer its queries, and a
/// replay drops replies, so one asked then is never answered. Programs wait on
/// these: Claude Code ends its OSC 11 theme check with DA1 and hangs on it,
/// skipping every later check, so the theme flips tty7 reports never reach it.
///
/// Returns the queries the daemon owes an answer to. With a client attached
/// the client answers, so none are owed — except [`Query::CellSize`], which no
/// client can answer: the emulator has no `CSI 16 t` handler, and the numbers
/// come from the pty size the daemon itself maintains. It is answered whether
/// or not anyone is attached, or every sender that asks (pi does, to size the
/// images it draws) is left guessing at the cell size.
///
/// Read under the state lock; the answers are written by [`answer_queries`]
/// after it is released, because a pty whose program is not reading its input
/// blocks the write, and nothing else that needs this pane's state should wait
/// on that.
fn owed_queries(st: &mut PaneState) -> (Vec<Query>, WinSize) {
    let attached = st.subscriber.is_some();
    let asked = st.modes.take_queries();
    let owed = asked
        .into_iter()
        .filter(|query| match query {
            Query::CellSize => true,
            _ => !attached,
        })
        .collect();
    (owed, st.ring.size())
}

/// What a client's emulator would have answered `query` with, `dark` being
/// the theme the window last drew, `size` the pane's.
fn detached_reply(query: Query, dark: bool, size: WinSize) -> Vec<u8> {
    match query {
        // alacritty_terminal's `identify_terminal`: a VT102.
        Query::DeviceAttributes => b"\x1b[?6c".to_vec(),
        Query::ColorScheme if dark => b"\x1b[?997;1n".to_vec(),
        Query::ColorScheme => b"\x1b[?997;2n".to_vec(),
        // `CSI 6 ; height ; width t`, in device pixels — the same cell size the
        // pty is given as `ws_xpixel`/`ws_ypixel`. A pane that has not been
        // sized yet has no answer to give, and a `0;0` cell is worse than
        // silence: a sender divides by it to work out how many cells an image
        // spans.
        Query::CellSize => format!("\x1b[6;{};{}t", size.cell_h, size.cell_w).into_bytes(),
    }
}

fn answer_queries(writer: &Mutex<Box<dyn Write + Send>>, owed: &[Query], size: WinSize) {
    if owed.is_empty() {
        return;
    }
    // An unsized pane (no client has reported metrics yet) gets no `CSI 16 t`
    // answer at all — see `detached_reply`.
    let sized = size.cell_w > 0 && size.cell_h > 0;
    let dark = owed.contains(&Query::ColorScheme) && crate::core::machine::appearance().dark;
    if let Ok(mut writer) = writer.lock() {
        for &query in owed {
            if query == Query::CellSize && !sized {
                continue;
            }
            let _ = writer.write_all(&detached_reply(query, dark, size));
        }
        let _ = writer.flush();
    }
}

/// Everything a client needs to rebuild the pane's screen and status, in the
/// order it has to be applied.
///
/// `foreground_command` is the answer to "does a program other than the shell
/// own the terminal right now?", asked of the pty rather than of the pane's
/// stored state. It gates the prompt report, and that gate is not cosmetic —
/// see [`replayed_at_prompt`].
fn replay_state(st: &PaneState, subscriber: &Sender<DaemonMsg>, foreground_command: bool) -> usize {
    // What the replay queues is charged to the stream's gate like live output,
    // by the same measure its writer credits back (`gated_len`).
    let mut queued = 0;
    let mut send = |msg: DaemonMsg| {
        let len = gated_len(&msg);
        if subscriber.send(msg).is_ok() {
            queued += len;
        }
    };
    // Ahead of the ring, not after it: a client that is put into the alternate
    // screen first paints the replayed frames into the buffer they belong to.
    //
    // Only the modes the ring cannot switch on itself, though. Re-entering an
    // alternate screen the ring still carries is not a harmless duplicate —
    // the emulator makes `?1049h` a no-op when the mode is already on, so the
    // ring's own copy stops clearing the alternate screen, and everything the
    // ring holds from *before* that sequence (the shell scrollback the user
    // had behind the program) is painted into the alternate buffer, which has
    // no history to keep it and is left behind when the program exits. What
    // the ring carries always wins on its own terms.
    if let Some(modes) = st
        .modes
        .replay_prelude(&st.ring.head_modes, &st.ring.modes())
    {
        send(DaemonMsg::Snapshot(modes));
    }
    st.ring.replay(&mut send);
    if st.shell.active {
        send(DaemonMsg::Prompt {
            active: st.shell.active,
            at_prompt: replayed_at_prompt(st, foreground_command),
            last_exit: st.shell.last_exit_code,
        });
    }
    if st.remote.is_some() {
        send(DaemonMsg::RemoteContext(st.remote.clone()));
    }
    // After the remote context, never before it. A client drops its cwd on
    // every `RemoteContext`, because live that frame means the pane just hopped
    // and the old directory belongs to the other side. Replayed, it is only
    // the standing context, and `st.cwd` is already the far shell's own report
    // (`apply_remote_context` clears it on every hop). Sent first, it would be
    // wiped, and a native SSH pane reopened by a client would have no remote
    // directory for ⌘T or a split to start the new pane in until its next
    // prompt.
    if let Some(cwd) = &st.cwd {
        send(DaemonMsg::Cwd(cwd.clone()));
    }
    if let Some(phase) = &st.ssh_phase {
        send(DaemonMsg::SshStatus {
            phase: phase.clone(),
        });
    }
    if st.agent.is_some() {
        send(DaemonMsg::Agent(st.agent));
    }
    if st.agent_session.is_some() {
        send(DaemonMsg::AgentStatus(st.agent_session.clone()));
    }
    if !st.alive {
        send(DaemonMsg::Exited { code: st.exit_code });
    }
    queued
}

/// Whether a replay may tell the client the pane is sitting at a shell prompt.
///
/// `st.shell.at_prompt` is only ever as fresh as the last OSC 133 mark the pane
/// produced, and a mark can stay the last word for hours: a shell that printed
/// its prompt (`133;B`) and then handed the terminal to a full-screen program
/// which emits no `133;C` of its own leaves the flag set for as long as that
/// program runs. The live path already declines to believe such a mark — the
/// reader drops `at_prompt` from any prompt mark that arrives while a
/// foreground command owns the pty — but the replay re-asserted the stored
/// value with no check at all.
///
/// That gap is what #711 is. A client that hears "at a prompt" scrubs the TUI
/// modes it finds in its grid, the alternate screen included, on the reasoning
/// that no full-screen program can own a pane whose shell is prompting. On a
/// replay the alternate screen it finds is the one the ring *just rebuilt*, so
/// the scrub swaps it away and leaves the primary screen underneath: the shell
/// banner and the command line the pane was born with. The program is still
/// there, still painting differential updates, now into a grid that no longer
/// holds what those updates are differences from — which is why the pane came
/// back as a few fragments on an empty screen, and why only a resize (a real
/// `SIGWINCH`, a real repaint) put it back.
///
/// Asking the pty closes the gap without costing the scrub its purpose: when
/// the shell really is prompting, no command is in the foreground, the report
/// goes out unchanged, and a genuinely stranded alt screen (an `ssh` that died
/// mid-`vim`) still heals on reattach.
fn replayed_at_prompt(st: &PaneState, foreground_command: bool) -> bool {
    st.shell.at_prompt && !foreground_command
}

/// How long the pty stays at the transient size of a [`redraw_nudge`]. Two
/// size changes in one breath reach a program as one `SIGWINCH` (the kernel
/// does not queue them), and a program that reads the size only once it gets
/// around to the signal finds it unchanged and skips the repaint. Long enough
/// for it to see the first size, short enough that nobody looks at it.
const REDRAW_NUDGE_SETTLE: Duration = Duration::from_millis(50);

/// A pane reattached again this soon after a nudge is not nudged again: the
/// repaint the last one asked for is already in the ring, or on its way.
const REDRAW_NUDGE_COOLDOWN: Duration = Duration::from_secs(2);

/// Whether a client that was just handed the replay needs the program on the
/// pane to repaint, and if so the size to put the pty at for a moment to make
/// it (#1122). Records the nudge, so a burst of reattaches makes one.
///
/// A full-screen program paints its whole screen once, after `?1049h`, and
/// from then on only what changed. The ring keeps the last 8 MiB, so a program
/// that has run long enough has had that first paint, and its `?1049h`, pushed
/// out of the front. The replay prelude still puts the client into the
/// alternate screen, but what follows is a stream of differences from a screen
/// the client never saw, painted onto an empty one. The client has nothing to
/// rebuild it from, and neither has the daemon, which keeps no screen; only
/// the program can draw it again, and the one request every full-screen
/// program answers with a full repaint is a change of size. Asking for the
/// size it already has does nothing — the kernel sends no `SIGWINCH` for it —
/// so the pty steps one row away and back.
///
/// Only when all of it holds: the pane is in the alternate screen and the ring
/// no longer carries the switch into it (which is to say the ring has dropped
/// its front, and with it the first paint), a program owns the pane, and the
/// pane is alive. Anything else — a shell, a program whose start is still in
/// the ring — replays whole, and is left alone.
fn redraw_nudge(
    st: &mut PaneState,
    foreground_program: bool,
    now: std::time::Instant,
) -> Option<WinSize> {
    use crate::core::term_modes::ALT_SCREEN;
    if !st.alive || !foreground_program || !st.modes.is_on(ALT_SCREEN) {
        return None;
    }
    if st
        .last_redraw_nudge
        .is_some_and(|at| now.saturating_duration_since(at) < REDRAW_NUDGE_COOLDOWN)
    {
        return None;
    }
    // Last, for it folds the whole ring.
    if st.ring.modes().is_on(ALT_SCREEN) {
        return None;
    }
    st.last_redraw_nudge = Some(now);
    let size = st.ring.size();
    let rows = if size.rows > 1 {
        size.rows - 1
    } else {
        size.rows + 1
    };
    Some(WinSize { rows, ..size })
}

/// The two steps of a nudge: `transient` now, and after `settle` whatever
/// `settled` says the pane's size is by then (`None`: leave it, the pane is
/// gone). The second step runs on its own thread so the attach that asked for
/// it is not held up.
fn run_redraw_nudge(
    transient: WinSize,
    settle: Duration,
    resize: Box<dyn Fn(WinSize) + Send>,
    settled: impl FnOnce() -> Option<WinSize> + Send + 'static,
) -> std::io::Result<JoinHandle<()>> {
    resize(transient);
    std::thread::Builder::new()
        .name("tty7-redraw-nudge".into())
        .spawn(move || {
            std::thread::sleep(settle);
            if let Some(size) = settled() {
                resize(size);
            }
        })
}

#[cfg(test)]
fn attach_subscriber(st: &mut PaneState, subscriber: Sender<DaemonMsg>) -> u64 {
    attach_subscriber_with_permissions(st, subscriber, &OutputGate::new(), false, false)
}

/// The one place a pane's clipboard permission is decided. A pane that carries
/// its own spec keeps that spec's answer whatever the controller claims; every
/// other pane is exactly as permitted as the client controlling it says.
fn set_clipboard_permission(st: &mut PaneState, controller_says: bool) {
    st.allow_remote_clipboard_write = st.clipboard_write_from_spec.unwrap_or(controller_says);
}

/// The new controller's gate starts from what its replay queued, under the
/// state lock: output fanned out after the lock is released is the new
/// stream's, and a reset done later would wipe its charge.
fn attach_subscriber_with_permissions(
    st: &mut PaneState,
    subscriber: Sender<DaemonMsg>,
    gate: &OutputGate,
    allow_remote_clipboard_write: bool,
    foreground_command: bool,
) -> u64 {
    st.subscriber_epoch += 1;
    st.lease_watch = false;
    set_clipboard_permission(st, allow_remote_clipboard_write);
    gate.reset();
    gate.add(replay_state(st, &subscriber, foreground_command));
    st.subscriber = Some(subscriber);
    st.subscriber_epoch
}

fn observe_subscriber(
    st: &mut PaneState,
    observer: Sender<DaemonMsg>,
    gate: Arc<OutputGate>,
    foreground_command: bool,
) -> u64 {
    st.observer_seq += 1;
    // Charge the replay as usual. The budget check allows its undrained
    // portion in addition to the bounded live backlog; the writer credits
    // replay bytes first because it writes this channel in order.
    let replay_bytes = replay_state(st, &observer, foreground_command);
    gate.add(replay_bytes);
    st.observers.push(Observer {
        id: st.observer_seq,
        tx: observer,
        gate,
        replay_bytes: replay_bytes as i64,
    });
    st.observer_seq
}

fn agent_state_snapshot(st: &PaneState) -> Option<crate::daemon::control::PaneAgentState> {
    st.agent_session
        .clone()
        .map(|state| crate::daemon::control::PaneAgentState {
            pane_id: st.id,
            agent: st.agent,
            state,
        })
}

/// What the daemon has learned about a pane that the machine tree wants to
/// hold. Compared before and after each read, and written out only when it
/// moved — every field here costs a `PaneFacts` delta to every attached client.
#[derive(Debug, PartialEq)]
struct ObservedFacts {
    cwd: Option<String>,
    osc_title: Option<String>,
    agent: Option<crate::core::machine::AgentFacts>,
    shell: Option<ShellSpec>,
}

fn observed_facts(st: &PaneState) -> ObservedFacts {
    let cwd = st.cwd.as_ref().map(|p| p.to_string_lossy().into_owned());
    let agent = st.agent.map(|agent| crate::core::machine::AgentFacts {
        agent,
        session_id: st.agent_session.as_ref().and_then(|s| s.session_id.clone()),
        launch_argv: st
            .agent_session
            .as_ref()
            .and_then(|s| s.launch_argv.clone())
            .or_else(|| st.agent_argv.clone()),
        status: st.agent_session.as_ref().map(|s| s.status),
    });
    ObservedFacts {
        cwd,
        osc_title: st.osc_title.clone(),
        agent,
        shell: st.shell_spec.clone(),
    }
}

fn publish_facts(pane: u64, alive: bool, after: ObservedFacts) {
    crate::core::machine::observe_pane(pane, |p| {
        if after.cwd.is_some() {
            p.cwd = after.cwd;
        }
        // Unlike the others this one is also cleared by a reset, so it is
        // assigned either way.
        p.osc_title = after.osc_title;
        p.agent = after.agent;
        if after.shell.is_some() {
            p.shell = after.shell;
        }
        if alive {
            p.live = true;
        }
    });
}

fn facts_changed(before: &ObservedFacts, after: &ObservedFacts) -> bool {
    before.cwd != after.cwd
        || before.osc_title != after.osc_title
        || agent_facts_changed(before.agent.as_ref(), after.agent.as_ref())
        || before.shell != after.shell
}

fn agent_facts_changed(
    before: Option<&crate::core::machine::AgentFacts>,
    after: Option<&crate::core::machine::AgentFacts>,
) -> bool {
    match (before, after) {
        (None, None) => false,
        (Some(a), Some(b)) => {
            a.agent != b.agent
                || a.session_id != b.session_id
                || a.launch_argv != b.launch_argv
                || a.status != b.status
        }
        _ => true,
    }
}

fn apply_signals(st: &mut PaneState, signals: SniffSignals) {
    if let Some(cwd) = signals.cwd {
        if st.cwd.as_ref() != Some(&cwd) {
            notify(st, DaemonMsg::Cwd(cwd.clone()));
            st.cwd = Some(cwd);
        }
    }
    if let Some(title) = signals.title {
        // No `notify`: a window renders its own tabs from its own terminal,
        // which parsed the same sequence. This is only for the tree.
        st.osc_title = (!title.is_empty()).then_some(title);
    }
    for shell in signals.shell {
        #[cfg(windows)]
        if shell_mark_capture_changed(&st.shell, &shell) {
            apply_agent(
                st,
                agent_from_shell_mark(&shell, &crate::core::config::agent_detection_aliases()),
            );
        }
        st.shell = shell.clone();
        notify(
            st,
            DaemonMsg::Prompt {
                active: shell.active,
                at_prompt: shell.at_prompt,
                last_exit: shell.last_exit_code,
            },
        );
    }
    apply_agent_signals(st, signals.agent_events, signals.notification);
}

#[cfg_attr(not(windows), allow(dead_code))]
fn shell_mark_capture_changed(prev: &ShellState, next: &ShellState) -> bool {
    prev.command != next.command
}

#[cfg_attr(not(windows), allow(dead_code))]
fn agent_from_shell_mark(
    shell: &ShellState,
    custom: &std::collections::HashMap<String, String>,
) -> Option<(crate::core::cli_agent::CLIAgent, Vec<String>)> {
    let cmd = shell.command.as_deref()?;
    let agent = crate::core::cli_agent::CLIAgent::detect_from_command_with(cmd, custom)?;
    Some((agent, crate::core::cli_agent::command_argv(cmd)))
}

/// Start waiting out an interrupt key on a pane whose agent is mid-turn.
///
/// The key only *may* have stopped the turn — it also dismisses menus and
/// clears half-typed input — so nothing changes until [`INTERRUPT_SETTLE`]
/// passes with no hook event. A guess that still turns out wrong is undone by
/// the agent's next finished tool ([`AgentSessionState::apply_event`]).
///
/// [`AgentSessionState::apply_event`]: crate::core::cli_agent::AgentSessionState::apply_event
fn arm_interrupt(state: &Arc<Mutex<PaneState>>) {
    let generation = {
        let mut st = state.lock().unwrap();
        let armable = st
            .agent_session
            .as_ref()
            .is_some_and(|s| s.rich && s.mid_turn());
        if !armable || st.agent_clock.interrupt_pending {
            return;
        }
        st.agent_clock.interrupt_pending = true;
        st.agent_clock.generation
    };
    let waiter = state.clone();
    let spawned = std::thread::Builder::new()
        .name("tty7-agent-interrupt".into())
        .spawn(move || {
            std::thread::sleep(INTERRUPT_SETTLE);
            let mut st = waiter.lock().unwrap();
            settle_interrupt(&mut st, generation);
        });
    if spawned.is_err() {
        state.lock().unwrap().agent_clock.interrupt_pending = false;
    }
}

fn settle_interrupt(st: &mut PaneState, armed_at: u64) {
    st.agent_clock.interrupt_pending = false;
    if st.agent_clock.generation != armed_at || !st.alive {
        return;
    }
    let Some(sess) = st.agent_session.as_mut().filter(|s| s.mid_turn()) else {
        return;
    };
    let before = sess.status;
    sess.assume_interrupted();
    sess.note_transition(Some(before), unix_ms());
    notify(st, DaemonMsg::AgentStatus(st.agent_session.clone()));
}

/// Forget what the agent of a pane that has exited was asking: with its
/// process gone, nothing is left to take an answer.
fn drop_agent_prompt(st: &mut PaneState) {
    if st.agent_session.as_mut().is_some_and(|s| s.drop_prompt()) {
        notify(st, DaemonMsg::AgentStatus(st.agent_session.clone()));
    }
}

/// Give up on a turn that has said nothing for [`AGENT_STALE_AFTER`]. Run by
/// the daemon's periodic sweep, since a silent pane produces nothing that
/// would otherwise wake anything up to notice.
fn expire_stale_agent(st: &mut PaneState, now: std::time::Instant) {
    let working = st
        .agent_session
        .as_ref()
        .is_some_and(|s| s.status == crate::core::cli_agent::AgentStatus::Working);
    if !working {
        return;
    }
    let since = *st.agent_clock.last_event.get_or_insert(now);
    if now.saturating_duration_since(since) < AGENT_STALE_AFTER {
        return;
    }
    if let Some(sess) = st.agent_session.as_mut() {
        let before = sess.status;
        sess.assume_stale();
        sess.note_transition(Some(before), unix_ms());
    }
    notify(st, DaemonMsg::AgentStatus(st.agent_session.clone()));
}

fn apply_agent_signals(
    st: &mut PaneState,
    events: Vec<crate::core::cli_agent::AgentEvent>,
    notification: Option<String>,
) {
    use crate::core::cli_agent::{AgentSessionState, AgentStatus};

    if events.is_empty() && notification.is_none() {
        return;
    }
    let before = st.agent_session.clone();
    let now_ms = unix_ms();

    for event in &events {
        // A hook names the agent that emitted it. Once this pane has a
        // foreground agent, a different one's session id must not land here:
        // omp forking with a Claude UUID is "session not found".
        if let (Some(current), Some(from)) = (st.agent, event.agent)
            && current != from
        {
            continue;
        }
        if st.agent.is_none() && event.agent.is_some() {
            st.agent = event.agent;
            notify(st, DaemonMsg::Agent(st.agent));
        }
        st.agent_clock.generation = st.agent_clock.generation.wrapping_add(1);
        st.agent_clock.last_event = Some(std::time::Instant::now());
        // Stamped per event: a status that moves and comes back within one
        // batch (Done, a new prompt, Done again) began a fresh spell.
        let sess = st
            .agent_session
            .get_or_insert_with(AgentSessionState::default);
        let was = sess.status;
        sess.apply_event(event);
        sess.note_transition(Some(was), now_ms);
    }

    if let Some(body) = notification
        && st.agent.is_some()
        && !st.agent_session.as_ref().is_some_and(|s| s.rich)
    {
        let sess = st
            .agent_session
            .get_or_insert_with(AgentSessionState::default);
        sess.status = AgentStatus::Waiting;
        sess.message = Some(body);
    }

    if let (Some(sess), Some(argv)) = (&mut st.agent_session, &st.agent_argv)
        && sess.launch_argv.is_none()
    {
        sess.launch_argv = Some(argv.clone());
    }

    // The notification-only path, and a session this batch created.
    if let Some(sess) = st.agent_session.as_mut() {
        sess.note_transition(before.as_ref().map(|b| b.status), now_ms);
    }

    if st.agent_session != before {
        notify(st, DaemonMsg::AgentStatus(st.agent_session.clone()));
    }
}

/// Wall-clock milliseconds, for the [`AgentSessionState::since_ms`] stamp a
/// client reads back as an age. Not an `Instant`: the stamp crosses the
/// socket and survives a handoff to the next daemon.
///
/// [`AgentSessionState::since_ms`]: crate::core::cli_agent::AgentSessionState::since_ms
fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn apply_probed_cwd(st: &mut PaneState, probed: Option<PathBuf>) {
    let Some(probed) = probed else {
        return;
    };
    if st.remote.is_some() {
        return;
    }
    if st.cwd.as_deref().is_some_and(|cur| same_dir(cur, &probed)) {
        return;
    }
    notify(st, DaemonMsg::Cwd(probed.clone()));
    st.cwd = Some(probed);
}

/// Whether a report from a process outside the pane it names still belongs
/// to it, because the agent it is about runs its hooks there by design.
///
/// Prime Agent's TUI hands each session to a background daemon — started by
/// the first session, detached, and outliving it — which runs that session's
/// extensions, tty7's bridge among them, with the environment of the TUI that
/// asked for it. The report's `$TTY7_PANE` is therefore right while the
/// process is never under the pane's shell. Taking it on the pane's word is
/// safe as long as that pane is running Prime Agent itself.
fn owns_detached_report(
    reported: Option<crate::core::cli_agent::CLIAgent>,
    running: Option<crate::core::cli_agent::CLIAgent>,
) -> bool {
    use crate::core::cli_agent::CLIAgent;
    reported == Some(CLIAgent::PrimeAgent) && running == reported
}

/// A pane as a Codex hook report sees it: whether Codex runs in it, where,
/// and which session it last reported.
#[derive(Debug, Clone)]
pub struct CodexCandidate {
    pub pane: u64,
    pub runs_codex: bool,
    pub cwd: Option<PathBuf>,
    pub session: Option<String>,
}

/// The pane a Codex hook's report belongs to.
///
/// Codex runs its hooks in its app-server: one background process that every
/// Codex session on the machine talks to, started by whichever session came
/// first and outliving it. A hook therefore carries that first session's
/// environment — its `$TTY7_PANE` — and runs under that pane's shell only for
/// as long as that session lasts, so neither says which pane the report is
/// about. The report does: its session, then its directory. A pane that has
/// already reported the session owns it; otherwise it is the one pane running
/// Codex in that directory, or among every Codex pane when none runs there
/// (`codex -C` leaves the shell elsewhere). Of several, a session `/new`
/// started (`cleared`) goes to one that had a session before and any other to
/// one yet to report, and the named pane breaks a tie that still stands.
/// `None` is no pane, or no telling which.
///
/// jcode is built the same way — its sessions share one background server
/// that runs every session's hooks with the environment of whichever client
/// started it — so its reports take the same road, with `runs_codex` meaning
/// "runs jcode".
pub fn codex_report_target(
    panes: &[CodexCandidate],
    named: u64,
    session: Option<&str>,
    cwd: Option<&Path>,
    cleared: bool,
) -> Option<u64> {
    let codex = || panes.iter().filter(|p| p.runs_codex);
    if let Some(session) = session
        && let Some(owner) = codex().find(|p| p.session.as_deref() == Some(session))
    {
        return Some(owner.pane);
    }
    let here: Vec<&CodexCandidate> = codex()
        .filter(|p| {
            cwd.zip(p.cwd.as_deref())
                .is_some_and(|(cwd, c)| same_dir(c, cwd))
        })
        .collect();
    let pool = if here.is_empty() {
        codex().collect()
    } else {
        here
    };
    let likely: Vec<&CodexCandidate> = pool
        .iter()
        .copied()
        .filter(|p| p.session.is_some() == cleared)
        .collect();
    let pool = if likely.is_empty() { pool } else { likely };
    match pool.as_slice() {
        [only] => Some(only.pane),
        [] => None,
        several => several.iter().find(|p| p.pane == named).map(|p| p.pane),
    }
}

fn same_dir(a: &Path, b: &Path) -> bool {
    a == b
        || match (a.canonicalize(), b.canonicalize()) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        }
}

/// Take a batch of prompt marks out of the local line editor's reach.
///
/// Called when a foreground program owns the pty, which means the marks are
/// being relayed — an `ssh` passing the far shell's prompt through, a nested
/// shell drawing its own. The local editor must not engage on those, so
/// `at_prompt` is cleared across the whole batch.
///
/// [`ShellState::mark_at_prompt`] is deliberately left standing: it is the
/// same marks read for a different question, and on a remote pane it is the
/// only thing this machine knows about the far shell (#840). Because of it,
/// dedup has to compare what is actually emitted rather than the whole struct
/// — two marks that used to collapse into one `Prompt` message must still
/// collapse when only their unsuppressed twin tells them apart, and the
/// survivor has to carry the *newest* twin: a whole turn can arrive in one read
/// (`D`, the prompt's `A`/`B`, then the next command's `C`), and dropping the
/// last entry's reading would hand the pane back a prompt it has already left.
fn suppress_relayed_prompt_marks(shell: &mut Vec<ShellState>) {
    for s in shell.iter_mut() {
        s.at_prompt = false;
    }
    shell.dedup_by(|a, b| {
        let same = a.active == b.active
            && a.at_prompt == b.at_prompt
            && a.last_exit_code == b.last_exit_code
            && a.command == b.command;
        // `dedup_by` keeps `b`, the earlier of the pair, and drops `a`. Move
        // the reading over first so the collapse costs a `Prompt` message and
        // nothing else.
        if same {
            b.mark_at_prompt = a.mark_at_prompt;
        }
        same
    });
}

fn apply_remote_context(st: &mut PaneState, remote: Option<RemoteContext>) {
    if st.remote == remote {
        return;
    }
    st.cwd = None;
    // A new far side has to prove its own shell integration. The mark that is
    // standing right now belongs to whatever the pane was before this hop —
    // the near shell's "I started `ssh`", or the previous host's prompt.
    st.remote_prompt_seen = false;
    notify(st, DaemonMsg::RemoteContext(remote.clone()));
    st.remote = remote;
}

/// Record that this read carried a prompt mark while the pane was remote.
///
/// Called *after* [`apply_remote_context`], not with the signals: the read that
/// first sees a pane as remote is very often the one carrying the far shell's
/// opening prompt, and latching before the hop was applied would throw exactly
/// that mark away — the reset above would clear it a line later. Ordering it
/// here means the far side's first prompt counts, which is what makes a later
/// "not at a prompt" mean "the remote is busy" rather than "we never heard
/// from it" (#840).
fn latch_remote_prompt(st: &mut PaneState, saw_prompt_mark: bool) {
    st.remote_prompt_seen |= saw_prompt_mark && st.remote.is_some();
}

fn apply_agent(
    st: &mut PaneState,
    detected: Option<(crate::core::cli_agent::CLIAgent, Vec<String>)>,
) {
    let (agent, argv) = match detected {
        Some((agent, argv)) => (Some(agent), Some(argv)),
        None => (None, None),
    };
    if st.agent == agent {
        stamp_launch_argv(st, argv);
        seed_resumed_session(st);
        return;
    }
    // The session belongs to whoever was in the foreground. Switching from
    // Claude to omp (or back to the shell) must not keep the previous id.
    if st.agent_session.is_some() {
        st.agent_session = None;
        st.agent_clock.generation = st.agent_clock.generation.wrapping_add(1);
        st.agent_clock.last_event = None;
        notify(st, DaemonMsg::AgentStatus(None));
    }
    if agent.is_none() {
        st.agent_argv = None;
    }
    notify(st, DaemonMsg::Agent(agent));
    st.agent = agent;
    stamp_launch_argv(st, argv);
    seed_resumed_session(st);
}

/// Take the session id off a command line that resumes one by name, for an
/// agent that would otherwise not say which until its first turn (#1260).
/// Only fills a gap: an id the agent reported itself always stands.
fn seed_resumed_session(st: &mut PaneState) {
    let (Some(agent), Some(argv)) = (st.agent, st.agent_argv.as_ref()) else {
        return;
    };
    if st
        .agent_session
        .as_ref()
        .is_some_and(|s| s.session_id.is_some())
    {
        return;
    }
    let Some(id) = agent.resumed_session_id(argv) else {
        return;
    };
    let argv = argv.clone();
    let sess = st
        .agent_session
        .get_or_insert_with(crate::core::cli_agent::AgentSessionState::default);
    sess.session_id = Some(id);
    sess.launch_argv.get_or_insert(argv);
    notify(st, DaemonMsg::AgentStatus(st.agent_session.clone()));
}

fn stamp_launch_argv(st: &mut PaneState, argv: Option<Vec<String>>) {
    let Some(argv) = argv else { return };
    if argv.is_empty() {
        return;
    }
    if st.agent_argv.as_ref() == Some(&argv) {
        return;
    }
    st.agent_argv = Some(argv.clone());
    if let Some(sess) = &mut st.agent_session
        && sess.launch_argv.as_ref() != Some(&argv)
    {
        sess.launch_argv = Some(argv);
        notify(st, DaemonMsg::AgentStatus(st.agent_session.clone()));
    }
}

fn foreground_command_running(
    master: &Mutex<Option<Box<dyn MasterPty + Send>>>,
    shell_pid: Option<u32>,
) -> bool {
    is_foreground_command(pty_foreground_pgid(master), shell_pid)
}

#[cfg(unix)]
fn pty_foreground_pgid(master: &Mutex<Option<Box<dyn MasterPty + Send>>>) -> Option<i32> {
    master
        .lock()
        .ok()
        .and_then(|m| m.as_ref().and_then(|m| m.process_group_leader()))
}

#[cfg(not(unix))]
fn pty_foreground_pgid(_master: &Mutex<Option<Box<dyn MasterPty + Send>>>) -> Option<i32> {
    None
}

fn is_foreground_command(fg_pgid: Option<i32>, shell_pid: Option<u32>) -> bool {
    match (fg_pgid, shell_pid) {
        (Some(pg), Some(shell)) if pg > 0 => pg as u32 != shell,
        _ => false,
    }
}

#[cfg(target_os = "macos")]
fn foreground_cwd(
    master: &Mutex<Option<Box<dyn MasterPty + Send>>>,
    shell_pid: Option<u32>,
) -> Option<PathBuf> {
    use std::ffi::CStr;

    let read_cwd = |pid: i32| -> Option<PathBuf> {
        if pid <= 0 {
            return None;
        }
        let mut vinfo: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
        let ret = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDVNODEPATHINFO,
                0,
                &mut vinfo as *mut _ as *mut libc::c_void,
                size,
            )
        };
        if ret != size {
            return None;
        }
        let s = unsafe { CStr::from_ptr(vinfo.pvi_cdir.vip_path.as_ptr() as *const libc::c_char) }
            .to_str()
            .ok()?;
        if s.is_empty() {
            None
        } else {
            Some(PathBuf::from(s))
        }
    };

    pty_foreground_pgid(master)
        .and_then(read_cwd)
        .or_else(|| read_cwd(shell_pid.map(|p| p as i32).unwrap_or(0)))
}

#[cfg(target_os = "linux")]
fn foreground_cwd(
    master: &Mutex<Option<Box<dyn MasterPty + Send>>>,
    shell_pid: Option<u32>,
) -> Option<PathBuf> {
    let read_cwd = |pid: i32| -> Option<PathBuf> {
        if pid <= 0 {
            return None;
        }
        let cwd = std::fs::read_link(format!("/proc/{pid}/cwd")).ok()?;
        cwd.is_dir().then_some(cwd)
    };
    pty_foreground_pgid(master)
        .and_then(read_cwd)
        .or_else(|| read_cwd(shell_pid.map(|p| p as i32).unwrap_or(0)))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn foreground_cwd(
    _master: &Mutex<Option<Box<dyn MasterPty + Send>>>,
    _shell_pid: Option<u32>,
) -> Option<PathBuf> {
    None
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn foreground_remote_context(
    master: &Mutex<Option<Box<dyn MasterPty + Send>>>,
) -> Option<RemoteContext> {
    let pid = master
        .lock()
        .ok()
        .and_then(|m| m.as_ref().and_then(|m| m.process_group_leader()))?;
    let argv = crate::daemon::remote::foreground_argv(pid)?;
    crate::daemon::remote::parse_ssh_invocation(&argv).map(|inv| inv.context)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn foreground_remote_context(
    _master: &Mutex<Option<Box<dyn MasterPty + Send>>>,
) -> Option<RemoteContext> {
    None
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn foreground_agent(
    master: &Mutex<Option<Box<dyn MasterPty + Send>>>,
) -> Option<Option<(crate::core::cli_agent::CLIAgent, Vec<String>)>> {
    let detect = || {
        let pid = master
            .lock()
            .ok()
            .and_then(|m| m.as_ref().and_then(|m| m.process_group_leader()))?;
        let argv = crate::daemon::remote::foreground_argv(pid)?;
        let agent = crate::core::cli_agent::CLIAgent::detect_from_argv_with(
            &argv,
            &crate::core::config::agent_detection_aliases(),
        )?;
        Some((agent, argv))
    };
    Some(detect())
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn foreground_agent(
    _master: &Mutex<Option<Box<dyn MasterPty + Send>>>,
) -> Option<Option<(crate::core::cli_agent::CLIAgent, Vec<String>)>> {
    None
}

#[derive(Default, Clone, PartialEq, Eq)]
struct ShellState {
    active: bool,
    at_prompt: bool,
    /// `at_prompt` as the marks themselves read it, kept out of the
    /// suppression the reader applies when a foreground program is running.
    ///
    /// Two different questions share one pair of marks. "Should the local line
    /// editor engage?" must say no while `ssh` owns the pty, whoever drew the
    /// prompt — that is `at_prompt`. "Is anything running in this pane?" wants
    /// the opposite: the prompt an `ssh` is relaying belongs to the shell that
    /// is actually driving the pane, and it is the only thing this side can
    /// read about the far one. Keeping both means neither answer has to be
    /// derived from the other's.
    mark_at_prompt: bool,
    last_exit_code: Option<i32>,
    command: Option<String>,
}

#[derive(Default)]
struct SniffSignals {
    cwd: Option<PathBuf>,
    /// The last title the pane set in this read, already capped. `Some("")` is
    /// a reset — an empty OSC 0/2 clears the title rather than setting a blank
    /// one, the same way the GUI's terminal treats it.
    title: Option<String>,
    shell: Vec<ShellState>,
    agent_events: Vec<crate::core::cli_agent::AgentEvent>,
    notification: Option<String>,
}

struct OscSniffer {
    tok: OscTokenizer,
    shell: ShellState,
    /// Whether the title the pane is showing still belongs to something that
    /// is running — see [`crate::core::osc::TitleLifetime`] (#889).
    title_life: crate::core::osc::TitleLifetime,
    notes: crate::core::osc::Notifications,
}

impl OscSniffer {
    fn new() -> Self {
        Self {
            tok: OscTokenizer::new(&[b"0", b"2", b"7", b"133", b"9", b"99", b"777"]),
            shell: ShellState::default(),
            title_life: crate::core::osc::TitleLifetime::default(),
            notes: crate::core::osc::Notifications::default(),
        }
    }

    fn feed(&mut self, bytes: &[u8]) -> SniffSignals {
        let mut signals = SniffSignals::default();
        let shell = &mut self.shell;
        let title_life = &mut self.title_life;
        let notes = &mut self.notes;
        self.tok.feed(bytes, |payload| {
            // In stream order, so that a shell which re-titles itself right
            // after the `D` mark gets the last word over the retirement.
            if title_life.saw(payload) == crate::core::osc::TitleEffect::Retire {
                signals.title = Some(String::new());
            }
            if let Some(path) = parse_osc7(payload) {
                signals.cwd = Some(path);
            } else if let Some(title) = parse_osc_title(payload) {
                signals.title = Some(title);
            } else if let Some(rest) = payload.strip_prefix(b"133;") {
                if handle_osc133(shell, rest) {
                    match signals.shell.last_mut() {
                        Some(last) if last.at_prompt == shell.at_prompt => {
                            *last = shell.clone();
                        }
                        _ => signals.shell.push(shell.clone()),
                    }
                }
            } else if let Some(event) = crate::core::cli_agent::parse_agent_event(payload) {
                signals.agent_events.push(event);
            } else if let Some((title, body)) = notes.parse(payload) {
                if title.as_deref() != Some(crate::core::cli_agent::AGENT_EVENT_SENTINEL) {
                    signals.notification = Some(body);
                }
            }
        });
        signals
    }
}

fn handle_osc133(shell: &mut ShellState, rest: &[u8]) -> bool {
    shell.active = true;
    match rest.first() {
        Some(b'A') | Some(b'B') => shell.at_prompt = true,
        Some(b'C') => {
            shell.at_prompt = false;
            shell.command = rest
                .strip_prefix(b"C;")
                .map(|c| String::from_utf8_lossy(&percent_decode(c)).into_owned())
                .filter(|s| !s.trim().is_empty());
        }
        Some(b'D') => {
            shell.at_prompt = true;
            shell.command = None;
            shell.last_exit_code = rest
                .strip_prefix(b"D;")
                .and_then(|c| std::str::from_utf8(c).ok())
                .and_then(|s| s.trim().parse::<i32>().ok());
        }
        _ => return false,
    }
    // The unsuppressed twin, set here so every arm gets it and no future arm
    // can forget to. Suppression happens later, on the reader thread, and only
    // ever touches `at_prompt`.
    shell.mark_at_prompt = shell.at_prompt;
    true
}

#[cfg(unix)]
fn path_from_bytes(bytes: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
}

#[cfg(not(unix))]
fn path_from_bytes(bytes: &[u8]) -> PathBuf {
    let s = String::from_utf8_lossy(bytes);
    PathBuf::from(strip_uri_drive_slash(s.as_ref()))
}

#[cfg_attr(unix, allow(dead_code))]
fn strip_uri_drive_slash(path: &str) -> &str {
    let b = path.as_bytes();
    if b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':' {
        &path[1..]
    } else {
        path
    }
}

pub(crate) fn parse_osc7(payload: &[u8]) -> Option<PathBuf> {
    let rest = payload.strip_prefix(b"7;")?;
    let path_bytes: &[u8] = if let Some(after) = rest.strip_prefix(b"file://") {
        let idx = after.iter().position(|&c| c == b'/')?;
        &after[idx..]
    } else if rest.first() == Some(&b'/') {
        rest
    } else {
        return None;
    };
    let decoded = percent_decode(path_bytes);
    if decoded.is_empty() {
        return None;
    }
    Some(path_from_bytes(&decoded))
}

/// Longest title the tree will keep. The window that owns the pane shows about
/// forty columns of it; the rest is only ever paid for — in `machine.json`, and
/// in a `PaneFacts` delta to every attached client — so it is cut here rather
/// than at each place that renders one.
const MAX_OSC_TITLE: usize = 256;

/// The title from an OSC 0 (icon *and* window) or OSC 2 (window) payload,
/// capped. An empty payload comes back as `Some("")`: that is a reset, which
/// the caller has to tell apart from "no title in this read".
///
/// OSC 1 is deliberately not read. It sets the icon name alone, which the GUI's
/// terminal ignores — and the point of recording a title at all is to agree
/// with what the GUI shows.
pub(crate) fn parse_osc_title(payload: &[u8]) -> Option<String> {
    let rest = payload
        .strip_prefix(b"0;")
        .or_else(|| payload.strip_prefix(b"2;"))?;
    let title = String::from_utf8_lossy(rest);
    let title = title.trim();
    Some(match title.chars().count() > MAX_OSC_TITLE {
        true => title.chars().take(MAX_OSC_TITLE).collect(),
        false => title.to_string(),
    })
}

fn percent_decode(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if input[i] == b'%' && i + 2 < input.len() {
            if let (Some(h), Some(l)) = (hex_val(input[i + 1]), hex_val(input[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(input[i]);
        i += 1;
    }
    out
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {

    /// Only Prime Agent's daemon reports from outside the pane, and only to a
    /// pane running Prime Agent.
    #[test]
    fn a_detached_report_is_taken_only_from_prime_agent_in_its_own_pane() {
        use super::owns_detached_report;
        use crate::core::cli_agent::CLIAgent;
        let prime = Some(CLIAgent::PrimeAgent);
        assert!(owns_detached_report(prime, prime));
        assert!(!owns_detached_report(prime, None));
        assert!(!owns_detached_report(prime, Some(CLIAgent::Pi)));
        assert!(!owns_detached_report(
            Some(CLIAgent::Pi),
            Some(CLIAgent::Pi)
        ));
        assert!(!owns_detached_report(None, prime));
    }

    /// A pane inherits the directory the last one *reported* — the logical
    /// path, `/tmp/x` and not the `/private/tmp/x` the kernel resolves it to.
    /// `cwd()` alone loses that: the shell falls back to `getcwd()` and one
    /// tab reads `/tmp/x` while the tab opened from it reads `/private/tmp/x`.
    /// `PWD` is what carries the name across, and what the shell checks.
    /// An AppImage launch leaves `ARGV0` in the daemon's environment; a zsh
    /// that inherits it renames every command it runs, which breaks Volta's
    /// shims (#1100).
    #[test]
    fn the_appimage_runtimes_argv0_does_not_reach_the_pane() {
        let mut cmd = CommandBuilder::new("/bin/sh");
        cmd.env("ARGV0", "./tty7-26.9.5-linux-x86_64.AppImage");
        apply_common_command_setup(&mut cmd, &None, 1, None, "sh");
        assert_eq!(cmd.get_env("ARGV0"), None);
    }

    #[cfg(unix)]
    #[test]
    fn an_inherited_directory_keeps_the_name_it_was_reached_by() {
        let mut cmd = CommandBuilder::new("/bin/sh");
        // `CommandBuilder` starts from this process's environment, so `PWD`
        // already names wherever the daemon happens to be. The pane's own
        // directory has to win over it.
        let inherited = cmd.get_env("PWD").map(std::ffi::OsStr::to_owned);
        let dir = Some(std::path::PathBuf::from("/tmp"));
        apply_common_command_setup(&mut cmd, &dir, 1, None, "sh");
        assert_ne!(cmd.get_env("PWD").map(std::ffi::OsStr::to_owned), inherited);
        assert_eq!(
            cmd.get_env("PWD"),
            Some(std::ffi::OsStr::new("/tmp")),
            "the shell is told which name it arrived by"
        );
    }
    use super::*;
    use crate::core::kitty_graphics::ImageDelete;
    use std::path::Path;

    #[test]
    fn observer_can_drain_large_image_replay_while_live_output_arrives() {
        use crate::core::kitty_graphics::Image;
        let mut st = test_state(true);
        let frame = Image {
            id: 7,
            transmit_only: true,
            data: vec![1; OBSERVER_BUDGET as usize + 1],
            ..Image::default()
        }
        .encode_frame();
        st.ring.record_graphics(DaemonMsg::Image(frame));
        let (tx, rx) = std::sync::mpsc::channel();
        let observer_gate = Arc::new(OutputGate::new());
        observe_subscriber(&mut st, tx, observer_gate.clone(), false);
        assert!(observer_gate.queued_bytes() > OBSERVER_BUDGET);
        fan_out_one(
            &mut st,
            DaemonMsg::Output(b"live".to_vec()),
            4,
            &OutputGate::new(),
        );
        assert_eq!(st.observers.len(), 1);
        let mut saw_live = false;
        while let Ok(msg) = rx.try_recv() {
            saw_live |= matches!(&msg, DaemonMsg::Output(bytes) if bytes == b"live");
            observer_gate.sub(gated_len(&msg));
        }
        assert!(saw_live);
        assert_eq!(observer_gate.queued_bytes(), 0);
        fan_out_one(
            &mut st,
            DaemonMsg::Output(vec![0; OBSERVER_BUDGET as usize + 1]),
            OBSERVER_BUDGET as usize + 1,
            &OutputGate::new(),
        );
        assert!(
            st.observers.is_empty(),
            "live backlog still has a bounded budget"
        );
    }

    #[test]
    fn graphics_capacity_preserves_text_scrollback() {
        use crate::core::kitty_graphics::{Image, Placement};
        let mut st = test_state(true);
        let image = Image {
            id: 7,
            width: 1,
            height: 1,
            data: vec![1, 2, 3, 4],
            transmit_only: true,
            ..Image::default()
        };
        let place = Placement {
            id: 7,
            placement: 1,
            cols: 1,
            rows: 1,
            src_x: 0,
            src_y: 0,
            src_w: 0,
            src_h: 0,
            cell_x: 0,
            cell_y: 0,
            z_index: 0,
        };
        record_ordered_output(
            &mut st,
            b"before",
            &[
                GraphicsFrame::Output(b"before".to_vec()),
                GraphicsFrame::Image(image.encode_frame()),
            ],
        );
        for placement in 1..=1100 {
            let placed = Placement { placement, ..place };
            record_ordered_output(&mut st, b"", &[GraphicsFrame::Place(placed.encode_frame())]);
        }
        record_output(&mut st, b"after");
        assert_eq!(st.ring.flatten(), b"beforeafter");
        let mut messages = Vec::new();
        st.ring.replay(&mut |msg| messages.push(msg));
        let text: Vec<u8> = messages
            .iter()
            .filter_map(|m| match m {
                DaemonMsg::Snapshot(b) => Some(b.as_slice()),
                _ => None,
            })
            .flatten()
            .copied()
            .collect();
        assert_eq!(text, b"beforeafter");
        assert!(messages.iter().any(|m| matches!(m, DaemonMsg::Image(frame) if Image::decode_frame(frame).is_some_and(|img| img.id == 7 && img.transmit_only))));
        let placements: Vec<_> = messages
            .iter()
            .filter_map(|m| match m {
                DaemonMsg::PlaceImage(frame) => Placement::decode_frame(frame),
                _ => None,
            })
            .collect();
        assert_eq!(placements.len(), 1024);
        assert_eq!(placements.first().unwrap().placement, 77);
        assert_eq!(placements.last().unwrap().placement, 1100);
        // Text eviction may later cross the independently advanced checkpoint.
        record_output(&mut st, &vec![b'x'; RING_CAP]);
        assert_eq!(st.ring.len, RING_CAP);
        assert!(st.ring.graphics.seeds().iter().any(|m| matches!(m, DaemonMsg::Image(frame) if Image::decode_frame(frame).is_some_and(|img| img.id == 7))));
    }

    fn assert_reattach_keeps_visible_image(vary_delete_id: bool) {
        use crate::core::kitty_graphics::Image;
        let mut st = test_state(true);
        let img = Image {
            id: 7,
            placement: 1,
            width: 1,
            height: 1,
            data: vec![1, 2, 3, 4],
            ..Image::default()
        };
        record_ordered_output(&mut st, b"", &[GraphicsFrame::Image(img.encode_frame())]);
        for n in 0..1024 {
            let unrelated = ImageDelete {
                target: b'i',
                id: if vary_delete_id { 99 + n } else { 99 },
                placement: 0,
            };
            record_ordered_output(&mut st, b"", &[GraphicsFrame::Delete(unrelated.encode())]);
        }
        let mut messages = Vec::new();
        st.ring.replay(&mut |msg| messages.push(msg));
        assert!(
            messages.iter().any(|msg| match msg {
                DaemonMsg::Image(frame) => Image::decode_frame(frame)
                    .is_some_and(|image| image.id == 7 && !image.transmit_only),
                DaemonMsg::GraphicsAnchor {
                    alt: false,
                    row: 0,
                    col: 0,
                    image: false,
                    frame,
                } => crate::core::kitty_graphics::Placement::decode_frame(frame)
                    .is_some_and(|placement| placement.id == 7),
                _ => false,
            }),
            "replay must restore the image's visible placement, not only its pixels"
        );
    }

    #[test]
    fn reattach_keeps_visible_image_after_repeated_deletes() {
        assert_reattach_keeps_visible_image(false);
    }

    #[test]
    fn reattach_keeps_visible_image_after_distinct_deletes() {
        assert_reattach_keeps_visible_image(true);
    }

    #[test]
    fn reattach_keeps_visible_image_after_text_eviction() {
        use crate::core::kitty_graphics::Image;
        let mut st = test_state(true);
        let image = Image {
            id: 7,
            placement: 1,
            width: 1,
            height: 1,
            data: vec![1, 2, 3, 4],
            ..Image::default()
        };
        record_ordered_output(&mut st, b"", &[GraphicsFrame::Image(image.encode_frame())]);
        // Cursor positioning does not scroll the image off the screen, but
        // enough of it still forces the original placement out of the ring.
        let moves = b"\x1b[1;1H".repeat(RING_CAP / 6 + 1);
        record_output(&mut st, &moves);
        let mut messages = Vec::new();
        st.ring.replay(&mut |msg| messages.push(msg));
        assert!(
            messages.iter().any(|msg| match msg {
                DaemonMsg::Image(frame) => Image::decode_frame(frame)
                    .is_some_and(|image| image.id == 7 && !image.transmit_only),
                DaemonMsg::GraphicsAnchor {
                    alt: false,
                    row: 0,
                    col: 0,
                    image: false,
                    frame,
                } => crate::core::kitty_graphics::Placement::decode_frame(frame)
                    .is_some_and(|placement| placement.id == 7),
                _ => false,
            }),
            "replay must restore the visible placement after text eviction"
        );
    }

    #[test]
    fn live_snapshot_survives_changing_events_and_text_eviction() {
        use crate::core::kitty_graphics::{Image, Placement};
        let mut st = test_state(true);
        record_output(&mut st, b"\x1b[3;5H");
        let img = Image {
            id: 7,
            placement: 1,
            width: 1,
            height: 1,
            data: vec![1, 2, 3, 4],
            ..Image::default()
        };
        record_ordered_output(&mut st, b"", &[GraphicsFrame::Image(img.encode_frame())]);
        let changing = Image {
            id: 8,
            ..img.clone()
        };
        let place = Placement {
            id: 8,
            placement: 5,
            cols: 2,
            rows: 3,
            src_x: 0,
            src_y: 0,
            src_w: 0,
            src_h: 0,
            cell_x: 0,
            cell_y: 0,
            z_index: 0,
        };
        for _ in 0..400 {
            record_ordered_output(
                &mut st,
                b"",
                &[
                    GraphicsFrame::Image(changing.encode_frame()),
                    GraphicsFrame::Place(place.encode_frame()),
                    GraphicsFrame::Delete(
                        ImageDelete {
                            target: b'I',
                            id: 8,
                            placement: 0,
                        }
                        .encode(),
                    ),
                ],
            );
        }
        // Cursor addressing is non-scrolling, so the original anchor remains.
        record_output(&mut st, &b"\x1b[1;1H".repeat(RING_CAP / 6 + 1));
        assert_eq!(st.ring.len, RING_CAP - (RING_CAP % 6));
        let mut messages = Vec::new();
        st.ring.replay(&mut |msg| messages.push(msg));
        let start = messages
            .iter()
            .position(|m| matches!(m, DaemonMsg::GraphicsReset))
            .unwrap();
        let snapshot = &messages[start..];
        assert!(snapshot.iter().any(|m| matches!(m, DaemonMsg::GraphicsAnchor { alt: false, row: 2, col: 4, image: false, frame } if Placement::decode_frame(frame).is_some_and(|p| p.id == 7 && p.placement == 1))));
        assert!(!snapshot.iter().any(|m| matches!(m, DaemonMsg::GraphicsAnchor { frame, image: false, .. } if Placement::decode_frame(frame).is_some_and(|p| p.id == 8))));
        assert!(matches!(snapshot.last(), Some(DaemonMsg::GraphicsEnd)));
    }

    #[test]
    fn reattach_replays_images_at_their_original_positions() {
        use crate::core::kitty_graphics::{Image, Placement};
        let mut st = test_state(true);
        let old = Image {
            id: 7,
            width: 1,
            height: 1,
            data: vec![1, 2, 3, 4],
            transmit_only: true,
            ..Image::default()
        };
        let new = Image {
            data: vec![5, 6, 7, 8],
            ..old.clone()
        };
        let place = Placement {
            id: 7,
            placement: 1,
            cols: 1,
            rows: 1,
            src_x: 0,
            src_y: 0,
            src_w: 0,
            src_h: 0,
            cell_x: 0,
            cell_y: 0,
            z_index: 0,
        };
        record_ordered_output(
            &mut st,
            b"before",
            &[
                GraphicsFrame::Image(old.encode_frame()),
                GraphicsFrame::Output(b"before".to_vec()),
            ],
        );
        // Move the original upload before the retained text boundary.
        record_output(&mut st, &vec![b'x'; RING_CAP]);
        record_ordered_output(
            &mut st,
            b"AB",
            &[
                GraphicsFrame::Output(b"A".to_vec()),
                GraphicsFrame::Place(place.encode_frame()),
                GraphicsFrame::Delete(
                    ImageDelete {
                        target: b'I',
                        id: 7,
                        placement: 0,
                    }
                    .encode(),
                ),
                GraphicsFrame::Image(new.encode_frame()),
                GraphicsFrame::Output(b"B".to_vec()),
            ],
        );
        let (tx, rx) = std::sync::mpsc::channel();
        replay_state(&st, &tx, false);
        drop(tx);
        let messages: Vec<_> = rx.into_iter().collect();
        let reset = messages
            .iter()
            .position(|msg| matches!(msg, DaemonMsg::GraphicsReset))
            .unwrap();
        let events: Vec<_> = messages[..reset]
            .iter()
            .filter(|msg| {
                matches!(
                    msg,
                    DaemonMsg::Image(_) | DaemonMsg::PlaceImage(_) | DaemonMsg::DeleteImage(_)
                )
            })
            .collect();
        assert_eq!(events.len(), 4);
        assert!(
            matches!(&events[0], DaemonMsg::Image(frame) if Image::decode_frame(frame).unwrap().data == old.data && frame[57] & 0x0c == 0x04)
        );
        assert!(matches!(&events[1], DaemonMsg::PlaceImage(_)));
        assert!(
            matches!(&events[2], DaemonMsg::DeleteImage(frame) if ImageDelete::decode(frame).unwrap().target == b'I')
        );
        assert!(
            matches!(&events[3], DaemonMsg::Image(frame) if Image::decode_frame(frame).unwrap().data == new.data)
        );
        let snapshot = &messages[reset + 1..];
        assert!(snapshot.iter().any(|m| matches!(m, DaemonMsg::Image(frame) if Image::decode_frame(frame).is_some_and(|image| image.data == new.data && image.transmit_only))));
        assert!(
            !snapshot
                .iter()
                .any(|m| matches!(m, DaemonMsg::GraphicsAnchor { .. }))
        );
        assert!(matches!(snapshot.last(), Some(DaemonMsg::GraphicsEnd)));
    }

    #[test]
    fn a_shell_that_cannot_run_is_named_once_not_wrapped_four_deep() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("not-a-shell");
        let problem = shell_program_problem(&missing.to_string_lossy()).expect("a problem");
        assert!(problem.contains("no such shell"), "{problem}");
        assert!(problem.contains("not-a-shell"), "{problem}");
        // One sentence: none of the layers this used to arrive wrapped in.
        assert!(!problem.contains("ENOENT"), "{problem}");
        assert!(!problem.contains("Unable to spawn"), "{problem}");

        // A directory is a different mistake and says so.
        let as_dir = dir.path().to_string_lossy().to_string();
        assert!(
            shell_program_problem(&as_dir)
                .expect("a problem")
                .contains("directory")
        );

        // A bare name goes through PATH; guessing at it here would be worse
        // than saying nothing.
        assert_eq!(shell_program_problem("zsh"), None);

        // Something real passes. The test binary is the one path guaranteed
        // to exist and carry the execute bit on every platform this runs on —
        // `/bin/sh` named a file that is simply absent on Windows, so the
        // check meant to prove a good shell passes proved the opposite there.
        let real = std::env::current_exe().expect("the running test binary");
        assert_eq!(shell_program_problem(&real.to_string_lossy()), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_shell_without_the_execute_bit_says_so() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("not-executable");
        std::fs::write(&path, b"#!/bin/sh\n").expect("write");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("chmod");
        let problem = shell_program_problem(&path.to_string_lossy()).expect("a problem");
        assert!(problem.contains("not executable"), "{problem}");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        assert_eq!(shell_program_problem(&path.to_string_lossy()), None);
    }

    #[test]
    fn initial_working_directory_skips_paths_that_are_not_directories() {
        let real = std::env::temp_dir();
        assert!(real.is_dir(), "temp dir should exist");

        assert_eq!(
            initial_working_directory(Some(real.clone())),
            Some(real.clone())
        );

        for bogus in [
            "/home/someone/definitely-not-here",
            "/c/Users/definitely-not-here",
        ] {
            let got = initial_working_directory(Some(PathBuf::from(bogus)));
            assert_ne!(
                got.as_deref(),
                Some(Path::new(bogus)),
                "{bogus} is not a directory here and must not be handed to spawn"
            );
            if let Some(d) = got {
                assert!(d.is_dir(), "fallback {d:?} must be a real directory");
            }
        }

        let file = real.join("tty7-iwd-probe");
        std::fs::write(&file, b"x").expect("write probe file");
        let got = initial_working_directory(Some(file.clone()));
        assert_ne!(got.as_deref(), Some(file.as_path()));
        let _ = std::fs::remove_file(&file);
    }

    /// A hook's report that arrives over the socket lands like one read off
    /// the output — but only from a process that runs in the pane.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn a_codex_report_finds_its_pane_by_session_then_directory() {
        let pane = |pane: u64, codex: bool, cwd: &str, session: Option<&str>| CodexCandidate {
            pane,
            runs_codex: codex,
            cwd: Some(PathBuf::from(cwd)),
            session: session.map(str::to_string),
        };
        let panes = [
            pane(1, true, "/work/a", Some("s-a")),
            pane(2, true, "/work/b", None),
            pane(3, false, "/work/b", None),
            pane(4, true, "/work/c", Some("s-c")),
            pane(5, true, "/work/c", None),
        ];
        let target = |named: u64, session: Option<&str>, cwd: &str| {
            codex_report_target(&panes, named, session, Some(Path::new(cwd)), false)
        };

        // The app-server was started in pane 1, so every hook names it.
        assert_eq!(target(1, Some("s-a"), "/work/a"), Some(1));
        assert_eq!(
            target(1, Some("s-c"), "/work/elsewhere"),
            Some(4),
            "a reported session stays with its pane"
        );
        assert_eq!(
            target(1, Some("s-new"), "/work/b"),
            Some(2),
            "a new session goes to the one Codex pane in its directory"
        );
        assert_eq!(
            target(1, Some("s-new"), "/work/c"),
            Some(5),
            "of two there, the one yet to report a session"
        );
        assert_eq!(
            target(1, Some("s-next"), "/work/a"),
            Some(1),
            "a new session in a pane that had one before (/new) is still that pane's"
        );
        assert_eq!(
            codex_report_target(&panes, 1, Some("s-c2"), Some(Path::new("/work/c")), true),
            Some(4),
            "but a session /new started goes to the one that had a session"
        );
        assert_eq!(
            target(1, Some("s-new"), "/work/none"),
            None,
            "a directory no pane runs Codex in leaves every fresh pane in the running"
        );
        let elsewhere = [
            pane(1, true, "/work/a", Some("s-a")),
            pane(2, true, "/home", None),
        ];
        assert_eq!(
            codex_report_target(
                &elsewhere,
                1,
                Some("s-b"),
                Some(Path::new("/work/b")),
                false
            ),
            Some(2),
            "codex -C: the one Codex pane yet to report, not the app-server's"
        );

        let twins = [
            pane(6, true, "/work/d", None),
            pane(7, true, "/work/d", None),
        ];
        let twin = |named| {
            codex_report_target(&twins, named, Some("s"), Some(Path::new("/work/d")), false)
        };
        assert_eq!(twin(7), Some(7), "a tie goes to the pane the hook named");
        assert_eq!(twin(1), None, "and is no one's otherwise");
    }

    #[test]
    fn a_hook_report_counts_only_from_inside_the_pane() {
        let (tx, rx) = mpsc::channel();
        let pane = DaemonPane::spawn(
            1,
            Some(PathBuf::from("/")),
            ws(80, 24),
            Some(ShellSpec {
                program: "sh".into(),
                args: vec!["-c".into(), "exec cat".into()],
                args_are_tty7_defaults: false,
            }),
            None,
            None,
            None,
            false,
            || {},
        )
        .expect("spawn pane");
        pane.attach(tx);
        let shell = pane.pty().and_then(|p| p.shell_pid).expect("shell pid");
        let body = r#"{"v":1,"agent":"claude","event":"prompt-submit","session_id":"s-1"}"#;

        let outsider = pane.report_agent_event(std::process::id(), body);
        let garbled = pane.report_agent_event(shell, "{not json");
        let applied = pane.report_agent_event(shell, body);
        let mut status = None;
        while let Ok(msg) = rx.recv_timeout(std::time::Duration::from_millis(200)) {
            if let DaemonMsg::AgentStatus(s) = msg {
                status = s;
            }
        }
        pane.kill();

        assert!(
            outsider.is_err(),
            "the test runner does not run in the pane"
        );
        assert!(garbled.is_err());
        assert_eq!(applied, Ok(()));
        let status = status.expect("the report reached the pane's subscribers");
        assert_eq!(status.status, crate::core::cli_agent::AgentStatus::Working);
        assert_eq!(status.session_id.as_deref(), Some("s-1"));
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn live_pane_reports_an_uninstrumented_shells_cwd() {
        let target = std::path::Path::new("/usr");

        let (tx, rx) = mpsc::channel();
        let pane = DaemonPane::spawn(
            1,
            Some(PathBuf::from("/")),
            ws(80, 24),
            Some(ShellSpec {
                program: "sh".into(),
                args: vec!["-c".into(), "cd /usr && exec cat".into()],
                args_are_tty7_defaults: false,
            }),
            None,
            None,
            None,
            false,
            || {},
        )
        .expect("spawn pane");
        pane.attach(tx);

        let mut reported = None;
        for _ in 0..200 {
            pane.write_input(b"\n");
            while let Ok(msg) = rx.try_recv() {
                if let DaemonMsg::Cwd(p) = msg {
                    reported = Some(p);
                }
            }
            if reported.as_deref() == Some(target) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        pane.kill();

        assert_eq!(
            reported.as_deref(),
            Some(target),
            "a pane whose shell emits no OSC 7 must still report where it \
             actually is — this is what a new tab inherits (issue #187)"
        );
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn live_pty_child_argv_detects_the_agent() {
        use portable_pty::{CommandBuilder, PtySize, native_pty_system};

        let pty = native_pty_system()
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("openpty");
        let mut cmd = CommandBuilder::new("bash");
        cmd.args(["-c", "exec -a codex cat"]);
        let mut child = pty.slave.spawn_command(cmd).expect("spawn child");
        let master = Mutex::new(Some(pty.master));

        let mut detected = None;
        for _ in 0..200 {
            if let Some(agent) = foreground_agent(&master).flatten() {
                detected = Some(agent);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let _ = child.kill();
        let _ = child.wait();

        let (agent, argv) = detected.expect("agent detected from live PTY child");
        assert_eq!(
            agent,
            crate::core::cli_agent::CLIAgent::Codex,
            "a live PTY child with argv[0]=codex must be detected as Codex"
        );
        assert_eq!(
            argv.first().map(String::as_str),
            Some("codex"),
            "the observed argv rides along with the detection"
        );
    }

    #[test]
    fn choose_shell_prefers_override_then_config_then_default() {
        let over = ShellSpec {
            program: "fish".into(),
            args: vec!["-l".into()],
            args_are_tty7_defaults: true,
        };
        let cfg = ("zsh".to_string(), vec!["-i".to_string()]);

        assert_eq!(
            choose_shell(Some(over.clone()), Some(cfg.clone())),
            Some(ChosenShell {
                program: "fish".to_string(),
                args: vec!["-l".to_string()],
                args_are_tty7_defaults: true,
            })
        );
        assert_eq!(
            choose_shell(None, Some(cfg.clone())),
            Some(ChosenShell {
                program: "zsh".to_string(),
                args: vec!["-i".to_string()],
                args_are_tty7_defaults: false,
            })
        );
        assert_eq!(choose_shell(None, None), None);
    }

    #[test]
    fn only_user_authored_args_block_shell_integration() {
        let chosen = |args: Vec<&str>, tty7: bool| ChosenShell {
            program: r"C:\Program Files\Git\bin\bash.exe".to_string(),
            args: args.into_iter().map(str::to_string).collect(),
            args_are_tty7_defaults: tty7,
        };

        assert!(!has_custom_args(Some(&chosen(vec!["-i", "-l"], true))));
        assert!(has_custom_args(Some(&chosen(vec!["-i", "-l"], false))));
        assert!(!has_custom_args(Some(&chosen(vec![], false))));
        assert!(!has_custom_args(Some(&chosen(vec![], true))));
        assert!(!has_custom_args(None));
    }

    #[cfg(windows)]
    #[test]
    fn wsl_panes_are_tagged_as_a_foreign_filesystem() {
        let spec = |program: &str, args: Vec<&str>| ChosenShell {
            program: program.to_string(),
            args: args.into_iter().map(str::to_string).collect(),
            args_are_tty7_defaults: true,
        };

        let ctx = wsl_remote_context(Some(&spec(
            "wsl.exe",
            vec!["--distribution", "Ubuntu-24.04", "--cd", "~"],
        )))
        .expect("wsl.exe must be tagged");
        assert_eq!(ctx.kind, RemoteKind::Wsl);
        assert_eq!(ctx.target, "Ubuntu-24.04");
        assert!(ctx.argv.is_empty());

        assert_eq!(
            wsl_remote_context(Some(&spec("wsl.exe", vec!["-d", "Debian"])))
                .expect("short flag")
                .target,
            "Debian"
        );
        assert_eq!(
            wsl_remote_context(Some(&spec("wsl.exe", vec![])))
                .expect("default distro is still WSL")
                .target,
            crate::core::shells::default_wsl_distro().unwrap_or_default(),
            "no --distribution resolves to the machine's default distro"
        );
        assert_eq!(
            wsl_remote_context(Some(&spec("wsl.exe", vec!["--distribution=Arch"])))
                .expect("joined flag")
                .target,
            "Arch"
        );
        assert!(wsl_remote_context(Some(&spec(r"C:\Windows\System32\WSL.EXE", vec![]))).is_some());

        let from_config = choose_shell(None, Some(("wsl.exe".to_string(), Vec::new())));
        assert_eq!(
            wsl_remote_context(from_config.as_ref()).map(|c| c.kind),
            Some(RemoteKind::Wsl),
            "a configured wsl.exe is as much a WSL pane as a dropdown one"
        );

        assert!(wsl_remote_context(Some(&spec("powershell.exe", vec![]))).is_none());
        assert!(
            wsl_remote_context(Some(&spec(r"C:\Program Files\Git\bin\bash.exe", vec![]))).is_none()
        );
        assert!(wsl_remote_context(None).is_none());
    }

    #[test]
    fn arg_based_integration_rebuilds_default_shell_builder() {
        let mut cmd = CommandBuilder::new_default_prog();
        let injection = shell_integration::Injection {
            env: std::collections::HashMap::new(),
            args: vec!["-C".to_string(), "echo ready".to_string()],
            replaces_argv: false,
            dir: None,
        };

        apply_shell_integration(&mut cmd, "/bin/fish", &injection);

        assert!(!cmd.is_default_prog(), "argv can now be appended safely");
        let argv: Vec<_> = cmd
            .get_argv()
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(argv, vec!["/bin/fish", "-C", "echo ready"]);
    }

    #[test]
    fn a_configured_zdotdir_feeds_the_redirector_instead_of_replacing_it() {
        let env = vec![
            ("ZDOTDIR".to_string(), "/home/a/.config/zsh".to_string()),
            ("EDITOR".to_string(), "vi".to_string()),
        ];

        let rerouted = reroute_configured_zdotdir(env.clone(), true);
        assert_eq!(
            rerouted,
            vec![
                (
                    "TTY7_USER_ZDOTDIR".to_string(),
                    "/home/a/.config/zsh".to_string()
                ),
                ("EDITOR".to_string(), "vi".to_string()),
            ]
        );
        // Without the redirector there is nothing to protect.
        assert_eq!(reroute_configured_zdotdir(env.clone(), false), env);
    }

    #[test]
    fn env_only_integration_keeps_default_login_shell_builder() {
        let mut cmd = CommandBuilder::new_default_prog();
        let mut env = std::collections::HashMap::new();
        env.insert("ZDOTDIR".to_string(), "/tmp/tty7-zdotdir-test".to_string());
        let injection = shell_integration::Injection {
            env,
            args: Vec::new(),
            replaces_argv: false,
            dir: None,
        };

        apply_shell_integration(&mut cmd, "/bin/zsh", &injection);

        assert!(
            cmd.is_default_prog(),
            "zsh still launches as the login shell"
        );
        assert_eq!(
            cmd.get_env("ZDOTDIR").and_then(|value| value.to_str()),
            Some("/tmp/tty7-zdotdir-test")
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn detected_shell_override_uses_explicit_command_builder() {
        let portable_shell = CommandBuilder::new_default_prog().get_shell();
        let detected_shell = format!("{portable_shell}-detected");
        let cmd = default_prog_with_override(Some(detected_shell.clone()));

        assert!(!cmd.is_default_prog());
        let argv: Vec<_> = cmd
            .get_argv()
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(argv, vec![detected_shell.clone()]);
        assert_eq!(default_shell_name(&cmd), detected_shell);
    }

    #[cfg(not(windows))]
    #[test]
    fn no_detected_shell_keeps_portable_login_default() {
        let cmd = default_prog_with_override(None);

        assert!(cmd.is_default_prog());
        assert!(!default_shell_name(&cmd).is_empty());
    }

    #[test]
    fn join_bounded_returns_true_when_the_thread_finishes() {
        let handle = std::thread::spawn(|| {});
        assert!(join_bounded(handle, Duration::from_secs(5)));
    }

    #[test]
    fn join_bounded_times_out_on_a_stuck_thread() {
        let (unblock, blocked) = mpsc::channel::<()>();
        let handle = std::thread::spawn(move || {
            let _ = blocked.recv();
        });
        assert!(!join_bounded(handle, Duration::from_millis(50)));
        drop(unblock);
    }

    #[test]
    fn gate_passes_below_high_water() {
        let gate = OutputGate::new();
        gate.add((OutputGate::HIGH_WATER - 1) as usize);
        let t0 = std::time::Instant::now();
        gate.wait_below_high_water();
        assert!(
            t0.elapsed() < Duration::from_millis(100),
            "no wait expected"
        );
    }

    #[test]
    fn gate_parks_at_high_water_until_drained() {
        let gate = Arc::new(OutputGate::new());
        gate.add(OutputGate::HIGH_WATER as usize);

        let drainer = {
            let gate = gate.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(50));
                gate.sub(OutputGate::HIGH_WATER as usize);
            })
        };
        let t0 = std::time::Instant::now();
        gate.wait_below_high_water();
        let waited = t0.elapsed();
        drainer.join().unwrap();
        assert!(waited >= Duration::from_millis(40), "must park until sub()");
        assert!(
            waited < OutputGate::MAX_WAIT,
            "the drain, not the escape timeout, must unpark"
        );
    }

    #[test]
    fn gate_reset_unparks_a_throttled_reader() {
        let gate = Arc::new(OutputGate::new());
        gate.add(OutputGate::HIGH_WATER as usize * 2);

        let resetter = {
            let gate = gate.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(50));
                gate.reset();
            })
        };
        let t0 = std::time::Instant::now();
        gate.wait_below_high_water();
        resetter.join().unwrap();
        assert!(t0.elapsed() < OutputGate::MAX_WAIT);
    }

    #[test]
    fn gate_tolerates_negative_drift() {
        let gate = OutputGate::new();
        gate.sub(1024);
        gate.add(512);
        let t0 = std::time::Instant::now();
        gate.wait_below_high_water();
        assert!(t0.elapsed() < Duration::from_millis(100));
    }

    fn ws(cols: u16, rows: u16) -> WinSize {
        WinSize {
            cols,
            rows,
            cell_w: 8,
            cell_h: 16,
        }
    }

    #[test]
    fn ring_under_cap_keeps_all() {
        let mut ring = ReplayRing::new(ws(80, 24));
        ring.append(b"hello ");
        ring.append(b"world");
        assert_eq!(ring.flatten(), b"hello world");
    }

    #[test]
    fn ring_over_cap_drops_oldest() {
        let mut ring = ReplayRing::new(ws(80, 24));
        ring.append(&vec![b'a'; RING_CAP]);
        assert_eq!(ring.len, RING_CAP);
        ring.append(&vec![b'b'; 100]);
        assert_eq!(ring.len, RING_CAP);
        let flat = ring.flatten();
        assert_eq!(&flat[..RING_CAP - 100], &vec![b'a'; RING_CAP - 100][..]);
        assert_eq!(&flat[RING_CAP - 100..], &vec![b'b'; 100][..]);
    }

    /// Issue #857's `33;C`: Pi marks every streamed line with
    /// `ESC ] 133;B BEL ESC ] 133;C BEL`, and a pane that streams long enough
    /// has the cap fall through one of them sooner or later. A replay begins
    /// in the client's ground state, so whatever tail the cut left in front
    /// was painted as text — here `33;C`, next to the line it marked.
    ///
    /// Every cut, at every byte of the line: the head has to land where a
    /// fresh parser can start, which is a sequence's `ESC` or the first byte
    /// of a whole character.
    #[test]
    fn ring_eviction_never_leaves_a_sequence_tail_or_half_a_character_in_front() {
        let line = "\x1b]133;B\x07\x1b]133;C\x07下一步。\r\n".as_bytes();
        // The two marks, then each character (the CJK ones three bytes wide),
        // then the end of the line, where the filler starts.
        let starts = [0, 8, 16, 19, 22, 25, 28, 29, 30];
        assert_eq!(*starts.last().unwrap(), line.len());
        for cut in 0..=line.len() {
            let mut ring = ReplayRing::new(ws(80, 24));
            ring.append(line);
            ring.append(&vec![b'.'; RING_CAP - line.len() + cut]);
            let head = *starts.iter().find(|&&s| s >= cut).unwrap();
            let flat = ring.flatten();
            assert_eq!(
                &flat[..line.len() - head],
                &line[head..],
                "a cut at byte {cut} must move the head on to byte {head}"
            );
            assert_eq!(ring.len, flat.len());
        }
    }

    /// Issue #857: the two sniffers that rewrite the stream before the ring
    /// and the client see it must hand every byte that is not theirs on
    /// unchanged, wherever a read splits it — a Pi frame (synchronized update,
    /// line marks, CJK text, cursor-up rewrite) at every split point, and a
    /// byte at a time. Both what the ring records and what the client is sent.
    #[test]
    fn out_of_band_stripping_passes_a_streamed_frame_through_every_split() {
        let frame = "\x1b[?2026h\x1b[2A\r\x1b[2K## 资源\r\n\x1b[2K\
                     \x1b]133;B\x07\x1b]133;C\x07下一步。\x1b[?2026l"
            .as_bytes();
        let writer: Arc<Mutex<Box<dyn Write + Send>>> =
            Arc::new(Mutex::new(Box::new(std::io::sink())));
        let run = |chunks: &[&[u8]]| {
            let mut clipboard = ClipboardSniffer::default();
            clipboard.set_controller(Some(1), true);
            let mut graphics = GraphicsSniffer::new_local(true);
            let (mut recorded, mut sent) = (Vec::new(), Vec::new());
            for chunk in chunks {
                let mut frames = Vec::new();
                let pass = lift_out_of_band(
                    chunk,
                    &mut clipboard,
                    &mut graphics,
                    true,
                    &writer,
                    &mut frames,
                );
                recorded.extend_from_slice(&pass);
                if frames.is_empty() {
                    sent.extend_from_slice(&pass);
                }
                for f in frames {
                    match f {
                        GraphicsFrame::Output(b) => sent.extend(b),
                        _ => panic!("no out-of-band frame in a plain stream"),
                    }
                }
            }
            (recorded, sent)
        };
        for cut in 0..=frame.len() {
            let (recorded, sent) = run(&[&frame[..cut], &frame[cut..]]);
            assert_eq!(recorded, frame, "ring, split at byte {cut}");
            assert_eq!(sent, frame, "client, split at byte {cut}");
        }
        let bytewise: Vec<&[u8]> = frame.chunks(1).collect();
        assert_eq!(run(&bytewise), (frame.to_vec(), frame.to_vec()));
    }

    /// A string sequence the cap falls into is evicted up to its terminator
    /// however far that is — the client would not have shown a byte of it —
    /// and the state carries across appends, so a later eviction still knows
    /// it is inside one.
    #[test]
    fn ring_eviction_carries_an_open_sequence_across_appends() {
        let mut ring = ReplayRing::new(ws(80, 24));
        ring.append(b"\x1b]52;c;");
        ring.append(&vec![b'Q'; RING_CAP - 7]);
        // Cuts two bytes into the OSC: the rest of it goes too.
        ring.append(b"\x07ok");
        assert!(ring.flatten().starts_with(b"ok"), "the payload is gone");
        assert_eq!(ring.len, 2);
    }

    #[test]
    fn ring_giant_chunk_starts_at_a_sequence_boundary() {
        let mut ring = ReplayRing::new(ws(80, 24));
        let mut big = b"\x1b]133;C\x07".to_vec();
        big.extend(vec![b'x'; RING_CAP - 4]);
        ring.append(&big);
        let flat = ring.flatten();
        assert!(flat.iter().all(|&b| b == b'x'), "no `C BEL` left in front");
        assert_eq!(ring.len, RING_CAP - 4);
    }

    #[test]
    fn ring_giant_chunk_keeps_tail() {
        let mut ring = ReplayRing::new(ws(100, 24));
        ring.append(b"seed");
        ring.resize(ws(80, 24));
        let mut big = vec![b'x'; RING_CAP];
        big.extend_from_slice(b"TAIL");
        ring.append(&big);
        assert_eq!(ring.len, RING_CAP);
        assert_eq!(ring.segments.len(), 1);
        assert_eq!(&ring.flatten()[RING_CAP - 4..], b"TAIL");
    }

    #[test]
    fn ring_resize_splits_replay_into_geometry_segments() {
        let mut ring = ReplayRing::new(ws(100, 24));
        ring.append(b"wide bytes");
        ring.resize(ws(80, 24));
        ring.append(b"narrow bytes");

        let (tx, rx) = mpsc::channel();
        ring.replay(&mut |m| {
            let _ = tx.send(m);
        });
        assert!(matches!(rx.try_recv(), Ok(DaemonMsg::Size(s)) if s == ws(100, 24)));
        assert!(matches!(rx.try_recv(), Ok(DaemonMsg::Snapshot(b)) if b == b"wide bytes"));
        assert!(matches!(rx.try_recv(), Ok(DaemonMsg::Size(s)) if s == ws(80, 24)));
        assert!(matches!(rx.try_recv(), Ok(DaemonMsg::Snapshot(b)) if b == b"narrow bytes"));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn a_seeded_ring_replays_the_old_screen_at_the_size_it_was_written() {
        use crate::daemon::scrollback::Segment;

        let mut ring = ReplayRing::seeded(
            vec![Segment {
                size: ws(100, 24),
                bytes: b"what the dead pane had on it".to_vec(),
            }],
            ws(80, 30),
        );
        ring.append(b"the new shell's prompt");

        let (tx, rx) = mpsc::channel();
        ring.replay(&mut |m| {
            let _ = tx.send(m);
        });
        assert!(matches!(rx.try_recv(), Ok(DaemonMsg::Size(s)) if s == ws(100, 24)));
        assert!(
            matches!(rx.try_recv(), Ok(DaemonMsg::Snapshot(b)) if b == b"what the dead pane had on it"),
            "restored output has to be replayed at the width it was produced at, or the client \
             rewraps it to whatever the window happens to be now"
        );
        assert!(matches!(rx.try_recv(), Ok(DaemonMsg::Size(s)) if s == ws(80, 30)));
        assert!(
            matches!(rx.try_recv(), Ok(DaemonMsg::Snapshot(b)) if b == b"the new shell's prompt")
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn seeding_does_not_make_an_untouched_pane_look_like_it_produced_output() {
        use crate::daemon::scrollback::Segment;

        let ring = ReplayRing::seeded(
            vec![Segment {
                size: ws(80, 24),
                bytes: b"restored".to_vec(),
            }],
            ws(80, 24),
        );
        assert_eq!(
            ring.appended, 0,
            "the mark answers 'has this pane written anything since the last snapshot', and \
             bytes it was handed at birth are not an answer of yes"
        );
    }

    #[test]
    fn a_handoff_keeps_the_modes_the_ring_dropped_off_its_front() {
        use crate::daemon::scrollback::Segment;

        let mut head = TerminalModes::new();
        head.feed(b"\x1b[?1049h\x1b[?2031h\x1b[>1u");
        let (ring, modes) = ReplayRing::adopted(
            vec![Segment {
                size: ws(80, 24),
                bytes: b"long after startup".to_vec(),
            }],
            ws(80, 24),
            head.restore_bytes().as_deref(),
        );

        assert!(modes.is_on(crate::core::term_modes::COLOR_SCHEME_UPDATES));
        let prelude = modes
            .replay_prelude(&ring.head_modes, &ring.modes())
            .expect("a prelude");
        let has = |needle: &[u8]| prelude.windows(needle.len()).any(|w| w == needle);
        assert!(has(b"\x1b[?2031h"));
        assert!(
            has(b"\x1b[>1u"),
            "the keyboard flags come back from the head fold, so it has to cross the exec too"
        );
    }

    #[test]
    fn an_empty_seed_leaves_an_ordinary_ring() {
        let mut ring = ReplayRing::seeded(Vec::new(), ws(80, 24));
        ring.append(b"output");
        assert_eq!(
            ring.segments.len(),
            1,
            "the ring always has exactly one tail"
        );
        assert_eq!(ring.flatten(), b"output");
    }

    #[cfg(unix)]
    #[test]
    fn a_descriptor_that_is_not_a_terminal_is_refused_rather_than_adopted() {
        use std::os::fd::AsRawFd as _;

        let file = std::fs::File::open("/dev/null").expect("open /dev/null");
        let err = AdoptedMaster::from_fd(file.as_raw_fd())
            .err()
            .expect("a plain file is not a pty");
        assert!(
            err.to_string().contains("not a terminal"),
            "the refusal was {err}"
        );
        // Refused means not taken: the caller still owns what it passed, and
        // dropping `file` here is what closes it. Adopting first and failing
        // later would have closed a descriptor belonging to someone else.
        drop(file);
    }

    #[cfg(unix)]
    #[test]
    fn an_adopted_master_goes_back_to_close_on_exec() {
        let pair = native_pty_system()
            .openpty(PtySize::default())
            .expect("open a pty");
        let fd = pair
            .master
            .as_raw_fd()
            .expect("a fresh master has a descriptor");
        // What crossing the exec leaves behind: `dup` hands out a descriptor
        // with close-on-exec clear, exactly like one that was deliberately
        // stripped to survive.
        let inherited = unsafe { libc::dup(fd) };
        assert!(inherited >= 0, "dup the master");
        let master = AdoptedMaster::from_fd(inherited).expect("a pty is adoptable");
        let flags = unsafe { libc::fcntl(inherited, libc::F_GETFD) };
        assert!(
            flags >= 0 && flags & libc::FD_CLOEXEC != 0,
            "an adopted master left inheritable ends up in every child this daemon spawns, \
             and a child holding it keeps the pty from ever hanging up"
        );
        drop(master);
    }

    #[test]
    fn the_restore_preamble_hands_the_new_shell_a_terminal_it_can_use() {
        let bytes = restore_preamble(Some("this shell is new"));
        let text = String::from_utf8(bytes).expect("the preamble is text");
        // A snapshot is cut at the front, so it can begin inside anything: an
        // unterminated SGR run, a hidden cursor, an alternate screen whose exit
        // never came because the daemon died while a full-screen app was up.
        assert!(text.contains("\x1b[?1049l"), "leave any alternate screen");
        assert!(text.contains("\x1b[?25h"), "give the cursor back");
        assert!(text.contains("\x1b[?7h"), "put autowrap back");
        assert!(text.contains("\x1b[0m"), "drop any colour left mid-run");
        assert!(text.contains("this shell is new"));

        // #850: the same argument, for the modes that make the terminal talk
        // back. The snapshot ends inside a program that enabled mouse
        // reporting and was killed before it could disable it, so replaying it
        // leaves the emulator reporting every pointer move into a shell that
        // never asked — the line fills with SGR reports as long as the pointer
        // is over the pane. Focus reporting writes unprompted for the same
        // reason; bracketed paste and DECCKM mangle what the user types.
        for (seq, what) in [
            ("\x1b[?9l", "X10 mouse reporting"),
            ("\x1b[?1000l", "click reporting"),
            ("\x1b[?1002l", "cell-motion reporting"),
            ("\x1b[?1003l", "all-motion reporting"),
            ("\x1b[?1005l", "the UTF-8 mouse encoding"),
            ("\x1b[?1006l", "the SGR mouse encoding"),
            ("\x1b[?1015l", "the urxvt mouse encoding"),
            ("\x1b[?1016l", "the SGR-pixel mouse encoding"),
            ("\x1b[?1004l", "focus reporting"),
            ("\x1b[?2004l", "bracketed paste"),
            ("\x1b[?1l", "application cursor keys"),
            ("\x1b[=0;1u", "the kitty keyboard flags"),
        ] {
            assert!(
                text.contains(seq),
                "the preamble has to turn {what} off: the process that turned it \
                 on was killed by a hangup with no grace period and never sent \
                 its own reset, so the replay's last word on it is `on`"
            );
        }

        // Not reset: alternate scroll is on in a default terminal, so clearing
        // it would leave the pane further from the default than it started.
        assert!(
            !text.contains("\x1b[?1007l"),
            "?1007 defaults to on; resetting it walks away from the default"
        );
    }

    /// Whether the stream's last word on a private mode is `h`, `l`, or
    /// nothing — which is all a client's emulator ends up remembering of it.
    fn last_mode_switch(stream: &[u8], mode: &str) -> Option<u8> {
        let last = |needle: Vec<u8>| {
            stream
                .windows(needle.len())
                .rposition(|w| w == needle.as_slice())
        };
        let on = last(format!("\x1b[?{mode}h").into_bytes());
        let off = last(format!("\x1b[?{mode}l").into_bytes());
        match (on, off) {
            (Some(h), Some(l)) => Some(if h > l { b'h' } else { b'l' }),
            (Some(_), None) => Some(b'h'),
            (None, Some(_)) => Some(b'l'),
            (None, None) => None,
        }
    }

    /// Issue #850, along the whole chain rather than at the preamble alone: a
    /// snapshot is a raw byte stream, it seeds the restored pane's ring
    /// verbatim, and the client feeds it straight to its parser. So a snapshot
    /// whose last word on mouse reporting is `h` puts the *client* into mouse
    /// reporting, against a shell that never asked, and every pointer move
    /// over the pane is typed into its line as an SGR report.
    #[test]
    fn a_ring_restored_from_a_full_screen_snapshot_ends_with_reporting_off() {
        let size = ws(80, 24);
        // What the photograph of a pane running `claude`, `vim` or `btop`
        // actually holds. There is no epilogue: `DaemonPane::kill` is a hangup
        // with no grace period, so the program never sent its own `?1002l`,
        // and the snapshot was taken before it could have anyway.
        let snapshot = crate::daemon::scrollback::Segment {
            size,
            bytes: b"\x1b[?1049h\x1b[?1002h\x1b[?1003h\x1b[?1006h\x1b[?1004h\
\x1b[?2004hframe one\x1b[Hframe two"
                .to_vec(),
        };
        let mut ring = ReplayRing::seeded(vec![snapshot], size);
        ring.append(&restore_preamble(Some("the shell below is new")));
        let replayed = ring.flatten();

        for mode in [
            "1000", "1002", "1003", "1005", "1006", "1004", "2004", "1049",
        ] {
            assert_eq!(
                last_mode_switch(&replayed, mode),
                Some(b'l'),
                "a client replaying this ring ends with ?{mode} still on, which is \
                 what types SGR reports into the restored shell (#850)"
            );
        }
    }

    /// The ConPTY constraint, from the daemon's side. A pane whose shell runs
    /// on a ConPTY must open with an empty viewport and the cursor at the
    /// top-left, because that is the state conhost's own screen buffer starts
    /// in and every row it names afterwards is counted from there. Restored
    /// output left on screen shifts all of them, and the shell's first repaint
    /// of the line being typed lands on the old text — see
    /// [`SCROLL_RESTORED_AWAY`].
    #[test]
    fn the_preamble_clears_the_way_for_conpty_and_only_for_conpty() {
        let text = String::from_utf8(restore_preamble(Some("this shell is new"))).unwrap();
        if cfg!(windows) {
            assert!(
                text.ends_with("\x1b[2J\x1b[H"),
                "the restored screen has to be scrolled into history and the cursor \
                 homed *last*, after the banner: anything printed afterwards would \
                 take back the row conhost counts from. The preamble ends {:?}",
                &text[text.len().saturating_sub(16)..]
            );
        } else {
            assert!(
                !text.contains("\x1b[2J"),
                "on a real pty the shell positions itself relatively, so the screen \
                 the user asked to have back stays where they can see it"
            );
        }
    }

    #[test]
    fn a_restored_pane_reannounces_its_title() {
        let bytes = retitle("✳ fixing the switcher");
        assert_eq!(
            bytes, b"\x1b]0;\xe2\x9c\xb3 fixing the switcher\x07",
            "the OSC that set the title was trimmed out of the snapshot long ago; \
             the restore has to say it again or the tab comes back as the default name"
        );
    }

    #[test]
    fn a_stored_title_cannot_smuggle_control_bytes_into_the_stream() {
        let bytes = retitle("evil\x07\x1b]0;title\x1b\\rest");
        assert_eq!(
            bytes, b"\x1b]0;evil]0;title\\rest\x07",
            "a BEL or ESC inside the title would terminate the OSC early and leak \
             the rest as input to the terminal"
        );
    }

    #[test]
    fn a_banner_cannot_smuggle_extra_lines_into_the_pane() {
        let text = String::from_utf8(restore_preamble(Some("first\r\nsecond"))).unwrap();
        assert!(
            text.contains("first  second"),
            "the rule is drawn as one line, so the words placed in it stay on one line"
        );
        assert_eq!(
            text.matches("\r\n").count(),
            2,
            "one break before the rule and one after it, and no others"
        );
    }

    #[test]
    fn a_pane_with_nothing_to_say_still_gets_the_resets() {
        for banner in [None, Some(""), Some("   ")] {
            let text = String::from_utf8(restore_preamble(banner)).unwrap();
            assert!(
                text.starts_with("\x1b[?1049l"),
                "the terminal still has to be handed back in a usable state"
            );
            assert!(
                !text.contains('\n'),
                "with no words there is no rule to draw, so no line is spent on one"
            );
        }
    }

    #[test]
    fn ring_idle_resizes_collapse_and_replay_ends_at_current_size() {
        let mut ring = ReplayRing::new(ws(100, 24));
        ring.append(b"bytes");
        ring.resize(ws(100, 24));
        assert_eq!(ring.segments.len(), 1);
        ring.resize(ws(90, 24));
        ring.resize(ws(80, 30));
        assert_eq!(ring.segments.len(), 2);

        let (tx, rx) = mpsc::channel();
        ring.replay(&mut |m| {
            let _ = tx.send(m);
        });
        assert!(matches!(rx.try_recv(), Ok(DaemonMsg::Size(s)) if s == ws(100, 24)));
        assert!(matches!(rx.try_recv(), Ok(DaemonMsg::Snapshot(b)) if b == b"bytes"));
        assert!(matches!(rx.try_recv(), Ok(DaemonMsg::Size(s)) if s == ws(80, 30)));
        assert!(matches!(rx.try_recv(), Ok(DaemonMsg::Snapshot(b)) if b.is_empty()));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn ring_eviction_drops_emptied_segments() {
        let mut ring = ReplayRing::new(ws(100, 24));
        ring.append(b"old");
        ring.resize(ws(80, 24));
        ring.append(&vec![b'n'; RING_CAP - 2]);
        assert_eq!(ring.segments.len(), 2, "two bytes of the old segment left");
        ring.append(b"nn");
        assert_eq!(ring.segments.len(), 1, "the emptied old segment is gone");
        assert_eq!(ring.len, RING_CAP);

        let (tx, rx) = mpsc::channel();
        ring.replay(&mut |m| {
            let _ = tx.send(m);
        });
        assert!(matches!(rx.try_recv(), Ok(DaemonMsg::Size(s)) if s == ws(80, 24)));
    }

    #[test]
    fn ring_caps_segment_count_by_merging_oldest() {
        let mut ring = ReplayRing::new(ws(100, 24));
        let rounds = MAX_RING_SEGMENTS + 10;
        for i in 0..rounds {
            ring.append(format!("seg{i:02} ").as_bytes());
            ring.resize(ws(101 + i as u16, 24));
        }
        assert_eq!(ring.segments.len(), MAX_RING_SEGMENTS);

        let flat = String::from_utf8(ring.flatten()).unwrap();
        let expect: String = (0..rounds).map(|i| format!("seg{i:02} ")).collect();
        assert_eq!(flat, expect);

        let head = ring.segments.front().unwrap();
        assert_eq!(head.size, ws(111, 24));
        assert!(
            String::from_utf8(head.to_vec())
                .unwrap()
                .ends_with("seg11 ")
        );
    }

    #[test]
    fn sniff_osc7_cwd() {
        let mut s = OscSniffer::new();
        let sig = s.feed(b"\x1b]7;file://host/Users/me/dev\x07");
        assert_eq!(sig.cwd, Some(PathBuf::from("/Users/me/dev")));
    }

    /// The tree's only source of the name a window actually shows on a tab. A
    /// tokenizer that does not list 0 and 2 sniffs nothing here, and the
    /// switcher goes back to calling every agent tab "Claude Code".
    #[test]
    fn sniff_osc_title() {
        let mut s = OscSniffer::new();
        assert_eq!(
            s.feed(b"\x1b]0;user@host:~/dev\x07").title.as_deref(),
            Some("user@host:~/dev")
        );
        assert_eq!(
            s.feed(b"\x1b]2;\xe2\x9c\xb3 fixing the switcher\x1b\\")
                .title
                .as_deref(),
            Some("✳ fixing the switcher")
        );
        // The last one in a read is the one that stuck.
        assert_eq!(
            s.feed(b"\x1b]0;first\x07\x1b]0;second\x07")
                .title
                .as_deref(),
            Some("second")
        );
        // An empty title is a reset, and has to be told apart from a read with
        // no title in it at all.
        assert_eq!(s.feed(b"\x1b]2;\x07").title.as_deref(), Some(""));
        assert_eq!(s.feed(b"plain output\r\n").title, None);
        // OSC 1 names the icon, which the window ignores; so do we.
        assert_eq!(s.feed(b"\x1b]1;icon\x07").title, None);

        let long = format!("\x1b]0;{}\x07", "t".repeat(MAX_OSC_TITLE + 10));
        assert_eq!(
            s.feed(long.as_bytes()).title.map(|t| t.chars().count()),
            Some(MAX_OSC_TITLE)
        );
    }

    /// Titles arrive interleaved with everything else in the same read, and the
    /// tokenizer has one identifier filter for the lot: sniffing a title must
    /// not cost a cwd or a prompt mark.
    #[test]
    fn a_title_does_not_swallow_the_other_marks_in_the_same_read() {
        let mut s = OscSniffer::new();
        let sig = s.feed(b"\x1b]0;user@host:~/dev\x07\x1b]7;file://host/dev\x07\x1b]133;A\x07");
        assert_eq!(sig.title.as_deref(), Some("user@host:~/dev"));
        assert_eq!(sig.cwd, Some(PathBuf::from("/dev")));
        assert!(sig.shell.last().unwrap().at_prompt);
    }

    #[test]
    fn a_window_reattaching_to_an_ssh_pane_learns_it_is_connected() {
        use crate::daemon::protocol::SshPhase;
        let mut st = test_state(true);
        st.ssh_phase = Some(SshPhase::Connected);
        let (tx, rx) = std::sync::mpsc::channel();
        replay_state(&st, &tx, false);
        drop(tx);
        assert!(
            rx.iter().any(|m| matches!(
                m,
                DaemonMsg::SshStatus {
                    phase: SshPhase::Connected
                }
            )),
            "the replay must carry the connection phase"
        );
    }

    /// The client forgets its cwd on every `RemoteContext`, so a replay that
    /// sent the far shell's directory first would have it wiped straight away.
    #[test]
    fn a_window_reattaching_to_an_ssh_pane_keeps_its_remote_directory() {
        let mut st = test_state(true);
        st.remote = Some(RemoteContext {
            kind: RemoteKind::NativeSsh,
            argv: Vec::new(),
            target: "alice@box".into(),
        });
        st.cwd = Some(PathBuf::from("/home/alice/my_service"));
        let (tx, rx) = std::sync::mpsc::channel();
        replay_state(&st, &tx, false);
        drop(tx);
        let order: Vec<&str> = rx
            .iter()
            .filter_map(|m| match m {
                DaemonMsg::RemoteContext(_) => Some("remote"),
                DaemonMsg::Cwd(_) => Some("cwd"),
                _ => None,
            })
            .collect();
        assert_eq!(order, ["remote", "cwd"]);
    }

    #[test]
    fn a_title_is_kept_until_it_changes_and_a_reset_clears_it() {
        let mut st = test_state(true);
        apply_signals(
            &mut st,
            SniffSignals {
                title: Some("✳ fixing the switcher".into()),
                ..SniffSignals::default()
            },
        );
        assert_eq!(st.osc_title.as_deref(), Some("✳ fixing the switcher"));

        // A read with no title in it leaves the stored one alone.
        apply_signals(&mut st, SniffSignals::default());
        assert_eq!(st.osc_title.as_deref(), Some("✳ fixing the switcher"));

        apply_signals(
            &mut st,
            SniffSignals {
                title: Some(String::new()),
                ..SniffSignals::default()
            },
        );
        assert_eq!(st.osc_title, None, "an empty title clears, not blanks");
    }

    /// #889: the tab went on reading "✳ fixing the switcher" long after Claude
    /// Code had exited and the pane was back at its own prompt, because
    /// nothing in the pane path ever retired an OSC 0/2 — only another one
    /// replaced it. The `D` mark says the command that wrote it is over.
    #[test]
    fn a_title_a_command_set_is_retired_when_that_command_finishes() {
        let mut st = test_state(true);
        let mut s = OscSniffer::new();

        let mut read = |st: &mut PaneState, bytes: &[u8]| apply_signals(st, s.feed(bytes));

        read(
            &mut st,
            b"\x1b]7;file://h/work/tty7\x07\x1b]133;A\x07\x1b]133;B\x07",
        );
        read(&mut st, b"\x1b]133;C;claude\x07");
        read(&mut st, b"\x1b]2;\xe2\x9c\xb3 fixing the switcher\x1b\\");
        assert_eq!(
            st.osc_title.as_deref(),
            Some("✳ fixing the switcher"),
            "a running command names the tab"
        );

        // The user's precmd chain can take hundreds of ms, which is why the
        // `D` emitter is prepended to it — so the mark routinely lands in a
        // read of its own, ahead of anything the next prompt writes.
        read(&mut st, b"\x1b]133;D;0\x07");
        assert_eq!(
            st.osc_title, None,
            "the program that wrote the title has exited"
        );
        assert_eq!(
            st.cwd.as_deref(),
            Some(std::path::Path::new("/work/tty7")),
            "and the rung below it in the label ladder still knows the place"
        );
    }

    /// The two cases the retirement must not touch: a program that is still
    /// running, and a shell that titles its own prompt.
    #[test]
    fn a_running_program_and_a_shells_own_prompt_title_both_keep_theirs() {
        let mut st = test_state(true);
        let mut s = OscSniffer::new();

        apply_signals(&mut st, s.feed(b"\x1b]133;C;vim\x07\x1b]2;vim\x1b\\"));
        assert_eq!(
            st.osc_title.as_deref(),
            Some("vim"),
            "nothing said the command ended"
        );

        // A shell that re-titles itself does it between the `D` and the `A`
        // (tty7's zsh helper prepends the `D`; the PowerShell one titles in
        // its prompt function), so the title is the last word in the read.
        apply_signals(
            &mut st,
            s.feed(b"\x1b]133;D;0\x07\x1b]0;me@box:~/dev\x07\x1b]133;A\x07"),
        );
        assert_eq!(
            st.osc_title.as_deref(),
            Some("me@box:~/dev"),
            "the prompt's own title outranks the retirement it follows"
        );

        // And that prompt title is nobody's command to retire.
        apply_signals(&mut st, s.feed(b"\x1b]133;C;ls\x07\x1b]133;D;0\x07"));
        assert_eq!(st.osc_title.as_deref(), Some("me@box:~/dev"));
    }

    /// A pane with no shell integration never sees a mark, so nothing changes
    /// for it: whatever it last called itself is all tty7 has.
    #[test]
    fn a_pane_without_shell_integration_keeps_its_title() {
        let mut st = test_state(true);
        let mut s = OscSniffer::new();
        apply_signals(&mut st, s.feed(b"\x1b]0;user@host:~/dev\x07"));
        apply_signals(&mut st, s.feed(b"lots of output\r\n"));
        assert_eq!(st.osc_title.as_deref(), Some("user@host:~/dev"));
    }

    #[test]
    fn sniff_osc133_prompt() {
        let mut s = OscSniffer::new();
        let b = s.feed(b"\x1b]133;B\x07");
        assert!(b.shell.last().unwrap().active);
        assert!(b.shell.last().unwrap().at_prompt);

        let c = s.feed(b"\x1b]133;C\x07");
        assert!(!c.shell.last().unwrap().at_prompt);

        let d = s.feed(b"\x1b]133;D;130\x07");
        assert!(d.shell.last().unwrap().at_prompt);
        assert_eq!(d.shell.last().unwrap().last_exit_code, Some(130));
    }

    #[test]
    fn a_full_command_cycle_in_one_chunk_still_reports_leaving_the_prompt() {
        let mut s = OscSniffer::new();
        s.feed(b"\x1b]133;A\x07\x1b]133;B\x07");

        let sig =
            s.feed(b"\x1b]133;C;echo%20hi\x07hi\r\n\x1b]133;D;0\x07\x1b]133;A\x07\x1b]133;B\x07");
        let states: Vec<bool> = sig.shell.iter().map(|s| s.at_prompt).collect();
        assert_eq!(
            states,
            vec![false, true],
            "the chunk must report leaving the prompt and coming back, not just the end state"
        );
        assert_eq!(sig.shell.last().unwrap().last_exit_code, Some(0));
        assert_eq!(sig.shell.last().unwrap().command, None);
    }

    #[test]
    fn marks_on_the_same_side_of_the_prompt_boundary_fold_into_one_state() {
        let mut s = OscSniffer::new();
        let sig = s.feed(b"\x1b]133;D;3\x07\x1b]133;A\x07\x1b]133;B\x07");
        assert_eq!(sig.shell.len(), 1, "D/A/B is one at-prompt state");
        assert!(sig.shell[0].at_prompt);
        assert_eq!(sig.shell[0].last_exit_code, Some(3));
    }

    #[test]
    fn sniff_osc133_command_capture_drives_agent_detection() {
        let custom = std::collections::HashMap::new();
        let mut s = OscSniffer::new();

        let c = s.feed(b"\x1b]133;C;claude%20--help\x07");
        let shell = c.shell.last().unwrap();
        assert!(!shell.at_prompt);
        assert_eq!(shell.command.as_deref(), Some("claude --help"));
        assert_eq!(
            agent_from_shell_mark(shell, &custom),
            Some((
                crate::core::cli_agent::CLIAgent::Claude,
                vec!["claude".to_string(), "--help".to_string()],
            ))
        );

        let d = s.feed(b"\x1b]133;D;0\x07");
        let shell = d.shell.last().unwrap();
        assert_eq!(shell.command, None);
        assert_eq!(agent_from_shell_mark(shell, &custom), None);

        let c = s.feed(b"\x1b]133;C;git%20status\x07");
        let shell = c.shell.last().unwrap();
        assert_eq!(shell.command.as_deref(), Some("git status"));
        assert_eq!(agent_from_shell_mark(shell, &custom), None);

        let c = s.feed(b"\x1b]133;C\x07");
        assert_eq!(c.shell.last().unwrap().command, None);

        let _ = s.feed(b"\x1b]133;C;codex\x07");
        let a = s.feed(b"\x1b]133;A\x1b]133;B\x07");
        assert_eq!(a.shell.last().unwrap().command.as_deref(), Some("codex"));
        let d = s.feed(b"\x1b]133;D;0\x07");
        assert_eq!(d.shell.last().unwrap().command, None);

        let c = s.feed(b"\x1b]133;C;echo%20a%0Aecho%20b\x07");
        assert_eq!(
            c.shell.last().unwrap().command.as_deref(),
            Some("echo a\necho b")
        );

        let c = s.feed(b"\x1b]133;C;%20%20\x07");
        assert_eq!(c.shell.last().unwrap().command, None);
    }

    #[test]
    fn shell_mark_agent_detection_keeps_launch_argv_for_resume() {
        let custom = std::collections::HashMap::new();
        let mut s = OscSniffer::new();

        let c = s.feed(b"\x1b]133;C;claude%20--dangerously-skip-permissions\x07");
        let (agent, argv) = agent_from_shell_mark(c.shell.last().unwrap(), &custom).unwrap();
        assert_eq!(agent, crate::core::cli_agent::CLIAgent::Claude);
        assert_eq!(
            agent.resume_command("abc-123", Some(&argv)).as_deref(),
            Some("claude --dangerously-skip-permissions --resume abc-123")
        );

        // Case must survive capture: a lowercased path or model name would
        // replay the wrong flags.
        let c = s.feed(b"\x1b]133;C;claude%20--model%20Opus\x07");
        let (agent, argv) = agent_from_shell_mark(c.shell.last().unwrap(), &custom).unwrap();
        assert_eq!(argv, ["claude", "--model", "Opus"]);
        assert_eq!(
            agent.resume_command("abc", Some(&argv)).as_deref(),
            Some("claude --model Opus --resume abc")
        );

        // PowerShell call-operator launches keep working end to end.
        let c = s.feed(b"\x1b]133;C;%26%20%22C%3A%5Ctools%5Cclaude.exe%22%20--continue\x07");
        let (agent, argv) = agent_from_shell_mark(c.shell.last().unwrap(), &custom).unwrap();
        assert_eq!(agent, crate::core::cli_agent::CLIAgent::Claude);
        assert_eq!(argv, [r"C:\tools\claude.exe", "--continue"]);
        assert_eq!(
            agent.resume_command("abc", Some(&argv)).as_deref(),
            Some("claude --resume abc"),
            "stale session flags are dropped, not replayed"
        );
    }

    #[test]
    fn sniff_osc133_stray_marks_do_not_reapply_mark_detection() {
        let mut s = OscSniffer::new();

        let mut prev = ShellState::default();
        let c = s.feed(b"\x1b]133;C;.%5Cdev.ps1\x07").shell.pop().unwrap();
        assert!(shell_mark_capture_changed(&prev, &c));
        assert_eq!(
            agent_from_shell_mark(&c, &std::collections::HashMap::new()),
            None
        );
        prev = c;

        let ab = s.feed(b"\x1b]133;A\x1b]133;B\x07").shell.pop().unwrap();
        assert!(!shell_mark_capture_changed(&prev, &ab));
        prev = ab;

        let d = s.feed(b"\x1b]133;D;0\x07").shell.pop().unwrap();
        assert!(shell_mark_capture_changed(&prev, &d));
    }

    #[test]
    fn sniff_osc133_edit_mode_does_not_emit_prompt_state() {
        let mut s = OscSniffer::new();
        let sig = s.feed(b"\x1b]133;V;1\x07");
        assert!(
            sig.shell.is_empty(),
            "edit-mode metadata must not bump prompt state or prompt sequence"
        );

        let b = s.feed(b"\x1b]133;B\x07");
        assert!(b.shell.last().unwrap().active);
        assert!(b.shell.last().unwrap().at_prompt);
    }

    #[test]
    fn foreground_command_distinguishes_the_shell_from_a_command() {
        assert!(!is_foreground_command(Some(1000), Some(1000)));
        assert!(is_foreground_command(Some(2000), Some(1000)));
        assert!(!is_foreground_command(None, Some(1000)));
        assert!(!is_foreground_command(Some(2000), None));
        assert!(!is_foreground_command(Some(0), Some(1000)));
    }

    #[test]
    fn foreground_program_prompt_marks_do_not_claim_the_prompt() {
        let mut s = OscSniffer::new();
        let mut signals = s.feed(b"\x1b]133;A\x1b]133;B\x07");
        assert!(
            signals.shell.last().unwrap().at_prompt,
            "the raw marks read as at-prompt"
        );

        let ssh_running = is_foreground_command(Some(2000), Some(1000));
        if signals.shell.iter().any(|st| st.at_prompt) && ssh_running {
            suppress_relayed_prompt_marks(&mut signals.shell);
        }
        assert!(
            !signals.shell.last().unwrap().at_prompt,
            "a foreground program's prompt marks must not engage the local editor"
        );
        assert!(
            signals.shell.last().unwrap().mark_at_prompt,
            "the mark's own reading survives: over `ssh` it is the far shell speaking, and \
             the only thing this side knows about whether it is busy (#840)"
        );

        let mut local = s.feed(b"\x1b]133;A\x1b]133;B\x07");
        let shell_idle = is_foreground_command(Some(1000), Some(1000));
        if local.shell.iter().any(|st| st.at_prompt) && shell_idle {
            suppress_relayed_prompt_marks(&mut local.shell);
        }
        assert!(local.shell.last().unwrap().at_prompt);
    }

    /// The collapse that suppression performs must not hand the pane back a
    /// prompt it has already left. A far shell's whole turn can arrive in one
    /// read — the previous command's `D`, the prompt's `A`/`B`, then the next
    /// command's `C` — and once `at_prompt` is cleared across the batch those
    /// two entries differ only in the mark's own reading. The collapse keeps
    /// the earlier entry, so that reading has to travel with it or freeness
    /// answers `free` while a remote command is running (#840).
    #[test]
    fn suppression_collapses_a_batch_onto_its_newest_marks_reading() {
        let mut s = OscSniffer::new();
        // Bare `133;C`: nushell's integration emits it with no command name, as
        // do several third-party ones, so `command` cannot tell the two entries
        // apart either.
        let mut turn = s.feed(b"\x1b]133;D;0\x07\x1b]133;A\x07\x1b]133;B\x07\x1b]133;C\x07");
        suppress_relayed_prompt_marks(&mut turn.shell);
        assert_eq!(
            turn.shell.len(),
            1,
            "still one `Prompt` message, exactly as before the mark was added"
        );
        assert!(
            !turn.shell.last().unwrap().mark_at_prompt,
            "the newest mark started a command, so the pane is not at a prompt"
        );

        // And the other order: a command that starts and finishes inside one
        // read has to end at the prompt, not at the `C` that opened it.
        let mut turn = s.feed(b"\x1b]133;C\x07\x1b]133;D;0\x07\x1b]133;A\x07");
        suppress_relayed_prompt_marks(&mut turn.shell);
        assert_eq!(turn.shell.len(), 1);
        assert!(
            turn.shell.last().unwrap().mark_at_prompt,
            "the newest mark is the prompt the far shell just drew"
        );
    }

    /// A prompt mark that arrives while the pane is pointed at a remote host
    /// can only be the far shell's — the near one cannot be at a prompt while
    /// the connection owns its pty. That is what proves the far side runs the
    /// shell integration, and it is the difference between "the remote is
    /// busy" and "we cannot tell" (#840).
    #[test]
    fn a_remote_panes_prompt_mark_latches_and_a_new_hop_clears_it() {
        let mark = |mark_at_prompt: bool, command: Option<&str>| ShellState {
            active: true,
            at_prompt: false,
            mark_at_prompt,
            last_exit_code: None,
            command: command.map(str::to_string),
        };
        let hop = |target: &str| RemoteContext {
            kind: RemoteKind::Ssh,
            argv: vec!["ssh".into(), target.into()],
            target: target.into(),
        };
        /// One pass of the reader's ordering: signals, then the hop the same
        /// read detected, then the latch.
        fn read(st: &mut PaneState, shell: Vec<ShellState>, remote: Option<Option<RemoteContext>>) {
            let saw_prompt_mark = shell.iter().any(|s| s.mark_at_prompt);
            apply_signals(
                st,
                SniffSignals {
                    shell,
                    ..SniffSignals::default()
                },
            );
            if let Some(remote) = remote {
                apply_remote_context(st, remote);
            }
            latch_remote_prompt(st, saw_prompt_mark);
        }

        // Local: the same mark proves nothing about any far side.
        let mut st = test_state(true);
        read(&mut st, vec![mark(true, None)], None);
        assert!(!st.remote_prompt_seen);

        // The near shell's own "I started `ssh`" — no prompt in it — must not
        // latch, even though the hop lands in the same read.
        read(
            &mut st,
            vec![mark(false, Some("ssh build-box"))],
            Some(Some(hop("build-box"))),
        );
        assert!(
            !st.remote_prompt_seen,
            "starting the connection is not evidence about what is behind it"
        );

        // The far shell's opening prompt does — including when it arrives in
        // the very read that first sees the pane as remote, which on a unix
        // host is the common case: the relayed prompt is suppressed, so it
        // cannot trigger the immediate re-probe that would have split the two.
        let mut fresh = test_state(true);
        read(
            &mut fresh,
            vec![mark(true, None)],
            Some(Some(hop("build-box"))),
        );
        assert!(fresh.remote_prompt_seen);
        read(&mut st, vec![mark(true, None)], None);
        assert!(st.remote_prompt_seen);

        // A second hop has to prove itself over again.
        read(&mut st, Vec::new(), Some(Some(hop("other-box"))));
        assert!(!st.remote_prompt_seen);

        // And coming back to the local shell clears it too.
        read(&mut st, vec![mark(true, None)], None);
        assert!(st.remote_prompt_seen);
        read(&mut st, Vec::new(), Some(None));
        assert!(!st.remote_prompt_seen);
    }

    #[test]
    fn sniff_resyncs_on_new_osc_after_an_unterminated_one() {
        let mut s = OscSniffer::new();
        let sig = s.feed(b"\x1b]133;A\x1b]133;B\x07");
        assert!(
            sig.shell.last().is_some_and(|sh| sh.at_prompt),
            "OSC 133;B after an unterminated 133;A was dropped (no resync on `]`)"
        );

        let mut s = OscSniffer::new();
        let sig = s.feed(b"\x1b]7;file://host/dropped\x1b]7;file://host/kept\x07");
        assert_eq!(sig.cwd, Some(PathBuf::from("/kept")));
    }

    #[test]
    fn at_prompt_covers_prompt_draw_gap_across_chunks() {
        let mut s = OscSniffer::new();

        assert!(!s.feed(b"\x1b]133;C\x07").shell.last().unwrap().at_prompt);

        let d = s.feed(b"\x1b]133;D;0\x07");
        assert!(
            d.shell.last().unwrap().at_prompt,
            "D should mark us back at the prompt before the prompt text is drawn"
        );

        let chunk = s.feed(
            b"\x1b]133;A\x07\x1b]7;file://host/repo/tty7\x07\r\ntty7 git:(main) \xe2\x9e\x9c ",
        );
        assert!(
            chunk.shell.last().unwrap().at_prompt,
            "prompt visible but at_prompt=false — the mis-routing window is still open"
        );

        assert!(s.feed(b"\x1b]133;B\x07").shell.last().unwrap().at_prompt);
    }

    #[test]
    fn pty_size_clamps_and_computes_pixels() {
        let ps = pty_size(WinSize {
            cols: 80,
            rows: 24,
            cell_w: 8,
            cell_h: 17,
        });
        assert_eq!(ps.rows, 24);
        assert_eq!(ps.cols, 80);
        assert_eq!(ps.pixel_width, 80 * 8);
        assert_eq!(ps.pixel_height, 24 * 17);

        let z = pty_size(WinSize {
            cols: 0,
            rows: 0,
            cell_w: 0,
            cell_h: 0,
        });
        assert_eq!(z.rows, 1);
        assert_eq!(z.cols, 1);
        assert_eq!(z.pixel_width, 0);
        assert_eq!(z.pixel_height, 0);

        let big = pty_size(WinSize {
            cols: u16::MAX,
            rows: u16::MAX,
            cell_w: u16::MAX,
            cell_h: u16::MAX,
        });
        assert_eq!(big.pixel_width, u16::MAX);
        assert_eq!(big.pixel_height, u16::MAX);
    }

    #[test]
    fn parse_osc7_forms_and_rejections() {
        assert_eq!(
            parse_osc7(b"7;file://host/Users/me/dev"),
            Some(PathBuf::from("/Users/me/dev"))
        );
        assert_eq!(parse_osc7(b"7;file:///etc"), Some(PathBuf::from("/etc")));
        assert_eq!(parse_osc7(b"7;/var/log"), Some(PathBuf::from("/var/log")));
        assert_eq!(
            parse_osc7(b"7;file://host/a%20b"),
            Some(PathBuf::from("/a b"))
        );
        assert_eq!(
            parse_osc7(b"7;file://host/%E4%B8%AD%E6%96%87"),
            Some(PathBuf::from("/中文"))
        );
        assert_eq!(
            parse_osc7(b"7;file://host/tmp/a%2520b"),
            Some(PathBuf::from("/tmp/a%20b"))
        );
        assert!(parse_osc7(b"8;file://host/x").is_none());
        assert!(parse_osc7(b"7;file://host").is_none());
        assert!(parse_osc7(b"7;relative/path").is_none());
        assert!(parse_osc7(b"7;file://host").is_none());
    }

    #[test]
    fn strip_uri_drive_slash_only_unwraps_drive_paths() {
        assert_eq!(strip_uri_drive_slash("/C:/Users/foo"), "C:/Users/foo");
        assert_eq!(strip_uri_drive_slash("/d:/x"), "d:/x");
        assert_eq!(strip_uri_drive_slash("/home/me/dev"), "/home/me/dev");
        assert_eq!(strip_uri_drive_slash("//host/share"), "//host/share");
        assert_eq!(strip_uri_drive_slash("C:/already"), "C:/already");
        assert_eq!(strip_uri_drive_slash("/"), "/");
    }

    #[test]
    fn percent_decode_handles_escapes_and_garbage() {
        assert_eq!(percent_decode(b"a%20b"), b"a b");
        assert_eq!(percent_decode(b"%2F"), b"/");
        assert_eq!(percent_decode(b"%2f"), b"/");
        assert_eq!(percent_decode(b"%GG"), b"%GG");
        assert_eq!(percent_decode(b"x%2"), b"x%2");
        assert_eq!(percent_decode(b"plain"), b"plain");
    }

    #[test]
    fn hex_val_ranges() {
        assert_eq!(hex_val(b'0'), Some(0));
        assert_eq!(hex_val(b'9'), Some(9));
        assert_eq!(hex_val(b'a'), Some(10));
        assert_eq!(hex_val(b'f'), Some(15));
        assert_eq!(hex_val(b'A'), Some(10));
        assert_eq!(hex_val(b'F'), Some(15));
        assert!(hex_val(b'g').is_none());
        assert!(hex_val(b' ').is_none());
        assert!(hex_val(b'/').is_none());
    }

    #[test]
    fn osc133_exit_code_parsing() {
        let mut s = OscSniffer::new();
        let d = s.feed(b"\x1b]133;D\x07");
        assert!(d.shell.last().unwrap().at_prompt);
        assert_eq!(d.shell.last().unwrap().last_exit_code, None);

        let d = s.feed(b"\x1b]133;D;oops\x07");
        assert_eq!(d.shell.last().unwrap().last_exit_code, None);

        let d = s.feed(b"\x1b]133;D;-1\x07");
        assert_eq!(d.shell.last().unwrap().last_exit_code, Some(-1));
    }

    /// A discard writer for `spawn_reader` tests that don't inspect the PTY
    /// write-back path (graphics query replies).
    fn null_writer() -> Arc<Mutex<Box<dyn Write + Send>>> {
        Arc::new(Mutex::new(Box::new(std::io::sink())))
    }

    fn test_state(alive: bool) -> PaneState {
        PaneState {
            id: 0,
            ring: ReplayRing::new(ws(80, 24)),
            subscriber: None,
            subscriber_epoch: 0,
            allow_remote_clipboard_write: false,
            clipboard_write_from_spec: None,
            observers: Vec::new(),
            observer_seq: 0,
            lease: None,
            lease_watch: false,
            shell_spec: None,
            cwd: None,
            osc_title: None,
            shell: ShellState::default(),
            remote_prompt_seen: false,
            ssh_phase: None,
            modes: TerminalModes::default(),
            remote: None,
            agent: None,
            agent_session: None,
            agent_argv: None,
            agent_clock: AgentClock::default(),
            alive,
            exit_code: None,
            last_redraw_nudge: None,
        }
    }

    #[test]
    fn interrupt_keys_are_recognised_in_every_encoding() {
        for key in [
            &b"\x1b"[..],
            b"\x03",
            b"\x1b[27u",
            b"\x1b[27;1u",
            b"\x1b[27;1:1u",
            b"\x1b[27;65u",
            b"\x1b[99;5u",
            b"\x1b[99;5:1u",
            b"\x1b[99:67;5u",
            b"\x1b[27;5;99~",
        ] {
            assert!(is_interrupt_key(key), "{key:?}");
        }
        for key in [
            &b"\x1b[A"[..],
            b"\x1b\x1b",
            b"\x1b[27;1:3u",
            b"\x1b[27;3u",
            b"\x1b[99u",
            b"\x1b[99;6u",
            b"abc\x03",
            b"\x1b[13u",
            b"q",
        ] {
            assert!(!is_interrupt_key(key), "{key:?}");
        }
    }

    /// Grok Build's Esc does not stop its turn; its Ctrl+C does.
    #[test]
    fn grok_builds_turn_is_stopped_by_ctrl_c_alone() {
        use crate::core::cli_agent::CLIAgent;
        let grok = Some(CLIAgent::Grok);
        assert!(!interrupts(grok, b"\x1b"));
        assert!(!interrupts(grok, b"\x1b[27;1:1u"));
        assert!(interrupts(grok, b"\x03"));
        assert!(interrupts(grok, b"\x1b[99;5u"));
        assert!(interrupts(Some(CLIAgent::Pi), b"\x1b"));
        assert!(interrupts(None, b"\x1b"));
    }

    fn working_session() -> crate::core::cli_agent::AgentSessionState {
        crate::core::cli_agent::AgentSessionState {
            status: crate::core::cli_agent::AgentStatus::Working,
            rich: true,
            ..Default::default()
        }
    }

    #[test]
    fn an_interrupt_settles_only_if_nothing_spoke_after_it() {
        use crate::core::cli_agent::AgentStatus;

        let mut st = test_state(true);
        st.agent_session = Some(working_session());
        st.agent_clock.interrupt_pending = true;
        let armed = st.agent_clock.generation;
        settle_interrupt(&mut st, armed);
        let sess = st.agent_session.as_ref().unwrap();
        assert_eq!(sess.status, AgentStatus::Done);
        assert!(sess.inferred);
        assert!(!st.agent_clock.interrupt_pending);

        let mut st = test_state(true);
        st.agent_session = Some(working_session());
        let armed = st.agent_clock.generation;
        st.agent_clock.generation += 1;
        settle_interrupt(&mut st, armed);
        assert_eq!(
            st.agent_session.as_ref().unwrap().status,
            AgentStatus::Working,
            "a hook event after the key has the last word"
        );

        let mut st = test_state(false);
        st.agent_session = Some(working_session());
        let armed = st.agent_clock.generation;
        settle_interrupt(&mut st, armed);
        assert_eq!(
            st.agent_session.as_ref().unwrap().status,
            AgentStatus::Working,
            "a dead pane is left to its exit report"
        );
    }

    #[test]
    fn an_interrupt_arms_once_and_only_mid_turn() {
        let state = Arc::new(Mutex::new(test_state(true)));
        arm_interrupt(&state);
        assert!(
            !state.lock().unwrap().agent_clock.interrupt_pending,
            "no agent"
        );

        state.lock().unwrap().agent_session = Some(crate::core::cli_agent::AgentSessionState {
            rich: false,
            ..working_session()
        });
        arm_interrupt(&state);
        assert!(
            !state.lock().unwrap().agent_clock.interrupt_pending,
            "a status without hooks behind it has no Stop to miss"
        );

        state.lock().unwrap().agent_session = Some(working_session());
        arm_interrupt(&state);
        assert!(state.lock().unwrap().agent_clock.interrupt_pending);
    }

    #[test]
    fn a_turn_silent_past_the_limit_goes_idle() {
        use crate::core::cli_agent::AgentStatus;

        let now = std::time::Instant::now();
        let mut st = test_state(true);
        st.agent_session = Some(working_session());

        expire_stale_agent(&mut st, now);
        assert_eq!(
            st.agent_clock.last_event,
            Some(now),
            "a turn with no event time starts the clock rather than expiring"
        );
        expire_stale_agent(&mut st, now + AGENT_STALE_AFTER - Duration::from_secs(1));
        assert_eq!(
            st.agent_session.as_ref().unwrap().status,
            AgentStatus::Working
        );

        expire_stale_agent(&mut st, now + AGENT_STALE_AFTER);
        let sess = st.agent_session.as_ref().unwrap();
        assert_eq!(sess.status, AgentStatus::Idle);
        assert!(sess.inferred);
    }

    /// A pane that exits while its agent asks something leaves nothing to
    /// answer it: the prompt goes, and subscribers hear so.
    #[test]
    fn an_exited_pane_drops_its_agents_prompt() {
        use crate::core::cli_agent::{
            AgentPrompt, AgentPromptKind, AgentSessionState, AgentStatus,
        };

        let mut st = test_state(true);
        drop_agent_prompt(&mut st);
        assert!(st.agent_session.is_none());

        st.agent_session = Some(AgentSessionState {
            status: AgentStatus::Waiting,
            rich: true,
            prompt: Some(AgentPrompt {
                id: "toolu_1".into(),
                kind: AgentPromptKind::Permission {
                    tool: "Bash".into(),
                    summary: "ls".into(),
                    detail: None,
                },
            }),
            ..Default::default()
        });
        drop_agent_prompt(&mut st);
        let sess = st.agent_session.as_ref().unwrap();
        assert_eq!(sess.prompt, None);
        assert_eq!(sess.status, AgentStatus::Waiting);
    }

    #[test]
    fn hook_events_restart_the_agent_clock() {
        use crate::core::cli_agent::{AgentEvent, AgentEventKind};

        let mut st = test_state(true);
        let before = st.agent_clock.generation;
        apply_agent_signals(
            &mut st,
            vec![AgentEvent {
                agent: None,
                kind: AgentEventKind::PromptSubmit,
                session_id: None,
                message: None,
                cwd: None,
                source: None,
                readout: Default::default(),
                prompt: None,
            }],
            None,
        );
        assert_ne!(st.agent_clock.generation, before);
        assert!(st.agent_clock.last_event.is_some());
    }

    #[test]
    fn a_status_that_leaves_and_returns_in_one_batch_is_restamped() {
        use crate::core::cli_agent::{AgentEvent, AgentEventKind, AgentSessionState, AgentStatus};

        let event = |kind| AgentEvent {
            agent: None,
            kind,
            session_id: None,
            message: None,
            cwd: None,
            source: None,
            readout: Default::default(),
            prompt: None,
        };
        let mut st = test_state(true);
        st.agent_session = Some(AgentSessionState {
            status: AgentStatus::Done,
            since_ms: Some(1),
            ..Default::default()
        });
        apply_agent_signals(
            &mut st,
            vec![
                event(AgentEventKind::PromptSubmit),
                event(AgentEventKind::Stop),
            ],
            None,
        );
        let sess = st.agent_session.as_ref().unwrap();
        assert_eq!(sess.status, AgentStatus::Done);
        assert!(
            sess.since_ms.is_some_and(|ms| ms > 1),
            "a new turn finished, so its Done is not the old one"
        );
    }

    #[test]
    fn observed_facts_prefer_the_sessions_argv_and_carry_its_status() {
        use crate::core::cli_agent::{AgentSessionState, AgentStatus, CLIAgent};

        let mut st = test_state(true);
        assert_eq!(
            observed_facts(&st),
            ObservedFacts {
                cwd: None,
                osc_title: None,
                agent: None,
                shell: None,
            }
        );

        st.cwd = Some(PathBuf::from("/work/api"));
        st.agent = Some(CLIAgent::Claude);
        st.agent_argv = Some(vec!["claude".into()]);
        st.agent_session = Some(AgentSessionState {
            status: AgentStatus::Working,
            session_id: Some("sess-1".into()),
            launch_argv: Some(vec!["claude".into(), "--model".into(), "opus".into()]),
            ..Default::default()
        });

        let facts = observed_facts(&st);
        assert_eq!(facts.cwd.as_deref(), Some("/work/api"));
        let agent = facts.agent.expect("an agent in the foreground is a fact");
        assert_eq!(agent.agent, CLIAgent::Claude);
        assert_eq!(agent.session_id.as_deref(), Some("sess-1"));
        assert_eq!(
            agent.launch_argv.as_deref(),
            Some(&["claude".to_string(), "--model".into(), "opus".into()][..]),
            "the session's own argv outranks the identity poll's capture"
        );
        assert_eq!(agent.status, Some(AgentStatus::Working));

        st.agent_session = None;
        let facts = observed_facts(&st);
        assert_eq!(
            facts.agent.unwrap().launch_argv.as_deref(),
            Some(&["claude".to_string()][..])
        );
    }

    #[test]
    fn a_pane_killed_with_its_agent_keeps_the_facts_a_resume_needs() {
        use crate::core::cli_agent::{AgentSessionState, CLIAgent};
        use crate::core::machine::{
            AgentFacts, MACHINE_FILE, MachineStore, OBSERVE_SLOT, PaneSeed, publish_observations,
            withdraw_observations,
        };

        const PANE: u64 = 77;
        let _slot = OBSERVE_SLOT.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::TempDir::new().unwrap();
        let store = MachineStore::open(dir.path().join(MACHINE_FILE));
        let ws = store.workspace_create(None, None, None).unwrap();
        store
            .tab_create(
                ws.id,
                None,
                PaneSeed {
                    pane: PANE,
                    cwd: Some("/work/api".to_string()),
                    ssh_spec: None,
                    agent: Some(AgentFacts {
                        agent: CLIAgent::Claude,
                        session_id: Some("sess-1".to_string()),
                        launch_argv: Some(vec!["claude".to_string()]),
                        status: None,
                    }),
                    shell: None,
                },
                None,
                None,
            )
            .unwrap();
        publish_observations(&store);

        let run = |shutting_down: bool| {
            let mut state = test_state(true);
            state.id = PANE;
            state.agent = Some(CLIAgent::Claude);
            state.agent_session = Some(AgentSessionState {
                session_id: Some("sess-1".to_string()),
                ..Default::default()
            });
            DaemonPane::spawn_reader(
                Arc::new(Mutex::new(state)),
                Arc::new(AtomicBool::new(shutting_down)),
                Arc::new(OutputGate::new()),
                Box::new(std::io::Cursor::new(b"\x1b]133;D;0\x07".to_vec())),
                null_writer(),
                || false,
                ForegroundProbes {
                    group: Box::new(|| None),
                    remote: Box::new(|| None),
                    agent: Box::new(|| Some(None)),
                    cwd: Box::new(|| None),
                },
                Arc::new(DeathReporter::new(|| {})),
            )
            .join()
            .unwrap();
        };

        run(true);
        let kept = store
            .pane(PANE)
            .expect("the record outlives the pane")
            .agent
            .expect("a teardown must not report the agent away");
        assert_eq!(kept.session_id.as_deref(), Some("sess-1"));

        run(false);
        assert!(
            store.pane(PANE).unwrap().agent.is_none(),
            "an agent that left a pane still in use is a fact, and clears"
        );

        withdraw_observations();
    }

    /// The whole path a title takes into the tree: sniffed out of the pane's
    /// own output, kept on its state, and written to the record every other
    /// viewer reads. Nothing else can name the tabs of a workspace this process
    /// does not own — without this the switcher fell back to the agent, and
    /// every tab of a workspace running one read "Claude Code".
    #[test]
    fn a_pane_title_reaches_the_machine_tree() {
        use crate::core::machine::{
            MACHINE_FILE, MachineStore, OBSERVE_SLOT, PaneSeed, publish_observations,
            withdraw_observations,
        };

        const PANE: u64 = 78;
        let _slot = OBSERVE_SLOT.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::TempDir::new().unwrap();
        let store = MachineStore::open(dir.path().join(MACHINE_FILE));
        let ws = store.workspace_create(None, None, None).unwrap();
        store
            .tab_create(ws.id, None, PaneSeed::bare(PANE), None, None)
            .unwrap();
        publish_observations(&store);

        let run = |had: Option<&str>, output: &[u8]| {
            let mut state = test_state(true);
            state.id = PANE;
            state.osc_title = had.map(str::to_string);
            DaemonPane::spawn_reader(
                Arc::new(Mutex::new(state)),
                Arc::new(AtomicBool::new(false)),
                Arc::new(OutputGate::new()),
                Box::new(std::io::Cursor::new(output.to_vec())),
                null_writer(),
                || false,
                ForegroundProbes {
                    group: Box::new(|| None),
                    remote: Box::new(|| None),
                    agent: Box::new(|| Some(None)),
                    cwd: Box::new(|| None),
                },
                Arc::new(DeathReporter::new(|| {})),
            )
            .join()
            .unwrap();
            store.pane(PANE).expect("the record was seeded").osc_title
        };

        assert_eq!(
            run(None, b"\x1b]0;\xe2\x9c\xb3 fixing the switcher\x07").as_deref(),
            Some("✳ fixing the switcher")
        );
        assert_eq!(
            run(Some("✳ fixing the switcher"), b"\x1b]2;\x07"),
            None,
            "a pane that resets its title clears the one on record"
        );

        withdraw_observations();
    }

    /// Claude Code ends its OSC 11 theme query with DA1 and waits for both.
    /// Started in a pane no window shows (an agent woken at launch), it got
    /// neither and never checked the theme again.
    #[test]
    fn a_detached_pane_answers_its_queries_and_an_attached_one_leaves_them_to_the_client() {
        #[derive(Clone, Default)]
        struct Sink(Arc<Mutex<Vec<u8>>>);
        impl Write for Sink {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let sink = Sink::default();
        let writer: Mutex<Box<dyn Write + Send>> = Mutex::new(Box::new(sink.clone()));
        let mut st = test_state(true);
        let da1 = detached_reply(Query::DeviceAttributes, false, ws(80, 24));
        let read = |st: &mut PaneState, bytes: &[u8]| {
            record_output(st, bytes);
            let (owed, size) = owed_queries(st);
            answer_queries(&writer, &owed, size);
            std::mem::take(&mut *sink.0.lock().unwrap())
        };

        assert_eq!(
            read(&mut st, b"\x1b]11;?\x07\x1b[c\x1b[0c"),
            [da1.clone(), da1.clone()].concat()
        );
        assert!(read(&mut st, b"\x1b[").is_empty());
        assert_eq!(
            read(&mut st, b"c"),
            da1,
            "split across reads, answered once"
        );

        let (tx, _rx) = mpsc::channel();
        st.subscriber = Some(tx);
        assert!(
            read(&mut st, b"\x1b[c\x1b[?996n").is_empty(),
            "the client answers"
        );
        assert!(read(&mut st, b"\x1b[").is_empty());
        st.subscriber = None;
        assert_eq!(
            read(&mut st, b"c"),
            da1,
            "split across a detach, answered once"
        );
        assert!(read(&mut st, b"\x1b[").is_empty());
        let (tx, _rx) = mpsc::channel();
        st.subscriber = Some(tx);
        assert!(
            read(&mut st, b"c").is_empty(),
            "split across an attach, the client's"
        );
        assert!(
            st.ring.modes().take_queries().is_empty(),
            "a handoff refolding the ring does not ask again"
        );
    }

    /// pi sizes every image it draws from `CSI 16 t`, and no client emulator
    /// answers it (vte hands 14 and 18 out, not 16) — so the daemon has to, even
    /// with a window attached. An unsized pane stays silent rather than
    /// answering `0;0`, which a sender would divide by.
    #[test]
    fn the_cell_size_query_is_answered_by_the_daemon_whether_or_not_a_client_is_attached() {
        #[derive(Clone, Default)]
        struct Sink(Arc<Mutex<Vec<u8>>>);
        impl Write for Sink {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let sink = Sink::default();
        let writer: Mutex<Box<dyn Write + Send>> = Mutex::new(Box::new(sink.clone()));
        let mut st = test_state(true);
        let (tx, _rx) = mpsc::channel();
        st.subscriber = Some(tx);

        let read = |st: &mut PaneState, bytes: &[u8]| {
            record_output(st, bytes);
            let (owed, size) = owed_queries(st);
            answer_queries(&writer, &owed, size);
            std::mem::take(&mut *sink.0.lock().unwrap())
        };

        assert_eq!(
            read(&mut st, b"\x1b[16t"),
            b"\x1b[6;16;8t".to_vec(),
            "cell height then width, from the pane's own metrics"
        );
        assert!(
            read(&mut st, b"\x1b[").is_empty(),
            "split, not answered yet"
        );
        assert_eq!(read(&mut st, b"16t"), b"\x1b[6;16;8t".to_vec());
        // `CSI 15 t` / `CSI 17 t` are other reports; only 16 is ours.
        assert!(read(&mut st, b"\x1b[15t\x1b[17t").is_empty());

        // A pane nobody has sized yet has no cell size to report.
        let mut unsized_pane = test_state(true);
        unsized_pane.ring = ReplayRing::new(WinSize {
            cols: 80,
            rows: 24,
            cell_w: 0,
            cell_h: 0,
        });
        assert!(read(&mut unsized_pane, b"\x1b[16t").is_empty());
    }

    #[test]
    fn a_detached_colour_scheme_query_reports_the_theme_the_window_last_drew() {
        assert_eq!(
            detached_reply(Query::ColorScheme, true, ws(80, 24)),
            b"\x1b[?997;1n"
        );
        assert_eq!(
            detached_reply(Query::ColorScheme, false, ws(80, 24)),
            b"\x1b[?997;2n"
        );
    }

    #[test]
    fn sentinel_events_drive_agent_session_state() {
        use crate::core::cli_agent::{AgentStatus, CLIAgent};

        let mut st = test_state(true);
        let (tx, rx) = mpsc::channel();
        st.subscriber = Some(tx);

        let mut sniffer = OscSniffer::new();
        let stream = concat!(
            "\x1b]777;notify;tty7://cli-agent;",
            r#"{"v":1,"agent":"claude","event":"session-start","session_id":"sid-9"}"#,
            "\x07",
            "\x1b]777;notify;tty7://cli-agent;",
            r#"{"v":1,"agent":"claude","event":"prompt-submit"}"#,
            "\x07",
        );
        apply_signals(&mut st, sniffer.feed(stream.as_bytes()));

        assert_eq!(st.agent, Some(CLIAgent::Claude));
        let sess = st.agent_session.clone().expect("session state exists");
        assert_eq!(sess.status, AgentStatus::Working);
        assert_eq!(sess.session_id.as_deref(), Some("sid-9"));
        assert!(sess.rich);

        assert!(matches!(
            rx.try_recv(),
            Ok(DaemonMsg::Agent(Some(CLIAgent::Claude)))
        ));
        assert!(matches!(
            rx.try_recv(),
            Ok(DaemonMsg::AgentStatus(Some(s))) if s.status == AgentStatus::Working
        ));

        let waiting = concat!(
            "\x1b]777;notify;tty7://cli-agent;",
            r#"{"event":"notification","message":"Claude needs your permission to use Bash"}"#,
            "\x07",
        );
        apply_signals(&mut st, sniffer.feed(waiting.as_bytes()));
        assert_eq!(
            st.agent_session.as_ref().unwrap().status,
            AgentStatus::Waiting
        );
        assert!(matches!(
            rx.try_recv(),
            Ok(DaemonMsg::AgentStatus(Some(s))) if s.message.as_deref().unwrap().contains("permission")
        ));

        apply_agent(&mut st, None);
        assert!(st.agent_session.is_none());
        assert!(matches!(rx.try_recv(), Ok(DaemonMsg::AgentStatus(None))));
        assert!(matches!(rx.try_recv(), Ok(DaemonMsg::Agent(None))));
    }

    #[test]
    fn a_foreign_agent_hook_does_not_replace_the_foreground_session() {
        use crate::core::cli_agent::CLIAgent;

        let mut st = test_state(true);
        let mut sniffer = OscSniffer::new();
        let omp = concat!(
            "\x1b]777;notify;tty7://cli-agent;",
            r#"{"v":1,"agent":"omp","event":"session-start","session_id":"01a0d21f-2f79-72e0-bb16-d6d908aaa6e0"}"#,
            "\x07",
        );
        apply_signals(&mut st, sniffer.feed(omp.as_bytes()));
        assert_eq!(st.agent, Some(CLIAgent::OhMyPi));

        let claude = concat!(
            "\x1b]777;notify;tty7://cli-agent;",
            r#"{"v":1,"agent":"claude","event":"session-start","session_id":"e18a20ff-4c8c-4b94-867b-dd4b79032a6c"}"#,
            "\x07",
        );
        apply_signals(&mut st, sniffer.feed(claude.as_bytes()));
        assert_eq!(
            st.agent_session.as_ref().unwrap().session_id.as_deref(),
            Some("01a0d21f-2f79-72e0-bb16-d6d908aaa6e0"),
            "a Claude hook on an omp pane must not steal the session id"
        );

        apply_agent(&mut st, Some((CLIAgent::Claude, vec!["claude".into()])));
        assert!(
            st.agent_session.is_none(),
            "switching the foreground agent drops the previous session"
        );
    }

    #[test]
    fn a_resumed_codex_session_keeps_its_id_before_the_first_turn() {
        use crate::core::cli_agent::CLIAgent;
        let argv = |s: &str| s.split(' ').map(String::from).collect::<Vec<_>>();

        let mut st = test_state(true);
        apply_agent(
            &mut st,
            Some((CLIAgent::Codex, argv("codex resume 0199a1b2-c3d4 --yolo"))),
        );
        let sess = st
            .agent_session
            .clone()
            .expect("the resume names a session");
        assert_eq!(sess.session_id.as_deref(), Some("0199a1b2-c3d4"));
        assert_eq!(
            sess.launch_argv.as_deref(),
            Some(&argv("codex resume 0199a1b2-c3d4 --yolo")[..])
        );

        // The agent's own report still wins once it arrives.
        let mut sniffer = OscSniffer::new();
        let start = concat!(
            "\x1b]777;notify;tty7://cli-agent;",
            r#"{"v":1,"agent":"codex","event":"session-start","session_id":"0199-reported"}"#,
            "\x07",
        );
        apply_signals(&mut st, sniffer.feed(start.as_bytes()));
        assert_eq!(
            st.agent_session.as_ref().unwrap().session_id.as_deref(),
            Some("0199-reported")
        );
        apply_agent(
            &mut st,
            Some((CLIAgent::Codex, argv("codex resume 0199a1b2-c3d4 --yolo"))),
        );
        assert_eq!(
            st.agent_session.as_ref().unwrap().session_id.as_deref(),
            Some("0199-reported"),
            "a seeded id never overwrites a reported one"
        );

        let mut st = test_state(true);
        apply_agent(
            &mut st,
            Some((CLIAgent::Codex, argv("codex resume --last"))),
        );
        assert!(st.agent_session.is_none(), "--last names no session");
        apply_agent(&mut st, Some((CLIAgent::Codex, argv("codex"))));
        assert!(st.agent_session.is_none(), "a fresh launch has no id yet");
    }

    #[test]
    fn a_kitty_notification_marks_a_hookless_agent_waiting() {
        use crate::core::cli_agent::{AgentStatus, CLIAgent};

        let mut st = test_state(true);
        st.agent = Some(CLIAgent::Claude);
        let mut sniffer = OscSniffer::new();
        apply_signals(
            &mut st,
            sniffer.feed(
                b"\x1b]99;i=7:d=0:p=title;Claude Code\x07\x1b]99;i=7:p=body;Claude needs your permission\x07\x1b]99;i=7:d=1:a=focus;\x07",
            ),
        );
        let sess = st.agent_session.clone().unwrap();
        assert_eq!(sess.status, AgentStatus::Waiting);
        assert_eq!(
            sess.message.as_deref(),
            Some("Claude needs your permission")
        );
    }

    #[test]
    fn opaque_notifications_only_fall_back_when_no_rich_state() {
        use crate::core::cli_agent::{AgentSessionState, AgentStatus, CLIAgent};

        let mut st = test_state(true);
        let mut sniffer = OscSniffer::new();
        apply_signals(&mut st, sniffer.feed(b"\x1b]9;Build finished\x07"));
        assert!(st.agent_session.is_none());

        st.agent = Some(CLIAgent::Codex);
        apply_signals(
            &mut st,
            sniffer.feed(b"\x1b]9;Codex wants to run tests\x07"),
        );
        let sess = st.agent_session.clone().unwrap();
        assert_eq!(sess.status, AgentStatus::Waiting);
        assert!(!sess.rich);

        st.agent_session = Some(AgentSessionState {
            status: AgentStatus::Working,
            message: None,
            session_id: Some("sid".into()),
            launch_argv: None,
            rich: true,
            cwd: None,
            activity: 0,
            turns: 0,
            inferred: false,
            readout: Default::default(),
            since_ms: None,
            prompt: None,
        });
        apply_signals(&mut st, sniffer.feed(b"\x1b]9;noise\x07"));
        assert_eq!(
            st.agent_session.as_ref().unwrap().status,
            AgentStatus::Working
        );
    }

    #[test]
    fn probed_cwd_corrects_a_pane_whose_shell_never_reports_osc7() {
        let mut st = test_state(true);
        st.cwd = Some(PathBuf::from("/Users/alice"));
        let (tx, rx) = mpsc::channel();
        st.subscriber = Some(tx);

        apply_probed_cwd(&mut st, Some(PathBuf::from("/Users/alice/dev/tty7")));

        assert_eq!(st.cwd.as_deref(), Some(Path::new("/Users/alice/dev/tty7")));
        assert!(
            matches!(rx.try_recv(), Ok(DaemonMsg::Cwd(p)) if p == PathBuf::from("/Users/alice/dev/tty7"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn probed_cwd_keeps_the_shells_spelling_for_a_symlinked_path() {
        let tmp = std::env::temp_dir().join(format!("tty7-cwd-{}", std::process::id()));
        let real = tmp.join("real");
        let link = tmp.join("link");
        std::fs::create_dir_all(&real).unwrap();
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let mut st = test_state(true);
        st.cwd = Some(link.clone());
        let (tx, rx) = mpsc::channel();
        st.subscriber = Some(tx);

        apply_probed_cwd(&mut st, Some(real.canonicalize().unwrap()));

        assert_eq!(st.cwd.as_deref(), Some(link.as_path()));
        assert!(rx.try_recv().is_err(), "same directory → nothing to tell");

        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn probed_cwd_matching_the_reported_one_says_nothing() {
        let mut st = test_state(true);
        st.cwd = Some(PathBuf::from("/Users/alice/dev/tty7"));
        let (tx, rx) = mpsc::channel();
        st.subscriber = Some(tx);

        apply_probed_cwd(&mut st, Some(PathBuf::from("/Users/alice/dev/tty7")));

        assert_eq!(st.cwd.as_deref(), Some(Path::new("/Users/alice/dev/tty7")));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn probed_cwd_declines_to_speak_for_a_remote_pane() {
        let mut st = test_state(true);
        st.remote = Some(RemoteContext {
            kind: RemoteKind::Ssh,
            argv: vec!["ssh".into(), "build-box".into()],
            target: "build-box".into(),
        });
        st.cwd = None;
        let (tx, rx) = mpsc::channel();
        st.subscriber = Some(tx);

        apply_probed_cwd(&mut st, Some(PathBuf::from("/Users/alice/dev/tty7")));

        assert_eq!(st.cwd, None);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn probed_cwd_absent_leaves_the_reported_cwd_alone() {
        let mut st = test_state(true);
        st.cwd = Some(PathBuf::from("/work"));
        let (tx, rx) = mpsc::channel();
        st.subscriber = Some(tx);

        apply_probed_cwd(&mut st, None);

        assert_eq!(st.cwd.as_deref(), Some(Path::new("/work")));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn attach_replays_state_in_order_and_installs_subscriber() {
        let mut st = test_state(true);
        st.ring.append(b"screen");
        st.cwd = Some(PathBuf::from("/work"));

        let (tx, rx) = mpsc::channel();
        let epoch = attach_subscriber(&mut st, tx);
        assert_eq!(epoch, 1);
        assert!(st.subscriber.is_some());
        assert!(matches!(rx.try_recv(), Ok(DaemonMsg::Size(_))));
        assert!(matches!(rx.try_recv(), Ok(DaemonMsg::Snapshot(b)) if b == b"screen"));
        assert!(
            matches!(rx.try_recv(), Ok(DaemonMsg::Cwd(p)) if p.as_path() == std::path::Path::new("/work"))
        );
        assert!(rx.try_recv().is_err());
    }

    /// Issue #711. A pane whose shell printed its prompt and then handed the
    /// terminal to a full-screen program keeps `at_prompt` set for as long as
    /// that program runs — nothing clears the flag but a `133;C` the program
    /// has no reason to send. The live path already refuses to believe a
    /// prompt mark that arrives while a foreground command owns the pty; the
    /// replay used to re-assert the stored value regardless.
    ///
    /// What the client does with "at a prompt" is scrub the TUI modes it finds
    /// in its grid — the alternate screen first (`\x1b[?1049l`) — because a
    /// prompting shell means no full-screen program can own the pane. On a
    /// replay that alternate screen is the one the ring just rebuilt, so the
    /// scrub swapped it away and left the primary screen underneath: the shell
    /// banner and the command line the pane was born with, with the program
    /// still painting differential updates into a grid that no longer holds
    /// what they are differences from.
    #[test]
    fn a_replay_does_not_claim_a_prompt_while_a_program_owns_the_pane() {
        let mut st = test_state(true);
        // The shell prompted, then `claude` took the terminal and entered the
        // alternate screen. No `133;C` ever arrived, so the flag still stands.
        st.shell = ShellState {
            active: true,
            at_prompt: true,
            // The mark said the same thing; nothing has superseded it.
            mark_at_prompt: true,
            last_exit_code: Some(0),
            command: None,
        };
        st.ring.append(b"\x1b[?1049h\x1b[2Jthe agent's screen");

        let (tx, rx) = mpsc::channel();
        attach_subscriber_with_permissions(&mut st, tx, &OutputGate::new(), false, true);

        let replayed = drain(&rx);
        let prompt = replayed
            .iter()
            .find_map(|msg| match msg {
                DaemonMsg::Prompt {
                    active, at_prompt, ..
                } => Some((*active, *at_prompt)),
                _ => None,
            })
            .expect("shell integration is on, so the replay reports the prompt state");
        assert_eq!(
            prompt,
            (true, false),
            "a pane with a program in the foreground is not at a prompt, whatever the last \
             OSC 133 mark said; claiming otherwise costs the client the screen the ring just \
             replayed"
        );
    }

    /// The other half of the same gate, and the reason it is a gate rather
    /// than a deletion: an `ssh` that died mid-`vim` leaves `?1049h` in the
    /// ring with no `?1049l` behind it, and the host shell's next prompt is
    /// the only thing that says the alternate screen is stale. With nothing in
    /// the foreground the report goes out as it always did, and a re-attach
    /// still heals that pane.
    #[test]
    fn a_replay_still_reports_a_prompt_when_the_shell_owns_the_pane() {
        let mut st = test_state(true);
        st.shell = ShellState {
            active: true,
            at_prompt: true,
            // The mark said the same thing; nothing has superseded it.
            mark_at_prompt: true,
            last_exit_code: Some(0),
            command: None,
        };
        st.ring.append(b"\x1b[?1049hstranded alt screen");

        let (tx, rx) = mpsc::channel();
        attach_subscriber_with_permissions(&mut st, tx, &OutputGate::new(), false, false);

        assert!(
            drain(&rx).iter().any(|msg| matches!(
                msg,
                DaemonMsg::Prompt {
                    active: true,
                    at_prompt: true,
                    ..
                }
            )),
            "with no foreground command the stored prompt state is the truth, and the client \
             needs it to leave a stranded alternate screen"
        );
    }

    #[test]
    fn attach_replays_initial_cwd_even_before_shell_reports_osc7() {
        let mut st = test_state(true);
        st.cwd = Some(PathBuf::from("/Users/alice/clone/tty7"));

        let (tx, rx) = mpsc::channel();
        attach_subscriber(&mut st, tx);

        assert!(matches!(rx.try_recv(), Ok(DaemonMsg::Size(_))));
        assert!(matches!(rx.try_recv(), Ok(DaemonMsg::Snapshot(_))));
        assert!(
            matches!(rx.try_recv(), Ok(DaemonMsg::Cwd(p)) if p == PathBuf::from("/Users/alice/clone/tty7"))
        );
    }

    /// Issue #774: `btop` sends its alternate-screen and mouse-reporting
    /// prefix once, when it starts, and then refreshes for hours. The ring
    /// holds the last few megabytes of those refreshes and nothing of the
    /// prefix, so a client that rebuilt its terminal from replayed bytes alone
    /// came back on the primary screen with reporting off — and its wheel,
    /// reading those modes, scrolled the scrollback of a screen that has none.
    #[test]
    fn attach_restores_modes_whose_bytes_the_ring_has_dropped() {
        let mut st = test_state(true);
        record_output(&mut st, b"\x1b[?1049h\x1b[?1002h\x1b[?1006h");
        // A long enough run of refreshes to push the prefix out of the front.
        record_output(&mut st, &vec![b'.'; RING_CAP]);
        assert!(
            !st.ring.flatten().windows(8).any(|w| w == b"\x1b[?1049h"),
            "the point of the test is that the prefix is gone from the ring"
        );

        let (tx, rx) = mpsc::channel();
        attach_subscriber(&mut st, tx);

        // Ahead of the replayed screen, so the frames land in the buffer the
        // modes put the client on.
        assert!(
            matches!(rx.try_recv(), Ok(DaemonMsg::Snapshot(b)) if b == b"\x1b[?1049h\x1b[?1002h\x1b[?1006h"),
            "the modes the ring lost must be re-sent, in the order they were set"
        );
        assert!(matches!(rx.try_recv(), Ok(DaemonMsg::Size(_))));
        assert!(matches!(rx.try_recv(), Ok(DaemonMsg::Snapshot(_))));
    }

    /// #1074: an agent CLI pushes its kitty keyboard flags once at startup,
    /// and a long session pushes that push out of the ring. A client that
    /// reattached without it sent Escape as a bare `ESC`.
    ///
    /// The stack goes back as it stood at the front of the ring, not as it
    /// ends: the pop and push the ring still holds act on it from there, and
    /// stacking them on the final state would leave the client a level deeper
    /// than the program.
    #[test]
    fn attach_restores_kitty_keyboard_flags_the_ring_has_dropped() {
        let mut st = test_state(true);
        record_output(&mut st, b"\x1b[>1u");
        record_output(&mut st, &vec![b'.'; RING_CAP]);
        record_output(&mut st, b"\x1b[<u\x1b[>1u");

        let (tx, rx) = mpsc::channel();
        attach_subscriber(&mut st, tx);

        assert!(
            matches!(rx.try_recv(), Ok(DaemonMsg::Snapshot(b)) if b == b"\x1b[>1u"),
            "the push the ring lost must be re-sent ahead of it"
        );
        assert!(matches!(rx.try_recv(), Ok(DaemonMsg::Size(_))));
        assert!(matches!(rx.try_recv(), Ok(DaemonMsg::Snapshot(_))));
    }

    #[test]
    fn kitty_keyboard_flags_the_ring_still_holds_are_left_to_it() {
        let mut st = test_state(true);
        record_output(&mut st, b"\x1b[>1u");

        let (tx, rx) = mpsc::channel();
        attach_subscriber(&mut st, tx);

        assert!(
            matches!(rx.try_recv(), Ok(DaemonMsg::Size(_))),
            "nothing goes ahead of a ring that carries the push itself"
        );
    }

    #[test]
    fn a_pane_that_left_the_alternate_screen_restores_no_modes() {
        let mut st = test_state(true);
        record_output(&mut st, b"\x1b[?1049h\x1b[?1002hvim\x1b[?1002l\x1b[?1049l");
        record_output(&mut st, b"$ ");

        let (tx, rx) = mpsc::channel();
        attach_subscriber(&mut st, tx);

        // Straight to the ring: a shell prompt is not owed a mode frame, and
        // sending one would put the pane on a screen it had left.
        assert!(matches!(rx.try_recv(), Ok(DaemonMsg::Size(_))));
        assert!(matches!(rx.try_recv(), Ok(DaemonMsg::Snapshot(_))));
        assert!(rx.try_recv().is_err());
    }

    /// The other side of the same coin, and the common case: reconnect a minute
    /// after opening `vim` and the ring still holds the whole session, prefix
    /// included. Re-sending the prefix then would turn the ring's own `?1049h`
    /// into a no-op, so the shell scrollback the ring holds ahead of it would be
    /// painted into the alternate screen — which keeps no history and is thrown
    /// away when the program exits, leaving the user back on a blank primary
    /// buffer instead of the prompt they left behind.
    #[test]
    fn a_prefix_the_ring_still_carries_is_left_to_the_ring() {
        let mut st = test_state(true);
        record_output(&mut st, b"$ vim notes.md\r\n");
        record_output(&mut st, b"\x1b[?1049h\x1b[?1002h\x1b[?1006hthe file\r\n");

        let (tx, rx) = mpsc::channel();
        attach_subscriber(&mut st, tx);

        assert!(
            matches!(rx.try_recv(), Ok(DaemonMsg::Size(_))),
            "the ring speaks for its own modes; nothing goes ahead of it"
        );
        assert!(matches!(rx.try_recv(), Ok(DaemonMsg::Snapshot(_))));
        assert!(rx.try_recv().is_err());
    }

    /// A mode the cap falls through is a mode the ring cannot set: the front
    /// evicts the rest of the sequence too rather than replay its tail as
    /// text, so the mode has to come from the fold.
    #[test]
    fn a_prefix_the_ring_cut_in_half_is_restored() {
        let mut st = test_state(true);
        record_output(&mut st, b"\x1b[?1049h");
        // Four bytes over the cap, so the cap falls just after the `ESC [ ? 1`
        // the sequence opens with, and the `049h` after it goes as well.
        record_output(&mut st, &vec![b'.'; RING_CAP - 4]);
        assert!(st.ring.flatten().iter().all(|&b| b == b'.'));

        let (tx, rx) = mpsc::channel();
        attach_subscriber(&mut st, tx);
        assert!(
            matches!(rx.try_recv(), Ok(DaemonMsg::Snapshot(b)) if b == b"\x1b[?1049h"),
            "the bytes left in the ring put no client on the alternate screen"
        );
    }

    /// An observer joins mid-session too, and reads the same pane state.
    #[test]
    fn observers_are_told_the_pane_modes_as_well() {
        let mut st = test_state(true);
        record_output(&mut st, b"\x1b[?1049h");
        record_output(&mut st, &vec![b'.'; RING_CAP]);

        let (tx, rx) = mpsc::channel();
        observe_subscriber(&mut st, tx, Arc::new(OutputGate::new()), false);
        assert!(matches!(rx.try_recv(), Ok(DaemonMsg::Snapshot(b)) if b == b"\x1b[?1049h"));
    }

    #[test]
    fn attach_to_a_dead_pane_replays_exited() {
        let mut st = test_state(false);
        st.ring.append(b"final screen");

        let (tx, rx) = mpsc::channel();
        attach_subscriber(&mut st, tx);
        assert!(matches!(rx.try_recv(), Ok(DaemonMsg::Size(_))));
        assert!(matches!(rx.try_recv(), Ok(DaemonMsg::Snapshot(_))));
        assert!(matches!(
            rx.try_recv(),
            Ok(DaemonMsg::Exited { code: None })
        ));
    }

    fn drain(rx: &mpsc::Receiver<DaemonMsg>) -> Vec<DaemonMsg> {
        let mut got = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            got.push(msg);
        }
        got
    }

    /// A controller that watches leases, and an observer: what each hears.
    fn leased_rig() -> (
        PaneState,
        mpsc::Receiver<DaemonMsg>,
        u64,
        mpsc::Receiver<DaemonMsg>,
    ) {
        let mut st = test_state(true);
        let (controller_tx, controller_rx) = mpsc::channel();
        attach_subscriber(&mut st, controller_tx);
        st.lease_watch = true;
        let (observer_tx, observer_rx) = mpsc::channel();
        let phone = observe_subscriber(&mut st, observer_tx, Arc::new(OutputGate::new()), false);
        drain(&controller_rx);
        drain(&observer_rx);
        (st, controller_rx, phone, observer_rx)
    }

    #[test]
    fn a_lease_resizes_for_observers_and_only_names_the_holder_to_the_controller() {
        let (mut st, controller_rx, phone, observer_rx) = leased_rig();

        let pty = lease_take(&mut st, phone, ws(40, 30), "phone".into());
        assert_eq!(pty, Some(ws(40, 30)));
        assert_eq!(st.ring.size(), ws(40, 30), "a replay shows the leased size");
        assert_eq!(
            drain(&observer_rx),
            vec![
                DaemonMsg::Size(ws(40, 30)),
                DaemonMsg::Lease(Some("phone".into()))
            ]
        );
        assert_eq!(
            drain(&controller_rx),
            vec![DaemonMsg::Lease(Some("phone".into()))],
            "the controller keeps its grid: no Size, or it would resize back"
        );
    }

    #[test]
    fn the_desk_resizing_under_a_lease_is_kept_for_later() {
        let (mut st, controller_rx, phone, observer_rx) = leased_rig();
        lease_take(&mut st, phone, ws(40, 30), "phone".into());
        drain(&controller_rx);
        drain(&observer_rx);

        assert_eq!(
            controller_resize(&mut st, ws(120, 40)),
            None,
            "the pty stays put"
        );
        assert_eq!(st.ring.size(), ws(40, 30));
        assert_eq!(drain(&controller_rx), vec![DaemonMsg::Size(ws(120, 40))]);
        assert!(drain(&observer_rx).is_empty());

        // Letting go restores what the desk asked for last, not what it had.
        assert_eq!(lease_release(&mut st, phone), Some(ws(120, 40)));
        assert_eq!(st.ring.size(), ws(120, 40));
        assert_eq!(
            drain(&observer_rx),
            vec![DaemonMsg::Lease(None), DaemonMsg::Size(ws(120, 40))]
        );
        assert_eq!(
            drain(&controller_rx),
            vec![DaemonMsg::Lease(None), DaemonMsg::Size(ws(120, 40))]
        );
        assert!(st.lease.is_none());
    }

    #[test]
    fn taking_back_ends_the_lease_and_restores_the_desk() {
        let (mut st, controller_rx, phone, observer_rx) = leased_rig();
        lease_take(&mut st, phone, ws(40, 30), "phone".into());
        drain(&controller_rx);
        drain(&observer_rx);

        assert_eq!(lease_end(&mut st), Some(ws(80, 24)));
        assert_eq!(st.ring.size(), ws(80, 24));
        assert_eq!(
            drain(&observer_rx),
            vec![DaemonMsg::Lease(None), DaemonMsg::Size(ws(80, 24))]
        );
        assert_eq!(lease_end(&mut st), None, "nothing left to end");
        // The observer that lost it cannot end a lease it no longer holds.
        assert_eq!(lease_release(&mut st, phone), None);
    }

    #[test]
    fn a_second_observer_takes_over_and_the_desk_size_carries() {
        let (mut st, controller_rx, phone, observer_rx) = leased_rig();
        let (tablet_tx, tablet_rx) = mpsc::channel();
        let tablet = observe_subscriber(&mut st, tablet_tx, Arc::new(OutputGate::new()), false);
        drain(&tablet_rx);

        lease_take(&mut st, phone, ws(40, 30), "phone".into());
        lease_take(&mut st, tablet, ws(100, 50), "tablet".into());
        drain(&controller_rx);
        let heard = drain(&observer_rx);
        assert_eq!(heard.last(), Some(&DaemonMsg::Size(ws(100, 50))));
        assert!(
            heard.contains(&DaemonMsg::Lease(None)),
            "the phone is told it lost it"
        );

        assert_eq!(lease_release(&mut st, phone), None);
        assert_eq!(lease_release(&mut st, tablet), Some(ws(80, 24)));
    }

    #[test]
    fn a_controller_that_did_not_ask_hears_no_lease() {
        let (mut st, controller_rx, phone, _observer_rx) = leased_rig();
        st.lease_watch = false;
        lease_take(&mut st, phone, ws(40, 30), "phone".into());
        assert!(drain(&controller_rx).is_empty());
        lease_end(&mut st);
        assert_eq!(drain(&controller_rx), vec![DaemonMsg::Size(ws(80, 24))]);
    }

    #[test]
    fn a_new_controller_must_ask_again() {
        let (mut st, _controller_rx, _phone, _observer_rx) = leased_rig();
        let (tx, _rx) = mpsc::channel();
        attach_subscriber(&mut st, tx);
        assert!(!st.lease_watch);
    }

    #[test]
    fn an_unknown_observer_cannot_take_a_lease() {
        let (mut st, _c, _phone, _o) = leased_rig();
        assert_eq!(lease_take(&mut st, 999, ws(40, 30), "ghost".into()), None);
        assert!(st.lease.is_none());
    }

    #[test]
    fn observe_replays_state_without_displacing_the_controller() {
        let mut st = test_state(true);
        st.ring.append(b"screen");
        st.cwd = Some(PathBuf::from("/work"));

        let (controller_tx, controller_rx) = mpsc::channel();
        let epoch = attach_subscriber(&mut st, controller_tx);
        drain(&controller_rx);

        let (observer_tx, observer_rx) = mpsc::channel();
        let id = observe_subscriber(&mut st, observer_tx, Arc::new(OutputGate::new()), false);
        assert_eq!(
            st.subscriber_epoch, epoch,
            "observing must not bump the controller epoch"
        );
        assert!(st.subscriber.is_some(), "the controller keeps its seat");

        assert!(matches!(observer_rx.try_recv(), Ok(DaemonMsg::Size(_))));
        assert!(matches!(observer_rx.try_recv(), Ok(DaemonMsg::Snapshot(b)) if b == b"screen"));
        assert!(
            matches!(observer_rx.try_recv(), Ok(DaemonMsg::Cwd(p)) if p == PathBuf::from("/work"))
        );
        assert!(
            controller_rx.try_recv().is_err(),
            "an observer joining must be invisible to the controller"
        );

        notify(&mut st, DaemonMsg::Output(b"tick".to_vec()));
        assert!(matches!(controller_rx.try_recv(), Ok(DaemonMsg::Output(b)) if b == b"tick"));
        assert!(matches!(observer_rx.try_recv(), Ok(DaemonMsg::Output(b)) if b == b"tick"));

        st.observers.retain(|obs| obs.id != id);
        notify(&mut st, DaemonMsg::Output(b"tock".to_vec()));
        assert!(matches!(controller_rx.try_recv(), Ok(DaemonMsg::Output(_))));
        assert!(
            observer_rx.try_recv().is_err(),
            "a departed observer hears nothing"
        );
    }

    #[test]
    fn a_new_controller_preempts_the_old_while_observers_survive() {
        let mut st = test_state(true);

        let (first_tx, first_rx) = mpsc::channel();
        let first_epoch = attach_subscriber(&mut st, first_tx);
        drain(&first_rx);

        let (observer_tx, observer_rx) = mpsc::channel();
        observe_subscriber(&mut st, observer_tx, Arc::new(OutputGate::new()), false);
        drain(&observer_rx);

        let (second_tx, second_rx) = mpsc::channel();
        let second_epoch = attach_subscriber(&mut st, second_tx);
        assert!(second_epoch > first_epoch);
        drain(&second_rx);

        notify(&mut st, DaemonMsg::Output(b"live".to_vec()));
        assert!(
            matches!(first_rx.try_recv(), Err(mpsc::TryRecvError::Disconnected)),
            "the preempted controller's channel must be gone, exactly as before"
        );
        assert!(matches!(second_rx.try_recv(), Ok(DaemonMsg::Output(b)) if b == b"live"));
        assert!(
            matches!(observer_rx.try_recv(), Ok(DaemonMsg::Output(b)) if b == b"live"),
            "a controller handover must not evict read-only observers"
        );

        if st.subscriber_epoch == first_epoch {
            st.subscriber = None;
        }
        assert!(
            st.subscriber.is_some(),
            "a stale epoch's detach must not unseat the new controller"
        );
    }

    #[test]
    fn a_gone_observer_is_pruned_on_the_next_broadcast() {
        let mut st = test_state(true);
        let (observer_tx, observer_rx) = mpsc::channel();
        observe_subscriber(&mut st, observer_tx, Arc::new(OutputGate::new()), false);
        drop(observer_rx);

        notify(&mut st, DaemonMsg::Output(b"x".to_vec()));
        assert!(
            st.observers.is_empty(),
            "a dead observer must not accumulate"
        );
    }

    #[test]
    fn a_stalled_observer_is_dropped_at_its_budget_while_the_controller_streams_on() {
        let mut st = test_state(true);
        let (controller_tx, controller_rx) = mpsc::channel();
        attach_subscriber(&mut st, controller_tx);
        drain(&controller_rx);

        let (observer_tx, observer_rx) = mpsc::channel();
        observe_subscriber(&mut st, observer_tx, Arc::new(OutputGate::new()), false);
        drain(&observer_rx);

        let pane_gate = OutputGate::new();
        let chunk = vec![b'x'; 1024 * 1024];
        let sends = (OBSERVER_BUDGET / chunk.len() as i64) as usize + 2;
        for _ in 0..sends {
            fan_out_output(&mut st, &chunk, Vec::new(), &pane_gate);
            pane_gate.sub(chunk.len());
        }

        assert!(
            st.observers.is_empty(),
            "an observer past its budget must be pruned"
        );
        let mut controller_bytes = 0usize;
        while let Ok(DaemonMsg::Output(b)) = controller_rx.try_recv() {
            controller_bytes += b.len();
        }
        assert_eq!(
            controller_bytes,
            sends * chunk.len(),
            "the controller stream must stay complete"
        );
        let mut observer_bytes = 0i64;
        while let Ok(DaemonMsg::Output(b)) = observer_rx.try_recv() {
            observer_bytes += b.len() as i64;
        }
        assert!(
            observer_bytes <= OBSERVER_BUDGET,
            "a stalled observer must never hold more than its budget, held {observer_bytes}"
        );
    }

    /// A phone opening a pane with a long history: the replay is a full ring,
    /// which is the whole observer budget. Once the writer has put it on the
    /// wire, live output must still reach the observer.
    /// The pane keeps printing while a full ring's replay is still going out
    /// to the phone; that output is the observer's too.
    #[test]
    fn an_observer_still_reading_a_full_ring_replay_gets_live_output() {
        let mut st = test_state(true);
        st.ring.append(&vec![b'h'; RING_CAP]);
        let (observer_tx, observer_rx) = mpsc::channel();
        observe_subscriber(&mut st, observer_tx, Arc::new(OutputGate::new()), false);

        fan_out_output(&mut st, b"tick", Vec::new(), &OutputGate::new());
        assert_eq!(st.observers.len(), 1, "the observer is still subscribed");
        assert!(
            observer_rx
                .try_iter()
                .any(|m| matches!(m, DaemonMsg::Output(b) if b == b"tick"))
        );
    }

    /// One dropped at its budget hears why, and then its channel closes, so
    /// its stream ends rather than going quiet for good.
    #[test]
    fn an_observer_dropped_at_its_budget_is_told_and_let_go() {
        let mut st = test_state(true);
        let (observer_tx, observer_rx) = mpsc::channel();
        observe_subscriber(&mut st, observer_tx, Arc::new(OutputGate::new()), false);
        drain(&observer_rx);

        let chunk = vec![b'x'; 1024 * 1024];
        while !st.observers.is_empty() {
            fan_out_output(&mut st, &chunk, Vec::new(), &OutputGate::new());
        }
        let last = observer_rx.try_iter().last();
        assert!(matches!(last, Some(DaemonMsg::Error(m)) if m == OBSERVER_BEHIND));
        assert!(matches!(
            observer_rx.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn an_observer_that_drained_a_full_ring_replay_keeps_getting_output() {
        use std::os::unix::net::UnixStream;
        let mut st = test_state(true);
        st.ring.append(&vec![b'h'; RING_CAP]);
        let (observer_tx, observer_rx) = mpsc::channel();
        let observer_gate = Arc::new(OutputGate::new());
        observe_subscriber(&mut st, observer_tx, observer_gate.clone(), false);

        // The daemon's own writer puts the replay on the wire, as for a phone.
        let (mut client, server) = UnixStream::pair().unwrap();
        let writer =
            crate::daemon::server::spawn_writer(observer_rx, server, observer_gate.clone());
        let mut replayed = 0;
        while replayed < RING_CAP {
            if let DaemonMsg::Snapshot(b) = DaemonMsg::read(&mut client).unwrap() {
                replayed += b.len();
            }
        }
        let paid = std::time::Instant::now() + Duration::from_secs(5);
        while observer_gate.queued_bytes() > 0 && std::time::Instant::now() < paid {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(observer_gate.queued_bytes(), 0, "the replay is paid off");

        let pane_gate = OutputGate::new();
        fan_out_output(&mut st, b"live", Vec::new(), &pane_gate);
        assert_eq!(st.observers.len(), 1, "the observer is still subscribed");
        assert_eq!(
            DaemonMsg::read(&mut client).unwrap(),
            DaemonMsg::Output(b"live".to_vec())
        );
        st.observers.clear();
        writer.join().unwrap();
    }

    /// A controller's gate starts at its replay, so crediting that replay as
    /// it is written brings the gate back to zero rather than below it.
    #[test]
    fn a_controller_gate_is_charged_for_its_replay() {
        let mut st = test_state(true);
        st.ring.append(b"screen");
        let gate = OutputGate::new();
        gate.add(123);
        let (tx, rx) = mpsc::channel();
        attach_subscriber_with_permissions(&mut st, tx, &gate, false, false);
        assert_eq!(gate.queued_bytes(), b"screen".len() as i64);
        while let Ok(msg) = rx.try_recv() {
            gate.sub(gated_len(&msg));
        }
        assert_eq!(gate.queued_bytes(), 0);
    }

    #[test]
    fn a_draining_observer_under_the_cap_stays_subscribed() {
        let mut st = test_state(true);
        let (observer_tx, observer_rx) = mpsc::channel();
        let observer_gate = Arc::new(OutputGate::new());
        observe_subscriber(&mut st, observer_tx, observer_gate.clone(), false);
        drain(&observer_rx);

        let pane_gate = OutputGate::new();
        let chunk = vec![b'y'; 1024 * 1024];
        let sends = (OBSERVER_BUDGET / chunk.len() as i64) as usize * 3;
        let mut got = 0usize;
        for _ in 0..sends {
            fan_out_output(&mut st, &chunk, Vec::new(), &pane_gate);
            pane_gate.sub(chunk.len());
            while let Ok(DaemonMsg::Output(b)) = observer_rx.try_recv() {
                observer_gate.sub(b.len());
                got += b.len();
            }
        }
        assert_eq!(
            st.observers.len(),
            1,
            "an observer that keeps draining must stay subscribed"
        );
        assert_eq!(got, sends * chunk.len(), "and must miss no bytes");
    }

    #[test]
    fn resize_echoes_size_to_the_controller_between_old_and_new_output() {
        let mut st = test_state(true);
        let (controller_tx, controller_rx) = mpsc::channel();
        attach_subscriber(&mut st, controller_tx);
        drain(&controller_rx);

        let pane_gate = OutputGate::new();
        fan_out_output(&mut st, b"old-width bytes", Vec::new(), &pane_gate);
        resize_state(&mut st, ws(120, 30));
        fan_out_output(&mut st, b"new-width bytes", Vec::new(), &pane_gate);

        match controller_rx.try_recv().unwrap() {
            DaemonMsg::Output(b) => assert_eq!(b, b"old-width bytes"),
            other => panic!("expected the pre-resize Output first, got {other:?}"),
        }
        match controller_rx.try_recv().unwrap() {
            DaemonMsg::Size(size) => assert_eq!((size.cols, size.rows), (120, 30)),
            other => panic!("expected the Size echo in stream order, got {other:?}"),
        }
        match controller_rx.try_recv().unwrap() {
            DaemonMsg::Output(b) => assert_eq!(b, b"new-width bytes"),
            other => panic!("expected the post-resize Output last, got {other:?}"),
        }
    }

    #[test]
    fn death_notifies_observers_but_only_controllers_defer_the_reap() {
        let with_observer_only = Arc::new(Mutex::new(test_state(true)));
        let (observer_tx, observer_rx) = mpsc::channel();
        observe_subscriber(
            &mut with_observer_only.lock().unwrap(),
            observer_tx,
            Arc::new(OutputGate::new()),
            false,
        );
        drain(&observer_rx);
        let (dead_tx, dead_rx) = mpsc::channel();
        DeathReporter::new(move || dead_tx.send(()).unwrap())
            .report(&with_observer_only, &AtomicBool::new(false));
        assert!(matches!(
            observer_rx.try_recv(),
            Ok(DaemonMsg::Exited { code: None })
        ));
        assert!(
            dead_rx.try_recv().is_ok(),
            "read-only observers must not keep a dead pane in the registry"
        );

        let with_both = Arc::new(Mutex::new(test_state(true)));
        let (controller_tx, controller_rx) = mpsc::channel();
        let (observer_tx, observer_rx) = mpsc::channel();
        {
            let mut st = with_both.lock().unwrap();
            attach_subscriber(&mut st, controller_tx);
            observe_subscriber(&mut st, observer_tx, Arc::new(OutputGate::new()), false);
        }
        drain(&controller_rx);
        drain(&observer_rx);
        let (dead_tx, dead_rx) = mpsc::channel();
        DeathReporter::new(move || dead_tx.send(()).unwrap())
            .report(&with_both, &AtomicBool::new(false));
        assert!(matches!(
            controller_rx.try_recv(),
            Ok(DaemonMsg::Exited { code: None })
        ));
        assert!(matches!(
            observer_rx.try_recv(),
            Ok(DaemonMsg::Exited { code: None })
        ));
        assert!(
            dead_rx.try_recv().is_err(),
            "an attached death is still the detach path's to reclaim"
        );
    }

    #[test]
    fn agent_state_snapshot_reports_only_panes_with_a_session() {
        use crate::core::cli_agent::{AgentSessionState, AgentStatus, CLIAgent};

        let mut st = test_state(true);
        st.id = 42;
        assert_eq!(agent_state_snapshot(&st), None);

        st.agent = Some(CLIAgent::Claude);
        assert_eq!(
            agent_state_snapshot(&st),
            None,
            "a detected agent without session state is not yet a fact worth listing"
        );

        st.agent_session = Some(AgentSessionState {
            status: AgentStatus::Waiting,
            session_id: Some("sess-1".into()),
            ..Default::default()
        });
        let snap = agent_state_snapshot(&st).expect("a session state is the fact");
        assert_eq!(snap.pane_id, 42);
        assert_eq!(snap.agent, Some(CLIAgent::Claude));
        assert_eq!(snap.state.status, AgentStatus::Waiting);
        assert_eq!(snap.state.session_id.as_deref(), Some("sess-1"));
    }

    /// The foreground probe only ever runs on output, and the prompt a shell
    /// draws after a command is the last output a pane produces until the user
    /// types again. So an `ssh` that exited inside the poll interval used to
    /// leave the pane reporting itself as remote indefinitely: nothing came
    /// along to probe on. A prompt mark now forces the probe (#817).
    #[test]
    fn a_prompt_mark_reprobes_the_foreground_inside_the_poll_interval() {
        /// Hands the reader one chunk per `read`, so two prompt marks arrive as
        /// two passes through the loop a few microseconds apart — well inside
        /// `REMOTE_CONTEXT_POLL_INTERVAL`.
        struct Chunks(std::collections::VecDeque<Vec<u8>>);

        impl Read for Chunks {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                match self.0.pop_front() {
                    Some(chunk) => {
                        buf[..chunk.len()].copy_from_slice(&chunk);
                        Ok(chunk.len())
                    }
                    None => Ok(0),
                }
            }
        }

        let state = Arc::new(Mutex::new(test_state(true)));
        let (sub_tx, sub_rx) = mpsc::channel();
        state.lock().unwrap().subscriber = Some(sub_tx);

        let probes_taken = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let taken = probes_taken.clone();
        let remote = Box::new(move || {
            // First probe: `ssh` holds the pty. Every one after: it is gone.
            (taken.fetch_add(1, Ordering::SeqCst) == 0).then(|| RemoteContext {
                kind: RemoteKind::Ssh,
                argv: vec!["ssh".into(), "box".into()],
                target: "box".into(),
            })
        });

        let handle = DaemonPane::spawn_reader(
            state.clone(),
            Arc::new(AtomicBool::new(false)),
            Arc::new(OutputGate::new()),
            Box::new(Chunks(
                [
                    b"\x1b]133;C;ssh box\x07".to_vec(),
                    b"\x1b]133;D;0\x07".to_vec(),
                ]
                .into_iter()
                .collect(),
            )),
            null_writer(),
            || false,
            ForegroundProbes {
                group: Box::new(|| None),
                remote,
                agent: Box::new(|| None),
                cwd: Box::new(|| None),
            },
            Arc::new(DeathReporter::new(|| {})),
        );
        handle.join().unwrap();

        assert_eq!(
            probes_taken.load(Ordering::SeqCst),
            2,
            "the prompt mark did not force a second probe"
        );
        assert!(
            state.lock().unwrap().remote.is_none(),
            "the pane still reports the ssh session it has already left"
        );
        let reported: Vec<Option<String>> = sub_rx
            .try_iter()
            .filter_map(|msg| match msg {
                DaemonMsg::RemoteContext(ctx) => Some(ctx.map(|c| c.target)),
                _ => None,
            })
            .collect();
        assert_eq!(
            reported,
            vec![Some("box".to_string()), None],
            "the client was never told the pane came home"
        );
    }

    #[test]
    fn reader_eof_with_subscriber_sends_exited_not_on_dead() {
        let state = Arc::new(Mutex::new(test_state(true)));
        let (sub_tx, sub_rx) = mpsc::channel();
        state.lock().unwrap().subscriber = Some(sub_tx);
        let dead = Arc::new(AtomicBool::new(false));
        let dead_flag = dead.clone();

        let handle = DaemonPane::spawn_reader(
            state.clone(),
            Arc::new(AtomicBool::new(false)),
            Arc::new(OutputGate::new()),
            Box::new(std::io::Cursor::new(b"tail".to_vec())),
            null_writer(),
            || false,
            ForegroundProbes {
                group: Box::new(|| None),
                remote: Box::new(|| None),
                agent: Box::new(|| None),
                cwd: Box::new(|| None),
            },
            Arc::new(DeathReporter::new(move || {
                dead_flag.store(true, Ordering::SeqCst)
            })),
        );
        handle.join().unwrap();

        assert!(!state.lock().unwrap().alive);
        assert_eq!(state.lock().unwrap().ring.flatten(), b"tail");
        assert!(matches!(sub_rx.try_recv(), Ok(DaemonMsg::Output(b)) if b == b"tail"));
        assert!(matches!(
            sub_rx.try_recv(),
            Ok(DaemonMsg::Exited { code: None })
        ));
        assert!(
            !dead.load(Ordering::SeqCst),
            "an attached death is the detach path's to reclaim, not on_dead's"
        );
    }

    #[cfg(windows)]
    #[test]
    fn closing_conpty_waits_for_delayed_reader_output_before_exit() {
        /// A master whose destruction opens the simulated ConPTY output pipe.
        /// The production `ConPtyMasterPty` performs the equivalent transition
        /// by calling `ClosePseudoConsole` from its destructor.
        struct SignallingMaster {
            released: Arc<(Mutex<bool>, Condvar)>,
        }

        impl Drop for SignallingMaster {
            fn drop(&mut self) {
                let (lock, ready) = &*self.released;
                *lock.lock().unwrap() = true;
                ready.notify_all();
            }
        }

        impl MasterPty for SignallingMaster {
            fn resize(&self, _size: PtySize) -> anyhow::Result<()> {
                Ok(())
            }

            fn get_size(&self) -> anyhow::Result<PtySize> {
                Ok(PtySize::default())
            }

            fn try_clone_reader(&self) -> anyhow::Result<Box<dyn Read + Send>> {
                Ok(Box::new(std::io::empty()))
            }

            fn take_writer(&self) -> anyhow::Result<Box<dyn Write + Send>> {
                Ok(Box::new(std::io::sink()))
            }
        }

        /// Models a reader that stays delayed well past any plausible grace
        /// period, then receives a final output chunk followed by EOF.
        struct DelayedTailReader {
            released: Arc<(Mutex<bool>, Condvar)>,
            tail: std::io::Cursor<Vec<u8>>,
            delayed: bool,
        }

        impl Read for DelayedTailReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if !self.delayed {
                    let (lock, ready) = &*self.released;
                    let mut released = lock.lock().unwrap();
                    while !*released {
                        released = ready.wait(released).unwrap();
                    }
                    drop(released);
                    std::thread::sleep(Duration::from_millis(800));
                    self.delayed = true;
                }
                self.tail.read(buf)
            }
        }

        let released = Arc::new((Mutex::new(false), Condvar::new()));
        let master: Mutex<Option<Box<dyn MasterPty + Send>>> =
            Mutex::new(Some(Box::new(SignallingMaster {
                released: released.clone(),
            })));
        let state = Arc::new(Mutex::new(test_state(true)));
        let (sub_tx, sub_rx) = mpsc::channel();
        state.lock().unwrap().subscriber = Some(sub_tx);

        let reader = DaemonPane::spawn_reader(
            state,
            Arc::new(AtomicBool::new(false)),
            Arc::new(OutputGate::new()),
            Box::new(DelayedTailReader {
                released,
                tail: std::io::Cursor::new(b"final output".to_vec()),
                delayed: false,
            }),
            null_writer(),
            || false,
            ForegroundProbes {
                group: Box::new(|| None),
                remote: Box::new(|| None),
                agent: Box::new(|| None),
                cwd: Box::new(|| None),
            },
            Arc::new(DeathReporter::new(|| {})),
        );

        close_pty_master(&master);
        assert!(
            sub_rx.recv_timeout(Duration::from_millis(600)).is_err(),
            "closing the master must not publish Exited while the reader is still delayed"
        );
        assert!(matches!(
            sub_rx.recv_timeout(Duration::from_secs(1)),
            Ok(DaemonMsg::Output(bytes)) if bytes == b"final output"
        ));
        assert!(matches!(
            sub_rx.recv_timeout(Duration::from_secs(1)),
            Ok(DaemonMsg::Exited { code: None })
        ));
        assert!(sub_rx.try_recv().is_err(), "no output may follow Exited");
        reader.join().unwrap();
    }

    /// An inert stand-in for the ConPTY master: releasing it is instant, which
    /// is what `ClosePseudoConsole` does once the pipe has no pending bytes.
    #[cfg(windows)]
    struct InertMaster;

    #[cfg(windows)]
    impl MasterPty for InertMaster {
        fn resize(&self, _size: PtySize) -> anyhow::Result<()> {
            Ok(())
        }

        fn get_size(&self) -> anyhow::Result<PtySize> {
            Ok(PtySize::default())
        }

        fn try_clone_reader(&self) -> anyhow::Result<Box<dyn Read + Send>> {
            Ok(Box::new(std::io::empty()))
        }

        fn take_writer(&self) -> anyhow::Result<Box<dyn Write + Send>> {
            Ok(Box::new(std::io::sink()))
        }
    }

    #[cfg(windows)]
    fn exit_drain_fixture() -> (
        Arc<Mutex<Option<Box<dyn MasterPty + Send>>>>,
        Arc<Mutex<PaneState>>,
        Arc<AtomicBool>,
        Arc<DeathReporter>,
        mpsc::Receiver<DaemonMsg>,
    ) {
        let state = Arc::new(Mutex::new(test_state(true)));
        let (sub_tx, sub_rx) = mpsc::channel();
        state.lock().unwrap().subscriber = Some(sub_tx);
        (
            Arc::new(Mutex::new(Some(
                Box::new(InertMaster) as Box<dyn MasterPty + Send>
            ))),
            state,
            Arc::new(AtomicBool::new(false)),
            Arc::new(DeathReporter::new(|| {})),
            sub_rx,
        )
    }

    /// A grandchild that inherited the ConPTY output pipe keeps it open after
    /// the shell is gone, so the reader never sees EOF and can never publish
    /// the exit. The monitor's drain window is the only thing that stops such
    /// a pane from reading as alive forever.
    #[cfg(windows)]
    #[test]
    fn a_pty_that_never_reaches_eof_still_reports_the_exit() {
        struct NeverEofReader;

        impl Read for NeverEofReader {
            fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
                // Long enough to outlast the window below, bounded so the
                // thread cannot outlive the test binary.
                std::thread::sleep(Duration::from_secs(5));
                Ok(0)
            }
        }

        let (master, state, shutting_down, death, sub_rx) = exit_drain_fixture();
        let _reader = DaemonPane::spawn_reader(
            state.clone(),
            shutting_down.clone(),
            Arc::new(OutputGate::new()),
            Box::new(NeverEofReader),
            null_writer(),
            || false,
            ForegroundProbes {
                group: Box::new(|| None),
                remote: Box::new(|| None),
                agent: Box::new(|| None),
                cwd: Box::new(|| None),
            },
            death.clone(),
        );

        drain_then_report(
            master,
            state,
            shutting_down,
            death,
            Duration::from_millis(50),
        );
        assert!(
            matches!(
                sub_rx.recv_timeout(Duration::from_secs(1)),
                Ok(DaemonMsg::Exited { code: None })
            ),
            "the monitor must report the exit once its drain window elapses"
        );
    }

    /// The ordinary case: EOF arrives, the reader reports, and the monitor
    /// neither waits out its window nor publishes a second `Exited`.
    #[cfg(windows)]
    #[test]
    fn the_exit_monitor_defers_to_the_reader_that_saw_eof() {
        let (master, state, shutting_down, death, sub_rx) = exit_drain_fixture();
        let reader = DaemonPane::spawn_reader(
            state.clone(),
            shutting_down.clone(),
            Arc::new(OutputGate::new()),
            Box::new(std::io::empty()),
            null_writer(),
            || false,
            ForegroundProbes {
                group: Box::new(|| None),
                remote: Box::new(|| None),
                agent: Box::new(|| None),
                cwd: Box::new(|| None),
            },
            death.clone(),
        );

        let started = std::time::Instant::now();
        drain_then_report(master, state, shutting_down, death, Duration::from_secs(30));
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the monitor must stop waiting as soon as the reader has reported"
        );
        assert!(matches!(
            sub_rx.recv_timeout(Duration::from_secs(1)),
            Ok(DaemonMsg::Exited { code: None })
        ));
        assert!(
            sub_rx.try_recv().is_err(),
            "the idempotent reporter must not publish a second Exited"
        );
        reader.join().unwrap();
    }

    /// Issue #213 end-to-end at the reader: a chunk carrying text plus a
    /// kitty graphics query and a transmit-and-display must (1) keep only the
    /// text in the replay ring and the `Output` frame, (2) write the `a=q` reply
    /// back to the PTY writer, and (3) forward the image out-of-band as an
    /// `Image` frame the client can decode.
    #[test]
    fn reader_strips_graphics_and_forwards_them_out_of_band() {
        use crate::core::kitty_graphics::Image;
        use base64::Engine as _;

        let state = Arc::new(Mutex::new(test_state(true)));
        let (sub_tx, sub_rx) = mpsc::channel();
        state.lock().unwrap().subscriber = Some(sub_tx);

        // A writer we can read back, to prove the query reply reached the PTY.
        #[derive(Clone)]
        struct SharedBuf(Arc<Mutex<Vec<u8>>>);
        impl Write for SharedBuf {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let sink = Arc::new(Mutex::new(Vec::new()));
        let writer: Arc<Mutex<Box<dyn Write + Send>>> =
            Arc::new(Mutex::new(Box::new(SharedBuf(sink.clone()))));

        // One 1x1 opaque-red RGBA pixel, transmitted-and-displayed inline.
        let pixel = [0xffu8, 0x00, 0x00, 0xff];
        let b64 = base64::engine::general_purpose::STANDARD.encode(pixel);
        let stream = format!(
            "before\x1b_Gi=1,a=q,t=d,f=32,s=1,v=1;AAAA\x1b\\\
             mid\x1b_Ga=T,f=32,t=d,s=1,v=1,i=1;{b64}\x1b\\after"
        );

        let handle = DaemonPane::spawn_reader(
            state.clone(),
            Arc::new(AtomicBool::new(false)),
            Arc::new(OutputGate::new()),
            Box::new(std::io::Cursor::new(stream.into_bytes())),
            writer,
            || false,
            ForegroundProbes {
                group: Box::new(|| None),
                remote: Box::new(|| None),
                agent: Box::new(|| None),
                cwd: Box::new(|| None),
            },
            Arc::new(DeathReporter::new(|| {})),
        );
        handle.join().unwrap();

        // (1) The ring holds the text, none of the graphics bytes.
        assert_eq!(state.lock().unwrap().ring.flatten(), b"beforemidafter");
        // (2) The query reply went to the PTY writer.
        assert_eq!(sink.lock().unwrap().as_slice(), b"\x1b_Gi=1;OK\x1b\\");
        // (3) The subscriber sees the passthrough and the image *in stream order*:
        // the text before the image, then the image at its cursor cell, then the
        // text after it. The `a=q` reply splits "before" from "mid" into two
        // Output frames; the image sits between "mid" and "after".
        assert!(matches!(sub_rx.try_recv(), Ok(DaemonMsg::Output(b)) if b == b"before"));
        assert!(matches!(sub_rx.try_recv(), Ok(DaemonMsg::Output(b)) if b == b"mid"));
        match sub_rx.try_recv() {
            Ok(DaemonMsg::Image(frame)) => {
                let img = Image::decode_frame(&frame).expect("decodable image frame");
                assert_eq!(img.id, 1);
                assert_eq!((img.width, img.height), (1, 1));
                assert_eq!(img.to_rgba8().unwrap(), pixel);
            }
            other => panic!("expected Image frame, got {other:?}"),
        }
        assert!(matches!(sub_rx.try_recv(), Ok(DaemonMsg::Output(b)) if b == b"after"));
    }

    /// A window that reopens onto a native ssh pane it outlived attaches by
    /// pane id: it never sees the profile that dialled the host, so it sends
    /// `allow_remote_clipboard_write: false` because that is all it has. The
    /// spec's answer has to survive that, or the permission the user granted
    /// is revoked on the first re-attach and every later copy comes back
    /// `EPERM` with the switch still showing "on".
    #[test]
    fn a_spec_granted_clipboard_permission_survives_a_re_attach() {
        let mut st = test_state(true);
        st.clipboard_write_from_spec = Some(true);
        let (tx, _rx) = mpsc::channel();
        attach_subscriber_with_permissions(&mut st, tx, &OutputGate::new(), false, false);
        assert!(st.allow_remote_clipboard_write);

        // And a profile that says no is not something an attaching client can
        // talk its way past either.
        let mut st = test_state(true);
        st.clipboard_write_from_spec = Some(false);
        let (tx, _rx) = mpsc::channel();
        attach_subscriber_with_permissions(&mut st, tx, &OutputGate::new(), true, false);
        assert!(!st.allow_remote_clipboard_write);

        // A pane with no spec of its own — everything on a remote
        // `tty7-server` — is exactly as permitted as its controller says.
        let mut st = test_state(true);
        let (tx, _rx) = mpsc::channel();
        attach_subscriber_with_permissions(&mut st, tx, &OutputGate::new(), true, false);
        assert!(st.allow_remote_clipboard_write);
        let (tx, _rx) = mpsc::channel();
        attach_subscriber_with_permissions(&mut st, tx, &OutputGate::new(), false, false);
        assert!(!st.allow_remote_clipboard_write);
    }

    #[test]
    fn reader_strips_allowed_clipboard_images_and_only_notifies_the_controller() {
        use base64::Engine as _;

        let state = Arc::new(Mutex::new(test_state(true)));
        let (controller_tx, controller_rx) = mpsc::channel();
        let (observer_tx, observer_rx) = mpsc::channel();
        {
            let mut st = state.lock().unwrap();
            attach_subscriber_with_permissions(
                &mut st,
                controller_tx,
                &OutputGate::new(),
                true,
                false,
            );
            observe_subscriber(&mut st, observer_tx, Arc::new(OutputGate::new()), false);
        }
        drain(&controller_rx);
        drain(&observer_rx);

        let mime = base64::engine::general_purpose::STANDARD.encode("image/png");
        let data = base64::engine::general_purpose::STANDARD.encode(b"png-data");
        let stream = format!(
            "before\x1b]5522;type=write:id=req-1\x1b\\\
             \x1b]5522;type=wdata:mime={mime};{data}\x1b\\\
             \x1b]5522;type=wdata\x1b\\after"
        );
        DaemonPane::spawn_reader(
            state.clone(),
            Arc::new(AtomicBool::new(false)),
            Arc::new(OutputGate::new()),
            Box::new(std::io::Cursor::new(stream.into_bytes())),
            null_writer(),
            || false,
            ForegroundProbes {
                group: Box::new(|| None),
                remote: Box::new(|| None),
                agent: Box::new(|| None),
                cwd: Box::new(|| None),
            },
            Arc::new(DeathReporter::new(|| {})),
        )
        .join()
        .unwrap();

        assert_eq!(state.lock().unwrap().ring.flatten(), b"beforeafter");
        assert!(matches!(
            controller_rx.try_recv(),
            Ok(DaemonMsg::Output(bytes)) if bytes == b"before"
        ));
        let frame = match controller_rx.try_recv().unwrap() {
            DaemonMsg::ClipboardWrite(frame) => frame,
            other => panic!("expected ClipboardWrite, got {other:?}"),
        };
        let write = crate::core::clipboard::ClipboardWrite::decode_frame(frame).unwrap();
        assert_eq!(write.mime, "image/png");
        assert_eq!(write.data, b"png-data");
        assert_eq!(write.id.as_deref(), Some("req-1"));
        assert!(matches!(
            controller_rx.try_recv(),
            Ok(DaemonMsg::Output(bytes)) if bytes == b"after"
        ));

        assert!(matches!(
            observer_rx.try_recv(),
            Ok(DaemonMsg::Output(bytes)) if bytes == b"before"
        ));
        assert!(matches!(
            observer_rx.try_recv(),
            Ok(DaemonMsg::Output(bytes)) if bytes == b"after"
        ));
        assert!(
            !observer_rx
                .try_iter()
                .any(|msg| matches!(msg, DaemonMsg::ClipboardWrite(_))),
            "an observer must never receive a clipboard side effect"
        );
    }

    #[test]
    fn reader_rejects_clipboard_images_when_permission_is_off() {
        use base64::Engine as _;

        let state = Arc::new(Mutex::new(test_state(true)));
        let (controller_tx, controller_rx) = mpsc::channel();
        attach_subscriber(&mut state.lock().unwrap(), controller_tx);
        drain(&controller_rx);

        #[derive(Clone)]
        struct SharedBuf(Arc<Mutex<Vec<u8>>>);
        impl Write for SharedBuf {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let sink = Arc::new(Mutex::new(Vec::new()));
        let writer: Arc<Mutex<Box<dyn Write + Send>>> =
            Arc::new(Mutex::new(Box::new(SharedBuf(sink.clone()))));
        let mime = base64::engine::general_purpose::STANDARD.encode("image/png");
        let data = base64::engine::general_purpose::STANDARD.encode(b"png-data");
        let stream = format!(
            "\x1b]5522;type=write:id=nope\x1b\\\
             \x1b]5522;type=wdata:mime={mime};{data}\x1b\\\
             \x1b]5522;type=wdata\x1b\\"
        );
        DaemonPane::spawn_reader(
            state.clone(),
            Arc::new(AtomicBool::new(false)),
            Arc::new(OutputGate::new()),
            Box::new(std::io::Cursor::new(stream.into_bytes())),
            writer,
            || false,
            ForegroundProbes {
                group: Box::new(|| None),
                remote: Box::new(|| None),
                agent: Box::new(|| None),
                cwd: Box::new(|| None),
            },
            Arc::new(DeathReporter::new(|| {})),
        )
        .join()
        .unwrap();

        assert!(state.lock().unwrap().ring.flatten().is_empty());
        assert!(
            !controller_rx
                .try_iter()
                .any(|msg| matches!(msg, DaemonMsg::ClipboardWrite(_)))
        );
        assert_eq!(
            *sink.lock().unwrap(),
            crate::core::clipboard::response(Some("nope"), "EPERM")
        );
    }

    /// A kitty delete (`a=d`) is lifted out and forwarded as a `DeleteImage`
    /// selector, leaving the surrounding text intact in the ring.
    #[test]
    fn reader_forwards_graphics_placements() {
        use crate::core::kitty_graphics::Placement;

        let state = Arc::new(Mutex::new(test_state(true)));
        let (sub_tx, sub_rx) = mpsc::channel();
        state.lock().unwrap().subscriber = Some(sub_tx);

        let handle = DaemonPane::spawn_reader(
            state.clone(),
            Arc::new(AtomicBool::new(false)),
            Arc::new(OutputGate::new()),
            Box::new(std::io::Cursor::new(
                b"x\x1b_Ga=p,i=7,c=4,r=2,y=128,h=192\x1b\\y".to_vec(),
            )),
            null_writer(),
            || false,
            ForegroundProbes {
                group: Box::new(|| None),
                remote: Box::new(|| None),
                agent: Box::new(|| None),
                cwd: Box::new(|| None),
            },
            Arc::new(DeathReporter::new(|| {})),
        );
        handle.join().unwrap();

        assert_eq!(state.lock().unwrap().ring.flatten(), b"xy");
        // In stream order, like a delete: the text before the placement, the
        // placement, then the text after it. A sender that re-places on every
        // repaint interleaves them exactly this way.
        assert!(matches!(sub_rx.try_recv(), Ok(DaemonMsg::Output(b)) if b == b"x"));
        match sub_rx.try_recv() {
            Ok(DaemonMsg::PlaceImage(frame)) => {
                let p = Placement::decode_frame(&frame).expect("decodable placement frame");
                assert_eq!((p.id, p.cols, p.rows), (7, 4, 2));
                assert_eq!((p.src_y, p.src_h), (128, 192));
            }
            other => panic!("expected PlaceImage, got {other:?}"),
        }
        assert!(matches!(sub_rx.try_recv(), Ok(DaemonMsg::Output(b)) if b == b"y"));
    }

    #[test]
    fn reader_forwards_graphics_deletes() {
        let state = Arc::new(Mutex::new(test_state(true)));
        let (sub_tx, sub_rx) = mpsc::channel();
        state.lock().unwrap().subscriber = Some(sub_tx);

        let handle = DaemonPane::spawn_reader(
            state.clone(),
            Arc::new(AtomicBool::new(false)),
            Arc::new(OutputGate::new()),
            Box::new(std::io::Cursor::new(b"x\x1b_Ga=d,d=A\x1b\\y".to_vec())),
            null_writer(),
            || false,
            ForegroundProbes {
                group: Box::new(|| None),
                remote: Box::new(|| None),
                agent: Box::new(|| None),
                cwd: Box::new(|| None),
            },
            Arc::new(DeathReporter::new(|| {})),
        );
        handle.join().unwrap();

        assert_eq!(state.lock().unwrap().ring.flatten(), b"xy");
        // In stream order: text before the delete, the delete, then text after.
        assert!(matches!(sub_rx.try_recv(), Ok(DaemonMsg::Output(b)) if b == b"x"));
        match sub_rx.try_recv() {
            Ok(DaemonMsg::DeleteImage(sel)) => {
                let d = ImageDelete::decode(&sel).unwrap();
                assert_eq!(d.target, b'A');
            }
            other => panic!("expected DeleteImage, got {other:?}"),
        }
        assert!(matches!(sub_rx.try_recv(), Ok(DaemonMsg::Output(b)) if b == b"y"));
    }

    #[test]
    fn push_image_frame_drops_over_max_frame() {
        let mut frames = Vec::new();
        // At the limit: queued.
        push_image_frame(&mut frames, vec![0u8; MAX_FRAME]);
        // Over the limit: dropped, so the writer's fatal `write_frame` error
        // (which would disconnect the client) is never reached.
        push_image_frame(&mut frames, vec![0u8; MAX_FRAME + 1]);
        assert_eq!(frames.len(), 1, "only the in-budget frame is queued");
        assert!(matches!(&frames[0], GraphicsFrame::Image(f) if f.len() == MAX_FRAME));
    }

    #[test]
    fn reader_poll_applies_the_probed_cwd() {
        let state = Arc::new(Mutex::new(test_state(true)));
        let (sub_tx, sub_rx) = mpsc::channel();
        {
            let mut st = state.lock().unwrap();
            st.cwd = Some(PathBuf::from("/Users/alice"));
            st.subscriber = Some(sub_tx);
        }

        let handle = DaemonPane::spawn_reader(
            state.clone(),
            Arc::new(AtomicBool::new(false)),
            Arc::new(OutputGate::new()),
            Box::new(std::io::Cursor::new(b"alice@host ~ % ".to_vec())),
            null_writer(),
            || false,
            ForegroundProbes {
                group: Box::new(|| None),
                remote: Box::new(|| None),
                agent: Box::new(|| None),
                cwd: Box::new(|| Some(PathBuf::from("/Users/alice/dev/tty7"))),
            },
            Arc::new(DeathReporter::new(|| {})),
        );
        handle.join().unwrap();

        assert_eq!(
            state.lock().unwrap().cwd.as_deref(),
            Some(Path::new("/Users/alice/dev/tty7"))
        );
        assert!(matches!(sub_rx.try_recv(), Ok(DaemonMsg::Output(_))));
        assert!(
            matches!(sub_rx.try_recv(), Ok(DaemonMsg::Cwd(p)) if p == PathBuf::from("/Users/alice/dev/tty7"))
        );
    }

    #[test]
    fn reader_eof_without_subscriber_fires_on_dead() {
        let state = Arc::new(Mutex::new(test_state(true)));
        let (dead_tx, dead_rx) = mpsc::channel();

        let handle = DaemonPane::spawn_reader(
            state.clone(),
            Arc::new(AtomicBool::new(false)),
            Arc::new(OutputGate::new()),
            Box::new(std::io::Cursor::new(Vec::new())),
            null_writer(),
            || false,
            ForegroundProbes {
                group: Box::new(|| None),
                remote: Box::new(|| None),
                agent: Box::new(|| None),
                cwd: Box::new(|| None),
            },
            Arc::new(DeathReporter::new(move || dead_tx.send(()).unwrap())),
        );
        handle.join().unwrap();

        assert!(!state.lock().unwrap().alive);
        assert!(dead_rx.try_recv().is_ok(), "unattached death → on_dead");
    }

    #[test]
    fn reader_eof_during_shutdown_is_silent() {
        let state = Arc::new(Mutex::new(test_state(true)));
        let dead = Arc::new(AtomicBool::new(false));
        let dead_flag = dead.clone();

        let handle = DaemonPane::spawn_reader(
            state.clone(),
            Arc::new(AtomicBool::new(true)),
            Arc::new(OutputGate::new()),
            Box::new(std::io::Cursor::new(Vec::new())),
            null_writer(),
            || false,
            ForegroundProbes {
                group: Box::new(|| None),
                remote: Box::new(|| None),
                agent: Box::new(|| None),
                cwd: Box::new(|| None),
            },
            Arc::new(DeathReporter::new(move || {
                dead_flag.store(true, Ordering::SeqCst)
            })),
        );
        handle.join().unwrap();

        assert!(!state.lock().unwrap().alive);
        assert!(!dead.load(Ordering::SeqCst));
    }

    #[test]
    fn death_reporter_notifies_once_across_racing_callers() {
        let state = Arc::new(Mutex::new(test_state(true)));
        let (sub_tx, sub_rx) = mpsc::channel();
        state.lock().unwrap().subscriber = Some(sub_tx);
        let shutting_down = AtomicBool::new(false);
        let calls = Arc::new(AtomicBool::new(false));
        let calls_flag = calls.clone();
        let death = DeathReporter::new(move || calls_flag.store(true, Ordering::SeqCst));

        death.report(&state, &shutting_down);
        death.report(&state, &shutting_down);

        assert!(!state.lock().unwrap().alive);
        assert!(matches!(
            sub_rx.try_recv(),
            Ok(DaemonMsg::Exited { code: None })
        ));
        assert!(
            sub_rx.try_recv().is_err(),
            "a second report must not re-notify"
        );
    }

    #[test]
    fn death_reporter_fires_on_dead_at_most_once() {
        let state = Arc::new(Mutex::new(test_state(true)));
        let shutting_down = AtomicBool::new(false);
        let (dead_tx, dead_rx) = mpsc::channel();
        let death = DeathReporter::new(move || dead_tx.send(()).unwrap());

        death.report(&state, &shutting_down);
        death.report(&state, &shutting_down);

        assert!(dead_rx.try_recv().is_ok(), "unattached death → on_dead");
        assert!(dead_rx.try_recv().is_err(), "on_dead must fire only once");
    }

    #[test]
    fn pane_environment_advertises_the_terminal_under_the_standard_names() {
        let env: std::collections::HashMap<_, _> = pane_environment(
            &std::collections::HashMap::new(),
            false,
            7,
            Some("ws-main"),
            "/bin/zsh",
        )
        .into_iter()
        .collect();
        let version = env!("CARGO_PKG_VERSION");

        assert_eq!(env.get("TERM_PROGRAM").map(String::as_str), Some("tty7"));
        assert_eq!(env.get("FORCE_HYPERLINK").map(String::as_str), Some("1"));
        // Pi picks its renderer from a TERM_PROGRAM allowlist, and tty7 is not on
        // it. These are its documented overrides, and both answers are true of
        // this pane — the alternative, naming ourselves `kitty`, would be a lie
        // told to get past a string compare.
        assert_eq!(env.get("PI_HYPERLINKS").map(String::as_str), Some("1"));
        assert_eq!(
            env.get("PI_IMAGE_PROTOCOL").map(String::as_str),
            Some("kitty")
        );
        assert_eq!(
            env.get("TERM_PROGRAM_VERSION").map(String::as_str),
            Some(version)
        );
        assert_eq!(
            env.get(crate::core::agent_hooks::TTY7_ENV_MARKER)
                .map(String::as_str),
            Some(version)
        );
        assert_eq!(
            env.get("TERM").map(String::as_str),
            Some("xterm-256color"),
            "terminfo name is what the pane's decoder actually implements"
        );
    }

    #[test]
    fn pane_environment_hands_the_shell_its_own_address() {
        let env: std::collections::HashMap<_, _> = pane_environment(
            &std::collections::HashMap::new(),
            false,
            42,
            Some("ws-main"),
            "/bin/zsh",
        )
        .into_iter()
        .collect();

        assert_eq!(
            env.get(TTY7_PANE_ENV).map(String::as_str),
            Some("42"),
            "a CLI inside the pane needs its own pane id for address-free verbs"
        );
        assert_eq!(
            env.get(TTY7_WS_ENV).map(String::as_str),
            Some("ws-main"),
            "the workspace the spawn was filed under rides into the shell"
        );
        match config_dir_env() {
            Some(dir) => assert_eq!(
                env.get(TTY7_CONFIG_DIR_ENV),
                Some(&dir),
                "the shell is told which config dir this server runs on, so a CLI \
                 there resolves both endpoints the same way the server opened them"
            ),
            None => assert!(
                !env.contains_key(TTY7_CONFIG_DIR_ENV),
                "no resolvable config dir must not inject an empty TTY7_CONFIG_DIR"
            ),
        }

        let unfiled: std::collections::HashMap<_, _> = pane_environment(
            &std::collections::HashMap::new(),
            false,
            42,
            None,
            "/bin/zsh",
        )
        .into_iter()
        .collect();
        assert!(
            !unfiled.contains_key(TTY7_WS_ENV),
            "a pane outside any workspace must not claim one"
        );
    }

    #[cfg(unix)]
    #[test]
    fn pane_environment_names_the_shell_the_pane_actually_runs() {
        // The reported bug: a pane running fish still advertised the passwd
        // login shell, so tmux, `sudo -s` and agents inside it all picked zsh.
        let env: std::collections::HashMap<_, _> = pane_environment(
            &std::collections::HashMap::new(),
            false,
            1,
            None,
            "/opt/homebrew/bin/fish",
        )
        .into_iter()
        .collect();

        assert_eq!(
            env.get(SHELL_ENV).map(String::as_str),
            Some("/opt/homebrew/bin/fish"),
            "$SHELL must name the shell the pane is actually running"
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_unconfigured_pane_still_announces_the_shell_it_runs() {
        // No configured shell means the pane runs the login shell, and naming
        // it is both harmless and correct: it is what the pane is running.
        let cmd = build_shell_command(None, &Some(PathBuf::from("/tmp")), 1, None)
            .expect("build default shell command")
            .0;
        let shell = cmd
            .get_env(SHELL_ENV)
            .and_then(|v| v.to_str())
            .map(str::to_string)
            .expect("the default shell resolves to an absolute path");

        assert!(
            shell.starts_with('/'),
            "$SHELL must be an absolute path, got {shell}"
        );
        assert_eq!(
            shell,
            default_shell_name(&CommandBuilder::new_default_prog()),
            "an unconfigured pane announces the very shell it was about to run"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_configured_shell_variable_outranks_the_shell_tty7_launched() {
        // Same precedence contract as TERM_PROGRAM: tty7 describes the pane,
        // the user's own `env` block gets the last word.
        let configured = [("SHELL".to_string(), "/bin/ksh".to_string())]
            .into_iter()
            .collect();

        let applied: std::collections::HashMap<_, _> =
            pane_environment(&configured, false, 1, None, "/opt/homebrew/bin/fish")
                .into_iter()
                .collect();

        assert_eq!(applied.get(SHELL_ENV).map(String::as_str), Some("/bin/ksh"));
    }

    #[cfg(windows)]
    #[test]
    fn windows_panes_are_left_without_a_shell_variable() {
        let applied = pane_environment(
            &std::collections::HashMap::new(),
            false,
            1,
            None,
            r"C:\Program Files\PowerShell\7\pwsh.exe",
        );

        assert!(
            !applied
                .iter()
                .any(|(key, _)| key.eq_ignore_ascii_case(SHELL_ENV)),
            "$SHELL is a POSIX contract: the MSYS, Cygwin and WSL tools that \
             read it on Windows want a POSIX path, and a Windows one would \
             point them at a shell they cannot exec"
        );
    }

    #[test]
    fn shell_env_path_only_ever_answers_an_absolute_path() {
        let never = |_: &str| false;
        let path = || Some("/usr/local/bin:/usr/bin:relative/bin".to_string());

        assert_eq!(
            shell_env_path("/opt/homebrew/bin/fish", path, never).as_deref(),
            Some("/opt/homebrew/bin/fish"),
            "an absolute program is already the answer, PATH untouched"
        );
        assert_eq!(
            shell_env_path("fish", path, |c| c == "/usr/local/bin/fish").as_deref(),
            Some("/usr/local/bin/fish"),
            "a bare command must be resolved the way exec would resolve it"
        );
        assert_eq!(
            shell_env_path("fish", path, never),
            None,
            "an unresolvable bare command must leave $SHELL alone rather than \
             hand a consumer a name it may resolve differently"
        );
        assert_eq!(
            shell_env_path("./fish", path, |_| true),
            None,
            "a cwd-relative program is meaningless to a process with another cwd"
        );
        assert_eq!(shell_env_path("  ", path, |_| true), None);
        assert_eq!(
            shell_env_path("fish", || None, |_| true),
            None,
            "no PATH to search means nothing to promise"
        );
    }

    #[test]
    fn the_shell_we_announce_is_the_argv_we_are_about_to_exec() {
        let mut configured = CommandBuilder::new("/opt/homebrew/bin/fish");
        configured.args(["-l"]);
        assert_eq!(
            launched_shell_program(&configured, "/bin/zsh"),
            "/opt/homebrew/bin/fish",
            "a builder with an argv has already overruled whatever tty7 resolved"
        );

        assert_eq!(
            launched_shell_program(&CommandBuilder::new_default_prog(), "/bin/zsh"),
            "/bin/zsh",
            "an untouched default prog is exactly what resolved_program describes"
        );
    }

    #[test]
    fn shell_env_path_ignores_relative_path_entries() {
        // A relative PATH entry resolves against the *pane's* cwd, which is not
        // ours, so it can never yield the absolute path $SHELL must hold.
        assert_eq!(
            shell_env_path("fish", || Some("bin:.".to_string()), |_| true),
            None
        );
    }

    #[test]
    fn pane_environment_lets_configured_env_override_identity_but_not_capability() {
        let configured = [
            ("TERM_PROGRAM", "iTerm.app"),
            ("TERM_PROGRAM_VERSION", "3.5.0"),
            ("TERM", "dumb"),
            ("COLORTERM", ""),
            ("EDITOR", "hx"),
        ]
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect();

        let applied: std::collections::HashMap<_, _> =
            pane_environment(&configured, false, 1, None, "/bin/zsh")
                .into_iter()
                .collect();

        assert_eq!(
            applied.get("TERM_PROGRAM").map(String::as_str),
            Some("iTerm.app")
        );
        assert_eq!(
            applied.get("TERM_PROGRAM_VERSION").map(String::as_str),
            Some("3.5.0")
        );
        assert_eq!(applied.get("EDITOR").map(String::as_str), Some("hx"));
        assert_eq!(
            applied.get("TERM").map(String::as_str),
            Some("xterm-256color")
        );
        assert_eq!(
            applied.get("COLORTERM").map(String::as_str),
            Some("truecolor")
        );
    }

    #[cfg(windows)]
    #[test]
    fn pane_environment_advertises_light_and_dark_backgrounds() {
        let empty = std::collections::HashMap::new();
        let light: std::collections::HashMap<_, _> =
            pane_environment(&empty, false, 1, None, "pwsh.exe")
                .into_iter()
                .collect();
        let dark: std::collections::HashMap<_, _> =
            pane_environment(&empty, true, 1, None, "pwsh.exe")
                .into_iter()
                .collect();

        assert_eq!(light.get("COLORFGBG").map(String::as_str), Some("0;15"));
        assert_eq!(dark.get("COLORFGBG").map(String::as_str), Some("15;0"));
    }

    #[cfg(windows)]
    #[test]
    fn configured_colorfgbg_wins_case_insensitively() {
        let configured = [("ColorFgBg".to_string(), "3;4".to_string())]
            .into_iter()
            .collect();
        let applied = pane_environment(&configured, false, 1, None, "pwsh.exe");

        assert!(!applied.iter().any(|(key, _)| key == "COLORFGBG"));
        assert!(
            applied
                .iter()
                .any(|(key, value)| key == "ColorFgBg" && value == "3;4")
        );
    }

    #[cfg(windows)]
    #[test]
    fn pane_environment_capability_keys_cannot_be_overridden_by_recasing() {
        let configured = [("Term", "dumb"), ("ColorTerm", ""), ("term_program", "x")]
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();

        let applied = pane_environment(&configured, false, 1, None, "pwsh.exe");

        assert!(
            !applied.iter().any(|(k, _)| k == "Term" || k == "ColorTerm"),
            "a recased capability key must be filtered out, or it would land \
             in the same case-folded slot and win by coming later"
        );
        let get = |key: &str| {
            applied
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(get("TERM"), Some("xterm-256color"));
        assert_eq!(get("COLORTERM"), Some("truecolor"));
        assert_eq!(get("term_program"), Some("x"));
    }

    #[test]
    fn locale_fallback_respects_inherited_and_configured_environments() {
        let environment = |pairs: &[(&str, &str)]| {
            pairs
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect::<std::collections::HashMap<_, _>>()
        };
        let fallback_is_needed = |extra: &[(&str, &str)], parent: &[(&str, &str)]| {
            let extra = environment(extra);
            let parent = environment(parent);
            locale_fallback_is_needed(&extra, |key| parent.get(key).cloned())
        };

        assert!(fallback_is_needed(&[], &[]));
        assert!(fallback_is_needed(&[], &[("LANG", "")]));
        assert!(!fallback_is_needed(&[], &[("LANG", "en_US.UTF-8")]));
        assert!(!fallback_is_needed(&[], &[("LC_ALL", "C")]));
        assert!(!fallback_is_needed(&[("LC_CTYPE", "UTF-8")], &[]));
        assert!(!fallback_is_needed(&[("LC_CTYPE", "")], &[]));
        assert!(!fallback_is_needed(
            &[("LANG", "")],
            &[("LANG", "en_US.UTF-8")]
        ));
    }

    #[test]
    fn locale_fallback_sets_a_variable_that_backs_every_category() {
        let injected =
            std::iter::once((LOCALE_FALLBACK_KEY.to_string(), "en_US.UTF-8".to_string()))
                .collect::<std::collections::HashMap<_, _>>();

        // Whatever we inject has to satisfy the check that gated it, or every
        // pane would keep re-deriving a fallback that is already in place.
        assert!(!locale_fallback_is_needed(&injected, |_| None));

        // And it has to back every category, not just character handling — see
        // LOCALE_FALLBACK_KEY. LC_CTYPE here would leave a shell warning about
        // LC_COLLATE and friends on every launch.
        assert_eq!(LOCALE_FALLBACK_KEY, "LANG");
    }

    #[test]
    fn posix_locale_stem_drops_script_and_keyword_subtags() {
        let stem = |id: &str| posix_locale_stem(id);

        assert_eq!(stem("en_US").as_deref(), Some("en_US"));
        assert_eq!(stem("en-US").as_deref(), Some("en_US"));
        assert_eq!(stem("zh_Hans_CN").as_deref(), Some("zh_CN"));
        assert_eq!(
            stem("zh_Hans_CN@calendar=gregorian").as_deref(),
            Some("zh_CN")
        );
        assert_eq!(stem("es_419").as_deref(), Some("es_419"));
        assert_eq!(stem("EN_us").as_deref(), Some("en_US"));

        assert_eq!(stem("zh"), None);
        assert_eq!(stem("zh_Hans"), None);
        assert_eq!(stem(""), None);
        assert_eq!(stem("@calendar=gregorian"), None);
    }

    #[test]
    fn character_locale_only_returns_installed_locales() {
        let installed = |names: &'static [&'static str]| move |n: &str| names.contains(&n);

        assert_eq!(
            character_locale(Some("zh_Hans_CN"), installed(&["zh_CN.UTF-8", "C.UTF-8"])),
            Some("zh_CN.UTF-8".to_string())
        );
        assert_eq!(
            character_locale(Some("en_CN"), installed(&["C.UTF-8", "en_US.UTF-8"])),
            Some("C.UTF-8".to_string())
        );
        assert_eq!(
            character_locale(Some("en_CN"), installed(&["en_US.UTF-8"])),
            Some("en_US.UTF-8".to_string())
        );
        assert_eq!(
            character_locale(None, installed(&["C.UTF-8", "en_US.UTF-8"])),
            Some("C.UTF-8".to_string())
        );
        assert_eq!(character_locale(Some("zh_Hans_CN"), installed(&[])), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn derived_character_locale_is_installed_on_this_machine() {
        let exists = |name: &str| {
            std::path::Path::new(LOCALE_DEFINITION_DIR)
                .join(name)
                .is_dir()
        };
        let locale = character_locale(system_locale_identifier().as_deref(), exists)
            .expect("macOS always ships en_US.UTF-8");
        assert!(exists(&locale), "derived {locale} is not installed");
        assert!(
            locale.ends_with(".UTF-8"),
            "derived {locale} is not a UTF-8 locale"
        );
    }

    #[test]
    fn spawned_shell_carries_the_tty7_marker() {
        let cmd = build_shell_command(None, &Some(PathBuf::from("/tmp")), 42, Some("ws-main"))
            .expect("build default shell command")
            .0;
        let tty7 = cmd
            .get_env(crate::core::agent_hooks::TTY7_ENV_MARKER)
            .and_then(|v| v.to_str());
        assert_eq!(
            tty7,
            Some(env!("CARGO_PKG_VERSION")),
            "the daemon must inject TTY7 into every spawned shell"
        );
        assert_eq!(
            cmd.get_env(TTY7_PANE_ENV).and_then(|v| v.to_str()),
            Some("42"),
            "the daemon must tell every spawned shell which pane it is"
        );
        assert_eq!(
            cmd.get_env(TTY7_WS_ENV).and_then(|v| v.to_str()),
            Some("ws-main"),
            "the daemon must tell every spawned shell which workspace filed it"
        );
        if let Some(dir) = config_dir_env() {
            assert_eq!(
                cmd.get_env(TTY7_CONFIG_DIR_ENV).and_then(|v| v.to_str()),
                Some(dir.as_str()),
                "the daemon must tell every spawned shell which config dir it serves"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_two_endpoints_are_siblings_derived_from_one_config_dir() {
        // The bug this pins: the control socket used to ignore the config dir
        // and sit in ~/.local/share/tty7 as `daemon.sock`, the same basename the
        // pane socket uses. A `--config-dir` server therefore published someone
        // else's control endpoint, and anything deriving one path from the other
        // by filename got the wrong socket. Both must come from the config dir,
        // and they must not collide.
        let dir = std::path::Path::new("/tmp/tty7-endpoint-test");
        let pane = crate::daemon::transport::socket_path_for(dir);
        let control = crate::host::server::socket_path_in(dir, &[]).expect("short enough path");

        assert_eq!(pane.parent(), control.parent(), "one directory, two files");
        assert_ne!(
            pane.file_name(),
            control.file_name(),
            "same basename is what made them indistinguishable"
        );
        assert_eq!(pane, dir.join("daemon.sock"));
        assert_eq!(control, dir.join("control.sock"));
    }

    #[test]
    fn apply_signals_updates_state() {
        let mut st = test_state(true);

        apply_signals(
            &mut st,
            SniffSignals {
                cwd: Some(PathBuf::from("/tmp/x")),
                ..SniffSignals::default()
            },
        );
        assert_eq!(st.cwd, Some(PathBuf::from("/tmp/x")));

        apply_signals(
            &mut st,
            SniffSignals {
                shell: vec![ShellState {
                    active: true,
                    at_prompt: true,
                    mark_at_prompt: true,
                    last_exit_code: Some(0),
                    command: None,
                }],
                ..SniffSignals::default()
            },
        );
        assert!(st.shell.active && st.shell.at_prompt);
        assert_eq!(st.shell.last_exit_code, Some(0));

        apply_signals(&mut st, SniffSignals::default());
        assert_eq!(st.cwd, Some(PathBuf::from("/tmp/x")));
    }

    /// A quick launch types the agent's command the moment the shell is up, so
    /// the agent's whole first screen can land inside the poll interval of the
    /// prompt it was typed at — and then it waits for a key, printing nothing
    /// more. Probing only on the interval, the pane never found out an agent
    /// was running. A change of foreground process group now probes at once.
    #[test]
    fn a_new_foreground_group_is_probed_inside_the_poll_interval() {
        struct Chunks(std::collections::VecDeque<Vec<u8>>);

        impl Read for Chunks {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                match self.0.pop_front() {
                    Some(chunk) => {
                        buf[..chunk.len()].copy_from_slice(&chunk);
                        Ok(chunk.len())
                    }
                    None => Ok(0),
                }
            }
        }

        let probes_for = |groups: Vec<i32>| {
            let state = Arc::new(Mutex::new(test_state(true)));
            let probes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let counted = probes.clone();
            let groups = Mutex::new(groups.into_iter());
            let handle = DaemonPane::spawn_reader(
                state,
                Arc::new(AtomicBool::new(false)),
                Arc::new(OutputGate::new()),
                // Plain output, no prompt marks: only the interval or the
                // group can trigger a probe.
                Box::new(Chunks(
                    [b"$ ".to_vec(), b"agent screen".to_vec()]
                        .into_iter()
                        .collect(),
                )),
                null_writer(),
                || false,
                ForegroundProbes {
                    group: Box::new(move || groups.lock().unwrap().next()),
                    remote: Box::new(|| None),
                    agent: Box::new(move || {
                        counted.fetch_add(1, Ordering::SeqCst);
                        None
                    }),
                    cwd: Box::new(|| None),
                },
                Arc::new(DeathReporter::new(|| {})),
            );
            handle.join().unwrap();
            probes.load(Ordering::SeqCst)
        };

        assert_eq!(
            probes_for(vec![10, 10]),
            1,
            "same program: the interval rules"
        );
        assert_eq!(
            probes_for(vec![10, 11]),
            2,
            "a new program is probed at once"
        );
    }

    /// A full-screen program that has run long enough to push its `?1049h`
    /// and its first full paint out of the ring: what is left is differences.
    fn state_running_a_long_lived_program() -> PaneState {
        let mut st = test_state(true);
        record_output(&mut st, b"\x1b[?1049h\x1b[2Jthe first full paint");
        record_output(&mut st, &vec![b'x'; RING_CAP]);
        st
    }

    /// The resizes a nudge makes, in order.
    fn run_recorded_nudge(
        transient: WinSize,
        settled: impl FnOnce() -> Option<WinSize> + Send + 'static,
    ) -> Vec<WinSize> {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&calls);
        run_redraw_nudge(
            transient,
            Duration::from_millis(1),
            Box::new(move |size| record.lock().unwrap().push(size)),
            settled,
        )
        .expect("spawn the nudge thread")
        .join()
        .unwrap();
        calls.lock().unwrap().clone()
    }

    /// #1122: a client reattaching to such a program gets the alternate screen
    /// and a stream of differences from a screen it never saw. The pty steps
    /// a row away and back, so the program hears a size change and repaints.
    #[test]
    fn a_reattach_after_the_first_paint_left_the_ring_makes_the_program_repaint() {
        let mut st = state_running_a_long_lived_program();
        let (tx, _rx) = mpsc::channel();
        attach_subscriber_with_permissions(&mut st, tx, &OutputGate::new(), false, true);

        let transient = redraw_nudge(&mut st, true, std::time::Instant::now())
            .expect("the screen the program painted is gone from the ring");
        assert_eq!(transient, ws(80, 23), "one row off the pane's own size");

        let st = Arc::new(Mutex::new(st));
        let settled = Arc::clone(&st);
        let calls = run_recorded_nudge(transient, move || {
            let st = settled.lock().unwrap();
            st.alive.then(|| st.ring.size())
        });
        assert_eq!(
            calls,
            vec![ws(80, 23), ws(80, 24)],
            "away and back to where the pane was"
        );
        // Only the pty moved: the ring is still at the pane's size, so no
        // client and no lease saw a change.
        assert_eq!(st.lock().unwrap().ring.size(), ws(80, 24));
    }

    #[test]
    fn a_reattach_that_replays_whole_leaves_the_program_alone() {
        let now = std::time::Instant::now();

        // The program's start is still in the ring: the replay rebuilds it.
        let mut st = test_state(true);
        record_output(&mut st, b"\x1b[?1049h\x1b[2Jthe first full paint");
        record_output(&mut st, &vec![b'x'; 4096]);
        assert_eq!(redraw_nudge(&mut st, true, now), None, "nothing was lost");

        // The ring dropped its front, but nothing is in the alternate screen:
        // a shell's scrollback replays as what it is.
        let mut st = test_state(true);
        record_output(&mut st, b"$ cat big.log\r\n");
        record_output(&mut st, &vec![b'x'; RING_CAP]);
        assert_eq!(redraw_nudge(&mut st, true, now), None, "primary screen");

        // Left the alternate screen, and the ring cut through both switches.
        let mut st = state_running_a_long_lived_program();
        record_output(&mut st, b"\x1b[?1049l$ ");
        record_output(&mut st, &vec![b'x'; RING_CAP]);
        assert_eq!(redraw_nudge(&mut st, true, now), None, "program left");

        let mut st = state_running_a_long_lived_program();
        assert_eq!(
            redraw_nudge(&mut st, false, now),
            None,
            "no program owns the pane to repaint"
        );

        let mut st = state_running_a_long_lived_program();
        st.alive = false;
        assert_eq!(redraw_nudge(&mut st, true, now), None, "pane is dead");
    }

    #[test]
    fn a_burst_of_reattaches_makes_one_nudge() {
        let mut st = state_running_a_long_lived_program();
        let now = std::time::Instant::now();
        assert!(redraw_nudge(&mut st, true, now).is_some());
        assert_eq!(
            redraw_nudge(&mut st, true, now + Duration::from_millis(500)),
            None,
            "the repaint the first one asked for is on its way"
        );
        assert!(
            redraw_nudge(&mut st, true, now + REDRAW_NUDGE_COOLDOWN).is_some(),
            "a reattach well after it is nudged again"
        );
    }

    /// The size put back is the pane's size when it is put back: a resize that
    /// landed in between, or a lease taken meanwhile, is what the pty ends at.
    #[test]
    fn a_nudge_puts_back_the_size_the_pane_has_by_then() {
        let calls = run_recorded_nudge(ws(80, 23), || Some(ws(100, 30)));
        assert_eq!(calls, vec![ws(80, 23), ws(100, 30)]);

        let calls = run_recorded_nudge(ws(80, 23), || None);
        assert_eq!(calls, vec![ws(80, 23)], "a pane that died is left alone");
    }

    #[test]
    fn a_one_row_pane_is_nudged_a_row_taller() {
        let mut st = state_running_a_long_lived_program();
        st.ring.resize(ws(80, 1));
        assert_eq!(
            redraw_nudge(&mut st, true, std::time::Instant::now()),
            Some(ws(80, 2))
        );
    }
}
