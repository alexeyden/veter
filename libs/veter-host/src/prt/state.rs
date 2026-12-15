// PRT engine state: portal table per-screen, command dispatch, and
// response framing.
//
// Phase 2 implemented the portal lifecycle (Probe/Create/Delete/
// UpdateSize/UpdateOrigin/UpdateVisibility/UpdateDrawOrder/ClearAll/
// SetFocus/SetCursorStyle). Phase 3 wires the WritePortal byte
// pipeline: route bytes through the portal's PRT ApcStream (sub-portal
// dispatch + side-channel terminal events) → portal vt100 with a
// callback collector → polled state-delta detection → DSR auto-replies.
// Per-portal events (Bell, TitleChange, ClipboardOp, BufferModeChange,
// CursorVisibilityChange, MouseModeChange, RawReply, WorkingDirChange)
// are appended to the response envelope after the WritePortal Ok frame.

use std::collections::HashSet;

use prt_protocol::apc::{ApcStream, Item, TerminalEvent};
use prt_protocol::codec::Reader;
use prt_protocol::command::{
    self, AnchorMode, Command, CreatePortalBody, CursorStyle, FocusTarget, ForkPortalBody,
    ScrollTarget, StatusLevel, StatusOp, StatusProgress, UpdateOriginBody, WritePortalBody,
};
use prt_protocol::envelope::{
    append_frame, bell_body, buffer_mode_change_body, clipboard_op_body,
    cursor_visibility_change_body, err_body, host_theme_changed_body, icon_name_change_body,
    mouse_mode_change_body,
    portal_activity_body, portal_evicted_body, portal_scroll_delta_body, portal_scroll_set_body,
    raw_reply_body, resize_notify_body, status_change_body, title_change_body,
    working_dir_change_body,
    wrap_t2c_envelope, ProbeBody,
};
use prt_protocol::frame::*;

use super::portal::{
    Portal, PortalAnchor, PortalCallbacks, PortalContent, PortalSet, PolledStateCache,
    RawCallbackEvent, RowDamage,
};

/// Host-side caps published in the probe response (§2.1, §12).
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub max_portals: u32,
    pub max_portal_cells_w: u32,
    pub max_portal_cells_h: u32,
    pub max_scrollback_lines: u32,
    pub max_write_bytes: u32,
    /// §2.1 features bitmask (see `FEAT_*` in `prt_protocol::frame`).
    pub features: u8,
    /// §5.5 nesting cap. We treat this as the maximum allowed engine
    /// depth, where the top-level engine has depth 0. With the spec's
    /// recommended default of 8, sub-engines may exist at depths
    /// 1..=8; CreatePortal at depth 8 fails. `max_nesting_depth = 0`
    /// means no portals at all.
    pub max_nesting_depth: u8,
    /// §10 trailing capability byte. `Some(bits)` advertises the
    /// VGE-integration features; `None` omits the byte entirely (clients
    /// reading a shorter probe response treat missing bits as zero).
    pub vge_features: Option<u8>,
}

impl Default for Limits {
    fn default() -> Self {
        // Recommended caps from §12. Feature bits advertise every event
        // category Phase 3 wires up; alt-screen-in-portal is honoured
        // unconditionally.
        Self {
            max_portals: 64,
            max_portal_cells_w: 1024,
            max_portal_cells_h: 512,
            max_scrollback_lines: 100_000,
            max_write_bytes: 1 << 20,
            features: FEAT_ALT_SCREEN_IN_PORTAL
                | FEAT_EMIT_TITLE_EVENTS
                | FEAT_EMIT_ICON_EVENTS
                | FEAT_EMIT_CWD_EVENTS
                | FEAT_EMIT_CLIPBOARD_EVENTS
                | FEAT_EMIT_BELL_EVENTS
                | FEAT_EMIT_MOUSE_MODE_EVENTS
                | FEAT_EMIT_ACTIVITY_EVENTS,
            max_nesting_depth: 8,
            vge_features: Some(FEAT_VGE_IN_PORTAL),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FocusKind {
    Host,
    Portal(String),
}

pub struct PrtState {
    pub(in crate::prt) main: PortalSet,
    pub(in crate::prt) alt: Option<PortalSet>,
    pub(in crate::prt) on_alt: bool,
    pub focus: FocusKind,
    pub cursor_style: CursorStyle,
}

impl PrtState {
    pub fn new() -> Self {
        Self {
            main: PortalSet::new(),
            alt: None,
            on_alt: false,
            focus: FocusKind::Host,
            cursor_style: CursorStyle::Hollow,
        }
    }

    /// Construct from already-decoded parts. The intended caller is
    /// the snapshot decoder in [`crate::prt::snapshot`].
    pub(in crate::prt) fn from_raw_parts(
        main: PortalSet,
        alt: Option<PortalSet>,
        on_alt: bool,
        focus: FocusKind,
        cursor_style: CursorStyle,
    ) -> Self {
        Self { main, alt, on_alt, focus, cursor_style }
    }

    pub fn on_alt(&self) -> bool {
        self.on_alt
    }

    pub fn current(&self) -> &PortalSet {
        if self.on_alt {
            self.alt.as_ref().expect("on_alt without alt set")
        } else {
            &self.main
        }
    }

    pub fn current_mut(&mut self) -> &mut PortalSet {
        if self.on_alt {
            self.alt.as_mut().expect("on_alt without alt set")
        } else {
            &mut self.main
        }
    }

    /// §5.4 — switch to alt with a fresh empty portal set. The main
    /// set is preserved (suspended), not evicted: returning to main
    /// restores it. No PortalEvicted events fire here.
    pub fn enter_alt_screen(&mut self) {
        if !self.on_alt {
            self.alt = Some(PortalSet::new());
            self.on_alt = true;
        }
    }

    /// §5.4 — drop the alt set and restore main. Returns the dropped
    /// alt set so the engine can emit `PortalEvicted reason=2` for
    /// each portal that was on it (§8.7).
    pub fn leave_alt_screen(&mut self) -> Option<PortalSet> {
        if !self.on_alt {
            return None;
        }
        self.on_alt = false;
        self.alt.take()
    }

    /// Walk the focus chain (§9.1, §13.5) starting from this scope and
    /// return the path of portal IDs from outermost to the focused
    /// leaf. An empty path means this scope's host (e.g. the host
    /// vt100 at the top level) is the focused leaf.
    ///
    /// At a portal whose own engine focus is `Portal(X)`, descent
    /// continues into that portal's children. Recursion stops when a
    /// scope's focus is `Host`, or when a referenced portal id no
    /// longer exists (dangling focus is treated as the chain ending
    /// at the last valid step).
    pub fn focus_chain(&self) -> Vec<&str> {
        let mut chain: Vec<&str> = Vec::new();
        let mut cur = self;
        loop {
            match &cur.focus {
                FocusKind::Host => return chain,
                FocusKind::Portal(id) => {
                    chain.push(id.as_str());
                    // Descent follows the *buffer*: sub-portals belong
                    // to the content, so two views of one buffer see
                    // the same children.
                    match cur.current().content(id.as_str()) {
                        Some(c) => cur = &c.children.state,
                        None => return chain,
                    }
                }
            }
        }
    }

    /// The content of the focused *leaf* portal — the same descent
    /// [`focus_chain`](Self::focus_chain) makes, stopping at the
    /// innermost portal that owns focus. `None` when this scope's own
    /// host is the focused leaf.
    ///
    /// This is the screen whose modes decide how a keystroke is
    /// *encoded*: DECCKM picks `SS3 A` over `CSI A` for the arrows, and
    /// the kitty keyboard flags pick `CSI 27 u` over a bare `ESC`.
    /// Input never crosses PRT — the bytes go straight to the innermost
    /// program's pty — so they have to be in that program's dialect and
    /// not in the dialect of whatever holds its portal. Taking the
    /// first element of the chain instead reads the mode off the
    /// multiplexer in a nested setup, which is the level that merely
    /// forwards the bytes.
    #[must_use]
    pub fn focused_content(&self) -> Option<&PortalContent> {
        let mut cur = self;
        let mut leaf = None;
        loop {
            match &cur.focus {
                FocusKind::Host => return leaf,
                FocusKind::Portal(id) => match cur.current().content(id.as_str()) {
                    Some(c) => {
                        leaf = Some(c);
                        cur = &c.children.state;
                    }
                    None => return leaf,
                },
            }
        }
    }
}

impl Default for PrtState {
    fn default() -> Self {
        Self::new()
    }
}

/// Output of `PrtEngine::process_pty_chunk_full` — the passthrough
/// bytes destined for the next layer (parent portal's vt100 or, at the
/// top level, the host's vt100), plus any side-channel terminal events
/// the apc stream observed in this chunk.
///
/// Phase 3 only acts on `CursorPositionQuery`; the rest are observed
/// for Phase 4 (RIS/DECSTR scope-clear, EraseDisplay/EraseScrollback
/// portal cleanup).
pub struct ChunkOutput {
    pub passthrough: Vec<u8>,
    pub terminal_events: Vec<TerminalEvent>,
}

pub struct PrtEngine {
    apc: ApcStream,
    pub state: PrtState,
    pub limits: Limits,
    /// Nesting depth of this engine in the portal tree. Top-level host
    /// = 0; a sub-engine inside a depth-d portal is at depth d+1.
    depth: u32,
    /// Host accent palette seeded into every per-portal VGE engine's
    /// reserved `host.*` namespace (§7.3 of the VGE spec). Inherited by
    /// child engines so nested portals theme consistently; each portal's
    /// VGE engine keys its contextual `host.accent` on its own depth.
    /// Empty = host-themed styles disabled.
    host_palette: crate::vge::HostThemePalette,
    pending_response_bytes: Vec<u8>,
    /// Event frames produced during the *current* command's processing
    /// (e.g. WritePortal callbacks, polled state deltas, DSR replies)
    /// and during free-floating phases (e.g. `after_vt100_process`
    /// scrollback eviction). `dispatch_frame` flushes these into the
    /// response envelope after each command's response, satisfying
    /// §1.2; `flush_pending_events` wraps any leftovers into a
    /// standalone event envelope.
    pending_events: Vec<(u8, Vec<u8>)>,
    /// Mirror of `vt100::Screen::top_of_live_screen` for the parent
    /// vt100 (absolute scrollback line index of its first live-screen
    /// row). Refreshed by `after_vt100_process`; used by anchor-line
    /// resolution and scrollback eviction, both of which run from
    /// paths that hold no parser reference.
    top_of_live_screen: i64,
    /// Cell metrics inherited by every per-portal VGE engine spun up
    /// when a portal is created in this scope. Children of a portal
    /// inherit the same metrics — the host grid measures cells
    /// uniformly, and §5.1 says portal cells match host cells.
    cell_px: (u16, u16),
    scale_factor: f32,
    /// GPU image handles that this engine's portal-removal sites
    /// (DeletePortal, ClearAll, scope_reset, the cull/evict family,
    /// alt-screen swap-out) extracted from portals as they were
    /// destroyed, plus anything the per-portal VGE engines themselves
    /// queued. Drained per frame by the renderer via
    /// `take_all_pending_image_deletes` so femtovg's GPU cache stays
    /// in sync with the CPU side.
    pending_image_deletes: Vec<crate::vge::GpuImageId>,
    /// Decoded OSC 52 set payloads observed in any portal's vt100 in
    /// this engine's subtree. Buffered alongside the regular
    /// `EVT_CLIPBOARD_OP` emission so the host (`App`) can apply them
    /// to the system clipboard. Drained by `take_pending_clipboard_writes`.
    pending_clipboard_writes: Vec<String>,
    /// `SetStatus` ops (§9.4) the program on this engine's stream sent
    /// about *itself*. The command names no portal — the engine that
    /// receives it is the one inside the sender's portal — so it is the
    /// parent, holding that portal, that relays these as `StatusChange`
    /// with the portal's id (`cmd_write_portal`). A top-level engine has
    /// no parent and never queues any.
    own_status: Vec<StatusOp>,
    /// Wakeup closure cloned into every per-portal VFT engine spawned
    /// in this scope (and inherited by sub-engines). When a per-portal
    /// VFT worker emits an event during an idle phase, it pings this
    /// to tick the host's main loop so `drive_and_flush_vft` runs and
    /// the event surfaces as a RawReply.
    vft_wakeup: crate::vft::Wakeup,
    /// The host's desktop hooks, cloned into every per-portal VFT
    /// engine spawned in this scope so a `vsend` inside a nested
    /// portal reaches the same renderer as one on the host screen.
    vft_hooks: crate::vft::Hooks,
    /// Floor on the interval between two §8.10 damage-rule evaluations
    /// for the same portal. See `DEFAULT_DAMAGE_MIN_INTERVAL`. Zero
    /// disables the rate limit (evaluate on every eligible write),
    /// which is what the damage-rule unit tests want. Inherited by
    /// sub-engines.
    damage_min_interval: std::time::Duration,
    /// Whether the portals in this scope answer the programs running
    /// inside them — VGE commands and DSR cursor reports, the two
    /// replies a portal owes its inner program.
    ///
    /// True everywhere the engine *is* the terminal. `vsd` turns it
    /// off for as long as a renderer is attached: the bytes it
    /// forwards reach a real terminal that answers them itself, and
    /// two answers to one command is one too many — the client
    /// consumes the first and the second lands in whatever is reading
    /// that pty by then. It turns back on the moment the renderer
    /// leaves, because a detached session still has to be usable.
    /// Inherited by sub-engines, so the rule holds at every nesting
    /// depth. See `VgeEngine::set_auto_reply_commands`, which draws
    /// the same line for the engine one level up.
    portal_auto_reply: bool,
    /// Whether the portals in this scope *implement* VFT or merely
    /// relay it. A relay lifts the envelopes out of the byte stream —
    /// so they never reach a vt100 that would spill their payload
    /// onto the grid — and drops them, leaving the file transfer to
    /// the terminal the bytes are forwarded to. `vsd` sets this for
    /// good, not per attach: unlike a screen, a file has one correct
    /// destination and it is never the daemon's machine. See
    /// `VftEngine::set_relay`. Inherited by sub-engines.
    vft_relay: bool,
}

/// Default floor between §8.10 damage-rule evaluations for one portal.
///
/// The rule's second half fingerprints the whole visible grid, so its
/// cost is O(rows x cols) *per `WritePortal`* — independent of how many
/// bytes the write carried. vmux emits one `WritePortal` per pty
/// `read()`, so a pane streaming output drives it as fast as the reads
/// come, and six such panes saturated a core.
///
/// Rate-limiting it is explicitly sanctioned: §8.10 says a host "MAY
/// drop that fingerprint whenever it likes ... at the cost of one
/// missed detection round while it is re-established". The cheap first
/// half of the heuristic (a committed line) is unaffected and still
/// runs on every write, so ordinary scrolling output still lights a
/// pane up immediately. What this bounds is the in-place-repaint scan,
/// where 20 Hz is far finer than the "background pane has new output"
/// marker it feeds.
pub const DEFAULT_DAMAGE_MIN_INTERVAL: std::time::Duration =
    std::time::Duration::from_millis(50);

/// A decoded PRT snapshot, not yet installed. See
/// [`PrtEngine::decode_binary_snapshot`].
pub struct PrtSnapshot(PrtState);

impl PrtEngine {
    /// Construct the host's top-level PRT engine with default cell
    /// metrics (suitable for unit tests; `main.rs` should use
    /// `with_metrics_and_wakeup` so per-portal VFT engines can wake
    /// the event loop).
    pub fn new() -> Self {
        Self::with_all(
            Limits::default(),
            0,
            (8, 16),
            1.0,
            std::sync::Arc::new(|| {}),
            crate::vft::hooks::headless(),
            crate::vge::HostThemePalette::default(),
        )
    }

    /// Production constructor for the host's top-level engine. Desktop
    /// hooks default to headless — install them with
    /// [`Self::set_vft_hooks`]. The supplied wakeup is shared with
    /// every per-portal VFT engine
    /// spawned in this scope (and inherited by sub-engines), so a
    /// download chunk emitted by a worker inside a deeply nested
    /// portal still ticks the same main loop that drives the host.
    pub fn with_metrics_and_wakeup(
        cell_px: (u16, u16),
        scale_factor: f32,
        vft_wakeup: crate::vft::Wakeup,
    ) -> Self {
        Self::with_all(
            Limits::default(),
            0,
            cell_px,
            scale_factor,
            vft_wakeup,
            crate::vft::hooks::headless(),
            crate::vge::HostThemePalette::default(),
        )
    }

    /// Construct with explicit limits. Used by tests that need to pin
    /// caps; metrics default to the test-friendly values.
    #[allow(dead_code)] // tests-only
    pub fn with_limits(limits: Limits, depth: u32) -> Self {
        Self::with_all(
            limits,
            depth,
            (8, 16),
            1.0,
            std::sync::Arc::new(|| {}),
            crate::vft::hooks::headless(),
            crate::vge::HostThemePalette::default(),
        )
    }

    fn with_all(
        limits: Limits,
        depth: u32,
        cell_px: (u16, u16),
        scale_factor: f32,
        vft_wakeup: crate::vft::Wakeup,
        vft_hooks: crate::vft::Hooks,
        host_palette: crate::vge::HostThemePalette,
    ) -> Self {
        Self {
            // Backstop above the advertised WritePortal cap — see
            // the note on `crate::vge::state::apc_payload_cap`. A
            // body merely over `max_write_bytes` must reach the
            // command layer so it can answer err_write_too_large.
            apc: ApcStream::new().with_max_payload(
                crate::vge::state::apc_payload_cap(limits.max_write_bytes as usize),
            ),
            state: PrtState::new(),
            limits,
            depth,
            host_palette,
            pending_response_bytes: Vec::new(),
            pending_events: Vec::new(),
            top_of_live_screen: 0,
            cell_px,
            scale_factor,
            pending_image_deletes: Vec::new(),
            pending_clipboard_writes: Vec::new(),
            own_status: Vec::new(),
            vft_wakeup,
            vft_hooks,
            damage_min_interval: DEFAULT_DAMAGE_MIN_INTERVAL,
            portal_auto_reply: true,
            vft_relay: false,
        }
    }

    /// Override the §8.10 damage-rule rate limit. `Duration::ZERO`
    /// evaluates the rule on every eligible write. Set on the
    /// top-level engine after construction, like [`Self::set_vft_hooks`];
    /// sub-engines spawned afterwards inherit it.
    pub fn set_damage_min_interval(&mut self, interval: std::time::Duration) {
        self.damage_min_interval = interval;
    }

    /// Turn the portal reply channel on or off for this engine and
    /// everything below it: VGE command responses and DSR cursor
    /// reports. Off makes the engine a silent observer of its inner
    /// programs — it still parses every envelope and keeps its state
    /// current, it just doesn't speak. See [`Self::portal_auto_reply`]
    /// for who wants that and why.
    ///
    /// Takes effect immediately, on portals already open as well as on
    /// every portal and sub-engine created afterwards, so a session
    /// daemon can flip it as a renderer attaches and detaches.
    pub fn set_portal_auto_reply(&mut self, enabled: bool) {
        self.portal_auto_reply = enabled;
        // Both sets: a portal suspended on the other screen comes back
        // when the inner program swaps buffers (§5.4).
        let sets = [Some(&mut self.state.main), self.state.alt.as_mut()];
        for set in sets.into_iter().flatten() {
            for content in set.contents.values_mut() {
                content.vge.set_auto_reply_commands(enabled);
                content.vge.set_auto_reply_queries(enabled);
                content.children.set_portal_auto_reply(enabled);
            }
        }
    }

    /// Whether the portals in this scope answer their inner programs.
    /// Read by the snapshot decoder, which builds portals outside
    /// `cmd_create_portal`.
    pub(in crate::prt) fn portal_auto_reply(&self) -> bool {
        self.portal_auto_reply
    }

    /// Relay VFT rather than implement it, in this scope and every
    /// scope below. See [`Self::vft_relay`] for why a session daemon
    /// wants that and a terminal never does.
    pub fn set_vft_relay(&mut self, relay: bool) {
        self.vft_relay = relay;
        let sets = [Some(&mut self.state.main), self.state.alt.as_mut()];
        for set in sets.into_iter().flatten() {
            for content in set.contents.values_mut() {
                content.vft.set_relay(relay);
                content.children.set_vft_relay(relay);
            }
        }
    }

    /// Install the host's desktop hooks for VFT (§7.1 file picker,
    /// §6.1 open-after-finalize). Called once on the top-level engine
    /// after construction, like [`Self::set_host_palette`]; inherited
    /// by every child engine and per-portal VFT engine thereafter.
    pub fn set_vft_hooks(&mut self, hooks: crate::vft::Hooks) {
        self.vft_hooks = hooks;
    }

    /// Set the host palette seeded into the reserved `host.*` VGE style
    /// namespace (§7.3) in this scope and every scope below it.
    ///
    /// Unlike [`Self::set_metrics`], this reaches *existing* portals
    /// rather than only ones spawned afterwards. It has to: a session
    /// that outlives its renderer gets a fresh palette on every attach
    /// (`vsd`'s attach path), and a portal left on the palette it was
    /// created with would keep resolving `host.accent` to the colour of
    /// whichever renderer happened to attach first — visibly, since a
    /// `StyleRef` is resolved at render time against whatever the table
    /// holds.
    ///
    /// Each level is re-seeded at its own depth so that its contextual
    /// accent still rotates with nesting.
    pub fn set_host_palette(&mut self, palette: crate::vge::HostThemePalette) {
        let depth = self.depth;
        // Suspended portals must also be themed when their screen returns.
        let sets = [Some(&mut self.state.main), self.state.alt.as_mut()];
        for set in sets.into_iter().flatten() {
            for content in set.contents.values_mut() {
                content.vge.seed_host_styles(palette.clone(), depth + 1);
                content.children.set_host_palette(palette.clone());
            }
        }
        self.host_palette = palette;
    }

    /// Build the theme notification for this client and any clients it
    /// can reach through active or suspended portals. Keep these events
    /// out of the normal reply queue so the attach handler can send them
    /// once the renderer is ready for the clients' redraws.
    pub fn host_theme_change(&self) -> Vec<u8> {
        // An active portal manager consumes unsolicited PRT events.
        // A status hook or one-off palette probe can run in any pane.
        let sets = [Some(&self.state.main), self.state.alt.as_ref()];
        if sets.iter().flatten().all(|set| set.portals.is_empty()) {
            return Vec::new();
        }
        let mut frames = Vec::new();
        if let Some(theme) = self.host_palette.to_wire(self.depth) {
            append_frame(
                &mut frames,
                EVT_HOST_THEME_CHANGED,
                0,
                &host_theme_changed_body("", &theme),
            );
        }
        // A portal suspended on the other screen comes back when its
        // program swaps buffers (§5.4), and its clients must come back
        // themed too. Content ids are set-local, so deduplicate views
        // separately within each set.
        for set in sets.into_iter().flatten() {
            let mut sent = HashSet::new();
            for (id, view) in &set.portals {
                if sent.insert(view.content)
                    && let Some(content) = set.content(id)
                {
                    let child = content.children.host_theme_change();
                    if !child.is_empty() {
                        append_frame(&mut frames, EVT_RAW_REPLY, 0, &raw_reply_body(id, &child));
                    }
                }
            }
        }
        if frames.is_empty() {
            frames
        } else {
            wrap_t2c_envelope(&frames)
        }
    }

    /// Update the cell pixel dimensions and scale factor this engine
    /// reports to inner programs. Used by vsd's attach path so that
    /// per-portal sub-engines spawned after the renderer's probe
    /// arrives inherit the renderer's real metrics instead of the
    /// session-creation-time defaults. Existing portals keep the
    /// metrics they were spawned with; mid-flight reflow is not
    /// supported — that is [`Self::rescale`].
    pub fn set_metrics(&mut self, cell_px: (u16, u16), scale_factor: f32) {
        self.cell_px = cell_px;
        self.scale_factor = scale_factor;
    }

    /// The renderer's cell changed size under every portal at once — a
    /// window moved to an output with another scale. Unlike
    /// [`Self::set_metrics`] this reaches the portals that already
    /// exist, on both screens and at every depth, so what a client
    /// probes afterwards is the cell it is actually drawn in. Portal
    /// sizes are in cells and do not change.
    pub fn rescale(&mut self, cell_px: (u16, u16), scale_factor: f32) {
        self.set_metrics(cell_px, scale_factor);
        let sets = [Some(&mut self.state.main), self.state.alt.as_mut()];
        for set in sets.into_iter().flatten() {
            for content in set.contents.values_mut() {
                content.vge.set_dimensions(cell_px, scale_factor);
                content.children.rescale(cell_px, scale_factor);
            }
        }
    }

    /// Cell metrics inherited by per-portal sub-engines spawned in
    /// this scope. Used by the snapshot decoder.
    pub(in crate::prt) fn metrics_for_children(&self) -> ((u16, u16), f32) {
        (self.cell_px, self.scale_factor)
    }

    /// The `host.*` seed a per-portal VGE engine in this scope gets
    /// (§7.3): this engine's palette, keyed on the portal's depth.
    /// Used by the snapshot decoder, which rebuilds those engines from
    /// scratch and must seed them the way `cmd_create_portal` does.
    pub(in crate::prt) fn host_seed_for_children(
        &self,
    ) -> (crate::vge::HostThemePalette, u32) {
        (self.host_palette.clone(), self.depth + 1)
    }

    /// Build a fresh child PrtEngine sized like one of this engine's
    /// portals (one nesting level deeper), inheriting `Limits`,
    /// `cell_px`, `scale_factor`, the damage-rule rate limit, and the
    /// VFT wakeup and hooks. Used by the snapshot decoder before
    /// recursively populating the child's state.
    pub(in crate::prt) fn child_engine_scaffold(&self) -> Self {
        let mut child = Self::with_all(
            self.limits,
            self.depth + 1,
            self.cell_px,
            self.scale_factor,
            self.vft_wakeup.clone(),
            self.vft_hooks.clone(),
            self.host_palette.clone(),
        );
        child.damage_min_interval = self.damage_min_interval;
        child.portal_auto_reply = self.portal_auto_reply;
        child.vft_relay = self.vft_relay;
        child
    }

    /// Build a fresh per-portal VFT engine carrying this engine's
    /// wakeup and desktop hooks. VFT in-flight transfer state is not
    /// snapshotted; on
    /// reattach every portal starts with an empty transfer table.
    pub(in crate::prt) fn spawn_portal_vft(&self) -> crate::vft::VftEngine {
        let mut vft = crate::vft::VftEngine::with_wakeup_and_hooks(
            self.vft_wakeup.clone(),
            self.vft_hooks.clone(),
        );
        vft.set_relay(self.vft_relay);
        vft
    }

    /// Replace `state` with one decoded from a binary snapshot. Used
    /// only by [`crate::prt::snapshot::decode_engine_into`]; the new
    /// state is constructed with the recursion already done.
    pub(in crate::prt) fn install_state_from_snapshot(&mut self, state: PrtState) {
        self.state = state;
        // Replies and events stay queued. They answer commands the
        // outgoing state already applied, so they belong to whoever is
        // reading the stream at this point, not to the state being
        // installed — and at a detach that is the session, whose last
        // commands arrive in the same chunk as the `DetachNotify`
        // routinely. Dropped, those requests go unanswered and their
        // senders block.
        self.pending_image_deletes.clear();
        self.pending_clipboard_writes.clear();
        // `top_of_live_screen` is left alone: the origin
        // `Scrollback`-anchored portals reference belongs to the
        // parent vt100 and arrives with its own fragment. The caller
        // restores that first, then calls
        // [`Self::sync_top_of_live_screen`].
    }

    /// Serialize this engine's state as a binary blob for the VSS
    /// extension's `PrtFragment` payload. Recursive: each portal's
    /// payload contains its own vt100 snapshot, per-portal VGE
    /// snapshot, and a child PRT snapshot. See `doc/session-manager.md`
    /// §4.3. VFT engines are not serialized (in-flight transfers are
    /// abandoned on reattach).
    #[must_use]
    pub fn binary_snapshot(&self) -> Vec<u8> {
        let mut out = Vec::new();
        crate::prt::snapshot::encode_engine(self, &mut out);
        out
    }

    /// Replace this engine's state with one decoded from a snapshot
    /// produced by [`Self::binary_snapshot`]. On error the engine
    /// state is left untouched.
    pub fn restore_from_binary_snapshot(
        &mut self,
        bytes: &[u8],
    ) -> Result<(), crate::prt::snapshot::SnapshotError> {
        crate::prt::snapshot::decode_engine_into(self, bytes)
    }

    /// The decoding half of [`Self::restore_from_binary_snapshot`],
    /// leaving this engine as it is — so a VSS restore can read all
    /// three of its parts before installing any (`pipeline::restore`).
    pub fn decode_binary_snapshot(
        &self,
        bytes: &[u8],
    ) -> Result<PrtSnapshot, crate::prt::snapshot::SnapshotError> {
        crate::prt::snapshot::decode_engine(self, bytes).map(PrtSnapshot)
    }

    /// The installing half of [`Self::restore_from_binary_snapshot`].
    pub fn install_binary_snapshot(&mut self, decoded: PrtSnapshot) {
        self.install_state_from_snapshot(decoded.0);
    }

    /// Drain every pending image-delete in this engine's subtree:
    /// (a) IDs accumulated from portal removals at this scope,
    /// (b) per-portal VGE engines' pending DropImage IDs,
    /// (c) recursively, the same from each portal's sub-engine.
    ///
    /// Caller (renderer) is responsible for `canvas.delete_image(id)`
    /// on each ID.
    pub fn take_all_pending_image_deletes(&mut self) -> Vec<crate::vge::GpuImageId> {
        let mut deletes: Vec<crate::vge::GpuImageId> =
            std::mem::take(&mut self.pending_image_deletes);
        Self::collect_pending_from_set(&mut self.state.main, &mut deletes);
        if let Some(alt) = &mut self.state.alt {
            Self::collect_pending_from_set(alt, &mut deletes);
        }
        deletes
    }

    fn collect_pending_from_set(
        set: &mut PortalSet,
        out: &mut Vec<crate::vge::GpuImageId>,
    ) {
        // Per buffer, not per view: a forked buffer would otherwise
        // surrender the same handles twice.
        for content in set.contents_mut() {
            out.extend(content.vge.take_pending_image_deletes());
            out.extend(content.children.take_all_pending_image_deletes());
        }
    }

    /// Drain every GPU image handle reachable from this engine — its
    /// own scope-pending deletes plus every portal's subtree. Invoked
    /// by `Portal::drain_for_destroy` when a parent portal is being
    /// torn down so all the per-portal VGE engines below it surrender
    /// their handles in one pass.
    pub fn take_subtree_for_destroy(&mut self) -> Vec<crate::vge::GpuImageId> {
        let mut deletes: Vec<crate::vge::GpuImageId> =
            std::mem::take(&mut self.pending_image_deletes);
        for content in self.state.main.contents_mut() {
            deletes.extend(content.drain_for_destroy());
        }
        if let Some(alt) = &mut self.state.alt {
            for content in alt.contents_mut() {
                deletes.extend(content.drain_for_destroy());
            }
        }
        deletes
    }

    /// Top-of-live-screen exposed for anchor-line math (rendering).
    /// `0` until the engine's first `after_vt100_process` call.
    #[allow(dead_code)] // Phase 6 (renderer reads this)
    pub fn top_of_live_screen(&self) -> i64 {
        self.top_of_live_screen
    }

    /// Re-read the line origin from `parser` without any of
    /// [`Self::after_vt100_process`]'s side effects. Call after
    /// restoring a VSS snapshot (which installs a fresh vt100 state,
    /// line origin included) so the first paint puts
    /// `Scrollback`-anchored portals on the row they were pinned to.
    pub fn sync_top_of_live_screen<CB: vt100::Callbacks>(
        &mut self,
        parser: &vt100::Parser<CB>,
    ) {
        self.top_of_live_screen = parser.screen().top_of_live_screen();
    }

    #[allow(dead_code)] // Phase 6 / introspection
    pub fn depth(&self) -> u32 {
        self.depth
    }

    /// Drain queued response bytes (one or more APC envelopes) ready to
    /// write to the PTY master.
    pub fn take_responses(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.pending_response_bytes)
    }

    /// Drain decoded OSC 52 set payloads observed in any portal under
    /// this engine since the last call. The host (`App`) feeds these to
    /// the system clipboard; the corresponding `EVT_CLIPBOARD_OP` PRT
    /// frames are still emitted to the engine's client.
    pub fn take_pending_clipboard_writes(&mut self) -> Vec<String> {
        std::mem::take(&mut self.pending_clipboard_writes)
    }

    /// Ingest raw PTY bytes. Returns the passthrough byte slice that
    /// should be forwarded to the next layer (VGE, then vt100).
    ///
    /// Envelopes this engine's parser dropped for exceeding its payload
    /// cap since the last call. A drop is silent on the wire — there is
    /// no `request_id` left to answer, and a malformed or hostile
    /// stream should not get replies — so the host reads this to report
    /// it instead of leaving the sender's command unexplained.
    pub fn take_apc_overflows(&mut self) -> u32 {
        self.apc.take_overflows()
    }

    /// Convenience wrapper around `process_pty_chunk_full` for callers
    /// that don't need the terminal-event surface — kept for API
    /// symmetry with the VGE engine.
    #[allow(dead_code)]
    pub fn process_pty_chunk(&mut self, input: &[u8]) -> Vec<u8> {
        self.process_pty_chunk_full(input).passthrough
    }

    /// [`Self::process_pty_chunk_full`] with the renderer's hit tester
    /// available to the per-portal VGE engines, so a `QueryHit` (VGE
    /// §15) from an inner program can be answered. The plain entry
    /// point passes none, which is what a host that is not painting
    /// (`vsd`) wants.
    pub fn process_pty_chunk_with_hit(
        &mut self,
        input: &[u8],
        hit: Option<&dyn crate::vge::state::HitTester>,
    ) -> ChunkOutput {
        self.feed_chunk(input, hit)
    }

    /// Variant of `process_pty_chunk` that also surfaces the terminal
    /// events observed in this chunk, for the reactions that belong to
    /// a layer this engine doesn't own (VFT aborting its transfers on
    /// RIS, the parent vt100 answering a cursor query). The portal-set
    /// reactions are *not* the caller's to make: they are applied here,
    /// interleaved with the commands, because a chunk's own ordering
    /// decides what a command means.
    ///
    /// That interleaving is the whole reason `Output` is one ordered
    /// list. A single read can carry an alt-screen switch followed by
    /// a `CreatePortal` — which is exactly what a client that enters
    /// the alt screen and lays out its panes in the same breath emits,
    /// and what a network hop between it and us then coalesces into
    /// one chunk. Dispatching every envelope first and reacting to the
    /// switch afterwards filed that portal under the outgoing screen,
    /// where the switch immediately suspended it: the client believed
    /// in a portal the host had parked out of sight.
    pub fn process_pty_chunk_full(&mut self, input: &[u8]) -> ChunkOutput {
        self.feed_chunk(input, None)
    }

    fn feed_chunk(
        &mut self,
        input: &[u8],
        hit: Option<&dyn crate::vge::state::HitTester>,
    ) -> ChunkOutput {
        let out = self.apc.feed(input);
        let mut terminal_events = Vec::new();
        for item in out.items {
            match item {
                Item::Payload(payload) => self.handle_envelope_payload(&payload, hit),
                Item::Event(ev) => {
                    self.handle_terminal_event(ev);
                    terminal_events.push(ev);
                }
            }
        }
        ChunkOutput {
            passthrough: out.passthrough,
            terminal_events,
        }
    }

    /// Queue an event frame to be flushed into the current response
    /// envelope at the end of the current command's dispatch (§1.2).
    fn emit_event(&mut self, frame_type: u8, body: Vec<u8>) {
        self.pending_events.push((frame_type, body));
    }

    /// Deliver terminal-generated input through the owning portal's reply route.
    pub fn emit_input_for_path(&mut self, path: &[String], bytes: &[u8]) -> bool {
        let Some((head, tail)) = path.split_first() else {
            return false;
        };
        let Some(content) = self.state.current_mut().content_mut(head) else {
            return false;
        };
        if tail.is_empty() {
            self.emit_event(EVT_RAW_REPLY, raw_reply_body(head, bytes));
        } else {
            if !content.children.emit_input_for_path(tail, bytes) {
                return false;
            }
            content.children.flush_pending_events();
            let inner = content.children.take_responses();
            self.emit_event(EVT_RAW_REPLY, raw_reply_body(head, &inner));
        }
        true
    }

    /// Queue an `EVT_PORTAL_SCROLL_DELTA` (§8.11) for the leaf portal at
    /// `path` so its owning client can apply the requested relative
    /// change to the portal's scrollback offset. Positive `delta` =
    /// deeper into history, negative = toward live (matches the units of
    /// `vt100::Screen::set_scrollback` deltas). The event is queued at
    /// whichever engine in the tree owns the leaf; for nested portals,
    /// the inner engine's queued envelope is cascaded up as a
    /// `RawReply` so it reaches the leaf's client (same fan-out the
    /// regular per-portal event flow uses, §10 nested-event handling).
    ///
    /// Returns `true` if every segment of `path` resolved and the event
    /// was queued; `false` if any segment was unknown. Caller is
    /// responsible for `flush_pending_events()` + `take_responses()` to
    /// actually surface the bytes onto the PTY.
    pub fn emit_scroll_delta_for_path(&mut self, path: &[String], delta: i32) -> bool {
        if path.is_empty() {
            return false;
        }
        let head = &path[0];
        if path.len() == 1 {
            if !self.state.current().portals.contains_key(head) {
                return false;
            }
            self.emit_event(
                EVT_PORTAL_SCROLL_DELTA,
                portal_scroll_delta_body(head, delta),
            );
            return true;
        }
        let inner_bytes = {
            let Some(content) = self.state.current_mut().content_mut(head) else {
                return false;
            };
            if !content.children.emit_scroll_delta_for_path(&path[1..], delta) {
                return false;
            }
            content.children.flush_pending_events();
            content.children.take_responses()
        };
        if !inner_bytes.is_empty() {
            self.emit_event(EVT_RAW_REPLY, raw_reply_body(head, &inner_bytes));
        }
        true
    }

    /// Queue an `EVT_PORTAL_SCROLL_SET` (§8.12) for the leaf portal at
    /// `path` so its owning client can move that portal's view to `to`. Sibling to [`Self::emit_scroll_delta_for_path`] — same
    /// cascade-up-as-RawReply behavior for nested portals; same
    /// caller responsibility to follow up with `flush_pending_events()`
    /// and `take_responses()`.
    pub fn emit_scroll_set_for_path(&mut self, path: &[String], to: ScrollTarget) -> bool {
        if path.is_empty() {
            return false;
        }
        let head = &path[0];
        if path.len() == 1 {
            if !self.state.current().portals.contains_key(head) {
                return false;
            }
            self.emit_event(
                EVT_PORTAL_SCROLL_SET,
                portal_scroll_set_body(head, to),
            );
            return true;
        }
        let inner_bytes = {
            let Some(content) = self.state.current_mut().content_mut(head) else {
                return false;
            };
            if !content.children.emit_scroll_set_for_path(&path[1..], to) {
                return false;
            }
            content.children.flush_pending_events();
            content.children.take_responses()
        };
        if !inner_bytes.is_empty() {
            self.emit_event(EVT_RAW_REPLY, raw_reply_body(head, &inner_bytes));
        }
        true
    }

    /// Wrap any leftover events into a standalone t2c envelope and
    /// append to `pending_response_bytes`. Called after free-floating
    /// event sources (terminal-event reactions, alt-screen swap,
    /// scrollback eviction) — events generated mid-command are
    /// flushed by `dispatch_frame` directly into the response envelope.
    pub fn flush_pending_events(&mut self) {
        if self.pending_events.is_empty() {
            return;
        }
        let mut frames = Vec::new();
        for (frame_type, body) in self.pending_events.drain(..) {
            append_frame(&mut frames, frame_type, 0, &body);
        }
        self.queue_envelope(frames);
    }

    /// Drive every per-portal VFT engine in this scope's active
    /// portal set, recursively, and emit any responses they produced
    /// as RawReply events for their containing portal (§10
    /// vft-in-portal). Suspended sets (e.g. main while on alt) are
    /// not driven in v1; their workers buffer events and drain on
    /// the next screen swap. Calls `flush_pending_events` at the end
    /// so the resulting envelopes ride out via the next
    /// `take_responses`.
    pub fn drive_and_flush_vft(&mut self) {
        if self.vft_relay {
            // Nothing to drive here or below: a relay starts no
            // transfers, so it owns no workers. Skipping the walk
            // also spares the daemon a per-chunk clone of every
            // portal id in the tree.
            return;
        }
        let portal_ids: Vec<String> = self
            .state
            .current()
            .portals
            .keys()
            .cloned()
            .collect();
        for id in portal_ids {
            let bundle = {
                let Some(content) = self.state.current_mut().content_mut(&id) else {
                    continue;
                };
                content.vft.drive();
                content.children.drive_and_flush_vft();
                let mut b = content.vft.take_responses();
                b.extend_from_slice(&content.children.take_responses());
                b
            };
            if !bundle.is_empty() {
                self.emit_event(EVT_RAW_REPLY, raw_reply_body(&id, &bundle));
            }
        }
        self.flush_pending_events();
    }

    /// Abort every transfer in this scope's active portal set,
    /// recursively, each portal's `TransferAborted` events surfacing as
    /// a RawReply for it — the route [`Self::drive_and_flush_vft`]
    /// gives the events those transfers would otherwise have produced.
    ///
    /// For an ending attach (§4.5 of the session-manager doc): the
    /// restore that follows replaces these portals and drops their VFT
    /// engines, which would stop the transfers but tell nobody. Aborted
    /// first, the client inside the session hears about it.
    pub fn abort_all_vft(&mut self, reason: u8, message: &str) {
        if self.vft_relay {
            // A relay starts no transfers; see `drive_and_flush_vft`.
            return;
        }
        let portal_ids: Vec<String> = self
            .state
            .current()
            .portals
            .keys()
            .cloned()
            .collect();
        for id in portal_ids {
            let bundle = {
                let Some(content) = self.state.current_mut().content_mut(&id) else {
                    continue;
                };
                content.vft.abort_all(reason, message);
                content.children.abort_all_vft(reason, message);
                let mut b = content.vft.take_responses();
                b.extend_from_slice(&content.children.take_responses());
                b
            };
            if !bundle.is_empty() {
                self.emit_event(EVT_RAW_REPLY, raw_reply_body(&id, &bundle));
            }
        }
        self.flush_pending_events();
    }

    /// React to one `TerminalEvent` observed by the apc stream scoped
    /// to this engine, at the point in the stream it was seen:
    /// HardReset/SoftReset wipe this engine's active portal set,
    /// EraseDisplay/EraseScrollback cull it, the alt-screen swaps move
    /// it aside and back (§5.4), and the two cursor-position queries
    /// are left to the caller (the parent vt100 owner answers them;
    /// the engine itself has no vt100 to query).
    fn handle_terminal_event(&mut self, ev: TerminalEvent) {
        match ev {
            TerminalEvent::HardReset => {
                self.scope_reset();
                // RIS rebuilds vt100's screen from scratch, line
                // origin included, so follow it back to 0 now
                // rather than waiting for the post-chunk refresh —
                // a later command in this same chunk must anchor
                // against the reset screen. (DECSTR doesn't move
                // the screen and so doesn't move the origin.)
                self.top_of_live_screen = 0;
            }
            TerminalEvent::SoftReset => self.scope_reset(),
            TerminalEvent::EraseDisplay => self.cull_for_erase_display(),
            TerminalEvent::EraseScrollback => self.cull_for_erase_scrollback(),
            TerminalEvent::AltScreenEnter => self.enter_alt_scope(),
            TerminalEvent::AltScreenLeave => self.leave_alt_scope(),
            TerminalEvent::CursorPositionQuery
            | TerminalEvent::ExtendedCursorPositionQuery => {}
        }
    }

    /// §5.4 — suspend the main portal set behind a fresh alt one. No
    /// eviction events: the main set is parked, not dropped.
    fn enter_alt_scope(&mut self) {
        self.state.enter_alt_screen();
    }

    /// §5.4 — drop the alt set, resume main, and tell each dropped
    /// portal's client why it went away (§8.7 reason=2).
    fn leave_alt_scope(&mut self) {
        let Some(mut dropped) = self.state.leave_alt_screen() else {
            return;
        };
        for mut content in dropped.drain_contents() {
            self.pending_image_deletes.extend(content.drain_for_destroy());
        }
        let ids: Vec<String> = dropped.portals.keys().cloned().collect();
        for id in ids {
            self.emit_event(EVT_PORTAL_EVICTED, portal_evicted_body(&id, EVICT_ALT_SWAP));
        }
    }

    /// Update line tracking and react to alt-screen transitions on the
    /// vt100 this engine is anchored to. At the host level this is the
    /// host's vt100; inside a portal this is the parent portal's
    /// vt100. Drops portals that have fallen off the bottom of
    /// scrollback (PortalEvicted reason=0) and emits PortalEvicted
    /// reason=2 for any alt-set portals dropped on alt-screen exit.
    pub fn after_vt100_process<CB: vt100::Callbacks>(
        &mut self,
        parser: &mut vt100::Parser<CB>,
    ) {
        // §5.4 — reconcile against the vt100. The swap itself is
        // normally handled where it was seen in the byte stream (the
        // apc stream's AltScreenEnter/Leave), which is what keeps a
        // command that follows it in the same chunk on the right
        // screen. This is the backstop for the screen moving without
        // us reading a sequence for it: a VSS snapshot restore, or RIS
        // dropping the alt grid. Both paths are transition-guarded, so
        // whichever runs first makes the other a no-op.
        let now_alt = parser.screen().alternate_screen();
        if now_alt && !self.state.on_alt() {
            self.enter_alt_scope();
        } else if !now_alt && self.state.on_alt() {
            self.leave_alt_scope();
            // Don't reset the line origin here: `set_size` resizes the
            // *main* grid too, so a resize while the alt screen was up
            // pushes/pulls main-grid rows and genuinely moves the main
            // screen's text. The refresh below picks that up in one
            // step; discarding it would land Scrollback-anchored
            // portals N rows off after a resize-during-alt round trip.
        }

        // Anchor math is meaningful only on the main screen — the alt
        // screen has no scrollback (§5.3 per VGE precedent).
        if !self.state.on_alt() {
            self.top_of_live_screen = parser.screen().top_of_live_screen();
            self.evict_off_scrollback(parser.screen().scrollback_fill());
        }
    }

    /// §5.7 RIS / DECSTR scope reset: wipe every portal on the active
    /// set, emit PortalEvicted reason=1 for each, and reset focus.
    fn scope_reset(&mut self) {
        if self.state.current().portals.is_empty()
            && matches!(self.state.focus, FocusKind::Host)
        {
            return;
        }
        let ids: Vec<String> =
            self.state.current_mut().portals.drain().map(|(id, _)| id).collect();
        for mut content in self.state.current_mut().drain_contents() {
            self.pending_image_deletes
                .extend(content.drain_for_destroy());
        }
        for id in &ids {
            self.emit_event(
                EVT_PORTAL_EVICTED,
                portal_evicted_body(id, EVICT_ERASE),
            );
        }
        if matches!(self.state.focus, FocusKind::Portal(_)) {
            self.state.focus = FocusKind::Host;
        }
    }

    /// §5.8 ESC[2J: drop every portal whose effective anchor lies in
    /// the live region. For Live portals that's always; for Scrollback
    /// portals it means anchor_line >= top_of_live_screen.
    fn cull_for_erase_display(&mut self) {
        let top = self.top_of_live_screen;
        let to_drop: Vec<String> = self
            .state
            .current()
            .portals
            .iter()
            .filter_map(|(id, p)| match p.anchor {
                PortalAnchor::Live { .. } => Some(id.clone()),
                PortalAnchor::Scrollback { anchor_line } if anchor_line >= top => {
                    Some(id.clone())
                }
                _ => None,
            })
            .collect();
        for id in to_drop {
            // Only the last view of a buffer tears it down; dropping one
            // view of a forked pair leaves the survivor working.
            if let Some(mut content) = self.state.current_mut().remove_view(&id) {
                self.pending_image_deletes
                    .extend(content.drain_for_destroy());
            }
            self.emit_event(
                EVT_PORTAL_EVICTED,
                portal_evicted_body(&id, EVICT_ERASE),
            );
        }
    }

    /// §5.8 ESC[3J: drop every Scrollback portal whose anchor_line is
    /// in the scrollback region (anchor_line < top_of_live_screen).
    /// Live portals are unaffected.
    fn cull_for_erase_scrollback(&mut self) {
        let top = self.top_of_live_screen;
        let to_drop: Vec<String> = self
            .state
            .current()
            .portals
            .iter()
            .filter_map(|(id, p)| match p.anchor {
                PortalAnchor::Scrollback { anchor_line } if anchor_line < top => {
                    Some(id.clone())
                }
                _ => None,
            })
            .collect();
        for id in to_drop {
            // Only the last view of a buffer tears it down; dropping one
            // view of a forked pair leaves the survivor working.
            if let Some(mut content) = self.state.current_mut().remove_view(&id) {
                self.pending_image_deletes
                    .extend(content.drain_for_destroy());
            }
            self.emit_event(
                EVT_PORTAL_EVICTED,
                portal_evicted_body(&id, EVICT_ERASE),
            );
        }
    }

    /// §5.2 — drop Scrollback portals whose anchor_line has fallen off
    /// the bottom of the parser's scrollback ring. Emit PortalEvicted
    /// reason=0 for each.
    fn evict_off_scrollback(&mut self, scrollback_fill: usize) {
        if scrollback_fill == 0 && self.top_of_live_screen == 0 {
            // Nothing has ever scrolled; keep pre-scroll anchors alive.
            return;
        }
        let oldest_visible =
            self.top_of_live_screen - scrollback_fill as i64;
        let to_evict: Vec<String> = self
            .state
            .current()
            .portals
            .iter()
            .filter_map(|(id, p)| match p.anchor {
                PortalAnchor::Scrollback { anchor_line } if anchor_line < oldest_visible => {
                    Some(id.clone())
                }
                _ => None,
            })
            .collect();
        for id in to_evict {
            // Only the last view of a buffer tears it down; dropping one
            // view of a forked pair leaves the survivor working.
            if let Some(mut content) = self.state.current_mut().remove_view(&id) {
                self.pending_image_deletes
                    .extend(content.drain_for_destroy());
            }
            self.emit_event(
                EVT_PORTAL_EVICTED,
                portal_evicted_body(&id, EVICT_SCROLLBACK),
            );
        }
    }

    fn queue_envelope(&mut self, frames_buf: Vec<u8>) {
        let env = wrap_t2c_envelope(&frames_buf);
        self.pending_response_bytes.extend_from_slice(&env);
    }

    fn handle_envelope_payload(
        &mut self,
        payload: &[u8],
        hit: Option<&dyn crate::vge::state::HitTester>,
    ) {
        let mut frames_buf: Vec<u8> = Vec::new();

        let mut r = Reader::new(payload);
        let version = match r.u8() {
            Ok(v) => v,
            Err(_) => return, // can't even respond — corrupt envelope
        };
        if version > PROTOCOL_VERSION {
            // Future version we can't safely parse. Surface unsupported
            // with request_id 0 (we haven't read it yet).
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

            self.dispatch_frame(frame_type, request_id, body, &mut frames_buf, hit);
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
        hit: Option<&dyn crate::vge::state::HitTester>,
    ) {
        // §1.2 — the sender's explicit "apply but don't ack" sentinel.
        // Errors are suppressed along with successes: a sender that
        // asked for silence cannot read an error either, and the bytes
        // would land in the pane's input queue.
        let quiet = request_id == REQ_ID_NO_RESPONSE;
        match command::parse(frame_type, body) {
            Err(code) => {
                if !quiet {
                    append_frame(out_frames, RSP_ERR, request_id, &err_body(code, ""));
                }
            }
            Ok(cmd) => match self.apply_command(cmd, hit) {
                Ok(rsp_body) => {
                    if !quiet {
                        let rsp_type =
                            if frame_type == CMD_PROBE { RSP_PROBE } else { RSP_OK };
                        append_frame(out_frames, rsp_type, request_id, &rsp_body);
                    }
                }
                Err((code, msg)) => {
                    if !quiet {
                        append_frame(out_frames, RSP_ERR, request_id, &err_body(code, msg));
                    }
                }
            },
        }
        // §1.2: events generated during a command appear after that
        // command's response, in the same envelope.
        for (event_type, event_body) in self.pending_events.drain(..) {
            append_frame(out_frames, event_type, 0, &event_body);
        }
    }

    fn apply_command(
        &mut self,
        cmd: Command,
        hit: Option<&dyn crate::vge::state::HitTester>,
    ) -> Result<Vec<u8>, (u16, &'static str)> {
        match cmd {
            Command::Probe => self.cmd_probe(),
            Command::CreatePortal(b) => self.cmd_create_portal(b),
            Command::DeletePortal { id } => self.cmd_delete_portal(&id),
            Command::UpdateSize { id, new_w, new_h } => {
                self.cmd_update_size(&id, new_w, new_h)
            }
            Command::UpdateOrigin(b) => self.cmd_update_origin(b),
            Command::UpdateVisibility { id, is_visible } => {
                self.cmd_update_visibility(&id, is_visible)
            }
            Command::UpdateDrawOrder { id, draw_order } => {
                self.cmd_update_draw_order(&id, draw_order)
            }
            Command::ClearAll => self.cmd_clear_all(),
            Command::WritePortal(b) => self.cmd_write_portal(b, hit),
            Command::SetFocus { target } => self.cmd_set_focus(target),
            Command::SetCursorStyle { unfocused } => self.cmd_set_cursor_style(unfocused),
            Command::SetPortalScrollback { id, to } => self.cmd_set_portal_scrollback(&id, to),
            Command::ForkPortal(b) => self.cmd_fork_portal(b),
            Command::SetStatus(op) => {
                // §9.4 — at the top level there is no portal to attach
                // the item to, and bare veter shows none, so it is
                // acknowledged and dropped.
                if self.depth > 0 {
                    self.own_status.push(op);
                }
                Ok(Vec::new())
            }
        }
    }

    fn cmd_probe(&mut self) -> Result<Vec<u8>, (u16, &'static str)> {
        let pb = ProbeBody {
            protocol_version: u16::from(PROTOCOL_VERSION),
            max_portals: self.limits.max_portals,
            max_portal_cells_w: self.limits.max_portal_cells_w,
            max_portal_cells_h: self.limits.max_portal_cells_h,
            max_scrollback_lines: self.limits.max_scrollback_lines,
            max_write_bytes: self.limits.max_write_bytes,
            features: self.limits.features,
            max_nesting_depth: self.limits.max_nesting_depth,
            // §10 — advertise host-themed styles only when a palette is
            // actually seeded, OR'd into the existing VGE-integration byte.
            vge_features: self.limits.vge_features.map(|f| {
                if self.host_palette.is_empty() {
                    f
                } else {
                    // The change event only means anything to a client
                    // that got a palette in the first place, so it
                    // rides the same condition.
                    f | FEAT_VGE_HOST_THEMED_STYLES | FEAT_VGE_HOST_THEME_EVENTS
                }
            }),
            // The palette as this engine's depth sees it, so a client can
            // derive its own shades from the colours it references.
            theme: self.host_palette.to_wire(self.depth),
        };
        Ok(pb.encode())
    }

    fn cmd_create_portal(
        &mut self,
        b: CreatePortalBody,
    ) -> Result<Vec<u8>, (u16, &'static str)> {
        // Validate atomically — no mutation until every check passes.
        if b.size_w == 0 || b.size_h == 0 {
            return Err((ERR_SIZE_OUT_OF_RANGE, "size must be >= 1"));
        }
        if b.size_w > self.limits.max_portal_cells_w
            || b.size_h > self.limits.max_portal_cells_h
        {
            return Err((ERR_SIZE_OUT_OF_RANGE, "size exceeds cap"));
        }
        // §5.5 nesting check happens at the engine that would *contain*
        // the new sub-engine: that's `self`. The new sub-engine has
        // depth `self.depth + 1`, which must not exceed
        // `max_nesting_depth`.
        if self.depth >= u32::from(self.limits.max_nesting_depth) {
            return Err((ERR_MAX_NESTING_DEPTH, "max_nesting_depth exceeded"));
        }
        {
            let set = self.state.current();
            if set.portals.contains_key(&b.id) {
                return Err((ERR_DUPLICATE_ID, "id in use"));
            }
            if (set.portals.len() as u32) >= self.limits.max_portals {
                return Err((ERR_TOO_MANY_PORTALS, "portal budget exhausted"));
            }
        }

        // Mutate.
        let scrollback =
            (b.scrollback_lines.min(self.limits.max_scrollback_lines)) as usize;
        let rows = b.size_h as u16;
        let cols = b.size_w as u16;
        let vt = vt100::Parser::new_with_callbacks(
            rows,
            cols,
            scrollback,
            PortalCallbacks::default(),
        );
        let initial_cache = PolledStateCache::from_screen(vt.screen());
        let anchor = match b.anchor_mode {
            AnchorMode::Live => PortalAnchor::Live {
                origin_y: b.origin_y,
            },
            AnchorMode::Scrollback => PortalAnchor::Scrollback {
                anchor_line: self.top_of_live_screen + i64::from(b.origin_y),
            },
        };
        let mut child_engine = PrtEngine::with_all(
            self.limits,
            self.depth + 1,
            self.cell_px,
            self.scale_factor,
            self.vft_wakeup.clone(),
            self.vft_hooks.clone(),
            self.host_palette.clone(),
        );
        child_engine.damage_min_interval = self.damage_min_interval;
        child_engine.portal_auto_reply = self.portal_auto_reply;
        child_engine.vft_relay = self.vft_relay;
        let mut portal_vge = crate::vge::VgeEngine::new(self.cell_px, self.scale_factor);
        // §10 + §13.4 — leave PRT as the sole DSR responder inside the
        // portal so an inner `\x1b[6n` produces exactly one reply.
        portal_vge.set_auto_reply_dsr(false);
        // A silent observer answers nothing: see
        // `set_portal_auto_reply`.
        portal_vge.set_auto_reply_commands(self.portal_auto_reply);
        // DA1 / DA2 / XTVERSION / DECRQM are the portal VGE engine's to
        // answer, unlike DSR just above: PRT answers none of them, and
        // a program inside the portal blocks on DA1 exactly as it would
        // on the host grid.
        portal_vge.set_auto_reply_queries(self.portal_auto_reply);
        // §7.3 — seed the reserved `host.*` styles, keyed on this portal's
        // depth so nested clients pick up distinct accent colors. No-op
        // when the host palette is empty.
        portal_vge.seed_host_styles(self.host_palette.clone(), self.depth + 1);

        // §10 (vft-in-portal) — every portal owns its own VFT engine.
        // Workers share the host's wakeup so async events from any
        // depth tick the host's main loop. In a relay it parses and
        // drops instead (`vft_relay`).
        let portal_vft = self.spawn_portal_vft();

        let set = self.state.current_mut();
        let creation_seq = set.next_seq();
        // A plain CreatePortal makes a buffer and the single view onto
        // it. `ForkPortal` (§6.9) is the path that adds a second view to
        // an existing buffer instead of allocating a new one.
        let content = PortalContent {
            size_w: b.size_w,
            size_h: b.size_h,
            scrollback_lines: scrollback as u32,
            views: 1,
            vt,
            children: child_engine,
            vge: portal_vge,
            vft: portal_vft,
            vss: crate::vss::VssEngine::new(),
            ses: crate::ses::SesEngine::new(),
            pre_attach_backup: None,
            state_cache: initial_cache,
            damage_baseline: None,
            last_damage_eval: None,
            pending_cursor_queries: 0,
            pending_extended_cursor_queries: 0,
        };
        let content_id = set.insert_content(content);
        let portal = Portal {
            id: b.id.clone(),
            content: content_id,
            origin_x: b.origin_x,
            anchor,
            is_visible: b.is_visible,
            draw_order: b.draw_order,
            creation_seq,
            view_anchor: None,
        };
        set.portals.insert(b.id, portal);
        Ok(Vec::new())
    }

    /// §6.9 — add a second view onto `src_id`'s buffer.
    ///
    /// No new grid, no new engines, no nesting-depth cost: the buffer
    /// and its whole sub-portal subtree already exist and are simply
    /// referenced once more. What the new view gets of its own is a
    /// position, a draw order, visibility and a scroll offset.
    ///
    /// Forking is symmetric on purpose. The result is two peers with no
    /// notion of which came first, so writes through either reach the
    /// same buffer and deleting either leaves the other fully working
    /// (`cmd_delete_portal`).
    fn cmd_fork_portal(
        &mut self,
        b: ForkPortalBody,
    ) -> Result<Vec<u8>, (u16, &'static str)> {
        // Validate before mutating: failures leave the table untouched.
        let content_id = {
            let set = self.state.current();
            if set.portals.contains_key(&b.new_id) {
                return Err((ERR_DUPLICATE_ID, "id in use"));
            }
            if (set.portals.len() as u32) >= self.limits.max_portals {
                return Err((ERR_TOO_MANY_PORTALS, "portal budget exhausted"));
            }
            let Some(src) = set.portals.get(&b.src_id) else {
                return Err((ERR_UNKNOWN_PORTAL, "src id not found"));
            };
            src.content
        };

        let anchor = match b.anchor_mode {
            AnchorMode::Live => PortalAnchor::Live {
                origin_y: b.origin_y,
            },
            AnchorMode::Scrollback => PortalAnchor::Scrollback {
                anchor_line: self.top_of_live_screen + i64::from(b.origin_y),
            },
        };

        let set = self.state.current_mut();
        let creation_seq = set.next_seq();
        if let Some(content) = set.contents.get_mut(&content_id) {
            content.views += 1;
        }
        set.portals.insert(
            b.new_id.clone(),
            Portal {
                id: b.new_id,
                content: content_id,
                origin_x: b.origin_x,
                anchor,
                is_visible: b.is_visible,
                draw_order: b.draw_order,
                creation_seq,
                // A fresh view starts at the live region regardless of
                // where its peer is scrolled — the offset is per-view.
                view_anchor: None,
            },
        );
        Ok(Vec::new())
    }

    fn cmd_delete_portal(&mut self, id: &str) -> Result<Vec<u8>, (u16, &'static str)> {
        if !self.state.current().portals.contains_key(id) {
            return Err((ERR_UNKNOWN_PORTAL, "id not found"));
        }
        // §6.2 — the buffer (and its sub-portal subtree) comes back only
        // when this was its last view. Deleting one view of a forked
        // pair drops the window, not the shell behind it.
        if let Some(mut content) = self.state.current_mut().remove_view(id) {
            let deletes = content.drain_for_destroy();
            self.pending_image_deletes.extend(deletes);
        }
        Ok(Vec::new())
    }

    fn cmd_update_size(
        &mut self,
        id: &str,
        new_w: u32,
        new_h: u32,
    ) -> Result<Vec<u8>, (u16, &'static str)> {
        if new_w == 0 || new_h == 0 {
            return Err((ERR_SIZE_OUT_OF_RANGE, "size must be >= 1"));
        }
        if new_w > self.limits.max_portal_cells_w || new_h > self.limits.max_portal_cells_h
        {
            return Err((ERR_SIZE_OUT_OF_RANGE, "size exceeds cap"));
        }
        // Geometry belongs to the buffer, not the view: there is one
        // grid, so forked views necessarily share its dimensions and
        // `UpdateSize` through either of them resizes both.
        let portal = self
            .state
            .current_mut()
            .content_mut(id)
            .ok_or((ERR_UNKNOWN_PORTAL, "id not found"))?;
        let changed = portal.size_w != new_w || portal.size_h != new_h;
        // A vertical resize moves the portal's live screen relative to
        // its scrollback (xterm-style push/pull), so the per-portal
        // engines must re-read the line origin now rather than on the
        // next WritePortal — or inner anchored elements render shifted
        // until the inner program redraws. The pre-resize pass settles
        // any alt-screen swap or scrollback eviction still pending from
        // before the geometry change.
        portal.children.after_vt100_process(&mut portal.vt);
        portal.vge.after_vt100_process(&mut portal.vt);
        portal.vt.screen_mut().set_size(new_h as u16, new_w as u16);
        portal.children.after_vt100_process(&mut portal.vt);
        portal.vge.after_vt100_process(&mut portal.vt);
        portal.size_w = new_w;
        portal.size_h = new_h;
        // A push/pull resize moves rows across the scrollback boundary,
        // which can put a pinned view's line into the live screen.
        self.state.current_mut().settle_views(id);
        // §5.6 / §6.3 — emit ResizeNotify only on a material change so
        // idempotent UpdateSize calls don't generate spurious events.
        if changed {
            self.emit_event(EVT_RESIZE_NOTIFY, resize_notify_body(id, new_h, new_w));
        }
        Ok(Vec::new())
    }

    fn cmd_update_origin(
        &mut self,
        b: UpdateOriginBody,
    ) -> Result<Vec<u8>, (u16, &'static str)> {
        let top = self.top_of_live_screen;
        let portal = self
            .state
            .current_mut()
            .portals
            .get_mut(&b.id)
            .ok_or((ERR_UNKNOWN_PORTAL, "id not found"))?;
        let current = match portal.anchor {
            PortalAnchor::Live { .. } => AnchorMode::Live,
            PortalAnchor::Scrollback { .. } => AnchorMode::Scrollback,
        };
        // §6.4 — mode swap is not allowed; client must echo the portal's
        // current mode.
        if b.anchor_mode != current {
            return Err((ERR_BAD_PAYLOAD, "anchor_mode mismatch"));
        }
        portal.origin_x = b.new_origin_x;
        portal.anchor = match b.anchor_mode {
            AnchorMode::Live => PortalAnchor::Live {
                origin_y: b.new_origin_y,
            },
            AnchorMode::Scrollback => PortalAnchor::Scrollback {
                anchor_line: top + i64::from(b.new_origin_y),
            },
        };
        Ok(Vec::new())
    }

    fn cmd_update_visibility(
        &mut self,
        id: &str,
        is_visible: bool,
    ) -> Result<Vec<u8>, (u16, &'static str)> {
        let portal = self
            .state
            .current_mut()
            .portals
            .get_mut(id)
            .ok_or((ERR_UNKNOWN_PORTAL, "id not found"))?;
        portal.is_visible = is_visible;
        Ok(Vec::new())
    }

    fn cmd_update_draw_order(
        &mut self,
        id: &str,
        draw_order: i32,
    ) -> Result<Vec<u8>, (u16, &'static str)> {
        let portal = self
            .state
            .current_mut()
            .portals
            .get_mut(id)
            .ok_or((ERR_UNKNOWN_PORTAL, "id not found"))?;
        portal.draw_order = draw_order;
        Ok(Vec::new())
    }

    fn cmd_clear_all(&mut self) -> Result<Vec<u8>, (u16, &'static str)> {
        self.state.current_mut().portals.clear();
        for mut content in self.state.current_mut().drain_contents() {
            self.pending_image_deletes
                .extend(content.drain_for_destroy());
        }
        Ok(Vec::new())
    }

    /// §8.10 activity heuristic, second half. `committed_line` is the
    /// cheap rule — the portal scrolled or the cursor ended lower than
    /// it started — and short-circuits everything below.
    ///
    /// When it doesn't fire, the write was an in-place repaint, and the
    /// question becomes *how much* of the screen it rewrote. A spinner,
    /// a clock, a progress bar or a keystroke echoed into a TUI's input
    /// box touches a row or two; a repaint that carries new content
    /// (a finished response scrolling a full-screen TUI's transcript, a
    /// prompt replacing the input box) rewrites most of the region.
    /// Frameworks that redraw with cursor-up / rewrite / cursor-down —
    /// Ink and friends, which is what most modern CLI agents are built
    /// on — produce *only* this shape once their frame stops growing,
    /// so without the damage rule such a pane never reports activity at
    /// all.
    ///
    /// Suppressed on the alt screen for the same reason the event is
    /// (§8.10: full-screen TUIs run there and repaint constantly).
    fn portal_activity(
        portal: &mut PortalContent,
        committed_line: bool,
        min_interval: std::time::Duration,
    ) -> bool {
        /// Rows an in-place update may rewrite without counting as new
        /// output. Two, not one: a status line paired with a counter or
        /// hint line below it is still one logical widget ticking.
        const MAX_IN_PLACE_ROWS: usize = 2;

        if committed_line || portal.vt.screen().alternate_screen() {
            portal.damage_baseline = None;
            return committed_line;
        }
        // Rate-limit the rescan (§8.10 permits dropping the
        // fingerprint at will). Deliberately *not* reset on the cheap
        // path above: this stamps when the expensive scan last ran, so
        // a portal alternating scrolling and in-place writes is capped
        // just the same. Skipping leaves `damage_baseline` untouched,
        // so the next scan diffs against the last one it took and the
        // changes made in between still count — a skipped round defers
        // detection, it does not lose it.
        if !min_interval.is_zero() {
            let at = std::time::Instant::now();
            if portal
                .last_damage_eval
                .is_some_and(|last| at.duration_since(last) < min_interval)
            {
                return false;
            }
            portal.last_damage_eval = Some(at);
        }
        let fresh = RowDamage::from_screen(portal.vt.screen());
        let changed = portal
            .damage_baseline
            .as_ref()
            .and_then(|prev| fresh.changed_rows(prev));
        portal.damage_baseline = Some(fresh);
        changed.is_some_and(|n| n > MAX_IN_PLACE_ROWS)
    }

    fn cmd_write_portal(
        &mut self,
        b: WritePortalBody,
        hit: Option<&dyn crate::vge::state::HitTester>,
    ) -> Result<Vec<u8>, (u16, &'static str)> {
        // Atomicity (§7.1): validate before consuming any bytes. The
        // failure paths must leave the inner vt100 untouched.
        if (b.data.len() as u64) > u64::from(self.limits.max_write_bytes) {
            return Err((ERR_WRITE_TOO_LARGE, "data exceeds max_write_bytes"));
        }
        if !self.state.current().portals.contains_key(&b.id) {
            return Err((ERR_UNKNOWN_PORTAL, "id not found"));
        }

        // ---- pipeline ------------------------------------------------
        // We collect everything into locals inside a borrow scope, then
        // emit events on `self` after the borrow ends — `emit_event`
        // takes `&mut self` and would otherwise alias.
        // Read before the borrow scope below takes `self.state` mutably.
        let damage_min_interval = self.damage_min_interval;
        let portal_auto_reply = self.portal_auto_reply;
        // One more level of portal nesting for anything inside this
        // write: an inner `QueryHit` resolves against the pick index
        // entry drawn under this portal's id (VGE §15).
        let scoped = hit.map(|h| crate::vge::state::ScopedHitTester::new(h, &b.id));
        let inner_hit =
            scoped.as_ref().map(|s| s as &dyn crate::vge::state::HitTester);
        let (raw_events, old_cache, new_cache, reverse_bytes, activity, own_status) = {
            // The whole write path acts on the buffer: bytes, engines,
            // damage and cursor queries all belong to the content, so a
            // write through either view of a forked pair lands once, in
            // the one grid both of them show.
            let portal = self
                .state
                .current_mut()
                .content_mut(&b.id)
                .expect("contains_key checked above");

            // 1..3. The whole pipeline for this portal — VSS first and
            //    segmenting, then PRT → VFT → SES → VGE+vt100 once per
            //    run of bytes between snapshots. Identical to the host
            //    walk; see `crate::pipeline`.
            //
            //    §5.7 / §5.8 / §5.4 — RIS / DECSTR / 2J / 3J and the
            //    alt-screen swaps observed inside this portal's byte
            //    stream are scoped to this portal: the PRT stage
            //    already applied them to `portal.children`'s
            //    sub-portal table, in stream order with the sub-portal
            //    commands around them. The bytes themselves still flow
            //    to portal.vt, which resets / erases / swaps its own
            //    grid on the same sequences.
            //
            //    The `PortalCallbacks` instance accumulates Bell /
            //    Title / Icon / Clipboard / OSC events throughout. The
            //    scroll counter and cursor row are sampled around the
            //    *whole* walk — not per text segment — to derive the
            //    activity signal (EVT_PORTAL_ACTIVITY): the portal
            //    committed a new line iff it scrolled, or the cursor
            //    advanced to a lower row (output filling a screen that
            //    is not yet full). Writes that did neither go on to the
            //    damage rule in `portal_activity`, which separates an
            //    in-place update from an in-place *repaint*.
            let scroll_before = portal.vt.screen().scroll_committed();
            let (cursor_row_before, _) = portal.vt.screen().cursor_position();
            // SES leads, outside the walk: a multiplexer client running
            // in this portal talks to the per-portal engine, which
            // reports "not in a session", and nothing downstream cares
            // where in the stream its envelopes sat. See
            // `crate::pipeline`.
            let ses_passthrough = portal.ses.process_pty_chunk(&b.data);
            let walk = crate::pipeline::drive_chunk(
                &ses_passthrough,
                crate::pipeline::Engines {
                    vss: &mut portal.vss,
                    prt: &mut portal.children,
                    vft: &mut portal.vft,
                    vge: &mut portal.vge,
                    parser: &mut portal.vt,
                },
                &mut portal.pre_attach_backup,
                inner_hit,
            );
            for ev in &walk.terminal_events {
                match ev {
                    TerminalEvent::CursorPositionQuery => {
                        portal.pending_cursor_queries =
                            portal.pending_cursor_queries.saturating_add(1);
                    }
                    TerminalEvent::ExtendedCursorPositionQuery => {
                        portal.pending_extended_cursor_queries =
                            portal.pending_extended_cursor_queries.saturating_add(1);
                    }
                    _ => {}
                }
            }
            let (cursor_row_after, _) = portal.vt.screen().cursor_position();
            // A restore replaced the grid part-way through, so the
            // sampling above straddles two different screens and says
            // nothing. Replacing the whole view is activity by any
            // reading of the word.
            let committed_line = walk.restores > 0
                || portal.vt.screen().scroll_committed() != scroll_before
                || cursor_row_after > cursor_row_before;
            let activity =
                Self::portal_activity(portal, committed_line, damage_min_interval);
            let raw_events = std::mem::take(&mut portal.vt.callbacks_mut().events);

            // 4. Re-read the children engine's line origin from the
            //    parent portal's vt100 (sub-portal anchoring is
            //    relative to that vt100), and run any pending alt-
            //    screen / scrollback eviction logic. The per-portal VGE
            //    engine's own `after_vt100_process` already ran inside
            //    `drive_terminal_stage`.
            portal.children.after_vt100_process(&mut portal.vt);
            portal.children.flush_pending_events();
            let own_status = std::mem::take(&mut portal.children.own_status);

            // 5. Snapshot polled state and detect deltas.
            let old_cache = portal.state_cache;
            let new_cache = PolledStateCache::from_screen(portal.vt.screen());
            portal.state_cache = new_cache;

            // 6. Reverse-channel byte stream for this portal:
            //    a. Sub-engine outbound (responses + events from
            //       sub-portal commands embedded in the inbound bytes,
            //       plus any portal-eviction events the children
            //       engine just queued).
            //    b. Per-portal VGE outbound (responses to ESC_VGE
            //       commands the inner program issued — its own probe,
            //       upload-image acks, etc.).
            //    c. DSR cursor-position auto-replies (PRT is the sole
            //       responder; the per-portal VGE has its DSR auto-
            //       reply turned off so this isn't doubled). Skipped
            //       entirely — the queries still consumed, so they
            //       can't pile up and all answer at once later — when
            //       this engine doesn't answer its inner programs
            //       (`portal_auto_reply`).
            //    All surface to the parent client as a single RawReply.
            let mut reverse = portal.children.take_responses();
            reverse.extend_from_slice(&portal.vge.take_responses());
            reverse.extend_from_slice(&portal.vft.take_responses());
            reverse.extend_from_slice(&portal.vss.take_responses());
            reverse.extend_from_slice(&portal.ses.take_responses());
            if portal.pending_cursor_queries > 0
                || portal.pending_extended_cursor_queries > 0
            {
                if portal_auto_reply {
                    let (row, col) = portal.vt.screen().cursor_position();
                    let (row, col) = (u32::from(row) + 1, u32::from(col) + 1);
                    let plain = format!("\x1b[{row};{col}R");
                    // DECXCPR's answer echoes the private `?` back.
                    let private = format!("\x1b[?{row};{col}R");
                    for _ in 0..portal.pending_cursor_queries {
                        reverse.extend_from_slice(plain.as_bytes());
                    }
                    for _ in 0..portal.pending_extended_cursor_queries {
                        reverse.extend_from_slice(private.as_bytes());
                    }
                }
                portal.pending_cursor_queries = 0;
                portal.pending_extended_cursor_queries = 0;
            }

            (raw_events, old_cache, new_cache, reverse, activity, own_status)
        };
        // §9.3 — output leaves a pinned view where it is; RIS, 3J and
        // eviction are what can take its line away.
        self.state.current_mut().settle_views(&b.id);

        // ---- emit events ---------------------------------------------
        if !reverse_bytes.is_empty() {
            self.emit_event(EVT_RAW_REPLY, raw_reply_body(&b.id, &reverse_bytes));
        }
        for op in own_status {
            self.emit_event(EVT_STATUS_CHANGE, status_change_body(&b.id, &op));
        }
        for ev in raw_events {
            self.translate_callback_event(&b.id, ev);
        }
        if old_cache.on_alt != new_cache.on_alt {
            self.emit_event(
                EVT_BUFFER_MODE_CHANGE,
                buffer_mode_change_body(&b.id, new_cache.on_alt),
            );
        }
        if old_cache.cursor_visible != new_cache.cursor_visible {
            self.emit_event(
                EVT_CURSOR_VISIBILITY_CHANGE,
                cursor_visibility_change_body(&b.id, new_cache.cursor_visible),
            );
        }
        if old_cache.mouse_protocol != new_cache.mouse_protocol
            || old_cache.mouse_encoding != new_cache.mouse_encoding
            || old_cache.focus_events != new_cache.focus_events
        {
            self.emit_event(
                EVT_MOUSE_MODE_CHANGE,
                mouse_mode_change_body(
                    &b.id,
                    new_cache.mouse_protocol,
                    new_cache.mouse_encoding,
                    new_cache.focus_events,
                ),
            );
        }

        // Activity (§8). The portal committed new line(s) on its main
        // screen — meaningful output, as opposed to an in-place
        // redraw. Suppressed on the alt-screen (full-screen TUIs) and
        // for the focused portal (the client is already looking at
        // it; this also cuts event chatter for the pane most output
        // lands in). Edge-triggered: one event per write.
        if activity
            && !new_cache.on_alt
            && self.limits.features & FEAT_EMIT_ACTIVITY_EVENTS != 0
            && self.state.focus != FocusKind::Portal(b.id.clone())
        {
            self.emit_event(EVT_PORTAL_ACTIVITY, portal_activity_body(&b.id));
        }

        Ok(Vec::new())
    }

    /// Translate one `RawCallbackEvent` into the matching PRT event.
    /// Base64 is decoded for OSC 52 set form per §8.4; OSC 7 is
    /// recognised by leading-parameter match.
    fn translate_callback_event(&mut self, id: &str, ev: RawCallbackEvent) {
        match ev {
            RawCallbackEvent::Bell => {
                self.emit_event(EVT_BELL, bell_body(id));
            }
            RawCallbackEvent::Title(t) => {
                let title = String::from_utf8_lossy(&t).into_owned();
                self.emit_event(EVT_TITLE_CHANGE, title_change_body(id, &title));
            }
            RawCallbackEvent::IconName(n) => {
                let name = String::from_utf8_lossy(&n).into_owned();
                self.emit_event(EVT_ICON_NAME_CHANGE, icon_name_change_body(id, &name));
            }
            RawCallbackEvent::ClipboardSet { selection, data } => {
                // §8.4 — selection is a single ASCII byte. xterm allows
                // multi-char selectors (e.g. "cp"); take the first.
                let sel = selection.first().copied().unwrap_or(b'c');
                let decoded = b64_decode(&data).unwrap_or_default();
                // Surface the text to the host (App) so it can update
                // the system clipboard. We still emit the PRT event
                // unchanged — clients (e.g. nested vmux) may also care.
                if let Ok(text) = std::str::from_utf8(&decoded) {
                    self.pending_clipboard_writes.push(text.to_owned());
                }
                self.emit_event(
                    EVT_CLIPBOARD_OP,
                    clipboard_op_body(id, sel, CLIPBOARD_SET, &decoded),
                );
            }
            RawCallbackEvent::ClipboardQuery { selection } => {
                let sel = selection.first().copied().unwrap_or(b'c');
                self.emit_event(
                    EVT_CLIPBOARD_OP,
                    clipboard_op_body(id, sel, CLIPBOARD_QUERY, b""),
                );
            }
            RawCallbackEvent::Osc(params) => {
                // OSC 7 ; <uri>  →  WorkingDirChange.
                if params.len() == 2 && params[0] == b"7" {
                    let uri = String::from_utf8_lossy(&params[1]).into_owned();
                    self.emit_event(
                        EVT_WORKING_DIR_CHANGE,
                        working_dir_change_body(id, &uri),
                    );
                }
                // OSC 9 ; 4  →  StatusChange on `osc.progress` (§8.14).
                else if let Some(op) = osc_progress(&params) {
                    self.emit_event(EVT_STATUS_CHANGE, status_change_body(id, &op));
                }
                // Other unhandled OSC sequences: silently drop. Future
                // events (e.g. OSC 8 hyperlinks) plug in here.
            }
        }
    }

    fn cmd_set_focus(
        &mut self,
        target: FocusTarget,
    ) -> Result<Vec<u8>, (u16, &'static str)> {
        if let FocusTarget::Portal(id) = &target
            && !self.state.current().portals.contains_key(id)
        {
            return Err((ERR_UNKNOWN_PORTAL, "id not found"));
        }
        self.state.focus = match target {
            FocusTarget::Host => FocusKind::Host,
            FocusTarget::Portal(id) => FocusKind::Portal(id),
        };
        Ok(Vec::new())
    }

    fn cmd_set_cursor_style(
        &mut self,
        unfocused: CursorStyle,
    ) -> Result<Vec<u8>, (u16, &'static str)> {
        self.state.cursor_style = unfocused;
        Ok(Vec::new())
    }

    /// §9.3 — move a view through its buffer's scrollback. `to` is
    /// resolved against the buffer as it stands now, and the result is
    /// stored as the line at the top of the view (see
    /// [`Portal::view_anchor`]), so the view stays on that text as
    /// output arrives rather than sliding toward live.
    ///
    /// The Ok body echoes:
    /// ```text
    /// u32 applied_lines    ; distance from live now in effect
    /// u32 history_depth    ; rows currently held in the portal's
    ///                      ; scrollback ring (sized by inner program
    ///                      ; output history, not the configured cap)
    /// ```
    /// so a client showing a scrollbar can size the thumb without an
    /// extra round-trip.
    fn cmd_set_portal_scrollback(
        &mut self,
        id: &str,
        to: ScrollTarget,
    ) -> Result<Vec<u8>, (u16, &'static str)> {
        let (view, content) = self
            .state
            .current_mut()
            .split_mut(id)
            .ok_or((ERR_UNKNOWN_PORTAL, "id not found"))?;
        // Only the view moves. The buffer's own grid stays live and the
        // render path reads it through `cell_at(view_offset, ..)` —
        // which is what lets two forked views sit at different positions
        // over one shell.
        let top = content.children.top_of_live_screen();
        let fill = content.vt.screen().scrollback_fill() as i64;
        // The top line of a view `rows_back` rows into history, clamped
        // to what the ring holds; `None` once that is the live region
        // itself. Anchoring *at* the live top instead would pin a view
        // the client believes is live, and the next line of output
        // would scroll it back.
        let at = |rows_back: i64| {
            let rows = rows_back.min(fill);
            (rows > 0).then(|| top - rows)
        };
        view.view_anchor = match to {
            ScrollTarget::Live => None,
            ScrollTarget::Delta(n) => at(view.view_offset(content) as i64 + i64::from(n)),
            ScrollTarget::Line(line) => at(top.saturating_sub(line)),
        };
        let applied = view.view_offset(content) as u32;
        let history_depth = fill as u32;

        let mut body = Vec::with_capacity(8);
        body.extend_from_slice(&applied.to_le_bytes());
        body.extend_from_slice(&history_depth.to_le_bytes());
        Ok(body)
    }
}

impl Default for PrtEngine {
    fn default() -> Self {
        Self::new()
    }
}

/// `OSC 9 ; 4 ; <state> [; <percent>]` — ConEmu's progress report —
/// as the status op §8.14 maps it to. `None` for any other `OSC 9`
/// (iTerm2's notification form) and for a state the table lacks.
fn osc_progress(params: &[Vec<u8>]) -> Option<StatusOp> {
    let [nine, four, rest @ ..] = params else {
        return None;
    };
    if nine != b"9" || four != b"4" {
        return None;
    }
    let state = rest.first().map_or(&b""[..], |v| v.as_slice());
    let percent = rest
        .get(1)
        .and_then(|p| std::str::from_utf8(p).ok()?.parse::<u32>().ok())
        .map_or(0, |p| p.min(100) as u8);
    let key = STATUS_KEY_OSC_PROGRESS.to_owned();
    let set = |level, progress| StatusOp::Set {
        key: key.clone(),
        level,
        progress: Some(progress),
        text: String::new(),
    };
    Some(match state {
        b"0" => StatusOp::Remove { key, prefix: false },
        b"1" => set(StatusLevel::Info, StatusProgress::Percent(percent)),
        b"2" => set(StatusLevel::Error, StatusProgress::Percent(percent)),
        b"3" => set(StatusLevel::Info, StatusProgress::Indeterminate),
        b"4" => set(StatusLevel::Warn, StatusProgress::Percent(percent)),
        _ => return None,
    })
}

/// Standard base64 decoder for OSC 52 set form (§8.4).
///
/// Tolerates `=` padding and whitespace; rejects on any other
/// non-alphabet byte. Returns `None` for malformed input — the engine
/// then emits a ClipboardOp with an empty `data` field rather than
/// fabricating bytes.
fn b64_decode(input: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    for &b in input {
        let v: u32 = match b {
            b'A'..=b'Z' => u32::from(b - b'A'),
            b'a'..=b'z' => u32::from(b - b'a') + 26,
            b'0'..=b'9' => u32::from(b - b'0') + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            b'\r' | b'\n' | b' ' | b'\t' => continue,
            _ => return None,
        };
        buf = (buf << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xFF) as u8);
        }
    }
    Some(out)
}

// ---- tests ------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use prt_protocol::apc::ApcStream;
    use prt_protocol::codec::Reader;
    use prt_protocol::encode;
    use prt_protocol::envelope::wrap_c2t_envelope;

    /// Shape of a parsed response frame: (frame_type, request_id, body).
    struct ParsedFrame {
        frame_type: u8,
        request_id: u32,
        body: Vec<u8>,
    }

    /// Build a c2t envelope carrying one command frame, feed it to the
    /// engine, and parse out the (single) response frame from the t2c
    /// envelope the engine emits.
    fn dispatch_one(
        engine: &mut PrtEngine,
        frame_type: u8,
        request_id: u32,
        body: &[u8],
    ) -> ParsedFrame {
        let mut frames = Vec::new();
        append_frame(&mut frames, frame_type, request_id, body);
        let env = wrap_c2t_envelope(&frames);
        let _passthrough = engine.process_pty_chunk(&env);
        let resp_bytes = engine.take_responses();
        decode_single_response(&resp_bytes)
    }

    fn decode_single_response(resp_bytes: &[u8]) -> ParsedFrame {
        // Use a T2C-marker stream to recover the response payload.
        let mut s = ApcStream::with_marker(*MARKER_T2C);
        let out = s.feed(resp_bytes);
        assert!(out.passthrough.is_empty(), "spurious passthrough bytes");
        assert_eq!(out.payloads().count(), 1, "expected exactly one envelope");
        let payload = out.payloads().next().unwrap();

        let mut r = Reader::new(payload);
        let version = r.u8().unwrap();
        assert_eq!(version, PROTOCOL_VERSION);
        let _payload_len = r.u32().unwrap();
        let frame_type = r.u8().unwrap();
        let request_id = r.u32().unwrap();
        let body_len = r.u32().unwrap();
        let body = r.take(body_len as usize).unwrap().to_vec();
        ParsedFrame {
            frame_type,
            request_id,
            body,
        }
    }

    fn err_code(body: &[u8]) -> u16 {
        let mut r = Reader::new(body);
        r.u16().unwrap()
    }

    fn make_create_body(id: &str, w: u32, h: u32) -> Vec<u8> {
        encode::create_portal_body(&CreatePortalBody {
            id: id.to_string(),
            size_w: w,
            size_h: h,
            origin_x: 0,
            origin_y: 0,
            anchor_mode: AnchorMode::Live,
            is_visible: true,
            draw_order: 0,
            flags: 0,
            scrollback_lines: 0,
        })
    }

    #[test]
    fn probe_returns_caps_with_request_id_echoed() {
        let mut engine = PrtEngine::new();
        let parsed = dispatch_one(&mut engine, CMD_PROBE, 0xCAFE_BABE, &[]);
        assert_eq!(parsed.frame_type, RSP_PROBE);
        assert_eq!(parsed.request_id, 0xCAFE_BABE);
        let mut r = Reader::new(&parsed.body);
        assert_eq!(r.u16().unwrap(), 0); // protocol_version
        assert_eq!(r.u32().unwrap(), 64); // max_portals
        assert_eq!(r.u32().unwrap(), 1024); // max_portal_cells_w
        assert_eq!(r.u32().unwrap(), 512); // max_portal_cells_h
        assert_eq!(r.u32().unwrap(), 100_000); // max_scrollback_lines
        assert_eq!(r.u32().unwrap(), 1 << 20); // max_write_bytes
        // features: alt-screen + bell + title + icon + cwd + clipboard + mouse-mode
        let features = r.u8().unwrap();
        assert!(features & FEAT_ALT_SCREEN_IN_PORTAL != 0);
        assert!(features & FEAT_EMIT_BELL_EVENTS != 0);
        assert!(features & FEAT_EMIT_TITLE_EVENTS != 0);
        assert!(features & FEAT_EMIT_ICON_EVENTS != 0);
        assert!(features & FEAT_EMIT_CWD_EVENTS != 0);
        assert!(features & FEAT_EMIT_CLIPBOARD_EVENTS != 0);
        assert!(features & FEAT_EMIT_MOUSE_MODE_EVENTS != 0);
        assert_eq!(r.u8().unwrap(), 8); // max_nesting_depth
        // §10 trailing byte advertises FEAT_VGE_IN_PORTAL; no palette
        // seeded by default, so the host-themed-styles bit is clear.
        let vge_features = r.u8().unwrap();
        assert!(vge_features & FEAT_VGE_IN_PORTAL != 0);
        assert!(vge_features & FEAT_VGE_HOST_THEMED_STYLES == 0);
        assert!(r.at_end());
    }

    /// Accent slots with white text over each.
    fn slots(fills: &[crate::vge::Color]) -> Vec<crate::vge::HostSwatch> {
        fills
            .iter()
            .map(|&fill| crate::vge::HostSwatch {
                name: String::new(),
                fill,
                text: crate::vge::Color { r: 1.0, g: 1.0, b: 1.0, a: 1.0 },
            })
            .collect()
    }

    fn rgb_palette() -> crate::vge::HostThemePalette {
        let c = |r, g, b| crate::vge::Color { r, g, b, a: 1.0 };
        crate::vge::HostThemePalette {
            accents: slots(&[c(1.0, 0.0, 0.0), c(0.0, 1.0, 0.0), c(0.0, 0.0, 1.0)]),
            swatches: Vec::new(),
            colors: None,
            style: String::new(),
            style_options: Vec::new(),
        }
    }

    fn portal_accent_rgb(vge: &crate::vge::VgeEngine) -> (f32, f32, f32) {
        match vge.state.shared.styles.get("host.accent").expect("host.accent seeded") {
            crate::vge::ConcreteStyle::Flat(c) => (c.r, c.g, c.b),
            _ => panic!("host.accent not flat"),
        }
    }

    /// The trailing `vge_features` byte and (if the themed bit is set)
    /// the accent RGBA from a ProbeResponse body.
    fn probe_vge_features_and_accent(body: &[u8]) -> (u8, Option<[u8; 4]>) {
        let pb = prt_protocol::envelope::ProbeBody::decode(body).unwrap();
        (pb.vge_features.unwrap(), pb.theme.map(|t| t.accent))
    }

    fn probe_theme(body: &[u8]) -> prt_protocol::envelope::HostTheme {
        prt_protocol::envelope::ProbeBody::decode(body).unwrap().theme.unwrap()
    }

    #[test]
    fn probe_advertises_host_themed_styles_when_seeded() {
        let mut engine = PrtEngine::new();
        engine.set_host_palette(rgb_palette());
        let parsed = dispatch_one(&mut engine, CMD_PROBE, 1, &[]);
        let (vge_features, accent) = probe_vge_features_and_accent(&parsed.body);
        assert!(vge_features & FEAT_VGE_HOST_THEMED_STYLES != 0);
        // Top-level engine = depth 0 → accent slot 0 (red).
        assert_eq!(accent, Some([255, 0, 0, 255]));
    }

    /// End of the wire path: a seeded palette reaches the probe body,
    /// and `ProbeBody::decode` — the same code every client's decoder
    /// mirrors — reads back the eight colours the host published, at
    /// every depth. A host with accents only ends the body after the
    /// accent, and that must still decode.
    #[test]
    fn probe_carries_the_theme_colours_to_every_depth() {
        let c = |r, g, b| crate::vge::Color { r, g, b, a: 1.0 };
        let colors = crate::vge::HostThemeColors {
            bg: c(0.0, 0.0, 0.0),
            fg: c(1.0, 1.0, 1.0),
            surface: c(0.2, 0.2, 0.2),
            surface_inset: c(0.1, 0.1, 0.1),
            text: c(0.9, 0.9, 0.9),
            text_dim: c(0.5, 0.5, 0.5),
            text_on_accent: c(1.0, 1.0, 1.0),
            warn: c(1.0, 0.0, 0.0),
        };
        let mut engine = PrtEngine::new();
        engine.set_host_palette(crate::vge::HostThemePalette {
            colors: Some(colors),
            ..rgb_palette()
        });
        let parsed = dispatch_one(&mut engine, CMD_PROBE, 1, &[]);
        let theme = probe_theme(&parsed.body);
        assert_eq!(theme.accent, [255, 0, 0, 255]);
        assert_eq!(theme.colors, Some(colors.to_rgba8()));

        // Inside a portal the accent rotates with depth, and so does
        // the accent list, which starts at the reader's own slot; the
        // theme colours describe the terminal and do not.
        dispatch_one(&mut engine, CMD_CREATE_PORTAL, 1, &make_create_body("p", 80, 24));
        let child = &mut engine.state.current_mut().content_mut("p").unwrap().children;
        let parsed = dispatch_one(child, CMD_PROBE, 1, &[]);
        let theme = probe_theme(&parsed.body);
        assert_eq!(theme.accent, [0, 255, 0, 255]);
        assert_eq!(theme.colors, Some(colors.to_rgba8()));
        let fills: Vec<[u8; 4]> = theme.accents.iter().map(|a| a.fill).collect();
        assert_eq!(fills, [[0, 255, 0, 255], [0, 0, 255, 255], [255, 0, 0, 255]]);

        // Accents alone: the body simply stops after the accent.
        let mut engine = PrtEngine::new();
        engine.set_host_palette(rgb_palette());
        let parsed = dispatch_one(&mut engine, CMD_PROBE, 1, &[]);
        let theme = probe_theme(&parsed.body);
        assert_eq!(theme.accent, [255, 0, 0, 255]);
        assert_eq!(theme.colors, None);
    }

    /// A palette set after portals exist must reach them — this is
    /// what a `vsd` reattach with a different theme does, and a portal
    /// left on its creation-time seed would resolve `host.accent` to
    /// whichever renderer attached first.
    #[test]
    fn a_later_palette_reaches_existing_portals() {
        let mut engine = PrtEngine::new();
        dispatch_one(&mut engine, CMD_CREATE_PORTAL, 1, &make_create_body("p", 80, 24));
        // Created before any palette: nothing themed yet.
        assert!(
            !engine
                .state
                .current()
                .content("p")
                .unwrap()
                .vge
                .state
                .shared
                .styles
                .contains_key("host.accent")
        );

        engine.set_host_palette(rgb_palette());
        // Depth-1 portal → slot 1 (green), as if it had been created
        // after the palette arrived.
        assert_eq!(
            portal_accent_rgb(&engine.state.current().content("p").unwrap().vge),
            (0.0, 1.0, 0.0),
        );

        // And a second palette replaces the first rather than being
        // ignored.
        let c = |r, g, b| crate::vge::Color { r, g, b, a: 1.0 };
        engine.set_host_palette(crate::vge::HostThemePalette {
            accents: slots(&[c(0.0, 0.0, 1.0), c(1.0, 1.0, 0.0)]),
            swatches: Vec::new(),
            colors: None,
            style: String::new(),
            style_options: Vec::new(),
        });
        assert_eq!(
            portal_accent_rgb(&engine.state.current().content("p").unwrap().vge),
            (1.0, 1.0, 0.0),
        );
    }

    /// …and the client is told, so it can recompute the shades it
    /// derived itself — the ones already baked into elements the host
    /// holds, which no re-seed can reach.
    #[test]
    fn a_palette_change_announces_itself() {
        let c = |r, g, b| crate::vge::Color { r, g, b, a: 1.0 };
        let colors = crate::vge::HostThemeColors {
            bg: c(0.0, 0.0, 0.0),
            fg: c(1.0, 1.0, 1.0),
            surface: c(0.2, 0.2, 0.2),
            surface_inset: c(0.1, 0.1, 0.1),
            text: c(0.9, 0.9, 0.9),
            text_dim: c(0.5, 0.5, 0.5),
            text_on_accent: c(1.0, 1.0, 1.0),
            warn: c(1.0, 0.0, 0.0),
        };
        let mut engine = PrtEngine::new();
        dispatch_one(&mut engine, CMD_CREATE_PORTAL, 1, &make_create_body("p", 80, 24));
        engine.set_host_palette(crate::vge::HostThemePalette {
            colors: Some(colors),
            ..rgb_palette()
        });
        let frames = decode_all_response_frames(&engine.host_theme_change());
        assert_eq!(event_count(&frames, EVT_HOST_THEME_CHANGED), 1);

        let ev = first_event(&frames, EVT_HOST_THEME_CHANGED).unwrap();
        let (id, theme) =
            prt_protocol::envelope::parse_host_theme_changed(&ev.body).unwrap();
        // The host itself, not a portal — the one §8 event that names
        // none.
        assert_eq!(id, "");
        // Depth 0 → accent slot 0 (red), the same value the probe
        // would report to this client.
        assert_eq!(theme.accent, [255, 0, 0, 255]);
        assert_eq!(theme.colors, Some(colors.to_rgba8()));

        // The probe advertises that the event exists.
        let parsed = dispatch_one(&mut engine, CMD_PROBE, 1, &[]);
        let (vge_features, _) = probe_vge_features_and_accent(&parsed.body);
        assert!(vge_features & FEAT_VGE_HOST_THEME_EVENTS != 0);
    }

    /// `veter -e bash`: the palette is seeded at startup, before the
    /// shell has written a byte, and the shell must not be sent the
    /// event — it would read it as typed input. A client that probes
    /// afterwards still gets the palette, off the probe response.
    #[test]
    fn a_palette_is_not_announced_to_a_program_that_never_spoke_prt() {
        let mut engine = PrtEngine::new();
        engine.set_host_palette(rgb_palette());
        assert!(engine.host_theme_change().is_empty(), "a plain shell was sent a PRT event");

        let parsed = dispatch_one(&mut engine, CMD_PROBE, 1, &[]);
        let (_, accent) = probe_vge_features_and_accent(&parsed.body);
        assert_eq!(accent, Some([255, 0, 0, 255]));
    }

    #[test]
    fn theme_events_reach_nested_portal_managers_but_not_one_shot_clients() {
        let mut engine = PrtEngine::new();
        dispatch_one(
            &mut engine, CMD_CREATE_PORTAL, 1, &make_create_body("status", 80, 24),
        );
        dispatch_one(&mut engine, CMD_CREATE_PORTAL, 2, &make_create_body("mux", 80, 24));
        let status = prt_protocol::encode::build_envelope(&[(
            Command::SetStatus(StatusOp::Remove {
                key: "test".into(),
                prefix: false,
            }),
            REQ_ID_NO_RESPONSE,
        )]);
        let status_pane = engine.state.current_mut().content_mut("status").unwrap();
        let one_shot = &mut status_pane.children;
        let _ = one_shot.process_pty_chunk_full(&status);
        dispatch_one(one_shot, CMD_PROBE, 1, &[]);

        let mux_pane = engine.state.current_mut().content_mut("mux").unwrap();
        let nested = &mut mux_pane.children;
        dispatch_one(nested, CMD_CREATE_PORTAL, 1, &make_create_body("leaf", 80, 24));
        engine.set_host_palette(rgb_palette());
        let frames = decode_all_response_frames(&engine.host_theme_change());
        assert_eq!(event_count(&frames, EVT_HOST_THEME_CHANGED), 1);
        assert_eq!(event_count(&frames, EVT_RAW_REPLY), 1);
        let raw = first_event(&frames, EVT_RAW_REPLY).unwrap();
        let mut body = Reader::new(&raw.body);
        assert_eq!(body.string().unwrap(), "mux");
        let nested_frames = decode_all_response_frames(body.bytes().unwrap());
        assert_eq!(event_count(&nested_frames, EVT_HOST_THEME_CHANGED), 1);
    }

    #[test]
    fn theme_events_reach_clients_suspended_on_the_other_screen() {
        let mut engine = PrtEngine::new();
        dispatch_one(&mut engine, CMD_CREATE_PORTAL, 1, &make_create_body("mux", 80, 24));
        let mux_pane = engine.state.current_mut().content_mut("mux").unwrap();
        dispatch_one(
            &mut mux_pane.children,
            CMD_CREATE_PORTAL,
            1,
            &make_create_body("leaf", 80, 24),
        );
        engine.state.enter_alt_screen();
        engine.set_host_palette(rgb_palette());

        let frames = decode_all_response_frames(&engine.host_theme_change());
        assert_eq!(event_count(&frames, EVT_HOST_THEME_CHANGED), 1);
        assert_eq!(event_count(&frames, EVT_RAW_REPLY), 1);
        let raw = first_event(&frames, EVT_RAW_REPLY).unwrap();
        let mut body = Reader::new(&raw.body);
        assert_eq!(body.string().unwrap(), "mux");
        let nested_frames = decode_all_response_frames(body.bytes().unwrap());
        assert_eq!(event_count(&nested_frames, EVT_HOST_THEME_CHANGED), 1);
    }

    #[test]
    fn probe_reports_depth_keyed_accent_in_nested_engine() {
        let mut engine = PrtEngine::new();
        engine.set_host_palette(rgb_palette());
        dispatch_one(&mut engine, CMD_CREATE_PORTAL, 1, &make_create_body("p", 80, 24));
        // The depth-1 child engine answers a nested client's probe with
        // slot 1 (green) — matching its portal VGE's `host.accent`.
        let child = &mut engine.state.current_mut().content_mut("p").unwrap().children;
        let parsed = dispatch_one(child, CMD_PROBE, 1, &[]);
        let (_, accent) = probe_vge_features_and_accent(&parsed.body);
        assert_eq!(accent, Some([0, 255, 0, 255]));
    }

    /// Text over the accent follows the accent down the tree: the probe
    /// at depth 1 reports slot 2's, and so does the portal's own
    /// `host.text.on_accent` — the colour a client reads and the one it
    /// references by `StyleRef` are the same pick.
    #[test]
    fn text_on_accent_follows_the_accent_by_depth() {
        let c = |r, g, b| crate::vge::Color { r, g, b, a: 1.0 };
        let colors = crate::vge::HostThemeColors {
            bg: c(0.0, 0.0, 0.0),
            fg: c(1.0, 1.0, 1.0),
            surface: c(0.2, 0.2, 0.2),
            surface_inset: c(0.1, 0.1, 0.1),
            text: c(0.9, 0.9, 0.9),
            text_dim: c(0.5, 0.5, 0.5),
            text_on_accent: c(1.0, 1.0, 1.0),
            warn: c(1.0, 0.0, 0.0),
        };
        let light = c(1.0, 1.0, 1.0);
        let dark = c(0.0, 0.0, 0.0);
        let mut palette = rgb_palette();
        palette.accents[1].text = dark;
        let mut engine = PrtEngine::new();
        engine.set_host_palette(crate::vge::HostThemePalette {
            colors: Some(colors),
            ..palette
        });
        dispatch_one(&mut engine, CMD_CREATE_PORTAL, 1, &make_create_body("p", 80, 24));

        let on_accent = |body: &[u8]| probe_theme(body).colors.unwrap()[6];
        let parsed = dispatch_one(&mut engine, CMD_PROBE, 1, &[]);
        assert_eq!(on_accent(&parsed.body), [255, 255, 255, 255]);
        let content = engine.state.current_mut().content_mut("p").unwrap();
        let parsed = dispatch_one(&mut content.children, CMD_PROBE, 1, &[]);
        assert_eq!(on_accent(&parsed.body), [0, 0, 0, 255]);

        let styles = &content.vge.state.shared.styles;
        assert_eq!(
            styles.get("host.text.on_accent"),
            Some(&crate::vge::ConcreteStyle::Flat(dark))
        );
        assert_eq!(
            styles.get("host.text.on_accent.1"),
            Some(&crate::vge::ConcreteStyle::Flat(light))
        );
    }

    #[test]
    fn nested_portals_get_depth_keyed_accent() {
        let mut engine = PrtEngine::new();
        engine.set_host_palette(rgb_palette());

        // Depth-1 portal: its VGE engine resolves `host.accent` to slot 1.
        dispatch_one(&mut engine, CMD_CREATE_PORTAL, 1, &make_create_body("p", 80, 24));
        assert_eq!(
            portal_accent_rgb(&engine.state.current().content("p").unwrap().vge),
            (0.0, 1.0, 0.0),
        );

        // Depth-2 portal: created inside p's child engine (which inherited
        // the palette) resolves `host.accent` to slot 2.
        let child = &mut engine.state.current_mut().content_mut("p").unwrap().children;
        dispatch_one(child, CMD_CREATE_PORTAL, 1, &make_create_body("q", 40, 12));
        assert_eq!(
            portal_accent_rgb(&child.state.current().content("q").unwrap().vge),
            (0.0, 0.0, 1.0),
        );
    }

    #[test]
    fn restored_portals_get_depth_keyed_accent() {
        // The vsd attach shape: the snapshot comes from an engine with
        // no palette (a daemon paints nothing, so it has none), and is
        // restored into the renderer, which does. The rebuilt portal
        // must be seeded like a freshly created one — otherwise a
        // client's `StyleRef("host.accent")` renders as the
        // unresolved-ref color after every attach.
        let mut donor = PrtEngine::new();
        dispatch_one(&mut donor, CMD_CREATE_PORTAL, 1, &make_create_body("p", 80, 24));
        assert!(
            !donor
                .state
                .current()
                .content("p")
                .unwrap()
                .vge
                .state
                .shared
                .styles
                .contains_key("host.accent"),
            "unpalletted donor should carry no host.* entries",
        );
        let bytes = donor.binary_snapshot();

        let mut engine = PrtEngine::new();
        engine.set_host_palette(rgb_palette());
        engine.restore_from_binary_snapshot(&bytes).expect("restore");
        // Depth-1 portal → slot 1 (green).
        assert_eq!(
            portal_accent_rgb(&engine.state.current().content("p").unwrap().vge),
            (0.0, 1.0, 0.0),
        );
    }

    #[test]
    fn create_portal_inserts_in_main_set() {
        let mut engine = PrtEngine::new();
        let body = make_create_body("p", 80, 24);
        let parsed = dispatch_one(&mut engine, CMD_CREATE_PORTAL, 1, &body);
        assert_eq!(parsed.frame_type, RSP_OK);
        assert_eq!(parsed.request_id, 1);
        assert!(engine.state.current().portals.contains_key("p"));
        let view = &engine.state.current().portals["p"];
        assert_eq!(view.creation_seq, 0);
        assert!(matches!(view.anchor, PortalAnchor::Live { origin_y: 0 }));
        let content = engine.state.current().content("p").unwrap();
        assert_eq!(content.size_w, 80);
        assert_eq!(content.size_h, 24);
        // A plain create makes exactly one view of one buffer.
        assert_eq!(content.views, 1);
    }

    #[test]
    fn duplicate_id_errors_atomically() {
        let mut engine = PrtEngine::new();
        let body = make_create_body("p", 10, 10);
        assert_eq!(
            dispatch_one(&mut engine, CMD_CREATE_PORTAL, 1, &body).frame_type,
            RSP_OK
        );

        let parsed = dispatch_one(&mut engine, CMD_CREATE_PORTAL, 2, &body);
        assert_eq!(parsed.frame_type, RSP_ERR);
        assert_eq!(err_code(&parsed.body), ERR_DUPLICATE_ID);
        // Atomic: still exactly one portal.
        assert_eq!(engine.state.current().portals.len(), 1);
    }

    #[test]
    fn create_portal_size_zero_is_size_out_of_range() {
        let mut engine = PrtEngine::new();
        let body = make_create_body("p", 0, 10);
        let parsed = dispatch_one(&mut engine, CMD_CREATE_PORTAL, 1, &body);
        assert_eq!(parsed.frame_type, RSP_ERR);
        assert_eq!(err_code(&parsed.body), ERR_SIZE_OUT_OF_RANGE);
        assert!(engine.state.current().portals.is_empty());
    }

    #[test]
    fn create_portal_size_above_cap_errors() {
        let limits = Limits {
            max_portal_cells_w: 80,
            max_portal_cells_h: 24,
            ..Limits::default()
        };
        let mut engine = PrtEngine::with_limits(limits, 0);
        let body = make_create_body("p", 81, 10);
        let parsed = dispatch_one(&mut engine, CMD_CREATE_PORTAL, 1, &body);
        assert_eq!(parsed.frame_type, RSP_ERR);
        assert_eq!(err_code(&parsed.body), ERR_SIZE_OUT_OF_RANGE);
    }

    #[test]
    fn create_portal_too_many_portals() {
        let limits = Limits {
            max_portals: 2,
            ..Limits::default()
        };
        let mut engine = PrtEngine::with_limits(limits, 0);
        for (i, id) in ["a", "b"].iter().enumerate() {
            let parsed = dispatch_one(
                &mut engine,
                CMD_CREATE_PORTAL,
                i as u32,
                &make_create_body(id, 10, 10),
            );
            assert_eq!(parsed.frame_type, RSP_OK);
        }
        let parsed = dispatch_one(
            &mut engine,
            CMD_CREATE_PORTAL,
            99,
            &make_create_body("c", 10, 10),
        );
        assert_eq!(parsed.frame_type, RSP_ERR);
        assert_eq!(err_code(&parsed.body), ERR_TOO_MANY_PORTALS);
        assert_eq!(engine.state.current().portals.len(), 2);
    }

    #[test]
    fn nesting_cap_zero_rejects_top_level_create() {
        // max_nesting_depth=0 means no portals at all — the top-level
        // engine at depth 0 already exceeds the cap.
        let limits = Limits {
            max_nesting_depth: 0,
            ..Limits::default()
        };
        let mut engine = PrtEngine::with_limits(limits, 0);
        let parsed = dispatch_one(
            &mut engine,
            CMD_CREATE_PORTAL,
            1,
            &make_create_body("p", 10, 10),
        );
        assert_eq!(parsed.frame_type, RSP_ERR);
        assert_eq!(err_code(&parsed.body), ERR_MAX_NESTING_DEPTH);
    }

    #[test]
    fn nesting_cap_one_allows_only_top_level() {
        // depth-0 engine can create top-level portals; the sub-engine
        // they own is at depth 1, which equals the cap and so cannot
        // create further sub-portals.
        let limits = Limits {
            max_nesting_depth: 1,
            ..Limits::default()
        };
        let mut top = PrtEngine::with_limits(limits, 0);
        assert_eq!(
            dispatch_one(&mut top, CMD_CREATE_PORTAL, 1, &make_create_body("p", 10, 10))
                .frame_type,
            RSP_OK
        );
        // Construct a sub-engine the way cmd_create_portal does. We
        // can't drive bytes through it via WritePortal yet (Phase 3),
        // but we can dispatch directly to verify the depth check.
        let mut sub = PrtEngine::with_limits(limits, 1);
        let parsed = dispatch_one(&mut sub, CMD_CREATE_PORTAL, 1, &make_create_body("q", 10, 10));
        assert_eq!(parsed.frame_type, RSP_ERR);
        assert_eq!(err_code(&parsed.body), ERR_MAX_NESTING_DEPTH);
    }

    #[test]
    fn delete_portal_removes_or_errors() {
        let mut engine = PrtEngine::new();
        let _ = dispatch_one(
            &mut engine,
            CMD_CREATE_PORTAL,
            1,
            &make_create_body("p", 10, 10),
        );

        let body = encode::delete_portal_body("p");
        let parsed = dispatch_one(&mut engine, CMD_DELETE_PORTAL, 2, &body);
        assert_eq!(parsed.frame_type, RSP_OK);
        assert!(engine.state.current().portals.is_empty());

        // Second delete: now unknown.
        let parsed = dispatch_one(&mut engine, CMD_DELETE_PORTAL, 3, &body);
        assert_eq!(parsed.frame_type, RSP_ERR);
        assert_eq!(err_code(&parsed.body), ERR_UNKNOWN_PORTAL);
    }

    #[test]
    fn update_size_resizes_inner_vt100() {
        let mut engine = PrtEngine::new();
        let _ = dispatch_one(
            &mut engine,
            CMD_CREATE_PORTAL,
            1,
            &make_create_body("p", 80, 24),
        );

        let body = encode::update_size_body("p", 100, 30);
        let parsed = dispatch_one(&mut engine, CMD_UPDATE_SIZE, 2, &body);
        assert_eq!(parsed.frame_type, RSP_OK);
        let portal = engine.state.current().content("p").unwrap();
        assert_eq!(portal.size_w, 100);
        assert_eq!(portal.size_h, 30);
        assert_eq!(portal.vt.screen().size(), (30, 100));
    }

    #[test]
    fn update_size_syncs_inner_line_origins() {
        // A vertical shrink pushes inner top rows into the portal's
        // scrollback (xterm-style); the per-portal VGE/PRT trackers
        // must observe the shift during UpdateSize itself, not on the
        // next WritePortal.
        let mut engine = PrtEngine::new();
        let body = encode::create_portal_body(&CreatePortalBody {
            id: "p".into(),
            size_w: 20,
            size_h: 10,
            origin_x: 0,
            origin_y: 0,
            anchor_mode: AnchorMode::Live,
            is_visible: true,
            draw_order: 0,
            flags: 0,
            scrollback_lines: 50,
        });
        let _ = dispatch_one(&mut engine, CMD_CREATE_PORTAL, 1, &body);

        let body = encode::write_portal_body(&WritePortalBody {
            id: "p".into(),
            data: b"line\r\n".repeat(15),
        });
        let _ = dispatch_one(&mut engine, CMD_WRITE_PORTAL, 2, &body);
        let portal = engine.state.current().content("p").unwrap();
        let top_before = portal.vge.top_of_live_screen();
        assert_eq!(portal.vt.screen().cursor_position().0, 9);

        // Shrink to 6 rows: cursor at row 9 forces 4 rows into
        // scrollback.
        let body = encode::update_size_body("p", 20, 6);
        let _ = dispatch_one(&mut engine, CMD_UPDATE_SIZE, 3, &body);
        let portal = engine.state.current().content("p").unwrap();
        assert_eq!(portal.vge.top_of_live_screen(), top_before + 4);

        // Grow back: the rows are pulled out again.
        let body = encode::update_size_body("p", 20, 10);
        let _ = dispatch_one(&mut engine, CMD_UPDATE_SIZE, 4, &body);
        let portal = engine.state.current().content("p").unwrap();
        assert_eq!(portal.vge.top_of_live_screen(), top_before);
    }

    #[test]
    fn resize_during_alt_screen_keeps_the_main_origin_aligned() {
        // Regression: leaving the alt screen used to reset the line
        // origin, discarding the shift a resize applied to the *main*
        // grid while the alt screen was up. `set_size` resizes both
        // grids, so a vim-then-resize-then-quit round trip pushed N
        // rows into the main scrollback yet left `top_of_live_screen`
        // unmoved, landing Scrollback-anchored portals N rows off. The
        // engine must follow the shift — the same way the VGE engine
        // already does.
        let mut engine = PrtEngine::new();
        let mut parser = vt100::Parser::new(10, 80, 100);

        // Fill the main screen; the tracker baselines on the first call.
        parser.process(&b"line\r\n".repeat(15));
        engine.after_vt100_process(&mut parser);
        let top_before = engine.top_of_live_screen();

        // Enter the alt screen (vim-style) — updates are skipped while
        // alt is active, freezing the tracker's baseline.
        parser.process(b"\x1b[?1049h");
        engine.after_vt100_process(&mut parser);
        assert!(parser.screen().alternate_screen());

        // Resize while on alt. The cursor sat on the main grid's bottom
        // row, so shrinking to 6 pushes 4 rows into the main scrollback.
        parser.screen_mut().set_size(6, 80);
        engine.after_vt100_process(&mut parser);

        // Quit back to the main screen: the 4-row shift the resize
        // introduced must now be reflected.
        parser.process(b"\x1b[?1049l");
        engine.after_vt100_process(&mut parser);
        assert!(!parser.screen().alternate_screen());
        assert_eq!(engine.top_of_live_screen(), top_before + 4);
    }

    #[test]
    fn update_origin_mode_mismatch_is_bad_payload() {
        let mut engine = PrtEngine::new();
        let _ = dispatch_one(
            &mut engine,
            CMD_CREATE_PORTAL,
            1,
            &make_create_body("p", 10, 10),
        );

        // Portal was created in Live mode; now claim Scrollback — reject.
        let body = encode::update_origin_body(&UpdateOriginBody {
            id: "p".into(),
            new_origin_x: 5,
            new_origin_y: 6,
            anchor_mode: AnchorMode::Scrollback,
        });
        let parsed = dispatch_one(&mut engine, CMD_UPDATE_ORIGIN, 2, &body);
        assert_eq!(parsed.frame_type, RSP_ERR);
        assert_eq!(err_code(&parsed.body), ERR_BAD_PAYLOAD);
    }

    #[test]
    fn update_origin_live_overwrites_origin() {
        let mut engine = PrtEngine::new();
        let _ = dispatch_one(
            &mut engine,
            CMD_CREATE_PORTAL,
            1,
            &make_create_body("p", 10, 10),
        );
        let body = encode::update_origin_body(&UpdateOriginBody {
            id: "p".into(),
            new_origin_x: 5,
            new_origin_y: 9,
            anchor_mode: AnchorMode::Live,
        });
        let parsed = dispatch_one(&mut engine, CMD_UPDATE_ORIGIN, 2, &body);
        assert_eq!(parsed.frame_type, RSP_OK);
        let portal = &engine.state.current().portals["p"];
        assert_eq!(portal.origin_x, 5);
        assert!(matches!(portal.anchor, PortalAnchor::Live { origin_y: 9 }));
    }

    #[test]
    fn update_visibility_and_draw_order() {
        let mut engine = PrtEngine::new();
        let _ = dispatch_one(
            &mut engine,
            CMD_CREATE_PORTAL,
            1,
            &make_create_body("p", 10, 10),
        );

        let body = encode::update_visibility_body("p", false);
        assert_eq!(
            dispatch_one(&mut engine, CMD_UPDATE_VISIBILITY, 2, &body).frame_type,
            RSP_OK
        );
        assert!(!engine.state.current().portals["p"].is_visible);

        let body = encode::update_draw_order_body("p", -42);
        assert_eq!(
            dispatch_one(&mut engine, CMD_UPDATE_DRAW_ORDER, 3, &body).frame_type,
            RSP_OK
        );
        assert_eq!(engine.state.current().portals["p"].draw_order, -42);
    }

    #[test]
    fn clear_all_wipes_current_set() {
        let mut engine = PrtEngine::new();
        for id in ["a", "b", "c"] {
            let _ = dispatch_one(
                &mut engine,
                CMD_CREATE_PORTAL,
                0,
                &make_create_body(id, 10, 10),
            );
        }
        assert_eq!(engine.state.current().portals.len(), 3);
        let parsed = dispatch_one(&mut engine, CMD_CLEAR_ALL, 9, &[]);
        assert_eq!(parsed.frame_type, RSP_OK);
        assert!(engine.state.current().portals.is_empty());
    }

    #[test]
    fn set_focus_unknown_portal_errors() {
        let mut engine = PrtEngine::new();
        let body = encode::set_focus_body(&FocusTarget::Portal("nope".into()));
        let parsed = dispatch_one(&mut engine, CMD_SET_FOCUS, 1, &body);
        assert_eq!(parsed.frame_type, RSP_ERR);
        assert_eq!(err_code(&parsed.body), ERR_UNKNOWN_PORTAL);
        assert!(matches!(engine.state.focus, FocusKind::Host));
    }

    #[test]
    fn set_focus_host_then_portal() {
        let mut engine = PrtEngine::new();
        let _ = dispatch_one(
            &mut engine,
            CMD_CREATE_PORTAL,
            1,
            &make_create_body("p", 10, 10),
        );

        let body = encode::set_focus_body(&FocusTarget::Portal("p".into()));
        assert_eq!(
            dispatch_one(&mut engine, CMD_SET_FOCUS, 2, &body).frame_type,
            RSP_OK
        );
        assert_eq!(engine.state.focus, FocusKind::Portal("p".into()));

        let body = encode::set_focus_body(&FocusTarget::Host);
        assert_eq!(
            dispatch_one(&mut engine, CMD_SET_FOCUS, 3, &body).frame_type,
            RSP_OK
        );
        assert_eq!(engine.state.focus, FocusKind::Host);
    }

    #[test]
    fn set_cursor_style_persists() {
        let mut engine = PrtEngine::new();
        let body = encode::set_cursor_style_body(CursorStyle::Dim);
        assert_eq!(
            dispatch_one(&mut engine, CMD_SET_CURSOR_STYLE, 1, &body).frame_type,
            RSP_OK
        );
        assert_eq!(engine.state.cursor_style, CursorStyle::Dim);
    }

    #[test]
    fn write_portal_unknown_id_errors_atomically() {
        let mut engine = PrtEngine::new();
        let body = encode::write_portal_body(&WritePortalBody {
            id: "nope".into(),
            data: b"hello".to_vec(),
        });
        let parsed = dispatch_one(&mut engine, CMD_WRITE_PORTAL, 1, &body);
        assert_eq!(parsed.frame_type, RSP_ERR);
        assert_eq!(err_code(&parsed.body), ERR_UNKNOWN_PORTAL);
    }

    #[test]
    fn write_portal_too_large_errors() {
        let limits = Limits {
            max_write_bytes: 4,
            ..Limits::default()
        };
        let mut engine = PrtEngine::with_limits(limits, 0);
        let _ = dispatch_one(
            &mut engine,
            CMD_CREATE_PORTAL,
            1,
            &make_create_body("p", 10, 10),
        );
        let body = encode::write_portal_body(&WritePortalBody {
            id: "p".into(),
            data: vec![0u8; 5],
        });
        let parsed = dispatch_one(&mut engine, CMD_WRITE_PORTAL, 2, &body);
        assert_eq!(parsed.frame_type, RSP_ERR);
        assert_eq!(err_code(&parsed.body), ERR_WRITE_TOO_LARGE);
    }

    #[test]
    fn over_policy_but_under_parser_cap_still_gets_a_clean_error() {
        // The parser cap and the policy limit are different things: a
        // body over `max_write_bytes` must reach the command layer so
        // it can answer err_write_too_large with the sender's
        // request_id. Only a grossly oversized body — the
        // unbounded-allocation case — is dropped by the parser, and a
        // drop is silent, which is exactly what a client must not get
        // for an ordinary over-limit write.
        let limits = Limits {
            max_write_bytes: 4,
            ..Limits::default()
        };
        let mut engine = PrtEngine::with_limits(limits, 0);
        let _ = dispatch_one(
            &mut engine,
            CMD_CREATE_PORTAL,
            1,
            &make_create_body("p", 10, 10),
        );
        // Well over the 4-byte policy limit, far under the parser cap.
        let body = encode::write_portal_body(&WritePortalBody {
            id: "p".into(),
            data: vec![0u8; 4096],
        });
        let parsed = dispatch_one(&mut engine, CMD_WRITE_PORTAL, 2, &body);
        assert_eq!(parsed.frame_type, RSP_ERR);
        assert_eq!(err_code(&parsed.body), ERR_WRITE_TOO_LARGE);
        assert_eq!(
            engine.take_apc_overflows(),
            0,
            "the parser must not have swallowed a body the command layer \
             was supposed to refuse"
        );
    }

    #[test]
    fn no_response_sentinel_applies_without_acking() {
        // The portal is created, but no Ok comes back — the sender
        // asked for silence because it cannot read a reply.
        let mut engine = PrtEngine::new();
        let frames = dispatch_full(
            &mut engine,
            CMD_CREATE_PORTAL,
            REQ_ID_NO_RESPONSE,
            &make_create_body("quiet", 10, 10),
        );
        assert!(
            frames.iter().all(|f| f.frame_type != RSP_OK && f.frame_type != RSP_ERR),
            "sentinel must suppress the response frame"
        );
        assert!(
            engine.state.current().portals.contains_key("quiet"),
            "but the command still applied"
        );
    }

    #[test]
    fn no_response_sentinel_suppresses_errors_too() {
        // A quiet sender cannot read an error either; emitting one
        // would put stray bytes in its pane's input queue.
        let mut engine = PrtEngine::new();
        let body = encode::write_portal_body(&WritePortalBody {
            id: "nope".into(),
            data: vec![b'x'],
        });
        let frames = dispatch_full(&mut engine, CMD_WRITE_PORTAL, REQ_ID_NO_RESPONSE, &body);
        assert!(frames.iter().all(|f| f.frame_type != RSP_ERR));
    }

    #[test]
    fn unknown_command_errors() {
        let mut engine = PrtEngine::new();
        // Unallocated reserved frame type in the command range.
        let parsed = dispatch_one(&mut engine, 0x7E, 1, &[]);
        assert_eq!(parsed.frame_type, RSP_ERR);
        assert_eq!(err_code(&parsed.body), ERR_UNKNOWN_COMMAND);
    }

    #[test]
    fn future_protocol_version_errors_with_unsupported_version() {
        // Build an envelope by hand with version 2.
        let mut frames = Vec::new();
        append_frame(&mut frames, CMD_PROBE, 1, &[]);
        let mut unstuffed = Vec::new();
        unstuffed.push(2u8); // future version
        unstuffed.extend_from_slice(&(frames.len() as u32).to_le_bytes());
        unstuffed.extend_from_slice(&frames);
        let mut env = vec![ESC, APC_OPEN];
        env.extend_from_slice(MARKER_C2T);
        prt_protocol::codec::stuff(&unstuffed, &mut env);
        env.push(ESC);
        env.push(ST_CLOSE);

        let mut engine = PrtEngine::new();
        let _ = engine.process_pty_chunk(&env);
        let resp = engine.take_responses();
        let parsed = decode_single_response(&resp);
        assert_eq!(parsed.frame_type, RSP_ERR);
        assert_eq!(parsed.request_id, 0); // we couldn't read it
        assert_eq!(err_code(&parsed.body), ERR_UNSUPPORTED_VERSION);
    }

    #[test]
    fn batched_commands_in_one_envelope_produce_batched_responses() {
        let mut engine = PrtEngine::new();
        let create = make_create_body("p", 10, 10);
        let vis = encode::update_visibility_body("p", false);
        let order = encode::update_draw_order_body("p", 5);

        let mut frames = Vec::new();
        append_frame(&mut frames, CMD_CREATE_PORTAL, 100, &create);
        append_frame(&mut frames, CMD_UPDATE_VISIBILITY, 200, &vis);
        append_frame(&mut frames, CMD_UPDATE_DRAW_ORDER, 300, &order);
        let env = wrap_c2t_envelope(&frames);

        let _ = engine.process_pty_chunk(&env);
        let resp = engine.take_responses();

        let mut s = ApcStream::with_marker(*MARKER_T2C);
        let out = s.feed(&resp);
        assert_eq!(out.payloads().count(), 1, "one envelope back");
        let payload = out.payloads().next().unwrap();

        let mut r = Reader::new(payload);
        assert_eq!(r.u8().unwrap(), PROTOCOL_VERSION);
        let _payload_len = r.u32().unwrap();
        let mut request_ids = Vec::new();
        while !r.at_end() {
            let _ft = r.u8().unwrap();
            let rid = r.u32().unwrap();
            let body_len = r.u32().unwrap() as usize;
            r.take(body_len).unwrap();
            request_ids.push(rid);
        }
        assert_eq!(request_ids, vec![100, 200, 300]);
    }

    // ---- Phase 3: WritePortal pipeline ------------------------------

    /// Decode every frame across every t2c envelope in `resp_bytes`,
    /// preserving order. Used by tests that expect a response frame
    /// followed by zero-or-more event frames.
    fn decode_all_response_frames(resp_bytes: &[u8]) -> Vec<ParsedFrame> {
        let mut s = ApcStream::with_marker(*MARKER_T2C);
        let out = s.feed(resp_bytes);
        let mut all = Vec::new();
        for payload in out.payloads() {
            let mut r = Reader::new(payload);
            assert_eq!(r.u8().unwrap(), PROTOCOL_VERSION);
            let _payload_len = r.u32().unwrap();
            while !r.at_end() {
                let frame_type = r.u8().unwrap();
                let request_id = r.u32().unwrap();
                let body_len = r.u32().unwrap() as usize;
                let body = r.take(body_len).unwrap().to_vec();
                all.push(ParsedFrame {
                    frame_type,
                    request_id,
                    body,
                });
            }
        }
        all
    }

    fn dispatch_full(
        engine: &mut PrtEngine,
        frame_type: u8,
        request_id: u32,
        body: &[u8],
    ) -> Vec<ParsedFrame> {
        let mut frames = Vec::new();
        append_frame(&mut frames, frame_type, request_id, body);
        let env = wrap_c2t_envelope(&frames);
        let _ = engine.process_pty_chunk(&env);
        let resp = engine.take_responses();
        decode_all_response_frames(&resp)
    }

    /// Convenience: create a portal, then write `data` to it, return
    /// every frame produced in response to the WritePortal.
    fn create_and_write(
        engine: &mut PrtEngine,
        id: &str,
        size_w: u32,
        size_h: u32,
        data: &[u8],
    ) -> Vec<ParsedFrame> {
        let create = encode::create_portal_body(&CreatePortalBody {
            id: id.to_string(),
            size_w,
            size_h,
            origin_x: 0,
            origin_y: 0,
            anchor_mode: AnchorMode::Live,
            is_visible: true,
            draw_order: 0,
            flags: 0,
            scrollback_lines: 0,
        });
        assert_eq!(
            dispatch_one(engine, CMD_CREATE_PORTAL, 1, &create).frame_type,
            RSP_OK
        );
        let body = encode::write_portal_body(&WritePortalBody {
            id: id.to_string(),
            data: data.to_vec(),
        });
        dispatch_full(engine, CMD_WRITE_PORTAL, 2, &body)
    }

    fn first_event(frames: &[ParsedFrame], code: u8) -> Option<&ParsedFrame> {
        frames.iter().find(|f| f.frame_type == code)
    }

    // ---- §6.9 forked views ------------------------------------------

    fn make_fork_body(src: &str, new: &str) -> Vec<u8> {
        encode::fork_portal_body(&ForkPortalBody {
            src_id: src.to_string(),
            new_id: new.to_string(),
            origin_x: 0,
            origin_y: 0,
            anchor_mode: AnchorMode::Live,
            is_visible: true,
            draw_order: 0,
            flags: 0,
        })
    }

    /// Read row `row` of `id`'s buffer as this *view* sees it — i.e. at
    /// the view's own scroll offset, which is the whole point.
    fn view_row(engine: &PrtEngine, id: &str, row: u16) -> String {
        let set = engine.state.current();
        let view = &set.portals[id];
        let content = set.content(id).unwrap();
        let (_, cols) = content.vt.screen().size();
        (0..cols)
            .filter_map(|c| content.vt.screen().cell_at(view.view_offset(content), row, c))
            .map(vt100::Cell::contents)
            .collect::<String>()
            .trim_end()
            .to_string()
    }

    #[test]
    fn fork_shares_one_buffer_between_two_views() {
        let mut engine = PrtEngine::new();
        dispatch_one(&mut engine, CMD_CREATE_PORTAL, 1, &make_create_body("p", 20, 4));
        let parsed = dispatch_one(&mut engine, CMD_FORK_PORTAL, 2, &make_fork_body("p", "p2"));
        assert_eq!(parsed.frame_type, RSP_OK);

        // Two views, one buffer, refcount 2.
        let set = engine.state.current();
        assert_eq!(set.portals.len(), 2);
        assert_eq!(set.contents.len(), 1);
        assert_eq!(set.portals["p"].content, set.portals["p2"].content);
        assert_eq!(set.content("p").unwrap().views, 2);

        // A write through *either* view lands in the one buffer, so both
        // show it. This is what makes the peers equal rather than one
        // being a copy of the other.
        let body = encode::write_portal_body(&WritePortalBody {
            id: "p2".into(),
            data: b"hello".to_vec(),
        });
        let _ = dispatch_one(&mut engine, CMD_WRITE_PORTAL, 3, &body);
        assert_eq!(view_row(&engine, "p", 0), "hello");
        assert_eq!(view_row(&engine, "p2", 0), "hello");
    }

    #[test]
    fn forked_views_scroll_independently() {
        let mut engine = PrtEngine::new();
        // Needs a real scrollback ring — `make_create_body` asks for none.
        let create = encode::create_portal_body(&CreatePortalBody {
            id: "p".into(),
            size_w: 20,
            size_h: 3,
            origin_x: 0,
            origin_y: 0,
            anchor_mode: AnchorMode::Live,
            is_visible: true,
            draw_order: 0,
            flags: 0,
            scrollback_lines: 100,
        });
        dispatch_one(&mut engine, CMD_CREATE_PORTAL, 1, &create);
        dispatch_one(&mut engine, CMD_FORK_PORTAL, 2, &make_fork_body("p", "p2"));

        // Push 10 lines through so there is history to scroll into.
        let mut data = Vec::new();
        for i in 0..10 {
            data.extend_from_slice(format!("line {i}\r\n").as_bytes());
        }
        let body = encode::write_portal_body(&WritePortalBody {
            id: "p".into(),
            data,
        });
        let _ = dispatch_one(&mut engine, CMD_WRITE_PORTAL, 3, &body);

        // Scroll only p2 back.
        let (applied, depth) = scroll(&mut engine, "p2", ScrollTarget::Delta(4));
        assert_eq!(applied, 4, "applied offset");
        assert!(depth >= 4, "history depth");

        // p stays live, p2 shows older text — one grid, two positions.
        assert_eq!(offset_of(&engine, "p"), 0);
        assert_eq!(offset_of(&engine, "p2"), 4);
        assert_ne!(view_row(&engine, "p", 0), view_row(&engine, "p2", 0));

        // And the buffer itself never moved: it is always live, which is
        // what keeps the two views from fighting over one offset.
        assert_eq!(
            engine.state.current().content("p").unwrap().vt.screen().scrollback(),
            0
        );
    }

    /// Send `SetPortalScrollback` and return the ack's
    /// `(applied_lines, history_depth)`.
    fn scroll(engine: &mut PrtEngine, id: &str, to: ScrollTarget) -> (u32, u32) {
        let body = encode::set_portal_scrollback_body(id, to);
        let parsed = dispatch_one(engine, CMD_SET_PORTAL_SCROLLBACK, 90, &body);
        assert_eq!(parsed.frame_type, RSP_OK);
        let mut r = Reader::new(&parsed.body);
        (r.u32().unwrap(), r.u32().unwrap())
    }

    fn offset_of(engine: &PrtEngine, id: &str) -> usize {
        let set = engine.state.current();
        set.portals[id].view_offset(set.content(id).unwrap())
    }

    fn write(engine: &mut PrtEngine, id: &str, data: &[u8]) {
        let body = encode::write_portal_body(&WritePortalBody {
            id: id.into(),
            data: data.to_vec(),
        });
        let _ = dispatch_one(engine, CMD_WRITE_PORTAL, 91, &body);
    }

    fn write_lines(engine: &mut PrtEngine, id: &str, lines: std::ops::Range<u32>) {
        let mut data = Vec::new();
        for i in lines {
            data.extend_from_slice(format!("line {i}\r\n").as_bytes());
        }
        write(engine, id, &data);
    }

    /// A 3-row portal with a `ring`-line scrollback, holding `line 0` ..
    /// `line 9` (so 8 lines of history under the prompt row).
    fn scrolled_fixture(ring: u32) -> PrtEngine {
        let mut engine = PrtEngine::new();
        let create = encode::create_portal_body(&CreatePortalBody {
            id: "p".into(),
            size_w: 20,
            size_h: 3,
            origin_x: 0,
            origin_y: 0,
            anchor_mode: AnchorMode::Live,
            is_visible: true,
            draw_order: 0,
            flags: 0,
            scrollback_lines: ring,
        });
        dispatch_one(&mut engine, CMD_CREATE_PORTAL, 1, &create);
        write_lines(&mut engine, "p", 0..10);
        engine
    }

    /// The point of anchoring by line: output arriving under a
    /// scrolled-back view leaves it on the text it was showing, the way
    /// the host grid's own scrollback behaves. As a distance from live
    /// it slid one row toward live per line printed.
    #[test]
    fn scrolled_view_stays_on_its_text_as_output_arrives() {
        let mut engine = scrolled_fixture(100);
        scroll(&mut engine, "p", ScrollTarget::Delta(4));
        let before = view_row(&engine, "p", 0);
        write_lines(&mut engine, "p", 10..15);
        assert_eq!(view_row(&engine, "p", 0), before);
        assert_eq!(offset_of(&engine, "p"), 4 + 5);
        // And a relative step still moves from where the view *is*.
        let (applied, _) = scroll(&mut engine, "p", ScrollTarget::Delta(-1));
        assert_eq!(applied, 8);
    }

    #[test]
    fn a_live_view_keeps_following_output() {
        let mut engine = scrolled_fixture(100);
        write_lines(&mut engine, "p", 10..15);
        assert_eq!(offset_of(&engine, "p"), 0);
        assert_eq!(engine.state.current().portals["p"].view_anchor, None);
    }

    #[test]
    fn stepping_back_to_live_follows_output_again() {
        let mut engine = scrolled_fixture(100);
        scroll(&mut engine, "p", ScrollTarget::Delta(3));
        assert_eq!(scroll(&mut engine, "p", ScrollTarget::Delta(-10)).0, 0);
        write_lines(&mut engine, "p", 10..12);
        assert_eq!(offset_of(&engine, "p"), 0);
    }

    /// With no history there is nowhere to scroll to, and the view must
    /// stay live rather than pin itself to the top of the live screen —
    /// which the next line of output would turn into a scrolled view
    /// nobody asked for.
    #[test]
    fn scrolling_with_no_history_stays_live() {
        let mut engine = scrolled_fixture(100);
        write(&mut engine, "p", b"\x1b[3J");
        assert_eq!(scroll(&mut engine, "p", ScrollTarget::Delta(5)).0, 0);
        write_lines(&mut engine, "p", 10..12);
        assert_eq!(offset_of(&engine, "p"), 0);
    }

    #[test]
    fn line_targets_resolve_against_the_buffer() {
        let mut engine = scrolled_fixture(100);
        let top = engine.state.current().content("p").unwrap().children.top_of_live_screen();
        assert_eq!(scroll(&mut engine, "p", ScrollTarget::Line(top - 2)).0, 2);
        assert_eq!(view_row(&engine, "p", 0), "line 6");
        // The oldest line, however far back the request reaches.
        let (applied, depth) = scroll(&mut engine, "p", ScrollTarget::Line(i64::MIN));
        assert_eq!(applied, depth);
        assert_eq!(view_row(&engine, "p", 0), "line 0");
        // At or past the live top is live.
        assert_eq!(scroll(&mut engine, "p", ScrollTarget::Line(top)).0, 0);
        assert_eq!(engine.state.current().portals["p"].view_anchor, None);
    }

    #[test]
    fn erasing_history_returns_a_scrolled_view_to_live() {
        let mut engine = scrolled_fixture(100);
        scroll(&mut engine, "p", ScrollTarget::Delta(4));
        write(&mut engine, "p", b"\x1b[3J");
        assert_eq!(engine.state.current().portals["p"].view_anchor, None);
        write_lines(&mut engine, "p", 10..13);
        assert_eq!(offset_of(&engine, "p"), 0);
    }

    #[test]
    fn a_reset_returns_a_scrolled_view_to_live() {
        let mut engine = scrolled_fixture(100);
        scroll(&mut engine, "p", ScrollTarget::Delta(4));
        write(&mut engine, "p", b"\x1bc");
        write_lines(&mut engine, "p", 0..20);
        assert_eq!(offset_of(&engine, "p"), 0);
    }

    /// Once the ring evicts the view's line, the view holds the oldest
    /// line there is — it cannot stay on text that no longer exists.
    #[test]
    fn an_evicted_anchor_clamps_to_the_oldest_line() {
        let mut engine = scrolled_fixture(10);
        let (_, depth) = scroll(&mut engine, "p", ScrollTarget::Line(i64::MIN));
        assert_eq!(depth, 8);
        write_lines(&mut engine, "p", 10..20);
        let set = engine.state.current();
        let content = set.content("p").unwrap();
        let fill = content.vt.screen().scrollback_fill();
        assert_eq!(offset_of(&engine, "p"), fill);
        let oldest = content.children.top_of_live_screen() - fill as i64;
        assert_eq!(set.portals["p"].view_anchor, Some(oldest));
    }

    #[test]
    fn a_scrolled_view_survives_a_snapshot() {
        let mut a = scrolled_fixture(100);
        scroll(&mut a, "p", ScrollTarget::Delta(4));
        let mut b = PrtEngine::new();
        b.restore_from_binary_snapshot(&a.binary_snapshot()).unwrap();
        assert_eq!(
            b.state.current().portals["p"].view_anchor,
            a.state.current().portals["p"].view_anchor
        );
    }

    #[test]
    fn deleting_one_view_leaves_its_peer_working() {
        let mut engine = PrtEngine::new();
        dispatch_one(&mut engine, CMD_CREATE_PORTAL, 1, &make_create_body("p", 20, 4));
        dispatch_one(&mut engine, CMD_FORK_PORTAL, 2, &make_fork_body("p", "p2"));
        let body = encode::write_portal_body(&WritePortalBody {
            id: "p".into(),
            data: b"before".to_vec(),
        });
        let _ = dispatch_one(&mut engine, CMD_WRITE_PORTAL, 3, &body);

        // Drop the view that was created *first* — neither peer is
        // privileged, so this must be survivable in either direction.
        let parsed =
            dispatch_one(&mut engine, CMD_DELETE_PORTAL, 4, &encode::delete_portal_body("p"));
        assert_eq!(parsed.frame_type, RSP_OK);

        let set = engine.state.current();
        assert!(!set.portals.contains_key("p"));
        assert_eq!(set.contents.len(), 1, "buffer outlives the dropped view");
        assert_eq!(set.content("p2").unwrap().views, 1);
        // Content is intact, and the survivor still accepts writes.
        assert_eq!(view_row(&engine, "p2", 0), "before");
        let body = encode::write_portal_body(&WritePortalBody {
            id: "p2".into(),
            data: b"\r\nafter".to_vec(),
        });
        let _ = dispatch_one(&mut engine, CMD_WRITE_PORTAL, 5, &body);
        assert_eq!(view_row(&engine, "p2", 1), "after");
    }

    #[test]
    fn deleting_the_last_view_tears_the_buffer_down() {
        let mut engine = PrtEngine::new();
        dispatch_one(&mut engine, CMD_CREATE_PORTAL, 1, &make_create_body("p", 20, 4));
        dispatch_one(&mut engine, CMD_FORK_PORTAL, 2, &make_fork_body("p", "p2"));
        let _ = dispatch_one(&mut engine, CMD_DELETE_PORTAL, 3, &encode::delete_portal_body("p"));
        assert_eq!(engine.state.current().contents.len(), 1);
        let _ = dispatch_one(&mut engine, CMD_DELETE_PORTAL, 4, &encode::delete_portal_body("p2"));
        assert!(engine.state.current().portals.is_empty());
        assert!(
            engine.state.current().contents.is_empty(),
            "last view out frees the buffer"
        );
    }

    #[test]
    fn fork_rejects_unknown_source_and_duplicate_id() {
        let mut engine = PrtEngine::new();
        dispatch_one(&mut engine, CMD_CREATE_PORTAL, 1, &make_create_body("p", 20, 4));

        let parsed =
            dispatch_one(&mut engine, CMD_FORK_PORTAL, 2, &make_fork_body("nope", "p2"));
        assert_eq!(parsed.frame_type, RSP_ERR);
        let mut r = Reader::new(&parsed.body);
        assert_eq!(r.u16().unwrap(), ERR_UNKNOWN_PORTAL);

        let parsed = dispatch_one(&mut engine, CMD_FORK_PORTAL, 3, &make_fork_body("p", "p"));
        assert_eq!(parsed.frame_type, RSP_ERR);
        let mut r = Reader::new(&parsed.body);
        assert_eq!(r.u16().unwrap(), ERR_DUPLICATE_ID);

        // Both failures were atomic: still one view, one buffer, and the
        // refcount was not bumped by the rejected fork.
        let set = engine.state.current();
        assert_eq!(set.portals.len(), 1);
        assert_eq!(set.contents.len(), 1);
        assert_eq!(set.content("p").unwrap().views, 1);
    }

    #[test]
    fn snapshot_round_trip_keeps_views_sharing_one_buffer() {
        let mut a = PrtEngine::new();
        dispatch_one(&mut a, CMD_CREATE_PORTAL, 1, &make_create_body("p", 20, 4));
        dispatch_one(&mut a, CMD_FORK_PORTAL, 2, &make_fork_body("p", "p2"));
        let body = encode::write_portal_body(&WritePortalBody {
            id: "p".into(),
            data: b"shared".to_vec(),
        });
        let _ = dispatch_one(&mut a, CMD_WRITE_PORTAL, 3, &body);
        let _ = dispatch_one(
            &mut a,
            CMD_SET_PORTAL_SCROLLBACK,
            4,
            &encode::set_portal_scrollback_body("p2", ScrollTarget::Live),
        );

        let bytes = a.binary_snapshot();
        let mut b = PrtEngine::new();
        b.restore_from_binary_snapshot(&bytes).unwrap();

        // The sharing graph survived: serializing each view's buffer
        // inline would have produced two grids that diverge on the next
        // write.
        let set = b.state.current();
        assert_eq!(set.portals.len(), 2);
        assert_eq!(set.contents.len(), 1, "one buffer, not two");
        assert_eq!(set.portals["p"].content, set.portals["p2"].content);
        assert_eq!(set.content("p").unwrap().views, 2, "refcount recomputed");
        assert_eq!(view_row(&b, "p", 0), "shared");
        assert_eq!(view_row(&b, "p2", 0), "shared");

        // Still one buffer after the round trip, so a write through one
        // view is still visible through the other.
        let body = encode::write_portal_body(&WritePortalBody {
            id: "p2".into(),
            data: b"\r\nagain".to_vec(),
        });
        let _ = dispatch_one(&mut b, CMD_WRITE_PORTAL, 5, &body);
        assert_eq!(view_row(&b, "p", 1), "again");
    }

    fn event_count(frames: &[ParsedFrame], code: u8) -> usize {
        frames.iter().filter(|f| f.frame_type == code).count()
    }

    #[test]
    fn write_portal_feeds_bytes_to_inner_vt100() {
        let mut engine = PrtEngine::new();
        let frames = create_and_write(&mut engine, "p", 20, 4, b"hello");

        // Response then no events for plain text.
        assert_eq!(frames[0].frame_type, RSP_OK);
        assert_eq!(frames.len(), 1, "no events for plain text");

        let portal = engine.state.current().content("p").unwrap();
        let cell = portal.vt.screen().cell(0, 0).unwrap();
        assert_eq!(cell.contents(), "h");
        let cell = portal.vt.screen().cell(0, 4).unwrap();
        assert_eq!(cell.contents(), "o");
    }

    #[test]
    fn bell_byte_emits_bell_event() {
        let mut engine = PrtEngine::new();
        let frames = create_and_write(&mut engine, "p", 10, 2, b"\x07");
        assert_eq!(event_count(&frames, EVT_BELL), 1);
        let bell = first_event(&frames, EVT_BELL).unwrap();
        let mut r = Reader::new(&bell.body);
        assert_eq!(r.string().unwrap(), "p");
    }

    #[test]
    fn scrolling_output_emits_activity() {
        // A 3-row portal fed five newline-terminated lines scrolls
        // twice — the scroll-based activity heuristic fires once.
        let mut engine = PrtEngine::new();
        let frames = create_and_write(&mut engine, "p", 20, 3, b"1\r\n2\r\n3\r\n4\r\n5\r\n");
        assert_eq!(event_count(&frames, EVT_PORTAL_ACTIVITY), 1);
        let act = first_event(&frames, EVT_PORTAL_ACTIVITY).unwrap();
        let mut r = Reader::new(&act.body);
        assert_eq!(r.string().unwrap(), "p");
    }

    #[test]
    fn partial_screen_output_emits_activity() {
        // Output into a screen that is not yet full does not scroll,
        // but the cursor advances to a new row — still activity.
        let mut engine = PrtEngine::new();
        let frames =
            create_and_write(&mut engine, "p", 20, 10, b"line one\r\nline two\r\n");
        assert_eq!(event_count(&frames, EVT_PORTAL_ACTIVITY), 1);
    }

    #[test]
    fn in_place_redraw_emits_no_activity() {
        // Carriage returns without newlines overwrite row 0 in place —
        // a spinner / progress-bar style update. No scroll, no event.
        let mut engine = PrtEngine::new();
        let frames = create_and_write(&mut engine, "p", 20, 3, b"aaaa\rbbbb\rcccc");
        assert_eq!(event_count(&frames, EVT_PORTAL_ACTIVITY), 0);
    }

    /// One frame of a TUI that repaints in place: move the cursor up
    /// over the old frame, rewrite every row, end where it started.
    /// Neither the scroll counter nor the cursor row moves, so only the
    /// damage rule can see it.
    fn in_place_frame(height: usize, tag: char) -> Vec<u8> {
        let mut v = Vec::new();
        for _ in 0..height.saturating_sub(1) {
            v.extend_from_slice(b"\x1b[1A");
        }
        for i in 0..height {
            if i > 0 {
                // Cursor-down rather than LF: at the bottom row LF
                // would scroll, and an in-place repaint never does.
                v.extend_from_slice(b"\x1b[1B");
            }
            v.extend_from_slice(b"\r\x1b[2K");
            v.extend_from_slice(format!("{tag} row {i}").as_bytes());
        }
        v
    }

    /// Bring a portal to the steady state the damage rule needs: a
    /// frame on screen and a fingerprint of it recorded. Returns the
    /// engine with portal "p" ready for the write under test.
    ///
    /// The damage-rule rate limit is off, so tests of the *rule* see it
    /// evaluated on every write rather than silently passing because
    /// the write landed inside a rate-limit window.
    fn portal_painting_in_place(height: usize) -> PrtEngine {
        portal_painting_in_place_with_limit(height, std::time::Duration::ZERO)
    }

    /// `portal_painting_in_place` with an explicit rate limit, for the
    /// test that exercises the limit itself.
    fn portal_painting_in_place_with_limit(
        height: usize,
        damage_min_interval: std::time::Duration,
    ) -> PrtEngine {
        let mut engine = PrtEngine::new();
        engine.set_damage_min_interval(damage_min_interval);
        let _ = create_and_write(&mut engine, "p", 20, 12, &in_place_frame(height, 'a'));
        // The first quiet write only establishes the baseline — there
        // is nothing to diff against before it.
        let body = encode::write_portal_body(&WritePortalBody {
            id: "p".to_string(),
            data: in_place_frame(height, 'a'),
        });
        let frames = dispatch_full(&mut engine, CMD_WRITE_PORTAL, 3, &body);
        assert_eq!(
            event_count(&frames, EVT_PORTAL_ACTIVITY),
            0,
            "baseline round must not fire"
        );
        engine
    }

    #[test]
    fn in_place_widget_tick_emits_no_activity() {
        // Two rows of an eight-row frame change — a spinner plus the
        // counter line under it. One logical widget ticking, not new
        // output: no event.
        let mut engine = portal_painting_in_place(8);
        let body = encode::write_portal_body(&WritePortalBody {
            id: "p".to_string(),
            // Up to the top of the frame, rewrite two rows, back down.
            data: b"\x1b[7A\r\x1b[2Kspin-1\x1b[1B\r\x1b[2K12s\x1b[6B".to_vec(),
        });
        let frames = dispatch_full(&mut engine, CMD_WRITE_PORTAL, 4, &body);
        assert_eq!(event_count(&frames, EVT_PORTAL_ACTIVITY), 0);
    }

    #[test]
    fn identical_in_place_repaint_emits_no_activity() {
        let mut engine = portal_painting_in_place(8);
        let body = encode::write_portal_body(&WritePortalBody {
            id: "p".to_string(),
            data: in_place_frame(8, 'a'),
        });
        let frames = dispatch_full(&mut engine, CMD_WRITE_PORTAL, 4, &body);
        assert_eq!(event_count(&frames, EVT_PORTAL_ACTIVITY), 0);
    }

    #[test]
    fn in_place_repaint_with_new_content_emits_activity() {
        // The case the cheap rule is blind to: a frame that repaints in
        // place — no scroll, cursor back where it started — but whose
        // content genuinely changed. This is how an Ink-style TUI
        // renders a finished response or a prompt replacing its input
        // box, and it must light up a background pane.
        let mut engine = portal_painting_in_place(8);
        let body = encode::write_portal_body(&WritePortalBody {
            id: "p".to_string(),
            data: in_place_frame(8, 'b'),
        });
        let frames = dispatch_full(&mut engine, CMD_WRITE_PORTAL, 4, &body);
        assert_eq!(event_count(&frames, EVT_PORTAL_ACTIVITY), 1);
        let act = first_event(&frames, EVT_PORTAL_ACTIVITY).unwrap();
        let mut r = Reader::new(&act.body);
        assert_eq!(r.string().unwrap(), "p");
    }

    #[test]
    fn damage_rule_is_rate_limited_per_portal() {
        // The damage rescan is O(rows x cols) per WritePortal, so it is
        // rate-limited (§8.10 permits dropping the fingerprint at
        // will). Inside the window an in-place repaint carrying new
        // content is not scanned and reports nothing; once the window
        // passes the same shape of repaint is seen again.
        //
        // The skipped round defers detection rather than losing it: the
        // suppressed write leaves the baseline alone, so the later scan
        // still diffs against the frame from before the skip.
        let interval = std::time::Duration::from_millis(25);
        let mut engine = portal_painting_in_place_with_limit(8, interval);

        let body = encode::write_portal_body(&WritePortalBody {
            id: "p".to_string(),
            data: in_place_frame(8, 'b'),
        });
        let frames = dispatch_full(&mut engine, CMD_WRITE_PORTAL, 4, &body);
        assert_eq!(
            event_count(&frames, EVT_PORTAL_ACTIVITY),
            0,
            "repaint inside the rate-limit window must not be scanned"
        );

        std::thread::sleep(interval * 3);
        let body = encode::write_portal_body(&WritePortalBody {
            id: "p".to_string(),
            data: in_place_frame(8, 'c'),
        });
        let frames = dispatch_full(&mut engine, CMD_WRITE_PORTAL, 5, &body);
        assert_eq!(
            event_count(&frames, EVT_PORTAL_ACTIVITY),
            1,
            "once the window passes the repaint must be seen"
        );
    }

    #[test]
    fn resize_between_repaints_emits_no_activity() {
        // A resize rewrites the whole grid. Reading that as new output
        // would fire activity on every relayout, so a fingerprint taken
        // at a different size is discarded rather than diffed.
        let mut engine = portal_painting_in_place(8);
        let resize = encode::update_size_body("p", 40, 12);
        assert_eq!(
            dispatch_one(&mut engine, CMD_UPDATE_SIZE, 4, &resize).frame_type,
            RSP_OK
        );
        let body = encode::write_portal_body(&WritePortalBody {
            id: "p".to_string(),
            data: in_place_frame(8, 'b'),
        });
        let frames = dispatch_full(&mut engine, CMD_WRITE_PORTAL, 5, &body);
        assert_eq!(event_count(&frames, EVT_PORTAL_ACTIVITY), 0);
    }

    #[test]
    fn focused_portal_scroll_emits_no_activity() {
        // The focused portal is suppressed — the client is looking at
        // it, so scrolling there is not "background" activity.
        let mut engine = PrtEngine::new();
        let create = encode::create_portal_body(&CreatePortalBody {
            id: "p".to_string(),
            size_w: 20,
            size_h: 3,
            origin_x: 0,
            origin_y: 0,
            anchor_mode: AnchorMode::Live,
            is_visible: true,
            draw_order: 0,
            flags: 0,
            scrollback_lines: 0,
        });
        assert_eq!(
            dispatch_one(&mut engine, CMD_CREATE_PORTAL, 1, &create).frame_type,
            RSP_OK
        );
        engine.state.focus = FocusKind::Portal("p".to_string());
        let body = encode::write_portal_body(&WritePortalBody {
            id: "p".to_string(),
            data: b"1\r\n2\r\n3\r\n4\r\n5\r\n".to_vec(),
        });
        let frames = dispatch_full(&mut engine, CMD_WRITE_PORTAL, 2, &body);
        assert_eq!(event_count(&frames, EVT_PORTAL_ACTIVITY), 0);
    }

    #[test]
    fn osc_0_fires_both_title_and_icon_name() {
        let mut engine = PrtEngine::new();
        let frames = create_and_write(&mut engine, "p", 10, 2, b"\x1b]0;hello world\x07");
        assert_eq!(event_count(&frames, EVT_TITLE_CHANGE), 1);
        assert_eq!(event_count(&frames, EVT_ICON_NAME_CHANGE), 1);
        let title = first_event(&frames, EVT_TITLE_CHANGE).unwrap();
        let mut r = Reader::new(&title.body);
        assert_eq!(r.string().unwrap(), "p");
        assert_eq!(r.string().unwrap(), "hello world");
    }

    #[test]
    fn osc_1_fires_only_icon_name() {
        let mut engine = PrtEngine::new();
        let frames = create_and_write(&mut engine, "p", 10, 2, b"\x1b]1;icon\x07");
        assert_eq!(event_count(&frames, EVT_TITLE_CHANGE), 0);
        assert_eq!(event_count(&frames, EVT_ICON_NAME_CHANGE), 1);
    }

    #[test]
    fn osc_2_fires_only_title() {
        let mut engine = PrtEngine::new();
        let frames = create_and_write(&mut engine, "p", 10, 2, b"\x1b]2;windowtitle\x07");
        assert_eq!(event_count(&frames, EVT_TITLE_CHANGE), 1);
        assert_eq!(event_count(&frames, EVT_ICON_NAME_CHANGE), 0);
        let t = first_event(&frames, EVT_TITLE_CHANGE).unwrap();
        let mut r = Reader::new(&t.body);
        assert_eq!(r.string().unwrap(), "p");
        assert_eq!(r.string().unwrap(), "windowtitle");
    }

    fn status_changes(frames: &[ParsedFrame]) -> Vec<(String, StatusOp)> {
        frames
            .iter()
            .filter(|f| f.frame_type == EVT_STATUS_CHANGE)
            .map(|f| prt_protocol::envelope::parse_status_change(&f.body).unwrap())
            .collect()
    }

    /// A `SetStatus` envelope as `vstatus` writes it: no probe, and the
    /// no-response sentinel, since nobody on the pane's side reads.
    fn set_status_envelope(op: &StatusOp) -> Vec<u8> {
        let mut frames = Vec::new();
        append_frame(&mut frames, CMD_SET_STATUS, REQ_ID_NO_RESPONSE, &encode::set_status_body(op));
        wrap_c2t_envelope(&frames)
    }

    #[test]
    fn set_status_inside_a_portal_surfaces_as_status_change_with_its_id() {
        let mut engine = PrtEngine::new();
        let set = StatusOp::Set {
            key: "claude.tool".into(),
            level: StatusLevel::Info,
            progress: None,
            text: "Bash: cargo test".into(),
        };
        let clear = StatusOp::Remove { key: "claude.".into(), prefix: true };
        let mut data = b"before ".to_vec();
        data.extend(set_status_envelope(&set));
        data.extend(set_status_envelope(&clear));
        let frames = create_and_write(&mut engine, "pane", 40, 4, &data);
        assert_eq!(
            status_changes(&frames),
            vec![("pane".to_string(), set), ("pane".to_string(), clear)]
        );
        // The sentinel holds inside the portal too: nothing came back
        // for the pane's own side to read as input.
        assert!(first_event(&frames, EVT_RAW_REPLY).is_none());
    }

    #[test]
    fn set_status_at_top_level_is_acknowledged_and_dropped() {
        let mut engine = PrtEngine::new();
        let op = StatusOp::Set {
            key: String::new(),
            level: StatusLevel::Warn,
            progress: Some(StatusProgress::Percent(5)),
            text: "x".into(),
        };
        let frames = dispatch_full(&mut engine, CMD_SET_STATUS, 7, &encode::set_status_body(&op));
        assert_eq!(frames[0].frame_type, RSP_OK);
        assert!(status_changes(&frames).is_empty());
        assert!(engine.own_status.is_empty());
    }

    #[test]
    fn osc_9_4_maps_onto_the_osc_progress_key() {
        let mut engine = PrtEngine::new();
        let frames = create_and_write(
            &mut engine,
            "p",
            10,
            2,
            b"\x1b]9;4;1;42\x07\x1b]9;4;2;250\x1b\\\x1b]9;4;3\x07\x1b]9;4;4;x\x07\x1b]9;4;0;0\x07",
        );
        let key = || STATUS_KEY_OSC_PROGRESS.to_string();
        let set = |level, progress| StatusOp::Set {
            key: key(),
            level,
            progress: Some(progress),
            text: String::new(),
        };
        let ops: Vec<_> = status_changes(&frames).into_iter().map(|(id, op)| {
            assert_eq!(id, "p");
            op
        }).collect();
        assert_eq!(
            ops,
            vec![
                set(StatusLevel::Info, StatusProgress::Percent(42)),
                set(StatusLevel::Error, StatusProgress::Percent(100)),
                set(StatusLevel::Info, StatusProgress::Indeterminate),
                set(StatusLevel::Warn, StatusProgress::Percent(0)),
                StatusOp::Remove { key: key(), prefix: false },
            ]
        );
    }

    #[test]
    fn osc_9_notification_and_unknown_progress_states_are_not_status() {
        let mut engine = PrtEngine::new();
        let frames =
            create_and_write(&mut engine, "p", 10, 2, b"\x1b]9;build done\x07\x1b]9;4;7;10\x07");
        assert!(status_changes(&frames).is_empty());
    }

    #[test]
    fn osc_7_fires_working_dir_change() {
        let mut engine = PrtEngine::new();
        let frames = create_and_write(
            &mut engine,
            "p",
            10,
            2,
            b"\x1b]7;file://host/home/user\x07",
        );
        assert_eq!(event_count(&frames, EVT_WORKING_DIR_CHANGE), 1);
        let cwd = first_event(&frames, EVT_WORKING_DIR_CHANGE).unwrap();
        let mut r = Reader::new(&cwd.body);
        assert_eq!(r.string().unwrap(), "p");
        assert_eq!(r.string().unwrap(), "file://host/home/user");
    }

    #[test]
    fn osc_52_set_decodes_base64_to_clipboard_op() {
        // `aGVsbG8=` is base64 for "hello".
        let mut engine = PrtEngine::new();
        let frames = create_and_write(
            &mut engine,
            "p",
            10,
            2,
            b"\x1b]52;c;aGVsbG8=\x07",
        );
        assert_eq!(event_count(&frames, EVT_CLIPBOARD_OP), 1);
        let ev = first_event(&frames, EVT_CLIPBOARD_OP).unwrap();
        let mut r = Reader::new(&ev.body);
        assert_eq!(r.string().unwrap(), "p");
        assert_eq!(r.u8().unwrap(), b'c');
        assert_eq!(r.u8().unwrap(), CLIPBOARD_SET);
        assert_eq!(r.bytes().unwrap(), b"hello");
    }

    #[test]
    fn osc_52_query_emits_clipboard_op_with_empty_data() {
        let mut engine = PrtEngine::new();
        let frames = create_and_write(&mut engine, "p", 10, 2, b"\x1b]52;c;?\x07");
        let ev = first_event(&frames, EVT_CLIPBOARD_OP).unwrap();
        let mut r = Reader::new(&ev.body);
        assert_eq!(r.string().unwrap(), "p");
        assert_eq!(r.u8().unwrap(), b'c');
        assert_eq!(r.u8().unwrap(), CLIPBOARD_QUERY);
        assert_eq!(r.bytes().unwrap(), b"");
    }

    #[test]
    fn dectcem_toggle_emits_cursor_visibility_change() {
        let mut engine = PrtEngine::new();
        // Default is visible; hide → visible=0.
        let frames = create_and_write(&mut engine, "p", 10, 2, b"\x1b[?25l");
        let ev = first_event(&frames, EVT_CURSOR_VISIBILITY_CHANGE).unwrap();
        let mut r = Reader::new(&ev.body);
        assert_eq!(r.string().unwrap(), "p");
        assert_eq!(r.u8().unwrap(), 0);

        // Show again → visible=1.
        let body = encode::write_portal_body(&WritePortalBody {
            id: "p".into(),
            data: b"\x1b[?25h".to_vec(),
        });
        let frames = dispatch_full(&mut engine, CMD_WRITE_PORTAL, 5, &body);
        let ev = first_event(&frames, EVT_CURSOR_VISIBILITY_CHANGE).unwrap();
        let mut r = Reader::new(&ev.body);
        let _ = r.string().unwrap();
        assert_eq!(r.u8().unwrap(), 1);
    }

    #[test]
    fn alt_screen_toggle_emits_buffer_mode_change() {
        let mut engine = PrtEngine::new();
        let frames = create_and_write(&mut engine, "p", 10, 4, b"\x1b[?1049h");
        let ev = first_event(&frames, EVT_BUFFER_MODE_CHANGE).unwrap();
        let mut r = Reader::new(&ev.body);
        assert_eq!(r.string().unwrap(), "p");
        assert_eq!(r.u8().unwrap(), 1);
    }

    #[test]
    fn mouse_mode_change_emits_event() {
        let mut engine = PrtEngine::new();
        // DECSET 1000 (PressRelease) + 1006 (SGR encoding) in one stream.
        let frames =
            create_and_write(&mut engine, "p", 10, 2, b"\x1b[?1000h\x1b[?1006h");
        // Coalesced: one event reflecting end state.
        assert_eq!(event_count(&frames, EVT_MOUSE_MODE_CHANGE), 1);
        let ev = first_event(&frames, EVT_MOUSE_MODE_CHANGE).unwrap();
        let mut r = Reader::new(&ev.body);
        assert_eq!(r.string().unwrap(), "p");
        assert_eq!(r.u8().unwrap(), 2); // protocol = normal/PressRelease
        assert_eq!(r.u8().unwrap(), 2); // encoding = SGR
        assert_eq!(r.u8().unwrap(), 0); // focus_events: vt100 doesn't track
    }

    #[test]
    fn dsr_cursor_query_yields_raw_reply() {
        let mut engine = PrtEngine::new();
        // "abc" advances cursor to col 3 (0-indexed); DSR returns
        // 1-indexed `\x1b[1;4R`.
        let frames = create_and_write(&mut engine, "p", 10, 2, b"abc\x1b[6n");
        let ev = first_event(&frames, EVT_RAW_REPLY).unwrap();
        let mut r = Reader::new(&ev.body);
        assert_eq!(r.string().unwrap(), "p");
        assert_eq!(r.bytes().unwrap(), b"\x1b[1;4R");
    }

    #[test]
    fn nested_write_portal_response_surfaces_as_raw_reply() {
        let mut engine = PrtEngine::new();
        let create = encode::create_portal_body(&CreatePortalBody {
            id: "outer".into(),
            size_w: 80,
            size_h: 24,
            origin_x: 0,
            origin_y: 0,
            anchor_mode: AnchorMode::Live,
            is_visible: true,
            draw_order: 0,
            flags: 0,
            scrollback_lines: 0,
        });
        assert_eq!(
            dispatch_one(&mut engine, CMD_CREATE_PORTAL, 1, &create).frame_type,
            RSP_OK
        );

        // Build an inner CreatePortal envelope; pack it into the
        // WritePortal data so that the engine routes it through
        // outer.children.
        let inner_body = encode::create_portal_body(&CreatePortalBody {
            id: "inner".into(),
            size_w: 40,
            size_h: 12,
            origin_x: 0,
            origin_y: 0,
            anchor_mode: AnchorMode::Live,
            is_visible: true,
            draw_order: 0,
            flags: 0,
            scrollback_lines: 0,
        });
        let mut inner_frames = Vec::new();
        append_frame(&mut inner_frames, CMD_CREATE_PORTAL, 42, &inner_body);
        let inner_envelope = wrap_c2t_envelope(&inner_frames);

        let body = encode::write_portal_body(&WritePortalBody {
            id: "outer".into(),
            data: inner_envelope,
        });
        let frames = dispatch_full(&mut engine, CMD_WRITE_PORTAL, 2, &body);

        // Outer Ok + RawReply containing the inner Ok response envelope.
        assert_eq!(frames[0].frame_type, RSP_OK);
        let raw = first_event(&frames, EVT_RAW_REPLY).unwrap();
        let mut r = Reader::new(&raw.body);
        assert_eq!(r.string().unwrap(), "outer");
        let inner_t2c = r.bytes().unwrap();

        // Decode the embedded inner-engine response envelope.
        let mut s = ApcStream::with_marker(*MARKER_T2C);
        let out = s.feed(inner_t2c);
        assert_eq!(out.payloads().count(), 1);
        let payload = out.payloads().next().unwrap();
        let mut r = Reader::new(payload);
        assert_eq!(r.u8().unwrap(), PROTOCOL_VERSION);
        let _len = r.u32().unwrap();
        let inner_ft = r.u8().unwrap();
        let inner_rid = r.u32().unwrap();
        assert_eq!(inner_ft, RSP_OK);
        assert_eq!(inner_rid, 42);

        // Sub-portal must live in outer.children.
        let outer = engine.state.current().content("outer").unwrap();
        assert!(outer.children.state.current().portals.contains_key("inner"));
    }

    #[test]
    fn idempotent_state_does_not_emit_spurious_events() {
        let mut engine = PrtEngine::new();
        // First write hides the cursor → 1 event.
        let frames = create_and_write(&mut engine, "p", 10, 2, b"\x1b[?25l");
        assert_eq!(event_count(&frames, EVT_CURSOR_VISIBILITY_CHANGE), 1);

        // Second write: hide again. Same end state → no event.
        let body = encode::write_portal_body(&WritePortalBody {
            id: "p".into(),
            data: b"\x1b[?25l".to_vec(),
        });
        let frames = dispatch_full(&mut engine, CMD_WRITE_PORTAL, 5, &body);
        assert_eq!(event_count(&frames, EVT_CURSOR_VISIBILITY_CHANGE), 0);
    }

    #[test]
    fn write_portal_failure_consumes_no_bytes() {
        // unknown_portal — atomically rejects, no callback events fire.
        let mut engine = PrtEngine::new();
        let body = encode::write_portal_body(&WritePortalBody {
            id: "ghost".into(),
            data: b"\x1b]2;hi\x07".to_vec(),
        });
        let frames = dispatch_full(&mut engine, CMD_WRITE_PORTAL, 1, &body);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].frame_type, RSP_ERR);
        assert_eq!(err_code(&frames[0].body), ERR_UNKNOWN_PORTAL);
    }

    // ---- Phase 4: line tracking, eviction, host-screen lifecycle ----

    fn make_create_body_full(
        id: &str,
        w: u32,
        h: u32,
        anchor: AnchorMode,
        origin_y: i32,
    ) -> Vec<u8> {
        encode::create_portal_body(&CreatePortalBody {
            id: id.to_string(),
            size_w: w,
            size_h: h,
            origin_x: 0,
            origin_y,
            anchor_mode: anchor,
            is_visible: true,
            draw_order: 0,
            flags: 0,
            scrollback_lines: 0,
        })
    }

    #[test]
    fn update_size_emits_resize_notify() {
        let mut engine = PrtEngine::new();
        let _ = dispatch_one(
            &mut engine,
            CMD_CREATE_PORTAL,
            1,
            &make_create_body("p", 80, 24),
        );
        let body = encode::update_size_body("p", 100, 30);
        let frames = dispatch_full(&mut engine, CMD_UPDATE_SIZE, 2, &body);

        assert_eq!(frames[0].frame_type, RSP_OK);
        assert_eq!(event_count(&frames, EVT_RESIZE_NOTIFY), 1);
        let ev = first_event(&frames, EVT_RESIZE_NOTIFY).unwrap();
        let mut r = Reader::new(&ev.body);
        assert_eq!(r.string().unwrap(), "p");
        assert_eq!(r.u32().unwrap(), 30); // rows
        assert_eq!(r.u32().unwrap(), 100); // cols
    }

    #[test]
    fn update_size_no_op_emits_no_event() {
        let mut engine = PrtEngine::new();
        let _ = dispatch_one(
            &mut engine,
            CMD_CREATE_PORTAL,
            1,
            &make_create_body("p", 80, 24),
        );
        let body = encode::update_size_body("p", 80, 24);
        let frames = dispatch_full(&mut engine, CMD_UPDATE_SIZE, 2, &body);
        assert_eq!(event_count(&frames, EVT_RESIZE_NOTIFY), 0);
    }

    #[test]
    fn host_ris_clears_portals_and_emits_eviction() {
        let mut engine = PrtEngine::new();
        for id in ["a", "b", "c"] {
            let _ = dispatch_one(
                &mut engine,
                CMD_CREATE_PORTAL,
                0,
                &make_create_body(id, 10, 10),
            );
        }
        // Feed RIS through the top-level engine: the scope reaction
        // rides along inside `process_pty_chunk_full`, where the
        // stream position of the reset is still known.
        let chunk = engine.process_pty_chunk_full(b"\x1bc");
        assert!(chunk.terminal_events.contains(&TerminalEvent::HardReset));
        engine.flush_pending_events();

        assert!(engine.state.current().portals.is_empty());
        let resp = engine.take_responses();
        let frames = decode_all_response_frames(&resp);
        assert_eq!(event_count(&frames, EVT_PORTAL_EVICTED), 3);
        for f in &frames {
            if f.frame_type == EVT_PORTAL_EVICTED {
                let mut r = Reader::new(&f.body);
                let _ = r.string().unwrap();
                assert_eq!(r.u8().unwrap(), EVICT_ERASE);
            }
        }
    }

    #[test]
    fn host_decstr_also_resets_scope() {
        let mut engine = PrtEngine::new();
        let _ = dispatch_one(
            &mut engine,
            CMD_CREATE_PORTAL,
            0,
            &make_create_body("p", 10, 10),
        );
        let chunk = engine.process_pty_chunk_full(b"\x1b[!p");
        assert!(chunk.terminal_events.contains(&TerminalEvent::SoftReset));
        assert!(engine.state.current().portals.is_empty());
    }

    #[test]
    fn host_2j_drops_live_and_live_region_scrollback_portals() {
        let mut engine = PrtEngine::new();
        // Live portal — always in the live region by definition.
        let _ = dispatch_one(
            &mut engine,
            CMD_CREATE_PORTAL,
            0,
            &make_create_body_full("live", 10, 10, AnchorMode::Live, 5),
        );
        // Scrollback portal anchored at line 0 (== top_of_live_screen
        // == 0 in this fresh engine), so it lies in the live region.
        let _ = dispatch_one(
            &mut engine,
            CMD_CREATE_PORTAL,
            0,
            &make_create_body_full("sb_live", 10, 10, AnchorMode::Scrollback, 0),
        );
        let _ = engine.process_pty_chunk_full(b"\x1b[2J");
        engine.flush_pending_events();

        assert!(engine.state.current().portals.is_empty());
        let resp = engine.take_responses();
        let frames = decode_all_response_frames(&resp);
        assert_eq!(event_count(&frames, EVT_PORTAL_EVICTED), 2);
    }

    #[test]
    fn host_3j_drops_scrollback_region_portals_only() {
        let mut engine = PrtEngine::new();
        // Move top_of_live_screen forward so we have a "scrollback
        // region" to anchor a portal in.
        let mut parser = vt100::Parser::new(24, 80, 1000);
        engine.after_vt100_process(&mut parser);
        parser.process(&b"\n".repeat(30));
        engine.after_vt100_process(&mut parser);
        let top = engine.top_of_live_screen();
        assert!(top > 0, "top_of_live_screen should have advanced");

        // Scrollback portal at line 0 is below top → in scrollback.
        let _ = dispatch_one(
            &mut engine,
            CMD_CREATE_PORTAL,
            0,
            &make_create_body_full("old", 10, 10, AnchorMode::Scrollback, -(top as i32)),
        );
        // Live portal is unaffected by 3J.
        let _ = dispatch_one(
            &mut engine,
            CMD_CREATE_PORTAL,
            0,
            &make_create_body_full("live", 10, 10, AnchorMode::Live, 0),
        );

        let _ = engine.process_pty_chunk_full(b"\x1b[3J");

        assert!(!engine.state.current().portals.contains_key("old"));
        assert!(engine.state.current().portals.contains_key("live"));
    }

    #[test]
    fn host_alt_swap_evicts_alt_set_on_return() {
        let mut engine = PrtEngine::new();
        let mut parser = vt100::Parser::new(24, 80, 1000);

        // Start on main; create one main portal.
        engine.after_vt100_process(&mut parser);
        let _ = dispatch_one(
            &mut engine,
            CMD_CREATE_PORTAL,
            0,
            &make_create_body("main_p", 10, 10),
        );

        // Enter alt screen.
        parser.process(b"\x1b[?1049h");
        engine.after_vt100_process(&mut parser);
        engine.flush_pending_events();
        assert!(engine.state.on_alt());
        // Main portal is suspended, not evicted: no events on entry.
        let resp = engine.take_responses();
        assert!(resp.is_empty(), "no events on alt entry");

        // Create a portal on the alt screen.
        let _ = dispatch_one(
            &mut engine,
            CMD_CREATE_PORTAL,
            0,
            &make_create_body("alt_p", 10, 10),
        );

        // Leave alt; alt portal should be evicted reason=2.
        parser.process(b"\x1b[?1049l");
        engine.after_vt100_process(&mut parser);
        engine.flush_pending_events();
        assert!(!engine.state.on_alt());
        // Main portal restored.
        assert!(engine.state.current().portals.contains_key("main_p"));

        let resp = engine.take_responses();
        let frames = decode_all_response_frames(&resp);
        let evicted: Vec<_> = frames
            .iter()
            .filter(|f| f.frame_type == EVT_PORTAL_EVICTED)
            .collect();
        assert_eq!(evicted.len(), 1);
        let mut r = Reader::new(&evicted[0].body);
        assert_eq!(r.string().unwrap(), "alt_p");
        assert_eq!(r.u8().unwrap(), EVICT_ALT_SWAP);
    }

    #[test]
    fn scrollback_portal_evicted_when_anchor_falls_off_history() {
        // Tiny scrollback ring so we can run past it.
        let mut engine = PrtEngine::new();
        let mut parser = vt100::Parser::new(2, 10, 5);

        // Pick up the parser's line origin, as the host does.
        engine.after_vt100_process(&mut parser);
        // Create a Scrollback portal at line 0 (current top == 0).
        let _ = dispatch_one(
            &mut engine,
            CMD_CREATE_PORTAL,
            0,
            &make_create_body_full("pin", 5, 5, AnchorMode::Scrollback, 0),
        );

        // Re-read the origin once per scroll so eviction runs against
        // each intermediate scrollback fill rather than one jump at the
        // end. Each row needs unique content so the saturation
        // detector's row-hash sees a change.
        for i in 0..20u8 {
            parser.process(format!("r{i}\r\n").as_bytes());
            engine.after_vt100_process(&mut parser);
        }
        engine.flush_pending_events();

        assert!(!engine.state.current().portals.contains_key("pin"));
        let resp = engine.take_responses();
        let frames = decode_all_response_frames(&resp);
        let ev = first_event(&frames, EVT_PORTAL_EVICTED).unwrap();
        let mut r = Reader::new(&ev.body);
        assert_eq!(r.string().unwrap(), "pin");
        assert_eq!(r.u8().unwrap(), EVICT_SCROLLBACK);
    }

    #[test]
    fn inside_portal_ris_wipes_sub_portals_and_emits_in_raw_reply() {
        // Outer portal + nested CreatePortal inside it.
        let mut engine = PrtEngine::new();
        let _ = dispatch_one(
            &mut engine,
            CMD_CREATE_PORTAL,
            1,
            &make_create_body("outer", 80, 24),
        );

        let inner_body = make_create_body("inner", 40, 12);
        let mut inner_frames = Vec::new();
        append_frame(&mut inner_frames, CMD_CREATE_PORTAL, 7, &inner_body);
        let inner_envelope = wrap_c2t_envelope(&inner_frames);
        let body = encode::write_portal_body(&WritePortalBody {
            id: "outer".into(),
            data: inner_envelope,
        });
        let _ = dispatch_full(&mut engine, CMD_WRITE_PORTAL, 2, &body);

        let outer = engine.state.current().content("outer").unwrap();
        assert!(outer.children.state.current().portals.contains_key("inner"));

        // Now feed RIS into the outer portal — sub-portals should die.
        let body = encode::write_portal_body(&WritePortalBody {
            id: "outer".into(),
            data: b"\x1bc".to_vec(),
        });
        let frames = dispatch_full(&mut engine, CMD_WRITE_PORTAL, 3, &body);

        // Outer's children scope is wiped.
        let outer = engine.state.current().content("outer").unwrap();
        assert!(outer.children.state.current().portals.is_empty());

        // Outer Ok + RawReply containing the inner-engine's t2c
        // envelope with the PortalEvicted event for "inner".
        assert_eq!(frames[0].frame_type, RSP_OK);
        let raw = first_event(&frames, EVT_RAW_REPLY).unwrap();
        let mut r = Reader::new(&raw.body);
        assert_eq!(r.string().unwrap(), "outer");
        let inner_t2c = r.bytes().unwrap();

        let mut s = ApcStream::with_marker(*MARKER_T2C);
        let out = s.feed(inner_t2c);
        let payload = out.payloads().next().expect("at least one envelope");
        let mut r = Reader::new(payload);
        assert_eq!(r.u8().unwrap(), PROTOCOL_VERSION);
        let _ = r.u32().unwrap();
        let inner_ft = r.u8().unwrap();
        assert_eq!(inner_ft, EVT_PORTAL_EVICTED);
        let _ = r.u32().unwrap(); // request_id (0 for events)
        let body_len = r.u32().unwrap() as usize;
        let inner_body = r.take(body_len).unwrap();
        let mut br = Reader::new(inner_body);
        assert_eq!(br.string().unwrap(), "inner");
        assert_eq!(br.u8().unwrap(), EVICT_ERASE);
    }

    #[test]
    fn line_origin_advances_with_history() {
        let mut engine = PrtEngine::new();
        let mut parser = vt100::Parser::new(2, 10, 100);
        engine.after_vt100_process(&mut parser);
        assert_eq!(engine.top_of_live_screen(), 0);
        // 5 newlines on a 2-row screen push 4 lines into history (the
        // last LF advances the cursor without yet scrolling the next).
        // The line origin advances by exactly that many.
        parser.process(&b"\n".repeat(5));
        engine.after_vt100_process(&mut parser);
        let top = engine.top_of_live_screen();
        assert!(top > 0 && top <= 5, "expected 1..=5 advance, got {top}");
    }

    #[test]
    fn line_origin_ignores_width_resize() {
        // Regression: a width shrink used to read as a phantom
        // scrollback eviction (probe-and-hash heuristic), shifting
        // every Scrollback portal anchor up one row per resize step.
        let mut engine = PrtEngine::new();
        let mut parser = vt100::Parser::new(10, 80, 100);
        parser.process(&b"line\r\n".repeat(15));
        engine.after_vt100_process(&mut parser);
        let top_before = engine.top_of_live_screen();

        parser.screen_mut().set_size(10, 60);
        parser.process(b"$ ");
        engine.after_vt100_process(&mut parser);
        assert_eq!(engine.top_of_live_screen(), top_before);
    }

    #[test]
    fn line_origin_follows_vertical_resize_roundtrip() {
        // xterm-style push/pull resize: a vertical shrink advances
        // top_of_live_screen by the pushed rows; growing back pulls
        // them out again, so a Scrollback portal stays glued to its
        // text line through the cycle.
        let mut engine = PrtEngine::new();
        let mut parser = vt100::Parser::new(10, 80, 100);
        parser.process(&b"line\r\n".repeat(15));
        engine.after_vt100_process(&mut parser);
        let top_before = engine.top_of_live_screen();

        parser.screen_mut().set_size(6, 80);
        engine.after_vt100_process(&mut parser);
        assert_eq!(engine.top_of_live_screen(), top_before + 4);

        parser.screen_mut().set_size(10, 80);
        engine.after_vt100_process(&mut parser);
        assert_eq!(engine.top_of_live_screen(), top_before);
    }

    // ---- Phase 7: focus chain resolution -----------------------------

    #[test]
    fn focus_chain_empty_when_host_focused() {
        let engine = PrtEngine::new();
        assert!(engine.state.focus_chain().is_empty());
    }

    #[test]
    fn focus_chain_with_top_level_portal_focus() {
        let mut engine = PrtEngine::new();
        let _ = dispatch_one(
            &mut engine,
            CMD_CREATE_PORTAL,
            1,
            &make_create_body("p", 10, 10),
        );
        let body = encode::set_focus_body(&FocusTarget::Portal("p".into()));
        assert_eq!(
            dispatch_one(&mut engine, CMD_SET_FOCUS, 2, &body).frame_type,
            RSP_OK
        );
        let chain = engine.state.focus_chain();
        assert_eq!(chain, vec!["p"]);
    }

    #[test]
    fn focus_chain_descends_through_nested_focus() {
        // Build host → outer portal "A", nested portal "X" inside A.
        let mut engine = PrtEngine::new();
        let _ = dispatch_one(
            &mut engine,
            CMD_CREATE_PORTAL,
            1,
            &make_create_body("A", 80, 24),
        );

        // Create "X" inside A via nested WritePortal.
        let inner_create = make_create_body("X", 40, 12);
        let mut inner_frames = Vec::new();
        append_frame(&mut inner_frames, CMD_CREATE_PORTAL, 7, &inner_create);
        let inner_envelope = wrap_c2t_envelope(&inner_frames);
        let body = encode::write_portal_body(&WritePortalBody {
            id: "A".into(),
            data: inner_envelope,
        });
        assert_eq!(
            dispatch_full(&mut engine, CMD_WRITE_PORTAL, 2, &body)[0].frame_type,
            RSP_OK
        );

        // Set host focus to A. From here `focus_chain` should descend
        // into A's children (whose own focus is still Host) and stop.
        let body = encode::set_focus_body(&FocusTarget::Portal("A".into()));
        assert_eq!(
            dispatch_one(&mut engine, CMD_SET_FOCUS, 3, &body).frame_type,
            RSP_OK
        );
        assert_eq!(engine.state.focus_chain(), vec!["A"]);

        // Now route X focus through A's scope as well: A.children focus
        // = Portal("X"). We can't easily SetFocus through the wire
        // without driving M3-side bytes, so poke the inner state
        // directly — focus_chain just walks scopes.
        engine
            .state
            .current_mut()
            .content_mut("A")
            .unwrap()
            .children
            .state
            .focus = FocusKind::Portal("X".into());
        assert_eq!(engine.state.focus_chain(), vec!["A", "X"]);
    }

    #[test]
    fn focus_chain_stops_at_dangling_portal_id() {
        let mut engine = PrtEngine::new();
        // Set focus to a portal that doesn't exist by hand-crafting
        // PrtState. (SetFocus would reject this with err_unknown_portal,
        // but the chain walker must still terminate gracefully.)
        engine.state.focus = FocusKind::Portal("ghost".into());
        assert_eq!(engine.state.focus_chain(), vec!["ghost"]);
    }

    // ---- Phase 10 (vge_in_portal): per-portal VGE plumbing -----------

    #[test]
    fn kitty_images_and_replies_are_local_to_the_writing_pane() {
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        use image::ImageEncoder;
        let mut png = Vec::new();
        image::codecs::png::PngEncoder::new(&mut png)
            .write_image(&[255; 4], 1, 1, image::ExtendedColorType::Rgba8)
            .unwrap();
        let mut engine = PrtEngine::new();
        for pane in ["left", "right"] {
            dispatch_one(&mut engine, CMD_CREATE_PORTAL, 1, &make_create_body(pane, 80, 24));
        }
        let body = encode::write_portal_body(&WritePortalBody {
            id: "left".into(),
            data: format!("hi\x1b_Ga=T,f=100,i=7,C=1;{}\x1b\\", STANDARD.encode(png)).into_bytes(),
        });
        let frames = dispatch_full(&mut engine, CMD_WRITE_PORTAL, 2, &body);
        let mut r = Reader::new(&first_event(&frames, EVT_RAW_REPLY).unwrap().body);
        assert_eq!(r.string().unwrap(), "left");
        assert_eq!(r.bytes().unwrap(), b"\x1b_Gi=7;OK\x1b\\");
        let panes = engine.state.current();
        let left = &panes.content("left").unwrap().vge.state;
        assert_eq!(left.elements().values().next().unwrap().origin_x, 2.);
        assert!(panes.content("right").unwrap().vge.state.shared.images.is_empty());
    }

    #[test]
    fn per_portal_vge_probe_surfaces_as_raw_reply() {
        // A program inside a portal sends an ESC_VGE Probe envelope.
        // The host's per-portal VGE engine processes it and the
        // ProbeResponse comes back as part of the portal's RawReply.
        use vge_protocol::frame::{
            CMD_PROBE as VGE_CMD_PROBE, MARKER_T2C as VGE_MARKER_T2C,
            RSP_PROBE as VGE_RSP_PROBE,
        };

        let mut engine = PrtEngine::new();
        let _ = dispatch_one(
            &mut engine,
            CMD_CREATE_PORTAL,
            1,
            &make_create_body("p", 80, 24),
        );

        // Build an ESC_VGE c2t envelope carrying a Probe frame, embed
        // it as the WritePortal payload.
        let mut vge_frames = Vec::new();
        vge_protocol::envelope::append_frame(&mut vge_frames, VGE_CMD_PROBE, 99, &[]);
        let vge_envelope = vge_protocol::envelope::wrap_c2t_envelope(&vge_frames);
        let body = encode::write_portal_body(&WritePortalBody {
            id: "p".into(),
            data: vge_envelope,
        });

        let frames = dispatch_full(&mut engine, CMD_WRITE_PORTAL, 2, &body);

        // PRT WritePortal Ok + a RawReply event carrying the VGE
        // ProbeResponse envelope.
        assert_eq!(frames[0].frame_type, RSP_OK);
        let raw = first_event(&frames, EVT_RAW_REPLY)
            .expect("expected RawReply containing the VGE response");
        let mut r = Reader::new(&raw.body);
        assert_eq!(r.string().unwrap(), "p");
        let inner_t2c = r.bytes().unwrap();

        // Decode the inner VGE response envelope (lowercase `vge`
        // marker for host-to-client).
        let mut s = vge_protocol::apc::ApcStream::with_marker(*VGE_MARKER_T2C);
        let out = s.feed(inner_t2c);
        assert_eq!(out.payloads.len(), 1, "expected one VGE response envelope");
        let payload = &out.payloads[0];
        let mut r = Reader::new(payload);
        let _version = r.u8().unwrap();
        let _payload_len = r.u32().unwrap();
        let frame_type = r.u8().unwrap();
        let request_id = r.u32().unwrap();
        assert_eq!(frame_type, VGE_RSP_PROBE);
        assert_eq!(request_id, 99);
    }

    #[test]
    fn per_portal_ses_probe_surfaces_as_raw_reply() {
        // A program inside a portal sends an ESC_SES Probe. The host's
        // per-portal SES engine answers — `in_session = false`, since a
        // portal is an inner program and not itself session-named — and
        // the `ses` response comes back inside the portal's RawReply.
        let mut engine = PrtEngine::new();
        let _ = dispatch_one(
            &mut engine,
            CMD_CREATE_PORTAL,
            1,
            &make_create_body("p", 80, 24),
        );

        let ses_envelope = ses_protocol::encode_command(&ses_protocol::Command::Probe, 7);
        let body = encode::write_portal_body(&WritePortalBody {
            id: "p".into(),
            data: ses_envelope,
        });
        let frames = dispatch_full(&mut engine, CMD_WRITE_PORTAL, 2, &body);

        assert_eq!(frames[0].frame_type, RSP_OK);
        let raw = first_event(&frames, EVT_RAW_REPLY)
            .expect("expected RawReply containing the SES response");
        let mut r = Reader::new(&raw.body);
        assert_eq!(r.string().unwrap(), "p");
        let inner = r.bytes().unwrap();

        let mut s =
            ses_protocol::apc::ApcStream::with_marker(*ses_protocol::MARKER_H2C);
        let out = s.feed(inner);
        assert_eq!(out.payloads.len(), 1, "expected one SES response envelope");
        let mut got = None;
        ses_protocol::for_each_frame(&out.payloads[0], |ft, rid, b| {
            assert_eq!(rid, 7);
            got = Some(ses_protocol::HostFrame::parse(ft, b).map_err(|_| 0u16)?);
            Ok(())
        })
        .unwrap();
        assert!(matches!(
            got,
            Some(ses_protocol::HostFrame::ProbeResponse {
                in_session: false,
                ..
            })
        ));
    }

    #[test]
    fn nested_dsr_query_through_two_portals_round_trips() {
        // Reproduces the user-reported vcat-over-vmux-over-vmux scenario.
        // Chain: outer host → portal "outer" → portal "inner" inside it.
        // The innermost program writes `\x1b[6n` (a few newlines first so
        // the cursor lands somewhere distinguishable).
        //
        // The outer engine should surface ONE RawReply event for "outer";
        // its body should itself be a PRT T2C envelope carrying a
        // RawReply event for "inner" whose body is the DSR cursor-position
        // reply bytes — the exact shape vmux+ssh+vmux chains require to
        // route the DSR back to the innermost program.
        let mut engine = PrtEngine::new();
        let _ = dispatch_one(
            &mut engine,
            CMD_CREATE_PORTAL,
            1,
            &make_create_body("outer", 80, 24),
        );

        // Inside "outer": create "inner", then write some newlines + DSR
        // into "inner". Wrap each command in a c2t envelope so the outer
        // engine extracts the same way an inner-vmux program would have
        // emitted them.
        let inner_create_body = make_create_body("inner", 40, 12);
        let inner_data = b"\n\n\x1b[6n";
        let inner_write_body = encode::write_portal_body(&WritePortalBody {
            id: "inner".into(),
            data: inner_data.to_vec(),
        });
        let mut inner_frames = Vec::new();
        append_frame(&mut inner_frames, CMD_CREATE_PORTAL, 7, &inner_create_body);
        append_frame(&mut inner_frames, CMD_WRITE_PORTAL, 8, &inner_write_body);
        let inner_envelope = wrap_c2t_envelope(&inner_frames);

        let outer_write_body = encode::write_portal_body(&WritePortalBody {
            id: "outer".into(),
            data: inner_envelope,
        });
        let frames = dispatch_full(&mut engine, CMD_WRITE_PORTAL, 2, &outer_write_body);

        // Outer side: a single RawReply for "outer".
        let raw = first_event(&frames, EVT_RAW_REPLY)
            .expect("outer engine should emit a RawReply event for outer");
        let mut r = Reader::new(&raw.body);
        assert_eq!(r.string().unwrap(), "outer");
        let inner_wire = r.bytes().unwrap();

        // The inner_wire bytes ARE the inner T2C envelope that vmux is
        // supposed to forward to the inner portal's PTY. Parse it as a
        // T2C envelope and check the inner RawReply.
        let mut inner_apc = ApcStream::with_marker(*MARKER_T2C);
        let out = inner_apc.feed(inner_wire);
        assert!(
            out.passthrough.is_empty(),
            "inner_wire should be a clean envelope, got {} bytes of passthrough",
            out.passthrough.len()
        );
        assert_eq!(out.payloads().count(), 1, "exactly one inner envelope");

        // The inner envelope's payload may carry multiple frames (the
        // RSP_OK that acknowledges the inner WritePortal, plus the
        // RawReply for "inner"). Walk all frames looking for the
        // RawReply.
        let inner_payload = out.payloads().next().unwrap();
        let mut r = Reader::new(inner_payload);
        let _version = r.u8().unwrap();
        let _payload_len = r.u32().unwrap();
        let mut found_dsr: Option<Vec<u8>> = None;
        while !r.at_end() {
            let ft = r.u8().unwrap();
            let _req_id = r.u32().unwrap();
            let body_len = r.u32().unwrap() as usize;
            let body = r.take(body_len).unwrap();
            if ft != EVT_RAW_REPLY {
                continue;
            }
            let mut br = Reader::new(body);
            let id = br.string().unwrap();
            if id != "inner" {
                continue;
            }
            found_dsr = Some(br.bytes().unwrap().to_vec());
            break;
        }
        let dsr_bytes =
            found_dsr.expect("no RawReply event for inner in the inner envelope");
        // Inner vt100 wrote two newlines first; cursor was at (0,0), now
        // at (2,0) in 0-indexed terms → DSR reports row 3, col 1.
        assert_eq!(
            dsr_bytes, b"\x1b[3;1R",
            "DSR reply for inner should be \"\\x1b[3;1R\" (row 3, col 1)"
        );
    }

    #[test]
    fn jump_activation_reaches_the_nested_portal_as_input() {
        let mut engine = PrtEngine::new();
        dispatch_one(
            &mut engine,
            CMD_CREATE_PORTAL,
            1,
            &make_create_body("outer", 80, 24),
        );
        let content = engine.state.current_mut().content_mut("outer").unwrap();
        dispatch_one(
            &mut content.children,
            CMD_CREATE_PORTAL,
            1,
            &make_create_body("inner", 40, 12),
        );
        let event = vge_protocol::jump::JumpActivated {
            element_id: "vmd.page".into(),
            revision: 42,
            url: "paper://file/17".into(),
            mode: vge_protocol::jump::ActivationMode::Context,
            position: vge_protocol::Point { x: 2.5, y: 3.25 },
        };
        let wire = event.envelope();
        assert!(engine.emit_input_for_path(&["outer".into(), "inner".into()], &wire));
        engine.flush_pending_events();
        let reply = engine.take_responses();
        let unwrap = |bytes: &[u8], id: &str| {
            let out = ApcStream::with_marker(*MARKER_T2C).feed(bytes);
            let mut reader = Reader::new(out.payloads().next().unwrap());
            reader.u8().unwrap();
            reader.u32().unwrap();
            assert_eq!(reader.u8().unwrap(), EVT_RAW_REPLY);
            assert_eq!(reader.u32().unwrap(), 0);
            let len = reader.u32().unwrap() as usize;
            let mut body = Reader::new(reader.take(len).unwrap());
            assert!(reader.at_end());
            assert_eq!(body.string().unwrap(), id);
            body.bytes().unwrap().to_vec()
        };
        assert_eq!(unwrap(&unwrap(&reply, "outer"), "inner"), wire);
    }

    /// `set_portal_auto_reply(false)` is what a session daemon uses
    /// while a renderer is attached: parse everything, answer nothing.
    /// It has to hold at every depth — a `vmux` inside a `vmux` is two
    /// levels of portal — and for portals created after the switch,
    /// which is the normal case (panes come and go).
    ///
    /// "Answer nothing" is specifically the two replies a portal owes
    /// the *program* inside it: VGE command responses and the DSR
    /// cursor report. Those arrive as bytes on that program's stdin,
    /// so a second copy is corruption. PRT's own frames are a
    /// conversation with the multiplexer client instead — parsed as
    /// frames, matched by request id — and keep flowing.
    #[test]
    fn portal_auto_reply_off_silences_every_depth() {
        use vge_protocol::frame::CMD_PROBE as VGE_CMD_PROBE;

        fn contains(haystack: &[u8], needle: &[u8]) -> bool {
            haystack.windows(needle.len()).any(|w| w == needle)
        }

        let mut vge_frames = Vec::new();
        vge_protocol::envelope::append_frame(&mut vge_frames, VGE_CMD_PROBE, 9, &[]);
        let probe = vge_protocol::envelope::wrap_c2t_envelope(&vge_frames);

        // A sub-portal one level down, the same probe inside it, and a
        // DSR at the outer level: both reply kinds, at both depths.
        let mut data = encode::build_envelope(&[(
            Command::CreatePortal(CreatePortalBody {
                id: "deep".into(),
                size_w: 40,
                size_h: 12,
                origin_x: 0,
                origin_y: 0,
                anchor_mode: AnchorMode::Live,
                is_visible: true,
                draw_order: 0,
                flags: 0,
                scrollback_lines: 0,
            }),
            1,
        )]);
        data.extend_from_slice(&encode::build_envelope(&[(
            Command::WritePortal(WritePortalBody {
                id: "deep".into(),
                data: probe,
            }),
            2,
        )]));
        data.extend_from_slice(b"\x1b[6n");

        /// Everything the engine sent back towards the inner program.
        fn reverse_bytes(frames: &[ParsedFrame]) -> Vec<u8> {
            match first_event(frames, EVT_RAW_REPLY) {
                Some(raw) => {
                    let mut r = Reader::new(&raw.body);
                    assert_eq!(r.string().unwrap(), "p");
                    r.bytes().unwrap().to_vec()
                }
                None => Vec::new(),
            }
        }

        // Portal created *after* the switch.
        let mut engine = PrtEngine::new();
        engine.set_portal_auto_reply(false);
        let silent = reverse_bytes(&create_and_write(&mut engine, "p", 80, 24, &data));
        assert!(
            !contains(&silent, b"\x1b_vge"),
            "a silenced engine answered a VGE command"
        );
        assert!(
            !contains(&silent, b"\x1b[1;1R"),
            "a silenced engine sent a cursor report"
        );

        // The same traffic with replies on, so the assertions above
        // are measuring the switch and not a write that went nowhere.
        let mut engine = PrtEngine::new();
        let talking = reverse_bytes(&create_and_write(&mut engine, "p", 80, 24, &data));
        assert!(
            contains(&talking, b"\x1b_vge"),
            "replies on: the nested portal should have answered the probe"
        );
        assert!(
            contains(&talking, b"\x1b[1;1R"),
            "replies on: the portal should have sent a cursor report"
        );
    }

    /// A relay portal (what a session daemon runs) must answer no VFT
    /// command — the transfer belongs to the terminal the bytes are
    /// forwarded to, which has the user's filesystem and file picker
    /// — and must still take the envelopes *out* of the byte stream,
    /// so the mirrored grid matches the one that terminal paints.
    #[test]
    fn vft_relay_answers_nothing_and_leaves_the_grid_clean() {
        fn probe_envelope() -> Vec<u8> {
            let mut frames = Vec::new();
            vft_protocol::envelope::append_frame(
                &mut frames,
                vft_protocol::frame::CMD_PROBE,
                5,
                &[],
            );
            vft_protocol::envelope::wrap_c2h_envelope(&frames)
        }

        let mut data = b"before".to_vec();
        data.extend_from_slice(&probe_envelope());
        data.extend_from_slice(b"after");

        let mut engine = PrtEngine::new();
        engine.set_vft_relay(true);
        let frames = create_and_write(&mut engine, "p", 80, 24, &data);
        assert!(
            first_event(&frames, EVT_RAW_REPLY).is_none(),
            "a relay answered a VFT command"
        );
        let screen = engine
            .state
            .current()
            .content("p")
            .unwrap()
            .vt
            .screen()
            .contents();
        assert_eq!(screen.trim_end(), "beforeafter");

        // Implementing it is still the default, and still works.
        let mut engine = PrtEngine::new();
        let frames = create_and_write(&mut engine, "p", 80, 24, &data);
        assert!(
            first_event(&frames, EVT_RAW_REPLY).is_some(),
            "a terminal should answer a VFT probe from inside a portal"
        );
    }

    /// Why a relay extracts rather than leaving the envelope for the
    /// vt100 to swallow, which is what §10 of the VFT spec assumes a
    /// non-implementing host can do. That holds for a probe, whose
    /// payload has no ESC in it. It does not hold for file bytes:
    /// §1.3 stuffing sends a literal ESC as `ESC ESC`, so a chunk
    /// containing the pair `ESC \` arrives as `ESC ESC \`, ends the
    /// APC string early in the parser, and spills the rest of the
    /// payload onto the grid as text.
    #[test]
    fn vft_relay_swallows_a_payload_the_vt100_would_have_spilled() {
        // A "file chunk" carrying the pair that breaks the APC scan.
        let mut envelope = b"\x1b_VFT".to_vec();
        envelope.extend_from_slice(b"\x1b\x1b\\FILEBYTES");
        envelope.extend_from_slice(b"\x1b\\");

        let mut bare = vt100::Parser::new(4, 40, 0);
        bare.process(&envelope);
        assert!(
            bare.screen().contents().contains("FILEBYTES"),
            "premise of this test: an unextracted payload reaches the grid"
        );

        let mut engine = PrtEngine::new();
        engine.set_vft_relay(true);
        let _ = create_and_write(&mut engine, "p", 80, 24, &envelope);
        let screen = engine
            .state
            .current()
            .content("p")
            .unwrap()
            .vt
            .screen()
            .contents();
        assert!(
            screen.trim().is_empty(),
            "relay let file bytes onto the mirrored grid: {screen:?}"
        );
    }

    #[test]
    fn per_portal_vge_does_not_double_reply_dsr() {
        // Inner program sends `\x1b[6n` which both the PRT apc and the
        // VGE apc observe. PRT must be the sole responder — VGE has
        // its auto_reply_dsr disabled at portal-creation time.
        // Expect exactly ONE `\x1b[<r>;<c>R` reply in the RawReply.
        let mut engine = PrtEngine::new();
        let _ = dispatch_one(
            &mut engine,
            CMD_CREATE_PORTAL,
            1,
            &make_create_body("p", 10, 2),
        );
        let body = encode::write_portal_body(&WritePortalBody {
            id: "p".into(),
            data: b"abc\x1b[6n".to_vec(),
        });
        let frames = dispatch_full(&mut engine, CMD_WRITE_PORTAL, 2, &body);

        let raw = first_event(&frames, EVT_RAW_REPLY).unwrap();
        let mut r = Reader::new(&raw.body);
        assert_eq!(r.string().unwrap(), "p");
        let data = r.bytes().unwrap();
        // Exactly one DSR reply, not two.
        assert_eq!(data, b"\x1b[1;4R");
    }

    // ---- VSS ordering inside a portal (BUGS.md §1.1) ----------------

    /// A snapshot envelope for a portal-sized screen showing `text`.
    fn portal_snapshot_envelope(rows: u16, cols: u16, text: &[u8]) -> Vec<u8> {
        let mut vt = vt100::Parser::new(rows, cols, 0);
        vt.process(text);
        let vge = crate::vge::VgeEngine::new((8, 16), 1.0);
        let prt = PrtEngine::new();
        vss_protocol::encode_snapshot(
            vss_protocol::frame::SNAPSHOT_VERSION,
            rows,
            cols,
            9,
            &vt.screen().binary_snapshot(),
            &vge.binary_snapshot(),
            &prt.binary_snapshot(),
            vss_protocol::frame::DEFAULT_MAX_FRAGMENT_BYTES,
        )
    }

    fn portal_screen(engine: &PrtEngine, id: &str) -> String {
        engine
            .state
            .current()
            .content(id)
            .unwrap()
            .vt
            .screen()
            .contents()
            .trim_end()
            .to_string()
    }

    /// The portal path had the *opposite* wrong ordering to the host
    /// one: it applied the restore before feeding the chunk's text to
    /// the portal's vt100, so text that preceded the snapshot was
    /// painted onto the screen that replaced it.
    #[test]
    fn portal_text_before_a_snapshot_does_not_land_on_the_restored_screen() {
        let mut engine = PrtEngine::new();
        let _ = dispatch_one(
            &mut engine,
            CMD_CREATE_PORTAL,
            1,
            &make_create_body("p", 20, 4),
        );
        let mut data = b"hello".to_vec();
        data.extend_from_slice(&portal_snapshot_envelope(4, 20, b"restored"));
        let body = encode::write_portal_body(&WritePortalBody {
            id: "p".into(),
            data,
        });
        let _ = dispatch_full(&mut engine, CMD_WRITE_PORTAL, 2, &body);

        assert_eq!(
            portal_screen(&engine, "p"),
            "restored",
            "text before the snapshot was painted on the restored screen"
        );
    }

    /// …and a sub-portal created after the snapshot belongs to the
    /// children engine the snapshot installed, not the one it replaced.
    #[test]
    fn portal_subportal_created_after_a_snapshot_survives_the_restore() {
        let mut engine = PrtEngine::new();
        let _ = dispatch_one(
            &mut engine,
            CMD_CREATE_PORTAL,
            1,
            &make_create_body("p", 20, 4),
        );

        let mut inner_frames = Vec::new();
        append_frame(&mut inner_frames, CMD_CREATE_PORTAL, 5, &make_create_body("c1", 5, 2));
        let mut data = portal_snapshot_envelope(4, 20, b"restored");
        data.extend_from_slice(&wrap_c2t_envelope(&inner_frames));
        let body = encode::write_portal_body(&WritePortalBody {
            id: "p".into(),
            data,
        });
        let _ = dispatch_full(&mut engine, CMD_WRITE_PORTAL, 2, &body);

        assert!(
            engine
                .state
                .current()
                .content("p")
                .unwrap()
                .children
                .state
                .current()
                .portals
                .contains_key("c1"),
            "the sub-portal created after the snapshot was wiped by it"
        );
    }

    /// Inside a portal PRT is the sole responder for both cursor
    /// queries, and each gets its own spelling back.
    #[test]
    fn portal_answers_dsr_and_decxcpr_separately() {
        let mut engine = PrtEngine::new();
        let _ = dispatch_one(
            &mut engine,
            CMD_CREATE_PORTAL,
            1,
            &make_create_body("p", 10, 2),
        );
        let body = encode::write_portal_body(&WritePortalBody {
            id: "p".into(),
            data: b"abc\x1b[6n\x1b[?6n".to_vec(),
        });
        let frames = dispatch_full(&mut engine, CMD_WRITE_PORTAL, 2, &body);

        let raw = first_event(&frames, EVT_RAW_REPLY).unwrap();
        let mut r = Reader::new(&raw.body);
        assert_eq!(r.string().unwrap(), "p");
        assert_eq!(r.bytes().unwrap(), b"\x1b[1;4R\x1b[?1;4R");
    }

    /// The queries PRT answers none of: a program inside a portal gets
    /// them from the portal's own VGE engine, whose `auto_reply_dsr`
    /// is off but whose `auto_reply_queries` is not. Without this the
    /// program blocks until its own DA1 timeout — in a pane, on every
    /// start.
    #[test]
    fn portal_answers_da1_and_decrqm() {
        let mut engine = PrtEngine::new();
        let _ = dispatch_one(
            &mut engine,
            CMD_CREATE_PORTAL,
            1,
            &make_create_body("p", 10, 2),
        );
        let body = encode::write_portal_body(&WritePortalBody {
            id: "p".into(),
            data: b"\x1b[?2004h\x1b[c\x1b[?2004$p".to_vec(),
        });
        let frames = dispatch_full(&mut engine, CMD_WRITE_PORTAL, 2, &body);

        let raw = first_event(&frames, EVT_RAW_REPLY).unwrap();
        let mut r = Reader::new(&raw.body);
        assert_eq!(r.string().unwrap(), "p");
        let data = r.bytes().unwrap();
        assert_eq!(
            data,
            [crate::query::DA1, b"\x1b[?2004;1$y"].concat(),
            "portal answered {:?}",
            String::from_utf8_lossy(data)
        );
    }

    /// A portal that isn't answering its inner programs at all — vsd
    /// with a renderer attached — must not answer these either, or the
    /// program gets two DA1 replies and reads the spare as keystrokes.
    #[test]
    fn silent_portal_answers_no_queries() {
        let mut engine = PrtEngine::new();
        engine.set_portal_auto_reply(false);
        let _ = dispatch_one(
            &mut engine,
            CMD_CREATE_PORTAL,
            1,
            &make_create_body("p", 10, 2),
        );
        let body = encode::write_portal_body(&WritePortalBody {
            id: "p".into(),
            data: b"\x1b[c\x1b[>q".to_vec(),
        });
        let frames = dispatch_full(&mut engine, CMD_WRITE_PORTAL, 2, &body);
        assert!(
            first_event(&frames, EVT_RAW_REPLY).is_none(),
            "a silent portal answered a query"
        );
    }

    // ---- §10 (vft-in-portal): per-portal VFT plumbing ----------------

    #[test]
    fn per_portal_vft_probe_surfaces_as_raw_reply() {
        // A program inside a portal sends an ESC_VFT Probe envelope.
        // The host's per-portal VFT engine processes it and the
        // ProbeResponse comes back as part of the portal's RawReply.
        use vft_protocol::frame::{
            CMD_PROBE as VFT_CMD_PROBE, MARKER_H2C as VFT_MARKER_H2C,
            RSP_PROBE as VFT_RSP_PROBE,
        };

        let mut engine = PrtEngine::new();
        let _ = dispatch_one(
            &mut engine,
            CMD_CREATE_PORTAL,
            1,
            &make_create_body("p", 80, 24),
        );

        let mut vft_frames = Vec::new();
        vft_protocol::envelope::append_frame(&mut vft_frames, VFT_CMD_PROBE, 77, &[]);
        let vft_envelope = vft_protocol::envelope::wrap_c2h_envelope(&vft_frames);
        let body = encode::write_portal_body(&WritePortalBody {
            id: "p".into(),
            data: vft_envelope,
        });

        let frames = dispatch_full(&mut engine, CMD_WRITE_PORTAL, 2, &body);

        assert_eq!(frames[0].frame_type, RSP_OK);
        let raw = first_event(&frames, EVT_RAW_REPLY)
            .expect("expected RawReply containing the VFT response");
        let mut r = Reader::new(&raw.body);
        assert_eq!(r.string().unwrap(), "p");
        let inner_h2c = r.bytes().unwrap();

        let mut s = vft_protocol::apc::ApcStream::with_marker(*VFT_MARKER_H2C);
        let out = s.feed(inner_h2c);
        assert_eq!(
            out.payloads.len(),
            1,
            "expected one VFT response envelope"
        );
        let payload = &out.payloads[0];
        let mut r = Reader::new(payload);
        let _version = r.u8().unwrap();
        let _payload_len = r.u32().unwrap();
        let frame_type = r.u8().unwrap();
        let request_id = r.u32().unwrap();
        assert_eq!(frame_type, VFT_RSP_PROBE);
        assert_eq!(request_id, 77);
    }

    #[test]
    fn inside_portal_ris_aborts_per_portal_vft_transfers() {
        // Bring up a per-portal VFT upload, then send `ESC c` inside
        // the portal. The portal's VFT engine should abort the
        // transfer and emit a TransferAborted event in the portal's
        // RawReply stream.
        use vft_protocol::command::{BeginUploadBody, Command as VftCommand};
        use vft_protocol::encode::build_envelope as vft_build_envelope;
        use vft_protocol::frame::{ABORT_HOST_RESET, EVT_TRANSFER_ABORTED, MARKER_H2C as VFT_MARKER_H2C};

        let mut engine = PrtEngine::new();
        let _ = dispatch_one(
            &mut engine,
            CMD_CREATE_PORTAL,
            1,
            &make_create_body("p", 80, 24),
        );

        // Use a temp path so the portal's VFT engine can actually
        // open the upload destination. We never fill it; the test
        // immediately resets.
        let tmp_path = std::env::temp_dir()
            .join(format!("vft-prt-test-{}", std::process::id()));
        let _ = std::fs::remove_file(&tmp_path);
        let begin = VftCommand::BeginUpload(BeginUploadBody {
            transfer_id: "t".into(),
            host_path: tmp_path.to_string_lossy().into_owned(),
            basename: "".into(),
            total_bytes: 100,
            flags: 0,
            mode: 0,
            mtime: 0,
        });
        let begin_env = vft_build_envelope(&[(begin, 1)]);
        let body = encode::write_portal_body(&WritePortalBody {
            id: "p".into(),
            data: begin_env,
        });
        let _ = dispatch_full(&mut engine, CMD_WRITE_PORTAL, 2, &body);

        // Now send `\x1b c` (RIS) inside the portal. Per spec §10
        // this aborts every transfer in the portal's VFT engine.
        let body = encode::write_portal_body(&WritePortalBody {
            id: "p".into(),
            data: b"\x1bc".to_vec(),
        });
        let frames = dispatch_full(&mut engine, CMD_WRITE_PORTAL, 3, &body);

        let raw = first_event(&frames, EVT_RAW_REPLY)
            .expect("expected RawReply with TransferAborted");
        let mut r = Reader::new(&raw.body);
        assert_eq!(r.string().unwrap(), "p");
        let inner_h2c = r.bytes().unwrap();
        let mut s = vft_protocol::apc::ApcStream::with_marker(*VFT_MARKER_H2C);
        let out = s.feed(inner_h2c);
        assert!(!out.payloads.is_empty(), "expected at least one VFT envelope");

        // Find the TransferAborted frame and verify its reason byte.
        let payload = &out.payloads[0];
        let mut r = Reader::new(payload);
        let _v = r.u8().unwrap();
        let _len = r.u32().unwrap();
        let mut saw_abort = false;
        while !r.at_end() {
            let frame_type = r.u8().unwrap();
            let _rid = r.u32().unwrap();
            let body_len = r.u32().unwrap() as usize;
            let body = r.take(body_len).unwrap();
            if frame_type == EVT_TRANSFER_ABORTED {
                let mut br = Reader::new(body);
                assert_eq!(br.string().unwrap(), "t");
                assert_eq!(br.u8().unwrap(), ABORT_HOST_RESET);
                saw_abort = true;
            }
        }
        assert!(saw_abort, "expected TransferAborted in the response");
        let _ = std::fs::remove_file(&tmp_path);
    }

    #[test]
    fn take_all_pending_image_deletes_empty_when_no_images() {
        let mut engine = PrtEngine::new();
        assert!(engine.take_all_pending_image_deletes().is_empty());

        // Even with portals (and sub-portals) that hold no images.
        let _ = dispatch_one(
            &mut engine,
            CMD_CREATE_PORTAL,
            1,
            &make_create_body("p", 10, 10),
        );
        let inner_create = make_create_body("inner", 5, 5);
        let mut inner_frames = Vec::new();
        append_frame(&mut inner_frames, CMD_CREATE_PORTAL, 7, &inner_create);
        let inner_envelope = wrap_c2t_envelope(&inner_frames);
        let body = encode::write_portal_body(&WritePortalBody {
            id: "p".into(),
            data: inner_envelope,
        });
        let _ = dispatch_full(&mut engine, CMD_WRITE_PORTAL, 2, &body);

        assert!(engine.take_all_pending_image_deletes().is_empty());
    }

    #[test]
    fn deleting_portal_drains_subtree_for_destroy() {
        // Build host → outer "A" → sub-portal "X". DeletePortal("A")
        // must walk the subtree, drain GPU IDs, and route them through
        // PrtEngine::pending_image_deletes for the renderer to free.
        // Without real renderer-assigned GpuImageIds (the host engine
        // assert non-empty contents, but we CAN assert the machinery
        // runs without panicking and yields a Vec on the next drain.
        let mut engine = PrtEngine::new();
        let _ = dispatch_one(
            &mut engine,
            CMD_CREATE_PORTAL,
            1,
            &make_create_body("A", 80, 24),
        );
        let inner_body = make_create_body("X", 40, 12);
        let mut inner_frames = Vec::new();
        append_frame(&mut inner_frames, CMD_CREATE_PORTAL, 7, &inner_body);
        let env = wrap_c2t_envelope(&inner_frames);
        let _ = dispatch_full(
            &mut engine,
            CMD_WRITE_PORTAL,
            2,
            &encode::write_portal_body(&WritePortalBody {
                id: "A".into(),
                data: env,
            }),
        );

        let body = encode::delete_portal_body("A");
        assert_eq!(
            dispatch_one(&mut engine, CMD_DELETE_PORTAL, 3, &body).frame_type,
            RSP_OK
        );
        assert!(engine.state.current().portals.is_empty());
        // Drain runs over the now-empty live tree; engine-level queue
        // was populated synchronously during DeletePortal but contains
        // only IDs from images that were actually allocated on the
        // GPU (none, in this test). Method must still return cleanly.
        let _ = engine.take_all_pending_image_deletes();
    }

    #[test]
    fn b64_decode_basic() {
        assert_eq!(b64_decode(b"aGVsbG8=").unwrap(), b"hello");
        assert_eq!(b64_decode(b"").unwrap(), b"");
        // Whitespace is tolerated.
        assert_eq!(b64_decode(b"aGVs\nbG8=").unwrap(), b"hello");
        // Garbage is not.
        assert!(b64_decode(b"!!!!").is_none());
    }

    // ---- Binary snapshot (VSS) round-trip tests --------------------

    #[test]
    fn binary_snapshot_empty_engine_round_trips() {
        let a = PrtEngine::new();
        let bytes1 = a.binary_snapshot();
        let mut b = PrtEngine::new();
        b.restore_from_binary_snapshot(&bytes1).expect("restore");
        let bytes2 = b.binary_snapshot();
        assert_eq!(bytes1, bytes2);
    }

    #[test]
    fn binary_snapshot_with_single_portal_round_trips() {
        let mut a = PrtEngine::new();
        dispatch_one(&mut a, CMD_CREATE_PORTAL, 1, &make_create_body("p1", 24, 8));
        // Have the portal render something so its vt100 has cells set.
        dispatch_one(
            &mut a,
            CMD_WRITE_PORTAL,
            2,
            &encode::write_portal_body(&WritePortalBody {
                id: "p1".into(),
                data: b"hello".to_vec(),
            }),
        );

        let bytes1 = a.binary_snapshot();
        let mut b = PrtEngine::new();
        b.restore_from_binary_snapshot(&bytes1).expect("restore");
        let bytes2 = b.binary_snapshot();
        assert_eq!(bytes1, bytes2);

        let view = &b.state.current().portals["p1"];
        assert!(matches!(view.anchor, PortalAnchor::Live { origin_y: 0 }));
        let portal = b.state.current().content("p1").unwrap();
        assert_eq!(portal.size_w, 24);
        assert_eq!(portal.size_h, 8);
        // vt100 state survived — first row contains "hello".
        let row0: String = (0..5)
            .filter_map(|c| portal.vt.screen().cell(0, c))
            .map(|c| c.contents().to_string())
            .collect();
        assert_eq!(row0, "hello");
    }

    #[test]
    fn binary_snapshot_with_nested_portal_round_trips() {
        let mut a = PrtEngine::new();
        dispatch_one(&mut a, CMD_CREATE_PORTAL, 1, &make_create_body("outer", 40, 12));
        // Inside the outer portal, drive a PRT command that creates a
        // sub-portal: wrap a CreatePortal frame in a PRT envelope and
        // ship it to the outer portal via WritePortal. The outer's
        // children PrtEngine picks it up.
        let mut inner_frames = Vec::new();
        append_frame(
            &mut inner_frames,
            CMD_CREATE_PORTAL,
            42,
            &make_create_body("inner", 10, 4),
        );
        let inner_env = wrap_c2t_envelope(&inner_frames);
        dispatch_one(
            &mut a,
            CMD_WRITE_PORTAL,
            2,
            &encode::write_portal_body(&WritePortalBody {
                id: "outer".into(),
                data: inner_env,
            }),
        );

        // Sanity: the outer portal has one child.
        assert!(
            a.state.current().content("outer").unwrap()
                .children
                .state
                .current()
                .portals
                .contains_key("inner")
        );

        let bytes1 = a.binary_snapshot();
        let mut b = PrtEngine::new();
        b.restore_from_binary_snapshot(&bytes1).expect("restore");
        let bytes2 = b.binary_snapshot();
        assert_eq!(bytes1, bytes2);

        // Nested structure survived.
        let outer = b.state.current().content("outer").unwrap();
        assert!(outer.children.state.current().portals.contains_key("inner"));
        let inner = outer.children.state.current().content("inner").unwrap();
        assert_eq!(inner.size_w, 10);
        assert_eq!(inner.size_h, 4);
    }

    #[test]
    fn snapshot_restore_keeps_scrollback_portals_on_their_rows() {
        // The line origin `PortalAnchor::Scrollback { anchor_line }`
        // is measured against rides in the vt100 fragment, not the PRT
        // one. Restoring the pair must put the portal back on the same
        // screen row it occupied in the source engine.
        let mut a = PrtEngine::new();
        let mut pa = vt100::Parser::new(24, 80, 1000);
        pa.process(&b"line\r\n".repeat(30));
        a.after_vt100_process(&mut pa);
        let top = a.top_of_live_screen();
        assert!(top > 0, "history should have scrolled");

        // Portal pinned 3 rows below the top of the live screen.
        let _ = dispatch_one(
            &mut a,
            CMD_CREATE_PORTAL,
            0,
            &make_create_body_full("sb", 10, 4, AnchorMode::Scrollback, 3),
        );
        let anchor = match a.state.current().portals["sb"].anchor {
            PortalAnchor::Scrollback { anchor_line } => anchor_line,
            _ => panic!("expected a Scrollback anchor"),
        };
        assert_eq!(anchor, top + 3);

        let vt_bytes = pa.screen().binary_snapshot();
        let prt_bytes = a.binary_snapshot();

        // Fresh, never-scrolled pair on the "renderer" side.
        let mut pb = vt100::Parser::new(24, 80, 1000);
        let mut b = PrtEngine::new();
        pb.screen_mut().restore_from_binary_snapshot(&vt_bytes).unwrap();
        b.restore_from_binary_snapshot(&prt_bytes).expect("restore");
        b.sync_top_of_live_screen(&pb);

        assert_eq!(b.top_of_live_screen(), top);
        let restored = match b.state.current().portals["sb"].anchor {
            PortalAnchor::Scrollback { anchor_line } => anchor_line,
            _ => panic!("expected a Scrollback anchor"),
        };
        // Same absolute line, and therefore the same rendered row.
        assert_eq!(restored, anchor);
        assert_eq!(restored - b.top_of_live_screen(), 3);
    }

    #[test]
    fn binary_snapshot_preserves_focus_and_cursor_style() {
        let mut a = PrtEngine::new();
        dispatch_one(&mut a, CMD_CREATE_PORTAL, 1, &make_create_body("p", 10, 4));
        // SetFocus → portal "p".
        a.state.focus = FocusKind::Portal("p".into());
        a.state.cursor_style = CursorStyle::Dim;
        let bytes1 = a.binary_snapshot();
        let mut b = PrtEngine::new();
        b.restore_from_binary_snapshot(&bytes1).unwrap();
        assert!(matches!(b.state.focus, FocusKind::Portal(ref id) if id == "p"));
        assert_eq!(b.state.cursor_style, CursorStyle::Dim);
    }

    #[test]
    fn binary_snapshot_version_mismatch_rejects() {
        let a = PrtEngine::new();
        let mut bytes = a.binary_snapshot();
        bytes[0] = 0xFF;
        bytes[1] = 0xFF;
        let mut b = PrtEngine::new();
        let err = b.restore_from_binary_snapshot(&bytes).unwrap_err();
        assert!(
            matches!(err, crate::prt::SnapshotError::KindVersionMismatch { .. }),
            "{err}"
        );
    }

    #[test]
    fn binary_snapshot_trailing_bytes_reject() {
        let a = PrtEngine::new();
        let mut bytes = a.binary_snapshot();
        bytes.push(0xAA);
        let mut b = PrtEngine::new();
        let err = b.restore_from_binary_snapshot(&bytes).unwrap_err();
        assert!(matches!(err, crate::prt::SnapshotError::TrailingBytes), "{err}");
    }

    #[test]
    fn emit_scroll_delta_top_level_queues_event_for_existing_portal() {
        let mut engine = PrtEngine::new();
        let create = encode::create_portal_body(&CreatePortalBody {
            id: "p".to_string(),
            size_w: 20,
            size_h: 4,
            origin_x: 0,
            origin_y: 0,
            anchor_mode: AnchorMode::Live,
            is_visible: true,
            draw_order: 0,
            flags: 0,
            scrollback_lines: 0,
        });
        assert_eq!(
            dispatch_one(&mut engine, CMD_CREATE_PORTAL, 1, &create).frame_type,
            RSP_OK
        );
        let _ = engine.take_responses();

        assert!(engine.emit_scroll_delta_for_path(&["p".to_string()], -3));
        engine.flush_pending_events();
        let frames = decode_all_response_frames(&engine.take_responses());
        let ev = first_event(&frames, EVT_PORTAL_SCROLL_DELTA).unwrap();
        let mut r = Reader::new(&ev.body);
        assert_eq!(r.string().unwrap(), "p");
        assert_eq!(r.i32().unwrap(), -3);
    }

    #[test]
    fn emit_scroll_delta_unknown_path_is_silent_noop() {
        let mut engine = PrtEngine::new();
        assert!(!engine.emit_scroll_delta_for_path(&["missing".to_string()], 1));
        engine.flush_pending_events();
        assert!(engine.take_responses().is_empty());
    }

    #[test]
    fn emit_scroll_set_top_level_queues_event_for_existing_portal() {
        let mut engine = PrtEngine::new();
        let create = encode::create_portal_body(&CreatePortalBody {
            id: "p".to_string(),
            size_w: 20,
            size_h: 4,
            origin_x: 0,
            origin_y: 0,
            anchor_mode: AnchorMode::Live,
            is_visible: true,
            draw_order: 0,
            flags: 0,
            scrollback_lines: 0,
        });
        assert_eq!(
            dispatch_one(&mut engine, CMD_CREATE_PORTAL, 1, &create).frame_type,
            RSP_OK
        );
        let _ = engine.take_responses();

        assert!(engine.emit_scroll_set_for_path(&["p".to_string()], ScrollTarget::Line(42)));
        engine.flush_pending_events();
        let frames = decode_all_response_frames(&engine.take_responses());
        let ev = first_event(&frames, EVT_PORTAL_SCROLL_SET).unwrap();
        assert_eq!(
            prt_protocol::envelope::parse_portal_scroll_set(&ev.body).unwrap(),
            ("p".to_string(), ScrollTarget::Line(42))
        );
    }

    #[test]
    fn emit_scroll_delta_nested_cascades_via_raw_reply() {
        // Build a two-level tree: top-level portal "outer", and inside
        // its sub-engine create "inner". Emitting a scroll delta for the
        // inner path must surface at the root as an EVT_RAW_REPLY whose
        // payload is a t2c envelope containing the scroll-delta event
        // for "inner".
        let mut engine = PrtEngine::new();
        let outer = encode::create_portal_body(&CreatePortalBody {
            id: "outer".to_string(),
            size_w: 40,
            size_h: 10,
            origin_x: 0,
            origin_y: 0,
            anchor_mode: AnchorMode::Live,
            is_visible: true,
            draw_order: 0,
            flags: 0,
            scrollback_lines: 0,
        });
        assert_eq!(
            dispatch_one(&mut engine, CMD_CREATE_PORTAL, 1, &outer).frame_type,
            RSP_OK
        );
        // Create "inner" inside "outer" by feeding a nested
        // CreatePortal embedded in a WritePortal payload.
        let inner = encode::create_portal_body(&CreatePortalBody {
            id: "inner".to_string(),
            size_w: 20,
            size_h: 4,
            origin_x: 0,
            origin_y: 0,
            anchor_mode: AnchorMode::Live,
            is_visible: true,
            draw_order: 0,
            flags: 0,
            scrollback_lines: 0,
        });
        let mut sub_frames = Vec::new();
        append_frame(&mut sub_frames, CMD_CREATE_PORTAL, 2, &inner);
        let nested_env = wrap_c2t_envelope(&sub_frames);
        let wp = encode::write_portal_body(&WritePortalBody {
            id: "outer".to_string(),
            data: nested_env,
        });
        let _ = dispatch_full(&mut engine, CMD_WRITE_PORTAL, 3, &wp);
        let _ = engine.take_responses();

        assert!(engine.emit_scroll_delta_for_path(
            &["outer".to_string(), "inner".to_string()],
            5,
        ));
        engine.flush_pending_events();
        let frames = decode_all_response_frames(&engine.take_responses());

        // At the root, the event surfaces wrapped as a RawReply addressed
        // to "outer" (the segment along the path).
        let raw = first_event(&frames, EVT_RAW_REPLY).unwrap();
        let mut r = Reader::new(&raw.body);
        assert_eq!(r.string().unwrap(), "outer");
        let inner_bytes = r.bytes().unwrap();
        let inner_frames = decode_all_response_frames(inner_bytes);
        let inner_ev = first_event(&inner_frames, EVT_PORTAL_SCROLL_DELTA).unwrap();
        let mut r2 = Reader::new(&inner_ev.body);
        assert_eq!(r2.string().unwrap(), "inner");
        assert_eq!(r2.i32().unwrap(), 5);
    }

    /// §5.4 — a portal command and the alt-screen swap that scopes it
    /// can arrive in the same read, and then only their order in the
    /// stream says which screen the portal belongs to.
    ///
    /// Regression: a nested `vmux` over ssh came up with its first tab
    /// dead. vmux writes `ESC[?1049h` and its opening `CreatePortal`
    /// back to back; locally those are two PTY reads, but a network
    /// hop coalesces them into one chunk. The engine used to dispatch
    /// every envelope in a chunk first and poll the vt100 for the
    /// swap afterwards, so the portal was filed on the main set and
    /// then parked there when the swap suspended it — invisible, and
    /// deaf to every later `WritePortal`, while a portal created any
    /// time after that first chunk worked fine.
    #[test]
    fn alt_screen_enter_coalesced_with_create_keeps_the_portal_live() {
        let mut engine = PrtEngine::new();
        let mut parser: vt100::Parser = vt100::Parser::new(24, 80, 100);

        let mut frames = Vec::new();
        append_frame(&mut frames, CMD_CREATE_PORTAL, 1, &make_create_body("p1", 40, 10));
        let mut chunk = b"\x1b[?1049h\x1b[?25l\x1b[2J\x1b[H".to_vec();
        chunk.extend_from_slice(&wrap_c2t_envelope(&frames));

        let out = engine.process_pty_chunk_full(&chunk);
        parser.process(&out.passthrough);
        engine.after_vt100_process(&mut parser);

        assert!(parser.screen().alternate_screen());
        assert!(engine.state.on_alt());
        assert!(
            engine.state.current().portals.contains_key("p1"),
            "portal created after the swap must live on the alt set"
        );
        // …and it is the alt set it lives on: leaving the alt screen
        // takes it away again.
        let out = engine.process_pty_chunk_full(b"\x1b[?1049l");
        parser.process(&out.passthrough);
        engine.after_vt100_process(&mut parser);
        assert!(!engine.state.current().portals.contains_key("p1"));
    }

    /// The mirror case: a portal created after the swap *back* to the
    /// main screen belongs to the main set, and must survive the
    /// alt-set eviction that same chunk triggers.
    #[test]
    fn alt_screen_leave_coalesced_with_create_keeps_the_portal_live() {
        let mut engine = PrtEngine::new();
        let mut parser: vt100::Parser = vt100::Parser::new(24, 80, 100);

        let out = engine.process_pty_chunk_full(b"\x1b[?1049h");
        parser.process(&out.passthrough);
        engine.after_vt100_process(&mut parser);
        let _ = dispatch_one(
            &mut engine,
            CMD_CREATE_PORTAL,
            1,
            &make_create_body("on_alt", 40, 10),
        );

        let mut frames = Vec::new();
        append_frame(&mut frames, CMD_CREATE_PORTAL, 2, &make_create_body("p1", 40, 10));
        let mut chunk = b"\x1b[?1049l".to_vec();
        chunk.extend_from_slice(&wrap_c2t_envelope(&frames));

        let out = engine.process_pty_chunk_full(&chunk);
        parser.process(&out.passthrough);
        engine.after_vt100_process(&mut parser);

        assert!(!parser.screen().alternate_screen());
        assert!(!engine.state.on_alt());
        assert!(engine.state.current().portals.contains_key("p1"));
        assert!(!engine.state.current().portals.contains_key("on_alt"));
    }

    /// The nested shape of the same bug, which is where it actually
    /// bit: a `vmux` inside a `vmux` over ssh. The inner client's
    /// startup burst — alt-screen enter, then its first
    /// `CreatePortal` — reaches the host as the payload of one
    /// `WritePortal`, so the sub-portal engine sees both in a single
    /// chunk. The sub-portal has to survive it and stay writable.
    #[test]
    fn sub_portal_created_after_alt_enter_in_one_write_stays_writable() {
        let mut engine = PrtEngine::new();
        let _ = dispatch_one(&mut engine, CMD_CREATE_PORTAL, 1, &make_create_body("pane", 80, 24));

        let mut inner_frames = Vec::new();
        append_frame(&mut inner_frames, CMD_CREATE_PORTAL, 1, &make_create_body("p1", 40, 10));
        let mut burst = b"\x1b[?1049h\x1b[?25l\x1b[2J\x1b[H".to_vec();
        burst.extend_from_slice(&wrap_c2t_envelope(&inner_frames));
        let body = encode::write_portal_body(&WritePortalBody {
            id: "pane".into(),
            data: burst,
        });
        assert_eq!(
            dispatch_one(&mut engine, CMD_WRITE_PORTAL, 2, &body).frame_type,
            RSP_OK
        );

        let pane = engine.state.current().content("pane").unwrap();
        assert!(pane.vt.screen().alternate_screen());
        assert!(
            pane.children.state.current().portals.contains_key("p1"),
            "sub-portal created after the swap must live on the pane's alt set"
        );

        // The client's next write to it must land, not bounce off a
        // portal the host parked on the suspended set.
        let mut inner_frames = Vec::new();
        append_frame(
            &mut inner_frames,
            CMD_WRITE_PORTAL,
            2,
            &encode::write_portal_body(&WritePortalBody {
                id: "p1".into(),
                data: b"hello".to_vec(),
            }),
        );
        let body = encode::write_portal_body(&WritePortalBody {
            id: "pane".into(),
            data: wrap_c2t_envelope(&inner_frames),
        });
        let _ = dispatch_one(&mut engine, CMD_WRITE_PORTAL, 3, &body);
        let pane = engine.state.current().content("pane").unwrap();
        let inner = pane.children.state.current().content("p1").unwrap();
        assert_eq!(inner.vt.screen().contents(), "hello");
    }

    /// The same ordering rule for the scope *wipes*: a portal created
    /// after an erase-display in the same chunk describes the screen
    /// that erase left behind, so it must not be culled by it.
    #[test]
    fn erase_display_does_not_cull_a_portal_created_after_it() {
        let mut engine = PrtEngine::new();
        let _ = dispatch_one(
            &mut engine,
            CMD_CREATE_PORTAL,
            1,
            &make_create_body("before", 10, 10),
        );

        let mut frames = Vec::new();
        append_frame(&mut frames, CMD_CREATE_PORTAL, 2, &make_create_body("after", 10, 10));
        let mut chunk = b"\x1b[2J".to_vec();
        chunk.extend_from_slice(&wrap_c2t_envelope(&frames));
        let _ = engine.process_pty_chunk_full(&chunk);

        assert!(!engine.state.current().portals.contains_key("before"));
        assert!(engine.state.current().portals.contains_key("after"));
    }
}
