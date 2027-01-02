use crate::clients;
use crate::formats::{self, CodexState, Event, Step};
use chrono::{Datelike, Days, Local, Months, NaiveDate, TimeZone};
use memchr::{memchr, memmem};
use rusqlite::{Connection, OpenFlags, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, File, Metadata},
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const CHUNK_BYTES: u64 = 8 * 1024 * 1024;
const LINE_LIMIT: usize = 1024 * 1024;
const GEMINI_JSONL_VERSION: u8 = 1;
const PREFIX_BYTES: usize = 768;

#[derive(Clone, Default)]
pub struct Sources {
    pub codex: Vec<PathBuf>,
    pub agy: Vec<PathBuf>,
    pub claude: Vec<PathBuf>,
    pub gemini: Vec<PathBuf>,
    // Explicit, experimental v2 event database only. No automatic discovery.
    pub opencode: Option<PathBuf>,
}

fn configured_opencode(get: impl FnOnce(&str) -> Option<std::ffi::OsString>) -> Option<PathBuf> {
    get("TOKEN_MONITOR_OPENCODE_DB")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

impl Sources {
    pub fn local() -> Self {
        let profile = PathBuf::from(std::env::var_os("USERPROFILE").unwrap_or_default());
        let default = profile.join(".codex");
        let mut codex = vec![default.clone()];
        if let Some(extra) = std::env::var_os("CODEX_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute() && path != &default)
        {
            codex.push(extra);
        }
        let agy = ["antigravity", "antigravity-ide", "antigravity-cli"]
            .map(|name| profile.join(".gemini").join(name))
            .to_vec();
        let under_home = |variable: &str, fallback: PathBuf, child: &str| {
            let root = std::env::var_os(variable)
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .unwrap_or(fallback);
            vec![root.join(child)]
        };
        let claude = under_home("CLAUDE_CONFIG_DIR", profile.join(".claude"), "projects");
        let gemini_base = std::env::var_os("GEMINI_CLI_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .unwrap_or(profile);
        let gemini = vec![gemini_base.join(".gemini").join("tmp")];
        Self {
            codex,
            agy,
            claude,
            gemini,
            opencode: configured_opencode(|key| std::env::var_os(key)),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub enum Coverage {
    #[default]
    Unavailable,
    Partial,
    Available,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Usage {
    pub today: Option<i64>,
    pub month: Option<i64>,
    pub previous_month: Option<i64>,
    pub lifetime: Option<i64>,
    pub coverage: Coverage,
    pub events: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Snapshot {
    pub date: String,
    pub codex: Usage,
    pub antigravity: Usage,
    pub claude: Usage,
    pub gemini: Usage,
    pub opencode: Usage,
    pub opencode_retained_total: Option<i64>,
    pub opencode_models: BTreeMap<String, Usage>,
    pub opencode_retained_by_model: BTreeMap<String, i64>,
    pub models: BTreeMap<String, [Usage; 4]>,
    pub interrupted: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    Codex = 0,
    Antigravity = 1,
    Claude = 2,
    Gemini = 3,
    OpenCode = 4,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Cursor {
    offset: u64,
    size: u64,
    modified: u64,
    seal: u64,
    compressed: bool,
    gemini_jsonl_version: u8,
    codex: CodexState,
    legacy_rewrite_blocked: bool,
    observed: bool,
    partial: bool,
}

struct Input {
    path: PathBuf,
    key: String,
    id: String,
    metadata: Metadata,
}

#[derive(Clone, Copy, Default)]
struct Health {
    observed: bool,
    partial: bool,
}

pub struct Collector {
    db: Connection,
    sources: Sources,
    health: [Health; 5],
    opencode_fresh: bool,
}

impl Collector {
    pub fn open(dir: &Path, sources: Sources) -> Result<Self> {
        fs::create_dir_all(dir)?;
        let db = Connection::open(dir.join("usage.sqlite3"))?;
        db.busy_timeout(Duration::from_millis(750))?;
        db.execute_batch(
            "PRAGMA cache_size=-768;
             PRAGMA temp_store=MEMORY;
             CREATE TABLE IF NOT EXISTS events (
                source INTEGER NOT NULL, id TEXT NOT NULL, time INTEGER, tokens INTEGER NOT NULL,
                PRIMARY KEY(source,id)
             ) WITHOUT ROWID;
             CREATE INDEX IF NOT EXISTS event_day ON events(source,time) WHERE time IS NOT NULL;
             CREATE TABLE IF NOT EXISTS totals (
                source INTEGER PRIMARY KEY, tokens INTEGER NOT NULL, events INTEGER NOT NULL
             );
             CREATE TRIGGER IF NOT EXISTS accumulate AFTER INSERT ON events BEGIN
                INSERT INTO totals VALUES(new.source,new.tokens,1)
                ON CONFLICT(source) DO UPDATE SET
                    tokens = tokens + new.tokens, events = events + 1;
             END;
             CREATE TABLE IF NOT EXISTS cursors (key TEXT PRIMARY KEY, state TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS health (
                source INTEGER PRIMARY KEY, observed INTEGER NOT NULL, partial INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS opencode_events(
                id TEXT PRIMARY KEY, time INTEGER NOT NULL, tokens INTEGER NOT NULL, model TEXT NOT NULL
             ) WITHOUT ROWID;
             CREATE INDEX IF NOT EXISTS opencode_event_day ON opencode_events(time);",
        )?;
        let has_model: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('events') WHERE name='model')",
            [],
            |row| row.get(0),
        )?;
        if !has_model {
            db.execute(
                "ALTER TABLE events ADD COLUMN model TEXT NOT NULL DEFAULT ''",
                [],
            )?;
        }
        db.execute_batch(
            "CREATE TRIGGER IF NOT EXISTS accumulate_update
            AFTER UPDATE OF tokens ON events WHEN new.tokens <> old.tokens BEGIN
            UPDATE totals SET tokens = tokens + new.tokens - old.tokens WHERE source=new.source;
            END;",
        )?;
        let mut result = Self {
            db,
            sources,
            health: [Health::default(); 5],
            opencode_fresh: false,
        };
        for source in [
            Source::Codex,
            Source::Antigravity,
            Source::Claude,
            Source::Gemini,
            Source::OpenCode,
        ] {
            result.health[source as usize] = result
                .db
                .query_row(
                    "SELECT observed,partial FROM health WHERE source=?1",
                    [source as i32],
                    |row| {
                        Ok(Health {
                            observed: row.get(0)?,
                            partial: row.get(1)?,
                        })
                    },
                )
                .optional()?
                .unwrap_or_default();
        }
        Ok(result)
    }

    pub fn snapshot(&self, interrupted: bool) -> Result<Snapshot> {
        self.snapshot_for(Local::now().date_naive(), &Local, interrupted)
    }

    fn snapshot_for<T: TimeZone>(
        &self,
        date: NaiveDate,
        zone: &T,
        interrupted: bool,
    ) -> Result<Snapshot> {
        let next = date.checked_add_days(Days::new(1)).ok_or("日期超出范围")?;
        let midnight = |day: NaiveDate| -> Result<i64> {
            // Some time zones shift the clock at midnight.
            for minute in 0..180 {
                let midnight =
                    day.and_hms_opt(0, 0, 0).unwrap() + chrono::TimeDelta::minutes(minute);
                if let Some(time) = zone.from_local_datetime(&midnight).earliest() {
                    return Ok(time.timestamp());
                }
            }
            Err("无法确定本地日期边界".into())
        };
        let month = date.with_day(1).ok_or("无法确定本月起点")?;
        let prior_month = month
            .checked_sub_months(Months::new(1))
            .ok_or("日期超出范围")?;
        let next_month = month
            .checked_add_months(Months::new(1))
            .ok_or("日期超出范围")?;
        let (start, end) = (midnight(date)?, midnight(next)?);
        let (prior_month, month, next_month) = (
            midnight(prior_month)?,
            midnight(month)?,
            midnight(next_month)?,
        );
        let usage = |source: Source| -> Result<Usage> {
            let source_id = source as i32;
            let total: Option<(i64, i64)> = self
                .db
                .query_row(
                    "SELECT tokens,events FROM totals WHERE source=?1",
                    [source_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let health = self.health[source as usize];
            if !health.observed && total.is_none() {
                return Ok(Usage::default());
            }
            let mut range = self.db.prepare_cached(
                "SELECT COALESCE(sum(tokens),0) FROM events WHERE source=?1 AND time>=?2 AND time<?3",
            )?;
            let mut tokens_in = |from, to| -> Result<Option<i64>> {
                let count: i64 = range.query_row(params![source_id, from, to], |row| row.get(0))?;
                Ok((count > 0 || (health.observed && !health.partial)).then_some(count))
            };
            let (tokens, events) = total.unwrap_or_default();
            Ok(Usage {
                today: tokens_in(start, end)?,
                month: tokens_in(month, next_month)?,
                previous_month: tokens_in(prior_month, month)?,
                lifetime: Some(tokens),
                events,
                coverage: if health.observed && !health.partial {
                    Coverage::Available
                } else {
                    Coverage::Partial
                },
            })
        };
        let mut models = BTreeMap::<String, [Usage; 4]>::new();
        let mut opencode_models = BTreeMap::<String, Usage>::new();
        let mut opencode_retained_by_model = BTreeMap::<String, i64>::new();
        let mut statement = self.db.prepare_cached(
            "SELECT source, model,
                sum(CASE WHEN time >= ?1 AND time < ?2 THEN tokens ELSE 0 END),
                sum(CASE WHEN time >= ?3 AND time < ?4 THEN tokens ELSE 0 END),
                sum(CASE WHEN time >= ?5 AND time < ?3 THEN tokens ELSE 0 END),
                sum(tokens), count(*) FROM events GROUP BY source, model",
        )?;
        let mut rows = statement.query(params![start, end, month, next_month, prior_month])?;
        while let Some(row) = rows.next()? {
            let source: usize = row.get(0)?;
            let label: String = row.get(1)?;
            let health = self.health[source];
            let model_usage = Usage {
                today: Some(row.get(2)?),
                month: Some(row.get(3)?),
                previous_month: Some(row.get(4)?),
                lifetime: Some(row.get(5)?),
                events: row.get(6)?,
                coverage: if health.partial {
                    Coverage::Partial
                } else {
                    Coverage::Available
                },
            };
            models.entry(label).or_default()[source] = model_usage;
        }
        // Keep the experimental snapshot separate from the existing events/totals
        // tables: v1.3.0 readers index their four-source arrays without a guard.
        let mut opencode = Usage::default();
        let mut retained_total = None;
        if self.sources.opencode.is_some() {
            opencode.coverage = Coverage::Partial;
            if self.opencode_fresh {
                let mut query = self.db.prepare_cached(
                    "SELECT model,
                      sum(CASE WHEN time>=?1 AND time<?2 THEN tokens ELSE 0 END),
                      sum(CASE WHEN time>=?3 AND time<?4 THEN tokens ELSE 0 END),
                      sum(CASE WHEN time>=?5 AND time<?3 THEN tokens ELSE 0 END),
                      sum(tokens),count(*) FROM opencode_events GROUP BY model",
                )?;
                let mut rows = query.query(params![start, end, month, next_month, prior_month])?;
                while let Some(row) = rows.next()? {
                    let label: String = row.get(0)?;
                    let count = |i| -> Result<Option<i64>> {
                        let n: i64 = row.get(i)?;
                        Ok((n > 0).then_some(n))
                    };
                    let u = Usage {
                        today: count(1)?,
                        month: count(2)?,
                        previous_month: count(3)?,
                        events: row.get(5)?,
                        coverage: Coverage::Partial,
                        ..Default::default()
                    };
                    let total: i64 = row.get(4)?;
                    retained_total = Some(
                        retained_total
                            .unwrap_or(0i64)
                            .checked_add(total)
                            .ok_or("OpenCode retained total overflow")?,
                    );
                    let sum = |a: Option<i64>, b: Option<i64>| -> Result<Option<i64>> {
                        if a.is_none() && b.is_none() {
                            Ok(None)
                        } else {
                            Ok(Some(
                                a.unwrap_or(0)
                                    .checked_add(b.unwrap_or(0))
                                    .ok_or("OpenCode retained range overflow")?,
                            ))
                        }
                    };
                    opencode.today = sum(opencode.today, u.today)?;
                    opencode.month = sum(opencode.month, u.month)?;
                    opencode.previous_month = sum(opencode.previous_month, u.previous_month)?;
                    opencode.events = opencode
                        .events
                        .checked_add(u.events)
                        .ok_or("OpenCode retained count overflow")?;
                    opencode_retained_by_model.insert(label.clone(), total);
                    opencode_models.insert(label, u);
                }
            }
        }
        Ok(Snapshot {
            date: date.to_string(),
            codex: usage(Source::Codex)?,
            antigravity: usage(Source::Antigravity)?,
            claude: usage(Source::Claude)?,
            gemini: usage(Source::Gemini)?,
            opencode,
            opencode_retained_total: retained_total,
            opencode_models,
            opencode_retained_by_model,
            models,
            interrupted,
        })
    }

    pub fn refresh(&mut self, keep_running: impl Fn() -> bool) -> Result<Snapshot> {
        if !keep_running() {
            return self.snapshot(true);
        }
        let mut health = [Health::default(); 5];
        let codex = find_codex(&self.sources.codex, &mut health[0]);
        for input in &codex {
            if !keep_running() {
                return self.snapshot(true);
            }
            match self.scan_file(input, Source::Codex, &keep_running) {
                Ok(Some(status)) => merge(&mut health[0], status),
                Ok(None) => return self.snapshot(true),
                Err(_) => health[0].partial = true,
            }
        }
        let agy = find_agy(&self.sources.agy, &mut health[1]);
        for (id, inputs) in agy {
            if !keep_running() {
                return self.snapshot(true);
            }
            let mut transcript = None;
            if let Some(input) = inputs.transcript {
                match self.scan_file(&input, Source::Antigravity, &keep_running) {
                    Ok(Some(status)) => transcript = Some(status),
                    Ok(None) => return self.snapshot(true),
                    Err(_) => {
                        transcript = Some(Health {
                            partial: true,
                            observed: false,
                        })
                    }
                }
            }
            if let Some(status) = transcript {
                merge(&mut health[1], status);
                if status.observed && !status.partial {
                    continue;
                }
            }
            if let Some(path) = inputs.database {
                match self.scan_database(&path, &id, &keep_running) {
                    Ok(Some(status)) => merge(&mut health[1], status),
                    Ok(None) => return self.snapshot(true),
                    Err(_) => health[1].partial = true,
                }
            } else if inputs.legacy {
                health[1].partial = true;
            }
        }
        for (source, roots) in [
            (Source::Claude, self.sources.claude.clone()),
            (Source::Gemini, self.sources.gemini.clone()),
        ] {
            let status = &mut health[source as usize];
            for input in find_client(&roots, source, status) {
                let result = if input.path.extension().and_then(|v| v.to_str()) == Some("json") {
                    self.scan_gemini_snapshot(&input, &keep_running)
                } else {
                    self.scan_file(&input, source, &keep_running)
                };
                match result {
                    Ok(Some(value)) => merge(status, value),
                    Ok(None) => return self.snapshot(true),
                    Err(_) => status.partial = true,
                }
            }
        }
        self.opencode_fresh = false;
        if let Some(path) = self.sources.opencode.clone() {
            match self.scan_opencode(&path, &keep_running) {
                Ok(Some(status)) => {
                    merge(&mut health[4], status);
                    self.opencode_fresh = true;
                }
                Ok(None) => return self.snapshot(true),
                Err(_) => {
                    health[4].observed = true;
                    health[4].partial = true;
                }
            }
        }
        let tx = self.db.transaction()?;
        for (source, health) in health.iter().enumerate() {
            tx.execute(
                "INSERT OR REPLACE INTO health VALUES (?1,?2,?3)",
                params![source, health.observed, health.partial],
            )?;
        }
        tx.commit()?;
        self.health = health;
        self.snapshot(false)
    }

    fn cursor(&self, key: &str) -> Result<Cursor> {
        let state: Option<String> = self
            .db
            .query_row("SELECT state FROM cursors WHERE key=?1", [key], |row| {
                row.get(0)
            })
            .optional()?;
        match state {
            Some(state) => Ok(serde_json::from_str(&state)?),
            None => Ok(Cursor::default()),
        }
    }

    fn scan_file(
        &mut self,
        input: &Input,
        source: Source,
        keep_running: &impl Fn() -> bool,
    ) -> Result<Option<Health>> {
        if source == Source::Codex && compressed_rollout(&input.path) {
            return self.scan_compressed_codex(input, keep_running);
        }
        let mut cursor = self.cursor(&input.key)?;
        // Older versions skipped $set records while advancing the cursor.
        // Replay existing Gemini JSONL once; stable message IDs make the
        // event upsert idempotent. Do not delete historical events.
        if source == Source::Gemini && cursor.gemini_jsonl_version != GEMINI_JSONL_VERSION {
            cursor = Cursor::default();
            cursor.gemini_jsonl_version = GEMINI_JSONL_VERSION;
        }
        let legacy = source == Source::Codex && cursor.codex.prepare_cursor(cursor.offset > 0);
        let size = input.metadata.len();
        let modified = modified(&input.metadata);
        if !cursor.compressed && modified != 0 && cursor.size == size && cursor.modified == modified
        {
            return Ok(Some(file_health(&cursor, source)));
        }
        let mut file = File::open(&input.path)?;
        let size = file.metadata()?.len();
        // An old Codex cursor may have indexed events under a different owner.
        // Replaying a rewritten prefix could insert the same events under new
        // keys. There is no per-file provenance in the events table to undo
        // that safely. Keep the old events and require a separate fresh index.
        let prefix_changed = cursor.offset > size
            || (cursor.offset > 0 && cursor.seal != seal(&mut file, cursor.offset)?);
        // A materialized compressed rollout may have been rewritten. Do not
        // replay it under changed event keys; retain the previously indexed prefix.
        if source == Source::Codex && cursor.compressed && prefix_changed {
            cursor.partial = true;
            cursor.codex.partial = true;
            let tx = self.db.transaction()?;
            save(&tx, &input.key, &cursor)?;
            tx.commit()?;
            return Ok(Some(file_health(&cursor, source)));
        }
        if source == Source::Codex && (cursor.legacy_rewrite_blocked || (legacy && prefix_changed))
        {
            cursor.legacy_rewrite_blocked = true;
            cursor.partial = true;
            cursor.codex.partial = true;
            cursor.size = size;
            cursor.modified = modified;
            let tx = self.db.transaction()?;
            save(&tx, &input.key, &cursor)?;
            tx.commit()?;
            return Ok(Some(file_health(&cursor, source)));
        }
        if source == Source::Codex
            && legacy
            && !cursor.compressed
            && cursor.offset > 0
            && cursor.offset == size
            && cursor.size == size
            && cursor.modified != modified
        {
            // A touch with an intact seal is not a reason to replay old keys.
            // Coverage remains partial; the seal is not a full-prefix proof.
            cursor.partial = true;
            cursor.size = size;
            cursor.modified = modified;
            let tx = self.db.transaction()?;
            save(&tx, &input.key, &cursor)?;
            tx.commit()?;
            return Ok(Some(file_health(&cursor, source)));
        }
        // Retain stats across archival moves or rewrites. Verify the saved end
        // of the parsed prefix before resuming from it.
        if prefix_changed
            || (!legacy
                && !cursor.compressed
                && cursor.offset > 0
                && cursor.size == size
                && cursor.modified != modified)
        {
            cursor = Cursor::default();
            if source == Source::Gemini {
                cursor.gemini_jsonl_version = GEMINI_JSONL_VERSION;
            }
            if source == Source::Codex {
                cursor.codex.prepare_cursor(false);
                if legacy {
                    cursor.codex.mark_legacy_history();
                }
            }
        }
        if cursor.compressed && cursor.offset == size {
            // A completed compressed cursor now refers to identical logical
            // bytes in a plain file. Persist the representation even with no append.
            cursor.compressed = false;
            cursor.size = size;
            cursor.modified = modified;
            let tx = self.db.transaction()?;
            save(&tx, &input.key, &cursor)?;
            tx.commit()?;
            return Ok(Some(file_health(&cursor, source)));
        }
        cursor.compressed = false;
        let mut reader = BufReader::with_capacity(64 * 1024, file);
        reader.seek(SeekFrom::Start(cursor.offset))?;
        let mut line = Vec::with_capacity(4096);
        while cursor.offset < size {
            if !keep_running() {
                return Ok(None);
            }
            let start = cursor.offset;
            let tx = self.db.transaction()?;
            while cursor.offset - start < CHUNK_BYTES && cursor.offset < size {
                match read_line(&mut reader, &mut line, source, keep_running)? {
                    Line::Done(bytes, oversized) => {
                        cursor.offset += bytes;
                        if oversized {
                            cursor.partial = true;
                            if source == Source::Codex {
                                cursor.codex.mark_uncertain_prefix();
                            }
                        }
                    }
                    Line::End => break,
                    Line::Paused => break,
                }
                if !line.is_empty() {
                    match source {
                        Source::Codex => {
                            for event in cursor.codex.consume(&line, &input.id) {
                                insert(&tx, source, event)?;
                            }
                        }
                        Source::Claude => match clients::claude(&line) {
                            Ok(Some(event)) => {
                                cursor.observed = true;
                                insert(&tx, source, event)?;
                            }
                            Ok(None) => (),
                            Err(()) => cursor.partial = true,
                        },
                        Source::Gemini => match clients::gemini_line(&line) {
                            Ok(events) => {
                                for event in events {
                                    match event {
                                        Ok(event) => {
                                            cursor.observed = true;
                                            insert(&tx, source, event)?;
                                        }
                                        Err(()) => cursor.partial = true,
                                    }
                                }
                            }
                            Err(()) => cursor.partial = true,
                        },
                        Source::OpenCode => {
                            return Err("OpenCode does not use line scanning".into());
                        }
                        Source::Antigravity => match formats::transcript(&line) {
                            Ok(Some(step)) => {
                                cursor.observed = true;
                                insert_step(&tx, &input.id, step)?;
                            }
                            Ok(None) => (),
                            Err(()) => cursor.partial = true,
                        },
                    }
                }
            }
            let at_end = cursor.offset >= size || cursor.offset - start < CHUNK_BYTES;
            cursor.size = if at_end && keep_running() { size } else { 0 };
            cursor.modified = modified;
            if cursor.offset > 0 {
                cursor.seal = seal(reader.get_mut(), cursor.offset)?;
                // The seal read moved the backing handle. Invalidate BufReader's
                // buffered bytes with a seek from the start.
                reader.seek(SeekFrom::Start(cursor.offset))?;
            }
            save(&tx, &input.key, &cursor)?;
            tx.commit()?;
            if !keep_running() {
                return Ok(None);
            }
            if at_end {
                break;
            }
        }
        Ok(Some(file_health(&cursor, source)))
    }

    // A compressed rollout is a stream of logical JSONL bytes. Its physical
    // length is used only as a scan fingerprint, never as a logical cursor.
    fn scan_compressed_codex(
        &mut self,
        input: &Input,
        keep_running: &impl Fn() -> bool,
    ) -> Result<Option<Health>> {
        let mut cursor = self.cursor(&input.key)?;
        cursor.codex.prepare_cursor(cursor.offset > 0);
        let file = File::open(&input.path)?;
        let metadata = file.metadata()?;
        let size = metadata.len();
        let modified_at = modified(&metadata);
        if cursor.legacy_rewrite_blocked {
            return Ok(Some(file_health(&cursor, Source::Codex)));
        }
        if cursor.compressed
            && modified_at != 0
            && cursor.size == size
            && cursor.modified == modified_at
        {
            return Ok(Some(file_health(&cursor, Source::Codex)));
        }
        // Parse and validate the same decoded stream inside one transaction.
        // Frame checksums and declared lengths are checked at EOF; no newly
        // indexed events or cursor progress may commit before then.
        let checked_file = file.try_clone()?;
        let decoder = ZstdFrames::new(BufReader::with_capacity(64 * 1024, file))?;
        let mut reader = RollingReader::new(decoder);
        // Seek by decoding bounded chunks. Compare the same last-128-byte
        // logical prefix seal used by the plain reader.
        while reader.offset < cursor.offset {
            if !keep_running() {
                return Ok(None);
            }
            let remaining = cursor.offset - reader.offset;
            let available = reader.fill_buf()?.len();
            if available == 0 {
                break;
            }
            reader.consume(available.min(remaining.min(usize::MAX as u64) as usize));
        }
        if reader.offset != cursor.offset || (cursor.offset != 0 && reader.seal() != cursor.seal) {
            cursor.partial = true;
            cursor.codex.partial = true;
            let tx = self.db.transaction()?;
            save(&tx, &input.key, &cursor)?;
            tx.commit()?;
            return Ok(Some(file_health(&cursor, Source::Codex)));
        }
        let mut line = Vec::with_capacity(4096);
        let mut incomplete_tail = false;
        // A late checksum failure, detected same-handle mutation, or interruption
        // rolls back all newly parsed chunks and leaves the old cursor intact.
        let tx = self.db.transaction()?;
        loop {
            if !keep_running() {
                return Ok(None);
            }
            let start = cursor.offset;
            let mut at_end = false;
            let mut paused = false;
            while cursor.offset - start < CHUNK_BYTES {
                match read_line(&mut reader, &mut line, Source::Codex, keep_running)? {
                    Line::Done(bytes, oversized) => {
                        cursor.offset += bytes;
                        cursor.seal = reader.seal();
                        if oversized {
                            cursor.partial = true;
                            cursor.codex.mark_uncertain_prefix();
                        }
                    }
                    Line::End => {
                        at_end = true;
                        if reader.offset != cursor.offset {
                            // The decoder ended with an unterminated logical line.
                            // Do not commit those bytes as consumed.
                            incomplete_tail = true;
                        }
                        break;
                    }
                    Line::Paused => {
                        paused = true;
                        break;
                    }
                }
                if !line.is_empty() {
                    for event in cursor.codex.consume(&line, &input.id) {
                        insert(&tx, Source::Codex, event)?;
                    }
                }
            }
            cursor.compressed = true;
            cursor.size = if at_end && !paused && reader.offset == cursor.offset && keep_running() {
                size
            } else {
                0
            };
            cursor.modified = modified_at;
            if paused || !keep_running() {
                return Ok(None);
            }
            if at_end {
                break;
            }
        }
        // The clone still refers to the exact file opened for parsing,
        // even when its directory entry has been atomically replaced.
        let parsed = checked_file.metadata()?;
        if parsed.len() != size || modified(&parsed) != modified_at {
            return Err("compressed rollout changed during parsing".into());
        }
        save(&tx, &input.key, &cursor)?;
        tx.commit()?;
        let mut health = file_health(&cursor, Source::Codex);
        health.partial |= incomplete_tail;
        Ok(Some(health))
    }

    fn scan_gemini_snapshot(
        &mut self,
        input: &Input,
        keep_running: &impl Fn() -> bool,
    ) -> Result<Option<Health>> {
        if !keep_running() {
            return Ok(None);
        }
        let size = input.metadata.len();
        let modified = modified(&input.metadata);
        let previous = self.cursor(&input.key)?;
        if modified != 0 && previous.modified == modified && previous.size == size {
            return Ok(Some(file_health(&previous, Source::Gemini)));
        }
        if size > 32 * 1024 * 1024 {
            return Ok(Some(Health {
                partial: true,
                observed: false,
            }));
        }
        let events = clients::gemini_session(BufReader::new(File::open(&input.path)?))
            .map_err(|_| "Gemini CLI session JSON is invalid or being written")?;
        let tx = self.db.transaction()?;
        let mut cursor = Cursor {
            modified,
            size,
            ..Cursor::default()
        };
        for event in events {
            if !keep_running() {
                return Ok(None);
            }
            match event {
                Ok(event) => {
                    insert(&tx, Source::Gemini, event)?;
                    cursor.observed = true;
                }
                Err(()) => cursor.partial = true,
            }
        }
        save(&tx, &input.key, &cursor)?;
        tx.commit()?;
        Ok(Some(file_health(&cursor, Source::Gemini)))
    }

    fn scan_opencode(
        &mut self,
        path: &Path,
        keep_running: &impl Fn() -> bool,
    ) -> Result<Option<Health>> {
        // Use SQLite's ordinary read-only snapshot protocol. Immutable mode
        // would ignore committed WAL contents. No source writes are requested;
        // SQLite may maintain read locks in existing WAL shared-memory sidecars.
        let meta = fs::symlink_metadata(path)?;
        if !meta.is_file() || link(&meta) {
            return Err("Unsupported OpenCode database path".into());
        }
        let mut source = Connection::open_with_flags(
            sqlite_uri(path, "mode=ro"),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
        )?;
        source.busy_timeout(Duration::from_millis(75))?;
        source.execute_batch(
            "PRAGMA query_only=ON; PRAGMA cache_size=-384; PRAGMA temp_store=MEMORY;",
        )?;
        let read = source.transaction()?;
        let tx = self.db.transaction()?;
        // Retained projections can be updated downward, reverted, or deleted.
        // Replace only the independent retained table in the same transaction.
        tx.execute("DELETE FROM opencode_events", [])?;
        let mut retained = 0i64;
        let status = crate::opencode::scan(&read, keep_running, |event| {
            retained = retained
                .checked_add(event.tokens)
                .ok_or("OpenCode retained total overflow")?;
            tx.execute(
                "INSERT INTO opencode_events(id,time,tokens,model) VALUES (?1,?2,?3,?4)",
                params![
                    event.key,
                    event.time,
                    event.tokens,
                    event.model.unwrap_or_default()
                ],
            )?;
            Ok(())
        })?;
        let Some(status) = status else {
            return Ok(None);
        };
        if !keep_running() {
            return Ok(None);
        }
        read.commit()?;
        tx.commit()?;
        Ok(Some(Health {
            observed: status.observed,
            partial: status.partial,
        }))
    }

    fn scan_database(
        &mut self,
        path: &Path,
        id: &str,
        keep_running: &impl Fn() -> bool,
    ) -> Result<Option<Health>> {
        let key = format!("AD:{id}");
        let meta = fs::metadata(path)?;
        let wal = sidecar(path, "-wal");
        let journal = sidecar(path, "-journal");
        let active_journal = || {
            [&wal, &journal]
                .into_iter()
                .any(|path| fs::metadata(path).is_ok_and(|m| m.len() > 0))
        };
        if active_journal() {
            return Err("Antigravity 数据库正在使用日志".into());
        }
        let mut cursor = self.cursor(&key)?;
        let stamp = modified(&meta);
        if stamp != 0 && cursor.modified == stamp && cursor.size == meta.len() {
            return Ok(Some(Health {
                observed: cursor.observed,
                partial: cursor.partial,
            }));
        }

        // An ordinary read-only SQLite connection can create a WAL sidecar.
        // Hold a read lease that denies writers and use the immutable VFS mode.
        let mut options = fs::OpenOptions::new();
        options.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.share_mode(1);
        }
        let _lease = options.open(path)?;
        if active_journal() {
            return Err("Antigravity 数据库已开启写入".into());
        }
        let uri = sqlite_uri(path, "mode=ro&immutable=1");
        let source = Connection::open_with_flags(
            uri,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
        )?;
        source.busy_timeout(Duration::from_millis(75))?;
        source.execute_batch(
            "PRAGMA query_only=ON; PRAGMA cache_size=-384; PRAGMA temp_store=MEMORY;",
        )?;
        if meta.len() < cursor.size {
            cursor.offset = 0;
        }
        // Recheck the recent range because pending steps can transition to DONE
        // behind the highest committed index.
        let mut from = (cursor.offset as i64).saturating_sub(32);
        let mut statement = source.prepare(
            "SELECT idx,CASE WHEN length(metadata)<=131072 THEN metadata END FROM steps
             WHERE idx>?1 AND step_type=15 AND status=3 ORDER BY idx LIMIT 128",
        )?;
        loop {
            if !keep_running() {
                return Ok(None);
            }
            let mut rows = statement.query([from])?;
            let tx = self.db.transaction()?;
            let mut batch = 0;
            while let Some(row) = rows.next()? {
                from = row.get(0)?;
                batch += 1;
                cursor.offset = cursor.offset.max(from as u64);
                let parsed = row
                    .get_ref(1)?
                    .as_blob()
                    .ok()
                    .and_then(|blob| formats::database_step(from, blob));
                if let Some(step) = parsed {
                    cursor.observed = true;
                    insert_step(&tx, id, step)?;
                } else {
                    cursor.partial = true;
                }
            }
            if batch < 128 {
                cursor.modified = stamp;
                cursor.size = meta.len();
            }
            save(&tx, &key, &cursor)?;
            tx.commit()?;
            if batch < 128 {
                break;
            }
        }
        Ok(Some(Health {
            observed: cursor.observed,
            partial: cursor.partial,
        }))
    }
}

fn sqlite_uri(path: &Path, query: &str) -> String {
    let path = path.to_string_lossy().replace('\\', "/");
    let mut uri = String::from("file:");
    if !path.starts_with('/') {
        uri.push('/');
    }
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b':' | b'/' | b'-' | b'_' | b'.' | b'~') {
            uri.push(char::from(byte));
        } else {
            use std::fmt::Write as _;
            write!(uri, "%{byte:02X}").unwrap();
        }
    }
    uri.push('?');
    uri.push_str(query);
    uri
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut result = path.as_os_str().to_owned();
    result.push(suffix);
    PathBuf::from(result)
}

fn file_health(cursor: &Cursor, source: Source) -> Health {
    let (observed, issue) = match source {
        Source::Codex => (cursor.codex.observed(), cursor.codex.partial),
        _ => (cursor.observed, false),
    };
    Health {
        observed,
        partial: cursor.partial || issue,
    }
}

fn merge(target: &mut Health, status: Health) {
    target.observed |= status.observed;
    target.partial |= status.partial;
}

fn modified(metadata: &Metadata) -> u64 {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map_or(0, |delta| delta.as_nanos() as u64)
}

fn save(tx: &Transaction<'_>, key: &str, cursor: &Cursor) -> Result<()> {
    tx.execute(
        "INSERT OR REPLACE INTO cursors VALUES (?1,?2)",
        params![key, serde_json::to_string(cursor)?],
    )?;
    Ok(())
}

fn insert(tx: &Transaction<'_>, source: Source, event: Event) -> Result<()> {
    if event.tokens > 0 {
        tx.prepare_cached("INSERT INTO events(source,id,time,tokens,model) VALUES (?1,?2,?3,?4,?5)
            ON CONFLICT(source,id) DO UPDATE SET
                tokens = CASE WHEN excluded.source IN (2,3) THEN max(events.tokens,excluded.tokens) ELSE events.tokens END,
                model = CASE WHEN events.model = '' THEN excluded.model ELSE events.model END
            WHERE (events.model = '' AND excluded.model <> '')
                OR (excluded.source IN (2,3) AND excluded.tokens > events.tokens)")?
            .execute(params![source as i32, event.key, event.time, event.tokens, event.model.unwrap_or_default()])?;
    }
    Ok(())
}

fn insert_step(tx: &Transaction<'_>, id: &str, step: Step) -> Result<()> {
    insert(
        tx,
        Source::Antigravity,
        Event {
            key: format!("{id}:{}:{}", step.index, step.time),
            time: Some(step.time),
            tokens: step.tokens,
            model: step.model,
        },
    )
}

#[cfg(any(windows, test))]
pub(crate) fn needs_scan(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            (name.starts_with("rollout-")
                && (name.ends_with(".jsonl") || name.ends_with(".jsonl.zst")))
                || name == "transcript_full.jsonl"
                || name == "transcript.jsonl"
                || name.ends_with(".db")
                || name.ends_with(".db-wal")
                || name.ends_with(".pb")
                || name.ends_with(".jsonl")
                || (name.starts_with("session-") && name.ends_with(".json"))
        })
}

fn compressed_rollout(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.ends_with(".jsonl.zst"))
}

// The decoder is pure Rust (no new C compiler prerequisite on Windows).
// Support consecutive ordinary frames; each frame must finish and, when a
// checksum/content size is present, match it before the next frame begins.
type ZstdFrame<R> = ruzstd::decoding::StreamingDecoder<
    io::Chain<io::Cursor<[u8; 5]>, R>,
    ruzstd::decoding::FrameDecoder,
>;

struct ZstdFrames<R: BufRead> {
    frame: Option<ZstdFrame<R>>,
    expected_size: Option<u64>,
    frame_bytes: u64,
}
impl<R: BufRead> ZstdFrames<R> {
    fn start_frame(mut reader: R) -> io::Result<(ZstdFrame<R>, Option<u64>)> {
        // ruzstd returns 0 both for an absent content size and a declared
        // zero. The fifth byte is the ordinary frame descriptor: the size
        // field is present if either size flag (bits 7-6) or the single
        // segment flag (bit 5) is set. Replay the prefix to the decoder so
        // it still validates and parses the entire header.
        let mut prefix = [0; 5];
        reader.read_exact(&mut prefix)?;
        let has_size = prefix[4] & 0xe0 != 0;
        let frame = ruzstd::decoding::StreamingDecoder::new_with_max_window_size(
            io::Cursor::new(prefix).chain(reader),
            128 * 1024 * 1024,
        )
        .map_err(io::Error::other)?;
        let expected_size = has_size.then(|| frame.decoder.content_size());
        Ok((frame, expected_size))
    }

    fn new(reader: R) -> io::Result<Self> {
        let (frame, expected_size) = Self::start_frame(reader)?;
        Ok(Self {
            frame: Some(frame),
            expected_size,
            frame_bytes: 0,
        })
    }
}
impl<R: BufRead> Read for ZstdFrames<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            let Some(frame) = &mut self.frame else {
                return Ok(0);
            };
            let n = frame.read(buf)?;
            if n > 0 {
                self.frame_bytes += n as u64;
                return Ok(n);
            }
            if !frame.decoder.is_finished()
                || self
                    .expected_size
                    .is_some_and(|size| size != self.frame_bytes)
                || frame
                    .decoder
                    .get_checksum_from_data()
                    .is_some_and(|checksum| {
                        frame.decoder.get_calculated_checksum() != Some(checksum)
                    })
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "incomplete compressed rollout frame",
                ));
            }
            let (_, mut reader) = self.frame.take().unwrap().into_inner().into_inner();
            if reader.fill_buf()?.is_empty() {
                return Ok(0);
            }
            let (next, expected_size) = Self::start_frame(reader)?;
            self.frame = Some(next);
            self.expected_size = expected_size;
            self.frame_bytes = 0;
        }
    }
}

// Track only the last 128 bytes actually consumed from BufRead, not bytes
// prefetched by the decoder. An incomplete line never updates the saved seal.
struct RollingReader<R: Read> {
    reader: BufReader<R>,
    tail: [u8; 128],
    tail_len: usize,
    offset: u64,
}
impl<R: Read> RollingReader<R> {
    fn new(inner: R) -> Self {
        Self {
            reader: BufReader::with_capacity(64 * 1024, inner),
            tail: [0; 128],
            tail_len: 0,
            offset: 0,
        }
    }
    fn seal(&self) -> u64 {
        seal_bytes(&self.tail[..self.tail_len])
    }
}
impl<R: Read> Read for RollingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let available = self.fill_buf()?;
        let len = available.len().min(buf.len());
        buf[..len].copy_from_slice(&available[..len]);
        self.consume(len);
        Ok(len)
    }
}
impl<R: Read> BufRead for RollingReader<R> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        self.reader.fill_buf()
    }
    fn consume(&mut self, amount: usize) {
        let bytes = &self.reader.buffer()[..amount];
        let keep = self.tail.len().min(bytes.len());
        let old_keep = self.tail_len.min(self.tail.len() - keep);
        self.tail
            .copy_within(self.tail_len - old_keep..self.tail_len, 0);
        self.tail[old_keep..old_keep + keep].copy_from_slice(&bytes[bytes.len() - keep..]);
        self.tail_len = old_keep + keep;
        self.offset += amount as u64;
        self.reader.consume(amount);
    }
}
fn seal_bytes(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325u64, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
    })
}

fn seal(file: &mut File, offset: u64) -> io::Result<u64> {
    let begin = offset.saturating_sub(128);
    let mut buffer = [0; 128];
    file.seek(SeekFrom::Start(begin))?;
    let sample = &mut buffer[..(offset - begin) as usize];
    file.read_exact(sample)?;
    Ok(seal_bytes(sample))
}

enum Line {
    Done(u64, bool),
    End,
    Paused,
}

fn read_line(
    reader: &mut impl BufRead,
    line: &mut Vec<u8>,
    source: Source,
    keep_running: &impl Fn() -> bool,
) -> io::Result<Line> {
    line.clear();
    let mut size = 0;
    let mut relevant = None;
    let mut oversized = false;
    loop {
        let buffer = reader.fill_buf()?;
        if buffer.is_empty() {
            line.clear();
            return Ok(Line::End);
        }
        let newline = memchr(b'\n', buffer);
        let part = &buffer[..newline.map_or(buffer.len(), |index| index + 1)];
        if relevant.is_none() {
            let prefix = part.len().min(PREFIX_BYTES - line.len());
            line.extend_from_slice(&part[..prefix]);
            if line.len() == PREFIX_BYTES || newline.is_some() {
                let pattern: &[&[u8]] = match source {
                    Source::Codex => &[
                        b"\"token_count\"",
                        b"\"token_usage_record\"",
                        b"\"compacted\"",
                        b"\"session_meta\"",
                        b"\"turn_context\"",
                    ],
                    Source::Antigravity => &[b"\"PLANNER_RESPONSE\""],
                    Source::Claude => &[b"\"assistant\""],
                    Source::Gemini => &[b"\"gemini\"", b"\"$set\"", b"\"messages\""],
                    Source::OpenCode => &[],
                };
                let found = pattern
                    .iter()
                    .any(|needle| memmem::find(line, needle).is_some());
                relevant = Some(found);
                if found {
                    line.extend_from_slice(&part[prefix..]);
                } else {
                    line.clear();
                }
            }
        } else if relevant == Some(true) {
            if line.len() + part.len() <= LINE_LIMIT {
                line.extend_from_slice(part);
            } else {
                line.clear();
                relevant = Some(false);
                oversized = true;
            }
        }
        let consumed = part.len();
        reader.consume(consumed);
        size += consumed as u64;
        if newline.is_some() {
            return Ok(Line::Done(size, oversized));
        }
        if !keep_running() {
            line.clear();
            return Ok(Line::Paused);
        }
    }
}

fn directory(path: &Path, health: &mut Health) -> Option<fs::ReadDir> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() && !link(&meta) => match fs::read_dir(path) {
            Ok(dir) => Some(dir),
            Err(_) => {
                health.partial = true;
                None
            }
        },
        Ok(_) => None,
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(_) => {
            health.partial = true;
            None
        }
    }
}

fn link(meta: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    meta.is_symlink()
}

fn file(path: &Path, health: &mut Health) -> Option<Metadata> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() && !link(&meta) => Some(meta),
        Ok(_) => None,
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(_) => {
            health.partial = true;
            None
        }
    }
}

fn find_client(roots: &[PathBuf], source: Source, health: &mut Health) -> Vec<Input> {
    fn visit(dir: &Path, source: Source, depth: u8, health: &mut Health, result: &mut Vec<Input>) {
        if depth > 5 || fs::symlink_metadata(dir).is_ok_and(|m| link(&m)) {
            return;
        }
        let Some(entries) = directory(dir, health) else {
            return;
        };
        for entry in entries {
            let Ok(entry) = entry else {
                health.partial = true;
                continue;
            };
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                health.partial = true;
                continue;
            };
            if kind.is_dir() {
                if source == Source::Claude
                    || depth == 0
                    || path
                        .file_name()
                        .is_some_and(|name| name == "chats" || name == "subagents")
                    || path.components().any(|part| part.as_os_str() == "chats")
                {
                    visit(&path, source, depth + 1, health, result);
                }
                continue;
            }
            let ext = path.extension().and_then(|v| v.to_str());
            let wanted = if source == Source::Claude {
                depth > 0 && ext == Some("jsonl")
            } else {
                ext.is_some_and(|v| v == "jsonl" || v == "json")
                    && path.components().any(|part| part.as_os_str() == "chats")
                    && path
                        .file_name()
                        .and_then(|v| v.to_str())
                        .is_some_and(|name| name.starts_with("session-"))
            };
            if wanted && let Some(metadata) = file(&path, health) {
                let key = format!("client:{}:{}", source as i32, path.display());
                result.push(Input {
                    path,
                    key,
                    id: String::new(),
                    metadata,
                });
            }
        }
    }
    let mut result = Vec::new();
    for root in roots {
        visit(root, source, 0, health, &mut result);
    }
    result
}

fn find_codex(homes: &[PathBuf], health: &mut Health) -> Vec<Input> {
    let mut inputs = BTreeMap::<String, (Input, bool)>::new();
    for home in homes {
        if !fs::symlink_metadata(home).is_ok_and(|meta| meta.is_dir() && !link(&meta)) {
            continue;
        }
        for (directory_name, active) in [("sessions", true), ("archived_sessions", false)] {
            let mut pending = vec![home.join(directory_name)];
            while let Some(folder) = pending.pop() {
                let Some(entries) = directory(&folder, health) else {
                    continue;
                };
                for entry in entries {
                    let Ok(entry) = entry else {
                        health.partial = true;
                        continue;
                    };
                    let path = entry.path();
                    let Ok(meta) = fs::symlink_metadata(&path) else {
                        health.partial = true;
                        continue;
                    };
                    if link(&meta) {
                        continue;
                    }
                    if meta.is_dir() {
                        pending.push(path);
                        continue;
                    }
                    let name = entry.file_name().to_string_lossy().into_owned();
                    let compressed = name.ends_with(".jsonl.zst");
                    if !meta.is_file()
                        || !name.starts_with("rollout-")
                        || !(name.ends_with(".jsonl") || compressed)
                    {
                        continue;
                    }
                    let logical_name = name.strip_suffix(".zst").unwrap_or(&name);
                    let key = format!("C:{logical_name}");
                    if let Some((old, _)) = inputs.get(&key) {
                        if (compressed_rollout(&old.path) || compressed)
                            && old.path.parent() != path.parent()
                        {
                            // Sibling copies are an official Codex representation
                            // of the same rollout. Across directories, we cannot
                            // establish which logical prefix is longer using
                            // compressed physical size alone.
                            health.partial = true;
                        }
                    }
                    let replace = inputs.get(&key).is_none_or(|(old, old_active)| {
                        let old_compressed = compressed_rollout(&old.path);
                        if old_compressed != compressed {
                            // Any already supported plain copy beats its compressed alias.
                            !compressed
                        } else if compressed {
                            // Compressed sizes cannot establish logical prefix length.
                            (active, modified(&meta)) > (*old_active, modified(&old.metadata))
                        } else {
                            (meta.len(), active, modified(&meta))
                                > (old.metadata.len(), *old_active, modified(&old.metadata))
                        }
                    });
                    if replace {
                        let id = logical_name.strip_suffix(".jsonl").unwrap();
                        let id = id
                            .get(id.len().saturating_sub(36)..)
                            .unwrap_or(id)
                            .to_string();
                        inputs.insert(
                            key.clone(),
                            (
                                Input {
                                    path,
                                    key,
                                    id,
                                    metadata: meta,
                                },
                                active,
                            ),
                        );
                    }
                }
            }
        }
    }
    inputs.into_values().rev().map(|(input, _)| input).collect()
}

#[derive(Default)]
struct AgInputs {
    transcript: Option<Input>,
    database: Option<PathBuf>,
    legacy: bool,
}

fn session_id(name: &str) -> bool {
    name.len() == 36
        && name.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

fn find_agy(homes: &[PathBuf], health: &mut Health) -> HashMap<String, AgInputs> {
    let mut inputs = HashMap::<String, AgInputs>::new();
    for home in homes {
        if !fs::symlink_metadata(home).is_ok_and(|meta| meta.is_dir() && !link(&meta)) {
            continue;
        }
        if let Some(brain) = directory(&home.join("brain"), health) {
            for entry in brain {
                let Ok(entry) = entry else {
                    health.partial = true;
                    continue;
                };
                let id = entry.file_name().to_string_lossy().into_owned();
                if !session_id(&id) {
                    continue;
                }
                let generated = entry.path().join(".system_generated");
                let logs = generated.join("logs");
                if [&entry.path(), &generated, &logs]
                    .iter()
                    .any(|path| fs::symlink_metadata(path).is_ok_and(|meta| link(&meta)))
                {
                    continue;
                }
                let path = logs.join("transcript_full.jsonl");
                if let Some(metadata) = file(&path, health) {
                    let id = id.to_ascii_lowercase();
                    let candidate = inputs.entry(id.clone()).or_default();
                    if candidate
                        .transcript
                        .as_ref()
                        .is_none_or(|old| metadata.len() > old.metadata.len())
                    {
                        let key = format!("AT:{id}");
                        candidate.transcript = Some(Input {
                            path,
                            key,
                            id,
                            metadata,
                        });
                    }
                } else if file(&logs.join("transcript.jsonl"), health).is_some() {
                    inputs.entry(id.to_ascii_lowercase()).or_default().legacy = true;
                }
            }
        }
        if let Some(conversations) = directory(&home.join("conversations"), health) {
            for entry in conversations {
                let Ok(entry) = entry else {
                    health.partial = true;
                    continue;
                };
                let path = entry.path();
                let Some(id) = path
                    .file_stem()
                    .and_then(|name| name.to_str())
                    .filter(|id| session_id(id))
                else {
                    continue;
                };
                match path.extension().and_then(|ext| ext.to_str()) {
                    Some("db") if file(&path, health).is_some() => {
                        let input = inputs.entry(id.to_ascii_lowercase()).or_default();
                        if input.database.is_none() {
                            input.database = Some(path);
                        }
                    }
                    Some("pb") => inputs.entry(id.to_ascii_lowercase()).or_default().legacy = true,
                    _ => (),
                }
            }
        }
    }
    inputs
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::FixedOffset;
    use std::io::Write;

    #[test]
    fn opencode_requires_its_own_explicit_absolute_path() {
        let path = std::env::temp_dir().join("fixture-opencode.db");
        let lookup = |key: &str| match key {
            "OPENCODE_DB" => Some(std::ffi::OsString::from("ignored")),
            "TOKEN_MONITOR_OPENCODE_DB" => Some(path.clone().into_os_string()),
            _ => None,
        };
        assert_eq!(configured_opencode(lookup), Some(path));
        assert_eq!(
            configured_opencode(
                |key| (key == "OPENCODE_DB").then(|| std::ffi::OsString::from("legacy"))
            ),
            None
        );
        assert_eq!(
            configured_opencode(|_| Some(std::ffi::OsString::from("relative.db"))),
            None
        );
    }

    #[test]
    fn watcher_recognizes_compressed_codex_without_widening_other_filters() {
        for path in [
            "sessions/rollout-example.jsonl",
            "sessions/rollout-example.jsonl.zst",
            "archived_sessions/rollout-example.jsonl.zst",
            "project/transcript_full.jsonl",
            "project/transcript.jsonl",
            "project/claude-session.jsonl",
            "conversations/example.db",
            "conversations/example.db-wal",
            "conversations/example.pb",
            "chats/session-example.json",
        ] {
            assert!(needs_scan(Path::new(path)), "missed {path}");
        }
        for path in [
            "project/other.jsonl.zst",
            "project/rollout-example.zst",
            "sessions/rollout-example.jsonl.zst.tmp",
            "sessions/rollout-example.jsonl.zst.part",
            "sessions/rollout-example.jsonl.zst.bak",
            "chats/settings.json",
            "README.md",
        ] {
            assert!(!needs_scan(Path::new(path)), "unexpected trigger {path}");
        }
    }

    #[test]
    fn deduplicates_claude_stream_snapshots_and_separates_gemini_models() -> Result<()> {
        let temp =
            std::env::temp_dir().join(format!("token-monitor-adapters-{}", std::process::id()));
        let claude = temp.join("claude");
        let gemini = temp.join("gemini");
        fs::create_dir_all(claude.join("project"))?;
        fs::create_dir_all(gemini.join("project/chats"))?;
        fs::write(
            claude.join("project/session.jsonl"),
            concat!(
                r#"{"type":"assistant","timestamp":"2026-12-01T00:00:00Z","message":{"id":"msg_1","model":"claude-fixture","usage":{"input_tokens":10,"output_tokens":5}}}"#,
                "\n",
                r#"{"type":"assistant","timestamp":"2026-12-01T00:00:02Z","message":{"id":"msg_1","model":"claude-fixture","usage":{"input_tokens":10,"output_tokens":9}}}"#,
                "\n",
            ),
        )?;
        fs::write(
            gemini.join("project/chats/session-fixture.json"),
            r#"{"messages":[
            {"id":"a","type":"gemini","timestamp":"2026-12-01T00:00:00Z","model":"gemini-one","tokens":{"total":24}},
            {"id":"b","type":"gemini","timestamp":"2026-12-01T00:00:01Z","model":"gemini-two","tokens":{"total":32}},
            {"id":"c","type":"gemini","timestamp":"2026-12-01T00:00:02Z","tokens":{"total":15}}
        ]}"#,
        )?;
        let mut collector = Collector::open(
            &temp.join("index"),
            Sources {
                claude: vec![claude],
                gemini: vec![gemini],
                ..Sources::default()
            },
        )?;
        let initial = collector.refresh(|| true)?;
        let repeat = collector.refresh(|| true)?;
        assert_eq!(initial, repeat);
        assert_eq!(repeat.claude.lifetime, Some(19));
        assert_eq!(repeat.claude.events, 1);
        assert_eq!(repeat.gemini.lifetime, Some(71));
        assert_eq!(repeat.models["gemini-one"][3].lifetime, Some(24));
        assert_eq!(repeat.models["gemini-two"][3].lifetime, Some(32));
        assert_eq!(repeat.models[""][3].lifetime, Some(15));
        drop(collector);
        fs::remove_dir_all(temp)?;
        Ok(())
    }

    fn gemini_message(id: &str, total: i64) -> serde_json::Value {
        serde_json::json!({"id":id,"type":"gemini","timestamp":"2026-12-01T00:00:00Z",
            "model":"gemini-fixture","tokens":{"total":total}})
    }

    #[test]
    fn gemini_jsonl_replays_legacy_cursor_and_deduplicates_checkpoints() -> Result<()> {
        let temp = Sandbox::create();
        let root = temp.0.join("gemini");
        fs::create_dir_all(root.join("project/chats"))?;
        let path = root.join("project/chats/session-fixture.jsonl");
        let a = gemini_message("a", 100);
        let b = gemini_message("b", 150);
        fs::write(&path, format!("{a}\n"))?;
        let sources = Sources {
            gemini: vec![root],
            ..Sources::default()
        };
        let mut collector = Collector::open(&temp.0.join("index"), sources)?;
        assert_eq!(collector.refresh(|| true)?.gemini.lifetime, Some(100));
        append(
            &path,
            &format!("{}\n", serde_json::json!({"$set":{"messages":[a,b]}})),
        );
        // Simulate an old index that consumed the checkpoint without parsing it.
        let (key, state): (String, String) =
            collector
                .db
                .query_row("SELECT key,state FROM cursors", [], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })?;
        let mut state: serde_json::Value = serde_json::from_str(&state)?;
        let meta = fs::metadata(&path)?;
        state
            .as_object_mut()
            .unwrap()
            .remove("gemini_jsonl_version");
        state["offset"] = meta.len().into();
        state["size"] = meta.len().into();
        state["modified"] = modified(&meta).into();
        collector.db.execute(
            "UPDATE cursors SET state=?1 WHERE key=?2",
            params![state.to_string(), key],
        )?;
        let upgraded = collector.refresh(|| true)?;
        assert_eq!(upgraded.gemini.lifetime, Some(250));
        assert_eq!(upgraded.gemini.events, 2);
        assert_eq!(collector.refresh(|| true)?.gemini, upgraded.gemini);
        // Checkpoint repeats, rewinds and changes to an existing ID must not
        // erase historical usage or count it a second time.
        append(
            &path,
            &format!(
                "{}\n",
                serde_json::json!({"$set":{"messages":[gemini_message("b",180)]}})
            ),
        );
        append(
            &path,
            &format!("{}\n", serde_json::json!({"$set":{"messages":[]}})),
        );
        let updated = collector.refresh(|| true)?;
        assert_eq!(updated.gemini.lifetime, Some(280));
        assert_eq!(updated.gemini.events, 2);
        Ok(())
    }

    #[test]
    fn gemini_jsonl_header_and_oversized_checkpoint_are_accounted_for() -> Result<()> {
        let temp = Sandbox::create();
        let root = temp.0.join("gemini");
        fs::create_dir_all(root.join("project/chats"))?;
        let path = root.join("project/chats/session-fixture.jsonl");
        // First gemini marker occurs past the prefix window.
        let header = serde_json::json!({"padding":"x".repeat(PREFIX_BYTES + 20),
            "messages":[gemini_message("header", 42)]});
        let checkpoint = serde_json::json!({"$set":{"messages":[gemini_message("other", 58)]},
            "padding":"x".repeat(LINE_LIMIT + 1)});
        fs::write(&path, format!("{header}\n{checkpoint}\n"))?;
        let mut collector = Collector::open(
            &temp.0.join("index"),
            Sources {
                gemini: vec![root],
                ..Sources::default()
            },
        )?;
        let snapshot = collector.refresh(|| true)?;
        assert_eq!(snapshot.gemini.lifetime, Some(42));
        assert_eq!(snapshot.gemini.coverage, Coverage::Partial);
        Ok(())
    }

    #[test]
    fn gemini_jsonl_incomplete_tail_is_retried_after_append() -> Result<()> {
        let temp = Sandbox::create();
        let root = temp.0.join("gemini");
        fs::create_dir_all(root.join("project/chats"))?;
        let path = root.join("project/chats/session-fixture.jsonl");
        let checkpoint =
            serde_json::json!({"$set":{"messages":[gemini_message("a",75)]}}).to_string();
        let split = checkpoint.len() / 2;
        fs::write(&path, &checkpoint[..split])?;
        let mut collector = Collector::open(
            &temp.0.join("index"),
            Sources {
                gemini: vec![root],
                ..Sources::default()
            },
        )?;
        assert_eq!(collector.refresh(|| true)?.gemini.events, 0);
        append(&path, &format!("{}\n", &checkpoint[split..]));
        let complete = collector.refresh(|| true)?;
        assert_eq!(complete.gemini.lifetime, Some(75));
        assert_eq!(complete.gemini.events, 1);
        assert_eq!(collector.refresh(|| true)?.gemini, complete.gemini);
        Ok(())
    }

    struct Sandbox(PathBuf);
    impl Sandbox {
        fn create() -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            loop {
                let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let path = std::env::temp_dir().join(format!(
                    "token-monitor-test-{}-{n}",
                    std::process::id()
                ));
                match fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(err) => panic!("cannot create test directory: {err}"),
                }
            }
        }
    }
    impl Drop for Sandbox {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn count(stamp: &str, total: i64, last: i64) -> String {
        let usage = serde_json::json!({
            "timestamp": stamp, "type": "event_msg", "payload": {
                "type": "token_count", "info": {
                    "total_token_usage": {"input_tokens":total-1,"output_tokens":1,"total_tokens":total},
                    "last_token_usage": {"total_tokens": last}
                }
            }
        });
        usage.to_string() + "\n"
    }

    fn append(path: &Path, content: &str) {
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap()
            .write_all(content.as_bytes())
            .unwrap();
    }

    const COMPRESSED_NAME: &str =
        "rollout-2026-10-01T00-00-00-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee.jsonl";

    const OC_TIME: i64 = 1_767_225_600_000; // 2026-01-01 UTC
    fn opencode_db(path: &Path) -> Result<Connection> {
        let db = Connection::open(path)?;
        db.execute_batch(
            "CREATE TABLE session_v2(id TEXT PRIMARY KEY, fork_session_id TEXT,fork_boundary TEXT,tokens_input INTEGER,tokens_output INTEGER,tokens_reasoning INTEGER,tokens_cache_read INTEGER,tokens_cache_write INTEGER,version TEXT NOT NULL DEFAULT '2.7.0');
             CREATE TABLE session_message(id TEXT PRIMARY KEY,session_id TEXT,type TEXT,seq INTEGER,time_created INTEGER,data TEXT);
             CREATE UNIQUE INDEX session_message_session_seq_idx ON session_message(session_id,seq);")?;
        Ok(db)
    }
    fn oc_session(
        db: &Connection,
        id: &str,
        parent: Option<&str>,
        boundary: Option<&str>,
        tokens: i64,
    ) -> Result<()> {
        db.execute(
            "INSERT INTO session_v2(id,fork_session_id,fork_boundary,tokens_input,tokens_output,tokens_reasoning,tokens_cache_read,tokens_cache_write) VALUES(?1,?2,?3,?4,0,0,0,0)",
            params![id, parent, boundary, tokens],
        )?;
        Ok(())
    }
    fn oc_message(
        db: &Connection,
        key: &str,
        session: &str,
        kind: &str,
        seq: i64,
        tokens: serde_json::Value,
        provider: Option<&str>,
        settled: bool,
    ) -> Result<()> {
        let mut data = serde_json::json!({"tokens":{"input":tokens,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":0.1,"model":{"id":"fixture","providerID":provider}});
        if kind == "assistant" {
            if settled {
                data["time"] = serde_json::json!({"created":OC_TIME,"completed":OC_TIME+1});
            }
        } else {
            data["status"] = serde_json::json!(if settled { "completed" } else { "running" });
        }
        db.execute(
            "INSERT INTO session_message VALUES(?1,?2,?3,?4,?5,?6)",
            params![key, session, kind, seq, OC_TIME, data.to_string()],
        )?;
        Ok(())
    }
    #[test]
    fn opencode_retained_snapshot_forks_compaction_and_no_event_table() -> Result<()> {
        let root = Sandbox::create();
        let path = root.0.join("opencode.db");
        let db = opencode_db(&path)?;
        oc_session(&db, "ses_parent", None, None, 195)?;
        oc_message(
            &db,
            "msg_p1",
            "ses_parent",
            "assistant",
            0,
            100.into(),
            Some("openai"),
            true,
        )?;
        oc_message(
            &db,
            "msg_p2",
            "ses_parent",
            "assistant",
            1,
            70.into(),
            Some("openai"),
            true,
        )?;
        oc_message(
            &db,
            "msg_p3",
            "ses_parent",
            "compaction",
            2,
            25.into(),
            Some("openai"),
            true,
        )?;
        oc_session(
            &db,
            "ses_child",
            Some("ses_parent"),
            Some(r#"{"type":"through","messageID":"msg_p1"}"#),
            14,
        )?;
        oc_message(
            &db,
            "msg_copy",
            "ses_child",
            "assistant",
            0,
            100.into(),
            Some("openai"),
            true,
        )?;
        // Same timestamp as copied parent: must use the sequence cut, not milliseconds.
        oc_message(
            &db,
            "msg_c1",
            "ses_child",
            "assistant",
            1,
            14.into(),
            Some("openai"),
            true,
        )?;
        oc_session(
            &db,
            "ses_before",
            Some("ses_parent"),
            Some(r#"{"type":"before","messageID":"msg_p2"}"#),
            11,
        )?;
        oc_message(
            &db,
            "msg_copy2",
            "ses_before",
            "assistant",
            0,
            100.into(),
            Some("openai"),
            true,
        )?;
        oc_message(
            &db,
            "msg_b1",
            "ses_before",
            "assistant",
            1,
            11.into(),
            Some("openai"),
            true,
        )?;
        oc_session(
            &db,
            "ses_unresolved",
            Some("ses_missing"),
            Some(r#"{"type":"through","messageID":"msg_unknown"}"#),
            77,
        )?;
        oc_message(
            &db,
            "msg_uncertain",
            "ses_unresolved",
            "assistant",
            5,
            77.into(),
            Some("openai"),
            true,
        )?;
        oc_session(&db, "ses_bridge", None, None, 20)?;
        oc_message(
            &db,
            "msg_bridge",
            "ses_bridge",
            "assistant",
            0,
            20.into(),
            Some("claude-agent"),
            true,
        )?;
        oc_session(&db, "ses_pending", None, None, 0)?;
        oc_message(
            &db,
            "msg_pending",
            "ses_pending",
            "assistant",
            0,
            900.into(),
            Some("openai"),
            false,
        )?;
        oc_session(&db, "ses_bad", None, None, 20)?;
        oc_message(
            &db,
            "msg_bad",
            "ses_bad",
            "assistant",
            0,
            serde_json::json!(true),
            Some("openai"),
            true,
        )?;
        oc_session(&db, "ses_over", None, None, 2)?;
        oc_message(
            &db,
            "msg_over",
            "ses_over",
            "assistant",
            0,
            3.into(),
            Some("openai"),
            true,
        )?;
        oc_session(&db, "ses_unknown", None, None, 99)?;
        oc_message(
            &db,
            "msg_unknown_provider",
            "ses_unknown",
            "assistant",
            0,
            99.into(),
            None,
            true,
        )?;
        drop(db);
        let before = fs::read(&path)?;
        let mut collector = Collector::open(
            &root.0.join("index"),
            Sources {
                opencode: Some(path.clone()),
                ..Default::default()
            },
        )?;
        let initial = collector.refresh(|| true)?;
        assert_eq!(initial.opencode_retained_total, Some(220));
        assert_eq!(initial.opencode.lifetime, None);
        assert_eq!(initial.opencode.events, 5);
        assert_eq!(initial.opencode.coverage, Coverage::Partial);
        assert_eq!(initial.opencode_retained_by_model["openai/fixture"], 220);
        assert_eq!(initial.opencode_models["openai/fixture"].lifetime, None);
        assert!(initial.models.is_empty());
        assert_eq!(
            collector
                .db
                .query_row("SELECT COUNT(*) FROM events WHERE source>=4", [], |r| r
                    .get::<_, i64>(0))?,
            0
        );
        assert_eq!(
            collector
                .db
                .query_row("SELECT COUNT(*) FROM totals WHERE source>=4", [], |r| r
                    .get::<_, i64>(0))?,
            0
        );
        assert_eq!(collector.refresh(|| true)?, initial);
        assert_eq!(fs::read(&path)?, before);
        assert!(!sidecar(&path, "-wal").exists());
        let dated = collector.snapshot_for(
            NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
            &FixedOffset::east_opt(0).unwrap(),
            false,
        )?;
        assert_eq!(dated.opencode.today, Some(220));
        assert_eq!(dated.opencode.previous_month, None);
        Ok(())
    }
    #[test]
    fn opencode_retained_snapshot_replaces_downward_and_revert_atomically() -> Result<()> {
        let root = Sandbox::create();
        let path = root.0.join("opencode.db");
        let db = opencode_db(&path)?;
        oc_session(&db, "ses_parent", None, None, 200)?;
        oc_message(
            &db,
            "msg_p1",
            "ses_parent",
            "assistant",
            0,
            100.into(),
            Some("openai"),
            true,
        )?;
        drop(db);
        let mut collector = Collector::open(
            &root.0.join("index"),
            Sources {
                opencode: Some(path.clone()),
                ..Default::default()
            },
        )?;
        let tx = collector.db.transaction()?;
        insert(
            &tx,
            Source::Codex,
            Event {
                key: "fixture".into(),
                time: None,
                tokens: 17,
                model: None,
            },
        )?;
        tx.commit()?;
        assert_eq!(
            collector.refresh(|| true)?.opencode_retained_total,
            Some(100)
        );
        let db = Connection::open(&path)?;
        db.execute(
            "UPDATE session_message SET data=json_set(data,'$.tokens.input',150)",
            [],
        )?;
        drop(db);
        assert_eq!(
            collector.refresh(|| true)?.opencode_retained_total,
            Some(150)
        );
        let db = Connection::open(&path)?;
        db.execute(
            "UPDATE session_message SET data=json_set(data,'$.tokens.input',90)",
            [],
        )?;
        drop(db);
        assert_eq!(
            collector.refresh(|| true)?.opencode_retained_total,
            Some(90)
        );
        let renamed = root.0.join("temporarily-unavailable.db");
        fs::rename(&path, &renamed)?;
        let stale = collector.refresh(|| true)?;
        assert_eq!(stale.opencode_retained_total, None);
        assert_eq!(stale.opencode.coverage, Coverage::Partial);
        assert_eq!(
            collector
                .db
                .query_row("SELECT sum(tokens) FROM opencode_events", [], |r| r
                    .get::<_, i64>(0))?,
            90
        );
        fs::rename(&renamed, &path)?;
        let db = Connection::open(&path)?;
        db.execute("DELETE FROM session_message", [])?;
        drop(db);
        let partial = collector.refresh(|| true)?;
        assert_eq!(partial.opencode_retained_total, None);
        assert_eq!(partial.opencode.today, None);
        assert_eq!(partial.opencode.coverage, Coverage::Partial);
        assert_eq!(partial.codex.lifetime, Some(17));
        Ok(())
    }
    #[test]
    fn opencode_readonly_snapshot_reads_committed_wal_not_uncommitted_updates() -> Result<()> {
        let root = Sandbox::create();
        let path = root.0.join("opencode.db");
        let mut writer = opencode_db(&path)?;
        writer.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")?;
        oc_session(&writer, "ses_parent", None, None, 500)?;
        oc_message(
            &writer,
            "msg_p1",
            "ses_parent",
            "assistant",
            0,
            100.into(),
            Some("openai"),
            true,
        )?;
        assert!(fs::metadata(sidecar(&path, "-wal"))?.len() > 0);
        let mut collector = Collector::open(
            &root.0.join("index"),
            Sources {
                opencode: Some(path.clone()),
                ..Default::default()
            },
        )?;
        let before = fs::read(&path)?;
        let wal = fs::read(sidecar(&path, "-wal"))?;
        assert_eq!(
            collector.refresh(|| true)?.opencode_retained_total,
            Some(100)
        );
        assert_eq!(fs::read(&path)?, before);
        assert_eq!(fs::read(sidecar(&path, "-wal"))?, wal);
        let pending = writer.transaction()?;
        pending.execute(
            "UPDATE session_message SET data=json_set(data,'$.tokens.input',222)",
            [],
        )?;
        assert_eq!(
            collector.refresh(|| true)?.opencode_retained_total,
            Some(100)
        );
        pending.commit()?;
        assert_eq!(
            collector.refresh(|| true)?.opencode_retained_total,
            Some(222)
        );
        Ok(())
    }

    #[test]
    fn opencode_metadata_controls_and_cancellation_preserve_previous_index() -> Result<()> {
        let root = Sandbox::create();
        let path = root.0.join("opencode.db");
        let db = opencode_db(&path)?;
        oc_session(&db, "ses_a", None, None, 100)?;
        oc_message(
            &db,
            "msg_a",
            "ses_a",
            "assistant",
            0,
            100.into(),
            Some("openai"),
            true,
        )?;
        oc_session(&db, "ses_b", None, None, 50)?;
        oc_message(
            &db,
            "msg_b",
            "ses_b",
            "assistant",
            0,
            50.into(),
            Some("anthropic"),
            true,
        )?;
        oc_session(&db, "ses_bad", None, None, 20)?;
        db.execute(
            "INSERT INTO session_message VALUES('msg_malformed','ses_bad','assistant',0,?1,'{')",
            [OC_TIME],
        )?;
        oc_message(
            &db,
            "msg_float",
            "ses_bad",
            "assistant",
            1,
            serde_json::json!(1.5),
            Some("openai"),
            true,
        )?;
        oc_session(&db, "ses_wrong", None, None, 20)?;
        // Same scalar sum as the projection, wrong per-component accounting.
        oc_message(
            &db,
            "msg_wrong",
            "ses_wrong",
            "assistant",
            0,
            19.into(),
            Some("openai"),
            true,
        )?;
        db.execute("UPDATE session_message SET data=json_set(data,'$.tokens.output',1) WHERE id='msg_wrong'",[])?;
        oc_session(&db, "ses_compaction", None, None, 25)?;
        oc_message(
            &db,
            "msg_compaction",
            "ses_compaction",
            "compaction",
            0,
            25.into(),
            Some("openai"),
            true,
        )?;
        db.execute_batch("CREATE TABLE event (id TEXT PRIMARY KEY, aggregate_id TEXT, type TEXT, data TEXT); INSERT INTO event VALUES('evt_dup','ses_compaction','session.usage.recorded.1','{}');")?;
        drop(db);
        let mut collector = Collector::open(
            &root.0.join("index"),
            Sources {
                opencode: Some(path.clone()),
                ..Default::default()
            },
        )?;
        let first = collector.refresh(|| true)?;
        assert_eq!(first.opencode_retained_total, Some(175));
        assert_eq!(first.opencode_retained_by_model["openai/fixture"], 125);
        assert_eq!(first.opencode_retained_by_model["anthropic/fixture"], 50);
        let db = Connection::open(&path)?;
        db.execute(
            "UPDATE session_message SET data=json_set(data,'$.tokens.input',90) WHERE id='msg_a'",
            [],
        )?;
        drop(db);
        let calls = std::cell::Cell::new(0usize);
        let paused = collector.scan_opencode(&path, &|| {
            let n = calls.get();
            calls.set(n + 1);
            n < 3
        })?;
        assert!(paused.is_none());
        assert_eq!(
            collector
                .db
                .query_row("SELECT sum(tokens) FROM opencode_events", [], |r| r
                    .get::<_, i64>(0))?,
            175
        );
        assert_eq!(
            collector.refresh(|| true)?.opencode_retained_total,
            Some(165)
        );
        Ok(())
    }

    #[test]
    fn opencode_excludes_migrated_and_unknown_versions() -> Result<()> {
        let root = Sandbox::create();
        let path = root.0.join("opencode.db");
        let db = opencode_db(&path)?;
        for (session, message, version, tokens) in [
            ("ses_current", "msg_current", "2.7.0", 100),
            ("ses_migrated", "msg_migrated", "1.19.6", 900),
            ("ses_unknown", "msg_unknown", "2.8.0", 800),
        ] {
            oc_session(&db, session, None, None, tokens)?;
            db.execute(
                "UPDATE session_v2 SET version=?1 WHERE id=?2",
                params![version, session],
            )?;
            oc_message(
                &db,
                message,
                session,
                "assistant",
                0,
                tokens.into(),
                Some("openai"),
                true,
            )?;
        }
        drop(db);
        let mut collector = Collector::open(
            &root.0.join("index"),
            Sources {
                opencode: Some(path),
                ..Default::default()
            },
        )?;
        let result = collector.refresh(|| true)?;
        assert_eq!(result.opencode_retained_total, Some(100));
        assert_eq!(result.opencode.coverage, Coverage::Partial);
        Ok(())
    }

    #[test]
    fn opencode_unsupported_schema_absent_opt_in_and_malformed_are_unknown() -> Result<()> {
        let root = Sandbox::create();
        let path = root.0.join("opencode.db");
        let db = Connection::open(&path)?;
        db.execute_batch("CREATE TABLE session(id TEXT);")?;
        drop(db);
        let mut collector = Collector::open(
            &root.0.join("index"),
            Sources {
                opencode: Some(path),
                ..Default::default()
            },
        )?;
        let result = collector.refresh(|| true)?;
        assert_eq!(result.opencode_retained_total, None);
        assert_eq!(result.opencode.coverage, Coverage::Partial);
        let mut off = Collector::open(&root.0.join("index"), Sources::default())?;
        assert_eq!(
            off.refresh(|| true)?.opencode.coverage,
            Coverage::Unavailable
        );
        Ok(())
    }

    const PLAIN: &[u8] = include_bytes!("../tests/fixtures/codex_compressed/plain.jsonl");
    const PACKED: &[u8] = include_bytes!("../tests/fixtures/codex_compressed/plain.zst");
    const EXTENDED: &[u8] = include_bytes!("../tests/fixtures/codex_compressed/extended.jsonl");

    #[test]
    #[ignore = "requires a generated >1 GiB synthetic Zstandard fixture"]
    fn stress_large_frame_cancel() -> Result<()> {
        let (root, sources, _, packed) = compressed_setup()?;
        let fixture = PathBuf::from(
            std::env::var_os("TOKEN_MONITOR_STRESS_FIXTURE").ok_or("fixture path required")?,
        );
        let size = fs::metadata(&fixture)?.len();
        assert!(size > 3 && size < 16 * 1024 * 1024);
        fs::copy(fixture, &packed)?;
        let bytes = fs::read(&packed)?;
        assert!(bytes.len() > 3 && bytes.len() < 16 * 1024 * 1024);
        fs::write(&packed, &bytes[..bytes.len() - 3])?;
        let mut truncated = Collector::open(&root.0.join("truncated"), sources.clone())?;
        let bad = truncated.refresh(|| true)?;
        assert!(!bad.interrupted);
        assert_eq!(bad.codex.events, 0);
        assert_ne!(bad.codex.coverage, Coverage::Available);
        let bad_cursors: i64 = truncated
            .db
            .query_row("SELECT count(*) FROM cursors", [], |r| r.get(0))?;
        assert_eq!(bad_cursors, 0);
        fs::write(&packed, &bytes)?;
        let repaired = truncated.refresh(|| true)?;
        assert!(!repaired.interrupted);
        assert_eq!(
            (
                repaired.codex.lifetime,
                repaired.codex.events,
                repaired.codex.coverage
            ),
            (Some(200), 2, Coverage::Available)
        );
        let calls = std::cell::Cell::new(0usize);
        let mut full = Collector::open(&root.0.join("full"), sources.clone())?;
        let snap = full.refresh(|| {
            calls.set(calls.get() + 1);
            true
        })?;
        assert!(!snap.interrupted);
        assert_eq!(
            (snap.codex.lifetime, snap.codex.events, snap.codex.coverage),
            (Some(200), 2, Coverage::Available)
        );
        let cursor: String = full
            .db
            .query_row("SELECT state FROM cursors", [], |r| r.get(0))?;
        let cursor: serde_json::Value = serde_json::from_str(&cursor)?;
        assert_eq!(cursor["offset"].as_u64(), Some(1_074_856_160));
        let total = calls.get();
        assert!(total > 100);
        let mut cancelled = Collector::open(&root.0.join("cancelled"), sources)?;
        calls.set(0);
        let started = std::time::Instant::now();
        let partial = cancelled.refresh(|| {
            calls.set(calls.get() + 1);
            calls.get() < total / 2
        })?;
        let cancel_ms = started.elapsed().as_millis();
        assert!(partial.interrupted);
        let events: i64 =
            cancelled
                .db
                .query_row("SELECT count(*) FROM events WHERE source=0", [], |r| {
                    r.get(0)
                })?;
        let cursors: i64 = cancelled
            .db
            .query_row("SELECT count(*) FROM cursors", [], |r| r.get(0))?;
        assert_eq!((events, cursors), (0, 0));
        let recovery_started = std::time::Instant::now();
        let recovered = cancelled.refresh(|| true)?;
        assert!(!recovered.interrupted);
        assert_eq!(
            (
                recovered.codex.lifetime,
                recovered.codex.events,
                recovered.codex.coverage
            ),
            (Some(200), 2, Coverage::Available)
        );
        println!(
            "STRESS_CANCEL full_callbacks={total} cancelled_at={} cancel_ms={cancel_ms} recovery_ms={} events={events} cursors={cursors} recovered=200",
            calls.get(),
            recovery_started.elapsed().as_millis()
        );
        Ok(())
    }

    fn compressed_setup() -> Result<(Sandbox, Sources, PathBuf, PathBuf)> {
        let root = Sandbox::create();
        let home = root.0.join("codex");
        let live = home.join("sessions");
        let archive = home.join("archived_sessions");
        fs::create_dir_all(&live)?;
        fs::create_dir_all(&archive)?;
        let plain = live.join(COMPRESSED_NAME);
        let packed = sidecar(&plain, ".zst");
        Ok((
            root,
            Sources {
                codex: vec![home],
                ..Sources::default()
            },
            plain,
            packed,
        ))
    }

    #[test]
    fn compressed_declared_zero_size_is_not_an_unknown_size() -> Result<()> {
        let (root, sources, _, packed) = compressed_setup()?;
        // Preserve the original blocks and checksum while changing only the
        // frame descriptor and its declared content size. The one KiB
        // window is large enough for this 459-byte fixture.
        assert_eq!(&PACKED[..7], &[0x28, 0xb5, 0x2f, 0xfd, 0x64, 0xcb, 0]);
        let mut zero = PACKED[..4].to_vec();
        zero.extend_from_slice(&[0x84, 0, 0, 0, 0, 0]);
        zero.extend_from_slice(&PACKED[7..]);
        let mut unknown = PACKED[..4].to_vec();
        unknown.extend_from_slice(&[0x04, 0]);
        unknown.extend_from_slice(&PACKED[7..]);
        let mut core = Collector::open(&root.0.join("index"), sources)?;
        fs::write(&packed, &zero)?;
        let corrupt = core.refresh(|| true)?;
        assert_eq!(corrupt.codex.events, 0);
        assert!(core.health[Source::Codex as usize].partial);
        fs::write(&packed, &unknown)?;
        let valid = core.refresh(|| true)?;
        assert_eq!(valid.codex.lifetime, Some(160));
        assert_eq!(valid.codex.coverage, Coverage::Available);
        Ok(())
    }

    #[test]
    fn compressed_zero_length_frame_and_per_frame_size_validation() -> Result<()> {
        // The ordinary empty frame has a known zero size and an empty final
        // raw block. A subsequent ordinary frame must still be decoded.
        let empty = [0x28, 0xb5, 0x2f, 0xfd, 0x20, 0, 1, 0, 0];
        let mut concat = PACKED[..4].to_vec();
        concat.extend_from_slice(&[0x04, 0]);
        concat.extend_from_slice(&PACKED[7..]);
        concat.extend_from_slice(&empty);
        let mut valid = concat.clone();
        valid.extend_from_slice(PACKED);
        let mut output = Vec::new();
        ZstdFrames::new(BufReader::with_capacity(1, io::Cursor::new(valid.clone())))?
            .read_to_end(&mut output)?;
        assert_eq!(output, [PLAIN, PLAIN].concat());

        // The size-presence flag must be recalculated across frame boundaries.
        concat.extend_from_slice(&PACKED[..4]);
        concat.extend_from_slice(&[0x84, 0, 0, 0, 0, 0]);
        concat.extend_from_slice(&PACKED[7..]);
        let mut output = Vec::new();
        assert!(
            ZstdFrames::new(BufReader::with_capacity(1, io::Cursor::new(concat)))?
                .read_to_end(&mut output)
                .is_err()
        );

        // A partial subsequent magic/descriptor is not successful EOF.
        for len in 1..5 {
            let mut truncated = valid.clone();
            truncated.extend_from_slice(&PACKED[..len]);
            assert!(
                ZstdFrames::new(BufReader::with_capacity(1, io::Cursor::new(truncated)))?
                    .read_to_end(&mut Vec::new())
                    .is_err()
            );
        }
        Ok(())
    }

    #[test]
    fn compressed_cold_warm_archive_materialize() -> Result<()> {
        let (root, sources, plain, packed) = compressed_setup()?;
        fs::write(&plain, PLAIN)?;
        let mut core = Collector::open(&root.0.join("index"), sources.clone())?;
        let baseline = core.refresh(|| true)?;
        assert_eq!(baseline.codex.lifetime, Some(160));
        fs::write(&packed, PACKED)?;
        assert_eq!(core.refresh(|| true)?, baseline);
        let archived = sources.codex[0]
            .join("archived_sessions")
            .join(packed.file_name().unwrap());
        fs::rename(&packed, &archived)?;
        fs::remove_file(&plain)?;
        drop(core);
        let mut core = Collector::open(&root.0.join("index"), sources.clone())?;
        assert_eq!(core.refresh(|| true)?, baseline);
        let mut cold = Collector::open(&root.0.join("cold"), sources.clone())?;
        assert_eq!(cold.refresh(|| true)?, baseline);
        fs::write(&plain, EXTENDED)?;
        let updated = core.refresh(|| true)?;
        assert_eq!(updated.codex.lifetime, Some(200));
        assert_eq!(updated.codex.events, baseline.codex.events + 1);
        assert_eq!(updated.codex.coverage, Coverage::Partial);
        assert_eq!(core.refresh(|| true)?, updated);
        fs::remove_file(archived)?;
        assert_eq!(core.refresh(|| true)?.codex.coverage, Coverage::Available);
        Ok(())
    }

    #[test]
    fn compressed_multiframe_and_prefix_conflict() -> Result<()> {
        let (root, sources, plain, packed) = compressed_setup()?;
        fs::write(
            &packed,
            include_bytes!("../tests/fixtures/codex_compressed/concat.zst"),
        )?;
        let mut core = Collector::open(&root.0.join("index"), sources)?;
        let baseline = core.refresh(|| true)?;
        assert_eq!(baseline.codex.lifetime, Some(200));
        assert_eq!(baseline.codex.coverage, Coverage::Available);
        fs::write(&plain, PLAIN)?;
        let conflict = core.refresh(|| true)?;
        assert_eq!(conflict.codex.lifetime, Some(200));
        assert_eq!(conflict.codex.coverage, Coverage::Partial);
        Ok(())
    }

    #[test]
    fn distinct_compressed_copies_report_uncertain_coverage() -> Result<()> {
        let (root, sources, _, packed) = compressed_setup()?;
        fs::write(&packed, PACKED)?;
        let archived = sources.codex[0]
            .join("archived_sessions")
            .join(packed.file_name().unwrap());
        fs::write(
            &archived,
            include_bytes!("../tests/fixtures/codex_compressed/extended.zst"),
        )?;
        let mut core = Collector::open(&root.0.join("index"), sources)?;
        let result = core.refresh(|| true)?;
        assert_eq!(result.codex.lifetime, Some(160));
        assert_eq!(result.codex.coverage, Coverage::Partial);
        fs::remove_file(packed)?;
        let result = core.refresh(|| true)?;
        assert_eq!(result.codex.lifetime, Some(200));
        assert_eq!(result.codex.coverage, Coverage::Available);
        Ok(())
    }

    #[test]
    fn compressed_incomplete_tail_can_repair() -> Result<()> {
        let (root, sources, _, packed) = compressed_setup()?;
        fs::write(
            &packed,
            include_bytes!("../tests/fixtures/codex_compressed/no_newline.zst"),
        )?;
        let mut core = Collector::open(&root.0.join("index"), sources)?;
        let incomplete = core.refresh(|| true)?;
        assert_eq!(incomplete.codex.lifetime, Some(160));
        assert_eq!(incomplete.codex.coverage, Coverage::Partial);
        fs::write(
            &packed,
            include_bytes!("../tests/fixtures/codex_compressed/extended.zst"),
        )?;
        let complete = core.refresh(|| true)?;
        assert_eq!(complete.codex.lifetime, Some(200));
        assert_eq!(complete.codex.coverage, Coverage::Available);
        Ok(())
    }

    #[test]
    fn bad_large_frame_never_commits_new_events_and_recovers() -> Result<()> {
        let (root, sources, _, packed) = compressed_setup()?;
        fs::write(
            &packed,
            include_bytes!("../tests/fixtures/codex_compressed/large_checksum_mismatch.zst"),
        )?;
        let mut core = Collector::open(&root.0.join("index"), sources)?;
        let corrupt = core.refresh(|| true)?;
        assert_eq!(corrupt.codex.coverage, Coverage::Unavailable);
        assert!(core.health[Source::Codex as usize].partial);
        assert_eq!(corrupt.codex.events, 0);
        fs::write(
            &packed,
            include_bytes!("../tests/fixtures/codex_compressed/large.zst"),
        )?;
        let good = core.refresh(|| true)?;
        assert_eq!(good.codex.lifetime, Some(200));
        assert_eq!(good.codex.coverage, Coverage::Available);
        assert_eq!(core.refresh(|| true)?, good);
        Ok(())
    }

    #[test]
    fn compressed_pause_resume_and_truncated_retry() -> Result<()> {
        let (root, sources, _, packed) = compressed_setup()?;
        fs::write(
            &packed,
            include_bytes!("../tests/fixtures/codex_compressed/truncated.zst"),
        )?;
        let mut core = Collector::open(&root.0.join("index"), sources.clone())?;
        let truncated = core.refresh(|| true)?;
        assert_eq!(truncated.codex.coverage, Coverage::Unavailable);
        assert!(core.health[Source::Codex as usize].partial);
        assert_eq!(truncated.codex.events, 0);
        fs::write(
            &packed,
            include_bytes!("../tests/fixtures/codex_compressed/large.zst"),
        )?;
        let calls = std::cell::Cell::new(0);
        assert!(
            core.refresh(|| {
                calls.set(calls.get() + 1);
                calls.get() < 150
            })?
            .interrupted
        );
        drop(core);
        let mut core = Collector::open(&root.0.join("index"), sources)?;
        let repaired = core.refresh(|| true)?;
        assert_eq!(repaired.codex.lifetime, Some(200));
        assert_eq!(repaired, core.refresh(|| true)?);
        Ok(())
    }

    #[test]
    fn archive_restart_resume_local_date_and_incomplete_append() -> Result<()> {
        let root = Sandbox::create();
        let home = root.0.join("codex");
        let live = home.join("sessions");
        let archive = home.join("archived_sessions");
        let data = root.0.join("data");
        fs::create_dir_all(&live)?;
        fs::create_dir(&archive)?;
        let sources = Sources {
            codex: vec![home],
            agy: vec![],
            ..Sources::default()
        };
        let name = "rollout-2026-11-27T00-00-00-efc2368b-5800-4054-bbca-0fa3c1fe7249.jsonl";
        let file = live.join(name);
        append(&file, &count("2026-11-26T15:59:59Z", 100, 100));
        append(&file, &count("2026-11-26T16:00:00Z", 125, 25));
        append(&file, &count("2026-11-26T16:00:03Z", 125, 25));
        let reset = count("2026-11-26T16:05:00Z", 12, 12);
        append(&file, reset.trim_end());
        let offset = FixedOffset::east_opt(8 * 3600).unwrap();
        let date = NaiveDate::from_ymd_opt(2026, 11, 27).unwrap();
        {
            let mut core = Collector::open(&data, sources.clone())?;
            core.refresh(|| true)?;
            let snapshot = core.snapshot_for(date, &offset, false)?;
            assert_eq!(snapshot.codex.lifetime, Some(125));
            assert_eq!(snapshot.codex.today, Some(25));
            assert!(snapshot.antigravity.today.is_none());
        }
        append(&file, "\n");
        let first = serde_json::json!({
            "timestamp":"2026-11-26T16:06:00Z","type":"token_usage_record",
            "payload":{"response_id":"new-response","usage":{"total_tokens":8}}
        })
        .to_string();
        append(&file, &(first + "\n"));
        append(&file, &count("2026-11-26T16:06:00Z", 20, 8));
        fs::copy(&file, archive.join(name))?;
        let mut core = Collector::open(&data, sources)?;
        assert!(core.refresh(|| false)?.interrupted);
        core.refresh(|| true)?;
        let snapshot = core.snapshot_for(date, &offset, false)?;
        assert_eq!(snapshot.codex.lifetime, Some(145));
        assert_eq!(snapshot.codex.today, Some(45));
        assert_eq!(snapshot.codex.events, 4);
        fs::remove_file(file)?;
        core.refresh(|| true)?;
        assert_eq!(snapshot, core.snapshot_for(date, &offset, false)?);
        let tomorrow = date.succ_opt().unwrap();
        assert_eq!(
            core.snapshot_for(tomorrow, &offset, false)?.codex.today,
            Some(0)
        );
        Ok(())
    }

    #[test]
    fn old_cursor_preserves_indexed_events_and_reports_partial() -> Result<()> {
        let root = Sandbox::create();
        let home = root.0.join("codex");
        let sessions = home.join("sessions");
        let data = root.0.join("data");
        fs::create_dir_all(&sessions)?;
        let name = "rollout-synthetic-legacy.jsonl";
        let file = sessions.join(name);
        append(&file, &count("2026-01-01T00:00:00Z", 100, 100));
        let sources = Sources {
            codex: vec![home],
            ..Sources::default()
        };
        {
            let mut monitor = Collector::open(&data, sources.clone())?;
            assert_eq!(monitor.refresh(|| true)?.codex.lifetime, Some(100));
            let mut state: serde_json::Value = serde_json::from_str(&monitor.db.query_row(
                "SELECT state FROM cursors WHERE key=?1",
                [format!("C:{name}")],
                |r| r.get::<_, String>(0),
            )?)?;
            let codex = state["codex"].as_object_mut().unwrap();
            for field in [
                "accounting_version",
                "legacy_history",
                "latest_count_timestamp",
            ] {
                codex.remove(field);
            }
            monitor.db.execute(
                "UPDATE cursors SET state=?1 WHERE key=?2",
                params![state.to_string(), format!("C:{name}")],
            )?;
        }
        let mut monitor = Collector::open(&data, sources)?;
        let snapshot = monitor.refresh(|| true)?.codex;
        assert_eq!(snapshot.lifetime, Some(100));
        assert_eq!(snapshot.coverage, Coverage::Partial);
        append(&file, &count("2026-01-01T00:00:01Z", 125, 25));
        let snapshot = monitor.refresh(|| true)?.codex;
        assert_eq!(snapshot.lifetime, Some(125));
        assert_eq!(snapshot.coverage, Coverage::Partial);
        Ok(())
    }

    #[test]
    fn calendar_months_use_local_midnight_across_year_boundary() -> Result<()> {
        let root = Sandbox::create();
        let mut core = Collector::open(
            &root.0,
            Sources {
                codex: vec![],
                agy: vec![],
                ..Sources::default()
            },
        )?;
        let tx = core.db.transaction()?;
        for (id, stamp, tokens) in [
            ("prior", Some("2026-12-31T15:59:59Z"), 10),
            ("current", Some("2026-12-31T16:00:00Z"), 20),
            ("today", Some("2027-01-15T16:00:01Z"), 30),
            ("next", Some("2027-01-31T16:00:00Z"), 40),
            ("undated", None, 50),
        ] {
            insert(
                &tx,
                Source::Codex,
                Event {
                    key: id.into(),
                    time: stamp.and_then(formats::unix),
                    tokens,
                    model: None,
                },
            )?;
        }
        tx.commit()?;
        let date = NaiveDate::from_ymd_opt(2027, 1, 16).unwrap();
        let offset = FixedOffset::east_opt(8 * 3600).unwrap();
        let stats = core.snapshot_for(date, &offset, false)?.codex;
        assert_eq!(
            (
                stats.today,
                stats.month,
                stats.previous_month,
                stats.lifetime
            ),
            (Some(30), Some(50), Some(10), Some(150))
        );
        Ok(())
    }

    #[test]
    fn antigravity_transcript_and_database_read_only() -> Result<()> {
        let root = Sandbox::create();
        let home = root.0.join("agy");
        let conversations = home.join("conversations");
        let id = "efc2368b-5800-4054-bbca-0fa3c1fe7249";
        let logs = home
            .join("brain")
            .join(id)
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&logs)?;
        fs::create_dir(&conversations)?;
        let database = conversations.join(format!("{id}.db"));
        let writer = Connection::open(&database)?;
        writer.execute_batch("PRAGMA journal_mode=WAL;
            CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER, status INTEGER, metadata BLOB);")?;
        let mut stamp = vec![8];
        let mut seconds = 1_796_000_000u64;
        while seconds >= 128 {
            stamp.push((seconds as u8 & 127) | 128);
            seconds >>= 7;
        }
        stamp.push(seconds as u8);
        let usage = [16, 35, 24, 20, 40, 5, 72, 12, 80, 8];
        let mut metadata = vec![10, stamp.len() as u8];
        metadata.extend(stamp);
        metadata.extend([74, usage.len() as u8]);
        metadata.extend(usage);
        writer.execute("INSERT INTO steps VALUES(2,15,3,?1)", [&metadata])?;
        let wal = sidecar(&database, "-wal");
        let shm = sidecar(&database, "-shm");
        let wal_before = fs::read(&wal)?;
        let shm_before = fs::read(&shm)?;
        let db_before = fs::read(&database)?;
        let sources = Sources {
            codex: vec![],
            agy: vec![home],
            ..Sources::default()
        };
        let mut core = Collector::open(&root.0.join("data"), sources)?;
        let active = core.refresh(|| true)?;
        assert!(active.antigravity.lifetime.is_none());
        assert_eq!(fs::read(&wal)?, wal_before);
        assert_eq!(fs::read(&shm)?, shm_before);
        assert_eq!(fs::read(&database)?, db_before);
        drop(writer);
        let db_before = fs::read(&database)?;
        let initial = core.refresh(|| true)?;
        assert_eq!(initial.antigravity.lifetime, Some(60));
        assert_eq!(initial.antigravity.events, 1);
        assert_eq!(fs::read(&database)?, db_before);
        assert!(!wal.exists());
        assert!(!shm.exists());
        let transcript = logs.join("transcript_full.jsonl");
        append(
            &transcript,
            concat!(
                "{\"type\":\"PLANNER_RESPONSE\",\"source\":\"MODEL\",\"status\":\"DONE\",\"step_index\":2,",
                "\"created_at\":\"2026-11-30T00:53:20Z\",\"input_tokens\":35,\"cache_read_tokens\":5,",
                "\"output_tokens\":20,\"reasoning_tokens\":12,\"candidate_tokens\":8}\n",
            ),
        );
        append(
            &transcript,
            concat!(
                "{\"type\":\"PLANNER_RESPONSE\",\"source\":\"MODEL\",\"status\":\"DONE\",\"step_index\":3,",
                "\"created_at\":\"2026-11-30T01:00:15Z\",\"input_tokens\":12,\"cache_read_tokens\":30,",
                "\"output_tokens\":8,\"reasoning_tokens\":7}\n",
            ),
        );
        let changed = core.refresh(|| true)?;
        assert_eq!(changed.antigravity.lifetime, Some(110));
        assert_eq!(changed.antigravity.events, 2);
        Ok(())
    }
    #[test]
    fn copied_metadata_cannot_rebind_a_resumed_rollout() -> Result<()> {
        use serde_json::json;
        let root = Sandbox::create();
        let home = root.0.join("codex");
        let sessions = home.join("sessions");
        let data = root.0.join("data");
        fs::create_dir_all(&sessions)?;
        let file = sessions.join("rollout-synthetic-fork.jsonl");
        let line = |value: serde_json::Value| value.to_string() + "\n";
        let meta = |id: &str, stamp: &str, fork: bool| {
            line(json!({
                "type":"session_meta","timestamp":"2026-01-01T00:00:01Z",
                "payload":{"id":id,"timestamp":stamp,"forked_from_id":if fork {Some("P")} else {None}}
            }))
        };
        let response = |owner: &str, id: &str| {
            line(json!({
                "type":"token_usage_record","timestamp":"2026-01-01T00:00:02Z",
                "payload":{"thread_id":owner,"response_id":id,"usage":{"total_tokens":9}}
            }))
        };
        let sources = Sources {
            codex: vec![home],
            ..Sources::default()
        };
        append(&file, &meta("C", "2026-01-01T00:00:00Z", true));
        {
            let mut monitor = Collector::open(&data, sources.clone())?;
            monitor.refresh(|| true)?;
        }
        append(&file, &meta("P", "2025-12-31T23:59:59Z", false));
        append(&file, &response("P", "parent"));
        append(&file, &response("C", "child"));
        {
            let mut monitor = Collector::open(&data, sources.clone())?;
            let snapshot = monitor.refresh(|| true)?.codex;
            assert_eq!(snapshot.lifetime, Some(9));
            assert_eq!(snapshot.events, 1);
        }
        let mut monitor = Collector::open(&data, sources)?;
        assert_eq!(monitor.refresh(|| true)?.codex.lifetime, Some(9));
        Ok(())
    }
    #[test]
    fn oversized_first_meta_cannot_bind_copied_parent() -> Result<()> {
        use serde_json::json;
        let root = Sandbox::create();
        let home = root.0.join("codex");
        let sessions = home.join("sessions");
        fs::create_dir_all(&sessions)?;
        let file = sessions.join("rollout-synthetic-oversized.jsonl");
        let oversized = format!(
            r#"{{"type":"session_meta","timestamp":"2026-01-01T00:00:00Z","payload":{{"id":"C","forked_from_id":"P","padding":"{}"}}}}"#,
            "x".repeat(LINE_LIMIT + 1)
        );
        append(&file, &(oversized + "\n"));
        append(
            &file,
            &(json!({"type":"session_meta","timestamp":"2026-01-01T00:00:01Z",
            "payload":{"id":"P"}})
            .to_string()
                + "\n"),
        );
        append(
            &file,
            &(json!({"type":"token_usage_record","timestamp":"2026-01-01T00:00:02Z",
            "payload":{"thread_id":"P","response_id":"parent","usage":{"total_tokens":9}}})
            .to_string()
                + "\n"),
        );
        let mut monitor = Collector::open(
            &root.0.join("data"),
            Sources {
                codex: vec![home],
                ..Sources::default()
            },
        )?;
        let snapshot = monitor.refresh(|| true)?.codex;
        assert_eq!(snapshot.lifetime.unwrap_or(0), 0);
        // With no attributable event, the existing UI reports unavailable.
        assert_eq!(snapshot.coverage, Coverage::Unavailable);
        assert!(
            monitor
                .cursor("C:rollout-synthetic-oversized.jsonl")?
                .codex
                .partial
        );
        Ok(())
    }
    #[test]
    fn legacy_rewrite_does_not_replay_under_a_new_owner() -> Result<()> {
        use serde_json::json;
        for rewrite in [false, true] {
            let root = Sandbox::create();
            let home = root.0.join("codex");
            let sessions = home.join("sessions");
            let data = root.0.join("data");
            fs::create_dir_all(&sessions)?;
            let name = "rollout-synthetic-rewrite.jsonl";
            let file = sessions.join(name);
            let meta = json!({"type":"session_meta","timestamp":"2026-01-01T00:00:00Z",
                "payload":{"id":"C","forked_from_id":"P"}})
            .to_string()
                + "\n";
            let initial = meta + &count("2026-01-01T00:00:02Z", 100, 100);
            append(&file, &initial);
            let sources = Sources {
                codex: vec![home],
                ..Sources::default()
            };
            {
                let mut monitor = Collector::open(&data, sources.clone())?;
                assert_eq!(monitor.refresh(|| true)?.codex.lifetime, Some(100));
                let key = format!("C:{name}");
                let mut cursor: serde_json::Value = serde_json::from_str(&monitor.db.query_row(
                    "SELECT state FROM cursors WHERE key=?1",
                    [&key],
                    |r| r.get::<_, String>(0),
                )?)?;
                cursor["modified"] = json!(0);
                cursor["codex"]["accounting_version"] = json!(1);
                cursor["codex"]["session"] = json!("P");
                cursor["codex"]
                    .as_object_mut()
                    .unwrap()
                    .remove("session_meta_seen");
                monitor.db.execute(
                    "UPDATE events SET id='P'||substr(id,2) WHERE source=0 AND id LIKE 'C:%'",
                    [],
                )?;
                monitor.db.execute(
                    "UPDATE cursors SET state=?1 WHERE key=?2",
                    params![cursor.to_string(), key],
                )?;
            }
            if rewrite {
                fs::write(
                    &file,
                    initial.replace("\"type\":\"event_msg\"", "\"type\" : \"event_msg\""),
                )?;
            }
            {
                let mut monitor = Collector::open(&data, sources.clone())?;
                let snapshot = monitor.refresh(|| true)?.codex;
                assert_eq!(snapshot.lifetime, Some(100), "rewrite={rewrite}");
                assert_eq!(snapshot.events, 1);
                assert_eq!(snapshot.coverage, Coverage::Partial);
                assert_eq!(
                    monitor.cursor(&format!("C:{name}"))?.legacy_rewrite_blocked,
                    rewrite
                );
            }
            append(&file, &count("2026-01-01T00:00:03Z", 125, 25));
            let mut monitor = Collector::open(&data, sources)?;
            let snapshot = monitor.refresh(|| true)?.codex;
            assert_eq!(snapshot.lifetime, Some(if rewrite { 100 } else { 125 }));
            assert_eq!(snapshot.coverage, Coverage::Partial);
            let other = sessions.join("rollout-synthetic-other.jsonl");
            let other_meta = json!({"type":"session_meta","timestamp":"2026-01-02T00:00:00Z",
                "payload":{"id":"D"}})
            .to_string()
                + "\n";
            append(
                &other,
                &(other_meta + &count("2026-01-02T00:00:02Z", 200, 200)),
            );
            let snapshot = monitor.refresh(|| true)?.codex;
            assert_eq!(snapshot.lifetime, Some(if rewrite { 300 } else { 325 }));
            assert_eq!(snapshot.coverage, Coverage::Partial);
        }
        Ok(())
    }
    #[test]
    fn legacy_touch_can_complete_an_unterminated_tail() -> Result<()> {
        use serde_json::json;
        let root = Sandbox::create();
        let home = root.0.join("codex");
        let sessions = home.join("sessions");
        let data = root.0.join("data");
        fs::create_dir_all(&sessions)?;
        let name = "rollout-synthetic-tail.jsonl";
        let file = sessions.join(name);
        let meta = json!({"type":"session_meta","timestamp":"2026-01-01T00:00:00Z",
            "payload":{"id":"C","forked_from_id":"P"}})
        .to_string()
            + "\n";
        let tail = count("2026-01-01T00:00:03Z", 125, 25);
        let initial = meta + &count("2026-01-01T00:00:02Z", 100, 100) + tail.trim_end() + " ";
        fs::write(&file, &initial)?;
        let sources = Sources {
            codex: vec![home],
            ..Sources::default()
        };
        {
            let mut monitor = Collector::open(&data, sources.clone())?;
            assert_eq!(monitor.refresh(|| true)?.codex.lifetime, Some(100));
            let key = format!("C:{name}");
            let mut cursor: serde_json::Value = serde_json::from_str(&monitor.db.query_row(
                "SELECT state FROM cursors WHERE key=?1",
                [&key],
                |r| r.get::<_, String>(0),
            )?)?;
            cursor["modified"] = json!(0);
            cursor["codex"]["accounting_version"] = json!(1);
            cursor["codex"]["session"] = json!("P");
            cursor["codex"]
                .as_object_mut()
                .unwrap()
                .remove("session_meta_seen");
            monitor.db.execute(
                "UPDATE events SET id='P'||substr(id,2) WHERE source=0 AND id LIKE 'C:%'",
                [],
            )?;
            monitor.db.execute(
                "UPDATE cursors SET state=?1 WHERE key=?2",
                params![cursor.to_string(), key],
            )?;
        }
        let mut completed = initial;
        completed.pop();
        completed.push('\n');
        fs::write(&file, completed)?;
        let mut monitor = Collector::open(&data, sources)?;
        let snapshot = monitor.refresh(|| true)?.codex;
        assert_eq!(snapshot.lifetime, Some(125));
        assert_eq!(snapshot.coverage, Coverage::Partial);
        Ok(())
    }

    const TOCTOU_CORRECT: &[u8] = include_bytes!("../tests/fixtures/toctou_compact/correct.zst");
    const TOCTOU_CHANGED: &[u8] = include_bytes!("../tests/fixtures/toctou_compact/changed.zst");
    const TOCTOU_BAD_TAIL: &[u8] = include_bytes!("../tests/fixtures/toctou_compact/bad-tail.zst");
    const TOCTOU_SMALL_CORRECT: &[u8] =
        include_bytes!("../tests/fixtures/toctou_compact/small-correct.zst");
    const TOCTOU_SMALL_BAD: &[u8] =
        include_bytes!("../tests/fixtures/toctou_compact/small-bad.zst");

    fn toctou_archive(tails: &[&[u8]]) -> Vec<u8> {
        // An ordinary single-segment Zstandard frame with a 4-byte content
        // size and one last raw block (RFC 8878, sections 3.1.1 and 3.1.1.2).
        // Larger than the decoder's initial 64 KiB input buffer, so the next
        // frame is read only after the controlled mutation.
        let mut logical = br#"{"timestamp":"2026-10-01T00:00:00Z","type":"session_meta","payload":{"id":"aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee","timestamp":"2026-10-01T00:00:00Z"}}"#.to_vec();
        logical.push(b'\n');
        for _ in 0..80 {
            logical.extend_from_slice(b"{\"type\":\"irrelevant\",\"value\":\"");
            logical.extend(std::iter::repeat_n(b'a', 1024));
            logical.extend_from_slice(b"\"}\n");
        }
        let len = logical.len() as u32;
        assert!((64 * 1024..128 * 1024).contains(&len));
        let mut bytes = vec![0x28, 0xb5, 0x2f, 0xfd, 0xa0];
        bytes.extend_from_slice(&len.to_le_bytes());
        bytes.extend_from_slice(&((len << 3) | 1).to_le_bytes()[..3]);
        bytes.extend_from_slice(&logical);
        for tail in tails {
            bytes.extend_from_slice(tail);
        }
        bytes
    }

    // The callback fires at refresh entry, before the sole input, then
    // after its decoder has opened and prefetched bytes, before parsing.
    // No production hook or timing assumption is needed.
    fn mutate_during_parse(core: &mut Collector, mutate: impl Fn()) -> Result<Snapshot> {
        let trigger = 3usize;
        let ticks = std::cell::Cell::new(0usize);
        let fired = std::cell::Cell::new(false);
        let result = core.refresh(|| {
            ticks.set(ticks.get() + 1);
            if ticks.get() == trigger {
                mutate();
                fired.set(true);
            }
            true
        })?;
        assert!(fired.get());
        Ok(result)
    }

    fn assert_cold_compressed_retry(
        initial: &[&[u8]],
        mutate: impl Fn(&Path),
        repaired: &[&[u8]],
        expected: (i64, i64),
    ) -> Result<()> {
        let (root, sources, _, packed) = compressed_setup()?;
        fs::write(&packed, toctou_archive(initial))?;
        // Force an older stamp so same-length rewrites are observable even
        // on filesystems with coarse write-time resolution.
        fs::OpenOptions::new()
            .write(true)
            .open(&packed)?
            .set_modified(SystemTime::now() - Duration::from_secs(10))?;
        let mut core = Collector::open(&root.0.join("index"), sources.clone())?;
        let rejected = mutate_during_parse(&mut core, || mutate(&packed))?;
        assert_eq!(rejected.codex.events, 0);
        assert!(core.health[Source::Codex as usize].partial);
        let cursors: i64 = core
            .db
            .query_row("SELECT count(*) FROM cursors", [], |r| r.get(0))?;
        assert_eq!(cursors, 0);
        fs::write(&packed, toctou_archive(repaired))?;
        let recovered = core.refresh(|| true)?;
        assert_eq!(
            (recovered.codex.lifetime, recovered.codex.events),
            (Some(expected.0), expected.1)
        );
        assert_eq!(recovered.codex.coverage, Coverage::Available);
        assert_eq!(core.refresh(|| true)?, recovered);
        let mut cold = Collector::open(&root.0.join("oracle"), sources)?;
        assert_eq!(cold.refresh(|| true)?, recovered);
        Ok(())
    }

    fn append_compressed_frame(path: &Path, tail: &[u8]) {
        fs::OpenOptions::new()
            .append(true)
            .open(path)
            .unwrap()
            .write_all(tail)
            .unwrap();
    }

    #[test]
    fn toctou_in_place_bad_large_frame_rolls_back() -> Result<()> {
        assert_cold_compressed_retry(
            &[TOCTOU_CORRECT],
            |path| fs::write(path, toctou_archive(&[TOCTOU_BAD_TAIL])).unwrap(),
            &[TOCTOU_CORRECT],
            (111, 1),
        )
    }

    #[test]
    fn toctou_append_bad_large_frame_rolls_back() -> Result<()> {
        assert_cold_compressed_retry(
            &[],
            |path| append_compressed_frame(path, TOCTOU_BAD_TAIL),
            &[TOCTOU_CORRECT],
            (111, 1),
        )
    }

    #[test]
    fn toctou_in_place_valid_large_rewrite_retries() -> Result<()> {
        assert_cold_compressed_retry(
            &[TOCTOU_CORRECT],
            |path| fs::write(path, toctou_archive(&[TOCTOU_CHANGED])).unwrap(),
            &[TOCTOU_CORRECT],
            (111, 1),
        )
    }

    #[test]
    fn toctou_small_failed_frame_rolls_back_current_transaction() -> Result<()> {
        assert_cold_compressed_retry(
            &[TOCTOU_SMALL_CORRECT],
            |path| fs::write(path, toctou_archive(&[TOCTOU_SMALL_BAD])).unwrap(),
            &[TOCTOU_SMALL_CORRECT],
            (111, 1),
        )
    }

    #[cfg(unix)]
    #[test]
    fn toctou_atomic_replace_keeps_open_file_snapshot() -> Result<()> {
        let (root, sources, _, packed) = compressed_setup()?;
        fs::write(&packed, toctou_archive(&[TOCTOU_CORRECT]))?;
        let mut core = Collector::open(&root.0.join("index"), sources)?;
        let replace = packed.with_extension("tmp");
        fs::write(
            &replace,
            toctou_archive(&[TOCTOU_CORRECT, TOCTOU_VALID_TAIL]),
        )?;
        let older = mutate_during_parse(&mut core, || fs::rename(&replace, &packed).unwrap())?;
        assert_eq!(older.codex.lifetime, Some(111));
        assert_eq!(older.codex.coverage, Coverage::Available);
        let newer = core.refresh(|| true)?;
        assert_eq!(newer.codex.lifetime, Some(333));
        assert_eq!(newer.codex.events, 2);
        assert_eq!(newer.codex.coverage, Coverage::Available);
        Ok(())
    }

    const TOCTOU_WARM_SEED: &[u8] =
        include_bytes!("../tests/fixtures/toctou_compact/warm-seed.zst");
    const TOCTOU_VALID_TAIL: &[u8] =
        include_bytes!("../tests/fixtures/toctou_compact/append-good-tail.zst");
    const TOCTOU_SAME_SIZE_CHANGED: &[u8] =
        include_bytes!("../tests/fixtures/toctou_compact/same-size-changed.zst");

    fn saved_cursor_state(core: &Collector) -> Result<String> {
        Ok(core
            .db
            .query_row("SELECT state FROM cursors", [], |row| row.get(0))?)
    }

    #[test]
    fn toctou_warm_cancellation_rolls_back_new_events_and_cursor() -> Result<()> {
        let (root, sources, _, packed) = compressed_setup()?;
        fs::write(&packed, toctou_archive(&[TOCTOU_WARM_SEED]))?;
        let mut core = Collector::open(&root.0.join("index"), sources.clone())?;
        let seed = core.refresh(|| true)?;
        assert_eq!(seed.codex.lifetime, Some(17));
        let old_cursor = saved_cursor_state(&core)?;
        fs::write(&packed, toctou_archive(&[TOCTOU_WARM_SEED, TOCTOU_CORRECT]))?;
        let trigger = 3usize;
        let calls = std::cell::Cell::new(0usize);
        let interrupted = core.refresh(|| {
            calls.set(calls.get() + 1);
            calls.get() < trigger + 145
        })?;
        assert!(interrupted.interrupted);
        assert_eq!(interrupted.codex.lifetime, Some(17));
        assert_eq!(saved_cursor_state(&core)?, old_cursor);
        drop(core);
        let mut core = Collector::open(&root.0.join("index"), sources)?;
        let repaired = core.refresh(|| true)?;
        assert_eq!(repaired.codex.lifetime, Some(128));
        assert_eq!(repaired.codex.events, 2);
        assert_eq!(repaired.codex.coverage, Coverage::Available);
        assert_eq!(repaired, core.refresh(|| true)?);
        Ok(())
    }

    #[test]
    fn toctou_warm_bad_frame_keeps_previous_events_and_cursor() -> Result<()> {
        let (root, sources, _, packed) = compressed_setup()?;
        fs::write(&packed, toctou_archive(&[TOCTOU_WARM_SEED]))?;
        let mut core = Collector::open(&root.0.join("index"), sources.clone())?;
        let seed = core.refresh(|| true)?;
        assert_eq!(seed.codex.lifetime, Some(17));
        let old_cursor = saved_cursor_state(&core)?;
        fs::write(&packed, toctou_archive(&[TOCTOU_WARM_SEED, TOCTOU_CORRECT]))?;
        let bad = mutate_during_parse(&mut core, || {
            fs::write(
                &packed,
                toctou_archive(&[TOCTOU_WARM_SEED, TOCTOU_BAD_TAIL]),
            )
            .unwrap()
        })?;
        assert_eq!(bad.codex.lifetime, Some(17));
        assert_eq!(bad.codex.coverage, Coverage::Partial);
        assert_eq!(saved_cursor_state(&core)?, old_cursor);
        fs::write(&packed, toctou_archive(&[TOCTOU_WARM_SEED, TOCTOU_CORRECT]))?;
        drop(core);
        let mut core = Collector::open(&root.0.join("index"), sources)?;
        let repaired = core.refresh(|| true)?;
        assert_eq!(repaired.codex.lifetime, Some(128));
        assert_eq!(repaired.codex.events, 2);
        assert_eq!(repaired.codex.coverage, Coverage::Available);
        Ok(())
    }

    #[test]
    fn toctou_append_valid_frame_retries_whole_file() -> Result<()> {
        assert_cold_compressed_retry(
            &[TOCTOU_CORRECT],
            |path| append_compressed_frame(path, TOCTOU_VALID_TAIL),
            &[TOCTOU_CORRECT, TOCTOU_VALID_TAIL],
            (333, 2),
        )
    }

    #[test]
    fn toctou_same_size_valid_rewrite_rejected_by_modified_stamp() -> Result<()> {
        assert_eq!(TOCTOU_SAME_SIZE_CHANGED.len(), TOCTOU_CORRECT.len());
        assert_cold_compressed_retry(
            &[TOCTOU_CORRECT],
            |path| fs::write(path, toctou_archive(&[TOCTOU_SAME_SIZE_CHANGED])).unwrap(),
            &[TOCTOU_CORRECT],
            (111, 1),
        )
    }
}
