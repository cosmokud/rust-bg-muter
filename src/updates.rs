//! The one thing in this app that asks the network a question: whether a newer
//! release than the one running has been published, and — where one has — the
//! installer for it, fetched when the click that puts it on (or the silent
//! auto-update switch) asks for it.
//!
//! Ported from `rust-hover-preview`'s updater, kept to the same contract:
//!
//! * **Three moments ask.** The app's own start, every right-click that opens the
//!   tray menu, and the tray loop's own tick (`main.rs` calls `request_check` each
//!   turn). All three answer to one period — `config.json`'s `update_check_hours`,
//!   read every time a check is due — so asking at three moments is one check per
//!   period however often any of them comes round (see `check_interval` and
//!   `due_for_check`). The check runs on a thread of its own and the tray's
//!   `Update Available (vX.Y.Z)` row reports what the last one found.
//! * **Two switches, in `config.json` and on the tray menu.**
//!   `check_for_updates` (on by default) is whether any check happens at all.
//!   `silent_auto_update` (off by default) is what a check does with its answer:
//!   the same fetch and the same silent installer the `Auto` answer runs, with
//!   nothing said at all.
//! * **The click is a question with three answers.** `Auto` installs, `Manual`
//!   opens the release page in the user's own browser, `Cancel` does nothing.
//! * **A silent install waits for the app to be idle.** For this app the only
//!   window is the settings window, so `the_app_is_idle` is "the settings window is
//!   not alive" (plus no update prompt of ours on screen). A check that found an
//!   update while the settings window was open leaves the install *owed*
//!   (`AWAITING_INSTALL`), and the tray loop's tick takes it the moment the window
//!   is gone (`settle_the_owed_install`). Nothing of the user's is ever closed by
//!   it.
//! * **The app leaves before the installer runs.** The fetched installer is staged
//!   in a static (`PENDING_INSTALLER`) and `EXIT_REQUESTED` is raised; `main`
//!   finishes its normal shutdown (tray loop ends, muting thread joins and restores
//!   the mixer's initial mute state) and only then starts the installer with
//!   `/S /R` — the installer's own silent switch and the one that starts the app
//!   again. That ordering is deliberate: the NSIS installer terminates a running
//!   copy, and running it first would skip the mixer-state restore this app's
//!   shutdown path guarantees.
//!
//! What is trusted is this repository's own releases. Both addresses are this
//! repository's own — the newest release, for the version, and the release that
//! version names, for its installer — and both are over HTTPS under the machine's
//! own certificate store and proxy settings, WinHTTP, so nothing is bundled for
//! either. An installer that arrives is checked against the length the response
//! promised, a minimum size, and the two bytes every Windows executable opens
//! with, before it is staged to run.

use crate::config::Config;
use parking_lot::RwLock;
use std::ffi::c_void;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Networking::WinHttp::{
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable,
    WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest,
    WinHttpSetTimeouts, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_FLAG_SECURE,
    WINHTTP_QUERY_CONTENT_LENGTH, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_FLAG_NUMBER64,
    WINHTTP_QUERY_STATUS_CODE,
};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, FindWindowW, GetDlgItem, MessageBoxW, SetWindowTextW, SetWindowsHookExW,
    UnhookWindowsHookEx, HCBT_ACTIVATE, IDNO, IDYES, MB_ICONINFORMATION, MB_ICONWARNING, MB_OK,
    MB_SETFOREGROUND, MB_YESNOCANCEL, WH_CBT,
};

/// Where this app's releases are published, and the two files a check asks for.
/// They are the releases' *own* assets rather than a query against the releases
/// API: the version is read at `releases/latest/download`, GitHub's stable
/// address for an asset of the newest release, and the installer is asked for in
/// the release that version names — by the tag it is published under, and by the
/// name the packager gave the file there — so the check is two addresses built
/// here, the answers are files the releases already carry, and nothing has to
/// parse a response format or count against an API rate limit.
const RELEASE_HOST: &str = "github.com";
const LATEST_PATH: &str = "/cosmokud/rust-bg-muter/releases/latest/download";
const RELEASE_PATH: &str = "/cosmokud/rust-bg-muter/releases/download";
/// The version asset the deploy workflows write beside the installer. The
/// release-side name is asserted against this constant in `test-deploy.yml`, so
/// a rename on either side is a failed run rather than an update nobody is
/// offered.
const VERSION_ASSET: &str = "version.txt";

/// The page a `Manual` answer opens: the release the version is read from, which
/// is the update the row is offering — `latest` without the asset path the
/// version is read at. It is the one address here that is handed to something
/// other than this app's own request, and the only one that is opened rather than
/// fetched: the browser the user already has, and nothing of this app runs on the
/// way.
const LATEST_PAGE: &str = "/cosmokud/rust-bg-muter/releases/latest";

/// What the installer is called where it is fetched to, which is this app's own
/// name for it: the file it was fetched from is named for the version it carries,
/// and nothing outside this app reads the name it is written under.
const INSTALLER_FILE: &str = "rust-bg-muter-setup.exe";

/// What this app calls itself on the wire. GitHub answers a request without one
/// with a refusal, and a version in it is what tells a release page's own
/// statistics apart from a browser's.
const USER_AGENT: &str = concat!("RustBackgroundMuter/", env!("CARGO_PKG_VERSION"));

/// Nothing smaller than this is this app's installer — the installer published
/// for v0.1.2 is ~2 MB — so a truncated download is refused rather than run.
const MIN_INSTALLER_BYTES: u64 = 256 * 1024;

const READ_CHUNK_BYTES: u32 = 64 * 1024;

/// The caption every dialog of this app carries in the update prompt.
const CAPTION: &str = crate::tray::APP_NAME;

/// The config the updater reads its switches and period from, set once by `main`
/// before the tray loop starts. `None` in unit tests that never call `init`: those
/// read the defaults instead of reaching for a config file.
static CONFIG: OnceLock<Arc<RwLock<Config>>> = OnceLock::new();

/// Hand the updater the config the rest of the app shares, so the switches the
/// tray rows flip are read without a second copy.
pub fn init(config: Arc<RwLock<Config>>) {
    let _ = CONFIG.set(config);
}

/// Reads one field from the shared config, falling back to the default when no
/// config was handed in (unit tests) so the updater never reaches for a real file.
fn config_or_default<T>(read: impl FnOnce(&Config) -> T, default: T) -> T {
    match CONFIG.get() {
        Some(config) => read(&config.read()),
        None => default,
    }
}

fn check_for_updates_enabled() -> bool {
    config_or_default(
        |config| config.check_for_updates,
        crate::config::DEFAULT_CHECK_FOR_UPDATES,
    )
}

fn silent_auto_update_enabled() -> bool {
    config_or_default(
        |config| config.silent_auto_update,
        crate::config::DEFAULT_SILENT_AUTO_UPDATE,
    )
}

/// How long the checks wait between two of them: the `config.json` value in
/// hours, read every time the question is asked so a hand edit — or a toggle —
/// reaches the next check rather than the next run (see `due_for_check`). A
/// config that cannot be read is the default period rather than no check at all.
fn check_interval() -> Duration {
    let hours = config_or_default(
        |config| config.update_check_hours,
        crate::config::DEFAULT_UPDATE_CHECK_HOURS,
    );

    Duration::from_secs(hours.saturating_mul(60 * 60))
}

/// The version of the newest release, where it is newer than the one running:
/// what the menu row is built from, and the whole of what a check keeps. Nothing
/// is fetched for it — the installer is the click's (or the silent switch's)
/// business — so this is a version on offer rather than an update waiting to be
/// put on.
static OFFER: LazyLock<Mutex<Option<String>>> = LazyLock::new(|| Mutex::new(None));

/// When this run last made a check, which is the whole of what the interval is
/// counted from — the interval being `check_interval`, the file's own hours. It
/// goes with the run that made it: a run that has just started has asked nothing
/// yet, and what some earlier run found is no reason for this one to wait a
/// moment before asking.
static LAST_CHECK: LazyLock<Mutex<Option<Instant>>> = LazyLock::new(|| Mutex::new(None));

/// Whether a check is running, so that the tray loop's frequent request (it asks
/// on every tick, the menu asks on every opening) does not start two of them.
static CHECKING: AtomicBool = AtomicBool::new(false);

/// Whether a check found an update the app is owed an install of: one that came
/// back while the settings window was open, and one the switch was turned on
/// over. It is taken by the tray loop's tick through `settle_the_owed_install`.
static AWAITING_INSTALL: AtomicBool = AtomicBool::new(false);

/// Whether an installer is being fetched (or has been staged and the app is
/// leaving to run it), so that two checks finding the same update do not fetch it
/// twice: a megabyte download started twice is two installers, and the second
/// would replace the app the first has just restarted.
static INSTALLING: AtomicBool = AtomicBool::new(false);

/// Whether one of the update prompt's message boxes is on screen. A message box
/// runs its own modal loop on the calling thread and is not a window of
/// `settings_dialog`'s, so the idle gate has to be told about it separately: an
/// install that landed while the question was open would close the very dialog
/// the user was reading.
static ASKING: AtomicBool = AtomicBool::new(false);

/// Whether the app should leave so a staged installer can replace it. Raised by
/// the click's `Auto` answer and by a silent install once the installer is
/// staged; read by the tray loop, which then ends normally and leaves the actual
/// `run_pending_installer` call to `main` after its shutdown cleanup.
static EXIT_REQUESTED: AtomicBool = AtomicBool::new(false);

/// The fetched, verified installer waiting for the app to leave (see
/// `EXIT_REQUESTED`). Taken exactly once by `run_pending_installer`.
static PENDING_INSTALLER: LazyLock<Mutex<Option<PathBuf>>> = LazyLock::new(|| Mutex::new(None));

/// Ask for a check, without waiting for one, from any of the three moments that
/// ask: the run's start, an opening of the tray menu, and the tray loop's tick.
///
/// Nothing is asked where the checks are switched off: the tray's `Check for
/// Updates` row is the switch, and a run that has been told not to ask does not
/// start the thread at all. Nothing is asked either while the period since the
/// last check has not passed, so a caller may call this as often as it likes.
pub fn request_check() {
    if !check_for_updates_enabled() || !due_for_check() {
        return;
    }

    if CHECKING.swap(true, Ordering::SeqCst) {
        return;
    }

    std::thread::spawn(|| {
        check();
        CHECKING.store(false, Ordering::SeqCst);
    });
}

/// Everything a silent install would close, read as one answer: whether the app
/// is idle enough that putting on what a check found costs the user nothing.
///
/// For this app the readings are the settings window — its only window — the
/// update prompt itself, and any Win32 menu that is up (the tray's own menu is one
/// of those; see `a_menu_is_open`): a silent install ends the process, so a settings
/// window that is alive must not be taken away under the user, the question the
/// user is reading must not vanish mid-sentence, and a menu row must not be pulled
/// out from under a click.
pub fn the_app_is_idle() -> bool {
    idle_with(
        crate::settings_dialog::is_open(),
        ASKING.load(Ordering::Acquire),
        a_menu_is_open(),
    )
}

/// The three readings as a rule, so the gate can be answered by a table rather than
/// by a desktop (see `the_app_is_idle`).
fn idle_with(settings_window_open: bool, asking: bool, menu_open: bool) -> bool {
    !(settings_window_open || asking || menu_open)
}

/// Whether a Win32 popup menu is up on this desktop. Every standard menu — the
/// tray's own right-click menu included — lives in the window class `#32768`.
///
/// The tray's menu cannot be bracketed with a flag the way a hand-written tray loop
/// would (`tray-icon` runs `TrackPopupMenu` on its own thread), so the class lookup
/// is what tells the idle gate a menu is on screen. A menu of another app's that
/// happens to be open only postpones a silent install until it closes, which is the
/// harmless direction to err in.
fn a_menu_is_open() -> bool {
    unsafe { FindWindowW(w!("#32768"), PCWSTR::null()).is_ok_and(|hwnd| !hwnd.is_invalid()) }
}

/// The version of the update on offer, where one is: what the menu row is built
/// from, and `None` where there is nothing to say. An install does not take it off
/// the offer: the row stays for a hand click whatever the quiet one is doing (see
/// `OFFER`).
pub fn available() -> Option<String> {
    OFFER.lock().ok().and_then(|offer| offer.clone())
}

/// What the click on the update row is answered with: the buttons of the dialog,
/// left to right, and the three things that can be done with the update.
pub enum Answer {
    /// Put the update on: fetch the installer, then leave and run it.
    Auto,
    /// Take the update by hand: the release page, in the browser.
    Manual,
    /// Nothing, and a menu that stays as it was.
    Cancel,
}

/// Ask, and answer with what the user said.
///
/// The question is asked with a message box — the platform's own dialog for one —
/// which carries the three buttons this question needs (`MB_YESNOCANCEL`) but
/// names two of them for a question this app is not asking (`Yes` / `No`); see
/// `name_buttons` for what is done about that. A click with nothing on offer is
/// answered `Cancel` without a dialog at all, which is the same click that does
/// nothing.
///
/// The dialog is given no owner, and is set to the foreground, because the app's
/// only real window is the settings window and it is closed when this is asked: a
/// message box with no owner must ask for the foreground itself or it can open
/// behind other windows.
///
/// `ASKING` is raised for the life of the box so the idle gate holds a silent
/// install back while the question is on screen.
pub fn ask() -> Answer {
    let Some(version) = available() else {
        return Answer::Cancel;
    };

    let caption = wide(CAPTION);
    let text = wide(&format!(
        "Version {version} is available.\n\nAuto: Download and install now, then restart the app on the new version.\nManual: Open the release page in your browser."
    ));

    ASKING.store(true, Ordering::SeqCst);
    let hook = unsafe { SetWindowsHookExW(WH_CBT, Some(name_buttons), None, GetCurrentThreadId()) };

    let answer = unsafe {
        MessageBoxW(
            HWND::default(),
            PCWSTR(text.as_ptr()),
            PCWSTR(caption.as_ptr()),
            MB_YESNOCANCEL | MB_ICONINFORMATION | MB_SETFOREGROUND,
        )
    };

    if let Ok(hook) = hook {
        unsafe {
            let _ = UnhookWindowsHookEx(hook);
        }
    }
    ASKING.store(false, Ordering::SeqCst);

    if answer == IDYES {
        Answer::Auto
    } else if answer == IDNO {
        Answer::Manual
    } else {
        Answer::Cancel
    }
}

/// Name the update dialog's buttons as it is created. `Yes` and `No` are the
/// platform's names for a question this app is not asking, and the answers it
/// does ask for are `Auto`, `Manual` and `Cancel` — of which the message box
/// already carries the last, so the two it names are the two renamed.
///
/// The hook belongs to one thread, the one asking, and its life is one dialog:
/// the message box is created by the thread that calls for it, so what it names
/// is a window of this process's own, and no other process can meet it or be
/// reached by it. `HCBT_ACTIVATE` is the moment the dialog is whole — every
/// button of it exists by the time it is about to be shown — and a window that is
/// not this dialog has no button under these ids, which is how the two lookups
/// answer nothing and it is left exactly as it is.
unsafe extern "system" fn name_buttons(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HCBT_ACTIVATE as i32 {
        let dialog = HWND(wparam.0 as *mut c_void);

        for (id, label) in [(IDYES, "Auto"), (IDNO, "Manual")] {
            if let Ok(button) = GetDlgItem(dialog, id.0) {
                let text = wide(label);
                let _ = SetWindowTextW(button, PCWSTR(text.as_ptr()));
            }
        }
    }

    CallNextHookEx(None, code, wparam, lparam)
}

/// Stage the installer for an update the user said `Auto` to, and ask the app to
/// leave so `main` runs it after cleanup. `false` is answered where there is
/// nothing on offer, where an install is already being put on, and where nothing
/// could be fetched; only the last is one the user is told about (see
/// `download_failed`).
///
/// The installer is fetched here rather than ahead of the check that found it: a
/// click is what a download of a few megabytes is worth, and a row nobody clicked
/// costs the network nothing.
pub fn install() -> bool {
    let Some(version) = available() else {
        return false;
    };

    // An install already in flight (a silent one the tick started, or this same
    // click answered twice) owns `INSTALLING` and will exit the app itself.
    if INSTALLING.swap(true, Ordering::SeqCst) {
        return false;
    }

    match fetch_installer(&version) {
        Some(installer) => {
            // `INSTALLING` stays held until the process leaves: the installer is
            // staged, so no second fetch may begin or overwrite it.
            stage_exit_for(installer);
            true
        }
        None => {
            INSTALLING.store(false, Ordering::SeqCst);
            download_failed(&version);
            false
        }
    }
}

/// Put an update a check found on without asking anybody: the same fetch and the
/// same installer the `Auto` answer runs, and nothing said at all where any of it
/// fails — a machine that is offline, a release carrying no installer, a program
/// the machine will not start. What was found stays on offer, so the tray's
/// update row is still there to be clicked by hand.
///
/// It runs on a thread of its own — the one `start_the_install` spawned — so
/// nothing waits on the download, and the leaving is done through the tray loop
/// rather than from here. It is only reached where `the_app_is_idle` said so,
/// which is what makes it safe to end the run: nothing of the user's is on screen
/// to be closed.
fn install_silently(version: &str) {
    let Some(installer) = fetch_installer(version) else {
        return;
    };

    // The screen may have filled while the download ran (the settings window
    // opened mid-fetch): an install is then owed until it empties again rather
    // than closing the window it just missed.
    if !the_app_is_idle() {
        let _ = fs::remove_file(&installer);
        note_install_awaited();
        return;
    }

    stage_exit_for(installer);
}

/// Start putting on an update a check found, on a thread of its own, unless one
/// is already being put on (see `INSTALLING`). What was owed is dropped before
/// the thread starts, since the install is now happening rather than waiting to.
fn start_the_install(version: &str) {
    if INSTALLING.swap(true, Ordering::SeqCst) {
        return;
    }

    AWAITING_INSTALL.store(false, Ordering::Release);

    let version = version.to_owned();
    std::thread::spawn(move || {
        install_silently(&version);
        INSTALLING.store(false, Ordering::SeqCst);
    });
}

/// Keep an install owed for the tray loop's tick (see `AWAITING_INSTALL`).
fn note_install_awaited() {
    AWAITING_INSTALL.store(true, Ordering::SeqCst);
}

/// Take an install the checks are owed, where the screen has emptied enough for
/// one: what the tray loop calls on every tick, so a check that found an update
/// while the settings window was open installs it the moment the window is gone.
///
/// The early answer is one atomic read, because the tick runs many times for
/// every install there is. What is dropped rather than kept is the switch turned
/// off since the check: the row that asked for it has been answered with no.
/// `true` is answered where an install was started.
pub fn settle_the_owed_install() -> bool {
    if !AWAITING_INSTALL.load(Ordering::Acquire) {
        return false;
    }

    if !silent_auto_update_enabled() {
        AWAITING_INSTALL.store(false, Ordering::Release);
        return false;
    }

    let Some(version) = available() else {
        return false;
    };

    if !the_app_is_idle() {
        return false;
    }

    start_the_install(&version);
    true
}

/// Put the update already on offer on without asking, from the click that turns
/// the `Silent Auto-Update` switch on: the update a check has already found is
/// one the switch was turned on for, and waiting for the next check to install it
/// would be a switch that does nothing until a restart.
///
/// A switch turned on while the settings window is open is an install that waits
/// for the window: nothing here is installed while `the_app_is_idle` says the app
/// is not idle, and what the click asks for is kept as owed for the tray loop's
/// tick to take (see `AWAITING_INSTALL`).
pub fn install_silently_in_background() {
    let Some(version) = available() else {
        return;
    };

    if the_app_is_idle() {
        start_the_install(&version);
    } else {
        note_install_awaited();
    }
}

/// Stage `installer` as the one `main` runs once the app has left cleanly, and
/// ask the tray loop to end (see `EXIT_REQUESTED`).
fn stage_exit_for(installer: PathBuf) {
    if let Ok(mut pending) = PENDING_INSTALLER.lock() {
        *pending = Some(installer);
    }
    EXIT_REQUESTED.store(true, Ordering::SeqCst);
}

/// Whether an install has been staged and the app should now leave so it can run.
pub fn exit_requested() -> bool {
    EXIT_REQUESTED.load(Ordering::Acquire)
}

/// Start the installer the app was asked to leave for, answering whether it was
/// started. Called by `main` after the tray loop has ended and the muting thread
/// has restored the mixer's initial mute state, so the installer's own
/// process-termination cannot cut that cleanup short.
///
/// `/S` is the NSIS installer's own switch for running silently, and `/R` — which
/// only a silent installer reads — is what starts the app again once the new
/// version is in place. `CREATE_NO_WINDOW` is passed so a silent installer does
/// not flash a console of its own.
pub fn run_pending_installer() -> bool {
    let installer = PENDING_INSTALLER
        .lock()
        .ok()
        .and_then(|mut pending| pending.take());

    let Some(installer) = installer else {
        return false;
    };

    if run_installer(&installer) {
        return true;
    }

    // The tray loop has already ended for this installer, so this is the last
    // moment the user can be told: exiting without a word would look like the app
    // simply quitting. Nothing was replaced — the installer never started.
    let caption = wide(CAPTION);
    let text = wide(
        "The downloaded update could not be started.\n\nThis version is still installed unchanged. Open the tray menu and try again.",
    );
    unsafe {
        MessageBoxW(
            HWND::default(),
            PCWSTR(text.as_ptr()),
            PCWSTR(caption.as_ptr()),
            MB_OK | MB_ICONWARNING | MB_SETFOREGROUND,
        );
    }
    false
}

/// Spawn a staged installer silently (see `run_pending_installer`).
fn run_installer(installer: &Path) -> bool {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    Command::new(installer)
        .arg("/S")
        .arg("/R")
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .is_ok()
}

/// The other way to take the update, which is the `Manual` answer: the release
/// page, opened in the browser the user already has. Nothing is fetched and
/// nothing is run here — the page is where the installer is, and taking it from
/// there is the user's own business — so the app is left exactly where it was.
pub fn open_release_page() {
    let url = format!("https://{RELEASE_HOST}{LATEST_PAGE}");

    if let Err(err) = crate::shell::open_url(&url) {
        log::error!("Failed to open the release page: {}", err);
    }
}

/// What a click that asked for the update and could not have it is told. It is
/// the app's only dialog about something going wrong: without it, a download
/// that failed would be a click that did nothing, and the row it was clicked on
/// is still there to be clicked again.
fn download_failed(version: &str) {
    let caption = wide(CAPTION);
    let text = wide(&format!(
        "Version {version} could not be downloaded.\n\nNothing has changed. Check your connection and try again."
    ));

    ASKING.store(true, Ordering::SeqCst);
    unsafe {
        MessageBoxW(
            HWND::default(),
            PCWSTR(text.as_ptr()),
            PCWSTR(caption.as_ptr()),
            MB_OK | MB_ICONWARNING | MB_SETFOREGROUND,
        );
    }
    ASKING.store(false, Ordering::SeqCst);
}

/// One check, whole: the version the release is published under, where that is
/// newer than the one running, and the time the check is noted as having
/// happened.
fn check() {
    if !due_for_check() {
        return;
    }

    // What a check comes back with is a version and nothing else: the installer
    // for it is the click's (or the silent switch's) business, so a row nobody
    // clicked costs the network nothing at all. The exception is
    // `silent_auto_update`, where any check installs what it found — but only
    // while `the_app_is_idle` says nothing of the user's is on screen, so a check
    // that found one with the settings window open leaves the install owed for
    // the tray loop's tick to take (see `AWAITING_INSTALL`).
    if let Some(version) = newer_release() {
        if let Ok(mut offer) = OFFER.lock() {
            *offer = Some(version.clone());
        }

        if silent_auto_update_enabled() {
            if the_app_is_idle() {
                start_the_install(&version);
            } else {
                note_install_awaited();
            }
        }
    }

    // Noted however this one ended: a check that found nothing, and one that
    // could not reach GitHub, are both checks that were made, and asking again on
    // the next tick or menu opening is the spam the interval is there to prevent.
    if let Ok(mut last) = LAST_CHECK.lock() {
        *last = Some(Instant::now());
    }
}

/// The version the newest release is published under, where it is newer than
/// this build. A release that carries no version — every release published
/// before this app asked for one — answers with nothing, which is the same
/// answer as a machine that is offline, and the same as an up-to-date one: the
/// menu has nothing to add.
fn newer_release() -> Option<String> {
    let body =
        request(RELEASE_HOST, &format!("{LATEST_PATH}/{VERSION_ASSET}"))?.read_all(4 * 1024)?;
    let text = String::from_utf8(body).ok()?;
    let version = text.trim();

    is_newer(version, env!("CARGO_PKG_VERSION")).then(|| version.to_owned())
}

/// Whether a release is one to offer: a version this app reads, newer than the
/// one running. What is running is read as the release it names and whether it
/// is a pre-release of it — a build made from a pre-release tag, `0.3.4-rc.1`,
/// is the release `0.3.4` before it — so the stable release that ends a
/// pre-release cycle is newer than it and brings it back onto the stable line,
/// while the release before that one is not offered as a step backwards. A
/// running version nothing can be read from is read as older than every release
/// there is, so it is offered whatever is published rather than being left where
/// it is.
fn is_newer(published: &str, running: &str) -> bool {
    let Some(published) = parse_version(published) else {
        return false;
    };

    let (release, pre_release) = match running.split_once('-') {
        Some((release, _)) => (parse_version(release).unwrap_or((0, 0, 0)), true),
        None => (parse_version(running).unwrap_or((0, 0, 0)), false),
    };

    published > release || (published == release && pre_release)
}

/// The address of one release's installer, which is the release the version
/// names rather than the newest one — the version is read before the download
/// for exactly this reason. What is asked for is the file the packager built,
/// under the name it gave it there (`<package>_<version>_<arch>-setup.exe`), and
/// a release that carries no such file answers `404`, which is a download that
/// failed: the click is told so, and the row it was clicked on stays where it was.
fn installer_path(version: &str) -> String {
    format!("{RELEASE_PATH}/v{version}/rust-bg-muter_{version}_x64-setup.exe")
}

/// Fetch the installer for a release, answering with the file it is in, ready to
/// be run. It is written to this app's own folder under the temp folder, which
/// nothing else reads and which the next fetch overwrites.
fn fetch_installer(version: &str) -> Option<PathBuf> {
    let directory = installer_dir();
    fs::create_dir_all(&directory).ok()?;

    let installer = directory.join(INSTALLER_FILE);

    if fetch_installer_body(&installer, version).is_none() {
        // A body that failed is a file that would never be run, and it has no
        // reason to be left where the next click would find it.
        let _ = fs::remove_file(&installer);
        return None;
    }

    Some(installer)
}

/// The body of the installer, written to `path`, answering only where what
/// arrived is a whole file: the length the response promised, a size this app's
/// installer has, and the two bytes a Windows executable opens with — which
/// together are what tells an installer apart from a truncated download and
/// from the page a release that carries no such asset answers with.
fn fetch_installer_body(path: &Path, version: &str) -> Option<u64> {
    let mut file = File::create(path).ok()?;
    let written = request(RELEASE_HOST, &installer_path(version))?.read_into(&mut file)?;
    file.flush().ok()?;

    (written >= MIN_INSTALLER_BYTES && starts_with_mz(path)).then_some(written)
}

/// Where the installer is written: this app's own folder under the temp folder,
/// so nothing the user keeps can be touched and the file lives only as long as it
/// takes the installer to run.
fn installer_dir() -> PathBuf {
    std::env::temp_dir().join("rust-bg-muter")
}

/// Whether the last check is far enough behind to ask again, where far enough is
/// `check_interval` — the file's `update_check_hours` — counted however that one
/// ended, so a machine that is offline does not ask again on the next tick or the
/// next opening of the menu. A run with no record of one — which is every run,
/// until it makes its first — is due.
fn due_for_check() -> bool {
    LAST_CHECK
        .lock()
        .ok()
        .and_then(|last| *last)
        .is_none_or(|last| last.elapsed() >= check_interval())
}

/// A version as the three numbers it is made of, which is what the tags this
/// repository publishes are (`v0.1.2`), and what a comparison of two of them
/// needs. Anything else — a tag with a suffix, a line that is not a version, a
/// body that came back from something other than the release — answers with
/// nothing, which reads as "no update" rather than as an update to a version
/// nothing can be compared against.
fn parse_version(text: &str) -> Option<(u32, u32, u32)> {
    let text = text.trim();
    let text = text.strip_prefix('v').unwrap_or(text);

    let mut parts = text.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;

    parts.next().is_none().then_some((major, minor, patch))
}

/// Whether a file opens with the two bytes every Windows executable does. It is
/// not a signature and does not pretend to be one — what makes the download
/// trustworthy is the HTTPS connection it came over, from this repository's own
/// release — but it does catch a download that is a page rather than a program.
fn starts_with_mz(path: &Path) -> bool {
    let mut signature = [0u8; 2];
    File::open(path)
        .and_then(|mut file| file.read_exact(&mut signature))
        .is_ok()
        && &signature == b"MZ"
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// One WinHTTP handle, closed when it goes out of scope. A request is three of
/// them — the session, the connection to the host, and the request itself — and
/// they are opened in that order inside one function, so a step that fails
/// closes the ones before it and nothing is left open.
struct Handle(*mut c_void);

impl Handle {
    fn new(raw: *mut c_void) -> Option<Self> {
        (!raw.is_null()).then_some(Handle(raw))
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            let _ = WinHttpCloseHandle(self.0);
        }
    }
}

/// A response that is ready to be read: the request to read it from, the
/// handles it hangs off, and the length the server said the body would be,
/// where it said.
///
/// The whole chain is held rather than just the request, and in the order it is
/// closed in: a connection, or a session, closed while the request under it is
/// still being read is a body that fails halfway with
/// `ERROR_WINHTTP_CONNECTION_ERROR` — which is exactly what a first read does
/// when the handles that opened it have gone out of scope.
struct Reply {
    request: Handle,
    _connect: Handle,
    _session: Handle,
    length: Option<u64>,
}

/// Ask one host for one path, and answer with the response only where the
/// server said the file was there. A redirect — which is how
/// `releases/latest/download` reaches the release it names — is followed by
/// WinHTTP itself, and the headers read here are the ones the response ended up
/// with; a `404`, which is what a release published before this app asked for
/// these names looks like, is answered with nothing and is not an error.
fn request(host: &str, path: &str) -> Option<Reply> {
    let agent = wide(USER_AGENT);
    let host = wide(host);
    let target = wide(path);

    unsafe {
        // The automatic proxy is the one a user configures in Windows, PAC
        // script and all, rather than the machine-wide WinHTTP setting an
        // explicit proxy would name: a check is a request on the user's behalf
        // and belongs on their connection.
        let session = Handle::new(WinHttpOpen(
            PCWSTR(agent.as_ptr()),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        ))?;

        // Nothing waits longer than this for any part of it: a check that is
        // slow is a check nobody asked to watch, and the next tick asks again
        // anyway once the period has passed.
        let _ = WinHttpSetTimeouts(session.0, 5_000, 5_000, 5_000, 10_000);

        let connect = Handle::new(WinHttpConnect(session.0, PCWSTR(host.as_ptr()), 443, 0))?;

        let request = Handle::new(WinHttpOpenRequest(
            connect.0,
            w!("GET"),
            PCWSTR(target.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        ))?;

        WinHttpSendRequest(request.0, None, None, 0, 0, 0).ok()?;
        WinHttpReceiveResponse(request.0, std::ptr::null_mut()).ok()?;

        let mut status = 0u32;
        let mut size = std::mem::size_of::<u32>() as u32;
        let mut index = 0u32;
        WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some(&mut status as *mut u32 as *mut c_void),
            &mut size,
            &mut index,
        )
        .ok()?;

        if status != 200 {
            return None;
        }

        let mut length = 0u64;
        let mut size = std::mem::size_of::<u64>() as u32;
        let mut index = 0u32;
        let length = WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_CONTENT_LENGTH | WINHTTP_QUERY_FLAG_NUMBER64,
            PCWSTR::null(),
            Some(&mut length as *mut u64 as *mut c_void),
            &mut size,
            &mut index,
        )
        .is_ok()
        .then_some(length);

        Some(Reply {
            request,
            _connect: connect,
            _session: session,
            length,
        })
    }
}

impl Reply {
    /// The whole body, where it is no longer than the caller allows. Both files
    /// this app asks for are known sizes — a version is a line, an installer is
    /// megabytes — so the cap is what keeps an answer that is neither from being
    /// read into memory at all.
    fn read_all(&self, cap: usize) -> Option<Vec<u8>> {
        let mut body = Vec::new();
        let mut chunk = vec![0u8; 4 * 1024];

        loop {
            let read = self.read_chunk(&mut chunk)?;

            if read == 0 {
                return Some(body);
            }

            if body.len() + read > cap {
                return None;
            }

            body.extend_from_slice(&chunk[..read]);
        }
    }

    /// The whole body, written where the caller says, and the count of what was
    /// written. A body that stopped short of the length the response promised
    /// is refused rather than handed on, which is the one way a download this
    /// side can see failing without a status code saying so.
    fn read_into(&self, file: &mut File) -> Option<u64> {
        let mut written = 0u64;
        let mut chunk = vec![0u8; READ_CHUNK_BYTES as usize];

        loop {
            let read = self.read_chunk(&mut chunk)?;

            if read == 0 {
                break;
            }

            file.write_all(&chunk[..read]).ok()?;
            written += read as u64;
        }

        match self.length {
            Some(length) if length != written => None,
            _ => Some(written),
        }
    }

    /// One read of whatever the connection has, waiting for it when it has
    /// nothing yet. A finished body is a read of nothing, which is what ends
    /// the two loops above.
    fn read_chunk(&self, chunk: &mut [u8]) -> Option<usize> {
        let mut available = 0u32;

        unsafe {
            WinHttpQueryDataAvailable(self.request.0, &mut available).ok()?;

            if available == 0 {
                return Some(0);
            }

            let mut read = 0u32;
            let wanted = available.min(chunk.len() as u32);

            WinHttpReadData(
                self.request.0,
                chunk.as_mut_ptr() as *mut c_void,
                wanted,
                &mut read,
            )
            .ok()?;

            Some(read as usize)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_version_is_the_three_numbers_it_is_made_of() {
        assert_eq!(parse_version("0.1.2"), Some((0, 1, 2)));
        assert_eq!(parse_version("v0.2.0"), Some((0, 2, 0)));
        assert_eq!(parse_version(" 1.10.2\n"), Some((1, 10, 2)));
        assert!(parse_version(env!("CARGO_PKG_VERSION")).is_some());
    }

    #[test]
    fn anything_else_is_not_a_version() {
        assert_eq!(parse_version("0.3"), None);
        assert_eq!(parse_version("0.3.0-beta"), None);
        assert_eq!(parse_version("main"), None);
        assert_eq!(parse_version(""), None);
        assert_eq!(parse_version("v"), None);
    }

    #[test]
    fn a_release_is_newer_only_when_it_is() {
        let newer = |published: &str| parse_version(published) > parse_version("0.1.2");

        assert!(newer("0.1.3"));
        assert!(newer("0.2.0"));
        assert!(newer("1.0.0"));
        assert!(!newer("0.1.2"));
        assert!(!newer("0.1.1"));
    }

    /// A build made from a pre-release tag is older than the release its own
    /// version names, which is how it comes back to the stable line: the `0.2.0`
    /// that ends the `0.2.0-rc.1` cycle is offered to it, and so is anything
    /// later, while the `0.1.2` before it is not — that would be a step
    /// backwards rather than a way back.
    #[test]
    fn a_pre_release_build_is_brought_back_onto_the_release_it_names() {
        assert!(is_newer("0.2.0", "0.2.0-rc.1"));
        assert!(is_newer("0.2.1", "0.2.0-rc.1"));
        assert!(!is_newer("0.1.2", "0.2.0-rc.1"));
        assert!(!is_newer("0.2.0-rc.2", "0.2.0-rc.1"));

        assert!(!is_newer("0.2.0", "0.2.0"));
        assert!(is_newer("0.2.0", "main"));
    }

    /// A silent install ends the process, so the gate is every one of the three
    /// things an install would take away: the settings window, the update prompt and
    /// an open menu. Any one of them on its own is enough to hold it.
    #[test]
    fn the_gate_holds_while_the_settings_window_the_prompt_or_a_menu_is_up() {
        assert!(idle_with(false, false, false));
        assert!(!idle_with(true, false, false));
        assert!(!idle_with(false, true, false));
        assert!(!idle_with(false, false, true));
        assert!(!idle_with(true, true, true));
    }

    /// The installer is asked for in the release its version names, under the
    /// name the packager gave that file there (`<package>_<version>_<arch>-setup.exe`,
    /// as published for v0.1.2). It is the one address the deploy workflow and
    /// this app have to agree on, since a release carries no second copy of the
    /// installer under a name of its own.
    #[test]
    fn the_installer_is_addressed_by_the_release_and_its_own_name() {
        assert_eq!(
            installer_path("0.2.0"),
            "/cosmokud/rust-bg-muter/releases/download/v0.2.0/\
             rust-bg-muter_0.2.0_x64-setup.exe"
        );
    }

    /// The period a check waits is the hours the file names; with no config
    /// handed in the default is what the tray loop and the menu openings are
    /// throttled to.
    #[test]
    fn the_period_a_check_waits_is_the_interval_the_file_names() {
        assert_eq!(check_interval(), Duration::from_secs(6 * 60 * 60));
        assert_eq!(
            crate::config::DEFAULT_UPDATE_CHECK_HOURS,
            6,
            "the default period the test above hardcodes"
        );
    }

    /// The host answers, and a redirect is followed to the release it names —
    /// which is the request half of every check, and the half a machine with no
    /// connection fails on. Run it by hand: `cargo test -- --ignored`.
    #[test]
    #[ignore = "asks the network"]
    fn a_release_page_answers() {
        assert!(request(RELEASE_HOST, "/cosmokud/rust-bg-muter/releases/latest").is_some());
    }

    /// The version asset, where a release carries one. It passes with nothing to
    /// check against a release published before the workflow wrote `version.txt` —
    /// which is the answer the check itself reads as "no update", and the same
    /// answer an offline machine gets.
    #[test]
    #[ignore = "asks the network"]
    fn the_published_version_is_a_version() {
        let body = request(RELEASE_HOST, &format!("{LATEST_PATH}/{VERSION_ASSET}"))
            .and_then(|reply| reply.read_all(4 * 1024));

        if let Some(body) = body {
            let text = String::from_utf8_lossy(&body);
            assert!(
                parse_version(&text).is_some(),
                "published version: {text:?}"
            );
        }
    }

    /// The other half — the download — against a body that takes more than one
    /// read. `Cargo.toml` stands in for an installer: what is being checked is
    /// that a body arrives whole through `read_into`, which is the call the
    /// installer is fetched with, and that the length it was promised is the
    /// length it got.
    #[test]
    #[ignore = "asks the network"]
    fn a_body_arrives_whole() {
        let reply = request(
            "raw.githubusercontent.com",
            "/cosmokud/rust-bg-muter/main/Cargo.toml",
        )
        .expect("the manifest should be there");

        let path = std::env::temp_dir().join("rust-bg-muter-update-probe.toml");
        let mut file = File::create(&path).unwrap();
        let written = reply
            .read_into(&mut file)
            .expect("the body should arrive whole");
        drop(file);

        let body = fs::read_to_string(&path).unwrap();
        let _ = fs::remove_file(&path);

        assert!(written > 1024, "written: {written}");
        assert!(body.contains("rust-bg-muter"), "body: {body:.80}");
    }
}
