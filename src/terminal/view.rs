use alacritty_terminal::event::Event as AlacEvent;
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Direction, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::TermMode;
use gpui::{
    App, ClipboardEntry, ClipboardItem, Context, EntityId, ExternalPaths, FocusHandle, Focusable,
    Font, KeyDownEvent, Modifiers, MouseButton, MouseDownEvent, Pixels, ScrollDelta,
    ScrollWheelEvent, Task, WeakEntity, Window, actions, div, prelude::*, px,
};
use gpui_component::kbd::Kbd;
use gpui_component::menu::{ContextMenuExt, PopupMenuItem};
use gpui_component::scroll::Scrollbar;
use gpui_component::{ActiveTheme as _, Icon, IconName, WindowExt as _, h_flex};

use super::TermSize;
use super::cmd_editor::CmdEditor;
use super::completion::{self, CandidateKind, CompletionSession};
use super::element::{GridSnapshot, RenderCell, TerminalElement};
use super::highlight::{self, TokenKind};
use super::hold::{GapHold, Verdict};
use super::remote::RemoteTerminal;
use super::reverse_search::{self, ReverseSearch};
use super::scrollbar::{GridScroll, TerminalScrollHandle};
use super::search::{LinkTarget, SearchState};
use super::typeahead::{RawInput, Typeahead};
use crate::core::actions::{
    CloseActiveTab, CopyLinkPathUnderPointer, DecreaseFontSize, ForkAgentSessionDown,
    ForkAgentSessionLeft, ForkAgentSessionRight, ForkAgentSessionUp, IncreaseFontSize, NewTab,
    OpenLinkUnderPointer, OpenLinkWithDefaultApp, RevealLinkUnderPointer, SaveAgentLaunchArgs,
    SendBackTab, SendTab, SplitDown, SplitRight, ToggleMaximizePane,
};
use crate::core::config::{BellMode, Config, LinkFileOpen, MouseZoomModifier};
use crate::core::shell_quote::quote_for_shell;
use crate::daemon::protocol::{RemoteContext, ShellSpec};
use crate::ui::i18n::{L10nKey, t, t_fmt};

mod copy_unwrap;

pub(super) const GRID_PAD_X: f32 = 8.;
pub(super) const GRID_PAD_Y: f32 = 4.;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum InputCaretPaint {
    Outline,
    Bar,
    Block,
    Underline,
}

fn input_caret_paint(
    focused: bool,
    blink_on: bool,
    style: crate::core::config::CursorStyle,
) -> Option<InputCaretPaint> {
    use crate::core::config::CursorStyle;

    if !focused {
        return Some(InputCaretPaint::Outline);
    }
    blink_on.then_some(match style {
        CursorStyle::Bar => InputCaretPaint::Bar,
        CursorStyle::Block => InputCaretPaint::Block,
        CursorStyle::Underline => InputCaretPaint::Underline,
    })
}

/// Which panes are on screen right now, readable without touching the entity
/// map. The chrome (tab strip, sidebar, switcher) reads every pane entity
/// while the window draws, so gpui tracks them all and `notify()` from a
/// hidden pane still dirties the window — this flag is the out-of-band answer
/// the output pump consults instead. `Tty7App::render` declares it each frame
/// for its own tabs; a pane nobody has declared yet counts as displayed, so a
/// missed path can only cost extra repaints, never a frozen grid.
///
/// A gpui `Global` rather than a `static`: entity ids are only unique within
/// one `App`, and parallel `#[gpui::test]` apps mint colliding ids — a
/// process-wide map would let one test's declarations flip another's flags.
/// In the shipped binary there is exactly one `App`, so the two are the same.
#[derive(Default)]
struct DisplayedRegistry(
    std::sync::Mutex<
        std::collections::HashMap<EntityId, std::sync::Arc<std::sync::atomic::AtomicBool>>,
    >,
);

impl gpui::Global for DisplayedRegistry {}

pub fn declare_displayed(cx: &App, panes: impl IntoIterator<Item = (EntityId, bool)>) {
    // No registry means no pane has ever been built in this app.
    let Some(registry) = cx.try_global::<DisplayedRegistry>() else {
        return;
    };
    let map = registry.0.lock().unwrap();
    for (id, on) in panes {
        if let Some(flag) = map.get(&id) {
            flag.store(on, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// What the registry holds for `id`: `None` when the pane never registered
/// (or already released), otherwise the flag the output gate would consult.
#[cfg(test)]
pub(crate) fn displayed_for_test(cx: &App, id: EntityId) -> Option<bool> {
    cx.try_global::<DisplayedRegistry>()?
        .0
        .lock()
        .unwrap()
        .get(&id)
        .map(|flag| flag.load(std::sync::atomic::Ordering::Relaxed))
}

/// The pane each window has zoomed over its siblings, keyed by the window's
/// app entity. The context menu is built inside the pane, which knows nothing
/// of the layout it sits in, and it has to say "Unzoom" over the one pane that
/// is zoomed. `Tty7App::render` declares its answer each frame, like
/// [`declare_displayed`]; keyed per window so one window's frame cannot wipe
/// another's zoom.
#[derive(Default)]
struct ZoomedPanes(std::collections::HashMap<EntityId, EntityId>);

impl gpui::Global for ZoomedPanes {}

pub fn declare_zoomed(cx: &mut App, window_app: EntityId, pane: Option<EntityId>) {
    let current = cx
        .try_global::<ZoomedPanes>()
        .and_then(|z| z.0.get(&window_app).copied());
    if current == pane {
        return;
    }
    let zoomed = cx.default_global::<ZoomedPanes>();
    match pane {
        Some(pane) => zoomed.0.insert(window_app, pane),
        None => zoomed.0.remove(&window_app),
    };
}

/// Whether `pane` is the one its window has zoomed over the others.
pub(crate) fn is_zoomed(cx: &App, pane: EntityId) -> bool {
    cx.try_global::<ZoomedPanes>()
        .is_some_and(|z| z.0.values().any(|&id| id == pane))
}

/// The context menu's zoom row: it names what clicking it will do.
pub(super) fn zoom_menu_label(zoomed: bool) -> L10nKey {
    match zoomed {
        true => L10nKey::AppMenuUnzoomPane,
        false => L10nKey::AppMenuZoomPane,
    }
}

actions!(
    terminal,
    [
        CopyText,
        CopyRaw,
        CutText,
        PasteText,
        AlternatePaste,
        SelectAll,
        UndoEdit,
        RedoEdit,
        FindInTerminal,
        FindNext,
        FindPrevious,
        ClearScrollback,
        InsertNewline,
        InsertNewlineFallback,
        ToggleComposer,
        RunReverseSearchSelection
    ]
);

pub struct ChildExited;

impl gpui::EventEmitter<ChildExited> for TerminalView {}

pub struct AuthPromptReady;

impl gpui::EventEmitter<AuthPromptReady> for TerminalView {}

pub struct AgentSessionChanged;

impl gpui::EventEmitter<AgentSessionChanged> for TerminalView {}

/// A coding agent started running in this pane: its foreground went from no
/// agent to this one. What quick launch counts as the agent being used.
pub struct AgentDetected(pub crate::core::cli_agent::CLIAgent);

impl gpui::EventEmitter<AgentDetected> for TerminalView {}

/// A file link the user clicked, on its way to whoever can show it. The
/// terminal resolves the path — it is the only thing that knows the pane's
/// directory and host — and the app opens it, because the editor and the file
/// tree are its to drive.
pub struct OpenFileRequested {
    pub path: std::path::PathBuf,
    pub line: Option<u32>,
    pub column: Option<u32>,
    /// A directory link asks "where is this?", not "what does it say?" — the
    /// app answers it in the file tree instead of the editor.
    pub is_dir: bool,
}

impl gpui::EventEmitter<OpenFileRequested> for TerminalView {}

pub struct NativeSshParts {
    terminal: RemoteTerminal,
    pane_id: u64,
    persist: Box<crate::daemon::protocol::NativeSshSpec>,
}

/// What a pane is called when nothing running in it has said otherwise.
pub(crate) const DEFAULT_TITLE: &str = "tty7";

/// What a pane is *saying* about itself, if anything — the reading behind
/// [`TerminalView::stated_title`], split out so it can be pinned without a
/// live pane.
///
/// Anything but the placeholder counts. That is wider than "arrived over OSC
/// 0/2" on purpose: an SSH pane answers to the host it dialled and a workspace
/// pane to its workspace's name, and those are names tty7 gave the pane
/// deliberately (#438) rather than the absence of one. The literal string
/// `tty7` is the only title that says nothing, because it is the app's own
/// name standing in for a pane that has never introduced itself.
pub(crate) fn stated_title(title: &str) -> Option<&str> {
    match title.trim() {
        "" => None,
        t if t == DEFAULT_TITLE => None,
        t => Some(t),
    }
}

pub struct ShellParts {
    terminal: RemoteTerminal,
    pub(crate) pane_id: u64,
    shell_spec: Option<ShellSpec>,
    pub(crate) workspace: Option<crate::terminal::PaneWorkspace>,
    pub(crate) restored: bool,
    pub(crate) owner: Option<crate::core::session::WorkspaceId>,
}

/// What the reader was last shown of each pane's finished agent turn, kept for
/// the life of the app rather than of a view.
///
/// A view is thrown away and built again over the same daemon pane whenever a
/// workspace is switched out and back or a window is reopened from the tray,
/// and a fresh view sees a `Done` agent arrive from nothing — exactly what a
/// turn finishing live looks like. This is how the new view tells the two apart
/// (#870).
#[derive(Default)]
struct AgentReadMarks(std::collections::HashMap<(crate::ui::host_ops::HostId, u64), AgentReadMark>);

impl gpui::Global for AgentReadMarks {}

#[derive(Clone)]
struct AgentReadMark {
    session: (Option<String>, Option<Vec<String>>),
    /// The status the pane's last view saw. Kept for every status, not only
    /// `Done`, so that a pane with no mark at all is one this app never watched
    /// an agent in — the only case where a reattach's replayed status may be
    /// taken as a baseline (see `poll_agent_status`).
    status: Option<crate::core::cli_agent::AgentStatus>,
    turns: u64,
    unread: bool,
}

#[derive(Clone, Copy)]
struct DragScroll {
    overshoot: f32,
    col: usize,
    side: Side,
}

/// In-flight wheel animation. `remaining` is what is left to scroll, in lines,
/// relative to wherever the view happens to be — deliberately not an absolute
/// target, so output arriving mid-animation shifts the grid under us without
/// dragging the animation somewhere else.
#[derive(Clone, Copy)]
struct ScrollAnim {
    remaining: f32,
    last: std::time::Instant,
}

/// Fraction of the remaining distance consumed per [`SCROLL_ANIM_FRAME`].
const SCROLL_ANIM_SMOOTH: f32 = 0.4;
/// The frame `SCROLL_ANIM_SMOOTH` is calibrated against: one nominal 60 Hz
/// frame. Decay is scaled by real elapsed time, so the same feel holds at any
/// refresh rate.
const SCROLL_ANIM_FRAME: std::time::Duration = std::time::Duration::from_millis(16);
/// Below this much left to travel, land instead of asymptoting toward it. A
/// twentieth of a line is around a pixel — the tail of an exponential decay is
/// invisible long before it ends, and every frame of it costs a full repaint.
const SCROLL_ANIM_MIN: f32 = 0.05;
/// A jump smaller than this reads as continuous already; spreading it would
/// only put lag between the hand and the grid. Inching a wheel one detent at a
/// time lands here, and so does every event a trackpad sends.
const SCROLL_ANIM_MIN_JUMP: f32 = 1.0;
/// How long a trackpad gesture stays "live" after its last event. Long enough
/// to bridge the gaps in a momentum tail, short enough that reaching for the
/// wheel right after a swipe is not mistaken for more of the swipe.
const SCROLL_GESTURE_IDLE: std::time::Duration = std::time::Duration::from_millis(150);
/// How far a trackpad has to travel, in lines, to earn one font-size step while
/// the platform modifier is held. A wheel detent is one step on its own, so
/// this only ever applies to the continuous stream a gesture produces.
const ZOOM_SCROLL_LINES: f32 = 3.0;

fn cwd_is_on_host(pane_runs_remotely: bool, host_is_local: bool) -> bool {
    match pane_runs_remotely {
        false => host_is_local,
        true => !host_is_local,
    }
}

/// Which path dialect a pane's output is written in.
///
/// A pane running on this machine spells paths the way this OS does, and that
/// is the end of it: `/etc` printed by a `cmd.exe` pane sitting on `C:` means
/// `C:\etc`, exactly as `cd /etc` would there. Reading it as a rooted POSIX
/// path would underline a file this machine has not got, and a link that
/// cannot be opened is worse than no link.
///
/// A pane whose paths live somewhere else is asked instead — by the only thing
/// that host ever says about its own spelling, the directory it reports. A
/// `/`-rooted cwd is a POSIX host's. A pane that has not said where it is
/// falls to POSIX: there is no local drive to measure it from either way, and
/// every host tty7 installs a server on over SSH or WSL spells paths that way.
fn link_path_style(
    paths_are_local: bool,
    host_cwd: Option<&std::path::Path>,
) -> super::search::PathStyle {
    use super::search::PathStyle;
    match paths_are_local {
        true => PathStyle::NATIVE,
        false => host_cwd.map_or(PathStyle::Posix, PathStyle::of_dir),
    }
}

#[derive(Clone, Copy, Debug)]
struct EditorHandoff {
    cycle: u64,
    prompt_start_seq: u64,
    interrupt_seq: Option<u64>,
}

pub struct TerminalView {
    pub terminal: RemoteTerminal,
    host_id: crate::ui::host_ops::HostId,
    workspace: Option<crate::terminal::PaneWorkspace>,
    pub pane_id: u64,
    shell_spec: Option<ShellSpec>,
    owner_workspace: Option<crate::core::session::WorkspaceId>,
    restored: bool,
    ssh_spec: Option<Box<crate::daemon::protocol::NativeSshSpec>>,
    /// The verified remote staging directory for pasted images, once one has
    /// been prepared for this pane. `None` means "not prepared yet", never
    /// "preparation failed" — see [`staging_cache`].
    remote_clipboard_dir: Option<String>,
    remote_clipboard_write_in_flight: Option<u64>,
    remote_clipboard_write_generation: u64,
    pub focus_handle: FocusHandle,
    /// See [`displayed_registry`]. Shared with the registry so the app can
    /// flip it during a draw without an entity access.
    displayed: std::sync::Arc<std::sync::atomic::AtomicBool>,
    last_output_paint: Option<std::time::Instant>,
    output_paint_pending: bool,
    pub font: Font,
    pub font_bold: Option<Font>,
    pub font_italic: Option<Font>,
    font_features: Option<gpui::FontFeatures>,
    pub font_size: Pixels,
    pub line_height_mul: f32,
    pub cell_width: Pixels,
    pub(super) line_height: Pixels,
    /// What the grid's height leaves under its last whole row: rows are
    /// drawn from the top, so this is empty space above the bottom padding.
    pub(super) grid_slack: Pixels,
    /// The grid the last frame painted, and the snapshot that went with it.
    /// A frame that cannot have the terminal lock repaints this rather than
    /// waiting on the pane's reader — see [`TerminalElement::build_grid`].
    /// Owned per pane rather than kept in one shared scratch buffer, because
    /// what makes it reusable is that it is still the *previous frame of this
    /// pane* when the next one starts.
    pub(super) grid_buf: Vec<RenderCell>,
    pub(super) grid_snap: Option<GridSnapshot>,
    /// Terminal mode and selection as of the last frame that got the lock.
    /// What the *frame* declares — the keymap context it publishes, whether it
    /// draws a selection — is read from here, so drawing never queues behind
    /// the pane's reader for two bits it can be one frame late about.
    /// Everything with a decision to make (a keystroke asking whether a
    /// full-screen program owns the screen) still asks the terminal itself.
    frame_alt_screen: bool,
    frame_has_selection: bool,
    selecting: bool,
    drag_scroll: Option<DragScroll>,
    drag_scroll_epoch: u64,
    scroll_anim: Option<ScrollAnim>,
    scroll_anim_epoch: u64,
    gesture_until: Option<std::time::Instant>,
    /// Whether the trackpad gesture in flight is zooming, latched at its first
    /// event. `None` between gestures, and never set for a wheel, which has no
    /// gesture to belong to and decides notch by notch.
    gesture_zoom: Option<bool>,
    pub title: String,
    /// A title the pane has been told about but has not adopted yet — see
    /// `set_title_when_settled`. `None` means the tab is showing the newest
    /// title there is.
    pending_title: Option<String>,
    /// What the pane is called before anything running in it says otherwise —
    /// and what it goes back to when the program resets the title or the
    /// session ends. "tty7" for a local shell; for an SSH pane it is the host
    /// it dialled, so a window full of them is still readable (#438); for a
    /// workspace pane it is the workspace's name, set in `set_workspace`.
    pub(super) default_title: String,
    /// The link supervisor asked this pane's machine for a relink and was
    /// refused — the pane is gone at the far end, and asking again can only
    /// repeat the answer. Cleared when a relink is adopted anyway (the manual
    /// reconnect path), which is the one thing that changes the question.
    relink_abandoned: bool,
    /// A relink for this pane is already on the wire. Both askers set it —
    /// the machine-level reconnect and the pump's own sweep — because the
    /// daemon keeps exactly one subscriber per pane and a second `Attach`
    /// kicks the first. Without this the pump would join a dial still in
    /// flight every 250 ms, and a dial can sit for fifteen seconds waiting
    /// for the far end's verdict.
    relink_inflight: bool,
    pub marked_text: String,
    last_mouse_cell: Option<(usize, usize)>,
    /// The button whose press this pane reported to the application, until
    /// its release. The drag and release handlers listen on the whole window,
    /// so this is what keeps a drag over the title bar, the sidebar or the
    /// pane next door from reaching a program that never saw it begin (#1182).
    mouse_grab: Option<MouseButton>,
    /// Where the grid sat in the window on the last frame, so an event that
    /// arrives with nothing but a window position — the wheel — can be told
    /// which cell it is over.
    pub(super) cell_geom: Option<super::element::CellGeom>,
    /// The IME anchor this pane last asked the platform to place the
    /// candidate window at, while it had focus.
    ime_anchor: Option<gpui::Bounds<Pixels>>,
    last_hover_cell: Option<(usize, usize)>,
    link_modifier_down: bool,
    /// What this pane's host has said about paths printed in it, for panes
    /// that cannot answer that from the local filesystem. Empty and unused on
    /// a local pane, which resolves inline instead.
    link_probes: super::link_probe::LinkProbeCache,
    /// The repository the pane's directory sits in, once the host has been
    /// asked, and the directory that answer belongs to. A second root for
    /// relative paths: build output routinely names files from the workspace
    /// root while the shell sits in a member crate.
    link_repo_root: Option<(std::path::PathBuf, Option<std::path::PathBuf>)>,
    link_repo_root_pending: bool,
    /// Directories a click's hunt found a relative path measured from, newest
    /// first, and the host they are on. Tried after the pane's own roots so
    /// the next path the same program prints underlines without a hunt.
    link_learned_roots: (crate::ui::host_ops::HostId, Vec<std::path::PathBuf>),
    /// The verdict of `should_show_context_menu` for the most recent right
    /// mouse-down, latched so the menu builder — which gpui-component runs on a
    /// deferred callback, one turn after the click — can still see the
    /// modifiers the user actually held.
    pub(super) context_menu_allowed: bool,
    /// The file link the most recent right mouse-down landed on, latched for
    /// the same reason [`context_menu_allowed`](Self::context_menu_allowed)
    /// is: by the time the menu is built the pointer is only a memory.
    menu_link: Option<super::search::LinkTarget>,
    scroll_debt: f32,
    /// Lines travelled under the zoom modifier that have not yet added up to a
    /// font-size step. Kept apart from [`scroll_debt`](Self::scroll_debt) so
    /// letting go of the modifier mid-gesture cannot hand the leftovers of one
    /// to the other.
    zoom_debt: f32,
    pub(super) scroll_frac: f32,
    /// The scrollback bar's end of the grid: where it thinks the viewport is,
    /// and where it has asked for it to go. See [`super::scrollbar`].
    pub(super) scroll_handle: TerminalScrollHandle,
    pub search: Option<SearchState>,
    pub cursor_visible: bool,
    pub(super) search_focused: bool,
    /// The message box docked under an agent, once it has been asked for —
    /// see [`super::composer`].
    pub(super) composer: Option<super::composer::Composer>,
    pub(super) composer_focused: bool,
    /// Set by the Copy action when it hands its chord back to a kitty app
    /// with nothing selected; `on_key_down` then sends that keystroke itself.
    copy_handed_back: bool,
    pub(super) search_case_sensitive: bool,
    pub(super) search_regex: bool,
    pub(super) search_regex_error: bool,
    pub(super) search_last_query: String,
    /// Bumped by every wakeup that reaches an open search bar, so the pending
    /// rescan can tell "the pane went quiet" from "more output landed".
    pub(super) search_scan_epoch: u64,
    /// Whether a rescan is already waiting out the debounce. One task at a
    /// time, however fast the pane is printing.
    pub(super) search_scan_armed: bool,
    pub bell_flash: bool,
    /// Bumped by every bell, so only the timer armed by the latest one clears
    /// the flash: a burst of bells holds one steady flash instead of strobing.
    bell_epoch: u64,
    pub report_mouse: bool,
    pub report_mouse_motion: Option<bool>,
    last_at_prompt: bool,
    last_typeahead_blocked: bool,
    running_since: Option<std::time::Instant>,
    running_title: String,
    running_agent: Option<crate::core::cli_agent::CLIAgent>,
    /// The foreground agent as of the last poll, so a new one is reported
    /// once ([`AgentDetected`]) rather than on every frame it keeps running.
    seen_agent: Option<crate::core::cli_agent::CLIAgent>,
    /// Whether an agent appearing here is news. A pane this view spawned is
    /// armed from the start; one it reattached to — an app restart, a
    /// workspace switched back to — may already be running an agent that was
    /// counted when it started, so it arms only once its shell is seen back
    /// at the prompt with no agent in front.
    agent_detection_armed: bool,
    last_agent_status: Option<crate::core::cli_agent::AgentStatus>,
    last_agent_session: (Option<String>, Option<Vec<String>>),
    agent_turn_started: Option<std::time::Instant>,
    /// The "finished" notification for a turn that just reached `Done`,
    /// waiting out [`AGENT_DONE_SETTLE`]. Dropped — and so never sent — when
    /// the status moves on first.
    pending_finish_notice: Option<Task<()>>,
    agent_was_rich: bool,
    agent_result_unread: bool,
    keep_unread_on_focus: bool,
    /// Whether this view has seen its pane's agent status move at all. The
    /// first move is where a rebuilt view consults [`AgentReadMarks`].
    agent_status_seen: bool,
    git_status_cwd: Option<std::path::PathBuf>,
    last_agent_activity: u64,
    cmd: CmdEditor,
    /// Mirrors `Config::prompt_editor`. Cached rather than read from the global
    /// because the ownership question ("does this keystroke belong to the local
    /// editor?") is asked from `&self` helpers that have no `App` to read from;
    /// `report_mouse` is cached for the same reason, and both are refreshed
    /// from `reload_from_config` when the config changes under a live pane.
    pub(crate) prompt_editor: bool,
    typeahead: Typeahead,
    hold: GapHold,
    history: Vec<String>,
    history_counts: std::collections::HashMap<String, u32>,
    history_cwds: std::collections::HashMap<String, std::collections::HashSet<String>>,
    history_meta: std::collections::HashMap<String, super::history::EntryMeta>,
    history_frecency: Vec<f64>,
    history_scope: super::history::Scope,
    /// What each scope this pane has already loaded held when it was left, so
    /// stepping back into one (`exit` out of an `ssh` session, most of all)
    /// has a list to recall from right away instead of an empty one that only
    /// refills once a background read lands (#817).
    history_cache: Vec<(super::history::Scope, super::history::History)>,
    /// Whether the current scope's list is a finished load rather than the
    /// empty placeholder one starts as. Only a finished one is worth stashing.
    history_ready: bool,
    /// A native SSH pane's far-end history is still owed to the current scope:
    /// it was entered before the pane's connection was up.
    history_seed_pending: bool,
    /// Bumped by every history load, so only the latest one is installed.
    history_load_gen: u64,
    ranked_cwd: Option<std::path::PathBuf>,
    history_nav: Option<usize>,
    history_stash: String,
    history_prefix: String,
    last_word_nav: Option<LastWordWalk>,
    pending_history: Option<PendingHistory>,
    completion: Option<CompletionSession>,
    remote_completion_inflight: bool,
    /// Why the last remote listing produced nothing, when it failed: "no
    /// candidates" and "the listing itself failed" used to end in the same
    /// silence, and only one of them is normal (#585). Dismissed by the next
    /// keystroke, like the integration notice.
    remote_completion_notice: Option<String>,
    completion_generation: u64,
    editor_handoff: Option<EditorHandoff>,
    reverse_search: Option<ReverseSearch>,
    integration_notice: Option<String>,
    integration_notice_shown: bool,
    created_at: std::time::Instant,
    editor_selecting: bool,
    editor_select_gesture: bool,
    editor_drag_word: Option<(usize, usize)>,
    editor_goal_col: Option<usize>,
    pub(super) hovered_link: Option<HoveredLink>,
    /// How opaque the pane wants this terminal painted this frame: 1.0 at
    /// rest, [`crate::ui::pane::INACTIVE_DIM`] for an unfocused pane in a
    /// split, [`crate::ui::pane::LIFTED_DIM`] while the pane is being
    /// dragged. The pane leaf computes it and stores it here, because the
    /// dim is applied by blending the terminal's own colours toward the
    /// window background instead of the pane's element opacity — an opacity
    /// style would alpha-multiply every quad and path separately, so a
    /// powerline triangle stacked over a segment quad would show the
    /// already-dimmed segment through its own (1-dim) alpha and land with a
    /// visible seam where it meets the segment. The terminal element resets
    /// the field to 1.0 at the end of every paint, so the value never
    /// outlives the frame it was written for.
    pub(super) dim: f32,
    _focus_subs: Vec<gpui::Subscription>,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct HoveredLink {
    /// The cells to underline, one run per row. A link in a table cell
    /// shares its rows with other cells, so its extent is not always one
    /// stretch of the grid from a start to an end.
    pub runs: Vec<(Point, Point)>,
    /// Whether the modifier that would open this link is down.
    ///
    /// A link underlines as soon as the pointer reaches it, so the user can
    /// see there is something there without holding anything. Only once the
    /// modifier is down does it look and behave like something clickable:
    /// promising a hand cursor over a link a plain click will not follow is
    /// the kind of small lie that teaches people to stop trusting the
    /// underline.
    pub armed: bool,
}

enum LoopbackOpen {
    Forwarded(String),
    ForwardFailed(String),
    NotLoopback,
}

/// What sits under a cell, once the grid has been read.
enum GridLink {
    /// An OSC 8 hyperlink the emitter declared, with the extent it declared,
    /// one run per row.
    Hyperlink(String, Vec<(Point, Point)>),
    /// The logical line the cell belongs to, the grid point of every character
    /// in it, and which of those the cell is.
    Text(String, Vec<Point>, usize),
}

/// The outcome of asking what a cell links to.
enum LinkAt {
    /// A link, and the cells it covers as one run per row.
    Found(LinkTarget, Vec<(Point, Point)>),
    /// A token that parses as a path, that nothing has answered for.
    /// `pending` separates the two reasons: the path is not there, or the host
    /// that would know has not replied yet.
    Unresolved {
        candidate: super::search::FileCandidate,
        pending: bool,
    },
    None,
}

/// What it takes to open one of a pane's loopback ports from this machine.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum PortRoute {
    /// The port is already reachable here under its own number.
    Direct,
    /// A local forward has to exist first; the pane's `ForwardRoute` builds it.
    Forward,
    /// Another machine's port, with no way to reach it from here.
    #[default]
    Blocked,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum LoopbackPlan {
    Direct,
    NoForwardNeeded,
    ForwardOnPane(u64),
    ForwardOnWorkspace(Box<crate::terminal::PaneWorkspace>),
}

/// What a pane's loopback port takes to open, given how its links would be
/// forwarded and whether the daemon listing it is this machine's.
///
/// Deliberately not "is the pane local": a remote pane's :3000 is perfectly
/// reachable once a forward exists, and building that forward is something
/// this app already knows how to do. Answering only "local or not" is what
/// left the Ports list showing a port it then refused to open.
fn port_route_of(plan: &LoopbackPlan, local: bool) -> PortRoute {
    match plan {
        // WSL shares this machine's loopback, so its ports are already here
        // under the same number.
        LoopbackPlan::NoForwardNeeded => PortRoute::Direct,
        LoopbackPlan::ForwardOnPane(_) | LoopbackPlan::ForwardOnWorkspace(_) => PortRoute::Forward,
        // No plan and no forwarding: this machine's own ports open, and
        // another machine's do not.
        LoopbackPlan::Direct if local => PortRoute::Direct,
        LoopbackPlan::Direct => PortRoute::Blocked,
    }
}

pub(super) fn loopback_plan(
    enabled: bool,
    workspace: Option<&crate::terminal::PaneWorkspace>,
    remote_kind: Option<crate::daemon::protocol::RemoteKind>,
    pane_id: u64,
) -> LoopbackPlan {
    if !enabled {
        return LoopbackPlan::Direct;
    }
    if let Some(ws) = workspace {
        if ws.shares_localhost() {
            return LoopbackPlan::NoForwardNeeded;
        }
        if ws.spec.is_none() {
            log::warn!("remote workspace has no connection spec; not forwarding localhost links");
            return LoopbackPlan::Direct;
        }
        return LoopbackPlan::ForwardOnWorkspace(Box::new(ws.clone()));
    }
    match remote_kind {
        Some(crate::daemon::protocol::RemoteKind::NativeSsh) => {
            LoopbackPlan::ForwardOnPane(pane_id)
        }
        _ => LoopbackPlan::Direct,
    }
}

struct PendingHistory {
    line: String,
    cwd: Option<std::path::PathBuf>,
    ts: u64,
    seq: u64,
}

struct LastWordWalk {
    entry: usize,
    at: usize,
    word: String,
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

enum CmdKey {
    Consumed,
    Bubble,
    FallThrough,
}

const HOLD_WINDOW: std::time::Duration = std::time::Duration::from_millis(150);

const INTEGRATION_GRACE: std::time::Duration = std::time::Duration::from_secs(8);

const INTEGRATION_NOTICE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

const OPPORTUNISTIC_GIT_GAP: std::time::Duration = std::time::Duration::from_millis(1500);

/// How long a pane with an unknown or negative repository answer waits
/// before asking again. Discovery can miss temporarily unavailable metadata;
/// retry without issuing a request on every poll tick.
const GIT_RETRY_GAP: std::time::Duration = std::time::Duration::from_secs(10);

/// How long a title the program set has to stand before the tab adopts it.
///
/// Long enough that a command which is over almost as soon as it started never
/// reaches the label, short enough that one still running is named while the
/// wait for it is still what the reader is doing.
const TITLE_SETTLE: std::time::Duration = std::time::Duration::from_millis(400);

/// How long a turn has to stay finished before it is announced. Long enough
/// for a queued message or a `Stop` hook to start the next turn, short enough
/// that the notification still reads as the moment the agent stopped.
const AGENT_DONE_SETTLE: std::time::Duration = std::time::Duration::from_millis(1500);

/// What a pane does with a title the program just set — see
/// `TerminalView::set_title_when_settled`.
#[derive(Debug, PartialEq, Eq)]
enum TitleSettle {
    /// The tab already reads this, so whatever was waiting to replace it never
    /// has to happen. This is the case a short command lands in, and the one an
    /// agent's spinner lands in: a frame that only changes the status mark in
    /// front of the title reads the same on the tab, so it asks for no repaint.
    Revert,
    /// Hold it: a wait is already running and adopts the newest title when it
    /// elapses. Restarting the wait instead would let a program that rewrites
    /// its title faster than the wait — a download reporting progress — put
    /// off the tab's next update forever.
    Queue,
    /// Hold it and start the wait.
    QueueAndWait,
}

fn settle_title(showing: &str, waiting: bool, incoming: &str) -> TitleSettle {
    if tty7_core::core::tab_view::same_title_ignoring_status_mark(incoming, showing) {
        return TitleSettle::Revert;
    }
    match waiting {
        true => TitleSettle::Queue,
        false => TitleSettle::QueueAndWait,
    }
}

const MAX_HISTORY_BYTES: u64 = 4 << 20;

/// Where a remote scope's list is seeded from, besides what tty7 itself
/// recorded for it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum HistorySeedSource {
    /// Nothing to seed from: tty7's own record is all there is.
    None,
    /// The workspace host's own shell history files, through its `Host`.
    WorkspaceHost,
    /// The far end's shell history files, over the pane's own SSH connection.
    PaneSftp,
}

fn history_seed_source(
    scope_is_local: bool,
    host_is_local: bool,
    remote: Option<crate::daemon::protocol::RemoteKind>,
) -> HistorySeedSource {
    use crate::daemon::protocol::RemoteKind;
    if scope_is_local {
        return HistorySeedSource::None;
    }
    match remote {
        // tty7 holds this pane's SSH connection itself, so the far end's
        // files are one SFTP read away — and with shell integration on, the
        // prompt editor is the only history the user gets (#1142).
        Some(RemoteKind::NativeSsh) => HistorySeedSource::PaneSftp,
        // The Host reaches the workspace machine's home directory and nothing
        // beyond it. A pane that has ssh'ed onward from there is scoped to the
        // *inner* target, and seeding that scope from the workspace host's
        // ~/.zsh_history would offer commands from the wrong box — the exact
        // confusion scoping exists to prevent. Those panes start from what
        // tty7 recorded for the inner target, like bare ssh.
        Some(_) => HistorySeedSource::None,
        None if host_is_local => HistorySeedSource::None,
        None => HistorySeedSource::WorkspaceHost,
    }
}

/// What a history load reads besides tty7's own record of the scope.
enum HistorySeedFetch {
    None,
    Host(Vec<(crate::ui::host_ops::SharedHost, std::path::PathBuf)>),
    Sftp(crate::ui::sftp::SftpRoute),
}

impl HistorySeedFetch {
    /// The far end's shell history files, each with the file name that picks
    /// its parser. Blocking. A file that is missing, too large or unreadable is
    /// skipped, and a connection that is gone yields nothing: a seed is a
    /// convenience, never worth an error on screen.
    fn read(self) -> Vec<(String, Vec<u8>)> {
        match self {
            HistorySeedFetch::None => Vec::new(),
            HistorySeedFetch::Host(files) => files
                .into_iter()
                .filter_map(|(host, path)| {
                    let name = path.file_name()?.to_string_lossy().into_owned();
                    Some((name, host.read_file(&path, MAX_HISTORY_BYTES).ok()?))
                })
                .collect(),
            HistorySeedFetch::Sftp(route) => read_shell_history_over_sftp(&route),
        }
    }
}

fn read_shell_history_over_sftp(route: &crate::ui::sftp::SftpRoute) -> Vec<(String, Vec<u8>)> {
    use crate::daemon::protocol::{SftpOp, SftpOpResult};
    let home = match route.op(SftpOp::Realpath {
        path: ".".to_string(),
    }) {
        SftpOpResult::Link(home) if home.starts_with('/') => home,
        other => {
            log::debug!(target: "tty7::history", "no remote home to seed history from: {other:?}");
            return Vec::new();
        }
    };
    super::history::shell_history_names()
        .into_iter()
        .filter_map(|rel| {
            let path = crate::daemon::ssh::sftp::remote_join(&home, rel);
            match route.op(SftpOp::ReadFile {
                path,
                max_bytes: MAX_HISTORY_BYTES,
            }) {
                SftpOpResult::File { bytes, .. } => {
                    Some((crate::daemon::ssh::sftp::remote_basename(rel), bytes))
                }
                _ => None,
            }
        })
        .collect()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum GitRefresh {
    Edge,
    Opportunistic,
    /// Nothing happened; the cache just has no answer for this pane's cwd
    /// yet, or the last probe found no repository. Throttled by [`GIT_RETRY_GAP`].
    Retry,
}

fn known_pty_shim(fg: &str) -> Option<&'static str> {
    ["kiro-cli-term", "figterm", "qterm", "cwterm"]
        .into_iter()
        .find(|shim| fg.contains(shim))
}

fn integration_notice_message(wrapper: Option<&str>) -> String {
    match wrapper {
        Some(w) => t_fmt(L10nKey::IntegrationNoticeBlocked, &[("wrapper", w)]),
        None => t(L10nKey::IntegrationNoticeNotEngaged).to_string(),
    }
}

/// Join whatever context a pane has into a notification title, most specific
/// part first: an agent name if one is running, otherwise the machine the pane
/// lives on, then the workspace it belongs to. Kept to two segments — Windows
/// toast titles are a single line and ellipsize anything longer.
fn compose_notification_title(
    lead: Option<String>,
    host: Option<String>,
    workspace: Option<String>,
) -> String {
    match (lead.or(host), workspace) {
        (Some(lead), Some(workspace)) => format!("{lead} · {workspace}"),
        (Some(only), None) | (None, Some(only)) => only,
        (None, None) => "tty7".to_string(),
    }
}

/// The longest command line to put in a confirmation. The shell sends up to
/// 512 bytes; a dialog asking whether to end your work should still read as a
/// sentence.
const BUSY_COMMAND_MAX: usize = 60;

/// Undo the escaping the shell integration applies to an OSC 133;C payload so
/// it cannot break OSC framing: `%` and the four control bytes. Anything else
/// is left exactly as the user typed it.
fn unescape_mark_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(i) = rest.find('%') {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        let (decoded, width) = match tail.get(..3) {
            Some("%25") => ("%", 3),
            Some("%1B") | Some("%07") | Some("%0D") => ("", 3),
            Some("%0A") => (" ", 3),
            _ => ("%", 1),
        };
        out.push_str(decoded);
        rest = &tail[width..];
    }
    out.push_str(rest);
    out
}

fn clamp_command(cmd: &str) -> String {
    let cmd = cmd.trim();
    match cmd.chars().count() > BUSY_COMMAND_MAX {
        false => cmd.to_string(),
        true => format!(
            "{}…",
            cmd.chars()
                .take(BUSY_COMMAND_MAX)
                .collect::<String>()
                .trim_end()
        ),
    }
}

impl TerminalView {
    fn notify_command_finished(
        &self,
        label: &str,
        elapsed: std::time::Duration,
        cx: &mut Context<Self>,
    ) {
        let secs = elapsed.as_secs().to_string();
        let command = label.trim();
        let body = if command.is_empty() {
            t_fmt(L10nKey::NotifyCommandFinished, &[("secs", &secs)])
        } else {
            t_fmt(
                L10nKey::NotifyCommandFinishedWithCommand,
                &[("command", command), ("secs", &secs)],
            )
        };
        self.notify_pane(None, &body, cx);
    }

    fn notify_agent_finished(
        &self,
        agent: crate::core::cli_agent::CLIAgent,
        elapsed: std::time::Duration,
        cx: &mut Context<Self>,
    ) {
        let secs = elapsed.as_secs().to_string();
        let body = t_fmt(L10nKey::NotifyAgentFinished, &[("secs", &secs)]);
        self.notify_pane(Some(agent.display_name()), &body, cx);
    }

    /// Notify about this pane, with a title describing where it lives and a
    /// click that reveals it. The id has to be the pane's *gpui entity id*:
    /// that is what `TrayAction::RevealPane` matches leaves on, and it is a
    /// different number from `pane_id`, which the daemon assigns.
    fn notify_pane(&self, lead: Option<&str>, body: &str, cx: &mut Context<Self>) {
        let title = self.notification_title(lead, cx);
        super::remote::notify_desktop_for_pane(Some(&title), body, Some(cx.entity_id()));
    }

    /// Desktop notifications the program wrote (OSC 9, 99, 777), such as
    /// Claude Code's with its Notifications setting on `ghostty`, `kitty` or
    /// `iterm2`. The agent's Waiting mark on the tab is the daemon's doing.
    ///
    /// `Unfocused` holds a note back only while the reader is looking at this
    /// very pane. A pane whose agent reports through tty7's hooks already gets
    /// its Waiting and Done notices from `poll_agent_status` whenever
    /// `hooks_notify`, so the program's own copy would be a duplicate there.
    ///
    /// At most a few per pane every few seconds reach the desktop (pane output
    /// is untrusted), with one note saying the rest were not shown.
    fn show_program_notes(&self, hooks_notify: bool, window: &Window, cx: &mut Context<Self>) {
        let notes = self.terminal.take_osc_notes();
        let watched = window.is_window_active() && self.focus_handle.is_focused(window);
        let hooked = self.terminal.agent_session().is_some_and(|s| s.rich);
        let show = cx
            .global::<Config>()
            .notify_on_command_finish
            .allows(watched)
            && !(hooked && hooks_notify);
        if !notes.is_empty() {
            log::debug!(
                "{} program notification(s) {}",
                notes.len(),
                if show { "shown" } else { "held back" }
            );
        }
        // Asked on every poll, so the rest are said once a flood stops too,
        // and while notes are held back, so a stale count never surfaces
        // minutes later.
        let (notes, dropped) = self.terminal.pace_osc_notes(
            if show { notes } else { Vec::new() },
            std::time::Instant::now(),
        );
        if !show {
            return;
        }
        let agent = self.terminal.foreground_agent().map(|a| a.display_name());
        if dropped {
            self.notify_pane(agent, t(L10nKey::ProgramNotesDropped), cx);
        }
        for (title, body) in notes {
            match title {
                Some(title) => super::remote::notify_desktop_for_pane(
                    Some(&title),
                    &body,
                    Some(cx.entity_id()),
                ),
                None => self.notify_pane(agent, &body, cx),
            }
        }
    }

    fn notification_title(&self, lead: Option<&str>, cx: &App) -> String {
        let host = self
            .workspace
            .as_ref()
            .map(|w| crate::ui::remote_connect::target_label(cx, &w.target));
        let workspace = self
            .owner_workspace
            .and_then(|id| crate::ui::machine_mirror::display_name_for(cx, id));
        compose_notification_title(lead.map(str::to_string), host, workspace)
    }
}

/// Ring the platform's alert sound, reporting whether one was actually made —
/// `Audible` falls back to a flash when it wasn't, so a silent `false` is the
/// difference between "you heard the bell" and "you saw it instead".
///
/// Linux has no equivalent worth the dependency: the desktop sound APIs
/// (libcanberra, PipeWire) are a runtime link away and X11's `XBell` does
/// nothing under Wayland, so the flash fallback stays the answer there.
fn ring_system_bell() -> bool {
    #[cfg(target_os = "macos")]
    {
        objc2_app_kit::NSBeep();
        true
    }
    #[cfg(target_os = "windows")]
    {
        // MB_OK is the "Default Beep" scheme entry, so this follows whatever
        // the user picked in Sound Settings — including "None", which is a
        // deliberate silence and still reports success. Deliberately not
        // `Beep()`, which synthesizes a fixed tone straight at the speaker and
        // ignores the scheme. Returns immediately; the sound plays async.
        use windows_sys::Win32::System::Diagnostics::Debug::MessageBeep;
        use windows_sys::Win32::UI::WindowsAndMessaging::MB_OK;
        unsafe { MessageBeep(MB_OK) != 0 }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        false
    }
}

fn paste_bytes(text: &str, bracketed: bool) -> Vec<u8> {
    tty7_core::core::paste::paste_bytes(text.as_bytes(), bracketed)
}

/// A line the shell can be handed byte for byte, as if it had been typed at its
/// own prompt.
///
/// Control characters are what rule a line out. Under bracketed paste the shell
/// inserts every byte literally; delivered raw, each one runs through the line
/// editor's binding table instead, and a Tab completes, a `^U` kills, a `^C`
/// abandons the line. ESC is already stripped upstream; `is_control` covers the
/// rest, embedded newlines included — a multi-line command still goes as one
/// paste, which is what [`submit_bytes`] was built for.
///
/// Printable keys are deliberately *not* excluded, and cannot be: a line editor
/// binding one is exactly the mechanism this exists to reach. fish binds space
/// to `expand-abbr`; zsh users bind `.` to `rationalise-dot` and quotes to
/// zsh-autopair. Reaching the first means reaching the others, which is why the
/// caller keeps pasted text away from this path entirely.
///
/// The length bound is a cost ceiling, not a correctness one, and it is a
/// policy dial rather than a discontinuity in the data. A paste lands in one
/// go; raw bytes make the shell's line editor redraw as it consumes them, so
/// the added latency is linear in length from the very first byte — measured on
/// a pty it rises perfectly smoothly, with no knee to hang a bound on.
///
/// What 512 buys is a ceiling on that latency. The worst configuration measured
/// is zsh with zsh-syntax-highlighting and zsh-autosuggestions, which both
/// re-run per keystroke: ~0.26 ms per byte, so +15 ms on a typical 60-byte
/// command and +126 ms at the bound. Bare zsh is ~0.012 ms per byte (+6 ms at
/// the bound), bash is free at every length, and fish — the shell #660 is about
/// — shows no penalty this harness can resolve. Halving the bound would halve
/// the worst case; the number is a judgement about how much latency a long
/// typed line may pay, not something the curve picks out.
pub(super) fn types_cleanly(line: &str) -> bool {
    line.len() <= 512 && !line.chars().any(char::is_control)
}

/// Build the byte sequence that submits the local editor's buffer to the shell.
///
/// A plain single-line command the user *typed* goes raw, no paste markers: the
/// shell's own reader then sees the same bytes typing at its prompt would
/// produce, so its input-time expansions run — fish abbreviations (#660), zsh
/// `magic-space`, a readline macro on a printable key. Inside a bracketed paste
/// none of that fires; fish's expand-on-execute only reaches the token under
/// the cursor, so `j` expanded but `j build` ran literally.
///
/// `pasted` is what keeps that from rewriting text the user did not type. A
/// paste's contract is that what went in is what runs, and a fish user with
/// `abbr -a l 'ls -la'` pasting `l /tmp` from their notes must not get
/// `ls -la /tmp`. So a line that has carried clipboard content keeps the paste
/// framing whatever else is true of it — see [`CmdEditor::pasted`].
///
/// Multi-line and control characters keep it too. A multi-line command goes in
/// as one paste and one CR, so it costs one prompt cycle instead of one per
/// line — preexec, the user's precmd chain, a syntax-highlight pass over the
/// whole buffer — and zle keeps the embedded newlines in its buffer, so
/// backslash / open-quote continuation and heredocs still parse as one unit.
///
/// ESC is stripped either way (unlike the paste path): clipboard text carrying
/// its own `ESC[201~` could otherwise close the paste early and have the rest
/// run as typed input, and a raw ESC reaching zle is an editor command.
///
/// An empty buffer skips the markers: zsh's `bracketed-paste-magic` (which
/// oh-my-zsh turns on) errors on a paste with nothing between them.
fn submit_bytes(line: &str, bracketed: bool, pasted: bool) -> Vec<u8> {
    let clean: String = line
        .replace("\r\n", "\n")
        .chars()
        .filter(|&c| c != '\x1b')
        .map(|c| if c == '\r' { '\n' } else { c })
        .collect();
    let framed = bracketed && !clean.is_empty() && (pasted || !types_cleanly(&clean));
    let mut bytes = paste_bytes(&clean, framed);
    bytes.push(b'\r');
    bytes
}

fn trim_trailing_spaces(text: &str) -> String {
    text.split('\n')
        .map(|line| line.trim_end_matches([' ', '\t']))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The local files the clipboard carries — a Finder or Explorer Copy on a file
/// puts its path there, not its bytes.
fn clipboard_paths(item: &ClipboardItem) -> Vec<std::path::PathBuf> {
    item.entries()
        .iter()
        .filter_map(|e| match e {
            ClipboardEntry::ExternalPaths(paths) => Some(paths.paths()),
            _ => None,
        })
        .flatten()
        .cloned()
        .collect()
}

/// Paths as one line of shell words, trailing space included so whatever is
/// typed next starts a word of its own.
pub(super) fn pasted_paths_text(paths: &[String], shell: Option<&str>) -> String {
    let words: Vec<String> = paths.iter().map(|p| quote_for_shell(p, shell)).collect();
    format!("{} ", words.join(" "))
}

/// Whether the clipboard carries files rather than (only) text.
pub(super) fn clipboard_has_paths(item: &ClipboardItem) -> bool {
    !clipboard_paths(item).is_empty()
}

fn write_clipboard_image(img: &gpui::Image) -> Option<std::path::PathBuf> {
    use gpui::ImageFormat;
    let dir = std::env::temp_dir().join("tty7-clipboard");
    std::fs::create_dir_all(&dir).ok()?;
    let (ext, transcoded) = match img.format {
        ImageFormat::Png => ("png", None),
        ImageFormat::Jpeg => ("jpg", None),
        ImageFormat::Gif => ("gif", None),
        ImageFormat::Webp => ("webp", None),
        other => ("png", Some(transcode_to_png(&img.bytes, other)?)),
    };
    let data: &[u8] = transcoded.as_deref().unwrap_or(&img.bytes);
    let path = dir.join(format!("paste-{:016x}.{ext}", img.id));
    std::fs::write(&path, data).ok()?;
    Some(path)
}

/// The connection a paste should be uploaded over, when this pane runs on a
/// remote host reachable over the daemon's russh stack: either a native SSH
/// workspace pane or a standalone native SSH pane. WSL shares localhost and
/// needs path translation instead, and a workspace without connection details
/// has no channel to piggyback on — both keep the local-path behavior.
fn remote_paste_spec<'a>(
    workspace: Option<&'a crate::terminal::PaneWorkspace>,
    ssh_spec: Option<&'a crate::daemon::protocol::NativeSshSpec>,
) -> Option<&'a crate::daemon::protocol::NativeSshSpec> {
    if let Some(ws) = workspace {
        if ws.shares_localhost() {
            return None;
        }
        return ws.spec.as_deref();
    }
    ssh_spec
}

/// Whether this pane may hand a remote program's image to the system clipboard.
///
/// The daemon is the gate. It holds the `NativeSshSpec` that dialled the host
/// and answers a write the profile forbids with `EPERM` before a byte of image
/// reaches this process; a pane it never granted the permission to sends no
/// `ClipboardWrite` at all. This is a second opinion, and it can only give one
/// when the pane kept a copy of that spec. A pane restored by attaching to its
/// id did not keep one — reading that absence as "forbidden" is what put the
/// permission to sleep on the first restart after the user granted it. So:
/// refuse what this side can see is forbidden, and defer otherwise.
fn allows_remote_clipboard_write(
    workspace: Option<&crate::terminal::PaneWorkspace>,
    ssh_spec: Option<&crate::daemon::protocol::NativeSshSpec>,
) -> bool {
    remote_paste_spec(workspace, ssh_spec).is_none_or(|spec| spec.remote_clipboard_write)
}

/// Whether a pane stages the clipboard image to a file instead of forwarding
/// SYN and letting the agent read the clipboard itself.
///
/// SYN only works because the agent shares a clipboard with the pane. That
/// holds for a local macOS pane — where it is the better path, carrying the
/// image at full fidelity — and nowhere else: off macOS Claude Code silently
/// drops raw screenshots (anthropics/claude-code#26679), and an agent in a
/// remote pane reads the clipboard of the host it runs on, which never holds
/// this machine's screenshot no matter what the local OS is.
fn stages_clipboard_image(is_remote: bool) -> bool {
    cfg!(not(target_os = "macos")) || is_remote
}

/// The WSL view of a Windows path: `C:\x\y` becomes `/mnt/c/x/y`.
///
/// `None` for anything without a drive letter — a UNC temp directory has no
/// automount mapping, and `C:x` is drive-relative rather than absolute.
///
/// The `/mnt` prefix is WSL's default automount root, not a guaranteed one:
/// `[automount] root=` in `/etc/wsl.conf` can move it. Asking the distro
/// (`wslpath -u`) would be exact, but it is a round trip through the daemon on
/// a keystroke path, and a moved automount root is rare enough that a wrong
/// path — which the user sees, in their own line, before they send it — beats
/// making every paste wait on a subprocess.
fn wsl_path(windows: &str) -> Option<String> {
    let mut chars = windows.chars();
    let drive = chars.next()?.to_ascii_lowercase();
    if !drive.is_ascii_alphabetic() || chars.next()? != ':' {
        return None;
    }
    if !matches!(chars.next()?, '\\' | '/') {
        return None;
    }
    Some(format!(
        "/mnt/{drive}/{}",
        chars.as_str().replace('\\', "/")
    ))
}

/// The Windows spelling of a WSL pane's POSIX cwd — [`wsl_path`]'s inverse,
/// for reading rather than writing: the distro's `\\wsl$` share is how a
/// local `read_dir` can list a directory this process cannot reach natively.
///
/// Everything stays on the share, `/mnt/<drive>` included. Mapping the
/// automount back to the drive letter would list faster, but an absolute
/// word completes against its *cwd's* path prefix (`resolve_dir` keeps the
/// prefix when a rooted word lands on it) — so a drive-spelled cwd would send
/// `ls /etc<Tab>` to `C:\etc` instead of the distro's `/etc`. One prefix,
/// one meaning. A distro name with a path separator cannot name a share.
fn wsl_share_path(distro: &str, posix: &str) -> Option<std::path::PathBuf> {
    if distro.is_empty() || distro.contains(['\\', '/']) {
        return None;
    }
    let rest = posix.strip_prefix('/')?;
    Some(std::path::PathBuf::from(format!(
        r"\\wsl$\{distro}\{}",
        rest.replace('/', "\\")
    )))
}

/// The distro whose `\\wsl$` share holds a pane's filesystem, or `None` when
/// the pane is not a WSL one and Tab belongs to the shell.
///
/// The two kinds of WSL pane are told apart by who reports the distro. A pane
/// that runs `wsl.exe` is tagged by its remote context, and it reaches the
/// distro of whichever machine *hosts* it — so only this machine's panes may
/// take the share; a remote host's same-named distro would list the wrong
/// files. A pane in a WSL workspace is tagged by its workspace target instead,
/// and needs no such check: tty7 reaches those distros by running `wsl.exe`
/// here, so the share is this machine's by construction — even though the
/// pane's host, being the distro's own server, is not `HostId::LOCAL`.
fn wsl_share_distro(
    remote: Option<&crate::daemon::protocol::RemoteContext>,
    workspace: Option<&crate::terminal::PaneWorkspace>,
    host_is_local: bool,
) -> Option<String> {
    match remote {
        Some(remote) => (remote.kind == crate::daemon::protocol::RemoteKind::Wsl && host_is_local)
            .then(|| remote.target.clone()),
        None => match &workspace?.target {
            crate::core::session::RemoteTarget::Wsl { distro } => Some(distro.clone()),
            _ => None,
        },
    }
}

/// The directory the Files panel lists for a pane, spelled so the pane's
/// host can read it — `None` when no spelling can.
///
/// A cwd the host resolves natively is used as-is. Past that, only a pane
/// whose files sit in a WSL distro on this machine has another way in: its
/// POSIX cwd goes through the distro's `\\wsl$` share (#896 — handed to a
/// local `read_dir` raw, `/home/me` is `C:\home\me`, and the panel showed
/// "Could not be read"). A cwd that is already a Windows path came from the
/// Windows side of the pane and is readable as it stands. Anything else — a
/// shell ssh'd onward to a machine tty7 has no link to — has no spelling
/// here, and rooting the tree at it could only list nothing or the wrong
/// machine's files.
fn files_cwd(
    host_cwd: Option<std::path::PathBuf>,
    wsl_distro: Option<&str>,
    cwd: Option<std::path::PathBuf>,
) -> Option<std::path::PathBuf> {
    if host_cwd.is_some() {
        return host_cwd;
    }
    let distro = wsl_distro?;
    let cwd = cwd?;
    let spelled = cwd.to_string_lossy();
    match spelled.starts_with('/') {
        true => wsl_share_path(distro, &spelled),
        false => Some(cwd),
    }
}

/// A local path — a staged image, a copied or dropped file — as the pane's own
/// filesystem spells it.
///
/// A WSL pane shares this machine's disk but not its path syntax: an agent in
/// there reads `/mnt/c/…` and cannot open `C:\…` at all, which is why the
/// upload route skips WSL — there is nothing to copy, only a name to rewrite.
/// A path with no mapping falls back to the Windows one, which at least tells
/// the user where the file is.
fn local_path_for_pane(local: &str, shares_localhost: bool) -> String {
    if shares_localhost {
        return wsl_path(local).unwrap_or_else(|| local.to_string());
    }
    local.to_string()
}

/// Staging pastes under the SSH user's own home keeps them out of the
/// world-writable `/tmp`, where any local account could pre-create the
/// directory, read what lands in it, or swap a pasted file for one of its own
/// before the pane's agent opens it.
const REMOTE_CLIPBOARD_PATH: [&str; 3] = [".cache", "tty7", "clipboard"];

/// Owner-only, and *only* owner: a staging directory anyone else can enter is
/// one anyone else can read the pasted files out of.
const REMOTE_CLIPBOARD_MODE: u32 = 0o700;

/// How long a paste stays staged on the remote. Long enough to outlive any
/// conversation that still refers to it; a week of pasted spreadsheets is
/// what would otherwise pile up in the user's home forever.
const REMOTE_CLIPBOARD_TTL_SECS: u64 = 7 * 24 * 60 * 60;

/// A fresh name for one paste's own directory under the staging directory.
///
/// Each paste gets a directory so every file keeps its real name — which is
/// what the agent reads, and `report.xlsx` says far more than a hash — without
/// two pastes of the same name overwriting each other.
fn paste_dir_name() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    format!("paste-{nanos:x}{n:x}")
}

/// Whether a staging entry has outlived [`REMOTE_CLIPBOARD_TTL_SECS`]. An
/// entry with no mtime (`0`) is left alone: its age is unknown, not great.
fn staged_entry_expired(mtime: u64, now: u64) -> bool {
    mtime != 0 && now.saturating_sub(mtime) > REMOTE_CLIPBOARD_TTL_SECS
}

/// Remove the staging directory's expired entries. Best effort: a failure
/// here costs disk space, never a paste, so nothing is reported.
fn prune_remote_clipboard_dir(route: &crate::ui::sftp::SftpRoute, dir: &str) {
    let Ok(entries) = route.list(dir) else {
        return;
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    for entry in entries {
        if entry.name == "." || entry.name == ".." || !staged_entry_expired(entry.mtime, now) {
            continue;
        }
        remove_remote_tree(
            route,
            &crate::daemon::ssh::sftp::remote_join(dir, &entry.name),
            entry.kind,
            0,
        );
    }
}

/// Delete a remote file or directory tree. A symlink is removed as a link and
/// never followed — the tree is ours, where it points is not.
fn remove_remote_tree(
    route: &crate::ui::sftp::SftpRoute,
    path: &str,
    kind: crate::daemon::protocol::SftpEntryKind,
    depth: usize,
) {
    use crate::daemon::protocol::{SftpEntryKind, SftpOp};
    // A pasted folder is as deep as it was on disk; this bounds a pathological
    // one rather than any real one.
    const MAX_DEPTH: usize = 64;
    if kind != SftpEntryKind::Dir {
        route.op(SftpOp::RemoveFile {
            path: path.to_string(),
        });
        return;
    }
    if depth < MAX_DEPTH
        && let Ok(children) = route.list(path)
    {
        for child in children {
            if child.name == "." || child.name == ".." {
                continue;
            }
            let child_path = crate::daemon::ssh::sftp::remote_join(path, &child.name);
            remove_remote_tree(route, &child_path, child.kind, depth + 1);
        }
    }
    route.op(SftpOp::RemoveDir {
        path: path.to_string(),
    });
}

/// One local path handed to the remote: where it went and the transfer
/// carrying it, or why it never left.
struct PasteUpload {
    local: std::path::PathBuf,
    started: Result<StartedUpload, String>,
}

struct StartedUpload {
    remote: String,
    job: u64,
    is_dir: bool,
}

/// Start uploading `sources` into a new directory of their own under the
/// staging directory `dir`. Blocking, like everything that talks to the
/// daemon, so this runs off the UI thread. `Err` means the paste's directory
/// could not be made and nothing was started; a source that could not be
/// started on its own is reported in its own entry.
fn start_paste_uploads(
    route: &crate::ui::sftp::SftpRoute,
    pane_id: u64,
    dir: &str,
    sources: &[std::path::PathBuf],
) -> Result<Vec<PasteUpload>, String> {
    use crate::daemon::protocol::{SftpOp, SftpOpResult, SftpTransferKind, SftpTransferSpec};
    let paste_dir = crate::daemon::ssh::sftp::remote_join(dir, &paste_dir_name());
    if let SftpOpResult::Error(e) = route.op(SftpOp::Mkdir {
        path: paste_dir.clone(),
    }) {
        return Err(e);
    }
    Ok(sources
        .iter()
        .map(|local| {
            let started = (|| {
                let name = local
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .filter(|n| crate::daemon::ssh::sftp::safe_local_name(n))
                    .ok_or_else(|| format!("{} has no file name", local.display()))?;
                let is_dir = std::fs::metadata(local)
                    .map_err(|e| format!("{}: {e}", local.display()))?
                    .is_dir();
                let remote = crate::daemon::ssh::sftp::remote_join(&paste_dir, &name);
                let job = route.transfer_start(SftpTransferSpec {
                    pane_id,
                    kind: SftpTransferKind::Upload,
                    local: local.clone(),
                    remote: remote.clone(),
                    recursive: is_dir,
                })?;
                Ok(StartedUpload {
                    remote,
                    job,
                    is_dir,
                })
            })();
            PasteUpload {
                local: local.clone(),
                started,
            }
        })
        .collect())
}

/// Whether a prepared staging directory may be uploaded into.
///
/// The mode is what a `stat` reported *after* a `chmod 0700` the daemon
/// watched succeed, which is the ownership proof: POSIX only lets a file's
/// owner change its mode, so a directory tty7 can chmod and then observe at
/// exactly `0700` is one the SSH user owns and nobody else can enter. A
/// symlink is refused outright because `stat` follows links, so a link planted
/// at the staging path would otherwise be judged by its target.
fn staging_dir_is_safe(
    is_symlink: bool,
    kind: Option<crate::daemon::protocol::SftpEntryKind>,
    mode: u32,
) -> bool {
    use crate::daemon::protocol::SftpEntryKind;
    !is_symlink
        && matches!(kind, Some(SftpEntryKind::Dir))
        && mode & 0o7777 == REMOTE_CLIPBOARD_MODE
}

/// The staging directory to reuse on the next paste. Only a verified directory
/// is cached: a preparation that failed — a dropped link, a squatted path, a
/// remote with no POSIX `/home` — must be retried rather than latched, or
/// every later paste emits a remote path for a directory that was never
/// created.
fn staging_cache(prepared: &Result<String, String>) -> Option<String> {
    prepared.as_ref().ok().cloned()
}

/// Create and verify the per-user staging directory, answering the absolute
/// remote path to upload into. Blocking: every step is a daemon round trip
/// over the pane's SSH connection, so this only ever runs off the UI thread.
fn prepare_remote_clipboard_dir(route: &crate::ui::sftp::SftpRoute) -> Result<String, String> {
    use crate::daemon::protocol::{SftpOp, SftpOpResult};
    let home = match route.op(SftpOp::Realpath {
        path: ".".to_string(),
    }) {
        SftpOpResult::Link(home) if home.starts_with('/') => home,
        SftpOpResult::Error(e) => return Err(e),
        other => {
            return Err(format!(
                "the remote home directory is not a path: {other:?}"
            ));
        }
    };
    let mut dir = home;
    for component in REMOTE_CLIPBOARD_PATH {
        dir = crate::daemon::ssh::sftp::remote_join(&dir, component);
        // An existing directory fails here with EEXIST; the checks below are
        // what decide whether this one is ours, so the result carries no
        // information worth branching on.
        let _ = route.op(SftpOp::Mkdir { path: dir.clone() });
    }
    if let SftpOpResult::Link(target) = route.op(SftpOp::Readlink { path: dir.clone() }) {
        return Err(format!("{dir} is a symlink to {target}"));
    }
    if let SftpOpResult::Error(e) = route.op(SftpOp::Chmod {
        path: dir.clone(),
        mode: REMOTE_CLIPBOARD_MODE,
    }) {
        return Err(format!("{dir} is not owned by this session: {e}"));
    }
    match route.op(SftpOp::Stat { path: dir.clone() }) {
        SftpOpResult::Stat(entry)
            if staging_dir_is_safe(false, Some(entry.kind), entry.permissions) =>
        {
            Ok(dir)
        }
        SftpOpResult::Stat(entry) => Err(format!(
            "{dir} is not a private directory (mode {:o})",
            entry.permissions & 0o7777
        )),
        SftpOpResult::Error(e) => Err(e),
        other => Err(format!("unexpected reply for {dir}: {other:?}")),
    }
}

fn transcode_to_png(bytes: &[u8], format: gpui::ImageFormat) -> Option<Vec<u8>> {
    use gpui::ImageFormat as G;
    let src = match format {
        G::Png => image::ImageFormat::Png,
        G::Jpeg => image::ImageFormat::Jpeg,
        G::Webp => image::ImageFormat::WebP,
        G::Gif => image::ImageFormat::Gif,
        G::Bmp => image::ImageFormat::Bmp,
        G::Tiff => image::ImageFormat::Tiff,
        G::Ico => image::ImageFormat::Ico,
        G::Pnm => image::ImageFormat::Pnm,
        G::Svg => return None,
    };
    let decoded = image::load_from_memory_with_format(bytes, src).ok()?;
    let mut out = Vec::new();
    decoded
        .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
        .ok()?;
    Some(out)
}

fn validate_remote_clipboard_image(
    write: tty7_core::core::clipboard::ClipboardWrite,
) -> Result<(gpui::Image, Option<String>), String> {
    let (gpui_format, image_format) = match write.mime.as_str() {
        "image/png" => (gpui::ImageFormat::Png, image::ImageFormat::Png),
        "image/jpeg" | "image/jpg" => (gpui::ImageFormat::Jpeg, image::ImageFormat::Jpeg),
        "image/gif" => (gpui::ImageFormat::Gif, image::ImageFormat::Gif),
        "image/webp" => (gpui::ImageFormat::Webp, image::ImageFormat::WebP),
        _ => return Err("unsupported image MIME type".into()),
    };
    if image::guess_format(&write.data).ok() != Some(image_format) {
        return Err("image signature does not match its MIME type".into());
    }

    let mut reader =
        image::ImageReader::with_format(std::io::Cursor::new(&write.data), image_format);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(16_384);
    limits.max_image_height = Some(16_384);
    limits.max_alloc = Some(256 << 20);
    reader.limits(limits);
    reader
        .decode()
        .map_err(|e| format!("invalid or oversized image: {e}"))?;

    Ok((gpui::Image::from_bytes(gpui_format, write.data), write.id))
}

fn fallback_chain(family: &str, configured: &[String]) -> Vec<String> {
    let mut chain = configured.to_vec();
    let mut pin = |name: &str| {
        if family != name && !chain.iter().any(|f| f == name) {
            chain.push(name.to_string());
        }
    };
    for name in crate::core::config::platform_last_resort_fallbacks() {
        pin(name);
    }
    pin("Hack");
    chain
}

/// Put `chain` on the regular face and on the bold and italic ones.
///
/// Bold and italic never carry a chain of their own — `alt_font` copies theirs
/// off the regular face when they are built — so a rebuild that skipped them
/// would leave two of the three faces resolving against the old chain.
fn apply_fallback_chain(
    chain: Vec<String>,
    font: &mut Font,
    bold: &mut Option<Font>,
    italic: &mut Option<Font>,
) {
    let fallbacks = Some(gpui::FontFallbacks::from_fonts(chain));
    font.fallbacks = fallbacks.clone();
    if let Some(font) = bold {
        font.fallbacks = fallbacks.clone();
    }
    if let Some(font) = italic {
        font.fallbacks = fallbacks;
    }
}

impl TerminalView {
    pub fn spawn_shell_terminal_in(
        workspace: Option<crate::terminal::PaneWorkspace>,
        working_directory: Option<std::path::PathBuf>,
        restore_pane: Option<u64>,
        shell: Option<ShellSpec>,
        owner: Option<crate::core::session::WorkspaceId>,
    ) -> anyhow::Result<ShellParts> {
        let route = crate::terminal::PaneRoute::for_workspace(workspace.as_ref());
        let attached = match restore_pane {
            Some(id) => match RemoteTerminal::attach_on(&route, TermSize::new(80, 24), 8, 17, id) {
                Ok(terminal) => Some((terminal, id, None)),
                Err(e) if crate::terminal::attach_unanswered(&e) => {
                    // Not "gone": nobody answered, which a daemon still coming
                    // up also does. Whoever finds an orphaned shell later
                    // reads this line.
                    log::warn!("attach to pane {id} went unanswered ({e:#}); spawning fresh");
                    None
                }
                Err(e) if crate::terminal::attach_refused(&e) => {
                    log::info!("pane {id} is gone on its machine ({e:#}); spawning fresh");
                    None
                }
                // The daemon never got to say either way: the link to its
                // machine would not open, or broke before it answered. The pane
                // is most likely still running over there, so a fresh shell in
                // its place would orphan it — its scrollback, its agent session,
                // whatever it was doing — and put a stranger in its tab. Fail,
                // and let a retry reach the pane itself.
                Err(e) if !route.is_local() => {
                    log::info!("pane {id} could not be reached to reattach ({e:#})");
                    return Err(e.context(format!(
                        "could not reach pane {id}, which may still be running"
                    )));
                }
                Err(e) => {
                    log::info!("pane {id} is gone ({e:#}); spawning fresh");
                    None
                }
            },
            None => None,
        };
        let restored = attached.is_some();
        let (terminal, pane_id, shell_spec) = match attached {
            Some(parts) => parts,
            None => {
                // The pane this one stands in for is gone, but its screen may
                // not be: if the daemon kept a copy, the new pane opens showing
                // it, under a line saying the shell below is new. Asking costs
                // nothing when there is no copy — the daemon answers by
                // spawning the blank pane it would have spawned anyway.
                let restore = restore_pane.map(|pane_id| crate::daemon::protocol::RestoreFrom {
                    pane_id,
                    banner: Some(
                        crate::ui::i18n::t(crate::ui::i18n::L10nKey::PaneRestoredScreenBanner)
                            .to_string(),
                    ),
                });
                let (terminal, id) = RemoteTerminal::spawn_on(
                    &route,
                    TermSize::new(80, 24),
                    8,
                    17,
                    working_directory,
                    shell.clone(),
                    owner.map(|id| id.to_string()),
                    restore,
                )?;
                (terminal, id, shell)
            }
        };
        Ok(ShellParts {
            terminal,
            pane_id,
            shell_spec,
            workspace,
            restored,
            owner,
        })
    }

    pub fn from_shell_parts(
        parts: ShellParts,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut view = Self::with_terminal(parts.terminal, parts.pane_id, window, cx);
        view.shell_spec = parts.shell_spec;
        view.owner_workspace = parts.owner;
        view.restored = parts.restored;
        view.set_workspace(parts.workspace);
        view
    }

    pub(crate) fn restored(&self) -> bool {
        self.restored
    }

    pub fn owner_workspace(&self) -> Option<crate::core::session::WorkspaceId> {
        self.owner_workspace
    }

    /// Dials `spec` through the local daemon. `remote_start_dir` is a
    /// directory on the far host — see [`ClientMsg::SpawnNativeSsh`]'s `cwd`
    /// — and never a local one.
    ///
    /// [`ClientMsg::SpawnNativeSsh`]: crate::daemon::protocol::ClientMsg::SpawnNativeSsh
    pub fn spawn_native_ssh_terminal(
        spec: Box<crate::daemon::protocol::NativeSshSpec>,
        remote_start_dir: Option<std::path::PathBuf>,
    ) -> anyhow::Result<NativeSshParts> {
        let persist = Box::new(spec.without_secrets());
        let (terminal, pane_id) =
            RemoteTerminal::spawn_native_ssh(TermSize::new(80, 24), 8, 17, remote_start_dir, spec)?;
        Ok(NativeSshParts {
            terminal,
            pane_id,
            persist,
        })
    }

    pub fn from_native_ssh_parts(
        parts: NativeSshParts,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut view = Self::with_terminal(parts.terminal, parts.pane_id, window, cx);
        if let Some(name) = parts
            .persist
            .display_name
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty())
        {
            view.default_title = name.to_string();
            view.title = name.to_string();
        }
        view.ssh_spec = Some(parts.persist);
        view
    }

    fn with_terminal(
        terminal: RemoteTerminal,
        pane_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let config = cx.global::<Config>();
        let font_family = config.font_family.clone();
        let fallbacks = fallback_chain(&font_family, &config.font_fallbacks);
        let font_size = px(config.font_size);
        let line_height_mul = config.line_height;
        let font_features = config
            .font_features
            .as_ref()
            .map(crate::core::config::gpui_font_features);
        let report_mouse = config.mouse_reporting;
        let report_mouse_motion = config.mouse_motion_reporting;
        let prompt_editor = config.prompt_editor;
        let agent_detection_armed = !terminal.reattached();
        let mut font = gpui::font(font_family);
        font.fallbacks = Some(gpui::FontFallbacks::from_fonts(fallbacks.clone()));
        if let Some(features) = &font_features {
            font.features = features.clone();
        }
        let alt_font = |family: &Option<String>| {
            family.as_ref().map(|f| {
                let mut af = gpui::font(f.clone());
                af.fallbacks = Some(gpui::FontFallbacks::from_fonts(fallbacks.clone()));
                if let Some(features) = &font_features {
                    af.features = features.clone();
                }
                af
            })
        };
        let font_bold = alt_font(&config.font_family_bold);
        let font_italic = alt_font(&config.font_family_italic);

        let focus_handle = cx.focus_handle();

        let events = terminal.events.clone();
        cx.spawn(async move |this, cx| {
            let mut batch = Vec::new();
            while let Ok(ev) = events.recv().await {
                batch.push(ev);
                while let Ok(ev) = events.try_recv() {
                    batch.push(ev);
                }
                // Output reaches the screen through `handle_event`'s
                // `notify()`, which gpui scopes to windows currently
                // rendering this view. A pane in a background tab must stay
                // out of the frame loop entirely: refreshing the window
                // directly from here pinned the visible tab at full frame
                // rate whenever any hidden pane was producing output.
                let res = this.update(cx, |view, cx| {
                    let mut woke = false;
                    for ev in batch.drain(..) {
                        if matches!(ev, AlacEvent::Wakeup) && std::mem::replace(&mut woke, true) {
                            continue;
                        }
                        view.handle_event(ev, cx);
                    }
                });
                if res.is_err() {
                    break;
                }
            }
        })
        .detach();

        let focus_subs = vec![
            cx.on_focus_in(&focus_handle, window, |view, _window, cx| {
                view.cursor_visible = true;
                if view.keep_unread_on_focus {
                    view.keep_unread_on_focus = false;
                } else {
                    view.agent_result_unread = false;
                    view.note_agent_result_unread(cx);
                }
                view.report_focus_change(true);
                cx.notify();
            }),
            cx.on_blur(&focus_handle, window, |view, _window, cx| {
                view.report_focus_change(false);
                cx.notify();
            }),
        ];

        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(530))
                    .await;
                if this
                    .update_in(cx, |view, window, cx| {
                        // A pane can be focused once while it is being built, before
                        // its leaf is attached to the window. Moving focus away in
                        // that interval does not deliver the leaf a blur callback,
                        // so no flag a callback maintains can be trusted to say
                        // which pane the reader is on. The window's handle is
                        // authoritative here, just as it is in the paint path.
                        if view.focus_handle.is_focused(window) {
                            if cx.global::<Config>().cursor_blink {
                                view.cursor_visible = !view.cursor_visible;
                                cx.notify();
                            } else if !view.cursor_visible {
                                view.cursor_visible = true;
                                cx.notify();
                            }
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();

        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(300))
                    .await;
                if this
                    .update_in(cx, |view, window, cx| view.poll_foreground(window, cx))
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();

        super::color_scheme::watch(cx);

        let displayed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let entity_id = cx.entity().entity_id();
        cx.default_global::<DisplayedRegistry>()
            .0
            .lock()
            .unwrap()
            .insert(entity_id, displayed.clone());

        cx.on_release_in(window, move |view, window, cx| {
            if let Some(registry) = cx.try_global::<DisplayedRegistry>() {
                registry.0.lock().unwrap().remove(&entity_id);
            }
            view.terminal.detach_link();
            for image in view.terminal.images().take_for_release() {
                cx.drop_image(image, Some(window));
            }
        })
        .detach();

        window.focus(&focus_handle, cx);

        let history = super::history::load(&super::history::Scope::Local);
        let history_frecency =
            super::history::frecency_scores(&history.entries, &history.counts, &history.cwds, None);

        Self {
            terminal,
            host_id: crate::ui::host_ops::HostId::LOCAL,
            workspace: None,
            pane_id,
            shell_spec: None,
            owner_workspace: None,
            restored: false,
            ssh_spec: None,
            remote_clipboard_dir: None,
            remote_clipboard_write_in_flight: None,
            remote_clipboard_write_generation: 0,
            focus_handle,
            displayed,
            last_output_paint: None,
            output_paint_pending: false,
            font,
            font_bold,
            font_italic,
            font_features,
            font_size,
            line_height_mul,
            cell_width: px(8.),
            line_height: px(17.),
            grid_slack: px(0.),
            grid_buf: Vec::new(),
            grid_snap: None,
            frame_alt_screen: false,
            frame_has_selection: false,
            selecting: false,
            drag_scroll: None,
            drag_scroll_epoch: 0,
            scroll_anim: None,
            scroll_anim_epoch: 0,
            gesture_until: None,
            gesture_zoom: None,
            title: DEFAULT_TITLE.to_string(),
            pending_title: None,
            default_title: DEFAULT_TITLE.to_string(),
            relink_abandoned: false,
            relink_inflight: false,
            marked_text: String::new(),
            last_mouse_cell: None,
            mouse_grab: None,
            cell_geom: None,
            ime_anchor: None,
            report_mouse,
            report_mouse_motion,
            last_hover_cell: None,
            link_modifier_down: false,
            link_probes: Default::default(),
            link_repo_root: None,
            link_repo_root_pending: false,
            link_learned_roots: (crate::ui::host_ops::HostId::LOCAL, Vec::new()),
            context_menu_allowed: true,
            menu_link: None,
            scroll_debt: 0.,
            zoom_debt: 0.,
            scroll_frac: 0.,
            scroll_handle: TerminalScrollHandle::default(),
            search: None,
            cursor_visible: true,
            dim: 1.,
            search_focused: false,
            composer: None,
            composer_focused: false,
            copy_handed_back: false,
            search_case_sensitive: false,
            search_regex: false,
            search_regex_error: false,
            search_last_query: String::new(),
            search_scan_epoch: 0,
            search_scan_armed: false,
            bell_flash: false,
            bell_epoch: 0,
            last_at_prompt: false,
            last_typeahead_blocked: false,
            running_since: None,
            running_title: String::new(),
            running_agent: None,
            seen_agent: None,
            agent_detection_armed,
            last_agent_status: None,
            last_agent_session: (None, None),
            agent_turn_started: None,
            pending_finish_notice: None,
            agent_was_rich: false,
            agent_result_unread: false,
            keep_unread_on_focus: false,
            agent_status_seen: false,
            git_status_cwd: None,
            last_agent_activity: 0,
            cmd: CmdEditor::new(),
            prompt_editor,
            typeahead: Typeahead::new(),
            hold: GapHold::new(),
            history: history.entries,
            history_counts: history.counts,
            history_cwds: history.cwds,
            history_meta: history.meta,
            history_frecency,
            history_scope: super::history::Scope::Local,
            history_cache: Vec::new(),
            history_ready: true,
            history_seed_pending: false,
            history_load_gen: 0,
            ranked_cwd: None,
            history_nav: None,
            history_stash: String::new(),
            history_prefix: String::new(),
            last_word_nav: None,
            pending_history: None,
            completion: None,
            completion_generation: 0,
            editor_handoff: None,
            remote_completion_inflight: false,
            remote_completion_notice: None,
            reverse_search: None,
            integration_notice: None,
            integration_notice_shown: false,
            created_at: std::time::Instant::now(),
            editor_selecting: false,
            editor_select_gesture: false,
            editor_drag_word: None,
            editor_goal_col: None,
            hovered_link: None,
            _focus_subs: focus_subs,
        }
    }

    pub fn set_grid_size(
        &mut self,
        cols: usize,
        rows: usize,
        cell_width: Pixels,
        line_height: Pixels,
        scale: f32,
        cx: &mut Context<Self>,
    ) {
        // A column change reflows every wrapped line, and a match point is an
        // absolute (line, column) against the width it was scanned at — so
        // the highlights keep washing the *old* positions until something
        // rescans. Output rescans them (`Wakeup` → refresh), but a quiet
        // local pane has no output coming: without this the drift outlasts
        // the resize indefinitely (#586). Rescan with the output path's
        // discipline — it keeps the selection and never scrolls. Rows alone
        // reflow nothing, so a height-only drag stays cheap.
        let cols_changed = cols != self.terminal.size().cols;
        if (cols, rows) != (self.terminal.size().cols, self.terminal.size().rows) {
            self.last_hover_cell = None;
            self.hovered_link = None;
        }
        self.cell_width = cell_width;
        self.line_height = line_height;
        // Report the cell size to the child in *device* pixels (logical × display
        // scale), so `ws_xpixel`/`ws_ypixel` describe the real framebuffer. A
        // pixel-aware program like terminal-browser renders its frame at that
        // native resolution; painted back into logical-pixel bounds, gpui blits
        // it ~1:1 on the framebuffer instead of upscaling a half-resolution
        // bitmap (which looked soft and magnified on Retina). This is what
        // kitty/ghostty report. `self.cell_width` stays logical — glyph layout
        // and mouse mapping work in logical pixels.
        let scale = if scale.is_finite() && scale > 0. {
            scale
        } else {
            1.
        };
        self.terminal.resize(
            TermSize::new(cols, rows),
            (cell_width.as_f32() * scale).round().max(1.) as u16,
            (line_height.as_f32() * scale).round().max(1.) as u16,
        );
        if cols_changed && self.search.is_some() {
            self.refresh_matches_after_output(cx);
        }
    }

    pub fn cwd(&self) -> Option<std::path::PathBuf> {
        self.terminal.foreground_cwd()
    }

    /// The title this pane is showing, or `None` while it is still answering
    /// to the app's own name — see [`stated_title`]. The label ladder reads
    /// this where the machine tree reads
    /// [`PaneRecord::osc_title`](tty7_core::core::machine::PaneRecord::osc_title),
    /// which is what lets the tab strip and the switcher name a tab the same
    /// way.
    pub(crate) fn stated_title(&self) -> Option<&str> {
        stated_title(&self.title)
    }

    /// `name` with the suffix that says how this pane ended.
    fn ended_title(&self, name: &str) -> String {
        let key = if self.workspace().is_some() && !self.terminal.child_exited() {
            L10nKey::PaneTitleDisconnected
        } else {
            L10nKey::PaneTitleProcessExited
        };
        t_fmt(key, &[("title", name)])
    }

    /// Sets how opaque the pane wants this terminal painted; the pane leaf
    /// calls this every frame while rendering, and the terminal element
    /// blends its colours toward the window background during paint (see
    /// [`Self::dim`] for why that beats an element-opacity style). The
    /// element resets the value to 1.0 at the end of every paint, so a
    /// render site that forgets to set it gets full brightness next frame —
    /// never a stale dim.
    pub(crate) fn set_dim(&mut self, dim: f32) {
        self.dim = dim;
    }

    pub fn remote_context(&self) -> Option<RemoteContext> {
        self.terminal.remote_context()
    }

    pub fn local_cwd(&self) -> Option<std::path::PathBuf> {
        self.paths_are_local().then(|| self.cwd())?
    }

    fn paths_are_local(&self) -> bool {
        self.remote_context().is_none() && self.host_id.is_local()
    }

    /// The directory a `~` in this pane's paths stands for, for anything that
    /// draws one of them shortened.
    ///
    /// The pane's own host answers, never this machine on its behalf (#580).
    /// A shell that has ssh'd somewhere gets no answer at all: the paths it
    /// reports are on a third machine tty7 has no link to, and neither this
    /// laptop's home nor the pane host's describes it — the same reason #568
    /// stopped resolving file links in those panes.
    pub fn display_home(&self, cx: &gpui::App) -> Option<std::path::PathBuf> {
        match self.remote_context().is_some() {
            true => None,
            false => crate::ui::path_display::home_for_host(cx, self.host_id),
        }
    }

    pub fn spawnable_cwd(&self) -> Option<std::path::PathBuf> {
        self.remote_context().is_none().then(|| self.cwd())?
    }

    pub fn host(&self, cx: &gpui::App) -> Option<crate::ui::host_ops::SharedHost> {
        crate::ui::host_registry::HostRegistry::lookup(cx, self.host_id)
    }

    pub fn host_id(&self) -> crate::ui::host_ops::HostId {
        self.host_id
    }

    pub fn workspace(&self) -> Option<&crate::terminal::PaneWorkspace> {
        self.workspace.as_ref()
    }

    pub fn set_workspace(&mut self, workspace: Option<crate::terminal::PaneWorkspace>) {
        self.host_id = workspace
            .as_ref()
            .map_or(crate::ui::host_ops::HostId::LOCAL, |w| w.target.host_id());
        // The pane answers to its workspace's name from here on: untitled tabs
        // show it, and a dead link's "— disconnected" suffix hangs off it
        // instead of the bare app name.
        if let Some(label) = workspace.as_ref().and_then(|w| w.label.clone()) {
            if self.title == self.default_title {
                self.title = label.clone();
            }
            self.default_title = label;
        }
        self.workspace = workspace;
    }

    pub fn pane_route(&self) -> crate::terminal::PaneRoute {
        crate::terminal::PaneRoute::for_workspace(self.workspace.as_ref())
    }

    fn accepts_input(&self, cx: &gpui::App) -> bool {
        // A local pane has no `PaneWorkspace`, but the window that owns it can
        // still have been taken over by a remote client.
        let Some(ws) = self
            .workspace()
            .map(|w| w.workspace)
            .or(self.owner_workspace)
        else {
            return true;
        };
        crate::ui::remote_workspace::workspace_accepts_input(cx, ws)
    }

    /// See [`RemoteTerminal::replay_settled`]: raised once the link this pane
    /// adopted last has finished replaying.
    pub fn replay_settled(&self) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
        self.terminal.replay_settled()
    }

    /// Whether the app last declared this pane on screen (see
    /// [`declare_displayed`]).
    pub fn is_displayed(&self) -> bool {
        self.displayed.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn relink_plan(&self) -> (u64, TermSize, u16, u16) {
        (
            self.pane_id,
            self.terminal.size(),
            self.cell_width.as_f32().round() as u16,
            self.line_height.as_f32().round() as u16,
        )
    }

    pub fn adopt_relink(
        &mut self,
        stream: crate::daemon::transport::Stream,
        buffered: Vec<u8>,
        route: &crate::terminal::PaneRoute,
        size: TermSize,
        cell_w: u16,
        cell_h: u16,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        self.remote_clipboard_write_generation =
            self.remote_clipboard_write_generation.wrapping_add(1);
        self.remote_clipboard_write_in_flight = None;
        self.terminal
            .adopt_relink(stream, buffered, route, size, cell_w, cell_h)?;
        self.relink_abandoned = false;
        self.relink_inflight = false;
        self.title = self.default_title.clone();
        cx.notify();
        Ok(())
    }

    pub fn detach_link(&mut self, cx: &mut Context<Self>) {
        self.terminal.detach_link();
        cx.notify();
    }

    pub fn host_cwd(&self) -> Option<std::path::PathBuf> {
        self.cwd_is_on_host().then(|| self.cwd())?
    }

    fn cwd_is_on_host(&self) -> bool {
        cwd_is_on_host(!self.paths_are_local(), self.host_id.is_local())
    }

    pub fn agent(&self) -> Option<crate::core::cli_agent::CLIAgent> {
        self.terminal.foreground_agent()
    }

    pub fn agent_session(&self) -> Option<crate::core::cli_agent::AgentSessionState> {
        self.terminal.agent_session()
    }

    /// What this pane is in the middle of, when it can say so. `None` means
    /// either nothing is running or the shell never told us — and a terminal
    /// that guessed would raise this question on every single close.
    pub fn busy(&self) -> Option<PaneBusy> {
        use crate::core::cli_agent::AgentStatus;
        // `Done` is the opposite of busy: the turn is over, and the badge
        // saying so is exactly what sends a reader to close the tab. Only a
        // turn still in flight — running, or stopped on a question — is work
        // that closing would cut short.
        if let Some(agent) = self.agent()
            && self
                .agent_session()
                .is_some_and(|s| matches!(s.status, AgentStatus::Working | AgentStatus::Waiting))
        {
            return Some(PaneBusy::Agent(agent.display_name()));
        }
        // Without shell integration `at_prompt` is permanently false, so
        // `running_since` is permanently Some. Only trust it when the shell is
        // actually reporting.
        if !self.terminal.shell_active() {
            return None;
        }
        self.running_since?;
        // Prefer what the shell said it was running. `running_title` is only
        // the window title as it stood when the command began, and a prompt
        // that titles by directory — a very common setup — made this ask
        // "tty7 is still running. Closing ends it." about a folder. The
        // OSC 133;C mark carries the submitted line itself.
        let named = Some(clamp_command(&unescape_mark_text(
            &self.terminal.running_command(),
        )))
        .filter(|t| !t.is_empty());
        Some(PaneBusy::Command(match named {
            Some(cmd) => cmd,
            None => match self.running_title.trim().is_empty() {
                true => self.title.clone(),
                false => self.running_title.clone(),
            },
        }))
    }

    pub fn agent_result_unread(&self) -> bool {
        self.agent_result_unread
    }

    pub fn mark_agent_result_unread(&mut self, refocus_incoming: bool, cx: &mut App) {
        self.agent_result_unread = true;
        self.keep_unread_on_focus = refocus_incoming;
        self.note_agent_result_unread(cx);
    }

    /// Leave what the reader has seen of this pane's agent where the pane's
    /// next view will look for it — see [`AgentReadMarks`]. A mark left at any
    /// status other than `Done` never vouches for a finished turn, but it still
    /// records that this app was watching: a turn that was running when the
    /// view went and finished before the next one came must badge.
    fn record_agent_read_mark(&self, turns: u64, cx: &mut App) {
        cx.default_global::<AgentReadMarks>().0.insert(
            (self.host_id, self.pane_id),
            AgentReadMark {
                session: self.last_agent_session.clone(),
                status: self.last_agent_status,
                turns,
                unread: self.agent_result_unread,
            },
        );
    }

    /// Carry a change to the badge alone into the mark the last status left.
    fn note_agent_result_unread(&self, cx: &mut App) {
        if !cx.has_global::<AgentReadMarks>() {
            return;
        }
        let key = (self.host_id, self.pane_id);
        if let Some(mark) = cx.global_mut::<AgentReadMarks>().0.get_mut(&key) {
            mark.unread = self.agent_result_unread;
        }
    }

    pub fn git_status(&self, cx: &App) -> Option<crate::terminal::git_status::GitStatus> {
        let cwd = self.git_status_cwd.as_ref()?;
        cx.try_global::<crate::terminal::git_status::GitStatusCache>()?
            .status_for(self.host_id, cwd)
    }

    pub fn git_status_cwd(&self) -> Option<&std::path::Path> {
        self.git_status_cwd.as_deref()
    }

    /// Retry unknown and negative repo answers. A transient discovery failure
    /// must not leave an idle pane in Ungrouped until it moves or restarts.
    ///
    /// Read-only on purpose: this runs on every poll tick, and the cache is a
    /// global whose every mutable touch redraws the window — while a probe is
    /// in flight or throttled, the answer has to be "no" at no cost.
    fn git_retry_due(&self, cx: &App) -> bool {
        let Some(cwd) = self.git_status_cwd.as_deref() else {
            return false;
        };
        let Some(cache) = cx.try_global::<crate::terminal::git_status::GitStatusCache>() else {
            return false;
        };
        cache.retry_due(self.host_id, cwd, GIT_RETRY_GAP)
    }

    /// Plant the cwd the git-status poll would have found. For tests that
    /// need a pane to look like it is sitting somewhere known — a real poll
    /// needs a live shell reporting a directory, which a quiet test pane has
    /// no way to do.
    #[cfg(test)]
    pub(crate) fn set_git_status_cwd_for_test(&mut self, cwd: Option<std::path::PathBuf>) {
        self.git_status_cwd = cwd;
    }

    /// The directory this pane's *work* is happening in — what every panel
    /// that answers "where am I?" should show.
    ///
    /// [`Self::cwd`] is the kernel's idea: the cwd of the foreground process.
    /// That is right for a shell, and wrong for a coding agent, because an
    /// agent moving into a git worktree does not `chdir` — the `claude`
    /// process stays where it was launched while the session works somewhere
    /// else entirely. The hook stream carries the agent's own cwd for exactly
    /// this reason (`AgentSessionState::cwd`), and the git-status poll already
    /// folds the two together into `git_status_cwd`; this reads that result
    /// back out under a name that doesn't imply it's only about git.
    ///
    /// `git_status_cwd` is only ever set for a pane whose paths belong to its
    /// host, so the fallback here is what decides that: this one takes any
    /// cwd, [`Self::effective_host_cwd`] takes only one the host can resolve.
    pub fn effective_cwd(&self) -> Option<std::path::PathBuf> {
        self.git_status_cwd.clone().or_else(|| self.cwd())
    }

    /// [`Self::effective_cwd`], restricted to paths the pane's host can act
    /// on — for callers that will hand the result to a `Host` call.
    pub fn effective_host_cwd(&self) -> Option<std::path::PathBuf> {
        self.git_status_cwd.clone().or_else(|| self.host_cwd())
    }

    /// The directory the Files panel roots its tree at — see [`files_cwd`].
    ///
    /// Follows a coding agent the way [`Self::effective_cwd`] does. A WSL
    /// pane gets no `git_status_cwd` (its paths are not its host's), so the
    /// agent's own cwd is read here directly before the shell's.
    pub fn files_cwd(&self) -> Option<std::path::PathBuf> {
        let distro = wsl_share_distro(
            self.terminal.remote_context().as_ref(),
            self.workspace.as_ref(),
            self.host_id.is_local(),
        );
        let cwd = self
            .terminal
            .agent_session()
            .and_then(|s| s.cwd)
            .or_else(|| self.cwd());
        files_cwd(self.effective_host_cwd(), distro.as_deref(), cwd)
    }

    pub fn refresh_git_status_now(&mut self, cx: &mut Context<Self>) {
        let cwd = self.git_status_cwd.clone();
        if cwd.is_some() {
            self.refresh_git_status(cwd, GitRefresh::Opportunistic, cx);
        }
    }

    pub fn selection_text(&self) -> Option<String> {
        self.terminal
            .term
            .lock()
            .selection_to_string()
            .filter(|t| !t.trim().is_empty())
    }

    pub fn send_agent_prompt(&self, prompt: &str) {
        self.terminal
            .write(crate::core::agent_prompt::submit_bytes(prompt));
    }

    pub fn run_command_line(&self, cmd: &str) {
        self.terminal.write(format!("{cmd}\r").into_bytes());
    }

    pub fn shell_spec(&self) -> Option<ShellSpec> {
        self.shell_spec.clone()
    }

    /// The shell binary this pane is running, for the path-quoting rules.
    ///
    /// `None` before the pane has resolved one, which [`quote_for_shell`]
    /// answers from the platform — PowerShell on Windows, POSIX elsewhere.
    /// The one pane that guess is wrong for is a cmd.exe pane that has not
    /// reported in yet.
    pub(super) fn shell_program(&self) -> Option<String> {
        self.shell_spec.as_ref().map(|s| s.program.clone())
    }

    pub fn ssh_spec(&self) -> Option<Box<crate::daemon::protocol::NativeSshSpec>> {
        self.ssh_spec.clone()
    }

    pub fn ssh_phase(&self) -> Option<crate::daemon::protocol::SshPhase> {
        self.terminal.ssh_phase()
    }

    pub fn ssh_disconnected(&self) -> bool {
        self.ssh_spec.is_some() && self.terminal.exited
    }

    /// Whether this pane is a workspace pane whose link died under it — the
    /// far-end session should still be alive, so the link supervisor keeps
    /// asking for it back. A child that exited is over, not disconnected, and
    /// a pane whose machine already refused the relink is past asking.
    pub fn wants_relink(&self) -> bool {
        self.workspace.is_some()
            && self.terminal.exited
            && !self.terminal.child_exited()
            && !self.relink_abandoned
            && !self.relink_inflight
    }

    /// Claims this pane for one relink attempt. Every path that dials for a
    /// pane calls this first, so the other paths leave it alone until the
    /// attempt reports back through `relink_settled` or `adopt_relink`.
    pub fn mark_relinking(&mut self) {
        self.relink_inflight = true;
    }

    /// Releases the claim `mark_relinking` took, for the attempts that end
    /// without a stream to adopt. A pane freed this way is up for asking
    /// again on the next sweep.
    pub fn relink_settled(&mut self) {
        self.relink_inflight = false;
    }

    /// Records that this pane's machine refused to give the pane back — it is
    /// gone at the far end — so the link supervisor stops asking. The pane
    /// keeps its disconnected face; only the retrying stops.
    pub fn abandon_relink(&mut self) {
        self.relink_abandoned = true;
        self.relink_inflight = false;
    }

    /// Takes a title the program set, and gives it to the tab only once it has
    /// stood for `TITLE_SETTLE`.
    ///
    /// Nearly every prompt framework titles the tab with the command it is
    /// about to run and puts the old title back at the next prompt — that is
    /// where a tab's process name comes from. For a command that finishes in a
    /// blink both edges land within a few frames of each other, so the label
    /// flashed the command and snapped back, which reads as a rendering glitch
    /// rather than as information. Holding the change means a command has to
    /// actually still be running to name the tab.
    ///
    /// A title that reverts before it lands never happens at all: the revert
    /// matches what the tab already shows and just drops the pending one. A
    /// program that keeps rewriting its title — a download writing progress
    /// there — still updates, because the wait already in flight adopts
    /// whatever the newest title is when it elapses rather than starting over.
    fn set_title_when_settled(&mut self, title: String, cx: &mut Context<Self>) {
        match settle_title(&self.title, self.pending_title.is_some(), &title) {
            TitleSettle::Revert => self.pending_title = None,
            TitleSettle::Queue => self.pending_title = Some(title),
            TitleSettle::QueueAndWait => {
                self.pending_title = Some(title);
                cx.spawn(async move |view, cx| {
                    cx.background_executor().timer(TITLE_SETTLE).await;
                    view.update(cx, |view, cx| {
                        if let Some(title) = view.pending_title.take() {
                            view.title = title;
                            cx.notify();
                        }
                    })
                    .ok();
                })
                .detach();
            }
        }
    }

    fn poll_remote_clipboard_write(&mut self, cx: &mut Context<Self>) {
        if self.remote_clipboard_write_in_flight.is_some() {
            return;
        }
        let write = loop {
            let Some(write) = self.terminal.pop_clipboard_write() else {
                return;
            };
            if allows_remote_clipboard_write(self.workspace.as_ref(), self.ssh_spec.as_deref()) {
                break write;
            }
            self.terminal.finish_clipboard_write();
            if write.mime != tty7_core::core::clipboard::TEXT_PLAIN_MIME {
                self.terminal.write(tty7_core::core::clipboard::response(
                    write.id.as_deref(),
                    "EPERM",
                ));
            }
        };

        if write.mime == tty7_core::core::clipboard::TEXT_PLAIN_MIME {
            self.terminal.finish_clipboard_write();
            match String::from_utf8(write.data) {
                Ok(text) => cx.write_to_clipboard(ClipboardItem::new_string(text)),
                Err(_) => log::warn!("refusing remote clipboard text: not valid UTF-8"),
            }
            self.poll_remote_clipboard_write(cx);
            return;
        }

        let generation = self.remote_clipboard_write_generation;
        self.remote_clipboard_write_in_flight = Some(generation);
        let request_id = write.id.clone();
        cx.spawn(async move |view, cx| {
            let validated = cx
                .background_spawn(async move { validate_remote_clipboard_image(write) })
                .await;
            view.update(cx, |view, cx| {
                if view.remote_clipboard_write_in_flight != Some(generation) {
                    return;
                }
                view.remote_clipboard_write_in_flight = None;
                view.terminal.finish_clipboard_write();
                match validated {
                    Ok((image, id)) => {
                        cx.write_to_clipboard(ClipboardItem::new_image(&image));
                        view.terminal
                            .write(tty7_core::core::clipboard::response(id.as_deref(), "DONE"));
                    }
                    Err(reason) => {
                        log::warn!("refusing remote clipboard image: {reason}");
                        view.terminal.write(tty7_core::core::clipboard::response(
                            request_id.as_deref(),
                            "EINVAL",
                        ));
                    }
                }
                view.poll_remote_clipboard_write(cx);
            })
            .ok();
        })
        .detach();
    }

    /// Limit only output-driven invalidations. The event reader must stay
    /// responsive to PTY queries, clipboard requests and child exits.
    fn repaint_on_output(&mut self, cx: &mut Context<Self>) {
        const FRAME: std::time::Duration = std::time::Duration::from_nanos(1_000_000_000 / 60);
        if !self.is_displayed() || self.output_paint_pending {
            return;
        }
        let now = cx.background_executor().now();
        let elapsed = self
            .last_output_paint
            .map_or(FRAME, |last| now.duration_since(last));
        if elapsed >= FRAME {
            self.last_output_paint = Some(now);
            cx.notify();
            return;
        }

        // Flush the last partial frame even if the burst stops here.
        self.output_paint_pending = true;
        let timer = cx.background_executor().timer(FRAME - elapsed);
        cx.spawn(async move |this, cx| {
            timer.await;
            let _ = this.update(cx, |view, cx| {
                view.output_paint_pending = false;
                if view.is_displayed() {
                    view.last_output_paint = Some(cx.background_executor().now());
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn handle_event(&mut self, ev: AlacEvent, cx: &mut Context<Self>) {
        self.terminal.poll_exited();
        self.sync_typeahead_owner();
        self.poll_remote_clipboard_write(cx);
        if self.terminal.has_pending_auth() {
            cx.emit(AuthPromptReady);
        }
        match ev {
            AlacEvent::Wakeup => {
                // The grid moved under whatever the search bar last measured.
                self.note_output_under_search(cx);
                // Only a pane that is on screen repaints on output. The
                // chrome's per-frame entity reads keep every pane in the
                // window's tracked set, so an ungated notify from a
                // background tab would dirty the window at output rate.
                self.repaint_on_output(cx);
            }
            AlacEvent::Title(title) => self.set_title_when_settled(title, cx),
            AlacEvent::ResetTitle => self.set_title_when_settled(self.default_title.clone(), cx),
            AlacEvent::PtyWrite(text) => self.terminal.write(text.into_bytes()),
            AlacEvent::ChildExit(_) | AlacEvent::Exit => {
                self.terminal.exited = true;
                // Nothing is left to settle, and a title still waiting its turn
                // would land on top of the state below a moment from now.
                self.pending_title = None;
                // The pane keeps answering to its own name (an SSH pane's
                // host, #438) — only the state suffix is localized (#602).
                self.title = self.ended_title(&self.default_title);
                if self.terminal.child_exited() {
                    cx.emit(ChildExited);
                }
                cx.notify();
            }
            AlacEvent::ClipboardStore(_, text) => {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
            }
            AlacEvent::ClipboardLoad(_, fmt) => {
                if let Some(text) = cx.read_from_clipboard().and_then(|c| c.text()) {
                    self.terminal.write(fmt(&text).into_bytes());
                }
            }
            AlacEvent::ColorRequest(idx, fmt) => {
                let theme = cx.theme();
                let rgb = match idx {
                    256 => super::palette::hsla_to_rgb(theme.foreground),
                    257 => super::palette::hsla_to_rgb(theme.background),
                    258 => super::palette::hsla_to_rgb(theme.caret),
                    i => self.terminal.palette[i.min(255)],
                };
                self.terminal.write(fmt(rgb).into_bytes());
            }
            AlacEvent::Bell => match cx.global::<Config>().bell {
                BellMode::None => {}
                BellMode::Visual => self.flash_bell(cx),
                BellMode::Audible => {
                    if !ring_system_bell() {
                        self.flash_bell(cx);
                    }
                }
                BellMode::Both => {
                    ring_system_bell();
                    self.flash_bell(cx);
                }
            },
            AlacEvent::TextAreaSizeRequest(fmt) => {
                let size = self.terminal.size();
                let reply = fmt(alacritty_terminal::event::WindowSize {
                    num_lines: size.rows as u16,
                    num_cols: size.cols as u16,
                    cell_width: self.cell_width.as_f32().round() as u16,
                    cell_height: self.line_height.as_f32().round() as u16,
                });
                self.terminal.write(reply.into_bytes());
            }
            _ => {}
        }
    }

    fn report_focus_change(&self, focused: bool) {
        let mode = *self.terminal.term.lock().mode();
        if let Some(bytes) = focus_report_bytes(mode, focused) {
            self.terminal.write(bytes);
        }
    }

    fn on_key_down(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let copy_handed_back = std::mem::take(&mut self.copy_handed_back);
        let link_dropped_on_a_remote_pane =
            self.workspace().is_some() && !self.terminal.child_exited();
        if self.terminal.exited && !link_dropped_on_a_remote_pane {
            return;
        }
        if self.integration_notice.take().is_some() {
            cx.notify();
        }
        // The remote-listing failure pill goes away on the next keystroke
        // too — by then the user has seen it (#585).
        if self.remote_completion_notice.take().is_some() {
            cx.notify();
        }
        let reshaped = if cfg!(target_os = "macos") {
            super::input::reshape_option_keystroke(
                &ev.keystroke,
                cx.global::<Config>().macos_option_as_alt,
            )
        } else {
            None
        };
        let ks = reshaped.as_ref().unwrap_or(&ev.keystroke);
        let m = &ks.modifiers;

        if self.composer_focused {
            if ks.key == "escape" {
                self.composer_escape(window, cx);
                cx.stop_propagation();
            } else if ks.key == "c" && m.control && !m.platform && !m.alt && !m.shift {
                self.composer_interrupt(window, cx);
                cx.stop_propagation();
            }
            return;
        }

        if self.search.is_some() && self.search_focused {
            if ks.key == "escape" {
                self.close_search(window, cx);
                cx.stop_propagation();
            }
            return;
        }

        // The Copy action handed its chord back: a kitty app owns the keyboard
        // and nothing is selected. Confirm the keystroke actually matches a
        // single-keystroke Copy binding (so a menu or palette dispatch cannot
        // hijack the next unrelated key), encode it from one reading of the
        // keyboard modes so it cannot leave as ETX if the app drops the
        // protocol in between, and keep it out of the interrupt bookkeeping
        // below: CSI 99;6u is not an interrupt.
        if copy_handed_back
            && window
                .bindings_for_action(&CopyText)
                .iter()
                .any(|b| matches!(b.keystrokes(), [only] if ks.should_match(only)))
        {
            let flags = self.key_flags();
            if flags.kitty_active() && !self.input_active() {
                if let Some(bytes) = super::input::keystroke_to_bytes(ks, flags) {
                    self.send_shortcut_bytes(&bytes, ks.key.as_str(), cx);
                }
            }
            cx.stop_propagation();
            return;
        }

        // Cmd+C with nothing selected goes to the foreground app, which can
        // only be told about Cmd through the kitty protocol. Cmd+X is left
        // out: it falls through even over a terminal selection, which sending
        // it would clear. No other Cmd chord gains a Super report, so ⌃⌘F and
        // ⌃⌘Space still send nothing and reach the menu.
        let mut cmd_c_fell_through = false;
        if m.platform && !m.control && !m.alt {
            match self.handle_cmd_shortcut(ks, window, cx) {
                CmdKey::Consumed => {
                    cx.stop_propagation();
                    return;
                }
                CmdKey::Bubble => return,
                CmdKey::FallThrough => cmd_c_fell_through = ks.key == "c",
            }
        }

        // Ctrl+V is not here: off macOS it is the `AlternatePaste` binding,
        // which the keymap withholds on the alternate screen so a full-screen
        // program gets its SYN, and which the user can retire outright. Copy
        // and cut stay, because both answer a selection this view owns and
        // fall through to the PTY when there is none.
        //
        // Ctrl+Shift+C/X are the keymap's alone: rebinding Copy has to retire
        // Ctrl+Shift+C, which it cannot if this path answers it too.
        if cfg!(not(target_os = "macos"))
            && m.control
            && !m.platform
            && !m.alt
            && !m.shift
            && matches!(ks.key.as_str(), "c" | "x")
        {
            match self.handle_cmd_shortcut(ks, window, cx) {
                CmdKey::Consumed => {
                    cx.stop_propagation();
                    return;
                }
                CmdKey::Bubble | CmdKey::FallThrough => {}
            }
        }

        if !self.accepts_input(cx) {
            return;
        }

        #[cfg(target_os = "macos")]
        if !window.has_pending_keystrokes() && super::input::defer_to_ime(ks, self.key_flags()) {
            return;
        }

        if self.input_active() {
            self.handle_editor_key(ks, cx);
            cx.stop_propagation();
            return;
        }

        // Ctrl-R landing on the PTY is only worth a notice when the user still
        // expects tty7's menu. With the prompt editor off, the shell owning
        // Ctrl-R is exactly what was asked for.
        if m.control
            && !m.platform
            && !m.alt
            && ks.key == "r"
            && self.prompt_editor
            && cx.global::<Config>().history_search
        {
            self.note_integration_gap(cx);
        }

        if m.control && !m.platform && !m.alt && ks.key == "c" && self.handoff_active() {
            // A Tab/unknown-chord handoff leaves the daemon at_prompt: the shell
            // never saw Enter, so there is no C mark. Ctrl-C makes readline draw
            // a fresh prompt whose A/B report is consequently true -> true and
            // does not advance prompt_cycle. Remember this report boundary so
            // that fresh prompt can still return ownership to the local editor.
            let seq = self.terminal.prompt_seq();
            if let Some(handoff) = self.editor_handoff.as_mut() {
                handoff.interrupt_seq = Some(seq);
            }
        }

        let kitty = self.key_flags();
        let bytes = if cmd_c_fell_through {
            super::input::cmd_fallthrough_to_bytes(ks, kitty)
        } else {
            super::input::keystroke_to_bytes(ks, kitty)
        };
        if let Some(bytes) = bytes {
            let plain = !m.control && !m.alt && !m.platform;
            let boundary = typeahead_boundary(ks.key.as_str(), m);
            let interrupt = boundary.is_some();
            let shell_owns_prompt = self.shell_owns_prompt();
            let held = plain
                && ks.key == "backspace"
                && !shell_owns_prompt
                && self.gap_holdable()
                && match self.hold.hold_backspace(&bytes) {
                    Verdict::Held(arm) => {
                        if let Some(epoch) = arm {
                            self.arm_hold_timer(epoch, cx);
                        }
                        true
                    }
                    Verdict::Passthrough => false,
                };
            if !held {
                self.release_hold();
                if let Some(boundary) = boundary.filter(|_| !shell_owns_prompt) {
                    // Ctrl-C interrupts and Ctrl-D can close the foreground reader.
                    // Discard the gap before sending either so a prompt transition
                    // cannot turn the pending record into a later Ctrl-U.
                    self.observe_typeahead(boundary);
                }
                self.terminal.write(bytes);
                if !shell_owns_prompt && !interrupt {
                    self.observe_typeahead(RawInput::Key {
                        key: ks.key.as_str(),
                        plain,
                    });
                }
            }
            self.cursor_visible = true;
            self.jump_to_prompt();
            cx.notify();
            cx.stop_propagation();
        }
    }

    fn send_shortcut_bytes(&mut self, bytes: &[u8], key: &str, cx: &mut Context<Self>) {
        let shell_owns_prompt = self.shell_owns_prompt();
        self.release_hold();
        self.send_to_pty(bytes, cx);
        if !shell_owns_prompt {
            let alt = self.on_alt_screen();
            self.typeahead
                .observe(RawInput::Key { key, plain: false }, alt);
        }
    }

    fn handle_cmd_shortcut(
        &mut self,
        ks: &gpui::Keystroke,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> CmdKey {
        let m = &ks.modifiers;
        match ks.key.as_str() {
            "c" => {
                if self.copy_contextual(m.control, false, cx) {
                    CmdKey::Consumed
                } else {
                    CmdKey::FallThrough
                }
            }
            "x" => {
                if self.cut_contextual(cx) {
                    CmdKey::Consumed
                } else {
                    CmdKey::FallThrough
                }
            }
            // Cmd+V only: macOS leaves `PasteText` unbound and pastes from
            // here, and Cmd carries no control code to lose. The Ctrl+V half
            // of this key lives in the keymap as `AlternatePaste`.
            "v" => {
                self.paste_from_clipboard(cx);
                CmdKey::Consumed
            }
            "a" => {
                self.select_all_contextual(cx);
                CmdKey::Consumed
            }
            "z" => {
                self.undo_edit(m.shift, cx);
                CmdKey::Consumed
            }
            "left" => {
                if self.input_active() {
                    self.editor_move_edge(false, m.shift);
                    cx.notify();
                } else if cfg!(target_os = "macos") && self.accepts_input(cx) {
                    self.send_shortcut_bytes(&[0x01], "a", cx);
                }
                CmdKey::Consumed
            }
            "right" => {
                if self.input_active() {
                    self.editor_move_edge(true, m.shift);
                    cx.notify();
                } else if cfg!(target_os = "macos") && self.accepts_input(cx) {
                    self.send_shortcut_bytes(&[0x05], "e", cx);
                }
                CmdKey::Consumed
            }
            "backspace" => {
                if self.input_active() {
                    if !self.cmd.delete_selection() {
                        self.cmd.delete_to_start();
                    }
                    self.close_completion();
                    self.cursor_visible = true;
                    cx.notify();
                } else if cfg!(target_os = "macos") && self.accepts_input(cx) {
                    self.send_shortcut_bytes(&[0x15], "u", cx);
                }
                CmdKey::Consumed
            }
            "delete" => {
                if self.input_active() {
                    if !self.cmd.delete_selection() {
                        self.cmd.delete_to_end();
                    }
                    self.close_completion();
                    self.cursor_visible = true;
                    cx.notify();
                } else if cfg!(target_os = "macos") && self.accepts_input(cx) {
                    self.send_shortcut_bytes(&[0x0b], "k", cx);
                }
                CmdKey::Consumed
            }
            _ => CmdKey::Bubble,
        }
    }

    fn handle_editor_key(&mut self, ks: &gpui::Keystroke, cx: &mut Context<Self>) {
        let m = &ks.modifiers;
        let key = ks.key.as_str();
        self.cursor_visible = true;
        self.jump_to_prompt();
        self.adopt_typeahead();

        let aliased;
        let ks = if m.control && !m.platform && !m.alt && matches!(key, "p" | "n") {
            aliased = gpui::Keystroke {
                modifiers: gpui::Modifiers::default(),
                key: if key == "p" { "up" } else { "down" }.to_string(),
                key_char: None,
            };
            &aliased
        } else {
            ks
        };
        let m = &ks.modifiers;
        let key = ks.key.as_str();

        if key != "up" && key != "down" {
            self.editor_goal_col = None;
        }
        if !(m.alt && key == ".") {
            self.last_word_nav = None;
        }

        if self.reverse_search.is_some() {
            self.handle_reverse_search_key(ks, cx);
            return;
        }

        if m.control && !m.platform && !m.alt && matches!(key, "j" | "m") {
            self.accept_line(cx);
            return;
        }

        if self.completion.is_some() && !m.control && !m.alt {
            match (m.platform, key) {
                (false, "up") => {
                    self.completion_select(false, cx);
                    return;
                }
                (false, "down") => {
                    self.completion_select(true, cx);
                    return;
                }
                (false, "enter") => {
                    self.accept_line(cx);
                    return;
                }
                (true, "enter") => {
                    self.completion_accept(cx);
                    self.submit_command(cx);
                    return;
                }
                (false, "escape") => {
                    self.close_completion();
                    cx.notify();
                    return;
                }
                (false, "backspace") if self.cmd.selection().is_none() && !self.cmd.is_empty() => {
                    self.cmd.backspace();
                    self.completion_refilter();
                    self.cursor_visible = true;
                    cx.notify();
                    return;
                }
                _ => {}
            }
        }

        self.close_completion();

        // A function key means nothing to this editor and everything to the
        // shell — PSReadLine puts CharacterSearch on F3 and HistorySearch on
        // F8, and both of those act on the line that is currently on the
        // prompt. So it takes the same route an unknown Ctrl chord takes:
        // hand the line over first, then send the key, with every modifier
        // combination going the same way (Alt+F7 is ClearHistory).
        if super::input::is_function_key(key) && !m.platform {
            if let Some(bytes) = super::input::keystroke_to_bytes(ks, self.key_flags()) {
                self.handoff_line_to_shell(&bytes, cx);
                return;
            }
        }

        if m.control && !m.platform && !m.alt {
            if cfg!(not(target_os = "macos")) {
                match key {
                    "left" => {
                        self.editor_move_h(false, m.shift, true);
                        cx.notify();
                        return;
                    }
                    "right" => {
                        self.editor_move_h(true, m.shift, true);
                        cx.notify();
                        return;
                    }
                    "backspace" => {
                        if !self.cmd.delete_selection() {
                            self.cmd.delete_word_left();
                        }
                        self.history_nav = None;
                        cx.notify();
                        return;
                    }
                    "delete" => {
                        if !self.cmd.delete_selection() {
                            self.cmd.delete_word_right();
                        }
                        cx.notify();
                        return;
                    }
                    _ => {}
                }
            }
            if cfg!(not(target_os = "macos")) && key == "a" {
                self.cmd.select_all();
                self.close_completion();
                self.cursor_visible = true;
                cx.notify();
                return;
            }
            if key == "r" && !cx.global::<Config>().history_search {
                self.handoff_line_to_shell(&[0x12], cx);
                return;
            }
            if self.apply_readline_ctrl(key) {
                cx.notify();
            } else if let Some(bytes) = super::input::keystroke_to_bytes(ks, self.key_flags()) {
                self.handoff_line_to_shell(&bytes, cx);
            } else {
                cx.notify();
            }
            return;
        }

        if m.alt && !m.platform && !m.control {
            match key {
                "." => {
                    self.insert_last_word(cx);
                    return;
                }
                "b" => {
                    self.editor_move_h(false, m.shift, true);
                    cx.notify();
                    return;
                }
                "f" => {
                    self.editor_move_h(true, m.shift, true);
                    cx.notify();
                    return;
                }
                "d" => {
                    if !self.cmd.delete_selection() {
                        self.cmd.delete_word_right();
                    }
                    self.history_nav = None;
                    cx.notify();
                    return;
                }
                _ => {}
            }
        }

        match key {
            "enter" => {
                self.submit_command(cx);
                return;
            }
            "backspace" => {
                if self.cmd.is_empty() {
                    self.terminal.write(vec![0x7f]);
                    self.observe_typeahead(RawInput::Key {
                        key: "backspace",
                        plain: true,
                    });
                    return;
                }
                if m.alt && self.cmd.selection().is_none() {
                    self.cmd.delete_word_left();
                } else {
                    self.cmd.backspace();
                }
                self.history_nav = None;
            }
            "delete" => {
                if m.alt {
                    self.cmd.delete_word_right();
                } else {
                    self.cmd.delete();
                }
            }
            "left" => self.editor_move_h(false, m.shift, m.alt),
            "right" => {
                if !m.shift && self.cmd.selection().is_none() {
                    if let Some(full) = self.ghost_suggestion() {
                        self.cmd.set(&full);
                        cx.notify();
                        return;
                    }
                }
                self.editor_move_h(true, m.shift, m.alt);
            }
            "home" => self.editor_move_edge(false, m.shift),
            "end" => self.editor_move_edge(true, m.shift),
            "up" => {
                if self.editor_move_v(false, m.shift) {
                    cx.notify();
                } else {
                    self.history_prev(cx);
                }
                return;
            }
            "down" => {
                if self.editor_move_v(true, m.shift) {
                    cx.notify();
                } else {
                    self.history_next(cx);
                }
                return;
            }
            "escape" => {
                let bytes = super::input::keystroke_to_bytes(ks, self.key_flags())
                    .unwrap_or_else(|| vec![0x1b]);
                self.terminal.write(bytes);
                return;
            }
            _ => {
                if !m.control && !m.platform && !m.alt {
                    if let Some(ch) = ks.key_char.as_deref() {
                        if !ch.is_empty() && ch.chars().all(|c| c >= '\u{20}' && c != '\u{7f}') {
                            self.commit_text(ch, cx);
                            return;
                        }
                    }
                }
                if m.alt && !m.control && !m.platform && key.chars().count() == 1 {
                    let bytes = super::input::keystroke_to_bytes(ks, self.key_flags())
                        .unwrap_or_else(|| {
                            let name = if m.shift {
                                key.to_uppercase()
                            } else {
                                key.to_string()
                            };
                            let mut b = vec![0x1b];
                            b.extend_from_slice(name.as_bytes());
                            b
                        });
                    self.handoff_line_to_shell(&bytes, cx);
                    return;
                }
            }
        }
        cx.notify();
    }

    fn apply_readline_ctrl(&mut self, key: &str) -> bool {
        match key {
            "r" => self.start_reverse_search(),
            "a" => {
                self.cmd.clear_selection();
                self.cmd.move_home();
            }
            "e" => {
                if self.cmd.selection().is_none()
                    && let Some(full) = self.ghost_suggestion()
                {
                    self.cmd.set(&full);
                } else {
                    self.cmd.clear_selection();
                    self.cmd.move_end();
                }
            }
            "b" => {
                self.cmd.clear_selection();
                self.cmd.move_left();
            }
            "f" => {
                if let Some(full) = self.ghost_suggestion() {
                    self.cmd.set(&full);
                } else {
                    self.cmd.clear_selection();
                    self.cmd.move_right();
                }
            }
            "w" => {
                if !self.cmd.delete_selection() {
                    self.cmd.delete_path_component_left();
                }
            }
            "u" => {
                if !self.cmd.delete_selection() {
                    self.cmd.delete_to_start();
                }
            }
            "k" => {
                if !self.cmd.delete_selection() {
                    self.cmd.delete_to_end();
                }
            }
            "h" => self.cmd.backspace(),
            "y" => self.cmd.yank(),
            "l" => {
                self.terminal.write(vec![0x0c]);
            }
            "c" => {
                self.cmd.clear();
                self.history_nav = None;
                let _ = self.typeahead.drain();
                let _ = self.hold.engage();
                self.terminal.write(vec![0x03]);
            }
            "d" => {
                if self.cmd.is_empty() {
                    self.wipe_pending_typeahead();
                    self.terminal.write(vec![0x04]);
                } else {
                    self.cmd.delete();
                }
            }
            _ => return false,
        }
        true
    }

    fn editor_move_h(&mut self, right: bool, shift: bool, word: bool) {
        if shift {
            self.cmd.begin_selection();
        } else if let Some((s, e)) = self.cmd.selection() {
            self.cmd.set_cursor(if right { e } else { s });
            self.cmd.clear_selection();
            return;
        }
        match (right, word) {
            (false, false) => self.cmd.move_left(),
            (false, true) => self.cmd.move_word_left(),
            (true, false) => self.cmd.move_right(),
            (true, true) => self.cmd.move_word_right(),
        }
    }

    fn editor_move_edge(&mut self, end: bool, shift: bool) {
        if shift {
            self.cmd.begin_selection();
        } else {
            self.cmd.clear_selection();
        }
        if end {
            self.cmd.move_end();
        } else {
            self.cmd.move_home();
        }
    }

    fn editor_move_v(&mut self, down: bool, shift: bool) -> bool {
        let Some((_, scol)) = self.cursor_cell() else {
            return false;
        };
        let cols = self.terminal.term.lock().columns().max(1);
        let chars: Vec<char> = self.cmd.text().chars().collect();
        let len = chars.len();
        let start = input_start(scol, cols);
        let (positions, _r, _c) = input_char_positions(&chars, start, cols);
        let end_caret = if len == 0 {
            start
        } else {
            let (r, c, w) = positions[len - 1];
            if chars[len - 1] == '\n' {
                (r + 1, 0)
            } else {
                (r, c + w)
            }
        };
        let (cur_row, cur_col) = if self.cmd.cursor() < len {
            let (r, c, _) = positions[self.cmd.cursor()];
            (r, c)
        } else {
            end_caret
        };
        let mut max_row = positions
            .iter()
            .map(|&(r, _, _)| r)
            .max()
            .unwrap_or(start.0);
        if chars.last() == Some(&'\n') {
            max_row += 1;
        }
        if (down && cur_row >= max_row) || (!down && cur_row <= start.0) {
            self.editor_goal_col = None;
            return false;
        }
        let target = if down { cur_row + 1 } else { cur_row - 1 };
        let goal = *self.editor_goal_col.get_or_insert(cur_col);
        let mut best: Option<(usize, usize)> = None;
        for (i, &(r, c, _)) in positions.iter().enumerate() {
            if r == target {
                let dist = c.abs_diff(goal);
                if best.is_none_or(|(_, bd)| dist < bd) {
                    best = Some((i, dist));
                }
            }
        }
        if end_caret.0 == target {
            let dist = end_caret.1.abs_diff(goal);
            if best.is_none_or(|(_, bd)| dist < bd) {
                best = Some((len, dist));
            }
        }
        let Some((idx, _)) = best else {
            return false;
        };
        if shift {
            self.cmd.begin_selection();
        } else {
            self.cmd.clear_selection();
        }
        self.cmd.set_cursor(idx);
        true
    }

    fn has_selection(&self) -> bool {
        self.terminal.term.lock().selection.is_some()
    }

    /// Whether *this frame* draws a selection. The grid half comes from
    /// [`Self::sync_frame_facts`] rather than the terminal, which is what keeps
    /// the draw off the lock; a selection that appears while the reader holds
    /// it is drawn one frame later.
    fn any_selection(&self) -> bool {
        self.frame_has_selection || (self.input_active() && self.cmd.selected_text().is_some())
    }

    /// The keymap context this pane declares each frame.
    ///
    /// `alt_screen` is how a binding steps aside for a full-screen program:
    /// `AlternatePaste` carries `Terminal && !alt_screen`, so Ctrl+V pastes at
    /// a prompt, reaches vim as SYN, and can still be handed the whole screen
    /// by rebinding `PasteText` onto it (#677).
    pub(super) fn key_context(&self) -> gpui::KeyContext {
        let mut context = gpui::KeyContext::new_with_defaults();
        context.add("Terminal");
        // The frame's own answer, not the terminal's. gpui matches keystrokes
        // against the context the last painted frame published, so this was
        // already a frame-old reading of the mode even when it locked; the
        // chord that must not be a frame late (`AlternatePaste`) asks the
        // terminal again in `alternate_paste`, which is what that comment
        // below is about.
        if self.frame_alt_screen {
            context.add("alt_screen");
        }
        if self.reverse_search.is_some() {
            context.add("reverse_search");
        }
        context
    }

    /// `AlternatePaste`, with the grid asked again before it pastes.
    ///
    /// The `!alt_screen` half of the binding's context comes from the frame
    /// that was last *painted*, and gpui matches keystrokes against that frame
    /// — so a program that took the alternate screen after the last paint is
    /// still "at a prompt" as far as the keymap is concerned. One frame is
    /// enough: the keystroke that launches a full-screen program and the
    /// Ctrl+V after it can land either side of a paint. Pasting there is not a
    /// mistake the user can take back — vim in normal mode runs the clipboard
    /// as commands — so the last word belongs to the terminal mode, not to the
    /// frame. Propagating hands the chord on to `on_key_down`, which encodes it
    /// as the SYN the program is waiting for.
    fn alternate_paste(&mut self, cx: &mut Context<Self>) {
        if self.on_alt_screen() {
            cx.propagate();
            return;
        }
        self.paste_from_clipboard(cx);
    }

    pub(super) fn key_flags(&self) -> super::input::KeyFlags {
        super::input::KeyFlags::from_mode_with_local_conpty(
            self.terminal.term.lock().mode(),
            self.terminal.is_local_conpty(),
        )
    }

    fn tab_bytes(&self, shift: bool) -> Vec<u8> {
        super::input::tab_bytes(shift, self.key_flags())
    }

    fn jump_to_prompt(&mut self) {
        self.cancel_scroll_anim();
        let mut term = self.terminal.term.lock();
        term.selection = None;
        term.scroll_display(Scroll::Bottom);
        drop(term);
        self.scroll_frac = 0.;
    }

    pub(super) fn send_to_pty(&mut self, bytes: &[u8], cx: &mut Context<Self>) {
        if self.terminal.exited || !self.accepts_input(cx) {
            return;
        }
        self.terminal.write(bytes.to_vec());
        self.cursor_visible = true;
        self.jump_to_prompt();
        cx.notify();
    }

    pub fn select_all(&mut self, cx: &mut Context<Self>) {
        let mut term = self.terminal.term.lock();
        let grid = term.grid();
        let start = Point::new(grid.topmost_line(), Column(0));
        let end = Point::new(grid.bottommost_line(), grid.last_column());
        let mut sel = Selection::new(SelectionType::Simple, start, Side::Left);
        sel.update(end, Side::Right);
        term.selection = Some(sel);
        drop(term);
        cx.notify();
    }

    pub fn select_all_contextual(&mut self, cx: &mut Context<Self>) {
        if self.input_active() {
            self.cmd.select_all();
            cx.notify();
        } else {
            self.select_all(cx);
        }
    }

    pub fn paste(&mut self, text: String, cx: &mut Context<Self>) {
        if !self.accepts_input(cx) {
            return;
        }
        // The agent's input is under the box, so a paste meant for it goes
        // into the box — out of sight under it, it would be sent unseen.
        if self.composer_takes_typing(&text, cx) {
            return;
        }
        // Same reason as `commit_text`: what is pasted lands on the prompt, so
        // the prompt is what has to be on screen. Neither branch below moved
        // the viewport, and a paste is a bigger change than a keystroke to
        // make out of sight. This also clears the selection, which the tail of
        // this function used to do on its own.
        self.jump_to_prompt();
        if self.input_active() {
            let trimmed = text.strip_suffix('\n').unwrap_or(&text);
            self.cmd.insert_pasted(trimmed);
            self.history_nav = None;
            self.editor_goal_col = None;
            self.close_completion();
            self.cursor_visible = true;
            cx.notify();
            return;
        }
        let bracketed = self
            .terminal
            .term
            .lock()
            .mode()
            .contains(TermMode::BRACKETED_PASTE);
        self.write_gap_text(&text, paste_bytes(&text, bracketed), true, cx);
        cx.notify();
    }

    fn flash_bell(&mut self, cx: &mut Context<Self>) {
        self.bell_epoch += 1;
        let epoch = self.bell_epoch;
        self.bell_flash = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(150))
                .await;
            let _ = this.update(cx, |view, cx| {
                // A bell rung since this one owns the flash now. Holding
                // Backspace on an empty bash prompt rings at key-repeat rate,
                // and clearing here would blank it every few frames (#874).
                if view.bell_epoch != epoch {
                    return;
                }
                view.bell_flash = false;
                cx.notify();
            });
        })
        .detach();
    }

    /// Record where this frame anchors the IME, and say whether the platform
    /// has to be told. macOS asks for the rectangle itself whenever it needs
    /// one; Linux only takes it when it is pushed, and gpui pushes it on focus
    /// and around a preedit, never because the caret moved. A TUI moves the
    /// caret on its own — every redraw, every keystroke it echoes — so without
    /// a push the candidate window stayed wherever the last composition or
    /// the focus-in left it, or at the window's corner (#1131).
    pub(super) fn ime_anchor_moved(&mut self, anchor: Option<gpui::Bounds<Pixels>>) -> bool {
        if self.ime_anchor == anchor {
            return false;
        }
        self.ime_anchor = anchor;
        anchor.is_some()
    }

    pub fn mouse_mode(&self) -> bool {
        self.report_mouse
            && self
                .terminal
                .term
                .lock()
                .mode()
                .intersects(TermMode::MOUSE_MODE)
    }

    fn write_mouse(&self, base: u8, mods: &Modifiers, col: usize, row: usize, pressed: bool) {
        let sgr = self
            .terminal
            .term
            .lock()
            .mode()
            .contains(TermMode::SGR_MOUSE);
        if let Some(msg) = encode_mouse(sgr, base, mods, col, row, pressed) {
            self.terminal.write(msg);
        }
    }

    pub fn mouse_press(&mut self, button: MouseButton, col: usize, row: usize, mods: &Modifiers) {
        let base = match button {
            MouseButton::Left => 0,
            MouseButton::Middle => 1,
            MouseButton::Right => 2,
            _ => return,
        };
        self.last_mouse_cell = Some((col, row));
        self.mouse_grab = Some(button);
        self.write_mouse(base, mods, col, row, true);
    }

    /// Only the release of a press this pane reported: a button let go
    /// anywhere else in the window is not this program's to hear.
    pub fn mouse_release(&mut self, button: MouseButton, col: usize, row: usize, mods: &Modifiers) {
        if self.mouse_grab != Some(button) {
            return;
        }
        self.mouse_grab = None;
        let base = match button {
            MouseButton::Left => 0,
            MouseButton::Middle => 1,
            MouseButton::Right => 2,
            _ => return,
        };
        self.write_mouse(base, mods, col, row, false);
    }

    /// Only a drag that began with a press this pane reported. Once it has,
    /// the drag follows the pointer out of the grid, pinned to its edge.
    pub fn mouse_drag(&mut self, button: MouseButton, col: usize, row: usize, mods: &Modifiers) {
        if self.mouse_grab != Some(button) || self.last_mouse_cell == Some((col, row)) {
            return;
        }
        let wants = self.report_mouse
            && self
                .terminal
                .term
                .lock()
                .mode()
                .intersects(TermMode::MOUSE_DRAG | TermMode::MOUSE_MOTION);
        if !wants {
            return;
        }
        self.last_mouse_cell = Some((col, row));
        let base = match button {
            MouseButton::Left => 32,
            MouseButton::Middle => 33,
            MouseButton::Right => 34,
            _ => return,
        };
        self.write_mouse(base, mods, col, row, true);
    }

    /// No button is down, so no press is still waiting for its release —
    /// even one whose release went to another window and never came back.
    pub(super) fn drop_mouse_grab(&mut self) {
        self.mouse_grab = None;
    }

    pub fn mouse_motion(&mut self, col: usize, row: usize, mods: &Modifiers) {
        if self.last_mouse_cell == Some((col, row)) {
            return;
        }
        if !self.report_mouse
            || !self
                .terminal
                .term
                .lock()
                .mode()
                .contains(TermMode::MOUSE_MOTION)
            || !self
                .report_mouse_motion
                .unwrap_or_else(|| self.agent() != Some(crate::core::cli_agent::CLIAgent::Claude))
        {
            return;
        }
        self.last_mouse_cell = Some((col, row));
        self.write_mouse(35, mods, col, row, true);
    }

    /// `at` is the cell under the pointer when the wheel turned. A wheel
    /// report has to say where it happened — tmux scrolls the pane under the
    /// pointer, or its window list — and the last click is no stand-in for
    /// that: a program asking for button events only (1002) is never told the
    /// pointer moved away from it (#1131).
    pub fn scroll(
        &mut self,
        lines: i32,
        at: Option<(usize, usize)>,
        mods: &Modifiers,
        cx: &mut Context<Self>,
    ) {
        if lines == 0 {
            return;
        }
        self.cancel_scroll_anim();
        let mut mode = *self.terminal.term.lock().mode();
        if !self.report_mouse {
            mode.remove(TermMode::MOUSE_MODE);
        }
        match wheel_route(mode, mods.shift, lines > 0) {
            WheelRoute::Report { base } => {
                let (col, row) = at.or(self.last_mouse_cell).unwrap_or((0, 0));
                for _ in 0..lines.unsigned_abs() {
                    self.write_mouse(base, mods, col, row, true);
                }
            }
            WheelRoute::Arrows { seq } => {
                let mut out = Vec::with_capacity(seq.len() * lines.unsigned_abs() as usize);
                for _ in 0..lines.unsigned_abs() {
                    out.extend_from_slice(seq);
                }
                self.terminal.write(out);
            }
            WheelRoute::Scrollback => {
                self.scroll_frac = 0.;
                self.terminal
                    .term
                    .lock()
                    .scroll_display(Scroll::Delta(lines));
                cx.notify();
            }
        }
    }

    /// `raw` copies the rows as the grid holds them. Otherwise, in a Claude
    /// pane with `copy_join_wrapped` on, the rows Claude wrapped are joined;
    /// other programs' output is never joined, since `ls` columns, separators
    /// and an editor's own wraps all look like Claude's.
    pub fn copy_selection(&mut self, raw: bool, cx: &mut Context<Self>) {
        let cfg = cx.global::<Config>();
        let join = !raw
            && cfg.copy_join_wrapped
            && self.terminal.foreground_agent() == Some(crate::core::cli_agent::CLIAgent::Claude);
        let text = {
            let term = self.terminal.term.lock();
            if join {
                copy_unwrap::joined(&term)
            } else {
                term.selection_to_string()
            }
        };
        if let Some(mut text) = text {
            if cfg.clipboard_trim_trailing_spaces {
                text = trim_trailing_spaces(&text);
            }
            if !text.is_empty() {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
            }
        }
    }

    pub fn copy_contextual(
        &mut self,
        clear_on_copy: bool,
        raw: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.input_active() {
            if let Some(text) = self.cmd.selected_text() {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
                if clear_on_copy {
                    self.cmd.clear_selection();
                    cx.notify();
                }
                return true;
            }
        }
        if self.has_selection() {
            self.copy_selection(raw, cx);
            if clear_on_copy {
                self.terminal.term.lock().selection = None;
                cx.notify();
            }
            return true;
        }
        false
    }

    pub fn find_step(&mut self, forward: bool, cx: &mut Context<Self>) {
        let direction = if forward {
            Direction::Right
        } else {
            Direction::Left
        };
        self.step_match(direction, cx);
    }

    pub fn undo_edit(&mut self, redo: bool, cx: &mut Context<Self>) {
        if !self.input_active() {
            return;
        }
        if redo {
            self.cmd.redo();
        } else {
            self.cmd.undo();
        }
        self.close_completion();
        cx.notify();
    }

    pub fn cut_contextual(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.input_active() {
            return false;
        }
        if let Some(text) = self.cmd.selected_text() {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
            self.cmd.delete_selection();
            self.close_completion();
            self.cursor_visible = true;
            cx.notify();
        }
        true
    }

    pub fn paste_from_clipboard(&mut self, cx: &mut Context<Self>) {
        let Some(item) = cx.read_from_clipboard() else {
            return;
        };
        let paths = clipboard_paths(&item);
        if !paths.is_empty() {
            self.paste_local_paths(paths, cx);
            return;
        }
        if let Some(text) = item.text() {
            self.paste(text, cx);
            return;
        }
        if self.input_active() {
            return;
        }
        if let Some(img) = item.entries().iter().find_map(|e| match e {
            ClipboardEntry::Image(img) => Some(img),
            _ => None,
        }) {
            self.paste_clipboard_image(img, cx);
        }
    }

    pub(super) fn drop_files(&mut self, paths: &ExternalPaths, cx: &mut Context<Self>) {
        self.paste_local_paths(paths.paths().to_vec(), cx);
    }

    /// A row dragged out of a remote Files tree names a file on that remote,
    /// not here: there is nothing to upload, and the path is pasted as the
    /// tree spells it.
    pub(super) fn drop_remote_path(
        &mut self,
        drag: &crate::ui::file_tree::RemotePathDrag,
        cx: &mut Context<Self>,
    ) {
        self.paste_paths(vec![drag.path.to_string_lossy().into_owned()], cx);
    }

    /// Paste paths already spelled the way the pane's host reads them: into
    /// the composer as attachments when it has the keyboard, and as shell
    /// words onto the line otherwise. Every route that turns files into
    /// something to paste — a drop, a copied file, a screenshot, an upload to
    /// a remote pane — ends here.
    fn paste_paths(&mut self, spelled: Vec<String>, cx: &mut Context<Self>) {
        let Some(spelled) = self.composer_takes_paths(spelled, cx) else {
            return;
        };
        let text = pasted_paths_text(&spelled, self.shell_program().as_deref());
        self.paste(text, cx);
    }

    /// Paste files that live on this machine so the pane's program can open
    /// them: uploaded first when the pane runs on an SSH host, renamed for a
    /// WSL pane, and pasted as they are everywhere else.
    pub(super) fn paste_local_paths(
        &mut self,
        paths: Vec<std::path::PathBuf>,
        cx: &mut Context<Self>,
    ) {
        if paths.is_empty() {
            return;
        }
        // Every step of an upload is a blocking daemon round trip, which a
        // keystroke handler must not make, so a remote pane pastes from a
        // background task and this returns without touching the line.
        if self.upload_for_remote(paths.clone(), cx) {
            return;
        }
        // The upload declined: a local pane, a WSL pane, which needs a rewrite
        // rather than a transfer, or a workspace with no SSH spec to
        // piggyback on.
        let shares_localhost = self
            .workspace
            .as_ref()
            .is_some_and(|w| w.shares_localhost());
        let spelled: Vec<String> = paths
            .iter()
            .map(|p| local_path_for_pane(&p.to_string_lossy(), shares_localhost))
            .collect();
        self.paste_paths(spelled, cx);
    }

    fn paste_clipboard_image(&mut self, img: &gpui::Image, cx: &mut Context<Self>) {
        // A screenshot pasted into the composer is one of its attachments,
        // shown as a chip like a copied file. Forwarded as SYN it would land
        // in the agent's own input, hidden under the box.
        if self.composer_takes_files()
            && let Some(path) = write_clipboard_image(img)
        {
            self.paste_local_paths(vec![path], cx);
            return;
        }
        if self.paste_clipboard_image_as_path(img, cx) {
            return;
        }
        self.terminal.write(vec![0x16]);
        self.terminal.term.lock().selection = None;
        cx.notify();
    }

    /// Stage the clipboard image and paste a path for it, answering whether
    /// this took the paste over. `false` leaves the caller forwarding SYN —
    /// see [`stages_clipboard_image`] for when that is the better path.
    fn paste_clipboard_image_as_path(&mut self, img: &gpui::Image, cx: &mut Context<Self>) -> bool {
        let is_remote =
            remote_paste_spec(self.workspace.as_ref(), self.ssh_spec.as_deref()).is_some();
        if !stages_clipboard_image(is_remote) {
            return false;
        }
        let Some(path) = write_clipboard_image(img) else {
            return false;
        };
        // A macOS pane only gets here when it is remote — a local one returned
        // above — so pasting a path is right on every platform, and staying
        // silent would be the very no-op this route exists to avoid.
        self.paste_local_paths(vec![path], cx);
        true
    }

    /// Upload local files to the pane's remote host and paste their remote
    /// paths, all off the UI thread. Answers whether this pane took the paste
    /// over; `false` means a local, WSL, or spec-less pane the caller should
    /// paste the local paths for.
    ///
    /// The paste lands as soon as the transfers start — Ctrl+V must not stall
    /// on the wire — and each file appears at its path only once it is whole,
    /// since the upload writes a temporary name and renames it into place. The
    /// transfers are watched to the end, and a failure warns the user that the
    /// path they were handed is dangling.
    fn upload_for_remote(
        &mut self,
        sources: Vec<std::path::PathBuf>,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(spec) = remote_paste_spec(self.workspace.as_ref(), self.ssh_spec.as_deref())
        else {
            return false;
        };
        let host = format!("{}@{}", spec.user, spec.host);
        let route = crate::ui::sftp::SftpRoute::new(self.pane_id, self.workspace.clone());
        let cached = self.remote_clipboard_dir.clone();
        let pane_id = self.pane_id;
        cx.spawn(async move |this, cx| {
            let prepared = match cached {
                Some(dir) => Ok(dir),
                None => {
                    let route = route.clone();
                    cx.background_spawn(async move {
                        let prepared = prepare_remote_clipboard_dir(&route);
                        // Only on the pane's first paste, which is the only
                        // time the directory is prepared: one listing, cheap
                        // next to the upload that follows it.
                        if let Ok(dir) = &prepared {
                            prune_remote_clipboard_dir(&route, dir);
                        }
                        prepared
                    })
                    .await
                }
            };
            let dir = match this.update(cx, |view, _| {
                view.remote_clipboard_dir = staging_cache(&prepared);
                view.remote_clipboard_dir.clone()
            }) {
                Ok(Some(dir)) => dir,
                Ok(None) => {
                    let reason = prepared.unwrap_or_else(|e| e);
                    Self::paste_local_fallback(&this, cx, &sources, &host, &reason);
                    return;
                }
                Err(_) => return,
            };
            let started = {
                let (route, sources) = (route.clone(), sources.clone());
                cx.background_spawn(
                    async move { start_paste_uploads(&route, pane_id, &dir, &sources) },
                )
                .await
            };
            let uploads = match started {
                Ok(uploads) => uploads,
                Err(reason) => {
                    Self::paste_local_fallback(&this, cx, &sources, &host, &reason);
                    return;
                }
            };
            // A source that never left is pasted by its local path, so the
            // line still says which file was meant.
            let spelled: Vec<String> = uploads
                .iter()
                .map(|u| match &u.started {
                    Ok(s) => s.remote.clone(),
                    Err(_) => u.local.to_string_lossy().into_owned(),
                })
                .collect();
            let pasted = this.update_in(cx, |view, window, cx| {
                view.paste_paths(spelled, cx);
                for u in &uploads {
                    if let Err(reason) = &u.started {
                        view.warn_paste_upload_failed(&u.local, &host, reason, window, cx);
                    }
                }
            });
            if pasted.is_err() {
                return;
            }
            for u in uploads {
                let Ok(started) = u.started else { continue };
                if let Err(reason) = Self::watch_upload(route.clone(), &started, cx).await {
                    let _ = this.update_in(cx, |view, window, cx| {
                        view.warn_paste_upload_failed(&u.local, &host, &reason, window, cx);
                    });
                }
            }
        })
        .detach();
        true
    }

    /// Fall back to the local paths when nothing could be staged on the remote
    /// — the paste is never dropped — and say why they are local.
    fn paste_local_fallback(
        this: &gpui::WeakEntity<Self>,
        cx: &mut gpui::AsyncApp,
        sources: &[std::path::PathBuf],
        host: &str,
        reason: &str,
    ) {
        let spelled: Vec<String> = sources
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        let _ = this.update_in(cx, |view, window, cx| {
            view.paste_paths(spelled, cx);
            if let Some(first) = sources.first() {
                view.warn_paste_upload_failed(first, host, reason, window, cx);
            }
        });
    }

    /// Poll a started upload to a terminal state. The transfer history the
    /// SFTP panel reads is only polled while that panel is open, and the
    /// daemon drops finished jobs after 30s, so a paste that no one is
    /// watching would otherwise fail in silence.
    async fn watch_upload(
        route: crate::ui::sftp::SftpRoute,
        upload: &StartedUpload,
        cx: &mut gpui::AsyncApp,
    ) -> Result<(), String> {
        use crate::daemon::protocol::{SftpJobState, SftpOp};
        const POLL: std::time::Duration = std::time::Duration::from_millis(500);
        // A pasted file can be any size, so there is no deadline on the whole
        // transfer — only on one that has stopped moving, which is wedged
        // rather than slow.
        const STALLED_POLLS: usize = 600;
        let mut last_done = 0;
        let mut still = 0;
        while still < STALLED_POLLS {
            cx.background_executor().timer(POLL).await;
            let listed = {
                let route = route.clone();
                cx.background_spawn(async move { route.transfer_list() })
                    .await
            };
            // A poll that failed says nothing about the job — keep asking
            // until it answers or the budget above runs out.
            let Ok(listed) = listed else {
                still += 1;
                continue;
            };
            let Some(progress) = listed.into_iter().find(|j| j.job_id == upload.job) else {
                // Pruned after the retention window, or the daemon restarted:
                // there is nothing left to report either way.
                return Ok(());
            };
            match progress.state {
                SftpJobState::Running => {
                    still = if progress.bytes_done == last_done {
                        still + 1
                    } else {
                        0
                    };
                    last_done = progress.bytes_done;
                }
                SftpJobState::Done => {
                    // The staging directory is already owner-only, so this is
                    // belt and braces against a wider umask on the remote. A
                    // folder is left as it was: its contents are behind the
                    // same owner-only directory, and its own layout is the
                    // user's.
                    if !upload.is_dir {
                        let (route, path) = (route.clone(), upload.remote.clone());
                        cx.background_spawn(async move {
                            route.op(SftpOp::Chmod { path, mode: 0o600 })
                        })
                        .await;
                    }
                    return Ok(());
                }
                SftpJobState::Cancelled => return Ok(()),
                SftpJobState::Error => {
                    return Err(progress.error.unwrap_or_else(|| "upload failed".into()));
                }
            }
        }
        Ok(())
    }

    /// One notification per failed file — the pane's line already has a path
    /// in it, and the user is the only one who can tell whether it matters.
    fn warn_paste_upload_failed(
        &self,
        local: &std::path::Path,
        host: &str,
        reason: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        log::warn!(
            "pasted upload of {} to {host} failed: {reason}",
            local.display()
        );
        let name = local
            .file_name()
            .map_or_else(|| local.to_string_lossy(), |n| n.to_string_lossy());
        window.push_notification(
            crate::ui::i18n::t_fmt(
                crate::ui::i18n::L10nKey::SftpPasteUploadFailed,
                &[("name", &name), ("host", host), ("error", reason)],
            ),
            cx,
        );
    }

    /// Same shape as `warn_paste_upload_failed`: one toast per failed open, so
    /// a broken `link_file_command` surfaces as a config problem instead of a
    /// "dead link" (#542). Spawn is all that is reported — a spawned opener
    /// that exits non-zero is nobody's to see.
    fn warn_file_open_failed(
        &self,
        path: &std::path::Path,
        reason: &std::io::Error,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        log::warn!("failed to open file link {}: {reason}", path.display());
        let path = path.display().to_string();
        let reason = reason.to_string();
        window.push_notification(
            crate::ui::host_ops::failure(
                crate::ui::i18n::t_fmt(
                    crate::ui::i18n::L10nKey::LinkFileOpenFailed,
                    &[("path", path.as_str()), ("error", reason.as_str())],
                ),
                &reason,
            ),
            cx,
        );
    }

    pub fn clear_scrollback(&mut self, cx: &mut Context<Self>) {
        use alacritty_terminal::vte::ansi::{ClearMode, Handler as _};

        self.cancel_scroll_anim();
        // Go through `clear_screen` rather than `grid_mut().clear_history()`:
        // it drops a selection anchored in the rows we are about to discard and
        // clamps the vi cursor back into the grid, which purging the history
        // behind the term's back would leave pointing at rows that no longer
        // exist.
        self.terminal.term.lock().clear_screen(ClearMode::Saved);
        // Image placements are anchored in absolute scrollback rows, so the
        // rows we just discarded moved every anchor. Drop them; the daemon does
        // not replay out-of-band image frames, so a browser redraws on its next
        // transmit (same reasoning as the reattach path in `adopt_relink`).
        self.terminal.images().clear();
        self.scroll_frac = 0.;
        self.terminal.write(vec![0x0c_u8]);
        cx.notify();
    }

    pub fn set_font_family(&mut self, family: String, cx: &mut Context<Self>) {
        let mut font = gpui::font(family);
        if let Some(features) = &self.font_features {
            font.features = features.clone();
        }
        self.font = font;
        // Rebuild rather than carry the chain over: `fallback_chain` skips
        // pinning a last-resort face that the family already is, so the chain
        // that went with the old family can be missing a pin the new one needs.
        self.reread_fallback_chain(cx);
        cx.notify();
    }

    /// Rebuild the fallback chain from the config and put it on all three faces.
    ///
    /// The chain is built once in `with_terminal` and then only ever cloned
    /// around, so a `font_fallbacks` edit reaches new panes and no one else.
    pub fn reread_fallback_chain(&mut self, cx: &mut Context<Self>) {
        let chain = fallback_chain(&self.font.family, &cx.global::<Config>().font_fallbacks);
        apply_fallback_chain(
            chain,
            &mut self.font,
            &mut self.font_bold,
            &mut self.font_italic,
        );
    }

    pub fn set_font_family_bold(&mut self, family: Option<String>, cx: &mut Context<Self>) {
        self.font_bold = self.alt_font(family);
        cx.notify();
    }

    pub fn set_font_family_italic(&mut self, family: Option<String>, cx: &mut Context<Self>) {
        self.font_italic = self.alt_font(family);
        cx.notify();
    }

    pub fn set_font_features(
        &mut self,
        features: Option<gpui::FontFeatures>,
        cx: &mut Context<Self>,
    ) {
        self.font_features = features.clone();
        let apply = |font: &mut Font| {
            font.features = features.clone().unwrap_or_default();
        };
        apply(&mut self.font);
        if let Some(font) = &mut self.font_bold {
            apply(font);
        }
        if let Some(font) = &mut self.font_italic {
            apply(font);
        }
        cx.notify();
    }

    fn alt_font(&self, family: Option<String>) -> Option<Font> {
        family.map(|f| {
            let mut af = gpui::font(f);
            af.fallbacks = self.font.fallbacks.clone();
            if let Some(features) = &self.font_features {
                af.features = features.clone();
            }
            af
        })
    }

    fn poll_foreground(&mut self, window: &Window, cx: &mut Context<Self>) {
        let notify_allowed = cx
            .global::<Config>()
            .notify_on_command_finish
            .allows(window.is_window_active());
        // Ahead of the exit check: what a program said just before its shell
        // exited is still shown.
        self.show_program_notes(notify_allowed, window, cx);
        if self.terminal.exited {
            return;
        }
        let at_prompt = self.terminal.at_prompt();

        if self
            .pending_history
            .as_ref()
            .is_some_and(|p| at_prompt && self.terminal.prompt_seq() > p.seq)
        {
            self.flush_pending_history();
            cx.notify();
        }

        if let Some(cwd) = self.cwd()
            && self.ranked_cwd.as_ref() != Some(&cwd)
        {
            self.rerank_history(Some(&cwd));
        }

        if self.integration_notice.is_some() && self.terminal.shell_active() {
            self.integration_notice = None;
            cx.notify();
        }

        if at_prompt != self.last_at_prompt {
            self.last_at_prompt = at_prompt;
            cx.notify();
        }

        let running = !at_prompt;
        if running && self.running_agent.is_none() {
            self.running_agent = self.terminal.foreground_agent();
        }
        let cmd_finished = self.running_since.is_some() && !running;
        match (self.running_since, running) {
            (None, true) => {
                self.running_since = Some(std::time::Instant::now());
                self.running_title = self.title.clone();
                self.running_agent = self.terminal.foreground_agent();
            }
            (Some(start), false) => {
                let elapsed = start.elapsed();
                let title = std::mem::take(&mut self.running_title);
                let agent = self.running_agent.take();
                self.running_since = None;
                if notify_allowed {
                    match agent {
                        Some(_) if self.agent_was_rich => {}
                        Some(agent) => self.notify_agent_finished(agent, elapsed, cx),
                        None => {
                            let threshold = std::time::Duration::from_secs(
                                cx.global::<Config>().notify_threshold_secs,
                            );
                            if elapsed >= threshold {
                                self.notify_command_finished(&title, elapsed, cx);
                            }
                        }
                    }
                }
            }
            _ => {}
        }

        self.poll_agent_detection(at_prompt, cx);

        let turn_finished = self.poll_agent_status(notify_allowed, window, cx);

        let session = self.terminal.agent_session();
        let tool_activity = match session.as_ref().map(|s| s.activity) {
            Some(n) => std::mem::replace(&mut self.last_agent_activity, n) != n,
            None => {
                self.last_agent_activity = 0;
                false
            }
        };
        let cwd_now = self
            .cwd_is_on_host()
            .then(|| {
                session
                    .as_ref()
                    .and_then(|s| s.cwd.clone())
                    .or_else(|| self.cwd())
            })
            .flatten();
        if cwd_now.as_ref() != self.git_status_cwd.as_ref() || cmd_finished || turn_finished {
            if cmd_finished || turn_finished {
                self.mark_repo_changed(cwd_now.as_deref(), cx);
            }
            self.refresh_git_status(cwd_now, GitRefresh::Edge, cx);
        } else if tool_activity {
            self.refresh_git_status(cwd_now, GitRefresh::Opportunistic, cx);
        } else if self.git_retry_due(cx) {
            self.refresh_git_status(cwd_now, GitRefresh::Retry, cx);
        }

        self.follow_history_scope(cx);
    }

    /// Tell the source control cache that a command just ran here.
    ///
    /// The `.git` watch catches anything that writes the repository, and the
    /// file tree catches edits in the directories it is showing. What is left
    /// is the common case neither sees: a command that edits a file somewhere
    /// the tree is not looking. A command boundary is the cheapest honest
    /// signal that that may have happened.
    ///
    /// Only the epoch moves. Scheduling the debounced re-read needs the app
    /// entity, which a pane does not hold — but `refresh_git_status` below
    /// writes `GitStatusCache`, the app observes that global, and the panel's
    /// next render finds the repository stale and asks. One notify, not two.
    fn mark_repo_changed(&self, cwd: Option<&std::path::Path>, cx: &mut Context<Self>) {
        use crate::terminal::git_data::ScmData;
        use crate::terminal::git_status::GitStatusCache;

        let Some(cwd) = cwd else { return };
        let Some(root) = cx
            .try_global::<GitStatusCache>()
            .and_then(|cache| cache.repo_root_for(self.host_id, cwd))
            .map(std::path::Path::to_path_buf)
        else {
            return;
        };
        cx.default_global::<ScmData>().bump(self.host_id, &root);
    }

    fn desired_history_scope(&self) -> super::history::Scope {
        if let Some(ctx) = self.remote_context() {
            return super::history::Scope::remote(&ctx.target);
        }
        if !self.host_id.is_local() {
            return super::history::Scope::remote(&format!("host-{:016x}", self.host_id.0));
        }
        super::history::Scope::Local
    }

    /// How many scopes' lists to keep around. A pane hops between a handful of
    /// hosts at most; the cap is only here so a long-lived pane that reaches
    /// many of them cannot grow without bound.
    const HISTORY_CACHE_MAX: usize = 4;

    /// Park the current scope's list so coming back to it is instant. A list
    /// that never finished loading is not worth parking — the empty one it
    /// would leave behind is exactly what the cache exists to avoid handing
    /// back.
    fn stash_history(&mut self) {
        if !self.history_ready {
            return;
        }
        let scope = self.history_scope.clone();
        self.history_cache.retain(|(cached, _)| *cached != scope);
        self.history_cache.push((
            scope,
            super::history::History {
                entries: std::mem::take(&mut self.history),
                counts: std::mem::take(&mut self.history_counts),
                cwds: std::mem::take(&mut self.history_cwds),
                meta: std::mem::take(&mut self.history_meta),
            },
        ));
        if self.history_cache.len() > Self::HISTORY_CACHE_MAX {
            self.history_cache.remove(0);
        }
    }

    fn follow_history_scope(&mut self, cx: &mut Context<Self>) {
        let scope = self.desired_history_scope();
        if scope == self.history_scope {
            self.seed_history_when_connected(cx);
            return;
        }
        self.flush_pending_history();
        self.stash_history();
        self.history_scope = scope.clone();
        match self
            .history_cache
            .iter()
            .position(|(cached, _)| *cached == scope)
        {
            Some(i) => {
                let (_, cached) = self.history_cache.remove(i);
                self.history = cached.entries;
                self.history_counts = cached.counts;
                self.history_cwds = cached.cwds;
                self.history_meta = cached.meta;
                self.history_ready = true;
            }
            None => {
                self.history.clear();
                self.history_counts.clear();
                self.history_cwds.clear();
                self.history_meta.clear();
                self.history_ready = false;
            }
        }
        self.history_frecency.clear();
        self.history_nav = None;
        self.reverse_search = None;
        let ranked_cwd = self.ranked_cwd.clone();
        self.rerank_history(ranked_cwd.as_deref());
        cx.notify();

        self.history_seed_pending = false;
        let fetch = match self.history_seed_fetch(cx) {
            // The pane's connection is not up yet (still authenticating, most
            // likely): load what tty7 recorded now, and fetch the far end's
            // files once it is — see `seed_history_when_connected`.
            HistorySeedFetch::Sftp(_) if !self.ssh_connected() => {
                self.history_seed_pending = true;
                HistorySeedFetch::None
            }
            fetch => fetch,
        };
        self.spawn_history_load(scope, fetch, cx);
    }

    fn ssh_connected(&self) -> bool {
        matches!(
            self.terminal.ssh_phase(),
            Some(crate::daemon::protocol::SshPhase::Connected)
        )
    }

    /// The far-end seed a native SSH pane deferred until its connection was
    /// up, fetched the first time it is.
    fn seed_history_when_connected(&mut self, cx: &mut Context<Self>) {
        if !self.history_seed_pending || !self.ssh_connected() {
            return;
        }
        self.history_seed_pending = false;
        let fetch = self.history_seed_fetch(cx);
        if matches!(fetch, HistorySeedFetch::None) {
            return;
        }
        // A command still waiting for its exit code stays pending: the load
        // will not hold it, and `install_loaded_history` keeps it from the
        // list it replaces. Flushing here would record it without the exit.
        self.spawn_history_load(self.history_scope.clone(), fetch, cx);
    }

    /// Load `scope`'s list off the UI thread and install it, unless the pane
    /// has moved on to another scope or a newer load has started meanwhile.
    fn spawn_history_load(
        &mut self,
        scope: super::history::Scope,
        fetch: HistorySeedFetch,
        cx: &mut Context<Self>,
    ) {
        self.history_load_gen = self.history_load_gen.wrapping_add(1);
        let generation = self.history_load_gen;
        let loading = scope.clone();
        cx.spawn(async move |this, cx| {
            let loaded = cx
                .background_spawn(async move {
                    super::history::load_with_shell_files(&loading, fetch.read())
                })
                .await;
            this.update(cx, |view, cx| {
                if view.history_scope != scope || view.history_load_gen != generation {
                    return;
                }
                view.install_loaded_history(loaded);
                let cwd = view.ranked_cwd.clone();
                view.rerank_history(cwd.as_deref());
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Replace the list with a finished load, keeping anything run while it was
    /// in flight that it does not already hold — as the most recent entries,
    /// which is what they are.
    fn install_loaded_history(&mut self, loaded: super::history::History) {
        let previous = std::mem::replace(&mut self.history, loaded.entries);
        let mut counts = std::mem::replace(&mut self.history_counts, loaded.counts);
        let mut cwds = std::mem::replace(&mut self.history_cwds, loaded.cwds);
        let mut meta = std::mem::replace(&mut self.history_meta, loaded.meta);
        if !previous.is_empty() {
            let known: std::collections::HashSet<String> = self.history.iter().cloned().collect();
            for line in previous {
                if known.contains(&line) {
                    continue;
                }
                if let Some(n) = counts.remove(&line) {
                    self.history_counts.insert(line.clone(), n);
                }
                if let Some(dirs) = cwds.remove(&line) {
                    self.history_cwds.insert(line.clone(), dirs);
                }
                if let Some(m) = meta.remove(&line) {
                    self.history_meta.insert(line.clone(), m);
                }
                self.history.push(line);
            }
        }
        self.history_nav = None;
        self.history_ready = true;
    }

    fn history_seed_fetch(&self, cx: &mut Context<Self>) -> HistorySeedFetch {
        match history_seed_source(
            self.history_scope.is_local(),
            self.host_id.is_local(),
            self.remote_context().map(|r| r.kind),
        ) {
            HistorySeedSource::None => HistorySeedFetch::None,
            HistorySeedSource::WorkspaceHost => {
                HistorySeedFetch::Host(self.workspace_host_history_files(cx))
            }
            HistorySeedSource::PaneSftp => HistorySeedFetch::Sftp(crate::ui::sftp::SftpRoute::new(
                self.pane_id,
                self.workspace.clone(),
            )),
        }
    }

    fn workspace_host_history_files(
        &self,
        cx: &mut Context<Self>,
    ) -> Vec<(crate::ui::host_ops::SharedHost, std::path::PathBuf)> {
        let Some(host) = self.host(cx) else {
            return Vec::new();
        };
        if !host.is_connected() {
            return Vec::new();
        }
        let Some(home) = crate::ui::remote_connect::HostLinks::home(cx, self.host_id) else {
            return Vec::new();
        };
        super::history::shell_history_names()
            .into_iter()
            .map(|name| (std::sync::Arc::clone(&host), host.join(&home, name)))
            .collect()
    }

    fn refresh_git_status(
        &mut self,
        cwd: Option<std::path::PathBuf>,
        trigger: GitRefresh,
        cx: &mut Context<Self>,
    ) {
        use crate::terminal::git_status::GitStatusCache;

        let changed = self.git_status_cwd != cwd;
        self.git_status_cwd = cwd.clone();
        let Some(cwd) = cwd else {
            if changed {
                cx.notify();
            }
            return;
        };
        let id = self.host_id;
        let Some(host) = self.host(cx) else {
            if changed {
                cx.notify();
            }
            return;
        };
        if !host.is_connected() {
            if changed {
                cx.notify();
            }
            return;
        }
        cx.default_global::<GitStatusCache>();
        let claimed = cx.update_global::<GitStatusCache, _>(|cache, _| match trigger {
            GitRefresh::Edge => cache.begin_probe(id, &cwd),
            GitRefresh::Opportunistic => {
                cache.begin_probe_throttled(id, &cwd, OPPORTUNISTIC_GIT_GAP)
            }
            GitRefresh::Retry => cache.begin_probe_throttled(id, &cwd, GIT_RETRY_GAP),
        });
        if !claimed {
            return;
        }
        let probe_cwd = cwd.clone();
        let pane = cx.weak_entity();
        crate::ui::host_ops::HostOps::run_detached(
            host,
            cx,
            move |h| crate::terminal::git_status::probe_repo(h, &probe_cwd),
            move |cx, result| {
                use crate::terminal::git_status::RepoProbe;
                let rerun = cx.update_global::<GitStatusCache, _>(|cache, _| match result {
                    RepoProbe::Repo(snap) => cache.finish_probe(id, &cwd, Some(snap)),
                    RepoProbe::NotARepo => cache.finish_probe(id, &cwd, None),
                    RepoProbe::Failed => cache.fail_probe(id, &cwd),
                });
                if rerun {
                    let _ = pane.update(cx, |view, cx| {
                        if view.git_status_cwd.as_deref() == Some(&cwd) {
                            view.refresh_git_status(Some(cwd), GitRefresh::Edge, cx);
                        }
                    });
                }
            },
        );
    }

    /// Report an agent that has just started in this pane ([`AgentDetected`]),
    /// once per start, and never one that was already running when this view
    /// reattached to the pane.
    fn poll_agent_detection(&mut self, at_prompt: bool, cx: &mut Context<Self>) {
        let agent = self.terminal.foreground_agent();
        if agent != self.seen_agent {
            self.seen_agent = agent;
            if let Some(agent) = agent
                && self.agent_detection_armed
            {
                cx.emit(AgentDetected(agent));
            }
        }
        if agent.is_none() && at_prompt {
            self.agent_detection_armed = true;
        }
    }

    fn poll_agent_status(
        &mut self,
        notify_allowed: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        use crate::core::cli_agent::AgentStatus;

        // Attaching to a pane the daemon kept alive — the app restarting onto
        // last session's tabs above all — has the daemon replay the pane's
        // stored agent status as an ordinary report. When this app has never
        // watched the pane, that is a baseline, not an edge: the turn it
        // describes ended before this view existed, often before this process
        // did, and reading it as "a result just landed" is what used to bring
        // every restored agent tab up wearing an unread badge for output its
        // reader had long since read.
        //
        // When an earlier view of this app did watch the pane (a workspace
        // switched out and back, a window reopened from the tray), its read
        // mark knows more than the replay does, so the replay stays an edge and
        // the mark decides below: the same finished turn takes its badge back
        // as the reader left it, anything else is news (#870).
        let adopted_baseline = match self.terminal.take_replayed_agent_status() {
            Some(restored)
                if !cx
                    .try_global::<AgentReadMarks>()
                    .is_some_and(|marks| marks.0.contains_key(&(self.host_id, self.pane_id))) =>
            {
                self.last_agent_status = restored;
                self.agent_status_seen = true;
                true
            }
            _ => false,
        };

        let session = self.terminal.agent_session();
        if session.as_ref().is_some_and(|s| s.rich) {
            self.agent_was_rich = true;
        }
        if self.terminal.foreground_agent().is_none() && session.is_none() {
            self.agent_was_rich = false;
        }

        let identity = (
            session.as_ref().and_then(|s| s.session_id.clone()),
            session.as_ref().and_then(|s| s.launch_argv.clone()),
        );
        if identity != self.last_agent_session {
            self.last_agent_session = identity;
            cx.emit(AgentSessionChanged);
        }

        let status = session.as_ref().map(|s| s.status);
        let turns = session.as_ref().map_or(0, |s| s.turns);
        if adopted_baseline {
            // From here on this app is watching the pane, so a later rebuild
            // must find a mark rather than adopt its own replay.
            self.record_agent_read_mark(turns, cx);
        }
        if status == self.last_agent_status {
            return false;
        }
        let prev = std::mem::replace(&mut self.last_agent_status, status);
        let first_sight = !std::mem::replace(&mut self.agent_status_seen, true);
        self.pending_finish_notice = None;
        // tty7's own conclusion, not the agent's: the user interrupted the
        // turn, or it went silent. Neither is a result to announce.
        let inferred = session.as_ref().is_some_and(|s| s.inferred);

        // A view built over a pane that already holds a finished turn sees
        // `Done` arrive from nothing, the same as a turn finishing now. If the
        // pane's previous view left a mark for this session at this turn count,
        // it is the turn the reader was already shown: take their badge back as
        // they left it instead of raising a new one (#870). A turn that
        // finished after the old view went has no such mark, or a lower count.
        if first_sight
            && status == Some(AgentStatus::Done)
            && let Some(mark) = cx
                .try_global::<AgentReadMarks>()
                .and_then(|marks| marks.0.get(&(self.host_id, self.pane_id)))
                .filter(|mark| {
                    mark.status == Some(AgentStatus::Done)
                        && mark.session == self.last_agent_session
                        && mark.turns == turns
                })
                .cloned()
        {
            self.agent_result_unread = mark.unread && !self.focus_handle.is_focused(window);
            self.keep_unread_on_focus = false;
            self.record_agent_read_mark(turns, cx);
            cx.notify();
            return false;
        }

        let turn_finished = status == Some(AgentStatus::Done) && prev != Some(AgentStatus::Done);

        match status {
            Some(AgentStatus::Done) if prev != Some(AgentStatus::Done) => {
                // Whether the reader saw the result is a question about the
                // window's live focus, not about the last focus callback this
                // pane happened to receive. A pane focused while it was being
                // built, before its leaf was attached, never gets the blur that
                // would clear `self.focused` — trusting the cached flag there
                // drops the badge on the one pane the reader is not looking at.
                self.agent_result_unread = !inferred && !self.focus_handle.is_focused(window);
                self.keep_unread_on_focus = false;
            }
            Some(AgentStatus::Done) => {}
            _ => {
                self.agent_result_unread = false;
                self.keep_unread_on_focus = false;
            }
        }
        self.record_agent_read_mark(turns, cx);

        let rich = session.as_ref().is_some_and(|s| s.rich);
        let agent_name = self
            .terminal
            .foreground_agent()
            .map(|a| a.display_name())
            .unwrap_or("Agent");
        match status {
            Some(AgentStatus::Working) => {
                self.agent_turn_started = Some(std::time::Instant::now());
            }
            Some(AgentStatus::Waiting) if rich && notify_allowed => {
                let body = session
                    .as_ref()
                    .and_then(|s| s.message.clone())
                    .unwrap_or_else(|| t(L10nKey::NotifyAgentWaiting).to_string());
                self.notify_pane(Some(agent_name), &body, cx);
            }
            Some(AgentStatus::Done)
                if rich
                    && notify_allowed
                    && !inferred
                    && matches!(
                        prev,
                        Some(AgentStatus::Working) | Some(AgentStatus::Waiting)
                    ) =>
            {
                let body = match self.agent_turn_started.take() {
                    Some(start) => {
                        let secs = start.elapsed().as_secs().to_string();
                        t_fmt(L10nKey::NotifyAgentFinished, &[("secs", &secs)])
                    }
                    None => t(L10nKey::NotifyTurnFinished).to_string(),
                };
                // Held back briefly: a turn that ends only for the next one to
                // start at once — a message queued while the agent worked, a
                // `Stop` hook sending it back to work — is not finished, and
                // announcing it would be a notification about nothing.
                let agent_name = agent_name.to_string();
                self.pending_finish_notice = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(AGENT_DONE_SETTLE).await;
                    this.update(cx, |view, cx| {
                        view.pending_finish_notice = None;
                        view.notify_pane(Some(&agent_name), &body, cx);
                    })
                    .ok();
                }));
            }
            _ => {}
        }
        cx.notify();
        turn_finished
    }

    fn at_shell_prompt(&self) -> bool {
        self.terminal.at_prompt()
    }

    fn cursor_cell(&self) -> Option<(usize, usize)> {
        let term = self.terminal.term.lock();
        let content = term.renderable_content();
        let row = content.cursor.point.line.0 + content.display_offset as i32;
        let col = content.cursor.point.column.0;
        (row >= 0).then_some((row as usize, col))
    }

    /// Where the IME should compose when the input bar has moved below the
    /// prompt (see [`input_start`]): the start of the bar's first row. `None`
    /// when the bar is beside the prompt, or not up at all — the prompt's own
    /// cursor cell is right then. Takes the cursor as the frame snapshot saw
    /// it rather than locking the terminal again mid-paint.
    pub(super) fn input_ime_cell(
        &self,
        row: usize,
        col: usize,
        cols: usize,
    ) -> Option<(usize, usize)> {
        if !self.input_active() || self.reverse_search.is_some() {
            return None;
        }
        match input_start(col, cols.max(1)) {
            (0, _) => None,
            (rows, col) => Some((row + rows, col)),
        }
    }

    pub(super) fn input_scroll_rows(&self) -> usize {
        if !self.input_active() || self.reverse_search.is_some() {
            return 0;
        }
        let Some((crow, ccol)) = self.cursor_cell() else {
            return 0;
        };
        let (rows, cols, offset) = {
            let term = self.terminal.term.lock();
            (
                term.screen_lines(),
                term.columns(),
                term.grid().display_offset(),
            )
        };
        if offset != 0 {
            return 0;
        }
        let chars: Vec<char> = self.cmd.text().chars().collect();
        let (visual_rows, caret_vrow) = input_overlay_rows(
            &chars,
            self.cmd.cursor(),
            &self.marked_text,
            input_start(ccol, cols.max(1)),
            cols.max(1),
        );
        input_overflow_shift(crow, caret_vrow, visual_rows, rows)
    }

    fn editor_char_index(&self, col: usize, row: usize, clamp: bool) -> Option<usize> {
        if !self.input_active() {
            return None;
        }
        let (srow, scol) = self.cursor_cell()?;
        if row < srow {
            return clamp.then_some(0);
        }
        let cols = self.terminal.term.lock().columns().max(1);
        let chars: Vec<char> = self.cmd.text().chars().collect();
        wrapped_click_index(
            &chars,
            input_start(scol, cols),
            cols,
            col,
            row - srow,
            clamp,
        )
    }

    /// Whether a click on `row`/`col` lands on the prompt the shell drew,
    /// ahead of where the input bar's text begins.
    fn click_on_prompt(&self, col: usize, row: usize) -> bool {
        let Some((srow, scol)) = self.cursor_cell() else {
            return false;
        };
        if row < srow {
            return false;
        }
        let cols = self.terminal.term.lock().columns().max(1);
        before_input(input_start(scol, cols), col, row - srow)
    }

    pub fn editor_click(
        &mut self,
        col: usize,
        row: usize,
        clicks: usize,
        shift: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        // A click on the prompt itself — the branch in `git:(main)`, the
        // directory before it — is on the prompt's text, not the editor's.
        // It goes to the grid's select like a click on any other output, and
        // leaves the caret where it was: the first half of a double click
        // must not have already thrown it to the start of the line.
        if self.click_on_prompt(col, row) {
            return false;
        }
        let Some(idx) = self.editor_char_index(col, row, false) else {
            return false;
        };
        match clicks {
            1 if shift => {
                self.cmd.extend_to(idx);
                self.editor_selecting = true;
                self.editor_drag_word = None;
            }
            1 => {
                self.cmd.set_cursor(idx);
                self.cmd.clear_selection();
                self.editor_selecting = true;
                self.editor_drag_word = None;
            }
            2 => {
                let cfg = cx.global::<Config>();
                let (seps, smart) = (cfg.word_separators.clone(), cfg.smart_select);
                self.cmd.select_word_at(idx, &seps, smart);
                self.editor_selecting = true;
                self.editor_drag_word = self.cmd.selection();
            }
            _ => {
                self.cmd.select_all();
                self.editor_selecting = false;
                self.editor_drag_word = None;
            }
        }
        self.editor_select_gesture = true;
        self.editor_goal_col = None;
        self.close_completion();
        self.cursor_visible = true;
        cx.notify();
        true
    }

    pub fn editor_drag(&mut self, col: usize, row: usize, cx: &mut Context<Self>) -> bool {
        if !self.editor_selecting {
            return false;
        }
        let Some(idx) = self.editor_char_index(col, row, true) else {
            return false;
        };
        if let Some((s, e)) = self.editor_drag_word {
            let cfg = cx.global::<Config>();
            let (seps, smart) = (cfg.word_separators.clone(), cfg.smart_select);
            self.cmd.extend_word_to(s, e, idx, &seps, smart);
        } else {
            self.cmd.extend_to(idx);
        }
        self.cursor_visible = true;
        cx.notify();
        true
    }

    pub fn input_active(&self) -> bool {
        self.input_inactive_reason().is_none()
    }

    /// Moves this pane between tty7's inline editor and the shell's own line
    /// editor while it is live.
    ///
    /// A line the user already typed is not dropped on the floor: it is handed
    /// to the shell the same way an unknown chord hands one over, so the text
    /// is still on the prompt to finish under ZLE/readline. A multi-line draft
    /// has nowhere to go on a shell prompt, so it stays in the editor and comes
    /// back if the setting is turned on again.
    pub(crate) fn set_prompt_editor(&mut self, on: bool, cx: &mut Context<Self>) {
        if self.prompt_editor == on {
            return;
        }
        if !on && self.input_active() && !self.cmd.text().is_empty() {
            self.handoff_line_to_shell(&[], cx);
        }
        self.prompt_editor = on;
        self.close_completion();
        self.reverse_search = None;
        cx.notify();
    }

    fn input_inactive_reason(&self) -> Option<&'static str> {
        // The one gate for `prompt_editor: false`. Every path that could take a
        // prompt away from the shell — keys, IME commits, paste, Tab, the
        // completion and reverse-search menus, the input bar itself — asks this
        // first, so answering here is what makes the mode whole instead of a
        // special case per key.
        if !self.prompt_editor {
            return Some("the inline prompt editor is turned off");
        }
        if self.terminal.exited {
            return Some("the shell has exited");
        }
        if self.search_focused {
            return Some("the search field holds the keyboard");
        }
        if self.on_alt_screen() {
            return Some("the pane is on the alternate screen");
        }
        if self.shell_vi_prompt() {
            return Some("the shell prompt is in vi mode");
        }
        if self.handoff_active() {
            return Some("this prompt's line was already handed to the shell");
        }
        if !self.at_shell_prompt() {
            return Some("the shell has not reported a prompt (no OSC 133)");
        }
        None
    }

    fn link_inactive_reason(&self, cx: &gpui::App) -> Option<&'static str> {
        (!self.accepts_input(cx)).then_some("the remote link is not attached")
    }

    fn shell_vi_prompt(&self) -> bool {
        self.terminal.shell_vi_mode() && self.terminal.at_prompt() && !self.on_alt_screen()
    }

    fn handoff_active(&self) -> bool {
        let Some(handoff) = self.editor_handoff else {
            return false;
        };
        handoff.cycle == self.terminal.prompt_cycle()
            && handoff.prompt_start_seq == self.terminal.prompt_start_seq()
            && handoff
                .interrupt_seq
                .is_none_or(|seq| self.terminal.prompt_seq() <= seq)
            && self.terminal.at_prompt()
            && !self.on_alt_screen()
    }

    fn arm_editor_handoff(&mut self) {
        self.editor_handoff = Some(EditorHandoff {
            cycle: self.terminal.prompt_cycle(),
            prompt_start_seq: self.terminal.prompt_start_seq(),
            interrupt_seq: None,
        });
    }

    fn shell_owns_prompt(&self) -> bool {
        // With the prompt editor off the shell owns every prompt, always. That
        // is what keeps the gap hold and the typeahead record — both of which
        // exist to feed tty7's editor, and one of which erases the line with
        // ^U before doing it — away from a line only ZLE is editing.
        !self.prompt_editor || self.shell_vi_prompt() || self.handoff_active()
    }

    pub(crate) fn on_alt_screen(&self) -> bool {
        self.terminal
            .term
            .lock()
            .mode()
            .contains(TermMode::ALT_SCREEN)
    }

    fn typeahead_blocked(&self) -> bool {
        self.on_alt_screen()
            || self.terminal.foreground_agent().is_some()
            || self.terminal.agent_session().is_some()
    }

    fn sync_typeahead_owner(&mut self) {
        let blocked = self.typeahead_blocked();
        sync_typeahead_owner_state(
            &mut self.typeahead,
            &mut self.last_typeahead_blocked,
            blocked,
        );
    }

    fn observe_typeahead(&mut self, input: RawInput<'_>) {
        // The input that crosses an ownership boundary belongs to neither side.
        let blocked = self.typeahead_blocked();
        observe_typeahead_for_owner(
            &mut self.typeahead,
            &mut self.last_typeahead_blocked,
            input,
            blocked,
        );
    }

    fn flush_typeahead(&mut self) {
        let pasted = self.typeahead.pasted();
        let Some(seed) = self.typeahead.drain() else {
            return;
        };
        self.terminal.write(vec![0x15]);
        if !seed.is_empty() {
            self.prepend_into_editor(&seed, pasted);
        }
    }

    /// Take the record into the editor without paying the wipe yet. Every door
    /// into the editor opens with this.
    ///
    /// `at_prompt` comes back on the `D` mark, a whole prompt draw ahead of the
    /// `B` that arms `zle_reading`, and this editor is live for that whole
    /// window. Everything it offers rewrites the line — history recall and the
    /// ghost suggestion replace it wholesale, ⌃U empties it, completion filters
    /// on it — so the line has to be whole *before* those run, not stitched
    /// back together at submit time in front of whatever replaced it. Folding
    /// it in that late made `↑` then Enter run the recalled entry with the gap
    /// text glued to its front, and ⌃U then Enter bring back the text ⌃U had
    /// just cleared.
    ///
    /// The `^U` stays owed until `flush_typeahead`, which keeps it where it has
    /// always been on the wire: immediately before the line. Sending it here
    /// instead would put it out before the shell's own editor is reading.
    fn adopt_typeahead(&mut self) {
        let pasted = self.typeahead.pasted();
        if let Some(seed) = self.typeahead.adopt() {
            self.prepend_into_editor(&seed, pasted);
        }
    }

    fn wipe_pending_typeahead(&mut self) {
        if self.typeahead.drain().is_some() {
            self.terminal.write(vec![0x15]);
        }
    }

    fn gap_holdable(&self) -> bool {
        self.terminal.shell_active() && !self.on_alt_screen() && !self.shell_owns_prompt()
    }

    /// `pasted` says the text came off the clipboard rather than the keyboard,
    /// so that a paste the hold keeps for the editor still reaches it marked.
    fn write_gap_text(&mut self, text: &str, bytes: Vec<u8>, pasted: bool, cx: &mut Context<Self>) {
        if self.shell_owns_prompt() {
            self.release_hold();
            self.terminal.write(bytes);
            return;
        }
        if self.gap_holdable() && !text.chars().any(char::is_control) {
            let held = if pasted {
                self.hold.hold_pasted_text(text, &bytes)
            } else {
                self.hold.hold_text(text, &bytes)
            };
            match held {
                Verdict::Held(arm) => {
                    if let Some(epoch) = arm {
                        self.arm_hold_timer(epoch, cx);
                    }
                    return;
                }
                Verdict::Passthrough => {}
            }
        } else {
            self.release_hold();
        }
        self.terminal.write(bytes);
        self.observe_gap_text(text, pasted);
    }

    /// Move whatever the gap hold collected into the editor's buffer, keeping
    /// the paste mark with it.
    ///
    /// The hold is the one route into that buffer that does not run through
    /// the editor: text arriving before the prompt does is kept out here and
    /// prepended when the editor takes over. A paste that lost its provenance
    /// on the way would be submitted as typed (#660) — see
    /// [`CmdEditor::prepend_pasted`].
    fn engage_hold_into_editor(&mut self) {
        let pasted = self.hold.pasted();
        let Some(net) = self.hold.engage() else {
            return;
        };
        self.prepend_into_editor(&net, pasted);
    }

    /// Put text in front of the editor's line that the editor did not receive
    /// through its own keys, keeping the provenance that decides how the line
    /// is submitted (#660). Both routes that do this — the gap hold and the
    /// typeahead record — carry a `pasted()` to read before they hand over.
    fn prepend_into_editor(&mut self, text: &str, pasted: bool) {
        if pasted {
            self.cmd.prepend_pasted(text);
        } else {
            self.cmd.prepend_str(text);
        }
    }

    /// A gap's text on its way to the record, which replays it into the editor
    /// later — so a paste has to be recorded as one.
    fn observe_gap_text(&mut self, text: &str, pasted: bool) {
        self.observe_typeahead(if pasted {
            RawInput::Pasted(text)
        } else {
            RawInput::Text(text)
        });
    }

    fn release_hold(&mut self) {
        let pasted = self.hold.pasted();
        if let Some((net, bytes)) = self.hold.release() {
            self.terminal.write(bytes);
            self.observe_gap_text(&net, pasted);
        }
    }

    fn arm_hold_timer(&mut self, epoch: u64, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(HOLD_WINDOW).await;
            let _ = this.update(cx, |view, cx| view.dump_hold(epoch, cx));
        })
        .detach();
    }

    fn dump_hold(&mut self, epoch: u64, cx: &mut Context<Self>) {
        if !self.accepts_input(cx) {
            let _ = self.hold.timeout(epoch);
            return;
        }
        let pasted = self.hold.pasted();
        if let Some((net, bytes)) = self.hold.timeout(epoch) {
            self.terminal.write(bytes);
            self.observe_gap_text(&net, pasted);
            cx.notify();
        }
    }

    fn insert_newline_action(&mut self, cx: &mut Context<Self>) {
        if !self.input_active() || self.reverse_search.is_some() {
            cx.propagate();
            return;
        }
        self.jump_to_prompt();
        self.close_completion();
        self.cursor_visible = true;
        self.cmd.insert_str("\n");
        self.history_nav = None;
        self.editor_goal_col = None;
        self.last_word_nav = None;
        cx.notify();
    }

    fn insert_newline_fallback_action(&mut self, cx: &mut Context<Self>) {
        if self.input_active() {
            self.insert_newline_action(cx);
        } else if (self.search.is_some() && self.search_focused)
            || self.key_flags().kitty_active()
            || !self.accepts_input(cx)
        {
            cx.propagate();
        } else {
            self.send_shortcut_bytes(self.key_flags().legacy_newline_bytes(), "enter", cx);
        }
    }

    fn accept_line(&mut self, cx: &mut Context<Self>) {
        if self
            .completion
            .as_ref()
            .is_some_and(|s| s.selected().is_some())
        {
            self.completion_accept(cx);
            return;
        }
        self.close_completion();
        self.submit_command(cx);
    }

    fn submit_command(&mut self, cx: &mut Context<Self>) {
        if self.terminal.exited || !self.accepts_input(cx) {
            return;
        }
        self.engage_hold_into_editor();
        // The shell is still holding the recorded text on its own line, and the
        // ^U that erases it has not gone out yet: `at_prompt` comes back on the
        // `D` mark, before the prompt is even drawn, while the wipe waits for
        // `B`. The key that got here has folded the seed into the line already,
        // so this is usually just paying the wipe that left owed; where nothing
        // has, the drain still puts the seed back the way every other drain
        // does. Dropping it submitted only what was typed after the handover,
        // and an empty command when that was nothing, which is the blank line
        // #433 reports.
        self.flush_typeahead();
        let line = self.cmd.text();
        if !line.trim().is_empty() {
            let cwd = self.cwd();
            let now = unix_now();
            *self.history_counts.entry(line.clone()).or_insert(0) += 1;
            if let Some(dir) = cwd.as_ref().and_then(|p| p.to_str()) {
                self.history_cwds
                    .entry(line.clone())
                    .or_default()
                    .insert(dir.to_string());
            }
            self.history_meta.insert(
                line.clone(),
                super::history::EntryMeta {
                    ts: Some(now),
                    exit: None,
                },
            );
            // One entry per command, at its latest run: the same global
            // dedup `normalize` applies on load, so ↑ does not step onto a
            // command twice and a restart does not reorder anything.
            self.history.retain(|h| *h != line);
            self.history.push(line.clone());
            self.flush_pending_history();
            self.pending_history = Some(PendingHistory {
                line: line.clone(),
                cwd: cwd.clone(),
                ts: now,
                seq: self.terminal.prompt_seq(),
            });
            self.rerank_history(cwd.as_deref());
        }
        // The dedup above can shift entries down, so nothing may keep an
        // index into `history` across a submit.
        self.history_nav = None;
        self.last_word_nav = None;
        self.history_stash.clear();
        self.history_prefix.clear();
        self.close_completion();

        let bracketed = self
            .terminal
            .term
            .lock()
            .mode()
            .contains(TermMode::BRACKETED_PASTE);
        let pasted = self.cmd.pasted();
        self.terminal.write(submit_bytes(&line, bracketed, pasted));
        self.cmd.clear();
        self.cursor_visible = true;
        self.jump_to_prompt();
        cx.notify();
    }

    fn insert_last_word(&mut self, cx: &mut Context<Self>) {
        let resumed = self.last_word_nav.take().filter(|walk| {
            let len = walk.word.chars().count();
            self.cmd.cursor() == walk.at + len
                && self.cmd.selection().is_none()
                && self
                    .cmd
                    .text()
                    .chars()
                    .skip(walk.at)
                    .take(len)
                    .eq(walk.word.chars())
        });
        let start = match &resumed {
            Some(walk) => walk.entry.checked_sub(1),
            None => self.history.len().checked_sub(1),
        };
        let Some(mut entry) = start else {
            self.last_word_nav = resumed;
            return;
        };
        let word = loop {
            if let Some(w) = self.history[entry].split_whitespace().next_back() {
                break w.to_string();
            }
            let Some(older) = entry.checked_sub(1) else {
                self.last_word_nav = resumed;
                return;
            };
            entry = older;
        };

        if let Some(walk) = resumed {
            self.cmd.clear_selection();
            self.cmd.set_cursor(walk.at);
            self.cmd.extend_to(walk.at + walk.word.chars().count());
            self.cmd.delete_selection();
        }
        self.cmd.insert_str(&word);
        let at = self.cmd.cursor() - word.chars().count();
        self.last_word_nav = Some(LastWordWalk { entry, at, word });
        self.history_nav = None;
        cx.notify();
    }

    /// Walk older history, matching the prefix captured when navigation
    /// started — zsh's `up-line-or-beginning-search`, which macOS users get
    /// from ↑ and Ctrl+P. The prefix is the text left of the cursor, so
    /// Ctrl+A then ↑ walks every entry; the whole line is stashed separately
    /// because ↓ past the newest match has to restore what was typed, cursor
    /// tail included.
    fn history_prev(&mut self, cx: &mut Context<Self>) {
        let from = match self.history_nav {
            None => {
                let line = self.cmd.text();
                self.history_prefix = line[..self.cmd.cursor_byte()].to_string();
                self.history_stash = line;
                self.history.len()
            }
            Some(i) => i,
        };
        if let Some(next) = (0..from)
            .rev()
            .find(|&i| self.history[i].starts_with(&self.history_prefix))
        {
            self.history_nav = Some(next);
            self.cmd.set(&self.history[next]);
            cx.notify();
        }
    }

    fn history_next(&mut self, cx: &mut Context<Self>) {
        let Some(i) = self.history_nav else {
            return;
        };
        if let Some(next) =
            (i + 1..self.history.len()).find(|&j| self.history[j].starts_with(&self.history_prefix))
        {
            self.history_nav = Some(next);
            self.cmd.set(&self.history[next]);
        } else {
            self.history_nav = None;
            self.history_prefix.clear();
            let stash = std::mem::take(&mut self.history_stash);
            self.cmd.set(&stash);
        }
        cx.notify();
    }

    fn rerank_history(&mut self, cwd: Option<&std::path::Path>) {
        let cwd_str = cwd.and_then(|p| p.to_str());
        self.history_frecency = super::history::frecency_scores(
            &self.history,
            &self.history_counts,
            &self.history_cwds,
            cwd_str,
        );
        self.ranked_cwd = cwd.map(std::path::Path::to_path_buf);
    }

    fn flush_pending_history(&mut self) {
        let Some(p) = self.pending_history.take() else {
            return;
        };
        let exit = (self.terminal.prompt_seq() > p.seq && self.terminal.at_prompt())
            .then(|| self.terminal.last_exit_code())
            .flatten();
        if exit.is_some()
            && let Some(m) = self.history_meta.get_mut(&p.line)
        {
            m.exit = exit;
        }
        super::history::append(&self.history_scope, &p.line, p.cwd.as_deref(), p.ts, exit);
    }

    /// The inline suggestion: the most recent entry that extends the line,
    /// preferring one run in the current directory and falling back to the
    /// most recent anywhere. Commands that last exited non-zero are never
    /// offered. Pure recency, not frecency, so the ghost names what ↑ would
    /// recall rather than an older command that merely ran more often; Ctrl+R
    /// is where frecency ranks.
    fn ghost_suggestion(&self) -> Option<String> {
        if self.cmd.is_empty() || self.cmd.cursor() != self.cmd.len() {
            return None;
        }
        let line = self.cmd.text();
        let cwd = self.ranked_cwd.as_deref().and_then(|p| p.to_str());
        let mut elsewhere = None;
        for h in self.history.iter().rev() {
            if h.len() <= line.len() || !h.starts_with(&line) {
                continue;
            }
            if self
                .history_meta
                .get(h)
                .and_then(|m| m.exit)
                .is_some_and(|code| code != 0)
            {
                continue;
            }
            let here = cwd.is_some_and(|dir| {
                self.history_cwds
                    .get(h)
                    .is_some_and(|dirs| dirs.contains(dir))
            });
            if here || cwd.is_none() {
                return Some(h.clone());
            }
            elsewhere.get_or_insert(h);
        }
        elsewhere.cloned()
    }

    fn note_integration_gap(&mut self, cx: &mut Context<Self>) {
        if self.integration_notice_shown
            || self.terminal.shell_active()
            || self.on_alt_screen()
            || self.created_at.elapsed() < INTEGRATION_GRACE
        {
            return;
        }
        self.integration_notice_shown = true;
        self.integration_notice = Some(integration_notice_message(None));
        cx.notify();

        let pane_id = self.pane_id;
        let route = self.pane_route();
        cx.spawn(async move |this, cx| {
            let fg = cx
                .background_executor()
                .spawn(async move {
                    RemoteTerminal::list_panes_on(&route)
                        .into_iter()
                        .find(|p| p.pane_id == pane_id)
                        .map(|p| p.title)
                })
                .await;
            if let Some(shim) = fg.as_deref().and_then(known_pty_shim) {
                let _ = this.update(cx, |view, cx| {
                    if view.integration_notice.is_some() {
                        view.integration_notice = Some(integration_notice_message(Some(shim)));
                        cx.notify();
                    }
                });
            }
            cx.background_executor()
                .timer(INTEGRATION_NOTICE_TIMEOUT)
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.integration_notice.take().is_some() {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn start_reverse_search(&mut self) {
        if self.reverse_search.is_none() {
            // The text left of the cursor is what the user means to continue:
            // seed the query with it, as ↑ does, so Ctrl+R narrows the list
            // instead of starting from everything. Ctrl+A first searches all
            // history, because then nothing sits left of the cursor.
            let line = self.cmd.text();
            let prefix = &line[..self.cmd.cursor_byte()];
            self.reverse_search = Some(ReverseSearch::with_query(
                &self.history,
                &self.history_frecency,
                prefix,
            ));
        }
    }

    fn handle_reverse_search_key(&mut self, ks: &gpui::Keystroke, cx: &mut Context<Self>) {
        let m = &ks.modifiers;
        if !m.control && !m.platform && !m.alt {
            if let Some(ch) = ks.key_char.as_deref() {
                if !ch.is_empty() && ch.chars().all(|c| c >= '\u{20}' && c != '\u{7f}') {
                    if let Some(rs) = self.reverse_search.as_mut() {
                        rs.push_query(ch, &self.history, &self.history_frecency);
                    }
                    cx.notify();
                    return;
                }
            }
        }
        let Some(rs) = self.reverse_search.as_mut() else {
            return;
        };
        match rs.handle_key(ks, &self.history, &self.history_frecency) {
            reverse_search::Action::Redraw => {}
            reverse_search::Action::Cancel => self.reverse_search = None,
            reverse_search::Action::Accept(line) => {
                self.reverse_search = None;
                if let Some(line) = line {
                    self.cmd.set(&line);
                }
            }
            reverse_search::Action::Run(line) => {
                self.reverse_search = None;
                self.cmd.set(&line);
                self.submit_command(cx);
            }
        }
        cx.notify();
    }

    /// The menu's Cmd+Enter, which arrives as an action rather than a key:
    /// on macOS the chord is `ToggleFullscreen`, and a window-wide binding is
    /// matched before the pane's key handler ever sees the keystroke.
    fn run_reverse_search_selection(&mut self, cx: &mut Context<Self>) {
        let Some(rs) = self.reverse_search.take() else {
            return;
        };
        if let Some(line) = rs.selected_line(&self.history).map(str::to_string) {
            self.cmd.set(&line);
            self.submit_command(cx);
        }
        cx.notify();
    }

    fn handoff_line_to_shell(&mut self, chord: &[u8], cx: &mut Context<Self>) {
        if !self.accepts_input(cx) {
            return;
        }
        self.engage_hold_into_editor();
        // Same reason as `submit_command`: what the record holds is on the
        // shell's own line, so it belongs in front of the line handed back.
        // The wipe waits until past the multi-line bail, which hands nothing
        // over and so must put nothing on the wire either.
        self.adopt_typeahead();
        let line = self.cmd.text();
        if line.contains('\n') {
            cx.notify();
            return;
        }
        self.close_completion();
        self.flush_typeahead();
        let tail = line.chars().count().saturating_sub(self.cmd.cursor());
        if !line.is_empty() {
            self.terminal.write(line.into_bytes());
            if tail > 0 {
                let left: &[u8] = if self.key_flags().app_cursor() {
                    b"\x1bOD"
                } else {
                    b"\x1b[D"
                };
                self.terminal.write(left.repeat(tail));
            }
        }
        self.cmd.clear();
        self.arm_editor_handoff();
        self.send_to_pty(chord, cx);
    }

    fn tab_pressed(&mut self, forward: bool, cx: &mut Context<Self>) {
        if self.search_focused {
            cx.propagate();
            return;
        }
        if let Some(reason) = self.link_inactive_reason(cx) {
            log::debug!(target: "tty7::completion", "Tab does nothing and the line stays: {reason}");
            return;
        }
        if let Some(reason) = self.input_inactive_reason() {
            log::debug!(target: "tty7::completion", "Tab goes straight to the PTY: {reason}");
            let bytes = self.tab_bytes(!forward);
            self.send_to_pty(&bytes, cx);
            return;
        }
        self.complete_tab(forward, cx);
    }

    fn handoff_tab_to_shell(&mut self, shift: bool, cx: &mut Context<Self>) {
        let bytes = self.tab_bytes(shift);
        self.handoff_line_to_shell(&bytes, cx);
    }

    fn complete_tab(&mut self, forward: bool, cx: &mut Context<Self>) {
        if self.reverse_search.is_some() {
            return;
        }
        if !cx.global::<Config>().tab_completion {
            log::debug!(target: "tty7::completion", "handing the line to the shell: tab_completion is off");
            self.handoff_tab_to_shell(!forward, cx);
            return;
        }
        if self.completion.is_some() {
            self.completion_tab_step(forward, cx);
            return;
        }

        let cwd = self
            .paths_are_local()
            .then(|| self.local_cwd().or_else(|| std::env::current_dir().ok()))
            .flatten();
        let share_cwd = if cwd.is_none() {
            self.wsl_share_cwd()
        } else {
            None
        };
        let line = self.cmd.text();
        let cursor = self.cmd.cursor();
        let comp = match &share_cwd {
            Some(share) => super::completion::complete_foreign(&line, cursor, share),
            None => super::completion::complete(
                &line,
                cursor,
                cwd.as_deref(),
                self.shell_program().as_deref(),
            ),
        };
        let Some(comp) = comp else {
            if self.spawn_remote_path_completion(&line, cursor, cx) {
                return;
            }
            log::debug!(
                target: "tty7::completion",
                "no candidates for {line:?} at {cursor} \
                 (local cwd {cwd:?}, share cwd {share_cwd:?}, remote cwd {:?}); \
                 keeping native prompt",
                self.remote_ssh_cwd(),
            );
            return;
        };

        let pending_generators = comp.pending.len();

        let (word_start, word_end) = match comp.candidates.first() {
            Some(c) => (c.start, c.end),
            None => (word_start_of(&line, cursor), cursor),
        };
        let Some(generation) = self.offer_candidates(
            &line,
            word_start,
            word_end,
            comp.candidates,
            pending_generators,
            cx,
        ) else {
            return;
        };

        let Some(cwd) = cwd else { return };
        for pending in comp.pending {
            let script = pending.script;
            let cwd = cwd.clone();
            cx.spawn(async move |this, cx| {
                let results = cx
                    .background_executor()
                    .spawn(async move { super::generator::run(&script, &cwd) })
                    .await;
                let _ = this.update(cx, |view, cx| {
                    view.completion_merge(generation, results, cx);
                });
            })
            .detach();
        }
    }

    fn offer_candidates(
        &mut self,
        line: &str,
        word_start: usize,
        word_end: usize,
        cands: Vec<completion::Candidate>,
        pending_generators: usize,
        cx: &mut Context<Self>,
    ) -> Option<u64> {
        let has_pending = pending_generators > 0;
        if !has_pending && cands.len() == 1 {
            let c = cands[0].clone();
            self.completion_insert(&c, c.start);
            self.cursor_visible = true;
            cx.notify();
            return None;
        }
        let word: String = line
            .chars()
            .skip(word_start)
            .take(word_end - word_start)
            .collect();
        let shell = self.shell_program();
        let s = CompletionSession::new(word_start, word.clone(), cands, pending_generators);
        if !has_pending
            && let Some(lcp) = s.common_prefix()
            && lcp.chars().count() > word.chars().count()
            && quote_for_shell(&lcp, shell.as_deref()) == lcp
        {
            self.apply_candidate(line, word_start, word_end, &lcp);
        }
        let generation = self.open_completion(s);
        self.cursor_visible = true;
        cx.notify();
        Some(generation)
    }

    /// The cwd to list over the distro's `\\wsl$` share, for a pane whose
    /// filesystem is a WSL distro's: the local wsl.exe pane (tagged by its
    /// remote context) and the WSL-workspace pane (tagged by its workspace
    /// target) both report a POSIX cwd this process cannot read natively.
    fn wsl_share_cwd(&self) -> Option<std::path::PathBuf> {
        let distro = wsl_share_distro(
            self.terminal.remote_context().as_ref(),
            self.workspace.as_ref(),
            self.host_id.is_local(),
        )?;
        let cwd = self.cwd()?;
        wsl_share_path(&distro, &cwd.to_string_lossy())
    }

    fn remote_ssh_cwd(&self) -> Option<String> {
        let owned = match self.terminal.remote_context() {
            Some(remote) => remote.kind == crate::daemon::protocol::RemoteKind::NativeSsh,
            // A WSL workspace carries no SSH spec: there is no connection to
            // list over, and its panes complete through the `\\wsl$` share
            // instead — so only a spec-carrying (SSH) workspace claims the
            // remote-listing path.
            None => self.workspace.as_ref().is_some_and(|w| w.spec.is_some()),
        };
        if !owned {
            return None;
        }
        let cwd = self.cwd()?.to_string_lossy().into_owned();
        cwd.starts_with('/').then_some(cwd)
    }

    fn spawn_remote_path_completion(
        &mut self,
        line: &str,
        cursor: usize,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(cwd) = self.remote_ssh_cwd() else {
            return false;
        };
        let Some(req) = completion::remote_path_request(line, cursor, &cwd) else {
            log::debug!(
                target: "tty7::completion",
                "no remote listing to ask for: {line:?} at {cursor} against {cwd}"
            );
            return false;
        };
        if self.remote_completion_inflight {
            return true;
        }
        self.remote_completion_inflight = true;
        // The listing takes a network round-trip the menu says nothing about
        // — paint the "listing…" pill now, or a slow link reads as a broken
        // Tab key (#585).
        cx.notify();
        let route = crate::ui::sftp::SftpRoute::new(self.pane_id, self.workspace.clone());
        let dir = req.dir.clone();
        let line = line.to_string();
        log::debug!(target: "tty7::completion", "listing {dir} over the remote's own connection");
        cx.spawn(async move |this, cx| {
            let listed = cx.background_spawn(async move { route.list(&dir) }).await;
            let (entries, failed) = match listed {
                Ok(entries) => (entries, None),
                Err(e) => {
                    // A failure is not an empty directory: the two used to
                    // end in the same silence (#585).
                    log::warn!(
                        target: "tty7::completion",
                        "remote listing failed, treating it as no candidates: {e}"
                    );
                    (Vec::new(), Some(e.to_string()))
                }
            };
            let _ = this.update(cx, |view, cx| {
                view.remote_completion_inflight = false;
                if let Some(error) = failed {
                    view.remote_completion_notice = Some(t_fmt(
                        L10nKey::CompletionRemoteListingFailed,
                        &[("error", &error)],
                    ));
                } else {
                    view.remote_path_results(req, &line, cursor, entries, cx);
                }
                // An empty listing closes the menu without one — the pill
                // still has to come down.
                cx.notify();
            });
        })
        .detach();
        true
    }

    fn remote_path_results(
        &mut self,
        req: completion::RemotePathRequest,
        line: &str,
        cursor: usize,
        listed: Vec<crate::daemon::protocol::SftpEntry>,
        cx: &mut Context<Self>,
    ) {
        if let Some(reason) = self
            .link_inactive_reason(cx)
            .or_else(|| self.input_inactive_reason())
        {
            log::debug!(
                target: "tty7::completion",
                "dropping a remote listing for {line:?}: {reason}"
            );
            return;
        }
        if self.cmd.text() != line || self.cmd.cursor() != cursor {
            log::debug!(
                target: "tty7::completion",
                "dropping a remote listing for {line:?}: the line has moved on"
            );
            return;
        }
        let entries: Vec<completion::RemoteEntry> = listed
            .into_iter()
            .map(|e| completion::RemoteEntry {
                is_dir: e.kind == crate::daemon::protocol::SftpEntryKind::Dir || e.target_is_dir,
                name: e.name,
            })
            .collect();
        let cands = completion::remote_path_candidates(&req, &entries);
        log::debug!(
            target: "tty7::completion",
            "{} entries in {}, {} match the word",
            entries.len(),
            req.dir,
            cands.len()
        );
        if cands.is_empty() {
            log::debug!(
                target: "tty7::completion",
                "no remote path candidates for {line:?}; keeping native prompt"
            );
            return;
        }
        self.offer_candidates(line, req.word_start, req.cursor, cands, 0, cx);
    }

    fn open_completion(&mut self, session: CompletionSession) -> u64 {
        self.completion = Some(session);
        self.completion_generation = self.completion_generation.wrapping_add(1);
        self.completion_generation
    }

    fn close_completion(&mut self) {
        let _ = self.take_completion();
    }

    fn take_completion(&mut self) -> Option<CompletionSession> {
        let s = self.completion.take();
        if s.is_some() {
            self.completion_generation = self.completion_generation.wrapping_add(1);
        }
        s
    }

    fn completion_merge(
        &mut self,
        generation: u64,
        results: Vec<super::generator::Parsed>,
        cx: &mut Context<Self>,
    ) {
        if self.completion_generation != generation || self.completion.is_none() {
            return;
        }
        let word_start = self.completion.as_ref().map(|s| s.word_start).unwrap_or(0);
        let chars: Vec<char> = self.cmd.text().chars().collect();
        let cursor = self.cmd.cursor().min(chars.len());
        let end = cursor.max(word_start);
        let live_word: String = if cursor >= word_start {
            chars[word_start..cursor].iter().collect()
        } else {
            String::new()
        };
        let new: Vec<completion::Candidate> = results
            .into_iter()
            .map(|p| completion::Candidate {
                text: p.text,
                kind: CandidateKind::Value,
                start: word_start,
                end,
                description: p.description,
                icon: None,
            })
            .collect();
        let spent = match self.completion.as_mut() {
            Some(s) => {
                s.generator_answered();
                s.merge(new, &live_word);
                s.is_spent()
            }
            None => false,
        };
        if spent {
            self.close_completion();
        }
        cx.notify();
    }

    fn completion_tab_step(&mut self, forward: bool, cx: &mut Context<Self>) {
        if forward {
            let shell = self.shell_program();
            let Some(s) = self.completion.as_ref() else {
                return;
            };
            let (word_start, lcp, lone) = (s.word_start, s.common_prefix(), s.filtered.len() == 1);
            let line = self.cmd.text();
            let cursor = self.cmd.cursor().min(line.chars().count());
            if let Some(lcp) = lcp
                && lcp.chars().count() > cursor.saturating_sub(word_start)
            {
                if lone {
                    self.completion_accept(cx);
                    return;
                }
                if quote_for_shell(&lcp, shell.as_deref()) == lcp {
                    self.apply_candidate(&line, word_start, cursor, &lcp);
                    self.cursor_visible = true;
                    cx.notify();
                    return;
                }
            }
        }
        self.completion_select(forward, cx);
    }

    fn completion_select(&mut self, forward: bool, cx: &mut Context<Self>) {
        if let Some(s) = self.completion.as_mut() {
            s.select(forward);
            self.cursor_visible = true;
            cx.notify();
        }
    }

    fn completion_accept(&mut self, cx: &mut Context<Self>) {
        let Some(s) = self.take_completion() else {
            return;
        };
        if let Some(c) = s.selected().cloned() {
            self.completion_insert(&c, s.word_start);
        }
        self.cursor_visible = true;
        cx.notify();
    }

    fn completion_insert(&mut self, cand: &completion::Candidate, start: usize) {
        let line = self.cmd.text();
        let len = line.chars().count();
        let cursor = self.cmd.cursor().min(len);
        let mut text = quote_for_shell(&cand.text, self.shell_program().as_deref());
        if cand.is_dir() {
            if !text.ends_with('/') {
                text.push('/');
            }
        } else if cursor == len {
            text.push(' ');
        }
        self.apply_candidate(&line, start, cursor, &text);
    }

    fn completion_refilter(&mut self) {
        let Some(s) = self.completion.as_mut() else {
            return;
        };
        let chars: Vec<char> = self.cmd.text().chars().collect();
        let cursor = self.cmd.cursor().min(chars.len());
        let keep = cursor >= s.word_start
            && chars[s.word_start..cursor]
                .iter()
                .all(|c| !c.is_whitespace())
            && {
                let word: String = chars[s.word_start..cursor].iter().collect();
                s.refilter(&word)
            };
        if !keep {
            self.close_completion();
        }
    }

    fn apply_candidate(&mut self, orig: &str, start: usize, end: usize, text: &str) {
        let (line, cursor) = completion::Replacement {
            orig: orig.to_string(),
            start,
            end,
            text: text.to_string(),
        }
        .apply();
        self.cmd.set_with_cursor(&line, cursor);
    }

    pub fn input_text(&mut self, text: &str, cx: &mut Context<Self>) {
        self.commit_text(text, cx);
    }

    pub fn commit_text(&mut self, text: &str, cx: &mut Context<Self>) {
        if self.terminal.exited || text.is_empty() || !self.accepts_input(cx) {
            return;
        }
        if self.composer_takes_typing(text, cx) {
            return;
        }
        // Typing goes to the prompt, so the view has to be looking at it.
        // Only the last branch below used to do this, which is the branch
        // taken when tty7 is *not* driving the line — so scrolling up and
        // typing did the one thing it must never do at a shell prompt:
        // accepted the characters somewhere the user could not see them.
        // `handle_editor_key` has always jumped, so Left and Backspace came
        // back to the prompt and the letters between them did not.
        self.jump_to_prompt();
        if let Some(rs) = self.reverse_search.as_mut() {
            rs.push_query(text, &self.history, &self.history_frecency);
            self.cursor_visible = true;
            cx.notify();
            return;
        }
        if self.input_active() {
            self.adopt_typeahead();
            self.cmd.insert_str(text);
            self.history_nav = None;
            self.editor_goal_col = None;
            self.last_word_nav = None;
            self.completion_refilter();
            self.cursor_visible = true;
            cx.notify();
            return;
        }
        self.write_gap_text(text, text.as_bytes().to_vec(), false, cx);
        self.cursor_visible = true;
        cx.notify();
    }

    pub fn set_marked_text(&mut self, text: String, cx: &mut Context<Self>) {
        self.marked_text = text;
        cx.notify();
    }

    pub fn clear_marked_text(&mut self, cx: &mut Context<Self>) {
        if !self.marked_text.is_empty() {
            self.marked_text.clear();
            cx.notify();
        }
    }

    pub fn on_select_start(
        &mut self,
        col: usize,
        row: usize,
        left: bool,
        clicks: usize,
        shift: bool,
        cx: &mut Context<Self>,
    ) {
        let smart = cx.global::<Config>().smart_select;
        let mut term = self.terminal.term.lock();
        let display_offset = term.grid().display_offset() as i32;
        let point = Point::new(Line(row as i32 - display_offset), Column(col));
        let side = if left { Side::Left } else { Side::Right };
        if shift && clicks == 1 && term.selection.is_some() {
            if let Some(sel) = term.selection.as_mut() {
                sel.update(point, side);
            }
            drop(term);
            self.selecting = true;
            cx.notify();
            return;
        }
        let ty = match clicks {
            2 => SelectionType::Semantic,
            n if n >= 3 => SelectionType::Lines,
            _ => SelectionType::Simple,
        };
        let mut selection = Selection::new(ty, point, side);
        if clicks == 2
            && smart
            && let Some(r) = super::smart_select::grid_smart_range(&term, point)
        {
            let ty = if r.exact {
                SelectionType::Simple
            } else {
                SelectionType::Semantic
            };
            selection = Selection::new(ty, r.start, Side::Left);
            selection.update(r.end, Side::Right);
        }
        term.selection = Some(selection);
        drop(term);
        self.selecting = true;
        cx.notify();
    }

    pub fn on_select_update(&mut self, col: usize, row: usize, left: bool, cx: &mut Context<Self>) {
        if !self.selecting {
            return;
        }
        let mut term = self.terminal.term.lock();
        let display_offset = term.grid().display_offset() as i32;
        let point = Point::new(Line(row as i32 - display_offset), Column(col));
        let side = if left { Side::Left } else { Side::Right };
        if let Some(sel) = term.selection.as_mut() {
            sel.update(point, side);
        }
        drop(term);
        cx.notify();
    }

    pub fn select_autoscroll(
        &mut self,
        overshoot: f32,
        col: usize,
        left: bool,
        cx: &mut Context<Self>,
    ) {
        if !self.selecting || overshoot == 0. {
            self.drag_scroll = None;
            return;
        }
        let side = if left { Side::Left } else { Side::Right };
        let was_idle = self.drag_scroll.is_none();
        self.drag_scroll = Some(DragScroll {
            overshoot,
            col,
            side,
        });
        if !was_idle {
            return;
        }
        self.drag_scroll_epoch += 1;
        let epoch = self.drag_scroll_epoch;
        self.drag_scroll_tick(epoch, cx);
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(50))
                    .await;
                if !matches!(
                    this.update(cx, |view, cx| view.drag_scroll_tick(epoch, cx)),
                    Ok(true)
                ) {
                    break;
                }
            }
        })
        .detach();
    }

    fn drag_scroll_tick(&mut self, epoch: u64, cx: &mut Context<Self>) -> bool {
        if epoch != self.drag_scroll_epoch {
            return false;
        }
        if !self.selecting {
            self.drag_scroll = None;
        }
        let Some(ds) = self.drag_scroll else {
            return false;
        };
        self.cancel_scroll_anim();
        let mut term = self.terminal.term.lock();
        let before = term.grid().display_offset();
        term.scroll_display(Scroll::Delta(drag_scroll_step(ds.overshoot)));
        let offset = term.grid().display_offset();
        let row = if ds.overshoot > 0. {
            0
        } else {
            term.screen_lines().saturating_sub(1)
        };
        let point = Point::new(Line(row as i32 - offset as i32), Column(ds.col));
        if let Some(sel) = term.selection.as_mut() {
            sel.update(point, ds.side);
        }
        drop(term);
        if offset != before {
            self.scroll_frac = 0.;
            cx.notify();
        }
        true
    }

    pub fn on_select_end(&mut self, cx: &mut Context<Self>) {
        let copy = select_end_copy(
            cx.global::<Config>().copy_on_select,
            self.selecting,
            self.editor_select_gesture,
        );
        self.selecting = false;
        self.editor_selecting = false;
        self.editor_select_gesture = false;
        self.editor_drag_word = None;
        self.drag_scroll = None;
        match copy {
            SelectEndCopy::None => {}
            SelectEndCopy::Grid => self.copy_selection(false, cx),
            SelectEndCopy::Editor => {
                if let Some(text) = self.cmd.selected_text() {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                }
            }
        }
    }

    fn on_scroll(&mut self, ev: &ScrollWheelEvent, window: &mut Window, cx: &mut Context<Self>) {
        let gesturing = self.track_scroll_gesture(ev.touch_phase);
        // One modifier turns the wheel into a zoom, the way it does in a
        // browser. Which one is the user's to say, because the default is the
        // platform modifier and on macOS that is a key half the world is
        // already holding for something else (#668).
        let wants_zoom = zoom_wheel(cx.global::<Config>().mouse_zoom_modifier, &ev.modifiers);
        // A trackpad gesture answers "scroll or zoom?" once, on its first
        // event, and keeps that answer until the stream dies — momentum tail
        // included. The tail is why: those events are the system's, not the
        // hand's, yet each one is stamped with whatever modifiers happen to be
        // down as it is delivered. Reaching for ⌘ during a flick's coast —
        // ⌘-Tab, ⌘-C, anything — would otherwise turn hundreds of coasting
        // lines into zoom steps and leave the font at its minimum, from a
        // gesture that was never a zoom (#912).
        // The answer is latched per gesture, not per stream: fingers going
        // back down ask it again. Carrying it over would be the same bug
        // wearing the other coat — one ⌘-zoom, and every later flick zooms
        // with nothing held at all, because `Started` keeps the gesture live
        // and would find the old answer still sitting there.
        if !gesturing || matches!(ev.touch_phase, gpui::TouchPhase::Started) {
            self.gesture_zoom = None;
            // Leftover travel belongs to the gesture that earned it; a new one
            // must not start already part-way to a step.
            self.zoom_debt = 0.;
        }
        let zoom = if gesturing {
            *self.gesture_zoom.get_or_insert(wants_zoom)
        } else {
            wants_zoom
        };
        if zoom {
            self.zoom_scroll(ev, gesturing, window, cx);
            return;
        }
        let mult = cx.global::<Config>().mouse_scroll_multiplier;
        let raw = match ev.delta {
            ScrollDelta::Lines(p) => p.y,
            ScrollDelta::Pixels(p) => p.y.as_f32() / self.line_height.as_f32(),
        };
        let delta = raw * mult;

        let quantized = !ev.modifiers.shift && {
            let mode = *self.terminal.term.lock().mode();
            mode.intersects(TermMode::MOUSE_MODE)
                || mode.contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL)
        };
        if quantized {
            // Whole lines are what the application gets told about, so this path
            // cannot be spread over frames.
            self.cancel_scroll_anim();
            let total = self.scroll_debt + delta;
            let lines = total.trunc() as i32;
            self.scroll_debt = total - lines as f32;
            if lines != 0 {
                let at = self
                    .cell_geom
                    .map(|geom| geom.pos_to_cell(ev.position))
                    .map(|(col, row, _)| (col, row));
                self.scroll(lines, at, &ev.modifiers, cx);
            }
            return;
        }

        if self.should_animate_scroll(delta, gesturing, cx) {
            self.queue_scroll_anim(delta, window, cx);
        } else {
            self.cancel_scroll_anim();
            self.smooth_scroll(delta, cx);
        }
    }

    /// Resize the terminal font by whole steps under the platform modifier.
    ///
    /// The event never reaches the buffer, and never reaches the program
    /// running in it either: zooming is chrome, and showing a pane to someone
    /// standing behind you has to work the same whether or not what is running
    /// asked for the wheel. Steps go out as the same actions the keyboard and
    /// the View menu send, so the min/max clamp and the saved setting live in
    /// one place — [`Tty7App::change_font_size`](crate::ui::app::Tty7App).
    fn zoom_scroll(
        &mut self,
        ev: &ScrollWheelEvent,
        gesturing: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Whatever the scrollback still had in flight is dropped: it was
        // travelling in lines of a font that is about to change size.
        self.cancel_scroll_anim();
        let lines = match ev.delta {
            ScrollDelta::Lines(p) => p.y,
            ScrollDelta::Pixels(p) => p.y.as_f32() / self.line_height.as_f32(),
        };
        let (steps, debt) = zoom_scroll_steps(lines, self.zoom_debt, gesturing);
        self.zoom_debt = debt;
        for _ in 0..steps.unsigned_abs() {
            if steps > 0 {
                window.dispatch_action(Box::new(IncreaseFontSize), cx);
            } else {
                window.dispatch_action(Box::new(DecreaseFontSize), cx);
            }
        }
    }

    /// Track whether the pointing device is mid-gesture, which is what tells a
    /// trackpad apart from a wheel.
    ///
    /// Not the delta *type*: macOS reports a wheel mouse as pixels too — one
    /// notch arrives as a single ~100px event — so `Pixels` says nothing about
    /// the device. Phase does: only devices that can gesture ever report
    /// `Started`/`Ended`, and a wheel is `Moved` forever, on every platform.
    ///
    /// The gesture is held open on a timer rather than closed on `Ended`,
    /// because lifting the fingers is not the end of the stream — the momentum
    /// tail keeps delivering `Moved` events, larger than the gesture itself,
    /// and animating those would put a second layer of smoothing on scrolling
    /// the system is already smoothing.
    fn track_scroll_gesture(&mut self, phase: gpui::TouchPhase) -> bool {
        let now = std::time::Instant::now();
        let live = matches!(phase, gpui::TouchPhase::Started)
            || self.gesture_until.is_some_and(|until| now < until);
        self.gesture_until = live.then(|| now + SCROLL_GESTURE_IDLE);
        live
    }

    fn should_animate_scroll(&self, delta: f32, gesturing: bool, cx: &App) -> bool {
        if gesturing || !cx.global::<Config>().smooth_scroll {
            return false;
        }
        // Anything already in flight keeps accumulating, or a slow notch
        // arriving mid-animation would fight the frames still to come.
        self.scroll_anim.is_some() || delta.abs() >= SCROLL_ANIM_MIN_JUMP
    }

    /// Add `delta` to the in-flight animation, starting the frame loop if it is
    /// idle. Successive notches accumulate rather than restart, so spinning the
    /// wheel fast still lands exactly where the notches asked for.
    fn queue_scroll_anim(&mut self, delta: f32, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(anim) = self.scroll_anim.as_mut() {
            anim.remaining += delta;
            return;
        }
        self.scroll_anim = Some(ScrollAnim {
            remaining: delta,
            last: std::time::Instant::now(),
        });
        self.scroll_anim_epoch += 1;
        let epoch = self.scroll_anim_epoch;
        schedule_scroll_anim_frame(cx.weak_entity(), epoch, window);
        // Ask for a frame right away: the callback chain's first step then
        // fires on the next display refresh even on a backend that only draws
        // when the window is dirty, and the callback keeps it dirty from then
        // on. Without this, a wheel notch queued on an idle, unfocused pane
        // could sit dormant instead of spreading over frames.
        cx.notify();
    }

    /// Drop whatever is left to travel. Every other way the display offset moves
    /// — jumping to a prompt, dragging a selection past the edge, the keyboard
    /// and mouse-reporting paths — has to come through here first, or the
    /// animation would keep walking away from wherever it put us.
    fn cancel_scroll_anim(&mut self) {
        if self.scroll_anim.take().is_some() {
            self.scroll_anim_epoch += 1;
        }
    }

    /// Advance the in-flight animation by the ground it covered since the
    /// previous frame. Runs at frame time — right before the next frame is
    /// drawn — so every presented frame shows exactly one decay step and no
    /// step is ever skipped or doubled against the monitor's cadence. Returns
    /// whether the animation is still going.
    fn scroll_anim_frame(&mut self, epoch: u64, cx: &mut Context<Self>) -> bool {
        if epoch != self.scroll_anim_epoch {
            return false;
        }
        let Some(anim) = self.scroll_anim.as_mut() else {
            return false;
        };
        let now = std::time::Instant::now();
        let dt = now.duration_since(anim.last);
        anim.last = now;
        let (step, last) = scroll_anim_step(anim.remaining, dt);
        anim.remaining -= step;
        if last {
            self.scroll_anim = None;
        }
        // Hitting the top or the bottom of the scrollback consumes nothing; the
        // remaining distance has nowhere to go, so stop instead of decaying it
        // against the clamp for another 100ms.
        let moved = self.smooth_scroll(step, cx);
        if !moved {
            self.cancel_scroll_anim();
            return false;
        }
        !last
    }

    /// Apply `delta` lines right now. Returns whether anything actually moved.
    fn smooth_scroll(&mut self, delta: f32, cx: &mut Context<Self>) -> bool {
        let mut term = self.terminal.term.lock();
        let offset = term.grid().display_offset();
        let max = term.grid().history_size();
        let (jump, frac) = smooth_scroll_step(offset, self.scroll_frac, delta, max);
        if jump != 0 {
            term.scroll_display(Scroll::Delta(jump));
        }
        drop(term);
        if jump != 0 || frac != self.scroll_frac {
            self.scroll_frac = frac;
            cx.notify();
            return true;
        }
        false
    }

    /// Settle up with the scrollback bar for this frame: move the viewport
    /// where a drag asked for, then tell the bar where the grid ended up.
    ///
    /// Both halves belong here rather than in the handle, so the bar — which
    /// runs from a mouse handler, with no pane to call into — never reaches
    /// into the terminal behind the pane's back.
    fn sync_scrollbar(&mut self) {
        if let Some(target) = self.scroll_handle.take_pending() {
            // Whatever the wheel had in flight was heading somewhere else.
            self.cancel_scroll_anim();
            let mut term = self.terminal.term.lock();
            let delta = target as i32 - term.grid().display_offset() as i32;
            if delta != 0 {
                term.scroll_display(Scroll::Delta(delta));
            }
            drop(term);
            // A sub-line remainder left over from a smooth wheel scroll would
            // paint the grid shifted off the row the thumb just picked.
            self.scroll_frac = 0.;
        }
        // Not worth a wait: the scrollbar is a picture of where the grid is,
        // and a frame that cannot have the lock keeps the picture it drew last
        // time rather than parking the whole window to refresh a thumb.
        let Some(term) = self.terminal.term.try_lock_unfair() else {
            return;
        };
        let grid = GridScroll {
            history: term.grid().history_size(),
            display_offset: term.grid().display_offset(),
            screen_lines: term.screen_lines(),
            line_height: self.line_height.as_f32(),
        };
        drop(term);
        self.scroll_handle.sync(grid);
    }

    /// Re-read the two things the frame itself declares — the terminal mode its
    /// keymap context is built from, and whether there is a selection to draw.
    ///
    /// One `try_lock` at the top of the frame, not one per reader: every
    /// caller inside `render` would otherwise take the lock separately, and
    /// each of those is another chance to sit behind the pane's reader with the
    /// whole window's frame in hand. Failing to get it leaves the previous
    /// frame's answers in place, which is the same bargain the grid makes in
    /// [`TerminalElement::build_grid`].
    fn sync_frame_facts(&mut self) {
        let Some(term) = self.terminal.term.try_lock_unfair() else {
            return;
        };
        self.frame_alt_screen = term.mode().contains(TermMode::ALT_SCREEN);
        self.frame_has_selection = term.selection.is_some();
    }

    /// The scrollback bar, laid down the right edge of the grid.
    ///
    /// The track is inset to the rows themselves — [`GRID_PAD_Y`] is padding
    /// the grid never scrolls through, and counting it would leave the thumb
    /// short of the ends by that much.
    fn render_scrollbar(&self) -> impl IntoElement + use<> {
        div()
            .absolute()
            .top(px(GRID_PAD_Y))
            .left_0()
            .right_0()
            .h(self.line_height * self.terminal.size().rows as f32)
            // No `scrollbar_show` override: the bar takes `cx.theme()`'s, which
            // `apply_theme` pins to `Scrolling` for every list in the app. A
            // pane disagreeing with the sidebar about when a scrollbar is worth
            // showing would be the odd one out.
            .child(Scrollbar::vertical(&self.scroll_handle).id("terminal-scrollbar"))
    }

    fn grid_line(
        term: &alacritty_terminal::Term<crate::terminal::remote::EventProxy>,
        row: usize,
    ) -> Option<Line> {
        let line = Line(row as i32 - term.grid().display_offset() as i32);
        (line >= term.topmost_line() && line <= term.bottommost_line()).then_some(line)
    }

    pub fn open_link_at(
        &mut self,
        col: usize,
        row: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !cx.global::<Config>().link_url {
            return false;
        }
        let include_loopback = self.can_forward_loopback(cx);
        match self.resolve_link_at(col, row, true, include_loopback, cx) {
            LinkAt::Found(LinkTarget::Url(url), ..) => self.open_url(&url, window, cx),
            LinkAt::Found(
                LinkTarget::File {
                    path,
                    line,
                    column,
                    is_dir,
                },
                ..,
            ) => self.open_file_link(path, line, column, is_dir, window, cx),
            LinkAt::Unresolved { candidate, pending } => {
                if !pending && self.hunt_link(&candidate, window, cx) {
                    return true;
                }
                return self.report_unresolved_link(&candidate, pending, window, cx);
            }
            LinkAt::None => return false,
        }
        true
    }

    /// Latches the file link under a right mouse-down for the context menu.
    ///
    /// Resolving here rather than in the menu builder is what lets the menu
    /// name a real file: the builder runs a turn later, with no event and no
    /// pointer, and asking the grid then would be asking about wherever the
    /// mouse has since gone.
    pub fn record_menu_link(&mut self, col: usize, row: usize, cx: &mut Context<Self>) {
        // The same switch that decides whether a path underlines and whether a
        // click follows one. Without this the menu would go on offering to
        // open files in a pane where link detection is turned off.
        if !cx.global::<Config>().link_url {
            self.menu_link = None;
            return;
        }
        let include_loopback = self.can_forward_loopback(cx);
        self.menu_link = match self.resolve_link_at(col, row, true, include_loopback, cx) {
            LinkAt::Found(target @ LinkTarget::File { .. }, ..) => Some(target),
            _ => None,
        };
    }

    /// Drops a latched link, for a right click the application is taking.
    pub fn forget_menu_link(&mut self) {
        self.menu_link = None;
    }

    /// The path the context menu is about, if it is about one.
    fn menu_link_path(&self) -> Option<&std::path::Path> {
        match self.menu_link.as_ref()? {
            LinkTarget::File { path, .. } => Some(path),
            LinkTarget::Url(_) => None,
        }
    }

    fn open_menu_link(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(LinkTarget::File {
            path,
            line,
            column,
            is_dir,
        }) = self.menu_link.clone()
        else {
            return;
        };
        self.open_file_link(path, line, column, is_dir, window, cx);
    }

    /// "Open with Default App": the file link under the menu, handed to the
    /// OS association whatever `link_file_open` says "Open" does.
    fn open_menu_link_with_default_app(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // The menu only offers this for a local pane; a key binding could
        // still fire it on a remote one, where the path means nothing here.
        if !self.host_id.is_local() {
            return;
        }
        let Some(path) = self.menu_link_path().map(std::path::Path::to_path_buf) else {
            return;
        };
        if let Err(e) = open_file_path(&path) {
            self.warn_file_open_failed(&path, &e, window, cx);
        }
    }

    fn reveal_menu_link(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = self.menu_link_path().map(std::path::Path::to_path_buf) else {
            return;
        };
        if let Err(e) = reveal_file_path(&path) {
            self.warn_file_open_failed(&path, &e, window, cx);
        }
    }

    fn copy_menu_link_path(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.menu_link_path() else {
            return;
        };
        let text = path.to_string_lossy().into_owned();
        cx.write_to_clipboard(ClipboardItem::new_string(text));
    }

    /// Hands a resolved file link to whatever the user wants opening files.
    ///
    /// The built-in editor is the default because it is the one place that can
    /// honour `line` and `column`, and the only one that can open a file that
    /// lives on another machine at all — an external command would be handed a
    /// path that means nothing here.
    fn open_file_link(
        &mut self,
        path: std::path::PathBuf,
        line: Option<u32>,
        column: Option<u32>,
        is_dir: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cfg = cx.global::<Config>();
        let mode = cfg.file_open_mode();
        let command = cfg.link_file_command.clone();
        // A path that was just resolved on another machine means nothing to a
        // local opener: `open` and a user's `code --goto` would both be handed
        // a path this filesystem never had, throwing away the one thing that
        // made the link right and silently showing this machine's copy when
        // one happens to exist. The editor is the only one that can reach the
        // file, so it takes the click whatever the setting says.
        let mode = match self.host_id.is_local() {
            true => mode,
            false => LinkFileOpen::Internal,
        };
        // Both external arms have to answer for a failed spawn (#542): a
        // misspelled `link_file_command` or a missing opener used to hit only
        // the log, and the link read as dead — while the path was only ever
        // underlined because it verifiably exists. The built-in editor has
        // its own error path downstream of OpenFileRequested.
        let outcome = match (mode, command) {
            (LinkFileOpen::Command, Some(template)) => {
                run_file_command(&template, &path, line, column)
            }
            (LinkFileOpen::System, _) => open_file_path(&path),
            // Told to run a command, with no command left to run: falling back
            // to the built-in editor beats the click doing nothing.
            (LinkFileOpen::Internal | LinkFileOpen::Command, _) => {
                cx.emit(OpenFileRequested {
                    path,
                    line,
                    column,
                    is_dir,
                });
                return;
            }
        };
        if let Err(e) = outcome {
            self.warn_file_open_failed(&path, &e, window, cx);
        }
    }

    /// Goes looking for a relative path none of the pane's roots hold, and
    /// opens it once found - see [`super::link_hunt`]. Returns whether a hunt
    /// was started; when it comes back empty it reports the miss itself.
    fn hunt_link(
        &mut self,
        candidate: &super::search::FileCandidate,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let roots = self.link_roots(cx);
        let repo_root = match (&self.link_repo_root, roots.cwd()) {
            (Some((asked_for, root)), Some(cwd)) if asked_for == cwd => root.clone(),
            _ => None,
        };
        let style = roots.style;
        let Some(hunt) = super::link_hunt::LinkHunt::new(candidate, &roots, repo_root) else {
            return false;
        };
        let Some(host) = self.host(cx) else {
            return false;
        };
        let host_id = self.host_id;
        let candidate = candidate.clone();
        crate::ui::host_ops::HostOps::run_in(
            host,
            window,
            cx,
            move |h| hunt.run(&mut super::link_hunt::HostHuntFs { host: h, style }),
            move |view, found, window, cx| {
                // The pane may have been pointed at another host while the hunt
                // ran; a path found on the old one means nothing on the new.
                if view.host_id != host_id {
                    return;
                }
                let Some(found) = found else {
                    view.report_unresolved_link(&candidate, false, window, cx);
                    return;
                };
                view.learn_link_root(found.base);
                view.recompute_link_hover(cx);
                view.open_file_link(
                    found.path,
                    candidate.line,
                    candidate.column,
                    found.is_dir,
                    window,
                    cx,
                );
            },
        );
        true
    }

    /// Keeps `base` as a root for this pane's relative paths, newest first.
    fn learn_link_root(&mut self, base: std::path::PathBuf) {
        const MAX_LEARNED_ROOTS: usize = 4;
        let (host, roots) = &mut self.link_learned_roots;
        if *host != self.host_id {
            *host = self.host_id;
            roots.clear();
        }
        roots.retain(|root| *root != base);
        roots.insert(0, base);
        roots.truncate(MAX_LEARNED_ROOTS);
    }

    /// Says why a path-shaped token did not open anything.
    ///
    /// Silence here is what makes the whole feature feel broken: a relative
    /// path measured from somewhere other than this pane's directory looks
    /// exactly like one that works, right up until the click does nothing.
    /// Returns whether the click was spoken for.
    fn report_unresolved_link(
        &mut self,
        candidate: &super::search::FileCandidate,
        pending: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let roots = self.link_roots(cx);
        // A word that is not written like a path was never a link, and saying
        // so on every modifier-click over ordinary output would be noise.
        if !candidate.looks_like_a_path(roots.style) {
            return false;
        }
        // The host has not answered yet. The underline is the promise that it
        // has; before then, accusing it of losing the file would be a guess.
        if pending {
            return false;
        }
        // An absolute or `~`-rooted path was never measured from anywhere, so
        // naming a directory it was "looked for under" would send the user to
        // somewhere nothing was ever asked about.
        let rooted = candidate.is_rooted(roots.style);
        let root = match rooted {
            true => None,
            false => roots.dirs.into_iter().next(),
        };
        let message = match root {
            Some(root) => t_fmt(
                L10nKey::LinkFileNotUnder,
                &[
                    ("path", &candidate.path),
                    ("dir", &root.display().to_string()),
                ],
            ),
            None if rooted => t_fmt(L10nKey::LinkFileMissing, &[("path", &candidate.path)]),
            None => t_fmt(L10nKey::LinkFileNoDirectory, &[("path", &candidate.path)]),
        };
        window.push_notification(message, cx);
        true
    }

    fn open_url(&self, url: &str, window: &mut Window, cx: &mut Context<Self>) {
        match self.forwarded_loopback_url(url, cx) {
            LoopbackOpen::Forwarded(url) => cx.open_url(&url),
            LoopbackOpen::NotLoopback => cx.open_url(url),
            LoopbackOpen::ForwardFailed(reason) => {
                window.push_notification(reason, cx);
            }
        }
    }

    fn forwarded_loopback_url(&self, url: &str, cx: &mut Context<Self>) -> LoopbackOpen {
        let plan = self.loopback_plan(cx);
        if matches!(plan, LoopbackPlan::Direct) {
            return LoopbackOpen::NotLoopback;
        }
        let Some(loopback) = super::loopback::parse_loopback_url(url) else {
            return LoopbackOpen::NotLoopback;
        };
        if matches!(plan, LoopbackPlan::NoForwardNeeded) {
            return LoopbackOpen::NotLoopback;
        }

        let forwarded = match &plan {
            LoopbackPlan::ForwardOnPane(_) | LoopbackPlan::ForwardOnWorkspace(_) => self
                .forward_route()
                .ensure_loopback(loopback.forward_host(), loopback.port),
            LoopbackPlan::Direct | LoopbackPlan::NoForwardNeeded => unreachable!("handled above"),
        };
        match forwarded {
            Ok(forward) => LoopbackOpen::Forwarded(loopback.forwarded_url(forward.local_port)),
            Err(e) => {
                log::warn!("failed to forward loopback URL {url}: {e}");
                LoopbackOpen::ForwardFailed(t_fmt(
                    L10nKey::LoopbackForwardFailed,
                    &[
                        ("port", &loopback.port.to_string()),
                        ("error", &e.to_string()),
                    ],
                ))
            }
        }
    }

    /// How forward requests about this pane reach the daemon that owns them —
    /// through the workspace when there is one, and by pane id when there is
    /// not. The Ports list and the port watcher build the same thing.
    pub(crate) fn forward_route(&self) -> crate::ui::app::ForwardRoute {
        crate::ui::app::ForwardRoute::new(self.pane_id, self.workspace.clone())
    }

    fn loopback_plan(&self, cx: &gpui::App) -> LoopbackPlan {
        loopback_plan(
            cx.global::<Config>().ssh_loopback_forward,
            self.workspace.as_ref(),
            self.terminal.remote_context().map(|r| r.kind),
            self.pane_id,
        )
    }

    fn can_forward_loopback(&self, cx: &gpui::App) -> bool {
        !matches!(self.loopback_plan(cx), LoopbackPlan::Direct)
    }

    /// How a loopback port this pane is serving can be reached from here.
    ///
    /// The Ports list asks this about every listener it found, and it is a
    /// different question from "is this pane local": a remote pane's :3000 is
    /// perfectly reachable once a forward exists, and building that forward is
    /// something this app already knows how to do. Answering only "local or
    /// not" is what left the list showing a port it refused to open.
    pub(crate) fn port_route(&self, cx: &gpui::App) -> PortRoute {
        port_route_of(&self.loopback_plan(cx), self.host_id().is_local())
    }

    pub fn hover_link_at(
        &mut self,
        col: usize,
        row: usize,
        armed: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        // A mouse crossing a pane lands on the same cell many times over.
        // Nothing about the answer depends on where inside the cell the
        // pointer is, so the work is worth doing once.
        if self.last_hover_cell == Some((col, row)) && self.link_modifier_down == armed {
            return self.hovered_link.is_some();
        }
        self.last_hover_cell = Some((col, row));
        self.link_modifier_down = armed;
        if !cx.global::<Config>().link_url {
            self.clear_hovered_link(cx);
            return false;
        }
        // A full-screen application drew what is on the grid and is watching
        // the mouse itself, so pointing things out inside it is tty7 drawing
        // on somebody else's window. Holding the modifier says the user wants
        // tty7's reading of the screen anyway, and then it is theirs to have.
        if !armed && self.on_alt_screen() {
            if self.hovered_link.take().is_some() {
                cx.notify();
            }
            return false;
        }
        // Most of a screen is blanks, and reading one cell costs a fraction
        // of lifting a whole soft-wrapped logical line out of the grid.
        if self.cell_is_blank(col, row) {
            if self.hovered_link.take().is_some() {
                cx.notify();
            }
            return false;
        }
        let include_loopback = self.can_forward_loopback(cx);
        let next = self.link_span_at(col, row, armed, include_loopback, cx);
        if next != self.hovered_link {
            self.hovered_link = next;
            cx.notify();
        }
        self.hovered_link.is_some()
    }

    /// Whether the cell under the pointer holds anything a link could be made
    /// of.
    fn cell_is_blank(&self, col: usize, row: usize) -> bool {
        use alacritty_terminal::term::cell::Flags;

        let term = self.terminal.term.lock();
        let Some(line) = Self::grid_line(&term, row) else {
            return true;
        };
        if col >= term.columns() {
            return true;
        }
        let cell = &term.grid()[line][Column(col)];
        // The second column of a wide glyph is written as a space, and the
        // logical line hands a click there back to the character that owns it.
        // Reading it as empty would drop the underline on every other column
        // of a path spelled in CJK or emoji.
        if cell.flags.intersects(
            Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER | Flags::WIDE_CHAR,
        ) {
            return false;
        }
        cell.c.is_whitespace()
    }

    pub fn refresh_link_hover(&mut self, armed: bool, cx: &mut Context<Self>) -> bool {
        let Some((col, row)) = self.last_hover_cell else {
            self.link_modifier_down = armed;
            return false;
        };
        self.hover_link_at(col, row, armed, cx)
    }

    /// Runs the hover again from scratch, for when the answer may have
    /// changed under a mouse that never moved: a probe landing, a repository
    /// root arriving.
    fn recompute_link_hover(&mut self, cx: &mut Context<Self>) -> bool {
        let Some((col, row)) = self.last_hover_cell.take() else {
            return false;
        };
        self.hover_link_at(col, row, self.link_modifier_down, cx)
    }

    pub fn link_modifier_down(&self) -> bool {
        self.link_modifier_down
    }

    pub fn clear_hovered_link(&mut self, cx: &mut Context<Self>) {
        self.last_hover_cell = None;
        if self.hovered_link.take().is_some() {
            cx.notify();
        }
    }

    fn link_span_at(
        &mut self,
        col: usize,
        row: usize,
        armed: bool,
        include_loopback: bool,
        cx: &mut Context<Self>,
    ) -> Option<HoveredLink> {
        match self.resolve_link_at(col, row, true, include_loopback, cx) {
            LinkAt::Found(_, runs) => Some(HoveredLink { runs, armed }),
            LinkAt::Unresolved { .. } | LinkAt::None => None,
        }
    }

    fn resolve_link_at(
        &mut self,
        col: usize,
        row: usize,
        include_files: bool,
        include_loopback: bool,
        cx: &mut Context<Self>,
    ) -> LinkAt {
        let Some(line) = self.link_line_at(col, row) else {
            return LinkAt::None;
        };
        let (text, points, click_idx) = match line {
            GridLink::Hyperlink(uri, runs) => {
                return LinkAt::Found(LinkTarget::Url(uri), runs);
            }
            GridLink::Text(text, points, click_idx) => (text, points, click_idx),
        };

        // A pane whose paths belong to neither its host nor this machine —
        // an `ssh` typed into a local shell — has nothing that can answer for
        // them. It used to fall through to the local filesystem, so an
        // absolute path that happened to exist on both ends opened *this*
        // machine's copy without a word.
        let files = include_files && self.cwd_is_on_host();
        let roots = match files {
            true => self.link_roots(cx),
            false => super::search::LinkRoots::default(),
        };
        let local = self.host_id.is_local();
        // Before the first probe, not after: `retarget` empties the cache when
        // the host has changed, and doing that between recording a wanted path
        // and draining it would throw the question away unasked.
        self.link_probes.retarget(self.host_id);
        let probes = &mut self.link_probes;
        let mut pending = false;
        let mut probe = |path: &std::path::Path, require_file: bool| {
            let answer = match local {
                true => super::search::local_probe(path, require_file),
                false => probes.probe(path, require_file),
            };
            pending |= matches!(answer, super::search::Probe::Unknown);
            answer
        };
        let (link, candidates) =
            super::search::link_at_with_candidates(&text, click_idx, &roots, files, &mut probe);
        // `probe` holds the cache borrow; nothing below touches it, so the
        // borrow ends here and `self` is whole again for the flush.
        self.flush_link_probes(cx);

        let link = link.or_else(|| {
            include_loopback.then(|| {
                super::loopback::loopback_url_span_at(&text, click_idx).map(|(start, end, url)| {
                    super::search::LinkMatch {
                        start,
                        end,
                        target: LinkTarget::Url(url),
                    }
                })
            })?
        });
        match link {
            Some(link) => {
                let term = self.terminal.term.lock();
                let runs = super::smart_select::row_runs(&term, &points[link.start..=link.end]);
                LinkAt::Found(link.target, runs)
            }
            // Nothing answered. Hand back what the token *said* so a click can
            // say so out loud instead of looking broken.
            None => match files
                .then(|| super::search::unresolved_candidate(&candidates, roots.style))
                .flatten()
            {
                Some(candidate) => LinkAt::Unresolved { candidate, pending },
                None => LinkAt::None,
            },
        }
    }

    /// The logical line under a cell, or the OSC 8 hyperlink that cell
    /// declares — which wins outright, because the emitter said what it meant.
    fn link_line_at(&self, col: usize, row: usize) -> Option<GridLink> {
        let term = self.terminal.term.lock();
        let line = Self::grid_line(&term, row)?;
        if col >= term.columns() {
            return None;
        }
        let click = Point::new(line, Column(col));

        if let Some(hl) = term.grid()[line][Column(col)].hyperlink() {
            let uri = hl.uri().to_string();
            if let Some((start, end)) = super::smart_select::hyperlink_run(&term, click) {
                let runs = super::smart_select::grid_runs(start, end, term.columns());
                return Some(GridLink::Hyperlink(uri, runs));
            }
        }

        let (text, points, click_idx) = super::smart_select::logical_line_at(&term, click, true)?;
        Some(GridLink::Text(text, points, click_idx))
    }

    /// The directories a relative path in this pane is measured from, best
    /// first: where the work is happening, then the repository around it.
    ///
    /// Cargo, tsc and friends name files from the workspace root while the
    /// shell sits in a member directory, so one root resolves only half of
    /// what a build prints. The pane's own directory stays first, so a name
    /// that exists in both is the near one.
    fn link_roots(&mut self, cx: &mut Context<Self>) -> super::search::LinkRoots {
        let local_home = self.host_id.is_local();
        let style = self.link_path_style();
        let Some(cwd) = self.effective_host_cwd() else {
            return super::search::LinkRoots {
                dirs: Vec::new(),
                local_home,
                style,
            };
        };
        self.request_link_repo_root(&cwd, cx);
        let mut dirs = vec![cwd.clone()];
        if let Some((asked_for, Some(root))) = &self.link_repo_root
            && *asked_for == cwd
            && *root != cwd
        {
            dirs.push(root.clone());
        }
        // Where earlier clicks found this pane's paths measured from: a coding
        // agent keeps printing from the same repository it was working in.
        if self.link_learned_roots.0 == self.host_id {
            for root in &self.link_learned_roots.1 {
                if !dirs.contains(root) {
                    dirs.push(root.clone());
                }
            }
        }
        super::search::LinkRoots {
            dirs,
            local_home,
            style,
        }
    }

    /// Which path dialect this pane's output is written in — see
    /// [`link_path_style`].
    fn link_path_style(&self) -> super::search::PathStyle {
        link_path_style(self.paths_are_local(), self.effective_host_cwd().as_deref())
    }

    fn request_link_repo_root(&mut self, cwd: &std::path::Path, cx: &mut Context<Self>) {
        if self.link_repo_root_pending
            || self
                .link_repo_root
                .as_ref()
                .is_some_and(|(asked_for, _)| asked_for == cwd)
        {
            return;
        }
        // The git-status probe asks this same question about this same
        // directory on its own schedule and files the answer per host, so a
        // hit there costs nothing and saves a round trip. Only a hit: the
        // cache cannot tell "asked, and there is no repository" apart from
        // "never asked", and treating the second as the first would nail a
        // pane to one root forever.
        let cached = cx
            .try_global::<crate::terminal::git_status::GitStatusCache>()
            .and_then(|cache| cache.repo_root_for(self.host_id, cwd))
            .map(std::path::Path::to_path_buf);
        if let Some(root) = cached {
            self.link_repo_root = Some((cwd.to_path_buf(), Some(root)));
            return;
        }
        let Some(host) = self.host(cx) else {
            return;
        };
        self.link_repo_root_pending = true;
        let cwd = cwd.to_path_buf();
        crate::ui::host_ops::HostOps::run(
            host,
            cx,
            {
                let cwd = cwd.clone();
                move |h| h.repo_root(&cwd).ok().flatten()
            },
            move |view, root, cx| {
                view.link_repo_root_pending = false;
                view.link_repo_root = Some((cwd, root));
                view.recompute_link_hover(cx);
            },
        );
    }

    /// Asks the host about every path a lookup could not answer for, in one
    /// call, and re-runs the hover once the replies are in — the mouse may
    /// have been resting on the link the whole time it took.
    fn flush_link_probes(&mut self, cx: &mut Context<Self>) {
        if self.host_id.is_local() {
            return;
        }
        // The host comes first: `take_wanted` moves the paths into the
        // in-flight set on the promise that a call is about to carry them, and
        // a host that has gone away between the hover and here would break
        // that promise permanently — those paths would stay `Unknown` for the
        // life of the pane, which looks exactly like the silent nothing this
        // whole path exists to get rid of.
        let Some(host) = self.host(cx) else {
            return;
        };
        let wanted = self.link_probes.take_wanted();
        if wanted.is_empty() {
            return;
        }
        crate::ui::host_ops::HostOps::run(
            host,
            cx,
            move |h| {
                use super::link_probe::Existence;
                wanted
                    .into_iter()
                    .map(|path| {
                        let existence = match h.stat(&path) {
                            Ok(meta) if meta.is_dir => Existence::Dir,
                            Ok(_) => Existence::File,
                            Err(_) => Existence::Missing,
                        };
                        (path, existence)
                    })
                    .collect::<Vec<_>>()
            },
            |view, answers, cx| {
                if view.link_probes.land(answers) {
                    view.recompute_link_hover(cx);
                }
            },
        );
    }

    fn render_input_bar(&self, focused: bool, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let (crow, ccol) = self.cursor_cell().unwrap_or((0, 0));
        let cx_left = px(GRID_PAD_X) + self.cell_width * (ccol as f32);
        let shift = self.input_scroll_rows();
        let cy_top = px(GRID_PAD_Y) + self.line_height * (crow as f32 - shift as f32);

        if let Some(rs) = &self.reverse_search {
            let label = format!("(reverse-i-search)`{}': ", rs.query());
            let matched = one_line(rs.selected_line(&self.history).unwrap_or_default());
            return div()
                .absolute()
                .left(cx_left)
                .top(cy_top)
                .right_4()
                .h(self.line_height)
                // The row floats over live grid cells; a bare div inserts no
                // hitbox, so a click aimed at it started a selection in the
                // text underneath (#541).
                .occlude()
                .flex()
                .items_center()
                .font_family(self.font.family.clone())
                .text_size(self.font_size)
                .child(
                    div()
                        .whitespace_nowrap()
                        .text_color(cx.theme().muted_foreground)
                        .child(label),
                )
                .child(
                    div()
                        .whitespace_nowrap()
                        .text_color(cx.theme().foreground)
                        .child(matched),
                );
        }

        let chars: Vec<char> = self.cmd.text().chars().collect();
        let len = chars.len();
        let cursor = self.cmd.cursor();
        let marked = self.marked_text.clone();
        let has_marked = !marked.is_empty();
        let selection = self.cmd.selection();

        let theme = cx.theme();
        let fg = theme.foreground;
        let caret_col = theme.caret;
        let muted = theme.muted_foreground;
        let mut sel_bg = theme.selection;
        sel_bg.a = 0.55;
        let cell_w = self.cell_width;
        let lh = self.line_height;
        let caret_h = px((self.font_size.as_f32() * 1.2).min(lh.as_f32()));
        let caret_top = px((lh.as_f32() - caret_h.as_f32()) / 2.0);

        let line: String = chars.iter().collect();
        let mut colors: Vec<gpui::Hsla> = Vec::with_capacity(len);
        for span in highlight::highlight(&line) {
            let c = self.kind_color(span.kind, cx);
            for _ in span.text.chars() {
                colors.push(c);
            }
        }

        // This caret only exists at a prompt, so the prompt's own shape wins.
        let cursor_style = {
            let cfg = cx.global::<Config>();
            cfg.prompt_cursor_style.shape().unwrap_or(cfg.cursor_style)
        };
        let cursor_paint = input_caret_paint(focused, self.cursor_visible, cursor_style);
        let cursor_on = cursor_paint.is_some();
        let block_cursor = cursor_paint == Some(InputCaretPaint::Block);
        // A block caret is drawn as reverse video on the cell it covers, not as
        // a translucent tint over it — the way every other terminal draws one,
        // and the only way the caret keeps the contrast the theme gave it.
        let caret_ink = crate::ui::presets::caret_ink(caret_col, theme.background, fg);
        let caret_bar = move || {
            let base = div().absolute().left_0();
            match cursor_paint.expect("caret is only rendered when it has a paint style") {
                // An inactive terminal keeps a steady hollow block, independent
                // of the configured focused-caret shape and current blink phase.
                InputCaretPaint::Outline => base
                    .top(px(0.))
                    .w_full()
                    .h(lh)
                    .border_1()
                    .border_color(caret_col),
                InputCaretPaint::Block => base.top(px(0.)).w_full().h(lh).bg(caret_col),
                InputCaretPaint::Bar => base.top(caret_top).w(px(1.5)).h(caret_h).bg(caret_col),
                InputCaretPaint::Underline => {
                    let uh = px(2.);
                    base.top(lh - uh).w_full().h(uh).bg(caret_col)
                }
            }
        };
        let cell = |color: gpui::Hsla,
                    text: String,
                    width: usize,
                    selected: bool,
                    caret: bool,
                    underline: bool| {
            let inverted = caret && block_cursor;
            let w = cell_w * (width as f32);
            let mut d = div()
                .relative()
                .flex_none()
                .w(w)
                .h(lh)
                .flex()
                .items_center()
                .text_color(if inverted { caret_ink } else { color });
            if inverted {
                d = d.bg(caret_col);
            } else if selected {
                d = d.bg(sel_bg);
            }
            if underline {
                d = d.border_b_1().border_color(fg);
            }
            d = d.child(text);
            if caret && !inverted {
                d = d.child(caret_bar());
            }
            d.into_any_element()
        };

        let blank = move |w: gpui::Pixels| div().flex_none().w(w).h(lh);

        // The prompt's row, then the input's. Starting below the prompt leaves
        // that row empty — the prompt shows through it — and the input begins
        // at column 0 of the next.
        let cols = self.terminal.term.lock().columns().max(1);
        let (start_row, start_col) = input_start(ccol, cols);
        let mut lines: Vec<Vec<gpui::AnyElement>> = (0..start_row).map(|_| Vec::new()).collect();
        lines.push(vec![blank(cell_w * (start_col as f32)).into_any_element()]);

        let is_multiline = chars.contains(&'\n');

        let marked_cells = input_cells(&marked.chars().collect::<Vec<char>>());
        for c in input_cells(&chars) {
            // The caret sits on the base of a cell, so an IME's in-flight text
            // opens wherever the caret is drawn — anywhere inside the cell, not
            // only on its first character.
            if has_marked && (c.start..c.end).contains(&cursor) {
                for mc in &marked_cells {
                    lines.last_mut().unwrap().push(cell(
                        fg,
                        mc.text.clone(),
                        mc.width,
                        false,
                        false,
                        true,
                    ));
                }
            }
            let i = c.start;
            if chars[i] == '\n' {
                if selection.is_none() && !has_marked && cursor_on && cursor == i {
                    lines.last_mut().unwrap().push(
                        blank(cell_w)
                            .relative()
                            .child(caret_bar())
                            .into_any_element(),
                    );
                } else if selection.is_some_and(|(s, e)| i >= s && i < e) {
                    lines
                        .last_mut()
                        .unwrap()
                        .push(blank(cell_w).bg(sel_bg).into_any_element());
                }
                lines.push(Vec::new());
                continue;
            }
            // A cell is one glyph, so it tints as a unit: a selection that
            // covers any character in it — the base or a mark riding on it —
            // covers the whole thing.
            let selected = selection.is_some_and(|(s, e)| s < c.end && c.start < e);
            let caret = selection.is_none()
                && !has_marked
                && cursor_on
                && (c.start..c.end).contains(&cursor);
            lines
                .last_mut()
                .unwrap()
                .push(cell(colors[i], c.text, c.width, selected, caret, false));
        }

        let ghost: Option<String> = if selection.is_none() && !has_marked && !is_multiline {
            self.ghost_suggestion()
                .map(|full| full.chars().skip(len).collect::<String>())
                .filter(|r| !r.is_empty())
        } else {
            None
        };

        if cursor == len {
            let last = lines.last_mut().unwrap();
            if has_marked {
                for mc in &marked_cells {
                    last.push(cell(fg, mc.text.clone(), mc.width, false, false, true));
                }
            } else if ghost.is_none() {
                let mut tail = blank(cell_w).relative();
                if selection.is_none() && cursor_on {
                    tail = tail.child(caret_bar());
                }
                last.push(tail.into_any_element());
            }
        }

        if let Some(rem) = ghost {
            let last = lines.last_mut().unwrap();
            let flat: Vec<char> = rem.chars().map(one_line_char).collect();
            for (gi, gc) in input_cells(&flat).into_iter().enumerate() {
                let caret = gi == 0 && cursor == len && cursor_on;
                last.push(cell(muted, gc.text, gc.width, false, caret, false));
            }
        }

        let rows = lines.into_iter().map(move |cells| {
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .w_full()
                .min_h(lh)
                .children(cells)
        });

        div()
            .absolute()
            .left(px(GRID_PAD_X))
            .top(cy_top)
            .right_4()
            .min_h(lh)
            .flex()
            .flex_col()
            .font_family(self.font.family.clone())
            .text_size(self.font_size)
            .line_height(lh)
            .text_color(fg)
            .children(rows)
    }

    fn render_completion_menu(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let s = self.completion.as_ref()?;
        let items: Vec<&completion::Candidate> = s.filtered.iter().map(|&i| &s.all[i]).collect();
        if items.is_empty() {
            return None;
        }
        let (srow, scol) = self.cursor_cell()?;

        const MAX_ROWS: usize = 10;
        let (total_rows, total_cols) = {
            let term = self.terminal.term.lock();
            (term.screen_lines(), term.columns())
        };
        // Anchored to where the input starts, which is a row below the prompt
        // when the prompt left it too little room.
        let (start_row, scol) = input_start(scol, total_cols.max(1));
        let srow = (srow + start_row).saturating_sub(self.input_scroll_rows());
        // How wide the menu ends up, decided before the rows so their
        // descriptions can be elided against it. A menu wider than the pane
        // has its right-hand column clipped by the pane, and the clip takes
        // the ellipsis with it — which is exactly the mid-word cut the
        // ellipsis exists to prevent. The history menu below already caps
        // itself to the grid this way.
        let grid_w = self.cell_width * (total_cols as f32);
        let menu_w = px(COMPLETION_MENU_MAX_W).min(grid_w);
        let (place_above, visible, first) = menu_layout(
            total_rows,
            srow,
            items.len(),
            s.index.unwrap_or(0),
            MAX_ROWS,
        );
        let hidden_above = first;
        let hidden_below = items.len() - first - visible;

        let theme = cx.theme();
        let lh = self.line_height;
        let cell = self.cell_width.as_f32();
        let row = |i: usize| {
            let cand = items[i];
            let selected = s.index == Some(i);
            let icon_color = if selected {
                theme.foreground
            } else {
                theme.muted_foreground
            };
            let icon = completion_row_icon(cand.icon.as_deref(), cand.kind, icon_color);
            let label = if cand.is_dir() && !cand.text.ends_with('/') {
                format!("{}/", cand.text)
            } else {
                cand.text.clone()
            };
            let budget = description_budget(cell, label.chars().count(), menu_w.as_f32());
            div()
                .h(lh)
                .flex()
                .items_center()
                .gap_1p5()
                .px_2()
                .whitespace_nowrap()
                .when(selected, |d| {
                    d.bg(theme.list_active).text_color(theme.foreground)
                })
                .child(icon)
                .child(div().flex_shrink_0().child(label))
                .when_some(cand.description.clone(), |d, desc| {
                    d.child(
                        div()
                            .ml_2()
                            .text_color(theme.muted_foreground)
                            .child(elide(&desc, budget)),
                    )
                })
                .into_any_element()
        };
        let rows: Vec<gpui::AnyElement> = (first..first + visible).map(row).collect();

        let footer = |n: usize, label: String| {
            (n > 0).then(|| {
                div()
                    .h(lh)
                    .flex()
                    .items_center()
                    .px_2()
                    .text_color(theme.muted_foreground)
                    .child(label)
                    .into_any_element()
            })
        };
        let footer_lines = (hidden_above > 0) as usize + (hidden_below > 0) as usize;
        let line_count = visible + footer_lines;
        let menu_h = self.line_height * (line_count as f32) + px(10.);

        let gap = px(6.);
        // Anchored under the word being completed, then pulled back inside the
        // pane if that would hang it over the right edge.
        let anchor = px(GRID_PAD_X) + self.cell_width * (scol as f32);
        let x = anchor
            .min(px(GRID_PAD_X) + grid_w - menu_w)
            .max(px(GRID_PAD_X));
        let y = if place_above {
            px(GRID_PAD_Y) + self.line_height * (srow as f32) - menu_h - gap
        } else {
            px(GRID_PAD_Y) + self.line_height * ((srow + 1) as f32) + gap
        };

        Some(
            div()
                .absolute()
                .left(x)
                .top(y)
                // The menu has no click handlers of its own, and a handlerless
                // element inserts no hitbox — so without this the press falls
                // through to the grid: the selection there is cleared, or a
                // modified click opens whatever link lies under the row (#541).
                .occlude()
                .flex()
                .flex_col()
                .py_1()
                .min_w(px(120.).min(menu_w))
                .max_w(menu_w)
                .overflow_hidden()
                .bg(theme.popover)
                .border_1()
                .border_color(theme.border)
                .rounded(px(6.))
                .font_family(self.font.family.clone())
                .text_size(self.font_size)
                // Resting rows sit back so the selected row, which paints
                // itself in the full foreground, is the brightest line in
                // the menu — matching what the row icons already do.
                .text_color(theme.muted_foreground)
                .children(footer(hidden_above, format!("↑ {hidden_above} more")))
                .children(rows)
                .children(footer(hidden_below, format!("↓ {hidden_below} more"))),
        )
    }

    fn render_reverse_search_menu(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        let rs = self.reverse_search.as_ref()?;
        let matches = rs.matches();
        if matches.is_empty() {
            return None;
        }
        let (srow, _) = self.cursor_cell()?;

        const MAX_ROWS: usize = 10;
        let (total_rows, total_cols) = {
            let term = self.terminal.term.lock();
            (term.screen_lines(), term.columns())
        };
        let (place_above, visible, first) =
            menu_layout(total_rows, srow, matches.len(), rs.selected(), MAX_ROWS);
        let hidden_above = first;
        let hidden_below = matches.len() - first - visible;

        let theme = cx.theme();
        let lh = self.line_height;
        let now = unix_now();
        let row = |i: usize| {
            let m = &matches[i];
            let line = self.history[m.index].as_str();
            let selected = rs.selected() == i;
            let base = if selected {
                theme.foreground
            } else {
                theme.muted_foreground
            };

            let spans: Vec<gpui::AnyElement> = highlight_runs(line, &m.positions)
                .into_iter()
                .map(|(run, hit)| {
                    div()
                        .flex_none()
                        .whitespace_nowrap()
                        .text_color(if hit { theme.blue } else { base })
                        .child(run)
                        .into_any_element()
                })
                .collect();

            let meta = self.history_meta.get(line);
            let failed = meta.and_then(|em| em.exit).filter(|&e| e != 0);
            let ago = meta
                .and_then(|em| em.ts)
                .map(|ts| super::history::format_ago(now, ts));

            div()
                .h(lh)
                .flex()
                .items_center()
                .gap_1p5()
                .px_2()
                .whitespace_nowrap()
                .when(selected, |d| d.bg(theme.list_active))
                .child(div().flex_1().flex().overflow_hidden().children(spans))
                .when_some(failed, |d, code| {
                    d.child(
                        div()
                            .flex_none()
                            .text_color(theme.red)
                            .child(format!("✗ {code}")),
                    )
                })
                .when_some(ago, |d, ago| {
                    d.child(
                        div()
                            .flex_none()
                            .text_color(theme.muted_foreground)
                            .child(ago),
                    )
                })
                .into_any_element()
        };
        let rows: Vec<gpui::AnyElement> = (first..first + visible).map(row).collect();

        let footer = |n: usize, label: String| {
            (n > 0).then(|| {
                div()
                    .h(lh)
                    .flex()
                    .items_center()
                    .px_2()
                    .text_color(theme.muted_foreground)
                    .child(label)
                    .into_any_element()
            })
        };
        let footer_lines = (hidden_above > 0) as usize + (hidden_below > 0) as usize;
        let line_count = visible + footer_lines;
        let menu_h = lh * (line_count as f32) + px(10.);

        let gap = px(6.);
        let grid_w = self.cell_width * (total_cols as f32);
        let menu_w = if grid_w < px(720.) { grid_w } else { px(720.) };
        let y = if place_above {
            px(GRID_PAD_Y) + lh * (srow as f32) - menu_h - gap
        } else {
            px(GRID_PAD_Y) + lh * ((srow + 1) as f32) + gap
        };

        Some(
            div()
                .absolute()
                .left(px(GRID_PAD_X))
                .top(y)
                // Same fall-through as the completion menu (#541): a bare div
                // inserts no hitbox, so a click on a history row landed on the
                // grid beneath it.
                .occlude()
                .flex()
                .flex_col()
                .py_1()
                .w(menu_w)
                .overflow_hidden()
                .bg(theme.popover)
                .border_1()
                .border_color(theme.border)
                .rounded(px(6.))
                .font_family(self.font.family.clone())
                .text_size(self.font_size)
                .text_color(theme.muted_foreground)
                .children(footer(hidden_above, format!("↑ {hidden_above} more")))
                .children(rows)
                .children(footer(hidden_below, format!("↓ {hidden_below} more"))),
        )
    }

    fn render_integration_notice(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        let text = self.integration_notice.clone()?;
        Some(Self::notice_pill(text, cx))
    }

    /// The one-row pill that floats over the pane's bottom-right corner.
    fn notice_pill(text: String, cx: &App) -> impl IntoElement + use<> {
        let theme = cx.theme();
        div()
            .absolute()
            .bottom(px(GRID_PAD_Y))
            .right(px(GRID_PAD_X))
            .max_w(px(560.))
            .px_3()
            .py_1()
            .bg(theme.popover)
            .border_1()
            .border_color(theme.border)
            .rounded(px(6.))
            .text_size(px(12.))
            .text_color(theme.muted_foreground)
            .child(text)
    }

    /// What the remote-completion pill should say right now, if anything:
    /// the listing's failure once it has one, "listing…" while it runs, and
    /// nothing at all the rest of the time (#585).
    fn remote_completion_notice_text(&self) -> Option<String> {
        if let Some(notice) = &self.remote_completion_notice {
            return Some(notice.clone());
        }
        self.remote_completion_inflight
            .then(|| t(L10nKey::CompletionListingRemote).to_string())
    }

    fn render_remote_completion_notice(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        let text = self.remote_completion_notice_text()?;
        Some(Self::notice_pill(text, cx))
    }

    fn kind_color(&self, kind: TokenKind, cx: &App) -> gpui::Hsla {
        let theme = cx.theme();
        match kind {
            TokenKind::Command => theme.green,
            TokenKind::Flag => theme.cyan,
            TokenKind::Path => theme.blue,
            TokenKind::StringLit => theme.yellow,
            TokenKind::Operator => theme.magenta,
            TokenKind::Comment => theme.muted_foreground,
            TokenKind::Arg | TokenKind::Whitespace => theme.foreground,
        }
    }
}

fn typeahead_boundary(key: &str, modifiers: &Modifiers) -> Option<RawInput<'static>> {
    if !modifiers.control || modifiers.alt || modifiers.platform {
        return None;
    }
    match key {
        "c" => Some(RawInput::Interrupt),
        "d" => Some(RawInput::EndOfInput),
        _ => None,
    }
}

fn sync_typeahead_owner_state(
    typeahead: &mut Typeahead,
    last_blocked: &mut bool,
    blocked: bool,
) -> bool {
    // Alternate-screen TUIs and known agents own their input. Never replay a
    // record across an ownership boundary as shell input.
    let changed = blocked != *last_blocked;
    if changed {
        typeahead.discard();
        *last_blocked = blocked;
    }
    changed
}

fn observe_typeahead_for_owner(
    typeahead: &mut Typeahead,
    last_blocked: &mut bool,
    input: RawInput<'_>,
    blocked: bool,
) {
    if !sync_typeahead_owner_state(typeahead, last_blocked, blocked) {
        typeahead.observe(input, *last_blocked);
    }
}

/// Why closing a pane would end work that is still going on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaneBusy {
    Command(String),
    Agent(&'static str),
}

impl Focusable for TerminalView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Drop for TerminalView {
    fn drop(&mut self) {
        self.flush_pending_history();
    }
}

impl Render for TerminalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_frame_facts();
        self.sync_typeahead_owner();
        self.sync_scrollbar();
        self.sync_composer(window, cx);
        if self.shell_owns_prompt() {
            if let Some((_net, bytes)) = self.hold.release() {
                self.terminal.write(bytes);
            }
            self.typeahead.drain();
        } else if self.input_active() {
            self.engage_hold_into_editor();
            if self.terminal.zle_reading() {
                self.flush_typeahead();
            }
        }
        let entity = cx.entity();
        let search_bar = self
            .search
            .as_ref()
            .map(|s| self.render_search_bar(s, window, cx));

        let focused = self.focus_handle.is_focused(window);
        let input_bar = self
            .input_active()
            .then(|| self.render_input_bar(focused, cx));
        let completion_menu = self
            .input_active()
            .then(|| self.render_completion_menu(cx))
            .flatten();
        let reverse_search_menu = self
            .input_active()
            .then(|| self.render_reverse_search_menu(cx))
            .flatten();
        let (composer_docked, composer_over) = match self.render_composer(window, cx) {
            Some((el, true)) => (Some(el), None),
            Some((el, false)) => (None, Some(el)),
            None => (None, None),
        };
        let integration_notice = self.render_integration_notice(cx);
        let remote_completion_notice = self.render_remote_completion_notice(cx);

        let menu_focus = self.focus_handle.clone();
        let has_selection = self.any_selection();
        let menu_view = cx.entity();

        div()
            .id("terminal-surface")
            // The surface, not the grid inside it, is what carries the role:
            // a11y focus is only ever reported for a `div` that tracks a focus
            // handle *and* has a node of its own, so a terminal with no role
            // here is a window whose focused element is the window.
            .role(gpui::Role::MultilineTextInput)
            .track_focus(&self.focus_handle)
            .key_context(self.key_context())
            .size_full()
            .relative()
            // A column so the composer docks under the grid and takes its rows
            // from it: the grid's laid-out height is what sizes the pty.
            .flex()
            .flex_col()
            .overflow_hidden()
            .px(px(GRID_PAD_X))
            .py(px(GRID_PAD_Y))
            .text_color(cx.theme().foreground)
            .on_key_down(cx.listener(Self::on_key_down))
            .on_scroll_wheel(cx.listener(Self::on_scroll))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _ev: &MouseDownEvent, window, cx| {
                    if window.default_prevented() {
                        return;
                    }
                    window.focus(&this.focus_handle, cx);
                }),
            )
            // Latch the context-menu verdict for this click. gpui-component's
            // `ContextMenu` element owns the right mouse-down that opens the
            // popup and hands the builder no event to inspect, so the modifiers
            // have to be recorded here. That element wraps this one, so its
            // listener actually fires *before* this one — harmless, because it
            // only builds the menu from a `window.defer` callback that runs
            // once the whole mouse dispatch has unwound.
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, ev: &MouseDownEvent, _window, _cx| {
                    this.context_menu_allowed =
                        should_show_context_menu(this.mouse_mode(), ev.modifiers.shift);
                }),
            )
            .drag_over::<ExternalPaths>(|s, _, _, cx| s.bg(cx.theme().drag_border.opacity(0.12)))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                window.focus(&this.focus_handle, cx);
                this.drop_files(paths, cx);
            }))
            .drag_over::<crate::ui::file_tree::RemotePathDrag>(|s, _, _, cx| {
                s.bg(cx.theme().drag_border.opacity(0.12))
            })
            .on_drop(cx.listener(
                |this, drag: &crate::ui::file_tree::RemotePathDrag, window, cx| {
                    window.focus(&this.focus_handle, cx);
                    this.drop_remote_path(drag, cx);
                },
            ))
            .on_action(cx.listener(|this, _: &CopyText, window, cx| {
                // Nothing selected, and an app that negotiated the kitty
                // protocol owns the keyboard: it may keep a selection of its
                // own (Claude Code binds copy to Ctrl+Shift+C off macOS), so
                // hand the chord back for `on_key_down` to send as kitty
                // spells it, CSI 99;6u. Without the protocol Ctrl+Shift+C
                // could only leave as ETX, an interrupt, and the prompt editor
                // would read it as Ctrl+C, so both keep it here. Only a
                // single-keystroke binding is handed back: of `ctrl-k ctrl-c`
                // the key handler would see just the Ctrl+C.
                let copy_bindings = window.bindings_for_action(&CopyText);
                if !this.copy_contextual(false, false, cx)
                    && !this.input_active()
                    && this.key_flags().kitty_active()
                    && !copy_bindings.is_empty()
                    && copy_bindings
                        .iter()
                        .all(|binding| binding.keystrokes().len() == 1)
                {
                    this.copy_handed_back = true;
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &CopyRaw, _w, cx| {
                // Nothing selected: let the chord reach the key handler.
                if !this.copy_contextual(false, true, cx) {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &CutText, _w, cx| {
                this.cut_contextual(cx);
            }))
            .on_action(cx.listener(|this, _: &PasteText, _w, cx| this.paste_from_clipboard(cx)))
            .on_action(cx.listener(|this, _: &AlternatePaste, _w, cx| this.alternate_paste(cx)))
            .on_action(cx.listener(|this, _: &SelectAll, _w, cx| this.select_all_contextual(cx)))
            .on_action(cx.listener(|this, _: &UndoEdit, _w, cx| this.undo_edit(false, cx)))
            .on_action(cx.listener(|this, _: &RedoEdit, _w, cx| this.undo_edit(true, cx)))
            .on_action(
                cx.listener(|this, _: &FindInTerminal, window, cx| this.open_search(window, cx)),
            )
            // Off macOS these two live on F3 and Shift+F3, which is also where
            // PSReadLine keeps CharacterSearch and readline users put their
            // own widgets. With no find bar open there is no next match to
            // step to, so the keystroke is given back the way `EditorSave`
            // gives back Ctrl+S — otherwise the action swallows the key and
            // the shell never sees it (#834).
            .on_action(cx.listener(|this, _: &FindNext, _w, cx| {
                if this.search.is_none() {
                    cx.propagate();
                    return;
                }
                this.step_match(Direction::Right, cx);
            }))
            .on_action(cx.listener(|this, _: &FindPrevious, _w, cx| {
                if this.search.is_none() {
                    cx.propagate();
                    return;
                }
                this.step_match(Direction::Left, cx);
            }))
            .on_action(cx.listener(|this, _: &ClearScrollback, _w, cx| this.clear_scrollback(cx)))
            .on_action(cx.listener(|this, _: &OpenLinkUnderPointer, window, cx| {
                this.open_menu_link(window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenLinkWithDefaultApp, window, cx| {
                this.open_menu_link_with_default_app(window, cx);
            }))
            .on_action(cx.listener(|this, _: &RevealLinkUnderPointer, window, cx| {
                this.reveal_menu_link(window, cx);
            }))
            .on_action(cx.listener(|this, _: &CopyLinkPathUnderPointer, _w, cx| {
                this.copy_menu_link_path(cx);
            }))
            .on_action(cx.listener(|this, _: &InsertNewline, _w, cx| {
                this.insert_newline_action(cx);
            }))
            .on_action(cx.listener(|this, _: &InsertNewlineFallback, _w, cx| {
                this.insert_newline_fallback_action(cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleComposer, window, cx| {
                this.toggle_composer(window, cx);
            }))
            .on_action(cx.listener(|this, _: &RunReverseSearchSelection, _w, cx| {
                this.run_reverse_search_selection(cx);
            }))
            .on_action(cx.listener(|this, _: &SendTab, _w, cx| {
                this.tab_pressed(true, cx);
            }))
            .on_action(cx.listener(|this, _: &SendBackTab, _w, cx| {
                this.tab_pressed(false, cx);
            }))
            .child(TerminalElement::new(entity))
            .children(composer_docked)
            .child(self.render_scrollbar())
            .children(search_bar)
            .children(input_bar)
            .children(completion_menu)
            .children(reverse_search_menu)
            .children(integration_notice)
            .children(remote_completion_notice)
            .children(composer_over)
            .context_menu(move |menu, window, cx| {
                // Suppressing the popup means handing back an item-less menu:
                // gpui-component's `ContextMenu` element skips rendering the
                // anchored overlay entirely when the built menu `is_empty()`,
                // and its right mouse-down listener is registered after ours
                // (it wraps this element), so we cannot out-order it or veto it
                // any earlier. See `should_show_context_menu` for the rule.
                if !menu_view.read(cx).context_menu_allowed {
                    return menu;
                }
                let view = menu_view.read(cx);
                // A path is the most specific thing the pointer can be on, so
                // what it can do goes above what the pane can do.
                let menu = match view.menu_link_path() {
                    Some(path) => {
                        let local = view.host_id.is_local();
                        let reveal = match cfg!(target_os = "macos") {
                            true => L10nKey::AppMenuRevealInFinder,
                            false => L10nKey::AppMenuRevealInFolder,
                        };
                        let label = link_menu_label(path);
                        let default_app =
                            offers_default_app_open(local, cx.global::<Config>().file_open_mode());
                        menu.min_w(px(220.))
                            .action_context(menu_focus.clone())
                            .label(label)
                            .menu(t(L10nKey::AppMenuOpenLink), Box::new(OpenLinkUnderPointer))
                            .when(default_app, |menu| {
                                menu.menu(
                                    t(L10nKey::AppMenuOpenLinkWithDefaultApp),
                                    Box::new(OpenLinkWithDefaultApp),
                                )
                            })
                            // A file on another machine has no folder here to
                            // show it in, and naming this one's would show
                            // whatever it happens to keep at that path.
                            .menu_element_with_disabled(
                                Box::new(RevealLinkUnderPointer),
                                !local,
                                menu_row_with_hint(t(reveal), None),
                            )
                            .menu(
                                t(L10nKey::AppMenuCopyLinkPath),
                                Box::new(CopyLinkPathUnderPointer),
                            )
                            .separator()
                    }
                    None => menu,
                };
                let menu = menu
                    .min_w(px(240.))
                    .action_context(menu_focus.clone())
                    .menu_element_with_disabled(
                        Box::new(CopyText),
                        !has_selection,
                        menu_row_with_hint(t(L10nKey::AppMenuCopy), mac_only("secondary-c")),
                    )
                    .menu_element_with_disabled(
                        Box::new(CutText),
                        !has_selection,
                        menu_row_with_hint(t(L10nKey::AppMenuCut), mac_only("secondary-x")),
                    )
                    .menu_element(
                        Box::new(PasteText),
                        menu_row_with_hint(t(L10nKey::AppMenuPaste), mac_only("secondary-v")),
                    )
                    .menu_element(
                        Box::new(SelectAll),
                        menu_row_with_hint(t(L10nKey::AppMenuSelectAll), mac_only("secondary-a")),
                    )
                    .separator()
                    .menu(t(L10nKey::AppMenuFind), Box::new(FindInTerminal))
                    // Inside the terminal, what gets cleared goes without
                    // saying; the menu bar keeps the full "Clear Scrollback".
                    .menu(t(L10nKey::TerminalContextClear), Box::new(ClearScrollback));

                // `fork_label` is tty7-core's capability probe, and core has no
                // locale table — take the answer, not its English wording.
                let can_fork = view.agent().and_then(|a| a.fork_label()).is_some();
                let fork_ready = can_fork
                    && view.remote_context().is_none()
                    && view.agent_session().is_some_and(|s| s.session_id.is_some());
                // `None` over a pane with no agent; otherwise whether it knows
                // the command line it was started with.
                let launch_argv_known = view.agent().map(|_| {
                    view.agent_session()
                        .is_some_and(|s| s.launch_argv.is_some())
                });

                let menu = match (can_fork, fork_ready) {
                    (true, true) => {
                        let focus = menu_focus.clone();
                        menu.separator().submenu(
                            t(L10nKey::AppMenuForkSession),
                            window,
                            cx,
                            move |submenu, _window, _cx| {
                                submenu
                                    .action_context(focus.clone())
                                    .menu(
                                        t(L10nKey::AppMenuSplitRight),
                                        Box::new(ForkAgentSessionRight),
                                    )
                                    .menu(
                                        t(L10nKey::AppMenuSplitLeft),
                                        Box::new(ForkAgentSessionLeft),
                                    )
                                    .menu(
                                        t(L10nKey::AppMenuSplitDown),
                                        Box::new(ForkAgentSessionDown),
                                    )
                                    .menu(t(L10nKey::AppMenuSplitUp), Box::new(ForkAgentSessionUp))
                            },
                        )
                    }
                    (true, false) => menu
                        .separator()
                        .item(PopupMenuItem::new(t(L10nKey::AppMenuForkSession)).disabled(true)),
                    (false, _) => menu,
                };

                // Only over a running agent, and only live when the pane knows
                // the command line it was started with — there is nothing to
                // save otherwise. Beside Fork when both are there.
                let menu = match launch_argv_known {
                    Some(known) => {
                        let menu = if can_fork { menu } else { menu.separator() };
                        menu.menu_with_disabled(
                            t(L10nKey::AppMenuSaveAgentLaunchArgs),
                            Box::new(SaveAgentLaunchArgs),
                            !known,
                        )
                    }
                    None => menu,
                };

                let zoomed = is_zoomed(cx, menu_view.entity_id());
                menu.separator()
                    .menu(t(L10nKey::AppMenuSplitRight), Box::new(SplitRight))
                    .menu(t(L10nKey::AppMenuSplitDown), Box::new(SplitDown))
                    .menu(t(zoom_menu_label(zoomed)), Box::new(ToggleMaximizePane))
                    .separator()
                    .menu(t(L10nKey::AppMenuNewTab), Box::new(NewTab))
                    .menu(t(L10nKey::AppMenuClosePaneTab), Box::new(CloseActiveTab))
            })
    }
}

/// The header the link section of the context menu wears: the file's own
/// name, so a menu opened over a long path says which one it is about without
/// making the menu as wide as the path.
fn link_menu_label(path: &std::path::Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

fn menu_row_with_hint(
    label: &'static str,
    key: Option<&'static str>,
) -> impl Fn(&mut Window, &mut App) -> gpui::AnyElement {
    move |_window, _cx| {
        let hint = key.map(|k| {
            Kbd::new(gpui::Keystroke::parse(k).expect("valid static keystroke"))
                .p_0()
                .flex_nowrap()
                .border_0()
                .bg(gpui::transparent_white())
        });
        h_flex()
            .w_full()
            .gap_3()
            .items_center()
            .justify_between()
            .child(label)
            .children(hint)
            .into_any_element()
    }
}

#[cfg(target_os = "macos")]
fn mac_only(key: &'static str) -> Option<&'static str> {
    Some(key)
}
#[cfg(not(target_os = "macos"))]
fn mac_only(_key: &'static str) -> Option<&'static str> {
    None
}

fn word_start_of(line: &str, cursor: usize) -> usize {
    let chars: Vec<char> = line.chars().collect();
    let mut start = cursor.min(chars.len());
    while start > 0 && !chars[start - 1].is_whitespace() {
        start -= 1;
    }
    start
}

/// A history entry drawn on a one-line row, with its line breaks folded to a
/// visible stand-in.
///
/// gpui breaks text on `\n` whatever `white_space` says, so an entry carrying
/// one paints its tail over whatever sits below it. Entries do carry them: a
/// command composed in the inline editor keeps its newlines in the in-session
/// list, even though `history::append` refuses to write them to disk. Folding
/// is one char for one char so a fuzzy matcher's positions still address the
/// same characters.
fn one_line_char(c: char) -> char {
    match c {
        '\n' => '↵',
        c if c.is_control() => ' ',
        c => c,
    }
}

fn one_line(text: &str) -> String {
    text.chars().map(one_line_char).collect()
}

/// Split `line` into consecutive runs of matched / unmatched characters, each
/// one folded onto a single line by `one_line_char`. `positions` is ascending.
fn highlight_runs(line: &str, positions: &[usize]) -> Vec<(String, bool)> {
    let mut runs: Vec<(String, bool)> = Vec::new();
    let mut pos = positions.iter().copied().peekable();
    for (ci, ch) in line.chars().enumerate() {
        let hit = pos.next_if_eq(&ci).is_some();
        let ch = one_line_char(ch);
        match runs.last_mut() {
            Some((run, run_hit)) if *run_hit == hit => run.push(ch),
            _ => runs.push((ch.to_string(), hit)),
        }
    }
    runs
}

/// Columns this character occupies in the input bar.
///
/// The bar lays out text the terminal is about to receive, so it has to agree
/// with the grid on where every character lands. The grid gets its widths from
/// `unicode-width` by way of `alacritty_terminal`, so the bar reads the same
/// table: a hand-written range list drifts from it the moment Unicode assigns
/// another block, and it silently counted `🀄`, `⌚` and every combining mark
/// as one plain column (#701).
///
/// Control characters have no width of their own. The bar still gives them a
/// column — one was typed, and a cell that occupies nothing is a cell nobody
/// can put the caret on.
fn display_width(c: char) -> usize {
    unicode_width::UnicodeWidthChar::width(c).unwrap_or(1)
}

/// One drawn cell of the input bar.
#[derive(Debug, PartialEq)]
struct InputCell {
    /// Character indices the cell covers, as `start..end`.
    start: usize,
    end: usize,
    /// What to draw in it — a base character and whatever rides along with it.
    text: String,
    /// Columns it occupies. Zero for a newline, which ends the row rather than
    /// taking space on it.
    width: usize,
}

/// Splits input-bar text into the cells it draws.
///
/// Combining marks, variation selectors and the joiner inside an emoji
/// sequence take no column of their own, and the shaper has to see them in the
/// same run as their base to compose a single glyph — so they ride in the cell
/// of the character in front of them instead of each getting a box. Handing
/// them their own cell is what left `e` and its accent side by side, and every
/// mark shifted the rest of the row a column left (#701).
///
/// A mark with no base ahead of it — text pasted mid-sequence, an IME's
/// in-flight buffer — keeps a cell and a column, so it stays visible and the
/// caret has somewhere to sit.
fn input_cells(chars: &[char]) -> Vec<InputCell> {
    let mut cells: Vec<InputCell> = Vec::with_capacity(chars.len());
    for (i, &ch) in chars.iter().enumerate() {
        if ch == '\n' {
            cells.push(InputCell {
                start: i,
                end: i + 1,
                text: String::new(),
                width: 0,
            });
            continue;
        }
        let w = display_width(ch);
        match cells.last_mut() {
            // `width > 0` keeps a mark off a newline's cell, which ends a row
            // and draws nothing.
            Some(last) if w == 0 && last.width > 0 => {
                last.text.push(ch);
                last.end = i + 1;
                // U+FE0F asks for the emoji glyph, and an emoji presentation
                // sequence is two columns wide even where its base is one — a
                // rule that only exists at string level (UTS #51), which is why
                // scoring character by character misses it. The grid re-scores
                // the sequence the same way (our `alacritty_terminal` fork,
                // #203), so the bar has to as well or `❤️` sits a column
                // narrower here than where it lands. Never narrower than the
                // base: giving a column back would mean pulling the row left.
                if ch == '\u{FE0F}' {
                    let scored = unicode_width::UnicodeWidthStr::width(last.text.as_str());
                    last.width = scored.max(last.width);
                }
            }
            _ => cells.push(InputCell {
                start: i,
                end: i + 1,
                text: ch.to_string(),
                width: w.max(1),
            }),
        }
    }
    cells
}

#[derive(Debug, PartialEq)]
enum WheelRoute {
    Report { base: u8 },
    Arrows { seq: &'static [u8] },
    Scrollback,
}

fn wheel_route(mode: TermMode, shift: bool, up: bool) -> WheelRoute {
    if !shift && mode.intersects(TermMode::MOUSE_MODE) {
        return WheelRoute::Report {
            base: if up { 64 } else { 65 },
        };
    }
    if !shift && mode.contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL) {
        let seq: &'static [u8] = match (up, mode.contains(TermMode::APP_CURSOR)) {
            (true, true) => b"\x1bOA",
            (true, false) => b"\x1b[A",
            (false, true) => b"\x1bOB",
            (false, false) => b"\x1b[B",
        };
        return WheelRoute::Arrows { seq };
    }
    WheelRoute::Scrollback
}

#[derive(Debug, PartialEq)]
enum SelectEndCopy {
    None,
    Grid,
    Editor,
}

/// Whether a right-click belongs to tty7's own context menu rather than to the
/// terminal application.
///
/// A TUI that has turned mouse reporting on (vim with `set mouse=a`, lazygit,
/// tmux, …) draws its own right-button menus, so popping the host menu on top
/// of the application's is a double delivery of one click — #251. While
/// reporting is active the unmodified click is the application's alone; Shift
/// is the escape hatch that reaches tty7, matching how Shift already overrides
/// mouse reporting for selection (`register_mouse_handlers`) and for the wheel
/// (`wheel_route`).
///
/// This is the exact complement of the "forward the press to the app" branch in
/// `TerminalElement::register_mouse_handlers`, which is why both call it: one
/// click must never feed both consumers.
pub(super) fn should_show_context_menu(mouse_mode: bool, shift: bool) -> bool {
    !mouse_mode || shift
}

fn select_end_copy(enabled: bool, grid: bool, editor: bool) -> SelectEndCopy {
    match (enabled, grid, editor) {
        (false, ..) => SelectEndCopy::None,
        (true, true, _) => SelectEndCopy::Grid,
        (true, false, true) => SelectEndCopy::Editor,
        (true, false, false) => SelectEndCopy::None,
    }
}

/// Whether a file link's menu offers "Open with Default App" beside "Open".
///
/// Only for a file on this machine: the OS opener is handed a local path, and
/// a remote pane's path names nothing here — or worse, this machine's copy.
/// And not when "Open" already goes to the OS association, where the two rows
/// would do the same thing.
fn offers_default_app_open(host_is_local: bool, open_mode: LinkFileOpen) -> bool {
    host_is_local && open_mode != LinkFileOpen::System
}

/// Hands a path to whatever the OS has it associated with. Also the fallback
/// for a directory the file tree cannot reach.
///
/// The path is spelled this OS's way first: Explorer takes `c:/a.png` as a
/// request to show Documents.
pub(crate) fn open_file_path(path: &std::path::Path) -> std::io::Result<()> {
    let path = &super::search::spelled_for(super::search::PathStyle::NATIVE, path);
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else if cfg!(windows) {
        "explorer"
    } else {
        "xdg-open"
    };
    tty7_core::core::proc::spawn_reaped(std::process::Command::new(opener).arg(path))?;
    Ok(())
}

/// Shows a path where it lives, rather than opening it.
///
/// `open -R` and `explorer /select,` both select the file inside its folder;
/// no desktop-neutral Linux equivalent exists, so there the folder is opened
/// and the file is left for the eye to find.
pub(crate) fn reveal_file_path(path: &std::path::Path) -> std::io::Result<()> {
    let path = &super::search::spelled_for(super::search::PathStyle::NATIVE, path);
    #[cfg(target_os = "macos")]
    let mut command = {
        let mut c = std::process::Command::new("open");
        c.arg("-R").arg(path);
        c
    };
    // Explorer wants `/select,` bare and the path quoted behind it. `arg`
    // quotes the whole thing the moment the path holds a space, and Explorer
    // answers a quoted switch by opening Documents and reporting success —
    // so the command line is written out by hand.
    #[cfg(windows)]
    let mut command = {
        use std::os::windows::process::CommandExt;
        let mut c = std::process::Command::new("explorer");
        c.raw_arg(format!("/select,\"{}\"", path.display()));
        c
    };
    #[cfg(not(any(target_os = "macos", windows)))]
    let mut command = {
        let mut c = std::process::Command::new("xdg-open");
        c.arg(path.parent().unwrap_or(path));
        c
    };
    tty7_core::core::proc::spawn_reaped(&mut command)?;
    Ok(())
}

fn run_file_command(
    template: &str,
    path: &std::path::Path,
    line: Option<u32>,
    column: Option<u32>,
) -> std::io::Result<()> {
    let argv = expand_file_command_template(template, path, line, column);
    let Some((program, args)) = argv.split_first() else {
        // Sanitize maps a blank template to None, so the only way here is a
        // template whose tokens all expand to nothing (a lone `{line}` on a
        // link with no line number). Still a config error worth reporting.
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "link_file_command expanded to nothing",
        ));
    };
    tty7_core::core::proc::spawn_reaped(std::process::Command::new(program).args(args))?;
    Ok(())
}

fn expand_file_command_template(
    template: &str,
    path: &std::path::Path,
    line: Option<u32>,
    column: Option<u32>,
) -> Vec<String> {
    let path = path.to_string_lossy();
    template
        .split_whitespace()
        .filter_map(|token| expand_file_command_token(token, &path, line, column))
        .collect()
}

fn expand_file_command_token(
    token: &str,
    path: &str,
    line: Option<u32>,
    column: Option<u32>,
) -> Option<String> {
    let mut out = String::with_capacity(token.len());
    let mut rest = token;
    while let Some(open) = rest.find('{') {
        let Some(close_rel) = rest[open..].find('}') else {
            break;
        };
        let close = open + close_rel;
        out.push_str(&rest[..open]);
        let value = match &rest[open + 1..close] {
            "path" => Some(path.to_string()),
            "line" => line.map(|l| l.to_string()),
            "column" => column.map(|c| c.to_string()),
            other => Some(format!("{{{other}}}")),
        };
        out.push_str(&value?);
        rest = &rest[close + 1..];
    }
    out.push_str(rest);
    Some(out)
}

fn encode_mouse(
    sgr: bool,
    base: u8,
    mods: &Modifiers,
    col: usize,
    row: usize,
    pressed: bool,
) -> Option<Vec<u8>> {
    let mut mod_bits = 0u8;
    if mods.shift {
        mod_bits += 4;
    }
    if mods.alt {
        mod_bits += 8;
    }
    if mods.control {
        mod_bits += 16;
    }

    if sgr {
        let c = if pressed { 'M' } else { 'm' };
        let msg = format!("\x1b[<{};{};{}{}", base + mod_bits, col + 1, row + 1, c);
        Some(msg.into_bytes())
    } else {
        if col >= 223 || row >= 223 {
            return None;
        }
        let code = if pressed {
            base + mod_bits
        } else {
            3 + mod_bits
        };
        Some(vec![
            0x1b,
            b'[',
            b'M',
            32 + code,
            (32 + 1 + col) as u8,
            (32 + 1 + row) as u8,
        ])
    }
}

fn focus_report_bytes(mode: TermMode, focused: bool) -> Option<&'static [u8]> {
    if !mode.contains(TermMode::FOCUS_IN_OUT) {
        return None;
    }
    Some(if focused { b"\x1b[I" } else { b"\x1b[O" })
}

fn completion_row_icon(
    raw: Option<&str>,
    kind: CandidateKind,
    color: gpui::Hsla,
) -> gpui::AnyElement {
    let slot = |child: gpui::AnyElement| {
        div()
            .w(px(16.))
            .flex()
            .justify_center()
            .items_center()
            .child(child)
            .into_any_element()
    };

    if let Some(raw) = raw {
        if let Some(emoji) = fig_icon_emoji(raw) {
            return slot(
                div()
                    .text_size(px(13.))
                    .child(emoji.to_string())
                    .into_any_element(),
            );
        }
        if let Some(name) = fig_icon_glyph(raw) {
            return slot(
                Icon::new(name)
                    .size(px(15.))
                    .text_color(color)
                    .into_any_element(),
            );
        }
    }

    let name = match kind {
        CandidateKind::Command | CandidateKind::Value => IconName::SquareTerminal,
        CandidateKind::Flag => IconName::Dash,
        CandidateKind::Dir => IconName::Folder,
        CandidateKind::File => IconName::File,
    };
    slot(
        Icon::new(name)
            .size(px(15.))
            .text_color(color)
            .into_any_element(),
    )
}

fn fig_icon_emoji(raw: &str) -> Option<&str> {
    if raw.is_empty() {
        None
    } else if !raw.starts_with("fig://") {
        Some(raw)
    } else if raw.starts_with("fig://template") {
        fig_query_param(raw, "badge")
    } else {
        None
    }
}

fn fig_icon_glyph(raw: &str) -> Option<IconName> {
    let ty = raw
        .strip_prefix("fig://icon")
        .and_then(|r| fig_query_param(r, "type"))?;
    match ty {
        "folder" => Some(IconName::Folder),
        "file" => Some(IconName::File),
        "git" => Some(IconName::Github),
        "asterisk" => Some(IconName::Asterisk),
        _ => None,
    }
}

fn fig_query_param<'a>(raw: &'a str, key: &str) -> Option<&'a str> {
    raw.split_once('?')?.1.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=')?;
        (k == key).then_some(v)
    })
}

/// Where the completion menu stops growing.
const COMPLETION_MENU_MAX_W: f32 = 480.;

/// How many characters of a candidate's description fit beside its name.
///
/// The menu is monospaced and clips whatever runs past its edge, so a long
/// description used to end mid-word — "…or a symli" — with nothing to say it
/// had been cut. The row spends its width on `px_2` either side, the kind
/// icon, the gap after it and the margin before the description; whatever is
/// left, in cells, is the description's.
///
/// `menu_w` is the width the menu actually got, not the width it would like:
/// in a pane narrower than [`COMPLETION_MENU_MAX_W`] the menu is capped to the
/// grid, and a budget measured against the larger number puts the ellipsis
/// past the edge — which is the same mid-word cut, only harder to see.
fn description_budget(cell_width: f32, label_cells: usize, menu_w: f32) -> usize {
    const ROW_CHROME: f32 = 8. + 8. + 16. + 6. + 8.;
    if cell_width <= 0. {
        return 0;
    }
    let free = menu_w - ROW_CHROME - label_cells as f32 * cell_width;
    (free / cell_width).floor().max(0.) as usize
}

/// `text` cut to `budget` characters, with the last one spent on an ellipsis.
/// A budget too small to say anything with returns nothing rather than a bare
/// "…", which reads as a description that is there but unreadable.
fn elide(text: &str, budget: usize) -> String {
    if text.chars().count() <= budget {
        return text.to_string();
    }
    if budget < 2 {
        return String::new();
    }
    let mut out: String = text.chars().take(budget - 1).collect();
    out.push('…');
    out
}

fn menu_layout(
    total_rows: usize,
    srow: usize,
    count: usize,
    sel: usize,
    max_rows: usize,
) -> (bool, usize, usize) {
    let want = count.min(max_rows);
    let below = total_rows.saturating_sub(srow + 1);
    let above = srow;
    let footers = if count > want { 2 } else { 0 };
    let need = want + footers;
    let (place_above, visible) = if below >= need {
        (false, want)
    } else if above >= need {
        (true, want)
    } else {
        let squeeze = |room: usize| room.saturating_sub(2).max(1);
        if above > below {
            (true, squeeze(above))
        } else {
            (false, squeeze(below))
        }
    };
    let visible = visible.min(count);
    let first = sel
        .saturating_sub(visible.saturating_sub(1))
        .min(count.saturating_sub(visible));
    (place_above, visible, first)
}

/// The fewest columns the input is given beside the prompt, however wide the
/// pane. Below this nearly any command with an argument or two wraps on its
/// first row, and a row that short is harder to read than a row lower down.
const INPUT_MIN_BESIDE_PROMPT: usize = 20;

/// Where the input bar starts, as `(row, column)` with the prompt's own row as
/// row 0: right after the prompt, or — when the prompt has left too little of
/// its row — at column 0 of the row below, with the whole width to itself
/// (#767).
///
/// "Too little" is under a third of the pane, and never under
/// [`INPUT_MIN_BESIDE_PROMPT`]. A third keeps an ordinary prompt on its own
/// line in any pane you would type in (`user@host ~/src/app % ` is about 25
/// columns; an 80-column pane still leaves 55), and only moves the input when
/// a deep path or a busy theme has eaten most of the row — the report behind
/// this had a 119-column prompt in a 143-column pane, 24 columns left. The
/// floor covers narrow panes, where a third is a handful of columns.
///
/// The move also has to gain something: in a pane barely wider than the
/// floor, a short prompt leaves under 20 columns and a new row would hardly
/// give more. So it only happens when the prompt is at least as wide as what
/// it left — the new row at least doubles the room.
fn input_start(scol: usize, cols: usize) -> (usize, usize) {
    let left = cols.saturating_sub(scol);
    let floor = INPUT_MIN_BESIDE_PROMPT.max(cols / 3);
    if left < floor && scol >= left {
        (1, 0)
    } else {
        (0, scol)
    }
}

/// Where each character of the input bar lands: `(row, column, width)`, one
/// entry per character, plus the row and column the text ends on. `start` is
/// where the first one goes, from [`input_start`].
///
/// Walks the same cells the bar draws rather than re-deriving widths per
/// character — an emoji presentation sequence is two columns and a stranded
/// combining mark is one, and a second width table would put clicks, wrapping
/// and the caret a column away from the glyph on screen.
///
/// Only the base of a cell carries the width, so a click can never land on a
/// character riding along with it. Those riders are parked at the column the
/// caret takes after the cell, which is where a caret sitting on one belongs.
fn input_char_positions(
    chars: &[char],
    start: (usize, usize),
    cols: usize,
) -> (Vec<(usize, usize, usize)>, usize, usize) {
    let mut positions: Vec<(usize, usize, usize)> = Vec::with_capacity(chars.len());
    let (mut r, mut c) = start;
    for cell in input_cells(chars) {
        if chars[cell.start] == '\n' {
            positions.push((r, c, 0));
            r += 1;
            c = 0;
            continue;
        }
        if c + cell.width > cols {
            r += 1;
            c = 0;
        }
        positions.push((r, c, cell.width));
        c += cell.width;
        for _ in cell.start + 1..cell.end {
            positions.push((r, c, 0));
        }
    }
    (positions, r, c)
}

fn input_overlay_rows(
    chars: &[char],
    cursor: usize,
    marked: &str,
    start: (usize, usize),
    cols: usize,
) -> (usize, usize) {
    let mut merged: Vec<char> = Vec::with_capacity(chars.len() + marked.len());
    let cursor = cursor.min(chars.len());
    merged.extend_from_slice(&chars[..cursor]);
    merged.extend(marked.chars());
    merged.extend_from_slice(&chars[cursor..]);
    let (positions, r, c) = input_char_positions(&merged, start, cols);
    let end_row = if cursor >= chars.len() && marked.is_empty() && c >= cols {
        r + 1
    } else {
        r
    };
    let caret_vrow = positions.get(cursor).map_or(end_row, |&(pr, _, _)| pr);
    (end_row + 1, caret_vrow)
}

fn input_overflow_shift(crow: usize, caret_vrow: usize, visual_rows: usize, rows: usize) -> usize {
    (crow + visual_rows)
        .saturating_sub(rows)
        .min(crow + caret_vrow)
}

/// Whether `col` on input-relative row `target` sits before `start`, the cell
/// the input bar's first character goes in.
fn before_input(start: (usize, usize), col: usize, target: usize) -> bool {
    target < start.0 || (target == start.0 && col < start.1)
}

fn wrapped_click_index(
    chars: &[char],
    start: (usize, usize),
    cols: usize,
    col: usize,
    target: usize,
    clamp: bool,
) -> Option<usize> {
    let len = chars.len();
    let (positions, r, c) = input_char_positions(chars, start, cols);
    let end_row = if c >= cols { r + 1 } else { r };
    if target > end_row {
        return clamp.then_some(len);
    }
    for (i, &(pr, pc, pw)) in positions.iter().enumerate() {
        if pr == target && col >= pc && col < pc + pw {
            return Some(i);
        }
    }
    if let Some(fi) = positions.iter().position(|&(pr, _, _)| pr == target) {
        if col < positions[fi].1 {
            return Some(fi);
        }
    }
    if let Some(last) = positions.iter().rposition(|&(pr, _, _)| pr == target) {
        if chars[last] == '\n' {
            return Some(last);
        }
    }
    match positions.iter().position(|&(pr, _, _)| pr > target) {
        Some(ni) => Some(ni),
        None => Some(len),
    }
}

/// Whether this wheel event is a zoom rather than a scroll.
///
/// Exactly one modifier, and it has to be the configured one: anything
/// alongside it is somebody else's gesture — shift in particular is the escape
/// hatch that scrolls the scrollback out from under a mouse-reporting program.
///
/// Off macOS the platform modifier *is* Ctrl, so `Platform` and `Ctrl` describe
/// the same key there; the setting still round-trips, so a config file shared
/// with a Mac keeps meaning what it meant.
fn zoom_wheel(modifier: MouseZoomModifier, mods: &Modifiers) -> bool {
    if mods.number_of_modifiers() != 1 {
        return false;
    }
    match modifier {
        MouseZoomModifier::Platform => mods.secondary(),
        MouseZoomModifier::Ctrl => mods.control,
        MouseZoomModifier::Alt => mods.alt,
        MouseZoomModifier::None => false,
    }
}

/// How many font-size steps a zoom event is worth, and what is left over for
/// the next one.
///
/// A wheel detent is a discrete click of intent, so it is one step whatever the
/// platform says it covers — macOS calls a single notch five lines, and five
/// points of font per notch would be unusable. A trackpad has no detents and
/// spends a flick over dozens of events, so those accumulate and only pay out
/// once the fingers have travelled [`ZOOM_SCROLL_LINES`].
fn zoom_scroll_steps(lines: f32, debt: f32, gesturing: bool) -> (i32, f32) {
    if !gesturing {
        let step = if lines > 0. {
            1
        } else if lines < 0. {
            -1
        } else {
            0
        };
        return (step, 0.);
    }
    let total = debt + lines;
    let steps = (total / ZOOM_SCROLL_LINES).trunc();
    (steps as i32, total - steps * ZOOM_SCROLL_LINES)
}

fn smooth_scroll_step(offset: usize, frac: f32, delta: f32, max: usize) -> (i32, f32) {
    let pos = (offset as f32 + frac + delta).clamp(0., max as f32);
    let new_offset = pos.floor();
    (new_offset as i32 - offset as i32, pos - new_offset)
}

/// Advance the in-flight scroll animation once per presented frame.
///
/// Registered from [`TerminalView::queue_scroll_anim`]: gpui runs the callback
/// immediately before the next frame is drawn, and it re-registers itself as
/// long as the animation lives. Stepping at frame time instead of on a
/// free-running timer keeps the decay steps locked to the monitor's vblank
/// cadence — a 16 ms timer drifting against a 16.67 ms vblank makes some
/// presented frames show twice the movement of their neighbours and others
/// none, which reads as stutter. Frame-aligned stepping shows every frame
/// exactly the ground it covered. The weak handle and the epoch guard make the
/// chain die quietly when the pane is closed or the animation is cancelled.
fn schedule_scroll_anim_frame(view: WeakEntity<TerminalView>, epoch: u64, window: &mut Window) {
    window.on_next_frame(move |window, cx| {
        let Some(view) = view.upgrade() else {
            return;
        };
        if view.update(cx, |view, cx| view.scroll_anim_frame(epoch, cx)) {
            schedule_scroll_anim_frame(view.downgrade(), epoch, window);
        }
    });
}

/// How much of `remaining` to consume this frame, and whether this is the last
/// one. Decay is scaled by the real elapsed time so a dropped frame covers the
/// ground it missed instead of stretching the animation out.
fn scroll_anim_step(remaining: f32, dt: std::time::Duration) -> (f32, bool) {
    if remaining.abs() <= SCROLL_ANIM_MIN {
        return (remaining, true);
    }
    let frames = (dt.as_secs_f32() / SCROLL_ANIM_FRAME.as_secs_f32()).clamp(0.1, 8.);
    let consumed = 1. - (1. - SCROLL_ANIM_SMOOTH).powf(frames);
    let step = remaining * consumed;
    if (remaining - step).abs() <= SCROLL_ANIM_MIN {
        (remaining, true)
    } else {
        (step, false)
    }
}

fn drag_scroll_step(overshoot: f32) -> i32 {
    let lines = overshoot.abs().ceil().clamp(1., 8.) as i32;
    if overshoot < 0. { -lines } else { lines }
}

#[cfg(test)]
mod tests {

    /// What the label ladder asks a pane: are you showing a name of your own,
    /// or still standing under the app's? (#740)
    #[test]
    fn a_pane_states_a_title_whenever_it_is_not_the_placeholder() {
        use super::stated_title;

        // Nothing has spoken — this is the pane a directory stands in for.
        assert_eq!(stated_title("tty7"), None);
        assert_eq!(stated_title("  tty7  "), None);
        assert_eq!(stated_title("   "), None);

        // A title from the program running in it.
        assert_eq!(stated_title("vim — main.rs"), Some("vim — main.rs"));
        assert_eq!(stated_title(" user@host:~/repo "), Some("user@host:~/repo"));
        // A default tty7 chose for the pane itself is a name, not the absence
        // of one: an SSH pane answers to its host (#438) and a workspace pane
        // to its workspace, and neither gives way to a directory.
        assert_eq!(stated_title("prod-web"), Some("prod-web"));
        // So does the state a finished pane is left showing.
        assert_eq!(
            stated_title("tty7 — process exited"),
            Some("tty7 — process exited")
        );
    }

    #[test]
    fn an_unfocused_input_caret_is_always_a_steady_outline() {
        use super::{InputCaretPaint, input_caret_paint};
        use crate::core::config::CursorStyle;

        for blink_on in [false, true] {
            for style in [CursorStyle::Bar, CursorStyle::Block, CursorStyle::Underline] {
                assert_eq!(
                    input_caret_paint(false, blink_on, style),
                    Some(InputCaretPaint::Outline),
                );
            }
        }
    }

    #[test]
    fn a_focused_input_caret_keeps_its_configured_shape_and_blink_phase() {
        use super::{InputCaretPaint, input_caret_paint};
        use crate::core::config::CursorStyle;

        assert_eq!(input_caret_paint(true, false, CursorStyle::Block), None);
        assert_eq!(
            input_caret_paint(true, true, CursorStyle::Bar),
            Some(InputCaretPaint::Bar),
        );
        assert_eq!(
            input_caret_paint(true, true, CursorStyle::Block),
            Some(InputCaretPaint::Block),
        );
        assert_eq!(
            input_caret_paint(true, true, CursorStyle::Underline),
            Some(InputCaretPaint::Underline),
        );
    }

    #[test]
    fn a_busy_command_name_undoes_the_shell_escaping() {
        use super::unescape_mark_text;
        // The integration escapes % and the four bytes that would break OSC
        // framing; everything else is the line as typed.
        assert_eq!(unescape_mark_text("printf '100%25'"), "printf '100%'");
        assert_eq!(unescape_mark_text("a%1Bb%07c%0Dd"), "abcd");
        assert_eq!(unescape_mark_text("one%0Atwo"), "one two");
        // A bare % the shell somehow left alone must survive rather than eat
        // the next two characters.
        assert_eq!(unescape_mark_text("50% off"), "50% off");
        assert_eq!(unescape_mark_text("cargo build"), "cargo build");
    }

    #[test]
    fn a_busy_command_name_stays_short_enough_to_read() {
        use super::{BUSY_COMMAND_MAX, clamp_command};
        assert_eq!(clamp_command("  sleep 300  "), "sleep 300");
        let long = "cargo ".repeat(40);
        let out = clamp_command(&long);
        assert!(out.ends_with('…'), "{out:?}");
        assert!(out.chars().count() <= BUSY_COMMAND_MAX + 1, "{out:?}");
        // No dangling space before the ellipsis.
        assert!(!out.contains(" …"), "{out:?}");
    }
    use super::{
        COMPLETION_MENU_MAX_W, LoopbackPlan, PortRoute, RawInput, SelectEndCopy, Typeahead,
        WheelRoute, clipboard_paths, compose_notification_title, cwd_is_on_host, display_width,
        link_path_style, loopback_plan, observe_typeahead_for_owner, typeahead_boundary,
    };
    use super::{SCROLL_ANIM_FRAME, scroll_anim_step};
    use super::{
        TitleSettle, files_cwd, local_path_for_pane, remote_paste_spec, settle_title,
        stages_clipboard_image, staging_cache, staging_dir_is_safe, wsl_path, wsl_share_distro,
        wsl_share_path,
    };
    use super::{
        before_input, description_budget, drag_scroll_step, elide, encode_mouse,
        expand_file_command_template, fallback_chain, fig_icon_emoji, fig_icon_glyph,
        focus_report_bytes, highlight_runs, input_cells, input_char_positions,
        input_overflow_shift, input_overlay_rows, input_start, menu_layout, paste_bytes,
        select_end_copy, should_show_context_menu, smooth_scroll_step, submit_bytes,
        trim_trailing_spaces, wheel_route, wrapped_click_index,
    };
    use super::{declare_zoomed, is_zoomed, zoom_menu_label};
    use alacritty_terminal::term::TermMode;
    use gpui::{ClipboardEntry, ClipboardItem, ExternalPaths, Modifiers};
    use gpui_component::IconName;
    use std::path::{Path, PathBuf};

    use crate::core::session::{RemoteTarget, WorkspaceId};
    use crate::daemon::protocol::RemoteKind;
    use crate::terminal::PaneWorkspace;

    /// #1142: a native SSH host pane runs tty7's prompt editor over the far
    /// shell, so the far shell's own history is never consulted — the
    /// editor's list is all ↑, Ctrl+R and the ghost suggestion have. That
    /// list has to be seeded from the far end's files, over the pane's own
    /// connection, the way a workspace pane's is.
    #[test]
    fn a_native_ssh_pane_seeds_its_history_from_the_far_end() {
        use super::{HistorySeedSource, history_seed_source};
        assert_eq!(
            history_seed_source(false, true, Some(RemoteKind::NativeSsh)),
            HistorySeedSource::PaneSftp,
        );
        // Inside a workspace, too: the connection is the pane's own either way.
        assert_eq!(
            history_seed_source(false, false, Some(RemoteKind::NativeSsh)),
            HistorySeedSource::PaneSftp,
        );
    }

    #[test]
    fn history_seeding_keeps_to_the_machine_the_scope_names() {
        use super::{HistorySeedSource, history_seed_source};
        // The workspace host's files, for the workspace host's own scope.
        assert_eq!(
            history_seed_source(false, false, None),
            HistorySeedSource::WorkspaceHost,
        );
        // A bare `ssh` onward, from here or from a workspace host: tty7 has no
        // connection to that box, and the files it can reach are another
        // machine's.
        for host_is_local in [true, false] {
            for kind in [RemoteKind::Ssh, RemoteKind::Wsl] {
                assert_eq!(
                    history_seed_source(false, host_is_local, Some(kind)),
                    HistorySeedSource::None,
                    "{kind:?}, host local: {host_is_local}",
                );
            }
        }
        // A local scope reads this machine's shells directly.
        assert_eq!(
            history_seed_source(true, true, None),
            HistorySeedSource::None,
        );
    }

    #[test]
    fn a_title_the_tab_already_shows_drops_the_one_that_was_waiting() {
        // The revert is what cancels a flash: the pane is told the title it is
        // already displaying, and the queued command name goes away with it.
        assert_eq!(
            settle_title("~/dev", true, "~/dev"),
            TitleSettle::Revert,
            "a revert cancels the pending title rather than queueing behind it"
        );
        assert_eq!(
            settle_title("~/dev", false, "~/dev"),
            TitleSettle::Revert,
            "and asks for no wait when there was nothing pending either"
        );
        // A second title while one is already waiting rides the wait in
        // flight; restarting it is what would let a title that keeps changing
        // put the tab's next update off forever.
        assert_eq!(settle_title("~/dev", true, "wget 40%"), TitleSettle::Queue);
        assert_eq!(
            settle_title("~/dev", false, "wget 1%"),
            TitleSettle::QueueAndWait
        );
    }

    #[test]
    fn a_spinner_frame_that_only_changes_the_status_mark_asks_for_no_repaint() {
        // An agent rewrites its title every few hundred milliseconds while it
        // works, and the tab never draws the mark, so none of these may wait
        // and repaint the whole window for the same label.
        assert_eq!(
            settle_title(
                "\u{25D0} fixing the switcher",
                false,
                "\u{25D1} fixing the switcher"
            ),
            TitleSettle::Revert
        );
        assert_eq!(
            settle_title(
                "\u{25D0} fixing the switcher",
                true,
                "\u{2733} fixing the switcher"
            ),
            TitleSettle::Revert,
            "and a frame that lands while another title waits drops it, as a revert does"
        );
        assert_eq!(
            settle_title(
                "\u{25D0} fixing the switcher",
                false,
                "\u{25D1} fixing the parser"
            ),
            TitleSettle::QueueAndWait,
            "a different title still lands"
        );
    }

    #[test]
    fn a_notification_title_keeps_at_most_two_segments() {
        let ws = || Some("tty7".to_string());
        assert_eq!(
            compose_notification_title(None, Some("build-box".into()), ws()),
            "build-box · tty7"
        );
        // An agent takes the machine's place rather than adding a third part.
        assert_eq!(
            compose_notification_title(Some("Claude".into()), Some("build-box".into()), ws()),
            "Claude · tty7"
        );
        // A local pane has no machine label; a nameless workspace has no name.
        assert_eq!(compose_notification_title(None, None, ws()), "tty7");
        assert_eq!(
            compose_notification_title(Some("Claude".into()), None, None),
            "Claude"
        );
        assert_eq!(compose_notification_title(None, None, None), "tty7");
    }

    #[test]
    fn alt_screen_exit_discards_the_boundary_input_before_recording_shell_text() {
        let mut typeahead = Typeahead::new();
        let mut last_blocked = true;
        typeahead.observe(RawInput::Text("stale"), false);

        observe_typeahead_for_owner(
            &mut typeahead,
            &mut last_blocked,
            RawInput::Key {
                key: "c",
                plain: false,
            },
            false,
        );
        assert_eq!(
            typeahead.drain(),
            None,
            "the Ctrl-C crossing TUI exit must not become a tainted shell record"
        );

        observe_typeahead_for_owner(
            &mut typeahead,
            &mut last_blocked,
            RawInput::Text("ls"),
            false,
        );
        assert_eq!(typeahead.drain(), Some("ls".to_string()));
    }

    #[test]
    fn agent_interrupt_discards_typeahead_without_an_alt_screen_transition() {
        let mut typeahead = Typeahead::new();
        let mut last_blocked = false;
        typeahead.observe(RawInput::Text("agent input"), false);
        typeahead.observe(
            RawInput::Key {
                key: "up",
                plain: true,
            },
            false,
        );

        observe_typeahead_for_owner(
            &mut typeahead,
            &mut last_blocked,
            RawInput::Interrupt,
            false,
        );
        assert_eq!(
            typeahead.drain(),
            None,
            "Ctrl-C must cancel a stable non-ALT_SCREEN agent gap"
        );

        observe_typeahead_for_owner(
            &mut typeahead,
            &mut last_blocked,
            RawInput::Text("ls"),
            false,
        );
        assert_eq!(typeahead.drain(), Some("ls".to_string()));
    }

    #[test]
    fn known_agent_input_is_discarded_at_both_ownership_boundaries() {
        let mut typeahead = Typeahead::new();
        let mut last_blocked = false;
        typeahead.observe(RawInput::Text("stale shell gap"), false);

        observe_typeahead_for_owner(
            &mut typeahead,
            &mut last_blocked,
            RawInput::Text("agent input"),
            true,
        );
        observe_typeahead_for_owner(
            &mut typeahead,
            &mut last_blocked,
            RawInput::Key {
                key: "up",
                plain: true,
            },
            true,
        );
        assert_eq!(typeahead.drain(), None);

        observe_typeahead_for_owner(
            &mut typeahead,
            &mut last_blocked,
            RawInput::Text("boundary input"),
            false,
        );
        assert_eq!(typeahead.drain(), None);

        observe_typeahead_for_owner(
            &mut typeahead,
            &mut last_blocked,
            RawInput::Text("ls"),
            false,
        );
        assert_eq!(typeahead.drain(), Some("ls".to_string()));
    }

    #[test]
    fn ctrl_c_and_ctrl_d_discard_foreground_typeahead() {
        let ctrl = Modifiers {
            control: true,
            ..Default::default()
        };
        assert!(matches!(
            typeahead_boundary("c", &ctrl),
            Some(RawInput::Interrupt)
        ));
        assert!(matches!(
            typeahead_boundary("d", &ctrl),
            Some(RawInput::EndOfInput)
        ));
        assert!(typeahead_boundary("u", &ctrl).is_none());

        let ctrl_alt = Modifiers {
            control: true,
            alt: true,
            ..Default::default()
        };
        assert!(typeahead_boundary("c", &ctrl_alt).is_none());
        assert!(typeahead_boundary("d", &ctrl_alt).is_none());
    }

    fn ws(target: RemoteTarget, with_spec: bool) -> PaneWorkspace {
        PaneWorkspace {
            workspace: WorkspaceId::new(),
            target,
            spec: with_spec.then(|| {
                Box::new(
                    serde_json::from_str(
                        r#"{"host":"dev.box","port":22,"user":"me","auth_mode":"auto"}"#,
                    )
                    .unwrap(),
                )
            }),
            label: None,
            resize_echo: false,
            size_lease: false,
        }
    }

    #[test]
    fn local_pane_opens_localhost_directly() {
        assert_eq!(loopback_plan(true, None, None, 1), LoopbackPlan::Direct);
    }

    #[test]
    fn ssh_pane_forwards_on_the_pane() {
        assert_eq!(
            loopback_plan(true, None, Some(RemoteKind::NativeSsh), 7),
            LoopbackPlan::ForwardOnPane(7)
        );
        assert_eq!(
            loopback_plan(true, None, Some(RemoteKind::Wsl), 7),
            LoopbackPlan::Direct
        );
    }

    #[test]
    fn remote_workspace_pane_forwards_on_the_workspace() {
        let w = ws(RemoteTarget::direct("me", "dev.box", 22), true);
        assert_eq!(
            loopback_plan(true, Some(&w), None, 7),
            LoopbackPlan::ForwardOnWorkspace(Box::new(w.clone())),
            "no RemoteContext, but still forwarded"
        );
        assert_eq!(
            loopback_plan(true, Some(&w), Some(RemoteKind::NativeSsh), 7),
            LoopbackPlan::ForwardOnWorkspace(Box::new(w))
        );
    }

    /// What the Ports list asks about every listener it found. The middle
    /// case is the one that matters: a remote pane's port is not unreachable,
    /// it is one forward away.
    #[test]
    fn a_remote_port_is_a_forward_away_rather_than_out_of_reach() {
        use super::port_route_of;
        assert_eq!(
            port_route_of(&LoopbackPlan::ForwardOnPane(7), false),
            PortRoute::Forward
        );
        assert_eq!(
            port_route_of(&LoopbackPlan::NoForwardNeeded, false),
            PortRoute::Direct,
            "WSL serves onto this machine's own loopback"
        );
        assert_eq!(
            port_route_of(&LoopbackPlan::Direct, true),
            PortRoute::Direct,
            "this machine's ports open with no help"
        );
        assert_eq!(
            port_route_of(&LoopbackPlan::Direct, false),
            PortRoute::Blocked,
            "another machine's port with forwarding turned off is not ours to \
             open — opening it here would reach some unrelated local service"
        );
    }

    #[test]
    fn wsl_workspace_needs_no_forward() {
        let w = ws(
            RemoteTarget::Wsl {
                distro: "Ubuntu".into(),
            },
            false,
        );
        assert_eq!(
            loopback_plan(true, Some(&w), None, 7),
            LoopbackPlan::NoForwardNeeded
        );
    }

    #[test]
    fn workspace_without_a_spec_does_not_forward() {
        let w = ws(RemoteTarget::direct("me", "dev.box", 22), false);
        assert_eq!(loopback_plan(true, Some(&w), None, 7), LoopbackPlan::Direct);
    }

    /// The SSH user a paste would be uploaded for, or `None` when the pane
    /// keeps the local-path behavior.
    fn remote_paste_user<'a>(
        workspace: Option<&'a crate::terminal::PaneWorkspace>,
        ssh_spec: Option<&'a crate::daemon::protocol::NativeSshSpec>,
    ) -> Option<&'a str> {
        remote_paste_spec(workspace, ssh_spec).map(|s| s.user.as_str())
    }

    fn native_spec() -> crate::daemon::protocol::NativeSshSpec {
        serde_json::from_str(r#"{"host":"dev.box","port":22,"user":"me","auth_mode":"auto"}"#)
            .unwrap()
    }

    #[test]
    fn local_pane_pastes_the_local_image_path() {
        assert_eq!(remote_paste_user(None, None), None);
    }

    #[test]
    fn ssh_workspace_panes_upload_images_for_the_ssh_user() {
        let w = ws(RemoteTarget::direct("me", "dev.box", 22), true);
        assert_eq!(remote_paste_user(Some(&w), None), Some("me"));
    }

    #[test]
    fn standalone_ssh_panes_upload_images_for_the_ssh_user() {
        let spec = native_spec();
        assert_eq!(remote_paste_user(None, Some(&spec)), Some("me"));
    }

    fn wsl_context(distro: &str) -> crate::daemon::protocol::RemoteContext {
        crate::daemon::protocol::RemoteContext {
            kind: RemoteKind::Wsl,
            argv: Vec::new(),
            target: distro.to_string(),
        }
    }

    #[test]
    fn a_wsl_exe_pane_on_this_machine_completes_over_its_own_share() {
        assert_eq!(
            wsl_share_distro(Some(&wsl_context("Ubuntu-24.04")), None, true),
            Some("Ubuntu-24.04".to_string())
        );
    }

    /// The same pane on a remote machine reaches that machine's distro, which
    /// no share here can list.
    #[test]
    fn a_remote_hosts_wsl_exe_pane_leaves_tab_to_the_shell() {
        assert_eq!(
            wsl_share_distro(Some(&wsl_context("Ubuntu-24.04")), None, false),
            None
        );
    }

    /// A WSL workspace's panes are served by the daemon inside the distro, so
    /// their host is never `LOCAL` — and the distro is still on this machine.
    #[test]
    fn a_wsl_workspace_pane_completes_over_the_share_its_target_names() {
        let w = ws(
            RemoteTarget::Wsl {
                distro: "Ubuntu-24.04".into(),
            },
            false,
        );
        assert_eq!(
            wsl_share_distro(None, Some(&w), false),
            Some("Ubuntu-24.04".to_string())
        );
    }

    #[test]
    fn panes_with_no_distro_of_their_own_have_no_share() {
        let ssh = ws(RemoteTarget::direct("me", "dev.box", 22), true);
        assert_eq!(wsl_share_distro(None, Some(&ssh), false), None);
        assert_eq!(wsl_share_distro(None, None, true), None);
    }

    #[test]
    fn wsl_and_specless_workspaces_keep_the_local_image_path() {
        let wsl = ws(
            RemoteTarget::Wsl {
                distro: "Ubuntu".into(),
            },
            false,
        );
        assert_eq!(remote_paste_user(Some(&wsl), None), None);
        let bare = ws(RemoteTarget::direct("me", "dev.box", 22), false);
        assert_eq!(remote_paste_user(Some(&bare), None), None);
    }

    #[test]
    fn a_staging_dir_is_only_safe_when_it_is_a_private_directory_we_own() {
        use crate::daemon::protocol::SftpEntryKind;
        // `chmod 0700` succeeded and the mode came back as asked: ours.
        assert!(staging_dir_is_safe(
            false,
            Some(SftpEntryKind::Dir),
            0o040700
        ));
        // A mode anyone else can enter is one anyone else can read pastes from.
        assert!(!staging_dir_is_safe(
            false,
            Some(SftpEntryKind::Dir),
            0o040755
        ));
        assert!(!staging_dir_is_safe(
            false,
            Some(SftpEntryKind::Dir),
            0o040701
        ));
        // Sticky/setgid bits mean someone else set the terms.
        assert!(!staging_dir_is_safe(
            false,
            Some(SftpEntryKind::Dir),
            0o041700
        ));
        // A symlink is judged by its target by `stat`, so refuse it outright.
        assert!(!staging_dir_is_safe(
            true,
            Some(SftpEntryKind::Dir),
            0o040700
        ));
        // A file (or a path that vanished) is not a staging dir.
        assert!(!staging_dir_is_safe(
            false,
            Some(SftpEntryKind::File),
            0o100700
        ));
        assert!(!staging_dir_is_safe(false, None, 0o040700));
    }

    #[test]
    fn a_remote_pane_stages_its_clipboard_image_on_every_platform() {
        // The SYN path leans on the agent sharing a clipboard with the pane,
        // which a remote agent never does — it reads the clipboard of the host
        // it runs on, and this machine's screenshot is not in it.
        assert!(
            stages_clipboard_image(true),
            "a remote agent cannot see this machine's clipboard"
        );
        // Locally the platform decides: macOS hands the agent the clipboard
        // itself, which is higher fidelity than a staged file.
        assert_eq!(
            stages_clipboard_image(false),
            cfg!(not(target_os = "macos"))
        );
    }

    /// A pane restored by attaching to its id carries no copy of the spec that
    /// dialled the host. The daemon still has one, and still refuses a write
    /// the profile forbids — so a missing copy here is not a verdict.
    #[test]
    fn a_pane_without_its_own_spec_defers_to_the_daemons_verdict() {
        let mut spec: crate::daemon::protocol::NativeSshSpec = serde_json::from_str(
            r#"{"host":"build-box","port":22,"user":"me","auth_mode":"auto"}"#,
        )
        .unwrap();
        assert!(!super::allows_remote_clipboard_write(None, Some(&spec)));
        spec.remote_clipboard_write = true;
        assert!(super::allows_remote_clipboard_write(None, Some(&spec)));
        assert!(super::allows_remote_clipboard_write(None, None));
    }

    #[test]
    fn remote_clipboard_images_must_match_their_declared_mime() {
        let pixel = image::RgbaImage::from_pixel(1, 1, image::Rgba([4, 5, 6, 255]));
        let mut png = Vec::new();
        image::DynamicImage::ImageRgba8(pixel)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();

        let valid = tty7_core::core::clipboard::ClipboardWrite {
            mime: "image/png".into(),
            data: png.clone(),
            id: None,
        };
        assert!(super::validate_remote_clipboard_image(valid).is_ok());

        let mismatched = tty7_core::core::clipboard::ClipboardWrite {
            mime: "image/jpeg".into(),
            data: png,
            id: None,
        };
        assert!(super::validate_remote_clipboard_image(mismatched).is_err());
    }

    #[test]
    fn a_wsl_pane_gets_the_automount_path_not_the_windows_one() {
        // The staged file really is on the pane's own disk — only its name
        // differs — so this is a rewrite, not an upload.
        assert_eq!(
            local_path_for_pane(
                r"C:\Users\me\AppData\Local\Temp\tty7-clipboard\paste-1.png",
                true
            ),
            "/mnt/c/Users/me/AppData/Local/Temp/tty7-clipboard/paste-1.png"
        );
        assert_eq!(wsl_path(r"D:\x\y.png").as_deref(), Some("/mnt/d/x/y.png"));

        // No automount mapping: the Windows path at least says where it went.
        let unc = r"\\server\share\paste-1.png";
        assert_eq!(wsl_path(unc), None);
        assert_eq!(local_path_for_pane(unc, true), unc);
        // Drive-relative, not absolute — `C:x` means "x under C:'s cwd".
        assert_eq!(wsl_path(r"C:paste-1.png"), None);

        // Every other pane keeps the path exactly as staged.
        assert_eq!(
            local_path_for_pane("/tmp/tty7-clipboard/paste-1.png", false),
            "/tmp/tty7-clipboard/paste-1.png"
        );
        assert_eq!(
            local_path_for_pane(r"C:\Temp\paste-1.png", false),
            r"C:\Temp\paste-1.png"
        );
    }

    #[test]
    fn a_wsl_cwd_gets_a_windows_spelling_the_completion_engine_can_list() {
        let share = |posix: &str| wsl_share_path("Ubuntu-24.04", posix);

        // A distro-native path goes through the share.
        assert_eq!(
            share("/home/me/repo"),
            Some(PathBuf::from(r"\\wsl$\Ubuntu-24.04\home\me\repo"))
        );
        assert_eq!(share("/"), Some(PathBuf::from(r"\\wsl$\Ubuntu-24.04\")));

        // The automount stays on the share too: a drive-spelled cwd would
        // send an absolute word (`ls /etc<Tab>`) to `C:\etc` instead of the
        // distro's /etc, because a rooted word completes against its cwd's
        // path prefix.
        assert_eq!(
            share("/mnt/c/Users/me"),
            Some(PathBuf::from(r"\\wsl$\Ubuntu-24.04\mnt\c\Users\me"))
        );

        // No absolute POSIX path, no translation — and a distro name that
        // could break out of the share is refused outright.
        assert_eq!(share("relative/path"), None);
        assert_eq!(wsl_share_path("", "/home/me"), None);
        assert_eq!(wsl_share_path(r"evil\distro", "/home/me"), None);
        assert_eq!(wsl_share_path("evil/distro", "/home/me"), None);
    }

    /// #896: the Files panel handed a WSL pane's `/home/me` to the local
    /// `read_dir`, which on Windows is `C:\home\me`. The share is the only
    /// spelling this machine can list — and drops into the tree land there too.
    #[test]
    fn a_wsl_panes_files_root_goes_through_its_distros_share() {
        assert_eq!(
            files_cwd(None, Some("Ubuntu"), Some(PathBuf::from("/home/me/repo"))),
            Some(PathBuf::from(r"\\wsl$\Ubuntu\home\me\repo"))
        );
        assert_eq!(
            files_cwd(None, Some("Ubuntu"), Some(PathBuf::from("/mnt/c/Users/me"))),
            Some(PathBuf::from(r"\\wsl$\Ubuntu\mnt\c\Users\me"))
        );
    }

    /// A cwd the host resolves itself — a local shell, a workspace pane on its
    /// own server, a WSL workspace's distro daemon — is never rewritten.
    #[test]
    fn a_cwd_on_the_panes_own_host_roots_the_tree_as_is() {
        let native = Some(PathBuf::from("/home/me/repo"));
        assert_eq!(files_cwd(native.clone(), None, None), native);
        assert_eq!(
            files_cwd(
                native.clone(),
                Some("Ubuntu"),
                Some(PathBuf::from("/elsewhere"))
            ),
            native
        );
    }

    /// wsl.exe's own cwd on the Windows side is already a local path.
    #[test]
    fn a_wsl_pane_with_a_windows_cwd_keeps_it() {
        assert_eq!(
            files_cwd(None, Some("Ubuntu"), Some(PathBuf::from(r"C:\Users\me"))),
            Some(PathBuf::from(r"C:\Users\me"))
        );
    }

    /// No host spelling and no local distro — a shell ssh'd onward, or a WSL
    /// pane whose distro could not be named — roots nothing rather than a
    /// path the tree could only fail to read.
    #[test]
    fn a_cwd_no_host_can_read_roots_nothing() {
        assert_eq!(files_cwd(None, None, Some(PathBuf::from("/home/me"))), None);
        assert_eq!(
            files_cwd(None, Some(""), Some(PathBuf::from("/home/me"))),
            None
        );
        assert_eq!(files_cwd(None, Some("Ubuntu"), None), None);
    }

    #[test]
    fn a_failed_staging_preparation_is_retried_rather_than_latched() {
        assert_eq!(
            staging_cache(&Ok("/home/me/.cache/tty7/clipboard".to_string())),
            Some("/home/me/.cache/tty7/clipboard".to_string())
        );
        // Nothing was created, so the next paste must try again instead of
        // handing out a path under a directory that does not exist.
        assert_eq!(staging_cache(&Err("link is down".to_string())), None);
    }

    #[test]
    fn staged_images_land_under_the_remote_users_own_home() {
        let mut dir = "/home/me".to_string();
        for component in super::REMOTE_CLIPBOARD_PATH {
            dir = crate::daemon::ssh::sftp::remote_join(&dir, component);
        }
        assert_eq!(dir, "/home/me/.cache/tty7/clipboard");
        assert!(
            !dir.starts_with("/tmp"),
            "a world-writable staging dir is exactly what this avoids"
        );
        assert_eq!(super::REMOTE_CLIPBOARD_MODE, 0o700);
    }

    #[test]
    fn the_pasted_image_name_stands_alone_as_a_remote_path_component() {
        use crate::daemon::ssh::sftp::safe_local_name;
        use gpui::{Image, ImageFormat};

        let pixel = image::RgbaImage::from_pixel(1, 1, image::Rgba([4, 5, 6, 255]));
        let mut png = Vec::new();
        image::DynamicImage::ImageRgba8(pixel)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let path = super::write_clipboard_image(&Image::from_bytes(ImageFormat::Png, png)).unwrap();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        assert!(safe_local_name(&name), "{name} must not traverse or nest");
    }

    #[test]
    fn the_off_switch_disables_every_route() {
        let w = ws(RemoteTarget::direct("me", "dev.box", 22), true);
        assert_eq!(
            loopback_plan(false, Some(&w), None, 7),
            LoopbackPlan::Direct
        );
        assert_eq!(
            loopback_plan(false, None, Some(RemoteKind::NativeSsh), 7),
            LoopbackPlan::Direct
        );
    }

    #[test]
    fn file_command_template_substitutes_path_line_and_column() {
        let argv = expand_file_command_template(
            "herdr edit {path} --line={line} --column={column}",
            Path::new("/tmp/foo.rs"),
            Some(42),
            Some(7),
        );
        assert_eq!(
            argv,
            vec!["herdr", "edit", "/tmp/foo.rs", "--line=42", "--column=7",]
        );
    }

    #[test]
    fn file_command_template_drops_tokens_for_absent_values() {
        let argv = expand_file_command_template(
            "herdr edit {path} --line={line} --column={column}",
            Path::new("/tmp/foo.rs"),
            None,
            None,
        );
        assert_eq!(argv, vec!["herdr", "edit", "/tmp/foo.rs"]);

        let argv = expand_file_command_template(
            "herdr edit {path} --line={line} --column={column}",
            Path::new("/tmp/foo.rs"),
            Some(42),
            None,
        );
        assert_eq!(argv, vec!["herdr", "edit", "/tmp/foo.rs", "--line=42"]);
    }

    #[test]
    fn file_command_template_keeps_path_only_token_and_unknown_placeholder() {
        let argv = expand_file_command_template(
            "code --goto {path}:{line} {other}",
            Path::new("/tmp/foo.rs"),
            None,
            None,
        );
        assert_eq!(argv, vec!["code", "--goto", "{other}"]);
    }

    /// #542's contract: a failed open is an `Err` the click site can toast,
    /// not a line in a logfile nobody is watching.
    #[test]
    fn a_file_command_that_cannot_spawn_comes_back_as_an_error() {
        let path = Path::new("/tmp/wherever.rs");
        // The binary does not exist, so the spawn itself fails.
        assert!(super::run_file_command("tty7-no-such-binary {path}", path, None, None).is_err());
        // A template whose tokens all expand to nothing is a config error,
        // not a silent no-op.
        assert!(super::run_file_command("{line}", path, None, None).is_err());
    }

    #[test]
    fn clipboard_image_transcodes_bmp_to_png_and_passes_png_through() {
        use gpui::{Image, ImageFormat};

        let pixel = image::RgbaImage::from_pixel(1, 1, image::Rgba([1, 2, 3, 255]));
        let mut bmp = Vec::new();
        image::DynamicImage::ImageRgba8(pixel)
            .write_to(&mut std::io::Cursor::new(&mut bmp), image::ImageFormat::Bmp)
            .unwrap();
        let path = super::write_clipboard_image(&Image::from_bytes(ImageFormat::Bmp, bmp)).unwrap();
        assert_eq!(path.extension().unwrap(), "png");
        assert_eq!(&std::fs::read(&path).unwrap()[..8], b"\x89PNG\r\n\x1a\n");

        let png = std::fs::read(&path).unwrap();
        let out = super::write_clipboard_image(&Image::from_bytes(ImageFormat::Png, png.clone()))
            .unwrap();
        assert_eq!(out.extension().unwrap(), "png");
        assert_eq!(std::fs::read(&out).unwrap(), png);
    }

    /// A macOS screenshot reaches the pasteboard as TIFF, which agent vision
    /// rejects the same way it rejects a Windows BMP. The transcode depends on
    /// `image`'s TIFF decoder being compiled in — without it this fails at
    /// runtime by quietly staging nothing, which reads as "paste did nothing".
    #[test]
    fn a_macos_tiff_screenshot_is_staged_as_png() {
        use gpui::{Image, ImageFormat};

        let pixel = image::RgbaImage::from_pixel(1, 1, image::Rgba([4, 5, 6, 255]));
        let mut tiff = Vec::new();
        image::DynamicImage::ImageRgba8(pixel)
            .write_to(
                &mut std::io::Cursor::new(&mut tiff),
                image::ImageFormat::Tiff,
            )
            .unwrap();
        let path =
            super::write_clipboard_image(&Image::from_bytes(ImageFormat::Tiff, tiff)).unwrap();
        assert_eq!(path.extension().unwrap(), "png");
        assert_eq!(&std::fs::read(&path).unwrap()[..8], b"\x89PNG\r\n\x1a\n");
    }

    #[test]
    fn fallback_chain_pins_bundled_hack_last() {
        let configured = vec!["Menlo".to_string(), "Apple Color Emoji".to_string()];

        let chain = fallback_chain("JetBrains Mono", &configured);
        assert_eq!(chain[..2], ["Menlo", "Apple Color Emoji"]);
        assert_eq!(chain.last().unwrap(), "Hack");

        let chain = fallback_chain("Hack", &configured);
        assert_eq!(chain[..2], ["Menlo", "Apple Color Emoji"]);
        assert!(!chain.iter().any(|f| f == "Hack"));

        let with_hack = vec!["Hack".to_string(), "Menlo".to_string()];
        let chain = fallback_chain("SF Mono", &with_hack);
        assert_eq!(chain[..2], ["Hack", "Menlo"]);

        assert_eq!(
            fallback_chain("Hack Nerd Font", &[]).last().unwrap(),
            "Hack",
            "a Hack-prefixed family name must not suppress the bundled anchor"
        );
    }

    #[test]
    fn apply_fallback_chain_reaches_every_face_a_view_has() {
        // Bold and italic are the ones at risk: they hold a copy taken off the
        // regular face when `alt_font` built them, so a rebuild that wrote only
        // the regular face would strand them on the chain it replaced.
        let mut font = gpui::font("Hack");
        let mut bold = Some(gpui::font("Hack Bold"));
        let mut italic = Some(gpui::font("Hack Italic"));

        super::apply_fallback_chain(vec!["Menlo".to_string()], &mut font, &mut bold, &mut italic);

        for face in [&font, bold.as_ref().unwrap(), italic.as_ref().unwrap()] {
            assert_eq!(face.fallbacks.as_ref().unwrap().fallback_list(), ["Menlo"]);
        }

        // Neither is configured by default, and a view carries `None` for one
        // it was never given.
        let (mut none_bold, mut none_italic) = (None, None);
        super::apply_fallback_chain(
            vec!["Menlo".to_string()],
            &mut font,
            &mut none_bold,
            &mut none_italic,
        );
        assert_eq!(font.fallbacks.unwrap().fallback_list(), ["Menlo"]);
    }

    #[test]
    fn fallback_chain_appends_platform_stock_faces() {
        let stock = crate::core::config::platform_last_resort_fallbacks();
        assert!(!stock.is_empty(), "every platform needs a CJK last resort");

        let legacy = vec![
            "Menlo".to_string(),
            "Hasklug Nerd Font Mono".to_string(),
            "Maple Mono NF CN".to_string(),
            "Apple Color Emoji".to_string(),
        ];
        let chain = fallback_chain("Hack", &legacy);
        for name in stock {
            assert!(
                chain.iter().any(|f| f == name),
                "{name} missing from repaired chain {chain:?}"
            );
        }

        assert_eq!(chain[..legacy.len()], legacy[..]);

        let explicit = vec![stock[0].to_string()];
        let chain = fallback_chain("Hack", &explicit);
        assert_eq!(
            chain.iter().filter(|f| *f == stock[0]).count(),
            1,
            "stock face duplicated in {chain:?}"
        );

        assert!(!fallback_chain(stock[0], &[]).iter().any(|f| f == stock[0]));
    }

    #[test]
    fn wheel_routes_by_negotiated_mode_with_reporting_first() {
        let mouse = TermMode::MOUSE_REPORT_CLICK;
        assert_eq!(
            wheel_route(mouse, false, true),
            WheelRoute::Report { base: 64 }
        );
        assert_eq!(
            wheel_route(mouse, false, false),
            WheelRoute::Report { base: 65 }
        );

        let alt = TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL;
        assert_eq!(
            wheel_route(alt, false, true),
            WheelRoute::Arrows { seq: b"\x1b[A" }
        );
        assert_eq!(
            wheel_route(alt, false, false),
            WheelRoute::Arrows { seq: b"\x1b[B" }
        );
        assert_eq!(
            wheel_route(alt | TermMode::APP_CURSOR, false, true),
            WheelRoute::Arrows { seq: b"\x1bOA" }
        );
        assert_eq!(
            wheel_route(alt | TermMode::APP_CURSOR, false, false),
            WheelRoute::Arrows { seq: b"\x1bOB" }
        );

        assert_eq!(
            wheel_route(mouse | alt, false, true),
            WheelRoute::Report { base: 64 }
        );

        assert_eq!(
            wheel_route(TermMode::empty(), false, true),
            WheelRoute::Scrollback
        );
    }

    #[test]
    fn wheel_ignores_alternate_scroll_outside_the_alt_screen() {
        assert_eq!(
            wheel_route(TermMode::ALTERNATE_SCROLL, false, true),
            WheelRoute::Scrollback
        );
    }

    #[test]
    fn shift_wheel_always_scrolls_the_local_scrollback() {
        let everything = TermMode::MOUSE_MOTION
            | TermMode::ALT_SCREEN
            | TermMode::ALTERNATE_SCROLL
            | TermMode::APP_CURSOR;
        assert_eq!(wheel_route(everything, true, true), WheelRoute::Scrollback);
        assert_eq!(wheel_route(everything, true, false), WheelRoute::Scrollback);
    }

    #[test]
    fn right_click_opens_the_host_menu_when_the_app_is_not_reporting_mouse() {
        assert!(should_show_context_menu(false, false));
        assert!(should_show_context_menu(false, true));
    }

    #[test]
    fn right_click_belongs_to_the_app_while_mouse_reporting_is_active() {
        assert!(
            !should_show_context_menu(true, false),
            "an unmodified right-click in mouse mode is the application's event, \
             so tty7 must not also pop its own menu over it"
        );
    }

    #[test]
    fn shift_right_click_stays_the_escape_hatch_in_mouse_mode() {
        assert!(
            should_show_context_menu(true, true),
            "Shift is the documented way to reach tty7's own menu inside a \
             mouse-reporting TUI"
        );
    }

    #[test]
    fn the_zoom_row_names_what_clicking_it_does() {
        use crate::ui::i18n::L10nKey;
        assert_eq!(zoom_menu_label(false), L10nKey::AppMenuZoomPane);
        assert_eq!(zoom_menu_label(true), L10nKey::AppMenuUnzoomPane);
    }

    /// Each window declares its own zoom; one window's frame never clears
    /// another's, and un-zooming takes the declaration away again.
    #[gpui::test]
    fn the_zoom_registry_answers_per_window(cx: &mut gpui::TestAppContext) {
        use gpui::{AppContext as _, EntityId};
        cx.update(|cx| {
            let ids: Vec<EntityId> = (0..4).map(|_| cx.new(|_| ()).entity_id()).collect();
            let (app_a, app_b, pane_a, pane_b) = (ids[0], ids[1], ids[2], ids[3]);

            assert!(!is_zoomed(cx, pane_a), "nothing declared yet");

            declare_zoomed(cx, app_a, Some(pane_a));
            declare_zoomed(cx, app_b, Some(pane_b));
            assert!(is_zoomed(cx, pane_a) && is_zoomed(cx, pane_b));

            declare_zoomed(cx, app_b, None);
            assert!(is_zoomed(cx, pane_a), "window b's frame leaves a's zoom");
            assert!(!is_zoomed(cx, pane_b), "un-zooming clears the declaration");

            declare_zoomed(cx, app_a, None);
            assert!(!is_zoomed(cx, pane_a));
        });
    }

    #[test]
    fn context_menu_and_mouse_report_never_fire_for_the_same_click() {
        // The render-time menu gate and the mouse-down forwarder in
        // `TerminalElement` read the same predicate from opposite sides, so
        // every (mouse_mode, shift) pair must land in exactly one of them.
        for mouse_mode in [false, true] {
            for shift in [false, true] {
                let menu = should_show_context_menu(mouse_mode, shift);
                let reported = mouse_mode && !shift;
                assert_ne!(
                    menu, reported,
                    "mouse_mode={mouse_mode} shift={shift} must route to exactly one consumer"
                );
            }
        }
    }

    #[test]
    fn copy_on_select_copies_the_buffer_the_gesture_touched() {
        assert_eq!(select_end_copy(false, true, false), SelectEndCopy::None);
        assert_eq!(select_end_copy(false, false, true), SelectEndCopy::None);

        assert_eq!(select_end_copy(true, true, false), SelectEndCopy::Grid);
        assert_eq!(select_end_copy(true, false, true), SelectEndCopy::Editor);

        assert_eq!(select_end_copy(true, false, false), SelectEndCopy::None);

        assert_eq!(select_end_copy(true, true, true), SelectEndCopy::Grid);
    }

    #[test]
    fn sgr_mouse_reports_one_based_decimal_with_modifier_bits() {
        let plain = Modifiers::default();
        assert_eq!(
            encode_mouse(true, 0, &plain, 4, 8, true).unwrap(),
            b"\x1b[<0;5;9M".to_vec()
        );
        assert_eq!(
            encode_mouse(true, 2, &plain, 4, 8, false).unwrap(),
            b"\x1b[<2;5;9m".to_vec()
        );
        let all = Modifiers {
            shift: true,
            alt: true,
            control: true,
            ..Modifiers::default()
        };
        assert_eq!(
            encode_mouse(true, 0, &all, 0, 0, true).unwrap(),
            b"\x1b[<28;1;1M".to_vec()
        );
        assert_eq!(
            encode_mouse(true, 64, &plain, 10, 3, true).unwrap(),
            b"\x1b[<64;11;4M".to_vec()
        );
        assert_eq!(
            encode_mouse(true, 35, &plain, 1, 1, true).unwrap(),
            b"\x1b[<35;2;2M".to_vec()
        );
    }

    #[test]
    fn sgr_mouse_has_no_coordinate_cap() {
        let plain = Modifiers::default();
        assert_eq!(
            encode_mouse(true, 0, &plain, 500, 300, true).unwrap(),
            b"\x1b[<0;501;301M".to_vec()
        );
    }

    #[test]
    fn x10_mouse_packs_bytes_and_drops_button_on_release() {
        let plain = Modifiers::default();
        assert_eq!(
            encode_mouse(false, 0, &plain, 4, 8, true).unwrap(),
            vec![0x1b, b'[', b'M', 32, 32 + 1 + 4, 32 + 1 + 8]
        );
        assert_eq!(
            encode_mouse(false, 2, &plain, 4, 8, false).unwrap(),
            vec![0x1b, b'[', b'M', 32 + 3, 32 + 1 + 4, 32 + 1 + 8]
        );
        let ctrl = Modifiers {
            control: true,
            ..Modifiers::default()
        };
        assert_eq!(
            encode_mouse(false, 1, &ctrl, 0, 0, true).unwrap(),
            vec![0x1b, b'[', b'M', 32 + 1 + 16, 33, 33]
        );
    }

    #[test]
    fn x10_mouse_drops_out_of_range_coordinates_whole() {
        let plain = Modifiers::default();
        assert!(encode_mouse(false, 0, &plain, 223, 0, true).is_none());
        assert!(encode_mouse(false, 0, &plain, 0, 223, true).is_none());
        let last = encode_mouse(false, 0, &plain, 222, 222, true).unwrap();
        assert_eq!(&last[4..], &[255, 255]);
    }

    #[test]
    fn fig_icon_emoji_takes_bare_emoji_and_template_badge_only() {
        assert_eq!(fig_icon_emoji("⚙️"), Some("⚙️"));
        assert_eq!(
            fig_icon_emoji("fig://template?color=2ecc71&badge=🔥"),
            Some("🔥")
        );
        assert_eq!(fig_icon_emoji("fig://icon?type=git"), None);
        assert_eq!(fig_icon_emoji("fig://template?color=2ecc71"), None);
        assert_eq!(fig_icon_emoji(""), None);
    }

    #[test]
    fn fig_icon_glyph_maps_known_types_and_falls_back_otherwise() {
        assert!(matches!(
            fig_icon_glyph("fig://icon?type=folder"),
            Some(IconName::Folder)
        ));
        assert!(matches!(
            fig_icon_glyph("fig://icon?type=file"),
            Some(IconName::File)
        ));
        assert!(matches!(
            fig_icon_glyph("fig://icon?type=git"),
            Some(IconName::Github)
        ));
        assert!(fig_icon_glyph("fig://icon?type=docker").is_none());
        assert!(fig_icon_glyph("⚙️").is_none());
    }

    #[test]
    fn focus_reports_only_when_the_app_opted_in() {
        assert_eq!(focus_report_bytes(TermMode::empty(), true), None);
        assert_eq!(focus_report_bytes(TermMode::empty(), false), None);
        let mode = TermMode::FOCUS_IN_OUT;
        assert_eq!(focus_report_bytes(mode, true), Some(b"\x1b[I".as_slice()));
        assert_eq!(focus_report_bytes(mode, false), Some(b"\x1b[O".as_slice()));
        assert_eq!(focus_report_bytes(TermMode::MOUSE_MOTION, true), None);
    }

    #[test]
    fn smooth_scroll_step_accumulates_and_clamps() {
        assert_eq!(smooth_scroll_step(0, 0.0, 0.4, 100), (0, 0.4));
        let (jump, frac) = smooth_scroll_step(0, 0.4, 0.8, 100);
        assert_eq!(jump, 1);
        assert!((frac - 0.2).abs() < 1e-4);
        let (jump, frac) = smooth_scroll_step(5, 0.2, -0.5, 100);
        assert_eq!(jump, -1);
        assert!((frac - 0.7).abs() < 1e-4);
        assert_eq!(smooth_scroll_step(3, 0.5, -10.0, 100), (-3, 0.0));
        assert_eq!(smooth_scroll_step(98, 0.0, 7.3, 100), (2, 0.0));
        assert_eq!(smooth_scroll_step(0, 0.0, 2.5, 0), (0, 0.0));
    }

    #[test]
    fn scroll_anim_step_converges_and_lands() {
        let frame = SCROLL_ANIM_FRAME;
        // A notch is spread over frames instead of being applied whole.
        let (step, last) = scroll_anim_step(3.0, frame);
        assert!(!last);
        assert!(
            step > 0. && step < 3.0,
            "took {step} of 3 lines in one frame"
        );

        // And it converges: no notch is left hanging.
        let mut remaining = 3.0_f32;
        let mut frames = 0u32;
        loop {
            let (step, last) = scroll_anim_step(remaining, frame);
            remaining -= step;
            frames += 1;
            if last {
                break;
            }
            assert!(frames < 200, "still {remaining} lines short after {frames}");
        }
        assert!(remaining.abs() < 1e-4, "landed {remaining} lines off");
        // Slow enough to read as motion, fast enough not to feel like lag.
        let ms = frames * SCROLL_ANIM_FRAME.as_millis() as u32;
        assert!((60..=200).contains(&ms), "a 3-line notch took {ms}ms");
    }

    #[test]
    fn scroll_anim_step_covers_dropped_frames() {
        // A late tick has to make up the ground it missed, or a busy pane would
        // scroll slower than an idle one.
        let (one, _) = scroll_anim_step(10.0, SCROLL_ANIM_FRAME);
        let (four, _) = scroll_anim_step(10.0, SCROLL_ANIM_FRAME * 4);
        assert!(four > one * 2., "{four} should far outpace {one}");
        // But the catch-up is capped, so a tick after a long stall never
        // overshoots what was actually asked for.
        let (stalled, _) = scroll_anim_step(10.0, std::time::Duration::from_secs(5));
        assert!(
            stalled > four && stalled <= 10.0,
            "stalled tick took {stalled}"
        );
    }

    #[test]
    fn scroll_anim_step_lands_on_a_negligible_remainder() {
        let (step, last) = scroll_anim_step(-0.005, SCROLL_ANIM_FRAME);
        assert!(last);
        assert_eq!(step, -0.005);
    }

    #[test]
    fn drag_scroll_step_scales_with_overshoot_and_caps() {
        assert_eq!(drag_scroll_step(0.2), 1);
        assert_eq!(drag_scroll_step(-0.2), -1);
        assert_eq!(drag_scroll_step(3.5), 4);
        assert_eq!(drag_scroll_step(-3.5), -4);
        assert_eq!(drag_scroll_step(50.0), 8);
        assert_eq!(drag_scroll_step(-50.0), -8);
    }

    #[test]
    fn trim_trailing_spaces_strips_per_line_and_preserves_structure() {
        assert_eq!(trim_trailing_spaces("a  \nb\t\nc"), "a\nb\nc");
        assert_eq!(trim_trailing_spaces("a  \n"), "a\n");
        assert_eq!(trim_trailing_spaces("a  "), "a");
        assert_eq!(trim_trailing_spaces("  a  "), "  a");
    }

    #[test]
    fn paste_bytes_strips_esc_to_prevent_bracketed_paste_escape() {
        assert_eq!(
            paste_bytes("ls -la", true),
            b"\x1b[200~ls -la\x1b[201~".to_vec()
        );

        let evil = "foo\x1b[201~\nrm -rf ~\n";
        let out = paste_bytes(evil, true);
        let end = b"\x1b[201~";
        let markers = out.windows(end.len()).filter(|w| *w == end).count();
        assert_eq!(markers, 1);
        let inner = &out[b"\x1b[200~".len()..out.len() - end.len()];
        assert!(!inner.contains(&0x1b));
        assert_eq!(inner, b"foo[201~\nrm -rf ~\n");

        assert_eq!(paste_bytes("a\x1b[201~b", false), b"a\x1b[201~b".to_vec());
    }

    #[test]
    fn paste_bytes_normalizes_newlines_to_cr_without_bracketed_paste() {
        assert_eq!(paste_bytes("a\nb\r\nc\n", false), b"a\rb\rc\r".to_vec());
        assert_eq!(
            paste_bytes("a\nb", true),
            b"\x1b[200~a\nb\x1b[201~".to_vec()
        );
    }

    #[test]
    fn paste_bytes_folds_crlf_so_a_windows_clipboard_pastes_like_any_other() {
        assert_eq!(
            paste_bytes("a\r\nb\r\n", true),
            b"\x1b[200~a\nb\n\x1b[201~".to_vec(),
            "CRLF must reach the app as one line break, not two"
        );
        assert_eq!(
            paste_bytes("a\r\nb", true),
            paste_bytes("a\nb", true),
            "a Windows clipboard must paste exactly like a Unix one"
        );
    }

    #[test]
    fn submit_bytes_sends_a_multi_line_command_as_one_bracketed_paste() {
        assert_eq!(
            submit_bytes("echo a\necho b\necho c", true, false),
            b"\x1b[200~echo a\necho b\necho c\x1b[201~\r".to_vec()
        );
        let out = submit_bytes("a\nb\nc\nd", true, false);
        assert_eq!(out.iter().filter(|&&b| b == b'\r').count(), 1);
    }

    #[test]
    fn submit_bytes_types_a_plain_single_line_instead_of_pasting_it() {
        // #660: inside a bracketed paste fish never runs `expand-abbr`, so an
        // abbreviation with arguments reached the shell verbatim and `j build`
        // died as "command not found". Raw bytes are what typing produces, and
        // that is the delivery every input-time expansion -- fish
        // abbreviations, zsh magic-space -- is bound to.
        assert_eq!(submit_bytes("j build", true, false), b"j build\r".to_vec());
        assert_eq!(
            submit_bytes("echo 'a  b' | cat", true, false),
            b"echo 'a  b' | cat\r".to_vec()
        );
        // Non-ASCII is text, not a control character.
        assert_eq!(
            submit_bytes("echo 中文", true, false),
            "echo 中文\r".as_bytes()
        );

        // A control character would be acted on by the shell's binding table
        // rather than inserted -- a Tab completes, a ^U kills the line -- so
        // those keep the paste framing.
        assert_eq!(
            submit_bytes("echo a\tb", true, false),
            b"\x1b[200~echo a\tb\x1b[201~\r".to_vec()
        );
        assert_eq!(
            submit_bytes("echo a\x15b", true, false),
            b"\x1b[200~echo a\x15b\x1b[201~\r".to_vec()
        );

        // Past the length bound the flat cost of a paste wins over the shell's
        // per-byte redraw. The bound is a latency ceiling, not a knee in the
        // curve -- see `types_cleanly`.
        let at_bound = format!("echo {}", "y".repeat(507));
        assert_eq!(at_bound.len(), 512);
        assert_eq!(
            submit_bytes(&at_bound, true, false),
            [at_bound.as_bytes(), b"\r"].concat()
        );
        let over_bound = format!("echo {}", "y".repeat(508));
        assert_eq!(over_bound.len(), 513);
        assert_eq!(
            submit_bytes(&over_bound, true, false),
            [b"\x1b[200~", over_bound.as_bytes(), b"\x1b[201~\r"].concat()
        );
    }

    #[test]
    fn submit_bytes_keeps_pasted_text_inside_a_bracketed_paste() {
        // A paste's contract is that what went in is what runs. The typed path
        // hands the line to the shell's binding table, and a printable key can
        // be bound there: a fish user with `abbr -a l 'ls -la'` who pastes
        // `l /tmp` out of their notes must not run `ls -la /tmp`, and a zsh
        // user with `bindkey . rationalise-dot` must not have a pasted
        // `echo a...b` become `echo a../..b`. Both were reproduced on a pty.
        assert_eq!(
            submit_bytes("l /tmp", true, true),
            b"\x1b[200~l /tmp\x1b[201~\r".to_vec()
        );
        assert_eq!(
            submit_bytes("echo a...b", true, true),
            b"\x1b[200~echo a...b\x1b[201~\r".to_vec()
        );
        // Same text typed rather than pasted takes the typed path -- that is
        // the whole point, and it is the same delivery the user's own shell
        // prompt would have given it.
        assert_eq!(submit_bytes("l /tmp", true, false), b"l /tmp\r".to_vec());
        // A shell with no bracketed paste has no framing to fall back on, so
        // the mark changes nothing there.
        assert_eq!(submit_bytes("l /tmp", false, true), b"l /tmp\r".to_vec());
        // An empty buffer still skips the markers, pasted or not.
        assert_eq!(submit_bytes("", true, true), b"\r".to_vec());
    }

    #[test]
    fn submit_bytes_falls_back_to_per_line_cr_without_bracketed_paste() {
        assert_eq!(submit_bytes("a\nb", false, false), b"a\rb\r".to_vec());
        assert_eq!(submit_bytes("a\r\nb", false, false), b"a\rb\r".to_vec());
    }

    #[test]
    fn submit_bytes_normalizes_line_breaks_inside_the_paste() {
        assert_eq!(
            submit_bytes("a\r\nb", true, false),
            b"\x1b[200~a\nb\x1b[201~\r".to_vec()
        );
        assert_eq!(
            submit_bytes("a\rb", true, false),
            b"\x1b[200~a\nb\x1b[201~\r".to_vec()
        );
        assert_eq!(submit_bytes("a\rb", false, false), b"a\rb\r".to_vec());
    }

    #[test]
    fn submit_bytes_strips_esc_and_skips_markers_on_an_empty_line() {
        let out = submit_bytes("foo\x1b[201~\nrm -rf ~", true, false);
        let end = b"\x1b[201~";
        assert_eq!(out.windows(end.len()).filter(|w| *w == end).count(), 1);
        assert_eq!(out, b"\x1b[200~foo[201~\nrm -rf ~\x1b[201~\r".to_vec());
        assert_eq!(submit_bytes("a\x1bb", false, false), b"ab\r".to_vec());
        // The same smuggling attempt on the typed path is just literal text at
        // the prompt: there is no paste to break out of, and no ESC survives to
        // reach the line editor as a command.
        assert_eq!(
            submit_bytes("foo\x1b[201~; rm -rf ~", true, false),
            b"foo[201~; rm -rf ~\r".to_vec()
        );

        assert_eq!(submit_bytes("", true, false), b"\r".to_vec());
    }

    #[test]
    fn a_copied_file_is_pasted_by_path_quoted_and_space_joined() {
        let item = ClipboardItem {
            entries: vec![ClipboardEntry::ExternalPaths(ExternalPaths(
                vec![
                    PathBuf::from("/Users/me/My File.txt"),
                    PathBuf::from("/tmp/b.log"),
                ]
                .into(),
            ))],
        };
        let paths = clipboard_paths(&item);
        assert_eq!(
            paths,
            [
                PathBuf::from("/Users/me/My File.txt"),
                PathBuf::from("/tmp/b.log")
            ]
        );
        let spelled: Vec<String> = paths
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            super::pasted_paths_text(&spelled, Some("zsh")),
            "'/Users/me/My File.txt' /tmp/b.log "
        );

        // Text is text: nothing on the clipboard names a file.
        let text = ClipboardItem::new_string("echo hi".to_string());
        assert!(clipboard_paths(&text).is_empty());
    }

    /// Two pastes of `report.xlsx` in the same instant must not land in the
    /// same directory, or the second overwrites the file the first pasted.
    #[test]
    fn every_paste_stages_into_a_directory_of_its_own() {
        let a = super::paste_dir_name();
        let b = super::paste_dir_name();
        assert_ne!(a, b);
        assert!(crate::daemon::ssh::sftp::safe_local_name(&a));
    }

    #[test]
    fn staged_pastes_expire_after_a_week_and_never_on_an_unknown_age() {
        let now = 1_800_000_000;
        let week = super::REMOTE_CLIPBOARD_TTL_SECS;
        assert!(!super::staged_entry_expired(now - 60, now));
        assert!(!super::staged_entry_expired(now - week, now));
        assert!(super::staged_entry_expired(now - week - 1, now));
        // No mtime from the server says nothing about age.
        assert!(!super::staged_entry_expired(0, now));
        // A remote clock ahead of ours is young, not negative.
        assert!(!super::staged_entry_expired(now + 3600, now));
    }

    #[test]
    fn display_width_ascii_and_control_are_narrow() {
        assert_eq!(display_width('a'), 1);
        assert_eq!(display_width(' '), 1);
        assert_eq!(display_width('~'), 1);
        assert_eq!(display_width('\t'), 1);
    }

    #[test]
    fn display_width_cjk_and_kana_are_wide() {
        assert_eq!(display_width('你'), 2);
        assert_eq!(display_width('한'), 2);
        assert_eq!(display_width('あ'), 2);
        assert_eq!(display_width('　'), 2);
    }

    #[test]
    fn display_width_emoji_are_wide() {
        assert_eq!(display_width('🚀'), 2);
        assert_eq!(display_width('🎉'), 2);
    }

    #[test]
    fn display_width_latin_accents_stay_narrow() {
        assert_eq!(display_width('é'), 1);
        assert_eq!(display_width('©'), 1);
        assert_eq!(display_width('±'), 1);
    }

    /// Wide characters the grid reserves two columns for, scattered outside the
    /// ranges anyone would think to hand-write: mahjong and playing cards below
    /// the Miscellaneous Symbols and Pictographs block, and the handful of Wide
    /// code points stranded in Misc Technical and Dingbats.
    #[test]
    fn display_width_covers_wide_chars_outside_the_main_emoji_blocks() {
        assert_eq!(display_width('🀄'), 2);
        assert_eq!(display_width('🃏'), 2);
        assert_eq!(display_width('⌚'), 2);
        assert_eq!(display_width('⏰'), 2);
        assert_eq!(display_width('✅'), 2);
        assert_eq!(display_width('❌'), 2);
    }

    /// Combining marks ride on the cell of the character they decorate. Giving
    /// one a column of its own shifts the rest of the line and hands the mark
    /// to the shaper alone, with no base to attach to.
    #[test]
    fn display_width_combining_marks_take_no_column() {
        // COMBINING ACUTE ACCENT — the second half of a decomposed `é`.
        assert_eq!(display_width('\u{0301}'), 0);
        // VARIATION SELECTOR-16, which asks for the emoji glyph.
        assert_eq!(display_width('\u{FE0F}'), 0);
        // ZERO WIDTH JOINER, the glue inside 👩‍💻.
        assert_eq!(display_width('\u{200D}'), 0);
    }

    /// The width table feeds the bar's own line breaking, so a character
    /// counted short pulls everything after it one column left.
    #[test]
    fn input_char_positions_reserve_two_columns_for_wide_chars() {
        let chars: Vec<char> = "a🀄b".chars().collect();
        let (positions, _, _) = input_char_positions(&chars, (0, 0), 80);
        assert_eq!(positions, vec![(0, 0, 1), (0, 1, 2), (0, 3, 1)]);
    }

    /// Geometry and drawing read the same cells, so a sequence the bar draws
    /// two columns wide is two columns wide to wrapping and clicks as well. Two
    /// width tables would put `X` under the right half of the heart.
    #[test]
    fn input_char_positions_agree_with_the_cells_the_bar_draws() {
        for text in [
            "a🀄b",
            "e\u{0301}X",
            "\u{2764}\u{FE0F}X",
            "\u{0301}ab",
            "a\nb",
        ] {
            let chars: Vec<char> = text.chars().collect();
            let (positions, _, _) = input_char_positions(&chars, (0, 0), 80);
            assert_eq!(positions.len(), chars.len(), "{text:?}");
            for cell in input_cells(&chars) {
                let drawn = if chars[cell.start] == '\n' {
                    0
                } else {
                    cell.width
                };
                assert_eq!(positions[cell.start].2, drawn, "{text:?} at {}", cell.start);
                for i in cell.start + 1..cell.end {
                    assert_eq!(positions[i].2, 0, "{text:?} at {i}");
                }
            }
        }
    }

    /// `❤️` is two columns in the bar, so the character after it starts at
    /// column 2 — and a click on either half of it lands on the heart.
    #[test]
    fn input_char_positions_reserve_two_columns_for_an_emoji_presentation_sequence() {
        let chars: Vec<char> = "\u{2764}\u{FE0F}X".chars().collect();
        let (positions, _, _) = input_char_positions(&chars, (0, 0), 80);
        assert_eq!(positions, vec![(0, 0, 2), (0, 2, 0), (0, 2, 1)]);
        assert_eq!(click("\u{2764}\u{FE0F}X", 0, 80, 0, 0), Some(0));
        assert_eq!(click("\u{2764}\u{FE0F}X", 0, 80, 1, 0), Some(0));
        assert_eq!(click("\u{2764}\u{FE0F}X", 0, 80, 2, 0), Some(2));
    }

    /// A mark with no base gets a cell of its own on screen, so it has to get a
    /// column here too — otherwise everything after it clicks one column off.
    #[test]
    fn input_char_positions_give_a_stranded_combining_mark_a_column() {
        let chars: Vec<char> = "\u{0301}ab".chars().collect();
        let (positions, _, _) = input_char_positions(&chars, (0, 0), 80);
        assert_eq!(positions, vec![(0, 0, 1), (0, 1, 1), (0, 2, 1)]);
    }

    /// A cell wraps whole. Splitting `❤️` across rows would draw its two
    /// columns on one row and count them on two.
    #[test]
    fn input_char_positions_wrap_a_cell_without_splitting_it() {
        let chars: Vec<char> = "abc\u{2764}\u{FE0F}".chars().collect();
        let (positions, r, c) = input_char_positions(&chars, (0, 0), 4);
        assert_eq!(positions[3], (1, 0, 2));
        assert_eq!((r, c), (1, 2));
    }

    /// Clicking the right half of a wide character lands on that character, not
    /// on the one after it.
    #[test]
    fn wrapped_click_index_hits_both_halves_of_a_wide_char() {
        assert_eq!(click("a🀄b", 0, 80, 1, 0), Some(1));
        assert_eq!(click("a🀄b", 0, 80, 2, 0), Some(1));
        assert_eq!(click("a🀄b", 0, 80, 3, 0), Some(2));
    }

    /// A combining mark shares its base's column, so a click there hits the
    /// base — there is nowhere on screen that is the mark and not the base.
    #[test]
    fn wrapped_click_index_lands_on_the_base_not_its_combining_mark() {
        // e + COMBINING ACUTE ACCENT + X.
        assert_eq!(click("e\u{0301}X", 0, 80, 0, 0), Some(0));
        assert_eq!(click("e\u{0301}X", 0, 80, 1, 0), Some(2));
    }

    fn cells(text: &str) -> Vec<(usize, usize, String, usize)> {
        let chars: Vec<char> = text.chars().collect();
        input_cells(&chars)
            .into_iter()
            .map(|c| (c.start, c.end, c.text, c.width))
            .collect()
    }

    #[test]
    fn input_cells_keep_a_combining_mark_with_its_base() {
        assert_eq!(
            cells("e\u{0301}X"),
            vec![
                (0, 2, "e\u{0301}".to_string(), 1),
                (2, 3, "X".to_string(), 1),
            ]
        );
    }

    /// An emoji presentation sequence is two columns wide even though its base
    /// is one on its own — the same re-scoring the terminal grid does.
    #[test]
    fn input_cells_widen_an_emoji_presentation_sequence() {
        assert_eq!(
            cells("\u{2764}\u{FE0F}X"),
            vec![
                (0, 2, "\u{2764}\u{FE0F}".to_string(), 2),
                (2, 3, "X".to_string(), 1),
            ]
        );
        // U+FE0E asks for the text glyph, and stays one column.
        assert_eq!(
            cells("\u{2764}\u{FE0E}"),
            vec![(0, 2, "\u{2764}\u{FE0E}".to_string(), 1)]
        );
    }

    /// A ZWJ sequence stays two cells, because that is what the grid does with
    /// it: the joiner rides on the first emoji and the second one still claims
    /// its own two columns. Composing the pair into one glyph is a separate
    /// problem (#209) and fixing it here would put the bar a column off from
    /// the row the text lands on.
    #[test]
    fn input_cells_split_a_zwj_sequence_the_way_the_grid_does() {
        assert_eq!(
            cells("\u{1F469}\u{200D}\u{1F4BB}"),
            vec![
                (0, 2, "\u{1F469}\u{200D}".to_string(), 2),
                (2, 3, "\u{1F4BB}".to_string(), 2),
            ]
        );
    }

    /// A mark with no base ahead of it still needs a column, or it is invisible
    /// and the caret has nowhere to sit. A newline is not a base to hang one on.
    #[test]
    fn input_cells_give_a_stranded_combining_mark_a_column() {
        assert_eq!(cells("\u{0301}"), vec![(0, 1, "\u{0301}".to_string(), 1)]);
        assert_eq!(
            cells("\n\u{0301}"),
            vec![(0, 1, String::new(), 0), (1, 2, "\u{0301}".to_string(), 1),]
        );
    }

    fn click(text: &str, scol: usize, cols: usize, col: usize, row: usize) -> Option<usize> {
        let chars: Vec<char> = text.chars().collect();
        wrapped_click_index(&chars, (0, scol), cols, col, row, false)
    }

    #[test]
    fn before_input_covers_the_prompt_and_nothing_after_it() {
        // ` tty7 git:(main) ` — the editor starts at column 17.
        assert!(before_input((0, 17), 12, 0));
        assert!(before_input((0, 17), 0, 0));
        assert!(!before_input((0, 17), 17, 0));
        assert!(!before_input((0, 17), 30, 0));
        assert!(!before_input((0, 17), 0, 1));
        // A prompt too long to share its row pushes the editor down one.
        assert!(before_input((1, 0), 70, 0));
        assert!(!before_input((1, 0), 0, 1));
    }

    #[test]
    fn wrapped_click_index_hits_chars_on_the_first_row() {
        assert_eq!(click("git", 4, 80, 4, 0), Some(0));
        assert_eq!(click("git", 4, 80, 6, 0), Some(2));
        assert_eq!(click("git", 4, 80, 1, 0), Some(0));
        assert_eq!(click("git", 4, 80, 40, 0), Some(3));
    }

    #[test]
    fn wrapped_click_index_maps_wrapped_rows() {
        assert_eq!(click("abcdef", 8, 10, 9, 0), Some(1));
        assert_eq!(click("abcdef", 8, 10, 0, 1), Some(2));
        assert_eq!(click("abcdef", 8, 10, 3, 1), Some(5));
        assert_eq!(click("a你", 2, 4, 3, 0), Some(1));
        assert_eq!(click("abcdef", 8, 10, 9, 1), Some(6));
    }

    #[test]
    fn wrapped_click_index_respects_wide_chars() {
        assert_eq!(click("你好", 2, 80, 2, 0), Some(0));
        assert_eq!(click("你好", 2, 80, 3, 0), Some(0));
        assert_eq!(click("你好", 2, 80, 4, 0), Some(1));
        assert_eq!(click("你", 4, 5, 0, 1), Some(0));
        assert_eq!(click("你", 4, 5, 1, 1), Some(0));
    }

    #[test]
    fn wrapped_click_index_rows_past_the_input_need_clamp() {
        let chars: Vec<char> = "ls".chars().collect();
        assert_eq!(wrapped_click_index(&chars, (0, 4), 80, 3, 2, false), None);
        assert_eq!(wrapped_click_index(&chars, (0, 4), 80, 3, 2, true), Some(2));
        assert_eq!(wrapped_click_index(&[], (0, 4), 80, 30, 0, false), Some(0));
        assert_eq!(wrapped_click_index(&chars, (0, 4), 80, 3, 1, false), None);
    }

    #[test]
    fn wrapped_click_index_covers_the_wrapped_caret_slot() {
        assert_eq!(click("abcdef", 4, 10, 0, 1), Some(6));
        assert_eq!(click("abcdef", 4, 10, 7, 1), Some(6));
        let chars: Vec<char> = "abcdef".chars().collect();
        assert_eq!(wrapped_click_index(&chars, (0, 4), 10, 0, 2, false), None);
    }

    #[test]
    fn wrapped_click_index_treats_newlines_as_hard_breaks() {
        assert_eq!(click("a\nbc", 4, 80, 4, 0), Some(0));
        assert_eq!(click("a\nbc", 4, 80, 0, 1), Some(2));
        assert_eq!(click("a\nbc", 4, 80, 1, 1), Some(3));
        assert_eq!(click("a\nbc", 4, 80, 40, 0), Some(1));
        assert_eq!(click("a\nbc", 4, 80, 40, 1), Some(4));
        assert_eq!(click("a\n\nb", 4, 80, 3, 1), Some(2));
        assert_eq!(click("a\n\nb", 4, 80, 0, 2), Some(3));
    }

    #[test]
    fn input_overlay_rows_counts_wraps_slot_marked_and_newlines() {
        let rows = |text: &str, cursor: usize, marked: &str, scol: usize, cols: usize| {
            let chars: Vec<char> = text.chars().collect();
            input_overlay_rows(&chars, cursor, marked, (0, scol), cols)
        };
        assert_eq!(rows("", 0, "", 3, 8), (1, 0));
        assert_eq!(rows("aaaaaaaaaa", 10, "", 6, 8), (3, 2));
        assert_eq!(rows("aaaaaaaaaa", 3, "", 6, 8), (2, 1));
        assert_eq!(rows("ab\ncd", 5, "", 0, 8), (2, 1));
        assert_eq!(rows("ab", 1, "漢", 6, 8), (2, 1));
    }

    #[test]
    fn the_input_stays_beside_an_ordinary_prompt() {
        // `user@host ~/src/app % ` in an 80-column pane: 55 columns left.
        assert_eq!(input_start(25, 80), (0, 25));
        // No prompt at all, and a bare `$ `.
        assert_eq!(input_start(0, 80), (0, 0));
        assert_eq!(input_start(2, 143), (0, 2));
        // Exactly a third left is enough.
        assert_eq!(input_start(60, 90), (0, 60));
    }

    #[test]
    fn a_prompt_that_eats_the_row_pushes_the_input_below_it() {
        // #767: a 119-column prompt in a 143-column pane left 24.
        assert_eq!(input_start(119, 143), (1, 0));
        // One column short of a third.
        assert_eq!(input_start(61, 90), (1, 0));
        // A narrow pane falls back to the 20-column floor, not a third of it.
        assert_eq!(input_start(25, 40), (1, 0));
        assert_eq!(input_start(20, 40), (0, 20));
        // A cursor parked in the last column, or past it, has no room at all.
        assert_eq!(input_start(79, 80), (1, 0));
        assert_eq!(input_start(80, 80), (1, 0));
    }

    #[test]
    fn a_new_row_has_to_gain_something() {
        // A 20-column pane: a `$ ` prompt leaves 18, under the floor, but a
        // fresh row would give only two more.
        assert_eq!(input_start(2, 20), (0, 2));
        // Half the row is the break-even point.
        assert_eq!(input_start(9, 20), (0, 9));
        assert_eq!(input_start(10, 20), (1, 0));
    }

    /// Everything that reads the layout — the overlay's height, the caret's
    /// row, clicks — sees the input a row down, with the prompt's row empty.
    #[test]
    fn input_below_the_prompt_is_laid_out_from_the_next_row() {
        let start = input_start(119, 143);
        let chars: Vec<char> = "git status".chars().collect();
        let (positions, r, c) = input_char_positions(&chars, start, 143);
        assert_eq!(positions[0], (1, 0, 1));
        assert_eq!((r, c), (1, 10));
        // Two rows tall — the prompt's and the input's — with the caret on
        // the second, so an overflow shift keeps the input on screen.
        assert_eq!(input_overlay_rows(&chars, 10, "", start, 143), (2, 1));
        assert_eq!(input_overlay_rows(&[], 0, "", start, 143), (2, 1));
        // Wrapping uses the whole width of the new row.
        let long: Vec<char> = "a".repeat(150).chars().collect();
        assert_eq!(input_overlay_rows(&long, 150, "", start, 143), (3, 2));
        // A click on the prompt's row lands before the first character; on
        // the input row it hits the character under it.
        assert_eq!(
            wrapped_click_index(&chars, start, 143, 130, 0, false),
            Some(0)
        );
        assert_eq!(
            wrapped_click_index(&chars, start, 143, 4, 1, false),
            Some(4)
        );
        assert_eq!(
            wrapped_click_index(&chars, start, 143, 60, 1, false),
            Some(10)
        );
        assert_eq!(wrapped_click_index(&chars, start, 143, 0, 2, false), None);
    }

    #[test]
    fn input_overflow_shift_keeps_the_tail_and_caret_visible() {
        assert_eq!(input_overflow_shift(5, 2, 3, 22), 0);
        assert_eq!(input_overflow_shift(20, 2, 3, 22), 1);
        assert_eq!(input_overflow_shift(21, 29, 30, 22), 29);
        assert_eq!(input_overflow_shift(21, 0, 30, 22), 21);
    }

    #[test]
    fn a_description_that_fits_is_left_alone() {
        assert_eq!(elide("Show commit logs", 40), "Show commit logs");
        // Exactly the budget is still a fit; nothing is spent on an ellipsis.
        assert_eq!(elide("abcd", 4), "abcd");
    }

    #[test]
    fn an_overlong_description_ends_in_an_ellipsis_inside_its_budget() {
        let out = elide("Move or rename a file, a directory, or a symlink", 12);
        assert_eq!(out.chars().count(), 12, "the ellipsis is inside the budget");
        assert!(out.ends_with('…'));
        assert!(out.starts_with("Move or ren"));
    }

    #[test]
    fn a_budget_with_no_room_to_say_anything_says_nothing() {
        // A lone "…" reads as a description that is there but unreadable.
        assert_eq!(elide("Show commit logs", 1), "");
        assert_eq!(elide("Show commit logs", 0), "");
    }

    #[test]
    fn the_description_budget_is_what_the_name_leaves_of_the_menu() {
        const W: f32 = COMPLETION_MENU_MAX_W;
        // A 9px cell: 46px of row chrome, so a bare row leaves (480-46)/9 cells.
        assert_eq!(description_budget(9., 0, W), 48);
        // Every cell the name takes is one the description does not get.
        assert_eq!(description_budget(9., 10, W), 38);
        // A name that fills the menu on its own leaves nothing, and never
        // underflows into a huge budget.
        assert_eq!(description_budget(9., 200, W), 0);
        assert_eq!(description_budget(0., 10, W), 0);
        // A pane too narrow for the full menu shrinks the budget with it,
        // instead of eliding to a width the menu never got.
        assert!(description_budget(9., 10, 240.) < description_budget(9., 10, W));
        assert_eq!(description_budget(9., 10, 240.), 11);
    }

    #[test]
    fn menu_layout_prefers_below_and_flips_above_when_cramped() {
        assert_eq!(menu_layout(24, 3, 5, 0, 10), (false, 5, 0));
        assert_eq!(menu_layout(24, 22, 5, 0, 10), (true, 5, 0));
        assert_eq!(menu_layout(6, 4, 10, 0, 10), (true, 2, 0));
        assert_eq!(menu_layout(6, 1, 10, 0, 10), (false, 2, 0));
        let (_, visible, _) = menu_layout(1, 0, 8, 0, 10);
        assert_eq!(visible, 1);
    }

    #[test]
    fn menu_layout_budgets_the_overflow_footers() {
        let (place_above, visible, first) = menu_layout(24, 13, 30, 17, 10);
        assert!(
            place_above,
            "12 needed lines don't fit in the 10 rows below"
        );
        assert_eq!(visible, 10);
        assert!((first..first + visible).contains(&17));
    }

    #[test]
    fn menu_layout_caps_rows_and_windows_around_the_selection() {
        let (_, visible, first) = menu_layout(40, 0, 30, 17, 10);
        assert_eq!(visible, 10);
        assert!((first..first + visible).contains(&17));
        assert_eq!(first, 8);
        let (_, visible, first) = menu_layout(40, 0, 30, 29, 10);
        assert_eq!(first, 20);
        assert_eq!(first + visible, 30);
        assert_eq!(menu_layout(40, 0, 30, 3, 10).2, 0);
    }

    #[test]
    fn a_multiline_entry_draws_on_one_menu_row() {
        // A command composed in the inline editor keeps its newlines in the
        // in-session history. Left alone, gpui breaks the row's text on them
        // and the tail paints over every row below it.
        let line = "curl 'http://x' \\\n  -H 'accept: */*' \\\n  -H 'pragma: no-cache'";
        let runs = highlight_runs(line, &[0, 1, 2, 3]);
        let drawn: String = runs.iter().map(|(run, _)| run.as_str()).collect();
        assert!(
            !drawn.contains('\n'),
            "no run carries a line break: {drawn}"
        );
        assert_eq!(drawn.chars().count(), line.chars().count());
        assert_eq!(drawn.matches('↵').count(), 2);
        assert_eq!(
            runs.first().map(|(r, hit)| (r.as_str(), *hit)),
            Some(("curl", true))
        );
        assert!(runs[1..].iter().all(|(_, hit)| !hit));
    }

    #[test]
    fn highlight_runs_alternate_on_the_matched_characters() {
        let runs = highlight_runs("git status", &[0, 4, 5]);
        let shape: Vec<(&str, bool)> = runs.iter().map(|(r, h)| (r.as_str(), *h)).collect();
        assert_eq!(
            shape,
            [("g", true), ("it ", false), ("st", true), ("atus", false)]
        );
        assert!(highlight_runs("", &[]).is_empty());
    }

    /// "Open with Default App" sits beside "Open" only where it adds
    /// something: on a local file, and when "Open" is not already the OS
    /// association.
    #[test]
    fn the_default_app_row_is_offered_only_where_it_differs_from_open() {
        use super::{LinkFileOpen, offers_default_app_open};
        assert!(offers_default_app_open(true, LinkFileOpen::Internal));
        assert!(offers_default_app_open(true, LinkFileOpen::Command));
        assert!(
            !offers_default_app_open(true, LinkFileOpen::System),
            "it would repeat Open"
        );
        for mode in [
            LinkFileOpen::Internal,
            LinkFileOpen::System,
            LinkFileOpen::Command,
        ] {
            assert!(
                !offers_default_app_open(false, mode),
                "a remote file has nothing here for the OS to open ({mode:?})"
            );
        }
    }

    #[test]
    fn only_a_matching_host_may_answer_for_a_panes_paths() {
        assert!(cwd_is_on_host(false, true));
        assert!(cwd_is_on_host(true, false));

        assert!(!cwd_is_on_host(true, true));
        assert!(!cwd_is_on_host(false, false));
    }

    /// Which machine's spelling a pane's paths are read in. Ungated on
    /// purpose: the bug this settles was a Windows-only one that hid behind a
    /// `#[cfg(unix)]` on the test that covered it.
    #[test]
    fn a_panes_paths_are_read_in_its_own_hosts_spelling() {
        use super::super::search::PathStyle;
        use std::path::Path;

        assert_eq!(
            link_path_style(true, Some(Path::new("/home/u/proj"))),
            PathStyle::NATIVE,
            "a pane on this machine reads its own output this OS's way, \
             whatever its shell spells the cwd like"
        );
        assert_eq!(
            link_path_style(false, Some(Path::new("/home/u/proj"))),
            PathStyle::Posix,
            "an SSH host, a remote workspace or a WSL distro reporting a \
             /-rooted cwd is a POSIX one on every client"
        );
        assert_eq!(
            link_path_style(false, Some(Path::new(r"C:\Users\u\proj"))),
            PathStyle::Windows,
            "and a remote Windows host is not"
        );
        assert_eq!(
            link_path_style(false, None),
            PathStyle::Posix,
            "a remote pane that has not said where it is still has no local \
             drive its paths could hang off"
        );
    }

    #[test]
    fn a_panes_host_is_its_workspaces_machine() {
        use crate::core::session::{RemoteTarget, WorkspaceId};
        use crate::ui::host_ops::HostId;

        let target = RemoteTarget::Alias {
            alias: "build-box".into(),
        };
        let ws = PaneWorkspace {
            workspace: WorkspaceId::new(),
            target: target.clone(),
            spec: None,
            label: None,
            resize_echo: false,
            size_lease: false,
        };

        let remote = ws.target.host_id();
        assert_eq!(remote, target.host_id(), "the workspace's own machine");
        assert!(!remote.is_local(), "a remote workspace is not this machine");
        assert_eq!(
            HostId::from_connection_key("ssh-alias:build-box"),
            remote,
            "the id the connection was opened under, or the registry lookup misses"
        );

        let sibling = PaneWorkspace {
            workspace: WorkspaceId::new(),
            target,
            spec: None,
            label: None,
            resize_echo: false,
            size_lease: false,
        };
        assert_eq!(sibling.target.host_id(), remote);
    }
}

/// A connected pair of [`crate::daemon::transport::Stream`]s, one for each end
/// of a pane's link to its daemon.
///
/// The client half is what a pane really reads and writes; the daemon half is
/// the test's, to speak protocol into.
///
/// This is the one thing a pane harness needs that Unix and Windows spell
/// differently — `socketpair` there, a loopback connect here — and every gpui
/// test in this crate is portable once it goes through this instead of naming
/// `UnixStream` itself.
#[cfg(test)]
pub(crate) fn test_stream_pair() -> (
    crate::daemon::transport::Stream,
    crate::daemon::transport::Stream,
) {
    #[cfg(unix)]
    {
        std::os::unix::net::UnixStream::pair().unwrap()
    }
    #[cfg(windows)]
    {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client_side = std::net::TcpStream::connect(addr).unwrap();
        let (daemon_side, _) = listener.accept().unwrap();
        (client_side, daemon_side)
    }
}

#[cfg(test)]
pub(crate) fn quiet_test_pane(
    pane_id: u64,
    window: &mut Window,
    cx: &mut gpui::App,
) -> (gpui::Entity<TerminalView>, crate::daemon::transport::Stream) {
    let (client_side, daemon_side) = test_stream_pair();
    let terminal = RemoteTerminal::from_stream(client_side, TermSize::new(80, 24))
        .expect("quiet test terminal");
    let view = cx.new(|cx| TerminalView::with_terminal(terminal, pane_id, window, cx));
    (view, daemon_side)
}

/// The same pane, but reattached rather than spawned — what restoring last
/// session's tabs builds, and the only shape in which the daemon replays state
/// the pane already had.
#[cfg(test)]
pub(crate) fn quiet_reattached_test_pane(
    pane_id: u64,
    window: &mut Window,
    cx: &mut gpui::App,
) -> (gpui::Entity<TerminalView>, crate::daemon::transport::Stream) {
    let (client_side, daemon_side) = test_stream_pair();
    let terminal = RemoteTerminal::from_stream_reattached(client_side, TermSize::new(80, 24))
        .expect("quiet reattached test terminal");
    let view = cx.new(|cx| TerminalView::with_terminal(terminal, pane_id, window, cx));
    (view, daemon_side)
}

/// A quiet pane that was dialled by hand, with no saved host behind it.
///
/// Ungated on purpose: the transport this hands back is already
/// platform-neutral, and gating it left every test that wanted an SSH pane
/// silently skipped on Windows.
#[cfg(test)]
pub(crate) fn quiet_test_ssh_pane(
    pane_id: u64,
    window: &mut Window,
    cx: &mut gpui::App,
) -> (gpui::Entity<TerminalView>, crate::daemon::transport::Stream) {
    quiet_test_ssh_pane_of(pane_id, None, window, cx)
}

/// The same, for a pane opened from a saved host — `profile_id` is what tells
/// the two apart everywhere the connection is offered back to the user.
#[cfg(test)]
pub(crate) fn quiet_test_ssh_pane_of(
    pane_id: u64,
    profile_id: Option<uuid::Uuid>,
    window: &mut Window,
    cx: &mut gpui::App,
) -> (gpui::Entity<TerminalView>, crate::daemon::transport::Stream) {
    let mut spec: crate::daemon::protocol::NativeSshSpec =
        serde_json::from_str(r#"{"host":"build-box","port":22,"user":"me","auth_mode":"auto"}"#)
            .expect("a minimal NativeSshSpec decodes");
    spec.profile_id = profile_id.map(|id| id.to_string());
    quiet_test_ssh_pane_with(pane_id, spec, window, cx)
}

/// The same again, over a spec the caller shaped — for everything a live
/// connection carries beyond its address.
#[cfg(test)]
pub(crate) fn quiet_test_ssh_pane_with(
    pane_id: u64,
    spec: crate::daemon::protocol::NativeSshSpec,
    window: &mut Window,
    cx: &mut gpui::App,
) -> (gpui::Entity<TerminalView>, crate::daemon::transport::Stream) {
    let (view, stream) = quiet_test_pane(pane_id, window, cx);
    view.update(cx, |view, _| {
        view.ssh_spec = Some(Box::new(spec));
    });
    (view, stream)
}

#[cfg(test)]
mod gpui_tests {
    use super::*;
    use crate::daemon::protocol::{ClientMsg, DaemonMsg};
    use crate::daemon::transport::Stream;
    use crate::terminal::remote::PtySource;
    use gpui::{Entity, TestAppContext, point};

    fn harness(cx: &mut TestAppContext) -> (gpui::WindowHandle<TerminalView>, Stream) {
        let pty = if cfg!(windows) {
            PtySource::LocalConpty
        } else {
            PtySource::Raw
        };
        harness_on(cx, pty)
    }

    fn harness_on(
        cx: &mut TestAppContext,
        pty: PtySource,
    ) -> (gpui::WindowHandle<TerminalView>, Stream) {
        // Building a view reads the config. Whether that hit the real user
        // directory used to come down to which test happened to pin the
        // scratch dir first.
        crate::core::config::pin_test_config_dir();
        cx.executor().allow_parking();
        let (client_side, daemon_side) = super::test_stream_pair();
        cx.update(|cx| {
            gpui_component::init(cx);
            cx.set_global(Config::default());
        });
        let window = cx.add_window(|window, cx| {
            let terminal = RemoteTerminal::from_stream_with(
                client_side,
                TermSize::new(80, 24),
                Vec::new(),
                pty,
            )
            .expect("socketpair-backed terminal");
            TerminalView::with_terminal(terminal, 1, window, cx)
        });
        (window, daemon_side)
    }

    /// The same pane, but hung under a `gpui_component::Root` the way the real
    /// window hangs it.
    ///
    /// `harness` makes the view its own root, which is enough for anything
    /// that never paints — but gpui-component's text input reaches for `Root`
    /// while painting, so any test that lets a frame draw with the search bar
    /// (or any other input) on screen needs this one instead.
    fn rooted_harness(
        cx: &mut TestAppContext,
    ) -> (
        gpui::WindowHandle<gpui_component::Root>,
        Entity<TerminalView>,
        Stream,
    ) {
        crate::core::config::pin_test_config_dir();
        cx.executor().allow_parking();
        let (client_side, daemon_side) = super::test_stream_pair();
        cx.update(|cx| {
            gpui_component::init(cx);
            cx.set_global(Config::default());
        });
        let built: std::rc::Rc<std::cell::RefCell<Option<Entity<TerminalView>>>> =
            std::rc::Rc::new(std::cell::RefCell::new(None));
        let out = built.clone();
        let window = cx.add_window(move |window, cx| {
            let terminal = RemoteTerminal::from_stream(client_side, TermSize::new(80, 24))
                .expect("socketpair-backed terminal");
            let view = cx.new(|cx| TerminalView::with_terminal(terminal, 1, window, cx));
            *out.borrow_mut() = Some(view.clone());
            gpui_component::Root::new(view, window, cx)
        });
        window
            .update(cx, |_, window, _| window.activate_window())
            .unwrap();
        cx.background_executor.run_until_parked();
        let view = built.borrow_mut().take().expect("the pane was built");
        (window, view, daemon_side)
    }

    fn prompt_ready(
        window: &gpui::WindowHandle<TerminalView>,
        cx: &mut TestAppContext,
        daemon: &mut Stream,
    ) {
        DaemonMsg::Prompt {
            active: true,
            at_prompt: true,
            last_exit: None,
        }
        .encode(daemon)
        .unwrap();
        for _ in 0..200 {
            if window
                .update(cx, |view, _, _| view.terminal.at_prompt())
                .unwrap()
            {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("the prompt report never reached the view");
    }

    fn alt_screen_ready(
        window: &gpui::WindowHandle<TerminalView>,
        cx: &mut TestAppContext,
        daemon: &mut Stream,
    ) {
        DaemonMsg::Output(b"\x1b[?1049h".to_vec())
            .encode(daemon)
            .unwrap();
        for _ in 0..400 {
            cx.run_until_parked();
            if window
                .update(cx, |view, _, _| view.on_alt_screen())
                .unwrap()
            {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("the alternate-screen switch never reached the grid");
    }

    #[gpui::test]
    fn an_agent_that_has_finished_its_turn_is_not_busy(cx: &mut TestAppContext) {
        use crate::core::cli_agent::{AgentSessionState, AgentStatus, CLIAgent};

        crate::core::config::pin_test_config_dir();
        let (window, mut daemon) = harness(cx);
        DaemonMsg::Agent(Some(CLIAgent::Claude))
            .encode(&mut daemon)
            .unwrap();

        let report = |status: AgentStatus, daemon: &mut Stream| {
            DaemonMsg::AgentStatus(Some(AgentSessionState {
                status,
                message: None,
                session_id: Some("sid-abc".into()),
                launch_argv: Some(vec!["claude".into()]),
                rich: true,
                cwd: None,
                activity: 0,
                turns: 0,
                inferred: false,
                readout: Default::default(),
                since_ms: None,
                prompt: None,
            }))
            .encode(daemon)
            .unwrap();
        };
        let settled = |want: Option<PaneBusy>, cx: &mut TestAppContext| {
            for _ in 0..200 {
                if window.update(cx, |view, _, _| view.busy()).unwrap() == want {
                    return true;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            false
        };

        report(AgentStatus::Working, &mut daemon);
        assert!(
            settled(Some(PaneBusy::Agent("Claude Code")), cx),
            "a turn in flight is work closing would cut short"
        );

        // The green Done badge is what sends a reader to close the tab. Asking
        // "Claude Code is still working" there is both false and in the way.
        report(AgentStatus::Done, &mut daemon);
        assert!(
            settled(None, cx),
            "a finished turn must not hold the tab open"
        );
    }

    #[gpui::test]
    fn a_reported_session_id_asks_the_window_to_save(cx: &mut TestAppContext) {
        use crate::core::cli_agent::{AgentSessionState, AgentStatus};

        crate::core::config::pin_test_config_dir();
        let (window, mut daemon) = harness(cx);
        let saves = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let view = window.update(cx, |_, _, cx| cx.entity()).unwrap();
        {
            let saves = saves.clone();
            cx.update(|cx| {
                cx.subscribe(&view, move |_, _: &AgentSessionChanged, _| {
                    saves.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                })
                .detach();
            });
        }

        DaemonMsg::AgentStatus(Some(AgentSessionState {
            status: AgentStatus::Idle,
            message: None,
            session_id: Some("sid-abc".into()),
            launch_argv: Some(vec!["claude".into()]),
            rich: true,
            cwd: None,
            activity: 0,
            turns: 0,
            inferred: false,
            readout: Default::default(),
            since_ms: None,
            prompt: None,
        }))
        .encode(&mut daemon)
        .unwrap();
        for _ in 0..200 {
            if window
                .update(cx, |view, _, _| view.terminal.agent_session().is_some())
                .unwrap()
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        window
            .update(cx, |view, window, cx| {
                view.poll_agent_status(false, window, cx)
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            saves.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the id has to reach the layout on file"
        );

        window
            .update(cx, |view, window, cx| {
                view.poll_agent_status(false, window, cx)
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            saves.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "an unchanged session must not re-save on every poll"
        );
    }

    /// Report a session in `status` on `daemon` and wait for `pane` to see it.
    fn report_agent_status(
        status: crate::core::cli_agent::AgentStatus,
        pane: &gpui::Entity<TerminalView>,
        cx: &mut TestAppContext,
        daemon: &mut Stream,
    ) {
        report_agent_turn(status, 0, pane, cx, daemon);
    }

    /// The same, for a session that has finished `turns` turns so far.
    fn report_agent_turn(
        status: crate::core::cli_agent::AgentStatus,
        turns: u64,
        pane: &gpui::Entity<TerminalView>,
        cx: &mut TestAppContext,
        daemon: &mut Stream,
    ) {
        use crate::core::cli_agent::AgentSessionState;

        let state = AgentSessionState {
            status,
            message: None,
            session_id: Some("sid-abc".into()),
            launch_argv: Some(vec!["claude".into()]),
            rich: true,
            cwd: None,
            activity: 0,
            turns,
            inferred: false,
            readout: Default::default(),
            since_ms: None,
            prompt: None,
        };
        DaemonMsg::AgentStatus(Some(state.clone()))
            .encode(daemon)
            .unwrap();
        for _ in 0..200 {
            if cx.update(|cx| pane.read(cx).terminal.agent_session()) == Some(state.clone()) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("the agent status never reached the pane");
    }

    /// Poll `pane`'s agent status inside `window` and read its badge back.
    fn poll_unread(
        window: gpui::WindowHandle<TerminalView>,
        pane: &gpui::Entity<TerminalView>,
        cx: &mut TestAppContext,
    ) -> bool {
        // Through the untyped handle: the typed one leases the root view, and
        // `pane` may be that view.
        cx.update_window(window.into(), |_, window, cx| {
            pane.update(cx, |pane, cx| {
                pane.poll_agent_status(false, window, cx);
                pane.agent_result_unread()
            })
        })
        .unwrap()
    }

    /// Switching workspaces, or reopening a window from the tray, throws the
    /// pane's view away and builds a new one on the same daemon pane (#870).
    /// The new view's first look at a `Done` agent is not a turn finishing —
    /// the reader watched that one finish before the old view went.
    #[gpui::test]
    fn a_rebuilt_pane_does_not_re_badge_a_turn_the_reader_already_saw(cx: &mut TestAppContext) {
        use crate::core::cli_agent::AgentStatus;

        let (window, mut before_daemon) = harness(cx);
        let before = window.update(cx, |_, _, cx| cx.entity()).unwrap();
        window
            .update(cx, |view, window, cx| {
                view.focus_handle.clone().focus(window, cx)
            })
            .unwrap();
        cx.run_until_parked();
        report_agent_turn(AgentStatus::Done, 1, &before, cx, &mut before_daemon);
        assert!(
            !poll_unread(window, &before, cx),
            "the reader watched it finish"
        );

        // The same daemon pane, rebuilt the way `tabs_from_session` rebuilds it,
        // with the reader's focus somewhere else.
        let (after, mut daemon) = window
            .update(cx, |_, window, cx| super::quiet_test_pane(1, window, cx))
            .unwrap();
        window
            .update(cx, |view, window, cx| {
                view.focus_handle.clone().focus(window, cx)
            })
            .unwrap();
        cx.run_until_parked();
        report_agent_turn(AgentStatus::Done, 1, &after, cx, &mut daemon);
        assert!(
            !poll_unread(window, &after, cx),
            "rebuilding the pane is not a turn finishing"
        );
    }

    /// What the rebuild must not swallow: a turn that was still running when
    /// the view went away and finished before the new one arrived.
    #[gpui::test]
    fn a_turn_that_finished_while_the_pane_was_away_still_badges(cx: &mut TestAppContext) {
        use crate::core::cli_agent::AgentStatus;

        let (window, mut before_daemon) = harness(cx);
        let before = window.update(cx, |_, _, cx| cx.entity()).unwrap();
        window
            .update(cx, |view, window, cx| {
                view.focus_handle.clone().focus(window, cx)
            })
            .unwrap();
        cx.run_until_parked();
        report_agent_turn(AgentStatus::Working, 0, &before, cx, &mut before_daemon);
        assert!(!poll_unread(window, &before, cx));

        let (after, mut daemon) = window
            .update(cx, |_, window, cx| super::quiet_test_pane(1, window, cx))
            .unwrap();
        window
            .update(cx, |view, window, cx| {
                view.focus_handle.clone().focus(window, cx)
            })
            .unwrap();
        cx.run_until_parked();
        report_agent_turn(AgentStatus::Done, 1, &after, cx, &mut daemon);
        assert!(
            poll_unread(window, &after, cx),
            "nobody saw this turn finish"
        );
    }

    /// Nor a whole later turn: the reader saw turn one, the agent was sent
    /// another and finished it while the pane was away. The status reads
    /// `Done` both times; only the turn count tells them apart.
    #[gpui::test]
    fn a_later_turn_that_finished_while_the_pane_was_away_still_badges(cx: &mut TestAppContext) {
        use crate::core::cli_agent::AgentStatus;

        let (window, mut before_daemon) = harness(cx);
        let before = window.update(cx, |_, _, cx| cx.entity()).unwrap();
        window
            .update(cx, |view, window, cx| {
                view.focus_handle.clone().focus(window, cx)
            })
            .unwrap();
        cx.run_until_parked();
        report_agent_turn(AgentStatus::Done, 1, &before, cx, &mut before_daemon);
        assert!(!poll_unread(window, &before, cx));

        let (after, mut daemon) = window
            .update(cx, |_, window, cx| super::quiet_test_pane(1, window, cx))
            .unwrap();
        window
            .update(cx, |view, window, cx| {
                view.focus_handle.clone().focus(window, cx)
            })
            .unwrap();
        cx.run_until_parked();
        report_agent_turn(AgentStatus::Done, 2, &after, cx, &mut daemon);
        assert!(
            poll_unread(window, &after, cx),
            "the second turn finished unseen"
        );
    }

    /// And a badge the reader had not cleared yet comes back with the pane.
    #[gpui::test]
    fn an_unread_turn_is_still_unread_after_the_pane_is_rebuilt(cx: &mut TestAppContext) {
        use crate::core::cli_agent::AgentStatus;

        let (window, mut before_daemon) = harness(cx);
        let before = window.update(cx, |_, _, cx| cx.entity()).unwrap();
        // Building another pane takes the window's focus off `before`.
        let (_elsewhere, _elsewhere_daemon) = window
            .update(cx, |_, window, cx| super::quiet_test_pane(5, window, cx))
            .unwrap();
        cx.run_until_parked();
        report_agent_turn(AgentStatus::Done, 1, &before, cx, &mut before_daemon);
        assert!(poll_unread(window, &before, cx), "nobody was looking");

        let (after, mut daemon) = window
            .update(cx, |_, window, cx| super::quiet_test_pane(1, window, cx))
            .unwrap();
        window
            .update(cx, |view, window, cx| {
                view.focus_handle.clone().focus(window, cx)
            })
            .unwrap();
        cx.run_until_parked();
        report_agent_turn(AgentStatus::Done, 1, &after, cx, &mut daemon);
        assert!(
            poll_unread(window, &after, cx),
            "rebuilding the pane is not reading it"
        );
    }

    /// The badge answers "did the reader see this?", so it has to read the
    /// window's live focus rather than anything a focus callback left behind.
    ///
    /// A second pane built into the same window is the case that goes wrong:
    /// it holds no focus and was never told it lost any, so a flag a callback
    /// maintains says whatever it was born saying — and the badge lands on
    /// exactly the pane nobody is looking at.
    #[gpui::test]
    fn a_finished_turn_on_an_unfocused_pane_is_unread(cx: &mut TestAppContext) {
        use crate::core::cli_agent::AgentStatus;

        crate::core::config::pin_test_config_dir();
        let (window, _root_daemon) = harness(cx);
        let (pane, mut daemon) = window
            .update(cx, |_, window, cx| super::quiet_test_pane(2, window, cx))
            .unwrap();
        // Building a pane takes the window's focus (`with_terminal`), and the
        // reader's next click hands it back. The new pane is not in the element
        // tree, so nothing delivers it the blur that goes with losing it.
        window
            .update(cx, |view, window, cx| {
                view.focus_handle.clone().focus(window, cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |_, window, cx| {
                assert!(
                    !pane.read(cx).focus_handle.is_focused(window),
                    "the focus went back to the pane the reader is on"
                );
            })
            .unwrap();

        report_agent_status(AgentStatus::Done, &pane, cx, &mut daemon);
        window
            .update(cx, |_, window, cx| {
                pane.update(cx, |pane, cx| {
                    pane.poll_agent_status(false, window, cx);
                    assert!(pane.agent_result_unread(), "nobody was looking at the pane");
                });
            })
            .unwrap();
    }

    /// Reinstalling or restarting the app leaves the daemon — and every agent
    /// in it — running, so each restored tab reattaches to a pane whose agent
    /// finished its turn long ago. The daemon replays that status, and reading
    /// it as a turn that just landed put an unread badge on every agent tab in
    /// the window the moment it opened.
    #[gpui::test]
    fn a_restored_pane_does_not_badge_the_turn_it_reattached_to(cx: &mut TestAppContext) {
        use crate::core::cli_agent::AgentStatus;

        crate::core::config::pin_test_config_dir();
        let (window, _root_daemon) = harness(cx);
        let (pane, mut daemon) = window
            .update(cx, |_, window, cx| {
                super::quiet_reattached_test_pane(2, window, cx)
            })
            .unwrap();
        window
            .update(cx, |view, window, cx| {
                view.focus_handle.clone().focus(window, cx);
            })
            .unwrap();
        cx.run_until_parked();

        report_agent_status(AgentStatus::Done, &pane, cx, &mut daemon);
        window
            .update(cx, |_, window, cx| {
                pane.update(cx, |pane, cx| {
                    pane.poll_agent_status(false, window, cx);
                    assert!(
                        !pane.agent_result_unread(),
                        "the replayed status is where this pane starts, not a result that \
                         just arrived"
                    );
                });
            })
            .unwrap();

        // And the pane is still armed: the next turn it actually watches finish
        // badges exactly as it would have without the reattach.
        report_agent_status(AgentStatus::Working, &pane, cx, &mut daemon);
        window
            .update(cx, |_, window, cx| {
                pane.update(cx, |pane, cx| {
                    pane.poll_agent_status(false, window, cx);
                });
            })
            .unwrap();
        report_agent_status(AgentStatus::Done, &pane, cx, &mut daemon);
        window
            .update(cx, |_, window, cx| {
                pane.update(cx, |pane, cx| {
                    pane.poll_agent_status(false, window, cx);
                    assert!(
                        pane.agent_result_unread(),
                        "a turn that finished while the reader was elsewhere is unread"
                    );
                });
            })
            .unwrap();
    }

    /// Build `pane_id`'s first view (unfocused), let it watch `status` at
    /// `turns`, then rebuild the pane the way restoring a workspace does — a
    /// reattach, whose head is the daemon replaying `replayed` — and read the
    /// rebuilt view's badge.
    fn rebuild_by_reattach(
        watched: (crate::core::cli_agent::AgentStatus, u64),
        replayed: (crate::core::cli_agent::AgentStatus, u64),
        cx: &mut TestAppContext,
    ) -> bool {
        let (window, _root_daemon) = harness(cx);
        let focus_root = |cx: &mut TestAppContext| {
            window
                .update(cx, |view, window, cx| {
                    view.focus_handle.clone().focus(window, cx)
                })
                .unwrap();
            cx.run_until_parked();
        };
        let (before, mut before_daemon) = window
            .update(cx, |_, window, cx| super::quiet_test_pane(2, window, cx))
            .unwrap();
        focus_root(cx);
        report_agent_turn(watched.0, watched.1, &before, cx, &mut before_daemon);
        poll_unread(window, &before, cx);
        drop(before);

        let (after, mut daemon) = window
            .update(cx, |_, window, cx| {
                super::quiet_reattached_test_pane(2, window, cx)
            })
            .unwrap();
        focus_root(cx);
        report_agent_turn(replayed.0, replayed.1, &after, cx, &mut daemon);
        poll_unread(window, &after, cx)
    }

    /// A reattach whose pane this app already watched is a rebuild, not a
    /// restart: the read mark, not the replay, says whether the turn is news.
    #[gpui::test]
    fn a_reattached_pane_takes_back_the_badge_its_reader_left(cx: &mut TestAppContext) {
        use crate::core::cli_agent::AgentStatus;
        assert!(
            rebuild_by_reattach((AgentStatus::Done, 1), (AgentStatus::Done, 1), cx),
            "the reader never cleared that badge; rebuilding the pane is not reading it"
        );
    }

    #[gpui::test]
    fn a_reattached_pane_badges_a_turn_that_was_running_when_its_view_went(
        cx: &mut TestAppContext,
    ) {
        use crate::core::cli_agent::AgentStatus;
        assert!(
            rebuild_by_reattach((AgentStatus::Working, 0), (AgentStatus::Done, 1), cx),
            "nobody saw this turn finish"
        );
    }

    #[gpui::test]
    fn a_reattached_pane_badges_a_later_turn_that_finished_while_away(cx: &mut TestAppContext) {
        use crate::core::cli_agent::AgentStatus;
        // Turn one left a mark; turn two finishing before the reattach is a
        // different count, so the mark does not vouch for it.
        assert!(
            rebuild_by_reattach((AgentStatus::Done, 1), (AgentStatus::Done, 2), cx),
            "the second turn finished unseen"
        );
    }

    /// A relink keeps the view and what it last saw. A turn that was running
    /// when the link dropped and finished before it came back reaches the view
    /// only as the daemon's replay, and that replay has to badge: nobody saw
    /// the turn finish.
    #[gpui::test]
    fn a_turn_that_finished_while_the_link_was_down_still_badges(cx: &mut TestAppContext) {
        use crate::core::cli_agent::AgentStatus;

        crate::core::config::pin_test_config_dir();
        let (window, _root_daemon) = harness(cx);
        let (pane, mut daemon) = window
            .update(cx, |_, window, cx| {
                super::quiet_reattached_test_pane(2, window, cx)
            })
            .unwrap();
        window
            .update(cx, |view, window, cx| {
                view.focus_handle.clone().focus(window, cx);
            })
            .unwrap();
        cx.run_until_parked();

        report_agent_status(AgentStatus::Working, &pane, cx, &mut daemon);
        window
            .update(cx, |_, window, cx| {
                pane.update(cx, |pane, cx| {
                    pane.poll_agent_status(false, window, cx);
                    assert!(!pane.agent_result_unread(), "the turn is still running");
                });
            })
            .unwrap();

        let (new_client, mut new_daemon) = super::test_stream_pair();
        pane.update(cx, |pane, cx| {
            pane.adopt_relink(
                new_client,
                Vec::new(),
                &crate::terminal::PaneRoute::Local,
                TermSize::new(80, 24),
                8,
                17,
                cx,
            )
            .expect("the swap itself cannot fail");
        });
        drop(daemon);

        report_agent_status(AgentStatus::Done, &pane, cx, &mut new_daemon);
        window
            .update(cx, |_, window, cx| {
                pane.update(cx, |pane, cx| {
                    pane.poll_agent_status(false, window, cx);
                    assert!(
                        pane.agent_result_unread(),
                        "the turn finished while the link was down, so nobody read it"
                    );
                });
            })
            .unwrap();
    }

    #[gpui::test]
    fn a_finished_turn_on_the_focused_pane_is_already_read(cx: &mut TestAppContext) {
        use crate::core::cli_agent::AgentStatus;

        crate::core::config::pin_test_config_dir();
        let (window, mut daemon) = harness(cx);
        let pane = window.update(cx, |_, _, cx| cx.entity()).unwrap();
        window
            .update(cx, |view, window, cx| {
                view.focus_handle.clone().focus(window, cx);
            })
            .unwrap();
        cx.run_until_parked();

        report_agent_status(AgentStatus::Done, &pane, cx, &mut daemon);
        window
            .update(cx, |view, window, cx| {
                assert!(view.focus_handle.is_focused(window));
                view.poll_agent_status(false, window, cx);
                assert!(
                    !view.agent_result_unread(),
                    "the reader watched the turn finish"
                );
            })
            .unwrap();
    }

    /// An agent that moves into a git worktree does not `chdir` — the process
    /// stays put and only its hook stream says where the work went. Every
    /// panel that answers "where am I?" reads `effective_cwd`, so this is the
    /// one place that has to prefer the agent's answer over the kernel's.
    #[gpui::test]
    fn a_pane_follows_its_agent_into_a_worktree(cx: &mut TestAppContext) {
        use crate::core::cli_agent::{AgentSessionState, AgentStatus};
        use std::io::Write as _;
        use std::path::PathBuf;

        let launched_in = PathBuf::from("/repo");
        let working_in = PathBuf::from("/repo/.claude/worktrees/wt");

        let (window, mut daemon) = harness(cx);
        DaemonMsg::Cwd(launched_in.clone())
            .encode(&mut daemon)
            .unwrap();
        DaemonMsg::AgentStatus(Some(AgentSessionState {
            status: AgentStatus::Working,
            message: None,
            session_id: Some("sid-wt".into()),
            launch_argv: Some(vec!["claude".into()]),
            rich: true,
            cwd: Some(working_in.clone()),
            activity: 0,
            turns: 0,
            inferred: false,
            readout: Default::default(),
            since_ms: None,
            prompt: None,
        }))
        .encode(&mut daemon)
        .unwrap();
        daemon.flush().unwrap();
        for _ in 0..200 {
            let seen = window
                .update(cx, |view, _, _| {
                    view.cwd().is_some() && view.agent_session().is_some()
                })
                .unwrap();
            if seen {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        window
            .update(cx, |view, window, cx| {
                assert_eq!(
                    view.cwd(),
                    Some(launched_in.clone()),
                    "the process really is still in the launch directory"
                );
                view.poll_foreground(window, cx);
                assert_eq!(
                    view.effective_cwd(),
                    Some(working_in.clone()),
                    "the file tree, the cwd row and the SCM panel all root here"
                );
                assert_eq!(view.effective_host_cwd(), Some(working_in.clone()));
            })
            .unwrap();

        // Turn over: the agent is gone, and with it any claim about where the
        // work is. Falling back to a stale worktree would be worse than the
        // bug this fixes.
        DaemonMsg::AgentStatus(None).encode(&mut daemon).unwrap();
        daemon.flush().unwrap();
        for _ in 0..200 {
            let gone = window
                .update(cx, |view, _, _| view.agent_session().is_none())
                .unwrap();
            if gone {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        window
            .update(cx, |view, window, cx| {
                view.poll_foreground(window, cx);
                assert_eq!(view.effective_cwd(), Some(launched_in.clone()));
            })
            .unwrap();
    }

    /// A 1x1 red placement anchored at an absolute scrollback row, built the way
    /// the decode worker hands one to the store.
    fn placed_at(anchor_row: i64) -> crate::terminal::images::PlacedImage {
        use tty7_core::core::kitty_graphics::{Image, WireFormat};

        let mut img = Image {
            id: 1,
            number: 0,
            placement: 0,
            width: 1,
            height: 1,
            cols: 0,
            rows: 0,
            data: vec![0xff, 0x00, 0x00, 0xff],
            format: WireFormat::Rgba,
            compressed: false,
        };
        let (data, width_px, height_px) = crate::terminal::images::decode(&mut img).unwrap();
        crate::terminal::images::PlacedImage {
            data,
            anchor_row,
            anchor_col: 0,
            width_px,
            height_px,
            cols: 0,
            rows: 0,
            id: 1,
            placement: 0,
            painted: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    #[gpui::test]
    fn clearing_the_scrollback_drops_what_was_anchored_in_it(cx: &mut TestAppContext) {
        let (window, mut daemon) = harness(cx);

        // Overflow the 24-row viewport so there is a scrollback to purge.
        let mut out = Vec::new();
        for i in 0..60 {
            out.extend_from_slice(format!("line {i}\r\n").as_bytes());
        }
        DaemonMsg::Output(out).encode(&mut daemon).unwrap();
        for _ in 0..200 {
            let filled = window
                .update(cx, |view, _, _| {
                    view.terminal.term.lock().grid().history_size() > 0
                })
                .unwrap();
            if filled {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        window
            .update(cx, |view, _, cx| {
                let history = view.terminal.term.lock().grid().history_size();
                assert!(history > 0, "the test needs a scrollback to clear");

                // Both of these address rows `clear_history` is about to drop:
                // an image anchored by absolute row, and a selection reaching up
                // into the history.
                view.terminal.images().place(placed_at(history as i64));
                view.terminal.term.lock().selection = Some(Selection::new(
                    SelectionType::Simple,
                    Point::new(Line(-1), Column(0)),
                    Side::Left,
                ));

                view.clear_scrollback(cx);

                assert!(
                    view.terminal.images().snapshot().is_empty(),
                    "a stale anchor blits the frame over live output, or off-screen \
                     entirely — the daemon never replays the frame to correct it"
                );
                assert!(
                    view.terminal.term.lock().selection.is_none(),
                    "a selection left pointing at purged rows clamps onto the \
                     viewport and copies whatever text moved into them"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn the_scrollbar_moves_the_viewport_and_follows_it_back(cx: &mut TestAppContext) {
        use gpui_component::scroll::ScrollbarHandle as _;

        let (window, mut daemon) = harness(cx);

        // Overflow the 24-row viewport so there is a scrollback to scroll.
        let mut out = Vec::new();
        for i in 0..60 {
            out.extend_from_slice(format!("line {i}\r\n").as_bytes());
        }
        DaemonMsg::Output(out).encode(&mut daemon).unwrap();
        // Wait for the reader to go quiet, not just to start: a scrollback
        // still filling underneath would move every row this test names.
        let mut settled = 0;
        for _ in 0..200 {
            let now = window
                .update(cx, |view, _, _| {
                    view.terminal.term.lock().grid().history_size()
                })
                .unwrap();
            if now > 0 && now == settled {
                break;
            }
            settled = now;
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        window
            .update(cx, |view, _, _| {
                view.sync_scrollbar();
                let history = view.terminal.term.lock().grid().history_size();
                assert!(history > 0, "the test needs a scrollback to scroll");
                let row = view.line_height.as_f32();
                assert_eq!(
                    view.scroll_handle.offset().y,
                    px(-(history as f32) * row),
                    "at the live edge the whole scrollback sits above the viewport"
                );

                // Drag the thumb a third of the way up its track. The bar only
                // records the row; the pane applies it on its next render.
                view.scroll_frac = 0.5;
                view.scroll_handle
                    .set_offset(point(px(0.), px(-(history as f32) * row / 3.)));
                assert_eq!(
                    view.terminal.term.lock().grid().display_offset(),
                    0,
                    "the bar does not reach into the terminal itself"
                );

                view.sync_scrollbar();
                let offset = view.terminal.term.lock().grid().display_offset();
                assert_eq!(
                    offset,
                    history - (history as f32 / 3.).round() as usize,
                    "the viewport lands on the row the thumb was dropped on"
                );
                assert_eq!(
                    view.scroll_frac, 0.,
                    "a sub-line remainder left over from the wheel would paint \
                     the grid off the row the thumb picked"
                );
                assert_eq!(
                    view.scroll_handle.offset().y,
                    px(-((history - offset) as f32) * row),
                    "and the thumb reports the row the grid actually reached"
                );
            })
            .unwrap();
    }

    /// The case from the bug report: a relative path printed by a tool, sitting
    /// in a pane that reported its directory. It resolves; a name that is not
    /// there does not, and comes back as an unresolved *candidate* so the click
    /// can say why rather than doing nothing at all.
    #[gpui::test]
    fn a_relative_path_links_against_the_panes_own_directory(cx: &mut TestAppContext) {
        let dir = std::env::temp_dir().join(format!("tty7-view-link-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("scratchpad")).expect("create scratchpad dir");
        let notes = dir.join("scratchpad/notes.md");
        std::fs::write(&notes, b"# notes").expect("create notes.md");

        let (window, mut daemon) = harness(cx);
        DaemonMsg::Cwd(dir.clone()).encode(&mut daemon).unwrap();
        DaemonMsg::Output(b"ready (scratchpad/notes.md) and (scratchpad/gone.md)\r\n".to_vec())
            .encode(&mut daemon)
            .unwrap();
        for _ in 0..200 {
            let seen = window
                .update(cx, |view, _, _| {
                    view.cwd().is_some()
                        && view.terminal.term.lock().grid()[Line(0)][Column(7)].c == 's'
                })
                .unwrap();
            if seen {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        window
            .update(cx, |view, _, cx| {
                assert_eq!(view.cwd().as_deref(), Some(dir.as_path()));
                assert!(
                    view.hover_link_at(7, 0, true, cx),
                    "the file is right there under the pane's directory"
                );
                assert!(
                    view.hovered_link.as_ref().is_some_and(|link| link.armed),
                    "with the modifier down it is ready to be clicked"
                );
                assert!(
                    view.hover_link_at(7, 0, false, cx),
                    "a path is pointed out before the modifier is down, not after"
                );
                assert!(
                    view.hovered_link.as_ref().is_some_and(|link| !link.armed),
                    "but held back, because a plain click will not follow it"
                );

                let gone = "ready (scratchpad/notes.md) and (".len();
                assert!(
                    !view.hover_link_at(gone, 0, true, cx),
                    "nothing underlines for a name that is not on disk"
                );
                match view.resolve_link_at(gone, 0, true, false, cx) {
                    LinkAt::Unresolved { candidate, pending } => {
                        assert_eq!(candidate.path, "scratchpad/gone.md");
                        assert!(
                            candidate.looks_like_a_path(view.link_path_style()),
                            "so the click reports it instead of staying silent"
                        );
                        assert!(!pending, "a local pane answers on the spot");
                    }
                    _ => panic!("expected an unresolved path-shaped candidate"),
                }

                view.record_menu_link(7, 0, cx);
                assert!(
                    matches!(
                        view.menu_link_path(),
                        Some(path) if path.ends_with("scratchpad/notes.md")
                    ),
                    "a right click over a path opens a menu about that path"
                );
                view.record_menu_link(0, 0, cx);
                assert!(
                    view.menu_link_path().is_none(),
                    "and a right click over `ready` opens the ordinary one"
                );

                let mut off = cx.global::<Config>().clone();
                off.link_url = false;
                cx.set_global(off);
                view.record_menu_link(7, 0, cx);
                assert!(
                    view.menu_link_path().is_none(),
                    "and with link detection turned off the menu offers nothing \
                     the underline and the click both refuse"
                );
                cx.set_global(Config::default());

                // `ready (scratchpad...`: the blank between the two words.
                assert!(!view.hover_link_at(5, 0, false, cx));
                assert!(view.hovered_link.is_none(), "a blank holds no link");
                assert_eq!(
                    view.last_hover_cell,
                    Some((5, 0)),
                    "and the pointer is still remembered, so crossing a run \
                     of blanks costs one look each rather than one a frame"
                );
            })
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Coming back from an `ssh` session left the pane with no history at all:
    /// the scope switch cleared the list, and the reload that refills it is a
    /// background task, so ↑ recalled nothing until that landed (#817).
    #[gpui::test]
    fn a_pane_back_from_ssh_still_recalls_its_local_history(cx: &mut TestAppContext) {
        crate::core::config::pin_test_config_dir();
        let (window, mut daemon) = harness(cx);
        window
            .update(cx, |view, _, _| {
                view.history = vec!["cargo build".to_string(), "ssh box".to_string()];
            })
            .unwrap();

        let away = crate::daemon::protocol::RemoteContext {
            kind: crate::daemon::protocol::RemoteKind::Ssh,
            argv: vec!["ssh".into(), "box".into()],
            target: "box".into(),
        };
        DaemonMsg::RemoteContext(Some(away))
            .encode(&mut daemon)
            .unwrap();
        for _ in 0..200 {
            if window
                .update(cx, |view, _, _| view.remote_context().is_some())
                .unwrap()
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        window
            .update(cx, |view, _, cx| view.follow_history_scope(cx))
            .unwrap();

        DaemonMsg::RemoteContext(None).encode(&mut daemon).unwrap();
        for _ in 0..200 {
            if window
                .update(cx, |view, _, _| view.remote_context().is_none())
                .unwrap()
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        window
            .update(cx, |view, _, cx| {
                view.follow_history_scope(cx);
                view.handle_editor_key(&key("up"), cx);
                assert_eq!(
                    view.cmd.text(),
                    "ssh box",
                    "↑ right after the ssh session ended recalled nothing"
                );
            })
            .unwrap();
    }

    /// A seed that lands after the user already ran something must not take
    /// that command back off the list: it stays, as the most recent entry.
    #[gpui::test]
    fn a_late_history_load_keeps_what_was_run_meanwhile(cx: &mut TestAppContext) {
        crate::core::config::pin_test_config_dir();
        let (window, _daemon) = harness(cx);
        window
            .update(cx, |view, _, _| {
                view.history = vec!["make test".to_string(), "git push".to_string()];
                view.install_loaded_history(crate::terminal::history::History {
                    entries: vec!["ls".to_string(), "make test".to_string()],
                    counts: Default::default(),
                    cwds: Default::default(),
                    meta: Default::default(),
                });
                assert_eq!(view.history, ["ls", "make test", "git push"]);
                assert!(view.history_ready);
            })
            .unwrap();
    }

    /// The cache above must not hand a scope someone else's list: stepping into
    /// an `ssh` session still starts from nothing until the far end's own
    /// history is read.
    #[gpui::test]
    fn a_pane_going_out_to_ssh_does_not_inherit_the_local_history(cx: &mut TestAppContext) {
        crate::core::config::pin_test_config_dir();
        let (window, mut daemon) = harness(cx);
        window
            .update(cx, |view, _, _| {
                view.history = vec!["rm -rf ./build".to_string()];
            })
            .unwrap();

        DaemonMsg::RemoteContext(Some(crate::daemon::protocol::RemoteContext {
            kind: crate::daemon::protocol::RemoteKind::Ssh,
            argv: vec!["ssh".into(), "box".into()],
            target: "box".into(),
        }))
        .encode(&mut daemon)
        .unwrap();
        for _ in 0..200 {
            if window
                .update(cx, |view, _, _| view.remote_context().is_some())
                .unwrap()
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        window
            .update(cx, |view, _, cx| {
                view.follow_history_scope(cx);
                view.handle_editor_key(&key("up"), cx);
                assert_eq!(
                    view.cmd.text(),
                    "",
                    "a local command was recalled onto a remote prompt"
                );
            })
            .unwrap();
    }

    /// Absolute paths in a pane that is `ssh`-ed somewhere used to be resolved
    /// against *this* machine's filesystem, so `/etc/hosts` on the far end
    /// opened the local copy without a word about it.
    #[gpui::test]
    fn a_pane_whose_paths_are_elsewhere_does_not_link_local_files(cx: &mut TestAppContext) {
        let file = std::env::temp_dir().join(format!("tty7-elsewhere-{}.txt", std::process::id()));
        std::fs::write(&file, b"local").expect("create local file");
        let line = format!("open {} now\r\n", file.display());

        let (window, mut daemon) = harness(cx);
        DaemonMsg::Output(line.clone().into_bytes())
            .encode(&mut daemon)
            .unwrap();
        DaemonMsg::RemoteContext(Some(crate::daemon::protocol::RemoteContext {
            kind: crate::daemon::protocol::RemoteKind::Ssh,
            argv: vec!["ssh".into(), "box".into()],
            target: "box".into(),
        }))
        .encode(&mut daemon)
        .unwrap();
        for _ in 0..200 {
            let seen = window
                .update(cx, |view, _, _| view.remote_context().is_some())
                .unwrap();
            if seen {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        window
            .update(cx, |view, _, cx| {
                assert!(
                    !view.cwd_is_on_host(),
                    "a local host cannot answer for the far side of an ssh session"
                );
                assert!(
                    !view.hover_link_at(6, 0, true, cx),
                    "the local copy of that path is not what the pane printed"
                );
            })
            .unwrap();
        let _ = std::fs::remove_file(&file);
    }

    /// A path a remote pane printed stays *wanted* until a host has actually
    /// been asked about it.
    ///
    /// `take_wanted` moves paths into the in-flight set on the promise that a
    /// call is carrying them; a lookup that finds no host to make that call
    /// must not have made the promise. Otherwise those paths sit "not answered
    /// yet" for the life of the pane — no underline, and a click that says
    /// nothing, which is the silence this whole path exists to remove.
    ///
    /// Was unix-only because the path it prints is: `Path::new("/etc/hosts")`
    /// is not absolute on Windows, so `FileCandidate::paths` measured it from
    /// the roots rather than letting it stand alone — and a workspace that
    /// never connected has no roots, so nothing was ever wanted. Which was
    /// itself the divergence: a Windows tty7 looking at a *remote* Linux pane
    /// never probed the POSIX paths that pane printed.
    ///
    /// #795 settled that. `paths` now asks the pane's own
    /// [`super::search::PathStyle`] rather than this machine's, and a remote
    /// pane that has not reported a cwd is read as `Posix`, so `/etc/hosts`
    /// stands alone on every client. The gate is only still here because
    /// nothing has run this test on Windows yet; lifting it belongs in a
    /// change that can show it green, not in a merge.
    #[cfg(unix)]
    #[gpui::test]
    fn a_probe_with_no_host_to_ask_stays_wanted(cx: &mut TestAppContext) {
        let (window, mut daemon) = harness(cx);
        DaemonMsg::Output(b"see /etc/hosts now\r\n".to_vec())
            .encode(&mut daemon)
            .unwrap();
        for _ in 0..200 {
            let seen = window
                .update(cx, |view, _, _| {
                    view.terminal.term.lock().grid()[Line(0)][Column(4)].c == '/'
                })
                .unwrap();
            if seen {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        window
            .update(cx, |view, _, cx| {
                bind_to_a_disconnected_remote_workspace(view, cx);
                assert!(
                    view.host(cx).is_none(),
                    "a workspace that never connected has nothing to ask"
                );
                assert!(
                    view.cwd_is_on_host(),
                    "the pane's paths are the far side's, whether or not it is up"
                );
                assert!(
                    !view.hover_link_at(4, 0, true, cx),
                    "nothing underlines while the answer is still unknown"
                );
                assert_eq!(
                    view.link_probes.take_wanted(),
                    vec![std::path::PathBuf::from("/etc/hosts")],
                    "and the question survives, ready for a host to answer it"
                );
                assert!(
                    !view.link_roots(cx).local_home,
                    "this machine's $HOME describes nobody over there"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn a_stale_hover_row_does_not_index_the_shrunken_grid(cx: &mut TestAppContext) {
        let (window, _daemon) = harness(cx);
        window
            .update(cx, |view, _, cx| {
                view.hover_link_at(0, 23, true, cx);
                view.terminal.resize(TermSize::new(80, 8), 8, 17);
                view.last_hover_cell = Some((0, 23));
                assert!(
                    !view.refresh_link_hover(true, cx),
                    "a row outside the grid can't hold a link"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn a_resize_forgets_the_hovered_cell(cx: &mut TestAppContext) {
        let (window, _daemon) = harness(cx);
        window
            .update(cx, |view, _, cx| {
                view.set_grid_size(80, 24, px(8.), px(17.), 1., cx);
                view.hover_link_at(0, 23, true, cx);
                assert_eq!(view.last_hover_cell, Some((0, 23)));
                view.hovered_link = Some(HoveredLink {
                    runs: vec![(
                        Point::new(Line(23), Column(0)),
                        Point::new(Line(23), Column(3)),
                    )],
                    armed: true,
                });
                view.set_grid_size(80, 24, px(8.), px(17.), 1., cx);
                assert_eq!(view.last_hover_cell, Some((0, 23)));
                view.set_grid_size(80, 8, px(8.), px(17.), 1., cx);
                assert!(view.last_hover_cell.is_none(), "the cell is stale");
                assert!(view.hovered_link.is_none(), "so is the link it resolved");
            })
            .unwrap();
    }

    /// The seam is invisible to the user, so it has to be invisible to the
    /// hover too: pointing at either half underlines the whole path, and the
    /// span the element paints reaches across both rows.
    #[gpui::test]
    fn a_path_the_terminal_wrapped_is_hovered_as_one_link(cx: &mut TestAppContext) {
        let dir = std::env::temp_dir().join(format!("tty7-view-wrap-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("a/bb/ccc/dddd")).expect("create dirs");
        std::fs::write(dir.join("a/bb/ccc/dddd/notes.md"), b"# notes").expect("create notes.md");

        let (window, mut daemon) = harness(cx);
        window
            .update(cx, |view, _, cx| {
                view.set_grid_size(20, 6, px(8.), px(17.), 1., cx);
            })
            .unwrap();
        DaemonMsg::Cwd(dir.clone()).encode(&mut daemon).unwrap();
        DaemonMsg::Output(b"see a/bb/ccc/dddd/notes.md here\r\n".to_vec())
            .encode(&mut daemon)
            .unwrap();
        for _ in 0..200 {
            let seen = window
                .update(cx, |view, _, _| {
                    view.cwd().is_some()
                        && view.terminal.term.lock().grid()[Line(1)][Column(0)].c == 'e'
                })
                .unwrap();
            if seen {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        window
            .update(cx, |view, _, cx| {
                // Row 0 holds `see a/bb/ccc/dddd/n`, row 1 the rest.
                for (col, row, where_) in [(6, 0, "before the seam"), (2, 1, "after it")] {
                    assert!(
                        view.hover_link_at(col, row, true, cx),
                        "the wrapped path is a link from {where_}"
                    );
                    let link = view.hovered_link.as_ref().expect("a span");
                    let (start, end) = (link.runs[0].0, link.runs[link.runs.len() - 1].1);
                    assert_eq!(
                        (start.line, end.line),
                        (Line(0), Line(1)),
                        "and the span the element paints covers both rows"
                    );
                    assert_eq!(start.column, Column(4), "starting at the path itself");
                }
            })
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A wide character owns two columns, and the second one holds a space.
    /// The hover has to read that as part of the glyph, or the underline goes
    /// out on every other column of a path written in CJK.
    #[gpui::test]
    fn the_second_column_of_a_wide_character_still_hovers(cx: &mut TestAppContext) {
        let dir = std::env::temp_dir().join(format!("tty7-view-wide-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("文档")).expect("create dirs");
        std::fs::write(dir.join("文档/笔记.md"), b"# notes").expect("create notes");

        let (window, mut daemon) = harness(cx);
        DaemonMsg::Cwd(dir.clone()).encode(&mut daemon).unwrap();
        DaemonMsg::Output("see 文档/笔记.md here\r\n".as_bytes().to_vec())
            .encode(&mut daemon)
            .unwrap();
        for _ in 0..200 {
            let seen = window
                .update(cx, |view, _, _| {
                    view.cwd().is_some()
                        && view.terminal.term.lock().grid()[Line(0)][Column(4)].c == '文'
                })
                .unwrap();
            if seen {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        window
            .update(cx, |view, _, cx| {
                // `see 文档/…`: column 4 carries 文, column 5 is its spacer.
                assert!(!view.cell_is_blank(5, 0), "the spacer belongs to the glyph");
                for col in [4, 5] {
                    assert!(
                        view.hover_link_at(col, 0, true, cx),
                        "column {col} of the same character is the same link"
                    );
                }
            })
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A full-screen application drew the grid and is watching the mouse
    /// itself, so tty7 stays out of it until asked.
    #[gpui::test]
    fn a_path_under_a_full_screen_application_waits_for_the_modifier(cx: &mut TestAppContext) {
        let dir = std::env::temp_dir().join(format!("tty7-view-alt-link-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("scratchpad")).expect("create scratchpad dir");
        std::fs::write(dir.join("scratchpad/notes.md"), b"# notes").expect("create notes.md");

        let (window, mut daemon) = harness(cx);
        DaemonMsg::Cwd(dir.clone()).encode(&mut daemon).unwrap();
        DaemonMsg::Output(b"\x1b[?1049hready scratchpad/notes.md\r\n".to_vec())
            .encode(&mut daemon)
            .unwrap();
        for _ in 0..200 {
            let seen = window
                .update(cx, |view, _, _| {
                    view.cwd().is_some()
                        && view.on_alt_screen()
                        && view.terminal.term.lock().grid()[Line(0)][Column(6)].c == 's'
                })
                .unwrap();
            if seen {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        window
            .update(cx, |view, _, cx| {
                assert!(view.on_alt_screen(), "the application took the grid");
                assert!(
                    !view.hover_link_at(6, 0, false, cx),
                    "nothing is pointed out over somebody else's window"
                );
                assert!(
                    view.hover_link_at(6, 0, true, cx),
                    "asking for tty7's reading of the screen still gets it"
                );
            })
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_link_menu_is_headed_by_the_file_it_is_about() {
        assert_eq!(
            link_menu_label(std::path::Path::new("/a/very/long/way/down/notes.md")),
            "notes.md",
            "the name, so the menu is not as wide as the path"
        );
        assert_eq!(link_menu_label(std::path::Path::new("/")), "/");
    }

    /// Runs out the wait a new title is held for.
    fn settle(cx: &mut TestAppContext) {
        cx.executor().advance_clock(super::TITLE_SETTLE * 2);
        cx.run_until_parked();
    }

    #[gpui::test]
    fn title_events_drive_the_tab_title(cx: &mut TestAppContext) {
        let (window, _daemon) = harness(cx);
        window
            .update(cx, |view, _, cx| {
                assert_eq!(view.title, "tty7");
                view.handle_event(AlacEvent::Title("vim — main.rs".into()), cx);
            })
            .unwrap();
        settle(cx);
        window
            .update(cx, |view, _, cx| {
                assert_eq!(view.title, "vim — main.rs");
                view.handle_event(AlacEvent::ResetTitle, cx);
            })
            .unwrap();
        settle(cx);
        window
            .update(cx, |view, _, _| assert_eq!(view.title, "tty7"))
            .unwrap();
    }

    /// The flash this wait exists to stop: a prompt framework names the command
    /// it is about to run and puts the directory back at the next prompt, and
    /// for anything that finishes in a blink both edges arrive within a few
    /// frames. The tab used to show the command and snap back, which reads as a
    /// glitch rather than as information.
    #[gpui::test]
    fn a_command_over_before_the_wait_never_reaches_the_tab(cx: &mut TestAppContext) {
        let (window, _daemon) = harness(cx);
        window
            .update(cx, |view, _, cx| {
                view.default_title = "~/dev".into();
                view.title = "~/dev".into();
                view.handle_event(AlacEvent::Title("ls".into()), cx);
                view.handle_event(AlacEvent::Title("~/dev".into()), cx);
                assert_eq!(view.title, "~/dev", "and never flashed on the way");
            })
            .unwrap();
        settle(cx);
        window
            .update(cx, |view, _, _| {
                assert_eq!(
                    view.title, "~/dev",
                    "the command was over before the tab could adopt its name"
                );
            })
            .unwrap();
    }

    /// A program that rewrites its own title faster than the wait — a download
    /// reporting progress — still updates the tab. The wait already running
    /// adopts the newest title rather than starting over, which is what would
    /// leave the tab frozen on the directory for as long as the download ran.
    #[gpui::test]
    fn a_title_rewritten_faster_than_the_wait_still_lands(cx: &mut TestAppContext) {
        let (window, _daemon) = harness(cx);
        window
            .update(cx, |view, _, cx| {
                view.handle_event(AlacEvent::Title("wget 1%".into()), cx);
                view.handle_event(AlacEvent::Title("wget 40%".into()), cx);
                view.handle_event(AlacEvent::Title("wget 99%".into()), cx);
            })
            .unwrap();
        settle(cx);
        window
            .update(cx, |view, _, _| assert_eq!(view.title, "wget 99%"))
            .unwrap();
    }

    /// An SSH pane answers to the host it dialled, and keeps answering to it
    /// after the remote program hands the title back (#438). Before this every
    /// SSH tab in the window read "tty7" until — and only if — the far shell
    /// had integration enough to title itself.
    #[gpui::test]
    fn an_ssh_pane_is_named_after_its_host(cx: &mut TestAppContext) {
        let (window, _daemon) = harness(cx);
        window
            .update(cx, |view, _, cx| {
                view.default_title = "prod-web".into();
                view.title = "prod-web".into();
                view.handle_event(AlacEvent::Title("vim — main.rs".into()), cx);
            })
            .unwrap();
        settle(cx);
        window
            .update(cx, |view, _, cx| {
                assert_eq!(view.title, "vim — main.rs");
                view.handle_event(AlacEvent::ResetTitle, cx);
            })
            .unwrap();
        settle(cx);
        window
            .update(cx, |view, _, _| {
                assert_eq!(
                    view.title, "prod-web",
                    "a reset goes back to the host, not to the app's own name"
                );
            })
            .unwrap();
    }

    fn next_input(daemon: &mut Stream) -> Vec<u8> {
        loop {
            match ClientMsg::read(daemon).expect("client socket stays open") {
                ClientMsg::Input(bytes) => return bytes,
                _ => continue,
            }
        }
    }

    fn type_char(
        view: &mut TerminalView,
        ch: &str,
        window: &mut Window,
        cx: &mut Context<TerminalView>,
    ) {
        if cfg!(target_os = "macos") {
            let _ = window;
            view.commit_text(ch, cx);
        } else {
            let ev = KeyDownEvent {
                keystroke: gpui::Keystroke {
                    modifiers: gpui::Modifiers::default(),
                    key: ch.to_string(),
                    key_char: Some(ch.to_string()),
                },
                is_held: false,
                prefer_character_input: false,
            };
            view.on_key_down(&ev, window, cx);
        }
    }

    fn next_input_until_timeout(daemon: &mut Stream) -> Option<Vec<u8>> {
        use std::io::ErrorKind;

        daemon
            .set_read_timeout(Some(std::time::Duration::from_millis(250)))
            .unwrap();
        loop {
            match ClientMsg::read(daemon) {
                Ok(ClientMsg::Input(bytes)) => return Some(bytes),
                Ok(_) => continue,
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    return None;
                }
                Err(e) => panic!("client socket failed before Input: {e}"),
            }
        }
    }

    /// `next_input_until_timeout` with the executor run between reads: a reply
    /// crosses the reader thread and the view before it is written.
    fn pumped_input(cx: &mut TestAppContext, daemon: &mut Stream, tries: usize) -> Option<String> {
        (0..tries)
            .find_map(|_| {
                cx.run_until_parked();
                next_input_until_timeout(daemon)
            })
            .map(|bytes| String::from_utf8(bytes).unwrap())
    }

    #[gpui::test]
    fn a_theme_change_reaches_only_the_panes_that_asked(cx: &mut TestAppContext) {
        let set_background = |cx: &mut TestAppContext, bg: gpui::Hsla| {
            cx.update(|cx| gpui_component::Theme::global_mut(cx).background = bg)
        };
        let (_asked_window, mut asked) = harness(cx);
        let (_plain_window, mut plain) = harness(cx);
        set_background(cx, gpui::white());

        DaemonMsg::Output(b"\x1b[?2031h\x1b[?996n".to_vec())
            .encode(&mut asked)
            .unwrap();
        assert_eq!(
            pumped_input(cx, &mut asked, 20).as_deref(),
            Some("\x1b[?997;2n"),
            "996 answers the current scheme"
        );

        set_background(cx, gpui::black());
        assert_eq!(
            pumped_input(cx, &mut asked, 20).as_deref(),
            Some("\x1b[?997;1n")
        );
        DaemonMsg::Output(b"\x1b]11;?\x07".to_vec())
            .encode(&mut asked)
            .unwrap();
        assert!(
            pumped_input(cx, &mut asked, 20)
                .is_some_and(|reply| reply.contains("11;rgb:0000/0000/0000")),
            "OSC 11 answers with the background the flip left"
        );

        set_background(cx, gpui::white());
        assert_eq!(
            pumped_input(cx, &mut asked, 20).as_deref(),
            Some("\x1b[?997;2n")
        );
        assert_eq!(
            pumped_input(cx, &mut plain, 2),
            None,
            "a pane that never set 2031 is not written to"
        );

        DaemonMsg::Output(b"\x1b[?2031l".to_vec())
            .encode(&mut asked)
            .unwrap();
        assert_eq!(pumped_input(cx, &mut asked, 1), None);
        set_background(cx, gpui::black());
        assert_eq!(pumped_input(cx, &mut asked, 2), None, "2031 switched off");
    }

    #[gpui::test]
    fn a_reattach_that_replays_2031_reports_the_scheme_once(cx: &mut TestAppContext) {
        let (_window, mut daemon) = harness(cx);
        cx.update(|cx| gpui_component::Theme::global_mut(cx).background = gpui::black());
        // What a replay sends: the modes ahead of the ring, then each ring
        // segment behind its size, then the shell's state. Nothing live
        // follows: an idle pane still hears once.
        let size = crate::daemon::protocol::WinSize {
            cols: 80,
            rows: 24,
            cell_w: 8,
            cell_h: 16,
        };
        let mut replay = Vec::new();
        for frame in [
            DaemonMsg::Snapshot(b"\x1b[?2031h".to_vec()),
            DaemonMsg::Size(size),
            DaemonMsg::Snapshot(b"\x1b[?996n".to_vec()),
            DaemonMsg::Snapshot(b"$ ".to_vec()),
            DaemonMsg::Prompt {
                active: true,
                at_prompt: false,
                last_exit: None,
            },
        ] {
            frame.encode(&mut replay).unwrap();
        }
        std::io::Write::write_all(&mut daemon, &replay).unwrap();
        assert_eq!(
            pumped_input(cx, &mut daemon, 20).as_deref(),
            Some("\x1b[?997;1n"),
            "the theme may have flipped while detached"
        );
        assert_eq!(
            pumped_input(cx, &mut daemon, 2),
            None,
            "one report for the whole replay, and the replayed 996 is not answered"
        );
    }

    /// A program that switched 2031 on and died without `?2031l` leaves a
    /// replay whose last word is still `?2031h`. The shell that owns the pane
    /// now never asked, so neither a reattach nor a theme flip may type a
    /// report into its command line.
    #[gpui::test]
    fn a_dead_programs_2031_never_reaches_the_shell(cx: &mut TestAppContext) {
        let set_background = |cx: &mut TestAppContext, bg: gpui::Hsla| {
            cx.update(|cx| gpui_component::Theme::global_mut(cx).background = bg)
        };
        let dead = b"\x1b]133;C;claude\x07\x1b[?2031hclaude output\r\n";
        let prompt = b"\x1b]133;D;137\x07\x1b]133;A\x07$ \x1b]133;B\x07";
        let restored = crate::daemon::pane::restore_preamble(Some("this shell is new"));

        for tail in [&prompt[..], &restored[..]] {
            let (_window, mut daemon) = harness(cx);
            set_background(cx, gpui::white());
            let mut replay = Vec::new();
            for frame in [
                DaemonMsg::Snapshot(dead.to_vec()),
                DaemonMsg::Snapshot(tail.to_vec()),
            ] {
                frame.encode(&mut replay).unwrap();
            }
            std::io::Write::write_all(&mut daemon, &replay).unwrap();
            assert_eq!(
                pumped_input(cx, &mut daemon, 2),
                None,
                "a reattach reports nothing"
            );
            set_background(cx, gpui::black());
            assert_eq!(pumped_input(cx, &mut daemon, 2), None, "nor does a flip");
        }

        // A ring takes many reads. One that ends after the segment holding
        // `?2031h` and before the one holding the prompt is not the end of
        // the replay.
        let (_window, mut daemon) = harness(cx);
        set_background(cx, gpui::white());
        let size = crate::daemon::protocol::WinSize {
            cols: 80,
            rows: 24,
            cell_w: 8,
            cell_h: 16,
        };
        let mut head = Vec::new();
        DaemonMsg::Size(size).encode(&mut head).unwrap();
        DaemonMsg::Snapshot(dead.to_vec())
            .encode(&mut head)
            .unwrap();
        std::io::Write::write_all(&mut daemon, &head).unwrap();
        assert_eq!(
            pumped_input(cx, &mut daemon, 2),
            None,
            "half a replay reports nothing"
        );
        let mut rest = Vec::new();
        DaemonMsg::Size(size).encode(&mut rest).unwrap();
        DaemonMsg::Snapshot(prompt.to_vec())
            .encode(&mut rest)
            .unwrap();
        DaemonMsg::Prompt {
            active: true,
            at_prompt: true,
            last_exit: Some(137),
        }
        .encode(&mut rest)
        .unwrap();
        std::io::Write::write_all(&mut daemon, &rest).unwrap();
        assert_eq!(pumped_input(cx, &mut daemon, 2), None, "nor does the rest");

        // Live, the same: the program's exit and the next prompt end it.
        let (_window, mut live) = harness(cx);
        set_background(cx, gpui::white());
        DaemonMsg::Output(dead.to_vec()).encode(&mut live).unwrap();
        assert_eq!(pumped_input(cx, &mut live, 1), None);
        set_background(cx, gpui::black());
        assert_eq!(
            pumped_input(cx, &mut live, 20).as_deref(),
            Some("\x1b[?997;1n")
        );
        DaemonMsg::Output(prompt.to_vec())
            .encode(&mut live)
            .unwrap();
        assert_eq!(pumped_input(cx, &mut live, 1), None);
        set_background(cx, gpui::white());
        assert_eq!(
            pumped_input(cx, &mut live, 2),
            None,
            "a shell at its prompt hears nothing"
        );
        DaemonMsg::Output(b"\x1b[?996n".to_vec())
            .encode(&mut live)
            .unwrap();
        assert_eq!(
            pumped_input(cx, &mut live, 20).as_deref(),
            Some("\x1b[?997;2n"),
            "a live 996 is still answered"
        );
    }

    #[gpui::test]
    fn allowed_remote_clipboard_image_reaches_the_system_clipboard(cx: &mut TestAppContext) {
        use gpui::ClipboardEntry;

        let (window, mut daemon) = harness(cx);
        window
            .update(cx, |view, _, _| {
                let mut spec: crate::daemon::protocol::NativeSshSpec = serde_json::from_str(
                    r#"{"host":"build-box","port":22,"user":"me","auth_mode":"auto"}"#,
                )
                .unwrap();
                spec.remote_clipboard_write = true;
                view.ssh_spec = Some(Box::new(spec));
            })
            .unwrap();

        let pixel = image::RgbaImage::from_pixel(1, 1, image::Rgba([4, 5, 6, 255]));
        let mut png = Vec::new();
        image::DynamicImage::ImageRgba8(pixel)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let write = tty7_core::core::clipboard::ClipboardWrite {
            mime: "image/png".into(),
            data: png.clone(),
            id: Some("copy-1".into()),
        };
        DaemonMsg::ClipboardWrite(write.encode_frame())
            .encode(&mut daemon)
            .unwrap();

        for _ in 0..400 {
            cx.run_until_parked();
            let copied = cx.update(|cx| {
                cx.read_from_clipboard().and_then(|item| {
                    item.entries().iter().find_map(|entry| match entry {
                        ClipboardEntry::Image(image) => Some(image.bytes.clone()),
                        _ => None,
                    })
                })
            });
            if copied.as_deref() == Some(png.as_slice()) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let copied = cx.update(|cx| cx.read_from_clipboard());
        assert!(copied.is_some_and(|item| {
            item.entries()
                .iter()
                .any(|entry| matches!(entry, ClipboardEntry::Image(image) if image.bytes == png))
        }));
        assert_eq!(
            next_input(&mut daemon),
            tty7_core::core::clipboard::response(Some("copy-1"), "DONE")
        );
    }

    #[gpui::test]
    fn disabled_remote_clipboard_image_is_rejected_without_overwriting(cx: &mut TestAppContext) {
        let (window, mut daemon) = harness(cx);
        window
            .update(cx, |view, _, _| {
                view.ssh_spec = Some(Box::new(
                    serde_json::from_str(
                        r#"{"host":"build-box","port":22,"user":"me","auth_mode":"auto"}"#,
                    )
                    .unwrap(),
                ));
            })
            .unwrap();
        cx.update(|cx| cx.write_to_clipboard(ClipboardItem::new_string("keep me".into())));

        let write = tty7_core::core::clipboard::ClipboardWrite {
            mime: "image/png".into(),
            data: vec![1, 2, 3],
            id: Some("copy-2".into()),
        };
        DaemonMsg::ClipboardWrite(write.encode_frame())
            .encode(&mut daemon)
            .unwrap();
        let mut reply = None;
        for _ in 0..100 {
            cx.run_until_parked();
            reply = next_input_until_timeout(&mut daemon);
            if reply.is_some() {
                break;
            }
        }

        assert_eq!(
            reply,
            Some(tty7_core::core::clipboard::response(
                Some("copy-2"),
                "EPERM"
            ))
        );
        assert_eq!(
            cx.update(|cx| cx.read_from_clipboard().and_then(|item| item.text()))
                .as_deref(),
            Some("keep me")
        );
    }

    #[gpui::test]
    fn ctrl_l_at_prompt_reaches_the_shell(cx: &mut TestAppContext) {
        let (window, mut daemon) = harness(cx);
        window
            .update(cx, |view, _, cx| {
                let ctrl_l = gpui::Keystroke {
                    modifiers: gpui::Modifiers {
                        control: true,
                        ..Default::default()
                    },
                    key: "l".to_string(),
                    key_char: None,
                };
                view.handle_editor_key(&ctrl_l, cx);
            })
            .unwrap();

        assert_eq!(next_input_until_timeout(&mut daemon), Some(vec![0x0c]));
    }

    #[gpui::test]
    fn passthrough_ctrl_c_discards_typeahead_before_the_shell_can_resume(cx: &mut TestAppContext) {
        assert_foreground_interrupt_does_not_wipe_prompt(cx, "agent input", "ctrl-c", 0x03);
    }

    #[gpui::test]
    fn passthrough_ctrl_d_discards_typeahead_before_the_shell_can_resume(cx: &mut TestAppContext) {
        // Ctrl-D only ends input on an empty line; with text it is an edit.
        assert_foreground_interrupt_does_not_wipe_prompt(cx, "", "ctrl-d", 0x04);
    }

    fn assert_foreground_interrupt_does_not_wipe_prompt(
        cx: &mut TestAppContext,
        pending: &str,
        chord: &str,
        byte: u8,
    ) {
        let (window, mut daemon) = harness(cx);
        window
            .update(cx, |view, window, cx| {
                assert!(!view.input_active(), "the foreground process owns input");
                view.typeahead.observe(RawInput::Text(pending), false);
                view.typeahead.observe(
                    RawInput::Key {
                        key: "up",
                        plain: true,
                    },
                    false,
                );

                view.on_key_down(
                    &KeyDownEvent {
                        keystroke: key(chord),
                        is_held: false,
                        prefer_character_input: false,
                    },
                    window,
                    cx,
                );
                // Exercise the consumers without draining their input first.
                view.adopt_typeahead();
                view.flush_typeahead();
                assert!(view.cmd.text().is_empty());
            })
            .unwrap();

        assert_eq!(next_input_until_timeout(&mut daemon), Some(vec![byte]));
        assert_eq!(
            next_input_until_timeout(&mut daemon),
            None,
            "resuming the shell must not synthesize Ctrl-U after {chord}"
        );
    }

    #[gpui::test]
    fn submitted_exit_typeahead_does_not_wipe_the_returned_prompt(cx: &mut TestAppContext) {
        let (window, mut daemon) = harness(cx);
        window
            .update(cx, |view, window, cx| {
                // Ordinary SSH need not take the alternate screen or identify
                // as an agent. Its input reaches the passthrough recorder.
                assert!(!view.input_active());
                for ch in ["e", "x", "i", "t"] {
                    type_char(view, ch, window, cx);
                }
                view.on_key_down(
                    &KeyDownEvent {
                        keystroke: key("enter"),
                        is_held: false,
                        prefer_character_input: false,
                    },
                    window,
                    cx,
                );
            })
            .unwrap();
        for bytes in [b"e", b"x", b"i", b"t", b"\r"] {
            assert_eq!(next_input_until_timeout(&mut daemon), Some(bytes.to_vec()));
        }

        prompt_ready(&window, cx, &mut daemon);
        window
            .update(cx, |view, _, _| {
                assert!(view.input_active());
                view.adopt_typeahead();
                view.flush_typeahead();
                assert!(
                    view.cmd.text().is_empty(),
                    "exit belongs to the finished session"
                );
            })
            .unwrap();
        assert_eq!(
            next_input_until_timeout(&mut daemon),
            None,
            "returning from exit must not inject Ctrl-U into the local prompt"
        );
    }

    #[gpui::test]
    fn ctrl_v_on_the_alternate_screen_reaches_the_pty_as_syn(cx: &mut TestAppContext) {
        let (window, mut daemon) = harness(cx);
        cx.update(|cx| cx.write_to_clipboard(ClipboardItem::new_string("echo hi".into())));
        alt_screen_ready(&window, cx, &mut daemon);
        window
            .update(cx, |view, window, cx| {
                assert!(!view.input_active(), "the full-screen program owns input");
                view.on_key_down(
                    &KeyDownEvent {
                        keystroke: key("ctrl-v"),
                        is_held: false,
                        prefer_character_input: false,
                    },
                    window,
                    cx,
                );
            })
            .unwrap();

        assert_eq!(next_input_until_timeout(&mut daemon), Some(vec![0x16]));
        assert_eq!(
            next_input_until_timeout(&mut daemon),
            None,
            "the clipboard must stay where it is: vim's Ctrl+V is blockwise select, not paste"
        );
    }

    #[gpui::test]
    fn shell_vi_mode_prompt_bypasses_the_local_editor(cx: &mut TestAppContext) {
        let (window, mut daemon) = harness(cx);
        DaemonMsg::Prompt {
            active: true,
            at_prompt: true,
            last_exit: None,
        }
        .encode(&mut daemon)
        .unwrap();
        DaemonMsg::Output(b"\x1b]133;V;1\x07\x1b]133;B\x07".to_vec())
            .encode(&mut daemon)
            .unwrap();

        for _ in 0..200 {
            cx.run_until_parked();
            let ready = window
                .update(cx, |view, _, _| {
                    view.terminal.shell_vi_mode() && view.terminal.zle_reading()
                })
                .unwrap();
            if ready {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        window
            .update(cx, |view, window, cx| {
                assert!(
                    !view.input_active(),
                    "shell vi-mode lets the shell line editor own prompt input"
                );
                type_char(view, "a", window, cx);
                assert_eq!(
                    view.cmd.text(),
                    "",
                    "vi-mode prompt input must not draw through the local overlay"
                );
            })
            .unwrap();
        assert_eq!(
            next_input_until_timeout(&mut daemon),
            Some(b"a".to_vec()),
            "shell vi-mode prompt input must reach the shell directly"
        );

        DaemonMsg::Prompt {
            active: true,
            at_prompt: true,
            last_exit: Some(0),
        }
        .encode(&mut daemon)
        .unwrap();
        DaemonMsg::Output(b"\x1b]133;V;0\x07\x1b]133;B\x07".to_vec())
            .encode(&mut daemon)
            .unwrap();
        for _ in 0..200 {
            cx.run_until_parked();
            let active = window.update(cx, |view, _, _| view.input_active()).unwrap();
            if active {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("an emacs-mode prompt should re-enable tty7's local editor");
    }

    fn wait_for_input_active(window: &gpui::WindowHandle<TerminalView>, cx: &mut TestAppContext) {
        for _ in 0..200 {
            cx.run_until_parked();
            let active = window.update(cx, |view, _, _| view.input_active()).unwrap();
            if active {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("the local editor never engaged at the prompt");
    }

    /// Handing the line back to the shell walks the cursor left once per
    /// character it sat before. Those are arrow keys like any other, so under
    /// DECCKM they have to be SS3 — and zsh's zle does turn DECCKM on, so this
    /// is the ordinary case rather than the exotic one.
    #[gpui::test]
    fn a_handoff_walks_the_cursor_back_in_ss3_under_app_cursor_mode(cx: &mut TestAppContext) {
        crate::core::config::pin_test_config_dir();
        let (window, mut daemon) = harness(cx);
        DaemonMsg::Output(b"\x1b[?1h".to_vec())
            .encode(&mut daemon)
            .unwrap();
        DaemonMsg::Prompt {
            active: true,
            at_prompt: true,
            last_exit: None,
        }
        .encode(&mut daemon)
        .unwrap();
        wait_for_input_active(&window, cx);

        window
            .update(cx, |view, window, cx| {
                assert!(
                    view.key_flags().app_cursor(),
                    "the shell asked for application cursor keys"
                );
                for ch in ["z", "z", "q", "q", "x"] {
                    type_char(view, ch, window, cx);
                }
                view.handle_editor_key(&key("left"), cx);
                view.handle_editor_key(&key("left"), cx);
                view.handoff_tab_to_shell(false, cx);
            })
            .unwrap();
        assert_eq!(
            next_input_until_timeout(&mut daemon),
            Some(b"zzqqx".to_vec())
        );
        assert_eq!(
            next_input_until_timeout(&mut daemon),
            Some(b"\x1bOD\x1bOD".to_vec()),
            "the cursor walks back in SS3, not CSI"
        );
    }

    #[gpui::test]
    fn tab_with_no_candidates_keeps_the_native_prompt_active(cx: &mut TestAppContext) {
        crate::core::config::pin_test_config_dir();
        let (window, mut daemon) = harness(cx);
        DaemonMsg::Prompt {
            active: true,
            at_prompt: true,
            last_exit: None,
        }
        .encode(&mut daemon)
        .unwrap();
        wait_for_input_active(&window, cx);

        window
            .update(cx, |view, _, cx| {
                for line in ["cat srcc", "ls --col", "zzqqx", ""] {
                    view.cmd.set(line);
                    view.complete_tab(true, cx);
                    assert!(
                        view.input_active(),
                        "0-match Tab on {line:?} must keep the native prompt active"
                    );
                    assert!(view.editor_handoff.is_none());
                    assert_eq!(view.cmd.text(), line);
                }
            })
            .unwrap();
        assert_eq!(
            next_input_until_timeout(&mut daemon),
            None,
            "0-match Tab must not hand the line to the shell PTY"
        );
    }

    #[gpui::test]
    fn handoff_stays_active_on_same_prompt_redraw_and_clears_on_command_cycle(
        cx: &mut TestAppContext,
    ) {
        let (window, mut daemon) = harness(cx);
        DaemonMsg::Prompt {
            active: true,
            at_prompt: true,
            last_exit: None,
        }
        .encode(&mut daemon)
        .unwrap();
        wait_for_input_active(&window, cx);

        window
            .update(cx, |view, window, cx| {
                for ch in ["z", "z", "q", "q", "x"] {
                    type_char(view, ch, window, cx);
                }
                assert_eq!(view.cmd.text(), "zzqqx");
                view.handoff_tab_to_shell(false, cx);
                assert_eq!(view.cmd.text(), "", "the line moved to the shell");
                assert!(
                    !view.input_active(),
                    "the shell owns the prompt after the handoff"
                );
            })
            .unwrap();
        assert_eq!(
            next_input_until_timeout(&mut daemon),
            Some(b"zzqqx".to_vec()),
            "the edited line ships ahead of the Tab"
        );
        assert_eq!(
            next_input_until_timeout(&mut daemon),
            Some(b"\t".to_vec()),
            "the Tab reaches the PTY instead of being swallowed"
        );

        DaemonMsg::Prompt {
            active: true,
            at_prompt: true,
            last_exit: None,
        }
        .encode(&mut daemon)
        .unwrap();
        for _ in 0..200 {
            cx.run_until_parked();
            let applied = window
                .update(cx, |view, _, _| view.terminal.prompt_seq() >= 2)
                .unwrap();
            if applied {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        window
            .update(cx, |view, _, _| {
                assert!(
                    !view.input_active(),
                    "a same-prompt redraw must not re-engage the editor"
                );
            })
            .unwrap();

        DaemonMsg::Prompt {
            active: true,
            at_prompt: false,
            last_exit: None,
        }
        .encode(&mut daemon)
        .unwrap();
        DaemonMsg::Prompt {
            active: true,
            at_prompt: true,
            last_exit: Some(0),
        }
        .encode(&mut daemon)
        .unwrap();
        wait_for_input_active(&window, cx);
    }

    #[gpui::test]
    fn ctrl_c_after_tab_handoff_returns_the_fresh_prompt_to_the_editor(cx: &mut TestAppContext) {
        crate::core::config::pin_test_config_dir();
        let (window, mut daemon) = harness(cx);
        DaemonMsg::Prompt {
            active: true,
            at_prompt: true,
            last_exit: None,
        }
        .encode(&mut daemon)
        .unwrap();
        wait_for_input_active(&window, cx);

        window
            .update(cx, |view, window, cx| {
                for ch in ["z", "z", "q", "q", "x"] {
                    type_char(view, ch, window, cx);
                }
                view.handoff_tab_to_shell(false, cx);
                assert!(!view.input_active(), "Tab handed this line to the shell");
                view.on_key_down(
                    &KeyDownEvent {
                        keystroke: key("ctrl-c"),
                        is_held: false,
                        prefer_character_input: false,
                    },
                    window,
                    cx,
                );
            })
            .unwrap();
        assert_eq!(
            next_input_until_timeout(&mut daemon),
            Some(b"zzqqx".to_vec())
        );
        assert_eq!(next_input_until_timeout(&mut daemon), Some(b"\t".to_vec()));
        assert_eq!(next_input_until_timeout(&mut daemon), Some(vec![0x03]));

        // Tab handoff never emitted C, so the shell integration reports the
        // interrupted prompt as another A/B while the daemon is still at_prompt.
        DaemonMsg::Prompt {
            active: true,
            at_prompt: true,
            last_exit: Some(130),
        }
        .encode(&mut daemon)
        .unwrap();
        wait_for_input_active(&window, cx);

        window
            .update(cx, |view, window, cx| {
                type_char(view, "n", window, cx);
                assert_eq!(
                    view.cmd.text(),
                    "n",
                    "the first character on the fresh line belongs to tty7's editor"
                );
            })
            .unwrap();
        assert_eq!(
            next_input_until_timeout(&mut daemon),
            None,
            "the fresh line must not keep going raw to the shell"
        );
    }

    #[gpui::test]
    fn a_late_remote_listing_leaves_a_line_the_editor_no_longer_owns_alone(
        cx: &mut TestAppContext,
    ) {
        crate::core::config::pin_test_config_dir();
        let (window, mut daemon) = harness(cx);
        DaemonMsg::Prompt {
            active: true,
            at_prompt: true,
            last_exit: None,
        }
        .encode(&mut daemon)
        .unwrap();
        wait_for_input_active(&window, cx);

        window
            .update(cx, |view, _, cx| {
                view.cmd.set("ls /nope/");
                view.arm_editor_handoff();
                assert!(!view.input_active(), "the shell owns this prompt already");

                let req =
                    super::completion::remote_path_request("ls /nope/", 9, "/home/u").unwrap();
                view.remote_path_results(req, "ls /nope/", 9, Vec::new(), cx);

                assert_eq!(
                    view.cmd.text(),
                    "ls /nope/",
                    "an empty listing must not hand off a line the editor no longer drives"
                );
            })
            .unwrap();
        assert_eq!(
            next_input_until_timeout(&mut daemon),
            None,
            "not one byte reached the wire"
        );
    }

    #[gpui::test]
    fn tab_completion_off_sends_every_tab_to_the_shell(cx: &mut TestAppContext) {
        let (window, mut daemon) = harness(cx);
        cx.update(|cx| {
            let mut cfg = cx.global::<Config>().clone();
            cfg.tab_completion = false;
            cx.set_global(cfg);
        });
        DaemonMsg::Prompt {
            active: true,
            at_prompt: true,
            last_exit: None,
        }
        .encode(&mut daemon)
        .unwrap();
        wait_for_input_active(&window, cx);

        window
            .update(cx, |view, window, cx| {
                for ch in ["c", "d", " "] {
                    type_char(view, ch, window, cx);
                }
                view.complete_tab(true, cx);
                assert!(view.completion.is_none(), "no tty7 menu while opted out");
                assert_eq!(view.cmd.text(), "");
            })
            .unwrap();
        assert_eq!(next_input_until_timeout(&mut daemon), Some(b"cd ".to_vec()));
        assert_eq!(next_input_until_timeout(&mut daemon), Some(b"\t".to_vec()));
    }

    fn dir_candidate(text: &str, start: usize, end: usize) -> completion::Candidate {
        completion::Candidate {
            text: text.into(),
            kind: CandidateKind::Dir,
            start,
            end,
            description: None,
            icon: None,
        }
    }

    #[gpui::test]
    fn accepting_a_candidate_quotes_it_for_the_shell(cx: &mut TestAppContext) {
        crate::core::config::pin_test_config_dir();
        let (window, _daemon) = harness(cx);
        window
            .update(cx, |view, _, _| {
                view.cmd.set("cd My");
                view.completion_insert(&dir_candidate("My Documents", 3, 5), 3);
                assert_eq!(
                    view.cmd.text(),
                    "cd 'My Documents'/",
                    "an unquoted candidate resplits into two arguments and the command breaks"
                );

                view.cmd.set("cd ~/My");
                view.completion_insert(&dir_candidate("~/My Documents", 3, 6), 3);
                assert_eq!(
                    view.cmd.text(),
                    "cd ~/'My Documents'/",
                    "the ~ stays outside the quotes so the shell still expands it"
                );

                view.cmd.set("git commit --mess");
                view.completion_insert(
                    &completion::Candidate {
                        text: "--message".into(),
                        kind: CandidateKind::Flag,
                        start: 11,
                        end: 17,
                        description: None,
                        icon: None,
                    },
                    11,
                );
                assert_eq!(view.cmd.text(), "git commit --message ");
            })
            .unwrap();
    }

    #[gpui::test]
    fn a_candidate_needing_escapes_is_never_half_applied(cx: &mut TestAppContext) {
        crate::core::config::pin_test_config_dir();
        let (window, _daemon) = harness(cx);
        window
            .update(cx, |view, _, cx| {
                view.cmd.set("cd My");
                let offered = view.offer_candidates(
                    "cd My",
                    3,
                    5,
                    vec![
                        dir_candidate("My Documents", 3, 5),
                        dir_candidate("My Music", 3, 5),
                    ],
                    0,
                    cx,
                );
                assert!(offered.is_some(), "two candidates open a menu");
                assert_eq!(
                    view.cmd.text(),
                    "cd My",
                    "the common prefix here is `My ` — writing it raw would break the line \
                     and the trailing space would close the menu on the next keystroke"
                );
            })
            .unwrap();
    }

    fn parsed(text: &str) -> super::super::generator::Parsed {
        super::super::generator::Parsed {
            text: text.into(),
            description: None,
        }
    }

    #[gpui::test]
    fn a_generator_that_supplies_no_match_closes_the_menu(cx: &mut TestAppContext) {
        crate::core::config::pin_test_config_dir();
        let (window, _daemon) = harness(cx);
        window
            .update(cx, |view, _, cx| {
                // `git ckout<Tab>`: no subcommand matches, but git's alias generator
                // is in flight, so the session opens empty and waits for it.
                view.cmd.set("ckout");
                let generation =
                    view.open_completion(CompletionSession::new(0, "ckout".into(), Vec::new(), 1));
                assert!(
                    view.completion.is_some(),
                    "the menu waits for its generator"
                );

                view.completion_merge(generation, Vec::new(), cx);
                assert!(
                    view.completion.is_none(),
                    "a menu that never got a candidate must not stay armed — it swallows \
                     every later Tab instead of handing the line to the shell"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn generator_results_that_match_nothing_close_the_menu(cx: &mut TestAppContext) {
        crate::core::config::pin_test_config_dir();
        let (window, _daemon) = harness(cx);
        window
            .update(cx, |view, _, cx| {
                view.cmd.set("ckout");
                let generation =
                    view.open_completion(CompletionSession::new(0, "ckout".into(), Vec::new(), 1));

                view.completion_merge(generation, vec![parsed("main"), parsed("release")], cx);
                assert!(
                    view.completion.is_none(),
                    "branches that match nothing typed are as good as no candidates at all"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn a_menu_waits_while_another_generator_is_still_in_flight(cx: &mut TestAppContext) {
        crate::core::config::pin_test_config_dir();
        let (window, _daemon) = harness(cx);
        window
            .update(cx, |view, _, cx| {
                view.cmd.set("ck");
                let generation =
                    view.open_completion(CompletionSession::new(0, "ck".into(), Vec::new(), 2));

                view.completion_merge(generation, Vec::new(), cx);
                assert!(
                    view.completion.is_some(),
                    "one generator came back empty, the other has not answered yet"
                );

                view.completion_merge(generation, vec![parsed("ckout-fix")], cx);
                let s = view
                    .completion
                    .as_ref()
                    .expect("the second one supplied a match");
                assert_eq!(s.filtered.len(), 1);
            })
            .unwrap();
    }

    #[gpui::test]
    fn case_insensitive_path_tab_keeps_the_native_prompt_active(cx: &mut TestAppContext) {
        crate::core::config::pin_test_config_dir();
        let (window, mut daemon) = harness(cx);
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = temp.path().to_path_buf();
        std::fs::write(dir.join("README.md"), b"").unwrap();
        std::fs::write(dir.join("README.zh-CN.md"), b"").unwrap();

        DaemonMsg::Cwd(dir.clone()).encode(&mut daemon).unwrap();
        DaemonMsg::Prompt {
            active: true,
            at_prompt: true,
            last_exit: None,
        }
        .encode(&mut daemon)
        .unwrap();
        wait_for_input_active(&window, cx);
        for _ in 0..200 {
            cx.run_until_parked();
            let ready = window
                .update(cx, |view, _, _| {
                    view.local_cwd().as_deref() == Some(dir.as_path())
                })
                .unwrap();
            if ready {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        window
            .update(cx, |view, window, cx| {
                for ch in ["c", "a", "t", " ", "r", "e", "a", "d", "m", "e"] {
                    type_char(view, ch, window, cx);
                }
                view.complete_tab(true, cx);
                assert!(
                    view.input_active(),
                    "case-insensitive path completion must keep the native prompt active"
                );
                assert!(view.editor_handoff.is_none());
                assert_eq!(view.cmd.text(), "cat README.");
                assert!(view.completion.is_some());

                view.commit_text("m", cx);
                let s = view
                    .completion
                    .as_ref()
                    .expect("completion should stay open after typing 'm'");
                assert_eq!(s.filtered.len(), 1);
                assert_eq!(s.selected().unwrap().text, "README.md");
            })
            .unwrap();
        assert_eq!(
            next_input_until_timeout(&mut daemon),
            None,
            "nothing should be handed to the shell PTY"
        );
    }

    #[gpui::test]
    fn fresh_prompt_start_mark_after_tab_handoff_returns_the_editor(cx: &mut TestAppContext) {
        crate::core::config::pin_test_config_dir();
        let (window, mut daemon) = harness(cx);
        DaemonMsg::Prompt {
            active: true,
            at_prompt: true,
            last_exit: None,
        }
        .encode(&mut daemon)
        .unwrap();
        wait_for_input_active(&window, cx);

        window
            .update(cx, |view, window, cx| {
                for ch in ["z", "z", "q", "q", "x"] {
                    type_char(view, ch, window, cx);
                }
                view.handoff_tab_to_shell(false, cx);
                assert!(!view.input_active(), "Tab handed this line to the shell");
            })
            .unwrap();
        assert_eq!(
            next_input_until_timeout(&mut daemon),
            Some(b"zzqqx".to_vec())
        );
        assert_eq!(next_input_until_timeout(&mut daemon), Some(b"\t".to_vec()));

        // Same-prompt redraw (only 133;B, no 133;A) must keep the handoff active.
        DaemonMsg::Output(b"\x1b]133;B\x07".to_vec())
            .encode(&mut daemon)
            .unwrap();
        DaemonMsg::Prompt {
            active: true,
            at_prompt: true,
            last_exit: None,
        }
        .encode(&mut daemon)
        .unwrap();
        for _ in 0..200 {
            cx.run_until_parked();
            let applied = window
                .update(cx, |view, _, _| view.terminal.prompt_seq() >= 2)
                .unwrap();
            if applied {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        window
            .update(cx, |view, _, _| {
                assert!(
                    !view.input_active(),
                    "same-prompt 133;B redraw must not re-engage the editor"
                );
            })
            .unwrap();

        // A fresh prompt (empty Enter / Ctrl+G / comment) emits live 133;A + 133;B
        // without 133;C and must return ownership to the native editor.
        DaemonMsg::Output(b"\x1b]133;A\x07\x1b]133;B\x07".to_vec())
            .encode(&mut daemon)
            .unwrap();
        wait_for_input_active(&window, cx);

        window
            .update(cx, |view, window, cx| {
                type_char(view, "n", window, cx);
                assert_eq!(
                    view.cmd.text(),
                    "n",
                    "typing on the fresh prompt must go to tty7's editor"
                );
            })
            .unwrap();
        assert_eq!(
            next_input_until_timeout(&mut daemon),
            None,
            "fresh prompt typing must not go raw to the shell"
        );
    }

    #[gpui::test]
    fn shell_vi_mode_prompt_input_is_not_typeahead(cx: &mut TestAppContext) {
        let (window, mut daemon) = harness(cx);
        DaemonMsg::Prompt {
            active: true,
            at_prompt: true,
            last_exit: None,
        }
        .encode(&mut daemon)
        .unwrap();
        DaemonMsg::Output(b"\x1b]133;V;1\x07\x1b]133;B\x07".to_vec())
            .encode(&mut daemon)
            .unwrap();

        for _ in 0..200 {
            cx.run_until_parked();
            let ready = window
                .update(cx, |view, _, _| {
                    !view.input_active()
                        && view.terminal.shell_vi_mode()
                        && view.terminal.zle_reading()
                })
                .unwrap();
            if ready {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        window
            .update(cx, |view, window, cx| {
                type_char(view, "i", window, cx);
            })
            .unwrap();
        assert_eq!(
            next_input_until_timeout(&mut daemon),
            Some(b"i".to_vec()),
            "vi prompt input is normal shell input, not deferred gap typeahead"
        );

        DaemonMsg::Output(b"\x1b]133;V;0\x07\x1b]133;B\x07".to_vec())
            .encode(&mut daemon)
            .unwrap();
        for _ in 0..200 {
            cx.run_until_parked();
            let active = window.update(cx, |view, _, _| view.input_active()).unwrap();
            if active {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        window
            .update(cx, |view, _, _| assert!(view.input_active()))
            .unwrap();
        assert_eq!(
            next_input_until_timeout(&mut daemon),
            None,
            "leaving shell vi-mode must not flush a stale typeahead wipe"
        );
    }

    #[gpui::test]
    fn shell_vi_mode_prompt_releases_gap_hold_without_stale_typeahead(cx: &mut TestAppContext) {
        let (window, mut daemon) = harness(cx);
        DaemonMsg::Prompt {
            active: true,
            at_prompt: false,
            last_exit: None,
        }
        .encode(&mut daemon)
        .unwrap();
        for _ in 0..200 {
            cx.run_until_parked();
            let gap = window
                .update(cx, |view, _, _| {
                    view.terminal.shell_active() && !view.terminal.at_prompt()
                })
                .unwrap();
            if gap {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        window
            .update(cx, |view, _, cx| view.commit_text("ls", cx))
            .unwrap();

        DaemonMsg::Prompt {
            active: true,
            at_prompt: true,
            last_exit: Some(0),
        }
        .encode(&mut daemon)
        .unwrap();
        DaemonMsg::Output(b"\x1b]133;V;1\x07\x1b]133;B\x07".to_vec())
            .encode(&mut daemon)
            .unwrap();
        for _ in 0..200 {
            cx.run_until_parked();
            let ready = window
                .update(cx, |view, _, _| {
                    view.terminal.shell_vi_mode() && view.terminal.zle_reading()
                })
                .unwrap();
            if ready {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        cx.executor().advance_clock(HOLD_WINDOW * 2);
        cx.run_until_parked();
        assert_eq!(
            next_input_until_timeout(&mut daemon),
            Some(b"ls".to_vec()),
            "gap text typed before a vi prompt must reach the shell"
        );

        DaemonMsg::Output(b"\x1b]133;V;0\x07\x1b]133;B\x07".to_vec())
            .encode(&mut daemon)
            .unwrap();
        for _ in 0..200 {
            cx.run_until_parked();
            let active = window.update(cx, |view, _, _| view.input_active()).unwrap();
            if active {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        window
            .update(cx, |view, _, _| {
                assert!(view.input_active());
                assert_eq!(
                    view.cmd.text(),
                    "",
                    "gap text consumed at the vi prompt must not resurrect in the editor"
                );
            })
            .unwrap();
        assert_eq!(
            next_input_until_timeout(&mut daemon),
            None,
            "no stale ^U wipe once the vi prompt consumed the gap text"
        );
    }

    fn key(spec: &str) -> gpui::Keystroke {
        gpui::Keystroke::parse(spec).expect("valid keystroke spec")
    }

    #[test]
    fn shim_detection_names_known_wrappers_only() {
        assert_eq!(known_pty_shim("zsh (kiro-cli-term)"), Some("kiro-cli-term"));
        assert_eq!(known_pty_shim("figterm"), Some("figterm"));
        assert_eq!(known_pty_shim("qterm"), Some("qterm"));
        assert_eq!(known_pty_shim("ssh"), None);
        assert_eq!(known_pty_shim("wezterm"), None);
        assert_eq!(known_pty_shim(""), None);
        assert!(integration_notice_message(Some("kiro-cli-term")).contains("kiro-cli-term"));
        assert!(!integration_notice_message(None).contains("intercepting"));
    }

    #[gpui::test]
    fn ctrl_r_without_integration_raises_the_notice_once(cx: &mut TestAppContext) {
        crate::core::config::pin_test_config_dir();

        let (window, _daemon) = harness(cx);
        window
            .update(cx, |view, window, cx| {
                let ctrl_r = KeyDownEvent {
                    keystroke: key("ctrl-r"),
                    is_held: false,
                    prefer_character_input: false,
                };
                view.on_key_down(&ctrl_r, window, cx);
                assert!(
                    view.integration_notice.is_none(),
                    "the grace window stays silent"
                );

                view.created_at = std::time::Instant::now() - INTEGRATION_GRACE * 2;
                view.on_key_down(&ctrl_r, window, cx);
                assert!(
                    view.integration_notice.is_some(),
                    "Ctrl+R raises the notice"
                );
                cx.notify();
            })
            .unwrap();

        cx.run_until_parked();
        window
            .update(cx, |view, window, cx| {
                assert!(
                    view.integration_notice.is_some(),
                    "the notice survives a real render pass"
                );

                let ctrl_r = KeyDownEvent {
                    keystroke: key("ctrl-r"),
                    is_held: false,
                    prefer_character_input: false,
                };
                view.on_key_down(&ctrl_r, window, cx);
                assert!(
                    view.integration_notice.is_none(),
                    "a keystroke dismisses the notice"
                );
                view.on_key_down(&ctrl_r, window, cx);
                assert!(
                    view.integration_notice.is_none(),
                    "the notice is one-shot per pane"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn insert_newline_action_extends_the_line_and_enter_submits_it(cx: &mut TestAppContext) {
        let dir = std::env::temp_dir().join(format!("tty7-covtest-{}", std::process::id()));
        std::fs::create_dir_all(&dir).ok();
        crate::core::config::set_config_dir(dir);

        let (window, mut daemon) = harness(cx);
        prompt_ready(&window, cx, &mut daemon);

        window
            .update(cx, |view, _, cx| {
                assert!(view.input_active(), "the editor owns an idle prompt");
                view.commit_text("echo a", cx);
                view.insert_newline_action(cx);
                view.commit_text("echo b", cx);
                assert_eq!(view.cmd.text(), "echo a\necho b");

                view.handle_editor_key(&key("enter"), cx);
                assert!(view.cmd.is_empty(), "Enter submits the whole buffer");
            })
            .unwrap();
        assert_eq!(
            next_input_until_timeout(&mut daemon),
            Some(b"echo a\recho b\r".to_vec()),
            "the multi-line command reaches the PTY in one submit"
        );
    }

    #[gpui::test]
    fn insert_newline_action_closes_the_completion_menu_but_enter_still_accepts(
        cx: &mut TestAppContext,
    ) {
        let (window, mut daemon) = harness(cx);
        prompt_ready(&window, cx, &mut daemon);

        let candidate = |text: &str| completion::Candidate {
            text: text.to_string(),
            kind: CandidateKind::Command,
            start: 4,
            end: 4,
            description: None,
            icon: None,
        };

        window
            .update(cx, |view, _, cx| {
                view.cmd.set_with_cursor("git ", 4);
                view.open_completion(CompletionSession::new(
                    4,
                    String::new(),
                    vec![candidate("status")],
                    0,
                ));

                view.insert_newline_action(cx);
                assert!(
                    view.completion.is_none(),
                    "the newline ends the completed word, so the menu closes"
                );
                assert_eq!(view.cmd.text(), "git \n");

                view.cmd.set_with_cursor("git ", 4);
                view.open_completion(CompletionSession::new(
                    4,
                    String::new(),
                    vec![candidate("status")],
                    0,
                ));
                view.handle_editor_key(&key("enter"), cx);
                assert_eq!(view.cmd.text(), "git status ");
            })
            .unwrap();
    }

    #[gpui::test]
    fn shift_enter_reaches_a_foreground_tui_with_kitty_encoding(cx: &mut TestAppContext) {
        crate::core::config::pin_test_config_dir();
        let (window, mut daemon) = harness_on(cx, PtySource::LocalConpty);
        cx.update(|cx| crate::ui::keymap::init(cx));
        DaemonMsg::Output(b"\x1b[>1u".to_vec())
            .encode(&mut daemon)
            .unwrap();
        for _ in 0..200 {
            cx.run_until_parked();
            if window
                .update(cx, |view, _, _| view.key_flags().kitty_active())
                .unwrap()
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        window
            .update(cx, |view, window, cx| {
                assert!(!view.input_active(), "the foreground TUI owns input");
                window.activate_window();
                view.focus_handle.focus(window, cx);
            })
            .unwrap();

        let mut vcx = gpui::VisualTestContext::from_window(window.into(), cx);
        vcx.simulate_keystrokes("shift-enter");

        assert_eq!(
            next_input_until_timeout(&mut daemon),
            Some(b"\x1b[13;2u".to_vec())
        );

        vcx.simulate_keystrokes("ctrl-j");
        assert_eq!(
            next_input_until_timeout(&mut daemon),
            Some(b"\x1b[106;5u".to_vec())
        );
    }

    #[gpui::test]
    fn shift_enter_reaches_a_foreground_tui_as_lf_without_kitty(cx: &mut TestAppContext) {
        crate::core::config::pin_test_config_dir();
        let (window, mut daemon) = harness_on(cx, PtySource::Raw);
        cx.update(|cx| crate::ui::keymap::init(cx));
        window
            .update(cx, |view, window, cx| {
                assert!(!view.input_active(), "the foreground TUI owns input");
                window.activate_window();
                view.focus_handle.focus(window, cx);
            })
            .unwrap();

        let mut vcx = gpui::VisualTestContext::from_window(window.into(), cx);
        vcx.simulate_keystrokes("shift-enter");

        assert_eq!(next_input_until_timeout(&mut daemon), Some(b"\n".to_vec()));

        vcx.simulate_keystrokes("ctrl-j");
        assert_eq!(next_input_until_timeout(&mut daemon), Some(b"\n".to_vec()));
    }

    /// Claude Code's fullscreen mode owns its selection and binds copy to
    /// Cmd+C, which it can only see when the terminal reports Super. With
    /// nothing selected in the pane, the chord reaches it as kitty spells it.
    #[gpui::test]
    fn cmd_c_with_nothing_selected_reaches_a_kitty_tui_with_super(cx: &mut TestAppContext) {
        crate::core::config::pin_test_config_dir();
        let (window, mut daemon) = harness_on(cx, PtySource::Raw);
        cx.update(|cx| crate::ui::keymap::init(cx));
        DaemonMsg::Output(b"\x1b[>1u".to_vec())
            .encode(&mut daemon)
            .unwrap();
        for _ in 0..200 {
            cx.run_until_parked();
            if window
                .update(cx, |view, _, _| view.key_flags().kitty_active())
                .unwrap()
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        window
            .update(cx, |view, window, cx| {
                assert!(!view.input_active(), "the foreground TUI owns input");
                assert!(!view.has_selection());
                window.activate_window();
                view.focus_handle.focus(window, cx);
            })
            .unwrap();

        let mut vcx = gpui::VisualTestContext::from_window(window.into(), cx);
        vcx.simulate_keystrokes("cmd-c");
        assert_eq!(
            next_input_until_timeout(&mut daemon),
            Some(b"\x1b[99;9u".to_vec())
        );

        vcx.simulate_keystrokes("cmd-shift-c");
        assert_eq!(
            next_input_until_timeout(&mut daemon),
            Some(b"\x1b[99;10u".to_vec())
        );

        // Only Cmd+C is said: ⌃⌘F and ⌃⌘Space belong to the menu, Copy Raw
        // with nothing selected sends nothing, and Cmd+X stays silent because
        // it falls through even over a terminal selection. The next key is
        // the first thing the PTY sees.
        vcx.simulate_keystrokes("cmd-x");
        vcx.simulate_keystrokes("ctrl-cmd-f");
        vcx.simulate_keystrokes("ctrl-cmd-space");
        vcx.simulate_keystrokes("cmd-alt-c");
        vcx.simulate_keystrokes("ctrl-a");
        assert_eq!(
            next_input_until_timeout(&mut daemon),
            Some(b"\x1b[97;5u".to_vec())
        );
    }

    /// Without the kitty protocol there is no way to say Cmd, so the chord
    /// still sends nothing: the next key is the first thing the PTY sees.
    #[gpui::test]
    fn cmd_c_with_nothing_selected_sends_nothing_without_kitty(cx: &mut TestAppContext) {
        crate::core::config::pin_test_config_dir();
        let (window, mut daemon) = harness_on(cx, PtySource::Raw);
        cx.update(|cx| crate::ui::keymap::init(cx));
        window
            .update(cx, |view, window, cx| {
                assert!(!view.input_active(), "the foreground TUI owns input");
                window.activate_window();
                view.focus_handle.focus(window, cx);
            })
            .unwrap();

        let mut vcx = gpui::VisualTestContext::from_window(window.into(), cx);
        vcx.simulate_keystrokes("cmd-c");
        vcx.simulate_keystrokes("ctrl-a");
        assert_eq!(next_input_until_timeout(&mut daemon), Some(vec![0x01]));
    }

    /// Off macOS Copy is Ctrl+Shift+C, and Claude Code's fullscreen mode binds
    /// its own copy to the same chord. With nothing selected in the pane and
    /// the kitty protocol on, the chord reaches the app instead of dying in
    /// the Copy action.
    #[cfg(not(target_os = "macos"))]
    #[gpui::test]
    fn ctrl_shift_c_with_nothing_selected_reaches_a_kitty_tui(cx: &mut TestAppContext) {
        let (window, mut daemon) = harness_on(cx, PtySource::Raw);
        cx.update(|cx| crate::ui::keymap::init(cx));
        DaemonMsg::Output(b"\x1b[>1u".to_vec())
            .encode(&mut daemon)
            .unwrap();
        for _ in 0..200 {
            cx.run_until_parked();
            if window
                .update(cx, |view, _, _| view.key_flags().kitty_active())
                .unwrap()
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        window
            .update(cx, |view, window, cx| {
                assert!(!view.input_active(), "the foreground TUI owns input");
                assert!(!view.has_selection());
                window.activate_window();
                view.focus_handle.focus(window, cx);
            })
            .unwrap();

        let mut vcx = gpui::VisualTestContext::from_window(window.into(), cx);
        vcx.simulate_keystrokes("ctrl-shift-c");
        assert_eq!(
            next_input_until_timeout(&mut daemon),
            Some(b"\x1b[99;6u".to_vec())
        );
    }

    /// Dispatching `CopyText` from a menu or command palette (not a keystroke)
    /// must not hijack the next unrelated key press.
    #[gpui::test]
    fn dispatched_copy_action_does_not_hijack_next_keystroke(cx: &mut TestAppContext) {
        crate::core::config::pin_test_config_dir();
        let (window, mut daemon) = harness_on(cx, PtySource::Raw);
        cx.update(|cx| crate::ui::keymap::init(cx));
        DaemonMsg::Output(b"\x1b[>1u".to_vec())
            .encode(&mut daemon)
            .unwrap();
        for _ in 0..200 {
            cx.run_until_parked();
            if window
                .update(cx, |view, _, _| view.key_flags().kitty_active())
                .unwrap()
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        window
            .update(cx, |view, window, cx| {
                window.activate_window();
                view.focus_handle.focus(window, cx);
                window.dispatch_action(Box::new(CopyText), cx);
            })
            .unwrap();

        let mut vcx = gpui::VisualTestContext::from_window(window.into(), cx);
        // Cmd+C should still go through `handle_cmd_shortcut` / Super path,
        // not be swallowed as an unencoded `CopyText` hand-back.
        vcx.simulate_keystrokes("cmd-c");
        assert_eq!(
            next_input_until_timeout(&mut daemon),
            Some(b"\x1b[99;9u".to_vec())
        );
    }

    /// Without the kitty protocol Ctrl+Shift+C has no spelling but ETX, which
    /// would interrupt the foreground program, so Copy keeps it: the next key
    /// is the first thing the PTY sees.
    #[cfg(not(target_os = "macos"))]
    #[gpui::test]
    fn ctrl_shift_c_with_nothing_selected_sends_nothing_without_kitty(cx: &mut TestAppContext) {
        let (window, mut daemon) = harness_on(cx, PtySource::Raw);
        cx.update(|cx| crate::ui::keymap::init(cx));
        window
            .update(cx, |view, window, cx| {
                assert!(!view.input_active(), "the foreground TUI owns input");
                window.activate_window();
                view.focus_handle.focus(window, cx);
            })
            .unwrap();

        let mut vcx = gpui::VisualTestContext::from_window(window.into(), cx);
        vcx.simulate_keystrokes("ctrl-shift-c");
        vcx.simulate_keystrokes("ctrl-a");
        assert_eq!(next_input_until_timeout(&mut daemon), Some(vec![0x01]));
    }

    /// A selection in the pane is still tty7's to copy, kitty or not: the
    /// chord copies it and the app hears nothing.
    #[cfg(not(target_os = "macos"))]
    #[gpui::test]
    fn ctrl_shift_c_copies_a_pane_selection_under_kitty(cx: &mut TestAppContext) {
        let (window, mut daemon) = harness_on(cx, PtySource::Raw);
        cx.update(|cx| crate::ui::keymap::init(cx));
        DaemonMsg::Output(b"\x1b[>1uhello".to_vec())
            .encode(&mut daemon)
            .unwrap();
        for _ in 0..200 {
            cx.run_until_parked();
            let ready = window
                .update(cx, |view, _, _| {
                    // key_flags takes the term lock itself: ask it first.
                    let kitty = view.key_flags().kitty_active();
                    let term = view.terminal.term.lock();
                    kitty && term.grid()[Line(0)][Column(4)].c == 'o'
                })
                .unwrap();
            if ready {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        window
            .update(cx, |view, window, cx| {
                let mut sel = Selection::new(
                    SelectionType::Simple,
                    Point::new(Line(0), Column(0)),
                    Side::Left,
                );
                sel.update(Point::new(Line(0), Column(4)), Side::Right);
                view.terminal.term.lock().selection = Some(sel);
                window.activate_window();
                view.focus_handle.focus(window, cx);
            })
            .unwrap();

        let mut vcx = gpui::VisualTestContext::from_window(window.into(), cx);
        vcx.simulate_keystrokes("ctrl-shift-c");
        assert_eq!(
            vcx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text())),
            Some("hello".to_string())
        );
        vcx.simulate_keystrokes("ctrl-a");
        assert_eq!(
            next_input_until_timeout(&mut daemon),
            Some(b"\x1b[97;5u".to_vec())
        );
    }

    /// A shell can turn the kitty protocol on at a prompt the editor owns.
    /// There Ctrl+Shift+C must not reach the editor, which reads it as Ctrl+C,
    /// nor the PTY: the line stays as typed and nothing is sent.
    #[cfg(not(target_os = "macos"))]
    #[gpui::test]
    fn ctrl_shift_c_at_an_editor_prompt_under_kitty_sends_nothing(cx: &mut TestAppContext) {
        let (window, mut daemon) = harness_on(cx, PtySource::Raw);
        cx.update(|cx| crate::ui::keymap::init(cx));
        prompt_ready(&window, cx, &mut daemon);
        DaemonMsg::Output(b"\x1b[>1u".to_vec())
            .encode(&mut daemon)
            .unwrap();
        for _ in 0..200 {
            cx.run_until_parked();
            if window
                .update(cx, |view, _, _| view.key_flags().kitty_active())
                .unwrap()
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        window
            .update(cx, |view, window, cx| {
                assert!(view.input_active(), "the editor owns the prompt");
                assert!(view.key_flags().kitty_active());
                view.commit_text("echo hi", cx);
                window.activate_window();
                view.focus_handle.focus(window, cx);
            })
            .unwrap();

        let mut vcx = gpui::VisualTestContext::from_window(window.into(), cx);
        vcx.simulate_keystrokes("ctrl-shift-c");
        assert_eq!(next_input_until_timeout(&mut daemon), None);
        window
            .update(&mut vcx, |view, _, _| {
                assert_eq!(view.cmd.text(), "echo hi")
            })
            .unwrap();
    }

    /// Of a two-keystroke Copy binding the key handler would see only the last
    /// keystroke -- Ctrl+C for `ctrl-k ctrl-c`, an interrupt -- so with such a
    /// binding Copy hands nothing back, even under kitty with nothing selected.
    #[cfg(not(target_os = "macos"))]
    #[gpui::test]
    fn a_two_keystroke_copy_binding_hands_nothing_back(cx: &mut TestAppContext) {
        let (window, mut daemon) = harness_on(cx, PtySource::Raw);
        cx.update(|cx| {
            crate::ui::keymap::init(cx);
            cx.bind_keys([gpui::KeyBinding::new(
                "ctrl-k ctrl-c",
                CopyText,
                Some("Terminal"),
            )]);
        });
        DaemonMsg::Output(b"\x1b[>1u".to_vec())
            .encode(&mut daemon)
            .unwrap();
        for _ in 0..200 {
            cx.run_until_parked();
            if window
                .update(cx, |view, _, _| view.key_flags().kitty_active())
                .unwrap()
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        window
            .update(cx, |view, window, cx| {
                assert!(!view.input_active(), "the foreground TUI owns input");
                window.activate_window();
                view.focus_handle.focus(window, cx);
            })
            .unwrap();

        let mut vcx = gpui::VisualTestContext::from_window(window.into(), cx);
        vcx.simulate_keystrokes("ctrl-k ctrl-c");
        vcx.simulate_keystrokes("ctrl-a");
        assert_eq!(
            next_input_until_timeout(&mut daemon),
            Some(b"\x1b[97;5u".to_vec())
        );
    }

    #[gpui::test]
    fn newline_chords_reach_conpty_as_ctrl_j_without_kitty(cx: &mut TestAppContext) {
        let (window, mut daemon) = harness_on(cx, PtySource::LocalConpty);
        cx.update(|cx| crate::ui::keymap::init(cx));
        window
            .update(cx, |view, window, cx| {
                assert!(!view.input_active());
                window.activate_window();
                view.focus_handle.focus(window, cx);
            })
            .unwrap();

        let mut vcx = gpui::VisualTestContext::from_window(window.into(), cx);
        for chord in ["shift-enter", "ctrl-j"] {
            vcx.simulate_keystrokes(chord);
            assert_eq!(
                next_input_until_timeout(&mut daemon),
                Some(b"\x1b[74;36;10;1;8;1_\x1b[74;36;10;0;8;1_".to_vec()),
                "{chord} must preserve Ctrl+J for native console readers"
            );
        }
    }

    #[gpui::test]
    fn alt_enter_keeps_its_legacy_encoding_in_a_foreground_tui(cx: &mut TestAppContext) {
        crate::core::config::pin_test_config_dir();
        let (window, mut daemon) = harness(cx);
        cx.update(|cx| crate::ui::keymap::init(cx));
        window
            .update(cx, |view, window, cx| {
                assert!(!view.input_active(), "the foreground TUI owns input");
                window.activate_window();
                view.focus_handle.focus(window, cx);
            })
            .unwrap();

        let mut vcx = gpui::VisualTestContext::from_window(window.into(), cx);
        vcx.simulate_keystrokes("alt-enter");

        assert_eq!(
            next_input_until_timeout(&mut daemon),
            Some(b"\x1b\r".to_vec())
        );
    }

    #[gpui::test]
    fn insert_newline_action_declines_when_the_editor_is_not_live(cx: &mut TestAppContext) {
        let (window, _daemon) = harness(cx);
        window
            .update(cx, |view, _, cx| {
                view.cmd.set("keep me");
                view.terminal.exited = true;
                assert!(!view.input_active());
                view.insert_newline_action(cx);
                assert_eq!(view.cmd.text(), "keep me", "no newline inserted");
            })
            .unwrap();
    }

    #[gpui::test]
    fn the_keymap_routes_both_newline_chords_to_the_action(cx: &mut TestAppContext) {
        let (window, mut daemon) = harness(cx);
        cx.update(|cx| crate::ui::keymap::init(cx));
        prompt_ready(&window, cx, &mut daemon);
        window
            .update(cx, |view, window, cx| {
                window.activate_window();
                view.focus_handle.focus(window, cx);
                view.commit_text("echo a", cx);
            })
            .unwrap();

        let mut vcx = gpui::VisualTestContext::from_window(window.into(), cx);
        vcx.simulate_keystrokes("shift-enter");
        vcx.simulate_keystrokes("alt-enter");
        window
            .update(cx, |view, _, _| {
                assert_eq!(
                    view.cmd.text(),
                    "echo a\n\n",
                    "both chords dispatched InsertNewline instead of submitting"
                );
            })
            .unwrap();

        cx.update(|cx| crate::ui::keymap::rebind(cx));
        vcx.simulate_keystrokes("shift-enter");
        window
            .update(cx, |view, _, _| {
                assert_eq!(
                    view.cmd.text(),
                    "echo a\n\n\n",
                    "the chord survives a rebind"
                );
            })
            .unwrap();
    }

    /// The whole chain for #834, through the real dispatch tree: F3 is bound
    /// to Find Next off macOS, and gpui matches bindings before the pane's key
    /// handler. With no find bar open the action gives the key back, the pane
    /// encodes it, and PSReadLine's CharacterSearch gets its `\EOR`.
    ///
    /// F7 has no binding at all and is the control: it takes the same route
    /// with nothing to fall through.
    #[cfg(not(target_os = "macos"))]
    #[gpui::test]
    fn an_unused_find_binding_gives_f3_back_to_the_shell(cx: &mut TestAppContext) {
        let (window, mut daemon) = harness(cx);
        cx.update(|cx| crate::ui::keymap::init(cx));
        prompt_ready(&window, cx, &mut daemon);
        window
            .update(cx, |view, window, cx| {
                window.activate_window();
                view.focus_handle.focus(window, cx);
                view.commit_text("echo a", cx);
            })
            .unwrap();

        let mut vcx = gpui::VisualTestContext::from_window(window.into(), cx);
        for (chord, seq) in [("f3", b"\x1bOR".to_vec()), ("f7", b"\x1b[18~".to_vec())] {
            window
                .update(cx, |view, _, _| {
                    // The previous handoff gave this prompt to the shell for
                    // good; take it back so both keys are tested from the
                    // same starting state.
                    view.editor_handoff = None;
                    view.cmd.set("echo a");
                    assert!(view.search.is_none(), "no find bar is open");
                })
                .unwrap();
            vcx.simulate_keystrokes(chord);
            window
                .update(cx, |view, _, _| {
                    assert!(view.search.is_none(), "{chord} did not open the find bar");
                    assert_eq!(view.cmd.text(), "", "{chord} handed the line over");
                })
                .unwrap();
            assert_eq!(
                next_input_until_timeout(&mut daemon),
                Some(b"echo a".to_vec()),
                "{chord} puts the line on the shell's prompt first"
            );
            assert_eq!(
                next_input_until_timeout(&mut daemon),
                Some(seq),
                "{chord} reaches the PTY"
            );
        }
    }

    #[gpui::test]
    fn ctrl_r_fuzzy_search_accepts_into_the_editor(cx: &mut TestAppContext) {
        let (window, _daemon) = harness(cx);
        window
            .update(cx, |view, _, cx| {
                view.history = ["git status", "cargo build", "git commit -m x"]
                    .into_iter()
                    .map(String::from)
                    .collect();
                view.history_frecency = vec![0.0; view.history.len()];

                view.handle_editor_key(&key("ctrl-r"), cx);
                assert!(view.reverse_search.is_some(), "Ctrl+R opens the search");
                view.commit_text("gst", cx);
                assert_eq!(
                    view.reverse_search
                        .as_ref()
                        .and_then(|rs| rs.selected_line(&view.history)),
                    Some("git status")
                );
                view.handle_editor_key(&key("enter"), cx);
                assert!(view.reverse_search.is_none(), "Enter closes the search");
                assert_eq!(view.cmd.text(), "git status");
            })
            .unwrap();
    }

    #[gpui::test]
    fn ctrl_r_starts_with_the_text_left_of_the_cursor(cx: &mut TestAppContext) {
        let (window, _daemon) = harness(cx);
        window
            .update(cx, |view, _, cx| {
                view.history = ["git status", "echo hello", "git log", "ls"]
                    .into_iter()
                    .map(String::from)
                    .collect();
                view.history_frecency = vec![0.0; view.history.len()];

                view.cmd.set("git");
                view.handle_editor_key(&key("ctrl-r"), cx);
                let rs = view
                    .reverse_search
                    .as_ref()
                    .expect("Ctrl+R opens the search");
                assert_eq!(rs.query(), "git");
                assert_eq!(rs.selected_line(&view.history), Some("git log"));

                // Ctrl+A parks the cursor at the start, so nothing is left to
                // seed the query with and the whole history is listed.
                view.reverse_search = None;
                view.cmd.set_with_cursor("git", 0);
                view.handle_editor_key(&key("ctrl-r"), cx);
                let rs = view
                    .reverse_search
                    .as_ref()
                    .expect("Ctrl+R opens the search");
                assert_eq!(rs.query(), "");
                assert_eq!(rs.selected_line(&view.history), Some("ls"));
            })
            .unwrap();
    }

    #[gpui::test]
    fn ctrl_r_steps_matches_and_cmd_enter_runs(cx: &mut TestAppContext) {
        crate::core::config::pin_test_config_dir();

        let (window, mut daemon) = harness(cx);
        window
            .update(cx, |view, _, cx| {
                view.history = ["git status", "cargo build", "git commit -m x"]
                    .into_iter()
                    .map(String::from)
                    .collect();
                view.history_frecency = vec![0.0; view.history.len()];

                view.handle_editor_key(&key("ctrl-r"), cx);
                view.commit_text("git", cx);
                assert_eq!(
                    view.reverse_search
                        .as_ref()
                        .and_then(|rs| rs.selected_line(&view.history)),
                    Some("git commit -m x")
                );
                view.handle_editor_key(&key("ctrl-r"), cx);
                assert_eq!(
                    view.reverse_search
                        .as_ref()
                        .and_then(|rs| rs.selected_line(&view.history)),
                    Some("git status")
                );
                view.handle_editor_key(&key("cmd-enter"), cx);
                assert!(view.reverse_search.is_none());
                assert!(view.cmd.is_empty(), "submit clears the editor");
            })
            .unwrap();
        assert_eq!(
            next_input_until_timeout(&mut daemon),
            Some(b"git status\r".to_vec()),
            "Cmd+Enter ships the selected line to the PTY"
        );
    }

    /// The second half of #834. Even once the encoder knew the F keys, the
    /// inline editor still ate them: `handle_editor_key` had no arm for a
    /// named key it does not bind, so F8 fell out of the bottom of the match
    /// and died on a `cx.notify()`. PSReadLine's HistorySearchBackward acts on
    /// the line that is on the prompt, so the fix is the unknown-chord route —
    /// the line goes over first, then the key.
    #[gpui::test]
    fn function_keys_hand_the_line_to_the_shell(cx: &mut TestAppContext) {
        let (window, mut daemon) = harness(cx);
        for (chord, seq) in [
            ("f8", b"\x1b[19~".to_vec()),
            ("shift-f8", b"\x1b[19;2~".to_vec()),
            ("alt-f7", b"\x1b[18;3~".to_vec()),
            ("f3", b"\x1bOR".to_vec()),
        ] {
            window
                .update(cx, |view, _, cx| {
                    view.cmd.set("git st");
                    view.handle_editor_key(&key(chord), cx);
                    assert_eq!(view.cmd.text(), "", "{chord} handed the line over");
                })
                .unwrap();
            assert_eq!(
                next_input_until_timeout(&mut daemon),
                Some(b"git st".to_vec()),
                "{chord} puts the line on the shell's prompt first"
            );
            assert_eq!(
                next_input_until_timeout(&mut daemon),
                Some(seq),
                "{chord} follows the line"
            );
        }
    }

    #[gpui::test]
    fn ctrl_j_and_ctrl_m_submit_the_line_like_enter(cx: &mut TestAppContext) {
        crate::core::config::pin_test_config_dir();

        let (window, mut daemon) = harness(cx);
        for (chord, line) in [("ctrl-j", "echo j"), ("ctrl-m", "echo m")] {
            window
                .update(cx, |view, _, cx| {
                    view.cmd.set(line);
                    view.handle_editor_key(&key(chord), cx);
                    assert!(view.cmd.is_empty(), "{chord} clears the editor");
                })
                .unwrap();
            assert_eq!(
                next_input_until_timeout(&mut daemon),
                Some(format!("{line}\r").into_bytes()),
                "{chord} ships the line to the PTY"
            );
        }
    }

    #[gpui::test]
    fn history_search_off_sends_ctrl_r_to_the_shell(cx: &mut TestAppContext) {
        let (window, mut daemon) = harness(cx);
        cx.update(|cx| {
            let mut cfg = cx.global::<Config>().clone();
            cfg.history_search = false;
            cx.set_global(cfg);
        });
        window
            .update(cx, |view, _, cx| {
                view.history = ["git status"].into_iter().map(String::from).collect();
                view.history_frecency = vec![0.0; view.history.len()];
                view.cmd.set("gi");
                view.handle_editor_key(&key("ctrl-r"), cx);
                assert!(
                    view.reverse_search.is_none(),
                    "no tty7 menu while opted out"
                );
                assert_eq!(view.cmd.text(), "", "the line went to the shell");
            })
            .unwrap();
        assert_eq!(next_input_until_timeout(&mut daemon), Some(b"gi".to_vec()));
        assert_eq!(
            next_input_until_timeout(&mut daemon),
            Some(vec![0x12]),
            "the raw ^R follows the handed-over line"
        );
    }

    /// The whole point of `prompt_editor: false`: a prefix and an arrow key
    /// reach the PTY at a live OSC 133 prompt, so the shell's own line editor
    /// (zsh's ZLE, readline) runs the widget bound there — including a history
    /// widget reading the shell's own, shared history.
    #[gpui::test]
    fn prompt_editor_off_hands_typing_and_arrows_to_the_shell(cx: &mut TestAppContext) {
        let (window, mut daemon) = harness(cx);
        DaemonMsg::Prompt {
            active: true,
            at_prompt: true,
            last_exit: None,
        }
        .encode(&mut daemon)
        .unwrap();
        // The editor engages first: this is a pane with working shell
        // integration, which the mode has to keep working.
        wait_for_input_active(&window, cx);

        window
            .update(cx, |view, window, cx| {
                view.history = ["quit"].into_iter().map(String::from).collect();
                view.history_frecency = vec![0.0; view.history.len()];
                view.set_prompt_editor(false, cx);
                assert!(
                    !view.input_active(),
                    "the shell owns the prompt in native input mode"
                );
                assert!(
                    view.terminal.at_prompt(),
                    "OSC 133 prompt tracking stays live"
                );

                type_char(view, "h", window, cx);
                let up = KeyDownEvent {
                    keystroke: key("up"),
                    is_held: false,
                    prefer_character_input: false,
                };
                view.on_key_down(&up, window, cx);

                assert_eq!(view.cmd.text(), "", "nothing was typed into tty7's editor");
                assert!(
                    view.history_nav.is_none(),
                    "Up never touched tty7's own history"
                );
            })
            .unwrap();

        assert_eq!(next_input_until_timeout(&mut daemon), Some(b"h".to_vec()));
        assert_eq!(
            next_input_until_timeout(&mut daemon),
            Some(b"\x1b[A".to_vec()),
            "the physical Up key reaches the PTY for ZLE to bind"
        );

        window
            .update(cx, |view, _, cx| {
                view.set_prompt_editor(true, cx);
                assert!(
                    view.input_active(),
                    "turning it back on re-arms the editor at the same prompt"
                );
            })
            .unwrap();
    }

    /// Tab and Ctrl-R are the two keys with their own opt-outs; turning the
    /// editor off has to hand them over too, without the missing-integration
    /// notice that Ctrl-R raises when tty7 *wanted* the key and could not have
    /// it.
    #[gpui::test]
    fn prompt_editor_off_hands_over_tab_and_ctrl_r(cx: &mut TestAppContext) {
        let (window, mut daemon) = harness(cx);
        DaemonMsg::Prompt {
            active: true,
            at_prompt: true,
            last_exit: None,
        }
        .encode(&mut daemon)
        .unwrap();
        wait_for_input_active(&window, cx);

        window
            .update(cx, |view, window, cx| {
                view.set_prompt_editor(false, cx);
                view.created_at = std::time::Instant::now() - INTEGRATION_GRACE * 2;
                view.tab_pressed(true, cx);

                let ctrl_r = KeyDownEvent {
                    keystroke: key("ctrl-r"),
                    is_held: false,
                    prefer_character_input: false,
                };
                view.on_key_down(&ctrl_r, window, cx);
                assert!(view.completion.is_none(), "no tty7 completion menu");
                assert!(view.reverse_search.is_none(), "no tty7 history menu");
                assert!(
                    view.integration_notice.is_none(),
                    "the shell owning ^R is what was asked for, not a gap to report"
                );
            })
            .unwrap();

        assert_eq!(next_input_until_timeout(&mut daemon), Some(b"\t".to_vec()));
        assert_eq!(next_input_until_timeout(&mut daemon), Some(vec![0x12]));
    }

    /// Turning the setting off mid-line must not eat what is already typed —
    /// the editor hands the line over the way an unknown chord does, so it is
    /// still on the prompt for the shell to finish.
    #[gpui::test]
    fn turning_the_prompt_editor_off_hands_the_typed_line_over(cx: &mut TestAppContext) {
        let (window, mut daemon) = harness(cx);
        DaemonMsg::Prompt {
            active: true,
            at_prompt: true,
            last_exit: None,
        }
        .encode(&mut daemon)
        .unwrap();
        wait_for_input_active(&window, cx);

        window
            .update(cx, |view, _, cx| {
                view.cmd.set("git status");
                view.set_prompt_editor(false, cx);
                assert_eq!(view.cmd.text(), "", "the editor let the line go");
            })
            .unwrap();

        assert_eq!(
            next_input_until_timeout(&mut daemon),
            Some(b"git status".to_vec()),
            "the half-typed line is on the shell's prompt now"
        );
    }

    #[gpui::test]
    fn reverse_search_menu_survives_a_real_render_pass(cx: &mut TestAppContext) {
        let (window, mut daemon) = harness(cx);
        DaemonMsg::Prompt {
            active: true,
            at_prompt: true,
            last_exit: None,
        }
        .encode(&mut daemon)
        .unwrap();
        for _ in 0..200 {
            if window
                .update(cx, |view, _, _| view.terminal.at_prompt())
                .unwrap()
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        window
            .update(cx, |view, _, cx| {
                assert!(view.input_active(), "prompt report engages the editor");
                view.history = ["git status", "cargo build --release", "echo hello"]
                    .into_iter()
                    .map(String::from)
                    .collect();
                view.history_frecency = vec![0.0; view.history.len()];
                view.history_meta.insert(
                    "cargo build --release".into(),
                    super::super::history::EntryMeta {
                        ts: Some(unix_now().saturating_sub(7200)),
                        exit: Some(1),
                    },
                );
                view.handle_editor_key(&key("ctrl-r"), cx);
                view.commit_text("c", cx);
                assert!(
                    view.reverse_search
                        .as_ref()
                        .is_some_and(|rs| !rs.matches().is_empty()),
                    "the query has matches for the menu to draw"
                );
                cx.notify();
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, _| {
                assert!(view.reverse_search.is_some(), "search survives the frame");
            })
            .unwrap();
    }

    #[gpui::test]
    fn submitted_command_backfills_its_exit_code(cx: &mut TestAppContext) {
        crate::core::config::pin_test_config_dir();
        let dir = crate::core::config::config_dir_path().expect("a config dir resolves");

        let (window, mut daemon) = harness(cx);
        let wait = |cx: &mut TestAppContext, pred: &dyn Fn(&TerminalView) -> bool, what: &str| {
            for _ in 0..200 {
                if window.update(cx, |view, _, _| pred(view)).unwrap() {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            panic!("timed out waiting for {what}");
        };

        DaemonMsg::Prompt {
            active: true,
            at_prompt: true,
            last_exit: None,
        }
        .encode(&mut daemon)
        .unwrap();
        wait(cx, &|v| v.terminal.at_prompt(), "the initial prompt report");

        let marker = format!("tty7_gpui_exit_marker_{}", std::process::id());
        window
            .update(cx, |view, _, cx| {
                view.cmd.set(&marker);
                view.submit_command(cx);
                assert!(view.pending_history.is_some(), "record defers for the exit");
            })
            .unwrap();

        DaemonMsg::Prompt {
            active: true,
            at_prompt: false,
            last_exit: None,
        }
        .encode(&mut daemon)
        .unwrap();
        DaemonMsg::Prompt {
            active: true,
            at_prompt: true,
            last_exit: Some(3),
        }
        .encode(&mut daemon)
        .unwrap();
        wait(
            cx,
            &|v| v.terminal.at_prompt() && v.terminal.last_exit_code() == Some(3),
            "the post-command prompt report",
        );

        window
            .update(cx, |view, window, cx| {
                view.poll_foreground(window, cx);
                assert!(view.pending_history.is_none(), "poll flushed the record");
                assert_eq!(
                    view.history_meta.get(&marker).and_then(|m| m.exit),
                    Some(3),
                    "in-memory metadata learned the exit code"
                );
            })
            .unwrap();

        let content = std::fs::read_to_string(dir.join("history")).expect("history file written");
        let line = content
            .lines()
            .find(|l| l.contains(&marker))
            .expect("the submitted command was recorded");
        let mut fields = line.splitn(4, '\t');
        let ts = fields.next().unwrap();
        assert!(!ts.is_empty() && ts.bytes().all(|b| b.is_ascii_digit()));
        assert_eq!(fields.next(), Some("3"), "exit code field");
    }

    #[gpui::test]
    fn meta_word_chords_edit_the_prompt_line(cx: &mut TestAppContext) {
        let (window, _daemon) = harness(cx);
        window
            .update(cx, |view, _, cx| {
                let meta = |key: &str| gpui::Keystroke {
                    modifiers: gpui::Modifiers {
                        alt: true,
                        ..Default::default()
                    },
                    key: key.to_string(),
                    key_char: None,
                };
                view.cmd.set("echo hello");
                view.handle_editor_key(&meta("b"), cx);
                assert_eq!(view.cmd.cursor(), 5);
                view.handle_editor_key(&meta("d"), cx);
                assert_eq!(view.cmd.text(), "echo ");
                view.handle_editor_key(&meta("b"), cx);
                assert_eq!(view.cmd.cursor(), 0);
                view.handle_editor_key(&meta("f"), cx);
                assert_eq!(view.cmd.cursor(), 4);
                view.handle_editor_key(&meta("z"), cx);
                assert_eq!(view.cmd.text(), "");
            })
            .unwrap();
    }

    fn scroll_into_history(view: &TerminalView, offset: usize) {
        let mut parser: alacritty_terminal::vte::ansi::Processor = Default::default();
        let mut term = view.terminal.term.lock();
        parser.advance(&mut *term, &b"line\r\n".repeat(60));
        term.scroll_display(Scroll::Delta(offset as i32));
        assert_eq!(
            term.grid().display_offset(),
            offset,
            "the viewport starts parked in the scrollback"
        );
    }

    fn display_offset(view: &TerminalView) -> usize {
        view.terminal.term.lock().grid().display_offset()
    }

    /// Shaped after what macOS actually delivers, measured on a wheel mouse and
    /// a trackpad: both arrive as pixels, and only the trackpad ever reports a
    /// phase. One wheel detent is ~103px, roughly five lines at a 21px line
    /// height; a trackpad event is a fraction of that but can reach ~3 lines
    /// when flicked, which is why phase and not size decides.
    fn wheel(view: &TerminalView, lines: f32, phase: gpui::TouchPhase) -> ScrollWheelEvent {
        ScrollWheelEvent {
            delta: gpui::ScrollDelta::Pixels(point(px(0.), px(lines * view.line_height.as_f32()))),
            touch_phase: phase,
            ..Default::default()
        }
    }

    fn notch(view: &TerminalView, lines: f32) -> ScrollWheelEvent {
        wheel(view, lines, gpui::TouchPhase::Moved)
    }

    /// The whole point of the animation: a detent must not land in one go.
    #[gpui::test]
    fn a_wheel_notch_is_spread_over_frames(cx: &mut TestAppContext) {
        let (window, _daemon) = harness(cx);
        window
            .update(cx, |view, w, cx| {
                scroll_into_history(view, 10);
                let ev = notch(view, -4.9);
                view.on_scroll(&ev, w, cx);
                assert_eq!(
                    display_offset(view),
                    10,
                    "the detent was applied whole, before a single frame ran"
                );
                assert_eq!(view.scroll_frac, 0., "and not even a sliver of it");
                assert!(view.scroll_anim.is_some(), "nothing was left to animate");
            })
            .unwrap();
    }

    /// Zooming has to take the wheel away from the buffer entirely, or the
    /// grid would slide under the pointer while the font changed size.
    #[gpui::test]
    fn the_zoom_modifier_takes_the_wheel_off_the_scrollback(cx: &mut TestAppContext) {
        let (window, _daemon) = harness(cx);
        cx.update(|cx| cx.global_mut::<Config>().mouse_zoom_modifier = MouseZoomModifier::Platform);
        window
            .update(cx, |view, w, cx| {
                scroll_into_history(view, 10);
                let mut ev = notch(view, -4.9);
                ev.modifiers = Modifiers::secondary_key();
                view.on_scroll(&ev, w, cx);
                assert_eq!(display_offset(view), 10, "the wheel reached the grid");
                assert!(view.scroll_anim.is_none(), "and queued more of it");
            })
            .unwrap();
    }

    /// #668: the platform modifier is the wrong key to hardwire a zoom to —
    /// on a Mac it is ⌘, which people are already holding for something
    /// else — so which key zooms is a setting, all the way down to none.
    #[test]
    fn the_zoom_modifier_is_configurable_and_can_be_turned_off() {
        let secondary = Modifiers::secondary_key();
        let alt = Modifiers::alt();
        assert!(zoom_wheel(MouseZoomModifier::Platform, &secondary));
        assert!(
            !zoom_wheel(MouseZoomModifier::None, &secondary),
            "off is off"
        );
        assert!(!zoom_wheel(MouseZoomModifier::Alt, &secondary));
        assert!(zoom_wheel(MouseZoomModifier::Alt, &alt));
        assert!(!zoom_wheel(MouseZoomModifier::Platform, &alt));
        assert!(zoom_wheel(MouseZoomModifier::Ctrl, &Modifiers::control()));
        assert_eq!(
            zoom_wheel(MouseZoomModifier::Platform, &Modifiers::control()),
            !cfg!(target_os = "macos"),
            "off macOS the platform modifier is Ctrl itself"
        );
        // A second modifier is somebody else's gesture, whichever key is bound.
        let both = Modifiers { shift: true, ..alt };
        assert!(!zoom_wheel(MouseZoomModifier::Alt, &both));
        assert!(!zoom_wheel(MouseZoomModifier::Platform, &Modifiers::none()));
    }

    /// The point of turning it off: the modifier goes back to being an
    /// ordinary scroll, rather than eating the wheel.
    #[gpui::test]
    fn zooming_off_hands_the_wheel_back_to_the_scrollback(cx: &mut TestAppContext) {
        let (window, _daemon) = harness(cx);
        cx.update(|cx| {
            cx.global_mut::<Config>().mouse_zoom_modifier = MouseZoomModifier::None;
        });
        window
            .update(cx, |view, w, cx| {
                scroll_into_history(view, 10);
                let mut ev = notch(view, -4.9);
                ev.modifiers = Modifiers::secondary_key();
                view.on_scroll(&ev, w, cx);
                assert!(
                    view.scroll_anim.is_some(),
                    "the wheel never reached the scrollback"
                );
            })
            .unwrap();
    }

    /// The bug this guards: a two-finger flick coasts long after the fingers
    /// are gone, and every coasting event carries whatever modifiers are down
    /// when it lands. Grabbing ⌘ for something else mid-coast used to read as
    /// a zoom and run the font down to its minimum in a blink (#912).
    #[gpui::test]
    fn a_modifier_pressed_mid_flick_does_not_hijack_it_into_a_zoom(cx: &mut TestAppContext) {
        let (window, _daemon) = harness(cx);
        window
            .update(cx, |view, w, cx| {
                scroll_into_history(view, 10);
                view.on_scroll(&wheel(view, -0.5, gpui::TouchPhase::Started), w, cx);
                let before = display_offset(view);
                // The tail, now stamped with ⌘ the hand reached for.
                let mut tail = wheel(view, -3., gpui::TouchPhase::Moved);
                tail.modifiers = Modifiers::secondary_key();
                view.on_scroll(&tail, w, cx);
                assert!(
                    display_offset(view) != before || view.scroll_anim.is_some(),
                    "the tail stayed a scroll, the way the gesture started"
                );
                assert_eq!(view.zoom_debt, 0., "and never paid into the zoom");
            })
            .unwrap();
    }

    /// The same latch the other way round: a zoom gesture that outlives the
    /// modifier keeps zooming rather than dumping its tail into the buffer.
    #[gpui::test]
    fn a_zoom_gesture_keeps_zooming_after_the_modifier_is_released(cx: &mut TestAppContext) {
        let (window, _daemon) = harness(cx);
        cx.update(|cx| cx.global_mut::<Config>().mouse_zoom_modifier = MouseZoomModifier::Platform);
        window
            .update(cx, |view, w, cx| {
                scroll_into_history(view, 10);
                let mut start = wheel(view, -0.5, gpui::TouchPhase::Started);
                start.modifiers = Modifiers::secondary_key();
                view.on_scroll(&start, w, cx);
                view.on_scroll(&wheel(view, -0.5, gpui::TouchPhase::Moved), w, cx);
                assert_eq!(display_offset(view), 10, "the grid never moved");
                assert!(view.scroll_anim.is_none(), "and nothing was queued for it");
            })
            .unwrap();
    }

    /// The latch is per gesture, not per stream: fingers going down again
    /// start a fresh question. Carrying the last answer over would mean one
    /// ⌘-zoom left every later flick zooming with no modifier held at all.
    #[gpui::test]
    fn a_new_gesture_is_not_bound_by_what_the_last_one_answered(cx: &mut TestAppContext) {
        let (window, _daemon) = harness(cx);
        cx.update(|cx| cx.global_mut::<Config>().mouse_zoom_modifier = MouseZoomModifier::Platform);
        window
            .update(cx, |view, w, cx| {
                scroll_into_history(view, 10);
                let mut zoom = wheel(view, -0.5, gpui::TouchPhase::Started);
                zoom.modifiers = Modifiers::secondary_key();
                view.on_scroll(&zoom, w, cx);
                assert_eq!(display_offset(view), 10, "that one was a zoom");
                // Fingers down again, nothing held: a plain scroll.
                view.on_scroll(&wheel(view, -3., gpui::TouchPhase::Started), w, cx);
                assert_ne!(
                    display_offset(view),
                    10,
                    "the new gesture asked the question again"
                );
            })
            .unwrap();
    }

    /// A detent is one step however many lines the platform bills it as —
    /// macOS calls a single notch five.
    #[test]
    fn a_wheel_detent_zooms_by_exactly_one_step() {
        assert_eq!(zoom_scroll_steps(4.9, 0., false), (1, 0.));
        assert_eq!(zoom_scroll_steps(-4.9, 0., false), (-1, 0.));
        assert_eq!(zoom_scroll_steps(0., 0., false), (0, 0.));
    }

    /// A trackpad has no detents, so a flick arrives as a stream of slivers.
    /// Paying out a step per sliver would run the font from end to end.
    #[test]
    fn a_trackpad_flick_adds_up_to_whole_steps() {
        let (mut debt, mut steps) = (0., 0);
        for _ in 0..20 {
            let (s, d) = zoom_scroll_steps(1. / 3., debt, true);
            steps += s;
            debt = d;
        }
        assert_eq!(steps, 2, "twenty thirds of a line is two steps, not twenty");
        assert!(debt > 0., "and the remainder was dropped instead of kept");
    }

    /// The one thing typing at a prompt must never do is land where the
    /// person typing cannot see it.
    #[gpui::test]
    fn typing_brings_the_view_back_to_the_prompt(cx: &mut TestAppContext) {
        let (window, mut daemon) = harness(cx);
        prompt_ready(&window, cx, &mut daemon);
        window
            .update(cx, |view, _w, cx| {
                assert!(
                    view.input_active(),
                    "this is the branch that was leaving the view parked"
                );
                scroll_into_history(view, 10);
                view.commit_text("l", cx);
                assert_eq!(
                    display_offset(view),
                    0,
                    "the character went in while the viewport stayed in the scrollback"
                );
                assert_eq!(view.cmd.text(), "l", "and it did reach the line");
            })
            .unwrap();
    }

    /// A paste is a larger change than a keystroke to make out of sight, and
    /// it went the same way.
    #[gpui::test]
    fn pasting_brings_the_view_back_to_the_prompt(cx: &mut TestAppContext) {
        let (window, mut daemon) = harness(cx);
        prompt_ready(&window, cx, &mut daemon);
        window
            .update(cx, |view, _w, cx| {
                scroll_into_history(view, 10);
                view.paste("cargo test\n".to_string(), cx);
                assert_eq!(display_offset(view), 0, "the paste landed off screen");
                assert_eq!(
                    view.cmd.text(),
                    "cargo test",
                    "and the trailing newline is still dropped"
                );
            })
            .unwrap();
    }

    /// A trackpad is already a continuous stream — animating it would only put
    /// lag between the fingers and the grid. It is told apart by its phase, not
    /// by its delta type or size: a flick moves further in one event than a
    /// slowly inched wheel does.
    #[gpui::test]
    fn a_trackpad_gesture_scrolls_the_instant_it_is_touched(cx: &mut TestAppContext) {
        let (window, _daemon) = harness(cx);
        window
            .update(cx, |view, w, cx| {
                scroll_into_history(view, 10);
                let ev = wheel(view, -3., gpui::TouchPhase::Started);
                view.on_scroll(&ev, w, cx);
                assert_eq!(display_offset(view), 7, "the gesture was held back");
                assert!(
                    view.scroll_anim.is_none(),
                    "a trackpad started an animation"
                );
            })
            .unwrap();
    }

    /// Lifting the fingers does not end the stream: macOS keeps sending Moved
    /// events for the momentum tail, and they are *larger* than the gesture
    /// that spawned them. Treating those as a wheel would smooth what the
    /// system is already smoothing.
    #[gpui::test]
    fn a_momentum_tail_is_not_mistaken_for_a_wheel(cx: &mut TestAppContext) {
        let (window, _daemon) = harness(cx);
        window
            .update(cx, |view, w, cx| {
                scroll_into_history(view, 10);
                for (lines, phase) in [
                    (-0.5, gpui::TouchPhase::Started),
                    (-1.2, gpui::TouchPhase::Moved),
                    (0., gpui::TouchPhase::Ended),
                    (-2.9, gpui::TouchPhase::Moved),
                    (-2.4, gpui::TouchPhase::Moved),
                ] {
                    let ev = wheel(view, lines, phase);
                    view.on_scroll(&ev, w, cx);
                    assert!(
                        view.scroll_anim.is_none(),
                        "the momentum tail was animated at {lines} lines"
                    );
                }
                assert_eq!(display_offset(view), 3, "the tail did not all land");
            })
            .unwrap();
    }

    /// Inching the wheel one detent at a time reads as continuous already.
    #[gpui::test]
    fn a_scroll_too_small_to_see_jump_stays_direct(cx: &mut TestAppContext) {
        let (window, _daemon) = harness(cx);
        window
            .update(cx, |view, w, cx| {
                scroll_into_history(view, 10);
                let ev = notch(view, -0.57);
                view.on_scroll(&ev, w, cx);
                assert!(view.scroll_anim.is_none(), "half a line was animated");
                assert!(view.scroll_frac > 0., "and it did not move either");
            })
            .unwrap();
    }

    #[gpui::test]
    fn turning_smooth_scrolling_off_restores_the_direct_path(cx: &mut TestAppContext) {
        let (window, _daemon) = harness(cx);
        cx.update(|cx| cx.global_mut::<Config>().smooth_scroll = false);
        window
            .update(cx, |view, w, cx| {
                scroll_into_history(view, 10);
                let ev = notch(view, -3.);
                view.on_scroll(&ev, w, cx);
                assert_eq!(display_offset(view), 7);
                assert!(view.scroll_anim.is_none());
            })
            .unwrap();
    }

    /// An animation that kept walking after the view was moved out from under
    /// it would drag the user back off the prompt they just jumped to.
    #[gpui::test]
    fn moving_the_viewport_cancels_an_animation_in_flight(cx: &mut TestAppContext) {
        let (window, _daemon) = harness(cx);
        window
            .update(cx, |view, w, cx| {
                scroll_into_history(view, 10);
                let ev = notch(view, -4.9);
                view.on_scroll(&ev, w, cx);
                assert!(view.scroll_anim.is_some());

                view.jump_to_prompt();
                assert!(
                    view.scroll_anim.is_none(),
                    "the animation outlived the jump"
                );
                assert_eq!(display_offset(view), 0);
            })
            .unwrap();
    }

    /// A frame callback that was already queued when the animation was
    /// cancelled must not walk the viewport on its stale epoch.
    #[gpui::test]
    fn a_stale_frame_after_cancellation_does_not_walk(cx: &mut TestAppContext) {
        let (window, _daemon) = harness(cx);
        window
            .update(cx, |view, w, cx| {
                scroll_into_history(view, 10);
                let ev = notch(view, -4.9);
                view.on_scroll(&ev, w, cx);
                let epoch = view.scroll_anim_epoch;
                view.cancel_scroll_anim();

                assert!(
                    !view.scroll_anim_frame(epoch, cx),
                    "a stale frame callback kept the animation alive"
                );
                assert_eq!(display_offset(view), 10, "the stale frame moved");
            })
            .unwrap();
    }

    #[gpui::test]
    fn history_recall_snaps_the_viewport_back_to_the_prompt(cx: &mut TestAppContext) {
        let (window, _daemon) = harness(cx);
        window
            .update(cx, |view, _, cx| {
                view.history = vec!["echo hello".to_string()];
                scroll_into_history(view, 10);
                view.scroll_frac = 0.5;

                view.handle_editor_key(&key("up"), cx);

                assert_eq!(view.cmd.text(), "echo hello", "↑ recalled the entry");
                assert_eq!(display_offset(view), 0, "and the viewport followed it down");
                assert_eq!(view.scroll_frac, 0., "the sub-line remainder reset too");
            })
            .unwrap();
    }

    #[gpui::test]
    fn ctrl_p_and_ctrl_n_walk_the_history(cx: &mut TestAppContext) {
        let (window, _daemon) = harness(cx);
        window
            .update(cx, |view, _, cx| {
                view.history = ["git status", "cargo build", "echo hello"]
                    .into_iter()
                    .map(String::from)
                    .collect();

                view.handle_editor_key(&key("ctrl-p"), cx);
                assert_eq!(view.cmd.text(), "echo hello");
                view.handle_editor_key(&key("ctrl-p"), cx);
                assert_eq!(view.cmd.text(), "cargo build");
                view.handle_editor_key(&key("ctrl-n"), cx);
                assert_eq!(view.cmd.text(), "echo hello");
                view.handle_editor_key(&key("ctrl-n"), cx);
                assert_eq!(view.cmd.text(), "");
            })
            .unwrap();
    }

    #[gpui::test]
    fn up_and_ctrl_p_recall_the_last_command_matching_the_typed_prefix(cx: &mut TestAppContext) {
        let (window, _daemon) = harness(cx);
        window
            .update(cx, |view, _, cx| {
                view.history = ["git status", "echo hello", "git log", "ls"]
                    .into_iter()
                    .map(String::from)
                    .collect();
                view.cmd.set("git");

                view.handle_editor_key(&key("up"), cx);
                assert_eq!(
                    view.cmd.text(),
                    "git log",
                    "↑ skips ls and echo hello, which do not start with git"
                );
                view.handle_editor_key(&key("up"), cx);
                assert_eq!(view.cmd.text(), "git status");
                view.handle_editor_key(&key("down"), cx);
                assert_eq!(view.cmd.text(), "git log");
                view.handle_editor_key(&key("down"), cx);
                assert_eq!(
                    view.cmd.text(),
                    "git",
                    "↓ past the newest match restores the prefix"
                );

                view.cmd.set("echo");
                view.handle_editor_key(&key("ctrl-p"), cx);
                assert_eq!(view.cmd.text(), "echo hello");
            })
            .unwrap();
    }

    #[gpui::test]
    fn history_search_takes_its_prefix_from_the_text_left_of_the_cursor(cx: &mut TestAppContext) {
        let (window, _daemon) = harness(cx);
        window
            .update(cx, |view, _, cx| {
                view.history = ["git status", "echo hello", "git log", "ls"]
                    .into_iter()
                    .map(String::from)
                    .collect();

                // Ctrl+A parks the cursor at the start. Nothing sits left of
                // it, so UP walks the whole list instead of filtering on a line
                // the user is about to edit in front of.
                view.cmd.set_with_cursor("git", 0);
                view.handle_editor_key(&key("up"), cx);
                assert_eq!(view.cmd.text(), "ls", "an empty prefix filters nothing");

                // A cursor parked mid-line searches on what is behind it, and
                // DOWN past the newest match restores the whole line, the part
                // right of the cursor included.
                view.history_nav = None;
                view.cmd.set_with_cursor("git hello", 4);
                view.handle_editor_key(&key("up"), cx);
                assert_eq!(
                    view.cmd.text(),
                    "git log",
                    "the prefix is `git `, not the whole `git hello`"
                );
                view.handle_editor_key(&key("down"), cx);
                assert_eq!(view.cmd.text(), "git hello");
            })
            .unwrap();
    }

    #[gpui::test]
    fn ctrl_e_accepts_a_ghost_suggestion_at_the_end(cx: &mut TestAppContext) {
        crate::core::config::pin_test_config_dir();
        let (window, mut daemon) = harness(cx);
        prompt_ready(&window, cx, &mut daemon);

        window
            .update(cx, |view, _, cx| {
                assert!(view.input_active(), "the local editor owns a fresh prompt");
                view.history = vec!["git log --oneline".to_string()];
                view.cmd.set("git l");

                view.handle_editor_key(&key("ctrl-e"), cx);

                assert_eq!(view.cmd.text(), "git log --oneline");
                assert!(
                    view.editor_handoff.is_none(),
                    "accepting a local suggestion must not hand input to the shell"
                );
            })
            .unwrap();
        assert_eq!(
            next_input_until_timeout(&mut daemon),
            None,
            "the local editor must consume Ctrl+E instead of forwarding 0x05"
        );
    }

    #[gpui::test]
    fn ctrl_e_only_moves_to_the_end_when_no_ghost_is_visible(cx: &mut TestAppContext) {
        let (window, _daemon) = harness(cx);
        window
            .update(cx, |view, _, cx| {
                view.history = vec!["git log --oneline".to_string()];
                view.cmd.set_with_cursor("git l", 2);

                view.handle_editor_key(&key("ctrl-e"), cx);

                assert_eq!(view.cmd.text(), "git l");
                assert_eq!(view.cmd.cursor(), view.cmd.len());
            })
            .unwrap();
    }

    #[gpui::test]
    fn an_unknown_ctrl_chord_goes_to_the_shell_with_the_line(cx: &mut TestAppContext) {
        let (window, mut daemon) = harness(cx);
        window
            .update(cx, |view, _, cx| {
                view.cmd.set("echo hi");
                view.handle_editor_key(&key("ctrl-t"), cx);
                assert_eq!(
                    view.cmd.text(),
                    "",
                    "the line left for the shell, so the local buffer is empty"
                );
                assert!(
                    view.editor_handoff.is_some(),
                    "the local editor stands down for the rest of the line"
                );
            })
            .unwrap();
        assert_eq!(next_input(&mut daemon), b"echo hi".to_vec());
        assert_eq!(next_input(&mut daemon), vec![0x14], "⌃T reached the shell");
    }

    #[gpui::test]
    fn an_unknown_meta_chord_goes_to_the_shell_with_the_line(cx: &mut TestAppContext) {
        let (window, mut daemon) = harness(cx);
        window
            .update(cx, |view, _, cx| {
                view.cmd.set("echo hi");
                view.handle_editor_key(
                    &gpui::Keystroke {
                        modifiers: gpui::Modifiers {
                            alt: true,
                            ..Default::default()
                        },
                        key: "u".to_string(),
                        key_char: None,
                    },
                    cx,
                );
                assert_eq!(view.cmd.text(), "");
            })
            .unwrap();
        assert_eq!(next_input(&mut daemon), b"echo hi".to_vec());
        assert_eq!(next_input(&mut daemon), b"\x1bu".to_vec());
    }

    #[gpui::test]
    fn ctrl_y_yanks_back_what_the_kill_chords_cut(cx: &mut TestAppContext) {
        let (window, _daemon) = harness(cx);
        window
            .update(cx, |view, _, cx| {
                view.cmd.set("echo hello world");
                view.handle_editor_key(&key("ctrl-w"), cx);
                assert_eq!(view.cmd.text(), "echo hello ");
                view.handle_editor_key(&key("ctrl-y"), cx);
                assert_eq!(view.cmd.text(), "echo hello world");
                assert!(
                    view.editor_handoff.is_none(),
                    "the line never left for the shell"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn meta_dot_walks_back_through_the_last_words(cx: &mut TestAppContext) {
        let (window, _daemon) = harness(cx);
        window
            .update(cx, |view, _, cx| {
                let meta_dot = gpui::Keystroke {
                    modifiers: gpui::Modifiers {
                        alt: true,
                        ..Default::default()
                    },
                    key: ".".to_string(),
                    key_char: None,
                };
                view.history = ["git status", "cargo build --release", "echo hello world"]
                    .into_iter()
                    .map(String::from)
                    .collect();
                view.cmd.set("ls ");

                view.handle_editor_key(&meta_dot, cx);
                assert_eq!(view.cmd.text(), "ls world", "newest entry's last word");
                view.handle_editor_key(&meta_dot, cx);
                assert_eq!(view.cmd.text(), "ls --release", "repeat steps one back");
                view.handle_editor_key(&meta_dot, cx);
                assert_eq!(view.cmd.text(), "ls status");
                view.handle_editor_key(&meta_dot, cx);
                assert_eq!(view.cmd.text(), "ls status");
                assert_eq!(view.cmd.cursor(), "ls status".chars().count());
            })
            .unwrap();
    }

    #[gpui::test]
    fn an_intervening_key_restarts_the_last_word_walk(cx: &mut TestAppContext) {
        let (window, _daemon) = harness(cx);
        window
            .update(cx, |view, _, cx| {
                let meta_dot = gpui::Keystroke {
                    modifiers: gpui::Modifiers {
                        alt: true,
                        ..Default::default()
                    },
                    key: ".".to_string(),
                    key_char: None,
                };
                view.history = ["cargo build --release", "echo hello world"]
                    .into_iter()
                    .map(String::from)
                    .collect();

                view.handle_editor_key(&meta_dot, cx);
                assert_eq!(view.cmd.text(), "world");
                view.handle_editor_key(&key("left"), cx);
                view.handle_editor_key(&key("end"), cx);
                view.handle_editor_key(&meta_dot, cx);
                assert_eq!(
                    view.cmd.text(),
                    "worldworld",
                    "a fresh walk appends rather than replacing the earlier word"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn an_intervening_ime_commit_restarts_the_last_word_walk(cx: &mut TestAppContext) {
        let (window, mut daemon) = harness(cx);
        DaemonMsg::Prompt {
            active: true,
            at_prompt: true,
            last_exit: None,
        }
        .encode(&mut daemon)
        .unwrap();
        wait_for_input_active(&window, cx);
        window
            .update(cx, |view, _, cx| {
                let meta_dot = gpui::Keystroke {
                    modifiers: gpui::Modifiers {
                        alt: true,
                        ..Default::default()
                    },
                    key: ".".to_string(),
                    key_char: None,
                };
                view.history = ["cargo build --release", "echo hello world"]
                    .into_iter()
                    .map(String::from)
                    .collect();

                view.handle_editor_key(&meta_dot, cx);
                assert_eq!(view.cmd.text(), "world");
                view.commit_text("x", cx);
                view.handle_editor_key(&meta_dot, cx);
                assert_eq!(
                    view.cmd.text(),
                    "worldxworld",
                    "the typed char survives; the walk starts over after it"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn meta_dot_over_a_selection_records_where_the_word_landed(cx: &mut TestAppContext) {
        let (window, _daemon) = harness(cx);
        window
            .update(cx, |view, _, cx| {
                let meta_dot = gpui::Keystroke {
                    modifiers: gpui::Modifiers {
                        alt: true,
                        ..Default::default()
                    },
                    key: ".".to_string(),
                    key_char: None,
                };
                view.history = ["cargo build --release", "echo hello world"]
                    .into_iter()
                    .map(String::from)
                    .collect();
                view.cmd.set("ls foo");
                view.cmd.set_cursor(3);
                view.cmd.extend_to(6);

                view.handle_editor_key(&meta_dot, cx);
                assert_eq!(
                    view.cmd.text(),
                    "ls world",
                    "the word replaced the selection"
                );
                view.handle_editor_key(&meta_dot, cx);
                assert_eq!(
                    view.cmd.text(),
                    "ls --release",
                    "the repeat swapped the word, not some other span"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn a_shifted_meta_chord_hands_off_the_shifted_character(cx: &mut TestAppContext) {
        let (window, mut daemon) = harness(cx);
        window
            .update(cx, |view, _, cx| {
                view.cmd.set("echo hi");
                view.handle_editor_key(
                    &gpui::Keystroke {
                        modifiers: gpui::Modifiers {
                            alt: true,
                            shift: true,
                            ..Default::default()
                        },
                        key: "u".to_string(),
                        key_char: None,
                    },
                    cx,
                );
                assert_eq!(view.cmd.text(), "");
            })
            .unwrap();
        assert_eq!(next_input(&mut daemon), b"echo hi".to_vec());
        assert_eq!(next_input(&mut daemon), b"\x1bU".to_vec());
    }

    #[gpui::test]
    fn a_known_ctrl_chord_stays_in_the_local_editor(cx: &mut TestAppContext) {
        let (window, _daemon) = harness(cx);
        window
            .update(cx, |view, _, cx| {
                view.cmd.set("echo hi");
                view.handle_editor_key(&key("ctrl-w"), cx);
                assert_eq!(view.cmd.text(), "echo ", "⌃W cut the word locally");
                assert!(view.editor_handoff.is_none());
            })
            .unwrap();
    }

    #[gpui::test]
    fn pty_write_events_reach_the_daemon_as_input(cx: &mut TestAppContext) {
        let (window, mut daemon) = harness(cx);
        window
            .update(cx, |view, _, cx| {
                view.handle_event(AlacEvent::PtyWrite("ping".into()), cx);
            })
            .unwrap();
        assert_eq!(next_input(&mut daemon), b"ping".to_vec());
    }

    fn bind_to_a_disconnected_remote_workspace(
        view: &mut TerminalView,
        cx: &mut Context<TerminalView>,
    ) -> crate::core::session::WorkspaceId {
        use crate::core::session::{
            RemoteRef, RemoteTarget, WindowViews, WorkspaceId, WorkspaceStore,
        };
        use crate::terminal::PaneWorkspace;
        let host = RemoteRef::new(
            RemoteTarget::direct("me", "build-box", 22),
            WorkspaceId::new(),
        );
        let entry = crate::core::session::WindowView::on_remote(host.clone());
        let id = entry.id;
        WorkspaceStore::install_for_test(
            cx,
            WindowViews {
                views: vec![entry],
                active: None,
            },
        );
        view.set_workspace(Some(PaneWorkspace {
            workspace: id,
            target: host.target,
            spec: Some(Box::new(
                serde_json::from_str(
                    r#"{"host":"build-box","port":22,"user":"me","auth_mode":"auto"}"#,
                )
                .unwrap(),
            )),
            label: None,
            resize_echo: false,
            size_lease: false,
        }));
        id
    }

    #[gpui::test]
    fn a_disconnected_remote_pane_keeps_the_line_instead_of_handing_it_to_nowhere(
        cx: &mut TestAppContext,
    ) {
        crate::core::config::pin_test_config_dir();
        let (window, mut daemon) = harness(cx);
        cx.update(|cx| crate::ui::keymap::init(cx));
        DaemonMsg::Prompt {
            active: true,
            at_prompt: true,
            last_exit: None,
        }
        .encode(&mut daemon)
        .unwrap();
        wait_for_input_active(&window, cx);

        window
            .update(cx, |view, window, cx| {
                window.activate_window();
                view.focus_handle.focus(window, cx);
                view.cmd.set("zzqqx");
                bind_to_a_disconnected_remote_workspace(view, cx);
            })
            .unwrap();

        let mut vcx = gpui::VisualTestContext::from_window(window.into(), cx);
        vcx.simulate_keystrokes("tab");

        window
            .update(cx, |view, _, cx| {
                assert_eq!(
                    view.cmd.text(),
                    "zzqqx",
                    "a Tab dispatched through SendTab must not empty the line"
                );
                assert!(
                    view.editor_handoff.is_none(),
                    "nothing was handed off, so the editor keeps the prompt"
                );

                view.submit_command(cx);
                assert_eq!(
                    view.cmd.text(),
                    "zzqqx",
                    "submit_command guards the link too, even though on_key_down already does"
                );
            })
            .unwrap();
        assert_eq!(
            next_input_until_timeout(&mut daemon),
            None,
            "not one byte reached the wire"
        );
    }

    #[gpui::test]
    fn a_remote_listing_says_so_while_it_runs_and_when_it_fails(cx: &mut TestAppContext) {
        let (window, _daemon) = harness(cx);
        window
            .update(cx, |view, _, _| {
                assert!(view.remote_completion_notice_text().is_none());
                view.remote_completion_inflight = true;
                assert_eq!(
                    view.remote_completion_notice_text().as_deref(),
                    Some("listing remote…"),
                    "a slow link must not read as a broken Tab key (#585)"
                );
                view.remote_completion_inflight = false;
                view.remote_completion_notice = Some("remote listing failed — boom".to_string());
                assert_eq!(
                    view.remote_completion_notice_text().as_deref(),
                    Some("remote listing failed — boom"),
                    "a failed listing is not the same silence as an empty one"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn a_tab_on_a_detached_remote_pane_never_asks_for_a_listing(cx: &mut TestAppContext) {
        use std::io::Write as _;
        crate::core::config::pin_test_config_dir();
        let (window, mut daemon) = harness(cx);
        DaemonMsg::Prompt {
            active: true,
            at_prompt: true,
            last_exit: None,
        }
        .encode(&mut daemon)
        .unwrap();
        DaemonMsg::Cwd(std::path::PathBuf::from("/home/me/proj"))
            .encode(&mut daemon)
            .unwrap();
        daemon.flush().unwrap();
        wait_for_input_active(&window, cx);
        for _ in 0..200 {
            if window
                .update(cx, |view, _, _| view.cwd().is_some())
                .unwrap()
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        window
            .update(cx, |view, _, cx| {
                view.cmd.set("ls /home/me/");
                bind_to_a_disconnected_remote_workspace(view, cx);
                assert!(
                    view.remote_ssh_cwd().is_some(),
                    "the pane has to look remote enough to want a listing at all"
                );

                view.tab_pressed(true, cx);
                assert!(
                    !view.remote_completion_inflight,
                    "a Tab must not send an SFTP listing down a link that is not attached"
                );
                assert_eq!(
                    view.cmd.text(),
                    "ls /home/me/",
                    "and the line stays where it was"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn a_disconnected_remote_pane_swallows_every_kind_of_typing(cx: &mut TestAppContext) {
        let (window, mut daemon) = harness(cx);
        window
            .update(cx, |view, window, cx| {
                bind_to_a_disconnected_remote_workspace(view, cx);

                type_char(view, "x", window, cx);
                view.commit_text("y", cx);
                view.paste("pasted".into(), cx);
                view.send_to_pty(b"raw", cx);
                view.dump_hold(0, cx);
            })
            .unwrap();
        assert_eq!(
            next_input_until_timeout(&mut daemon),
            None,
            "a read-only window must not put one byte of typing on the wire"
        );
    }

    #[gpui::test]
    fn a_disconnected_remote_pane_still_selects_and_copies(cx: &mut TestAppContext) {
        let (window, mut daemon) = harness(cx);
        DaemonMsg::Output(b"secrets".to_vec())
            .encode(&mut daemon)
            .unwrap();
        for _ in 0..400 {
            cx.run_until_parked();
            let ready = window
                .update(cx, |view, _, _| {
                    let term = view.terminal.term.clone();
                    let term = term.lock();
                    term.grid()[alacritty_terminal::index::Line(0)][Column(0)].c == 's'
                })
                .unwrap();
            if ready {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        let chord = |key: &str| KeyDownEvent {
            keystroke: gpui::Keystroke {
                modifiers: Modifiers {
                    platform: true,
                    ..Modifiers::default()
                },
                key: key.into(),
                key_char: None,
            },
            is_held: false,
            prefer_character_input: false,
        };
        window
            .update(cx, |view, window, cx| {
                bind_to_a_disconnected_remote_workspace(view, cx);
                view.terminal.exited = true;
                view.on_key_down(&chord("a"), window, cx);
                assert!(
                    view.terminal.term.lock().selection.is_some(),
                    "⌘A must still select on a read-only window"
                );
                view.on_key_down(&chord("c"), window, cx);
            })
            .unwrap();
        let copied = cx.update(|cx| cx.read_from_clipboard().and_then(|item| item.text()));
        assert!(
            copied.is_some_and(|t| t.contains("secrets")),
            "⌘C must still copy on a read-only window"
        );
    }

    #[gpui::test]
    fn a_disconnected_remote_pane_still_answers_terminal_queries(cx: &mut TestAppContext) {
        let (window, mut daemon) = harness(cx);
        window
            .update(cx, |view, _, cx| {
                bind_to_a_disconnected_remote_workspace(view, cx);
                view.handle_event(AlacEvent::PtyWrite("\x1b[?62;c".into()), cx);
            })
            .unwrap();
        assert_eq!(
            next_input(&mut daemon),
            b"\x1b[?62;c".to_vec(),
            "a query reply is the emulator's answer, not the user's typing"
        );
    }

    #[gpui::test]
    fn a_dropped_link_does_not_claim_the_process_exited(cx: &mut TestAppContext) {
        let (window, _daemon) = harness(cx);
        window
            .update(cx, |view, _, cx| {
                bind_to_a_disconnected_remote_workspace(view, cx);
                view.handle_event(AlacEvent::Exit, cx);
                assert_eq!(view.title, "tty7 — disconnected");

                view.set_workspace(None);
                view.handle_event(AlacEvent::Exit, cx);
                assert_eq!(view.title, "tty7 — process exited");
            })
            .unwrap();
    }

    /// A workspace pane answers to its workspace's name: untitled tabs show
    /// it, and a dead link's suffix hangs off it — not off the bare app name,
    /// which read "tty7 — disconnected" no matter whose link died.
    #[gpui::test]
    fn a_workspace_pane_answers_to_its_workspaces_name(cx: &mut TestAppContext) {
        use crate::core::session::{RemoteTarget, WorkspaceId};
        use crate::terminal::PaneWorkspace;
        let (window, _daemon) = harness(cx);
        window
            .update(cx, |view, _, cx| {
                view.set_workspace(Some(PaneWorkspace {
                    workspace: WorkspaceId::new(),
                    target: RemoteTarget::direct("me", "build-box", 22),
                    spec: None,
                    label: Some("hummingbot".into()),
                    resize_echo: false,
                    size_lease: false,
                }));
                assert_eq!(view.title, "hummingbot", "an untitled tab shows the name");
                view.handle_event(AlacEvent::Exit, cx);
                assert_eq!(view.title, "hummingbot — disconnected");
            })
            .unwrap();
    }

    /// What the link supervisor's relink sweep keys off: a workspace pane
    /// whose link died asks to come back, until its machine refuses.
    #[gpui::test]
    fn only_a_dead_workspace_pane_wants_a_relink(cx: &mut TestAppContext) {
        let (window, _daemon) = harness(cx);
        window
            .update(cx, |view, _, cx| {
                bind_to_a_disconnected_remote_workspace(view, cx);
                assert!(!view.wants_relink(), "a live pane asks for nothing");
                view.handle_event(AlacEvent::Exit, cx);
                assert!(view.wants_relink());
                view.abandon_relink();
                assert!(!view.wants_relink(), "a refusal is final");
            })
            .unwrap();
    }

    /// The daemon keeps one subscriber per pane, so a second `Attach` for a
    /// pane already being dialled for kicks the first off. A pane claimed for
    /// an attempt therefore asks for nothing until that attempt reports back —
    /// otherwise the pump, which sweeps every 250 ms, would join a dial that
    /// can sit fifteen seconds waiting for the far end's verdict.
    #[gpui::test]
    fn a_pane_already_being_dialled_for_asks_for_nothing(cx: &mut TestAppContext) {
        let (window, _daemon) = harness(cx);
        window
            .update(cx, |view, _, cx| {
                bind_to_a_disconnected_remote_workspace(view, cx);
                view.handle_event(AlacEvent::Exit, cx);
                assert!(view.wants_relink());
                view.mark_relinking();
                assert!(!view.wants_relink(), "the attempt on the wire owns it");
                view.relink_settled();
                assert!(
                    view.wants_relink(),
                    "an attempt that came back wrong frees it"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn an_exited_local_pane_still_swallows_every_key(cx: &mut TestAppContext) {
        let (window, _daemon) = harness(cx);
        window
            .update(cx, |view, window, cx| {
                view.terminal.exited = true;
                let cmd_a = KeyDownEvent {
                    keystroke: gpui::Keystroke {
                        modifiers: Modifiers {
                            platform: true,
                            ..Modifiers::default()
                        },
                        key: "a".into(),
                        key_char: None,
                    },
                    is_held: false,
                    prefer_character_input: false,
                };
                view.on_key_down(&cmd_a, window, cx);
                assert!(
                    view.terminal.term.lock().selection.is_none(),
                    "an exited local pane is finished; its keyboard is unchanged"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn a_local_pane_types_exactly_as_it_always_did(cx: &mut TestAppContext) {
        let (window, mut daemon) = harness(cx);
        window
            .update(cx, |view, window, cx| {
                bind_to_a_disconnected_remote_workspace(view, cx);
                view.set_workspace(None);
                assert!(view.accepts_input(cx));
                type_char(view, "z", window, cx);
            })
            .unwrap();
        assert_eq!(next_input(&mut daemon), b"z".to_vec());
    }

    #[gpui::test]
    fn a_relink_moves_the_pane_onto_the_new_socket_and_resets_the_mirror(cx: &mut TestAppContext) {
        let (window, mut old_daemon) = harness(cx);
        let read_row = |cx: &mut TestAppContext, len: usize| -> String {
            window
                .update(cx, |view, _, _| {
                    let term = view.terminal.term.clone();
                    let term = term.lock();
                    let grid = term.grid();
                    (0..len)
                        .map(|c| grid[alacritty_terminal::index::Line(0)][Column(c)].c)
                        .collect()
                })
                .unwrap()
        };

        DaemonMsg::Output(b"before".to_vec())
            .encode(&mut old_daemon)
            .unwrap();
        let mut seen = String::new();
        for _ in 0..400 {
            cx.run_until_parked();
            seen = read_row(cx, 6);
            if seen == "before" {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(seen, "before", "the pre-drop screen is what we relink over");

        let (new_client, mut new_daemon) = super::test_stream_pair();
        window
            .update(cx, |view, _, cx| {
                view.adopt_relink(
                    new_client,
                    Vec::new(),
                    &crate::terminal::PaneRoute::Local,
                    TermSize::new(100, 30),
                    8,
                    17,
                    cx,
                )
                .expect("the swap itself cannot fail");
                assert_eq!(
                    view.title, "tty7",
                    "a relinked pane is not \"process exited\""
                );
            })
            .unwrap();
        assert_ne!(
            read_row(cx, 6),
            "before",
            "the mirror must be reset before the daemon replays onto it"
        );

        let resize = loop {
            match ClientMsg::read(&mut new_daemon).expect("the new socket is live") {
                ClientMsg::Resize(win) => break win,
                _ => continue,
            }
        };
        assert_eq!((resize.cols, resize.rows), (100, 30));

        window
            .update(cx, |view, _, cx| view.send_to_pty(b"after", cx))
            .unwrap();
        assert_eq!(next_input(&mut new_daemon), b"after".to_vec());

        let mut leftovers: Vec<Vec<u8>> = Vec::new();
        loop {
            match ClientMsg::read(&mut old_daemon) {
                Ok(ClientMsg::Input(bytes)) => leftovers.push(bytes),
                Ok(_) => continue,
                Err(_) => break,
            }
        }
        assert!(
            leftovers.is_empty(),
            "the retired socket must never see another byte: {leftovers:?}"
        );
    }

    #[gpui::test]
    fn buffer_search_honors_case_and_regex_toggles(cx: &mut TestAppContext) {
        let (window, mut daemon) = harness(cx);

        DaemonMsg::Output(b"Hello World\r\nhello world\r\nWORLD wide\r\n".to_vec())
            .encode(&mut daemon)
            .unwrap();

        for _ in 0..200 {
            let ready = window
                .update(cx, |v, _, _| {
                    let term = v.terminal.term.lock();
                    let grid = term.grid();
                    (0..grid.screen_lines() as i32)
                        .any(|l| (0..grid.columns()).any(|c| grid[Line(l)][Column(c)].c == 'W'))
                })
                .unwrap();
            if ready {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        window
            .update(cx, |view, window, cx| {
                fn set_query(
                    view: &mut TerminalView,
                    q: &str,
                    window: &mut Window,
                    cx: &mut Context<TerminalView>,
                ) {
                    let input = view.search.as_ref().unwrap().input.clone();
                    input.update(cx, |s, cx| s.set_value(q, window, cx));
                    view.recompute_matches(cx);
                }

                view.open_search(window, cx);
                assert!(view.search.is_some(), "Cmd+F opens the bar");

                set_query(view, "world", window, cx);
                assert_eq!(view.search.as_ref().unwrap().matches.len(), 3);
                assert!(!view.search_regex_error);

                view.search_case_sensitive = true;
                view.recompute_matches(cx);
                assert_eq!(view.search.as_ref().unwrap().matches.len(), 1);
                view.search_case_sensitive = false;

                set_query(view, "wor.d", window, cx);
                assert_eq!(view.search.as_ref().unwrap().matches.len(), 0);
                view.search_regex = true;
                view.recompute_matches(cx);
                assert_eq!(view.search.as_ref().unwrap().matches.len(), 3);

                view.search_regex = true;
                set_query(view, "(", window, cx);
                assert!(view.search_regex_error);
                assert_eq!(view.search.as_ref().unwrap().matches.len(), 0);
                view.search_regex = false;
                view.recompute_matches(cx);
                assert!(!view.search_regex_error);

                view.close_search(window, cx);
                assert_eq!(view.search_last_query, "(");
                assert!(view.search.is_none());
            })
            .unwrap();
    }

    /// A match point is an absolute (line, column) against the width it was
    /// scanned at, so a column change reflows the text out from under every
    /// highlight. Output rescans them, but a quiet pane has none coming —
    /// the resize itself has to rescan (#586).
    #[gpui::test]
    fn a_column_resize_rescans_the_open_searchs_highlights(cx: &mut TestAppContext) {
        // Rooted: the open bar's input reaches for `Root` when a frame draws
        // (see `rooted_harness`).
        let (window, view, mut daemon) = rooted_harness(cx);

        // 76 columns of text: one row at 80 wide, wrapped onto two at 40.
        let mut line = vec![b'a'; 70];
        line.extend_from_slice(b"needle\r\n");
        DaemonMsg::Output(line).encode(&mut daemon).unwrap();

        for _ in 0..200 {
            let ready = cx.update(|cx| {
                let v = view.read(cx);
                let term = v.terminal.term.lock();
                let grid = term.grid();
                (0..grid.screen_lines() as i32)
                    .any(|l| (0..grid.columns()).any(|c| grid[Line(l)][Column(c)].c == 'n'))
            });
            if ready {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        window
            .update(cx, |_, window, cx| {
                view.update(cx, |v, cx| {
                    v.open_search(window, cx);
                    let input = v.search.as_ref().unwrap().input.clone();
                    input.update(cx, |s, cx| s.set_value("needle", window, cx));
                    v.recompute_matches(cx);
                    let before = *v.search.as_ref().unwrap().matches[0].start();
                    assert_eq!(
                        (before.line.0, before.column.0),
                        (0, 70),
                        "one unwrapped row at 80 columns"
                    );

                    // No output, no debounce: the resize alone has to move the
                    // highlight to where the reflow put the text. Where exactly
                    // the wrapped half lands (next row, or the first half pushed
                    // into scrollback) is the grid's business — what matters is
                    // that the highlight sits on the needle, not its old row.
                    v.set_grid_size(40, 24, px(8.), px(17.), 1., cx);
                    let after = *v.search.as_ref().unwrap().matches[0].start();
                    assert_ne!(
                        (after.line.0, after.column.0),
                        (0, 70),
                        "column 70 does not even exist at 40 wide — a stale point"
                    );
                    let term = v.terminal.term.lock();
                    let cell = term.grid()[after.line][after.column].c;
                    drop(term);
                    assert_eq!(cell, 'n', "the highlight follows the reflowed text");

                    // A rows-only change reflows nothing; the scan must not move.
                    v.set_grid_size(40, 12, px(8.), px(17.), 1., cx);
                    let still = *v.search.as_ref().unwrap().matches[0].start();
                    assert_eq!(
                        (still.line.0, still.column.0),
                        (after.line.0, after.column.0)
                    );
                });
            })
            .unwrap();
    }

    /// The composer end to end on a live pane: laid over the agent's input
    /// once the input is on screen, a message leaves as one paste and then its
    /// own Enter, the box steps aside — keyboard and all — while the agent
    /// shows something else where its input goes, comes back when the input
    /// does, and is gone when the agent quits.
    #[gpui::test]
    fn the_composer_stands_in_for_the_agents_input_and_steps_aside_for_its_prompts(
        cx: &mut TestAppContext,
    ) {
        use crate::core::cli_agent::{AgentSessionState, AgentStatus, CLIAgent};

        let (window, view, mut daemon) = rooted_harness(cx);
        let draw = |cx: &mut TestAppContext| {
            window.update(cx, |_, window, _| window.refresh()).unwrap();
            cx.executor()
                .advance_clock(std::time::Duration::from_millis(400));
            cx.run_until_parked();
        };
        let wait_for = |cx: &mut TestAppContext, want: &dyn Fn(&TerminalView) -> bool| {
            for _ in 0..200 {
                if cx.update(|cx| want(view.read(cx))) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            panic!("the pane never got there");
        };
        let screen_has = |v: &TerminalView, needle: char| {
            let term = v.terminal.term.lock();
            let grid = term.grid();
            (0..grid.screen_lines() as i32)
                .any(|l| (0..grid.columns()).any(|c| grid[Line(l)][Column(c)].c == needle))
        };
        // Let the window lay the grid out first: the agent draws for the size
        // it is given, as Claude Code does after every resize.
        draw(cx);
        let (cols, lines) = cx.update(|cx| {
            let term = view.read(cx).terminal.term.lock();
            (term.columns(), term.screen_lines())
        });
        let rule = "─".repeat(cols);
        // Claude Code's input, as it draws it: the prompt between two rules
        // at the bottom of the screen, its status row under them.
        let input = format!(
            "\x1b[2J\x1b[H⏺ Ready.\x1b[{};1H{rule}\x1b[{};1H❯ \x1b[{};1H{rule}\x1b[{};1H  ? for shortcuts",
            lines - 3,
            lines - 2,
            lines - 1,
            lines,
        );

        window
            .update(cx, |_, window, cx| {
                view.update(cx, |v, cx| v.toggle_composer(window, cx));
            })
            .unwrap();
        assert!(
            cx.update(|cx| view.read(cx).composer.is_none()),
            "a shell has nobody to compose for"
        );

        DaemonMsg::Agent(Some(CLIAgent::Claude))
            .encode(&mut daemon)
            .unwrap();
        DaemonMsg::Output(format!("\x1b[?2004h{input}").into_bytes())
            .encode(&mut daemon)
            .unwrap();
        wait_for(cx, &|v| {
            v.agent() == Some(CLIAgent::Claude)
                && screen_has(v, '❯')
                && v.terminal
                    .term
                    .lock()
                    .mode()
                    .contains(TermMode::BRACKETED_PASTE)
        });
        let rows = cx.update(|cx| view.read(cx).terminal.size().rows);

        window
            .update(cx, |_, window, cx| {
                view.update(cx, |v, cx| v.toggle_composer(window, cx));
            })
            .unwrap();
        draw(cx);
        window
            .update(cx, |_, window, cx| {
                view.update(cx, |v, cx| {
                    assert!(
                        v.composer_shown(),
                        "the input is on screen, so the box is over it"
                    );
                    let input = v.composer.as_ref().unwrap().input.clone();
                    assert!(
                        input.read(cx).focus_handle(cx).is_focused(window),
                        "opening the box puts the caret in it"
                    );
                    input.update(cx, |s, cx| s.set_value("one\ntwo", window, cx));
                });
            })
            .unwrap();
        assert_eq!(
            cx.update(|cx| view.read(cx).terminal.size().rows),
            rows,
            "laid over the input, the box leaves the grid its rows"
        );

        window
            .update(cx, |_, window, cx| {
                view.update(cx, |v, cx| v.submit_composer(window, cx));
            })
            .unwrap();
        draw(cx);
        assert_eq!(next_input(&mut daemon), b"\x1b[200~one\ntwo\x1b[201~");
        assert_eq!(
            next_input(&mut daemon),
            b"\r",
            "Enter goes as its own write"
        );
        assert_eq!(
            cx.update(|cx| view
                .read(cx)
                .composer
                .as_ref()
                .unwrap()
                .input
                .read(cx)
                .value()),
            "",
            "a sent message leaves the box"
        );

        // A click on the grid takes the keyboard out of the box, and it
        // stays out: the box does not pull it back on the next frame.
        window
            .update(cx, |_, window, cx| {
                view.update(cx, |v, cx| window.focus(&v.focus_handle, cx));
            })
            .unwrap();
        draw(cx);
        draw(cx);
        window
            .update(cx, |_, window, cx| {
                view.update(cx, |v, _| {
                    assert!(
                        v.focus_handle.is_focused(window),
                        "the keyboard stays where the click put it"
                    );
                    assert!(!v.composer_focused);
                });
            })
            .unwrap();

        // A paste at the grid is for the input under the box: it goes into
        // the box, and the keyboard with it — never unseen into the agent.
        view.update(cx, |v, cx| v.paste("pasted\nhere".into(), cx));
        draw(cx);
        window
            .update(cx, |_, window, cx| {
                view.update(cx, |v, cx| {
                    let input = v.composer.as_ref().unwrap().input.clone();
                    assert_eq!(input.read(cx).value(), "pasted\nhere");
                    assert!(input.read(cx).focus_handle(cx).is_focused(window));
                    input.update(cx, |s, cx| s.set_value("", window, cx));
                });
            })
            .unwrap();

        // A picker takes the input's place. Past the grace period the box
        // steps aside and the keyboard goes to the TUI.
        DaemonMsg::Output(
            b"\x1b[2J\x1b[H Select model\r\n \xe2\x9d\xaf 1. Opus\r\n   2. Sonnet".to_vec(),
        )
        .encode(&mut daemon)
        .unwrap();
        wait_for(cx, &|v| !screen_has(v, '─'));
        draw(cx);
        std::thread::sleep(super::super::composer::STEP_ASIDE_AFTER);
        draw(cx);
        window
            .update(cx, |_, window, cx| {
                view.update(cx, |v, _| {
                    assert!(!v.composer_shown(), "the picker is not covered");
                    assert!(
                        v.focus_handle.is_focused(window),
                        "the picker has the keyboard"
                    );
                });
            })
            .unwrap();

        // The input comes back, and so do the box and its caret.
        DaemonMsg::Output(input.clone().into_bytes())
            .encode(&mut daemon)
            .unwrap();
        wait_for(cx, &|v| screen_has(v, '─'));
        draw(cx);
        window
            .update(cx, |_, window, cx| {
                view.update(cx, |v, cx| {
                    assert!(v.composer_shown());
                    let input = v.composer.as_ref().unwrap().input.clone();
                    assert!(input.read(cx).focus_handle(cx).is_focused(window));
                });
            })
            .unwrap();

        // A question the hooks report steps it aside at once, and nothing in
        // the box is sent as the answer.
        DaemonMsg::AgentStatus(Some(AgentSessionState {
            status: AgentStatus::Waiting,
            rich: true,
            ..Default::default()
        }))
        .encode(&mut daemon)
        .unwrap();
        wait_for(cx, &|v| {
            v.agent_session()
                .is_some_and(|s| s.status == AgentStatus::Waiting)
        });
        window
            .update(cx, |_, window, cx| {
                view.update(cx, |v, cx| {
                    let input = v.composer.as_ref().unwrap().input.clone();
                    input.update(cx, |s, cx| s.set_value("yes", window, cx));
                    v.submit_composer(window, cx);
                });
            })
            .unwrap();
        draw(cx);
        assert_eq!(
            next_input_until_timeout(&mut daemon),
            None,
            "a question in the TUI is not answered from the box"
        );
        assert!(cx.update(|cx| !view.read(cx).composer_shown()));
        assert_eq!(
            cx.update(|cx| view
                .read(cx)
                .composer
                .as_ref()
                .unwrap()
                .input
                .read(cx)
                .value()),
            "yes",
            "the held message stays in the box"
        );

        DaemonMsg::Agent(None).encode(&mut daemon).unwrap();
        wait_for(cx, &|v| v.agent().is_none());
        draw(cx);
        window
            .update(cx, |_, window, cx| {
                view.update(cx, |v, _| {
                    assert!(!v.composer_shown(), "no agent, no box");
                    assert!(
                        v.focus_handle.is_focused(window),
                        "the keyboard goes back to the terminal"
                    );
                });
            })
            .unwrap();
    }

    /// The selection that seeds the search query is the thing being searched
    /// for — opening the bar must not erase it, and closing the bar must not
    /// either (#584). Only *changing* the query retires it.
    #[gpui::test]
    fn the_search_bar_opens_and_closes_around_a_grid_selection(cx: &mut TestAppContext) {
        let (window, view, mut daemon) = rooted_harness(cx);

        DaemonMsg::Output(b"some needle in the haystack\r\n".to_vec())
            .encode(&mut daemon)
            .unwrap();
        for _ in 0..200 {
            let ready = cx.update(|cx| {
                let v = view.read(cx);
                let term = v.terminal.term.lock();
                let grid = term.grid();
                (0..grid.screen_lines() as i32)
                    .any(|l| (0..grid.columns()).any(|c| grid[Line(l)][Column(c)].c == 'n'))
            });
            if ready {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        window
            .update(cx, |_, window, cx| {
                view.update(cx, |v, cx| {
                    // Select "needle" (row 0, columns 5..=10 — the end side
                    // includes its cell) — the seed the bar picks up.
                    let mut sel = Selection::new(
                        SelectionType::Simple,
                        Point::new(Line(0), Column(5)),
                        Side::Left,
                    );
                    sel.update(Point::new(Line(0), Column(10)), Side::Right);
                    v.terminal.term.lock().selection = Some(sel);

                    v.open_search(window, cx);
                    assert_eq!(
                        v.search.as_ref().unwrap().input.read(cx).value(),
                        "needle",
                        "the bar opens on the selection as its query"
                    );
                    assert!(
                        v.terminal.term.lock().selection.is_some(),
                        "opening the bar must not eat the selection that seeded it"
                    );

                    v.close_search(window, cx);
                    assert!(
                        v.terminal.term.lock().selection.is_some(),
                        "closing the bar must not eat it either"
                    );

                    // But a query the user *changed* retires the old selection:
                    // it no longer names what the search is about.
                    v.open_search(window, cx);
                    let input = v.search.as_ref().unwrap().input.clone();
                    input.update(cx, |s, cx| s.set_value("haystack", window, cx));
                    v.recompute_matches(cx);
                    assert!(
                        v.terminal.term.lock().selection.is_none(),
                        "a changed query retires the stale selection"
                    );
                });
            })
            .unwrap();
    }

    #[gpui::test]
    fn output_under_an_open_search_bar_is_searched_too(cx: &mut TestAppContext) {
        let (window, view, mut daemon) = rooted_harness(cx);

        fn wait_for(cx: &mut TestAppContext, view: &Entity<TerminalView>, needle: char) {
            for _ in 0..200 {
                let seen = cx.update(|cx| {
                    let v = view.read(cx);
                    let term = v.terminal.term.lock();
                    let grid = term.grid();
                    (0..grid.screen_lines() as i32)
                        .any(|l| (0..grid.columns()).any(|c| grid[Line(l)][Column(c)].c == needle))
                });
                if seen {
                    return;
                }
                cx.run_until_parked();
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            panic!("the pane never printed {needle:?}");
        }

        DaemonMsg::Output(b"world 1\r\n".to_vec())
            .encode(&mut daemon)
            .unwrap();
        wait_for(cx, &view, '1');

        window
            .update(cx, |_, window, cx| {
                view.update(cx, |v, cx| {
                    v.open_search(window, cx);
                    let input = v.search.as_ref().unwrap().input.clone();
                    input.update(cx, |s, cx| s.set_value("world", window, cx));
                    v.recompute_matches(cx);
                    assert_eq!(v.search.as_ref().unwrap().matches.len(), 1);
                });
            })
            .unwrap();

        // A second line arrives while the bar is up. Until it is rescanned the
        // count still says 1, and the one highlight it does draw has slid onto
        // whatever line took the old one's place.
        DaemonMsg::Output(b"world 2\r\n".to_vec())
            .encode(&mut daemon)
            .unwrap();
        wait_for(cx, &view, '2');
        for _ in 0..8 {
            cx.executor()
                .advance_clock(super::super::search::SCAN_DEBOUNCE * 2);
            cx.run_until_parked();
        }

        cx.update(|cx| {
            let v = view.read(cx);
            let search = v.search.as_ref().expect("the bar is still open");
            assert_eq!(
                search.matches.len(),
                2,
                "the line printed under the open bar has to be counted too"
            );
            assert_eq!(
                search.current_index,
                Some(0),
                "and the match the user was standing on is still the one they are on"
            );
            assert!(
                !v.search_scan_armed,
                "the debounce has to settle, not rescan forever"
            );
        });
    }

    /// Print lines into the grid and post the wakeup the reader thread would
    /// have posted behind them.
    ///
    /// Going through the parser directly rather than the socket keeps the two
    /// tests below off both real time and the clock: the pane has printed by
    /// the time this returns, and no timer has had a chance to fire.
    fn print(cx: &mut TestAppContext, view: &Entity<TerminalView>, lines: Vec<String>) {
        cx.update(|cx| {
            view.update(cx, |v, cx| {
                {
                    use alacritty_terminal::vte::ansi::Handler as _;
                    let mut term = v.terminal.term.lock();
                    for line in lines {
                        for c in line.chars() {
                            term.input(c);
                        }
                        term.carriage_return();
                        term.linefeed();
                    }
                }
                v.handle_event(AlacEvent::Wakeup, cx);
            })
        });
    }

    /// Filler that scrolls the grid without ever matching the query.
    fn filler(lines: usize) -> Vec<String> {
        (0..lines).map(|i| format!("filler {i}")).collect()
    }

    /// What the grid holds where the current match says its word starts, so a
    /// test can ask the question the eye asks: is the highlight still on it?
    fn word_at_the_match(
        cx: &mut TestAppContext,
        view: &Entity<TerminalView>,
        len: usize,
    ) -> String {
        cx.update(|cx| {
            let v = view.read(cx);
            let start = *v
                .search
                .as_ref()
                .and_then(|s| s.current())
                .expect("a match to stand on")
                .start();
            let term = v.terminal.term.lock();
            let grid = term.grid();
            (0..len)
                .map(|i| grid[start.line][Column(start.column.0 + i)].c)
                .collect()
        })
    }

    /// Print the searched-for word and bury it in the scrollback, then open the
    /// bar on it. Returns with exactly one match, sitting in history.
    fn search_a_buried_word(
        window: &gpui::WindowHandle<gpui_component::Root>,
        cx: &mut TestAppContext,
        view: &Entity<TerminalView>,
    ) {
        let rows = cx.update(|cx| view.read(cx).terminal.term.lock().grid().screen_lines());
        print(cx, view, vec!["world 1".to_string()]);
        print(cx, view, filler(rows + 8));
        cx.update(|cx| {
            assert!(
                view.read(cx).terminal.term.lock().grid().history_size() > 0,
                "the word has to be in the scrollback for the grid to scroll under it"
            );
        });

        window
            .update(cx, |_, window, cx| {
                view.update(cx, |v, cx| {
                    v.open_search(window, cx);
                    let input = v.search.as_ref().unwrap().input.clone();
                    input.update(cx, |s, cx| s.set_value("world", window, cx));
                    v.recompute_matches(cx);
                    assert_eq!(v.search.as_ref().unwrap().matches.len(), 1);
                });
            })
            .unwrap();
    }

    /// Drawing must never queue for the grid lock.
    ///
    /// One UI thread paints every pane in every window, and the thread holding
    /// this lock is the pane's own reader part-way through feeding a batch of
    /// output into the emulator. A draw that waited for it would wire one
    /// pane's write speed to the frame rate of the whole window — the read-side
    /// twin of #709, which was this same thread parked in `write(2)`.
    ///
    /// No second thread and no timing: `try_lock` fails against a lock this
    /// thread already holds, so "the reader has it" is reproduced exactly, with
    /// nothing to race. The cost of that trade is what a regression looks like
    /// — put `lock()` back and this test hangs on the re-entry rather than
    /// failing, which reads as a CI timeout on exactly this name.
    #[gpui::test]
    fn a_frame_that_cannot_have_the_grid_leaves_the_previous_one_alone(cx: &mut TestAppContext) {
        use super::super::element::PaintColors;

        let (_window, view, _daemon) = rooted_harness(cx);
        let element = TerminalElement::new(view.clone());
        let mut buf = Vec::new();
        let build = |cx: &mut TestAppContext, buf: &mut Vec<RenderCell>, must_block: bool| {
            cx.update(|cx| {
                let colors = PaintColors::resolve(cx.theme(), cx);
                element.build_grid(
                    &colors,
                    buf,
                    24,
                    80,
                    false,
                    cx,
                    1.,
                    gpui::Rgba::default(),
                    must_block,
                )
            })
        };

        assert!(
            build(cx, &mut buf, true).is_some(),
            "the first frame has no previous grid to stand in for it, so it waits and builds"
        );
        assert_eq!(buf.len(), 24 * 80);

        // Shortened so the next call cannot touch the buffer without saying so:
        // building would `clear` and `resize` it back to a full grid.
        buf.truncate(3);
        let term = cx.update(|cx| view.read(cx).terminal.term.clone());
        let held = term.lock();
        let refused = build(cx, &mut buf, false);
        drop(held);

        assert!(
            refused.is_none(),
            "a frame that cannot have the lock says so instead of waiting for it"
        );
        assert_eq!(
            buf.len(),
            3,
            "the previous frame's cells have to survive for that frame to be painted again"
        );

        assert!(
            build(cx, &mut buf, false).is_some(),
            "with the lock free, a frame builds without being told to wait"
        );
        assert_eq!(buf.len(), 24 * 80);
    }

    #[gpui::test]
    fn a_highlight_follows_its_text_as_output_scrolls_under_it(cx: &mut TestAppContext) {
        let (window, view, _daemon) = rooted_harness(cx);
        search_a_buried_word(&window, cx, &view);
        assert_eq!(
            word_at_the_match(cx, &view, 5),
            "world",
            "the scan has to name its own word"
        );

        // Output arrives and the clock never moves, so nothing rescans: the
        // stored point is all the highlight has to go on. Every line printed
        // here slid the grid up under it, and it has to have come along.
        print(cx, &view, filler(7));
        cx.update(|cx| {
            assert!(
                view.read(cx).search_scan_armed,
                "the rescan is still waiting for the pane to go quiet"
            );
        });
        assert_eq!(
            word_at_the_match(cx, &view, 5),
            "world",
            "a match point has to name the row its text scrolled to, \
             not the row it was read from"
        );
    }

    #[gpui::test]
    fn a_pane_that_never_pauses_is_rescanned_anyway(cx: &mut TestAppContext) {
        let (window, view, _daemon) = rooted_harness(cx);
        search_a_buried_word(&window, cx, &view);

        // A pane mid-flood: something new lands every half debounce window, so
        // the pause the rescan is waiting for never comes.
        for i in 0..(super::super::search::SCAN_LAG_LIMIT * 2 + 2) {
            print(cx, &view, vec![format!("world {}", i + 2)]);
            cx.executor()
                .advance_clock(super::super::search::SCAN_DEBOUNCE / 2);
            cx.run_until_parked();
        }

        cx.update(|cx| {
            let search = view
                .read(cx)
                .search
                .as_ref()
                .expect("the bar is still open");
            assert!(
                search.matches.len() > 1,
                "printing without a pause must not hold the scan off forever, \
                 got {} matches",
                search.matches.len()
            );
        });
    }

    #[gpui::test]
    fn child_exit_marks_the_view_exited(cx: &mut TestAppContext) {
        let (window, _daemon) = harness(cx);
        window
            .update(cx, |view, _, cx| {
                view.handle_event(AlacEvent::Exit, cx);
                assert!(view.terminal.exited);
                assert_eq!(view.title, "tty7 — process exited");
            })
            .unwrap();
    }

    /// Holding Backspace on an empty bash prompt (or Tab with nothing to
    /// complete) rings the bell at key-repeat rate. Every flash used to arm its
    /// own clear timer, so the first bell's timer blanked a flash the fifth bell
    /// had just re-lit, and the pane strobed for as long as the key was held
    /// (#874).
    #[gpui::test]
    fn a_bell_rung_at_key_repeat_rate_holds_one_steady_flash(cx: &mut TestAppContext) {
        let (window, _daemon) = harness(cx);
        let lit =
            |cx: &mut TestAppContext| window.update(cx, |view, _, _| view.bell_flash).unwrap();

        let repeat = std::time::Duration::from_millis(33);
        let mut dark = Vec::new();
        for i in 0..30 {
            window
                .update(cx, |view, _, cx| view.handle_event(AlacEvent::Bell, cx))
                .unwrap();
            cx.executor().advance_clock(repeat);
            cx.run_until_parked();
            if !lit(cx) {
                dark.push(i);
            }
        }
        assert!(
            dark.is_empty(),
            "the flash went dark between bells after repeats {dark:?}"
        );

        cx.executor()
            .advance_clock(std::time::Duration::from_millis(300));
        cx.run_until_parked();
        assert!(!lit(cx), "the flash outlived the last bell");
    }

    #[gpui::test]
    fn text_area_size_request_replies_with_the_current_geometry(cx: &mut TestAppContext) {
        let (window, mut daemon) = harness(cx);
        let want = window
            .update(cx, |view, _, cx| {
                let size = view.terminal.size();
                let fmt = std::sync::Arc::new(|ws: alacritty_terminal::event::WindowSize| {
                    format!("{}x{}", ws.num_cols, ws.num_lines)
                });
                view.handle_event(AlacEvent::TextAreaSizeRequest(fmt), cx);
                format!("{}x{}", size.cols, size.rows)
            })
            .unwrap();
        assert_eq!(next_input(&mut daemon), want.into_bytes());
    }

    #[gpui::test]
    fn daemon_output_reaches_the_grid_through_the_event_pump(cx: &mut TestAppContext) {
        let (window, mut daemon) = harness(cx);

        let read_row = |cx: &mut TestAppContext, len: usize| -> String {
            window
                .update(cx, |view, _, _| {
                    let term = view.terminal.term.clone();
                    let term = term.lock();
                    let grid = term.grid();
                    (0..len)
                        .map(|c| grid[alacritty_terminal::index::Line(0)][Column(c)].c)
                        .collect()
                })
                .unwrap()
        };
        let wait_for = |cx: &mut TestAppContext, want: &str| {
            let mut got = String::new();
            for _ in 0..400 {
                cx.run_until_parked();
                got = read_row(cx, want.chars().count());
                if got == want {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            got
        };

        DaemonMsg::Output(b"hello".to_vec())
            .encode(&mut daemon)
            .unwrap();
        assert_eq!(wait_for(cx, "hello"), "hello");

        DaemonMsg::Output(b" again".to_vec())
            .encode(&mut daemon)
            .unwrap();
        assert_eq!(wait_for(cx, "hello again"), "hello again");
    }

    #[gpui::test]
    fn copy_on_select_writes_the_clipboard_at_mouse_up(cx: &mut TestAppContext) {
        let (window, mut daemon) = harness(cx);

        DaemonMsg::Output(b"hello world".to_vec())
            .encode(&mut daemon)
            .unwrap();
        for _ in 0..400 {
            cx.run_until_parked();
            let row: String = window
                .update(cx, |view, _, _| {
                    let term = view.terminal.term.clone();
                    let term = term.lock();
                    (0..11)
                        .map(|c| term.grid()[alacritty_terminal::index::Line(0)][Column(c)].c)
                        .collect()
                })
                .unwrap();
            if row == "hello world" {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        let drag_hello = |cx: &mut TestAppContext| {
            window
                .update(cx, |view, _, cx| {
                    view.on_select_start(0, 0, true, 1, false, cx);
                    view.on_select_update(4, 0, false, cx);
                    view.on_select_end(cx);
                })
                .unwrap();
        };
        drag_hello(cx);
        assert_eq!(
            cx.update(|cx| cx.read_from_clipboard()),
            None,
            "default-off must never write the clipboard"
        );

        cx.update(|cx| cx.update_global::<Config, _>(|cfg, _| cfg.copy_on_select = true));
        drag_hello(cx);
        let text = cx.update(|cx| cx.read_from_clipboard().and_then(|item| item.text()));
        assert_eq!(text.as_deref(), Some("hello"));

        let selected = window
            .update(cx, |view, _, _| {
                view.terminal.term.lock().selection.is_some()
            })
            .unwrap();
        assert!(
            selected,
            "copy-on-select must keep the selection highlighted"
        );
    }

    #[gpui::test]
    fn ctrl_c_copy_consumes_the_selection_so_the_next_press_is_sigint(cx: &mut TestAppContext) {
        let (window, mut daemon) = harness(cx);

        DaemonMsg::Output(b"hello world".to_vec())
            .encode(&mut daemon)
            .unwrap();
        for _ in 0..400 {
            cx.run_until_parked();
            let row: String = window
                .update(cx, |view, _, _| {
                    let term = view.terminal.term.clone();
                    let term = term.lock();
                    (0..11)
                        .map(|c| term.grid()[alacritty_terminal::index::Line(0)][Column(c)].c)
                        .collect()
                })
                .unwrap();
            if row == "hello world" {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        window
            .update(cx, |view, window, cx| {
                view.on_select_start(0, 0, true, 1, false, cx);
                view.on_select_update(4, 0, false, cx);
                view.on_select_end(cx);
                assert!(view.has_selection(), "the drag must leave a selection");

                let consumed = view.handle_cmd_shortcut(&key("ctrl-c"), window, cx);
                assert!(matches!(consumed, CmdKey::Consumed));
                assert!(
                    !view.has_selection(),
                    "the Ctrl+C copy must consume the selection"
                );

                let fell_through = view.handle_cmd_shortcut(&key("ctrl-c"), window, cx);
                assert!(matches!(fell_through, CmdKey::FallThrough));
            })
            .unwrap();
        let text = cx.update(|cx| cx.read_from_clipboard().and_then(|item| item.text()));
        assert_eq!(text.as_deref(), Some("hello"));
    }

    #[gpui::test]
    fn cmd_v_pastes_on_the_alternate_screen(cx: &mut TestAppContext) {
        let (window, mut daemon) = harness(cx);
        cx.update(|cx| cx.write_to_clipboard(ClipboardItem::new_string("echo hi".into())));
        alt_screen_ready(&window, cx, &mut daemon);

        window
            .update(cx, |view, window, cx| {
                let pasted = view.handle_cmd_shortcut(&key("cmd-v"), window, cx);
                assert!(
                    matches!(pasted, CmdKey::Consumed),
                    "Cmd+V carries no control code and pastes on every screen"
                );
            })
            .unwrap();
        assert_eq!(next_input(&mut daemon), b"echo hi".to_vec());
        assert_eq!(next_input_until_timeout(&mut daemon), None);
    }

    /// The Ctrl+V half of the same key, through the real keymap: whether it
    /// pastes is the `AlternatePaste` binding's decision, not this view's, so
    /// these two drive it the way a user does rather than calling in.
    #[cfg(not(target_os = "macos"))]
    #[gpui::test]
    fn ctrl_v_pastes_at_a_prompt(cx: &mut TestAppContext) {
        crate::core::config::pin_test_config_dir();
        let (window, mut daemon) = harness(cx);
        cx.update(|cx| crate::ui::keymap::init(cx));
        cx.update(|cx| cx.write_to_clipboard(ClipboardItem::new_string("echo hi".into())));
        window
            .update(cx, |view, window, cx| {
                assert!(!view.on_alt_screen());
                window.activate_window();
                view.focus_handle.focus(window, cx);
            })
            .unwrap();

        let mut vcx = gpui::VisualTestContext::from_window(window.into(), cx);
        vcx.simulate_keystrokes("ctrl-v");

        assert_eq!(
            next_input_until_timeout(&mut daemon),
            Some(b"echo hi".to_vec())
        );
    }

    #[cfg(not(target_os = "macos"))]
    #[gpui::test]
    fn ctrl_v_reaches_a_full_screen_program_as_syn(cx: &mut TestAppContext) {
        crate::core::config::pin_test_config_dir();
        let (window, mut daemon) = harness(cx);
        cx.update(|cx| crate::ui::keymap::init(cx));
        cx.update(|cx| cx.write_to_clipboard(ClipboardItem::new_string("echo hi".into())));
        alt_screen_ready(&window, cx, &mut daemon);
        window
            .update(cx, |view, window, cx| {
                window.activate_window();
                view.focus_handle.focus(window, cx);
            })
            .unwrap();

        let mut vcx = gpui::VisualTestContext::from_window(window.into(), cx);
        vcx.simulate_keystrokes("ctrl-v");

        assert_eq!(next_input_until_timeout(&mut daemon), Some(vec![0x16]));
    }

    /// The other half of that rule, which the binding's context cannot state.
    ///
    /// gpui matches a keystroke against the frame it last *painted*, so
    /// `!alt_screen` outlives the switch by a frame: launch a full-screen
    /// program and hit Ctrl+V before the next paint and the keymap still
    /// believes the pane is at a prompt. The action asks the grid itself, so
    /// the clipboard never lands in a program that would run it as commands.
    #[gpui::test]
    fn alternate_paste_asks_the_grid_and_not_the_last_frame(cx: &mut TestAppContext) {
        let (window, mut daemon) = harness(cx);
        cx.update(|cx| cx.write_to_clipboard(ClipboardItem::new_string("echo hi".into())));

        window
            .update(cx, |view, _window, cx| {
                assert!(!view.on_alt_screen());
                view.alternate_paste(cx);
            })
            .unwrap();
        assert_eq!(next_input(&mut daemon), b"echo hi".to_vec());

        alt_screen_ready(&window, cx, &mut daemon);
        window
            .update(cx, |view, _window, cx| view.alternate_paste(cx))
            .unwrap();
        assert_eq!(
            next_input_until_timeout(&mut daemon),
            None,
            "the paste is withheld even when the frame that matched said otherwise"
        );
    }

    /// `Ctrl-^`, which used to die in a hardcoded block that swallowed every
    /// Ctrl+digit off macOS — nothing has claimed those chords since tabs
    /// moved to Alt+1..9.
    #[gpui::test]
    fn ctrl_6_reaches_the_pty_as_rs(cx: &mut TestAppContext) {
        crate::core::config::pin_test_config_dir();
        let (window, mut daemon) = harness(cx);
        cx.update(|cx| crate::ui::keymap::init(cx));
        window
            .update(cx, |view, window, cx| {
                window.activate_window();
                view.focus_handle.focus(window, cx);
            })
            .unwrap();

        let mut vcx = gpui::VisualTestContext::from_window(window.into(), cx);
        vcx.simulate_keystrokes("ctrl-6");

        assert_eq!(next_input_until_timeout(&mut daemon), Some(vec![0x1e]));
    }

    #[cfg(target_os = "macos")]
    #[gpui::test]
    fn cmd_backspace_reaches_a_foreground_tui_as_ctrl_u(cx: &mut TestAppContext) {
        crate::core::config::pin_test_config_dir();
        let (window, mut daemon) = harness(cx);
        window
            .update(cx, |view, window, cx| {
                assert!(
                    !view.input_active(),
                    "the foreground process, not tty7's editor, owns input"
                );
                view.on_key_down(
                    &KeyDownEvent {
                        keystroke: gpui::Keystroke {
                            modifiers: Modifiers {
                                platform: true,
                                ..Modifiers::default()
                            },
                            key: "backspace".into(),
                            key_char: None,
                        },
                        is_held: false,
                        prefer_character_input: false,
                    },
                    window,
                    cx,
                );
            })
            .unwrap();

        assert_eq!(next_input_until_timeout(&mut daemon), Some(vec![0x15]));
    }

    #[cfg(target_os = "macos")]
    #[gpui::test]
    fn cmd_navigation_reaches_a_foreground_tui_as_readline_controls(cx: &mut TestAppContext) {
        crate::core::config::pin_test_config_dir();
        let (window, mut daemon) = harness(cx);

        for (key, expected) in [("left", 0x01), ("right", 0x05), ("delete", 0x0b)] {
            window
                .update(cx, |view, window, cx| {
                    assert!(!view.input_active(), "the foreground TUI owns input");
                    view.on_key_down(
                        &KeyDownEvent {
                            keystroke: gpui::Keystroke {
                                modifiers: Modifiers {
                                    platform: true,
                                    ..Modifiers::default()
                                },
                                key: key.into(),
                                key_char: None,
                            },
                            is_held: false,
                            prefer_character_input: false,
                        },
                        window,
                        cx,
                    );
                })
                .unwrap();
            assert_eq!(next_input_until_timeout(&mut daemon), Some(vec![expected]));
        }
    }

    #[cfg(target_os = "macos")]
    #[gpui::test]
    fn cmd_backspace_releases_held_input_before_ctrl_u(cx: &mut TestAppContext) {
        crate::core::config::pin_test_config_dir();
        let (window, mut daemon) = harness(cx);
        DaemonMsg::Prompt {
            active: true,
            at_prompt: false,
            last_exit: None,
        }
        .encode(&mut daemon)
        .unwrap();
        for _ in 0..200 {
            cx.run_until_parked();
            let gap = window
                .update(cx, |view, _, _| {
                    view.terminal.shell_active() && !view.terminal.at_prompt()
                })
                .unwrap();
            if gap {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        window
            .update(cx, |view, window, cx| {
                view.commit_text("ls", cx);
                view.on_key_down(
                    &KeyDownEvent {
                        keystroke: gpui::Keystroke {
                            modifiers: Modifiers {
                                platform: true,
                                ..Modifiers::default()
                            },
                            key: "backspace".into(),
                            key_char: None,
                        },
                        is_held: false,
                        prefer_character_input: false,
                    },
                    window,
                    cx,
                );
            })
            .unwrap();

        assert_eq!(
            next_input_until_timeout(&mut daemon),
            Some(b"ls".to_vec()),
            "held text must reach the PTY before the line-kill"
        );
        assert_eq!(
            next_input_until_timeout(&mut daemon),
            Some(vec![0x15]),
            "Ctrl-U must follow the text it clears"
        );
    }

    #[gpui::test]
    fn paste_to_the_pty_consumes_the_selection(cx: &mut TestAppContext) {
        let (window, mut daemon) = harness(cx);
        window
            .update(cx, |view, _, cx| {
                view.select_all(cx);
                assert!(view.has_selection());
                view.paste("echo hi".into(), cx);
                assert!(
                    !view.has_selection(),
                    "a PTY paste must consume the selection"
                );
            })
            .unwrap();
        assert_eq!(next_input(&mut daemon), b"echo hi".to_vec());
    }

    #[gpui::test]
    fn ctrl_c_copy_consumes_the_editor_selection_at_the_prompt(cx: &mut TestAppContext) {
        let (window, mut daemon) = harness(cx);

        DaemonMsg::Prompt {
            active: true,
            at_prompt: true,
            last_exit: Some(0),
        }
        .encode(&mut daemon)
        .unwrap();
        for _ in 0..400 {
            cx.run_until_parked();
            let active = window.update(cx, |view, _, _| view.input_active()).unwrap();
            if active {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        window
            .update(cx, |view, window, cx| {
                assert!(view.input_active(), "the inline editor must be active");
                view.cmd.insert_str("echo hi");
                view.cmd.select_all();

                let consumed = view.handle_cmd_shortcut(&key("ctrl-c"), window, cx);
                assert!(matches!(consumed, CmdKey::Consumed));
                assert!(
                    view.cmd.selection().is_none(),
                    "the Ctrl+C copy must consume the editor selection"
                );

                let fell_through = view.handle_cmd_shortcut(&key("ctrl-c"), window, cx);
                assert!(matches!(fell_through, CmdKey::FallThrough));
            })
            .unwrap();
        let text = cx.update(|cx| cx.read_from_clipboard().and_then(|item| item.text()));
        assert_eq!(text.as_deref(), Some("echo hi"));
    }

    #[gpui::test]
    fn hidden_cursor_at_prompt_anchors_the_editor_at_the_real_cell_not_top_left(
        cx: &mut TestAppContext,
    ) {
        use alacritty_terminal::vte::ansi::CursorShape;

        let (window, mut daemon) = harness(cx);

        DaemonMsg::Prompt {
            active: true,
            at_prompt: true,
            last_exit: Some(0),
        }
        .encode(&mut daemon)
        .unwrap();
        DaemonMsg::Output(b"\x1b[4;11H\x1b[?25l".to_vec())
            .encode(&mut daemon)
            .unwrap();

        let mut state = (false, false, None);
        for _ in 0..400 {
            cx.run_until_parked();
            state = window
                .update(cx, |view, _, _| {
                    let hidden = matches!(
                        view.terminal.term.lock().renderable_content().cursor.shape,
                        CursorShape::Hidden
                    );
                    (view.input_active(), hidden, view.cursor_cell())
                })
                .unwrap();
            if state == (true, true, Some((3, 10))) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        let (active, hidden, cell) = state;
        assert!(
            active,
            "shell at its prompt must make the inline editor active"
        );
        assert!(
            hidden,
            "the TUI's `?25l` must leave the cursor shape Hidden"
        );
        assert_eq!(
            cell,
            Some((3, 10)),
            "a Hidden shape must not collapse the editor anchor to the top-left corner"
        );
    }

    /// #844: a TUI that resets DECTCEM and draws its own reverse-video caret
    /// gets no terminal caret painted over it — focused, unfocused, and after
    /// a re-attach replays its screen — and `?25h` brings the caret back.
    ///
    /// The stream is the reporter's shape: an alternate screen and 69 `?25l`
    /// interleaved with 75 `?25h`, the last one a hide. What is checked is the
    /// snapshot a real paint left behind, through the same `painted_cursor`
    /// the element paints from.
    #[gpui::test]
    fn dectcem_reset_paints_no_terminal_caret_over_the_tuis_own(cx: &mut TestAppContext) {
        use crate::core::config::CursorStyle;

        // An Ink-style frame: our own caret as one reverse-video cell at
        // row 5 column 13, and the real cursor parked on it.
        const FRAME: &[u8] = b"\x1b[5;1H\x1b[2K> type here \x1b[7m \x1b[27m\x1b[5;13H";
        let mut stream = b"\x1b[?1049h".to_vec();
        stream.extend(std::iter::repeat_n(&b"\x1b[?25h"[..], 7).flatten());
        for _ in 0..68 {
            stream.extend_from_slice(b"\x1b[?25l");
            stream.extend_from_slice(FRAME);
            stream.extend_from_slice(b"\x1b[?25h");
        }
        stream.extend_from_slice(b"\x1b[?25l");
        stream.extend_from_slice(FRAME);
        assert_eq!(stream.windows(6).filter(|w| w == b"\x1b[?25l").count(), 69);
        assert_eq!(stream.windows(6).filter(|w| w == b"\x1b[?25h").count(), 75);

        type Painted = Option<(usize, usize, CursorStyle)>;
        // Paints frames until the one the pane settles on matches `want`, and
        // returns the last painted caret either way.
        let paint_until = |window: &gpui::WindowHandle<TerminalView>,
                           cx: &mut TestAppContext,
                           focused: bool,
                           want: &dyn Fn(Painted) -> bool| {
            let mut painted = None;
            for _ in 0..400 {
                window
                    .update(cx, |view, window, cx| {
                        if focused {
                            window.activate_window();
                            view.focus_handle.focus(window, cx);
                        } else {
                            window.blur();
                        }
                        cx.notify();
                    })
                    .unwrap();
                let mut vcx = gpui::VisualTestContext::from_window((*window).into(), cx);
                vcx.update(|window, _| window.refresh());
                vcx.run_until_parked();
                let (text, snap) = window
                    .update(cx, |view, window, _| {
                        assert_eq!(view.focus_handle.is_focused(window), focused);
                        use alacritty_terminal::grid::Dimensions as _;
                        use alacritty_terminal::index::{Column, Line};
                        let term = view.terminal.term.lock();
                        let row = &term.grid()[Line(4)];
                        let text = (0..term.grid().columns())
                            .map(|col| row[Column(col)].c)
                            .collect::<String>();
                        (text, view.grid_snap.as_ref().map(|s| s.painted_cursor()))
                    })
                    .unwrap();
                if text.starts_with("> type here")
                    && let Some(p) = snap
                {
                    painted = p;
                    if want(p) {
                        break;
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            painted
        };

        let (window, mut daemon) = harness(cx);
        DaemonMsg::Output(stream.clone())
            .encode(&mut daemon)
            .unwrap();
        let focused = paint_until(&window, cx, true, &|p| p.is_none());
        assert_eq!(
            focused, None,
            "a focused pane painted its caret over a TUI that reset DECTCEM"
        );
        let unfocused = paint_until(&window, cx, false, &|p| p.is_none());
        assert_eq!(
            unfocused, None,
            "an unfocused pane painted its hollow caret over a TUI that reset DECTCEM"
        );

        DaemonMsg::Output(b"\x1b[?25h".to_vec())
            .encode(&mut daemon)
            .unwrap();
        let shown = paint_until(&window, cx, true, &|p| p.is_some());
        assert_eq!(
            shown.map(|(row, col, _)| (row, col)),
            Some((4, 12)),
            "`?25h` must bring the caret back where the program parked it"
        );

        // Switching back to the tab: a brand new view replays the screen the
        // daemon kept, then the prompt state, which says a program is running.
        let (window, mut daemon) = harness(cx);
        DaemonMsg::Snapshot(stream).encode(&mut daemon).unwrap();
        DaemonMsg::Prompt {
            active: true,
            at_prompt: false,
            last_exit: None,
        }
        .encode(&mut daemon)
        .unwrap();
        let replayed = paint_until(&window, cx, true, &|p| p.is_none());
        assert_eq!(
            replayed, None,
            "a re-attached pane painted its caret over a TUI that reset DECTCEM"
        );
    }

    #[gpui::test]
    fn child_exit_emits_the_close_event_but_disconnect_does_not(cx: &mut TestAppContext) {
        use std::cell::Cell;
        use std::rc::Rc;

        let subscribe = |window: &gpui::WindowHandle<TerminalView>, cx: &mut TestAppContext| {
            let got = Rc::new(Cell::new(false));
            let seen = got.clone();
            window
                .update(cx, |_, _, cx| {
                    let this = cx.entity();
                    cx.subscribe(&this, move |_, _, _: &ChildExited, _| seen.set(true))
                        .detach();
                })
                .unwrap();
            got
        };
        let wait_exited = |window: &gpui::WindowHandle<TerminalView>, cx: &mut TestAppContext| {
            for _ in 0..400 {
                cx.run_until_parked();
                let exited = window
                    .update(cx, |view, _, _| view.terminal.exited)
                    .unwrap();
                if exited {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            panic!("the view never noticed the exit");
        };

        let (window, mut daemon) = harness(cx);
        let got = subscribe(&window, cx);
        DaemonMsg::Exited { code: Some(0) }
            .encode(&mut daemon)
            .unwrap();
        wait_exited(&window, cx);
        assert!(got.get(), "a genuine child exit must emit ChildExited");

        let (window, daemon) = harness(cx);
        let got = subscribe(&window, cx);
        drop(daemon);
        wait_exited(&window, cx);
        assert!(!got.get(), "a daemon disconnect must not emit ChildExited");
    }

    #[gpui::test]
    fn ssh_drop_mid_tui_recovers_at_the_next_prompt(cx: &mut TestAppContext) {
        use alacritty_terminal::vte::ansi::CursorShape;

        let (window, mut daemon) = harness(cx);

        DaemonMsg::Output(b"\x1b[?1049h\x1b[?25l".to_vec())
            .encode(&mut daemon)
            .unwrap();
        DaemonMsg::Prompt {
            active: true,
            at_prompt: true,
            last_exit: Some(255),
        }
        .encode(&mut daemon)
        .unwrap();

        let mut state = (false, true, true);
        for _ in 0..400 {
            cx.run_until_parked();
            state = window
                .update(cx, |view, _, _| {
                    let hidden = matches!(
                        view.terminal.term.lock().renderable_content().cursor.shape,
                        CursorShape::Hidden
                    );
                    (view.at_shell_prompt(), view.on_alt_screen(), hidden)
                })
                .unwrap();
            if state == (true, false, false) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        let (at_prompt, on_alt, hidden) = state;
        assert!(at_prompt, "the host shell is back at its prompt");
        assert!(
            !on_alt,
            "the prompt report must pull the grid off the stranded alt screen"
        );
        assert!(
            !hidden,
            "the prompt report must re-show the DECTCEM-hidden cursor"
        );

        window
            .update(cx, |view, _, _| {
                assert!(
                    view.input_active(),
                    "off the alt screen and at the prompt, the editor is live"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn generator_results_merge_into_the_open_menu(cx: &mut TestAppContext) {
        use crate::terminal::generator::Parsed;

        let (window, _daemon) = harness(cx);
        window
            .update(cx, |view, _, cx| {
                view.cmd.set_with_cursor("git checkout ma", 15);
                let session = CompletionSession::new(13, String::new(), Vec::new(), 1);
                let generation = view.open_completion(session);

                let results = vec![
                    Parsed {
                        text: "main".into(),
                        description: Some("branch".into()),
                    },
                    Parsed {
                        text: "mainline".into(),
                        description: Some("branch".into()),
                    },
                    Parsed {
                        text: "feature".into(),
                        description: None,
                    },
                ];
                view.completion_merge(generation, results, cx);

                let s = view.completion.as_ref().expect("menu still open");
                let shown: Vec<&str> = s.filtered.iter().map(|&i| s.all[i].text.as_str()).collect();
                assert_eq!(shown, vec!["main", "mainline"]);
                assert_eq!(s.selected().unwrap().text, "main");
            })
            .unwrap();
    }

    #[gpui::test]
    fn generator_result_for_a_closed_menu_is_dropped(cx: &mut TestAppContext) {
        use crate::terminal::generator::Parsed;

        let (window, _daemon) = harness(cx);
        window
            .update(cx, |view, _, cx| {
                view.cmd.set_with_cursor("git checkout ", 13);
                let session = CompletionSession::new(13, String::new(), Vec::new(), 1);
                let stale = view.open_completion(session);
                view.close_completion();

                view.completion_merge(
                    stale,
                    vec![Parsed {
                        text: "main".into(),
                        description: None,
                    }],
                    cx,
                );
                assert!(
                    view.completion.is_none(),
                    "a result for a closed session never reopens the menu"
                );

                let fresh =
                    view.open_completion(CompletionSession::new(13, String::new(), Vec::new(), 1));
                assert_ne!(stale, fresh);
                view.completion_merge(
                    stale,
                    vec![Parsed {
                        text: "main".into(),
                        description: None,
                    }],
                    cx,
                );
                let s = view.completion.as_ref().unwrap();
                assert!(
                    s.all.is_empty(),
                    "the stale result stayed out of the new menu"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn a_remote_workspace_pane_reports_its_cwd_as_remote(cx: &mut TestAppContext) {
        use std::io::Write as _;
        let (window, mut daemon) = harness(cx);
        DaemonMsg::Cwd(std::path::PathBuf::from("/home/me/proj"))
            .encode(&mut daemon)
            .unwrap();
        daemon.flush().unwrap();
        for _ in 0..200 {
            let seen = window
                .update(cx, |view, _, _| view.cwd().is_some())
                .unwrap();
            if seen {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        window
            .update(cx, |view, _, cx| {
                assert_eq!(
                    view.local_cwd(),
                    Some(std::path::PathBuf::from("/home/me/proj"))
                );
                assert_eq!(view.remote_ssh_cwd(), None);

                bind_to_a_disconnected_remote_workspace(view, cx);

                assert!(
                    view.remote_context().is_none(),
                    "the far daemon reports a plain local pane — if this ever \
                     stops holding, the binding below is no longer the only signal"
                );
                assert_eq!(
                    view.local_cwd(),
                    None,
                    "a routed pane's cwd is not a path on this machine"
                );
                assert_eq!(
                    view.remote_ssh_cwd(),
                    Some("/home/me/proj".to_string()),
                    "Tab must ask the workspace's connection about it"
                );
            })
            .unwrap();
    }

    /// #541: the history menu floats over live grid cells, and a `div` that
    /// carries no handler of its own inserts no hitbox — so the press went
    /// straight through to the grid behind the menu, which cleared the
    /// selection, dragged out a new one, or (with the link modifier held)
    /// opened whatever link the menu was covering.
    ///
    /// The second half is the other side of the pair `src/ui/app.rs` keeps for
    /// the resize handle: with the menu gone the very same press must still
    /// reach the grid, or this would pass on a pane that never sees a mouse.
    #[gpui::test]
    fn a_press_on_the_history_menu_never_reaches_the_grid(cx: &mut TestAppContext) {
        use gpui::{MouseMoveEvent, PlatformInput};

        crate::core::config::pin_test_config_dir();
        let (window, mut daemon) = harness(cx);
        prompt_ready(&window, cx, &mut daemon);
        wait_for_input_active(&window, cx);

        window
            .update(cx, |view, window, cx| {
                window.activate_window();
                view.focus_handle.focus(window, cx);
                view.history = vec!["echo one".to_string(), "echo two".to_string()];
                view.history_frecency = vec![1.0, 1.0];
                view.start_reverse_search();
                cx.notify();
            })
            .unwrap();

        let mut vcx = gpui::VisualTestContext::from_window(window.into(), cx);
        vcx.update(|window, _| window.refresh());
        vcx.run_until_parked();

        // The menu is laid out one row under the cursor, plus the gap
        // `render_reverse_search_menu` leaves; this lands in the middle of its
        // first row, where a candidate is drawn.
        let lh = window.update(cx, |view, _, _| view.line_height).unwrap();
        let at = point(
            px(GRID_PAD_X) + px(10.),
            px(GRID_PAD_Y) + lh * 2.0 + px(10.),
        );

        let press = |vcx: &mut gpui::VisualTestContext| {
            vcx.update(|window, cx| {
                window.dispatch_event(
                    PlatformInput::MouseMove(MouseMoveEvent {
                        position: at,
                        pressed_button: None,
                        modifiers: Modifiers::none(),
                    }),
                    cx,
                );
                window.dispatch_event(
                    PlatformInput::MouseDown(MouseDownEvent {
                        button: MouseButton::Left,
                        position: at,
                        modifiers: Modifiers::none(),
                        click_count: 1,
                        first_mouse: false,
                    }),
                    cx,
                );
            });
            vcx.run_until_parked();
        };

        press(&mut vcx);
        window
            .update(cx, |view, _, _| {
                assert!(
                    view.reverse_search.is_some(),
                    "the press must not have closed the menu either"
                );
                assert!(
                    !view.selecting,
                    "the menu swallowed the press, so no selection started under it"
                );
            })
            .unwrap();

        window
            .update(cx, |view, _, cx| {
                view.reverse_search = None;
                cx.notify();
            })
            .unwrap();
        vcx.update(|window, _| window.refresh());
        vcx.run_until_parked();

        press(&mut vcx);
        window
            .update(cx, |view, _, _| {
                assert!(
                    view.selecting,
                    "with no menu over it the same press is the grid's to take"
                );
            })
            .unwrap();
    }

    /// Quick launch counts an agent each time one starts. Reattaching to a pane
    /// whose agent was already running — every agent tab after an app restart
    /// — is not a start, and counting it bumped every agent once per launch of
    /// the app. Once that pane's agent exits, the next one is a start again.
    #[gpui::test]
    fn only_an_agent_that_starts_under_this_view_counts_as_detected(cx: &mut TestAppContext) {
        use crate::core::cli_agent::CLIAgent;

        crate::core::config::pin_test_config_dir();
        let (window, _root_daemon) = harness(cx);
        let detected = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let pane = |reattached: bool, cx: &mut TestAppContext| {
            let (pane, daemon) = window
                .update(cx, |_, window, cx| {
                    if reattached {
                        super::quiet_reattached_test_pane(2, window, cx)
                    } else {
                        super::quiet_test_pane(3, window, cx)
                    }
                })
                .unwrap();
            let seen = detected.clone();
            cx.update(|cx| {
                cx.subscribe(&pane, move |_, ev: &AgentDetected, _| {
                    seen.borrow_mut().push(ev.0)
                })
                .detach()
            });
            (pane, daemon)
        };
        let report = |agent: Option<CLIAgent>,
                      at_prompt: bool,
                      pane: &Entity<TerminalView>,
                      daemon: &mut Stream,
                      cx: &mut TestAppContext| {
            DaemonMsg::Agent(agent).encode(daemon).unwrap();
            for _ in 0..200 {
                if pane.read_with(cx, |p, _| p.terminal.foreground_agent()) == agent {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            pane.update(cx, |p, cx| p.poll_agent_detection(at_prompt, cx));
            cx.run_until_parked();
        };

        let (restored, mut restored_daemon) = pane(true, cx);
        report(
            Some(CLIAgent::Claude),
            false,
            &restored,
            &mut restored_daemon,
            cx,
        );
        report(
            Some(CLIAgent::Claude),
            false,
            &restored,
            &mut restored_daemon,
            cx,
        );
        assert_eq!(
            *detected.borrow(),
            vec![],
            "already running when reattached"
        );
        report(None, true, &restored, &mut restored_daemon, cx);
        report(
            Some(CLIAgent::Codex),
            false,
            &restored,
            &mut restored_daemon,
            cx,
        );
        assert_eq!(
            *detected.borrow(),
            vec![CLIAgent::Codex],
            "started after the reattach"
        );

        let (fresh, mut fresh_daemon) = pane(false, cx);
        report(Some(CLIAgent::Claude), false, &fresh, &mut fresh_daemon, cx);
        report(Some(CLIAgent::Claude), false, &fresh, &mut fresh_daemon, cx);
        assert_eq!(
            *detected.borrow(),
            vec![CLIAgent::Codex, CLIAgent::Claude],
            "a spawned pane counts its first agent, once"
        );
    }

    /// #958: `prompt_cursor_style` shapes the shell's own caret at a prompt,
    /// leaves the running program's cursor alone, and steps aside for a vi-mode
    /// prompt, whose insert/normal shapes are the shell's to set.
    #[gpui::test]
    fn prompt_cursor_style_shapes_only_the_prompt(cx: &mut TestAppContext) {
        use crate::core::config::{CursorStyle, PromptCursorStyle};

        let (window, mut daemon) = harness(cx);
        let shape = |cx: &mut TestAppContext| {
            cx.update(|cx| {
                let view = window.entity(cx).unwrap();
                TerminalElement::new(view).prompt_cursor_shape(cx)
            })
        };
        let wait_for = |cx: &mut TestAppContext, want: &dyn Fn(&TerminalView) -> bool| {
            for _ in 0..200 {
                cx.run_until_parked();
                if window.update(cx, |view, _, _| want(view)).unwrap() {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            panic!("the pane never reached the expected prompt state");
        };
        cx.update(|cx| cx.global_mut::<Config>().prompt_cursor_style = PromptCursorStyle::Bar);

        assert_eq!(
            shape(cx),
            None,
            "no prompt reported yet: a program owns the cursor"
        );

        DaemonMsg::Prompt {
            active: true,
            at_prompt: true,
            last_exit: None,
        }
        .encode(&mut daemon)
        .unwrap();
        wait_for(cx, &|view| view.terminal.at_prompt());
        assert_eq!(shape(cx), Some(CursorStyle::Bar));

        cx.update(|cx| cx.global_mut::<Config>().prompt_cursor_style = PromptCursorStyle::Follow);
        assert_eq!(shape(cx), None, "follow leaves the prompt on cursor_style");
        cx.update(|cx| cx.global_mut::<Config>().prompt_cursor_style = PromptCursorStyle::Bar);

        DaemonMsg::Output(b"\x1b]133;V;1\x07\x1b]133;B\x07".to_vec())
            .encode(&mut daemon)
            .unwrap();
        wait_for(cx, &|view| view.terminal.shell_vi_mode());
        assert_eq!(
            shape(cx),
            None,
            "a vi-mode prompt keeps the shell's own shapes"
        );

        DaemonMsg::Prompt {
            active: true,
            at_prompt: false,
            last_exit: None,
        }
        .encode(&mut daemon)
        .unwrap();
        wait_for(cx, &|view| !view.terminal.at_prompt());
        assert_eq!(shape(cx), None, "a running command gets cursor_style back");
    }

    /// Seeds a pane's history for the ghost tests: `(command, dirs, exit)`,
    /// oldest first, with `cwd` as the directory the pane is in.
    fn seed_ghost_history(
        view: &mut TerminalView,
        entries: &[(&str, &[&str], Option<i32>)],
        cwd: Option<&str>,
    ) {
        view.history = entries.iter().map(|(cmd, _, _)| cmd.to_string()).collect();
        view.history_cwds.clear();
        view.history_meta.clear();
        for (cmd, dirs, exit) in entries {
            view.history_cwds.insert(
                cmd.to_string(),
                dirs.iter().map(|d| d.to_string()).collect(),
            );
            view.history_meta.insert(
                cmd.to_string(),
                crate::terminal::history::EntryMeta {
                    ts: None,
                    exit: *exit,
                },
            );
        }
        view.rerank_history(cwd.map(std::path::Path::new));
    }

    #[gpui::test]
    fn ghost_suggests_the_command_just_run_over_a_frequent_one(cx: &mut TestAppContext) {
        let (window, _daemon) = harness(cx);
        window
            .update(cx, |view, _, _| {
                seed_ghost_history(
                    view,
                    &[
                        ("git checkout main", &["/work/proj"], Some(0)),
                        ("git commit -m x", &["/work/proj"], Some(0)),
                    ],
                    Some("/work/proj"),
                );
                view.history_counts
                    .insert("git checkout main".to_string(), 20);
                view.rerank_history(Some(std::path::Path::new("/work/proj")));
                view.cmd.set("git c");
                assert_eq!(
                    view.ghost_suggestion().as_deref(),
                    Some("git commit -m x"),
                    "recency decides the ghost, however often the older one ran"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn ghost_prefers_this_directory_then_falls_back_to_anywhere(cx: &mut TestAppContext) {
        let (window, _daemon) = harness(cx);
        window
            .update(cx, |view, _, _| {
                seed_ghost_history(
                    view,
                    &[
                        ("cargo build", &["/work/proj"], None),
                        ("cargo test --all", &["/elsewhere"], None),
                        ("npm run dev", &["/elsewhere"], None),
                    ],
                    Some("/work/proj"),
                );
                view.cmd.set("cargo ");
                assert_eq!(
                    view.ghost_suggestion().as_deref(),
                    Some("cargo build"),
                    "an older match run here beats a newer one run elsewhere"
                );
                view.cmd.set("npm ");
                assert_eq!(
                    view.ghost_suggestion().as_deref(),
                    Some("npm run dev"),
                    "with nothing run here, the newest match anywhere is offered"
                );
                view.cmd.set("python ");
                assert_eq!(view.ghost_suggestion(), None);
            })
            .unwrap();
    }

    #[gpui::test]
    fn ghost_skips_commands_that_failed(cx: &mut TestAppContext) {
        let (window, _daemon) = harness(cx);
        window
            .update(cx, |view, _, _| {
                seed_ghost_history(
                    view,
                    &[
                        ("make test", &["/work/proj"], Some(0)),
                        ("make tset", &["/work/proj"], Some(2)),
                        ("make lint", &["/work/proj"], Some(1)),
                    ],
                    Some("/work/proj"),
                );
                view.cmd.set("make t");
                assert_eq!(
                    view.ghost_suggestion().as_deref(),
                    Some("make test"),
                    "the newer typo exited 2, so the older success is offered"
                );
                view.cmd.set("make l");
                assert_eq!(
                    view.ghost_suggestion(),
                    None,
                    "a command whose only run failed is never offered"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn ghost_names_what_up_arrow_recalls(cx: &mut TestAppContext) {
        let (window, _daemon) = harness(cx);
        window
            .update(cx, |view, _, cx| {
                seed_ghost_history(
                    view,
                    &[
                        ("git status", &[], None),
                        ("git log --oneline", &[], None),
                        ("ls", &[], None),
                        ("git push", &[], None),
                        ("echo hi", &[], None),
                    ],
                    None,
                );
                view.history_counts.insert("git status".to_string(), 50);
                view.rerank_history(None);
                for typed in ["git", "git l", "e", "l"] {
                    view.history_nav = None;
                    view.cmd.set(typed);
                    let ghost = view.ghost_suggestion();
                    view.handle_editor_key(&key("up"), cx);
                    assert_eq!(
                        ghost.as_deref(),
                        Some(view.cmd.text().as_str()),
                        "ghost and ↑ disagree on {typed:?}"
                    );
                }
            })
            .unwrap();
    }

    #[gpui::test]
    fn submitting_a_command_again_moves_it_to_the_newest_entry(cx: &mut TestAppContext) {
        crate::core::config::pin_test_config_dir();
        let (window, mut daemon) = harness(cx);
        prompt_ready(&window, cx, &mut daemon);

        window
            .update(cx, |view, _, cx| {
                view.history = ["git status", "ls", "make"]
                    .into_iter()
                    .map(String::from)
                    .collect();
                view.cmd.set("git status");
                view.submit_command(cx);
                assert_eq!(
                    view.history,
                    ["ls", "make", "git status"],
                    "one entry per command, at its latest run, as a reload leaves it"
                );

                view.cmd.set("");
                view.handle_editor_key(&key("up"), cx);
                assert_eq!(view.cmd.text(), "git status");
                view.handle_editor_key(&key("up"), cx);
                assert_eq!(view.cmd.text(), "make", "↑ never lands on a command twice");
            })
            .unwrap();
    }
}

/// The window between the shell reporting a prompt and its line editor
/// actually reading, which is where a fast typist's line goes missing (#433).
///
/// These drive a real `TerminalView` over a pane link on every platform, so
/// they are not gated to unix the way `gpui_tests` is.
#[cfg(test)]
mod prompt_handover_tests {
    use super::*;
    use crate::daemon::protocol::{ClientMsg, DaemonMsg};
    use crate::daemon::transport::Stream;
    use gpui::TestAppContext;

    fn harness(cx: &mut TestAppContext) -> (gpui::WindowHandle<TerminalView>, Stream) {
        crate::core::config::pin_test_config_dir();
        cx.executor().allow_parking();
        let (client_side, daemon_side) = test_stream_pair();
        cx.update(|cx| {
            gpui_component::init(cx);
            cx.set_global(Config::default());
        });
        let window = cx.add_window(|window, cx| {
            let terminal = RemoteTerminal::from_stream(client_side, TermSize::new(80, 24))
                .expect("link-backed terminal");
            TerminalView::with_terminal(terminal, 1, window, cx)
        });
        (window, daemon_side)
    }

    /// Everything the pane has written to the PTY, in order.
    fn drain(daemon: &mut Stream) -> Vec<u8> {
        daemon
            .set_read_timeout(Some(std::time::Duration::from_millis(150)))
            .unwrap();
        let mut out = Vec::new();
        loop {
            match ClientMsg::read(daemon) {
                Ok(ClientMsg::Input(bytes)) => out.extend_from_slice(&bytes),
                Ok(_) => continue,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    break;
                }
                Err(e) => panic!("pane link failed: {e}"),
            }
        }
        out
    }

    fn settle(
        cx: &mut TestAppContext,
        window: &gpui::WindowHandle<TerminalView>,
        what: &str,
        f: impl Fn(&TerminalView) -> bool,
    ) {
        for _ in 0..300 {
            cx.run_until_parked();
            if window.update(cx, |view, _, _| f(view)).unwrap() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        panic!("never settled: {what}");
    }

    /// Bytes from the pane's pty, the way the daemon forwards them.
    fn output(daemon: &mut Stream, bytes: &[u8]) {
        DaemonMsg::Output(bytes.to_vec()).encode(daemon).unwrap();
    }

    /// Waits for the tab's reading of what the pane calls itself to become
    /// `expect`, running out the wait a new title is held for on each pass.
    fn titled(
        cx: &mut TestAppContext,
        window: &gpui::WindowHandle<TerminalView>,
        expect: Option<&str>,
    ) {
        for _ in 0..300 {
            cx.run_until_parked();
            cx.executor().advance_clock(TITLE_SETTLE * 2);
            cx.run_until_parked();
            let showing = window
                .update(cx, |view, _, _| view.stated_title().map(str::to_string))
                .unwrap();
            if showing.as_deref() == expect {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        panic!("the tab never came to read {expect:?}");
    }

    /// #889: a tab went on reading the name Claude Code had left on it long
    /// after Claude exited and the pane was back at its own prompt in a real
    /// directory. An OSC 0/2 had no end — only another OSC 0/2 replaced it —
    /// so the last title any program wrote in a pane outlived it forever.
    #[gpui::test]
    fn a_title_a_command_set_is_retired_when_that_command_finishes(cx: &mut TestAppContext) {
        let (window, mut daemon) = harness(cx);
        output(&mut daemon, b"\x1b]133;A\x07\x1b]133;B\x07");
        output(
            &mut daemon,
            b"\x1b]133;C;claude\x07\x1b]2;\xe2\x9c\xb3 fixing the switcher\x1b\\",
        );
        titled(cx, &window, Some("✳ fixing the switcher"));

        // Claude exits and the shell reports the command finished. Nothing
        // titles the pane after it, so the tab has to fall back down the
        // label ladder — `stated_title` saying nothing is how it does that.
        output(&mut daemon, b"\x1b]133;D;0\x07");
        titled(cx, &window, None);
    }

    /// The two cases a title is *supposed* to outlive: a program that is still
    /// running, and a shell that titles its own prompt (which it does between
    /// the `D` and the `A`, so it is the last word rather than a thing undone).
    #[gpui::test]
    fn a_running_program_and_a_shells_own_prompt_title_both_keep_theirs(cx: &mut TestAppContext) {
        let (window, mut daemon) = harness(cx);
        output(
            &mut daemon,
            b"\x1b]133;C;vim\x07\x1b]2;vim \xe2\x80\x94 main.rs\x1b\\",
        );
        titled(cx, &window, Some("vim — main.rs"));

        output(
            &mut daemon,
            b"\x1b]133;D;0\x07\x1b]0;me@box:~/dev\x07\x1b]133;A\x07\x1b]133;B\x07",
        );
        titled(cx, &window, Some("me@box:~/dev"));
        settle(cx, &window, "the prompt is reading", |view| {
            view.terminal.zle_reading()
        });

        // And that prompt title is nobody's command to retire. Both marks are
        // chased by an edge the pane reports, so the assertion below cannot
        // pass on bytes that have not landed yet.
        output(&mut daemon, b"\x1b]133;C;ls\x07");
        settle(cx, &window, "a command takes the pane", |view| {
            !view.terminal.zle_reading()
        });
        output(&mut daemon, b"\x1b]133;D;0\x07\x1b]133;B\x07");
        settle(cx, &window, "the prompt comes back", |view| {
            view.terminal.zle_reading()
        });
        titled(cx, &window, Some("me@box:~/dev"));
    }

    /// #889 on a reattached window: a long session outran the daemon's replay
    /// ring, so the replay carries the program's title but not the `C` that
    /// started it. The replayed prompt state says a command owns the pane,
    /// and that is enough to know the title is the command's to lose at `D`.
    #[gpui::test]
    fn a_reattached_window_retires_a_title_whose_c_rolled_out_of_the_replay(
        cx: &mut TestAppContext,
    ) {
        crate::core::config::pin_test_config_dir();
        cx.executor().allow_parking();
        let (client_side, mut daemon) = test_stream_pair();
        cx.update(|cx| {
            gpui_component::init(cx);
            cx.set_global(Config::default());
        });
        let window = cx.add_window(|window, cx| {
            let terminal =
                RemoteTerminal::from_stream_reattached(client_side, TermSize::new(80, 24))
                    .expect("reattached link-backed terminal");
            TerminalView::with_terminal(terminal, 1, window, cx)
        });

        DaemonMsg::Snapshot(b"\x1b]2;\xe2\x9c\xb3 fixing the switcher\x1b\\redraw".to_vec())
            .encode(&mut daemon)
            .unwrap();
        DaemonMsg::Prompt {
            active: true,
            at_prompt: false,
            last_exit: None,
        }
        .encode(&mut daemon)
        .unwrap();
        titled(cx, &window, Some("✳ fixing the switcher"));

        output(&mut daemon, b"\x1b]133;D;0\x07");
        titled(cx, &window, None);
    }

    /// Printable text arrives the way the platform delivers it — through the
    /// text-input path, which is what the gap hold and the typeahead record see.
    fn type_text(window: &gpui::WindowHandle<TerminalView>, cx: &mut TestAppContext, text: &str) {
        for ch in text.chars() {
            window
                .update(cx, |view, _, cx| view.commit_text(&ch.to_string(), cx))
                .unwrap();
        }
    }

    fn press(window: &gpui::WindowHandle<TerminalView>, cx: &mut TestAppContext, key: &str) {
        window
            .update(cx, |view, window, cx| {
                view.on_key_down(
                    &KeyDownEvent {
                        keystroke: gpui::Keystroke::parse(key).unwrap(),
                        is_held: false,
                        prefer_character_input: false,
                    },
                    window,
                    cx,
                );
            })
            .unwrap();
    }

    fn prompt(daemon: &mut Stream, at_prompt: bool) {
        DaemonMsg::Prompt {
            active: true,
            at_prompt,
            last_exit: None,
        }
        .encode(daemon)
        .unwrap();
    }

    /// Types `text` into the gap of a running command and lets the hold window
    /// expire, so the bytes go to the PTY and are recorded for replay. Then
    /// puts the pane back at a prompt the way the `D` mark does — before the
    /// prompt is drawn, so the shell's line editor is not reading yet.
    fn typed_into_the_gap_then_handed_back(
        cx: &mut TestAppContext,
        window: &gpui::WindowHandle<TerminalView>,
        daemon: &mut Stream,
        text: &str,
    ) {
        prompt(daemon, true);
        DaemonMsg::Output(b"\x1b]133;B\x07".to_vec())
            .encode(daemon)
            .unwrap();
        settle(cx, window, "the editor takes the first prompt", |view| {
            view.input_active() && view.terminal.zle_reading()
        });

        prompt(daemon, false);
        DaemonMsg::Output(b"\x1b]133;C\x07".to_vec())
            .encode(daemon)
            .unwrap();
        settle(cx, window, "a command takes the pane", |view| {
            !view.input_active()
        });

        type_text(window, cx, text);
        cx.executor().advance_clock(HOLD_WINDOW * 2);
        cx.run_until_parked();
        assert_eq!(
            drain(daemon),
            text.as_bytes(),
            "the hold window gives up and dumps what it held"
        );

        prompt(daemon, true);
        settle(cx, window, "the editor takes the prompt back", |view| {
            view.input_active()
        });
        assert!(
            !window
                .update(cx, |view, _, _| view.terminal.zle_reading())
                .unwrap(),
            "this is the D-to-B window: the shell is not reading its line yet"
        );
    }

    #[gpui::test]
    fn a_line_typed_into_the_gap_survives_a_prompt_that_is_not_reading_yet(
        cx: &mut TestAppContext,
    ) {
        let (window, mut daemon) = harness(cx);
        typed_into_the_gap_then_handed_back(cx, &window, &mut daemon, "echo hi");

        press(&window, cx, "enter");
        cx.run_until_parked();
        assert_eq!(
            drain(&mut daemon),
            b"\x15echo hi\r".to_vec(),
            "the line the shell is holding must be erased and submitted whole, \
             not erased and replaced by an empty command"
        );
    }

    #[gpui::test]
    fn a_prompt_handover_keeps_the_held_text_in_front_of_what_follows_it(cx: &mut TestAppContext) {
        let (window, mut daemon) = harness(cx);
        typed_into_the_gap_then_handed_back(cx, &window, &mut daemon, "echo");

        // Typing carries straight on into the editor that just took the prompt.
        type_text(&window, cx, " hi");
        cx.run_until_parked();
        assert_eq!(
            drain(&mut daemon),
            Vec::<u8>::new(),
            "the editor owns these keys, so none of them reach the PTY"
        );

        press(&window, cx, "enter");
        cx.run_until_parked();
        assert_eq!(
            drain(&mut daemon),
            b"\x15echo hi\r".to_vec(),
            "what the shell was holding leads the line, not the tail alone"
        );
    }

    /// The editor takes the held line over the moment it is touched, before it
    /// edits anything — and takes it over without putting the wipe on the wire,
    /// which is still the shell's line editor's to receive when it starts
    /// reading.
    #[gpui::test]
    fn the_editor_takes_the_held_line_over_before_it_edits_it(cx: &mut TestAppContext) {
        let (window, mut daemon) = harness(cx);
        typed_into_the_gap_then_handed_back(cx, &window, &mut daemon, "echo");

        // `home` moves the caret and nothing else: any editor key is enough.
        press(&window, cx, "home");
        cx.run_until_parked();
        window
            .update(cx, |view, _, _| {
                assert_eq!(
                    view.cmd.text(),
                    "echo",
                    "the line the shell is sitting on is the editor's line now"
                );
            })
            .unwrap();
        assert_eq!(
            drain(&mut daemon),
            Vec::<u8>::new(),
            "taking the line over owes the wipe, it does not send it early"
        );

        press(&window, cx, "enter");
        cx.run_until_parked();
        assert_eq!(
            drain(&mut daemon),
            b"\x15echo\r".to_vec(),
            "the owed wipe is paid on submit, still in front of the line"
        );
    }

    /// The half of the window the seed alone does not cover: the editor is
    /// live, so the user can *replace* the line before submitting it. Recalling
    /// history and pressing Enter has to run the entry recalled — not that
    /// entry with the text the shell was holding glued to its front.
    #[gpui::test]
    fn recalling_history_in_the_gap_window_replaces_the_held_line(cx: &mut TestAppContext) {
        let (window, mut daemon) = harness(cx);
        typed_into_the_gap_then_handed_back(cx, &window, &mut daemon, "echo");
        window
            .update(cx, |view, _, _| {
                view.history.push("echo from history".to_string());
            })
            .unwrap();

        press(&window, cx, "up");
        cx.run_until_parked();
        window
            .update(cx, |view, _, _| {
                assert_eq!(
                    view.cmd.text(),
                    "echo from history",
                    "the recall searches on the whole line, held text included"
                );
            })
            .unwrap();

        press(&window, cx, "enter");
        cx.run_until_parked();
        assert_eq!(
            drain(&mut daemon),
            b"\x15echo from history\r".to_vec(),
            "the recalled entry runs on its own, with the held text replaced \
             rather than prefixed to it"
        );
    }

    /// A paste that landed in the gap is still a paste after the handover. The
    /// record replays it into the editor, and a line that arrives there looking
    /// typed is submitted raw through the shell's binding table (#660) — the
    /// hole `GapHold::pasted` closed for the hold's own route.
    #[gpui::test]
    fn a_paste_held_in_the_gap_is_still_a_paste_after_the_handover(cx: &mut TestAppContext) {
        let (window, mut daemon) = harness(cx);
        // Bracketed paste is what a live prompt advertises; without it there is
        // no framing to lose in the first place.
        DaemonMsg::Output(b"\x1b[?2004h".to_vec())
            .encode(&mut daemon)
            .unwrap();
        settle(cx, &window, "the shell turns bracketed paste on", |view| {
            view.terminal
                .term
                .lock()
                .mode()
                .contains(TermMode::BRACKETED_PASTE)
        });

        prompt(&mut daemon, true);
        DaemonMsg::Output(b"\x1b]133;B\x07".to_vec())
            .encode(&mut daemon)
            .unwrap();
        settle(cx, &window, "the editor takes the first prompt", |view| {
            view.input_active() && view.terminal.zle_reading()
        });
        prompt(&mut daemon, false);
        DaemonMsg::Output(b"\x1b]133;C\x07".to_vec())
            .encode(&mut daemon)
            .unwrap();
        settle(cx, &window, "a command takes the pane", |view| {
            !view.input_active()
        });

        window
            .update(cx, |view, _, cx| view.paste("echo hi".to_string(), cx))
            .unwrap();
        cx.executor().advance_clock(HOLD_WINDOW * 2);
        cx.run_until_parked();
        assert_eq!(
            drain(&mut daemon),
            b"\x1b[200~echo hi\x1b[201~".to_vec(),
            "the hold window gives up and dumps the paste as a paste"
        );

        prompt(&mut daemon, true);
        settle(cx, &window, "the editor takes the prompt back", |view| {
            view.input_active()
        });

        press(&window, cx, "enter");
        cx.run_until_parked();
        assert_eq!(
            drain(&mut daemon),
            b"\x15\x1b[200~echo hi\x1b[201~\r".to_vec(),
            "the replayed line keeps its framing instead of being typed at the \
             shell's binding table"
        );
    }

    /// The same for an emptied line: ⌃U clears what the editor is holding, and
    /// the shell's copy of it goes too instead of coming back at submit.
    #[gpui::test]
    fn clearing_the_line_in_the_gap_window_clears_the_held_text_too(cx: &mut TestAppContext) {
        let (window, mut daemon) = harness(cx);
        typed_into_the_gap_then_handed_back(cx, &window, &mut daemon, "echo");

        press(&window, cx, "ctrl-u");
        cx.run_until_parked();
        window
            .update(cx, |view, _, _| assert_eq!(view.cmd.text(), ""))
            .unwrap();

        press(&window, cx, "enter");
        cx.run_until_parked();
        assert_eq!(
            drain(&mut daemon),
            b"\x15\r".to_vec(),
            "an emptied line submits empty: the wipe is still owed, the seed is not"
        );
    }

    #[gpui::test]
    fn hover_reports_follow_the_foreground_agent_and_keep_drags_and_scroll(
        cx: &mut TestAppContext,
    ) {
        use crate::core::cli_agent::CLIAgent;
        let (window, mut daemon) = harness(cx);
        output(&mut daemon, b"\x1b[?1003h\x1b[?1006h");
        settle(cx, &window, "mouse tracking enabled", |view| {
            view.mouse_mode()
        });
        let mods = Modifiers::default();
        window
            .update(cx, |v, _, _| v.mouse_motion(0, 0, &mods))
            .unwrap();
        DaemonMsg::Agent(Some(CLIAgent::Claude))
            .encode(&mut daemon)
            .unwrap();
        settle(cx, &window, "Claude in foreground", |v| {
            v.agent() == Some(CLIAgent::Claude)
        });
        window
            .update(cx, |v, _, cx| {
                v.mouse_motion(1, 0, &mods);
                v.mouse_press(MouseButton::Left, 2, 0, &mods);
                v.mouse_drag(MouseButton::Left, 3, 0, &mods);
                v.mouse_release(MouseButton::Left, 3, 0, &mods);
                v.scroll(1, Some((4, 0)), &mods, cx);
                v.report_mouse_motion = Some(true);
                v.mouse_motion(5, 0, &mods);
                v.report_mouse = false;
                v.mouse_motion(6, 0, &mods);
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            drain(&mut daemon),
            b"\x1b[<35;1;1M\x1b[<0;3;1M\x1b[<32;4;1M\x1b[<0;4;1m\x1b[<64;5;1M\x1b[<35;6;1M"
        );
    }

    #[gpui::test]
    fn output_bursts_flush_the_last_frame_and_skip_hidden_panes(cx: &mut TestAppContext) {
        let (window, _daemon) = harness(cx);
        let first = window
            .update(cx, |v, _, cx| {
                v.handle_event(AlacEvent::Wakeup, cx);
                let first = v.last_output_paint.unwrap();
                assert!(!v.output_paint_pending);
                for _ in 0..10 {
                    v.handle_event(AlacEvent::Wakeup, cx);
                }
                assert!(v.output_paint_pending);
                first
            })
            .unwrap();
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(17));
        cx.run_until_parked();
        window
            .update(cx, |v, _, cx| {
                assert!(!v.output_paint_pending);
                assert!(v.last_output_paint.unwrap() > first);
                v.handle_event(AlacEvent::Wakeup, cx);
                assert!(v.output_paint_pending);
                v.displayed
                    .store(false, std::sync::atomic::Ordering::Relaxed);
            })
            .unwrap();
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(17));
        cx.run_until_parked();
        window
            .update(cx, |v, _, cx| {
                assert!(!v.output_paint_pending);
                let last = v.last_output_paint;
                v.handle_event(AlacEvent::Wakeup, cx);
                assert_eq!(v.last_output_paint, last);
                assert!(!v.output_paint_pending);
            })
            .unwrap();
    }

    /// #1131: a wheel turned over one part of a TUI scrolled whichever part
    /// was last clicked. The wheel report carried the cell of the last button
    /// press, and only a click — or motion, for the few programs that ask for
    /// every move — ever updated it. tmux asks for button events only (1002),
    /// so after clicking its status line every wheel notch over the panes
    /// above was reported as being over the status line.
    #[gpui::test]
    fn a_wheel_report_names_the_cell_under_the_pointer_not_the_last_click(cx: &mut TestAppContext) {
        let (window, mut daemon) = harness(cx);
        output(&mut daemon, b"\x1b[?1002h\x1b[?1006h");
        settle(cx, &window, "the program asked for the mouse", |view| {
            view.mouse_mode()
        });

        window
            .update(cx, |view, w, cx| {
                view.cell_geom = Some(super::super::element::CellGeom {
                    origin: gpui::point(px(0.), px(0.)),
                    cell_width: px(10.),
                    line_height: px(20.),
                    cols: 80,
                    rows: 24,
                });
                // A click on the bottom row, where tmux keeps its window list.
                view.mouse_press(MouseButton::Left, 3, 23, &Modifiers::default());
                view.mouse_release(MouseButton::Left, 3, 23, &Modifiers::default());
                // Then one notch up, with the pointer up in the pane content.
                let ev = ScrollWheelEvent {
                    position: gpui::point(px(105.), px(110.)),
                    delta: gpui::ScrollDelta::Lines(gpui::point(0., 1.)),
                    ..Default::default()
                };
                view.on_scroll(&ev, w, cx);
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            String::from_utf8(drain(&mut daemon)).unwrap(),
            "\x1b[<0;4;24M\x1b[<0;4;24m\x1b[<64;11;6M",
            "the notch is reported at the cell the pointer is over"
        );
    }

    /// #1131: on Linux the candidate window only follows the caret if the
    /// rectangle is pushed, so every move has to be pushed — once — and a
    /// pane coming back into focus has to push again even if the caret never
    /// moved, because another pane's anchor was the last one sent.
    #[gpui::test]
    fn the_ime_anchor_is_pushed_when_it_moves_and_again_after_a_refocus(cx: &mut TestAppContext) {
        let (window, _daemon) = harness(cx);
        let cell = |col: f32, row: f32| {
            Some(gpui::Bounds::new(
                gpui::point(px(col * 10.), px(row * 20.)),
                gpui::size(px(10.), px(20.)),
            ))
        };
        window
            .update(cx, |view, _, _| {
                assert!(view.ime_anchor_moved(cell(2., 0.)), "the first frame");
                assert!(!view.ime_anchor_moved(cell(2., 0.)), "nothing moved");
                assert!(view.ime_anchor_moved(cell(9., 4.)), "the TUI moved it");
                assert!(!view.ime_anchor_moved(None), "focus left: nothing to push");
                assert!(
                    view.ime_anchor_moved(cell(9., 4.)),
                    "focus came back to a caret that never moved"
                );
            })
            .unwrap();
    }

    /// #1182: dragging anywhere in the window — the title bar, the sidebar,
    /// the pane next door — reached every pane whose program had asked for
    /// the mouse. The drag handler listens on the whole window and pinned the
    /// pointer to the nearest cell, so tmux (`mouse on`) saw a drag along its
    /// top row it never saw a press for, dropped into copy-mode and started
    /// selecting. A click anywhere likewise sent a release to every such pane.
    ///
    /// Only a press the pane itself reported starts a drag it reports; that
    /// drag follows the pointer out of the pane (clamped, as xterm does) and
    /// ends with the release, and nothing reaches the pane beside it.
    #[gpui::test]
    fn only_the_pane_a_press_landed_in_hears_the_drag(cx: &mut TestAppContext) {
        use gpui::{MouseMoveEvent, MouseUpEvent, PlatformInput};

        struct Split {
            a: gpui::Entity<TerminalView>,
            b: gpui::Entity<TerminalView>,
        }
        impl Render for Split {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .size_full()
                    .flex()
                    .flex_row()
                    // Stands in for the sidebar and anything else that is not
                    // a pane: no hitbox of either terminal covers it.
                    .child(div().w(px(200.)).h_full())
                    .child(div().flex_1().h_full().child(self.a.clone()))
                    .child(div().flex_1().h_full().child(self.b.clone()))
            }
        }

        crate::core::config::pin_test_config_dir();
        cx.executor().allow_parking();
        cx.update(|cx| {
            gpui_component::init(cx);
            cx.set_global(Config::default());
        });
        let (a_client, mut a_pty) = test_stream_pair();
        let (b_client, mut b_pty) = test_stream_pair();
        let window = cx.add_window(|window, cx| {
            let pane = |link, window: &mut Window, cx: &mut Context<Split>| {
                let terminal = RemoteTerminal::from_stream(link, TermSize::new(80, 24))
                    .expect("link-backed terminal");
                cx.new(|cx| TerminalView::with_terminal(terminal, 1, window, cx))
            };
            let a = pane(a_client, window, cx);
            let b = pane(b_client, window, cx);
            Split { a, b }
        });
        let (a, b) = window
            .update(cx, |split, _, _| (split.a.clone(), split.b.clone()))
            .unwrap();

        // Both panes run tmux with `mouse on`.
        output(&mut a_pty, b"\x1b[?1002h\x1b[?1006h");
        output(&mut b_pty, b"\x1b[?1002h\x1b[?1006h");
        let mut vcx = gpui::VisualTestContext::from_window(window.into(), cx);
        for _ in 0..300 {
            vcx.update(|window, _| window.refresh());
            vcx.run_until_parked();
            let ready = vcx.update(|_, cx| {
                [&a, &b].iter().all(|v| {
                    let v = v.read(cx);
                    v.mouse_mode() && v.cell_geom.is_some()
                })
            });
            if ready {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let geom = |v: &gpui::Entity<TerminalView>, vcx: &mut gpui::VisualTestContext| {
            vcx.update(|_, cx| v.read(cx).cell_geom.expect("the pane was painted"))
        };
        let (ga, gb) = (geom(&a, &mut vcx), geom(&b, &mut vcx));
        assert!(
            ga.origin.x > px(200.) && gb.origin.x > ga.origin.x,
            "sidebar, then A, then B: {:?} {:?}",
            ga.origin,
            gb.origin
        );
        // Cell (col, row) of a pane, as a window position in its middle.
        let at = |g: super::super::element::CellGeom, col: f32, row: f32| {
            gpui::point(
                g.origin.x + g.cell_width * (col + 0.5),
                g.origin.y + g.line_height * (row + 0.5),
            )
        };

        let hover = |vcx: &mut gpui::VisualTestContext, position| {
            vcx.update(|window, cx| {
                window.dispatch_event(
                    PlatformInput::MouseMove(MouseMoveEvent {
                        position,
                        pressed_button: None,
                        modifiers: Modifiers::none(),
                    }),
                    cx,
                );
            });
            vcx.run_until_parked();
        };
        let down = |vcx: &mut gpui::VisualTestContext, position| {
            vcx.update(|window, cx| {
                window.dispatch_event(
                    PlatformInput::MouseDown(MouseDownEvent {
                        button: MouseButton::Left,
                        position,
                        modifiers: Modifiers::none(),
                        click_count: 1,
                        first_mouse: false,
                    }),
                    cx,
                );
            });
            vcx.run_until_parked();
        };
        let drag = |vcx: &mut gpui::VisualTestContext, position| {
            vcx.update(|window, cx| {
                window.dispatch_event(
                    PlatformInput::MouseMove(MouseMoveEvent {
                        position,
                        pressed_button: Some(MouseButton::Left),
                        modifiers: Modifiers::none(),
                    }),
                    cx,
                );
            });
            vcx.run_until_parked();
        };
        let up = |vcx: &mut gpui::VisualTestContext, position| {
            vcx.update(|window, cx| {
                window.dispatch_event(
                    PlatformInput::MouseUp(MouseUpEvent {
                        button: MouseButton::Left,
                        position,
                        modifiers: Modifiers::none(),
                        click_count: 1,
                    }),
                    cx,
                );
            });
            vcx.run_until_parked();
        };
        let text = |pty: &mut Stream| String::from_utf8(drain(pty)).unwrap();
        // Whatever the panes said while settling is not what this is about.
        let _ = (text(&mut a_pty), text(&mut b_pty));

        // 1. A drag across the sidebar, the way one would drag a window by
        //    its title bar: neither pane saw the press, so neither hears it.
        let side = |y: f32| gpui::point(px(50.), px(y));
        hover(&mut vcx, side(100.));
        down(&mut vcx, side(100.));
        drag(&mut vcx, side(140.));
        drag(&mut vcx, side(180.));
        up(&mut vcx, side(180.));
        assert_eq!(
            (text(&mut a_pty), text(&mut b_pty)),
            (String::new(), String::new()),
            "a drag outside every pane is no pane's business"
        );

        // 2. A drag that starts in A and wanders into B: A hears all of it,
        //    pinned to its own edge once the pointer has left it, and B none.
        hover(&mut vcx, at(ga, 2., 3.));
        down(&mut vcx, at(ga, 2., 3.));
        drag(&mut vcx, at(ga, 4., 3.));
        drag(&mut vcx, at(gb, 1., 5.));
        up(&mut vcx, at(gb, 1., 5.));
        let last = ga.cols; // 1-based: the column A's grid ends on.
        assert_eq!(
            text(&mut a_pty),
            format!("\x1b[<0;3;4M\x1b[<32;5;4M\x1b[<32;{last};6M\x1b[<0;{last};6m"),
            "the pane the press landed in keeps the drag, clamped to its edge"
        );
        assert_eq!(
            text(&mut b_pty),
            "",
            "the pane beside it never saw the press, so it hears nothing"
        );
    }
}
