use std::collections::HashMap;
use std::future::Future;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use russh_sftp::client::SftpSession;
use russh_sftp::protocol::{FileAttributes, OpenFlags};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::daemon::protocol::{
    NativeSshSpec, SftpEntry, SftpEntryKind, SftpJobProgress, SftpJobState, SftpOp, SftpOpResult,
    SftpTransferKind, SftpTransferSpec,
};

use super::{MAX_SATURATED_RETRIES, SshConnection, SshManager, declining_broker};

const CHUNK: usize = 256 * 1024;

const JOB_RETENTION: Duration = Duration::from_secs(30);

pub fn remote_join(dir: &str, name: &str) -> String {
    if dir.is_empty() || dir == "/" {
        format!("/{}", name.trim_start_matches('/'))
    } else {
        format!(
            "{}/{}",
            dir.trim_end_matches('/'),
            name.trim_start_matches('/')
        )
    }
}

pub fn remote_parent(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return "/".to_string();
    }
    match trimmed.rfind('/') {
        Some(0) | None => "/".to_string(),
        Some(idx) => trimmed[..idx].to_string(),
    }
}

pub fn remote_basename(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return "/".to_string();
    }
    match trimmed.rfind('/') {
        Some(idx) => trimmed[idx + 1..].to_string(),
        None => trimmed.to_string(),
    }
}

pub fn upload_temp_name(remote: &str) -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    format!("{remote}.tty7-upload-{:x}{:x}", nanos, n)
}

pub fn safe_local_name(name: &str) -> bool {
    if name.is_empty() || name == "." || name == ".." {
        return false;
    }
    if name.contains('/') || name.contains('\\') {
        return false;
    }
    let mut comps = Path::new(name).components();
    matches!(
        (comps.next(), comps.next()),
        (Some(Component::Normal(_)), None)
    )
}

fn download_temp_path(lpath: &Path) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mut os = lpath.as_os_str().to_os_string();
    os.push(format!(".tty7-download-{:x}{:x}", nanos, n));
    PathBuf::from(os)
}

fn classify(attrs: &FileAttributes) -> SftpEntryKind {
    if attrs.is_symlink() {
        SftpEntryKind::Symlink
    } else if attrs.is_dir() {
        SftpEntryKind::Dir
    } else {
        SftpEntryKind::File
    }
}

fn entry_from_attrs(name: &str, attrs: &FileAttributes) -> SftpEntry {
    SftpEntry {
        name: name.to_string(),
        kind: classify(attrs),
        size: attrs.size.unwrap_or(0),
        mtime: attrs.mtime.map(u64::from).unwrap_or(0),
        permissions: attrs.permissions.unwrap_or(0),
        target_is_dir: false,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobProgress {
    pub state: SftpJobState,
    pub current: String,
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub error: Option<String>,
}

impl JobProgress {
    pub fn new() -> Self {
        Self {
            state: SftpJobState::Running,
            current: String::new(),
            bytes_done: 0,
            bytes_total: 0,
            error: None,
        }
    }

    fn is_terminal(&self) -> bool {
        !matches!(self.state, SftpJobState::Running)
    }

    pub fn set_total(&mut self, total: u64) {
        if !self.is_terminal() {
            self.bytes_total = total;
        }
    }

    pub fn set_current(&mut self, path: impl Into<String>) {
        if !self.is_terminal() {
            self.current = path.into();
        }
    }

    pub fn add_bytes(&mut self, n: u64) {
        if !self.is_terminal() {
            self.bytes_done = self.bytes_done.saturating_add(n);
        }
    }

    pub fn finish(&mut self) {
        if !self.is_terminal() {
            self.state = SftpJobState::Done;
        }
    }

    pub fn fail(&mut self, reason: impl Into<String>) {
        if !self.is_terminal() {
            self.state = SftpJobState::Error;
            self.error = Some(reason.into());
        }
    }

    pub fn cancel(&mut self) {
        if !self.is_terminal() {
            self.state = SftpJobState::Cancelled;
        }
    }
}

impl Default for JobProgress {
    fn default() -> Self {
        Self::new()
    }
}

struct Job {
    id: u64,
    pane_id: u64,
    kind: SftpTransferKind,
    local: String,
    remote: String,
    cancel: AtomicBool,
    progress: Mutex<JobProgress>,
    done_at: Mutex<Option<Instant>>,
}

impl Job {
    fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    fn set_total(&self, total: u64) {
        self.progress.lock().unwrap().set_total(total);
    }

    fn set_current(&self, path: impl Into<String>) {
        self.progress.lock().unwrap().set_current(path);
    }

    fn add_bytes(&self, n: u64) {
        self.progress.lock().unwrap().add_bytes(n);
    }

    fn finish(&self) {
        self.progress.lock().unwrap().finish();
        *self.done_at.lock().unwrap() = Some(Instant::now());
    }

    fn fail(&self, reason: impl Into<String>) {
        self.progress.lock().unwrap().fail(reason);
        *self.done_at.lock().unwrap() = Some(Instant::now());
    }

    fn mark_cancelled(&self) {
        self.progress.lock().unwrap().cancel();
        *self.done_at.lock().unwrap() = Some(Instant::now());
    }

    fn snapshot(&self) -> SftpJobProgress {
        let p = self.progress.lock().unwrap();
        SftpJobProgress {
            job_id: self.id,
            pane_id: self.pane_id,
            kind: self.kind,
            state: p.state,
            current: p.current.clone(),
            bytes_done: p.bytes_done,
            bytes_total: p.bytes_total,
            error: p.error.clone(),
            local: self.local.clone(),
            remote: self.remote.clone(),
        }
    }

    fn is_expired(&self) -> bool {
        matches!(
            *self.done_at.lock().unwrap(),
            Some(t) if t.elapsed() > JOB_RETENTION
        )
    }
}

/// Panes and workspaces can dial a sibling connection. Installation runs
/// against a specific transport and handles saturation in its own caller.
#[derive(Clone, Copy)]
pub struct SftpTarget<'a> {
    conn: &'a Arc<SshConnection>,
    spec: Option<&'a NativeSshSpec>,
}

impl<'a> From<&'a Arc<SshConnection>> for SftpTarget<'a> {
    fn from(conn: &'a Arc<SshConnection>) -> Self {
        Self { conn, spec: None }
    }
}

impl<'a> SftpTarget<'a> {
    pub(crate) fn new(conn: &'a Arc<SshConnection>, spec: &'a NativeSshSpec) -> Self {
        Self {
            conn,
            spec: Some(spec),
        }
    }

    async fn open_channel(self) -> Result<super::session::CommandChannel, String> {
        let mut conn = self.conn.clone();
        let mut reused = true;
        let mut retries = 0;
        loop {
            let err = match conn.open_command_channel().await {
                Ok(channel) => return Ok(channel),
                Err(err) => err,
            };
            let Some(spec) = self.spec.filter(|_| {
                reused
                    && retries < MAX_SATURATED_RETRIES
                    && super::session::refuses_every_session(&err)
            }) else {
                return Err(format!("open sftp channel failed: {err}"));
            };
            // The original transport stays up for its panes. Only retry the
            // open, before any SFTP request has gone on the wire. An SFTP
            // request has no prompt/response stream for interactive auth.
            retries += 1;
            let asked = Arc::new(Mutex::new(None));
            let broker = declining_broker(asked.clone());
            (conn, reused) = SshManager::global()
                .open_connection(spec, &broker)
                .await
                .map_err(|err| match *asked.lock().unwrap() {
                    Some(need) => format!(
                        "SSH session limit reached. Another connection needs input ({need:?}). \
                         Close a remote tab or open another SSH connection and retry."
                    ),
                    None => format!("could not open another SSH connection for SFTP: {err}"),
                })?;
        }
    }

    async fn session(self) -> Result<Arc<SftpSession>, String> {
        let mut slot = self.conn.sftp.lock().await;
        if let Some(sftp) = slot.as_ref().filter(|_| self.conn.is_alive()) {
            return Ok(sftp.clone());
        }
        let sftp = open_sftp(self).await?;
        *slot = Some(sftp.clone());
        Ok(sftp)
    }
}

pub struct SftpManager {
    jobs: Mutex<HashMap<u64, Arc<Job>>>,
    next_job: AtomicU64,
}

impl SftpManager {
    pub fn global() -> &'static SftpManager {
        static MANAGER: OnceLock<SftpManager> = OnceLock::new();
        MANAGER.get_or_init(|| SftpManager {
            jobs: Mutex::new(HashMap::new()),
            next_job: AtomicU64::new(1),
        })
    }

    pub fn list<'a>(
        &self,
        target: impl Into<SftpTarget<'a>>,
        path: &str,
    ) -> Result<Vec<SftpEntry>, String> {
        SshManager::global().handle().block_on(async {
            self.with_session(
                target.into(),
                |sftp| async move { list_dir(&sftp, path).await },
            )
            .await
        })
    }

    pub fn put_bytes(
        &self,
        conn: &Arc<SshConnection>,
        path: &str,
        bytes: &[u8],
        on_progress: &(dyn Fn(u64) + Send + Sync),
    ) -> Result<(), String> {
        SshManager::global().handle().block_on(async {
            self.with_session(conn.into(), |sftp| async move {
                let flags = OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::TRUNCATE;
                let mut file = sftp
                    .open_with_flags(path.to_string(), flags)
                    .await
                    .map_err(|e| format!("{e}"))?;
                let mut written = 0u64;
                for chunk in bytes.chunks(CHUNK) {
                    file.write_all(chunk).await.map_err(|e| format!("{e}"))?;
                    written += chunk.len() as u64;
                    on_progress(written);
                }
                file.flush().await.map_err(|e| format!("{e}"))?;
                file.shutdown().await.map_err(|e| format!("{e}"))?;
                Ok(())
            })
            .await
        })
    }

    pub fn op<'a>(&self, target: impl Into<SftpTarget<'a>>, op: &SftpOp) -> SftpOpResult {
        let result = SshManager::global().handle().block_on(async {
            self.with_session(target.into(), |sftp| async move { run_op(&sftp, op).await })
                .await
        });
        match result {
            Ok(r) => r,
            Err(e) => SftpOpResult::Error(e),
        }
    }

    pub fn start_transfer<'a>(
        &'static self,
        target: impl Into<SftpTarget<'a>>,
        spec: SftpTransferSpec,
    ) -> Result<u64, String> {
        let target = target.into();
        let sftp = SshManager::global().handle().block_on(target.session())?;
        let owner = Arc::downgrade(target.conn);

        let id = self.next_job.fetch_add(1, Ordering::Relaxed);
        let job = Arc::new(Job {
            id,
            pane_id: spec.pane_id,
            kind: spec.kind,
            local: spec.local.to_string_lossy().to_string(),
            remote: spec.remote.clone(),
            cancel: AtomicBool::new(false),
            progress: Mutex::new(JobProgress::new()),
            done_at: Mutex::new(None),
        });
        self.jobs.lock().unwrap().insert(id, job.clone());

        SshManager::global().handle().spawn(async move {
            run_transfer(owner, sftp, spec, job).await;
        });
        Ok(id)
    }

    pub fn cancel(&self, job_id: u64) -> Vec<SftpJobProgress> {
        let pane = {
            let jobs = self.jobs.lock().unwrap();
            if let Some(job) = jobs.get(&job_id) {
                job.cancel.store(true, Ordering::SeqCst);
                Some(job.pane_id)
            } else {
                None
            }
        };
        match pane {
            Some(pane_id) => self.list_jobs(pane_id),
            None => Vec::new(),
        }
    }

    pub fn list_jobs(&self, pane_id: u64) -> Vec<SftpJobProgress> {
        let mut jobs = self.jobs.lock().unwrap();
        jobs.retain(|_, job| !job.is_expired());
        let mut out: Vec<SftpJobProgress> = jobs
            .values()
            .filter(|j| j.pane_id == pane_id)
            .map(|j| j.snapshot())
            .collect();
        out.sort_by_key(|j| j.job_id);
        out
    }

    async fn with_session<T, F, Fut>(&self, target: SftpTarget<'_>, f: F) -> Result<T, String>
    where
        F: Fn(Arc<SftpSession>) -> Fut,
        Fut: Future<Output = Result<T, String>>,
    {
        let sftp = target.session().await?;
        match f(sftp.clone()).await {
            Ok(v) => Ok(v),
            Err(e) if is_transport_failure(&e) => {
                invalidate_session(target.conn, &sftp).await;
                drop(sftp);
                f(target.session().await?).await
            }
            Err(e) => Err(e),
        }
    }
}

// An older request may finish after another has already replaced the channel.
async fn invalidate_session(conn: &SshConnection, sftp: &Arc<SftpSession>) {
    let mut slot = conn.sftp.lock().await;
    if slot
        .as_ref()
        .is_some_and(|cached| Arc::ptr_eq(cached, sftp))
    {
        *slot = None;
    }
}

fn is_transport_failure(msg: &str) -> bool {
    // A sibling transport can close while the original pane is still
    // alive. russh-sftp reports this before sending the next request.
    if matches!(
        msg,
        "session closed" | "rename failed: session closed" | "open remote temp: session closed"
    ) {
        return true;
    }
    const MARKERS: &[&str] = &[
        "I/O:",
        "Unexpected EOF",
        "Timeout",
        "Unexpected packet",
        "SendError",
        "RecvError",
    ];
    MARKERS.iter().any(|m| msg.contains(m))
}

#[cfg(not(test))]
const SUBSYSTEM_REPLY_TIMEOUT: Duration = Duration::from_secs(20);
#[cfg(test)]
const SUBSYSTEM_REPLY_TIMEOUT: Duration = Duration::from_secs(2);

const SFTP_REFUSED: &str = "the server refused to start SFTP — its sshd_config needs a \
     `Subsystem sftp` line";
const SFTP_EXITED: &str = "the server's SFTP program exited before it answered — is \
     sftp-server installed where its sshd_config `Subsystem sftp` line points?";

/// SFTP failures that happen before the protocol starts all used to surface
/// as the library's request timeout, ten seconds later, as "Timeout". Each
/// has its own cause on the server and its own fix, so each is told apart
/// here: the subsystem request's answer is read instead of ignored, and the
/// first bytes back are checked to be an SFTP version reply.
async fn open_sftp(target: SftpTarget<'_>) -> Result<Arc<SftpSession>, String> {
    let mut channel = target.open_channel().await?;
    channel
        .request_subsystem(true, "sftp")
        .await
        .map_err(|e| format!("sftp subsystem request failed: {e}"))?;
    match tokio::time::timeout(SUBSYSTEM_REPLY_TIMEOUT, subsystem_reply(&mut channel)).await {
        Ok(reply) => reply?,
        Err(_) => return Err("sftp subsystem request got no answer: Timeout".into()),
    }
    let (verdict_tx, verdict_rx) = tokio::sync::oneshot::channel();
    let stream = FirstPacketProbe::new(channel.into_stream(), verdict_tx);
    // Biased, verdict first: a rejected probe hands the library an end of
    // stream, and its own error for that must not win the race against the
    // reason the probe already sent.
    tokio::select! {
        biased;
        Ok(reason) = verdict_rx => Err(reason),
        sftp = SftpSession::new(stream) => {
            sftp.map(Arc::new).map_err(|e| format!("sftp init failed: {e}"))
        }
    }
}

async fn subsystem_reply(channel: &mut russh::Channel<russh::client::Msg>) -> Result<(), String> {
    use russh::ChannelMsg;
    loop {
        match channel.wait().await {
            Some(ChannelMsg::Success) => return Ok(()),
            Some(ChannelMsg::Failure) => return Err(SFTP_REFUSED.into()),
            Some(ChannelMsg::Data { data }) => return Err(not_sftp(&data)),
            Some(ChannelMsg::Eof | ChannelMsg::Close | ChannelMsg::ExitStatus { .. }) | None => {
                return Err(SFTP_EXITED.into());
            }
            Some(_) => {}
        }
    }
}

fn not_sftp(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let line: String = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_control())
        .take(80)
        .collect();
    format!(
        "the server printed text where SFTP should start (\"{line}\") — a shell startup \
         file that prints on non-interactive logins breaks SFTP; guard it with an \
         interactive-shell check"
    )
}

/// The largest version reply worth believing: the library's own default cap
/// on a packet. Text read as a length prefix lands far above it.
const MAX_VERSION_PACKET: u32 = 256 * 1024;
const SSH_FXP_VERSION: u8 = 2;

/// Passes a channel through to the SFTP library once its first five bytes
/// read as the header of a version reply. Anything else — text, or the end
/// of the stream — is reported on `verdict` and read as end of stream, since
/// the library itself would only wait out its request timeout on it.
struct FirstPacketProbe<S> {
    inner: S,
    head: Vec<u8>,
    passed: bool,
    verdict: Option<tokio::sync::oneshot::Sender<String>>,
}

impl<S> FirstPacketProbe<S> {
    fn new(inner: S, verdict: tokio::sync::oneshot::Sender<String>) -> Self {
        Self {
            inner,
            head: Vec::new(),
            passed: false,
            verdict: Some(verdict),
        }
    }

    fn reject(&mut self, reason: String) {
        if let Some(tx) = self.verdict.take() {
            let _ = tx.send(reason);
        }
    }
}

fn is_version_header(head: &[u8]) -> bool {
    let len = u32::from_be_bytes([head[0], head[1], head[2], head[3]]);
    (1..=MAX_VERSION_PACKET).contains(&len) && head[4] == SSH_FXP_VERSION
}

impl<S: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for FirstPacketProbe<S> {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        use std::task::Poll;
        let this = self.get_mut();
        if !this.passed {
            if this.verdict.is_none() {
                return Poll::Ready(Ok(()));
            }
            while this.head.len() < 5 {
                let mut chunk = [0u8; 512];
                let mut rb = tokio::io::ReadBuf::new(&mut chunk);
                match std::pin::Pin::new(&mut this.inner).poll_read(cx, &mut rb) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                    Poll::Ready(Ok(())) if rb.filled().is_empty() => {
                        this.reject(SFTP_EXITED.into());
                        return Poll::Ready(Ok(()));
                    }
                    Poll::Ready(Ok(())) => this.head.extend_from_slice(rb.filled()),
                }
            }
            if !is_version_header(&this.head) {
                let reason = not_sftp(&this.head);
                this.reject(reason);
                return Poll::Ready(Ok(()));
            }
            this.passed = true;
            this.verdict = None;
        }
        if !this.head.is_empty() {
            let n = this.head.len().min(buf.remaining());
            buf.put_slice(&this.head[..n]);
            this.head.drain(..n);
            return Poll::Ready(Ok(()));
        }
        std::pin::Pin::new(&mut this.inner).poll_read(cx, buf)
    }
}

impl<S: tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for FirstPacketProbe<S> {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        data: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_write(cx, data)
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

async fn list_dir(sftp: &SftpSession, path: &str) -> Result<Vec<SftpEntry>, String> {
    let read_dir = sftp.read_dir(path).await.map_err(|e| format!("{e}"))?;
    let mut out = Vec::new();
    for entry in read_dir {
        let name = entry.file_name();
        if name == "." || name == ".." {
            continue;
        }
        let attrs = entry.metadata();
        let mut e = entry_from_attrs(&name, &attrs);
        if e.kind == SftpEntryKind::Symlink {
            if let Ok(target) = sftp.metadata(remote_join(path, &name)).await {
                e.target_is_dir = target.is_dir();
            }
        }
        out.push(e);
    }
    Ok(out)
}

async fn run_op(sftp: &SftpSession, op: &SftpOp) -> Result<SftpOpResult, String> {
    Ok(match op {
        SftpOp::Stat { path } => {
            let attrs = sftp
                .metadata(path.clone())
                .await
                .map_err(|e| format!("{e}"))?;
            SftpOpResult::Stat(entry_from_attrs(&remote_basename(path), &attrs))
        }
        SftpOp::Mkdir { path } => {
            sftp.create_dir(path.clone())
                .await
                .map_err(|e| format!("{e}"))?;
            SftpOpResult::Done
        }
        SftpOp::CreateFile { path } => {
            let flags = OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE;
            let mut file = sftp
                .open_with_flags(path.clone(), flags)
                .await
                .map_err(|e| format!("{e}"))?;
            file.flush().await.ok();
            file.shutdown().await.ok();
            SftpOpResult::Done
        }
        SftpOp::RemoveFile { path } => {
            sftp.remove_file(path.clone())
                .await
                .map_err(|e| format!("{e}"))?;
            SftpOpResult::Done
        }
        SftpOp::RemoveDir { path } => {
            remove_dir_recursive(sftp, path).await?;
            SftpOpResult::Done
        }
        SftpOp::Rename { from, to } => {
            sftp.rename(from.clone(), to.clone())
                .await
                .map_err(|e| format!("rename failed: {e}"))?;
            SftpOpResult::Done
        }
        SftpOp::Chmod { path, mode } => {
            let mut attrs = FileAttributes::empty();
            attrs.permissions = Some(*mode);
            sftp.set_metadata(path.clone(), attrs)
                .await
                .map_err(|e| format!("{e}"))?;
            SftpOpResult::Done
        }
        SftpOp::Readlink { path } => {
            let target = sftp
                .read_link(path.clone())
                .await
                .map_err(|e| format!("{e}"))?;
            SftpOpResult::Link(target)
        }
        SftpOp::Realpath { path } => {
            let resolved = sftp
                .canonicalize(path.clone())
                .await
                .map_err(|e| format!("{e}"))?;
            SftpOpResult::Link(resolved)
        }
        SftpOp::ReadFile { path, max_bytes } => {
            let attrs = sftp
                .metadata(path.clone())
                .await
                .map_err(|e| format!("{e}"))?;
            if attrs.is_dir() {
                return Err("is a directory".to_string());
            }
            // Checked before the read, not after: a body clipped at the limit
            // would round-trip through the editor and be saved back short.
            let size = attrs.size.unwrap_or(0);
            if size > *max_bytes {
                return Err(format!(
                    "file is {size} bytes, larger than the {max_bytes}-byte limit"
                ));
            }
            let mut file = sftp.open(path.clone()).await.map_err(|e| format!("{e}"))?;
            let mut bytes = Vec::with_capacity(size.min(*max_bytes) as usize);
            let mut buf = vec![0u8; CHUNK];
            loop {
                let n = file.read(&mut buf).await.map_err(|e| format!("{e}"))?;
                if n == 0 {
                    break;
                }
                bytes.extend_from_slice(&buf[..n]);
                // The size the stat reported is a moment old; the file may
                // have grown since. The limit holds either way.
                if bytes.len() as u64 > *max_bytes {
                    return Err(format!(
                        "file grew past the {max_bytes}-byte limit mid-read"
                    ));
                }
            }
            SftpOpResult::File {
                entry: entry_from_attrs(&remote_basename(path), &attrs),
                bytes,
            }
        }
        SftpOp::WriteFile { path, bytes } => {
            // In place on purpose — truncate and rewrite the same inode. The
            // temp-and-rename dance the transfer path does would hand the file
            // fresh default permissions and ownership, and this op overwrites
            // a file the user just had open in the editor, so its identity is
            // worth more than crash-atomicity here.
            let flags = OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::TRUNCATE;
            let mut file = sftp
                .open_with_flags(path.clone(), flags)
                .await
                .map_err(|e| format!("{e}"))?;
            for chunk in bytes.chunks(CHUNK) {
                file.write_all(chunk).await.map_err(|e| format!("{e}"))?;
            }
            file.flush().await.map_err(|e| format!("{e}"))?;
            file.shutdown().await.map_err(|e| format!("{e}"))?;
            // The fresh stat is the editor's baseline for spotting external
            // changes; without it every save would read as a conflict.
            let attrs = sftp
                .metadata(path.clone())
                .await
                .map_err(|e| format!("written, but stat after failed: {e}"))?;
            SftpOpResult::Stat(entry_from_attrs(&remote_basename(path), &attrs))
        }
    })
}

async fn rename_over(sftp: &SftpSession, from: &str, to: &str) -> Result<(), String> {
    if sftp.rename(from.to_string(), to.to_string()).await.is_ok() {
        return Ok(());
    }
    let _ = sftp.remove_file(to.to_string()).await;
    sftp.rename(from.to_string(), to.to_string())
        .await
        .map_err(|e| format!("rename failed: {e}"))
}

async fn remove_dir_recursive(sftp: &SftpSession, path: &str) -> Result<(), String> {
    enum Step {
        Enter(String),
        RemoveDir(String),
    }
    let mut stack = vec![Step::Enter(path.to_string())];
    while let Some(step) = stack.pop() {
        match step {
            Step::Enter(dir) => {
                stack.push(Step::RemoveDir(dir.clone()));
                let read_dir = sftp
                    .read_dir(dir.clone())
                    .await
                    .map_err(|e| format!("{e}"))?;
                for entry in read_dir {
                    let name = entry.file_name();
                    if name == "." || name == ".." {
                        continue;
                    }
                    let child = remote_join(&dir, &name);
                    let attrs = entry.metadata();
                    if attrs.is_dir() && !attrs.is_symlink() {
                        stack.push(Step::Enter(child));
                    } else {
                        let _ = sftp.remove_file(child).await;
                    }
                }
            }
            Step::RemoveDir(dir) => {
                sftp.remove_dir(dir).await.map_err(|e| format!("{e}"))?;
            }
        }
    }
    Ok(())
}

async fn run_transfer(
    owner: std::sync::Weak<SshConnection>,
    sftp: Arc<SftpSession>,
    spec: SftpTransferSpec,
    job: Arc<Job>,
) {
    let result = match spec.kind {
        SftpTransferKind::Download => download(&sftp, &spec, &job).await,
        SftpTransferKind::Upload => upload(&sftp, &spec, &job).await,
    };
    // A transfer may have written data. Leave retries to the caller, but
    // ensure the next attempt doesn't inherit a broken SFTP channel.
    if let Err(e) = &result
        && is_transport_failure(e)
        && let Some(conn) = owner.upgrade()
    {
        invalidate_session(&conn, &sftp).await;
    }
    match result {
        Ok(()) => job.finish(),
        Err(_) if job.is_cancelled() => job.mark_cancelled(),
        Err(e) => job.fail(e),
    }
}

fn cancelled() -> String {
    "cancelled".to_string()
}

async fn download(sftp: &SftpSession, spec: &SftpTransferSpec, job: &Job) -> Result<(), String> {
    let total = remote_size(sftp, &spec.remote, spec.recursive, job).await?;
    job.set_total(total);

    let root_attrs = sftp
        .metadata(spec.remote.clone())
        .await
        .map_err(|e| format!("{e}"))?;
    let mut stack = vec![(spec.remote.clone(), spec.local.clone(), root_attrs)];
    while let Some((rpath, lpath, attrs)) = stack.pop() {
        if job.is_cancelled() {
            return Err(cancelled());
        }
        if attrs.is_dir() {
            if !spec.recursive {
                return Err("remote path is a directory (enable recursive)".to_string());
            }
            tokio::fs::create_dir_all(&lpath)
                .await
                .map_err(|e| format!("create local dir: {e}"))?;
            let read_dir = sftp
                .read_dir(rpath.clone())
                .await
                .map_err(|e| format!("{e}"))?;
            for entry in read_dir {
                let name = entry.file_name();
                if name == "." || name == ".." {
                    continue;
                }
                if !safe_local_name(&name) {
                    log::warn!(
                        "sftp download: skipping remote entry with unsafe name {name:?} under {rpath}"
                    );
                    continue;
                }
                let cattrs = entry.metadata();
                if cattrs.is_symlink() {
                    log::debug!("sftp download: skipping symlink {name:?} under {rpath}");
                    continue;
                }
                stack.push((remote_join(&rpath, &name), lpath.join(&name), cattrs));
            }
        } else {
            download_file(sftp, &rpath, &lpath, attrs.permissions, job).await?;
        }
    }
    Ok(())
}

async fn download_file(
    sftp: &SftpSession,
    rpath: &str,
    lpath: &Path,
    mode: Option<u32>,
    job: &Job,
) -> Result<(), String> {
    job.set_current(rpath.to_string());
    if let Some(parent) = lpath.parent() {
        let _ = tokio::fs::create_dir_all(parent).await;
    }
    let temp = download_temp_path(lpath);
    let result: Result<(), String> = async {
        let mut remote = sftp
            .open(rpath.to_string())
            .await
            .map_err(|e| format!("{e}"))?;
        let mut local = tokio::fs::File::create(&temp)
            .await
            .map_err(|e| format!("create {}: {e}", temp.display()))?;
        let mut buf = vec![0u8; CHUNK];
        loop {
            if job.is_cancelled() {
                return Err(cancelled());
            }
            let n = remote.read(&mut buf).await.map_err(|e| format!("{e}"))?;
            if n == 0 {
                break;
            }
            local
                .write_all(&buf[..n])
                .await
                .map_err(|e| format!("write local: {e}"))?;
            job.add_bytes(n as u64);
        }
        local
            .flush()
            .await
            .map_err(|e| format!("write local: {e}"))?;
        Ok(())
    }
    .await;

    if let Err(e) = result {
        let _ = tokio::fs::remove_file(&temp).await;
        return Err(e);
    }
    if let Err(e) = tokio::fs::rename(&temp, lpath).await {
        let _ = tokio::fs::remove_file(&temp).await;
        return Err(format!("rename into {}: {e}", lpath.display()));
    }
    preserve_mode(lpath, mode);
    Ok(())
}

async fn upload(sftp: &SftpSession, spec: &SftpTransferSpec, job: &Job) -> Result<(), String> {
    let total = local_size(&spec.local, spec.recursive, job).await?;
    job.set_total(total);

    let root_is_dir = tokio::fs::metadata(&spec.local)
        .await
        .map_err(|e| format!("stat {}: {e}", spec.local.display()))?
        .is_dir();
    let mut stack = vec![(spec.local.clone(), spec.remote.clone(), root_is_dir)];
    while let Some((lpath, rpath, is_dir)) = stack.pop() {
        if job.is_cancelled() {
            return Err(cancelled());
        }
        if is_dir {
            if !spec.recursive {
                return Err("local path is a directory (enable recursive)".to_string());
            }
            let _ = sftp.create_dir(rpath.clone()).await;
            let mut read_dir = tokio::fs::read_dir(&lpath)
                .await
                .map_err(|e| format!("read local dir: {e}"))?;
            while let Some(child) = read_dir
                .next_entry()
                .await
                .map_err(|e| format!("read local dir: {e}"))?
            {
                let ftype = child
                    .file_type()
                    .await
                    .map_err(|e| format!("stat {}: {e}", child.path().display()))?;
                if ftype.is_symlink() {
                    log::debug!("sftp upload: skipping symlink {}", child.path().display());
                    continue;
                }
                let name = child.file_name().to_string_lossy().to_string();
                stack.push((child.path(), remote_join(&rpath, &name), ftype.is_dir()));
            }
        } else {
            upload_file(sftp, &lpath, &rpath, job).await?;
        }
    }
    Ok(())
}

async fn upload_file(
    sftp: &SftpSession,
    lpath: &Path,
    rpath: &str,
    job: &Job,
) -> Result<(), String> {
    job.set_current(rpath.to_string());
    let temp = upload_temp_name(rpath);
    let mut local = tokio::fs::File::open(lpath)
        .await
        .map_err(|e| format!("open {}: {e}", lpath.display()))?;
    let flags = OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::TRUNCATE;
    let mut remote = match sftp.open_with_flags(temp.clone(), flags).await {
        Ok(f) => f,
        Err(e) => return Err(format!("open remote temp: {e}")),
    };
    let mut buf = vec![0u8; CHUNK];
    let result: Result<(), String> = async {
        loop {
            if job.is_cancelled() {
                return Err(cancelled());
            }
            let n = local.read(&mut buf).await.map_err(|e| format!("{e}"))?;
            if n == 0 {
                break;
            }
            remote
                .write_all(&buf[..n])
                .await
                .map_err(|e| format!("write remote: {e}"))?;
            job.add_bytes(n as u64);
        }
        remote
            .flush()
            .await
            .map_err(|e| format!("write remote: {e}"))?;
        remote
            .shutdown()
            .await
            .map_err(|e| format!("write remote: {e}"))?;
        Ok(())
    }
    .await;

    if let Err(e) = result {
        let _ = sftp.remove_file(temp.clone()).await;
        return Err(e);
    }
    if let Err(e) = rename_over(sftp, &temp, rpath).await {
        let _ = sftp.remove_file(temp).await;
        return Err(e);
    }
    Ok(())
}

async fn remote_size(
    sftp: &SftpSession,
    root: &str,
    recursive: bool,
    job: &Job,
) -> Result<u64, String> {
    let mut total = 0u64;
    let root_attrs = match sftp.metadata(root.to_string()).await {
        Ok(a) => a,
        Err(_) => return Ok(0),
    };
    let mut stack = vec![(root.to_string(), root_attrs)];
    while let Some((path, attrs)) = stack.pop() {
        if job.is_cancelled() {
            return Err(cancelled());
        }
        if attrs.is_dir() {
            if !recursive {
                continue;
            }
            if let Ok(read_dir) = sftp.read_dir(path.clone()).await {
                for entry in read_dir {
                    let name = entry.file_name();
                    if name == "." || name == ".." {
                        continue;
                    }
                    if !safe_local_name(&name) {
                        continue;
                    }
                    let cattrs = entry.metadata();
                    if cattrs.is_symlink() {
                        continue;
                    }
                    stack.push((remote_join(&path, &name), cattrs));
                }
            }
        } else {
            total = total.saturating_add(attrs.size.unwrap_or(0));
        }
    }
    Ok(total)
}

async fn local_size(root: &Path, recursive: bool, job: &Job) -> Result<u64, String> {
    let mut total = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(path) = stack.pop() {
        if job.is_cancelled() {
            return Err(cancelled());
        }
        let meta = match tokio::fs::metadata(&path).await {
            Ok(m) => m,
            Err(_) => continue,
        };
        if meta.is_dir() {
            if !recursive {
                continue;
            }
            if let Ok(mut rd) = tokio::fs::read_dir(&path).await {
                while let Ok(Some(child)) = rd.next_entry().await {
                    match child.file_type().await {
                        Ok(t) if t.is_symlink() => continue,
                        Ok(_) => stack.push(child.path()),
                        Err(_) => continue,
                    }
                }
            }
        } else {
            total = total.saturating_add(meta.len());
        }
    }
    Ok(total)
}

#[cfg(unix)]
fn preserve_mode(path: &Path, mode: Option<u32>) {
    use std::os::unix::fs::PermissionsExt;
    if let Some(mode) = mode {
        let bits = mode & 0o777;
        if bits != 0 {
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(bits));
        }
    }
}

#[cfg(not(unix))]
fn preserve_mode(_path: &Path, _mode: Option<u32>) {}

#[cfg(test)]
mod tests {
    use super::super::test_support::{Exec, FakeSshd, Subsystem};
    use super::*;

    /// Opens SFTP on a server that answers as `subsystem` says, giving up
    /// well inside the library's own 10s request timeout so a test that
    /// waits that long fails instead of passing on the old message.
    async fn start_sftp(subsystem: Subsystem) -> Result<Arc<SftpSession>, String> {
        let sshd = FakeSshd::with_subsystem(subsystem).await;
        tokio::time::timeout(Duration::from_secs(5), open_sftp((&sshd.conn).into()))
            .await
            .unwrap_or_else(|_| Err("still waiting after 5s".into()))
    }

    #[tokio::test]
    async fn a_server_that_speaks_sftp_opens_a_session() {
        if let Err(e) = start_sftp(Subsystem::Sftp).await {
            panic!("a working SFTP server must open: {e}");
        }
    }

    /// #1126: sshd with no `Subsystem sftp` line answers the request with
    /// CHANNEL_FAILURE. That answer used to go unread, so the Files panel sat
    /// out the init timeout and then said only "Timeout".
    #[tokio::test]
    async fn a_refused_sftp_subsystem_is_reported_as_refused() {
        let sshd = FakeSshd::with_subsystem(Subsystem::Refused).await;
        let target = SftpTarget::new(&sshd.conn, &sshd.spec);
        let err = tokio::time::timeout(Duration::from_secs(5), target.session())
            .await
            .expect("prompt refusal")
            .err()
            .expect("refused");
        assert!(err.contains("Subsystem sftp"), "{err}");
        sshd.wait_for_closed(1).await;
        assert_eq!(sshd.second_opened(), 0);
    }

    #[tokio::test]
    async fn sftp_stops_if_a_fresh_connection_refuses_its_first_channel() {
        let sshd = FakeSshd::connect(Exec::Hangs, Some(0)).await;
        let target = SftpTarget::new(&sshd.conn, &sshd.spec);
        let err = target.session().await.err().expect("no sessions allowed");
        assert!(err.contains("ConnectFailed"), "{err}");
        assert_eq!(sshd.refused(), 1);
        assert_eq!(sshd.second_refused(), 1);
    }

    #[test]
    fn a_transfer_on_a_closed_session_evicts_it_for_the_next_attempt() {
        let rt = SshManager::global().handle();
        let sshd = rt.block_on(FakeSshd::connect(Exec::Hangs, None));
        let target = SftpTarget::new(&sshd.conn, &sshd.spec);
        let session = rt.block_on(target.session()).unwrap();
        session.set_timeout(1);
        rt.block_on(session.close()).unwrap();
        let mgr = SftpManager::global();
        let spec = SftpTransferSpec {
            pane_id: 42,
            kind: SftpTransferKind::Upload,
            local: std::env::current_exe().unwrap(),
            remote: "/upload".into(),
            recursive: false,
        };
        let id = mgr.start_transfer(target, spec).unwrap();
        let job = mgr.jobs.lock().unwrap()[&id].clone();
        let deadline = Instant::now() + Duration::from_secs(5);
        while job.snapshot().state == SftpJobState::Running {
            assert!(Instant::now() < deadline, "transfer did not finish");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(job.snapshot().state, SftpJobState::Error);
        assert!(sshd.conn.is_alive());
        assert!(sshd.conn.sftp.blocking_lock().is_none());
        let next = rt.block_on(target.session()).unwrap();
        assert!(!Arc::ptr_eq(&session, &next));
        rt.block_on(invalidate_session(&sshd.conn, &session));
        assert!(Arc::ptr_eq(&next, &rt.block_on(target.session()).unwrap()));
    }

    #[tokio::test]
    async fn sftp_uses_an_existing_connection_with_room() {
        let sshd = FakeSshd::connect(Exec::Hangs, Some(1)).await;
        let _pane = sshd.conn.open_session_channel().await.unwrap();
        let broker = declining_broker(Arc::default());
        let (spare, _) = SshManager::global()
            .open_connection(&sshd.spec, &broker)
            .await
            .unwrap();
        let target = SftpTarget::new(&sshd.conn, &sshd.spec);
        target.session().await.expect("use the spare connection");
        assert_eq!(sshd.second_opened(), 1);
        assert!(spare.is_alive());
    }

    #[tokio::test]
    async fn an_sftp_server_that_exits_unanswered_is_reported_as_such() {
        let err = start_sftp(Subsystem::Exits).await.err().expect("exited");
        assert!(err.contains("sftp-server"), "{err}");
    }

    /// A startup file that prints on a non-interactive login puts its text
    /// where the SFTP version reply belongs; read as a packet length it asks
    /// for gigabytes that never come.
    #[tokio::test]
    async fn text_ahead_of_sftp_is_reported_with_the_text() {
        let err = start_sftp(Subsystem::Prints(b"Welcome to the box\r\n"))
            .await
            .err()
            .expect("garbled");
        assert!(err.contains("Welcome to the box"), "{err}");
    }

    #[test]
    fn remote_join_handles_root_and_nested_and_slashes() {
        assert_eq!(remote_join("/", "file"), "/file");
        assert_eq!(remote_join("", "file"), "/file");
        assert_eq!(remote_join("/home/deploy", "src"), "/home/deploy/src");
        assert_eq!(remote_join("/home/deploy/", "/src"), "/home/deploy/src");
        assert_eq!(remote_join("/家", "文件"), "/家/文件");
    }

    #[test]
    fn remote_parent_walks_up_and_stops_at_root() {
        assert_eq!(remote_parent("/home/deploy/src"), "/home/deploy");
        assert_eq!(remote_parent("/home"), "/");
        assert_eq!(remote_parent("/"), "/");
        assert_eq!(remote_parent(""), "/");
        assert_eq!(remote_parent("/a/b/"), "/a");
        assert_eq!(remote_parent("/项目/子"), "/项目");
    }

    #[test]
    fn remote_basename_extracts_final_component() {
        assert_eq!(remote_basename("/a/b/c"), "c");
        assert_eq!(remote_basename("/a/b/"), "b");
        assert_eq!(remote_basename("/"), "/");
        assert_eq!(remote_basename("/项目/子"), "子");
    }

    #[test]
    fn upload_temp_name_is_distinct_and_marked() {
        let a = upload_temp_name("/dir/file.txt");
        let b = upload_temp_name("/dir/file.txt");
        assert!(a.starts_with("/dir/file.txt.tty7-upload-"));
        assert!(b.starts_with("/dir/file.txt.tty7-upload-"));
        assert_ne!(a, b);
    }

    #[test]
    fn safe_local_name_rejects_traversal_and_accepts_plain_names() {
        assert!(!safe_local_name(""));
        assert!(!safe_local_name("."));
        assert!(!safe_local_name(".."));
        assert!(!safe_local_name("a/b"));
        assert!(!safe_local_name("/abs"));
        assert!(!safe_local_name("../../.ssh/authorized_keys"));
        assert!(!safe_local_name("a\\b"));
        assert!(safe_local_name("file.txt"));
        assert!(safe_local_name("项目"));
        assert!(safe_local_name("a.tar.gz"));
        assert!(safe_local_name(".hidden"));
    }

    #[test]
    fn download_temp_path_is_sibling_and_distinct() {
        let target = Path::new("/dest/dir/file.bin");
        let a = download_temp_path(target);
        let b = download_temp_path(target);
        assert_eq!(a.parent(), target.parent());
        assert!(
            a.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("file.bin.tty7-download-")
        );
        assert_ne!(a, b);
    }

    #[test]
    fn is_transport_failure_distinguishes_channel_from_logical_errors() {
        assert!(is_transport_failure("session closed"));
        assert!(is_transport_failure("I/O: broken pipe"));
        assert!(is_transport_failure("rename failed: I/O: connection reset"));
        assert!(is_transport_failure("Unexpected EOF on stream"));
        assert!(is_transport_failure("Timeout"));
        assert!(is_transport_failure("SendError: channel closed"));
        assert!(!is_transport_failure("3: Permission denied"));
        assert!(!is_transport_failure("2: No such file or directory"));
        assert!(!is_transport_failure(
            "remote path is a directory (enable recursive)"
        ));
    }

    #[test]
    fn classify_prefers_symlink_over_regular_bit() {
        let mut link = FileAttributes::empty();
        link.permissions = Some(0o120777);
        assert_eq!(classify(&link), SftpEntryKind::Symlink);

        let mut dir = FileAttributes::empty();
        dir.permissions = Some(0o040755);
        assert_eq!(classify(&dir), SftpEntryKind::Dir);

        let mut file = FileAttributes::empty();
        file.permissions = Some(0o100644);
        assert_eq!(classify(&file), SftpEntryKind::File);

        assert_eq!(classify(&FileAttributes::empty()), SftpEntryKind::File);
    }

    #[test]
    fn entry_from_attrs_maps_fields() {
        let mut attrs = FileAttributes::empty();
        attrs.size = Some(4096);
        attrs.mtime = Some(1_700_000_000);
        attrs.permissions = Some(0o100644);
        let e = entry_from_attrs("readme", &attrs);
        assert_eq!(e.name, "readme");
        assert_eq!(e.kind, SftpEntryKind::File);
        assert_eq!(e.size, 4096);
        assert_eq!(e.mtime, 1_700_000_000);
        assert_eq!(e.permissions, 0o100644);
        assert!(!e.target_is_dir);
    }

    #[test]
    fn job_progress_transitions_are_monotonic_and_latch() {
        let mut p = JobProgress::new();
        assert_eq!(p.state, SftpJobState::Running);

        p.set_total(1000);
        p.set_current("a.bin");
        p.add_bytes(400);
        p.add_bytes(200);
        assert_eq!(p.bytes_total, 1000);
        assert_eq!(p.bytes_done, 600);
        assert_eq!(p.current, "a.bin");

        p.finish();
        assert_eq!(p.state, SftpJobState::Done);

        p.add_bytes(999);
        p.fail("late error");
        p.cancel();
        assert_eq!(p.state, SftpJobState::Done);
        assert_eq!(p.bytes_done, 600);
        assert_eq!(p.error, None);
    }

    #[test]
    fn job_progress_cancel_and_fail_paths_latch() {
        let mut c = JobProgress::new();
        c.cancel();
        assert_eq!(c.state, SftpJobState::Cancelled);
        c.finish();
        assert_eq!(c.state, SftpJobState::Cancelled);

        let mut f = JobProgress::new();
        f.fail("boom");
        assert_eq!(f.state, SftpJobState::Error);
        assert_eq!(f.error.as_deref(), Some("boom"));
        f.finish();
        assert_eq!(f.state, SftpJobState::Error);
    }

    #[test]
    fn job_snapshot_reflects_progress() {
        let job = Job {
            id: 7,
            pane_id: 3,
            kind: SftpTransferKind::Download,
            local: "/l".into(),
            remote: "/r".into(),
            cancel: AtomicBool::new(false),
            progress: Mutex::new(JobProgress::new()),
            done_at: Mutex::new(None),
        };
        job.set_total(500);
        job.set_current("f");
        job.add_bytes(120);
        let snap = job.snapshot();
        assert_eq!(snap.job_id, 7);
        assert_eq!(snap.pane_id, 3);
        assert_eq!(snap.kind, SftpTransferKind::Download);
        assert_eq!(snap.state, SftpJobState::Running);
        assert_eq!(snap.bytes_total, 500);
        assert_eq!(snap.bytes_done, 120);
        assert_eq!(snap.current, "f");

        job.finish();
        assert_eq!(job.snapshot().state, SftpJobState::Done);
        assert!(!job.is_expired(), "just-finished job is not yet expired");
    }
}
