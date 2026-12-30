//! Metrics for the conversations listed by Antigravity Desktop.
use anyhow::Result;
use rusqlite::{params, Connection};
use serde::Deserialize;
use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::Path,
    sync::{atomic::Ordering, Arc},
    thread,
    time::{Duration, Instant, SystemTime},
};

const MAX_GEN_METADATA_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Presentation {
    pub total_tokens: Option<u64>,
    pub model_seconds: Option<f64>,
    pub disk_bytes: Option<u64>,
    pub output: Option<u64>,
    pub live_rate: Option<f64>,
    pub latest_tps: Option<f64>,
    pub average_tps: Option<f64>,
    pub ttft_ms: Option<f64>,
    pub run_sample_tps: Option<f64>,
    pub run_average_tps: Option<f64>,
    pub previous_run_tps: Option<f64>,
}
impl Presentation {
    pub fn rates(&self, state: &str) -> (Option<f64>, Option<f64>) {
        match state {
            "Busy" => (self.live_rate.or(self.run_sample_tps), self.previous_run_tps),
            "Waiting" => (None, self.previous_run_tps),
            _ => (None, self.run_average_tps.or(self.latest_tps)),
        }
    }

    pub fn speed_label(&self) -> String {
        self.live_rate
            .or(self.latest_tps)
            .filter(|rate| rate.is_finite() && *rate > 0.0)
            .map(|rate| format!("{rate:.1} t/s"))
            .unwrap_or_default()
    }

    pub fn speed_tooltip(&self, zh: bool) -> String {
        if self.live_rate.is_some() {
            return if zh {
                "实时输出词元/秒".into()
            } else {
                "Live output tokens/sec".into()
            };
        }
        let mut lines = vec![if zh {
            "最近一次模型调用输出速率".to_owned()
        } else {
            "Latest model call output speed".to_owned()
        }];
        if let Some(avg) = self.average_tps.filter(|v| v.is_finite() && *v > 0.0) {
            lines.push(if zh {
                format!("会话平均: {avg:.1} t/s")
            } else {
                format!("Session avg: {avg:.1} t/s")
            });
        }
        if let Some(ttft) = self.ttft_ms.filter(|v| v.is_finite() && *v > 0.0) {
            let formatted = if ttft >= 1000.0 {
                format!("{:.2} s", ttft / 1000.0)
            } else {
                format!("{ttft:.0} ms")
            };
            lines.push(if zh {
                format!("首字延迟: {formatted}")
            } else {
                format!("TTFT: {formatted}")
            });
        }
        lines.join("\n")
    }
}

#[derive(Deserialize)]
struct Step<'a> {
    #[serde(rename = "type", borrow)]
    kind: &'a str,
    #[serde(default, borrow)]
    source: &'a str,
    #[serde(default, borrow)]
    status: &'a str,
    step_index: u64,
    output_tokens: Option<u64>,
    input_tokens: Option<u64>,
    cache_read_tokens: Option<u64>,
    cache_write_tokens: Option<u64>,
}
impl Step<'_> {
    fn model_step(&self) -> bool {
        self.kind == "PLANNER_RESPONSE" && self.source == "MODEL"
    }
}

#[derive(Default)]
struct Sample {
    view: Presentation,
    streaming: Option<(u64, u64)>,
}

fn summarize(tail: &[u8], incomplete_first_line: bool) -> Sample {
    let steps: Vec<Step<'_>> = tail.split(|&byte| byte == b'\n').skip(usize::from(incomplete_first_line))
        .filter_map(|line| serde_json::from_slice(line).ok()).collect();
    let output = steps.iter().rev().find(|step| step.model_step() && step.status == "DONE").and_then(|step| step.output_tokens);
    let streaming = steps.last().filter(|step| step.model_step() && matches!(step.status, "RUNNING" | "STREAMING"))
        .and_then(|step| Some((step.step_index, step.output_tokens?)));
    // A transcript tail cannot establish cumulative usage. Count only a complete
    // history, once per completed step, when native generation records are absent.
    let total_tokens = if incomplete_first_line { None } else {
        let mut calls = std::collections::BTreeMap::new();
        for step in steps.iter().filter(|s| s.model_step() && s.status == "DONE") {
            if let Some(input) = step.input_tokens {
                calls.insert(step.step_index, input + step.output_tokens.unwrap_or(0)
                    + step.cache_read_tokens.unwrap_or(0) + step.cache_write_tokens.unwrap_or(0));
            }
        }
        (!calls.is_empty()).then(|| calls.values().sum())
    };
    Sample { view: Presentation { output, total_tokens, ..Default::default() }, streaming }
}

fn read_transcript(path: &Path) -> std::io::Result<Sample> {
    const TAIL: u64 = 512 * 1024;
    let mut file = File::open(path)?;
    let start = file.metadata()?.len().saturating_sub(TAIL);
    file.seek(SeekFrom::Start(start))?;
    let mut buffer = Vec::new();
    file.take(TAIL).read_to_end(&mut buffer)?;
    Ok(summarize(&buffer, start > 0))
}

fn proto_varint(mut bytes: &[u8], field: u64) -> Option<u64> {
    while !bytes.is_empty() {
        let tag = super::proto_number(&mut bytes)?;
        let wire = tag & 7;
        let num = tag >> 3;
        match wire {
            0 => {
                let value = super::proto_number(&mut bytes)?;
                if num == field {
                    return Some(value);
                }
            }
            1 => {
                let (_, rest) = bytes.split_at_checked(8)?;
                bytes = rest;
            }
            2 => {
                let length = usize::try_from(super::proto_number(&mut bytes)?).ok()?;
                let (_, rest) = bytes.split_at_checked(length)?;
                bytes = rest;
            }
            5 => {
                let (_, rest) = bytes.split_at_checked(4)?;
                bytes = rest;
            }
            _ => return None,
        }
    }
    None
}

fn proto_duration_ms(bytes: &[u8]) -> Option<f64> {
    let seconds = proto_varint(bytes, 1).unwrap_or(0) as i64;
    let nanos = proto_varint(bytes, 2).unwrap_or(0) as i64;
    if seconds < 0 || !(0..1_000_000_000).contains(&nanos) {
        return None;
    }
    let ms = (seconds as f64) * 1000.0 + (nanos as f64) / 1_000_000.0;
    ms.is_finite().then_some(ms)
}

#[derive(Debug, PartialEq)]
struct GenerationMetrics {
    total_tokens: u64,
    output_tokens: u64,
    ttft_ms: Option<f64>,
    streaming_ms: Option<f64>,
}

fn decode_generation(bytes: &[u8]) -> Option<GenerationMetrics> {
    let chat = super::proto_bytes(bytes, 1)?;
    let usage = super::proto_bytes(chat, 4)?;
    let output_tokens = proto_varint(usage, 3).unwrap_or(0);
    let ttft_ms = super::proto_bytes(chat, 11).and_then(proto_duration_ms);
    let streaming_ms = super::proto_bytes(chat, 12).and_then(proto_duration_ms);
    Some(GenerationMetrics {
        // Usage fields 2 and 5 match transcript input_tokens (uncached) and cache_read_tokens.
        total_tokens: [2, 4, 5].into_iter().filter_map(|field| proto_varint(usage, field))
            .fold(output_tokens, u64::saturating_add),
        output_tokens,
        ttft_ms,
        streaming_ms,
    })
}

fn is_buffered_tail_flush(
    output_tokens: u64,
    streaming_ms: Option<f64>,
    duration_ms: Option<f64>,
) -> bool {
    let (Some(streaming), Some(duration)) = (streaming_ms, duration_ms) else {
        return false;
    };
    streaming < 1500.0
        && duration > 0.0
        && (streaming / duration) < 0.06
        && output_tokens >= 500
}

fn resolve_request_speed(
    output_tokens: u64,
    ttft_ms: Option<f64>,
    streaming_ms: Option<f64>,
) -> Option<(f64, f64)> {
    if output_tokens == 0 {
        return None;
    }
    let total_ms = ttft_ms.zip(streaming_ms).map(|(ttft, stream)| ttft + stream);
    let buffered_tail = is_buffered_tail_flush(output_tokens, streaming_ms, total_ms);
    let is_streamed =
        streaming_ms.is_some_and(|s| s >= 500.0) && output_tokens >= 20 && !buffered_tail;
    let tps_duration_ms = if is_streamed { streaming_ms } else { total_ms }?;
    if !tps_duration_ms.is_finite() || tps_duration_ms <= 0.0 {
        return None;
    }
    let tps = (output_tokens as f64) * 1000.0 / tps_duration_ms;
    tps.is_finite().then_some((tps, tps_duration_ms))
}

#[derive(Clone, Default)]
struct RateTotals {
    output: u64,
    ms: f64,
}

impl RateTotals {
    fn add(&mut self, output: u64, ms: f64) {
        self.output = self.output.saturating_add(output);
        self.ms += ms;
    }

    fn average(&self) -> Option<f64> {
        (self.output > 0 && self.ms.is_finite() && self.ms > 0.)
            .then(|| self.output as f64 * 1000. / self.ms)
    }
}

#[derive(Clone)]
struct RunRates {
    id: [u8; 36],
    recent: Option<f64>,
    totals: RateTotals,
}

#[derive(Clone, Default)]
struct Summary {
    total_tokens: Option<u64>,
    model_ms: Option<f64>,
    latest_output: Option<u64>,
    latest_tps: Option<f64>,
    latest_ttft_ms: Option<f64>,
    totals: RateTotals,
    run: Option<RunRates>,
    previous_run: Option<f64>,
}

impl Summary {
    fn record(&mut self, data: &[u8]) {
        // The native generation trace ID is shared by the calls of one run.
        // It is also present in the pending row before any usage is written.
        let run_id = super::proto_bytes(data, 4)
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
            .filter(|id| super::valid_id(id))
            .and_then(|id| <[u8; 36]>::try_from(id.as_bytes()).ok());
        if let Some(id) = run_id {
            if self.run.as_ref().is_none_or(|run| run.id != id) {
                self.previous_run = self.run.as_ref().and_then(|run| run.totals.average());
                self.run = Some(RunRates { id, recent: None, totals: RateTotals::default() });
            }
        }
        let Some(gen) = decode_generation(data) else { return };
        if gen.total_tokens > 0 {
            self.total_tokens = Some(self.total_tokens.unwrap_or(0).saturating_add(gen.total_tokens));
        }
        if let Some(ms) = gen.ttft_ms.zip(gen.streaming_ms).map(|(t, s)| t + s).filter(|ms| *ms > 0.) {
            *self.model_ms.get_or_insert(0.) += ms;
        }
        if gen.output_tokens == 0 { return; }
        self.latest_output = Some(gen.output_tokens);
        self.latest_ttft_ms = gen.ttft_ms;
        if let Some((tps, ms)) = resolve_request_speed(gen.output_tokens, gen.ttft_ms, gen.streaming_ms) {
            self.latest_tps = Some(tps);
            self.totals.add(gen.output_tokens, ms);
            if let Some(run) = self.run.as_mut().filter(|run| Some(run.id) == run_id) {
                run.recent = Some(tps);
                run.totals.add(gen.output_tokens, ms);
            }
        }
    }
}

struct DbMetrics {
    initialized: bool,
    last_idx: i64,
    row_count: i64,
    committed_idx: i64,
    committed: Summary,
    current: Summary,
}

impl Default for DbMetrics {
    fn default() -> Self {
        Self {
            initialized: false, last_idx: -1, row_count: 0, committed_idx: -1,
            committed: Summary::default(), current: Summary::default(),
        }
    }
}

impl DbMetrics {
    fn reset(&mut self) {
        *self = Self::default();
    }
}

fn refresh_db_from_conn(db: &Connection, state: &mut DbMetrics) -> Result<()> {
    let (max_idx, row_count): (i64, i64) = db.query_row(
        "SELECT COALESCE(MAX(idx), -1), COUNT(*) FROM gen_metadata",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let reset = !state.initialized || max_idx < state.last_idx || row_count < state.row_count;
    let mut committed_idx = if reset { -1 } else { state.committed_idx };
    let mut committed = if reset { Summary::default() } else { state.committed.clone() };
    let mut stmt = db.prepare(
        "SELECT idx, CASE WHEN length(data) <= ?1 THEN data END FROM gen_metadata WHERE idx > ?2 ORDER BY idx ASC",
    )?;
    let mut rows = stmt.query(params![MAX_GEN_METADATA_BYTES as i64, committed_idx])?;
    let mut current = None;
    while let Some(row) = rows.next()? {
        let idx: i64 = row.get(0)?;
        let data: Option<Vec<u8>> = row.get(1)?;
        if idx == max_idx {
            // Antigravity fills the newest row in place when a call finishes.
            let mut tail = committed.clone();
            if let Some(data) = data { tail.record(&data); }
            current = Some(tail);
        } else {
            if let Some(data) = data { committed.record(&data); }
            committed_idx = idx;
        }
    }
    *state = DbMetrics {
        initialized: true, last_idx: max_idx, row_count, committed_idx,
        current: current.unwrap_or_else(|| committed.clone()), committed,
    };
    Ok(())
}

fn refresh_db(path: &Path, state: &mut DbMetrics) -> Result<()> {
    let db = super::open_index(path)?;
    let tx = db.unchecked_transaction()?;
    refresh_db_from_conn(&tx, state)
}

fn file_stamp(path: &Path) -> Option<(u64, SystemTime)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.len(), meta.modified().ok()?))
}

#[derive(Default)]
struct Cached {
    db_stamp: Option<[Option<(u64, SystemTime)>; 2]>,
    db_checked: Option<Instant>,
    checked: Option<Instant>,
    disk_bytes: Option<u64>,
    db: DbMetrics,
    transcript_stamp: Option<(u64, SystemTime)>,
    transcript_observed: Option<Instant>,
    transcript: Sample,
}

pub fn start(state: &crate::State, stop: &crate::Stop) -> Option<thread::JoinHandle<()>> {
    let app_data = super::database_path()?.parent()?.to_path_buf();
    let brain_root = app_data.join("brain");
    let conv_root = app_data.join("conversations");
    let state = state.clone();
    let stop = stop.clone();
    thread::Builder::new().name("antigravity-metrics".into()).spawn(move || {
        let mut cache = HashMap::<String, Cached>::new();
        while !stop.load(Ordering::Relaxed) {
            let (active, listed) = {
                let live = state.lock().unwrap();
                if live.antigravity_enabled {
                    let active: HashSet<String> = live
                        .antigravity_windows
                        .iter()
                        .chain(std::iter::once(&live.antigravity_desktop))
                        .filter_map(|window| window.conversation.clone())
                        .collect();
                    let listed: Vec<_> = live.antigravity.rows.iter()
                        .map(|row| (row.id.clone(), matches!(row.state.as_str(), "Busy" | "Waiting"))).collect();
                    (active, listed)
                } else {
                    (HashSet::new(), Vec::new())
                }
            };
            let now = Instant::now();
            let known: HashSet<_> = listed.iter().map(|(key, _)| key.as_str()).collect();
            cache.retain(|key, _| active.contains(key) || known.contains(key.as_str()));
            let mut history: Vec<_> = listed.iter().filter(|(key, _)| !active.contains(key))
                .filter(|(key, busy)| cache.get(key).and_then(|c| c.checked).is_none_or(|last|
                    now.duration_since(last) >= Duration::from_secs(if *busy { 3 } else { 60 })))
                .collect();
            history.sort_by_key(|(key, _)| cache.get(key).and_then(|c| c.checked));
            // Prioritize desktop windows. Spread initial history I/O across ticks.
            let pending = active.iter().chain(history.into_iter().take(3).map(|(key, _)| key));
            for key in pending {
                let Some(id) = super::id(key) else { continue; };
                let entry = cache.entry(key.clone()).or_default();

                let db_path = conv_root.join(format!("{id}.db"));
                entry.checked = Some(now);
                let db_file = file_stamp(&db_path);
                if db_file.is_some() {
                    let db_stamp = [
                        db_file,
                        file_stamp(&db_path.with_extension("db-wal")),
                    ];
                    entry.disk_bytes = Some(db_stamp.iter().flatten().map(|(size, _)| *size).sum());
                    let should_refresh = !entry.db.initialized
                        || entry.db_stamp != Some(db_stamp)
                        || active.contains(key) && entry
                            .db_checked
                            .is_none_or(|at| now.duration_since(at) >= Duration::from_secs(2));
                    if should_refresh {
                        if refresh_db(&db_path, &mut entry.db).is_ok() {
                            entry.db_stamp = Some(db_stamp);
                        }
                        entry.db_checked = Some(now);
                    }
                } else {
                    entry.disk_bytes = file_stamp(&db_path.with_extension("pb")).map(|s| s.0);
                    entry.db.reset();
                    entry.db_stamp = None;
                    entry.db_checked = None;
                }

                if !active.contains(key) && entry.db.current.total_tokens.is_some() {
                    entry.transcript = Sample::default();
                    entry.transcript_observed = None;
                    entry.transcript_stamp = None;
                    continue;
                }
                let transcript_path = brain_root.join(id).join(".system_generated/logs/transcript.jsonl");
                if let Some(stamp) = file_stamp(&transcript_path) {
                    if entry.transcript_stamp != Some(stamp) {
                        if let Ok(mut sample) = read_transcript(&transcript_path) {
                            if let Some(observed) = entry.transcript_observed {
                                if let (
                                    Some((before_step, before_tokens)),
                                    Some((step, tokens)),
                                ) = (entry.transcript.streaming, sample.streaming)
                                {
                                    let elapsed = now.duration_since(observed).as_secs_f64();
                                    if step == before_step
                                        && tokens > before_tokens
                                        && (0.2..=15.).contains(&elapsed)
                                    {
                                        sample.view.live_rate =
                                            Some((tokens - before_tokens) as f64 / elapsed);
                                    }
                                }
                            }
                            entry.transcript_stamp = Some(stamp);
                            entry.transcript_observed = Some(now);
                            entry.transcript = sample;
                        }
                    }
                } else {
                    entry.transcript_stamp = None;
                    entry.transcript_observed = None;
                    entry.transcript = Sample::default();
                }

            }
            let mut published = HashMap::new();
            for (key, entry) in &cache {
                let live_rate = entry.transcript_observed.and_then(|observed| {
                    if now.duration_since(observed).as_secs() <= 8 {
                        entry.transcript.view.live_rate
                    } else {
                        None
                    }
                });
                let summary = &entry.db.current;
                let output = summary.latest_output.or(entry.transcript.view.output);
                let latest_tps = summary.latest_tps;
                let average_tps = summary.totals.average();
                let ttft_ms = summary.latest_ttft_ms;
                if output.is_some()
                    || live_rate.is_some()
                    || latest_tps.is_some()
                    || entry.db.initialized
                    || entry.disk_bytes.is_some()
                    || entry.transcript_stamp.is_some()
                {
                    published.insert(
                        key.clone(),
                        Presentation {
                            total_tokens: summary.total_tokens.or(entry.transcript.view.total_tokens),
                            model_seconds: summary.model_ms.map(|ms| ms / 1000.),
                            disk_bytes: entry.disk_bytes,
                            output,
                            live_rate,
                            latest_tps,
                            average_tps,
                            ttft_ms,
                            run_sample_tps: summary.run.as_ref().and_then(|run| run.recent),
                            run_average_tps: summary.run.as_ref().and_then(|run| run.totals.average()),
                            previous_run_tps: summary.previous_run,
                        },
                    );
                }
            }
            let mut shared = state.lock().unwrap();
            if shared.antigravity_enabled && *shared.antigravity_metrics != published {
                shared.antigravity_metrics = Arc::new(published);
            } else if !shared.antigravity_enabled && !shared.antigravity_metrics.is_empty() {
                shared.antigravity_metrics = Arc::default();
            }
            drop(shared);
            thread::sleep(Duration::from_millis(550));
        }
    }).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_varint(mut v: u64, out: &mut Vec<u8>) {
        loop {
            let byte = (v & 0x7f) as u8;
            v >>= 7;
            if v == 0 {
                out.push(byte);
                break;
            }
            out.push(byte | 0x80);
        }
    }

    fn encode_len_field(field: u64, payload: &[u8], out: &mut Vec<u8>) {
        encode_varint((field << 3) | 2, out);
        encode_varint(payload.len() as u64, out);
        out.extend_from_slice(payload);
    }

    fn encode_varint_field(field: u64, value: u64, out: &mut Vec<u8>) {
        encode_varint(field << 3, out);
        encode_varint(value, out);
    }

    fn encode_duration(ms: u64) -> Vec<u8> {
        let mut buf = Vec::new();
        let secs = ms / 1000;
        let nanos = (ms % 1000) * 1_000_000;
        if secs > 0 {
            encode_varint_field(1, secs, &mut buf);
        }
        if nanos > 0 {
            encode_varint_field(2, nanos, &mut buf);
        }
        buf
    }

    fn build_gen_metadata(
        input_tokens: u64,
        output_tokens: u64,
        ttft_ms: Option<u64>,
        streaming_ms: Option<u64>,
        extra_padding: usize,
    ) -> Vec<u8> {
        let mut usage = Vec::new();
        if input_tokens > 0 {
            encode_varint_field(2, input_tokens, &mut usage);
        }
        if output_tokens > 0 {
            encode_varint_field(3, output_tokens, &mut usage);
        }
        let mut chat = Vec::new();
        encode_len_field(4, &usage, &mut chat);
        if let Some(ms) = ttft_ms {
            encode_len_field(11, &encode_duration(ms), &mut chat);
        }
        if let Some(ms) = streaming_ms {
            encode_len_field(12, &encode_duration(ms), &mut chat);
        }
        if extra_padding > 0 {
            let padding = vec![b'x'; extra_padding];
            encode_len_field(2, &padding, &mut chat);
        }
        let mut root = Vec::new();
        encode_len_field(1, &chat, &mut root);
        root
    }

    #[test]
    fn completed_calls_do_not_produce_a_speed_label() {
        let data = br#"{"type":"PLANNER_RESPONSE","source":"MODEL","status":"DONE","step_index":12,"created_at":"2026-11-20T13:42:00Z","model":"gemini-pro-orchestrator-neon","output_tokens":600}
{"type":"GENERIC","source":"MODEL","step_index":13,"created_at":"2026-11-20T13:42:06Z"}
{"type":"PLANNER_RESPONSE","source":"MODEL","status":"RUNNING","step_index":14,"created_at":"2026-11-20T13:42:10Z","output_tokens":12}"#;
        let sample = summarize(data, false);
        assert_eq!(sample.view.output, Some(600));
        assert!(sample.view.speed_label().is_empty());
        assert_eq!(sample.streaming, Some((14, 12)));
        assert_eq!(
            Presentation { live_rate: Some(42.36), ..sample.view }.speed_label(),
            "42.4 t/s"
        );
    }

    #[test]
    fn list_rates_follow_the_current_run_and_preserve_the_previous_average() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE gen_metadata(idx INTEGER PRIMARY KEY, data BLOB)")?;
        let old_run = b"b47cd626-243b-4143-8362-f93881a0522f";
        let new_run = b"1222c856-cd81-4613-bbc8-6558da661793";
        let timed = |run: &[u8], output, ms| {
            let mut data = build_gen_metadata(10, output, Some(500), Some(ms), 0);
            encode_len_field(4, run, &mut data);
            data
        };
        let mut pending = Vec::new();
        encode_len_field(4, new_run, &mut pending);
        db.execute("INSERT INTO gen_metadata VALUES (0, ?1), (1, ?2), (2, ?3)",
            params![timed(old_run, 100, 1000), timed(old_run, 500, 2000), pending])?;
        let mut state = DbMetrics::default();
        refresh_db_from_conn(&db, &mut state)?;
        let view = |state: &DbMetrics| Presentation {
            run_sample_tps: state.current.run.as_ref().and_then(|run| run.recent),
            run_average_tps: state.current.run.as_ref().and_then(|run| run.totals.average()),
            previous_run_tps: state.current.previous_run,
            ..Default::default()
        };
        assert_eq!(view(&state).rates("Busy"), (None, Some(200.)));
        db.execute("UPDATE gen_metadata SET data=? WHERE idx=2", [timed(new_run, 300, 1000)])?;
        refresh_db_from_conn(&db, &mut state)?;
        assert_eq!(view(&state).rates("Busy"), (Some(300.), Some(200.)));
        db.execute("INSERT INTO gen_metadata VALUES (3, ?)", [timed(new_run, 100, 3000)])?;
        refresh_db_from_conn(&db, &mut state)?;
        assert_eq!(view(&state).rates("Done"), (None, Some(100.)));
        assert_eq!(view(&state).rates("Waiting"), (None, Some(200.)));
        let actual_stream = Presentation { live_rate: Some(250.), ..view(&state) };
        assert_eq!(actual_stream.rates("Busy"), (Some(250.), Some(200.)));
        assert_eq!(state.current.total_tokens, Some(1040));
        Ok(())
    }

    #[test]
    fn decodes_gen_metadata_streamed_speed_and_average() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE gen_metadata(idx INTEGER PRIMARY KEY, data BLOB)")?;
        let first = build_gen_metadata(1000, 200, Some(500), Some(1000), 0);
        let second = build_gen_metadata(2000, 600, Some(1500), Some(2000), 0);
        db.execute("INSERT INTO gen_metadata VALUES (0, ?1), (1, ?2)", params![first, second])?;

        let mut state = DbMetrics::default();
        refresh_db_from_conn(&db, &mut state)?;
        assert_eq!(state.current.total_tokens, Some(3800));
        assert_eq!(state.current.model_ms, Some(5000.));
        assert_eq!(state.current.latest_output, Some(600));
        assert!((state.current.latest_tps.unwrap() - 300.0).abs() < 1e-6);
        assert!((state.current.latest_ttft_ms.unwrap() - 1500.0).abs() < 1e-6);
        // Weighted average: (200 + 600) * 1000 / (1000 + 2000) = 266.666...
        assert!((state.current.totals.average().unwrap() - (800_000.0 / 3000.0)).abs() < 1e-6);

        let pres = Presentation {
            output: state.current.latest_output,
            live_rate: None,
            latest_tps: state.current.latest_tps,
            average_tps: state.current.totals.average(),
            ttft_ms: state.current.latest_ttft_ms,
            ..Default::default()
        };
        assert_eq!(pres.speed_label(), "300.0 t/s");
        let tip_zh = pres.speed_tooltip(true);
        let tip_en = pres.speed_tooltip(false);
        assert!(tip_zh.contains("最近一次模型调用输出速率"));
        assert!(tip_zh.contains("会话平均: 266.7 t/s"));
        assert!(tip_zh.contains("首字延迟: 1.50 s"));
        assert!(tip_en.contains("Latest model call output speed"));
        assert!(tip_en.contains("Session avg: 266.7 t/s"));
        assert!(tip_en.contains("TTFT: 1.50 s"));
        assert!(!tip_zh.contains('·') && !tip_en.contains('·'));
        Ok(())
    }

    #[test]
    fn buffered_tail_flush_and_short_streams_fall_back_to_whole_duration() {
        // Buffered tail: streaming < 1500ms, streaming/total < 0.06, output >= 500
        let (tps, dur) = resolve_request_speed(1000, Some(19000.0), Some(1000.0)).unwrap();
        assert!((dur - 20000.0).abs() < 1e-6);
        assert!((tps - 50.0).abs() < 1e-6);

        // Short stream: streaming < 500ms
        let (tps_short, dur_short) = resolve_request_speed(100, Some(800.0), Some(200.0)).unwrap();
        assert!((dur_short - 1000.0).abs() < 1e-6);
        assert!((tps_short - 100.0).abs() < 1e-6);

        // Low output count: output < 20 falls back to whole duration
        let (tps_small, dur_small) = resolve_request_speed(10, Some(1000.0), Some(1000.0)).unwrap();
        assert!((dur_small - 2000.0).abs() < 1e-6);
        assert!((tps_small - 5.0).abs() < 1e-6);
    }

    #[test]
    fn skips_zero_output_and_oversized_blobs_and_handles_incremental_and_revert() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE gen_metadata(idx INTEGER PRIMARY KEY, data BLOB)")?;
        let valid1 = build_gen_metadata(500, 100, Some(200), Some(1000), 0);
        db.execute("INSERT INTO gen_metadata VALUES (0, ?1)", params![valid1])?;

        let mut state = DbMetrics::default();
        refresh_db_from_conn(&db, &mut state)?;
        assert_eq!(state.last_idx, 0);
        assert_eq!(state.current.latest_output, Some(100));
        assert!((state.current.latest_tps.unwrap() - 100.0).abs() < 1e-6);

        // Add canceled zero-output row and oversized blob (> 16 MiB)
        let canceled = build_gen_metadata(500, 0, Some(100), Some(500), 0);
        let oversized = vec![0u8; MAX_GEN_METADATA_BYTES + 128];
        db.execute("INSERT INTO gen_metadata VALUES (1, ?1), (2, ?2)", params![canceled, oversized])?;
        refresh_db_from_conn(&db, &mut state)?;
        assert_eq!(state.last_idx, 2);
        assert_eq!(state.row_count, 3);
        assert_eq!(state.current.latest_output, Some(100));
        assert!((state.current.latest_tps.unwrap() - 100.0).abs() < 1e-6);

        // Add another valid row incrementally
        let valid2 = build_gen_metadata(600, 300, Some(300), Some(1000), 0);
        db.execute("INSERT INTO gen_metadata VALUES (3, ?1)", params![valid2])?;
        refresh_db_from_conn(&db, &mut state)?;
        assert_eq!(state.last_idx, 3);
        assert_eq!(state.current.latest_output, Some(300));
        assert!((state.current.latest_tps.unwrap() - 300.0).abs() < 1e-6);
        assert!((state.current.totals.average().unwrap() - 200.0).abs() < 1e-6);

        // Simulate conversation revert (rows deleted so max_idx/row_count shrink)
        db.execute("DELETE FROM gen_metadata WHERE idx >= 1", [])?;
        refresh_db_from_conn(&db, &mut state)?;
        assert_eq!(state.last_idx, 0);
        assert_eq!(state.row_count, 1);
        assert_eq!(state.current.latest_output, Some(100));
        assert!((state.current.latest_tps.unwrap() - 100.0).abs() < 1e-6);
        assert!((state.current.totals.average().unwrap() - 100.0).abs() < 1e-6);
        Ok(())
    }

    #[test]
    fn reads_real_sqlite_file_via_open_index() -> Result<()> {
        let dir = crate::guard::test_workspace().join("tmp");
        std::fs::create_dir_all(&dir)?;
        let db_path = dir.join(format!("metrics-real-{:016x}.db", rand::random::<u64>()));
        {
            let db = Connection::open(&db_path)?;
            db.execute_batch("CREATE TABLE gen_metadata(idx INTEGER PRIMARY KEY, data BLOB)")?;
            let blob = build_gen_metadata(400, 250, Some(500), Some(1250), 0);
            db.execute("INSERT INTO gen_metadata VALUES (0, ?1)", params![blob])?;
        }

        let mut state = DbMetrics::default();
        let res = refresh_db(&db_path, &mut state);
        let wal_exists = db_path.with_extension("db-wal").exists();
        let shm_exists = db_path.with_extension("db-shm").exists();
        let _ = std::fs::remove_file(&db_path);
        res?;

        assert!(!wal_exists && !shm_exists);
        assert_eq!(state.current.latest_output, Some(250));
        assert!((state.current.latest_tps.unwrap() - 200.0).abs() < 1e-6);
        assert!((state.current.latest_ttft_ms.unwrap() - 500.0).abs() < 1e-6);
        Ok(())
    }
}
