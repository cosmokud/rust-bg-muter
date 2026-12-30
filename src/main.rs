//! Rust Background Muter - A lightweight Windows tray application
//!
//! Automatically mutes background applications with minimal resource usage.
//! Target: <0.2% CPU, <5MB RAM, 0 VRAM

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod config;
mod confirm_dialog;
mod field;
mod icon_cache;
mod mixer_reset;
mod muter;
mod od_controls;
mod process;
mod settings_dialog;
mod shell;
mod single_instance;
mod startup;
mod theme;
mod tray;

use config::Config;
use muter::MuterEngine;
use parking_lot::RwLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use tray::{SystemTray, TrayCommand};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};

/// Application entry point
fn main() {
    // Initialize logging (minimal in release)
    #[cfg(debug_assertions)]
    {
        env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
            .format_timestamp_millis()
            .init();
    }

    log::info!("Rust Background Muter starting (lightweight mode)...");

    // One instance only: a second launch just brings the running window forward, the way
    // a taskbar button would. Exit silently when there is nothing to show yet.
    if !single_instance::acquire() {
        log::info!("Another instance is running; focusing it");
        let title = settings_dialog::window_title();
        let _ = single_instance::focus_existing(&title);
        return;
    }

    // Load configuration
    let config = Arc::new(RwLock::new(Config::load()));
    log::info!("Configuration loaded");

    // Apply startup registry setting
    {
        let start_with_windows = config.read().start_with_windows;
        if let Err(e) = startup::apply_startup_setting(start_with_windows) {
            log::warn!("Failed to apply startup setting: {}", e);
        }
    }

    // Shared state
    let should_exit = Arc::new(AtomicBool::new(false));
    let muting_enabled = Arc::new(AtomicBool::new(config.read().muting_enabled));

    // Create muter engine
    let engine = match MuterEngine::new(config.clone()) {
        Ok(e) => Arc::new(RwLock::new(e)),
        Err(e) => {
            log::error!("Failed to create muter engine: {}", e);
            return;
        }
    };

    // Start background muting thread
    let muting_thread = {
        let config = config.clone();
        let engine = engine.clone();
        let should_exit = should_exit.clone();
        let muting_enabled = muting_enabled.clone();

        thread::spawn(move || {
            // Initialize COM for audio operations
            unsafe {
                let _ = CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
            }

            log::info!("Muting thread started");

            while !should_exit.load(Ordering::Relaxed) {
                // Only do work if muting is enabled
                if muting_enabled.load(Ordering::Relaxed) {
                    if let Some(mut eng) = engine.try_write() {
                        if let Err(e) = eng.update() {
                            log::error!("Muter update error: {}", e);
                        }
                    }
                }

                // Sleep for poll interval (longer = less CPU)
                let poll_ms = config.read().poll_interval_ms;
                thread::sleep(Duration::from_millis(poll_ms));
            }

            // Cleanup: put the mixer's mute state back to what it was before this app
            // started (only mute/unmute; volume levels are left untouched).
            if let Some(mut eng) = engine.try_write() {
                eng.restore_initial_mutes();
            }

            unsafe {
                CoUninitialize();
            }

            log::info!("Muting thread stopped");
        })
    };

    // Run tray application on main thread (COM apartment-threaded for UI)
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }

    run_tray_loop(
        config.clone(),
        engine.clone(),
        should_exit.clone(),
        muting_enabled.clone(),
    );

    // Signal exit and wait for muting thread
    should_exit.store(true, Ordering::SeqCst);
    let _ = muting_thread.join();

    // Final cleanup (safety net if the muting thread could not take the lock)
    if let Some(mut eng) = engine.try_write() {
        eng.restore_initial_mutes();
    }

    unsafe {
        CoUninitialize();
    }

    log::info!("Rust Background Muter shutdown complete");
}

/// Main tray message loop - blocks until exit
fn run_tray_loop(
    config: Arc<RwLock<Config>>,
    engine: Arc<RwLock<MuterEngine>>,
    should_exit: Arc<AtomicBool>,
    muting_enabled: Arc<AtomicBool>,
) {
    let (focus_mode, strict_focus_mode) = {
        let cfg = config.read();
        (cfg.focus_mode, cfg.strict_focus_mode)
    };
    let mut tray = match SystemTray::new(
        muting_enabled.load(Ordering::Relaxed),
        focus_mode,
        strict_focus_mode,
    ) {
        Ok(t) => t,
        Err(e) => {
            log::error!("Failed to create system tray: {}", e);
            return;
        }
    };

    log::info!("System tray initialized");

    // Message pump with minimal CPU usage
    loop {
        // Process Windows messages (blocking with timeout for efficiency)
        if !tray.pump_messages(Duration::from_millis(500)) {
            break;
        }

        // Check for exit signal from other threads
        if should_exit.load(Ordering::Relaxed) {
            break;
        }

        // Process tray commands
        while let Some(cmd) = tray.poll_command() {
            match cmd {
                TrayCommand::ToggleMuting => {
                    let (enabled, focus_mode, strict_focus_mode) = {
                        let mut cfg = config.write();
                        (cfg.toggle_muting(), cfg.focus_mode, cfg.strict_focus_mode)
                    };
                    muting_enabled.store(enabled, Ordering::SeqCst);
                    tray.update_state(enabled, focus_mode, strict_focus_mode);

                    // If disabling, unmute everything immediately
                    if !enabled {
                        if let Some(mut eng) = engine.try_write() {
                            eng.unmute_all();
                        }
                    }

                    log::info!("Muting toggled: {}", enabled);
                }
                TrayCommand::ToggleFocusMode => {
                    let (focus_mode, strict_focus_mode, enabled) = {
                        let mut cfg = config.write();
                        let focus_mode = cfg.toggle_focus_mode();
                        (focus_mode, cfg.strict_focus_mode, cfg.muting_enabled)
                    };
                    muting_enabled.store(enabled, Ordering::SeqCst);
                    tray.update_state(enabled, focus_mode, strict_focus_mode);
                    log::info!("Focus mode toggled: {}", focus_mode);
                }
                TrayCommand::ToggleStrictFocusMode => {
                    let (focus_mode, strict_focus_mode, enabled) = {
                        let mut cfg = config.write();
                        let strict_focus_mode = cfg.toggle_strict_focus_mode();
                        (cfg.focus_mode, strict_focus_mode, cfg.muting_enabled)
                    };
                    muting_enabled.store(enabled, Ordering::SeqCst);
                    tray.update_state(enabled, focus_mode, strict_focus_mode);
                    log::info!("Strict focus mode toggled: {}", strict_focus_mode);
                }
                TrayCommand::MuteAllNow => {
                    // Reuse the existing toggling path: enable muting and let the engine
                    // apply it on its next poll instead of duplicating engine work here.
                    let (enabled, focus_mode, strict_focus_mode) = {
                        let mut cfg = config.write();
                        cfg.set_muting(true);
                        (true, cfg.focus_mode, cfg.strict_focus_mode)
                    };
                    muting_enabled.store(enabled, Ordering::SeqCst);
                    tray.update_state(enabled, focus_mode, strict_focus_mode);
                    log::info!("Mute-all requested from tray");
                }
                TrayCommand::OpenSettings => {
                    // Clone the Arc out before opening: dialog blocks the tray loop while
                    // muting thread try_writes every poll; never hold the engine lock here.
                    let audio_manager = engine.read().audio_manager();
                    // Open native Win32 settings dialog
                    settings_dialog::open_settings_dialog(
                        config.clone(),
                        muting_enabled.clone(),
                        audio_manager,
                    );

                    // Sync settings after the dialog closes (user may have changed them)
                    let (new_enabled, focus_mode, strict_focus_mode) = {
                        let cfg = config.read();
                        (cfg.muting_enabled, cfg.focus_mode, cfg.strict_focus_mode)
                    };
                    muting_enabled.store(new_enabled, Ordering::SeqCst);
                    tray.update_state(new_enabled, focus_mode, strict_focus_mode);

                    // If muting was disabled, unmute everything
                    if !new_enabled {
                        if let Some(mut eng) = engine.try_write() {
                            eng.unmute_all();
                        }
                    }
                }
                TrayCommand::EditConfig => {
                    shell::open_config_in_default_editor();
                }
                TrayCommand::Exit => {
                    should_exit.store(true, Ordering::SeqCst);
                    break;
                }
            }
        }

        if should_exit.load(Ordering::Relaxed) {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_config_load_save() {
        let config = Config::default();
        assert!(config.muting_enabled);
    }
}
