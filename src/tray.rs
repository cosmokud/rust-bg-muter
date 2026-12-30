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
    Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
};

/// Product name shown by the tooltip and the window titles.
pub const APP_NAME: &str = "Rust Background Muter";

/// Stable label: the check mark, not the wording, shows the state.
const TOGGLE_LABEL: &str = "Muting";

/// Checkable tray entry that enables the Focused Apps trigger list.
const FOCUS_LABEL: &str = "Focus Mode";

/// Checkable tray entry for the old strict behavior; only usable while Focus Mode is on.
const STRICT_FOCUS_LABEL: &str = "Strict Focus Mode";

/// Embedded icon bytes, the fallback for a build whose ICO resource is missing.
const ICON_BYTES: &[u8] = include_bytes!("../assets/icon.png");

/// Resource id of the icon `build.rs` embeds, the same one `theme::apply_app_icon` loads.
const APP_ICON_ID: u16 = 1;

/// Checkable tray entry for automatic update checks (on by default in `config.json`).
const CHECK_UPDATES_LABEL: &str = "Check for Updates";

/// Checkable tray entry for installing a found update while the app is idle (off by
/// default in `config.json`).
const SILENT_UPDATE_LABEL: &str = "Silent Auto-Update";

/// Position the `Update Available (vX.Y.Z)` row is inserted at while there is an
/// update to offer: right below the separator under `Edit Config.json`, above the
/// two update switches. Counted from the menu built in `SystemTray::new` when the
/// row is absent: 0 Muting, 1 Focus Mode, 2 Strict Focus Mode, 3 Mute all now,
/// 4 Settings..., 5 Edit Config.json, 6 separator, [7 here], 7 Check for Updates,
/// 8 Silent Auto-Update, 9 separator, 10 Exit.
const UPDATE_ROW_POSITION: usize = 7;

/// Commands from tray interactions
#[derive(Debug, Clone, Copy)]
pub enum TrayCommand {
    ToggleMuting,
    /// Flip Focus Mode: enables the Focused Apps list functionality. Turning it off also
    /// clears Strict Focus Mode.
    ToggleFocusMode,
    /// Flip Strict Focus Mode (only while Focus Mode is on): ignore both allowlists and
    /// keep only the foreground app audible, except always-muted apps.
    ToggleStrictFocusMode,
    /// Mute every background app right now, then report the resulting state.
    MuteAllNow,
    /// Flip automatic update checks (the `Check for Updates` tray row).
    ToggleCheckForUpdates,
    /// Flip silent auto-update (the `Silent Auto-Update` tray row).
    ToggleSilentAutoUpdate,
    /// The `Update Available (vX.Y.Z)` row was clicked: ask what to do about it.
    UpdateAvailable,
    OpenSettings,
    EditConfig,
    Exit,
}

/// Lightweight system tray manager
pub struct SystemTray {
    _tray_icon: TrayIcon,
    /// The menu the tray shows, kept so the update row can be inserted and removed:
    /// the `TrayIcon` holds a clone of it, and muda's items live behind shared state.
    menu: Menu,
    menu_toggle: CheckMenuItem,
    menu_focus: CheckMenuItem,
    menu_strict_focus: CheckMenuItem,
    /// The way back from disabled, so it is only enabled while muting is off.
    menu_mute_all: MenuItem,
    /// `Update Available (vX.Y.Z)`, present in the menu only while an update is on
    /// offer (see `update_update_state`).
    menu_update: MenuItem,
    menu_check_updates: CheckMenuItem,
    menu_silent_update: CheckMenuItem,
    command_rx: Receiver<TrayCommand>,
    last_muting_state: bool,
    last_focus_mode: bool,
    last_strict_focus: bool,
    last_check_for_updates: bool,
    last_silent_auto_update: bool,
    update_row_shown: bool,
    exit_flag: Arc<AtomicBool>,
}

/// The tray's context menu and the items this app keeps handles to. Built in one
/// place so the row order — which `UPDATE_ROW_POSITION` is counted against — is
/// the one `SystemTray::new` and the layout test both see.
struct TrayMenu {
    menu: Menu,
    toggle: CheckMenuItem,
    focus: CheckMenuItem,
    strict_focus: CheckMenuItem,
    mute_all: MenuItem,
    settings: MenuItem,
    edit_config: MenuItem,
    /// Built now but put in the menu only while a check has an update to offer (see
    /// `SystemTray::update_update_state`).
    update: MenuItem,
    check_updates: CheckMenuItem,
    silent_update: CheckMenuItem,
    exit: MenuItem,
}

impl TrayMenu {
    fn new(
        muting_enabled: bool,
        focus_mode: bool,
        strict_focus_mode: bool,
        check_for_updates: bool,
        silent_auto_update: bool,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let toggle = CheckMenuItem::new(TOGGLE_LABEL, true, muting_enabled, None);
        let focus = CheckMenuItem::new(FOCUS_LABEL, true, focus_mode, None);
        let strict_focus =
            CheckMenuItem::new(STRICT_FOCUS_LABEL, focus_mode, strict_focus_mode, None);
        let mute_all = MenuItem::new("Mute all now", !muting_enabled, None);
        let settings = MenuItem::new("Settings...", true, None);
        let edit_config = MenuItem::new("Edit Config.json", true, None);
        let separator_above_updates = PredefinedMenuItem::separator();
        let update = MenuItem::new(update_row_label(""), true, None);
        let check_updates = CheckMenuItem::new(CHECK_UPDATES_LABEL, true, check_for_updates, None);
        let silent_update = CheckMenuItem::new(SILENT_UPDATE_LABEL, true, silent_auto_update, None);
        let separator_before_exit = PredefinedMenuItem::separator();
        let exit = MenuItem::new("Exit", true, None);

        let menu = Menu::new();
        menu.append(&toggle)?;
        menu.append(&focus)?;
        menu.append(&strict_focus)?;
        menu.append(&mute_all)?;
        menu.append(&settings)?;
        menu.append(&edit_config)?;
        menu.append(&separator_above_updates)?;
        menu.append(&check_updates)?;
        menu.append(&silent_update)?;
        menu.append(&separator_before_exit)?;
        menu.append(&exit)?;

        Ok(Self {
            menu,
            toggle,
            focus,
            strict_focus,
            mute_all,
            settings,
            edit_config,
            update,
            check_updates,
            silent_update,
            exit,
        })
    }
}

impl SystemTray {
    /// Creates a new system tray instance
    pub fn new(
        muting_enabled: bool,
        focus_mode: bool,
        strict_focus_mode: bool,
        check_for_updates: bool,
        silent_auto_update: bool,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let icon = load_tray_icon()?;
        // Strict Focus Mode is inert without Focus Mode: show it unchecked and disabled.
        let strict_focus_mode = focus_mode && strict_focus_mode;

        let TrayMenu {
            menu,
            toggle: menu_toggle,
            focus: menu_focus,
            strict_focus: menu_strict_focus,
            mute_all: menu_mute_all,
            settings: menu_settings,
            edit_config: menu_edit_config,
            update: menu_update,
            check_updates: menu_check_updates,
            silent_update: menu_silent_update,
            exit: menu_exit,
        } = TrayMenu::new(
            muting_enabled,
            focus_mode,
            strict_focus_mode,
            check_for_updates,
            silent_auto_update,
        )?;

        // Set up command channel
        let (command_tx, command_rx) = unbounded();

        let toggle_id = menu_toggle.id().clone();
        let focus_id = menu_focus.id().clone();
        let strict_focus_id = menu_strict_focus.id().clone();
        let mute_all_id = menu_mute_all.id().clone();
        let update_id = menu_update.id().clone();
        let check_updates_id = menu_check_updates.id().clone();
        let silent_update_id = menu_silent_update.id().clone();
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
            } else if event.id == strict_focus_id {
                Some(TrayCommand::ToggleStrictFocusMode)
            } else if event.id == mute_all_id {
                Some(TrayCommand::MuteAllNow)
            } else if event.id == update_id {
                Some(TrayCommand::UpdateAvailable)
            } else if event.id == check_updates_id {
                Some(TrayCommand::ToggleCheckForUpdates)
            } else if event.id == silent_update_id {
                Some(TrayCommand::ToggleSilentAutoUpdate)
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
            match event {
                // Only handle double-click with left mouse button
                TrayIconEvent::DoubleClick { button, .. } => {
                    if button == MouseButton::Left && !crate::settings_dialog::focus_if_open() {
                        let _ = tx_tray.try_send(TrayCommand::OpenSettings);
                    }
                }
                // Right-click-down is the moment the context menu comes up, which is
                // the other moment a user looks for an update: ask for a check as the
                // menu opens, without waiting for one (the interval still throttles
                // it, so this is one check per period however often the menu opens).
                TrayIconEvent::Click {
                    button: MouseButton::Right,
                    button_state: MouseButtonState::Down,
                    ..
                } => crate::updates::request_check(),
                _ => {}
            }
        }));

        // Build tray icon
        // Do NOT show menu on left click - only right click shows context menu
        let tray_icon = TrayIconBuilder::new()
            .with_tooltip(tooltip_for(muting_enabled, focus_mode, strict_focus_mode))
            .with_icon(icon)
            // A clone: the same underlying menu is kept in `menu` so the update row
            // can be inserted and removed after the tray is built.
            .with_menu(Box::new(menu.clone()))
            .with_menu_on_left_click(false) // Only right-click shows menu
            .build()?;

        Ok(Self {
            _tray_icon: tray_icon,
            menu,
            menu_toggle,
            menu_focus,
            menu_strict_focus,
            menu_mute_all,
            menu_update,
            menu_check_updates,
            menu_silent_update,
            command_rx,
            last_muting_state: muting_enabled,
            last_focus_mode: focus_mode,
            last_strict_focus: strict_focus_mode,
            last_check_for_updates: check_for_updates,
            last_silent_auto_update: silent_auto_update,
            update_row_shown: false,
            exit_flag,
        })
    }

    /// Updates the tray state (tooltip and menu text)
    pub fn update_state(
        &mut self,
        muting_enabled: bool,
        focus_mode: bool,
        strict_focus_mode: bool,
    ) {
        // Strict Focus Mode only exists while Focus Mode is on.
        let strict_focus_mode = focus_mode && strict_focus_mode;
        if self.last_muting_state == muting_enabled
            && self.last_focus_mode == focus_mode
            && self.last_strict_focus == strict_focus_mode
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
        if self.last_focus_mode != focus_mode || self.last_strict_focus != strict_focus_mode {
            self.last_focus_mode = focus_mode;
            self.last_strict_focus = strict_focus_mode;
            self.menu_focus.set_checked(focus_mode);
            self.menu_strict_focus.set_enabled(focus_mode);
            self.menu_strict_focus.set_checked(strict_focus_mode);
        }

        let tooltip = tooltip_for(muting_enabled, focus_mode, strict_focus_mode);
        let _ = self._tray_icon.set_tooltip(Some(tooltip));
    }

    /// Keeps the update rows in step with the config and the last check: the two
    /// switches' checkmarks, and the `Update Available (vX.Y.Z)` row, which exists in
    /// the menu only while `offer` is `Some` (the caller passes `None` while
    /// `check_for_updates` is off, so turning checks off hides a stale offer).
    ///
    /// Called from the tray loop every tick; every step is a cheap comparison and
    /// only a change touches the native menu. muda has no hidden state for an
    /// item, so the row is inserted into and removed from the menu itself rather
    /// than disabled, which would leave a dead entry behind.
    pub fn update_update_state(
        &mut self,
        offer: Option<String>,
        check_for_updates: bool,
        silent_auto_update: bool,
    ) {
        if self.last_check_for_updates != check_for_updates {
            self.last_check_for_updates = check_for_updates;
            self.menu_check_updates.set_checked(check_for_updates);
        }
        if self.last_silent_auto_update != silent_auto_update {
            self.last_silent_auto_update = silent_auto_update;
            self.menu_silent_update.set_checked(silent_auto_update);
        }

        match (offer, self.update_row_shown) {
            (Some(version), shown) => {
                self.menu_update.set_text(update_row_label(&version));
                if !shown {
                    let _ = self.menu.insert(&self.menu_update, UPDATE_ROW_POSITION);
                    self.update_row_shown = true;
                }
            }
            (None, true) => {
                let _ = self.menu.remove(&self.menu_update);
                self.update_row_shown = false;
            }
            (None, false) => {}
        }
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

/// What the update row reads while a check has a newer version to offer.
fn update_row_label(version: &str) -> String {
    format!("Update Available (v{version})")
}

/// Tray tooltip: the app name followed by the muting state.
fn tooltip_for(muting_enabled: bool, focus_mode: bool, strict_focus_mode: bool) -> String {
    let state = match (muting_enabled, focus_mode, focus_mode && strict_focus_mode) {
        (false, _, _) => "Disabled",
        (true, false, _) => "Active",
        (true, true, false) => "Active - Focus Mode",
        (true, true, true) => "Active - Strict Focus Mode",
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

#[cfg(test)]
mod tests {
    use super::*;

    /// `UPDATE_ROW_POSITION` is counted against the menu `TrayMenu::new` builds: the
    /// update row has to land right below the separator under `Edit Config.json` and
    /// above the `Check for Updates` switch, and removing it has to put the menu back
    /// the way it was. A row added above it without moving the constant would put the
    /// update row among the wrong entries (or fail the insert).
    #[test]
    fn the_update_row_lands_between_the_separator_and_the_update_switches() {
        let menu = TrayMenu::new(true, false, false, true, false).unwrap();
        let ids = |menu: &Menu| -> Vec<tray_icon::menu::MenuId> {
            menu.items().iter().map(|item| item.id().clone()).collect()
        };

        assert_eq!(menu.menu.items().len(), 11);
        assert_eq!(
            ids(&menu.menu)[UPDATE_ROW_POSITION],
            *menu.check_updates.id()
        );

        menu.menu.insert(&menu.update, UPDATE_ROW_POSITION).unwrap();
        assert_eq!(menu.menu.items().len(), 12);
        assert_eq!(ids(&menu.menu)[UPDATE_ROW_POSITION], *menu.update.id());
        assert_eq!(
            ids(&menu.menu)[UPDATE_ROW_POSITION + 1],
            *menu.check_updates.id()
        );

        menu.menu.remove(&menu.update).unwrap();
        assert_eq!(menu.menu.items().len(), 11);
        assert_eq!(
            ids(&menu.menu)[UPDATE_ROW_POSITION],
            *menu.check_updates.id()
        );
    }
}
