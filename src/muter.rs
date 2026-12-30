//! Core muting logic module
//!
//! The policy is one decision table (`decide`) applied to one reading of the mixer at a
//! time (`apply`). Nothing here holds an audio interface: the reading is plain rows, and
//! `AudioManager` is the only thing that writes a mute back.

use crate::audio::{AudioManager, AudioSession, Snapshot};
use crate::config::Config;
use crate::process::get_foreground_pid;
use parking_lot::RwLock;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long a state with no session behind it is kept, so a row does not flicker out of
/// the detected list the moment an app stops playing.
const STALE_AFTER: Duration = Duration::from_secs(30);

/// Represents the state of an audio-producing application
#[derive(Debug, Clone)]
pub struct AppAudioState {
    pub pid: u32,
    pub process_name: String,
    pub display_name: String,
    pub is_muted_by_us: bool,
    /// Mute state read the first time this session was seen, before this engine wrote
    /// anything to it. `restore_initial_mutes` puts every tracked session back to this
    /// on shutdown, so closing the app leaves the mixer as it was before it started.
    pub initial_muted: bool,
    pub last_seen: Instant,
    pub is_active: bool,
}

impl AppAudioState {
    fn from_row(row: &AudioSession) -> Self {
        Self {
            pid: row.process_id,
            process_name: row.process_name.clone(),
            display_name: row.display_name.clone(),
            is_muted_by_us: false,
            initial_muted: row.is_muted,
            last_seen: Instant::now(),
            is_active: true,
        }
    }
}

/// What one cycle should do to one session's mute state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Mute,
    Unmute,
    Leave,
}

/// The app owning the foreground window: the pid that owns the window, plus that process's
/// executable name when it could be resolved.
///
/// A session belongs to the foreground app when either matches. Matching only on the pid
/// muted a focused browser's own audio: Edge/Chrome play sound in an audio-service helper
/// process whose pid differs from the window's process but whose executable name is the
/// same, so YouTube (and every other tab) went silent while its browser was focused, in
/// Strict Focus Mode and in the Focused Apps trigger alike. The lists are keyed by
/// executable name too, so name membership is the app identity the rest of the config uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForegroundApp {
    pub pid: u32,
    /// Executable name of the window-owning process; `None` when it could not be resolved.
    pub name: Option<String>,
}

impl ForegroundApp {
    fn owns(&self, row: &AudioSession) -> bool {
        self.pid == row.process_id
            || self
                .name
                .as_deref()
                .is_some_and(|name| row.process_name.eq_ignore_ascii_case(name))
    }
}

/// Whether this cycle runs focus mode's strict "only the foreground app is audible"
/// policy. Strict Focus Mode runs it for every foreground app while Focus Mode is on;
/// otherwise Focus Mode only triggers it when the foreground app is listed in
/// `focused_apps` (so the Focused Apps list is the trigger list).
pub fn focus_policy_active(config: &Config, foreground_name: Option<&str>) -> bool {
    if !config.focus_mode {
        return false;
    }
    if config.strict_focus_mode {
        return true;
    }
    foreground_name.is_some_and(|name| config.focused_apps.contains(&name.to_lowercase()))
}

/// The whole policy, as a pure function of one session, the rule sets and the foreground
/// app: always-muted beats focus beats excluded beats foreground beats background, and
/// anything the rules say nothing about is left as the user had it.
///
/// `foreground` identifies the foreground app by pid and executable name; a session it
/// owns is the foreground app even when a helper process plays the sound.
///
/// `focus_active` is the cycle's answer from `focus_policy_active`: when true only the
/// foreground app stays audible, both allowlists are skipped, and always-muted apps still
/// stay quiet even when focused.
///
/// `muted_by_us` is whether this engine muted the session, so a rule only ever undoes its
/// own mute - a session muted by the user stays muted when muting is switched off.
pub fn decide(
    row: &AudioSession,
    config: &Config,
    foreground: Option<&ForegroundApp>,
    own_pid: u32,
    muted_by_us: bool,
    focus_active: bool,
) -> Action {
    if !config.muting_enabled {
        return if muted_by_us {
            Action::Unmute
        } else {
            Action::Leave
        };
    }
    if row.process_id == own_pid {
        return Action::Leave;
    }

    // One lowercased name per session: the rule sets are stored lowercased.
    let name = row.process_name.to_lowercase();
    if config.always_muted_apps.contains(&name) {
        // Stays muted even while it is the foreground app.
        return if row.is_muted {
            Action::Leave
        } else {
            Action::Mute
        };
    }
    if focus_active {
        // Only the focused app is audible. Both allowlists are deliberately skipped:
        // focus mode is the user asking for exactly one app at a time. A background app
        // already muted is left as it is, so its mute stays the user's own.
        if foreground.is_some_and(|app| app.owns(row)) {
            return Action::Unmute;
        }
        return if row.is_muted {
            Action::Leave
        } else {
            Action::Mute
        };
    }
    if config.excluded_apps.contains(&name) {
        return if muted_by_us {
            Action::Unmute
        } else {
            Action::Leave
        };
    }
    if foreground.is_some_and(|app| app.owns(row)) {
        // The active app is audible even if something else muted it.
        return Action::Unmute;
    }
    if row.is_muted {
        Action::Leave
    } else {
        Action::Mute
    }
}

/// Focus-mode inputs a cycle ran with. Compared each poll so a toggle or a list edit takes
/// effect on the next poll instead of waiting up to `session_refresh_interval` for an
/// unchanged foreground; the sets are behind `Arc`, so reading them copies no names.
#[derive(Clone, PartialEq, Eq)]
struct FocusRules {
    enabled: bool,
    strict: bool,
    focused_apps: Arc<HashSet<String>>,
}

impl FocusRules {
    fn from_config(config: &Config) -> Self {
        Self {
            enabled: config.focus_mode,
            strict: config.strict_focus_mode,
            focused_apps: config.focused_apps.clone(),
        }
    }
}

/// The core muting engine - optimized for minimal CPU usage
pub struct MuterEngine {
    audio_manager: Arc<AudioManager>,
    config: Arc<RwLock<Config>>,
    app_states: HashMap<u32, AppAudioState>,
    own_pid: u32,
    last_foreground_pid: Option<u32>,
    /// Focus rules the last cycle ran with.
    last_focus_rules: FocusRules,
    last_session_refresh: Instant,
    session_refresh_interval: Duration,
    /// Set once the captured pre-run mute state has been written back at shutdown; the
    /// next `apply` clears it because the engine is live again. Keeps the two shutdown
    /// cleanup paths and `Drop` from writing the mixer more than once.
    baseline_restored: bool,
}

impl MuterEngine {
    /// Creates a new MuterEngine
    pub fn new(config: Arc<RwLock<Config>>) -> Result<Self, Box<dyn std::error::Error>> {
        let audio_manager = Arc::new(AudioManager::new()?);
        let last_focus_rules = FocusRules::from_config(&config.read());

        Ok(Self {
            audio_manager,
            config,
            app_states: HashMap::new(),
            own_pid: std::process::id(),
            last_foreground_pid: None,
            last_focus_rules,
            last_session_refresh: Instant::now(),
            session_refresh_interval: Duration::from_secs(2), // Only refresh sessions every 2s
            baseline_restored: false,
        })
    }

    /// Gets the audio manager
    pub fn audio_manager(&self) -> Arc<AudioManager> {
        self.audio_manager.clone()
    }

    /// One poll: read the foreground window, then run a cycle if anything moved. An idle
    /// poll returns before it copies anything out of the config.
    pub fn update(&mut self) -> Result<UpdateResult, Box<dyn std::error::Error>> {
        let foreground_pid = get_foreground_pid();
        let foreground_changed = foreground_pid != self.last_foreground_pid;
        let focus_rules_changed =
            FocusRules::from_config(&self.config.read()) != self.last_focus_rules;

        if !foreground_changed
            && !focus_rules_changed
            && self.last_session_refresh.elapsed() < self.session_refresh_interval
        {
            return Ok(UpdateResult {
                foreground_pid,
                foreground_changed: false,
                active_sessions: self.app_states.len(),
                muted_count: self.muted_count(),
            });
        }

        // Refresh audio sessions (expensive COM operation), then decide on what it read.
        self.last_session_refresh = Instant::now();
        let snapshot = self.audio_manager.snapshot();
        Ok(self.apply(&snapshot, foreground_pid))
    }

    /// One cycle against a given reading of the mixer and foreground app: the decisions and
    /// the writes they imply. This is the whole engine minus the clock and the COM read,
    /// which is what makes the policy testable without a mixer.
    pub fn apply(&mut self, snapshot: &Snapshot, foreground_pid: Option<u32>) -> UpdateResult {
        // A new cycle means the engine is running again: re-arm the shutdown restore.
        self.baseline_restored = false;
        let previous_foreground_pid = self.last_foreground_pid;
        let foreground_changed = foreground_pid != previous_foreground_pid;
        self.last_foreground_pid = foreground_pid;

        let config = self.config.read();
        self.last_focus_rules = FocusRules::from_config(&config);
        let audio = self.audio_manager.clone();

        // A reading that came back empty is a failed reading, not an empty mixer: the
        // cached states stand in for it, with their mute state as far as it is known, so a
        // transient COM failure cannot silently unmute what this engine muted.
        let cached: Vec<AudioSession> = if snapshot.is_empty() {
            self.cached_rows(previous_foreground_pid)
        } else {
            Vec::new()
        };
        let rows: &[AudioSession] = if cached.is_empty() {
            &snapshot.rows
        } else {
            &cached
        };

        // Focus Mode's Focused Apps trigger and the foreground rule both key on the
        // foreground app's executable name. That name comes from the window-owning
        // process's own session row when it has one; a window-owning process with no
        // audio session (Edge's browser process) is resolved through the process lookup,
        // so the audio-service row it owns by name is still recognized as the foreground
        // app and stays audible.
        let foreground: Option<ForegroundApp> = foreground_pid.map(|pid| {
            let name = rows
                .iter()
                .find(|row| row.process_id == pid)
                .map(|row| row.process_name.clone())
                .or_else(|| crate::process::name(pid));
            ForegroundApp { pid, name }
        });
        let focus_active = focus_policy_active(
            &config,
            foreground.as_ref().and_then(|app| app.name.as_deref()),
        );

        let mut seen_pids = HashSet::with_capacity(rows.len());
        for row in rows {
            seen_pids.insert(row.process_id);

            let state = self
                .app_states
                .entry(row.process_id)
                .and_modify(|state| {
                    // A pid recycled by another executable is a new session with its own
                    // pre-run baseline; keeping the old one would restore the wrong mute.
                    if !state.process_name.eq_ignore_ascii_case(&row.process_name) {
                        *state = AppAudioState::from_row(row);
                    }
                })
                .or_insert_with(|| AppAudioState::from_row(row));

            state.last_seen = Instant::now();
            state.is_active = true;

            let muted_by_us = state.is_muted_by_us;
            match decide(
                row,
                &config,
                foreground.as_ref(),
                self.own_pid,
                muted_by_us,
                focus_active,
            ) {
                Action::Mute => {
                    let _ = audio.mute_process(row.process_id);
                    state.is_muted_by_us = true;
                }
                Action::Unmute => {
                    let _ = audio.unmute_process(row.process_id);
                    state.is_muted_by_us = false;
                }
                Action::Leave => {}
            }
        }

        // Unseen apps: inactive, and unmuted once if the mute was ours. Their session is
        // gone, so the write only matters for a process that is still alive.
        let now = Instant::now();
        self.app_states.retain(|pid, state| {
            if seen_pids.contains(pid) {
                return true;
            }
            state.is_active = false;
            if state.is_muted_by_us {
                let _ = audio.unmute_process(*pid);
                state.is_muted_by_us = false;
            }
            now.duration_since(state.last_seen) <= STALE_AFTER
        });

        UpdateResult {
            foreground_pid,
            foreground_changed,
            active_sessions: self.app_states.len(),
            muted_count: self.muted_count(),
        }
    }

    /// Active states as rows, for the cycle that has no fresh reading to work from.
    fn cached_rows(&self, previous_foreground_pid: Option<u32>) -> Vec<AudioSession> {
        self.app_states
            .values()
            .filter(|state| state.is_active)
            .map(|state| AudioSession {
                process_id: state.pid,
                process_name: state.process_name.clone(),
                display_name: state.display_name.clone(),
                // "Unknown" is read as muted when the mute is ours or the app just lost
                // focus, so deciding again cannot unmute an app we muted.
                is_muted: state.is_muted_by_us || previous_foreground_pid == Some(state.pid),
            })
            .collect()
    }

    /// Every tracked session's pre-run mute state as `(pid, was_muted)`.
    ///
    /// The baseline is the mute state of the first row a pid was seen with (captured
    /// before any write in that cycle), so it covers both apps we muted and apps the user
    /// had muted before the app started - including ones the foreground rule later
    /// unmuted. Only mute/unmute is ever restored; volume levels are never touched.
    fn restore_plan(&self) -> Vec<(u32, bool)> {
        self.app_states
            .values()
            .map(|state| (state.pid, state.initial_muted))
            .collect()
    }

    /// Writes every tracked session's mute state back to what it was before this app
    /// started muting, undoing whatever the rules changed while it ran.
    ///
    /// Best effort: a session that no longer exists has no live control in the audio
    /// cache and is skipped by `mute_process`/`unmute_process`, and a hard kill never
    /// reaches this code at all. Only `SetMute` is called here - never the volume APIs.
    /// Idempotent across the shutdown paths: a second call is a no-op until `apply` runs
    /// again.
    pub fn restore_initial_mutes(&mut self) {
        if self.baseline_restored {
            return;
        }
        self.baseline_restored = true;
        let audio = self.audio_manager.clone();
        let plan = self.restore_plan();
        for (pid, muted) in &plan {
            let _ = if *muted {
                audio.mute_process(*pid)
            } else {
                audio.unmute_process(*pid)
            };
        }
        for state in self.app_states.values_mut() {
            state.is_muted_by_us = false;
        }
        log::info!(
            "Restored initial mute state for {} tracked session(s)",
            plan.len()
        );
    }

    /// Unmutes all apps that we muted
    pub fn unmute_all(&mut self) {
        let audio = self.audio_manager.clone();
        for state in self.app_states.values_mut() {
            if state.is_muted_by_us {
                let _ = audio.unmute_process(state.pid);
                state.is_muted_by_us = false;
            }
        }
    }

    /// Gets the number of currently muted apps
    pub fn muted_count(&self) -> usize {
        self.app_states
            .values()
            .filter(|state| state.is_muted_by_us)
            .count()
    }

    /// Checks if a specific PID is muted by us
    #[allow(dead_code)]
    pub fn is_muted_by_us(&self, pid: u32) -> bool {
        self.app_states
            .get(&pid)
            .is_some_and(|state| state.is_muted_by_us)
    }
}

impl Drop for MuterEngine {
    fn drop(&mut self) {
        // Last-resort cleanup: early returns and unwinds that miss the explicit shutdown
        // path still put the mixer back to its pre-run mute state.
        self.restore_initial_mutes();
    }
}

/// Result of an update cycle
#[derive(Debug)]
#[allow(dead_code)]
pub struct UpdateResult {
    pub foreground_pid: Option<u32>,
    pub foreground_changed: bool,
    pub active_sessions: usize,
    pub muted_count: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(pid: u32, name: &str, muted: bool) -> AudioSession {
        AudioSession {
            process_id: pid,
            process_name: name.to_string(),
            display_name: name.to_string(),
            is_muted: muted,
        }
    }

    fn rules(excluded: &[&str], always_muted: &[&str]) -> Config {
        let mut config = Config::default();
        for name in excluded {
            config.insert_excluded_app(name);
        }
        for name in always_muted {
            config.insert_always_muted_app(name);
        }
        config
    }

    const OWN_PID: u32 = 99;

    fn fg(pid: u32, name: &str) -> ForegroundApp {
        ForegroundApp {
            pid,
            name: Some(name.to_string()),
        }
    }

    /// The purpose of the app in one assertion: the active app is audible and the rest are
    /// muted, whoever muted them before.
    #[test]
    fn the_foreground_app_is_audible_and_the_rest_are_muted() {
        let config = rules(&[], &[]);
        let foreground = fg(1, "game.exe");
        assert_eq!(
            decide(
                &row(1, "game.exe", false),
                &config,
                Some(&foreground),
                OWN_PID,
                false,
                false
            ),
            Action::Unmute
        );
        assert_eq!(
            decide(
                &row(1, "game.exe", true),
                &config,
                Some(&foreground),
                OWN_PID,
                true,
                false
            ),
            Action::Unmute
        );
        assert_eq!(
            decide(
                &row(2, "music.exe", false),
                &config,
                Some(&foreground),
                OWN_PID,
                false,
                false
            ),
            Action::Mute
        );
    }

    /// A browser plays media in an audio-service helper process with its own pid. The
    /// foreground app owns it by executable name: matching only on the pid muted a focused
    /// Edge/Chrome's own audio (YouTube) in both Strict Focus Mode and normal muting.
    #[test]
    fn the_foreground_app_owns_helper_processes_with_the_same_executable_name() {
        let mut config = rules(&["spotify.exe"], &[]);
        config.focus_mode = true;
        config.strict_focus_mode = true;
        let edge = fg(100, "msedge.exe");

        assert_eq!(
            decide(
                &row(200, "msedge.exe", false),
                &config,
                Some(&edge),
                OWN_PID,
                false,
                true
            ),
            Action::Unmute,
            "the focused browser's audio-service process must stay audible"
        );
        assert_eq!(
            decide(
                &row(201, "MSEDGE.EXE", false),
                &config,
                Some(&edge),
                OWN_PID,
                false,
                true
            ),
            Action::Unmute,
            "executable-name membership is case-insensitive, as in the lists"
        );
        assert_eq!(
            decide(
                &row(3, "Spotify.exe", false),
                &config,
                Some(&edge),
                OWN_PID,
                false,
                true
            ),
            Action::Mute
        );

        // Focus Mode off: the helper process is the foreground app, not a background app
        // to mute.
        let normal = Config::default();
        assert_eq!(
            decide(
                &row(200, "msedge.exe", false),
                &normal,
                Some(&edge),
                OWN_PID,
                false,
                false
            ),
            Action::Unmute
        );
    }

    /// Always-muted outranks the foreground rule; excluded outranks it in the other
    /// direction, and neither touches a mute it does not own.
    #[test]
    fn rule_sets_outrank_the_foreground() {
        let config = rules(&["spotify.exe"], &["steam.exe"]);
        let steam = fg(3, "Steam.exe");
        let other = fg(1, "game.exe");
        assert_eq!(
            decide(
                &row(3, "Steam.exe", false),
                &config,
                Some(&steam),
                OWN_PID,
                false,
                false
            ),
            Action::Mute,
            "an always-muted app must stay muted while focused"
        );
        assert_eq!(
            decide(
                &row(4, "Spotify.exe", true),
                &config,
                Some(&other),
                OWN_PID,
                false,
                false
            ),
            Action::Leave,
            "a mute we do not own is the user's"
        );
        assert_eq!(
            decide(
                &row(4, "spotify.exe", true),
                &config,
                Some(&other),
                OWN_PID,
                true,
                false
            ),
            Action::Unmute
        );
    }

    /// Turning muting off undoes this engine's mutes and nothing else.
    #[test]
    fn disabling_muting_only_undoes_our_own_mutes() {
        let config = Config {
            muting_enabled: false,
            ..Config::default()
        };
        let other = fg(1, "game.exe");
        assert_eq!(
            decide(
                &row(2, "music.exe", true),
                &config,
                Some(&other),
                OWN_PID,
                true,
                false
            ),
            Action::Unmute
        );
        assert_eq!(
            decide(
                &row(2, "music.exe", true),
                &config,
                Some(&other),
                OWN_PID,
                false,
                false
            ),
            Action::Leave
        );
    }

    /// Strict Focus Mode (with Focus Mode on) is the old strict policy: only the
    /// foreground app plays, excluded apps are ignored, always-muted still stays muted,
    /// and a mute the engine did not make stays the user's.
    #[test]
    fn strict_focus_mode_mutes_everything_but_the_foreground_even_excluded() {
        let mut config = rules(&["spotify.exe"], &["steam.exe"]);
        config.focus_mode = true;
        config.strict_focus_mode = true;
        assert!(focus_policy_active(&config, Some("anything.exe")));
        let game = fg(1, "game.exe");
        let spotify = fg(2, "spotify.exe");
        let steam = fg(3, "Steam.exe");

        assert_eq!(
            decide(
                &row(1, "game.exe", false),
                &config,
                Some(&game),
                OWN_PID,
                false,
                true
            ),
            Action::Unmute,
            "the foreground app must be audible in strict focus mode"
        );
        assert_eq!(
            decide(
                &row(2, "spotify.exe", false),
                &config,
                Some(&game),
                OWN_PID,
                false,
                true
            ),
            Action::Mute,
            "an excluded background app must be muted in strict focus mode"
        );
        assert_eq!(
            decide(
                &row(2, "spotify.exe", true),
                &config,
                Some(&spotify),
                OWN_PID,
                true,
                true
            ),
            Action::Unmute,
            "a focused app must be audible in strict focus mode"
        );
        assert_eq!(
            decide(
                &row(3, "Steam.exe", false),
                &config,
                Some(&steam),
                OWN_PID,
                false,
                true
            ),
            Action::Mute,
            "always-muted must still win over the focus rule"
        );
        assert_eq!(
            decide(
                &row(4, "chrome.exe", true),
                &config,
                Some(&game),
                OWN_PID,
                false,
                true
            ),
            Action::Leave,
            "a mute we do not own must not be taken over"
        );
    }

    /// Focus Mode without Strict Focus Mode only triggers when the foreground app is on
    /// the Focused Apps list; otherwise the normal excluded/foreground rules apply.
    #[test]
    fn focus_mode_triggers_only_for_focused_apps() {
        let mut config = rules(&["spotify.exe"], &["steam.exe"]);
        config.insert_focused_app("game.exe");
        config.focus_mode = true;

        assert!(focus_policy_active(&config, Some("Game.exe")));
        assert!(!focus_policy_active(&config, Some("chrome.exe")));
        assert!(!focus_policy_active(&config, None));

        // Focus Mode off disables both the trigger list and Strict Focus Mode.
        let mut off = config.clone();
        off.focus_mode = false;
        assert!(!focus_policy_active(&off, Some("game.exe")));
        off.strict_focus_mode = true;
        assert!(!focus_policy_active(&off, Some("chrome.exe")));

        let game = fg(1, "game.exe");
        let steam = fg(3, "Steam.exe");
        let chrome = fg(4, "chrome.exe");

        // Triggered by the focused app: an excluded background app is muted, and the
        // focused app itself stays audible even when it is also on the excluded list.
        assert_eq!(
            decide(
                &row(2, "spotify.exe", false),
                &config,
                Some(&game),
                OWN_PID,
                false,
                true
            ),
            Action::Mute,
            "an excluded background app must be muted while a focused app is foreground"
        );
        config.insert_excluded_app("game.exe");
        assert!(
            config.is_excluded("game.exe") && config.is_focused("game.exe"),
            "Excluded + Focused overlap must be allowed"
        );
        assert_eq!(
            decide(
                &row(1, "game.exe", false),
                &config,
                Some(&game),
                OWN_PID,
                false,
                true
            ),
            Action::Unmute
        );
        // Always-muted still wins while the trigger is active.
        assert_eq!(
            decide(
                &row(3, "Steam.exe", false),
                &config,
                Some(&steam),
                OWN_PID,
                false,
                true
            ),
            Action::Mute
        );
        // Not triggered: an excluded background app stays audible.
        assert_eq!(
            decide(
                &row(2, "spotify.exe", false),
                &config,
                Some(&chrome),
                OWN_PID,
                false,
                focus_policy_active(&config, Some("chrome.exe"))
            ),
            Action::Leave
        );
    }

    /// Config insert methods enforce Always Muted's exclusivity and allow the
    /// Excluded + Focused overlap focus mode relies on.
    #[test]
    fn focused_and_excluded_overlap_but_always_muted_is_exclusive() {
        let mut config = rules(&[], &[]);
        config.insert_excluded_app("game.exe");
        config.insert_focused_app("game.exe");
        assert!(config.is_excluded("game.exe") && config.is_focused("game.exe"));

        config.insert_always_muted_app("game.exe");
        assert!(config.is_always_muted("game.exe"));
        assert!(!config.is_excluded("game.exe"));
        assert!(!config.is_focused("game.exe"));
    }

    /// Strict Focus Mode over a real engine cycle: the foreground browser owns no audio
    /// session itself, and the YouTube sound is an `msedge.exe` audio-service row with a
    /// different pid. The foreground name comes from the process lookup, so the helper row
    /// stays audible; moving focus away mutes it as background.
    #[test]
    fn strict_focus_mode_keeps_the_focused_apps_browser_helper_audible() {
        let config = Arc::new(RwLock::new(Config::default()));
        {
            let mut cfg = config.write();
            cfg.focus_mode = true;
            cfg.strict_focus_mode = true;
        }
        let mut engine = MuterEngine::new(config).expect("engine");

        // The test process stands in for the window-owning browser process: it is running,
        // so `process::name` resolves it, and it has no audio row of its own.
        let browser_pid = std::process::id();
        let browser_name = crate::process::name(browser_pid).expect("own process name");
        let audio_service_pid = 4_242_424;
        let snapshot = Snapshot {
            rows: vec![
                row(audio_service_pid, &browser_name, false),
                row(7, "Spotify.exe", false),
            ],
        };

        engine.apply(&snapshot, Some(browser_pid));
        assert!(
            !engine.is_muted_by_us(audio_service_pid),
            "the focused app's audio-service process was muted in strict focus mode"
        );
        assert!(engine.is_muted_by_us(7), "a background app stayed audible");

        // Focus moves to another app: the helper process is background now.
        engine.apply(&snapshot, Some(7));
        assert!(
            engine.is_muted_by_us(audio_service_pid),
            "the helper process stayed audible after the browser lost focus"
        );
    }

    /// Toggling the focus settings remakes the mixer: Focus Mode only bites when the
    /// focused app is foreground, Strict Focus Mode bites for every foreground app, and
    /// turning both off restores the excluded app.
    #[test]
    fn toggling_focus_modes_remakes_the_mixer() {
        let config = Arc::new(RwLock::new(rules(&["spotify.exe"], &[])));
        config.write().insert_focused_app("game.exe");
        let mut engine = MuterEngine::new(config.clone()).expect("engine");
        let snapshot = Snapshot {
            rows: vec![
                row(1, "game.exe", false),
                row(2, "spotify.exe", false),
                row(3, "chrome.exe", false),
            ],
        };

        engine.apply(&snapshot, Some(1));
        assert!(!engine.is_muted_by_us(2), "excluded app muted too early");
        assert!(engine.is_muted_by_us(3));
        assert!(!engine.is_muted_by_us(1));

        // Focus Mode on: the focused foreground game triggers strict mode, muting the
        // excluded background app.
        config.write().focus_mode = true;
        engine.apply(&snapshot, Some(1));
        assert!(
            engine.is_muted_by_us(2),
            "focused app did not trigger focus mode"
        );

        // Foreground moves to chrome (not on the Focused Apps list): normal rules resume,
        // so the excluded app is audible again.
        engine.apply(&snapshot, Some(3));
        assert!(
            !engine.is_muted_by_us(2),
            "excluded app stayed muted off-trigger"
        );

        // Strict Focus Mode ignores the lists: chrome foreground is enough to mute Spotify.
        config.write().strict_focus_mode = true;
        engine.apply(&snapshot, Some(3));
        assert!(
            engine.is_muted_by_us(2),
            "strict focus mode left excluded app audible"
        );

        // Strict off + Focus Mode off: excluded app audible in the background again.
        config.write().strict_focus_mode = false;
        config.write().focus_mode = false;
        engine.apply(&snapshot, Some(1));
        assert!(!engine.is_muted_by_us(2), "excluded app stayed muted");
        assert!(engine.is_muted_by_us(3));
    }

    /// The engine itself, over a fabricated reading: no mixer, no window, no clock.
    #[test]
    fn a_cycle_decides_over_the_reading_it_is_given() {
        let engine_config = Arc::new(RwLock::new(rules(&["spotify.exe"], &[])));
        let mut engine = MuterEngine::new(engine_config).expect("engine");
        let snapshot = Snapshot {
            rows: vec![
                row(1, "game.exe", false),
                row(2, "music.exe", false),
                row(3, "spotify.exe", false),
                row(4, "steam.exe", false),
            ],
        };

        let result = engine.apply(&snapshot, Some(1));
        assert_eq!(result.active_sessions, 4);
        assert!(result.foreground_changed);

        let muted = |pid: u32| engine.is_muted_by_us(pid);
        assert!(!muted(1), "the foreground app was muted");
        assert!(muted(2), "a background app stayed audible");
        assert!(!muted(3), "an excluded app was muted");
        assert!(muted(4));
        assert_eq!(engine.muted_count(), 2);

        // The same reading again is a no-op: nothing is re-decided in a way that writes.
        let again = engine.apply(&snapshot, Some(1));
        assert!(!again.foreground_changed);
        assert_eq!(again.muted_count, 2);

        engine.unmute_all();
        assert_eq!(engine.muted_count(), 0);
    }

    /// An empty reading is a failed one: the cached states decide, so an app that loses its
    /// session - or a COM hiccup - does not resurrect a mute this engine made.
    #[test]
    fn an_empty_reading_keeps_our_mutes_in_place() {
        let engine_config = Arc::new(RwLock::new(Config::default()));
        let mut engine = MuterEngine::new(engine_config).expect("engine");
        engine.apply(
            &Snapshot {
                rows: vec![row(1, "game.exe", false), row(2, "music.exe", false)],
            },
            Some(1),
        );
        assert!(engine.is_muted_by_us(2));

        // Focus moves to an app with no session while the mixer cannot be read: the muted
        // app keeps the mute this engine owns, and nothing is unmuted by accident.
        engine.apply(&Snapshot::default(), Some(3));
        assert!(engine.is_muted_by_us(2), "the mute we own was dropped");
        assert!(!engine.is_muted_by_us(1));
    }

    /// Shutdown puts every tracked session back to the mute state it had before the first
    /// cycle wrote anything: apps we muted are audible again, and an app the user had
    /// muted stays muted even if the foreground rule unmuted it while the app ran.
    #[test]
    fn shutdown_restores_the_mute_state_from_before_the_app_started() {
        let config = Arc::new(RwLock::new(Config::default()));
        let mut engine = MuterEngine::new(config).expect("engine");
        let first = Snapshot {
            rows: vec![
                row(1, "game.exe", false),
                row(2, "music.exe", false),
                row(3, "user-muted.exe", true),
            ],
        };

        engine.apply(&first, Some(1));
        assert!(engine.is_muted_by_us(2), "background app was not muted");
        assert!(
            !engine.is_muted_by_us(3),
            "a mute we did not make was taken over"
        );

        // Foreground moves to the user-muted app: the foreground rule unmutes it, and sets
        // `is_muted_by_us` back to false, but the captured baseline still remembers.
        let after_focus = Snapshot {
            rows: vec![
                row(1, "game.exe", false),
                row(2, "music.exe", true),
                row(3, "user-muted.exe", false),
            ],
        };
        engine.apply(&after_focus, Some(3));
        assert!(!engine.is_muted_by_us(3));

        let plan: HashMap<u32, bool> = engine.restore_plan().into_iter().collect();
        assert_eq!(plan.get(&1), Some(&false), "untouched audible app");
        assert_eq!(plan.get(&2), Some(&false), "a mute we made must be undone");
        assert_eq!(
            plan.get(&3),
            Some(&true),
            "a mute the user had before startup must come back"
        );

        engine.restore_initial_mutes();
        assert_eq!(engine.muted_count(), 0, "nothing is ours after restore");
        assert!(engine
            .app_states
            .values()
            .all(|state| !state.is_muted_by_us));
        assert!(engine.baseline_restored);

        // The shutdown paths call restore more than once (muting thread, main, Drop); the
        // guard keeps that one write until the engine runs another cycle.
        engine.restore_initial_mutes();
        engine.apply(&first, Some(1));
        assert!(!engine.baseline_restored, "a new cycle re-arms the restore");
    }

    /// A recycled pid belongs to a different executable: it is a new session with a fresh
    /// pre-run baseline, never the old process's.
    #[test]
    fn a_recycled_pid_takes_the_new_sessions_initial_mute_state() {
        let config = Arc::new(RwLock::new(Config::default()));
        let mut engine = MuterEngine::new(config).expect("engine");
        engine.apply(
            &Snapshot {
                rows: vec![row(7, "first.exe", false)],
            },
            Some(7),
        );
        assert!(!engine.app_states[&7].initial_muted);

        engine.apply(
            &Snapshot {
                rows: vec![row(7, "second.exe", true)],
            },
            Some(7),
        );
        let state = &engine.app_states[&7];
        assert_eq!(state.process_name, "second.exe");
        assert!(
            state.initial_muted,
            "the new session's own pre-run mute was lost"
        );
        assert_eq!(engine.restore_plan(), vec![(7, true)]);
    }
}
