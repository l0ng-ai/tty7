use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use tty7_core::client::{ControlClient, PaneClient, PaneSession};
use tty7_core::core::agent_hooks::{HookAgent, HookTarget, HooksState, hooks_state};
use tty7_core::core::session::WorkspaceId;
use tty7_core::core::term_modes::{Query, TerminalModes};
use tty7_core::daemon::control::{
    ControlEvent, ControlHello, ControlHelloOk, ControlRequest, ReplyOk, RouteInfo,
};
use tty7_core::daemon::protocol::{DaemonMsg, PaneInfo, PaneProcs, ShellSpec, WinSize};
use tty7_core::daemon::router::RouteTarget;

use super::{Backend, CaptureSegment, RunSpec};
use crate::exec::{ExecEnd, ExecRun, Transcript};

const SESSION_SIZE: WinSize = WinSize {
    cols: 120,
    rows: 30,
    cell_w: 8,
    cell_h: 16,
};

const REPLAY_FIRST_WAIT: Duration = Duration::from_secs(10);
const REPLAY_SETTLE: Duration = Duration::from_millis(300);
/// A backstop on reading the replay: it ends on the first live output or a
/// quiet spell, and this only bounds a daemon that keeps sending status.
const EXEC_REPLAY_MAX: Duration = Duration::from_secs(10);
/// How long a prompt that came back before the command started is given to
/// turn out to be the one the shell was still drawing. The daemon reports a
/// pane at its prompt from the `D` precmd writes first, before the user's own
/// precmd hooks have run and the prompt is on screen, so a line sent in that
/// window is followed by that prompt's `A` and only then read and run. A line
/// the shell really refused leaves the prompt standing.
const REPROMPT_SETTLE: Duration = Duration::from_millis(750);

const NOT_RUNNING: &str =
    "could not reach the tty7 server on this machine — `tty7 server start` brings one up";

pub struct RealBackend {
    machine: Option<String>,
    route: Option<RouteTarget>,
    control: Option<ControlClient>,
    panes: Option<PaneClient>,
    running: Option<RunningCommand>,
}

struct RunningCommand {
    session: PaneSession,
    keep: bool,
}

impl RealBackend {
    /// The server's config dir arrives in this process's environment as
    /// `TTY7_CONFIG_DIR`, which is what `tty7_core`'s own endpoint derivation
    /// reads. So there is nothing to plumb: `ControlClient::connect` and
    /// `PaneClient::local` resolve the same two sockets the server opened.
    pub fn new(machine: Option<String>) -> RealBackend {
        RealBackend {
            machine,
            route: None,
            control: None,
            panes: None,
            running: None,
        }
    }

    fn hello_msg() -> ControlHello {
        ControlHello::host_rpc(format!("tty7-cli-{}", std::process::id()), hostname())
    }

    fn local_control(&self, hello: &ControlHello) -> Result<ControlClient> {
        ControlClient::connect(hello).context(NOT_RUNNING)
    }

    fn route(&mut self) -> Result<Option<RouteTarget>> {
        let Some(name) = self.machine.clone() else {
            return Ok(None);
        };
        if let Some(target) = &self.route {
            return Ok(Some(target.clone()));
        }
        let local = self.local_control(&Self::hello_msg())?;
        let routes = match local
            .request(ControlRequest::Routes)
            .context("asking the local server for its machine links")?
        {
            ReplyOk::Routes(routes) => routes,
            other => bail!("the server answered Routes with {other:?}"),
        };
        local.close();
        let target = resolve_route(&name, &routes)?;
        self.route = Some(target.clone());
        Ok(Some(target))
    }

    fn control_client(&mut self) -> Result<&ControlClient> {
        if self.control.is_none() {
            let hello = Self::hello_msg();
            let client = match self.route()? {
                Some(target) => ControlClient::routed(target, &hello).with_context(|| {
                    format!(
                        "routing to machine '{}' through the local server",
                        self.machine.as_deref().unwrap_or_default()
                    )
                })?,
                None => self.local_control(&hello)?,
            };
            self.control = Some(client);
        }
        Ok(self.control.as_ref().expect("just filled"))
    }

    fn pane_client(&mut self) -> Result<&PaneClient> {
        if self.panes.is_none() {
            let client = match self.route()? {
                Some(target) => PaneClient::routed(target),
                None => PaneClient::local(),
            };
            self.panes = Some(client);
        }
        Ok(self.panes.as_ref().expect("just filled"))
    }
}

impl Backend for RealBackend {
    fn control(&mut self, req: ControlRequest) -> Result<ReplyOk> {
        let reply = self.control_client()?.request(req)?;
        Ok(reply)
    }

    fn hello(&mut self) -> Result<ControlHelloOk> {
        Ok(self.control_client()?.hello().clone())
    }

    fn spawn_shell(&mut self, workspace: WorkspaceId, cwd: Option<String>) -> Result<u64> {
        let workspace = workspace.to_string();
        let session = self
            .pane_client()?
            .spawn(
                cwd.map(PathBuf::from),
                SESSION_SIZE,
                None,
                Some(workspace.clone()),
                Some(workspace),
            )
            .context("spawning a shell")?;
        let pane = session.pane_id();
        session.detach()?;
        Ok(pane)
    }

    fn send_input(&mut self, pane: u64, bytes: Vec<u8>) -> Result<()> {
        self.pane_client()?
            .send_input(pane, &bytes)
            .with_context(|| format!("sending input to pane %{pane}"))?;
        Ok(())
    }

    fn capture(&mut self, pane: u64, scrollback: bool) -> Result<Vec<CaptureSegment>> {
        let mut session = self
            .pane_client()?
            .observe(pane, SESSION_SIZE)
            .with_context(|| format!("observing pane %{pane}"))?;
        // Best effort throughout: once the pane is gone the daemon closes the
        // connection, and setsockopt on a peerless socket fails (EINVAL on
        // macOS). That must not turn a completed capture into an error — the
        // replay we already collected is the answer.
        let _ = session.set_recv_timeout(Some(REPLAY_FIRST_WAIT));
        // The daemon replays each ring segment as `Size` then `Snapshot`, so the
        // last size seen is the one the next snapshot was recorded at. Observing
        // does not resize anything — the daemon ignores the size we asked with —
        // so `SESSION_SIZE` is only the stand-in for a server too old to have
        // sent one.
        let mut segments: Vec<CaptureSegment> = Vec::new();
        let mut size = SESSION_SIZE;
        loop {
            match session.recv() {
                Ok(DaemonMsg::Size(seen)) => {
                    size = seen;
                    let _ = session.set_recv_timeout(Some(REPLAY_SETTLE));
                }
                Ok(DaemonMsg::Snapshot(bytes)) => {
                    segments.push(CaptureSegment { size, bytes });
                    let _ = session.set_recv_timeout(Some(REPLAY_SETTLE));
                }
                Ok(DaemonMsg::Output(_)) | Ok(DaemonMsg::Exited { .. }) => break,
                Ok(_) => {
                    let _ = session.set_recv_timeout(Some(REPLAY_SETTLE));
                }
                Err(e) if timed_out(&e) => break,
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                Err(e) => return Err(anyhow!(e).context("reading the pane replay")),
            }
        }
        let _ = session.detach();
        Ok(what_was_asked_for(segments, scrollback))
    }

    fn procs(&mut self, pane: u64) -> Result<PaneProcs> {
        let procs = self.pane_client()?.procs(pane)?;
        Ok(procs)
    }

    fn agent_hooks_state(&mut self, agent: HookAgent) -> Option<HooksState> {
        if self.machine.is_some() {
            return None;
        }
        let app = crate::gui::find_executable().ok()?;
        let host = tty7_core::host::local::LocalHost::new();
        let target = HookTarget::local_for_exe(&*host, app)?;
        Some(hooks_state(&target, agent))
    }

    fn list_panes(&mut self) -> Result<Vec<PaneInfo>> {
        let panes = self
            .pane_client()?
            .list()
            .context("asking the server for its running panes")?;
        Ok(panes)
    }

    fn kill_pane(&mut self, pane: u64) -> Result<()> {
        self.pane_client()?
            .kill(pane)
            .with_context(|| format!("hanging up pane %{pane}"))?;
        Ok(())
    }

    fn run_spawn(&mut self, spec: RunSpec) -> Result<u64> {
        let (program, args) = spec
            .command
            .split_first()
            .ok_or_else(|| anyhow!("run needs a command after `--`"))?;
        let shell = ShellSpec {
            program: program.clone(),
            args: args.to_vec(),
            args_are_tty7_defaults: false,
        };
        // A `run` with no workspace is nobody's pane, so it is left unowned
        // rather than stamped: an owner names the workspace that may attach to
        // it, and there is none until `--keep` files it into a tab.
        let workspace = spec.workspace.map(|ws| ws.to_string());
        let session = self
            .pane_client()?
            .spawn(
                spec.cwd.map(PathBuf::from),
                SESSION_SIZE,
                Some(shell),
                workspace.clone(),
                workspace,
            )
            .with_context(|| format!("spawning `{program}`"))?;
        let pane = session.pane_id();
        self.running = Some(RunningCommand {
            session,
            keep: spec.keep,
        });
        Ok(pane)
    }

    fn run_wait(&mut self) -> Result<Option<i32>> {
        let RunningCommand { mut session, keep } = self
            .running
            .take()
            .ok_or_else(|| anyhow!("run_wait without a spawned command"))?;
        let mut modes = TerminalModes::new();
        let code = loop {
            match session.recv() {
                Ok(msg @ (DaemonMsg::Output(_) | DaemonMsg::Snapshot(_))) => {
                    let bytes = handle_run_frame(&mut modes, &msg, |reply| session.input(reply));
                    // Not `stdout.write_all`: a caller who stopped reading
                    // (`tty7 run -- … | head`) must end the pipeline, not turn
                    // into an error about the command we were streaming.
                    crate::stdio::out(bytes);
                }
                Ok(DaemonMsg::Exited { code }) => break code,
                Ok(_) => {}
                Err(e) => return Err(anyhow!(e).context("streaming the command's output")),
            }
        };
        if keep {
            session.detach()?;
        } else {
            session.kill()?;
        }
        Ok(code)
    }

    fn exec(&mut self, pane: u64, line: Vec<u8>, timeout: Option<Duration>) -> Result<ExecRun> {
        let deadline = timeout.and_then(|t| std::time::Instant::now().checked_add(t));
        // Watching starts before anything is typed, so no byte the command
        // prints can go past unseen. The replay that comes first is only read
        // for the pane's state — the daemon sends its prompt report last.
        let mut session = self
            .pane_client()?
            .observe(pane, SESSION_SIZE)
            .with_context(|| format!("observing pane %{pane}"))?;
        let mut size = SESSION_SIZE;
        // (integration active, at a prompt), as the daemon last reported them.
        let mut prompt: Option<(bool, bool)> = None;
        let until = std::time::Instant::now() + EXEC_REPLAY_MAX;
        let _ = session.set_recv_timeout(Some(REPLAY_FIRST_WAIT));
        let finish = |session: PaneSession, end, size| -> Result<ExecRun> {
            let _ = session.detach();
            Ok(ExecRun {
                end,
                output: Vec::new(),
                dropped: 0,
                size,
            })
        };
        loop {
            match session.recv() {
                Ok(DaemonMsg::Size(seen)) => size = seen,
                Ok(DaemonMsg::Prompt {
                    active, at_prompt, ..
                }) => prompt = Some((active, at_prompt)),
                Ok(DaemonMsg::Exited { code }) => {
                    return finish(session, ExecEnd::PaneExited(code), size);
                }
                // Live output: the replay is over, and so is `capture`'s
                // reading of it. A pane still printing is not at a prompt,
                // and its report has already said so.
                Ok(DaemonMsg::Output(_)) => break,
                Ok(_) => {}
                Err(e) if timed_out(&e) => break,
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                    return finish(session, ExecEnd::PaneExited(None), size);
                }
                Err(e) => return Err(anyhow!(e).context("reading the pane replay")),
            }
            if std::time::Instant::now() >= until {
                break;
            }
            let _ = session.set_recv_timeout(Some(REPLAY_SETTLE));
        }
        match prompt {
            Some((true, true)) => {}
            Some((true, false)) => return finish(session, ExecEnd::Busy, size),
            _ => return finish(session, ExecEnd::NoIntegration, size),
        }

        self.send_input(pane, line)?;
        let mut transcript = Transcript::new();
        // When a prompt came back with no command started before it: the
        // line is only taken as refused once that has held for
        // `REPROMPT_SETTLE`.
        let mut reprompted: Option<std::time::Instant> = None;
        let end = loop {
            if transcript.started() {
                reprompted = None;
            }
            let settle = match reprompted {
                Some(at) => {
                    let left = REPROMPT_SETTLE.saturating_sub(at.elapsed());
                    if left.is_zero() {
                        break ExecEnd::Finished {
                            exit: None,
                            ran: false,
                        };
                    }
                    Some(left)
                }
                None => None,
            };
            let wait = match deadline {
                Some(d) => {
                    let left = d.saturating_duration_since(std::time::Instant::now());
                    if left.is_zero() {
                        break ExecEnd::TimedOut {
                            started: transcript.started(),
                        };
                    }
                    Some(left)
                }
                None => None,
            };
            let wait = match (wait, settle) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
            let _ = session.set_recv_timeout(wait);
            match session.recv() {
                Ok(DaemonMsg::Output(bytes)) => {
                    transcript.output(&bytes);
                    transcript.compact();
                }
                Ok(DaemonMsg::Size(seen)) => size = seen,
                Ok(DaemonMsg::Prompt {
                    at_prompt,
                    last_exit,
                    ..
                }) => match transcript.prompt(at_prompt, last_exit) {
                    Some(done) if done.ran => {
                        break ExecEnd::Finished {
                            exit: done.exit,
                            ran: true,
                        };
                    }
                    Some(_) => {
                        reprompted.get_or_insert_with(std::time::Instant::now);
                    }
                    None => {}
                },
                Ok(DaemonMsg::Exited { code }) => break ExecEnd::PaneExited(code),
                Ok(_) => {}
                Err(e) if timed_out(&e) => continue,
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                    break ExecEnd::PaneExited(None);
                }
                Err(e) => return Err(anyhow!(e).context("following the command's output")),
            }
        };
        let _ = session.detach();
        let (output, dropped) = transcript.take();
        Ok(ExecRun {
            end,
            output,
            dropped,
            size,
        })
    }

    fn events(&mut self, on_event: &mut dyn FnMut(ControlEvent) -> Result<()>) -> Result<()> {
        let client = self.control_client()?;
        for event in client.events() {
            on_event(event)?;
        }
        Ok(())
    }
}

/// What the caller asked for, out of everything the replay carried.
///
/// A segment with no bytes is not a screen — it is the placeholder the daemon's
/// ring leaves behind on a resize. `ReplayRing::resize` seals the segment that
/// holds the output and pushes an empty one at the new geometry, and the replay
/// sends every segment it has, so the newest segment of a pane that has been
/// resized since it last printed anything is that empty placeholder. Keeping
/// "the last one" then answered a live pane with zero bytes and exit 0 —
/// byte-identical to a pane that had genuinely never printed (#841). A pane
/// restored from disk lands in the same state: seeding the ring ends in a
/// resize too.
///
/// An empty segment carries nothing in either form, so they are dropped on both
/// paths rather than only on the newest-segment one: it costs no output and
/// keeps `--scrollback` and the default describing the same bytes. The daemon
/// keeps sending them — its trailing `Size` is how an attaching client learns
/// the pane's current geometry, which is not ours to take away from here.
///
/// This makes the zero-byte answer impossible; it does not make the default
/// form robust to a resize, and it cannot. On Unix a resize raises SIGWINCH and
/// the shell repaints its prompt into the new segment, so the newest segment is
/// no longer empty — it holds the repaint, and the output is still stranded in
/// the segment sealed behind it. Nothing in the byte stream distinguishes a
/// prompt repaint from output the pane meant, so no rule here can tell which
/// side of the boundary the answer is on. The boundary itself is the flaw: the
/// default form's unit is the last resize, an event in the window rather than
/// in the pane. Moving it means redefining what the default returns — the last
/// screenful of the whole ring, say — which would shrink what every caller with
/// a never-resized pane gets today, so it is left alone and documented instead.
fn what_was_asked_for(segments: Vec<CaptureSegment>, scrollback: bool) -> Vec<CaptureSegment> {
    let mut segments: Vec<CaptureSegment> = segments
        .into_iter()
        .filter(|segment| !segment.bytes.is_empty())
        .collect();
    if !scrollback {
        // Only the newest segment, which is the one holding the screen — but
        // in the modes the segments before it left on. A resize while `vim`
        // is open starts the newest segment inside the alternate screen, and
        // replayed from the ground state its redraws landed on the main
        // screen, so `vim`'s `~` column still read as the pane's text after it
        // had exited.
        let dropped = segments.len().saturating_sub(1);
        let mut modes = tty7_core::core::term_modes::TerminalModes::new();
        for segment in segments.drain(..dropped) {
            modes.feed(&segment.bytes);
        }
        if let (Some(restore), Some(newest)) = (modes.restore_bytes(), segments.first_mut()) {
            let mut bytes = restore;
            bytes.extend_from_slice(&newest.bytes);
            newest.bytes = bytes;
        }
    }
    segments
}

fn timed_out(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    )
}

fn hostname() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "tty7-cli".to_string())
}

fn resolve_route(name: &str, routes: &[RouteInfo]) -> Result<RouteTarget> {
    let matches: Vec<&RouteInfo> = routes.iter().filter(|r| route_matches(name, r)).collect();
    match matches.as_slice() {
        [one] if !one.connected => bail!(
            "the link to machine '{}' is down — the CLI will not dial a fresh connection of \
             its own (that would guess at auth instead of using the profile's credentials); \
             reconnect the link from the GUI or its SSH profile, then retry",
            one.key
        ),
        [one] => target_for(one),
        [] if routes.is_empty() => bail!(
            "the local server holds no machine links — connect one from the GUI first \
             (`tty7 machine ls` shows them)"
        ),
        [] => bail!(
            "no machine '{name}' — known machines: {}",
            keys(routes.iter())
        ),
        many => bail!(
            "'{name}' names {} machines — use the full key: {}",
            many.len(),
            keys(many.iter().copied())
        ),
    }
}

fn keys<'a>(routes: impl Iterator<Item = &'a RouteInfo>) -> String {
    routes
        .map(|r| r.key.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

fn route_matches(name: &str, route: &RouteInfo) -> bool {
    route.key == name || route.host() == Some(name)
}

fn target_for(route: &RouteInfo) -> Result<RouteTarget> {
    route.target().map_err(|e| anyhow!(e))
}

/// Streams a `tty7 run` output/snapshot frame and answers terminal queries on
/// live `Output` frames.
///
/// `run_spawn` attaches as the pane's subscriber, so the daemon leaves queries
/// to this client; on Windows, the bundled ConPTY stalls ~3s waiting on DA1
/// (`CSI c`). `Snapshot` bytes predate attach and were already answered by the
/// daemon while detached, so they must not be answered again.
fn handle_run_frame<'a>(
    modes: &mut TerminalModes,
    msg: &'a DaemonMsg,
    mut send: impl FnMut(&[u8]) -> std::io::Result<()>,
) -> &'a [u8] {
    match msg {
        DaemonMsg::Output(bytes) => {
            modes.feed(bytes);
            let owed = modes.take_queries();
            if !owed.is_empty() {
                let dark = owed.contains(&Query::ColorScheme)
                    && tty7_core::core::machine::appearance().dark;
                for query in owed {
                    let _ = send(query.reply(dark));
                }
            }
            bytes
        }
        DaemonMsg::Snapshot(bytes) => bytes,
        _ => &[],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route(key: &str, kind: &str, connected: bool) -> RouteInfo {
        RouteInfo {
            key: key.into(),
            kind: kind.into(),
            connected,
        }
    }

    fn seg(cols: u16, bytes: &[u8]) -> CaptureSegment {
        CaptureSegment {
            size: WinSize {
                cols,
                rows: 24,
                cell_w: 8,
                cell_h: 16,
            },
            bytes: bytes.to_vec(),
        }
    }

    #[test]
    fn the_empty_segment_a_resize_leaves_is_not_the_newest_screen() {
        // What a resized pane replays: everything it printed, sealed at the old
        // width, then the empty segment the ring opened at the new one. Keeping
        // the last segment verbatim returned that empty one, which is how
        // `capture` answered a live pane with nothing at all (#841).
        let replay = vec![seg(100, b"$ make\r\nok\r\n"), seg(80, b"")];
        assert_eq!(
            what_was_asked_for(replay.clone(), false),
            vec![seg(100, b"$ make\r\nok\r\n")]
        );
        assert_eq!(
            what_was_asked_for(replay, true),
            vec![seg(100, b"$ make\r\nok\r\n")],
            "an empty segment is nothing in either form, so --scrollback drops it too"
        );
    }

    #[test]
    fn output_after_the_resize_is_still_what_the_newest_screen_means() {
        let replay = vec![seg(100, b"before\r\n"), seg(80, b"after\r\n")];
        assert_eq!(
            what_was_asked_for(replay.clone(), false),
            vec![seg(80, b"after\r\n")],
            "the fix must not reach past a segment that does hold the screen"
        );
        assert_eq!(what_was_asked_for(replay.clone(), true), replay);
    }

    #[test]
    fn a_resize_inside_a_full_screen_program_keeps_its_screen_off_the_capture() {
        // `vim` opened, the pane was resized, `vim` redrew and exited: the
        // newest segment starts inside the alternate screen.
        let replay = vec![
            seg(100, b"$ vim\r\n\x1b[?1049h~\r\n~\r\n"),
            seg(80, b"\x1b[H~\r\n~\r\n\x1b[?1049l$ "),
        ];
        let newest = what_was_asked_for(replay, false);
        assert_eq!(newest.len(), 1);
        let text = crate::screen::render(&newest);
        assert!(
            !text.contains('~'),
            "vim's screen leaked into the capture: {text:?}"
        );
        assert!(text.contains('$'));
    }

    #[test]
    fn a_pane_that_never_printed_still_replays_as_nothing() {
        // The other half of the contract: a genuinely blank pane must keep
        // answering with nothing, or the new signal would say "bytes were
        // dropped" for every freshly spawned pane.
        assert!(what_was_asked_for(vec![seg(80, b"")], false).is_empty());
        assert!(what_was_asked_for(Vec::new(), true).is_empty());
    }

    #[test]
    fn a_machine_resolves_by_full_key_or_bare_host() {
        let routes = vec![
            route("me@build-box:22", "ssh", true),
            route("me@web-box:2222", "ssh", true),
        ];
        for name in ["me@build-box:22", "build-box"] {
            let RouteTarget::Ssh(spec) = resolve_route(name, &routes).unwrap() else {
                panic!("ssh routes resolve to ssh targets");
            };
            assert_eq!(spec.user, "me");
            assert_eq!(spec.host, "build-box");
            assert_eq!(spec.port, 22);
        }
        let RouteTarget::Ssh(spec) = resolve_route("web-box", &routes).unwrap() else {
            panic!("ssh routes resolve to ssh targets");
        };
        assert_eq!(spec.port, 2222);
    }

    #[test]
    fn unknown_and_ambiguous_names_list_the_candidates() {
        let routes = vec![
            route("a@shared:22", "ssh", true),
            route("b@shared:22", "ssh", true),
        ];
        let err = resolve_route("nowhere", &routes).unwrap_err().to_string();
        assert!(err.contains("a@shared:22"), "{err}");
        assert!(err.contains("b@shared:22"), "{err}");

        let err = resolve_route("shared", &routes).unwrap_err().to_string();
        assert!(err.contains("2 machines"), "{err}");

        let err = resolve_route("anything", &[]).unwrap_err().to_string();
        assert!(err.contains("no machine links"), "{err}");
    }

    #[test]
    fn a_down_link_is_refused_instead_of_dialed_fresh() {
        let routes = vec![route("me@build-box:22", "ssh", false)];
        let err = resolve_route("build-box", &routes).unwrap_err().to_string();
        assert!(err.contains("down"), "{err}");
        assert!(err.contains("reconnect"), "{err}");
        assert!(err.contains("me@build-box:22"), "{err}");
    }

    #[test]
    fn chained_keys_are_refused_with_the_reason() {
        let routes = vec![route("me@inner:22|jump:me@bastion:22", "ssh", true)];
        let err = resolve_route("me@inner:22|jump:me@bastion:22", &routes)
            .unwrap_err()
            .to_string();
        assert!(err.contains("jump/proxy chain"), "{err}");
    }

    #[test]
    fn run_answers_terminal_queries_on_live_output_including_split_chunks() {
        let mut modes = TerminalModes::new();
        let mut sent = Vec::new();

        let first = DaemonMsg::Output(b"\x1b[1t\x1b[".to_vec());
        let out = handle_run_frame(&mut modes, &first, |reply| {
            sent.extend_from_slice(reply);
            Ok(())
        });
        assert_eq!(out, b"\x1b[1t\x1b[");
        assert!(sent.is_empty());

        let second = DaemonMsg::Output(b"c\x1b[?996n".to_vec());
        let out = handle_run_frame(&mut modes, &second, |reply| {
            sent.extend_from_slice(reply);
            Ok(())
        });
        assert_eq!(out, b"c\x1b[?996n");

        let dark = tty7_core::core::machine::appearance().dark;
        let mut expected = Query::DeviceAttributes.reply(dark).to_vec();
        expected.extend_from_slice(Query::ColorScheme.reply(dark));
        assert_eq!(sent, expected);
    }

    #[test]
    fn run_does_not_answer_queries_inside_snapshots() {
        let mut modes = TerminalModes::new();
        let mut sent = Vec::new();
        let snap = DaemonMsg::Snapshot(b"\x1b[c\x1b[?996n".to_vec());
        let out = handle_run_frame(&mut modes, &snap, |reply| {
            sent.extend_from_slice(reply);
            Ok(())
        });
        assert_eq!(out, b"\x1b[c\x1b[?996n");
        assert!(sent.is_empty());
    }
}
