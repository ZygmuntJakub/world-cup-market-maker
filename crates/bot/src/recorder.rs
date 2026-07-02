/// Records raw SSE events to an NDJSON file for later replay.
///
/// Each line is a JSON object:
///   {"stream":"odds","ts":1750000000,"data":{...raw event...}}
///   {"stream":"scores","ts":1750000000,"data":{...raw event...}}
///
/// Replay reads lines in order and re-emits them, optionally at a faster speed.
use std::io::Write;
use std::sync::{Arc, Mutex};
use serde_json::Value;

#[derive(Clone)]
pub struct Recorder {
    file: Arc<Mutex<std::fs::File>>,
}

impl Recorder {
    pub fn open(path: &str) -> Result<Self, crate::error::BotError> {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        tracing::info!("Recording to {path}");
        Ok(Self { file: Arc::new(Mutex::new(file)) })
    }

    pub fn record(&self, stream: &str, data: &Value) {
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let line = serde_json::json!({
            "stream": stream,
            "ts": ts,
            "data": data,
        });
        if let Ok(mut f) = self.file.lock() {
            let _ = writeln!(f, "{}", line);
        }
    }
}

/// Replay mode: reads NDJSON file and emits (stream_name, raw_json) pairs.
/// speed: 1.0 = real-time, 10.0 = 10× faster, 0.0 = no delay (dump all).
/// Events before `skip_before_ts` are emitted with no delay — a recording
/// starts hours before kickoff with pre-match odds churn, and a demo wants
/// to warm the engine through that instantly, then watch the match paced.
pub async fn replay(
    path: &str,
    speed: f64,
    skip_before_ts: Option<u64>,
    mut on_event: impl FnMut(String, Value),
) -> Result<(), crate::error::BotError> {
    let contents = std::fs::read_to_string(path)?;
    let lines: Vec<&str> = contents.lines().collect();

    let mut prev_ts: Option<u64> = None;

    for line in lines {
        if line.trim().is_empty() { continue; }
        let obj: Value = serde_json::from_str(line)?;
        let stream = obj["stream"].as_str().unwrap_or("unknown").to_string();
        let ts = obj["ts"].as_u64().unwrap_or(0);
        let data = obj["data"].clone();

        // Replay with proportional delays. `ts` is already in milliseconds,
        // so the real gap divided by speed is the delay — no unit conversion.
        let pace = speed > 0.0 && skip_before_ts.is_none_or(|cutoff| ts >= cutoff);
        if pace {
            if let Some(prev) = prev_ts {
                if ts > prev {
                    let real_delay_ms = ((ts - prev) as f64 / speed) as u64;
                    // Cap at 5s max delay so replay doesn't take forever between events
                    let capped = real_delay_ms.min(5_000);
                    tokio::time::sleep(std::time::Duration::from_millis(capped)).await;
                }
            }
        }
        prev_ts = Some(ts);
        on_event(stream, data);
    }
    Ok(())
}

/// Timestamp of the recording's first in-play event — the first scores-stream
/// event, or the first odds event with `InRunning: true`, whichever comes
/// first. `None` if the recording never reaches kickoff.
pub fn find_kickoff_ts(path: &str) -> Result<Option<u64>, crate::error::BotError> {
    let contents = std::fs::read_to_string(path)?;
    for line in contents.lines() {
        if line.trim().is_empty() { continue; }
        let Ok(obj) = serde_json::from_str::<Value>(line) else { continue };
        let in_play = match obj["stream"].as_str() {
            Some("scores") => true,
            Some("odds") => obj["data"]["InRunning"].as_bool() == Some(true),
            _ => false,
        };
        if in_play {
            return Ok(obj["ts"].as_u64());
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_recorder_writes_valid_ndjson() {
        let path = "/tmp/test_recorder.ndjson";
        let recorder = Recorder::open(path).unwrap();
        let data = serde_json::json!({"fixtureId": "test", "ts": 12345});
        recorder.record("odds", &data);
        recorder.record("scores", &data);

        let contents = std::fs::read_to_string(path).unwrap();
        let lines: Vec<&str> = contents.lines().collect();
        assert_eq!(lines.len(), 2);

        let first: Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(first["stream"], "odds");
        assert_eq!(first["data"]["fixtureId"], "test");

        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn test_replay_emits_events_in_order() {
        let path = "/tmp/test_replay.ndjson";
        // Write two events with same timestamp (no delay)
        std::fs::write(
            path,
            "{\"stream\":\"odds\",\"ts\":100,\"data\":{\"n\":1}}\n\
             {\"stream\":\"scores\",\"ts\":100,\"data\":{\"n\":2}}\n",
        ).unwrap();

        let mut received = vec![];
        replay(path, 0.0, None, |stream, data| {
            received.push((stream, data["n"].as_u64().unwrap()));
        }).await.unwrap();

        assert_eq!(received.len(), 2);
        assert_eq!(received[0], ("odds".to_string(), 1));
        assert_eq!(received[1], ("scores".to_string(), 2));

        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn test_find_kickoff_ts() {
        let path = "/tmp/test_find_kickoff.ndjson";
        std::fs::write(
            path,
            "{\"stream\":\"odds\",\"ts\":100,\"data\":{\"InRunning\":false}}\n\
             {\"stream\":\"odds\",\"ts\":200,\"data\":{\"InRunning\":false}}\n\
             {\"stream\":\"odds\",\"ts\":300,\"data\":{\"InRunning\":true}}\n\
             {\"stream\":\"scores\",\"ts\":400,\"data\":{}}\n",
        ).unwrap();
        assert_eq!(find_kickoff_ts(path).unwrap(), Some(300));
        std::fs::remove_file(path).unwrap();

        let path2 = "/tmp/test_find_kickoff_none.ndjson";
        std::fs::write(path2, "{\"stream\":\"odds\",\"ts\":100,\"data\":{\"InRunning\":false}}\n").unwrap();
        assert_eq!(find_kickoff_ts(path2).unwrap(), None);
        std::fs::remove_file(path2).unwrap();
    }
}
