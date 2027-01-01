// Codex cumulative input/output and Antigravity transcript rules adapted from
// TokenUsageInsights v1.10.0 (MIT). See THIRD-PARTY-LICENSE.txt.
use chrono::DateTime;
use serde::{Deserialize, Serialize};

#[derive(Default, Deserialize)]
pub struct Usage {
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    total_tokens: Option<i64>,
    cached_input_tokens: Option<i64>,
    reasoning_output_tokens: Option<i64>,
}

impl Usage {
    pub fn cumulative(&self) -> Option<i64> {
        match (self.input_tokens, self.output_tokens) {
            (Some(input), Some(output)) => count(input)?.checked_add(count(output)?),
            _ => self.total_tokens.and_then(count),
        }
    }

    pub fn reported(&self) -> Option<i64> {
        self.total_tokens
            .and_then(count)
            .or_else(|| self.cumulative())
    }

    fn is_explicit_zero(&self) -> bool {
        self.input_tokens == Some(0) && self.output_tokens == Some(0) && self.has_only_zero_fields()
    }

    fn has_only_zero_fields(&self) -> bool {
        [
            self.input_tokens,
            self.output_tokens,
            self.total_tokens,
            self.cached_input_tokens,
            self.reasoning_output_tokens,
        ]
        .into_iter()
        .flatten()
        .all(|value| value == 0)
    }

    fn is_context_fill(&self) -> bool {
        self.input_tokens == Some(0)
            && self.output_tokens == Some(0)
            && self.total_tokens.is_some_and(|total| total > 0)
    }
}

fn count(n: i64) -> Option<i64> {
    (0..=1_000_000_000_000i64).contains(&n).then_some(n)
}

pub fn model_label(value: Option<String>) -> Option<String> {
    value.filter(|name| {
        !name.is_empty()
            && name.len() <= 120
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.:/@".contains(&b))
            && !name.starts_with("sk-")
    })
}

pub fn unix(s: &str) -> Option<i64> {
    Some(DateTime::parse_from_rfc3339(s).ok()?.timestamp())
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct TokenInfo {
    total_token_usage: Option<Usage>,
    last_token_usage: Option<Usage>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Payload {
    #[serde(rename = "type")]
    kind: String,
    id: Option<String>,
    session_id: Option<String>,
    thread_id: Option<String>,
    timestamp: Option<String>,
    forked_from_id: Option<String>,
    response_id: Option<String>,
    model: Option<String>,
    model_version: Option<String>,
    usage: Option<Usage>,
    info: Option<TokenInfo>,
}

#[derive(Deserialize)]
struct Rollout {
    #[serde(rename = "type")]
    kind: String,
    timestamp: String,
    #[serde(default)]
    payload: Payload,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CodexState {
    accounting_version: u8,
    legacy_history: bool,
    session_meta_seen: bool,
    session_owner_uncertain: bool,
    session: String,
    model: Option<String>,
    forked: bool,
    floor: Option<i64>,
    cumulative: Option<i64>,
    last_count: Option<(String, i64)>,
    latest_count_timestamp: Option<String>,
    pending: Vec<(i64, i64)>,
    compacted: bool,
    observed: bool,
    pub partial: bool,
}

pub struct Event {
    pub key: String,
    pub time: Option<i64>,
    pub tokens: i64,
    pub model: Option<String>,
}

impl CodexState {
    pub fn mark_uncertain_prefix(&mut self) {
        self.partial = true;
        // A skipped or damaged prefix may have held the owning metadata.
        self.session_meta_seen = true;
    }

    // Old cursors may have missed an epoch or retained copied parent metadata.
    // Keep indexed events, but do not claim their ownership was recovered.
    pub fn prepare_cursor(&mut self, resumed: bool) -> bool {
        if resumed && self.accounting_version != 2 {
            self.session_meta_seen = true;
            self.session_owner_uncertain = true;
            self.legacy_history = true;
        }
        self.partial |= self.legacy_history;
        self.accounting_version = 2;
        self.legacy_history
    }

    pub fn mark_legacy_history(&mut self) {
        self.legacy_history = true;
        self.partial = true;
    }

    fn later_count(&self, timestamp: &str) -> bool {
        self.latest_count_timestamp.as_ref().is_some_and(|stamp| {
            DateTime::parse_from_rfc3339(stamp)
                .ok()
                .zip(DateTime::parse_from_rfc3339(timestamp).ok())
                .is_some_and(|(old, now)| now > old)
        })
    }

    fn note_count(&mut self, timestamp: &str) {
        if self.latest_count_timestamp.is_none() || self.later_count(timestamp) {
            self.latest_count_timestamp = Some(timestamp.to_owned());
        }
    }

    pub fn consume(&mut self, line: &[u8], fallback: &str) -> Vec<Event> {
        let mut events = Vec::new();
        let row: Rollout = match serde_json::from_slice(line) {
            Ok(row) => row,
            Err(_) => {
                self.mark_uncertain_prefix();
                return events;
            }
        };
        let payload = row.payload;
        let stamp = unix(&row.timestamp);
        if row.kind == "session_meta" {
            // A fork can copy a parent's metadata after its own first record.
            // Only the first parsed metadata identifies this rollout.
            if self.session_meta_seen {
                return events;
            }
            self.session_meta_seen = true;
            self.model = None;
            self.session = payload
                .id
                .filter(|id| !id.is_empty())
                .or(payload.session_id.filter(|id| !id.is_empty()))
                .unwrap_or_default();
            self.partial |= self.session.is_empty();
            self.forked = payload.forked_from_id.is_some_and(|id| !id.is_empty());
            self.floor = payload.timestamp.as_deref().and_then(unix).or(stamp);
            return events;
        }
        if row.kind == "turn_context" {
            self.model = model_label(payload.model);
            return events;
        }
        if row.kind == "compacted" {
            self.model = None;
            self.compacted = true;
            return events;
        }
        let Some(time) = stamp else {
            self.partial = true;
            return events;
        };
        if self.forked && self.floor.is_none() {
            self.partial = true;
            return events;
        }
        let inherited = self.forked && self.floor.is_some_and(|floor| time < floor);
        let session = if self.session.is_empty() {
            fallback
        } else {
            &self.session
        };
        if row.kind == "token_usage_record" {
            // Without an owning metadata record, an explicit thread ID may
            // belong to copied history. Do not attribute it to this rollout.
            if (self.session.is_empty() || self.session_owner_uncertain)
                && payload.thread_id.is_some()
            {
                self.partial = true;
                if self.session.is_empty() {
                    self.session_meta_seen = true;
                }
                return events;
            }
            if inherited
                || payload
                    .thread_id
                    .as_deref()
                    .is_some_and(|id| !self.session.is_empty() && id != self.session)
            {
                return events;
            }
            if let (Some(id), Some(tokens)) = (
                payload.response_id.filter(|id| !id.is_empty()),
                payload.usage.and_then(|usage| usage.reported()),
            ) {
                self.observed = true;
                self.pending
                    .retain(|(stamp, _)| time.saturating_sub(*stamp) <= 30);
                if self.pending.len() == 64 {
                    self.pending.remove(0);
                }
                self.pending.push((time, tokens));
                events.push(Event {
                    key: format!("response:{id}"),
                    time: Some(time),
                    tokens,
                    model: model_label(payload.model_version.or(payload.model))
                        .or_else(|| self.model.clone()),
                });
            } else {
                self.partial = true;
            }
            return events;
        }
        if row.kind != "event_msg" || payload.kind != "token_count" {
            return events;
        }
        let Some(info) = payload.info else {
            return events;
        };
        let current = info.total_token_usage.as_ref().and_then(Usage::cumulative);
        let last = info.last_token_usage.as_ref().and_then(Usage::reported);
        if info
            .total_token_usage
            .as_ref()
            .is_some_and(Usage::is_context_fill)
        {
            return events;
        }
        if inherited {
            self.cumulative = current.or(self.cumulative);
            return events;
        }
        if self
            .last_count
            .as_ref()
            .is_some_and(|(stamp, total)| stamp == &row.timestamp && Some(*total) == current)
        {
            return events;
        }
        let previous = self.cumulative;
        // A complete, explicit zero snapshot starts a new counter epoch.
        // A later nonzero decrease alone is not evidence of a reset. Require
        // chronology at full RFC3339 precision and no contradictory last usage.
        let explicit_reset = previous.is_some_and(|old| old > 0)
            && info
                .total_token_usage
                .as_ref()
                .is_some_and(Usage::is_explicit_zero)
            && info
                .last_token_usage
                .as_ref()
                .is_none_or(|usage| usage.reported() == Some(0) && usage.has_only_zero_fields())
            && self.later_count(&row.timestamp);
        if explicit_reset {
            self.observed = true;
            self.cumulative = Some(0);
            self.last_count = Some((row.timestamp.clone(), 0));
            self.note_count(&row.timestamp);
            // The previously counted response events remain valid, but must
            // not be paired with cumulative increments from the new epoch.
            self.pending.clear();
            self.compacted = false;
            return events;
        }
        let (delta, undated) = match (previous, current) {
            (Some(old), Some(now)) if now >= old => (now - old, 0),
            (Some(old), Some(0)) if old > 0 => {
                // A stale or incomplete zero is not a proven epoch boundary.
                self.partial = true;
                return events;
            }
            (Some(_), Some(now)) if Some(now) == last || self.compacted => {
                (last.filter(|v| *v <= now).unwrap_or(now), 0)
            }
            (Some(_), Some(_)) => {
                // A stale resumed snapshot can look like a reset. Preserve the
                // watermark until the source establishes a new counter epoch.
                self.partial = true;
                return events;
            }
            (None, Some(now)) => {
                let dated = last.map_or(now, |last| now.min(last));
                (dated, if self.forked { 0 } else { now - dated })
            }
            (_, None) => {
                let Some(last) = last else {
                    self.partial = true;
                    return events;
                };
                (last, 0)
            }
        };
        self.observed = true;
        self.cumulative = current.or_else(|| previous.and_then(|old| old.checked_add(delta)));
        self.last_count = current.map(|total| (row.timestamp.clone(), total));
        if delta > 0 {
            self.compacted = false;
            self.pending
                .retain(|(stamp, _)| time.saturating_sub(*stamp) <= 30);
            let paired = self
                .pending
                .iter()
                .rposition(|(stamp, tokens)| *stamp <= time && Some(*tokens) == last)
                .map_or(0, |index| self.pending.remove(index).1);
            let dated = delta
                .min(last.unwrap_or(delta))
                .saturating_sub(paired)
                .max(0);
            let missing = undated + (delta - delta.min(last.unwrap_or(delta)));
            let key = format!("{session}:{}:{}", row.timestamp, current.unwrap_or(-1));
            if dated > 0 {
                events.push(Event {
                    key: key.clone(),
                    time: Some(time),
                    tokens: dated,
                    model: None,
                });
            }
            if missing > 0 {
                self.partial = true;
                events.push(Event {
                    key: format!("{key}:undated"),
                    time: None,
                    tokens: missing,
                    model: None,
                });
            }
        }
        self.note_count(&row.timestamp);
        events
    }

    pub fn observed(&self) -> bool {
        self.observed
    }
}

#[derive(Deserialize)]
struct Transcript {
    #[serde(rename = "type")]
    kind: String,
    status: Option<String>,
    source: Option<String>,
    step_index: Option<i64>,
    model: Option<String>,
    created_at: Option<String>,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    cache_read_tokens: Option<i64>,
    cache_write_tokens: Option<i64>,
    reasoning_tokens: Option<i64>,
    thoughts_tokens: Option<i64>,
    candidate_tokens: Option<i64>,
}

pub struct Step {
    pub index: i64,
    pub time: i64,
    pub tokens: i64,
    pub model: Option<String>,
}

fn agy_total(
    input: i64,
    cache: i64,
    write: i64,
    output: i64,
    thoughts: i64,
    candidate: i64,
) -> Option<i64> {
    let (input, cache, write, output) =
        (count(input)?, count(cache)?, count(write)?, count(output)?);
    // Verified schemas expose combined output and optionally its reasoning and
    // visible components. A mismatch is surfaced as partial rather than guessed.
    if count(thoughts)?.checked_add(count(candidate)?)? > output {
        return None;
    }
    input
        .checked_add(cache)?
        .checked_add(write)?
        .checked_add(output)
}

pub fn transcript(line: &[u8]) -> Result<Option<Step>, ()> {
    let row: Transcript = serde_json::from_slice(line).map_err(|_| ())?;
    if row.kind != "PLANNER_RESPONSE"
        || row
            .source
            .as_deref()
            .is_some_and(|source| source != "MODEL")
        || row
            .status
            .as_deref()
            .is_some_and(|status| status != "DONE" && status != "ERROR")
    {
        return Ok(None);
    }
    if row.input_tokens.is_none() && row.output_tokens.is_none() && row.cache_read_tokens.is_none()
    {
        return if row.status.as_deref() == Some("ERROR") {
            Ok(None)
        } else {
            Err(())
        };
    }
    let time = row.created_at.as_deref().and_then(unix).ok_or(())?;
    let index = row.step_index.filter(|index| *index >= 0).ok_or(())?;
    let tokens = agy_total(
        row.input_tokens.unwrap_or_default(),
        row.cache_read_tokens.unwrap_or_default(),
        row.cache_write_tokens.unwrap_or_default(),
        row.output_tokens.unwrap_or_default(),
        row.reasoning_tokens
            .or(row.thoughts_tokens)
            .unwrap_or_default(),
        row.candidate_tokens.unwrap_or_default(),
    )
    .ok_or(())?;
    Ok(Some(Step {
        index,
        time,
        tokens,
        model: model_label(row.model),
    }))
}

// Protobuf metadata layout from the previous local monitor, checked against
// Antigravity 2.35.2. Skip all unrelated fields without materializing them.
pub fn database_step(index: i64, metadata: &[u8]) -> Option<Step> {
    let mut timestamp = None;
    let mut usage = None;
    walk_wire(metadata, |field, _, bytes| match field {
        1 if !bytes.is_empty() => timestamp = Some(bytes),
        9 if !bytes.is_empty() => usage = Some(bytes),
        _ => (),
    })?;
    let mut time = 0;
    walk_wire(timestamp?, |field, number, bytes| {
        if field == 1 && bytes.is_empty() {
            time = number as i64;
        }
    })?;
    let mut counts = [0; 11];
    let mut has_count = false;
    walk_wire(usage?, |field, number, bytes| {
        if matches!(field, 2 | 3 | 5 | 9 | 10) && bytes.is_empty() {
            if matches!(field, 2 | 3 | 5) {
                has_count = true;
            }
            counts[field] = number as i64;
        }
    })?;
    if !has_count || !(1_577_836_800..=7_258_118_400).contains(&time) {
        return None;
    }
    let tokens = agy_total(counts[2], counts[5], 0, counts[3], counts[9], counts[10])?;
    Some(Step {
        index,
        time,
        tokens,
        model: None,
    })
}

fn varint(buf: &mut &[u8]) -> Option<u64> {
    let mut value = 0;
    for shift in (0..64).step_by(7) {
        let (byte, rest) = buf.split_first()?;
        *buf = rest;
        if shift == 63 && *byte > 1 {
            return None;
        }
        value |= u64::from(byte & 127) << shift;
        if byte & 128 == 0 {
            return Some(value);
        }
    }
    None
}

fn walk_wire<'a>(mut buf: &'a [u8], mut field: impl FnMut(usize, u64, &'a [u8])) -> Option<()> {
    while !buf.is_empty() {
        let tag = varint(&mut buf)?;
        let number = usize::try_from(tag >> 3).ok()?;
        if number == 0 {
            return None;
        }
        match tag & 7 {
            0 => field(number, varint(&mut buf)?, &[]),
            1 => buf = buf.get(8..)?,
            2 => {
                let len = usize::try_from(varint(&mut buf)?).ok()?;
                let (bytes, tail) = buf.split_at_checked(len)?;
                field(number, 0, bytes);
                buf = tail;
            }
            5 => buf = buf.get(4..)?,
            _ => return None,
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn count(stamp: &str, usage: Value, last: Option<Value>) -> Value {
        let mut info = json!({"total_token_usage": usage});
        if let Some(last) = last {
            info["last_token_usage"] = last;
        }
        json!({"type": "event_msg", "timestamp": stamp,
            "payload": {"type": "token_count", "info": info}})
    }

    fn use_count(input: i64, output: i64) -> Value {
        json!({"input_tokens": input, "output_tokens": output,
            "cached_input_tokens": 0, "reasoning_output_tokens": 0})
    }

    fn feed(state: &mut CodexState, value: Value) -> i64 {
        state
            .consume(value.to_string().as_bytes(), "synthetic")
            .iter()
            .map(|event| event.tokens)
            .sum()
    }

    const OLD: &str = "2026-01-01T00:00:00.900Z";
    const RESET: &str = "2026-01-01T00:00:00.950Z";
    const NEW: &str = "2026-01-01T00:00:01.000Z";

    #[test]
    fn explicit_zero_epoch_survives_serde_and_counts_new_total() {
        let mut state = CodexState::default();
        assert!(!state.prepare_cursor(false));
        assert_eq!(
            feed(&mut state, count(OLD, use_count(1000, 100), None)),
            1100
        );
        assert_eq!(feed(&mut state, count(RESET, use_count(0, 0), None)), 0);
        assert!(!state.partial);
        let mut state: CodexState =
            serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
        assert!(!state.prepare_cursor(true));
        assert_eq!(feed(&mut state, count(NEW, use_count(900, 60), None)), 960);
        assert!(!state.partial);
    }

    #[test]
    fn ambiguous_zero_never_lowers_previous_watermark() {
        let cases = [
            ("2026-01-01T00:00:00.100Z", use_count(0, 0), None),
            (
                "2026-01-01T08:00:00.900+08:00",
                use_count(0, 0),
                Some(json!({"total_tokens":0})),
            ),
            (RESET, json!({"total_tokens":0}), None),
            (
                RESET,
                json!({"input_tokens":0,"output_tokens":0,"cached_input_tokens":1}),
                None,
            ),
            (
                RESET,
                json!({"input_tokens":0,"output_tokens":0,"reasoning_output_tokens":1}),
                None,
            ),
            (
                RESET,
                use_count(0, 0),
                Some(json!({"total_tokens":0,"input_tokens":1})),
            ),
            (RESET, use_count(0, 0), Some(json!({"total_tokens":1}))),
            (
                RESET,
                json!({"input_tokens":0,"output_tokens":0,"total_tokens":-1}),
                None,
            ),
            (RESET, use_count(900, 60), None),
        ];
        for (stamp, usage, last) in cases {
            let mut state = CodexState::default();
            assert_eq!(
                feed(&mut state, count(OLD, use_count(1000, 100), None)),
                1100
            );
            assert_eq!(feed(&mut state, count(stamp, usage, last)), 0);
            assert!(state.partial, "{stamp}");
            assert_eq!(
                feed(&mut state, count(NEW, use_count(1100, 100), None)),
                100
            );
        }
    }

    #[test]
    fn out_of_order_equal_nonzero_cannot_move_latest_time_backwards() {
        let mut state = CodexState::default();
        state.prepare_cursor(false);
        assert_eq!(
            feed(&mut state, count(OLD, use_count(1000, 100), None)),
            1100
        );
        assert_eq!(
            feed(
                &mut state,
                count("2026-01-01T00:00:00.100Z", use_count(1000, 100), None)
            ),
            0
        );
        assert_eq!(
            feed(
                &mut state,
                count(
                    "2026-01-01T00:00:00.500Z",
                    use_count(0, 0),
                    Some(json!({"total_tokens":0}))
                )
            ),
            0
        );
        assert!(state.partial);
        assert_eq!(feed(&mut state, count(NEW, use_count(1200, 0), None)), 100);
    }

    #[test]
    fn accepted_last_only_updates_latest_time() {
        let mut state = CodexState::default();
        assert_eq!(
            feed(
                &mut state,
                count("2026-01-01T00:00:00.100Z", use_count(1000, 100), None)
            ),
            1100
        );
        assert_eq!(
            feed(
                &mut state,
                count(OLD, Value::Null, Some(json!({"total_tokens":100})))
            ),
            100
        );
        assert_eq!(
            feed(
                &mut state,
                count("2026-01-01T00:00:00.500Z", use_count(0, 0), None)
            ),
            0
        );
        assert!(state.partial);
        assert_eq!(feed(&mut state, count(NEW, use_count(1250, 0), None)), 50);
    }

    #[test]
    fn reset_does_not_pair_an_old_epoch_response() {
        let mut state = CodexState::default();
        assert_eq!(feed(&mut state, count(OLD, use_count(90, 10), None)), 100);
        assert_eq!(
            feed(
                &mut state,
                json!({"type": "token_usage_record", "timestamp": OLD,
            "payload": {"response_id": "old", "usage": {"total_tokens":100}}})
            ),
            100
        );
        assert_eq!(feed(&mut state, count(RESET, use_count(0, 0), None)), 0);
        assert_eq!(
            feed(
                &mut state,
                count(NEW, use_count(90, 10), Some(json!({"total_tokens":100})))
            ),
            100
        );
        assert!(!state.partial);
    }

    #[test]
    fn old_cursor_is_partial_and_missing_old_time_cannot_prove_reset() {
        let mut state: CodexState = serde_json::from_value(json!({
            "session":"synthetic", "cumulative":1100, "observed":true
        }))
        .unwrap();
        assert!(state.prepare_cursor(true));
        assert!(state.partial);
        let mut state: CodexState =
            serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
        assert!(state.prepare_cursor(true)); // Sticky for another restart.
        assert_eq!(feed(&mut state, count(RESET, use_count(0, 0), None)), 0);
        assert_eq!(feed(&mut state, count(NEW, use_count(1200, 0), None)), 100);
        assert!(state.partial);
    }
}

#[cfg(test)]
mod canonical_meta_tests {
    use super::*;
    use serde_json::{Value, json};

    const BEFORE: &str = "2025-12-31T23:59:59Z";
    const START: &str = "2026-01-01T00:00:00Z";
    const AFTER: &str = "2026-01-01T00:00:02Z";

    fn feed(state: &mut CodexState, row: Value) -> Vec<Event> {
        state.consume(row.to_string().as_bytes(), "fallback")
    }
    fn meta(stamp: &str, payload: Value) -> Value {
        json!({"type":"session_meta","timestamp":stamp,"payload":payload})
    }
    fn response(stamp: &str, owner: &str, id: &str) -> Value {
        json!({"type":"token_usage_record","timestamp":stamp,"payload":{
            "thread_id":owner,"response_id":id,"usage":{"total_tokens":9}}})
    }

    #[test]
    fn first_meta_survives_copied_parent_and_restart() {
        for field in ["id", "session_id"] {
            let mut state = CodexState::default();
            assert!(!state.prepare_cursor(false));
            let mut child = json!({"forked_from_id":"P","timestamp":START});
            child[field] = json!("C");
            assert!(feed(&mut state, meta(START, child)).is_empty());
            let mut state: CodexState =
                serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
            assert!(!state.prepare_cursor(true));
            assert!(
                feed(
                    &mut state,
                    meta(AFTER, json!({"id":"P","timestamp":BEFORE}))
                )
                .is_empty()
            );
            assert!(feed(&mut state, response(AFTER, "P", "parent")).is_empty());
            assert!(feed(&mut state, response(BEFORE, "C", "inherited")).is_empty());
            feed(
                &mut state,
                json!({"type":"turn_context","timestamp":AFTER,"payload":{"model":"child-model"}}),
            );
            assert!(
                feed(
                    &mut state,
                    meta(AFTER, json!({"session_id":"C","timestamp":AFTER}))
                )
                .is_empty()
            );
            let events = feed(&mut state, response(AFTER, "C", "child"));
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].key, "response:child");
            assert_eq!(events[0].tokens, 9);
            assert_eq!(events[0].model.as_deref(), Some("child-model"));
            assert_eq!(state.session, "C");
            assert!(state.forked);
            assert_eq!(state.floor, unix(START));
            assert!(!state.partial);
        }
    }

    #[test]
    fn malformed_first_meta_cannot_bind_a_later_parent() {
        let mut state = CodexState::default();
        state.prepare_cursor(false);
        feed(&mut state, meta(START, json!({"id":""})));
        feed(&mut state, meta(AFTER, json!({"id":"P"})));
        assert!(state.session_meta_seen);
        assert!(state.session.is_empty());
        assert!(state.partial);
    }

    #[test]
    fn old_cursor_cannot_claim_recovered_identity() {
        for version in [0, 1] {
            let mut state: CodexState = serde_json::from_value(json!({
                "accounting_version":version,"session":"P","observed":true,"cumulative":100
            }))
            .unwrap();
            assert!(state.prepare_cursor(true));
            assert!(state.partial);
            assert!(state.session_meta_seen);
            assert!(state.session_owner_uncertain);
            assert!(feed(&mut state, response(AFTER, "P", "parent")).is_empty());
            assert!(feed(&mut state, response(AFTER, "C", "child")).is_empty());
            feed(
                &mut state,
                meta(AFTER, json!({"id":"C","forked_from_id":"P"})),
            );
            assert_eq!(state.session, "P");
            assert_eq!(state.cumulative, Some(100));
            let mut state: CodexState =
                serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
            assert!(state.prepare_cursor(true));
            assert!(state.partial);
        }
    }
    #[test]
    fn damaged_prefix_cannot_bind_copied_parent() {
        let mut state = CodexState::default();
        state.prepare_cursor(false);
        assert!(
            state
                .consume(
                    meta(START, json!({"id":123})).to_string().as_bytes(),
                    "fallback"
                )
                .is_empty()
        );
        feed(&mut state, meta(AFTER, json!({"id":"P"})));
        assert!(feed(&mut state, response(AFTER, "P", "parent")).is_empty());
        assert!(state.session.is_empty());
        assert!(state.partial);
    }

    #[test]
    fn explicit_owner_without_metadata_is_not_attributed() {
        let mut state = CodexState::default();
        state.prepare_cursor(false);
        assert!(feed(&mut state, response(AFTER, "P", "unknown")).is_empty());
        assert!(state.partial);
        feed(
            &mut state,
            meta(START, json!({"id":"C","forked_from_id":"P"})),
        );
        assert!(feed(&mut state, response(AFTER, "C", "child")).is_empty());
        assert!(state.session.is_empty());
        assert!(state.partial);
    }
}
