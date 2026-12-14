//! Authenticated management v1 stays independent of the business protocol.
use crate::client::{connect_probe, probe_url, time_left};
use crate::{DaemonClient, DaemonInfo, InstallationKind, ProbeError};
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};
use tungstenite::Message;
use uuid::Uuid;

pub const MANAGEMENT_VERSION: u32 = 1;

/// No Debug implementation. A management envelope contains a bearer secret.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Request {
    pub management_protocol: u32,
    pub token: String,
    pub instance_id: Option<Uuid>,
    #[serde(flatten)]
    pub action: Action,
}

#[derive(Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum Action {
    GetStatus,
    CheckUpdate {
        target_version: Option<String>,
    },
    ApplyUpdate {
        request_id: Uuid,
        plan_id: Uuid,
        target_version: String,
        target_digest: String,
        expected_build_id: String,
        mode: String,
    },
    GetUpdate {
        operation_id: Option<Uuid>,
        request_id: Option<Uuid>,
    },
    CancelUpdate {
        operation_id: Uuid,
        request_id: Uuid,
    },
    CreateInvite {
        code: String,
    },
    RedeemInvite {
        credential: String,
    },
    ListDevices,
    RevokeDevice {
        device_id: Uuid,
    },
    RotateToken {
        credential: String,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "type", content = "result")]
pub enum Reply {
    Status(Box<Status>),
    Result(serde_json::Value),
    AuthenticationFailed,
    InstanceMismatch,
    Incompatible,
}

/// No token, Web login ticket, or server-selected error text is exposed.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_healthy: Option<HealthyWorker>,
    pub instance_id: Option<Uuid>,
    pub installation_kind: Option<InstallationKind>,
    pub management_protocol: Option<u32>,
    pub manager_version: Option<String>,
    pub manager_build_id: Option<String>,
    pub server_cli_version: Option<String>,
    pub server_cli_build_id: Option<String>,
    pub protocol_version: Option<u32>,
    pub daemon_version: Option<String>,
    pub running_version: Option<String>,
    pub build_id: Option<String>,
    pub epoch: Option<Uuid>,
    pub capabilities: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update: Option<serde_json::Value>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HealthyWorker {
    pub running_version: String,
    pub build_id: String,
    pub epoch: Uuid,
    pub checked_at: u64,
}

impl Status {
    pub fn from_daemon(info: Option<DaemonInfo>) -> Self {
        Self {
            last_healthy: None,
            instance_id: None,
            update: None,
            management_protocol: None,
            manager_version: None,
            manager_build_id: None,
            server_cli_version: None,
            server_cli_build_id: None,
            installation_kind: info.as_ref().and_then(|d| d.installation_kind),
            protocol_version: info.as_ref().map(|d| d.protocol_version),
            daemon_version: info.as_ref().map(|d| d.daemon_version.clone()),
            running_version: info.as_ref().and_then(|d| d.release_version.clone()),
            build_id: info.as_ref().and_then(|d| d.build_id.clone()),
            epoch: info.as_ref().and_then(|d| d.epoch),
            capabilities: info.map(|d| d.capabilities).unwrap_or_default(),
        }
    }
}

pub fn status(
    address: &str,
    token: &str,
    expected: Option<Uuid>,
    timeout: Duration,
) -> Result<Status, ProbeError> {
    match exchange(address, token, expected, Action::GetStatus, timeout)? {
        Reply::Status(info) => Ok(*info),
        _ => Err(ProbeError::InvalidResponse),
    }
}

/// Mutations always require a previously authenticated, pinned instance.
pub fn action(
    address: &str,
    token: &str,
    instance_id: Uuid,
    action: serde_json::Value,
    timeout: Duration,
) -> Result<serde_json::Value, ProbeError> {
    let operation: Action =
        serde_json::from_value(action).map_err(|_| ProbeError::InvalidResponse)?;
    match exchange(address, token, Some(instance_id), operation, timeout)? {
        Reply::Result(info)
            if info
                .get("instanceId")
                .and_then(|v| v.as_str())
                .and_then(|s| Uuid::parse_str(s).ok())
                == Some(instance_id) =>
        {
            Ok(info)
        }
        Reply::Result(_) => Err(ProbeError::InstanceMismatch),
        _ => Err(ProbeError::InvalidResponse),
    }
}

fn exchange(
    address: &str,
    token: &str,
    expected: Option<Uuid>,
    action: Action,
    timeout: Duration,
) -> Result<Reply, ProbeError> {
    let mut url = probe_url(address)?;
    url.set_path("/manage/v1");
    if token.is_empty() {
        return Err(ProbeError::Authentication);
    }
    let deadline = Instant::now()
        .checked_add(timeout)
        .ok_or(ProbeError::Timeout)?;
    let mut socket = match connect_probe(url, deadline) {
        // Only a real 404 permits the old v9 handshake. Never downgrade a
        // pinned host on auth failure, timeout or an unexpected TLS response.
        Err(ProbeError::NotManaged)
            if expected.is_none() && matches!(action, Action::GetStatus) =>
        {
            let hello = DaemonClient::probe(address, token, time_left(deadline)?)?;
            if hello.installation_kind == Some(InstallationKind::Managed) {
                return Err(ProbeError::NotManaged);
            }
            return Ok(Reply::Status(Box::new(Status::from_daemon(Some(hello)))));
        }
        other => other?,
    };
    let query = Request {
        action,
        management_protocol: MANAGEMENT_VERSION,
        token: token.to_owned(),
        instance_id: expected,
    };
    let message = serde_json::to_string(&query).map_err(|_| ProbeError::InvalidResponse)?;
    socket
        .send(Message::Text(message.into()))
        .map_err(|_| ProbeError::Connection)?;
    let frame = socket
        .read()
        .map_err(|e| crate::client::probe_failure(&e.into()))?;
    let _ = socket.close(None);
    let Message::Text(body) = frame else {
        return Err(ProbeError::InvalidResponse);
    };
    match serde_json::from_str(&body).map_err(|_| ProbeError::InvalidResponse)? {
        Reply::AuthenticationFailed => Err(ProbeError::Authentication),
        Reply::InstanceMismatch => Err(ProbeError::InstanceMismatch),
        Reply::Incompatible => Err(ProbeError::Protocol),
        Reply::Result(info)
            if info.get("instanceId").is_none() && info["error"]["code"] == "busy" =>
        {
            Err(ProbeError::Connection)
        }
        reply @ Reply::Result(_) => Ok(reply),
        Reply::Status(info) => {
            if info.management_protocol != Some(MANAGEMENT_VERSION) {
                return Err(ProbeError::Protocol);
            }
            if info.instance_id.is_none() || expected.is_some() && expected != info.instance_id {
                return Err(ProbeError::InstanceMismatch);
            }
            Ok(Reply::Status(info))
        }
    }
}
