//! Natural quota renewals, independent of reset credits and announcements.
use super::*;
use serde::{Deserialize, Serialize};

pub(super) const BADGE_WIDTH: f32 = 65.;
const LEAD_SECONDS: f64 = 12. * 3600.;
const DELIVERY_FILE: &str = "quota-reset-reminders.json";

pub(super) struct Reset {
    pub provider: Provider,
    pub when: f64,
    label: String,
}

impl Reset {
    pub fn countdown(&self, at: f64) -> String {
        crate::telemetry::countdown(self.when, at)
    }

    pub(super) fn detail(&self, at: f64) -> String {
        format!("{} · {} · {}", self.label, self.countdown(at), crate::telemetry::local_reset(self.when))
    }

    pub fn notification(&self, at: f64, zh: bool) -> (String, String) {
        let title = if zh { "额度即将复位" } else { "Quota reset approaching" };
        (format!("{} · {title}", self.provider.label()), self.detail(at))
    }
}

pub(super) fn tooltip(resets: &[Reset], at: f64, zh: bool) -> String {
    let title = if zh { "自然额度复位" } else { "Scheduled quota reset" };
    std::iter::once(title.to_owned()).chain(resets.iter().map(|reset| reset.detail(at)))
        .collect::<Vec<_>>().join("\n")
}

pub(super) fn upcoming(live: &crate::Shared, provider: Provider, claude: &[crate::claude::Usage], at: f64) -> Vec<Reset> {
    use crate::antigravity::quota::Window;
    let mut result = Vec::new();
    let mut add = |when: Option<f64>, label: String| {
        if let Some(when) = when.filter(|when| *when > at && *when <= at + LEAD_SECONDS) {
            result.push(Reset { provider, when, label });
        }
    };
    match provider {
        Provider::Codex if live.quota_error.is_empty() && (0. ..=180.).contains(&(at-live.quota_at)) => {
            for entry in &live.quota {
                if entry.minutes.is_some_and(|minutes| minutes * 60. > LEAD_SECONDS) {
                    add(entry.reset, entry.label.clone());
                }
            }
        }
        Provider::Antigravity if live.antigravity_enabled && !live.antigravity_quota.stale => {
            for group in &live.antigravity_quota.groups {
                for entry in group.buckets.iter().filter(|entry| entry.window == Window::Weekly) {
                    add(entry.reset, format!("{} · {}", group.name, entry.window.label()));
                }
            }
        }
        Provider::Claude if live.claude_enabled => {
            for usage in claude.iter().filter(|usage| usage.period == "7d" && !usage.stale) {
                add(usage.reset_at.map(|when| when as f64), usage.period.to_owned());
            }
        }
        _ => {}
    }
    result.sort_by(|a, b| a.when.total_cmp(&b.when));
    result
}

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Tracker {
    delivered: Vec<(String, i64)>,
}

impl Tracker {
    pub fn load(paths: &Paths) -> Self {
        Self::load_from(paths, DELIVERY_FILE)
    }

    pub fn load_from(paths: &Paths, file: &str) -> Self {
        serde_json::from_value(crate::read_json(&paths.runtime.join(file), 32768)).unwrap_or_default()
    }

    pub fn due(&self, reset: &Reset) -> bool {
        !self.delivered.iter().any(|(provider, when)| {
            provider == reset.provider.label() && (*when as f64 - reset.when).abs() <= 120.
        })
    }

    pub fn mark_delivered(&mut self, reset: &Reset, at: f64) {
        self.delivered.retain(|(_, when)| *when as f64 >= at - 86400.);
        self.delivered.push((reset.provider.label().to_owned(), reset.when.round() as i64));
        let excess = self.delivered.len().saturating_sub(128);
        self.delivered.drain(..excess);
    }

    pub fn save(&self, paths: &Paths) {
        self.save_to(paths, DELIVERY_FILE);
    }

    pub fn save_to(&self, paths: &Paths, file: &str) {
        if let Ok(data) = serde_json::to_value(self) {
            paths.write(file, &data);
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn natural_reminders_start_at_twelve_hours_and_deliver_once_per_provider() {
        use super::*;
        let at = 1_800_000.;
        let mut live = crate::Shared {
            quota_at: at,
            quota: vec![
                data::Quota { label: "7d".into(), minutes: Some(10080.), reset: Some(at + LEAD_SECONDS),
                    banked_reset: Some(at+10.), ..Default::default() },
                data::Quota { label: "5h".into(), minutes: Some(300.), reset: Some(at+60.), ..Default::default() },
            ],
            claude_enabled: true,
            antigravity_enabled: true,
            ..Default::default()
        };
        use crate::antigravity::quota::{Bucket, Group, View, Window};
        live.antigravity_quota = Arc::new(View {
            groups: vec![Group { name:"Gemini".into(), buckets: vec![
                Bucket { label:"week".into(), window:Window::Weekly, remaining:None, reset:Some(at+3600.) },
                Bucket { label:"short".into(), window:Window::FiveHours, remaining:None, reset:Some(at+3600.) },
            ] }],
            ..Default::default()
        });
        let usage = [crate::claude::Usage { period: "7d", reset_at: Some((at+LEAD_SECONDS) as i64), ..Default::default() }];
        let early = at - 1.;
        live.quota_at=early;
        assert!(upcoming(&live, Provider::Codex, &usage, early).is_empty());
        let codex = upcoming(&live, Provider::Codex, &usage, at);
        let claude = upcoming(&live, Provider::Claude, &usage, at);
        let ag = upcoming(&live, Provider::Antigravity, &usage, at);
        assert_eq!([codex.len(), claude.len(), ag.len()], [1; 3]);
        assert_eq!(codex[0].countdown(at), "12h00m");
        let mut tracker = Tracker::default();
        assert!(tracker.due(&codex[0]));
        tracker.mark_delivered(&codex[0], at);
        assert!(!tracker.due(&codex[0]) && tracker.due(&claude[0]));
        live.quota_error = "offline".into();
        assert!(upcoming(&live, Provider::Codex, &usage, at).is_empty());
        assert!(upcoming(&live, Provider::Claude, &usage, at+LEAD_SECONDS).is_empty());
    }
}
