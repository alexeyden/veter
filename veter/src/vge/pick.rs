// Pointer hit-testing index for VGE content.
//
// VGE elements carry no extent on the wire — a `DrawText` is a string
// and an origin (§7.4), not a box — and where one lands on screen is
// the product of scrollback anchoring (§5.2), an optional per-element
// affine transform (§9.11), the ancestor chain of clip rects (§9.2)
// and, inside a portal, that portal's own origin and clip. A separate
// hit-test walk would have to re-derive all of it and keep the copy in
// step with the renderer forever; for text it would additionally have
// to re-shape the run to find which character the pointer is over.
//
// So the index is a *by-product of drawing*. `vge::render` pushes one
// [`PickItem`] per `DrawText` / `DrawImage` it paints and takes the
// device matrix straight off the canvas: femtovg's `set_transform`
// premultiplies, so `Canvas::transform()` at draw time already carries
// the portal translation and every ancestor transform. The geometry is
// correct by construction.
//
// Only text and images are indexed. Every other shape stays
// transparent to the pointer, so a client painting a full-screen
// background (vfm's tile grid) doesn't swallow ordinary grid selection
// underneath it.
//
// The list is rebuilt each frame and read on the next pointer event.
// It can only go stale if something moved, and anything that moves
// also asks for a redraw.

use femtovg::Transform2D;

use veter_host::vge::state::{Element, VgeState};
use vge_protocol::command::DrawCmd;

use crate::hints::HintKind;

/// An axis-aligned rectangle in some pixel space. Kept local to this
/// module rather than borrowed from femtovg (whose `Rect` isn't
/// re-exported) so the pick geometry has one definition.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PickRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl PickRect {
    /// A rect large enough to stand in for "no clip". Finite, so it
    /// survives intersection arithmetic without producing NaNs.
    pub const UNBOUNDED: Self = Self {
        x: -1.0e9,
        y: -1.0e9,
        w: 2.0e9,
        h: 2.0e9,
    };

    pub fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    /// Build from a possibly-inverted rect (negative width or height),
    /// normalising it to non-negative extents.
    pub fn normalized(x: f32, y: f32, w: f32, h: f32) -> Self {
        let (x, w) = if w < 0.0 { (x + w, -w) } else { (x, w) };
        let (y, h) = if h < 0.0 { (y + h, -h) } else { (y, h) };
        Self { x, y, w, h }
    }

    pub fn contains(&self, px: f32, py: f32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }

    pub fn is_empty(&self) -> bool {
        self.w <= 0.0 || self.h <= 0.0
    }

    pub fn intersect(&self, other: Self) -> Self {
        let x = self.x.max(other.x);
        let y = self.y.max(other.y);
        let w = (self.x + self.w).min(other.x + other.w) - x;
        let h = (self.y + self.h).min(other.y + other.h) - y;
        Self {
            x,
            y,
            w: w.max(0.0),
            h: h.max(0.0),
        }
    }

    /// The axis-aligned bounding box of this rect once mapped through
    /// `t`. Under rotation this is an over-approximation — the same one
    /// femtovg makes when it intersects a rotated scissor (see
    /// `Canvas::intersect_scissor`), and the same one §9.8 warns about
    /// for nested clips.
    pub fn transformed_bounds(&self, t: &Transform2D) -> Self {
        let corners = [
            t.transform_point(self.x, self.y),
            t.transform_point(self.x + self.w, self.y),
            t.transform_point(self.x, self.y + self.h),
            t.transform_point(self.x + self.w, self.y + self.h),
        ];
        let min_x = corners.iter().fold(f32::INFINITY, |m, c| m.min(c.0));
        let min_y = corners.iter().fold(f32::INFINITY, |m, c| m.min(c.1));
        let max_x = corners.iter().fold(f32::NEG_INFINITY, |m, c| m.max(c.0));
        let max_y = corners.iter().fold(f32::NEG_INFINITY, |m, c| m.max(c.1));
        Self {
            x: min_x,
            y: min_y,
            w: max_x - min_x,
            h: max_y - min_y,
        }
    }
}

/// What kind of drawable an item indexes, plus just enough payload to
/// notice that the underlying command changed between the frame that
/// recorded the item and the pointer event that consults it. The
/// command itself is re-read from live state through
/// [`PickItem::resolve`], so nothing here is a copy of client data.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PickKind {
    /// A `DrawText` run. `byte_len` is the length of the string as
    /// drawn; `scale` is the element's composed on-screen scale
    /// (§9.11), which set the rasterisation size and so has to be fed
    /// back in to reproduce the same shaping when mapping a pointer
    /// position to a character.
    Text {
        byte_len: u32,
        scale: f32,
        /// Index into [`PickList::stops`] of the character boundaries
        /// the draw measured. Interned rather than inlined so a
        /// [`PickItem`] stays `Copy` and fixed-size, the same trade the
        /// portal paths make.
        stops: u32,
    },
    /// A `DrawImage` target rect.
    Image,
}

/// Where a picked drawable lives in host state. Elements are addressed
/// by `creation_seq` rather than by storage key: it is unique within an
/// `ElementSet`, never reused, and — unlike the key — is the same for
/// named and anonymous elements (§6.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PickLocator {
    /// Index into [`PickList::path`]. `0` is always the host scope.
    pub path_id: u16,
    /// Which screen's element set the item was drawn from (§5.4). A
    /// swap invalidates the locator: the two sets number their
    /// elements independently.
    pub on_alt: bool,
    pub creation_seq: u64,
    pub cmd_index: u32,
}

/// One drawable recorded during a render pass.
#[derive(Clone, Copy, Debug)]
pub struct PickItem {
    pub loc: PickLocator,
    pub kind: PickKind,
    /// The drawable's box in the coordinate space the draw call used,
    /// before `to_device` is applied.
    pub local: PickRect,
    /// Local space → device pixels, as read off the canvas at draw
    /// time.
    pub to_device: Transform2D,
    /// Every clip in force at draw time, intersected, in device pixels.
    pub clip: PickRect,
}

impl PickItem {
    /// Map a device-pixel point into this item's local space. `None`
    /// when the point is outside the item's clip, or when `to_device`
    /// is singular (a degenerate transform — the element renders to
    /// nothing, so there is nothing to pick).
    pub fn local_point(&self, px: f32, py: f32) -> Option<(f32, f32)> {
        if !self.clip.contains(px, py) {
            return None;
        }
        let Transform2D([a, b, c, d, ..]) = self.to_device;
        // `Transform2D::inverse` silently yields the identity on a
        // singular matrix, which would hand back a bogus hit.
        if (a * d - c * b).abs() < 1.0e-6 {
            return None;
        }
        Some(self.to_device.inverse().transform_point(px, py))
    }

    /// Look the item's draw command back up in live state. Returns
    /// `None` if the element is gone, the screen swapped, the command
    /// index no longer exists, or the command is no longer the kind
    /// that was recorded — each of which means the pick is stale and
    /// the caller should drop whatever it was anchoring there.
    pub fn resolve<'a>(&self, state: &'a VgeState) -> Option<&'a DrawCmd> {
        if state.on_alt() != self.loc.on_alt {
            return None;
        }
        let el = element_by_seq(state, self.loc.creation_seq)?;
        let cmd = el.commands.get(self.loc.cmd_index as usize)?;
        match (self.kind, cmd) {
            (PickKind::Text { byte_len, .. }, DrawCmd::DrawText { text, .. })
                if text.len() == byte_len as usize =>
            {
                Some(cmd)
            }
            (PickKind::Image, DrawCmd::DrawImage { .. }) => Some(cmd),
            _ => None,
        }
    }

    /// Like [`Self::local_point`] but ignoring the clip. A drag that
    /// wanders outside the clip still has to move the selection head,
    /// the same way a grid drag past the viewport edge keeps
    /// extending.
    pub fn local_point_unclipped(&self, px: f32, py: f32) -> Option<(f32, f32)> {
        let Transform2D([a, b, c, d, ..]) = self.to_device;
        if (a * d - c * b).abs() < 1.0e-6 {
            return None;
        }
        Some(self.to_device.inverse().transform_point(px, py))
    }
}

/// One contiguous covered span of a text selection, inside one
/// `DrawText` command.
///
/// Segments are kept in reading order (top band first, leftmost run
/// first within a band), so copying is a straight walk; each segment's
/// own coordinates let the render walk find the command that carries it
/// the moment it paints, with no second geometry lookup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VgeSelSeg {
    pub creation_seq: u64,
    pub cmd_index: u32,
    /// Byte offsets into the run's text, low end first. A segment with
    /// `start == end` covers no characters and is skipped when joining.
    pub start: usize,
    pub end: usize,
    /// A line break belongs between this segment's text and the one
    /// before it — decided once at coverage time from the frame's
    /// geometry (the two runs do not share a visual line), so copying
    /// never has to re-derive it. Runs that share a line concatenate;
    /// runs on different lines get `\n`.
    pub newline_before: bool,
}

/// A position inside the reading order: the run it lands in, plus a
/// byte offset within that run (`0` is "before the first character",
/// the run's length is "after the last"). Presses and pointers both
/// resolve to these; selection coverage is the span between two.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VgeSelPoint {
    pub creation_seq: u64,
    pub cmd_index: u32,
    pub byte: usize,
}

/// What a VGE selection covers.
#[derive(Clone, Debug)]
pub enum VgeSelKind {
    /// A span of text across one or more `DrawText` runs within one
    /// scope — [`PickList::extend_text_selection`] rebuilds it from the
    /// pointer on every motion, so a drag through a document's wrapped
    /// lines covers them continuously instead of dying at the first run
    /// boundary. `anchor` is where the press landed and never moves;
    /// `segments` is the current coverage in reading order.
    Text {
        anchor: VgeSelPoint,
        segments: Vec<VgeSelSeg>,
        /// True while the button is still down.
        dragging: bool,
    },
    /// A whole `DrawImage`. There is nothing finer to select: the
    /// target rect is one drawable, and cropping it further is the
    /// client's job through `source_rect_px` (§7.5).
    Image { creation_seq: u64, cmd_index: u32 },
}

/// One hint mode span inside a `DrawText` run.
///
/// Hint mode's labels are many and independent, unlike the single
/// [`VgeSelection`], so they travel as a list through the render walk.
/// The command is addressed the same way a selection is; `start`/`end`
/// are byte offsets into the run's text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VgeHintMark {
    /// Portal path from the host root down to the scope the command was
    /// drawn in. Empty = the host scope.
    pub path: Vec<String>,
    pub on_alt: bool,
    pub creation_seq: u64,
    pub cmd_index: u32,
    pub start: usize,
    pub end: usize,
    pub kind: HintKind,
}

impl VgeHintMark {
    /// Does this mark live in the command identified by these
    /// coordinates? The render walk asks this of each painted command,
    /// the same way [`VgeSelection::segment_at`] decides which run carries
    /// the selection highlight.
    pub fn targets(
        &self,
        path: &[String],
        on_alt: bool,
        creation_seq: u64,
        cmd_index: u32,
    ) -> bool {
        self.on_alt == on_alt
            && self.creation_seq == creation_seq
            && self.cmd_index == cmd_index
            && self.path == path
    }
}

/// The user's selection inside VGE content — at most one, of one kind.
///
/// A text selection is a span across runs: the protocol itself defines
/// no reading order between two `DrawText` runs (§14 says elements float
/// free of the grid and of each other), so ordering is *derived from
/// what the frame painted* — visual line bands clustered from device
/// geometry, runs left-to-right within a band. That is enough for the
/// documents clients actually draw (a wrapped paragraph's lines sit one
/// row-band apart) to feel like ordinary text selection; it is still
/// confined to one scope, because there is no order to derive across
/// portal layers or against the grid underneath.
///
/// The commands are addressed the same way a [`PickItem`] is, except the
/// portal path is owned: this outlives the frame that created it, and
/// the interned path ids do not.
#[derive(Clone, Debug)]
pub struct VgeSelection {
    /// Portal path from the host root down to the scope every run in
    /// this selection was drawn in. Empty = the host scope.
    pub path: Vec<String>,
    pub on_alt: bool,
    pub kind: VgeSelKind,
    /// What hint mode recognised the selected text as, when this
    /// selection came from a hint label; `None` for a pointer
    /// selection. It travels with the selection for the same reason
    /// `Selection::hint_kind` does: the command that runs next reads it,
    /// and a side field could outlive the selection it described.
    pub hint_kind: Option<HintKind>,
}

impl VgeSelection {
    /// The covered spans of a text selection, in reading order; empty
    /// for an image selection.
    pub fn segments(&self) -> &[VgeSelSeg] {
        match &self.kind {
            VgeSelKind::Text { segments, .. } => segments,
            VgeSelKind::Image { .. } => &[],
        }
    }

    /// Where the press landed. `None` for an image selection.
    pub fn anchor(&self) -> Option<&VgeSelPoint> {
        match &self.kind {
            VgeSelKind::Text { anchor, .. } => Some(anchor),
            VgeSelKind::Image { .. } => None,
        }
    }

    /// True for a text selection that covers no characters — a drag
    /// that hasn't moved yet. Images are never empty.
    pub fn is_empty(&self) -> bool {
        match &self.kind {
            VgeSelKind::Text { segments, .. } => segments.iter().all(|s| s.start == s.end),
            VgeSelKind::Image { .. } => false,
        }
    }

    /// Validate a text selection against live state. Before the first
    /// pointer motion there are no coverage segments yet, so the anchor
    /// itself is the run whose continued existence must be checked.
    pub fn text_is_live(
        &self,
        mut segment_is_live: impl FnMut(&VgeSelSeg) -> bool,
    ) -> bool {
        match &self.kind {
            VgeSelKind::Text {
                anchor, segments, ..
            } if segments.is_empty() => segment_is_live(&VgeSelSeg {
                creation_seq: anchor.creation_seq,
                cmd_index: anchor.cmd_index,
                start: anchor.byte,
                end: anchor.byte,
                newline_before: false,
            }),
            VgeSelKind::Text { segments, .. } => segments.iter().all(segment_is_live),
            VgeSelKind::Image { .. } => false,
        }
    }

    pub fn is_dragging(&self) -> bool {
        matches!(self.kind, VgeSelKind::Text { dragging: true, .. })
    }

    pub fn is_image(&self) -> bool {
        matches!(self.kind, VgeSelKind::Image { .. })
    }

    /// The segment covering the command identified by these coordinates,
    /// if any. Used by the render walk to decide whether the command it
    /// is about to paint carries the highlight — a drag can cover many
    /// runs, but each command is carried by at most one segment.
    pub fn segment_at(
        &self,
        path: &[String],
        on_alt: bool,
        creation_seq: u64,
        cmd_index: u32,
    ) -> Option<&VgeSelSeg> {
        if !self.on_alt == on_alt || self.path != path {
            return None;
        }
        match &self.kind {
            VgeSelKind::Text { segments, .. } => segments
                .iter()
                .find(|s| s.creation_seq == creation_seq && s.cmd_index == cmd_index),
            VgeSelKind::Image { .. } => None,
        }
    }
}

/// Find an element on the current screen by its creation sequence.
/// Linear, but only ever walked on a pointer event.
pub fn element_by_seq(state: &VgeState, creation_seq: u64) -> Option<&Element> {
    state
        .elements()
        .values()
        .find(|e| e.creation_seq == creation_seq)
}

/// A hit, with the pointer already mapped into the item's local space
/// so callers don't invert the matrix twice.
#[derive(Clone, Copy, Debug)]
pub struct PickHit<'a> {
    pub item: &'a PickItem,
    pub local_x: f32,
    pub local_y: f32,
}

/// The per-frame index. Items are appended in paint order, so the last
/// one containing a point is the visually topmost.
#[derive(Clone)]
pub struct PaintedJump {
    pub path_id: u16,
    pub on_alt: bool,
    pub creation_seq: u64,
    pub event: vge_protocol::jump::JumpActivated,
    pub to_device: Transform2D,
    pub origin: (f32, f32),
    pub cell: (f32, f32),
    pub regions: Vec<PickRect>,
}

#[derive(Default)]
pub struct PickList {
    /// Portal paths, interned so an item stays a fixed-size POD.
    /// Index 0 is the host scope (empty path) and is never removed.
    paths: Vec<Vec<String>>,
    /// Where each interned scope's cell (0, 0) sits in device pixels.
    /// Parallel to `paths`; index 0 is the host grid's own origin.
    /// This is what turns a client's viewport-relative cell coordinate
    /// (§5.1) — all a `QueryHit` can send, since a portal's inner
    /// program has no idea where its portal was placed — into the
    /// device space the items are indexed in.
    path_origins: Vec<(f32, f32)>,
    /// Character boundaries of each painted text run, in the same
    /// order they were pushed. See [`PickKind::Text::stops`].
    text_stops: Vec<Vec<(u32, f32)>>,
    items: Vec<PickItem>,
    pub jumps: Vec<PaintedJump>,
}

impl PickList {
    pub fn new() -> Self {
        Self {
            paths: vec![Vec::new()],
            path_origins: vec![(0.0, 0.0)],
            text_stops: Vec::new(),
            items: Vec::new(),
            jumps: Vec::new(),
        }
    }

    /// Drop last frame's contents, keeping the allocations and the
    /// host scope at index 0.
    pub fn clear(&mut self) {
        self.paths.truncate(1);
        self.path_origins.truncate(1);
        self.text_stops.clear();
        self.items.clear();
        self.jumps.clear();
    }

    /// Record one run's character boundaries, returning the id to put
    /// in its [`PickKind::Text`]. The stops arrive as byte offsets,
    /// which are `usize` in the layout and narrowed here: a text run
    /// is capped at `max_text_bytes` (§11), far below `u32::MAX`.
    pub fn intern_stops(&mut self, stops: &[(usize, f32)]) -> u32 {
        self.text_stops
            .push(stops.iter().map(|(o, x)| (*o as u32, *x)).collect());
        (self.text_stops.len() - 1) as u32
    }

    /// The character boundaries recorded for a text item.
    pub fn stops(&self, id: u32) -> &[(u32, f32)] {
        self.text_stops
            .get(id as usize)
            .map_or(&[], |v| v.as_slice())
    }

    /// Intern a portal path, returning its id. Called once per portal
    /// per frame, so the linear scan is over a handful of entries.
    /// `origin` is where that scope's cell (0, 0) lands in device
    /// pixels.
    pub fn intern_path(&mut self, path: &[String], origin: (f32, f32)) -> u16 {
        if let Some(i) = self.paths.iter().position(|p| p == path) {
            return i as u16;
        }
        // u16 is plenty (max_portals is two orders of magnitude below
        // it); saturate rather than wrap if a pathological tree ever
        // gets there — a shared id costs a mis-scoped pick, not memory
        // unsafety.
        if self.paths.len() >= u16::MAX as usize {
            return 0;
        }
        self.paths.push(path.to_vec());
        self.path_origins.push(origin);
        (self.paths.len() - 1) as u16
    }

    /// The portal path an item was drawn under. Empty = host scope.
    pub fn path(&self, path_id: u16) -> &[String] {
        self.paths
            .get(path_id as usize)
            .map_or(&[], |p| p.as_slice())
    }

    /// Where an interned scope's cell (0, 0) sits in device pixels, if
    /// this frame painted that scope. This is what turns a hint's device
    /// anchor into a cell position in the leaf's own space.
    pub fn path_origin(&self, path: &[String]) -> Option<(f32, f32)> {
        let id = self.paths.iter().position(|p| p == path)?;
        self.path_origins.get(id).copied()
    }

    /// Every item recorded under `path` this frame, in paint order.
    pub fn items_in_path<'a>(
        &'a self,
        path: &'a [String],
    ) -> impl Iterator<Item = &'a PickItem> + 'a {
        self.items
            .iter()
            .filter(move |item| self.path(item.loc.path_id) == path)
    }

    /// The text item for one draw command, if this frame painted it.
    /// Hint labels use this to find a mark's run in the *current*
    /// frame's index, since a hint is scanned from last frame's.
    pub fn find_text(
        &self,
        path: &[String],
        on_alt: bool,
        creation_seq: u64,
        cmd_index: u32,
    ) -> Option<&PickItem> {
        self.items.iter().find(|item| {
            matches!(item.kind, PickKind::Text { .. })
                && item.loc.on_alt == on_alt
                && item.loc.creation_seq == creation_seq
                && item.loc.cmd_index == cmd_index
                && self.path(item.loc.path_id) == path
        })
    }

    pub fn push(&mut self, item: PickItem) {
        if item.local.is_empty() || item.clip.is_empty() {
            return;
        }
        self.items.push(item);
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// The topmost item under a device-pixel point.
    pub fn hit(&self, px: f32, py: f32) -> Option<PickHit<'_>> {
        self.hit_matching(px, py, |_| true)
    }

    /// The insertion byte offset closest to a local-x position inside
    /// a run, from the boundaries the draw itself measured — the same
    /// nearest-boundary rule [`crate::renderer::TextLayout::byte_offset_at`]
    /// uses as its caret (a click on the left half of a glyph lands
    /// before it, on the right half after it), computed from the interned
    /// stops so no second measurement can drift from what was painted.
    pub fn insert_offset(&self, item: &PickItem, rel_x: f32) -> Option<usize> {
        match item.kind {
            PickKind::Text { stops, .. } => {
                let s = self.stops(stops);
                if s.is_empty() {
                    return None;
                }
                let mut best = s[0].0 as usize;
                let mut best_dist = f32::INFINITY;
                for &(off, x) in s {
                    let dist = (x - rel_x).abs();
                    if dist < best_dist {
                        best_dist = dist;
                        best = off as usize;
                    } else if dist > best_dist {
                        // `stops` ascend in x, so the distance is
                        // unimodal; equal distances are not a stop point,
                        // a zero-advance character can repeat an x.
                        break;
                    }
                }
                Some(best)
            }
            PickKind::Image => None,
        }
    }

    /// Rebuild the text coverage of a drag as it moves: from the run and
    /// byte offset the press committed (`anchor_*`) and the current
    /// pointer position in device pixels, return the spans between them
    /// in reading order — or `None` when the anchor run stopped being
    /// painted this frame (the caller keeps the old coverage; live-state
    /// validation eventually retires the selection).
    ///
    /// Ordering is derived from geometry, since the protocol defines no
    /// reading order between runs (§14): text items in this scope are
    /// clustered into visual line bands — two runs share a band when
    /// their device boxes overlap vertically by at least half of the
    /// shorter one's height — bands run top to bottom, runs left to
    /// right within a band. Clients whose rows stack one band-height
    /// apart (vmd does; so do wrapped-paragraph renderers) get exactly
    /// the line-by-line reading order their layout implies; a client
    /// that stacks glyphs arbitrarily gets whatever its geometry says,
    /// which is the honest answer to "what order are these runs in".
    ///
    /// A pointer inside a run lands on its exact insertion offset. One
    /// that isn't — margins, gaps between lines, space past the ends of
    /// the frame — resolves to the nearest edge it can mean: inside a
    /// band, the closest run edge by x (ties fall forward along travel,
    /// so a drag keeps extending instead of snapping back); in a vertical
    /// gap, the end of the band above when moving down or the start of
    /// the band below when moving up, which never truncates a line and
    /// matches what dragging "through" blank space should mean. All of
    /// it is an approximation by construction — the index only knows
    /// what was painted this frame.
    pub fn extend_text_selection(
        &self,
        path: &[String],
        on_alt: bool,
        anchor_seq: u64,
        anchor_cmd: u32,
        anchor_byte: usize,
        px: f32,
        py: f32,
    ) -> Option<Vec<VgeSelSeg>> {
        let walk = self.text_walk(path, on_alt);
        let i_anchor = walk.iter().position(|r| {
            r.item.loc.creation_seq == anchor_seq && r.item.loc.cmd_index == anchor_cmd
        })?;
        let a = &walk[i_anchor];
        // Travel direction decides the ambiguous gap cases: primarily
        // vertical (a drag moves down or up through lines), horizontally
        // only as a fallback.
        let forward =
            py - a.center().1 > 1.0 || ((py - a.center().1).abs() <= 1.0 && px >= a.center().0);
        let head = self.head_slot(&walk, px, py, forward)?;
        Some(cover(&walk, (i_anchor, anchor_byte.min(a.byte_len)), head))
    }

    /// Answer a VGE `QueryHit` (§15) for one scope.
    ///
    /// `scope` is a portal path — empty for the host — and the point
    /// is in that scope's own viewport-relative cells, which is the
    /// only coordinate system the querying client has. The scope's
    /// device origin was recorded when its path was interned, so this
    /// is where the two meet.
    ///
    /// The answer describes the frame the renderer last painted. A
    /// client that moved something and queries before the next frame
    /// gets the old geometry; the spec says so, and the alternative —
    /// re-resolving the whole layout on demand — is the parallel
    /// geometry walk this index exists to avoid.
    pub fn query(
        &self,
        scope: &[&str],
        x_cells: f32,
        y_cells: f32,
        cell_w: f32,
        cell_h: f32,
    ) -> Option<veter_host::vge::state::RawHit> {
        let path_id = self
            .paths
            .iter()
            .position(|p| p.len() == scope.len() && p.iter().zip(scope).all(|(a, b)| a == b))?
            as u16;
        let (ox, oy) = *self.path_origins.get(path_id as usize)?;
        let hit = self.hit_matching(ox + x_cells * cell_w, oy + y_cells * cell_h, |i| {
            i.loc.path_id == path_id
        })?;
        Some(veter_host::vge::state::RawHit {
            creation_seq: hit.item.loc.creation_seq,
            command_index: hit.item.loc.cmd_index,
            local_x: hit.local_x,
            local_y: hit.local_y,
            text: match hit.item.kind {
                PickKind::Text { stops, .. } => Some(char_range(
                    self.stops(stops),
                    hit.local_x - hit.item.local.x,
                )),
                PickKind::Image => None,
            },
        })
    }

    /// The topmost item under a device-pixel point that also satisfies
    /// `want` — used to ask for "the topmost *image* here" without
    /// letting a text run painted over it shadow the answer.
    pub fn hit_matching(
        &self,
        px: f32,
        py: f32,
        want: impl Fn(&PickItem) -> bool,
    ) -> Option<PickHit<'_>> {
        for item in self.items.iter().rev() {
            if !want(item) {
                continue;
            }
            let Some((lx, ly)) = item.local_point(px, py) else {
                continue;
            };
            if item.local.contains(lx, ly) {
                return Some(PickHit {
                    item,
                    local_x: lx,
                    local_y: ly,
                });
            }
        }
        None
    }
}

impl PickList {
    /// This frame's painted text runs inside one scope, in reading
    /// order (see [`Self::extend_text_selection`]), with the device box
    /// and line-band index each run occupies.
    fn text_walk<'a>(&'a self, path: &[String], on_alt: bool) -> Vec<WalkRun<'a>> {
        let mut runs: Vec<WalkRun> = vec![];
        for (paint_index, item) in self.items.iter().enumerate() {
            if item.loc.on_alt != on_alt || self.path(item.loc.path_id) != path {
                continue;
            }
            let PickKind::Text { byte_len, .. } = item.kind else {
                continue;
            };
            let rect = item.local.transformed_bounds(&item.to_device);
            if rect.is_empty() {
                continue;
            }
            runs.push(WalkRun {
                item,
                byte_len: byte_len as usize,
                rect,
                band: 0,
                paint_index: paint_index as u32,
            });
        }
        if runs.is_empty() {
            return runs;
        }

        // Cluster into bands. Sorting by top edge and comparing each run
        // with the last member of its band merges runs that share a
        // visual line — aligned baselines overlap completely, adjacent
        // rows do not — while chaining tolerant enough for a tall glyph
        // box to span several short ones beside it.
        let mut y_order: Vec<usize> = (0..runs.len()).collect();
        y_order.sort_by(|&a, &b| {
            runs[a]
                .rect
                .y
                .partial_cmp(&runs[b].rect.y)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let mut groups: Vec<(
            f32,   /*band top*/
            usize, /*last member*/
            Vec<usize>,
        )> = vec![];
        for &i in &y_order {
            if let Some((_, last_i, members)) = groups.last_mut() {
                let a = runs[i].rect;
                let b = runs[*last_i].rect;
                let overlap = ((a.y + a.h).min(b.y + b.h) - a.y.max(b.y)).max(0.0);
                let min_h = a.h.min(b.h);
                if overlap >= 0.5 * min_h {
                    members.push(i);
                    continue;
                }
            }
            groups.push((runs[i].rect.y, i, vec![i]));
        }

        // Bands run top to bottom; runs within a band left to right.
        let mut order_by_top: Vec<usize> = (0..groups.len()).collect();
        order_by_top.sort_by(|&a, &b| {
            groups[a]
                .0
                .partial_cmp(&groups[b].0)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        let mut walk: Vec<WalkRun> = vec![];
        for (band, &gi) in order_by_top.iter().enumerate() {
            let members = std::mem::take(&mut groups[gi].2);
            let mut members = members;
            members.sort_by(|&a, &b| {
                runs[a]
                    .rect
                    .x
                    .partial_cmp(&runs[b].rect.x)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            for i in members {
                let mut r = runs[i];
                r.band = band;
                walk.push(r);
            }
        }
        walk
    }
}

impl PickList {
    /// Where the pointer lands as a reading-order slot: inside a run,
    /// its exact insertion offset; otherwise the nearest edge it can
    /// mean — see [`Self::extend_text_selection`] for the full rule set.
    fn head_slot(
        &self,
        walk: &[WalkRun],
        px: f32,
        py: f32,
        forward: bool,
    ) -> Option<(usize, usize)> {
        // Inside a run first: an overlapping box resolves to the one
        // drawn on top, the way a visual pick would.
        let mut best: Option<(usize, usize, u32)> = None;
        for (wi, r) in walk.iter().enumerate() {
            let Some((lx, ly)) = r.item.local_point_unclipped(px, py) else {
                continue;
            };
            if !r.item.local.contains(lx, ly) {
                continue;
            }
            let Some(off) = self.insert_offset(r.item, lx - r.item.local.x) else {
                continue;
            };
            match best {
                Some((_, _, pi)) if pi >= r.paint_index => {}
                _ => best = Some((wi, off, r.paint_index)),
            }
        }
        if let Some((wi, off, _)) = best {
            return Some((wi, off));
        }

        // Vertical extent of each band (contiguous runs in walk order).
        let mut spans: Vec<(usize, f32, f32, usize, usize)> = vec![];
        for (wi, r) in walk.iter().enumerate() {
            if let Some((b, y0, y1, _, last)) = spans.last_mut() {
                if *b == r.band {
                    *y0 = (*y0).min(r.rect.y);
                    *y1 = (*y1).max(r.rect.y + r.rect.h);
                    *last = wi;
                    continue;
                }
            }
            spans.push((r.band, r.rect.y, r.rect.y + r.rect.h, wi, wi));
        }

        // A band the pointer is vertically inside: resolve horizontally,
        // to the closest run edge (ties fall forward along travel, so a
        // drag keeps extending instead of snapping back).
        if spans.iter().any(|s| py >= s.1 && py < s.2) {
            let band = spans
                .iter()
                .filter(|s| py >= s.1 && py < s.2)
                .min_by_key(|s| ((s.1 + s.2) / 2.0 - py).abs().to_bits())
                .map(|s| s.0)?;
            let mut best_edge: Option<(f32, usize, usize)> = None;
            for (wi, r) in walk.iter().enumerate() {
                if r.band != band {
                    continue;
                }
                for (x, byte) in [(r.rect.x, 0usize), (r.rect.x + r.rect.w, r.byte_len)] {
                    let d = (px - x).abs();
                    match best_edge {
                        Some((bd, bwi, bbyte)) => {
                            if d < bd - 1e-4
                                || ((d <= bd + 1e-4)
                                    && forward
                                    && (wi > bwi || (wi == bwi && byte > bbyte)))
                            {
                                best_edge = Some((d, wi, byte));
                            }
                        }
                        None => best_edge = Some((d, wi, byte)),
                    }
                }
            }
            return best_edge.map(|(_, wi, byte)| (wi, byte));
        }

        // Past everything: above the frame starts before the first run;
        // below it ends after the last.
        let Some(first) = spans.first() else {
            return None;
        };
        if py < first.1 {
            return Some((first.3, 0));
        }
        let Some(last) = spans.last() else {
            return None;
        };
        if py >= last.2 {
            return Some((last.4, walk[last.4].byte_len));
        }

        // A vertical gap between bands: moving down takes the end of the
        // band above (everything passed is covered), moving up the start
        // of the band below. Both are run boundaries, so neither can
        // truncate a line however the drag arrived here.
        let mut upper: Option<&(usize, f32, f32, usize, usize)> = None;
        let mut lower: Option<&(usize, f32, f32, usize, usize)> = None;
        for s in &spans {
            if s.2 <= py && upper.map_or(true, |u| s.2 > u.2) {
                upper = Some(s);
            }
            if s.1 >= py && lower.map_or(true, |l| s.1 < l.1) {
                lower = Some(s);
            }
        }
        if forward {
            let up = upper?;
            Some((up.4, walk[up.4].byte_len))
        } else {
            let lo = lower?;
            Some((lo.3, 0))
        }
    }
}

/// The spans between two reading-order slots — the anchor's and the
/// pointer's — assembled in reading order. Coverage is direction-
/// agnostic: what matters is only where the two land, so a drag started
/// low and pulled up produces exactly the same span as one started high
/// and pushed down, with each endpoint cut at its own slot's byte.
fn cover(walk: &[WalkRun], anchor: (usize, usize), head: (usize, usize)) -> Vec<VgeSelSeg> {
    let (lo, hi) = if anchor.0 <= head.0 {
        (anchor, head)
    } else {
        (head, anchor)
    };
    let mut segs = Vec::with_capacity(hi.0 - lo.0 + 1);
    for k in lo.0..=hi.0 {
        let r = &walk[k];
        let start = if k == lo.0 { lo.1.min(r.byte_len) } else { 0 };
        let end = if k == hi.0 {
            hi.1.min(r.byte_len)
        } else {
            r.byte_len
        };
        segs.push(VgeSelSeg {
            creation_seq: r.item.loc.creation_seq,
            cmd_index: r.item.loc.cmd_index,
            start: start.min(end),
            end: start.max(end),
            newline_before: k > lo.0 && walk[k - 1].band != r.band,
        });
    }
    segs
}

/// One painted text run as the reading-order walk sees it.
#[derive(Clone, Copy)]
struct WalkRun<'a> {
    item: &'a PickItem,
    byte_len: usize,
    /// Its box in device pixels.
    rect: PickRect,
    /// Index of the line band it was clustered into; bands are top-down.
    band: usize,
    /// Position in paint order, so an overlapping box resolves to the
    /// run actually on top the way a visual pick would.
    paint_index: u32,
}

impl<'a> WalkRun<'a> {
    fn center(&self) -> (f32, f32) {
        (
            self.rect.x + self.rect.w / 2.0,
            self.rect.y + self.rect.h / 2.0,
        )
    }
}

/// The x offset (from the run's `start_x`) of a byte offset, from the
/// boundaries a draw measured.
///
/// `stops` ascend in both byte and x and are terminated by a
/// `(text.len(), total_width)` sentinel, so a byte that is not itself a
/// boundary maps to the next one — the same clamping
/// [`crate::renderer::TextLayout::x_of_byte`] does.
pub fn stop_x_for_byte(stops: &[(u32, f32)], byte: usize) -> Option<f32> {
    let byte = u32::try_from(byte).ok()?;
    stops.iter().find(|(off, _)| *off >= byte).map(|(_, x)| *x)
}

/// The byte range of the character `rel` device pixels into a run,
/// from the boundaries the draw measured. A point past the last
/// character — which the clip and the item's box make rare but not
/// impossible at the exact right edge — reports that boundary with a
/// zero length, the same "caret, no character" the run's end means.
fn char_range(stops: &[(u32, f32)], rel: f32) -> (u32, u32) {
    if let Some(w) = stops.windows(2).find(|w| rel >= w[0].1 && rel < w[1].1) {
        return (w[0].0, w[1].0 - w[0].0);
    }
    let last = stops.last().map_or(0, |(o, _)| *o);
    if rel < stops.first().map_or(0.0, |(_, x)| *x) {
        (stops.first().map_or(0, |(o, _)| *o), 0)
    } else {
        (last, 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(local: PickRect, t: Transform2D, clip: PickRect, seq: u64) -> PickItem {
        PickItem {
            loc: PickLocator {
                path_id: 0,
                on_alt: false,
                creation_seq: seq,
                cmd_index: 0,
            },
            kind: PickKind::Image,
            local,
            to_device: t,
            clip,
        }
    }

    #[test]
    fn topmost_wins() {
        let mut list = PickList::new();
        let r = PickRect::new(0.0, 0.0, 10.0, 10.0);
        list.push(item(r, Transform2D::identity(), PickRect::UNBOUNDED, 1));
        list.push(item(r, Transform2D::identity(), PickRect::UNBOUNDED, 2));
        // Later push == painted later == on top.
        assert_eq!(list.hit(5.0, 5.0).unwrap().item.loc.creation_seq, 2);
        assert!(list.hit(11.0, 5.0).is_none());
    }

    #[test]
    fn translation_is_applied() {
        let mut list = PickList::new();
        list.push(item(
            PickRect::new(0.0, 0.0, 10.0, 10.0),
            Transform2D::translation(100.0, 50.0),
            PickRect::UNBOUNDED,
            1,
        ));
        assert!(list.hit(5.0, 5.0).is_none());
        let hit = list.hit(105.0, 55.0).unwrap();
        assert!((hit.local_x - 5.0).abs() < 1e-4);
        assert!((hit.local_y - 5.0).abs() < 1e-4);
    }

    #[test]
    fn clip_rejects_outside() {
        let mut list = PickList::new();
        list.push(item(
            PickRect::new(0.0, 0.0, 100.0, 100.0),
            Transform2D::identity(),
            PickRect::new(0.0, 0.0, 20.0, 20.0),
            1,
        ));
        assert!(list.hit(10.0, 10.0).is_some());
        // Inside the drawable but scissored away.
        assert!(list.hit(50.0, 50.0).is_none());
    }

    #[test]
    fn rotation_maps_back_to_local() {
        let mut list = PickList::new();
        // Rotate 90° CCW about the origin: local (2, 0) → device (0, 2).
        let t = Transform2D::rotation(std::f32::consts::FRAC_PI_2);
        list.push(item(
            PickRect::new(0.0, 0.0, 10.0, 4.0),
            t,
            PickRect::UNBOUNDED,
            1,
        ));
        let hit = list.hit(-1.0, 2.0).expect("inside the rotated box");
        assert!((hit.local_x - 2.0).abs() < 1e-3, "lx = {}", hit.local_x);
        assert!((hit.local_y - 1.0).abs() < 1e-3, "ly = {}", hit.local_y);
        // A point that would be inside the *unrotated* box is now outside.
        assert!(list.hit(2.0, 1.0).is_none());
    }

    #[test]
    fn singular_transform_is_unpickable() {
        let mut list = PickList::new();
        list.push(item(
            PickRect::new(0.0, 0.0, 10.0, 10.0),
            Transform2D::scaling(0.0, 1.0),
            PickRect::UNBOUNDED,
            1,
        ));
        assert!(list.hit(0.0, 5.0).is_none());
    }

    #[test]
    fn empty_geometry_is_not_indexed() {
        let mut list = PickList::new();
        list.push(item(
            PickRect::new(0.0, 0.0, 0.0, 10.0),
            Transform2D::identity(),
            PickRect::UNBOUNDED,
            1,
        ));
        list.push(item(
            PickRect::new(0.0, 0.0, 10.0, 10.0),
            Transform2D::identity(),
            PickRect::new(5.0, 5.0, 0.0, 0.0),
            2,
        ));
        assert!(list.is_empty());
    }

    #[test]
    fn hit_matching_skips_unwanted_kinds() {
        let mut list = PickList::new();
        let r = PickRect::new(0.0, 0.0, 10.0, 10.0);
        list.push(item(r, Transform2D::identity(), PickRect::UNBOUNDED, 1));
        let mut text = item(r, Transform2D::identity(), PickRect::UNBOUNDED, 2);
        text.kind = PickKind::Text {
            byte_len: 4,
            scale: 1.0,
            stops: list.intern_stops(&[(0, 0.0), (4, 10.0)]),
        };
        list.push(text);
        assert_eq!(list.hit(5.0, 5.0).unwrap().item.loc.creation_seq, 2);
        let img = list
            .hit_matching(5.0, 5.0, |i| matches!(i.kind, PickKind::Image))
            .unwrap();
        assert_eq!(img.item.loc.creation_seq, 1);
    }

    /// §15 — a query arrives in the querying scope's own cells and
    /// has to land in the right item. The host grid starts at the
    /// canvas origin; a portal's cells start wherever its path was
    /// interned, which is the only thing that makes an inner
    /// program's coordinates meaningful.
    #[test]
    fn query_resolves_cells_within_the_asking_scope() {
        let (cw, ch) = (10.0, 20.0);
        let mut list = PickList::new();
        let pane = list.intern_path(&["p".to_string()], (100.0, 40.0));

        // Host item covering cells (2,1)..(6,2).
        list.push(item(
            PickRect::new(20.0, 20.0, 40.0, 20.0),
            Transform2D::identity(),
            PickRect::UNBOUNDED,
            1,
        ));
        // Pane item covering the pane's own cells (0,0)..(4,1).
        let mut inner = item(
            PickRect::new(100.0, 40.0, 40.0, 20.0),
            Transform2D::identity(),
            PickRect::UNBOUNDED,
            2,
        );
        inner.loc.path_id = pane;
        list.push(inner);

        let host = list.query(&[], 2.5, 1.5, cw, ch).expect("host hit");
        assert_eq!(host.creation_seq, 1);
        // The pane's cell (0.5, 0.5) is nowhere near the host's, and
        // each scope only ever answers with its own items.
        let in_pane = list.query(&["p"], 0.5, 0.5, cw, ch).expect("pane hit");
        assert_eq!(in_pane.creation_seq, 2);
        assert!(list.query(&[], 0.5, 0.5, cw, ch).is_none());
        assert!(list.query(&["p"], 2.5, 1.5, cw, ch).is_none());
        // An unknown scope is not a scope with no items — it is a
        // question about a portal that was not painted.
        assert!(list.query(&["gone"], 0.5, 0.5, cw, ch).is_none());
    }

    /// The character under the point comes from the boundaries the
    /// draw measured, so it is the one that was painted there.
    #[test]
    fn query_reports_the_character_under_the_point() {
        let mut list = PickList::new();
        let mut text = item(
            PickRect::new(20.0, 0.0, 20.0, 20.0),
            Transform2D::identity(),
            PickRect::UNBOUNDED,
            1,
        );
        // "ab" then a 4-byte char: boundaries at 0, 3 and 7 bytes.
        text.kind = PickKind::Text {
            byte_len: 7,
            scale: 1.0,
            stops: list.intern_stops(&[(0, 0.0), (3, 10.0), (7, 20.0)]),
        };
        list.push(text);

        // 5px into the run: the first character, 3 bytes long.
        let a = list.query(&[], 2.5, 0.5, 10.0, 20.0).expect("hit");
        assert_eq!(a.text, Some((0, 3)));
        // 15px in: the second, 4 bytes long.
        let b = list.query(&[], 3.5, 0.5, 10.0, 20.0).expect("hit");
        assert_eq!(b.text, Some((3, 4)));
    }

    fn hint_mark(seq: u64, start: usize, end: usize) -> VgeHintMark {
        VgeHintMark {
            path: vec!["pane1".to_string()],
            on_alt: false,
            creation_seq: seq,
            cmd_index: 0,
            start,
            end,
            kind: HintKind::Url,
        }
    }

    #[test]
    fn hint_marks_target_one_command_in_one_scope() {
        let mark = hint_mark(4, 2, 7);
        let pane = ["pane1".to_string()];
        assert!(mark.targets(&pane, false, 4, 0));
        // Wrong screen, element, command index or scope: no match.
        assert!(!mark.targets(&pane, true, 4, 0));
        assert!(!mark.targets(&pane, false, 5, 0));
        assert!(!mark.targets(&pane, false, 4, 1));
        assert!(!mark.targets(&[], false, 4, 0));
        assert!(!mark.targets(&["pane2".to_string()], false, 4, 0));
    }

    #[test]
    fn text_items_can_be_found_by_path_and_command() {
        let mut list = PickList::new();
        let r = PickRect::new(0.0, 0.0, 10.0, 10.0);
        let pane = list.intern_path(&["pane1".to_string()], (100.0, 20.0));
        let mut host_text = item(r, Transform2D::identity(), PickRect::UNBOUNDED, 4);
        host_text.kind = PickKind::Text {
            byte_len: 3,
            scale: 1.0,
            stops: list.intern_stops(&[(0, 0.0), (3, 10.0)]),
        };
        let mut pane_text = host_text;
        pane_text.loc.path_id = pane;
        list.push(host_text);
        list.push(pane_text);

        assert_eq!(list.items_in_path(&[]).count(), 1);
        assert_eq!(list.items_in_path(&["pane1".to_string()]).count(), 1);
        assert_eq!(
            list.path_origin(&["pane1".to_string()]),
            Some((100.0, 20.0))
        );
        assert!(
            list.find_text(&["pane1".to_string()], false, 4, 0)
                .is_some()
        );
        assert!(list.find_text(&[], false, 4, 0).is_some());
        // A scope or screen the run was not painted under is a miss.
        assert!(
            list.find_text(&["pane2".to_string()], false, 4, 0)
                .is_none()
        );
        assert!(list.find_text(&[], true, 4, 0).is_none());
    }

    /// Stops ascend in byte and x; a byte inside a character maps to the
    /// boundary after it, and anything past the sentinel clamps to None
    /// rather than pointing off the run.
    #[test]
    fn stop_x_maps_bytes_to_the_measured_boundaries() {
        let stops = [(0u32, 0.0f32), (3, 10.0), (7, 20.0)];
        assert_eq!(stop_x_for_byte(&stops, 0), Some(0.0));
        assert_eq!(stop_x_for_byte(&stops, 2), Some(10.0));
        assert_eq!(stop_x_for_byte(&stops, 3), Some(10.0));
        assert_eq!(stop_x_for_byte(&stops, 7), Some(20.0));
        assert_eq!(stop_x_for_byte(&stops, 99), None);
        assert_eq!(stop_x_for_byte(&[], 0), None);
    }

    #[test]
    fn paths_intern_and_reuse() {
        let mut list = PickList::new();
        assert_eq!(list.path(0), &[] as &[String]);
        let a = list.intern_path(&["pane1".to_string()], (10.0, 20.0));
        let b = list.intern_path(&["pane1".to_string(), "inner".to_string()], (30.0, 40.0));
        assert_eq!(list.intern_path(&["pane1".to_string()], (0.0, 0.0)), a);
        assert_ne!(a, b);
        assert_eq!(list.path(b), &["pane1".to_string(), "inner".to_string()]);
        list.clear();
        assert_eq!(list.path(0), &[] as &[String]);
        // Interning restarts after a clear.
        assert_eq!(list.intern_path(&["other".to_string()], (0.0, 0.0)), 1);
    }

    fn selection(path: &[&str], seq: u64, anchor: usize, head: usize) -> VgeSelection {
        let (start, end) = (anchor.min(head), anchor.max(head));
        VgeSelection {
            path: path.iter().map(|s| s.to_string()).collect(),
            on_alt: false,
            kind: VgeSelKind::Text {
                anchor: VgeSelPoint {
                    creation_seq: seq,
                    cmd_index: 0,
                    byte: start,
                },
                segments: vec![VgeSelSeg {
                    creation_seq: seq,
                    cmd_index: 0,
                    start,
                    end,
                    newline_before: false,
                }],
                dragging: false,
            },
            hint_kind: None,
        }
    }

    fn image_selection(path: &[&str], seq: u64) -> VgeSelection {
        VgeSelection {
            path: path.iter().map(|s| s.to_string()).collect(),
            on_alt: false,
            kind: VgeSelKind::Image {
                creation_seq: seq,
                cmd_index: 0,
            },
            hint_kind: None,
        }
    }

    /// A painted text run at `(x, y)`, `w` wide and `h` tall covering
    /// `len` bytes, with boundaries only at its two ends — enough to
    /// drive the reading-order walk without real shaping.
    fn paint_text(
        list: &mut PickList,
        seq: u64,
        cmd: u32,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        len: usize,
    ) {
        let mut it = item(
            PickRect::new(x, y, w, h),
            Transform2D::identity(),
            PickRect::UNBOUNDED,
            seq,
        );
        it.loc.cmd_index = cmd;
        it.kind = PickKind::Text {
            byte_len: len as u32,
            scale: 1.0,
            // Run-local offsets, like the layout that produced them:
            // `stops` are measured from `extent.start_x`, which is what
            // `local.x` carries.
            stops: list.intern_stops(&[(0, 0.0), (len, w)]),
        };
        list.push(it);
    }

    #[test]
    fn selection_covers_and_is_empty_by_its_segments() {
        let sel = selection(&[], 1, 2, 7);
        assert_eq!(
            sel.segments(),
            &[VgeSelSeg {
                creation_seq: 1,
                cmd_index: 0,
                start: 2,
                end: 7,
                newline_before: false
            }]
        );
        // A zero-width selection at one byte is empty whatever order the
        // drag came in.
        assert!(selection(&[], 1, 3, 3).is_empty());
        assert!(!sel.is_empty());
        // An image selection has no spans and is never empty.
        let img = image_selection(&[], 1);
        assert!(img.segments().is_empty());
        assert!(img.anchor().is_none());
        assert!(!img.is_empty());
        assert!(img.is_image());
    }

    #[test]
    fn an_unmoved_text_selection_is_empty_and_validates_its_anchor() {
        let mut sel = selection(&[], 9, 2, 2);
        let VgeSelKind::Text { segments, .. } = &mut sel.kind else {
            unreachable!();
        };
        segments.clear();
        assert!(sel.is_empty());

        let mut calls = 0;
        assert!(!sel.text_is_live(|seg| {
            calls += 1;
            assert_eq!(seg.creation_seq, 9);
            assert_eq!(seg.cmd_index, 0);
            assert_eq!((seg.start, seg.end), (2, 2));
            false
        }));
        assert_eq!(calls, 1, "the empty coverage falls back to its anchor");
        assert!(sel.text_is_live(|_| true));
    }

    #[test]
    fn segment_at_matches_one_command_in_one_scope() {
        let sel = selection(&["pane1"], 4, 0, 3);
        let pane = ["pane1".to_string()];
        assert!(sel.segment_at(&pane, false, 4, 0).is_some());
        // Wrong screen, element, command index or scope: no match.
        assert!(sel.segment_at(&pane, true, 4, 0).is_none());
        assert!(sel.segment_at(&pane, false, 5, 0).is_none());
        assert!(sel.segment_at(&pane, false, 4, 1).is_none());
        assert!(sel.segment_at(&[], false, 4, 0).is_none());
        assert!(
            sel.segment_at(&["pane2".to_string()], false, 4, 0)
                .is_none()
        );
    }

    #[test]
    fn coverage_within_one_run_is_a_partial_slice() {
        let mut list = PickList::new();
        paint_text(&mut list, 1, 0, 0.0, 0.0, 40.0, 20.0, 5);

        // Anchor at byte 1; pointer inside the same run past its centre
        // (nearest boundary is the end) — one span between them.
        let segs = list
            .extend_text_selection(&[], false, 1, 0, 1, 30.0, 10.0)
            .expect("the anchor run is painted");
        assert_eq!(segs.len(), 1);
        assert_eq!((segs[0].start, segs[0].end), (1, 5));
        assert!(!segs[0].newline_before);
    }

    #[test]
    fn coverage_spans_runs_of_the_same_line_without_newlines() {
        let mut list = PickList::new();
        paint_text(&mut list, 1, 0, 0.0, 0.0, 40.0, 20.0, 5);
        paint_text(&mut list, 2, 1, 50.0, 0.0, 30.0, 20.0, 3);

        // Drag from byte 2 of the first run into the second: both runs
        // share a visual line, so no newline; the middle span is whole
        // and the far end stops at the pointer's insertion offset.
        let segs = list
            .extend_text_selection(&[], false, 1, 0, 2, 75.0, 10.0)
            .expect("the anchor run is painted");
        assert_eq!(segs.len(), 2);
        assert_eq!((segs[0].start, segs[0].end), (2, 5));
        assert_eq!((segs[1].start, segs[1].end), (0, 3));
        assert!(!segs[1].newline_before);
    }

    #[test]
    fn coverage_crosses_bands_and_marks_newlines() {
        let mut list = PickList::new();
        paint_text(&mut list, 1, 0, 0.0, 0.0, 40.0, 20.0, 5);
        paint_text(&mut list, 2, 0, 0.0, 60.0, 40.0, 20.0, 5);

        // The first run is band 0; the pointer two lines down lands
        // inside the second — one segment per run, a newline where the
        // bands change.
        let segs = list
            .extend_text_selection(&[], false, 1, 0, 2, 30.0, 70.0)
            .expect("the anchor run is painted");
        assert_eq!(segs.len(), 2);
        assert!(!segs[0].newline_before);
        assert!(segs[1].newline_before);
    }

    #[test]
    fn coverage_clamps_past_the_edges_of_the_frame() {
        let mut list = PickList::new();
        paint_text(&mut list, 1, 0, 0.0, 20.0, 40.0, 20.0, 5);

        // The pointer above everything selects from the first character;
        // below everything it stops after the last.
        let above = list
            .extend_text_selection(&[], false, 1, 0, 2, 10.0, -10.0)
            .expect("the anchor run is painted");
        assert_eq!(above.len(), 1);
        assert_eq!((above[0].start, above[0].end), (0, 2));

        let below = list
            .extend_text_selection(&[], false, 1, 0, 2, 10.0, 999.0)
            .expect("the anchor run is painted");
        assert_eq!(below.len(), 1);
        assert_eq!((below[0].start, below[0].end), (2, 5));
    }

    #[test]
    fn coverage_needs_the_anchor_run_to_be_painted() {
        let mut list = PickList::new();
        paint_text(&mut list, 1, 0, 0.0, 0.0, 40.0, 20.0, 5);
        // An element that no longer exists is not a frame to extend in.
        assert!(
            list.extend_text_selection(&[], false, 9, 0, 2, 10.0, 10.0)
                .is_none()
        );
    }

    #[test]
    fn insert_offset_mirrors_the_nearest_boundary_rule() {
        let mut list = PickList::new();
        paint_text(&mut list, 1, 0, 0.0, 0.0, 40.0, 20.0, 5);
        let hit = list.hit(1.0, 1.0).expect("the run");
        // Boundaries only at the run's two ends: everything left of
        // centre is byte 0, right of it byte 5.
        assert_eq!(list.insert_offset(hit.item, -5.0), Some(0));
        assert_eq!(list.insert_offset(hit.item, 21.0), Some(5));
        // An image has no insertion point.
        list.push(item(
            PickRect::new(0.0, 40.0, 10.0, 10.0),
            Transform2D::identity(),
            PickRect::UNBOUNDED,
            2,
        ));
        let img = list.hit(5.0, 45.0).expect("the image");
        assert_eq!(list.insert_offset(img.item, 3.0), None);
    }

    #[test]
    fn unclipped_mapping_survives_a_drag_off_the_run() {
        let it = item(
            PickRect::new(0.0, 0.0, 10.0, 10.0),
            Transform2D::translation(100.0, 50.0),
            PickRect::new(100.0, 50.0, 10.0, 10.0),
            1,
        );
        // Pointer dragged past the clip: clipped mapping refuses, the
        // unclipped one still reports where the head should go.
        assert!(it.local_point(200.0, 55.0).is_none());
        let (lx, _) = it.local_point_unclipped(200.0, 55.0).unwrap();
        assert!((lx - 100.0).abs() < 1e-4, "lx = {lx}");
    }

    #[test]
    fn transformed_bounds_covers_rotation() {
        let r = PickRect::new(0.0, 0.0, 10.0, 2.0);
        let t = Transform2D::rotation(std::f32::consts::FRAC_PI_2);
        let b = r.transformed_bounds(&t);
        assert!((b.w - 2.0).abs() < 1e-3, "w = {}", b.w);
        assert!((b.h - 10.0).abs() < 1e-3, "h = {}", b.h);
    }
}
