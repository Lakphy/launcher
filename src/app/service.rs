use super::*;
use serde_json::{Value, json};

#[derive(Default)]
pub(super) struct ServiceState {
    generation: u64,
    pending: bool,
    status: Value,
    update: Value,
    error: Option<String>,
    paused: bool,
    submitted: bool,
    retry: u32,
    last_seen: Option<String>,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum ServiceJob {
    Refresh,
    Check,
    Apply,
    Schedule,
    Cancel,
    Poll,
    Retry,
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or("—")
}

fn active(value: &Value) -> bool {
    (value["operationId"].is_string()
        || (value["requestId"].is_string() && value["state"] == "unknown"))
        && value["terminal"] != true
        && !matches!(
            value["state"].as_str(),
            Some("succeeded" | "cancelled" | "failed" | "rolledBack" | "needsRecovery") | None
        )
}

fn checked_update(mut value: Value) -> Value {
    // A second device can have booked a switch since this page was loaded.
    if active(&value["update"]) || value["update"]["state"] == "needsRecovery" {
        return value["update"].take();
    }
    value
}

fn service_issue(error: launcher_client::ProbeError) -> String {
    use launcher_client::ProbeError;
    match error {
        ProbeError::Timeout | ProbeError::Connection => "connectionFailed".into(),
        _ => error.to_string(),
    }
}

impl Launcher {
    pub(super) fn service_query(&mut self, job: ServiceJob, cx: &mut Context<Self>) {
        use ServiceJob::*;
        if self.service.pending || !self.daemon.is_remote() {
            return;
        }
        let tracking = active(&self.service.update);
        let selector = if self.service.update["operationId"].is_string() {
            json!({"type":"getUpdate","operationId":self.service.update["operationId"]})
        } else {
            json!({"type":"getUpdate","requestId":self.service.update["requestId"]})
        };
        let mut action = match job {
            Refresh | Retry => Value::Null,
            Check => json!({"type":"checkUpdate"}),
            Apply | Schedule => {
                let plan = &self.service.update;
                if !plan["planId"].is_string() || !plan["latestEligible"].is_string() {
                    return;
                }
                json!({"type":"applyUpdate","mode":if job==Apply{"now"}else{"whenIdle"},
                    "requestId":Uuid::new_v4(),"planId":plan["planId"],"targetVersion":plan["latestEligible"],
                    "targetDigest":plan["targetDigest"],"expectedBuildId":plan["expectedBuildId"]})
            }
            Poll => selector.clone(),
            Cancel => {
                json!({"type":"cancelUpdate","operationId":self.service.update["operationId"],"requestId":Uuid::new_v4()})
            }
        };
        let settled = !self.store.pending_remote_save(&self.state)
            && self
                .composer_draft_store
                .saved_through(self.composer_draft_save_generation)
            && !self.daemon.has_pending_settings()
            && self.submission_preparations.is_empty()
            && self.promptless_runtime_starts.is_empty();
        let idle = self
            .state
            .sessions
            .iter()
            .all(|session| !session.status.is_busy());
        if (matches!(job, Apply | Schedule) && !settled) || (job == Apply && !idle) {
            self.service.error = Some(tr!("daemon.service_busy"));
            cx.notify();
            return;
        }
        let paused = self.service.paused;
        let pause = job == Apply;
        if job == Check {
            self.service.update = Value::Null;
        }
        self.service.pending = true;
        self.service.generation += 1;
        self.service.error = None;
        let generation = self.service.generation;
        let daemon = self.daemon.clone();
        let original_request = action["requestId"].clone();
        let started = Instant::now();
        cx.notify();
        cx.spawn(async move |launcher, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    if job == Retry {
                        daemon.resume_connection();
                    }
                    let mut status = None;
                    let mut held = paused;
                    if action.is_null() {
                        let info = daemon.service_status().map_err(service_issue)?;
                        let managed = info.instance_id.is_some();
                        let update = info.update.clone();
                        status = Some(serde_json::to_value(info).map_err(|e| e.to_string())?);
                        if !managed || (update.is_some() && !tracking) {
                            return Ok((status, update.unwrap_or_default(), held));
                        }
                        action = selector;
                    }
                    if pause {
                        held = daemon.pause_for_update();
                        if !held && job == Apply {
                            return Err(tr!("daemon.service_busy"));
                        }
                        if held {
                            std::thread::sleep(Duration::from_millis(200));
                        }
                    }
                    let request_id = action["requestId"].clone();
                    let mut result = daemon.service_action(action);
                    if matches!(job, Apply | Schedule)
                        && matches!(
                            result,
                            Err(launcher_client::ProbeError::Timeout
                                | launcher_client::ProbeError::Connection)
                        )
                    {
                        result = daemon
                            .service_action(json!({"type":"getUpdate","requestId":request_id}));
                    }
                    let value = result.map_err(service_issue)?;
                    let value = if job == Check { checked_update(value) } else { value };
                    if let Some(code) = value["error"]["code"].as_str() {
                        return Err(code.to_owned());
                    }
                    if value["terminal"] == true && value["operationId"].is_string() && status.is_none() {
                        status = daemon.service_status().ok().and_then(|info| serde_json::to_value(info).ok());
                    }
                    Ok((status, value, held))
                })
                .await;
            let poll = launcher
                .update(cx, move |this, cx| {
                    if this.service.generation != generation {
                        return None;
                    }
                    this.service.pending = false;
                    // Management uses a separate endpoint. Connect explicit
                    // requests to the manager's durable phase changes. Only
                    // report the first poll failure during an outage.
                    if job != Poll || (result.is_err() && this.service.retry == 0) {
                        let mut event = launcher_diagnostics::Event::new("desktop.service_query");
                        event.operation = Some(match job {
                            Refresh => "refresh",
                            Check => "check_update",
                            Apply => "apply_update",
                            Schedule => "schedule_update",
                            Cancel => "cancel_update",
                            Poll => "poll",
                            Retry => "retry",
                        });
                        event.request = original_request.as_str().and_then(|id| Uuid::parse_str(id).ok());
                        event.elapsed_ms = Some(started.elapsed().as_millis() as u64);
                        if let Err(error) = &result {
                            event.classify_only(error);
                            event.warn();
                        } else {
                            event.emit();
                        }
                    }
                    match result {
                        Ok((status, update, held)) => {
                            if let Some(status) = status {
                                this.service.status = status;
                            }
                            this.service.paused = held;
                            this.service.update = update;
                            this.service.last_seen = Some(Local::now().format("%Y-%m-%d %H:%M:%S").to_string());
                            this.service.retry = 0;
                            if matches!(job, Apply | Schedule) {
                                this.service.submitted = true;
                            }
                        }
                        Err(error) => {
                            if matches!(error.as_str(), "connectionFailed" | "unknownOperation") && matches!(job, Apply | Schedule) {
                                // The manager may have accepted the operation before
                                // restarting. Resolve its original id, never resubmit.
                                this.service.update = json!({"requestId":original_request,"state":"unknown","canCancel":false});
                                this.service.paused = pause;
                                this.service.submitted = true;
                            }
                            this.service.error = Some(error);
                        }
                    }
                    let transient = this.service.error.as_deref() == Some("connectionFailed")
                        || (this.service.error.as_deref() == Some("unknownOperation") && this.service.retry < 4);
                    let poll = active(&this.service.update) && (this.service.error.is_none() || transient);
                    if transient {
                        this.service.retry = (this.service.retry + 1).min(5);
                    }
                    if !poll || this.service.retry >= 4 {
                        if this.service.paused || pause {
                            this.daemon.resume_connection();
                        }
                        this.service.paused = false;
                    }
                    if !poll {
                        this.service.submitted = false;
                    }
                    cx.notify();
                    poll.then(|| Duration::from_secs((3u64 << this.service.retry).min(30)))
                })
                .ok()
                .flatten();
            if let Some(delay) = poll {
                cx.background_executor().timer(delay).await;
                let _ = launcher.update(cx, |this, cx| {
                    if generation == this.service.generation
                        && (this.service.submitted || this.active_page == Some(AppPage::Daemon))
                    {
                        this.service_query(Poll, cx);
                    }
                });
            }
        })
        .detach();
    }

    pub(super) fn service_panel(&self, cx: &mut Context<Self>) -> AnyElement {
        use ServiceJob::*;
        let theme = Theme::current(cx);
        let status = &self.service.status;
        let update = &self.service.update;
        let planned = update["planId"].is_string() && update["latestEligible"].is_string();
        let mut content = div()
            .w_full()
            .mt(px(14.))
            .flex()
            .flex_col()
            .gap(px(8.))
            .text_size(tokens::font::subhead())
            .text_color(theme.text_secondary)
            .child(format!(
                "Daemon {}    Manager {}    CLI {}",
                text(status, "runningVersion"),
                text(status, "managerVersion"),
                text(status, "serverCliVersion")
            ))
            .child(format!(
                "{}   {}",
                text(status, "buildId"),
                text(status, "instanceId")
            ));
        if status["runningVersion"].is_null()
            && let Some(last) = status["lastHealthy"]["runningVersion"].as_str()
        {
            content = content.child(tr!("daemon.service_last_healthy", version = last));
        }
        if planned {
            content = content.child(tr!("daemon.service_confirm"));
        }
        if update["state"] == "unknown" && self.service.error.as_deref() != Some("unknownOperation")
        {
            content = content.child(tr!(
                "daemon.service_unknown",
                id = text(update, "requestId")
            ));
        }
        for key in ["targetVersion", "state", "error"] {
            if let Some(value) = update[key].as_str() {
                content = content.child(value.to_string());
            }
        }
        if let Some(blockers) = update["blockers"].as_array() {
            for blocker in blockers {
                content = content.child(format!(
                    "{} × {}",
                    text(blocker, "kind"),
                    blocker["count"].as_u64().unwrap_or(1)
                ));
            }
        }
        if update["updateAvailable"] == false {
            content = content.child(tr!("daemon.service_current"));
        }
        if let Some(error) = &self.service.error {
            content = content.child(if error == "updateSourceUnavailable" {
                tr!("daemon.service_source")
            } else if error == "unknownOperation" && update["requestId"].is_string() {
                tr!("daemon.service_unknown", id = text(update, "requestId"))
            } else if error == "connectionFailed" {
                tr!("daemon.service_unreachable")
            } else {
                error.clone()
            });
        }
        if let Some(seen) = &self.service.last_seen {
            content = content.child(tr!("daemon.service_last_seen", time = seen));
        }
        if self.service.paused {
            content = content.child(tr!("daemon.service_paused"));
        }
        if self.service.pending {
            content = content.child(tr!("daemon.service_loading"));
        }
        let generation = self.service.generation;
        let mut actions = div().flex().flex_wrap().gap(px(8.));
        for (id, label, job, enabled) in [
            (
                "service-refresh",
                tr!("daemon.service_refresh"),
                Refresh,
                true,
            ),
            (
                "service-check",
                tr!("daemon.service_check"),
                Check,
                status["instanceId"].is_string() && !active(update),
            ),
            (
                "service-apply",
                tr!("daemon.service_apply"),
                Apply,
                planned && update["canApplyNow"] == true,
            ),
            (
                "service-schedule",
                tr!("daemon.service_schedule"),
                Schedule,
                planned && update["canSchedule"] == true,
            ),
            (
                "service-cancel",
                tr!("daemon.service_cancel"),
                Cancel,
                active(update) && update["canCancel"] != false,
            ),
            (
                "service-retry",
                tr!("daemon.service_retry"),
                Retry,
                !self.service.paused,
            ),
        ] {
            if !enabled {
                continue;
            }
            let disabled = self.service.pending;
            actions = actions.child(
                button(
                    id,
                    ButtonVariant::Secondary,
                    ButtonSize::Md,
                    disabled,
                    &theme,
                )
                .when(!disabled, |button| {
                    button.on_activation(cx, move |this, _, cx| {
                        if generation == this.service.generation {
                            this.service_query(job, cx);
                        }
                    })
                })
                .child(label),
            );
        }
        content.child(actions).into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_tracks_an_existing_operation_instead_of_offering_a_second_switch() {
        let existing = json!({"operationId":"first","state":"waitingForIdle","canCancel":true});
        let plan = json!({"planId":"second","update":existing});
        assert_eq!(checked_update(plan), existing);
        let ready = json!({"planId":"next","update":{"state":"succeeded","terminal":true}});
        assert_eq!(checked_update(ready.clone()), ready);
        assert!(active(&json!({"requestId":"pending","state":"unknown"})));
        assert!(!active(&json!({"operationId":"done","state":"rolledBack"})));
    }
}
