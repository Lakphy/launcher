use super::{BUILD, HANDSHAKE, Host, VERSION};
use crate::coordinator::{blocking, report};
use anyhow::{Context, Result, ensure};
use futures_util::{SinkExt, StreamExt};
use launcher_client::{
    InstallationKind,
    management::{Action, MANAGEMENT_VERSION, Reply, Request, Status},
};
use launcher_diagnostics::Event;
use std::{
    collections::HashMap,
    net::IpAddr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

// Bound both request rate and accounting state. The handshake and connection
// semaphores independently cap concurrent work. Never expose instance metadata
// or force an expensive password check when rejecting excess requests.
type WarningKey = (&'static str, &'static str);

#[derive(Default)]
pub(super) struct Rates {
    traffic: Mutex<HashMap<IpAddr, (Instant, u32)>>,
    warnings: Mutex<HashMap<WarningKey, (Instant, usize)>>,
}
impl Rates {
    // Never key diagnostics by remote data. A bad client or a busy listener
    // can produce many failures per second, even before authentication.
    fn sample(&self, key: WarningKey, now: Instant) -> Option<usize> {
        let mut warnings = self.warnings.lock().ok()?;
        let Some((last, count)) = warnings.get_mut(&key) else {
            warnings.insert(key, (now, 0));
            return Some(1);
        };
        *count += 1;
        if now.saturating_duration_since(*last) < Duration::from_secs(30) {
            return None;
        }
        *last = now;
        Some(std::mem::take(count))
    }

    #[track_caller]
    pub(super) fn warn(&self, operation: &'static str, cause: &'static str) {
        if let Some(count) = self.sample((operation, cause), Instant::now()) {
            let mut event = Event::new("manager.gateway_warning");
            event.operation = Some(operation);
            event.cause = Some(cause);
            event.count = Some(count);
            event.warn();
        }
    }

    fn admit(&self, ip: IpAddr, now: Instant) -> bool {
        let Ok(mut map) = self.traffic.lock() else {
            return false;
        };
        let window = Duration::from_secs(10);
        if map.len() >= 1024 && !map.contains_key(&ip) {
            map.retain(|_, (start, _)| now.saturating_duration_since(*start) < window);
            if map.len() >= 1024 {
                return false;
            }
        }
        let entry = map.entry(ip).or_insert((now, 0));
        if now.saturating_duration_since(entry.0) >= window {
            *entry = (now, 0);
        }
        if entry.1 >= 80 {
            return false;
        }
        entry.1 += 1;
        true
    }
}
use std::sync::atomic::Ordering;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpStream,
    time::timeout,
};
use tokio_tungstenite::{
    accept_hdr_async_with_config, client_async,
    tungstenite::{
        Message,
        handshake::server::{Request as Upgrade, Response},
        http::StatusCode,
        protocol::WebSocketConfig,
    },
};

pub(crate) async fn manage(host: &Host, request: Request) -> Reply {
    let Request {
        management_protocol,
        token,
        instance_id,
        action,
    } = request;
    let id = host.config.instance_id;
    let Ok(_permit) = host.management.try_acquire() else {
        // Do not invalidate credentials on transient saturation or disclose
        // instance metadata before authenticating the caller.
        return Reply::Result(serde_json::json!({"schema":1,"error":{"code":"busy"}}));
    };
    if let Action::RedeemInvite { credential } = action {
        if instance_id != Some(id) || management_protocol != MANAGEMENT_VERSION {
            return Reply::AuthenticationFailed;
        }
        let access = host.access.clone();
        let _guard = host.authorization.lock().await;
        if host.maintenance.load(Ordering::Acquire) {
            return Reply::AuthenticationFailed;
        }
        return match blocking(move || access.redeem(&token, &credential)).await {
            Ok(value) => Reply::Result(report(Ok(value), id)),
            Err(_) => Reply::AuthenticationFailed,
        };
    }
    let Some(user) = host.access.identify(token, true).await else {
        return Reply::AuthenticationFailed;
    };
    if instance_id.is_some_and(|expected| expected != host.config.instance_id) {
        return Reply::InstanceMismatch;
    }
    if management_protocol != MANAGEMENT_VERSION {
        return Reply::Incompatible;
    }
    if !matches!(action, Action::GetStatus) {
        if instance_id != Some(id) {
            return Reply::InstanceMismatch;
        }
        let operation = match &action {
            Action::CheckUpdate { .. } => "check_update",
            Action::ApplyUpdate { .. } => "apply_update",
            Action::CancelUpdate { .. } => "cancel_update",
            Action::GetUpdate { .. } => "get_update",
            _ => "device_management",
        };
        let result = host.action(user, action).await;
        if let Err(error) = &result {
            host.rates
                .warn(operation, crate::coordinator::public_error(error));
        }
        return Reply::Result(report(result, id));
    }
    let current = host.endpoint();
    let info = match current {
        Some(worker) => worker
            .probe()
            .await
            .inspect_err(|error| {
                host.rates.warn("worker_probe", super::cause(error));
            })
            .ok(),
        None => None,
    };
    let mut status = Status::from_daemon(info.filter(|i| i.instance_id == Some(id)));
    if let Ok(mut last) = host.last_healthy.lock() {
        if let (Some(version), Some(build), Some(epoch)) =
            (&status.running_version, &status.build_id, status.epoch)
        {
            *last = Some(launcher_client::management::HealthyWorker {
                running_version: version.clone(),
                build_id: build.clone(),
                epoch,
                checked_at: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs(),
            });
        }
        status.last_healthy = last.clone();
    }
    status.instance_id = Some(host.config.instance_id);
    status.installation_kind = Some(InstallationKind::Managed);
    status.manager_version = Some(VERSION.into());
    status.manager_build_id = Some(BUILD.into());
    status.management_protocol = Some(MANAGEMENT_VERSION);
    status.server_cli_version = Some(host.cli_version.clone());
    status.server_cli_build_id = Some(host.cli_build.clone());
    let root = host.root.clone();
    let snapshot = blocking(move || {
        if !root.join("updates/journal.json").try_exists()? {
            return Ok(None);
        }
        Ok(Some(launcher_manager::updates::get(&root, None, None)?))
    })
    .await;
    status.update = match snapshot {
        Ok(Some(v)) => Some(report(Ok(v), id)),
        Ok(None) => None,
        Err(_) => {
            host.rates.warn("get_status", "journal_unavailable");
            Some(serde_json::json!({"state":"needsRecovery"}))
        }
    };
    status.capabilities.extend(
        [
            "getStatus",
            "checkUpdate",
            "applyUpdate",
            "getUpdate",
            "cancelUpdate",
            "devicePairing",
        ]
        .map(str::to_owned),
    );
    Reply::Status(Box::new(status))
}

fn route(request: &Upgrade, origins: &[String]) -> Option<bool> {
    let headers = request.headers();
    let native = headers
        .get("x-launcher-client")
        .is_some_and(|v| v == "native");
    if headers.get_all("origin").iter().count() > 1 {
        return None;
    }
    if let Some(origin) = headers.get("origin") {
        if !native && !origins.iter().any(|o| o == origin) {
            return None;
        }
    }
    if request.uri().query().is_some()
        && !(request.uri().path() == "/web/v1"
            && matches!(request.uri().query(), Some("remember" | "resume")))
    {
        return None;
    }
    match request.uri().path() {
        "/manage/v1" => Some(true),
        "/v1" => Some(false),
        "/web/v1" if headers.contains_key("origin") && !native => Some(false),
        _ => None,
    }
}

pub async fn serve<S: AsyncRead + AsyncWrite + Unpin>(stream: S, host: Arc<Host>, peer: IpAddr) {
    let mut stage = "handshake";
    if let Err(error) = proxy(stream, &host, peer, &mut stage).await {
        host.rates.warn(stage, super::cause(&error));
    }
}

async fn proxy<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    host: &Host,
    peer: IpAddr,
    stage: &mut &'static str,
) -> Result<()> {
    let mut management = false;
    let mut remember = false;
    let mut web = false;
    let mut resume = false;
    let config = WebSocketConfig::default()
        .max_frame_size(Some(65536))
        .max_message_size(Some(65536));
    let (mut socket, first) = timeout(HANDSHAKE, async {
        let mut socket = accept_hdr_async_with_config(
            stream,
            |req: &Upgrade, res: Response| {
                if let Some(is_management) = route(req, &host.config.allowed_origins) {
                    management = is_management;
                    web = req.uri().path() == "/web/v1";
                    remember = req.uri().query() == Some("remember");
                    resume = req.uri().query() == Some("resume");
                    Ok(res)
                } else {
                    *stage = "route";
                    Err(tokio_tungstenite::tungstenite::http::Response::builder()
                        .status(StatusCode::FORBIDDEN)
                        .body(None)
                        .unwrap())
                }
            },
            Some(config),
        )
        .await?;
        let frame = socket.next().await.context("no hello")??;
        Ok::<_, anyhow::Error>((socket, frame))
    })
    .await??;
    let Message::Text(body) = first else {
        host.rates.warn("handshake", "expected_text");
        return Ok(());
    };
    if (management || web) && !host.rates.admit(peer, Instant::now()) {
        host.rates.warn("handshake", "rate_limited");
        return Ok(());
    }
    if management {
        *stage = "manage";
        let reply = manage(host, serde_json::from_str(&body)?).await;
        match &reply {
            Reply::AuthenticationFailed => host.rates.warn("manage", "authentication"),
            Reply::InstanceMismatch => host.rates.warn("manage", "instance_mismatch"),
            Reply::Incompatible => host.rates.warn("manage", "protocol_mismatch"),
            Reply::Result(value) if value["error"]["code"] == "busy" => {
                host.rates.warn("manage", "busy")
            }
            _ => {}
        }
        timeout(
            HANDSHAKE,
            socket.send(Message::text(serde_json::to_string(&reply)?)),
        )
        .await??;
        return Ok(());
    }
    // v9 waits for the server hello before sending requests. Only the initial
    // credential is translated. After that, both sides speak the same framed
    // protocol and the proxy needs no transcript-sized buffers or JSON copies.
    *stage = "hello";
    let mut hello: serde_json::Value = serde_json::from_str(&body)?;
    ensure!(hello["type"] == "hello", "expected handshake");
    let changed = host.access.watch();
    let token = hello["token"].as_str().unwrap_or("").to_owned();
    let user = host.access.identify(token, web && !resume).await;
    let denied = match user.as_ref() {
        None => Some("authentication failed"),
        Some(_)
            if hello.get("expectedInstanceId").is_some_and(|expected| {
                expected
                    .as_str()
                    .and_then(|s| uuid::Uuid::parse_str(s).ok())
                    != Some(host.config.instance_id)
            }) =>
        {
            Some("instance mismatch")
        }
        Some(_) if host.maintenance.load(Ordering::Acquire) => Some("maintenance in progress"),
        Some(identity) if resume && identity.expires.is_none() => Some("authentication failed"),
        Some(identity) if remember && identity.expires.is_some() => Some("authentication failed"),
        _ => None,
    };
    if let Some(message) = denied {
        host.rates.warn(
            if web { "web" } else { "native" },
            match message {
                "instance mismatch" => "instance_mismatch",
                "maintenance in progress" => "maintenance",
                _ => "authentication",
            },
        );
        timeout(
            HANDSHAKE,
            socket.send(Message::text(
                serde_json::json!({"type":"rejected","message":message}).to_string(),
            )),
        )
        .await??;
        return Ok(());
    }
    let identity = user.context("authentication failed")?;
    let object = hello.as_object_mut().context("invalid hello")?;
    object.remove("gatewayTicket");
    if remember {
        *stage = "remember";
        let access = host.access.clone();
        let owner = identity.clone();
        let ticket = blocking(move || access.remember(&owner)).await?;
        object.insert(
            "gatewayTicket".to_owned(),
            serde_json::Value::String(ticket),
        );
    }
    let Some(endpoint) = host.worker.borrow().clone() else {
        host.rates.warn("worker_lookup", "worker_unavailable");
        return Ok(());
    };
    hello["token"] = serde_json::Value::String(endpoint.token);
    *stage = "worker_connect";
    let mut upstream = timeout(HANDSHAKE, async {
        let local = TcpStream::connect(endpoint.address).await?;
        local.set_nodelay(true)?;
        let (mut ws, _) = client_async(format!("ws://{}/v1", endpoint.address), local).await?;
        ws.send(Message::text(serde_json::to_string(&hello)?))
            .await?;
        Ok::<_, anyhow::Error>(ws)
    })
    .await??;
    *stage = "forward";
    tokio::select! {
        result = tokio::io::copy_bidirectional(socket.get_mut(),upstream.get_mut()) => { result?; }
        _ = host.access.clone().revoked(changed,identity) => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn warnings_are_bounded_independently_by_operation_and_cause() {
        let now = Instant::now();
        let rates = Rates::default();
        let key = ("manage", "authentication");
        assert_eq!(rates.sample(key, now), Some(1));
        for _ in 0..100 {
            assert_eq!(rates.sample(key, now), None);
        }
        assert_eq!(rates.sample(("manage", "busy"), now), Some(1));
        assert_eq!(rates.sample(("web", "authentication"), now), Some(1));
        assert_eq!(rates.sample(key, now + Duration::from_secs(30)), Some(101));
        assert_eq!(rates.sample(key, now + Duration::from_secs(60)), Some(1));
    }

    #[test]
    fn traffic_limits_are_isolated_and_expire() {
        let now = Instant::now();
        let rates = Rates::default();
        let ip = IpAddr::from([127, 0, 0, 1]);
        for _ in 0..80 {
            assert!(rates.admit(ip, now));
        }
        assert!(!rates.admit(ip, now));
        assert!(rates.admit(IpAddr::from([127, 0, 0, 2]), now));
        assert!(rates.admit(ip, now + Duration::from_secs(10)));
    }

    #[test]
    fn route_checks_origins_for_both_protocols() {
        for path in ["/v1", "/web/v1", "/manage/v1"] {
            let origin = "https://launcher.test";
            let request = Upgrade::builder()
                .uri(path)
                .header("Origin", origin)
                .body(())
                .unwrap();
            assert!(route(&request, &[]).is_none());
            assert_eq!(
                route(&request, &[origin.into()]),
                Some(path == "/manage/v1")
            );
        }
    }
}
