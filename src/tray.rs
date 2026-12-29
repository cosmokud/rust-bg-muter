//! Lightweight system tray module
//!
//! Pure Win32-based tray icon with minimal resource usage.
//! No dependency on eframe/egui - uses native Windows message pump.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crossbeam_channel::{unbounded, Receiver};
use tray_icon::{
    menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem},
    Icon, MouseButton, TrayIcon, TrayIconBuilder, TrayIconEvent,
};

/// Product name shown by the tooltip and the window titles.
pub const APP_NAME: &str = "Rust Background Muter";

/// Stable label: the check mark, not the wording, shows the state.
const TOGGLE_LABEL: &str = "Muting";

/// Checkable tray entry that enables the Focused Apps trigger list.
const FOCUS_LABEL: &str = "Focus Mode";

/// Checkable tray entry for the old strict behavior; only usable while Focus Mode is on.
const EXPLICIT_FOCUS_LABEL: &str = "Explicit Focus Mode";

/// Embedded icon bytes, the fallback for a build whose ICO resource is missing.
const ICON_BYTES: &[u8] = include_bytes!("../assets/icon.png");

/// Resource id of the icon `build.rs` embeds, the same one `theme::apply_app_icon` loads.
const APP_ICON_ID: u16 = 1;

/// Commands from tray interactions
#[derive(Debug, Clone, Copy)]
pub enum TrayCommand {
    ToggleMuting,
    /// Flip Focus Mode: enables the Focused Apps list functionality. Turning it off also
    /// clears Explicit Focus Mode.
    ToggleFocusMode,
    /// Flip Explicit Focus Mode (only while Focus Mode is on): ignore both allowlists and
    /// keep only the foreground app audible, except always-muted apps.
    ToggleExplicitFocusMode,
    /// Mute every background app right now, then report the resulting state.
    MuteAllNow,
    OpenSettings,
    EditConfig,
    Exit,
}

/// Lightweight system tray manager
pub struct SystemTray {
    _tray_icon: TrayIcon,
    menu_toggle: CheckMenuItem,
    menu_focus: CheckMenuItem,
    menu_explicit_focus: CheckMenuItem,
    /// The way back from disabled, so it is only enabled while muting is off.
    menu_mute_all: MenuItem,
    command_rx: Receiver<TrayCommand>,
    last_muting_state: bool,
    last_focus_mode: bool,
    last_explicit_focus: bool,
    exit_flag: Arc<AtomicBool>,
}

impl SystemTray {
    /// Creates a new system tray instance
    pub fn new(
        muting_enabled: bool,
        focus_mode: bool,
        explicit_focus_mode: bool,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let icon = load_tray_icon()?;
        // Explicit Focus Mode is inert without Focus Mode: show it unchecked and disabled.
        let explicit_focus_mode = focus_mode && explicit_focus_mode;

        // Create menu items
        let menu_toggle = CheckMenuItem::new(TOGGLE_LABEL, true, muting_enabled, None);
        let menu_focus = CheckMenuItem::new(FOCUS_LABEL, true, focus_mode, None);
        let menu_explicit_focus =
            CheckMenuItem::new(EXPLICIT_FOCUS_LABEL, focus_mode, explicit_focus_mode, None);
        let menu_mute_all = MenuItem::new("Mute all now", !muting_enabled, None);
        let menu_settings = MenuItem::new("Settings...", true, None);
        let menu_edit_config = MenuItem::new("Edit Config.json", true, None);
        let menu_separator = PredefinedMenuItem::separator();
        let menu_exit = MenuItem::new("Exit", true, None);

        let menu = Menu::new();
        menu.append(&menu_toggle)?;
        menu.append(&menu_focus)?;
        menu.append(&menu_explicit_focus)?;
        menu.append(&menu_mute_all)?;
        menu.append(&menu_settings)?;
        menu.append(&menu_edit_config)?;
        menu.append(&menu_separator)?;
        menu.append(&menu_exit)?;

        // Set up command channel
        let (command_tx, command_rx) = unbounded();

        let toggle_id = menu_toggle.id().clone();
        let focus_id = menu_focus.id().clone();
        let explicit_focus_id = menu_explicit_focus.id().clone();
        let mute_all_id = menu_mute_all.id().clone();
        let settings_id = menu_settings.id().clone();
        let edit_config_id = menu_edit_config.id().clone();
        let exit_id = menu_exit.id().clone();

        let exit_flag = Arc::new(AtomicBool::new(false));
        let exit_flag_clone = exit_flag.clone();
        let tx = command_tx.clone();

        // Menu event handler
        MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
            // The settings entry is answered here, not on the tray loop: while the window is
            // open that loop is blocked inside the window's own message pump, so a queued
            // command would not be drained until the very window it should refocus closes.
            if event.id == settings_id {
                if crate::settings_dialog::focus_if_open() {
                    return;
                }
                let _ = tx.try_send(TrayCommand::OpenSettings);
                return;
            }

            let cmd = if event.id == toggle_id {
                Some(TrayCommand::ToggleMuting)
            } else if event.id == focus_id {
                Some(TrayCommand::ToggleFocusMode)
            } else if event.id == explicit_focus_id {
                Some(TrayCommand::ToggleExplicitFocusMode)
            } else if event.id == mute_all_id {
                Some(TrayCommand::MuteAllNow)
            } else if event.id == edit_config_id {
                Some(TrayCommand::EditConfig)
            } else if event.id == exit_id {
                exit_flag_clone.store(true, Ordering::SeqCst);
                Some(TrayCommand::Exit)
            } else {
                None
            };

            if let Some(cmd) = cmd {
                let _ = tx.try_send(cmd);
            }
        }));

        // Tray icon event handler for double-click
        let tx_tray = command_tx.clone();
        TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
            // Only handle double-click with left mouse button
            if let TrayIconEvent::DoubleClick { button, .. } = event {
                if button == MouseButton::Left && !crate::settings_dialog::focus_if_open() {
                    let _ = tx_tray.try_send(TrayCommand::OpenSettings);
                }
            }
        }));

        // Build tray icon
        // Do NOT show menu on left click - only right click shows context menu
        let tray_icon = TrayIconBuilder::new()
            .with_tooltip(tooltip_for(muting_enabled, focus_mode, explicit_focus_mode))
            .with_icon(icon)
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false) // Only right-click shows menu
            .build()?;

        Ok(Self {
            _tray_icon: tray_icon,
            menu_toggle,
            menu_focus,
            menu_explicit_focus,
            menu_mute_all,
            command_rx,
            last_muting_state: muting_enabled,
            last_focus_mode: focus_mode,
            last_explicit_focus: explicit_focus_mode,
            exit_flag,
        })
    }

    /// Updates the tray state (tooltip and menu text)
    pub fn update_state(
        &mut self,
        muting_enabled: bool,
        focus_mode: bool,
        explicit_focus_mode: bool,
    ) {
        // Explicit Focus Mode only exists while Focus Mode is on.
        let explicit_focus_mode = focus_mode && explicit_focus_mode;
        if self.last_muting_state == muting_enabled
            && self.last_focus_mode == focus_mode
            && self.last_explicit_focus == explicit_focus_mode
        {
            return;
        }

        if self.last_muting_state != muting_enabled {
            self.last_muting_state = muting_enabled;
            // Check mark carries the state; the label stays stable.
            self.menu_toggle.set_checked(muting_enabled);
            // "Mute all now" only exists as the way back from disabled: leaving it disabled
            // after a toggle-off made the one entry that would undo it unusable until restart.
            self.menu_mute_all.set_enabled(!muting_enabled);
        }
        if self.last_focus_mode != focus_mode || self.last_explicit_focus != explicit_focus_mode {
            self.last_focus_mode = focus_mode;
            self.last_explicit_focus = explicit_focus_mode;
            self.menu_focus.set_checked(focus_mode);
            self.menu_explicit_focus.set_enabled(focus_mode);
            self.menu_explicit_focus.set_checked(explicit_focus_mode);
        }

        let tooltip = tooltip_for(muting_enabled, focus_mode, explicit_focus_mode);
        let _ = self._tray_icon.set_tooltip(Some(tooltip));
    }

    /// Polls for a command (non-blocking)
    pub fn poll_command(&self) -> Option<TrayCommand> {
        self.command_rx.try_recv().ok()
    }

    /// Pumps Windows messages with timeout
    /// Returns false if exit was requested
    pub fn pump_messages(&self, timeout: Duration) -> bool {
        use windows::Win32::UI::WindowsAndMessaging::{
            DispatchMessageW, MsgWaitForMultipleObjectsEx, PeekMessageW, TranslateMessage,
            MWMO_INPUTAVAILABLE, PM_REMOVE, QS_ALLINPUT,
        };

        // Check exit flag first
        if self.exit_flag.load(Ordering::Relaxed) {
            return false;
        }

        unsafe {
            // Wait for messages with timeout (efficient - doesn't spin CPU)
            let timeout_ms = timeout.as_millis() as u32;
            let _result =
                MsgWaitForMultipleObjectsEx(None, timeout_ms, QS_ALLINPUT, MWMO_INPUTAVAILABLE);

            // Process all pending messages
            let mut msg = std::mem::zeroed();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }

        !self.exit_flag.load(Ordering::Relaxed)
    }
}

impl Drop for SystemTray {
    fn drop(&mut self) {
        // Clear event handlers
        MenuEvent::set_event_handler(Some(|_: MenuEvent| {}));
        TrayIconEvent::set_event_handler(Some(|_: TrayIconEvent| {}));
    }
}

/// Tray tooltip: the app name followed by the muting state.
fn tooltip_for(muting_enabled: bool, focus_mode: bool, explicit_focus_mode: bool) -> String {
    let state = match (
        muting_enabled,
        focus_mode,
        focus_mode && explicit_focus_mode,
    ) {
        (false, _, _) => "Disabled",
        (true, false, _) => "Active",
        (true, true, false) => "Active - Focus Mode",
        (true, true, true) => "Active - Explicit Focus Mode",
    };
    format!("{APP_NAME} - {state}")
}

/// Loads the tray icon: the ICO resource first, since it carries a bitmap for every
/// notification-area size and Windows picks the one this DPI needs. A single PNG is
/// stretched at anything above 100%, which is a blurred tray icon on most machines.
fn load_tray_icon() -> Result<Icon, Box<dyn std::error::Error>> {
    use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSMICON};

    let size = unsafe { GetSystemMetrics(SM_CXSMICON) }.max(16) as u32;
    if let Ok(icon) = Icon::from_resource(APP_ICON_ID, Some((size, size))) {
        return Ok(icon);
    }

    let img = image::load_from_memory(ICON_BYTES)?
        .resize(32, 32, image::imageops::FilterType::Triangle) // Faster than Lanczos
        .to_rgba8();
    let (width, height) = img.dimensions();
    let rgba = img.into_raw();
    Ok(Icon::from_rgba(rgba, width, height)?)
}
