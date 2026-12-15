# rexterm

rexterm is WezTerm (from the ykawa/wezterm fork, with floating panes) with a native
Rex domain. Rex sessions show as native WezTerm tabs,
splits and popups, locally and through an SSH shell, as a replacement for tmux.

This directory holds what the GUI build does not: the launcher, the Lua
configuration, and the host helpers.

| Path | Use |
| --- | --- |
| `bin/wezterm-rex` | The launcher. It opens an ordinary shell with the Rex profile. |
| `bin/tm` | The session chooser and attachment (`tm`, `tm NAME`). `rex-attach` is the same program. |
| `bin/rex-agent-status`, `bin/rex-agent-shell` | Show agent status in tabs and run selected commands in the task panel. |
| `bin/imgcat`, `bin/wezterm-audio` | Kitty images and OSC 7377 audio. |
| `config/` | The WezTerm profile (`wezterm-rex.lua`) and the Rex workflow modules. `config/rex/server.lua` is the companion that the Rex server loads. |
| `scripts/package` | Makes `rexterm-linux-x86_64.tar.gz` from a build. |

## Running a local program

Run `bin/wezterm-rex -e PROGRAM ARG ...` to launch a program directly.
By default the RexTerm profile keeps local panes visible when the process
exits in less than 200 ms. Set `config.quick_exit_hold_ms = 0` to disable
this or choose another threshold in milliseconds. After that interval
your normal exit policy applies. The Rex server owns remote block lifetimes.

## Tabs and sessions

Hold the left mouse button on a tab and drag it left or right. The tab
moves as you cross its neighbors, keeping its panes and splits together.
Rex remembers the order when you detach and reattach. A click without
dragging still selects the tab.

Press **Ctrl-Space**, **Ctrl-A**, then **t** to open the session chooser.
After 600 ms without input or heavy output in the visible panes, RexTerm
starts reading one hidden screen at a time. Occasional small updates such
as a clock can continue. Three output updates or more than 1 KiB in 600 ms
in any visible pane pause new reads. It keeps the chooser list, screens from hidden
tabs, and up to three other sessions in memory. Recent sessions take priority.
For unvisited sessions with up to 16 panes, RexTerm loads the active tab's
screens without claiming the panes or keeping a live output stream open.

While idle, the GUI prepares up to eight rows of a hidden screen per frame
using the normal glyph atlas and line cache. It skips the live cursor and
rechecks the row content and layout when you switch. The renderer copies
changed rows under the terminal lock and releases it before shaping text.
The session chooser wakes when its local picker exits. Background layout
requests release the switch lock while waiting for the server.

A switch can display the cached layout before Rex replies. The displayed
text may briefly be out of date. RexTerm verifies the session, reconciles
its layout and sends queued input to confirmed panes. A cache miss uses
the normal attach path. Detaching clears the cache.

## Agent tasks

The Codex status hook updates the tab without rewriting shell commands.
With the companion dotfiles installed, ask Codex to run
`$rex-task cargo test --locked` to put that command in the bottom-right
panel. The tile stays available while a running or retained task exists.
Other commands keep using the regular Codex shell. Claude Code keeps its
automatic command wrapper.

The skill invokes `~/dotfiles/bin/rex-agent-shell --codex 'cargo test --locked'`.
Rex executes the command on the server host outside the Codex tool sandbox.
Use it only for commands you want to run there.

## Reading scrollback

When you scroll up, pane zoom and font changes keep the middle line in
view. If a long line wraps differently, RexTerm follows the character near
the center. At either end of history it uses the nearest available view.
At the live prompt the terminal continues to follow output. Full-screen
applications control their own redraws.

In copy mode, bells and agent status notifications leave your selection
and reading position alone. You can still use **n** and **N** to move
between search matches.

## Uploads and downloads

In a Rex pane, paste an image or files with **Ctrl-Shift-V**, or drop
files onto the window. The bottom-right **↑** bar counts bytes across
the batch. It stops at 99% until Rex confirms the upload and pastes the
paths. **↑ Uploaded** stays visible for three seconds, including for
small images that finish between frames.

Run `rex-download FILE...` in a Rex pane. The right side of the tab bar
shows progress as each file arrives. The pointer changes to a hand over
**Done**. Click it within 20 seconds to
reveal the saved files in COSMIC Files or your desktop file manager.
If file selection is unavailable, the containing folder opens instead.
The same button appears after **Ctrl-S** in an image preview.

## Image previews

**Ctrl-click** an image path or a file link such as Codex’s “Viewed image”.
With **Ctrl-Shift-X**, choosing a link opens it even if Shift is still
held. In copy mode select the image path or hyperlink label and press
**o** or **O**. Both leave any editor in another pane alone.
A local `imgcat` popup shows the image and its dimensions. **Esc** or **q** closes it. **Ctrl-S** saves the
original to the desktop’s `/tmp` using the same naming rules as `rex-download`.

In a Rex session, including over SSH, the popup reads the file from the
session host into memory. The host needs no image tools. Previewing files
up to 64 MiB works with PNG, JPEG, GIF, WebP, BMP, TIFF and ICO paths.
To avoid sending image pixels until you click, run
`imgcat --on-demand path/to/image.png` on the host with the file.
The link reserves the image's rows. Keep the file available until you open
it. Set `REX_IMAGE_MODE=on-demand` for file links or `REX_IMAGE_MODE=off`
for blank space. RexTerm passes these settings to new Rex shells.
The setting affects the bundled imgcat. Programs that send raw Kitty
graphics still transmit those bytes.

Ctrl-click a localhost web URL in a Rex pane to open a tunnel and launch
the URL locally. The first choice is the same port. When it is busy,
RexTerm opens a free local port instead.

## Input and output

[Rex pane input](../mux/src/rex.rs) queues key and paste events on
[`/api/control`](../wezterm-rex/src/transport.rs). The GUI can continue
without waiting for each reply. This connection also carries other control
requests. Each pane has a [separate binary output stream](../wezterm-rex/src/actor.rs)
on `/api/data`. SSH can carry both connections over the same network link.

RexTerm sends queued control requests in order and flushes up to 32 at
once. It combines adjacent pointer motion and absolute resize events for
the same target. Clicks, keys and pastes keep their order. The public
[Rex control protocol](https://www.superlogical.com/rex/docs/reference/api)
uses JSON. Binary messages carry output.

[Network readers](../wezterm-rex/src/stream.rs) can read ahead by four
batches per pane while the [terminal parser](../term/src/terminal.rs)
works. Each batch contains up to 32 immediately available messages and
64 KiB. When the queue fills, the reader waits. Reconnect counts only
consumed bytes. Scrollback restoration runs independently using libghostty.

A [local shell](../mux/src/lib.rs) rotates four reusable 64 KiB buffers
between the PTY reader and parser. On Unix a short read goes straight to
the parser. During sustained output the reader briefly checks for more
bytes, with a 3 ms gathering budget. Idle reads block.

Set `WEZTERM_REX_TIMING=1` to log Rex snapshot times and output batches.
For each MiB of continuous output, `parser_stage` measures wall time inside
the parser stage, including terminal lock waits, divided by elapsed time.
It does not measure CPU utilization or display latency.

## Build

The GitHub workflow `.github/workflows/rexterm.yml` builds Linux x86-64 on Ubuntu
24.04 (glibc 2.39 or later), and publishes the bundle as the `continuous` release.

To build by hand, you need the packages of `get-deps`, Rust 1.99, and Zig 0.17
(`ZIG=/path/to/zig`, for `ghostty-vt`):

```
cargo build --locked --release -p wezterm-gui -p wezterm
rex/scripts/package target/release dist
```

## Install

The client negotiates API 10 through 46. The tested Linux x86-64 build is
Rex `1.0.2-snapshot.3281` (API 46). In a client-only archive, run
`scripts/fetch-rex-server` to download that build, verify the pinned SHA-256
and install it under `runtime-rex/bin/rex`. You can also supply `rex` on PATH.
Existing server processes continue running their own version until restarted.
Start `bin/wezterm-rex`, then run `tm` in its shell, or
`ssh HOST` and `tm` on a host with `tm`, `config/rex/server.lua` and `rex`.
