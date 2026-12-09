//! Startup checks: the directories Pinson writes to and the tools it runs, so a
//! broken setup shows at startup rather than when the first song fails.

use std::future::Future;
use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::ytdlp::{managed_dir, tool_version};

/// How bad a problem is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    /// Pinson can't work: it stops.
    Fatal,
    /// A part of Pinson won't work: it starts and warns.
    Warning,
}

/// One thing wrong with the setup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Problem {
    pub severity: Severity,
    pub message: String,
}

/// What the checks look at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Checks {
    /// The directory holding the database.
    pub db_dir: PathBuf,
    /// Where offline favorites are kept.
    pub offline_dir: PathBuf,
    pub ffmpeg: PathBuf,
    /// The configured yt-dlp.
    pub yt_dlp: PathBuf,
    /// The copy Pinson's updater installs, used when the configured one is missing.
    pub yt_dlp_managed: PathBuf,
}

impl Checks {
    pub fn from_config(cfg: &Config) -> Self {
        Self {
            db_dir: cfg
                .db
                .parent()
                .filter(|d| !d.as_os_str().is_empty())
                .map_or_else(|| PathBuf::from("."), Path::to_path_buf),
            offline_dir: cfg.offline_dir(),
            ffmpeg: cfg.ffmpeg.clone(),
            yt_dlp: cfg.yt_dlp.clone(),
            yt_dlp_managed: managed_dir(&cfg.db).join("bin").join("yt-dlp"),
        }
    }
}

/// How the checks touch the system; tests use a fake.
pub trait Probe {
    /// `Ok` if a file can be made in `dir`, or in its nearest existing parent when
    /// `dir` doesn't exist yet; else why not.
    fn writable(&self, dir: &Path) -> Result<(), String>;
    /// Whether `bin arg` runs and succeeds in time.
    fn runs(&self, bin: &Path, arg: &str) -> impl Future<Output = bool> + Send;
}

/// The real system: writes a probe file, runs the tools.
pub struct SystemProbe;

impl Probe for SystemProbe {
    fn writable(&self, dir: &Path) -> Result<(), String> {
        // The nearest part of the path that exists: the rest is made later, so it
        // must be writable. Nothing is made here.
        let existing = dir
            .ancestors()
            .find(|p| p.as_os_str().is_empty() || p.exists())
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        if !existing.is_dir() {
            return Err(format!("{} is not a directory", existing.display()));
        }
        let probe = existing.join(format!(".pinson-write-check-{}", std::process::id()));
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&probe)
            .map_err(|e| e.to_string())?;
        let _ = std::fs::remove_file(&probe);
        Ok(())
    }

    async fn runs(&self, bin: &Path, arg: &str) -> bool {
        tool_version(bin, arg).await.is_some()
    }
}

/// Every problem found, fatal ones first.
pub async fn check(checks: &Checks, probe: &impl Probe) -> Vec<Problem> {
    let mut problems = Vec::new();
    if let Err(e) = probe.writable(&checks.db_dir) {
        problems.push(Problem {
            severity: Severity::Fatal,
            message: format!(
                "the database directory {} is not writable ({e}): fix its permissions or set MUSIC_DB",
                checks.db_dir.display()
            ),
        });
    }
    if let Err(e) = probe.writable(&checks.offline_dir) {
        problems.push(Problem {
            severity: Severity::Warning,
            message: format!(
                "the offline directory {} is not writable ({e}): favorites can't be kept on the server; fix its permissions or set MUSIC_OFFLINE_DIR",
                checks.offline_dir.display()
            ),
        });
    }
    let yt_dlp = async {
        probe.runs(&checks.yt_dlp, "--version").await
            || probe.runs(&checks.yt_dlp_managed, "--version").await
    };
    let (ffmpeg_runs, yt_dlp_runs) = tokio::join!(probe.runs(&checks.ffmpeg, "-version"), yt_dlp);
    if !ffmpeg_runs {
        problems.push(Problem {
            severity: Severity::Warning,
            message: format!(
                "ffmpeg ({}) does not run: songs can't play; install it or set MUSIC_FFMPEG",
                checks.ffmpeg.display()
            ),
        });
    }
    if !yt_dlp_runs {
        problems.push(Problem {
            severity: Severity::Warning,
            message: format!(
                "yt-dlp ({}) does not run: songs can't play; install it, set MUSIC_YT_DLP, or update it from the Health page",
                checks.yt_dlp.display()
            ),
        });
    }
    problems
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use clap::Parser;

    use super::*;

    /// Everything is fine except what is listed.
    #[derive(Default)]
    struct FakeProbe {
        read_only: HashSet<PathBuf>,
        missing: HashSet<PathBuf>,
    }

    impl Probe for FakeProbe {
        fn writable(&self, dir: &Path) -> Result<(), String> {
            if self.read_only.contains(dir) {
                Err("Permission denied (os error 13)".into())
            } else {
                Ok(())
            }
        }

        async fn runs(&self, bin: &Path, _arg: &str) -> bool {
            !self.missing.contains(bin)
        }
    }

    fn checks() -> Checks {
        Checks {
            db_dir: "/data".into(),
            offline_dir: "/data/offline".into(),
            ffmpeg: "ffmpeg".into(),
            yt_dlp: "yt-dlp".into(),
            yt_dlp_managed: "/data/yt-dlp/bin/yt-dlp".into(),
        }
    }

    fn run(probe: &FakeProbe) -> Vec<Problem> {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(check(&checks(), probe))
    }

    fn paths(list: &[&str]) -> HashSet<PathBuf> {
        list.iter().map(PathBuf::from).collect()
    }

    #[test]
    fn a_good_setup_has_no_problem() {
        assert_eq!(run(&FakeProbe::default()), vec![]);
    }

    #[test]
    fn an_unwritable_database_directory_is_fatal_and_named() {
        let problems = run(&FakeProbe {
            read_only: paths(&["/data"]),
            ..FakeProbe::default()
        });
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].severity, Severity::Fatal);
        assert!(problems[0].message.contains("/data"), "{problems:?}");
        assert!(problems[0].message.contains("Permission denied"));
        assert!(!problems[0].message.contains('\n'));
    }

    #[test]
    fn an_unwritable_offline_directory_is_a_warning() {
        let problems = run(&FakeProbe {
            read_only: paths(&["/data/offline"]),
            ..FakeProbe::default()
        });
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].severity, Severity::Warning);
        assert!(problems[0].message.contains("/data/offline"));
    }

    #[test]
    fn a_missing_ffmpeg_is_a_warning_naming_it() {
        let problems = run(&FakeProbe {
            missing: paths(&["ffmpeg"]),
            ..FakeProbe::default()
        });
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].severity, Severity::Warning);
        assert!(problems[0].message.contains("ffmpeg"));
        assert!(problems[0].message.contains("MUSIC_FFMPEG"));
    }

    #[test]
    fn yt_dlp_is_missing_only_when_the_managed_copy_is_missing_too() {
        let problems = run(&FakeProbe {
            missing: paths(&["yt-dlp"]),
            ..FakeProbe::default()
        });
        assert_eq!(problems, vec![]);

        let problems = run(&FakeProbe {
            missing: paths(&["yt-dlp", "/data/yt-dlp/bin/yt-dlp"]),
            ..FakeProbe::default()
        });
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].severity, Severity::Warning);
        assert!(problems[0].message.contains("yt-dlp"));
        assert!(problems[0].message.contains("MUSIC_YT_DLP"));
    }

    #[test]
    fn fatal_problems_come_first() {
        let problems = run(&FakeProbe {
            read_only: paths(&["/data", "/data/offline"]),
            missing: paths(&["ffmpeg"]),
        });
        let severities: Vec<_> = problems.iter().map(|p| p.severity).collect();
        assert_eq!(
            severities,
            [Severity::Fatal, Severity::Warning, Severity::Warning]
        );
    }

    #[test]
    fn checks_follow_the_config() {
        let cfg = Config::try_parse_from(["pinson", "--db", "data/pinson.db"]).unwrap();
        let c = Checks::from_config(&cfg);
        assert_eq!(c.db_dir, PathBuf::from("data"));
        assert_eq!(c.offline_dir, PathBuf::from("data/offline"));
        assert_eq!(c.yt_dlp_managed, PathBuf::from("data/yt-dlp/bin/yt-dlp"));
        let cfg = Config::try_parse_from(["pinson"]).unwrap();
        assert_eq!(Checks::from_config(&cfg).db_dir, PathBuf::from("."));
    }

    /// A fresh, empty directory under the temp dir.
    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pinson-setup-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn system_probe_writes_nothing_it_leaves_behind() {
        let dir = temp_dir("writable");
        assert_eq!(SystemProbe.writable(&dir), Ok(()));
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        // A directory still to be made is checked at its parent, and not made.
        assert_eq!(SystemProbe.writable(&dir.join("a/b")), Ok(()));
        assert!(!dir.join("a").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn system_probe_rejects_a_path_under_a_file() {
        let dir = temp_dir("file");
        let file = dir.join("pinson.db");
        std::fs::write(&file, b"").unwrap();
        assert!(SystemProbe.writable(&file).is_err());
        assert!(SystemProbe.writable(&file.join("offline")).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
