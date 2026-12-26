//! gaze: looking out onto the web. A keyboard-driven browser around
//! WebKitGTK, with tab groups and saved logins.

mod adblock;
mod bookmarks;
mod config;
mod history;
mod js;
mod keys;
mod tabs;

use gtk4 as gtk;
use gtk::prelude::*;
use gtk::{gdk, gio, glib};
use javascriptcore6 as jsc;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use webkit6::prelude::*;
use webkit6::{
    AuthenticationRequest, AutoplayPolicy, CookieAcceptPolicy, CookiePersistentStorage, Credential, CredentialPersistence, Download, FileChooserRequest, FindOptions, LoadEvent,
    NavigationPolicyDecision, NetworkSession, PolicyDecisionType, ResponsePolicyDecision, SaveMode, Settings,
    URISchemeRequest, UserContentFilter, UserContentFilterStore, UserContentInjectedFrames,
    UserContentManager, UserScript, UserScriptInjectionTime, UserStyleLevel, UserStyleSheet, WebContext, WebProcessTerminationReason, WebView, WebViewSessionState, WebsitePolicies,
};

use vault as passwords;
use vault::{Change, Login, Store};
use tabs::Tabs;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Mode { Normal, Insert, Hint, Command, Prompt }

/// What the command line at the bottom is asking for.
#[derive(Clone, Debug)]
enum Ask { Command, Find, GroupName, Master(Then), NewMaster, Again(String) }

/// What to do once the passwords are unlocked.
#[derive(Clone, Debug)]
enum Then { Fill, Save(Login), Import(String), List, Remove(String), Answer(u64, AuthenticationRequest) }

#[derive(Clone, Debug)]
enum Prompt { SaveLogin(Login) }

struct Ui {
    window: gtk::ApplicationWindow,
    tabbar: gtk::Label,
    stack: gtk::Stack,
    bottom: gtk::Box,
    status: gtk::Label,
    right: gtk::Label,
    entry: gtk::Entry,
    completion: gtk::Label,
}

struct App {
    ui: Ui,
    cfg: config::Config,
    tabs: Tabs,
    views: HashMap<u64, WebView>,
    session: NetworkSession,
    /// The session private tabs share, while there is one.
    private_session: Option<NetworkSession>,
    settings: Settings,
    mode: Mode,
    /// Keys typed so far of a two-key command (g, z, y, p, Z).
    keys: String,
    ask: Ask,
    prompt: Option<Prompt>,
    message: String,
    hover: String,
    store: Store,
    /// Which of a site's logins was filled last, per tab.
    fill_at: HashMap<u64, usize>,
    /// The account given on a site's first sign-in step, per tab, as
    /// (site, username): the password page after it is for that account.
    users: HashMap<u64, (String, String)>,
    /// WebKit's own login box, per tab that shows one: the keys are its.
    login_boxes: HashMap<u64, AuthenticationRequest>,
    /// Tabs whose next login box goes to WebKit at once, master password
    /// or not.
    typed: HashSet<u64>,
    /// Closed tabs, newest last: uri, group name, and the back and forward history.
    closed: Vec<(String, Option<String>, Option<WebViewSessionState>)>,
    /// The video page last handed to the player, for `video-page`.
    last_video: String,
    find: String,
    session_path: PathBuf,
    save_pending: bool,
    /// The tab list last written for the phone.
    laptop_list: String,
    keymap: keys::Keymap,
    marks: bookmarks::Bookmarks,
    dark_sites: config::DarkSites,
    /// Sites allowed the microphone and the camera.
    mic_sites: config::DarkSites,
    hist: history::History,
    /// Wakes gaze when the phone sends a tab.
    tab_watch: Option<gio::FileMonitor>,
    lock_watch: Option<gio::FileMonitor>,
    /// What the command line offers right now, and which one Tab picked.
    offers: Vec<Offer>,
    selected: Option<usize>,
    /// True while gaze itself writes the command line, so the write does
    /// not count as typing.
    setting_text: bool,
    /// The compiled ad blocker, once it is ready.
    filter: Option<UserContentFilter>,
    /// Web processes stopped while the window is off screen, and the stop
    /// that waits to happen.
    frozen: Vec<i32>,
    freeze_timer: Option<glib::SourceId>,
}

type Shared = Rc<RefCell<App>>;

thread_local! {
    static APP: RefCell<Option<Shared>> = const { RefCell::new(None) };
}

fn with_app<R>(f: impl FnOnce(&Shared) -> R) -> Option<R> {
    APP.with(|a| a.borrow().as_ref().map(f))
}

fn main() {
    // WebKit starts a thread that reads the memory use every 5 s, all day:
    // 0.64 mW, most of what gaze costs at rest. Off, unless the user set it.
    if std::env::var_os("WEBKIT_DISABLE_MEMORY_PRESSURE_MONITOR").is_none() {
        std::env::set_var("WEBKIT_DISABLE_MEMORY_PRESSURE_MONITOR", "1");
    }
    // --version and --help answer here, before anything starts. Passed on,
    // they would reach the gaze already running and open as a search.
    if let Some(a) = std::env::args().nth(1) {
        if a == "-v" || a == "--version" {
            println!("gaze {}", env!("CARGO_PKG_VERSION"));
            return;
        }
        if a == "-h" || a == "--help" {
            println!("gaze — web browser around WebKitGTK (Fe2O3 suite)");
            println!();
            println!("Usage: gaze [URL or search words]...");
            println!();
            println!("Each argument opens in a tab; with a gaze already running, in that one.");
            println!("A mailto: link goes to the mail program instead (mail in the config).");
            println!("  -v, --version         print version");
            println!("  -h, --help            this text");
            println!();
            println!("Keys work like vim and qutebrowser; ? shows them all.");
            println!("Config and data live in ~/.gaze/.");
            return;
        }
    }
    arm_crash_log();
    // With GL switched off by GDK_DISABLE=gl, WebKit's UI process
    // crashes on pages with video (YouTube); left to find out for itself
    // whether GL exists, it draws fine either way. gaze drops the switch
    // for itself, unless GAZE_KEEP_GDK_DISABLE is set.
    if let (Ok(v), Err(_)) = (std::env::var("GDK_DISABLE"), std::env::var("GAZE_KEEP_GDK_DISABLE")) {
        let keep: Vec<&str> = v.split(',').map(str::trim).filter(|s| !s.is_empty() && *s != "gl").collect();
        if keep.is_empty() { std::env::remove_var("GDK_DISABLE"); } else { std::env::set_var("GDK_DISABLE", keep.join(",")); }
    }
    // Which chip draws the page.
    //
    // For a while this was the processor, because the graphics path led
    // to a discrete card that cost watts and was slower besides. That
    // card is switched off now (`__EGL_VENDOR_LIBRARY_FILENAMES` names
    // Mesa, and the NVIDIA entry is gone), so the graphics path is the
    // one built into the chip.
    //
    // Measured on a heavy page, 200 bullets and 320 table rows over a
    // gradient: forty scroll steps cost 1.38 s of processor time the
    // old way and 1.01 s the new one, with page loads the same either
    // way. That was with software GL standing in for the chip, so the
    // real one only widens the gap.
    //
    // GAZE_CPU=1 puts the old way back, for a machine whose graphics
    // are worse than its processor.
    if std::env::var_os("GAZE_CPU").is_some() {
        std::env::set_var("LIBGL_ALWAYS_SOFTWARE", "1");
        if std::env::var_os("WEBKIT_SKIA_ENABLE_CPU_RENDERING").is_none() {
            std::env::set_var("WEBKIT_SKIA_ENABLE_CPU_RENDERING", "1");
        }
        // Software GL spreads one page over every core for no gain.
        if std::env::var_os("LP_NUM_THREADS").is_none() {
            std::env::set_var("LP_NUM_THREADS", "1");
        }
    }
    // The window is put together on the chip too, where the page already
    // is. A desktop that asks every program for GTK's cairo renderer would
    // otherwise have each frame copied back to the processor: on a moving
    // page that measured 307% of a core in gaze and 10.5 W, against 38%
    // and 8.0 W with ngl (2026-09-29, on frame).
    if std::env::var_os("GAZE_CPU").is_none() && std::env::var("GSK_RENDERER").is_ok_and(|r| r == "cairo") {
        std::env::set_var("GSK_RENDERER", "ngl");
    }
    // GTK redraws only what changed since a buffer was last drawn. When the
    // display server shows gaze's own buffers on screen (frame's spare
    // layer), gaze takes turns between two of them, and GTK's record of what
    // changed slips: a lightbox's dark backdrop stopped at the picture's left
    // edge and stayed so (2026-11-23). Full redraws cure it. A scroll redraws
    // the whole page anyway, so the extra work is on small changes only.
    if std::env::var_os("GSK_DEBUG").is_none() {
        std::env::set_var("GSK_DEBUG", "full-redraw");
    }
    // Never wake a discrete card: it is watts for nothing on a browser.
    if std::env::var_os("__EGL_VENDOR_LIBRARY_FILENAMES").is_none() {
        let mesa = "/usr/share/glvnd/egl_vendor.d/50_mesa.json";
        if std::path::Path::new(mesa).exists() {
            std::env::set_var("__EGL_VENDOR_LIBRARY_FILENAMES", mesa);
        }
    }

    let app = gtk::Application::builder()
        .application_id("org.isene.gaze")
        .flags(gio::ApplicationFlags::HANDLES_COMMAND_LINE)
        .build();
    app.connect_command_line(|app, cmdline| {
        let args: Vec<String> = cmdline.arguments().iter().skip(1)
            .map(|a| a.to_string_lossy().into_owned()).collect();
        app.activate();
        for arg in args {
            with_app(|s| {
                let uri = s.borrow().cfg.to_uri(&arg);
                open_tab(s, &uri, false);
            });
        }
        with_app(|s| {
            let home = s.borrow().cfg.home.clone();
            if s.borrow().tabs.is_empty() { open_tab(s, &home, false); }
        });
        0.into()
    });
    app.connect_activate(|app| {
        match with_app(|s| s.borrow().ui.window.clone()) {
            Some(w) => w.present(),
            None => {
                let shared = build(app);
                APP.with(|a| *a.borrow_mut() = Some(shared));
            }
        }
    });
    app.run();
}

// ------------------------------------------------------------ crash log

static CRASH_FD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

/// gaze mostly runs without a terminal, so a panic goes to
/// ~/.gaze/crash.log, a native crash goes there with a backtrace, and
/// stderr is kept in ~/.gaze/stderr.log.
fn arm_crash_log() {
    use std::os::unix::io::IntoRawFd;
    let dir = config::gaze_dir();
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(f) = std::fs::OpenOptions::new().append(true).create(true).open(dir.join("crash.log")) {
        CRASH_FD.store(f.into_raw_fd(), std::sync::atomic::Ordering::SeqCst);
    }
    unsafe {
        if libc::isatty(2) == 0 {
            if let Ok(f) = std::fs::File::create(dir.join("stderr.log")) {
                libc::dup2(f.into_raw_fd(), 2);
            }
        }
        // The first backtrace() call loads libgcc; do it now, not in the handler.
        let mut warm: [*mut libc::c_void; 4] = [std::ptr::null_mut(); 4];
        libc::backtrace(warm.as_mut_ptr(), 4);
        for sig in [libc::SIGSEGV, libc::SIGBUS, libc::SIGABRT, libc::SIGILL, libc::SIGFPE] {
            libc::signal(sig, on_fatal_signal as extern "C" fn(libc::c_int) as libc::sighandler_t);
        }
    }
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        crash_line(&format!("panic: {}", info));
        default_hook(info);
    }));
}

fn crash_line(text: &str) {
    let fd = CRASH_FD.load(std::sync::atomic::Ordering::SeqCst);
    if fd < 0 { return; }
    let when = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let line = format!("{} gaze {}: {}\n", when, env!("CARGO_PKG_VERSION"), text);
    unsafe { libc::write(fd, line.as_ptr() as *const libc::c_void, line.len()); }
}

extern "C" fn on_fatal_signal(sig: libc::c_int) {
    let fd = CRASH_FD.load(std::sync::atomic::Ordering::SeqCst);
    unsafe {
        if fd >= 0 {
            let head = b"---- gaze: fatal signal ";
            libc::write(fd, head.as_ptr() as *const libc::c_void, head.len());
            let digits = [b'0' + (sig / 10) as u8, b'0' + (sig % 10) as u8, b'\n'];
            libc::write(fd, digits.as_ptr() as *const libc::c_void, 3);
            let mut frames: [*mut libc::c_void; 64] = [std::ptr::null_mut(); 64];
            let n = libc::backtrace(frames.as_mut_ptr(), 64);
            libc::backtrace_symbols_fd(frames.as_ptr(), n, fd);
        }
        libc::signal(sig, libc::SIG_DFL);
        libc::raise(sig);
    }
}

// ---------------------------------------------------------------- setup

fn build(app: &gtk::Application) -> Shared {
    let cfg = config::load();
    let dir = config::gaze_dir();
    let data = dir.join("data");
    let cache = dir.join("cache");
    let _ = std::fs::create_dir_all(&data);
    let _ = std::fs::create_dir_all(&cache);

    let session = NetworkSession::new(data.to_str(), cache.to_str());
    if let Some(cm) = session.cookie_manager() {
        cm.set_persistent_storage(&data.join("cookies.sqlite").to_string_lossy(), CookiePersistentStorage::Sqlite);
        // WebKit refuses third-party cookies by default. Google's sign-in
        // hands you to YouTube through one, and refusing it ends on
        // YouTube's "oops" page instead of your account.
        cm.set_accept_policy(CookieAcceptPolicy::Always);
    }
    let downloads = config::expand(&cfg.downloads);
    session.connect_download_started(move |_, download| on_download(download, downloads.clone()));

    let settings = Settings::new();
    settings.set_enable_developer_extras(true);
    // GAZE_CONSOLE=1 prints each page's console lines and script errors on
    // the terminal gaze was started from, to find why a page gives up.
    if std::env::var_os("GAZE_CONSOLE").is_some() {
        settings.set_enable_write_console_messages_to_stdout(true);
    }
    settings.set_enable_smooth_scrolling(false);
    settings.set_javascript_can_open_windows_automatically(false);
    // Without these three the microphone and the camera do not exist at
    // all, and a call page waits for a stream that never comes. A page
    // still has to be let in by hand; see the mic command.
    settings.set_enable_media_stream(true);
    settings.set_enable_webrtc(true);
    settings.set_enable_media_capabilities(true);
    // GAZE_FULL_RATE=1 lets a page draw at the screen's rate, 120 a second
    // on a 120 Hz screen. WebKit holds pages near 60 otherwise, which is
    // easier on the battery.
    if std::env::var_os("GAZE_FULL_RATE").is_some() {
        if let Some(list) = Settings::all_features() {
            for i in 0..list.length() {
                let Some(f) = list.get(i) else { continue };
                if f.identifier().is_some_and(|id| id == "PreferPageRenderingUpdatesNear60FPS") {
                    settings.set_feature_enabled(&f, false);
                    debug("pages draw at the screen's rate");
                }
            }
        }
    }

    if let Some(ctx) = WebContext::default() {
        ctx.register_uri_scheme("gaze", serve_internal);
    }
    prefer_dark(cfg.dark);
    style(cfg.font_size);

    let window = gtk::ApplicationWindow::builder()
        .application(app).title("gaze").default_width(1280).default_height(860).build();
    let vbox = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let tabbar = gtk::Label::new(None);
    tabbar.set_xalign(0.0);
    tabbar.set_use_markup(true);
    tabbar.set_ellipsize(gtk::pango::EllipsizeMode::End);
    tabbar.add_css_class("tabbar");
    let stack = gtk::Stack::new();
    stack.set_vexpand(true);
    stack.set_hexpand(true);
    stack.set_transition_type(gtk::StackTransitionType::None);
    let bottom = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    bottom.add_css_class("statusbar");
    let status = gtk::Label::new(None);
    status.set_xalign(0.0);
    status.set_hexpand(true);
    status.set_use_markup(true);
    status.set_ellipsize(gtk::pango::EllipsizeMode::End);
    // The mouse can select the message to copy it; the page keeps the keys.
    status.set_selectable(true);
    status.set_focus_on_click(false);
    let right = gtk::Label::new(None);
    right.set_xalign(1.0);
    right.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    right.set_max_width_chars(80);
    bottom.append(&status);
    bottom.append(&right);
    let entry = gtk::Entry::new();
    entry.add_css_class("cmdline");
    entry.set_visible(false);
    let completion = gtk::Label::new(None);
    completion.set_xalign(0.0);
    completion.set_use_markup(true);
    completion.set_ellipsize(gtk::pango::EllipsizeMode::End);
    completion.add_css_class("completion");
    completion.set_visible(false);
    vbox.append(&tabbar);
    vbox.append(&stack);
    vbox.append(&completion);
    vbox.append(&bottom);
    vbox.append(&entry);
    window.set_child(Some(&vbox));

    let session_path = dir.join("session.json");
    let mut tabs = Tabs::load(&session_path);
    for g in &cfg.groups { tabs.ensure_group(&g.name, &g.color); }
    let hist = history::History::load(dir.join("history"));
    let sync = move_into_sync();
    let store = Store::new(sync.join("passwords"));
    let keymap = keys::Keymap::load(dir.join("keys.yml"));
    let marks = bookmarks::Bookmarks::load(sync.join("bookmarks"));
    let dark_sites = config::DarkSites::load(dir.join("dark"));
    let mic_sites = config::DarkSites::load_noted(dir.join("mic"), "Sites allowed to use the microphone and the camera.");
    let shared: Shared = Rc::new(RefCell::new(App {
        ui: Ui { window: window.clone(), tabbar, stack, bottom, status, right, entry: entry.clone(), completion },
        cfg, tabs, views: HashMap::new(), session, private_session: None, settings,
        mode: Mode::Normal, keys: String::new(), ask: Ask::Command, prompt: None,
        message: String::new(), hover: String::new(), store, fill_at: HashMap::new(), users: HashMap::new(), login_boxes: HashMap::new(), typed: HashSet::new(),
        closed: Vec::new(), last_video: String::new(), find: String::new(), session_path, save_pending: false, laptop_list: String::new(),
        keymap, marks, dark_sites, mic_sites, hist, tab_watch: None, lock_watch: None, offers: Vec::new(), selected: None, setting_text: false, filter: None,
        frozen: Vec::new(), freeze_timer: None,
    }));

    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    {
        let s = shared.clone();
        keys.connect_key_pressed(move |_, key, _, state| on_key(&s, key, state));
    }
    window.add_controller(keys);
    {
        let s = shared.clone();
        entry.connect_activate(move |_| entry_done(&s));
    }
    {
        let s = shared.clone();
        entry.connect_changed(move |_| on_entry_changed(&s));
    }
    {
        let s = shared.clone();
        window.connect_close_request(move |_| { save_session(&s); thaw(&s); glib::Propagation::Proceed });
    }
    {
        // tile unmaps the window on another workspace, and GTK, with no
        // hidden state from the window manager, calls that minimized.
        let s = shared.clone();
        window.connect_realize(move |w| {
            let Some(top) = w.surface().and_then(|sf| sf.downcast::<gdk::Toplevel>().ok()) else { return };
            let s = s.clone();
            top.connect_state_notify(move |t| on_screen(&s, !t.state().contains(gdk::ToplevelState::MINIMIZED)));
        });
    }
    {
        // A new width fits the tab bar again: longer or shorter titles.
        let s = shared.clone();
        window.connect_realize(move |w| {
            let Some(sf) = w.surface() else { return };
            let s = s.clone();
            sf.connect_width_notify(move |_| { let s = s.clone(); glib::idle_add_local_once(move || refresh(&s)); });
        });
    }

    // Bring the last session back. Only the current tab loads now; the
    // others load when you go to them.
    let restored: Vec<(u64, bool)> = {
        let a = shared.borrow();
        a.tabs.tabs.iter().enumerate().map(|(i, t)| (t.id, i == a.tabs.active)).collect()
    };
    for (id, _) in &restored {
        let view = make_view(&shared, *id, None);
        attach(&shared, *id, view);
    }
    if !restored.is_empty() { show_active(&shared); }
    window.present();
    adblock_start(&shared);
    watch_tabs(&shared);
    watch_lock(&shared);
    shared
}

/// The folder Syncthing shares with the phone: the passwords, the
/// bookmarks and the tabs sent across.
fn sync_path() -> PathBuf { config::gaze_dir().join("sync") }

/// The sync folder, with the passwords and the bookmarks moved in from
/// ~/.gaze the first time.
fn move_into_sync() -> PathBuf {
    let (dir, sync) = (config::gaze_dir(), sync_path());
    for name in ["passwords", "bookmarks"] {
        let (old, new) = (dir.join(name), sync.join(name));
        if old.exists() && !new.exists() {
            let _ = std::fs::create_dir_all(&sync);
            let _ = std::fs::rename(&old, &new);
        }
    }
    sync
}

/// Put the page in ~/.gaze/sync/tabs/to-phone/ for the phone's gaze.
fn send_to_phone(url: &str, title: &str) -> Result<(), String> {
    let dir = sync_path().join("tabs/to-phone");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let line = |s: &str| s.replace(['\t', '\n', '\r'], " ").trim().to_string();
    let tmp = dir.join(format!(".{}.tab.tmp", ms));
    std::fs::write(&tmp, format!("{}\t{}\n", line(url), line(title))).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, dir.join(format!("{}.tab", ms))).map_err(|e| e.to_string())
}

/// A tab the phone sends lands in ~/.gaze/sync/tabs/to-laptop/ as a file
/// of its own. It opens in the background and the file goes. inotify
/// wakes gaze only when one lands.
fn watch_tabs(shared: &Shared) {
    let dir = sync_path().join("tabs/to-laptop");
    let _ = std::fs::create_dir_all(&dir);
    open_sent_tabs(shared, &dir);
    let Ok(monitor) = gio::File::for_path(&dir).monitor_directory(gio::FileMonitorFlags::WATCH_MOVES, gio::Cancellable::NONE) else { return };
    let s = shared.clone();
    monitor.connect_changed(move |_, _, _, event| {
        // Syncthing writes a hidden file and renames it; a plain write
        // is done when the writer closes it. A bare "created" may still
        // be empty, so it waits for one of those.
        if matches!(event, gio::FileMonitorEvent::ChangesDoneHint | gio::FileMonitorEvent::MovedIn | gio::FileMonitorEvent::Renamed) {
            open_sent_tabs(&s, &dir);
        }
    });
    shared.borrow_mut().tab_watch = Some(monitor);
}

/// The passwords stay open for the session, and close when the screen
/// is locked. The locker (bolt) writes `~/.cache/screenlock/locked` as it
/// starts; inotify wakes gaze then, and at no other time.
fn watch_lock(shared: &Shared) {
    let Some(home) = std::env::var_os("HOME") else { return };
    let dir = std::path::PathBuf::from(home).join(".cache/screenlock");
    let _ = std::fs::create_dir_all(&dir);
    let Ok(monitor) = gio::File::for_path(&dir).monitor_directory(gio::FileMonitorFlags::NONE, gio::Cancellable::NONE) else { return };
    let s = shared.clone();
    monitor.connect_changed(move |_, _, _, _| {
        let Ok(mut a) = s.try_borrow_mut() else { return };
        if a.store.unlocked() {
            a.store.lock();
            debug("passwords locked with the screen");
        }
    });
    shared.borrow_mut().lock_watch = Some(monitor);
}

fn open_sent_tabs(shared: &Shared, dir: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut files: Vec<PathBuf> = entries.flatten().map(|e| e.path())
        .filter(|p| p.is_file() && !p.file_name().and_then(|n| n.to_str()).unwrap_or(".").starts_with('.'))
        .collect();
    files.sort();
    let mut n = 0;
    for f in files {
        let text = std::fs::read_to_string(&f).unwrap_or_default();
        if std::fs::remove_file(&f).is_err() { continue; }
        let url = text.lines().next().and_then(|l| l.split('\t').next()).unwrap_or("").trim().to_string();
        if !url.starts_with("http") { continue; }
        open_tab(shared, &url, true);
        n += 1;
    }
    if n == 1 { set_message(shared, "A tab from the phone"); }
    if n > 1 { set_message(shared, &format!("{} tabs from the phone", n)); }
}

fn style(font_size: u32) {
    let px = font_size.clamp(8, 40);
    let css = format!("
        .tabbar, .statusbar {{ font-family: monospace; font-size: {px}px; padding: 2px 6px;
                              background: #1e1e1e; color: #c8c8c8; }}
        .statusbar.loading {{ background: #17406e; color: #ffffff; }}
        .cmdline {{ font-family: monospace; font-size: {px}px; background: #101010; color: #ffffff;
                   border: none; border-radius: 0; padding: 2px 6px; min-height: 0; }}
        .completion {{ font-family: monospace; font-size: {px}px; padding: 4px 6px; background: #141414; color: #c8c8c8; }}
    ");
    let provider = gtk::CssProvider::new();
    provider.load_from_string(&css);
    if let Some(display) = gdk::Display::default() {
        gtk::style_context_add_provider_for_display(&display, &provider, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
    }
}

/// A web view for tab `id`, wired to the page script and the signals gaze
/// listens to. Each view gets its own content manager so a message from
/// the page says which tab sent it.
fn make_view(shared: &Shared, id: u64, related: Option<&WebView>) -> WebView {
    let (settings, zoom, filter, dark, private, quiet) = {
        let a = shared.borrow();
        let quiet = a.tabs.tabs.iter().find(|t| t.id == id).is_some_and(|t| video_page(&a, &t.uri));
        (a.settings.clone(), a.cfg.zoom, a.filter.clone(), dark_wanted(&a), a.tabs.is_private(id), quiet)
    };
    let session = if private { private_session(shared) } else { shared.borrow().session.clone() };
    let ucm = UserContentManager::new();
    ucm.add_script(&page_script());
    ucm.add_style_sheet(&play_fix());
    if dark { ucm.add_script(&dark_script(&shared.borrow())); }
    ucm.register_script_message_handler("gaze", None);
    {
        let s = shared.clone();
        ucm.connect_script_message_received(Some("gaze"), move |_, value| {
            let text = value.to_str();
            on_message(&s, id, &text);
        });
    }
    if let Some(f) = &filter { ucm.add_filter(f); }
    let view = match related {
        // A popup shares its opener's process and session, so the two
        // pages can talk (window.opener, postMessage).
        Some(parent) => WebView::builder().related_view(parent).user_content_manager(&ucm).settings(&settings).build(),
        None => {
            let b = WebView::builder().network_session(&session).user_content_manager(&ucm).settings(&settings);
            // A video page shown in gaze is there to be read, and the
            // player may be playing the same video: nothing in this tab
            // starts by itself.
            if quiet { b.website_policies(&WebsitePolicies::builder().autoplay(AutoplayPolicy::Deny).build()).build() } else { b.build() }
        }
    };
    view.set_vexpand(true);
    view.set_hexpand(true);
    view.set_zoom_level(zoom);
    {
        let a = shared.borrow();
        if let Some(t) = a.tabs.tabs.iter().find(|t| t.id == id) { fit_base(&a, &view, &t.uri); }
    }

    // A page asking for the microphone or the camera. Answering is not
    // optional: an unanswered request leaves the page waiting for ever,
    // which is what a call page looks like when it seems to hang.
    {
        let s = shared.clone();
        view.connect_permission_request(move |v, req| {
            let Some(_) = req.downcast_ref::<webkit6::UserMediaPermissionRequest>() else {
                return false;
            };
            let site = site_key(&v.uri().map(|u| u.to_string()).unwrap_or_default());
            // The borrow ends here on purpose: set_message below takes
            // the same cell, and a borrow held across it panics.
            let allowed = s.borrow().mic_sites.get(&site).unwrap_or(false);
            if allowed {
                req.allow();
            } else {
                req.deny();
                set_message(&s, &format!("{site} wants the microphone or camera; :mic lets it in"));
            }
            true
        });
    }

    {
        let s = shared.clone();
        view.connect_load_changed(move |v, event| {
            match event {
                LoadEvent::Started => {
                    let mut a = s.borrow_mut();
                    if a.mode == Mode::Insert || a.mode == Mode::Hint { a.mode = Mode::Normal; }
                    a.hover.clear();
                    if let Some(i) = a.tabs.index_of(id) {
                        if let Some(u) = v.uri() { a.tabs.tabs[i].uri = u.to_string(); }
                        a.tabs.tabs[i].scrolled = None;
                        a.tabs.tabs[i].place = None;
                    }
                    drop(a);
                    if let Some(u) = v.uri() { fit_base(&s.borrow(), v, &u); }
                    refresh(&s);
                }
                // A redirect may land on another site.
                LoadEvent::Committed => {
                    if let Some(u) = v.uri() { fit_base(&s.borrow(), v, &u); }
                    refresh(&s);
                }
                LoadEvent::Finished => {
                    let back = { let mut a = s.borrow_mut(); a.tabs.index_of(id).and_then(|i| a.tabs.tabs[i].restore_to.take()) };
                    if let Some(y) = back { run_js(v, &js::scroll_to_y(y)); }
                    refresh(&s);
                    // A private tab is in no history and no session file,
                    // and a login is filled there only when asked (gp).
                    if !private {
                        let (uri, title) = (v.uri().map(|u| u.to_string()).unwrap_or_default(),
                                            v.title().map(|t| t.to_string()).unwrap_or_default());
                        s.borrow_mut().hist.record(&uri, &title);
                        schedule_save(&s);
                        maybe_fill(&s, id);
                    }
                    end_spare_web_processes();
                }
                _ => refresh(&s),
            }
        });
    }
    {
        let s = shared.clone();
        view.connect_title_notify(move |v| {
            {
                let mut a = s.borrow_mut();
                let title = v.title().map(|t| t.to_string()).unwrap_or_default();
                if let Some(i) = a.tabs.index_of(id) {
                    a.tabs.tabs[i].title = title.clone();
                    let uri = a.tabs.tabs[i].uri.clone();
                    if !private { a.hist.retitle(&uri, &title); }
                }
            }
            refresh(&s);
            if !private { schedule_save(&s); }
        });
    }
    {
        let s = shared.clone();
        view.connect_uri_notify(move |v| {
            {
                let mut a = s.borrow_mut();
                if let Some(i) = a.tabs.index_of(id) {
                    if let Some(u) = v.uri() { a.tabs.tabs[i].uri = u.to_string(); }
                }
            }
            refresh(&s);
            if !private { schedule_save(&s); }
        });
    }
    {
        let s = shared.clone();
        view.connect_estimated_load_progress_notify(move |_| refresh(&s));
    }
    {
        // A tab that plays sound says so in the tab bar. WebKit tells when
        // the sound starts and stops, so nothing is asked on a timer.
        let s = shared.clone();
        view.connect_is_playing_audio_notify(move |v| {
            {
                let mut a = s.borrow_mut();
                if let Some(i) = a.tabs.index_of(id) { a.tabs.tabs[i].audio = v.is_playing_audio(); }
            }
            debug(if v.is_playing_audio() { "a tab plays sound" } else { "a tab went quiet" });
            refresh(&s);
            // Off screen and quiet now: the stop the sound held back waits again.
            let hidden = s.borrow().ui.window.surface().and_then(|sf| sf.downcast::<gdk::Toplevel>().ok())
                .is_some_and(|t| t.state().contains(gdk::ToplevelState::MINIMIZED));
            if hidden && !v.is_playing_audio() { on_screen(&s, false); }
        });
    }
    {
        let s = shared.clone();
        view.connect_mouse_target_changed(move |_, hit, _| {
            s.borrow_mut().hover = hit.link_uri().map(|u| u.to_string()).unwrap_or_default();
            refresh(&s);
        });
    }
    if let Some(fc) = view.find_controller() {
        // A search with no match says so in the status line; the next
        // search that finds one takes the note away.
        let s = shared.clone();
        fc.connect_failed_to_find_text(move |fc| {
            set_message(&s, &no_match(&fc.search_text().unwrap_or_default()));
        });
        let s = shared.clone();
        fc.connect_found_text(move |_, _| {
            if s.borrow().message.starts_with(NO_MATCH) { set_message(&s, ""); }
        });
    }
    {
        // An upload button: pointer picks the files, in a terminal window.
        let s = shared.clone();
        view.connect_run_file_chooser(move |_, req| {
            pick_files(&s, req.clone());
            true
        });
    }
    {
        // A page whose web process died stays on screen, frozen, with no
        // title. The status line says why, and errors.log keeps it.
        let s = shared.clone();
        view.connect_web_process_terminated(move |v, reason| {
            let why = match reason {
                WebProcessTerminationReason::ExceededMemoryLimit => "used more memory than WebKit allows, so WebKit stopped it",
                WebProcessTerminationReason::Crashed => "crashed",
                _ => return,
            };
            let uri = v.uri().map(|u| u.to_string()).unwrap_or_default();
            if !private { log_error(&uri, why); }
            set_message(&s, &format!("The page {why}. r reloads it"));
        });
    }
    // A page that fails to load leaves one line in ~/.gaze/errors.log:
    // the time, the address and what went wrong. It runs only on failure.
    view.connect_load_failed(move |_, _, uri, err| {
        if !private { log_error(uri, &format!("{} ({:?} {})", err, err.domain(), err.code())); }
        false
    });
    {
        let s = shared.clone();
        view.connect_decide_policy(move |_, decision, kind| {
            match kind {
                PolicyDecisionType::NewWindowAction => {
                    if let Some(nav) = decision.downcast_ref::<NavigationPolicyDecision>() {
                        if let Some(uri) = nav.navigation_action().and_then(|a| a.request()).and_then(|r| r.uri()) {
                            let s = s.clone();
                            glib::idle_add_local_once(move || { open_tab_as(&s, &uri, true, private); });
                        }
                    }
                    decision.ignore();
                    true
                }
                PolicyDecisionType::NavigationAction => {
                    let Some(nav) = decision.downcast_ref::<NavigationPolicyDecision>() else { return false };
                    let Some(action) = nav.navigation_action() else { return false };
                    // A mail link, clicked or followed by a hint: WebKit has
                    // no page to show for it, so it stops here.
                    if let Some(uri) = action.request().and_then(|r| r.uri()).filter(|u| is_mail(u)) {
                        mail(&s, &uri);
                        decision.ignore();
                        return true;
                    }
                    if action.is_user_gesture() {
                        if let Some(uri) = action.request().and_then(|r| r.uri()) {
                            if is_video(&s, &uri) {
                                play(&s, &uri);
                                decision.ignore();
                                return true;
                            }
                        }
                    }
                    let ctrl = action.modifiers() & gdk::ModifierType::CONTROL_MASK.bits() != 0;
                    let wants_tab = action.mouse_button() == 2 || (action.mouse_button() == 1 && ctrl);
                    if wants_tab && action.is_user_gesture() {
                        if let Some(uri) = action.request().and_then(|r| r.uri()) {
                            let s = s.clone();
                            glib::idle_add_local_once(move || { open_tab_as(&s, &uri, true, private); });
                            decision.ignore();
                            return true;
                        }
                    }
                    false
                }
                PolicyDecisionType::Response => {
                    if let Some(r) = decision.downcast_ref::<ResponsePolicyDecision>() {
                        if !r.is_mime_type_supported() {
                            decision.download();
                            return true;
                        }
                    }
                    false
                }
                _ => false,
            }
        });
    }
    {
        // window.open(): give the page a real window as a new tab, so
        // sign-in popups that report back to their opener keep working.
        let s = shared.clone();
        view.connect_create(move |parent, action| {
            // A page that opens a video in a window of its own gets no
            // window at all: the player takes it, and no empty tab is
            // left behind.
            if let Some(uri) = action.request().and_then(|r| r.uri()) {
                if is_mail(&uri) {
                    mail(&s, &uri);
                    return None;
                }
                if is_video(&s, &uri) {
                    play(&s, &uri);
                    return None;
                }
            }
            let popup = popup_tab(&s, parent);
            Some(popup.upcast())
        });
    }
    {
        let s = shared.clone();
        view.connect_close(move |_| {
            // Not inside WebKit's own signal: the view goes away a moment later.
            let s = s.clone();
            glib::idle_add_local_once(move || {
                let idx = s.borrow().tabs.index_of(id);
                if let Some(i) = idx { close_tab(&s, i); }
            });
        });
    }
    {
        // HTTP basic auth: answer from the saved logins when they know
        // the host; otherwise WebKit's own dialog asks.
        let s = shared.clone();
        view.connect_authenticate(move |_, request| {
            let host = request.host().map(|h| h.to_string()).unwrap_or_default();
            // A private tab and a proxy get no saved login, and no offer
            // to save the one typed.
            let plain = private || request.is_for_proxy();
            if !plain && !request.is_retry() {
                let typed = s.borrow_mut().typed.remove(&id);
                let (login, locked) = {
                    let a = s.borrow();
                    let free = a.tabs.current().map(|t| t.id) == Some(id) && !matches!(a.mode, Mode::Command | Mode::Prompt);
                    (login_for_host(&a, &host), !typed && free && !a.store.unlocked() && a.store.exists())
                };
                if let Some(l) = login {
                    request.authenticate(Some(&Credential::new(&l.username, &l.password, CredentialPersistence::ForSession)));
                    return true;
                }
                if locked {
                    // The locked store may know this login. The request
                    // waits for the master password; after_unlock answers it.
                    begin_ask(&s, Ask::Master(Then::Answer(id, request.clone())), "");
                    return true;
                }
            }
            // WebKit's own dialog from here. on_key lets the keys through
            // to it for as long as the request is noted here.
            s.borrow_mut().login_boxes.insert(id, request.clone());
            let gone = {
                let s = s.clone();
                move |r: &AuthenticationRequest| {
                    let mut a = s.borrow_mut();
                    if a.login_boxes.get(&id) == Some(r) { a.login_boxes.remove(&id); }
                }
            };
            request.connect_cancelled(gone.clone());
            // What you type into the dialog never passes the page script,
            // so the offer to save it starts here, once the site has let
            // the login in.
            let origin = request.security_origin().map(|o| o.to_str().to_string())
                .filter(|o| o.contains("://")).unwrap_or_else(|| format!("https://{}", host));
            let s = s.clone();
            request.connect_authenticated(move |r, credential| {
                gone(r);
                if plain { return; }
                let mut c = credential.clone();
                offer_save(&s, Login {
                    origin: origin.clone(),
                    username: c.username().map(|u| u.to_string()).unwrap_or_default(),
                    password: c.password().map(|p| p.to_string()).unwrap_or_default(),
                    ..Login::default()
                });
            });
            false
        });
    }
    view
}

/// The saved login for the host of a site's own login box, https first.
fn login_for_host(a: &App, host: &str) -> Option<Login> {
    a.store.for_site(&format!("https://{}", host)).first().map(|l| (*l).clone())
        .or_else(|| a.store.for_site(&format!("http://{}", host)).first().map(|l| (*l).clone()))
}

/// Give a login box that gaze held back to WebKit, to be typed in. WebKit
/// shows its dialog only when it meets the request, so the page loads once
/// more; `typed` keeps a locked store from holding that one back as well.
fn hand_back(shared: &Shared, id: u64, request: &AuthenticationRequest) {
    let view = {
        let mut a = shared.borrow_mut();
        a.typed.insert(id);
        a.views.get(&id).cloned()
    };
    let uri = view.as_ref().and_then(|v| v.uri());
    request.cancel();
    if let (Some(v), Some(uri)) = (view, uri) { v.load_uri(&uri); }
}

fn attach(shared: &Shared, id: u64, view: WebView) {
    let mut a = shared.borrow_mut();
    a.ui.stack.add_child(&view);
    a.views.insert(id, view);
}

fn on_download(download: &Download, dir: PathBuf) {
    download.connect_decide_destination(move |d, suggested| {
        let _ = std::fs::create_dir_all(&dir);
        let mut path = dir.join(suggested);
        let mut n = 1;
        while path.exists() {
            path = dir.join(format!("{}.{}", suggested, n));
            n += 1;
        }
        d.set_destination(&path.to_string_lossy());
        let name = suggested.to_string();
        with_app(|s| set_message(s, &format!("Downloading {}", name)));
        true
    });
    download.connect_finished(|d| {
        let name = d.destination().map(|p| p.to_string()).unwrap_or_default();
        with_app(|s| set_message(s, &format!("Downloaded {}", name)));
    });
    download.connect_failed(|_, err| {
        let text = err.to_string();
        with_app(|s| set_message(s, &format!("Download failed: {}", text)));
    });
}

// ------------------------------------------------------------- the view

fn current_view(a: &App) -> Option<WebView> {
    a.tabs.current().and_then(|t| a.views.get(&t.id)).cloned()
}

/// Play Console colours its dialogs and cards with CSS `if()`, which this
/// WebKit cannot read, so the "Switch apps" dialog had no background and
/// the page showed through it. Declaring the property a colour turns the
/// value WebKit cannot read into white. On play.google.com alone. It
/// has to be an author sheet: from a user sheet WebKit ignores @property.
fn play_fix() -> UserStyleSheet {
    UserStyleSheet::new(
        "@property --card-background-color { syntax: '<color>'; inherits: false; initial-value: #fff; }",
        UserContentInjectedFrames::TopFrame, UserStyleLevel::Author, &["https://play.google.com/*"], &[],
    )
}

fn page_script() -> UserScript {
    UserScript::new(js::PAGE, UserContentInjectedFrames::AllFrames, UserScriptInjectionTime::Start, &[], &[])
}

/// The name a dark-pages setting is filed under: the site's host with
/// no `www.`, or the scheme for a page that has no host of its own.
fn site_key(uri: &str) -> String {
    let Some((scheme, rest)) = uri.split_once("://") else {
        return uri.split(':').next().unwrap_or("page").to_ascii_lowercase();
    };
    if scheme != "http" && scheme != "https" { return scheme.to_ascii_lowercase(); }
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = host.rsplit('@').next().unwrap_or(host);
    let host = host.split(':').next().unwrap_or(host);
    host.trim_start_matches("www.").to_ascii_lowercase()
}

/// Whether this page gets dark treatment: what the site was filed
/// under, or the default from config.yml.
fn dark_here(a: &App, uri: &str) -> bool {
    a.dark_sites.get(&site_key(uri)).unwrap_or(a.cfg.dark)
}

/// What a view shows before its page paints: the grey of the bars where
/// dark pages are on for the site, so a new tab does not flash white,
/// and white where they are off. Set only when it changes.
fn fit_base(a: &App, view: &WebView, uri: &str) {
    let want = if dark_here(a, uri) { gdk::RGBA::new(44.0 / 255.0, 44.0 / 255.0, 44.0 / 255.0, 1.0) } else { gdk::RGBA::WHITE };
    if view.background_color() != want { view.set_background_color(&want); }
}

/// The same for every open view, after a dark-pages setting changed.
fn fit_bases(a: &App) {
    for (id, v) in &a.views {
        if let Some(t) = a.tabs.tabs.iter().find(|t| t.id == *id) { fit_base(a, v, &t.uri); }
    }
}

/// The dark script with the site list and the default in front of it.
fn dark_source(a: &App) -> String {
    let filed: serde_json::Map<String, serde_json::Value> = a.dark_sites.sites.iter()
        .map(|(site, on)| (site.clone(), serde_json::Value::Bool(*on))).collect();
    format!("window.__gazeDarkSites={};window.__gazeDarkDefault={};{}",
            serde_json::Value::Object(filed), a.cfg.dark, js::DARK)
}

/// The dark stylesheet goes on the page itself, never on a frame inside
/// it: the page's own filter already covers those, and a second one
/// would turn them back to light.
fn dark_script(a: &App) -> UserScript {
    UserScript::new(&dark_source(a), UserContentInjectedFrames::TopFrame, UserScriptInjectionTime::Start, &[], &[])
}

/// True while any page could want dark treatment. With the default off
/// and no site asking for it, the script is never put on a page.
fn dark_wanted(a: &App) -> bool { a.cfg.dark || a.dark_sites.any_on() }

/// A dark GTK theme is what WebKit reports to a page as
/// `prefers-color-scheme: dark`, so every site with a dark style of its
/// own switches to it.
fn prefer_dark(on: bool) {
    if let Some(s) = gtk::Settings::default() { s.set_gtk_application_prefer_dark_theme(on); }
}

/// Dark pages on or off for the site you are on, kept for next time.
/// Other tabs are left as they are; only their next page reads the
/// Let this site have the microphone and the camera, or take them back.
/// The page is reloaded either way, since a page only asks once.
fn toggle_mic(shared: &Shared) {
    let (site, on) = {
        let a = shared.borrow();
        let uri = a.tabs.current().map(|t| t.uri.clone()).unwrap_or_default();
        let site = site_key(&uri);
        let on = !a.mic_sites.get(&site).unwrap_or(false);
        (site, on)
    };
    shared.borrow_mut().mic_sites.set(&site, on);
    set_message(shared, &format!("{site} {} the microphone and camera", if on { "may use" } else { "may not use" }));
    if let Some(v) = current_view(&shared.borrow()) {
        v.reload();
    }
}

/// changed list.
fn toggle_dark(shared: &Shared) {
    let (site, on) = {
        let a = shared.borrow();
        let uri = a.tabs.current().map(|t| t.uri.clone()).unwrap_or_default();
        let site = site_key(&uri);
        let on = !dark_here(&a, &uri);
        (site, on)
    };
    let here = current_view(&shared.borrow());
    {
        let mut a = shared.borrow_mut();
        a.dark_sites.set(&site, on);
    }
    let (source, wanted) = {
        let a = shared.borrow();
        (dark_source(&a), dark_wanted(&a))
    };
    for v in shared.borrow().views.values() {
        if let Some(ucm) = v.user_content_manager() {
            ucm.remove_all_scripts();
            ucm.add_script(&page_script());
            if wanted { ucm.add_script(&UserScript::new(&source, UserContentInjectedFrames::TopFrame, UserScriptInjectionTime::Start, &[], &[])); }
        }
    }
    if let Some(v) = here { run_js(&v, if on { &source } else { js::UNDARK }); }
    fit_bases(&shared.borrow());
    set_message(shared, &format!("Dark pages {} for {}", if on { "on" } else { "off" }, site));
}

/// Ctrl-a, as in the rest of the Fe2O3 suite: a Claude session about the
/// page, in a terminal window of its own.
fn claude(shared: &Shared) {
    let Some(view) = current_view(&shared.borrow()) else { return };
    let (uri, title, terminal) = {
        let a = shared.borrow();
        let t = a.tabs.current();
        (t.map(|t| t.uri.clone()).unwrap_or_default(), t.map(|t| t.title.clone()).unwrap_or_default(), a.cfg.terminal.clone())
    };
    let shared = shared.clone();
    run_js_then(&view, "document.body ? document.body.innerText : ''", move |v| {
        let text = v.map(|v| v.to_str().to_string()).unwrap_or_default();
        let said = start_claude(&terminal, &format!("{title}\n{uri}\n\n{text}\n"));
        set_message(&shared, &said);
    });
}

/// The name of the file a page is handed over in: its title with a dash
/// for each space, so the path is one word wherever it is pasted. The
/// part of the address after `#` is added, so each view of a page that
/// names its views there gets a file of its own.
fn hand_name(title: &str, uri: &str) -> String {
    let name = page_name(title, uri, "txt").replace(' ', "-");
    let part: String = uri.split_once('#').map(|(_, f)| f).unwrap_or("")
        .chars().filter(|c| c.is_alphanumeric() || *c == '-' || *c == '_').take(40).collect();
    if part.is_empty() { name } else { format!("{}-{}.txt", name.trim_end_matches(".txt"), part) }
}

/// yY: hand the page to a program that cannot see the tab, such as a
/// Claude session in a terminal. The page's address, title and text go to
/// a file only you can read, under the runtime folder, and the file's
/// path goes to the clipboard. A page with frames gets a second file
/// beside it, the whole page as MHTML, since a frame's text is not in the
/// page's own text. The files go when you log out.
fn hand(shared: &Shared) {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let Some(view) = current_view(&shared.borrow()) else { return };
    let (uri, title) = {
        let a = shared.borrow();
        let t = a.tabs.current();
        (t.map(|t| t.uri.clone()).unwrap_or_default(), t.map(|t| t.title.clone()).unwrap_or_default())
    };
    let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR").map(|d| PathBuf::from(d).join("gaze-hand")) else {
        set_message(shared, "No runtime folder to hand the page over in");
        return;
    };
    if let Err(e) = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir) {
        set_message(shared, &format!("{}: {}", dir.display(), e));
        return;
    }
    let path = dir.join(hand_name(&title, &uri));
    let shared = shared.clone();
    let saver = view.clone();
    let code = "JSON.stringify([document.body ? document.body.innerText : '', document.querySelectorAll('iframe,frame').length])";
    run_js_then(&view, code, move |v| {
        let (text, frames) = v.and_then(|v| serde_json::from_str::<(String, u32)>(v.to_str().as_str()).ok()).unwrap_or_default();
        let whole = path.with_extension("mhtml");
        let note = if frames > 0 { format!("Frames: {} (MHTML; the page has frames, and their text is in that file)\n", whole.display()) } else { String::new() };
        let wrote = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&path)
            .and_then(|mut f| f.write_all(format!("{uri}\n{title}\n{note}\n{text}\n").as_bytes()));
        if let Err(e) = wrote {
            set_message(&shared, &format!("{}: {}", path.display(), e));
            return;
        }
        if frames > 0 {
            saver.save_to_file(&gio::File::for_path(&whole), SaveMode::Mhtml, None::<&gio::Cancellable>, |_| {});
        } else {
            let _ = std::fs::remove_file(&whole);
        }
        clipboard().set_text(&path.display().to_string());
        set_message(&shared, &format!("Handed {}", path.display()));
    });
}

/// Open `claude` in a new terminal window on `page`. The page goes to a
/// file only you can read, named in the opening prompt, and the file goes
/// when the window closes.
fn start_claude(terminal: &str, page: &str) -> String {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    // glass runs a command only by its full path.
    let Some(claude) = std::env::var_os("PATH")
        .and_then(|p| std::env::split_paths(&p).map(|d| d.join("claude")).find(|f| f.is_file()))
    else { return "claude is not on the PATH".into() };
    let mut words = terminal.split_whitespace();
    let Some(term) = words.next() else { return "Name a terminal in config.yml to open Claude in".into() };
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let file = std::env::temp_dir().join(format!("gaze-claude-{}-{nanos}.txt", std::process::id()));
    let wrote = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&file)
        .and_then(|mut f| f.write_all(page.as_bytes()));
    if let Err(e) = wrote { return format!("Could not write the page for Claude: {e}"); }
    let prompt = format!(
        "I am in gaze, my web browser. The page on my screen is in {}: read it first. \
         Answer briefly, and ask what I want to know if I have not said.",
        file.display()
    );
    let null = std::process::Stdio::null;
    match std::process::Command::new(term).args(words).arg(&claude).arg(&prompt)
        .stdin(null()).stdout(null()).stderr(null()).spawn() {
        Ok(child) => {
            glib::child_watch_add(glib::Pid(child.id() as i32), move |_, _| { let _ = std::fs::remove_file(&file); });
            "Claude opens in a new window".into()
        }
        Err(e) => {
            let _ = std::fs::remove_file(&file);
            format!("{term}: {e}")
        }
    }
}

/// Ctrl-g in a text field: its text opens in the editor, in a terminal
/// window of its own, and what is saved there goes back into the field
/// when that window closes. A password field is left alone.
fn edit_text(shared: &Shared) {
    let Some(view) = current_view(&shared.borrow()) else { return };
    let (terminal, editor) = { let a = shared.borrow(); (a.cfg.terminal.clone(), a.cfg.editor.clone()) };
    let shared = shared.clone();
    let page = view.clone();
    run_js_then(&view, "window.__gaze ? window.__gaze.editText() : null", move |v| {
        let Some(text) = v.filter(|v| v.is_string()).map(|v| v.to_str().to_string()) else {
            set_message(&shared, "No text field has the focus");
            return;
        };
        let said = start_editor(&terminal, &editor, text, page);
        set_message(&shared, &said);
    });
}

/// Open the editor on `text` in a new terminal window. The text goes to a
/// file only you can read; when the window closes, what the file holds
/// goes into the field and the file goes.
fn start_editor(terminal: &str, editor: &str, text: String, view: WebView) -> String {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut ed = editor.split_whitespace();
    let program = ed.next().and_then(find_program);
    let Some(program) = program else { return format!("The editor \"{editor}\" is not on the PATH (editor in config.yml)") };
    let mut words = terminal.split_whitespace();
    let Some(term) = words.next() else { return "Name a terminal in config.yml to open the editor in".into() };
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let file = std::env::temp_dir().join(format!("gaze-edit-{}-{nanos}.txt", std::process::id()));
    let wrote = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&file)
        .and_then(|mut f| f.write_all(text.as_bytes()));
    if let Err(e) = wrote { return format!("Could not write the text for the editor: {e}"); }
    let null = std::process::Stdio::null;
    match std::process::Command::new(term).args(words).arg(&program).args(ed).arg(&file)
        .stdin(null()).stdout(null()).stderr(null()).spawn() {
        Ok(child) => {
            // The page is not for another thread, so the watch stays on this one.
            glib::child_watch_add_local(glib::Pid(child.id() as i32), move |_, _| {
                let after = std::fs::read_to_string(&file).ok();
                let _ = std::fs::remove_file(&file);
                if let Some(new) = after.and_then(|a| saved(&text, a)) {
                    run_js(&view, &format!("window.__gaze && window.__gaze.setText({})", js_str(&new)));
                }
            });
            "The field opens in the editor".into()
        }
        Err(e) => {
            let _ = std::fs::remove_file(&file);
            format!("{term}: {e}")
        }
    }
}

/// One line in ~/.gaze/errors.log: the time, the address and what went wrong.
fn log_error(uri: &str, what: &str) {
    use std::io::Write;
    let path = config::expand("~/.gaze/errors.log");
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let _ = writeln!(f, "{now}\t{uri}\t{what}");
    }
}

/// The full path of a program; glass runs a command only by its full path.
fn find_program(name: &str) -> Option<PathBuf> {
    if name.contains('/') { return Some(PathBuf::from(name)); }
    std::env::var_os("PATH").and_then(|p| std::env::split_paths(&p).map(|d| d.join(name)).find(|f| f.is_file()))
}

/// An upload button on a page: pointer opens in a terminal window, where
/// `t` tags files and `q` ends. When the window closes, the tagged files go
/// to the page; none tagged cancels. GTK's own file dialog never showed on
/// this desktop and left the tab waiting for it.
fn pick_files(shared: &Shared, req: FileChooserRequest) {
    let terminal = shared.borrow().cfg.terminal.clone();
    let mut words = terminal.split_whitespace();
    let (Some(term), Some(pointer)) = (words.next(), find_program("pointer")) else {
        req.cancel();
        set_message(shared, "Picking a file needs a terminal in config.yml and pointer on the PATH");
        return;
    };
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let file = std::env::temp_dir().join(format!("gaze-pick-{}-{nanos}.txt", std::process::id()));
    let null = std::process::Stdio::null;
    match std::process::Command::new(term).args(words).arg(&pointer).arg(format!("--pick={}", file.display()))
        .stdin(null()).stdout(null()).stderr(null()).spawn() {
        Ok(child) => {
            let s = shared.clone();
            glib::child_watch_add_local(glib::Pid(child.id() as i32), move |_, _| {
                let list = std::fs::read_to_string(&file).unwrap_or_default();
                let _ = std::fs::remove_file(&file);
                let files = picked_files(&list, req.selects_multiple());
                if files.is_empty() {
                    req.cancel();
                    set_message(&s, "No file tagged, so nothing went to the page");
                } else {
                    req.select_files(&files);
                    set_message(&s, &sent_note(&files));
                }
            });
            set_message(shared, "Pick in pointer: t tags a file, q sends the tagged files");
        }
        Err(e) => {
            req.cancel();
            set_message(shared, &format!("{term}: {e}"));
        }
    }
}

/// What the status line says once files went to the page: their names and size.
fn sent_note(files: &[&str]) -> String {
    let bytes: u64 = files.iter().filter_map(|f| std::fs::metadata(f).ok()).map(|m| m.len()).sum();
    let names: Vec<&str> = files.iter().map(|f| f.rsplit('/').next().unwrap_or(f)).collect();
    format!("Sent to the page: {} ({:.1} MB). The page uploads it now", names.join(", "), bytes as f64 / 1e6)
}

/// The files pointer wrote, one path a line; the first only when the page
/// takes one file.
fn picked_files(list: &str, many: bool) -> Vec<&str> {
    list.lines().filter(|l| !l.trim().is_empty()).take(if many { usize::MAX } else { 1 }).collect()
}

/// What goes back into a field after the editor: nothing when the text is
/// as it was. An editor ends a file with a newline; a field that had none
/// gets none.
fn saved(before: &str, after: String) -> Option<String> {
    let after = if before.ends_with('\n') { after } else { after.strip_suffix('\n').map(str::to_string).unwrap_or(after) };
    (after != before).then_some(after)
}

fn run_js(view: &WebView, code: &str) {
    view.evaluate_javascript(code, None, None, None::<&gio::Cancellable>, |_| {});
}

fn run_js_then(view: &WebView, code: &str, then: impl FnOnce(Option<jsc::Value>) + 'static) {
    view.evaluate_javascript(code, None, None, None::<&gio::Cancellable>, move |r| then(r.ok()));
}

fn js_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into())
}

/// True once a new build has replaced the program file this copy runs
/// from: Linux then marks the running copy " (deleted)". One readlink
/// per bar draw until it fires, none after.
fn rebuilt() -> bool {
    use std::sync::atomic::{AtomicBool, Ordering};
    static OLD: AtomicBool = AtomicBool::new(false);
    if OLD.load(Ordering::Relaxed) { return true; }
    let old = std::fs::read_link("/proc/self/exe")
        .map(|p| p.to_string_lossy().ends_with(" (deleted)"))
        .unwrap_or(false);
    if old { OLD.store(true, Ordering::Relaxed); }
    old
}

fn refresh(shared: &Shared) {
    let (bar, left, right, title) = {
        let a = shared.borrow();
        // The bar's width in characters of its font; unknown before it is shown.
        let w = a.ui.tabbar.width();
        let ten = a.ui.tabbar.create_pango_layout(Some("0000000000")).pixel_size().0;
        let cols = if w > 0 && ten > 0 { (w * 10 / ten) as usize } else { usize::MAX };
        let bar = tabbar_markup(&a.tabs, cols);
        let mode = match a.mode {
            Mode::Insert => "<b>-- INSERT --</b>  ",
            Mode::Hint => "<b>HINT</b>  ",
            Mode::Prompt => "<b>?</b>  ",
            _ => "",
        };
        let keys = if a.keys.is_empty() { String::new() } else { format!("   <b>{}</b>", glib::markup_escape_text(&a.keys)) };
        // The version shows only on the start page, so the bar says it here.
        let old = if rebuilt() {
            format!("<span foreground=\"#ff8700\"><b>gaze v{} is old: restart</b></span>   ", env!("CARGO_PKG_VERSION"))
        } else {
            String::new()
        };
        let left = format!("{}{}{}{}", old, mode, glib::markup_escape_text(&a.message), keys);
        let right = right_label(&a);
        let t = a.tabs.current().map(|t| if t.title.is_empty() { t.uri.clone() } else { t.title.clone() }).unwrap_or_default();
        let title = if t.is_empty() { "gaze".to_string() } else { format!("{} - gaze", t) };
        (bar, left, right, title)
    };
    let a = shared.borrow();
    // The bar is blue while the page in view loads.
    let loading = current_view(&a).is_some_and(|v| v.estimated_load_progress() < 1.0);
    if loading != a.ui.bottom.has_css_class("loading") {
        if loading { a.ui.bottom.add_css_class("loading") } else { a.ui.bottom.remove_css_class("loading") }
    }
    a.ui.tabbar.set_markup(&bar);
    a.ui.status.set_markup(&left);
    a.ui.right.set_text(&right);
    // Each new title wakes every program that shows it (a status bar) and
    // the X server, and this runs on every move of the mouse over a link.
    if a.ui.window.title().is_none_or(|t| t.as_str() != title) {
        a.ui.window.set_title(Some(&title));
    }
}

/// The right end of the status bar: the link under the mouse, or the
/// address with how far it has loaded or how far down the reader is,
/// then a moon when dark pages are on for this site and a sun when off.
fn right_label(a: &App) -> String {
    let tab = a.tabs.current();
    let uri = tab.map(|t| t.uri.as_str()).unwrap_or("");
    let progress = current_view(a).map(|v| v.estimated_load_progress()).unwrap_or(1.0);
    right_text(&a.hover, progress, uri, tab.and_then(|t| t.scrolled), dark_here(a, uri))
}

fn right_text(hover: &str, progress: f64, uri: &str, scrolled: Option<u8>, dark: bool) -> String {
    let text = if !hover.is_empty() {
        hover.to_string()
    } else if progress < 1.0 {
        format!("{:.0}%  {}", progress * 100.0, uri)
    } else if let Some(p) = scrolled {
        format!("{uri}  {p}%")
    } else {
        uri.to_string()
    };
    format!("{text}  {}", if dark { DARK_MARK } else { LIGHT_MARK })
}

/// End the status bar: dark pages on, or off, for the site in view.
const DARK_MARK: &str = "☾";
const LIGHT_MARK: &str = "☀";

/// Stands before the title of a private tab in the tab bar.
const PRIVATE_MARK: &str = "⊘ ";

/// The tab bar for a bar `cols` characters wide. Titles get as many
/// letters as lets every tab fit, from 40 down to 12; with more tabs than
/// that the bar starts a few tabs before the current one, so it shows.
fn tabbar_markup(tabs: &Tabs, cols: usize) -> String {
    // The widest title limit that fits; the bar widens as the limit grows.
    let (mut limit, mut top) = (12, 40);
    while limit < top {
        let mid = (limit + top + 1) / 2;
        if tabbar_parts(tabs, 0, mid, false).1 <= cols { limit = mid } else { top = mid - 1 }
    }
    let mut first = 0;
    let vis = tabs.visible_indices();
    if !vis.is_empty() && tabbar_parts(tabs, 0, limit, false).1 > cols {
        // Start as early as lets the bar reach its last tab; with too many
        // tabs after the current one, leave them a third of the bar.
        let pos = vis.iter().position(|&i| i == tabs.active).unwrap_or(0);
        let mut s = pos;
        while s > 0 && tabbar_parts(tabs, vis[s - 1], limit, false).1 <= cols { s -= 1; }
        if tabbar_parts(tabs, vis[s], limit, false).1 > cols {
            while s > 0 && tabbar_parts(tabs, vis[s - 1], limit, true).1 <= cols * 2 / 3 { s -= 1; }
        }
        first = vis[s];
    }
    tabbar_parts(tabs, first, limit, false).0
}

/// The bar from tab `first` on, each title cut to `limit` letters, and
/// how many characters wide it is. With `upto` it ends at the current tab.
fn tabbar_parts(tabs: &Tabs, first: usize, limit: usize, upto: bool) -> (String, usize) {
    let mut out = String::new();
    let mut wide = 0;
    let mut add = |out: &mut String, markup: String, plain: usize| { out.push_str(&markup); wide += plain; };
    let mut last_group: Option<u64> = None;
    let mut n = 0;
    if first > 0 { add(&mut out, "<span foreground=\"#7a7a7a\"> …</span>".into(), 2); }
    for (i, t) in tabs.tabs.iter().enumerate() {
        if i < first { if tabs.visible(i) { n += 1; } continue; }
        if upto && i > tabs.active { break; }
        let group = t.group.and_then(|g| tabs.group_by_id(g));
        // An open group shows only as its colour on the tabs; a folded one
        // needs a label, since its tabs are hidden.
        if t.group != last_group {
            if let Some(g) = group.filter(|g| g.collapsed) {
                let label = format!(" ▸{}({})", g.name, tabs.tabs_in(g.id).len());
                add(&mut out, format!(" <span foreground=\"{}\"><b>▸{}</b>({})</span>",
                    tabs::color_hex(&g.color), glib::markup_escape_text(&g.name), tabs.tabs_in(g.id).len()), label.chars().count());
            }
            last_group = t.group;
        }
        if !tabs.visible(i) { continue; }
        n += 1;
        if n > 1 && i > first { add(&mut out, "<span foreground=\"#5c5c5c\"> │</span>".into(), 2); }
        let raw = if t.title.is_empty() { t.uri.trim_start_matches("https://").trim_start_matches("http://").to_string() } else { t.title.clone() };
        let raw = raw.trim();
        let short: String = if raw.chars().count() > limit {
            format!("{}…", raw.chars().take(limit - 1).collect::<String>().trim_end())
        } else {
            raw.to_string()
        };
        let plain = format!("{}{}{}", if t.private { PRIVATE_MARK } else { "" }, sound_mark(t), short);
        let text = format!("{}{}{}", if t.private { PRIVATE_MARK } else { "" }, sound_mark(t), glib::markup_escape_text(&short));
        let width = 2 + n.to_string().len() + plain.chars().count();
        let color = group.map(|g| tabs::color_hex(&g.color)).unwrap_or_else(|| (if t.pending { "#7a7a7a" } else { "#c8c8c8" }).to_string());
        if i == tabs.active {
            // The current tab: a light pill, its text in the group's colour.
            let fg = group.map(|g| tabs::color_hex(&g.color)).unwrap_or_else(|| "#1e1e1e".to_string());
            add(&mut out, format!(" <span background=\"#e6e6e6\" foreground=\"{}\"><b> {} {} </b></span>", fg, n, text), width + 2);
        } else {
            add(&mut out, format!(" <span foreground=\"{}\">{} {}</span>", color, n, text), width);
        }
    }
    if !upto {
        for g in tabs.empty_groups() {
            add(&mut out, format!("  <span foreground=\"{}\" alpha=\"60%\">·{}</span>", tabs::color_hex(&g.color), glib::markup_escape_text(&g.name)), 3 + g.name.chars().count());
        }
    }
    (out, wide)
}

/// Stands before the title of a tab that plays sound, and of one whose
/// sound is switched off.
fn sound_mark(t: &tabs::Tab) -> &'static str {
    if t.muted { "♪✕ " } else if t.audio { "♪ " } else { "" }
}

/// Sound off or on for a tab: this one, or the n-th in the tab bar.
fn mute(shared: &Shared, arg: &str) {
    let found = {
        let a = shared.borrow();
        let idx = if arg.is_empty() { Some(a.tabs.active) }
            else { arg.parse::<usize>().ok().and_then(|n| a.tabs.visible_indices().get(n.wrapping_sub(1)).copied()) };
        idx.and_then(|i| a.tabs.tabs.get(i)).map(|t| (t.id, a.views.get(&t.id).cloned()))
    };
    let Some((id, view)) = found else { set_message(shared, "mute [tab number]"); return };
    let Some(view) = view else { set_message(shared, "That tab is not loaded yet"); return };
    let muted = !view.is_muted();
    view.set_is_muted(muted);
    {
        let mut a = shared.borrow_mut();
        if let Some(i) = a.tabs.index_of(id) { a.tabs.tabs[i].muted = muted; }
    }
    set_message(shared, if muted { "Sound off for the tab" } else { "Sound on for the tab" });
}

/// The article alone, and back to the page.
fn reader(shared: &Shared) {
    let Some(view) = current_view(&shared.borrow()) else { return };
    let s = shared.clone();
    run_js_then(&view, "window.__gaze ? window.__gaze.reader() : 'none'", move |v| {
        let r = v.map(|v| v.to_str().to_string()).unwrap_or_default();
        set_message(&s, match r.as_str() {
            "on" => "Reader view: the same key goes back to the page",
            "off" => "Back to the page",
            _ => "No article found on this page",
        });
    });
}

/// The print dialog for the page on screen.
fn print_page(shared: &Shared) {
    let (view, window, setup) = { let a = shared.borrow(); (current_view(&a), a.ui.window.clone(), page_setup(&a.cfg.paper)) };
    let Some(view) = view else { return };
    let op = webkit6::PrintOperation::new(&view);
    if let Some(setup) = setup { op.set_page_setup(&setup); }
    op.connect_failed(|_, err| {
        let text = err.to_string();
        with_app(|s| set_message(s, &format!("Print failed: {}", text)));
    });
    op.run_dialog(Some(&window));
}

/// GTK's name for the paper in the config; None leaves it to the system.
fn paper_name(paper: &str) -> Option<String> {
    let p = paper.trim().to_lowercase();
    match p.as_str() {
        "" => None,
        "a3" | "a4" | "a5" | "b5" => Some(format!("iso_{}", p)),
        "letter" | "legal" | "executive" => Some(format!("na_{}", p)),
        _ => Some(p),
    }
}

fn page_setup(paper: &str) -> Option<gtk::PageSetup> {
    let setup = gtk::PageSetup::new();
    setup.set_paper_size_and_default_margins(&gtk::PaperSize::new(Some(&paper_name(paper)?)));
    Some(setup)
}

/// A file name for a page: its title, without what a file name cannot
/// hold, or the site's name when the page has no title.
fn page_name(title: &str, uri: &str, ending: &str) -> String {
    let clean: String = title.chars()
        .map(|c| if c.is_control() || "/\\:*?\"<>|".contains(c) { ' ' } else { c })
        .collect();
    let mut name = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    name = name.trim_matches('.').trim().chars().take(80).collect::<String>().trim().to_string();
    if name.is_empty() {
        let host = uri.split("://").nth(1).unwrap_or("").split(['/', '?', '#']).next().unwrap_or("");
        name = if host.is_empty() { "page".to_string() } else { host.replace(':', "-") };
    }
    format!("{}.{}", name, ending)
}

/// `name` in `dir`, or `name-2`, `name-3` when that file is there already.
fn free_path(dir: &std::path::Path, name: &str) -> PathBuf {
    let (stem, ext) = name.rsplit_once('.').unwrap_or((name, ""));
    let mut path = dir.join(name);
    let mut n = 2;
    while path.exists() {
        path = dir.join(format!("{}-{}.{}", stem, n, ext));
        n += 1;
    }
    path
}

/// The file a page is saved to: the named one, with the first of
/// `endings` added when it has none of them, or the page's title in the
/// download folder. The folder is made when it is not there.
fn page_file(shared: &Shared, arg: &str, endings: &[&str]) -> Option<PathBuf> {
    let (dir, title, uri) = {
        let a = shared.borrow();
        let t = a.tabs.current();
        (config::expand(&a.cfg.downloads),
         t.map(|t| t.title.clone()).unwrap_or_default(), t.map(|t| t.uri.clone()).unwrap_or_default())
    };
    let path = if arg.is_empty() {
        free_path(&dir, &page_name(&title, &uri, endings[0]))
    } else {
        let p = config::expand(arg);
        if p.extension().is_some_and(|e| endings.iter().any(|x| e.eq_ignore_ascii_case(x))) { p }
        else { PathBuf::from(format!("{}.{}", p.display(), endings[0])) }
    };
    if let Some(parent) = path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            set_message(shared, &format!("{}: {}", parent.display(), e));
            return None;
        }
    }
    Some(path)
}

/// Save the page as one HTML file: to the named file, or under the
/// page's title in the download folder. The file has all that is in the
/// page now, the parts that are folded away too, and none of its scripts.
fn save_html(shared: &Shared, arg: &str) {
    let Some(view) = current_view(&shared.borrow()) else { return };
    let Some(path) = page_file(shared, arg, &["html", "htm"]) else { return };
    run_js_then(&view, "window.__gaze ? window.__gaze.html() : ''", move |v| {
        let html = v.map(|v| v.to_str().to_string()).unwrap_or_default();
        let text = if html.is_empty() { "This page cannot be saved as HTML".to_string() } else {
            match std::fs::write(&path, html) {
                Ok(()) => format!("Saved {}", path.display()),
                Err(e) => format!("{}: {}", path.display(), e),
            }
        };
        with_app(|s| set_message(s, &text));
    });
}

/// Save the page as a PDF: to the named file, or under the page's title
/// in the download folder.
fn save_pdf(shared: &Shared, arg: &str) {
    let (view, setup) = {
        let a = shared.borrow();
        (current_view(&a), page_setup(&a.cfg.paper))
    };
    let Some(view) = view else { return };
    let Some(path) = page_file(shared, arg, &["pdf"]) else { return };
    // GTK's own printer that writes a file. No dialog: the name is known.
    let settings = gtk::PrintSettings::new();
    settings.set_printer("Print to File");
    settings.set(gtk::PRINT_SETTINGS_OUTPUT_FILE_FORMAT.as_str(), Some("pdf"));
    settings.set(gtk::PRINT_SETTINGS_OUTPUT_URI.as_str(), Some(gio::File::for_path(&path).uri().as_str()));
    let op = webkit6::PrintOperation::new(&view);
    op.set_print_settings(&settings);
    if let Some(setup) = setup { op.set_page_setup(&setup); }
    let written = path.clone();
    op.connect_finished(move |_| {
        let text = if written.exists() { format!("Saved {}", written.display()) }
            else { format!("Could not write {}", written.display()) };
        with_app(|s| set_message(s, &text));
    });
    op.print();
    set_message(shared, &format!("Saving {}", path.display()));
}

/// A line on stderr when GAZE_DEBUG is set. The hidden tests read it.
fn debug(text: &str) {
    if std::env::var_os("GAZE_DEBUG").is_some() { eprintln!("gaze: {}", text); }
}

fn set_message(shared: &Shared, text: &str) {
    if !text.is_empty() { debug(&format!("says {}", text)); }
    shared.borrow_mut().message = text.to_string();
    refresh(shared);
}

fn set_mode(shared: &Shared, mode: Mode) {
    {
        let mut a = shared.borrow_mut();
        a.mode = mode;
        a.keys.clear();
        if mode == Mode::Normal { a.message.clear(); }
    }
    refresh(shared);
}

// ------------------------------------------------------------------ tabs

/// Does the address start like a video page, with a player set to take it?
fn video_page(a: &App, uri: &str) -> bool {
    !a.cfg.video_player.is_empty() && a.cfg.video_urls.iter().any(|p| uri.starts_with(p.as_str()))
}

/// A link to one comment under a video (`lc=` on YouTube). It is there
/// to be read, so it is shown and not played.
fn comment_link(uri: &str) -> bool {
    uri.split_once('?').is_some_and(|(_, query)| query.split('&').any(|part| part.starts_with("lc=")))
}

/// Is this a page the config sends to the video player?
fn is_video(shared: &Shared, uri: &str) -> bool {
    video_page(&shared.borrow(), uri) && !comment_link(uri)
}

/// Hand a video page to the player, detached, and say so.
fn play(shared: &Shared, uri: &str) {
    let player = shared.borrow().cfg.video_player.clone();
    shared.borrow_mut().last_video = uri.to_string();
    match std::process::Command::new(&player).arg(uri)
        .stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn() {
        Ok(child) => {
            // gaze never waits for the player, so let glib collect it.
            // Without this each video left a dead entry behind.
            glib::child_watch_add(glib::Pid(child.id() as i32), |_, _| {});
            set_message(shared, &format!("{}: {}", player, uri));
        }
        Err(e) => set_message(shared, &format!("{}: {}", player, e)),
    }
}

/// A mail link is no page. It goes to the mail program, and no tab opens.
fn is_mail(uri: &str) -> bool {
    uri.get(..7).is_some_and(|s| s.eq_ignore_ascii_case("mailto:"))
}

/// Hand a mail link to the mail program, detached, and show what the
/// program answers. The link is one argument, never a shell line.
fn mail(shared: &Shared, uri: &str) {
    let cmd = shared.borrow().cfg.mail.clone();
    let mut words = cmd.split_whitespace();
    let Some(program) = words.next() else { set_message(shared, "No mail program: name one as mail in config.yml"); return };
    let null = std::process::Stdio::null;
    match std::process::Command::new(program).args(words).arg(uri)
        .stdin(null()).stdout(std::process::Stdio::piped()).stderr(null()).spawn() {
        Ok(mut child) => {
            set_message(shared, &format!("Mail link handed to {cmd}"));
            // gaze never waits for the program. When it is done, its first
            // line, if it said anything, replaces the note above.
            let mut out = child.stdout.take();
            let s = shared.clone();
            glib::child_watch_add_local(glib::Pid(child.id() as i32), move |_, _| {
                use std::io::Read;
                let mut said = String::new();
                if let Some(mut o) = out.take() { let _ = o.read_to_string(&mut said); }
                if let Some(line) = said.lines().next().filter(|l| !l.trim().is_empty()) { set_message(&s, line); }
            });
        }
        Err(e) => set_message(shared, &format!("{program}: {e}")),
    }
}

/// Load a URL here or in a new tab, unless it is a video: that goes to
/// the player.
fn open_or_play(shared: &Shared, uri: &str, new_tab: bool) {
    if is_mail(uri) { mail(shared, uri); }
    else if is_video(shared, uri) { play(shared, uri); }
    else if new_tab { open_tab_as(shared, uri, false, current_private(shared)); }
    else { with_view(shared, |v| v.load_uri(uri)); }
}

fn open_tab(shared: &Shared, uri: &str, background: bool) -> u64 {
    open_tab_as(shared, uri, background, false)
}

/// Open a tab, private or not. A tab opened from a private tab is private
/// too: a link, a popup, and a URL typed while the private tab is current.
fn open_tab_as(shared: &Shared, uri: &str, background: bool, private: bool) -> u64 {
    if is_mail(uri) || is_video(shared, uri) {
        if is_mail(uri) { mail(shared, uri); } else { play(shared, uri); }
        return shared.borrow().tabs.current().map(|t| t.id).unwrap_or(0);
    }
    open_page(shared, uri, background, private)
}

/// Open a tab on the address as it is: a video page is shown, not played.
fn open_page(shared: &Shared, uri: &str, background: bool, private: bool) -> u64 {
    open_page_with(shared, uri, background, private, None)
}

/// Open a tab with the back and forward history a closed tab had.
fn open_page_with(shared: &Shared, uri: &str, background: bool, private: bool, history: Option<&WebViewSessionState>) -> u64 {
    let id = {
        let mut a = shared.borrow_mut();
        let id = a.tabs.open(uri, background);
        if private { a.tabs.set_private(id); }
        id
    };
    let view = make_view(shared, id, None);
    // The history comes back first, then the page it was on is loaded.
    let item = history.and_then(|h| {
        view.restore_session_state(h);
        view.back_forward_list().and_then(|l| l.current_item())
    });
    match item {
        Some(item) => view.go_to_back_forward_list_item(&item),
        None => view.load_uri(uri),
    }
    attach(shared, id, view);
    if background { refresh(shared); } else { show_active(shared); }
    if !private { save_session(shared); }
    id
}

fn current_private(shared: &Shared) -> bool {
    shared.borrow().tabs.current().is_some_and(|t| t.private)
}

/// The session the private tabs share: cookies, cache and site data live
/// in memory only. It is made for the first private tab and dropped when
/// the last one closes, so the next private tab starts as a stranger.
fn private_session(shared: &Shared) -> NetworkSession {
    if let Some(s) = shared.borrow().private_session.clone() { return s; }
    let session = NetworkSession::new_ephemeral();
    // The same cookie rule as the ordinary tabs, for the same sign-ins.
    if let Some(cm) = session.cookie_manager() { cm.set_accept_policy(CookieAcceptPolicy::Always); }
    let downloads = config::expand(&shared.borrow().cfg.downloads);
    session.connect_download_started(move |_, download| on_download(download, downloads.clone()));
    shared.borrow_mut().private_session = Some(session.clone());
    session
}

/// A tab for a window a page opens itself; WebKit loads it.
fn popup_tab(shared: &Shared, parent: &WebView) -> WebView {
    let opener = {
        let a = shared.borrow();
        a.views.iter().find(|(_, v)| *v == parent).map(|(id, _)| *id)
    };
    // The tab exists at once but stays behind its opener until WebKit
    // says the new page is ready to show. Switching to it inside the
    // create signal crashed WebKit's UI process (YouTube Studio's
    // preview link did it).
    let id = {
        let mut a = shared.borrow_mut();
        let id = a.tabs.open_from("about:blank", true, opener);
        if opener.is_some_and(|o| a.tabs.is_private(o)) { a.tabs.set_private(id); }
        id
    };
    let view = make_view(shared, id, Some(parent));
    attach(shared, id, view.clone());
    {
        let s = shared.clone();
        view.connect_ready_to_show(move |_| {
            {
                let mut a = s.borrow_mut();
                if let Some(i) = a.tabs.index_of(id) { a.tabs.active = i; }
            }
            show_active(&s);
            save_session(&s);
        });
    }
    view
}

/// Show the current tab, loading it first if it was only restored.
fn show_active(shared: &Shared) {
    let (view, pending, uri) = {
        let mut a = shared.borrow_mut();
        let Some(tab) = a.tabs.current_mut() else { return };
        let pending = std::mem::take(&mut tab.pending);
        if pending { tab.restore_to = tab.place; }
        let uri = tab.uri.clone();
        let id = tab.id;
        (a.views.get(&id).cloned(), pending, uri)
    };
    let Some(view) = view else { return };
    if pending { view.load_uri(&uri); }
    {
        let mut a = shared.borrow_mut();
        a.ui.stack.set_visible_child(&view);
        a.hover.clear();
        a.message.clear();
        if a.mode == Mode::Insert || a.mode == Mode::Hint { a.mode = Mode::Normal; }
    }
    view.grab_focus();
    refresh(shared);
}

fn goto_tab(shared: &Shared, idx: usize) {
    {
        let mut a = shared.borrow_mut();
        if idx >= a.tabs.len() { return; }
        a.tabs.active = idx;
    }
    show_active(shared);
    save_session(shared);
}

fn close_tab(shared: &Shared, idx: usize) {
    let (view, home) = {
        let mut a = shared.borrow_mut();
        let Some(tab) = a.tabs.close(idx) else { return };
        let group = tab.group.and_then(|g| a.tabs.group_by_id(g)).map(|g| g.name.clone());
        // A closed private tab is forgotten: u does not bring it back. With
        // the last one goes the private session, cookies and all.
        if tab.uri != "about:blank" && !tab.private {
            let history = a.views.get(&tab.id).and_then(|v| v.session_state());
            a.closed.push((tab.uri.clone(), group, history));
        }
        if a.closed.len() > 50 { a.closed.remove(0); }
        if tab.private && !a.tabs.tabs.iter().any(|t| t.private) { a.private_session = None; }
        a.fill_at.remove(&tab.id);
        a.users.remove(&tab.id);
        a.login_boxes.remove(&tab.id);
        a.typed.remove(&tab.id);
        (a.views.remove(&tab.id), a.cfg.home.clone())
    };
    if let Some(v) = view {
        shared.borrow().ui.stack.remove(&v);
        v.stop_loading();
    }
    if shared.borrow().tabs.is_empty() {
        open_tab(shared, &home, false);
        return;
    }
    show_active(shared);
    save_session(shared);
    end_spare_web_processes();
}

/// WebKitGTK 2.52 starts a spare web process after each page from a new
/// site and then neither uses nor ends it: 58 MB and a wake-up a second
/// each, 37 of them after a day of browsing. WebKit's own MiniBrowser does
/// the same, and none of its settings stop it. A process that has shown a
/// page is 150 MB or more, so gaze ends its own web processes that are
/// still under 80 MB after a minute; the minute spares a new page's
/// process, which starts small. Ending one makes WebKit start no other,
/// and pages and the back button carry on.
///
/// Runs when a page finishes loading and when a tab closes, never on a
/// timer: a walk of gaze's own children in /proc.
fn end_spare_web_processes() {
    const SPARE_KB: u64 = 80 * 1024;
    const MIN_AGE_S: f64 = 60.0;
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64;
    let Some(up) = std::fs::read_to_string("/proc/uptime").ok()
        .and_then(|s| s.split_whitespace().next()?.parse::<f64>().ok()) else { return };
    let mut ended = 0;
    for pid in web_processes() {
        let rss = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()
            .and_then(|s| s.lines().find_map(|l| l.strip_prefix("VmRSS:"))
                .and_then(|v| v.split_whitespace().next()?.parse::<u64>().ok()));
        // Field 22, the start in clock ticks after boot; counted after the
        // ")" that ends the name, since a name may hold spaces.
        let started = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()
            .and_then(|s| s.rsplit_once(')')?.1.split_whitespace().nth(19)?.parse::<f64>().ok());
        let (Some(rss), Some(started)) = (rss, started) else { continue };
        if rss < SPARE_KB && up - started / hz >= MIN_AGE_S {
            unsafe { libc::kill(pid, libc::SIGTERM); }
            ended += 1;
        }
    }
    if ended > 0 { eprintln!("gaze: ended {ended} spare web process(es)"); }
}

/// The window left the screen or came back. Pages keep running off screen:
/// on 5 Nov 2026 a chat tab woke its web process some 20 times a second,
/// about 70 mW. After `freeze` seconds off screen gaze stops its web
/// processes (SIGSTOP), unless a tab plays sound; back on screen they go on
/// at once. One timer per time the window leaves, nothing on a clock.
fn on_screen(shared: &Shared, shown: bool) {
    if shown {
        thaw(shared);
        return;
    }
    let secs = {
        let a = shared.borrow();
        if a.freeze_timer.is_some() || !a.frozen.is_empty() { return; }
        a.cfg.freeze
    };
    if secs == 0 { return; }
    debug("the window left the screen");
    let s = shared.clone();
    let id = glib::timeout_add_seconds_local_once(secs, move || {
        let mut a = s.borrow_mut();
        a.freeze_timer = None;
        if a.tabs.tabs.iter().any(|t| t.audio) { return; }
        a.frozen = web_processes();
        for &pid in &a.frozen { unsafe { libc::kill(pid, libc::SIGSTOP); } }
        debug(&format!("off screen: {} web processes stopped", a.frozen.len()));
    });
    shared.borrow_mut().freeze_timer = Some(id);
}

/// The stopped web processes go on, and a stop that waits is dropped.
fn thaw(shared: &Shared) {
    let mut a = shared.borrow_mut();
    if let Some(id) = a.freeze_timer.take() { id.remove(); }
    if a.frozen.is_empty() { return; }
    for pid in a.frozen.drain(..) { unsafe { libc::kill(pid, libc::SIGCONT); } }
    debug("on screen: web processes go on");
}

/// This gaze's web processes: its children, or found through the bwrap
/// sandboxes WebKit starts them in.
fn web_processes() -> Vec<i32> {
    fn children(pid: i32) -> Vec<i32> {
        let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else { return Vec::new() };
        tasks.flatten()
            .filter_map(|t| std::fs::read_to_string(t.path().join("children")).ok())
            .flat_map(|s| s.split_whitespace().filter_map(|p| p.parse().ok()).collect::<Vec<i32>>())
            .collect()
    }
    fn comm(pid: i32) -> String {
        std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default().trim().to_string()
    }
    let mut out = Vec::new();
    let mut look = vec![(std::process::id() as i32, 0)];
    while let Some((pid, depth)) = look.pop() {
        for c in children(pid) {
            match comm(c).as_str() {
                "WebKitWebProces" => out.push(c),
                "bwrap" if depth < 3 => look.push((c, depth + 1)),
                _ => {}
            }
        }
    }
    out
}

fn undo_close(shared: &Shared) {
    let Some((uri, group, history)) = shared.borrow_mut().closed.pop() else {
        set_message(shared, "Nothing to undo");
        return;
    };
    // The closed tab showed a page, so a video page comes back as a page.
    open_page_with(shared, &uri, false, false, history.as_ref());
    if let Some(name) = group {
        let idx = shared.borrow().tabs.active;
        shared.borrow_mut().tabs.set_group(idx, &name);
        refresh(shared);
        save_session(shared);
    }
}

fn save_session(shared: &Shared) {
    let mut a = shared.borrow_mut();
    if let Err(e) = a.tabs.save(&a.session_path) { eprintln!("gaze: could not save the session: {}", e); }
    // The phone's "Laptop tabs" list, written only where the shared
    // folder exists and only when it changed.
    if !sync_path().is_dir() { return; }
    let list = a.tabs.laptop_list();
    if list == a.laptop_list { return; }
    let path = sync_path().join("tabs/laptop");
    let tmp = sync_path().join("tabs/.laptop.tmp");
    let done = std::fs::create_dir_all(sync_path().join("tabs"))
        .and_then(|_| std::fs::write(&tmp, &list))
        .and_then(|_| std::fs::rename(&tmp, &path));
    match done {
        Ok(()) => a.laptop_list = list,
        Err(e) => eprintln!("gaze: could not write the laptop tab list: {}", e),
    }
}

/// Save a little later, so a page that changes its URI ten times while
/// loading costs one write.
fn schedule_save(shared: &Shared) {
    {
        let mut a = shared.borrow_mut();
        if a.save_pending { return; }
        a.save_pending = true;
    }
    let s = shared.clone();
    glib::timeout_add_local_once(std::time::Duration::from_secs(3), move || {
        s.borrow_mut().save_pending = false;
        save_session(&s);
    });
}

// ------------------------------------------------------------------ keys

fn on_key(shared: &Shared, key: gdk::Key, state: gdk::ModifierType) -> glib::Propagation {
    use glib::Propagation::{Proceed, Stop};
    let mode = shared.borrow().mode;
    if std::env::var_os("GAZE_DEBUG").is_some() {
        let focused = current_view(&shared.borrow()).map(|v| v.has_focus()).unwrap_or(false);
        eprintln!("gaze: key {:?} in {:?}, view focused: {}", key.name(), mode, focused);
    }
    if matches!(mode, Mode::Normal | Mode::Insert) {
        let boxed = {
            let a = shared.borrow();
            a.tabs.current().and_then(|t| a.login_boxes.get(&t.id).cloned())
        };
        // WebKit's own login box is up in this tab. The keys are for it,
        // Tab and Enter too; Escape closes it.
        if let Some(request) = boxed {
            if key != gdk::Key::Escape { return Proceed; }
            request.cancel();
            return Stop;
        }
    }
    let ctrl = state.contains(gdk::ModifierType::CONTROL_MASK);
    let ch = key.to_unicode();
    match mode {
        Mode::Command => {
            match key {
                gdk::Key::Escape => {
                    let ask = shared.borrow().ask.clone();
                    end_ask(shared);
                    if let Ask::Master(Then::Answer(id, request)) = ask { hand_back(shared, id, &request); }
                    Stop
                }
                gdk::Key::Tab | gdk::Key::Down => { complete_move(shared, 1); Stop }
                gdk::Key::ISO_Left_Tab | gdk::Key::Up => { complete_move(shared, -1); Stop }
                _ => Proceed,
            }
        }
        Mode::Insert => {
            if key == gdk::Key::Escape || (ctrl && ch == Some('[')) {
                with_view(shared, |v| run_js(v, "window.__gaze && window.__gaze.blur()"));
                set_mode(shared, Mode::Normal);
                return Stop;
            }
            // Tab walks the page's fields; left to GTK it would walk widgets.
            if key == gdk::Key::Tab { with_view(shared, |v| run_js(v, "window.__gaze && window.__gaze.focusNext(1)")); return Stop; }
            if key == gdk::Key::ISO_Left_Tab { with_view(shared, |v| run_js(v, "window.__gaze && window.__gaze.focusNext(-1)")); return Stop; }
            // Ctrl-g hands the field's text to the editor.
            if ctrl && ch == Some('g') { edit_text(shared); return Stop; }
            Proceed
        }
        Mode::Hint => {
            if key == gdk::Key::Escape {
                with_view(shared, |v| run_js(v, "window.__gaze && window.__gaze.stopHints()"));
                set_mode(shared, Mode::Normal);
                return Stop;
            }
            let c = if key == gdk::Key::BackSpace { Some('\u{8}') }
                else { ch.filter(|c| c.is_ascii_alphabetic()).map(|c| c.to_ascii_lowercase()) };
            if let Some(c) = c { hint_key(shared, c); }
            Stop
        }
        Mode::Prompt => {
            match ch {
                Some('y') | Some('Y') => prompt_answer(shared, true),
                Some('n') | Some('N') => prompt_answer(shared, false),
                _ if key == gdk::Key::Escape => prompt_answer(shared, false),
                _ => {}
            }
            Stop
        }
        Mode::Normal => {
            // Ctrl-c copies what the mouse selected in the status bar.
            if ctrl && ch == Some('c') {
                let a = shared.borrow();
                if let Some((s, e)) = a.ui.status.selection_bounds() {
                    let text: String = a.ui.status.text().chars().skip(s.min(e) as usize).take(s.abs_diff(e) as usize).collect();
                    clipboard().set_text(&text);
                    return Stop;
                }
            }
            normal_key(shared, key, state);
            Stop
        }
    }
}

fn normal_key(shared: &Shared, key: gdk::Key, state: gdk::ModifierType) {
    if key == gdk::Key::Escape {
        {
            let mut a = shared.borrow_mut();
            a.keys.clear();
            a.message.clear();
            a.prompt = None;
        }
        with_find(shared, |f| f.search_finish());
        refresh(shared);
        return;
    }
    let Some(name) = keys::key_name(key, state) else { return };
    let seq = {
        let mut a = shared.borrow_mut();
        a.keys.push_str(&name);
        a.keys.clone()
    };
    let (exact, more) = shared.borrow().keymap.lookup(&seq);
    match exact {
        Some(cmd) => {
            shared.borrow_mut().keys.clear();
            refresh(shared);
            run_command(shared, &cmd);
        }
        None if more => refresh(shared),
        None => {
            shared.borrow_mut().keys.clear();
            refresh(shared);
        }
    }
}

/// Run `f` on the current view with no borrow of the app held: a call
/// like load_uri fires notify signals at once, and their handlers borrow.
fn with_view(shared: &Shared, f: impl FnOnce(&WebView)) {
    let view = current_view(&shared.borrow());
    if let Some(v) = view { f(&v); }
}

fn with_find(shared: &Shared, f: impl FnOnce(&webkit6::FindController)) {
    let fc = current_view(&shared.borrow()).and_then(|v| v.find_controller());
    if let Some(fc) = fc { f(&fc); }
}

fn scroll_by(shared: &Shared, dx: i32, dy: f64) {
    with_view(shared, |v| run_js(v, &js::scroll(dx, dy, false)));
}

fn scroll_page(shared: &Shared, share: f64) {
    with_view(shared, |v| run_js(v, &js::scroll(0, share, true)));
}

fn goto_visible(shared: &Shared, n: usize) {
    let idx = shared.borrow().tabs.visible_indices().get(n).copied();
    if let Some(i) = idx { goto_tab(shared, i); }
}

fn zoom(shared: &Shared, delta: f64) {
    with_view(shared, |v| v.set_zoom_level((v.zoom_level() + delta).clamp(0.3, 5.0)));
    let z = current_view(&shared.borrow()).map(|v| v.zoom_level()).unwrap_or(1.0);
    set_message(shared, &format!("Zoom {:.0}%", z * 100.0));
}

fn clipboard() -> gdk::Clipboard {
    gdk::Display::default().expect("a display").clipboard()
}

fn paste_and_open(shared: &Shared, new_tab: bool) {
    let s = shared.clone();
    clipboard().read_text_async(None::<&gio::Cancellable>, move |res| {
        let Ok(Some(text)) = res else { set_message(&s, "Clipboard is empty"); return };
        let uri = s.borrow().cfg.to_uri(&text);
        open_or_play(&s, &uri, new_tab);
    });
}

fn quit(shared: &Shared) {
    save_session(shared);
    thaw(shared);
    // close() runs the close handler at once, and that handler saves the
    // session; a borrow still open here made it panic at quit.
    let window = shared.borrow().ui.window.clone();
    window.close();
}

fn fold_current(shared: &Shared, on: Option<bool>) {
    let (gid, collapsed) = {
        let a = shared.borrow();
        let Some(g) = a.tabs.current().and_then(|t| t.group).and_then(|g| a.tabs.group_by_id(g)) else {
            drop(a);
            set_message(shared, "This tab is in no group (:group <name> puts it in one)");
            return;
        };
        (g.id, g.collapsed)
    };
    shared.borrow_mut().tabs.collapse(gid, on.unwrap_or(!collapsed));
    refresh(shared);
    save_session(shared);
}

// ----------------------------------------------------------------- hints

fn start_hints(shared: &Shared, new_tab: bool) {
    let Some(view) = current_view(&shared.borrow()) else { return };
    set_mode(shared, Mode::Hint);
    set_message(shared, if new_tab { "type the letters (opens in a new tab)" } else { "type the letters" });
    let s = shared.clone();
    run_js_then(&view, &format!("window.__gaze ? window.__gaze.startHints({}) : 0", new_tab), move |v| {
        let n = v.map(|v| v.to_double()).unwrap_or(0.0);
        if n < 1.0 && s.borrow().mode == Mode::Hint {
            set_mode(&s, Mode::Normal);
            set_message(&s, "Nothing to click here");
        }
    });
}

fn hint_key(shared: &Shared, c: char) {
    let Some(view) = current_view(&shared.borrow()) else { return };
    let s = shared.clone();
    run_js_then(&view, &format!("window.__gaze ? window.__gaze.hintKey({}) : 'none'", js_str(&c.to_string())), move |v| {
        let r = v.map(|v| v.to_str().to_string()).unwrap_or_default();
        if (r == "done" || r == "none") && s.borrow().mode == Mode::Hint { set_mode(&s, Mode::Normal); }
    });
}

// --------------------------------------------------------- command line

fn begin_ask(shared: &Shared, ask: Ask, prefill: &str) {
    let entry = {
        let mut a = shared.borrow_mut();
        a.mode = Mode::Command;
        a.keys.clear();
        let hidden = matches!(ask, Ask::Master(_) | Ask::NewMaster | Ask::Again(_));
        let hint = match &ask {
            Ask::Command => ":",
            Ask::Find => "/",
            Ask::GroupName => "group name:",
            Ask::Master(Then::Answer(..)) => "master password, to answer this site's login:",
            Ask::Master(_) => if a.store.exists() { "master password:" } else { "new master password (blank for none):" },
            Ask::NewMaster => "new master password (blank for none):",
            Ask::Again(_) => "the same once more:",
        };
        a.ask = ask;
        let e = a.ui.entry.clone();
        e.set_visibility(!hidden);
        e.set_placeholder_text(Some(hint));
        e
    };
    entry.set_text(prefill);
    refresh(shared);
    entry.set_visible(true);
    entry.grab_focus();
    entry.set_position(-1);
}

fn end_ask(shared: &Shared) {
    let (entry, completion) = {
        let mut a = shared.borrow_mut();
        a.mode = Mode::Normal;
        a.offers.clear();
        a.selected = None;
        (a.ui.entry.clone(), a.ui.completion.clone())
    };
    completion.set_visible(false);
    entry.set_visible(false);
    entry.set_text("");
    entry.set_visibility(true);
    with_view(shared, |v| { v.grab_focus(); });
    refresh(shared);
}

fn entry_done(shared: &Shared) {
    let (text, ask) = {
        let a = shared.borrow();
        (a.ui.entry.text().to_string(), a.ask.clone())
    };
    end_ask(shared);
    match ask {
        Ask::Command => run_command(shared, &text),
        Ask::Find => find(shared, &text),
        Ask::GroupName => group_current(shared, &text),
        // Typed unseen, so typed twice: one slip would seal every login
        // under a password nobody knows.
        Ask::NewMaster => begin_ask(shared, Ask::Again(text), ""),
        Ask::Again(first) => {
            if first != text { set_message(shared, "The two were not the same; the master password is as it was"); return; }
            let r = shared.borrow_mut().store.change_master(&text);
            match r {
                Ok(()) => set_message(shared, "Master password changed"),
                Err(e) => set_message(shared, &format!("Passwords: {}", e)),
            }
        }
        Ask::Master(then) => {
            let result = shared.borrow_mut().store.unlock(&text);
            match result {
                Ok(n) => {
                    set_message(shared, &format!("Passwords unlocked ({} saved)", n));
                    after_unlock(shared, then);
                }
                Err(e) => {
                    set_message(shared, &format!("Passwords: {}", e));
                    if let Then::Answer(id, request) = then { hand_back(shared, id, &request); }
                }
            }
        }
    }
}

/// One row of the completion: what goes on the command line when it
/// is picked, and the two columns shown.
#[derive(Clone, Debug)]
struct Offer {
    line: String,
    left: String,
    right: String,
    mark: &'static str,
}

/// The verb and the query of an open prompt, or None for any other text.
fn open_query(text: &str) -> Option<(&str, &str)> {
    let (verb, rest) = text.split_once(' ')?;
    if matches!(verb, "open" | "o" | "tabopen" | "t" | "private") { Some((verb, rest)) } else { None }
}

/// What the command line can offer for `text`: pages for an open prompt,
/// command names before the first space, group and colour names after
/// the commands that take them.
fn offers_for(a: &App, text: &str) -> Vec<Offer> {
    if let Some((verb, query)) = open_query(text) {
        let marks: Vec<(String, String)> = a.marks.list().iter().map(|b| (b.url.clone(), b.title.clone())).collect();
        return a.hist.matches(query, &marks, 10).into_iter().map(|c| Offer {
            line: format!("{} {}", verb, c.url), left: c.title, right: c.url, mark: if c.bookmark { "★" } else { " " },
        }).collect();
    }
    match text.split_once(' ') {
        None => {
            if text.is_empty() { return Vec::new(); }
            let mut seen = Vec::new();
            COMMANDS.iter().filter_map(|(_, cmd, what)| {
                let name = cmd.split_whitespace().next()?;
                if !name.starts_with(text) || seen.contains(&name) { return None; }
                seen.push(name);
                Some(Offer { line: format!("{} ", name), left: cmd.to_string(), right: what.to_string(), mark: " " })
            }).take(12).collect()
        }
        Some((cmd, arg)) => match cmd {
            "group" | "group-collapse" | "group-expand" | "group-delete" => {
                a.tabs.groups.iter().filter(|g| g.name.to_lowercase().starts_with(&arg.to_lowercase())).map(|g| Offer {
                    line: format!("{} {}", cmd, g.name), left: g.name.clone(),
                    right: format!("{} tabs, {}", a.tabs.tabs_in(g.id).len(), g.color), mark: " ",
                }).collect()
            }
            "group-color" => tabs::COLORS.iter().filter(|(n, _)| n.starts_with(arg)).map(|(n, hex)| Offer {
                line: format!("{} {}", cmd, n), left: n.to_string(), right: hex.to_string(), mark: " ",
            }).collect(),
            _ => Vec::new(),
        },
    }
}

fn on_entry_changed(shared: &Shared) {
    if let Ok(mut a) = shared.try_borrow_mut() { a.marks.refresh(); }
    let offers = {
        let a = shared.borrow();
        if a.setting_text || a.mode != Mode::Command || !matches!(a.ask, Ask::Command) { return; }
        offers_for(&a, &a.ui.entry.text())
    };
    {
        let mut a = shared.borrow_mut();
        a.offers = offers;
        a.selected = None;
    }
    render_completion(shared);
}

fn render_completion(shared: &Shared) {
    let (label, markup) = {
        let a = shared.borrow();
        let lines: Vec<String> = a.offers.iter().enumerate().map(|(i, o)| {
            let left: String = o.left.chars().take(48).collect();
            let right: String = o.right.chars().take(90).collect();
            let text = glib::markup_escape_text(&format!("{} {:<48}  {}", o.mark, left, right));
            if a.selected == Some(i) {
                format!("<span background=\"#e6e6e6\" foreground=\"#1e1e1e\">{}</span>", text)
            } else {
                text.to_string()
            }
        }).collect();
        (a.ui.completion.clone(), lines.join("\n"))
    };
    if markup.is_empty() {
        label.set_visible(false);
    } else {
        label.set_markup(&markup);
        label.set_visible(true);
    }
}

/// The line a picked offer puts on the command line. A lone command keeps
/// its space, and its arguments are offered next. Among several the space
/// stays out: with it the list would give way to arguments, and Tab could
/// not walk on to the next command.
fn picked(line: &str, among: usize) -> String {
    if among > 1 { line.trim_end().to_string() } else { line.to_string() }
}

/// Tab and Shift-Tab walk the offers and put one on the command line.
fn complete_move(shared: &Shared, dir: i32) {
    let (entry, text) = {
        let mut a = shared.borrow_mut();
        let n = a.offers.len();
        if n == 0 { return; }
        let next = match a.selected {
            Some(i) => ((i as i32 + dir).rem_euclid(n as i32)) as usize,
            None if dir > 0 => 0,
            None => n - 1,
        };
        a.selected = Some(next);
        a.setting_text = true;
        (a.ui.entry.clone(), picked(&a.offers[next].line, n))
    };
    entry.set_text(&text);
    entry.set_position(-1);
    shared.borrow_mut().setting_text = false;
    if text.ends_with(' ') { on_entry_changed(shared); } else { render_completion(shared); }
}

const NO_MATCH: &str = "No match for ";

fn no_match(text: &str) -> String {
    format!("{NO_MATCH}\"{text}\"")
}

fn find(shared: &Shared, text: &str) {
    let text = if text.is_empty() { shared.borrow().find.clone() } else { text.to_string() };
    if text.is_empty() { return; }
    shared.borrow_mut().find = text.clone();
    with_find(shared, |f| f.search(&text, (FindOptions::CASE_INSENSITIVE | FindOptions::WRAP_AROUND).bits(), u32::MAX));
}

fn run_command(shared: &Shared, line: &str) {
    let line = line.trim_start();
    if line.trim().is_empty() { return; }
    let (cmd, rest) = line.split_once(' ').unwrap_or((line, ""));
    let (cmd, arg) = (cmd.trim(), rest.trim());
    let (step, uri, title) = {
        let a = shared.borrow();
        let t = a.tabs.current();
        (a.cfg.scroll_step as f64,
         t.map(|t| t.uri.clone()).unwrap_or_default(), t.map(|t| t.title.clone()).unwrap_or_default())
    };
    match cmd {
        "cmd" => begin_ask(shared, Ask::Command, &rest.trim_start().replace("{url}", &uri).replace("{title}", &title)),
        "open" | "o" => {
            if arg.is_empty() { begin_ask(shared, Ask::Command, "open "); }
            else { let u = shared.borrow().cfg.to_uri(arg); open_or_play(shared, &u, false); }
        }
        "tabopen" | "t" => {
            if arg.is_empty() { begin_ask(shared, Ask::Command, "tabopen "); }
            else { let u = shared.borrow().cfg.to_uri(arg); open_or_play(shared, &u, true); }
        }
        "private" => {
            if arg.is_empty() { begin_ask(shared, Ask::Command, "private "); }
            else { let u = shared.borrow().cfg.to_uri(arg); open_tab_as(shared, &u, false, true); }
        }
        "play" => {
            let target = if arg.is_empty() { uri.clone() } else { shared.borrow().cfg.to_uri(arg) };
            if target.is_empty() || shared.borrow().cfg.video_player.is_empty() { set_message(shared, "No video player set (video_player in the config)"); }
            else { play(shared, &target); }
        }
        "video-page" => {
            let target = if arg.is_empty() { shared.borrow().last_video.clone() } else { shared.borrow().cfg.to_uri(arg) };
            if target.is_empty() { set_message(shared, "No video sent to the player yet"); }
            else { open_page(shared, &target, false, current_private(shared)); }
        }
        "home" => { let h = shared.borrow().cfg.home.clone(); with_view(shared, |v| v.load_uri(&h)); }
        "back" => with_view(shared, |v| v.go_back()),
        "forward" => with_view(shared, |v| v.go_forward()),
        "reload" => with_view(shared, |v| v.reload()),
        "reload-force" => with_view(shared, |v| v.reload_bypass_cache()),
        "stop" => with_view(shared, |v| v.stop_loading()),
        "scroll-down" => scroll_by(shared, 0, step),
        "scroll-up" => scroll_by(shared, 0, -step),
        "scroll-left" => scroll_by(shared, -(step as i32), 0.0),
        "scroll-right" => scroll_by(shared, step as i32, 0.0),
        "scroll-page" => match arg.parse::<f64>() {
            Ok(share) => scroll_page(shared, share),
            Err(_) => set_message(shared, "scroll-page <share of the window>, 0.5 is half a page down"),
        },
        "scroll-top" => with_view(shared, |v| run_js(v, &js::scroll_to(false))),
        "scroll-bottom" => with_view(shared, |v| run_js(v, &js::scroll_to(true))),
        "find" => { if arg.is_empty() { begin_ask(shared, Ask::Find, ""); } else { find(shared, arg); } }
        "find-next" => with_find(shared, |f| f.search_next()),
        "find-prev" => with_find(shared, |f| f.search_previous()),
        "hint" => start_hints(shared, false),
        "hint-tab" => start_hints(shared, true),
        "insert" => { set_mode(shared, Mode::Insert); with_view(shared, |v| { v.grab_focus(); }); }
        "focus-input" => with_view(shared, |v| run_js(v, "window.__gaze && window.__gaze.focusFirstInput()")),
        "edit-text" => edit_text(shared),
        "yank" => {
            let text = if arg == "title" { title } else { uri };
            clipboard().set_text(&text);
            set_message(shared, &format!("Yanked {}", text));
        }
        "paste" => paste_and_open(shared, false),
        "paste-tab" => paste_and_open(shared, true),
        "fullscreen" => { let a = shared.borrow(); let on = a.ui.tabbar.is_visible(); a.ui.tabbar.set_visible(!on); a.ui.bottom.set_visible(!on); }
        "dark" => toggle_dark(shared),
        "reader" => reader(shared),
        "print" => print_page(shared),
        "pdf" => save_pdf(shared, arg),
        "save" => save_html(shared, arg),
        "mute" => mute(shared, arg),
        "mic" => toggle_mic(shared),
        "dark-default" => {
            let on = { let mut a = shared.borrow_mut(); a.cfg.dark = !a.cfg.dark; a.cfg.dark };
            fit_bases(&shared.borrow());
            prefer_dark(on);
            config::save_dark(on);
            set_message(shared, &format!("Dark pages {} by default; the sites you set keep theirs", if on { "on" } else { "off" }));
        }
        "zoom-in" => zoom(shared, 0.1),
        "zoom-out" => zoom(shared, -0.1),
        "zoom-reset" => { let z = shared.borrow().cfg.zoom; with_view(shared, |v| v.set_zoom_level(z)); set_message(shared, "Zoom reset"); }
        "zoom" => match arg.trim_end_matches('%').parse::<f64>() {
            Ok(p) if p > 0.0 => { with_view(shared, |v| v.set_zoom_level(p / 100.0)); set_message(shared, &format!("Zoom {:.0}%", p)); }
            _ => set_message(shared, "zoom <percent>"),
        },
        "tab-next" => { let i = shared.borrow().tabs.neighbour(1); goto_tab(shared, i); }
        "tab-prev" => { let i = shared.borrow().tabs.neighbour(-1); goto_tab(shared, i); }
        "tab-first" => goto_visible(shared, 0),
        "tab-last" => { let n = shared.borrow().tabs.visible_indices().len(); goto_visible(shared, n.saturating_sub(1)); }
        "tab" => match arg.parse::<usize>() {
            Ok(n) if n >= 1 => goto_visible(shared, n - 1),
            _ => set_message(shared, "tab <number>"),
        },
        "tab-move" => {
            let (idx, len) = { let a = shared.borrow(); (a.tabs.active, a.tabs.len()) };
            let delta = match arg {
                a if a.starts_with('+') || a.starts_with('-') => a.parse::<i32>().ok(),
                a => a.parse::<usize>().ok().filter(|&n| n >= 1 && n <= len).map(|n| n as i32 - 1 - idx as i32),
            };
            match delta {
                Some(d) => { shared.borrow_mut().tabs.move_tab(idx, d); refresh(shared); save_session(shared); }
                None => set_message(shared, "tab-move +1 | -1 | <number>"),
            }
        }
        "close" | "q" => { let i = shared.borrow().tabs.active; close_tab(shared, i); }
        "undo" => undo_close(shared),
        "group" => { if arg.is_empty() { begin_ask(shared, Ask::GroupName, ""); } else { group_current(shared, arg); } }
        "ungroup" => {
            let i = shared.borrow().tabs.active;
            shared.borrow_mut().tabs.ungroup(i);
            refresh(shared);
            save_session(shared);
        }
        "group-fold" => fold_current(shared, Some(true)),
        "group-unfold" => fold_current(shared, Some(false)),
        "group-toggle" => fold_current(shared, None),
        "groups-fold" => { shared.borrow_mut().tabs.collapse_all(true); refresh(shared); save_session(shared); }
        "groups-unfold" => { shared.borrow_mut().tabs.collapse_all(false); refresh(shared); save_session(shared); }
        "group-rename" | "group-color" | "group-close" | "group-collapse" | "group-expand" => group_command(shared, cmd, arg),
        "group-delete" => {
            let name = if arg.is_empty() {
                let a = shared.borrow();
                a.tabs.current().and_then(|t| t.group).and_then(|g| a.tabs.group_by_id(g)).map(|g| g.name.clone()).unwrap_or_default()
            } else { arg.to_string() };
            if name.is_empty() { set_message(shared, "group-delete <name>"); return; }
            let r = shared.borrow_mut().tabs.delete_group(&name);
            match r {
                Ok(()) => { set_message(shared, &format!("Group {} deleted", name)); refresh(shared); save_session(shared); }
                Err(e) => set_message(shared, &e),
            }
        }
        "groups" => {
            let text = {
                let a = shared.borrow();
                a.tabs.groups.iter().map(|g| format!("{} ({}, {}{})", g.name, a.tabs.tabs_in(g.id).len(), g.color, if g.collapsed { ", folded" } else { "" }))
                    .collect::<Vec<_>>().join("  ·  ")
            };
            set_message(shared, if text.is_empty() { "No groups" } else { &text });
        }
        "bookmark-add" => {
            if uri.is_empty() || uri.starts_with("about:") || uri.starts_with("gaze:") { set_message(shared, "Nothing to bookmark here"); return; }
            let name = if arg.is_empty() { title } else { arg.to_string() };
            let r = shared.borrow_mut().marks.add(&uri, &name);
            match r {
                Ok(true) => set_message(shared, &format!("Bookmarked {}", name)),
                Ok(false) => set_message(shared, "Already bookmarked; title updated"),
                Err(e) => set_message(shared, &format!("Bookmarks: {}", e)),
            }
        }
        "bookmark-del" => {
            let target = if arg.is_empty() { uri } else { arg.to_string() };
            let r = shared.borrow_mut().marks.remove(&target);
            match r {
                Ok(true) => set_message(shared, "Bookmark removed"),
                Ok(false) => set_message(shared, "Not a bookmark"),
                Err(e) => set_message(shared, &format!("Bookmarks: {}", e)),
            }
        }
        "bookmarks" => { open_tab(shared, "gaze://bookmarks", false); }
        "phone-tabs" => { open_tab(shared, "gaze://phone", false); }
        "send" => {
            if !uri.starts_with("http") { set_message(shared, "Nothing to send from here"); return; }
            match send_to_phone(&uri, &title) {
                Ok(()) => set_message(shared, "Sent to the phone"),
                Err(e) => set_message(shared, &format!("Could not send it: {}", e)),
            }
        }
        "bookmark-import" => {
            if arg.is_empty() { set_message(shared, "bookmark-import <bookmarks.html> (Firefox: Manage Bookmarks → Import and Backup → Export)"); return; }
            let path = config::expand(arg);
            let r = std::fs::read_to_string(&path).map_err(|e| e.to_string())
                .and_then(|html| shared.borrow_mut().marks.import_html(&html));
            match r {
                Ok(n) => set_message(shared, &format!("Imported {} bookmarks", n)),
                Err(e) => set_message(shared, &format!("Import failed: {}", e)),
            }
        }
        "fill" => fill_next(shared, false),
        "passwords" => when_unlocked(shared, Then::List),
        "password-import" => {
            if arg.is_empty() { set_message(shared, "password-import <file.csv> (Firefox: about:logins → Export)"); }
            else { when_unlocked(shared, Then::Import(config::expand(arg).to_string_lossy().to_string())); }
        }
        "password-remove" => {
            if arg.is_empty() { set_message(shared, "password-remove <username> (for this site)"); }
            else { when_unlocked(shared, Then::Remove(arg.to_string())); }
        }
        "password-lock" => { shared.borrow_mut().store.lock(); set_message(shared, "Passwords locked"); }
        "password-master" => {
            if shared.borrow().store.unlocked() { begin_ask(shared, Ask::NewMaster, ""); }
            else { set_message(shared, "Unlock the passwords first (gp), then :password-master"); }
        }
        "adblock-update" => adblock_download(shared),
        "bind" => {
            let Some((k, c)) = arg.split_once(' ') else { set_message(shared, "bind <keys> <command>"); return };
            let r = shared.borrow_mut().keymap.bind(k.trim(), c.trim());
            match r {
                Ok(()) => set_message(shared, &format!("{} runs {}", k.trim(), c.trim())),
                Err(e) => set_message(shared, &e),
            }
        }
        "unbind" => {
            if arg.is_empty() { set_message(shared, "unbind <keys>"); return; }
            let r = shared.borrow_mut().keymap.unbind(arg);
            match r {
                Ok(true) => set_message(shared, &format!("{} unbound", arg)),
                Ok(false) => set_message(shared, &format!("{} was not bound", arg)),
                Err(e) => set_message(shared, &e),
            }
        }
        "help" => { open_tab(shared, "gaze://help", false); }
        "claude" => claude(shared),
        "hand" => hand(shared),
        "inspect" | "devtools" => with_view(shared, |v| { if let Some(i) = v.inspector() { i.show(); } }),
        "session-save" => { save_session(shared); set_message(shared, "Session saved"); }
        "quit" | "qa" | "wq" => quit(shared),
        _ => set_message(shared, &format!("Unknown command: {}", cmd)),
    }
}

fn group_current(shared: &Shared, name: &str) {
    if name.trim().is_empty() { return; }
    let idx = shared.borrow().tabs.active;
    let ok = shared.borrow_mut().tabs.set_group(idx, name).is_some();
    if ok { set_message(shared, &format!("In group {}", name.trim())); }
    refresh(shared);
    save_session(shared);
}

fn group_command(shared: &Shared, cmd: &str, arg: &str) {
    let gid = {
        let a = shared.borrow();
        let by_arg = if cmd == "group-collapse" || cmd == "group-expand" { a.tabs.group_by_name(arg).map(|g| g.id) } else { None };
        by_arg.or_else(|| a.tabs.current().and_then(|t| t.group))
    };
    let Some(gid) = gid else { set_message(shared, "This tab is in no group"); return };
    match cmd {
        "group-rename" => {
            if arg.is_empty() { set_message(shared, "group-rename <name>"); return; }
            shared.borrow_mut().tabs.rename_group(gid, arg);
        }
        "group-color" => {
            if !shared.borrow_mut().tabs.recolor_group(gid, arg) {
                let names = tabs::COLORS.iter().map(|(n, _)| *n).collect::<Vec<_>>().join(" ");
                set_message(shared, &format!("group-color: {} or #rrggbb", names));
                return;
            }
        }
        "group-collapse" => shared.borrow_mut().tabs.collapse(gid, true),
        "group-expand" => shared.borrow_mut().tabs.collapse(gid, false),
        "group-close" => {
            let mut idxs = shared.borrow().tabs.tabs_in(gid);
            idxs.reverse();
            for i in idxs { close_tab(shared, i); }
            return;
        }
        _ => {}
    }
    refresh(shared);
    save_session(shared);
}

// ------------------------------------------------------------- passwords

fn when_unlocked(shared: &Shared, then: Then) {
    if shared.borrow().store.unlocked() { after_unlock(shared, then); } else { begin_ask(shared, Ask::Master(then), ""); }
}

fn after_unlock(shared: &Shared, then: Then) {
    match then {
        Then::Fill => fill_next(shared, true),
        Then::Save(login) => {
            let site = passwords::site_key(&login.origin);
            let user = login.username.clone();
            let r = shared.borrow_mut().store.remember(login);
            match r {
                Ok(Change::New) => set_message(shared, &format!("Saved {} for {}", user, site)),
                Ok(Change::Updated) => set_message(shared, &format!("Updated the password of {} for {}", user, site)),
                Ok(Change::Same) => set_message(shared, "Already saved"),
                Err(e) => set_message(shared, &format!("Passwords: {}", e)),
            }
        }
        Then::Answer(id, request) => {
            let host = request.host().map(|h| h.to_string()).unwrap_or_default();
            let login = login_for_host(&shared.borrow(), &host);
            match login {
                Some(l) => request.authenticate(Some(&Credential::new(&l.username, &l.password, CredentialPersistence::ForSession))),
                None => hand_back(shared, id, &request),
            }
        }
        Then::Import(path) => {
            let text = match std::fs::read_to_string(&path) {
                Ok(t) => t,
                Err(e) => { set_message(shared, &format!("{}: {}", path, e)); return; }
            };
            let r = shared.borrow_mut().store.import_csv(&text);
            match r {
                Ok((added, updated)) => {
                    // The CSV holds every password in plain text; it has done its job.
                    let gone = std::fs::remove_file(&path).is_ok();
                    set_message(shared, &format!("Imported {} logins, updated {}{}", added, updated,
                        if gone { "; the CSV is deleted" } else { "" }));
                }
                Err(e) => set_message(shared, &format!("Import failed: {}", e)),
            }
        }
        Then::List => { open_tab(shared, "gaze://passwords", false); }
        Then::Remove(user) => {
            let uri = shared.borrow().tabs.current().map(|t| t.uri.clone()).unwrap_or_default();
            let r = shared.borrow_mut().store.remove(&uri, &user);
            match r {
                Ok(true) => set_message(shared, &format!("Removed {}", user)),
                Ok(false) => set_message(shared, &format!("No login {} for this site", user)),
                Err(e) => set_message(shared, &format!("Passwords: {}", e)),
            }
        }
    }
}

/// When a page has finished loading: fill its login form if the store is
/// open and knows the site, or say how to open the store if it is not.
fn maybe_fill(shared: &Shared, id: u64) {
    shared.borrow_mut().store.refresh();
    let (is_current, unlocked, exists) = {
        let a = shared.borrow();
        (a.tabs.current().map(|t| t.id) == Some(id), a.store.unlocked(), a.store.exists())
    };
    if !is_current { return; }
    if unlocked {
        let has = {
            let a = shared.borrow();
            a.tabs.current().map(|t| !a.store.for_site(&t.uri).is_empty()).unwrap_or(false)
        };
        if has { fill_next(shared, true); }
        return;
    }
    if !exists { return; }
    let Some(view) = current_view(&shared.borrow()) else { return };
    let s = shared.clone();
    run_js_then(&view, "window.__gaze ? window.__gaze.hasPasswordField() : false", move |v| {
        if v.map(|v| v.to_boolean()).unwrap_or(false) && s.borrow().mode == Mode::Normal {
            set_message(&s, "Login form: gp unlocks your passwords and fills it");
        }
    });
}

/// Fill the current page with a saved login: the most recent first, then
/// the next one each time `gp` is pressed.
fn fill_next(shared: &Shared, first: bool) {
    shared.borrow_mut().store.refresh();
    if !shared.borrow().store.unlocked() {
        begin_ask(shared, Ask::Master(Then::Fill), "");
        return;
    }
    let (view, id, uri) = {
        let a = shared.borrow();
        let Some(t) = a.tabs.current() else { return };
        (a.views.get(&t.id).cloned(), t.id, t.uri.clone())
    };
    let Some(view) = view else { return };
    let logins: Vec<Login> = shared.borrow().store.for_site(&uri).into_iter().cloned().collect();
    if logins.is_empty() {
        set_message(shared, &format!("No saved login for {}", passwords::site_key(&uri)));
        return;
    }
    let last = shared.borrow().fill_at.get(&id).copied();
    if let (false, Some(last)) = (first, last) {
        fill_with(shared, &view, id, logins, last + 1);
        return;
    }
    // The first fill takes the account the page names, or the one given
    // on the step before, so each of several accounts gets its own password.
    let s = shared.clone();
    let v = view.clone();
    run_js_then(&view, "window.__gaze ? window.__gaze.pageUser() : ''", move |r| {
        let mut user = r.map(|r| r.to_str().to_string()).unwrap_or_default();
        if user.is_empty() {
            let site = passwords::site_key(&uri);
            user = s.borrow().users.get(&id).filter(|(at, _)| *at == site).map(|(_, u)| u.clone()).unwrap_or_default();
        }
        let idx = logins.iter().position(|l| !user.is_empty() && l.username.eq_ignore_ascii_case(&user)).unwrap_or(0);
        fill_with(&s, &v, id, logins, idx);
    });
}

/// Fill login `idx` (counted round) of the site's `logins` into the page.
fn fill_with(shared: &Shared, view: &WebView, id: u64, logins: Vec<Login>, idx: usize) {
    let idx = idx % logins.len();
    shared.borrow_mut().fill_at.insert(id, idx);
    let login = logins[idx].clone();
    let s = shared.clone();
    let code = format!("window.__gaze ? window.__gaze.fill({}, {}) : 'none'", js_str(&login.username), js_str(&login.password));
    run_js_then(view, &code, move |v| {
        let r = v.map(|v| v.to_str().to_string()).unwrap_or_default();
        let more = if logins.len() > 1 { format!(" ({} of {}, gp for the next)", idx + 1, logins.len()) } else { String::new() };
        match r.as_str() {
            "both" => {
                s.borrow_mut().store.touch(&login.origin, &login.username);
                set_message(&s, &format!("Filled {}{}", login.username, more));
            }
            "user" => set_message(&s, &format!("Filled the username {}{}", login.username, more)),
            _ => set_message(&s, &format!("No login form here; {} is saved for this site", login.username)),
        }
    });
}

fn prompt_answer(shared: &Shared, yes: bool) {
    let prompt = shared.borrow_mut().prompt.take();
    set_mode(shared, Mode::Normal);
    let Some(prompt) = prompt else { return };
    match prompt {
        Prompt::SaveLogin(login) => {
            if yes { when_unlocked(shared, Then::Save(login)); }
        }
    }
}

/// A message from the page script of tab `id`.
fn on_message(shared: &Shared, id: u64, text: &str) {
    if std::env::var_os("GAZE_DEBUG").is_some() { eprintln!("gaze: message from tab {}: {}", id, text.chars().take(80).collect::<String>()); }
    let Ok(v) = serde_json::from_str::<serde_json::Value>(text) else { return };
    let kind = v.get("t").and_then(|t| t.as_str()).unwrap_or("");
    let is_current = shared.borrow().tabs.current().map(|t| t.id) == Some(id);
    match kind {
        "focus" => {
            if !is_current { return; }
            let editable = v.get("editable").and_then(|e| e.as_bool()).unwrap_or(false);
            let mode = shared.borrow().mode;
            if editable && mode == Mode::Normal { set_mode(shared, Mode::Insert); }
            else if !editable && mode == Mode::Insert { set_mode(shared, Mode::Normal); }
        }
        "scroll" => {
            let p = v.get("p").and_then(|p| p.as_u64()).filter(|p| *p <= 100).map(|p| p as u8);
            let y = v.get("y").and_then(|y| y.as_u64()).filter(|y| *y > 0).map(|y| y.min(u32::MAX as u64) as u32);
            let mut a = shared.borrow_mut();
            let Some(i) = a.tabs.index_of(id) else { return };
            // Kept for the next save; a scroll writes nothing by itself.
            a.tabs.tabs[i].place = y;
            if a.tabs.tabs[i].scrolled == p { return; }
            a.tabs.tabs[i].scrolled = p;
            // Only the right end of the bar changes.
            if is_current { a.ui.right.set_text(&right_label(&a)); }
        }
        "open" => {
            let uri = v.get("uri").and_then(|u| u.as_str()).unwrap_or("").to_string();
            let background = v.get("background").and_then(|b| b.as_bool()).unwrap_or(true);
            let private = shared.borrow().tabs.is_private(id);
            if !uri.is_empty() { open_tab_as(shared, &uri, background, private); }
        }
        "user" => {
            if shared.borrow().tabs.is_private(id) { return; }
            let field = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
            shared.borrow_mut().users.insert(id, (passwords::site_key(&field("origin")), field("username")));
        }
        "login" => {
            // Nothing from a private tab is offered for saving.
            if shared.borrow().tabs.is_private(id) { return; }
            let mut login = Login {
                origin: v.get("origin").and_then(|s| s.as_str()).unwrap_or("").to_string(),
                username: v.get("username").and_then(|s| s.as_str()).unwrap_or("").to_string(),
                password: v.get("password").and_then(|s| s.as_str()).unwrap_or("").to_string(),
                ..Login::default()
            };
            // A password page with no account on it: the account given
            // on the step before, as Google asks for them one at a time.
            if login.username.is_empty() {
                let site = passwords::site_key(&login.origin);
                if let Some((_, u)) = shared.borrow().users.get(&id).filter(|(at, _)| *at == site) { login.username = u.clone(); }
            }
            offer_save(shared, login);
        }
        "bookmark-name" => {
            if v.get("key").and_then(|k| k.as_str()) != Some(page_key()) { return; }
            let field = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
            let r = shared.borrow_mut().marks.rename(&field("url"), &field("title"));
            match r {
                Ok(true) => set_message(shared, "Bookmark renamed"),
                Ok(false) => set_message(shared, "Not a bookmark"),
                Err(e) => set_message(shared, &format!("Bookmarks: {}", e)),
            }
            let view = shared.borrow().views.get(&id).cloned();
            if let Some(view) = view { view.reload(); }
        }
        "bookmarks-del" => {
            if v.get("key").and_then(|k| k.as_str()) != Some(page_key()) { return; }
            let urls: Vec<String> = v.get("urls").and_then(|u| u.as_array()).map(|a| {
                a.iter().filter_map(|u| u.as_str().map(String::from)).collect()
            }).unwrap_or_default();
            let r = shared.borrow_mut().marks.remove_all(&urls);
            match r {
                Ok(n) => set_message(shared, &format!("{} bookmark{} removed", n, if n == 1 { "" } else { "s" })),
                Err(e) => set_message(shared, &format!("Bookmarks: {}", e)),
            }
            let view = shared.borrow().views.get(&id).cloned();
            if let Some(view) = view { view.reload(); }
        }
        _ => {}
    }
}

/// Ask whether to keep a login a site just took, unless the open store
/// has it already or the command line is busy.
fn offer_save(shared: &Shared, login: Login) {
    if login.password.is_empty() || login.origin.is_empty() || login.origin == "null" { return; }
    let known = {
        let a = shared.borrow();
        a.store.unlocked() && a.store.for_site(&login.origin).iter()
            .any(|l| l.username == login.username && l.password == login.password)
    };
    if known { return; }
    let busy = matches!(shared.borrow().mode, Mode::Command | Mode::Prompt);
    if busy { return; }
    if std::env::var_os("GAZE_DEBUG").is_some() { eprintln!("gaze: offer to save {} for {}", login.username, passwords::site_key(&login.origin)); }
    let text = format!("Save the password of {} for {}? (y/n)",
        if login.username.is_empty() { "(no username)" } else { &login.username }, passwords::site_key(&login.origin));
    {
        let mut a = shared.borrow_mut();
        a.prompt = Some(Prompt::SaveLogin(login));
        a.mode = Mode::Prompt;
        a.keys.clear();
        a.message = text;
    }
    refresh(shared);
}

// ------------------------------------------------------------- ad block

thread_local! {
    static SOUP: soup::Session = soup::Session::new();
}

fn adblock_dir() -> PathBuf { config::gaze_dir().join("adblock") }

fn adblock_store() -> UserContentFilterStore {
    let dir = adblock_dir().join("store");
    let _ = std::fs::create_dir_all(&dir);
    UserContentFilterStore::new(&dir.to_string_lossy())
}

/// At start: use the compiled filter when there is one, else build it
/// from the hosts list, fetching the list first when it is missing.
fn adblock_start(shared: &Shared) {
    if !shared.borrow().cfg.adblock { return; }
    let s = shared.clone();
    adblock_store().load(adblock::FILTER, None::<&gio::Cancellable>, move |r| match r {
        Ok(filter) => apply_filter(&s, filter, None),
        Err(_) => {
            if adblock_dir().join("hosts").exists() { adblock_compile(&s); } else { adblock_download(&s); }
        }
    });
}

fn adblock_download(shared: &Shared) {
    let msg = match soup::Message::new("GET", adblock::SOURCE) {
        Ok(m) => m,
        Err(e) => { set_message(shared, &format!("Ad blocker: {}", e)); return; }
    };
    set_message(shared, "Ad blocker: fetching the hosts list…");
    let s = shared.clone();
    SOUP.with(|session| {
        session.send_and_read_async(&msg, glib::Priority::DEFAULT, None::<&gio::Cancellable>, move |r| match r {
            Ok(bytes) if bytes.len() > 10_000 => {
                let _ = std::fs::create_dir_all(adblock_dir());
                match std::fs::write(adblock_dir().join("hosts"), &bytes) {
                    Ok(()) => adblock_compile(&s),
                    Err(e) => set_message(&s, &format!("Ad blocker: {}", e)),
                }
            }
            Ok(_) => set_message(&s, "Ad blocker: the hosts list came back empty"),
            Err(e) => set_message(&s, &format!("Ad blocker: {}", e)),
        });
    });
}

/// Turn the hosts list into a content filter. WebKit compiles it on a
/// thread of its own and keeps the result, so this runs once per list.
fn adblock_compile(shared: &Shared) {
    let text = match std::fs::read_to_string(adblock_dir().join("hosts")) {
        Ok(t) => t,
        Err(e) => { set_message(shared, &format!("Ad blocker: {}", e)); return; }
    };
    let (json, n) = adblock::rules_from_hosts(&text);
    set_message(shared, &format!("Ad blocker: compiling {} domains…", n));
    let bytes = glib::Bytes::from_owned(json.into_bytes());
    let s = shared.clone();
    adblock_store().save(adblock::FILTER, &bytes, None::<&gio::Cancellable>, move |r| match r {
        Ok(filter) => apply_filter(&s, filter, Some(n)),
        Err(e) => set_message(&s, &format!("Ad blocker: {}", e)),
    });
}

fn apply_filter(shared: &Shared, filter: UserContentFilter, count: Option<usize>) {
    let views: Vec<WebView> = shared.borrow().views.values().cloned().collect();
    for v in &views {
        if let Some(ucm) = v.user_content_manager() {
            ucm.remove_all_filters();
            ucm.add_filter(&filter);
        }
    }
    shared.borrow_mut().filter = Some(filter);
    if let Some(n) = count { set_message(shared, &format!("Ad blocker ready: {} domains blocked", n)); }
}

// -------------------------------------------------------- gaze:// pages

fn serve_internal(req: &URISchemeRequest) {
    let uri = req.uri().map(|u| u.to_string()).unwrap_or_default();
    let name = uri.trim_start_matches("gaze:").trim_matches('/').to_string();
    let body = match name.as_str() {
        "home" => home_page(),
        "help" => help_page(),
        "passwords" => passwords_page(),
        "bookmarks" => bookmarks_page(),
        "phone" => phone_page(&std::fs::read_to_string(sync_path().join("tabs/phone")).unwrap_or_default()),
        other => format!("<h1>gaze://{}</h1><p>No such page. Try gaze://help.</p>", esc(other)),
    };
    let html = format!("<!doctype html><meta charset=utf-8><title>gaze</title><style>{}</style>{}", PAGE_CSS, body);
    let bytes = glib::Bytes::from_owned(html.into_bytes());
    let len = bytes.len() as i64;
    let stream = gio::MemoryInputStream::from_bytes(&bytes);
    req.finish(&stream, len, Some("text/html"));
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn passwords_page() -> String {
    let rows = with_app(|s| {
        let mut a = s.borrow_mut();
        a.store.refresh();
        if !a.store.unlocked() { return None; }
        // The web logins. vault shows the rest.
        let mut logins: Vec<&Login> = a.store.logins().iter().filter(|l| l.is_web()).collect();
        logins.sort_by(|x, y| passwords::site_key(&x.origin).cmp(&passwords::site_key(&y.origin)).then(x.username.cmp(&y.username)));
        Some(logins.iter().map(|l| format!("<tr><td>{}</td><td>{}</td></tr>", esc(&passwords::site_key(&l.origin)), esc(&l.username))).collect::<String>())
    }).flatten();
    match rows {
        None => "<h1>Passwords</h1><p>Locked. <code>gp</code> on a login page or <code>:passwords</code> unlocks them.</p>".to_string(),
        Some(rows) => format!(
            "<h1>Passwords</h1><p>Passwords themselves are never shown. On a site, <code>gp</code> fills the next saved login; \
             <code>:password-remove &lt;username&gt;</code> forgets one.</p><table><tr><th>Site</th><th>Username</th></tr>{}</table>", rows),
    }
}

const PAGE_CSS: &str = "body{background:#1e1e1e;color:#d0d0d0;font:15px/1.5 sans-serif;max-width:56em;margin:2em auto;padding:0 1em}\
 h1{color:#f0883e}h2{color:#e0b93a;margin-top:1.6em}code,kbd{font-family:monospace;background:#2c2c2c;padding:1px 5px;border-radius:3px;color:#fff}\
 table{border-collapse:collapse}td,th{text-align:left;padding:3px 14px 3px 0;vertical-align:top}th{color:#e0b93a;padding-top:1.2em}\
 a{color:#7ab7ff;text-decoration:none}a:hover{text-decoration:underline}\
 button.r{background:none;border:0;color:#777;cursor:pointer;padding:0 6px}button.r:hover{color:#fff}\
 input.n{background:#2c2c2c;color:#fff;border:1px solid #666;font:inherit;width:24em}.u{color:#8a8a8a;font-size:13px}\
 .help{max-width:80em}.hero{display:flex;gap:1.8em;align-items:center;margin-bottom:1.4em}.hero svg{width:120px;height:120px;flex:none}\
 .hero h1{margin:0 0 .15em;font-size:2.4em}.v{color:#8a8a8a;font-size:.45em;font-weight:normal;margin-left:.5em}\
 .tag{margin:0 0 .5em;color:#eee;font-size:17px}.links a{margin-right:1.3em;white-space:nowrap}\
 .modes{display:flex;flex-wrap:wrap;gap:.8em;margin-bottom:1.4em}.mode{flex:1 1 15em;background:#262626;border-radius:8px;padding:.6em 1em;font-size:14px}\
 .mode b{color:#e0b93a;display:block;margin-bottom:.15em}\
 .cards{display:grid;grid-template-columns:1fr 1fr;gap:0 1.4em;align-items:start}.card{background:#242424;border-radius:8px;padding:.1em 1.1em .7em;margin-bottom:1.4em}\
 .card h2{margin:.7em 0 .3em;font-size:1.15em}.card td{font-size:14px;padding:2px 12px 2px 0}.card .k span{display:inline-block;max-width:15em}.card code,.card kbd{white-space:nowrap}\
 .tiles{list-style:none;padding:0;margin:.3em 0}.tiles li{margin:0 0 .55em}.tiles a{display:block;white-space:nowrap;overflow:hidden;text-overflow:ellipsis}\
 .more{display:grid;grid-template-columns:1fr 1fr;gap:0 2.5em;align-items:start;margin-top:1em}.more h2{margin-top:1em}.more p{margin-top:.3em}";

/// The logo, drawn into the help page.
const LOGO: &str = include_str!("../img/gaze.svg");

/// How many pages each list on gaze://home shows.
const HOME_LIST: usize = 12;

fn home_page() -> String {
    let (top, used) = with_app(|s| {
        let mut a = s.borrow_mut();
        a.marks.refresh();
        let marks: Vec<(String, String)> = a.marks.list().iter().map(|b| (b.url.clone(), b.title.clone())).collect();
        let top: Vec<(String, String)> = a.hist.top(&marks, HOME_LIST).into_iter().map(|v| (v.url, v.title)).collect();
        (top, a.hist.most_used(&marks, HOME_LIST))
    }).unwrap_or_default();
    home_html(&top, &used)
}

/// gaze://home: the pages visited most of late, the bookmarks used most,
/// and the way to the keys.
fn home_html(top: &[(String, String)], marks: &[(String, String)]) -> String {
    let list = |items: &[(String, String)], none: &str| {
        if items.is_empty() { return format!("<p class=u>{}</p>", none); }
        let rows = items.iter().map(|(u, t)| {
            let name = if t.is_empty() { u.as_str() } else { t.as_str() };
            format!("<li><a href=\"{}\">{}</a><span class=u>{}</span></li>", esc(u), esc(name), esc(&site_key(u)))
        }).collect::<String>();
        format!("<ul class=tiles>{}</ul>", rows)
    };
    format!("<body class=help><h1>gaze</h1><div class=more><div><h2>Most visited</h2>{}</div>\
             <div><h2>Bookmarks</h2>{}</div></div>\
             <p class=links><a href=\"gaze://help\">Keys and help</a> <a href=\"gaze://bookmarks\">All bookmarks</a> <a href=\"gaze://phone\">Phone tabs</a></p>\
             <p class=u><kbd>o</kbd> opens a page or a search. Another home page: <code>home:</code> in <code>~/.gaze/config.yml</code>.</p>",
            list(top, "The pages you visit most show here."),
            list(marks, "<kbd>M</kbd> bookmarks the page you are on."))
}

/// gaze://phone: the tabs open in gaze on the phone, from the list it
/// shares in ~/.gaze/sync/tabs/phone, one `url<TAB>title` line each.
fn phone_page(list: &str) -> String {
    let rows: String = list.lines().filter_map(|l| {
        let (url, title) = l.split_once('\t').unwrap_or((l, ""));
        let (url, title) = (url.trim(), title.trim());
        url.starts_with("http").then(|| format!("<tr><td><a href=\"{0}\">{1}</a></td><td class=u>{0}</td></tr>",
            esc(url), esc(if title.is_empty() { url } else { title })))
    }).collect();
    if rows.is_empty() {
        return "<h1>Phone tabs</h1><p>None yet. gaze on the phone shares its open tabs through Syncthing \
                each time it leaves the screen.</p>".to_string();
    }
    format!("<h1>Phone tabs</h1><p>The pages open in gaze on the phone. <kbd>f</kbd> then the letters opens one.</p>\
             <table>{}</table>", rows)
}

fn bookmarks_page() -> String {
    let rows = with_app(|s| {
        let mut a = s.borrow_mut();
        a.marks.refresh();
        a.marks.list().iter().map(|b| {
            let title = if b.title.is_empty() { b.url.clone() } else { b.title.clone() };
            format!("<tr><td><input type=checkbox data-u=\"{0}\"></td><td><a href=\"{0}\">{1}</a>\
                     <button class=r title=Rename data-u=\"{0}\" data-t=\"{2}\">✎</button></td><td class=u>{0}</td></tr>",
                    esc(&b.url), esc(&title), esc(&b.title))
        }).collect::<String>()
    }).unwrap_or_default();
    if rows.is_empty() {
        return "<h1>Bookmarks</h1><p>None yet. <kbd>M</kbd> bookmarks the page you are on; \
                <code>:bookmark-import ~/bookmarks.html</code> reads a Firefox export.</p>".to_string();
    }
    format!("<h1>Bookmarks</h1><p><kbd>f</kbd> then the letters opens one. <kbd>M</kbd> adds the current page, \
             <code>:bookmark-del</code> removes it. The list is <code>~/.gaze/sync/bookmarks</code>, a text file.</p>\
             <p><label><input type=checkbox id=all> Mark all</label> <button id=del disabled>Delete marked</button></p>\
             <table>{}</table><script>{}</script>", rows, BOOKMARKS_JS.replace("KEY", page_key()))
}

/// Tick boxes and ✎ on gaze://bookmarks. The key in a message shows gaze
/// the page is its own: a web site could post the same message, but it
/// cannot read a gaze:// page to learn the key.
const BOOKMARKS_JS: &str = "const send=m=>window.webkit.messageHandlers.gaze.postMessage(JSON.stringify(Object.assign({key:'KEY'},m)));\
 const boxes=[...document.querySelectorAll('input[data-u]')];\
 const all=document.getElementById('all'),del=document.getElementById('del');\
 const marked=()=>boxes.filter(b=>b.checked);\
 const sync=()=>{const n=marked().length;del.disabled=!n;del.textContent=n?'Delete '+n+' marked':'Delete marked';\
 all.checked=n===boxes.length;all.indeterminate=n>0&&n<boxes.length;};\
 all.onchange=()=>{boxes.forEach(b=>b.checked=all.checked);sync();};\
 boxes.forEach(b=>b.onchange=sync);\
 del.onclick=()=>send({t:'bookmarks-del',urls:marked().map(b=>b.dataset.u)});\
 document.querySelectorAll('button.r').forEach(b=>b.onclick=()=>{\
 const a=b.previousElementSibling,i=document.createElement('input');\
 i.className='n';i.value=b.dataset.t;a.replaceWith(i);b.hidden=true;i.focus();i.select();\
 i.onkeydown=e=>{if(e.key==='Enter')send({t:'bookmark-name',url:b.dataset.u,title:i.value});};\
 i.onblur=()=>{i.replaceWith(a);b.hidden=false;};});";

/// A random key made once a run, for messages from gaze's own pages.
fn page_key() -> &'static str {
    static KEY: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    KEY.get_or_init(|| vault::new_password(32))
}

/// Every command, grouped, for the help page. Keys come from the keymap.
const COMMANDS: &[(&str, &str, &str)] = &[
    ("Open and go", "open [url]", "open a URL, a search or a file here; asks when given nothing. A keyword first picks the search engine: w rust asks Wikipedia"),
    ("Open and go", "tabopen [url]", "the same in a new tab"),
    ("Open and go", "private [url]", "the same in a private tab: no history, and its cookies go when the last private tab closes"),
    ("Open and go", "cmd <text>", "open the command line with this text; {url} and {title} are filled in"),
    ("Open and go", "back", "go back"), ("Open and go", "forward", "go forward"),
    ("Open and go", "reload", "reload"), ("Open and go", "reload-force", "reload without the cache"), ("Open and go", "stop", "stop loading"),
    ("Open and go", "home", "the home page: gaze://home, or the one config.yml names"),
    ("On the page", "hint", "type the letters on a link to follow it"), ("On the page", "hint-tab", "the same, into a background tab"),
    ("On the page", "insert", "insert mode: keys go to the page until Esc"), ("On the page", "focus-input", "focus the first field on the page"),
    ("On the page", "edit-text", "the focused field's text in your editor, back in the field when you close it; Ctrl-g in insert mode"),
    ("On the page", "scroll-down", "scroll"), ("On the page", "scroll-up", ""), ("On the page", "scroll-left", ""), ("On the page", "scroll-right", ""),
    ("On the page", "scroll-page <share>", "scroll by a share of the window; 0.5 is half a page down, -0.5 up"),
    ("On the page", "scroll-top", "to the top"), ("On the page", "scroll-bottom", "to the bottom"),
    ("On the page", "find [text]", "find on the page; asks when given nothing"), ("On the page", "find-next", ""), ("On the page", "find-prev", ""),
    ("Copy, zoom, view", "yank url|title", "copy to the clipboard"), ("Copy, zoom, view", "paste", "open what the clipboard holds here"), ("Copy, zoom, view", "paste-tab", "the same in a new tab"),
    ("Copy, zoom, view", "zoom-in", ""), ("Copy, zoom, view", "zoom-out", ""), ("Copy, zoom, view", "zoom-reset", ""), ("Copy, zoom, view", "zoom <percent>", ""),
    ("Copy, zoom, view", "fullscreen", "hide the tab bar and the status line; again to bring them back"),
    ("Copy, zoom, view", "reader", "the article alone, without menus and side columns; again for the page as it was"),
    ("Copy, zoom, view", "print", "the print dialog for this page"),
    ("Copy, zoom, view", "pdf [file]", "save this page as a PDF: to the file, or under the page's title in the download folder"),
    ("Copy, zoom, view", "save [file]", "save this page as one HTML file, with the parts that are folded away: to the file, or under the page's title in the download folder"),
    ("Copy, zoom, view", "dark", "dark pages on or off for this site, kept for next time"),
    ("Copy, zoom, view", "mic", "let this site use the microphone and camera, kept for next time"),
    ("Copy, zoom, view", "dark-default", "the same for every site you have not set"),
    ("Tabs", "tab-next", "the next visible tab"), ("Tabs", "tab-prev", "the previous one"),
    ("Tabs", "tab <n>", "the n-th visible tab"), ("Tabs", "tab-first", ""), ("Tabs", "tab-last", ""),
    ("Tabs", "mute [n]", "sound off or on for this tab, or for the n-th; ♪ marks a tab that plays, ♪✕ one that is off"),
    ("Tabs", "tab-move +1|-1|<n>", "move this tab"), ("Tabs", "close", "close this tab"), ("Tabs", "undo", "bring back the last closed tab, with its history"),
    ("Tab groups", "group [name]", "put this tab in the group, made on the spot when new; asks for the name when given none"),
    ("Tab groups", "ungroup", "take it out again"),
    ("Tab groups", "group-fold", "fold this tab's group away"), ("Tab groups", "group-unfold", ""), ("Tab groups", "group-toggle", ""),
    ("Tab groups", "groups-fold", "fold every group"), ("Tab groups", "groups-unfold", ""),
    ("Tab groups", "group-rename <name>", ""), ("Tab groups", "group-color <colour>", "blue red yellow green pink purple orange cyan gray, or #rrggbb"),
    ("Tab groups", "group-close", "close every tab of the group"), ("Tab groups", "group-delete [name]", "drop an empty group"),
    ("Tab groups", "groups", "list the groups"),
    ("Bookmarks", "bookmark-add [title]", "bookmark this page, under the title given or its own"), ("Bookmarks", "bookmark-del [url]", "forget this page's bookmark"),
    ("Tabs", "send", "open this page in gaze on the phone"),
    ("Tabs", "phone-tabs", "the tabs open in gaze on the phone, at gaze://phone"),
    ("Bookmarks", "bookmarks", "the list, at gaze://bookmarks; tick boxes there to delete, ✎ to rename"), ("Bookmarks", "bookmark-import <file>", "read a Firefox HTML export"),
    ("Passwords", "fill", "fill the login form; again for the next saved login of the site"),
    ("Passwords", "passwords", "list the sites and usernames"), ("Passwords", "password-import <csv>", "read the CSV Firefox writes from about:logins → Export, then delete it"),
    ("Passwords", "password-remove <username>", "forget one login for this site"), ("Passwords", "password-lock", "lock the store for this session"),
    ("Passwords", "password-master", "choose a new master password"),
    ("Other", "bind <keys> <command>", "bind keys; kept in ~/.gaze/keys.yml"), ("Other", "unbind <keys>", ""),
    ("Other", "adblock-update", "fetch the hosts list again and rebuild the ad blocker"),
    ("Other", "play [url]", "this page, or the address, in the video player"),
    ("Other", "video-page [url]", "the page of the video last sent to the player, or of the address, in a new tab: for its comments"),
    ("Other", "claude", "a Claude session about this page, in a new terminal window"),
    ("Other", "hand", "the page's text to a file only you can read, and the file's path to the clipboard"),
    ("Other", "help", "this page"), ("Other", "inspect", "the web inspector"), ("Other", "session-save", ""), ("Other", "quit", ""),
];

fn help_page() -> String {
    let cards = with_app(|s| {
        let a = s.borrow();
        // One card per group, in two columns split where the rows come out even.
        let mut groups: Vec<(&str, String, usize)> = Vec::new();
        for (g, cmd, what) in COMMANDS {
            if groups.last().map_or(true, |(name, _, _)| name != g) { groups.push((g, String::new(), 2)); }
            let word = cmd.split_whitespace().next().unwrap_or(cmd);
            let keys = a.keymap.keys_for(word).iter().map(|k| format!("<kbd>{}</kbd>", esc(k))).collect::<Vec<_>>().join(" ");
            let last = groups.last_mut().unwrap();
            last.1.push_str(&format!("<tr><td class=k><span>{}</span></td><td><code>{}</code></td><td>{}</td></tr>", keys, esc(cmd), esc(what)));
            last.2 += 1;
        }
        let half = groups.iter().map(|g| g.2).sum::<usize>() / 2;
        let (mut out, mut sum, mut split) = (String::from("<div>"), 0, false);
        for (g, rows, n) in &groups {
            if !split && sum + n / 2 >= half { out.push_str("</div><div>"); split = true; }
            out.push_str(&format!("<section class=card><h2>{}</h2><table>{}</table></section>", g, rows));
            sum += n;
        }
        out.push_str("</div>");
        out
    }).unwrap_or_default();
    format!(r#"<body class=help>
<header class=hero>{logo}<div>
<h1>gaze<span class=v>v{ver}</span></h1>
<p class=tag>Looking out onto the web. A keyboard-driven browser in Rust, around WebKitGTK.</p>
<p class=links><a href="https://github.com/isene/gaze">Repository</a> <a href="https://github.com/isene/gaze#readme">README</a>
<a href="https://github.com/isene/gaze/releases">Releases</a> <a href="https://github.com/isene/gaze/issues">Issues</a>
<a href="https://isene.org/fe2o3/">Fe₂O₃ suite</a> <a href="https://isene.org">isene.org</a>
<a href="gaze://home">gaze://home</a> <a href="gaze://bookmarks">gaze://bookmarks</a> <a href="gaze://phone">gaze://phone</a> <a href="gaze://passwords">gaze://passwords</a></p>
</div></header>
<div class=modes>
<div class=mode><b>Normal</b>Keys run the commands below. <kbd>Esc</kbd> always comes back here.</div>
<div class=mode><b>Insert</b><kbd>i</kbd>, <kbd>gi</kbd> or a click on a field. Keys go to the page; <kbd>Tab</kbd> moves to the next field.</div>
<div class=mode><b>Hint</b><kbd>f</kbd> or <kbd>F</kbd>. Type the letters shown on a link to follow it, here or in a background tab.</div>
<div class=mode><b>Command line</b><kbd>:</kbd>. <kbd>Tab</kbd> completes. <code>:bind &lt;keys&gt; &lt;command&gt;</code> changes a key;
names are plain characters, else <code>&lt;Ctrl-d&gt;</code>, <code>&lt;Alt-1&gt;</code>, <code>&lt;Shift-Left&gt;</code>, <code>&lt;Space&gt;</code>.</div>
</div>
<div class=cards>{cards}</div>
<div class=more><div>
<h2>Tab groups</h2>
<p>A group is a named, coloured run of tabs, as in Firefox. A tab opened from a grouped tab joins the group.
A folded group shows as its name and a count; its tabs are skipped until it is unfolded. A group with no tabs
stays, dimmed at the end of the bar, until <code>:group-delete</code>. Groups come back with the session, and
the <code>groups:</code> list in config.yml names groups that exist from the start.</p>
<h2>Private tabs</h2>
<p><kbd>T</kbd> opens a private tab, marked ⊘ in the tab bar. It is in no history and no session file, and it does not
see the cookies of your other tabs. A tab opened from a private tab is private too, and they share their cookies.
When the last one closes, the cookies and the cache go with it. No login is filled or saved unless you press
<kbd>gp</kbd>. A download, a bookmark, and a dark or microphone choice for a site are still kept.
The site and the network still see your address.</p>
<h2>Command line</h2>
<p><kbd>Tab</kbd> and <kbd>Shift-Tab</kbd> walk what the line offers and put it there, one step a press. Before the first space that is
the commands; after <code>group</code> and its kin it is the group names, after <code>group-color</code> the colours.
<kbd>o</kbd> lists the pages you were at last; typing narrows the list to pages whose URL or title holds every word,
bookmarks (★) first. Visits are kept in <code>~/.gaze/history</code>, the last five thousand pages.</p>
</div><div><h2>Passwords</h2>
<p>Logins live in <code>~/.gaze/sync/passwords</code>, sealed with a master password you choose the first time.
A login form is filled when the page loads; after a sign-in with a new or changed password gaze asks whether to save it.
A site's HTTP password dialog is answered from the store too, after the master password if it is locked.
<kbd>Esc</kbd> at that prompt gives you the dialog instead. Keys go straight into the dialog and <kbd>Esc</kbd> closes it;
a login typed there gets the same question.</p>
<h2>Ad blocking</h2>
<p>On by default (<code>adblock: false</code> in config.yml turns it off). The first start fetches Steven Black's hosts list
to <code>~/.gaze/adblock/hosts</code> and compiles it into a WebKit content filter; every domain on the list is blocked.
<code>:adblock-update</code> fetches it again.</p>
<h2>Files</h2>
<p><code>~/.gaze/config.yml</code>: home page, search engine, more search engines by keyword (<code>engines</code>), download folder,
paper size (<code>paper: a4</code>), zoom, scroll step, ad blocking, text size of the bars.
<code>~/.gaze/keys.yml</code>: your key changes. <code>~/.gaze/sync/bookmarks</code>: one per line.
<code>~/.gaze/sync/</code>: shared with the phone's gaze through Syncthing (passwords, bookmarks, tabs sent across, the tabs open here).
<code>~/.gaze/session.json</code>: the open tabs and groups.</p>
</div></div>
"#, logo = LOGO, ver = env!("CARGO_PKG_VERSION"), cards = cards)
}

#[cfg(test)]
mod tests {
    use super::{free_path, hand_name, home_html, no_match, NO_MATCH, page_name, paper_name, phone_page, picked, picked_files, right_text, saved, sent_note, tabbar_markup, Tabs};

    #[test]
    fn a_search_with_no_match_names_the_word() {
        let note = no_match("zzz");
        assert_eq!(note, "No match for \"zzz\"");
        assert!(note.starts_with(NO_MATCH));
    }

    #[test]
    fn the_phone_page_lists_web_tabs_and_says_when_there_are_none() {
        let page = phone_page("https://a.example/?x=1&y=2\t<b>A</b>\nhttps://b.example/\n\nfile:///x\tX\n");
        assert!(page.contains("&lt;b&gt;A&lt;/b&gt;") && page.contains("x=1&amp;y=2"));
        assert!(page.contains(">https://b.example/</a>"), "a tab with no title shows its address");
        assert!(!page.contains("file:///x"));
        assert!(phone_page("").contains("None yet"));
    }

    #[test]
    fn the_home_page_escapes_titles_and_says_what_is_empty() {
        let page = home_html(&[("https://a.example/?x=1&y=2".into(), "<b>A</b>".into())], &[]);
        assert!(page.contains("&lt;b&gt;A&lt;/b&gt;") && page.contains("x=1&amp;y=2"));
        assert!(page.contains(">a.example<") && page.contains("gaze://help"));
        assert!(page.contains("bookmarks the page you are on"));
    }

    #[test]
    fn the_bar_says_how_far_down_the_page_is() {
        assert_eq!(right_text("", 1.0, "https://a.example/", Some(42), false), "https://a.example/  42%  ☀");
        assert_eq!(right_text("", 1.0, "https://a.example/", None, true), "https://a.example/  ☾");
        // Loading and a link under the mouse come first.
        assert_eq!(right_text("", 0.5, "https://a.example/", Some(42), false), "50%  https://a.example/  ☀");
        assert_eq!(right_text("https://b.example/", 1.0, "https://a.example/", Some(42), true), "https://b.example/  ☾");
    }

    fn pdf_name(title: &str, uri: &str) -> String { page_name(title, uri, "pdf") }

    #[test]
    fn a_handed_page_has_a_path_without_spaces() {
        assert_eq!(hand_name("Free will: a proof", "https://x.org"), "Free-will-a-proof.txt");
        assert_eq!(hand_name("", "https://x.org/a"), "x.org.txt");
        assert_eq!(hand_name("Drive", "https://x.org/a#sync-flow"), "Drive-sync-flow.txt");
        assert_eq!(hand_name("Drive", "https://x.org/a#../../etc"), "Drive-etc.txt");
    }

    #[test]
    fn tab_walks_on_among_several_commands() {
        // A space at the end swaps the list for the command's arguments.
        assert_eq!(picked("passwords ", 5), "passwords");
        assert_eq!(picked("help ", 1), "help ", "a lone command goes on to its arguments");
        assert_eq!(picked("group Work", 3), "group Work");
    }

    #[test]
    fn the_editor_s_last_newline_stays_out_of_a_field_that_had_none() {
        assert_eq!(saved("one", "one\n".into()), None, "saved as it was");
        assert_eq!(saved("one", "two\n".into()).as_deref(), Some("two"));
        assert_eq!(saved("one\n", "one\ntwo\n".into()).as_deref(), Some("one\ntwo\n"));
        assert_eq!(saved("", "".into()), None);
    }

    #[test]
    fn a_page_title_becomes_a_file_name() {
        assert_eq!(pdf_name("Free will - Wikipedia", "https://en.wikipedia.org/wiki/Free_will"), "Free will - Wikipedia.pdf");
        assert_eq!(pdf_name("a/b\\c: d?  \"e\" <f>|g*", "https://x.org"), "a b c d e f g.pdf");
        assert_eq!(pdf_name("  ..hidden..  ", "https://x.org"), "hidden.pdf");
        assert_eq!(pdf_name("line\none\ttab", "https://x.org"), "line one tab.pdf");
        assert_eq!(pdf_name("", "https://isene.org/2026/10/Kart.html"), "isene.org.pdf");
        assert_eq!(pdf_name("../..", "http://localhost:8080/x"), "localhost-8080.pdf");
        assert_eq!(pdf_name("", "about:blank"), "page.pdf");
        assert_eq!(page_name("Free will", "https://x.org", "html"), "Free will.html");
        let long = pdf_name(&"æ".repeat(300), "https://x.org");
        assert_eq!(long.chars().count(), 84, "80 letters and the ending");
    }

    #[test]
    fn the_paper_in_the_config_gets_the_name_gtk_knows() {
        assert_eq!(paper_name(""), None, "nothing set: the system decides");
        assert_eq!(paper_name(" A4 ").as_deref(), Some("iso_a4"));
        assert_eq!(paper_name("letter").as_deref(), Some("na_letter"));
        assert_eq!(paper_name("iso_b4").as_deref(), Some("iso_b4"), "a name of GTK's own goes through");
    }

    #[test]
    fn a_saved_page_never_takes_the_name_of_a_file_that_is_there() {
        let dir = std::env::temp_dir().join(format!("gaze-pdf-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(free_path(&dir, "A page.pdf"), dir.join("A page.pdf"));
        std::fs::write(dir.join("A page.pdf"), "x").unwrap();
        assert_eq!(free_path(&dir, "A page.pdf"), dir.join("A page-2.pdf"));
        std::fs::write(dir.join("A page-2.pdf"), "x").unwrap();
        assert_eq!(free_path(&dir, "A page.pdf"), dir.join("A page-3.pdf"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_picked_files_skip_blank_lines_and_give_one_when_one_is_wanted() {
        assert_eq!(picked_files("/a/x.mp4\n\n/b/y.png", true), vec!["/a/x.mp4", "/b/y.png"]);
        assert_eq!(picked_files("/a/x.mp4\n/b/y.png", false), vec!["/a/x.mp4"]);
        assert!(picked_files("", true).is_empty());
    }

    #[test]
    fn the_note_on_sent_files_gives_their_names_and_size() {
        let f = std::env::temp_dir().join(format!("gaze-test-{}.mp4", std::process::id()));
        std::fs::write(&f, vec![0u8; 2_000_000]).unwrap();
        let path = f.to_string_lossy().to_string();
        let note = sent_note(&[path.as_str()]);
        let _ = std::fs::remove_file(&f);
        assert!(note.starts_with(&format!("Sent to the page: gaze-test-{}.mp4 (2.0 MB)", std::process::id())), "{note}");
    }

    #[test]
    fn a_tab_that_plays_sound_is_marked_and_a_muted_one_too() {
        let mut tabs = Tabs::default();
        tabs.open("https://a.example/", false);
        tabs.open("https://b.example/", true);
        tabs.open("https://c.example/", true);
        tabs.tabs[0].title = "Quiet".into();
        tabs.tabs[1].title = "Song".into();
        tabs.tabs[2].title = "Hushed".into();
        tabs.tabs[1].audio = true;
        tabs.tabs[2].audio = true;
        tabs.tabs[2].muted = true;
        let bar = tabbar_markup(&tabs, usize::MAX);
        assert!(bar.contains("1 Quiet") && !bar.contains("♪ Quiet"), "{bar}");
        assert!(bar.contains("♪ Song"), "{bar}");
        assert!(bar.contains("♪✕ Hushed"), "{bar}");
        // A muted tab keeps its mark when the sound stops.
        tabs.tabs[2].audio = false;
        assert!(tabbar_markup(&tabs, usize::MAX).contains("♪✕ Hushed"));
    }

    #[test]
    fn tab_bar_fills_its_width() {
        let mut tabs = Tabs::default();
        for i in 0..6 { tabs.open(&format!("https://example.com/{i}"), false); }
        for t in tabs.tabs.iter_mut() { t.title = "A rather long page title, more than forty letters".into(); }
        // Wide: titles keep 40 letters, every tab shows.
        let wide = tabbar_markup(&tabs, 400);
        assert!(wide.contains("A rather long page title, more than for…") && wide.contains("6 A rather"), "{wide}");
        // Narrow: titles shrink to fit.
        let mid = tabbar_markup(&tabs, 120);
        assert!(!mid.contains("for…") && mid.contains("6 A rather"), "{mid}");
        // Too narrow even at 12 letters: the bar starts before the current tab.
        tabs.active = 5;
        let thin = tabbar_markup(&tabs, 60);
        assert!(thin.starts_with("<span foreground=\"#7a7a7a\"> …</span>") && thin.contains(" 6 A rather"), "{thin}");
        // The current tab first: the bar starts at tab 1.
        tabs.active = 0;
        assert!(!tabbar_markup(&tabs, 60).starts_with("<span foreground=\"#7a7a7a\"> …"));
    }
}
