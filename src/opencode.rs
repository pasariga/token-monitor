//! Experimental, opt-in OpenCode v2 retained-usage snapshot.
//! No prompt, response, command, error, or native field is selected.
use crate::formats::{Event, model_label};
use rusqlite::{Connection, OptionalExtension, Row, params};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const MAX_ROWS: usize = 100_000; // per session, bounded working memory
const MAX_TOKEN: i64 = 1_000_000_000_000;

#[derive(Default)]
pub struct Status {
    pub observed: bool,
    pub partial: bool,
}

fn id(s: &str, prefix: &str) -> bool {
    s.starts_with(prefix)
        && s.len() > prefix.len()
        && s.len() <= 160
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
}
fn counts(row: &Row<'_>, offset: usize) -> Option<[i64; 5]> {
    let mut out = [0; 5];
    for (i, item) in out.iter_mut().enumerate() {
        *item = row.get::<usize, i64>(offset + i).ok()?;
        if !(0..=MAX_TOKEN).contains(item) {
            return None;
        }
    }
    Some(out)
}
fn add(a: &mut [i64; 5], b: [i64; 5]) -> bool {
    for (x, y) in a.iter_mut().zip(b) {
        let Some(v) = x.checked_add(y) else {
            return false;
        };
        *x = v;
    }
    true
}

/// Stream only proven, retained, settled rows; never turn cumulative counters
/// into events. Copied fork history is excluded by its exact parent boundary.
/// Reconcile the five token components against session counters as an upper
/// bound. Omitted data (old schema, unresolved fork, bridge, or missing rows)
/// stays unknown. The caller atomically replaces its previous snapshot.
pub fn scan(
    db: &Connection,
    keep_running: &impl Fn() -> bool,
    mut persist: impl FnMut(Event) -> Result<()>,
) -> Result<Option<Status>> {
    let status = Status {
        observed: true,
        partial: true,
    };
    let mut sessions = db.prepare(
        "SELECT id,fork_session_id,
          CASE WHEN json_valid(fork_boundary) THEN json_extract(fork_boundary,'$.type') END,
          CASE WHEN json_valid(fork_boundary) THEN json_extract(fork_boundary,'$.messageID') END,
          fork_boundary IS NOT NULL,
          tokens_input,tokens_output,tokens_reasoning,tokens_cache_read,tokens_cache_write
         FROM session_v2 WHERE version = '2.7.0'",
    )?;
    let mut boundary =
        db.prepare("SELECT seq FROM session_message WHERE session_id=?1 AND id=?2")?;
    let mut messages = db.prepare(
        "SELECT id,seq,time_created,type,
          CASE WHEN json_valid(data) THEN CASE WHEN json_type(data,'$.time.completed')='integer' THEN json_extract(data,'$.time.completed') END END,
          CASE WHEN json_valid(data) THEN json_extract(data,'$.status') END,
          CASE WHEN json_valid(data) THEN json_extract(data,'$.model.id') END,
          CASE WHEN json_valid(data) THEN json_extract(data,'$.model.providerID') END,
          CASE WHEN json_valid(data) THEN json_type(data,'$.cost') END,
          CASE WHEN json_valid(data) THEN CASE WHEN json_type(data,'$.tokens.input')='integer' THEN json_extract(data,'$.tokens.input') END END,
          CASE WHEN json_valid(data) THEN CASE WHEN json_type(data,'$.tokens.output')='integer' THEN json_extract(data,'$.tokens.output') END END,
          CASE WHEN json_valid(data) THEN CASE WHEN json_type(data,'$.tokens.reasoning')='integer' THEN json_extract(data,'$.tokens.reasoning') END END,
          CASE WHEN json_valid(data) THEN CASE WHEN json_type(data,'$.tokens.cache.read')='integer' THEN json_extract(data,'$.tokens.cache.read') END END,
          CASE WHEN json_valid(data) THEN CASE WHEN json_type(data,'$.tokens.cache.write')='integer' THEN json_extract(data,'$.tokens.cache.write') END END
         FROM session_message WHERE session_id=?1 AND type IN ('assistant','compaction') AND seq>=?2 ORDER BY seq")?;
    let mut rows = sessions.query([])?;
    while let Some(session) = rows.next()? {
        if !keep_running() {
            return Ok(None);
        }
        let session_id: String = session.get(0)?;
        if !id(&session_id, "ses_") {
            continue;
        }
        let parent: Option<String> = session.get(1)?;
        let mode = session.get::<usize, Option<String>>(2).ok().flatten();
        let boundary_id = session.get::<usize, Option<String>>(3).ok().flatten();
        let has_boundary: bool = session.get(4)?;
        let min_seq = if let Some(parent) = parent {
            let (Some(mode), Some(mid)) = (mode, boundary_id) else {
                continue;
            };
            if !id(&parent, "ses_") || parent == session_id || !id(&mid, "msg_") {
                continue;
            }
            // A dangling or inconsistent boundary is not evidence of ownership.
            let Some(seq): Option<i64> = boundary
                .query_row(params![parent, mid], |r| r.get(0))
                .optional()?
            else {
                continue;
            };
            if seq < 0 {
                continue;
            }
            match mode.as_str() {
                "before" => seq,
                "through" => match seq.checked_add(1) {
                    Some(v) => v,
                    None => continue,
                },
                _ => continue,
            }
        } else {
            if has_boundary {
                continue;
            }
            0
        };
        let mut cumulative = [0i64; 5];
        let mut valid = true;
        for (i, v) in cumulative.iter_mut().enumerate() {
            match session.get::<usize, i64>(5 + i) {
                Ok(n) if n >= 0 => *v = n,
                _ => valid = false,
            }
        }
        if !valid {
            continue;
        }
        let mut sum = [0; 5];
        let mut pending = Vec::new();
        let mut result = messages.query(params![session_id, min_seq])?;
        let mut n = 0;
        let mut prev_seq = None;
        while let Some(row) = result.next()? {
            if !keep_running() {
                return Ok(None);
            }
            n += 1;
            if n > MAX_ROWS {
                valid = false;
                break;
            }
            let key: String = row.get(0)?;
            let seq: i64 = row.get(1)?;
            let time: i64 = row.get(2)?;
            let kind: String = row.get(3)?;
            let field = |i| row.get::<usize, Option<String>>(i).ok().flatten();
            if !id(&key, "msg_")
                || seq < min_seq
                || prev_seq.is_some_and(|v| seq <= v)
                || time <= 0
                || chrono::DateTime::from_timestamp_millis(time).is_none()
            {
                valid = false;
                break;
            }
            prev_seq = Some(seq);
            let settled = match kind.as_str() {
                "assistant" => row.get::<usize, i64>(4).is_ok_and(|v| {
                    v >= time && chrono::DateTime::from_timestamp_millis(v).is_some()
                }),
                "compaction" => matches!(field(5).as_deref(), Some("completed" | "failed")),
                _ => false,
            };
            if !settled {
                continue;
            }
            let Some(tokens) = counts(row, 9) else {
                continue;
            };
            // Match the native projected accounting source, which requires cost
            // and tokens together on terminal events.
            if !matches!(field(8).as_deref(), Some("integer" | "real")) {
                continue;
            }
            if !add(&mut sum, tokens) {
                valid = false;
                break;
            }
            let Some(provider) = model_label(field(7)).filter(|p| {
                p.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
            }) else {
                continue;
            };
            // Native claude-agent bridge may duplicate Claude Code transcripts.
            if provider == "claude-agent" {
                continue;
            }
            // Qualify model identity with provider. Reject delimiters in provider
            // above so two provider/model pairs cannot collapse into one label.
            let model = model_label(field(6)).map(|m| format!("{provider}/{m}"));
            let total = tokens.into_iter().sum::<i64>();
            if total > 0 {
                pending.push(Event {
                    key,
                    time: Some(time / 1000),
                    tokens: total,
                    model,
                });
            }
        }
        // No residual or cumulative-as-event. Event logs may be disabled; never
        // add compaction.ended/usage.recorded atop a retained compaction row.
        if !valid || sum.into_iter().zip(cumulative).any(|(a, b)| a > b) {
            continue;
        }
        for event in pending {
            if !keep_running() {
                return Ok(None);
            }
            persist(event)?;
        }
    }
    // Retained rows are a lower bound, not complete historical usage.
    Ok(Some(status))
}
