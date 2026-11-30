#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod assistant;
mod bluetooth;
mod clock;
mod config_watch;
mod context_menu;
mod dictation;
mod converter;
mod file_drop;
mod icon;
mod last_music;
mod learn;
mod lens;
mod lyrics;
mod island_window;
mod logging;
mod night_light;
mod occlusion;
mod onyx_drop;
mod paths;
mod restart;
mod settings;
mod source_icon;
mod spotify;
mod gmail;
mod sysstats;
mod tasks;
mod tray;

use std::process::ExitCode;
use std::sync::{Arc, RwLock};

use islet_core::Config;
use paths::Paths;
use windows::core::w;
use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, HANDLE};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};

fn main() -> ExitCode {
    if let Err(error) = restart::wait_for_previous_instance() {
        eprintln!("could not restart Islet: {error}");
        return ExitCode::FAILURE;
    }
    let paths = Paths::discover();
    let _log_guard = match logging::init(&paths.log_dir) {
        Ok(guard) => guard,
        Err(error) => {
            eprintln!("could not initialize Islet logging: {error}");
            return ExitCode::FAILURE;
        }
    };

    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        config = %paths.config_file.display(),
        data = %paths.data_dir.display(),
        models = %paths.model_dir.display(),
        "Islet starting"
    );

    match run(paths) {
        Ok(()) => {
            tracing::info!("Islet stopped");
            ExitCode::SUCCESS
        }
        Err(error) => {
            tracing::error!(%error, "Islet stopped with an error");
            ExitCode::FAILURE
        }
    }
}

fn run(paths: Paths) -> Result<(), Box<dyn std::error::Error>> {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    // "Send to iPhone" in File Explorer starts Onyx with `--drop <file>`:
    // the running island takes the files.
    let dropped = onyx_drop::paths_from_args();
    let Some(_instance) = acquire_single_instance()? else {
        if !dropped.is_empty() && !onyx_drop::hand_to_island(&dropped, std::time::Duration::from_secs(10)) {
            tracing::warn!("Onyx Drop: the running island did not take the files");
        }
        tracing::info!("another Islet instance is already running; exiting");
        return Ok(());
    };
    if !dropped.is_empty() {
        // Onyx was not running: it starts, then takes them itself.
        std::thread::spawn(move || {
            onyx_drop::hand_to_island(&dropped, std::time::Duration::from_secs(30));
        });
    }

    std::fs::create_dir_all(&paths.config_dir)?;
    std::fs::create_dir_all(&paths.data_dir)?;

    let existed = paths.config_file.exists();
    let config = match Config::load(&paths.config_file) {
        Ok(config) => config,
        Err(error) => {
            tracing::error!(
                path = %paths.config_file.display(),
                %error,
                "config could not be read; using defaults without overwriting the file"
            );
            Config::default()
        }
    };

    if !existed {
        config.save_atomic(&paths.config_file)?;
        tracing::info!(path = %paths.config_file.display(), "wrote default config");
    }
    if !config.general.onboarded {
        // First run: the welcome tour, once the startup animation has played.
        std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_millis(3_200));
            settings::open_onboarding();
        });
    }

    let shared = Arc::new(RwLock::new(config));
    let mut demo = false;
    let mut demo_state = None;
    // Not `args()`: a dropped file's path need not be valid Unicode.
    for arg in std::env::args_os().skip(1) {
        let arg = arg.to_string_lossy();
        if arg == "--demo" {
            demo = true;
        } else if let Some(value) = arg.strip_prefix("--demo-state=") {
            match value.parse::<usize>() {
                Ok(step) => demo_state = Some(step % island_window::DEMO_STATES),
                Err(_) => eprintln!("ignoring invalid --demo-state value: {value}"),
            }
        }
    }
    tray::run(paths.config_file, shared, demo, demo_state)
}

/// Holds the per-session singleton mutex for the lifetime of the process.
struct InstanceGuard(HANDLE);

impl Drop for InstanceGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn acquire_single_instance() -> Result<Option<InstanceGuard>, windows::core::Error> {
    // Local\ scopes the name to the current logon session, so two users can
    // each run their own Islet.
    let handle = unsafe { CreateMutexW(None, true, w!("Local\\Islet.Singleton"))? };
    if unsafe { windows::Win32::Foundation::GetLastError() } == ERROR_ALREADY_EXISTS {
        unsafe {
            let _ = CloseHandle(handle);
        }
        Ok(None)
    } else {
        Ok(Some(InstanceGuard(handle)))
    }
}
