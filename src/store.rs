//! SQLite run store. Holds run metadata only: never tokens, keys, diffs or report text.

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, params};

const SCHEMA_VERSION: i64 = 1;

const SCHEMA: &str = "
CREATE TABLE runs (
    id INTEGER PRIMARY KEY,
    host TEXT NOT NULL, owner TEXT NOT NULL, repo TEXT NOT NULL,
    pr INTEGER NOT NULL, head_sha TEXT NOT NULL,
    started_at TEXT NOT NULL, finished_at TEXT,
    status TEXT NOT NULL, error TEXT, run_dir TEXT NOT NULL,
    finder_model TEXT NOT NULL, reviewer_model TEXT
);
CREATE INDEX runs_pr ON runs (host, owner, repo, pr, head_sha);
CREATE TABLE stages (
    id INTEGER PRIMARY KEY,
    run_id INTEGER NOT NULL REFERENCES runs(id),
    stage TEXT NOT NULL, terminal_id TEXT,
    started_at TEXT NOT NULL, finished_at TEXT,
    status TEXT NOT NULL, report_path TEXT, review_path TEXT
);
CREATE TABLE posted_reviews (
    id INTEGER PRIMARY KEY,
    run_id INTEGER NOT NULL REFERENCES runs(id),
    review_id INTEGER NOT NULL, url TEXT NOT NULL, event TEXT NOT NULL,
    comment_count INTEGER NOT NULL, posted_at TEXT NOT NULL
);
CREATE TABLE posted_comments (
    id INTEGER PRIMARY KEY,
    host TEXT NOT NULL, owner TEXT NOT NULL, repo TEXT NOT NULL,
    pr INTEGER NOT NULL, path TEXT NOT NULL, line INTEGER,
    body_sha256 TEXT NOT NULL,
    run_id INTEGER NOT NULL REFERENCES runs(id),
    posted_at TEXT NOT NULL
);
CREATE UNIQUE INDEX posted_comments_key
    ON posted_comments (host, owner, repo, pr, path, IFNULL(line, -1), body_sha256);
CREATE TABLE hosts_seen (
    host TEXT PRIMARY KEY,
    api_base_url TEXT NOT NULL,
    app_id INTEGER NOT NULL,
    last_used TEXT NOT NULL
);
";

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("database error: {0}")]
    Db(#[from] rusqlite::Error),
    #[error("cannot create database directory {}: {source}", path.display())]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("database schema version {0} is newer than this hatbot supports")]
    TooNew(i64),
}

pub type Result<T> = std::result::Result<T, StoreError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunStatus {
    Running,
    Reviewed,
    Posted,
    Failed,
    Stale,
    SkippedDuplicate,
}

impl RunStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            RunStatus::Running => "running",
            RunStatus::Reviewed => "reviewed",
            RunStatus::Posted => "posted",
            RunStatus::Failed => "failed",
            RunStatus::Stale => "stale",
            RunStatus::SkippedDuplicate => "skipped_duplicate",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StageKind {
    Finder,
    Reviewer,
}

impl StageKind {
    pub fn as_str(self) -> &'static str {
        match self {
            StageKind::Finder => "finder",
            StageKind::Reviewer => "reviewer",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StageStatus {
    Running,
    Done,
    Failed,
}

impl StageStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            StageStatus::Running => "running",
            StageStatus::Done => "done",
            StageStatus::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone)]
pub struct NewRun {
    pub host: String,
    pub owner: String,
    pub repo: String,
    pub pr: u64,
    pub head_sha: String,
    pub finder_model: String,
    pub reviewer_model: Option<String>,
    pub run_dir: PathBuf,
}

#[derive(Debug, Clone)]
pub struct CommentKey {
    pub host: String,
    pub owner: String,
    pub repo: String,
    pub pr: u64,
    pub path: String,
    pub line: Option<u32>,
}

pub struct Store {
    conn: Connection,
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339()
}

/// `$HOME/.local/share/hatbot/hatbot.db`, built from the home directory.
pub fn default_db_path() -> Option<PathBuf> {
    directories::BaseDirs::new().map(|d| d.home_dir().join(".local/share/hatbot/hatbot.db"))
}

fn path_text(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

impl Store {
    /// Open (creating parent directories and the schema as needed).
    pub fn open(path: &Path) -> Result<Store> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(|source| StoreError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        Self::init(Connection::open(path)?)
    }

    pub fn open_in_memory() -> Result<Store> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Store> {
        let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version > SCHEMA_VERSION {
            return Err(StoreError::TooNew(version));
        }
        if version < 1 {
            conn.execute_batch(&format!(
                "BEGIN;{SCHEMA}PRAGMA user_version = {SCHEMA_VERSION};COMMIT;"
            ))?;
        }
        Ok(Store { conn })
    }

    pub fn insert_run(&self, run: &NewRun) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO runs (host, owner, repo, pr, head_sha, started_at, status, run_dir,
                               finder_model, reviewer_model)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'running', ?7, ?8, ?9)",
            params![
                run.host,
                run.owner,
                run.repo,
                run.pr as i64,
                run.head_sha,
                now(),
                path_text(&run.run_dir),
                run.finder_model,
                run.reviewer_model
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn set_run_status(&self, id: i64, status: RunStatus, error: Option<&str>) -> Result<()> {
        let finished = (status != RunStatus::Running).then(now);
        self.conn.execute(
            "UPDATE runs SET status = ?1, error = ?2, finished_at = ?3 WHERE id = ?4",
            params![status.as_str(), error, finished, id],
        )?;
        Ok(())
    }

    pub fn insert_stage(
        &self,
        run_id: i64,
        kind: StageKind,
        terminal: Option<&str>,
    ) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO stages (run_id, stage, terminal_id, started_at, status)
             VALUES (?1, ?2, ?3, ?4, 'running')",
            params![run_id, kind.as_str(), terminal, now()],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Record the `hc` terminal id once the stage has started, to help debugging.
    pub fn set_stage_terminal(&self, id: i64, terminal: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE stages SET terminal_id = ?1 WHERE id = ?2",
            params![terminal, id],
        )?;
        Ok(())
    }

    pub fn finish_stage(
        &self,
        id: i64,
        status: StageStatus,
        report: Option<&Path>,
        review: Option<&Path>,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE stages SET status = ?1, report_path = ?2, review_path = ?3, finished_at = ?4
             WHERE id = ?5",
            params![
                status.as_str(),
                report.map(path_text),
                review.map(path_text),
                now(),
                id
            ],
        )?;
        Ok(())
    }

    pub fn record_posted_review(
        &self,
        run_id: i64,
        review_id: u64,
        url: &str,
        event: &str,
        comment_count: u32,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO posted_reviews (run_id, review_id, url, event, comment_count, posted_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![run_id, review_id as i64, url, event, comment_count, now()],
        )?;
        Ok(())
    }

    pub fn record_posted_comment(
        &self,
        run_id: i64,
        key: &CommentKey,
        body_sha256: &str,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO posted_comments
                 (host, owner, repo, pr, path, line, body_sha256, run_id, posted_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                key.host,
                key.owner,
                key.repo,
                key.pr as i64,
                key.path,
                key.line,
                body_sha256,
                run_id,
                now()
            ],
        )?;
        Ok(())
    }

    /// Record a posted review and its comment hashes in one transaction.
    pub fn record_posted(
        &self,
        run_id: i64,
        review_id: u64,
        url: &str,
        event: &str,
        comments: &[(CommentKey, String)],
    ) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        self.record_posted_review(run_id, review_id, url, event, comments.len() as u32)?;
        for (key, hash) in comments {
            self.record_posted_comment(run_id, key, hash)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Mark `running` rows older than 5 hours (and their `running` stages) `failed` with the
    /// error "interrupted". Called before a new run starts, so rows left by a killed process do
    /// not stay `running` forever, while a concurrent live run is left alone. Returns the
    /// number of runs swept.
    pub fn sweep_interrupted(&self) -> Result<usize> {
        let now = chrono::Utc::now();
        let cutoff = (now - chrono::Duration::hours(5)).to_rfc3339();
        let finished = now.to_rfc3339();
        // RFC3339 UTC text from `now()` has a fixed shape, so text comparison orders by time.
        self.conn.execute(
            "UPDATE stages SET status = 'failed', finished_at = ?1
             WHERE status = 'running' AND started_at < ?2",
            params![finished, cutoff],
        )?;
        Ok(self.conn.execute(
            "UPDATE runs SET status = 'failed', error = 'interrupted', finished_at = ?1
             WHERE status = 'running' AND started_at < ?2",
            params![finished, cutoff],
        )?)
    }

    pub fn posted_comment_exists(&self, key: &CommentKey, body_sha256: &str) -> Result<bool> {
        let found = self
            .conn
            .query_row(
                "SELECT 1 FROM posted_comments
                 WHERE host = ?1 AND owner = ?2 AND repo = ?3 AND pr = ?4 AND path = ?5
                   AND IFNULL(line, -1) = IFNULL(?6, -1) AND body_sha256 = ?7",
                params![
                    key.host,
                    key.owner,
                    key.repo,
                    key.pr as i64,
                    key.path,
                    key.line,
                    body_sha256
                ],
                |_| Ok(()),
            )
            .optional()?;
        Ok(found.is_some())
    }

    /// Record use of a host. Returns true if its API base URL or App id differs from the last run.
    pub fn touch_host(&self, name: &str, api_base_url: &str, app_id: u64) -> Result<bool> {
        let prev: Option<(String, i64)> = self
            .conn
            .query_row(
                "SELECT api_base_url, app_id FROM hosts_seen WHERE host = ?1",
                [name],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let changed = prev.is_some_and(|(u, a)| u != api_base_url || a != app_id as i64);
        self.conn.execute(
            "INSERT INTO hosts_seen (host, api_base_url, app_id, last_used)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(host) DO UPDATE SET
                 api_base_url = excluded.api_base_url,
                 app_id = excluded.app_id,
                 last_used = excluded.last_used",
            params![name, api_base_url, app_id as i64, now()],
        )?;
        Ok(changed)
    }

    /// Id of the latest run for this PR head that reached `posted`. Runs that only
    /// validated (`reviewed`, including dry runs) do not count.
    pub fn find_reviewed_head(
        &self,
        host: &str,
        owner: &str,
        repo: &str,
        pr: u64,
        head_sha: &str,
    ) -> Result<Option<i64>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id FROM runs
                 WHERE host = ?1 AND owner = ?2 AND repo = ?3 AND pr = ?4 AND head_sha = ?5
                   AND status = 'posted'
                 ORDER BY id DESC LIMIT 1",
                params![host, owner, repo, pr as i64, head_sha],
                |r| r.get(0),
            )
            .optional()?)
    }

    #[cfg(test)]
    fn table_exists(&self, name: &str) -> Result<bool> {
        Ok(self
            .conn
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
                [name],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// Stored error text of a run, if any.
    pub fn run_error(&self, id: i64) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT error FROM runs WHERE id = ?1", [id], |r| r.get(0))?)
    }

    /// Current status string of a run.
    pub fn run_status(&self, id: i64) -> Result<String> {
        Ok(self
            .conn
            .query_row("SELECT status FROM runs WHERE id = ?1", [id], |r| r.get(0))?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new_run(sha: &str) -> NewRun {
        NewRun {
            host: "github.com".into(),
            owner: "o".into(),
            repo: "r".into(),
            pr: 7,
            head_sha: sha.into(),
            finder_model: "m1".into(),
            reviewer_model: Some("m2".into()),
            run_dir: "/tmp/run".into(),
        }
    }

    fn key(line: Option<u32>) -> CommentKey {
        CommentKey {
            host: "github.com".into(),
            owner: "o".into(),
            repo: "r".into(),
            pr: 7,
            path: "src/a.rs".into(),
            line,
        }
    }

    #[test]
    fn migrations_create_all_tables() {
        let s = Store::open_in_memory().unwrap();
        for t in [
            "runs",
            "stages",
            "posted_reviews",
            "posted_comments",
            "hosts_seen",
        ] {
            assert!(s.table_exists(t).unwrap(), "missing table {t}");
        }
    }

    #[test]
    fn run_lifecycle_round_trips() {
        let s = Store::open_in_memory().unwrap();
        let id = s.insert_run(&new_run("aaa")).unwrap();
        assert_eq!(s.run_status(id).unwrap(), "running");
        s.set_run_status(id, RunStatus::Posted, None).unwrap();
        assert_eq!(s.run_status(id).unwrap(), "posted");
        s.set_run_status(id, RunStatus::Failed, Some("boom"))
            .unwrap();
        assert_eq!(s.run_status(id).unwrap(), "failed");
    }

    #[test]
    fn stages_and_reviews_record() {
        let s = Store::open_in_memory().unwrap();
        let run = s.insert_run(&new_run("aaa")).unwrap();
        let st = s.insert_stage(run, StageKind::Finder, Some("t1")).unwrap();
        s.finish_stage(st, StageStatus::Done, Some(Path::new("/r.md")), None)
            .unwrap();
        s.record_posted_review(run, 99, "https://x/y", "COMMENT", 3)
            .unwrap();
    }

    #[test]
    fn posted_comment_is_found_by_key_and_hash() {
        let s = Store::open_in_memory().unwrap();
        let run = s.insert_run(&new_run("aaa")).unwrap();
        s.record_posted_comment(run, &key(Some(3)), "h1").unwrap();
        assert!(s.posted_comment_exists(&key(Some(3)), "h1").unwrap());
        assert!(!s.posted_comment_exists(&key(Some(3)), "h2").unwrap());
        assert!(!s.posted_comment_exists(&key(Some(4)), "h1").unwrap());
        s.record_posted_comment(run, &key(None), "h1").unwrap();
        assert!(s.posted_comment_exists(&key(None), "h1").unwrap());
    }

    #[test]
    fn touch_host_reports_changed_api_url() {
        let s = Store::open_in_memory().unwrap();
        assert!(!s.touch_host("gh", "https://api.a", 1).unwrap());
        assert!(!s.touch_host("gh", "https://api.a", 1).unwrap());
        assert!(s.touch_host("gh", "https://api.b", 1).unwrap());
    }

    #[test]
    fn find_reviewed_head_matches_only_that_sha() {
        let s = Store::open_in_memory().unwrap();
        let id = s.insert_run(&new_run("A")).unwrap();
        assert_eq!(
            s.find_reviewed_head("github.com", "o", "r", 7, "A")
                .unwrap(),
            None
        );
        s.set_run_status(id, RunStatus::Reviewed, None).unwrap();
        assert_eq!(
            s.find_reviewed_head("github.com", "o", "r", 7, "A")
                .unwrap(),
            None,
            "reviewed must not count"
        );
        s.set_run_status(id, RunStatus::Posted, None).unwrap();
        assert_eq!(
            s.find_reviewed_head("github.com", "o", "r", 7, "A")
                .unwrap(),
            Some(id)
        );
        assert_eq!(
            s.find_reviewed_head("github.com", "o", "r", 7, "B")
                .unwrap(),
            None
        );
    }

    #[test]
    fn stage_terminal_is_recorded() {
        let s = Store::open_in_memory().unwrap();
        let run = s.insert_run(&new_run("A")).unwrap();
        let st = s.insert_stage(run, StageKind::Finder, None).unwrap();
        s.set_stage_terminal(st, "term-1").unwrap();
        let got: String = s
            .conn
            .query_row("SELECT terminal_id FROM stages WHERE id = ?1", [st], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(got, "term-1");
    }

    #[test]
    fn sweep_fails_only_old_running_rows_and_their_stages() {
        let s = Store::open_in_memory().unwrap();
        let old = s.insert_run(&new_run("A")).unwrap();
        let fresh = s.insert_run(&new_run("B")).unwrap();
        let posted = s.insert_run(&new_run("C")).unwrap();
        s.set_run_status(posted, RunStatus::Posted, None).unwrap();
        let old_stage = s.insert_stage(old, StageKind::Finder, None).unwrap();
        let fresh_stage = s.insert_stage(fresh, StageKind::Finder, None).unwrap();
        let long_ago = (chrono::Utc::now() - chrono::Duration::hours(6)).to_rfc3339();
        s.conn
            .execute(
                "UPDATE runs SET started_at = ?1 WHERE id = ?2",
                params![long_ago, old],
            )
            .unwrap();
        s.conn
            .execute(
                "UPDATE stages SET started_at = ?1 WHERE id = ?2",
                params![long_ago, old_stage],
            )
            .unwrap();
        assert_eq!(s.sweep_interrupted().unwrap(), 1);
        assert_eq!(s.run_status(old).unwrap(), "failed");
        assert_eq!(s.run_error(old).unwrap().as_deref(), Some("interrupted"));
        assert_eq!(
            s.run_status(fresh).unwrap(),
            "running",
            "fresh row must be left alone"
        );
        assert_eq!(s.run_status(posted).unwrap(), "posted");
        let stage_status = |id: i64| -> String {
            s.conn
                .query_row("SELECT status FROM stages WHERE id = ?1", [id], |r| {
                    r.get(0)
                })
                .unwrap()
        };
        assert_eq!(stage_status(old_stage), "failed");
        assert_eq!(stage_status(fresh_stage), "running");
    }

    #[test]
    fn record_posted_is_all_or_nothing() {
        let s = Store::open_in_memory().unwrap();
        let id = s.insert_run(&new_run("A")).unwrap();
        let key = CommentKey {
            host: "github.com".into(),
            owner: "o".into(),
            repo: "r".into(),
            pr: 7,
            path: "a".into(),
            line: Some(1),
        };
        s.record_posted(id, 9, "u", "COMMENT", &[(key.clone(), "h".into())])
            .unwrap();
        assert!(s.posted_comment_exists(&key, "h").unwrap());
    }

    #[test]
    fn open_creates_parent_dirs() {
        let d = std::env::temp_dir().join(format!("hatbot-store-{}", std::process::id()));
        let p = d.join("a/b/hatbot.db");
        Store::open(&p).unwrap();
        assert!(p.exists());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn default_db_path_is_under_home_local_share() {
        let p = default_db_path().expect("home dir");
        let home = directories::BaseDirs::new()
            .unwrap()
            .home_dir()
            .to_path_buf();
        assert_eq!(p, home.join(".local/share/hatbot/hatbot.db"));
    }
}
