// VGE host engine state. Renderer code lives in the `veter` binary's
// `vge::render`; this module contains only the protocol-agnostic
// state machinery so headless consumers (vsd) can link it.
//
// Wire-format types live in the `vge-protocol` crate and are
// re-exported here for convenience.

pub mod snapshot;
pub mod state;

pub use snapshot::{SnapshotError, VgeSnapshot};
pub use state::{
    GpuImageId, HostSwatch, HostThemeColors, HostThemePalette, VgeEngine, VgeState, is_swatch_name,
};

pub use vge_protocol::*;

use vge_protocol::apc::Segment;

/// Drive one chunk through the **terminal stage** — the last engine in
/// the byte pipeline, the one that owns the vt100.
///
/// Every other engine (PRT, VFT, VSS, SES) is a plain byte filter: it
/// consumes a whole chunk's envelopes before any of that chunk's text
/// reaches the vt100, so anything it resolves against the screen sees
/// the *pre-chunk* state — off by exactly the text that arrived
/// alongside it. That is harmless for engines with no on-screen state,
/// and wrong for VGE, whose element origins are viewport-relative at
/// command-processing time (spec §5.2).
///
/// So VGE runs last and consumes segments instead: text is handed to
/// the vt100, then each payload or event is applied at the point in
/// the stream where it actually appeared. `after_vt100_process` is
/// re-run before any command that follows new text, because the line
/// tracker anchoring depends on it — but only when text is pending, so
/// a run of commands costs one sync rather than one per command.
///
/// See `doc/vector-graphics-extension.md` §5.2, which makes this
/// ordering normative.
pub fn drive_terminal_stage<CB: vt100::Callbacks>(
    engine: &mut VgeEngine,
    parser: &mut vt100::Parser<CB>,
    input: &[u8],
    hit: Option<&dyn state::HitTester>,
) {
    let mut text_pending = false;
    for seg in engine.feed_segments(input) {
        match seg {
            Segment::Pass(text) => {
                if !text.is_empty() {
                    parser.process(&text);
                    text_pending = true;
                }
            }
            Segment::Kitty(body) => {
                if text_pending {
                    engine.after_vt100_process(parser);
                }
                engine.apply_kitty(&body, parser);
                text_pending = false;
            }
            Segment::Payload(payload) => {
                if text_pending {
                    engine.after_vt100_process(parser);
                    text_pending = false;
                }
                // The parser is the live screen a cursor- or
                // marker-anchored origin resolves against (§9.4), and
                // it is up to date here precisely because the sync
                // above already ran.
                engine.apply_payload(
                    &payload,
                    Some(parser as &dyn state::ScreenAnchor),
                    hit,
                );
            }
            Segment::Event(ev) => {
                if text_pending {
                    engine.after_vt100_process(parser);
                    text_pending = false;
                }
                engine.apply_terminal_event(ev, Some(parser.screen()));
            }
        }
    }
    // Unconditional, matching the pre-segment behaviour: alt-screen
    // transitions, scrollback eviction and queued DSR replies are all
    // resolved once per chunk even when the chunk carried no text.
    engine.after_vt100_process(parser);
}

#[cfg(test)]
mod tests {
    use super::*;
    use vge_protocol::codec::Writer;
    use vge_protocol::command::OriginAnchor;
    use vge_protocol::frame::*;

    /// Minimal `CreateElement` envelope for a 1x1 rect at `origin_y`,
    /// hand-built so the test does not depend on the encoder.
    fn create_element_envelope(id: &str, origin_y: f32) -> Vec<u8> {
        let mut body = Writer::new();
        body.str(id);
        body.varu(1); // n_commands
        body.u8(OP_FILL_RECTANGLES);
        body.u8(STYLE_FLAT);
        body.u8(0x01); // RGBA8888
        body.u8(0xFF);
        body.u8(0x00);
        body.u8(0x00);
        body.u8(0xFF);
        body.varu(1); // n_rects
        body.f32(0.0);
        body.f32(0.0);
        body.f32(1.0);
        body.f32(1.0);
        body.f32(0.0); // origin.x
        body.f32(origin_y);
        body.u8(1); // is_visible
        for b in 0i32.to_le_bytes() {
            body.u8(b);
        }

        let mut frames = Vec::new();
        frames.push(CMD_CREATE_ELEMENT);
        frames.extend_from_slice(&1u32.to_le_bytes()); // request_id
        frames.extend_from_slice(&(body.buf.len() as u32).to_le_bytes());
        frames.extend_from_slice(&body.buf);

        let mut payload = vec![PROTOCOL_VERSION];
        payload.extend_from_slice(&(frames.len() as u32).to_le_bytes());
        payload.extend_from_slice(&frames);

        let mut env = vec![ESC, APC_OPEN];
        env.extend_from_slice(MARKER_C2T);
        vge_protocol::codec::stuff(&payload, &mut env);
        env.push(ESC);
        env.push(ST_CLOSE);
        env
    }

    fn engine_and_parser() -> (VgeEngine, vt100::Parser) {
        // 4 rows so a handful of newlines is enough to scroll, which is
        // what moves `top_of_live_screen` and therefore the anchor.
        let mut engine = VgeEngine::new((9, 20), 1.0);
        let mut parser = vt100::Parser::new(4, 20, 100);
        // Mirror the host: its first `after_vt100_process` picks up
        // the parser's line origin before any command is applied.
        engine.after_vt100_process(&mut parser);
        (engine, parser)
    }

    /// Nothing in this stack answered DA1 before, so vim, neovim and
    /// tmux each ate their own timeout on every start. The reply is
    /// queued on the same channel as VGE responses.
    #[test]
    fn da1_and_xtversion_are_answered() {
        let (mut engine, mut parser) = engine_and_parser();
        drive_terminal_stage(&mut engine, &mut parser, b"\x1b[c\x1b[>q", None);
        assert_eq!(
            engine.take_responses(),
            [crate::query::DA1, crate::query::XTVERSION].concat()
        );
    }

    /// The kitty keyboard protocol's query, answered from the screen's
    /// own flag stack rather than from a fixed capability string — the
    /// spec asks for what is in effect, and what is in effect is
    /// whatever the program pushed.
    #[test]
    fn the_keyboard_flags_query_is_answered_from_the_screen() {
        let (mut engine, mut parser) = engine_and_parser();
        drive_terminal_stage(&mut engine, &mut parser, b"\x1b[?u", None);
        assert_eq!(engine.take_responses(), b"\x1b[?0u".to_vec());

        // Push the flag, and the answer follows it.
        drive_terminal_stage(&mut engine, &mut parser, b"\x1b[>1u\x1b[?u", None);
        assert_eq!(engine.take_responses(), b"\x1b[?1u".to_vec());

        // Pop, and it follows back down.
        drive_terminal_stage(&mut engine, &mut parser, b"\x1b[<u\x1b[?u", None);
        assert_eq!(engine.take_responses(), b"\x1b[?0u".to_vec());
    }

    /// A flag nothing in the renderer encodes is refused rather than
    /// stored: a program told "yes" to event reporting would wait for
    /// reports that never come.
    #[test]
    fn unsupported_keyboard_flags_are_never_reported_back() {
        let (mut engine, mut parser) = engine_and_parser();
        drive_terminal_stage(&mut engine, &mut parser, b"\x1b[>31u\x1b[?u", None);
        assert_eq!(engine.take_responses(), b"\x1b[?1u".to_vec());
    }

    /// DECXCPR gets its own reply, carrying the DEC-private `?` back
    /// so a sender that asked the private form can tell it apart.
    #[test]
    fn decxcpr_is_answered_with_the_private_form() {
        let (mut engine, mut parser) = engine_and_parser();
        drive_terminal_stage(&mut engine, &mut parser, b"ab\x1b[?6n", None);
        assert_eq!(engine.take_responses(), b"\x1b[?1;3R".to_vec());
    }

    #[test]
    fn dsr_and_decxcpr_in_one_chunk_get_one_reply_each() {
        let (mut engine, mut parser) = engine_and_parser();
        drive_terminal_stage(&mut engine, &mut parser, b"ab\x1b[6n\x1b[?6n", None);
        assert_eq!(engine.take_responses(), b"\x1b[1;3R\x1b[?1;3R".to_vec());
    }

    /// The query bytes still reach the vt100 — the engine observes
    /// them, it doesn't consume them.
    #[test]
    fn query_bytes_still_reach_the_screen_untouched() {
        let (mut engine, mut parser) = engine_and_parser();
        drive_terminal_stage(&mut engine, &mut parser, b"a\x1b[cb", None);
        assert_eq!(parser.screen().contents().trim_end(), "ab");
    }

    /// DECRQM is answered where it is seen, not queued to the end of
    /// the chunk: a program that asks about a mode and then changes it
    /// in the same write must get the state it asked about.
    #[test]
    fn decrqm_reports_the_state_at_the_moment_it_was_asked() {
        let (mut engine, mut parser) = engine_and_parser();
        drive_terminal_stage(
            &mut engine,
            &mut parser,
            b"\x1b[?2004h\x1b[?2004$p\x1b[?2004l",
            None,
        );
        assert_eq!(engine.take_responses(), b"\x1b[?2004;1$y".to_vec());
        assert!(!parser.screen().bracketed_paste());
    }

    #[test]
    fn command_anchors_against_text_that_preceded_it_in_the_same_chunk() {
        // The bug this stage exists to fix: text and a command arriving
        // in one read. The element must anchor below the six lines that
        // came before it, not against the pre-chunk screen.
        let (mut engine, mut parser) = engine_and_parser();
        let mut chunk = b"a\r\nb\r\nc\r\nd\r\ne\r\nf\r\n".to_vec();
        chunk.extend(create_element_envelope("mid", 0.0));
        chunk.extend_from_slice(b"g\r\nh\r\n");
        drive_terminal_stage(&mut engine, &mut parser, &chunk, None);

        let anchor = engine.state.elements()["mid"].anchor_line;

        // Same bytes, but with the command applied before any of the
        // text reaches the vt100 — what every byte-filter engine does.
        let (mut naive, mut naive_parser) = engine_and_parser();
        let passthrough = naive.process_pty_chunk(&chunk);
        naive_parser.process(&passthrough);
        naive.after_vt100_process(&mut naive_parser);
        let naive_anchor = naive.state.elements()["mid"].anchor_line;

        assert_eq!(
            anchor, 3,
            "six committed lines on a 4-row screen put the live region \
             at line 3; the element anchors there"
        );
        assert_eq!(naive_anchor, 0, "the unordered path anchors pre-chunk");
        assert_ne!(anchor, naive_anchor, "ordering must change the outcome");
    }

    #[test]
    fn commands_split_across_reads_still_anchor_in_order() {
        // Read boundaries belong to the terminal, so the same stream
        // arriving in two chunks must produce the same anchor.
        let mut whole = b"a\r\nb\r\nc\r\nd\r\ne\r\nf\r\n".to_vec();
        whole.extend(create_element_envelope("split", 0.0));
        whole.extend_from_slice(b"g\r\n");

        let (mut one, mut one_parser) = engine_and_parser();
        drive_terminal_stage(&mut one, &mut one_parser, &whole, None);
        let expected = one.state.elements()["split"].anchor_line;

        for cut in 1..whole.len() {
            let (mut e, mut p) = engine_and_parser();
            drive_terminal_stage(&mut e, &mut p, &whole[..cut], None);
            drive_terminal_stage(&mut e, &mut p, &whole[cut..], None);
            assert_eq!(
                e.state.elements()["split"].anchor_line, expected,
                "cut at {cut} moved the anchor"
            );
        }
    }

    #[test]
    fn erase_display_mid_chunk_spares_a_later_element() {
        // `ESC[2J` drops elements anchored in the live region (§5.7).
        // Ordered events mean an element created *after* the erase
        // survives it — with the events applied up front, the erase
        // would run before the element existed and the outcome would
        // differ only by luck.
        let (mut engine, mut parser) = engine_and_parser();
        let mut chunk = create_element_envelope("before", 0.0);
        chunk.extend_from_slice(b"\x1b[2J");
        chunk.extend(create_element_envelope("after", 0.0));
        drive_terminal_stage(&mut engine, &mut parser, &chunk, None);

        assert!(
            !engine.state.elements().contains_key("before"),
            "element created before the erase must be dropped"
        );
        assert!(
            engine.state.elements().contains_key("after"),
            "element created after the erase must survive"
        );
    }

    /// `CreateElement` with an anchor mode, built by the encoder so the
    /// test exercises the same bytes a client would send.
    fn create_anchored(id: &str, origin_y: f32, anchor: OriginAnchor) -> Vec<u8> {
        use vge_protocol::codec::Point;
        use vge_protocol::command::{Command, CreateElementBody, DrawCmd};
        use vge_protocol::encode::build_envelope;
        build_envelope(&[(
            Command::CreateElement(CreateElementBody {
                id: id.to_string(),
                commands: vec![DrawCmd::FillRectangles {
                    fill: vge_protocol::command::Style::Flat(
                        vge_protocol::command::Color { r: 1.0, g: 0.0, b: 0.0, a: 1.0 },
                    ),
                    rects: vec![vge_protocol::codec::Rect { x: 0.0, y: 0.0, w: 1.0, h: 1.0 }],
                }],
                origin: Point { x: 0.0, y: origin_y },
                is_visible: true,
                draw_order: 0,
                parent: None,
                size: None,
                transform: None,
                anchor,
            }),
            1,
        )])
    }

    #[test]
    fn cursor_anchor_resolves_against_the_live_cursor_row() {
        // The whole point: a client that cannot read a DSR reply names
        // "where the cursor is" and the terminal resolves it.
        let (mut engine, mut parser) = engine_and_parser();
        let mut chunk = b"a\r\nb\r\n".to_vec(); // cursor lands on row 2
        chunk.extend(create_anchored("cur", 0.0, OriginAnchor::Cursor));
        drive_terminal_stage(&mut engine, &mut parser, &chunk, None);

        let top = engine.top_of_live_screen();
        assert_eq!(parser.screen().cursor_position().0, 2);
        assert_eq!(engine.state.elements()["cur"].anchor_line, top + 2);
    }

    #[test]
    fn cursor_anchor_accepts_negative_offsets() {
        // Negative `y` is how a client reaches the rows *above* the
        // cursor — the reserved space it just printed into.
        let (mut engine, mut parser) = engine_and_parser();
        let mut chunk = b"a\r\nb\r\n".to_vec();
        chunk.extend(create_anchored("up", -2.0, OriginAnchor::Cursor));
        drive_terminal_stage(&mut engine, &mut parser, &chunk, None);
        let top = engine.top_of_live_screen();
        assert_eq!(engine.state.elements()["up"].anchor_line, top);
    }

    #[test]
    fn marker_anchor_finds_the_token_row() {
        // The application prints a token on the first row it reserved;
        // the terminal, which owns the grid, resolves it. No cursor
        // arithmetic and no assumption about the live-region height.
        let (mut engine, mut parser) = engine_and_parser();
        let mut chunk = b"x\r\n<<tok>>\r\ny\r\n".to_vec();
        chunk.extend(create_anchored(
            "m",
            0.0,
            OriginAnchor::Marker("<<tok>>".into()),
        ));
        drive_terminal_stage(&mut engine, &mut parser, &chunk, None);
        let top = engine.top_of_live_screen();
        // Rows: 0 = "x", 1 = "<<tok>>", 2 = "y".
        assert_eq!(engine.state.elements()["m"].anchor_line, top + 1);
    }

    #[test]
    fn marker_anchor_takes_the_most_recent_occurrence() {
        // An application that reprints its token every frame must
        // anchor to the latest one, not the first.
        let (mut engine, mut parser) = engine_and_parser();
        let mut chunk = b"<<tok>>\r\nmid\r\n<<tok>>\r\n".to_vec();
        chunk.extend(create_anchored(
            "m",
            0.0,
            OriginAnchor::Marker("<<tok>>".into()),
        ));
        drive_terminal_stage(&mut engine, &mut parser, &chunk, None);
        let top = engine.top_of_live_screen();
        assert_eq!(engine.state.elements()["m"].anchor_line, top + 2);
    }

    #[test]
    fn marker_anchor_reaches_a_row_already_in_scrollback() {
        // The driving case: a message that reserves two regions is
        // taller than the screen, so by the time a client anchors to
        // the first marker that row has scrolled off. The marker still
        // names its own line — resolving to an absolute line is the
        // whole point — and only a live-screen search would lose it and
        // fall back to the viewport, drawing over the text up there.
        let (mut engine, mut parser) = engine_and_parser();
        // 4-row screen: <<tok>> is committed at line 0, then six more
        // lines push it three rows past the top of the live screen.
        let mut chunk = b"<<tok>>\r\na\r\nb\r\nc\r\nd\r\ne\r\nf\r\n".to_vec();
        chunk.extend(create_anchored("m", 0.0, OriginAnchor::Marker("<<tok>>".into())));
        drive_terminal_stage(&mut engine, &mut parser, &chunk, None);

        let top = engine.top_of_live_screen();
        assert_eq!(top, 4, "six lines after the marker on a 4-row screen");
        assert_eq!(engine.state.elements()["m"].anchor_line, 0);
        // Not the viewport fallback, which is what the bug produced.
        assert_ne!(engine.state.elements()["m"].anchor_line, top);
    }

    #[test]
    fn a_scrollback_marker_anchor_is_not_evicted_on_arrival() {
        // Anchoring into scrollback puts an element at a line the
        // eviction sweep is already walking past. It must survive its
        // own creation — the ring still holds the row — and go only
        // when that row does.
        let (mut engine, mut parser) = engine_and_parser();
        let mut chunk = b"<<tok>>\r\n".to_vec();
        chunk.extend_from_slice(&b"x\r\n".repeat(6));
        chunk.extend(create_anchored("m", 0.0, OriginAnchor::Marker("<<tok>>".into())));
        drive_terminal_stage(&mut engine, &mut parser, &chunk, None);
        assert!(engine.state.elements().contains_key("m"));

        // Scroll far enough to push line 0 out of the 100-row ring.
        drive_terminal_stage(&mut engine, &mut parser, &b"y\r\n".repeat(120), None);
        assert!(
            !engine.state.elements().contains_key("m"),
            "the element goes when the row it named falls out of scrollback"
        );
    }

    #[test]
    fn a_marker_anchor_follows_a_repaint() {
        // The case this mode exists for, and the one resolving once
        // got wrong. A TUI that repaints — after a suspend, a resize,
        // a scroll — does not move its old rows; it prints the whole
        // frame again as new text further down. An element pinned to
        // the first copy drifts off into scrollback with it while the
        // gap the application reserved sits empty on screen.
        let (mut engine, mut parser) = engine_and_parser();
        let mut chunk = b"<<tok>>\r\n".to_vec();
        chunk.extend(create_anchored("m", 1.0, OriginAnchor::Marker("<<tok>>".into())));
        drive_terminal_stage(&mut engine, &mut parser, &chunk, None);
        // Row 0 holds the marker; the element sits one row below it.
        assert_eq!(engine.state.elements()["m"].anchor_line, 1);

        // The repaint: the same frame printed again, lower down.
        drive_terminal_stage(&mut engine, &mut parser, b"pad\r\n<<tok>>\r\n", None);
        assert_eq!(
            engine.state.elements()["m"].anchor_line, 3,
            "the element re-pins onto the new copy, keeping its offset"
        );
    }

    #[test]
    fn a_marker_anchor_follows_the_marker_up_a_scrolling_alt_screen() {
        // The fullscreen renderer (Claude Code's alt-screen one) keeps
        // its own virtualized scrollback: content moves *up* within the
        // alternate screen, and the marker with it. The main-screen
        // rules invert here: there is no scrollback to hold a stale
        // copy, and the newest occurrence is simply the one on the
        // current screen, wherever it is.
        let (mut engine, mut parser) = engine_and_parser();
        let mut chunk = b"\x1b[?1049h\x1b[3;1H".to_vec(); // marker on row 2 of 4
        chunk.extend_from_slice(b"<<tok>>");
        chunk.extend(create_anchored(
            "m",
            1.0,
            OriginAnchor::Marker("<<tok>>".into()),
        ));
        drive_terminal_stage(&mut engine, &mut parser, &chunk, None);
        let top = engine.top_of_live_screen();
        assert!(parser.screen().alternate_screen());
        // Marker on row 2, element one row below it.
        assert_eq!(engine.state.elements()["m"].anchor_line, top + 3);

        // One line feed at the bottom scrolls the alt grid: the marker
        // moves to row 1 and the element must travel with it.
        drive_terminal_stage(&mut engine, &mut parser, b"\x1b[4;1H\n", None);
        assert_eq!(parser.screen().last_row_offset_containing("<<tok>>"), Some(1));
        assert_eq!(
            engine.state.elements()["m"].anchor_line,
            top + 2,
            "the element re-pins onto the copy the scroll left on screen"
        );

        // And again, to row 0.
        drive_terminal_stage(&mut engine, &mut parser, b"\x1b[4;1H\n", None);
        assert_eq!(engine.state.elements()["m"].anchor_line, top + 1);

        // One more scroll takes the marker off the screen. There is no
        // alt scrollback to find it in, so the element is parked above
        // the viewport rather than left floating over text that has
        // moved up under it.
        drive_terminal_stage(&mut engine, &mut parser, b"\x1b[4;1H\n", None);
        assert_eq!(parser.screen().last_row_offset_containing("<<tok>>"), None);
        assert!(
            engine.state.elements()["m"].anchor_line < top - 1024,
            "parked far enough above the viewport that a tall image cannot \
             paint any of its rows"
        );

        // A later frame that prints the marker again claims it back.
        drive_terminal_stage(&mut engine, &mut parser, b"\x1b[3;1H<<tok>>", None);
        assert_eq!(engine.state.elements()["m"].anchor_line, top + 3);
    }

    #[test]
    fn a_marker_anchor_is_never_dragged_back_to_an_older_copy() {
        // Absolute line indices only grow, so the row an element
        // already sits on is at least as recent as anything above it.
        // Without that rule, overwriting the newest copy in place would
        // walk the element *backwards* onto a stale one — and a
        // repainting application overwrites rows constantly.
        let (mut engine, mut parser) = engine_and_parser();
        // Two copies, rows 0 and 2 of a 4-row screen.
        let mut chunk = b"<<tok>>\r\nmid\r\n<<tok>>\r\n".to_vec();
        chunk.extend(create_anchored("m", 0.0, OriginAnchor::Marker("<<tok>>".into())));
        drive_terminal_stage(&mut engine, &mut parser, &chunk, None);
        assert_eq!(engine.state.elements()["m"].anchor_line, 2);

        // Overwrite row 2 in place, leaving only the row-0 copy.
        drive_terminal_stage(&mut engine, &mut parser, b"\x1b[3;1Hgone   ", None);
        assert_eq!(
            parser.screen().last_row_offset_containing("<<tok>>"),
            Some(0),
            "only the row-0 copy is left, so an unbounded re-search finds it"
        );
        assert_eq!(
            engine.state.elements()["m"].anchor_line, 2,
            "the element holds its line rather than reverting to row 0"
        );
    }

    #[test]
    fn a_reprinted_marker_outlives_the_line_it_was_placed_on() {
        // Tracking runs ahead of the eviction sweep, so an element
        // whose original row has just aged out of the ring is saved by
        // the copy this chunk printed. A long-lived repainting
        // application depends on it: every repaint is a fresh copy, and
        // the one it was first pinned to eventually falls out.
        let (mut engine, mut parser) = engine_and_parser();
        let mut chunk = b"<<tok>>\r\n".to_vec();
        chunk.extend(create_anchored("m", 0.0, OriginAnchor::Marker("<<tok>>".into())));
        drive_terminal_stage(&mut engine, &mut parser, &chunk, None);
        assert_eq!(engine.state.elements()["m"].anchor_line, 0);

        // Well past the 100-row ring, reprinting the marker as it goes.
        for _ in 0..40 {
            drive_terminal_stage(&mut engine, &mut parser, b"x\r\ny\r\n<<tok>>\r\n", None);
        }
        let el = engine
            .state
            .elements()
            .get("m")
            .expect("a marker still on screen keeps its element alive");
        let on_screen = parser
            .screen()
            .last_row_offset_containing("<<tok>>")
            .expect("the last repaint's copy is still on the live screen");
        assert_eq!(
            el.anchor_line,
            engine.top_of_live_screen() + on_screen,
            "pinned to the copy the last repaint printed"
        );
    }

    #[test]
    fn tracking_leaves_non_marker_anchors_alone() {
        // Cursor- and viewport-anchored elements resolve once and stay
        // put; only a marker names something the terminal can find
        // again.
        let (mut engine, mut parser) = engine_and_parser();
        let mut chunk = b"<<tok>>\r\n".to_vec();
        chunk.extend(create_anchored("cur", 0.0, OriginAnchor::Cursor));
        drive_terminal_stage(&mut engine, &mut parser, &chunk, None);
        let placed = engine.state.elements()["cur"].anchor_line;

        drive_terminal_stage(&mut engine, &mut parser, b"pad\r\n<<tok>>\r\n", None);
        assert_eq!(engine.state.elements()["cur"].anchor_line, placed);
    }

    #[test]
    fn unmatched_marker_falls_back_to_the_viewport() {
        // Wrong-but-sane beats silently off by an unpredictable amount.
        let (mut engine, mut parser) = engine_and_parser();
        let mut chunk = b"nothing here\r\n".to_vec();
        chunk.extend(create_anchored(
            "m",
            1.0,
            OriginAnchor::Marker("absent".into()),
        ));
        drive_terminal_stage(&mut engine, &mut parser, &chunk, None);
        let top = engine.top_of_live_screen();
        assert_eq!(engine.state.elements()["m"].anchor_line, top + 1);
    }

    #[test]
    fn anchor_modes_are_exact_only_because_the_stage_is_ordered() {
        // Ties phases 3 and 5 together: the cursor a command resolves
        // against is the one produced by the text that preceded it in
        // the same read. Applying commands before that text — what a
        // byte-filter engine does — gives a different answer.
        let (mut engine, mut parser) = engine_and_parser();
        let mut chunk = b"a\r\nb\r\nc\r\n".to_vec();
        chunk.extend(create_anchored("cur", 0.0, OriginAnchor::Cursor));
        drive_terminal_stage(&mut engine, &mut parser, &chunk, None);
        let ordered = engine.state.elements()["cur"].anchor_line;

        let (mut naive, mut naive_parser) = engine_and_parser();
        let passthrough = naive.process_pty_chunk(&chunk);
        naive_parser.process(&passthrough);
        naive.after_vt100_process(&mut naive_parser);
        let unordered = naive.state.elements()["cur"].anchor_line;

        assert_ne!(
            ordered, unordered,
            "ordering is what makes cursor anchoring exact"
        );
    }
}
