//! Keep the process-wide log writer isolated from the other transport tests.
use anyhow::{Result, bail};
use launcher_client::DaemonClient;
use launcher_core::{Backend, Command, EventSink, Request, ResponsePayload, ServerOptions, serve};
use serde_json::Value;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::{fs, net::TcpListener, thread};
use uuid::Uuid;

struct Synthetic;

impl Backend for Synthetic {
    fn handle(&self, request: Request, _: EventSink) -> Result<ResponsePayload> {
        match request.command {
            Command::Prompt { .. } => Ok(ResponsePayload::Ack),
            _ => bail!("permission denied"),
        }
    }
}

#[test]
fn controls_and_rejected_reads_correlate_across_the_socket_without_payloads() -> Result<()> {
    let root = std::env::temp_dir().join(Uuid::new_v4().to_string());
    launcher_diagnostics::start_in("test", "1", Some(root.clone()));
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let address = listener.local_addr()?.to_string();
    let stop = Arc::new(AtomicBool::new(false));
    let shutdown = stop.clone();
    let server = thread::spawn(move || {
        serve(
            listener,
            "private-credential".into(),
            Arc::new(Synthetic),
            shutdown,
            ServerOptions::default(),
        )
    });
    let client = DaemonClient::connect(&address, "private-credential".into())?;
    let (session_id, runtime, turn) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let command = Command::Prompt {
        prompt: "private-prompt".into(),
        turn_id: Some(turn),
        message_id: None,
        context: None,
    };
    smol::block_on(client.request_control(session_id, runtime, command)?)?;
    assert!(
        client
            .request(
                Uuid::nil(),
                Uuid::nil(),
                Command::HydrateSession { session_id }
            )
            .is_err()
    );
    drop(client);
    stop.store(true, Ordering::Release);
    server.join().unwrap()?;
    launcher_diagnostics::finish();
    let path = fs::read_dir(root.join("test"))?.next().unwrap()?.path();
    let log = fs::read_to_string(path)?;
    fs::remove_dir_all(root)?;
    assert!(!log.contains("private-"));
    let rows = log
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<Vec<Value>, _>>()?;
    let find = |name: &str| rows.iter().find(|row| row["name"] == name).unwrap();
    let opened = find("connection.opened");
    assert!(opened["connection"].is_string());
    assert_eq!(
        opened["connection"],
        find("connection.accepted")["connection"]
    );
    let completed = rows
        .iter()
        .find(|row| row["name"] == "rpc.client_completed" || row["name"] == "rpc.client_slow")
        .unwrap();
    assert!(completed["request"].is_string());
    for row in [find("rpc.client_started"), find("rpc.completed"), completed] {
        assert_eq!(row["operation"], "Prompt");
        assert_eq!(row["runtime"], runtime.to_string());
        assert_eq!(row["turn"], turn.to_string());
        assert_eq!(row["session"], session_id.to_string());
        assert_eq!(row["connection"], opened["connection"]);
        assert_eq!(row["request"], completed["request"]);
    }
    for row in [find("rpc.failed"), find("rpc.client_failed")] {
        assert_eq!(row["session"], session_id.to_string());
        assert_eq!(row["request"], find("rpc.failed")["request"]);
        assert_eq!(row["cause"], "permission_denied");
        assert_eq!(row["level"], "error");
    }
    assert!(find("rpc.failed")["wait_ms"].is_number());
    Ok(())
}
