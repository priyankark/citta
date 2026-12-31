//! Keeps a Mac from idle-sleeping while Citta has work, using the system
//! `caffeinate` tool. Closing the lid, choosing Sleep, low battery and power
//! loss still win; no power setting is changed.
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

const CAFFEINATE: &str = "/usr/bin/caffeinate";
/// Covers result collection and follow-up tasks without restarting the helper.
const LINGER: Duration = Duration::from_secs(30);
const RETRY: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    /// Never affect sleep.
    Off,
    /// Prevent idle sleep only while this device runs or awaits Citta work.
    #[default]
    WhileWorking,
    /// Also stay reachable between tasks whenever external power is connected.
    Always,
}
impl Mode {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
    pub fn describe(self) -> &'static str {
        match self {
            Self::Off => "Citta does not affect sleep.",
            Self::WhileWorking => {
                "Citta prevents idle sleep while this Mac runs or awaits Citta work. An idle Mac can still sleep and will not receive new work until it wakes; use citta setup --keep-awake always to stay reachable on external power."
            }
            Self::Always => {
                "Citta keeps this Mac reachable while external power is connected, and prevents idle sleep during work on battery too."
            }
        }
    }
    /// -i prevents idle sleep on any power source; -s works only on external power.
    fn flags(self, working: bool) -> Option<&'static str> {
        match (self, working) {
            (Self::Off, _) | (Self::WhileWorking, false) => None,
            (Self::Always, false) => Some("-s"),
            (_, true) => Some("-is"),
        }
    }
}

pub struct KeepAwake {
    mode: Mode,
    program: PathBuf,
    state: Mutex<State>,
}
#[derive(Default)]
struct State {
    running_tasks: usize,
    working_until: Option<Instant>,
    helper: Option<(&'static str, Child)>,
    retry_at: Option<Instant>,
}
impl Default for KeepAwake {
    fn default() -> Self {
        Self::new(Mode::Off)
    }
}
impl KeepAwake {
    pub fn new(mode: Mode) -> Self {
        // Other platforms have no equivalent here; service managers own sleep policy.
        let mode = if cfg!(target_os = "macos") {
            mode
        } else {
            Mode::Off
        };
        Self::with_program(mode, Path::new(CAFFEINATE))
    }
    fn with_program(mode: Mode, program: &Path) -> Self {
        Self {
            mode,
            program: program.into(),
            state: Default::default(),
        }
    }
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
    /// Hold for one executing task. Takes effect before the task starts.
    pub fn task(self: &Arc<Self>) -> TaskHold {
        let mut state = self.lock();
        state.running_tasks += 1;
        self.sync(&mut state, Instant::now());
        drop(state);
        TaskHold(self.clone())
    }
    /// Called every second; `awaiting` means this device owns unfinished tasks.
    pub fn tick(&self, awaiting: bool) {
        self.tick_at(awaiting, Instant::now());
    }
    fn tick_at(&self, awaiting: bool, at: Instant) {
        let mut state = self.lock();
        if awaiting {
            state.working_until = Some(at + LINGER);
        }
        self.sync(&mut state, at);
    }
    pub fn release(&self) {
        stop(self.lock().helper.take());
    }
    fn sync(&self, state: &mut State, at: Instant) {
        let working = state.running_tasks > 0 || state.working_until.is_some_and(|t| at < t);
        let wanted = self.mode.flags(working);
        if let Some((_, child)) = &mut state.helper
            && !matches!(child.try_wait(), Ok(None))
        {
            tracing::warn!("keep-awake helper stopped unexpectedly");
            state.helper = None;
            state.retry_at = Some(at + RETRY);
        }
        if state.helper.as_ref().map(|(flags, _)| *flags) == wanted {
            return;
        }
        let Some(flags) = wanted else {
            stop(state.helper.take());
            return;
        };
        if state.retry_at.is_some_and(|t| at < t) {
            return;
        }
        // -w releases the assertion if the daemon dies without cleaning up.
        match Command::new(&self.program)
            .arg(flags)
            .arg("-w")
            .arg(std::process::id().to_string())
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => {
                state.retry_at = None;
                // Start the replacement first so there is no unprotected gap.
                stop(state.helper.replace((flags, child)));
            }
            Err(error) => {
                tracing::warn!(%error, "could not start keep-awake helper; this Mac may sleep during work");
                state.retry_at = Some(at + RETRY);
            }
        }
    }
}
impl Drop for KeepAwake {
    fn drop(&mut self) {
        self.release();
    }
}
fn stop(helper: Option<(&'static str, Child)>) {
    if let Some((_, mut child)) = helper {
        let _ = child.kill();
        let _ = child.wait();
    }
}

pub struct TaskHold(Arc<KeepAwake>);
impl Drop for TaskHold {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        state.running_tasks -= 1;
        // The next tick releases the helper after the linger period.
        state.working_until = Some(Instant::now() + LINGER);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn fixture(mode: Mode) -> (tempfile::TempDir, Arc<KeepAwake>) {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("helper");
        std::fs::write(&program, "#!/bin/sh\nexec /bin/sleep 60\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        let awake = Arc::new(KeepAwake::with_program(mode, &program));
        (dir, awake)
    }
    fn flags(awake: &KeepAwake) -> Option<&'static str> {
        awake.lock().helper.as_ref().map(|(flags, _)| *flags)
    }
    fn alive(pid: u32) -> bool {
        unsafe { libc::kill(pid as i32, 0) == 0 }
    }

    #[test]
    fn holds_through_overlapping_tasks_then_releases_after_linger() {
        let (_dir, awake) = fixture(Mode::WhileWorking);
        awake.tick(false);
        assert_eq!(flags(&awake), None);
        let (first, second) = (awake.task(), awake.task());
        let pid = awake.lock().helper.as_ref().unwrap().1.id();
        drop(first);
        awake.tick_at(false, Instant::now() + LINGER * 2);
        assert_eq!(flags(&awake), Some("-is"));
        drop(second);
        awake.tick(false);
        assert_eq!(awake.lock().helper.as_ref().unwrap().1.id(), pid);
        awake.tick_at(false, Instant::now() + LINGER * 2);
        assert_eq!(flags(&awake), None);
        assert!(!alive(pid), "helper must be stopped and reaped");
    }

    #[test]
    fn awaiting_remote_work_holds_the_origin() {
        let (_dir, awake) = fixture(Mode::WhileWorking);
        awake.tick(true);
        assert_eq!(flags(&awake), Some("-is"));
        awake.tick_at(false, Instant::now() + LINGER * 2);
        assert_eq!(flags(&awake), None);
    }

    #[test]
    fn always_stays_reachable_and_off_never_starts_a_helper() {
        let (_dir, awake) = fixture(Mode::Always);
        awake.tick(false);
        assert_eq!(flags(&awake), Some("-s"));
        let task = awake.task();
        assert_eq!(flags(&awake), Some("-is"));
        drop(task);
        awake.tick_at(false, Instant::now() + LINGER * 2);
        assert_eq!(flags(&awake), Some("-s"));
        awake.release();
        assert_eq!(flags(&awake), None);
        let (_dir, off) = fixture(Mode::Off);
        let _task = off.task();
        off.tick(true);
        assert_eq!(flags(&off), None);
    }

    #[test]
    fn missing_or_dead_helper_never_blocks_work_and_is_retried_later() {
        let missing = Arc::new(KeepAwake::with_program(
            Mode::WhileWorking,
            Path::new("/nonexistent/caffeinate"),
        ));
        let _task = missing.task();
        assert_eq!(flags(&missing), None);
        let (_dir, awake) = fixture(Mode::WhileWorking);
        let _task = awake.task();
        {
            let mut state = awake.lock();
            let child = &mut state.helper.as_mut().unwrap().1;
            child.kill().unwrap();
            child.wait().unwrap();
        }
        awake.tick(false);
        assert_eq!(flags(&awake), None);
        awake.tick_at(false, Instant::now() + RETRY * 2);
        assert_eq!(flags(&awake), Some("-is"));
    }

    #[test]
    fn default_mode_is_omitted_so_older_builds_can_still_read_the_config() {
        assert!(Mode::default().is_default());
        assert_eq!(
            serde_json::to_value(Mode::WhileWorking).unwrap(),
            "while-working"
        );
        assert!(serde_json::from_str::<Mode>("\"sometimes\"").is_err());
    }
}
