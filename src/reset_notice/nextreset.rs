use super::*;

pub(super) const CODEX_STATUS: &str = "https://nextreset.net/api/status";
const CODEX_HISTORY: &str = "https://nextreset.net/api/resets";
pub(super) const ANTIGRAVITY_SITE: &str = "https://nextreset.org/antigravity-reset/";
const AG_STATUS: &str = "https://nextreset.org/api/v1/antigravity/status.json";
const AG_HISTORY: &str = "https://nextreset.org/api/v1/antigravity/events.json";
const AG_INTERVAL: f64 = 300.;

fn translated(event: &Value, field: &str, language: &str) -> String {
    string(&event[field], language)
}

fn codex_event(event: &Value) -> Option<DynamicEvent> {
    let id = string(event, "id");
    let at = timestamp(&event["announcedAt"])?;
    let url = string(event, "sourceUrl");
    if id.is_empty() || !trusted(&url) {
        return None;
    }
    let wording = if event["sourceExcerpt"]["en"].is_string() {
        "sourceExcerpt"
    } else {
        "summary"
    };
    Some(DynamicEvent {
        id,
        at,
        kind: string(event, "kind"),
        author: "Tibo (@thsottiaux)".into(),
        text: translated(event, wording, "en"),
        translation: translated(event, wording, "zh"),
        observed: false,
    })
}

fn codex_notice(event: &Value, at: f64, completed: bool) -> Option<Notice> {
    let activity = codex_event(event)?;
    let kind = if activity.kind == "banked" {
        "reset_card"
    } else {
        "usage_reset"
    };
    Some(Notice {
        id: activity.id,
        at,
        completed,
        announced_at: activity.at,
        kind: kind.into(),
        bound: codex_bound(&activity.text),
        summary: translated(event, "summary", "en"),
        posts: vec![Post {
            author: activity.author,
            original: activity.text,
            translation: activity.translation,
            url: string(event, "sourceUrl"),
            observed: false,
        }],
        ..Default::default()
    })
}

fn codex_status(data: &Value, at: f64) -> Result<View> {
    ensure!(data.get("scheduled").is_some(), "Missing scheduled field");
    let checked_at = timestamp(&data["meta"]["checked_at"]).context("Missing snapshot time")?;
    let mut view = View {
        checked_at,
        upstream_stale: data["meta"]["fresh"] != true,
        ..Default::default()
    };
    let scheduled = &data["scheduled"];
    if let Some(time) = timestamp(&scheduled["scheduledFor"]).filter(|time| *time > at) {
        let event = &scheduled["event"];
        if matches!(event["kind"].as_str(), Some("regular" | "banked")) && event["scope"] == "broad"
        {
            view.current = codex_notice(event, time, false);
        }
    }
    for key in ["latest_confirmed_reset", "latest_broad_reset"] {
        let event = &data[key];
        if let Some(time) = timestamp(&event["announcedAt"]) {
            view.history.extend(codex_notice(event, time, true));
        }
    }
    for event in [&data["latest_update"], &scheduled["event"]] {
        view.events.extend(codex_event(event));
    }
    Ok(view)
}

fn ag_document(data: &Value) -> Result<()> {
    ensure!(
        data["schemaVersion"] == "1.0" && data["productId"] == "antigravity",
        "Unsupported Antigravity data"
    );
    Ok(())
}

fn ag_post(evidence: &Value) -> Option<Post> {
    let author = evidence["author"].as_str()?;
    if !matches!(author, "_mohansolo" | "kevinhou22") {
        return None;
    }
    let id = evidence["postId"].as_str()?;
    if id.is_empty() || id.len() > 32 || !id.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let url = format!("https://x.com/{author}/status/{id}");
    (evidence["sourceUrl"] == url).then(|| Post {
        author: format!("@{author}"),
        original: string(evidence, "text"),
        url,
        ..Default::default()
    })
}

fn ag_notice(event: &Value) -> Option<Notice> {
    let id = string(event, "eventId");
    if id.is_empty()
        || event["productId"] != "antigravity"
        || event["eventType"] != "extra_public_reset"
    {
        return None;
    }
    let announced_at = timestamp(&event["announcementAt"])?;
    let completed = event["lifecycle"] == "confirmed";
    let at = if completed {
        timestamp(&event["confirmedAt"])?
    } else {
        timestamp(&event["expectedAt"]).unwrap_or(0.)
    };
    let posts: Vec<_> = event["evidence"]
        .as_array()?
        .iter()
        .rev()
        .filter_map(ag_post)
        .take(2)
        .collect();
    let summary = posts.first()?.original.clone();
    Some(Notice {
        id,
        at,
        announced_at,
        completed,
        summary,
        posts,
        kind: "usage_reset".into(),
        ..Default::default()
    })
}

fn add_ag_event(view: &mut View, event: &Value) {
    let Some(notice) = ag_notice(event) else {
        return;
    };
    let post = &notice.posts[0];
    let kind = match (notice.completed, event["lifecycle"].as_str()) {
        (true, _) => "ag_confirmed",
        (_, Some("expired_unconfirmed")) => "ag_expired",
        _ => "ag_announcement",
    };
    let model_scope = match event["modelScope"]["kind"].as_str() {
        Some("explicit_models") => event["modelScope"]["models"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .take(4)
            .collect::<Vec<_>>()
            .join(", "),
        Some("all_models") => "All models".into(),
        _ => String::new(),
    };
    let description = if model_scope.is_empty() {
        post.original.clone()
    } else {
        format!("{model_scope} · {}", post.original)
    };
    view.events.push(DynamicEvent {
        id: notice.id.clone(),
        kind: kind.into(),
        at: if notice.completed {
            notice.at
        } else {
            notice.announced_at
        },
        author: post.author.clone(),
        text: clip(&description, 600),
        observed: notice.completed,
        ..Default::default()
    });
    if notice.completed {
        view.history.push(notice);
    }
}

fn ag_status(data: &Value, at: f64) -> Result<View> {
    ag_document(data)?;
    ensure!(
        data.get("nextAnnounced").is_some(),
        "Missing nextAnnounced field"
    );
    let checked_at = timestamp(&data["asOf"]).context("Missing snapshot time")?;
    let mut view = View {
        checked_at,
        antigravity_feed: true,
        upstream_stale: data["freshness"] != "fresh",
        ..Default::default()
    };
    let upcoming = &data["nextAnnounced"];
    if matches!(
        upcoming["lifecycle"].as_str(),
        Some("announced" | "rolling_out")
    ) && timestamp(&upcoming["expiresAt"]).is_none_or(|expires| expires > at)
    {
        view.current = ag_notice(upcoming).filter(|notice| notice.at > at);
    }
    add_ag_event(&mut view, &data["latestConfirmed"]);
    add_ag_event(&mut view, upcoming);
    Ok(view)
}

fn add_history(view: &mut View, data: &Value) -> Result<()> {
    let key = if view.antigravity_feed {
        ag_document(data)?;
        "events"
    } else {
        "data"
    };
    let events = data[key].as_array().context("Missing history array")?;
    if view.antigravity_feed {
        for event in events.iter().take(128) {
            add_ag_event(view, event);
        }
    } else {
        view.events
            .extend(events.iter().take(128).filter_map(codex_event));
    }
    Ok(())
}

fn read_feed(
    previous: &View,
    antigravity: bool,
    etags: &mut HashMap<String, String>,
    stop: &AtomicBool,
    requested: Option<&Mutex<Settings>>,
    at: f64,
) -> View {
    let (status_url, history_url) = if antigravity {
        (AG_STATUS, AG_HISTORY)
    } else {
        (CODEX_STATUS, CODEX_HISTORY)
    };
    let mut read = |url: &str, conditional: bool| -> Result<Option<Value>> {
        allow_request(Source::NextReset, stop, requested)?;
        if !conditional {
            etags.remove(url);
        }
        let parse = response(url, etags, stop)?
            .map(|bytes| serde_json::from_slice(&bytes))
            .transpose();
        if parse.is_err() {
            etags.remove(url);
        }
        Ok(parse?)
    };
    let status = read(status_url, previous.error.is_empty()).and_then(|data| {
        data.map(|data| {
            if antigravity {
                ag_status(&data, at)
            } else {
                codex_status(&data, at)
            }
        })
        .transpose()
    });
    let mut view = match status {
        Ok(Some(mut updated)) => {
            let history = read(history_url, false).and_then(|data| {
                add_history(&mut updated, &data.context("Missing history response")?)
            });
            if let Err(error) = history {
                updated.events.extend(previous.events.iter().cloned());
                updated.history.extend(previous.history.iter().cloned());
                updated.error = format!("History: {error:#}");
            }
            updated
        }
        Ok(None) => previous.clone(),
        Err(error) => {
            let mut retained = previous.clone();
            retained.error = format!("{error:#}");
            retained
        }
    };
    let mut keys = HashSet::new();
    view.events.retain(|event| keys.insert(event.id.clone()));
    view.events.sort_by(|a, b| b.at.total_cmp(&a.at));
    view.events.truncate(20);
    view.history = keep_recent(std::mem::take(&mut view.history), view.current.as_ref());
    view.attempted_at = at;
    view
}

pub(super) fn fetch(
    previous: &View,
    etags: &mut HashMap<String, String>,
    stop: &AtomicBool,
    requested: Option<&Mutex<Settings>>,
    at: f64,
) -> Result<View> {
    let mut codex = read_feed(previous, false, etags, stop, requested, at);
    let empty = View {
        antigravity_feed: true,
        ..Default::default()
    };
    let previous_ag = previous.antigravity.as_deref().unwrap_or(&empty);
    let mut ag = if (0.0..AG_INTERVAL).contains(&(at - previous_ag.attempted_at)) {
        previous_ag.clone()
    } else {
        read_feed(previous_ag, true, etags, stop, requested, at)
    };
    let minutes = requested.map_or(5, |settings| settings.lock().unwrap().check_minutes);
    let next_tick = at + (minutes * 60) as f64;
    let ticks = ((ag.attempted_at + AG_INTERVAL - next_tick) / (minutes * 60) as f64)
        .ceil()
        .max(0.);
    ag.next_check_at = next_tick + ticks * (minutes * 60) as f64;
    codex.antigravity = Some(Box::new(ag));
    Ok(codex)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_only_counts_structured_confirmations_and_fresh_schedules() {
        let event = json!({"id":"1","announcedAt":"2026-11-26T07:00:00Z","kind":"banked",
            "scope":"broad","sourceUrl":"https://x.com/thsottiaux/status/1","summary":{"en":"By 08:00"}});
        let mut data = json!({"latest_update":event,"scheduled":{"event":event,"scheduledFor":null},
            "meta":{"fresh":true,"checked_at":"2026-11-26T07:05:00Z"}});
        let now = timestamp(&data["meta"]["checked_at"]).unwrap();
        let view = codex_status(&data, now).unwrap();
        assert!(view.history.is_empty() && view.current.is_none());
        data["scheduled"]["scheduledFor"] = json!("2026-11-26T08:00:00Z");
        let view = codex_status(&data, now).unwrap();
        assert_eq!(view.active(now).unwrap().bound, Bound::Before);
        assert!(view.active(now + 46. * 60.).is_none());
        data["meta"]["fresh"] = json!(false);
        assert!(codex_status(&data, now).unwrap().active(now).is_none());
    }

    #[test]
    fn antigravity_uses_confirmation_time_and_ignores_api_rollover() {
        let event = json!({"eventId":"ag-1","productId":"antigravity","eventType":"extra_public_reset",
            "lifecycle":"confirmed","announcementAt":"2026-11-26T07:19:00Z","confirmedAt":"2026-11-26T07:28:00Z",
            "evidence":[{"postId":"2","author":"kevinhou22","sourceUrl":"https://x.com/kevinhou22/status/2","text":"Enjoy the reset"}]});
        let data = json!({"schemaVersion":"1.0","productId":"antigravity","freshness":"fresh",
            "asOf":"2026-11-26T08:00:00Z","latestConfirmed":event,"nextAnnounced":null});
        let now = timestamp(&data["asOf"]).unwrap();
        let view = ag_status(&data, now).unwrap();
        assert_eq!(
            view.history[0].at,
            timestamp(&event["confirmedAt"]).unwrap()
        );
        assert_eq!(view.events[0].kind, "ag_confirmed");
        assert!(view.current.is_none());
        assert!(ag_status(&json!({"product":"google_gemini","schedule":{"next_daily_reset_at":"2026-11-27T08:00:00Z"}}), now).is_err());
    }
}
