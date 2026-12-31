# Packaging, releases and updates

## What an install is (Windows)

`Dirigent-Setup-<version>.exe` (Inno Setup, `windows/dirigent.iss`) installs per user, without admin,
into `%LOCALAPPDATA%\Programs\Dirigent`:

```
dirigent_desktop.exe         the app, with Lilex, KaTeX's fonts, the icon and version info built in (build.rs)
dirigent.exe                 the command line (below), put on the user's PATH (a ticked installer task, applied again on each update; uninstalling takes it off)
dirigent_service.exe         the service on its own, for a PC that is a remote host (below)
cua-driver.exe               Cua Driver, which computer use runs (below)
licenses\                    Lilex-OFL.txt, KaTeX-OFL.txt, cua-driver-LICENSE.md
```

plus a Start menu entry, an uninstaller and, unless unticked, "Open in Dirigent" on folders (Windows 11:
under "Show more options"). User data stays where it always was (`%LOCALAPPDATA%\dirigent`, `%APPDATA%\dirigent`)
and survives uninstalling. Agents' shell commands need Git for Windows; the installer says so when it can't find
its bash.

The task "Run the Dirigent service when I sign in" (unticked) makes the PC a remote host: a `Run` value of the
user's (`HKCU\…\CurrentVersion\Run`, `Dirigent Service`) starts `dirigent_service.exe` at sign-in, and the
installer starts it right away. Per user and without admin, as the install is, so nothing runs before someone
signs in: a PC nobody sits at needs automatic sign-in. The exe has no console window (a release build is a
Windows-subsystem program), so it prints nothing: its commands are the command line's there (`dirigent key …`,
`dirigent login`), and its log is `%LOCALAPPDATA%\dirigent\logs\service.*.log`. A desktop started on that PC uses
the running service. Written without a Windows machine: the task and a service's own update (below) are untested.

## What an install is (Linux)

`dirigent-<version>-linux-x86_64.tar.gz` holds one directory, `dirigent/`:

```
dirigent_desktop      the app, with Lilex (build.rs) and KaTeX's fonts built in
dirigent              the command line (below)
dirigent_service      the service on its own, for a remote host (below)
cua-driver            Cua Driver, which computer use runs (below)
install.sh            linux/install.sh
dirigent.png          the icon
licenses/             Lilex-OFL.txt, KaTeX-OFL.txt, cua-driver-LICENSE.md
```

Installing, on any distro, per user and without root:

```sh
d=$(mktemp -d) && curl -fsSL https://dirigent.sebba.dev/api/v0/download/stable/linux-x86_64 | tar xz -C "$d" && "$d/dirigent/install.sh"
```

`install.sh` copies `dirigent/` to `~/.local/lib/dirigent`, links `~/.local/bin/dirigent` to the command line and
`~/.local/bin/dirigent_service` to the service, and
writes `~/.local/share/applications/dirigent.desktop` (the app menu entry; with `MimeType=inode/directory`, file
managers offer it in "Open with" on folders). Built on Ubuntu 22.04, so it needs glibc 2.35 or newer, plus a Vulkan
driver and `libxkbcommon-x11` (which a pure Wayland setup may lack). Uninstalling is removing those four. User data is where it always was (`~/.local/share/dirigent`,
`~/.config/dirigent`).

**A remote host** takes the same tarball, installed with `--headless`: the service alone, kept running.

```sh
d=$(mktemp -d) && curl -fsSL https://dirigent.sebba.dev/api/v0/download/stable/linux-x86_64 | tar xz -C "$d" && "$d/dirigent/install.sh" --headless
```

It installs `dirigent/` without the desktop, the command line and the icon (the service has the command line's
`key` and `login` itself), links `~/.local/bin/dirigent_service`, and takes the desktop's links and menu entry
away if an install had them. Where systemd has a user session it then writes the user unit
`~/.config/systemd/user/dirigent.service`, enables and (re)starts it, and turns lingering on
(`loginctl enable-linger`), so that the service starts with the machine and outlives the login. Without root, as
the install: a machine that refuses lingering to a user runs the service while they are logged in, and the script
says what an admin has to run. Without systemd it says to start `dirigent_service` by hand. The unit starts the
service through the user's login shell (`$SHELL -l -c`), so that the commands agents run find what the user's
login profile puts on `PATH` (not what only an interactive shell's rc file adds): systemd's own environment has
little of one. It restarts a service that failed, not one that was stopped. `OOMPolicy=continue`: when the kernel
kills a command of an agent's for lack of memory, that command fails and the rest runs on, where systemd's
default (`stop`) stops the unit, the service and every agent's commands with it. `Delegate=yes` lets the service give
each command a cgroup of its own, which the kernel then kills whole. A unit of your own for the
service needs both lines. A service that finds its port in use waits for it. A desktop on the machine takes the port
when the service was gone for 15 seconds, and keeps it until it quits. The unit doesn't wait for tailscale: the service
listens on its addresses when they come (Remote hosts, below). `ssh://`, the way in the script names, needs loopback
only. Uninstalling: `systemctl --user disable --now dirigent`, then the unit, the link and the directory.
Needs glibc 2.35 or newer, and nothing of a desktop's; private screens for computer use need `sway`, `wtype` and the
driver's X libraries (below).

## What an install is (macOS)

Apple silicon only, and the Linux install as is, minus the app menu entry and the icon:
`dirigent-<version>-macos-aarch64.tar.gz` holds the same `dirigent/` (built on `macos-15`), and the same
`install.sh` (it skips the `.desktop` file on macOS) puts it in `~/.local/lib/dirigent` and links
`~/.local/bin/dirigent`, which isn't on a Mac's default PATH. User data is in the Linux places too
(`~/.local/share/dirigent`, `~/.config/dirigent`), as developer tools on macOS mostly do.

```sh
d=$(mktemp -d) && curl -fsSL https://dirigent.sebba.dev/api/v0/download/stable/macos-aarch64 | tar xz -C "$d" && "$d/dirigent/install.sh"
```

There's no `.app` yet: it starts from a terminal (`dirigent`), and quits with it. Nor a Cua Driver (computer use,
below): macOS gives screen and accessibility access to a signed app, which nothing in the tarball is. Notifications go
through `osascript`, since macOS takes them only from an app bundle: they have no buttons, and a click doesn't open the
thread.

`install.sh --headless` makes a Mac a remote host as it does a Linux machine, with launchd in systemd's place: the
LaunchAgent `~/Library/LaunchAgents/dev.sebba.dirigent.plist` starts the service through the user's login shell
when they log in (`RunAtLoad`), and again if it fails (`KeepAlive`, not after a clean exit). The script loads it
into the user's login session at once (`launchctl bootstrap gui/<uid>`), or says it starts at the next login when
there is none (over ssh on a Mac nobody is logged in to). An agent is per user and needs no root, but only runs
while that user is logged in: a Mac nobody sits at needs automatic login. Uninstalling:
`launchctl bootout gui/$(id -u)/dev.sebba.dirigent`, then the plist, the link and the directory.

Without an Apple developer account nothing is signed or notarized, and it doesn't need to be: Apple silicon
runs any binary with an ad-hoc signature (`codesign --sign -`, which the release job makes sure of), and
Gatekeeper only checks files marked as quarantined, which browsers do and curl, tar and the app's own updates
don't. A tarball downloaded with a browser does get marked: `xattr -dr com.apple.quarantine <dir>` before
installing, or use the curl line.

None of it is tested by us (no Mac): CI only proves it builds.

## What an install is (Android)

`dirigent-<version>-arm64-v8a.apk`: the app alone, for Android 9 and newer. A phone is no host. It runs no service
and has no `local` (`net::RUNS_A_SERVICE`), and connects to the user's hosts over Tailscale or `wss://` (Remote
hosts, below). `ssh://` needs an `ssh`, which Android has not.

```sh
nix develop .#android -c packaging/android/build.sh   # prints the APK's path, in target/android/
adb install -r <the APK>
```

`dirigent_android` is the library that Android loads, and only hands over to `dirigent_desktop::android_main`. The
APK is that library, gpui's one Java class (`GpuiActivity`, from the gpui checkout) and `packaging/android/AndroidManifest.xml`,
put together without gradle. The dev shell has the SDK, the NDK and a JDK, all from nixpkgs. The service is linked
in, for the hosts, forge and settings code it shares with the app, and so is QuickJS, whose bindings need `bindgen`
on Android alone.

- **Signing.** Android updates an app only with an APK signed by the same key. Releases have their own (Making a
  release, below). On its own `build.sh` signs with a key it makes on its first run (`~/.android/dirigent.keystore`),
  so its APK doesn't install over a release: uninstall that first, or build a nightly version
  (`DIRIGENT_BUILD_VERSION`), an app beside it. `DIRIGENT_ANDROID_KEYSTORE` and
  `DIRIGENT_ANDROID_KEYSTORE_PASSWORD` name another key, which has to exist.
- **No updates by itself.** The app can't install an APK, so its build has no update url. Download a newer one
  (`…/api/v0/download/<channel>/android-aarch64`, on the phone) and open it: it installs over the old one.
- **Data** is the app's own (`/data/user/0/dev.sebba.dirigent/files/`), left out of Android's backups and of its copy to a
  new phone, as it has the hosts' API keys. Uninstalling removes it.
- **In the background** Android stops the app, and its connections go. It reconnects when it is opened again. So it
  shows no notifications, and Settings has no tab for them. From Android 15 on it has no network 5 s after another
  app is in front, the browser in a sign-in too. So the forge sign-in's last page, which the app serves, opens
  `dirigent://` to bring the app back, and the app tries the code until it has the network again, for about a minute
  (`dirigent_service/src/forge.rs`).
- **Not there yet:** emoji on Android 13 and newer (the system's emoji font is in a format gpui can't draw).

## Dirigent Nightly: an app of its own

A nightly build (a version with `-nightly.` in it, below; `dirigent_protocol::release::nightly`) is Dirigent
Nightly: it installs and runs next to a stable Dirigent, at the same time, and the two share nothing. Everything
above holds for it with these names in the place of the stable ones:

|                          | stable                                          | nightly                                        |
| ------------------------ | ----------------------------------------------- | ---------------------------------------------- |
| data dir                 | `~/.local/share/dirigent`                       | `~/.local/share/dirigent-nightly`              |
| config dir               | `~/.config/dirigent`                            | `~/.config/dirigent-nightly`                   |
| Windows data, config     | `%LOCALAPPDATA%\dirigent`, `%APPDATA%\dirigent` | `…\dirigent-nightly` in both                   |
| local service port       | 7777                                            | 7776                                           |
| install (Linux, macOS)   | `~/.local/lib/dirigent`                         | `~/.local/lib/dirigent-nightly`                |
| command                  | `dirigent`                                      | `dirigent-nightly`                             |
| service command          | `dirigent_service`                              | `dirigent_service-nightly`                     |
| systemd user unit        | `dirigent.service`                              | `dirigent-nightly.service`                     |
| LaunchAgent              | `dev.sebba.dirigent`                            | `dev.sebba.dirigent-nightly`                   |
| Windows `Run` value      | `Dirigent Service`                              | `Dirigent Nightly Service`                     |
| Windows AppUserModelID   | `dev.sebba.dirigent`                            | `dev.sebba.dirigent-nightly`                   |
| app menu entry           | `dirigent.desktop`, Dirigent                    | `dirigent-nightly.desktop`, Dirigent Nightly   |
| window class and title   | `dirigent`, Dirigent                            | `dirigent-nightly`, Dirigent Nightly           |
| install (Windows)        | `…\Programs\Dirigent`, its own `AppId`          | `…\Programs\Dirigent Nightly`, its own `AppId` |
| Android package          | `dev.sebba.dirigent`                            | `dev.sebba.dirigent.nightly`                   |
| Android link             | `dirigent://`                                   | `dirigent-nightly://`                          |
| folder right-click entry | Open in Dirigent                                | Open in Dirigent Nightly                       |
| icon                     | `dirigent.png` / `.ico`                         | `dirigent_nightly.png` / `.ico`                |

The app picks its dirs, port, window class and logo (`release::app`, `dirigent_service::port`); the installers
pick the rest: `install.sh` from the `nightly` file a nightly's tarball has next to it, `dirigent.iss` from the
version. Inside an install the files are named the same in both, but for the command on Windows
(`dirigent-nightly.exe`: both install dirs are on PATH there, which leaves `dirigent_desktop.exe` the one name
they share on it; nothing starts the app that way). So a nightly starts empty, as a first install
does: its own setup, proxy, hosts and threads (nothing comes from the stable install's). Its service being on 7776, another desktop reaches it as
`ws://<host>:7776/ws`.

Installing one is the stable line with `nightly` for `stable`:

```sh
d=$(mktemp -d) && curl -fsSL https://dirigent.sebba.dev/api/v0/download/nightly/linux-x86_64 | tar xz -C "$d" && "$d/dirigent/install.sh"
```

## Computer use (Cua Driver, sway)

The `computer` tool (Settings › Agent › Tools, on by default; `dirigent_agent/src/tools/computer.rs`) opens a screen for
an agent to run and operate GUI apps on, when it asks for one: nothing runs before that. Two things do the work.

[Cua Driver](https://github.com/trycua/cua) (MIT) operates the screen, as an MCP server of the thread: one
executable, `cua-driver[.exe]`, which the Windows and Linux installs ship next to the binaries.
`packaging/cua-driver.sh` downloads it from the driver's GitHub release for the release workflow, checks its
sha256 and fetches its license; the version and hashes are pinned there, and `nix/dirigent.nix` (`cuaDriver`) pins the
same version for the nix packages and the dev shell: bump both together. The driver moves
fast and drops things on dated notices, so an update is a release to try, not a number to raise: `testing.md` has
how. A private screen offers a named few of its tools and a guide of ours in the place of its own (`PRIVATE_TOOLS`,
`PRIVATE_GUIDE` in `computer.rs`), and the thread's panel shows the screen from the driver's recording and screenshots
(`Recorder`, `Recording`). All three are written against the pinned version and call the driver's tools by name
(`click`, `type_text`, `start_recording`): read them against a new one. Since 0.77 the driver's `mcp` lists those
tools only with `--legacy-mcp` (without it, packed ones such as `apps` and `computer`), a flag an
older driver refuses. The agent looks for the driver next to its own executable, then on PATH (macOS, a dev checkout:
the dev shell has it), and runs `cua-driver --version`: a machine without a driver that answers has no computer use,
and the agent that asks is told why; a driver that answers 0.77 or newer gets the flag. On macOS that is the user's own install
(`/bin/bash -c "$(curl -fsSL https://cua.ai/driver/install.sh)"`): its `CuaDriver.app` holds the permissions.
Untested by us, like the rest of the macOS build. Windows is untested too: the driver is what its release ships.
Its telemetry, update check and on-screen cursor are off, and it keeps its state under `<data dir>/screens/`,
which a service wipes as it starts. On Linux it needs `libX11`, `libXi` and `libxkbcommon`, which a desktop has and a
headless host may not.

In a Wayland session (`WAYLAND_DISPLAY` set) the driver is started with its Wayland backend on
(`CUA_DRIVER_RS_ENABLE_WAYLAND=1`): by itself it has that on for the compositors it knows (Hyprland, GNOME, KDE, sway,
niri), and on any other reaches X11 windows alone, through XWayland.
A value of that variable in the host's environment stays as it is, so `0` there turns the backend off again. The
backend works with what the compositor offers: on sway, wlroots' protocols and `wtype` to type (looked for on
PATH, so the driver's PATH gets the directory of the one we ship, where it isn't on it). On sway, input aimed at a window is
refused in the background; in the foreground, a click at a window without the focus only brings it forward, and
the next one lands. 0.84.0 to 0.87.0 refuse all input while an X11 window is open there, as if a password prompt were:
before you pin a newer one, open an X11 window on a sway desktop and click.
We ran it on sway alone: the driver's docs
(`concepts/platform-support`) say what it does on GNOME, KDE and Hyprland. In an X11 session it drives X11
windows, as before.

The driver can draw a cursor of its own on the screen, over the window it acts on. We start it without
(`--no-overlay`), and the thread's panel draws one on its picture of the screen instead. With the driver's cursor, a
click waits about a second for the cursor to get there, and the cursor is in the pictures the agent takes of the
screen: on sway the compositor draws it into the output, and on an X11 desktop without a compositor
those pictures are black where it rests. On macOS `mcp` is a client of the user's own driver, whose settings
decide, not the flag. 0.0.11's nightlies had the driver's cursor on the desktop, behind a `computer_cursor`
switch: a `config.toml` or a thread's `tools` may still name it, and nothing reads it.

`sway` makes a thread's private screen: a headless Wayland display of the thread's own, with one output of the
size asked for, which nobody sees but in the thread. Linux only. It runs on a config of ours (windows tile and
have no borders; no XWayland, so an app that needs X11 doesn't start there) in a directory of its own under the
temp dir (`dirigent-screen-<id>`, the owner's alone), which has its sockets and goes with it. The driver there is
given that display and nothing of the user's own: `HYPRLAND_INSTANCE_SIGNATURE` and `NIRI_SOCKET` are emptied
(it takes them for the compositor to talk to, and then sees nothing of the screen), and `DISPLAY`, so that
nothing it launches opens on the user's X display. It types with `wtype`. The nix
packages ship `sway` and `wtype` next to the binaries; the tarball doesn't, and takes them from PATH (packages of
those names on Debian, Ubuntu, Arch and Fedora; the dev shell has them). Where one is missing (Windows and macOS
too), an agent that asks for a private screen gets the machine's desktop in its place and is told to say so; the
thread's panel marks what happens on the desktop either way. A private screen's apps run in the user's session
in every other way (the same environment and session bus), so an app that is single-instance over D-Bus may open
in the copy already running on the desktop. Untried on a GNOME or KDE host, where the driver also looks for those
desktops' own helpers on that bus.

## The command line (`dirigent`)

`dirigent_cli`'s binary, a console program next to the app in every install (and `~/.local/bin/dirigent`):

```
dirigent [dir]        start the desktop (a running one gets the folder)
dirigent key …        API keys of the embedded service's public listener (below): add <name>, list, revoke <name>
dirigent login        sign this data dir in to the forge with a code (below); `dirigent logout`, `dirigent whoami`
```

`--data-dir` / `--config-dir` go first and apply to all of them. It finds the desktop next to its own (real)
path, so it works from an install, a nix package and `target/`.

## The agent's files

The agent is part of the service (`dirigent_agent`): an install ships nothing for it but the binaries. What it
reads is the user's, in the config dir:

```
agent.toml   compaction, MCP servers (`dirigent_agent/src/config.rs`); owner-only
AGENTS.md    the user's instructions, in every thread's system prompt
skills/      a directory per skill, each with its SKILL.md
```

and, in the data dir, `service.db` (the threads), `mcp-auth.json` (MCP sign-ins), `proxy.json` (the proxy),
`jobs/` (the logs of the commands agents run) and caches. Settings writes `agent.toml` and `proxy.json`; editing
them by hand works too, and applies to the next request.

`agent.toml` holds no key of Dirigent's, so a user can keep it in a repo and share it between machines. The keys
of an MCP server can stay out of it too: the values of `env` and `headers` may name an environment variable
(`${TOKEN}`) or a command (`!pass show token`).

Models come through a [CLIProxyAPI](https://github.com/router-for-me/CLIProxyAPI) the user runs, and only that
way: the setup and Settings › Proxy ask for its address and API key. Dirigent neither installs nor starts one.
The proxy is the host's and not the user's, so it is in the data dir: `proxy.json` has its `url`, its `api_key`
and, for Usage, its `management_key`.

0.0.10 kept the address and the API key in `agent.toml` (`[proxy]`, with `url` and `key`), and the management key
in `proxy.json` as `key`, which is still read as `management_key`. A start moves a `[proxy]` it finds in
`agent.toml` to `proxy.json` and takes it out of the file (`move_proxy` in `dirigent_agent/src/config.rs`), through
a link if the file is one. A `proxy.json` that already has an API key stays as it is, and the `[proxy]` only goes;
a management key 0.0.10 left there stays if it is for the same address. A save of `agent.toml` makes the move first,
should a start not have made it (the file did not parse then).

Up to 0.0.9 Dirigent ran pi, as a bundled runtime, and 0.0.10 brought an install over on its first start. That
migration is gone: a `service.db` as pi left it is refused with a line that says to start 0.0.10 on it once
(`Storage::open` in `dirigent_service/src/storage.rs`), and pi's agent dir (`<config dir>/agent`) is not read.
What is left of it in an install is the threads 0.0.10 could not convert whole. They are locked: they open and
fork, but take no more messages. And the backups 0.0.10 made beside the data and the config dir (`<dir>.bck`, with
a `migration.txt`): nothing removes them, they are the user's to delete.

A `--config-dir` instance without an `agent.toml` copies the real install's `agent.toml`, `AGENTS.md` and
`skills/`, and with them, if it has no proxy of its own, the proxy's address and API key into its own `proxy.json`,
the management key not.

## Remote hosts

A remote host runs `dirigent_service` (`install.sh --headless` or the Windows installer's task, above; the nix
package or the NixOS module below; a desktop's embedded service works the same) and a
desktop lists it in its `hosts.toml` (Settings › Hosts, or `<config dir>/hosts.toml` by hand; the file's header
has the forms). The service's agents reach the hosts in its own `hosts.toml` (the `dirigent` tool).

**One file for every machine.** `hosts.toml` can list the machine it is on, so the same file can go on all of them.
The entry for the machine's own service is another name for `local`. The desktop shows that host once, by the
entry's name, and has one connection to it. What it keeps of the host stays under `local`, whether the entry comes or
goes. The `dirigent` tool takes either name, and says which entry it is: `local (granite)`.

An entry is the machine's own (`Host::is_local` in `dirigent_service/src/hosts.rs`) if its address is one of these:

- `ws://` to this machine, by name or by IP address, at the port of its service (`DIRIGENT_PORT`, else 7777, or 7776
  for a nightly)
- the `[public] url` in the service's `service.toml`

Two services on one machine have different ports and public urls, so each finds its own entry. Dirigent doesn't
connect to find out: a public service may lack the login for its own address. Nor does it go by the `service_id` a
host tells on connect: that is in `service.db`, so a data dir copied to another machine has the same one. A name
that doesn't resolve yet, as before tailscale is up, is an offline host: Dirigent looks again before each connect,
until it finds that the entry is the machine's own.

When in doubt, an entry is another host, which shows the machine's threads a second time. That is so for an `ssh://`
address (a forwarded port of this machine can lead to another), for a service behind a TLS proxy without a
`[public] url`, and for a machine's second IPv4 address in one network. Every machine needs a version from 0.0.14 on.
Don't share `service.toml` as well: a machine with another's `[public] url` takes that one's entry for its own.

NixOS and Debian resolve a machine's own name to a loopback address where no service listens (127.0.0.2,
127.0.1.1). Dirigent connects to 127.0.0.1 instead, which is how one service on a machine reaches another by the
machine's name.

The ways to reach a host:

**Tailscale, no auth.** The service listens on loopback and its tailscale addresses, port 7777 (`DIRIGENT_PORT`;
`DIRIGENT_BIND` replaces the addresses: keep 127.0.0.1 among them, where a desktop looks for the machine's service),
never on a wildcard: anyone on the tailnet can use it. It asks tailscale
for its addresses (`tailscale ip`) as it starts and every 30 seconds from then on, or every minute where tailscale isn't
installed, so tailscale can start, log in or change them later. An address it can't listen on is logged once and tried
again each time (`dirigent_service/src/tailscale.rs`). With `DIRIGENT_BIND` it asks nothing. In `hosts.toml`:
`hetzner = "hetzner"` (or `"ws://hetzner.tail1234.ts.net:7777/ws"`).

**Over ssh, no auth: ssh is the auth.** `box = "ssh://[user@]host[:ssh port][/service port]"` (an ssh_config alias
works; the service port defaults to 7777). Dirigent runs the system `ssh -N -L 127.0.0.1:<free port>:127.0.0.1:7777
… host` (`BatchMode`, keepalives every 15 s, `ExitOnForwardFailure`) and connects through it to the service's
loopback listener, so nothing on the remote listens beyond loopback. `ssh host` has to work without prompts first: a
key (or agent), and the host in `known_hosts`. A desktop and its agents share one ssh per host; when ssh exits its
last stderr line shows in Settings › Hosts (under the host) and the next connect starts it again. It
stops when the host is removed and when Dirigent quits (`dirigent_service/src/tunnel.rs`).

**Public, with a reverse proxy: an API key per client.** On the remote, `<config dir>/service.toml` adds a listener
for a TLS proxy to forward to (we don't terminate TLS):

```toml
[public]
listen = "127.0.0.1:7778"
url = "wss://dirigent.example.com/ws"
```

and the proxy, e.g. Caddy (it passes websockets through as is):

```
dirigent.example.com {
    reverse_proxy 127.0.0.1:7778
}
```

Every upgrade on that listener needs `Authorization: Bearer <key>`, else 401; the loopback and tailscale listeners
stay open, whatever address the proxy connects from. Keys live in the service's `service.db`, as their sha256:

```sh
dirigent_service key add laptop   # prints dk_… once
dirigent_service key list
dirigent_service key revoke laptop
```

(`--data-dir` / `--config-dir` first, as for the service; `dirigent key …` for a desktop's embedded service.) A
revoked key is refused from its next connect; connections already open stay until they close (restart the service
to drop them). On the client: `prod = { url = "wss://dirigent.example.com/ws", key = "dk_…" }`, or Settings › Hosts ›
Add host › API key. `hosts.toml` is then a secret: Dirigent writes it owner-only (unix). A service hands its agents
the keys of the hosts its `hosts.toml` lists, so whoever can use a service can use those too.

**Public, with the forge account: no keys to hand around.** A data dir can be signed in to a forge account (one per
data dir: a desktop and its embedded service share it; `dirigent_service/src/forge.rs`). Sign the remote service in
with a device code, and the desktop in Settings › Forge providers (the browser; the only place in the app that signs
in or out: the leaderboard's Join and forge hosts send you there), or with `dirigent login`:

```sh
dirigent_service login    # prints a url and a code to enter there, in any browser
dirigent_service whoami
dirigent_service logout   # forgets it here; revoke Dirigent on the forge's account page to end it there
```

With `[public] url` set, the public listener then also takes forge tokens of **that same account**, minted by the
client for the host's address: `prod = { url = "wss://dirigent.example.com/ws", auth = "forge" }` (or Add host ›
forge account in Settings › Hosts). A token is a ten-minute JWT the forge signs for that address (its audience): the
service checks the forge's signature, the forge, Dirigent's app, the address and the account, so `[public] url`
must be the address clients use. Both sides normalize it the same way (`wss://h/ws`, `wss://h:443/ws` and
`WSS://H/ws` are one), but a different host name or path is a different audience: the 401 says which one the
service expects. The service only takes forge tokens while it is signed in; signed out, API keys only. Revoking
Dirigent on the forge stops new tokens at once; one already out lasts its ten minutes.

The forge sign-in's refresh token is in `<data dir>/forge.json` (owner-only), written at sign-in. It stays good
until Dirigent is revoked on the forge's account page or it goes 90 days unused (each use restarts the 90 days). A
refresh the forge refuses signs the data dir out, said in Settings › Forge providers and in `whoami`, until someone
signs in again. `forge.json` is a credential: a copy acts as that account wherever it is, so have each machine sign
in itself.

A host's CLIProxyAPI (Settings › Proxy) is in `<data dir>/proxy.json` (owner-only): its address, API key and
management key. That is a credential too: the proxy's management API hands out the tokens of every account behind it.
`DIRIGENT_FORGE_URL` and `DIRIGENT_FORGE_CLIENT_ID` point an instance at another forge or app (tests).

## Updates

Release builds check `https://dirigent.sebba.dev/api/v0/updates/<channel>/<platform>` every 5 minutes
(`dirigent_desktop/src/update.rs`, with `dirigent_service/src/update.rs`, which asks, downloads and verifies),
download a newer installer (Linux: the tarball) and its minisign signature,
and verify both; a download that stalls for 30 seconds fails and is retried at the next check. The update button
shows in the sidebar as soon as a newer release is found, its menu showing the download's progress until the
installer is verified. Restarting starts that installer and quits; it waits for Dirigent to exit, installs, and
starts it again:

- Windows: the setup exe, silently (`/UPDATE /WAITPID=<pid>`).
- Linux and macOS: the tarball, unpacked in `<data dir>/updates/`, then its
  `dirigent/install.sh --update <pid> <app args>`, which swaps the new `dirigent/` in for the old one. Its output
  goes to `<data dir>/logs/install.log`.

**A service on its own** (`dirigent_service`: a remote host) checks nothing by itself: a desktop does the asking.
It asks every host it is connected to, at connect and every 5 minutes, for the newer release that host could
install (`ClientMessage::CheckUpdate`; the service asks the update api of its own channel and platform then), and
lists the ones that have one in the update button's menu: `Update <host>`. A click tells the host to install
(`InstallUpdate`), at once or, while agents work there, when they are done, as the desktop's own restart waits
(the desktop has to stay open until then; a host that drops meanwhile is told when it is back). The service
downloads the installer to `<data dir>/updates-service/`, verifies it as the desktop does, and installs it. It
doesn't look at its threads again: one started while it downloads is cut off by the restart.

- Linux and macOS: the tarball's `dirigent/install.sh --update-service`, with `DIRIGENT_PREFIX` set to the prefix
  of the install it runs from. That swaps the directory, a headless install staying headless, and leaves the
  systemd unit or LaunchAgent as it is, but for `OOMPolicy=continue` and `Delegate=yes`, which it adds to a unit
  from before 0.0.13 (`systemctl --user daemon-reload` applies it to the running service). The service then shuts down as
  for a stop and becomes the new executable (`exec`): the same process, arguments and environment, so systemd,
  launchd or the terminal that started it keep it.
- Windows: the setup exe, unseen (`/VERYSILENT /SERVICE /WAITPID=<pid>`). The service exits, and the setup starts
  the new one, without arguments: a service started with `--data-dir` or `--config-dir` doesn't update this way.
  A desktop open on that PC is closed by the setup, and stays closed.

The host is gone for a moment and comes back as the new version; a failure is a toast with the service's reason.
Only a service from a release's install updates this way. The service a desktop embeds is updated with the
desktop, a nix package by nix, and a `dirigent_service` started from elsewhere (a build, an unpacked tarball) has
no install to update: these answer that they have nothing, and so does a service from before `CheckUpdate`.
Where a desktop is installed beside a service that runs on its own, each updates by itself: after the desktop's
update the menu offers the service's (on Windows the setup has restarted it already, with the task ticked). A
desktop gives a local service that isn't its own 2 seconds to come back before it starts the embedded one in its
place (`STANDALONE_LOCAL_SERVICE_RESTART_GRACE`), which is what a service restarting into its update needs.
A desktop can't tell a host anything across a change of the protocol (`dirigent_protocol::PROTOCOL`): for a
release that has one, update the hosts from the menu before the desktop.

The new version's installer always does the installing, and the update code ships inside every version, so both
can change in any release. What installs in the field rely on, and must stay compatible:

- the update url and the `Release` JSON (`dirigent_protocol/src/release.rs`; add fields, don't change them),
- the installer's `AppId`s (stable's and nightly's) and the flags the two `update.rs` pass it (a service's:
  `/SERVICE`),
- the tarball's layout (`dirigent/install.sh` at its root; a nightly's `dirigent/nightly`), `install.sh --update`'s
  arguments and `install.sh --update-service` with its `DIRIGENT_PREFIX`,
- an install's layout, `<prefix>/lib/<app>/` with `install.sh` in it: a service finds the install it runs from by
  it,
- the names in the table above (`release::app`, the nightly port): an install's data is found by them,
- the signing keys (`release::KEYS`; rotate by shipping the new key next to the old one first),
- the leaderboard api (`join`, `usage`, `me`, `leaderboard` under `/api/v0/` and their statuses;
  `dirigent_protocol/src/leaderboard.rs`'s types: add fields),
- Dirigent's forge app id (`dirigent_auth::CLIENT_ID`) and its redirect URI `http://127.0.0.1/forge/callback`:
  desktops in the field sign in as it.

The leaderboard broke this once, on purpose: 0.0.7 dropped joining through the api. 0.0.6 desktops lose the
leaderboard (their uploads get 401, they forget their player, Join fails; the board still shows) until they update,
sign in to the forge and Join again; their usage in between is back-filled, up to 30 days back
(`UPLOAD_DAYS` in `dirigent_desktop/src/leaderboard.rs`).

## Making a release

Master is always the next version, in draft: `[workspace.package] version` in `Cargo.toml` (semver) is the version
of the top `changelog.md` section, `## <version> (draft)`. Each section is a one-line summary, then a glanceable
list: a short line per change a user would notice, ending in a link to its forge change (`([#101])`, with
`[#101]: <change url>` under the section's list). The app shows the changelog after updating
(`dirigent_desktop/src/changelog.rs`).

**A nightly**, any time and as often as you like: Actions › Release › Run workflow, channel `nightly` (the
default). Nothing to edit first. It is a prerelease of the draft version named by the time of the run (UTC),
`0.0.10-nightly.202611151432`: semver puts each above the last one and all of them below `0.0.10` itself, and the
next version's nightlies (`0.0.11-nightly.…`) above those. Its changelog is the draft section as it stands. That
version is also what makes the build Dirigent Nightly (above).

**A stable release**, once per version:

1. Make the section final (`## <version> (draft)` becomes `## <version>`) and push to GitHub. The workflow
   refuses `stable` without a final section.
2. Actions › Release › Run workflow, channel `stable`.
3. Right after, bump the version for the next release (with `Cargo.lock` and the `cargoDeps` hash in `nix/dirigent.nix`)
   and open its `## <version> (draft)` section.

Channels are independent: each is a build of its own (the update url is baked in) with its own versions, and an
install only updates within its channel. A machine can have both; neither becomes the other. (The first installs
were on `beta`, which gets no more releases: they move to `stable` by installing its installer by hand.)

The other input, `platform`, is `all` or `android`: an Android release alone leaves the other platforms' channels
as they are. The workflow runs from any branch pushed to GitHub, so that tries a branch on a phone.

The workflow (`.github/workflows/release.yml`) works the version out once (its `version` job), then has a job per
platform. Each builds the desktop, the command line and the service with that version (`DIRIGENT_BUILD_VERSION`,
which becomes `dirigent_protocol::release::VERSION`; other builds are the workspace version) and the channel's update url baked
in (`DIRIGENT_BUILD_UPDATE_URL`; dev builds have none and never check), fetches Cua Driver
(`packaging/cua-driver.sh`; not on macOS), builds the installer (Windows) or the tarball (Linux, macOS) and runs
`dirigent_api publish`, which signs it and uploads it to the bucket, the channel file last. Android's job builds the
APK alone, in the flake's `android` shell and without the update url. If one job fails, re-run it alone ("Re-run failed jobs": it keeps
the run's version; re-running all jobs makes a new nightly). Not once a newer nightly is out: the re-run would point
its platform's channel back at the older one, so run a new nightly then. Testers download the latest from
`https://dirigent.sebba.dev/api/v0/download/<channel>/<windows-x86_64|linux-x86_64|macos-aarch64|android-aarch64>`. Unsigned by Authenticode for
now: SmartScreen asks once ("More info", "Run anyway"); updates aren't downloaded by a browser, so they don't ask.

Repository settings: variables `S3_ENDPOINT`, `S3_REGION`, `S3_BUCKET`; secrets `S3_ACCESS_KEY_ID`,
`S3_SECRET_ACCESS_KEY`, `DIRIGENT_SIGNING_KEY` (the text of the secret key file below), `ANDROID_KEYSTORE` (the
Android keystore below, in base64) and `ANDROID_KEYSTORE_PASSWORD`.

**The signing key.** `dirigent_api keygen <file>` writes a new secret key and prints its public key, which goes
into `release::KEYS`. The current secret key was generated on Seb's machine into
`~/.config/dirigent-release.key`: keep a copy somewhere safe. Losing it means shipping a new key to every
install with a release signed by the old one, which is then impossible.

**The Android key** signs the APKs, stable's and nightly's: a PKCS12 keystore with one RSA key, `dirigent`, made
with `keytool -genkeypair`. Android takes an update only from the same key, so losing it means that everyone
uninstalls the app, with its hosts, to get a newer one. It is on Seb's machine in
`~dirigent/.config/dirigent-release-android/` (`release.keystore`, `password`): keep a copy somewhere safe.

## The update api (`dirigent_api`)

The update endpoints hold no secrets: they read the public bucket. Run it behind the TLS proxy for
`dirigent.sebba.dev`, routing `/api/v0/` to it:

```sh
S3_ENDPOINT=https://fsn1.your-objectstorage.com S3_REGION=fsn1 S3_BUCKET=dirigent \
DIRIGENT_API_BIND=127.0.0.1:7790 dirigent_api serve
```

```text
dirigent_api serve
dirigent_api publish --channel stable --platform windows-x86_64 --version 0.1.0 [--notes TEXT] FILE
dirigent_api keygen FILE     a new signing key: the secret one to FILE, the public one printed
```

`publish` also takes `S3_ACCESS_KEY_ID`, `S3_SECRET_ACCESS_KEY` and `DIRIGENT_SIGNING_KEY` (the minisign secret
key file's text). `DIRIGENT_LOG` sets the log filter (default `info`).

It logs update checks with the client's version (`Dirigent/<version> (<platform>)`) only at `debug`.

**Counting installs.** With a db (`DIRIGENT_API_DB`, below) the api counts installs, and keeps nothing else of an
update check: no address, no id, no time finer than the day. An install's first check of a UTC day asks to be
counted, `?count=day`, or `?count=week` when it is also its first of the week, Monday to Sunday, UTC
(`release::Count`; the install keeps the day in `<data dir>/updates.counted`, a service in
`updates-service.counted`). A count adds one to a row of the `installs` table (`dirigent_api/src/installs.rs`)
for its `period` (`day` or `week`), the period's first day (`start`, `2026-11-23`), `kind` (`desktop`, or
`service` for a remote host's), `channel`, `platform` and `version`. The api counts only checks of a channel and
platform with a release, from our user agent, of a version no newer than that release; anyone can still forge a
count. An install saves the day before it asks, and asks for no count when it can't save it. Desktops estimate
users, desktops and services together estimate devices: someone with Dirigent on two machines is two users,
stable and nightly on one machine are two installs, a row in each channel, and a desktop and a headless service
on one machine are two devices. The install's clock says when a day or week starts, the api's which one it
counts in: an install whose clock runs ahead can count twice in one period and not in the next. Dev and nix
builds never check, and an install older than 0.0.12 checks without asking to be counted. The TLS proxy in front of the api must not log
addresses for `/api/v0/updates/`: with them, its logs identify the installs that the db can't.

```sql
-- users and devices per week, on stable
SELECT start, SUM(n) FILTER (WHERE kind = 'desktop') AS users, SUM(n) AS devices
FROM installs WHERE period = 'week' AND channel = 'stable' GROUP BY start ORDER BY start;
-- this week's users per version
SELECT channel, version, SUM(n) AS users FROM installs
WHERE period = 'week' AND start = date('now', '-6 days', 'weekday 1') AND kind = 'desktop'
GROUP BY channel, version ORDER BY users DESC;
```

Bucket layout: `releases/<channel>/<version>/<file>` (+ `.minisig`), never overwritten;
`channels/<channel>/<platform>.json`, the channel's current release. `S3_PREFIX=test/` puts all of it under `test/`,
for trying things out without touching real releases (`cargo run -p dirigent_api -- publish …` with the bucket keys
and a signing key).

On NixOS: import the flake's `nixosModules.dirigent_api` (`nix/modules/nixos/dirigent_api.nix`) and set `services.dirigent-api` (`enable`, `s3.endpoint`,
`s3.region`, `s3.bucket`; `bind` defaults to `127.0.0.1:7790`).

**The leaderboard** (the desktop's Usage modal, `dirigent_api/src/leaderboard.rs`) runs in the same api when it
has a db: a writable `DIRIGENT_API_DB`, the one piece of state the server has, worth a backup, which holds the
install counts too. On NixOS it's on, the db in `/var/lib/dirigent-api/`. Without a db it's off and the desktops
show it can't be reached. It holds no secret: desktops sign in to the forge themselves (Dirigent's public app, `dirigent_auth::CLIENT_ID`) and send a
forge JWT for the api's url (`DIRIGENT_API_URL`, default `https://dirigent.sebba.dev`: the url desktops use, no
trailing slash), which the api checks against `FORGE_URL`'s keys (default `https://forge.sebba.dev`) and
Dirigent's app (`DIRIGENT_FORGE_CLIENT_ID` overrides the compiled id). Its `sub`, the forge user id, is the
player. An upload or leave with a valid token of someone not on the board is 403 (the desktop forgets its player
then, and only then: a refused token is 401, no forge keys 503). Desktops use `https://dirigent.sebba.dev` (all
builds, dev and nix too), or `DIRIGENT_API_URL` at run time for tests.

## Nix (x86_64-linux)

The flake packages all three, each in a file of its own in `nix/packages/`: `dirigent_desktop` (the default),
`dirigent_service` for remote hosts, and `dirigent_api`. What they share is `nix/dirigent.nix` (the toolchain,
the sources, Cua Driver, the install's layout), which the dev shells take their toolchain, Cua Driver and gpui's
libraries from too. `nix run <flake url>#<name>` runs one (`apps`, from each package's `meta.mainProgram`), and
`nix profile install <flake url>#<name>` installs it. On NixOS the overlay adds them to `pkgs`:

```nix
nixpkgs.overlays = [ inputs.dirigent.overlays.default ]; # the flake, as an input of the system's
environment.systemPackages = [ pkgs.dirigent_desktop ];
```

The overlay builds them with the system's nixpkgs and the flake's toolchain (`rust-toolchain.toml`, through the
flake's rust-overlay, which it doesn't add to `pkgs`); the flake's own `packages` are the same files built with
its locked nixpkgs. Either way they link the sqlite that rusqlite bundles, as the releases do: the packages
opt out of nixpkgs' default of linking the system's libraries (`dontCargoUseSystemLibs` in `nix/dirigent.nix`).

The desktop and the service are laid out like an install: the binaries in `libexec/dirigent/`, next to Cua Driver
(patched to find its libraries in the store), sway and wtype, and symlinked into `bin/`. The desktop comes with
the `dirigent` command line, the app menu's entry (`share/applications/dirigent.desktop`, as `install.sh`
writes it but for `Exec` and `Icon`, which name `dirigent_desktop` on PATH and the icon theme's `dirigent`) and its icon
(`share/icons/hicolor/scalable/apps/dirigent.svg`). The service comes alone, as a headless install does: its
commands are its own (`dirigent_service key …`, `dirigent_service login`). Nix builds never self-update: no
update url is baked in, and a service only updates the install it runs from, which it finds by
`lib/dirigent/install.sh` (`update::install_prefix`), not in a package. The desktop needs a Vulkan driver: on
NixOS `hardware.graphics.enable`; elsewhere nix's vulkan-loader may not find the system's drivers (nixGL).

One hash follows the lockfile: `cargoDeps` in `nix/dirigent.nix` (Cargo.lock). After changing it, set the hash
to `lib.fakeHash` and run `nix build .#dirigent_service`, which doesn't build gpui; it prints the right hash.

### A remote host on NixOS (`nixosModules.dirigent_service`)

`nix/modules/nixos/dirigent_service.nix` makes a NixOS machine a remote host as `install.sh --headless` does
(above): the service of one user, in their systemd user manager (`systemctl --user status dirigent`), which
lingers so that it starts with the machine. Not a system user of its own: its agents work in that user's projects,
with their files, keys and tools, and find those on the PATH of the user's login shell, which starts it as the
install's unit does. The package goes on PATH, for the user's `dirigent_service key …` and `dirigent_service login`.

```nix
imports = [ inputs.dirigent.nixosModules.dirigent_service ];
services.dirigent = {
  enable = true;
  user = "alice";
  settings.mcp.github = {
    url = "https://api.githubcopilot.com/mcp/";
    headers.Authorization = ''!echo "Bearer $(cat /run/agenix/github-token)"''; # a command's output
  };
  proxyFile = config.age.secrets.dirigent-proxy.path; # owned by alice
};
```

What an option declares is linked into the user's dirs (`~/.config/dirigent`, `~/.local/share/dirigent`: an
`XDG_CONFIG_HOME` or `XDG_DATA_HOME` of the user's own is not followed), by user tmpfiles at boot and at each
switch, and read anew by the running service as it needs it. The link deletes what was there: move a file's
contents into its option first. An option left unset leaves its file to the app:

| file                                 | option          | linked to                                                             |
| ------------------------------------ | --------------- | --------------------------------------------------------------------- |
| `agent.toml`                         | `settings`      | the store: no keys (a command, `!cat …`, or a `${VAR}` instead)       |
| `AGENTS.md`                          | `instructions`  | the store                                                             |
| `skills/<name>`                      | `skills.<name>` | a directory, in the store; the user's own skills stay beside it       |
| `proxy.json` (data dir)              | `proxyFile`     | a secret's file (sops-nix, agenix) the user can read, never the store |
| `mcp-auth.json`, `forge.json` (data) | none            | sign-ins the service writes: Settings › MCP servers, `login`          |

A declared file can't be changed from Settings, which shows what it holds with the controls locked. The service
refuses a save or a removal too, naming the link (`…/agent.toml (a link to /nix/store/…-agent.toml) is set by your
nix config: change it there`). The same goes for a desktop's `config.toml` and `hosts.toml` that home-manager links.
What counts is where the link ends: in `/nix/store`, or in `/run` but for its `media` (`declared` in
`dirigent_agent/src/config.rs`). One that ends in a file of the user's (`mkOutOfStoreSymlink`) stays editable. A link
stays when its option goes: delete it.
`service.toml` and `hosts.toml` stay the user's to edit.

A switch leaves a running service as it is (`restartIfChanged = false`), as a restart would cut off the agents at
work: `systemctl --user restart dirigent` takes a new package. It never updates itself (above). `nix flake check`
runs it in a VM (`nix/tests/dirigent_service.nix`): try it there, not on a machine of ours, as with `install.sh`.

Not built yet: an AUR package could repackage the Linux tarball (pacman would then update it, so its installs
shouldn't self-update).

## The icon

`dirigent_desktop/assets/dirigent.png` (1000 px) is the source; `dirigent.ico` is made from it with PNG entries
from 64 px up and bitmaps below. The nightly's source is `dirigent_nightly.svg` (the welcome screen draws it, as it
does `dirigent.svg`): `magick -background none dirigent_nightly.svg -resize 1000x1000 -depth 8 -strip
dirigent_nightly.png`, then its `.ico` the same way (`PNG32:` keeps the entries RGBA, which an image of few
colours wouldn't be):

```sh
for s in 256 128 96 64 48 40 32 24 20 16; do magick dirigent.png -filter Lanczos -resize ${s}x$s -strip PNG32:i$s.png; done
icotool -c -o dirigent.ico --raw=i256.png --raw=i128.png --raw=i96.png --raw=i64.png i48.png i40.png i32.png i24.png i20.png i16.png
```
