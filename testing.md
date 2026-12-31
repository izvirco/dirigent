# Testing the desktop UI

Open your private screen (`computer`, `screen: "private"`), `scripts/ui.sh start` the app on it, and operate it with
the screen's tools. Never on the desktop. The app has its own port, data and config: nothing of Seb's is touched.

```
scripts/ui.sh start SCREEN           # build + (re)launch on your private screen (its WAYLAND_DISPLAY)
                                     # UI_RELEASE=1: a release build, which the session keeps until the next start
scripts/ui.sh setup [DIR] [MODEL]    # add DIR ("" = <session>/scratch) as a project, pick MODEL; restarts the app
scripts/ui.sh wait-idle [SECS]       # until no thread runs or has jobs (timeout 300 s)
scripts/ui.sh rpc JSON [EXPR]        # one protocol request to the session's service; EXPR is JS over the reply `r`
scripts/ui.sh run CMD...             # CMD with sqlite3, swaymsg, wtype, magick, the screen's WAYLAND_DISPLAY and
                                     # SWAYSOCK, UI_DIR (session dir), UI_PORT
scripts/ui.sh log [N]                # last N lines of the app's output (its service's included)
scripts/ui.sh stop                   # kill the app
scripts/ui.sh reset                  # stop + wipe the session's data
```

- The window is the screen (1440x900, scale 1) while it is the only one there: click where the picture shows it.
- Take the picture after an action in the same script, or in a later message; never in a second tool call of the
  same message: those run at the same time, and the picture shows the app as it was before.
- A look at one region: `get_desktop_state({screenshot_out_file: "<session>/s.png"})`, then
  `scripts/ui.sh run sh -c 'magick $UI_DIR/s.png -crop WxH+X+Y $UI_DIR/part.png'` and read that.
- `start` after every code change; it ends with `ready` or `build failed` (`<session>/build.log`).
- `reset` for a clean state, `wait-idle` instead of `sleep`, `stop` when done.
- The app dies with the screen: open it again and `start`.
- Session: `/tmp/dirigent-ui-<user>/<session>/` (`data/`, `config/`, `app.log`), named after your thread id;
  `UI_SESSION=name` picks another. Service port: `<session>/port` (`UI_PORT` under `run`).
- Models: by their id at the proxy. `claude-opus-5-5` is `setup`'s default; use `claude-haiku-5-5` and short
  prompts wherever the model doesn't matter (the proxy is Seb's subscription).

```sh
# computer({ screen: "private" })   → names your screen's WAYLAND_DISPLAY
S=/tmp/dirigent-screen-1a2b3c4d/wayland-1
scripts/ui.sh start $S
scripts/ui.sh setup
# on the screen: ctrl+n, type a prompt, ctrl+Return
scripts/ui.sh wait-idle
scripts/ui.sh stop
```

`rpc` requests are the `ClientMessage` variants of `dirigent_protocol/src/lib.rs`, in snake_case:

```sh
scripts/ui.sh rpc '{"type":"list_threads"}' 'r.threads.map(t => t.id + " " + t.name)'
scripts/ui.sh rpc '{"type":"create_thread","project_id":"…","name":"child","parent":"<thread id>"}'
scripts/ui.sh rpc '{"type":"prompt","thread_id":"…","text":"hi","mode":"prompt","model":"claude-haiku-5-5"}'
scripts/ui.sh run sh -c 'sqlite3 $UI_DIR/data/service.db "select id, name from threads"'
```

The app shows what the service pushes at once. Its own state (`data/desktop.db`: model, drafts, pane) is read at
launch only. What it copied: the screen's `clipboard_read({include_text: true})`.

## The Android app

`scripts/phone.sh start` boots an emulator without a window (the first start downloads some 4 GB), `install` builds
the app for it, installs and opens it, `shot FILE` takes a picture, `adb …` operates it, `stop` shuts it down. It
needs `/dev/kvm`.

- **A host for it**: the `scripts/ui.sh` session's service, which the emulator reaches as `10.0.2.2:<session's port>`.
  Never Seb's 7777.
- `input text` types as a hardware keyboard does. The on-screen keyboard has paths of its own (composing,
  autocorrect): tap its keys to test those.
- A small phone: `scripts/phone.sh adb shell wm density 480` (360 dp wide; 420 is the default, 411 dp).
- More in the log: `adb root`, then `adb shell "setprop wrap.dev.sebba.dirigent 'DIRIGENT_LOG=dirigent_desktop=debug'"`.
- The forge sign-in: a stand-in forge on this machine, and `DIRIGENT_FORGE_URL=http://10.0.2.2.nip.io:<port>` in that
  property. It needs a name: a lookup fails at once without a network, and an address only hangs. Stay in the browser
  for more than 5 s, which is when Android takes the app's network.
- **Files to pick**: `adb push` them to `/sdcard/Download`. Images go to `/sdcard/Pictures`, then for each
  `adb shell content call --uri content://media --method scan_file --arg <its path>`. The emulator reads a HEIC with 8
  bits a channel only, and a photo's size only in tiles (`heif-enc --cut-tiles 512`).
- **An image on the clipboard**: a page in Chrome that calls `navigator.clipboard.write` on a tap, served from this
  machine through `adb reverse` (it has to be `localhost`). Then `adb shell input keycombination 113 50` (ctrl+v).
- **Android ending the app behind the file picker**: with the picker open go home (`input keyevent 3`), `adb root` and
  `kill -9` the app, and come back through the recent apps (`input keyevent 187`).
- **Two fingers**: `adb shell input` has one. After `adb root`, `sendevent /dev/input/event2` takes both, a slot each
  (`ABS_MT_SLOT`, `ABS_MT_TRACKING_ID`, `ABS_MT_POSITION_X` and `_Y`, 0 to 32767 across the screen).
- It draws slowly: wait some 3 s before a picture. A swipe may come as its first and last point only.
- Release builds only: a debug one crashes in the emulator's Vulkan driver.
- The layout for a narrow window (`theme::compact`) needs no phone: float the window on the private screen and
  make it 480 wide (Window placement, below). What touch changes (`theme::TOUCH`) does.
- Never tried on a real phone by an agent: scrolling, frame times and the GPU are Seb's to check.

## Frame times

The performance overlay (ctrl+shift+p) shows each frame's time on the main thread by part. To compare
two builds, run both through the same scroll: `DIRIGENT_BENCH=scroll` in the app's environment. The app waits
until a thread is open and has its entries, then scrolls it up and down for 600 frames, 60 px a frame, with a
wheel event over the thread before each, and logs one line (`bench scroll: …`, in `app.log`): the frames over
budget, the frame time's average and percentiles, and the average of every part and span the overlay names.

A scroll draws the pane alone: the sidebar, the side panel and the overlay keep their last frame (`island.rs`).
`DIRIGENT_BENCH=redraw` is the same scroll with the whole window drawn every frame, which is what a frame costs
when a host's message lands in it. `DIRIGENT_BENCH=select` drags a selection from the top of the thread's viewport
to its bottom and back instead of scrolling.
`DIRIGENT_BENCH=open` goes round the four longest threads, four times, and logs a line for each: how long opening it
held the main thread, and its first frame's work without `present`. The first round fetches what the cache lacks.

```sh
# with the thread to scroll open (the app reopens it at launch):
DIRIGENT_BENCH=scroll UI_RELEASE=1 scripts/ui.sh start $S
scripts/ui.sh log 400 | grep 'bench scroll'
```

- A release build: a debug one is several times slower, and not in the same places.
- The same thread, window size and panels for both builds, and nothing else building on the machine.
- A private screen draws with lavapipe, so `present` there says little. The other parts are the main thread's
  own work and compare well.

## States that take setting up

- **A remote host, and one that is offline**: a `dirigent_service` of your own (`--data-dir`, `--config-dir`,
  `DIRIGENT_PORT`, without `DIRIGENT_THREAD_ID`, `DIRIGENT_URL` and `DIRIGENT_DATA_DIR`), named in
  `<session>/config/hosts.toml` under `[hosts]` (`remote = "ws://127.0.0.1:<port>/ws"`), then `start`. Fill it over
  `node scripts/ui-rpc.mjs <port> JSON`. Kill it and the host is offline; `data/desktop.db`'s `outbox` has what the
  app changed meanwhile. As `ws://[::ffff:127.0.0.1]:<port>/ws` it counts as a host over a network: the wire is zstd.
- **The app's own service in `hosts.toml`**: `me = "ws://<this machine's name>:<session's port>/ws"`. The app then
  says `me` for `local`, and `scripts/ui.sh rpc '{"type":"list_hosts"}'` has it in `own`.
- **A link that dies without a word** (a laptop that slept or changed networks): a TCP proxy of your own between the
  app and that service, which stops forwarding what is open and takes new connections: the app is on a new one within
  seconds. `kill -STOP` the service instead for a host too busy to answer anyone: offline after some 12 s.
- **A slow uplink** (does an upload hold up anything else?): a TCP proxy of your own between the app and that service, whose
  connections share one budget of bytes a second and one queue of 2 MB, first in first out, as in an ssh tunnel. Attach a
  file of 30 MB at 1.25 MB/s, press Stop in a running thread and compare with `run ended` in the service's log. Log how
  much is queued, too: an upload should keep some 0.2 s of it.
- **`ssh://` hosts**: a fake `ssh` in a `UI_PATH` directory (put before `PATH`) that forwards
  `-L 127.0.0.1:L:127.0.0.1:R` to a test service. Always name the port (`ssh://…/<port>`): 7777 is Seb's.
- **Workspaces**: to see `Creating a workspace…` / `Activating nix dev shell…`, `sleep` in the test repo's
  `.git/hooks/post-checkout` and its flake's `shellHook` (the latter shows once the model runs a command).
  Missing-workspace banner: delete the dir under `<session>/data/workspaces/`, or
  `jj workspace forget dirigent-xxxxxxxx`, and reopen the thread (within 10 s).
  Keep test repos outside the session dir.
- **A long thread** (the ruler scrolls past 32 marks): `rpc` prompts in a loop.
- **Sub-agents**: prompt "use the dirigent tool to spawn a sub-agent named … with model
  claude-haiku-5-5 whose task is …". A job with `notify: "never"` leaves a finished thread with a job
  running. `create_thread` without a prompt pushes nothing until an `archive_thread`. `open` jumps to a thread.
- **A sub-agent on another host**: a remote host (above), and a project on each side, both clones of one small
  test repo with a bare origin, all outside the session dir. Push a commit from the app's clone and prompt "spawn
  a sub-agent on host remote … with base <its commit id>". The parent's side is a row of `remote_children` in
  `data/service.db` (`state`: `working`, `asking`, `settled`), the child's a thread with a `parent_service` in the
  remote's. `stop` and `start` while the child works: the row's watcher asks again. `delete_thread` on the
  remote while it works, or its host taken out of `hosts.toml`: the parent hears it is gone or out of reach. The remote's log has the parent's `wait_thread` requests.
- **Refused messages**: a model the proxy doesn't serve: `"model":"nope"` in an `rpc` prompt, or
  `UPDATE threads SET model = 'nope'` in `service.db` with the app stopped. A host without a proxy: Settings › Proxy ›
  Remove (the setup's proxy step and the model picker's `Set up the proxy` show then).
- **Compaction** every turn: in `<session>/config/agent.toml`, `[compaction]` with `reserve = 5000000` and
  `keep_recent = 1` (the file is read for every turn, no restart), and Settings › Agent › Anthropic server side
  compaction off: Claude compacts on its side only past 50k tokens of context.
- **A message thread the API lost**: Settings › Agent › Send Claude only the new messages on, and more than 5
  minutes, up to an hour, between two messages. `scripts/ui.sh log` then says `sending the whole conversation again`.
- **A failed compaction's line, a locked thread**: in `service.db`, with the app stopped:

  ```sql
  INSERT INTO entries (thread_id, seq, id, parent_id, at, kind, json)
    SELECT thread_id, seq + 1, 'f1', id, at, 'compaction_failed', '{"type":"compaction_failed","error":"Compaction failed: 529"}'
    FROM entries WHERE thread_id = '…' ORDER BY seq DESC LIMIT 1;
  UPDATE threads SET locked = 1 WHERE id = '…';
  ```

- **A host on another protocol** (`update that host` in Settings › Hosts, under the host): a
  websocket server that answers `{"type":"hello","host_name":"old","version":"0.0.9"}` and nothing else, as a
  `ws://127.0.0.1:<port>/ws` entry of `<session>/config/hosts.toml`.
- **A visual** (a reply's `visual` block drawn as a picture): prompt "No tools. Show me … as a visual". A debug build
  draws one in a few hundred ms, so the block shows as code first; a release build has the picture in the reply's
  first frame.
- **MCP servers**: `[mcp.<name>]` in that `agent.toml`, or Settings › MCP servers. A stdio server to try:
  `command = "npx"`, `args = ["-y", "@modelcontextprotocol/server-everything"]`.
- **Computer use in the app under test** (`"computer"` in a prompt's `tools`): its `desktop` is your private screen.
  - An app there (`nixpkgs#foot`; a Wayland one: the screen has no XWayland), afloat so that Dirigent keeps the screen:
    `scripts/ui.sh run sh -c 'setsid foot & sleep 1; swaymsg "[app_id=foot] floating enable, resize set 420 260, move position 800 500"'`.
  - A window's picture is its part of the screen's: what covers the window is in it.
  - Input aimed at a window (`pid`, `window_id`) is refused in the background. In the foreground, a click at a
    window without the focus only brings it forward: the next one lands.
  - A private screen that doesn't start (an error, not the desktop): a `UI_PATH` directory with a `sway` that exits 1.
    The fallback to the desktop is for a machine with no `sway` or no `wtype` at all: a `PATH` without one.
  - Over `rpc`: `screen` events, `get_screen`, and `screen: true` in `list_threads`.
- **The setup** (`onboarding.rs`): `UI_ONBOARDING=1 scripts/ui.sh start $S`. It animates: ~2 s title card, ~0.6 s
  per step, ~1 s fade out.
- **A nightly build** (its title `Dirigent Nightly`, app id, logo, version): `start` with
  `DIRIGENT_BUILD_VERSION` set, and again without it when done (both rebuild):
  `DIRIGENT_BUILD_VERSION=0.0.10-nightly.202611151432 scripts/ui.sh start $S`.
  The session's dirs and port are the script's either way. A nightly's own dirs (`packaging/README.md`) only show
  without `--data-dir`: start the binary by hand with `HOME`, `XDG_DATA_HOME` and `XDG_CONFIG_HOME` in a temp
  dir, and with `DIRIGENT_PORT=<a free port> DIRIGENT_BIND=127.0.0.1`: its default port, 7776, is Seb's nightly.
- **Notifications** (Settings › Notifications): a private screen's apps are on the user's session bus, so its
  notifications would show on the desktop. Give it a bus of its own (`nixpkgs#dbus`):
  `dbus-daemon --session --fork --print-address`. Then `mako` (`nixpkgs#mako`) on the private screen and
  `scripts/ui.sh start`, both with that address as `DBUS_SESSION_BUS_ADDRESS`. `makoctl list` has what was sent,
  `makoctl invoke -n <id> <action>` presses a button.
  - Dirigent must be out of focus: open `foot` and focus it. To test it in focus, hold a keyboard
    (`scripts/ui.sh run wtype -s 60000 -k Shift_L &`): without one, no window of a private screen has the focus.
  - The taskbar icon needs X11: `Xvfb`, `openbox` and the binary started by hand with the session's `--data-dir` and
    `--config-dir`, without `WAYLAND_DISPLAY`. `xprop WM_HINTS` then says `urgency`.
  - Windows and macOS are untried.
- **The attach button's file dialog** comes from the desktop portal, over the user's session bus: on a private screen it
  would open on the desktop. Give the app a bus of its own (Notifications, above) with `xdg-desktop-portal-gtk` and then
  `xdg-desktop-portal` (`nixpkgs`, in their `libexec/`) running on it. Both need the screen's `WAYLAND_DISPLAY`, an
  `XDG_RUNTIME_DIR` of their own, `XDG_CURRENT_DESKTOP=gtk`, and `XDG_DESKTOP_PORTAL_DIR` set to the gtk one's
  `share/xdg-desktop-portal/portals`.
- **The changelog modal**: lower `kv.last_version` in `data/desktop.db` and `start`. Esc closes it.
- **Window placement** (`kv.window`, `placement.rs`): a tiled window fills the screen whatever it asks for, so
  float it, for as long as the screen lives: `scripts/ui.sh run swaymsg 'for_window [app_id="^dirigent"] floating enable'`.
  Then `start`, resize it (`scripts/ui.sh run swaymsg '[app_id="^dirigent"] resize set 900 600'`), `stop`, `start`:
  its `rect` in `scripts/ui.sh run swaymsg -t get_tree` is the size it came back with. Where it opens is sway's to
  say. Never a bare `swaymsg`: on a sway desktop that one talks to the user's own.
- **Open in Dirigent**: run the binary with the session's dirs and a folder,
  `target/debug/dirigent_desktop --data-dir <session>/data --config-dir <session>/config /some/dir`.
  Never without `--data-dir`: that hands off to Seb's desktop.
- **The update button**: `dirigent_api serve` with `S3_PREFIX=test/` and a newer `linux-x86_64` release
  (`dirigent_api publish`, `packaging/README.md`), then
  `DIRIGENT_UPDATE_URL=http://127.0.0.1:<port>/api/v0/updates/<channel> scripts/ui.sh start $S`. The release is a
  tarball of `dirigent/` with the debug binary as `dirigent` and `packaging/linux/install.sh`, signed with your
  own key (`DIRIGENT_UPDATE_KEY=<public key>`). It installs into `<session>/prefix`
  (`<session>/data/logs/install.log`). "Restart when idle" needs an agent working.
- **A host that can update itself** (the update menu's `Update <host>`): a `dirigent_service` of your own that
  runs from an install. The install is a directory `dirigent/` with the debug `dirigent_service` and
  `packaging/linux/install.sh`, installed with
  `HOME=<temp dir> XDG_CONFIG_HOME=<temp dir>/.config dirigent/install.sh --headless`, with stand-ins
  for `systemctl` and `loginctl` first on `PATH` (scripts that exit 0). Never without them, nor with your own
  `HOME`: the real ones would hand Seb's user manager a unit that starts a service on Seb's data. Start
  `<temp dir>/.local/bin/dirigent_service` as a remote host (above), with `DIRIGENT_UPDATE_URL` and
  `DIRIGENT_UPDATE_KEY` as for the update button. The newer release is a tarball of such a directory whose
  service was built with `DIRIGENT_BUILD_VERSION=<a newer version>` (and a `CARGO_TARGET_DIR` of its own). Any
  http server does for the api: `<url>/linux-x86_64` answers `{"version": "…", "url": "<the tarball's>"}`, and
  the tarball's `.minisig` is beside it (`minisign -S -t "dirigent <version> linux-x86_64"`, `nixpkgs#minisign`).
  The click's "when idle" needs an agent working on that host.
- **An outdated proxy** (the sidebar's warning, its line in Settings › Proxy): a stand-in CLIProxyAPI, as a test
  instance has no management key. An http server that answers `/v1/models` with
  `{"data": [{"id": "claude-haiku-5-5", "owned_by": "anthropic"}]}`, `/v8/management/credentials` with
  `{"files": []}` and the header `X-CPA-VERSION: 8.0.75`, and `/v8/management/server/latest-version` with
  `{"latest-version": "v8.0.85"}` (a proxy is outdated 10 patch releases behind, or a minor one); then
  Settings › Proxy with its address and any two keys. To see the warning go, answer with a newer `X-CPA-VERSION`
  and click it (Settings › Proxy asks again; left alone, the app asks every hour).
- **Forge sign-in**, never against the real forge: a local `vir_central` with a public app (redirect
  `http://127.0.0.1/forge/callback`), `DIRIGENT_FORGE_URL` / `DIRIGENT_FORGE_CLIENT_ID`, and a fake `xdg-open`
  that approves (`POST /api/oauth/authorize?<the url's query>` with `{"allow":true}` and a test user's session as
  bearer, then `curl` the redirect). `dirigent_service --data-dir … login`: `POST /api/oauth/device/decide`.
  Only for the look of Settings › Forge providers: a dead `DIRIGENT_FORGE_URL` (`http://127.0.0.1:9`) and a
  hand-written `data/forge.json` (`null` for signed out by the forge), reread every 5 s:
  `{"forge": "<url>", "client_id": "<id>", "sub": "u1", "username": "seb", "picture": "", "refresh_token": "x"}`.
- **The leaderboard**: a local `dirigent_api serve` with `DIRIGENT_API_DB`, `DIRIGENT_API_BIND`,
  `DIRIGENT_API_URL`, `FORGE_URL` / `DIRIGENT_FORGE_CLIENT_ID` and
  `S3_ENDPOINT=http://s3.invalid S3_REGION=x S3_BUCKET=x`. Without a forge: a stand-in on `DIRIGENT_FORGE_URL` whose `POST /api/oauth/token` answers an RS256
  `at+jwt` (`iss`, `aud` = the form's `resource`, `client_id`, `sub`, `exp`, `preferred_username`) signed with
  `dirigent_auth/src/test_key.der`, served at `/api/oauth/jwks`.

## Performance

- Measure a release build (`UI_RELEASE=1 scripts/ui.sh start $S`): a debug one is several times slower, and not
  evenly. The screen has no GPU, so `present` (and some of `paint`) is far above what a desktop sees; the rest compares.
- The overlay (ctrl+shift+P) has each frame's time on the main thread, by part. It is off at every launch: press the
  keys after each `scripts/ui.sh start`. While it is on, with `DIRIGENT_LOG=dirigent_desktop::perf=debug`, its table
  is in `scripts/ui.sh log` twice a second while frames are drawn: how many were, `avg/worst` ms over the last 120,
  the parts, then the spans (`>` for one inside another).
- A part of the app that isn't in the table: `let _span = perf::span("name");` around it (`perf.rs`).
- The spans are the app's own timers and don't add up to the parts. `pane`, `sidebar`, `side panel` and `modal`
  run in `render`. `thread item` and `log step`, with what is inside them, run in `layout`: gpui builds a list's
  items there. `host message`, `open thread` and `rest of thread` are handlers: a frame's row has all that ran since the frame
  before, also those no frame waited for, which `input` and `tasks` leave out.
- Frames only come when something changes. For a steady stream of them, hold a key in the composer, scroll, or
  open a thread that is working.

## Gotchas

- **Threads go on after a `stop`**: what worked when the app went is resumed at the next `start`, and spends tokens.
- **Links open Seb's real browser** (`xdg-open`): put a fake one in `UI_PATH` before clicking any.
- **A long text half typed**: `type_text` sends its keys at once, and a debug build takes a moment with them.
  A picture taken right after may show the start of it: look again before typing it over.
- **A model under test reads what it can reach**, the session's `data/proxy.json` with the proxy's API key
  included: don't print the tool results of a thread you didn't write the prompt for.
- Logs: `DIRIGENT_LOG=dirigent_desktop=debug` (every keystroke with its key context), `dirigent_service=debug`,
  `dirigent=debug` for both. Not a bare `debug`.
- This is gpui's Wayland backend on software Vulkan, under sway. Its X11 backend, what other compositors do
  differently (decorations, IME) and translucent themes are Seb's to check.
- Key repeat (Wayland-only, `rekey_repeats` in `lib.rs`):
  `scripts/ui.sh run wtype -k End -s 300 -P Left -s 1000 -M ctrl -s 400 -p Left -m ctrl` (the first key of a run is lost).
- Fractional scaling: `scripts/ui.sh run swaymsg output HEADLESS-1 scale 1.25`. The picture stays 1440x900 and
  the app draws larger in it.

## Non-UI crates

- `dirigent_agent`: `cargo run -p dirigent_agent --example run -- --cwd /tmp/x "…"` gives the agent one prompt
  and prints what comes of it (a session without a service, in temp dirs, working in `--cwd` for real, default: here;
  `--model`, `--effort`, `--tools codemode,async_bash`). `--example ask -- "…"` is one request to the proxy,
  streamed (`--model`, `--effort`, `--system "…"`, `--codex`: over the `codex` wire whatever the model,
  `--models`: what the proxy serves). Both default to `claude-haiku-5-5`; their proxy: [below](#tests-against-the-real-thing).
- `dirigent_service`: the standalone binary is for remote hosts; the desktop embeds the lib. `cargo run -p dirigent_service`, poke it with `websocat ws://localhost:7778/ws` (`nix run nixpkgs#websocat`):
  `{"type":"list_threads","id":1}`, `{"type":"add_project","id":2,"path":"/tmp/x"}`, `{"type":"create_thread","id":3,"project_id":"..."}`, `{"type":"prompt","id":4,"thread_id":"...","text":"hi","mode":"prompt","model":"claude-haiku-5-5"}`.
  Use `DIRIGENT_PORT=7778 cargo run -p dirigent_service -- --data-dir /tmp/somewhere --config-dir /tmp/somewhere-config`
  to keep a test instance away from the real one.
- `dirigent_api`: see `packaging/README.md` ("The update api").
- Unit tests: `cargo test --workspace` (protocol round-trips, storage, view parsing, the agent with a scripted model).

## Tests against the real thing

`cargo test` leaves them out (`#[ignore]`); run them with `-- --ignored`:

- `cargo test -p dirigent_agent proxy::live -- --ignored`: the proxy. They spend tokens, asking `claude-haiku-5-5`
  for little. The proxy, theirs and the examples': the one `DIRIGENT_PROXY_URL` and `DIRIGENT_PROXY_KEY` name, else
  this machine's install's (`~/.local/share/dirigent/proxy.json`; an install that is still a 0.0.10 has no API key
  there, so name the proxy then).
- `cua_driver` and `public_http` (`mcp`: the real driver, real servers), `a_private_screen` (computer use, on a
  sway of its own).
