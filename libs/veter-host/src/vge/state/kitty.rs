//! Direct PNG subset of the Kitty graphics protocol. Images and placements
//! use screen-local keys in the existing VGE tables, so completed transfers
//! need no separate renderer, snapshot records or GPU lifetime tracking.
use super::{CreateElementBody, DrawCmd, OriginAnchor, PendingUpload, Point, VgeEngine};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use image::{ImageDecoder, ImageFormat, ImageReader};
use std::io::Cursor;
use vge_protocol::codec::Rect;

type Result<T> = std::result::Result<T, &'static str>;

#[derive(Default)]
struct Control {
    action: u8,
    format: u32,
    width: u32,
    height: u32,
    id: u32,
    placement: u32,
    cols: u16,
    rows: u16,
    quiet: u8,
    more: bool,
    stationary: bool,
    delete: u8,
    z: i32,
}

impl Control {
    fn parse(&mut self, header: &[u8]) -> Result<()> {
        // Honor quiet mode even when an unsupported field precedes q.
        if header.split(|b| *b == b',').any(|f| f == b"q=2") {
            self.quiet = 2;
        }
        for field in header.split(|b| *b == b',') {
            let [key, b'=', value @ ..] = field else {
                return Err("EINVAL:bad field");
            };
            let number = || {
                std::str::from_utf8(value)
                    .ok()
                    .and_then(|v| v.parse::<u32>().ok())
                    .ok_or("EINVAL:bad number")
            };
            match (*key, value) {
                (b'a', [a]) => self.action = *a,
                (b'd', [d]) => self.delete = *d,
                (b'i', _) => self.id = number()?,
                (b'p', _) => self.placement = number()?,
                (b'f', _) => self.format = number()?,
                (b'c', _) => self.cols = number()?.try_into().map_err(|_| "EINVAL:columns")?,
                (b'r', _) => self.rows = number()?.try_into().map_err(|_| "EINVAL:rows")?,
                (b'q', [q @ b'0'..=b'2']) => self.quiet = q - b'0',
                (b'm', b"0" | b"1") => self.more = value == b"1",
                (b'C', b"0" | b"1") => self.stationary = value == b"1",
                (b'z', _) => {
                    self.z = std::str::from_utf8(value)
                        .ok()
                        .and_then(|v| v.parse().ok())
                        .ok_or("EINVAL:z")?
                }
                (b't', b"d") | (b'U', b"0") => {}
                // PNG dimensions come from IHDR. The capability query
                // also carries s and v for its single RGB pixel.
                (b's', _) => self.width = number()?,
                (b'v', _) => self.height = number()?,
                _ => return Err("ENOTSUP:unsupported graphics option"),
            }
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Upload {
    control: Control,
    png: Vec<u8>,
}

impl VgeEngine {
    fn kitty_prefix(&self) -> &'static str {
        if self.state.on_alt() {
            "\0kg:a:"
        } else {
            "\0kg:m:"
        }
    }

    pub(super) fn clear_kitty_screen(&mut self) {
        self.kitty_upload = None;
        let _ = self.cmd_drop_images_by_prefix(self.kitty_prefix());
    }

    pub(in crate::vge) fn apply_kitty<CB: vt100::Callbacks>(
        &mut self,
        body: &[u8],
        parser: &mut vt100::Parser<CB>,
    ) {
        let mut fields = body.splitn(2, |b| *b == b';');
        let header = fields.next().unwrap_or_default();
        let data = fields.next().unwrap_or_default();
        // A new command (including delete) cancels an interrupted transfer.
        let continuation = header
            .split(|b| *b == b',')
            .all(|f| f.starts_with(b"m=") || f.starts_with(b"q="));
        let mut upload = self
            .kitty_upload
            .take()
            .filter(|_| continuation)
            .unwrap_or_default();
        let c = &mut upload.control;
        c.more = false;
        let result = c
            .parse(header)
            .and_then(|_| self.kitty_command(c, data, &mut upload.png, parser));
        if c.more && result.is_ok() {
            self.kitty_upload = Some(upload);
            return;
        }
        if !self.auto_reply_commands
            || c.id == 0
            || c.quiet == 2
            || (c.quiet == 1 && result.is_ok())
            || c.action == b'd'
        {
            return;
        }
        let placement = if c.placement == 0 {
            String::new()
        } else {
            format!(",p={}", c.placement)
        };
        let status = result.err().unwrap_or("OK");
        self.pending_response_bytes
            .extend_from_slice(format!("\x1b_Gi={}{placement};{status}\x1b\\", c.id).as_bytes());
    }

    fn kitty_command<CB: vt100::Callbacks>(
        &mut self,
        c: &Control,
        data: &[u8],
        png: &mut Vec<u8>,
        parser: &mut vt100::Parser<CB>,
    ) -> Result<()> {
        let prefix = self.kitty_prefix();
        let seq = self.state.current().creation_counter;
        let id = if c.id == 0 {
            format!("{prefix}anon{seq}:")
        } else {
            format!("{prefix}{}:", c.id)
        };
        let placement = if c.placement == 0 {
            format!("{id}anon{seq}")
        } else {
            format!("{id}{}", c.placement)
        };
        match c.action {
            b'd' if !c.more => {
                match c.delete {
                    0 | b'a' | b'A' => {
                        let _ = self.cmd_delete_elements_by_prefix(prefix);
                        if c.delete == b'A' {
                            self.clear_kitty_screen();
                        }
                    }
                    b'i' | b'I' if c.id != 0 => {
                        if c.placement == 0 {
                            let _ = self.cmd_delete_elements_by_prefix(&id);
                        } else {
                            let _ = self.cmd_delete_element(&placement);
                        }
                        if c.delete == b'I'
                            && self
                                .state
                                .shared
                                .images
                                .get(&id)
                                .is_some_and(|im| im.refs == 0)
                        {
                            self.drop_image_entry(&id);
                        }
                    }
                    _ => return Err("ENOTSUP:delete mode"),
                }
                return Ok(());
            }
            b'p' if !c.more && c.id != 0 => {}
            // The standard graphics discovery query uses a 1x1 RGB sample.
            // Acknowledge the probe without accepting raw image transfers.
            b'q' if c.format == 24 && (c.width, c.height) == (1, 1) && !c.more => {
                return STANDARD
                    .decode(data)
                    .ok()
                    .filter(|v| v.len() == 3)
                    .map(|_| ())
                    .ok_or("EINVAL:probe");
            }
            0 | b't' | b'T' | b'q' if c.format == 100 => {
                if data.len() > 4096 || (c.more && data.is_empty()) {
                    return Err("EINVAL:chunk size");
                }
                STANDARD
                    .decode_vec(data, png)
                    .map_err(|_| "EINVAL:base64")?;
                if png.len() > self.limits.max_image_bytes as usize {
                    return Err("E2BIG:image too large");
                }
                if c.more {
                    return Ok(());
                }
                if c.action == b'q' {
                    return decode_png(png, self.limits.max_image_bytes, false).map(|_| ());
                }
                if c.id == 0 && c.action != b'T' {
                    return Err("EINVAL:image id required");
                }
                if !self.state.shared.images.contains_key(&id)
                    && self.state.shared.images.len() + self.pending_uploads.len()
                        >= self.limits.max_images as usize
                {
                    return Err("ENOSPC:image limit");
                }
                let pending = decode_png(png, self.limits.max_image_bytes, c.id != 0)?;
                // Validate before replacing a live image and its placements.
                let _ = self.cmd_delete_elements_by_prefix(&id);
                self.drop_image_entry(&id);
                self.absorb_or_finalize(id.clone(), pending, true)
                    .map_err(|_| "EINVAL:image")?;
                if c.action != b'T' {
                    return Ok(());
                }
            }
            _ => return Err("ENOTSUP:direct PNG only"),
        }

        self.place_kitty(c, id, placement, parser)
    }

    fn place_kitty<CB: vt100::Callbacks>(
        &mut self,
        c: &Control,
        id: String,
        placement: String,
        parser: &mut vt100::Parser<CB>,
    ) -> Result<()> {
        let image = self.state.shared.images.get(&id).ok_or("ENOENT:image")?;
        let w = image.width as f32 / self.cell_px.0.max(1) as f32;
        let h = image.height as f32 / self.cell_px.1.max(1) as f32;
        let (w, h) = match (c.cols, c.rows) {
            (0, 0) => (w, h),
            (0, r) => (w * r as f32 / h, r as f32),
            (n, 0) => (n as f32, h * n as f32 / w),
            (n, r) => (n as f32, r as f32),
        };
        let (_, col) = parser.screen().cursor_position();
        if c.placement != 0 {
            let _ = self.cmd_delete_element(&placement);
        }
        let element = CreateElementBody {
            id: placement,
            commands: vec![DrawCmd::DrawImage {
                target_rect: Rect { x: 0., y: 0., w, h },
                image_id: id.clone(),
                source_rect: None,
            }],
            origin: Point {
                x: col as f32,
                y: 0.,
            },
            anchor: OriginAnchor::Cursor,
            is_visible: true,
            draw_order: c.z,
            parent: None,
            size: None,
            transform: None,
        };
        if self.cmd_create_element(element, Some(parser)).is_err() {
            if c.action == b'T' {
                self.drop_image_entry(&id);
            }
            return Err("ENOSPC:placement limit");
        }
        if !c.stationary {
            let (rows, cols) = parser.screen().size();
            let down = (h.ceil() as u16).min(rows);
            let right = (w.ceil() as u16).min(cols);
            parser.process(format!("\x1b[{down}B\x1b[{right}C").as_bytes());
            self.after_vt100_process(parser);
        }
        Ok(())
    }
}

fn decode_png(data: &[u8], cap: u32, pinned: bool) -> Result<PendingUpload> {
    let mut reader = ImageReader::with_format(Cursor::new(data), ImageFormat::Png);
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(cap as u64);
    reader.limits(limits);
    let decoder = reader.into_decoder().map_err(|_| "EINVAL:PNG header")?;
    let (width, height) = decoder.dimensions();
    let total_bytes = width
        .checked_mul(height)
        .and_then(|n| n.checked_mul(4))
        .filter(|&n| n <= cap && n > 0)
        .ok_or("E2BIG:PNG dimensions")?;
    if decoder.total_bytes() > cap as u64 {
        return Err("E2BIG:PNG buffer");
    }
    let buf = image::DynamicImage::from_decoder(decoder)
        .map_err(|_| "EINVAL:PNG data")?
        .into_rgba8()
        .into_raw();
    Ok(PendingUpload {
        encoding: 1,
        width,
        height,
        total_bytes,
        bytes_received: total_bytes,
        buf,
        pinned,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vge::drive_terminal_stage;
    use image::ImageEncoder;

    fn png() -> String {
        let mut bytes = vec![];
        image::codecs::png::PngEncoder::new(&mut bytes)
            .write_image(&[255, 0, 0, 128], 1, 1, image::ExtendedColorType::Rgba8)
            .unwrap();
        STANDARD.encode(bytes)
    }

    fn send(engine: &mut VgeEngine, parser: &mut vt100::Parser, command: &str) {
        drive_terminal_stage(
            engine,
            parser,
            format!("\x1b_G{command}\x1b\\").as_bytes(),
            None,
        );
    }

    #[test]
    fn codex_chunked_png_and_cursor_order() {
        let data = png();
        let stream = format!(
            "\x1b[3;5H\x1b_Ga=T,t=d,f=100,c=4,r=3,q=2,i=7,m=1,C=1;{}\x1b\\\x1b_Gm=0,q=2;{}\x1b\\x",
            &data[..32],
            &data[32..]
        );
        for stride in [1, 7, stream.len()] {
            let mut e = VgeEngine::new((8, 16), 1.);
            let mut p = vt100::Parser::new(24, 80, 100);
            for part in stream.as_bytes().chunks(stride) {
                drive_terminal_stage(&mut e, &mut p, part, None);
            }
            assert!(e.take_responses().is_empty());
            assert_eq!(p.screen().cursor_position(), (2, 5));
            let el = e.state.elements().values().next().unwrap();
            assert_eq!((el.origin_x, el.anchor_line), (4., 2));
            let DrawCmd::DrawImage {
                target_rect,
                image_id,
                ..
            } = &el.commands[0]
            else {
                panic!()
            };
            assert_eq!((target_rect.w, target_rect.h), (4., 3.));
            assert_eq!(
                e.state.shared.images[image_id].source_data,
                [255, 0, 0, 128]
            );
        }
    }

    #[test]
    fn restore_move_and_free() {
        let mut e = VgeEngine::new((8, 16), 1.);
        let mut p = vt100::Parser::new(24, 80, 100);
        e.set_auto_reply_commands(false);
        send(&mut e, &mut p, &format!("a=T,f=100,i=7,c=2,r=3;{}", png()));
        assert!(e.take_responses().is_empty());
        assert_eq!(p.screen().cursor_position(), (3, 2));
        let mut restored = VgeEngine::new((8, 16), 1.);
        restored
            .restore_from_binary_snapshot(&e.binary_snapshot())
            .unwrap();
        assert_eq!(
            restored
                .state
                .shared
                .images
                .values()
                .next()
                .unwrap()
                .pixels
                .len(),
            1
        );
        send(&mut restored, &mut p, "a=d,d=i,i=7,q=2;");
        assert!(restored.state.elements().is_empty());
        for _ in 0..2 {
            send(&mut restored, &mut p, "a=p,i=7,p=4,c=8,r=4,C=1,q=2;");
        }
        assert_eq!(restored.state.elements().len(), 1);
        assert_eq!(
            restored
                .state
                .elements()
                .values()
                .next()
                .unwrap()
                .anchor_line,
            3
        );
        send(&mut restored, &mut p, "a=d,d=I,i=7,q=2;");
        assert!(restored.state.elements().is_empty());
        assert!(restored.state.shared.images.is_empty());
    }

    #[test]
    fn query_errors_limits_and_replacement() {
        let mut e = VgeEngine::new((8, 16), 1.);
        let mut p = vt100::Parser::new(24, 80, 100);
        send(&mut e, &mut p, "i=31,s=1,v=1,a=q,t=d,f=24;AAAA");
        assert_eq!(e.take_responses(), b"\x1b_Gi=31;OK\x1b\\");
        assert!(e.state.shared.images.is_empty());
        let upload = format!("a=T,i=1,f=100,C=1;{}", png());
        send(&mut e, &mut p, &upload);
        assert_eq!(e.take_responses(), b"\x1b_Gi=1;OK\x1b\\");
        send(&mut e, &mut p, "a=T,i=1,f=100,q=1;AAAA");
        assert!(e.take_responses().starts_with(b"\x1b_Gi=1;EINVAL"));
        assert_eq!(e.state.elements().len(), 1);
        send(&mut e, &mut p, &upload);
        assert_eq!(e.state.elements().len(), 1);
        e.take_responses();
        e.limits.max_image_bytes = 16;
        send(&mut e, &mut p, &upload);
        assert!(e.take_responses().starts_with(b"\x1b_Gi=1;E2BIG"));
        send(&mut e, &mut p, "a=T,i=1,q=2,t=f,f=100;AAAA");
        assert!(e.take_responses().is_empty());
        send(
            &mut e,
            &mut p,
            &format!("a=T,i=1,f=100,m=1;{}", "A".repeat(6000)),
        );
        assert!(e.kitty_upload.is_none());
        send(&mut e, &mut p, "a=p,i=1,C=1;");
        assert_eq!(e.state.elements().len(), 2);
    }

    #[test]
    fn upload_only_then_place_and_cancel_partial_replacement() {
        let mut e = VgeEngine::new((8, 16), 1.);
        let mut p = vt100::Parser::new(24, 80, 100);
        send(&mut e, &mut p, &format!("a=t,i=9,f=100;{}", png()));
        assert!(e.state.elements().is_empty());
        send(&mut e, &mut p, "a=T,i=9,f=100,m=1;AAAA");
        assert!(e.kitty_upload.is_some());
        send(&mut e, &mut p, "a=p,i=9,p=2,c=6,C=1;");
        assert!(e.kitty_upload.is_none());
        let el = e.state.elements().values().next().unwrap();
        let DrawCmd::DrawImage { target_rect, .. } = &el.commands[0] else {
            panic!()
        };
        assert_eq!((target_rect.w, target_rect.h), (6., 3.));
        send(&mut e, &mut p, "a=p,i=9,p=3,c=2,r=2,C=1;");
        send(&mut e, &mut p, "a=d,d=I,i=9,p=2;");
        assert_eq!(e.state.elements().len(), 1);
        assert_eq!(e.state.shared.images.len(), 1);
        send(&mut e, &mut p, "a=d,d=I,i=9,p=3;");
        assert!(e.state.shared.images.is_empty());
    }

    #[test]
    fn screen_local_ids_and_anonymous_cleanup() {
        let mut e = VgeEngine::new((8, 16), 1.);
        let mut p = vt100::Parser::new(24, 80, 100);
        let upload = format!("a=T,i=1,f=100,C=1;{}", png());
        send(&mut e, &mut p, &upload);
        drive_terminal_stage(&mut e, &mut p, b"\x1b[?1049h", None);
        send(&mut e, &mut p, &upload);
        assert_eq!(e.state.shared.images.len(), 2);
        drive_terminal_stage(&mut e, &mut p, b"\x1b[?1049l", None);
        assert_eq!(e.state.shared.images.len(), 1);
        assert_eq!(e.state.elements().len(), 1);
        send(&mut e, &mut p, &format!("a=T,f=100,C=1;{}", png()));
        send(&mut e, &mut p, "a=d,d=a;");
        assert_eq!(e.state.shared.images.len(), 1);
        assert!(e.state.elements().is_empty());
    }
}
