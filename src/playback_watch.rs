//! Notices when YouTube playback breaks. After a few songs in a row fail to open, it runs
//! the Health page's playback check, which marks playback broken (or not). While broken
//! it checks again when a song opens, when a yt-dlp update ends, and every half hour.
//! It can also start a yt-dlp update itself, at most once per 6 hours.

use std::time::Duration;

use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::health::Health;
use crate::history::History;
use crate::ytdlp::UpdateState;

/// Songs in a row that fail to open before the check runs.
pub const FAILURE_THRESHOLD: u32 = 3;
/// Least time between two automatic yt-dlp updates.
pub const AUTO_UPDATE_EVERY: Duration = Duration::from_secs(6 * 3600);

/// How often the watcher looks at a broken state again.
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    /// How often it looks for an ended update or a due re-check.
    pub tick: Duration,
    /// How long a broken state waits before it is checked again.
    pub recheck: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            tick: Duration::from_secs(30),
            recheck: Duration::from_secs(30 * 60),
        }
    }
}

/// Lets an automatic update start only when enabled, and once per [`AUTO_UPDATE_EVERY`].
#[derive(Debug)]
pub struct AutoUpdateGate {
    enabled: bool,
    last: Option<Instant>,
}

impl AutoUpdateGate {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            last: None,
        }
    }

    /// Whether an update may start at `now`; if so, `now` counts as the last one.
    pub fn try_start(&mut self, now: Instant) -> bool {
        if !self.enabled {
            return false;
        }
        if self
            .last
            .is_some_and(|last| now.saturating_duration_since(last) < AUTO_UPDATE_EVERY)
        {
            return false;
        }
        self.last = Some(now);
        true
    }
}

/// Runs the watcher until `outcomes` closes. `outcomes` carries, for each song yt-dlp had
/// to extract, whether it opened (see `YtDlpFfmpegSource::with_outcomes`).
pub fn spawn(
    health: Health,
    history: History,
    outcomes: mpsc::UnboundedReceiver<bool>,
    auto_update: bool,
    timing: Timing,
) -> JoinHandle<()> {
    let seen_update = health.ytdlp().state();
    let watch = Watch {
        health,
        history,
        outcomes,
        gate: AutoUpdateGate::new(auto_update),
        timing,
        failures: 0,
        last_check: Instant::now(),
        seen_update,
    };
    tokio::spawn(watch.run())
}

struct Watch {
    health: Health,
    history: History,
    outcomes: mpsc::UnboundedReceiver<bool>,
    gate: AutoUpdateGate,
    timing: Timing,
    /// Songs in a row that failed to open.
    failures: u32,
    last_check: Instant,
    /// The update state last looked at, so an update that ends is noticed once.
    seen_update: UpdateState,
}

impl Watch {
    async fn run(mut self) {
        let mut tick = tokio::time::interval(self.timing.tick);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                outcome = self.outcomes.recv() => match outcome {
                    Some(ok) => self.on_outcome(ok).await,
                    None => return,
                },
                _ = tick.tick() => self.on_tick().await,
            }
        }
    }

    async fn on_outcome(&mut self, ok: bool) {
        let broken = self.health.broken().is_some();
        if ok {
            self.failures = 0;
            // A song opened: YouTube may work again.
            if broken {
                self.check().await;
            }
            return;
        }
        if broken {
            return;
        }
        self.failures += 1;
        if self.failures >= FAILURE_THRESHOLD {
            tracing::warn!(
                "{} songs in a row failed to open: checking YouTube playback",
                self.failures
            );
            self.check().await;
        }
    }

    async fn on_tick(&mut self) {
        let update = self.health.ytdlp().state();
        let update_ended = update != self.seen_update && matches!(update, UpdateState::Done { .. });
        self.seen_update = update;
        if self.health.broken().is_none() {
            return;
        }
        if update_ended || self.last_check.elapsed() >= self.timing.recheck {
            self.check().await;
        }
    }

    /// Runs the playback check; if it fails, may start an automatic update.
    async fn check(&mut self) {
        let result = self.health.check(&self.history).await;
        self.failures = 0;
        self.last_check = Instant::now();
        // Songs that ended during the check say nothing the check did not.
        while self.outcomes.try_recv().is_ok() {}
        if result.ok {
            tracing::info!("YouTube playback check passed");
            return;
        }
        tracing::warn!(
            "YouTube playback is broken: {}",
            result.error.as_deref().unwrap_or("unknown error")
        );
        if self.gate.try_start(Instant::now()) {
            match self.health.ytdlp().start_update() {
                Ok(_) => tracing::info!("updating yt-dlp automatically"),
                Err(_) => tracing::info!("a yt-dlp update is already running"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_gate_stays_shut_when_disabled() {
        let mut gate = AutoUpdateGate::new(false);
        assert!(!gate.try_start(Instant::now()));
    }

    #[test]
    fn the_gate_opens_once_per_six_hours() {
        let start = Instant::now();
        let mut gate = AutoUpdateGate::new(true);
        assert!(gate.try_start(start));
        assert!(!gate.try_start(start + Duration::from_secs(60)));
        assert!(!gate.try_start(start + AUTO_UPDATE_EVERY - Duration::from_secs(1)));
        assert!(gate.try_start(start + AUTO_UPDATE_EVERY));
        // The limit counts from the last update that started.
        assert!(!gate.try_start(start + AUTO_UPDATE_EVERY + Duration::from_secs(3600)));
        assert!(gate.try_start(start + 2 * AUTO_UPDATE_EVERY));
    }

    #[cfg(unix)]
    mod watcher {
        use super::*;
        use crate::db::Db;
        use crate::health::Broken;
        use crate::source::YtDlpFfmpegSource;
        use crate::ytdlp::YtDlpBin;
        use std::path::PathBuf;
        use std::sync::Arc;

        const FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/fake-yt-dlp.sh");
        const WAIT: Duration = Duration::from_secs(10);

        struct Rig {
            health: Health,
            bin: YtDlpBin,
            outcomes: mpsc::UnboundedSender<bool>,
            dir: PathBuf,
        }

        impl Drop for Rig {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.dir);
            }
        }

        fn script(path: &std::path::Path, body: &str) {
            use std::os::unix::fs::PermissionsExt;
            std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        /// A watcher whose checks run the fake yt-dlp in its broken mode. Its yt-dlp
        /// update runs `python` (`None`: there is none).
        fn rig_with(name: &str, auto_update: bool, timing: Timing, python: Option<&str>) -> Rig {
            let dir =
                std::env::temp_dir().join(format!("pinson-watch-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let broken = dir.join("yt-dlp");
            script(
                &broken,
                &format!("FAKE_YT_DLP_BROKEN=1 exec {FIXTURE} \"$@\""),
            );
            let bin = YtDlpBin::from(broken.clone());
            let source =
                YtDlpFfmpegSource::new(bin.clone(), "ffmpeg".into(), None, None, None, None, None);
            let source = Some(Arc::new(source));
            let health = match python {
                None => Health::for_tests_with(source),
                Some(body) => {
                    let python = dir.join("python3");
                    script(&python, body);
                    let ytdlp = crate::ytdlp::YtDlp::new(
                        bin.clone(),
                        broken,
                        dir.join("managed"),
                        python,
                        None,
                    );
                    let missing = PathBuf::from("pinson-test-missing-tool");
                    Health::new(
                        crate::errlog::ErrorLog::default(),
                        ytdlp,
                        source,
                        missing.clone(),
                        missing,
                    )
                }
            };
            let (tx, rx) = mpsc::unbounded_channel();
            spawn(
                health.clone(),
                History::new(Db::in_memory()),
                rx,
                auto_update,
                timing,
            );
            Rig {
                health,
                bin,
                outcomes: tx,
                dir,
            }
        }

        fn rig(name: &str, auto_update: bool, timing: Timing) -> Rig {
            rig_with(name, auto_update, timing, None)
        }

        async fn wait_broken(health: &Health, want: bool) -> Option<Broken> {
            let mut rx = health.subscribe_broken();
            tokio::time::timeout(WAIT, rx.wait_for(|b| b.is_some() == want))
                .await
                .expect("broken state never changed")
                .unwrap()
                .clone()
        }

        /// Lets the watcher take everything sent so far.
        async fn settle() {
            tokio::time::sleep(Duration::from_millis(300)).await;
        }

        #[tokio::test]
        async fn three_failed_songs_run_the_check() {
            let r = rig("three", false, Timing::default());
            r.outcomes.send(false).unwrap();
            r.outcomes.send(false).unwrap();
            settle().await;
            assert_eq!(r.health.last_check(), None, "no check after two failures");
            r.outcomes.send(false).unwrap();
            let broken = wait_broken(&r.health, true).await.unwrap();
            assert!(broken.error.contains("Signature extraction failed"));
            assert_eq!(
                r.health.ytdlp().state(),
                UpdateState::Idle,
                "auto-update is off"
            );
        }

        #[tokio::test]
        async fn a_song_that_opens_resets_the_count() {
            let r = rig("reset", false, Timing::default());
            for ok in [false, false, true, false, false] {
                r.outcomes.send(ok).unwrap();
            }
            settle().await;
            assert_eq!(r.health.last_check(), None);
        }

        #[tokio::test]
        async fn a_song_that_opens_while_broken_checks_again() {
            let r = rig("recover", false, Timing::default());
            for _ in 0..FAILURE_THRESHOLD {
                r.outcomes.send(false).unwrap();
            }
            wait_broken(&r.health, true).await;
            r.bin.set(FIXTURE.into());
            r.outcomes.send(true).unwrap();
            wait_broken(&r.health, false).await;
        }

        #[tokio::test]
        async fn broken_playback_starts_an_update_when_enabled() {
            let r = rig("auto", true, Timing::default());
            for _ in 0..FAILURE_THRESHOLD {
                r.outcomes.send(false).unwrap();
            }
            wait_broken(&r.health, true).await;
            settle().await;
            // Health::for_tests has no python3, so the update ran and failed.
            assert!(
                matches!(r.health.ytdlp().state(), UpdateState::Failed { .. }),
                "{:?}",
                r.health.ytdlp().state()
            );
        }

        #[tokio::test]
        async fn an_automatic_update_that_fixes_yt_dlp_clears_the_broken_state() {
            // `python3 -m venv DIR` makes a pip that installs a working yt-dlp.
            let python = format!(
                r#"mkdir -p "$3/bin"
cat > "$3/bin/pip" <<'PIP'
#!/bin/sh
D=$(dirname "$0")
printf '#!/bin/sh\nif [ "$1" = --version ]; then echo 2026.12.9; exit 0; fi\nexec {FIXTURE} "$@"\n' > "$D/yt-dlp"
chmod +x "$D/yt-dlp"
PIP
chmod +x "$3/bin/pip""#
            );
            let timing = Timing {
                tick: Duration::from_millis(50),
                ..Timing::default()
            };
            let r = rig_with("autofix", true, timing, Some(&python));
            for _ in 0..FAILURE_THRESHOLD {
                r.outcomes.send(false).unwrap();
            }
            wait_broken(&r.health, true).await;
            // The update ends, the watcher sees it and checks again with the new yt-dlp.
            wait_broken(&r.health, false).await;
            assert!(matches!(
                r.health.ytdlp().state(),
                UpdateState::Done { switched: true, .. }
            ));
        }

        #[tokio::test]
        async fn a_broken_state_is_checked_again_after_a_while() {
            let timing = Timing {
                tick: Duration::from_millis(50),
                recheck: Duration::from_millis(200),
            };
            let r = rig("recheck", false, timing);
            for _ in 0..FAILURE_THRESHOLD {
                r.outcomes.send(false).unwrap();
            }
            wait_broken(&r.health, true).await;
            // YouTube works again without any song being played.
            r.bin.set(FIXTURE.into());
            wait_broken(&r.health, false).await;
        }
    }
}
