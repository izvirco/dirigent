use crate::desktop::DesktopEnv;
use crate::mcp::{Added, Client, Server, Servers, Watch};
use crate::session::{CODEMODE, Session};
use crate::tool::{Call, Tool, ToolOutput, ToolSpec};
use crate::{Out, Screen};
use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::hash::{DefaultHasher, Hasher};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use tokio::process::{Child, Command};
use tokio_util::sync::CancellationToken;

pub const COMPUTER: &str = "computer";
const WAYLAND_BACKEND: &str = "CUA_DRIVER_RS_ENABLE_WAYLAND";
const IPC: &str = "sway.sock";

const LOOKS: [&str; 2] = ["get_desktop_state", "get_window_state"];
const SETTLE: Duration = Duration::from_millis(250);
const RECORDING_START: Duration = Duration::from_secs(3);
const POLL: Duration = Duration::from_millis(150);
const LABEL_CHARS: usize = 48;
const WIDTH: u32 = 1440;
const HEIGHT: u32 = 900;
const SIZES: std::ops::RangeInclusive<f64> = 16.0..=8192.0;
const START: Duration = Duration::from_secs(5);

const PRIVATE_TOOLS: [&str; 13] = [
    "get_desktop_state",
    "get_window_state",
    "click",
    "hover",
    "scroll",
    "drag",
    "type_text",
    "press_key",
    "launch_app",
    "kill_app",
    "list_windows",
    "clipboard_read",
    "clipboard_write",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Where {
    Private,
    Desktop,
}

impl Where {
    fn server(self) -> &'static str {
        match self {
            Self::Private => "private_screen",
            Self::Desktop => "user_desktop",
        }
    }
}

impl fmt::Display for Where {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Private => "private",
            Self::Desktop => "desktop",
        })
    }
}

const PRIVATE_GUIDE: &str = "\
A private screen is a Wayland display under sway, a tiling window manager: a window fills the screen, a second one shares it side by side, and none has a title bar. It takes Wayland apps only: one that needs X11 doesn't start. Input aimed at a window (`pid`, `window_id`) is refused. So operate it by its pixels:
- See it: `get_desktop_state({})` answers with the screen's picture: pass the image block in its `content` to `image()`.
- Act on it with `target: {kind: \"desktop\", display_id: \"primary\"}` and the `x`, `y` you read off your latest picture of the screen (`get_desktop_state`): `click` (`button: \"right\"` for a right click, `count: 2` for a double click), `hover`, `scroll` (`direction`, `amount`), `drag` (`from_x`, `from_y`, `to_x`, `to_y`), `type_text` (`text`) and `press_key` (`key`, and `modifiers: [\"ctrl\"]` for a shortcut). Keys go to the focused window: the one that opened last, or the one you clicked into since. `target` goes alone: with `scope`, `pid` or `window_id` next to it the call is refused.
- See what it did: take the picture after the action in the same script (it is held a moment for the app to draw; after something slower, an animation, look again), or in a later message. Not in another tool call of the same message: those run at the same time, and the picture shows the screen as it was before.
- An action here always answers `effect: \"unverifiable\"`, which says nothing: the picture is the check. A refused call doesn't throw: its result has `isError: true` and the reason in `content[0].text`.
- A cheaper look, for reading: `get_desktop_state({region: {x, y, width, height}, display_only: true})` answers with that part of the screen alone. Don't click by its pixels: an action's `x` and `y` stay those of your last whole picture. `max_image_dimension` answers with a smaller picture of it all, and until your next one an action's `x` and `y` are taken as pixels of that one. A `region` always counts the screen's own pixels.
- A window: `list_windows({})` has each one's `pid` and `window_id`, `get_window_state` its picture and, where the app has one (many here don't), its accessibility tree.
- What `describeTool` says of a tool is the driver's text, written for a desktop: where it prefers an `element_token` to pixels, or names a tool this screen doesn't have (`run_steps`, `list_apps`), go by this guide.";

fn program(name: &str) -> Option<PathBuf> {
    let file = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    let shipped = std::env::current_exe().ok().and_then(|exe| Some(exe.parent()?.join(&file)));
    let on_path = || std::env::split_paths(&std::env::var_os("PATH")?).map(|dir| dir.join(&file)).find(|path| path.is_file());
    shipped.filter(|path| path.is_file()).or_else(on_path)
}

#[derive(Clone)]
struct Driver {
    command: PathBuf,
    /// From 0.77 its `mcp` lists packed tools (such as `apps` and `computer`), not the ones we call by name
    /// (`click`, `start_recording`), unless asked for those with `--legacy-mcp`: a flag an older one refuses.
    packs: bool,
}

/// Whether the driver whose `--version` said `said` ("cua-driver 0.78.0") packs its tools. One that says something else
/// is taken for a newer one.
fn packs(said: &str) -> bool {
    let mut numbers = said.split_whitespace().last().unwrap_or_default().split('.').map(str::parse::<u32>);
    match (numbers.next(), numbers.next()) {
        (Some(Ok(major)), Some(Ok(minor))) => (major, minor) >= (0, 77),
        _ => true,
    }
}

async fn driver() -> Result<Driver> {
    static FOUND: tokio::sync::OnceCell<Driver> = tokio::sync::OnceCell::const_new();
    let find = || async {
        let Some(command) = program("cua-driver") else {
            bail!(
                "Cua Driver, which operates the screen, isn't installed on this machine (`cua-driver` is not on PATH: \
                 https://cua.ai/docs/cua-driver/quickstart)"
            );
        };
        let mut check = Command::new(&command);
        check.arg("--version").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
        // No console window flashing up from a GUI app.
        #[cfg(windows)]
        check.creation_flags(0x0800_0000);
        let why = match tokio::time::timeout(START, check.output()).await {
            Ok(Ok(output)) if output.status.success() => {
                return Ok(Driver { packs: packs(&String::from_utf8_lossy(&output.stdout)), command });
            }
            Ok(Ok(output)) => {
                let said = String::from_utf8_lossy(&output.stderr);
                format!("{}: {}", output.status, said.trim().lines().last().unwrap_or_default())
            }
            Ok(Err(e)) => e.to_string(),
            Err(_) => format!("no answer in {} s", START.as_secs()),
        };
        bail!("Cua Driver doesn't run on this machine ({}): {why}", command.display())
    };
    FOUND.get_or_try_init(find).await.cloned()
}

const RUN_UNTIL_EOF_OR_SIGNAL_THEN_REMOVE_DIR: &str =
    r#"trap : TERM INT HUP; "$@" & screen=$!; read -r _; kill "$screen" 2>/dev/null; wait "$screen"; rm -rf "$0""#;
const LISTENS: Duration = Duration::from_millis(20);

struct Display {
    socket: PathBuf,
    hold: Child,
}

impl Display {
    fn sway() -> Result<PathBuf, &'static str> {
        if !cfg!(target_os = "linux") {
            return Err("private screens are made on Linux only");
        }
        if program("wtype").is_none() {
            return Err("wtype is not installed");
        }
        program("sway").ok_or("sway is not installed")
    }

    async fn start(sway: &Path, width: u32, height: u32) -> Result<Self> {
        let dir = std::env::temp_dir().join(format!("dirigent-screen-{}", crate::short_id(8)));
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700).create(&dir)?;
        #[cfg(not(unix))]
        std::fs::create_dir(&dir)?;
        let config = dir.join("config");
        let lines = format!(
            "output * resolution {width}x{height}\ndefault_border none\nfocus_follows_mouse no\nxwayland disable\nswaybg_command -\n"
        );
        let mut hold = Command::new("sh");
        // sway up to 1.9 exits where the NVIDIA module is loaded, whatever it draws with.
        hold.args(["-c", RUN_UNTIL_EOF_OR_SIGNAL_THEN_REMOVE_DIR]).arg(&dir).arg(sway).args(["--unsupported-gpu", "-c"]).arg(&config);
        hold.env("XDG_RUNTIME_DIR", &dir).env("SWAYSOCK", dir.join(IPC)).env_remove("WAYLAND_DISPLAY").env_remove("DISPLAY");
        hold.envs([("WLR_BACKENDS", "headless"), ("WLR_RENDERER", "pixman"), ("WLR_LIBINPUT_NO_DEVICES", "1")]);
        hold.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null());
        let hold = match std::fs::write(&config, lines).and_then(|()| hold.spawn()) {
            Ok(hold) => hold,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&dir);
                bail!("sway did not start: {e}");
            }
        };
        let listens = async {
            loop {
                if let Some(socket) = wayland_socket(&dir) {
                    break socket;
                }
                tokio::time::sleep(LISTENS).await;
            }
        };
        let Ok(socket) = tokio::time::timeout(START, listens).await else {
            Self::stop(hold, &dir).await;
            bail!("sway did not start");
        };
        Ok(Self { socket, hold })
    }

    async fn end(self) {
        Self::stop(self.hold, &self.socket).await;
    }

    async fn stop(mut hold: Child, screen: &Path) {
        drop(hold.stdin.take());
        if tokio::time::timeout(START, hold.wait()).await.is_err() {
            tracing::warn!("computer: the Wayland display {} is slow to end", screen.display());
        }
    }
}

fn wayland_socket(dir: &Path) -> Option<PathBuf> {
    let numbered =
        |name: &str| name.strip_prefix("wayland-").is_some_and(|number| !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()));
    let names = std::fs::read_dir(dir).ok()?.flatten().filter_map(|entry| entry.file_name().into_string().ok());
    names.filter(|name| numbered(name)).map(|name| dir.join(name)).next()
}

fn path_led_by(dir: &Path, path: Option<&OsStr>) -> Option<OsString> {
    let dirs: Vec<PathBuf> = path.into_iter().flat_map(std::env::split_paths).collect();
    if dirs.iter().any(|on_path| on_path == dir) {
        return None;
    }
    std::env::join_paths(std::iter::once(dir.to_owned()).chain(dirs)).ok()
}

fn escape_for_resolve(value: &str) -> String {
    value.replace('$', "$$")
}

fn entry(driver: &Driver, desktop: &DesktopEnv, place: Where, home: &Path, display: Option<&Path>) -> Server {
    let mut env = vec![("CUA_TELEMETRY_ENABLED", "0".to_owned()), ("CUA_DRIVER_RS_UPDATE_CHECK", "0".to_owned())];
    let path = |path: &Path| escape_for_resolve(&path.to_string_lossy());
    if !cfg!(target_os = "macos") {
        env.push(("CUA_DRIVER_RS_HOME", path(home)));
    }
    if let Some(socket) = display {
        env.extend([("WAYLAND_DISPLAY", path(socket)), ("SWAYSOCK", path(&socket.with_file_name(IPC)))]);
        env.extend([(WAYLAND_BACKEND, "1".to_owned()), ("XDG_SESSION_TYPE", "wayland".to_owned()), ("DISPLAY", String::new())]);
        // The driver takes these, of the user's own session, for the compositor it talks to.
        env.extend([("HYPRLAND_INSTANCE_SIGNATURE", String::new()), ("NIRI_SOCKET", String::new())]);
    } else if desktop.has("WAYLAND_DISPLAY") && std::env::var_os(WAYLAND_BACKEND).is_none() {
        env.push((WAYLAND_BACKEND, "1".to_owned()));
    }
    // The driver types on a Wayland display with `wtype`, which it looks for on PATH alone.
    let wtype = program("wtype");
    let shipped = wtype.as_deref().and_then(Path::parent);
    if let Some(led) = shipped.and_then(|dir| path_led_by(dir, std::env::var_os("PATH").as_deref())) {
        env.push(("PATH", path(Path::new(&led))));
    }
    let description = match place {
        Where::Private => {
            "Operate the apps on this thread's private screen by its pixels: launch them, see the screen, click, type, scroll, drag and press keys."
        }
        Where::Desktop => {
            "Operate the apps on the user's desktop: list and launch apps, read a window's accessibility tree and screenshot, click, type, scroll and press keys, in the background where the app allows."
        }
    };
    let mut args = vec!["mcp".to_owned(), "--no-overlay".to_owned()];
    if driver.packs {
        args.push("--legacy-mcp".to_owned());
    }
    Server {
        command: Some(driver.command.to_string_lossy().into_owned()),
        args,
        env: env.into_iter().map(|(name, value)| (name.to_owned(), value)).collect(),
        description: Some(description.into()),
        ..Server::default()
    }
}

fn how(place: Where, scripts: bool) -> String {
    let server = place.server();
    let watched = "The user watches what you do there in this thread.";
    if !scripts {
        return format!(
            "Operate it with the `mcp__{server}__…` tools you have now: a screenshot comes as an image in a tool's result. {watched}"
        );
    }
    let guide = if place == Where::Private { "this screen's guide" } else { "the driver's guide" };
    format!(
        "Operate it from codemode with the `mcp__{server}__…` tools: `describeNamespace(\"mcp__{server}\")` has {guide} and the tool \
         names. A screenshot is an image block of a tool's result: pass it to `image()` to see it. {watched}"
    )
}

struct Open {
    recording: Arc<Recording>,
    display: Option<Display>,
}

impl Open {
    async fn close(self, place: Where, mcp: &Servers) {
        mcp.remove(place.server()).await;
        self.recording.stop();
        if let Some(display) = self.display {
            display.end().await;
        }
    }
}

pub struct Computer {
    session: Weak<Session>,
    open: tokio::sync::Mutex<HashMap<Where, Open>>,
    shown: Shown,
}

#[derive(Deserialize)]
struct Input {
    screen: Where,
    action: Option<Action>,
    width: Option<f64>,
    height: Option<f64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Action {
    Open,
    Close,
}

impl Computer {
    pub fn new(session: Weak<Session>) -> Self {
        Self { session, open: Default::default(), shown: Default::default() }
    }

    async fn open(&self, session: &Session, open: &mut HashMap<Where, Open>, mut place: Where, width: u32, height: u32) -> Result<String> {
        let driver = driver().await?;
        let (mut stood_in, mut display) = (String::new(), None);
        if place == Where::Private && !open.contains_key(&place) {
            match Display::sway() {
                Ok(sway) => match Display::start(&sway, width, height).await {
                    Ok(started) => display = Some(started),
                    Err(e) => bail!(
                        "The private screen didn't open: {e}. Try again, and tell the user if it still doesn't: their desktop is \
                         not yours to take in its place."
                    ),
                },
                Err(why) => {
                    place = Where::Desktop;
                    stood_in = format!(
                        "No private screen can be made on this machine ({why}), so this is the user's desktop in its place: tell them so. "
                    );
                }
            }
        }
        let how = how(place, session.is_on(CODEMODE));
        if let Some(opened) = open.get(&place) {
            let at =
                opened.display.as_ref().map(|display| format!(" (`WAYLAND_DISPLAY={}`)", display.socket.display())).unwrap_or_default();
            return Ok(format!("{stood_in}The {place} screen is open already{at}. {how}"));
        }
        let desktop = crate::desktop::now().await;
        if place == Where::Desktop && cfg!(target_os = "linux") && !desktop.has_a_display() {
            bail!("{stood_in}This machine has no desktop session.");
        }
        let dir = session.env.dirs.data.join("screens").join(&session.env.thread_id).join(place.to_string());
        let update = {
            let session = self.session.clone();
            move |screen| {
                if let Some(session) = session.upgrade() {
                    session.emit(Out::Screen(screen));
                }
            }
        };
        let recording = Recording::new(dir.join("recording"), self.shown.clone(), place == Where::Desktop, update);
        let socket = display.as_ref().map(|display| display.socket.clone());
        let with = Added {
            only: socket.as_ref().map(|_| PRIVATE_TOOLS.map(str::to_owned).to_vec()),
            instructions: socket.as_ref().map(|_| PRIVATE_GUIDE.to_owned()),
            watch: Some(Arc::new(Recorder { recording: recording.clone(), acted: Mutex::default(), refused: AtomicBool::default() })),
            leave_started: place == Where::Desktop,
        };
        let server = place.server();
        if let Err(e) = session.mcp.add(server, entry(&driver, &desktop, place, &dir.join("driver"), socket.as_deref()), with).await {
            recording.stop();
            if let Some(display) = display {
                display.end().await;
            }
            bail!("{stood_in}{e}");
        }
        open.insert(place, Open { recording, display });
        let Some(socket) = socket else {
            return Ok(format!(
                "{stood_in}The user's desktop is open to you. {how} It is the screen they are working on: act only on what they asked \
                 for, and leave their other windows as they are. An app you launch here stays open when this screen closes: end it \
                 yourself if it was only for your work."
            ));
        };
        let (socket, ipc) = (socket.display(), socket.with_file_name(IPC));
        let ipc = ipc.display();
        Ok(format!(
            "Your private screen is open: a Wayland display of this thread's own (`WAYLAND_DISPLAY={socket}`, {width}x{height}), which \
             nobody sees but in this thread. {how}\n\
             Start apps on it with `mcp__{server}__launch_app`, or from bash, in the background, with `env -u DISPLAY \
             WAYLAND_DISPLAY={socket} SWAYSOCK={ipc} <command>`: anything started without that opens on the user's desktop, and a \
             `swaymsg` without it talks to the user's own sway.\n\
             {PRIVATE_GUIDE}\n\
             The screen closes, with the apps on it, when the thread has been idle for a while; open it again then."
        ))
    }

    pub(crate) async fn close_all(&self, mcp: &Servers) {
        let mut open = self.open.lock().await;
        for (place, screen) in open.drain() {
            screen.close(place, mcp).await;
        }
    }
}

#[async_trait]
impl Tool for Computer {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            snippet: Some("Open a private screen, or the user's desktop, to run and operate GUI apps (see windows, click, type)".into()),
            ..ToolSpec::new(
                COMPUTER,
                "Open a screen to run and operate GUI apps on, when a task needs one: a `private` screen of this thread's own, or the \
                 user's `desktop`. Prefer the private one for your own work; use the desktop when the user asks for it or the task is \
                 about what is on their screen. Opening one gives you the tools to see and operate it.",
                json!({
                    "type": "object",
                    "properties": {
                        "screen": {
                            "type": "string",
                            "enum": ["private", "desktop"],
                            "description": "`private`: an invisible screen of this thread's own, for your own work (trying an app or a \
                                            page, testing a UI). `desktop`: the user's real desktop, when they ask for it or the task \
                                            is about what is on their screen.",
                        },
                        "action": {
                            "type": "string",
                            "enum": ["open", "close"],
                            "description": "`open` (default) the screen, or `close` it. A private screen closes with the apps on \
                                            it; the apps on the desktop stay open, the ones you launched there too.",
                        },
                        "width": { "type": "number", "description": format!("A private screen's width in pixels (default {WIDTH}).") },
                        "height": { "type": "number", "description": format!("A private screen's height in pixels (default {HEIGHT}).") },
                    },
                    "required": ["screen"],
                }),
            )
        }
    }

    async fn call(&self, input: Value, _call: &Call) -> Result<ToolOutput> {
        let input: Input = serde_json::from_value(input)?;
        let session = self.session.upgrade().ok_or_else(|| anyhow!("the thread was unloaded"))?;
        let size = |asked: Option<f64>, usual: u32, name: &str| match asked {
            Some(asked) if !SIZES.contains(&asked) => bail!("`{name}` must be between {} and {} pixels", SIZES.start(), SIZES.end()),
            asked => Ok(asked.map_or(usual, |asked| asked.round() as u32)),
        };
        let (width, height) = (size(input.width, WIDTH, "width")?, size(input.height, HEIGHT, "height")?);
        let screen = input.screen;
        let mut open = self.open.lock().await;
        let said = match input.action {
            Some(Action::Close) => match open.remove(&screen) {
                Some(opened) => {
                    opened.close(screen, &session.mcp).await;
                    match screen {
                        Where::Private => "Closed the private screen, and the apps on it.".to_owned(),
                        Where::Desktop => {
                            "Closed the desktop screen. The apps on it stay open, the ones you launched there too.".to_owned()
                        }
                    }
                }
                None => format!("The {screen} screen wasn't open."),
            },
            _ => self.open(&session, &mut open, screen, width, height).await?,
        };
        Ok(ToolOutput::text(said))
    }
}

pub fn forget_screens(dirs: &crate::config::Dirs) {
    let _ = std::fs::remove_dir_all(dirs.data.join("screens"));
}

struct Recorder {
    recording: Arc<Recording>,
    acted: Mutex<Option<Instant>>,
    /// The driver refuses to record while the desktop is locked: the next call asks again.
    refused: AtomicBool,
}

impl Recorder {
    async fn record(&self, client: &Client) {
        let dir = match self.recording.begin() {
            Ok(dir) => dir,
            Err(e) => return tracing::warn!("computer: no directory to record into: {e}"),
        };
        let arguments = json!({"output_dir": dir.to_string_lossy(), "include_accessibility_tree": false});
        let answer = client.call_tool("start_recording", arguments, RECORDING_START, &CancellationToken::new()).await;
        let refused = answer.as_ref().is_ok_and(|result| result["isError"] == true);
        self.refused.store(refused, Ordering::Relaxed);
        if refused || answer.is_err() {
            tracing::warn!("computer: start_recording failed: {answer:?}");
        }
    }
}

#[async_trait]
impl Watch for Recorder {
    async fn connected(&self, client: &Client) {
        self.record(client).await;
    }

    async fn call_starts(&self, client: &Client, tool: &str, _input: &Value, call: &Call) {
        if self.refused.swap(false, Ordering::Relaxed) {
            self.record(client).await;
        }
        if LOOKS.contains(&tool) {
            loop {
                let since = self.acted.lock().unwrap().map(|acted| acted.elapsed());
                let Some(wait) = since.and_then(|since| SETTLE.checked_sub(since)).filter(|wait| !wait.is_zero()) else { break };
                tokio::select! {
                    () = tokio::time::sleep(wait) => {}
                    () = call.cancel.cancelled() => break,
                }
            }
        } else {
            *self.acted.lock().unwrap() = Some(Instant::now());
        }
        self.recording.calls(true);
    }

    fn call_ended(&self, tool: &str, result: Option<&Value>) {
        if !LOOKS.contains(&tool) {
            *self.acted.lock().unwrap() = Some(Instant::now());
        }
        if let Some(result) = result.filter(|_| LOOKS.contains(&tool)) {
            self.recording.looked(result);
        }
        self.recording.calls(false);
    }
}

type Shown = Arc<Mutex<Option<u64>>>;

struct Recording {
    root: PathBuf,
    shown: Shown,
    desktop: bool,
    update: Box<dyn Fn(Screen) + Send + Sync>,
    reading: Mutex<Reading>,
}

#[derive(Default)]
struct Reading {
    dir: Option<PathBuf>,
    recordings: u32,
    begun: HashSet<String>,
    done: HashSet<String>,
    running: usize,
    poll: Option<tokio::task::JoinHandle<()>>,
}

impl Recording {
    fn new(root: PathBuf, shown: Shown, desktop: bool, update: impl Fn(Screen) + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self { root, shown, desktop, update: Box::new(update), reading: Mutex::default() })
    }

    fn begin(&self) -> std::io::Result<PathBuf> {
        let mut reading = self.reading.lock().unwrap();
        reading.recordings += 1;
        let dir = self.root.join(reading.recordings.to_string());
        reading.begun.clear();
        reading.done.clear();
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        reading.dir = Some(dir.clone());
        Ok(dir)
    }

    fn calls(self: &Arc<Self>, started: bool) {
        {
            let mut reading = self.reading.lock().unwrap();
            reading.running = if started { reading.running + 1 } else { reading.running.saturating_sub(1) };
            if reading.running > 0 {
                let this = Arc::downgrade(self);
                reading.poll.get_or_insert_with(|| {
                    tokio::spawn(async move {
                        loop {
                            tokio::time::sleep(POLL).await;
                            let Some(recording) = this.upgrade() else { return };
                            recording.read();
                        }
                    })
                });
                return;
            }
            if let Some(poll) = reading.poll.take() {
                poll.abort();
            }
        }
        self.read();
    }

    fn looked(&self, result: &Value) {
        let is_a_part = result.pointer("/structuredContent/screenshot_region").is_some_and(|region| !region.is_null());
        if is_a_part {
            return;
        }
        let blocks = result.get("content").and_then(Value::as_array);
        let block = blocks.into_iter().flatten().find(|block| block["type"] == "image" && block["mimeType"] == "image/png");
        let path = result.pointer("/structuredContent/screenshot_file_path").and_then(Value::as_str).map(Path::new);
        let png = match (block.and_then(|block| block["data"].as_str()), path) {
            (Some(data), _) => BASE64.decode(data).ok(),
            (None, Some(path)) if path.is_absolute() => picture(path),
            _ => None,
        };
        if let Some(image) = png.and_then(|png| self.changed(png)) {
            (self.update)(Screen { image: Some(image), desktop: self.desktop, ..Screen::default() });
        }
    }

    fn stop(&self) {
        let mut reading = self.reading.lock().unwrap();
        if let Some(poll) = reading.poll.take() {
            poll.abort();
        }
        reading.dir = None;
        let _ = std::fs::remove_dir_all(&self.root);
    }

    fn read(&self) {
        let mut reading = self.reading.lock().unwrap();
        let Some(dir) = reading.dir.clone() else { return };
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) => return tracing::warn!("computer: reading the recording failed: {e}"),
        };
        let mut turns: Vec<String> = entries.flatten().filter_map(|entry| entry.file_name().into_string().ok()).collect();
        turns.retain(|name| name.starts_with("turn-"));
        turns.sort();
        for name in turns {
            let turn = dir.join(&name);
            if reading.done.contains(&name) || turn.join("evidence.json").exists() {
                if reading.done.insert(name.clone()) {
                    reading.begun.remove(&name);
                    if let Err(e) = self.finish(&turn) {
                        tracing::warn!("computer: reading {name} of the recording failed: {e:#}");
                    }
                }
                // A folder that won't go (a file of it still open, on Windows) is tried again.
                if std::fs::remove_dir_all(&turn).is_ok() {
                    reading.done.remove(&name);
                }
            } else if !reading.begun.contains(&name)
                && let Some(before) = picture(&turn.join("before.png"))
            {
                reading.begun.insert(name);
                if let Some(image) = self.changed(before) {
                    (self.update)(Screen { image: Some(image), desktop: self.desktop, ..Screen::default() });
                }
            }
        }
    }

    fn finish(&self, turn: &Path) -> Result<()> {
        // The recorder's `action.json`, as far as we read it: `tool`, `arguments`,
        // `result_error`, and where a click was aimed (`click_point`), in pixels of the
        // picture taken before it: `click_point_image`, when that isn't `before.png`.
        let action: Value = serde_json::from_slice(&std::fs::read(turn.join("action.json"))?)?;
        let mut step = Screen { action: Some(label(&action)), desktop: self.desktop, ..Screen::default() };
        let point = action.get("click_point").and_then(|point| Some((point.get("x")?.as_f64()?, point.get("y")?.as_f64()?)));
        if let Some((x, y)) = point.filter(|_| action["result_error"] != true) {
            let aimed = picture(&turn.join(action["click_point_image"].as_str().unwrap_or("before.png")));
            step.cursor = aimed.as_deref().and_then(dimensions).map(|(width, height)| [(x / width) as f32, (y / height) as f32]);
        }
        step.image = picture(&turn.join("after.png")).and_then(|after| self.changed(after));
        (self.update)(step);
        Ok(())
    }

    fn changed(&self, png: Vec<u8>) -> Option<Vec<u8>> {
        let mut hasher = DefaultHasher::new();
        hasher.write(&png);
        let hash = Some(hasher.finish());
        let mut shown = self.shown.lock().unwrap();
        (*shown != hash).then(|| {
            *shown = hash;
            png
        })
    }
}

/// The last bytes of every PNG: its `IEND` chunk.
const PNG_END: [u8; 8] = [0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82];

/// The PNG at `path` once it is all there: the recorder writes `before.png` in place.
fn picture(path: &Path) -> Option<Vec<u8>> {
    let png = std::fs::read(path).ok()?;
    (png.len() > 24 && png.ends_with(&PNG_END)).then_some(png)
}

fn dimensions(png: &[u8]) -> Option<(f64, f64)> {
    let number = |at: usize| Some(u32::from_be_bytes(png.get(at..at + 4)?.try_into().ok()?));
    let (width, height) = (number(16)?, number(20)?);
    (width > 0 && height > 0).then_some((width.into(), height.into()))
}

fn label(action: &Value) -> String {
    let tool = action["tool"].as_str().unwrap_or("action");
    let arg = |name: &str| action.get("arguments").and_then(|arguments| arguments.get(name)).filter(|value| !value.is_null());
    let plain = |value: &Value| value.as_str().map_or_else(|| value.to_string(), str::to_owned);
    let said = |text: String| {
        let mut said = String::new();
        for c in text.chars() {
            match c.is_whitespace() {
                false => said.push(c),
                true if !said.ends_with(' ') => said.push(' '),
                true => {}
            }
        }
        match said.char_indices().nth(LABEL_CHARS) {
            Some((at, _)) => format!("{}…", &said[..at]),
            None => said,
        }
    };
    let what = match tool {
        "type_text" => arg("text").map(|text| format!("type \"{}\"", said(plain(text)))),
        "press_key" => arg("key").map(|key| {
            let modifiers = arg("modifiers").and_then(Value::as_array).into_iter().flatten();
            format!("key {}", said(modifiers.chain([key]).map(plain).collect::<Vec<_>>().join("+")))
        }),
        "scroll" => arg("direction").map(|direction| format!("scroll {}", said(plain(direction)))),
        "set_value" => arg("value").map(|value| format!("set \"{}\"", said(plain(value)))),
        _ => None,
    };
    let what = what.unwrap_or_else(|| tool.replace('_', " "));
    if action["result_error"] == true { format!("{what} (failed)") } else { what }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(width: u32, height: u32, shade: u8) -> Vec<u8> {
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        png.extend(width.to_be_bytes());
        png.extend(height.to_be_bytes());
        png.extend([shade; 8]);
        png.extend(PNG_END);
        png
    }

    fn recording(root: &Path, shown: &Shown, desktop: bool) -> (Arc<Recording>, impl Fn() -> Vec<Screen> + use<>) {
        let steps = Arc::new(Mutex::new(vec![]));
        let taken = steps.clone();
        let recording = Recording::new(root.to_owned(), shown.clone(), desktop, move |step| taken.lock().unwrap().push(step));
        (recording, move || std::mem::take(&mut *steps.lock().unwrap()))
    }

    fn picture_of(png: Vec<u8>) -> Screen {
        Screen { image: Some(png), ..Screen::default() }
    }

    #[test]
    fn a_label_says_what_an_action_was() {
        let label = |action: Value| label(&action);
        assert_eq!(label(json!({"tool": "click", "arguments": {"x": 1}})), "click");
        assert_eq!(label(json!({"tool": "launch_app", "arguments": {"name": "xterm"}})), "launch app");
        assert_eq!(label(json!({"tool": "type_text", "arguments": {"text": "hello\n  there"}})), "type \"hello there\"");
        assert_eq!(label(json!({"tool": "type_text", "arguments": {"text": "é".repeat(60)}})), format!("type \"{}…\"", "é".repeat(48)));
        assert_eq!(label(json!({"tool": "press_key", "arguments": {"key": "Return"}})), "key Return");
        assert_eq!(label(json!({"tool": "press_key", "arguments": {"key": "t", "modifiers": ["ctrl", "shift"]}})), "key ctrl+shift+t");
        assert_eq!(label(json!({"tool": "scroll", "arguments": {"direction": "down", "amount": 3}})), "scroll down");
        assert_eq!(label(json!({"tool": "set_value", "arguments": {"value": 5}})), "set \"5\"");
        assert_eq!(label(json!({"tool": "type_text", "arguments": {}})), "type text");
        assert_eq!(label(json!({"tool": "click", "result_error": true})), "click (failed)");
        assert_eq!(label(json!({})), "action");
    }

    fn saying(said: &str) -> Driver {
        Driver { command: "cua-driver".into(), packs: packs(said) }
    }

    #[test]
    fn a_driver_that_packs_its_tools_is_asked_for_them_one_by_one() {
        let args = |said: &str| entry(&saying(said), &DesktopEnv::of(|_| None), Where::Desktop, Path::new("/driver"), None).args;
        assert_eq!(args("cua-driver 0.62.1\n"), ["mcp", "--no-overlay"]);
        assert_eq!(args("cua-driver 0.76.8"), ["mcp", "--no-overlay"]);
        for said in ["cua-driver 0.77.0", "cua-driver 0.78.0\n", "cua-driver 1.2.3", "cua-driver 1.0.0-beta.1", ""] {
            assert_eq!(args(said), ["mcp", "--no-overlay", "--legacy-mcp"], "{said:?}");
        }
    }

    #[test]
    fn a_private_screens_driver_gets_its_own_wayland_display_and_nothing_of_the_users() {
        let env = entry(
            &saying("cua-driver 0.78.0"),
            &DesktopEnv::of(|_| None),
            Where::Private,
            Path::new("/driver"),
            Some(Path::new("/screen/wayland-1")),
        )
        .env;
        let got = |name: &str| env.get(name).map(String::as_str);
        assert_eq!(
            (got("WAYLAND_DISPLAY"), got("SWAYSOCK"), got(WAYLAND_BACKEND)),
            (Some("/screen/wayland-1"), Some("/screen/sway.sock"), Some("1"))
        );
        assert_eq!([got("DISPLAY"), got("HYPRLAND_INSTANCE_SIGNATURE"), got("NIRI_SOCKET")], [Some(""); 3]);
    }

    #[cfg(unix)]
    #[test]
    fn a_directory_leads_a_path_it_is_not_on() {
        let led = |path: Option<&str>| path_led_by(Path::new("/shipped"), path.map(OsStr::new));
        assert_eq!(led(Some("/usr/local/bin:/usr/bin")), Some("/shipped:/usr/local/bin:/usr/bin".into()));
        assert_eq!(led(Some("/usr/bin:/shipped")), None);
        assert_eq!(led(None), Some("/shipped".into()));
    }

    #[test]
    fn a_recording_is_read_turn_by_turn() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("recording");
        let (recording, steps) = recording(&root, &Shown::default(), false);
        recording.read();
        let dir = recording.begin().unwrap();
        assert_eq!(dir, root.join("1"));
        let turn = |n: u32| dir.join(format!("turn-{n:05}"));
        let write = |n: u32, file: &str, bytes: &[u8]| {
            std::fs::create_dir_all(turn(n)).unwrap();
            std::fs::write(turn(n).join(file), bytes).unwrap();
        };
        let done = |n: u32, action: Value| {
            write(n, "action.json", action.to_string().as_bytes());
            write(n, "evidence.json", b"{}");
        };

        write(1, "before.png", &png(200, 100, 1)[..30]);
        recording.read();
        assert_eq!(steps(), []);
        write(1, "before.png", &png(200, 100, 1));
        recording.read();
        recording.read();
        assert_eq!(steps(), [picture_of(png(200, 100, 1))]);

        write(1, "after.png", &png(200, 100, 2));
        done(1, json!({"tool": "click", "arguments": {"x": 50, "y": 25}, "click_point": {"x": 50.0, "y": 25.0}, "result_error": false}));
        recording.read();
        let clicked = Screen { image: Some(png(200, 100, 2)), action: Some("click".into()), cursor: Some([0.25, 0.25]), desktop: false };
        assert_eq!(steps(), [clicked]);
        assert!(!turn(1).exists());

        write(2, "before.png", &png(200, 100, 2));
        write(3, "before.png", &png(200, 100, 2));
        write(3, "after.png", &png(200, 100, 2));
        done(3, json!({"tool": "click", "click_point": {"x": 50.0, "y": 25.0}, "result_error": true}));
        write(4, "evidence.json", b"{}");
        write(4, "action.json", b"{\"tool\": \"cli");
        write(5, "after.png", &png(200, 100, 3));
        done(5, json!({"tool": "type_text", "arguments": {"text": "hi"}}));
        recording.read();
        let (failed, typed) = (Some("click (failed)".to_owned()), Some("type \"hi\"".to_owned()));
        assert_eq!(steps(), [Screen { action: failed, ..Screen::default() }, Screen { action: typed, ..picture_of(png(200, 100, 3)) }]);
        assert!(turn(2).exists() && !turn(3).exists() && !turn(4).exists() && !turn(5).exists());
        write(2, "aimed.png", &png(400, 50, 9));
        done(2, json!({"tool": "click", "click_point": {"x": 100.0, "y": 25.0}, "click_point_image": "aimed.png"}));
        recording.read();
        assert_eq!(steps(), [Screen { action: Some("click".into()), cursor: Some([0.25, 0.5]), ..Screen::default() }]);

        assert_eq!(recording.begin().unwrap(), root.join("2"));
        recording.stop();
        recording.read();
        assert!(!root.exists() && steps().is_empty());
    }

    #[test]
    fn the_same_picture_is_not_sent_twice() {
        let tmp = tempfile::tempdir().unwrap();
        let shown = Shown::default();
        let (private, steps) = recording(&tmp.path().join("private"), &shown, false);
        let (desktop, desktop_steps) = recording(&tmp.path().join("desktop"), &shown, true);
        let answer = |png: Vec<u8>| json!({"content": [{"type": "image", "mimeType": "image/png", "data": BASE64.encode(png)}, {"type": "text", "text": "✅"}]});
        private.looked(&answer(png(64, 48, 1)));
        private.looked(&answer(png(64, 48, 1)));
        let file = tmp.path().join("shot.png");
        std::fs::write(&file, png(64, 48, 2)).unwrap();
        private.looked(&json!({"content": [], "structuredContent": {"screenshot_file_path": file.to_str()}}));
        private.looked(&json!({"content": [], "structuredContent": {"screenshot_file_path": "shot.png"}}));
        private.looked(&json!({"content": [{"type": "text", "text": "No such window"}], "isError": true}));
        let mut part = answer(png(32, 24, 3));
        part["structuredContent"] = json!({"screenshot_region": {"x": 0, "y": 0, "width": 32, "height": 24}});
        private.looked(&part);
        assert_eq!(steps(), [picture_of(png(64, 48, 1)), picture_of(png(64, 48, 2))]);
        desktop.looked(&answer(png(64, 48, 2)));
        desktop.looked(&answer(png(64, 48, 1)));
        private.looked(&answer(png(64, 48, 2)));
        assert_eq!(desktop_steps(), [Screen { desktop: true, ..picture_of(png(64, 48, 1)) }]);
        assert_eq!(steps(), [picture_of(png(64, 48, 2))]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_recording_the_driver_refused_starts_with_a_later_call() {
        use crate::mcp::tests::sh;
        let locked_until_asked_3_times = r#"
asked=0
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*) result='{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"fake","version":"1"}}' ;;
    *'"method":"tools/list"'*) result='{"tools":[{"name":"click","inputSchema":{}}]}' ;;
    *'"name":"start_recording"'*) asked=$((asked + 1)); locked=true; [ $asked -ge 3 ] && locked=false
      result="{\"content\":[],\"isError\":$locked}" ;;
    *'"method":"tools/call"'*) result="{\"content\":[{\"type\":\"text\",\"text\":\"asked $asked\"}]}" ;;
    *) continue ;;
  esac
  printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$result"
done
"#;
        let tmp = tempfile::tempdir().unwrap();
        let dirs = crate::config::Dirs { config: tmp.path().join("config"), data: tmp.path().join("data") };
        let servers = Servers::start(&dirs, tmp.path());
        let (recording, _) = recording(&tmp.path().join("recording"), &Shown::default(), true);
        let watch = Some(Arc::new(Recorder { recording, acted: Mutex::default(), refused: AtomicBool::default() }) as Arc<dyn Watch>);
        servers.add("desk", sh(locked_until_asked_3_times), Added { watch, ..Added::default() }).await.unwrap();
        let click = servers.tools().into_iter().find(|tool| tool.spec().name == "mcp__desk__click").unwrap();
        let call = Call { id: "c1".into(), cancel: CancellationToken::new(), script: false };
        let mut asked = vec![];
        for _ in 0..4 {
            asked.push(click.call(json!({}), &call).await.unwrap().as_text());
        }
        assert_eq!(asked, ["asked 2", "asked 3", "asked 3", "asked 3"]);
        servers.close().await;
    }

    #[cfg(target_os = "linux")]
    fn started() -> Vec<(u32, String)> {
        // In a process's `stat`, after its name (in brackets, spaces and all): its state, its parent.
        let parent = |pid: u32| -> Option<u32> {
            std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?.rsplit_once(") ")?.1.split(' ').nth(1)?.parse().ok()
        };
        let me = std::process::id();
        let pids = std::fs::read_dir("/proc").unwrap().flatten().filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok());
        let ours = pids.filter(|pid| std::iter::successors(parent(*pid), |pid| parent(*pid)).any(|pid| pid == me));
        ours.map(|pid| (pid, std::fs::read_to_string(format!("/proc/{pid}/cmdline")).unwrap_or_default().replace('\0', " "))).collect()
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "runs sway and Cua Driver"]
    async fn a_private_screen_opens_shows_what_is_done_on_it_and_closes() {
        use crate::session::Prompt;
        use crate::testing::{Script, Step, call, prompt, session, text};
        let dir = tempfile::tempdir().unwrap();
        let target = json!({"kind": "desktop", "display_id": "primary"});
        let script = Script::new(vec![
            Step::Say(vec![call("c1", COMPUTER, json!({"screen": "private", "width": 640, "height": 480}))]),
            Step::Say(vec![call("c2", "mcp__private_screen__click", json!({"target": target, "x": 160, "y": 120}))]),
            Step::Say(vec![call("c8", "mcp__private_screen__type_text", json!({"target": target, "text": "hi"}))]),
            Step::Say(vec![call("c3", "mcp__private_screen__get_desktop_state", json!({}))]),
            Step::Say(vec![call("c4", COMPUTER, json!({"screen": "private"}))]),
            Step::Say(vec![text("operated")]),
            Step::Say(vec![call("c5", COMPUTER, json!({"screen": "private", "action": "close"}))]),
            Step::Say(vec![call("c6", COMPUTER, json!({"screen": "private", "action": "close"}))]),
            Step::Say(vec![text("closed")]),
            Step::Say(vec![call("c7", COMPUTER, json!({"screen": "private"}))]),
            Step::Say(vec![text("open again")]),
        ]);
        let (host, session) = session(dir.path(), script.clone());
        let recordings = dir.path().join("data/screens/thread/private/recording");
        let ours = || started().into_iter().filter(|(_, command)| command.contains("dirigent-screen-") || command.contains("cua-driver"));
        let running = |pids: &[u32]| pids.iter().filter(|pid| Path::new(&format!("/proc/{pid}")).exists()).count();
        let socket = |display: &str| Path::new(display).exists();
        let display_of = |opened: &str| opened.split_once("`WAYLAND_DISPLAY=").unwrap().1.split_once('`').unwrap().0.to_owned();

        session.prompt(Prompt { tools: Some(vec![COMPUTER.into()]), ..prompt("open a screen") }).await.unwrap();
        host.settled(1).await;
        let transcript = host.transcript();
        assert_eq!(transcript.len(), 12, "{transcript:#?}");
        let opened = &transcript[2];
        assert!(
            opened.starts_with("result: Your private screen is open: a Wayland display of this thread's own (`WAYLAND_DISPLAY=/"),
            "{opened}"
        );
        assert!(opened.contains(", 640x480), which nobody sees but in this thread. Operate it with the `mcp__private_screen__…` tools"));
        assert!(
            opened.contains("\nA private screen is a Wayland display under sway") && opened.ends_with("open it again then."),
            "{opened}"
        );
        let display = display_of(opened);
        let screen_dir = Path::new(&display).parent().unwrap().to_owned();
        assert_eq!(
            transcript[10],
            format!("result: The private screen is open already (`WAYLAND_DISPLAY={display}`). {}", how(Where::Private, false))
        );
        let pids: Vec<u32> = ours().map(|(pid, _)| pid).collect();
        let commands: Vec<String> = ours().map(|(_, command)| command).collect();
        let count = |what: &str| commands.iter().filter(|command| command.contains(what)).count();
        let sway = format!("sway --unsupported-gpu -c {}", screen_dir.join("config").display());
        assert_eq!((count(&sway), count("cua-driver mcp --no-overlay")), (2, 1), "{commands:?}");
        assert!(socket(&display) && recordings.join("1").is_dir());
        let tools = script.requests.lock().unwrap()[1].2.clone();
        let mut driver: Vec<&str> = tools.iter().filter_map(|tool| tool.strip_prefix("mcp__private_screen__")).collect();
        let mut wanted = PRIVATE_TOOLS;
        driver.sort();
        wanted.sort();
        assert_eq!(driver, wanted, "the driver's tools: were some renamed?");
        assert_eq!(session.mcp.namespace("mcp__private_screen").unwrap().instructions, Some(PRIVATE_GUIDE.to_owned()));

        assert!(transcript[4].starts_with("result: Sent, effect not verified: clicked at (160, 120) on the desktop."), "{}", transcript[4]);
        assert_eq!(transcript[6], "result: Sent, effect not verified: typed 2 character(s) on the desktop.");
        assert!(transcript[8].starts_with("result: (image) Desktop screenshot 640x480"), "{}", transcript[8]);
        let steps: Vec<Screen> =
            host.outs.lock().unwrap().iter().filter_map(|o| if let Out::Screen(s) = o { Some(s.clone()) } else { None }).collect();
        let pictures: Vec<&Vec<u8>> = steps.iter().filter_map(|step| step.image.as_ref()).collect();
        assert!(!pictures.is_empty() && pictures.iter().all(|png| dimensions(png) == Some((640., 480.))), "{} pictures", pictures.len());
        let actions: Vec<_> = steps.iter().filter_map(|step| Some((step.action.as_deref()?, step.cursor, step.desktop))).collect();
        assert_eq!(actions, [("click", Some([0.25, 0.25]), false), ("type \"hi\"", None, false)]);
        assert_eq!(std::fs::read_dir(recordings.join("1")).unwrap().flatten().filter(|e| e.path().is_dir()).count(), 0);

        session.prompt(prompt("close it")).await.unwrap();
        host.settled(2).await;
        let transcript = host.transcript();
        let said = [&transcript[14], &transcript[16], &transcript[17]];
        let closed = "result: Closed the private screen, and the apps on it.";
        assert_eq!(said, [closed, "result: The private screen wasn't open.", "assistant: closed"]);
        assert_eq!((running(&pids), screen_dir.exists(), recordings.exists()), (0, false, false), "{:?}", started());
        assert!(session.tool("mcp__private_screen__click").is_none());

        session.prompt(prompt("once more")).await.unwrap();
        host.settled(3).await;
        let display = display_of(host.transcript().iter().rev().find(|line| line.starts_with("result: Your private screen")).unwrap());
        let pids: Vec<u32> = ours().map(|(pid, _)| pid).collect();
        assert_eq!((running(&pids), socket(&display)), (3, true));
        session.unload();
        for _ in 0..100 {
            if running(&pids) > 0 {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
        assert_eq!((running(&pids), socket(&display), recordings.exists()), (0, false, false), "{:?}", started());
    }
}
