use std::io::{self, Read, Write};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

pub const MAX_FRAME: usize = 64 * 1024 * 1024;

/// A frame is a little-endian `u32` length, a one-byte kind, then the payload.
const HEADER: usize = 5;

/// Version 7 changes the binary image header and its flags. Version 6 peers
/// cannot decode it safely, so they must reconnect through the mismatch path.
pub const PROTOCOL_VERSION: u32 = 7;

pub const FEATURE_PANE_OWNER: &str = "pane-owner";

/// The daemon echoes a `DaemonMsg::Size` to the controlling subscriber, in
/// stream order, when it applies a `ClientMsg::Resize`. A client that sees
/// this feature defers its local grid reflow to that echo so the reflow lands
/// at the stream position where the PTY actually changed geometry; against an
/// older daemon it must keep reflowing locally at request time.
pub const FEATURE_RESIZE_ECHO: &str = "resize-echo";

/// The daemon can seed a new pane with the screen a dead one left behind, named
/// by `ClientMsg::Spawn`'s `restore` field. A client that does not see this
/// feature leaves the field out: an older daemon would ignore it and spawn a
/// blank pane, which is the same outcome, but sending it would make the wire
/// claim a restore that never happened.
pub const FEATURE_RESTORE_SCROLLBACK: &str = "restore-scrollback";

/// The daemon can replace its own binary without stopping, keeping every pty
/// and everything running on one — `ClientMsg::Handoff`. Advertised only where
/// it can actually be done, which is where `execve` exists, so a client can use
/// it to choose between offering an upgrade that costs the user nothing and one
/// that costs them every running command.
pub const FEATURE_HANDOFF: &str = "handoff";

/// The daemon's router understands `RouteAction::UpdateServer`: put this
/// build's server on a remote host even when one speaking our dialect is
/// already there. A daemon without it cannot decode a header asking for that
/// and drops the route unanswered, so the client checks first and says why.
pub const FEATURE_UPDATE_SERVER: &str = "update-server";

/// The daemon understands [`ClientMsg::Lease`]: an observer can show a pane at
/// its own size until it lets go or the controller takes it back. A client
/// must see this before sending one; an older daemon cannot decode the frame
/// and drops the connection.
pub const FEATURE_SIZE_LEASE: &str = "size-lease";

/// What a [`ClientMsg::Lease`] asks. The first two are an observer's, the last
/// two the controller's; each side's are ignored from the other.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeaseRequest {
    /// Put the pty at `size` while this observer is connected. `by` names
    /// it to the controller ("Thomas's iPhone"). Sent again to change size.
    Take { size: WinSize, by: String },
    /// Put the pane back at the size the controller asked for.
    Release,
    /// The controller can hear [`DaemonMsg::Lease`]; tell it now and on
    /// every change.
    Watch,
    /// The controller ends the lease, whoever holds it.
    TakeBack,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonVersion {
    pub protocol: u32,
    #[serde(default)]
    pub build: String,
    #[serde(default)]
    pub features: Vec<String>,
    #[serde(default)]
    pub instance: String,
}

impl DaemonVersion {
    pub fn current() -> DaemonVersion {
        let mut features = vec![
            FEATURE_PANE_OWNER.to_string(),
            FEATURE_RESIZE_ECHO.to_string(),
            FEATURE_RESTORE_SCROLLBACK.to_string(),
            FEATURE_UPDATE_SERVER.to_string(),
            FEATURE_SIZE_LEASE.to_string(),
        ];
        if cfg!(unix) {
            features.push(FEATURE_HANDOFF.to_string());
        }
        DaemonVersion {
            protocol: PROTOCOL_VERSION,
            build: env!("CARGO_PKG_VERSION").to_string(),
            features,
            instance: process_instance().to_string(),
        }
    }

    pub fn has_feature(&self, name: &str) -> bool {
        self.features.iter().any(|f| f == name)
    }
}

pub fn process_instance() -> &'static str {
    static INSTANCE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    INSTANCE.get_or_init(|| uuid::Uuid::new_v4().to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WinSize {
    pub cols: u16,
    pub rows: u16,
    pub cell_w: u16,
    pub cell_h: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShellSpec {
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub args_are_tty7_defaults: bool,
}

pub fn ssh_option_takes_value(flag: char) -> bool {
    matches!(
        flag,
        'B' | 'b'
            | 'c'
            | 'D'
            | 'E'
            | 'e'
            | 'F'
            | 'I'
            | 'i'
            | 'J'
            | 'L'
            | 'l'
            | 'm'
            | 'O'
            | 'o'
            | 'p'
            | 'Q'
            | 'R'
            | 'S'
            | 'W'
            | 'w'
    )
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneInfo {
    pub pane_id: u64,
    #[serde(default)]
    pub cwd: Option<PathBuf>,
    #[serde(default)]
    pub title: String,
    /// See [`crate::core::machine::PaneRecord::osc_title`] — the terminal's own
    /// title, not the foreground process name `title` carries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub osc_title: Option<String>,
    pub alive: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteContext {
    pub kind: RemoteKind,
    pub argv: Vec<String>,
    pub target: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RemoteKind {
    Ssh,
    NativeSsh,
    Wsl,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoopbackForwardRequest {
    pub pane_id: u64,
    pub remote_host: String,
    pub remote_port: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceRequest {
    pub workspace: crate::core::session::WorkspaceId,
    pub spec: Box<NativeSshSpec>,
    pub view_pane: u64,
    pub op: WorkspaceOp,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WorkspaceOp {
    EnsureLoopback {
        remote_host: String,
        remote_port: u16,
    },
    AddForward {
        rule: SshForwardRule,
    },
    RemoveForward {
        forward_id: u64,
    },
    SetForwardEnabled {
        forward_id: u64,
        enabled: bool,
    },
    ListForwards,
    TeardownForwards,
    SftpList {
        path: String,
    },
    SftpOp {
        op: SftpOp,
    },
    SftpTransferStart {
        spec: SftpTransferSpec,
    },
    SftpTransferList,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoopbackForward {
    pub local_port: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum SshAuthMode {
    #[default]
    Auto,
    Gssapi,
    Password,
    PublicKey,
    Agent,
    KeyboardInteractive,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum SshProxy {
    #[default]
    None,
    Command(String),
    Socks {
        host: String,
        port: u16,
    },
    Http {
        host: String,
        port: u16,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SshAlgorithms {
    #[serde(default)]
    pub kex: Vec<String>,
    #[serde(default)]
    pub cipher: Vec<String>,
    #[serde(default)]
    pub mac: Vec<String>,
    #[serde(default)]
    pub host_key: Vec<String>,
    #[serde(default)]
    pub compression: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SshForwardKind {
    Local,
    Remote,
    Dynamic,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SshForwardRule {
    pub kind: SshForwardKind,
    pub bind_host: String,
    pub bind_port: u16,
    #[serde(default)]
    pub target_host: String,
    #[serde(default)]
    pub target_port: u16,
    #[serde(default)]
    pub description: Option<String>,
    /// A switched-off rule is registered but binds nothing. Defaults to on,
    /// and is not a `PROTOCOL_VERSION` bump: a peer that predates it never
    /// sends it and every rule it knows is live, while one that receives it
    /// ignores it — the worst case is an older far end opening a rule the
    /// user switched off, which is what it always did.
    #[serde(default = "default_true")]
    pub enabled: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SftpEntryKind {
    File,
    Dir,
    Symlink,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SftpEntry {
    pub name: String,
    pub kind: SftpEntryKind,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub mtime: u64,
    #[serde(default)]
    pub permissions: u32,
    #[serde(default)]
    pub target_is_dir: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SftpOp {
    Stat {
        path: String,
    },
    Mkdir {
        path: String,
    },
    CreateFile {
        path: String,
    },
    RemoveFile {
        path: String,
    },
    RemoveDir {
        path: String,
    },
    Rename {
        from: String,
        to: String,
    },
    Chmod {
        path: String,
        mode: u32,
    },
    Readlink {
        path: String,
    },
    Realpath {
        path: String,
    },
    /// Whole-file read, for the built-in editor. `max_bytes` is the reader's
    /// own ceiling; a file larger than it answers with an error instead of a
    /// truncated body that would later be saved back short.
    ReadFile {
        path: String,
        max_bytes: u64,
    },
    /// Whole-file write, in place (truncate + write, no temp-and-rename): the
    /// editor saves over a file the user already has open, and replacing the
    /// inode would silently drop its mode and ownership.
    WriteFile {
        path: String,
        #[serde(with = "crate::host::b64")]
        bytes: Vec<u8>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SftpOpResult {
    Done,
    Stat(SftpEntry),
    Link(String),
    Error(String),
    /// Reply to [`SftpOp::ReadFile`]: the bytes, plus the stat they were
    /// actually read under. The stat costs nothing — the size check before
    /// the read has it in hand either way — and it is the only description of
    /// the body that cannot disagree with it, which a separate `Stat` round
    /// trip either side of the read can.
    File {
        entry: SftpEntry,
        #[serde(with = "crate::host::b64")]
        bytes: Vec<u8>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SftpTransferKind {
    Upload,
    Download,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SftpTransferSpec {
    pub pane_id: u64,
    pub kind: SftpTransferKind,
    pub local: PathBuf,
    pub remote: String,
    #[serde(default)]
    pub recursive: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SftpJobState {
    Running,
    Done,
    Error,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SftpJobProgress {
    pub job_id: u64,
    pub pane_id: u64,
    pub kind: SftpTransferKind,
    pub state: SftpJobState,
    #[serde(default)]
    pub current: String,
    #[serde(default)]
    pub bytes_done: u64,
    #[serde(default)]
    pub bytes_total: u64,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub local: String,
    #[serde(default)]
    pub remote: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ForwardStatus {
    Listening,
    Error(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedForward {
    pub id: u64,
    pub pane_id: u64,
    pub kind: SshForwardKind,
    pub bind_host: String,
    pub bind_port: u16,
    #[serde(default)]
    pub target_host: String,
    #[serde(default)]
    pub target_port: u16,
    #[serde(default)]
    pub description: Option<String>,
    pub status: ForwardStatus,
    /// Whether the forward is switched on. A field rather than a
    /// `ForwardStatus` variant for the reason `loop_exit_status` gives: an
    /// older peer fails the whole frame on a variant it has never heard of,
    /// but skips a field it does not know. A switched-off forward's status is
    /// an `Error` saying so, which is what such a peer then draws.
    #[serde(default = "default_true")]
    pub enabled: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcEntry {
    pub pid: u32,
    pub name: String,
    pub depth: u8,
    #[serde(default)]
    pub foreground: bool,
    /// Resident memory in bytes, total CPU time (user + system) in ns, and an
    /// opaque start stamp that tells a reused pid from the process it replaced.
    /// `None` from a daemon that predates them or could not read them; not a
    /// `PROTOCOL_VERSION` bump, since either side skips what it does not know.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rss: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_ns: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortEntry {
    pub port: u16,
    pub pid: u32,
    pub name: String,
    /// The address the socket is bound to, as `lsof` spells it — `*`,
    /// `0.0.0.0`, `127.0.0.1`, `[::1]`, or a specific interface.
    ///
    /// `serde(default)` because a daemon from before this field existed
    /// answers `QueryProcs` without it, and an empty address is read the same
    /// way that daemon's callers read every address: as localhost.
    #[serde(default)]
    pub addr: String,
}

impl PortEntry {
    /// Whether a bound address can be reached on this machine's loopback —
    /// true for the wildcards and the loopback addresses themselves, false for
    /// a socket pinned to one specific non-loopback interface.
    pub fn reaches_loopback(addr: &str) -> bool {
        matches!(
            addr,
            "" | "*" | "0.0.0.0" | "::" | "[::]" | "127.0.0.1" | "::1" | "[::1]" | "localhost"
        )
    }

    /// What to copy, and what to open in a browser: `host:port`.
    ///
    /// Loopback and wildcard binds are spelled `localhost`, which is what
    /// anyone typing the address by hand would write. A socket bound to one
    /// specific interface keeps that interface — the panel presents this as
    /// the address of the pane's server, and `localhost` would not be it.
    pub fn authority(&self) -> String {
        match Self::reaches_loopback(&self.addr) {
            true => format!("localhost:{}", self.port),
            false => format!("{}:{}", self.addr, self.port),
        }
    }
}

/// Whether the answer in `PaneProcs::ports` can be believed.
///
/// An empty port list used to mean two very different things at once: nothing
/// in this pane is listening, or the thing that looks for listeners never got
/// to say. On unix that look is an `lsof` subprocess, and every way it can go
/// wrong — absent from the daemon's `PATH`, killed, hung on a wedged mount,
/// pointed at sockets it has no permission to read — arrived as the same empty
/// vector as a genuinely quiet pane. Whoever reads the list gets to know which
/// one it is.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", content = "detail", rename_all = "snake_case")]
pub enum PortProbe {
    /// The probe ran and the list is its whole answer.
    #[default]
    Ok,
    /// The probe ran, but at least one process in this pane belongs to another
    /// user — `sudo go run`, a root-owned server on a low port — and a probe
    /// running as this user cannot see that process's sockets. The list holds
    /// what could be seen, which may be nothing.
    Restricted,
    /// The probe could not be run at all. The string is for a log line or for
    /// `tty7 procs`, not for the panel: it names the tool and what went wrong.
    Unavailable(String),
}

impl PortProbe {
    pub fn is_ok(&self) -> bool {
        matches!(self, PortProbe::Ok)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneProcs {
    pub procs: Vec<ProcEntry>,
    pub ports: Vec<PortEntry>,
    /// `serde(default)` because a daemon from before this field existed
    /// answers `QueryProcs` without it, and its silence is read the way that
    /// daemon's callers read every answer it gives: as a complete one.
    #[serde(default)]
    pub probe: PortProbe,
    /// What the pane can say about itself that the process list cannot — see
    /// [`PaneContext`]. `None` from a daemon built before the field existed,
    /// which reads as "this daemon cannot say", never as a set of falses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<PaneContext>,
}

/// Where a pane's session actually lives, and what its shell says about itself.
///
/// The process list beside it is always *this* machine's: it starts at the
/// pty's own child and walks down. For a pane that is only the near end of a
/// connection — an `ssh` the shell is running, a native-SSH pane whose pty is
/// on another host — that list describes the tunnel, not the work. This is the
/// part of the answer that can still speak for the far side.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneContext {
    /// The host the pane is pointed at, when it is not this one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<RemoteContext>,
    /// Whether this machine holds the pane's pty at all. `false` for a
    /// native-SSH pane, whose `procs` is empty because there is nothing here
    /// to walk — not because the walk failed.
    pub local_pty: bool,
    /// What the pane's shell integration last said, `None` until it emits its
    /// first OSC 133 mark.
    ///
    /// This is the mark's own reading, taken before the suppression that keeps
    /// a foreground program's prompt marks from engaging the local line editor.
    /// That suppression is right for the editor and wrong here: on a pane
    /// running `ssh` the marks are the *far* shell's, and they are the only
    /// thing on this side that knows whether the far shell is busy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at_prompt: Option<bool>,
    /// Whether a prompt mark has arrived while the pane was pointed at
    /// `remote`. Only the far shell can be at a prompt while the near one is
    /// occupied by the connection, so this is the proof that the far side's
    /// shell integration is loaded and reporting. Without it, "not at a
    /// prompt" on a remote pane means nothing: the newest mark is then the
    /// near shell's own "I started `ssh`", and it will never be replaced.
    pub remote_prompt_seen: bool,
    /// Whether the pane's output has switched bracketed paste (mode 2004) on,
    /// from the same fold the replay restores modes from. `None` from a daemon
    /// built before the field existed — "cannot say", not "off".
    ///
    /// It is here so a client with no terminal of its own — `tty7 send
    /// --paste` — can frame a paste the way the GUI does, by asking the pane
    /// rather than assuming.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bracketed_paste: Option<bool>,
}

fn default_term() -> String {
    "xterm-256color".to_string()
}

fn default_true() -> bool {
    true
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeSshSpec {
    pub host: String,
    pub port: u16,
    pub user: String,

    pub auth_mode: SshAuthMode,
    #[serde(default)]
    pub identity_files: Vec<String>,
    #[serde(default)]
    pub agent_forward: bool,

    #[serde(default)]
    pub password: Option<String>,
    #[serde(default)]
    pub key_passphrases: Option<std::collections::HashMap<String, String>>,

    #[serde(default)]
    pub proxy: SshProxy,
    #[serde(default)]
    pub jump: Option<Box<NativeSshSpec>>,

    #[serde(default)]
    pub forwards: Vec<SshForwardRule>,

    #[serde(default)]
    pub keepalive_interval_s: Option<u32>,
    #[serde(default)]
    pub keepalive_count_max: Option<u32>,
    #[serde(default)]
    pub connect_timeout_s: Option<u32>,

    #[serde(default)]
    pub algorithms: SshAlgorithms,
    #[serde(default)]
    pub x11: bool,

    #[serde(default = "default_term")]
    pub term: String,
    #[serde(default = "default_true")]
    pub verify_host_keys: bool,
    #[serde(default)]
    pub skip_banner: bool,
    #[serde(default = "default_true")]
    pub shell_integration: bool,
    #[serde(default)]
    pub remote_clipboard_write: bool,
    #[serde(default)]
    pub login_script: Vec<String>,

    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub profile_id: Option<String>,
}

/// What a connection test found. The daemon reports the outcome, never the
/// wording: the sentence a user reads is localized, and the daemon has no
/// locale.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SshTestReport {
    /// Transport, host key and authentication all went through. The connection
    /// was dropped immediately afterwards.
    Authenticated { elapsed_ms: u32 },
    /// The server answered and the handshake got as far as needing something
    /// only a person can supply. Reaching this point already proves the address,
    /// the port, the proxy chain and the jump host.
    NeedsInput { need: SshTestNeed, elapsed_ms: u32 },
    /// Never got that far. The reason is the connect path's own message, which
    /// is what the pane would have printed.
    Failed { reason: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SshTestNeed {
    Password,
    KeyPassphrase,
    KeyboardInteractive,
    /// The server's host key is one nobody here has accepted yet.
    HostKeyDecision,
    /// The server presented a *different* key than the one on file. Kept apart
    /// from `HostKeyDecision` because "not accepted yet" and "not the key it
    /// gave last time" are not the same news.
    HostKeyChanged,
}

impl NativeSshSpec {
    #[allow(dead_code)]
    pub fn without_secrets(&self) -> NativeSshSpec {
        NativeSshSpec {
            password: None,
            key_passphrases: None,
            jump: self.jump.as_ref().map(|j| Box::new(j.without_secrets())),
            ..self.clone()
        }
    }
}

impl std::fmt::Debug for NativeSshSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeSshSpec")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("user", &self.user)
            .field("auth_mode", &self.auth_mode)
            .field("identity_files", &self.identity_files)
            .field("agent_forward", &self.agent_forward)
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .field(
                "key_passphrases",
                &self.key_passphrases.as_ref().map(|m| m.len()),
            )
            .field("proxy", &self.proxy)
            .field("jump", &self.jump)
            .field("forwards", &self.forwards)
            .field("keepalive_interval_s", &self.keepalive_interval_s)
            .field("keepalive_count_max", &self.keepalive_count_max)
            .field("connect_timeout_s", &self.connect_timeout_s)
            .field("algorithms", &self.algorithms)
            .field("x11", &self.x11)
            .field("term", &self.term)
            .field("verify_host_keys", &self.verify_host_keys)
            .field("skip_banner", &self.skip_banner)
            .field("shell_integration", &self.shell_integration)
            .field("remote_clipboard_write", &self.remote_clipboard_write)
            .field("login_script", &self.login_script)
            .field("display_name", &self.display_name)
            .field("profile_id", &self.profile_id)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnownHostEntry {
    pub host: String,
    #[serde(default)]
    pub marker: Option<String>,
    pub key_type: String,
    pub fingerprint_sha256: String,
    pub id: KnownHostId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnownHostId {
    pub host: String,
    pub key_type: String,
    pub keyblob: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KiPrompt {
    pub text: String,
    pub echo: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AuthPromptKind {
    Password {
        user: String,
        host: String,
    },
    KeyPassphrase {
        key_path: String,
        comment: String,
        /// The connection already had a passphrase for this key and the key
        /// would not decrypt with it, so the one the user is about to type
        /// replaces a stored secret rather than adding a first one. Only the
        /// daemon can know this — the client sees a passphrase prompt and
        /// cannot tell a first ask from a second — and without it a wrong
        /// "remember" bricks the key for every later connection.
        ///
        /// `#[serde(default)]`, and deliberately not a `PROTOCOL_VERSION`
        /// bump: an older peer on either side of this field simply never sets
        /// it, and serde ignores fields it does not know, so the flag is
        /// compatible in both directions across daemon↔GUI and GUI↔remote
        /// `tty7-server`.
        #[serde(default)]
        rejected: bool,
    },
    KeyboardInteractive {
        name: String,
        instructions: String,
        prompts: Vec<KiPrompt>,
        /// The round that just failed was answered with the stored password
        /// rather than by the user, so this prompt exists to replace it. Same
        /// compatibility reasoning as `KeyPassphrase::rejected` above.
        #[serde(default)]
        stored_rejected: bool,
    },
    HostKeyUnknown {
        host: String,
        port: u16,
        algorithm: String,
        fingerprint_sha256: String,
        /// The algorithm this host is already on file under, when the key is
        /// new only because its algorithm is.
        ///
        /// A field rather than a variant of its own on purpose. This enum is
        /// externally tagged and travels both to the GUI and to the remote
        /// `tty7-server`, either of which may be an older build; an unknown
        /// variant fails the whole decode, while an unknown field is ignored
        /// and a missing one defaults. So an old peer shows the plain
        /// unknown-host confirmation, which is the right prompt either way.
        #[serde(default)]
        previously_known_as: Option<String>,
    },
    HostKeyChanged {
        host: String,
        port: u16,
        algorithm: String,
        fingerprint_sha256: String,
        old_fingerprint_sha256: String,
    },
    Banner {
        text: String,
    },
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AuthResponse {
    Secret(String),
    Secrets(Vec<String>),
    HostKeyDecision { accept: bool, remember: bool },
    Cancelled,
}

impl std::fmt::Debug for AuthResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AuthResponse::Secret(_) => f.write_str("Secret(<redacted>)"),
            AuthResponse::Secrets(v) => write!(f, "Secrets(<{} redacted>)", v.len()),
            AuthResponse::HostKeyDecision { accept, remember } => f
                .debug_struct("HostKeyDecision")
                .field("accept", accept)
                .field("remember", remember)
                .finish(),
            AuthResponse::Cancelled => f.write_str("Cancelled"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SshPhase {
    Connecting,
    Authenticating,
    Connected,
    Failed { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientMsg {
    Spawn {
        cwd: Option<PathBuf>,
        size: WinSize,
        shell: Option<ShellSpec>,
        owner: Option<String>,
        workspace: Option<String>,
        restore: Option<RestoreFrom>,
        allow_remote_clipboard_write: bool,
    },
    Attach {
        pane_id: u64,
        size: WinSize,
        allow_remote_clipboard_write: bool,
    },
    Observe {
        pane_id: u64,
        size: WinSize,
    },
    Input(Vec<u8>),
    SendInput {
        pane_id: u64,
        bytes: Vec<u8>,
    },
    /// An agent hook's report about the pane it runs in — the JSON body of
    /// the `tty7://cli-agent` OSC 777 sequence — handed straight to the
    /// daemon rather than written to the pane's tty, where the agent's own
    /// output can cut into it. `pid` is the hook's process, which has to be
    /// running under the pane for the report to count. Answered with
    /// `InputAck` when applied and `Error` when not, so the hook knows to
    /// fall back to the tty.
    AgentEvent {
        pane_id: u64,
        pid: u32,
        event: String,
    },
    Resize(WinSize),
    Detach,
    Kill {
        pane_id: u64,
    },
    List,
    Shutdown,
    /// Become `exe` without stopping: the daemon rewrites itself in place and
    /// keeps every pty, shell and pane id it is holding. The connection dies in
    /// the process — the new image has never heard of it — so this is the last
    /// thing a client can say on it, and the reply is the socket closing.
    ///
    /// Unix only. Elsewhere the daemon answers with an error and the caller
    /// falls back to stopping and starting it.
    Handoff {
        exe: PathBuf,
    },
    EnsureLoopbackForward(LoopbackForwardRequest),
    SpawnNativeSsh {
        /// The directory *on the remote host* for the shell to start in —
        /// where a pane being dialled again (restore, Reconnect, a split, ⌘T)
        /// last reported it was. Never a path on this machine: it is not
        /// checked or canonicalized here, only handed to the far shell, and a
        /// fresh connection from a saved host sends `None`.
        ///
        /// Honoured only when the session gets a shell-integration bootstrap
        /// to carry it; a relative path is ignored, and one that no longer
        /// exists leaves the shell in the login directory.
        cwd: Option<PathBuf>,
        size: WinSize,
        spec: Box<NativeSshSpec>,
    },
    AuthResponse {
        request_id: u64,
        response: AuthResponse,
    },
    ListKnownHosts,
    DeleteKnownHost(KnownHostId),
    /// Open this connection, report what happened, and drop it. Answered with
    /// exactly one [`DaemonMsg::SshTestResult`].
    TestSsh {
        spec: Box<NativeSshSpec>,
    },
    SftpList {
        pane_id: u64,
        path: String,
    },
    SftpOp {
        pane_id: u64,
        op: SftpOp,
    },
    SftpTransferStart(SftpTransferSpec),
    SftpTransferCancel {
        job_id: u64,
    },
    SftpTransferList {
        pane_id: u64,
    },
    AddForward {
        pane_id: u64,
        rule: SshForwardRule,
    },
    RemoveForward {
        pane_id: u64,
        forward_id: u64,
    },
    SetForwardEnabled {
        pane_id: u64,
        forward_id: u64,
        enabled: bool,
    },
    ListForwards {
        pane_id: u64,
    },
    QueryProcs {
        pane_id: u64,
    },
    OnWorkspace(Box<WorkspaceRequest>),
    Version,
    /// Only after the daemon advertised [`FEATURE_SIZE_LEASE`].
    Lease(LeaseRequest),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonMsg {
    Spawned {
        pane_id: u64,
    },
    Size(WinSize),
    Snapshot(Vec<u8>),
    Output(Vec<u8>),
    /// A kitty graphics image lifted out of the PTY stream daemon-side (issue
    /// #213). Carried out-of-band as a compact binary frame
    /// ([`crate::core::kitty_graphics::Image::encode_frame`]) so the base64 text
    /// never rides the socket and the client's VT parser never sees it. The
    /// pixel payload stays *compressed* on the wire — the client inflates — so a
    /// remote pane's frames don't balloon across the SSH tunnel.
    Image(Vec<u8>),
    /// Begin a final graphics snapshot, clearing both screens and pending decodes.
    GraphicsReset,
    /// A placement at a row relative to the selected screen's replayed top.
    /// `image` selects an Image frame; otherwise `frame` is a Placement frame.
    GraphicsAnchor {
        alt: bool,
        row: i64,
        col: u32,
        image: bool,
        frame: Vec<u8>,
    },
    /// End the final graphics snapshot; subsequent operations are live.
    GraphicsEnd,
    /// A kitty graphics delete (`a=d`) lifted out of the PTY stream daemon-side.
    /// Payload is a compact selector frame
    /// ([`crate::core::kitty_graphics::ImageDelete::encode`]) telling the client
    /// which stored image(s)/placement(s) to drop.
    DeleteImage(Vec<u8>),
    /// A kitty graphics placement (`a=p`) lifted out of the PTY stream: where to
    /// draw an image the client already holds. Payload is a compact geometry
    /// frame ([`crate::core::kitty_graphics::Placement::encode_frame`]); the
    /// client anchors it at the cursor cell it arrives on, exactly like a
    /// transmission, but resolves the id against its own store instead of
    /// decoding pixels. This is what makes an upload-once, place-many sender
    /// (pi's fullscreen mode above all) cheap on the wire.
    PlaceImage(Vec<u8>),
    /// A completed OSC 5522 clipboard write. The daemon strips the control
    /// sequence from replay; the GUI decides whether it may touch the clipboard.
    ClipboardWrite(Vec<u8>),
    Cwd(PathBuf),
    Prompt {
        active: bool,
        at_prompt: bool,
        last_exit: Option<i32>,
    },
    Exited {
        code: Option<i32>,
    },
    PaneList(Vec<PaneInfo>),
    InputAck {
        pane_id: u64,
    },
    RemoteContext(Option<RemoteContext>),
    Agent(Option<crate::core::cli_agent::CLIAgent>),
    AgentStatus(Option<crate::core::cli_agent::AgentSessionState>),
    LoopbackForward(LoopbackForward),
    AuthPrompt {
        request_id: u64,
        prompt: AuthPromptKind,
    },
    SshStatus {
        phase: SshPhase,
    },
    KnownHostsList(Vec<KnownHostEntry>),
    SshTestResult(SshTestReport),
    SftpEntries(Vec<SftpEntry>),
    SftpOpResult(SftpOpResult),
    SftpTransferStarted {
        job_id: u64,
    },
    SftpTransferProgress(Vec<SftpJobProgress>),
    ForwardList(Vec<ManagedForward>),
    Procs(PaneProcs),
    Version(DaemonVersion),
    /// Who holds the pane at their own size, or `None` once nobody does. Sent
    /// to the holding observer and to a controller that asked with
    /// [`LeaseRequest::Watch`], never to anyone else: older clients cannot
    /// decode it.
    Lease(Option<String>),
    Error(String),
}

mod kind {
    pub const SPAWN: u8 = 1;
    pub const ATTACH: u8 = 2;
    pub const INPUT: u8 = 3;
    pub const RESIZE: u8 = 4;
    pub const DETACH: u8 = 5;
    pub const KILL: u8 = 6;
    pub const LIST: u8 = 7;
    pub const SHUTDOWN: u8 = 8;
    pub const SPAWN_SHELL: u8 = 9;
    pub const ENSURE_LOOPBACK_FORWARD: u8 = 10;
    pub const SPAWN_NATIVE_SSH: u8 = 14;
    pub const AUTH_RESPONSE: u8 = 15;
    pub const LIST_KNOWN_HOSTS: u8 = 16;
    pub const DELETE_KNOWN_HOST: u8 = 17;
    pub const TEST_SSH: u8 = 18;
    pub const SFTP_LIST: u8 = 30;
    pub const SFTP_OP: u8 = 31;
    pub const SFTP_TRANSFER_START: u8 = 32;
    pub const SFTP_TRANSFER_CANCEL: u8 = 33;
    pub const SFTP_TRANSFER_LIST: u8 = 34;
    pub const ADD_FORWARD: u8 = 20;
    pub const REMOVE_FORWARD: u8 = 21;
    pub const LIST_FORWARDS: u8 = 22;
    pub const SET_FORWARD_ENABLED: u8 = 23;
    pub const VERSION: u8 = 40;
    pub const QUERY_PROCS: u8 = 50;
    pub const ON_WORKSPACE: u8 = 52;
    pub const SPAWN_OWNED: u8 = 53;
    pub const OBSERVE: u8 = 54;
    pub const SEND_INPUT: u8 = 55;
    pub const HANDOFF: u8 = 56;
    pub const LEASE: u8 = 57;
    pub const AGENT_EVENT: u8 = 58;

    pub const SPAWNED: u8 = 1;
    pub const SNAPSHOT: u8 = 2;
    pub const OUTPUT: u8 = 3;
    pub const CWD: u8 = 4;
    pub const PROMPT: u8 = 5;
    pub const EXITED: u8 = 6;
    pub const PANE_LIST: u8 = 7;
    pub const ERROR: u8 = 8;
    pub const SIZE: u8 = 9;
    pub const REMOTE_CONTEXT: u8 = 10;
    pub const LOOPBACK_FORWARD: u8 = 11;
    pub const AUTH_PROMPT: u8 = 13;
    pub const SSH_STATUS: u8 = 14;
    pub const KNOWN_HOSTS_LIST: u8 = 15;
    pub const SSH_TEST_RESULT: u8 = 16;
    pub const SFTP_ENTRIES: u8 = 30;
    pub const SFTP_OP_RESULT: u8 = 31;
    pub const SFTP_TRANSFER_STARTED: u8 = 32;
    pub const SFTP_TRANSFER_PROGRESS: u8 = 33;
    pub const FORWARD_LIST: u8 = 20;
    pub const AGENT: u8 = 21;
    pub const AGENT_STATUS: u8 = 22;
    pub const VERSION_REPLY: u8 = 40;
    pub const PROCS: u8 = 50;
    pub const INPUT_ACK: u8 = 51;
    /// `Image` — a kitty graphics frame lifted out of the PTY stream (issue
    /// #213). 60 sits clear of every range above; the payload is the compact
    /// binary encoding, not JSON, so it stays outside the `to_json` arms.
    pub const IMAGE: u8 = 60;
    /// `DeleteImage` — a kitty graphics `a=d` delete lifted out of the stream
    /// (issue #213). Compact binary selector, like `IMAGE`.
    pub const DELETE_IMAGE: u8 = 61;
    pub const CLIPBOARD_WRITE: u8 = 62;
    pub const LEASE_HOLDER: u8 = 63;
    /// `PlaceImage` — a kitty graphics `a=p` placement of an image transmitted
    /// earlier (geometry only; the pixels already sit in the client's store).
    /// Compact binary frame, like `IMAGE`, and tiny by design: a sender that
    /// uploads once and re-places on every repaint pays this much per repaint.
    pub const PLACE_IMAGE: u8 = 64;
    pub const GRAPHICS_RESET: u8 = 65;
    pub const GRAPHICS_ANCHOR: u8 = 66;
    pub const GRAPHICS_END: u8 = 67;
}

pub fn write_frame<W: Write>(w: &mut W, kind: u8, payload: &[u8]) -> io::Result<()> {
    let len = payload.len();
    if len > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame payload exceeds MAX_FRAME",
        ));
    }
    // One write, not three. The pane socket is a loopback `TcpStream` with
    // `TCP_NODELAY` set, so three `write_all`s put the length, the kind and the
    // payload on the wire as three separate segments, and the reader on the far
    // side wakes from `read()` three times for one frame. Under a PTY flood the
    // daemon frames every ConPTY read, so that is two extra syscalls on each
    // side per frame, tens of thousands a second (issue #713).
    let mut header = [0u8; HEADER];
    header[..4].copy_from_slice(&(len as u32).to_le_bytes());
    header[4] = kind;
    let mut bufs = [io::IoSlice::new(&header), io::IoSlice::new(payload)];
    let mut rest: &mut [io::IoSlice<'_>] = &mut bufs;
    while !rest.is_empty() {
        match w.write_vectored(rest) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "the frame could not be written in full",
                ));
            }
            // A writer that does not implement `write_vectored` natively falls
            // back to writing the first non-empty slice, so this loop still
            // terminates — it just costs the two writes it used to cost.
            Ok(n) => io::IoSlice::advance_slices(&mut rest, n),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

pub fn read_frame<R: Read>(r: &mut R) -> io::Result<(u8, Vec<u8>)> {
    let mut len_buf = [0u8; 4];
    r.read_exact(&mut len_buf)?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame payload exceeds MAX_FRAME",
        ));
    }
    let mut kind = [0u8; 1];
    r.read_exact(&mut kind)?;
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload)?;
    Ok((kind[0], payload))
}

pub fn peek_frame_kind(buf: &[u8]) -> Option<u8> {
    (buf.len() >= 5).then(|| buf[4])
}

pub fn is_error_kind(kind: u8) -> bool {
    kind == kind::ERROR
}

pub fn take_frame(buf: &mut Vec<u8>) -> io::Result<Option<(u8, Vec<u8>)>> {
    if buf.len() < HEADER {
        return Ok(None);
    }
    let len = u32::from_le_bytes(buf[..4].try_into().unwrap()) as usize;
    if len > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame payload exceeds MAX_FRAME",
        ));
    }
    if buf.len() < HEADER + len {
        return Ok(None);
    }
    let kind = buf[4];
    let payload = buf[HEADER..HEADER + len].to_vec();
    buf.drain(..HEADER + len);
    Ok(Some((kind, payload)))
}

fn to_json<T: Serialize>(value: &T) -> io::Result<Vec<u8>> {
    serde_json::to_vec(value).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

fn from_json<T: for<'de> Deserialize<'de>>(bytes: &[u8]) -> io::Result<T> {
    serde_json::from_slice(bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct OwnedSpawn {
    #[serde(default)]
    cwd: Option<PathBuf>,
    size: WinSize,
    #[serde(default)]
    shell: Option<ShellSpec>,
    #[serde(default)]
    owner: Option<String>,
    #[serde(default)]
    workspace: Option<String>,
    #[serde(default)]
    restore: Option<RestoreFrom>,
    #[serde(default)]
    allow_remote_clipboard_write: bool,
}

/// "This pane replaces one that died with the daemon."
///
/// Carried on a spawn rather than an attach because there is nothing to attach
/// to: the process is gone. The daemon looks up what pane `pane_id` last had on
/// its screen and seeds the new pane's ring with it, so the window shows the
/// output it lost under a shell that is plainly new.
///
/// `banner` is the line drawn between the two, and it comes from the client
/// because the daemon has no locale — it serves a GUI that might be running in
/// any language, and a CLI whose output is always English. A client that has
/// nothing to say can leave it out; the reset sequence is emitted either way.
///
/// Old daemons decode this frame without the field and simply spawn a blank
/// pane, which is what they did before it existed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreFrom {
    pub pane_id: u64,
    #[serde(default)]
    pub banner: Option<String>,
}

impl ClientMsg {
    pub fn encode<W: Write>(&self, w: &mut W) -> io::Result<()> {
        match self {
            ClientMsg::Spawn {
                cwd,
                size,
                shell: None,
                owner: None,
                workspace: None,
                restore: None,
                allow_remote_clipboard_write: false,
            } => write_frame(w, kind::SPAWN, &to_json(&(cwd, size))?),
            ClientMsg::Spawn {
                cwd,
                size,
                shell: shell @ Some(_),
                owner: None,
                workspace: None,
                restore: None,
                allow_remote_clipboard_write: false,
            } => write_frame(w, kind::SPAWN_SHELL, &to_json(&(cwd, size, shell))?),
            ClientMsg::Spawn {
                cwd,
                size,
                shell,
                owner,
                workspace,
                restore,
                allow_remote_clipboard_write,
            } => write_frame(
                w,
                kind::SPAWN_OWNED,
                &to_json(&OwnedSpawn {
                    cwd: cwd.clone(),
                    size: *size,
                    shell: shell.clone(),
                    owner: owner.clone(),
                    workspace: workspace.clone(),
                    restore: restore.clone(),
                    allow_remote_clipboard_write: *allow_remote_clipboard_write,
                })?,
            ),
            ClientMsg::Attach {
                pane_id,
                size,
                allow_remote_clipboard_write,
            } => write_frame(
                w,
                kind::ATTACH,
                &to_json(&(pane_id, size, allow_remote_clipboard_write))?,
            ),
            ClientMsg::Observe { pane_id, size } => {
                write_frame(w, kind::OBSERVE, &to_json(&(pane_id, size))?)
            }
            ClientMsg::Input(bytes) => write_frame(w, kind::INPUT, bytes),
            ClientMsg::SendInput { pane_id, bytes } => {
                write_frame(w, kind::SEND_INPUT, &to_json(&(pane_id, bytes))?)
            }
            ClientMsg::AgentEvent {
                pane_id,
                pid,
                event,
            } => write_frame(w, kind::AGENT_EVENT, &to_json(&(pane_id, pid, event))?),
            ClientMsg::Resize(size) => write_frame(w, kind::RESIZE, &to_json(size)?),
            ClientMsg::Detach => write_frame(w, kind::DETACH, &[]),
            ClientMsg::Kill { pane_id } => write_frame(w, kind::KILL, &to_json(pane_id)?),
            ClientMsg::List => write_frame(w, kind::LIST, &[]),
            ClientMsg::Shutdown => write_frame(w, kind::SHUTDOWN, &[]),
            ClientMsg::Handoff { exe } => write_frame(w, kind::HANDOFF, &to_json(exe)?),
            ClientMsg::Lease(request) => write_frame(w, kind::LEASE, &to_json(request)?),
            ClientMsg::EnsureLoopbackForward(req) => {
                write_frame(w, kind::ENSURE_LOOPBACK_FORWARD, &to_json(req)?)
            }
            ClientMsg::SpawnNativeSsh { cwd, size, spec } => {
                write_frame(w, kind::SPAWN_NATIVE_SSH, &to_json(&(cwd, size, spec))?)
            }
            ClientMsg::AuthResponse {
                request_id,
                response,
            } => write_frame(w, kind::AUTH_RESPONSE, &to_json(&(request_id, response))?),
            ClientMsg::ListKnownHosts => write_frame(w, kind::LIST_KNOWN_HOSTS, &[]),
            ClientMsg::DeleteKnownHost(id) => {
                write_frame(w, kind::DELETE_KNOWN_HOST, &to_json(id)?)
            }
            ClientMsg::TestSsh { spec } => write_frame(w, kind::TEST_SSH, &to_json(spec)?),
            ClientMsg::SftpList { pane_id, path } => {
                write_frame(w, kind::SFTP_LIST, &to_json(&(pane_id, path))?)
            }
            ClientMsg::SftpOp { pane_id, op } => {
                write_frame(w, kind::SFTP_OP, &to_json(&(pane_id, op))?)
            }
            ClientMsg::SftpTransferStart(spec) => {
                write_frame(w, kind::SFTP_TRANSFER_START, &to_json(spec)?)
            }
            ClientMsg::SftpTransferCancel { job_id } => {
                write_frame(w, kind::SFTP_TRANSFER_CANCEL, &to_json(job_id)?)
            }
            ClientMsg::SftpTransferList { pane_id } => {
                write_frame(w, kind::SFTP_TRANSFER_LIST, &to_json(pane_id)?)
            }
            ClientMsg::AddForward { pane_id, rule } => {
                write_frame(w, kind::ADD_FORWARD, &to_json(&(pane_id, rule))?)
            }
            ClientMsg::RemoveForward {
                pane_id,
                forward_id,
            } => write_frame(w, kind::REMOVE_FORWARD, &to_json(&(pane_id, forward_id))?),
            ClientMsg::SetForwardEnabled {
                pane_id,
                forward_id,
                enabled,
            } => write_frame(
                w,
                kind::SET_FORWARD_ENABLED,
                &to_json(&(pane_id, forward_id, enabled))?,
            ),
            ClientMsg::QueryProcs { pane_id } => {
                write_frame(w, kind::QUERY_PROCS, &to_json(pane_id)?)
            }
            ClientMsg::ListForwards { pane_id } => {
                write_frame(w, kind::LIST_FORWARDS, &to_json(pane_id)?)
            }
            ClientMsg::OnWorkspace(req) => write_frame(w, kind::ON_WORKSPACE, &to_json(req)?),
            ClientMsg::Version => write_frame(w, kind::VERSION, &[]),
        }
    }

    pub fn from_frame(k: u8, payload: Vec<u8>) -> io::Result<Self> {
        Ok(match k {
            kind::SPAWN => {
                let (cwd, size) = from_json(&payload)?;
                ClientMsg::Spawn {
                    cwd,
                    size,
                    shell: None,
                    owner: None,
                    workspace: None,
                    restore: None,
                    allow_remote_clipboard_write: false,
                }
            }
            kind::SPAWN_SHELL => {
                let (cwd, size, shell) = from_json(&payload)?;
                ClientMsg::Spawn {
                    cwd,
                    size,
                    shell,
                    owner: None,
                    workspace: None,
                    restore: None,
                    allow_remote_clipboard_write: false,
                }
            }
            kind::SPAWN_OWNED => {
                let OwnedSpawn {
                    cwd,
                    size,
                    shell,
                    owner,
                    workspace,
                    restore,
                    allow_remote_clipboard_write,
                } = from_json(&payload)?;
                ClientMsg::Spawn {
                    cwd,
                    size,
                    shell,
                    owner,
                    workspace,
                    restore,
                    allow_remote_clipboard_write,
                }
            }
            kind::ATTACH => {
                let (pane_id, size, allow_remote_clipboard_write) = from_json(&payload)?;
                ClientMsg::Attach {
                    pane_id,
                    size,
                    allow_remote_clipboard_write,
                }
            }
            kind::OBSERVE => {
                let (pane_id, size) = from_json(&payload)?;
                ClientMsg::Observe { pane_id, size }
            }
            kind::INPUT => ClientMsg::Input(payload),
            kind::SEND_INPUT => {
                let (pane_id, bytes) = from_json(&payload)?;
                ClientMsg::SendInput { pane_id, bytes }
            }
            kind::AGENT_EVENT => {
                let (pane_id, pid, event) = from_json(&payload)?;
                ClientMsg::AgentEvent {
                    pane_id,
                    pid,
                    event,
                }
            }
            kind::RESIZE => ClientMsg::Resize(from_json(&payload)?),
            kind::DETACH => ClientMsg::Detach,
            kind::KILL => ClientMsg::Kill {
                pane_id: from_json(&payload)?,
            },
            kind::LIST => ClientMsg::List,
            kind::SHUTDOWN => ClientMsg::Shutdown,
            kind::LEASE => ClientMsg::Lease(from_json(&payload)?),
            kind::HANDOFF => ClientMsg::Handoff {
                exe: from_json(&payload)?,
            },
            kind::ENSURE_LOOPBACK_FORWARD => ClientMsg::EnsureLoopbackForward(from_json(&payload)?),
            kind::SPAWN_NATIVE_SSH => {
                let (cwd, size, spec) = from_json(&payload)?;
                ClientMsg::SpawnNativeSsh { cwd, size, spec }
            }
            kind::AUTH_RESPONSE => {
                let (request_id, response) = from_json(&payload)?;
                ClientMsg::AuthResponse {
                    request_id,
                    response,
                }
            }
            kind::LIST_KNOWN_HOSTS => ClientMsg::ListKnownHosts,
            kind::DELETE_KNOWN_HOST => ClientMsg::DeleteKnownHost(from_json(&payload)?),
            kind::TEST_SSH => ClientMsg::TestSsh {
                spec: from_json(&payload)?,
            },
            kind::SFTP_LIST => {
                let (pane_id, path) = from_json(&payload)?;
                ClientMsg::SftpList { pane_id, path }
            }
            kind::SFTP_OP => {
                let (pane_id, op) = from_json(&payload)?;
                ClientMsg::SftpOp { pane_id, op }
            }
            kind::SFTP_TRANSFER_START => ClientMsg::SftpTransferStart(from_json(&payload)?),
            kind::SFTP_TRANSFER_CANCEL => ClientMsg::SftpTransferCancel {
                job_id: from_json(&payload)?,
            },
            kind::SFTP_TRANSFER_LIST => ClientMsg::SftpTransferList {
                pane_id: from_json(&payload)?,
            },
            kind::QUERY_PROCS => ClientMsg::QueryProcs {
                pane_id: from_json(&payload)?,
            },
            kind::ADD_FORWARD => {
                let (pane_id, rule) = from_json(&payload)?;
                ClientMsg::AddForward { pane_id, rule }
            }
            kind::REMOVE_FORWARD => {
                let (pane_id, forward_id) = from_json(&payload)?;
                ClientMsg::RemoveForward {
                    pane_id,
                    forward_id,
                }
            }
            kind::SET_FORWARD_ENABLED => {
                let (pane_id, forward_id, enabled) = from_json(&payload)?;
                ClientMsg::SetForwardEnabled {
                    pane_id,
                    forward_id,
                    enabled,
                }
            }
            kind::LIST_FORWARDS => ClientMsg::ListForwards {
                pane_id: from_json(&payload)?,
            },
            kind::ON_WORKSPACE => ClientMsg::OnWorkspace(from_json(&payload)?),
            kind::VERSION => ClientMsg::Version,
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unknown ClientMsg kind {other}"),
                ));
            }
        })
    }

    pub fn read<R: Read>(r: &mut R) -> io::Result<Self> {
        let (k, payload) = read_frame(r)?;
        Self::from_frame(k, payload)
    }
}

impl DaemonMsg {
    pub fn encode<W: Write>(&self, w: &mut W) -> io::Result<()> {
        match self {
            DaemonMsg::Spawned { pane_id } => write_frame(w, kind::SPAWNED, &to_json(pane_id)?),
            DaemonMsg::Size(size) => write_frame(w, kind::SIZE, &to_json(size)?),
            DaemonMsg::Snapshot(bytes) => write_frame(w, kind::SNAPSHOT, bytes),
            DaemonMsg::Output(bytes) => write_frame(w, kind::OUTPUT, bytes),
            DaemonMsg::Image(frame) => write_frame(w, kind::IMAGE, frame),
            DaemonMsg::GraphicsReset => write_frame(w, kind::GRAPHICS_RESET, &[]),
            DaemonMsg::GraphicsEnd => write_frame(w, kind::GRAPHICS_END, &[]),
            DaemonMsg::GraphicsAnchor {
                alt,
                row,
                col,
                image,
                frame,
            } => {
                if frame.len() > MAX_FRAME.saturating_sub(14) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "graphics anchor exceeds MAX_FRAME",
                    ));
                }
                let mut payload = Vec::with_capacity(14 + frame.len());
                payload.push(u8::from(*alt));
                payload.extend_from_slice(&row.to_le_bytes());
                payload.extend_from_slice(&col.to_le_bytes());
                payload.push(u8::from(*image));
                payload.extend_from_slice(frame);
                write_frame(w, kind::GRAPHICS_ANCHOR, &payload)
            }
            DaemonMsg::DeleteImage(sel) => write_frame(w, kind::DELETE_IMAGE, sel),
            DaemonMsg::PlaceImage(frame) => write_frame(w, kind::PLACE_IMAGE, frame),
            DaemonMsg::ClipboardWrite(frame) => write_frame(w, kind::CLIPBOARD_WRITE, frame),
            DaemonMsg::Lease(by) => write_frame(w, kind::LEASE_HOLDER, &to_json(by)?),
            DaemonMsg::Cwd(path) => write_frame(w, kind::CWD, &to_json(path)?),
            DaemonMsg::Prompt {
                active,
                at_prompt,
                last_exit,
            } => write_frame(w, kind::PROMPT, &to_json(&(active, at_prompt, last_exit))?),
            DaemonMsg::Exited { code } => write_frame(w, kind::EXITED, &to_json(code)?),
            DaemonMsg::PaneList(list) => write_frame(w, kind::PANE_LIST, &to_json(list)?),
            DaemonMsg::InputAck { pane_id } => write_frame(w, kind::INPUT_ACK, &to_json(pane_id)?),
            DaemonMsg::RemoteContext(remote) => {
                write_frame(w, kind::REMOTE_CONTEXT, &to_json(remote)?)
            }
            DaemonMsg::Agent(agent) => write_frame(w, kind::AGENT, &to_json(agent)?),
            DaemonMsg::AgentStatus(state) => write_frame(w, kind::AGENT_STATUS, &to_json(state)?),
            DaemonMsg::LoopbackForward(forward) => {
                write_frame(w, kind::LOOPBACK_FORWARD, &to_json(forward)?)
            }
            DaemonMsg::AuthPrompt { request_id, prompt } => {
                write_frame(w, kind::AUTH_PROMPT, &to_json(&(request_id, prompt))?)
            }
            DaemonMsg::SshStatus { phase } => write_frame(w, kind::SSH_STATUS, &to_json(phase)?),
            DaemonMsg::KnownHostsList(list) => {
                write_frame(w, kind::KNOWN_HOSTS_LIST, &to_json(list)?)
            }
            DaemonMsg::SshTestResult(report) => {
                write_frame(w, kind::SSH_TEST_RESULT, &to_json(report)?)
            }
            DaemonMsg::SftpEntries(entries) => {
                write_frame(w, kind::SFTP_ENTRIES, &to_json(entries)?)
            }
            DaemonMsg::SftpOpResult(result) => {
                write_frame(w, kind::SFTP_OP_RESULT, &to_json(result)?)
            }
            DaemonMsg::SftpTransferStarted { job_id } => {
                write_frame(w, kind::SFTP_TRANSFER_STARTED, &to_json(job_id)?)
            }
            DaemonMsg::SftpTransferProgress(jobs) => {
                write_frame(w, kind::SFTP_TRANSFER_PROGRESS, &to_json(jobs)?)
            }
            DaemonMsg::ForwardList(list) => write_frame(w, kind::FORWARD_LIST, &to_json(list)?),
            DaemonMsg::Procs(procs) => write_frame(w, kind::PROCS, &to_json(procs)?),
            DaemonMsg::Version(version) => write_frame(w, kind::VERSION_REPLY, &to_json(version)?),
            DaemonMsg::Error(msg) => write_frame(w, kind::ERROR, &to_json(msg)?),
        }
    }

    pub fn from_frame(k: u8, payload: Vec<u8>) -> io::Result<Self> {
        Ok(match k {
            kind::SPAWNED => DaemonMsg::Spawned {
                pane_id: from_json(&payload)?,
            },
            kind::SIZE => DaemonMsg::Size(from_json(&payload)?),
            kind::SNAPSHOT => DaemonMsg::Snapshot(payload),
            kind::OUTPUT => DaemonMsg::Output(payload),
            kind::IMAGE => DaemonMsg::Image(payload),
            kind::GRAPHICS_RESET | kind::GRAPHICS_END => {
                if !payload.is_empty() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid graphics boundary",
                    ));
                }
                if k == kind::GRAPHICS_RESET {
                    DaemonMsg::GraphicsReset
                } else {
                    DaemonMsg::GraphicsEnd
                }
            }
            kind::GRAPHICS_ANCHOR => {
                if payload.len() < 14 || payload[0] > 1 || payload[13] > 1 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid graphics anchor",
                    ));
                }
                DaemonMsg::GraphicsAnchor {
                    alt: payload[0] != 0,
                    row: i64::from_le_bytes(payload[1..9].try_into().unwrap()),
                    col: u32::from_le_bytes(payload[9..13].try_into().unwrap()),
                    image: payload[13] != 0,
                    frame: payload[14..].to_vec(),
                }
            }
            kind::DELETE_IMAGE => DaemonMsg::DeleteImage(payload),
            kind::PLACE_IMAGE => DaemonMsg::PlaceImage(payload),
            kind::CLIPBOARD_WRITE => DaemonMsg::ClipboardWrite(payload),
            kind::LEASE_HOLDER => DaemonMsg::Lease(from_json(&payload)?),
            kind::CWD => DaemonMsg::Cwd(from_json(&payload)?),
            kind::PROMPT => {
                let (active, at_prompt, last_exit) = from_json(&payload)?;
                DaemonMsg::Prompt {
                    active,
                    at_prompt,
                    last_exit,
                }
            }
            kind::EXITED => DaemonMsg::Exited {
                code: from_json(&payload)?,
            },
            kind::PANE_LIST => DaemonMsg::PaneList(from_json(&payload)?),
            kind::INPUT_ACK => DaemonMsg::InputAck {
                pane_id: from_json(&payload)?,
            },
            kind::REMOTE_CONTEXT => DaemonMsg::RemoteContext(from_json(&payload)?),
            kind::AGENT => DaemonMsg::Agent(from_json(&payload)?),
            kind::AGENT_STATUS => DaemonMsg::AgentStatus(from_json(&payload)?),
            kind::LOOPBACK_FORWARD => DaemonMsg::LoopbackForward(from_json(&payload)?),
            kind::AUTH_PROMPT => {
                let (request_id, prompt) = from_json(&payload)?;
                DaemonMsg::AuthPrompt { request_id, prompt }
            }
            kind::SSH_STATUS => DaemonMsg::SshStatus {
                phase: from_json(&payload)?,
            },
            kind::KNOWN_HOSTS_LIST => DaemonMsg::KnownHostsList(from_json(&payload)?),
            kind::SSH_TEST_RESULT => DaemonMsg::SshTestResult(from_json(&payload)?),
            kind::SFTP_ENTRIES => DaemonMsg::SftpEntries(from_json(&payload)?),
            kind::SFTP_OP_RESULT => DaemonMsg::SftpOpResult(from_json(&payload)?),
            kind::SFTP_TRANSFER_STARTED => DaemonMsg::SftpTransferStarted {
                job_id: from_json(&payload)?,
            },
            kind::SFTP_TRANSFER_PROGRESS => DaemonMsg::SftpTransferProgress(from_json(&payload)?),
            kind::FORWARD_LIST => DaemonMsg::ForwardList(from_json(&payload)?),
            kind::PROCS => DaemonMsg::Procs(from_json(&payload)?),
            kind::VERSION_REPLY => DaemonMsg::Version(from_json(&payload)?),
            kind::ERROR => DaemonMsg::Error(from_json(&payload)?),
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unknown DaemonMsg kind {other}"),
                ));
            }
        })
    }

    pub fn read<R: Read>(r: &mut R) -> io::Result<Self> {
        let (k, payload) = read_frame(r)?;
        Self::from_frame(k, payload)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn graphics_snapshot_frames_are_length_checked() {
        assert_eq!(PROTOCOL_VERSION, 7);
        for kind in [kind::GRAPHICS_RESET, kind::GRAPHICS_END] {
            assert!(DaemonMsg::from_frame(kind, vec![1]).is_err());
        }
        for len in 0..14 {
            assert!(DaemonMsg::from_frame(kind::GRAPHICS_ANCHOR, vec![0; len]).is_err());
        }
        let mut bad = vec![0; 14];
        bad[13] = 2;
        assert!(DaemonMsg::from_frame(kind::GRAPHICS_ANCHOR, bad).is_err());
        let msg = DaemonMsg::GraphicsAnchor {
            alt: false,
            row: -1,
            col: 0,
            image: true,
            frame: vec![0; MAX_FRAME - 13],
        };
        assert!(msg.encode(&mut Vec::new()).is_err());
    }

    const SIZE: WinSize = WinSize {
        cols: 80,
        rows: 24,
        cell_w: 8,
        cell_h: 17,
    };

    #[test]
    fn full_session_round_trips_over_a_real_duplex_stream() {
        use std::io::Write;
        use std::net::{TcpListener, TcpStream};
        use std::thread;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let client_msgs = vec![
            ClientMsg::Spawn {
                cwd: Some(PathBuf::from("/work")),
                size: SIZE,
                shell: None,
                owner: None,
                workspace: None,
                restore: None,
                allow_remote_clipboard_write: false,
            },
            ClientMsg::Resize(SIZE),
            ClientMsg::Input(vec![b'l', b's', b'\r']),
            ClientMsg::Detach,
        ];
        let daemon_msgs = vec![
            DaemonMsg::Spawned { pane_id: 9 },
            DaemonMsg::Snapshot(vec![0x1b, b'[', b'2', b'J']),
            DaemonMsg::Output(b"hello\r\n".to_vec()),
            DaemonMsg::Image(vec![0xaa, 0xbb]),
            DaemonMsg::GraphicsReset,
            DaemonMsg::GraphicsAnchor {
                alt: true,
                row: -42,
                col: 7,
                image: false,
                frame: vec![1, 2],
            },
            DaemonMsg::GraphicsEnd,
            DaemonMsg::PlaceImage(vec![7, 0, 0, 0]),
            DaemonMsg::DeleteImage(vec![b'A', 0, 0, 0, 0, 0, 0, 0, 0]),
            DaemonMsg::ClipboardWrite(vec![1, 2, 3, 4]),
            DaemonMsg::Prompt {
                active: true,
                at_prompt: true,
                last_exit: Some(0),
            },
            DaemonMsg::Exited { code: Some(0) },
        ];

        let expect_from_client = client_msgs.clone();
        let reply_with = daemon_msgs.clone();
        let daemon = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let got: Vec<ClientMsg> = (0..expect_from_client.len())
                .map(|_| ClientMsg::read(&mut sock).unwrap())
                .collect();
            for m in &reply_with {
                m.encode(&mut sock).unwrap();
            }
            sock.flush().unwrap();
            got
        });

        let mut sock = TcpStream::connect(addr).unwrap();
        for m in &client_msgs {
            m.encode(&mut sock).unwrap();
        }
        sock.flush().unwrap();
        let got_from_daemon: Vec<DaemonMsg> = (0..daemon_msgs.len())
            .map(|_| DaemonMsg::read(&mut sock).unwrap())
            .collect();

        let got_from_client = daemon.join().unwrap();
        assert_eq!(got_from_client, client_msgs, "daemon decoded client stream");
        assert_eq!(got_from_daemon, daemon_msgs, "client decoded daemon stream");
    }

    #[test]
    fn client_roundtrip() {
        let msgs = vec![
            ClientMsg::Lease(LeaseRequest::Take {
                size: SIZE,
                by: "phone".into(),
            }),
            ClientMsg::Lease(LeaseRequest::Release),
            ClientMsg::Lease(LeaseRequest::Watch),
            ClientMsg::Lease(LeaseRequest::TakeBack),
            ClientMsg::Spawn {
                cwd: Some(PathBuf::from("/tmp/x")),
                size: SIZE,
                shell: None,
                owner: None,
                workspace: None,
                restore: None,
                allow_remote_clipboard_write: false,
            },
            ClientMsg::Spawn {
                cwd: None,
                size: SIZE,
                shell: None,
                owner: None,
                workspace: None,
                restore: None,
                allow_remote_clipboard_write: false,
            },
            ClientMsg::Spawn {
                cwd: Some(PathBuf::from("/tmp/x")),
                size: SIZE,
                shell: Some(ShellSpec {
                    program: "wsl.exe".into(),
                    args: vec!["--distribution".into(), "Ubuntu".into()],
                    args_are_tty7_defaults: true,
                }),
                owner: None,
                workspace: None,
                restore: None,
                allow_remote_clipboard_write: false,
            },
            ClientMsg::Spawn {
                cwd: Some(PathBuf::from("/tmp/x")),
                size: SIZE,
                shell: None,
                owner: Some("bda10e44-02de-44a0-8412-ec1cda2b5f5b".into()),
                workspace: None,
                restore: None,
                allow_remote_clipboard_write: false,
            },
            ClientMsg::Spawn {
                cwd: Some(PathBuf::from("/tmp/x")),
                size: SIZE,
                shell: None,
                owner: None,
                workspace: Some("ws-main".into()),
                restore: None,
                allow_remote_clipboard_write: true,
            },
            ClientMsg::Observe {
                pane_id: 42,
                size: SIZE,
            },
            ClientMsg::Attach {
                pane_id: 42,
                size: SIZE,
                allow_remote_clipboard_write: true,
            },
            ClientMsg::Input(vec![0x1b, b'[', b'A', 0, 255]),
            ClientMsg::SendInput {
                pane_id: 42,
                bytes: vec![b'l', b's', b'\r', 0, 255],
            },
            ClientMsg::SendInput {
                pane_id: 7,
                bytes: Vec::new(),
            },
            ClientMsg::AgentEvent {
                pane_id: 7,
                pid: 4242,
                event: r#"{"v":1,"agent":"claude","event":"stop"}"#.into(),
            },
            ClientMsg::Resize(SIZE),
            ClientMsg::Detach,
            ClientMsg::Kill { pane_id: 7 },
            ClientMsg::List,
            ClientMsg::Shutdown,
            ClientMsg::EnsureLoopbackForward(LoopbackForwardRequest {
                pane_id: 7,
                remote_host: "127.0.0.1".into(),
                remote_port: 3000,
            }),
            ClientMsg::ListKnownHosts,
            ClientMsg::DeleteKnownHost(KnownHostId {
                host: "example.com".into(),
                key_type: "ssh-ed25519".into(),
                keyblob: "AAAAC3Nz".into(),
            }),
            ClientMsg::SftpList {
                pane_id: 4,
                path: "/home/deploy/项目".into(),
            },
            ClientMsg::SftpOp {
                pane_id: 4,
                op: SftpOp::Mkdir {
                    path: "/tmp/new dir".into(),
                },
            },
            ClientMsg::SftpOp {
                pane_id: 4,
                op: SftpOp::Rename {
                    from: "/a".into(),
                    to: "/b".into(),
                },
            },
            ClientMsg::SftpOp {
                pane_id: 4,
                op: SftpOp::Chmod {
                    path: "/x".into(),
                    mode: 0o755,
                },
            },
            ClientMsg::SftpOp {
                pane_id: 4,
                op: SftpOp::Readlink {
                    path: "/link".into(),
                },
            },
            ClientMsg::SftpOp {
                pane_id: 4,
                op: SftpOp::Realpath { path: ".".into() },
            },
            ClientMsg::SftpOp {
                pane_id: 4,
                op: SftpOp::ReadFile {
                    path: "/etc/nginx/nginx.conf".into(),
                    max_bytes: 4 * 1024 * 1024,
                },
            },
            ClientMsg::SftpOp {
                pane_id: 4,
                op: SftpOp::WriteFile {
                    path: "/home/deploy/笔记.md".into(),
                    bytes: vec![0x00, 0xff, b'h', b'i'],
                },
            },
            ClientMsg::SftpTransferStart(SftpTransferSpec {
                pane_id: 4,
                kind: SftpTransferKind::Upload,
                local: PathBuf::from("/local/f"),
                remote: "/remote/f".into(),
                recursive: true,
            }),
            ClientMsg::SftpTransferCancel { job_id: 9 },
            ClientMsg::SftpTransferList { pane_id: 4 },
            ClientMsg::AddForward {
                pane_id: 7,
                rule: SshForwardRule {
                    kind: SshForwardKind::Local,
                    bind_host: "127.0.0.1".into(),
                    bind_port: 8080,
                    target_host: "10.0.0.5".into(),
                    target_port: 80,
                    description: Some("web".into()),
                    enabled: true,
                },
            },
            ClientMsg::AddForward {
                pane_id: 7,
                rule: SshForwardRule {
                    kind: SshForwardKind::Dynamic,
                    bind_host: "127.0.0.1".into(),
                    bind_port: 1080,
                    target_host: String::new(),
                    target_port: 0,
                    description: None,
                    enabled: false,
                },
            },
            ClientMsg::RemoveForward {
                pane_id: 7,
                forward_id: 3,
            },
            ClientMsg::SetForwardEnabled {
                pane_id: 7,
                forward_id: 3,
                enabled: false,
            },
            ClientMsg::ListForwards { pane_id: 7 },
            ClientMsg::Version,
        ];
        let mut buf = Vec::new();
        for m in &msgs {
            m.encode(&mut buf).unwrap();
        }
        let mut cursor = std::io::Cursor::new(buf);
        for m in &msgs {
            assert_eq!(*m, ClientMsg::read(&mut cursor).unwrap());
        }
    }

    #[test]
    fn daemon_roundtrip() {
        let msgs = vec![
            DaemonMsg::Spawned { pane_id: 1 },
            DaemonMsg::Lease(Some("Thomas's iPhone".into())),
            DaemonMsg::Lease(None),
            DaemonMsg::Size(SIZE),
            DaemonMsg::Snapshot(vec![1, 2, 3, 0, 255]),
            DaemonMsg::Output((0u8..=255).collect()),
            DaemonMsg::Cwd(PathBuf::from("/home/u/dev")),
            DaemonMsg::Prompt {
                active: true,
                at_prompt: false,
                last_exit: Some(130),
            },
            DaemonMsg::Exited { code: Some(0) },
            DaemonMsg::Exited { code: None },
            DaemonMsg::PaneList(vec![
                PaneInfo {
                    pane_id: 3,
                    cwd: Some(PathBuf::from("/x")),
                    title: "zsh".into(),
                    osc_title: Some("user@host:~/x".into()),
                    alive: true,
                    owner: None,
                },
                PaneInfo {
                    pane_id: 4,
                    cwd: None,
                    title: String::new(),
                    osc_title: None,
                    alive: true,
                    owner: Some("ffe038d0-9ad6-40c0-815d-1fcc43c17ec0".into()),
                },
            ]),
            DaemonMsg::InputAck { pane_id: 42 },
            DaemonMsg::RemoteContext(Some(RemoteContext {
                kind: RemoteKind::Ssh,
                argv: vec!["ssh".into(), "-p".into(), "2222".into(), "dev".into()],
                target: "dev".into(),
            })),
            DaemonMsg::RemoteContext(Some(RemoteContext {
                kind: RemoteKind::Wsl,
                argv: Vec::new(),
                target: "Ubuntu-24.04".into(),
            })),
            DaemonMsg::RemoteContext(None),
            DaemonMsg::Agent(Some(crate::core::cli_agent::CLIAgent::Claude)),
            DaemonMsg::Agent(Some(crate::core::cli_agent::CLIAgent::Codex)),
            DaemonMsg::Agent(None),
            DaemonMsg::AgentStatus(Some(crate::core::cli_agent::AgentSessionState {
                status: crate::core::cli_agent::AgentStatus::Waiting,
                message: Some("Claude needs your permission to use Bash".into()),
                session_id: Some("abc-123".into()),
                launch_argv: Some(vec![
                    "claude".into(),
                    "--dangerously-skip-permissions".into(),
                ]),
                rich: true,
                cwd: Some("/repo/.claude/worktrees/fix-x".into()),
                activity: 12,
                turns: 4,
                inferred: false,
                readout: Default::default(),
                since_ms: Some(1_760_000_000_000),
                prompt: Some(crate::core::cli_agent::AgentPrompt {
                    id: "toolu_1".into(),
                    kind: crate::core::cli_agent::AgentPromptKind::Permission {
                        tool: "Bash".into(),
                        summary: "cargo test".into(),
                        detail: Some("Run the tests".into()),
                    },
                }),
            })),
            DaemonMsg::AgentStatus(None),
            DaemonMsg::LoopbackForward(LoopbackForward { local_port: 49152 }),
            DaemonMsg::KnownHostsList(vec![KnownHostEntry {
                host: "example.com".into(),
                marker: Some("@revoked".into()),
                key_type: "ssh-ed25519".into(),
                fingerprint_sha256: "SHA256:abc".into(),
                id: KnownHostId {
                    host: "example.com".into(),
                    key_type: "ssh-ed25519".into(),
                    keyblob: "AAAAC3Nz".into(),
                },
            }]),
            DaemonMsg::SshTestResult(SshTestReport::Authenticated { elapsed_ms: 640 }),
            DaemonMsg::SshTestResult(SshTestReport::NeedsInput {
                need: SshTestNeed::HostKeyDecision,
                elapsed_ms: 91,
            }),
            DaemonMsg::SshTestResult(SshTestReport::Failed {
                reason: "connect to 10.0.0.5:2222 failed: Connection refused".into(),
            }),
            DaemonMsg::SftpEntries(vec![
                SftpEntry {
                    name: "src".into(),
                    kind: SftpEntryKind::Dir,
                    size: 4096,
                    mtime: 1_700_000_000,
                    permissions: 0o40755,
                    target_is_dir: false,
                },
                SftpEntry {
                    name: "链接".into(),
                    kind: SftpEntryKind::Symlink,
                    size: 0,
                    mtime: 0,
                    permissions: 0o120777,
                    target_is_dir: true,
                },
            ]),
            DaemonMsg::SftpOpResult(SftpOpResult::Done),
            DaemonMsg::SftpOpResult(SftpOpResult::Link("/target/path".into())),
            DaemonMsg::SftpOpResult(SftpOpResult::Error("permission denied".into())),
            DaemonMsg::SftpOpResult(SftpOpResult::Stat(SftpEntry {
                name: "file".into(),
                kind: SftpEntryKind::File,
                size: 12,
                mtime: 5,
                permissions: 0o100644,
                target_is_dir: false,
            })),
            DaemonMsg::SftpOpResult(SftpOpResult::File {
                entry: SftpEntry {
                    name: "nginx.conf".into(),
                    kind: SftpEntryKind::File,
                    size: 4,
                    mtime: 1_700_000_000,
                    permissions: 0o100644,
                    target_is_dir: false,
                },
                bytes: vec![0x00, 0xff, 0x80, b'!'],
            }),
            DaemonMsg::SftpTransferStarted { job_id: 3 },
            DaemonMsg::SftpTransferProgress(vec![SftpJobProgress {
                job_id: 3,
                pane_id: 4,
                kind: SftpTransferKind::Download,
                state: SftpJobState::Running,
                current: "big.iso".into(),
                bytes_done: 1024,
                bytes_total: 4096,
                error: None,
                local: "/local".into(),
                remote: "/remote".into(),
            }]),
            DaemonMsg::ForwardList(vec![
                ManagedForward {
                    id: 1,
                    pane_id: 7,
                    kind: SshForwardKind::Local,
                    bind_host: "127.0.0.1".into(),
                    bind_port: 8080,
                    target_host: "10.0.0.5".into(),
                    target_port: 80,
                    description: Some("web".into()),
                    status: ForwardStatus::Listening,
                    enabled: true,
                },
                ManagedForward {
                    id: 2,
                    pane_id: 7,
                    kind: SshForwardKind::Remote,
                    bind_host: "0.0.0.0".into(),
                    bind_port: 9000,
                    target_host: "127.0.0.1".into(),
                    target_port: 3000,
                    description: None,
                    status: ForwardStatus::Error("bind refused".into()),
                    enabled: false,
                },
            ]),
            DaemonMsg::Version(DaemonVersion {
                protocol: PROTOCOL_VERSION,
                build: "0.15.0".into(),
                features: vec!["control".into(), "host-rpc".into()],
                instance: "inst-a".into(),
            }),
            DaemonMsg::Version(DaemonVersion {
                protocol: PROTOCOL_VERSION,
                build: "0.15.0".into(),
                features: Vec::new(),
                instance: String::new(),
            }),
            DaemonMsg::Error("nope".into()),
        ];
        let mut buf = Vec::new();
        for m in &msgs {
            m.encode(&mut buf).unwrap();
        }
        let mut cursor = std::io::Cursor::new(buf);
        for m in &msgs {
            assert_eq!(*m, DaemonMsg::read(&mut cursor).unwrap());
        }
    }

    #[test]
    fn default_spawn_stays_wire_compatible_with_old_daemons() {
        let msg = ClientMsg::Spawn {
            cwd: Some(PathBuf::from("/work")),
            size: SIZE,
            shell: None,
            owner: None,
            workspace: None,
            restore: None,
            allow_remote_clipboard_write: false,
        };
        let mut buf = Vec::new();
        msg.encode(&mut buf).unwrap();
        let (k, payload) = read_frame(&mut std::io::Cursor::new(&buf)).unwrap();
        assert_eq!(k, kind::SPAWN, "default spawn must use the legacy kind");
        let (cwd, size): (Option<PathBuf>, WinSize) = serde_json::from_slice(&payload).unwrap();
        assert_eq!(cwd, Some(PathBuf::from("/work")));
        assert_eq!(size, SIZE);

        let legacy = serde_json::to_vec(&(Some(PathBuf::from("/old")), SIZE)).unwrap();
        let decoded = ClientMsg::from_frame(kind::SPAWN, legacy).unwrap();
        assert_eq!(
            decoded,
            ClientMsg::Spawn {
                cwd: Some(PathBuf::from("/old")),
                size: SIZE,
                shell: None,
                owner: None,
                workspace: None,
                restore: None,
                allow_remote_clipboard_write: false,
            }
        );
    }

    #[test]
    fn explicit_shell_spawn_uses_shell_kind() {
        let shell = ShellSpec {
            program: "fish".to_string(),
            args: vec!["-l".to_string()],
            args_are_tty7_defaults: true,
        };
        let msg = ClientMsg::Spawn {
            cwd: Some(PathBuf::from("/work")),
            size: SIZE,
            shell: Some(shell.clone()),
            owner: None,
            workspace: None,
            restore: None,
            allow_remote_clipboard_write: false,
        };
        let mut buf = Vec::new();
        msg.encode(&mut buf).unwrap();
        let (k, payload) = read_frame(&mut std::io::Cursor::new(&buf)).unwrap();
        assert_eq!(k, kind::SPAWN_SHELL);
        let decoded = ClientMsg::from_frame(k, payload).unwrap();
        assert_eq!(
            decoded,
            ClientMsg::Spawn {
                cwd: Some(PathBuf::from("/work")),
                size: SIZE,
                shell: Some(shell),
                owner: None,
                workspace: None,
                restore: None,
                allow_remote_clipboard_write: false,
            }
        );
    }

    #[test]
    fn owned_spawn_uses_the_owned_kind_and_round_trips() {
        let msg = ClientMsg::Spawn {
            cwd: Some(PathBuf::from("/work")),
            size: SIZE,
            shell: Some(ShellSpec {
                program: "fish".into(),
                args: vec!["-l".into()],
                args_are_tty7_defaults: false,
            }),
            owner: Some("bda10e44-02de-44a0-8412-ec1cda2b5f5b".into()),
            workspace: Some("ws-7".into()),
            restore: None,
            allow_remote_clipboard_write: true,
        };
        let mut buf = Vec::new();
        msg.encode(&mut buf).unwrap();
        let (k, payload) = read_frame(&mut std::io::Cursor::new(&buf)).unwrap();
        assert_eq!(k, kind::SPAWN_OWNED);
        assert_eq!(ClientMsg::from_frame(k, payload).unwrap(), msg);
    }

    #[test]
    fn owned_spawn_payload_tolerates_unknown_and_missing_fields() {
        let payload = serde_json::to_vec(&serde_json::json!({
            "size": {"cols": 80, "rows": 24, "cell_w": 8, "cell_h": 17},
            "some_future_field": true,
        }))
        .unwrap();
        let decoded = ClientMsg::from_frame(kind::SPAWN_OWNED, payload).unwrap();
        assert_eq!(
            decoded,
            ClientMsg::Spawn {
                cwd: None,
                size: WinSize {
                    cols: 80,
                    rows: 24,
                    cell_w: 8,
                    cell_h: 17
                },
                shell: None,
                owner: None,
                workspace: None,
                restore: None,
                allow_remote_clipboard_write: false,
            }
        );
    }

    #[test]
    fn a_workspace_spawn_uses_the_owned_kind_and_round_trips() {
        let msg = ClientMsg::Spawn {
            cwd: None,
            size: SIZE,
            shell: None,
            owner: None,
            workspace: Some("ws-main".into()),
            restore: None,
            allow_remote_clipboard_write: true,
        };
        let mut buf = Vec::new();
        msg.encode(&mut buf).unwrap();
        let (k, payload) = read_frame(&mut std::io::Cursor::new(&buf)).unwrap();
        assert_eq!(
            k,
            kind::SPAWN_OWNED,
            "a workspace-tagged spawn must not ride the legacy kinds, which drop the field"
        );
        assert_eq!(ClientMsg::from_frame(k, payload).unwrap(), msg);
    }

    #[test]
    fn observe_uses_its_own_kind_and_round_trips() {
        let msg = ClientMsg::Observe {
            pane_id: 42,
            size: SIZE,
        };
        let mut buf = Vec::new();
        msg.encode(&mut buf).unwrap();
        let (k, payload) = read_frame(&mut std::io::Cursor::new(&buf)).unwrap();
        assert_eq!(k, kind::OBSERVE);
        assert_ne!(k, kind::ATTACH, "observing must never preempt an attach");
        assert_eq!(ClientMsg::from_frame(k, payload).unwrap(), msg);
    }

    #[test]
    fn pane_info_owner_defaults_for_old_daemons() {
        let old = serde_json::json!({"pane_id": 3, "title": "zsh", "alive": true});
        let info: PaneInfo = serde_json::from_value(old).unwrap();
        assert_eq!(info.owner, None);
        assert!(info.alive);
    }

    #[test]
    fn frame_edges() {
        let mut buf = Vec::new();
        write_frame(&mut buf, 3, &[]).unwrap();
        let mut cursor = std::io::Cursor::new(&buf);
        assert_eq!(read_frame(&mut cursor).unwrap(), (3, vec![]));

        let mut bad = Vec::new();
        bad.extend_from_slice(&(u32::MAX).to_le_bytes());
        bad.push(3);
        let mut cursor = std::io::Cursor::new(&bad);
        assert!(read_frame(&mut cursor).is_err());
    }

    #[test]
    fn write_frame_rejects_oversize_payload() {
        let oversize = vec![0u8; MAX_FRAME + 1];
        let mut buf = Vec::new();
        assert!(write_frame(&mut buf, 3, &oversize).is_err());
        assert!(buf.is_empty());
    }

    /// The pane socket has `TCP_NODELAY` set, so a write is a segment and a
    /// segment is a wakeup on the far side. A frame must therefore cost one
    /// write, not one for the length, one for the kind and one for the payload
    /// (issue #713) — at flood rates that difference is tens of thousands of
    /// syscalls a second on each end.
    #[test]
    fn a_frame_is_one_write_on_a_vectored_writer() {
        #[derive(Default)]
        struct Counting {
            writes: usize,
            bytes: Vec<u8>,
        }
        impl Write for Counting {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.writes += 1;
                self.bytes.extend_from_slice(buf);
                Ok(buf.len())
            }
            fn write_vectored(&mut self, bufs: &[io::IoSlice<'_>]) -> io::Result<usize> {
                self.writes += 1;
                let mut n = 0;
                for b in bufs {
                    self.bytes.extend_from_slice(b);
                    n += b.len();
                }
                Ok(n)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let mut w = Counting::default();
        write_frame(&mut w, kind::OUTPUT, b"a chunk of pty output").expect("write the frame");
        assert_eq!(w.writes, 1, "one frame must cost one write");

        // An empty payload is a frame too — the header still has to land, and
        // the empty second slice must not spin the loop.
        let mut empty = Counting::default();
        write_frame(&mut empty, kind::DETACH, &[]).expect("write the empty frame");
        assert_eq!(empty.writes, 1);

        // Whatever the write count, the bytes on the wire are unchanged: a
        // `read_frame` over them gives back exactly what went in.
        let mut cursor = io::Cursor::new(w.bytes);
        assert_eq!(
            read_frame(&mut cursor).expect("read it back"),
            (kind::OUTPUT, b"a chunk of pty output".to_vec())
        );
    }

    #[test]
    fn from_frame_rejects_unknown_kind() {
        assert!(ClientMsg::from_frame(99, vec![]).is_err());
        assert!(DaemonMsg::from_frame(99, vec![]).is_err());
    }

    #[test]
    fn take_frame_is_resumable_and_mirrors_read_frame() {
        let mut wire = Vec::new();
        write_frame(&mut wire, 3, b"hello").unwrap();
        write_frame(&mut wire, 9, &[]).unwrap();

        let mut buf = Vec::new();
        let mut got = Vec::new();
        for &b in &wire {
            buf.push(b);
            while let Some(frame) = take_frame(&mut buf).unwrap() {
                got.push(frame);
            }
        }
        assert_eq!(got, vec![(3, b"hello".to_vec()), (9, vec![])]);
        assert!(buf.is_empty(), "nothing left over after both frames");

        let mut buf = Vec::new();
        write_frame(&mut buf, 3, b"done").unwrap();
        buf.extend_from_slice(&10u32.to_le_bytes());
        assert_eq!(take_frame(&mut buf).unwrap(), Some((3, b"done".to_vec())));
        assert_eq!(take_frame(&mut buf).unwrap(), None);
        assert_eq!(buf, 10u32.to_le_bytes());

        let mut bad = (u32::MAX).to_le_bytes().to_vec();
        bad.push(3);
        assert!(take_frame(&mut bad).is_err());
    }

    #[test]
    fn read_frame_on_truncated_frame_is_an_error() {
        let mut cut = std::io::Cursor::new(5u32.to_le_bytes().to_vec());
        assert_eq!(
            read_frame(&mut cut).unwrap_err().kind(),
            std::io::ErrorKind::UnexpectedEof
        );

        let mut buf = Vec::new();
        buf.extend_from_slice(&10u32.to_le_bytes());
        buf.push(3);
        buf.extend_from_slice(b"only4");
        let mut cut = std::io::Cursor::new(buf);
        assert_eq!(
            read_frame(&mut cut).unwrap_err().kind(),
            std::io::ErrorKind::UnexpectedEof
        );
    }

    #[test]
    fn from_frame_rejects_malformed_json_payloads() {
        assert!(ClientMsg::from_frame(kind::SPAWN, b"not json".to_vec()).is_err());
        assert!(DaemonMsg::from_frame(kind::PANE_LIST, b"{oops".to_vec()).is_err());
    }

    #[test]
    fn read_frame_on_empty_input_is_eof() {
        let mut empty = std::io::Cursor::new(Vec::<u8>::new());
        let err = read_frame(&mut empty).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof);
        let mut empty2 = std::io::Cursor::new(Vec::<u8>::new());
        assert!(ClientMsg::read(&mut empty2).is_err());
    }

    /// The port probe's verdict travels over the same wire as the ports, and
    /// the two ends of that wire are regularly different builds: a remote
    /// workspace's panes are answered for by whatever `tty7-server` is
    /// installed on the peer. An older one says nothing about the probe, and
    /// its silence has to read as "this list is the whole answer" rather than
    /// failing the frame or, worse, arriving as a doubt the panel then shows.
    #[test]
    fn a_procs_answer_without_a_probe_verdict_is_a_complete_one() {
        let old = r#"{"procs":[],"ports":[{"port":3000,"pid":7,"name":"node"}]}"#;
        let procs: PaneProcs = serde_json::from_str(old).unwrap();
        assert_eq!(procs.probe, PortProbe::Ok);
        assert!(procs.probe.is_ok());
        assert_eq!(procs.ports[0].addr, "");

        for probe in [
            PortProbe::Ok,
            PortProbe::Restricted,
            PortProbe::Unavailable("lsof: not found".into()),
        ] {
            let wire = serde_json::to_string(&PaneProcs {
                probe: probe.clone(),
                ..Default::default()
            })
            .unwrap();
            let back: PaneProcs = serde_json::from_str(&wire).unwrap();
            assert_eq!(back.probe, probe, "round trip through {wire}");
        }
    }

    #[test]
    fn pane_info_deserializes_with_defaults() {
        let info: PaneInfo = serde_json::from_str(r#"{"pane_id": 5, "alive": true}"#).unwrap();
        assert_eq!(info.pane_id, 5);
        assert!(info.alive);
        assert_eq!(info.cwd, None);
        assert_eq!(info.title, "");
    }

    /// The reason `previously_known_as` is a field and not a variant: this
    /// prompt is decoded by whatever GUI or `tty7-server` is at the other end,
    /// and one of them is regularly older than the build that sent it. A
    /// missing field defaults; an unknown variant would fail the whole frame.
    #[test]
    fn an_unknown_host_prompt_from_an_older_peer_still_decodes() {
        let prompt: AuthPromptKind = serde_json::from_str(
            r#"{"HostKeyUnknown":{"host":"h","port":22,"algorithm":"ssh-ed25519","fingerprint_sha256":"SHA256:x"}}"#,
        )
        .unwrap();
        assert_eq!(
            prompt,
            AuthPromptKind::HostKeyUnknown {
                host: "h".into(),
                port: 22,
                algorithm: "ssh-ed25519".into(),
                fingerprint_sha256: "SHA256:x".into(),
                previously_known_as: None,
            }
        );
    }

    fn sample_native_spec() -> NativeSshSpec {
        let mut passphrases = std::collections::HashMap::new();
        passphrases.insert("~/.ssh/id_ed25519".to_string(), "topsecret".to_string());
        NativeSshSpec {
            host: "example.com".into(),
            port: 2222,
            user: "deploy".into(),
            auth_mode: SshAuthMode::Auto,
            identity_files: vec!["~/.ssh/id_ed25519".into()],
            agent_forward: true,
            password: Some("hunter2".into()),
            key_passphrases: Some(passphrases),
            proxy: SshProxy::Socks {
                host: "127.0.0.1".into(),
                port: 1080,
            },
            jump: Some(Box::new(NativeSshSpec {
                host: "bastion".into(),
                port: 22,
                user: "jump".into(),
                auth_mode: SshAuthMode::Agent,
                identity_files: vec![],
                agent_forward: false,
                password: Some("jumppass".into()),
                key_passphrases: None,
                proxy: SshProxy::None,
                jump: None,
                forwards: vec![],
                keepalive_interval_s: None,
                keepalive_count_max: None,
                connect_timeout_s: None,
                algorithms: SshAlgorithms::default(),
                x11: false,
                term: "xterm-256color".into(),
                verify_host_keys: true,
                skip_banner: false,
                shell_integration: true,
                remote_clipboard_write: false,
                login_script: vec![],
                display_name: None,
                profile_id: None,
            })),
            forwards: vec![SshForwardRule {
                kind: SshForwardKind::Local,
                bind_host: "127.0.0.1".into(),
                bind_port: 8000,
                target_host: "127.0.0.1".into(),
                target_port: 80,
                description: Some("web".into()),
                enabled: true,
            }],
            keepalive_interval_s: Some(30),
            keepalive_count_max: Some(3),
            connect_timeout_s: Some(20),
            algorithms: SshAlgorithms {
                cipher: vec!["aes256-ctr".into()],
                ..Default::default()
            },
            x11: true,
            term: "xterm-256color".into(),
            verify_host_keys: true,
            skip_banner: false,
            shell_integration: true,
            remote_clipboard_write: true,
            login_script: vec!["tmux attach".into()],
            display_name: Some("prod-web".into()),
            profile_id: Some("uuid-1".into()),
        }
    }

    #[test]
    fn native_ssh_spec_serde_round_trips() {
        let spec = sample_native_spec();
        let json = serde_json::to_string(&spec).unwrap();
        let back: NativeSshSpec = serde_json::from_str(&json).unwrap();
        assert_eq!(spec, back);
    }

    #[test]
    fn native_ssh_spec_tolerates_minimal_json() {
        let spec: NativeSshSpec =
            serde_json::from_str(r#"{"host":"h","port":22,"user":"u","auth_mode":"auto"}"#)
                .unwrap();
        assert_eq!(spec.term, "xterm-256color");
        assert!(spec.verify_host_keys);
        assert!(spec.shell_integration);
        assert_eq!(spec.password, None);
        assert!(spec.jump.is_none());
    }

    #[test]
    fn secrets_are_redacted_in_debug_output() {
        let spec = sample_native_spec();
        let dbg = format!("{spec:?}");
        assert!(!dbg.contains("hunter2"), "password leaked: {dbg}");
        assert!(!dbg.contains("topsecret"), "passphrase leaked: {dbg}");
        assert!(!dbg.contains("jumppass"), "jump password leaked: {dbg}");
        assert!(dbg.contains("<redacted>"));

        assert_eq!(
            format!("{:?}", AuthResponse::Secret("pw".into())),
            "Secret(<redacted>)"
        );
        assert_eq!(
            format!("{:?}", AuthResponse::Secrets(vec!["a".into(), "b".into()])),
            "Secrets(<2 redacted>)"
        );
    }

    #[test]
    fn without_secrets_strips_password_and_passphrases_recursively() {
        let clean = sample_native_spec().without_secrets();
        assert_eq!(clean.password, None);
        assert!(clean.key_passphrases.is_none());
        assert_eq!(clean.jump.as_ref().unwrap().password, None);
        assert_eq!(clean.host, "example.com");
        assert_eq!(clean.login_script, vec!["tmux attach".to_string()]);
    }

    #[test]
    fn on_workspace_roundtrip() {
        let ws = crate::core::session::WorkspaceId::new();
        let spec = Box::new(sample_native_spec().without_secrets());
        let ops = vec![
            WorkspaceOp::EnsureLoopback {
                remote_host: "127.0.0.1".into(),
                remote_port: 3000,
            },
            WorkspaceOp::AddForward {
                rule: SshForwardRule {
                    kind: SshForwardKind::Local,
                    bind_host: "127.0.0.1".into(),
                    bind_port: 0,
                    target_host: "127.0.0.1".into(),
                    target_port: 5432,
                    description: Some("db".into()),
                    enabled: true,
                },
            },
            WorkspaceOp::RemoveForward { forward_id: 4 },
            WorkspaceOp::SetForwardEnabled {
                forward_id: 4,
                enabled: true,
            },
            WorkspaceOp::ListForwards,
            WorkspaceOp::TeardownForwards,
            WorkspaceOp::SftpList {
                path: "/home/me".into(),
            },
            WorkspaceOp::SftpOp {
                op: SftpOp::Realpath { path: ".".into() },
            },
            WorkspaceOp::SftpTransferStart {
                spec: SftpTransferSpec {
                    pane_id: 0,
                    kind: SftpTransferKind::Download,
                    local: PathBuf::from("/local/f"),
                    remote: "/remote/f".into(),
                    recursive: false,
                },
            },
            WorkspaceOp::SftpTransferList,
        ];
        let msgs: Vec<ClientMsg> = ops
            .into_iter()
            .map(|op| {
                ClientMsg::OnWorkspace(Box::new(WorkspaceRequest {
                    workspace: ws,
                    spec: spec.clone(),
                    view_pane: 12,
                    op,
                }))
            })
            .collect();
        let mut buf = Vec::new();
        for m in &msgs {
            m.encode(&mut buf).unwrap();
        }
        let mut cursor = std::io::Cursor::new(buf);
        for m in &msgs {
            assert_eq!(*m, ClientMsg::read(&mut cursor).unwrap());
        }
    }

    #[test]
    fn native_ssh_messages_round_trip() {
        let client_msgs = vec![
            ClientMsg::SpawnNativeSsh {
                cwd: Some(PathBuf::from("/work")),
                size: SIZE,
                spec: Box::new(sample_native_spec()),
            },
            ClientMsg::AuthResponse {
                request_id: 7,
                response: AuthResponse::Secret("pw".into()),
            },
            ClientMsg::AuthResponse {
                request_id: 8,
                response: AuthResponse::HostKeyDecision {
                    accept: true,
                    remember: true,
                },
            },
            ClientMsg::TestSsh {
                spec: Box::new(sample_native_spec()),
            },
        ];
        let mut buf = Vec::new();
        for m in &client_msgs {
            m.encode(&mut buf).unwrap();
        }
        let mut cur = std::io::Cursor::new(buf);
        for m in &client_msgs {
            assert_eq!(*m, ClientMsg::read(&mut cur).unwrap());
        }

        let daemon_msgs = vec![
            DaemonMsg::AuthPrompt {
                request_id: 1,
                prompt: AuthPromptKind::HostKeyChanged {
                    host: "h".into(),
                    port: 22,
                    algorithm: "ssh-ed25519".into(),
                    fingerprint_sha256: "SHA256:new".into(),
                    old_fingerprint_sha256: "SHA256:old".into(),
                },
            },
            DaemonMsg::AuthPrompt {
                request_id: 2,
                prompt: AuthPromptKind::KeyboardInteractive {
                    name: "2FA".into(),
                    instructions: "enter code".into(),
                    prompts: vec![KiPrompt {
                        text: "Code:".into(),
                        echo: true,
                    }],
                    stored_rejected: true,
                },
            },
            DaemonMsg::AuthPrompt {
                request_id: 3,
                prompt: AuthPromptKind::KeyPassphrase {
                    key_path: "~/.ssh/id_ed25519".into(),
                    comment: String::new(),
                    rejected: true,
                },
            },
            DaemonMsg::SshStatus {
                phase: SshPhase::Failed {
                    reason: "nope".into(),
                },
            },
        ];
        let mut buf = Vec::new();
        for m in &daemon_msgs {
            m.encode(&mut buf).unwrap();
        }
        let mut cur = std::io::Cursor::new(buf);
        for m in &daemon_msgs {
            assert_eq!(*m, DaemonMsg::read(&mut cur).unwrap());
        }
    }

    /// `rejected` rides on a struct variant of an externally tagged enum that
    /// crosses both daemon↔GUI and GUI↔remote `tty7-server`, so it has to
    /// survive a peer that predates it in *either* direction. That is why
    /// `PROTOCOL_VERSION` did not move for it: the remote handshake gates on
    /// it, and bumping would turn every older server away over a field it can
    /// safely ignore.
    #[test]
    fn a_rejected_passphrase_flag_decodes_from_a_peer_that_never_sends_it() {
        let old = r#"{"KeyPassphrase":{"key_path":"~/.ssh/id_ed25519","comment":""}}"#;
        assert_eq!(
            serde_json::from_str::<AuthPromptKind>(old).unwrap(),
            AuthPromptKind::KeyPassphrase {
                key_path: "~/.ssh/id_ed25519".into(),
                comment: String::new(),
                rejected: false,
            }
        );

        // The other direction: a peer that predates the flag is handed one
        // set, and must read the prompt rather than reject the frame.
        let new = serde_json::to_string(&AuthPromptKind::KeyPassphrase {
            key_path: "/k".into(),
            comment: "work laptop".into(),
            rejected: true,
        })
        .unwrap();
        #[derive(Deserialize)]
        enum LegacyPromptKind {
            KeyPassphrase { key_path: String, comment: String },
        }
        let LegacyPromptKind::KeyPassphrase { key_path, comment } =
            serde_json::from_str::<LegacyPromptKind>(&new).unwrap();
        assert_eq!(key_path, "/k");
        assert_eq!(comment, "work laptop");
    }

    /// `stored_rejected` gets the same treatment as `rejected` above, for the
    /// same reason and with the same `PROTOCOL_VERSION` left alone.
    #[test]
    fn a_stored_rejected_flag_decodes_from_a_peer_that_never_sends_it() {
        let old = r#"{"KeyboardInteractive":{"name":"2FA","instructions":"","prompts":[]}}"#;
        assert_eq!(
            serde_json::from_str::<AuthPromptKind>(old).unwrap(),
            AuthPromptKind::KeyboardInteractive {
                name: "2FA".into(),
                instructions: String::new(),
                prompts: vec![],
                stored_rejected: false,
            }
        );

        let new = serde_json::to_string(&AuthPromptKind::KeyboardInteractive {
            name: "2FA".into(),
            instructions: "code".into(),
            prompts: vec![],
            stored_rejected: true,
        })
        .unwrap();
        #[derive(Deserialize)]
        enum LegacyPromptKind {
            KeyboardInteractive { name: String, instructions: String },
        }
        let LegacyPromptKind::KeyboardInteractive { name, instructions } =
            serde_json::from_str::<LegacyPromptKind>(&new).unwrap();
        assert_eq!(name, "2FA");
        assert_eq!(instructions, "code");
    }

    #[test]
    fn native_ssh_spawn_uses_new_kind_byte() {
        let msg = ClientMsg::SpawnNativeSsh {
            cwd: None,
            size: SIZE,
            spec: Box::new(sample_native_spec()),
        };
        let mut buf = Vec::new();
        msg.encode(&mut buf).unwrap();
        let (k, _) = read_frame(&mut std::io::Cursor::new(&buf)).unwrap();
        assert_eq!(k, kind::SPAWN_NATIVE_SSH);
    }

    #[test]
    fn a_version_reply_without_features_still_decodes() {
        let legacy = br#"{"protocol":2,"build":"26.7.4"}"#;
        let v: DaemonVersion = serde_json::from_slice(legacy).unwrap();
        assert_eq!(v.protocol, 2);
        assert_eq!(v.build, "26.7.4");
        assert!(v.features.is_empty());
        assert!(!v.has_feature(crate::daemon::control::feature::CONTROL));
    }

    #[test]
    fn a_version_reply_with_unknown_fields_still_decodes() {
        let future = br#"{"protocol":4,"build":"99.0.0","features":["control"],
                          "something_new":{"a":1}}"#;
        let v: DaemonVersion = serde_json::from_slice(future).unwrap();
        assert_eq!(v.protocol, 4);
        assert!(v.has_feature(crate::daemon::control::feature::CONTROL));
    }

    #[test]
    fn the_local_daemon_does_not_claim_the_control_dialect() {
        let v = DaemonVersion::current();
        assert_eq!(v.protocol, 7);
        assert!(
            !v.has_feature(crate::daemon::control::feature::CONTROL),
            "the session daemon must not advertise a dialect it cannot serve"
        );
    }

    /// `enabled` crosses the same peers as `rejected` above and gets the same
    /// treatment: a rule or a forward from a peer that predates the switch is
    /// a live one, and a peer that predates it reads a frame carrying it.
    #[test]
    fn a_forward_enabled_flag_decodes_from_a_peer_that_never_sends_it() {
        let rule: SshForwardRule = serde_json::from_str(
            r#"{"kind":"local","bind_host":"127.0.0.1","bind_port":8080,
                "target_host":"srv","target_port":80}"#,
        )
        .unwrap();
        assert!(rule.enabled);

        let managed: ManagedForward = serde_json::from_str(
            r#"{"id":1,"pane_id":7,"kind":"local","bind_host":"127.0.0.1",
                "bind_port":8080,"status":"listening"}"#,
        )
        .unwrap();
        assert!(managed.enabled);

        #[derive(Deserialize)]
        struct LegacyManagedForward {
            id: u64,
            status: ForwardStatus,
        }
        let off = serde_json::to_string(&ManagedForward {
            enabled: false,
            status: ForwardStatus::Error("disabled".into()),
            ..managed
        })
        .unwrap();
        let legacy: LegacyManagedForward = serde_json::from_str(&off).unwrap();
        assert_eq!(legacy.id, 1);
        assert_eq!(legacy.status, ForwardStatus::Error("disabled".into()));
    }
}
