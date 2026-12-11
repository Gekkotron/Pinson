//! Stopping within a deadline.
//!
//! On SIGTERM or Ctrl-C the server stops taking connections and lets open
//! requests finish, for at most [`GRACE`]. Whatever still runs then is
//! logged ([`still_running`]) and dropped with the runtime, which has
//! [`DROP_TASKS`] for it: dropping a task drops its child processes, and
//! every child is spawned with `kill_on_drop(true)`. If even that hangs, the
//! process exits at [`HARD_EXIT`], before `docker stop` sends SIGKILL (10 s).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::oneshot;

/// How long open requests get to finish after the shutdown signal.
pub const GRACE: Duration = Duration::from_secs(6);
/// How long the runtime gets to drop its tasks after [`GRACE`].
pub const DROP_TASKS: Duration = Duration::from_secs(1);
/// When the process exits whatever happens, counted from the signal.
pub const HARD_EXIT: Duration = Duration::from_secs(8);

/// Counts of things that are running, by name.
#[derive(Default)]
pub struct Registry(Mutex<BTreeMap<&'static str, usize>>);

static RUNNING: Registry = Registry(Mutex::new(BTreeMap::new()));

impl Registry {
    /// Counts one `name` until the returned guard is dropped.
    pub fn track(&'static self, name: &'static str) -> Running {
        *self.lock().entry(name).or_default() += 1;
        Running {
            registry: self,
            name,
        }
    }

    /// "1 WebSocket, 2 ffmpeg"; "nothing" when nothing runs.
    pub fn describe(&self) -> String {
        let counts = self.lock();
        if counts.is_empty() {
            return "nothing".into();
        }
        counts
            .iter()
            .map(|(name, n)| format!("{n} {name}"))
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<&'static str, usize>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// One running thing, counted in its [`Registry`] while it lives.
#[must_use = "it stops counting when dropped"]
pub struct Running {
    registry: &'static Registry,
    name: &'static str,
}

impl Drop for Running {
    fn drop(&mut self) {
        let mut counts = self.registry.lock();
        if let Some(n) = counts.get_mut(self.name) {
            *n -= 1;
            if *n == 0 {
                counts.remove(self.name);
            }
        }
    }
}

/// Counts one `name` (a child process, a WebSocket) for the shutdown log
/// until the guard is dropped.
pub fn running(name: &'static str) -> Running {
    RUNNING.track(name)
}

/// What is still running, for the shutdown log.
pub fn still_running() -> String {
    RUNNING.describe()
}

/// Middleware counting the requests being answered (a streamed body counts
/// until its headers are sent).
pub async fn count_requests(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let _running = running("HTTP request");
    next.run(request).await
}

/// The deadline's two ends: [`Clock::start`] when the signal arrives, and
/// [`Expired::wait`] that resolves `grace` later.
pub fn deadline(
    grace: Duration,
    hard: Duration,
    on_hard: impl FnOnce() + Send + 'static,
) -> (Clock, Expired) {
    let (tx, rx) = oneshot::channel();
    let start: StartFn = Box::new(move || {
        // An OS thread: it keeps time even if every runtime worker is stuck.
        let spawned = std::thread::Builder::new()
            .name("pinson-shutdown".into())
            .spawn(move || {
                std::thread::sleep(grace);
                let _ = tx.send(());
                std::thread::sleep(hard.saturating_sub(grace));
                on_hard();
            });
        if let Err(e) = spawned {
            tracing::warn!("the shutdown deadline is off: {e}");
        }
    });
    (Clock(Arc::new(Mutex::new(Some(start)))), Expired(rx))
}

/// Starts the deadline; only the first [`Clock::start`] counts.
#[derive(Clone)]
pub struct Clock(Arc<Mutex<Option<StartFn>>>);

type StartFn = Box<dyn FnOnce() + Send>;

impl Clock {
    pub fn start(&self) {
        let start = self.0.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(start) = start {
            start();
        }
    }
}

/// Resolves once the grace period after [`Clock::start`] is over.
pub struct Expired(oneshot::Receiver<()>);

impl Expired {
    pub async fn wait(self) {
        if self.0.await.is_err() {
            // The clock was dropped without starting: no deadline.
            std::future::pending::<()>().await;
        }
    }
}

/// The last resort at [`HARD_EXIT`]: logs and exits without cleaning up.
pub fn hard_exit() {
    tracing::error!(
        "still not stopped {} s after the signal (running: {}): exiting now",
        HARD_EXIT.as_secs(),
        still_running()
    );
    std::process::exit(1);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Instant;

    fn registry() -> &'static Registry {
        Box::leak(Box::default())
    }

    #[test]
    fn describe_counts_what_runs() {
        let r = registry();
        assert_eq!(r.describe(), "nothing");
        let a = r.track("ffmpeg");
        let b = r.track("ffmpeg");
        let ws = r.track("WebSocket");
        assert_eq!(r.describe(), "1 WebSocket, 2 ffmpeg");
        drop(a);
        drop(ws);
        assert_eq!(r.describe(), "1 ffmpeg");
        drop(b);
        assert_eq!(r.describe(), "nothing");
    }

    #[tokio::test]
    async fn expires_after_grace_then_runs_the_hard_exit() {
        let (hard_tx, hard_rx) = mpsc::channel();
        let (clock, expired) = deadline(
            Duration::from_millis(100),
            Duration::from_millis(300),
            move || hard_tx.send(Instant::now()).unwrap(),
        );
        let started = Instant::now();
        clock.start();
        clock.start(); // only the first start counts
        expired.wait().await;
        let grace = started.elapsed();
        assert!(grace >= Duration::from_millis(100), "{grace:?}");
        assert!(grace < Duration::from_millis(250), "{grace:?}");
        let hard = hard_rx.recv_timeout(Duration::from_secs(2)).unwrap() - started;
        assert!(hard >= Duration::from_millis(300), "{hard:?}");
        assert!(hard_rx.recv_timeout(Duration::from_millis(400)).is_err());
    }

    #[tokio::test]
    async fn no_deadline_until_started() {
        let (clock, expired) = deadline(Duration::ZERO, Duration::ZERO, || {});
        let waited = tokio::time::timeout(Duration::from_millis(200), expired.wait()).await;
        assert!(waited.is_err(), "expired without a start");
        drop(clock);
    }

    #[test]
    fn hard_exit_comes_before_docker_kills() {
        assert!(GRACE + DROP_TASKS <= HARD_EXIT);
        assert!(HARD_EXIT < Duration::from_secs(10));
    }

    /// Every child process is killed when its owner drops it: each
    /// `Command::new` outside tests sets `kill_on_drop(true)` before it runs.
    #[test]
    fn every_spawned_child_is_killed_on_drop() {
        fn rust_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    rust_files(&path, out);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    out.push(path);
                }
            }
        }
        let mut files = Vec::new();
        rust_files(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            &mut files,
        );
        let mut sites = 0;
        let mut missing = Vec::new();
        for file in files {
            let text = std::fs::read_to_string(&file).unwrap();
            // Test modules wait for their commands with `.output()`.
            let code = text
                .split("\n#[cfg(test)]\nmod tests {")
                .next()
                .unwrap_or_default();
            for (at, _) in code.match_indices("Command::new(") {
                sites += 1;
                let rest = &code[at..];
                let end = [".spawn()", ".output()", ".status()"]
                    .iter()
                    .filter_map(|run| rest.find(run))
                    .min()
                    .unwrap_or(rest.len());
                if !rest[..end].contains(".kill_on_drop(true)") {
                    let line = code[..at].lines().count();
                    missing.push(format!("{}:{line}", file.display()));
                }
            }
        }
        assert!(sites >= 10, "only {sites} spawn sites found");
        assert!(missing.is_empty(), "no kill_on_drop(true): {missing:?}");
    }
}
