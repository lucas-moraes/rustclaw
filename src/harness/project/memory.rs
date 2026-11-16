//! SQLite-backed project memory store.
//!
//! Caches the structural project summary keyed by project root. Uses the same
//! DB file as sessions (`harness.db`) with a dedicated table.
//!
//! Curated facts (from the `remember` tool) live in a per-project `_facts`
//! table, one row per fact, each carrying metadata (`kind`, `confidence`,
//! `hit_count`, `last_used`, `archived`) to enable ranking, promotion and GC.

use super::profiler::{ProjectContext, StackKind};
use crate::harness::project::table::table_name;
use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Known fact kinds (free-form strings are allowed, these are the common ones).
#[allow(dead_code)] // documented reference values; `remember` accepts them.
pub const KIND_FACT: &str = "fact";
#[allow(dead_code)]
pub const KIND_COMMAND: &str = "command";
#[allow(dead_code)]
pub const KIND_CONVENTION: &str = "convention";
#[allow(dead_code)]
pub const KIND_PATTERN: &str = "pattern";
#[allow(dead_code)]
pub const KIND_DECISION: &str = "decision";
#[allow(dead_code)]
pub const KIND_TRAP: &str = "trap";

/// Confidence levels for a fact.
pub const CONFIDENCE_INFERRED: &str = "inferred";
pub const CONFIDENCE_CONFIRMED: &str = "confirmed";

/// Facts unused for this many days are archived by the GC cycle.
pub const STALE_DAYS: i64 = 60;

/// Minimum interval between automatic GC runs (per project).
pub const AUTO_GC_MIN_INTERVAL: chrono::Duration = chrono::Duration::hours(24);

// Re-imported from scoring.rs.
use super::scoring::{
    fts_escape, jaccard, normalize_fact, strip_timestamp_prefix, texts_contradict,
    DEDUP_JACCARD_THRESHOLD,
};
#[allow(unused_imports)]
pub use super::scoring::{
    is_memory_block, render_memory, render_memory_ranked, score_fact, score_fact_bm25,
    strip_memory_blocks, MemoryFact, AUTO_PROMOTE_HITS, MAX_MEMORY_CHARS, MAX_SUMMARY_CHARS,
    MEMORY_BLOCK_END, MEMORY_BLOCK_START,
};

/// A persisted row of project memory.
#[allow(dead_code)] // `remember` tool (next phase) reads/updates these.
#[derive(Clone, Debug)]
pub struct ProjectMemoryRow {
    pub project_path: String,
    pub stack: String,
    pub summary: String,
    pub archive: String,
    pub manifest_mtimes: HashMap<String, u64>,
}

impl ProjectMemoryRow {
    #[allow(dead_code)]
    pub fn from_context(ctx: &ProjectContext) -> Self {
        Self {
            project_path: ctx.cwd.to_string_lossy().to_string(),
            stack: stack_name(ctx.stack).to_string(),
            summary: String::new(),
            archive: String::new(),
            manifest_mtimes: ctx
                .source_mtimes
                .iter()
                .map(|(p, m)| (p.to_string_lossy().to_string(), *m))
                .collect(),
        }
    }
}

fn stack_name(s: StackKind) -> &'static str {
    match s {
        StackKind::Rust => "rust",
        StackKind::Node => "node",
        StackKind::Python => "python",
        StackKind::Go => "go",
        StackKind::Cpp => "cpp",
        StackKind::Ruby => "ruby",
        StackKind::Java => "java",
        StackKind::Php => "php",
        StackKind::Elixir => "elixir",
        StackKind::Swift => "swift",
        StackKind::Zig => "zig",
        StackKind::Deno => "deno",
        StackKind::Bun => "bun",
        StackKind::Dotnet => "dotnet",
        StackKind::Unknown => "unknown",
    }
}

pub struct ProjectMemoryStore {
    conn: Mutex<Connection>,
}

impl ProjectMemoryStore {
    /// Opens (and migrates) the store on the same DB file as sessions.
    pub fn open(db_path: &Path) -> Result<Self> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create data dir {}", parent.display()))?;
        }
        let conn = Connection::open(db_path)
            .with_context(|| format!("failed to open project memory db {}", db_path.display()))?;
        conn.execute_batch("PRAGMA journal_mode=WAL;")
            .context("failed to set journal mode")?;
        // Wait instead of failing with SQLITE_BUSY when another process
        // (e.g. a second rustclaw instance) holds the write lock.
        conn.execute_batch("PRAGMA busy_timeout=5000;")
            .context("failed to set busy timeout")?;
        let store = Self {
            conn: Mutex::new(conn),
        };
        store.migrate_legacy()?;
        Ok(store)
    }

    /// Creates the per-project memory table for `cwd` (idempotent).
    pub fn ensure_project(&self, cwd: &Path) -> Result<()> {
        let table = table_name(cwd, "memory");
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute_batch(&format!(
            "CREATE TABLE IF NOT EXISTS {table} (
                project_path TEXT PRIMARY KEY,
                stack TEXT NOT NULL,
                summary TEXT NOT NULL DEFAULT '',
                commands TEXT NOT NULL DEFAULT '{{}}',
                manifest_mtimes TEXT NOT NULL DEFAULT '{{}}',
                archive TEXT NOT NULL DEFAULT '',
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_{table}_path ON {table}(project_path);"
        ))
        .with_context(|| {
            format!(
                "failed to ensure project memory table for {}",
                cwd.display()
            )
        })?;
        // Idempotent migration: add the `archive` column to pre-existing tables.
        let has_archive: bool = conn
            .query_row(
                &format!("SELECT COUNT(*) FROM pragma_table_info('{table}') WHERE name='archive'"),
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0)
            > 0;
        if !has_archive {
            conn.execute_batch(&format!(
                "ALTER TABLE {table} ADD COLUMN archive TEXT NOT NULL DEFAULT '';"
            ))
            .with_context(|| format!("failed to add archive column to {table}"))?;
        }
        Ok(())
    }

    /// Creates the per-project facts table (one row per curated fact) and
    /// migrates any legacy facts embedded in the `summary` column into it.
    /// Idempotent.
    pub fn ensure_facts(&self, cwd: &Path) -> Result<()> {
        self.ensure_project(cwd)?;
        let table = table_name(cwd, "facts");
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute_batch(&format!(
            "CREATE TABLE IF NOT EXISTS {table} (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                text TEXT NOT NULL,
                kind TEXT NOT NULL DEFAULT '{KIND_FACT}',
                confidence TEXT NOT NULL DEFAULT '{CONFIDENCE_INFERRED}',
                hit_count INTEGER NOT NULL DEFAULT 0,
                last_used TEXT,
                archived INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_{table}_archived ON {table}(archived);"
        ))
        .with_context(|| format!("failed to ensure facts table for {}", cwd.display()))?;
        // Same lock guard (re-locking would deadlock the non-reentrant Mutex).
        self.ensure_facts_fts(&conn, &table)?;
        drop(conn);

        // Migrate legacy facts embedded in the summary (lines starting with
        // `- [timestamp]`) into the facts table, then strip them from summary.
        self.migrate_summary_facts(cwd)
    }

    /// Creates the FTS5 full-text index over the facts table (idempotent).
    /// Uses an external-content virtual table kept in sync by triggers, so
    /// every write path (append/dedup/archive/delete/clear) stays indexed
    /// automatically. Rebuilds the index when the table pre-dates FTS.
    fn ensure_facts_fts(&self, conn: &Connection, table: &str) -> Result<()> {
        let fts = format!("{table}_fts");
        let exists: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
                params![fts],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0)
            > 0;
        if !exists {
            conn.execute_batch(&format!(
                "CREATE VIRTUAL TABLE {fts} USING fts5(text, content='{table}', content_rowid='id');
                 CREATE TRIGGER {table}_fts_ai AFTER INSERT ON {table} BEGIN
                     INSERT INTO {fts}(rowid, text) VALUES (new.id, new.text);
                 END;
                 CREATE TRIGGER {table}_fts_ad AFTER DELETE ON {table} BEGIN
                     INSERT INTO {fts}({fts}, rowid, text) VALUES('delete', old.id, old.text);
                 END;
                 CREATE TRIGGER {table}_fts_au AFTER UPDATE ON {table} BEGIN
                     INSERT INTO {fts}({fts}, rowid, text) VALUES('delete', old.id, old.text);
                     INSERT INTO {fts}(rowid, text) VALUES (new.id, new.text);
                 END;"
            ))
            .with_context(|| format!("failed to create FTS index {fts}"))?;
            // Index pre-existing rows (migration for tables created before FTS).
            conn.execute_batch(&format!(
                "INSERT INTO {fts}({fts}, rowid, text) SELECT 'rebuild', id, text FROM {table};"
            ))
            .with_context(|| format!("failed to rebuild FTS index {fts}"))?;
        }
        Ok(())
    }

    /// Full-text search over the project's facts using FTS5 (BM25 ranking).
    /// Returns matching facts (active and archived) ordered by relevance.
    /// Falls back to an empty result when the query has no usable terms.
    pub fn search_facts(&self, cwd: &Path, query: &str) -> Result<Vec<(MemoryFact, f64)>> {
        self.ensure_facts(cwd)?;
        let table = table_name(cwd, "facts");
        let fts = format!("{table}_fts");
        let match_query = fts_escape(query);
        if match_query.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = conn
            .prepare(&format!(
                "SELECT f.id, f.text, f.kind, f.confidence, f.hit_count, f.last_used, f.archived,
                        bm25({fts}) AS rank
                 FROM {fts}
                 JOIN {table} f ON f.id = {fts}.rowid
                 WHERE {fts} MATCH ?1
                 ORDER BY rank"
            ))
            .context("failed to prepare facts FTS query")?;
        let rows = stmt
            .query_map(params![match_query], |r| {
                Ok((
                    MemoryFact {
                        id: r.get(0)?,
                        text: r.get(1)?,
                        kind: r.get(2)?,
                        confidence: r.get(3)?,
                        hit_count: r.get(4)?,
                        last_used: r.get(5)?,
                        archived: r.get::<_, i64>(6)? != 0,
                    },
                    r.get::<_, f64>(7)?,
                ))
            })
            .context("failed to run facts FTS query")?
            .collect::<std::result::Result<Vec<_>, _>>()
            .context("failed to collect facts FTS results")?;
        Ok(rows)
    }

    /// Runs the maintenance cycle (dedup + archive stale + compact) at most
    /// once per `min_interval` per project, tracked in a per-project meta
    /// table. Called on session startup; failures are logged, never fatal.
    pub fn maybe_auto_gc(&self, cwd: &Path, min_interval: chrono::Duration) -> Result<usize> {
        let meta = table_name(cwd, "memory_meta");
        {
            let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
            conn.execute_batch(&format!(
                "CREATE TABLE IF NOT EXISTS {meta} (key TEXT PRIMARY KEY, value TEXT NOT NULL);"
            ))
            .with_context(|| format!("failed to ensure meta table {meta}"))?;
            let last: Option<String> = conn
                .query_row(
                    &format!("SELECT value FROM {meta} WHERE key='last_gc_at'"),
                    [],
                    |r| r.get(0),
                )
                .ok();
            if let Some(last) = last {
                if let Ok(last) = chrono::DateTime::parse_from_rfc3339(&last) {
                    if chrono::Utc::now() - last.with_timezone(&chrono::Utc) < min_interval {
                        return Ok(0); // throttled
                    }
                }
            }
        }
        let n = self.gc(cwd)?;
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute(
            &format!(
                "INSERT INTO {meta} (key, value) VALUES ('last_gc_at', ?1)
                 ON CONFLICT(key) DO UPDATE SET value=excluded.value"
            ),
            params![chrono::Utc::now().to_rfc3339()],
        )
        .context("failed to record last_gc_at")?;
        Ok(n)
    }

    /// Full maintenance cycle: dedup, archive stale facts, compact.
    pub fn gc(&self, cwd: &Path) -> Result<usize> {
        let mut n = self.dedup(cwd)?;
        n += self.archive_stale(cwd, STALE_DAYS)?;
        n += self.compact(cwd)?;
        Ok(n)
    }

    /// Moves legacy `- [timestamp] ...` lines from the `summary` column into
    /// the facts table (idempotent; no-op when there are none).
    fn migrate_summary_facts(&self, cwd: &Path) -> Result<()> {
        let Some(row) = self.load(cwd)? else {
            return Ok(());
        };
        let mut legacy: Vec<String> = Vec::new();
        let mut kept: Vec<String> = Vec::new();
        for line in row.summary.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with("- [") {
                legacy.push(trimmed.to_string());
            } else if !trimmed.is_empty() {
                kept.push(trimmed.to_string());
            }
        }
        if legacy.is_empty() {
            return Ok(());
        }
        let table = table_name(cwd, "facts");
        let now = chrono::Utc::now().to_rfc3339();
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        for fact in &legacy {
            conn.execute(
                &format!(
                    "INSERT INTO {table}
                        (text, kind, confidence, hit_count, last_used, archived, created_at, updated_at)
                     VALUES (?1, '{KIND_FACT}', '{CONFIDENCE_INFERRED}', 0, NULL, 0, ?2, ?2)"
                ),
                params![fact, now],
            )
            .context("failed to migrate legacy summary fact")?;
        }
        drop(conn);
        self.set_summary(cwd, &kept.join("\n"))
    }

    /// Migrates rows from the legacy flat `project_memory` table into per-project
    /// tables (idempotent; no-op if the legacy table is absent).
    fn migrate_legacy(&self) -> Result<()> {
        let has_legacy: bool = {
            let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
            conn.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='project_memory'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0)
                > 0
        };
        if !has_legacy {
            return Ok(());
        }

        // Snapshot legacy rows while holding the lock, then release it.
        let rows: Vec<(String, String, String, String)> = {
            let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
            let mut stmt = conn
                .prepare(
                    "SELECT project_path, stack, summary, manifest_mtimes
                     FROM project_memory",
                )
                .context("failed to prepare legacy project memory read")?;
            let rows = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                .context("failed to read legacy project memory")?
                .collect::<std::result::Result<_, _>>()
                .context("failed to collect legacy project memory")?;
            rows
        };

        // Ensure per-project memory tables exist before inserting (no lock held).
        let mut projects = std::collections::BTreeSet::new();
        for (project_path, _, _, _) in &rows {
            projects.insert(PathBuf::from(project_path));
        }
        for p in &projects {
            self.ensure_project(p)?;
        }

        // Insert phase (re-lock).
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        for (project_path, stack, summary, mtimes_json) in rows {
            let cwd = Path::new(&project_path);
            let table = table_name(cwd, "memory");
            let now = chrono::Utc::now().to_rfc3339();
            conn.execute(
                &format!(
                    "INSERT OR IGNORE INTO {table}
                        (project_path, stack, summary, commands, manifest_mtimes, created_at, updated_at)
                     VALUES (?1, ?2, ?3, '{{}}', ?4, ?5, ?5)"
                ),
                params![project_path, stack, summary, mtimes_json, now],
            )
            .context("failed to migrate legacy project memory row")?;
        }
        conn.execute_batch("DROP TABLE IF EXISTS project_memory;")
            .context("failed to drop legacy project memory table")?;
        Ok(())
    }

    pub fn load(&self, cwd: &Path) -> Result<Option<ProjectMemoryRow>> {
        self.ensure_project(cwd)?;
        let table = table_name(cwd, "memory");
        let key = cwd.to_string_lossy().to_string();
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let row = conn
            .query_row(
                &format!(
                    "SELECT project_path, stack, summary, archive, manifest_mtimes
                     FROM {table} WHERE project_path = ?1"
                ),
                params![key],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                    ))
                },
            )
            .optional()
            .context("failed to query project memory")?;

        let Some((path, stack, summary, archive, mtimes_json)) = row else {
            return Ok(None);
        };
        let manifest_mtimes: HashMap<String, u64> =
            serde_json::from_str(&mtimes_json).unwrap_or_default();
        Ok(Some(ProjectMemoryRow {
            project_path: path,
            stack,
            summary,
            archive,
            manifest_mtimes,
        }))
    }

    /// Upserts a structural summary row (recomputed without LLM).
    pub fn upsert_summary(&self, ctx: &ProjectContext, summary: &str) -> Result<()> {
        self.ensure_project(&ctx.cwd)?;
        let table = table_name(&ctx.cwd, "memory");
        let key = ctx.cwd.to_string_lossy().to_string();
        let mtimes_json = serde_json::to_string(&ctx.source_mtimes)?;
        let now = chrono::Utc::now().to_rfc3339();
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute(
            &format!(
                "INSERT INTO {table}
                    (project_path, stack, summary, commands, manifest_mtimes, created_at, updated_at)
                VALUES (?1, ?2, ?3, '{{}}', ?4, ?5, ?5)
                ON CONFLICT(project_path) DO UPDATE SET
                    stack = excluded.stack,
                    summary = excluded.summary,
                    manifest_mtimes = excluded.manifest_mtimes,
                    updated_at = excluded.updated_at"
            ),
            params![key, stack_name(ctx.stack), summary, mtimes_json, now],
        )
        .context("failed to upsert project memory")?;
        Ok(())
    }

    /// Appends a curated fact to the project's memory (used by the `remember`
    /// tool). Inserts a row into the facts table with the given metadata.
    /// Hard cap on active facts per project. When exceeded, the oldest
    /// lowest-hit facts are archived to make room.
    pub const MAX_ACTIVE_FACTS: usize = 500;

    pub fn append_fact(&self, cwd: &Path, text: &str, kind: &str, confidence: &str) -> Result<()> {
        self.ensure_facts(cwd)?;
        self.enforce_fact_cap(cwd)?;
        let table = table_name(cwd, "facts");
        let now = chrono::Utc::now().to_rfc3339();
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute(
            &format!(
                "INSERT INTO {table}
                    (text, kind, confidence, hit_count, last_used, archived, created_at, updated_at)
                 VALUES (?1, ?2, ?3, 0, NULL, 0, ?4, ?4)"
            ),
            params![text, kind, confidence, now],
        )
        .context("failed to append project memory fact")?;
        Ok(())
    }

    /// Archives the oldest, least-used active facts until the active count
    /// is below `MAX_ACTIVE_FACTS` (leaving room for the new one).
    fn enforce_fact_cap(&self, cwd: &Path) -> Result<()> {
        let table = table_name(cwd, "facts");
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let count: i64 = conn
            .query_row(
                &format!("SELECT COUNT(*) FROM {table} WHERE archived = 0"),
                [],
                |r| r.get(0),
            )
            .context("failed to count active facts")?;
        if count < Self::MAX_ACTIVE_FACTS as i64 {
            return Ok(());
        }
        let overflow = count - (Self::MAX_ACTIVE_FACTS as i64) + 1;
        let n = conn
            .execute(
                &format!(
                    "UPDATE {table} SET archived = 1 WHERE id IN (
                        SELECT id FROM {table} WHERE archived = 0
                        ORDER BY hit_count ASC, id ASC LIMIT ?1
                    )"
                ),
                params![overflow],
            )
            .context("failed to enforce fact cap")?;
        if n > 0 {
            tracing::info!(
                "fact cap: archived {n} facts (limit {})",
                Self::MAX_ACTIVE_FACTS
            );
        }
        Ok(())
    }

    /// Returns active facts that likely contradict `fact` (same subject,
    /// opposite value). Heuristic: high Jaccard overlap (>= 0.5) but not a
    /// duplicate, with a negation/antonym flip between the two texts.
    pub fn find_contradictions(&self, cwd: &Path, fact: &str) -> Result<Vec<String>> {
        let norm = normalize_fact(fact);
        let norm_words = norm.split_whitespace().count();
        let mut out = Vec::new();
        for f in self.list_fact_rows(cwd)? {
            if f.archived {
                continue;
            }
            let other = strip_timestamp_prefix(&f.text);
            let other_norm = normalize_fact(&other);
            let other_words = other_norm.split_whitespace().count();
            let ratio = (norm_words.min(other_words) as f64
                / (norm_words.max(other_words) as f64).max(1.0))
            .max(0.0);
            if ratio < 0.5 {
                continue;
            }
            let sim = jaccard(&norm, &other_norm);
            if !(0.5..=DEDUP_JACCARD_THRESHOLD).contains(&sim) {
                continue;
            }
            if texts_contradict(&norm, &other_norm) {
                out.push(other);
            }
        }
        Ok(out)
    }

    /// Appends curated content to the summary (legacy path, kept for
    /// compatibility). New facts should use `append_fact`.
    #[allow(dead_code)]
    pub fn append(&self, cwd: &Path, content: &str) -> Result<()> {
        self.append_fact(cwd, content, KIND_FACT, CONFIDENCE_INFERRED)
    }

    /// Returns the non-empty fact lines of the project's memory, 1-indexed.
    /// Facts are the newline-separated lines persisted by the `remember` tool.
    #[allow(dead_code)] // used by tests and kept for API compatibility.
    pub fn list_facts(&self, cwd: &Path) -> Result<Vec<(usize, String)>> {
        Ok(self
            .list_fact_rows(cwd)?
            .into_iter()
            .enumerate()
            .map(|(i, f)| (i + 1, f.text))
            .collect())
    }

    /// Returns all curated facts (active + archived) with their metadata,
    /// ordered by id. 1-indexed position is the caller's concern.
    pub fn list_fact_rows(&self, cwd: &Path) -> Result<Vec<MemoryFact>> {
        self.ensure_facts(cwd)?;
        let table = table_name(cwd, "facts");
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = conn
            .prepare(&format!(
                "SELECT id, text, kind, confidence, hit_count, last_used, archived
                 FROM {table} ORDER BY id"
            ))
            .context("failed to prepare facts read")?;
        let rows = stmt
            .query_map([], |r| {
                Ok(MemoryFact {
                    id: r.get(0)?,
                    text: r.get(1)?,
                    kind: r.get(2)?,
                    confidence: r.get(3)?,
                    hit_count: r.get(4)?,
                    last_used: r.get(5)?,
                    archived: r.get::<_, i64>(6)? != 0,
                })
            })
            .context("failed to query facts")?
            .collect::<std::result::Result<Vec<_>, _>>()
            .context("failed to collect facts")?;
        Ok(rows)
    }

    /// Returns the active (non-archived) facts, ordered by id.
    pub fn active_facts(&self, cwd: &Path) -> Result<Vec<MemoryFact>> {
        Ok(self
            .list_fact_rows(cwd)?
            .into_iter()
            .filter(|f| !f.archived)
            .collect())
    }

    /// Removes the fact at `index` (1-based) from the facts table.
    /// Returns `Ok(true)` if a fact was removed, `Ok(false)` when the index is
    /// out of range or the project has no persisted memory.
    pub fn delete_fact_by_index(&self, cwd: &Path, index: usize) -> Result<bool> {
        let facts = self.list_fact_rows(cwd)?;
        if index == 0 || index > facts.len() {
            return Ok(false);
        }
        let id = facts[index - 1].id;
        let table = table_name(cwd, "facts");
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute(&format!("DELETE FROM {table} WHERE id = ?1"), params![id])
            .context("failed to delete project memory fact")?;
        Ok(true)
    }

    /// Empties all persisted facts for the project (idempotent).
    pub fn clear_memory(&self, cwd: &Path) -> Result<()> {
        self.ensure_facts(cwd)?;
        let table = table_name(cwd, "facts");
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute(&format!("DELETE FROM {table}"), [])
            .context("failed to clear project memory facts")?;
        Ok(())
    }

    /// Increments `hit_count` and updates `last_used` for a fact (by id).
    pub fn bump_usage(&self, cwd: &Path, id: i64) -> Result<()> {
        self.ensure_facts(cwd)?;
        let table = table_name(cwd, "facts");
        let now = chrono::Utc::now().to_rfc3339();
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute(
            &format!(
                "UPDATE {table} SET hit_count = hit_count + 1, last_used = ?1, updated_at = ?1
                 WHERE id = ?2"
            ),
            params![now, id],
        )
        .context("failed to bump fact usage")?;
        Ok(())
    }

    /// Sets the `archived` flag for a fact (by id).
    pub fn set_archived(&self, cwd: &Path, id: i64, archived: bool) -> Result<()> {
        self.ensure_facts(cwd)?;
        let table = table_name(cwd, "facts");
        let now = chrono::Utc::now().to_rfc3339();
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute(
            &format!("UPDATE {table} SET archived = ?1, updated_at = ?2 WHERE id = ?3"),
            params![if archived { 1 } else { 0 }, now, id],
        )
        .context("failed to set fact archived")?;
        Ok(())
    }

    /// Merges duplicate facts (same normalized text): keeps the most recent
    /// active one, sums `hit_count`, archives the rest. Returns the number of
    /// facts merged (archived as duplicates).
    pub fn dedup(&self, cwd: &Path) -> Result<usize> {
        let facts = self.list_fact_rows(cwd)?;
        // Exact-normalized groups first (cheap), then fuzzy Jaccard pass.
        let mut by_norm: std::collections::HashMap<String, Vec<MemoryFact>> =
            std::collections::HashMap::new();
        for f in &facts {
            by_norm
                .entry(normalize_fact(&f.text))
                .or_default()
                .push(f.clone());
        }
        let mut merged = 0usize;
        for group in by_norm.values() {
            if group.len() < 2 {
                continue;
            }
            // Keep the most recent active fact; archive the rest.
            let mut sorted = group.clone();
            sorted.sort_by_key(|f| std::cmp::Reverse(f.id));
            let keep = &sorted[0];
            let total_hits: i64 = group.iter().map(|f| f.hit_count).sum();
            for dup in &sorted[1..] {
                if !dup.archived {
                    self.set_archived(cwd, dup.id, true)?;
                    merged += 1;
                }
            }
            // Sum hit counts into the kept fact.
            if total_hits > keep.hit_count {
                let table = table_name(cwd, "facts");
                let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
                conn.execute(
                    &format!("UPDATE {table} SET hit_count = ?1 WHERE id = ?2"),
                    params![total_hits, keep.id],
                )
                .context("failed to sum fact hit counts")?;
            }
        }
        // Fuzzy pass: near-duplicates (Jaccard >= threshold) that survived the
        // exact pass. O(n²) over active facts, but n is small (hundreds) and
        // this runs at most once a day.
        let active: Vec<MemoryFact> = self
            .list_fact_rows(cwd)?
            .into_iter()
            .filter(|f| !f.archived)
            .collect();
        let mut archived_ids: std::collections::HashSet<i64> = std::collections::HashSet::new();
        let mut norm_cache: Vec<(i64, String, usize)> = active
            .iter()
            .map(|f| {
                let n = normalize_fact(&f.text);
                (f.id, n.clone(), n.split_whitespace().count())
            })
            .collect();
        // Sort by id descending so the newest fact is kept.
        norm_cache.sort_by_key(|(id, _, _)| std::cmp::Reverse(*id));
        for i in 0..norm_cache.len() {
            if archived_ids.contains(&norm_cache[i].0) {
                continue;
            }
            for j in (i + 1)..norm_cache.len() {
                if archived_ids.contains(&norm_cache[j].0) {
                    continue;
                }
                let (_, na, la) = &norm_cache[i];
                let (_, nb, lb) = &norm_cache[j];
                // Cheap pre-filter: word-count ratio below threshold implies
                // Jaccard below threshold.
                let ratio = *la.min(lb) as f64 / (*la.max(lb) as f64).max(1.0);
                if ratio < DEDUP_JACCARD_THRESHOLD {
                    continue;
                }
                if jaccard(na, nb) >= DEDUP_JACCARD_THRESHOLD {
                    let dup_id = norm_cache[j].0;
                    self.set_archived(cwd, dup_id, true)?;
                    archived_ids.insert(dup_id);
                    merged += 1;
                }
            }
        }
        Ok(merged)
    }

    /// Archives facts that have never been used (`hit_count == 0`) and whose
    /// `last_used` is older than `max_age_days`. Facts with
    /// `confidence == "confirmed"` are never archived. Returns the number
    /// archived.
    pub fn archive_stale(&self, cwd: &Path, max_age_days: i64) -> Result<usize> {
        let facts = self.list_fact_rows(cwd)?;
        let now = chrono::Utc::now();
        let mut archived = 0usize;
        for f in &facts {
            if f.archived || f.confidence == CONFIDENCE_CONFIRMED || f.hit_count > 0 {
                continue;
            }
            let stale = match &f.last_used {
                Some(ts) => match chrono::DateTime::parse_from_rfc3339(ts) {
                    Ok(t) => {
                        let age_days = now
                            .signed_duration_since(t.with_timezone(&chrono::Utc))
                            .num_days();
                        age_days > max_age_days
                    }
                    Err(_) => false,
                },
                None => false,
            };
            if stale {
                self.set_archived(cwd, f.id, true)?;
                archived += 1;
            }
        }
        Ok(archived)
    }

    /// Archives lower-priority active facts when the total size of active
    /// facts exceeds `MAX_SUMMARY_CHARS`, keeping the context lean. Facts with
    /// `confidence == "confirmed"` are never archived. Returns the number of
    /// facts moved to the archive.
    pub fn compact(&self, cwd: &Path) -> Result<usize> {
        let facts = self.active_facts(cwd)?;
        let total_bytes: usize = facts.iter().map(|f| f.text.len()).sum();
        if total_bytes <= MAX_SUMMARY_CHARS {
            return Ok(0);
        }
        let now = chrono::Utc::now();
        // Sort by score ascending so we archive the least relevant first.
        let mut sorted = facts.clone();
        sorted.sort_by(|a, b| {
            score_fact(a, "", &now)
                .partial_cmp(&score_fact(b, "", &now))
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        let mut moved = 0usize;
        let mut used = total_bytes;
        for fact in &sorted {
            if used <= MAX_SUMMARY_CHARS {
                break;
            }
            if fact.confidence == CONFIDENCE_CONFIRMED {
                continue;
            }
            self.set_archived(cwd, fact.id, true)?;
            used -= fact.text.len();
            moved += 1;
        }
        Ok(moved)
    }

    /// Auto-promotes heavily-used active facts (`hit_count >= threshold`) into
    /// permanent `SKILL.md` files under `<cwd>/.agents/skills/<slug>/` and
    /// archives the fact so it no longer pollutes active memory. Returns the
    /// promoted skill paths.
    pub fn auto_promote(&self, cwd: &Path, threshold: i64) -> Result<Vec<String>> {
        let facts: Vec<MemoryFact> = self
            .active_facts(cwd)?
            .into_iter()
            .filter(|f| f.hit_count >= threshold)
            .collect();
        let mut promoted = Vec::new();
        for fact in facts {
            let text = strip_timestamp_prefix(&fact.text);
            let slug = crate::harness::skill::loader::sanitize_id(&text);
            let dir = cwd.join(".agents").join("skills").join(&slug);
            std::fs::create_dir_all(&dir)
                .map_err(|e| anyhow::anyhow!("failed to create skill dir: {}", e))?;
            let skill_path = dir.join("SKILL.md");
            let body = format!(
                "---\nname: {}\ndescription: \"{}\"\n---\n\n{}",
                slug, fact.kind, text
            );
            std::fs::write(&skill_path, body)
                .map_err(|e| anyhow::anyhow!("failed to write SKILL.md: {}", e))?;
            self.set_archived(cwd, fact.id, true)?;
            promoted.push(skill_path.display().to_string());
        }
        Ok(promoted)
    }

    /// Overwrites the project's `summary` column (used by memory management).
    fn set_summary(&self, cwd: &Path, summary: &str) -> Result<()> {
        self.ensure_project(cwd)?;
        let table = table_name(cwd, "memory");
        let key = cwd.to_string_lossy().to_string();
        let now = chrono::Utc::now().to_rfc3339();
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute(
            &format!("UPDATE {table} SET summary = ?1, updated_at = ?2 WHERE project_path = ?3"),
            params![summary, now, key],
        )
        .context("failed to update project memory")?;
        Ok(())
    }

    /// True if any current manifest mtime differs from the persisted snapshot.
    pub fn needs_regen(&self, cwd: &Path, current: &ProjectContext) -> Result<bool> {
        let Some(row) = self.load(cwd)? else {
            return Ok(true);
        };
        for (p, mtime) in &current.source_mtimes {
            let key = p.to_string_lossy().to_string();
            if row.manifest_mtimes.get(&key) != Some(mtime) {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, ProjectMemoryStore) {
        let dir = tempfile::tempdir().unwrap();
        let s = ProjectMemoryStore::open(&dir.path().join("test.db")).unwrap();
        (dir, s)
    }

    fn ctx(cwd: &Path) -> ProjectContext {
        let mut c = ProjectContext {
            cwd: cwd.to_path_buf(),
            stack: StackKind::Rust,
            ..Default::default()
        };
        c.source_mtimes.insert(cwd.join("Cargo.toml"), 1000);
        c
    }

    #[test]
    fn test_upsert_and_load() {
        let (d, s) = store();
        let c = ctx(d.path());
        s.upsert_summary(&c, "# Project context\n- Stack: rust")
            .unwrap();
        let row = s.load(d.path()).unwrap().unwrap();
        assert_eq!(row.stack, "rust");
        assert!(row.summary.contains("Stack: rust"));
    }

    #[test]
    fn test_load_missing_returns_none() {
        let (d, s) = store();
        assert!(s.load(d.path()).unwrap().is_none());
    }

    #[test]
    fn test_append() {
        let (d, s) = store();
        let c = ctx(d.path());
        s.upsert_summary(&c, "base").unwrap();
        s.append(d.path(), "extra fact").unwrap();
        let row = s.load(d.path()).unwrap().unwrap();
        assert!(row.summary.contains("base"));
        // Appended facts go to the facts table, not the summary.
        let facts = s.list_fact_rows(d.path()).unwrap();
        assert_eq!(facts.len(), 1);
        assert!(facts[0].text.contains("extra fact"));
    }

    #[test]
    fn test_needs_regen() {
        let (d, s) = store();
        let c = ctx(d.path());
        s.upsert_summary(&c, "s").unwrap();
        assert!(!s.needs_regen(d.path(), &c).unwrap());

        let mut changed = ctx(d.path());
        changed
            .source_mtimes
            .insert(d.path().join("Cargo.toml"), 9999);
        assert!(s.needs_regen(d.path(), &changed).unwrap());
    }

    #[test]
    fn test_migrates_legacy_flat_table() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("test.db");
        let proj = dir.path().join("proj");

        // Legacy flat project_memory table.
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            conn.execute_batch(
                "CREATE TABLE project_memory (
                    project_path TEXT PRIMARY KEY, stack TEXT NOT NULL,
                    summary TEXT NOT NULL DEFAULT '', commands TEXT NOT NULL DEFAULT '{}',
                    manifest_mtimes TEXT NOT NULL DEFAULT '{}',
                    created_at TEXT NOT NULL, updated_at TEXT NOT NULL
                );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO project_memory
                    (project_path, stack, summary, created_at, updated_at)
                 VALUES (?1, 'rust', 'legacy memory line', '2024-01-01T00:00:00+00:00', '2024-01-01T00:00:00+00:00')",
                params![proj.to_string_lossy().to_string()],
            )
            .unwrap();
        }

        let store = ProjectMemoryStore::open(&db).unwrap();
        let row = store.load(&proj).unwrap().unwrap();
        assert_eq!(row.stack, "rust");
        assert!(row.summary.contains("legacy memory line"));

        let conn = rusqlite::Connection::open(&db).unwrap();
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='project_memory'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn test_list_facts_empty() {
        let (d, s) = store();
        assert!(s.list_facts(d.path()).unwrap().is_empty());
    }

    #[test]
    fn test_list_facts_numbered() {
        let (d, s) = store();
        s.append(d.path(), "fact one").unwrap();
        s.append(d.path(), "fact two").unwrap();
        let facts = s.list_facts(d.path()).unwrap();
        assert_eq!(facts.len(), 2);
        assert_eq!(facts[0].0, 1);
        assert!(facts[0].1.contains("fact one"));
        assert_eq!(facts[1].0, 2);
        assert!(facts[1].1.contains("fact two"));
    }

    #[test]
    fn test_delete_fact_by_index() {
        let (d, s) = store();
        s.append(d.path(), "fact one").unwrap();
        s.append(d.path(), "fact two").unwrap();
        s.append(d.path(), "fact three").unwrap();

        assert!(s.delete_fact_by_index(d.path(), 2).unwrap());
        let facts = s.list_facts(d.path()).unwrap();
        assert_eq!(facts.len(), 2);
        assert!(facts[0].1.contains("fact one"));
        assert!(facts[1].1.contains("fact three"));
    }

    #[test]
    fn test_delete_fact_out_of_range_returns_false() {
        let (d, s) = store();
        s.append(d.path(), "fact one").unwrap();
        assert!(!s.delete_fact_by_index(d.path(), 0).unwrap());
        assert!(!s.delete_fact_by_index(d.path(), 5).unwrap());
        assert_eq!(s.list_facts(d.path()).unwrap().len(), 1);
    }

    #[test]
    fn test_clear_memory() {
        let (d, s) = store();
        s.append(d.path(), "fact one").unwrap();
        s.append(d.path(), "fact two").unwrap();
        s.clear_memory(d.path()).unwrap();
        assert!(s.list_facts(d.path()).unwrap().is_empty());
        // Idempotent: clearing again succeeds.
        s.clear_memory(d.path()).unwrap();
    }

    #[test]
    fn test_append_fact_metadata() {
        let (d, s) = store();
        s.append_fact(d.path(), "fact one", "command", "confirmed")
            .unwrap();
        let facts = s.list_fact_rows(d.path()).unwrap();
        assert_eq!(facts.len(), 1);
        assert_eq!(facts[0].kind, "command");
        assert_eq!(facts[0].confidence, "confirmed");
        assert_eq!(facts[0].hit_count, 0);
        assert!(!facts[0].archived);
    }

    #[test]
    fn test_bump_usage() {
        let (d, s) = store();
        s.append_fact(d.path(), "fact one", "fact", "inferred")
            .unwrap();
        let id = s.list_fact_rows(d.path()).unwrap()[0].id;
        s.bump_usage(d.path(), id).unwrap();
        s.bump_usage(d.path(), id).unwrap();
        let facts = s.list_fact_rows(d.path()).unwrap();
        assert_eq!(facts[0].hit_count, 2);
        assert!(facts[0].last_used.is_some());
    }

    #[test]
    fn test_set_archived() {
        let (d, s) = store();
        s.append_fact(d.path(), "fact one", "fact", "inferred")
            .unwrap();
        let id = s.list_fact_rows(d.path()).unwrap()[0].id;
        s.set_archived(d.path(), id, true).unwrap();
        let facts = s.list_fact_rows(d.path()).unwrap();
        assert!(facts[0].archived);
        assert!(s.active_facts(d.path()).unwrap().is_empty());
    }

    #[test]
    fn test_dedup_merges_duplicates() {
        let (d, s) = store();
        s.append_fact(
            d.path(),
            "- [2024-01-01 10:00] use cargo test",
            "fact",
            "inferred",
        )
        .unwrap();
        s.append_fact(
            d.path(),
            "- [2024-01-02 11:00] use cargo test",
            "fact",
            "inferred",
        )
        .unwrap();
        let id = s.list_fact_rows(d.path()).unwrap()[0].id;
        s.bump_usage(d.path(), id).unwrap();

        let merged = s.dedup(d.path()).unwrap();
        assert_eq!(merged, 1);
        let facts = s.list_fact_rows(d.path()).unwrap();
        // One active with summed hit_count, one archived.
        let active: Vec<_> = facts.iter().filter(|f| !f.archived).collect();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].hit_count, 1);
        assert_eq!(facts.iter().filter(|f| f.archived).count(), 1);
    }

    #[test]
    fn test_dedup_jaccard_near_duplicates() {
        let (d, s) = store();
        s.append_fact(
            d.path(),
            "deploy uses cargo build --release before upload",
            "fact",
            "inferred",
        )
        .unwrap();
        s.append_fact(
            d.path(),
            "deploy uses cargo build --release before upload now",
            "fact",
            "inferred",
        )
        .unwrap();
        // Distinct fact must survive.
        s.append_fact(d.path(), "database port is 5432", "fact", "inferred")
            .unwrap();
        let merged = s.dedup(d.path()).unwrap();
        assert_eq!(merged, 1, "near-duplicate pair merges once");
        let active: Vec<_> = s
            .list_fact_rows(d.path())
            .unwrap()
            .into_iter()
            .filter(|f| !f.archived)
            .collect();
        assert_eq!(active.len(), 2);
        // The newest of the pair is kept.
        assert!(active.iter().any(|f| f.text.contains("now")));
    }

    #[test]
    fn test_fact_cap_archives_oldest_lowest_hits() {
        let (d, s) = store();
        // Insert MAX_ACTIVE_FACTS facts, then one more.
        for i in 0..ProjectMemoryStore::MAX_ACTIVE_FACTS {
            s.append_fact(d.path(), &format!("fact number {i}"), "fact", "inferred")
                .unwrap();
        }
        let active = |s: &ProjectMemoryStore, d: &tempfile::TempDir| {
            s.list_fact_rows(d.path())
                .unwrap()
                .into_iter()
                .filter(|f| !f.archived)
                .count()
        };
        assert_eq!(active(&s, &d), ProjectMemoryStore::MAX_ACTIVE_FACTS);
        s.append_fact(d.path(), "the newest fact", "fact", "inferred")
            .unwrap();
        assert_eq!(
            active(&s, &d),
            ProjectMemoryStore::MAX_ACTIVE_FACTS,
            "cap enforced: oldest lowest-hit archived"
        );
        // The newest fact is active.
        assert!(s
            .list_fact_rows(d.path())
            .unwrap()
            .iter()
            .any(|f| f.text == "the newest fact" && !f.archived));
    }

    #[test]
    fn test_swarm_ttl_gc_expired() {
        let dir = tempfile::tempdir().unwrap();
        let sm = crate::harness::swarm::SharedMemory::open(&dir.path().join("t.db"), dir.path())
            .unwrap();
        sm.set("old", "v", "a").unwrap();
        // Backdate the row directly (guard dropped before further calls).
        {
            let conn = sm.conn_handle();
            conn.execute(
                &format!(
                    "UPDATE {} SET updated_at = datetime('now', '-40 days') WHERE key = 'old'",
                    sm.table_name()
                ),
                [],
            )
            .unwrap();
        }
        sm.set("fresh", "v", "a").unwrap();
        let removed = sm.gc_expired(30).unwrap();
        assert_eq!(removed, 1);
        assert!(sm.get("old").unwrap().is_none());
        assert!(sm.get("fresh").unwrap().is_some());
    }

    #[test]
    fn test_find_contradictions_negation() {
        let (d, s) = store();
        s.append_fact(
            d.path(),
            "the build is not deterministic",
            "fact",
            "inferred",
        )
        .unwrap();
        let hits = s
            .find_contradictions(d.path(), "the build is deterministic")
            .unwrap();
        assert_eq!(hits.len(), 1, "negation flip detected: {hits:?}");
    }

    #[test]
    fn test_find_contradictions_value_change() {
        let (d, s) = store();
        s.append_fact(d.path(), "database port is 5432", "fact", "inferred")
            .unwrap();
        let hits = s
            .find_contradictions(d.path(), "database port is 3306")
            .unwrap();
        assert_eq!(hits.len(), 1, "value change detected: {hits:?}");
    }

    #[test]
    fn test_find_contradictions_unrelated_not_flagged() {
        let (d, s) = store();
        s.append_fact(d.path(), "database port is 5432", "fact", "inferred")
            .unwrap();
        let hits = s
            .find_contradictions(d.path(), "deploy uses docker compose")
            .unwrap();
        assert!(hits.is_empty());
    }

    #[test]
    fn test_dedup_jaccard_below_threshold_kept() {
        let (d, s) = store();
        s.append_fact(
            d.path(),
            "deploy uses cargo build --release before upload",
            "fact",
            "inferred",
        )
        .unwrap();
        s.append_fact(
            d.path(),
            "deploy uses docker compose up for local tests",
            "fact",
            "inferred",
        )
        .unwrap();
        let merged = s.dedup(d.path()).unwrap();
        assert_eq!(merged, 0, "different facts are not merged");
    }

    #[test]
    fn test_archive_stale_skips_confirmed() {
        let (d, s) = store();
        // Old, unused, inferred → stale.
        s.append_fact(d.path(), "old fact", "fact", "inferred")
            .unwrap();
        let old_id = s.list_fact_rows(d.path()).unwrap()[0].id;
        // Force an old last_used.
        let table = table_name(d.path(), "facts");
        {
            let conn = s.conn.lock().unwrap_or_else(|e| e.into_inner());
            conn.execute(
                &format!("UPDATE {table} SET last_used = ?1 WHERE id = ?2"),
                params!["2020-01-01T00:00:00+00:00", old_id],
            )
            .unwrap();
        }
        // Confirmed fact, also old → must NOT be archived.
        s.append_fact(d.path(), "confirmed fact", "fact", "confirmed")
            .unwrap();
        let conf_id = s.list_fact_rows(d.path()).unwrap()[1].id;
        {
            let conn = s.conn.lock().unwrap_or_else(|e| e.into_inner());
            conn.execute(
                &format!("UPDATE {table} SET last_used = ?1 WHERE id = ?2"),
                params!["2020-01-01T00:00:00+00:00", conf_id],
            )
            .unwrap();
        }

        let archived = s.archive_stale(d.path(), 60).unwrap();
        assert_eq!(archived, 1);
        let facts = s.list_fact_rows(d.path()).unwrap();
        assert!(facts[0].archived);
        assert!(!facts[1].archived);
    }

    #[test]
    fn test_auto_promote_heavily_used_facts() {
        let (d, s) = store();
        s.append_fact(d.path(), "use cargo test", "command", "inferred")
            .unwrap();
        let id = s.list_fact_rows(d.path()).unwrap()[0].id;
        for _ in 0..AUTO_PROMOTE_HITS {
            s.bump_usage(d.path(), id).unwrap();
        }
        // Low-usage fact must not be promoted.
        s.append_fact(d.path(), "rarely used fact", "fact", "inferred")
            .unwrap();

        let promoted = s.auto_promote(d.path(), AUTO_PROMOTE_HITS).unwrap();
        assert_eq!(promoted.len(), 1);
        assert!(promoted[0].contains(".agents/skills/"));

        let skill_md = d
            .path()
            .join(".agents/skills/use-cargo-test")
            .join("SKILL.md");
        let content = std::fs::read_to_string(&skill_md).unwrap();
        assert!(content.contains("use cargo test"));
        assert!(content.contains("name: use-cargo-test"));

        // Promoted fact archived; low-usage fact still active.
        let facts = s.list_fact_rows(d.path()).unwrap();
        assert!(facts[0].archived);
        assert!(!facts[1].archived);
    }

    #[test]
    fn test_compact_archives_low_priority_facts() {
        let (d, s) = store();
        // Add enough active facts to exceed the byte budget.
        for i in 0..200 {
            s.append_fact(
                d.path(),
                &format!(
                    "- [2024-01-01 10:00] fact number {} with some padding text",
                    i
                ),
                "fact",
                "inferred",
            )
            .unwrap();
        }
        let total: usize = s
            .active_facts(d.path())
            .unwrap()
            .iter()
            .map(|f| f.text.len())
            .sum();
        assert!(total > MAX_SUMMARY_CHARS);

        let moved = s.compact(d.path()).unwrap();
        assert!(moved > 0);
        let active: Vec<_> = s.active_facts(d.path()).unwrap();
        let active_bytes: usize = active.iter().map(|f| f.text.len()).sum();
        assert!(active_bytes <= MAX_SUMMARY_CHARS);
    }

    #[test]
    fn test_compact_keeps_confirmed() {
        let (d, s) = store();
        // One confirmed fact must never be archived.
        s.append_fact(
            d.path(),
            "- [2024-01-01 10:00] confirmed fact with some padding text",
            "fact",
            "confirmed",
        )
        .unwrap();
        for i in 0..200 {
            s.append_fact(
                d.path(),
                &format!(
                    "- [2024-01-01 10:00] fact number {} with some padding text",
                    i
                ),
                "fact",
                "inferred",
            )
            .unwrap();
        }

        s.compact(d.path()).unwrap();
        let active = s.active_facts(d.path()).unwrap();
        assert!(active.iter().any(|f| f.confidence == "confirmed"));
    }

    #[test]
    fn test_migrates_summary_facts_into_facts_table() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("test.db");
        let proj = dir.path().join("proj");

        // Seed a legacy summary with `- [timestamp]` fact lines plus a plain line.
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            conn.execute_batch(&format!(
                "CREATE TABLE {} (
                    project_path TEXT PRIMARY KEY, stack TEXT NOT NULL,
                    summary TEXT NOT NULL DEFAULT '', commands TEXT NOT NULL DEFAULT '{{}}',
                    manifest_mtimes TEXT NOT NULL DEFAULT '{{}}',
                    created_at TEXT NOT NULL, updated_at TEXT NOT NULL
                );",
                crate::harness::project::table::table_name(&proj, "memory")
            ))
            .unwrap();
            conn.execute(
                &format!(
                    "INSERT INTO {} (project_path, stack, summary, created_at, updated_at)
                     VALUES (?1, 'rust', ?2, '2024-01-01T00:00:00+00:00', '2024-01-01T00:00:00+00:00')",
                    crate::harness::project::table::table_name(&proj, "memory")
                ),
                params![
                    proj.to_string_lossy().to_string(),
                    "- [2024-01-01 10:00] legacy fact\n- [2024-01-02 11:00] another fact\nplain structural line"
                ],
            )
            .unwrap();
        }

        let store = ProjectMemoryStore::open(&db).unwrap();
        let facts = store.list_fact_rows(&proj).unwrap();
        assert_eq!(facts.len(), 2);
        assert!(facts[0].text.contains("legacy fact"));
        assert!(facts[1].text.contains("another fact"));
        // Plain structural line stays in the summary.
        let row = store.load(&proj).unwrap().unwrap();
        assert!(row.summary.contains("plain structural line"));
        assert!(!row.summary.contains("legacy fact"));
    }

    fn fact(id: i64, text: &str, hits: i64, last_used: Option<&str>, archived: bool) -> MemoryFact {
        MemoryFact {
            id,
            text: text.to_string(),
            kind: "fact".to_string(),
            confidence: "inferred".to_string(),
            hit_count: hits,
            last_used: last_used.map(|s| s.to_string()),
            archived,
        }
    }

    #[test]
    fn test_score_prefers_lexical_match() {
        let now = chrono::Utc::now();
        let matching = fact(1, "use cargo test for the build", 0, None, false);
        let unrelated = fact(2, "log to stderr not stdout", 0, None, false);
        let s_match = score_fact(&matching, "how do I run cargo test?", &now);
        let s_unrelated = score_fact(&unrelated, "how do I run cargo test?", &now);
        assert!(s_match > s_unrelated);
    }

    #[test]
    fn test_score_prefers_recent_and_used() {
        let now = chrono::Utc::now();
        let recent = fact(1, "use cargo test", 0, Some(&now.to_rfc3339()), false);
        let stale = fact(2, "use cargo test", 0, None, false);
        assert!(score_fact(&recent, "cargo", &now) > score_fact(&stale, "cargo", &now));

        let used = fact(3, "use cargo test", 10, None, false);
        let unused = fact(4, "use cargo test", 0, None, false);
        assert!(score_fact(&used, "cargo", &now) > score_fact(&unused, "cargo", &now));
    }

    #[test]
    fn test_render_memory_bounds_by_budget() {
        let facts = vec![
            fact(1, "fact one", 0, None, false),
            fact(2, "fact two", 0, None, false),
            fact(3, "fact three", 0, None, false),
        ];
        // Tiny budget fits only the first fact.
        let out = render_memory(&facts, "", 12);
        assert!(out.contains("fact one"));
        assert!(!out.contains("fact two"));
        assert!(!out.contains("fact three"));
    }

    #[test]
    fn test_is_memory_block_detects_injected_prefix() {
        let rendered = render_memory(&[fact(1, "use cargo test", 0, None, false)], "", 2048);
        // Same shape the runtime injects (`memory_block_for`).
        let block = format!("{MEMORY_BLOCK_START}\n{rendered}{}\n{MEMORY_BLOCK_END}", "");
        assert!(is_memory_block(&block));
        // Plain user text is never a memory block.
        assert!(!is_memory_block("fix the login bug"));
        assert!(!is_memory_block(""));
        // Memory marker inside a larger message is NOT a prefix block.
        let mid = format!("intro\n{block}\nend");
        assert!(!is_memory_block(&mid));
    }

    #[test]
    fn test_render_memory_excludes_archived() {
        let facts = vec![
            fact(1, "fact one", 0, None, false),
            fact(2, "archived fact", 0, None, true),
        ];
        let out = render_memory(&facts, "", 1000);
        assert!(out.contains("fact one"));
        assert!(!out.contains("archived fact"));
    }

    #[test]
    fn test_render_memory_orders_by_relevance() {
        let facts = vec![
            fact(1, "unrelated thing", 0, None, false),
            fact(2, "use cargo test for build", 0, None, false),
        ];
        let out = render_memory(&facts, "how to run cargo test", 1000);
        // The matching fact should appear first.
        let pos_match = out.find("cargo test").unwrap();
        let pos_unrelated = out.find("unrelated").unwrap();
        assert!(pos_match < pos_unrelated);
    }

    #[test]
    fn test_render_memory_ranked_used_ids_tracks_included_facts() {
        let facts = vec![
            fact(1, "fact one", 0, None, false),
            fact(2, "fact two", 0, None, false),
            fact(3, "fact three", 0, None, false),
        ];
        let out = render_memory_ranked(&facts, "", 12, &Default::default());
        // Tiny budget fits only the first fact.
        assert_eq!(out.used_ids, vec![1]);
        assert!(out.text.contains("fact one"));
    }

    #[test]
    fn test_render_memory_ranked_truncated_fact_gets_no_hit() {
        // A fact whose text is longer than the whole budget is skipped
        // entirely (never half-included), so it must not appear in used_ids.
        let facts = vec![fact(
            1,
            "a very long fact that exceeds the budget",
            0,
            None,
            false,
        )];
        let out = render_memory_ranked(&facts, "", 5, &Default::default());
        assert!(out.used_ids.is_empty());
        assert!(out.text.is_empty());
    }

    #[test]
    fn test_render_memory_ranked_substring_fact_no_double_count() {
        // fact 2's text is a substring of fact 1's; only facts actually
        // rendered get ids (the old substring-based bump would count both).
        let facts = vec![
            fact(1, "use cargo test for the build", 0, None, false),
            fact(2, "cargo test", 0, None, false),
        ];
        let out = render_memory_ranked(&facts, "", 2048, &Default::default());
        assert_eq!(out.used_ids, vec![1, 2]);
    }

    #[test]
    fn test_maybe_auto_gc_runs_and_throttles() {
        let (dir, s) = store();
        let cwd = dir.path();
        s.append_fact(cwd, "alpha fact", "fact", "inferred")
            .unwrap();
        s.append_fact(cwd, "alpha fact", "fact", "inferred")
            .unwrap();

        // First call runs the gc (dedup archives the duplicate; rows remain,
        // one active + one archived).
        let n = s.maybe_auto_gc(cwd, AUTO_GC_MIN_INTERVAL).unwrap();
        assert!(n >= 1, "gc should have merged the duplicate, got {n}");
        let rows = s.list_fact_rows(cwd).unwrap();
        assert_eq!(rows.iter().filter(|f| !f.archived).count(), 1);

        // Second call within the interval is throttled.
        let n2 = s.maybe_auto_gc(cwd, AUTO_GC_MIN_INTERVAL).unwrap();
        assert_eq!(n2, 0, "gc within interval must be throttled");

        // After the interval elapses it runs again.
        {
            let meta = table_name(cwd, "memory_meta");
            let conn = s.conn.lock().unwrap_or_else(|e| e.into_inner());
            conn.execute(
                &format!(
                    "UPDATE {meta} SET value='2020-01-01T00:00:00+00:00' WHERE key='last_gc_at'"
                ),
                [],
            )
            .unwrap();
        }
        let n3 = s.maybe_auto_gc(cwd, AUTO_GC_MIN_INTERVAL).unwrap();
        let _ = n3; // runs again after the interval; result count is irrelevant
    }

    #[test]
    fn test_maybe_auto_gc_corrupt_timestamp_runs_anyway() {
        let (dir, s) = store();
        let cwd = dir.path();
        s.append_fact(cwd, "some fact", "fact", "inferred").unwrap();
        // Pre-seed a corrupt last_gc_at; gc must still run (not panic/error).
        {
            let meta = table_name(cwd, "memory_meta");
            let conn = s.conn.lock().unwrap_or_else(|e| e.into_inner());
            conn.execute_batch(&format!(
                "CREATE TABLE IF NOT EXISTS {meta} (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 INSERT INTO {meta} VALUES ('last_gc_at', 'not-a-date');"
            ))
            .unwrap();
        }
        s.maybe_auto_gc(cwd, AUTO_GC_MIN_INTERVAL).unwrap();
        // last_gc_at is now a valid rfc3339 timestamp.
        let conn = s.conn.lock().unwrap_or_else(|e| e.into_inner());
        let v: String = conn
            .query_row(
                &format!(
                    "SELECT value FROM {} WHERE key='last_gc_at'",
                    table_name(cwd, "memory_meta")
                ),
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(chrono::DateTime::parse_from_rfc3339(&v).is_ok());
    }
}
