//! Read-only Codex Desktop remote projects. Keep remote metadata out of local
//! history, the disk cache, notifications, retries and session management.
use super::{history_statuses_for, Rpc};
use crate::{
    data::Row,
    tags::{Kind, Tag},
    Shared,
};
use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashSet},
    time::{Duration, Instant},
};

#[derive(Default)]
pub(crate) struct View {
    pub rows: Vec<Row>,
    pub updated: f64,
    pub unavailable: usize,
}
impl Shared {
    pub(crate) fn codex_busy(&self) -> Option<usize> {
        self.recent.busy_count.map(|n| {
            n + self
                .remote_codex
                .rows
                .iter()
                .filter(|r| r.state == "Busy")
                .count()
        })
    }
    pub(crate) fn codex_rows(&self) -> Vec<Row> {
        let mut rows = self.recent.rows.clone();
        if !self.remote_codex.rows.is_empty() {
            rows.extend_from_slice(&self.remote_codex.rows);
            rows.sort_by(|a, b| b.updated_at.total_cmp(&a.updated_at));
        }
        rows
    }
}
impl Row {
    pub(crate) fn remote_machine(&self) -> Option<&str> {
        self.tags
            .iter()
            .find(|tag| tag.key.starts_with("remote-host:"))
            .map(|tag| tag.label.as_str())
    }
}

#[derive(Default)]
struct Host {
    label: String,
    projects: BTreeMap<String, String>,
    rows: Vec<Row>,
    retry: Option<Instant>,
}
fn field<'a>(obj: &'a Value, key: &str) -> Option<&'a str> {
    obj[key].as_str().map(str::trim).filter(|s| !s.is_empty())
}
fn projects(data: &Value) -> Result<BTreeMap<String, Host>> {
    let mut hosts = BTreeMap::<String, Host>::new();
    for item in data["projects"]
        .as_array()
        .context("No Codex project list")?
    {
        let Some(host) = field(item, "hostId").filter(|id| *id != "local") else {
            continue;
        };
        if item["projectKind"] != "remote" {
            continue;
        }
        let entry = hosts.entry(host.into()).or_default();
        entry.label = field(item, "hostDisplayName")
            .unwrap_or("Remote")
            .to_owned();
        if let (Some(id), Some(name)) = (field(item, "projectId"), field(item, "label")) {
            entry.projects.insert(id.into(), name.into());
        }
    }
    Ok(hosts)
}
fn remote_row(host: &str, info: &Host, t: &Value) -> Option<Row> {
    if t["kind"] != "codex"
        || t["hostId"] != host
        || host == "local"
        || t["archived"] == true
        || field(t, "parentThreadId").is_some()
        || field(t, "parentId").is_some()
        || t["isSubagent"] == true
    {
        return None;
    }
    let id = field(t, "id")?;
    let summary = crate::prompts::visible_text(field(t, "summary").unwrap_or(""));
    let label = field(t, "title")
        .or_else(|| summary.lines().next())
        .unwrap_or("Untitled chat");
    let waiting = t["activeFlags"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|flag| {
            matches!(
                flag.as_str(),
                Some("waitingOnUserInput" | "waitingOnApproval")
            )
        });
    let state = match t["status"].as_str().unwrap_or_default() {
        "active" | "busy" | "inProgress" | "running" if waiting => "Waiting",
        "active" | "busy" | "inProgress" | "running" => "Busy",
        "waiting" | "blocked" | "needsAttention" | "needs_attention" => "Waiting",
        "idle" | "completed" => "Done",
        "failed" | "systemError" => "Failed",
        "stopped" | "interrupted" => "Stopped",
        _ => "Unknown",
    };
    let mut tags = vec![Tag {
        kind: Kind::Project,
        key: format!("remote-host:{host}"),
        label: format!("↗ {}", info.label),
        ..Default::default()
    }];
    if let Some(project) = field(t, "projectId") {
        if let Some(name) = info.projects.get(project) {
            tags.push(Tag {
                kind: Kind::Group,
                key: format!("remote-project:{host}:{project}"),
                label: name.clone(),
                ..Default::default()
            });
        }
    }
    Some(Row {
        id: id.into(),
        label: label.chars().take(512).collect(),
        prompt: summary.chars().take(1024).collect(),
        updated_at: t["updatedAt"]
            .as_f64()
            .or_else(|| t["createdAt"].as_f64())
            .unwrap_or_default(),
        is_unread: t["isUnread"].as_bool(),
        state: state.into(),
        tags,
        execution: crate::telemetry::Execution::from_context(t),
        ..Default::default()
    })
}
#[derive(Default)]
pub(super) struct Monitor {
    hosts: BTreeMap<String, Host>,
    discover: Option<Instant>,
    next: Option<Instant>,
}
impl Monitor {
    pub fn due(&self) -> bool {
        self.next.is_none_or(|t| Instant::now() >= t)
    }
    pub fn refresh(&mut self, rpc: &mut Rpc, ctx: &str, force: bool, secs: u64) -> View {
        let mut unreachable = 0;
        if force || self.discover.is_none_or(|t| Instant::now() >= t) {
            match rpc
                .read_tool("list_projects", json!({}), ctx)
                .and_then(|v| projects(&v))
            {
                Ok(mut found) => {
                    for (id, host) in &mut found {
                        if let Some(old) = self.hosts.remove(id) {
                            host.rows = old.rows;
                            host.retry = old.retry;
                        }
                    }
                    self.hosts = found;
                }
                Err(_) => {
                    unreachable = usize::from(!self.hosts.is_empty());
                }
            }
            self.discover = Some(Instant::now() + Duration::from_secs(60));
        }
        let mut rows = vec![];
        for (id, host) in &mut self.hosts {
            if force || host.retry.is_none_or(|t| Instant::now() >= t) {
                let page = history_statuses_for(id, 20, |cursor, limit| {
                    let mut args =
                        json!({"mode":"history","source":"codex","hostId":id,"limit":limit});
                    if let Some(cursor) = cursor {
                        args["cursor"] = json!(cursor);
                    }
                    rpc.read_tool("list_threads", args, ctx)
                });
                match page {
                    Ok(items) => {
                        host.rows = items
                            .iter()
                            .filter_map(|t| remote_row(id, host, t))
                            .collect();
                        host.retry = None;
                    }
                    Err(_) => {
                        host.retry = Some(Instant::now() + Duration::from_secs(60));
                        for row in &mut host.rows {
                            row.state = "Unknown".into();
                            row.is_unread = None;
                        }
                    }
                }
            }
            unreachable += usize::from(host.retry.is_some());
            rows.extend_from_slice(&host.rows);
        }
        self.next = if self.hosts.is_empty() {
            self.discover
        } else {
            Some(Instant::now() + Duration::from_secs(secs.max(5)))
        };
        View {
            rows,
            updated: crate::now(),
            unavailable: unreachable,
        }
    }
}
impl View {
    pub fn sync_open_list(&self, rows: &mut Vec<Row>) {
        let mut pending: std::collections::HashMap<_, _> =
            self.rows.iter().map(|r| (r.id.as_str(), r)).collect();
        rows.retain_mut(|row| {
            let next = pending.remove(row.id.as_str());
            if row.remote_machine().is_none() {
                return true;
            }
            if let Some(next) = next {
                *row = next.clone();
                true
            } else {
                false
            }
        });
        rows.extend(
            self.rows
                .iter()
                .filter(|r| pending.contains_key(r.id.as_str()))
                .cloned(),
        );
    }
    pub fn remove_conflicts(&mut self, live: &Shared) {
        // Navigation accepts a thread UUID only. Never pick between hosts
        // sharing an ID or replace a local thread with a remote copy.
        let mut seen: HashSet<&str> = live
            .recent
            .rows
            .iter()
            .chain(&live.recent.subagents)
            .map(|r| r.id.as_str())
            .collect();
        let mut ambiguous = HashSet::new();
        for row in &self.rows {
            if !seen.insert(&row.id) {
                ambiguous.insert(row.id.clone());
            }
        }
        self.rows.retain(|r| !ambiguous.contains(&r.id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    const HOST: &str = "remote-control:test";
    fn fixture(id: &str) -> Row {
        let data = json!({"projects":[{"hostId":"local","projectKind":"local"},{"hostId":HOST,"projectKind":"remote","hostDisplayName":"NUC0","projectId":"p","label":"Nuc"}]});
        let hosts = projects(&data).unwrap();
        assert_eq!(hosts.len(), 1);
        let t = json!({"kind":"codex","hostId":HOST,"id":id,"status":"active","updatedAt":42,"title":"测试","projectId":"p","summary":"hello","model":"gpt-6","reasoningEffort":"high"});
        let row = remote_row(HOST, &hosts[HOST], &t).unwrap();
        assert_eq!(row.tags[1].label, "Nuc");
        assert_eq!(row.remote_machine(), Some("↗ NUC0"));
        assert_eq!(row.execution.effort, "high");
        let mut wait = t.clone();
        wait["activeFlags"] = json!(["waitingOnUserInput"]);
        assert_eq!(
            remote_row(HOST, &hosts[HOST], &wait).unwrap().state,
            "Waiting"
        );
        wait["hostId"] = json!("local");
        assert!(remote_row(HOST, &hosts[HOST], &wait).is_none());
        row
    }
    #[test]
    fn separate_remote_and_local() {
        let mut live = Shared::default();
        let recent = Arc::make_mut(&mut live.recent);
        recent.rows.push(Row {
            id: "a".into(),
            ..Default::default()
        });
        recent.busy_count = Some(1);
        let mut view = View {
            rows: vec![fixture("a"), fixture("b"), fixture("c"), fixture("c")],
            ..Default::default()
        };
        view.remove_conflicts(&live);
        live.remote_codex = view.into();
        let mut merged = live.codex_rows();
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].id, "b");
        assert_eq!(live.codex_busy(), Some(2));
        assert_eq!(live.recent.rows.len(), 1);
        merged.reverse();
        let mut updated = fixture("b");
        updated.state = "Done".into();
        updated.is_unread = Some(true);
        let view = View {
            rows: vec![updated, fixture("n")],
            ..Default::default()
        };
        view.sync_open_list(&mut merged);
        assert_eq!(merged[0].id, "a");
        assert!(merged[1].newly_completed());
        assert_eq!(merged[2].id, "n");
        View::default().sync_open_list(&mut merged);
        assert_eq!(merged.len(), 1);
    }
    #[test]
    fn remote_paging_scoped_to_host() -> Result<()> {
        let entries = history_statuses_for(HOST, 2, |cursor, _| {
            if cursor.is_none() {
                Ok(
                    json!({"threads":[{"hostId":"local","kind":"codex"},{"hostId":HOST,"kind":"codex","id":"a"}],"nextCursor":"1"}),
                )
            } else {
                Ok(
                    json!({"threads":[{"hostId":HOST,"kind":"codex","id":"b"},{"hostId":HOST,"kind":"chatgpt"}]}),
                )
            }
        })?;
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1]["id"], "b");
        Ok(())
    }
    #[test]
    #[ignore = "Read-only check with a running Desktop and a connected remote project"]
    fn live_remote() -> Result<()> {
        let paths = crate::Paths::discover()?;
        let ctx = super::super::default_context(&paths);
        let mut rpc = Rpc::new(&paths, Arc::new(std::sync::atomic::AtomicBool::new(false)));
        rpc.timeout = Duration::from_secs(4);
        let mut monitor = Monitor::default();
        let mut view = monitor.refresh(&mut rpc, &ctx, true, 5);
        let mut state = Shared::default();
        state.recent = crate::data::Store::new(&paths)
            .local_recent(&Value::Null)?
            .into();
        view.remove_conflicts(&state);
        println!(
            "hosts={} unavailable={} visible={} busy={}",
            monitor.hosts.len(),
            view.unavailable,
            view.rows.len(),
            view.rows.iter().filter(|r| r.state == "Busy").count()
        );
        assert!(!view.rows.is_empty());
        if let Ok(id) = std::env::var("SESSION_BAR_EXPECT_REMOTE") {
            let target = view
                .rows
                .iter()
                .find(|r| r.id == id)
                .context("Missing remote chat")?;
            println!(
                "expected chat: host={:?}, state={}, model={}, has title={}, has summary={}",
                target.remote_machine(),
                target.state,
                target.execution.short(),
                !target.label.is_empty(),
                !target.prompt.is_empty()
            );
        }
        state.remote_codex = view.into();
        assert_eq!(
            state.codex_rows().len(),
            state.recent.rows.len() + state.remote_codex.rows.len()
        );
        Ok(())
    }
}
