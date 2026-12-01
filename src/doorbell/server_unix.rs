//! Authenticated Unix-socket transport for Doorbell events.

use std::{
    collections::{HashSet, VecDeque},
    env, fs,
    io::{self, Read, Write},
    os::unix::{fs::PermissionsExt, net::UnixListener, net::UnixStream},
    path::{Path, PathBuf},
    process,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// Per-read timeout while assembling one request line. Bounds a single `read`
/// call so the overall [`REQUEST_READ_DEADLINE`] is re-checked between pieces.
const REQUEST_READ_TIMEOUT: Duration = Duration::from_millis(250);

use super::protocol::*;
use crate::pane::GuestEnvironment;

static SOCKET_NONCE: AtomicU64 = AtomicU64::new(1);

pub(crate) struct Doorbell {
    path: PathBuf,
    tokens: Vec<String>,
    events: Receiver<DoorbellEvent>,
    stop: Arc<AtomicBool>,
    listener_thread: Option<JoinHandle<()>>,
}

impl Doorbell {
    pub(crate) fn start(room_count: usize) -> io::Result<Self> {
        let nonce = SOCKET_NONCE.fetch_add(1, Ordering::Relaxed);
        let path = env::temp_dir().join(format!("crowded-{}-{nonce}.sock", process::id()));
        if path.exists() {
            fs::remove_file(&path)?;
        }
        let listener = UnixListener::bind(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;

        let tokens = (0..room_count)
            .map(|_| capability_token())
            .collect::<io::Result<Vec<_>>>()?;
        let thread_tokens = tokens.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let (event_tx, events) = mpsc::sync_channel(EVENT_QUEUE_CAPACITY);
        let listener_thread = thread::spawn(move || {
            listener_loop(
                move || listener.accept().map(|(stream, _)| stream),
                thread_tokens,
                room_count,
                event_tx,
                thread_stop,
            );
        });

        Ok(Self {
            path,
            tokens,
            events,
            stop,
            listener_thread: Some(listener_thread),
        })
    }

    pub(crate) fn guest_environment(&self, room_index: usize) -> io::Result<GuestEnvironment> {
        let token = self.tokens.get(room_index).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "unknown room for Doorbell")
        })?;
        Ok(GuestEnvironment::new([
            ("CROWDED_SOCKET", self.path.as_os_str().to_owned()),
            ("CROWDED_TOKEN", token.into()),
            ("CROWDED_ROOM", (room_index + 1).to_string().into()),
            ("CROWDED_BIN", env::current_exe()?.into_os_string()),
        ]))
    }

    pub(crate) fn try_recv(&self) -> Result<DoorbellEvent, TryRecvError> {
        self.events.try_recv()
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Test-only: the capability token for one room, so an in-process client
    /// can exercise the real server without an environment variable.
    #[cfg(test)]
    pub(crate) fn token(&self, room: usize) -> &str {
        &self.tokens[room]
    }
}

impl Drop for Doorbell {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.listener_thread.take() {
            let _ = handle.join();
        }
        let _ = fs::remove_file(&self.path);
    }
}

fn capability_token() -> io::Result<String> {
    let mut bytes = [0_u8; 16];
    let mut random = fs::File::open("/dev/urandom")?;
    random.read_exact(&mut bytes)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// `accept` is the listener's accept step, injectable so tests can script
/// transient failures without a broken socket.
fn listener_loop(
    mut accept: impl FnMut() -> io::Result<UnixStream>,
    tokens: Vec<String>,
    room_count: usize,
    events: SyncSender<DoorbellEvent>,
    stop: Arc<AtomicBool>,
) {
    let mut recent_by_room = vec![VecDeque::<Instant>::new(); room_count];
    let mut seen = HashSet::<String>::new();
    let mut seen_order = VecDeque::<String>::new();
    let mut accept_failures = AcceptFailures::new();

    while !stop.load(Ordering::Relaxed) {
        match accept() {
            Ok(mut stream) => {
                accept_failures.connected();
                let _ = stream.set_read_timeout(Some(REQUEST_READ_TIMEOUT));
                let request = read_request(&mut stream);
                let response = match request {
                    Ok(WireRequest::Message(request)) => {
                        if seen.contains(&request.id) {
                            Some(WireResponse::accepted("duplicate", None))
                        } else {
                            match validate_request(
                                &request,
                                &tokens,
                                room_count,
                                &mut recent_by_room,
                            ) {
                                Ok(from) => {
                                    let (reply, reply_rx) = mpsc::sync_channel(1);
                                    let event = DoorbellEvent::Message(DoorbellEnvelope {
                                        from,
                                        to: request.to - 1,
                                        body: request.body,
                                        task: request.task,
                                        role: request.role,
                                        reply,
                                    });
                                    match events.try_send(event) {
                                        Ok(()) => {
                                            remember_id(request.id, &mut seen, &mut seen_order);
                                            Some(await_queued_reply(&reply_rx, REPLY_WAIT))
                                        }
                                        Err(TrySendError::Full(_)) => {
                                            Some(WireResponse::rejected("Doorbell queue is full"))
                                        }
                                        Err(TrySendError::Disconnected(_)) => break,
                                    }
                                }
                                Err(error) => Some(WireResponse::rejected(error)),
                            }
                        }
                    }
                    Ok(WireRequest::Control(request)) => {
                        if seen.contains(&request.id) {
                            Some(WireResponse::accepted("duplicate", None))
                        } else {
                            match validate_control(
                                &request,
                                &tokens,
                                room_count,
                                &mut recent_by_room,
                            ) {
                                Ok(from) => {
                                    let (reply, reply_rx) = mpsc::sync_channel(1);
                                    let event = DoorbellEvent::Control(DoorbellControl {
                                        from,
                                        to: request.to - 1,
                                        action: request.action,
                                        reply,
                                    });
                                    match events.try_send(event) {
                                        Ok(()) => {
                                            remember_id(request.id, &mut seen, &mut seen_order);
                                            Some(await_queued_reply(&reply_rx, REPLY_WAIT))
                                        }
                                        Err(TrySendError::Full(_)) => {
                                            Some(WireResponse::rejected("Doorbell queue is full"))
                                        }
                                        Err(TrySendError::Disconnected(_)) => break,
                                    }
                                }
                                Err(error) => Some(WireResponse::rejected(error)),
                            }
                        }
                    }
                    Ok(WireRequest::Pulse(request)) => {
                        if seen.contains(&request.id) {
                            Some(WireResponse::accepted("duplicate", None))
                        } else {
                            match validate_pulse(&request, &tokens) {
                                Ok(from) => {
                                    match events.try_send(DoorbellEvent::Pulse(DoorbellPulse {
                                        from,
                                        state: request.state,
                                        model: request.model,
                                        detail: request.detail,
                                    })) {
                                        Ok(()) => {
                                            remember_id(request.id, &mut seen, &mut seen_order);
                                            Some(WireResponse::accepted("recorded", None))
                                        }
                                        Err(TrySendError::Full(_)) => {
                                            Some(WireResponse::rejected("Doorbell queue is full"))
                                        }
                                        Err(TrySendError::Disconnected(_)) => break,
                                    }
                                }
                                Err(error) => Some(WireResponse::rejected(error)),
                            }
                        }
                    }
                    Ok(WireRequest::SessionReport(request)) => {
                        if seen.contains(&request.id) {
                            Some(WireResponse::accepted("duplicate", None))
                        } else {
                            match validate_session_report(&request, &tokens) {
                                Ok(from) => {
                                    let (reply, reply_rx) = mpsc::sync_channel(1);
                                    let event =
                                        DoorbellEvent::SessionReport(DoorbellSessionReport {
                                            from,
                                            session: request.session,
                                            pending: request.pending,
                                            launch: request.launch,
                                            reply,
                                        });
                                    match events.try_send(event) {
                                        Ok(()) => {
                                            remember_id(request.id, &mut seen, &mut seen_order);
                                            Some(await_queued_reply(&reply_rx, REPLY_WAIT))
                                        }
                                        Err(TrySendError::Full(_)) => {
                                            Some(WireResponse::rejected("Doorbell queue is full"))
                                        }
                                        Err(TrySendError::Disconnected(_)) => break,
                                    }
                                }
                                Err(error) => Some(WireResponse::rejected(error)),
                            }
                        }
                    }
                    Ok(WireRequest::Roster(request)) => {
                        match validate_roster(&request, &tokens, &mut recent_by_room) {
                            Ok(_) => {
                                let (reply, reply_rx) = mpsc::sync_channel(1);
                                match events
                                    .try_send(DoorbellEvent::Roster(DoorbellRoster { reply }))
                                {
                                    Ok(()) => reply_rx.recv_timeout(Duration::from_secs(2)).ok(),
                                    Err(TrySendError::Full(_)) => {
                                        Some(WireResponse::rejected("Doorbell queue is full"))
                                    }
                                    Err(TrySendError::Disconnected(_)) => break,
                                }
                            }
                            Err(error) => Some(WireResponse::rejected(error)),
                        }
                    }
                    Ok(WireRequest::Held(request)) => {
                        match validate_held(&request, &tokens, &mut recent_by_room) {
                            Ok(_) => {
                                let (reply, reply_rx) = mpsc::sync_channel(1);
                                let event = DoorbellEvent::Held(DoorbellHeld {
                                    room: request.room,
                                    reply,
                                });
                                match events.try_send(event) {
                                    Ok(()) => reply_rx.recv_timeout(Duration::from_secs(2)).ok(),
                                    Err(TrySendError::Full(_)) => {
                                        Some(WireResponse::rejected("Doorbell queue is full"))
                                    }
                                    Err(TrySendError::Disconnected(_)) => break,
                                }
                            }
                            Err(error) => Some(WireResponse::rejected(error)),
                        }
                    }
                    Ok(WireRequest::Discard(request)) => {
                        match validate_discard(&request, &tokens, &mut recent_by_room) {
                            Ok(_) => {
                                let (reply, reply_rx) = mpsc::sync_channel(1);
                                let event = DoorbellEvent::Discard(DoorbellDiscard {
                                    room: request.room,
                                    message: request.message,
                                    hash: request.hash,
                                    hold_sha256: request.hold_sha256,
                                    reply,
                                });
                                match events.try_send(event) {
                                    Ok(()) => match reply_rx.recv_timeout(Duration::from_secs(2)) {
                                        Ok(response) => Some(response),
                                        Err(_) => Some(WireResponse::rejected(DISCARD_UNKNOWN)),
                                    },
                                    Err(TrySendError::Full(_)) => {
                                        Some(WireResponse::rejected("Doorbell queue is full"))
                                    }
                                    Err(TrySendError::Disconnected(_)) => break,
                                }
                            }
                            Err(error) => Some(WireResponse::rejected(error)),
                        }
                    }
                    Err(error) => Some(WireResponse::rejected(error.to_string())),
                }
                .unwrap_or_else(|| WireResponse::rejected("Doorbell response timed out"));
                let _ = write_response(&mut stream, &response);
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                // Not a failure, but it must not become a busy loop either.
                thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                if accept_failures.failed() {
                    break;
                }
                sleep_unless_stopped(accept_failures.backoff(), &stop);
            }
        }
    }
}

fn read_request(stream: &mut UnixStream) -> io::Result<WireRequest> {
    // A single `read_line` with a hard per-call timeout fails a valid request
    // whose bytes arrive across multiple writes with a gap larger than that
    // timeout (e.g. an agent flushing a prompt in pieces). Accumulate bytes
    // across reads until the newline, bounded by an overall deadline so a
    // stalled connection cannot block the accept loop forever.
    let deadline = Instant::now() + REQUEST_READ_DEADLINE;
    let mut bytes = Vec::with_capacity(4096);
    let mut chunk = [0_u8; 4096];
    loop {
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "request read deadline exceeded",
            ));
        }
        let read = match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(count) => count,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(error) => return Err(error),
        };
        bytes.extend_from_slice(&chunk[..read]);
        if bytes.len() > MAX_WIRE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "envelope exceeds wire limit",
            ));
        }
        if bytes.ends_with(b"\n") {
            break;
        }
    }
    if bytes.len() > MAX_WIRE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "envelope exceeds wire limit",
        ));
    }
    serde_json::from_slice(&bytes)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn remember_id(id: String, seen: &mut HashSet<String>, order: &mut VecDeque<String>) {
    seen.insert(id.clone());
    order.push_back(id);
    while order.len() > DEDUPE_CAPACITY {
        if let Some(expired) = order.pop_front() {
            seen.remove(&expired);
        }
    }
}

fn write_response(stream: &mut UnixStream, response: &WireResponse) -> io::Result<()> {
    serde_json::to_writer(&mut *stream, response)?;
    stream.write_all(b"\n")?;
    stream.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doorbell::commands::{parse_control_args, parse_send_args};
    use std::io::BufReader;

    #[test]
    fn request_validation_binds_identity_and_limits_hops() {
        let tokens = vec!["left".to_owned(), "right".to_owned()];
        let mut recent = vec![VecDeque::new(), VecDeque::new()];
        let mut request = MessageRequest {
            token: "left".to_owned(),
            id: "message-1".to_owned(),
            to: 2,
            body: "hello".to_owned(),
            task: None,
            role: None,
            hop: 0,
        };
        assert_eq!(validate_request(&request, &tokens, 2, &mut recent), Ok(0));
        request.hop = MAX_HOPS + 1;
        assert_eq!(
            validate_request(&request, &tokens, 2, &mut recent),
            Err("message exceeded hop limit".to_owned())
        );
    }

    #[test]
    fn send_arguments_support_temporary_task_roles_and_plain_messages() {
        let hatted = parse_send_args(
            [
                "2",
                "--task",
                "parser-fix",
                "--role",
                "reviewer",
                "inspect",
                "this",
            ]
            .map(str::to_owned),
        )
        .unwrap();
        assert_eq!(hatted.target, 2);
        assert_eq!(hatted.task.as_deref(), Some("parser-fix"));
        assert_eq!(hatted.role.as_deref(), Some("reviewer"));
        assert_eq!(hatted.body, "inspect this");

        let plain =
            parse_send_args(["1", "hello", "--role", "is text"].map(str::to_owned)).unwrap();
        assert_eq!(plain.role, None);
        assert_eq!(plain.body, "hello --role is text");
    }

    #[test]
    fn control_arguments_are_structured_and_validated() {
        assert_eq!(
            parse_control_args(["2", "clear"].map(str::to_owned)).unwrap(),
            (2, ControlAction::ClearContext)
        );
        assert_eq!(
            parse_control_args(["2", "resume"].map(str::to_owned)).unwrap(),
            (2, ControlAction::Resume)
        );
        assert!(parse_control_args(["2", "resume", "extra"].map(str::to_owned)).is_err());
        assert!(parse_control_args(["2", "model", "a", "resume"].map(str::to_owned)).is_err());
        assert_eq!(
            parse_control_args(["3", "model", "openai/gpt-5"].map(str::to_owned)).unwrap(),
            (
                3,
                ControlAction::Configure {
                    model: Some("openai/gpt-5".to_owned()),
                    effort: None
                }
            )
        );
        assert_eq!(
            parse_control_args(["1", "effort", "xhigh"].map(str::to_owned)).unwrap(),
            (
                1,
                ControlAction::Configure {
                    model: None,
                    effort: Some(Effort::Xhigh)
                }
            )
        );
        assert_eq!(
            parse_control_args(["3", "model", "gpt-5", "effort", "high"].map(str::to_owned))
                .unwrap(),
            (
                3,
                ControlAction::Configure {
                    model: Some("gpt-5".to_owned()),
                    effort: Some(Effort::High)
                }
            )
        );
        assert_eq!(
            parse_control_args(["1", "effort", "low", "model", "sonnet"].map(str::to_owned))
                .unwrap(),
            (
                1,
                ControlAction::Configure {
                    model: Some("sonnet".to_owned()),
                    effort: Some(Effort::Low)
                }
            )
        );
        assert!(parse_control_args(["2", "effort", "wild"].map(str::to_owned)).is_err());
        assert!(parse_control_args(["2", "model", "a", "model", "b"].map(str::to_owned)).is_err());
        assert!(
            parse_control_args(["2", "effort", "high", "effort", "low"].map(str::to_owned))
                .is_err()
        );
        assert!(parse_control_args(["2", "model", "a", "clear"].map(str::to_owned)).is_err());

        let request = ControlRequest {
            token: "left".to_owned(),
            id: "control-1".to_owned(),
            to: 2,
            action: ControlAction::Configure {
                model: Some("-unsafe".to_owned()),
                effort: None,
            },
        };
        let wire = serde_json::to_value(WireRequest::Control(ControlRequest {
            token: "left".to_owned(),
            id: "control-wire".to_owned(),
            to: 2,
            action: ControlAction::Configure {
                model: Some("sonnet".to_owned()),
                effort: Some(Effort::High),
            },
        }))
        .unwrap();
        assert_eq!(wire["kind"], "control");
        assert_eq!(wire["action"], "configure");
        assert_eq!(wire["value"]["model"], "sonnet");
        assert_eq!(wire["value"]["effort"], "high");

        let mut recent = vec![VecDeque::new(), VecDeque::new()];
        assert_eq!(
            validate_control(
                &request,
                &["left".to_owned(), "right".to_owned()],
                2,
                &mut recent,
            ),
            Err(
                "model must contain 1..=128 bytes, must not start with `-`, and must not contain controls"
                    .to_owned()
            )
        );
    }

    #[test]
    fn request_validation_rejects_control_characters_in_hats() {
        let tokens = vec!["left".to_owned(), "right".to_owned()];
        let mut recent = vec![VecDeque::new(), VecDeque::new()];
        let request = MessageRequest {
            token: "left".to_owned(),
            id: "message-1".to_owned(),
            to: 2,
            body: "hello".to_owned(),
            task: Some("bad\ntask".to_owned()),
            role: None,
            hop: 0,
        };
        assert_eq!(
            validate_request(&request, &tokens, 2, &mut recent),
            Err("task must contain 1..=64 bytes without control characters".to_owned())
        );
    }

    #[test]
    fn capability_tokens_are_random_and_socket_is_private() {
        let doorbell = Doorbell::start(2).unwrap();
        assert_ne!(doorbell.tokens[0], doorbell.tokens[1]);
        let mode = fs::metadata(doorbell.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let path = doorbell.path().to_owned();
        drop(doorbell);
        assert!(!path.exists());
    }

    #[test]
    fn partial_write_request_survives_the_read_boundary() {
        // A valid request whose bytes arrive in two pieces more than one
        // second apart must still be accepted; the old fixed one-second read
        // boundary rejected it mid-line and closed, causing Broken pipe on
        // the client's second write.
        let doorbell = Doorbell::start(2).unwrap();
        let path = doorbell.path().to_owned();
        let token = doorbell.tokens[0].clone();
        let client = thread::spawn(move || {
            let mut stream = UnixStream::connect(path).unwrap();
            let mut wire = serde_json::to_vec(&WireRequest::Message(MessageRequest {
                token,
                id: "partial-message".to_owned(),
                to: 2,
                body: "hello across the boundary".to_owned(),
                task: None,
                role: None,
                hop: 0,
            }))
            .unwrap();
            wire.push(b'\n');
            let split = wire.len() / 2;
            stream.write_all(&wire[..split]).unwrap();
            stream.flush().unwrap();
            thread::sleep(Duration::from_millis(1300));
            stream.write_all(&wire[split..]).unwrap();
            stream.flush().unwrap();
            serde_json::from_reader::<_, WireResponse>(BufReader::new(stream)).unwrap()
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match doorbell.try_recv() {
                Ok(DoorbellEvent::Message(envelope)) => {
                    assert_eq!(envelope.from, 0);
                    assert_eq!(envelope.to, 1);
                    assert_eq!(envelope.body, "hello across the boundary");
                    envelope.reply_injected(9);
                    break;
                }
                Ok(_) => panic!("unexpected Doorbell event"),
                Err(TryRecvError::Empty) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("partial message did not arrive: {error}"),
            }
        }
        let response = client.join().unwrap();
        assert!(response.ok);
        assert_eq!(response.status, "injected");
    }

    #[test]
    fn request_read_deadline_rejects_a_stalled_connection() {
        let doorbell = Doorbell::start(2).unwrap();
        let path = doorbell.path().to_owned();
        let client = thread::spawn(move || {
            let stream = UnixStream::connect(path).unwrap();
            // Never write a request; the server must give up within its
            // bounded deadline rather than accept forever.
            serde_json::from_reader::<_, WireResponse>(BufReader::new(stream)).unwrap()
        });

        let response = client.join().unwrap();
        assert!(!response.ok);
        assert_eq!(response.status, "rejected");
    }

    #[test]
    fn control_crosses_the_authenticated_doorbell() {
        let doorbell = Doorbell::start(2).unwrap();
        let path = doorbell.path().to_owned();
        let token = doorbell.tokens[0].clone();
        let client = thread::spawn(move || {
            let mut stream = UnixStream::connect(path).unwrap();
            serde_json::to_writer(
                &mut stream,
                &WireRequest::Control(ControlRequest {
                    token,
                    id: "control-roundtrip".to_owned(),
                    to: 2,
                    action: ControlAction::Configure {
                        model: None,
                        effort: Some(Effort::High),
                    },
                }),
            )
            .unwrap();
            stream.write_all(b"\n").unwrap();
            stream.flush().unwrap();
            serde_json::from_reader::<_, WireResponse>(BufReader::new(stream)).unwrap()
        });

        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            match doorbell.try_recv() {
                Ok(DoorbellEvent::Control(control)) => {
                    assert_eq!(control.from, 0);
                    assert_eq!(control.to, 1);
                    assert_eq!(
                        control.action,
                        ControlAction::Configure {
                            model: None,
                            effort: Some(Effort::High)
                        }
                    );
                    control.reply_applied();
                    break;
                }
                Ok(_) => panic!("unexpected Doorbell event"),
                Err(TryRecvError::Empty) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("control did not arrive: {error}"),
            }
        }
        let response = client.join().unwrap();
        assert!(response.ok);
        assert_eq!(response.status, "applied");
    }

    #[test]
    fn pulse_validation_binds_room_identity() {
        let request = PulseRequest {
            token: "left".to_owned(),
            id: "pulse-1".to_owned(),
            state: PulseState::Working,
            model: None,
            detail: None,
        };
        assert_eq!(
            validate_pulse(&request, &["left".to_owned(), "right".to_owned()]),
            Ok(0)
        );
    }

    /// A forged `room` field in the wire payload cannot redirect a session
    /// report: unknown fields are ignored and the token alone names the room.
    /// A regression that prefers a body room would rebind room 1 here.
    #[test]
    fn a_forged_room_field_cannot_redirect_a_session_report() {
        let doorbell = Doorbell::start(2).unwrap();
        let path = doorbell.path().to_owned();
        let token = doorbell.tokens[0].clone();
        let client = thread::spawn(move || {
            let mut stream = UnixStream::connect(path).unwrap();
            // No typed struct carries a room field; raw JSON reaches the
            // server arm exactly as a hostile hook would send it.
            let forged = serde_json::json!({
                "kind": "session_report",
                "token": token,
                "id": "report-forge",
                "session": "ses-forged",
                "room": 1,
            });
            serde_json::to_writer(&mut stream, &forged).unwrap();
            stream.write_all(b"\n").unwrap();
            stream.flush().unwrap();
            serde_json::from_reader::<_, WireResponse>(BufReader::new(stream)).unwrap()
        });
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            match doorbell.try_recv() {
                Ok(DoorbellEvent::SessionReport(report)) => {
                    assert_eq!(report.from, 0, "the token names the room, not the body");
                    assert_eq!(report.session.as_deref(), Some("ses-forged"));
                    assert!(!report.pending);
                    report.reply_recorded("recorded");
                    break;
                }
                Ok(_) => panic!("unexpected Doorbell event"),
                Err(TryRecvError::Empty) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("report did not arrive: {error}"),
            }
        }
        let response = client.join().unwrap();
        assert!(response.ok);
        assert_eq!(response.status, "recorded");
    }

    #[test]
    fn roster_is_authenticated_and_machine_readable() {
        let doorbell = Doorbell::start(2).unwrap();
        let path = doorbell.path().to_owned();
        let token = doorbell.tokens[0].clone();
        let client = thread::spawn(move || {
            let mut stream = UnixStream::connect(path).unwrap();
            serde_json::to_writer(
                &mut stream,
                &WireRequest::Roster(RosterRequest {
                    token,
                    id: "roster-roundtrip".to_owned(),
                }),
            )
            .unwrap();
            stream.write_all(b"\n").unwrap();
            stream.flush().unwrap();
            serde_json::from_reader::<_, WireResponse>(BufReader::new(stream)).unwrap()
        });

        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            match doorbell.try_recv() {
                Ok(DoorbellEvent::Roster(request)) => {
                    request.reply(vec![RosterRoom {
                        room: 2,
                        name: "Builder".to_owned(),
                        guest: "codex".to_owned(),
                        vendor: "openai".to_owned(),
                        transport: "raw".to_owned(),
                        state: PulseState::Ready,
                        state_source: PulseSource::Gate,
                        allow_control: true,
                        model: None,
                        effort: None,
                        cost: "unknown".to_owned(),
                        headroom: true,
                        pulse_age_ms: None,
                        capabilities: Default::default(),
                        scheduling: None,
                    }]);
                    break;
                }
                Ok(_) => panic!("unexpected Doorbell event"),
                Err(TryRecvError::Empty) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("roster request did not arrive: {error}"),
            }
        }
        let response = serde_json::to_value(client.join().unwrap()).unwrap();
        assert_eq!(response["status"], "listed");
        assert_eq!(response["rooms"][0]["room"], 2);
        assert_eq!(response["rooms"][0]["name"], "Builder");
        assert_eq!(response["rooms"][0]["vendor"], "openai");
        assert_eq!(response["rooms"][0]["state"], "ready");
        assert_eq!(response["rooms"][0]["headroom"], true);
    }

    #[test]
    fn held_is_authenticated_and_machine_readable() {
        let doorbell = Doorbell::start(2).unwrap();
        let path = doorbell.path().to_owned();
        let token = doorbell.tokens[0].clone();

        let rejected = thread::spawn({
            let path = path.clone();
            move || {
                let mut stream = UnixStream::connect(path).unwrap();
                serde_json::to_writer(
                    &mut stream,
                    &WireRequest::Held(HeldRequest {
                        token: "wrong".to_owned(),
                        id: "held-rejected".to_owned(),
                        room: None,
                    }),
                )
                .unwrap();
                stream.write_all(b"\n").unwrap();
                stream.flush().unwrap();
                serde_json::from_reader::<_, WireResponse>(BufReader::new(stream)).unwrap()
            }
        });
        let response = serde_json::to_value(rejected.join().unwrap()).unwrap();
        assert_eq!(response["status"], "rejected");
        assert_eq!(response["error"], "invalid capability");

        let client = thread::spawn(move || {
            let mut stream = UnixStream::connect(path).unwrap();
            serde_json::to_writer(
                &mut stream,
                &WireRequest::Held(HeldRequest {
                    token,
                    id: "held-roundtrip".to_owned(),
                    room: Some(2),
                }),
            )
            .unwrap();
            stream.write_all(b"\n").unwrap();
            stream.flush().unwrap();
            serde_json::from_reader::<_, WireResponse>(BufReader::new(stream)).unwrap()
        });
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            match doorbell.try_recv() {
                Ok(DoorbellEvent::Held(request)) => {
                    assert_eq!(request.room(), Some(2));
                    request.reply(HeldReply {
                        rows: vec![HeldRow {
                            room: 2,
                            id: "id".to_owned(),
                            status: HeldStatus::Held,
                            reason: Some("a reason".to_owned()),
                            hold_sha256: Some(format!(
                                "{:x}",
                                <sha2::Sha256 as sha2::Digest>::digest(b"a reason")
                            )),
                            age_ms: 5,
                            hash: "a".repeat(64),
                        }],
                        total: 1,
                        truncated: false,
                    });
                    break;
                }
                Ok(_) => panic!("unexpected Doorbell event"),
                Err(TryRecvError::Empty) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("held request did not arrive: {error}"),
            }
        }
        let response = serde_json::to_value(client.join().unwrap()).unwrap();
        assert_eq!(response["status"], "listed");
        assert_eq!(response["held"]["rows"][0]["id"], "id");
        assert_eq!(response["held"]["rows"][0]["room"], 2);
        assert_eq!(response["held"]["rows"][0]["status"], "held");
        assert_eq!(response["held"]["rows"][0]["reason"], "a reason");
        assert_eq!(response["held"]["rows"][0]["age_ms"], 5);
        assert_eq!(response["held"]["rows"][0]["hash"], "a".repeat(64));
        assert_eq!(response["held"]["total"], 1);
        assert_eq!(response["held"]["truncated"], false);
        assert!(response["held"]["rows"][0].get("text").is_none());
    }

    #[test]
    fn discard_is_authenticated_and_machine_readable() {
        let doorbell = Doorbell::start(2).unwrap();
        let path = doorbell.path().to_owned();
        let token = doorbell.tokens[0].clone();

        let send = |path: std::path::PathBuf, token: String, id: &'static str| {
            thread::spawn(move || {
                let mut stream = UnixStream::connect(path).unwrap();
                serde_json::to_writer(
                    &mut stream,
                    &WireRequest::Discard(DiscardRequest {
                        token,
                        id: id.to_owned(),
                        room: 2,
                        message: "message-id".to_owned(),
                        hash: "a".repeat(64),
                        hold_sha256: "b".repeat(64),
                    }),
                )
                .unwrap();
                stream.write_all(b"\n").unwrap();
                stream.flush().unwrap();
                serde_json::from_reader::<_, WireResponse>(BufReader::new(stream)).unwrap()
            })
        };

        let rejected = send(path.clone(), "wrong".to_owned(), "discard-rejected");
        let response = serde_json::to_value(rejected.join().unwrap()).unwrap();
        assert_eq!(response["status"], "rejected");
        assert_eq!(response["error"], "invalid capability");

        let client = send(path, token, "discard-roundtrip");
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            match doorbell.try_recv() {
                Ok(DoorbellEvent::Discard(request)) => {
                    assert_eq!(request.room(), 2);
                    assert_eq!(request.message(), "message-id");
                    assert_eq!(request.hash(), "a".repeat(64));
                    assert_eq!(request.hold_sha256(), "b".repeat(64));
                    request.reply_discarded();
                    break;
                }
                Ok(_) => panic!("unexpected Doorbell event"),
                Err(TryRecvError::Empty) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("discard request did not arrive: {error}"),
            }
        }
        let response = serde_json::to_value(client.join().unwrap()).unwrap();
        assert_eq!(response["status"], "discarded");
        assert_eq!(response["ok"], true);
    }

    /// A message that reaches the app but is never answered is a delivery,
    /// not a rejection: the client sees `pending`, one event is queued, and a
    /// resend with the same id is deduped.
    #[test]
    fn a_queued_message_without_a_reply_is_pending_and_deduped() {
        let doorbell = Doorbell::start(2).unwrap();
        let path = doorbell.path().to_owned();
        let token = doorbell.tokens[0].clone();
        let client = thread::spawn(move || {
            let mut stream = UnixStream::connect(path).unwrap();
            serde_json::to_writer(
                &mut stream,
                &WireRequest::Message(MessageRequest {
                    token,
                    id: "pending-message".to_owned(),
                    to: 2,
                    body: "hello".to_owned(),
                    task: None,
                    role: None,
                    hop: 0,
                }),
            )
            .unwrap();
            stream.write_all(b"\n").unwrap();
            stream.flush().unwrap();
            serde_json::from_reader::<_, WireResponse>(BufReader::new(stream)).unwrap()
        });

        // Deliberately never answer the envelope; the server times out and
        // reports pending rather than inviting the client to resend.
        let response = client.join().unwrap();
        assert!(response.ok);
        assert_eq!(response.status, "pending");
        assert_eq!(response.error, None);

        let event = doorbell.try_recv().expect("one event was queued");
        match event {
            DoorbellEvent::Message(envelope) => assert_eq!(envelope.body, "hello"),
            _ => panic!("unexpected doorbell event"),
        }
        assert!(matches!(doorbell.try_recv(), Err(TryRecvError::Empty)));

        let path = doorbell.path().to_owned();
        let token = doorbell.tokens[0].clone();
        let resend = thread::spawn(move || {
            let mut stream = UnixStream::connect(path).unwrap();
            serde_json::to_writer(
                &mut stream,
                &WireRequest::Message(MessageRequest {
                    token,
                    id: "pending-message".to_owned(),
                    to: 2,
                    body: "again".to_owned(),
                    task: None,
                    role: None,
                    hop: 0,
                }),
            )
            .unwrap();
            stream.write_all(b"\n").unwrap();
            stream.flush().unwrap();
            serde_json::from_reader::<_, WireResponse>(BufReader::new(stream)).unwrap()
        });
        let response = resend.join().unwrap();
        assert!(response.ok);
        assert_eq!(response.status, "duplicate");
    }

    /// A roster read is retry-safe, so it keeps the old rejection on timeout.
    #[test]
    fn a_roster_without_a_reply_is_still_rejected() {
        let doorbell = Doorbell::start(2).unwrap();
        let path = doorbell.path().to_owned();
        let token = doorbell.tokens[0].clone();
        let client = thread::spawn(move || {
            let mut stream = UnixStream::connect(path).unwrap();
            serde_json::to_writer(
                &mut stream,
                &WireRequest::Roster(RosterRequest {
                    token,
                    id: "roster-no-reply".to_owned(),
                }),
            )
            .unwrap();
            stream.write_all(b"\n").unwrap();
            stream.flush().unwrap();
            serde_json::from_reader::<_, WireResponse>(BufReader::new(stream)).unwrap()
        });

        // Drain the event but never answer it.
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match doorbell.try_recv() {
                Ok(DoorbellEvent::Roster(_)) => break,
                Ok(_) => panic!("unexpected doorbell event"),
                Err(TryRecvError::Empty) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("roster request did not arrive: {error}"),
            }
        }
        let response = client.join().unwrap();
        assert!(!response.ok);
        assert_eq!(response.status, "rejected");
        assert_eq!(
            response.error.as_deref(),
            Some("Doorbell response timed out")
        );
    }

    /// A few transient accept errors back off instead of ending the listener.
    #[test]
    fn transient_accept_errors_do_not_stop_the_listener() {
        let path = env::temp_dir().join(format!(
            "crowded-accept-test-{}-{}.sock",
            process::id(),
            SOCKET_NONCE.fetch_add(1, Ordering::Relaxed)
        ));
        if path.exists() {
            fs::remove_file(&path).unwrap();
        }
        let listener = UnixListener::bind(&path).unwrap();
        let tokens = vec!["left".to_owned(), "right".to_owned()];
        let (event_tx, events) = mpsc::sync_channel(EVENT_QUEUE_CAPACITY);
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let server = thread::spawn(move || {
            let mut failures_left = 3_u32;
            listener_loop(
                move || {
                    if failures_left > 0 {
                        failures_left -= 1;
                        return Err(io::Error::from(io::ErrorKind::ConnectionAborted));
                    }
                    listener.accept().map(|(stream, _)| stream)
                },
                tokens,
                2,
                event_tx,
                thread_stop,
            );
        });

        let client_path = path.clone();
        let client = thread::spawn(move || {
            let mut stream = UnixStream::connect(client_path).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            serde_json::to_writer(
                &mut stream,
                &WireRequest::Roster(RosterRequest {
                    token: "left".to_owned(),
                    id: "after-failures".to_owned(),
                }),
            )
            .unwrap();
            stream.write_all(b"\n").unwrap();
            stream.flush().unwrap();
            serde_json::from_reader::<_, WireResponse>(BufReader::new(stream)).unwrap()
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match events.try_recv() {
                Ok(DoorbellEvent::Roster(request)) => {
                    request.reply(Vec::new());
                    break;
                }
                Ok(_) => panic!("unexpected doorbell event"),
                Err(TryRecvError::Empty) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("roster request did not arrive: {error}"),
            }
        }
        assert_eq!(client.join().unwrap().status, "listed");

        stop.store(true, Ordering::Relaxed);
        // Unblock the listener's blocking accept so it observes the stop flag.
        // An invalid line keeps that exchange short instead of a 5 s read.
        let mut wake = UnixStream::connect(&path).unwrap();
        wake.write_all(b"not a request\n").unwrap();
        wake.flush().unwrap();
        drop(wake);
        server.join().unwrap();
        let _ = fs::remove_file(&path);
    }

    /// After MAX_ACCEPT_FAILURES consecutive failures the listener gives up
    /// instead of spinning forever.
    #[test]
    fn repeated_accept_failures_end_the_listener() {
        let (event_tx, _events) = mpsc::sync_channel(EVENT_QUEUE_CAPACITY);
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let started = Instant::now();
        let server = thread::spawn(move || {
            listener_loop(
                || Err(io::Error::from(io::ErrorKind::ConnectionAborted)),
                Vec::new(),
                0,
                event_tx,
                thread_stop,
            );
        });
        server.join().unwrap();
        assert!(
            started.elapsed() >= Duration::from_secs(15),
            "the loop must back off before giving up"
        );
        assert!(started.elapsed() < Duration::from_secs(30));
    }
}
