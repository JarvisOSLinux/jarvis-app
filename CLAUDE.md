# CLAUDE.md — jarvisos-app

## What This Is

Desktop UI for the JARVIS daemon. ChatGPT-style chat interface built with
Rust + Tauri 2 + HTML/CSS/JS. Connects to the JARVIS Python daemon over a
bidirectional IPC channel using newline-delimited JSON — a Unix socket on
Linux/macOS, loopback TCP plus a token handshake on Windows.

## Role in the JARVIS Ecosystem

jarvisos-app is the graphical alternative to Project-JARVIS's Textual TUI.
Both connect to the same daemon over the same IPC protocol. The TUI is the
primary workspace; the Tauri app is for desktop Linux users who prefer a GUI.

## Tech Stack

- Rust + Tauri 2 (native backend, WebKitGTK frontend on Linux)
- HTML/CSS/JS (no framework, no bundler)
- serde / serde_json for JSON IPC and Tauri command payloads
- WebKitGTK 4.1 (Linux), WebView2 (Windows), WKWebView (macOS)

## Architecture

```
src-tauri/
├── src/
│   ├── main.rs       Tauri entry point
│   ├── lib.rs        #[tauri::command] handlers + IPC poll thread
│   ├── ipc.rs        IPC client with auto-reconnect (background thread)
│   └── widgets.rs    Widget manifest discovery (bundled + installed scopes)
├── resources/
│   ├── wake_chime.wav      Bundled default wake-word sound (one-time override)
│   └── widgets/
│       └── wake-word-orb/  Bundled widget: #16 reimplemented on #18
├── capabilities/
│   ├── default.json  Main window: core:default, dialog:default, ...
│   └── widget.json   Widget windows (`widget-*`): core:event:allow-listen only
├── Cargo.toml
├── tauri.conf.json   Window config, withGlobalTauri: true, bundle.resources
└── build.rs          tauri-build

src/                  One UI for this app and for `jarvis web` in a browser
├── index.html        App shell (header, chat-view, input-bar)
├── styles.css        Dark navy + cyan theme, phone layout under 700px
├── transport.js      Tauri or the gateway's WebSocket, same invoke/listen
├── commands.js       The TUI's slash commands + completion (pure; node loads it)
└── main.js           IPC event listeners, message rendering

tests/
├── commands.test.js  `node --test tests/*.test.js` (CI runs all of them)
├── transport.test.js The browser transport against a stand-in WebSocket: which closes reconnect
└── allow_for_chat.test.js  The browser's "Allow for this chat" message

python/
├── ipc_server.py          Async Unix socket server (daemon side)
└── main_integration.py    Integration guide for wiring into JARVIS daemon
```

### IPC Protocol

Socket: `<data_dir>/jarvis.sock`, mirroring the daemon's per-OS data_dir
(Linux `~/.local/share/jarvis`, macOS `~/Library/Application Support/jarvis`,
Windows `%LOCALAPPDATA%\jarvis`). Override with `JARVIS_SOCKET` env var.
Newline-delimited JSON.

On Windows there is no Unix socket: the daemon publishes an ephemeral
loopback-TCP port in `<socket>.port` and a per-startup auth token in
`<socket>.token`, and the app must send that token as the connection's
first line or the daemon rejects the peer (`connect_tcp_with_token` in
`src-tauri/src/ipc.rs` — portable and round-tripped by tests on every
platform, not just compiled for Windows).

**Client -> Daemon**: `message` (`attachments`: upload ids, when it has
                      some), `upload_chunk`, `upload_cancel`,
                      `start_listening`, `stop_listening`,
                      `stop_stream`, `confirmation_response`, `ping`,
                      `list_sessions`, `create_session`, `switch_session`,
                      `rename_session`, `delete_session`,
                      `get_settings`, `set_setting`, `list_providers`,
                      `add_provider`, `edit_provider`, `remove_provider`,
                      `move_provider`, `list_clients`, `shutdown_request`,
                      `get_status` (the daemon's health check; the Tauri
                      command is `get_health`, since this app's own
                      `get_status` reports the connection),
                      `list_work`, `stop`, `stop_all`, `stop_task`
                      (Project-JARVIS#270), `password_response` /
                      `password_cancel` (the sudo password popup), and
                      `hello` (sent first on every connection: label
                      `jarvis-app`, subscribing to `activity`, `action`,
                      `user_message`, `password_request` and
                      `password_request_done`)
**Daemon -> Client**: `state`, `response` (streaming; `comment: true` marks
                      a sentence of what JARVIS is about to do, after which
                      the state stays busy; `command: true` a slash command's
                      reply, drawn as written), `upload_done`, `upload_error`,
                      `wake_word_detected`,
                      `confirmation_request`, `error`, `session_list`,
                      `session_switched` (`session: null` once the
                      current session is deleted), `session_error`,
                      `config_updated`, `config_error`, `settings`,
                      `provider_list`, `provider_error`, `client_list`,
                      `DAEMON_SHUTDOWN`, and the Project-JARVIS#267 additions:
                      `activity` and `action` (pushed, since this app
                      subscribes), `status` and `work` (replies), and
                      `user_message` (what the user said on another screen,
                      in the TUI or aloud; drawn like a typed message, with
                      `attachments: [{name, kind, size}]` as chips), and
                      `password_request` / `password_request_done` (below)

The full protocol is Project-JARVIS's `docs/gui-protocol.md`. A message type
this app does not know is ignored (`IpcEvent::Ignored`), not raised as an
error: `main.js` shows every error as an alert, and the protocol grows.

Session CRUD (`Project-JARVIS`'s `jarvis/runtime/io.py`) is a thin wrapper
over the existing `SessionManager` (`new_session`/`list`/`switch`/`rename`/
`delete`) -- no separate storage on the GUI socket side. `switch_session`
returns the session plus its history as `{role, content, timestamp}` messages
(a comment marked `comment: true`) and its action blocks as `role: "action"`
messages, so a client can render the chat as it looked live
(`restoreSessionMessages`; a block still running stays open for its live end).
Session mutations (create/switch/rename/delete) broadcast to every connected
GUI client, since there's one shared "current session" pointer on the
daemon; `list_sessions` and errors reply to the requester only.

States: `idle`, `woken`, `capturing`, `listening`, `processing`, `speaking`, `offline`.
`woken`/`capturing`/`processing`/`speaking` come from the daemon's formal
voice/response state machine (`Project-JARVIS`#141); `listening` is the
separate manual mic-toggle state; `offline` is client-side only (never sent
by the daemon). The daemon's `state` message can also carry a `meta` object
(currently just a discard reason) -- not yet consumed here.

### One UI for the app and the browser

`src/` is also the page Project-JARVIS's `jarvis web` gateway serves to
phones over Tailscale: Project-JARVIS keeps a pinned copy in
`jarvis/server/web/` (`scripts/sync-web-ui.sh` there copies it from a
jarvis-app checkout and records the commit and file hashes, and a test fails
on a hand edit). So a UI change is made here, once, and synced there.

In a browser the page connects again after a dropped connection, waiting 1 s
and doubling to 15 s, and after the gateway's 4010 (JARVIS is not running, did
not answer, or closed the connection: a restart looks like that). The other
4000-range codes end the session on purpose (refused, idle, unsafe settings):
the page stops and says to reload. `JarvisTransport.endsSession(code)` is that
rule, used by `main.js` too; before 2026-12-30 a 4010 also ended the session,
so a page stayed "Offline" across every JARVIS restart.

`transport.js` is the only difference between the two: inside Tauri it hands
`invoke`/`listen` to `window.__TAURI__`; in a browser it maps the same
commands to socket messages over the gateway's WebSocket and turns replies
into the same events with the same payloads (`get_status`, the connection
check, is answered locally). `main.js` reads `JarvisTransport.kind`:
- `body.desktop` or `body.web`; controls marked `desktop-only` (widgets,
  the wake-sound file picker, the socket path, "quit this app", shutting
  JARVIS down) are hidden in a browser, where the gateway refuses them anyway.
- the desktop user is the owner (`can-approve`, `can-manage`); a browser
  takes its role from the gateway's `gateway` frame. The owner's phone is
  this app (jarvis-app#40): settings, providers, Approve All and the wake
  word. A guest neither approves, manages sessions, nor switches the host's
  session.
- Approve All sends the ids the panel shows (`approve_all_confirmations
  {ids}`), so a request that came in after the list was drawn is not
  approved blind; the gateway refuses it without them.

Stop (Project-JARVIS#270): the ■ button stops JARVIS's work in the session
(lit while it works), Stop all in the ⏱ panel also ends the running tasks,
and each running task there has its own Stop. The daemon answers each with
an `ack` whose `for` names the request; only a stop's reply is shown, so a
confirmation decided does not add a line. Errors show in a banner above the
input instead of an alert.

### Slash commands and attachments

`commands.js` lists the TUI's slash commands (Project-JARVIS
`slash_command_catalog()`: same names, same order; its
`tests/test_web_ui_commands.py` fails on drift) with the completer the TUI
uses: a popup above the input while the line is a bare `/token`, Tab
completes and cycles, ↑/↓ and Enter pick, Esc closes it. `needs` hides a
suggestion from a page without `can-approve`, `can-manage` or `desktop`.
`sendMessage` echoes every line (a `--key` value as `••••`; such a line never
goes to JARVIS as a message) and runs a `where: 'app'` command from
`COMMAND_HANDLERS`; the rest go to JARVIS as a message, and its reply
(`command: true`) is drawn pre-formatted. `/export` writes
`jarvis_data_dir()/transcripts/<name>.md` (`export_transcript`, a basename
only) or downloads in a browser; `/quit` is `quit_app`, never
`shutdown_request`.

Images and PDFs attach by the paperclip, `/attach` or a drop on the window
(`dragDropEnabled: false`, so the webview gets HTML5 drops): each file goes up
as base64 `upload_chunk {upload, seq, data, last, name?, size?}` pieces of
32 KiB, one file at a time, and JARVIS answers once with `upload_done
{upload, attachment}` or `upload_error {upload, message}`. The ids go with the
next message (`send_message {content, attachments}`) and belong to the
connection: a dropped one drops them. A chip removed, `/attach clear` or a
file that could not be read sends `upload_cancel {upload}` (no reply), and
JARVIS drops that upload, finished or not; it allows 4 uploads at once and 20
waiting (uploading or finished, unsent) per connection. No message carries a
host path. Guests (`body:not(.can-approve)`) do not attach. `upload_chunk`,
`upload_cancel`, `quit_app` and `export_transcript` act for the main window
only, and `send_message` takes `attachments` from it alone: every window
shares the one connection. `emit_to(MAIN_WINDOW, …)` does not keep the
upload events from a widget's `listen` (its target is any window), so an id
alone is not enough; that check is what stops a widget sending the user's
files.

A typed app command (`where: 'app'`) whose `needs` the page lacks
(`can-approve`, `can-manage`) is answered on the page ("/status is not
available to a guest.") instead of opening a panel the gateway would refuse.
Commands run while a file uploads; only a message waits for it.

### Allow for this chat (Project-JARVIS#353)

A card JARVIS marks `allow_for_chat: true` (every call on it ELEVATED, in
`smart` mode, in a known chat; never a shell command, typing into a job or a
delete) gets a third button, "Allow for this chat", on the panel's card and in
the pop-up, which share `buildPermissionItem`. It sends `approve_confirmation
{id, for_chat: true}` (`allow_confirmation_for_chat`; the Tauri command and the
browser mapping in `transport.js`), which approves the card and lets JARVIS run
the same tools in that chat without a card until the chat is left, deleted or
stopped, or JARVIS restarts. On a batch it allows the whole card, so it is
enabled only while every task is checked. `tests/allow_for_chat.test.js` checks
the browser's message; `ipc.rs`'s socket test the Tauri side's.

### Permission requests pop up

A request the page has not shown yet opens as `#approval-modal` for anyone who
may approve (`can-approve`): the panel's own card (`buildPermissionItem`:
the command, Approve, Deny, per-task choices for a batch), "N more waiting",
and Later (also Escape or a tap outside), which leaves it in Permission
Requests and shows the next unseen one. Requests already waiting when the
page opens pop up too. It is driven by the `confirmation_list` the daemon
sends (`syncApprovalPopup` in `renderPermissionList`), closes when the
request is answered here or on another screen, takes no focus so Enter in
the chat never approves, reopens after a dropped connection, and sits under
the sudo password popup. A phone vibrates when it opens.

### sudo password popup (Project-JARVIS#310)

With JARVIS's `SUDO_PASSWORD_POPUP` setting on (Linux; off by default; the
laptop or the owner's phone turns it on), a root command elevates through `sudo -A` and JARVIS
asks for the password here instead of polkit's dialog on the host:
`password_request {id, command, attempt}` opens `#password-modal` for anyone
who may approve (`can-approve`: the desktop, owner and trusted phones), with
sudo's own command line as JARVIS read it. The typed password goes out as
`password_response {id, password}` (`answer_password`) and the field is
cleared at once; Cancel sends `password_cancel` (`cancel_password`).
`password_request_done` closes it on every screen. The popup shows sudo's own
`prompt`; a wrong password comes back as a new request with `retry: true`, and
the popup says so, while another question from PAM (a code) shows as itself.
JARVIS kills sudo on Cancel rather than failing its password, so a cancel is
not a failed try; Escape still does not close it. It does not take the focus
from a field being typed in, so a chat line cannot end up as the password.
Tauri drops events emitted before the page listens, so the page asks for what
waits (`list_password_requests`) on start and on reconnect. Only the main
window gets the password events and may call `list_password_requests`,
`answer_password` or `cancel_password` (`PASSWORD_WINDOW`): widget windows run
third-party code. The Rust side keeps the password in `ipc::Secret`, whose
`Debug` never prints it.

### Wake chime one-time bootstrap (Project-JARVIS#139)

On first run only, jarvis-app overrides the daemon's `WAKE_CHIME_PATH` to
its own bundled sound (`resources/wake_chime.wav`, a distinct three-note
arpeggio from `Project-JARVIS`'s own bundled default) — proving an external
project can actually customize the daemon's chime, not just that the config
key theoretically exists. Implementation (`lib.rs`):

- `pending_wake_chime_bootstrap()` checks a marker file in the app's own
  data dir (`app_data_dir()/.wake_chime_bootstrapped`, distinct from the
  daemon's `jarvis_data_dir()` used for socket discovery) at startup. If it
  exists, nothing happens -- this really does run only once, ever.
- If absent, the bundled resource path is resolved and `set_setting`
  (`WAKE_CHIME_PATH`) is sent on every `Connected` event (retried across
  reconnects) until a `config_updated` response for `WAKE_CHIME_PATH`
  confirms success, at which point the marker is written and the poll loop
  stops sending it.
- A `config_error` response is logged and left to retry on the next
  reconnect/app launch -- a daemon that's merely offline on first launch
  shouldn't silently skip the bootstrap forever.
- After this one-time bootstrap, `jarvisos-app`#12's settings panel is the
  ongoing, user-facing surface for changing the wake sound -- this code
  never touches `WAKE_CHIME_PATH` again.

### Settings panel (Project-JARVIS#12)

A centered modal (`#settings-btn` in the header) with two tabs:

- **General** -- voice-activation toggle (an alias for the same
  `toggle_listening` command the mic button uses), then JARVIS's own
  settings, drawn from the list `get_settings` returns
  (Project-JARVIS's `jarvis/core/settings.py`, the same list its TUI's
  settings window draws): one group per section, `Advanced` folded, a
  control per kind (select, checkbox, number, and for the wake sound the
  native file picker `pick_wake_chime_file` or "Restore default", which sends
  an empty value). Each control sends `set_setting {key, value}`; JARVIS
  checks it and answers `config_updated` (to every client, shown in place) or
  `config_error` (shown in the panel, and the panel is fetched again so the
  refused control shows what JARVIS still runs with). A setting the list
  gains shows up here with no change to this app. Last, a read-only socket
  path for troubleshooting (`get_connection_info` -- local only, never
  round-trips to the daemon).
- **Providers** -- list/add/edit/remove backed by the daemon's
  `jarvis/core/providers.py` CRUD (shared with the TUI's own config modal).
  A change applies from JARVIS's next request (Project-JARVIS#315 reloads
  `providers.json` live). A phone is told whether a provider has a key
  (`api_key_set`), never the key; moving a provider to another host without
  typing a key removes the stored one (Project-JARVIS `edit_provider`).
  The form's "Vision (can look at images)" switch is the provider's
  `vision` flag; `analyze_image` sends images only to such a provider:
  `add_provider` carries it as `vision` (a bool, always sent), an edit puts it
  in `fields`, and the list shows "vision" after the model. `/providers add`
  and `edit` take `--vision <true|false>`, and a bare `--vision` is on, as
  `jarvis providers add` reads it (`takeVisionFlag` in `commands.js`).

`ConfigUpdated`/`ConfigError` (`ipc.rs`) already existed for the wake-chime
bootstrap above, but were previously consumed only internally by the poll
loop -- never forwarded to the frontend. They're now also emitted as
`ipc-config-updated`/`ipc-config-error` unconditionally, so the settings
panel can reflect a setting changed from *any* source (another connected
client, or the TUI), not just its own.

### Graceful daemon shutdown (Project-JARVIS#146 / jarvisos-app#17)

Three entry points converge on the same confirmation modal (`#shutdown-modal`
in `index.html`): the settings panel's General tab ("Shut Down JARVIS..."),
the tray menu item of the same name (emits `ipc-open-shutdown-modal`, shown
via `show_main_window()` first since the window may be hidden), and
(implicitly) any future quit-sequence hook. None of them send
`shutdown_request` directly:

1. Opening the modal immediately calls `list_clients` and shows a loading
   placeholder until `client_list` replies -- the user always sees who else
   is currently attached before being asked to confirm.
2. Only the modal's own "Shut Down" button sends `request_daemon_shutdown`.
   Cancelling (or clicking the backdrop) never contacts the daemon at all.
   There is no daemon-enforced confirmation gate on `shutdown_request` itself
   (`Project-JARVIS`#146's own design) -- this modal *is* the client-side
   check the protocol expects every well-behaved client to do.
3. `DAEMON_SHUTDOWN` (from this client's own request *or* another client's)
   closes the modal if it's open, appends a system-message line into the
   current chat ("JARVIS shut down at HH:MM. Last state: ...") as a
   lightweight, client-local stand-in for "recorded into session history"
   (no round-trip write to a daemon that's already tearing itself down), and
   proactively runs the same `setConnected(false)`/`setStatus('offline')`
   treatment `ipc-disconnected` uses -- the real disconnect follows moments
   later regardless, this just avoids a lag between the two.
4. **Self-quit on shutdown is opt-in** (`#settings-quit-on-shutdown`
   checkbox, off by default), persisted to a small local
   `app_data_dir()/local_settings.json` (`get_quit_on_daemon_shutdown` /
   `set_quit_on_daemon_shutdown`) -- deliberately separate from the daemon's
   own settings surface above, since this is a jarvis-app-only preference
   that means nothing to any other connected client.

**Scoped out of this pass**: the issue's "if jarvis-app spawned the daemon
itself" criterion. jarvis-app has no daemon-spawning code at all today --
it only ever connects to an existing socket -- so there is no "if" case to
handle yet; that's a separate, substantial feature (finding/launching the
`jarvis` binary, tracking its lifecycle) left for a future pass.

### Widget plugin system (jarvisos-app#18 / #16)

A widget is a directory containing `manifest.json` (`id`, `name`,
`description`, `icon`, `entry`, `trustStatus`, `subscribedEvents`) plus its
own `index.html`/CSS/JS -- consistent with this app's own "no framework, no
bundler" approach, and mirroring how `dmcp`/`mcp-registry` describe an MCP
server. `src-tauri/src/widgets.rs` discovers widgets from two scopes, scanned
identically and tagged with a `source` field: **bundled**
(`resources/widgets/<id>/`, shipped with the app -- `tauri.conf.json`'s
`bundle.resources` includes `resources/widgets/**/*` so the directory is
packaged recursively, unlike the flat `resources/*` glob used for
`wake_chime.wav`) and **installed** (`app_data_dir()/widgets/<id>/`,
user-added, not built yet -- a dedicated default/community widget registry
repo mirroring `mcp-registry` is a separate, deliberate step left for later).
A malformed widget (missing `id`/`name`/`entry`, invalid JSON) is silently
skipped rather than breaking discovery for every other widget.

Each enabled widget gets its own always-on-top, undecorated, transparent,
non-resizable window (`lib.rs`'s `open_widget_window`), labeled
`widget-<id>` and served over a dedicated `widget://<id>/<path>` URI scheme
(`widget_protocol_response`) rather than the app's own bundled `tauri://`
asset protocol -- installed widgets live at a runtime path unknown at build
time, so they can't be part of `frontendDist`. Registering a custom scheme
also means every response gets an explicit, restrictive
Content-Security-Policy header (`default-src 'self'; script-src 'self';
style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'none';
frame-src 'none'; object-src 'none';`) applied directly in the handler,
rather than relying on `on_web_resource_request` (documented as "currently
only implemented for the `tauri` URI protocol", so it wouldn't cover
widgets at all). The handler rejects any request path containing an empty
or `..` segment, then canonicalizes both the serving directory and the
resolved file and requires the file to remain a descendant of the
directory -- belt-and-braces against a crafted path escaping the widget's
own files.

Every widget window is covered by `capabilities/widget.json`
(`"windows": ["widget-*"]`, granting only `core:event:allow-listen`) --
deliberately narrower than the main window's `capabilities/default.json`
(`core:default`, `dialog:default`, etc.): a widget only ever needs to
render its own UI and listen for the same `ipc-state`/`ipc-wake`/
`ipc-connected`/`ipc-disconnected` events the main window already emits via
`AppHandle::emit` (which reaches every window, main or widget, with no
extra wiring). `#16`'s wake-word orb (`resources/widgets/wake-word-orb/`)
is the first (and, for now, only) bundled widget built on this system --
not a separate implementation, `trustStatus: "verified"` since it ships
with the app itself.

Per-widget state lives in the existing local-only `LocalSettings`/
`local_settings.json` (never round-tripped to the daemon, since these are
jarvis-app-only client preferences): `enabled_widgets` (which widgets open
at startup, via `reopen_enabled_widgets`), `widget_positions` (last dragged
position, written on every `WindowEvent::Moved` for a `widget-*`-labeled
window -- no batching/throttling, movement is infrequent enough that it
doesn't need it), and `widget_appearance_overrides` (an id -> local
directory map letting a user point a widget at their own HTML/CSS/JS bundle
instead of its bundled/installed one; `pick_widget_appearance_folder` uses
`tauri-plugin-dialog`'s `.pick_folder()`, already a dependency from #12's
wake-sound picker, and requires the picked folder to contain its own
`manifest.json` before accepting it).

The Settings panel's **Widgets** tab (`list_widgets`/`set_widget_enabled`/
`pick_widget_appearance_folder`/`reset_widget_appearance`) lists every
discovered widget with its `trustStatus` badge, an enable/disable toggle,
and appearance-override controls.

### Tauri Command / Event Mapping

| Tauri command (JS → Rust)       | Tauri event (Rust → JS)  |
|---------------------------------|--------------------------|
| `send_message(content, attachments)` | `ipc-connected`     |
| `toggle_listening`              | `ipc-disconnected`       |
| `stop_stream`                   | `ipc-state` (string)     |
| `send_confirmation_response`    | `ipc-chunk` `{content, done, comment, command}` |
| `upload_chunk(upload, seq, data, last, name?, size?)` | `ipc-upload-done` `{upload, attachment: {id, name, kind, mime, size}}` |
| `upload_cancel(upload)` (main window only) | `ipc-upload-error` `{upload, message}` |
| `quit_app` / `export_transcript(name?, text)` (local, main window only) | `ipc-user-message` `{content, at, attachments?}` |
| `list_confirmations`            | `ipc-wake`               |
| `approve_confirmation`          | `ipc-confirm` `{id, tool_names}` |
| `deny_confirmation`             | `ipc-confirmation-list` `[{id, tool_names, created_at}]` |
| `approve_all_confirmations(ids)` |                         |
| `allow_confirmation_for_chat(id)` (`approve_confirmation` with `for_chat: true`) | |
| `get_settings`                  | `ipc-settings` `[{key, label, section, kind, value, options?, min?, max?, hint?}]` |
| `set_setting(key, value)`       | `ipc-config-updated` `{key, value}` |
|                                 | `ipc-config-error` `{key, message}` |
| `list_providers` / `add_provider` / `edit_provider` / `remove_provider` | `ipc-provider-list` `[{name, type, model, ...}]` |
| `pick_wake_chime_file` (native file dialog, no daemon round-trip) | `ipc-provider-error` (string) |
| `get_connection_info` (local socket path, no daemon round-trip) | |
| `list_clients` / `request_daemon_shutdown` | `ipc-client-list` `[label, ...]` |
| `get_quit_on_daemon_shutdown` / `set_quit_on_daemon_shutdown` (local file, no daemon round-trip) | `ipc-daemon-shutdown` `{state, goals, session_id, timestamp}` |
| `list_widgets` / `set_widget_enabled` / `pick_widget_appearance_folder` / `reset_widget_appearance` (all local, no daemon round-trip) | `ipc-open-shutdown-modal` (tray menu entry point, no payload) |
| `stop` / `stop_all` / `stop_task(pid)` | `ipc-ack` `{message, for}` |

## Build

### Prerequisites

Arch/CachyOS: `sudo pacman -S webkit2gtk-4.1 gtk3 rust`
Fedora:       `sudo dnf install webkit2gtk4.1-devel gtk3-devel rust cargo`

Install Tauri CLI: `cargo install tauri-cli`

### Compile

```bash
# Development (hot-reload frontend, native backend)
cargo tauri dev

# Release build
cargo tauri build
# Binary: src-tauri/target/release/jarvis-ui
```

## Theme

Dark navy (`#0a0e1a`) + JARVIS cyan (`#00c8ff`). Monospace font: Hack/JetBrains Mono.

Icons are one line set: `<symbol id="i-<name>">` entries in the sprite at the top of `src/index.html`, drawn with `stroke: currentColor` by the `.icon` class (20px; 22px in the header, 16px in list rows). Static buttons write `<svg class="icon"><use href="#i-<name>"/></svg>`; `main.js` uses `icon('<name>')`. No emoji or text glyphs as button icons: they come from whichever font the system has, so each drew at a different size (the header's ⏱ and ⚙ were about 14px next to a full-size 🔒).

## Conventions

- `cargo fmt` + `cargo clippy` clean before pushing
- Commit messages: imperative mood
- No comments explaining what code does; only non-obvious WHY
