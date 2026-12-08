//! Update checks against the latest GitHub release (`latest.json`, see tauri.conf.json).
//!
//! Checks quietly shortly after launch, then every few hours, and again when Settings comes to
//! the front after a while. A found update is remembered: Settings shows an "Update" button and
//! the tray item becomes "Install Update…", both of which install it in one click. The
//! background check also asks once per version in a dialog. "Check for Updates…" checks on
//! demand and also reports "up to date" and errors. Installing restarts into the new version.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use tauri::{AppHandle, Emitter};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
use tauri_plugin_updater::{Update, UpdaterExt};

const FIRST_CHECK_DELAY: Duration = Duration::from_secs(10);
const CHECK_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
/// Settings coming to the front re-checks when the last check is older than this.
const STALE_AFTER: Duration = Duration::from_secs(60 * 60);
/// Tells pages a new version is available (payload: the version).
const EVENT_AVAILABLE: &str = "update:available";

/// Set while a check, prompt or download is in progress, so two never overlap.
static BUSY: AtomicBool = AtomicBool::new(false);
static STATE: Mutex<State> = Mutex::new(State {
    pending: None,
    prompted: None,
    last_check: None,
});

struct State {
    /// The newest version found and not installed yet.
    pending: Option<Update>,
    /// Version the background check already asked about, so it asks only once.
    prompted: Option<String>,
    last_check: Option<Instant>,
}

fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    /// Scheduled: asks once per version, stays silent otherwise.
    Background,
    /// Settings came to the front: only updates the button.
    Quiet,
    /// The user asked: reports every outcome.
    Manual,
}

/// Starts the scheduled checks. Skipped in debug builds so development runs never prompt.
pub fn start(app: &AppHandle) {
    if cfg!(debug_assertions) {
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(FIRST_CHECK_DELAY).await;
        loop {
            check(&app, Mode::Background).await;
            tokio::time::sleep(CHECK_INTERVAL).await;
        }
    });
}

/// Checks on demand and tells the user the outcome either way.
pub fn check_now(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move { check(&app, Mode::Manual).await });
}

/// The version waiting to be installed, if any. Starts a quiet check when the last one is old.
pub fn pending_version(app: &AppHandle) -> Option<String> {
    let (version, stale) = {
        let s = state();
        let stale = s.last_check.is_none_or(|t| t.elapsed() > STALE_AFTER);
        (s.pending.as_ref().map(|u| u.version.clone()), stale)
    };
    if stale && !cfg!(debug_assertions) {
        let app = app.clone();
        tauri::async_runtime::spawn(async move { check(&app, Mode::Quiet).await });
    }
    version
}

/// Tray item: installs the found update, or checks when there is none.
pub fn on_menu(app: &AppHandle) {
    if state().pending.is_none() {
        return check_now(app);
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        if let Err(err) = install_pending(&app).await {
            message(&app, MessageDialogKind::Error, "Couldn’t Update", err).await;
        }
    });
}

/// Downloads and installs the found update, then restarts. Returns only on failure.
pub async fn install_pending(app: &AppHandle) -> Result<(), String> {
    let update = state()
        .pending
        .clone()
        .ok_or("No update is available")?;
    if BUSY.swap(true, Ordering::SeqCst) {
        return Err("An update check is already running. Try again in a moment.".into());
    }
    let result = install(app, update).await;
    BUSY.store(false, Ordering::SeqCst);
    result.map_err(|err| {
        log::warn!("update install failed: {err}");
        format!("{err}. Check your internet connection and try again.")
    })
}

async fn check(app: &AppHandle, mode: Mode) {
    if BUSY.swap(true, Ordering::SeqCst) {
        return;
    }
    if let Err(err) = run(app, mode).await {
        log::warn!("update check failed: {err}");
        if mode == Mode::Manual {
            message(
                app,
                MessageDialogKind::Error,
                "Couldn’t Check for Updates",
                format!("{err}\n\nCheck your internet connection and try again."),
            )
            .await;
        }
    }
    BUSY.store(false, Ordering::SeqCst);
}

async fn run(app: &AppHandle, mode: Mode) -> tauri_plugin_updater::Result<()> {
    let found = app.updater()?.check().await?;
    state().last_check = Some(Instant::now());
    let Some(update) = found else {
        log::info!("no update available");
        state().pending = None;
        if mode == Mode::Manual {
            let version = app.package_info().version.to_string();
            message(
                app,
                MessageDialogKind::Info,
                "You’re Up to Date",
                format!("InstantShot {version} is the latest version."),
            )
            .await;
        }
        return Ok(());
    };

    log::info!("update available: {}", update.version);
    let ask = {
        let mut s = state();
        s.pending = Some(update.clone());
        let first = s.prompted.as_deref() != Some(update.version.as_str());
        match mode {
            Mode::Manual => true,
            Mode::Background if first => {
                s.prompted = Some(update.version.clone());
                true
            }
            _ => false,
        }
    };
    let _ = app.emit(EVENT_AVAILABLE, update.version.clone());
    crate::tray::show_update(app, &update.version);
    if !ask {
        return Ok(());
    }

    let notes = update
        .body
        .as_deref()
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .map(|b| format!("\n\n{b}"))
        .unwrap_or_default();
    let text = format!(
        "InstantShot {} is available. You have {}.{notes}",
        update.version, update.current_version
    );
    let dialog = app
        .dialog()
        .message(text)
        .title("Update Available")
        .kind(MessageDialogKind::Info)
        .buttons(MessageDialogButtons::OkCancelCustom(
            "Install and Restart".into(),
            "Later".into(),
        ));
    let accepted = tauri::async_runtime::spawn_blocking(move || dialog.blocking_show())
        .await
        .unwrap_or(false);
    if accepted {
        install(app, update).await?;
    }
    Ok(())
}

async fn install(app: &AppHandle, update: Update) -> tauri_plugin_updater::Result<()> {
    update.download_and_install(|_, _| {}, || {}).await?;
    log::info!("update installed; restarting");
    // On Windows the installer has already closed the app; this only runs on macOS.
    app.restart();
}

async fn message(app: &AppHandle, kind: MessageDialogKind, title: &str, text: String) {
    let dialog = app.dialog().message(text).title(title).kind(kind);
    let _ = tauri::async_runtime::spawn_blocking(move || dialog.blocking_show()).await;
}
