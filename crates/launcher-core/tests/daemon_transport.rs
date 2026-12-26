//! Real loopback WebSockets and Rust client, no provider, storage or desktop.
//! Run the manual benchmark with
//! cargo test --release -p launcher-core --test daemon_transport small_rpc -- --ignored --nocapture
use anyhow::{Context, Result, bail, ensure};
use launcher_client::DaemonClient;
use launcher_core::{Backend, EventSink, ServerOptions, serve};
use launcher_protocol::{
    ClientMessage, Command, DaemonSettings, PROTOCOL_VERSION, ReplayCursor, Request,
    ResponsePayload, WireDriverEvent, WireDriverStartOptions,
};
use serde_json::json;
use std::{
    net::TcpListener,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Instant,
};
use uuid::Uuid;

struct Synthetic;

impl Backend for Synthetic {
    fn handle(&self, request: Request, events: EventSink) -> Result<ResponsePayload> {
        match request.command {
            Command::GetSettings => Ok(ResponsePayload::Settings {
                settings: DaemonSettings::default(),
            }),
            Command::ReadBlob { reference } if reference == "large" => {
                Ok(ResponsePayload::BlobData {
                    // Base64 makes this payload exceed the v9 48 MiB frame limit.
                    bytes: vec![0xa5; 37 * 1024 * 1024],
                })
            }
            Command::Start { .. } => Ok(ResponsePayload::Started {
                supports_steer: true,
            }),
            Command::Prompt { prompt, .. } => {
                // Synchronous on purpose. The reply follows the last event on
                // this socket, so the tests never depend on sleeps or pacing.
                for i in 1..=prompt.parse::<usize>()? {
                    events.send(WireDriverEvent::new("textDelta", json!(i.to_string())))?;
                }
                Ok(ResponsePayload::Ack)
            }
            _ => bail!("unexpected synthetic command"),
        }
    }
}

fn with_server(check: impl FnOnce(&str, &str) -> Result<()>) -> Result<()> {
    with_backend(Arc::new(Synthetic), check)
}

fn with_backend(
    backend: Arc<dyn Backend>,
    check: impl FnOnce(&str, &str) -> Result<()>,
) -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let address = listener.local_addr()?.to_string();
    let token = Uuid::new_v4().simple().to_string();
    let stop = Arc::new(AtomicBool::new(false));
    let shutdown = stop.clone();
    let secret = token.clone();
    let server = thread::spawn(move || {
        serve(
            listener,
            secret,
            backend,
            shutdown,
            ServerOptions::default(),
        )
    });
    let result = check(&address, &token);
    stop.store(true, Ordering::Release);
    server.join().expect("transport server panicked")?;
    result
}

fn get_settings(client: &DaemonClient) -> Result<()> {
    ensure!(matches!(
        client.request(Uuid::nil(), Uuid::nil(), Command::GetSettings)?,
        ResponsePayload::Settings { .. }
    ));
    Ok(())
}

#[test]
#[ignore = "manual loopback latency measurement, run in release mode"]
fn small_rpc_latency() -> Result<()> {
    with_server(|address, token| {
        for round in 1..=3 {
            let client = DaemonClient::connect(address, token.into())?;
            for _ in 0..10 {
                get_settings(&client)?;
            }
            let mut samples = Vec::with_capacity(1000);
            for _ in 0..1000 {
                let start = Instant::now();
                get_settings(&client)?;
                samples.push(start.elapsed().as_secs_f64() * 1000.0);
            }
            client.shutdown();
            samples.sort_by(f64::total_cmp);
            let percentile = |p: usize| samples[(samples.len() * p).div_ceil(100) - 1];
            println!(
                "{}",
                json!({
                    "metric": "loopback.getSettings", "unit": "ms", "round": round,
                    "n": samples.len(), "p50": percentile(50), "p95": percentile(95),
                    "p99": percentile(99),
                })
            );
        }
        Ok(())
    })
}

fn check_replay(sessions: usize, events_per_session: usize) -> Result<()> {
    with_server(|address, token| {
        let live = DaemonClient::connect(address, token.into())?;
        let mut runtimes = Vec::new();
        for _ in 0..sessions {
            let sid = Uuid::new_v4();
            let rid = Uuid::new_v4();
            let stream = live.subscribe(sid, rid);
            let options = WireDriverStartOptions {
                provider: "codex".into(),
                binary: "synthetic".into(),
                cwd: Default::default(),
                mode: "fullAccess".into(),
                model: None,
                reasoning_effort: None,
                service_tier: None,
                context_window: None,
                agent_preset: None,
                computer_use_enabled: false,
                provider_cursor: None,
            };
            live.request(sid, rid, Command::Start { options })?;
            live.request(
                sid,
                rid,
                Command::Prompt {
                    context: None,
                    prompt: events_per_session.to_string(),
                    turn_id: None,
                    message_id: None,
                },
            )?;
            let events = stream.try_iter().collect::<Vec<_>>();
            ensure!(events.len() == events_per_session, "incomplete live stream");
            for (i, event) in events.iter().enumerate() {
                ensure!(event.sequence == (i + 1) as u64);
                ensure!(event.event.payload == (i + 1).to_string());
            }
            runtimes.push((sid, rid));
        }
        live.shutdown();

        let late = DaemonClient::connect(address, token.into())?;
        let streams = runtimes
            .iter()
            .map(|&(sid, rid)| late.subscribe(sid, rid))
            .collect::<Vec<_>>();
        // Incoming controls may run during replay, but their responses follow
        // the snapshot. A response is a barrier even for an omitted stream.
        get_settings(&late)?;
        let mut received = 0;
        let mut complete = true;
        for stream in streams {
            let events = stream.try_iter().collect::<Vec<_>>();
            received += events.len();
            complete &= events.len() == events_per_session
                && events.iter().enumerate().all(|(i, e)| {
                    e.sequence == (i + 1) as u64 && e.event.payload == (i + 1).to_string()
                });
            println!(
                "{}",
                json!({
                    "metric": "lateReplay", "expected": events_per_session, "n": events.len(),
                    "first": events.first().map(|e| e.sequence), "last": events.last().map(|e| e.sequence),
                })
            );
        }
        late.shutdown();
        let expected = sessions * events_per_session;
        ensure!(
            complete,
            "replay incomplete or out of order: {received}/{expected} events"
        );
        Ok(())
    })
}

#[test]
fn live_and_replayed_events_match() -> Result<()> {
    check_replay(2, 32)
}

#[test]
fn replay_recovers_3000_deltas() -> Result<()> {
    check_replay(1, 3000)
}

#[test]
fn replay_recovers_nine_full_journals() -> Result<()> {
    check_replay(9, 2048)
}

#[test]
fn resume_with_400_historical_cursors() -> Result<()> {
    with_server(|address, token| {
        let epoch = Uuid::new_v4();
        let cursors = (0..400)
            .map(|_| ReplayCursor {
                session_id: Uuid::new_v4(),
                runtime_id: Uuid::new_v4(),
                epoch,
                sequence: 1,
            })
            .collect::<Vec<_>>();
        let hello = ClientMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_id: Uuid::new_v4(),
            token: token.into(),
            resume_from: cursors.clone(),
            resume_pages: None,
            probe_only: None,
            supports_resync: None,
            expected_instance_id: None,
            expected_store_id: None,
            supports_chunks: None,
            supports_provider_receipts: None,
            supports_daemon_runtime: None,
            transfer_only: None,
        };
        let bytes = serde_json::to_vec(&hello)?.len();
        let resumed = DaemonClient::connect_with_resume(address, token.into(), cursors);
        println!(
            "{}",
            json!({
                "metric": "resume", "n": 400, "legacyHelloBytes": bytes, "accepted": resumed.is_ok(),
            })
        );
        let client = resumed.context("could not resume with 400 historical cursors")?;
        get_settings(&client)?;
        client.shutdown();
        Ok(())
    })
}

#[test]
fn negotiated_chunking_reassembles_large_blob_and_keeps_the_socket_usable() -> Result<()> {
    with_server(|address, token| {
        let client = DaemonClient::connect(address, token.into())?;
        ensure!(
            client
                .daemon_info()
                .capabilities
                .iter()
                .any(|cap| cap == "responseChunks")
        );
        let ResponsePayload::BlobData { bytes } = client.request(
            Uuid::nil(),
            Uuid::nil(),
            Command::ReadBlob {
                reference: "large".into(),
            },
        )?
        else {
            bail!("unexpected response")
        };
        ensure!(bytes.len() == 37 * 1024 * 1024 && bytes.iter().all(|b| *b == 0xa5));
        get_settings(&client)
    })
}

/// Count time from writing an inbound control to its delivery to the backend,
/// independently of the acknowledgements queued behind the large download.
/// Throttle reads to a 10 Mbit/s link without changing host network settings.
#[test]
#[ignore = "manual throttled full-duplex benchmark, run in release mode"]
fn controls_during_download() -> Result<()> {
    use std::sync::mpsc;
    use std::time::Duration;
    use tungstenite::Message;
    struct Sink(mpsc::Sender<(Uuid, Instant)>);
    impl Backend for Sink {
        fn handle(&self, request: Request, _: EventSink) -> Result<ResponsePayload> {
            match request.command {
                Command::ReadBlob { .. } => Ok(ResponsePayload::BlobData {
                    bytes: vec![7; 6 * 1024 * 1024],
                }),
                Command::Cancel | Command::Respond { .. } => {
                    self.0.send((request.request_id, Instant::now()))?;
                    Ok(ResponsePayload::Ack)
                }
                _ => bail!("unexpected command"),
            }
        }
    }
    let (tx, rx) = mpsc::channel();
    with_backend(Arc::new(Sink(tx)), |addr, token| {
        let tcp = std::net::TcpStream::connect(addr)?;
        tcp.set_nodelay(true)?;
        tcp.set_read_timeout(Some(Duration::from_secs(10)))?;
        let (mut socket, _) = tungstenite::client(format!("ws://{addr}/v1"), tcp)?;
        let hello = json!({"type":"hello","clientId":Uuid::new_v4(),"token":token,"protocolVersion":PROTOCOL_VERSION,
             "resumeFrom":[],"supportsChunks":true,"supportsResync":true});
        socket.send(Message::text(hello.to_string()))?;
        let status: serde_json::Value = serde_json::from_str(socket.read()?.to_text()?)?;
        ensure!(status["type"] == "hello");
        let sid = Uuid::new_v4();
        let rid = Uuid::new_v4();
        let frame = |id, command| {
            serde_json::to_string(&ClientMessage::Request(Request {
                request_id: id,
                session_id: sid,
                runtime_id: rid,
                command,
            }))
            .map(Message::text)
        };
        let blob = Uuid::new_v4();
        socket.send(frame(
            blob,
            Command::ReadBlob {
                reference: "bulk".into(),
            },
        )?)?;
        let start = Instant::now();
        let mut bytes = 0usize;
        let mut sent = std::collections::HashMap::new();
        let mut completed = 0;
        loop {
            let msg = socket.read()?;
            bytes += msg.len();
            let response: serde_json::Value = serde_json::from_str(msg.to_text()?)?;
            if response["type"] == "response" {
                completed += 1;
                continue;
            }
            ensure!(response["type"] == "responseChunk" && response["requestId"] == json!(blob));
            if response["last"] == true {
                break;
            }
            let deadline = start + Duration::from_secs_f64(bytes as f64 / 1_250_000.);
            thread::sleep(deadline.saturating_duration_since(Instant::now()));
            let id = Uuid::new_v4();
            let cancel = sent.len() % 2 == 0;
            let control = if cancel {
                Command::Cancel
            } else {
                Command::Respond {
                    request_id: "pending".to_owned(),
                    option_id: "allow".to_owned(),
                }
            };
            let control = frame(id, control)?;
            sent.insert(id, (Instant::now(), cancel));
            socket.send(control)?;
        }
        let mut runs = [Vec::new(), Vec::new()];
        let count = sent.len();
        ensure!(count >= 100);
        while completed < count {
            let ack: serde_json::Value = serde_json::from_str(socket.read()?.to_text()?)?;
            ensure!(ack["outcome"]["status"] == "ok");
            completed += 1;
        }
        for _ in 0..count {
            let (id, end) = rx.recv_timeout(Duration::from_secs(5))?;
            let (begin, cancel) = sent.remove(&id).context("duplicate control")?;
            runs[usize::from(cancel)].push((end - begin).as_secs_f64() * 1000.);
        }
        for (label, mut samples) in ["respond", "cancel"].into_iter().zip(runs) {
            samples.sort_by(f64::total_cmp);
            let pct = |q: usize| samples[(samples.len() * q).div_ceil(100) - 1];
            println!(
                "{}",
                json!({"metric":label,"unit":"ms","n":samples.len(),"p50":pct(50),"p95":pct(95),"p99":pct(99)})
            );
            ensure!(pct(95) <= 100.0, "control delivery exceeded 100 ms");
        }
        Ok(())
    })
}
