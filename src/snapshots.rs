//! Nightly copies of `pinson.db` in `backups/` next to it, and the startup check of the
//! database file.
//!
//! Once a day [`Snapshots::run`] writes `backups/pinson-YYYYMMDD.db` with `VACUUM INTO`
//! (from its own read-only connection, so the live database stays usable), checks the
//! copy, and keeps only the newest `keep` copies. `keep = 0` turns snapshots off.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context;
use chrono::NaiveDate;
use rusqlite::{Connection, OpenFlags};
use serde::Serialize;

use crate::db::{Db, quick_check};
use crate::health::Health;

/// How often the nightly task looks for a new day.
pub const CHECK_EVERY: Duration = Duration::from_secs(60 * 60);
/// Copies kept when `MUSIC_BACKUP_KEEP` is not set.
pub const DEFAULT_KEEP: usize = 7;

const PREFIX: &str = "pinson-";
const SUFFIX: &str = ".db";

/// The nightly copies of one database.
#[derive(Clone, Debug)]
pub struct Snapshots {
    db_path: PathBuf,
    dir: PathBuf,
    keep: usize,
}

/// What one [`Snapshots::run`] did.
#[derive(Debug, PartialEq)]
pub enum Outcome {
    /// Snapshots are off (`keep = 0`).
    Off,
    /// This day's copy already exists.
    AlreadyDone,
    /// Wrote this copy.
    Written(PathBuf),
}

/// The database part of the Health page.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DatabaseView {
    /// What `PRAGMA quick_check` found at startup; `None` when the file is fine.
    pub problem: Option<String>,
    /// Day of the newest copy in `backups/` (`YYYY-MM-DD`).
    pub newest_snapshot: Option<String>,
    /// Copies kept; 0 when snapshots are off.
    pub keep: usize,
}

impl Snapshots {
    /// Copies of `db_path`, in `backups/` next to it.
    pub fn new(db_path: &Path, keep: usize) -> Self {
        Self {
            db_path: db_path.to_path_buf(),
            dir: db_path.with_file_name("backups"),
            keep,
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn keep(&self) -> usize {
        self.keep
    }

    /// The copy for `day`.
    pub fn path_for(&self, day: NaiveDate) -> PathBuf {
        self.dir
            .join(format!("{PREFIX}{}{SUFFIX}", day.format("%Y%m%d")))
    }

    /// The copies in `backups/`, oldest first. Other files there are ignored.
    pub fn list(&self) -> Vec<(NaiveDate, PathBuf)> {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut found: Vec<(NaiveDate, PathBuf)> = entries
            .filter_map(Result::ok)
            .filter_map(|e| {
                let name = e.file_name();
                let day = name
                    .to_str()?
                    .strip_prefix(PREFIX)?
                    .strip_suffix(SUFFIX)
                    .filter(|d| d.len() == 8 && d.bytes().all(|b| b.is_ascii_digit()))?;
                let day = NaiveDate::parse_from_str(day, "%Y%m%d").ok()?;
                Some((day, e.path()))
            })
            .collect();
        found.sort();
        found
    }

    /// The newest copy, if any.
    pub fn newest(&self) -> Option<(NaiveDate, PathBuf)> {
        self.list().pop()
    }

    /// Writes `day`'s copy unless it exists, then deletes all but the newest `keep` copies.
    /// Blocking: call it from `spawn_blocking`.
    pub fn run(&self, day: NaiveDate) -> anyhow::Result<Outcome> {
        if self.keep == 0 {
            return Ok(Outcome::Off);
        }
        let target = self.path_for(day);
        let outcome = if target.exists() {
            Outcome::AlreadyDone
        } else {
            self.write(&target)?;
            Outcome::Written(target)
        };
        self.prune()?;
        Ok(outcome)
    }

    fn write(&self, target: &Path) -> anyhow::Result<()> {
        std::fs::create_dir_all(&self.dir)
            .with_context(|| format!("creating {}", self.dir.display()))?;
        let mut tmp = target.as_os_str().to_owned();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        // A copy cut short by a crash; VACUUM INTO refuses an existing file.
        match std::fs::remove_file(&tmp) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(e).with_context(|| format!("removing {}", tmp.display()));
            }
            _ => {}
        }
        let copied = (|| {
            let source = Connection::open_with_flags(
                &self.db_path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .with_context(|| format!("opening {}", self.db_path.display()))?;
            let to = tmp
                .to_str()
                .with_context(|| format!("{} is not UTF-8", tmp.display()))?;
            source
                .execute("VACUUM INTO ?1", [to])
                .with_context(|| format!("copying the database to {}", tmp.display()))?;
            drop(source);
            let copy = Connection::open_with_flags(&tmp, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            if let Err(problem) = quick_check(&copy) {
                anyhow::bail!("the copy failed its check: {problem}");
            }
            Ok(())
        })();
        if let Err(e) = copied {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        std::fs::rename(&tmp, target)
            .with_context(|| format!("renaming {} to {}", tmp.display(), target.display()))
    }

    fn prune(&self) -> anyhow::Result<()> {
        let copies = self.list();
        let extra = copies.len().saturating_sub(self.keep);
        for (_, path) in copies.into_iter().take(extra) {
            std::fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
        }
        Ok(())
    }

    /// What the Health page shows, given the startup check's `problem`.
    pub fn view(&self, problem: Option<String>) -> DatabaseView {
        DatabaseView {
            problem,
            newest_snapshot: self
                .newest()
                .map(|(day, _)| day.format("%Y-%m-%d").to_string()),
            keep: self.keep,
        }
    }

    /// Runs [`run`](Self::run) now, then every [`CHECK_EVERY`] for the day `today` gives.
    pub fn spawn(
        self,
        today: impl Fn() -> NaiveDate + Send + 'static,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                let day = today();
                let snapshots = self.clone();
                match tokio::task::spawn_blocking(move || snapshots.run(day)).await {
                    Ok(Ok(Outcome::Written(path))) => {
                        tracing::info!("backups: wrote {}", path.display());
                    }
                    Ok(Ok(_)) => {}
                    Ok(Err(e)) => tracing::warn!("backups: nightly copy failed: {e:#}"),
                    Err(e) => tracing::warn!("backups: nightly copy failed: {e}"),
                }
                tokio::time::sleep(CHECK_EVERY).await;
            }
        })
    }
}

/// The startup check: runs `PRAGMA quick_check` on `db` and tells `health`. A problem goes
/// to the error log with the newest copy's day; the problem is returned so the caller can
/// hold back the nightly copies (a bad file must not push the good copies out).
pub fn check_at_startup(db: &Db, snapshots: &Snapshots, health: &Health) -> Option<String> {
    let problem = db.quick_check().err();
    if let Some(problem) = &problem {
        let newest = snapshots.newest().map_or_else(
            || "no snapshot yet".to_owned(),
            |(_, path)| format!("newest snapshot: {}", path.display()),
        );
        tracing::error!("database check failed: {problem} ({newest})");
    }
    health.set_database(snapshots.clone(), problem.clone());
    problem
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::favorites::Favorites;
    use crate::song::Song;

    /// A fresh, empty directory under the temp dir.
    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("pinson-snapshots-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn song(id: &str) -> Song {
        Song {
            video_id: id.into(),
            title: format!("Title {id}"),
            artists: "Artist".into(),
            album: None,
            duration_secs: Some(200),
            artwork_url: None,
        }
    }

    fn day(n: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, n).unwrap()
    }

    #[test]
    fn nightly_runs_keep_only_the_newest_readable_copies() {
        let dir = temp_dir("keep");
        let path = dir.join("pinson.db");
        let db = Db::open(&path).unwrap();
        Favorites::open(db.clone())
            .unwrap()
            .add(song("aaa"))
            .unwrap();
        let snapshots = Snapshots::new(&path, 3);
        std::fs::create_dir_all(snapshots.dir()).unwrap();
        std::fs::write(snapshots.dir().join("notes.txt"), "mine").unwrap();

        // A fake clock: ten nights in a row, and a second run on the last one.
        for n in 1..=10 {
            assert_eq!(
                snapshots.run(day(n)).unwrap(),
                Outcome::Written(snapshots.path_for(day(n)))
            );
        }
        assert_eq!(snapshots.run(day(10)).unwrap(), Outcome::AlreadyDone);

        let days: Vec<NaiveDate> = snapshots.list().into_iter().map(|(d, _)| d).collect();
        assert_eq!(days, vec![day(8), day(9), day(10)]);
        assert_eq!(
            snapshots.dir().join("pinson-20261210.db"),
            snapshots.newest().unwrap().1
        );
        // Files that are not copies are left alone, and no temp file stays.
        assert!(snapshots.dir().join("notes.txt").exists());
        assert_eq!(std::fs::read_dir(snapshots.dir()).unwrap().count(), 4);

        // The copy is a working Pinson database with the favorite in it.
        let copy = Db::open(&snapshots.path_for(day(10))).unwrap();
        assert!(copy.quick_check().is_ok());
        let favorites = Favorites::open(copy).unwrap().list();
        assert_eq!(favorites.len(), 1);
        assert_eq!(favorites[0].video_id, "aaa");
        drop(db);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_lower_keep_trims_old_copies_on_the_next_run() {
        let dir = temp_dir("lower");
        let path = dir.join("pinson.db");
        let _db = Db::open(&path).unwrap();
        for n in 1..=5 {
            Snapshots::new(&path, 7).run(day(n)).unwrap();
        }
        let fewer = Snapshots::new(&path, 2);
        assert_eq!(fewer.run(day(5)).unwrap(), Outcome::AlreadyDone);
        assert_eq!(fewer.list().len(), 2);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn keep_zero_turns_snapshots_off() {
        let dir = temp_dir("off");
        let path = dir.join("pinson.db");
        let _db = Db::open(&path).unwrap();
        let snapshots = Snapshots::new(&path, 0);
        assert_eq!(snapshots.run(day(1)).unwrap(), Outcome::Off);
        assert!(!snapshots.dir().exists());
        assert_eq!(snapshots.view(None).keep, 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_leftover_temp_file_is_replaced() {
        let dir = temp_dir("leftover");
        let path = dir.join("pinson.db");
        let _db = Db::open(&path).unwrap();
        let snapshots = Snapshots::new(&path, 7);
        std::fs::create_dir_all(snapshots.dir()).unwrap();
        std::fs::write(snapshots.dir().join("pinson-20261201.db.tmp"), "half").unwrap();
        snapshots.run(day(1)).unwrap();
        assert!(snapshots.path_for(day(1)).exists());
        assert_eq!(std::fs::read_dir(snapshots.dir()).unwrap().count(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_copies_sit_next_to_the_database() {
        assert_eq!(
            Snapshots::new(Path::new("data/pinson.db"), 7).path_for(day(9)),
            PathBuf::from("data/backups/pinson-20261209.db")
        );
        assert_eq!(
            Snapshots::new(Path::new("pinson.db"), 7).dir(),
            Path::new("backups")
        );
    }

    /// Writes a database with a table big enough to span many pages, then overwrites the
    /// middle of the file with garbage. The schema (page 1) stays readable, so it opens.
    fn corrupted_db(dir: &Path) -> PathBuf {
        let path = dir.join("pinson.db");
        let db = Db::open(&path).unwrap();
        db.with(|c| {
            c.execute_batch(
                "CREATE TABLE filler (id INTEGER PRIMARY KEY, body TEXT NOT NULL);
                 WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 2000)
                 INSERT INTO filler (body) SELECT hex(randomblob(100)) FROM n;
                 PRAGMA wal_checkpoint(TRUNCATE);",
            )
        })
        .unwrap();
        drop(db);
        let mut bytes = std::fs::read(&path).unwrap();
        let len = bytes.len();
        assert!(len > 40 * 4096, "{len}");
        for b in &mut bytes[len / 2..len / 2 + 3 * 4096] {
            *b = 0xA5;
        }
        std::fs::write(&path, bytes).unwrap();
        path
    }

    #[tokio::test]
    async fn a_corrupted_database_fails_the_startup_check_and_warns_on_health() {
        let dir = temp_dir("corrupt");
        let path = corrupted_db(&dir);
        let snapshots = Snapshots::new(&path, 7);
        std::fs::create_dir_all(snapshots.dir()).unwrap();
        std::fs::write(snapshots.path_for(day(9)), "").unwrap();
        let db = Db::open(&path).unwrap();
        let health = Health::for_tests();

        let problem = check_at_startup(&db, &snapshots, &health);
        assert!(problem.is_some());
        let view = health.database().unwrap();
        assert_eq!(view.problem, problem);
        assert_eq!(view.newest_snapshot.as_deref(), Some("2026-12-09"));
        let storage = crate::offline::Storage {
            enabled: false,
            offline_bytes: 0,
            offline_limit_bytes: None,
            free_bytes: None,
            min_free_bytes: 0,
            low_disk: false,
        };
        let report = serde_json::to_value(health.report(None, storage).await).unwrap();
        assert_eq!(report["database"]["problem"], problem.unwrap());
        assert_eq!(report["database"]["newestSnapshot"], "2026-12-09");
        assert_eq!(report["database"]["keep"], 7);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_sound_database_passes_the_startup_check() {
        let dir = temp_dir("sound");
        let path = dir.join("pinson.db");
        let db = Db::open(&path).unwrap();
        let snapshots = Snapshots::new(&path, 7);
        let health = Health::for_tests();
        assert_eq!(check_at_startup(&db, &snapshots, &health), None);
        assert_eq!(
            health.database(),
            Some(DatabaseView {
                problem: None,
                newest_snapshot: None,
                keep: 7
            })
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
