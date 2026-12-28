use crate::RunOnMainThread;
use crate::common::ipc::js_emit::IpcRawEventPlugin;
use crate::common::{WebviewCoreComponentsPlugin, WebviewSource};
use crate::focus::FocusedWebview;
use crate::keyboard::CefKeyboardFilter;
use crate::prelude::BeginFrameInterval;
use bevy::ecs::system::ScheduleSystem;
use bevy::prelude::*;
use bevy_cef_core::prelude::*;
use cef::args::Args;
use cef::{Settings, api_hash, execute_process, initialize, shutdown, sys};
use std::time::{Duration, Instant};

/// Why CEF did not start.
#[derive(Debug, Clone)]
pub enum CefStartupError {
    /// The root cache directory could not be created.
    RootCacheDir {
        /// The directory that could not be created.
        path: String,
        /// The I/O error message.
        error: String,
    },
    /// The CEF library could not be loaded.
    LibraryLoad,
    /// `cef_initialize` returned failure.
    Initialize {
        /// The process exit code CEF reported through `cef_get_exit_code`.
        exit_code: i32,
    },
}

impl CefStartupError {
    /// Whether another process holds or locks the root cache directory.
    ///
    /// True exactly for an [`Initialize`](Self::Initialize) failure whose exit code is
    /// `CEF_RESULT_CODE_PROFILE_IN_USE` or `CEF_RESULT_CODE_NORMAL_EXIT_PROCESS_NOTIFIED`.
    pub fn is_root_in_use(&self) -> bool {
        match self {
            Self::Initialize { exit_code } => {
                *exit_code == sys::cef_resultcode_t::CEF_RESULT_CODE_PROFILE_IN_USE as i32
                    || *exit_code
                        == sys::cef_resultcode_t::CEF_RESULT_CODE_NORMAL_EXIT_PROCESS_NOTIFIED
                            as i32
            }
            _ => false,
        }
    }
}

/// The live process that holds the profile at `root_cache_path`, as "pid N (command line)".
///
/// CEF keeps a `SingletonLock` symlink in the profile whose target is `<host>-<pid>` of the
/// browser process that owns it. `None` when there is no lock, it is not a pid, or that process
/// is gone (a stale lock does not make `cef_initialize` fail).
pub fn profile_holder(root_cache_path: &str) -> Option<String> {
    let lock =
        std::fs::read_link(std::path::Path::new(root_cache_path).join("SingletonLock")).ok()?;
    let pid = lock_pid(lock.to_str()?)?;
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let cmdline = String::from_utf8_lossy(&cmdline).replace('\0', " ");
    Some(format!("pid {pid} ({})", cmdline.trim()))
}

/// The pid in a `SingletonLock` target, `<host>-<pid>`.
fn lock_pid(target: &str) -> Option<u32> {
    target.rsplit_once('-')?.1.parse().ok()
}

#[cfg(test)]
mod profile_holder_tests {
    use super::lock_pid;

    #[test]
    fn the_pid_is_after_the_last_dash_of_the_lock_target() {
        assert_eq!(lock_pid("pop-os-751889"), Some(751889));
        assert_eq!(lock_pid("host-12"), Some(12));
        assert_eq!(lock_pid("nopid"), None);
        assert_eq!(lock_pid("host-x"), None);
    }
}

impl std::fmt::Display for CefStartupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RootCacheDir { path, error } => {
                write!(
                    f,
                    "failed to create root_cache_path directory '{path}': {error}"
                )
            }
            Self::LibraryLoad => write!(f, "failed to load the CEF library"),
            Self::Initialize { exit_code } => {
                write!(f, "cef_initialize failed with exit code {exit_code}")
            }
        }
    }
}

impl std::error::Error for CefStartupError {}

/// Whether CEF started. Inserted by [`CefPlugin`](crate::CefPlugin) during `build`.
#[derive(Resource, Debug, Clone)]
pub enum CefStatus {
    /// CEF initialized and every bevy_cef plugin was added.
    Running,
    /// CEF did not start; no plugin that calls into CEF was added.
    Failed(CefStartupError),
}

/// The `root_cache_path` the plugin was configured with.
#[derive(Resource)]
pub(crate) struct CefRootCachePath(pub(crate) Option<String>);

/// Present once bevy_cef has called `cef::shutdown()`. The message pump, the shutdown system and
/// browser creation do not run while it is present.
#[derive(Resource)]
pub(crate) struct CefShutDown;

/// Controls the CEF message loop.
///
/// Every platform runs CEF in `external_message_pump` mode: CEF asks for work through
/// `on_schedule_message_pump_work`, and [`CefDoMessageLoopWork`](https://cef-builds.spotifycdn.com/docs/106.1/cef__app_8h.html#a830ae43dcdffcf4e719540204cefdb61)
/// runs from a system in the `Main` schedule (throttled to a 4 ms minimum interval, with a
/// 30 Hz max-delay fallback) while there is a webview or an open browser, and for [`WINDS_DOWN`] after the start and
/// after the last one closed. With none open it does not run: Chromium's own upkeep, every 10 to
/// 60 s, took up to 10 ms of the app's frame for pages that are not there. What waits is done
/// when the next browser opens. The CEF UI thread is therefore the Bevy main thread, which is
/// why `Browsers` is a `NonSend` resource.
///
/// `multi_threaded_message_loop` is not used: CEF does not support it on macOS, and
/// `cef_do_message_loop_work` does not block.
pub struct MessageLoopPlugin {
    pub config: CommandLineConfig,
    pub extensions: CefExtensions,
    pub root_cache_path: Option<String>,
    pub no_sandbox: bool,
}

impl MessageLoopPlugin {
    /// Runs CEF initialization and inserts the `cef::App` and message-pump receiver as
    /// non-send resources.
    ///
    /// # Errors
    ///
    /// Returns a [`CefStartupError`] when the root cache directory cannot be created, the CEF
    /// library cannot be loaded (macOS), or `cef_initialize` fails.
    pub(crate) fn start(&self, app: &mut App) -> Result<(), CefStartupError> {
        #[cfg(not(target_os = "macos"))]
        let render_process_binary = render_process_path();

        #[cfg(target_os = "macos")]
        load_cef_library(app)?;

        let _ = api_hash(sys::CEF_API_VERSION_LAST, 0);
        let args = Args::new();

        let (tx, rx) = std::sync::mpsc::channel();

        let mut cef_app =
            BrowserProcessAppBuilder::build(tx, self.config.clone(), self.extensions.clone());

        // On macOS and when a separate render process binary is available,
        // execute_process is called here. For the browser process it returns -1
        // and falls through; subprocesses exit immediately.
        #[cfg(target_os = "macos")]
        {
            let ret = execute_process(
                Some(args.as_main_args()),
                Some(&mut cef_app),
                std::ptr::null_mut(),
            );
            if ret >= 0 {
                std::process::exit(ret);
            }
        }

        // Without the mark early_exit_if_subprocess gives the browser process, Chromium moves it
        // into a systemd scope of its own, out of the cgroup it was started in.
        #[cfg(target_os = "linux")]
        if keep_cgroup_env(|name| std::env::var_os(name)).is_some() {
            bevy::log::warn!(
                "bevy_cef: early_exit_if_subprocess() did not run first in main: Chromium will move this process into a systemd scope of its own (out of its cgroup's memory cap)"
            );
        }
        #[cfg(not(target_os = "macos"))]
        cef_initialize(
            &args,
            &mut cef_app,
            self.root_cache_path.as_deref(),
            render_process_binary.as_deref(),
            self.no_sandbox,
        )?;
        #[cfg(target_os = "macos")]
        cef_initialize(
            &args,
            &mut cef_app,
            self.root_cache_path.as_deref(),
            self.no_sandbox,
        )?;

        app.insert_non_send(cef_app);
        app.insert_non_send(MessageLoopWorkingReceiver(rx));
        Ok(())
    }
}

impl Plugin for MessageLoopPlugin {
    fn build(&self, app: &mut App) {
        app.add_systems(
            Main,
            cef_do_message_loop_work.run_if(not(resource_exists::<CefShutDown>)),
        );

        #[cfg(all(target_os = "macos", feature = "debug"))]
        app.add_systems(
            Main,
            macos::observe_terminate_request.before(cef_do_message_loop_work),
        );

        app.insert_non_send(RunOnMainThread);
        register_on_app_exit(
            app,
            shutdown_cef_on_exit.run_if(not(resource_exists::<CefShutDown>)),
        );
    }
}

/// Adds `system` to `Main` after `Main::run_main` and the CEF message pump, running only in a
/// frame in which an `AppExit` was written.
///
/// Such a system sees an `AppExit` written anywhere in the frame, `Last` included, before the
/// runner exits without another frame.
pub(crate) fn register_on_app_exit<M>(
    app: &mut App,
    system: impl IntoScheduleConfigs<ScheduleSystem, M>,
) {
    app.add_systems(
        Main,
        system
            .after(Main::run_main)
            .after(cef_do_message_loop_work)
            .run_if(on_message::<AppExit>),
    );
}

/// Adds the minimal state an app needs when CEF failed to start: the failure in [`CefStatus`],
/// the [`CefRootCachePath`], and the resources and messages that user-added bevy_cef plugins
/// read, and the public resources, markers and assets an app's own systems can name. No plugin
/// that calls into CEF and no system is added; the assets are registered only when `AssetPlugin`
/// is present.
pub(crate) fn add_failed_startup(app: &mut App, error: CefStartupError, root: Option<String>) {
    app.insert_resource(CefStatus::Failed(error))
        .insert_resource(CefRootCachePath(root))
        .add_plugins((WebviewCoreComponentsPlugin, IpcRawEventPlugin))
        .add_message::<WebviewPainted>()
        .init_resource::<FocusedWebview>()
        .init_resource::<CefKeyboardFilter>()
        .init_resource::<BeginFrameInterval>()
        .insert_non_send(RunOnMainThread);
    // Read by apps that copy the dmabuf frames (zero's browser screens count paints with it).
    #[cfg(target_os = "linux")]
    app.add_message::<crate::prelude::WebviewGpuPainted>();

    // NOTE: `init_asset` panics without an `AssetServer`; the skipped plugins assume
    // `AssetPlugin` as well, but a failed start must not add a second panic.
    if app.world().contains_resource::<AssetServer>() {
        app.init_asset::<CefResponse>();
    }
}

#[cfg(target_os = "macos")]
fn load_cef_library(app: &mut App) -> Result<(), CefStartupError> {
    macos::install_cef_app_protocol();
    #[cfg(all(target_os = "macos", feature = "debug"))]
    let loader = DebugLibraryLoader::new();
    #[cfg(all(target_os = "macos", not(feature = "debug")))]
    let loader = {
        let exe = std::env::current_exe().map_err(|_| CefStartupError::LibraryLoad)?;
        cef::library_loader::LibraryLoader::new(&exe, false)
    };
    if !loader.load() {
        return Err(CefStartupError::LibraryLoad);
    }
    app.insert_non_send(loader);
    Ok(())
}

fn ensure_root_cache_dir(root_cache_path: Option<&str>) -> Result<(), CefStartupError> {
    // Empty/whitespace paths are valid (CEF treats them as "use default"), so skip those.
    if let Some(path) = root_cache_path.filter(|p| !p.trim().is_empty()) {
        std::fs::create_dir_all(path).map_err(|e| CefStartupError::RootCacheDir {
            path: path.to_string(),
            error: e.to_string(),
        })?;
    }
    Ok(())
}

fn initialize_result(initialized: i32) -> Result<(), CefStartupError> {
    if initialized == 1 {
        Ok(())
    } else {
        Err(CefStartupError::Initialize {
            exit_code: cef::get_exit_code(),
        })
    }
}

#[cfg(target_os = "macos")]
fn cef_initialize(
    args: &Args,
    cef_app: &mut cef::App,
    root_cache_path: Option<&str>,
    no_sandbox: bool,
) -> Result<(), CefStartupError> {
    ensure_root_cache_dir(root_cache_path)?;

    let settings = Settings {
        #[cfg(feature = "debug")]
        framework_dir_path: debug_chromium_embedded_framework_dir_path()
            .to_str()
            .unwrap()
            .into(),
        #[cfg(feature = "debug")]
        browser_subprocess_path: debug_render_process_path().to_str().unwrap().into(),
        no_sandbox: no_sandbox as _,
        root_cache_path: root_cache_path.unwrap_or_default().into(),
        windowless_rendering_enabled: true as _,
        external_message_pump: true as _,
        disable_signal_handlers: true as _,
        ..Default::default()
    };
    initialize_result(initialize(
        Some(args.as_main_args()),
        Some(&settings),
        Some(cef_app),
        std::ptr::null_mut(),
    ))
}

#[cfg(not(target_os = "macos"))]
fn cef_initialize(
    args: &Args,
    cef_app: &mut cef::App,
    root_cache_path: Option<&str>,
    render_process_binary: Option<&std::path::Path>,
    no_sandbox: bool,
) -> Result<(), CefStartupError> {
    ensure_root_cache_dir(root_cache_path)?;

    let subprocess_path: String = render_process_binary
        .and_then(|p| p.to_str())
        .unwrap_or_default()
        .into();

    let settings = Settings {
        browser_subprocess_path: subprocess_path.as_str().into(),
        no_sandbox: no_sandbox as _,
        root_cache_path: root_cache_path.unwrap_or_default().into(),
        windowless_rendering_enabled: true as _,
        external_message_pump: true as _,
        disable_signal_handlers: false as _,
        ..Default::default()
    };
    let initialize = || {
        initialize(
            Some(args.as_main_args()),
            Some(&settings),
            Some(cef_app),
            std::ptr::null_mut(),
        )
    };
    #[cfg(target_os = "linux")]
    let initialized = keeping_app_signals(initialize);
    #[cfg(not(target_os = "linux"))]
    let initialized = initialize();
    initialize_result(initialized)
}

/// The signals Chromium's browser process takes over as it starts, whatever
/// `disable_signal_handlers` says: its shutdown detector's. Under `strace -f` around zero's game
/// libcef.so installed handlers on SIGTERM, SIGHUP and SIGINT during initialize, side by side in
/// the library. Each goes back to what the app had: SIGINT to Bevy's Ctrl+C handler where the
/// app has `TerminalCtrlCHandlerPlugin`, else the default.
#[cfg(target_os = "linux")]
const APP_SIGNALS: [libc::c_int; 3] = [libc::SIGTERM, libc::SIGINT, libc::SIGHUP];

/// Runs `f` (CEF's initialize) with the [`APP_SIGNALS`] blocked on this thread, then gives each
/// back the disposition it had before and lets them through: a signal that came meanwhile waited
/// and meets the app's disposition, never Chromium's. With Chromium's shutdown detector on
/// SIGTERM and SIGHUP the process ended with status 0 half a second after either, no teardown
/// and nothing logged: anything that stopped the app (a timeout, a memory cap's OOM kill stopping
/// its systemd scope) read as success, and a zero benchmark the OOM killer stopped mid-load went
/// up as a run. Setting `disable_signal_handlers` does not keep them, so it stays false: measured
/// on zero's game with it true (Linux, CEF 156, under `strace -f`), libcef.so installed its
/// handlers during initialize and nothing after it in the next 60 s of play, and a SIGTERM then
/// ended the game 0 after 0.50 s; with this, the game is killed by the SIGTERM (143). Chromium
/// installs them once, as its browser main loop starts inside initialize, so the restore holds
/// for the app's life; the detector's thread is left waiting on its pipe for a signal that never
/// comes. What it costs: the threads CEF starts during initialize keep the three blocked, so
/// such a signal is taken on another of the app's threads (a disposition is the process's, not a
/// thread's); and a SIGTERM'd app's CEF children see their parent's pipe close and go, as they do
/// when it is SIGKILLed, where the detector's status 0 gave them no more teardown than that.
/// The restore runs when `f` returns or unwinds; a panic inside CEF's own call (a callback)
/// aborts at the FFI boundary instead.
#[cfg(target_os = "linux")]
fn keeping_app_signals<T>(f: impl FnOnce() -> T) -> T {
    /// When dropped (after `f`, returned or unwound): puts each disposition read back, then this
    /// thread's signal mask as it was, so what waited is delivered to the app's disposition.
    struct Kept {
        dispositions: Vec<(libc::c_int, libc::sigaction)>,
        mask: Option<libc::sigset_t>,
    }
    impl Drop for Kept {
        fn drop(&mut self) {
            for (signal, was) in &self.dispositions {
                // SAFETY: sigaction(2) putting back a disposition it read.
                if unsafe { libc::sigaction(*signal, was, std::ptr::null_mut()) } != 0 {
                    bevy::log::warn!(
                        "CEF: signal {signal} could not be given back to the app after CEF's initialize ({}): Chromium's shutdown detector keeps it",
                        std::io::Error::last_os_error()
                    );
                }
            }
            if let Some(mask) = &self.mask {
                // SAFETY: pthread_sigmask(3) putting back the mask it read.
                unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, mask, std::ptr::null_mut()) };
            }
        }
    }
    // SAFETY: sigemptyset/sigaddset(3) on a zeroed set, pthread_sigmask(3) reading the old mask
    // into a zeroed set.
    let mask = unsafe {
        let mut app_signals: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut app_signals);
        for signal in APP_SIGNALS {
            libc::sigaddset(&mut app_signals, signal);
        }
        let mut was: libc::sigset_t = std::mem::zeroed();
        match libc::pthread_sigmask(libc::SIG_BLOCK, &app_signals, &mut was) {
            0 => Some(was),
            error => {
                bevy::log::warn!(
                    "CEF: SIGTERM, SIGINT and SIGHUP could not be held back during CEF's initialize ({}): one that comes then meets Chromium's shutdown detector",
                    std::io::Error::from_raw_os_error(error)
                );
                None
            }
        }
    };
    let _kept = Kept {
        dispositions: APP_SIGNALS
            .into_iter()
            .filter_map(|signal| {
                // SAFETY: sigaction(2) reading a signal's disposition into a zeroed struct.
                let mut was: libc::sigaction = unsafe { std::mem::zeroed() };
                if unsafe { libc::sigaction(signal, std::ptr::null(), &mut was) } == 0 {
                    Some((signal, was))
                } else {
                    // Put back nothing for it rather than a zeroed (default) disposition.
                    bevy::log::warn!(
                        "CEF: signal {signal}'s disposition could not be read ({}): whatever CEF's initialize puts on it stays",
                        std::io::Error::last_os_error()
                    );
                    None
                }
            })
            .collect(),
        mask,
    };
    f()
}

/// How long CEF is still given its turns with no browser open: what a start or a close left to do
/// (the context coming up, a page's storage being written).
const WINDS_DOWN: Duration = Duration::from_secs(10);

/// Whether CEF gets its turn at `now`. `last_open` is when a browser was last open, or the first
/// time this was asked.
fn has_work(browsers: usize, last_open: &mut Option<Instant>, now: Instant) -> bool {
    if browsers > 0 {
        *last_open = Some(now);
    }
    now.duration_since(*last_open.get_or_insert(now)) < WINDS_DOWN
}

fn cef_do_message_loop_work(
    browsers: NonSend<Browsers>,
    webviews: Query<(), With<WebviewSource>>,
    mut last_open: Local<Option<Instant>>,
    receiver: NonSend<MessageLoopWorkingReceiver>,
    mut timer: Local<Option<MessageLoopTimer>>,
    mut max_delay_timer: Local<MessageLoopWorkingMaxDelayTimer>,
    mut last_execution: Local<Option<std::time::Instant>>,
) {
    while let Ok(t) = receiver.try_recv() {
        timer.replace(t);
    }
    if !has_work(
        // A webview counts before its browser is there: on a profile, CEF makes the context it
        // needs in its turns.
        webviews.iter().len() + browsers.live_browser_count(),
        &mut last_open,
        Instant::now(),
    ) {
        return;
    }
    let should_execute =
        timer.as_ref().map(|t| t.is_finished()).unwrap_or(false) || max_delay_timer.is_finished();
    if should_execute {
        // Enforce a minimum interval between executions to prevent
        // delay_ms=0 requests from causing excessive pump calls.
        const MIN_PUMP_INTERVAL: std::time::Duration = std::time::Duration::from_millis(4);
        let now = std::time::Instant::now();
        if let Some(last) = *last_execution
            && now.duration_since(last) < MIN_PUMP_INTERVAL
        {
            return;
        }
        *last_execution = Some(now);
        cef::do_message_loop_work();
        *max_delay_timer = MessageLoopWorkingMaxDelayTimer::default();
        timer.take();
    }
}

/// Closes every browser, waits up to 3 s for CEF to report them closed, releases bevy_cef's CEF
/// references and shuts CEF down, all within the exiting frame.
///
/// Browsers still open at the time limit are logged with `warn!`, and the shutdown continues.
fn shutdown_cef_on_exit(mut browsers: NonSendMut<Browsers>, mut commands: Commands) {
    const SHUTDOWN_TIME_LIMIT: Duration = Duration::from_secs(3);
    const PUMP_INTERVAL: Duration = Duration::from_millis(5);

    browsers.close_all();
    let deadline = Instant::now() + SHUTDOWN_TIME_LIMIT;
    while browsers.live_browser_count() > 0 {
        if Instant::now() >= deadline {
            warn!(
                "bevy_cef: {} browser(s) still open after {SHUTDOWN_TIME_LIMIT:?}; shutting CEF down anyway",
                browsers.live_browser_count()
            );
            break;
        }
        cef::do_message_loop_work();
        std::thread::sleep(PUMP_INTERVAL);
    }
    browsers.release_all();
    shutdown();
    commands.insert_resource(CefShutDown);
}

#[allow(clippy::needless_doctest_main)]
/// On non-macOS platforms, this detects if the current process is a CEF subprocess
/// (renderer, GPU, utility) and exits immediately if so.
///
/// When no separate render process binary is installed, CEF re-launches the main
/// executable as a subprocess. Call this function at the very beginning of `main()`
/// — **before** any Bevy initialization — so that subprocess instances exit
/// immediately without creating a visible window.
///
/// ```no_run
/// fn main() {
///     bevy_cef::prelude::early_exit_if_subprocess();
///     // ... Bevy App setup ...
/// }
/// ```
///
/// If a dedicated render process binary (`bevy_cef_render_process`) is installed
/// next to your executable, this function is unnecessary because CEF will launch
/// that binary instead of re-using the main executable.
///
/// On macOS this function is not available; macOS always uses a separate render
/// process binary.
#[cfg(not(target_os = "macos"))]
pub fn early_exit_if_subprocess() {
    let _ = api_hash(sys::CEF_API_VERSION_LAST, 0);
    let args = Args::new();
    let mut app = RenderProcessAppBuilder::build();
    let ret = execute_process(
        Some(args.as_main_args()),
        Some(&mut app),
        std::ptr::null_mut(),
    );
    if ret >= 0 {
        std::process::exit(ret);
    }
    // The browser process: still single-threaded here, so the environment may be written.
    #[cfg(target_os = "linux")]
    if let Some((name, value)) = keep_cgroup_env(|name| std::env::var_os(name)) {
        // SAFETY: no other thread exists yet (this runs first in `main`, before the app is built).
        unsafe { std::env::set_var(name, value) };
    }
}

/// What keeps the browser process in the cgroup it was started in, if anything is missing.
///
/// Chromium registers with the xdg desktop portal by asking systemd, over the session bus, for a
/// transient scope (`app-<name>-<pid>.scope`) and moving the browser process into it: with CEF in
/// process, that is the whole app, which leaves the cgroup it was started in (a memory cap, a
/// job's CPU accounting: zero's guarded runs lost both, #847). Chromium skips that only when it
/// believes it is in a sandbox that names the app itself (components/dbus/xdg/systemd.cc
/// `SetSystemdScopeUnitNameForXdgPortal`, `base::nix::GetAppSandbox`): a Flatpak, or a Snap,
/// which this CEF (156) reads from a non-empty `SNAP` alone; newer Chromium wants `SNAP_NAME`
/// too. There is no switch or feature for it. So the browser process gets a `SNAP` naming no
/// directory: GLib, which also reads `SNAP`, takes a snap only where `$SNAP/meta/snap.yaml`
/// exists, so nothing else in the process changes its mind. Price: the portal does not get the
/// app's name from a systemd unit (nothing here asks the portal for anything that needs it), and
/// every process the app starts inherits the variable. A caller's own `SNAP` is left alone.
#[cfg(target_os = "linux")]
fn keep_cgroup_env(
    get: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Option<(&'static str, &'static str)> {
    get(KEEP_CGROUP.0)
        .is_none_or(|v| v.is_empty())
        .then_some(KEEP_CGROUP)
}

/// The variable [`keep_cgroup_env`] sets, and its value: a path that is no snap.
#[cfg(target_os = "linux")]
const KEEP_CGROUP: (&str, &str) = ("SNAP", "/nonexistent/bevy_cef-not-a-snap");

#[cfg(all(test, target_os = "linux"))]
mod keep_cgroup_tests {
    use super::*;

    #[test]
    fn the_browser_process_is_marked_so_chromium_leaves_its_cgroup_alone() {
        assert_eq!(keep_cgroup_env(|_| None), Some(KEEP_CGROUP));
        assert_eq!(keep_cgroup_env(|_| Some("".into())), Some(KEEP_CGROUP));
        assert_eq!(keep_cgroup_env(|_| Some("/snap/app/1".into())), None);
        // No snap's metadata where it points, so GLib does not take the app for a snap.
        assert!(
            !std::path::Path::new(KEEP_CGROUP.1)
                .join("meta/snap.yaml")
                .exists()
        );
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use core::sync::atomic::AtomicBool;
    use objc::runtime::{Class, Object, Sel};
    use objc::{sel, sel_impl};
    use std::os::raw::c_char;
    use std::os::raw::c_void;
    use std::sync::atomic::Ordering;

    unsafe extern "C" {
        fn class_addMethod(
            cls: *const Class,
            name: Sel,
            imp: *const c_void,
            types: *const c_char,
        ) -> bool;
    }

    #[cfg(feature = "debug")]
    use bevy::prelude::{AppExit, MessageWriter, info};

    #[cfg(feature = "debug")]
    use objc::runtime::Method;

    #[cfg(feature = "debug")]
    unsafe extern "C" {
        fn class_getInstanceMethod(cls: *const Class, sel: Sel) -> *mut Method;
        fn method_exchangeImplementations(m1: *mut Method, m2: *mut Method);
    }

    static IS_HANDLING_SEND_EVENT: AtomicBool = AtomicBool::new(false);

    #[cfg(feature = "debug")]
    static TERMINATE_REQUESTED: AtomicBool = AtomicBool::new(false);

    extern "C" fn is_handling_send_event(_: &Object, _: Sel) -> bool {
        IS_HANDLING_SEND_EVENT.load(Ordering::Relaxed)
    }

    extern "C" fn set_handling_send_event(_: &Object, _: Sel, flag: bool) {
        IS_HANDLING_SEND_EVENT.swap(flag, Ordering::Relaxed);
    }

    #[cfg(feature = "debug")]
    extern "C" fn swizzled_terminate(_: &Object, _: Sel, _sender: *mut Object) {
        // Intentionally does NOT call the original terminate:.
        // Calling it would post NSApplicationWillTerminateNotification and
        // re-trigger the winit `applicationWillTerminate:` panic.
        TERMINATE_REQUESTED.store(true, Ordering::Relaxed);
    }

    #[cfg(feature = "debug")]
    fn install_terminate_swizzle() {
        unsafe {
            let cls = Class::get("NSApplication").expect("NSApplication class not found");

            let placeholder_sel = sel!(cef_swizzled_terminate:);
            let added = class_addMethod(
                cls as *const _,
                placeholder_sel,
                swizzled_terminate as *const c_void,
                c"v@:@".as_ptr() as *const c_char,
            );
            assert!(
                added,
                "Failed to add cef_swizzled_terminate: to NSApplication"
            );

            let terminate_method = class_getInstanceMethod(cls as *const _, sel!(terminate:));
            assert!(
                !terminate_method.is_null(),
                "terminate: method not found on NSApplication"
            );
            let swizzled_method = class_getInstanceMethod(cls as *const _, placeholder_sel);
            assert!(
                !swizzled_method.is_null(),
                "cef_swizzled_terminate: method not found after class_addMethod"
            );

            method_exchangeImplementations(terminate_method, swizzled_method);
        }
    }

    pub fn install_cef_app_protocol() {
        unsafe {
            let cls = Class::get("NSApplication").expect("NSApplication class not found");
            let sel_name = sel!(isHandlingSendEvent);
            let success = class_addMethod(
                cls as *const _,
                sel_name,
                is_handling_send_event as *const c_void,
                c"c@:".as_ptr() as *const c_char,
            );
            assert!(
                success,
                "Failed to add isHandlingSendEvent to NSApplication"
            );

            let sel_set = sel!(setHandlingSendEvent:);
            let success2 = class_addMethod(
                cls as *const _,
                sel_set,
                set_handling_send_event as *const c_void,
                c"v@:c".as_ptr() as *const c_char,
            );
            assert!(
                success2,
                "Failed to add setHandlingSendEvent: to NSApplication"
            );

            #[cfg(feature = "debug")]
            install_terminate_swizzle();
        }
    }

    /// `swap(false, Relaxed)` atomically reads-and-clears the flag, so AppExit
    /// is emitted exactly once even if this system runs again before shutdown
    /// completes.
    #[cfg(feature = "debug")]
    pub(super) fn observe_terminate_request(mut writer: MessageWriter<AppExit>) {
        if TERMINATE_REQUESTED.swap(false, Ordering::Relaxed) {
            info!("Termination intercepted, requesting AppExit");
            writer.write(AppExit::from_code(130));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::JsEmitEventPlugin;

    /// CEF gets its turns while a browser is open and a while after the start and the last one's
    /// close, none after that, and again the moment one is open.
    #[test]
    fn cef_rests_while_no_browser_is_open() {
        let start = Instant::now();
        let at = |s: u64| start + Duration::from_secs(s);
        let mut last_open = None;
        assert!(has_work(0, &mut last_open, at(0)), "the start winds down");
        assert!(has_work(0, &mut last_open, at(9)));
        assert!(!has_work(0, &mut last_open, at(10)));
        assert!(!has_work(0, &mut last_open, at(500)));
        assert!(has_work(1, &mut last_open, at(501)));
        assert!(has_work(1, &mut last_open, at(900)));
        assert!(has_work(0, &mut last_open, at(909)), "a close winds down");
        assert!(!has_work(0, &mut last_open, at(910)));
    }

    /// Asserts that whatever CEF's initialize puts on SIGTERM, SIGINT and SIGHUP is undone: each
    /// signal's disposition after it is the one before it, also when it unwinds, and a signal
    /// that comes while it runs is delivered to the app's handler once it is back.
    ///
    /// Case: a stand-in for initialize that installs a handler on each, as Chromium's shutdown
    /// detector does (it ended a SIGTERM'd game with status 0), then one that also panics, then
    /// one that raises SIGHUP after taking it. One test, since the dispositions are the whole
    /// test binary's: no other test here touches them.
    #[cfg(target_os = "linux")]
    #[test]
    fn initialize_leaves_the_apps_signals_as_it_had_them() {
        extern "C" fn chromiums(_: libc::c_int) {}
        let chromiums = chromiums as *const () as libc::sighandler_t;
        let handler = |signal| unsafe {
            let mut now: libc::sigaction = std::mem::zeroed();
            libc::sigaction(signal, std::ptr::null(), &mut now);
            now.sa_sigaction
        };
        let take = || {
            for signal in APP_SIGNALS {
                unsafe {
                    let mut taken: libc::sigaction = std::mem::zeroed();
                    taken.sa_sigaction = chromiums;
                    libc::sigaction(signal, &taken, std::ptr::null_mut());
                }
            }
            APP_SIGNALS.map(handler)
        };
        let before = APP_SIGNALS.map(handler);
        let installed = keeping_app_signals(take);
        let after = APP_SIGNALS.map(handler);
        let unwound = std::panic::catch_unwind(|| {
            keeping_app_signals(|| {
                take();
                panic!("a callback during initialize");
            })
        });
        let after_unwinding = APP_SIGNALS.map(handler);
        assert_eq!(installed, [chromiums; 3]);
        assert_eq!(after, before);
        assert!(unwound.is_err());
        assert_eq!(after_unwinding, before);

        static APPS: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
        extern "C" fn apps(signal: libc::c_int) {
            APPS.store(signal, std::sync::atomic::Ordering::Relaxed);
        }
        let mut was: libc::sigaction = unsafe { std::mem::zeroed() };
        unsafe {
            let mut app: libc::sigaction = std::mem::zeroed();
            app.sa_sigaction = apps as *const () as libc::sighandler_t;
            libc::sigaction(libc::SIGHUP, &app, &mut was);
        }
        let during = keeping_app_signals(|| {
            take();
            unsafe { libc::raise(libc::SIGHUP) };
            APPS.load(std::sync::atomic::Ordering::Relaxed)
        });
        let delivered = APPS.load(std::sync::atomic::Ordering::Relaxed);
        unsafe { libc::sigaction(libc::SIGHUP, &was, std::ptr::null_mut()) };
        assert_eq!(during, 0, "held back while initialize runs");
        assert_eq!(
            delivered,
            libc::SIGHUP,
            "delivered to the app's handler, not Chromium's"
        );
    }

    /// Asserts that only an `Initialize` failure with exit code 21 or 24 reports the root as in
    /// use, and every other error does not.
    ///
    /// Case: a second process starts against a root cache directory that the first process
    /// already holds, and CEF exits initialization with its profile-in-use or
    /// process-notified code.
    #[test]
    fn root_in_use_covers_codes_21_and_24() {
        assert!(CefStartupError::Initialize { exit_code: 21 }.is_root_in_use());
        assert!(CefStartupError::Initialize { exit_code: 24 }.is_root_in_use());
        assert!(!CefStartupError::Initialize { exit_code: 1 }.is_root_in_use());
        assert!(!CefStartupError::LibraryLoad.is_root_in_use());
        assert!(
            !CefStartupError::RootCacheDir {
                path: "p".into(),
                error: "e".into(),
            }
            .is_root_in_use()
        );
    }

    /// Asserts that a failed startup publishes `CefStatus::Failed`, registers no CEF-backed
    /// state, and lets the app keep updating.
    ///
    /// Case: an app that also added `JsEmitEventPlugin` starts while another process holds the
    /// root cache directory, so `cef_initialize` returned 0.
    #[test]
    fn a_failed_start_adds_no_cef_systems() {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        add_failed_startup(
            &mut app,
            CefStartupError::Initialize { exit_code: 21 },
            Some("root".into()),
        );
        app.add_plugins(JsEmitEventPlugin::<serde_json::Value>::default());

        assert!(matches!(
            app.world().resource::<CefStatus>(),
            CefStatus::Failed(_)
        ));
        assert!(!app.world().contains_non_send::<Browsers>());
        app.update();
    }

    /// Asserts that after a failed start, a Startup system written like the examples can still
    /// take the webview material assets and the keyboard filter, so `update` does not panic.
    ///
    /// Case: an app with `AssetPlugin` whose setup system spawns a webview mesh with
    /// `ResMut<Assets<WebviewExtendStandardMaterial>>` runs while another process holds the root
    /// cache directory.
    #[test]
    fn a_failed_start_keeps_example_startup_systems_running() {
        fn setup(
            _filter: Res<CefKeyboardFilter>,
            _interval: Res<BeginFrameInterval>,
            _marker: NonSend<RunOnMainThread>,
        ) {
        }

        let mut app = App::new();
        app.add_plugins((MinimalPlugins, AssetPlugin::default()));
        add_failed_startup(
            &mut app,
            CefStartupError::Initialize { exit_code: 21 },
            None,
        );
        app.add_systems(Startup, setup);

        app.update();
    }

    /// Asserts that after a failed start, a system reading both paint messages runs.
    ///
    /// Case: an app counts `WebviewPainted` and (on Linux) `WebviewGpuPainted` frames while
    /// another process holds the root cache directory, so the image plugin never ran.
    #[test]
    fn a_failed_start_registers_the_paint_messages() {
        fn count(mut painted: MessageReader<WebviewPainted>) {
            painted.read().count();
        }
        #[cfg(target_os = "linux")]
        fn count_gpu(mut painted: MessageReader<crate::prelude::WebviewGpuPainted>) {
            painted.read().count();
        }

        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        add_failed_startup(
            &mut app,
            CefStartupError::Initialize { exit_code: 24 },
            None,
        );
        app.add_systems(Update, count);
        #[cfg(target_os = "linux")]
        app.add_systems(Update, count_gpu);

        app.update();
    }

    /// Asserts that a system registered with `register_on_app_exit` runs in the same update in
    /// which a `Last` system writes `AppExit`.
    ///
    /// Case: the user closes the last window, so Bevy's `exit_on_all_closed` writes
    /// `AppExit::Success` from `Last`, and the winit runner exits without another frame.
    #[test]
    fn an_app_exit_written_in_last_reaches_the_exit_system() {
        #[derive(Resource, Default)]
        struct ExitSystemRan(bool);

        fn mark_ran(mut ran: ResMut<ExitSystemRan>) {
            ran.0 = true;
        }

        fn write_exit(mut exit: MessageWriter<AppExit>) {
            exit.write(AppExit::Success);
        }

        let mut app = App::new();
        app.init_resource::<ExitSystemRan>()
            .add_systems(Last, write_exit);
        register_on_app_exit(&mut app, mark_ran);

        app.update();

        assert!(app.world().resource::<ExitSystemRan>().0);
    }
}
