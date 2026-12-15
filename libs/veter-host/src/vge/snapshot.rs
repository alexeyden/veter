//! Binary state snapshot for [`super::state::VgeEngine`] (VSS
//! extension's `VgeFragment` payload). Captures shared image / style
//! tables, both main and alternate element sets, the active-screen
//! flag, and engine-level cell dimensions / scale factor. Designed to
//! round-trip byte-equal so vsd can ship snapshots and the renderer
//! can rebuild engine state without re-parsing any VGE commands.
//!
//! See `doc/session-manager.md` §4.3 for the protocol-level role.
//!
//! The codec reuses `vge_protocol::codec::{Reader, Writer}` and the
//! protocol's typed `DrawCmd` / `ConcreteStyle` codecs (`write_draw_cmd`,
//! `read_draw_cmd`, `write_concrete_style`, `read_concrete_style`).

use std::cell::Cell;
use std::collections::HashMap;

use vge_protocol::codec::{Point as ProtoPoint, Reader, Writer};
use vge_protocol::command::read_draw_cmd;
use vge_protocol::command::read_concrete_style;
use vge_protocol::encode::{write_concrete_style, write_draw_cmd};

use super::state::{Element, ElementSet, SharedTables, UploadedImage, VgeState};

/// Bumped on any breaking change to the binary layout below. Readers also accept versions 5 and 7.
///
/// History:
/// - v8: URL jump targets.
/// - v7: typed app jump actions.
/// - v6: element jump targets and their revision.
/// - v5: per-element tracked `marker` (§9.4) — a marker anchor is live,
///   so the string has to survive an attach or the element stops
///   following its marker on the renderer that took over.
/// - v4: drop `top_of_live_screen` — the line origin `anchor_line`
///   values reference now lives in (and is restored by) the vt100
///   snapshot that always accompanies this fragment.
/// - v3: per-element affine transform (§9.11).
/// - v2: include `top_of_live_screen` so element `anchor_line` values
///   stay aligned with the receiving engine's line tracker.
/// - v1: initial layout.
pub(crate) const SNAPSHOT_KIND_VERSION: u16 = 8;

/// Error returned when a VGE binary snapshot cannot be decoded.
#[derive(Debug, Clone)]
pub enum SnapshotError {
    /// The leading `u16 kind_version` is unsupported.
    /// The current writer uses
    /// [`SNAPSHOT_KIND_VERSION`].
    KindVersionMismatch { got: u16, want: u16 },
    /// A typed primitive could not be decoded (truncated, malformed).
    BadPayload,
    /// All structured frames decoded but extra bytes remain at the
    /// payload tail.
    TrailingBytes,
}

impl std::fmt::Display for SnapshotError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::KindVersionMismatch { got, want } => {
                write!(f, "VGE snapshot kind version mismatch: got {got}, want {want}")
            }
            Self::BadPayload => f.write_str("VGE snapshot payload malformed or truncated"),
            Self::TrailingBytes => f.write_str("VGE snapshot has trailing bytes"),
        }
    }
}

impl std::error::Error for SnapshotError {}

impl SnapshotError {
    /// Whether the payload was written by a different snapshot layout
    /// rather than being damaged — the sender is another build.
    #[must_use]
    pub fn is_version_mismatch(&self) -> bool {
        matches!(self, Self::KindVersionMismatch { .. })
    }
}

impl From<vge_protocol::codec::DecodeError> for SnapshotError {
    fn from(_: vge_protocol::codec::DecodeError) -> Self {
        SnapshotError::BadPayload
    }
}

// ---- VgeState ---------------------------------------------------------

pub(crate) fn encode_state(
    state: &VgeState,
    cell_px: (u16, u16),
    scale_factor: f32,
    out: &mut Vec<u8>,
) {
    let mut w = Writer::new();
    w.u16(SNAPSHOT_KIND_VERSION);

    w.u16(cell_px.0);
    w.u16(cell_px.1);
    w.f32(scale_factor);
    // Element `anchor_line` values are absolute scrollback line
    // indices, so they only mean anything against a matching
    // `top_of_live_screen`. That origin is vt100's (§4.3): a VGE
    // fragment is always applied alongside the vt100 fragment of the
    // same screen, whose restore carries it.

    encode_shared(&state.shared, &mut w);
    encode_element_set(&state.main, &mut w);
    if let Some(alt) = &state.alt {
        w.bool(true);
        encode_element_set(alt, &mut w);
    } else {
        w.bool(false);
    }
    w.bool(state.on_alt);

    out.extend_from_slice(&w.buf);
}

pub(crate) struct DecodedState {
    pub state: VgeState,
    /// The sender's cell metrics. Still on the wire — the reader has
    /// to consume them to reach what follows, and they are useful in a
    /// hexdump — but deliberately *not* installed on restore: metrics
    /// belong to whoever renders. See
    /// `VgeEngine::restore_from_binary_snapshot`.
    #[allow(dead_code)]
    pub cell_px: (u16, u16),
    #[allow(dead_code)]
    pub scale_factor: f32,
}

/// A decoded VGE snapshot, not yet installed. See
/// [`VgeEngine::decode_binary_snapshot`](super::VgeEngine::decode_binary_snapshot).
pub struct VgeSnapshot(pub(crate) DecodedState);

/// `decode_pixels` is the receiving engine's policy: a silent one
/// keeps only the encoded bytes (`VgeEngine::set_auto_reply_commands`).
pub(crate) fn decode_state(
    bytes: &[u8],
    decode_pixels: bool,
) -> Result<DecodedState, SnapshotError> {
    let mut r = Reader::new(bytes);
    let kind = r.u16()?;
    if kind != 5 && kind != 7 && kind != SNAPSHOT_KIND_VERSION {
        return Err(SnapshotError::KindVersionMismatch {
            got: kind,
            want: SNAPSHOT_KIND_VERSION,
        });
    }

    let cell_px = (r.u16()?, r.u16()?);
    let scale_factor = r.f32()?;

    let shared = decode_shared(&mut r, decode_pixels)?;
    let main = decode_element_set(&mut r, kind)?;
    let has_alt = r.bool()?;
    let alt = if has_alt {
        Some(decode_element_set(&mut r, kind)?)
    } else {
        None
    };
    let on_alt = r.bool()?;
    if on_alt && alt.is_none() {
        return Err(SnapshotError::BadPayload);
    }
    if !r.at_end() {
        return Err(SnapshotError::TrailingBytes);
    }

    Ok(DecodedState {
        state: VgeState::from_raw_parts(shared, main, alt, on_alt),
        cell_px,
        scale_factor,
    })
}

// ---- SharedTables -----------------------------------------------------

fn encode_shared(shared: &SharedTables, w: &mut Writer) {
    // Both tables are HashMaps; iterate sorted by id so the encoding is
    // deterministic (same state → byte-identical snapshot).
    w.varu(shared.images.len() as u64);
    let mut images: Vec<_> = shared.images.iter().collect();
    images.sort_by_key(|(id, _)| *id);
    for (id, img) in images {
        w.str(id);
        encode_uploaded_image(img, w);
    }
    w.varu(shared.styles.len() as u64);
    let mut styles: Vec<_> = shared.styles.iter().collect();
    styles.sort_by_key(|(id, _)| *id);
    for (id, style) in styles {
        w.str(id);
        write_concrete_style(w, style);
    }
}

fn decode_shared(r: &mut Reader, decode_pixels: bool) -> Result<SharedTables, SnapshotError> {
    let mut images = HashMap::new();
    let n_images = r.varu()? as usize;
    for _ in 0..n_images {
        let id = r.string()?.to_owned();
        if let Some(img) = decode_uploaded_image(r, decode_pixels)? {
            images.insert(id, img);
        }
    }
    let mut styles = HashMap::new();
    let n_styles = r.varu()? as usize;
    for _ in 0..n_styles {
        let id = r.string()?.to_owned();
        let style = read_concrete_style(r)?;
        styles.insert(id, style);
    }
    Ok(SharedTables { styles, images })
}

// ---- UploadedImage ----------------------------------------------------

fn encode_uploaded_image(img: &UploadedImage, w: &mut Writer) {
    w.u32(img.width);
    w.u32(img.height);
    w.u8(img.source_encoding);
    // Retention is intrinsic to the image (unlike `refs`, which is
    // recomputed from the element tables on restore), so it must ride
    // the snapshot or a reattached renderer would auto-GC a pinned
    // cache. One byte, before the payload.
    w.u8(if img.pinned { 1 } else { 0 });
    w.bytes(&img.source_data);
    // GPU handle is renderer-private. `pixels` is the decoded form of
    // `source_data`, which the receiver decodes again (or, silent,
    // doesn't) — we don't ship either over the wire.
}

/// `None` for an image whose payload does not decode. That is not a
/// malformed snapshot: a silent sender (vsd with a renderer attached)
/// stores uploads having checked only their headers, so a corrupt body
/// the renderer refused at upload time is still in the sender's table.
/// Dropping it leaves this side's table as the renderer that saw the
/// upload left its own — any `DrawImage` naming it draws the §7.5
/// missing-image fill — where refusing the snapshot would cost the
/// whole attach over one picture.
fn decode_uploaded_image(
    r: &mut Reader,
    decode_pixels: bool,
) -> Result<Option<UploadedImage>, SnapshotError> {
    let width = r.u32()?;
    let height = r.u32()?;
    let source_encoding = r.u8()?;
    let pinned = r.u8()? != 0;
    let source_data = r.bytes()?.to_vec();
    if !matches!(source_encoding, 0x01 | 0x02) {
        return Err(SnapshotError::BadPayload);
    }
    let pixels = if decode_pixels {
        super::state::decode_image_pixels(source_encoding, &source_data, width, height)
    } else {
        super::state::check_image_payload(source_encoding, &source_data, width, height)
            .map(|()| Vec::new())
    };
    let Ok(pixels) = pixels else {
        return Ok(None);
    };
    Ok(Some(UploadedImage {
        width,
        height,
        pixels,
        gpu: Cell::new(None),
        source_encoding,
        source_data,
        // Recomputed by the caller once the element tables
        // are in place; see `recompute_image_refs`.
        refs: 0,
        was_referenced: false,
        pinned,
    }))
}

// ---- ElementSet -------------------------------------------------------

fn encode_element_set(set: &ElementSet, w: &mut Writer) {
    w.varu(set.elements.len() as u64);
    // The element table is a HashMap; iterate in creation order so the
    // encoding is deterministic (same state → byte-identical snapshot).
    let mut entries: Vec<(&String, &Element)> = set.elements.iter().collect();
    entries.sort_by_key(|(_, elem)| elem.creation_seq);
    for (key, elem) in entries {
        w.str(key);
        encode_element(elem, w);
    }
    w.u64(set.creation_counter);
    w.u64(set.next_anonymous);
}

fn decode_element_set(r: &mut Reader, kind: u16) -> Result<ElementSet, SnapshotError> {
    let n = r.varu()? as usize;
    let mut elements = HashMap::with_capacity(n);
    for _ in 0..n {
        let key = r.string()?.to_owned();
        let elem = decode_element(r, kind)?;
        elements.insert(key, elem);
    }
    let creation_counter = r.u64()?;
    let next_anonymous = r.u64()?;
    Ok(ElementSet {
        elements,
        creation_counter,
        next_anonymous,
    })
}

// ---- Element ----------------------------------------------------------

fn encode_element(elem: &Element, w: &mut Writer) {
    match &elem.id {
        Some(s) => {
            w.bool(true);
            w.str(s);
        }
        None => w.bool(false),
    }
    w.varu(elem.commands.len() as u64);
    for cmd in &elem.commands {
        write_draw_cmd(w, cmd);
    }
    match &elem.parent {
        Some(s) => {
            w.bool(true);
            w.str(s);
        }
        None => w.bool(false),
    }
    w.varu(elem.children.len() as u64);
    for child in &elem.children {
        w.str(child);
    }
    match &elem.clip_size {
        Some(p) => {
            w.bool(true);
            w.f32(p.x);
            w.f32(p.y);
        }
        None => w.bool(false),
    }
    match &elem.transform {
        Some(t) => {
            w.bool(true);
            w.transform(t);
        }
        None => w.bool(false),
    }
    w.i64(elem.anchor_line);
    w.f32(elem.sub_row);
    match &elem.marker {
        Some(m) => {
            w.bool(true);
            w.str(m);
        }
        None => w.bool(false),
    }
    w.f32(elem.origin_x);
    w.f32(elem.origin_y);
    w.bool(elem.is_visible);
    w.i32(elem.draw_order);
    w.u64(elem.creation_seq);
    w.bool(elem.jumps.is_some());
    if let Some(jumps) = &elem.jumps {
        jumps.write(w);
    }
}

fn decode_element(r: &mut Reader, kind: u16) -> Result<Element, SnapshotError> {
    let id = if r.bool()? {
        Some(r.string()?.to_owned())
    } else {
        None
    };
    let n_cmds = r.varu()? as usize;
    let mut commands = Vec::with_capacity(n_cmds);
    for _ in 0..n_cmds {
        commands.push(read_draw_cmd(r)?);
    }
    let parent = if r.bool()? {
        Some(r.string()?.to_owned())
    } else {
        None
    };
    let n_children = r.varu()? as usize;
    let mut children = Vec::with_capacity(n_children);
    for _ in 0..n_children {
        children.push(r.string()?.to_owned());
    }
    let clip_size = if r.bool()? {
        Some(ProtoPoint {
            x: r.f32()?,
            y: r.f32()?,
        })
    } else {
        None
    };
    let transform = if r.bool()? {
        Some(r.transform()?)
    } else {
        None
    };
    let anchor_line = r.i64()?;
    let sub_row = r.f32()?;
    let marker = if r.bool()? {
        Some(r.string()?.to_owned())
    } else {
        None
    };
    let origin_x = r.f32()?;
    let origin_y = r.f32()?;
    let is_visible = r.bool()?;
    let draw_order = r.i32()?;
    let creation_seq = r.u64()?;
    let jumps = if kind >= 6 && r.bool()? {
        if kind == 7 {
            // Keep existing daemon sessions attachable. Old action IDs
            // have no URL. Drop the hints until the client redraws.
            r.u32()?;
            let mut budget = u64::from(vge_protocol::jump::MAX_JUMP_REGIONS);
            let targets = r.varu()?;
            if targets > budget {
                return Err(SnapshotError::BadPayload);
            }
            for _ in 0..targets {
                r.u32()?;
                match r.u8()? {
                    0 => {}
                    1 | 2 => { r.string()?; }
                    _ => return Err(SnapshotError::BadPayload),
                }
                let count = r.varu()?;
                if count == 0 || count > budget {
                    return Err(SnapshotError::BadPayload);
                }
                budget -= count;
                r.take(count as usize * 16)?;
            }
            None
        } else {
            Some(vge_protocol::jump::JumpTargets::read(r)?)
        }
    } else {
        None
    };
    Ok(Element {
        jumps,
        id,
        commands,
        parent,
        children,
        clip_size,
        transform,
        anchor_line,
        sub_row,
        marker,
        origin_x,
        origin_y,
        is_visible,
        draw_order,
        creation_seq,
    })
}
