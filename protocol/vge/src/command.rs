// Typed command parsing for VGE frames (§3, §6, §7).
//
// Phase II adds the TinyVG-style shape opcodes (FillPolygon, FillPath,
// the four DrawLine* variants, and the three OutlineFill* variants),
// gradient and ref styles, and SetGlobalStyle. Image opcodes remain
// rejected.

use super::codec::{DecodeError, DecodeResult, Point, Reader, Rect, Transform};
use super::frame::*;
use super::path::{read_path_segments, PathSegment};

#[derive(Debug, Copy, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct Color {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum Style {
    Flat(Color),
    LinearGradient {
        p0: Point,
        p1: Point,
        c0: Color,
        c1: Color,
    },
    RadialGradient {
        center: Point,
        outer: Point,
        c_inner: Color,
        c_outer: Color,
    },
    Ref(String),
}

/// A style that can live in the global style table — Style minus Ref.
/// SetGlobalStyle uses this so "no nested refs" is a type-level invariant.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum ConcreteStyle {
    Flat(Color),
    LinearGradient {
        p0: Point,
        p1: Point,
        c0: Color,
        c1: Color,
    },
    RadialGradient {
        center: Point,
        outer: Point,
        c_inner: Color,
        c_outer: Color,
    },
}

impl ConcreteStyle {
    pub fn from_style(s: Style) -> Result<Self, DecodeError> {
        match s {
            Style::Flat(c) => Ok(ConcreteStyle::Flat(c)),
            Style::LinearGradient { p0, p1, c0, c1 } => {
                Ok(ConcreteStyle::LinearGradient { p0, p1, c0, c1 })
            }
            Style::RadialGradient {
                center,
                outer,
                c_inner,
                c_outer,
            } => Ok(ConcreteStyle::RadialGradient {
                center,
                outer,
                c_inner,
                c_outer,
            }),
            Style::Ref(_) => Err(DecodeError::bad_payload()),
        }
    }

    /// Re-wrap as a Style for uniform handling at render time.
    pub fn as_style(&self) -> Style {
        match self {
            ConcreteStyle::Flat(c) => Style::Flat(*c),
            ConcreteStyle::LinearGradient { p0, p1, c0, c1 } => Style::LinearGradient {
                p0: *p0,
                p1: *p1,
                c0: *c0,
                c1: *c1,
            },
            ConcreteStyle::RadialGradient {
                center,
                outer,
                c_inner,
                c_outer,
            } => Style::RadialGradient {
                center: *center,
                outer: *outer,
                c_inner: *c_inner,
                c_outer: *c_outer,
            },
        }
    }
}

#[derive(Debug, Copy, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum Align {
    Left,
    Center,
    Right,
}

#[derive(Debug, Copy, Clone, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct FontStyle(pub u8);

impl FontStyle {
    /// Bold bit (0x01). The phase-1 renderer doesn't yet vary font
    /// weight, so this is parsed but not rendered.
    #[allow(dead_code)]
    pub fn bold(self) -> bool {
        self.0 & 0x01 != 0
    }
    /// Italic bit (0x02). Parsed but not yet rendered.
    #[allow(dead_code)]
    pub fn italic(self) -> bool {
        self.0 & 0x02 != 0
    }
    pub fn underline(self) -> bool {
        self.0 & 0x04 != 0
    }
    pub fn strikethrough(self) -> bool {
        self.0 & 0x08 != 0
    }
}

/// The multiplier that means "the terminal's own font size" — the one
/// the cell grid is drawn at (§7.4).
pub const DEFAULT_FONT_SCALE: f32 = 1.0;

/// Largest multiplier a terminal must accept (§7.4). A cap keeps one
/// bad float from asking the glyph rasteriser for a thousand-pixel em.
pub const MAX_FONT_SCALE: f32 = 64.0;

/// Serde/JSON default for `DrawText::font_scale`, so a document written
/// before the field existed still deserialises.
#[cfg(feature = "serde")]
fn default_font_scale() -> f32 {
    DEFAULT_FONT_SCALE
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum DrawCmd {
    FillRectangles {
        fill: Style,
        rects: Vec<Rect>,
    },
    DrawText {
        origin: Point,
        align: Align,
        fill: Style,
        font_style: FontStyle,
        /// Multiplier on the terminal's own font size (§7.4);
        /// [`DEFAULT_FONT_SCALE`] is the size the cell grid is drawn at.
        /// Always on the wire — omit it in JSON and it reads as 1.0.
        #[cfg_attr(feature = "serde", serde(default = "default_font_scale"))]
        font_scale: f32,
        text: String,
    },
    FillPolygon {
        fill: Style,
        points: Vec<Point>,
    },
    FillPath {
        fill: Style,
        segments: Vec<PathSegment>,
    },
    DrawLines {
        stroke: Style,
        line_width: f32,
        lines: Vec<(Point, Point)>,
    },
    DrawLineLoop {
        stroke: Style,
        line_width: f32,
        points: Vec<Point>,
    },
    DrawLineStrip {
        stroke: Style,
        line_width: f32,
        points: Vec<Point>,
    },
    DrawLinePath {
        stroke: Style,
        line_width: f32,
        segments: Vec<PathSegment>,
    },
    OutlineFillPolygon {
        fill: Style,
        stroke: Style,
        line_width: f32,
        points: Vec<Point>,
    },
    OutlineFillRectangles {
        fill: Style,
        stroke: Style,
        line_width: f32,
        rects: Vec<Rect>,
    },
    OutlineFillPath {
        fill: Style,
        stroke: Style,
        line_width: f32,
        segments: Vec<PathSegment>,
    },
    DrawImage {
        target_rect: Rect,
        image_id: String,
        /// Optional sub-rectangle of the source image, in **source image
        /// pixel** coordinates, to sample and stretch into `target_rect`.
        /// `None` draws the whole image (the original behavior). On the
        /// wire a single flag byte after `image_id` selects presence
        /// (0 = whole image, 1 = a `Rect` of source pixels follows).
        source_rect: Option<Rect>,
    },
}

/// How a top-level element's `origin.y` is turned into an absolute
/// scrollback line (§5.2, §9.4 bits 3–4).
///
/// The default is viewport-relative, which requires the client to know
/// where the viewport is. A client that cannot read a DSR cursor report
/// — anything that is not its pane's foreground program — can't, so the
/// other two modes let it name a position the terminal resolves on its
/// behalf.
#[derive(Debug, Clone, PartialEq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum OriginAnchor {
    /// Default (no flag bit): `origin.y` is relative to the top of the
    /// live screen at command-processing time.
    #[default]
    Viewport,
    /// `bit3`: relative to the cursor row, so negative `y` reaches the
    /// lines above it. Simple, but the caller still has to know how far
    /// the cursor has drifted from the rows it means.
    Cursor,
    /// `bit4`: the most recent row containing this substring. The
    /// application prints a token on the first row it reserved and the
    /// terminal, which owns the grid, resolves it — no cursor
    /// arithmetic and no assumption about the application's live-region
    /// height.
    ///
    /// The anchor is **live** (§9.4): the terminal keeps the string and
    /// re-pins the element whenever a newer copy of it is printed. That
    /// is what carries an element through the sender's repaints, which
    /// print the frame again lower down rather than moving the rows
    /// already on screen. It also means any other row carrying the same
    /// string claims the element, so markers want to be distinctive.
    Marker(String),
}

#[derive(Debug, Clone)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct CreateElementBody {
    pub id: String, // empty = anonymous
    pub commands: Vec<DrawCmd>,
    pub origin: Point,
    pub is_visible: bool,
    pub draw_order: i32,
    /// If `Some`, this element's parent ID (§9.1). MUST be non-empty.
    pub parent: Option<String>,
    /// If `Some`, this element has a clip rect (§9.2) of this size.
    pub size: Option<Point>,
    /// If `Some`, this element's affine transform (§9.11).
    pub transform: Option<Transform>,
    /// How `origin.y` resolves to a scrollback line (§9.4 bits 3–4).
    /// Ignored for child elements, whose origin is parent-relative.
    pub anchor: OriginAnchor,
}

#[derive(Debug, Clone)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct UpdateCommandsBody {
    pub id: String,
    pub commands: Vec<DrawCmd>,
}

#[derive(Debug, Clone)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct UpdateCommandBody {
    pub id: String,
    pub index: usize,
    pub command: DrawCmd,
}

#[derive(Debug, Clone)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum UpdateTextRange {
    Whole,
    Range { start: usize, end: usize },
}

#[derive(Debug, Clone)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct UpdateTextBody {
    pub id: String,
    pub command_index: usize,
    pub range: UpdateTextRange,
    pub replacement: String,
}

/// Image lifetime policy (§8.2), chosen by the uploader.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum Retention {
    /// Reference-counted: the terminal drops the image automatically once
    /// no element draws it — i.e. the moment its reference count falls to
    /// zero after having been positive. The right choice for a one-shot
    /// display that scrolls away and is never referenced again.
    #[default]
    Auto,
    /// Client-managed: never auto-dropped. The image lives until an
    /// explicit `DropImage` (or a table reset). For clients that keep a
    /// cache of images and reference them intermittently — a thumbnail
    /// grid that pages images on and off screen, say — where auto-GC
    /// would collect an image between the moment it leaves view and the
    /// moment it comes back, failing the re-reference.
    Manual,
}

impl Retention {
    /// Wire byte (§8.2): 0 = Auto, 1 = Manual.
    pub fn wire(self) -> u8 {
        match self {
            Retention::Auto => 0,
            Retention::Manual => 1,
        }
    }

    /// Decode a wire byte, or `None` for an unknown value.
    pub fn from_wire(b: u8) -> Option<Self> {
        match b {
            0 => Some(Retention::Auto),
            1 => Some(Retention::Manual),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct UploadImageBody {
    pub id: String,
    /// 0x01 Raw, 0x02 WebP. Kept as raw u8 here so the engine can
    /// decide whether the encoding is supported and surface
    /// `err_image_decode` / `err_bad_payload` cleanly.
    pub encoding: u8,
    /// Lifetime policy (§8.2). Read from every chunk; the terminal
    /// applies it when the image is finalized on the last chunk.
    pub retention: Retention,
    pub width: u32,
    pub height: u32,
    /// Total payload size in bytes (all chunks summed). Repeated in
    /// every chunk so the host can allocate / validate on first contact
    /// without keeping a Begin/Chunk/End state machine.
    pub total_bytes: u32,
    /// Byte offset of this chunk inside the full payload. First chunk
    /// (and single-shot uploads) MUST set this to 0.
    pub chunk_offset: u32,
    /// True on the final chunk. The host finalizes (decodes + registers
    /// the image) only on this transition. For single-shot uploads, set
    /// `chunk_offset = 0`, `is_last = true`, and `data` carries the
    /// whole payload.
    pub is_last: bool,
    /// Bytes for this chunk (NOT the full image — see `total_bytes`).
    pub data: Vec<u8>,
}

#[derive(Debug, Clone)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct UpdateImageBody {
    pub id: String,
    pub command_index: usize,
    pub new_image_id: String,
}

// Spec-driven naming: every command shares the verb, so the
// "variant ends with enum name" pattern is unavoidable.
#[allow(clippy::enum_variant_names)]
#[derive(Debug, Clone)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum Command {
    Probe,
    CreateElement(CreateElementBody),
    /// §6.2. `by_prefix` reinterprets `id` as an id prefix: every element
    /// on the current screen whose id starts with it is deleted, subtree
    /// included. An empty prefix matches everything (this is what retired
    /// `ClearAll`); an empty id is a parse error in the exact form.
    DeleteElement { id: String, by_prefix: bool },
    UpdateCommands(UpdateCommandsBody),
    UpdateCommand(UpdateCommandBody),
    UpdateText(UpdateTextBody),
    UpdateOrigin {
        id: String,
        origin: Point,
        anchor: OriginAnchor,
    },
    UpdateVisibility { id: String, is_visible: bool },
    UpdateDrawOrder { id: String, draw_order: i32 },
    SetGlobalStyle { id: String, style: ConcreteStyle },
    UploadImage(UploadImageBody),
    /// §8.2. `by_prefix` reinterprets `id` as an id prefix, sweeping
    /// finalized images and aborting in-progress uploads alike. An empty
    /// prefix matches the whole table — which both screens share, so it
    /// reaches further than an element delete does.
    DropImage { id: String, by_prefix: bool },
    UpdateImage(UpdateImageBody),
    UpdateSize { id: String, new_size: Point },
    UpdateTransform { id: String, transform: Transform },
    /// §15. Ask what the terminal painted under a point. The point is
    /// in the sender's own viewport-relative cell coordinates (§5.1)
    /// and may be fractional: a client with pixel-resolution mouse
    /// reports (DECSET 1016) divides by the probe's `cell_pixel_*` to
    /// get here. Answered with a `HitResponse` (§4) naming the
    /// topmost `DrawText` / `DrawImage` under it, scoped to the
    /// sender's own elements.
    QueryHit { point: Point },
    OpenUrl { url: String },
    /// Replace the named element's app jump targets (§16).
    SetJumpTargets {
        id: String,
        jumps: crate::jump::JumpTargets,
    },
}

const MAX_ID_BYTES: usize = 64;

fn read_id(r: &mut Reader<'_>, allow_empty: bool) -> DecodeResult<String> {
    let s = r.string()?;
    if !allow_empty && s.is_empty() {
        return Err(DecodeError::bad_payload());
    }
    if s.len() > MAX_ID_BYTES {
        return Err(DecodeError::bad_payload());
    }
    Ok(s.to_owned())
}

/// `bit0` of the flags byte the two prefix-capable commands lead with
/// (§6.2 / §8.2): the id names a prefix rather than one entry.
pub const FLAG_BY_PREFIX: u8 = 0b1;

/// Body shared by `DeleteElement` (§6.2) and `DropImage` (§8.2):
/// a mandatory flags byte, then the id it qualifies.
///
/// The byte leads rather than trailing (unlike `CreateElement`'s optional
/// `extra_flags` block, §9.4) because it decides how the *next* field is
/// validated: an empty id is legal as a match-everything prefix but a
/// parse error in the exact form (§6.8). Reading flags first keeps that a
/// single forward pass with no re-validation.
fn read_targeted_id(r: &mut Reader<'_>) -> DecodeResult<(String, bool)> {
    let flags = r.u8()?;
    if flags & !FLAG_BY_PREFIX != 0 {
        return Err(DecodeError::bad_payload());
    }
    let by_prefix = flags & FLAG_BY_PREFIX != 0;
    let id = read_id(r, by_prefix)?;
    if !r.at_end() {
        return Err(DecodeError::bad_payload());
    }
    Ok((id, by_prefix))
}

fn read_color(r: &mut Reader<'_>) -> DecodeResult<Color> {
    let fmt = r.u8()?;
    match fmt {
        COLOR_RGBA8888 => {
            let rb = r.u8()?;
            let gb = r.u8()?;
            let bb = r.u8()?;
            let ab = r.u8()?;
            Ok(Color {
                r: rb as f32 / 255.0,
                g: gb as f32 / 255.0,
                b: bb as f32 / 255.0,
                a: ab as f32 / 255.0,
            })
        }
        COLOR_RGB565 => {
            let packed = r.u16()?;
            let r5 = (packed >> 11) & 0x1F;
            let g6 = (packed >> 5) & 0x3F;
            let b5 = packed & 0x1F;
            Ok(Color {
                r: r5 as f32 / 31.0,
                g: g6 as f32 / 63.0,
                b: b5 as f32 / 31.0,
                a: 1.0,
            })
        }
        _ => Err(DecodeError::bad_payload()),
    }
}

/// Read a Style (§7.3). All four kinds are supported. `Style::Ref` only
/// makes sense in client-supplied draw commands; SetGlobalStyle uses
/// `read_concrete_style` which rejects refs at decode time.
fn read_style(r: &mut Reader<'_>) -> DecodeResult<Style> {
    let kind = r.u8()?;
    match kind {
        STYLE_FLAT => Ok(Style::Flat(read_color(r)?)),
        STYLE_LINEAR_GRADIENT => {
            let p0 = r.point()?;
            let p1 = r.point()?;
            let c0 = read_color(r)?;
            let c1 = read_color(r)?;
            Ok(Style::LinearGradient { p0, p1, c0, c1 })
        }
        STYLE_RADIAL_GRADIENT => {
            let center = r.point()?;
            let outer = r.point()?;
            let c_inner = read_color(r)?;
            let c_outer = read_color(r)?;
            Ok(Style::RadialGradient {
                center,
                outer,
                c_inner,
                c_outer,
            })
        }
        STYLE_REF => {
            let id = r.string()?;
            if id.is_empty() || id.len() > MAX_ID_BYTES {
                return Err(DecodeError::bad_payload());
            }
            Ok(Style::Ref(id.to_owned()))
        }
        _ => Err(DecodeError::bad_payload()),
    }
}

/// Like `read_style` but rejects `Style::Ref`. Used by SetGlobalStyle
/// where nested refs are forbidden by §7.3.
pub fn read_concrete_style(r: &mut Reader<'_>) -> DecodeResult<ConcreteStyle> {
    ConcreteStyle::from_style(read_style(r)?)
}

/// Validate a stroke line_width: finite and non-negative. Negative or NaN
/// values would propagate into femtovg as garbage strokes.
fn validate_line_width(w: f32) -> DecodeResult<f32> {
    if !w.is_finite() || w < 0.0 {
        return Err(DecodeError::bad_payload());
    }
    Ok(w)
}

/// A font multiplier must be a real, positive number no larger than
/// [`MAX_FONT_SCALE`] (§7.4). Zero would make the run invisible but
/// still pickable, and a wild value is a rasteriser hazard, so both
/// are `err_bad_payload` rather than something to clamp silently.
fn validate_font_scale(s: f32) -> DecodeResult<f32> {
    if !s.is_finite() || s <= 0.0 || s > MAX_FONT_SCALE {
        return Err(DecodeError::bad_payload());
    }
    Ok(s)
}

pub fn read_draw_cmd(r: &mut Reader<'_>) -> DecodeResult<DrawCmd> {
    let op = r.u8()?;
    match op {
        OP_FILL_RECTANGLES => {
            let fill = read_style(r)?;
            let n = r.varu()? as usize;
            let mut rects = Vec::with_capacity(n);
            for _ in 0..n {
                rects.push(r.rect()?);
            }
            Ok(DrawCmd::FillRectangles { fill, rects })
        }
        OP_DRAW_TEXT => {
            let origin = r.point()?;
            let align_byte = r.u8()?;
            let align = match align_byte {
                0 => Align::Left,
                1 => Align::Center,
                2 => Align::Right,
                _ => return Err(DecodeError::bad_payload()),
            };
            let fill = read_style(r)?;
            let font_style = FontStyle(r.u8()?);
            let font_scale = validate_font_scale(r.f32()?)?;
            let text = r.string()?.to_owned();
            Ok(DrawCmd::DrawText {
                origin,
                align,
                fill,
                font_style,
                font_scale,
                text,
            })
        }
        OP_FILL_POLYGON => {
            let fill = read_style(r)?;
            let n = r.varu()? as usize;
            if n < 3 {
                return Err(DecodeError::bad_payload());
            }
            let mut points = Vec::with_capacity(n);
            for _ in 0..n {
                points.push(r.point()?);
            }
            Ok(DrawCmd::FillPolygon { fill, points })
        }
        OP_FILL_PATH => {
            let fill = read_style(r)?;
            let segments = read_path_segments(r)?;
            Ok(DrawCmd::FillPath { fill, segments })
        }
        OP_DRAW_LINES => {
            let stroke = read_style(r)?;
            let line_width = validate_line_width(r.f32()?)?;
            let n = r.varu()? as usize;
            let mut lines = Vec::with_capacity(n);
            for _ in 0..n {
                let a = r.point()?;
                let b = r.point()?;
                lines.push((a, b));
            }
            Ok(DrawCmd::DrawLines {
                stroke,
                line_width,
                lines,
            })
        }
        OP_DRAW_LINE_LOOP | OP_DRAW_LINE_STRIP => {
            let stroke = read_style(r)?;
            let line_width = validate_line_width(r.f32()?)?;
            let n = r.varu()? as usize;
            if n < 2 {
                return Err(DecodeError::bad_payload());
            }
            let mut points = Vec::with_capacity(n);
            for _ in 0..n {
                points.push(r.point()?);
            }
            if op == OP_DRAW_LINE_LOOP {
                Ok(DrawCmd::DrawLineLoop {
                    stroke,
                    line_width,
                    points,
                })
            } else {
                Ok(DrawCmd::DrawLineStrip {
                    stroke,
                    line_width,
                    points,
                })
            }
        }
        OP_DRAW_LINE_PATH => {
            let stroke = read_style(r)?;
            let line_width = validate_line_width(r.f32()?)?;
            let segments = read_path_segments(r)?;
            Ok(DrawCmd::DrawLinePath {
                stroke,
                line_width,
                segments,
            })
        }
        OP_OUTLINE_FILL_POLYGON => {
            let fill = read_style(r)?;
            let stroke = read_style(r)?;
            let line_width = validate_line_width(r.f32()?)?;
            let n = r.varu()? as usize;
            if n < 3 {
                return Err(DecodeError::bad_payload());
            }
            let mut points = Vec::with_capacity(n);
            for _ in 0..n {
                points.push(r.point()?);
            }
            Ok(DrawCmd::OutlineFillPolygon {
                fill,
                stroke,
                line_width,
                points,
            })
        }
        OP_OUTLINE_FILL_RECTANGLES => {
            let fill = read_style(r)?;
            let stroke = read_style(r)?;
            let line_width = validate_line_width(r.f32()?)?;
            let n = r.varu()? as usize;
            let mut rects = Vec::with_capacity(n);
            for _ in 0..n {
                rects.push(r.rect()?);
            }
            Ok(DrawCmd::OutlineFillRectangles {
                fill,
                stroke,
                line_width,
                rects,
            })
        }
        OP_OUTLINE_FILL_PATH => {
            let fill = read_style(r)?;
            let stroke = read_style(r)?;
            let line_width = validate_line_width(r.f32()?)?;
            let segments = read_path_segments(r)?;
            Ok(DrawCmd::OutlineFillPath {
                fill,
                stroke,
                line_width,
                segments,
            })
        }
        OP_DRAW_IMAGE => {
            let target_rect = r.rect()?;
            let image_id = read_id(r, false)?;
            // Optional source rect (§7). One flag byte: 0 = whole image,
            // 1 = a source-pixel Rect follows. Reject anything else so the
            // reserved values stay open.
            let source_rect = match r.u8()? {
                0 => None,
                1 => {
                    let sr = r.rect()?;
                    if !sr.x.is_finite()
                        || !sr.y.is_finite()
                        || !sr.w.is_finite()
                        || !sr.h.is_finite()
                        || sr.x < 0.0
                        || sr.y < 0.0
                        || sr.w <= 0.0
                        || sr.h <= 0.0
                    {
                        return Err(DecodeError::bad_payload());
                    }
                    Some(sr)
                }
                _ => return Err(DecodeError::bad_payload()),
            };
            Ok(DrawCmd::DrawImage {
                target_rect,
                image_id,
                source_rect,
            })
        }
        _ => Err(DecodeError::bad_payload()),
    }
}

fn read_commands(r: &mut Reader<'_>) -> DecodeResult<Vec<DrawCmd>> {
    let n = r.varu()? as usize;
    let mut v = Vec::with_capacity(n);
    for _ in 0..n {
        v.push(read_draw_cmd(r)?);
    }
    Ok(v)
}

pub fn parse(frame_type: u8, body: &[u8]) -> Result<Command, u16> {
    let mut r = Reader::new(body);
    match frame_type {
        CMD_PROBE => {
            // Body is empty (§2.1). Tolerate trailing bytes? Spec doesn't
            // forbid them explicitly but we're strict.
            if !r.at_end() {
                return Err(ERR_BAD_PAYLOAD);
            }
            Ok(Command::Probe)
        }
        CMD_CREATE_ELEMENT => {
            let id = read_id(&mut r, true)?;
            let commands = read_commands(&mut r)?;
            let origin = r.point()?;
            let is_visible = r.u8()? != 0;
            let draw_order = r.i32()?;
            // §9.4 optional trailing block. Presence is decided strictly
            // by remaining body bytes — old/v1 clients omit this entirely.
            let mut parent: Option<String> = None;
            let mut size: Option<Point> = None;
            let mut transform: Option<Transform> = None;
            let mut anchor = OriginAnchor::Viewport;
            if !r.at_end() {
                let extra_flags = r.u8()?;
                // Reserved bits must be zero.
                if extra_flags & !0b11111 != 0 {
                    return Err(ERR_BAD_PAYLOAD);
                }
                // bit3 and bit4 name the same thing two ways, so setting
                // both is a client bug rather than a composition.
                if extra_flags & 0b01000 != 0 && extra_flags & 0b10000 != 0 {
                    return Err(ERR_BAD_PAYLOAD);
                }
                if extra_flags & 0b001 != 0 {
                    parent = Some(read_id(&mut r, false)?);
                }
                if extra_flags & 0b010 != 0 {
                    let p = r.point()?;
                    if !p.x.is_finite() || !p.y.is_finite() || p.x < 0.0 || p.y < 0.0 {
                        return Err(ERR_BAD_PAYLOAD);
                    }
                    size = Some(p);
                }
                if extra_flags & 0b100 != 0 {
                    let t = r.transform()?;
                    if !t.is_finite() {
                        return Err(ERR_BAD_PAYLOAD);
                    }
                    transform = Some(t);
                }
                if extra_flags & 0b01000 != 0 {
                    anchor = OriginAnchor::Cursor;
                }
                if extra_flags & 0b10000 != 0 {
                    anchor = OriginAnchor::Marker(read_id(&mut r, false)?);
                }
            }
            if !r.at_end() {
                return Err(ERR_BAD_PAYLOAD);
            }
            Ok(Command::CreateElement(CreateElementBody {
                id,
                commands,
                origin,
                is_visible,
                draw_order,
                parent,
                size,
                transform,
                anchor,
            }))
        }
        CMD_DELETE_ELEMENT => {
            let (id, by_prefix) = read_targeted_id(&mut r)?;
            Ok(Command::DeleteElement { id, by_prefix })
        }
        CMD_UPDATE_COMMANDS => {
            let id = read_id(&mut r, false)?;
            let commands = read_commands(&mut r)?;
            if !r.at_end() {
                return Err(ERR_BAD_PAYLOAD);
            }
            Ok(Command::UpdateCommands(UpdateCommandsBody { id, commands }))
        }
        CMD_UPDATE_COMMAND => {
            let id = read_id(&mut r, false)?;
            let index = r.varu()? as usize;
            let command = read_draw_cmd(&mut r)?;
            if !r.at_end() {
                return Err(ERR_BAD_PAYLOAD);
            }
            Ok(Command::UpdateCommand(UpdateCommandBody {
                id,
                index,
                command,
            }))
        }
        CMD_UPDATE_TEXT => {
            let id = read_id(&mut r, false)?;
            let command_index = r.varu()? as usize;
            let mode = r.u8()?;
            let range = match mode {
                0 => UpdateTextRange::Whole,
                1 => {
                    let start = r.varu()? as usize;
                    let end = r.varu()? as usize;
                    UpdateTextRange::Range { start, end }
                }
                _ => return Err(ERR_BAD_PAYLOAD),
            };
            let replacement = r.string()?.to_owned();
            if !r.at_end() {
                return Err(ERR_BAD_PAYLOAD);
            }
            Ok(Command::UpdateText(UpdateTextBody {
                id,
                command_index,
                range,
                replacement,
            }))
        }
        CMD_UPDATE_ORIGIN => {
            let id = read_id(&mut r, false)?;
            let origin = r.point()?;
            // §6.6 — the same optional trailing flags byte CreateElement
            // takes, decided by body length. Only the anchor bits are
            // meaningful here; parent / size / transform are not
            // re-pinnable through this command.
            let mut anchor = OriginAnchor::Viewport;
            if !r.at_end() {
                let extra_flags = r.u8()?;
                if extra_flags & !0b11000 != 0 {
                    return Err(ERR_BAD_PAYLOAD);
                }
                if extra_flags & 0b01000 != 0 && extra_flags & 0b10000 != 0 {
                    return Err(ERR_BAD_PAYLOAD);
                }
                if extra_flags & 0b01000 != 0 {
                    anchor = OriginAnchor::Cursor;
                }
                if extra_flags & 0b10000 != 0 {
                    anchor = OriginAnchor::Marker(read_id(&mut r, false)?);
                }
            }
            if !r.at_end() {
                return Err(ERR_BAD_PAYLOAD);
            }
            Ok(Command::UpdateOrigin { id, origin, anchor })
        }
        CMD_UPDATE_VISIBILITY => {
            let id = read_id(&mut r, false)?;
            let is_visible = r.u8()? != 0;
            if !r.at_end() {
                return Err(ERR_BAD_PAYLOAD);
            }
            Ok(Command::UpdateVisibility { id, is_visible })
        }
        CMD_UPDATE_DRAW_ORDER => {
            let id = read_id(&mut r, false)?;
            let draw_order = r.i32()?;
            if !r.at_end() {
                return Err(ERR_BAD_PAYLOAD);
            }
            Ok(Command::UpdateDrawOrder { id, draw_order })
        }
        CMD_SET_GLOBAL_STYLE => {
            let id = read_id(&mut r, false)?;
            let style = read_concrete_style(&mut r)?;
            if !r.at_end() {
                return Err(ERR_BAD_PAYLOAD);
            }
            Ok(Command::SetGlobalStyle { id, style })
        }
        CMD_UPLOAD_IMAGE => {
            let id = read_id(&mut r, false)?;
            let encoding = r.u8()?;
            let width = r.u32()?;
            let height = r.u32()?;
            let total_bytes = r.u32()?;
            let chunk_offset = r.u32()?;
            let is_last = r.bool()?;
            let retention = Retention::from_wire(r.u8()?).ok_or(ERR_BAD_PAYLOAD)?;
            let data = r.bytes()?.to_vec();
            if !r.at_end() {
                return Err(ERR_BAD_PAYLOAD);
            }
            Ok(Command::UploadImage(UploadImageBody {
                id,
                encoding,
                retention,
                width,
                height,
                total_bytes,
                chunk_offset,
                is_last,
                data,
            }))
        }
        CMD_DROP_IMAGE => {
            let (id, by_prefix) = read_targeted_id(&mut r)?;
            Ok(Command::DropImage { id, by_prefix })
        }
        CMD_UPDATE_IMAGE => {
            let id = read_id(&mut r, false)?;
            let command_index = r.varu()? as usize;
            let new_image_id = read_id(&mut r, false)?;
            if !r.at_end() {
                return Err(ERR_BAD_PAYLOAD);
            }
            Ok(Command::UpdateImage(UpdateImageBody {
                id,
                command_index,
                new_image_id,
            }))
        }
        CMD_UPDATE_SIZE => {
            let id = read_id(&mut r, false)?;
            let new_size = r.point()?;
            if !new_size.x.is_finite() || !new_size.y.is_finite()
                || new_size.x < 0.0 || new_size.y < 0.0
            {
                return Err(ERR_BAD_PAYLOAD);
            }
            if !r.at_end() {
                return Err(ERR_BAD_PAYLOAD);
            }
            Ok(Command::UpdateSize { id, new_size })
        }
        CMD_OPEN_URL => {
            let url = r.string()?;
            if !r.at_end() || !crate::jump::valid_url(url) {
                return Err(ERR_BAD_PAYLOAD);
            }
            Ok(Command::OpenUrl { url: url.into() })
        }
        CMD_SET_JUMP_TARGETS => {
            let id = read_id(&mut r, false)?;
            let jumps = crate::jump::JumpTargets::read(&mut r)?;
            if !r.at_end() {
                return Err(ERR_BAD_PAYLOAD);
            }
            Ok(Command::SetJumpTargets { id, jumps })
        }
        CMD_QUERY_HIT => {
            let point = r.point()?;
            if !point.x.is_finite() || !point.y.is_finite() {
                return Err(ERR_BAD_PAYLOAD);
            }
            if !r.at_end() {
                return Err(ERR_BAD_PAYLOAD);
            }
            Ok(Command::QueryHit { point })
        }
        CMD_UPDATE_TRANSFORM => {
            let id = read_id(&mut r, false)?;
            let transform = r.transform()?;
            if !transform.is_finite() {
                return Err(ERR_BAD_PAYLOAD);
            }
            if !r.at_end() {
                return Err(ERR_BAD_PAYLOAD);
            }
            Ok(Command::UpdateTransform { id, transform })
        }
        _ => Err(ERR_UNKNOWN_COMMAND),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::Writer;

    fn flat_white() -> Vec<u8> {
        let mut w = Writer::new();
        w.u8(STYLE_FLAT);
        w.u8(COLOR_RGBA8888);
        w.u8(0xFF);
        w.u8(0xFF);
        w.u8(0xFF);
        w.u8(0xFF);
        w.buf
    }

    #[test]
    fn probe_round_trip() {
        let cmd = parse(CMD_PROBE, &[]).unwrap();
        assert!(matches!(cmd, Command::Probe));
    }

    #[test]
    fn create_element_with_rect() {
        let mut w = Writer::new();
        w.str("foo");
        w.varu(1); // n_commands
        w.u8(OP_FILL_RECTANGLES);
        w.buf.extend_from_slice(&flat_white());
        w.varu(1); // n_rects
        w.f32(0.0);
        w.f32(0.0);
        w.f32(2.0);
        w.f32(1.0);
        // origin
        w.f32(5.0);
        w.f32(3.0);
        // is_visible
        w.u8(1);
        // draw_order
        for b in 0i32.to_le_bytes() {
            w.u8(b);
        }
        let cmd = parse(CMD_CREATE_ELEMENT, &w.buf).unwrap();
        match cmd {
            Command::CreateElement(b) => {
                assert_eq!(b.id, "foo");
                assert_eq!(b.commands.len(), 1);
                assert_eq!(b.origin, Point { x: 5.0, y: 3.0 });
                assert!(b.is_visible);
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn unknown_opcode_in_create_fails() {
        let mut w = Writer::new();
        w.str("a");
        w.varu(1);
        w.u8(0x99); // unknown op
        // The parse for this opcode will fail before reading the rest of
        // the body; that's what we want.
        assert!(matches!(parse(CMD_CREATE_ELEMENT, &w.buf), Err(ERR_BAD_PAYLOAD)));
    }

    #[test]
    fn unknown_command_returns_error() {
        assert!(matches!(parse(0x77, &[]), Err(ERR_UNKNOWN_COMMAND)));
    }

    fn empty_element_prefix(id: &str) -> Writer {
        let mut w = Writer::new();
        w.str(id);
        w.varu(0); // n_commands
        w.f32(0.0); // origin
        w.f32(0.0);
        w.u8(1); // is_visible
        for b in 0i32.to_le_bytes() {
            w.u8(b);
        }
        w
    }

    fn write_transform_floats(w: &mut Writer, t: [f32; 6]) {
        for v in t {
            w.f32(v);
        }
    }

    #[test]
    fn create_element_with_transform_flag() {
        let mut w = empty_element_prefix("rot");
        w.u8(0b100); // extra_flags: has_transform
        write_transform_floats(&mut w, [0.0, 1.0, -1.0, 0.0, 2.0, 3.0]);
        match parse(CMD_CREATE_ELEMENT, &w.buf).unwrap() {
            Command::CreateElement(b) => {
                let t = b.transform.unwrap();
                assert_eq!((t.a, t.b, t.c, t.d, t.e, t.f), (0.0, 1.0, -1.0, 0.0, 2.0, 3.0));
                assert!(b.parent.is_none());
                assert!(b.size.is_none());
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn create_element_all_extra_flags() {
        let mut w = empty_element_prefix("full");
        w.u8(0b111); // parent + size + transform
        w.str("root");
        w.f32(10.0); // size
        w.f32(5.0);
        write_transform_floats(&mut w, [1.0, 0.0, 0.0, 1.0, 0.5, 0.5]);
        match parse(CMD_CREATE_ELEMENT, &w.buf).unwrap() {
            Command::CreateElement(b) => {
                assert_eq!(b.parent.as_deref(), Some("root"));
                assert_eq!(b.size, Some(Point { x: 10.0, y: 5.0 }));
                assert!(b.transform.is_some());
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn create_element_non_finite_transform_rejected() {
        let mut w = empty_element_prefix("bad");
        w.u8(0b100);
        write_transform_floats(&mut w, [1.0, 0.0, 0.0, 1.0, f32::NAN, 0.0]);
        assert!(matches!(parse(CMD_CREATE_ELEMENT, &w.buf), Err(ERR_BAD_PAYLOAD)));
    }

    #[test]
    fn create_element_truncated_transform_rejected() {
        let mut w = empty_element_prefix("trunc");
        w.u8(0b100);
        // Only 4 of the 6 floats.
        w.f32(1.0);
        w.f32(0.0);
        w.f32(0.0);
        w.f32(1.0);
        assert!(matches!(parse(CMD_CREATE_ELEMENT, &w.buf), Err(ERR_BAD_PAYLOAD)));
    }

    #[test]
    fn create_element_reserved_extra_flag_rejected() {
        let mut w = empty_element_prefix("resv");
        w.u8(0b100000); // bit5 — still reserved (bits 3 and 4 are anchors)
        assert!(matches!(parse(CMD_CREATE_ELEMENT, &w.buf), Err(ERR_BAD_PAYLOAD)));
    }

    #[test]
    fn create_element_default_anchor_is_viewport() {
        // A body with no trailing block must keep meaning exactly what
        // it meant before the anchor bits existed.
        let w = empty_element_prefix("plain");
        match parse(CMD_CREATE_ELEMENT, &w.buf).unwrap() {
            Command::CreateElement(b) => assert_eq!(b.anchor, OriginAnchor::Viewport),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn create_element_cursor_anchor_parses() {
        let mut w = empty_element_prefix("cur");
        w.u8(0b01000);
        match parse(CMD_CREATE_ELEMENT, &w.buf).unwrap() {
            Command::CreateElement(b) => assert_eq!(b.anchor, OriginAnchor::Cursor),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn create_element_marker_anchor_parses_after_the_other_fields() {
        // The marker string is the last optional field, so it has to
        // survive the presence of the ones before it.
        let mut w = empty_element_prefix("mark");
        w.u8(0b10010); // has_size + marker
        w.f32(4.0);
        w.f32(2.0);
        w.str("<<vge-anchor>>");
        match parse(CMD_CREATE_ELEMENT, &w.buf).unwrap() {
            Command::CreateElement(b) => {
                assert_eq!(b.size.map(|p| (p.x, p.y)), Some((4.0, 2.0)));
                assert_eq!(b.anchor, OriginAnchor::Marker("<<vge-anchor>>".into()));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn create_element_rejects_both_anchor_bits() {
        // Cursor and marker name the same thing two ways; asking for
        // both is a client bug, not a composition.
        let mut w = empty_element_prefix("both");
        w.u8(0b11000);
        w.str("tok");
        assert!(matches!(parse(CMD_CREATE_ELEMENT, &w.buf), Err(ERR_BAD_PAYLOAD)));
    }

    #[test]
    fn update_origin_carries_an_anchor() {
        let mut w = Writer::new();
        w.str("el");
        w.f32(1.0);
        w.f32(-3.0);
        w.u8(0b10000);
        w.str("tok");
        match parse(CMD_UPDATE_ORIGIN, &w.buf).unwrap() {
            Command::UpdateOrigin { id, origin, anchor } => {
                assert_eq!(id, "el");
                assert_eq!(origin.y, -3.0);
                assert_eq!(anchor, OriginAnchor::Marker("tok".into()));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn update_origin_without_flags_still_parses() {
        let mut w = Writer::new();
        w.str("el");
        w.f32(0.0);
        w.f32(2.0);
        match parse(CMD_UPDATE_ORIGIN, &w.buf).unwrap() {
            Command::UpdateOrigin { anchor, .. } => {
                assert_eq!(anchor, OriginAnchor::Viewport)
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn update_origin_rejects_non_anchor_flags() {
        // parent / size / transform are not re-pinnable through
        // UpdateOrigin, so their bits are meaningless here.
        let mut w = Writer::new();
        w.str("el");
        w.f32(0.0);
        w.f32(0.0);
        w.u8(0b001);
        assert!(matches!(parse(CMD_UPDATE_ORIGIN, &w.buf), Err(ERR_BAD_PAYLOAD)));
    }

    #[test]
    fn update_transform_parses() {
        let mut w = Writer::new();
        w.str("el");
        write_transform_floats(&mut w, [0.5, 0.0, 0.0, 0.5, -1.0, 1.0]);
        match parse(CMD_UPDATE_TRANSFORM, &w.buf).unwrap() {
            Command::UpdateTransform { id, transform } => {
                assert_eq!(id, "el");
                assert_eq!(transform.a, 0.5);
                assert_eq!(transform.e, -1.0);
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn update_transform_empty_id_rejected() {
        let mut w = Writer::new();
        w.str("");
        write_transform_floats(&mut w, [1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
        assert!(matches!(parse(CMD_UPDATE_TRANSFORM, &w.buf), Err(ERR_BAD_PAYLOAD)));
    }

    #[test]
    fn update_transform_non_finite_rejected() {
        let mut w = Writer::new();
        w.str("el");
        write_transform_floats(&mut w, [f32::INFINITY, 0.0, 0.0, 1.0, 0.0, 0.0]);
        assert!(matches!(parse(CMD_UPDATE_TRANSFORM, &w.buf), Err(ERR_BAD_PAYLOAD)));
    }

    fn linear_grad_bytes() -> Vec<u8> {
        let mut w = Writer::new();
        w.u8(STYLE_LINEAR_GRADIENT);
        w.f32(0.0);
        w.f32(0.0); // p0
        w.f32(1.0);
        w.f32(1.0); // p1
        w.u8(COLOR_RGBA8888);
        w.u8(0xFF);
        w.u8(0x00);
        w.u8(0x00);
        w.u8(0xFF); // c0 red
        w.u8(COLOR_RGBA8888);
        w.u8(0x00);
        w.u8(0x00);
        w.u8(0xFF);
        w.u8(0xFF); // c1 blue
        w.buf
    }

    #[test]
    fn linear_gradient_decodes() {
        // Wrap the style inside a FillRectangles command so we hit the
        // top-level read_draw_cmd entry point.
        let mut w = Writer::new();
        w.u8(OP_FILL_RECTANGLES);
        w.buf.extend_from_slice(&linear_grad_bytes());
        w.varu(0);
        let mut r = Reader::new(&w.buf);
        let cmd = read_draw_cmd(&mut r).unwrap();
        match cmd {
            DrawCmd::FillRectangles {
                fill: Style::LinearGradient { c0, c1, .. },
                ..
            } => {
                assert!((c0.r - 1.0).abs() < 1e-3);
                assert!((c1.b - 1.0).abs() < 1e-3);
            }
            _ => panic!("expected linear gradient"),
        }
    }

    #[test]
    fn ref_style_decodes() {
        let mut w = Writer::new();
        w.u8(STYLE_REF);
        w.str("accent");
        let mut r = Reader::new(&w.buf);
        let s = read_style(&mut r).unwrap();
        match s {
            Style::Ref(id) => assert_eq!(id, "accent"),
            _ => panic!("expected ref"),
        }
    }

    #[test]
    fn empty_ref_id_rejected() {
        let mut w = Writer::new();
        w.u8(STYLE_REF);
        w.str("");
        let mut r = Reader::new(&w.buf);
        assert!(read_style(&mut r).is_err());
    }

    #[test]
    fn set_global_style_with_flat() {
        let mut w = Writer::new();
        w.str("theme/accent");
        w.u8(STYLE_FLAT);
        w.u8(COLOR_RGBA8888);
        w.u8(0xFF);
        w.u8(0xAA);
        w.u8(0x33);
        w.u8(0xFF);
        let cmd = parse(CMD_SET_GLOBAL_STYLE, &w.buf).unwrap();
        match cmd {
            Command::SetGlobalStyle { id, style } => {
                assert_eq!(id, "theme/accent");
                assert!(matches!(style, ConcreteStyle::Flat(_)));
            }
            _ => panic!("expected set_global_style"),
        }
    }

    #[test]
    fn set_global_style_rejects_ref() {
        let mut w = Writer::new();
        w.str("a");
        w.u8(STYLE_REF);
        w.str("b");
        assert!(matches!(
            parse(CMD_SET_GLOBAL_STYLE, &w.buf),
            Err(ERR_BAD_PAYLOAD)
        ));
    }

    #[test]
    fn fill_polygon_min_3_points() {
        let mut w = Writer::new();
        w.u8(OP_FILL_POLYGON);
        w.buf.extend_from_slice(&flat_white());
        w.varu(2); // only 2 points
        w.f32(0.0);
        w.f32(0.0);
        w.f32(1.0);
        w.f32(1.0);
        let mut r = Reader::new(&w.buf);
        assert!(read_draw_cmd(&mut r).is_err());
    }

    #[test]
    fn line_width_negative_rejected() {
        let mut w = Writer::new();
        w.u8(OP_DRAW_LINES);
        w.buf.extend_from_slice(&flat_white());
        w.f32(-0.5); // negative line_width
        w.varu(0);
        let mut r = Reader::new(&w.buf);
        assert!(read_draw_cmd(&mut r).is_err());
    }

    #[test]
    fn outline_fill_path_decodes() {
        let mut w = Writer::new();
        w.u8(OP_OUTLINE_FILL_PATH);
        w.buf.extend_from_slice(&flat_white()); // fill
        w.buf.extend_from_slice(&flat_white()); // stroke
        w.f32(0.1); // line_width
        w.varu(1); // n_segments
        w.f32(0.0);
        w.f32(0.0); // start
        w.varu(1); // n_nodes
        w.u8(0); // LineTo
        w.f32(1.0);
        w.f32(1.0);
        let mut r = Reader::new(&w.buf);
        let cmd = read_draw_cmd(&mut r).unwrap();
        assert!(matches!(cmd, DrawCmd::OutlineFillPath { .. }));
    }

    /// A `DrawText` body with the given multiplier, ready for
    /// `read_draw_cmd`.
    fn sized_text_bytes(scale: f32) -> Vec<u8> {
        let mut w = Writer::new();
        w.u8(OP_DRAW_TEXT);
        w.f32(0.0);
        w.f32(0.0); // origin
        w.u8(0); // Left
        w.buf.extend_from_slice(&flat_white());
        w.u8(0); // font_style
        w.f32(scale);
        w.str("hi");
        w.buf
    }

    #[test]
    fn draw_text_carries_font_scale() {
        let bytes = sized_text_bytes(1.75);
        let mut r = Reader::new(&bytes);
        match read_draw_cmd(&mut r).unwrap() {
            DrawCmd::DrawText {
                font_scale, text, ..
            } => {
                assert_eq!(font_scale, 1.75);
                assert_eq!(text, "hi");
            }
            other => panic!("expected DrawText, got {other:?}"),
        }
    }

    #[test]
    fn draw_text_rejects_unusable_font_scale() {
        // Zero and negative would put the run on screen with no glyphs
        // to click; NaN and an absurd multiplier are rasteriser hazards.
        for bad in [0.0, -1.0, f32::NAN, f32::INFINITY, MAX_FONT_SCALE * 2.0] {
            let bytes = sized_text_bytes(bad);
            let mut r = Reader::new(&bytes);
            assert!(
                read_draw_cmd(&mut r).is_err(),
                "font_scale {bad} must be rejected"
            );
        }
    }
}
