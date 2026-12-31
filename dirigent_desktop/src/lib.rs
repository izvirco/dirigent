mod account;
mod add_project;
mod ambient;
mod app;
mod attachments;
mod cache;
mod changelog;
mod config;
mod drafts;
mod hosts_tab;
mod icons;
mod images;
mod input;
mod instance;
mod island;
mod leaderboard;
mod link_menu;
mod lists;
mod login;
mod markdown;
mod math;
mod mcp;
mod menu;
mod modal;
mod net;
mod notifications;
mod onboarding;
mod orchestra;
mod outbox;
mod perf;
mod picker;
mod pictures;
mod placement;
mod projects;
mod proxy;
mod ruler;
mod screen;
mod select;
mod settings;
mod sidebar;
mod snooze;
mod theme;
mod thread;
mod titlebar;
mod toasts;
mod touch;
mod transcripts;
mod update;
mod uploads;
mod usage;
mod view;
mod viewer;
mod visual;
mod working;

use app::{
    Back, Dirigent, Dismiss, FocusComposer, NewThread, Quit, TextBigger, TextReset, TextSmaller, ToggleLog, TogglePerformance,
    ToggleSidebar,
};
use cache::Cache;
use dirigent_protocol::release;
use dirigent_service::hosts;
use gpui::{App, AppContext, Context, Focusable, Keystroke, QuitMode, TitlebarOptions, Window, WindowOptions};
use gpui_platform::application;
use std::sync::{Arc, Mutex};

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

pub fn main() {
    // gpui-fast can keep a list's rows over a scroll and only paint them again. Not for this
    // app yet: a frame that renders the thread again paints twice with it (17.6 ms against
    // 11.4 with every part drawn), and text blocks say where they are as they paint, which
    // kept rows do not, so a selection would lose them. gpui-fast reads this once per
    // window and has no other switch. (It keeps none on Android.)
    if std::env::var_os("GPUI_SCROLL_LAYERS").is_none() {
        // SAFETY: the first statement of `main`, before any other thread exists.
        unsafe { std::env::set_var("GPUI_SCROLL_LAYERS", "0") };
    }
    let operands = match dirigent_service::init_dirs() {
        Ok(operands) => operands,
        Err(e) => {
            eprintln!("{e:#}");
            std::process::exit(2);
        }
    };
    dirigent_service::init_logging("desktop");
    let open = operands.first().map(|p| std::path::absolute(p).map_or_else(|_| p.clone(), |a| a.display().to_string()));
    if instance::hand_off(open.as_deref()) {
        tracing::info!(?open, "handed over to the running desktop");
        return;
    }
    let launches = instance::listen();
    tracing::info!(
        version = release::VERSION,
        data = %dirigent_service::data_dir().display(),
        config = %dirigent_service::config_dir().display(),
        "desktop starting"
    );
    run(open, launches);
    tracing::info!("desktop exited");
}

#[cfg(target_os = "android")]
pub fn android_main(app: gpui_platform_android::AndroidApp) {
    let files = app.internal_data_path().expect("the app's files directory");
    dirigent_service::set_dirs(files.join("data"), files.join("config"));
    dirigent_service::init_logging("desktop");
    tracing::info!(version = release::VERSION, "app starting");
    gpui_platform_android::init(app);
    run(None, None);
    // Android may start the next activity in this process, where our statics are still this one's.
    std::process::exit(0);
}

fn run(open: Option<String>, launches: Option<futures::channel::mpsc::UnboundedReceiver<instance::Launch>>) {
    // Closing the window quits, on macOS too: gpui's default there keeps a windowless app
    // running, which every later launch would hand its folder to (`instance.rs`) and vanish.
    application().with_assets(icons::Assets).with_quit_mode(QuitMode::LastWindowClosed).run(move |cx: &mut App| {
        config::add_bundled_fonts(cx);
        // Right in the callback, not in its future: that is polled once the windows are
        // gone, and with them the net thread the service runs on.
        cx.on_app_quit(|_| {
            dirigent_service::shutdown();
            dirigent_service::tunnel::close_all();
            async {}
        })
        .detach();
        cx.bind_keys(input::key_bindings(cx));
        let outside_input = format!("{} && !{}", app::KEY_CONTEXT, input::KEY_CONTEXT);
        // `secondary-`: cmd on macOS, ctrl elsewhere.
        cx.bind_keys([
            input::bind("secondary-n", NewThread, Some(app::KEY_CONTEXT), cx),
            input::bind("escape", Dismiss, Some(app::KEY_CONTEXT), cx),
            input::bind("back", Back, Some(app::KEY_CONTEXT), cx),
            input::bind("i", FocusComposer, Some(&outside_input), cx),
            input::bind("[", ToggleSidebar, Some(app::KEY_CONTEXT), cx),
            input::bind("]", ToggleLog, Some(app::KEY_CONTEXT), cx),
            input::bind("secondary-q", Quit, Some(app::KEY_CONTEXT), cx),
            input::bind("secondary-c", input::Copy, Some(app::KEY_CONTEXT), cx),
            // The text size (`[fonts] size`), like zoom in a browser; `+` is shift-= on most layouts.
            input::bind("secondary-=", TextBigger, Some(app::KEY_CONTEXT), cx),
            input::bind("secondary-+", TextBigger, Some(app::KEY_CONTEXT), cx),
            input::bind("secondary--", TextSmaller, Some(app::KEY_CONTEXT), cx),
            input::bind("secondary-0", TextReset, Some(app::KEY_CONTEXT), cx),
            input::bind("secondary-shift-p", TogglePerformance, Some(app::KEY_CONTEXT), cx),
            input::bind("enter", onboarding::Continue, Some(onboarding::KEY_CONTEXT), cx),
        ]);
        // After the input's: in one, the open menu's arrows and Enter win.
        cx.bind_keys(menu::key_bindings());
        rekey_repeats(cx);
        cx.observe_keystrokes(|ev, _, cx| {
            tracing::debug!("key {} ctx={:?}", ev.keystroke.unparse(cx.platform_info().os), ev.context_stack)
        })
        .detach();

        start(open, launches, cx);
    });
}

fn start(open: Option<String>, launches: Option<futures::channel::mpsc::UnboundedReceiver<instance::Launch>>, cx: &mut App) {
    let cache = Cache::open(&dirigent_service::data_dir().join("desktop.db")).expect("open cache");
    let config = config::load_or_write().unwrap_or_else(|e| {
        tracing::warn!("{e:#}");
        config::Config::default()
    });
    if let Err(e) = theme::write_example() {
        tracing::warn!("{e:#}");
    }
    // A translucent theme needs the window created see-through; `Dirigent` toasts a bad theme.
    let window_background = theme::load(&config.theme).map(|t| theme::background(&t)).unwrap_or_default();
    let window_bounds = placement::initial(&cache, cx);
    // Before `open_window`, which blocks until the GPU is set up: the hosts answer meanwhile.
    let cache = Arc::new(Mutex::new(cache));
    let started = net::start(cache.clone());
    let window = cx.open_window(
        WindowOptions {
            window_bounds: Some(window_bounds),
            window_background,
            app_id: Some(release::app().into()),
            titlebar: Some(TitlebarOptions {
                title: Some(release::title().into()),
                appears_transparent: titlebar::CUSTOM,
                ..Default::default()
            }),
            ..Default::default()
        },
        |window, cx| cx.new(|cx| Dirigent::new(cache, started, config, window, cx)),
    );
    cx.spawn(async move |cx| {
        let show = |view: &mut Dirigent, window: &mut Window, cx: &mut Context<Dirigent>| {
            if window.focused(cx).is_none() {
                window.focus(&view.focus_handle(cx), cx);
            }
            placement::remember(window, cx);
            view.serve_launches(open, launches, cx);
            cx.activate(true);
        };
        window.await.expect("open the window").update(cx, show).expect("the window is open");
    })
    .detach();
}

/// gpui's Wayland client repeats a held key as the keystroke of its press, whatever modifiers
/// went down or up since: an arrow held before ctrl keeps moving by characters. X11, Windows
/// and macOS repeat it under the modifiers held now, and so does this: a keystroke whose
/// modifiers aren't the window's is dropped and sent again with them. Named keys only (arrows,
/// backspace, enter, ...): gpui leaves shift out of a symbol's keystroke (`!`) by design.
fn rekey_repeats(cx: &mut App) {
    if cx.compositor_name() != "Wayland" {
        return;
    }
    cx.intercept_keystrokes(|ev, window, cx| {
        let held = window.modifiers();
        if ev.keystroke.modifiers == held || ev.keystroke.key.chars().count() == 1 {
            return;
        }
        cx.stop_propagation();
        let keystroke = Keystroke { modifiers: held, ..ev.keystroke.clone() };
        window.defer(cx, move |window, cx| {
            window.dispatch_keystroke(keystroke, cx);
        });
    })
    .detach();
}
