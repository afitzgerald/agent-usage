use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Local, NaiveDate, Utc};
use memchr::memmem;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use walkdir::WalkDir;

use crate::snapshot::{Counts, Day, ModelUsage, Timestamp, Tokens};

const VERSION: u32 = 1;
const WINDOW_DAYS: i32 = 30;
type Totals = BTreeMap<i32, HashMap<String, Counts>>;

struct Window {
    now: DateTime<Utc>,
    newest: i32,
    oldest: i32,
    offset: i32,
}

impl Window {
    fn new(now: DateTime<Utc>) -> Self {
        let offset = now.with_timezone(&Local).offset().local_minus_utc() / 60;
        let newest = epoch_day(now, offset);
        Self {
            now,
            newest,
            oldest: newest - WINDOW_DAYS + 1,
            offset,
        }
    }

    fn day(&self, timestamp: Option<&str>) -> Option<i32> {
        let date = DateTime::parse_from_rfc3339(timestamp?).ok()?;
        let day = epoch_day(date.with_timezone(&Utc), self.offset);
        (self.oldest..=self.newest).contains(&day).then_some(day)
    }

    fn tokens(&self, totals: &Totals) -> Tokens {
        let mut by_day = BTreeMap::<i32, Counts>::new();
        let mut by_model = HashMap::<String, Counts>::new();
        for (&day, models) in totals.range(self.oldest..=self.newest) {
            for (model, counts) in models {
                by_day.entry(day).or_default().add(*counts);
                by_model.entry(model.clone()).or_default().add(*counts);
            }
        }
        let days = if by_day.is_empty() {
            vec![]
        } else {
            (self.oldest..=self.newest)
                .map(|day| Day {
                    day: NaiveDate::from_epoch_days(day).unwrap().to_string(),
                    usage: by_day.get(&day).copied().unwrap_or_default(),
                })
                .collect()
        };
        let mut models: Vec<_> = by_model
            .into_iter()
            .map(|(model, usage)| ModelUsage { model, usage })
            .collect();
        models.sort_by(|a, b| {
            (Reverse(a.usage.input_output()), &a.model)
                .cmp(&(Reverse(b.usage.input_output()), &b.model))
        });
        Tokens {
            updated_at: Timestamp(self.now),
            window_days: WINDOW_DAYS,
            days,
            models,
        }
    }
}

fn epoch_day(date: DateTime<Utc>, offset_minutes: i32) -> i32 {
    (date.timestamp() + i64::from(offset_minutes) * 60).div_euclid(86_400) as i32
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeState {
    version: u32,
    offset_minutes: i32,
    root: Option<String>,
    files: HashMap<String, Mark>,
    seen: HashMap<String, i32>,
    totals: Totals,
}

pub fn claude(
    previous: Option<ClaudeState>,
    home: &Path,
    now: DateTime<Utc>,
) -> (Tokens, ClaudeState) {
    let window = Window::new(now);
    let root = home.join("projects");
    let root_name = root.to_string_lossy().into_owned();
    let mut state = previous
        .filter(|old| {
            old.version == VERSION
                && old.offset_minutes == window.offset
                && same_root(&old.root, &root_name, &root, ".claude/projects")
        })
        .unwrap_or_else(|| ClaudeState {
            version: VERSION,
            offset_minutes: window.offset,
            root: None,
            files: HashMap::new(),
            seen: HashMap::new(),
            totals: BTreeMap::new(),
        });
    state.root = Some(root_name);
    let mut files = HashMap::new();
    let usage_field = memmem::Finder::new(b"\"usage\"");
    for path in recent_logs(&root, now) {
        let key = path.to_string_lossy().into_owned();
        let known = state.files.remove(&key);
        let mark = match Tail::open(&path, known) {
            Ok((tail, _)) => Some(tail.for_each(|line| {
                if usage_field.find(line).is_some()
                    && let Ok(record) = serde_json::from_slice::<ClaudeRecord>(line)
                {
                    count_claude(&mut state, &window, record);
                }
            })),
            Err(_) => known,
        };
        if let Some(mark) = mark {
            files.insert(key, mark);
        }
    }
    state.files = files;
    state.seen.retain(|_, day| *day >= window.oldest);
    state.totals.retain(|day, _| *day >= window.oldest);
    (window.tokens(&state.totals), state)
}

/// Only the fields counted. Serde skips the rest, including message content,
/// without building it.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeRecord {
    timestamp: Option<String>,
    request_id: Option<String>,
    message: Option<ClaudeMessage>,
}

#[derive(Deserialize)]
struct ClaudeMessage {
    id: Option<String>,
    model: Option<String>,
    usage: Option<serde_json::Map<String, Value>>,
}

fn count_claude(state: &mut ClaudeState, window: &Window, record: ClaudeRecord) {
    let Some(message) = record.message else {
        return;
    };
    let Some(model) = message.model.as_deref().filter(|m| *m != "<synthetic>") else {
        return;
    };
    let Some(usage) = message.usage else {
        return;
    };
    let Some(day) = window.day(record.timestamp.as_deref()) else {
        return;
    };
    if let Some(id) = record.request_id.or(message.id) {
        if state.seen.contains_key(&id) {
            return;
        }
        state.seen.insert(id, day);
    }

    let count = |key| usage.get(key).and_then(Value::as_i64).unwrap_or_default();
    let cache_write = match usage.get("cache_creation").and_then(Value::as_object) {
        Some(split) => {
            let read = |key| split.get(key).and_then(Value::as_i64).unwrap_or_default();
            read("ephemeral_5m_input_tokens").saturating_add(read("ephemeral_1h_input_tokens"))
        }
        None => count("cache_creation_input_tokens"),
    };
    add(
        &mut state.totals,
        day,
        model,
        Counts {
            input: count("input_tokens"),
            output: count("output_tokens"),
            cache_write,
            cache_read: count("cache_read_input_tokens"),
            requests: 1,
        },
    );
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexState {
    version: u32,
    offset_minutes: i32,
    root: Option<String>,
    files: HashMap<String, Rollout>,
}

#[derive(Deserialize, Serialize)]
struct Rollout {
    mark: Mark,
    previous: HashMap<String, i64>,
    model: String,
    forked: bool,
    usage: Totals,
}

pub fn codex(
    previous: Option<CodexState>,
    root: &Path,
    now: DateTime<Utc>,
) -> (Tokens, CodexState) {
    let window = Window::new(now);
    let root_name = root.to_string_lossy().into_owned();
    let mut old = previous
        .filter(|old| {
            old.version == VERSION
                && old.offset_minutes == window.offset
                && same_root(&old.root, &root_name, root, ".codex")
        })
        .map(|old| old.files)
        .unwrap_or_default();
    let mut state = CodexState {
        version: VERSION,
        offset_minutes: window.offset,
        root: Some(root_name),
        files: HashMap::new(),
    };
    let mut totals = Totals::new();
    // Most rollout lines are large response items. Parse only the three
    // record types counted.
    let kinds = [
        b"\"token_count\"".as_slice(),
        b"\"turn_context\"",
        b"\"session_meta\"",
    ]
    .map(memmem::Finder::new);
    for folder in ["sessions", "archived_sessions"] {
        for path in recent_logs(&root.join(folder), now) {
            // A rollout can be copied to the archive before the original is removed.
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if state.files.contains_key(&name) {
                continue;
            }
            let known = old.remove(&name);
            let rollout = match Tail::open(&path, known.as_ref().map(|item| item.mark)) {
                Ok((tail, fresh)) => {
                    let mut rollout = known.filter(|_| !fresh).unwrap_or_else(|| Rollout {
                        mark: tail.mark,
                        previous: HashMap::new(),
                        model: "Unknown".to_owned(),
                        forked: false,
                        usage: Totals::new(),
                    });
                    rollout.mark = tail.for_each(|line| {
                        if kinds.iter().any(|kind| kind.find(line).is_some())
                            && let Ok(record) = serde_json::from_slice(line)
                        {
                            count_codex(&mut rollout, &window, record);
                        }
                    });
                    Some(rollout)
                }
                Err(_) => known,
            };
            if let Some(mut rollout) = rollout {
                rollout.usage.retain(|day, _| *day >= window.oldest);
                for (&day, models) in &rollout.usage {
                    for (model, counts) in models {
                        add(&mut totals, day, model, *counts);
                    }
                }
                state.files.insert(name, rollout);
            }
        }
    }
    (window.tokens(&totals), state)
}

fn count_codex(rollout: &mut Rollout, window: &Window, record: Value) {
    let payload = &record["payload"];
    match record["type"].as_str() {
        Some("session_meta") => rollout.forked = payload.get("forked_from_id").is_some(),
        Some("turn_context") => {
            if let Some(model) = payload["model"].as_str() {
                rollout.model = model.to_owned();
            }
        }
        _ => {}
    }
    if payload["type"].as_str() != Some("token_count") {
        return;
    }
    let Ok(total) = HashMap::<String, i64>::deserialize(&payload["info"]["total_token_usage"])
    else {
        return;
    };
    let delta = |key: &str| {
        total
            .get(key)
            .copied()
            .unwrap_or_default()
            .saturating_sub(rollout.previous.get(key).copied().unwrap_or_default())
            .max(0)
    };
    let input = delta("input_tokens");
    let cache = delta("cached_input_tokens");
    let output = delta("output_tokens");
    let inherited = rollout.previous.is_empty() && rollout.forked;
    rollout.previous = total;
    if inherited || (input == 0 && cache == 0 && output == 0) {
        return;
    }
    if let Some(day) = window.day(record["timestamp"].as_str()) {
        let cached = input.min(cache);
        add(
            &mut rollout.usage,
            day,
            &rollout.model,
            Counts {
                input: input - cached,
                output,
                cache_read: cached,
                requests: 1,
                ..Counts::default()
            },
        );
    }
}

fn add(totals: &mut Totals, day: i32, model: &str, counts: Counts) {
    totals
        .entry(day)
        .or_default()
        .entry(model.to_owned())
        .or_default()
        .add(counts);
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AntigravityState {
    version: u32,
    offset_minutes: i32,
    root: Option<String>,
    files: HashMap<String, Mark>,
    seen: HashMap<String, i32>,
    totals: Totals,
}

pub fn antigravity(
    previous: Option<AntigravityState>,
    home: &Path,
    now: DateTime<Utc>,
) -> (Tokens, AntigravityState) {
    let window = Window::new(now);
    let root_name = home.to_string_lossy().into_owned();
    let mut state = previous
        .filter(|old| {
            old.version == VERSION
                && old.offset_minutes == window.offset
                && same_root(&old.root, &root_name, home, ".gemini")
        })
        .unwrap_or_else(|| AntigravityState {
            version: VERSION,
            offset_minutes: window.offset,
            root: None,
            files: HashMap::new(),
            seen: HashMap::new(),
            totals: BTreeMap::new(),
        });
    state.root = Some(root_name);
    let mut files = HashMap::new();
    let planner = memmem::Finder::new(b"\"PLANNER_RESPONSE\"");
    for (conversation_id, path) in recent_antigravity_logs(home, now) {
        let key = path.to_string_lossy().into_owned();
        let known = state.files.remove(&key);
        let mark = match Tail::open(&path, known) {
            Ok((tail, _)) => Some(tail.for_each(|line| {
                if planner.find(line).is_some()
                    && let Ok(record) = serde_json::from_slice::<AntigravityRecord>(line)
                {
                    count_antigravity(&mut state, &window, &conversation_id, record);
                }
            })),
            Err(_) => known,
        };
        if let Some(mark) = mark {
            files.insert(key, mark);
        }
    }
    state.files = files;
    state.seen.retain(|_, day| *day >= window.oldest);
    state.totals.retain(|day, _| *day >= window.oldest);
    (window.tokens(&state.totals), state)
}

#[derive(Deserialize)]
struct AntigravityRecord {
    #[serde(rename = "type")]
    kind: Option<String>,
    step_index: Option<i64>,
    created_at: Option<String>,
    model: Option<String>,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    cache_read_tokens: Option<i64>,
    cache_write_tokens: Option<i64>,
}

fn count_antigravity(
    state: &mut AntigravityState,
    window: &Window,
    conversation_id: &str,
    record: AntigravityRecord,
) {
    if record.kind.as_deref() != Some("PLANNER_RESPONSE") {
        return;
    }
    let Some(model) = record.model.as_deref().filter(|m| !m.is_empty()) else {
        return;
    };
    let Some(day) = window.day(record.created_at.as_deref()) else {
        return;
    };
    let has_tokens = record.input_tokens.is_some()
        || record.output_tokens.is_some()
        || record.cache_read_tokens.is_some()
        || record.cache_write_tokens.is_some();
    if !has_tokens {
        return;
    }
    let input = record.input_tokens.unwrap_or_default().max(0);
    let output = record.output_tokens.unwrap_or_default().max(0);
    let cache_read = record.cache_read_tokens.unwrap_or_default().max(0);
    let cache_write = record.cache_write_tokens.unwrap_or_default().max(0);
    if input == 0 && output == 0 && cache_read == 0 && cache_write == 0 {
        return;
    }
    if let Some(step) = record.step_index {
        let id = format!("{conversation_id}:{step}");
        if state.seen.contains_key(&id) {
            return;
        }
        state.seen.insert(id, day);
    }
    add(
        &mut state.totals,
        day,
        model,
        Counts {
            input,
            output,
            cache_write,
            cache_read,
            requests: 1,
        },
    );
}

fn recent_antigravity_logs(root: &Path, now: DateTime<Utc>) -> Vec<(String, PathBuf)> {
    let cutoff = SystemTime::from(now) - Duration::from_secs(35 * 86_400);
    let mut results = Vec::new();
    for relative in [
        "antigravity-cli/brain",
        "antigravity/brain",
        "antigravity-ide/brain",
        "brain",
    ] {
        let brain = root.join(relative);
        let Ok(entries) = fs::read_dir(&brain) else {
            continue;
        };
        let mut conversations: Vec<_> = entries.filter_map(Result::ok).collect();
        conversations.sort_by_key(|entry| entry.file_name());
        for entry in conversations {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if !file_type.is_dir() {
                continue;
            }
            let transcript = entry.path().join(".system_generated/logs/transcript.jsonl");
            let is_recent = fs::metadata(&transcript)
                .ok()
                .filter(|meta| meta.is_file())
                .and_then(|meta| meta.modified().ok())
                .is_some_and(|modified| modified >= cutoff);
            if is_recent {
                let id = entry.file_name().to_string_lossy().into_owned();
                results.push((id, transcript));
            }
        }
    }
    results
}

fn same_root(recorded: &Option<String>, name: &str, root: &Path, legacy: &str) -> bool {
    match recorded {
        Some(recorded) => recorded == name,
        // Swift caches don't record the root. Only reuse them for the default tree.
        None => dirs::home_dir().is_some_and(|home| root == home.join(legacy)),
    }
}

fn recent_logs(root: &Path, now: DateTime<Utc>) -> impl Iterator<Item = PathBuf> {
    let cutoff = SystemTime::from(now) - Duration::from_secs(35 * 86_400);
    WalkDir::new(root)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|entry| {
            entry.depth() == 0 || !entry.file_name().as_encoded_bytes().starts_with(b".")
        })
        .filter_map(Result::ok)
        .filter(move |entry| {
            entry.file_type().is_file()
                && entry.path().extension().is_some_and(|ext| ext == "jsonl")
                && entry
                    .metadata()
                    .ok()
                    .and_then(|meta| meta.modified().ok())
                    .is_some_and(|modified| modified >= cutoff)
        })
        .map(|entry| entry.into_path())
}

#[derive(Clone, Copy, Deserialize, Serialize)]
struct Mark {
    inode: u64,
    offset: u64,
    // Swift marks only stored the inode. Add the device when we next open the file.
    device: Option<u64>,
}

struct Tail {
    mark: Mark,
    reader: BufReader<io::Take<File>>,
}

impl Tail {
    fn open(path: &Path, previous: Option<Mark>) -> io::Result<(Self, bool)> {
        let mut file = File::open(path)?;
        let metadata = file.metadata()?;
        let size = metadata.len();
        let inode = metadata.ino();
        let device = metadata.dev();
        let resume = previous.filter(|mark| {
            mark.inode == inode
                && mark.device.is_none_or(|old| old == device)
                && mark.offset <= size
        });
        let offset = resume.map_or(0, |mark| mark.offset);
        file.seek(SeekFrom::Start(offset))?;
        Ok((
            Self {
                mark: Mark {
                    inode,
                    offset,
                    device: Some(device),
                },
                reader: BufReader::new(file.take(size - offset)),
            },
            resume.is_none(),
        ))
    }

    fn for_each(mut self, mut visit: impl FnMut(&[u8])) -> Mark {
        let mut line = Vec::new();
        loop {
            line.clear();
            // Commit the offset only after a whole line. A partial write (or
            // read error) is retried from the last successful offset next run.
            let Ok(length) = self.reader.read_until(b'\n', &mut line) else {
                break;
            };
            if length == 0
                || (!line.ends_with(b"\n") && serde_json::from_slice::<Value>(&line).is_err())
            {
                break;
            }
            visit(&line);
            self.mark.offset += length as u64;
        }
        self.mark
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn buckets_by_local_day_around_midnight() {
        // 2026-09-30 00:30 UTC is day 20_726.
        let instant = DateTime::parse_from_rfc3339("2026-09-30T00:30:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(epoch_day(instant, 0), 20_726);
        // Still the evening of the 29th in the Americas.
        assert_eq!(epoch_day(instant, -7 * 60), 20_725);
        assert_eq!(epoch_day(instant, 9 * 60), 20_726);
        // 23:45 UTC on the 29th is already the 30th in India.
        let late = instant - chrono::TimeDelta::minutes(45);
        assert_eq!(epoch_day(late, 0), 20_725);
        assert_eq!(epoch_day(late, 5 * 60 + 30), 20_726);

        let window = Window {
            now: instant,
            newest: 20_725,
            oldest: 20_725 - WINDOW_DAYS + 1,
            offset: -7 * 60,
        };
        // Offsets in the record are honoured; the bucket uses the window's zone.
        assert_eq!(window.day(Some("2026-09-29T23:30:00-01:00")), Some(20_725));
        assert_eq!(window.day(Some("2026-09-30T07:00:00Z")), None);
        assert_eq!(window.day(Some("2026-08-31T06:59:59Z")), None);
        assert_eq!(window.day(Some("2026-08-31T07:00:00Z")), Some(20_725 - 29));
        assert_eq!(window.day(Some("not a date")), None);
    }

    #[test]
    fn resumes_from_a_swift_scan_mark() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("session.jsonl");
        std::fs::write(&path, b"{}\n{\"new\":true}\n").unwrap();
        let inode = std::fs::metadata(&path).unwrap().ino();
        let swift_state = json!({
            "version": 1, "offsetMinutes": 0,
            "files": {"session.jsonl": {"inode": inode, "offset": 3}},
            "seen": {"request": 20700},
            "totals": {"20700": {"model": {
                "input": 2, "output": 3, "cacheWrite": 4, "cacheRead": 5, "requests": 1
            }}}
        });
        let state: ClaudeState = serde_json::from_value(swift_state).unwrap();
        assert_eq!(state.totals[&20_700]["model"].input_output(), 5);
        let (tail, fresh) = Tail::open(&path, Some(state.files["session.jsonl"])).unwrap();
        assert!(!fresh);
        let mut rows = Vec::new();
        let mark = tail.for_each(|line| rows.push(line.to_vec()));
        assert_eq!(rows, [b"{\"new\":true}\n".to_vec()]);
        assert!(mark.device.is_some());
        assert_eq!(mark.offset, 16);
    }

    #[test]
    fn scans_antigravity_transcripts_incrementally_and_deduplicates() {
        let temp = tempfile::tempdir().unwrap();
        let logs = temp
            .path()
            .join("antigravity-cli/brain/conv-1/.system_generated/logs");
        fs::create_dir_all(&logs).unwrap();
        let now = Utc::now();
        let ts = now.to_rfc3339();
        let step1 = json!({
            "step_index": 1,
            "type": "PLANNER_RESPONSE",
            "created_at": ts,
            "model": "gemini-4-neon-high",
            "input_tokens": 1000,
            "cache_read_tokens": 4000,
            "output_tokens": 250
        });
        let legacy = json!({
            "step_index": 2,
            "type": "PLANNER_RESPONSE",
            "created_at": ts,
            "content": "older record without tokens"
        });
        let transcript = logs.join("transcript.jsonl");
        fs::write(&transcript, format!("{step1}\n{legacy}\n")).unwrap();
        // `transcript_full.jsonl` must not be scanned (would double-count).
        fs::write(logs.join("transcript_full.jsonl"), format!("{step1}\n")).unwrap();

        let (first, state) = antigravity(None, temp.path(), now);
        assert_eq!(first.models.len(), 1);
        assert_eq!(first.models[0].model, "gemini-4-neon-high");
        assert_eq!(
            first.models[0].usage,
            Counts {
                input: 1000,
                output: 250,
                cache_write: 0,
                cache_read: 4000,
                requests: 1,
            }
        );

        // Append a new step incrementally.
        let step3 = json!({
            "step_index": 3,
            "type": "PLANNER_RESPONSE",
            "created_at": ts,
            "model": "gemini-4-neon-high",
            "input_tokens": 200,
            "cache_read_tokens": 5000,
            "output_tokens": 50
        });
        fs::write(&transcript, format!("{step1}\n{legacy}\n{step3}\n")).unwrap();
        let (second, state) = antigravity(Some(state), temp.path(), now);
        assert_eq!(
            second.models[0].usage,
            Counts {
                input: 1200,
                output: 300,
                cache_write: 0,
                cache_read: 9000,
                requests: 2,
            }
        );

        // Replace the file (new inode, e.g. compaction) replaying steps 1 & 3
        // plus a new step 4; previously seen steps must not be double-counted.
        let step4 = json!({
            "step_index": 4,
            "type": "PLANNER_RESPONSE",
            "created_at": ts,
            "model": "gemini-4-neon-high",
            "input_tokens": 100,
            "cache_read_tokens": 5200,
            "output_tokens": 25
        });
        let mut replacement = tempfile::NamedTempFile::new_in(&logs).unwrap();
        use std::io::Write;
        write!(replacement, "{step1}\n{step3}\n{step4}\n").unwrap();
        replacement.persist(&transcript).unwrap();
        let (third, _) = antigravity(Some(state), temp.path(), now);
        assert_eq!(
            third.models[0].usage,
            Counts {
                input: 1300,
                output: 325,
                cache_write: 0,
                cache_read: 14200,
                requests: 3,
            }
        );
    }
}
