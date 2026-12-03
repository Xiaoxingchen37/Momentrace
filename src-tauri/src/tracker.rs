use crate::store::{now_ms, AppInfo, LiveStatus, Store, WidgetStatus};
use parking_lot::Mutex;
use std::{
    path::PathBuf,
    process,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};
use windows::{
    core::PWSTR,
    Win32::{
        Foundation::{CloseHandle, BOOL, HWND},
        System::Threading::{
            OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_FORMAT,
            PROCESS_QUERY_LIMITED_INFORMATION,
        },
        UI::{
            Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO},
            WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId},
        },
    },
};

#[derive(Default)]
struct Session {
    app: Option<AppInfo>,
    started_at: i64,
    last_checkpoint_at: i64,
    last_seen_at: i64,
    last_seen_mono: Option<Instant>,
    last_tick: Option<Instant>,
    pending_end_at: Option<i64>,
    paused: bool,
    manual_pause: bool,
}

pub struct Tracker {
    store: Arc<Store>,
    session: Mutex<Session>,
    idle_limit_seconds: AtomicU64,
}

impl Tracker {
    pub fn new(store: Arc<Store>) -> Arc<Self> {
        let idle_limit = store
            .settings()
            .map(|settings| settings.idle_minutes as u64 * 60)
            .unwrap_or(300);
        Arc::new(Self {
            store,
            session: Mutex::new(Session::default()),
            idle_limit_seconds: AtomicU64::new(idle_limit),
        })
    }

    pub fn start(self: &Arc<Self>) {
        let tracker = Arc::clone(self);
        thread::spawn(move || loop {
            tracker.tick();
            thread::sleep(Duration::from_secs(1));
        });
    }

    pub fn status(&self) -> LiveStatus {
        let session = self.session.lock();
        LiveStatus {
            tracking: !session.manual_pause,
            paused: session.paused,
            idle_seconds: idle_seconds(),
            current_app: session.app.clone(),
        }
    }

    pub fn widget_status(&self) -> Result<WidgetStatus, String> {
        let session = self.session.lock();
        let current_app = session.app.clone();
        let today_start = self.store.today_start_ms()?;
        let current_app_seconds = match current_app.as_ref() {
            Some(app) if !session.paused && !app.ignored => Some(
                self.store.today_app_seconds(&app.executable)?
                    + (now_ms() - session.started_at.max(today_start)).max(0) / 1000,
            ),
            _ => None,
        };
        Ok(WidgetStatus {
            tracking: !session.manual_pause,
            paused: session.paused,
            idle_seconds: idle_seconds(),
            current_app,
            current_app_seconds,
        })
    }

    pub fn set_idle_minutes(&self, minutes: u32) {
        self.idle_limit_seconds
            .store(minutes.clamp(1, 120) as u64 * 60, Ordering::Relaxed);
    }

    pub fn set_manual_pause(&self, paused: bool) {
        let mut session = self.session.lock();
        if paused {
            self.finish_at(&mut session, now_ms());
        }
        session.manual_pause = paused;
        session.paused = paused;
    }

    pub fn flush(&self) {
        let mut session = self.session.lock();
        self.finish_at(&mut session, now_ms());
    }

    pub fn clear_usage(&self) -> Result<(), String> {
        let mut session = self.session.lock();
        self.store.clear()?;
        session.app = None;
        session.started_at = 0;
        session.last_checkpoint_at = 0;
        session.pending_end_at = None;
        session.paused = session.manual_pause;
        Ok(())
    }

    pub fn delete_app_history(&self, executable: &str) -> Result<usize, String> {
        // Same lock order as tick/flush: no checkpoint can race the deletion or
        // write a pre-deletion in-memory segment back into the database.
        let mut session = self.session.lock();
        let deleted = self.store.delete_app_history(executable)?;
        if session
            .app
            .as_ref()
            .is_some_and(|app| app.executable == executable)
        {
            session.app = None;
            session.started_at = 0;
            session.last_checkpoint_at = 0;
            session.pending_end_at = None;
            session.paused = session.manual_pause;
        }
        Ok(deleted)
    }

    fn tick(&self) {
        let tick_at = Instant::now();
        let now = now_ms();
        let idle_limit = self.idle_limit_seconds.load(Ordering::Relaxed);
        let idle = idle_seconds();
        let mut session = self.session.lock();
        let interrupted = session
            .last_tick
            .replace(tick_at)
            .is_some_and(|last| tick_at.duration_since(last) > Duration::from_secs(5));
        if session.pending_end_at.is_some() && !self.finish_at(&mut session, now) {
            return;
        }
        if interrupted && session.app.is_some() {
            let end = (session.last_seen_at + 1_000)
                .min(now)
                .max(session.started_at);
            if !self.finish_at(&mut session, end) {
                return;
            }
            session.paused = true;
        }
        // Wall-clock changes (manual time steps, time-service jumps) distort
        // durations far beyond what monotonic time can explain. When the clock
        // jumps forward the extra duration is not real usage; when it jumps
        // backward the computed end would be future-dated. Either way the
        // current segment is ended and re-anchored at the corrected instant.
        if session.app.is_some() && session.last_seen_mono.is_some() {
            let last_mono = session.last_seen_mono.unwrap();
            let mono_elapsed_ms = tick_at.duration_since(last_mono).as_millis() as i128;
            let wall_elapsed_ms = now as i128 - session.last_seen_at as i128;
            if wall_clock_jumped(wall_elapsed_ms, mono_elapsed_ms) {
                let estimated_end = session
                    .last_seen_at
                    .saturating_add(mono_elapsed_ms.max(1_000) as i64);
                let end = estimated_end.max(session.started_at).min(now);
                if !self.finish_at(&mut session, end) {
                    return;
                }
                session.last_seen_at = now;
                session.last_seen_mono = Some(tick_at);
                session.started_at = now;
                session.last_checkpoint_at = now;
                session.paused = false;
                return;
            }
        }
        session.last_seen_at = now;
        session.last_seen_mono = Some(tick_at);
        if session.manual_pause {
            if !session.paused {
                self.finish_at(&mut session, now);
                session.paused = true;
            }
            return;
        }
        let current = foreground_app()
            .filter(|(process_id, _, _, _)| *process_id != process::id())
            .and_then(|(_, executable, display_name, process_path)| {
                self.store
                    .rule_for(&executable, &display_name, &process_path)
                    .ok()
            });
        let Some(current) = current else {
            if !session.paused {
                let ended_at = if idle >= idle_limit {
                    idle_pause_end(
                        now,
                        idle,
                        idle_limit,
                        session
                            .app
                            .as_ref()
                            .is_some_and(|app| app.continue_tracking_while_idle),
                    )
                } else {
                    now
                };
                self.finish_at(&mut session, ended_at);
            }
            session.paused = true;
            return;
        };
        let app_changed = session
            .app
            .as_ref()
            .is_some_and(|app| app.executable.as_str() != current.executable.as_str());
        if !session.paused && app_changed {
            if !self.finish_at(&mut session, now) {
                return;
            }
            session.paused = true;
        }
        if should_pause_for_idle(&current, idle, idle_limit) {
            if !session.paused {
                let active_until = idle_pause_end(
                    now,
                    idle,
                    idle_limit,
                    session
                        .app
                        .as_ref()
                        .is_some_and(|app| app.continue_tracking_while_idle),
                );
                if !self.finish_at(&mut session, active_until) {
                    return;
                }
                session.paused = true;
            }
            return;
        }
        let same_app = session.app.as_ref().is_some_and(|app| {
            app.executable.as_str() == current.executable.as_str()
                && app.process_path.as_str() == current.process_path.as_str()
        });
        if same_app && !session.paused {
            if session
                .app
                .as_ref()
                .is_some_and(|app| app.ignored != current.ignored)
            {
                if !self.finish_at(&mut session, now) {
                    return;
                }
                session.app = Some(current);
                session.started_at = now;
                session.last_checkpoint_at = now;
                return;
            }
            session.app = Some(current);
            self.checkpoint(&mut session);
            return;
        }
        if !session.paused && session.app.is_some() {
            if !self.finish_at(&mut session, now) {
                return;
            }
            session.paused = true;
        }
        session.app = Some(current);
        session.started_at = now;
        session.last_checkpoint_at = session.started_at;
        session.paused = false;
    }

    fn checkpoint(&self, session: &mut Session) {
        const CHECKPOINT_INTERVAL_MS: i64 = 30_000;
        let now = now_ms();
        if now - session.last_checkpoint_at < CHECKPOINT_INTERVAL_MS {
            return;
        }
        if let Some(app) = session.app.as_ref() {
            match self.store.append_session(app, session.started_at, now) {
                Ok(()) => {
                    session.started_at = now;
                    session.last_checkpoint_at = now;
                }
                Err(err) => eprintln!("Unable to checkpoint usage session: {err}"),
            }
        }
    }

    fn finish_at(&self, session: &mut Session, ended_at: i64) -> bool {
        let ended_at = session.pending_end_at.unwrap_or(ended_at);
        if let Some(app) = session.app.as_ref() {
            if let Err(err) = self.store.append_session(app, session.started_at, ended_at) {
                session.pending_end_at = Some(ended_at);
                eprintln!("Unable to finish usage session: {err}");
                return false;
            }
        }
        session.app = None;
        session.started_at = 0;
        session.last_checkpoint_at = 0;
        session.pending_end_at = None;
        true
    }
}

fn wall_clock_jumped(wall_elapsed_ms: i128, mono_elapsed_ms: i128) -> bool {
    (wall_elapsed_ms - mono_elapsed_ms).abs() > 3_000
}

fn should_pause_for_idle(app: &AppInfo, idle_seconds: u64, idle_limit_seconds: u64) -> bool {
    idle_seconds >= idle_limit_seconds && !app.continue_tracking_while_idle
}

fn idle_pause_end(
    now: i64,
    idle_seconds: u64,
    idle_limit_seconds: u64,
    previously_continued: bool,
) -> i64 {
    if previously_continued {
        return now;
    }
    let inactive_ms = idle_seconds
        .saturating_sub(idle_limit_seconds)
        .saturating_mul(1_000)
        .min(i64::MAX as u64) as i64;
    now.saturating_sub(inactive_ms)
}

fn idle_seconds() -> u64 {
    unsafe {
        let mut input = LASTINPUTINFO {
            cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
            dwTime: 0,
        };
        if GetLastInputInfo(&mut input).as_bool() {
            let elapsed = (windows::Win32::System::SystemInformation::GetTickCount() as u32)
                .wrapping_sub(input.dwTime);
            return (elapsed / 1000) as u64;
        }
    }
    0
}

fn foreground_app() -> Option<(u32, String, String, String)> {
    unsafe {
        let window: HWND = GetForegroundWindow();
        if window.0.is_null() {
            return None;
        }
        let mut process_id = 0;
        GetWindowThreadProcessId(window, Some(&mut process_id));
        if process_id == 0 {
            return None;
        }
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, BOOL(0), process_id).ok()?;
        // Windows paths are almost always well under MAX_PATH; the retry covers
        // the rare long-path case without allocating 64 KB every second.
        let mut buffer = vec![0u16; 260];
        let path = loop {
            let mut length = buffer.len() as u32;
            let query = QueryFullProcessImageNameW(
                process,
                PROCESS_NAME_FORMAT(0),
                PWSTR(buffer.as_mut_ptr()),
                &mut length,
            );
            if query.is_ok() {
                break String::from_utf16_lossy(&buffer[..length as usize]);
            }
            if buffer.len() >= 32_768 {
                let _ = CloseHandle(process);
                return None;
            }
            buffer.resize(buffer.len() * 4, 0);
        };
        let _ = CloseHandle(process);
        let path = PathBuf::from(path);
        let executable = path.file_name()?.to_string_lossy().to_string();
        let display_name = path
            .file_stem()
            .unwrap_or_else(|| path.as_os_str())
            .to_string_lossy()
            .to_string();
        Some((
            process_id,
            executable,
            display_name,
            path.to_string_lossy().to_string(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_app(executable: &str) -> AppInfo {
        AppInfo {
            executable: executable.into(),
            display_name: executable.into(),
            process_path: format!("C:\\{executable}"),
            category: "其他".into(),
            ignored: false,
            continue_tracking_while_idle: false,
        }
    }

    #[test]
    fn delete_app_history_discards_target_pending_session_and_allows_new_usage() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        let tracker = Tracker::new(Arc::clone(&store));
        let now = now_ms();
        let app = test_app("test.exe");
        let other = test_app("other.exe");
        store.rule_for(&app.executable, &app.display_name, &app.process_path).unwrap();
        store.append_session(&app, now - 20_000, now - 10_000).unwrap();
        store.append_session(&other, now - 30_000, now - 20_000).unwrap();
        {
            let mut session = tracker.session.lock();
            session.app = Some(app.clone());
            session.started_at = now - 10_000;
            session.pending_end_at = Some(now);
        }
        assert_eq!(tracker.delete_app_history("test.exe").unwrap(), 1);
        tracker.flush();
        assert!(tracker.session.lock().pending_end_at.is_none());
        assert!(tracker.session.lock().app.is_none());
        assert!(tracker.status().tracking);
        assert_eq!(store.all_summary().unwrap().total_seconds, 10);
        assert_eq!(store.rules().unwrap()[0].last_used_at, None);
        // Deletion is not an ignore policy: future use can be tracked normally.
        store.append_session(&app, now, now + 3_000).unwrap();
        assert_eq!(store.all_summary().unwrap().total_seconds, 13);
    }

    #[test]
    fn deleting_one_app_does_not_reset_another_apps_in_memory_session() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        let tracker = Tracker::new(Arc::clone(&store));
        let now = now_ms();
        {
            let mut session = tracker.session.lock();
            session.app = Some(test_app("other.exe"));
            session.started_at = now - 5_000;
            session.pending_end_at = Some(now);
        }
        tracker.delete_app_history("test.exe").unwrap();
        assert_eq!(tracker.session.lock().started_at, now - 5_000);
        assert_eq!(tracker.session.lock().pending_end_at, Some(now));
        tracker.flush();
        assert_eq!(store.all_summary().unwrap().total_seconds, 5);
    }

    #[test]
    fn failed_history_deletion_does_not_discard_pending_usage() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        let tracker = Tracker::new(Arc::clone(&store));
        let now = now_ms();
        let app = test_app("test.exe");
        store.append_session(&app, now - 10_000, now - 5_000).unwrap();
        let connection = rusqlite::Connection::open(directory.path().join("momentrace.sqlite3")).unwrap();
        connection.execute_batch("CREATE TRIGGER block_delete BEFORE DELETE ON sessions BEGIN SELECT RAISE(ABORT, 'test failure'); END;").unwrap();
        {
            let mut session = tracker.session.lock();
            session.app = Some(app);
            session.started_at = now - 5_000;
            session.pending_end_at = Some(now);
            session.manual_pause = true;
            session.paused = true;
        }
        assert!(tracker.delete_app_history("test.exe").is_err());
        assert_eq!(tracker.session.lock().pending_end_at, Some(now));
        connection.execute_batch("DROP TRIGGER block_delete;").unwrap();
        tracker.delete_app_history("test.exe").unwrap();
        assert!(!tracker.status().tracking);
        assert!(tracker.status().paused);
        tracker.flush();
        assert_eq!(store.all_summary().unwrap().total_seconds, 0);
    }

    #[test]
    fn per_app_idle_policy_controls_automatic_pause() {
        let mut app = AppInfo {
            executable: "test.exe".into(),
            display_name: "Test".into(),
            process_path: "C:\\test.exe".into(),
            category: "其他".into(),
            ignored: false,
            continue_tracking_while_idle: false,
        };
        assert!(!should_pause_for_idle(&app, 299, 300));
        assert!(should_pause_for_idle(&app, 300, 300));

        app.continue_tracking_while_idle = true;
        assert!(!should_pause_for_idle(&app, 3_600, 300));
        assert_eq!(idle_pause_end(1_000_000, 360, 300, false), 940_000);
        assert_eq!(idle_pause_end(1_000_000, 360, 300, true), 1_000_000);
    }

    #[test]
    fn clock_jump_detection_distinguishes_steps_and_drift() {
        assert!(wall_clock_jumped(60 * 60 * 1_000, 1_000)); // forward manual step
        assert!(wall_clock_jumped(-60 * 60 * 1_000, 1_000)); // backward step
        assert!(wall_clock_jumped(3 * 60 * 1_000, 1_000)); // forward NTP jump
        assert!(wall_clock_jumped(29 * 60 * 1_000, 30 * 60 * 1_000)); // wall set back 1 min
        assert!(!wall_clock_jumped(1_200, 1_000)); // small drift
        assert!(!wall_clock_jumped(30 * 60 * 1_000 - 1_500, 30 * 60 * 1_000)); // sleep resume
    }

    #[test]
    fn clear_usage_discards_pending_session() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        let tracker = Tracker::new(Arc::clone(&store));
        let now = now_ms();
        let app = AppInfo {
            executable: "test.exe".into(),
            display_name: "Test".into(),
            process_path: "C:\\test.exe".into(),
            category: "其他".into(),
            ignored: false,
            continue_tracking_while_idle: false,
        };
        store
            .append_session(&app, now - 10_000, now - 5_000)
            .unwrap();
        {
            let mut session = tracker.session.lock();
            session.app = Some(app);
            session.started_at = now - 5_000;
            session.last_checkpoint_at = now - 5_000;
            session.pending_end_at = Some(now);
        }

        tracker.clear_usage().unwrap();
        tracker.flush();

        assert_eq!(store.today_app_seconds("test.exe").unwrap(), 0);
    }
}
