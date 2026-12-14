//! Serve the bundled SPA and its same-origin socket on the exposed daemon port.
use std::collections::HashSet;
use std::fs::File;
use std::io::{self, Write};
use std::net::{Shutdown, TcpStream};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};
use launcher_protocol::web_password::WebPassword;
use parking_lot::Mutex;
use tungstenite::handshake::machine::{HandshakeMachine, RoundResult, StageResult};
use tungstenite::handshake::server::{Request, create_response, write_response};
use tungstenite::http::header::{HOST, ORIGIN, UPGRADE};
use tungstenite::protocol::{Role, WebSocket, WebSocketConfig};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum WebLogin {
    Password,
    Remember,
    Resume,
}

#[derive(Debug)]
pub struct WebUi {
    assets: PathBuf,
    files: HashSet<String>,
    password: WebPassword,
    // Bound both password guessing and concurrent CPU spent deriving keys.
    retry_after: Mutex<Option<Instant>>,
}

impl WebUi {
    pub fn new(assets: PathBuf, password: WebPassword) -> anyhow::Result<Self> {
        ensure!(
            assets.join("index.html").is_file(),
            "bundled Web UI is missing"
        );
        let mut files = HashSet::new();
        for entry in
            std::fs::read_dir(assets.join("assets")).context("missing bundled web assets")?
        {
            let entry = entry?;
            if entry.file_type()?.is_file() {
                files.insert(
                    entry
                        .file_name()
                        .into_string()
                        .map_err(|_| anyhow::anyhow!("invalid web asset name"))?,
                );
            }
        }
        Ok(Self {
            assets,
            files,
            password,
            retry_after: Mutex::new(None),
        })
    }

    /// Successful password-only and resumed logins need no new ticket.
    pub(crate) fn login(
        &self,
        mode: WebLogin,
        daemon_secret: &str,
        credential: &str,
    ) -> Result<Option<String>, ()> {
        let now = chrono::Utc::now().timestamp();
        if mode == WebLogin::Resume {
            return self
                .password
                .accepts_session(daemon_secret, credential, now)
                .then_some(None)
                .ok_or(());
        }
        if !self.authenticate_password(credential) {
            return Err(());
        }
        Ok((mode == WebLogin::Remember).then(|| self.password.issue_session(daemon_secret, now)))
    }

    fn authenticate_password(&self, candidate: &str) -> bool {
        let mut retry_after = self.retry_after.lock();
        if retry_after.is_some_and(|time| time > Instant::now()) {
            return false;
        }
        let valid = self.password.matches(candidate);
        *retry_after = (!valid).then(|| Instant::now() + Duration::from_secs(1));
        valid
    }

    pub(crate) fn accept(
        &self,
        stream: TcpStream,
        config: WebSocketConfig,
        allowed_origins: &HashSet<String>,
    ) -> anyhow::Result<Option<(WebSocket<TcpStream>, Option<WebLogin>)>> {
        stream.set_write_timeout(Some(Duration::from_secs(5)))?;
        // Reuse tungstenite's bounded HTTP/1.1 GET parser before choosing between
        // an asset and a protocol upgrade. Native clients keep their /v1 policy.
        let mut reader = HandshakeMachine::start_read(stream);
        let (mut stream, request) = loop {
            match reader.single_round::<Request>()? {
                RoundResult::Incomplete(next) => reader = next,
                RoundResult::StageFinished(StageResult::DoneReading {
                    stream,
                    result,
                    tail,
                }) => {
                    ensure!(tail.is_empty(), "unexpected data after HTTP request");
                    break (stream, result);
                }
                _ => bail!("incomplete HTTP request"),
            }
        };
        if !request.headers().contains_key(UPGRADE) {
            self.serve_asset(&mut stream, request.uri().path())?;
            // Signal the end of a Connection: close response before dropping
            // both socket handles. The client may already have closed its end.
            let _ = stream.shutdown(Shutdown::Write);
            return Ok(None);
        }
        let response = create_response(&request)?;
        let web_login = (request.uri().path() == "/web/v1").then(|| match request.uri().query() {
            Some("remember") => WebLogin::Remember,
            Some("resume") => WebLogin::Resume,
            _ => WebLogin::Password,
        });
        if web_login.is_some() {
            let host = request.headers().get(HOST).and_then(|v| v.to_str().ok());
            let origin = request.headers().get(ORIGIN).and_then(|v| v.to_str().ok());
            let authority = origin.and_then(|s| {
                s.strip_prefix("http://")
                    .or_else(|| s.strip_prefix("https://"))
            });
            if host.is_none() || authority != host {
                stream.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")?;
                return Ok(None);
            }
        } else if let Err(rejected) =
            crate::server::validate_handshake(&request, response.clone(), allowed_origins)
        {
            write_response(&mut stream, &rejected)?;
            if let Some(message) = rejected.body() {
                stream.write_all(message.as_bytes())?;
            }
            return Ok(None);
        }
        write_response(&mut stream, &response)?;
        Ok(Some((
            WebSocket::from_raw_socket(stream, Role::Server, Some(config)),
            web_login,
        )))
    }

    fn serve_asset(&self, stream: &mut TcpStream, path: &str) -> anyhow::Result<()> {
        let file = match path {
            "/" | "/settings" | "/settings/" => Some(self.assets.join("index.html")),
            _ if path.strip_prefix("/settings/").is_some_and(safe_name) => {
                Some(self.assets.join("index.html"))
            }
            _ => path
                .strip_prefix("/assets/")
                .filter(|name| self.files.contains(*name))
                .map(|name| self.assets.join("assets").join(name)),
        };
        let Some(path) = file else {
            return not_found(stream);
        };
        let mut file = match File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return not_found(stream),
            Err(error) => return Err(error).context("failed to open bundled web asset"),
        };
        let mime = mime_guess::from_path(&path).first_or_octet_stream();
        let len = file.metadata()?.len();
        let cache = if path.ends_with("index.html") {
            "no-store"
        } else {
            "public, max-age=31536000, immutable"
        };
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {len}\r\nCache-Control: {cache}\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n\r\n"
        )?;
        io::copy(&mut file, stream)?;
        Ok(())
    }
}

fn safe_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

fn not_found(stream: &mut TcpStream) -> anyhow::Result<()> {
    Ok(stream
        .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?)
}
