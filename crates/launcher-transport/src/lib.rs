//! Read and write on one WebSocket owner thread without idle polling.

use std::collections::VecDeque;
use std::io;
use std::net::TcpStream;
use std::sync::Arc;
use std::time::{Duration, Instant};

use smol::{Async, Timer, block_on, channel::Receiver, future::or};
use tungstenite::{Error, Message, Result, Utf8Bytes, WebSocket};

const WRITE_STALL_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_SEND_BURST: usize = 16;

pub enum Event<T> {
    Incoming(Utf8Bytes),
    Outgoing(T),
}

struct Heartbeat {
    interval: Duration,
    deadline: Instant,
    waiting: bool,
}

pub struct Connection<S, T> {
    socket: WebSocket<S>,
    ready: Async<Arc<TcpStream>>,
    outgoing: Receiver<T>,
    backlog: VecDeque<T>,
    sent: usize,
    flush_deadline: Option<Instant>,
    write_progress: Option<(fn(&S) -> u64, u64)>,
    heartbeat: Option<Heartbeat>,
}

impl<S: io::Read + io::Write, T> Connection<S, T> {
    /// Register a clone of the underlying TCP socket for readiness only.
    /// Tungstenite retains all handshake buffers and any TLS state.
    pub fn new(
        socket: WebSocket<S>,
        tcp: impl Into<Arc<TcpStream>>,
        outgoing: Receiver<T>,
    ) -> io::Result<Self> {
        let tcp = tcp.into();
        tcp.set_read_timeout(None)?;
        tcp.set_write_timeout(None)?;
        tcp.set_nodelay(true)?;
        Ok(Self {
            socket,
            ready: Async::new(tcp)?,
            outgoing,
            backlog: VecDeque::new(),
            sent: 0,
            flush_deadline: None,
            write_progress: None,
            heartbeat: None,
        })
    }

    /// Large uploads may take longer than the stall budget. Only bytes
    /// accepted by the underlying writer count, never a readiness wakeup.
    pub fn with_write_progress(mut self, written: fn(&S) -> u64) -> Self {
        self.write_progress = Some((written, written(self.socket.get_ref())));
        self
    }

    /// Edge-triggered idle check. Receiving a complete frame proves liveness,
    /// including a normal Pong. Sending application traffic does not.
    pub fn with_heartbeat(mut self, interval: Duration) -> Self {
        self.heartbeat = Some(Heartbeat {
            interval,
            deadline: Instant::now() + interval,
            waiting: false,
        });
        self
    }

    /// Deliver the immutable catch-up prefix before newly queued messages.
    /// The normal burst limit still applies while draining this prefix.
    pub fn with_backlog(mut self, backlog: VecDeque<T>) -> Self {
        self.backlog = backlog;
        self
    }

    /// Give incoming commands an opportunity to run before continuing a
    /// large response. Keep it ahead of later outbound messages.
    pub fn continue_after_read(&mut self, message: T) {
        self.backlog.push_front(message);
        self.sent = MAX_SEND_BURST;
    }

    /// Check the socket at least once per burst, even during replay. Always
    /// try reading before parking because another frame may already be in
    /// tungstenite's or rustls's buffer without new TCP readiness.
    pub fn recv(&mut self) -> Result<Option<Event<T>>> {
        loop {
            if let Some(deadline) = self.flush_deadline {
                if Instant::now() >= deadline {
                    return Err(Error::Io(io::ErrorKind::TimedOut.into()));
                }
                let result = self.socket.flush();
                self.note_queued_write(result)?;
            }
            if self.flush_deadline.is_none() && self.sent < MAX_SEND_BURST {
                if let Some(message) = self.backlog.pop_front() {
                    self.sent += 1;
                    if self.backlog.is_empty() {
                        self.backlog = VecDeque::new();
                    }
                    return Ok(Some(Event::Outgoing(message)));
                }
                match self.outgoing.try_recv() {
                    Ok(message) => {
                        self.sent += 1;
                        return Ok(Some(Event::Outgoing(message)));
                    }
                    Err(smol::channel::TryRecvError::Closed) => {
                        self.close();
                        return Ok(None);
                    }
                    Err(smol::channel::TryRecvError::Empty) => {}
                }
            }
            self.sent = 0;
            let incoming = self.socket.read();
            if incoming.is_ok()
                && let Some(heartbeat) = &mut self.heartbeat
            {
                heartbeat.deadline = Instant::now() + heartbeat.interval;
                heartbeat.waiting = false;
            }
            match incoming {
                Ok(Message::Text(text)) => return Ok(Some(Event::Incoming(text))),
                Ok(Message::Ping(_)) => {
                    let result = self.socket.flush();
                    self.note_queued_write(result)?;
                }
                Ok(Message::Close(_)) => {
                    let _ = self.socket.flush();
                    return Ok(None);
                }
                Ok(_) => {}
                Err(Error::Io(error)) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(Error::Io(error)) if error.kind() == io::ErrorKind::WouldBlock => {
                    if let Some(deadline) = self.flush_deadline {
                        // A full outbound TCP window does not prevent the peer
                        // from sending cancellation, approval or close frames.
                        // Don't dequeue another response until flush succeeds.
                        block_on(or(
                            or(self.ready.readable(), self.ready.writable()),
                            async {
                                Timer::after(deadline.saturating_duration_since(Instant::now()))
                                    .await;
                                Err(io::Error::from(io::ErrorKind::TimedOut))
                            },
                        ))?;
                        continue;
                    }
                    if let Some(heartbeat) = &mut self.heartbeat
                        && Instant::now() >= heartbeat.deadline
                    {
                        if heartbeat.waiting {
                            return Err(Error::Io(io::ErrorKind::TimedOut.into()));
                        }
                        heartbeat.waiting = true;
                        heartbeat.deadline = Instant::now() + heartbeat.interval;
                        let result = self.socket.send(Message::Ping(Default::default()));
                        self.note_queued_write(result)?;
                        continue;
                    }
                    if !self.backlog.is_empty() {
                        continue;
                    }
                    let receive = or(
                        async { Ok::<_, io::Error>(self.outgoing.recv().await.ok()) },
                        async { self.ready.readable().await.map(|_| None) },
                    );
                    let next = if let Some(heartbeat) = &self.heartbeat {
                        block_on(or(receive, async {
                            Timer::after(
                                heartbeat.deadline.saturating_duration_since(Instant::now()),
                            )
                            .await;
                            Ok(None)
                        }))
                    } else {
                        block_on(receive)
                    }?;
                    if let Some(message) = next {
                        self.sent = 1;
                        return Ok(Some(Event::Outgoing(message)));
                    }
                }
                Err(Error::ConnectionClosed | Error::AlreadyClosed) => return Ok(None),
                Err(error) => return Err(error),
            }
        }
    }

    /// For an Event::Outgoing frame. Tungstenite owns a partial frame after
    /// WouldBlock. Leave exactly one such frame outstanding, then return to
    /// recv so incoming controls can be dispatched while the peer drains it.
    pub fn send_queued(&mut self, text: impl Into<Utf8Bytes>) -> Result<()> {
        debug_assert!(self.flush_deadline.is_none());
        let result = self.socket.send(Message::Text(text.into()));
        self.note_queued_write(result)
    }

    fn note_queued_write(&mut self, mut result: Result<()>) -> Result<()> {
        loop {
            match result {
                Err(Error::Io(error)) if error.kind() == io::ErrorKind::Interrupted => {
                    result = self.socket.flush()
                }
                Err(Error::Io(error)) if error.kind() == io::ErrorKind::WouldBlock => {
                    if let Some((written, last)) = &mut self.write_progress {
                        let current = written(self.socket.get_ref());
                        if current != *last {
                            *last = current;
                            self.flush_deadline = None;
                        }
                    }
                    self.flush_deadline
                        .get_or_insert_with(|| Instant::now() + WRITE_STALL_TIMEOUT);
                    return Ok(());
                }
                other => {
                    self.flush_deadline = None;
                    return other;
                }
            }
        }
    }

    pub fn send_text(&mut self, text: impl Into<Utf8Bytes>) -> Result<()> {
        let result = self.socket.send(Message::Text(text.into()));
        self.finish_write(result)
    }

    /// Best-effort close. Never block a client shutdown on a peer's reply.
    pub fn close(&mut self) {
        let _ = self.socket.close(None);
    }

    fn finish_write(&mut self, mut result: Result<()>) -> Result<()> {
        loop {
            match result {
                Err(Error::Io(error)) if error.kind() == io::ErrorKind::WouldBlock => {
                    block_on(or(self.ready.writable(), async {
                        Timer::after(WRITE_STALL_TIMEOUT).await;
                        Err(io::ErrorKind::TimedOut.into())
                    }))?;
                }
                Err(Error::Io(error)) if error.kind() == io::ErrorKind::Interrupted => {}
                result => return result,
            }
            // The frame is already buffered. Resubmitting would duplicate it.
            result = self.socket.flush();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use tungstenite::protocol::Role;

    fn pair() -> (TcpStream, WebSocket<TcpStream>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let remote = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        remote
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let (tcp, _) = listener.accept().unwrap();
        (tcp, WebSocket::from_raw_socket(remote, Role::Client, None))
    }

    #[test]
    fn idle_heartbeat_wakes_and_times_out_when_tcp_stays_open() {
        let (tcp, mut peer) = pair();
        let (_tx, rx) = smol::channel::bounded::<()>(1);
        let ws = WebSocket::from_raw_socket(tcp.try_clone().unwrap(), Role::Server, None);
        let mut connection = Connection::new(ws, tcp, rx)
            .unwrap()
            .with_heartbeat(Duration::from_millis(25));
        // Leave the peer TCP socket open without reading or answering frames.
        assert!(
            matches!(connection.recv(), Err(Error::Io(e)) if e.kind() == io::ErrorKind::TimedOut)
        );
        assert!(matches!(peer.read().unwrap(), Message::Ping(_)));
    }

    #[test]
    fn heartbeat_accepts_a_pong_and_delivers_the_next_message() {
        let (tcp, mut peer) = pair();
        let (_tx, rx) = smol::channel::bounded::<()>(1);
        let ws = WebSocket::from_raw_socket(tcp.try_clone().unwrap(), Role::Server, None);
        let mut connection = Connection::new(ws, tcp, rx)
            .unwrap()
            .with_heartbeat(Duration::from_secs(2));
        connection.heartbeat.as_mut().unwrap().deadline = Instant::now();
        let partner = std::thread::spawn(move || {
            assert!(matches!(peer.read().unwrap(), Message::Ping(_)));
            peer.flush().unwrap();
            peer.send(Message::text("online")).unwrap();
        });
        assert!(matches!(connection.recv(), Ok(Some(Event::Incoming(text))) if text == "online"));
        assert!(!connection.heartbeat.unwrap().waiting);
        partner.join().unwrap();
    }

    #[test]
    fn queued_replay_cannot_starve_incoming_control_messages() {
        let (tcp, mut remote) = pair();
        let (tx, rx) = smol::channel::unbounded();
        tx.try_send(MAX_SEND_BURST + 1).unwrap();
        remote.send(Message::text("cancel")).unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        assert_eq!(tcp.peek(&mut [0]).unwrap(), 1);
        let ws = WebSocket::from_raw_socket(tcp.try_clone().unwrap(), Role::Server, None);
        let mut connection = Connection::new(ws, tcp, rx)
            .unwrap()
            .with_backlog((0..=MAX_SEND_BURST).collect());
        for expected in 0..MAX_SEND_BURST {
            assert!(matches!(connection.recv(), Ok(Some(Event::Outgoing(n))) if n == expected));
        }
        assert!(matches!(connection.recv(), Ok(Some(Event::Incoming(text))) if text == "cancel"));
        assert!(matches!(
            connection.recv(),
            Ok(Some(Event::Outgoing(MAX_SEND_BURST)))
        ));
        assert!(
            matches!(connection.recv(), Ok(Some(Event::Outgoing(n))) if n == MAX_SEND_BURST + 1)
        );
    }

    // Model a nonblocking writer that accepts a frame header then stalls.
    struct PartialWrite {
        tcp: TcpStream,
        writes: usize,
        hold: bool,
    }

    impl PartialWrite {
        fn new(tcp: &TcpStream) -> Self {
            Self {
                tcp: tcp.try_clone().unwrap(),
                writes: 0,
                hold: false,
            }
        }
    }

    impl io::Read for PartialWrite {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            self.tcp.read(bytes)
        }
    }

    impl io::Write for PartialWrite {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.writes += 1;
            match self.writes {
                1 => self.tcp.write(&bytes[..2]),
                n if n == 2 || self.hold => Err(io::ErrorKind::WouldBlock.into()),
                _ => self.tcp.write(bytes),
            }
        }

        fn flush(&mut self) -> io::Result<()> {
            self.tcp.flush()
        }
    }

    #[test]
    fn stalled_response_still_dispatches_incoming_controls() {
        let (tcp, mut remote) = pair();
        let (tx, rx) = smol::channel::bounded(1);
        tx.try_send(1).unwrap();
        // Loopback buffer sizes vary by OS. Stop the response after its
        // header and keep it blocked while the real socket delivers cancel.
        let mut stream = PartialWrite::new(&tcp);
        stream.hold = true;
        let ws = WebSocket::from_raw_socket(stream, Role::Server, None);
        let mut connection = Connection::new(ws, tcp, rx).unwrap();
        connection.send_queued("response").unwrap();
        assert!(connection.flush_deadline.is_some());
        remote.send(Message::text("cancel")).unwrap();
        assert!(matches!(connection.recv(), Ok(Some(Event::Incoming(text))) if text == "cancel"));
        assert!(connection.flush_deadline.is_some());
        connection.socket.get_mut().hold = false;
        assert!(matches!(connection.recv(), Ok(Some(Event::Outgoing(1)))));
        assert!(connection.flush_deadline.is_none());
        connection.send_queued("next").unwrap();
        assert_eq!(remote.read().unwrap(), Message::text("response"));
        assert_eq!(remote.read().unwrap(), Message::text("next"));
    }

    #[test]
    fn stalled_frame_finishes_once_before_the_next_message() {
        let (tcp, mut remote) = pair();
        let (_, rx) = smol::channel::unbounded::<()>();
        let stream = PartialWrite::new(&tcp);
        let ws = WebSocket::from_raw_socket(stream, Role::Server, None);
        let mut connection = Connection::new(ws, tcp, rx).unwrap();
        connection.send_text("one").unwrap();
        connection.send_text("two").unwrap();
        assert_eq!(remote.read().unwrap(), Message::text("one"));
        assert_eq!(remote.read().unwrap(), Message::text("two"));
    }

    #[test]
    fn only_write_progress_renews_the_stall_deadline() {
        let (tcp, _remote) = pair();
        let (_, rx) = smol::channel::unbounded::<()>();
        let stream = PartialWrite::new(&tcp);
        let ws = WebSocket::from_raw_socket(stream, Role::Client, None);
        let mut connection = Connection::new(ws, tcp, rx)
            .unwrap()
            .with_write_progress(|s| s.writes as u64);
        let blocked = || Err(Error::Io(io::ErrorKind::WouldBlock.into()));
        let deadline = Instant::now() + Duration::from_millis(10);
        connection.flush_deadline = Some(deadline);
        connection.note_queued_write(blocked()).unwrap();
        assert_eq!(connection.flush_deadline, Some(deadline));
        connection.socket.get_mut().writes = 1;
        connection.note_queued_write(blocked()).unwrap();
        assert!(connection.flush_deadline.unwrap() > deadline);
        connection.flush_deadline = Some(Instant::now());
        assert!(
            matches!(connection.recv(), Err(Error::Io(e)) if e.kind() == io::ErrorKind::TimedOut)
        );
    }
}
