//! Optional HTTP preview ingress. A separate wildcard TLS virtual host forwards
//! HTTP/1.1 (including upgrades) to this loopback listener. No control socket,
//! control credentials, or control-origin assets are served on this listener.
use super::EventSink;
use crate::WorkspaceResult;
use anyhow::{Context, bail, ensure};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{Semaphore, watch};
use tokio::time::timeout;
use tokio_rustls::{TlsConnector, rustls};
use url::{Host, Url};
use uuid::Uuid;

const TTL: u32 = 600;
const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_HEADER: usize = 32768;
const COOKIE: &str = "__Host-launcher-preview";

struct Grant {
    owner: u64,
    target: Url,
    host: String,
    address: SocketAddr,
    ticket: Option<Uuid>,
    session: Uuid,
    expires: Instant,
    // Dropping the sender also cuts off active responses and HMR sockets.
    cancel: watch::Sender<()>,
}

type Grants = Arc<Mutex<HashMap<Uuid, Grant>>>;

pub(super) struct Service {
    domain: String,
    grants: Grants,
    reserved: [u16; 3],
}

impl Service {
    pub(super) fn configured(
        control: u16,
        shutdown: Arc<AtomicBool>,
    ) -> anyhow::Result<Option<Self>> {
        let Ok(domain) = std::env::var("LAUNCHER_PREVIEW_DOMAIN") else {
            return Ok(None);
        };
        let domain = domain.trim().to_ascii_lowercase();
        ensure!(
            domain.contains('.')
                && domain.len() <= 210
                && domain.split('.').all(|part| !part.is_empty()
                    && part.len() <= 63
                    && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')),
            "Set LAUNCHER_PREVIEW_DOMAIN to the isolated wildcard zone without scheme or port"
        );
        let port: u16 = std::env::var("LAUNCHER_PREVIEW_PORT")
            .context("Set LAUNCHER_PREVIEW_PORT for the isolated ingress")?
            .parse()?;
        ensure!(
            port > 1023 && port != control,
            "Invalid preview listener port"
        );
        let gateway = std::env::var("LAUNCHER_MANAGER_BOUND_PORT")
            .ok()
            .and_then(|value| value.parse::<u16>().ok())
            .unwrap_or(0);
        ensure!(
            port != gateway,
            "Preview listener conflicts with the management port"
        );
        let listener = std::net::TcpListener::bind(("127.0.0.1", port))?;
        listener.set_nonblocking(true)?;
        let grants = Grants::default();
        let active = grants.clone();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        std::thread::Builder::new().name("launcher-preview".into()).spawn(move || {
            runtime.block_on(async move {
                let Ok(server) = tokio::net::TcpListener::from_std(listener) else { return };
                let mut tick = tokio::time::interval(Duration::from_secs(1));
                let slots = Arc::new(Semaphore::new(96));
                while !shutdown.load(Ordering::Acquire) {
                    tokio::select! {
                        _ = tick.tick() => { active.lock().retain(|_, g| g.expires > Instant::now()); }
                        connection = server.accept() => {
                            let Ok((socket,_)) = connection else { break };
                            let Ok(permit) = slots.clone().try_acquire_owned() else { continue };
                            let active = active.clone();
                            tokio::spawn(async move {
                                let _permit = permit;
                                let _ = serve(socket, &active).await;
                            });
                        }
                    }
                }
            });
        })?;
        Ok(Some(Self {
            domain,
            grants,
            reserved: [control, port, gateway],
        }))
    }

    pub(super) fn disconnect(&self, owner: u64) {
        self.grants.lock().retain(|_, grant| grant.owner != owner);
    }

    fn open(&self, owner: u64, raw: &str) -> anyhow::Result<WorkspaceResult> {
        let (target, address) = destination(raw, self.reserved)?;
        let id = Uuid::new_v4();
        let ticket = Uuid::new_v4();
        let host = format!("{}.{}", id.simple(), self.domain);
        let url = format!("https://{host}/.launcher-open/{ticket}");
        let mut grants = self.grants.lock();
        grants.retain(|_, g| g.expires > Instant::now());
        ensure!(
            grants.len() < 64,
            "Close a preview or wait for it to expire"
        );
        grants.insert(
            id,
            Grant {
                owner,
                target,
                address,
                host,
                ticket: Some(ticket),
                session: Uuid::new_v4(),
                expires: Instant::now() + Duration::from_secs(TTL.into()),
                cancel: watch::channel(()).0,
            },
        );
        Ok(WorkspaceResult::ServicePreview {
            preview_id: id,
            url,
            expires_in: TTL,
        })
    }
}

impl EventSink {
    pub(crate) fn open_preview(&self, url: &str) -> anyhow::Result<WorkspaceResult> {
        let service = self
            .hub
            .previews
            .as_ref()
            .context("No isolated preview site configured")?;
        let owner = self
            .subscriber_id
            .context("Preview requires a connected viewer")?;
        // Order registration against Subscription::drop, including late queued clicks.
        let state = self.hub.state.lock();
        ensure!(
            state.subscribers.contains_key(&owner),
            "Preview connection closed"
        );
        service.open(owner, url)
    }

    pub(crate) fn close_preview(&self, id: Uuid) -> anyhow::Result<()> {
        if let Some(service) = &self.hub.previews {
            let owner = self.subscriber_id.context("Missing viewer")?;
            let mut grants = service.grants.lock();
            if grants.get(&id).is_some_and(|g| g.owner == owner) {
                grants.remove(&id);
            }
        }
        Ok(())
    }
}

fn destination(raw: &str, reserved: [u16; 3]) -> anyhow::Result<(Url, SocketAddr)> {
    ensure!(
        raw.len() <= 8192 && !raw.chars().any(char::is_control),
        "Invalid development URL"
    );
    let target = Url::parse(raw)?;
    ensure!(
        matches!(target.scheme(), "http" | "https")
            && target.username().is_empty()
            && target.password().is_none(),
        "Choose a loopback web service"
    );
    let ip: IpAddr = match target.host() {
        Some(Host::Domain(name))
            if name.trim_end_matches('.') == "localhost"
                || name.trim_end_matches('.').ends_with(".localhost") =>
        {
            std::net::Ipv4Addr::LOCALHOST.into()
        }
        Some(Host::Ipv6(ip))
            if ip
                .to_ipv4_mapped()
                .is_some_and(|mapped| mapped.is_loopback()) =>
        {
            ip.into()
        }
        Some(Host::Ipv4(ip)) if ip.is_loopback() => ip.into(),
        Some(Host::Ipv6(ip)) if ip.is_loopback() => ip.into(),
        _ => bail!("Only loopback web services can be previewed"),
    };
    let port = target
        .port()
        .context("Specify a development service port")?;
    ensure!(
        port > 1023 && !reserved.contains(&port),
        "This service port cannot be previewed"
    );
    Ok((target, SocketAddr::new(ip, port)))
}

enum Action {
    Redirect(String),
    Forward {
        head: Vec<u8>,
        address: SocketAddr,
        tls: Option<String>,
        upgrade: bool,
        cancel: watch::Receiver<()>,
    },
}

fn authorize(head: &[u8], grants: &Grants) -> anyhow::Result<Action> {
    let mut headers = [httparse::EMPTY_HEADER; 96];
    let mut req = httparse::Request::new(&mut headers);
    ensure!(
        req.parse(head)? == httparse::Status::Complete(head.len()),
        "Invalid request framing"
    );
    let method = req.method.context("Missing method")?;
    let path = req.path.context("Missing path")?;
    ensure!(
        matches!(method, "GET" | "HEAD") && path.starts_with('/') && !path.starts_with("//"),
        "Read-only preview"
    );
    let field = |key: &str| {
        req.headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case(key))
            .and_then(|h| std::str::from_utf8(h.value).ok())
    };
    ensure!(
        !req.headers
            .iter()
            .any(|h| h.name.eq_ignore_ascii_case("service-worker")),
        "No persistent workers"
    );
    let host = field("host").context("Missing preview host")?;
    let id = Uuid::parse_str(host.split('.').next().unwrap_or(""))?;
    let mut active = grants.lock();
    let grant = active.get_mut(&id).context("Expired preview")?;
    ensure!(
        host == grant.host && grant.expires > Instant::now(),
        "Expired preview"
    );
    if let Some(ticket) = grant.ticket
        && path == format!("/.launcher-open/{ticket}")
    {
        grant.ticket = None;
        let suffix = &grant.target[url::Position::BeforePath..];
        // Absolute to the preview origin, even for a path starting with //.
        return Ok(Action::Redirect(format!(
            "HTTP/1.1 303 See Other\r\nLocation: https://{host}{suffix}\r\nSet-Cookie: {COOKIE}={}; Secure; HttpOnly; SameSite=Lax; Path=/; Max-Age={TTL}\r\nReferrer-Policy: no-referrer\r\nCache-Control: no-store\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
            grant.session
        )));
    }
    ensure!(
        grant.ticket.is_none()
            && field("cookie").is_some_and(|cookies| cookies
                .split(';')
                .any(|pair| pair.trim() == format!("{COOKIE}={}", grant.session))),
        "Invalid preview cookie"
    );
    let origin = format!("https://{host}");
    ensure!(
        field("origin").is_none_or(|o| o == origin),
        "Unexpected origin"
    );
    let upgrade = field("upgrade").is_some_and(|u| u.eq_ignore_ascii_case("websocket"));
    ensure!(
        !upgrade || field("origin") == Some(origin.as_str()),
        "Missing WebSocket origin"
    );
    let authority = &grant.target[url::Position::BeforeHost..url::Position::AfterPort];
    let mut request = format!("{method} {path} HTTP/1.1\r\nHost: {authority}\r\n");
    if upgrade {
        request.push_str(&format!(
            "Connection: Upgrade\r\nUpgrade: websocket\r\nOrigin: {}://{authority}\r\n",
            grant.target.scheme()
        ));
    } else {
        request.push_str("Connection: close\r\n");
    }
    // Never forward authentication, cookies, proxy, body or hop-by-hop headers.
    for header in req.headers.iter() {
        let name = header.name.to_ascii_lowercase();
        if matches!(
            name.as_str(),
            "accept"
                | "accept-language"
                | "accept-encoding"
                | "if-none-match"
                | "if-modified-since"
                | "range"
                | "user-agent"
        ) || (upgrade
            && matches!(
                name.as_str(),
                "sec-websocket-key"
                    | "sec-websocket-version"
                    | "sec-websocket-protocol"
                    | "sec-websocket-extensions"
            ))
        {
            request.push_str(&format!(
                "{}: {}\r\n",
                name,
                std::str::from_utf8(header.value)?
            ));
        }
    }
    request.push_str("\r\n");
    Ok(Action::Forward {
        head: request.into_bytes(),
        address: grant.address,
        tls: (grant.target.scheme() == "https").then(|| {
            grant
                .target
                .host_str()
                .unwrap()
                .trim_matches(['[', ']'])
                .to_owned()
        }),
        upgrade,
        cancel: grant.cancel.subscribe(),
    })
}

async fn read_head<T: AsyncRead + Unpin>(input: &mut T) -> anyhow::Result<(Vec<u8>, Vec<u8>)> {
    let mut bytes = Vec::new();
    let mut block = [0; 4096];
    loop {
        let start = bytes.len().saturating_sub(3);
        let n = input.read(&mut block).await?;
        ensure!(n > 0, "Incomplete headers");
        bytes.extend_from_slice(&block[..n]);
        if let Some(index) = bytes[start..].windows(4).position(|w| w == b"\r\n\r\n") {
            ensure!(start + index + 4 <= MAX_HEADER, "Headers too large");
            let tail = bytes.split_off(start + index + 4);
            return Ok((bytes, tail));
        }
        ensure!(bytes.len() < MAX_HEADER, "Headers too large");
    }
}

async fn serve(mut device: TcpStream, grants: &Grants) -> anyhow::Result<()> {
    let (head, tail) = timeout(TIMEOUT, read_head(&mut device)).await??;
    if !tail.is_empty() {
        return Ok(());
    }
    let action = match authorize(&head, grants) {
        Ok(action) => action,
        Err(_) => {
            device
                .write_all(
                    b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                )
                .await?;
            return Ok(());
        }
    };
    match action {
        Action::Redirect(reply) => device.write_all(reply.as_bytes()).await?,
        Action::Forward {
            head,
            address,
            tls,
            upgrade,
            mut cancel,
        } => {
            let proxy = async {
                let upstream = timeout(TIMEOUT, TcpStream::connect(address)).await??;
                if let Some(host) = tls {
                    let cfg = tokio::task::spawn_blocking(|| {
                        let mut roots = rustls::RootCertStore::empty();
                        roots.add_parsable_certificates(
                            rustls_native_certs::load_native_certs().certs,
                        );
                        // Match the TLS backend used by the management gateway.
                        #[expect(deprecated, reason = "ring lacks post-quantum key exchange")]
                        let provider = rustls::crypto::ring::default_provider();
                        rustls::ClientConfig::builder_with_provider(Arc::new(provider))
                            .with_safe_default_protocol_versions()
                            .map(|builder| {
                                builder.with_root_certificates(roots).with_no_client_auth()
                            })
                    })
                    .await??;
                    let tls = TlsConnector::from(Arc::new(cfg));
                    let secure =
                        timeout(TIMEOUT, tls.connect(host.try_into()?, upstream)).await??;
                    exchange(device, secure, &head, upgrade).await
                } else {
                    exchange(device, upstream, &head, upgrade).await
                }
            };
            tokio::select! { _ = cancel.changed() => {}, result = proxy => result? }
        }
    }
    Ok(())
}

async fn exchange<T: AsyncRead + AsyncWrite + Unpin>(
    mut device: TcpStream,
    mut server: T,
    head: &[u8],
    upgrade: bool,
) -> anyhow::Result<()> {
    server.write_all(head).await?;
    let (headers, tail) = timeout(TIMEOUT, read_head(&mut server)).await??;
    let mut fields = [httparse::EMPTY_HEADER; 96];
    let mut res = httparse::Response::new(&mut fields);
    ensure!(
        res.parse(&headers)?.is_complete(),
        "Invalid service response"
    );
    let code = res.code.context("Missing status")?;
    ensure!(code >= 200 || (code == 101 && upgrade), "Invalid upgrade");
    let mut out = format!(
        "HTTP/1.1 {code} {}\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\n",
        res.reason.unwrap_or("")
    );
    for h in res.headers.iter() {
        let key = h.name.to_ascii_lowercase();
        if matches!(
            key.as_str(),
            "set-cookie"
                | "cache-control"
                | "referrer-policy"
                | "connection"
                | "refresh"
                | "clear-site-data"
                | "service-worker-allowed"
        ) {
            continue;
        }
        let value = std::str::from_utf8(h.value)?;
        if key == "location" {
            ensure!(
                value.starts_with('/') && !value.starts_with("//") && !value.contains('\\'),
                "Redirect leaves preview origin"
            );
        }
        out.push_str(&format!("{key}: {value}\r\n"));
    }
    out.push_str(if code == 101 {
        "Connection: Upgrade\r\n\r\n"
    } else {
        "Connection: close\r\n\r\n"
    });
    device.write_all(out.as_bytes()).await?;
    device.write_all(&tail).await?;
    if code == 101 {
        tokio::io::copy_bidirectional(&mut device, &mut server).await?;
    } else {
        tokio::io::copy(&mut server, &mut device).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn service() -> Service {
        Service {
            domain: "preview.example".into(),
            grants: Grants::default(),
            reserved: [4021, 4022, 4023],
        }
    }

    #[test]
    fn host_preview_is_loopback_only_and_cannot_target_management() {
        let service = service();
        for uri in [
            "file:///tmp/file",
            "http://localhost:4021",
            "https://127.0.0.1:4022",
            "http://localhost:4023",
            "http://localhost@elsewhere.example:3010",
            "https://example.org:3000",
            "https://[::1]:80",
            "http://0.0.0.0:3000",
            "http://127.0.0.1:80",
        ] {
            assert!(service.open(1, uri).is_err(), "{uri}");
        }
        assert!(service.open(1, "https://[::1]:8020/").is_ok());
        for url in [
            "http://localhost.:8020",
            "http://app.localhost:8020",
            "http://[::ffff:127.0.0.1]:8020",
        ] {
            assert!(service.open(1, url).is_ok(), "{url}");
        }
    }

    #[test]
    fn preview_ticket_is_single_use_and_live_websockets_are_revocable() {
        let service = service();
        let WorkspaceResult::ServicePreview {
            url, preview_id, ..
        } = service.open(1, "http://localhost:3000/index?x=1").unwrap()
        else {
            panic!()
        };
        let url = Url::parse(&url).unwrap();
        let host = url.host_str().unwrap();
        let request = format!("GET {} HTTP/1.1\r\nHost: {host}\r\n\r\n", url.path());
        let Action::Redirect(reply) = authorize(request.as_bytes(), &service.grants).unwrap()
        else {
            panic!()
        };
        assert!(reply.contains(&format!("Location: https://{host}/index?x=1")));
        assert!(authorize(request.as_bytes(), &service.grants).is_err());
        let cookie = reply
            .split("Set-Cookie: ")
            .nth(1)
            .unwrap()
            .split(';')
            .next()
            .unwrap();
        let ws = format!(
            "GET /hmr HTTP/1.1\r\nHost: {host}\r\nUpgrade: websocket\r\nOrigin: https://{host}\r\nCookie: {cookie}\r\nAuthorization: Private\r\n\r\n"
        );
        assert!(authorize(ws.replace(cookie, "unrelated").as_bytes(), &service.grants).is_err());
        let Action::Forward {
            head,
            cancel,
            upgrade,
            ..
        } = authorize(ws.as_bytes(), &service.grants).unwrap()
        else {
            panic!()
        };
        let head = String::from_utf8(head).unwrap();
        assert!(upgrade && head.contains("Host: localhost:3000") && head.starts_with("GET /hmr"));
        assert!(!head.contains("Private") && !head.contains(cookie));
        assert!(cancel.has_changed().is_ok());
        service.grants.lock().remove(&preview_id);
        assert!(cancel.has_changed().is_err());
        assert!(authorize(ws.as_bytes(), &service.grants).is_err());
    }

    #[test]
    fn actual_preview_relays_http_and_websocket_then_disconnects_only_its_owner() {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            timeout(Duration::from_secs(8), async {
                use tokio::net::TcpListener;
                let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let ingress = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let ingress_addr = ingress.local_addr().unwrap();
                let service = service();
                let WorkspaceResult::ServicePreview {url,preview_id,..} =
                    service.open(14,&format!("http://{}/app",upstream.local_addr().unwrap())).unwrap()
                else {panic!()};
                let url = Url::parse(&url).unwrap();
                let host = url.host_str().unwrap();
                let grants = service.grants.clone();
                let proxy = tokio::spawn(async move {
                    for _ in 0..4 {
                        let (stream,_) = ingress.accept().await.unwrap();
                        serve(stream,&grants).await.unwrap();
                    }
                });
                let dev_server = tokio::spawn(async move {
                    let (mut http,_) = upstream.accept().await.unwrap();
                    let (request,_) = read_head(&mut http).await.unwrap();
                    let request = String::from_utf8(request).unwrap();
                    assert!(request.starts_with("GET /app HTTP"));
                    assert!(!request.contains(COOKIE));
                    http.write_all(b"HTTP/1.1 200 OK\r\nSet-Cookie: leak=1\r\nContent-Length: 4\r\n\r\nhost").await.unwrap();
                    drop(http);
                    let (mut ws,_) = upstream.accept().await.unwrap();
                    let (request,_) = read_head(&mut ws).await.unwrap();
                    assert!(request.starts_with(b"GET /hmr HTTP"));
                    ws.write_all(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n").await.unwrap();
                    let mut buf = [0; 2];
                    ws.read_exact(&mut buf).await.unwrap();
                    ws.write_all(&buf).await.unwrap();
                    assert_eq!(ws.read(&mut buf).await.unwrap(), 0);
                });
                let fetch = |request:String| async move {
                    let mut s = TcpStream::connect(ingress_addr).await.unwrap();
                    s.write_all(request.as_bytes()).await.unwrap();
                    let mut response = String::new();
                    s.read_to_string(&mut response).await.unwrap();
                    response
                };
                let redirect = fetch(format!("GET {} HTTP/1.1\r\nHost: {host}\r\n\r\n",url.path())).await;
                let cookie = redirect.split("Set-Cookie: ").nth(1).unwrap().split(';').next().unwrap();
                let get = format!("GET /app HTTP/1.1\r\nHost: {host}\r\nCookie: {cookie}\r\n\r\n");
                let page = fetch(get.clone()).await;
                assert!(page.ends_with("host") && !page.contains("leak"));
                let mut ws = TcpStream::connect(ingress_addr).await.unwrap();
                ws.write_all(format!("GET /hmr HTTP/1.1\r\nHost: {host}\r\nUpgrade: websocket\r\nOrigin: https://{host}\r\nCookie: {cookie}\r\n\r\n").as_bytes()).await.unwrap();
                assert!(read_head(&mut ws).await.unwrap().0.starts_with(b"HTTP/1.1 101"));
                service.disconnect(7);
                ws.write_all(b"ok").await.unwrap();
                let mut buf = [0;2];
                ws.read_exact(&mut buf).await.unwrap();
                assert_eq!(&buf,b"ok");
                service.grants.lock().get_mut(&preview_id).unwrap().expires = Instant::now();
                assert!(authorize(get.as_bytes(), &service.grants).is_err());
                service.disconnect(14);
                assert_eq!(ws.read(&mut buf).await.unwrap(),0);
                assert!(fetch(get).await.starts_with("HTTP/1.1 403"));
                dev_server.await.unwrap();
                proxy.await.unwrap();
            }).await.unwrap()
        });
    }
}
