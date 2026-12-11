//! What the Health page shows: yt-dlp and tool versions, a playback check, and the
//! recent problems. Also whether YouTube playback is broken, as the last check found.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, SecondsFormat, Utc};
use serde::Serialize;
use tokio::sync::watch;

use crate::errlog::{ErrorLog, LogEntry};
use crate::history::History;
use crate::offline::Storage;
use crate::snapshots::{DatabaseView, Snapshots};
use crate::source::YtDlpFfmpegSource;
use crate::ytdlp::{UpdateState, YtDlp, tool_version};

/// The song checked when nothing has been played yet.
const FALLBACK_SONG: &str = "dQw4w9WgXcQ";
/// How long a tool version (ffmpeg, deno) is trusted.
const TOOL_TTL: Duration = Duration::from_secs(10 * 60);
/// Longest tool version line kept.
const TOOL_LINE_MAX: usize = 80;

/// The result of one playback check.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckResult {
    pub ok: bool,
    pub video_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// How long it took.
    pub ms: u64,
    pub at: String,
}

/// YouTube playback is broken: the last playback check failed. Cleared by a check that passes.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Broken {
    /// yt-dlp's error, from the first check that failed.
    pub error: String,
    /// When that check ran (RFC 3339).
    pub since: String,
}

/// The current output, as the page shows it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct OutputSummary {
    pub name: String,
    pub kind: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct PinsonInfo {
    version: &'static str,
    /// Short git commit of the running build, or "dev".
    sha: &'static str,
    /// See `build_info::build_id`.
    build: &'static str,
    started_at: String,
    uptime_secs: u64,
}

#[derive(Debug, Serialize)]
struct YtDlpView {
    path: String,
    version: Option<String>,
    latest: Option<String>,
    managed: bool,
    update: UpdateState,
}

#[derive(Debug, Serialize)]
struct ToolView {
    name: &'static str,
    version: Option<String>,
}

/// The body of `GET /api/health`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Report {
    pinson: PinsonInfo,
    yt_dlp: YtDlpView,
    tools: Vec<ToolView>,
    output: Option<OutputSummary>,
    storage: Storage,
    check: Option<CheckResult>,
    /// Set while YouTube playback is broken.
    broken: Option<Broken>,
    /// The startup check of `pinson.db` and its nightly copies; `null` before the check.
    database: Option<DatabaseView>,
    problems: Vec<LogEntry>,
}

struct Inner {
    errors: ErrorLog,
    ytdlp: YtDlp,
    source: Option<Arc<YtDlpFfmpegSource>>,
    ffmpeg: PathBuf,
    deno: PathBuf,
    started_at: DateTime<Utc>,
    started: Instant,
    last_check: Mutex<Option<CheckResult>>,
    broken: watch::Sender<Option<Broken>>,
    tools: Mutex<HashMap<&'static str, (Instant, Option<String>)>>,
    database: Mutex<Option<(Snapshots, Option<String>)>>,
}

/// Shared state behind the Health page. Cheap to clone.
#[derive(Clone)]
pub struct Health {
    inner: Arc<Inner>,
}

impl Health {
    /// `source` runs the playback check; `ffmpeg` and `deno` are the tools whose versions show.
    pub fn new(
        errors: ErrorLog,
        ytdlp: YtDlp,
        source: Option<Arc<YtDlpFfmpegSource>>,
        ffmpeg: PathBuf,
        deno: PathBuf,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                errors,
                ytdlp,
                source,
                ffmpeg,
                deno,
                started_at: Utc::now(),
                started: Instant::now(),
                last_check: Mutex::new(None),
                broken: watch::Sender::new(None),
                tools: Mutex::default(),
                database: Mutex::default(),
            }),
        }
    }

    /// A Health that runs no real tool and makes no network call: every version is
    /// unknown and the playback check fails.
    pub fn for_tests() -> Self {
        Self::for_tests_with(None)
    }

    /// Like `for_tests`, with a source that runs the playback check.
    pub fn for_tests_with(source: Option<Arc<YtDlpFfmpegSource>>) -> Self {
        let missing = PathBuf::from("pinson-test-missing-tool");
        let ytdlp = YtDlp::new(
            missing.clone().into(),
            missing.clone(),
            std::env::temp_dir().join("pinson-test-missing-yt-dlp"),
            missing.clone(),
            None,
        );
        Self::new(ErrorLog::default(), ytdlp, source, missing.clone(), missing)
    }

    /// The yt-dlp manager (startup choice and updates).
    pub fn ytdlp(&self) -> &YtDlp {
        &self.inner.ytdlp
    }

    /// The recent-problems log.
    pub fn errors(&self) -> &ErrorLog {
        &self.inner.errors
    }

    /// The last playback check, if one ran.
    pub fn last_check(&self) -> Option<CheckResult> {
        self.inner.last_check.lock().unwrap().clone()
    }

    /// Whether YouTube playback is broken, as the last check found.
    pub fn broken(&self) -> Option<Broken> {
        self.inner.broken.borrow().clone()
    }

    /// Changes of [`broken`](Self::broken): marked when a check finds playback broken, and
    /// again when one passes.
    pub fn subscribe_broken(&self) -> watch::Receiver<Option<Broken>> {
        self.inner.broken.subscribe()
    }

    /// Records the startup check of the database: `problem` is what `PRAGMA quick_check`
    /// found, `None` when the file is fine.
    pub fn set_database(&self, snapshots: Snapshots, problem: Option<String>) {
        *self.inner.database.lock().unwrap() = Some((snapshots, problem));
    }

    /// The database part of the page (the newest copy is looked up now), `None` before
    /// the startup check.
    pub fn database(&self) -> Option<DatabaseView> {
        let recorded = self.inner.database.lock().unwrap().clone();
        recorded.map(|(snapshots, problem)| snapshots.view(problem))
    }

    /// Resolves one song (the newest play, else a fallback) without downloading it, and
    /// keeps the result.
    pub async fn check(&self, history: &History) -> CheckResult {
        let video_id = history
            .recent(1)
            .ok()
            .and_then(|songs| songs.into_iter().next())
            .map_or_else(|| FALLBACK_SONG.to_owned(), |s| s.video_id);
        let started = Instant::now();
        let outcome = match &self.inner.source {
            Some(source) => source.check(&video_id).await,
            None => Err(anyhow::anyhow!("no yt-dlp source")),
        };
        let (title, error) = match outcome {
            Ok(title) => (Some(title), None),
            Err(e) => (None, Some(format!("{e:#}"))),
        };
        let result = CheckResult {
            ok: title.is_some(),
            video_id,
            title,
            error,
            ms: started.elapsed().as_millis() as u64,
            at: Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
        };
        *self.inner.last_check.lock().unwrap() = Some(result.clone());
        self.inner.broken.send_if_modified(|broken| {
            match (&result.error, broken.is_some()) {
                (None, true) => *broken = None,
                (Some(error), false) => {
                    *broken = Some(Broken {
                        error: error.clone(),
                        since: result.at.clone(),
                    });
                }
                // Still broken (keep the first error and time), or still fine.
                _ => return false,
            }
            true
        });
        result
    }

    async fn tool(&self, name: &'static str, bin: &Path, arg: &str) -> ToolView {
        if let Some((at, v)) = self.inner.tools.lock().unwrap().get(name)
            && at.elapsed() < TOOL_TTL
        {
            return ToolView {
                name,
                version: v.clone(),
            };
        }
        let version = tool_version(bin, arg)
            .await
            .map(|line| line.chars().take(TOOL_LINE_MAX).collect::<String>());
        self.inner
            .tools
            .lock()
            .unwrap()
            .insert(name, (Instant::now(), version.clone()));
        ToolView { name, version }
    }

    /// Everything the page shows; `output` is the current output, if any,
    /// and `storage` the offline favorites' disk use.
    pub async fn report(&self, output: Option<OutputSummary>, storage: Storage) -> Report {
        let (info, ffmpeg, deno) = tokio::join!(
            self.inner.ytdlp.info(),
            self.tool("ffmpeg", &self.inner.ffmpeg, "-version"),
            self.tool("deno", &self.inner.deno, "--version"),
        );
        Report {
            pinson: PinsonInfo {
                version: crate::build_info::version(),
                sha: crate::build_info::sha(),
                build: crate::build_info::build_id(),
                started_at: self
                    .inner
                    .started_at
                    .to_rfc3339_opts(SecondsFormat::Secs, true),
                uptime_secs: self.inner.started.elapsed().as_secs(),
            },
            yt_dlp: YtDlpView {
                path: info.path.display().to_string(),
                version: info.version,
                latest: info.latest,
                managed: info.managed,
                update: self.inner.ytdlp.state(),
            },
            tools: vec![ffmpeg, deno],
            output,
            storage,
            check: self.inner.last_check.lock().unwrap().clone(),
            broken: self.broken(),
            database: self.database(),
            problems: self.inner.errors.entries(),
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::db::Db;
    use crate::ytdlp::YtDlpBin;

    const FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/fake-yt-dlp.sh");

    /// A temp dir holding `yt-dlp`, a wrapper around the fake that fails every call.
    fn broken_fake(name: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("pinson-health-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("yt-dlp");
        std::fs::write(
            &bin,
            format!("#!/bin/sh\nFAKE_YT_DLP_BROKEN=1 exec {FIXTURE} \"$@\"\n"),
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        bin
    }

    fn health_with(bin: &YtDlpBin) -> Health {
        let source =
            YtDlpFfmpegSource::new(bin.clone(), "ffmpeg".into(), None, None, None, None, None);
        Health::for_tests_with(Some(Arc::new(source)))
    }

    #[tokio::test]
    async fn a_failed_check_marks_playback_broken_and_a_passing_one_clears_it() {
        let broken = broken_fake("mark");
        let bin = YtDlpBin::from(broken.clone());
        let health = health_with(&bin);
        let history = History::new(Db::in_memory());
        let mut changes = health.subscribe_broken();
        assert_eq!(health.broken(), None);

        let result = health.check(&history).await;
        assert!(!result.ok);
        let b = health.broken().expect("broken after a failed check");
        assert!(
            b.error.contains("Signature extraction failed"),
            "{}",
            b.error
        );
        assert_eq!(b.since, result.at);
        assert!(changes.has_changed().unwrap());
        changes.mark_unchanged();

        // A second failure keeps the first `since` and tells no one.
        health.check(&history).await;
        assert_eq!(health.broken().unwrap().since, b.since);
        assert!(!changes.has_changed().unwrap());

        bin.set(FIXTURE.into());
        assert!(health.check(&history).await.ok);
        assert_eq!(health.broken(), None);
        assert!(changes.has_changed().unwrap());
        let _ = std::fs::remove_dir_all(broken.parent().unwrap());
    }

    #[tokio::test]
    async fn the_report_shows_the_broken_state() {
        let broken = broken_fake("report");
        let health = health_with(&YtDlpBin::from(broken.clone()));
        let history = History::new(Db::in_memory());
        health.check(&history).await;
        let storage = Storage {
            enabled: false,
            offline_bytes: 0,
            offline_limit_bytes: None,
            free_bytes: None,
            min_free_bytes: 0,
            low_disk: false,
        };
        let report = serde_json::to_value(health.report(None, storage).await).unwrap();
        assert!(
            report["broken"]["error"]
                .as_str()
                .unwrap()
                .contains("Signature")
        );
        let _ = std::fs::remove_dir_all(broken.parent().unwrap());
    }
}
