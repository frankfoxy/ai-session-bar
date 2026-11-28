//! Metrics for the conversations currently open in Antigravity Desktop.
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

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Presentation {
    pub output: Option<u64>,
    pub live_rate: Option<f64>,
}
impl Presentation {
    pub fn speed_label(&self) -> String {
        self.live_rate.map(|rate| format!("{rate:.1} t/s")).unwrap_or_default()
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
    Sample { view: Presentation { output, live_rate: None }, streaming }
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

struct Cached {
    stamp: (u64, SystemTime),
    observed: Instant,
    sample: Sample,
}

pub fn start(state: &crate::State, stop: &crate::Stop) -> Option<thread::JoinHandle<()>> {
    let root = super::database_path()?.parent()?.join("brain");
    let state = state.clone();
    let stop = stop.clone();
    thread::Builder::new().name("antigravity-metrics".into()).spawn(move || {
        let mut cache = HashMap::<String, Cached>::new();
        while !stop.load(Ordering::Relaxed) {
            let active = {
                let live = state.lock().unwrap();
                if live.antigravity_enabled {
                    live.antigravity_windows.iter().chain(std::iter::once(&live.antigravity_desktop))
                        .filter_map(|window| window.conversation.clone()).collect::<HashSet<_>>()
                } else { HashSet::new() }
            };
            cache.retain(|key, _| active.contains(key));
            let now = Instant::now();
            let mut published = HashMap::new();
            for key in active {
                let Some(id) = super::id(&key) else { continue; };
                let path = root.join(id).join(".system_generated/logs/transcript.jsonl");
                let Some(stamp) = std::fs::metadata(&path).ok().and_then(|m| Some((m.len(), m.modified().ok()?))) else {
                    cache.remove(&key);
                    continue;
                };
                if cache.get(&key).is_none_or(|old| old.stamp != stamp) {
                    if let Ok(mut sample) = read_transcript(&path) {
                        if let Some(old) = cache.get(&key) {
                            if let (Some((before_step, before_tokens)), Some((step, tokens))) = (old.sample.streaming, sample.streaming) {
                                let elapsed = now.duration_since(old.observed).as_secs_f64();
                                if step == before_step && tokens > before_tokens && (0.2..=15.).contains(&elapsed) {
                                    sample.view.live_rate = Some((tokens-before_tokens) as f64 / elapsed);
                                }
                            }
                        }
                        cache.insert(key.clone(), Cached { stamp, observed: now, sample });
                    }
                }
                if let Some(cached) = cache.get(&key) {
                    let mut view = cached.sample.view.clone();
                    if now.duration_since(cached.observed).as_secs() > 8 { view.live_rate = None; }
                    published.insert(key, view);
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
    #[test]
    fn completed_calls_do_not_produce_a_speed_label() {
        let data = br#"{"type":"PLANNER_RESPONSE","source":"MODEL","status":"DONE","step_index":12,"created_at":"2026-11-20T13:42:00Z","model":"gemini-pro-orchestrator-neon","output_tokens":600}
{"type":"GENERIC","source":"MODEL","step_index":13,"created_at":"2026-11-20T13:42:06Z"}
{"type":"PLANNER_RESPONSE","source":"MODEL","status":"RUNNING","step_index":14,"created_at":"2026-11-20T13:42:10Z","output_tokens":12}"#;
        let sample = summarize(data, false);
        assert_eq!(sample.view.output, Some(600));
        assert!(sample.view.speed_label().is_empty());
        assert_eq!(sample.streaming, Some((14, 12)));
        assert_eq!(Presentation { live_rate: Some(42.36), ..sample.view }.speed_label(), "42.4 t/s");
    }
}
