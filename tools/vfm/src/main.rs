//! vfm — a file browser with picture previews for VGE-aware terminals.
//!
//! Navigation is ranger's: the directories you came through stay visible
//! as narrow columns on the left, `h` goes up, `l` goes in, and each
//! directory remembers where the cursor was. The current directory
//! itself is drawn the way a desktop file manager draws one — a grid of
//! tiles, each with a thumbnail for pictures and video and a file-type
//! icon for everything else — or, on `Tab`, as a dense detail list with
//! the same pictures shrunk to the left of each row ([`layout::View`]).
//!
//! Everything on screen is VGE: panes, labels, icons and thumbnails
//! alike. The terminal's text layer always renders *below* VGE elements
//! (VGE §12), so drawing the filenames as `DrawText` is what makes a
//! selection bar behind them possible — and it lets the chrome share
//! vmux's accent and surfaces through `vge-ui`.
//!
//! Decoding and file operations both happen off the event loop: a small
//! pool of decoder threads fills thumbnails in ([`thumbs`]), and a
//! worker runs copies/moves/deletes ([`ops`]), so neither a directory of
//! 4000 JPEGs nor a multi-gigabyte copy stops the grid repainting.

mod clip;
mod config;
mod entry;
mod layout;
mod ops;
mod open;
mod preview;
mod render;
mod thumbs;

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};

use vge_protocol::codec::Point;
use vge_protocol::command::{
    Command as VgeCommand, CreateElementBody, DrawCmd, OriginAnchor, Retention,
    UpdateCommandsBody, UploadImageBody,
};
use vge_protocol::encode::build_envelope;
use vge_protocol::frame::REQ_ID_NO_RESPONSE;
use vge_render::tty::{
    RawTty, drain_stale_stdin, install_sigwinch, poll_stdin_until, read_stdin, take_sigwinch,
    winsize,
};
use vge_render::{Encoding, choose_encoding, encode_payload, is_ssh_session, run_probe};
use vge_ui::edit::{EditOutcome, LineEditor, NAME_MAX_CHARS};
use vge_ui::input::{Button, Dir, Event, InputParser, Nav};
use vge_ui::modal::{ModalIds, ScrollModal};
use vge_ui::paint::Px;
use vge_ui::picker::{FilterMode, Picker, PickerItem, PickerOutcome};
use vge_ui::style;
use vge_ui::theme;

use config::{Config, ResolvedOpen};
use entry::{Entry, ListOpts, Sort, read_dir};
use layout::{Layout, VIEWS, View};
use ops::{Op, Runner};
use thumbs::{Thumbs, stamp_of};

const FRAME_DT: Duration = Duration::from_millis(16);
const PROBE_TIMEOUT: Duration = Duration::from_millis(500);

/// Long edge of a decoded thumbnail, in pixels. Generous enough for the
/// widest tile on a HiDPI cell grid without turning the cache into a
/// memory hog.
const THUMB_PX: u32 = 256;
/// Uploaded thumbnails kept alive at once. The host advertises 1024
/// images by default; this leaves headroom for whatever else is running
/// in the session.
const MAX_LIVE_THUMBS: usize = 192;
/// How long a status message stays up before the path returns.
const MESSAGE_TTL: Duration = Duration::from_secs(4);

/// Namespace every element and image id shares (§6.8): cleanup is one
/// prefix sweep per table, and — because the image table outlives any one
/// vfm run — a sweep at *startup* reclaims a previous run's thumbnails.
const ID_PREFIX: &str = "vfm.";

const ID_BG: &str = "vfm.bg";
const ID_COLS: [&str; 2] = ["vfm.col0", "vfm.col1"];
/// The grid pane is a group: the ground ([`ID_GRID_GROUND`]) and one
/// child per visible tile ([`tile_id`]) under it, and the scrollbar as
/// its own commands — which a parent draws over its children. Moving the
/// cursor then updates the two tiles it touches, not the page.
const ID_GRID: &str = "vfm.grid";
const ID_GRID_GROUND: &str = "vfm.grid.ground";
const ORDER_GRID_GROUND: i32 = 0;
const ORDER_TILE: i32 = 1;

/// A visible tile's element id, by its slot on the page.
fn tile_id(slot: usize) -> String {
    format!("vfm.grid.t{slot}")
}
const ID_STATUS: &str = "vfm.status";
const MODAL_IDS: ModalIds<'static> = ModalIds {
    root: "vfm.modal",
    body_fill: "vfm.modal.bg",
    body_lines: "vfm.modal.body",
    track: "vfm.modal.track",
    thumb: "vfm.modal.thumb",
};

const ORDER_BG: i32 = 0;
const ORDER_PANE: i32 = 10;
const ORDER_MODAL: i32 = 100;

// ─────────────────────────────────────────────────────────────────────
// Modes
// ─────────────────────────────────────────────────────────────────────

/// What a text prompt is collecting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PromptKind {
    Rename,
    Mkdir,
    Filter,
    Cd,
}

impl PromptKind {
    fn title(self) -> &'static str {
        match self {
            PromptKind::Rename => "Rename",
            PromptKind::Mkdir => "New directory",
            PromptKind::Filter => "Filter",
            PromptKind::Cd => "Change directory",
        }
    }
}

/// Palette / keybinding actions. One enum so the palette and the keymap
/// cannot drift apart — a key binding runs the same [`App::run_cmd`] arm
/// the palette row does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cmd {
    Copy,
    Cut,
    Paste,
    /// Copy the targets' paths to the *system* clipboard, as text.
    CopyPath,
    /// Copy the targets themselves to the *system* clipboard, as files.
    SysCopy,
    Delete,
    Rename,
    Mkdir,
    Filter,
    ClearFilter,
    ToggleHidden,
    SortName,
    SortSize,
    SortMtime,
    SortExt,
    Reverse,
    Reload,
    ZoomIn,
    ZoomOut,
    /// Swap the icon grid for the detail list, or back.
    ToggleView,
    ViewGrid,
    ViewList,
    Open,
    Preview,
    MarkAll,
    MarkInvert,
    MarkClear,
    GoParent,
    GoHome,
    GoRoot,
    Cd,
    Help,
    Quit,
}

/// `(name, key hint, action)` for the palette, in display order.
const COMMANDS: &[(&str, &str, Cmd)] = &[
    ("copy", "y", Cmd::Copy),
    ("cut", "d", Cmd::Cut),
    ("paste", "p", Cmd::Paste),
    ("copy-path", "Y", Cmd::CopyPath),
    ("copy-to-system", "Ctrl+Y", Cmd::SysCopy),
    ("delete", "D", Cmd::Delete),
    ("rename", "r", Cmd::Rename),
    ("mkdir", "m", Cmd::Mkdir),
    ("filter", "/", Cmd::Filter),
    ("clear-filter", "Esc", Cmd::ClearFilter),
    ("toggle-hidden", ".", Cmd::ToggleHidden),
    ("sort-name", "", Cmd::SortName),
    ("sort-size", "", Cmd::SortSize),
    ("sort-mtime", "", Cmd::SortMtime),
    ("sort-ext", "", Cmd::SortExt),
    ("sort-reverse", "s", Cmd::Reverse),
    ("reload", "Ctrl+R", Cmd::Reload),
    ("zoom-in", "+", Cmd::ZoomIn),
    ("zoom-out", "-", Cmd::ZoomOut),
    ("toggle-view", "Tab", Cmd::ToggleView),
    ("view-grid", "", Cmd::ViewGrid),
    ("view-list", "", Cmd::ViewList),
    ("open", "Enter", Cmd::Open),
    ("preview", "i", Cmd::Preview),
    ("mark-all", "V", Cmd::MarkAll),
    ("mark-invert", "v", Cmd::MarkInvert),
    ("mark-clear", "U", Cmd::MarkClear),
    ("go-parent", "h", Cmd::GoParent),
    ("go-home", "~", Cmd::GoHome),
    ("go-root", "", Cmd::GoRoot),
    ("cd", "[PATH]", Cmd::Cd),
    ("help", "?", Cmd::Help),
    ("quit", "q", Cmd::Quit),
];

enum Mode {
    Normal,
    Prompt {
        kind: PromptKind,
        editor: LineEditor,
    },
    /// A y/n question over a pending mutation.
    Confirm {
        title: String,
        op: Op,
    },
    Palette(Picker<Cmd>),
    /// A scrollable body — a file preview or the keybinding help.
    Overlay {
        modal: ScrollModal,
        offset: u32,
    },
}

/// What a pending paste will do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClipMode {
    Copy,
    Cut,
}

/// One ancestor listing, ready to draw.
struct Column {
    entries: Vec<Entry>,
    /// Index of the child that leads to where we are.
    selected: Option<usize>,
    error: Option<String>,
    path: PathBuf,
}

/// Which panes need their command list pushed this frame.
#[derive(Default, Clone, Copy)]
struct Dirty {
    bg: bool,
    columns: bool,
    grid: bool,
    status: bool,
    modal: bool,
}

impl Dirty {
    fn all() -> Self {
        Dirty {
            bg: true,
            columns: true,
            grid: true,
            status: true,
            modal: true,
        }
    }
}

struct App {
    cwd: PathBuf,
    entries: Vec<Entry>,
    columns: Vec<Column>,
    error: Option<String>,
    cursor: usize,
    scroll_row: usize,
    marks: HashSet<PathBuf>,
    /// vfm's own clipboard, for `y`/`d`/`p`. Entirely internal — the
    /// system one is [`App::sys_clip`], and the two never mix.
    clipboard: Vec<PathBuf>,
    clip_mode: ClipMode,
    /// The system clipboard ([`clip`]). Holds no connection of its own —
    /// a copy hands the selection to a detached helper process.
    sys_clip: clip::SysClip,
    /// Where the cursor was in each directory we have visited.
    memory: HashMap<PathBuf, PathBuf>,
    opts: ListOpts,
    /// How the current directory is drawn — icon grid or detail list.
    view: View,
    /// Size step per view, indexed by [`View::index`]: the two layouts
    /// scale differently (tile width vs row height), so each remembers
    /// where `+` / `-` left it.
    zoom: [usize; VIEWS],
    config: Config,
    /// An open the event loop should perform: `main` owns the terminal,
    /// so it drains this after handling input (an in-terminal open needs
    /// to suspend/restore raw mode + the VGE UI, which the App can't do
    /// itself).
    pending_open: Option<ResolvedOpen>,
    /// Raw bytes for the event loop to write to the terminal after the
    /// current event — OSC 52 rides the same stdout as the VGE stream,
    /// and the App holds no writer of its own (same reason as
    /// `pending_open`).
    pending_out: Vec<u8>,

    cols: u32,
    rows: u32,
    cell_pw: f32,
    cell_ph: f32,
    layout: Layout,

    mode: Mode,
    message: Option<(String, bool, Instant)>,
    thumbs: Thumbs,
    runner: Runner,
    encoding: Encoding,

    /// Ids of the modal elements currently on screen.
    modal_live: Vec<String>,
    /// Set at startup and after a resize: the element tree is rebuilt.
    needs_rebuild: bool,
    /// What the host holds for the grid; `None` until it is built.
    grid_sent: Option<GridSent>,
    dirty: Dirty,
    quit: bool,
}

impl App {
    // Startup state, straight from the CLI and the probe. Bundling it in
    // a struct would only move the same list one line up.
    #[allow(clippy::too_many_arguments)]
    fn new(
        cwd: PathBuf,
        opts: ListOpts,
        view: View,
        config: Config,
        cols: u32,
        rows: u32,
        cell_pw: f32,
        cell_ph: f32,
    ) -> Self {
        let workers = std::thread::available_parallelism()
            .map(|n| n.get().saturating_sub(1).clamp(1, 4))
            .unwrap_or(2);
        let zoom = [View::Grid.default_zoom(), View::List.default_zoom()];
        let mut app = App {
            cwd,
            entries: Vec::new(),
            columns: Vec::new(),
            error: None,
            cursor: 0,
            scroll_row: 0,
            marks: HashSet::new(),
            clipboard: Vec::new(),
            clip_mode: ClipMode::Copy,
            sys_clip: clip::SysClip::new(),
            memory: HashMap::new(),
            opts,
            view,
            zoom,
            config,
            pending_open: None,
            pending_out: Vec::new(),
            cols,
            rows,
            cell_pw,
            cell_ph,
            layout: Layout::compute(cols, rows, cell_pw, cell_ph, view, zoom[view.index()], 0),
            mode: Mode::Normal,
            message: None,
            thumbs: Thumbs::new(THUMB_PX, workers, MAX_LIVE_THUMBS),
            runner: Runner::new(),
            encoding: choose_encoding(0x01, is_ssh_session(), 82.0),
            modal_live: Vec::new(),
            needs_rebuild: true,
            grid_sent: None,
            dirty: Dirty::all(),
            quit: false,
        };
        app.reload();
        app
    }

    // ── listing ──────────────────────────────────────────────────────

    /// Re-read the current directory and its ancestors, keeping the
    /// cursor on the same entry where possible.
    fn reload(&mut self) {
        let previous = self.entries.get(self.cursor).map(|e| e.path.clone());
        match read_dir(&self.cwd, &self.opts) {
            Ok(v) => {
                self.entries = v;
                self.error = None;
            }
            Err(e) => {
                self.entries.clear();
                self.error = Some(e.to_string());
            }
        }
        let want = self
            .memory
            .get(&self.cwd)
            .cloned()
            .or(previous)
            .and_then(|p| self.entries.iter().position(|e| e.path == p));
        self.cursor = want.unwrap_or(0);
        self.marks.retain(|p| p.exists());
        self.rebuild_columns();
        self.relayout();
        self.clamp_cursor();
        self.dirty = Dirty::all();
    }

    /// Read the ancestor listings the left-hand columns show.
    fn rebuild_columns(&mut self) {
        self.columns.clear();
        let mut child = self.cwd.clone();
        let mut chain: Vec<(PathBuf, PathBuf)> = Vec::new(); // (dir, child on path)
        while let Some(parent) = child.parent().map(Path::to_path_buf) {
            if parent == child || chain.len() == ID_COLS.len() {
                break;
            }
            chain.push((parent.clone(), child.clone()));
            child = parent;
        }
        // Collected innermost-first; screen order is outermost-first.
        chain.reverse();
        for (dir, on_path) in chain {
            // A hidden directory still has to appear in its parent's
            // column, or the trail we came down would have a gap in it.
            let hidden_child = on_path
                .file_name()
                .map(|n| n.to_string_lossy().starts_with('.'))
                .unwrap_or(false);
            let opts = ListOpts {
                filter: String::new(),
                show_hidden: self.opts.show_hidden || hidden_child,
                ..self.opts.clone()
            };
            let (entries, error) = match read_dir(&dir, &opts) {
                Ok(v) => (v, None),
                Err(e) => (Vec::new(), Some(e.to_string())),
            };
            let selected = entries.iter().position(|e| e.path == on_path);
            self.columns.push(Column {
                entries,
                selected,
                error,
                path: dir,
            });
        }
    }

    /// The active view's size step.
    fn zoom(&self) -> usize {
        self.zoom[self.view.index()]
    }

    fn relayout(&mut self) {
        self.layout = Layout::compute(
            self.cols,
            self.rows,
            self.cell_pw,
            self.cell_ph,
            self.view,
            self.zoom(),
            self.columns.len(),
        );
        // The layout drops ancestor columns that would squeeze the grid;
        // keep the innermost ones, which are the ones worth showing.
        while self.columns.len() > self.layout.ancestors.len() {
            self.columns.remove(0);
        }
    }

    fn clamp_cursor(&mut self) {
        if self.entries.is_empty() {
            self.cursor = 0;
            self.scroll_row = 0;
            return;
        }
        self.cursor = self.cursor.min(self.entries.len() - 1);
        self.scroll_row = self.layout.scroll_for(self.cursor, self.scroll_row);
    }

    fn current(&self) -> Option<&Entry> {
        self.entries.get(self.cursor)
    }

    /// The entries an operation applies to: the marks if there are any,
    /// else the entry under the cursor.
    fn targets(&self) -> Vec<PathBuf> {
        if !self.marks.is_empty() {
            let mut v: Vec<PathBuf> = self.marks.iter().cloned().collect();
            v.sort();
            return v;
        }
        self.current().map(|e| e.path.clone()).into_iter().collect()
    }

    // ── navigation ───────────────────────────────────────────────────

    fn move_cursor(&mut self, delta: i64) {
        if self.entries.is_empty() {
            return;
        }
        let last = self.entries.len() as i64 - 1;
        self.cursor = (self.cursor as i64 + delta).clamp(0, last) as usize;
        self.remember();
        self.clamp_cursor();
        self.dirty.grid = true;
        self.dirty.status = true;
    }

    fn cursor_to(&mut self, index: usize) {
        if index < self.entries.len() {
            self.cursor = index;
            self.remember();
            self.clamp_cursor();
            self.dirty.grid = true;
            self.dirty.status = true;
        }
    }

    /// Note where the cursor is, so coming back here restores it.
    fn remember(&mut self) {
        if let Some(e) = self.entries.get(self.cursor) {
            self.memory.insert(self.cwd.clone(), e.path.clone());
        }
    }

    fn cd(&mut self, path: PathBuf) {
        if !path.is_dir() {
            self.warn(format!("not a directory: {}", path.display()));
            return;
        }
        self.remember();
        self.cwd = path;
        self.opts.filter.clear();
        self.scroll_row = 0;
        self.reload();
    }

    fn go_parent(&mut self) {
        let Some(parent) = self.cwd.parent().map(Path::to_path_buf) else {
            return;
        };
        if parent == self.cwd {
            return;
        }
        // Remember which child we came out of, so going back in lands
        // where we were.
        self.memory.insert(parent.clone(), self.cwd.clone());
        self.cwd = parent;
        self.opts.filter.clear();
        self.scroll_row = 0;
        self.reload();
    }

    /// `l` / Enter: descend into a directory, open anything else with
    /// its configured program (`i` is the in-app preview).
    fn activate(&mut self) {
        let Some(e) = self.current() else { return };
        if e.is_dir() {
            let path = e.path.clone();
            self.cd(path);
        } else {
            self.open_file();
        }
    }

    /// Queue an external open for the entry under the cursor. `main`
    /// performs it after the event loop (it owns the terminal). A file
    /// type with no handler is a no-op.
    fn open_file(&mut self) {
        let Some(e) = self.current() else { return };
        match self.config.resolve(e) {
            Some(open) => self.pending_open = Some(open),
            None => self.warn("nothing to open".into()),
        }
    }

    /// Palette `:open` handler. With no arguments it opens via the config
    /// (like Enter). With arguments it's a one-off: `open <cmd>` runs the
    /// command detached, `open -t <cmd>` in this terminal; `%` expands to
    /// the file (appended if omitted), e.g. `open mpv`, `open -t vim`,
    /// `open feh -. %`.
    fn open_with_args(&mut self, args: &[String]) {
        if args.is_empty() {
            self.open_file();
            return;
        }
        let Some(e) = self.current().cloned() else {
            self.warn("nothing to open".into());
            return;
        };
        let (terminal, rest) = match args.split_first() {
            Some((flag, rest)) if flag == "-t" => (true, rest),
            _ => (false, args),
        };
        if rest.is_empty() {
            self.warn("open -t needs a command".into());
            return;
        }
        let template = rest.join(" ");
        self.pending_open = Some(config::resolve_command(&template, terminal, &e.path));
    }

    // ── modes ────────────────────────────────────────────────────────

    fn set_mode(&mut self, mode: Mode) {
        self.mode = mode;
        self.dirty.modal = true;
    }

    fn prompt(&mut self, kind: PromptKind, initial: String) {
        let max = if kind == PromptKind::Cd {
            512
        } else {
            NAME_MAX_CHARS
        };
        self.set_mode(Mode::Prompt {
            kind,
            editor: LineEditor::with_max(initial, max),
        });
    }

    fn open_preview(&mut self) {
        let Some(e) = self.current().cloned() else {
            return;
        };
        let width = (self.cols as usize).saturating_sub(8).max(20);
        let lines = preview::lines(&e, width, &self.opts);
        self.set_mode(Mode::Overlay {
            modal: ScrollModal::new(lines),
            offset: 0,
        });
    }

    fn open_help(&mut self) {
        self.set_mode(Mode::Overlay {
            modal: ScrollModal::new(help_lines()),
            offset: 0,
        });
    }

    fn note(&mut self, text: String) {
        self.message = Some((text, false, Instant::now()));
        self.dirty.status = true;
    }

    fn warn(&mut self, text: String) {
        self.message = Some((text, true, Instant::now()));
        self.dirty.status = true;
    }

    /// Queue an OSC 52 write putting `paths` — one absolute path per
    /// line — on the system clipboard as text. `false` if the text is
    /// over [`clip::MAX_OSC52_TEXT`]; the caller reports that, since it
    /// knows whether this was the requested action or a fallback.
    fn queue_path_copy(&mut self, paths: &[PathBuf]) -> bool {
        let text = clip::paths_as_text(paths);
        if text.len() > clip::MAX_OSC52_TEXT {
            return false;
        }
        self.pending_out.extend_from_slice(&clip::osc52_set(&text));
        true
    }

    // ── commands ─────────────────────────────────────────────────────

    fn run_cmd(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Quit => self.quit = true,
            Cmd::Help => self.open_help(),
            Cmd::Open => self.open_file(),
            Cmd::Preview => self.open_preview(),
            Cmd::Reload => {
                self.reload();
                self.note("reloaded".into());
            }
            Cmd::GoParent => self.go_parent(),
            Cmd::GoHome => {
                if let Some(home) = std::env::var_os("HOME") {
                    self.cd(PathBuf::from(home));
                }
            }
            Cmd::GoRoot => self.cd(PathBuf::from("/")),
            Cmd::Cd => self.prompt(PromptKind::Cd, String::new()),
            Cmd::Filter => self.prompt(PromptKind::Filter, self.opts.filter.clone()),
            Cmd::ClearFilter => {
                if self.opts.filter.is_empty() {
                    self.marks.clear();
                    self.dirty = Dirty::all();
                } else {
                    self.opts.filter.clear();
                    self.reload();
                }
            }
            Cmd::ToggleHidden => {
                self.opts.show_hidden = !self.opts.show_hidden;
                self.reload();
            }
            Cmd::SortName => self.set_sort(Sort::Name),
            Cmd::SortSize => self.set_sort(Sort::Size),
            Cmd::SortMtime => self.set_sort(Sort::Mtime),
            Cmd::SortExt => self.set_sort(Sort::Ext),
            Cmd::Reverse => {
                self.opts.reverse = !self.opts.reverse;
                self.reload();
            }
            Cmd::ZoomIn => self.set_zoom(self.zoom() + 1),
            Cmd::ZoomOut => self.set_zoom(self.zoom().saturating_sub(1)),
            Cmd::ToggleView => self.set_view(self.view.toggle()),
            Cmd::ViewGrid => self.set_view(View::Grid),
            Cmd::ViewList => self.set_view(View::List),
            Cmd::MarkAll => {
                for e in &self.entries {
                    self.marks.insert(e.path.clone());
                }
                self.dirty = Dirty::all();
            }
            Cmd::MarkInvert => {
                for e in &self.entries {
                    if !self.marks.remove(&e.path) {
                        self.marks.insert(e.path.clone());
                    }
                }
                self.dirty = Dirty::all();
            }
            Cmd::MarkClear => {
                self.marks.clear();
                self.dirty = Dirty::all();
            }
            Cmd::Copy | Cmd::Cut => {
                let targets = self.targets();
                if targets.is_empty() {
                    return;
                }
                let n = targets.len();
                self.clipboard = targets;
                self.clip_mode = if cmd == Cmd::Copy {
                    ClipMode::Copy
                } else {
                    ClipMode::Cut
                };
                self.marks.clear();
                self.note(format!(
                    "{} {n} item{}",
                    if cmd == Cmd::Copy { "copied" } else { "cut" },
                    if n == 1 { "" } else { "s" }
                ));
                self.dirty = Dirty::all();
            }
            Cmd::Paste => {
                if self.clipboard.is_empty() {
                    self.warn("clipboard is empty".into());
                    return;
                }
                let srcs = self.clipboard.clone();
                let dst = self.cwd.clone();
                let op = match self.clip_mode {
                    ClipMode::Copy => Op::Copy { srcs, dst },
                    ClipMode::Cut => Op::Move { srcs, dst },
                };
                if self.clip_mode == ClipMode::Cut {
                    self.clipboard.clear();
                }
                self.submit(op);
            }
            Cmd::CopyPath => {
                let targets = self.targets();
                if targets.is_empty() {
                    return;
                }
                let n = targets.len();
                if self.queue_path_copy(&targets) {
                    self.note(format!("copied {n} path{}", plural(n)));
                } else {
                    self.warn("too much text for one clipboard write".into());
                }
            }
            Cmd::SysCopy => {
                let targets = self.targets();
                if targets.is_empty() {
                    return;
                }
                let n = targets.len();
                match self.sys_clip.set_files(&targets) {
                    clip::FileCopy::Ok => {
                        self.note(format!("copied {n} file{} to the system clipboard", plural(n)))
                    }
                    // No selection for us to own. The paths are still
                    // worth having, and OSC 52 reaches the renderer's
                    // clipboard even from the far side of an SSH hop.
                    clip::FileCopy::Unavailable(why) => {
                        if self.queue_path_copy(&targets) {
                            self.warn(format!("{why} — copied path{} instead", plural(n)));
                        } else {
                            self.warn(why.to_string());
                        }
                    }
                    clip::FileCopy::Failed(e) => self.warn(format!("clipboard: {e}")),
                }
            }
            Cmd::Delete => {
                let targets = self.targets();
                if targets.is_empty() {
                    return;
                }
                let title = if targets.len() == 1 {
                    format!("Delete {}?", file_name(&targets[0]))
                } else {
                    format!("Delete {} items?", targets.len())
                };
                self.set_mode(Mode::Confirm {
                    title,
                    op: Op::Delete { paths: targets },
                });
            }
            Cmd::Rename => {
                let Some(e) = self.current() else { return };
                let name = e.name.clone();
                self.prompt(PromptKind::Rename, name);
            }
            Cmd::Mkdir => self.prompt(PromptKind::Mkdir, String::new()),
        }
    }

    fn set_sort(&mut self, sort: Sort) {
        self.opts.sort = sort;
        self.reload();
        self.note(format!("sorted by {}", sort.label()));
    }

    fn set_zoom(&mut self, zoom: usize) {
        let zoom = zoom.min(self.view.zoom_steps().len() - 1);
        if zoom == self.zoom() {
            return;
        }
        self.zoom[self.view.index()] = zoom;
        self.relayout();
        self.clamp_cursor();
        self.dirty = Dirty::all();
    }

    /// Swap the layout the current directory is drawn in. The cursor
    /// stays on the same entry — only the geometry around it changes, and
    /// `clamp_cursor` scrolls the new one to it.
    fn set_view(&mut self, view: View) {
        if view == self.view {
            return;
        }
        self.view = view;
        self.relayout();
        self.clamp_cursor();
        self.dirty = Dirty::all();
    }

    /// Hand an operation to the worker, reporting refusals inline.
    fn submit(&mut self, op: Op) {
        match self.runner.submit(op) {
            Ok(_) => self.dirty.status = true,
            Err(e) => self.warn(e),
        }
    }

    // ── input ────────────────────────────────────────────────────────

    fn on_event(&mut self, ev: Event) {
        match &self.mode {
            Mode::Normal => self.on_normal(ev),
            Mode::Prompt { .. } => self.on_prompt(ev),
            Mode::Confirm { .. } => self.on_confirm(ev),
            Mode::Palette(_) => self.on_palette(ev),
            Mode::Overlay { .. } => self.on_overlay(ev),
        }
    }

    fn on_normal(&mut self, ev: Event) {
        let cols = self.layout.grid_cols as i64;
        let page = self.layout.page() as i64;
        match ev {
            Event::Key('q') | Event::Ctrl('c') => self.quit = true,
            Event::Key('?') => self.run_cmd(Cmd::Help),
            Event::Key(':') => {
                let items = COMMANDS
                    .iter()
                    .map(|(name, hint, cmd)| PickerItem::new(*name, *hint, *cmd))
                    .collect();
                self.set_mode(Mode::Palette(Picker::new(
                    "Command",
                    FilterMode::CommandLine,
                    items,
                )));
            }

            // Motion. Arrows step one entry (the grid reads left to
            // right); j/k and Up/Down move a whole row, as in any icon
            // view — which in the list, one entry per row, is the same
            // thing. h/l keep ranger's meaning.
            Event::Arrow(Dir::Right) => self.move_cursor(1),
            Event::Arrow(Dir::Left) => self.move_cursor(-1),
            Event::Key('j') | Event::Arrow(Dir::Down) => self.move_cursor(cols),
            Event::Key('k') | Event::Arrow(Dir::Up) => self.move_cursor(-cols),
            Event::Nav(Nav::PageDown) => self.move_cursor(page),
            Event::Nav(Nav::PageUp) => self.move_cursor(-page),
            Event::Nav(Nav::Home) | Event::Key('g') => self.cursor_to(0),
            Event::Nav(Nav::End) | Event::Key('G') => {
                self.cursor_to(self.entries.len().saturating_sub(1))
            }

            Event::Key('h') | Event::Backspace => self.go_parent(),
            Event::Key('l') | Event::Enter => self.activate(),
            Event::Key('i') => self.run_cmd(Cmd::Preview),
            Event::Key('~') => self.run_cmd(Cmd::GoHome),

            Event::Key(' ') => {
                if let Some(e) = self.current() {
                    let path = e.path.clone();
                    if !self.marks.remove(&path) {
                        self.marks.insert(path);
                    }
                    self.move_cursor(1);
                    self.dirty = Dirty::all();
                }
            }
            Event::Key('v') => self.run_cmd(Cmd::MarkInvert),
            Event::Key('V') => self.run_cmd(Cmd::MarkAll),
            Event::Key('U') => self.run_cmd(Cmd::MarkClear),
            Event::Key('y') => self.run_cmd(Cmd::Copy),
            Event::Key('d') => self.run_cmd(Cmd::Cut),
            Event::Key('p') => self.run_cmd(Cmd::Paste),
            // Uppercase / Ctrl are the *system* clipboard; y and d stay
            // vfm's own.
            Event::Key('Y') => self.run_cmd(Cmd::CopyPath),
            Event::Ctrl('y') => self.run_cmd(Cmd::SysCopy),
            Event::Key('D') => self.run_cmd(Cmd::Delete),
            Event::Key('r') => self.run_cmd(Cmd::Rename),
            Event::Key('m') => self.run_cmd(Cmd::Mkdir),
            Event::Key('/') => self.run_cmd(Cmd::Filter),
            Event::Key('.') => self.run_cmd(Cmd::ToggleHidden),
            Event::Key('s') => self.run_cmd(Cmd::Reverse),
            Event::Ctrl('r') => self.run_cmd(Cmd::Reload),
            Event::Key('+') | Event::Key('=') => self.run_cmd(Cmd::ZoomIn),
            Event::Key('-') => self.run_cmd(Cmd::ZoomOut),
            Event::Tab => self.run_cmd(Cmd::ToggleView),
            Event::Escape => self.run_cmd(Cmd::ClearFilter),

            Event::MouseDown { button, col, row } => self.on_click(button, col, row),
            Event::WheelDown { .. } => self.move_cursor(cols),
            Event::WheelUp { .. } => self.move_cursor(-cols),
            _ => {}
        }
    }

    fn on_click(&mut self, button: Button, col: u16, row: u16) {
        if button != Button::Left {
            return;
        }
        let (c, r) = (col as f32, row as f32);
        if let Some(index) = self
            .layout
            .tile_at(c, r, self.scroll_row, self.entries.len())
        {
            // Clicking the entry already under the cursor opens it — the
            // "second click" a desktop file manager has, without needing
            // double-click timing.
            if index == self.cursor {
                self.activate();
            } else {
                self.cursor_to(index);
            }
            return;
        }
        // A click in an ancestor column navigates to the entry it lands
        // on: into a clicked directory, or — for a file — into the
        // column's own directory with the cursor put on that file. A
        // click in the padding below the last row falls back to the
        // column's directory (one step up the trail).
        for (i, area) in self.layout.ancestors.iter().enumerate() {
            if !area.contains(c, r) {
                continue;
            }
            let Some(column) = self.columns.get(i) else {
                return;
            };
            match render::column_row_at(*area, column.entries.len(), column.selected, r) {
                Some(idx) => {
                    let entry = &column.entries[idx];
                    if entry.is_dir() {
                        let path = entry.path.clone();
                        self.cd(path);
                    } else {
                        let dir = column.path.clone();
                        let file = entry.path.clone();
                        self.cd(dir);
                        if let Some(pos) = self.entries.iter().position(|e| e.path == file) {
                            self.cursor_to(pos);
                        }
                    }
                }
                None => {
                    let path = column.path.clone();
                    self.cd(path);
                }
            }
            return;
        }
    }

    fn on_prompt(&mut self, ev: Event) {
        let Mode::Prompt { kind, editor } = &mut self.mode else {
            return;
        };
        let kind = *kind;
        let outcome = editor.feed_event(ev);
        let text = editor.buffer.clone();
        match outcome {
            EditOutcome::Noop => {}
            EditOutcome::Redraw => {
                // A filter prompt applies as it is typed, like ranger's.
                if kind == PromptKind::Filter {
                    self.opts.filter = text;
                    self.reload();
                }
                self.dirty.modal = true;
            }
            EditOutcome::Cancel => {
                if kind == PromptKind::Filter {
                    self.opts.filter.clear();
                    self.reload();
                }
                self.set_mode(Mode::Normal);
            }
            EditOutcome::Commit => {
                self.set_mode(Mode::Normal);
                self.commit_prompt(kind, text.trim().to_string());
            }
        }
    }

    fn commit_prompt(&mut self, kind: PromptKind, text: String) {
        match kind {
            PromptKind::Filter => {
                self.opts.filter = text;
                self.reload();
            }
            PromptKind::Mkdir => {
                if text.is_empty() {
                    return;
                }
                let path = self.cwd.join(&text);
                self.submit(Op::Mkdir { path });
            }
            PromptKind::Rename => {
                let Some(e) = self.current() else { return };
                if text.is_empty() || text == e.name {
                    return;
                }
                if text.contains('/') {
                    self.warn("a name cannot contain '/'".into());
                    return;
                }
                let from = e.path.clone();
                self.submit(Op::Rename {
                    from,
                    to: self.cwd.join(&text),
                });
            }
            PromptKind::Cd => {
                if text.is_empty() {
                    return;
                }
                let path = expand_path(&text, &self.cwd);
                self.cd(path);
            }
        }
    }

    fn on_confirm(&mut self, ev: Event) {
        match ev {
            Event::Key('y') | Event::Key('Y') | Event::Enter => {
                let Mode::Confirm { op, .. } = &self.mode else {
                    return;
                };
                let op = op.clone();
                self.set_mode(Mode::Normal);
                self.marks.clear();
                self.submit(op);
            }
            Event::Key('n') | Event::Key('N') | Event::Escape | Event::Ctrl('c') => {
                self.set_mode(Mode::Normal);
            }
            _ => {}
        }
    }

    fn on_palette(&mut self, ev: Event) {
        let Mode::Palette(picker) = &mut self.mode else {
            return;
        };
        match picker.feed_event(ev) {
            PickerOutcome::Noop => {}
            PickerOutcome::Redraw => self.dirty.modal = true,
            PickerOutcome::Cancel => self.set_mode(Mode::Normal),
            PickerOutcome::Commit => {
                let cmd = picker.current_item().map(|it| it.payload);
                // `:open` consumes the rest of the line as a one-off
                // command and `:cd` as a path; every other command
                // ignores its args. The path is taken verbatim rather
                // than tokenised — directory names contain spaces.
                let args = picker.args();
                let arg_line = picker.arg_line().to_string();
                self.set_mode(Mode::Normal);
                match cmd {
                    Some(Cmd::Open) => self.open_with_args(&args),
                    // `:cd PATH` goes straight there; bare `:cd` asks.
                    Some(Cmd::Cd) if !arg_line.is_empty() => {
                        let path = expand_path(&arg_line, &self.cwd);
                        self.cd(path);
                    }
                    Some(other) => self.run_cmd(other),
                    None => {}
                }
            }
        }
    }

    fn on_overlay(&mut self, ev: Event) {
        let (cols, rows) = (self.cols, self.rows);
        let Mode::Overlay { modal, offset } = &mut self.mode else {
            return;
        };
        let max = modal.max_offset(cols, rows) as i64;
        const HALF_PAGE: i64 = 6;
        let delta = match ev {
            Event::Key('q') | Event::Escape | Event::Ctrl('c') | Event::Enter => {
                self.set_mode(Mode::Normal);
                return;
            }
            Event::Key('j') | Event::Arrow(Dir::Down) => 1,
            Event::Key('k') | Event::Arrow(Dir::Up) => -1,
            Event::Key('d') | Event::Nav(Nav::PageDown) => HALF_PAGE,
            Event::Key('u') | Event::Nav(Nav::PageUp) => -HALF_PAGE,
            Event::WheelDown { .. } => 3,
            Event::WheelUp { .. } => -3,
            Event::Key('g') | Event::Nav(Nav::Home) => -max,
            Event::Key('G') | Event::Nav(Nav::End) => max,
            _ => return,
        };
        let next = (*offset as i64 + delta).clamp(0, max) as u32;
        if next != *offset {
            *offset = next;
            self.dirty.modal = true;
        }
    }

    // ── background work ──────────────────────────────────────────────

    /// The slice of entries currently on screen.
    fn visible_range(&self) -> std::ops::Range<usize> {
        let first = (self.scroll_row * self.layout.grid_cols).min(self.entries.len());
        let last = (first + self.layout.page()).min(self.entries.len());
        first..last
    }

    /// Ask for thumbnails of everything visible, upload whatever the
    /// decoders finished, and drop what no longer fits in the budget.
    fn pump_thumbnails(&mut self, out: &mut impl Write) -> Result<()> {
        for e in &self.entries[self.visible_range()] {
            if e.thumbnailable() {
                let video = e.media() == entry::Media::Video;
                self.thumbs
                    .request(&e.path, stamp_of(e.size, e.mtime), video);
            }
        }

        let decoded = self.thumbs.drain();
        let mut cmds: Vec<(VgeCommand, u32)> = Vec::new();
        for d in decoded {
            let id = self.thumbs.next_image_id();
            let (encoding, payload) = encode_payload(d.rgba, d.w, d.h, self.encoding)?;
            cmds.push((
                VgeCommand::UploadImage(UploadImageBody {
                    id: id.clone(),
                    encoding,
                    // Manual retention: the host keeps the thumbnail across
                    // navigation and scroll (no auto-GC when it leaves
                    // view), so re-referencing it never fails. We free the
                    // coldest ones ourselves via the LRU `DropImage` below.
                    retention: Retention::Manual,
                    width: d.w,
                    height: d.h,
                    total_bytes: payload.len() as u32,
                    chunk_offset: 0,
                    is_last: true,
                    data: payload,
                }),
                REQ_ID_NO_RESPONSE,
            ));
            self.thumbs.ready(d.path, d.stamp, id, d.w, d.h);
            self.dirty.grid = true;
        }

        let keep: Vec<PathBuf> = self.entries[self.visible_range()]
            .iter()
            .map(|e| e.path.clone())
            .collect();
        for id in self.thumbs.evict(&keep) {
            cmds.push((VgeCommand::DropImage { id, by_prefix: false }, REQ_ID_NO_RESPONSE));
        }
        if !cmds.is_empty() {
            out.write_all(&build_envelope(&cmds))?;
        }
        Ok(())
    }

    /// Report a finished file operation and refresh the listing.
    fn pump_ops(&mut self) {
        if let Some(outcome) = self.runner.poll() {
            if outcome.failed {
                self.warn(outcome.message);
            } else {
                self.note(outcome.message);
            }
            self.reload();
        }
    }

    fn expire_message(&mut self) {
        if let Some((_, _, at)) = &self.message {
            if at.elapsed() > MESSAGE_TTL {
                self.message = None;
                self.dirty.status = true;
            }
        }
    }

    fn resize(&mut self, cols: u32, rows: u32) {
        if cols == self.cols && rows == self.rows {
            return;
        }
        self.cols = cols;
        self.rows = rows;
        self.rebuild_columns();
        self.relayout();
        self.clamp_cursor();
        // Every pane is a top-level element drawing at absolute cell
        // coordinates, so a resize is just fresh command lists — no
        // recreate, and crucially no element wipe, which (under image
        // refcounting) would drop every cached thumbnail by deleting the
        // keeper along with everything else.
        self.dirty = Dirty::all();
    }

    // ── rendering ────────────────────────────────────────────────────

    fn backdrop_commands(&self) -> Vec<DrawCmd> {
        render::backdrop(&self.layout, self.cell_pw, self.cell_ph)
    }

    fn column_commands(&self, i: usize) -> Vec<DrawCmd> {
        let (Some(area), Some(col)) = (self.layout.ancestors.get(i), self.columns.get(i)) else {
            return Vec::new();
        };
        render::column_commands(
            &render::ColumnView {
                area: *area,
                entries: &col.entries,
                selected: col.selected,
                error: col.error.as_deref(),
            },
            self.cell_pw,
            self.cell_ph,
        )
    }

    fn grid_parts(&self) -> render::GridParts {
        render::grid_parts(&render::GridView {
            layout: &self.layout,
            entries: &self.entries,
            cursor: self.cursor,
            scroll_row: self.scroll_row,
            marks: &self.marks,
            thumbs: &self.thumbs,
            cell_pw: self.cell_pw,
            cell_ph: self.cell_ph,
            error: self.error.as_deref(),
        })
    }

    fn status_commands(&self) -> Vec<DrawCmd> {
        render::status_commands(
            &render::StatusView {
                area: self.layout.status,
                cwd: &self.cwd,
                index: self.cursor,
                total: self.entries.len(),
                marks: self.marks.len(),
                view: self.view,
                opts: &self.opts,
                clip: (!self.clipboard.is_empty()).then(|| {
                    (
                        self.clipboard.len(),
                        match self.clip_mode {
                            ClipMode::Copy => "copy",
                            ClipMode::Cut => "move",
                        },
                    )
                }),
                message: self
                    .message
                    .as_ref()
                    .map(|(m, failed, _)| (m.as_str(), *failed)),
                busy: self.runner.busy(),
            },
            self.cell_pw,
            self.cell_ph,
        )
    }

    /// The modal elements for the current mode.
    fn modal_elements(&self) -> Vec<CreateElementBody> {
        let engine = style::engine();
        let px = Px {
            w: self.cell_pw,
            h: self.cell_ph,
        };
        let id = MODAL_IDS.root;
        match &self.mode {
            Mode::Normal => Vec::new(),
            Mode::Prompt { kind, editor } => vec![engine.prompt(
                id,
                self.cols,
                self.rows,
                kind.title(),
                &editor.buffer,
                px,
                Some(editor.cursor),
                ORDER_MODAL,
            )],
            Mode::Confirm { title, .. } => vec![engine.prompt(
                id,
                self.cols,
                self.rows,
                title,
                "y = yes     n = cancel",
                px,
                None,
                ORDER_MODAL,
            )],
            Mode::Palette(picker) => {
                engine.picker(id, self.cols, self.rows, picker, px, ORDER_MODAL)
            }
            Mode::Overlay { modal, offset } => engine.scroll_modal(
                modal,
                MODAL_IDS,
                self.cols,
                self.rows,
                *offset,
                px,
                ORDER_MODAL,
            ),
        }
    }

    /// Push whatever changed. Panes are created once and updated in
    /// place; modals are created and deleted as they come and go.
    fn render(&mut self, out: &mut impl Write) -> Result<()> {
        let mut cmds: Vec<(VgeCommand, u32)> = Vec::new();

        if self.needs_rebuild {
            self.needs_rebuild = false;
            self.modal_live.clear();
            // One-time element creation. Elements only — the pinned
            // thumbnails (§8.0) must survive, and they do because this
            // touches the element table alone. Afterwards the panes are
            // only updated in place, never recreated — a resize is just
            // fresh command lists — so nothing disturbs them either.
            cmds.push((
                VgeCommand::DeleteElement {
                    id: ID_PREFIX.into(),
                    by_prefix: true,
                },
                REQ_ID_NO_RESPONSE,
            ));
            cmds.push(create(ID_BG, self.backdrop_commands(), ORDER_BG));
            for (i, id) in ID_COLS.iter().enumerate() {
                cmds.push(create(id, self.column_commands(i), ORDER_PANE));
            }
            // The grid's children follow below, as the grid's update.
            cmds.push(create(ID_GRID, Vec::new(), ORDER_PANE));
            self.grid_sent = None;
            cmds.push(create(ID_STATUS, self.status_commands(), ORDER_PANE));
            self.dirty = Dirty {
                grid: true,
                modal: true,
                ..Default::default()
            };
        }

        if self.dirty.bg {
            cmds.push(update(ID_BG, self.backdrop_commands()));
        }
        if self.dirty.columns {
            for (i, id) in ID_COLS.iter().enumerate() {
                cmds.push(update(id, self.column_commands(i)));
            }
        }
        if self.dirty.grid {
            let (grid, sent) = GridSent::diff(self.grid_sent.take(), self.grid_parts());
            cmds.extend(grid);
            self.grid_sent = Some(sent);
        }
        if self.dirty.status {
            cmds.push(update(ID_STATUS, self.status_commands()));
        }
        if self.dirty.modal {
            for id in std::mem::take(&mut self.modal_live) {
                cmds.push((VgeCommand::DeleteElement { id, by_prefix: false }, REQ_ID_NO_RESPONSE));
            }
            for el in self.modal_elements() {
                self.modal_live.push(el.id.clone());
                cmds.push((VgeCommand::CreateElement(el), REQ_ID_NO_RESPONSE));
            }
        }
        self.dirty = Dirty::default();

        if !cmds.is_empty() {
            out.write_all(&build_envelope(&cmds))?;
            out.flush()?;
        }
        Ok(())
    }
}

fn create(id: &str, commands: Vec<DrawCmd>, draw_order: i32) -> (VgeCommand, u32) {
    (
        VgeCommand::CreateElement(CreateElementBody {
            id: id.to_string(),
            commands,
            origin: Point { x: 0.0, y: 0.0 },
            is_visible: true,
            draw_order,
            parent: None,
            size: None,
            transform: None,
            anchor: OriginAnchor::Viewport,
        }),
        REQ_ID_NO_RESPONSE,
    )
}

/// What the host holds for the grid, so a redraw sends only the parts
/// that changed: a cursor step is two tiles, a scroll every tile whose
/// slot now shows another entry.
#[derive(Default)]
struct GridSent {
    ground: Vec<DrawCmd>,
    tiles: Vec<Vec<DrawCmd>>,
    overlay: Vec<DrawCmd>,
}

impl GridSent {
    /// The commands that take the host from `sent` (`None`: the grid
    /// element is new and empty) to `parts`, and what it then holds.
    fn diff(
        sent: Option<GridSent>,
        parts: render::GridParts,
    ) -> (Vec<(VgeCommand, u32)>, GridSent) {
        let mut cmds = Vec::new();
        let fresh = sent.is_none();
        let sent = sent.unwrap_or_default();
        if fresh {
            cmds.push(child(
                ID_GRID_GROUND,
                parts.ground.clone(),
                ORDER_GRID_GROUND,
            ));
        } else if sent.ground != parts.ground {
            cmds.push(update(ID_GRID_GROUND, parts.ground.clone()));
        }
        for (slot, tile) in parts.tiles.iter().enumerate() {
            match sent.tiles.get(slot) {
                None => cmds.push(child(&tile_id(slot), tile.clone(), ORDER_TILE)),
                Some(was) if was != tile => cmds.push(update(&tile_id(slot), tile.clone())),
                Some(_) => {}
            }
        }
        // Slots past the end of a shorter page.
        for slot in parts.tiles.len()..sent.tiles.len() {
            cmds.push((
                VgeCommand::DeleteElement {
                    id: tile_id(slot),
                    by_prefix: false,
                },
                REQ_ID_NO_RESPONSE,
            ));
        }
        if sent.overlay != parts.overlay {
            cmds.push(update(ID_GRID, parts.overlay.clone()));
        }
        let now = GridSent {
            ground: parts.ground,
            tiles: parts.tiles,
            overlay: parts.overlay,
        };
        (cmds, now)
    }
}

/// A child of the grid element, in the grid's coordinates — the host
/// screen's, since the grid sits at the origin.
fn child(id: &str, commands: Vec<DrawCmd>, draw_order: i32) -> (VgeCommand, u32) {
    let (mut cmd, req) = create(id, commands, draw_order);
    if let VgeCommand::CreateElement(body) = &mut cmd {
        body.parent = Some(ID_GRID.to_string());
    }
    (cmd, req)
}

fn update(id: &str, commands: Vec<DrawCmd>) -> (VgeCommand, u32) {
    (
        VgeCommand::UpdateCommands(UpdateCommandsBody {
            id: id.to_string(),
            commands,
        }),
        REQ_ID_NO_RESPONSE,
    )
}

fn file_name(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.display().to_string())
}

/// Plural `s` for a count, for status-line messages.
fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

/// Expand `~` and make a relative path absolute against the process cwd.
/// Resolve what the user typed into a directory to visit: `~` is home,
/// an absolute path is taken as-is, and anything else is relative to
/// `base` — the directory being browsed, not the process's working
/// directory, which is wherever vfm happened to be launched from.
fn expand_path(text: &str, base: &Path) -> PathBuf {
    let text = text.trim();
    if let Some(rest) = text.strip_prefix('~') {
        if let Some(home) = std::env::var_os("HOME") {
            let mut p = PathBuf::from(home);
            let rest = rest.trim_start_matches('/');
            if !rest.is_empty() {
                p.push(rest);
            }
            return p;
        }
    }
    let p = PathBuf::from(text);
    if p.is_absolute() { p } else { base.join(p) }
}

fn help_lines() -> Vec<String> {
    [
        "vfm keybindings",
        "",
        "Navigate",
        "  h / Backspace   go to the parent directory",
        "  l / Enter       enter a directory, or open a file",
        "  i               preview the file in-app (no external program)",
        "  ← / →           previous / next entry",
        "  j / k, ↑ / ↓    down / up one row of tiles",
        "  PgUp / PgDn     one screen of tiles",
        "  g / G           first / last entry",
        "  ~               go to your home directory",
        "  click           select; click again to open",
        "",
        "Select",
        "  Space           mark the entry and step on",
        "  v / V / U       invert marks / mark all / clear marks",
        "",
        "Act on the marks (or on the entry under the cursor)",
        "  y               copy          (vfm's own clipboard)",
        "  d               cut           (vfm's own clipboard)",
        "  p               paste into this directory",
        "  Y               copy the path(s) to the system clipboard",
        "  Ctrl+Y          copy the file(s) to the system clipboard",
        "  D               delete (asks first)",
        "  r               rename",
        "  m               make a directory",
        "",
        "View",
        "  Tab             switch between the icon grid and the detail list",
        "  .               show / hide dotfiles",
        "  s               reverse the sort order",
        "  / and Esc       filter by name / clear the filter",
        "  + / -           bigger / smaller tiles (taller / shorter list rows)",
        "  Ctrl+R          re-read the directory",
        "",
        "Other",
        "  :               command palette (type to filter, Enter runs)",
        "  :open CMD       open the file with a one-off command (detached)",
        "  :open -t CMD    …run it in this terminal (editor / TUI); % = the file",
        "  :cd [PATH]      change directory; without PATH it asks for one",
        "  ?               this help",
        "  q               quit",
        "",
        "j/k or ↑/↓ scroll · q or Esc closes",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

// ─────────────────────────────────────────────────────────────────────
// Startup
// ─────────────────────────────────────────────────────────────────────

const USAGE: &str = "\
vfm — file browser with picture previews for VGE-aware terminals

usage: vfm [PATH] [options]

options:
  -a, --hidden          show dotfiles from the start
  -l, --list            start in the detail list instead of the icon grid
                        (Tab switches either way)
  -A, --accent COLOR    chrome accent (name or #rrggbb); overrides the
                        terminal's themed accent. A name (red, orange, …)
                        takes the terminal theme's own colour for it
  -c, --config PATH     config file (default: ~/.config/vfm/config.toml)
      --style NAME      style engine (flat, aero); overrides the terminal's
  -h, --help            show this help
  -V, --version         show the version and the commit it was built from
";

struct Args {
    path: PathBuf,
    hidden: bool,
    view: View,
    accent: Option<theme::AccentSpec>,
    config: Option<PathBuf>,
}

fn parse_args() -> Result<Option<Args>> {
    let mut path: Option<PathBuf> = None;
    let mut hidden = false;
    let mut view = View::Grid;
    let mut accent = None;
    let mut config = None;
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                print!("{USAGE}");
                return Ok(None);
            }
            "-V" | "--version" => {
                println!(
                    "vfm {}",
                    veter_version::long_version(env!("CARGO_PKG_VERSION"))
                );
                return Ok(None);
            }
            "-a" | "--hidden" => hidden = true,
            "--style" => {
                let v = it.next().ok_or_else(|| anyhow!("--style needs a value"))?;
                style::select(&v).map_err(|e| anyhow!(e))?;
            }
            s if s.starts_with("--style=") => {
                style::select(&s["--style=".len()..]).map_err(|e| anyhow!(e))?;
            }
            "-l" | "--list" => view = View::List,
            "-A" | "--accent" => {
                let v = it.next().ok_or_else(|| anyhow!("--accent needs a value"))?;
                accent = Some(theme::parse_accent(&v).map_err(|e| anyhow!(e))?);
            }
            s if s.starts_with("--accent=") => {
                accent = Some(
                    theme::parse_accent(&s["--accent=".len()..]).map_err(|e| anyhow!(e))?,
                );
            }
            "-c" | "--config" => {
                let v = it.next().ok_or_else(|| anyhow!("--config needs a path"))?;
                config = Some(PathBuf::from(v));
            }
            s if s.starts_with("--config=") => {
                config = Some(PathBuf::from(&s["--config=".len()..]));
            }
            s if s.starts_with('-') => bail!("unknown option: {s}"),
            s if path.is_none() => path = Some(PathBuf::from(s)),
            s => bail!("unexpected extra argument: {s}"),
        }
    }
    let path = match path {
        Some(p) => p.canonicalize().unwrap_or(p),
        None => std::env::current_dir()?,
    };
    Ok(Some(Args {
        path,
        hidden,
        view,
        accent,
        config,
    }))
}

/// Restores the terminal on the way out, however we leave.
struct TermGuard;

impl Drop for TermGuard {
    fn drop(&mut self) {
        let mut out = std::io::stdout();
        // Drop everything we created — elements *and* thumbnails —
        // then put the screen back. The images matter: they are pinned
        // (§8.0), so nothing reclaims them on our behalf, and the table
        // belongs to the session, not to this process. Leaving them
        // behind used to strand up to MAX_LIVE_THUMBS images and make the
        // *next* vfm run collide with its own predecessor's ids.
        let _ = out.write_all(&build_envelope(&[
            (
                VgeCommand::DeleteElement {
                    id: ID_PREFIX.into(),
                    by_prefix: true,
                },
                REQ_ID_NO_RESPONSE,
            ),
            (
                VgeCommand::DropImage {
                    id: ID_PREFIX.into(),
                    by_prefix: true,
                },
                REQ_ID_NO_RESPONSE,
            ),
        ]));
        let _ = out.write_all(LEAVE_UI);
        let _ = out.flush();
    }
}

/// Query the terminal's themed palette with a PRT probe
/// (portal-extension §2.1 / §10), so vfm's chrome tracks veter's theme
/// and, inside a vmux pane, that pane's nesting depth. Best-effort: a
/// terminal that does not speak PRT simply leaves vfm on its built-in
/// colours.
fn probe_host_theme(timeout: Duration) -> Option<prt_protocol::envelope::HostTheme> {
    use prt_protocol::frame::MARKER_T2C;

    let env = prt_protocol::encode::build_envelope(&[(prt_protocol::command::Command::Probe, 0)]);
    {
        let mut out = std::io::stdout();
        out.write_all(&env).ok()?;
        out.flush().ok()?;
    }

    let mut apc = prt_protocol::ApcStream::with_marker(*MARKER_T2C);
    let deadline = Instant::now() + timeout;
    let mut buf = [0u8; 4096];
    loop {
        if !poll_stdin_until(deadline).ok()? {
            return None;
        }
        let n = read_stdin(&mut buf).ok()?;
        if n == 0 {
            return None;
        }
        if let Some(payload) = apc.feed(&buf[..n]).into_payloads().next() {
            return prt_protocol::envelope::ProbeBody::from_payload(&payload)?.theme;
        }
    }
}

fn term_size() -> (u32, u32) {
    match winsize() {
        Some(ws) if ws.ws_col > 0 && ws.ws_row > 0 => (ws.ws_col as u32, ws.ws_row as u32),
        _ => (80, 24),
    }
}

fn main() -> Result<()> {
    use std::io::IsTerminal;

    // The clipboard helper is this same binary re-exec'd (see [`clip`]).
    // It owns a selection on vfm's behalf and has neither a terminal nor
    // any of vfm's arguments, so it has to be recognised before both
    // `parse_args` and the tty check below.
    if std::env::args_os().nth(1).is_some_and(|a| a == clip::SERVE_ARG) {
        std::process::exit(clip::serve_from_stdin());
    }

    let Some(args) = parse_args()? else {
        return Ok(());
    };
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        bail!("vfm must run with stdin and stdout connected to a terminal");
    }
    if !args.path.is_dir() {
        bail!("not a directory: {}", args.path.display());
    }

    // `raw` is an Option so an in-terminal open can drop it (cooked mode
    // for the child) and re-enable it afterward. `TermGuard` still does
    // the final restore regardless of how we leave.
    let mut raw = Some(RawTty::enable()?);
    let winch = install_sigwinch();
    let mut out = std::io::stdout();
    out.write_all(ENTER_UI)?;
    out.flush()?;
    let _term = TermGuard;

    drain_stale_stdin();
    let probe = run_probe(PROBE_TIMEOUT)?.ok_or_else(|| {
        anyhow!("VGE probe timed out — this terminal does not appear to support VGE")
    })?;

    // Reclaim anything a previous vfm left in this session's tables — a
    // vmux portal outlives any one run, and thumbnail ids restart from
    // `vfm.t1` every time, so a leftover would win the id and the grid
    // would draw the *previous* run's picture. `TermGuard` sweeps on the
    // way out too; this covers the run that was killed before it could.
    // Matching nothing is `Ok` (§8.2), so the first run pays nothing.
    out.write_all(&build_envelope(&[
        (
            VgeCommand::DeleteElement {
                id: ID_PREFIX.into(),
                by_prefix: true,
            },
            REQ_ID_NO_RESPONSE,
        ),
        (
            VgeCommand::DropImage {
                id: ID_PREFIX.into(),
                by_prefix: true,
            },
            REQ_ID_NO_RESPONSE,
        ),
    ]))?;
    out.flush()?;

    // The CLI accent overrides the host's, but never its surfaces and
    // text — those describe the terminal vfm is drawing on, not which
    // colour its chrome should be.
    let host = probe_host_theme(PROBE_TIMEOUT);
    if let Some(host) = &host {
        theme::adopt_host_theme(host);
    }
    if let Some(spec) = args.accent {
        theme::set_cli_accent(spec);
    }

    let config = match args.config {
        Some(p) => Config::load(&p),
        None => config::config_path()
            .map(|p| Config::load(&p))
            .unwrap_or_default(),
    };

    let (cols, rows) = term_size();
    let opts = ListOpts {
        show_hidden: args.hidden,
        ..ListOpts::default()
    };
    let mut app = App::new(
        args.path,
        opts,
        args.view,
        config,
        cols,
        rows,
        probe.cell_pixel_width.max(1) as f32,
        probe.cell_pixel_height.max(1) as f32,
    );
    app.encoding = choose_encoding(probe.supported_image_encodings, is_ssh_session(), 82.0);

    let mut parser = InputParser::disambiguated();
    let mut buf = [0u8; 4096];
    while !app.quit {
        let deadline = Instant::now() + FRAME_DT;
        let mut events = Vec::new();
        while poll_stdin_until(deadline)? {
            let n = read_stdin(&mut buf)?;
            if n == 0 {
                app.quit = true;
                break;
            }
            events.extend(parser.feed(&buf[..n]));
        }
        events.extend(parser.flush());
        for ev in events {
            app.on_event(ev);
            if app.quit {
                break;
            }
        }
        // Anything the App wants written verbatim (OSC 52 clipboard
        // writes). Goes out before the frame's VGE so a copy lands even
        // if this turns out to be the last frame.
        if !app.pending_out.is_empty() {
            let bytes = std::mem::take(&mut app.pending_out);
            out.write_all(&bytes)?;
            out.flush()?;
        }

        if take_sigwinch(winch) {
            let (cols, rows) = term_size();
            app.resize(cols, rows);
        }
        app.pump_ops();
        app.expire_message();
        app.pump_thumbnails(&mut out)?;
        app.render(&mut out)?;

        if let Some(open) = app.pending_open.take() {
            perform_open(&mut app, &mut raw, &mut out, &mut parser, open)?;
        }
    }
    Ok(())
}

/// The escape block that sets vfm's screen up: alt screen, the kitty
/// keyboard flag, hidden cursor, clear+home, button-event mouse
/// tracking (?1002) in SGR encoding (?1006) — the same set
/// vplay/vdraw use.
///
/// `CSI > 1 u` sits *after* `?1049h` deliberately: the flag stack is
/// per screen, so a push before the swap lands on the shell's screen
/// instead of ours — leaving the flag behind us and vfm itself still
/// on legacy encodings. [`LEAVE_UI`] pops it before swapping back, and
/// `the_ui_strings_bracket_the_keyboard_flag` pins both orderings.
const ENTER_UI: &[u8] =
    b"\x1b[?1049h\x1b[>1u\x1b[?25l\x1b[2J\x1b[H\x1b[?1002h\x1b[?1006h";
/// Its inverse: keyboard flag popped, mouse off, cursor on, leave alt
/// screen. The VGE cleanup is a separate envelope the caller writes.
///
/// The pop is not housekeeping. A screen's flag stack outlives the
/// process that pushed onto it, so leaving without popping hands the
/// flag to whatever alt-screen program runs next in this pane — which
/// may be one that reads only legacy control bytes.
const LEAVE_UI: &[u8] = b"\x1b[<u\x1b[?1002l\x1b[?1006l\x1b[?25h\x1b[?1049l";

/// Run a resolved open. Detached opens just spawn and return; an
/// in-terminal open suspends vfm's whole UI (VGE cleared, alt screen and
/// raw mode dropped so the child owns the tty), waits, then restores and
/// forces a full repaint. Only elements are wiped, so the pinned
/// thumbnails (Manual retention) are still there and the rebuilt grid
/// re-references them cleanly.
fn perform_open(
    app: &mut App,
    raw: &mut Option<RawTty>,
    out: &mut std::io::Stdout,
    parser: &mut InputParser,
    open: ResolvedOpen,
) -> Result<()> {
    if !open.terminal {
        if let Err(e) = open::spawn_detached(&open.command) {
            app.warn(format!("open failed: {e}"));
        }
        return Ok(());
    }

    // Suspend: hand a clean, cooked terminal to the child. Elements
    // only — the thumbnail cache has to be there when we resume.
    out.write_all(&build_envelope(&[(
        VgeCommand::DeleteElement {
            id: ID_PREFIX.into(),
            by_prefix: true,
        },
        REQ_ID_NO_RESPONSE,
    )]))?;
    out.write_all(LEAVE_UI)?;
    out.flush()?;
    *raw = None; // restore cooked mode

    let status = open::run_in_terminal(&open.command);

    // Resume: raw mode, our screen, and a full rebuild.
    *raw = Some(RawTty::enable()?);
    out.write_all(ENTER_UI)?;
    out.flush()?;
    drain_stale_stdin();
    *parser = InputParser::disambiguated();
    let (cols, rows) = term_size();
    app.resize(cols, rows);
    app.needs_rebuild = true;
    match status {
        Ok(s) if !s.success() => app.warn(format!("exited with status {s}")),
        Err(e) => app.warn(format!("open failed: {e}")),
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The push has to land on the screen it belongs to and come off
    /// again. Both orderings are easy to break by editing the literal
    /// — and neither failure is visible on screen — so they are pinned
    /// here rather than only described in the doc comments.
    #[test]
    fn the_ui_strings_bracket_the_keyboard_flag() {
        fn at(hay: &[u8], needle: &[u8]) -> usize {
            hay.windows(needle.len())
                .position(|w| w == needle)
                .unwrap_or_else(|| panic!("{needle:?} missing"))
        }
        assert!(
            at(ENTER_UI, b"\x1b[?1049h") < at(ENTER_UI, vge_render::keys::PUSH_DISAMBIGUATE),
            "the push must follow ?1049h, or it lands on the shell's screen"
        );
        assert!(
            at(LEAVE_UI, vge_render::keys::POP) < at(LEAVE_UI, b"\x1b[?1049l"),
            "the pop must precede ?1049l, or it pops the shell's stack"
        );
    }

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("vfm-app-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn app_in(dir: &Path) -> App {
        App::new(
            dir.to_path_buf(),
            ListOpts::default(),
            View::Grid,
            Config::default(),
            120,
            40,
            9.0,
            20.0,
        )
    }

    #[test]
    fn every_palette_command_has_a_unique_name() {
        let mut names: Vec<&str> = COMMANDS.iter().map(|(n, _, _)| *n).collect();
        names.sort_unstable();
        let mut dedup = names.clone();
        dedup.dedup();
        assert_eq!(names, dedup);
    }

    #[test]
    fn navigation_remembers_the_cursor_per_directory() {
        let d = tmpdir("memory");
        std::fs::create_dir(d.join("a")).unwrap();
        std::fs::create_dir(d.join("b")).unwrap();
        std::fs::write(d.join("b/inner.txt"), b"x").unwrap();

        let mut app = app_in(&d);
        assert_eq!(app.entries.len(), 2);
        app.move_cursor(1);
        assert_eq!(app.current().unwrap().name, "b");
        app.activate(); // into b/
        assert_eq!(app.cwd, d.join("b"));
        app.go_parent();
        assert_eq!(app.cwd, d);
        assert_eq!(app.current().unwrap().name, "b", "cursor restored");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn going_up_selects_the_directory_we_came_from() {
        let d = tmpdir("upsel");
        std::fs::create_dir_all(d.join("sub/deeper")).unwrap();
        let mut app = app_in(&d.join("sub/deeper"));
        app.go_parent();
        assert_eq!(app.cwd, d.join("sub"));
        assert_eq!(app.current().unwrap().name, "deeper");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn ancestor_columns_track_the_path() {
        let d = tmpdir("cols");
        std::fs::create_dir_all(d.join("one/two")).unwrap();
        let app = app_in(&d.join("one/two"));
        assert_eq!(app.columns.len(), 2);
        // The innermost column is the immediate parent, and it points at
        // the directory we are in.
        let inner = app.columns.last().unwrap();
        assert_eq!(inner.path, d.join("one"));
        assert_eq!(inner.entries[inner.selected.unwrap()].name, "two");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn marks_drive_operations_and_fall_back_to_the_cursor() {
        let d = tmpdir("marks");
        std::fs::write(d.join("a.txt"), b"a").unwrap();
        std::fs::write(d.join("b.txt"), b"b").unwrap();
        let mut app = app_in(&d);

        assert_eq!(app.targets().len(), 1, "just the cursor");
        app.on_event(Event::Key(' ')); // mark a.txt, step to b.txt
        assert_eq!(app.marks.len(), 1);
        app.on_event(Event::Key(' ')); // mark b.txt
        assert_eq!(app.targets().len(), 2);
        app.run_cmd(Cmd::MarkClear);
        assert_eq!(app.targets().len(), 1);
        std::fs::remove_dir_all(&d).unwrap();
    }

    // Note: there is deliberately no test that runs `Cmd::SysCopy`. On a
    // developer's machine it would spawn a real clipboard helper and
    // take over their actual selection. Its text fallback is exercised
    // below through the shared `queue_path_copy`.
    #[test]
    fn copy_path_queues_one_osc52_write_for_every_target() {
        let d = tmpdir("copypath");
        std::fs::write(d.join("a.txt"), b"a").unwrap();
        std::fs::write(d.join("b.txt"), b"b").unwrap();
        let mut app = app_in(&d);

        // Cursor only.
        app.on_event(Event::Key('Y'));
        let expected = clip::osc52_set(&format!("{}\n", d.join("a.txt").display()));
        assert_eq!(app.pending_out, expected);

        // Both marks, in listing order, in one write.
        app.pending_out.clear();
        app.run_cmd(Cmd::MarkAll);
        app.on_event(Event::Key('Y'));
        let expected = clip::osc52_set(&format!(
            "{}\n{}\n",
            d.join("a.txt").display(),
            d.join("b.txt").display()
        ));
        assert_eq!(app.pending_out, expected);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn copy_path_leaves_vfms_own_clipboard_alone() {
        // The two clipboards are separate: `Y` must not disturb what `y`
        // put aside, and `p` must still paste the latter.
        let d = tmpdir("twoclips");
        std::fs::write(d.join("a.txt"), b"a").unwrap();
        let mut app = app_in(&d);

        app.run_cmd(Cmd::Copy);
        assert_eq!(app.clipboard, vec![d.join("a.txt")]);
        app.run_cmd(Cmd::CopyPath);
        assert_eq!(app.clipboard, vec![d.join("a.txt")], "y's clipboard moved");
        assert_eq!(app.clip_mode, ClipMode::Copy);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn delete_asks_before_doing_anything() {
        let d = tmpdir("confirm");
        std::fs::write(d.join("a.txt"), b"a").unwrap();
        let mut app = app_in(&d);
        app.run_cmd(Cmd::Delete);
        assert!(matches!(app.mode, Mode::Confirm { .. }));
        app.on_event(Event::Key('n'));
        assert!(matches!(app.mode, Mode::Normal));
        assert!(d.join("a.txt").exists(), "cancelling touches nothing");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn the_filter_prompt_narrows_the_listing_as_it_is_typed() {
        let d = tmpdir("filter");
        std::fs::write(d.join("photo.png"), b"a").unwrap();
        std::fs::write(d.join("notes.txt"), b"b").unwrap();
        let mut app = app_in(&d);
        app.run_cmd(Cmd::Filter);
        for c in "photo".chars() {
            app.on_event(Event::Key(c));
        }
        assert_eq!(app.entries.len(), 1);
        app.on_event(Event::Escape);
        assert_eq!(app.entries.len(), 2, "cancelling restores the listing");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn hidden_files_toggle() {
        let d = tmpdir("hidden");
        std::fs::write(d.join(".rc"), b"a").unwrap();
        std::fs::write(d.join("visible"), b"b").unwrap();
        let mut app = app_in(&d);
        assert_eq!(app.entries.len(), 1);
        app.run_cmd(Cmd::ToggleHidden);
        assert_eq!(app.entries.len(), 2);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn the_cursor_never_leaves_the_listing() {
        let d = tmpdir("clamp");
        for i in 0..3 {
            std::fs::write(d.join(format!("f{i}")), b"x").unwrap();
        }
        let mut app = app_in(&d);
        app.move_cursor(-10);
        assert_eq!(app.cursor, 0);
        app.move_cursor(1000);
        assert_eq!(app.cursor, 2);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn an_empty_directory_has_no_targets_and_does_not_panic() {
        let d = tmpdir("empty");
        let mut app = app_in(&d);
        assert!(app.entries.is_empty());
        assert!(app.targets().is_empty());
        app.move_cursor(1);
        app.activate();
        app.run_cmd(Cmd::Delete);
        assert!(matches!(app.mode, Mode::Normal), "nothing to confirm");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn i_opens_the_preview_overlay_and_it_scrolls() {
        let d = tmpdir("preview");
        std::fs::write(d.join("a.txt"), "line\n".repeat(200)).unwrap();
        let mut app = app_in(&d);
        app.on_event(Event::Key('i'));
        assert!(matches!(app.mode, Mode::Overlay { .. }));
        app.on_event(Event::Key('j'));
        let Mode::Overlay { offset, .. } = &app.mode else {
            panic!("still an overlay");
        };
        assert_eq!(*offset, 1);
        app.on_event(Event::Key('q'));
        assert!(matches!(app.mode, Mode::Normal));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn enter_on_a_file_queues_an_open_not_a_preview() {
        let d = tmpdir("open");
        std::fs::write(d.join("a.txt"), b"x").unwrap();
        let mut app = app_in(&d);
        app.on_event(Event::Enter);
        assert!(matches!(app.mode, Mode::Normal), "no overlay");
        let open = app.pending_open.take().expect("an open was queued");
        // Default text handler runs $EDITOR/vi on the shell-quoted path;
        // don't assert the editor name (a sibling test mutates $EDITOR).
        assert!(open.command.ends_with("a.txt'"), "{}", open.command);
        assert!(open.terminal, "an editor runs in this terminal");
    }

    #[test]
    fn palette_open_with_a_one_off_command() {
        let d = tmpdir("open-with");
        std::fs::write(d.join("a.bin"), b"x").unwrap();
        let mut app = app_in(&d);

        // `:open mpv` → detached one-off on the file.
        app.open_with_args(&["mpv".into()]);
        let o = app.pending_open.take().unwrap();
        assert!(o.command.ends_with("a.bin'") && o.command.starts_with("mpv "));
        assert!(!o.terminal);

        // `:open -t vim` → in-terminal one-off.
        app.open_with_args(&["-t".into(), "vim".into()]);
        let o = app.pending_open.take().unwrap();
        assert!(o.command.starts_with("vim "));
        assert!(o.terminal);

        // An explicit `%` is honoured, extra args preserved.
        app.open_with_args(&["feh".into(), "--".into(), "%".into()]);
        let o = app.pending_open.take().unwrap();
        assert!(o.command.starts_with("feh -- '") && o.command.ends_with("a.bin'"));

        // `:open` with no args falls back to the config (binary → xdg-open).
        app.open_with_args(&[]);
        let o = app.pending_open.take().unwrap();
        assert!(o.command.starts_with("xdg-open "));

        // `-t` with nothing after it is a no-op with a warning.
        app.open_with_args(&["-t".into()]);
        assert!(app.pending_open.is_none());
        assert!(app.message.as_ref().unwrap().1, "warned");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn enter_on_a_directory_navigates_and_queues_nothing() {
        let d = tmpdir("open-dir");
        std::fs::create_dir(d.join("sub")).unwrap();
        let mut app = app_in(&d);
        app.on_event(Event::Enter); // cursor is on `sub`
        assert_eq!(app.cwd, d.join("sub"));
        assert!(app.pending_open.is_none());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn the_palette_runs_the_command_it_committed() {
        let d = tmpdir("palette");
        std::fs::write(d.join(".rc"), b"x").unwrap();
        let mut app = app_in(&d);
        app.on_event(Event::Key(':'));
        assert!(matches!(app.mode, Mode::Palette(_)));
        for c in "toggle-hidden".chars() {
            app.on_event(Event::Key(c));
        }
        app.on_event(Event::Enter);
        assert!(matches!(app.mode, Mode::Normal));
        assert!(app.opts.show_hidden);
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// Type `text` into the palette and commit it.
    fn palette(app: &mut App, text: &str) {
        app.on_event(Event::Key(':'));
        for c in text.chars() {
            app.on_event(Event::Key(c));
        }
        app.on_event(Event::Enter);
    }

    #[test]
    fn cd_with_a_path_argument_goes_straight_there() {
        let d = tmpdir("cd-arg");
        // A directory whose name has a space: the path must survive as
        // one argument rather than being tokenised.
        let target = d.join("My Pictures");
        std::fs::create_dir_all(&target).unwrap();
        let mut app = app_in(&d);

        palette(&mut app, "cd My Pictures");
        assert!(matches!(app.mode, Mode::Normal), "no prompt when a path is given");
        assert_eq!(app.cwd, target);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn cd_resolves_a_relative_path_against_the_browsed_directory() {
        // Not the process's working directory, which is wherever vfm was
        // launched from and has nothing to do with what is on screen.
        let d = tmpdir("cd-rel");
        std::fs::create_dir_all(d.join("inner/deeper")).unwrap();
        let mut app = app_in(&d);
        palette(&mut app, "cd inner");
        assert_eq!(app.cwd, d.join("inner"));
        palette(&mut app, "cd deeper");
        assert_eq!(app.cwd, d.join("inner/deeper"), "relative to where we now are");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn bare_cd_asks_for_a_path() {
        let d = tmpdir("cd-bare");
        let mut app = app_in(&d);
        palette(&mut app, "cd");
        assert!(
            matches!(app.mode, Mode::Prompt { kind: PromptKind::Cd, .. }),
            "bare :cd opens the prompt"
        );
        assert_eq!(app.cwd, d, "and goes nowhere until it is answered");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn cd_to_a_non_directory_reports_instead_of_moving() {
        let d = tmpdir("cd-bad");
        std::fs::write(d.join("file.txt"), b"x").unwrap();
        let mut app = app_in(&d);
        palette(&mut app, "cd file.txt");
        assert_eq!(app.cwd, d);
        assert!(app.message.as_ref().unwrap().1, "reported as a failure");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_click_selects_and_a_second_click_opens() {
        let d = tmpdir("click");
        std::fs::create_dir(d.join("sub")).unwrap();
        std::fs::write(d.join("z.txt"), b"x").unwrap();
        let mut app = app_in(&d);
        // Tile 1 is z.txt — directories sort first.
        let (x, y) = app.layout.tile_origin(1, 0);
        let click = Event::MouseDown {
            button: Button::Left,
            col: x as u16,
            row: y as u16,
        };
        app.on_event(click.clone());
        assert_eq!(app.cursor, 1);
        app.on_event(click);
        assert!(app.pending_open.is_some(), "second click queued an open");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn clicking_a_sibling_in_an_ancestor_column_navigates_into_it() {
        let d = tmpdir("ancestor-click");
        // cwd = d/one; the parent column (d) lists `one`, `sib`, `zzz`.
        std::fs::create_dir_all(d.join("one")).unwrap();
        std::fs::create_dir(d.join("sib")).unwrap();
        std::fs::write(d.join("zzz.txt"), b"x").unwrap();
        let mut app = app_in(&d.join("one"));

        let (i, idx) = app
            .columns
            .iter()
            .enumerate()
            .find_map(|(i, c)| {
                c.entries
                    .iter()
                    .position(|e| e.name == "sib")
                    .map(|idx| (i, idx))
            })
            .expect("`sib` is listed in an ancestor column");
        let area = app.layout.ancestors[i];
        // Find the on-screen cell whose hit-test resolves to `sib`'s row,
        // then click it — exercising the same geometry the handler uses.
        let cell = (0..app.rows)
            .find(|cell| {
                render::column_row_at(
                    area,
                    app.columns[i].entries.len(),
                    app.columns[i].selected,
                    *cell as f32,
                ) == Some(idx)
            })
            .expect("`sib`'s row is on screen");

        app.on_event(Event::MouseDown {
            button: Button::Left,
            col: area.x as u16,
            row: cell as u16,
        });
        assert_eq!(app.cwd, d.join("sib"), "clicked into the sibling, not up to its parent");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn zoom_stays_within_the_available_tile_sizes() {
        let d = tmpdir("zoom");
        let mut app = app_in(&d);
        for _ in 0..10 {
            app.run_cmd(Cmd::ZoomIn);
        }
        assert_eq!(app.zoom(), View::Grid.zoom_steps().len() - 1);
        for _ in 0..10 {
            app.run_cmd(Cmd::ZoomOut);
        }
        assert_eq!(app.zoom(), 0);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn tab_swaps_the_layout_and_each_view_keeps_its_own_zoom() {
        let d = tmpdir("view");
        for i in 0..40 {
            std::fs::write(d.join(format!("f{i:02}.txt")), b"x").unwrap();
        }
        let mut app = app_in(&d);
        assert_eq!(app.layout.view, View::Grid);
        assert!(app.layout.grid_cols > 1);

        app.run_cmd(Cmd::ZoomIn); // grid: step 1 → 2
        app.on_event(Event::Tab);
        assert_eq!(app.layout.view, View::List);
        assert_eq!(app.layout.grid_cols, 1, "the list is one entry per row");
        assert_eq!(app.zoom(), View::List.default_zoom(), "the list has its own step");

        app.run_cmd(Cmd::ZoomIn); // list: step 0 → 1
        app.on_event(Event::Tab);
        assert_eq!(app.layout.view, View::Grid);
        assert_eq!(app.zoom(), 2, "the grid is back where it was");
        app.on_event(Event::Tab);
        assert_eq!(app.zoom(), 1, "and so is the list");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn switching_view_keeps_the_cursor_and_scrolls_it_into_sight() {
        let d = tmpdir("view-cursor");
        for i in 0..200 {
            std::fs::write(d.join(format!("f{i:03}.txt")), b"x").unwrap();
        }
        let mut app = app_in(&d);
        app.cursor_to(150);
        let name = app.current().unwrap().name.clone();
        app.on_event(Event::Tab);
        assert_eq!(app.current().unwrap().name, name, "same entry under the cursor");
        assert!(app.visible_range().contains(&150), "and it is on screen");
        // A click on the row it now occupies is a no-op on the cursor.
        let row = 150 - app.scroll_row;
        let (x, y) = app.layout.tile_origin(150, app.scroll_row);
        assert_eq!(app.layout.tile_at(x + 1.0, y, app.scroll_row, 200), Some(150));
        assert!(row < app.layout.grid_rows);
        std::fs::remove_dir_all(&d).unwrap();
    }

    fn grid_ops(app: &mut App) -> Vec<String> {
        let (cmds, sent) = GridSent::diff(app.grid_sent.take(), app.grid_parts());
        app.grid_sent = Some(sent);
        cmds.iter()
            .map(|(c, _)| match c {
                VgeCommand::CreateElement(b) => format!("create {}", b.id),
                VgeCommand::UpdateCommands(b) => format!("update {}", b.id),
                VgeCommand::DeleteElement { id, .. } => format!("delete {id}"),
                other => format!("{other:?}"),
            })
            .collect()
    }

    /// A cursor step repaints the tile it left and the one it landed on,
    /// nothing else; a scroll repaints the slots whose entry changed; a
    /// shorter page drops the slots it no longer fills.
    #[test]
    fn the_grid_sends_only_the_tiles_that_changed() {
        let d = tmpdir("grid-diff");
        for i in 0..200 {
            std::fs::write(d.join(format!("f{i:03}.txt")), b"x").unwrap();
        }
        let mut app = app_in(&d);
        let first = grid_ops(&mut app);
        assert_eq!(first[0], "create vfm.grid.ground");
        let page = first
            .iter()
            .filter(|o| o.starts_with("create vfm.grid.t"))
            .count();
        assert!(page > 2, "a page of tiles");

        assert!(grid_ops(&mut app).is_empty(), "nothing changed");

        app.move_cursor(1);
        assert_eq!(
            grid_ops(&mut app),
            ["update vfm.grid.t0", "update vfm.grid.t1"]
        );

        app.cursor_to(199);
        let scrolled = grid_ops(&mut app);
        assert!(scrolled.iter().all(|o| !o.starts_with("create")));
        assert!(scrolled.len() > 2, "a scroll repaints the page");

        let sub = d.join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("only.txt"), b"x").unwrap();
        app.cd(sub);
        let short = grid_ops(&mut app);
        assert!(short.contains(&"update vfm.grid.t0".to_string()));
        assert!(short.contains(&"delete vfm.grid.t1".to_string()));
        assert_eq!(app.grid_sent.as_ref().unwrap().tiles.len(), 1);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn rename_rejects_a_name_with_a_slash() {
        let d = tmpdir("rename");
        std::fs::write(d.join("a.txt"), b"x").unwrap();
        let mut app = app_in(&d);
        app.commit_prompt(PromptKind::Rename, "sub/a.txt".into());
        assert!(app.message.as_ref().unwrap().1, "reported as a failure");
        assert!(d.join("a.txt").exists());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_resize_relayouts_and_repaints_in_place() {
        let d = tmpdir("resize");
        let mut app = app_in(&d);
        app.needs_rebuild = false; // past the one-time startup build
        app.dirty = Dirty::default();
        app.resize(80, 24);
        assert_eq!(app.layout.cols, 80);
        // No recreate — the panes (and any pinned thumbnails) survive; a
        // resize is just fresh command lists for the existing elements.
        assert!(!app.needs_rebuild);
        assert!(app.dirty.bg && app.dirty.grid && app.dirty.columns);
        std::fs::remove_dir_all(&d).unwrap();
    }
}
