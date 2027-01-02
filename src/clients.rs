// These adapters persist only identity, model, timestamp and token totals.
use crate::formats::{Event, model_label, unix};
use serde::Deserialize;

#[derive(Deserialize)]
struct ClaudeLine {
    #[serde(rename = "type")]
    kind: Option<String>,
    timestamp: Option<String>,
    message: Option<ClaudeMessage>,
}

#[derive(Deserialize)]
struct ClaudeMessage {
    id: Option<String>,
    model: Option<String>,
    usage: Option<ClaudeUsage>,
}

#[derive(Deserialize)]
struct ClaudeUsage {
    input_tokens: i64,
    output_tokens: i64,
    #[serde(default)]
    cache_read_input_tokens: i64,
    #[serde(default)]
    cache_creation_input_tokens: i64,
}

fn safe_total(parts: &[i64]) -> Option<i64> {
    parts.iter().try_fold(0i64, |sum, &n| {
        (0..=1_000_000_000_000).contains(&n).then(|| sum + n)
    })
}

fn id(value: Option<String>) -> Option<String> {
    value.filter(|id| {
        !id.is_empty()
            && id.len() <= 160
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
    })
}

pub fn claude(line: &[u8]) -> Result<Option<Event>, ()> {
    let row: ClaudeLine = serde_json::from_slice(line).map_err(|_| ())?;
    if row.kind.as_deref() != Some("assistant") {
        return Ok(None);
    }
    let Some(message) = row.message else {
        return Ok(None);
    };
    let Some(usage) = message.usage else {
        return Ok(None);
    };
    if message.model.as_deref() == Some("<synthetic>") {
        return Ok(None);
    }
    let key = id(message.id).ok_or(())?;
    let tokens = safe_total(&[
        usage.input_tokens,
        usage.output_tokens,
        usage.cache_read_input_tokens,
        usage.cache_creation_input_tokens,
    ])
    .ok_or(())?;
    let time = row.timestamp.as_deref().and_then(unix).ok_or(())?;
    Ok(Some(Event {
        key,
        time: Some(time),
        tokens,
        model: model_label(message.model),
    }))
}

#[derive(Deserialize)]
struct GeminiTokens {
    total: i64,
}
#[derive(Deserialize)]
struct GeminiMessage {
    #[serde(rename = "type")]
    kind: Option<String>,
    id: Option<String>,
    model: Option<String>,
    timestamp: Option<String>,
    tokens: Option<GeminiTokens>,
}
#[derive(Deserialize)]
struct GeminiSession {
    messages: Vec<GeminiMessage>,
}

fn gemini(row: GeminiMessage) -> Result<Option<Event>, ()> {
    if row.kind.as_deref() != Some("gemini") {
        return Ok(None);
    }
    let Some(usage) = row.tokens else {
        return Ok(None);
    };
    let key = id(row.id).ok_or(())?;
    let time = row.timestamp.as_deref().and_then(unix).ok_or(())?;
    let tokens = safe_total(&[usage.total]).ok_or(())?;
    Ok(Some(Event {
        key,
        time: Some(time),
        tokens,
        model: model_label(row.model),
    }))
}

// Gemini CLI JSONL may contain a full message, a header with messages, or a
// legacy $set checkpoint. Checkpoints are observations of already consumed
// usage, not new requests. The collector deduplicates by stable message ID.
#[derive(Deserialize)]
struct GeminiLog {
    #[serde(rename = "type")]
    kind: Option<String>,
    id: Option<String>,
    model: Option<String>,
    timestamp: Option<String>,
    tokens: Option<GeminiTokens>,
    messages: Option<Vec<GeminiMessage>>,
    #[serde(rename = "$set")]
    set: Option<GeminiSet>,
}
#[derive(Deserialize)]
struct GeminiSet {
    messages: Option<Vec<GeminiMessage>>,
}

pub fn gemini_line(line: &[u8]) -> Result<Vec<Result<Event, ()>>, ()> {
    let log: GeminiLog = serde_json::from_slice(line).map_err(|_| ())?;
    if let Some(rows) = log.set.and_then(|set| set.messages).or(log.messages) {
        return Ok(rows
            .into_iter()
            .filter_map(|row| gemini(row).transpose())
            .collect());
    }
    let row = GeminiMessage {
        kind: log.kind,
        id: log.id,
        model: log.model,
        timestamp: log.timestamp,
        tokens: log.tokens,
    };
    Ok(gemini(row).transpose().into_iter().collect())
}

pub fn gemini_session(reader: impl std::io::Read) -> Result<Vec<Result<Event, ()>>, ()> {
    let doc: GeminiSession = serde_json::from_reader(reader).map_err(|_| ())?;
    Ok(doc
        .messages
        .into_iter()
        .filter_map(|row| gemini(row).transpose())
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_creation_and_reads_are_counted_once_in_claude() {
        let event = claude(br#"{"type":"assistant","timestamp":"2026-12-01T00:00:00Z","message":{"id":"msg_1","model":"claude-test","usage":{"input_tokens":5,"output_tokens":8,"cache_read_input_tokens":100,"cache_creation_input_tokens":23}}}"#).unwrap().unwrap();
        assert_eq!(event.tokens, 136);
        assert_eq!(event.model.as_deref(), Some("claude-test"));
    }

    #[test]
    fn gemini_totals_already_include_cached_prompt_tokens() {
        let session = br#"{"messages":[{"id":"a","type":"user"},{"id":"b","type":"gemini","timestamp":"2026-12-02T00:00:00Z","tokens":{"input":40,"cached":30,"thoughts":10,"output":20,"total":70}}]}"#;
        let mut events = gemini_session(&session[..]).unwrap().into_iter();
        let event = events.next().unwrap().unwrap();
        assert_eq!(event.tokens, 70);
        assert!(event.model.is_none());
        assert!(events.next().is_none());
    }
}
