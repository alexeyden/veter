// Modules live in the library face (see `src/lib.rs`); the binary
// re-imports them for in-file references. vsd and other workspace
// crates pull the same code through `veter::*`.
use veter::{clipboard, handoff, hints, prt, pty, renderer, search, ses, vft, vge, vss};

mod config;
mod jump_open;
use config::{HostAction, SearchAction, SelectionAction};
use vge_protocol::jump::ActivationMode;

use std::collections::HashSet;
use std::io::Read;
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use femtovg::{Canvas, Color, renderer::OpenGl};
use glutin::config::ConfigTemplateBuilder;
use glutin::context::{ContextAttributesBuilder, PossiblyCurrentContext};
use glutin::display::GetGlDisplay;
use glutin::prelude::*;
use glutin::surface::{SurfaceAttributesBuilder, WindowSurface};
use glutin_winit::DisplayBuilder;
use raw_window_handle::HasWindowHandle;
use winit::application::ApplicationHandler;
use winit::event::{ElementState, MouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, ModifiersState, NamedKey};
use winit::window::{Icon, Window, WindowAttributes, WindowId};

/// PNG-encoded window icon, rasterised from `assets/veter.svg`.
/// Decoded once at window creation; failure is non-fatal (the platform
/// just falls back to its default icon). Also note that on Wayland the
/// per-window icon protocol doesn't exist — the compositor resolves the
/// title-bar icon from the window's app_id matching `veter.desktop`,
/// which is set via the platform-Wayland `with_name` extension below.
const WINDOW_ICON_PNG: &[u8] = include_bytes!("../../assets/icons/128x128/veter.png");

/// Application name in the window title. A child that announces a title
/// (OSC 0/2) is shown as `"<child title> — Veter"`, the way Konsole
/// shows its active tab; with no title it's just this.
const APP_NAME: &str = "Veter";

/// Cap on a child-supplied title, in characters. Long enough for a path
/// plus a command, short enough that a program spewing a kilobyte into
/// OSC 2 doesn't reach the compositor.
const MAX_TITLE_CHARS: usize = 256;

/// Clean a child-supplied window title: drop control characters (a
/// title lands in the compositor's UI, not a terminal grid) and clamp
/// the length. An all-control or empty title comes back empty, which
/// the caller reads as "no title".
fn sanitize_window_title(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_control())
        .take(MAX_TITLE_CHARS)
        .collect::<String>()
        .trim()
        .to_string()
}

/// The full window title for a child-announced `title`.
fn window_title_for(title: &str) -> String {
    if title.is_empty() {
        APP_NAME.to_string()
    } else {
        format!("{title} — {APP_NAME}")
    }
}

/// Run a user-defined selection command (`config.selection_commands`) on
/// the selected `selection` text. The command runs via `$SHELL -c`, with
/// the selection exported as `$VETER_SELECTION` and passed as positional
/// `$1` (so `xdg-open "$1"` and `xdg-open "$VETER_SELECTION"` both work).
///
/// `kind` is what the overlay's hint mode recognised the text as, when
/// the selection came from a hint label — exported as `$VETER_HINT_KIND`
/// (empty for a selection made any other way). It is what lets a single
/// binding do the right thing for both halves of the feature:
///
/// ```toml
/// command = 'case "$VETER_HINT_KIND" in path) $EDITOR "$1";; *) xdg-open "$1";; esac'
/// ```
///
/// Fire-and-forget: the child is detached into its own session
/// (`setsid`) with null stdio so a browser/`xdg-open` outlives veter and
/// isn't hit by terminal signals; a short reaper thread waits on it so it
/// doesn't linger as a zombie. Never blocks the UI thread.
fn run_selection_command(command: &str, selection: &str, kind: Option<hints::HintKind>) {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string());
    let mut cmd = Command::new(shell);
    cmd.arg("-c")
        .arg(command)
        // `$0` = "veter-selection", `$1` / `"$@"` = the selection text.
        .arg("veter-selection")
        .arg(selection)
        .env("VETER_SELECTION", selection)
        .env("VETER_HINT_KIND", kind.map(|k| k.name()).unwrap_or(""))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // Expose this exact veter binary so commands can run `veter -e …`
    // (e.g. edit-then-open) even when it isn't on the launcher's PATH.
    if let Ok(exe) = std::env::current_exe() {
        cmd.env("VETER_EXE", exe);
    }
    // SAFETY: setsid() is async-signal-safe and touches no shared state.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    match cmd.spawn() {
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Err(e) => eprintln!("veter: selection command failed to spawn: {e}"),
    }
}

fn load_window_icon() -> Option<Icon> {
    let img = image::load_from_memory(WINDOW_ICON_PNG).ok()?.into_rgba8();
    let (w, h) = img.dimensions();
    Icon::from_rgba(img.into_raw(), w, h).ok()
}

/// Which vt100 grid a selection belongs to. The host's vt100 is one
/// option; the rest are portals identified by their full path of IDs
/// from the host root down to the leaf, so a selection in a nested
/// portal still resolves uniquely.
#[derive(Clone, Debug, PartialEq, Eq)]
enum SelectionTarget {
    Host,
    Portal(Vec<String>),
}

/// One end-cap of a mouse selection. Anchor/head are stored in
/// **absolute scrollback line coords of the target's vt100** (same
/// units as that engine's `top_of_live_screen`), so the highlight
/// stays pinned to text as the viewport scrolls under it.
#[derive(Clone, Debug)]
struct Selection {
    target: SelectionTarget,
    anchor_line: i64,
    anchor_col: u16,
    head_line: i64,
    head_col: u16,
    /// True while the user is still holding the mouse button. Cleared
    /// on release; the selection itself stays (e.g. for middle-click
    /// paste) until a click or Ctrl+Shift+C clears it.
    dragging: bool,
    /// Smart pane select. When `Some((left, right))`, this is an
    /// ordinary stream selection clipped to columns `[left, right]` —
    /// the head still tracks the pointer, but its column is clamped to
    /// these bounds and middle-row spans are clipped to them too, so
    /// the highlight stays inside the pane (tmux split, opencode side
    /// panel, …) detected at drag-start (Shift+Alt) instead of
    /// bleeding across borders.
    block_cols: Option<(u16, u16)>,
    /// What the overlay's hint mode recognised this text as, when the
    /// selection came from a hint label. Reaches a
    /// `[[selection_commands]]` command as `$VETER_HINT_KIND`, so one
    /// binding can open a URL and edit a path. `None` for every other way
    /// a selection is made — carried on the selection itself rather than
    /// beside it precisely so it can't outlive the text it describes.
    hint_kind: Option<hints::HintKind>,
}

impl Selection {
    fn is_empty(&self) -> bool {
        (self.anchor_line, self.anchor_col) == (self.head_line, self.head_col)
    }

    fn normalized(&self) -> ((i64, u16), (i64, u16)) {
        let a = (self.anchor_line, self.anchor_col);
        let b = (self.head_line, self.head_col);
        if a <= b { (a, b) } else { (b, a) }
    }
}

/// A VGE text run resolved out of the pick index and validated against
/// live element state — what a press needs to anchor a selection:
/// where the run lives, which point under the pointer maps into its
/// local space, and nothing else. The byte offset comes from the
/// boundaries the draw itself measured (`PickList::insert_offset`),
/// not from a second layout pass that could drift from what was
/// painted.
struct VgeRunHit {
    path: Vec<String>,
    item: vge::pick::PickItem,
    /// Pointer position mapped into the run's own pre-transform space.
    local_x: f32,
}

/// Borrowed snapshot of a portal-tree walk: the leaf portal targeted
/// by a selection plus its pixel origin in canvas coords. Used for
/// hit-testing and pointer→cell projection during a drag.
struct PortalTargetInfo<'a> {
    /// The view: origin, anchor, and its own scroll offset.
    portal: &'a prt::Portal,
    /// The buffer it shows. Separate because two forked views resolve
    /// to the same content at different origins and offsets.
    content: &'a prt::PortalContent,
    origin_x_px: f32,
    origin_y_px: f32,
}

/// Walk the portal tree along `path`, returning the leaf portal and
/// its pixel origin. Mirrors the origin math in
/// `prt::render::render_portal_at` so the visible region used by
/// rendering and hit-testing always agrees.
fn resolve_portal_target<'a, CB: vt100::Callbacks>(
    prt: &'a prt::PrtEngine,
    parser: &vt100::Parser<CB>,
    cell_w: f32,
    cell_h: f32,
    path: &[String],
) -> Option<PortalTargetInfo<'a>> {
    if path.is_empty() {
        return None;
    }
    let mut origin_x = 0.0_f32;
    let mut origin_y = 0.0_f32;
    let mut parent_top = prt.top_of_live_screen();
    let mut parent_scrollback = parser.screen().scrollback();
    let mut current_set = prt.state.current();
    let mut last: Option<(&prt::Portal, &prt::PortalContent)> = None;

    for id in path {
        let portal = current_set.portals.get(id)?;
        let content = current_set.contents.get(&portal.content)?;
        let visible_top = parent_top - parent_scrollback as i64;
        let row_f = match portal.anchor {
            prt::PortalAnchor::Live { origin_y: oy } => oy as f32,
            prt::PortalAnchor::Scrollback { anchor_line } => (anchor_line - visible_top) as f32,
        };
        origin_x += portal.origin_x as f32 * cell_w;
        origin_y += row_f * cell_h;

        last = Some((portal, content));
        parent_top = content.children.top_of_live_screen();
        // This view's offset, not the buffer's — the buffer never moves.
        parent_scrollback = portal.view_offset(content);
        current_set = content.children.state.current();
    }
    last.map(|(p, c)| PortalTargetInfo {
        portal: p,
        content: c,
        origin_x_px: origin_x,
        origin_y_px: origin_y,
    })
}

/// Like `resolve_portal_target` but returns an exclusive borrow so the
/// caller can mutate the leaf portal's vt100 (used by selection-text
/// extraction, which temporarily moves scrollback). Recurses to satisfy
/// the borrow checker — each step only borrows the field it descends
/// into.
fn resolve_portal_target_mut<'a>(
    prt: &'a mut prt::PrtEngine,
    path: &[String],
) -> Option<&'a mut prt::PortalContent> {
    descend_portal_set_mut(prt.state.current_mut(), path)
}

/// Lightweight check that every id along `path` still exists in the
/// engine. Used to drop a selection whose target portal was destroyed
/// (DeletePortal, RIS/DECSTR, scrollback eviction, alt-screen swap)
/// while the selection was still active.
fn portal_path_exists(prt: &prt::PrtEngine, path: &[String]) -> bool {
    if path.is_empty() {
        return false;
    }
    let mut current_set = prt.state.current();
    for id in path {
        let Some(content) = current_set.content(id) else {
            return false;
        };
        current_set = content.children.state.current();
    }
    true
}

/// Shared borrow of the leaf portal's buffer at `path`. The read-only
/// twin of [`resolve_portal_target_mut`], for callers that only look at
/// the grid — search-index extraction reads history through
/// `visible_row_cells_at` rather than by moving the scroll position, so
/// it has no reason to ask for an exclusive borrow.
fn resolve_portal_content<'a>(
    prt: &'a prt::PrtEngine,
    path: &[String],
) -> Option<&'a prt::PortalContent> {
    let mut set = prt.state.current();
    for id in &path[..path.len().checked_sub(1)?] {
        set = set.content(id.as_str())?.children.state.current();
    }
    set.content(path[path.len() - 1].as_str())
}

fn descend_portal_set_mut<'a>(
    set: &'a mut prt::PortalSet,
    path: &[String],
) -> Option<&'a mut prt::PortalContent> {
    if path.is_empty() {
        return None;
    }
    let content = set.content_mut(&path[0])?;
    if path.len() == 1 {
        Some(content)
    } else {
        descend_portal_set_mut(content.children.state.current_mut(), &path[1..])
    }
}

/// Walk a selection range over `parser`'s grid, reading rows by
/// temporarily moving its scrollback offset so each absolute line
/// lands at a known visible row. Generic over the parser's callback
/// type so it works for both the host's `HostCallbacks` and a
/// portal's `PortalCallbacks` parser. `top_of_live_screen` is the
/// parser's engine-tracked anchor (host: `prt.top_of_live_screen()`;
/// portal: `portal.children.top_of_live_screen()`).
fn extract_text_from_parser<CB: vt100::Callbacks>(
    parser: &mut vt100::Parser<CB>,
    top_of_live_screen: i64,
    sel: &Selection,
) -> String {
    let (rows, cols) = parser.screen().size();
    let saved = parser.screen().scrollback();
    let ((s_line, s_col), (e_line, e_col)) = sel.normalized();
    // Smart pane select replaces the "0..cols" full-row span with the
    // detected pane bounds so middle-row content from outside the pane
    // isn't pulled in. Wrap-joining is also disabled — the host vt100's
    // wrap flag reflects the full host width, which is meaningless when
    // we're slicing a narrower pane band out of it.
    let (clip_left, clip_right_open, in_pane) = match sel.block_cols {
        Some((l, r)) => (l, r.saturating_add(1).min(cols), true),
        None => (0u16, cols, false),
    };

    let mut text = String::new();
    for line in s_line..=e_line {
        let target_scrollback = (top_of_live_screen - line).max(0) as usize;
        parser.screen_mut().set_scrollback(target_scrollback);
        let actual = parser.screen().scrollback() as i64;
        let viewport_top = top_of_live_screen - actual;
        let row_in_view = line - viewport_top;
        if row_in_view < 0 || row_in_view >= rows as i64 {
            continue;
        }
        let row = row_in_view as u16;
        let (col_start, col_end_open) = if line == s_line && line == e_line {
            (s_col, e_col.saturating_add(1).min(cols))
        } else if line == s_line {
            (s_col, clip_right_open)
        } else if line == e_line {
            (clip_left, e_col.saturating_add(1).min(cols))
        } else {
            (clip_left, clip_right_open)
        };
        let row_text = parser
            .screen()
            .contents_between(row, col_start, row, col_end_open);
        let wrapped = !in_pane && parser.screen().row_wrapped(row);
        let is_last = line == e_line;
        if is_last || wrapped {
            text.push_str(&row_text);
        } else {
            text.push_str(row_text.trim_end_matches(' '));
            text.push('\n');
        }
    }
    parser.screen_mut().set_scrollback(saved);
    text
}

/// Copy an uploaded image out as clipboard-ready straight-alpha RGBA8,
/// cropped to `roi` (a `DrawImage` `source_rect_px`, §7.5) when the
/// command samples a sub-region. `None` if the crop comes out empty.
///
/// The clamping mirrors `vge::render::ensure_image_paint` so what lands
/// on the clipboard is the region that was actually drawn, including
/// for an over-large ROI the renderer would itself have clamped.
fn crop_uploaded_image(
    img: &vge::state::UploadedImage,
    roi: Option<vge::codec::Rect>,
) -> Option<(u32, u32, Vec<u8>)> {
    use rgb::ComponentBytes;

    let (iw, ih) = (img.width, img.height);
    if iw == 0 || ih == 0 || img.pixels.is_empty() {
        return None;
    }
    let Some(r) = roi else {
        return Some((iw, ih, img.pixels.as_bytes().to_vec()));
    };
    if !(r.x.is_finite() && r.y.is_finite() && r.w.is_finite() && r.h.is_finite()) {
        return None;
    }
    // Round outward, so a sub-pixel ROI still yields the pixels it
    // touched rather than nothing at all.
    let x0 = (r.x.floor().max(0.0) as u32).min(iw);
    let y0 = (r.y.floor().max(0.0) as u32).min(ih);
    let x1 = (((r.x + r.w).ceil().max(0.0)) as u32).min(iw);
    let y1 = (((r.y + r.h).ceil().max(0.0)) as u32).min(ih);
    if x1 <= x0 || y1 <= y0 {
        return None;
    }

    let (w, h) = (x1 - x0, y1 - y0);
    let mut out = Vec::with_capacity((w * h * 4) as usize);
    for row in y0..y1 {
        let start = (row * iw + x0) as usize;
        let end = start + w as usize;
        out.extend_from_slice(img.pixels[start..end].as_bytes());
    }
    Some((w, h, out))
}

/// Word-boundary classifier. A "word" is any contiguous run of
/// non-whitespace cells, so double-click grabs paths, URLs, flags,
/// punctuation-glued identifiers, etc. — anything visually contiguous.
/// Empty cells fall through `cell_char_at` as `None` and naturally
/// stop the walk.
fn is_word_char(c: char) -> bool {
    !c.is_whitespace()
}

/// Read the character at (line, col) in `parser`'s grid, using the
/// same temporarily-move-scrollback trick as `extract_text_from_parser`
/// so any absolute line is reachable. Wide-character continuation
/// cells return the lead cell's char so a double-click anywhere on a
/// wide char treats it as one word atom.
fn cell_char_at<CB: vt100::Callbacks>(
    parser: &mut vt100::Parser<CB>,
    top_of_live_screen: i64,
    line: i64,
    col: u16,
) -> Option<char> {
    let (rows, _) = parser.screen().size();
    let target = (top_of_live_screen - line).max(0) as usize;
    parser.screen_mut().set_scrollback(target);
    let actual = parser.screen().scrollback() as i64;
    let viewport_top = top_of_live_screen - actual;
    let row_in_view = line - viewport_top;
    if row_in_view < 0 || row_in_view >= rows as i64 {
        return None;
    }
    let row = row_in_view as u16;
    let cell = parser.screen().cell(row, col)?;
    if cell.is_wide_continuation() && col > 0 {
        return parser
            .screen()
            .cell(row, col - 1)?
            .contents()
            .chars()
            .next();
    }
    cell.contents().chars().next()
}

/// Read the background color at (line, col), with the same scrollback
/// trick as `cell_char_at`. Wide continuation cells inherit the lead
/// cell's bg so the two halves don't look like a colour transition to
/// `detect_pane_cols`.
fn cell_bg_at<CB: vt100::Callbacks>(
    parser: &mut vt100::Parser<CB>,
    top_of_live_screen: i64,
    line: i64,
    col: u16,
) -> Option<vt100::Color> {
    let (rows, _) = parser.screen().size();
    let target = (top_of_live_screen - line).max(0) as usize;
    parser.screen_mut().set_scrollback(target);
    let actual = parser.screen().scrollback() as i64;
    let viewport_top = top_of_live_screen - actual;
    let row_in_view = line - viewport_top;
    if row_in_view < 0 || row_in_view >= rows as i64 {
        return None;
    }
    let row = row_in_view as u16;
    let cell = parser.screen().cell(row, col)?;
    if cell.is_wide_continuation() && col > 0 {
        return Some(parser.screen().cell(row, col - 1)?.bgcolor());
    }
    Some(cell.bgcolor())
}

/// A cell counts as a pane boundary if its glyph is a box-drawing
/// (U+2500..U+257F) or block-element (U+2580..U+259F) character. These
/// are what tmux, vmux's own chrome, and TUIs like opencode draw their
/// frames with, so walking until we hit one is a reliable way to find
/// the side of the pane the click landed in.
fn is_pane_boundary_char(c: char) -> bool {
    let code = c as u32;
    (0x2500..=0x257F).contains(&code) || (0x2580..=0x259F).contains(&code)
}

/// Detect the horizontal pane bounds for a smart block selection.
/// Starting at (line, col), walk left and right along the same row,
/// stopping on either a pane-boundary glyph or a background-colour
/// change relative to the anchor cell. The returned `(left, right)` is
/// an inclusive cell range that the drag's column extent will be
/// locked to. Returns `None` if the anchor cell can't be read at all
/// (off-screen, no cell), which leaves the caller to fall back to
/// ordinary stream selection.
fn detect_pane_cols<CB: vt100::Callbacks>(
    parser: &mut vt100::Parser<CB>,
    top_of_live_screen: i64,
    line: i64,
    col: u16,
) -> Option<(u16, u16)> {
    let (_, cols) = parser.screen().size();
    let saved = parser.screen().scrollback();
    let anchor_bg = cell_bg_at(parser, top_of_live_screen, line, col)?;
    let anchor_ch = cell_char_at(parser, top_of_live_screen, line, col);
    // Clicking *on* a border itself: collapse to that single column so
    // the user gets some visible feedback rather than a surprise full-
    // row selection.
    if anchor_ch.is_some_and(is_pane_boundary_char) {
        parser.screen_mut().set_scrollback(saved);
        return Some((col, col));
    }

    let stop = |parser: &mut vt100::Parser<CB>, probe_col: u16| -> bool {
        let ch = cell_char_at(parser, top_of_live_screen, line, probe_col);
        if ch.is_some_and(is_pane_boundary_char) {
            return true;
        }
        match cell_bg_at(parser, top_of_live_screen, line, probe_col) {
            Some(bg) => bg != anchor_bg,
            // Unreadable cell means we've fallen off the grid: stop.
            None => true,
        }
    };

    let mut left = col;
    while left > 0 {
        let probe = left - 1;
        if stop(parser, probe) {
            break;
        }
        left = probe;
    }
    let mut right = col;
    while right + 1 < cols {
        let probe = right + 1;
        if stop(parser, probe) {
            break;
        }
        right = probe;
    }

    parser.screen_mut().set_scrollback(saved);
    Some((left, right))
}

/// True if the row containing `line` has its wrap flag set, meaning
/// the next absolute line is a visual continuation of this one. Used
/// by word-boundary walking to span wrapped paragraphs.
fn row_wrapped_at<CB: vt100::Callbacks>(
    parser: &mut vt100::Parser<CB>,
    top_of_live_screen: i64,
    line: i64,
) -> bool {
    let (rows, _) = parser.screen().size();
    let target = (top_of_live_screen - line).max(0) as usize;
    parser.screen_mut().set_scrollback(target);
    let actual = parser.screen().scrollback() as i64;
    let viewport_top = top_of_live_screen - actual;
    let row_in_view = line - viewport_top;
    if row_in_view < 0 || row_in_view >= rows as i64 {
        return false;
    }
    parser.screen().row_wrapped(row_in_view as u16)
}

/// Find the (start, end) cell range of the word under (click_line,
/// click_col) in `parser`'s grid. Returns inclusive endpoints in the
/// same absolute-line coords used by `Selection`. If the click lands
/// on a non-word cell, returns `None` so the caller can leave the
/// existing selection untouched.
fn find_word_range_in_parser<CB: vt100::Callbacks>(
    parser: &mut vt100::Parser<CB>,
    top_of_live_screen: i64,
    click_line: i64,
    click_col: u16,
) -> Option<((i64, u16), (i64, u16))> {
    let (_, cols) = parser.screen().size();
    let saved = parser.screen().scrollback();

    let click_ch = cell_char_at(parser, top_of_live_screen, click_line, click_col);
    let result = match click_ch {
        Some(c) if is_word_char(c) => {
            let mut s_line = click_line;
            let mut s_col = click_col;
            loop {
                let (prev_line, prev_col) = if s_col == 0 {
                    if !row_wrapped_at(parser, top_of_live_screen, s_line - 1) {
                        break;
                    }
                    (s_line - 1, cols.saturating_sub(1))
                } else {
                    (s_line, s_col - 1)
                };
                match cell_char_at(parser, top_of_live_screen, prev_line, prev_col) {
                    Some(c) if is_word_char(c) => {
                        s_line = prev_line;
                        s_col = prev_col;
                    }
                    _ => break,
                }
            }

            let mut e_line = click_line;
            let mut e_col = click_col;
            loop {
                let (next_line, next_col) = if e_col + 1 >= cols {
                    if !row_wrapped_at(parser, top_of_live_screen, e_line) {
                        break;
                    }
                    (e_line + 1, 0)
                } else {
                    (e_line, e_col + 1)
                };
                match cell_char_at(parser, top_of_live_screen, next_line, next_col) {
                    Some(c) if is_word_char(c) => {
                        e_line = next_line;
                        e_col = next_col;
                    }
                    _ => break,
                }
            }

            Some(((s_line, s_col), (e_line, e_col)))
        }
        _ => None,
    };

    parser.screen_mut().set_scrollback(saved);
    result
}

/// End (inclusive last cell) of the next whitespace-delimited token
/// after `(from_line, from_col)`, following soft-wrap and stopping at
/// the end of the logical (wrapped) line. `None` when only whitespace
/// remains to end of line — i.e. the head already covers the last word,
/// which is how incremental expansion detects "whole line selected".
/// Drives [`App::extend_expand`]; a word is any run of non-whitespace
/// cells, matching [`find_word_range_in_parser`]'s [`is_word_char`].
fn next_word_end_in_parser<CB: vt100::Callbacks>(
    parser: &mut vt100::Parser<CB>,
    top_of_live_screen: i64,
    from_line: i64,
    from_col: u16,
) -> Option<(i64, u16)> {
    let (_, cols) = parser.screen().size();
    let saved = parser.screen().scrollback();

    let mut line = from_line;
    let mut col = from_col;
    let mut in_word = false;
    let mut result: Option<(i64, u16)> = None;

    loop {
        // Step to the next cell, following soft-wrap; stop at the end of
        // the logical line (an unwrapped row's last column).
        if col + 1 >= cols {
            if row_wrapped_at(parser, top_of_live_screen, line) {
                line += 1;
                col = 0;
            } else {
                break;
            }
        } else {
            col += 1;
        }
        let is_word = matches!(
            cell_char_at(parser, top_of_live_screen, line, col),
            Some(ch) if is_word_char(ch)
        );
        if is_word {
            in_word = true;
            result = Some((line, col));
        } else if in_word {
            // Reached the end of the next word — done.
            break;
        }
    }

    parser.screen_mut().set_scrollback(saved);
    result
}

/// Bounds of the *logical* line containing `line` — the whole
/// soft-wrapped paragraph, not the one screen row. Returns
/// `(start, end)` where `start` is column 0 of the first row in the
/// wrap chain and `end` is the last non-blank cell in the chain.
///
/// `None` when the logical line holds nothing but whitespace, which is
/// the same "there is nothing here to select" answer
/// [`find_word_range_in_parser`] gives for a blank cell.
///
/// Leading whitespace is kept (indentation is part of the line, and
/// this is what a triple-click elsewhere selects) while trailing
/// whitespace is not — ending on the last non-blank cell makes the
/// result identical to walking [`next_word_end_in_parser`] to
/// exhaustion, which is exactly what repeatedly pressing the label key
/// does.
fn logical_line_bounds_in_parser<CB: vt100::Callbacks>(
    parser: &mut vt100::Parser<CB>,
    top_of_live_screen: i64,
    line: i64,
) -> Option<((i64, u16), (i64, u16))> {
    let (_, cols) = parser.screen().size();
    let saved = parser.screen().scrollback();

    // Walk back to the head of the wrap chain. `row_wrapped_at` reports
    // false for a line that has fallen out of scrollback, so this
    // terminates at the buffer edge on its own.
    let mut start_line = line;
    while row_wrapped_at(parser, top_of_live_screen, start_line - 1) {
        start_line -= 1;
    }

    // Then forward to its tail, remembering the last non-blank cell
    // seen anywhere along the way — a chain can end with a row that is
    // entirely blank.
    let mut end: Option<(i64, u16)> = None;
    let mut cur = start_line;
    loop {
        for col in 0..cols {
            if matches!(
                cell_char_at(parser, top_of_live_screen, cur, col),
                Some(ch) if is_word_char(ch)
            ) {
                end = Some((cur, col));
            }
        }
        if !row_wrapped_at(parser, top_of_live_screen, cur) {
            break;
        }
        cur += 1;
    }

    parser.screen_mut().set_scrollback(saved);
    end.map(|e| ((start_line, 0), e))
}

/// Decide where — or whether — to draw a whole-line marker for a match,
/// given its logical line's `bounds` and the cell its word label already
/// occupies. Pure so the placement rules can be tested without a live
/// grid; [`App::whole_line_anchor`] supplies the bounds.
///
/// The marker goes one cell past the line's last non-blank, mirroring
/// how the word label sits one past its word. It is suppressed when the
/// line already carries one (every label on a line selects that same
/// line, so one marker says it) or when it would land on the word label.
fn whole_line_marker(
    bounds: ((i64, u16), (i64, u16)),
    cols: u16,
    word_anchor: (i64, u16),
    already_marked: &mut std::collections::HashSet<i64>,
) -> Option<(i64, u16)> {
    let ((start_line, _), (end_line, end_col)) = bounds;
    if !already_marked.insert(start_line) {
        return None;
    }
    let anchor = if end_col + 1 < cols {
        (end_line, end_col + 1)
    } else {
        (end_line, end_col)
    };
    (anchor != word_anchor).then_some(anchor)
}

/// Half of the blink cycle: how long `SGR 5` text and a blinking
/// cursor stay in one phase. xterm's default is the same half-second.
const BLINK_PERIOD: Duration = Duration::from_millis(500);

/// When an output-driven frame may be asked for, given when the last
/// one finished: `None` to ask now, `Some(due)` to come back then.
///
/// Separate from [`App::request_output_redraw`] so the rule can be
/// tested without a window.
fn deferred_frame_deadline(last_frame: Option<Instant>, now: Instant) -> Option<Instant> {
    let due = last_frame?.checked_add(FRAME_MIN_INTERVAL)?;
    (due > now).then_some(due)
}

/// Floor on the interval between two frames asked for on account of PTY
/// output.
///
/// Draining and repainting are separate cadences, and several drain
/// passes may share one frame. They used to be one: the drain requested
/// a redraw at the end of every pass, so the next pass could not start
/// until that frame had been dispatched — 35-80ms of waiting per pass
/// with the window visible, against 0.6ms with it away, for the same
/// bytes and the same 130ms of actual draining.
///
/// kitty draws this line as `repaint_delay` (10ms) against
/// `input_delay` (3ms); konsole as its 10ms and 40ms bulk timers. The
/// value here is kitty's, and like kitty this paces only
/// output-driven frames: a keystroke still redraws immediately, since
/// latency to the thing the user just did is worth more than a
/// coalesced frame.
const FRAME_MIN_INTERVAL: Duration = Duration::from_millis(10);

struct App {
    // Terminal state (dropped first — no GL dependency)
    parser: Option<vt100::Parser<clipboard::HostCallbacks>>,
    pty: Option<pty::Pty>,
    term_renderer: Option<renderer::TerminalRenderer>,
    /// Bytes from the PTY reader thread. Bounded — see
    /// [`PTY_QUEUE_CHUNKS`].
    rx: Option<mpsc::Receiver<Vec<u8>>>,
    /// Write end of the reader thread's stop pipe. A byte here makes it
    /// exit before its next read, leaving whatever the child writes from
    /// then on in the kernel's buffer — which is what lets a handoff
    /// (`App::hand_off`) give the pty to a `vsd` session without either
    /// side losing or doubling a byte.
    reader_stop: Option<std::os::fd::OwnedFd>,
    /// Where a `vsd adopt` asks for this window's pty. `None` if the
    /// socket could not be set up, which costs only that.
    handoff: Option<handoff::Listener>,
    vge: Option<vge::VgeEngine>,
    prt: Option<prt::PrtEngine>,
    vft: Option<vft::VftEngine>,
    vss: Option<vss::VssEngine>,
    /// Host-level SES engine. The local renderer is never itself a
    /// session, so this is always a non-session engine: it answers a
    /// `vmux` SES probe with `in_session = false` (a fast definitive
    /// "no session" instead of a probe timeout) and refuses detach.
    ses: Option<ses::SesEngine>,
    /// Host-level pre-attach backup: same role as the per-portal
    /// `Portal::pre_attach_backup`, but for the rare case where a
    /// `vsd attach` writes to the host's outermost vt100 / VGE /
    /// PRT instead of into a vmux pane portal. Saved on the first
    /// VSS `SnapshotBegin` of an attach; restored on `DetachNotify`.
    vss_pre_attach_backup: Option<veter_host::pipeline::PreAttachBackup>,
    clipboard: clipboard::ClipboardManager,

    // GL state (dropped in reverse-creation order so the EGL surface
    // is destroyed while the Wayland window still exists)
    canvas: Option<Canvas<OpenGl>>,
    gl_surface: Option<glutin::surface::Surface<WindowSurface>>,
    gl_context: Option<PossiblyCurrentContext>,
    window: Option<Arc<Window>>,

    // Input
    proxy: EventLoopProxy<()>,
    modifiers: ModifiersState,
    /// Last seen pointer position in physical pixels. Set by
    /// `WindowEvent::CursorMoved`, read by the `MouseWheel` handler so
    /// it can convert to `(col, row)` cells when forwarding wheel
    /// events to the PTY.
    cursor_pos: Option<winit::dpi::PhysicalPosition<f64>>,
    /// Active or last-finalized text selection. Some during/after a
    /// Shift+drag; cleared on next non-shift click. `dragging` field
    /// tracks whether the mouse is still held.
    selection: Option<Selection>,
    /// Active or last-finalized selection inside a VGE `DrawText` run.
    /// Mutually exclusive with `selection` — the two address different
    /// coordinate spaces and there is no defined reading order between
    /// a floating run and the grid rows under it, so a new selection of
    /// either kind clears the other.
    vge_selection: Option<vge::pick::VgeSelection>,
    /// A left-press that landed on a VGE image, held until release.
    /// Selecting an image is a *click*, not a drag, so the decision
    /// can't be made until we know whether the pointer travelled — a
    /// press that turns into a drag belongs to the grid selection
    /// underneath instead.
    pending_image_click: Option<(vge::pick::VgeSelection, winit::dpi::PhysicalPosition<f64>)>,
    /// Deadline for the next auto-scroll step while dragging past the
    /// viewport edge. None when not auto-scrolling.
    autoscroll_deadline: Option<Instant>,
    /// Window titles stacked by `CSI 22 t`, popped by `CSI 23 t` —
    /// terminfo's `smcup` / `rmcup` for xterm-256color carry the pair,
    /// which is how a full-screen program's title change is undone when
    /// it exits. Bounded, so a program that only ever pushes cannot
    /// grow it without end.
    title_stack: Vec<String>,
    /// Whether the window holds keyboard focus. Only interesting to a
    /// program that turned focus reporting (`?1004`) on.
    window_focused: bool,
    /// The on half of the blink cycle, and the instant the next flip is
    /// due. Armed only by a frame that actually drew something blinking,
    /// so a screen without any costs no wakeups.
    blink_on: bool,
    blink_deadline: Option<Instant>,
    /// When the last frame finished presenting, and when the next
    /// output-driven one is due if it had to be deferred. See
    /// [`FRAME_MIN_INTERVAL`].
    last_frame: Option<Instant>,
    redraw_deadline: Option<Instant>,
    /// Shared with the PTY reader thread. See [`ReaderStats`].
    reader_stats: Arc<ReaderStats>,
    /// See [`FrameTrace`]. Inert unless `VETER_FRAME_TRACE` is set.
    trace: FrameTrace,
    /// Most recent left-press recorded in the local-selection branch
    /// (time, target, pixel position). A subsequent press within
    /// `DOUBLE_CLICK_INTERVAL` and `DOUBLE_CLICK_RADIUS_PX` of the
    /// same target counts as a double-click and triggers word
    /// selection. Pixel-distance is used instead of cell equality so a
    /// couple of pixels of inter-click jitter doesn't defeat the
    /// detection by crossing a cell boundary. Presses that were
    /// forwarded to the inner program (mouse-mode-on, no shift) don't
    /// update this — they belong to the app, not to the host.
    last_click: Option<(Instant, SelectionTarget, winit::dpi::PhysicalPosition<f64>)>,
    /// Bitmask of mouse buttons currently held: bit 0 = left, 1 =
    /// middle, 2 = right. Used to decide whether motion in
    /// `ButtonMotion` mode should be forwarded and which button code
    /// to report on a motion event.
    mouse_buttons_held: u8,
    jump_pressed: bool,
    jump_right_pressed: bool,
    /// Last coordinate pair reported as a motion event, used to dedup
    /// so the inner program receives at most one motion event per
    /// distinct position. Keyed on what was actually *sent*, which in
    /// SGR-Pixels (?1016) is a pixel and in every other encoding a
    /// cell — a program that asked for pixel resolution must not have
    /// its motion collapsed to one report per cell crossing. `None`
    /// means "no motion forwarded yet".
    last_motion_report: Option<(u32, u32)>,
    /// Active scrollback search (Some while the search bar is open).
    /// Opened by `/` when the focused-leaf parser has scrollback > 0;
    /// closed by Esc (restores scrollback) or once the user is done.
    search: Option<SearchState>,
    app_jump_path: Vec<String>,
    app_jump_labels: Vec<(char, vge::pick::PaintedJump)>,

    /// User configuration loaded once at startup (accent palette,
    /// search-chrome colors, host key chords, selection commands).
    /// Missing file / parse error → built-in defaults; see `config.rs`.
    config: config::Config,
    /// `[font] size` in logical pixels, resolved (and any complaint
    /// about it logged) once; the scale factor multiplies it.
    font_px: f32,
    /// The colour theme resolved from `[theme]` once at startup —
    /// built-in name, user file under `themes/`, and the section's own
    /// per-key overrides, all folded together. The renderer holds its
    /// own copy (it is what backs the grid palette and the chrome); this
    /// one is for the paths that resolve a colour before the renderer
    /// exists, or without borrowing it.
    theme: veter::theme::Theme,
    /// Compiled key chord → action tables, derived from `config.keys`.
    keys: config::KeyBindings,
    /// What hint mode looks for, resolved from `[hints]` once at
    /// startup — the resolver warns about unknown names, so it must not
    /// run per keystroke.
    hint_config: hints::HintConfig,
    /// True while the current selection is "fresh" — made since the last
    /// key was sent to the shell. Gates `[[selection_commands]]` so a
    /// lingering highlight can't hijack normal typing: the first key
    /// forwarded to the PTY clears this.
    selection_fresh: bool,
    /// What the window's pty runs: the vmux/`$SHELL` chain, `--shell`'s
    /// chain without vmux, or a `veter -e <command>` entry point.
    entry_command: pty::Program,
    /// True while the close-confirmation panel is up (`[window]
    /// confirm_close`, default on). Modal like the search bar: keys and
    /// clicks answer the prompt instead of reaching the focused PTY, and
    /// the panel is drawn over everything else. Only the window
    /// manager's close request raises it — a child that exits on its own
    /// still ends the process without asking.
    close_prompt: bool,
    /// Button the left press landed on while the prompt is up. The
    /// release only acts if it lands on that same button, so a press
    /// dragged off a button cancels rather than firing — which matters
    /// most for Quit.
    close_prompt_pressed: Option<PromptButton>,
    /// Set when the last PTY drain pass stopped on [`PTY_DRAIN_BUDGET`]
    /// with bytes still queued. `about_to_wait` clears it and asks for
    /// another pass, once this frame has been drawn.
    pty_backlog: bool,
    /// True while a PTY wakeup is already queued but unhandled. The
    /// reader thread checks it before posting, so a client writing
    /// megabytes queues one event rather than thousands: winit
    /// dispatches every pending user event before it emits
    /// `RedrawRequested`, so an unthrottled reader starves the frame
    /// the drain budget exists to produce.
    pty_wake_pending: Arc<AtomicBool>,
    /// Title currently on the window, so a child that re-announces the
    /// same title every prompt doesn't drive a compositor round trip
    /// each time. Also the title the window is created with, since the
    /// child may speak before the window exists.
    window_title: String,
}

/// What filled [`SearchState::matches`] — the one thing that genuinely
/// differs between the overlay's two modes.
///
/// Everything downstream of the match list (labels, highlights,
/// scroll-to-match, portal targeting) is written against `matches` alone
/// and so is shared verbatim. What the mode changes is the producer, the
/// meaning of a keypress, and what a label press selects.
#[derive(Clone, Debug, PartialEq, Eq)]
enum OverlayMode {
    /// Typed-query substring search.
    Query,
    /// Auto-detected hints. `kinds[i]` is what `matches[i]` was
    /// recognised as — the two are filled together by
    /// [`App::recompute_search_matches`] and are always the same length.
    Hints { kinds: Vec<hints::HintKind> },
}

impl OverlayMode {
    fn is_hints(&self) -> bool {
        matches!(self, OverlayMode::Hints { .. })
    }
}

/// What [`SearchState::cache`] covers — the other half of the mode
/// split, and what tells a scroll whether the index it is about to read
/// still describes the screen.
///
/// A whole-buffer index is in absolute line coords, so scrolling never
/// stales it; only PTY output does. A window is one viewport's worth of
/// rows, so a scroll of even one line does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CacheScope {
    WholeBuffer,
    /// Inclusive first and last *requested* line. The index itself may
    /// reach past both ends — `search::extract_indexed_window` chases a
    /// soft-wrap chain out of the window — so this is the ask, not the
    /// extent, and comparing it against the current viewport is what
    /// decides whether a rescan is owed.
    Window((i64, i64)),
}

/// The cached text index plus what it was built from.
///
/// One struct rather than three fields on [`SearchState`] because the
/// three only mean anything together: `scope` says which rows `text`
/// covers, and `content` what the leaf held while it was extracted.
struct SearchIndex {
    text: search::TextIndex,
    scope: CacheScope,
    content: LeafFingerprint,
}

/// Cheap fingerprint of a leaf's content, taken to decide whether a PTY
/// tick actually invalidated the index.
///
/// A tick is not evidence that the *search target* changed: scrolling a
/// portal is a client round trip (`SetPortalScrollback`), and a
/// multiplexer redrawing its own chrome writes to the host grid — yet
/// either would drop an index that costs ~12ms to rebuild over a filled
/// 5000-line pane. Hashing the live screen costs ~50us and answers
/// exactly the question being asked.
///
/// The live screen is enough on its own because scrollback rows are
/// immutable once pushed: new content always passes through the live
/// screen first, and output that pushed rows past the top moves
/// `top_of_live_screen`. The two scalars catch what row hashes cannot —
/// scrollback eviction and `3J` move `fill`, and a resize changes the
/// grid dimensions, which `RowDamage::changed_rows` reports as "these
/// two are not comparable" rather than as an equal count.
struct LeafFingerprint {
    top: i64,
    fill: usize,
    /// Live-screen row hashes, taken at view offset 0 so the user's own
    /// scroll position is never mistaken for new output.
    live: prt::portal::RowDamage,
}

impl LeafFingerprint {
    /// True when `prev` was taken over the same content.
    fn matches(&self, prev: &Self) -> bool {
        self.top == prev.top
            && self.fill == prev.fill
            && self.live.changed_rows(&prev.live) == Some(0)
    }
}

/// One scrollback-search session, owned by `App::search`.
///
/// The session captures `target_path` at open time so focus changes
/// during the search don't redirect matches mid-session. While
/// `editing`, typed characters edit the query and matches recompute
/// live; after the first Enter, n/N navigate without further query
/// edits (typing a fresh char re-enters editing with a new query).
///
/// In [`OverlayMode::Hints`] there is no query at all: `query` stays
/// empty, `editing` stays false, and every printable key is a label.
struct SearchState {
    mode: OverlayMode,
    query: String,
    /// Default true — terminal text is usually skimmed, not grepped.
    /// Toggled by Alt+C in the search bar.
    case_insensitive: bool,
    /// Sub-mode: `true` = typing query, `false` = navigation (n/N).
    editing: bool,
    /// Portal id chain to the target leaf parser at open time. Empty
    /// = host vt100. Resolved to a leaf buffer via
    /// `resolve_portal_content`, and to a viewport via
    /// `App::target_viewport`.
    target_path: Vec<String>,
    /// Where the target's view was when search opened — the line at its
    /// top, not its distance from live, so output arriving while the
    /// overlay is up can't shift what Esc goes back to. Restored on Esc
    /// if the user never committed (Enter) a match.
    saved_view: prt::ScrollTarget,
    /// Lazily-built per-row text index for the target parser. `None`
    /// after an invalidation — output that actually changed the target,
    /// or a scroll that moved the view out from under a windowed
    /// index; rebuilt on the next `recompute_matches` call.
    cache: Option<SearchIndex>,
    /// Matches for the current `(query, case_insensitive)` against
    /// `cache`. Recomputed whenever query/case changes.
    matches: Vec<search::MatchSpan>,
    /// Index into `matches` of the active match (the one the
    /// viewport is scrolled to). Always `< matches.len()` when
    /// non-empty; `0` if empty.
    current: usize,
    /// Hint mode's spans inside VGE `DrawText` runs of the target leaf,
    /// scanned from the last painted frame's pick index. Rebuilt every
    /// frame in `recompute_labels`; empty in query mode.
    vge_hints: Vec<vge::pick::VgeHintMark>,
    /// Flash.nvim-style jump labels for the currently-visible matches.
    /// Recomputed every frame in `recompute_labels`. Drives both
    /// rendering (`draw_jump_labels`) and the label-key dispatch in
    /// `handle_search_key_input` so the drawn labels and the keymap
    /// always agree.
    labels: Vec<JumpLabel>,
    /// Set once a jump label is first pressed: the overlay stays open in
    /// incremental word-by-word expansion mode. While `Some`, all other
    /// labels vanish and repeated presses of the committed key grow the
    /// selection toward end of line. `None` in the normal query/navigate
    /// phase. See [`ExpandState`].
    expand: Option<ExpandState>,
}

/// Live incremental-expansion state (word-by-word selection growth).
/// Entered by the first jump-label press: the label's word becomes the
/// initial selection, and every subsequent press of `ch` extends the
/// selection head to the end of the next whitespace-delimited token,
/// following soft-wrap and stopping at the end of the logical line.
#[derive(Clone, Debug)]
struct ExpandState {
    /// Leaf the selection lives in — same target the selection carries.
    target: SelectionTarget,
    /// The committed label key; only this key extends the selection.
    ch: char,
    /// End (inclusive last cell) of the currently-selected span. Marches
    /// forward one word per press; mirrors the live selection head (the
    /// selection's anchor — the first word's start — never moves).
    head: (i64, u16),
}

/// What a jump label's key acts on — a span of grid cells, or a byte
/// range inside one VGE `DrawText` run.
///
/// The label carries its target rather than an index into a list.
/// Labels are rebuilt once per frame, but the lists they come from are
/// rebuilt whenever a PTY tick changes the target, and a tick lands
/// between a frame and the keypress that answers it all the time under a
/// busy program. An index then names whatever moved into that slot — a
/// hint that scrolled in, or one past the end — so the key acted on
/// something other than the glyph the user read. Absolute lines and
/// command identities don't renumber, so the target stays true to what
/// was drawn.
#[derive(Clone, Debug)]
enum JumpTarget {
    /// A span in the target leaf's vt100 grid.
    Grid {
        span: search::MatchSpan,
        /// Where the lowercase label is drawn: just past the end of the
        /// match's word (query mode) or exactly past the hint span
        /// (hints mode).
        anchor_line: i64,
        anchor_col: u16,
        /// Where to draw the *shifted* form of the label, which selects
        /// the whole logical line rather than the word (see
        /// [`App::select_line_at_match`]). Sits just past the end of
        /// that line, so the pair reads as "lowercase here takes the
        /// word, uppercase there takes the line".
        ///
        /// `None` when it would be noise: the line is blank, the glyph
        /// would land on the word label, another label on the same
        /// logical line already carries it, or the mode has no
        /// whole-line gesture at all.
        line_anchor: Option<(i64, u16)>,
    },
    /// A byte range of a VGE `DrawText` run.
    Vge(vge::pick::VgeHintMark),
}

impl JumpTarget {
    /// The grid span, for the query-mode code that only ever sees grid
    /// labels.
    fn grid_span(&self) -> Option<search::MatchSpan> {
        match self {
            JumpTarget::Grid { span, .. } => Some(*span),
            JumpTarget::Vge(_) => None,
        }
    }
}

/// One flash jump label: a key, the target it acts on, and where its
/// glyph is drawn.
#[derive(Clone, Debug)]
struct JumpLabel {
    target: JumpTarget,
    /// Hint mode's classification of the target; `None` in query mode
    /// and for a pointer-driven selection.
    kind: Option<hints::HintKind>,
    ch: char,
}

/// Identity of a label's target across frames, for keeping a carried
/// letter on the same hint while other hints scroll past it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum LabelKey {
    Grid(i64, u16),
    Vge(Vec<String>, bool, u64, u32, usize, usize),
}

/// One hint found in a VGE run, with where its label anchor — the run
/// position just past the match — sits in device pixels.
struct VgeHintHit {
    mark: vge::pick::VgeHintMark,
    anchor: (f32, f32),
}

fn label_key(target: &JumpTarget) -> LabelKey {
    match target {
        JumpTarget::Grid { span, .. } => LabelKey::Grid(span.line, span.col_start),
        JumpTarget::Vge(m) => LabelKey::Vge(
            m.path.clone(),
            m.on_alt,
            m.creation_seq,
            m.cmd_index,
            m.start,
            m.end,
        ),
    }
}

impl SearchState {
    fn new(target_path: Vec<String>, saved_view: prt::ScrollTarget) -> Self {
        Self {
            mode: OverlayMode::Query,
            query: String::new(),
            case_insensitive: true,
            editing: true,
            target_path,
            saved_view,
            cache: None,
            matches: Vec::new(),
            current: 0,
            vge_hints: Vec::new(),
            labels: Vec::new(),
            expand: None,
        }
    }

    /// A session that opens straight into hint mode. `editing` is false
    /// from the start: there is no query to type, so nothing may be
    /// mistaken for one.
    fn new_hints(target_path: Vec<String>, saved_view: prt::ScrollTarget) -> Self {
        Self {
            mode: OverlayMode::Hints { kinds: Vec::new() },
            editing: false,
            ..Self::new(target_path, saved_view)
        }
    }

    /// Hint kind of match `idx`, or `None` in query mode.
    fn hint_kind(&self, idx: usize) -> Option<hints::HintKind> {
        match &self.mode {
            OverlayMode::Query => None,
            OverlayMode::Hints { kinds } => kinds.get(idx).copied(),
        }
    }
}

/// Home-row alphabet for flash-style jump labels, assigned in order to
/// visible matches. Chars that could continue the current query (the
/// cell immediately after a match) are excluded at assignment time so a
/// keypress is unambiguous: an active label selects, anything else edits
/// the query. `n`/`N` are reserved for match navigation and never used.
const JUMP_LABEL_ALPHABET: &[char] = &[
    'a', 's', 'd', 'f', 'g', 'h', 'j', 'k', 'l', 'q', 'w', 'e', 'r', 't', 'y', 'u', 'i', 'o', 'p',
];

/// Label alphabet for hint mode. Hint mode has no query, so no key can
/// be mistaken for query input: the reservations that shrink
/// [`JUMP_LABEL_ALPHABET`] don't apply and the whole keyboard is
/// available — the base64 set, 64 keys. Unshifted first: home row
/// (same muscle memory), then the rest of the letters, then digits; then
/// the capitals in the same order, and `+` `/` last. A screen of
/// `ls -la` or build output can easily carry forty hints, and running
/// out means the tail of the screen silently has no labels.
///
/// Shift has no other meaning in hint mode, so a capital is just another
/// key — but it is only *its own* label once more than 36 hints are on
/// screen; below that a capital still folds onto its lowercase label
/// (see `handle_search_key_input`), so Caps Lock keeps working.
const HINT_LABEL_ALPHABET: &[char] = &[
    'a', 's', 'd', 'f', 'g', 'h', 'j', 'k', 'l', 'q', 'w', 'e', 'r', 't', 'y', 'u', 'i', 'o', 'p',
    'z', 'x', 'c', 'v', 'b', 'n', 'm', '1', '2', '3', '4', '5', '6', '7', '8', '9', '0', 'A', 'S',
    'D', 'F', 'G', 'H', 'J', 'K', 'L', 'Q', 'W', 'E', 'R', 'T', 'Y', 'U', 'I', 'O', 'P', 'Z', 'X',
    'C', 'V', 'B', 'N', 'M', '+', '/',
];

/// The label key `ch` is the shifted form of, if it is one. Labels are
/// drawn lowercase, so `'A'` → `Some('a')` selects the whole line at
/// the match `a` labels, while `'a'` → `None` is the plain word press.
fn shifted_label(ch: char) -> Option<char> {
    let mut lower = ch.to_lowercase();
    let first = lower.next()?;
    // Single-char lowering only, and only for something that actually
    // changed case — otherwise `'a'` would masquerade as its own shift.
    if lower.next().is_some() || first == ch {
        return None;
    }
    JUMP_LABEL_ALPHABET.contains(&first).then_some(first)
}

/// Character starting at cell column `col` in an indexed search row, or
/// `None` if `col` is past the row's content (e.g. the match ends at the
/// last non-space cell). Used to build the jump-label exclusion set —
/// the char that would *continue* a match, which must not double as a
/// label key. `byte_to_col` is monotonic, so the first byte mapping to
/// `col` is that cell's lead byte.
fn char_at_col(row: &search::IndexedRow, col: u16) -> Option<char> {
    let b = row.byte_to_col.iter().position(|&c| c == col)?;
    if b < row.text.len() && row.text.is_char_boundary(b) {
        row.text[b..].chars().next()
    } else {
        None
    }
}

/// Assign jump labels to `visible` match indices (in reading order) from
/// `alphabet`, skipping any char in `excluded` (in query mode, chars that
/// could continue the query; in hint mode nothing is excluded). Stops
/// when the usable alphabet runs out, leaving surplus matches unlabelled.
/// Pure — the I/O-free core of [`App::recompute_labels`], split out so it
/// can be unit-tested.
///
/// `previous` is the char a match was labelled with last frame, if any,
/// and a match keeps it while it stays usable. Labels are reassigned
/// every frame, and handing them out purely in reading order meant one
/// hint scrolling off the top shifted every letter below it — under a
/// program that is printing, the letter the user had just read belonged
/// to the next hint by the time they pressed it. Newcomers take the
/// unused chars, in alphabet order.
fn assign_jump_labels(
    visible: &[usize],
    excluded: &std::collections::HashSet<char>,
    alphabet: &[char],
    previous: impl Fn(usize) -> Option<char>,
) -> Vec<(usize, char)> {
    let usable = |c: char| alphabet.contains(&c) && !excluded.contains(&c);
    let mut taken: std::collections::HashSet<char> = std::collections::HashSet::new();
    let mut slots: Vec<Option<char>> = visible
        .iter()
        .map(|&idx| {
            let ch = previous(idx).filter(|&c| usable(c) && !taken.contains(&c))?;
            taken.insert(ch);
            Some(ch)
        })
        .collect();
    let mut alpha = alphabet
        .iter()
        .copied()
        .filter(|&c| !excluded.contains(&c) && !taken.contains(&c));
    for slot in slots.iter_mut().filter(|s| s.is_none()) {
        match alpha.next() {
            Some(ch) => *slot = Some(ch),
            None => break,
        }
    }
    visible
        .iter()
        .zip(slots)
        .filter_map(|(&idx, ch)| Some((idx, ch?)))
        .collect()
}

const DOUBLE_CLICK_INTERVAL: Duration = Duration::from_millis(500);
/// In logical pixels, so a pointer at 2x travels as far on screen.
const DOUBLE_CLICK_RADIUS_PX: f64 = 6.0;

/// How long one `App::process_pty_output` pass may spend absorbing PTY
/// bytes before handing the frame back to the renderer.
///
/// A client streaming a multi-megabyte image (vplay, vcat, vfm) keeps
/// the channel non-empty for as long as its write takes, so an
/// unbounded drain runs to completion and nothing is painted in
/// between — including the client's own upload progress, which is
/// exactly the thing that wants to be on screen while it waits. With a
/// ceiling, each pass costs one frame and the terminal stays live under
/// load; `about_to_wait` schedules the next pass once that frame is out.
const PTY_DRAIN_BUDGET: Duration = Duration::from_millis(8);

/// Depth of the PTY reader thread's queue, in reads of up to 64 KiB.
///
/// The other half of the drain budget: the budget decides how much of
/// the queue one frame absorbs, this decides how far the child may run
/// ahead of the screen before it is made to wait. Four MiB is a couple
/// of frames' worth of absorption at the rate the pipeline actually
/// sustains — enough that a bursty writer never stalls on it, small
/// enough that a sustained flood shows up as backpressure on the writer
/// within a frame or two instead of as an unbounded backlog nobody can
/// see.
const PTY_QUEUE_CHUNKS: usize = 64;

/// How one [`App::process_pty_output`] pass ended.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct PtyPass {
    /// False once the child's PTY has closed: time to exit.
    alive: bool,
    /// True when the pass stopped on [`PTY_DRAIN_BUDGET`] with bytes
    /// still queued, so another pass is owed after this frame.
    backlog: bool,
}

impl PtyPass {
    /// The queue ran dry.
    const DRAINED: Self = Self {
        alive: true,
        backlog: false,
    };
    /// Out of budget, bytes still waiting.
    const BACKLOG: Self = Self {
        alive: true,
        backlog: true,
    };
    /// The child is gone.
    const DEAD: Self = Self {
        alive: false,
        backlog: false,
    };
}

/// Reader-thread accounting, shared with [`FrameTrace`].
///
/// The main loop's own counters cannot answer the question the trace is
/// now stuck on. A drain pass that ends under its budget stopped on an
/// empty queue, so it was waiting for data — but "waiting for data" has
/// two very different causes, and only the reader thread can tell them
/// apart: it was blocked in `read` because the child had nothing to
/// say, or blocked in `send` because the queue was full and the main
/// loop would not take it. The first exonerates the render loop; the
/// second indicts it.
/// A wait is attributed *as it happens*, not when it ends.
///
/// The obvious version — add the duration once the call returns —
/// reported 4988ms of blocking inside a 1.02s window, because a read
/// that spanned five windows dumped all five seconds into the one it
/// finished in. So each counter is a pair: the time already accounted
/// for, and the start of a wait still in progress. `total` adds the
/// in-progress part up to a given instant, which makes the difference
/// of two totals exactly the time spent blocked between them —
/// including a wait that straddles both ends and belongs to neither
/// alone.
struct ReaderStats {
    /// The origin both threads measure against, so the reporter can ask
    /// how long the reader has been blocked *right now* rather than
    /// only learning about a wait once it is over.
    epoch: Instant,
    read_done: AtomicU64,
    read_since: AtomicU64,
    send_done: AtomicU64,
    send_since: AtomicU64,
    chunks: AtomicU64,
}

impl ReaderStats {
    fn new() -> Self {
        Self {
            epoch: Instant::now(),
            read_done: AtomicU64::new(0),
            read_since: AtomicU64::new(0),
            send_done: AtomicU64::new(0),
            send_since: AtomicU64::new(0),
            chunks: AtomicU64::new(0),
        }
    }

    /// Totals as of now. The trace differences them per window.
    fn snapshot(&self) -> (u64, u64, u64) {
        let now = self.now();
        (
            Self::total(&self.read_done, &self.read_since, now),
            Self::total(&self.send_done, &self.send_since, now),
            self.chunks.load(Ordering::Relaxed),
        )
    }

    fn now(&self) -> u64 {
        u64::try_from(self.epoch.elapsed().as_nanos()).unwrap_or(u64::MAX)
    }

    /// Time spent blocked up to `now`, a wait still in progress
    /// included.
    fn total(done: &AtomicU64, since: &AtomicU64, now: u64) -> u64 {
        let done = done.load(Ordering::Relaxed);
        match since.load(Ordering::Relaxed) {
            // Stored as `start + 1`, so that zero can mean "not
            // waiting" without colliding with a wait that began at
            // the epoch itself.
            0 => done,
            start => done + now.saturating_sub(start - 1),
        }
    }

    /// Run a blocking call with its wait attributed as it elapses.
    fn timed<T>(&self, done: &AtomicU64, since: &AtomicU64, f: impl FnOnce() -> T) -> T {
        let start = self.now();
        since.store(start + 1, Ordering::Relaxed);
        let out = f();
        let end = self.now();
        // Cleared before the total is added, so a snapshot landing
        // between the two stores misses this wait rather than counting
        // it twice; the next snapshot picks it up.
        since.store(0, Ordering::Relaxed);
        done.fetch_add(end.saturating_sub(start), Ordering::Relaxed);
        out
    }
}

/// Frame and drain instrumentation, on with `VETER_FRAME_TRACE=1`.
///
/// veter's PTY drain is serialized behind one render plus one
/// `swap_buffers` per [`PTY_DRAIN_BUDGET`] slice, so its throughput is
/// its frame rate. Over ssh, the same 3.9 MiB flood took 1.97s with the
/// pane in a hidden vmux tab, 11.76s with it visible, and 70.07s with
/// the whole window switched away — the case with nothing to draw being
/// far the slowest, which is backwards.
///
/// This says where the time goes. Two candidates produce that shape and
/// want different fixes: blocking in `swap_buffers` on a surface the
/// compositor is not showing, or waiting in winit for a
/// `RedrawRequested` the compositor never asks for. The first shows up
/// as `swap`, the second as `other` — the wall time that is neither
/// drawing nor draining.
#[derive(Default)]
struct FrameTrace {
    enabled: bool,
    /// Start of the current reporting window, and the end of the last
    /// drain pass (for the loop period).
    since: Option<Instant>,
    last_pass_end: Option<Instant>,
    frames: u32,
    passes: u32,
    render: Duration,
    swap: Duration,
    drain: Duration,
    other: Duration,
    bytes: u64,
    /// Passes that stopped on [`PTY_DRAIN_BUDGET`] with bytes still
    /// queued, against ones that stopped because the queue was empty.
    /// The split says whether the drain is the bottleneck or is idle
    /// waiting for someone else.
    budget_stops: u32,
    dry_stops: u32,
    /// Reader-thread totals at the start of the window, differenced on
    /// report.
    reader_at_start: Option<(u64, u64, u64)>,
    /// Whether the compositor has told us the window is hidden. Traced
    /// rather than acted on: knowing it arrives at all is half the
    /// question.
    occluded: bool,
}

impl FrameTrace {
    fn new() -> Self {
        Self {
            enabled: std::env::var_os("VETER_FRAME_TRACE").is_some_and(|v| v != "0"),
            ..Self::default()
        }
    }

    fn frame(&mut self, render: Duration, swap: Duration) {
        if !self.enabled {
            return;
        }
        self.frames += 1;
        self.render += render;
        self.swap += swap;
    }

    fn pass(&mut self, drain: Duration, bytes: u64, on_budget: bool) {
        if !self.enabled {
            return;
        }
        if on_budget {
            self.budget_stops += 1;
        } else {
            self.dry_stops += 1;
        }
        let now = Instant::now();
        // Everything since the previous pass ended that this pass did
        // not spend draining: the frame, and whatever the event loop
        // waited on around it.
        if let Some(prev) = self.last_pass_end {
            self.other += now.saturating_duration_since(prev).saturating_sub(drain);
        }
        self.last_pass_end = Some(now);
        self.passes += 1;
        self.drain += drain;
        self.bytes += bytes;
    }

    /// Print a line per second of activity, then start a fresh window.
    /// Silent while nothing is happening, so an idle terminal does not
    /// scroll the log it is being read from.
    fn report(&mut self, reader: Option<(u64, u64, u64)>) {
        if !self.enabled {
            return;
        }
        if self.reader_at_start.is_none() {
            self.reader_at_start = reader;
        }
        let since = *self.since.get_or_insert_with(Instant::now);
        let window = since.elapsed();
        if window < Duration::from_secs(1) {
            return;
        }
        if self.passes > 0 || self.frames > 0 {
            let ms = |d: Duration| d.as_secs_f64() * 1000.0;
            let kib = self.bytes as f64 / 1024.0;
            // Per-frame and per-pass averages, since the totals are
            // only readable next to the count they came from.
            let per_frame = |d: Duration| {
                if self.frames == 0 {
                    0.0
                } else {
                    ms(d) / f64::from(self.frames)
                }
            };
            // Reader-thread time is a delta over the window, and the
            // thread does not exist before `resumed`.
            let (read_ms, send_ms, chunks) = match (self.reader_at_start, reader) {
                (Some(a), Some(b)) => (
                    b.0.saturating_sub(a.0) as f64 / 1e6,
                    b.1.saturating_sub(a.1) as f64 / 1e6,
                    b.2.saturating_sub(a.2),
                ),
                _ => (0.0, 0.0, 0),
            };
            eprintln!(
                "veter: trace {:.2}s: {} frames (render {:.1}ms, swap {:.1}ms each), {} drain passes ({:.1}ms, {:.0} KiB; {} on budget, {} queue-dry), other {:.0}ms, reader {} chunks (read-blocked {:.0}ms, send-blocked {:.0}ms), occluded={}",
                window.as_secs_f64(),
                self.frames,
                per_frame(self.render),
                per_frame(self.swap),
                self.passes,
                ms(self.drain),
                kib,
                self.budget_stops,
                self.dry_stops,
                ms(self.other),
                chunks,
                read_ms,
                send_ms,
                self.occluded,
            );
        }
        // `other` and `last_pass_end` reset together: the gap across a
        // reporting boundary belongs to neither window.
        let occluded = self.occluded;
        let enabled = self.enabled;
        *self = Self {
            enabled,
            occluded,
            since: Some(Instant::now()),
            reader_at_start: reader,
            ..Self::default()
        };
    }
}

// ---------------------------------------------------------------------------
// Overlay chrome
// ---------------------------------------------------------------------------
//
// The host draws two overlays of its own — the search panel and the
// close-confirmation prompt. veter lays them out and keeps their
// hit-testing; the style engine `[style]` names paints them
// (`Engine::search_panel`, `Engine::dialog`) from the theme's colours
// (`TerminalRenderer::host_inks` / `search_inks`), so they follow both
// the engine and a palette change.

/// Ghost text in an empty query field. Its length is the field's
/// minimum width, so the field is never too narrow to show it.
const SEARCH_PLACEHOLDER: &str = "type to search";

/// One rounded pill inside the search panel — the match counter, the
/// case toggle. What it reports is what the style engine draws it as.
struct Chip {
    label: String,
    kind: vge_ui::style::ChipKind,
}

/// Render the search panel, floating above the bottom edge of the window.
///
/// Styled like the close-confirmation prompt: a dark rounded panel with
/// an accent border, holding a recessed query field with its caret, the
/// match counter and case chips, and a dim key hint. Every tint derives
/// from `TerminalRenderer::search_accent` (the theme's first accent
/// unless `[search] accent` overrides it), so re-palettting veter
/// restyles the panel with it.
///
/// The panel is content-sized, centred, and clamped to the window: the
/// hint is dropped before the query field is squeezed, and an over-long
/// query is elided from the left so its tail — where the caret is —
/// stays visible. It overlays whatever was drawn below; the search
/// session is modal, so occluding a few rows is fine.
fn draw_search_bar<T: femtovg::Renderer>(
    canvas: &mut Canvas<T>,
    tr: &mut renderer::TerminalRenderer,
    search: &SearchState,
    window_w_px: f32,
    window_h_px: f32,
) {
    let cell_w = tr.cell_width;
    let cell_h = tr.cell_height;

    // Sized in cells, like the close prompt, so the panel keeps its
    // proportions across font sizes and HiDPI scales.
    let pad_x = cell_w;
    let gap = cell_w;
    let chip_h = (cell_h * 1.6).round();
    let panel_h = (chip_h + cell_h).round();
    let text_w = |s: &str| s.chars().count() as f32 * cell_w;
    let chip_w = |s: &str| (text_w(s) + cell_w * 1.5).round();

    let hints_mode = search.mode.is_hints();

    // Right-hand chips, in the order they are built. The counter is
    // absent until there is something to count; a query that matches
    // nothing turns it into the warm chip instead.
    let hint_total = search.matches.len() + search.vge_hints.len();
    let mut chips: Vec<Chip> = Vec::new();
    if hint_total > 0 {
        chips.push(Chip {
            // Hint mode has no cursor through the list — every hint on
            // screen is reachable by its own label — so it counts rather
            // than numbers. Its count spans grid and VGE hints alike.
            label: if hints_mode {
                format!("{hint_total}")
            } else {
                format!("{}/{}", search.current + 1, search.matches.len())
            },
            kind: vge_ui::style::ChipKind::Counter,
        });
    } else if hints_mode || !search.query.is_empty() {
        chips.push(Chip {
            label: if hints_mode { "no hints" } else { "no matches" }.to_string(),
            kind: vge_ui::style::ChipKind::Warn,
        });
    }
    // Case toggle: lit when matching is case-*sensitive*, since that is
    // the state the user has to be able to see (Alt+C toggles it, and
    // insensitive is the default). Nothing to fold in hint mode, so the
    // chip would only be a dead control.
    if !hints_mode {
        chips.push(Chip {
            label: "Aa".to_string(),
            kind: vge_ui::style::ChipKind::Toggle {
                on: !search.case_insensitive,
            },
        });
    }

    // Key hint: whichever keys do something in the mode the session is
    // actually in (see `handle_search_key_input`), so the panel never
    // advertises a binding that would do nothing.
    // In expand mode it names the committed key's shifted form
    // explicitly (`S: line`), which is how the whole-line gesture gets
    // discovered: you learn it the first time you use a label.
    let hint: String = if hints_mode {
        "Tab: search · Esc: close".to_string()
    } else {
        match &search.expand {
            Some(exp) => format!("{}: line · Enter: done", exp.ch.to_uppercase()),
            None if search.editing => "Enter: navigate".to_string(),
            None => "n/N: step".to_string(),
        }
    };
    let hint = hint.as_str();

    // What sits where the query field would be. In hint mode there is
    // nothing to type, so the space names the mode and the kinds
    // actually found on screen — which doubles as the answer to "why
    // isn't that thing labelled?".
    let field_text = if hints_mode {
        let mut seen: Vec<&str> = Vec::new();
        if let OverlayMode::Hints { kinds } = &search.mode {
            for k in kinds {
                if !seen.contains(&k.name()) {
                    seen.push(k.name());
                }
            }
        }
        for h in &search.vge_hints {
            if !seen.contains(&h.kind.name()) {
                seen.push(h.kind.name());
            }
        }
        if seen.is_empty() {
            "hints".to_string()
        } else {
            format!("hints · {}", seen.join(" "))
        }
    } else {
        search.query.clone()
    };

    // Width: the fixed furniture first, then the query field takes the
    // slack. The hint goes overboard first when the window is too
    // narrow to hold both it and a usable field.
    let chips_w: f32 = chips.iter().map(|c| chip_w(&c.label) + gap).sum();
    let hint_w = text_w(hint) + gap;
    let fixed_w = pad_x * 2.0 + chips_w;
    // Wide enough for the placeholder and its caret, so an empty field
    // never clips its own prompt text. Hint mode has no placeholder —
    // its label is the content, so that is what it sizes to.
    let min_field_w = if hints_mode {
        text_w(&field_text) + cell_w * 2.0
    } else {
        cell_w * (SEARCH_PLACEHOLDER.chars().count() as f32 + 2.0)
    };
    let max_panel_w = (window_w_px - cell_w * 2.0).max(cell_w * 10.0);
    let min_panel_w = (cell_w * 40.0).min(max_panel_w);
    let panel_w = (fixed_w + hint_w + (text_w(&field_text) + cell_w * 2.0).max(min_field_w))
        .clamp(min_panel_w, max_panel_w)
        .round();
    let show_hint = panel_w - fixed_w - hint_w >= min_field_w;
    let field_w = (panel_w - fixed_w - if show_hint { hint_w } else { 0.0 }).max(cell_w * 4.0);

    let panel_x = ((window_w_px - panel_w) * 0.5).round();
    let panel_y = (window_h_px - panel_h - cell_h * 0.75).round();
    let row_y = panel_y + (panel_h - chip_h) * 0.5;

    let field_x = panel_x + pad_x;
    let inner_x = field_x + cell_w * 0.5;
    let budget = (((field_w - cell_w) / cell_w).floor() as usize)
        .saturating_sub(1)
        .max(1);
    let field_chars = field_text.chars().count();
    let shown: String = if field_chars <= budget {
        field_text.clone()
    } else if hints_mode {
        // A label reads from its head, so it loses its tail.
        field_text
            .chars()
            .take(budget.saturating_sub(1))
            .chain(std::iter::once('…'))
            .collect()
    } else {
        // A query elides from the left instead: the tail is the
        // interesting end while typing, and it is where the caret sits.
        std::iter::once('…')
            .chain(field_text.chars().skip(field_chars - (budget - 1)))
            .collect()
    };
    let caret_w = (cell_w * 0.15).max(2.0);
    // Panel-relative cells, which is what the engine draws in.
    let cells = |x: f32, y: f32, w: f32, h: f32| vge::codec::Rect {
        x: (x - panel_x) / cell_w,
        y: (y - panel_y) / cell_h,
        w: w / cell_w,
        h: h / cell_h,
    };
    let cx = |x: f32| (x - panel_x) / cell_w;
    // An empty field shows the placeholder, nudged past the caret so the
    // two don't sit on the same pixels; it is dropped rather than
    // clipped if the field ends up narrower than it (a tiny window).
    let text = if shown.is_empty() {
        (SEARCH_PLACEHOLDER.chars().count() <= budget).then(|| {
            (
                cx(inner_x + caret_w * 2.0),
                SEARCH_PLACEHOLDER,
                vge_ui::style::FieldText::Placeholder,
            )
        })
    } else if hints_mode {
        Some((cx(inner_x), shown.as_str(), vge_ui::style::FieldText::Label))
    } else {
        Some((cx(inner_x), shown.as_str(), vge_ui::style::FieldText::Query))
    };
    // Caret: only while the query is being typed. In navigation mode
    // there is nothing to type into, and its absence is the cue.
    let caret = search.editing.then(|| {
        let caret_h = cell_h * 0.9;
        cells(
            inner_x + text_w(&shown),
            panel_y + (panel_h - caret_h) * 0.5,
            caret_w,
            caret_h,
        )
    });

    // Hint, then the chips, laid out from the panel's right edge back.
    let mut x = panel_x + panel_w - pad_x;
    let hint = show_hint.then(|| {
        x -= text_w(hint) + gap;
        (cx(x + gap), hint)
    });
    let mut chip_parts = Vec::with_capacity(chips.len());
    for chip in chips.iter().rev() {
        let w = chip_w(&chip.label);
        x -= w;
        chip_parts.push(vge_ui::style::SearchChip {
            rect: cells(x, row_y, w, chip_h),
            label: &chip.label,
            kind: chip.kind,
        });
        x -= gap;
    }

    let inks = tr.search_inks();
    let current_match = tr.search_current_match();
    let panel = vge_ui::style::SearchPanel {
        w: panel_w / cell_w,
        h: panel_h / cell_h,
        field: cells(field_x, row_y, field_w, chip_h),
        text,
        // Every label centres its line — the cell's whole height — in
        // the row, as the close prompt's buttons do. Centring the ascent
        // instead left digits and capitals a couple of pixels low.
        text_y: (row_y + (chip_h - cell_h) * 0.5 - panel_y) / cell_h,
        caret,
        hint,
        chips: &chip_parts,
        current_match: renderer::femto_to_command(current_match),
        inks: &inks,
    };
    let px = vge_ui::paint::Px {
        w: cell_w,
        h: cell_h,
    };
    let mut cmds = Vec::new();
    vge_ui::style::engine().search_panel(&mut cmds, px, &panel);
    vge::render::render_chrome(canvas, tr, &cmds, panel_x, panel_y);
}

/// Draw the flash-style jump labels at the end of each labelled match's
/// word. Runs after the grid/portals so labels sit on top, but before
/// `draw_search_bar` so the bottom bar wins any overlap. Reuses
/// `resolve_portal_target` for the leaf's pixel origin, so labels land
/// correctly inside a vmux pane (portal) and not just the host grid.
/// Label positions come from `search.labels`, which was computed this
/// same frame in `recompute_labels`, so what's drawn here matches what
/// the key handler will dispatch.
fn draw_jump_labels<T: femtovg::Renderer, CB: vt100::Callbacks>(
    canvas: &mut Canvas<T>,
    tr: &mut renderer::TerminalRenderer,
    search: &SearchState,
    prt: &prt::PrtEngine,
    parser: &vt100::Parser<CB>,
    reserved: &HashSet<char>,
) {
    if search.labels.is_empty() {
        return;
    }
    let cell_w = tr.cell_width;
    let cell_h = tr.cell_height;
    let path = search.target_path.as_slice();

    // Leaf geometry: pixel origin + the coords to project a match line
    // into a visible row. Host grid is at (0,0); a portal leaf uses the
    // same origin math as its search highlights.
    let (origin_x, origin_y, top, scrollback, rows, cols) = if path.is_empty() {
        let (rows, cols) = parser.screen().size();
        (
            0.0_f32,
            0.0_f32,
            prt.top_of_live_screen(),
            parser.screen().scrollback(),
            rows,
            cols,
        )
    } else {
        let Some(info) = resolve_portal_target(prt, parser, cell_w, cell_h, path) else {
            return;
        };
        let top = info.content.children.top_of_live_screen();
        let sb = info.portal.view_offset(info.content);
        let (rows, cols) = info.content.vt.screen().size();
        (info.origin_x_px, info.origin_y_px, top, sb, rows, cols)
    };
    let viewport_top = top - scrollback as i64;

    // Each label is drawn twice over: lowercase where its word ends,
    // and — when there is somewhere distinct to put it — uppercase where
    // its *line* ends. Same colour for both, since they act on the same
    // match; the case of the glyph is what says which one you get. The
    // style engine paints them, in the leaf's cells; veter picks each
    // key's colour.
    let engine = vge_ui::style::engine();
    let px = vge_ui::paint::Px {
        w: cell_w,
        h: cell_h,
    };
    let mut cmds = Vec::new();
    // `col`/`row` are leaf-local cells and may be fractional: VGE text
    // sits at arbitrary sub-cell positions, so its label is placed at the
    // measured pixel rather than rounded into the grid.
    let mut draw_at = |ch: char, colour_key: char, col: f32, row: f32| {
        if row < 0.0 || row >= rows as f32 || col < 0.0 || col >= cols as f32 {
            return;
        }
        let (fill, ink) = jump_label_colors(colour_key);
        let mut buf = [0u8; 4];
        let label = ch.encode_utf8(&mut buf);
        engine.jump_label(
            &mut cmds,
            px,
            col,
            row,
            label,
            renderer::femto_to_command(fill),
            renderer::femto_to_command(ink),
        );
    };

    for label_info in &search.labels {
        if reserved.contains(&label_info.ch) {
            continue;
        }
        match &label_info.target {
            JumpTarget::Grid {
                anchor_line,
                anchor_col,
                line_anchor,
                ..
            } => {
                draw_at(
                    label_info.ch,
                    label_info.ch,
                    *anchor_col as f32,
                    (*anchor_line - viewport_top) as f32,
                );
                if let Some((line, col)) = line_anchor {
                    let row = (*line - viewport_top) as f32;
                    for upper in label_info.ch.to_uppercase() {
                        draw_at(upper, label_info.ch, *col as f32, row);
                    }
                }
            }
            JumpTarget::Vge(mark) => {
                // The target is re-resolved in *this* frame's pick, whose
                // stops were measured by the draw that painted it — the
                // scan that found the hint ran against last frame's.
                if let Some((col, row)) =
                    vge_label_cell(tr, mark, (origin_x, origin_y), (cell_w, cell_h))
                {
                    draw_at(label_info.ch, label_info.ch, col, row);
                }
            }
        }
    }
    vge::render::render_chrome(canvas, tr, &cmds, origin_x, origin_y);
}

fn draw_app_jump_labels<T: femtovg::Renderer>(
    canvas: &mut Canvas<T>,
    tr: &mut renderer::TerminalRenderer,
    path: &[String],
    previous: &[(char, vge::pick::PaintedJump)],
) -> Vec<(char, vge::pick::PaintedJump)> {
    let mut jumps: Vec<_> = tr
        .pick
        .jumps
        .iter()
        .filter(|jump| tr.pick.path(jump.path_id) == path)
        .collect();
    jumps.sort_by(|a, b| {
        a.regions[0]
            .y
            .total_cmp(&b.regions[0].y)
            .then(a.regions[0].x.total_cmp(&b.regions[0].x))
    });
    let visible: Vec<_> = (0..jumps.len()).collect();
    let assigned = assign_jump_labels(&visible, &HashSet::new(), HINT_LABEL_ALPHABET, |idx| {
        let jump = jumps[idx];
        previous
            .iter()
            .find(|(_, old)| {
                old.on_alt == jump.on_alt
                    && old.event.element_id == jump.event.element_id
                    && old.event.url == jump.event.url
            })
            .map(|(key, _)| *key)
    });
    let px = vge_ui::paint::Px {
        w: tr.cell_width,
        h: tr.cell_height,
    };
    let engine = vge_ui::style::engine();
    let mut commands = Vec::new();
    let labels = assigned
        .into_iter()
        .map(|(idx, key)| {
            let jump = jumps[idx];
            let (fill, ink) = jump_label_colors(key);
            engine.jump_label(
                &mut commands,
                px,
                jump.regions[0].x / px.w,
                jump.regions[0].y / px.h,
                key.encode_utf8(&mut [0; 4]),
                renderer::femto_to_command(fill),
                renderer::femto_to_command(ink),
            );
            (key, jump.clone())
        })
        .collect();
    vge::render::render_chrome(canvas, tr, &commands, 0.0, 0.0);
    labels
}

/// The leaf-local cell a VGE hint's label is drawn at: just past its
/// match end, on the run's line. `None` once the run is no longer
/// painted — the label is then simply not drawn.
fn vge_label_cell(
    tr: &renderer::TerminalRenderer,
    mark: &vge::pick::VgeHintMark,
    origin: (f32, f32),
    cell: (f32, f32),
) -> Option<(f32, f32)> {
    let item = tr
        .pick
        .find_text(&mark.path, mark.on_alt, mark.creation_seq, mark.cmd_index)?;
    let vge::pick::PickKind::Text { stops, .. } = item.kind else {
        return None;
    };
    let x = vge::pick::stop_x_for_byte(tr.pick.stops(stops), mark.end)?;
    let (dx, dy) = item
        .to_device
        .transform_point(item.local.x + x, item.local.y);
    let col = ((dx - origin.0) / cell.0).ceil();
    let row = ((dy - origin.1) / cell.1).floor();
    (col.is_finite() && row.is_finite()).then_some((col, row))
}

/// Distinct, readable background colour for a jump label with key `ch`,
/// paired with a glyph colour (black or white) chosen for contrast. Hues are
/// spread by the golden angle so different keys stay easy to tell apart. The
/// mapping is a pure function of `ch`, so a given key always renders the same
/// colour (stable across frames and match sets) yet the palette looks random.
fn jump_label_colors(ch: char) -> (Color, Color) {
    let hue = (ch as u32 as f32 * 137.508) % 360.0;
    let (r, g, b) = hsl_to_rgb(hue, 0.85, 0.55);
    // sRGB-weighted luminance picks the higher-contrast glyph colour.
    let luma = 0.299 * r as f32 + 0.587 * g as f32 + 0.114 * b as f32;
    let fg = if luma > 140.0 {
        Color::rgb(0, 0, 0)
    } else {
        Color::rgb(255, 255, 255)
    };
    (Color::rgb(r, g, b), fg)
}

/// Convert HSL (hue in degrees, saturation/lightness in `0..=1`) to 8-bit RGB.
fn hsl_to_rgb(h: f32, s: f32, l: f32) -> (u8, u8, u8) {
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let hp = h / 60.0;
    let x = c * (1.0 - (hp % 2.0 - 1.0).abs());
    let (r1, g1, b1) = match hp as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = l - c / 2.0;
    let to = |v: f32| (((v + m) * 255.0).round()).clamp(0.0, 255.0) as u8;
    (to(r1), to(g1), to(b1))
}

// ---------------------------------------------------------------------------
// Close confirmation
// ---------------------------------------------------------------------------

/// Prompt title and button labels. The parenthesised keys are the ones
/// `App::answer_close_prompt` accepts, so the panel never advertises a
/// binding the handler doesn't honour. Quitting is deliberately *not*
/// on Enter — Enter is the key most likely to be pressed blind, so it
/// cancels along with Esc, and only an explicit `y` closes the window.
const CLOSE_PROMPT_TITLE: &str = "Close veter?";
const CLOSE_PROMPT_CANCEL: &str = "Cancel (Esc)";
const CLOSE_PROMPT_QUIT: &str = "Quit (y)";

/// The two buttons of the close-confirmation panel.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PromptButton {
    Cancel,
    Quit,
}

/// A pixel rectangle: `(x, y, w, h)`, physical pixels.
type Rect = (f32, f32, f32, f32);

fn rect_contains(rect: Rect, x: f32, y: f32) -> bool {
    let (rx, ry, rw, rh) = rect;
    x >= rx && x < rx + rw && y >= ry && y < ry + rh
}

/// Geometry of the close-confirmation panel. Computed from the window
/// size and the cell metrics — so the panel scales with the configured
/// font — and shared by the drawing code and the pointer hit-test, so
/// the buttons the user sees are exactly the ones the click lands on.
struct ClosePromptLayout {
    panel: Rect,
    title_baseline_y: f32,
    cancel: Rect,
    quit: Rect,
}

impl ClosePromptLayout {
    /// Button under the pointer, if any.
    fn hit(&self, x: f32, y: f32) -> Option<PromptButton> {
        if rect_contains(self.cancel, x, y) {
            Some(PromptButton::Cancel)
        } else if rect_contains(self.quit, x, y) {
            Some(PromptButton::Quit)
        } else {
            None
        }
    }
}

fn close_prompt_layout(
    window_w_px: f32,
    window_h_px: f32,
    cell_w: f32,
    cell_h: f32,
    ascent: f32,
) -> ClosePromptLayout {
    // Everything is sized in cells so the panel keeps its proportions
    // across font sizes and HiDPI scales.
    let pad = cell_w * 2.0;
    let label_cells = CLOSE_PROMPT_CANCEL
        .chars()
        .count()
        .max(CLOSE_PROMPT_QUIT.chars().count()) as f32;
    let button_w = (label_cells + 4.0) * cell_w;
    let button_h = cell_h * 2.0;
    let gap = cell_w * 2.0;
    let buttons_w = button_w * 2.0 + gap;
    let title_w = CLOSE_PROMPT_TITLE.chars().count() as f32 * cell_w;

    let panel_w = buttons_w.max(title_w) + pad * 2.0;
    let panel_h = pad * 2.0 + cell_h + cell_h + button_h;
    let panel_x = ((window_w_px - panel_w) * 0.5).round();
    let panel_y = ((window_h_px - panel_h) * 0.5).round();

    let buttons_y = panel_y + panel_h - pad - button_h;
    let buttons_x = panel_x + (panel_w - buttons_w) * 0.5;

    ClosePromptLayout {
        panel: (panel_x, panel_y, panel_w, panel_h),
        title_baseline_y: panel_y + pad + ascent,
        cancel: (buttons_x, buttons_y, button_w, button_h),
        quit: (buttons_x + button_w + gap, buttons_y, button_w, button_h),
    }
}

/// Draw the close-confirmation panel over the whole window: a dimming
/// scrim, then the panel with its two buttons. Drawn last of everything
/// so it sits above the grid, portals, VGE chrome and search bar — it is
/// modal, and `window_event` routes keys and clicks to it while it is up.
///
/// The style engine paints it (`Engine::dialog`) from the layout here,
/// which `ClosePromptLayout::hit` reads too — so a click lands on the
/// button the engine drew there, under either engine.
fn draw_close_prompt<T: femtovg::Renderer>(
    canvas: &mut Canvas<T>,
    tr: &mut renderer::TerminalRenderer,
    hover: Option<PromptButton>,
    window_w_px: f32,
    window_h_px: f32,
) {
    let layout = close_prompt_layout(
        window_w_px,
        window_h_px,
        tr.cell_width,
        tr.cell_height,
        tr.ascent(),
    );
    let (cw, ch) = (tr.cell_width, tr.cell_height);
    let (px0, py0, pw, ph) = layout.panel;
    // Panel-relative cells, which is what the engine draws in.
    let cells = |(x, y, w, h): (f32, f32, f32, f32)| vge::codec::Rect {
        x: (x - px0) / cw,
        y: (y - py0) / ch,
        w: w / cw,
        h: h / ch,
    };
    // Cancel is the safe answer and the one Enter/Esc give; Quit is the
    // one you have to aim at.
    let button = |which, rect, label, kind| vge_ui::style::DialogButton {
        rect: cells(rect),
        label,
        kind,
        hot: hover == Some(which),
    };
    let buttons = [
        button(
            PromptButton::Cancel,
            layout.cancel,
            CLOSE_PROMPT_CANCEL,
            vge_ui::style::ButtonKind::Default,
        ),
        button(
            PromptButton::Quit,
            layout.quit,
            CLOSE_PROMPT_QUIT,
            vge_ui::style::ButtonKind::Danger,
        ),
    ];
    let inks = tr.host_inks();
    let dialog = vge_ui::style::Dialog {
        w: pw / cw,
        h: ph / ch,
        screen: cells((0.0, 0.0, window_w_px, window_h_px)),
        title: CLOSE_PROMPT_TITLE,
        title_y: (layout.title_baseline_y - tr.ascent() - py0) / ch,
        buttons: &buttons,
        inks: &inks,
    };
    let mut cmds = Vec::new();
    vge_ui::style::engine().dialog(&mut cmds, vge_ui::paint::Px { w: cw, h: ch }, &dialog);
    vge::render::render_chrome(canvas, tr, &cmds, px0, py0);
}

/// Encode keyboard modifiers into the bits xterm-style SGR mouse
/// encoding uses (shift=4, alt=8, ctrl=16). Used by both button and
/// motion forwarders. Shift is gated out of forwarding above, but the
/// bit is encoded defensively in case that ever changes.
fn encode_mouse_modifier_bits(modifiers: ModifiersState) -> u32 {
    let mut bits = 0;
    if modifiers.shift_key() {
        bits |= 4;
    }
    if modifiers.alt_key() {
        bits |= 8;
    }
    if modifiers.control_key() {
        bits |= 16;
    }
    bits
}

/// Answers a VGE `QueryHit` (§15) out of the pick index — the record
/// the render pass leaves of where each `DrawText` / `DrawImage`
/// actually landed.
///
/// Held as a plain borrow of the last frame's index rather than of the
/// whole renderer: resolving a hit needs no re-shaping (the character
/// boundaries were interned when the run was drawn) and no VGE state
/// (the engine turns the creation sequence back into an id itself), so
/// this can sit alongside the `&mut` borrows the byte pipeline holds.
struct PickTester<'a> {
    pick: &'a vge::pick::PickList,
    cell_w: f32,
    cell_h: f32,
}

impl veter_host::vge::state::HitTester for PickTester<'_> {
    fn hit_test(
        &self,
        scope: &[&str],
        x_cells: f32,
        y_cells: f32,
    ) -> Option<veter_host::vge::state::RawHit> {
        self.pick
            .query(scope, x_cells, y_cells, self.cell_w, self.cell_h)
    }
}

/// Where a mouse report says the pointer is. Which half of this the
/// wire carries is the encoding's business: SGR-Pixels (?1016) spells
/// `px`/`py`, every other encoding spells `col`/`row`. Both are
/// carried together because the caller resolves the pointer once and
/// cannot know which the host program negotiated.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct MousePos {
    /// 1-indexed host grid cell.
    col: u32,
    row: u32,
    /// 1-indexed pixel within the host text area — the same physical
    /// pixels `ws_xpixel` / `ws_ypixel` count, so a client divides by
    /// `ws_xpixel / ws_col` to recover the cell. Origin is the text
    /// area's top-left, which for veter is also the window's: there is
    /// no padding to subtract.
    px: u32,
    py: u32,
}

/// Spell one mouse report in the encoding the host program negotiated.
/// `None` means "send nothing": reporting is off, or this event is not
/// reportable in this mode, or the position is not representable in
/// this encoding.
///
/// Emitting SGR unconditionally would be wrong even though every
/// modern program negotiates it: a program receives `ESC [ < …` only
/// if it enabled DECSET 1006, and ncurses enables 1006 only when its
/// terminfo entry carries `XM`. Older entries don't, so ncurses
/// matches `kmous=\E[M` and the unrecognised report reaches the
/// application as literal keystrokes.
///
/// `vmux::encode_mouse_report` is the same rule one layer down, for a
/// portal's inner program (`doc/portal-extension.md` §11). It keys off
/// the §8.9 encoding *codes* rather than these vt100 enums — and it
/// also spells urxvt (1015), which vt100 does not model — so the two
/// stay separate; keep them in step. It takes one coordinate pair
/// rather than a `MousePos` because by then the client has already
/// resolved which space the portal wants.
/// The kitty keyboard protocol's "disambiguate escape codes" flag —
/// bit 0 of the progressive-enhancement set, and the only one veter
/// encodes (the vt100 fork masks the rest off on the way in, so a
/// program is never told yes for a report that never comes).
const KITTY_KBD_DISAMBIGUATE: u8 = 0b0000_0001;

/// The protocol's modifier parameter: 1 + the modifier bits, where
/// shift is 1, alt 2, ctrl 4 and super 8. A parameter of 1 therefore
/// means "no modifiers", which is also its default when the field is
/// left out entirely.
fn kitty_modifier_param(mods: ModifiersState) -> u32 {
    let mut bits = 0;
    if mods.shift_key() {
        bits |= 0b1;
    }
    if mods.alt_key() {
        bits |= 0b10;
    }
    if mods.control_key() {
        bits |= 0b100;
    }
    if mods.super_key() {
        bits |= 0b1000;
    }
    1 + bits
}

/// `CSI <codepoint> ; <modifiers> u`, with the modifier field dropped
/// when there are none — which is what makes a plain Esc `CSI 27 u`.
fn kitty_csi_u(codepoint: u32, mods: ModifiersState) -> Vec<u8> {
    match kitty_modifier_param(mods) {
        1 => format!("\x1b[{codepoint}u").into_bytes(),
        m => format!("\x1b[{codepoint};{m}u").into_bytes(),
    }
}

/// Encode a key under the "disambiguate escape codes" flag.
///
/// `None` means the flag leaves this key on its legacy encoding and the
/// caller should carry on as before. The flag's scope is Esc plus the
/// `alt+key`, `ctrl+key`, `ctrl+alt+key` and `shift+alt+key` chords —
/// exactly the ones whose legacy forms are ambiguous, because they are
/// an ESC prefix or a C0 byte. Plain text, Enter, Tab, Backspace and
/// the cursor and function keys keep the bytes they always had; they
/// are unambiguous already, and re-encoding them is what the *other*
/// flags are for.
///
/// Esc is the whole point: as `CSI 27 u` it is a complete sequence, so
/// nothing downstream has to start a timer to find out whether more is
/// coming.
fn encode_kitty_disambiguated(key: &Key, mods: ModifiersState) -> Option<Vec<u8>> {
    if matches!(key, Key::Named(NamedKey::Escape)) {
        return Some(kitty_csi_u(27, mods));
    }
    // Shift alone never makes a legacy encoding ambiguous — that is
    // just a capital letter — so it only counts here alongside alt.
    if !(mods.control_key() || mods.alt_key()) {
        return None;
    }
    let codepoint = match key {
        Key::Character(s) => {
            let mut chars = s.chars();
            let c = chars.next()?;
            if chars.next().is_some() {
                // A multi-character logical key (dead-key composition)
                // has no single codepoint to name.
                return None;
            }
            // The protocol names the *unshifted* key and reports shift
            // separately, so ctrl+shift+a is codepoint 97 with shift in
            // the modifier field rather than codepoint 65.
            u32::from(c.to_ascii_lowercase())
        }
        Key::Named(NamedKey::Space) => 32,
        _ => return None,
    };
    Some(kitty_csi_u(codepoint, mods))
}

fn encode_mouse_report(
    mode: vt100::MouseProtocolMode,
    encoding: vt100::MouseProtocolEncoding,
    button: u32,
    pos: MousePos,
    press: bool,
) -> Option<Vec<u8>> {
    use vt100::{MouseProtocolEncoding as Enc, MouseProtocolMode as Mode};
    if mode == Mode::None {
        return None;
    }
    // X10 (DECSET 9) reports presses only, whatever the encoding.
    if !press && mode == Mode::Press {
        return None;
    }
    // The two SGR encodings share every byte of their framing and
    // differ only in what the two coordinates mean (?1016 is "1006
    // but in pixels"), so they are one branch. Both are also the only
    // encodings that spell a release as its own final byte; the legacy
    // ones report button 3, keeping the modifier and motion bits.
    if encoding == Enc::Sgr || encoding == Enc::SgrPixels {
        let (x, y) = if encoding == Enc::SgrPixels {
            (pos.px, pos.py)
        } else {
            (pos.col, pos.row)
        };
        let final_byte = if press { 'M' } else { 'm' };
        return Some(format!("\x1b[<{button};{x};{y}{final_byte}").into_bytes());
    }
    let (col, row) = (pos.col, pos.row);
    let button = if press { button } else { (button & !0b11) | 3 };
    let (cb, cx, cy) = (button + 32, col + 32, row + 32);
    let mut out = b"\x1b[M".to_vec();
    if encoding == Enc::Utf8 {
        // 1005: the same values as code points, so a cell past 223
        // still fits (up to 2015).
        for v in [cb, cx, cy] {
            let ch = char::from_u32(v)?;
            let mut buf = [0u8; 4];
            out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
        }
        return Some(out);
    }
    // Legacy: one byte each, so anything past column/row 223 is
    // unreportable. Drop it rather than name the wrong cell — xterm
    // does the same.
    for v in [cb, cx, cy] {
        out.push(u8::try_from(v).ok()?);
    }
    Some(out)
}

impl App {
    fn new(proxy: EventLoopProxy<()>, config: config::Config, entry_command: pty::Program) -> Self {
        let keys = config.key_bindings();
        let hint_config = config.hint_config();
        let theme = config.theme();
        let font_px = config.font.size_px();
        Self {
            theme,
            font_px,
            window: None,
            gl_surface: None,
            gl_context: None,
            canvas: None,
            parser: None,
            pty: None,
            term_renderer: None,
            rx: None,
            reader_stop: None,
            handoff: None,
            vge: None,
            prt: None,
            vft: None,
            vss: None,
            ses: None,
            vss_pre_attach_backup: None,
            proxy,
            modifiers: ModifiersState::empty(),
            cursor_pos: None,
            clipboard: clipboard::ClipboardManager::new(),
            selection: None,
            vge_selection: None,
            pending_image_click: None,
            autoscroll_deadline: None,
            title_stack: Vec::new(),
            window_focused: true,
            blink_on: true,
            blink_deadline: None,
            last_frame: None,
            redraw_deadline: None,
            reader_stats: Arc::new(ReaderStats::new()),
            trace: FrameTrace::new(),
            last_click: None,
            mouse_buttons_held: 0,
            jump_pressed: false,
            jump_right_pressed: false,
            last_motion_report: None,
            search: None,
            app_jump_path: Vec::new(),
            app_jump_labels: Vec::new(),
            config,
            keys,
            hint_config,
            selection_fresh: false,
            entry_command,
            close_prompt: false,
            close_prompt_pressed: None,
            pty_backlog: false,
            pty_wake_pending: Arc::new(AtomicBool::new(false)),
            window_title: APP_NAME.to_string(),
        }
    }

    /// Geometry of the close-confirmation panel for the current window,
    /// or `None` before the renderer/window exist. Same call the drawing
    /// code makes, so pointer hit-tests agree with what is on screen.
    fn close_prompt_layout(&self) -> Option<ClosePromptLayout> {
        let window = self.window.as_ref()?;
        let tr = self.term_renderer.as_ref()?;
        let size = window.inner_size();
        Some(close_prompt_layout(
            size.width as f32,
            size.height as f32,
            tr.cell_width,
            tr.cell_height,
            tr.ascent(),
        ))
    }

    /// Button the pointer is currently over, for the hover highlight.
    fn close_prompt_hover(&self) -> Option<PromptButton> {
        let pos = self.cursor_pos?;
        self.close_prompt_layout()?.hit(pos.x as f32, pos.y as f32)
    }

    /// Map a key press to a prompt answer. Only `y` quits; Esc, `n` and
    /// Enter all cancel — Enter is the key most likely to be hit blind
    /// by someone still typing at the shell, so it must not be the one
    /// that closes the window. Everything else is swallowed rather than
    /// reaching the PTY, so a stray keystroke can neither quit nor leak
    /// into the shell behind the panel.
    fn answer_close_prompt(&self, event: &winit::event::KeyEvent) -> Option<PromptButton> {
        match &event.logical_key {
            Key::Named(NamedKey::Escape) | Key::Named(NamedKey::Enter) => {
                Some(PromptButton::Cancel)
            }
            Key::Character(s) => match s.as_str() {
                "y" | "Y" => Some(PromptButton::Quit),
                "n" | "N" => Some(PromptButton::Cancel),
                _ => None,
            },
            _ => None,
        }
    }

    /// Snapshot the focus chain as an owned `Vec<String>` so callers
    /// can drop the borrow on `self.prt` before doing further mutation.
    fn focused_leaf_path(&self) -> Vec<String> {
        self.prt
            .as_ref()
            .map(|p| {
                p.state
                    .focus_chain()
                    .iter()
                    .map(|s| s.to_string())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Rebuild the search text index against the target parser named by
    /// the current `SearchState::target_path`, returning it alongside
    /// the viewport it was built for. Returns None if state is missing
    /// or the path no longer resolves; in that case the caller leaves
    /// `cache` as None and `matches` empty.
    ///
    /// The scope is the mode's: a typed query is answered from the whole
    /// buffer (the match counter and `n`/`N` are about every match, not
    /// the visible ones), while hint mode indexes one viewport — its
    /// labels never describe anything off screen, and a full-buffer
    /// rescan per scroll step costs tens of milliseconds on a filled
    /// 5000-line pane.
    fn rebuild_search_index(&self) -> Option<SearchIndex> {
        let search = self.search.as_ref()?;
        let path = search.target_path.as_slice();
        let content = self.leaf_fingerprint(path)?;
        let (screen, top) = self.target_screen(path)?;
        match search.mode {
            OverlayMode::Query => Some(SearchIndex {
                text: search::extract_indexed_text(screen, top),
                scope: CacheScope::WholeBuffer,
                content,
            }),
            OverlayMode::Hints { .. } => {
                let viewport_top = top - self.target_view_offset(path)? as i64;
                let rows = screen.size().0;
                let window = (viewport_top, viewport_top + rows as i64 - 1);
                Some(SearchIndex {
                    text: search::extract_indexed_window(screen, top, window.0, window.1),
                    scope: CacheScope::Window(window),
                    content,
                })
            }
        }
    }

    /// The leaf buffer at `path` and its `top_of_live_screen` — the two
    /// halves of "where in the target's history am I reading". Shared by
    /// everything that reads the grid: the index rebuild and the
    /// fingerprint that decides whether one is owed.
    ///
    /// The anchor comes from the engine that *owns* the leaf. Host
    /// parser: top-level `prt.top_of_live_screen()`. Portal parser: the
    /// containing portal's `children` sub-engine, matching the
    /// convention documented on `extract_text_from_parser`.
    fn target_screen(&self, path: &[String]) -> Option<(&vt100::Screen, i64)> {
        if path.is_empty() {
            return Some((
                self.parser.as_ref()?.screen(),
                self.prt.as_ref()?.top_of_live_screen(),
            ));
        }
        let content = resolve_portal_content(self.prt.as_ref()?, path)?;
        Some((content.vt.screen(), content.children.top_of_live_screen()))
    }

    /// `top_of_live_screen` of the engine that owns the leaf at `path`.
    fn target_top_of_live_screen(&self, path: &[String]) -> Option<i64> {
        self.target_screen(path).map(|(_, top)| top)
    }

    /// How far the leaf at `path` is scrolled back, in the units the
    /// renderer projects with.
    ///
    /// The host parser owns its offset (`Screen::scrollback`), but a
    /// portal's belongs to the *view* (`Portal::view_offset`, see
    /// `cmd_set_portal_scrollback`): the buffer stays live so two forked
    /// views can sit at different positions over it, and the render path
    /// reads through `cell_at(view_offset, ..)`. Asking the portal's own
    /// vt100 therefore always answers 0 — which is what pinned every
    /// viewport calculation in the overlay to the bottom of a pane no
    /// matter where the user had scrolled it.
    fn target_view_offset(&self, path: &[String]) -> Option<usize> {
        if path.is_empty() {
            return Some(self.parser.as_ref()?.screen().scrollback());
        }
        let prt = self.prt.as_ref()?;
        let mut set = prt.state.current();
        for id in &path[..path.len() - 1] {
            set = set.content(id.as_str())?.children.state.current();
        }
        let id = path[path.len() - 1].as_str();
        Some(set.portals.get(id)?.view_offset(set.content(id)?))
    }

    /// Rows and columns of the leaf at `path`.
    fn target_size(&self, path: &[String]) -> Option<(u16, u16)> {
        self.target_screen(path).map(|(screen, _)| screen.size())
    }

    /// Viewport geometry of the search target: the absolute line at the
    /// top of the visible rows, plus that leaf's `(rows, cols)`.
    fn target_viewport(&self, path: &[String]) -> Option<(i64, u16, u16)> {
        let top = self.target_top_of_live_screen(path)?;
        let (rows, cols) = self.target_size(path)?;
        let offset = self.target_view_offset(path)?;
        Some((top - offset as i64, rows, cols))
    }

    /// Set `search.current` to the first match that falls within the
    /// currently-visible viewport rows. Returns `true` and leaves the
    /// scroll unchanged on success; returns `false` if there is no
    /// active search, no matches, or no match is visible right now.
    fn select_first_visible_match(&mut self) -> bool {
        let (path, is_empty) = match self.search.as_ref() {
            Some(s) => (s.target_path.clone(), s.matches.is_empty()),
            None => return false,
        };
        if is_empty {
            return false;
        }
        let Some((viewport_top, rows, _)) = self.target_viewport(&path) else {
            return false;
        };
        let viewport_bot = viewport_top + rows as i64;
        let Some(search) = self.search.as_mut() else {
            return false;
        };
        for (i, m) in search.matches.iter().enumerate() {
            if m.line >= viewport_top && m.line < viewport_bot {
                search.current = i;
                return true;
            }
        }
        false
    }

    /// Scroll the target parser so the current match is centered in
    /// the viewport. No-op if no search session, no matches, or the
    /// target path no longer resolves.
    fn scroll_to_current_match(&mut self) {
        let Some(search) = self.search.as_ref() else {
            return;
        };
        if search.matches.is_empty() {
            return;
        }
        let m = search.matches[search.current];
        let path = search.target_path.clone();
        let rows = self.target_size(&path).map_or(0, |(r, _)| r as i64);
        self.set_target_scrollback(&path, prt::ScrollTarget::Line(m.line - rows / 2));
    }

    /// Where the leaf at `path` is looking, as a target that puts it
    /// back there: `Live`, or the line at the top of its view.
    fn target_view_position(&self, path: &[String]) -> prt::ScrollTarget {
        match self.target_viewport(path) {
            Some((top, _, _)) if self.target_view_offset(path).unwrap_or(0) > 0 => {
                prt::ScrollTarget::Line(top)
            }
            _ => prt::ScrollTarget::Live,
        }
    }

    /// Move the target leaf's view to `to`. For the host parser this
    /// mutates `screen().set_scrollback` directly; for a portal parser,
    /// scroll mode is owned by the portal's client (e.g. vmux's
    /// `PaneScroll`), so we emit `EVT_PORTAL_SCROLL_SET` and let the
    /// client round-trip back with a `SetPortalScrollback` carrying the
    /// same target. Same desync-avoidance discipline as the drag-select
    /// autoscroll path; see [`Self::autoscroll_step`].
    ///
    /// A line rather than an offset is what makes the portal path
    /// exact: the pane may print while the event is in flight, and a
    /// distance from live would land that many rows off.
    fn set_target_scrollback(&mut self, path: &[String], to: prt::ScrollTarget) {
        if path.is_empty() {
            let top = self.prt.as_ref().map_or(0, |p| p.top_of_live_screen());
            if let Some(parser) = &mut self.parser {
                let current = parser.screen().scrollback() as i64;
                let offset = match to {
                    prt::ScrollTarget::Live => 0,
                    prt::ScrollTarget::Delta(n) => current + i64::from(n),
                    prt::ScrollTarget::Line(line) => top.saturating_sub(line),
                };
                parser.screen_mut().set_scrollback(offset.max(0) as usize);
            }
            return;
        }
        if let (Some(prt), Some(pty)) = (self.prt.as_mut(), self.pty.as_ref()) {
            if prt.emit_scroll_set_for_path(path, to) {
                prt.flush_pending_events();
                let bytes = prt.take_responses();
                if !bytes.is_empty() {
                    let _ = pty.write_all(&bytes);
                }
            }
        }
    }

    /// Scroll the leaf at `path` by `lines`, positive = back into
    /// history.
    ///
    /// Relative, not read-the-offset-and-set-it: a portal's offset is
    /// owned by its client, so a locally computed absolute target is
    /// stale for as long as the round trip takes — two wheel ticks in
    /// one frame would both start from the offset the client last
    /// confirmed, and the second would ask for the position the first
    /// already asked for. `EVT_PORTAL_SCROLL_DELTA` leaves the addition
    /// to the side that owns the number, and enters the client's scroll
    /// mode on the way (`vmux`'s `wheel_scroll`).
    fn scroll_target_by_lines(&mut self, path: &[String], lines: isize) {
        if lines == 0 {
            return;
        }
        if path.is_empty() {
            if let Some(parser) = &mut self.parser {
                let current = parser.screen().scrollback() as isize;
                parser
                    .screen_mut()
                    .set_scrollback((current + lines).max(0) as usize);
            }
            return;
        }
        let delta = lines.clamp(i32::MIN as isize, i32::MAX as isize) as i32;
        if let (Some(prt), Some(pty)) = (self.prt.as_mut(), self.pty.as_ref())
            && prt.emit_scroll_delta_for_path(path, delta)
        {
            prt.flush_pending_events();
            let bytes = prt.take_responses();
            if !bytes.is_empty() {
                let _ = pty.write_all(&bytes);
            }
        }
    }

    /// Adjust the search-target parser's scrollback by `pages` *pages*
    /// (one page = the parser's visible rows). Positive = back into
    /// history, negative = toward live. No-op when no search session
    /// is active.
    fn search_scroll_by_pages(&mut self, pages: isize) {
        let Some(search) = self.search.as_ref() else {
            return;
        };
        let path = search.target_path.clone();
        let Some((rows, _)) = self.target_size(&path) else {
            return;
        };
        self.scroll_target_by_lines(&path, pages * rows as isize);
    }

    /// Adjust the search-target parser's scrollback by raw `lines`.
    /// Positive = back into history. Used by the wheel handler while
    /// the search bar is open.
    fn search_scroll_by_lines(&mut self, lines: isize) {
        let Some(search) = self.search.as_ref() else {
            return;
        };
        let path = search.target_path.clone();
        self.scroll_target_by_lines(&path, lines);
    }

    /// Drop the cached search index if this PTY tick actually changed
    /// the target, so the next `recompute_search_matches` rebuilds
    /// against the new state. No-op when no search session is active,
    /// and — the case worth having — when the tick was somebody else's:
    /// a client answering our own scroll request, or a multiplexer
    /// repainting chrome on the host grid while the session targets one
    /// of its panes. See [`LeafFingerprint`].
    fn invalidate_search_cache(&mut self) {
        let Some(search) = self.search.as_ref() else {
            return;
        };
        let fresh = self.leaf_fingerprint(search.target_path.as_slice());
        let unchanged = match (&fresh, search.cache.as_ref()) {
            (Some(fresh), Some(cache)) => fresh.matches(&cache.content),
            _ => false,
        };
        if unchanged {
            return;
        }
        if let Some(search) = self.search.as_mut() {
            search.cache = None;
        }
        // Recompute eagerly so the match list (and `current`) reflect
        // any new lines without waiting for the next keystroke.
        self.recompute_search_matches();
    }

    /// Fingerprint the leaf at `path` — the live screen's row hashes
    /// plus the two anchors that place it in the buffer.
    fn leaf_fingerprint(&self, path: &[String]) -> Option<LeafFingerprint> {
        let (screen, top) = self.target_screen(path)?;
        Some(LeafFingerprint {
            top,
            fill: screen.scrollback_fill(),
            live: prt::portal::RowDamage::from_screen_at(screen, 0),
        })
    }

    /// Rescan when the viewport has moved out from under a windowed
    /// index. No-op for a whole-buffer one, and for a window that still
    /// covers the rows on screen — so a still screen costs one
    /// comparison per frame.
    ///
    /// Hint mode indexes one viewport (see [`Self::rebuild_search_index`]),
    /// and a scroll changes no bytes, so nothing in the PTY path
    /// invalidates it: without this, scrolling would leave the labels
    /// describing rows that have left the screen. Called once per frame
    /// ahead of [`Self::recompute_labels`], which is where every other
    /// "make the overlay agree with what is about to be drawn" step
    /// already lives.
    fn sync_search_index_to_viewport(&mut self) {
        let Some(search) = self.search.as_ref() else {
            return;
        };
        let Some(CacheScope::Window(window)) = search.cache.as_ref().map(|c| c.scope) else {
            return;
        };
        let path = search.target_path.as_slice();
        let Some((viewport_top, rows, _)) = self.target_viewport(path) else {
            return;
        };
        if window == (viewport_top, viewport_top + rows as i64 - 1) {
            return;
        }
        if let Some(search) = self.search.as_mut() {
            search.cache = None;
        }
        self.recompute_search_matches();
    }

    /// Recompute `SearchState::matches` against the cached (or freshly
    /// rebuilt) text index. Clamps `current` to the new match count
    /// (preserves navigation position across PTY-driven invalidations).
    /// Cheap when the cache is warm (just runs `memmem` over each
    /// row); rebuilds the cache only on first call after open or
    /// invalidation.
    fn recompute_search_matches(&mut self) {
        if self.search.is_none() {
            return;
        }
        if self.search.as_ref().unwrap().cache.is_none() {
            let rebuilt = self.rebuild_search_index();
            if let Some(search) = self.search.as_mut() {
                search.cache = rebuilt;
            }
        }
        // Produce the match list against an immutable borrow, so hint
        // mode can read `self.hint_config` at the same time.
        let Some(search) = self.search.as_ref() else {
            return;
        };
        let (matches, kinds) = match (&search.mode, &search.cache) {
            (_, None) => (Vec::new(), Vec::new()),
            (OverlayMode::Query, Some(idx)) => (
                search::find_matches(&idx.text, &search.query, search.case_insensitive),
                Vec::new(),
            ),
            (OverlayMode::Hints { .. }, Some(idx)) => {
                hints::find_hints(&idx.text, &self.hint_config)
                    .into_iter()
                    .map(|h| (h.span, h.kind))
                    .unzip()
            }
        };
        let Some(search) = self.search.as_mut() else {
            return;
        };
        if let OverlayMode::Hints { kinds: slot } = &mut search.mode {
            *slot = kinds;
        }
        search.matches = matches;
        if search.matches.is_empty() {
            search.current = 0;
        } else if search.current >= search.matches.len() {
            search.current = search.matches.len() - 1;
        }
    }

    /// Recompute the flash-style jump labels for the currently-visible
    /// matches of the target leaf. Each visible match (in reading order)
    /// gets a char from [`JUMP_LABEL_ALPHABET`], skipping any char that
    /// could *continue* the query — the cell right after a match — so a
    /// label keypress can never be mistaken for query input. Off-screen
    /// matches get no label (still reachable via `n`/`N`); if visible
    /// matches outnumber the usable alphabet the leftmost ones win and
    /// the rest stay highlighted-but-unlabelled.
    ///
    /// Called once per frame at the top of `RedrawRequested`, so the
    /// stored labels always equal what was last drawn — which is exactly
    /// what the user sees when they press a label key.
    fn recompute_labels(&mut self) {
        // Incremental-expansion mode: a single committed label sits just
        // past the *next* word — the one the next press would add — so it
        // visibly marches forward as the selection grows. Dropped once no
        // word remains (whole line selected), the terminal state.
        if let Some(exp) = self.search.as_ref().and_then(|s| s.expand.clone()) {
            let mut labels = Vec::new();
            if let Some((next_line, next_col)) = self.next_word_end(&exp.target, exp.head) {
                let path = match &exp.target {
                    SelectionTarget::Host => Vec::new(),
                    SelectionTarget::Portal(p) => p.clone(),
                };
                let cols = self.target_size(&path).map_or(0, |(_, c)| c);
                let anchor_col = if next_col + 1 < cols {
                    next_col + 1
                } else {
                    next_col
                };
                // The whole-line marker rides along while expanding, so
                // the shortcut past the remaining words stays in view.
                let line_anchor = self.whole_line_anchor(
                    &exp.target,
                    exp.head.0,
                    cols,
                    (next_line, anchor_col),
                    &mut std::collections::HashSet::new(),
                );
                labels.push(JumpLabel {
                    target: JumpTarget::Grid {
                        // The word the next press adds. Informational
                        // only: expansion dispatches on `ExpandState`,
                        // not on this.
                        span: search::MatchSpan {
                            line: next_line,
                            col_start: next_col,
                            end_line: next_line,
                            col_end: next_col + 1,
                        },
                        anchor_line: next_line,
                        anchor_col,
                        line_anchor,
                    },
                    kind: None,
                    ch: exp.ch,
                });
            }
            if let Some(s) = self.search.as_mut() {
                s.labels = labels;
            }
            return;
        }
        let (path, hints_mode) = match self.search.as_ref() {
            Some(s) => (s.target_path.clone(), s.mode.is_hints()),
            None => return,
        };
        let clear = |app: &mut Self| {
            if let Some(s) = app.search.as_mut() {
                s.labels.clear();
                s.vge_hints.clear();
            }
        };
        let Some((viewport_top, rows, cols)) = self.target_viewport(&path) else {
            clear(self);
            return;
        };
        if hints_mode {
            self.recompute_hint_labels(&path, viewport_top, rows, cols);
            return;
        }

        // Typed-query mode: only grid text is indexed, so every candidate
        // comes from `search.matches`.
        if let Some(s) = self.search.as_mut() {
            s.vge_hints.clear();
        }
        let has_matches = self.search.as_ref().is_some_and(|s| !s.matches.is_empty());
        if !has_matches {
            clear(self);
            return;
        }
        let assigned = {
            let Some(search) = self.search.as_ref() else {
                return;
            };
            // line -> cache row, for O(1) exclusion-char lookup.
            let mut line_row: std::collections::HashMap<i64, usize> =
                std::collections::HashMap::new();
            if let Some(cache) = &search.cache {
                for (i, r) in cache.text.rows.iter().enumerate() {
                    line_row.insert(r.line, i);
                }
            }
            let mut excluded: std::collections::HashSet<char> = std::collections::HashSet::new();
            let mut visible: Vec<usize> = Vec::new();
            for (idx, m) in search.matches.iter().enumerate() {
                // Build the exclusion set from *every* match in the buffer,
                // not just the on-screen ones. A label char is only genuine
                // if appending it to the query narrows to nothing anywhere —
                // otherwise `would_narrow` in handle_search_key_input (which
                // searches the whole buffer) swallows the keystroke as query
                // input, and the label the user sees does nothing. The
                // continuation char of any match — visible or scrolled off —
                // is exactly such a query-refining key, so exclude it.
                if let Some(cache) = &search.cache
                    && let Some(&ri) = line_row.get(&m.line)
                    && let Some(c) = char_at_col(&cache.text.rows[ri], m.col_end)
                {
                    let c = if search.case_insensitive {
                        c.to_ascii_lowercase()
                    } else {
                        c
                    };
                    excluded.insert(c);
                }
                let row_i = m.line - viewport_top;
                if row_i < 0 || row_i >= rows as i64 {
                    continue;
                }
                visible.push(idx);
            }
            // Last frame's letters, keyed by where each match starts.
            let previous: std::collections::HashMap<LabelKey, char> = search
                .labels
                .iter()
                .map(|l| (label_key(&l.target), l.ch))
                .collect();
            let matches = &search.matches;
            assign_jump_labels(&visible, &excluded, JUMP_LABEL_ALPHABET, |idx| {
                let m = matches[idx];
                previous.get(&LabelKey::Grid(m.line, m.col_start)).copied()
            })
        };

        // Anchor each label just past the end of its match's word, so the
        // glyph sits on the trailing whitespace rather than over the text.
        // The word range is the same one the copy action will grab.
        let target = if path.is_empty() {
            SelectionTarget::Host
        } else {
            SelectionTarget::Portal(path)
        };
        let mut jump_labels: Vec<JumpLabel> = Vec::with_capacity(assigned.len());
        // Logical lines that already carry a whole-line marker, keyed by
        // the head of their wrap chain so two matches in one wrapped
        // paragraph don't each get one.
        let mut lines_marked: std::collections::HashSet<i64> = std::collections::HashSet::new();
        for (idx, ch) in assigned {
            let Some(m) = self
                .search
                .as_ref()
                .and_then(|s| s.matches.get(idx).copied())
            else {
                continue;
            };
            let (anchor_line, anchor_col) = match self.find_word_range(&target, m.line, m.col_start)
            {
                Some((_, (e_line, e_col))) if e_col + 1 < cols => (e_line, e_col + 1),
                Some((_, (e_line, e_col))) => (e_line, e_col),
                // Match start isn't a word cell (e.g. query was
                // whitespace) — fall back to the match start.
                None => (m.line, m.col_start),
            };
            let line_anchor = self.whole_line_anchor(
                &target,
                m.line,
                cols,
                (anchor_line, anchor_col),
                &mut lines_marked,
            );
            jump_labels.push(JumpLabel {
                target: JumpTarget::Grid {
                    span: m,
                    anchor_line,
                    anchor_col,
                    line_anchor,
                },
                kind: None,
                ch,
            });
        }
        if let Some(s) = self.search.as_mut() {
            s.labels = jump_labels;
        }
    }

    /// Hint mode's label pass: grid hints and hints inside VGE `DrawText`
    /// runs, merged into one screen-reading-order list and labelled from
    /// [`HINT_LABEL_ALPHABET`].
    ///
    /// VGE geometry comes from the render pass's pick index — the same
    /// measurements that painted the glyphs — rather than from a second
    /// layout walk. The index is the one the previous frame built; text
    /// is read from live state, so only a run that appeared or moved
    /// since that frame waits one frame for its label.
    fn recompute_hint_labels(&mut self, path: &[String], viewport_top: i64, rows: u16, cols: u16) {
        struct Cand {
            key: LabelKey,
            pos: (f32, f32),
            target: JumpTarget,
            kind: Option<hints::HintKind>,
        }

        let (origin_x, origin_y, cell_w, cell_h) = match self.term_renderer.as_ref() {
            Some(tr) => (
                tr.pick.path_origin(path).map_or(0.0, |o| o.0),
                tr.pick.path_origin(path).map_or(0.0, |o| o.1),
                tr.cell_width,
                tr.cell_height,
            ),
            None => (0.0, 0.0, 1.0, 1.0),
        };
        let (leaf_w, leaf_h) = (cols as f32 * cell_w, rows as f32 * cell_h);
        let mut hits = self.scan_vge_hints(path);
        // Only what is inside the target leaf's rectangle can show a
        // label; a run painted beyond the clip must not answer a key the
        // user cannot see. The renderer highlights exactly the marks
        // stored here, so filtering before the store keeps "labelled"
        // and "washed" the same set.
        hits.retain(|hit| {
            let (x, y) = hit.anchor;
            (origin_x..origin_x + leaf_w).contains(&x) && (origin_y..origin_y + leaf_h).contains(&y)
        });
        if let Some(s) = self.search.as_mut() {
            s.vge_hints = hits.iter().map(|h| h.mark.clone()).collect();
        }

        let mut cands: Vec<Cand> = Vec::new();
        {
            let Some(search) = self.search.as_ref() else {
                return;
            };
            for (idx, m) in search.matches.iter().enumerate() {
                // The label lands on `end_line`, so that row decides
                // whether the hint is on screen — a hint whose start is
                // just above the viewport edge still has a label to
                // draw.
                let row_i = m.end_line - viewport_top;
                if !(0..rows as i64).contains(&row_i) {
                    continue;
                }
                cands.push(Cand {
                    key: LabelKey::Grid(m.line, m.col_start),
                    pos: (
                        origin_x + f32::from(m.col_end) * cell_w,
                        origin_y + row_i as f32 * cell_h,
                    ),
                    target: JumpTarget::Grid {
                        span: *m,
                        anchor_line: m.end_line,
                        anchor_col: m.col_end.min(cols.saturating_sub(1)),
                        // No whole-line markers in hint mode: the span
                        // is exact, so "take the line" has nothing to
                        // add and a screen of thirty hints would carry
                        // thirty markers.
                        line_anchor: None,
                    },
                    kind: search.hint_kind(idx),
                });
            }
        }
        for hit in hits {
            let mark = hit.mark;
            cands.push(Cand {
                key: LabelKey::Vge(
                    mark.path.clone(),
                    mark.on_alt,
                    mark.creation_seq,
                    mark.cmd_index,
                    mark.start,
                    mark.end,
                ),
                pos: hit.anchor,
                kind: Some(mark.kind),
                target: JumpTarget::Vge(mark),
            });
        }
        cands.sort_by(|a, b| {
            a.pos
                .1
                .total_cmp(&b.pos.1)
                .then(a.pos.0.total_cmp(&b.pos.0))
        });

        let previous: std::collections::HashMap<LabelKey, char> = self
            .search
            .as_ref()
            .map(|s| {
                s.labels
                    .iter()
                    .map(|l| (label_key(&l.target), l.ch))
                    .collect()
            })
            .unwrap_or_default();
        let visible: Vec<usize> = (0..cands.len()).collect();
        let reserved = if path == self.app_jump_path {
            self.app_jump_labels.iter().map(|(key, _)| *key).collect()
        } else {
            HashSet::new()
        };
        let assigned = assign_jump_labels(&visible, &reserved, HINT_LABEL_ALPHABET, |idx| {
            previous.get(&cands[idx].key).copied()
        });
        let labels: Vec<JumpLabel> = assigned
            .into_iter()
            .filter_map(|(idx, ch)| {
                let cand = cands.get(idx)?;
                Some(JumpLabel {
                    target: cand.target.clone(),
                    kind: cand.kind,
                    ch,
                })
            })
            .collect();
        if let Some(s) = self.search.as_mut() {
            s.labels = labels;
        }
    }

    /// Detect hints in the VGE `DrawText` runs the target leaf painted
    /// last frame.
    ///
    /// Text is read from live engine state (so a run rewritten since
    /// that frame is scanned as it is now); the geometry — where the
    /// match ends in device pixels — comes from the pick index, whose
    /// stops are the character boundaries the draw itself measured.
    fn scan_vge_hints(&self, path: &[String]) -> Vec<VgeHintHit> {
        let Some(tr) = self.term_renderer.as_ref() else {
            return Vec::new();
        };
        let Some(state) = self.vge_state_for_path(path) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for item in tr.pick.items_in_path(path) {
            let vge::pick::PickKind::Text { stops, .. } = item.kind else {
                continue;
            };
            let Some(vge::command::DrawCmd::DrawText { text, .. }) = item.resolve(state) else {
                continue;
            };
            for h in hints::find_hints_in_text(text, &self.hint_config) {
                let Some(x) = vge::pick::stop_x_for_byte(tr.pick.stops(stops), h.end) else {
                    continue;
                };
                let stops = tr.pick.stops(stops);
                if let Some(start) = vge::pick::stop_x_for_byte(stops, h.start) {
                    let (mx, my) = item.to_device.transform_point(
                        item.local.x + (start + x) * 0.5,
                        item.local.y + item.local.h * 0.5,
                    );
                    if tr.pick.jumps.iter().any(|jump| {
                        jump.path_id == item.loc.path_id
                            && jump.creation_seq == item.loc.creation_seq
                            && state
                                .elements()
                                .get(&jump.event.element_id)
                                .and_then(|element| element.jumps.as_ref())
                                .is_some_and(|targets| targets.revision == jump.event.revision)
                            && jump.regions.iter().any(|rect| rect.contains(mx, my))
                    }) {
                        continue;
                    }
                }
                let (ax, ay) = item
                    .to_device
                    .transform_point(item.local.x + x, item.local.y);
                out.push(VgeHintHit {
                    mark: vge::pick::VgeHintMark {
                        path: path.to_vec(),
                        on_alt: item.loc.on_alt,
                        creation_seq: item.loc.creation_seq,
                        cmd_index: item.loc.cmd_index,
                        start: h.start,
                        end: h.end,
                        kind: h.kind,
                    },
                    anchor: (ax, ay),
                });
            }
        }
        out
    }

    /// Current scrollback offset of the focused-leaf parser; 0 if no
    /// state is loaded or a chain id no longer resolves.
    fn focused_leaf_scrollback(&self) -> usize {
        self.target_view_offset(&self.focused_leaf_path())
            .unwrap_or(0)
    }

    /// Bracketed-paste mode of the focused vt — host parser, unless a
    /// portal is focused, in which case its inner vt. Same lookup
    /// pattern as DECCKM in `handle_key_input`.
    fn focused_vt_bracketed_paste(&self) -> bool {
        self.with_focused_screen(vt100::Screen::bracketed_paste, false)
    }

    /// Read something off the screen of whatever program currently has
    /// focus: the focused *leaf* portal's vt when a portal owns focus,
    /// otherwise the host's own parser.
    ///
    /// This is the screen whose modes decide how a keystroke is
    /// *encoded* — DECCKM for the arrows, bracketed paste for a paste,
    /// the kitty keyboard flags for Esc. Input never crosses PRT, so
    /// the bytes go straight to that program's pty and have to be in
    /// its dialect; a multiplexer in between only forwards them.
    fn with_focused_screen<T>(&self, read: impl Fn(&vt100::Screen) -> T, absent: T) -> T {
        if let Some(prt) = self.prt.as_ref()
            && let Some(content) = prt.state.focused_content()
        {
            return read(content.vt.screen());
        }
        self.parser
            .as_ref()
            .map(|p| read(p.screen()))
            .unwrap_or(absent)
    }

    /// The kitty keyboard protocol flags the focused program pushed.
    fn focused_keyboard_flags(&self) -> u8 {
        self.with_focused_screen(vt100::Screen::keyboard_flags, 0)
    }

    /// Hit-test the cursor against the portal tree to decide which
    /// vt100 a fresh selection should target. Picks the deepest
    /// visible portal containing the pixel, breaking draw-order ties
    /// using `(draw_order, creation_seq)` to match the render ordering
    /// — i.e. the visually-topmost portal under the cursor wins.
    /// Falls back to `Host` if no portal contains the pointer.
    /// Fit the grid to a window of `size` physical pixels: the GL
    /// surface, the vt100 screen and the pty's winsize, in cells of
    /// whatever size the renderer is measuring now.
    fn apply_window_size(&mut self, size: winit::dpi::PhysicalSize<u32>) {
        if let (Some(surface), Some(context)) = (&self.gl_surface, &self.gl_context) {
            surface.resize(
                context,
                NonZeroU32::new(size.width.max(1)).unwrap(),
                NonZeroU32::new(size.height.max(1)).unwrap(),
            );
        }
        if let Some(tr) = &self.term_renderer {
            let (cols, rows) = tr.terminal_size(size.width, size.height);
            if let Some(parser) = &mut self.parser {
                parser.screen_mut().set_size(rows, cols);
                // A vertical resize moves the live screen
                // relative to scrollback (xterm-style push/
                // pull); re-read the engines' line origins now
                // rather than waiting for the next PTY chunk,
                // or anchored elements/portals render shifted
                // until the shell redraws.
                if let Some(prt) = &mut self.prt {
                    prt.after_vt100_process(parser);
                }
                if let Some(vge) = &mut self.vge {
                    vge.after_vt100_process(parser);
                }
            }
            if let Some(pty) = &self.pty {
                pty.resize(
                    rows,
                    cols,
                    (tr.cell_width.round() as u16, tr.cell_height.round() as u16),
                );
            }
        }
        if let Some(w) = &self.window {
            w.request_redraw();
        }
    }

    /// The window's scale factor changed: the font is `[font] size`
    /// in logical pixels, so the cell is re-measured, every
    /// engine at every depth learns its new pixel size, and the grid is
    /// refitted — the same window holds a different number of cells.
    /// VGE content is laid out in cells and follows by itself.
    fn apply_scale_factor(&mut self, scale: f32) {
        let Some(tr) = &mut self.term_renderer else {
            return;
        };
        tr.set_font_size(self.font_px * scale);
        let cell_px = (tr.cell_width.round() as u16, tr.cell_height.round() as u16);
        if let Some(vge) = &mut self.vge {
            vge.set_dimensions(cell_px, scale);
        }
        if let Some(prt) = &mut self.prt {
            prt.rescale(cell_px, scale);
        }
        if let Some(size) = self.window.as_ref().map(|w| w.inner_size()) {
            self.apply_window_size(size);
        }
    }

    /// [`DOUBLE_CLICK_RADIUS_PX`] in the physical pixels pointer
    /// positions arrive in.
    fn click_radius(&self) -> f64 {
        let scale = self.window.as_ref().map_or(1.0, |w| w.scale_factor());
        DOUBLE_CLICK_RADIUS_PX * scale
    }

    fn hit_test_target(&self, pos: winit::dpi::PhysicalPosition<f64>) -> SelectionTarget {
        let (Some(prt), Some(parser), Some(tr)) = (
            self.prt.as_ref(),
            self.parser.as_ref(),
            self.term_renderer.as_ref(),
        ) else {
            return SelectionTarget::Host;
        };
        let cell_w = tr.cell_width;
        let cell_h = tr.cell_height;
        let px = pos.x as f32;
        let py = pos.y as f32;

        let mut path: Vec<String> = Vec::new();
        let mut origin_x = 0.0_f32;
        let mut origin_y = 0.0_f32;
        let mut parent_top = prt.top_of_live_screen();
        let mut parent_scrollback = parser.screen().scrollback();
        let mut current_set = prt.state.current();

        loop {
            let mut best: Option<(&prt::Portal, &prt::PortalContent, f32, f32, (i32, u64))> = None;
            for portal in current_set.portals.values() {
                if !portal.is_visible {
                    continue;
                }
                let Some(content) = current_set.contents.get(&portal.content) else {
                    continue;
                };
                let visible_top = parent_top - parent_scrollback as i64;
                let row_f = match portal.anchor {
                    prt::PortalAnchor::Live { origin_y: oy } => oy as f32,
                    prt::PortalAnchor::Scrollback { anchor_line } => {
                        (anchor_line - visible_top) as f32
                    }
                };
                let ox = origin_x + portal.origin_x as f32 * cell_w;
                let oy = origin_y + row_f * cell_h;
                let w = content.size_w as f32 * cell_w;
                let h = content.size_h as f32 * cell_h;
                if px >= ox && px < ox + w && py >= oy && py < oy + h {
                    let score = (portal.draw_order, portal.creation_seq);
                    if best.map(|b| score > b.4).unwrap_or(true) {
                        best = Some((portal, content, ox, oy, score));
                    }
                }
            }

            match best {
                Some((portal, content, ox, oy, _)) => {
                    path.push(portal.id.clone());
                    origin_x = ox;
                    origin_y = oy;
                    parent_top = content.children.top_of_live_screen();
                    parent_scrollback = portal.view_offset(content);
                    current_set = content.children.state.current();
                }
                None => break,
            }
        }

        if path.is_empty() {
            SelectionTarget::Host
        } else {
            SelectionTarget::Portal(path)
        }
    }

    fn jump_engine(&mut self, path: &[String]) -> Option<&mut vge::VgeEngine> {
        if path.is_empty() {
            return self.vge.as_mut();
        }
        let mut set = self.prt.as_mut()?.state.current_mut();
        for (i, id) in path.iter().enumerate() {
            let content = set.content_mut(id)?;
            if i + 1 == path.len() {
                return Some(&mut content.vge);
            }
            set = content.children.state.current_mut();
        }
        None
    }

    fn click_app_jump(&mut self, mode: ActivationMode) -> bool {
        let Some(pos) = self.cursor_pos else {
            return false;
        };
        let path = match self.hit_test_target(pos) {
            SelectionTarget::Host => Vec::new(),
            SelectionTarget::Portal(path) => path,
        };
        let Some(tr) = &self.term_renderer else {
            return false;
        };
        let Some(jump) = tr
            .pick
            .jumps
            .iter()
            .rev()
            .find(|jump| {
                tr.pick.path(jump.path_id) == path
                    && jump
                        .regions
                        .iter()
                        .any(|r| r.contains(pos.x as f32, pos.y as f32))
            })
            .cloned()
        else {
            return false;
        };
        self.activate_app_jump(&path, &jump, mode, Some((pos.x as f32, pos.y as f32)))
    }

    fn activate_app_jump(
        &mut self,
        path: &[String],
        jump: &vge::pick::PaintedJump,
        mode: ActivationMode,
        pointer: Option<(f32, f32)>,
    ) -> bool {
        if self.focused_leaf_path() != path {
            return false;
        }
        let Some(state) = self.vge_state_for_path(path) else {
            return false;
        };
        let Some(element) = state.elements().get(&jump.event.element_id) else {
            return false;
        };
        if state.on_alt() != jump.on_alt
            || element.creation_seq != jump.creation_seq
            || !element.is_visible
        {
            return false;
        }
        let Some(target) = element
            .jumps
            .as_ref()
            .filter(|j| j.revision == jump.event.revision)
            .and_then(|j| j.targets.iter().find(|target| target.url == jump.event.url))
        else {
            return false;
        };
        let mut event = jump.event.clone();
        let first = jump.regions[0];
        let (x, y) = pointer.unwrap_or((first.x, first.y));
        let (x, y) = jump.to_device.inverse().transform_point(x, y);
        event.position = vge_protocol::Point {
            x: (x - jump.origin.0) / jump.cell.0,
            y: (y - jump.origin.1) / jump.cell.1,
        };
        event.mode = mode;
        if mode == ActivationMode::Default && vge_protocol::jump::web_url(&target.url) {
            jump_open::launch(&target.url);
        } else if let Some(engine) = self.jump_engine(path) {
            engine.authorize_url(&event.url);
        }
        let mut bytes = event.envelope();
        if !path.is_empty() {
            let Some(prt) = &mut self.prt else {
                return true;
            };
            if !prt.emit_input_for_path(path, &bytes) {
                return true;
            }
            prt.flush_pending_events();
            bytes = prt.take_responses();
        }
        if let Some(pty) = &mut self.pty {
            let _ = pty.write_all(&bytes);
        }
        true
    }

    /// The VGE element table a portal path names, or the host's for an empty path.
    fn vge_state_for_path(&self, path: &[String]) -> Option<&vge::VgeState> {
        if path.is_empty() {
            return self.vge.as_ref().map(|e| &e.state);
        }
        let mut set = self.prt.as_ref()?.state.current();
        let mut last: Option<&prt::PortalContent> = None;
        for id in path {
            let content = set.content(id)?;
            last = Some(content);
            set = content.children.state.current();
        }
        last.map(|c| &c.vge.state)
    }

    /// The topmost VGE text run under a pointer position, if any. VGE
    /// paints above the text grid, so this gets first refusal on a
    /// click that would otherwise start a grid selection. Validated
    /// against live element state, so a run rewritten between its draw
    /// and this press is not selected as what it used to be.
    fn vge_run_at(&self, pos: winit::dpi::PhysicalPosition<f64>) -> Option<VgeRunHit> {
        let tr = self.term_renderer.as_ref()?;
        let hit = tr.pick.hit_matching(pos.x as f32, pos.y as f32, |i| {
            matches!(i.kind, vge::pick::PickKind::Text { .. })
        })?;
        let path = tr.pick.path(hit.item.loc.path_id).to_vec();
        let state = self.vge_state_for_path(&path)?;
        hit.item.resolve(state)?;
        Some(VgeRunHit {
            path,
            item: *hit.item,
            local_x: hit.local_x,
        })
    }

    /// The byte offset in a pressed run that the pointer position maps
    /// to — from the boundaries the draw itself measured, not from a
    /// re-shape that could drift from what was painted.
    fn vge_press_offset(&self, run: &VgeRunHit) -> Option<usize> {
        let tr = self.term_renderer.as_ref()?;
        tr.pick
            .insert_offset(&run.item, run.local_x - run.item.local.x)
    }

    /// The topmost VGE image under a pointer position, as a selection
    /// ready to commit. Uses the plain topmost hit rather than
    /// filtering for images, so a text run drawn over an image still
    /// wins — the pointer should select what it looks like it is on.
    fn vge_image_at(
        &self,
        pos: winit::dpi::PhysicalPosition<f64>,
    ) -> Option<vge::pick::VgeSelection> {
        let tr = self.term_renderer.as_ref()?;
        let hit = tr.pick.hit(pos.x as f32, pos.y as f32)?;
        if !matches!(hit.item.kind, vge::pick::PickKind::Image) {
            return None;
        }
        Some(vge::pick::VgeSelection {
            path: tr.pick.path(hit.item.loc.path_id).to_vec(),
            on_alt: hit.item.loc.on_alt,
            kind: vge::pick::VgeSelKind::Image {
                creation_seq: hit.item.loc.creation_seq,
                cmd_index: hit.item.loc.cmd_index,
            },
            hint_kind: None,
        })
    }

    /// Rebuild the coverage of an in-progress VGE drag from the pointer,
    /// against this frame's pick index. The anchor never moves; when its
    /// run stops being painted — re-laid out, scrolled away — the old
    /// coverage is kept and live-state validation eventually retires the
    /// selection, so a transient miss never blanks a running drag.
    fn update_vge_selection_head(&mut self) {
        let Some(pos) = self.cursor_pos else {
            return;
        };
        let (path, on_alt, anchor) = match self.vge_selection.as_ref() {
            Some(s) => match &s.kind {
                vge::pick::VgeSelKind::Text { anchor, .. } => (s.path.clone(), s.on_alt, *anchor),
                vge::pick::VgeSelKind::Image { .. } => return,
            },
            None => return,
        };
        let Some(tr) = self.term_renderer.as_ref() else {
            return;
        };
        if let Some(segments) = tr.pick.extend_text_selection(
            &path,
            on_alt,
            anchor.creation_seq,
            anchor.cmd_index,
            anchor.byte,
            pos.x as f32,
            pos.y as f32,
        ) && let Some(vge::pick::VgeSelKind::Text { segments: s, .. }) =
            self.vge_selection.as_mut().map(|sel| &mut sel.kind)
        {
            *s = segments;
        }
    }

    /// Begin a character-range selection in `run` at the pointer. A
    /// press that never drags stays zero-width until motion arrives —
    /// coverage is rebuilt by [`Self::update_vge_selection_head`] on
    /// every move while the button is down.
    fn start_vge_selection(&mut self, run: &VgeRunHit) {
        let Some(offset) = self.vge_press_offset(run) else {
            return;
        };
        self.selection = None;
        self.vge_selection = Some(vge::pick::VgeSelection {
            path: run.path.clone(),
            on_alt: run.item.loc.on_alt,
            kind: vge::pick::VgeSelKind::Text {
                anchor: vge::pick::VgeSelPoint {
                    creation_seq: run.item.loc.creation_seq,
                    cmd_index: run.item.loc.cmd_index,
                    byte: offset,
                },
                segments: Vec::new(),
                dragging: true,
            },
            hint_kind: None,
        });
    }

    /// Select a whole run — the double-click gesture. VGE runs are
    /// single-line by construction (§7.4) and in practice are one
    /// filename, label or title, so the whole run is the useful unit;
    /// splitting it into words the way the grid does would mostly get
    /// in the way.
    fn select_whole_vge_run(&mut self, run: &VgeRunHit) {
        let byte_len = match run.item.kind {
            vge::pick::PickKind::Text { byte_len, .. } => byte_len as usize,
            vge::pick::PickKind::Image => return,
        };
        self.selection = None;
        self.vge_selection = Some(vge::pick::VgeSelection {
            path: run.path.clone(),
            on_alt: run.item.loc.on_alt,
            kind: vge::pick::VgeSelKind::Text {
                anchor: vge::pick::VgeSelPoint {
                    creation_seq: run.item.loc.creation_seq,
                    cmd_index: run.item.loc.cmd_index,
                    byte: 0,
                },
                segments: vec![vge::pick::VgeSelSeg {
                    creation_seq: run.item.loc.creation_seq,
                    cmd_index: run.item.loc.cmd_index,
                    start: 0,
                    end: byte_len,
                    newline_before: false,
                }],
                dragging: false,
            },
            hint_kind: None,
        });
    }

    /// One segment's selected slice, validated against live state — or
    /// `None` once its run has gone: element deleted, evicted from
    /// scrollback (§5.2), wiped by an erase (§5.7), the screen swapped,
    /// the command replaced by something that isn't text, or the run
    /// rewritten (`UpdateText`, §6.4) such that the stored offsets no
    /// longer land on character boundaries.
    fn vge_segment_slice(
        &self,
        sel: &vge::pick::VgeSelection,
        seg: &vge::pick::VgeSelSeg,
    ) -> Option<&str> {
        let state = self.vge_state_for_path(&sel.path)?;
        if state.on_alt() != sel.on_alt {
            return None;
        }
        let el = vge::pick::element_by_seq(state, seg.creation_seq)?;
        let text = match el.commands.get(seg.cmd_index as usize)? {
            vge::command::DrawCmd::DrawText { text, .. } => text.as_str(),
            _ => return None,
        };
        if seg.end > text.len()
            || !text.is_char_boundary(seg.start)
            || !text.is_char_boundary(seg.end)
        {
            return None;
        }
        Some(&text[seg.start..seg.end])
    }

    /// The selected text across every covered run, in reading order:
    /// runs that share a visual line concatenate, runs on different
    /// lines get a `\n` (the flag coverage marked when the drag passed
    /// between them). A selection where any segment no longer resolves
    /// yields nothing — a document that reflowed mid-drag is not worth
    /// copying half of.
    fn extract_vge_selection_text(&self) -> Option<String> {
        let sel = self.vge_selection.as_ref()?;
        if sel.is_empty() {
            return None;
        }
        let mut out = String::new();
        for seg in sel.segments() {
            let piece = self.vge_segment_slice(sel, seg)?;
            if piece.is_empty() {
                continue;
            }
            if !out.is_empty() && seg.newline_before {
                out.push('\n');
            }
            out.push_str(piece);
        }
        Some(out)
    }

    /// The selected image's pixels, as straight-alpha RGBA8 ready for
    /// the clipboard, cropped to the `source_rect_px` region the
    /// `DrawImage` actually samples (§7.5) — what the user sees, not
    /// the whole uploaded atlas behind it.
    fn extract_vge_selection_image(&self) -> Option<(u32, u32, Vec<u8>)> {
        let sel = self.vge_selection.as_ref()?;
        let (creation_seq, cmd_index) = match &sel.kind {
            vge::pick::VgeSelKind::Image {
                creation_seq,
                cmd_index,
            } => (*creation_seq, *cmd_index),
            vge::pick::VgeSelKind::Text { .. } => return None,
        };
        let state = self.vge_state_for_path(&sel.path)?;
        if state.on_alt() != sel.on_alt {
            return None;
        }
        let el = vge::pick::element_by_seq(state, creation_seq)?;
        let vge::command::DrawCmd::DrawImage {
            image_id,
            source_rect,
            ..
        } = el.commands.get(cmd_index as usize)?
        else {
            return None;
        };
        let img = state.shared.images.get(image_id)?;
        crop_uploaded_image(img, *source_rect)
    }

    /// Write the selected VGE image to a file the user picks. Returns
    /// false — without opening anything — when no image is selected, so
    /// the caller can let the chord through to the inner program.
    ///
    /// PNG is what gets written, always: the clipboard form is already
    /// RGBA and re-encoding is cheap, whereas handing back the original
    /// upload bytes would mean the extension depended on how the client
    /// happened to transmit the image (§8.1) rather than on what the
    /// user typed.
    fn save_selected_image(&mut self) -> bool {
        let Some((w, h, rgba)) = self.extract_vge_selection_image() else {
            return false;
        };
        let Some(path) = rfd::FileDialog::new()
            .set_title("Save image")
            .set_file_name("image.png")
            .add_filter("PNG image", &["png"])
            .save_file()
        else {
            // Dialog cancelled — still the host's keystroke, so it is
            // consumed rather than reaching the inner program.
            return true;
        };
        match image::RgbaImage::from_raw(w, h, rgba) {
            Some(buf) => {
                if let Err(e) = buf.save(&path) {
                    eprintln!("veter: could not write {}: {e}", path.display());
                }
            }
            None => eprintln!("veter: image buffer does not match {w}x{h}"),
        }
        true
    }

    /// Is the VGE selection still anchored to something that exists?
    /// Kind-aware: a text selection needs every covered run live, with
    /// its offsets still landing on character boundaries — one dead run
    /// retires the whole span, since a document that reflowed halfway
    /// through is not worth keeping; an image selection needs its
    /// `DrawImage`.
    fn vge_selection_is_live(&self) -> bool {
        match self.vge_selection.as_ref() {
            None => true,
            Some(s) if s.is_image() => self.extract_vge_selection_image().is_some(),
            Some(s) => s.text_is_live(|seg| self.vge_segment_slice(s, seg).is_some()),
        }
    }

    /// Drop every kind of selection, grid and VGE alike.
    fn clear_selection(&mut self) {
        self.selection = None;
        self.vge_selection = None;
    }

    fn has_selection(&self) -> bool {
        self.selection.is_some() || self.vge_selection.is_some()
    }

    /// Convert a physical-pixel cursor position to (abs_line, col) in
    /// the given target's vt100, clamped to that grid's bounds. None
    /// when state isn't ready or the target portal no longer exists.
    fn cursor_to_abs(
        &self,
        pos: winit::dpi::PhysicalPosition<f64>,
        target: &SelectionTarget,
    ) -> Option<(i64, u16)> {
        let parser = self.parser.as_ref()?;
        let prt = self.prt.as_ref()?;
        let tr = self.term_renderer.as_ref()?;
        let cell_w = tr.cell_width as f64;
        let cell_h = tr.cell_height as f64;

        match target {
            SelectionTarget::Host => {
                let (rows, cols) = parser.screen().size();
                let scrollback = parser.screen().scrollback();
                let row_f = (pos.y / cell_h).floor() as i32;
                let col_f = (pos.x / cell_w).floor() as i32;
                let row = row_f.clamp(0, rows as i32 - 1) as u16;
                let col = col_f.clamp(0, cols as i32 - 1) as u16;
                let viewport_top = prt.top_of_live_screen() - scrollback as i64;
                Some((viewport_top + row as i64, col))
            }
            SelectionTarget::Portal(path) => {
                let info = resolve_portal_target(prt, parser, cell_w as f32, cell_h as f32, path)?;
                let portal = info.portal;
                let content = info.content;
                let local_x = pos.x - info.origin_x_px as f64;
                let local_y = pos.y - info.origin_y_px as f64;
                let row_f = (local_y / cell_h).floor() as i32;
                let col_f = (local_x / cell_w).floor() as i32;
                let row = row_f.clamp(0, content.size_h as i32 - 1) as u16;
                let col = col_f.clamp(0, content.size_w as i32 - 1) as u16;
                let portal_top = content.children.top_of_live_screen();
                // Which line the pointer landed on depends on where
                // *this view* is scrolled, so a click in the scrolled-back
                // twin resolves against the text drawn under it.
                let portal_scrollback = portal.view_offset(content);
                let viewport_top = portal_top - portal_scrollback as i64;
                Some((viewport_top + row as i64, col))
            }
        }
    }

    /// Update the dragging selection's head from the current cursor
    /// position. Re-resolves against the *target* the drag started
    /// against — the cursor cannot escape into a different portal mid-
    /// drag (it's clamped to the target's grid).
    fn update_selection_head(&mut self) {
        let Some(pos) = self.cursor_pos else { return };
        let target = match &self.selection {
            Some(s) if s.dragging => s.target.clone(),
            _ => return,
        };
        let Some((line, col)) = self.cursor_to_abs(pos, &target) else {
            return;
        };
        if let Some(s) = &mut self.selection
            && s.dragging
        {
            s.head_line = line;
            // In a smart pane selection the head still tracks the
            // pointer, but the column is clamped to the pane bounds
            // detected at drag-start so the highlight can't escape.
            s.head_col = match s.block_cols {
                Some((left, right)) => col.clamp(left, right),
                None => col,
            };
        }
    }

    /// Walk the selection range and pull plain text out of the target
    /// vt100 grid, line by line. Wrapped rows are joined without a
    /// newline (so a paragraph that wrapped visually copies as one
    /// line); non-wrapped rows have their trailing blanks trimmed and
    /// get a `\n`. Saves and restores the target's scrollback offset
    /// so the user's view isn't disturbed.
    fn extract_selection_text(&mut self) -> Option<String> {
        if self.selection.is_none() {
            return self.extract_vge_selection_text();
        }
        let sel = self.selection.as_ref()?.clone();
        if sel.is_empty() {
            return None;
        }
        match &sel.target {
            SelectionTarget::Host => {
                let parser = self.parser.as_mut()?;
                let top_live = self.prt.as_ref()?.top_of_live_screen();
                Some(extract_text_from_parser(parser, top_live, &sel))
            }
            SelectionTarget::Portal(path) => {
                let prt = self.prt.as_mut()?;
                let portal = resolve_portal_target_mut(prt, path)?;
                let top_live = portal.children.top_of_live_screen();
                Some(extract_text_from_parser(&mut portal.vt, top_live, &sel))
            }
        }
    }

    /// Host parser's mouse protocol mode and encoding. The host
    /// parser is authoritative because the inner program that toggles
    /// mouse mode (e.g. vmux, vim) speaks to the host's PTY. Defaults
    /// to None/Default before the parser exists.
    fn host_mouse_proto(&self) -> (vt100::MouseProtocolMode, vt100::MouseProtocolEncoding) {
        self.parser
            .as_ref()
            .map(|p| {
                let s = p.screen();
                (s.mouse_protocol_mode(), s.mouse_protocol_encoding())
            })
            .unwrap_or((
                vt100::MouseProtocolMode::None,
                vt100::MouseProtocolEncoding::Default,
            ))
    }

    /// The pointer's position in both forms a mouse report can take —
    /// 1-indexed host cell and 1-indexed text-area pixel. None if
    /// state isn't initialized.
    ///
    /// The pixel is *not* the raw window coordinate. A cell is a
    /// fractional number of device pixels wide, but `ws_xpixel` is
    /// advertised as `cols * round(cell_width)` so that cell size
    /// divides out exactly (`pty::pixel_size`) — and dividing a
    /// reported pixel by that cell size is precisely what a ?1016
    /// client does to recover the cell. So the pointer is mapped into
    /// the same rounded-cell space: whole cells at the advertised
    /// pitch, plus the sub-cell offset scaled to fit. That keeps
    /// `floor((px - 1) / round(cell_width)) + 1 == col` exact at every
    /// boundary; reporting the true window pixel would put the two
    /// coordinate systems a cell apart wherever the rounding drifts.
    fn cursor_to_host_pos(&self) -> Option<MousePos> {
        let pos = self.cursor_pos?;
        let tr = self.term_renderer.as_ref()?;
        let (x, y) = (pos.x.max(0.0), pos.y.max(0.0));
        let axis = |v: f64, cell: f32| {
            let cell = cell as f64;
            let pitch = (cell.round()).max(1.0);
            let n = (v / cell).floor();
            // Sub-cell offset, rescaled from the true cell width to the
            // advertised pitch and kept strictly inside the cell.
            let frac = (((v - n * cell) / cell) * pitch)
                .floor()
                .clamp(0.0, pitch - 1.0);
            (n as u32 + 1, (n * pitch + frac) as u32 + 1)
        };
        let (col, px) = axis(x, tr.cell_width);
        let (row, py) = axis(y, tr.cell_height);
        Some(MousePos { col, row, px, py })
    }

    /// Forward a button press/release to the inner program in whatever
    /// mouse encoding it negotiated (`encode_mouse_report`). Returns
    /// true if the event belongs to that program (caller skips local
    /// handling); false only when mouse reporting is off entirely.
    ///
    /// True with nothing written is deliberate: once a program owns the
    /// mouse, an event it declined to hear about (an X10 release, a
    /// cell its encoding cannot name) must not fall through and start
    /// a local selection — that would make clicks past column 223
    /// behave differently from clicks before it.
    fn try_forward_mouse_button(&self, button: u32, press: bool) -> bool {
        let (mode, encoding) = self.host_mouse_proto();
        if mode == vt100::MouseProtocolMode::None {
            return false;
        }
        let Some(pos) = self.cursor_to_host_pos() else {
            return false;
        };
        let code = button | encode_mouse_modifier_bits(self.modifiers);
        if let Some(payload) = encode_mouse_report(mode, encoding, code, pos, press)
            && let Some(pty) = &self.pty
        {
            let _ = pty.write_all(&payload);
        }
        true
    }

    /// Forward a pointer-motion event to the inner program when it
    /// has asked for one — `ButtonMotion` (1002) requires a held
    /// button, `AnyMotion` (1003) always reports. Deduplicates per
    /// reported position, so the inner program sees at most one event
    /// per cell crossing — or per pixel, under ?1016. Returns true if
    /// forwarded.
    fn try_forward_mouse_motion(&mut self) -> bool {
        let (mode, encoding) = self.host_mouse_proto();
        let held = self.mouse_buttons_held;
        let report = match mode {
            vt100::MouseProtocolMode::ButtonMotion => held != 0,
            vt100::MouseProtocolMode::AnyMotion => true,
            _ => false,
        };
        if !report {
            return false;
        }
        let Some(pos) = self.cursor_to_host_pos() else {
            return false;
        };
        // Dedup against the coordinate this encoding actually sends,
        // so ?1016 keeps its pixel resolution while every other
        // encoding still sees one event per cell crossing.
        let reported = if encoding == vt100::MouseProtocolEncoding::SgrPixels {
            (pos.px, pos.py)
        } else {
            (pos.col, pos.row)
        };
        if self.last_motion_report == Some(reported) {
            return false;
        }
        self.last_motion_report = Some(reported);
        let button = if held & 1 != 0 {
            0
        } else if held & 2 != 0 {
            1
        } else if held & 4 != 0 {
            2
        } else {
            3 // AnyMotion with nothing pressed: button-released code
        };
        // Bit 5 (0x20) is the motion flag in every encoding.
        let code = button | 0x20 | encode_mouse_modifier_bits(self.modifiers);
        let Some(payload) = encode_mouse_report(mode, encoding, code, pos, true) else {
            return false;
        };
        if let Some(pty) = &self.pty {
            let _ = pty.write_all(&payload);
        }
        true
    }

    /// Detect the pane-locked column range for a smart block selection
    /// at (line, col) on `target`. Same host/portal dispatch as
    /// `find_word_range`.
    fn detect_pane_cols_for(
        &mut self,
        target: &SelectionTarget,
        line: i64,
        col: u16,
    ) -> Option<(u16, u16)> {
        match target {
            SelectionTarget::Host => {
                let parser = self.parser.as_mut()?;
                let top_live = self.prt.as_ref()?.top_of_live_screen();
                detect_pane_cols(parser, top_live, line, col)
            }
            SelectionTarget::Portal(path) => {
                let prt = self.prt.as_mut()?;
                let portal = resolve_portal_target_mut(prt, path)?;
                let top_live = portal.children.top_of_live_screen();
                detect_pane_cols(&mut portal.vt, top_live, line, col)
            }
        }
    }

    /// Resolve a double-click at (line, col) on `target` to the word
    /// range under the pointer. Mirrors `extract_selection_text` in
    /// how it dispatches between the host parser and a portal's vt.
    fn find_word_range(
        &mut self,
        target: &SelectionTarget,
        line: i64,
        col: u16,
    ) -> Option<((i64, u16), (i64, u16))> {
        match target {
            SelectionTarget::Host => {
                let parser = self.parser.as_mut()?;
                let top_live = self.prt.as_ref()?.top_of_live_screen();
                find_word_range_in_parser(parser, top_live, line, col)
            }
            SelectionTarget::Portal(path) => {
                let prt = self.prt.as_mut()?;
                let portal = resolve_portal_target_mut(prt, path)?;
                let top_live = portal.children.top_of_live_screen();
                find_word_range_in_parser(&mut portal.vt, top_live, line, col)
            }
        }
    }

    /// End of the next whitespace token after `from` on `target`, for
    /// incremental selection expansion. Same host/portal dispatch as
    /// [`Self::find_word_range`]; see [`next_word_end_in_parser`].
    fn next_word_end(&mut self, target: &SelectionTarget, from: (i64, u16)) -> Option<(i64, u16)> {
        match target {
            SelectionTarget::Host => {
                let parser = self.parser.as_mut()?;
                let top_live = self.prt.as_ref()?.top_of_live_screen();
                next_word_end_in_parser(parser, top_live, from.0, from.1)
            }
            SelectionTarget::Portal(path) => {
                let prt = self.prt.as_mut()?;
                let portal = resolve_portal_target_mut(prt, path)?;
                let top_live = portal.children.top_of_live_screen();
                next_word_end_in_parser(&mut portal.vt, top_live, from.0, from.1)
            }
        }
    }

    /// Where the whole-line marker for a match on `line` should be
    /// drawn: just past the end of its logical line, mirroring how the
    /// word label sits just past its word. Records the line in
    /// `already_marked` so only the first label on it gets one.
    ///
    /// `None` when the line is blank, when the marker would land on the
    /// word label (the match's word already ends the line, so the two
    /// glyphs would collide), or when the line already has one.
    fn whole_line_anchor(
        &mut self,
        target: &SelectionTarget,
        line: i64,
        cols: u16,
        word_anchor: (i64, u16),
        already_marked: &mut std::collections::HashSet<i64>,
    ) -> Option<(i64, u16)> {
        let bounds = self.logical_line_bounds(target, line)?;
        whole_line_marker(bounds, cols, word_anchor, already_marked)
    }

    /// [`logical_line_bounds_in_parser`] against whichever grid the
    /// target names. Same host/portal dispatch as [`Self::next_word_end`].
    fn logical_line_bounds(
        &mut self,
        target: &SelectionTarget,
        line: i64,
    ) -> Option<((i64, u16), (i64, u16))> {
        match target {
            SelectionTarget::Host => {
                let parser = self.parser.as_mut()?;
                let top_live = self.prt.as_ref()?.top_of_live_screen();
                logical_line_bounds_in_parser(parser, top_live, line)
            }
            SelectionTarget::Portal(path) => {
                let prt = self.prt.as_mut()?;
                let portal = resolve_portal_target_mut(prt, path)?;
                let top_live = portal.children.top_of_live_screen();
                logical_line_bounds_in_parser(&mut portal.vt, top_live, line)
            }
        }
    }

    /// Select the whole logical line holding `line` in `target`, copy it
    /// to PRIMARY and close the search overlay. The terminal state of
    /// both label gestures: there is nothing coarser to grow into, so
    /// there is nothing left for the overlay to do.
    ///
    /// Returns false (changing nothing) when the line is blank.
    fn select_whole_line(&mut self, target: &SelectionTarget, line: i64) -> bool {
        let Some(((s_line, s_col), (e_line, e_col))) = self.logical_line_bounds(target, line)
        else {
            return false;
        };
        self.vge_selection = None;
        self.selection = Some(Selection {
            target: target.clone(),
            anchor_line: s_line,
            anchor_col: s_col,
            head_line: e_line,
            head_col: e_col,
            dragging: false,
            block_cols: None,
            hint_kind: None,
        });
        self.copy_selection_to_clipboard(true);
        self.selection_fresh = true;
        self.search = None;
        true
    }

    /// The leaf the open overlay searches, as a selection target.
    fn search_target(&self) -> Option<SelectionTarget> {
        let s = self.search.as_ref()?;
        Some(if s.target_path.is_empty() {
            SelectionTarget::Host
        } else {
            SelectionTarget::Portal(s.target_path.clone())
        })
    }

    /// Shifted jump-label press: select the whole logical line the match
    /// sits on, rather than its word. The coarse counterpart to
    /// [`Self::select_word_at_match`] — `a` takes the word and then
    /// grows a word at a time, `A` takes the line in one go.
    fn select_line_at_match(&mut self, m: search::MatchSpan) {
        let Some(target) = self.search_target() else {
            return;
        };
        if !self.select_whole_line(&target, m.line) {
            // Nothing but whitespace on that line — close the overlay
            // rather than leave it up with no selection, matching what
            // `select_word_at_match` does off a word-less match.
            self.search = None;
        }
        if let Some(w) = &self.window {
            w.request_redraw();
        }
    }

    /// Incremental-expansion escape hatch: jump straight from
    /// word-by-word growth to the whole logical line. Bound to the
    /// shifted form of the committed label key, so `a a a …` walks and
    /// `A` finishes.
    fn expand_to_whole_line(&mut self) {
        let Some(exp) = self.search.as_ref().and_then(|s| s.expand.clone()) else {
            return;
        };
        self.select_whole_line(&exp.target, exp.head.0);
        if let Some(w) = &self.window {
            w.request_redraw();
        }
    }

    /// First jump-label press for key `ch`: select the word at match
    /// `idx` — the same word a double-click on its first cell would —
    /// then enter incremental-expansion mode instead of closing the
    /// overlay, so pressing `ch` again grows the selection word-by-word
    /// toward end of line (see [`Self::extend_expand`]). Updates PRIMARY
    /// so middle-click paste works, like any selection. The scroll
    /// position is left as-is since the match is already on screen. If
    /// the match doesn't sit on a word (a whitespace query), nothing is
    /// selected and the overlay just closes, as before.
    fn select_word_at_match(&mut self, m: search::MatchSpan, ch: char) {
        let Some(target) = self.search_target() else {
            return;
        };
        let Some(((s_line, s_col), (e_line, e_col))) =
            self.find_word_range(&target, m.line, m.col_start)
        else {
            self.search = None;
            if let Some(w) = &self.window {
                w.request_redraw();
            }
            return;
        };
        self.vge_selection = None;
        self.selection = Some(Selection {
            target: target.clone(),
            anchor_line: s_line,
            anchor_col: s_col,
            head_line: e_line,
            head_col: e_col,
            dragging: false,
            block_cols: None,
            hint_kind: None,
        });
        self.copy_selection_to_clipboard(true);
        self.selection_fresh = true;
        // Enter expansion mode only if a further word remains on the line
        // to grow into; otherwise this word already *is* the whole line,
        // so close the overlay as the plain select-word action did.
        if self.next_word_end(&target, (e_line, e_col)).is_some() {
            if let Some(s) = self.search.as_mut() {
                s.editing = false;
                s.expand = Some(ExpandState {
                    target,
                    ch,
                    head: (e_line, e_col),
                });
            }
        } else {
            self.search = None;
        }
        if let Some(w) = &self.window {
            w.request_redraw();
        }
    }

    /// Hint-label press: select exactly the detected span and close the
    /// overlay, leaving a fresh selection for `[[selection_commands]]` to
    /// act on.
    ///
    /// No expansion mode and no word-range lookup, unlike
    /// [`Self::select_word_at_match`]: a hint's extent came from the
    /// detector that recognised it, and growing it word-by-word would
    /// only ever break it (a URL's word range stops at the first `/`).
    /// The kind is remembered so the command that runs next can tell a
    /// URL from a path.
    fn select_hint(&mut self, label: JumpLabel) {
        match label.target {
            JumpTarget::Grid { span: m, .. } => {
                let Some(target) = self.search_target() else {
                    return;
                };
                self.vge_selection = None;
                self.selection = Some(Selection {
                    target,
                    anchor_line: m.line,
                    anchor_col: m.col_start,
                    head_line: m.end_line,
                    // A selection head is the last selected cell;
                    // `col_end` is one past it.
                    head_col: m.col_end.saturating_sub(1),
                    dragging: false,
                    block_cols: None,
                    hint_kind: label.kind,
                });
            }
            JumpTarget::Vge(mark) => {
                // A VGE hint selects a byte range of one run through the
                // same `VgeSelection` a pointer drag builds — as a
                // single-segment span — so copying, selection commands
                // and invalidation all work unchanged.
                self.selection = None;
                self.vge_selection = Some(vge::pick::VgeSelection {
                    path: mark.path,
                    on_alt: mark.on_alt,
                    kind: vge::pick::VgeSelKind::Text {
                        anchor: vge::pick::VgeSelPoint {
                            creation_seq: mark.creation_seq,
                            cmd_index: mark.cmd_index,
                            byte: mark.start,
                        },
                        segments: vec![vge::pick::VgeSelSeg {
                            creation_seq: mark.creation_seq,
                            cmd_index: mark.cmd_index,
                            start: mark.start,
                            end: mark.end,
                            newline_before: false,
                        }],
                        dragging: false,
                    },
                    hint_kind: label.kind,
                });
            }
        }
        self.copy_selection_to_clipboard(true);
        self.selection_fresh = true;
        self.search = None;
        if let Some(w) = &self.window {
            w.request_redraw();
        }
    }

    /// Incremental-expansion step: grow the active selection by one
    /// whitespace token toward end of line. No-op when the head already
    /// covers the last word on the (wrap-following) logical line — in
    /// that case `recompute_labels` also stops drawing the label, which
    /// is the "whole line selected" terminal state.
    fn extend_expand(&mut self) {
        let Some(exp) = self.search.as_ref().and_then(|s| s.expand.clone()) else {
            return;
        };
        if let Some(new_head) = self.next_word_end(&exp.target, exp.head) {
            if let Some(sel) = self.selection.as_mut() {
                sel.head_line = new_head.0;
                sel.head_col = new_head.1;
            }
            if let Some(exp2) = self.search.as_mut().and_then(|s| s.expand.as_mut()) {
                exp2.head = new_head;
            }
            self.copy_selection_to_clipboard(true);
            self.selection_fresh = true;
            // If that was the last word, the whole line is now selected:
            // close the overlay, leaving the final selection in place.
            if self.next_word_end(&exp.target, new_head).is_none() {
                self.search = None;
            }
        }
        if let Some(w) = &self.window {
            w.request_redraw();
        }
    }

    /// Copy the current selection to the system clipboard. When
    /// `primary_only` is true (mouse drag completion), only the Linux
    /// PRIMARY selection is updated (so middle-click paste works);
    /// Ctrl+Shift+C and similar explicit copy actions write the main
    /// clipboard too.
    fn copy_selection_to_clipboard(&mut self, primary_only: bool) {
        // A selected image goes to CLIPBOARD only, and only on an
        // explicit copy: PRIMARY is a text convention, and the
        // `primary_only` path is drag-completion, which never produces
        // an image selection anyway.
        if !primary_only && let Some((w, h, rgba)) = self.extract_vge_selection_image() {
            self.clipboard.set_image(w, h, &rgba);
            return;
        }
        let Some(text) = self.extract_selection_text() else {
            return;
        };
        if text.is_empty() {
            return;
        }
        if !primary_only {
            self.clipboard.set_text(&text);
        }
        self.clipboard.set_primary(&text);
    }

    /// Decide whether the current cursor position warrants an
    /// auto-scroll tick (cursor above or below the viewport while
    /// dragging) and arm/disarm `autoscroll_deadline` accordingly.
    fn maybe_arm_autoscroll(&mut self) {
        let dragging = matches!(&self.selection, Some(s) if s.dragging);
        let out_of_viewport = self.cursor_out_of_viewport();
        self.autoscroll_deadline = if dragging && out_of_viewport.is_some() {
            Some(Instant::now() + Duration::from_millis(50))
        } else {
            None
        };
    }

    /// `Some(direction)` if cursor is above (`-1`) or below (`+1`) the
    /// target's viewport. Returns `None` when inside or unknown. For
    /// portal targets the viewport is the portal's pixel rect, not the
    /// whole window.
    fn cursor_out_of_viewport(&self) -> Option<i32> {
        let pos = self.cursor_pos?;
        let tr = self.term_renderer.as_ref()?;
        let target = self.selection.as_ref().map(|s| &s.target)?;
        match target {
            SelectionTarget::Host => {
                let parser = self.parser.as_ref()?;
                let (rows, _) = parser.screen().size();
                let row_f = (pos.y / tr.cell_height as f64).floor() as i32;
                if row_f < 0 {
                    Some(-1)
                } else if row_f >= rows as i32 {
                    Some(1)
                } else {
                    None
                }
            }
            SelectionTarget::Portal(path) => {
                let prt = self.prt.as_ref()?;
                let parser = self.parser.as_ref()?;
                let info = resolve_portal_target(prt, parser, tr.cell_width, tr.cell_height, path)?;
                let oy = info.origin_y_px as f64;
                let h = info.content.size_h as f64 * tr.cell_height as f64;
                if pos.y < oy {
                    Some(-1)
                } else if pos.y >= oy + h {
                    Some(1)
                } else {
                    None
                }
            }
        }
    }

    /// Apply one auto-scroll tick. For a host-target selection the host
    /// parser's scrollback bumps directly. For a portal-target selection
    /// we *cannot* mutate the portal's vt100 ourselves — the portal's
    /// scrollback offset is owned by its client (e.g. vmux's
    /// `PaneScroll`), and a unilateral mutation here would silently
    /// desync the client's view. Instead we emit
    /// `EVT_PORTAL_SCROLL_DELTA` so the client applies the delta and
    /// rounds back to us with a `SetPortalScrollback`. The selection
    /// head re-resolves on the next PTY drain (see `user_event`), once
    /// the client's response has been applied.
    fn autoscroll_step(&mut self) {
        let Some(direction) = self.cursor_out_of_viewport() else {
            return;
        };
        let target = self.selection.as_ref().map(|s| s.target.clone());
        match target {
            Some(SelectionTarget::Host) | None => {
                if let Some(parser) = &mut self.parser {
                    let cur = parser.screen().scrollback() as isize;
                    // direction == -1 (cursor above viewport) ⇒ scroll
                    // *up* in the document, i.e. *increase* scrollback.
                    let next = (cur - direction as isize).max(0) as usize;
                    parser.screen_mut().set_scrollback(next);
                }
                self.update_selection_head();
            }
            Some(SelectionTarget::Portal(path)) => {
                // direction == +1 (cursor below viewport) ⇒ scroll
                // *toward live*, i.e. negative delta. Symmetric for the
                // top edge.
                let delta = -direction;
                if let (Some(prt), Some(pty)) = (self.prt.as_mut(), self.pty.as_ref()) {
                    if prt.emit_scroll_delta_for_path(&path, delta) {
                        prt.flush_pending_events();
                        let bytes = prt.take_responses();
                        if !bytes.is_empty() {
                            let _ = pty.write_all(&bytes);
                        }
                    }
                }
                // Don't `update_selection_head` here: the portal's
                // scrollback hasn't changed yet (the client owns it).
                // The head will refresh after the client's
                // `SetPortalScrollback` round-trips, in `user_event`.
            }
        }
        if let Some(w) = &self.window {
            w.request_redraw();
        }
    }

    fn handle_key_input(&mut self, event: &winit::event::KeyEvent) {
        if event.state != ElementState::Pressed {
            return;
        }

        // While a search session is open, swallow every key into the
        // search handler — the search bar is modal w.r.t. the focused
        // PTY. Returns regardless of whether the key was meaningful so
        // typing doesn't leak through to the inner program.
        if self.search.is_some() {
            self.handle_search_key_input(event);
            return;
        }

        // Resolve the configured host chord for this key once; each
        // action below keeps its own extra guards (e.g. OpenSearch only
        // fires while scrolled back). Defaults: `/`, Ctrl+Shift+Space,
        // Shift+PageUp/Down, Ctrl+Shift+C/V — see `config.rs`.
        let host_action = self.keys.resolve_host(&event.logical_key, &self.modifiers);

        // Open search while the focused-leaf parser is scrolled back.
        // Checked before the "any key resets scrollback" reset below so
        // opening search preserves the scroll position.
        if host_action == Some(HostAction::OpenSearch) && self.focused_leaf_scrollback() > 0 {
            let path = self.focused_leaf_path();
            let saved = self.target_view_position(&path);
            self.search = Some(SearchState::new(path, saved));
            if let Some(w) = &self.window {
                w.request_redraw();
            }
            return;
        }

        // Scrollback paging. Targets the focused-leaf parser so scrolling
        // inside a vmux pane navigates that pane's scrollback rather than
        // the host vt100 (which inside vmux holds only chrome paint —
        // pane bytes are routed through PRT into per-portal vt100s).
        // Routed through `set_target_scrollback` so a portal leaf stays
        // in sync with its client's stored offset.
        if host_action == Some(HostAction::ScrollPageUp) {
            let path = self.focused_leaf_path();
            if let Some((rows, _)) = self.target_size(&path) {
                self.scroll_target_by_lines(&path, rows as isize);
            }
            if let Some(w) = &self.window {
                w.request_redraw();
            }
            return;
        }
        if host_action == Some(HostAction::ScrollPageDown) {
            let path = self.focused_leaf_path();
            if let Some((rows, _)) = self.target_size(&path) {
                self.scroll_target_by_lines(&path, -(rows as isize));
            }
            if let Some(w) = &self.window {
                w.request_redraw();
            }
            return;
        }

        // Open the unified scrollback/search/select overlay at the
        // current bottom *without* scrolling — the keyboard entry point.
        // Works from live output, unlike OpenSearch which requires being
        // scrolled back first. Checked before the any-key-resets-scrollback
        // block below so opening while already scrolled back preserves the
        // position.
        if host_action == Some(HostAction::OpenOverlay) {
            let path = self.focused_leaf_path();
            let saved = self.target_view_position(&path);
            self.search = Some(SearchState::new(path, saved));
            if let Some(w) = &self.window {
                w.request_redraw();
            }
            return;
        }

        // Same overlay, opened straight into hint mode: labels appear on
        // every detected URL / path / hash without a query being typed.
        // Matches are computed here rather than waiting for the frame's
        // `recompute_search_matches`, so the labels are on screen with
        // the panel instead of one frame later.
        if host_action == Some(HostAction::OpenHints) {
            let path = self.focused_leaf_path();
            let saved = self.target_view_position(&path);
            self.search = Some(SearchState::new_hints(path, saved));
            self.recompute_search_matches();
            if let Some(w) = &self.window {
                w.request_redraw();
            }
            return;
        }

        // Custom selection actions (`[[selection_commands]]`). While a
        // *fresh* selection exists, a bound key acts on the selected text
        // instead of reaching the PTY — either spawning the user's shell
        // command (`command = …`) or typing a template back into the
        // terminal (`input = …`). Fresh = made since the last key sent to
        // the shell, so a lingering highlight never hijacks normal
        // typing. Checked after host chords (which win on conflict) and
        // before the key reaches the shell. Firing consumes the
        // selection, like copy.
        if self.selection_fresh
            && self.has_selection()
            && let Some(action) = self
                .keys
                .resolve_selection_action(&event.logical_key, &self.modifiers)
        {
            let kind = self
                .selection
                .as_ref()
                .and_then(|s| s.hint_kind)
                .or_else(|| self.vge_selection.as_ref().and_then(|s| s.hint_kind));
            if let Some(text) = self.extract_selection_text() {
                let sel = text.trim();
                if !sel.is_empty() {
                    match &action {
                        SelectionAction::Command(command) => {
                            run_selection_command(command, sel, kind)
                        }
                        SelectionAction::Input(template) => {
                            let bytes = config::expand_selection_input(template, sel, kind);
                            if let Some(pty) = &self.pty {
                                trace_keyboard_send(bytes.as_bytes());
                                let _ = pty.write_all(bytes.as_bytes());
                            }
                            // This is input, so — like any keystroke that
                            // reaches the shell — snap the host leaf back
                            // to live, or the user wouldn't see what the
                            // line they just typed produced. Portal leaves
                            // own their own scroll mode (see below).
                            let path = self.focused_leaf_path();
                            if path.is_empty() && self.focused_leaf_scrollback() > 0 {
                                self.set_target_scrollback(&path, prt::ScrollTarget::Live);
                            }
                        }
                    }
                }
            }
            self.clear_selection();
            self.selection_fresh = false;
            if let Some(w) = &self.window {
                w.request_redraw();
            }
            return;
        }

        // Any non-scroll key resets scrollback to bottom on the *host*
        // leaf (a plain `veter` shell with no multiplexer), so typing
        // jumps back to live. Skipped when already at live to avoid a
        // no-op every keystroke. Modifier-only presses (Super/Win for
        // KDE virtual-desktop switching, lone Shift/Ctrl/Alt while
        // reaching for a combo) are excluded — they produce no PTY
        // input, so dropping scroll mode on them would be surprising.
        //
        // Portal leaves are deliberately left alone: the owning client
        // (e.g. vmux) owns its scroll mode and decides when to exit it
        // — it keeps the pane scrolled across the prefix key (so tab
        // switches etc. work mid-scroll) and exits only on its own
        // keys (q/Esc/G). Force-resetting here would yank scroll out
        // from under the client and defeat that, so we don't.
        let is_modifier_only = matches!(
            &event.logical_key,
            Key::Named(
                NamedKey::Shift
                    | NamedKey::Control
                    | NamedKey::Alt
                    | NamedKey::AltGraph
                    | NamedKey::Super
                    | NamedKey::Meta
                    | NamedKey::Hyper
                    | NamedKey::Fn
                    | NamedKey::FnLock
                    | NamedKey::CapsLock
                    | NamedKey::NumLock
                    | NamedKey::ScrollLock
                    | NamedKey::Symbol
                    | NamedKey::SymbolLock
            )
        );
        // Copy copies / clears the selection but sends nothing to the
        // PTY, so — like modifier-only presses — it must not drop scroll
        // mode: the user expects to keep reading scrollback after
        // grabbing a snippet.
        let is_copy = host_action == Some(HostAction::Copy);
        // A real keystroke bound for the shell disarms selection commands,
        // so a lingering highlight can't hijack later typing. Modifier-only
        // presses (reaching for a chord) and host actions — which returned
        // above — don't disarm.
        if !is_modifier_only {
            self.selection_fresh = false;
        }
        let path = self.focused_leaf_path();
        if path.is_empty() && !is_modifier_only && !is_copy && self.focused_leaf_scrollback() > 0 {
            self.set_target_scrollback(&path, prt::ScrollTarget::Live);
        }

        // Save-image is consumed only when there is an image to save,
        // so the chord stays available to the inner program the rest of
        // the time (Ctrl+Shift+S by default — a key plenty of editors
        // want). Handled before the `pty` borrow: it writes a file, not
        // input.
        if host_action == Some(HostAction::SaveImage) && self.save_selected_image() {
            return;
        }

        let pty = match &self.pty {
            Some(p) => p,
            None => return,
        };

        // Paste / copy. Handled before the generic Ctrl+letter block so
        // the default Ctrl+Shift+V/C don't get clobbered into ^V/^C.
        if host_action == Some(HostAction::Paste) {
            if let Some(text) = self.clipboard.get_text() {
                let bracketed = self.focused_vt_bracketed_paste();
                let bytes = clipboard::build_paste_bytes(&text, bracketed);
                let _ = pty.write_all(&bytes);
            }
            return;
        }
        if host_action == Some(HostAction::Copy) {
            self.copy_selection_to_clipboard(false);
            // Reset the selection after copying so the highlight clears.
            if self.has_selection() {
                self.clear_selection();
                if let Some(w) = &self.window {
                    w.request_redraw();
                }
            }
            return;
        }

        // The kitty keyboard protocol, when the focused program asked
        // for it with `CSI > 1 u`. It comes before the legacy Ctrl and
        // Alt blocks because it *replaces* them for the chords it
        // covers; everything it returns `None` for falls through to
        // them unchanged.
        if self.focused_keyboard_flags() & KITTY_KBD_DISAMBIGUATE != 0
            && let Some(bytes) = encode_kitty_disambiguated(&event.logical_key, self.modifiers)
        {
            trace_keyboard_send(&bytes);
            let _ = pty.write_all(&bytes);
            return;
        }

        // Ctrl+key
        if self.modifiers.control_key() {
            match &event.logical_key {
                Key::Character(c) => {
                    if let Some(ch) = c.chars().next()
                        && ch.is_ascii_alphabetic()
                    {
                        let ctrl = (ch.to_ascii_lowercase() as u8) - b'a' + 1;
                        trace_keyboard_send(&[ctrl]);
                        let _ = pty.write_all(&[ctrl]);
                        return;
                    }
                }
                Key::Named(NamedKey::Space) => {
                    trace_keyboard_send(&[0x00]);
                    let _ = pty.write_all(&[0x00]);
                    return;
                }
                _ => {}
            }
        }

        // Alt+key: send ESC prefix
        if self.modifiers.alt_key()
            && !self.modifiers.control_key()
            && let Some(text) = &event.text
        {
            let mut bytes = vec![0x1b];
            bytes.extend_from_slice(text.as_bytes());
            trace_keyboard_send(&bytes);
            let _ = pty.write_all(&bytes);
            return;
        }

        // DECCKM (application cursor mode): if the focused vt100 has
        // it set, send SS3 form (`\eOA`/etc) instead of CSI form.
        // vim/less/etc. enable DECCKM via terminfo's `smkx` and won't
        // recognise the CSI form. The "focused vt" is the host's parser
        // unless a portal owns focus, in which case it's that portal's
        // vt — that's how a vmux child keeps its inner DECCKM separate
        // from the host's.
        let app_cursor = self.with_focused_screen(vt100::Screen::application_cursor, false);

        // Named keys
        let bytes: Option<&[u8]> = match &event.logical_key {
            Key::Named(named) => match named {
                NamedKey::Enter => Some(b"\r"),
                NamedKey::Backspace => Some(b"\x7f"),
                NamedKey::Tab => Some(b"\t"),
                NamedKey::Escape => Some(b"\x1b"),
                NamedKey::ArrowUp => Some(if app_cursor { b"\x1bOA" } else { b"\x1b[A" }),
                NamedKey::ArrowDown => Some(if app_cursor { b"\x1bOB" } else { b"\x1b[B" }),
                NamedKey::ArrowRight => Some(if app_cursor { b"\x1bOC" } else { b"\x1b[C" }),
                NamedKey::ArrowLeft => Some(if app_cursor { b"\x1bOD" } else { b"\x1b[D" }),
                NamedKey::Home => Some(if app_cursor { b"\x1bOH" } else { b"\x1b[H" }),
                NamedKey::End => Some(if app_cursor { b"\x1bOF" } else { b"\x1b[F" }),
                NamedKey::Delete => Some(b"\x1b[3~"),
                NamedKey::PageUp => Some(b"\x1b[5~"),
                NamedKey::PageDown => Some(b"\x1b[6~"),
                NamedKey::Insert => Some(b"\x1b[2~"),
                NamedKey::F1 => Some(b"\x1bOP"),
                NamedKey::F2 => Some(b"\x1bOQ"),
                NamedKey::F3 => Some(b"\x1bOR"),
                NamedKey::F4 => Some(b"\x1bOS"),
                NamedKey::F5 => Some(b"\x1b[15~"),
                NamedKey::F6 => Some(b"\x1b[17~"),
                NamedKey::F7 => Some(b"\x1b[18~"),
                NamedKey::F8 => Some(b"\x1b[19~"),
                NamedKey::F9 => Some(b"\x1b[20~"),
                NamedKey::F10 => Some(b"\x1b[21~"),
                NamedKey::F11 => Some(b"\x1b[23~"),
                NamedKey::F12 => Some(b"\x1b[24~"),
                _ => None,
            },
            _ => None,
        };

        if let Some(b) = bytes {
            trace_keyboard_send(b);
            let _ = pty.write_all(b);
            return;
        }

        // Text input
        if let Some(text) = &event.text {
            trace_keyboard_send(text.as_bytes());
            let _ = pty.write_all(text.as_bytes());
        }
    }

    /// Modal key handler for the search bar. Sub-modes:
    ///
    /// * `editing` (just after open, or after a fresh char while
    ///   navigating) — typed chars edit the query, Backspace pops,
    ///   Alt+C toggles case, Enter commits and switches to
    ///   navigation, Esc closes and restores the saved scroll.
    /// * navigating (`!editing`, after the first Enter) — n/N step
    ///   the current match, any printable other than n/N re-enters
    ///   editing with a fresh query.
    ///
    /// Match computation and scroll-to-match are wired in steps 2/4
    /// of the search work; this scaffold only owns the state
    /// transitions and redraw triggers.
    fn handle_search_key_input(&mut self, event: &winit::event::KeyEvent) {
        if self.search.is_none() {
            return;
        }
        // Resolve the configured in-search chord once, before borrowing
        // `search` mutably. Close and paging are safe to dispatch up front
        // — their chords don't collide with query typing, jump labels, or
        // expand mode. NextMatch/PrevMatch/ToggleCase are handled at their
        // proper precedence inside the character arm below.
        let search_action = self
            .keys
            .resolve_search(&event.logical_key, &self.modifiers);
        match search_action {
            Some(SearchAction::Close) => {
                let (path, saved, was_editing) = {
                    let search = self.search.as_ref().unwrap();
                    (
                        search.target_path.clone(),
                        search.saved_view,
                        search.editing,
                    )
                };
                self.search = None;
                if was_editing {
                    self.set_target_scrollback(&path, saved);
                }
                if let Some(w) = &self.window {
                    w.request_redraw();
                }
                return;
            }
            Some(SearchAction::PageUp) => {
                self.search_scroll_by_pages(1);
                if let Some(w) = &self.window {
                    w.request_redraw();
                }
                return;
            }
            Some(SearchAction::PageDown) => {
                self.search_scroll_by_pages(-1);
                if let Some(w) = &self.window {
                    w.request_redraw();
                }
                return;
            }
            // Flip between typed-query search and hints without losing
            // the target leaf or the scroll position. Dispatched up front
            // like Close/paging, so the chord should be a non-printable
            // one (default Tab) — a printable binding would shadow a
            // label letter or a query character.
            Some(SearchAction::ToggleHints) => {
                if let Some(s) = self.search.as_mut() {
                    s.mode = match s.mode {
                        OverlayMode::Query => OverlayMode::Hints { kinds: Vec::new() },
                        OverlayMode::Hints { .. } => OverlayMode::Query,
                    };
                    // Query state is meaningless in the other mode, and a
                    // half-grown expansion belongs to the label press that
                    // started it. The index goes too: the two modes scope
                    // it differently (whole buffer vs. one viewport), so
                    // carrying one over would have query mode searching
                    // only the visible rows.
                    s.cache = None;
                    s.query.clear();
                    s.editing = !s.mode.is_hints();
                    s.current = 0;
                    s.expand = None;
                    s.vge_hints.clear();
                    s.labels.clear();
                }
                self.recompute_search_matches();
                if let Some(w) = &self.window {
                    w.request_redraw();
                }
                return;
            }
            _ => {}
        }

        let Some(search) = self.search.as_mut() else {
            return;
        };

        // Text this key contributes to the query. The space bar arrives
        // as `NamedKey::Space` rather than `Character(" ")` — winit's
        // naming, which the PTY path already knows about (see the
        // Ctrl+Space arm in `handle_key_input`) — so folding it in here
        // is what lets a query hold one. Without it the character arm
        // never saw a space and the catch-all swallowed it, which made a
        // multi-word search impossible to type.
        let typed: Option<&str> = match &event.logical_key {
            Key::Character(c) => Some(c.as_str()),
            Key::Named(NamedKey::Space) => Some(" "),
            _ => None,
        };

        // Hint mode: there is no query, so the whole key dispatch is the
        // label table. A printable key either selects its hint or ends
        // the overlay (the same "anything else is done here" rule expand
        // mode uses); non-printable keys are ignored so reaching for a
        // chord — or a lone Shift — can't dismiss it.
        if search.mode.is_hints() {
            if matches!(event.logical_key, Key::Named(NamedKey::Enter)) {
                self.search = None;
                if let Some(w) = &self.window {
                    w.request_redraw();
                }
                return;
            }
            let Some(s) = typed else { return };
            if self.modifiers.control_key() {
                return;
            }
            let path = search.target_path.clone();
            if path == self.app_jump_path
                && s.chars().count() == 1
                && let Some((_, jump)) = self
                    .app_jump_labels
                    .iter()
                    .find(|(key, _)| s.starts_with(*key))
            {
                let jump = jump.clone();
                let mode = if self.modifiers.alt_key() {
                    ActivationMode::Context
                } else {
                    ActivationMode::Default
                };
                self.activate_app_jump(&path, &jump, mode, None);
                self.search = None;
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
                return;
            }
            if self.modifiers.alt_key() {
                return;
            }
            let hit = s
                .chars()
                .next()
                .filter(|_| s.chars().count() == 1)
                .and_then(|ch| {
                    // A capital is its own label when one is assigned;
                    // otherwise (stray Shift, Caps Lock, a screen with
                    // too few hints to reach the capitals) it falls back
                    // to the lowercase one.
                    let lower = ch.to_ascii_lowercase();
                    let labels = &search.labels;
                    labels
                        .iter()
                        .find(|l| l.ch == ch)
                        .or_else(|| labels.iter().find(|l| l.ch == lower))
                        .cloned()
                });
            match hit {
                Some(label) => self.select_hint(label),
                None => {
                    self.search = None;
                    if let Some(w) = &self.window {
                        w.request_redraw();
                    }
                }
            }
            return;
        }

        match &event.logical_key {
            Key::Named(NamedKey::Enter) => {
                // In expansion mode Enter commits: close the overlay,
                // leaving the grown selection in place.
                if search.expand.is_some() {
                    self.search = None;
                    if let Some(w) = &self.window {
                        w.request_redraw();
                    }
                    return;
                }
                if search.editing {
                    search.editing = false;
                } else if !search.matches.is_empty() {
                    search.current = (search.current + 1) % search.matches.len();
                }
                self.scroll_to_current_match();
                if let Some(w) = &self.window {
                    w.request_redraw();
                }
            }
            Key::Named(NamedKey::Backspace) => {
                if search.editing {
                    search.query.pop();
                    search.current = 0;
                    self.recompute_search_matches();
                    self.scroll_to_current_match();
                }
                if let Some(w) = &self.window {
                    w.request_redraw();
                }
            }
            _ => {
                let Some(s) = typed else { return };
                // Incremental-expansion mode: the committed label key
                // grows the selection one word at a time toward EOL; any
                // other plain key ends the mode and closes the overlay,
                // leaving the selection. Intercepted before the generic
                // label/query logic below (whose label lookup would
                // otherwise re-select the original word).
                if !self.modifiers.alt_key()
                    && !self.modifiers.control_key()
                    && s.chars().count() == 1
                    && let Some(ch) = s.chars().next()
                    && let Some(exp_ch) = search.expand.as_ref().map(|e| e.ch)
                {
                    if ch == exp_ch {
                        self.extend_expand();
                    } else if shifted_label(ch) == Some(exp_ch) {
                        // The shifted form of the committed key skips to
                        // the whole line instead of stepping a word.
                        self.expand_to_whole_line();
                    } else {
                        self.search = None;
                        if let Some(w) = &self.window {
                            w.request_redraw();
                        }
                    }
                    return;
                }
                // Flash jump label vs. query input. A label only fires
                // when typing it would *not* keep narrowing the search —
                // i.e. appending it to the query matches nothing (or
                // we're in navigation mode, where there's no query to
                // extend). This guarantees a keystroke that still refines
                // the query always refines it: typing "Pi" to reach
                // "Pictures" is never hijacked even if "i" labels some
                // other match. (The exclusion set in `recompute_labels`
                // already keeps most label chars off continuation keys;
                // this rule makes it robust against any it misses.)
                if !self.modifiers.alt_key()
                    && !self.modifiers.control_key()
                    && let Some(ch) = s.chars().next()
                    && s.chars().count() == 1
                    // A label key selects its word; the shifted form of
                    // the same key selects the whole line it sits on.
                    && let Some((span, whole_line)) = shifted_label(ch)
                        .and_then(|lower| {
                            search
                                .labels
                                .iter()
                                .find(|l| l.ch == lower)
                                .and_then(|l| l.target.grid_span().map(|s| (s, true)))
                        })
                        .or_else(|| {
                            search
                                .labels
                                .iter()
                                .find(|l| l.ch == ch)
                                .and_then(|l| l.target.grid_span().map(|s| (s, false)))
                        })
                {
                    let would_narrow = search.editing
                        && match &search.cache {
                            Some(cache) => {
                                let mut q = search.query.clone();
                                q.push(ch);
                                !search::find_matches(&cache.text, &q, search.case_insensitive)
                                    .is_empty()
                            }
                            None => false,
                        };
                    if !would_narrow {
                        if whole_line {
                            self.select_line_at_match(span);
                        } else {
                            self.select_word_at_match(span, ch);
                        }
                        return;
                    }
                }
                if search_action == Some(SearchAction::ToggleCase) {
                    search.case_insensitive = !search.case_insensitive;
                    search.current = 0;
                    self.recompute_search_matches();
                    self.scroll_to_current_match();
                    if let Some(w) = &self.window {
                        w.request_redraw();
                    }
                    return;
                }
                // Swallow any other Alt or Ctrl combo so it doesn't leak
                // into the query (matches the pre-config behavior where
                // only Alt+C did anything and every other Alt press was
                // ignored). Ctrl matters more now that Space types: the
                // Ctrl+Space that opens a vmux prefix would otherwise
                // land in the query as a space.
                if self.modifiers.alt_key() || self.modifiers.control_key() {
                    return;
                }
                if !search.editing {
                    if search_action == Some(SearchAction::NextMatch) {
                        if !search.matches.is_empty() {
                            search.current = (search.current + 1) % search.matches.len();
                        }
                        self.scroll_to_current_match();
                        if let Some(w) = &self.window {
                            w.request_redraw();
                        }
                        return;
                    }
                    if search_action == Some(SearchAction::PrevMatch) {
                        if !search.matches.is_empty() {
                            let n = search.matches.len();
                            search.current = (search.current + n - 1) % n;
                        }
                        self.scroll_to_current_match();
                        if let Some(w) = &self.window {
                            w.request_redraw();
                        }
                        return;
                    }
                    // Any other key starts a fresh query.
                    search.editing = true;
                    search.query.clear();
                }
                search.query.push_str(s);
                search.current = 0;
                self.recompute_search_matches();
                if !self.select_first_visible_match() {
                    self.scroll_to_current_match();
                }
                if let Some(w) = &self.window {
                    w.request_redraw();
                }
            }
        }
    }

    /// Invalidate the active selection if its target no longer
    /// exists. Called after each PTY-output tick — that's when portals
    /// can be destroyed by the inner program (DeletePortal, RIS,
    /// scrollback eviction, alt-screen swap).
    fn validate_selection(&mut self) {
        let still_valid = match &self.selection {
            None => true,
            Some(s) => match &s.target {
                SelectionTarget::Host => true,
                SelectionTarget::Portal(path) => self
                    .prt
                    .as_ref()
                    .map(|prt| portal_path_exists(prt, path))
                    .unwrap_or(false),
            },
        };
        if !still_valid {
            self.selection = None;
            self.autoscroll_deadline = None;
        }

        // A VGE selection dies with the command it points at.
        if !self.vge_selection_is_live() {
            self.vge_selection = None;
        }
    }

    /// Apply OSC 52 set requests buffered since the last drain. Two
    /// sources: the host parser's `HostCallbacks` (host-direct children)
    /// and the PRT engine (anything inside a portal). For each text
    /// payload we just push it to the system clipboard; the last write
    /// wins, matching xterm's behavior.
    fn drain_pending_clipboard(&mut self) {
        if let Some(parser) = &mut self.parser {
            for text in parser.callbacks_mut().pending_set.drain(..) {
                self.clipboard.set_text(&text);
            }
        }
        if let Some(prt) = &mut self.prt {
            for text in prt.take_pending_clipboard_writes() {
                self.clipboard.set_text(&text);
            }
        }
    }

    /// Apply the OSC 0/2 title the host-direct child last asked for.
    ///
    /// Konsole's rule — the window title is the active tab's title — is
    /// what this reproduces, with the multiplexer as the tab authority:
    /// `vmux` re-announces its active tab's label as OSC 2 whenever the
    /// tab bar changes, so the two agree by construction. A portal's own
    /// title never reaches here: PRT already delivers it to the client
    /// as `TitleChange` (§8.2), and the client decides what the window
    /// should say — a pane's raw title, a rename, a tab name. Without a
    /// multiplexer this is just the ordinary terminal behavior: the
    /// shell titles the window.
    ///
    /// An empty title (`ESC ] 2 ; BEL`) restores the bare app name.
    fn drain_pending_window_title(&mut self) {
        let Some(parser) = &mut self.parser else {
            return;
        };
        let Some(raw) = parser.callbacks_mut().pending_title.take() else {
            return;
        };
        let title = window_title_for(&sanitize_window_title(&raw));
        if title == self.window_title {
            return;
        }
        self.window_title = title;
        if let Some(w) = &self.window {
            w.set_title(&self.window_title);
        }
    }

    /// How many titles `CSI 22 t` may stack before the oldest is
    /// dropped. xterm's own limit is in the same range; the point is
    /// only that a program which pushes without popping cannot make the
    /// terminal grow.
    const TITLE_STACK_LIMIT: usize = 16;

    /// Apply and answer the [`clipboard::TerminalRequest`]s the
    /// host-direct child queued this pass: the XTWINOPS title stack and
    /// size reports, and the OSC palette and dynamic-colour commands.
    ///
    /// Answered here, on the tick the bytes arrived, because every
    /// query in the list is one the sender blocks on — an unanswered
    /// `OSC 11 ; ?` costs vim and neovim the same startup stall an
    /// unanswered DA1 used to.
    fn drain_terminal_requests(&mut self) {
        use clipboard::TerminalRequest as Req;

        let Some(parser) = &mut self.parser else {
            return;
        };
        let requests: Vec<Req> = parser.callbacks_mut().pending_requests.drain(..).collect();
        if requests.is_empty() {
            return;
        }
        let (rows, cols) = parser.screen().size();

        let mut reply = Vec::new();
        let mut title_op = None;
        for req in requests {
            match req {
                Req::PushTitle | Req::PopTitle => title_op = Some(req),
                Req::SizeReport(op) => {
                    // Cell metrics come from the renderer, which does
                    // not exist until the window does. Before then
                    // there is no honest answer, so none is sent.
                    if let Some(tr) = &self.term_renderer
                        && let Some(bytes) = veter_host::query::window_size_report(
                            op,
                            rows,
                            cols,
                            tr.cell_width as u16,
                            tr.cell_height as u16,
                        )
                    {
                        reply.extend_from_slice(&bytes);
                    }
                }
                Req::SetPalette(i, rgb) => {
                    if let Some(tr) = &mut self.term_renderer {
                        tr.palette.set_indexed(i, rgb);
                    }
                }
                Req::ResetPalette(i) => {
                    if let Some(tr) = &mut self.term_renderer {
                        tr.palette.reset_indexed(i);
                    }
                }
                Req::QueryPalette(i) => {
                    if let Some(tr) = &self.term_renderer {
                        reply.extend_from_slice(&veter_host::query::palette_color_report(
                            i,
                            tr.palette.indexed_rgb(i),
                        ));
                    }
                }
                Req::SetDynamic(which, rgb) => {
                    if let Some(tr) = &mut self.term_renderer {
                        tr.palette.set_dynamic(which, rgb);
                    }
                }
                Req::ResetDynamic(which) => {
                    if let Some(tr) = &mut self.term_renderer {
                        tr.palette.reset_dynamic(which);
                    }
                }
                Req::QueryDynamic(which) => {
                    if let Some(tr) = &self.term_renderer {
                        reply.extend_from_slice(&veter_host::query::dynamic_color_report(
                            which,
                            tr.palette.dynamic_rgb(which),
                        ));
                    }
                }
            }
        }

        match title_op {
            Some(Req::PushTitle) => {
                if self.title_stack.len() >= Self::TITLE_STACK_LIMIT {
                    self.title_stack.remove(0);
                }
                self.title_stack.push(self.window_title.clone());
            }
            Some(Req::PopTitle) => {
                if let Some(title) = self.title_stack.pop() {
                    self.window_title = title;
                    if let Some(w) = &self.window {
                        w.set_title(&self.window_title);
                    }
                }
            }
            _ => {}
        }

        if !reply.is_empty()
            && let Some(pty) = &self.pty
        {
            let _ = pty.write_all(&reply);
        }
    }

    /// Ask for a frame on account of PTY output, no sooner than
    /// [`FRAME_MIN_INTERVAL`] after the last one.
    ///
    /// Deferred requests are not dropped: `about_to_wait` schedules the
    /// wakeup, alongside the blink and autoscroll deadlines, so the
    /// output still lands within the interval.
    fn request_output_redraw(&mut self) {
        match deferred_frame_deadline(self.last_frame, Instant::now()) {
            None => {
                self.redraw_deadline = None;
                if let Some(w) = &self.window {
                    w.request_redraw();
                }
            }
            // Keep whichever pending deadline is earliest.
            Some(due) => {
                self.redraw_deadline = Some(self.redraw_deadline.map_or(due, |d| d.min(due)));
            }
        }
    }

    /// Tell a `?1004` client that the window gained or lost focus.
    ///
    /// Host level only: PRT carries display direction, never input
    /// (see the crate docs), so a portal's focus is its client's to
    /// decide and never travels this way.
    fn report_focus_change(&mut self, focused: bool) {
        if self.window_focused == focused {
            return;
        }
        self.window_focused = focused;
        let Some(parser) = &self.parser else {
            return;
        };
        if !parser.screen().focus_reporting() {
            return;
        }
        if let Some(pty) = &self.pty {
            let _ = pty.write_all(if focused { b"\x1b[I" } else { b"\x1b[O" });
        }
    }

    /// Process PTY output, for up to [`PTY_DRAIN_BUDGET`] of wall clock.
    /// Start the thread that reads the child's output off `reader_fd`
    /// into [`App::rx`].
    ///
    /// Bounded, and that bound is load-bearing: with an unbounded
    /// channel the reader empties the PTY as fast as the kernel fills
    /// it, so nothing upstream ever feels the main loop's
    /// `PTY_DRAIN_BUDGET`. A `vsend` upload — which has no window of
    /// its own and writes at whatever speed the pipe accepts — then
    /// outruns the drain, and everything it outruns piles up here, in
    /// RAM, unbounded: the screen falls minutes behind the child, one
    /// pane's flood delays every other pane's output (it is all one
    /// stream), and a large enough transfer is an OOM. Blocking the
    /// reader instead fills the PTY buffer, which blocks vmux's write,
    /// which trips its own backpressure, which stops it reading the
    /// flooding pane — real end-to-end flow control, with the
    /// on-screen lag bounded by this queue rather than by the size of
    /// the file.
    ///
    /// It waits in `poll` rather than `read` so [`App::reader_stop`]
    /// can end it between reads: a thread blocked in `read` would take
    /// the next chunk with it, and a handoff needs that chunk left for
    /// the session.
    fn spawn_pty_reader(&mut self, reader_fd: std::os::fd::OwnedFd) {
        use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
        use std::os::fd::AsFd;

        let (tx, rx) = mpsc::sync_channel(PTY_QUEUE_CHUNKS);
        let (stop_rx, stop_tx) = nix::unistd::pipe().expect("Failed to create reader stop pipe");
        let proxy = self.proxy.clone();
        let wake_pending = self.pty_wake_pending.clone();

        let stats = self.reader_stats.clone();
        std::thread::spawn(move || {
            let mut file = std::fs::File::from(reader_fd);
            // Sized for the flood, not the keystroke: a client uploading
            // an image writes megabytes, and a 4 KiB buffer turned that
            // into one allocation, one channel send and one event-loop
            // wakeup per 4 KiB. Short reads still return short.
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                // The two places this thread can wait, timed apart:
                // in `read` because the child had nothing to say, or
                // in `send` because the queue was full and the main
                // loop would not take it. Which one dominates is the
                // difference between a slow producer and a slow
                // renderer, and nothing on the main thread can tell.
                let read = stats.timed(&stats.read_done, &stats.read_since, || {
                    let mut fds = [
                        PollFd::new(file.as_fd(), PollFlags::POLLIN),
                        PollFd::new(stop_rx.as_fd(), PollFlags::POLLIN),
                    ];
                    loop {
                        match poll(&mut fds, PollTimeout::NONE) {
                            Err(nix::errno::Errno::EINTR) => continue,
                            Err(e) => return Err(std::io::Error::from(e)),
                            Ok(_) => break,
                        }
                    }
                    // Stopping wins over data that arrived alongside it.
                    if fds[1].revents().is_some_and(|r| !r.is_empty()) {
                        return Ok(None);
                    }
                    file.read(&mut buf).map(Some)
                });
                match read {
                    Ok(None) | Ok(Some(0)) => break,
                    Ok(Some(n)) => {
                        let chunk = buf[..n].to_vec();
                        let sent =
                            stats.timed(&stats.send_done, &stats.send_since, || tx.send(chunk));
                        stats.chunks.fetch_add(1, Ordering::Relaxed);
                        if sent.is_err() {
                            break;
                        }
                        // One outstanding wakeup at a time; the data is
                        // already in the channel, and the pass this
                        // wakeup triggers drains whatever has piled up.
                        if !wake_pending.swap(true, Ordering::AcqRel) {
                            let _ = proxy.send_event(());
                        }
                    }
                    Err(ref e) if e.raw_os_error() == Some(libc::EIO) => break,
                    Err(_) => break,
                }
            }
            // Drop sender so the main thread sees Disconnected, then wake it up
            drop(tx);
            let _ = proxy.send_event(());
        });
        self.rx = Some(rx);
        self.reader_stop = Some(stop_tx);
    }

    /// Answer a `vsd` process on the handoff socket: describe this
    /// window, or give its pty to the session that asked for it
    /// (`doc/session-manager.md` §2.5). Returns true when the window
    /// should close.
    ///
    /// The processes on the pty never notice: their terminal is the
    /// slave, and the kernel hangs them up only when the *last* master
    /// fd closes, which it doesn't — the session holds a copy before we
    /// drop ours. What has to be exact is the byte stream. The reader
    /// stops between reads, everything it already read is run through
    /// the engines, and only then are they snapshotted; whatever the
    /// child writes after that waits in the kernel for the session's
    /// reader. Until the session confirms, it can still fail, and the
    /// reader picks up where it left off.
    fn hand_off(&mut self, asked: handoff::Asked) -> bool {
        use veter_host::handoff::{Handoff, recv_verdict, send_handoff, send_refusal};

        let handoff::Asked {
            mut stream,
            request,
        } = asked;
        let (session, reattach) = match request {
            veter_host::handoff::Request::Describe => {
                if let (Some(pty), Some(parser)) = (&self.pty, &self.parser) {
                    let (rows, cols) = parser.screen().size();
                    let _ = veter_host::handoff::Description {
                        child_pid: pty.child().as_raw() as u32,
                        rows,
                        cols,
                        title: self.window_title.clone(),
                    }
                    .write_to(&mut stream);
                }
                return false;
            }
            veter_host::handoff::Request::Adopt { session, reattach } => (session, reattach),
        };
        if self.pty.is_none() || self.parser.is_none() {
            let _ = send_refusal(&stream, "this window has no pty");
            return false;
        }

        if let Some(stop) = self.reader_stop.take() {
            let _ = nix::unistd::write(&stop, &[0]);
        }
        loop {
            let pass = self.process_pty_output();
            if !pass.alive {
                break;
            }
            if !pass.backlog {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        // Replies the drained output was owed go out now, ahead of the
        // handoff, rather than to a pty that is no longer ours.
        self.drain_pending_clipboard();
        self.drain_pending_window_title();
        self.drain_terminal_requests();

        let (Some(pty), Some(parser), Some(vge), Some(prt)) =
            (&self.pty, &self.parser, &self.vge, &self.prt)
        else {
            unreachable!("checked above");
        };
        let (rows, cols) = parser.screen().size();
        let snapshot = Handoff {
            child_pid: pty.child().as_raw() as u32,
            rows,
            cols,
            cell_px: vge.cell_px(),
            scale: vge.scale_factor(),
            vt: parser.screen().binary_snapshot(),
            vge: vge.binary_snapshot(),
            prt: prt.binary_snapshot(),
        };
        let verdict = send_handoff(&stream, pty.master(), &snapshot)
            .and_then(|()| stream.set_read_timeout(Some(Duration::from_secs(15))))
            .and_then(|()| recv_verdict(&mut &stream))
            .unwrap_or_else(|e| Err(format!("session went away: {e}")));
        if let Err(reason) = verdict {
            eprintln!("veter: handoff to `{session}` failed, keeping the pty: {reason}");
            let fd = pty.dup_master().expect("Failed to dup master fd");
            self.spawn_pty_reader(fd);
            return false;
        }

        let cell_px = vge.cell_px();
        self.pty.take().expect("checked above").release();
        if !reattach {
            return true;
        }
        // Go on showing the programs we just gave away, the way any
        // terminal shows a session. The attach's snapshot replaces
        // every engine wholesale, so the old state can stay until then
        // and the window never blanks.
        let vsd = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join("vsd")))
            .filter(|p| p.is_file())
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| "vsd".into());
        let argv = vec![vsd, "attach".into(), session.clone()];
        match pty::Pty::new(rows, cols, cell_px, pty::Program::Command(argv)) {
            Ok(pty) => {
                let fd = pty.dup_master().expect("Failed to dup master fd");
                self.pty = Some(pty);
                self.spawn_pty_reader(fd);
                false
            }
            Err(e) => {
                eprintln!("veter: handed off to `{session}`, but cannot attach to it: {e}");
                true
            }
        }
    }

    fn process_pty_output(&mut self) -> PtyPass {
        let rx = match &self.rx {
            Some(r) => r,
            None => return PtyPass::DEAD,
        };
        let parser = match &mut self.parser {
            Some(p) => p,
            None => return PtyPass::DEAD,
        };
        let engine = match &mut self.vge {
            Some(e) => e,
            None => return PtyPass::DEAD,
        };
        let prt = match &mut self.prt {
            Some(p) => p,
            None => return PtyPass::DEAD,
        };
        let vft = match &mut self.vft {
            Some(v) => v,
            None => return PtyPass::DEAD,
        };
        let vss = match &mut self.vss {
            Some(v) => v,
            None => return PtyPass::DEAD,
        };
        let ses = match &mut self.ses {
            Some(s) => s,
            None => return PtyPass::DEAD,
        };
        let vss_backup = &mut self.vss_pre_attach_backup;
        // §15 — the frame the renderer last painted is what a
        // `QueryHit` is answered from. Borrowed immutably alongside the
        // engines above (disjoint fields of `self`); nothing in this
        // pass repaints, so the index cannot shift underneath a query.
        let tester = self.term_renderer.as_ref().map(|tr| PickTester {
            pick: &tr.pick,
            cell_w: tr.cell_width,
            cell_h: tr.cell_height,
        });
        let hit = tester
            .as_ref()
            .map(|t| t as &dyn veter_host::vge::state::HitTester);
        let pty = match &self.pty {
            Some(p) => p,
            None => return PtyPass::DEAD,
        };

        // Drain VFT worker channels first so async events (download
        // chunks, finalisation responses, aborts) join the next
        // outgoing envelope even when no PTY input arrived this tick.
        vft.drive();

        let deadline = Instant::now() + PTY_DRAIN_BUDGET;
        loop {
            // Hand the frame back to the renderer once the budget is
            // spent, leaving the rest of the queue for the next pass.
            // The check is at the top of the loop, so a pass always
            // absorbs at least one chunk and cannot livelock.
            if Instant::now() >= deadline {
                return PtyPass::BACKLOG;
            }
            match rx.try_recv() {
                Ok(data) => {
                    self.trace.bytes += data.len() as u64;
                    // The whole pipeline — VSS splitting the chunk,
                    // then PRT → VFT → SES → VGE+vt100 once per run of
                    // bytes between snapshots. One implementation,
                    // shared with the per-portal walk in
                    // `prt::cmd_write_portal`; see `pipeline` for why
                    // the order is what it is and why VSS can't be
                    // just another filter.
                    //
                    // Nothing to read back at this level: the reset
                    // that aborts VFT transfers is applied inside, and
                    // only a portal counts DSR queries off the events.
                    // SES leads, outside the walk: the local renderer
                    // is not a session, so its engine just answers a
                    // vmux probe with "no session" and its envelopes
                    // never reach the vt100. Nothing downstream cares
                    // where in the stream they sat.
                    let ses_passthrough = ses.process_pty_chunk(&data);
                    let _walk = veter_host::pipeline::drive_chunk(
                        &ses_passthrough,
                        veter_host::pipeline::Engines {
                            vss,
                            prt,
                            vft,
                            vge: engine,
                            parser,
                        },
                        vss_backup,
                        hit,
                    );
                    // An over-cap envelope is dropped without a reply —
                    // there is no request_id left to answer, and a
                    // hostile stream should not get one. Say so, or the
                    // sender's command just vanishes.
                    let dropped = prt.take_apc_overflows() + engine.take_apc_overflows();
                    if dropped > 0 {
                        eprintln!(
                            "veter: dropped {dropped} oversized APC envelope(s); \
                             a client exceeded the payload cap"
                        );
                    }
                    prt.after_vt100_process(parser);
                    prt.flush_pending_events();
                    // VGE's own `after_vt100_process` already ran inside
                    // `drive_terminal_stage`, at each command boundary
                    // and once at the end of the chunk.
                    vft.drive();
                    // Drive every per-portal VFT engine and surface
                    // their async events as RawReply on each portal's
                    // wire (§10 vft-in-portal).
                    prt.drive_and_flush_vft();

                    let prt_resp = prt.take_responses();
                    if !prt_resp.is_empty() {
                        let _ = pty.write_all(&prt_resp);
                    }
                    let resp = engine.take_responses();
                    if !resp.is_empty() {
                        let _ = pty.write_all(&resp);
                    }
                    let vft_resp = vft.take_responses();
                    if !vft_resp.is_empty() {
                        let _ = pty.write_all(&vft_resp);
                    }
                    let vss_resp = vss.take_responses();
                    if !vss_resp.is_empty() {
                        let _ = pty.write_all(&vss_resp);
                    }
                    let ses_resp = ses.take_responses();
                    if !ses_resp.is_empty() {
                        let _ = pty.write_all(&ses_resp);
                    }
                }
                Err(mpsc::TryRecvError::Empty) => {
                    // Even with no incoming bytes, the host VFT engine
                    // and per-portal engines may have produced events
                    // since the `vft.drive()` call above. Drive the
                    // portal tree once more and flush any new bytes.
                    prt.drive_and_flush_vft();
                    let vft_resp = vft.take_responses();
                    if !vft_resp.is_empty() {
                        let _ = pty.write_all(&vft_resp);
                    }
                    let prt_resp = prt.take_responses();
                    if !prt_resp.is_empty() {
                        let _ = pty.write_all(&prt_resp);
                    }
                    return PtyPass::DRAINED;
                }
                Err(mpsc::TryRecvError::Disconnected) => return PtyPass::DEAD,
            }
        }
    }
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }

        // `window_title` rather than the bare app name: the child can
        // have announced a title before the window existed (the PTY is
        // spawned below, but a `resumed` after a suspend re-creates the
        // window against a child that has been running for a while).
        let window_attrs = WindowAttributes::default()
            .with_title(self.window_title.as_str())
            .with_window_icon(load_window_icon())
            .with_inner_size(winit::dpi::LogicalSize::new(800u32, 600u32));

        // On Wayland (and X11 fallback) the title-bar icon is resolved
        // from the window's app_id / WM_CLASS matching a .desktop file
        // — `with_window_icon` is a no-op there. Set the name to
        // "veter" so the compositor finds `veter.desktop`.
        #[cfg(target_os = "linux")]
        let window_attrs = {
            use winit::platform::wayland::WindowAttributesExtWayland;
            window_attrs.with_name("veter", "veter")
        };

        let template = ConfigTemplateBuilder::new().with_alpha_size(8);
        let display_builder = DisplayBuilder::new().with_window_attributes(Some(window_attrs));

        let (window, gl_config) = display_builder
            .build(event_loop, template, |mut configs| configs.next().unwrap())
            .unwrap();

        let window = Arc::new(window.unwrap());
        let gl_display = gl_config.display();
        let raw_handle = window.window_handle().unwrap().as_raw();

        let context_attrs = ContextAttributesBuilder::new().build(Some(raw_handle));
        let gl_context = unsafe {
            gl_display
                .create_context(&gl_config, &context_attrs)
                .unwrap()
        };

        let size = window.inner_size();
        let surface_attrs = SurfaceAttributesBuilder::<WindowSurface>::new().build(
            raw_handle,
            NonZeroU32::new(size.width.max(1)).unwrap(),
            NonZeroU32::new(size.height.max(1)).unwrap(),
        );
        let gl_surface = unsafe {
            gl_display
                .create_window_surface(&gl_config, &surface_attrs)
                .unwrap()
        };
        let gl_context = gl_context.make_current(&gl_surface).unwrap();

        let gl_renderer = unsafe {
            OpenGl::new_from_function_cstr(|s| gl_display.get_proc_address(s) as *const _)
        }
        .unwrap();

        let mut canvas = Canvas::new(gl_renderer).unwrap();
        canvas.set_size(size.width, size.height, 1.0);

        // Initialize terminal renderer and measure cell dimensions
        let font_size = self.font_px * window.scale_factor() as f32;
        let mut term_renderer = renderer::TerminalRenderer::new(
            &mut canvas,
            font_size,
            renderer::FontSpec {
                family: self.config.font.family.clone(),
                fallback: self.config.font.fallback.clone(),
            },
        );
        // The theme first: it is the base for the grid palette and for
        // every chrome colour. `[search]` then layers over what it
        // implies — it resolves theme-first, so this is a no-op unless
        // the user set one of its keys.
        term_renderer.set_theme(self.theme.clone());
        let [search_accent, search_text, current_match, other_match] =
            self.config.search_colors(&self.theme);
        term_renderer.set_search_colors(
            search_accent,
            search_text.to_femto(),
            current_match.to_femto(),
            other_match.to_femto(),
        );
        term_renderer.set_selection_accent(self.theme.accent_primary().to_femto());
        let (term_cols, term_rows) = term_renderer.terminal_size(size.width, size.height);

        // VGE engine: needs cell pixel dimensions and HiDPI scale factor.
        let cell_px = (
            term_renderer.cell_width.round() as u16,
            term_renderer.cell_height.round() as u16,
        );
        let scale = window.scale_factor() as f32;
        let mut vge_engine = vge::VgeEngine::new(cell_px, scale);
        // §7.3 — publish the host accent palette into the top-level VGE
        // engine's reserved `host.*` namespace (depth 0). vmux and other
        // clients reference `host.accent` instead of hardcoding colors;
        // per-portal engines get their own depth-keyed copy on creation.
        let palette = self.config.style.host_palette(&self.theme);
        vge_engine.seed_host_styles(palette.clone(), 0);
        // veter's own chrome is drawn by the same style engines, so it
        // adopts what it publishes, as any client reading the probe
        // would — the engine, its settings, the colours.
        if let Some(theme) = palette.to_wire(0) {
            vge_ui::theme::adopt_host_theme(&theme);
        }
        if let Some(accent) = palette.contextual_accent(0) {
            term_renderer.set_chrome_accent(accent);
        }
        // PRT engine: top-level scope (depth 0). Limits default to the
        // recommended caps from §12 (64 portals, 1024×512, 100k
        // scrollback, 1MiB writes, depth 8) and feature bits for every
        // event category Phase 3 wires (bell/title/icon/cwd/clipboard/
        // mouse mode + alt-screen-in-portal). Cell metrics are passed
        // through so per-portal VGE engines (§10) inherit them.
        // VFT wakeup: shared between the host's top-level VFT engine
        // and every per-portal VFT engine spawned via PRT, so worker
        // threads at any nesting depth tick the event loop after
        // pushing chunk events.
        let wakeup_proxy = self.proxy.clone();
        let vft_wakeup: vft::Wakeup = std::sync::Arc::new(move || {
            let _ = wakeup_proxy.send_event(());
        });
        // The desktop half of VFT: `veter-host` links no toolkit, so
        // the renderer hands it a file picker and a default-app
        // launcher. Shared by the host engine and every per-portal one.
        let vft_hooks: vft::Hooks = std::sync::Arc::new(vft::RendererHooks);
        let mut vft_engine = vft::VftEngine::with_wakeup(vft_wakeup.clone());
        vft_engine.set_hooks(vft_hooks.clone());

        let mut prt_engine = prt::PrtEngine::with_metrics_and_wakeup(cell_px, scale, vft_wakeup);
        prt_engine.set_vft_hooks(vft_hooks);
        // Same palette as the top-level VGE engine, inherited by every
        // per-portal VGE engine PRT spawns; each portal keys its
        // contextual `host.accent` on its own nesting depth.
        prt_engine.set_host_palette(palette);

        // Create PTY and parser. Host-direct children (programs not
        // wrapped by a portal) reach the host vt100, so install a
        // Callbacks impl that catches OSC 52 set requests for the
        // system clipboard.
        let parser = vt100::Parser::new_with_callbacks(
            term_rows,
            term_cols,
            10000,
            clipboard::HostCallbacks::default(),
        );
        let pty = pty::Pty::new(term_rows, term_cols, cell_px, self.entry_command.clone())
            .expect("Failed to create PTY");

        let reader_fd = pty.dup_master().expect("Failed to dup master fd");
        self.spawn_pty_reader(reader_fd);
        let proxy = self.proxy.clone();
        self.handoff = handoff::listen(move || {
            let _ = proxy.send_event(());
        })
        .map_err(|e| eprintln!("veter: no handoff socket, `vsd adopt` won't find this window: {e}"))
        .ok();

        self.window = Some(window);
        self.gl_surface = Some(gl_surface);
        self.gl_context = Some(gl_context);
        self.canvas = Some(canvas);
        self.parser = Some(parser);
        self.pty = Some(pty);
        self.term_renderer = Some(term_renderer);
        self.vge = Some(vge_engine);
        self.prt = Some(prt_engine);
        self.vft = Some(vft_engine);
        self.vss = Some(vss::VssEngine::new());
        self.ses = Some(ses::SesEngine::new());

        self.window.as_ref().unwrap().request_redraw();
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            // The window manager's close request. With `[window]
            // confirm_close` on (the default) it raises the modal
            // confirmation panel instead of quitting; a second request
            // while the panel is already up changes nothing, since the
            // answer has to come from the panel itself.
            WindowEvent::Focused(focused) => {
                self.report_focus_change(focused);
            }

            // Traced, not acted on: whether this even arrives is half
            // of what the trace is trying to establish.
            WindowEvent::Occluded(occluded) => {
                self.trace.occluded = occluded;
            }

            WindowEvent::CloseRequested => {
                if !self.config.window.confirm_close {
                    event_loop.exit();
                } else if !self.close_prompt {
                    self.close_prompt = true;
                    self.close_prompt_pressed = None;
                    if let Some(w) = &self.window {
                        w.request_redraw();
                    }
                }
            }

            WindowEvent::Resized(size) => self.apply_window_size(size),

            // Wayland reports a new surface at scale 1 and says which
            // output it landed on afterwards, so this arrives on every
            // HiDPI startup, not just when the window changes screens.
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                self.apply_scale_factor(scale_factor as f32);
            }

            WindowEvent::CursorMoved { position, .. } => {
                self.cursor_pos = Some(position);
                // Under the prompt, motion only moves the hover
                // highlight — it never reaches the inner program.
                if self.close_prompt {
                    if let Some(w) = &self.window {
                        w.request_redraw();
                    }
                    return;
                }
                let local_drag = matches!(&self.selection, Some(s) if s.dragging);
                let vge_drag = matches!(&self.vge_selection, Some(s) if s.is_dragging());
                // When a local drag-select is in progress, motion
                // belongs to the host (selection extension), not the
                // inner program. Shift held means the user is in
                // local-interaction mode regardless of mouse mode.
                if !self.modifiers.shift_key() && !local_drag && !vge_drag {
                    self.try_forward_mouse_motion();
                }
                if local_drag {
                    self.update_selection_head();
                    self.maybe_arm_autoscroll();
                    if let Some(w) = &self.window {
                        w.request_redraw();
                    }
                }
                if vge_drag {
                    // No autoscroll: a text run is on screen by
                    // definition, so there is nowhere to scroll to.
                    self.update_vge_selection_head();
                    if let Some(w) = &self.window {
                        w.request_redraw();
                    }
                }
            }

            WindowEvent::MouseInput { state, button, .. } => {
                // Modal: a click either answers the prompt or is
                // discarded. Acting on release (and only when the press
                // landed on the same button) matches how buttons behave
                // elsewhere — a press that drags off the button cancels.
                if self.close_prompt {
                    if button == MouseButton::Left {
                        let hit = self.close_prompt_hover();
                        match state {
                            ElementState::Pressed => self.close_prompt_pressed = hit,
                            ElementState::Released => {
                                let armed = self.close_prompt_pressed.take();
                                match hit.filter(|b| Some(*b) == armed) {
                                    Some(PromptButton::Quit) => event_loop.exit(),
                                    Some(PromptButton::Cancel) => {
                                        self.close_prompt = false;
                                        if let Some(w) = &self.window {
                                            w.request_redraw();
                                        }
                                    }
                                    None => {}
                                }
                            }
                        }
                    }
                    return;
                }
                let shift = self.modifiers.shift_key();
                match (state, button) {
                    (ElementState::Pressed, MouseButton::Left) => {
                        self.pending_image_click = None;
                        self.jump_pressed = self.modifiers.is_empty()
                            && self.search.is_none()
                            && self.click_app_jump(ActivationMode::Default);
                        if self.jump_pressed {
                            return;
                        }
                        self.mouse_buttons_held |= 1;
                        if !shift && self.try_forward_mouse_button(0, true) {
                            return;
                        }
                        let Some(pos) = self.cursor_pos else { return };
                        let target = self.hit_test_target(pos);
                        let now = Instant::now();
                        let radius = self.click_radius();
                        let is_double =
                            self.last_click
                                .as_ref()
                                .is_some_and(|(t, prev_target, prev_pos)| {
                                    if now.duration_since(*t) >= DOUBLE_CLICK_INTERVAL {
                                        return false;
                                    }
                                    if prev_target != &target {
                                        return false;
                                    }
                                    let dx = pos.x - prev_pos.x;
                                    let dy = pos.y - prev_pos.y;
                                    dx * dx + dy * dy <= radius * radius
                                });
                        let alt = self.modifiers.alt_key();
                        // An image under the pointer is a *candidate*:
                        // whether this press selects it depends on
                        // whether the pointer travels before release, so
                        // it is parked and everything below still runs.
                        self.pending_image_click = self.vge_image_at(pos).map(|s| (s, pos));
                        // VGE text paints above the grid, so a run under
                        // the pointer answers the click first — but only
                        // for the gestures that would have started a
                        // selection anyway. Shift+Alt is left to the
                        // grid: smart pane select is about the text
                        // grid's geometry, not a floating run's.
                        if (is_double || (shift && !alt))
                            && let Some(run) = self.vge_run_at(pos)
                        {
                            if is_double {
                                self.select_whole_vge_run(&run);
                                self.copy_selection_to_clipboard(true);
                                self.selection_fresh = true;
                                self.last_click = None;
                            } else {
                                self.start_vge_selection(&run);
                                self.last_click = Some((now, target.clone(), pos));
                            }
                            if let Some(w) = &self.window {
                                w.request_redraw();
                            }
                            return;
                        }
                        if is_double
                            && let Some((line, col)) = self.cursor_to_abs(pos, &target)
                            && let Some(((s_line, s_col), (e_line, e_col))) =
                                self.find_word_range(&target, line, col)
                        {
                            self.vge_selection = None;
                            self.selection = Some(Selection {
                                target,
                                anchor_line: s_line,
                                anchor_col: s_col,
                                head_line: e_line,
                                head_col: e_col,
                                dragging: false,
                                block_cols: None,
                                hint_kind: None,
                            });
                            self.copy_selection_to_clipboard(true);
                            self.selection_fresh = true;
                            self.last_click = None;
                            if let Some(w) = &self.window {
                                w.request_redraw();
                            }
                            return;
                        }
                        self.last_click = Some((now, target.clone(), pos));
                        if shift && alt {
                            // Smart pane-aware select: detect the column
                            // bounds of the pane under the click and use
                            // them as a clip range for an otherwise
                            // ordinary stream selection — the drag flows
                            // row-by-row like Shift+drag but never bleeds
                            // outside the detected pane.
                            if let Some((line, col)) = self.cursor_to_abs(pos, &target)
                                && let Some((left, right)) =
                                    self.detect_pane_cols_for(&target, line, col)
                            {
                                let c = col.clamp(left, right);
                                self.vge_selection = None;
                                self.selection = Some(Selection {
                                    target,
                                    anchor_line: line,
                                    anchor_col: c,
                                    head_line: line,
                                    head_col: c,
                                    dragging: true,
                                    block_cols: Some((left, right)),
                                    hint_kind: None,
                                });
                                if let Some(w) = &self.window {
                                    w.request_redraw();
                                }
                            }
                        } else if shift {
                            if let Some((line, col)) = self.cursor_to_abs(pos, &target) {
                                self.vge_selection = None;
                                self.selection = Some(Selection {
                                    target,
                                    anchor_line: line,
                                    anchor_col: col,
                                    head_line: line,
                                    head_col: col,
                                    dragging: true,
                                    block_cols: None,
                                    hint_kind: None,
                                });
                                if let Some(w) = &self.window {
                                    w.request_redraw();
                                }
                            }
                        } else if self.has_selection() {
                            // Plain click in a non-mouse-mode terminal
                            // clears the highlight; matches standard
                            // terminal/text-editor behavior.
                            self.clear_selection();
                            if let Some(w) = &self.window {
                                w.request_redraw();
                            }
                        }
                    }
                    (ElementState::Released, MouseButton::Left) => {
                        if std::mem::take(&mut self.jump_pressed) {
                            return;
                        }
                        self.mouse_buttons_held &= !1;
                        let pending_image = self.pending_image_click.take();
                        if !shift && self.try_forward_mouse_button(0, false) {
                            return;
                        }
                        // A press on an image that never turned into a
                        // drag selects it. The same radius that
                        // distinguishes a double-click from two clicks
                        // decides "didn't move" here.
                        if let Some((sel, press_pos)) = pending_image
                            && let Some(pos) = self.cursor_pos
                        {
                            let dx = pos.x - press_pos.x;
                            let dy = pos.y - press_pos.y;
                            let radius = self.click_radius();
                            if dx * dx + dy * dy <= radius * radius {
                                self.selection = None;
                                self.vge_selection = Some(sel);
                                // Deliberately not `selection_fresh`:
                                // that arms `[[selection_commands]]`,
                                // which run a shell command on selected
                                // *text*. An image has none, so arming
                                // them would swallow the bound key and
                                // clear the selection for nothing.
                                if let Some(w) = &self.window {
                                    w.request_redraw();
                                }
                            }
                        }
                        let was_dragging = matches!(&self.selection, Some(s) if s.dragging)
                            || matches!(&self.vge_selection, Some(s) if s.is_dragging());
                        if let Some(s) = &mut self.selection {
                            s.dragging = false;
                        }
                        if let Some(vge::pick::VgeSelKind::Text { dragging, .. }) =
                            self.vge_selection.as_mut().map(|s| &mut s.kind)
                        {
                            *dragging = false;
                        }
                        self.autoscroll_deadline = None;
                        if was_dragging {
                            // Linux convention: selection auto-populates the
                            // PRIMARY selection only. Ctrl+Shift+C also
                            // updates the main clipboard.
                            self.copy_selection_to_clipboard(true);
                            // A just-finished selection arms selection commands.
                            self.selection_fresh = true;
                        }
                    }
                    (ElementState::Pressed, MouseButton::Middle) => {
                        self.mouse_buttons_held |= 2;
                        if !shift && self.try_forward_mouse_button(1, true) {
                            return;
                        }
                        if let Some(text) = self.clipboard.get_primary()
                            && !text.is_empty()
                        {
                            let bracketed = self.focused_vt_bracketed_paste();
                            let bytes = clipboard::build_paste_bytes(&text, bracketed);
                            if let Some(pty) = &self.pty {
                                let _ = pty.write_all(&bytes);
                            }
                        }
                    }
                    (ElementState::Released, MouseButton::Middle) => {
                        self.mouse_buttons_held &= !2;
                        if !shift {
                            let _ = self.try_forward_mouse_button(1, false);
                        }
                    }
                    (ElementState::Pressed, MouseButton::Right) => {
                        self.jump_right_pressed = self.modifiers.is_empty()
                            && self.search.is_none()
                            && self.click_app_jump(ActivationMode::Context);
                        if self.jump_right_pressed {
                            return;
                        }
                        self.mouse_buttons_held |= 4;
                        if !shift {
                            let _ = self.try_forward_mouse_button(2, true);
                        }
                    }
                    (ElementState::Released, MouseButton::Right) => {
                        if std::mem::take(&mut self.jump_right_pressed) {
                            return;
                        }
                        self.mouse_buttons_held &= !4;
                        if !shift {
                            let _ = self.try_forward_mouse_button(2, false);
                        }
                    }
                    _ => {}
                }
            }

            WindowEvent::MouseWheel { delta, .. } => {
                // The close prompt swallows the wheel outright: nothing
                // behind it should scroll while it is waiting on an answer.
                if self.close_prompt {
                    return;
                }
                // Search is modal: while the bar is open, the wheel
                // navigates the search-target's scrollback directly
                // (one tick = 3 lines, mirroring the standard host
                // wheel-scroll step). Never forwards to the inner
                // program — keeps the search session in control of the
                // viewport so the n/N highlight follows what the user
                // wheels to.
                if self.search.is_some() {
                    let cell_h = self
                        .term_renderer
                        .as_ref()
                        .map(|t| t.cell_height)
                        .unwrap_or(20.0);
                    let lines = match delta {
                        winit::event::MouseScrollDelta::LineDelta(_, y) => (y * 3.0) as isize,
                        winit::event::MouseScrollDelta::PixelDelta(pos) => {
                            (pos.y as f32 / cell_h) as isize
                        }
                    };
                    if lines != 0 {
                        self.search_scroll_by_lines(lines);
                        if let Some(w) = &self.window {
                            w.request_redraw();
                        }
                    }
                    return;
                }
                // Decide whether to forward the wheel as a mouse-button
                // event to the PTY (when the inner program has enabled
                // mouse reporting in SGR encoding) or use it for the
                // host's own scrollback.
                let (mode, encoding) = self
                    .parser
                    .as_ref()
                    .map(|p| {
                        let s = p.screen();
                        (s.mouse_protocol_mode(), s.mouse_protocol_encoding())
                    })
                    .unwrap_or((
                        vt100::MouseProtocolMode::None,
                        vt100::MouseProtocolEncoding::Default,
                    ));
                let forward = mode != vt100::MouseProtocolMode::None;

                if forward {
                    // Convert pointer position + delta into wheel ticks
                    // (1 line = 1 tick). LineDelta is platform-native;
                    // PixelDelta (touchpads) gets binned by cell height.
                    let cell_h = self
                        .term_renderer
                        .as_ref()
                        .map(|t| t.cell_height)
                        .unwrap_or(20.0);
                    let ticks = match delta {
                        winit::event::MouseScrollDelta::LineDelta(_, y) => y as i32,
                        winit::event::MouseScrollDelta::PixelDelta(pos) => {
                            (pos.y / cell_h as f64).round() as i32
                        }
                    };
                    if ticks != 0 {
                        let pos = self.cursor_to_host_pos().unwrap_or(MousePos {
                            col: 1,
                            row: 1,
                            px: 1,
                            py: 1,
                        });
                        let button = if ticks > 0 { 64 } else { 65 };
                        // The wheel is a press-only button, so one
                        // report per tick and never a release.
                        let tick = encode_mouse_report(mode, encoding, button, pos, true)
                            .unwrap_or_default();
                        let mut payload =
                            Vec::with_capacity(tick.len() * ticks.unsigned_abs() as usize);
                        for _ in 0..ticks.unsigned_abs() {
                            payload.extend_from_slice(&tick);
                        }
                        if let Some(pty) = &self.pty {
                            let _ = pty.write_all(&payload);
                        }
                    }
                } else {
                    let lines = match delta {
                        winit::event::MouseScrollDelta::LineDelta(_, y) => (y * 3.0) as isize,
                        winit::event::MouseScrollDelta::PixelDelta(pos) => {
                            let ch = self
                                .term_renderer
                                .as_ref()
                                .map(|t| t.cell_height)
                                .unwrap_or(20.0);
                            (pos.y as f32 / ch) as isize
                        }
                    };
                    let path = self.focused_leaf_path();
                    self.scroll_target_by_lines(&path, lines);
                    if let Some(w) = &self.window {
                        w.request_redraw();
                    }
                }
            }

            WindowEvent::ModifiersChanged(mods) => {
                self.modifiers = mods.state();
            }

            WindowEvent::KeyboardInput { event, .. } => {
                // The close prompt is modal w.r.t. the focused PTY, the
                // same way the search bar is: every key is consumed here
                // while it is up, so typing can't leak into the shell
                // behind it.
                if self.close_prompt {
                    if event.state == ElementState::Pressed {
                        match self.answer_close_prompt(&event) {
                            Some(PromptButton::Quit) => event_loop.exit(),
                            Some(PromptButton::Cancel) => {
                                self.close_prompt = false;
                                if let Some(w) = &self.window {
                                    w.request_redraw();
                                }
                            }
                            None => {}
                        }
                    }
                    return;
                }
                self.handle_key_input(&event);
            }

            WindowEvent::RedrawRequested => {
                let frame_start = Instant::now();
                // Refresh the overlay to match this frame's scroll/match
                // state before drawing: rescan first if the view has
                // moved under a windowed index, then re-label. Doing it
                // here (rather than in each key/scroll handler)
                // guarantees the stored `labels` equal what gets drawn,
                // so a label keypress always selects the match the user
                // is looking at. No-op when not searching.
                self.sync_search_index_to_viewport();
                self.recompute_labels();

                let size = self.window.as_ref().unwrap().inner_size();
                // Resolved before `canvas` takes its borrow of `self`,
                // since both read the renderer's cell metrics.
                let close_hover = if self.close_prompt {
                    self.close_prompt_hover()
                } else {
                    None
                };
                let focus = self.focused_leaf_path();
                let canvas = self.canvas.as_mut().unwrap();
                canvas.set_size(size.width, size.height, 1.0);
                // The window's ground is the terminal's background, so
                // an `OSC 11` reaches the margins around the grid too
                // and not just the cells.
                let ground = self
                    .term_renderer
                    .as_ref()
                    .map_or(renderer::DEFAULT_BG, |tr| tr.palette.bg());
                canvas.clear_rect(0, 0, size.width, size.height, ground);

                if let (Some(parser), Some(tr), Some(engine), Some(prt)) = (
                    &mut self.parser,
                    &mut self.term_renderer,
                    &mut self.vge,
                    &mut self.prt,
                ) {
                    // Drop GPU resources for any images that were
                    // dropped since the last frame — both the host
                    // VGE engine's queue and every per-portal VGE
                    // engine's queue, plus anything the PRT engine
                    // accumulated when portals were torn down (delete
                    // / clear / scope_reset / 2J / 3J / scrollback
                    // eviction / alt-swap leave).
                    for gpu_id in engine.take_pending_image_deletes() {
                        tr.release_gpu_image(canvas, gpu_id);
                    }
                    for gpu_id in prt.take_all_pending_image_deletes() {
                        tr.release_gpu_image(canvas, gpu_id);
                    }

                    // Hand the blink phase down before anything draws:
                    // `SGR 5` text and a blinking cursor both read it,
                    // so the whole frame agrees about which half of the
                    // cycle it is.
                    tr.blink_phase = self.blink_on;

                    // Probe actual scrollback buffer size (no public accessor)
                    let current = parser.screen().scrollback();
                    parser.screen_mut().set_scrollback(usize::MAX);
                    let max_scrollback = parser.screen().scrollback();
                    parser.screen_mut().set_scrollback(current);

                    // Resolve the host-targeted selection (if any) into
                    // visible coords for this frame. Anchor/head are
                    // absolute scrollback line indices, so the highlight
                    // stays pinned to text as the viewport scrolls.
                    // Portal-targeted selections are passed separately
                    // and rendered inside the matching portal.
                    let (rows, cols) = parser.screen().size();
                    let host_sel_range = self.selection.as_ref().and_then(|s| {
                        if !matches!(s.target, SelectionTarget::Host) {
                            return None;
                        }
                        renderer::selection_range_from_abs(
                            s.anchor_line,
                            s.anchor_col,
                            s.head_line,
                            s.head_col,
                            s.block_cols,
                            prt.top_of_live_screen(),
                            current,
                            rows,
                            cols,
                        )
                    });
                    let portal_sel_ctx = self.selection.as_ref().and_then(|s| {
                        if let SelectionTarget::Portal(path) = &s.target {
                            Some(prt::render::PortalSelectionCtx {
                                remaining_path: path.as_slice(),
                                anchor_line: s.anchor_line,
                                anchor_col: s.anchor_col,
                                head_line: s.head_line,
                                head_col: s.head_col,
                                block_cols: s.block_cols,
                            })
                        } else {
                            None
                        }
                    });
                    let search_ctx = self.search.as_ref().map(|s| prt::render::PortalSearchCtx {
                        remaining_path: s.target_path.as_slice(),
                        matches: s.matches.as_slice(),
                        current: s.current,
                    });

                    tr.render(
                        canvas,
                        parser.screen(),
                        max_scrollback,
                        &engine.state,
                        engine.top_of_live_screen(),
                        &prt.state,
                        host_sel_range.as_ref(),
                        portal_sel_ctx.as_ref(),
                        search_ctx.as_ref(),
                        self.vge_selection.as_ref(),
                        self.search.as_ref().map_or(&[], |s| s.vge_hints.as_slice()),
                    );

                    // Jump labels, then the search input bar — both drawn
                    // last so they overlay the grid/portals/VGE chrome.
                    // Labels first so the bottom bar wins on the last row.
                    if self.app_jump_path != focus {
                        self.app_jump_labels.clear();
                        self.app_jump_path = focus;
                    }
                    let mut reserved = HashSet::new();
                    if !self.close_prompt
                        && self.search.as_ref().is_some_and(|s| {
                            s.mode.is_hints() && s.target_path == self.app_jump_path
                        })
                    {
                        let previous_keys: HashSet<_> =
                            self.app_jump_labels.iter().map(|(key, _)| *key).collect();
                        self.app_jump_labels = draw_app_jump_labels(
                            canvas,
                            tr,
                            &self.app_jump_path,
                            &self.app_jump_labels,
                        );
                        reserved.extend(self.app_jump_labels.iter().map(|(key, _)| *key));
                        // Reassign detected hints when the painted app targets
                        // change the available keys.
                        if reserved != previous_keys
                            && let Some(window) = &self.window
                        {
                            window.request_redraw();
                        }
                    } else {
                        self.app_jump_labels.clear();
                    }
                    if let Some(search) = self.search.as_ref() {
                        draw_jump_labels(canvas, tr, search, prt, parser, &reserved);
                        draw_search_bar(canvas, tr, search, size.width as f32, size.height as f32);
                    }
                }

                // The close prompt is modal, so it goes on last — over
                // the grid, the portals and the search chrome alike.
                // Outside the `if let` above so it still draws if the
                // engines aren't up yet (a close request during startup).
                if self.close_prompt
                    && let Some(tr) = &mut self.term_renderer
                {
                    draw_close_prompt(
                        canvas,
                        tr,
                        close_hover,
                        size.width as f32,
                        size.height as f32,
                    );
                }

                // Re-arm the blink clock if this frame drew anything
                // that blinks. Asking the renderer, rather than
                // scanning the grid here, keeps the question where the
                // answer already is — and covers portals, which draw
                // through the same pass.
                //
                // Only when no flip is already pending. Pushing the
                // deadline out on every frame means a program (or a
                // user typing) that redraws more often than
                // `BLINK_PERIOD` never lets it elapse, so the phase
                // freezes — and if it froze on the off half, a
                // blinking cursor stays invisible until the output
                // pauses. Arm the flip once and let it happen on
                // schedule; the frame that follows it arms the next.
                if let Some(tr) = &mut self.term_renderer
                    && tr.take_blink_seen()
                    && self.blink_deadline.is_none()
                {
                    self.blink_deadline = Some(Instant::now() + BLINK_PERIOD);
                }

                canvas.flush();
                // The split point: everything above is ours, the swap
                // below is the compositor's.
                let render = frame_start.elapsed();
                // Tell winit we are about to present. On Wayland this
                // is what schedules the frame callback, and winit then
                // throttles `RedrawRequested` to it — which is the
                // whole mechanism kitty spells `request_frame_render`.
                // Without it winit hands us redraws freely, we swap,
                // and EGL blocks waiting for a callback nobody asked
                // for: measured at 4.7s per frame with the window on
                // another workspace, against 1.6ms to draw it. Since
                // the drain runs one slice per frame, that is the
                // terminal's whole I/O rate.
                if let Some(w) = &self.window {
                    w.pre_present_notify();
                }
                let swap_start = Instant::now();
                self.gl_surface
                    .as_ref()
                    .unwrap()
                    .swap_buffers(self.gl_context.as_ref().unwrap())
                    .unwrap();
                self.trace.frame(render, swap_start.elapsed());
                self.last_frame = Some(Instant::now());
                self.redraw_deadline = None;
            }

            _ => {}
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, _event: ()) {
        // Cleared before the drain, so bytes arriving mid-pass queue a
        // fresh wakeup instead of being stranded in the channel.
        self.pty_wake_pending.store(false, Ordering::Release);
        let asked = self
            .handoff
            .as_ref()
            .and_then(|h| h.requests.try_recv().ok());
        if let Some(asked) = asked
            && self.hand_off(asked)
        {
            event_loop.exit();
            return;
        }
        let drain_start = Instant::now();
        let bytes_before = self.trace.bytes;
        let pass = self.process_pty_output();
        let drained = self.trace.bytes - bytes_before;
        self.trace
            .pass(drain_start.elapsed(), drained, pass.backlog);
        self.pty_backlog = pass.backlog;
        let path = self.focused_leaf_path();
        if let Some(url) = self.jump_engine(&path).and_then(|e| e.take_open_url()) {
            jump_open::requested(&url);
        }
        self.drain_pending_clipboard();
        self.drain_pending_window_title();
        self.drain_terminal_requests();
        self.validate_selection();
        // PTY output may have advanced the target parser's scrollback;
        // rebuild the search index so live matches stay accurate.
        self.invalidate_search_cache();
        // A drag-select autoscroll on a portal target emits
        // `EVT_PORTAL_SCROLL_DELTA`; the client (e.g. vmux) round-trips
        // back with `SetPortalScrollback`, which we just applied. Refresh
        // the head so the highlight follows the content under the cursor.
        // No-op when no drag is active.
        self.update_selection_head();
        self.request_output_redraw();
        if !pass.alive {
            event_loop.exit();
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.trace.report(Some(self.reader_stats.snapshot()));

        // A drain pass is owed: the last one stopped on its time budget
        // so the frame it had produced could be drawn. Asking for it
        // here — after this iteration's redraw, which winit dispatches
        // before `about_to_wait` — is what stops a flooding client from
        // starving the renderer while still consuming its output at
        // full speed.
        if self.pty_backlog {
            self.pty_backlog = false;
            let _ = self.proxy.send_event(());
        }

        // Auto-scroll while a Shift+drag is in progress and the cursor
        // sits past the viewport edge. Schedule a wakeup at
        // `autoscroll_deadline`; once it elapses, scroll one row,
        // re-arm if still out of bounds, and reschedule.
        let now = Instant::now();

        // The blink flip. Armed only while the last frame actually drew
        // something blinking, so an ordinary screen never wakes for it.
        if let Some(deadline) = self.blink_deadline
            && now >= deadline
        {
            self.blink_on = !self.blink_on;
            self.blink_deadline = None;
            if let Some(w) = &self.window {
                w.request_redraw();
            }
        }

        if let Some(deadline) = self.autoscroll_deadline
            && now >= deadline
        {
            self.autoscroll_step();
            self.maybe_arm_autoscroll();
        }

        // An output-driven frame that `request_output_redraw` held back
        // to keep inside `FRAME_MIN_INTERVAL`.
        if let Some(deadline) = self.redraw_deadline
            && now >= deadline
        {
            self.redraw_deadline = None;
            if let Some(w) = &self.window {
                w.request_redraw();
            }
        }

        let next = [
            self.autoscroll_deadline,
            self.blink_deadline,
            self.redraw_deadline,
        ]
        .into_iter()
        .flatten()
        .min();
        match next {
            Some(d) => event_loop.set_control_flow(ControlFlow::WaitUntil(d)),
            None => event_loop.set_control_flow(ControlFlow::Wait),
        }
    }
}

const USAGE: &str = "\
Usage: veter [--shell | -e <command> [args...]]

Options:
  -e, --command <command> [args...]
                 Run <command> instead of the default program. Everything
                 after it is passed to the command.
  -s, --shell    Run $SHELL (or /bin/sh) directly, skipping vmux.
  -h, --help     Print this help and exit.
  -V, --version  Print the version and exit.

Without -e or --shell, veter runs vmux (next to the veter binary, then
on $PATH), falling back to $SHELL, then /bin/sh.";

fn main() {
    // Before the window: `--version` and `--help` have to answer from a
    // terminal. Stop at `-e`, so a flag belonging to the entry-point
    // command (`veter -e vplay --version`) stays that command's business.
    let own_args: Vec<String> = std::env::args()
        .skip(1)
        .take_while(|a| a != "-e" && a != "--command")
        .collect();
    if own_args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{USAGE}");
        return;
    }
    if own_args.iter().any(|a| a == "--version" || a == "-V") {
        println!(
            "veter {}",
            veter_version::long_version(env!("CARGO_PKG_VERSION"))
        );
        return;
    }
    let entry_command = parse_entry_command();
    let config = config::Config::load();
    let event_loop = EventLoop::new().unwrap();
    let proxy = event_loop.create_proxy();
    let mut app = App::new(proxy, config, entry_command);
    event_loop.run_app(&mut app).unwrap();
}

/// Parse what the window runs. Everything after `-e` (or `--command`)
/// is the program + args to run instead of the default vmux/`$SHELL`;
/// `--shell` ahead of it keeps the `$SHELL` fallback but drops vmux.
/// An `-e` with no command after it is ignored.
fn parse_entry_command() -> pty::Program {
    let mut args = std::env::args().skip(1);
    let mut program = pty::Program::Default;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-e" | "--command" => {
                let rest: Vec<String> = args.collect();
                if !rest.is_empty() {
                    program = pty::Program::Command(rest);
                }
                break;
            }
            "-s" | "--shell" => program = pty::Program::Shell,
            _ => {}
        }
    }
    program
}

/// Diagnostic-only trace of keyboard bytes about to be written to the
/// inner PTY. Enable with `VETER_DEBUG_INPUT=1`; output goes to
/// `/tmp/veter-input.log` with the same hexdump format as vsd's
/// renderer-input trace, so the two logs can be lined up
/// timestamp-wise to find where bytes go missing or get reordered.
fn trace_keyboard_send(bytes: &[u8]) {
    use std::io::Write;
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let enabled = *ENABLED.get_or_init(|| {
        std::env::var_os("VETER_DEBUG_INPUT").map(|v| v != "0" && !v.is_empty()) == Some(true)
    });
    if !enabled {
        return;
    }
    let mut file = match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open("/tmp/veter-input.log")
    {
        Ok(f) => f,
        Err(_) => return,
    };
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let mut line = format!(
        "[{:>10}.{:03}] {:3} bytes: ",
        ts.as_secs(),
        ts.subsec_millis(),
        bytes.len()
    );
    for &b in bytes {
        line.push_str(&format!("{:02X} ", b));
    }
    line.push('|');
    for &b in bytes {
        line.push(if b.is_ascii_graphic() || b == b' ' {
            b as char
        } else {
            '.'
        });
    }
    line.push_str("|\n");
    let _ = file.write_all(line.as_bytes());
}

#[cfg(test)]
mod kitty_keyboard_tests {
    use super::*;

    fn enc(key: Key, mods: ModifiersState) -> Option<String> {
        encode_kitty_disambiguated(&key, mods).map(|b| String::from_utf8(b).unwrap())
    }

    fn ch(c: &str) -> Key {
        Key::Character(c.into())
    }

    /// The key the flag exists for. As `CSI 27 u` it is a complete
    /// sequence, so no reader downstream has to start a timer to find
    /// out whether more is coming — which is the whole point.
    #[test]
    fn esc_is_a_complete_sequence() {
        assert_eq!(
            enc(Key::Named(NamedKey::Escape), ModifiersState::empty()).as_deref(),
            Some("\x1b[27u")
        );
    }

    #[test]
    fn modifiers_are_one_plus_their_bits() {
        assert_eq!(
            enc(ch("a"), ModifiersState::CONTROL).as_deref(),
            Some("\x1b[97;5u")
        );
        assert_eq!(
            enc(ch("a"), ModifiersState::ALT).as_deref(),
            Some("\x1b[97;3u")
        );
        assert_eq!(
            enc(ch("a"), ModifiersState::CONTROL | ModifiersState::ALT).as_deref(),
            Some("\x1b[97;7u")
        );
        assert_eq!(
            enc(ch("A"), ModifiersState::SHIFT | ModifiersState::ALT).as_deref(),
            Some("\x1b[97;4u"),
            "shift is reported in the modifier field, not in the codepoint"
        );
    }

    /// vmux's default prefix, which is why vmux has to match this
    /// spelling or lose its prefix key inside any program that turns
    /// the protocol on.
    #[test]
    fn ctrl_space_is_the_space_codepoint() {
        assert_eq!(
            enc(Key::Named(NamedKey::Space), ModifiersState::CONTROL).as_deref(),
            Some("\x1b[32;5u")
        );
    }

    /// Everything flag 1 does not cover keeps its legacy bytes: those
    /// encodings are unambiguous already, and re-spelling them is what
    /// the other four flags are for. Returning `None` is what lets the
    /// caller fall through to the table it always used.
    #[test]
    fn unambiguous_keys_keep_their_legacy_encodings() {
        for key in [
            Key::Named(NamedKey::Enter),
            Key::Named(NamedKey::Tab),
            Key::Named(NamedKey::Backspace),
            Key::Named(NamedKey::ArrowUp),
            Key::Named(NamedKey::F1),
            Key::Named(NamedKey::Space),
            ch("a"),
        ] {
            assert_eq!(enc(key.clone(), ModifiersState::empty()), None, "{key:?}");
        }
        // Shift alone is just a capital letter, not an ambiguity.
        assert_eq!(enc(ch("A"), ModifiersState::SHIFT), None);
        // And a bare modifier press is nothing at all.
        assert_eq!(
            enc(Key::Named(NamedKey::Control), ModifiersState::CONTROL),
            None
        );
    }

    /// Ctrl+[ and Esc share a byte in the legacy encoding; under the
    /// protocol they stop colliding, which is the disambiguation the
    /// flag is named for.
    #[test]
    fn ctrl_bracket_stops_colliding_with_esc() {
        assert_eq!(
            enc(ch("["), ModifiersState::CONTROL).as_deref(),
            Some("\x1b[91;5u")
        );
        assert_eq!(
            enc(Key::Named(NamedKey::Escape), ModifiersState::empty()).as_deref(),
            Some("\x1b[27u")
        );
    }
}

#[cfg(test)]
mod mouse_report_tests {
    use super::*;
    use vt100::{MouseProtocolEncoding as Enc, MouseProtocolMode as Mode};

    /// A cell/pixel pair for a pointer 48 cells across and 10 down,
    /// as `cursor_to_host_pos` would resolve it on a 10x20 cell.
    fn pos(col: u32, row: u32) -> MousePos {
        MousePos {
            col,
            row,
            px: (col - 1) * 10 + 1,
            py: (row - 1) * 20 + 1,
        }
    }

    /// A report must be spelled in the encoding the host program
    /// negotiated. Emitting SGR to a program that never enabled 1006
    /// (its terminfo lacks `XM`, so ncurses matches `kmous=\E[M`)
    /// delivers `ESC [ < …` to it as literal keystrokes.
    #[test]
    fn report_follows_negotiated_encoding() {
        // SGR (1006): unchanged, and the only one with an `m` release.
        assert_eq!(
            encode_mouse_report(Mode::PressRelease, Enc::Sgr, 0, pos(48, 10), true).unwrap(),
            b"\x1b[<0;48;10M".to_vec()
        );
        assert_eq!(
            encode_mouse_report(Mode::PressRelease, Enc::Sgr, 0, pos(48, 10), false).unwrap(),
            b"\x1b[<0;48;10m".to_vec()
        );

        // Legacy: `ESC [ M` with each value offset by 32, and a release
        // spelled as button 3 rather than a final `m`.
        assert_eq!(
            encode_mouse_report(Mode::PressRelease, Enc::Default, 0, pos(48, 10), true).unwrap(),
            vec![0x1b, b'[', b'M', 32, 48 + 32, 10 + 32]
        );
        assert_eq!(
            encode_mouse_report(Mode::PressRelease, Enc::Default, 0, pos(48, 10), false).unwrap(),
            vec![0x1b, b'[', b'M', 32 + 3, 48 + 32, 10 + 32]
        );
        // Modifier and motion bits survive the release rewrite.
        assert_eq!(
            encode_mouse_report(Mode::ButtonMotion, Enc::Default, 4 | 32, pos(5, 6), false)
                .unwrap(),
            vec![0x1b, b'[', b'M', 32 + 4 + 32 + 3, 5 + 32, 6 + 32]
        );

        // Reporting off: nothing, whatever the encoding says.
        assert!(encode_mouse_report(Mode::None, Enc::Sgr, 0, pos(1, 1), true).is_none());
        // X10 (DECSET 9) has no release report at all.
        assert!(encode_mouse_report(Mode::Press, Enc::Default, 0, pos(48, 10), false).is_none());
        assert!(encode_mouse_report(Mode::Press, Enc::Sgr, 0, pos(48, 10), false).is_none());

        // Legacy cannot spell a cell past 223; drop rather than lie.
        assert!(
            encode_mouse_report(Mode::PressRelease, Enc::Default, 0, pos(224, 10), true).is_none()
        );
        // UTF-8 (1005) can, as a multi-byte code point.
        let utf8 =
            encode_mouse_report(Mode::PressRelease, Enc::Utf8, 0, pos(224, 10), true).unwrap();
        assert_eq!(&utf8[..3], b"\x1b[M");
        assert_eq!(
            String::from_utf8(utf8[3..].to_vec()).unwrap(),
            format!(
                "{}{}{}",
                ' ',
                char::from_u32(224 + 32).unwrap(),
                char::from_u32(10 + 32).unwrap()
            )
        );

        // The wheel is a press-only button in every encoding.
        assert_eq!(
            encode_mouse_report(Mode::PressRelease, Enc::Default, 64, pos(1, 1), true).unwrap(),
            vec![0x1b, b'[', b'M', 64 + 32, 33, 33]
        );
    }

    /// SGR-Pixels (?1016) is 1006's framing with the pointer's pixel
    /// position in place of its cell, so the same event differs from
    /// the SGR report in its two numbers and nothing else.
    #[test]
    fn sgr_pixels_reports_pixels_not_cells() {
        let p = pos(48, 10); // px = 471, py = 181 on a 10x20 cell
        assert_eq!(
            encode_mouse_report(Mode::PressRelease, Enc::SgrPixels, 0, p, true).unwrap(),
            b"\x1b[<0;471;181M".to_vec()
        );
        assert_eq!(
            encode_mouse_report(Mode::PressRelease, Enc::SgrPixels, 0, p, false).unwrap(),
            b"\x1b[<0;471;181m".to_vec()
        );
        // Past column 223 the legacy encodings give up; pixels never
        // have that ceiling, which is half the reason 1006 exists.
        assert_eq!(
            encode_mouse_report(Mode::ButtonMotion, Enc::SgrPixels, 0x20, pos(400, 1), true)
                .unwrap(),
            b"\x1b[<32;3991;1M".to_vec()
        );
        // Mode gating is the encoding's business as much as SGR's.
        assert!(encode_mouse_report(Mode::None, Enc::SgrPixels, 0, p, true).is_none());
        assert!(encode_mouse_report(Mode::Press, Enc::SgrPixels, 0, p, false).is_none());
    }
}

#[cfg(test)]
mod jump_label_tests {
    use super::*;
    use std::collections::HashSet;

    fn parse(bytes: &[u8], rows: u16, cols: u16) -> vt100::Parser {
        let mut p = vt100::Parser::new(rows, cols, 100);
        p.process(bytes);
        p
    }

    #[test]
    fn char_at_col_reads_next_cell() {
        // "foo bar" — the char right after the match "foo" (col_end 3)
        // is a space; after "bar" (col_end 7) the row ends -> None.
        let mut p = parse(b"foo bar", 1, 20);
        let idx = search::extract_indexed_text(p.screen(), 0);
        let row = &idx.rows[0];
        assert_eq!(char_at_col(row, 0), Some('f'));
        assert_eq!(char_at_col(row, 3), Some(' '));
        assert_eq!(char_at_col(row, 4), Some('b'));
        // Past the trailing-stripped content -> no continuation char.
        assert_eq!(char_at_col(row, 7), None);
    }

    #[test]
    fn char_at_col_handles_wide_chars() {
        // "あb": あ is wide (cols 0..2), b at col 2. col 1 is the wide
        // continuation and has no lead byte -> None; col 2 is 'b'.
        let mut p = parse("あb".as_bytes(), 1, 10);
        let idx = search::extract_indexed_text(p.screen(), 0);
        let row = &idx.rows[0];
        assert_eq!(char_at_col(row, 0), Some('あ'));
        assert_eq!(char_at_col(row, 1), None);
        assert_eq!(char_at_col(row, 2), Some('b'));
    }

    #[test]
    fn next_word_end_steps_one_token() {
        // "ls $HOME": from the end of "ls" (col 1) the next word is
        // "$HOME", ending on 'E' at col 7. Stepping again finds only
        // trailing space -> None (whole line covered).
        let mut p = parse(b"ls $HOME", 1, 20);
        assert_eq!(next_word_end_in_parser(&mut p, 0, 0, 1), Some((0, 7)));
        assert_eq!(next_word_end_in_parser(&mut p, 0, 0, 7), None);
    }

    #[test]
    fn next_word_end_skips_runs_of_whitespace() {
        // Multiple spaces between tokens are skipped; the end lands on
        // the last cell of the following token.
        let mut p = parse(b"a   bb", 1, 20);
        assert_eq!(next_word_end_in_parser(&mut p, 0, 0, 0), Some((0, 5)));
        assert_eq!(next_word_end_in_parser(&mut p, 0, 0, 5), None);
    }

    #[test]
    fn next_word_end_follows_soft_wrap() {
        // cols=4: "abcd" fills row 0 (wrapped), " ef" continues on row
        // 1. From the end of "abcd" (0,3) the next word "ef" ends at
        // (1,2), proving the walk follows the wrap into the next row.
        let mut p = parse(b"abcd ef", 2, 4);
        assert!(p.screen().row_wrapped(0));
        assert_eq!(next_word_end_in_parser(&mut p, 0, 0, 3), Some((1, 2)));
        assert_eq!(next_word_end_in_parser(&mut p, 0, 1, 2), None);
    }

    #[test]
    fn logical_line_bounds_spans_one_row() {
        let mut p = parse(b"hello world", 2, 20);
        // Column 0 through the last non-blank cell — trailing blanks
        // are not part of the line, leading ones would be.
        assert_eq!(
            logical_line_bounds_in_parser(&mut p, 0, 0),
            Some(((0, 0), (0, 10)))
        );
    }

    #[test]
    fn logical_line_bounds_keeps_indentation() {
        let mut p = parse(b"    indented", 2, 20);
        // Starts at column 0, not at the first word: indentation is
        // part of the line.
        assert_eq!(
            logical_line_bounds_in_parser(&mut p, 0, 0),
            Some(((0, 0), (0, 11)))
        );
    }

    #[test]
    fn logical_line_bounds_follows_soft_wrap_both_ways() {
        // cols=4: "abcd" fills row 0 and wraps into " ef" on row 1.
        let mut p = parse(b"abcd ef", 2, 4);
        assert!(p.screen().row_wrapped(0));
        let expected = Some(((0, 0), (1, 2)));
        // Same answer from anywhere in the chain — the walk goes back to
        // the head as well as forward to the tail.
        assert_eq!(logical_line_bounds_in_parser(&mut p, 0, 0), expected);
        assert_eq!(logical_line_bounds_in_parser(&mut p, 0, 1), expected);
    }

    #[test]
    fn logical_line_bounds_matches_walking_words_to_the_end() {
        // The whole-line gesture must land exactly where repeatedly
        // pressing the label key lands, or `A` and `aaa…` would
        // disagree about the same line.
        let mut p = parse(b"one two three", 2, 20);
        let (_, end) = logical_line_bounds_in_parser(&mut p, 0, 0).unwrap();
        let mut head = (0i64, 0u16);
        while let Some(next) = next_word_end_in_parser(&mut p, 0, head.0, head.1) {
            head = next;
        }
        assert_eq!(head, end);
    }

    #[test]
    fn logical_line_bounds_rejects_a_blank_line() {
        let mut p = parse(b"   ", 2, 20);
        assert_eq!(logical_line_bounds_in_parser(&mut p, 0, 0), None);
    }

    #[test]
    fn whole_line_marker_sits_past_the_line_end() {
        let mut seen = HashSet::new();
        // Line ends at col 10 of row 3; the word label is elsewhere.
        assert_eq!(
            whole_line_marker(((3, 0), (3, 10)), 20, (3, 4), &mut seen),
            Some((3, 11))
        );
    }

    #[test]
    fn whole_line_marker_clamps_at_the_last_column() {
        let mut seen = HashSet::new();
        // A line filling the row has nowhere past it to draw, so the
        // marker lands on the last cell rather than off-screen.
        assert_eq!(
            whole_line_marker(((0, 0), (0, 19)), 20, (0, 4), &mut seen),
            Some((0, 19))
        );
    }

    #[test]
    fn whole_line_marker_yields_to_the_word_label() {
        let mut seen = HashSet::new();
        // The match's word ends the line, so both glyphs want the same
        // cell — the word label keeps it.
        assert_eq!(
            whole_line_marker(((2, 0), (2, 7)), 20, (2, 8), &mut seen),
            None
        );
    }

    #[test]
    fn whole_line_marker_is_once_per_logical_line() {
        let mut seen = HashSet::new();
        // Two matches on the same wrapped paragraph (chain head line 5)
        // share one marker: pressing either shifted key selects the same
        // line, so a second glyph would be noise.
        assert!(whole_line_marker(((5, 0), (6, 3)), 20, (5, 2), &mut seen).is_some());
        assert_eq!(
            whole_line_marker(((5, 0), (6, 3)), 20, (6, 1), &mut seen),
            None
        );
        // A different line still gets its own.
        assert!(whole_line_marker(((9, 0), (9, 3)), 20, (9, 1), &mut seen).is_some());
    }

    #[test]
    fn shifted_label_maps_only_real_shifts() {
        assert_eq!(shifted_label('A'), Some('a'));
        assert_eq!(shifted_label('S'), Some('s'));
        // A lowercase label is the plain word press, not its own shift.
        assert_eq!(shifted_label('a'), None);
        // Not in the alphabet: 'n'/'N' are reserved for navigation.
        assert_eq!(shifted_label('N'), None);
        assert_eq!(shifted_label('Z'), None);
        // Non-alphabetic and multi-char lowerings map to nothing.
        assert_eq!(shifted_label('1'), None);
        assert_eq!(shifted_label('İ'), None);
    }

    #[test]
    fn labels_assigned_in_order() {
        let labels = assign_jump_labels(&[0, 1, 2], &HashSet::new(), JUMP_LABEL_ALPHABET, |_| None);
        let chars: Vec<char> = labels.iter().map(|(_, c)| *c).collect();
        let idxs: Vec<usize> = labels.iter().map(|(i, _)| *i).collect();
        assert_eq!(idxs, vec![0, 1, 2]);
        // First three of the home-row alphabet.
        assert_eq!(chars, vec!['a', 's', 'd']);
    }

    #[test]
    fn excluded_chars_are_skipped() {
        // Exclude 'a' and 'd' (chars that could continue a match): the
        // assignment must not hand them out, falling through to 's', 'f'.
        let excluded: HashSet<char> = ['a', 'd'].into_iter().collect();
        let labels = assign_jump_labels(&[10, 11], &excluded, JUMP_LABEL_ALPHABET, |_| None);
        let chars: Vec<char> = labels.iter().map(|(_, c)| *c).collect();
        assert_eq!(chars, vec!['s', 'f']);
        // The original match indices are preserved.
        assert_eq!(labels[0].0, 10);
        assert_eq!(labels[1].0, 11);
    }

    /// Replicate `recompute_labels`' exclusion + assignment for a
    /// realistic `ls` screen, querying "p". The cell after the "P" in
    /// "Pictures" is "i", so "i" must be excluded and never handed out
    /// as a label — otherwise typing "Pi" to narrow would be hijacked.
    #[test]
    fn continuation_char_excluded_from_labels() {
        let mut p = parse(b"Desktop Documents Pictures Public Templates Videos", 1, 60);
        let idx = search::extract_indexed_text(p.screen(), 0);
        let matches = search::find_matches(&idx, "p", true);
        assert!(!matches.is_empty());

        let mut line_row = std::collections::HashMap::new();
        for (i, r) in idx.rows.iter().enumerate() {
            line_row.insert(r.line, i);
        }
        let mut excluded = HashSet::new();
        let mut visible = Vec::new();
        for (i, m) in matches.iter().enumerate() {
            visible.push(i);
            if let Some(&ri) = line_row.get(&m.line)
                && let Some(c) = char_at_col(&idx.rows[ri], m.col_end)
            {
                excluded.insert(c.to_ascii_lowercase());
            }
        }
        assert!(
            excluded.contains(&'i'),
            "expected 'i' excluded, got {excluded:?}"
        );
        let labels = assign_jump_labels(&visible, &excluded, JUMP_LABEL_ALPHABET, |_| None);
        assert!(
            labels.iter().all(|(_, c)| *c != 'i'),
            "no label should be 'i': {labels:?}"
        );
    }

    #[test]
    fn surplus_matches_left_unlabelled() {
        // More visible matches than usable alphabet -> the leftmost are
        // labelled, the rest are dropped (still nav-reachable via n/N).
        let n = JUMP_LABEL_ALPHABET.len();
        let visible: Vec<usize> = (0..n + 5).collect();
        let labels = assign_jump_labels(&visible, &HashSet::new(), JUMP_LABEL_ALPHABET, |_| None);
        assert_eq!(labels.len(), n);
        assert_eq!(labels.last().unwrap().0, n - 1);
    }

    /// Hint mode reaches further than search does before it runs out of
    /// labels — a screen of `ls -la` output carries far more hints than a
    /// query carries matches, and an unlabelled hint is unreachable (there
    /// is no `n`/`N` in that mode).
    #[test]
    fn hint_alphabet_is_the_longer_one() {
        assert!(HINT_LABEL_ALPHABET.len() > JUMP_LABEL_ALPHABET.len());
        // Every label is distinct — a duplicate would silently make one
        // hint unreachable.
        let unique: HashSet<char> = HINT_LABEL_ALPHABET.iter().copied().collect();
        assert_eq!(unique.len(), HINT_LABEL_ALPHABET.len());
        // The home row still comes first, so the muscle memory carries
        // over from search.
        assert_eq!(
            &HINT_LABEL_ALPHABET[..JUMP_LABEL_ALPHABET.len()],
            JUMP_LABEL_ALPHABET
        );
    }

    /// Hint mode's alphabet is the base64 set: 64 distinct keys, the
    /// unshifted ones handed out before any capital.
    #[test]
    fn hint_alphabet_is_base64() {
        let set: HashSet<char> = HINT_LABEL_ALPHABET.iter().copied().collect();
        let base64: HashSet<char> = ('A'..='Z')
            .chain('a'..='z')
            .chain('0'..='9')
            .chain(['+', '/'])
            .collect();
        assert_eq!(set, base64);
        let first_shifted = HINT_LABEL_ALPHABET
            .iter()
            .position(|c| c.is_ascii_uppercase())
            .unwrap();
        assert!(
            HINT_LABEL_ALPHABET[..first_shifted]
                .iter()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        );
        assert_eq!(first_shifted, 36);
    }

    /// Hint mode has no query, so nothing is ever excluded: with no
    /// labels carried over, the label a hint gets depends only on its
    /// position.
    #[test]
    fn hint_labels_ignore_the_exclusion_set() {
        let visible: Vec<usize> = (0..4).collect();
        let labels = assign_jump_labels(&visible, &HashSet::new(), HINT_LABEL_ALPHABET, |_| None);
        let chars: Vec<char> = labels.iter().map(|(_, c)| *c).collect();
        assert_eq!(chars, vec!['a', 's', 'd', 'f']);
    }

    /// A match that stays on screen keeps its letter when one above it
    /// scrolls away — the busy-program case, where reading-order
    /// assignment moved every letter up by one between the frame the
    /// user read and the keypress.
    #[test]
    fn labels_survive_a_match_scrolling_off() {
        // Last frame: matches 0..4 were a, s, d, f. Match 0 has left the
        // viewport and match 4 has arrived.
        let before = ['a', 's', 'd', 'f'];
        let previous = |idx: usize| before.get(idx).copied();
        let labels = assign_jump_labels(
            &[1, 2, 3, 4],
            &HashSet::new(),
            HINT_LABEL_ALPHABET,
            previous,
        );
        assert_eq!(labels, vec![(1, 's'), (2, 'd'), (3, 'f'), (4, 'a')]);
    }

    /// A carried-over letter that has since become a query continuation
    /// is dropped rather than kept, and nothing is labelled twice.
    #[test]
    fn carried_labels_still_respect_exclusions_and_uniqueness() {
        let excluded: HashSet<char> = ['s'].into_iter().collect();
        // Both matches claim 'a'; match 1's old 's' is now excluded.
        let previous = |idx: usize| [Some('a'), Some('a'), Some('s')][idx];
        let labels = assign_jump_labels(&[0, 1, 2], &excluded, JUMP_LABEL_ALPHABET, previous);
        assert_eq!(labels, vec![(0, 'a'), (1, 'd'), (2, 'f')]);
    }

    /// End-to-end for the one conversion `App::select_hint` performs:
    /// a hint's exclusive `col_end` becomes an inclusive selection head.
    /// Run through the real extraction path, so an off-by-one here shows
    /// up as the wrong text on the clipboard — which is the only place
    /// the user would ever notice it.
    fn hint_selection_text(text: &str, cols: u16, kind: hints::HintKind) -> Vec<String> {
        let mut p = parse(text.as_bytes(), 24, cols);
        let idx = search::extract_indexed_text(p.screen(), 0);
        let found = hints::find_hints(
            &idx,
            &hints::HintConfig {
                kinds: vec![kind],
                extra_file_extensions: Vec::new(),
            },
        );
        found
            .into_iter()
            .map(|h| {
                let sel = Selection {
                    target: SelectionTarget::Host,
                    anchor_line: h.span.line,
                    anchor_col: h.span.col_start,
                    head_line: h.span.end_line,
                    head_col: h.span.col_end.saturating_sub(1),
                    dragging: false,
                    block_cols: None,
                    hint_kind: Some(h.kind),
                };
                extract_text_from_parser(&mut p, 0, &sel)
            })
            .collect()
    }

    #[test]
    fn selecting_a_hint_copies_exactly_the_hint() {
        assert_eq!(
            hint_selection_text("see https://example.com/a/b now", 80, hints::HintKind::Url),
            vec!["https://example.com/a/b"]
        );
        assert_eq!(
            hint_selection_text("edit src/main.rs:42:7 please", 80, hints::HintKind::Path),
            vec!["src/main.rs:42:7"]
        );
    }

    /// The wrapped case: the selection spans two rows, and the extraction
    /// path joins them without a newline (the row is soft-wrapped), so
    /// the URL comes back in one piece.
    #[test]
    fn selecting_a_wrapped_hint_copies_it_whole() {
        let url = "https://example.com/very/long/path/that/wraps";
        assert_eq!(
            hint_selection_text(url, 20, hints::HintKind::Url),
            vec![url]
        );
    }
}

#[cfg(test)]
mod image_crop_tests {
    use super::*;
    use rgb::RGBA8;
    use std::cell::Cell;

    /// A `w`×`h` image whose every pixel encodes its own coordinates,
    /// so a crop can be checked by reading the pixels back.
    fn coded_image(w: u32, h: u32) -> vge::state::UploadedImage {
        let pixels = (0..h)
            .flat_map(|y| (0..w).map(move |x| RGBA8::new(x as u8, y as u8, 0, 255)))
            .collect();
        vge::state::UploadedImage {
            width: w,
            height: h,
            pixels,
            gpu: Cell::new(None),
            source_encoding: 0x01,
            source_data: Vec::new(),
            refs: 1,
            was_referenced: true,
            pinned: false,
        }
    }

    fn rect(x: f32, y: f32, w: f32, h: f32) -> vge::codec::Rect {
        vge::codec::Rect { x, y, w, h }
    }

    /// The (x, y) each pixel was tagged with, in row-major order.
    fn coords(rgba: &[u8]) -> Vec<(u8, u8)> {
        rgba.chunks_exact(4).map(|p| (p[0], p[1])).collect()
    }

    #[test]
    fn no_roi_copies_the_whole_image() {
        let img = coded_image(3, 2);
        let (w, h, bytes) = crop_uploaded_image(&img, None).unwrap();
        assert_eq!((w, h), (3, 2));
        assert_eq!(bytes.len(), 3 * 2 * 4);
        assert_eq!(
            coords(&bytes),
            vec![(0, 0), (1, 0), (2, 0), (0, 1), (1, 1), (2, 1)]
        );
    }

    #[test]
    fn roi_selects_the_sampled_region() {
        let img = coded_image(4, 4);
        // The 2x2 block at (1, 2) — what a sprite-sheet frame looks like.
        let (w, h, bytes) = crop_uploaded_image(&img, Some(rect(1.0, 2.0, 2.0, 2.0))).unwrap();
        assert_eq!((w, h), (2, 2));
        assert_eq!(coords(&bytes), vec![(1, 2), (2, 2), (1, 3), (2, 3)]);
    }

    #[test]
    fn roi_is_clamped_to_the_image() {
        let img = coded_image(4, 4);
        // Overruns the right and bottom edges; the renderer clamps the
        // same way, so the copy must match what was drawn.
        let (w, h, bytes) = crop_uploaded_image(&img, Some(rect(3.0, 3.0, 99.0, 99.0))).unwrap();
        assert_eq!((w, h), (1, 1));
        assert_eq!(coords(&bytes), vec![(3, 3)]);

        // Negative origin clamps to zero rather than wrapping.
        let (w, h, _) = crop_uploaded_image(&img, Some(rect(-5.0, -5.0, 7.0, 7.0))).unwrap();
        assert_eq!((w, h), (2, 2));
    }

    #[test]
    fn subpixel_roi_rounds_outward() {
        let img = coded_image(4, 4);
        // A region strictly inside one pixel still yields that pixel —
        // rounding inward would produce an empty copy.
        let (w, h, bytes) = crop_uploaded_image(&img, Some(rect(1.2, 1.2, 0.4, 0.4))).unwrap();
        assert_eq!((w, h), (1, 1));
        assert_eq!(coords(&bytes), vec![(1, 1)]);
    }

    #[test]
    fn degenerate_rois_yield_nothing() {
        let img = coded_image(4, 4);
        // Zero-area is legal on the wire (§7.5) and renders nothing.
        assert!(crop_uploaded_image(&img, Some(rect(1.0, 1.0, 0.0, 2.0))).is_none());
        // Entirely outside the image.
        assert!(crop_uploaded_image(&img, Some(rect(10.0, 10.0, 2.0, 2.0))).is_none());
        // Non-finite components can't be rounded into indices.
        assert!(crop_uploaded_image(&img, Some(rect(f32::NAN, 0.0, 2.0, 2.0))).is_none());
        assert!(crop_uploaded_image(&img, Some(rect(0.0, 0.0, f32::INFINITY, 2.0))).is_none());
        // A zero-sized image has nothing to copy either.
        assert!(crop_uploaded_image(&coded_image(0, 0), None).is_none());
    }
}

#[cfg(test)]
mod reader_stats_tests {
    use super::*;

    /// The property the old counter got wrong: a wait that spans two
    /// report windows has to land in both, in proportion. Adding the
    /// duration when the call returned put all of it in whichever
    /// window it happened to finish in — 4988ms of blocking reported
    /// inside a 1.02s window.
    #[test]
    fn a_wait_is_attributed_as_it_elapses() {
        let done = AtomicU64::new(500);
        let since = AtomicU64::new(0);

        // Nothing in progress: only the settled total counts.
        assert_eq!(ReaderStats::total(&done, &since, 1_000), 500);

        // A wait that began at 800 and has not ended yet.
        since.store(801, Ordering::Relaxed);
        assert_eq!(ReaderStats::total(&done, &since, 1_000), 700);
        assert_eq!(ReaderStats::total(&done, &since, 1_500), 1_200);

        // Which is the point: the difference of two totals is the time
        // blocked between them, never more.
        let a = ReaderStats::total(&done, &since, 1_000);
        let b = ReaderStats::total(&done, &since, 1_500);
        assert_eq!(b - a, 500);
    }

    /// A window in which the reader never waited reports zero, rather
    /// than inheriting the tail of a wait that ended in it.
    #[test]
    fn a_settled_counter_does_not_drift() {
        let done = AtomicU64::new(42);
        let since = AtomicU64::new(0);
        let a = ReaderStats::total(&done, &since, 10);
        let b = ReaderStats::total(&done, &since, 10_000);
        assert_eq!(b - a, 0);
    }
}

#[cfg(test)]
mod frame_pacing_tests {
    use super::*;

    /// The drain asks for a frame after every pass; the pacing is what
    /// stops each of those passes waiting on one. Before it, a visible
    /// window spent 35-80ms per pass waiting where an occluded one
    /// spent 0.6ms, for the same bytes.
    #[test]
    fn output_frames_are_spaced_but_never_dropped() {
        let now = Instant::now();
        // Nothing drawn yet: draw immediately.
        assert_eq!(deferred_frame_deadline(None, now), None);

        // Just drew: come back when the interval is up, not never.
        let last = now - FRAME_MIN_INTERVAL / 2;
        assert_eq!(
            deferred_frame_deadline(Some(last), now),
            Some(last + FRAME_MIN_INTERVAL),
        );

        // The interval has passed: draw immediately.
        let last = now - FRAME_MIN_INTERVAL * 2;
        assert_eq!(deferred_frame_deadline(Some(last), now), None);
    }

    /// Exactly on the boundary counts as due, so a steady stream paces
    /// at the interval instead of one tick behind it.
    #[test]
    fn the_boundary_itself_is_due() {
        let now = Instant::now();
        assert_eq!(
            deferred_frame_deadline(Some(now - FRAME_MIN_INTERVAL), now),
            None,
        );
    }
}

#[cfg(test)]
mod window_title_tests {
    use super::*;

    use clipboard::TerminalRequest as Req;

    fn requests_from(bytes: &[u8]) -> Vec<Req> {
        let mut parser =
            vt100::Parser::new_with_callbacks(24, 80, 0, clipboard::HostCallbacks::default());
        parser.process(bytes);
        std::mem::take(&mut parser.callbacks_mut().pending_requests)
    }

    /// The queries a program blocks on have to reach the App, which is
    /// the only layer that knows the palette and the cell metrics.
    #[test]
    fn the_queries_that_block_a_sender_reach_the_app() {
        assert_eq!(
            requests_from(b"\x1b]11;?\x07"),
            vec![Req::QueryDynamic(vt100::DynamicColor::Background)],
        );
        assert_eq!(requests_from(b"\x1b[16t"), vec![Req::SizeReport(16)]);
        assert_eq!(requests_from(b"\x1b]4;9;?\x07"), vec![Req::QueryPalette(9)]);
    }

    /// terminfo's `initc` and `oc`, and the `smcup` / `rmcup` title
    /// stack.
    #[test]
    fn palette_and_title_commands_arrive_parsed_and_in_order() {
        assert_eq!(
            requests_from(b"\x1b]4;1;rgb:ff/00/80\x1b\\"),
            vec![Req::SetPalette(1, (0xff, 0x00, 0x80))],
        );
        assert_eq!(
            requests_from(b"\x1b]104\x07"),
            vec![Req::ResetPalette(None)]
        );
        assert_eq!(
            requests_from(b"\x1b[22;0;0t\x1b[23;0;0t"),
            vec![Req::PushTitle, Req::PopTitle],
        );
        // A spec that doesn't parse is dropped rather than queued.
        assert!(requests_from(b"\x1b]11;lolwhat\x07").is_empty());
    }

    /// `OSC 10 ; fg ; bg` names each colour after the last, so one
    /// command can carry several.
    #[test]
    fn a_chained_dynamic_colour_command_sets_each_in_turn() {
        assert_eq!(
            requests_from(b"\x1b]10;#ffffff;#000000\x07"),
            vec![
                Req::SetDynamic(vt100::DynamicColor::Foreground, (255, 255, 255)),
                Req::SetDynamic(vt100::DynamicColor::Background, (0, 0, 0)),
            ],
        );
    }

    /// A program spinning on colour queries must not be able to grow
    /// the queue without bound.
    #[test]
    fn the_request_queue_is_bounded() {
        let flood = b"\x1b]11;?\x07".repeat(1000);
        assert!(requests_from(&flood).len() <= 256);
    }

    #[test]
    fn title_is_shown_against_the_app_name() {
        assert_eq!(window_title_for("Claude Code"), "Claude Code — Veter");
        // No title (or one that sanitized down to nothing) leaves the
        // bare app name rather than a dangling separator.
        assert_eq!(window_title_for(""), "Veter");
    }

    #[test]
    fn sanitize_drops_control_chars_and_clamps() {
        assert_eq!(
            sanitize_window_title("  vim \x07~/notes\x1b  "),
            "vim ~/notes"
        );
        let long = "x".repeat(MAX_TITLE_CHARS * 2);
        assert_eq!(
            sanitize_window_title(&long).chars().count(),
            MAX_TITLE_CHARS
        );
        assert_eq!(sanitize_window_title("\x01\x02"), "");
    }

    #[test]
    fn host_callbacks_capture_osc_0_and_2() {
        let mut parser =
            vt100::Parser::new_with_callbacks(24, 80, 0, clipboard::HostCallbacks::default());
        parser.process(b"\x1b]2;second\x07");
        assert_eq!(
            parser.callbacks_mut().pending_title.take().as_deref(),
            Some("second")
        );
        // OSC 0 sets icon name and title together; the title half lands.
        parser.process(b"\x1b]0;both\x1b\\");
        assert_eq!(
            parser.callbacks_mut().pending_title.take().as_deref(),
            Some("both")
        );
        // Only the most recent one survives an undrained burst.
        parser.process(b"\x1b]2;a\x07\x1b]2;b\x07");
        assert_eq!(
            parser.callbacks_mut().pending_title.take().as_deref(),
            Some("b")
        );
    }

    #[test]
    fn an_empty_title_restores_the_app_name() {
        let mut parser =
            vt100::Parser::new_with_callbacks(24, 80, 0, clipboard::HostCallbacks::default());
        parser.process(b"\x1b]2;busy\x07\x1b]2;\x07");
        let raw = parser.callbacks_mut().pending_title.take().unwrap();
        assert_eq!(window_title_for(&sanitize_window_title(&raw)), "Veter");
    }
}
