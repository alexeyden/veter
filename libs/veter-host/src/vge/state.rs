// VGE engine state: element table, scrollback line tracking, command
// dispatch, and PTY byte plumbing.

use std::cell::Cell;
use std::collections::HashMap;

use rgb::RGBA8;
use vge_protocol::apc::{ApcStream, Segment};
use vge_protocol::codec::{Point, Reader, Transform};
use vge_protocol::command::{
    self, Command, ConcreteStyle, CreateElementBody, DrawCmd, Retention, UpdateCommandBody,
    UpdateCommandsBody, UpdateImageBody, UpdateTextBody, UpdateTextRange, UploadImageBody,
    OriginAnchor,
};
use vge_protocol::codec::Point as ProtoPoint;
use vge_protocol::envelope::{
    append_frame, err_body, wrap_t2c_envelope as wrap_envelope, ChunkAckBody, Hit, HitBody,
    HitKind, ProbeBody,
};
use vge_protocol::frame::*;


#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub max_elements: u32,
    pub max_commands_per_element: u32,
    pub max_text_bytes: u32,
    pub max_image_bytes: u32,
    pub max_images: u32,
    pub supported_image_encodings: u8,
    pub max_nesting_depth: u8,
}

impl Default for Limits {
    fn default() -> Self {
        // Recommended budget (spec §10).
        Self {
            max_elements: 4096,
            max_commands_per_element: 4096,
            max_text_bytes: 1_048_576,
            // 256 MiB: enough for a full-resolution raw upload of a big
            // photo (e.g. 8000×8000 RGBA ≈ 244 MB) so an image viewer
            // needn't re-encode to WebP just to fit. Clients still fall
            // back to WebP past this.
            max_image_bytes: 256 * 1024 * 1024,
            max_images: 1024,
            supported_image_encodings: 0b11, // bit0 Raw, bit1 WebP
            max_nesting_depth: 16,
        }
    }
}

/// A hit as the renderer resolves it, before the engine turns the
/// element's creation sequence back into the id its client knows.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RawHit {
    pub creation_seq: u64,
    pub command_index: u32,
    /// The point in the drawable's own coordinate space (§9.3).
    pub local_x: f32,
    pub local_y: f32,
    /// `Some((byte_offset, byte_len))` when the drawable is a text run
    /// and the point is over one of its characters.
    pub text: Option<(u32, u32)>,
}

/// Resolves a point to whatever the renderer last painted there.
///
/// The engine knows which elements exist but not where they landed:
/// that is the product of scrollback anchoring (§5.2), the element's
/// transform (§9.11), the ancestor chain of clip rects (§9.2) and —
/// inside a portal — the portal's own origin, all settled by the
/// render pass and by nothing else (`veter::vge::pick`). Re-deriving
/// them here would be the second geometry walk that design exists to
/// avoid, and for text it would additionally have to re-shape the run.
/// So `QueryHit` (§15) asks the renderer.
///
/// `scope` names the portal path *below* this tester, innermost last.
/// An engine always calls with `&[]`; each PRT recursion level wraps
/// the tester it was given, so the path assembles itself on the way
/// back out and no engine has to know where it sits in the tree.
///
/// A host that is not the one painting — `vsd`, whose renderer is a
/// separate process — supplies none, and `QueryHit` answers
/// `err_no_hit_testing` rather than a misleading miss.
pub trait HitTester {
    fn hit_test(&self, scope: &[&str], x_cells: f32, y_cells: f32) -> Option<RawHit>;
}

/// One level of portal nesting, wrapped around the tester the level
/// above supplied. It prefixes its portal's id, so an engine deeper in
/// the tree keeps calling with `&[]` and the full path assembles
/// itself on the way back out — no engine stores where it sits, and
/// nothing has to be fixed up when a snapshot restores a subtree.
pub struct ScopedHitTester<'a> {
    parent: &'a dyn HitTester,
    id: &'a str,
}

impl<'a> ScopedHitTester<'a> {
    pub fn new(parent: &'a dyn HitTester, id: &'a str) -> Self {
        Self { parent, id }
    }
}

impl HitTester for ScopedHitTester<'_> {
    fn hit_test(&self, scope: &[&str], x_cells: f32, y_cells: f32) -> Option<RawHit> {
        let mut path = Vec::with_capacity(scope.len() + 1);
        path.push(self.id);
        path.extend_from_slice(scope);
        self.parent.hit_test(&path, x_cells, y_cells)
    }
}

/// Live-screen facts that §9.4's cursor- and marker-anchored origins
/// resolve against.
///
/// A trait rather than the parser itself so the resolution path stays
/// free of vt100's generic callback parameter, and so it can be
/// threaded down as `Option<&dyn ScreenAnchor>` — `None` for callers
/// with no live screen, where both modes fall back to the default
/// viewport-relative anchoring rather than guessing.
pub trait ScreenAnchor {
    /// Cursor row, 0-based, within the live screen.
    fn cursor_row(&self) -> u16;
    /// Offset from the top of the live screen to the bottom-most row
    /// whose text contains `needle`. Searched from the bottom because
    /// the marker names the *most recent* occurrence — an application
    /// that reprints its token each frame must anchor to the latest
    /// one.
    ///
    /// Negative reaches into scrollback (`-1` is the row just above the
    /// live screen), which is what lets a marker that has already
    /// scrolled off the screen still resolve to the row it named. A
    /// long message reserving several regions scrolls its own earlier
    /// markers away before the client that anchors to them ever runs;
    /// without scrollback the first of them would resolve to nothing
    /// and fall back to the viewport, landing on top of the text at the
    /// top of the screen.
    fn last_row_offset_containing(&self, needle: &str) -> Option<i64>;
}

impl<CB: vt100::Callbacks> ScreenAnchor for vt100::Parser<CB> {
    fn cursor_row(&self) -> u16 {
        self.screen().cursor_position().0
    }

    fn last_row_offset_containing(&self, needle: &str) -> Option<i64> {
        self.screen().last_row_offset_containing(needle)
    }
}

/// The marker a newly anchored element should track, if any (§9.4).
///
/// Only top-level elements carry one: a child's origin is
/// parent-relative and its anchor bits are ignored, so tracking a
/// marker on one would move nothing.
fn tracked_marker(is_top_level: bool, anchor: &OriginAnchor) -> Option<String> {
    match anchor {
        OriginAnchor::Marker(m) if is_top_level => Some(m.clone()),
        _ => None,
    }
}

/// `anchor_line` a marker-anchored element is parked at while its marker
/// is absent from the alternate screen.
///
/// The alt grid has no scrollback, so a marker that is not on screen is
/// not anywhere, and drawing the element at its last row would put it
/// over rows whose text has moved away. It has to be expressed as a line
/// rather than as a separate "hidden" flag: `anchor_line` is the only
/// per-element placement state, and it travels in the VSS snapshot — a
/// renderer reattaching to a daemon finds the element parked exactly
/// where the daemon left it. The value is far above any viewport (and
/// well past the renderer's ±1024-row cull margin), so nothing is
/// painted; the next frame that carries the marker re-pins it.
const PARKED_ANCHOR_LINE: i64 = i64::MIN / 4;

/// Parser payload cap derived from an advertised policy limit.
///
/// The two serve different purposes and must not be the same number.
/// The **policy** limit (`max_image_bytes`, `max_write_bytes`) is
/// enforced by the command layer, which refuses an over-large body with
/// a specific error code and the sender's `request_id`. The **parser**
/// cap only bounds how much a single envelope may buffer before the
/// terminal gives up; it can do nothing but drop, silently, because by
/// then there is no `request_id` left to answer with.
///
/// So the parser cap sits well above the policy limit: double it, plus
/// a fixed megabyte of slack that also covers envelope framing and
/// keeps the cap sane when a caller configures a tiny policy limit.
/// Bodies between the two get a clean protocol error; only grossly
/// oversized ones — the unbounded-allocation case — are dropped.
pub fn apc_payload_cap(policy_limit: usize) -> usize {
    policy_limit.saturating_mul(2).saturating_add(1024 * 1024)
}

/// Opaque renderer-side image handle. The host engine assigns and
/// stores these but never inspects them; the renderer maintains a
/// private mapping from `GpuImageId` to its own GPU texture handle
/// (e.g. `femtovg::ImageId`) and is responsible for creating /
/// deleting the GPU resource on the engine's behalf.
///
/// Decoupling from any particular renderer type keeps the host
/// engines GUI-free so the same code can run inside a headless
/// `vsd` process (see `doc/session-manager.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GpuImageId(pub u64);

/// An uploaded image, kept in CPU memory as straight-alpha RGBA8 plus a
/// lazily-populated renderer texture handle. The GPU side is created the
/// first time the renderer encounters this image; `DropImage` queues
/// `gpu` for deletion on the next frame.
///
/// `gpu` is `Cell<Option<GpuImageId>>` so the renderer can populate it
/// while only holding a `&VgeState` (the renderer doesn't need any
/// other mutation, and `GpuImageId` is `Copy`).
///
/// `source_encoding` and `source_data` retain the original wire-format
/// bytes alongside the decoded pixels so [`VgeEngine::binary_snapshot`]
/// can reship the image in its original form on reattach. Without this,
/// a 50 KiB WebP avatar would inflate to `width × height × 4` bytes
/// every time a renderer reconnects — punishing on bad SSH links.
pub struct UploadedImage {
    pub width: u32,
    pub height: u32,
    /// `width × height` pixels, or **empty** for an image held by a
    /// silent engine, which keeps only `source_data` (see
    /// [`VgeEngine::set_auto_reply_commands`]). A renderer treats an
    /// empty one as missing.
    pub pixels: Vec<RGBA8>,
    pub gpu: Cell<Option<GpuImageId>>,
    /// Encoding byte from the original `UploadImage` body (§8.1):
    /// `0x01` = Raw RGBA8, `0x02` = WebP. Used by `serialize_state`.
    pub source_encoding: u8,
    /// Encoded bytes as they arrived on the wire. For Raw uploads this
    /// matches what `pixels` was decoded from byte-for-byte; for WebP
    /// it's the much smaller compressed form.
    pub source_data: Vec<u8>,
    /// Number of `DrawImage` commands currently naming this image,
    /// counted across **both** screen element sets — the image table is
    /// shared between main and alt (§5.4), so an image drawn only on
    /// main must survive a trip to the alt screen.
    ///
    /// Reaching zero drops the image, but only once
    /// [`Self::was_referenced`] is set. Without refcounting, a client
    /// that uploads one image per element and lets those elements
    /// scroll out of scrollback leaks table slots until `max_images`
    /// is exhausted and every further upload fails with
    /// `err_too_many_images`.
    pub refs: u32,
    /// `false` for an image that has never been named by any
    /// `DrawImage`. Upload-then-create is a normal sequence — the
    /// element referencing an image is often built in a later command,
    /// sometimes a later envelope — so a fresh upload sitting at zero
    /// references must not be collected. Only a count that has been
    /// positive and fallen back to zero means "nothing wants this any
    /// more".
    pub was_referenced: bool,
    /// Retention policy (§8.2). When `true` (uploaded with
    /// `Retention::Manual`), the image is client-managed: the refcount GC
    /// never collects it, so it survives periods with no `DrawImage`
    /// referencing it. Only an explicit `DropImage` (or a table reset)
    /// removes it. Lets a caching client page images on and off screen
    /// without the host GC'ing one between uses.
    pub pinned: bool,
}

#[derive(Debug, Clone)]
pub struct Element {
    /// Some(name) for client-named elements, None for anonymous (§6.1).
    /// The renderer never needs it — it walks the storage map — but
    /// `QueryHit` (§15) does: an element is addressed internally by
    /// creation sequence, and this is what turns that back into the
    /// name its client gave it.
    pub id: Option<String>,
    pub commands: Vec<DrawCmd>,
    pub jumps: Option<vge_protocol::jump::JumpTargets>,
    /// Storage key of the parent element, if any. None = top-level
    /// (anchor_line / sub_row are meaningful). Some = child (origin_x /
    /// origin_y are parent-relative; anchor_line is unused).
    pub parent: Option<String>,
    /// Storage keys of direct children, in creation order. Maintained
    /// alongside `parent` so subtree traversal doesn't have to scan
    /// the whole element table.
    pub children: Vec<String>,
    /// Clip rect size (§9.2). If `Some`, descendants and the element's
    /// own commands are clipped to the rect at
    /// `(origin, origin + size)` in the element's coordinate space.
    pub clip_size: Option<ProtoPoint>,
    /// Affine transform (§9.11). Applies to the element's own commands
    /// and its entire subtree, about the element's origin. `None` =
    /// identity. The clip rect is exempt (stays axis-aligned in the
    /// untransformed space).
    pub transform: Option<Transform>,
    pub anchor_line: i64, // absolute scrollback line (top-level only)
    pub sub_row: f32,     // top-level only
    /// The marker string a §9.4 marker-anchored element tracks, kept
    /// past the resolution that placed it because the anchor is live
    /// (§5.2): whenever a newer copy of this string is printed, the
    /// element re-pins onto it. `None` for viewport- and
    /// cursor-anchored elements, and for children, whose origin is
    /// parent-relative and whose anchor bits are ignored.
    pub marker: Option<String>,
    pub origin_x: f32,
    pub origin_y: f32, // for child elements; for top-level, redundant with sub_row
    pub is_visible: bool,
    pub draw_order: i32,
    pub creation_seq: u64,
}

/// Session-scoped state that is shared between the main and alternate
/// screens (§5.4). Image and style tables live here; only the element
/// table is per-screen.
pub struct SharedTables {
    pub styles: HashMap<String, ConcreteStyle>,
    pub images: HashMap<String, UploadedImage>,
}

impl SharedTables {
    pub fn new() -> Self {
        Self {
            styles: HashMap::new(),
            images: HashMap::new(),
        }
    }
}

/// Per-screen element table plus its monotonic counters. The main and
/// alternate screen each own one of these (§5.4).
pub struct ElementSet {
    pub elements: HashMap<String, Element>,
    pub creation_counter: u64,
    pub next_anonymous: u64,
}

impl ElementSet {
    pub fn new() -> Self {
        Self {
            elements: HashMap::new(),
            creation_counter: 0,
            next_anonymous: 0,
        }
    }

    fn next_seq(&mut self) -> u64 {
        let n = self.creation_counter;
        self.creation_counter += 1;
        n
    }

    fn anonymous_key(&mut self) -> String {
        let n = self.next_anonymous;
        self.next_anonymous += 1;
        format!("\0anon\0{n}")
    }
}

pub struct VgeState {
    pub shared: SharedTables,
    pub(in crate::vge) main: ElementSet,
    pub(in crate::vge) alt: Option<ElementSet>,
    pub(in crate::vge) on_alt: bool,
}

impl VgeState {
    pub fn new() -> Self {
        Self {
            shared: SharedTables::new(),
            main: ElementSet::new(),
            alt: None,
            on_alt: false,
        }
    }

    /// Build a [`VgeState`] from parts decoded out of a binary
    /// snapshot. The decoder in [`crate::vge::snapshot`] is the
    /// intended caller — splitting state assembly from decoding lets
    /// the decoder live in its own module without needing access to
    /// private fields.
    pub(in crate::vge) fn from_raw_parts(
        shared: SharedTables,
        main: ElementSet,
        alt: Option<ElementSet>,
        on_alt: bool,
    ) -> Self {
        Self { shared, main, alt, on_alt }
    }

    /// True iff the engine is currently on the alternate screen.
    pub fn on_alt(&self) -> bool {
        self.on_alt
    }

    /// Borrow the active element set (current screen).
    pub fn current(&self) -> &ElementSet {
        if self.on_alt {
            self.alt.as_ref().expect("on_alt without alt set")
        } else {
            &self.main
        }
    }

    fn current_mut(&mut self) -> &mut ElementSet {
        if self.on_alt {
            self.alt.as_mut().expect("on_alt without alt set")
        } else {
            &mut self.main
        }
    }

    /// Convenience accessor for the current screen's element table.
    pub fn elements(&self) -> &HashMap<String, Element> {
        &self.current().elements
    }

    /// Mutable accessor for the current screen's element table.
    pub fn elements_mut(&mut self) -> &mut HashMap<String, Element> {
        &mut self.current_mut().elements
    }

    /// Iterate top-level elements (parent: None) on the current screen
    /// in render order: ascending (draw_order, creation_seq). Children
    /// are walked recursively from the renderer per §9.8.
    pub fn top_level_sorted(&self) -> Vec<&Element> {
        let mut v: Vec<&Element> = self
            .current()
            .elements
            .values()
            .filter(|e| e.parent.is_none())
            .collect();
        v.sort_by_key(|e| (e.draw_order, e.creation_seq));
        v
    }

    /// Iterate the direct children of `parent_key` on the current
    /// screen in render order.
    pub fn children_sorted(&self, parent_key: &str) -> Vec<&Element> {
        let elements = &self.current().elements;
        let parent = match elements.get(parent_key) {
            Some(p) => p,
            None => return Vec::new(),
        };
        let mut v: Vec<&Element> = parent
            .children
            .iter()
            .filter_map(|k| elements.get(k))
            .collect();
        v.sort_by_key(|e| (e.draw_order, e.creation_seq));
        v
    }

    /// Switch to the alt screen with a fresh empty element set, per
    /// §5.4. No-op if already on alt.
    pub fn enter_alt_screen(&mut self) {
        if !self.on_alt {
            self.alt = Some(ElementSet::new());
            self.on_alt = true;
        }
    }

    /// Drop the alt set and restore main, per §5.4. No-op if already on
    /// main.
    pub fn leave_alt_screen(&mut self) {
        if self.on_alt {
            self.alt = None;
            self.on_alt = false;
        }
    }

    /// Wipe everything for §5.6 reset (RIS / DECSTR). Returns any GPU
    /// image handles whose CPU-side counterparts are now gone, so the
    /// caller can free them on the canvas.
    pub fn reset(&mut self) -> Vec<GpuImageId> {
        let mut deletes = Vec::new();
        for (_, img) in self.shared.images.drain() {
            if let Some(gpu) = img.gpu.get() {
                deletes.push(gpu);
            }
        }
        self.shared.styles.clear();
        self.main = ElementSet::new();
        self.alt = None;
        self.on_alt = false;
        deletes
    }
}

/// Decode an UploadImage Raw payload (§8.1, encoding 0x01). Bytes must
/// equal `width*height*4` straight-alpha RGBA8 octets.
fn decode_raw_rgba8(
    data: &[u8],
    width: u32,
    height: u32,
) -> Result<Vec<RGBA8>, (u16, &'static str)> {
    let expected = (width as u64) * (height as u64) * 4;
    if data.len() as u64 != expected {
        return Err((ERR_BAD_PAYLOAD, "raw image byte count != width*height*4"));
    }
    let mut pixels = Vec::with_capacity((width * height) as usize);
    for chunk in data.chunks_exact(4) {
        pixels.push(RGBA8::new(chunk[0], chunk[1], chunk[2], chunk[3]));
    }
    Ok(pixels)
}

/// Decode an image payload (§8.1) into pixels, as finalize does.
pub(in crate::vge) fn decode_image_pixels(
    encoding: u8,
    data: &[u8],
    width: u32,
    height: u32,
) -> Result<Vec<RGBA8>, (u16, &'static str)> {
    match encoding {
        0x01 => decode_raw_rgba8(data, width, height),
        0x02 => decode_webp(data, width, height),
        _ => Err((ERR_BAD_PAYLOAD, "unknown image encoding")),
    }
}

/// The part of [`decode_image_pixels`] that costs nothing: Raw's byte
/// count, and the dimensions in a WebP file's header — tens of
/// microseconds, against most of a second to decode a photo.
pub(in crate::vge) fn check_image_payload(
    encoding: u8,
    data: &[u8],
    width: u32,
    height: u32,
) -> Result<(), (u16, &'static str)> {
    match encoding {
        0x01 => {
            if data.len() as u64 != (width as u64) * (height as u64) * 4 {
                return Err((ERR_BAD_PAYLOAD, "raw image byte count != width*height*4"));
            }
            Ok(())
        }
        0x02 => {
            use image::ImageDecoder;
            let header = image::codecs::webp::WebPDecoder::new(std::io::Cursor::new(data))
                .map_err(|_| (ERR_IMAGE_DECODE, "WebP decode failed"))?;
            if header.dimensions() != (width, height) {
                return Err((ERR_IMAGE_DECODE, "WebP dimensions do not match announced w/h"));
            }
            Ok(())
        }
        _ => Err((ERR_BAD_PAYLOAD, "unknown image encoding")),
    }
}

/// Decode an UploadImage WebP payload (§8.1, encoding 0x02). Decoded
/// dimensions must match the announced width/height; mismatch or any
/// decoder error → `err_image_decode`.
fn decode_webp(
    data: &[u8],
    width: u32,
    height: u32,
) -> Result<Vec<RGBA8>, (u16, &'static str)> {
    let img = image::load_from_memory_with_format(data, image::ImageFormat::WebP)
        .map_err(|_| (ERR_IMAGE_DECODE, "WebP decode failed"))?;
    if img.width() != width || img.height() != height {
        return Err((ERR_IMAGE_DECODE, "WebP dimensions do not match announced w/h"));
    }
    let rgba = img.to_rgba8();
    let mut pixels = Vec::with_capacity((width * height) as usize);
    for chunk in rgba.as_raw().chunks_exact(4) {
        pixels.push(RGBA8::new(chunk[0], chunk[1], chunk[2], chunk[3]));
    }
    Ok(pixels)
}

/// In-flight chunked image upload (§8.1). Allocated on the first chunk
/// (`chunk_offset == 0`), grown by subsequent chunks, finalized — i.e.
/// decoded + inserted into `shared.images` — on the chunk with
/// `is_last = true`.
///
/// Transient: dropped on `VgeState::reset()` and on snapshot restore.
/// Not snapshotted (a fresh attach cannot honor a sender's mid-stream
/// chunk sequence anyway).
struct PendingUpload {
    encoding: u8,
    width: u32,
    height: u32,
    total_bytes: u32,
    buf: Vec<u8>,
    bytes_received: u32,
    /// Retention from the first chunk (§8.2); applied when finalized.
    pinned: bool,
}

/// The eight non-accent `host.*` colours a host publishes alongside its
/// accents (`doc/vector-graphics-extension.md` §7.3): the terminal's own
/// ground and text, plus the surface/text/warn group a client's chrome
/// needs so its modals belong to the same palette as the terminal
/// behind them. Unlike the accents these do not rotate with nesting
/// depth — there is only one terminal background.
///
/// The field order is the order they are encoded in the PRT probe
/// (`doc/portal-extension.md` §10); do not reorder without changing
/// both.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HostThemeColors {
    /// `host.bg` — the terminal's default background.
    pub bg: command::Color,
    /// `host.fg` — the terminal's default foreground.
    pub fg: command::Color,
    /// `host.surface` — an overlay panel's fill.
    pub surface: command::Color,
    /// `host.surface.inset` — a recessed surface inside a panel.
    pub surface_inset: command::Color,
    /// `host.text` — primary text over `host.surface`.
    pub text: command::Color,
    /// `host.text.dim` — secondary text: hints, inactive labels.
    pub text_dim: command::Color,
    /// `host.text.on_accent` — text over an accent fill. Contextual:
    /// [`HostThemePalette::contextual_colors`] replaces whatever a
    /// palette holds here with the text of the accent that depth paints.
    pub text_on_accent: command::Color,
    /// `host.warn` — the warm tone for a destructive answer.
    pub warn: command::Color,
}

impl HostThemeColors {
    /// The reserved style ids, in this struct's field order.
    pub const IDS: [&'static str; 8] = [
        "host.bg",
        "host.fg",
        "host.surface",
        "host.surface.inset",
        "host.text",
        "host.text.dim",
        "host.text.on_accent",
        "host.warn",
    ];

    /// The colours in `IDS` order, for encoding and for seeding.
    pub fn as_array(&self) -> [command::Color; 8] {
        [
            self.bg,
            self.fg,
            self.surface,
            self.surface_inset,
            self.text,
            self.text_dim,
            self.text_on_accent,
            self.warn,
        ]
    }

    /// Inverse of [`Self::as_array`] — how the probe decoder rebuilds
    /// what a renderer reported.
    pub fn from_array(c: [command::Color; 8]) -> Self {
        Self {
            bg: c[0],
            fg: c[1],
            surface: c[2],
            surface_inset: c[3],
            text: c[4],
            text_dim: c[5],
            text_on_accent: c[6],
            warn: c[7],
        }
    }

    /// The eight as straight RGBA8 quads, the shape the probe reports.
    pub fn to_rgba8(self) -> [[u8; 4]; 8] {
        let q = |f: f32| (f.clamp(0.0, 1.0) * 255.0).round() as u8;
        self.as_array().map(|c| [q(c.r), q(c.g), q(c.b), q(c.a)])
    }

    /// Rebuild from the probe's straight RGBA8 quads.
    pub fn from_rgba8(quads: [[u8; 4]; 8]) -> Self {
        Self::from_array(quads.map(|[r, g, b, a]| command::Color {
            r: f32::from(r) / 255.0,
            g: f32::from(g) / 255.0,
            b: f32::from(b) / 255.0,
            a: f32::from(a) / 255.0,
        }))
    }
}

/// One colour a host publishes together with the text it picked for
/// it: an accent slot, or a swatch the theme names (VGE §7.3,
/// `doc/portal-extension.md` §10). The text is the theme's call, not
/// the client's — a theme author can see whether light or dark reads
/// on their orange, and a luminance threshold only guesses.
#[derive(Debug, Clone, PartialEq)]
pub struct HostSwatch {
    /// The swatch name; empty for an accent given as a literal colour.
    pub name: String,
    pub fill: command::Color,
    pub text: command::Color,
}

impl HostSwatch {
    fn to_wire(&self) -> prt_protocol::envelope::Swatch {
        prt_protocol::envelope::Swatch {
            name: self.name.clone(),
            fill: rgba8(self.fill),
            text: rgba8(self.text),
        }
    }

    fn from_wire(s: &prt_protocol::envelope::Swatch) -> Self {
        Self {
            name: s.name.clone(),
            fill: from_rgba8(s.fill),
            text: from_rgba8(s.text),
        }
    }
}

fn rgba8(c: command::Color) -> [u8; 4] {
    let q = |f: f32| (f.clamp(0.0, 1.0) * 255.0).round() as u8;
    [q(c.r), q(c.g), q(c.b), q(c.a)]
}

fn from_rgba8([r, g, b, a]: [u8; 4]) -> command::Color {
    command::Color {
        r: f32::from(r) / 255.0,
        g: f32::from(g) / 255.0,
        b: f32::from(b) / 255.0,
        a: f32::from(a) / 255.0,
    }
}

/// Whether `name` can be published as `host.swatch.<name>`: a plain
/// token, so the `.text` suffix cannot be confused with part of a name
/// and the longer id stays inside the 64-byte style-id limit (§7.3).
pub fn is_swatch_name(name: &str) -> bool {
    (1..=32).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Host-provided palette seeded into the reserved `host.*` style
/// namespace (`doc/vector-graphics-extension.md` §7.3). An empty
/// palette means host-themed styles are disabled: nothing is injected
/// and the PRT probe does not advertise `FEAT_VGE_HOST_THEMED_STYLES`.
///
/// "Empty" is about the accents alone. They are the part a client
/// cannot do without — every chrome element keys off one — so a host
/// that publishes accents but no [`HostThemeColors`] still themes
/// styles, and a client that knows only about accents sees exactly what
/// it saw before.
#[derive(Debug, Clone, Default)]
pub struct HostThemePalette {
    /// Ordered accent slots, each with its text. `host.accent.{n}` and
    /// `host.text.on_accent.{n}` resolve to `accents[n-1]`; the
    /// contextual `host.accent` / `host.text.on_accent` to
    /// `accents[depth % len]`.
    pub accents: Vec<HostSwatch>,
    /// The theme's named swatches: `host.swatch.<name>` and
    /// `host.swatch.<name>.text`. What a client's `--accent orange`
    /// looks up, so it paints the theme's orange rather than its own.
    pub swatches: Vec<HostSwatch>,
    /// The rest of the namespace. `None` when the host publishes only
    /// accents — a client then falls back to its own chrome colours.
    pub colors: Option<HostThemeColors>,
    /// The style engine clients are asked to draw with (PRT §10) —
    /// what the accents and swatches above were picked for. Empty names
    /// none.
    pub style: String,
    /// The engines' settings, `<engine>.<key>` → value (PRT §10).
    pub style_options: Vec<(String, String)>,
}

impl HostThemePalette {
    pub fn is_empty(&self) -> bool {
        self.accents.is_empty()
    }

    /// The accent slot the contextual `host.accent` resolves to for a
    /// VGE engine at the given tree depth. `None` for an empty palette.
    pub fn contextual_accent(&self, depth: u32) -> Option<&HostSwatch> {
        (!self.accents.is_empty())
            .then(|| &self.accents[(depth as usize) % self.accents.len()])
    }

    /// The eight non-accent colours as a VGE engine at the given tree
    /// depth sees them: all but `text_on_accent` are the same everywhere,
    /// and that one is the text for the accent this depth resolves to.
    /// What the probe and `HostThemeChanged` report, and what
    /// [`Self::entries`] seeds, so the three cannot disagree.
    pub fn contextual_colors(&self, depth: u32) -> Option<HostThemeColors> {
        let mut colors = self.colors?;
        if let Some(accent) = self.contextual_accent(depth) {
            colors.text_on_accent = accent.text;
        }
        Some(colors)
    }

    /// The palette as `doc/portal-extension.md` §10 reports it to a
    /// client at the given depth — the probe tail and the
    /// `HostThemeChanged` body. The accent list starts at this depth's
    /// own slot, so whoever reads it can keep rotating from there
    /// without knowing how deep it is. `None` for an empty palette.
    pub fn to_wire(&self, depth: u32) -> Option<prt_protocol::envelope::HostTheme> {
        let accent = self.contextual_accent(depth)?;
        let n = self.accents.len();
        let from = (depth as usize) % n;
        Some(prt_protocol::envelope::HostTheme {
            accent: rgba8(accent.fill),
            colors: self
                .contextual_colors(depth)
                .map(HostThemeColors::to_rgba8),
            accents: (0..n)
                .map(|i| self.accents[(from + i) % n].to_wire())
                .collect(),
            swatches: self.swatches.iter().map(HostSwatch::to_wire).collect(),
            style: self.style.clone(),
            style_options: self.style_options.clone(),
        })
    }

    /// Inverse of [`Self::to_wire`]: the palette a party that hosts
    /// portals of its own adopts from the renderer's report. The report
    /// is already rotated to the reader's depth, so it becomes this
    /// palette's slot 1. A report with no accent list (a host that
    /// predates it) is one accent, with the theme block's text.
    pub fn from_wire(theme: &prt_protocol::envelope::HostTheme) -> Self {
        let colors = theme.colors.map(HostThemeColors::from_rgba8);
        let accents = if theme.accents.is_empty() {
            vec![HostSwatch {
                name: String::new(),
                fill: from_rgba8(theme.accent),
                text: colors.map_or(
                    command::Color { r: 1.0, g: 1.0, b: 1.0, a: 1.0 },
                    |c| c.text_on_accent,
                ),
            }]
        } else {
            theme.accents.iter().map(HostSwatch::from_wire).collect()
        };
        Self {
            accents,
            swatches: theme.swatches.iter().map(HostSwatch::from_wire).collect(),
            colors,
            style: theme.style.clone(),
            style_options: theme.style_options.clone(),
        }
    }

    /// Style-table entries this palette contributes for a VGE engine at
    /// the given tree depth (host = 0). Empty when the palette is empty.
    fn entries(&self, depth: u32) -> Vec<(String, ConcreteStyle)> {
        let Some(accent) = self.contextual_accent(depth) else {
            return Vec::new();
        };
        let mut out = Vec::with_capacity(2 * (self.accents.len() + self.swatches.len()) + 10);
        out.push(("host.accent".to_string(), ConcreteStyle::Flat(accent.fill)));
        for (i, a) in self.accents.iter().enumerate() {
            out.push((format!("host.accent.{}", i + 1), ConcreteStyle::Flat(a.fill)));
        }
        if let Some(colors) = self.contextual_colors(depth) {
            for (id, c) in HostThemeColors::IDS.iter().zip(colors.as_array()) {
                out.push(((*id).to_string(), ConcreteStyle::Flat(c)));
            }
            for (i, a) in self.accents.iter().enumerate() {
                out.push((format!("host.text.on_accent.{}", i + 1), ConcreteStyle::Flat(a.text)));
            }
        }
        for s in self.swatches.iter().filter(|s| is_swatch_name(&s.name)) {
            out.push((format!("host.swatch.{}", s.name), ConcreteStyle::Flat(s.fill)));
            out.push((format!("host.swatch.{}.text", s.name), ConcreteStyle::Flat(s.text)));
        }
        out
    }
}

mod kitty;

pub struct VgeEngine {
    // Transient GUI state. Neither authorization nor requests survive a snapshot.
    url_gesture: Option<(std::time::Instant, String)>,
    pending_url: Option<String>,
    kitty_upload: Option<kitty::Upload>,
    apc: ApcStream,
    pub state: VgeState,
    pub limits: Limits,
    /// Host accent palette + this engine's tree depth, if seeded. Re-applied
    /// after RIS/DECSTR wipes the style table so `host.*` entries persist.
    host_seed: Option<(HostThemePalette, u32)>,
    cell_px: (u16, u16),
    scale_factor: f32,
    /// Mirror of `vt100::Screen::top_of_live_screen` for the screen
    /// this engine is anchored to, refreshed by
    /// [`Self::after_vt100_process`]. Cached rather than read live
    /// because most of the anchor math (element placement, erase
    /// culling) runs from paths that hold no parser reference.
    /// Deliberately frozen while the alternate screen is up — see
    /// `after_vt100_process`.
    top_of_live_screen: i64,
    /// `top_of_live_screen` as of the last marker re-resolution pass
    /// ([`Self::retrack_markers`]). Rows at or below this line are the
    /// ones written since, and so the only ones that can hold a copy
    /// of a marker the engine has not already seen. Rows on the live
    /// screen are always re-read on top of that, since a program can
    /// rewrite them in place without scrolling.
    marker_scan_floor: i64,
    pending_response_bytes: Vec<u8>,
    /// Chunked image uploads still in flight, keyed by image id.
    pending_uploads: HashMap<String, PendingUpload>,
    /// Renderer image handles for uploaded images that have been dropped
    /// but whose GPU resources still need releasing. The renderer drains
    /// this on each frame and translates each `GpuImageId` to its own
    /// GPU texture handle to call `delete_image` (or equivalent).
    pending_image_deletes: Vec<GpuImageId>,
    /// Number of `\x1b[6n` DSR cursor-position queries seen in the
    /// byte stream that haven't been answered yet. We need to wait
    /// until vt100 has processed the chunk so the reply reflects
    /// post-process cursor state.
    pending_cursor_queries: u32,
    /// The same, for the DEC-private DECXCPR spelling (`ESC [ ? 6 n`).
    /// Counted apart because the reply carries the `?` back.
    pending_extended_cursor_queries: u32,
    /// When `false`, `\x1b[6n` queries observed in the byte stream are
    /// not counted into `pending_cursor_queries` and so produce no
    /// auto-reply. PRT in v1 uses this for per-portal VGE engines so
    /// that PRT remains the sole DSR responder inside a portal —
    /// otherwise both PRT and the per-portal VGE would synthesise a
    /// reply for the same query and the inner program would see two.
    /// `vsd` toggles it for the same reason across a wider gap: while
    /// a renderer is attached, that renderer sends the cursor report.
    auto_reply_dsr: bool,
    /// When `false`, the terminal identification and mode queries —
    /// DA1, DA2, XTVERSION, DECRQM — observed in the byte stream go
    /// unanswered. Separate from `auto_reply_dsr` because the two have
    /// different owners: inside a portal PRT is the sole DSR
    /// responder, but nothing in PRT answers *these*, so a per-portal
    /// engine keeps them on. `vsd` turns both off together while a
    /// renderer is attached, since that renderer answers them itself.
    auto_reply_queries: bool,
    /// When `false`, every VGE command is still parsed and applied
    /// (so engine state stays consistent — for snapshot replay etc.)
    /// but **no** response frame is generated. Used by `vsd` for as
    /// long as a renderer is attached: the bytes it forwards reach a
    /// real host (local veter's per-portal VGE for the SSH pane) that
    /// answers Probe, UploadImage, CreateElement and the rest itself,
    /// and one command must not collect two answers. Without this the
    /// inner program (vcat) gets two responses per command; it
    /// consumes one and exits, and the leftover bytes get read by the
    /// shell that takes over the inner PTY — which interprets payload
    /// bytes like `0x12` (Ctrl-R in the payload_len header of a
    /// 2-RSP_OK envelope = 18 bytes, or in the cell_pixel_height field
    /// of a ProbeResponse) as keystrokes, triggering reverse-i-search
    /// and other surprises. It goes back to `true` on detach, where
    /// there is no upstream host and a client would otherwise be left
    /// with no answer at all: see
    /// `vsd::engines::EngineState::set_renderer_attached`.
    auto_reply_commands: bool,
}

impl VgeEngine {
    /// Allow a single application response to an explicit user gesture.
    pub fn authorize_url(&mut self, source: &str) {
        self.url_gesture = Some((std::time::Instant::now(), source.to_owned()));
        self.pending_url = None;
    }

    pub fn take_open_url(&mut self) -> Option<String> {
        let url = self.pending_url.take()?;
        let (at, source) = self.url_gesture.take()?;
        if at.elapsed().as_secs() >= 60 {
            return None;
        }
        // Public targets may only reopen the exact URL selected by the user.
        if vge_protocol::jump::web_url(&source) && source != url {
            return None;
        }
        Some(url)
    }

    pub fn new(cell_px: (u16, u16), scale_factor: f32) -> Self {
        let limits = Limits::default();
        Self {
            // The parser cap is a *memory backstop*, not the policy
            // limit. Policy belongs to the command layer, which
            // answers an over-large upload with err_image_too_large
            // and a request_id the client can correlate. The parser
            // can only drop silently, so it must sit comfortably
            // above the advertised cap — otherwise a body a little
            // over the limit vanishes instead of being refused.
            kitty_upload: None,
            apc: ApcStream::new().with_kitty_graphics().with_max_payload(apc_payload_cap(
                limits.max_image_bytes as usize,
            )),
            state: VgeState::new(),
            limits,
            host_seed: None,
            cell_px,
            scale_factor,
            top_of_live_screen: 0,
            marker_scan_floor: 0,
            url_gesture: None,
            pending_url: None,
            pending_response_bytes: Vec::new(),
            pending_uploads: HashMap::new(),
            pending_image_deletes: Vec::new(),
            pending_cursor_queries: 0,
            pending_extended_cursor_queries: 0,
            auto_reply_dsr: true,
            auto_reply_queries: true,
            auto_reply_commands: true,
        }
    }

    /// Seed the reserved `host.*` style namespace from a host-provided
    /// palette, keyed on this engine's `depth` in the portal tree
    /// (`doc/vector-graphics-extension.md` §7.3). The seed is retained so
    /// it can be re-applied after RIS/DECSTR clears the style table.
    /// A no-op for an empty palette.
    pub fn seed_host_styles(&mut self, palette: HostThemePalette, depth: u32) {
        if palette.is_empty() {
            return;
        }
        self.host_seed = Some((palette, depth));
        self.apply_host_styles();
    }

    /// (Re-)write the seeded `host.*` entries into the style table.
    fn apply_host_styles(&mut self) {
        if let Some((palette, depth)) = &self.host_seed {
            for (id, style) in palette.entries(*depth) {
                self.state.shared.styles.insert(id, style);
            }
        }
    }

    /// Disable DSR cursor-query auto-replies. See the field doc on
    /// `auto_reply_dsr` — used by per-portal VGE engines.
    pub fn set_auto_reply_dsr(&mut self, enabled: bool) {
        self.auto_reply_dsr = enabled;
    }

    /// Toggle auto-replies to DA1 / DA2 / XTVERSION / DECRQM. See the
    /// field doc on `auto_reply_queries`.
    pub fn set_auto_reply_queries(&mut self, enabled: bool) {
        self.auto_reply_queries = enabled;
    }

    /// Toggle VGE command auto-replies. See the field doc on
    /// `auto_reply_commands` — vsd uses this so the upstream real
    /// host is the sole responder and the inner program doesn't get
    /// two response envelopes per command.
    ///
    /// A silent engine also stops decoding images, on upload and on
    /// snapshot restore alike: it keeps the encoded bytes (all a
    /// snapshot ships) and leaves [`UploadedImage::pixels`] empty. The
    /// decode exists to produce an answer and something to paint, and a
    /// silent engine has neither to give.
    pub fn set_auto_reply_commands(&mut self, enabled: bool) {
        self.auto_reply_commands = enabled;
    }

    /// Hand off any image GPU handles whose owners have been dropped.
    /// The renderer should call `canvas.delete_image(id)` for each.
    pub fn take_pending_image_deletes(&mut self) -> Vec<GpuImageId> {
        std::mem::take(&mut self.pending_image_deletes)
    }

    /// Update reported cell pixel dimensions (e.g. on resize/HiDPI change).
    pub fn set_dimensions(&mut self, cell_px: (u16, u16), scale_factor: f32) {
        self.cell_px = cell_px;
        self.scale_factor = scale_factor;
    }

    /// The cell metrics this engine reports to its clients — the
    /// renderer's, never a snapshot sender's. See
    /// [`Self::restore_from_binary_snapshot`].
    pub fn cell_px(&self) -> (u16, u16) {
        self.cell_px
    }

    pub fn scale_factor(&self) -> f32 {
        self.scale_factor
    }

    pub fn top_of_live_screen(&self) -> i64 {
        self.top_of_live_screen
    }

    /// Re-read the line origin from `parser` without any of
    /// [`Self::after_vt100_process`]'s side effects. Call after
    /// restoring a VSS snapshot (which installs a fresh vt100 state,
    /// line origin included) so the first paint anchors elements
    /// against the screen they were drawn on.
    pub fn sync_top_of_live_screen<CB: vt100::Callbacks>(
        &mut self,
        parser: &vt100::Parser<CB>,
    ) {
        self.top_of_live_screen = parser.screen().top_of_live_screen();
        // Same moment, same reason, for the marker walk: every element
        // in a restored snapshot arrives with an anchor the sender
        // already resolved, so the rows above this screen have been
        // accounted for and only what the receiver sees from here on
        // needs searching.
        self.marker_scan_floor = self.top_of_live_screen;
    }

    /// Keep alternate-screen elements at their screen rows when a
    /// resize pushes or pulls rows in the suspended main grid.
    pub(crate) fn rebase_alternate_screen(&mut self, old_top: i64, new_top: i64) {
        if old_top == new_top || !self.state.on_alt() {
            return;
        }
        for element in self.state.elements_mut().values_mut() {
            if element.parent.is_none() {
                element.anchor_line = element
                    .anchor_line
                    .saturating_sub(old_top)
                    .saturating_add(new_top);
            }
        }
    }

    /// Serialize the engine's full state as a binary blob for the VSS
    /// extension's `VgeFragment` payload. Captures both main and
    /// alternate element sets, the shared image / style tables (with
    /// original `source_data` preserved), `on_alt`, and engine-level
    /// `cell_px` / `scale_factor`. Decode with
    /// [`Self::restore_from_binary_snapshot`].
    ///
    /// Side-effect-free; does not consume any pending responses or
    /// touch line-origin / DSR state.
    #[must_use]
    pub fn binary_snapshot(&self) -> Vec<u8> {
        let mut out = Vec::new();
        crate::vge::snapshot::encode_state(
            &self.state,
            self.cell_px,
            self.scale_factor,
            &mut out,
        );
        out
    }

    /// Replace this engine's state with one decoded from a VSS
    /// snapshot produced by [`Self::binary_snapshot`]. Returns an
    /// error on version mismatch or malformed payload; on error the
    /// engine state is left untouched.
    ///
    /// Side-effect-free: no responses are queued, no callbacks fire,
    /// and the DSR pending counts are reset to the values implied by
    /// the snapshot — image GPU handles are left
    /// `None` so the renderer lazily registers them on first paint.
    /// `pending_response_bytes`, `pending_image_deletes`,
    /// `pending_cursor_queries`, the `auto_reply_*` flags and the
    /// `host.*` style seed retain their previous values (they're
    /// engine-policy state, not session state).
    pub fn restore_from_binary_snapshot(
        &mut self,
        bytes: &[u8],
    ) -> Result<(), crate::vge::snapshot::SnapshotError> {
        let decoded = self.decode_binary_snapshot(bytes)?;
        self.install_binary_snapshot(decoded);
        Ok(())
    }

    /// The decoding half of [`Self::restore_from_binary_snapshot`],
    /// leaving this engine as it is — so a VSS restore can read all
    /// three of its parts before installing any (`pipeline::restore`).
    /// The engine is only read, for whether to decode the images.
    pub fn decode_binary_snapshot(
        &self,
        bytes: &[u8],
    ) -> Result<crate::vge::snapshot::VgeSnapshot, crate::vge::snapshot::SnapshotError> {
        crate::vge::snapshot::decode_state(bytes, self.auto_reply_commands)
            .map(crate::vge::snapshot::VgeSnapshot)
    }

    /// The installing half of [`Self::restore_from_binary_snapshot`].
    pub fn install_binary_snapshot(&mut self, decoded: crate::vge::snapshot::VgeSnapshot) {
        self.state = decoded.0.state;
        self.url_gesture = None;
        self.pending_url = None;
        // Cell metrics are the *receiver's*, and are deliberately not
        // taken from the snapshot — the same rule PRT already applies
        // to `portal_auto_reply` and `vft_relay`. The sender's are
        // whatever the last renderer to probe it reported, or the 8x16
        // defaults if that probe timed out; adopting them would make a
        // renderer whose zoom has changed since lay out every element
        // against a cell size that isn't on screen, until the next
        // `set_dimensions` happens to correct it.
        // Reset transient state that doesn't belong to the snapshot.
        // Queued responses are not part of that: they answer commands
        // already applied, and are owed to whoever is reading the
        // stream here — at a detach, the session (see the matching
        // note in `PrtEngine::install_state_from_snapshot`).
        self.pending_image_deletes.clear();
        self.pending_uploads.clear();
        self.kitty_upload = None;
        self.pending_cursor_queries = 0;
        self.pending_extended_cursor_queries = 0;
        // §7.3 — the snapshot carries the *sender's* style table, and
        // the reserved `host.*` namespace belongs to whoever renders,
        // not to whoever snapshotted: a daemon that holds the state
        // paints nothing and may have no palette at all. Re-seed ours
        // on top, exactly as the RIS/DECSTR path does, so a client's
        // `StyleRef("host.accent")` still resolves after an attach.
        self.apply_host_styles();
        // `top_of_live_screen` is intentionally not touched here: the
        // origin element `anchor_line`s reference belongs to vt100 and
        // arrives with the accompanying vt100 fragment. The caller
        // restores that first, then calls
        // [`Self::sync_top_of_live_screen`].
        //
        // Image reference counts are derived, not serialized — the
        // snapshot carries the element tables, and those are the only
        // truth about what references what. Recomputing here keeps the
        // wire format unchanged and makes it impossible for a stale
        // count to survive a restore.
        self.recompute_image_refs();
    }

    /// Ingest raw PTY bytes. Returns the passthrough byte slice that
    /// should be forwarded to vt100. Any complete VGE envelopes are
    /// processed and their responses queued in `take_responses()`.
    /// Side-channel events from the APC parser (resets) are applied to
    /// engine state immediately.
    pub fn process_pty_chunk(&mut self, input: &[u8]) -> Vec<u8> {
        let out = self.apc.feed(input);
        for payload in out.payloads {
            // No live screen here: this entry point exists for callers
            // that have none (client-side helpers and tests), so §9.4's
            // cursor and marker anchors fall back to viewport-relative.
            self.handle_envelope_payload(&payload, None, None);
        }
        for ev in out.events {
            // Same reason as the payloads above: no screen to answer a
            // DECRQM from on this path.
            self.handle_terminal_event(ev, None);
        }
        out.passthrough
    }

    /// Split a chunk into ordered segments without applying anything.
    /// The caller — [`drive_terminal_stage`] — feeds the vt100 and
    /// calls [`Self::apply_payload`] / [`Self::apply_terminal_event`]
    /// as it walks them, so each command resolves against the screen
    /// state the sender actually saw.
    pub fn feed_segments(&mut self, input: &[u8]) -> Vec<Segment> {
        self.apc.feed_segments(input)
    }

    /// Apply one payload extracted by [`Self::feed_segments`].
    pub fn apply_payload(
        &mut self,
        payload: &[u8],
        screen: Option<&dyn ScreenAnchor>,
        hit: Option<&dyn HitTester>,
    ) {
        self.handle_envelope_payload(payload, screen, hit);
    }

    /// Apply one terminal event extracted by [`Self::feed_segments`].
    ///
    /// `screen` is the vt100 as of this point in the stream — the text
    /// before the event has already reached it. DECRQM is answered
    /// from it directly rather than queued, so a program that queries
    /// a mode and changes it in the same write gets the answer that
    /// was true when it asked.
    pub fn apply_terminal_event(
        &mut self,
        ev: vge_protocol::TerminalEvent,
        screen: Option<&vt100::Screen>,
    ) {
        self.handle_terminal_event(ev, screen);
    }

    /// React to a side-channel terminal event observed in the byte
    /// stream (resets, cursor-position queries, etc.).
    fn handle_terminal_event(
        &mut self,
        ev: vge_protocol::TerminalEvent,
        screen: Option<&vt100::Screen>,
    ) {
        use vge_protocol::TerminalEvent::*;
        match ev {
            HardReset | SoftReset => {
                let deletes = self.state.reset();
                self.pending_image_deletes.extend(deletes);
                self.pending_uploads.clear();
                self.kitty_upload = None;
                // RIS rebuilds vt100's screen from scratch, line
                // origin included, so follow it back to 0 now rather
                // than waiting for the post-chunk refresh — a later
                // command in this same chunk must anchor against the
                // reset screen. (DECSTR doesn't move the screen and so
                // doesn't move the origin.)
                if matches!(ev, HardReset) {
                    self.top_of_live_screen = 0;
                }
                // §7.3 — RIS/DECSTR wipes the style table; the host re-seeds
                // its reserved `host.*` entries so clients' StyleRefs survive.
                self.apply_host_styles();
            }
            CursorPositionQuery => {
                // Queue; we reply after vt100 processes the chunk so
                // the cursor position reflects post-chunk state.
                if self.auto_reply_dsr {
                    self.pending_cursor_queries += 1;
                }
            }
            ExtendedCursorPositionQuery => {
                if self.auto_reply_dsr {
                    self.pending_extended_cursor_queries += 1;
                }
            }
            EraseDisplay => {
                // vt100 wipes the cells in place but doesn't push them
                // to scrollback, so top_of_live_screen is unchanged.
                // Drop every top-level element anchored at or after
                // top_of_live_screen — those are the ones living in
                // the now-blank live region.
                self.drop_top_level_where(|el, top| el.anchor_line >= top);
            }
            EraseScrollback => {
                // Wipe elements anchored above the live region. Pairs
                // with `clear(1)` which emits `2J` followed by `3J`.
                self.drop_top_level_where(|el, top| el.anchor_line < top);
            }
            // The identification queries carry no state, so they are
            // answered where they are seen. Unlike DSR there is nothing
            // to wait for — and unlike DSR the sender is *blocked*
            // until the answer arrives.
            DeviceAttributes1 => self.answer_query(crate::query::DA1),
            DeviceAttributes2 => self.answer_query(crate::query::DA2),
            XtVersion => self.answer_query(crate::query::XTVERSION),
            ModeQuery { private, mode } => {
                // No screen means no honest answer to give: silence
                // beats reporting a mode's state from nowhere.
                if let Some(screen) = screen {
                    let reply = crate::query::decrqm(private, mode, screen);
                    self.answer_query(&reply);
                }
            }
            KeyboardFlagsQuery => {
                // Same rule as DECRQM: the answer is the screen's, so
                // without one there is nothing honest to say. The flags
                // come back through the mask the screen applied when
                // they were pushed, so this reports what the terminal
                // will actually encode and not what was asked for.
                if let Some(screen) = screen {
                    let reply = crate::query::keyboard_flags_report(
                        screen.keyboard_flags(),
                    );
                    self.answer_query(&reply);
                }
            }
        }
    }

    /// Delete every top-level element on the current screen for which
    /// `pred(el, top_of_live_screen)` returns true. Children cascade.
    fn drop_top_level_where(&mut self, pred: impl Fn(&Element, i64) -> bool) {
        let top = self.top_of_live_screen;
        let to_delete: Vec<String> = self
            .state
            .elements()
            .iter()
            .filter(|(_, e)| e.parent.is_none() && pred(e, top))
            .map(|(k, _)| k.clone())
            .collect();
        for id in to_delete {
            self.delete_subtree(&id);
        }
    }

    /// Envelopes this engine's parser dropped for exceeding its payload
    /// cap since the last call. A drop is silent on the wire — there is
    /// no `request_id` left to answer, and a malformed or hostile
    /// stream should not get replies — so the host reads this to report
    /// it instead of leaving the sender's command unexplained.
    pub fn take_apc_overflows(&mut self) -> u32 {
        self.apc.take_overflows()
    }

    /// Take queued response bytes (an APC envelope) ready to write to the
    /// PTY master.
    pub fn take_responses(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.pending_response_bytes)
    }

    /// Queue a reply to a terminal identification / mode query, if
    /// this engine is the one that answers them.
    fn answer_query(&mut self, reply: &[u8]) {
        if self.auto_reply_queries {
            self.pending_response_bytes.extend_from_slice(reply);
        }
    }

    /// Reply to any pending DSR cursor-position queries with the
    /// current cursor location. vt100 reports 0-indexed; DSR is
    /// 1-indexed. The bytes are queued in `pending_response_bytes`,
    /// which the host writes to the PTY master alongside VGE
    /// response envelopes.
    fn answer_pending_cursor_queries<CB: vt100::Callbacks>(
        &mut self,
        parser: &vt100::Parser<CB>,
    ) {
        if self.pending_cursor_queries == 0 && self.pending_extended_cursor_queries == 0
        {
            return;
        }
        let (row, col) = parser.screen().cursor_position();
        let (row, col) = (u32::from(row) + 1, u32::from(col) + 1);
        let plain = format!("\x1b[{row};{col}R");
        // DECXCPR's answer echoes the private `?` back, so a sender
        // that asked the private form can tell the reply apart.
        let private = format!("\x1b[?{row};{col}R");
        for _ in 0..self.pending_cursor_queries {
            self.pending_response_bytes.extend_from_slice(plain.as_bytes());
        }
        for _ in 0..self.pending_extended_cursor_queries {
            self.pending_response_bytes.extend_from_slice(private.as_bytes());
        }
        self.pending_cursor_queries = 0;
        self.pending_extended_cursor_queries = 0;
    }

    /// Update top-of-live-screen tracking and react to alt-screen
    /// transitions. Call after every `parser.process(...)`. Also evicts
    /// elements whose anchor_line has fallen off the bottom of
    /// scrollback (main screen only — alt screen has no scrollback).
    pub fn after_vt100_process<CB: vt100::Callbacks>(
        &mut self,
        parser: &mut vt100::Parser<CB>,
    ) {
        // §5.4 — detect screen transitions by polling vt100.
        let now_alt = parser.screen().alternate_screen();
        if now_alt && !self.state.on_alt() {
            self.state.enter_alt_screen();
        } else if !now_alt && self.state.on_alt() {
            // Discards the whole alt element set, so every image those
            // elements held goes with it. Recount rather than unwind.
            self.clear_kitty_screen();
            self.state.leave_alt_screen();
            self.recompute_image_refs();
        }

        // Reply to DSR queries (cursor position is now post-process).
        self.answer_pending_cursor_queries(parser);

        let top = parser.screen().top_of_live_screen();
        // Alternate-screen elements are fixed to their screen rows.
        // Rebase them against vt100's main-grid origin so a later
        // snapshot restore uses the same origin as live painting.
        self.rebase_alternate_screen(self.top_of_live_screen, top);
        self.top_of_live_screen = top;
        // Before eviction, not after: an element whose old line has
        // just aged out of scrollback is saved by a marker this chunk
        // reprinted, and the whole point of tracking is that a
        // repainting application keeps its graphics. Runs on both
        // screens: a full-screen application rewrites the alternate
        // screen in place and scrolls it, moving a marker just as a
        // main-screen repaint reprinting it lower down does.
        self.retrack_markers(parser);
        if !self.state.on_alt() {
            self.evict(parser.screen().scrollback_fill());
        }
    }

    /// Re-pin marker-anchored elements (§9.4) onto the newest copy of
    /// the marker they name (§5.2).
    ///
    /// A marker anchor is live. An application that repaints — which,
    /// for anything built on a TUI framework, means every application
    /// that redraws after a suspend, a resize or a scroll — prints the
    /// marker again as *new text*, and the element has to travel with
    /// it. Resolving once would leave the element glued to the copy
    /// the repaint superseded, drifting up into scrollback while the
    /// space the application reserved for it sits empty.
    ///
    /// How "newest" is found depends on the screen:
    ///
    /// On the **main screen** two rules keep it bounded and stable:
    ///
    /// * **Forward only.** An occurrence at or above the element's
    ///   current anchor never moves it. Absolute line indices only
    ///   grow, so the row it already holds is at least as recent as
    ///   anything above; without this rule an element whose newest copy
    ///   was overwritten would walk *backwards* onto a stale one.
    /// * **Only what is new.** Rows older than
    ///   [`Self::marker_scan_floor`] were already searched by an
    ///   earlier pass and cannot have changed since — only the live
    ///   screen can be rewritten in place. So each pass reads the live
    ///   screen plus whatever scrolled past since the last one, making
    ///   the cost proportional to output rather than to scrollback
    ///   depth.
    ///
    /// On the **alternate screen** both premises of those rules fail:
    /// there is no scrollback to hold a stale copy, a full-screen
    /// application rewrites every row in place, and its own scrolling
    /// (a "virtualized scrollback", in a fullscreen TUI) moves existing
    /// rows *up*, so the absolute line an element holds says nothing
    /// about how recent it is. The search there is therefore the whole
    /// current screen, in either direction, and the bottom-most
    /// occurrence is the newest by definition. A copy that is not on
    /// the screen is not anywhere — the alt grid has no history to
    /// search — so the element is parked far above the viewport (see
    /// [`PARKED_ANCHOR_LINE`]) until a later frame prints it again.
    /// (Leaving it at its last row, as the main screen's rules would,
    /// draws it over rows whose text has moved away.) Restricting the
    /// pass to the main screen is what left out-of-band images behind
    /// when a fullscreen renderer scrolled the marker out from under
    /// them.
    fn retrack_markers<CB: vt100::Callbacks>(&mut self, parser: &vt100::Parser<CB>) {
        let top = self.top_of_live_screen;
        let alt = self.state.on_alt();
        let floor = if alt {
            // No scrollback, no floor: every row can be rewritten in
            // place, and the bound is the screen itself.
            i64::MIN
        } else {
            let floor = self.marker_scan_floor;
            self.marker_scan_floor = top;
            floor
        };

        let mut moved: Vec<(String, i64)> = Vec::new();
        for (key, el) in self.state.elements().iter() {
            let (Some(marker), None) = (&el.marker, &el.parent) else {
                continue;
            };
            // The element sits `row_offset` lines below the marker row;
            // recovering the marker's own line is what makes "newer
            // than where I am" expressible as a search bound.
            let row_offset = el.origin_y.floor() as i64;
            let min_offset = if alt {
                floor
            } else {
                let current = el.anchor_line - row_offset;
                floor.max(current + 1) - top
            };
            match parser
                .screen()
                .last_row_offset_containing_from(marker, min_offset)
            {
                Some(found) => moved.push((key.clone(), top + found + row_offset)),
                // No copy on the current screen. On the alt screen that
                // means it is nowhere: park it above the viewport until
                // a later frame carries the marker and re-pins it.
                None if alt => moved.push((key.clone(), PARKED_ANCHOR_LINE)),
                None => {}
            }
        }
        for (key, line) in moved {
            if let Some(el) = self.state.elements_mut().get_mut(&key) {
                el.anchor_line = line;
            }
        }
    }

    fn evict(&mut self, scrollback_fill: usize) {
        if scrollback_fill == 0 && self.top_of_live_screen == 0 {
            // Nothing has ever scrolled; keep pre-scroll anchors (e.g.
            // a tall image whose origin reached above row 0) alive.
            return;
        }
        let oldest_visible = self.top_of_live_screen - scrollback_fill as i64;
        // Eviction applies only to top-level elements. Their subtrees
        // cascade.
        let to_evict: Vec<String> = self
            .state
            .elements()
            .iter()
            .filter(|(_, e)| e.parent.is_none() && e.anchor_line < oldest_visible)
            .map(|(k, _)| k.clone())
            .collect();
        for key in to_evict {
            self.delete_subtree(&key);
        }
    }

    fn handle_envelope_payload(
        &mut self,
        payload: &[u8],
        screen: Option<&dyn ScreenAnchor>,
        hit: Option<&dyn HitTester>,
    ) {
        let mut frames_buf: Vec<u8> = Vec::new();

        let mut r = Reader::new(payload);
        let version = match r.u8() {
            Ok(v) => v,
            Err(_) => return, // can't even respond — corrupt envelope
        };
        if version > PROTOCOL_VERSION {
            // We can't safely parse a future version; respond with
            // unsupported_version and request_id 0.
            append_frame(
                &mut frames_buf,
                RSP_ERR,
                0,
                &err_body(ERR_UNSUPPORTED_VERSION, "protocol_version too new"),
            );
            self.queue_envelope(frames_buf);
            return;
        }
        let payload_len = match r.u32() {
            Ok(n) => n as usize,
            Err(_) => return,
        };
        if r.remaining() < payload_len {
            return;
        }

        let header_end = r.pos();
        let frames_slice = &payload[header_end..header_end + payload_len];
        let mut fr = Reader::new(frames_slice);

        while !fr.at_end() {
            let frame_type = match fr.u8() {
                Ok(t) => t,
                Err(_) => break,
            };
            let request_id = match fr.u32() {
                Ok(v) => v,
                Err(_) => break,
            };
            let body_len = match fr.u32() {
                Ok(n) => n as usize,
                Err(_) => break,
            };
            let body = match fr.take(body_len) {
                Ok(b) => b,
                Err(_) => break,
            };

            self.dispatch_frame(frame_type, request_id, body, &mut frames_buf, screen, hit);
        }

        if !frames_buf.is_empty() {
            self.queue_envelope(frames_buf);
        }
    }

    fn dispatch_frame(
        &mut self,
        frame_type: u8,
        request_id: u32,
        body: &[u8],
        out_frames: &mut Vec<u8>,
        screen: Option<&dyn ScreenAnchor>,
        hit: Option<&dyn HitTester>,
    ) {
        // `REQ_ID_NO_RESPONSE` (see vge-protocol §4) is the sender's
        // explicit "apply but don't ack" sentinel — used by
        // `serialize_state` for snapshot replay so the renderer's
        // per-portal engine doesn't echo ack frames back through the
        // PRT chain into the inner program's PTY.
        let quiet = !self.auto_reply_commands || request_id == REQ_ID_NO_RESPONSE;
        match command::parse(frame_type, body) {
            Err(code) => {
                if !quiet {
                    append_frame(out_frames, RSP_ERR, request_id, &err_body(code, ""));
                }
            }
            Ok(cmd) => {
                let result = self.apply_command(cmd, screen, hit);
                if quiet {
                    // State changes are already applied; skip the
                    // response frame entirely.
                    return;
                }
                match result {
                    Ok(rsp_body) => {
                        let frame_type = match frame_type {
                            CMD_PROBE => RSP_PROBE,
                            // UploadImage is chunked — each chunk
                            // produces a ChunkAck (§4) so the sender can
                            // drive a progress UI. cmd_upload_image
                            // emits the ChunkAck body; on the final
                            // chunk (image registered) the body still
                            // carries `bytes_received == total_bytes`,
                            // signaling "done."
                            CMD_UPLOAD_IMAGE => RSP_CHUNK_ACK,
                            // §15 — the hit report has its own
                            // response code; a miss is still a
                            // successful query, not an error.
                            CMD_QUERY_HIT => RSP_HIT,
                            _ => RSP_OK,
                        };
                        append_frame(out_frames, frame_type, request_id, &rsp_body);
                    }
                    Err((code, msg)) => {
                        append_frame(
                            out_frames,
                            RSP_ERR,
                            request_id,
                            &err_body(code, msg),
                        );
                    }
                }
            }
        }
    }

    fn apply_command(
        &mut self,
        cmd: Command,
        screen: Option<&dyn ScreenAnchor>,
        hit: Option<&dyn HitTester>,
    ) -> Result<Vec<u8>, (u16, &'static str)> {
        match cmd {
            Command::Probe => {
                // dispatch_frame already swallowed the envelope if
                // auto_reply_probe is off; if we get here, we want
                // to respond.
                let pb = ProbeBody {
                    protocol_version: PROTOCOL_VERSION as u16,
                    cell_pixel_width: self.cell_px.0,
                    cell_pixel_height: self.cell_px.1,
                    scale_factor: self.scale_factor,
                    max_elements: self.limits.max_elements,
                    max_commands_per_element: self.limits.max_commands_per_element,
                    max_text_bytes: self.limits.max_text_bytes,
                    max_image_bytes: self.limits.max_image_bytes,
                    max_images: self.limits.max_images,
                    supported_image_encodings: self.limits.supported_image_encodings,
                    max_nesting_depth: self.limits.max_nesting_depth,
                    max_jump_regions_per_element: vge_protocol::jump::MAX_JUMP_REGIONS,
                };
                Ok(pb.encode())
            }
            Command::CreateElement(b) => self.cmd_create_element(b, screen),
            Command::DeleteElement { id, by_prefix } => {
                if by_prefix {
                    self.cmd_delete_elements_by_prefix(&id)
                } else {
                    self.cmd_delete_element(&id)
                }
            }
            Command::OpenUrl { url } => {
                if self.url_gesture.is_some() && self.pending_url.is_none() {
                    self.pending_url = Some(url);
                }
                Ok(Vec::new())
            }
            Command::SetJumpTargets { id, jumps } => {
                let element = self
                    .state
                    .elements_mut()
                    .get_mut(&id)
                    .ok_or((ERR_UNKNOWN_ELEMENT, "id not found"))?;
                element.jumps = (!jumps.targets.is_empty()).then_some(jumps);
                Ok(Vec::new())
            }
            Command::UpdateCommands(b) => self.cmd_update_commands(b),
            Command::UpdateCommand(b) => self.cmd_update_command(b),
            Command::UpdateText(b) => self.cmd_update_text(b),
            Command::UpdateOrigin { id, origin, anchor } => {
                self.cmd_update_origin(&id, origin, anchor, screen)
            }
            Command::UpdateVisibility { id, is_visible } => {
                self.cmd_update_visibility(&id, is_visible)
            }
            Command::UpdateDrawOrder { id, draw_order } => {
                self.cmd_update_draw_order(&id, draw_order)
            }
            Command::SetGlobalStyle { id, style } => self.cmd_set_global_style(id, style),
            Command::UploadImage(b) => self.cmd_upload_image(b),
            Command::DropImage { id, by_prefix } => {
                if by_prefix {
                    self.cmd_drop_images_by_prefix(&id)
                } else {
                    self.cmd_drop_image(&id)
                }
            }
            Command::UpdateImage(b) => self.cmd_update_image(b),
            Command::UpdateSize { id, new_size } => self.cmd_update_size(&id, new_size),
            Command::UpdateTransform { id, transform } => {
                self.cmd_update_transform(&id, transform)
            }
            Command::QueryHit { point } => self.cmd_query_hit(point, hit),
        }
    }

    /// §15 — report what the renderer last painted under `point`.
    ///
    /// The renderer resolves the geometry (see [`HitTester`]); this
    /// side only translates its answer back into the client's own
    /// vocabulary, since `creation_seq` is engine bookkeeping and
    /// never crosses the wire. An element the renderer painted may
    /// have been deleted in the commands that came after that frame,
    /// which reads as a miss — the honest answer, since what the user
    /// clicked is no longer there.
    fn cmd_query_hit(
        &mut self,
        point: ProtoPoint,
        hit: Option<&dyn HitTester>,
    ) -> Result<Vec<u8>, (u16, &'static str)> {
        let Some(tester) = hit else {
            return Err((
                ERR_NO_HIT_TESTING,
                "this terminal is not the one rendering",
            ));
        };
        let miss = || Ok(HitBody { hit: None }.encode());
        let Some(raw) = tester.hit_test(&[], point.x, point.y) else {
            return miss();
        };
        let Some(el) = self
            .state
            .elements()
            .values()
            .find(|e| e.creation_seq == raw.creation_seq)
        else {
            return miss();
        };
        Ok(HitBody {
            hit: Some(Hit {
                element_id: el.id.clone().unwrap_or_default(),
                command_index: raw.command_index,
                local: ProtoPoint {
                    x: raw.local_x,
                    y: raw.local_y,
                },
                kind: match raw.text {
                    Some((byte_offset, byte_len)) => HitKind::Text {
                        byte_offset,
                        byte_len,
                    },
                    None => HitKind::Image,
                },
            }),
        }
        .encode())
    }

    fn cmd_update_size(
        &mut self,
        id: &str,
        new_size: ProtoPoint,
    ) -> Result<Vec<u8>, (u16, &'static str)> {
        if id.is_empty() {
            return Err((ERR_BAD_PAYLOAD, "empty id"));
        }
        if !new_size.x.is_finite() || !new_size.y.is_finite()
            || new_size.x < 0.0 || new_size.y < 0.0
        {
            return Err((ERR_BAD_PAYLOAD, "size must be finite and non-negative"));
        }
        let el = self
            .state
            .elements_mut()
            .get_mut(id)
            .ok_or((ERR_UNKNOWN_ELEMENT, "id not found"))?;
        el.clip_size = Some(new_size);
        Ok(Vec::new())
    }

    fn cmd_update_transform(
        &mut self,
        id: &str,
        transform: Transform,
    ) -> Result<Vec<u8>, (u16, &'static str)> {
        if id.is_empty() {
            return Err((ERR_BAD_PAYLOAD, "empty id"));
        }
        if !transform.is_finite() {
            return Err((ERR_BAD_PAYLOAD, "transform must be finite"));
        }
        let el = self
            .state
            .elements_mut()
            .get_mut(id)
            .ok_or((ERR_UNKNOWN_ELEMENT, "id not found"))?;
        el.transform = Some(transform);
        Ok(Vec::new())
    }

    fn cmd_set_global_style(
        &mut self,
        id: String,
        style: ConcreteStyle,
    ) -> Result<Vec<u8>, (u16, &'static str)> {
        // ID validation already done by the parser (non-empty, ≤64 bytes).
        // §7.3 — the `host.*` namespace is host-owned; clients may not write it.
        if id.starts_with("host.") {
            return Err((ERR_RESERVED_STYLE_ID, "host.* style ids are host-owned"));
        }
        // Upsert per §7.3 — no error on existing ID.
        self.state.shared.styles.insert(id, style);
        Ok(Vec::new())
    }

    fn cmd_upload_image(
        &mut self,
        b: UploadImageBody,
    ) -> Result<Vec<u8>, (u16, &'static str)> {
        // ID rules (§6.8 / §8.2). Parser already enforces non-empty.
        if b.id.is_empty() || b.id.len() > 64 {
            return Err((ERR_BAD_PAYLOAD, "image id"));
        }

        // Bounds (apply to every chunk so we fail fast on a corrupt
        // mid-stream frame, not just the first).
        let data_len = b.data.len() as u32;
        let end = b.chunk_offset.checked_add(data_len).ok_or((
            ERR_BAD_PAYLOAD,
            "chunk overflow",
        ))?;
        if end > b.total_bytes {
            return Err((ERR_BAD_PAYLOAD, "chunk past total_bytes"));
        }

        if b.chunk_offset == 0 {
            // First chunk for this id — fresh allocation. Validate
            // against the live image table and pending uploads.
            if self.state.shared.images.contains_key(&b.id) {
                return Err((ERR_DUPLICATE_IMAGE_ID, "image id in use"));
            }
            if self.pending_uploads.contains_key(&b.id) {
                return Err((ERR_DUPLICATE_IMAGE_ID, "upload already in progress"));
            }
            // Image budget counts both finalized images and pending
            // uploads — otherwise a sender could exhaust memory by
            // starting `max_images` uploads and never finishing them.
            let live = self.state.shared.images.len() + self.pending_uploads.len();
            if live as u32 >= self.limits.max_images {
                return Err((ERR_TOO_MANY_IMAGES, "image budget exhausted"));
            }
            if (b.total_bytes as u64) > self.limits.max_image_bytes as u64 {
                return Err((ERR_IMAGE_TOO_LARGE, "image exceeds max_image_bytes"));
            }
            // Encoding sniff: reject unknown encodings up front rather
            // than waiting until the last chunk to decode and fail.
            if !matches!(b.encoding, 0x01 | 0x02) {
                return Err((ERR_BAD_PAYLOAD, "unknown image encoding"));
            }

            let mut pending = PendingUpload {
                encoding: b.encoding,
                width: b.width,
                height: b.height,
                total_bytes: b.total_bytes,
                buf: vec![0; b.total_bytes as usize],
                bytes_received: 0,
                pinned: b.retention == Retention::Manual,
            };
            pending.buf[..data_len as usize].copy_from_slice(&b.data);
            pending.bytes_received = data_len;

            // Single-shot (offset=0, is_last=true) or stream — branch
            // on the last-flag here so the finalize path is shared.
            return self.absorb_or_finalize(b.id, pending, b.is_last);
        }

        // Subsequent chunk — must have a matching in-flight upload.
        let mut pending = self
            .pending_uploads
            .remove(&b.id)
            .ok_or((ERR_BAD_PAYLOAD, "no upload in progress for id"))?;

        if pending.encoding != b.encoding
            || pending.width != b.width
            || pending.height != b.height
            || pending.total_bytes != b.total_bytes
            || pending.bytes_received != b.chunk_offset
        {
            // Metadata or order drifted — drop the buffer (we already
            // removed it above) and surface the error.
            return Err((ERR_BAD_PAYLOAD, "chunk does not match upload"));
        }

        pending.buf[b.chunk_offset as usize..end as usize].copy_from_slice(&b.data);
        pending.bytes_received = end;

        self.absorb_or_finalize(b.id, pending, b.is_last)
    }

    /// Either store the buffer back as pending (if more chunks remain)
    /// or finalize it: decode → insert into `shared.images`. In both
    /// cases the response body is a [`ChunkAckBody`] carrying the
    /// cumulative `bytes_received` for the image id.
    fn absorb_or_finalize(
        &mut self,
        id: String,
        pending: PendingUpload,
        is_last: bool,
    ) -> Result<Vec<u8>, (u16, &'static str)> {
        if !is_last {
            let bytes_received = pending.bytes_received;
            self.pending_uploads.insert(id.clone(), pending);
            return Ok(ChunkAckBody {
                image_id: &id,
                bytes_received,
            }
            .encode());
        }

        // Last chunk: must have the full payload.
        if pending.bytes_received != pending.total_bytes {
            return Err((ERR_BAD_PAYLOAD, "is_last with bytes_received < total"));
        }

        // A silent engine checks only what is cheap to check. Its
        // verdict reaches nobody — the host it forwards to decodes the
        // same bytes and answers — and it paints nothing, so a full
        // decode bought nothing but a stall: a photo-sized WebP held
        // vsd's pty reader for most of a second, freezing every pane
        // of the session behind it. What the header can't catch (a
        // truncated or corrupt body) is caught by whoever decodes the
        // snapshot that later ships it; see `decode_uploaded_image`.
        let pixels = if self.auto_reply_commands {
            decode_image_pixels(pending.encoding, &pending.buf, pending.width, pending.height)?
        } else {
            check_image_payload(pending.encoding, &pending.buf, pending.width, pending.height)?;
            Vec::new()
        };

        // Preserve the on-wire form so snapshot replay can reship the
        // image in its original encoding rather than inflating to RGBA8.
        let bytes_received = pending.bytes_received;
        let source_encoding = pending.encoding;
        let source_data = pending.buf;
        self.state.shared.images.insert(
            id.clone(),
            UploadedImage {
                width: pending.width,
                height: pending.height,
                pixels,
                gpu: Cell::new(None),
                source_encoding,
                source_data,
                refs: 0,
                was_referenced: false,
                pinned: pending.pinned,
            },
        );
        Ok(ChunkAckBody {
            image_id: &id,
            bytes_received,
        }
        .encode())
    }

    fn cmd_drop_image(&mut self, id: &str) -> Result<Vec<u8>, (u16, &'static str)> {
        if id.is_empty() {
            return Err((ERR_BAD_PAYLOAD, "empty image id"));
        }
        match self.state.shared.images.remove(id) {
            None => {
                // §8.2: DropImage on an in-progress chunked upload
                // aborts it and releases the id.
                if self.pending_uploads.remove(id).is_some() {
                    Ok(Vec::new())
                } else {
                    Err((ERR_UNKNOWN_IMAGE, "image id not found"))
                }
            }
            Some(img) => {
                if let Some(gpu) = img.gpu.get() {
                    self.pending_image_deletes.push(gpu);
                }
                Ok(Vec::new())
            }
        }
    }

    /// §8.2 prefix form: remove every image whose id starts with `prefix`,
    /// finalized entries and in-progress uploads alike — each pending
    /// match aborted exactly as an exact `DropImage` aborts one.
    ///
    /// An empty prefix matches the whole table. Note that unlike the
    /// element table this one is shared by both screens (§5.4), so an
    /// empty prefix reaches further than an element delete does; the spec
    /// tells clients to use a prefix they own. Matching nothing is `Ok`,
    /// not `err_unknown_image`, for the same idempotence reason as §6.2.
    ///
    /// `DropImage` means "remove now, whatever is referencing it" (§8.0),
    /// so this ignores retention: a pinned image goes too. Elements still
    /// naming a dropped id degrade to §7.5 debug fills.
    fn cmd_drop_images_by_prefix(
        &mut self,
        prefix: &str,
    ) -> Result<Vec<u8>, (u16, &'static str)> {
        let matches = |id: &String| prefix.is_empty() || id.starts_with(prefix);

        let live: Vec<String> = self
            .state
            .shared
            .images
            .keys()
            .filter(|id| matches(id))
            .cloned()
            .collect();
        for id in live {
            self.drop_image_entry(&id);
        }
        self.pending_uploads.retain(|id, _| !matches(id));
        Ok(Vec::new())
    }

    fn cmd_update_image(
        &mut self,
        b: UpdateImageBody,
    ) -> Result<Vec<u8>, (u16, &'static str)> {
        // Validate without mutating, then commit.
        let el = self
            .state
            .elements()
            .get(&b.id)
            .ok_or((ERR_UNKNOWN_ELEMENT, "id not found"))?;
        if b.command_index >= el.commands.len() {
            return Err((ERR_COMMAND_INDEX, "index out of range"));
        }
        if !matches!(el.commands[b.command_index], DrawCmd::DrawImage { .. }) {
            return Err((ERR_BAD_PAYLOAD, "command at index is not DrawImage"));
        }
        if !self.state.shared.images.contains_key(&b.new_image_id) {
            return Err((ERR_UNKNOWN_IMAGE, "new_image_id not found"));
        }
        // Retain-then-release so re-pointing a command at the image it
        // already names is a no-op rather than a collect-and-fail.
        self.retain_image(&b.new_image_id);
        let el = self.state.elements_mut().get_mut(&b.id).unwrap();
        let mut old_id = None;
        if let DrawCmd::DrawImage {
            image_id,
            target_rect: _,
            source_rect: _,
        } = &mut el.commands[b.command_index]
        {
            old_id = Some(std::mem::replace(image_id, b.new_image_id));
        }
        if let Some(old) = old_id {
            self.release_image(&old);
        }
        Ok(Vec::new())
    }

    fn validate_commands(&self, cmds: &[DrawCmd]) -> Result<(), (u16, &'static str)> {
        if cmds.len() as u32 > self.limits.max_commands_per_element {
            return Err((ERR_BAD_PAYLOAD, "command list too long"));
        }
        for c in cmds {
            if let DrawCmd::DrawText { text, .. } = c
                && text.len() as u32 > self.limits.max_text_bytes
            {
                return Err((ERR_TEXT_RANGE, "text too long"));
            }
            // §7.5: DrawImage references must resolve at command-processing
            // time, atomically.
            if let DrawCmd::DrawImage { image_id, .. } = c
                && !self.state.shared.images.contains_key(image_id)
            {
                return Err((ERR_UNKNOWN_IMAGE, "DrawImage references unknown image"));
            }
        }
        Ok(())
    }

    fn cmd_create_element(
        &mut self,
        b: CreateElementBody,
        screen: Option<&dyn ScreenAnchor>,
    ) -> Result<Vec<u8>, (u16, &'static str)> {
        if !b.id.is_empty() && self.state.elements().contains_key(&b.id) {
            return Err((ERR_DUPLICATE_ID, "id in use"));
        }
        if self.state.elements().len() as u32 >= self.limits.max_elements {
            return Err((ERR_TOO_MANY_ELEMENTS, "element budget exhausted"));
        }
        self.validate_commands(&b.commands)?;

        // §9.4 — validate parent and depth before mutating state.
        if let Some(parent_id) = &b.parent {
            if !self.state.elements().contains_key(parent_id) {
                return Err((ERR_UNKNOWN_ELEMENT, "parent_id not found"));
            }
            // depth = parent's depth + 1
            let parent_depth = self.depth_of(parent_id);
            if parent_depth + 1 >= self.limits.max_nesting_depth as usize {
                return Err((ERR_MAX_NESTING_DEPTH, "would exceed max_nesting_depth"));
            }
        }

        let key = if b.id.is_empty() {
            self.state.current_mut().anonymous_key()
        } else {
            b.id.clone()
        };
        let id_field = if b.id.is_empty() { None } else { Some(b.id) };
        let seq = self.state.current_mut().next_seq();
        // Past every validation gate, so no early return can leave these
        // references taken on an element that was never inserted.
        self.retain_commands(&b.commands);

        // For top-level elements, anchor to scrollback. For children,
        // store origin verbatim (parent-relative).
        let (anchor, sub) = if b.parent.is_none() {
            self.anchor_from_origin(b.origin, &b.anchor, screen)
        } else {
            (0, 0.0)
        };
        let marker = tracked_marker(b.parent.is_none(), &b.anchor);

        self.state.elements_mut().insert(
            key.clone(),
            Element {
                jumps: None,
                id: id_field,
                commands: b.commands,
                parent: b.parent.clone(),
                children: Vec::new(),
                clip_size: b.size,
                transform: b.transform,
                anchor_line: anchor,
                sub_row: sub,
                marker,
                origin_x: b.origin.x,
                origin_y: b.origin.y,
                is_visible: b.is_visible,
                draw_order: b.draw_order,
                creation_seq: seq,
            },
        );

        // Register with parent's children list.
        if let Some(parent_id) = &b.parent
            && let Some(parent) = self.state.elements_mut().get_mut(parent_id)
        {
            parent.children.push(key);
        }

        Ok(Vec::new())
    }

    /// Walk the parent chain to compute an element's depth. Top-level
    /// elements return 0. Bounded by `max_nesting_depth` (so worst-case
    /// O(16)).
    fn depth_of(&self, id: &str) -> usize {
        let mut depth = 0usize;
        let mut cur = id.to_owned();
        while let Some(el) = self.state.elements().get(&cur) {
            match &el.parent {
                Some(p) => {
                    depth += 1;
                    cur = p.clone();
                }
                None => break,
            }
            if depth > self.limits.max_nesting_depth as usize {
                break; // safety against cycles (shouldn't be possible)
            }
        }
        depth
    }

    /// Resolve `origin.y` to an absolute scrollback line and a sub-row
    /// fraction (§5.2), under the requested anchoring mode (§9.4).
    ///
    /// All three modes share the same shape — pick a base row on the
    /// live screen, then offset by `floor(origin.y)` — and differ only
    /// in which row is the base. The sub-row fraction is the same in
    /// every mode, so a client can still place at half-cell precision.
    ///
    /// Cursor and marker modes need the live screen. Without one
    /// (`screen: None`, or a marker that matches nothing) they fall
    /// back to the viewport base rather than guessing: the element
    /// lands where a default-anchored one would, which is visibly
    /// wrong-but-sane instead of silently off by an unpredictable
    /// amount.
    ///
    /// The marker base may be negative — a marker row that has scrolled
    /// into scrollback still names its own line, and the whole point of
    /// resolving to an absolute line is that the answer does not depend
    /// on the row being on screen at the time. Anchoring above the live
    /// screen needs nothing else: an element there is one the viewport
    /// has already scrolled past, exactly as if it had been placed
    /// earlier and left behind.
    fn anchor_from_origin(
        &self,
        origin: Point,
        anchor: &OriginAnchor,
        screen: Option<&dyn ScreenAnchor>,
    ) -> (i64, f32) {
        let base_row: i64 = match (anchor, screen) {
            (OriginAnchor::Viewport, _) | (_, None) => 0,
            (OriginAnchor::Cursor, Some(s)) => i64::from(s.cursor_row()),
            (OriginAnchor::Marker(needle), Some(s)) => {
                s.last_row_offset_containing(needle).unwrap_or(0)
            }
        };
        let floor = origin.y.floor();
        (
            self.top_of_live_screen + base_row + floor as i64,
            origin.y - floor,
        )
    }

    fn cmd_delete_element(&mut self, id: &str) -> Result<Vec<u8>, (u16, &'static str)> {
        if id.is_empty() {
            return Err((ERR_BAD_PAYLOAD, "empty id"));
        }
        if !self.state.elements().contains_key(id) {
            return Err((ERR_UNKNOWN_ELEMENT, "id not found"));
        }
        // Detach from parent's children list, then cascade.
        let parent_key = self.state.elements().get(id).and_then(|e| e.parent.clone());
        if let Some(p) = parent_key
            && let Some(parent) = self.state.elements_mut().get_mut(&p)
        {
            parent.children.retain(|c| c != id);
        }
        self.delete_subtree(id);
        Ok(Vec::new())
    }

    /// §6.2 prefix form: delete every element on the current screen whose
    /// client id starts with `prefix`, each with its subtree.
    ///
    /// An empty prefix matches everything, anonymous elements included —
    /// the spelling that retired `ClearAll` (§6.7). A non-empty prefix can
    /// never match an anonymous element, which has no client id to compare
    /// (`Element::id` is `None`; its storage key is synthetic).
    ///
    /// Matching nothing is `Ok`, not `err_unknown_element`: prefix cleanup
    /// is meant to be idempotent so a client can send it on startup and on
    /// exit without tracking what it created.
    ///
    /// References unwind incrementally through `delete_subtree` rather
    /// than by `recompute_image_refs`, matching `cmd_delete_element`. Same
    /// net effect on the image table as the old wholesale recount, and it
    /// keeps `release_image`'s pinned guard (§8.2) in the path, so a
    /// `Manual`-retention image survives having its last drawer deleted.
    fn cmd_delete_elements_by_prefix(
        &mut self,
        prefix: &str,
    ) -> Result<Vec<u8>, (u16, &'static str)> {
        let matched: Vec<String> = self
            .state
            .elements()
            .iter()
            .filter(|(_, el)| {
                prefix.is_empty() || el.id.as_deref().is_some_and(|id| id.starts_with(prefix))
            })
            .map(|(key, _)| key.clone())
            .collect();
        for key in matched {
            // A match can be the child of a *non*-matching parent (say
            // `app.bar` under `app`, deleted by prefix `app.`), so detach
            // before cascading or the parent keeps a dangling child key.
            // Both the element and its parent may already be gone via an
            // earlier iteration's cascade — hence the `if let`s, and
            // `delete_subtree` returning early on a missing key.
            let parent_key = self.state.elements().get(&key).and_then(|e| e.parent.clone());
            if let Some(p) = parent_key
                && let Some(parent) = self.state.elements_mut().get_mut(&p)
            {
                parent.children.retain(|c| c != &key);
            }
            self.delete_subtree(&key);
        }
        Ok(Vec::new())
    }

    /// Remove `id` and all its descendants from the element table,
    /// releasing each one's image references as it goes. An image whose
    /// last reference disappears is dropped from the shared table and
    /// its GPU handle queued for deletion (§8).
    fn delete_subtree(&mut self, id: &str) {
        let el = match self.state.elements_mut().remove(id) {
            Some(e) => e,
            None => return,
        };
        self.release_commands(&el.commands);
        for child in el.children {
            self.delete_subtree(&child);
        }
    }

    // ---- image reference counting (§8) --------------------------------

    /// Image ids named by the `DrawImage` commands in `cmds`, with
    /// duplicates preserved — an element that draws the same image
    /// twice holds two references.
    fn image_ids_in(cmds: &[DrawCmd]) -> impl Iterator<Item = &str> {
        cmds.iter().filter_map(|c| match c {
            DrawCmd::DrawImage { image_id, .. } => Some(image_id.as_str()),
            _ => None,
        })
    }

    /// Take one reference on `id`. Unknown ids are ignored: command
    /// validation has already rejected those, and silently doing
    /// nothing is better than panicking on a path the renderer drives.
    fn retain_image(&mut self, id: &str) {
        if let Some(img) = self.state.shared.images.get_mut(id) {
            img.refs = img.refs.saturating_add(1);
            img.was_referenced = true;
        }
    }

    /// Release one reference on `id`, dropping the image when the last
    /// one goes. Never collects an image that has never been
    /// referenced — see [`UploadedImage::was_referenced`].
    fn release_image(&mut self, id: &str) {
        let Some(img) = self.state.shared.images.get_mut(id) else {
            return;
        };
        img.refs = img.refs.saturating_sub(1);
        // A pinned (client-managed, §8.2) image is never auto-collected —
        // only an explicit `DropImage` removes it.
        if img.refs == 0 && img.was_referenced && !img.pinned {
            self.drop_image_entry(id);
        }
    }

    fn retain_commands(&mut self, cmds: &[DrawCmd]) {
        let ids: Vec<String> = Self::image_ids_in(cmds).map(str::to_owned).collect();
        for id in ids {
            self.retain_image(&id);
        }
    }

    fn release_commands(&mut self, cmds: &[DrawCmd]) {
        let ids: Vec<String> = Self::image_ids_in(cmds).map(str::to_owned).collect();
        for id in ids {
            self.release_image(&id);
        }
    }

    /// Remove an image from the shared table and queue its GPU handle
    /// for deletion on the next frame.
    fn drop_image_entry(&mut self, id: &str) {
        if let Some(img) = self.state.shared.images.remove(id)
            && let Some(gpu) = img.gpu.get()
        {
            self.pending_image_deletes.push(gpu);
        }
    }

    /// Recount every image from scratch by walking both screens' element
    /// tables, then collect whatever is now unreferenced.
    ///
    /// Used for the bulk transitions where tracking deltas would be
    /// both fiddly and pointless: leaving the alt screen (which discards
    /// a whole element set) and snapshot restore (which replaces
    /// everything). Deletes — including the prefix form (§6.2), however
    /// many elements it takes — unwind incrementally instead, through
    /// `release_commands`. Those bulk transitions happen a handful of
    /// times per
    /// session, so an O(elements x commands) sweep is far cheaper than
    /// the risk of a leaked or double-released count. The hot paths —
    /// create, delete, update — stay incremental.
    fn recompute_image_refs(&mut self) {
        for img in self.state.shared.images.values_mut() {
            img.refs = 0;
        }
        let mut counts: HashMap<String, u32> = HashMap::new();
        let sets = [Some(&self.state.main), self.state.alt.as_ref()];
        for set in sets.into_iter().flatten() {
            for el in set.elements.values() {
                for id in Self::image_ids_in(&el.commands) {
                    *counts.entry(id.to_owned()).or_default() += 1;
                }
            }
        }
        for (id, n) in counts {
            if let Some(img) = self.state.shared.images.get_mut(&id) {
                img.refs = n;
                // Deliberately only ever set: an image that was
                // referenced in the past and is not now must stay
                // collectable.
                img.was_referenced = true;
            }
        }
        let dead: Vec<String> = self
            .state
            .shared
            .images
            .iter()
            // A pinned (client-managed, §8.2) image is never auto-collected,
            // same rule as `release_image` — otherwise a transition that
            // recomputes every image to zero refs (an alt-screen swap,
            // say) would drop a cache the client still intends to reuse.
            .filter(|(_, img)| img.refs == 0 && img.was_referenced && !img.pinned)
            .map(|(k, _)| k.clone())
            .collect();
        for id in dead {
            self.drop_image_entry(&id);
        }
    }

    fn cmd_update_commands(
        &mut self,
        b: UpdateCommandsBody,
    ) -> Result<Vec<u8>, (u16, &'static str)> {
        if !self.state.elements().contains_key(&b.id) {
            return Err((ERR_UNKNOWN_ELEMENT, "id not found"));
        }
        self.validate_commands(&b.commands)?;
        // Retain before releasing: an update that keeps drawing the same
        // image must not let the count touch zero in between, which
        // would collect the image out from under the new commands.
        self.retain_commands(&b.commands);
        let el = self.state.elements_mut().get_mut(&b.id).unwrap();
        el.jumps = None;
        let old = std::mem::replace(&mut el.commands, b.commands);
        self.release_commands(&old);
        Ok(Vec::new())
    }

    fn cmd_update_command(
        &mut self,
        b: UpdateCommandBody,
    ) -> Result<Vec<u8>, (u16, &'static str)> {
        // Validate without mutating, then commit (so an error leaves
        // state untouched per §4).
        {
            let el = self
                .state
                .elements()
                .get(&b.id)
                .ok_or((ERR_UNKNOWN_ELEMENT, "id not found"))?;
            if b.index >= el.commands.len() {
                return Err((ERR_COMMAND_INDEX, "index out of range"));
            }
        }
        if let DrawCmd::DrawText { text, .. } = &b.command
            && text.len() as u32 > self.limits.max_text_bytes
        {
            return Err((ERR_TEXT_RANGE, "text too long"));
        }
        if let DrawCmd::DrawImage { image_id, .. } = &b.command
            && !self.state.shared.images.contains_key(image_id)
        {
            return Err((ERR_UNKNOWN_IMAGE, "DrawImage references unknown image"));
        }
        // Retain-then-release, same reasoning as `cmd_update_commands`.
        self.retain_commands(std::slice::from_ref(&b.command));
        let el = self.state.elements_mut().get_mut(&b.id).unwrap();
        el.jumps = None;
        let old = std::mem::replace(&mut el.commands[b.index], b.command);
        self.release_commands(std::slice::from_ref(&old));
        Ok(Vec::new())
    }

    fn cmd_update_text(
        &mut self,
        b: UpdateTextBody,
    ) -> Result<Vec<u8>, (u16, &'static str)> {
        let max_text = self.limits.max_text_bytes as usize;
        let el = self
            .state
            .elements_mut()
            .get_mut(&b.id)
            .ok_or((ERR_UNKNOWN_ELEMENT, "id not found"))?;
        if b.command_index >= el.commands.len() {
            return Err((ERR_COMMAND_INDEX, "index out of range"));
        }
        let DrawCmd::DrawText { text, .. } = &mut el.commands[b.command_index] else {
            return Err((ERR_BAD_PAYLOAD, "command at index is not DrawText"));
        };
        match b.range {
            UpdateTextRange::Whole => {
                if b.replacement.len() > max_text {
                    return Err((ERR_TEXT_RANGE, "replacement exceeds max_text_bytes"));
                }
                *text = b.replacement;
            }
            UpdateTextRange::Range { start, end } => {
                if !(start <= end && end <= text.len()) {
                    return Err((ERR_TEXT_RANGE, "range out of bounds"));
                }
                if !text.is_char_boundary(start) || !text.is_char_boundary(end) {
                    return Err((ERR_TEXT_RANGE, "range not on char boundary"));
                }
                let new_len = text.len() - (end - start) + b.replacement.len();
                if new_len > max_text {
                    return Err((ERR_TEXT_RANGE, "result exceeds max_text_bytes"));
                }
                text.replace_range(start..end, &b.replacement);
            }
        }
        el.jumps = None;
        Ok(Vec::new())
    }

    fn cmd_update_origin(
        &mut self,
        id: &str,
        origin: Point,
        anchor: OriginAnchor,
        screen: Option<&dyn ScreenAnchor>,
    ) -> Result<Vec<u8>, (u16, &'static str)> {
        let is_top_level = self
            .state
            .elements()
            .get(id)
            .map(|e| e.parent.is_none())
            .ok_or((ERR_UNKNOWN_ELEMENT, "id not found"))?;
        // Re-anchor only for top-level elements (origin.y is
        // scrollback-relative); for children, origin is parent-relative
        // and stored verbatim.
        let (line, sub) = if is_top_level {
            self.anchor_from_origin(origin, &anchor, screen)
        } else {
            (0, 0.0)
        };
        let marker = tracked_marker(is_top_level, &anchor);
        let el = self.state.elements_mut().get_mut(id).unwrap();
        el.anchor_line = line;
        el.sub_row = sub;
        el.marker = marker;
        el.origin_x = origin.x;
        el.origin_y = origin.y;
        Ok(Vec::new())
    }

    fn cmd_update_visibility(
        &mut self,
        id: &str,
        is_visible: bool,
    ) -> Result<Vec<u8>, (u16, &'static str)> {
        let el = self
            .state
            .elements_mut()
            .get_mut(id)
            .ok_or((ERR_UNKNOWN_ELEMENT, "id not found"))?;
        el.is_visible = is_visible;
        Ok(Vec::new())
    }

    fn cmd_update_draw_order(
        &mut self,
        id: &str,
        draw_order: i32,
    ) -> Result<Vec<u8>, (u16, &'static str)> {
        let el = self
            .state
            .elements_mut()
            .get_mut(id)
            .ok_or((ERR_UNKNOWN_ELEMENT, "id not found"))?;
        el.draw_order = draw_order;
        Ok(Vec::new())
    }

    fn queue_envelope(&mut self, frames_buf: Vec<u8>) {
        let env = wrap_envelope(&frames_buf);
        self.pending_response_bytes.extend_from_slice(&env);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vge_protocol::codec::{stuff, Reader, Writer};

    // Engine-level contract behind vplay's "view an image, quit, view
    // another" flow: it reuses fixed image ids (`vplay-tex`, …) across
    // separate runs, sweeping its whole `vplay-` prefix on exit. Reusing
    // an id after that sweep — including across the alt-screen round trip
    // — must leave the second run's image present and drawable. (This
    // covers the host engine only; the GPU-texture side lives in the
    // `veter` renderer.)
    #[test]
    fn image_id_reused_across_drop_and_alt_screen_stays_drawable() {
        use vge_protocol::codec::{Point, Rect};
        use vge_protocol::command::{
            Command, CreateElementBody, DrawCmd, OriginAnchor, Retention, UploadImageBody,
        };
        use vge_protocol::encode::build_envelope as enc;
        use vge_protocol::frame::REQ_ID_NO_RESPONSE as NR;

        let upload = || Command::UploadImage(UploadImageBody {
            id: "vplay-tex".into(), encoding: 0x01, retention: Retention::Auto,
            width: 2, height: 2, total_bytes: 16, chunk_offset: 0, is_last: true,
            data: vec![255u8; 16],
        });
        let img_el = || Command::CreateElement(CreateElementBody {
            id: "vplay-img".into(),
            commands: vec![DrawCmd::DrawImage {
                target_rect: Rect { x: 0.0, y: 0.0, w: 2.0, h: 2.0 },
                image_id: "vplay-tex".into(), source_rect: None,
            }],
            origin: Point { x: 0.0, y: 0.0 }, is_visible: true, draw_order: 1,
            parent: None, size: None, transform: None, anchor: OriginAnchor::Viewport,
        });
        let exit = || enc(&[
            (Command::DeleteElement { id: "vplay-".into(), by_prefix: true }, NR),
            (Command::DropImage { id: "vplay-".into(), by_prefix: true }, NR),
        ]);

        let mut e = VgeEngine::new((9, 20), 1.0);
        let mut parser = vt100::Parser::new(20, 40, 100);
        e.after_vt100_process(&mut parser);

        let mut run = |e: &mut VgeEngine, parser: &mut vt100::Parser<_>| {
            // vplay startup: enter alt screen (its own flushed write).
            parser.process(b"\x1b[?1049h");
            e.after_vt100_process(parser);
            // then upload + create the image element.
            e.process_pty_chunk(&enc(&[(upload(), NR), (img_el(), NR)]));
        };

        // --- run 1 ---
        run(&mut e, &mut parser);
        assert!(e.state.shared.images.contains_key("vplay-tex"), "run1 uploaded");
        assert_eq!(e.state.elements().get("vplay-img").map(|el| el.commands.len()), Some(1));
        // exit: the two prefix sweeps (still on alt), then leave alt.
        e.process_pty_chunk(&exit());
        parser.process(b"\x1b[?1049l");
        e.after_vt100_process(&mut parser);
        assert!(!e.state.shared.images.contains_key("vplay-tex"), "run1 dropped its image");

        // --- run 2 (fresh vplay, same ids) ---
        run(&mut e, &mut parser);
        assert!(
            e.state.shared.images.contains_key("vplay-tex"),
            "run2 image must be present"
        );
        let el = e.state.elements().get("vplay-img").expect("run2 element exists");
        assert_eq!(el.commands.len(), 1, "run2 image element has its DrawImage");
    }

    fn build_envelope(frames_buf: &[u8]) -> Vec<u8> {
        // Mimics what a client would write to its PTY: ESC _ V G E ...
        // (uppercase marker) with the unstuffed payload byte-stuffed.
        let mut unstuffed = Vec::new();
        unstuffed.push(PROTOCOL_VERSION);
        unstuffed.extend_from_slice(&(frames_buf.len() as u32).to_le_bytes());
        unstuffed.extend_from_slice(frames_buf);

        let mut env = Vec::new();
        env.push(ESC);
        env.push(APC_OPEN);
        env.extend_from_slice(MARKER_C2T);
        stuff(&unstuffed, &mut env);
        env.push(ESC);
        env.push(ST_CLOSE);
        env
    }

    /// `DeleteElement` / `DropImage` body in prefix form (§6.2 / §8.2):
    /// the flags byte with `by_prefix` set, then the prefix. Empty
    /// matches everything.
    fn prefix_body(prefix: &str) -> Vec<u8> {
        let mut w = Writer::new();
        w.u8(vge_protocol::command::FLAG_BY_PREFIX);
        w.str(prefix);
        w.buf
    }

    fn append_command(buf: &mut Vec<u8>, frame_type: u8, request_id: u32, body: &[u8]) {
        buf.push(frame_type);
        buf.extend_from_slice(&request_id.to_le_bytes());
        buf.extend_from_slice(&(body.len() as u32).to_le_bytes());
        buf.extend_from_slice(body);
    }

    /// Manually unwrap a terminal-to-client envelope. The receive-path
    /// ApcStream only matches uppercase `VGE`, so we strip the
    /// `ESC _ vge` prefix and `ESC \` suffix by hand here.
    fn unwrap_t2c_envelope(env: &[u8]) -> Vec<u8> {
        unwrap_envelope(env, MARKER_T2C)
    }

    /// Like [`unwrap_t2c_envelope`] but for client-to-terminal envelopes
    /// (`ESC _ VGE`). `serialize_state` produces these — the snapshot is
    /// commands the receiving engine replays as a fresh client.
    fn unwrap_c2t_envelope(env: &[u8]) -> Vec<u8> {
        unwrap_envelope(env, MARKER_C2T)
    }

    fn unwrap_envelope(env: &[u8], marker: &[u8; 3]) -> Vec<u8> {
        assert!(env.len() >= 7);
        assert_eq!(&env[..2], &[ESC, APC_OPEN]);
        assert_eq!(&env[2..5], marker);
        assert_eq!(&env[env.len() - 2..], &[ESC, ST_CLOSE]);
        use vge_protocol::frame::{
            CR, ESC_MARK_CR, ESC_MARK_LF, ESC_MARK_TAB, ESC_MARK_TILDE,
            ESC_MARK_XON, ESC_MARK_XOFF, LF, TAB, TILDE, XOFF, XON,
        };
        let mut out = Vec::new();
        let mut i = 5;
        while i < env.len() - 2 {
            if env[i] == ESC && i + 1 < env.len() - 2 {
                let decoded = match env[i + 1] {
                    ESC => Some(ESC),
                    ESC_MARK_TILDE => Some(TILDE),
                    ESC_MARK_XON => Some(XON),
                    ESC_MARK_XOFF => Some(XOFF),
                    ESC_MARK_TAB => Some(TAB),
                    ESC_MARK_LF => Some(LF),
                    ESC_MARK_CR => Some(CR),
                    _ => None,
                };
                if let Some(b) = decoded {
                    out.push(b);
                    i += 2;
                    continue;
                }
            }
            out.push(env[i]);
            i += 1;
        }
        out
    }

    #[test]
    fn open_url_requires_a_fresh_gesture_in_this_engine() {
        let mut engine = VgeEngine::new((9, 20), 1.0);
        let url = "https://example.test/";
        let request = vge_protocol::encode::build_envelope(&[(
            vge_protocol::command::Command::OpenUrl { url: url.into() },
            REQ_ID_NO_RESPONSE,
        )]);
        engine.process_pty_chunk(&request);
        assert!(engine.take_open_url().is_none());
        engine.authorize_url("https://different.test/");
        engine.process_pty_chunk(&request);
        assert!(engine.take_open_url().is_none());
        engine.authorize_url(url);
        engine.process_pty_chunk(&request);
        assert_eq!(engine.take_open_url().as_deref(), Some(url));
        engine.process_pty_chunk(&request);
        assert!(engine.take_open_url().is_none());
        engine.authorize_url(url);
        engine.process_pty_chunk(&request);
        engine.restore_from_binary_snapshot(&engine.binary_snapshot()).unwrap();
        assert!(engine.take_open_url().is_none());
    }

    #[test]
    fn probe_response_envelope_shape() {
        let mut engine = VgeEngine::new((9, 20), 1.0);
        let mut frames = Vec::new();
        append_command(&mut frames, CMD_PROBE, 7, &[]);
        let env = build_envelope(&frames);

        let passthrough = engine.process_pty_chunk(&env);
        assert!(passthrough.is_empty(), "envelope should not leak to vt100");

        let response = engine.take_responses();
        assert!(!response.is_empty(), "probe must produce a response");

        let payload = unwrap_t2c_envelope(&response);
        let mut r = Reader::new(&payload);
        assert_eq!(r.u8().unwrap(), PROTOCOL_VERSION);
        let _payload_len = r.u32().unwrap();
        assert_eq!(r.u8().unwrap(), RSP_PROBE);
        assert_eq!(r.u32().unwrap(), 7); // request_id echoed
        let body_len = r.u32().unwrap() as usize;
        assert_eq!(body_len, 36);
        let probe = ProbeBody::decode(r.take(body_len).unwrap()).unwrap();
        assert_eq!(probe.max_jump_regions_per_element, vge_protocol::jump::MAX_JUMP_REGIONS);
    }

    #[test]
    fn auto_reply_commands_disabled_suppresses_responses() {
        // vsd disables command auto-reply on its session VGE
        // engine so the upstream real host (e.g. local veter) is the
        // sole responder. Envelopes must still be consumed (not
        // leaked to vt100) and state changes still applied — only
        // the response frames are suppressed.
        let mut engine = VgeEngine::new((9, 20), 1.0);
        engine.set_auto_reply_commands(false);

        // Probe — would normally produce a ProbeResponse.
        let mut frames = Vec::new();
        append_command(&mut frames, CMD_PROBE, 42, &[]);
        let env = build_envelope(&frames);
        let passthrough = engine.process_pty_chunk(&env);
        assert!(passthrough.is_empty(), "Probe envelope consumed");
        assert!(
            engine.take_responses().is_empty(),
            "no ProbeResponse should be queued with auto_reply_commands=false"
        );

        // UploadImage — would normally produce an RSP_OK. State must
        // still update (image gets stored) so future snapshot replay
        // is correct.
        let body = upload_raw_2x2("logo");
        let mut frames = Vec::new();
        append_command(&mut frames, CMD_UPLOAD_IMAGE, 7, &body);
        let env = build_envelope(&frames);
        let passthrough = engine.process_pty_chunk(&env);
        assert!(passthrough.is_empty(), "UploadImage envelope consumed");
        assert!(
            engine.take_responses().is_empty(),
            "no RSP_OK should be queued with auto_reply_commands=false"
        );
        // Sanity: state mirror was actually updated.
        assert!(
            engine.state.shared.images.contains_key("logo"),
            "image must be stored even when responses are suppressed"
        );
    }

    #[test]
    fn probe_body_fields() {
        let mut engine = VgeEngine::new((9, 20), 1.5);
        let mut frames = Vec::new();
        append_command(&mut frames, CMD_PROBE, 0, &[]);
        let env = build_envelope(&frames);
        engine.process_pty_chunk(&env);
        let response = engine.take_responses();
        let payload = unwrap_t2c_envelope(&response);

        // Skip header (u8 version + u4 length + u8 frame + u4 reqid + u4 body_len = 14 bytes)
        let body = &payload[14..];
        let mut r = Reader::new(body);
        assert_eq!(r.u16().unwrap(), 0); // protocol_version
        assert_eq!(r.u16().unwrap(), 9); // cell_w
        assert_eq!(r.u16().unwrap(), 20); // cell_h
        assert_eq!(r.f32().unwrap(), 1.5); // scale_factor
        assert_eq!(r.u32().unwrap(), 4096); // max_elements
        assert_eq!(r.u32().unwrap(), 4096); // max_commands_per_element
        assert_eq!(r.u32().unwrap(), 1_048_576); // max_text_bytes
        assert_eq!(r.u32().unwrap(), 256 * 1024 * 1024); // max_image_bytes
        assert_eq!(r.u32().unwrap(), 1024); // max_images
        assert_eq!(r.u8().unwrap(), 0b11); // supported_image_encodings (Raw|WebP)
    }

    #[test]
    fn create_then_delete_element() {
        let mut engine = VgeEngine::new((9, 20), 1.0);

        // Build a CreateElement body for id="rect", a single FillRectangles
        // command with a flat white rect, origin (5, 3), visible.
        let mut body = Writer::new();
        body.str("rect");
        body.varu(1); // n_commands
        body.u8(OP_FILL_RECTANGLES);
        body.u8(STYLE_FLAT);
        body.u8(COLOR_RGBA8888);
        body.u8(0xFF);
        body.u8(0xFF);
        body.u8(0xFF);
        body.u8(0xFF);
        body.varu(1); // n_rects
        body.f32(0.0);
        body.f32(0.0);
        body.f32(2.0);
        body.f32(1.0);
        body.f32(5.0); // origin.x
        body.f32(3.0); // origin.y
        body.u8(1); // is_visible
        for b in 0i32.to_le_bytes() {
            body.u8(b);
        }

        let mut frames = Vec::new();
        append_command(&mut frames, CMD_CREATE_ELEMENT, 1, &body.buf);
        engine.process_pty_chunk(&build_envelope(&frames));

        assert!(engine.state.elements().contains_key("rect"));
        let el = &engine.state.elements()["rect"];
        assert_eq!(el.anchor_line, 3); // top_of_live_screen=0 + floor(3.0)
        assert_eq!(el.origin_x, 5.0);
        assert!(el.is_visible);

        // Now delete it.
        let mut body = Writer::new();
        body.u8(0); // flags: exact id, not a prefix (§6.2/§8.2)
        body.str("rect");
        let mut frames = Vec::new();
        append_command(&mut frames, CMD_DELETE_ELEMENT, 2, &body.buf);
        let _ = engine.take_responses(); // discard previous OK
        engine.process_pty_chunk(&build_envelope(&frames));

        assert!(!engine.state.elements().contains_key("rect"));
        let response = engine.take_responses();
        let payload = unwrap_t2c_envelope(&response);
        let mut r = Reader::new(&payload);
        let _version = r.u8().unwrap();
        let _payload_len = r.u32().unwrap();
        assert_eq!(r.u8().unwrap(), RSP_OK);
        assert_eq!(r.u32().unwrap(), 2); // request_id echoed
        assert_eq!(r.u32().unwrap(), 0); // empty body
    }

    #[test]
    fn duplicate_id_returns_err() {
        let mut engine = VgeEngine::new((9, 20), 1.0);
        let mut body = Writer::new();
        body.str("dup");
        body.varu(0); // 0 commands
        body.f32(0.0);
        body.f32(0.0);
        body.u8(1);
        for b in 0i32.to_le_bytes() {
            body.u8(b);
        }
        let mut frames = Vec::new();
        append_command(&mut frames, CMD_CREATE_ELEMENT, 1, &body.buf);
        append_command(&mut frames, CMD_CREATE_ELEMENT, 2, &body.buf);
        engine.process_pty_chunk(&build_envelope(&frames));

        let response = engine.take_responses();
        let payload = unwrap_t2c_envelope(&response);
        // Skip envelope header.
        let mut r = Reader::new(&payload);
        let _version = r.u8().unwrap();
        let _payload_len = r.u32().unwrap();

        // First frame: Ok for request_id 1.
        assert_eq!(r.u8().unwrap(), RSP_OK);
        assert_eq!(r.u32().unwrap(), 1);
        let body_len = r.u32().unwrap() as usize;
        let _ = r.take(body_len).unwrap();

        // Second frame: Err for request_id 2.
        assert_eq!(r.u8().unwrap(), RSP_ERR);
        assert_eq!(r.u32().unwrap(), 2);
        let body_len = r.u32().unwrap() as usize;
        let err_body = r.take(body_len).unwrap();
        let mut er = Reader::new(err_body);
        assert_eq!(er.u16().unwrap(), ERR_DUPLICATE_ID);
    }

    #[test]
    fn set_global_style_upserts() {
        let mut engine = VgeEngine::new((9, 20), 1.0);

        // Two SetGlobalStyle frames with the same ID — second wins.
        let mut body1 = Writer::new();
        body1.str("accent");
        body1.u8(STYLE_FLAT);
        body1.u8(COLOR_RGBA8888);
        body1.u8(0xFF);
        body1.u8(0x00);
        body1.u8(0x00);
        body1.u8(0xFF);

        let mut body2 = Writer::new();
        body2.str("accent");
        body2.u8(STYLE_FLAT);
        body2.u8(COLOR_RGBA8888);
        body2.u8(0x00);
        body2.u8(0xFF);
        body2.u8(0x00);
        body2.u8(0xFF);

        let mut frames = Vec::new();
        append_command(&mut frames, CMD_SET_GLOBAL_STYLE, 1, &body1.buf);
        append_command(&mut frames, CMD_SET_GLOBAL_STYLE, 2, &body2.buf);
        engine.process_pty_chunk(&build_envelope(&frames));

        assert_eq!(engine.state.shared.styles.len(), 1);
        let s = engine.state.shared.styles.get("accent").unwrap();
        match s {
            command::ConcreteStyle::Flat(c) => {
                assert!((c.g - 1.0).abs() < 1e-3, "second set should win (green)");
            }
            _ => panic!("wrong concrete style kind"),
        }
    }

    /// Red / green / blue accents, each with the same text (`r = 0.7`,
    /// the value the theme-colour test expects at `host.text.on_accent`).
    fn palette_rgb() -> HostThemePalette {
        let c = |r, g, b| command::Color { r, g, b, a: 1.0 };
        let slot = |fill| HostSwatch {
            name: String::new(),
            fill,
            text: c(0.7, 0.0, 0.0),
        };
        HostThemePalette {
            accents: vec![
                slot(c(1.0, 0.0, 0.0)),
                slot(c(0.0, 1.0, 0.0)),
                slot(c(0.0, 0.0, 1.0)),
            ],
            swatches: Vec::new(),
            colors: None,
            style: String::new(),
            style_options: Vec::new(),
        }
    }

    /// A theme's named swatches are seeded with their text beside them,
    /// and a name that could not be told apart from the `.text` suffix
    /// is left out rather than published half-addressable.
    #[test]
    fn seed_host_styles_publishes_named_swatches() {
        let c = |r, g, b| command::Color { r, g, b, a: 1.0 };
        let palette = HostThemePalette {
            swatches: vec![
                HostSwatch { name: "orange".into(), fill: c(1.0, 0.5, 0.0), text: c(0.1, 0.1, 0.1) },
                HostSwatch { name: "a.text".into(), fill: c(0.0, 0.0, 0.0), text: c(0.0, 0.0, 0.0) },
            ],
            ..palette_rgb()
        };
        let mut engine = VgeEngine::new((9, 20), 1.0);
        engine.seed_host_styles(palette, 0);
        let styles = &engine.state.shared.styles;
        assert!((flat_g(styles, "host.swatch.orange") - 0.5).abs() < 1e-3);
        assert!((flat_g(styles, "host.swatch.orange.text") - 0.1).abs() < 1e-3);
        assert!(!styles.contains_key("host.swatch.a.text"));
    }

    /// What the probe reports starts the accent list at the reader's own
    /// depth, and reading it back makes that slot 1 — so a daemon that
    /// adopts it rotates onward from the accent its client was shown.
    #[test]
    fn the_wire_palette_rotates_to_the_readers_depth() {
        let wire = palette_rgb().to_wire(1).unwrap();
        assert_eq!(wire.accent, [0, 255, 0, 255]);
        let back = HostThemePalette::from_wire(&wire);
        let greens: Vec<f32> = back.accents.iter().map(|a| a.fill.g).collect();
        assert_eq!(greens, [1.0, 0.0, 0.0]);
        assert_eq!(back.accents[1].fill.b, 1.0, "then blue, as at depth 2");
    }

    fn flat_g(styles: &HashMap<String, ConcreteStyle>, id: &str) -> f32 {
        match styles.get(id).unwrap_or_else(|| panic!("missing {id}")) {
            ConcreteStyle::Flat(c) => c.g,
            _ => panic!("{id} not flat"),
        }
    }

    #[test]
    fn set_global_style_rejects_host_namespace() {
        let mut engine = VgeEngine::new((9, 20), 1.0);
        let body = set_global_style_flat("host.accent", 0x11, 0x22, 0x33, 0xFF);
        let mut frames = Vec::new();
        append_command(&mut frames, CMD_SET_GLOBAL_STYLE, 7, &body);
        engine.process_pty_chunk(&build_envelope(&frames));

        let payload = unwrap_t2c_envelope(&engine.take_responses());
        let mut r = Reader::new(&payload);
        let _ = r.u8();
        let _ = r.u32();
        assert_eq!(r.u8().unwrap(), RSP_ERR);
        assert_eq!(r.u32().unwrap(), 7);
        let body_len = r.u32().unwrap() as usize;
        let err_body = r.take(body_len).unwrap();
        assert_eq!(Reader::new(err_body).u16().unwrap(), ERR_RESERVED_STYLE_ID);
        // Table untouched.
        assert!(!engine.state.shared.styles.contains_key("host.accent"));
    }

    #[test]
    fn seed_host_styles_keys_accent_on_depth() {
        // Depth 1 → `host.accent` rotates to slot 1 (green); the numbered
        // slots are fixed regardless of depth.
        let mut engine = VgeEngine::new((9, 20), 1.0);
        engine.seed_host_styles(palette_rgb(), 1);
        let styles = &engine.state.shared.styles;
        assert!((flat_g(styles, "host.accent") - 1.0).abs() < 1e-3);
        assert!((flat_g(styles, "host.accent.1") - 0.0).abs() < 1e-3);
        assert!((flat_g(styles, "host.accent.2") - 1.0).abs() < 1e-3);
        assert!((flat_g(styles, "host.accent.3") - 0.0).abs() < 1e-3);
    }

    #[test]
    fn seed_host_styles_reinjected_after_ris() {
        let mut engine = VgeEngine::new((9, 20), 1.0);
        engine.seed_host_styles(palette_rgb(), 0);
        assert!(engine.state.shared.styles.contains_key("host.accent"));
        // RIS wipes the table; the host re-seeds its reserved entries.
        engine.process_pty_chunk(b"\x1bc");
        assert!((flat_g(&engine.state.shared.styles, "host.accent") - 0.0).abs() < 1e-3);
        assert!(engine.state.shared.styles.contains_key("host.accent.3"));
    }

    #[test]
    fn seed_host_styles_reapplied_after_snapshot_restore() {
        // A VSS snapshot carries the sender's style table, and the
        // sender may be a daemon that paints nothing and so has no
        // palette. `host.*` belongs to whoever renders: the restore
        // must not leave the renderer's seed overwritten.
        let donor = VgeEngine::new((9, 20), 1.0);
        let bytes = donor.binary_snapshot();
        let mut engine = VgeEngine::new((9, 20), 1.0);
        engine.seed_host_styles(palette_rgb(), 1);
        engine.restore_from_binary_snapshot(&bytes).expect("restore");
        // Depth 1 → slot 1 (green), same as before the restore.
        assert!((flat_g(&engine.state.shared.styles, "host.accent") - 1.0).abs() < 1e-3);
        assert!(engine.state.shared.styles.contains_key("host.accent.3"));
    }

    /// The eight non-accent ids ride the same seed, so everything that
    /// re-applies the accents — RIS, DECSTR, a snapshot restore —
    /// re-applies these too, and none of them rotate with depth.
    #[test]
    fn seed_host_styles_publishes_the_theme_colours_too() {
        let c = |r, g, b| command::Color { r, g, b, a: 1.0 };
        let palette = HostThemePalette {
            colors: Some(HostThemeColors {
                bg: c(0.1, 0.0, 0.0),
                fg: c(0.2, 0.0, 0.0),
                surface: c(0.3, 0.0, 0.0),
                surface_inset: c(0.4, 0.0, 0.0),
                text: c(0.5, 0.0, 0.0),
                text_dim: c(0.6, 0.0, 0.0),
                text_on_accent: c(0.7, 0.0, 0.0),
                warn: c(0.8, 0.0, 0.0),
            }),
            ..palette_rgb()
        };
        let flat_r = |styles: &HashMap<String, ConcreteStyle>, id: &str| match styles
            .get(id)
            .unwrap_or_else(|| panic!("missing {id}"))
        {
            ConcreteStyle::Flat(c) => c.r,
            _ => panic!("{id} not flat"),
        };

        for depth in [0, 1, 2] {
            let mut engine = VgeEngine::new((9, 20), 1.0);
            engine.seed_host_styles(palette.clone(), depth);
            for (i, id) in HostThemeColors::IDS.iter().enumerate() {
                let want = 0.1 * (i + 1) as f32;
                assert!(
                    (flat_r(&engine.state.shared.styles, id) - want).abs() < 1e-3,
                    "{id} at depth {depth}"
                );
            }
            // RIS wipes the table; these come back with the accents.
            engine.process_pty_chunk(b"\x1bc");
            assert!(
                (flat_r(&engine.state.shared.styles, "host.surface") - 0.3).abs() < 1e-3
            );
        }
    }

    /// A host that publishes accents and no theme colours themes
    /// styles all the same — the accent is the half a client cannot do
    /// without, and the rest is additive.
    #[test]
    fn accents_without_theme_colours_still_seed() {
        let mut engine = VgeEngine::new((9, 20), 1.0);
        engine.seed_host_styles(palette_rgb(), 0);
        assert!(engine.state.shared.styles.contains_key("host.accent"));
        for id in HostThemeColors::IDS {
            assert!(!engine.state.shared.styles.contains_key(id), "{id}");
        }
    }

    /// The probe's wire order and the id list must not drift apart —
    /// they are two views of the same eight colours.
    #[test]
    fn theme_colours_round_trip_through_the_probe_encoding() {
        let c = |r, g, b| command::Color { r, g, b, a: 1.0 };
        let colors = HostThemeColors {
            bg: c(1.0, 0.0, 0.0),
            fg: c(0.0, 1.0, 0.0),
            surface: c(0.0, 0.0, 1.0),
            surface_inset: c(1.0, 1.0, 0.0),
            text: c(0.0, 1.0, 1.0),
            text_dim: c(1.0, 0.0, 1.0),
            text_on_accent: c(1.0, 1.0, 1.0),
            warn: c(0.5, 0.5, 0.5),
        };
        let back = HostThemeColors::from_rgba8(colors.to_rgba8());
        assert_eq!(back.to_rgba8(), colors.to_rgba8());
        assert_eq!(HostThemeColors::IDS.len(), colors.as_array().len());
    }

    #[test]
    fn empty_palette_seeds_nothing() {
        let mut engine = VgeEngine::new((9, 20), 1.0);
        engine.seed_host_styles(HostThemePalette::default(), 0);
        assert!(engine.state.shared.styles.is_empty());
    }

    #[test]
    fn create_element_with_unknown_style_ref_succeeds() {
        // Element with Style::Ref to a missing global ID must still be
        // created — it'll render magenta but the protocol path is fine.
        let mut engine = VgeEngine::new((9, 20), 1.0);
        let mut body = Writer::new();
        body.str("widget");
        body.varu(1); // 1 command
        body.u8(OP_FILL_RECTANGLES);
        body.u8(STYLE_REF);
        body.str("does-not-exist");
        body.varu(1);
        body.f32(0.0);
        body.f32(0.0);
        body.f32(1.0);
        body.f32(1.0);
        body.f32(0.0);
        body.f32(0.0);
        body.u8(1);
        for b in 0i32.to_le_bytes() {
            body.u8(b);
        }
        let mut frames = Vec::new();
        append_command(&mut frames, CMD_CREATE_ELEMENT, 1, &body.buf);
        engine.process_pty_chunk(&build_envelope(&frames));

        assert!(engine.state.elements().contains_key("widget"));
    }

    #[test]
    fn unknown_command_returns_err_keeps_state() {
        let mut engine = VgeEngine::new((9, 20), 1.0);
        let mut frames = Vec::new();
        append_command(&mut frames, 0x99, 5, &[]);
        engine.process_pty_chunk(&build_envelope(&frames));
        let response = engine.take_responses();
        let payload = unwrap_t2c_envelope(&response);
        let mut r = Reader::new(&payload);
        let _ = r.u8();
        let _ = r.u32();
        assert_eq!(r.u8().unwrap(), RSP_ERR);
        assert_eq!(r.u32().unwrap(), 5);
        let body_len = r.u32().unwrap() as usize;
        let err_body = r.take(body_len).unwrap();
        let mut er = Reader::new(err_body);
        assert_eq!(er.u16().unwrap(), ERR_UNKNOWN_COMMAND);
        assert!(engine.state.elements().is_empty());
    }

    /// Build an `UploadImage` body for a 2x2 RGBA8 raw image (red,
    /// green, blue, white). Single-chunk form: offset=0, is_last=true,
    /// total_bytes = payload length.
    fn upload_raw_2x2(id: &str) -> Vec<u8> {
        let pixels: [u8; 16] = [
            0xFF, 0x00, 0x00, 0xFF, 0x00, 0xFF, 0x00, 0xFF, 0x00, 0x00, 0xFF, 0xFF, 0xFF, 0xFF,
            0xFF, 0xFF,
        ];
        let mut w = Writer::new();
        w.str(id);
        w.u8(0x01); // encoding Raw
        w.u32(2); // width
        w.u32(2); // height
        w.u32(pixels.len() as u32); // total_bytes
        w.u32(0); // chunk_offset
        w.bool(true); // is_last
        w.u8(0); // retention: Auto (§8.2)
        w.bytes(&pixels);
        w.buf
    }

    #[test]
    fn upload_raw_succeeds() {
        let mut engine = VgeEngine::new((9, 20), 1.0);
        let body = upload_raw_2x2("logo");
        let mut frames = Vec::new();
        append_command(&mut frames, CMD_UPLOAD_IMAGE, 1, &body);
        engine.process_pty_chunk(&build_envelope(&frames));

        assert_eq!(engine.state.shared.images.len(), 1);
        let img = engine.state.shared.images.get("logo").unwrap();
        assert_eq!(img.width, 2);
        assert_eq!(img.height, 2);
        assert_eq!(img.pixels.len(), 4);
    }

    #[test]
    fn upload_raw_byte_count_mismatch_rejected() {
        let mut engine = VgeEngine::new((9, 20), 1.0);
        // Announce 4x4 (64 bytes) but send only 16. is_last on this
        // first-and-only chunk means the host hits the
        // bytes_received < total_bytes finalization check.
        let mut w = Writer::new();
        w.str("bad");
        w.u8(0x01);
        w.u32(4);
        w.u32(4);
        w.u32(64); // total_bytes
        w.u32(0);
        w.bool(true); // is_last with not enough data
        w.u8(0); // retention: Auto (§8.2)
        w.bytes(&[0u8; 16]);
        let mut frames = Vec::new();
        append_command(&mut frames, CMD_UPLOAD_IMAGE, 1, &w.buf);
        engine.process_pty_chunk(&build_envelope(&frames));

        assert!(engine.state.shared.images.is_empty());
        let response = engine.take_responses();
        let payload = unwrap_t2c_envelope(&response);
        let mut r = Reader::new(&payload);
        let _ = r.u8();
        let _ = r.u32();
        assert_eq!(r.u8().unwrap(), RSP_ERR);
        let _ = r.u32();
        let body_len = r.u32().unwrap() as usize;
        let err_body = r.take(body_len).unwrap();
        let mut er = Reader::new(err_body);
        assert_eq!(er.u16().unwrap(), ERR_BAD_PAYLOAD);
    }

    #[test]
    fn upload_image_unknown_encoding_rejected() {
        let mut engine = VgeEngine::new((9, 20), 1.0);
        let mut w = Writer::new();
        w.str("x");
        w.u8(0x99); // unknown encoding
        w.u32(1);
        w.u32(1);
        w.u32(4);
        w.u32(0);
        w.bool(true);
        w.u8(0); // retention: Auto (§8.2)
        w.bytes(&[0u8; 4]);
        let mut frames = Vec::new();
        append_command(&mut frames, CMD_UPLOAD_IMAGE, 1, &w.buf);
        engine.process_pty_chunk(&build_envelope(&frames));
        assert!(engine.state.shared.images.is_empty());
    }

    #[test]
    fn upload_duplicate_id_rejected() {
        let mut engine = VgeEngine::new((9, 20), 1.0);
        let body = upload_raw_2x2("dup");
        let mut frames = Vec::new();
        append_command(&mut frames, CMD_UPLOAD_IMAGE, 1, &body);
        append_command(&mut frames, CMD_UPLOAD_IMAGE, 2, &body);
        engine.process_pty_chunk(&build_envelope(&frames));

        assert_eq!(engine.state.shared.images.len(), 1);
        let response = engine.take_responses();
        let payload = unwrap_t2c_envelope(&response);
        let mut r = Reader::new(&payload);
        let _ = r.u8();
        let _ = r.u32();
        // Frame 1: ChunkAck (UploadImage uses the chunked-upload
        // response frame, even for single-chunk uploads).
        assert_eq!(r.u8().unwrap(), RSP_CHUNK_ACK);
        let _ = r.u32();
        let n1 = r.u32().unwrap() as usize;
        let _ = r.take(n1).unwrap();
        // Frame 2: Err(ERR_DUPLICATE_IMAGE_ID).
        assert_eq!(r.u8().unwrap(), RSP_ERR);
        let _ = r.u32();
        let body_len = r.u32().unwrap() as usize;
        let err_body = r.take(body_len).unwrap();
        let mut er = Reader::new(err_body);
        assert_eq!(er.u16().unwrap(), ERR_DUPLICATE_IMAGE_ID);
    }

    /// Build one UploadImage chunk envelope body (just the command body
    /// — caller still wraps with append_command).
    fn upload_chunk_body(
        id: &str,
        encoding: u8,
        width: u32,
        height: u32,
        total_bytes: u32,
        chunk_offset: u32,
        is_last: bool,
        data: &[u8],
    ) -> Vec<u8> {
        let mut w = Writer::new();
        w.str(id);
        w.u8(encoding);
        w.u32(width);
        w.u32(height);
        w.u32(total_bytes);
        w.u32(chunk_offset);
        w.bool(is_last);
        w.u8(0); // retention: Auto (§8.2)
        w.bytes(data);
        w.buf
    }

    #[test]
    fn upload_chunked_finalizes_on_last() {
        let mut engine = VgeEngine::new((9, 20), 1.0);
        // 2x2 image (16 bytes) split into two 8-byte chunks.
        let pixels: [u8; 16] = [
            0xFF, 0x00, 0x00, 0xFF, 0x00, 0xFF, 0x00, 0xFF, 0x00, 0x00, 0xFF, 0xFF, 0xFF, 0xFF,
            0xFF, 0xFF,
        ];
        let chunk_a = upload_chunk_body("stream", 0x01, 2, 2, 16, 0, false, &pixels[..8]);
        let chunk_b = upload_chunk_body("stream", 0x01, 2, 2, 16, 8, true, &pixels[8..]);

        let mut frames = Vec::new();
        append_command(&mut frames, CMD_UPLOAD_IMAGE, 1, &chunk_a);
        append_command(&mut frames, CMD_UPLOAD_IMAGE, 2, &chunk_b);
        engine.process_pty_chunk(&build_envelope(&frames));

        // Image is only registered after the last chunk.
        assert_eq!(engine.state.shared.images.len(), 1);
        let img = engine.state.shared.images.get("stream").unwrap();
        assert_eq!(img.source_data.as_slice(), &pixels);
        // No leftover pending entry.
        assert!(engine.pending_uploads.is_empty());

        // Both frames produced a ChunkAck with the cumulative byte
        // count for this id.
        let response = engine.take_responses();
        let payload = unwrap_t2c_envelope(&response);
        let mut r = Reader::new(&payload);
        let _ = r.u8(); // protocol_version
        let _ = r.u32(); // payload_length
        for expected_bytes in [8u32, 16u32] {
            assert_eq!(r.u8().unwrap(), RSP_CHUNK_ACK);
            let _ = r.u32(); // request_id
            let body_len = r.u32().unwrap() as usize;
            let body = r.take(body_len).unwrap();
            let mut br = Reader::new(body);
            assert_eq!(br.string().unwrap(), "stream");
            assert_eq!(br.u32().unwrap(), expected_bytes);
        }
    }

    #[test]
    fn drop_image_aborts_in_progress_upload() {
        let mut engine = VgeEngine::new((9, 20), 1.0);
        // Start a chunked upload but never finish it, then DropImage it
        // (§8.2: abort). The slot is released and the id is reusable.
        let chunk_a = upload_chunk_body("part", 0x01, 2, 2, 16, 0, false, &[0u8; 8]);
        let mut drop_body = Writer::new();
        drop_body.u8(0); // flags: exact id, not a prefix (§6.2/§8.2)
        drop_body.str("part");
        let restart = upload_raw_2x2("part");

        let mut frames = Vec::new();
        append_command(&mut frames, CMD_UPLOAD_IMAGE, 1, &chunk_a);
        append_command(&mut frames, CMD_DROP_IMAGE, 2, &drop_body.buf);
        append_command(&mut frames, CMD_UPLOAD_IMAGE, 3, &restart);
        engine.process_pty_chunk(&build_envelope(&frames));

        // The abandoned slot is gone and the fresh single-shot upload
        // under the same id finalized.
        assert!(engine.pending_uploads.is_empty());
        assert!(engine.state.shared.images.contains_key("part"));

        // Responses: ChunkAck, Ok (drop), ChunkAck — no errors.
        let response = engine.take_responses();
        let payload = unwrap_t2c_envelope(&response);
        let mut r = Reader::new(&payload);
        let _ = r.u8();
        let _ = r.u32();
        for expected in [RSP_CHUNK_ACK, RSP_OK, RSP_CHUNK_ACK] {
            assert_eq!(r.u8().unwrap(), expected);
            let _ = r.u32();
            let body_len = r.u32().unwrap() as usize;
            let _ = r.take(body_len).unwrap();
        }
    }

    #[test]
    fn upload_chunked_out_of_order_rejected() {
        let mut engine = VgeEngine::new((9, 20), 1.0);
        // First chunk arrives, second chunk lies about its offset.
        let chunk_a = upload_chunk_body("oo", 0x01, 2, 2, 16, 0, false, &[0u8; 8]);
        let chunk_b = upload_chunk_body("oo", 0x01, 2, 2, 16, 12, true, &[0u8; 4]);

        let mut frames = Vec::new();
        append_command(&mut frames, CMD_UPLOAD_IMAGE, 1, &chunk_a);
        append_command(&mut frames, CMD_UPLOAD_IMAGE, 2, &chunk_b);
        engine.process_pty_chunk(&build_envelope(&frames));

        // Pending entry was dropped by the failing second chunk; no
        // image was registered.
        assert!(engine.state.shared.images.is_empty());
        assert!(engine.pending_uploads.is_empty());
    }

    #[test]
    fn drop_image_removes_from_table() {
        let mut engine = VgeEngine::new((9, 20), 1.0);
        let body = upload_raw_2x2("logo");
        let mut frames = Vec::new();
        append_command(&mut frames, CMD_UPLOAD_IMAGE, 1, &body);
        let mut drop_body = Writer::new();
        drop_body.u8(0); // flags: exact id, not a prefix (§6.2/§8.2)
        drop_body.str("logo");
        append_command(&mut frames, CMD_DROP_IMAGE, 2, &drop_body.buf);
        engine.process_pty_chunk(&build_envelope(&frames));
        assert!(engine.state.shared.images.is_empty());
    }

    #[test]
    fn drop_unknown_image_errors() {
        let mut engine = VgeEngine::new((9, 20), 1.0);
        let mut w = Writer::new();
        w.u8(0); // flags: exact id, not a prefix (§6.2/§8.2)
        w.str("nope");
        let mut frames = Vec::new();
        append_command(&mut frames, CMD_DROP_IMAGE, 1, &w.buf);
        engine.process_pty_chunk(&build_envelope(&frames));
        let response = engine.take_responses();
        let payload = unwrap_t2c_envelope(&response);
        let mut r = Reader::new(&payload);
        let _ = r.u8();
        let _ = r.u32();
        assert_eq!(r.u8().unwrap(), RSP_ERR);
        let _ = r.u32();
        let body_len = r.u32().unwrap() as usize;
        let err_body = r.take(body_len).unwrap();
        let mut er = Reader::new(err_body);
        assert_eq!(er.u16().unwrap(), ERR_UNKNOWN_IMAGE);
    }

    /// Build a `CreateElement` body containing a single DrawImage that
    /// references `image_id`.
    fn create_element_with_draw_image(elem_id: &str, image_id: &str) -> Vec<u8> {
        let mut w = Writer::new();
        w.str(elem_id);
        w.varu(1); // 1 command
        w.u8(OP_DRAW_IMAGE);
        // target_rect (0,0,4,2)
        w.f32(0.0);
        w.f32(0.0);
        w.f32(4.0);
        w.f32(2.0);
        w.str(image_id);
        w.u8(0); // source_rect flag: 0 = whole image (§7.5)
        // origin
        w.f32(0.0);
        w.f32(0.0);
        // is_visible
        w.u8(1);
        // draw_order
        for b in 0i32.to_le_bytes() {
            w.u8(b);
        }
        w.buf
    }

    #[test]
    fn create_element_referencing_known_image_succeeds() {
        let mut engine = VgeEngine::new((9, 20), 1.0);
        let upload = upload_raw_2x2("logo");
        let create = create_element_with_draw_image("widget", "logo");
        let mut frames = Vec::new();
        append_command(&mut frames, CMD_UPLOAD_IMAGE, 1, &upload);
        append_command(&mut frames, CMD_CREATE_ELEMENT, 2, &create);
        engine.process_pty_chunk(&build_envelope(&frames));
        assert!(engine.state.elements().contains_key("widget"));
    }

    #[test]
    fn create_element_with_unknown_image_atomically_fails() {
        let mut engine = VgeEngine::new((9, 20), 1.0);
        let create = create_element_with_draw_image("widget", "missing");
        let mut frames = Vec::new();
        append_command(&mut frames, CMD_CREATE_ELEMENT, 1, &create);
        engine.process_pty_chunk(&build_envelope(&frames));
        // Atomic failure: no element added.
        assert!(engine.state.elements().is_empty());
        let response = engine.take_responses();
        let payload = unwrap_t2c_envelope(&response);
        let mut r = Reader::new(&payload);
        let _ = r.u8();
        let _ = r.u32();
        assert_eq!(r.u8().unwrap(), RSP_ERR);
        let _ = r.u32();
        let body_len = r.u32().unwrap() as usize;
        let err_body = r.take(body_len).unwrap();
        let mut er = Reader::new(err_body);
        assert_eq!(er.u16().unwrap(), ERR_UNKNOWN_IMAGE);
    }

    #[test]
    fn update_image_swaps_id() {
        let mut engine = VgeEngine::new((9, 20), 1.0);
        let upload_a = upload_raw_2x2("a");
        let upload_b = upload_raw_2x2("b");
        let create = create_element_with_draw_image("widget", "a");
        let mut frames = Vec::new();
        append_command(&mut frames, CMD_UPLOAD_IMAGE, 1, &upload_a);
        append_command(&mut frames, CMD_UPLOAD_IMAGE, 2, &upload_b);
        append_command(&mut frames, CMD_CREATE_ELEMENT, 3, &create);
        // UpdateImage to point at "b" instead.
        let mut upd = Writer::new();
        upd.str("widget");
        upd.varu(0); // command_index
        upd.str("b");
        append_command(&mut frames, CMD_UPDATE_IMAGE, 4, &upd.buf);
        engine.process_pty_chunk(&build_envelope(&frames));

        let el = engine.state.elements().get("widget").unwrap();
        match &el.commands[0] {
            command::DrawCmd::DrawImage { image_id, .. } => assert_eq!(image_id, "b"),
            _ => panic!("expected DrawImage"),
        }
    }

    #[test]
    fn update_image_to_missing_image_errors() {
        let mut engine = VgeEngine::new((9, 20), 1.0);
        let upload = upload_raw_2x2("a");
        let create = create_element_with_draw_image("widget", "a");
        let mut frames = Vec::new();
        append_command(&mut frames, CMD_UPLOAD_IMAGE, 1, &upload);
        append_command(&mut frames, CMD_CREATE_ELEMENT, 2, &create);
        let mut upd = Writer::new();
        upd.str("widget");
        upd.varu(0);
        upd.str("nonexistent");
        append_command(&mut frames, CMD_UPDATE_IMAGE, 3, &upd.buf);
        engine.process_pty_chunk(&build_envelope(&frames));

        // Element still references the original.
        let el = engine.state.elements().get("widget").unwrap();
        match &el.commands[0] {
            command::DrawCmd::DrawImage { image_id, .. } => assert_eq!(image_id, "a"),
            _ => panic!("expected DrawImage"),
        }
    }

    #[test]
    fn drop_image_in_use_keeps_element() {
        let mut engine = VgeEngine::new((9, 20), 1.0);
        let upload = upload_raw_2x2("logo");
        let create = create_element_with_draw_image("widget", "logo");
        let mut frames = Vec::new();
        append_command(&mut frames, CMD_UPLOAD_IMAGE, 1, &upload);
        append_command(&mut frames, CMD_CREATE_ELEMENT, 2, &create);
        let mut drop_body = Writer::new();
        drop_body.u8(0); // flags: exact id, not a prefix (§6.2/§8.2)
        drop_body.str("logo");
        append_command(&mut frames, CMD_DROP_IMAGE, 3, &drop_body.buf);
        engine.process_pty_chunk(&build_envelope(&frames));
        // Element still exists, but image table entry is gone.
        // Render-time fallback to magenta is GUI-only and not asserted here.
        assert!(engine.state.elements().contains_key("widget"));
        assert!(!engine.state.shared.images.contains_key("logo"));
    }

    /// Build a v2-layout `CreateElement` body with `extra_flags`.
    /// `parent` and `size` are the optional pieces; pass None to skip.
    fn create_with_tree(
        id: &str,
        origin: (f32, f32),
        parent: Option<&str>,
        size: Option<(f32, f32)>,
    ) -> Vec<u8> {
        let mut w = Writer::new();
        w.str(id);
        w.varu(0); // n_commands = 0 (bare grouping element)
        w.f32(origin.0);
        w.f32(origin.1);
        w.u8(1); // is_visible
        for b in 0i32.to_le_bytes() {
            w.u8(b);
        }
        if parent.is_some() || size.is_some() {
            let mut flags: u8 = 0;
            if parent.is_some() {
                flags |= 0b01;
            }
            if size.is_some() {
                flags |= 0b10;
            }
            w.u8(flags);
            if let Some(p) = parent {
                w.str(p);
            }
            if let Some((sx, sy)) = size {
                w.f32(sx);
                w.f32(sy);
            }
        }
        w.buf
    }

    /// `CreateElement` body with the §9.4 `bit4` anchor tail, so the
    /// element carries the marker it tracks.
    fn create_marker_anchored(id: &str, origin_y: f32, marker: &str) -> Vec<u8> {
        let mut w = Writer::new();
        w.str(id);
        w.varu(0); // n_commands = 0 (bare grouping element)
        w.f32(0.0);
        w.f32(origin_y);
        w.u8(1); // is_visible
        for b in 0i32.to_le_bytes() {
            w.u8(b);
        }
        w.u8(0b10000); // bit4: marker-anchored
        w.str(marker);
        w.buf
    }

    #[test]
    fn create_child_element_succeeds() {
        let mut engine = VgeEngine::new((9, 20), 1.0);
        let mut frames = Vec::new();
        append_command(
            &mut frames,
            CMD_CREATE_ELEMENT,
            1,
            &create_with_tree("root", (0.0, 0.0), None, Some((40.0, 10.0))),
        );
        append_command(
            &mut frames,
            CMD_CREATE_ELEMENT,
            2,
            &create_with_tree("child", (3.0, 2.0), Some("root"), None),
        );
        engine.process_pty_chunk(&build_envelope(&frames));
        assert!(engine.state.elements().contains_key("root"));
        assert!(engine.state.elements().contains_key("child"));
        assert_eq!(engine.state.elements()["root"].children, vec!["child".to_string()]);
        assert_eq!(engine.state.elements()["child"].parent.as_deref(), Some("root"));
    }

    #[test]
    fn create_with_unknown_parent_atomically_fails() {
        let mut engine = VgeEngine::new((9, 20), 1.0);
        let mut frames = Vec::new();
        append_command(
            &mut frames,
            CMD_CREATE_ELEMENT,
            1,
            &create_with_tree("orphan", (0.0, 0.0), Some("does-not-exist"), None),
        );
        engine.process_pty_chunk(&build_envelope(&frames));
        assert!(engine.state.elements().is_empty());
        let response = engine.take_responses();
        let payload = unwrap_t2c_envelope(&response);
        let mut r = Reader::new(&payload);
        let _ = r.u8();
        let _ = r.u32();
        assert_eq!(r.u8().unwrap(), RSP_ERR);
        let _ = r.u32();
        let body_len = r.u32().unwrap() as usize;
        let err_body = r.take(body_len).unwrap();
        let mut er = Reader::new(err_body);
        assert_eq!(er.u16().unwrap(), ERR_UNKNOWN_ELEMENT);
    }

    #[test]
    fn delete_parent_cascades_to_children() {
        let mut engine = VgeEngine::new((9, 20), 1.0);
        let mut frames = Vec::new();
        append_command(
            &mut frames,
            CMD_CREATE_ELEMENT,
            1,
            &create_with_tree("root", (0.0, 0.0), None, None),
        );
        append_command(
            &mut frames,
            CMD_CREATE_ELEMENT,
            2,
            &create_with_tree("c1", (0.0, 0.0), Some("root"), None),
        );
        append_command(
            &mut frames,
            CMD_CREATE_ELEMENT,
            3,
            &create_with_tree("c2", (0.0, 0.0), Some("root"), None),
        );
        append_command(
            &mut frames,
            CMD_CREATE_ELEMENT,
            4,
            &create_with_tree("gc", (0.0, 0.0), Some("c1"), None),
        );
        engine.process_pty_chunk(&build_envelope(&frames));
        assert_eq!(engine.state.elements().len(), 4);

        let mut del = Writer::new();
        del.u8(0); // flags: exact id, not a prefix (§6.2/§8.2)
        del.str("root");
        let mut frames = Vec::new();
        append_command(&mut frames, CMD_DELETE_ELEMENT, 5, &del.buf);
        engine.process_pty_chunk(&build_envelope(&frames));
        assert!(engine.state.elements().is_empty());
    }

    #[test]
    fn nesting_depth_cap_enforced() {
        let mut engine = VgeEngine::new((9, 20), 1.0);
        // Depth limit = 16 by default. Build a chain of 16 elements
        // (e0 → e1 → … → e15), then attempt e16, which should fail.
        let mut frames = Vec::new();
        append_command(
            &mut frames,
            CMD_CREATE_ELEMENT,
            0,
            &create_with_tree("e0", (0.0, 0.0), None, None),
        );
        for i in 1..16 {
            let id = format!("e{i}");
            let parent = format!("e{}", i - 1);
            append_command(
                &mut frames,
                CMD_CREATE_ELEMENT,
                i as u32,
                &create_with_tree(&id, (0.0, 0.0), Some(&parent), None),
            );
        }
        // 16th level child should be rejected.
        append_command(
            &mut frames,
            CMD_CREATE_ELEMENT,
            16,
            &create_with_tree("e16", (0.0, 0.0), Some("e15"), None),
        );
        engine.process_pty_chunk(&build_envelope(&frames));
        assert!(engine.state.elements().contains_key("e15"));
        assert!(!engine.state.elements().contains_key("e16"));
        // Last response must be err_max_nesting_depth.
        let response = engine.take_responses();
        let payload = unwrap_t2c_envelope(&response);
        // Walk all 17 frames; the last is the failure.
        let mut r = Reader::new(&payload);
        let _ = r.u8();
        let _ = r.u32();
        let mut last_was_err_depth = false;
        while !r.at_end() {
            let ty = r.u8().unwrap();
            let _ = r.u32();
            let body_len = r.u32().unwrap() as usize;
            let body = r.take(body_len).unwrap();
            if ty == RSP_ERR {
                let mut er = Reader::new(body);
                if er.u16().unwrap() == ERR_MAX_NESTING_DEPTH {
                    last_was_err_depth = true;
                }
            }
        }
        assert!(last_was_err_depth);
    }

    #[test]
    fn update_size_sets_clip() {
        let mut engine = VgeEngine::new((9, 20), 1.0);
        let mut frames = Vec::new();
        append_command(
            &mut frames,
            CMD_CREATE_ELEMENT,
            1,
            &create_with_tree("widget", (0.0, 0.0), None, None),
        );
        // Element starts with no clip.
        engine.process_pty_chunk(&build_envelope(&frames));
        assert!(engine.state.elements()["widget"].clip_size.is_none());

        // UpdateSize sets it.
        let mut body = Writer::new();
        body.str("widget");
        body.f32(40.0);
        body.f32(10.0);
        let mut frames = Vec::new();
        append_command(&mut frames, CMD_UPDATE_SIZE, 2, &body.buf);
        engine.process_pty_chunk(&build_envelope(&frames));
        let sz = engine.state.elements()["widget"].clip_size.unwrap();
        assert_eq!(sz.x, 40.0);
        assert_eq!(sz.y, 10.0);
    }

    // --- §9.11 / §9.12 transform tests ---

    fn update_transform_body(id: &str, t: [f32; 6]) -> Vec<u8> {
        let mut w = Writer::new();
        w.str(id);
        for v in t {
            w.f32(v);
        }
        w.buf
    }

    #[test]
    fn update_transform_sets_field() {
        let mut engine = VgeEngine::new((9, 20), 1.0);
        let mut frames = Vec::new();
        append_command(
            &mut frames,
            CMD_CREATE_ELEMENT,
            1,
            &create_with_tree("widget", (0.0, 0.0), None, None),
        );
        engine.process_pty_chunk(&build_envelope(&frames));
        assert!(engine.state.elements()["widget"].transform.is_none());

        let mut frames = Vec::new();
        append_command(
            &mut frames,
            CMD_UPDATE_TRANSFORM,
            2,
            &update_transform_body("widget", [0.0, 1.0, -1.0, 0.0, 2.5, -3.0]),
        );
        engine.process_pty_chunk(&build_envelope(&frames));
        let t = engine.state.elements()["widget"].transform.unwrap();
        assert_eq!((t.a, t.b, t.c, t.d, t.e, t.f), (0.0, 1.0, -1.0, 0.0, 2.5, -3.0));
    }

    #[test]
    fn update_transform_unknown_element_errors() {
        let mut engine = VgeEngine::new((9, 20), 1.0);
        let mut frames = Vec::new();
        append_command(
            &mut frames,
            CMD_UPDATE_TRANSFORM,
            1,
            &update_transform_body("ghost", [1.0, 0.0, 0.0, 1.0, 0.0, 0.0]),
        );
        engine.process_pty_chunk(&build_envelope(&frames));
        let response = engine.take_responses();
        let payload = unwrap_t2c_envelope(&response);
        let mut r = Reader::new(&payload);
        let _ = r.u8();
        let _ = r.u32();
        assert_eq!(r.u8().unwrap(), RSP_ERR);
        let _ = r.u32();
        let body_len = r.u32().unwrap() as usize;
        let err_body = r.take(body_len).unwrap();
        let mut er = Reader::new(err_body);
        assert_eq!(er.u16().unwrap(), ERR_UNKNOWN_ELEMENT);
    }

    #[test]
    fn update_transform_non_finite_rejected_state_unchanged() {
        let mut engine = VgeEngine::new((9, 20), 1.0);
        let mut frames = Vec::new();
        append_command(
            &mut frames,
            CMD_CREATE_ELEMENT,
            1,
            &create_with_tree("widget", (0.0, 0.0), None, None),
        );
        append_command(
            &mut frames,
            CMD_UPDATE_TRANSFORM,
            2,
            &update_transform_body("widget", [f32::NAN, 0.0, 0.0, 1.0, 0.0, 0.0]),
        );
        engine.process_pty_chunk(&build_envelope(&frames));
        // Atomic failure: transform stays unset. (The parser rejects the
        // frame, so the engine never sees a typed command.)
        assert!(engine.state.elements()["widget"].transform.is_none());
    }

    #[test]
    fn create_element_with_transform_flag_sets_field() {
        let mut engine = VgeEngine::new((9, 20), 1.0);
        // create_with_tree without extras, then append the §9.4 trailing
        // block by hand: extra_flags bit2 + 6 floats.
        let mut body = create_with_tree("rot", (1.0, 2.0), None, None);
        body.push(0b100);
        for v in [0.5f32, 0.866, -0.866, 0.5, 0.0, 0.0] {
            body.extend_from_slice(&v.to_le_bytes());
        }
        let mut frames = Vec::new();
        append_command(&mut frames, CMD_CREATE_ELEMENT, 1, &body);
        engine.process_pty_chunk(&build_envelope(&frames));
        let t = engine.state.elements()["rot"].transform.unwrap();
        assert_eq!(t.a, 0.5);
        assert_eq!(t.c, -0.866);
    }

    // --- §5.4 alt-screen tests ---

    #[test]
    fn alt_screen_chrome_stays_at_its_row_across_resize_and_restore() {
        let mut source = VgeEngine::new((9, 20), 1.0);
        let mut parser = vt100::Parser::new(6, 20, 100);
        parser.process(&b"line\r\n".repeat(16));
        source.after_vt100_process(&mut parser);
        parser.process(b"\x1b[?1049h");
        source.after_vt100_process(&mut parser);

        let mut frames = Vec::new();
        append_command(
            &mut frames,
            CMD_CREATE_ELEMENT,
            1,
            &create_with_tree("tabbar", (0.0, 0.0), None, None),
        );
        source.process_pty_chunk(&build_envelope(&frames));
        let initial_top = parser.screen().top_of_live_screen();
        parser.screen_mut().set_size(5, 20);
        source.after_vt100_process(&mut parser);
        let resized_top = parser.screen().top_of_live_screen();
        assert!(resized_top > initial_top);
        assert_eq!(source.state.elements()["tabbar"].anchor_line, resized_top);

        let mut restored = VgeEngine::new((9, 20), 1.0);
        let mut receiver = vt100::Parser::new(3, 20, 100);
        let mut prt = crate::prt::PrtEngine::new();
        let prt_bytes = prt.binary_snapshot();
        crate::pipeline::restore(
            &mut receiver,
            &mut restored,
            &mut prt,
            &parser.screen().binary_snapshot(),
            &source.binary_snapshot(),
            &prt_bytes,
        )
        .unwrap();
        let receiver_top = receiver.screen().top_of_live_screen();
        assert!(receiver_top > resized_top);
        assert_eq!(restored.state.elements()["tabbar"].anchor_line, receiver_top);
    }

    #[test]
    fn alt_screen_swap_preserves_main_elements() {
        let mut engine = VgeEngine::new((9, 20), 1.0);

        // Create a main-screen element via VGE.
        let mut frames = Vec::new();
        append_command(
            &mut frames,
            CMD_CREATE_ELEMENT,
            1,
            &create_with_tree("main-el", (0.0, 0.0), None, None),
        );
        engine.process_pty_chunk(&build_envelope(&frames));
        assert!(engine.state.elements().contains_key("main-el"));

        // Manually flip to alt screen (mimicking what alt-screen
        // detection would do after vt100 saw DECSET 1049 h).
        engine.state.enter_alt_screen();
        assert!(engine.state.on_alt());
        // Alt screen starts empty.
        assert!(engine.state.elements().is_empty());

        // Create something on alt.
        let mut frames = Vec::new();
        append_command(
            &mut frames,
            CMD_CREATE_ELEMENT,
            2,
            &create_with_tree("alt-el", (0.0, 0.0), None, None),
        );
        engine.process_pty_chunk(&build_envelope(&frames));
        assert!(engine.state.elements().contains_key("alt-el"));
        assert!(!engine.state.elements().contains_key("main-el"));

        // Leave alt — main set restored, alt set dropped.
        engine.state.leave_alt_screen();
        assert!(!engine.state.on_alt());
        assert!(engine.state.elements().contains_key("main-el"));
        assert!(!engine.state.elements().contains_key("alt-el"));
    }

    #[test]
    fn alt_screen_shares_image_and_style_tables() {
        let mut engine = VgeEngine::new((9, 20), 1.0);
        // Upload an image and a style on main.
        let upload = upload_raw_2x2("logo");
        let mut style_body = Writer::new();
        style_body.str("accent");
        style_body.u8(STYLE_FLAT);
        style_body.u8(COLOR_RGBA8888);
        style_body.u8(0xFF);
        style_body.u8(0x00);
        style_body.u8(0x00);
        style_body.u8(0xFF);
        let mut frames = Vec::new();
        append_command(&mut frames, CMD_UPLOAD_IMAGE, 1, &upload);
        append_command(&mut frames, CMD_SET_GLOBAL_STYLE, 2, &style_body.buf);
        engine.process_pty_chunk(&build_envelope(&frames));

        // Switch to alt — image + style still resolvable.
        engine.state.enter_alt_screen();
        assert!(engine.state.shared.images.contains_key("logo"));
        assert!(engine.state.shared.styles.contains_key("accent"));

        // Drop image while on alt; main shouldn't see it on return either.
        let mut drop_body = Writer::new();
        drop_body.u8(0); // flags: exact id, not a prefix (§6.2/§8.2)
        drop_body.str("logo");
        let mut frames = Vec::new();
        append_command(&mut frames, CMD_DROP_IMAGE, 3, &drop_body.buf);
        engine.process_pty_chunk(&build_envelope(&frames));
        assert!(!engine.state.shared.images.contains_key("logo"));
        engine.state.leave_alt_screen();
        assert!(!engine.state.shared.images.contains_key("logo"));
    }

    // --- §5.6 reset tests ---

    #[test]
    fn ris_wipes_state() {
        let mut engine = VgeEngine::new((9, 20), 1.0);
        let upload = upload_raw_2x2("logo");
        let mut style_body = Writer::new();
        style_body.str("a");
        style_body.u8(STYLE_FLAT);
        style_body.u8(COLOR_RGBA8888);
        style_body.u8(0xFF);
        style_body.u8(0x00);
        style_body.u8(0x00);
        style_body.u8(0xFF);
        let mut frames = Vec::new();
        append_command(&mut frames, CMD_UPLOAD_IMAGE, 1, &upload);
        append_command(&mut frames, CMD_SET_GLOBAL_STYLE, 2, &style_body.buf);
        append_command(
            &mut frames,
            CMD_CREATE_ELEMENT,
            3,
            &create_with_tree("el", (0.0, 0.0), None, None),
        );
        engine.process_pty_chunk(&build_envelope(&frames));
        assert_eq!(engine.state.elements().len(), 1);
        assert_eq!(engine.state.shared.images.len(), 1);
        assert_eq!(engine.state.shared.styles.len(), 1);

        // Now feed RIS as a raw byte stream. Engine sees the event and
        // wipes itself.
        engine.process_pty_chunk(b"\x1bc");
        assert!(engine.state.elements().is_empty());
        assert!(engine.state.shared.images.is_empty());
        assert!(engine.state.shared.styles.is_empty());
        assert!(!engine.state.on_alt());
    }

    #[test]
    fn decstr_wipes_state() {
        let mut engine = VgeEngine::new((9, 20), 1.0);
        let mut frames = Vec::new();
        append_command(
            &mut frames,
            CMD_CREATE_ELEMENT,
            1,
            &create_with_tree("el", (0.0, 0.0), None, None),
        );
        engine.process_pty_chunk(&build_envelope(&frames));
        assert!(!engine.state.elements().is_empty());

        engine.process_pty_chunk(b"\x1b[!p");
        assert!(engine.state.elements().is_empty());
    }

    #[test]
    fn ed_3_drops_scrollback_elements_keeps_live() {
        let mut engine = VgeEngine::new((9, 20), 1.0);
        // Live element.
        let mut frames = Vec::new();
        append_command(
            &mut frames,
            CMD_CREATE_ELEMENT,
            1,
            &create_with_tree("live", (0.0, 0.0), None, None),
        );
        engine.process_pty_chunk(&build_envelope(&frames));

        // Forge a scrollback element.
        let mut scroll_el =
            engine.state.elements().get("live").cloned().unwrap();
        scroll_el.id = Some("scroll".into());
        scroll_el.anchor_line = -5;
        engine
            .state
            .elements_mut()
            .insert("scroll".into(), scroll_el);

        // ESC[3J — erase scrollback only.
        engine.process_pty_chunk(b"\x1b[3J");

        assert!(engine.state.elements().contains_key("live"));
        assert!(!engine.state.elements().contains_key("scroll"));
    }

    #[test]
    fn vt100_3j_clears_text_scrollback() {
        // Sanity check: the vendored vt100 fork actually drops its
        // scrollback rows on `ESC[3J`. Without this fork the standard
        // crate silently ignored mode 3.
        let mut parser = vt100::Parser::new(3, 10, 100);
        // Push enough rows to populate scrollback.
        for _ in 0..10 {
            parser.process(b"hello\r\n");
        }
        parser.screen_mut().set_scrollback(usize::MAX);
        assert!(parser.screen().scrollback() > 0);
        parser.process(b"\x1b[3J");
        parser.screen_mut().set_scrollback(usize::MAX);
        assert_eq!(parser.screen().scrollback(), 0);
    }

    #[test]
    fn clear_sequence_drops_live_and_scrollback_elements() {
        let mut engine = VgeEngine::new((9, 20), 1.0);
        let mut frames = Vec::new();
        append_command(
            &mut frames,
            CMD_CREATE_ELEMENT,
            1,
            &create_with_tree("live", (0.0, 0.0), None, None),
        );
        engine.process_pty_chunk(&build_envelope(&frames));
        let mut scroll_el =
            engine.state.elements().get("live").cloned().unwrap();
        scroll_el.id = Some("scroll".into());
        scroll_el.anchor_line = -5;
        engine
            .state
            .elements_mut()
            .insert("scroll".into(), scroll_el);

        // Full `clear` sequence.
        engine.process_pty_chunk(b"\x1b[H\x1b[2J\x1b[3J");
        assert!(engine.state.elements().is_empty());
    }

    #[test]
    fn ed_drops_live_region_elements_keeps_scrollback() {
        let mut engine = VgeEngine::new((9, 20), 1.0);
        // Create one element at the current cursor row (anchored at
        // top_of_live_screen + 0). It lives in the live region.
        let mut frames = Vec::new();
        append_command(
            &mut frames,
            CMD_CREATE_ELEMENT,
            1,
            &create_with_tree("live", (0.0, 0.0), None, None),
        );
        engine.process_pty_chunk(&build_envelope(&frames));
        assert_eq!(engine.state.elements().len(), 1);

        // Forge a second element anchored to a scrollback line by
        // writing it directly into the table (no easy way to anchor to
        // a negative line via the public API without scrolling first).
        let scrollback_line: i64 = -5;
        let mut scrollback_el =
            engine.state.elements().get("live").cloned().unwrap();
        scrollback_el.id = Some("scroll".into());
        scrollback_el.anchor_line = scrollback_line;
        engine
            .state
            .elements_mut()
            .insert("scroll".into(), scrollback_el);

        // ESC[2J — full screen erase.
        engine.process_pty_chunk(b"\x1b[2J");

        // Live element gone, scrollback element survives.
        assert!(!engine.state.elements().contains_key("live"));
        assert!(engine.state.elements().contains_key("scroll"));
    }

    #[test]
    fn reset_while_on_alt_returns_to_main() {
        let mut engine = VgeEngine::new((9, 20), 1.0);
        engine.state.enter_alt_screen();
        assert!(engine.state.on_alt());
        engine.process_pty_chunk(b"\x1bc");
        assert!(!engine.state.on_alt());
    }

    #[test]
    fn dsr_query_emits_cursor_position_reply() {
        let mut engine = VgeEngine::new((9, 20), 1.0);
        let mut parser = vt100::Parser::new(24, 80, 100);
        // Move the cursor to (row=4, col=11) by writing some text.
        // vt100 reports 0-indexed; DSR replies must be 1-indexed.
        let pre = b"\n\n\n\n           "; // 4 newlines + 11 spaces
        let pass = engine.process_pty_chunk(pre);
        parser.process(&pass);
        engine.after_vt100_process(&mut parser);
        // Drain any responses queued so far (none expected from text).
        let _ = engine.take_responses();

        // Send a cursor-position query; engine queues, vt100 ingests
        // the bytes (passthrough), then we drive after_vt100_process.
        let pass = engine.process_pty_chunk(b"\x1b[6n");
        parser.process(&pass);
        engine.after_vt100_process(&mut parser);

        let reply = engine.take_responses();
        let s = std::str::from_utf8(&reply).unwrap();
        assert_eq!(s, "\x1b[5;12R");
    }

    #[test]
    fn width_resize_does_not_drift_element_anchors() {
        // Regression: the old probe-and-hash line tracker hashed the
        // topmost history row across the *current* column count, so a
        // width shrink read as a phantom scrollback eviction and
        // shifted every anchor up one row per resize step.
        let mut engine = VgeEngine::new((9, 20), 1.0);
        let mut parser = vt100::Parser::new(10, 80, 100);
        parser.process(&b"line\r\n".repeat(15));
        engine.after_vt100_process(&mut parser);
        let top_before = engine.top_of_live_screen();

        // Window drag: several width steps, each followed by a
        // SIGWINCH-triggered shell redraw.
        for cols in [70u16, 60, 50] {
            parser.screen_mut().set_size(10, cols);
            parser.process(b"$ ");
            engine.after_vt100_process(&mut parser);
        }
        assert_eq!(engine.top_of_live_screen(), top_before);
    }

    #[test]
    fn vertical_resize_roundtrip_keeps_anchor_above_cursor() {
        // Regression: shrinking the window vertically used to truncate
        // the bottom of the vt100 grid, clamping the cursor up into
        // the rows an image (anchored just above the prompt) occupies;
        // growing back then left the prompt typing across the image.
        // With xterm-style push/pull resize the cursor's absolute line
        // — and its distance to the anchor — must survive a
        // shrink/grow cycle.
        let mut engine = VgeEngine::new((9, 20), 1.0);
        let mut parser = vt100::Parser::new(10, 80, 100);
        parser.process(&b"line\r\n".repeat(15));
        engine.after_vt100_process(&mut parser);

        // Element anchored 4 rows above the cursor, like a vcat image
        // above the prompt.
        let cursor_abs = engine.top_of_live_screen()
            + i64::from(parser.screen().cursor_position().0);
        let anchor = cursor_abs - 4;

        for rows in [6u16, 12, 10] {
            parser.screen_mut().set_size(rows, 80);
            parser.process(b"$ ");
            engine.after_vt100_process(&mut parser);
            let cursor_abs_now = engine.top_of_live_screen()
                + i64::from(parser.screen().cursor_position().0);
            assert_eq!(
                cursor_abs_now - anchor,
                4,
                "anchor-to-cursor distance changed at {rows} rows"
            );
        }
    }

    // --- snapshot/replay roundtrip tests ------------------------------

    /// Build a CreateElement body with a single FillRectangles command
    /// using a flat RGBA color, no parent, no clip.
    fn create_top_level_rect(
        id: &str,
        origin_x: f32,
        origin_y: f32,
        draw_order: i32,
        color_g: u8,
    ) -> Vec<u8> {
        let mut w = Writer::new();
        w.str(id);
        w.varu(1); // n_commands
        w.u8(OP_FILL_RECTANGLES);
        // Style: Flat RGBA8888
        w.u8(STYLE_FLAT);
        w.u8(0x01); // RGBA8888
        w.u8(0x00);
        w.u8(color_g);
        w.u8(0x00);
        w.u8(0xFF);
        w.varu(1); // n_rects
        w.f32(0.0);
        w.f32(0.0);
        w.f32(2.0);
        w.f32(1.0);
        // origin
        w.f32(origin_x);
        w.f32(origin_y);
        // is_visible
        w.u8(1);
        // draw_order
        for b in draw_order.to_le_bytes() {
            w.u8(b);
        }
        w.buf
    }

    /// Build a CreateElement for a child of `parent_id`.
    fn create_child_rect(
        id: &str,
        parent_id: &str,
        origin_x: f32,
        origin_y: f32,
        draw_order: i32,
    ) -> Vec<u8> {
        let mut w = Writer::new();
        w.str(id);
        w.varu(1);
        w.u8(OP_FILL_RECTANGLES);
        w.u8(STYLE_FLAT);
        w.u8(0x01);
        w.u8(0xFF);
        w.u8(0xFF);
        w.u8(0x00);
        w.u8(0xFF);
        w.varu(1);
        w.f32(0.0);
        w.f32(0.0);
        w.f32(1.0);
        w.f32(1.0);
        w.f32(origin_x);
        w.f32(origin_y);
        w.u8(1);
        for b in draw_order.to_le_bytes() {
            w.u8(b);
        }
        // extra_flags: bit0 = has_parent
        w.u8(0b0000_0001);
        w.str(parent_id);
        w.buf
    }

    /// Build a `SetGlobalStyle` body for a flat RGBA8 color.
    fn set_global_style_flat(id: &str, r: u8, g: u8, b: u8, a: u8) -> Vec<u8> {
        let mut w = Writer::new();
        w.str(id);
        w.u8(STYLE_FLAT);
        w.u8(0x01); // RGBA8888
        w.u8(r);
        w.u8(g);
        w.u8(b);
        w.u8(a);
        w.buf
    }

    #[test]
    fn req_id_no_response_suppresses_ack_but_applies_state() {
        // The middleman-snapshot contract: a command sent with the
        // `REQ_ID_NO_RESPONSE` sentinel still mutates engine state, but
        // the engine must not emit a response frame. Snapshot replay
        // through a downstream renderer depends on this — without it,
        // the renderer's acks round-trip back into the inner PTY and
        // get interpreted as keystrokes by whatever shell is reading.
        let mut eng = VgeEngine::new((9, 20), 1.0);

        let frames = vec![(Command::Probe, REQ_ID_NO_RESPONSE)];
        let env = vge_protocol::encode::build_envelope(&frames);
        let passthrough = eng.process_pty_chunk(&env);
        assert!(passthrough.is_empty(), "VGE envelope must not leak");
        assert!(
            eng.take_responses().is_empty(),
            "REQ_ID_NO_RESPONSE must suppress the ack frame"
        );

        // Sanity check: a normal req_id _does_ produce a response.
        let frames = vec![(Command::Probe, 7u32)];
        let env = vge_protocol::encode::build_envelope(&frames);
        eng.process_pty_chunk(&env);
        assert!(
            !eng.take_responses().is_empty(),
            "non-sentinel req_id must still get an ack"
        );
    }

    // ---- Binary snapshot (VSS) round-trip tests --------------------

    fn drive_with_envelope(engine: &mut VgeEngine, frames: &[u8]) {
        let env = build_envelope(frames);
        let _passthrough = engine.process_pty_chunk(&env);
        let _ = engine.take_responses();
    }

    /// Build a UploadImage Raw command body (encoding 0x01) for a
    /// 2×2 image. Single-chunk: offset=0, is_last=true.
    fn raw_upload_body(id: &str, color: [u8; 4]) -> Vec<u8> {
        let mut data = Vec::new();
        for _ in 0..4 {
            data.extend_from_slice(&color);
        }
        let mut w = vge_protocol::codec::Writer::new();
        w.str(id);
        w.u8(0x01); // encoding=Raw
        w.u32(2);
        w.u32(2);
        w.u32(data.len() as u32);
        w.u32(0);
        w.bool(true);
        w.u8(0); // retention: Auto (§8.2)
        w.bytes(&data);
        w.buf
    }

    fn populate_engine() -> VgeEngine {
        let mut e = VgeEngine::new((9, 20), 1.25);

        // Upload an image.
        let mut frames = Vec::new();
        append_command(&mut frames, CMD_UPLOAD_IMAGE, 1, &raw_upload_body("pic", [1, 2, 3, 4]));
        drive_with_envelope(&mut e, &frames);

        // Set a global style: SetGlobalStyle id="accent" Flat(red).
        let mut body = vge_protocol::codec::Writer::new();
        body.str("accent");
        body.u8(STYLE_FLAT);
        body.u8(COLOR_RGBA8888);
        body.u8(255); body.u8(0); body.u8(0); body.u8(255);
        let mut frames = Vec::new();
        append_command(&mut frames, CMD_SET_GLOBAL_STYLE, 2, &body.buf);
        drive_with_envelope(&mut e, &frames);

        // Create an element with one FillRectangles command. Body
        // layout per command.rs CMD_CREATE_ELEMENT decoder:
        //   id, commands, origin (Point), is_visible, draw_order,
        //   optional (extra_flags + parent + size) trailing block.
        let mut body = vge_protocol::codec::Writer::new();
        body.str("el1");
        // commands list — varu count then each DrawCmd.
        body.varu(1);
        body.u8(OP_FILL_RECTANGLES);
        // Style::Flat(blue)
        body.u8(STYLE_FLAT);
        body.u8(COLOR_RGBA8888);
        body.u8(0); body.u8(0); body.u8(255); body.u8(255);
        // rects list
        body.varu(1);
        body.f32(1.0); body.f32(2.0); body.f32(3.0); body.f32(4.0);
        // origin Point (top-level element — anchor logic uses this).
        body.f32(0.0);
        body.f32(0.0);
        // is_visible, draw_order
        body.u8(1);
        body.i32(7);
        // Omit trailing extra block (no parent, no size).
        let mut frames = Vec::new();
        append_command(&mut frames, CMD_CREATE_ELEMENT, 3, &body.buf);
        drive_with_envelope(&mut e, &frames);

        // A second element carrying a transform (§9.11), so snapshot
        // roundtrips cover the v3 field.
        let mut frames = Vec::new();
        append_command(
            &mut frames,
            CMD_CREATE_ELEMENT,
            4,
            &create_with_tree("el2", (3.0, 1.0), None, None),
        );
        append_command(
            &mut frames,
            CMD_UPDATE_TRANSFORM,
            5,
            &update_transform_body("el2", [0.0, 1.0, -1.0, 0.0, 0.5, 1.5]),
        );
        drive_with_envelope(&mut e, &frames);

        // A third carrying a tracked marker (§9.4), so the roundtrip
        // covers v5's field. Without it an attaching renderer would
        // hold an element that has stopped following its marker.
        let mut frames = Vec::new();
        append_command(
            &mut frames,
            CMD_CREATE_ELEMENT,
            6,
            &create_marker_anchored("el3", 1.0, "<<tok>>"),
        );
        drive_with_envelope(&mut e, &frames);

        e
    }

    #[test]
    fn binary_snapshot_round_trips_byte_equal() {
        let e1 = populate_engine();
        let bytes1 = e1.binary_snapshot();
        // Same metrics as the source: a restore keeps the receiver's,
        // so byte-equality is only a statement about the state.
        let mut e2 = VgeEngine::new((9, 20), 1.25);
        e2.restore_from_binary_snapshot(&bytes1).expect("restore");
        let bytes2 = e2.binary_snapshot();
        assert_eq!(bytes1, bytes2);
        // Sanity checks on restored state.
        assert!(e2.state.shared.images.contains_key("pic"));
        assert!(e2.state.shared.styles.contains_key("accent"));
        assert_eq!(e2.state.elements().len(), 3);
        assert_eq!(
            e2.state.elements()["el3"].marker.as_deref(),
            Some("<<tok>>"),
            "a marker anchor is live, so the string has to cross the wire"
        );
        assert!(e2.state.elements()["el1"].marker.is_none());
        let t = e2.state.elements()["el2"].transform.unwrap();
        assert_eq!((t.a, t.b, t.c, t.d, t.e, t.f), (0.0, 1.0, -1.0, 0.0, 0.5, 1.5));
        assert!(e2.state.elements()["el1"].transform.is_none());
    }

    #[test]
    fn binary_snapshot_preserves_image_source_data() {
        let e1 = populate_engine();
        let bytes1 = e1.binary_snapshot();
        let mut e2 = VgeEngine::new((1, 1), 1.0);
        e2.restore_from_binary_snapshot(&bytes1).unwrap();
        let img1 = e1.state.shared.images.get("pic").unwrap();
        let img2 = e2.state.shared.images.get("pic").unwrap();
        assert_eq!(img1.source_encoding, img2.source_encoding);
        assert_eq!(img1.source_data, img2.source_data);
        assert_eq!(img1.width, img2.width);
        assert_eq!(img1.height, img2.height);
        // Decoded pixels are recomputed; they must match too.
        assert_eq!(img1.pixels, img2.pixels);
        // GPU handle is renderer-private — restored copy must start fresh.
        assert!(img2.gpu.get().is_none());
    }

    #[test]
    fn binary_snapshot_empty_engine_round_trips() {
        let e1 = VgeEngine::new((9, 20), 1.5);
        let bytes1 = e1.binary_snapshot();
        let mut e2 = VgeEngine::new((9, 20), 1.5);
        e2.restore_from_binary_snapshot(&bytes1).unwrap();
        let bytes2 = e2.binary_snapshot();
        assert_eq!(bytes1, bytes2);
    }

    /// The metrics are on the wire, but a restore does not adopt them:
    /// they describe the sender's screen, and for an attach the sender
    /// is a daemon that paints nothing. See
    /// `restore_from_binary_snapshot`.
    #[test]
    fn a_restore_keeps_the_receivers_cell_px_and_scale() {
        let e1 = VgeEngine::new((11, 24), 2.5);
        let bytes = e1.binary_snapshot();
        let mut e2 = VgeEngine::new((7, 15), 1.0);
        e2.restore_from_binary_snapshot(&bytes).unwrap();

        assert_eq!(e2.cell_px(), (7, 15));
        assert!((e2.scale_factor() - 1.0).abs() < f32::EPSILON);
        assert_ne!(
            bytes,
            e2.binary_snapshot(),
            "the receiver re-serializes its own metrics, not the sender's"
        );
    }

    #[test]
    fn snapshot_restore_keeps_anchors_on_their_text_lines() {
        // The line origin `anchor_line` values live in rides in the
        // vt100 fragment, not the VGE one. A restore that pairs the
        // two must land an element on the same screen row it occupied
        // in the source engine — the whole point of the origin being
        // shipped at all.
        let mut e1 = VgeEngine::new((9, 20), 1.0);
        let mut p1 = vt100::Parser::new(10, 80, 100);
        p1.process(&b"line\r\n".repeat(25));
        e1.after_vt100_process(&mut p1);
        let top = e1.top_of_live_screen();
        assert!(top > 0, "history should have scrolled");

        let vt_bytes = p1.screen().binary_snapshot();
        let vge_bytes = e1.binary_snapshot();

        // Fresh, never-scrolled pair on the "renderer" side.
        let mut p2 = vt100::Parser::new(10, 80, 100);
        let mut e2 = VgeEngine::new((1, 1), 1.0);
        assert_eq!(e2.top_of_live_screen(), 0);
        p2.screen_mut().restore_from_binary_snapshot(&vt_bytes).unwrap();
        e2.restore_from_binary_snapshot(&vge_bytes).unwrap();
        e2.sync_top_of_live_screen(&p2);
        assert_eq!(e2.top_of_live_screen(), top);

        // And the restored pair keeps counting from there.
        p2.process(&b"more\r\n".repeat(3));
        e2.after_vt100_process(&mut p2);
        assert_eq!(e2.top_of_live_screen(), top + 3);
    }

    #[test]
    fn binary_snapshot_version_mismatch_rejects() {
        let e = populate_engine();
        let mut bytes = e.binary_snapshot();
        // First two bytes are u16 SNAPSHOT_KIND_VERSION; corrupt them.
        bytes[0] = 0xFF;
        bytes[1] = 0xFF;
        let mut e2 = VgeEngine::new((9, 20), 1.0);
        let err = e2.restore_from_binary_snapshot(&bytes).unwrap_err();
        assert!(
            matches!(err, crate::vge::snapshot::SnapshotError::KindVersionMismatch { .. }),
            "{err:?}",
        );
    }

    #[test]
    fn binary_snapshot_trailing_bytes_reject() {
        let e = populate_engine();
        let mut bytes = e.binary_snapshot();
        bytes.push(0xAA);
        let mut e2 = VgeEngine::new((9, 20), 1.0);
        let err = e2.restore_from_binary_snapshot(&bytes).unwrap_err();
        assert!(
            matches!(err, crate::vge::snapshot::SnapshotError::TrailingBytes),
            "{err:?}",
        );
    }

    #[test]
    fn binary_snapshot_truncated_rejects() {
        let e = populate_engine();
        let bytes = e.binary_snapshot();
        let mut e2 = VgeEngine::new((9, 20), 1.0);
        let err = e2
            .restore_from_binary_snapshot(&bytes[..bytes.len() - 1])
            .unwrap_err();
        assert!(
            matches!(err, crate::vge::snapshot::SnapshotError::BadPayload),
            "{err:?}",
        );
    }

    /// A lossless WebP file of `w × h` noise — noise so the body is
    /// long enough to truncate past the header.
    fn webp_file(w: u32, h: u32) -> Vec<u8> {
        let mut seed = 7u32;
        let rgba: Vec<u8> = (0..w * h * 4)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed >> 24) as u8
            })
            .collect();
        let mut out = Vec::new();
        image::codecs::webp::WebPEncoder::new_lossless(&mut out)
            .encode(&rgba, w, h, image::ExtendedColorType::Rgba8)
            .unwrap();
        out
    }

    fn upload_webp(e: &mut VgeEngine, id: &str, w: u32, h: u32, data: Vec<u8>) {
        use vge_protocol::encode::build_envelope as enc;
        e.process_pty_chunk(&enc(&[(
            Command::UploadImage(UploadImageBody {
                id: id.into(),
                encoding: 0x02,
                retention: Retention::Manual,
                width: w,
                height: h,
                total_bytes: data.len() as u32,
                chunk_offset: 0,
                is_last: true,
                data,
            }),
            1,
        )]));
    }

    #[test]
    fn answering_engine_decodes_webp_on_upload() {
        let mut e = VgeEngine::new((9, 20), 1.0);
        upload_webp(&mut e, "pic", 16, 8, webp_file(16, 8));
        assert_eq!(e.state.shared.images["pic"].pixels.len(), 16 * 8);
    }

    // vsd with a renderer attached: the renderer decodes and answers,
    // so the daemon keeps the file and only reads its header.
    #[test]
    fn silent_engine_keeps_webp_undecoded() {
        let mut e = VgeEngine::new((9, 20), 1.0);
        e.set_auto_reply_commands(false);
        let file = webp_file(16, 8);
        upload_webp(&mut e, "pic", 16, 8, file.clone());
        let img = &e.state.shared.images["pic"];
        assert!(img.pixels.is_empty());
        assert_eq!(img.source_data, file);
        assert!(e.take_responses().is_empty());
    }

    #[test]
    fn silent_engine_refuses_webp_whose_header_disagrees() {
        let mut e = VgeEngine::new((9, 20), 1.0);
        e.set_auto_reply_commands(false);
        upload_webp(&mut e, "pic", 17, 8, webp_file(16, 8));
        upload_webp(&mut e, "junk", 16, 8, vec![0xAB; 64]);
        assert!(e.state.shared.images.is_empty());
    }

    #[test]
    fn silent_engine_restores_without_decoding() {
        let mut a = VgeEngine::new((9, 20), 1.0);
        upload_webp(&mut a, "pic", 16, 8, webp_file(16, 8));
        let bytes = a.binary_snapshot();
        let mut b = VgeEngine::new((9, 20), 1.0);
        b.set_auto_reply_commands(false);
        b.restore_from_binary_snapshot(&bytes).unwrap();
        assert!(b.state.shared.images["pic"].pixels.is_empty());
        assert_eq!(b.binary_snapshot(), bytes);
    }

    // The header check misses a truncated body, so a silent sender can
    // hold an image no renderer will decode. That costs the image, not
    // the attach.
    #[test]
    fn snapshot_drops_an_image_that_does_not_decode() {
        let mut a = populate_engine();
        a.set_auto_reply_commands(false);
        let file = webp_file(64, 64);
        upload_webp(&mut a, "torn", 64, 64, file[..file.len() / 2].to_vec());
        assert!(a.state.shared.images.contains_key("torn"));

        let mut b = VgeEngine::new((9, 20), 1.0);
        b.restore_from_binary_snapshot(&a.binary_snapshot()).unwrap();
        assert!(!b.state.shared.images.contains_key("torn"));
        let pic = &b.state.shared.images["pic"];
        assert_eq!(pic.pixels.len(), (pic.width * pic.height) as usize);
        assert_eq!(b.state.elements().len(), 3);
    }

    // ---- image refcounting (§8) ---------------------------------------

    #[test]
    fn scrolled_away_elements_release_their_images() {
        // The leak this exists to fix: one image per element, elements
        // scrolling out of scrollback. Before refcounting the table
        // filled up and every upload past `max_images` failed with
        // err_too_many_images.
        let mut engine = VgeEngine::new((9, 20), 1.0);
        engine.limits.max_images = 4;
        let mut parser = vt100::Parser::new(2, 20, 0); // no scrollback: evicts at once
        engine.after_vt100_process(&mut parser);

        for i in 0..20 {
            let img = format!("img{i}");
            let el = format!("el{i}");
            let mut frames = Vec::new();
            append_command(&mut frames, CMD_UPLOAD_IMAGE, 1, &upload_raw_2x2(&img));
            append_command(
                &mut frames,
                CMD_CREATE_ELEMENT,
                2,
                &create_element_with_draw_image(&el, &img),
            );
            engine.process_pty_chunk(&build_envelope(&frames));
            assert!(
                engine.state.shared.images.contains_key(&img),
                "upload {i} was rejected — the table filled up"
            );
            // Scroll the element off the end of (zero-length) scrollback.
            parser.process(b"x\r\nx\r\nx\r\n");
            engine.after_vt100_process(&mut parser);
        }
        assert!(
            engine.state.shared.images.len() <= 4,
            "images outlived their elements: {} left",
            engine.state.shared.images.len()
        );
    }

    #[test]
    fn uploaded_but_unreferenced_image_survives() {
        // Upload-then-create is normal: the element naming an image is
        // often built by a later command. A fresh upload sits at zero
        // references and must not be collected.
        let mut engine = VgeEngine::new((9, 20), 1.0);
        let mut frames = Vec::new();
        append_command(&mut frames, CMD_UPLOAD_IMAGE, 1, &upload_raw_2x2("logo"));
        engine.process_pty_chunk(&build_envelope(&frames));
        assert!(engine.state.shared.images.contains_key("logo"));

        // Still there after an unrelated screen-wide element wipe.
        let mut frames = Vec::new();
        append_command(&mut frames, CMD_DELETE_ELEMENT, 2, &prefix_body(""));
        engine.process_pty_chunk(&build_envelope(&frames));
        assert!(
            engine.state.shared.images.contains_key("logo"),
            "a never-referenced image must not be collected"
        );

        // And it is still usable once something finally draws it.
        let mut frames = Vec::new();
        append_command(
            &mut frames,
            CMD_CREATE_ELEMENT,
            3,
            &create_element_with_draw_image("widget", "logo"),
        );
        engine.process_pty_chunk(&build_envelope(&frames));
        assert!(engine.state.elements().contains_key("widget"));
    }

    #[test]
    fn pinned_image_survives_going_unreferenced_but_auto_does_not() {
        use vge_protocol::codec::{Point, Rect};
        use vge_protocol::command::{
            Command, CreateElementBody, DrawCmd, OriginAnchor, Retention, UpdateCommandsBody,
            UploadImageBody,
        };
        use vge_protocol::encode::build_envelope as enc;
        use vge_protocol::frame::REQ_ID_NO_RESPONSE as NR;

        let upload = |id: &str, r: Retention| {
            Command::UploadImage(UploadImageBody {
                id: id.into(),
                encoding: 0x01,
                retention: r,
                width: 2,
                height: 2,
                total_bytes: 16,
                chunk_offset: 0,
                is_last: true,
                data: vec![255u8; 16],
            })
        };
        let draw = |img: &str| DrawCmd::DrawImage {
            target_rect: Rect { x: 0.0, y: 0.0, w: 1.0, h: 1.0 },
            image_id: img.into(),
            source_rect: None,
        };
        let elem = |id: &str, img: &str| {
            Command::CreateElement(CreateElementBody {
                id: id.into(),
                commands: vec![draw(img)],
                origin: Point { x: 0.0, y: 0.0 },
                is_visible: true,
                draw_order: 0,
                parent: None,
                size: None,
                transform: None,
                anchor: OriginAnchor::Viewport,
            })
        };
        let clear = |id: &str| {
            Command::UpdateCommands(UpdateCommandsBody { id: id.into(), commands: vec![] })
        };

        let mut e = VgeEngine::new((9, 20), 1.0);
        e.process_pty_chunk(&enc(&[
            (upload("pin", Retention::Manual), NR),
            (upload("auto", Retention::Auto), NR),
            (elem("a", "pin"), NR),
            (elem("b", "auto"), NR),
        ]));
        // Both drawn: both alive.
        assert!(e.state.shared.images.contains_key("pin"));
        assert!(e.state.shared.images.contains_key("auto"));

        // Navigate away: neither element draws its image any more.
        e.process_pty_chunk(&enc(&[(clear("a"), NR), (clear("b"), NR)]));
        assert!(e.state.shared.images.contains_key("pin"), "pinned survives");
        assert!(
            !e.state.shared.images.contains_key("auto"),
            "auto is GC'd once unreferenced"
        );

        // Navigate back: the pinned image re-references cleanly; the auto
        // one is gone, so drawing it again is rejected (atomic, §7.5) and
        // the element keeps its empty command list.
        e.process_pty_chunk(&enc(&[
            (Command::UpdateCommands(UpdateCommandsBody {
                id: "a".into(),
                commands: vec![draw("pin")],
            }), NR),
            (Command::UpdateCommands(UpdateCommandsBody {
                id: "b".into(),
                commands: vec![draw("auto")],
            }), NR),
        ]));
        assert_eq!(e.state.elements().get("a").unwrap().commands.len(), 1);
        assert!(e.state.elements().get("b").unwrap().commands.is_empty());

        // A pinned image also survives a screen-wide element wipe (which
        // releases every reference at once) — the case that broke vfm's
        // suspend/restore when opening a file: the grid was cleared, the
        // pin collected, then the rebuilt grid could not re-reference it.
        e.process_pty_chunk(&enc(&[(
            Command::DeleteElement { id: String::new(), by_prefix: true },
            NR,
        )]));
        assert!(
            e.state.shared.images.contains_key("pin"),
            "pinned survives an empty-prefix element wipe"
        );
        // Rebuild an element that draws it — must still resolve.
        e.process_pty_chunk(&enc(&[(elem("a", "pin"), NR)]));
        assert_eq!(e.state.elements().get("a").unwrap().commands.len(), 1);

        // A pinned image is still explicitly droppable.
        e.process_pty_chunk(&enc(&[(Command::DropImage { id: "pin".into(), by_prefix: false }, NR)]));
        // "a" still references it, so the DropImage is refused while in use
        // (§8) — the image stays. Drop the referencing element first.
        e.process_pty_chunk(&enc(&[
            (Command::DeleteElement { id: "a".into(), by_prefix: false }, NR),
            (Command::DropImage { id: "pin".into(), by_prefix: false }, NR),
        ]));
        assert!(!e.state.shared.images.contains_key("pin"), "explicit drop frees a pin");
    }

    #[test]
    fn image_survives_while_any_element_still_draws_it() {
        let mut engine = VgeEngine::new((9, 20), 1.0);
        let mut frames = Vec::new();
        append_command(&mut frames, CMD_UPLOAD_IMAGE, 1, &upload_raw_2x2("logo"));
        append_command(
            &mut frames,
            CMD_CREATE_ELEMENT,
            2,
            &create_element_with_draw_image("a", "logo"),
        );
        append_command(
            &mut frames,
            CMD_CREATE_ELEMENT,
            3,
            &create_element_with_draw_image("b", "logo"),
        );
        engine.process_pty_chunk(&build_envelope(&frames));
        assert_eq!(engine.state.shared.images["logo"].refs, 2);

        let mut del = Writer::new();
        del.u8(0); // flags: exact id, not a prefix (§6.2/§8.2)
        del.str("a");
        let mut frames = Vec::new();
        append_command(&mut frames, CMD_DELETE_ELEMENT, 4, &del.buf);
        engine.process_pty_chunk(&build_envelope(&frames));
        assert!(
            engine.state.shared.images.contains_key("logo"),
            "one element gone, one still drawing it"
        );

        let mut del = Writer::new();
        del.u8(0); // flags: exact id, not a prefix (§6.2/§8.2)
        del.str("b");
        let mut frames = Vec::new();
        append_command(&mut frames, CMD_DELETE_ELEMENT, 5, &del.buf);
        engine.process_pty_chunk(&build_envelope(&frames));
        assert!(
            !engine.state.shared.images.contains_key("logo"),
            "last reference gone, image should be collected"
        );
    }

    #[test]
    fn update_image_to_the_same_id_is_not_a_collect() {
        // Naive release-then-retain would let the count touch zero and
        // collect the image out from under the command being updated.
        let mut engine = VgeEngine::new((9, 20), 1.0);
        let mut frames = Vec::new();
        append_command(&mut frames, CMD_UPLOAD_IMAGE, 1, &upload_raw_2x2("logo"));
        append_command(
            &mut frames,
            CMD_CREATE_ELEMENT,
            2,
            &create_element_with_draw_image("widget", "logo"),
        );
        engine.process_pty_chunk(&build_envelope(&frames));

        let mut w = Writer::new();
        w.str("widget");
        w.varu(0); // command_index
        w.str("logo"); // same image
        let mut frames = Vec::new();
        append_command(&mut frames, CMD_UPDATE_IMAGE, 3, &w.buf);
        engine.process_pty_chunk(&build_envelope(&frames));

        assert!(engine.state.shared.images.contains_key("logo"));
        assert_eq!(engine.state.shared.images["logo"].refs, 1);
    }

    #[test]
    fn update_image_releases_the_previous_image() {
        let mut engine = VgeEngine::new((9, 20), 1.0);
        let mut frames = Vec::new();
        append_command(&mut frames, CMD_UPLOAD_IMAGE, 1, &upload_raw_2x2("old"));
        append_command(&mut frames, CMD_UPLOAD_IMAGE, 2, &upload_raw_2x2("new"));
        append_command(
            &mut frames,
            CMD_CREATE_ELEMENT,
            3,
            &create_element_with_draw_image("widget", "old"),
        );
        engine.process_pty_chunk(&build_envelope(&frames));

        let mut w = Writer::new();
        w.str("widget");
        w.varu(0);
        w.str("new");
        let mut frames = Vec::new();
        append_command(&mut frames, CMD_UPDATE_IMAGE, 4, &w.buf);
        engine.process_pty_chunk(&build_envelope(&frames));

        assert!(
            !engine.state.shared.images.contains_key("old"),
            "the replaced image lost its last reference"
        );
        assert_eq!(engine.state.shared.images["new"].refs, 1);
    }

    #[test]
    fn image_drawn_only_on_main_survives_the_alt_screen() {
        // The image table is shared across screens (§5.4) but element
        // tables are not. A trip to the alt screen must not collect an
        // image the main screen is still drawing.
        let mut engine = VgeEngine::new((9, 20), 1.0);
        let mut parser = vt100::Parser::new(10, 20, 100);
        engine.after_vt100_process(&mut parser);

        let mut frames = Vec::new();
        append_command(&mut frames, CMD_UPLOAD_IMAGE, 1, &upload_raw_2x2("logo"));
        append_command(
            &mut frames,
            CMD_CREATE_ELEMENT,
            2,
            &create_element_with_draw_image("widget", "logo"),
        );
        engine.process_pty_chunk(&build_envelope(&frames));

        parser.process(b"\x1b[?1049h"); // enter alt
        engine.after_vt100_process(&mut parser);
        assert!(
            engine.state.shared.images.contains_key("logo"),
            "main-screen reference must keep the image alive on alt"
        );

        parser.process(b"\x1b[?1049l"); // back to main
        engine.after_vt100_process(&mut parser);
        assert!(engine.state.shared.images.contains_key("logo"));
        assert_eq!(engine.state.shared.images["logo"].refs, 1);
    }

    #[test]
    fn leaving_alt_screen_collects_images_only_it_referenced() {
        let mut engine = VgeEngine::new((9, 20), 1.0);
        let mut parser = vt100::Parser::new(10, 20, 100);
        engine.after_vt100_process(&mut parser);

        let mut frames = Vec::new();
        append_command(&mut frames, CMD_UPLOAD_IMAGE, 1, &upload_raw_2x2("logo"));
        engine.process_pty_chunk(&build_envelope(&frames));

        parser.process(b"\x1b[?1049h");
        engine.after_vt100_process(&mut parser);
        let mut frames = Vec::new();
        append_command(
            &mut frames,
            CMD_CREATE_ELEMENT,
            2,
            &create_element_with_draw_image("altonly", "logo"),
        );
        engine.process_pty_chunk(&build_envelope(&frames));
        assert_eq!(engine.state.shared.images["logo"].refs, 1);

        parser.process(b"\x1b[?1049l");
        engine.after_vt100_process(&mut parser);
        assert!(
            !engine.state.shared.images.contains_key("logo"),
            "the alt element set was discarded with the only reference"
        );
    }

    #[test]
    fn snapshot_restore_rebuilds_reference_counts() {
        // Counts are derived, not serialized. A restored engine must
        // agree with the one it came from, or the image is collected
        // early (or never).
        let mut engine = VgeEngine::new((9, 20), 1.0);
        let mut frames = Vec::new();
        append_command(&mut frames, CMD_UPLOAD_IMAGE, 1, &upload_raw_2x2("logo"));
        append_command(
            &mut frames,
            CMD_CREATE_ELEMENT,
            2,
            &create_element_with_draw_image("widget", "logo"),
        );
        engine.process_pty_chunk(&build_envelope(&frames));
        let snapshot = engine.binary_snapshot();

        let mut restored = VgeEngine::new((9, 20), 1.0);
        restored.restore_from_binary_snapshot(&snapshot).unwrap();
        assert_eq!(restored.state.shared.images["logo"].refs, 1);

        // And the restored engine collects on the same schedule.
        let mut del = Writer::new();
        del.u8(0); // flags: exact id, not a prefix (§6.2/§8.2)
        del.str("widget");
        let mut frames = Vec::new();
        append_command(&mut frames, CMD_DELETE_ELEMENT, 3, &del.buf);
        restored.process_pty_chunk(&build_envelope(&frames));
        assert!(!restored.state.shared.images.contains_key("logo"));
    }

    // ---- §15 QueryHit ------------------------------------------------

    mod query_hit {
        use super::*;
        use vge_protocol::codec::{Point, Rect};
        use vge_protocol::command::{
            Color, Command, CreateElementBody, DrawCmd, OriginAnchor, Style,
        };
        use vge_protocol::encode::build_envelope as enc;
        use vge_protocol::envelope::{HitBody, HitKind};

        /// Stands in for the renderer. Also asserts the contract that
        /// an engine names its own scope as empty and lets the PRT
        /// wrappers prepend the portal path (`ScopedHitTester`).
        struct Stub(Option<RawHit>);

        impl HitTester for Stub {
            fn hit_test(&self, scope: &[&str], x: f32, y: f32) -> Option<RawHit> {
                assert!(scope.is_empty(), "the engine's own scope is the empty path");
                assert!(x.is_finite() && y.is_finite());
                self.0
            }
        }

        fn element(id: &str) -> Command {
            Command::CreateElement(CreateElementBody {
                id: id.to_string(),
                commands: vec![DrawCmd::FillRectangles {
                    fill: Style::Flat(Color { r: 1.0, g: 1.0, b: 1.0, a: 1.0 }),
                    rects: vec![Rect { x: 0.0, y: 0.0, w: 4.0, h: 1.0 }],
                }],
                origin: Point { x: 0.0, y: 0.0 },
                is_visible: true,
                draw_order: 0,
                parent: None,
                size: None,
                transform: None,
                anchor: OriginAnchor::Viewport,
            })
        }

        /// Drive one envelope the way the terminal stage does, and
        /// return the `(frame_type, body)` of the last response.
        fn ask(
            engine: &mut VgeEngine,
            tester: Option<&dyn HitTester>,
            x: f32,
            y: f32,
        ) -> (u8, Vec<u8>) {
            let env = enc(&[(Command::QueryHit { point: Point { x, y } }, 7)]);
            for seg in engine.feed_segments(&env) {
                if let Segment::Payload(p) = seg {
                    engine.apply_payload(&p, None, tester);
                }
            }
            let payload = unwrap_t2c_envelope(&engine.take_responses());
            let mut r = Reader::new(&payload);
            let _version = r.u8();
            let _payload_len = r.u32();
            let mut last = (0u8, Vec::new());
            while r.remaining() >= 9 {
                let ty = r.u8().unwrap();
                let _rid = r.u32().unwrap();
                let len = r.u32().unwrap() as usize;
                last = (ty, r.take(len).unwrap().to_vec());
            }
            last
        }

        fn seq_of(engine: &VgeEngine, id: &str) -> u64 {
            engine.state.elements()[id].creation_seq
        }

        /// A text hit comes back as the element's own id plus the byte
        /// range of the character under the point — the part of the
        /// answer a client cannot compute, since it has neither the
        /// font nor the shaping.
        #[test]
        fn a_text_hit_names_the_element_and_the_character() {
            let mut e = VgeEngine::new((9, 20), 1.0);
            for seg in e.feed_segments(&enc(&[(element("app.label"), 1)])) {
                if let Segment::Payload(p) = seg {
                    e.apply_payload(&p, None, None);
                }
            }
            let _ = e.take_responses();

            let stub = Stub(Some(RawHit {
                creation_seq: seq_of(&e, "app.label"),
                command_index: 0,
                local_x: 2.5,
                local_y: 0.5,
                text: Some((3, 2)),
            }));
            let (ty, body) = ask(&mut e, Some(&stub), 4.0, 1.0);
            assert_eq!(ty, RSP_HIT);
            let hit = HitBody::decode(&body).unwrap().hit.expect("a hit");
            assert_eq!(hit.element_id, "app.label");
            assert_eq!(hit.command_index, 0);
            assert_eq!(hit.kind, HitKind::Text { byte_offset: 3, byte_len: 2 });
            assert_eq!((hit.local.x, hit.local.y), (2.5, 0.5));
        }

        /// Nothing under the point is a successful query, not an error.
        #[test]
        fn a_miss_is_an_ok_response_with_no_hit() {
            let mut e = VgeEngine::new((9, 20), 1.0);
            let (ty, body) = ask(&mut e, Some(&Stub(None)), 4.0, 1.0);
            assert_eq!(ty, RSP_HIT);
            assert_eq!(HitBody::decode(&body).unwrap().hit, None);
        }

        /// The renderer painted an element the client has since
        /// deleted. Reporting the stale id would name something the
        /// client no longer believes in, so it reads as a miss.
        #[test]
        fn a_hit_on_a_since_deleted_element_reads_as_a_miss() {
            let mut e = VgeEngine::new((9, 20), 1.0);
            let stub = Stub(Some(RawHit {
                creation_seq: 999,
                command_index: 0,
                local_x: 0.0,
                local_y: 0.0,
                text: None,
            }));
            let (ty, body) = ask(&mut e, Some(&stub), 1.0, 1.0);
            assert_eq!(ty, RSP_HIT);
            assert_eq!(HitBody::decode(&body).unwrap().hit, None);
        }

        /// A host that is not the one painting cannot answer, and must
        /// say so rather than report a miss a client would believe.
        #[test]
        fn no_renderer_is_an_error_not_a_miss() {
            let mut e = VgeEngine::new((9, 20), 1.0);
            let (ty, body) = ask(&mut e, None, 4.0, 1.0);
            assert_eq!(ty, RSP_ERR);
            let mut r = Reader::new(&body);
            assert_eq!(r.u16().unwrap(), ERR_NO_HIT_TESTING);
        }
    }

    // ---- §6.2 / §8.2 prefix forms ------------------------------------

    /// Typed-command helpers for the prefix tests — the hand-rolled
    /// bodies above predate `encode`, and these read better.
    mod prefix {
        use super::*;
        use vge_protocol::codec::{Point, Rect};
        use vge_protocol::command::{
            Command, CreateElementBody, DrawCmd, OriginAnchor, Retention, UploadImageBody,
        };
        use vge_protocol::encode::build_envelope as enc;

        /// Send `cmds` with real request ids and return the response
        /// frame types, so `Ok` (0x01) vs `Err` (0x02) is checkable.
        fn run(engine: &mut VgeEngine, cmds: Vec<Command>) -> Vec<u8> {
            let env = enc(&cmds
                .into_iter()
                .enumerate()
                .map(|(i, c)| (c, i as u32 + 1))
                .collect::<Vec<_>>());
            engine.process_pty_chunk(&env);
            let payload = unwrap_t2c_envelope(&engine.take_responses());
            let mut r = Reader::new(&payload);
            let _version = r.u8();
            let _payload_len = r.u32();
            let mut types = Vec::new();
            while r.remaining() >= 9 {
                let ty = r.u8().unwrap();
                let _rid = r.u32().unwrap();
                let len = r.u32().unwrap() as usize;
                let _ = r.take(len);
                types.push(ty);
            }
            types
        }

        fn element(id: &str, parent: Option<&str>, image: Option<&str>) -> Command {
            Command::CreateElement(CreateElementBody {
                id: id.into(),
                commands: image
                    .map(|img| {
                        vec![DrawCmd::DrawImage {
                            target_rect: Rect { x: 0.0, y: 0.0, w: 1.0, h: 1.0 },
                            image_id: img.into(),
                            source_rect: None,
                        }]
                    })
                    .unwrap_or_default(),
                origin: Point { x: 0.0, y: 0.0 },
                is_visible: true,
                draw_order: 0,
                parent: parent.map(Into::into),
                size: None,
                transform: None,
                anchor: OriginAnchor::Viewport,
            })
        }

        fn upload(id: &str, retention: Retention) -> Command {
            Command::UploadImage(UploadImageBody {
                id: id.into(),
                encoding: 0x01,
                retention,
                width: 2,
                height: 2,
                total_bytes: 16,
                chunk_offset: 0,
                is_last: true,
                data: vec![255u8; 16],
            })
        }

        fn delete(id: &str, by_prefix: bool) -> Command {
            Command::DeleteElement { id: id.into(), by_prefix }
        }

        fn drop_image(id: &str, by_prefix: bool) -> Command {
            Command::DropImage { id: id.into(), by_prefix }
        }

        fn ids(engine: &VgeEngine) -> Vec<String> {
            let mut v: Vec<String> = engine
                .state
                .elements()
                .values()
                .map(|e| e.id.clone().unwrap_or_else(|| "<anon>".into()))
                .collect();
            v.sort();
            v
        }

        #[test]
        fn prefix_delete_spares_ids_that_do_not_match() {
            let mut e = VgeEngine::new((9, 20), 1.0);
            run(
                &mut e,
                vec![
                    element("app.one", None, None),
                    element("app.two", None, None),
                    element("other.one", None, None),
                    // A near-miss: shares "app" but not "app." — a prefix
                    // is a plain byte compare, no word boundaries (§6.8).
                    element("appendix", None, None),
                ],
            );
            assert_eq!(run(&mut e, vec![delete("app.", true)]), vec![RSP_OK]);
            assert_eq!(ids(&e), vec!["appendix", "other.one"]);
        }

        #[test]
        fn prefix_delete_cascades_over_non_matching_descendants() {
            let mut e = VgeEngine::new((9, 20), 1.0);
            run(
                &mut e,
                vec![
                    element("app.root", None, None),
                    // Children whose ids the client never chose — the
                    // vdraw case, where document ids come from the file.
                    element("xY7k", Some("app.root"), None),
                    element("zQ1p", Some("xY7k"), None),
                    element("keep", None, None),
                ],
            );
            run(&mut e, vec![delete("app.", true)]);
            assert_eq!(ids(&e), vec!["keep"], "the whole subtree goes with its root");
        }

        #[test]
        fn prefix_delete_detaches_from_a_surviving_parent() {
            let mut e = VgeEngine::new((9, 20), 1.0);
            run(
                &mut e,
                vec![
                    element("root", None, None),
                    element("root.child", Some("root"), None),
                ],
            );
            // Deletes the child but not the parent, so the parent's
            // children list must not keep a dangling key.
            run(&mut e, vec![delete("root.", true)]);
            assert_eq!(ids(&e), vec!["root"]);
            assert!(
                e.state.elements()["root"].children.is_empty(),
                "surviving parent must not keep a dangling child key"
            );
            // Recreating the same id must work — it would not if the
            // stale key were still listed.
            assert_eq!(
                run(&mut e, vec![element("root.child", Some("root"), None)]),
                vec![RSP_OK]
            );
            assert_eq!(e.state.elements()["root"].children.len(), 1);
        }

        #[test]
        fn empty_prefix_wipes_the_screen_including_anonymous_elements() {
            let mut e = VgeEngine::new((9, 20), 1.0);
            run(
                &mut e,
                vec![
                    element("named", None, None),
                    // Anonymous (§6.1): no id, so no non-empty prefix can
                    // ever name it. The empty prefix is its only reaper
                    // short of eviction or reset.
                    element("", None, None),
                ],
            );
            assert_eq!(e.state.elements().len(), 2);
            run(&mut e, vec![delete("nam", true)]);
            assert_eq!(ids(&e), vec!["<anon>"], "a non-empty prefix cannot match it");
            assert_eq!(run(&mut e, vec![delete("", true)]), vec![RSP_OK]);
            assert!(e.state.elements().is_empty(), "empty prefix takes everything");
        }

        #[test]
        fn prefix_forms_answer_ok_when_nothing_matches() {
            let mut e = VgeEngine::new((9, 20), 1.0);
            // Idempotent cleanup: a client may send these on startup,
            // before it has created anything at all.
            assert_eq!(
                run(&mut e, vec![delete("app.", true), drop_image("app.", true)]),
                vec![RSP_OK, RSP_OK]
            );
            // The exact forms still report a miss, because naming one id
            // that does not exist is a client bug.
            assert_eq!(
                run(&mut e, vec![delete("app.x", false), drop_image("app.x", false)]),
                vec![RSP_ERR, RSP_ERR]
            );
        }

        #[test]
        fn empty_prefix_delete_reclaims_images_exactly_as_clear_all_did() {
            // ClearAll cleared the table and recounted; the prefix form
            // unwinds each element's references incrementally. The net
            // effect on the image table must be identical: Auto images
            // that lose their last drawer go, pinned ones stay, and a
            // never-referenced upload is untouched by either.
            let mut e = VgeEngine::new((9, 20), 1.0);
            run(
                &mut e,
                vec![
                    upload("auto", Retention::Auto),
                    upload("pinned", Retention::Manual),
                    upload("fresh", Retention::Auto),
                    element("a", None, Some("auto")),
                    element("p", None, Some("pinned")),
                ],
            );
            assert_eq!(e.state.shared.images.len(), 3);

            run(&mut e, vec![delete("", true)]);
            assert!(e.state.elements().is_empty());
            assert!(
                !e.state.shared.images.contains_key("auto"),
                "Auto image loses its last reference and is collected"
            );
            assert!(
                e.state.shared.images.contains_key("pinned"),
                "Manual retention is never auto-collected (§8.0)"
            );
            assert!(
                e.state.shared.images.contains_key("fresh"),
                "a never-referenced upload is not collectable (§8.0)"
            );
        }

        #[test]
        fn prefix_drop_image_sweeps_live_and_in_flight_uploads() {
            let mut e = VgeEngine::new((9, 20), 1.0);
            run(
                &mut e,
                vec![
                    upload("app.a", Retention::Manual),
                    upload("app.b", Retention::Auto),
                    upload("other", Retention::Manual),
                ],
            );
            // A chunked upload that has not finalized yet.
            run(
                &mut e,
                vec![Command::UploadImage(UploadImageBody {
                    id: "app.streaming".into(),
                    encoding: 0x01,
                    retention: Retention::Manual,
                    width: 2,
                    height: 2,
                    total_bytes: 16,
                    chunk_offset: 0,
                    is_last: false,
                    data: vec![255u8; 8],
                })],
            );
            assert_eq!(e.pending_uploads.len(), 1);

            assert_eq!(run(&mut e, vec![drop_image("app.", true)]), vec![RSP_OK]);
            assert_eq!(
                e.state.shared.images.keys().collect::<Vec<_>>(),
                vec!["other"],
                "pinned matches go too — DropImage ignores retention (§8.0)"
            );
            assert!(
                e.pending_uploads.is_empty(),
                "an in-flight upload under the prefix is aborted (§8.2)"
            );
            // The id is released, so the same one can be uploaded again.
            assert_eq!(
                run(&mut e, vec![upload("app.streaming", Retention::Auto)]),
                vec![RSP_CHUNK_ACK]
            );
        }
    }
}
