# Runtime

Start a local client with `hc-tui --session <name>`, or connect remotely with
`hc-tui --remote <ssh-target> --session <name>` or
`hc-tui --remote docker://[user@]<container> --session <name>`. The remote
machine (or container's default `PATH`) needs `hc`. SSH targets use normal SSH
configuration; `docker://` targets spawn non-TTY `docker exec -i` via the user's
local `docker` CLI and active Docker context (no direct Docker Engine
socket/TCP access from `hc-tui`, and no shell wrapper). hc-tui does not store
credentials. At steady state `--remote` owns three child processes (`ssh` or
`docker exec`) per target: a dedicated plain-mode
`events.subscribe` stream (`Subscription`); one shared framed RPC `Client`
(`shared_rpc`) multiplexing the watcher's refreshes (`doc.get`,
`machine.list`, fallback `terminal.list`), layout and machine
`operations::Store` mutations and background `herdr.seen` label writes —
lazy, single-flight, rebuilt once when the wire dies; and one shared framed
`AttachConn` multiplexer carrying the active, observer and size-lease
terminal byte channels — opening with the first attach, shared by concurrent
opens, rebuilt once if it dies and closed with its last attach. Short-lived
`ssh` or `docker exec` children overlap transiently while a reconnect or a graceful close
replaces a wire; before `shared_rpc` the same wiring ran up to five children
because refreshes, actions and seen writes each held their own connection.
For SSH targets, all of these streams share one SSH login per target through hc-tui's own
control socket (`$XDG_RUNTIME_DIR/hc-tui-ssh`, typically
`/run/user/*/hc-tui-ssh`, created private): the OpenSSH control-master
daemon there persists for 10 minutes (`ControlPersist`) after the last
stream ends — it belongs to OpenSSH, is reused by hc-tui's children, and is
not itself an hc-tui child process. Docker targets have no shared login: each stream is its own `docker exec`.

The default prefix is Ctrl+B. `q` detaches, `w` opens workspace
navigation, `b` toggles the sidebar and `?` opens searchable keybind help.
Navigation uses the configured movement keys, Enter to select and Escape
to cancel. Herdr's configuration supplies the prefix, bindings, theme,
sidebar, tab bar and pane chrome. Ctrl+B then
Shift+R, or the mobile reload-config menu, rereads this client's herdr config.
Bindings, theme, chrome and allocated geometry update immediately. Invalid
sections keep their current values; valid siblings still reload. A malformed
or unreadable file keeps the current configuration and shows its diagnostic.
Manual sidebar width and agent ordering survive reload.

The focused terminal has the human-input connection (`Role::Active`). Unfocused
visible splits and up to 64 most recent off-tab tiled panes stay attached on
persistent `observe: false` standby sessions (`Role::Standby`), while read-only
worker previews (`peek`) use `Role::Observe` (`observe: true`). A standby pane
never sends human input (other than draining a physical key-up release from a
prior focus), positive focus, or automatic VT replies, and promotes or demotes
to/from `Role::Active` in place with zero `terminal.attach` round-trips. A
recovered attach uses `resumed` to avoid claiming fresh activity merely because
the transport recovered.

`[advanced] scrollback_limit_bytes` — Herdr's own key, default 10000000 —
is the VT budget for the focused pane and for every cached observer alike:
a cached tab must keep the history it left, so the two no longer differ.
libghostty prunes scrollback at page granularity, so a small cap still
retains at least two standard pages. Ten cached panes holding 5000 lines of
150-column coloured output each measure about 59 MiB of RSS; the 64-entry
off-tab LRU bounds the worst case. `[advanced] attach_history_lines` —
hc-tui's own key, default 5000, `0` for none, clamped at 50000 — is the
scrollback a *cold* attach asks the core to replay; a size-lease attach
always asks for none. Local and remote cold opens and reconnects request
history and live output on one ordered stream. A remote first paint can take
longer with a large history, but no second stream can replace a newer prompt
or input modes with an older snapshot.

A split or tab switch onto a cached pane promotes its persistent standby
session to `Role::Active` in place without opening a new attach or replaying
the screen: the live VT, scrollback, one-shot cursor/palette state and cell
render cache stay intact, while the outgoing pane demotes to `Role::Standby`
and sends `FOCUS(false)` when needed. Up to 64 off-tab standby panes stay live
in the LRU. Off-tab panes group DATA on a shared 100 ms clock, flushing
earlier at 64 KiB. No clock runs for an empty queue. Becoming visible consumes
the pending local batch before drawing when earlier events have landed.
On focus, the client first processes any earlier output already queued
for that terminal. This preserves the order of control frames and output
before encoding the first key or paste. A wire recovery after transport/stream loss, a changed terminal incarnation, or a
revisit after LRU eviction falls back to a cold attach with
`attach_history_lines`. A standby pane evicted past the LRU drops its attach
immediately — receiving zero background feeds while evicted.

Initial paints are staged atomically until the core's `?9001h/l` mode barrier
arrives (or the bounded fallback releases). A cold attach builds its replacement
VT offscreen so neither a newly opened pane nor a retained reconnect screen
streams historical scrollback lines or intermediate clears across the display,
and a core-prefixed warm screen repaint (`\x18\x1b[!p…`) buffers across chunk
boundaries before landing in the continued VT. While a cold history replay
(`history > 0`, leading `\x18\x1b[!p`) streams chunks, the paint gate scales
its byte budget with `scrollback_limit_bytes` (clamped between 4 MiB and
32 MiB). A recognized replay allows gaps of up to 2.5 s, bounded by 15 s
for history or 5 s for a screen-only replay. Other streams use the tighter
256 KiB / 200 ms fallback.

Each tiled pane has a local viewport and a separate program grid. On the
default path (`ui.auto_claim_size = false`), selecting a pane, tab or workspace
changes the view and the input destination. The program keeps its current grid
even when this client previously sized it and the local window changed while
the pane was hidden. A passive attach advertises the last known program grid
because hc 0.1.23 can choose a resumed viewer when nobody has taken control.
A focus click, hover or first wheel event over a passive mouse-reporting
pane stays local.
A subsequent click in the focused pane reaches the program as usual.
`ui.auto_claim_size = true` retains automatic takeover on local navigation.

A small local viewport follows the program cursor. A wide program keeps its
native column positions, so cursor-addressed output stays aligned. Copy mode
can pan to either edge and search the full line. You can scroll through a tall
program grid one row at a time, then continue into history. A scrolled view
stays on its pinned line as output arrives. Scrolling to the last row also
works when a program leaves its cursor above that row. Copy mode, selection,
links and image placement use the same local window into the program grid.

When the program grid differs from the pane, **Fit** appears in the tab
bar or mobile header (hc-tui only). It takes no space from the terminal.
If the tab bar is hidden, use **Fit terminal to pane** in the focused pane's
context menu. Typing or choosing Fit synchronizes `RESIZE`, delivers any
deferred `FOCUS(true)` and takes control of just that pane. A mismatch alone
does not identify another viewer. When the connected core confirms
ordered `size_control` on `terminal.attach`, incoming `SIZE_CONTROL` notices
drive grid resizes in place and authoritative leadership (`leads`) in exact
stream order (including same-size handoffs). Passive viewport changes do not
send `FACTS.size`. An owner reports the registered grid with its display facts.
Locally generated mode 2048 (`CSI 48;...t`) replies are suppressed because the core
emits geometry from the leader's display facts.

Each pane keeps a single cell buffer for its local view. The renderer
checks the rows the VT marks dirty against that buffer, including styles
and wide-character continuations. It updates only changed cells and checks
link targets independently. An identical repaint changes no cells. The host
terminal then receives the differences in the composed screen, including
chrome and overlays. The core still sends ordinary PTY bytes, so a program
that redraws everything can still generate traffic.

A PTY size takeover can cause the program to clear the screen and print
its transcript again. Before a real grid change, hc-tui records up to two
short text fragments near the live cursor. On a primary-screen rewind within
two seconds, the pane keeps displaying its current cells while the same VT
continues to process output, modes, queries and input. Once both fragments
reappear in order, the pane restores a pinned reading position or follows
the live cursor. It compares the updated rows against the existing buffer,
even if the row width changed. No queue of historical frames is kept.

The checkpoint applies only to local display. A blank or
short screen may have no usable text, and changing programs may replace it
entirely. Missing text releases the view after one second of silence or ten
seconds of continuous output. Alternate screens switch immediately. Ordinary
updates, including cursor visibility changes, do not wait for an idle timer.

Synchronized output (DECSET 2026) is honored per pane. The VT receives the
mode set immediately and the frame contents at the matching reset. A marker
split across chunks is recognized. The fallback for a missing reset is one
second or 2 MiB of text (16 MiB with Kitty graphics). Incoming remote chunks
can extend the timeout to four seconds. A new wire discards incomplete
frames from the old one.

Broken connections retain the inventory and last pane paint, with a
visible notice. Recovery has bounded backoff and waits for the complete first-paint mode
marker before encoding queued semantic input. Attach reply incarnation
facts are checked before replay. An ambiguous disconnected batch is rejected
as a whole with a notice. Already encoded bytes are tied to their original
attach generation. Held-key releases remain bound to the original
wire across workspace switches; they never move to a replacement terminal.
Live viewer controls and human input retain FIFO order under backpressure.
A separate source-style ledger releases forwarded presses on graceful detach,
even when later UI bindings consumed the same key. Detach drains accepted
input and releases before the actual transport write
fence and CLOSE. Failures and rejected input use visible source-style notices.

The event loop waits for input, protocol events or a one-shot pending-work
deadline. Redraws are coalesced at 16.67 ms. A clean client has no periodic
redraw timer. Input framing, output queues, parked attaches and closing
routes have explicit bounds; shutdown owns cancellation and task reaping.
The terminal guard restores raw mode, keyboard/mouse reporting and cursor
policy on normal exit and error paths.

Host queries are accepted only in their corresponding reply windows.
A passive viewer applies measured cell pitch locally for input and images.
It omits that pitch on attach and in display facts and filters unsolicited
mode 2048 geometry reports. Taking control sends the latest measured pitch
before the first resize, positive focus or human input. An unmeasured
fallback of 8x16 is used only locally. See [parity](parity.md) for
initial-paint facts that the tested core revisions cannot supply.

All automated real-core validation creates random `hctui-test-*` sessions
under temporary HOME/XDG directories. See [integration](integration.md) and
[the parity harness](../scripts/parity/README.md). It never discovers or
connects to an existing session.

Tiled panes hold geometry directly on their single `Active` or `Standby`
`observe: false` session without opening a duplicate background connection;
hidden persistent floating terminals (`floats`) keep dedicated silent
`Role::SizeLease` connections while hidden so their programs never collapse to
headless size, consuming output credit inside the attach actor without
allocating a VT. Each client tracks per-terminal PTY
size ownership automatically without configuration: locally created terminals
and terminals claimed through human input or `take control` resize seamlessly
on outer window resizes and sidebar drags while visible as long as no other
client changed their size, while terminals owned by another client (or opened
passively after startup, recovery, or remote layout updates) attach with
`resumed: true`, suppress standalone `FOCUS(true)`, and stay passive until the
user types or clicks to take control. A foreign size report drops local
ownership so an idle client never fights back on later window focus or resize.
When an active viewer detaches, the remaining viewers restore their size
automatically. If an authorized allocation change arrives during attach, the
requested size is synchronized before focus even when another viewer already
has that grid.
The active pane's core grid comes from inventory size events, a round trip
behind its resize requests. The pane keeps a list of the sizes it expects the
inventory to report: each resize request, and after an attach, the grid the
attach claimed or the reply carried. Every new inventory grid is a report, even
when the reply already showed it. A report that matches an entry settles that
entry and every earlier one, because the core applies requests in order and an
earlier report may never be published. The first match wins, so a drag that
returns to an earlier size waits for both reports. A repeated publication of the
same grid is not a new report. The size ownership warning shows only once the
list is empty. If a report never arrives, the list expires one second after the
last request it recorded. A retarget takes its starting inventory grid from the
current view, since the attach reply can arrive before the next publication.
A foreign grid is flagged at once when nothing is outstanding.

The default layout controls follow herdr: Ctrl+B then `c` creates a tab,
`v` splits right, `-` splits down, `h/j/k/l` focuses a neighbour, and
`H/J/K/L` swaps panes. `p/n` changes tabs, `1`–`9` selects a tab, `Tab`
cycles panes, `z` toggles zoom and `r` enters resize mode. In resize mode,
`h/j/k/l` or arrows adjust the split; Escape or Enter returns to normal.
`T` renames the tab, `P` renames the pane, `x` closes the pane and `X`
closes the tab. Closing the workspace's last tab asks for confirmation when
configured. Ctrl+G locks or unlocks keyboard passthrough. User bindings
replace defaults through the same herdr binding registry.

[Shared structure](layout.md) describes document ownership, CAS and adoption.
Live layout actions require an online inventory subscription. Missing core
methods or unknown owned document schemas produce a visible reason before
creation or close. Actions run on a bounded worker; only explicit CAS
conflicts retry. An ambiguous creation/write is never automatically replayed.

## Inline images (kitty graphics)

Inline kitty graphics are **auto-enabled by default**: when `[terminal] kitty_graphics` is unset, hc-tui shows the
images a pane's program draws with the kitty graphics protocol (such as `kitten icat` or an agent that renders
pictures) whenever the host terminal passes the startup capability probe, and silently falls back to text on
unsupported hosts. Set `[terminal] kitty_graphics = false` to disable inline images even on a supporting host, or
`= true` to require them and show a one-time notice when the host lacks support. The old
`[experimental] kitty_graphics` key remains an alias; when both are set, `[terminal]` wins. See
[parity](parity.md#known-differences).

How it works:

- The pane's VT (libghostty-vt) parses and stores the images. With the setting off, the VT stores none and answers
  an image query as a terminal without image support, so programs fall back to text.
- Each frame, hc-tui reads the visible placements of every pane in the tiled layout, crops them to the pane's content area and
  sends the host terminal the commands for what changed: an upload once per unique image (using `o=z` zlib compression
  when it shrinks payloads of 16 KiB or more), a placement when it moves or changes, and a placement delete when it
  scrolls out. Up to 16 off-screen images (64 MiB of decoded pixels) stay cached on the host so scrolling an image out
  and back reuses its upload without retransmitting pixels; identical re-uploads are deduplicated by a 256-bit pixel
  digest. A quiet screen sends nothing.
- The commands ride inside the frame's synchronized-output block, after the final cursor position, wrapped in cursor
  save and restore. A full clear of the host screen, for example after a resize, frees every uploaded image and
  sends them again, because some hosts keep stored images through a clear. When hc-tui exits, on an error or after a
  panic too, it frees them before it leaves the alternate screen, which does not free them.
- The host terminal draws the pixels, so it must support kitty graphics (for example Ghostty and kitty). At startup
  hc-tui probes for it: an APC `ESC_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA ESC\` goes out right before the primary device
  attributes canary of the capability query. A supporting host answers `ESC_Gi=31;OK ESC\` before its DA reply.
  Only after that positive reply does hc-tui emit any image commands; an unanswered or negative probe keeps every
  upload and placement off the host. The answer is accepted only inside that probe window, never as an APC arriving
  later. Under the automatic default, unsupported hosts degrade silently; when `terminal.kitty_graphics = true` is
  explicitly set and the probe says the host does not support graphics, a one-time notice says so. Host image ids
  start at 10000.
- The program's answer to an image command travels to the core as an automatic reply, like any other terminal
  answer, as `AUTOMATIC_INPUT`. When the core or the attach did not negotiate it, the image answer is dropped
  instead of being typed into the program as input; other answers still go out as ordinary input.
- `reload-config` applies the setting to the panes in the layout at once, including their existing VTs. Turning it off
  frees their images; turning it on affects pictures drawn from then on. An invalid `[terminal]` or `[experimental]`
  section keeps the running value.
- Popups, floating panes, peeks and size leases never draw images, so their programs get the answer of a terminal
  without image support whatever the setting says.
- A warm attach (switching back to a split whose VT stayed live) and the repaint an observer gets after a resize keep
  the images the program still shows, shown or only uploaded: hc-tui rewrites the core's screen replay so it erases
  without deleting them. A VT already on the alternate screen does not enter it again, which keeps mode 1049 set.
  When the replay resets the screen modes first (leave the alternate screen, repaint the primary one, enter the
  alternate screen again), that VT switches with `?47l`/`?47h` instead, resetting the pen and erasing the text but
  keeping the images, so a full-screen app's pictures survive a tab switch, whether the app entered the alternate
  screen with `?1049h`, `?1047h` or `?47h`. After the replay, modes 47 and 1047 are off and 1049 is on exactly when
  the alternate screen shows, as the core's replay means. An erase the program sends itself still clears its images.
- While a remote machine shows its "not connected" placeholder, its panes' images are hidden.
- Everything painted over the pane surface occludes the images behind it, as in herdr: popups, peeks and persistent
  floating panes including their one-cell drop shadow, menus, dialogs, help, settings, the update modal, the file
  preview, the machines popup, the mobile switcher, notices and notification toasts, the copy feedback card, the
  mode bar, the link-hover bar, selections, copy-mode search highlights and the copy cursor. The image keeps showing
  in the cells no overlay touches: each placement is split at cell boundaries into the rectangles left over, and
  every piece is placed separately with a matching source crop. When cropping one frame would add more than 32 extra
  pieces, every image the overlays touch is hidden whole for that frame instead, so the host encoder stays cheap;
  an image no overlay touches is never affected. Cropping and restoring reuse the upload — pixels are never
  retransmitted for an occlusion change alone. The file preview's own image is not cropped by its own modal, but
  overlays painted above the modal crop it like any other image.

Limits of this first version:

- **Direct uploads only.** A program that asks the terminal to read a file or shared memory (`t=f`, `t=t`, `t=s`)
  gets an error reply. The client never reads a file a pane program names. Panes of a remote machine show images the
  same way: the picture travels in the pane's output stream and your own terminal draws it.
- **No images inside popups.** A program running in a popup, peek or floating pane terminal never shows images at all:
  hc-tui composes popup terminals as cells only and collects placements only from the tiled panes. herdr 0.9.5 renders
  them through its `SurfaceGraphicsTarget::Popup` overlay channel; that is not implemented here.
- **No Unicode placeholders.** A placement made of placeholder cells stays blank.
- **No history for a late viewer.** The core keeps no pixels, so a client that attaches later does not see images
  drawn earlier, and each client shows only what it was attached for. With several viewers every one answers and
  draws on its own.
- **Memory.** Each pane's VT keeps up to 64 MiB of image data per screen (the primary and the alternate screen count
  separately), and a decoded PNG may not exceed 64 MiB. The limit does not cap the transient buffers: a chunked
  upload while it arrives (up to 16 MiB per command) and the base64 text hc-tui builds when it sends an image to the
  host. Cached observers keep their images too.
- **Sizes.** hc-tui always sends a placement with a size in whole cells (`c`, `r`), so an image smaller than one cell
  grows to a cell. A placement cropped at the top is cut by whole cell rows, which ignores a pixel height that is not
  a multiple of the cell height and the placement's `Y` offset. herdr 0.9.5 does the same.
- **Same-id placements.** The VT reports a program's anonymous and explicit placements of one image through one id
  space. hc-tui tells apart the ones that collide by their position; one that moves past a same-id sibling is placed
  again once.
- **Equal `z`.** libghostty yields placements in hash order of their image ids. hc-tui gives host ids in that order,
  so two overlapping placements with the same `z` can stack differently from the program's own image ids.
- **In-flight upload size.** libghostty-vt exposes no limit for the chunks of one upload while they accumulate, nor for
  the number of placements. The 64 MiB limit applies once an image is stored.
- Scrolling an image out of view frees its upload; scrolling back sends it again.

## Diagnostics snapshot

Set `HC_TUI_DIAG=<path>` when starting the client to make it explain itself.
Then `kill -USR1 <pid>` writes one JSON snapshot to `<path>`, and a run that
returns (detach, input closing or an error) writes a final snapshot before
exiting. Unset, the client installs no signal handler and touches no file.

```sh
HC_TUI_DIAG=/tmp/hc-tui-diag.json hc-tui --remote host-a
kill -USR1 "$(pgrep -f 'hc-tui --remote host-a')"
cat /tmp/hc-tui-diag.json
```

A snapshot is written to a temporary file beside `<path>` with mode 0600 and
renamed over it, so a reader never sees a partial file. A failed write is
dropped silently; diagnostics never change what the client shows. The writer
runs on its own thread, so a snapshot can still be taken while the loop is
busy or stuck. Pane counts are the loop's values at its last turn.

The snapshot has `schema` (currently 1), `uptime_ms`, and four sections:

- `loop.wakeups`: select-loop wakes by the arm that woke the loop, plus
  `total`. `none` counts channel-close wakes, which do no work.
- `loop.dirty_marks`: redraw requests raised while handling each wake kind.
- `loop.draws` and `loop.elided_draws`: frames written, and frames that
  matched the previous one and wrote nothing.
- `loop.projections` and `loop.cells_painted`: projection rebuilds and VT
  cells read when checking pane surfaces.
- `loop.cells_updated` counts the cells that actually changed in tiled
  pane buffers, independent of how many cells the VT marked dirty.
- `loop.terminal_writes` and `loop.terminal_bytes`: write calls and bytes
  sent to the host terminal by frames and host-mode control sequences. The
  one-off startup and restore sequences are not counted.
- `loop.stdin_reads` and `loop.stdin_empty_reads`: reads on the input
  stream, and those that delivered no bytes (end of input or a spurious
  wake).
- `panes.by_role`: `active` (1 when the focused pane has a target),
  `observer` (persistent observers), `size_lease` (size holders) and
  `popup` (popups, peeks, command overlays and persistent floats).
- `panes.attach_calls_in_flight`: `terminal.attach` requests sent on the
  shared attach connection and not yet answered.
- `panes.channels`: attach channels that are `live` (installed), `held`
  (reply received, install pending) and `dead` (closed by this client,
  waiting for the core's close).
- `endpoints`: one entry, `index` 0, with `transport` `local`, `remote` or `docker`.
- `connections`: one entry per connection kind, each with its `endpoint`
  index and `protocol` id (`events.subscribe` for `subscription`, `json-rpc`
  for `shared_rpc`, `terminal.attach` for `attach_mux`). They carry `reads`,
  `empty_reads` (reads that delivered no bytes, normally end of stream),
  `bytes_in`, `writes`, `bytes_out`, `connects` (established connections) and
  `reconnects` (establishments after the first).

The snapshot holds counters, gauges and protocol ids only. It has no terminal
text, titles, working directories, paths, host names, SSH or Docker container
targets, labels or user names. Endpoints are keyed by index and transport kind,
never by the `--remote` target. A test runs a session whose fixtures contain
those strings and checks that none of them reach the file.

Not counted: dedicated attach connections opened outside the shared attach
connection, and connections made over injected test transports.
