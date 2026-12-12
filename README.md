# Veter

![Veter running vmux with a breakout game, an SSH session using vcat/vsend, a Neovim pane, and a VGE spinner demo](assets/screenshot.png)

Veter (Russian: *ветер*, "wind") is a GUI terminal emulator built around a family of custom protocols that all ride a single PTY:

- **PRT** — Portal Extension. Carves the terminal grid into recursive sub-terminals (multiplexer panes, PiP log views, scrollback-anchored snapshots). See [`doc/portal-extension.md`](doc/portal-extension.md).
- **VGE** — Vector Graphics Extension. Vector primitives, text, and images rendered directly inside the terminal grid. See [`doc/vector-graphics-extension.md`](doc/vector-graphics-extension.md).
- **VFT** — File Transfer Extension. Move file bytes between a client running in the terminal and the host, in either direction, over the same PTY. *(WIP, v0.)* See [`doc/file-transfer-extension.md`](doc/file-transfer-extension.md).
- **VSS + SES** — Session layer. `vsd` keeps a session alive across renderer disconnects (SSH survivability), shipping its state as a VSS binary snapshot on attach; SES is the small `vmux` ↔ `vsd` control channel. See [`doc/session-manager.md`](doc/session-manager.md) and [`doc/session-extension.md`](doc/session-extension.md).

Every protocol is framed as APC envelopes (`ESC _ … ESC \`) so they pass cleanly through pipes, `script(1)`, and other terminal tooling.

## Kitty PNG support

Veter accepts direct PNG transfers over the [Kitty graphics protocol](https://sw.kovidgoyal.net/kitty/graphics-protocol/) in the main terminal and in vmux panes. To try image previews with Codex CLI 0.177.3, launch it with `TERM_PROGRAM=kitty codex` inside Veter. This sets the terminal hint for that invocation only.

- Send `a=T,t=d,f=100` to display a PNG at the cursor. Split base64 data into chunks of up to 4096 characters using `m=1` and finish with `m=0`.
- Use `c` and `r` for the size in cells and `C=1` to leave the cursor in place.
- Upload with `a=t,i=…` and place later with `a=p,i=…`. Reuse a nonzero placement ID (`p`) to move it. Delete placements with `a=d,d=i,i=…` or release the image too with `d=I`.
- Completed images survive session restore. File and shared-memory transfers, raw pixel uploads, animation and Unicode placeholder placements are unsupported.

## Tools

| Crate | Purpose |
|---|---|
| `veter` | The GUI terminal (winit + glutin + femtovg + parley + swash). |
| `veter-host` | GUI-free host engines (vt100 + PRT + VGE + VFT + SES + VSS) shared by the `veter` GUI and the `vsd` daemon. |
| `vmux` | Terminal multiplexer that runs *inside* `veter`, using PRT for panes and VGE for chrome. Default prefix `Ctrl+Space`. |
| `vcat` | Display images inside a VGE-aware terminal. |
| `vplay` | Interactive image and video viewer for VGE-aware terminals. |
| `vdraw` | Interactive block-diagram editor; draws with VGE, stores `.excalidraw` documents. |
| `vfm` | File browser with picture previews: ranger-style column navigation and a Dolphin-style thumbnail icon grid for the current directory, plus copy/move/delete/rename, in-app previews, and config-driven file opening (`~/.config/vfm/config.toml`; pictures open in `vplay`, markdown in `vmd`). |
| `vmd` | Markdown viewer: headings drawn at their real size, code on recessed plates, tables, pictures inline, plus search, an outline jump, link following and text zoom. |
| `vsend`, `vrecv` | Upload a local file to / pull a host-side file back from a VFT-aware terminal. |
| `vsd` | Persistent session daemon — holds session state across renderer disconnects. |
| `vssh` | SSH wrapper that keeps the veter tools fresh on remote hosts. |
| `vproto` | Speak VGE/PRT/SES from a script: JSON commands in, JSON responses out. `vproto schema` prints the command shapes. |
| `vstatus` | Set the status shown for the pane it runs in — text, a level, progress — from a script or hook; `vstatus claude-hook` shows what a Claude Code session is doing. |
| `vplace` | Place an image into a pane from outside its foreground program, anchored to a marker line that doubles as the caption. |
| `vge-protocol`, `prt-protocol`, `vft-protocol`, `ses-protocol`, `vss-protocol` | Pure wire-format crates — APC parser, codec, encoders. No state, no rendering. |
| `vge-render` | Shared client-side image-rendering + raw-TTY / probe helpers (used by `vcat`, `vplay`, `vdraw`, `vfm`, `vmd`). |
| `vge-ui` | Shared client-side widget toolkit: accent theme, chrome paths, line editor, filterable picker, modal builders, key/mouse input parsing (used by `vmux`, `vfm`, `vmd`). |
| `vt100` | Vendored fork of the `vt100` parser (adds `clear_scrollback`, resize helpers, scrollback-line tracking, and binary snapshot/restore). |
| `breakout`, `spinner` | VGE demos. |

## Build

Cargo workspace, edition 2024 (the vendored `vt100` fork stays on 2021).

```sh
cargo build --release
cargo run -p veter
```

## Install

```sh
make install      # veter + vcat, vplay, vdraw, vfm, vmd, vmux, vproto, vsend, vrecv, vsd, vssh, vstatus to $PREFIX/bin (default ~/.local) plus a desktop entry
make uninstall
```

Override `PREFIX=...` to retarget. `make install-remote-<arch>` cross-compiles a musl build and installs it to `$REMOTE`.

## Configure

`$XDG_CONFIG_HOME/veter/config.toml` (falling back to `~/.config/veter/config.toml`), read once at startup — every setting optional. `assets/config.toml` is a commented copy of every key.

A `[theme]` name sets the whole look — the ANSI-16 grid, the terminal's fore/background and cursor, the accents veter publishes to in-terminal tools, and its own overlay chrome:

```toml
[theme]
name = "tokyonight-storm"   # or -day; catppuccin-mocha or -latte;
                            # gruvbox-dark; nord; veter
```

Any other name is looked up as `themes/<name>.toml` beside the config, so any published scheme drops in without a rebuild; a file needs only `ansi`, `background` and `foreground`, and the rest is derived. Individual keys under `[theme]` override the named scheme, and `[search]` overrides what the resolved theme implies for the search panel.

`make install` writes the config only when there isn't one, so your edits survive re-installs; `make reset-config` overwrites it with the current skeleton, keeping a timestamped backup. Worth running after a schema change — a config naming a section veter no longer reads fails silently.

Because veter publishes its palette into the reserved `host.*` VGE style namespace and reports it in the PRT probe, `vmux`, `vfm` and `vmd` pick the theme up too — their pane chrome and modals are drawn in the terminal's own surfaces rather than a built-in dark set.

## Tests

```sh
cargo test                  # whole workspace
cargo test -p prt-protocol  # one crate
```
