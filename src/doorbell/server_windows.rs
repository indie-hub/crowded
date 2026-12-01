//! Authenticated Windows named-pipe transport for Doorbell events.

use std::{
    collections::{HashSet, VecDeque},
    env,
    ffi::OsStr,
    fs::File,
    io::{self, Read, Write},
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle},
    },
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

use windows_sys::Win32::{
    Foundation::{
        CloseHandle, ERROR_BROKEN_PIPE, ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY,
        ERROR_PIPE_CONNECTED, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
    },
    Security::Authentication::Identity::RtlGenRandom,
    Storage::FileSystem::{
        CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_SHARE_NONE, OPEN_EXISTING,
        PIPE_ACCESS_DUPLEX,
    },
    System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
        PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT, PeekNamedPipe,
    },
};

use super::protocol::*;
use crate::pane::GuestEnvironment;

static PIPE_NONCE: AtomicU64 = AtomicU64::new(1);
const PIPE_BUFFER_BYTES: u32 = 8192;
const WAKE_ATTEMPTS: u32 = 50;
const WAKE_RETRY_DELAY: Duration = Duration::from_millis(10);

pub(crate) struct Doorbell {
    path: PathBuf,
    tokens: Vec<String>,
    events: Receiver<DoorbellEvent>,
    stop: Arc<AtomicBool>,
    listener_thread: Option<JoinHandle<()>>,
}

impl Doorbell {
    pub(crate) fn start(room_count: usize) -> io::Result<Self> {
        let nonce = PIPE_NONCE.fetch_add(1, Ordering::Relaxed);
        let path = PathBuf::from(format!(r"\\.\pipe\crowded-{}-{nonce}", process::id()));

        let tokens = (0..room_count)
            .map(|_| capability_token())
            .collect::<io::Result<Vec<_>>>()?;
        let thread_tokens = tokens.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let (event_tx, events) = mpsc::sync_channel(EVENT_QUEUE_CAPACITY);
        // Creating the first instance here makes startup failure observable and
        // guarantees Drop has a real listener to wake after start returns.
        // HANDLE is not Send, but its pointer-sized value can cross into the
        // listener thread and regain ownership there.
        let first_instance = create_instance(&path, true)? as usize;
        let thread_path = path.clone();
        let listener_thread = thread::spawn(move || {
            listener_loop(
                Some(first_instance),
                thread_path,
                |path| create_instance(path, false),
                connect_instance,
                thread_tokens,
                room_count,
                event_tx,
                thread_stop,
                REQUEST_READ_DEADLINE,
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
}

impl Drop for Doorbell {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // ponytail: the listener thread may be blocked in a synchronous
        // ConnectNamedPipe call; a bounded dummy-client retry unblocks it and
        // detaches only if the listener cannot be reached. Upgrade path:
        // overlapped ConnectNamedPipe with a cancellable wait if shutdown
        // ever needs a stronger guarantee.
        if let Some(handle) = self.listener_thread.take() {
            let mut woke = handle.is_finished();
            for _ in 0..WAKE_ATTEMPTS {
                if woke || handle.is_finished() {
                    woke = true;
                    break;
                }
                match open_client(&self.path) {
                    Ok(dummy) => {
                        drop(dummy);
                        woke = true;
                        break;
                    }
                    Err(error) if retryable_connect(&error) => {
                        thread::sleep(WAKE_RETRY_DELAY);
                    }
                    Err(_) => break,
                }
            }
            // A failed wake must not turn shutdown into an unbounded hang.
            // Dropping a JoinHandle detaches only this already-stopping thread.
            if woke {
                let _ = handle.join();
            }
        }
    }
}

fn capability_token() -> io::Result<String> {
    let mut bytes = [0_u8; 16];
    let ok = unsafe { RtlGenRandom(bytes.as_mut_ptr().cast(), bytes.len() as u32) };
    if !ok {
        return Err(io::Error::last_os_error());
    }
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn wide_null(path: &Path) -> Vec<u16> {
    OsStr::new(path)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

// ponytail: a null security descriptor scopes the pipe to the creating
// process's default DACL rather than an explicit "current user only" ACL
// like Unix's 0600 permission bits. Upgrade path: build an explicit
// SECURITY_ATTRIBUTES restricting access to the current user SID if this
// ever needs Unix-equivalent hardening.
fn create_instance(path: &Path, first: bool) -> io::Result<HANDLE> {
    let wide = wide_null(path);
    let open_mode = PIPE_ACCESS_DUPLEX
        | if first {
            FILE_FLAG_FIRST_PIPE_INSTANCE
        } else {
            0
        };
    let handle = unsafe {
        CreateNamedPipeW(
            wide.as_ptr(),
            open_mode,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            PIPE_BUFFER_BYTES,
            PIPE_BUFFER_BYTES,
            0,
            std::ptr::null(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    Ok(handle)
}

/// Completes the server side of a created pipe instance. A client that
/// connected before this call is the success case, not a failure.
fn connect_instance(handle: HANDLE) -> io::Result<()> {
    if unsafe { ConnectNamedPipe(handle, std::ptr::null_mut()) } != 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(ERROR_PIPE_CONNECTED as i32) {
        return Ok(());
    }
    Err(error)
}

fn retryable_connect(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(code) if code == ERROR_FILE_NOT_FOUND as i32 || code == ERROR_PIPE_BUSY as i32
    )
}

fn open_client(path: &Path) -> io::Result<File> {
    let wide = wide_null(path);
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_NONE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_handle(handle as _) })
}

/// `create` and `connect` are the listener's per-attempt instance steps,
/// injectable so tests can script create and connect failures. `connect`
/// returns `Ok` only for a completed connection: that is the only event that
/// resets the failure streak.
fn listener_loop(
    mut first_instance: Option<usize>,
    path: PathBuf,
    mut create: impl FnMut(&Path) -> io::Result<HANDLE>,
    mut connect: impl FnMut(HANDLE) -> io::Result<()>,
    tokens: Vec<String>,
    room_count: usize,
    events: SyncSender<DoorbellEvent>,
    stop: Arc<AtomicBool>,
    read_deadline: Duration,
) {
    let mut recent_by_room = vec![VecDeque::<Instant>::new(); room_count];
    let mut seen = HashSet::<String>::new();
    let mut seen_order = VecDeque::<String>::new();
    let mut accept_failures = AcceptFailures::new();

    while !stop.load(Ordering::Relaxed) {
        let handle = match first_instance.take() {
            Some(handle) => handle as HANDLE,
            None => match create(&path) {
                Ok(handle) => handle,
                Err(_) => {
                    if accept_failures.failed() {
                        break;
                    }
                    sleep_unless_stopped(accept_failures.backoff(), &stop);
                    continue;
                }
            },
        };

        if connect(handle).is_err() {
            unsafe { CloseHandle(handle) };
            if accept_failures.failed() {
                break;
            }
            sleep_unless_stopped(accept_failures.backoff(), &stop);
            continue;
        }
        accept_failures.connected();

        let mut stream = unsafe { File::from_raw_handle(handle as _) };
        let request = read_request(&stream, read_deadline, &stop);
        let response = match request {
            Ok(WireRequest::Message(request)) => {
                if seen.contains(&request.id) {
                    Some(WireResponse::accepted("duplicate", None))
                } else {
                    match validate_request(&request, &tokens, room_count, &mut recent_by_room) {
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
                    match validate_control(&request, &tokens, room_count, &mut recent_by_room) {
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
                        Ok(from) => match events.try_send(DoorbellEvent::Pulse(DoorbellPulse {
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
                        },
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
                            let event = DoorbellEvent::SessionReport(DoorbellSessionReport {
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
                        match events.try_send(DoorbellEvent::Roster(DoorbellRoster { reply })) {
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

    if let Some(handle) = first_instance {
        unsafe { CloseHandle(handle as HANDLE) };
    }
}

/// How long a read with nothing to consume waits before re-checking the
/// deadline and the stop flag.
const READ_POLL: Duration = Duration::from_millis(10);

/// What one source step found. `Empty` and `Eof` are distinct: only an empty
/// source waits for more input, and only an ended source parses what arrived.
enum Fill {
    /// Nothing is available right now; the loop waits `READ_POLL` and retries.
    Empty,
    /// This many bytes were written into the chunk.
    Data(usize),
    /// The source ended; parse the bytes collected so far.
    Eof,
}

/// Reads one newline-terminated request from `fill`, which reports what one
/// step of the source found. The absolute deadline and the stop flag are
/// checked on every iteration, including while bytes keep arriving, so neither
/// can be postponed by a non-empty stream. Source errors propagate unchanged.
fn read_request_with(
    read_deadline: Duration,
    stop: &AtomicBool,
    mut fill: impl FnMut(&mut [u8]) -> io::Result<Fill>,
) -> io::Result<WireRequest> {
    let deadline = Instant::now() + read_deadline;
    let mut bytes = Vec::with_capacity(4096);
    let mut chunk = [0_u8; 4096];
    loop {
        // Checked even while bytes arrive, so a client that keeps the pipe
        // non-empty cannot outlive the deadline or delay shutdown.
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "request read deadline exceeded",
            ));
        }
        if stop.load(Ordering::Relaxed) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "doorbell is stopping",
            ));
        }
        let capacity_left = MAX_WIRE_BYTES + 1 - bytes.len();
        let want = capacity_left.min(chunk.len());
        let count = match fill(&mut chunk[..want]) {
            Ok(Fill::Empty) => {
                thread::sleep(READ_POLL);
                continue;
            }
            Ok(Fill::Eof) => break,
            Ok(Fill::Data(count)) => count,
            Err(error) => return Err(error),
        };
        bytes.extend_from_slice(&chunk[..count]);
        // Frame at the first newline: bytes after it are not part of this
        // request, and waiting for more input would hang a valid request.
        if let Some(newline) = bytes.iter().position(|byte| *byte == b'\n') {
            if newline >= MAX_WIRE_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "envelope exceeds wire limit",
                ));
            }
            bytes.truncate(newline + 1);
            break;
        }
        if bytes.len() > MAX_WIRE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "envelope exceeds wire limit",
            ));
        }
    }
    serde_json::from_slice(&bytes)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

/// Reads one request from the pipe without blocking past `read_deadline`.
/// A blocking `read_line` on a pipe has no timeout, so a client that writes
/// half a line holds the only listener instance forever. Peeking the available
/// bytes keeps every read non-blocking; the deadline bounds waiting for the
/// rest of the line.
fn read_request(
    stream: &File,
    read_deadline: Duration,
    stop: &AtomicBool,
) -> io::Result<WireRequest> {
    let handle = stream.as_raw_handle() as HANDLE;
    let mut reader = stream;
    read_request_with(read_deadline, stop, |chunk| {
        let available = match peek_available(handle) {
            Ok(available) => available,
            // Only a broken pipe seen by the peek is EOF; the bytes that did
            // arrive are still parsed below.
            Err(error) if error.raw_os_error() == Some(ERROR_BROKEN_PIPE as i32) => {
                return Ok(Fill::Eof);
            }
            Err(error) => return Err(error),
        };
        if available == 0 {
            return Ok(Fill::Empty);
        }
        let want = (available as usize).min(chunk.len());
        // A zero-byte read after a non-empty peek is EOF, but a read error is
        // an error, exactly as the blocking read_line path reported it.
        match reader.read(&mut chunk[..want]) {
            Ok(0) => Ok(Fill::Eof),
            Ok(count) => Ok(Fill::Data(count)),
            Err(error) => Err(error),
        }
    })
}

/// Bytes waiting in the pipe, without consuming them. A broken pipe surfaces
/// as an error and the caller treats it as EOF.
fn peek_available(handle: HANDLE) -> io::Result<u32> {
    let mut available = 0_u32;
    let ok = unsafe {
        PeekNamedPipe(
            handle,
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            &mut available,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(available)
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

fn write_response(stream: &mut File, response: &WireResponse) -> io::Result<()> {
    serde_json::to_writer(&mut *stream, response)?;
    stream.write_all(b"\n")?;
    stream.flush()
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader};
    use std::sync::Mutex;

    use super::*;

    /// A private pipe name for one test.
    fn test_pipe_path(name: &str) -> PathBuf {
        let nonce = PIPE_NONCE.fetch_add(1, Ordering::Relaxed);
        PathBuf::from(format!(
            r"\\.\pipe\crowded-{name}-{}-{nonce}",
            process::id()
        ))
    }

    /// A listener on a private test pipe, plus the event end the test answers
    /// from. `read_deadline` is the value the listener passes to each read.
    struct TestPipe {
        path: PathBuf,
        events: Receiver<DoorbellEvent>,
        stop: Arc<AtomicBool>,
        token: String,
        listener: Option<JoinHandle<()>>,
    }

    impl TestPipe {
        fn start(read_deadline: Duration) -> Self {
            let path = test_pipe_path("test");
            // HANDLE is not Send, so it crosses into the listener thread as a
            // pointer-sized value, exactly like the production start path.
            let first = create_instance(&path, true).unwrap() as usize;
            let token = "left".to_owned();
            let tokens = vec![token.clone(), "right".to_owned()];
            let (event_tx, events) = mpsc::sync_channel(EVENT_QUEUE_CAPACITY);
            let stop = Arc::new(AtomicBool::new(false));
            let thread_stop = Arc::clone(&stop);
            let loop_path = path.clone();
            let listener = thread::spawn(move || {
                listener_loop(
                    Some(first),
                    loop_path,
                    |path| create_instance(path, false),
                    connect_instance,
                    tokens,
                    2,
                    event_tx,
                    thread_stop,
                    read_deadline,
                );
            });
            Self {
                path,
                events,
                stop,
                token,
                listener: Some(listener),
            }
        }
    }

    impl Drop for TestPipe {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            // Unblock a ConnectNamedPipe wait; the stopped read returns at once.
            let _ = open_client(&self.path);
            if let Some(handle) = self.listener.take() {
                let _ = handle.join();
            }
        }
    }

    /// Connects to a pipe that may be between instances for a moment.
    fn connect_with_retry(path: &Path) -> File {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match open_client(path) {
                Ok(client) => return client,
                Err(error) if retryable_connect(&error) && Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("could not connect to the test pipe: {error}"),
            }
        }
    }

    fn answer_one_roster(events: &Receiver<DoorbellEvent>, deadline: Instant) {
        loop {
            match events.try_recv() {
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
                    return;
                }
                Ok(_) => panic!("unexpected Doorbell event"),
                Err(TryRecvError::Empty) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("roster request did not arrive: {error}"),
            }
        }
    }

    #[test]
    fn capability_tokens_are_random_and_doorbell_shuts_down_cleanly() {
        let doorbell = Doorbell::start(2).unwrap();
        assert_ne!(doorbell.tokens[0], doorbell.tokens[1]);
        drop(doorbell);
    }

    #[test]
    fn roster_is_authenticated_and_machine_readable() {
        let doorbell = Doorbell::start(2).unwrap();
        let path = doorbell.path().to_owned();
        let token = doorbell.tokens[0].clone();
        let client = thread::spawn(move || {
            let mut stream = open_client(&path).unwrap();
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

        let deadline = Instant::now() + Duration::from_secs(2);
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
        assert_eq!(response["rooms"][0]["vendor"], "openai");
        assert_eq!(response["rooms"][0]["headroom"], true);
    }

    /// The named-pipe transport must agree with the Unix one: a queued
    /// message that is never answered is pending, not rejected, and the id
    /// is remembered so a resend is a duplicate.
    #[test]
    fn a_queued_message_without_a_reply_is_pending_and_deduped() {
        let doorbell = Doorbell::start(2).unwrap();
        let path = doorbell.path().to_owned();
        let token = doorbell.tokens[0].clone();
        let client = thread::spawn(move || {
            let mut stream = open_client(&path).unwrap();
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
            let mut stream = open_client(&path).unwrap();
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

    /// A client that writes half a line and holds the pipe open is rejected at
    /// the read deadline, and does not stop later clients from being served.
    #[test]
    fn a_stalled_partial_request_is_rejected_and_later_clients_are_served() {
        let pipe = TestPipe::start(Duration::from_millis(200));
        let mut stalled = connect_with_retry(&pipe.path);
        stalled.write_all(b"{\"kind\":").unwrap();
        stalled.flush().unwrap();

        let started = Instant::now();
        let mut line = String::new();
        BufReader::new(&stalled).read_line(&mut line).unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the request read deadline must bound a stalled request"
        );
        let rejected: WireResponse = serde_json::from_str(&line).unwrap();
        assert!(!rejected.ok);
        assert_eq!(rejected.status, "rejected");

        // The stalled client is still open: a second authenticated client must
        // still complete a roster round trip on the next pipe instance.
        let path = pipe.path.clone();
        let token = pipe.token.clone();
        let client = thread::spawn(move || {
            let mut stream = connect_with_retry(&path);
            serde_json::to_writer(
                &mut stream,
                &WireRequest::Roster(RosterRequest {
                    token,
                    id: "after-stall".to_owned(),
                }),
            )
            .unwrap();
            stream.write_all(b"\n").unwrap();
            stream.flush().unwrap();
            serde_json::from_reader::<_, WireResponse>(BufReader::new(stream)).unwrap()
        });
        answer_one_roster(&pipe.events, Instant::now() + Duration::from_secs(2));
        assert_eq!(client.join().unwrap().status, "listed");
        drop(stalled);
    }

    /// A valid request split across two writes, with a gap inside the read
    /// deadline, still parses.
    #[test]
    fn a_request_split_across_writes_within_the_deadline_parses() {
        let pipe = TestPipe::start(Duration::from_millis(500));
        let path = pipe.path.clone();
        let token = pipe.token.clone();
        let client = thread::spawn(move || {
            let mut stream = connect_with_retry(&path);
            let mut wire = serde_json::to_vec(&WireRequest::Message(MessageRequest {
                token,
                id: "split-request".to_owned(),
                to: 2,
                body: "hello in two writes".to_owned(),
                task: None,
                role: None,
                hop: 0,
            }))
            .unwrap();
            wire.push(b'\n');
            let split = wire.len() / 2;
            stream.write_all(&wire[..split]).unwrap();
            stream.flush().unwrap();
            thread::sleep(Duration::from_millis(100));
            stream.write_all(&wire[split..]).unwrap();
            stream.flush().unwrap();
            serde_json::from_reader::<_, WireResponse>(BufReader::new(stream)).unwrap()
        });

        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match pipe.events.try_recv() {
                Ok(DoorbellEvent::Message(envelope)) => {
                    assert_eq!(envelope.body, "hello in two writes");
                    envelope.reply_injected(1);
                    break;
                }
                Ok(_) => panic!("unexpected Doorbell event"),
                Err(TryRecvError::Empty) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("split request did not arrive: {error}"),
            }
        }
        let response = client.join().unwrap();
        assert!(response.ok);
        assert_eq!(response.status, "injected");
    }

    /// A client that keeps sending bytes on a real pipe still ends at the read
    /// deadline. The writes are slower than `READ_POLL`, so this bounds the
    /// real pipe path; the continuously non-empty case is covered by the
    /// injected-stream tests below.
    #[test]
    fn a_trickling_request_is_rejected_at_the_deadline() {
        let pipe = TestPipe::start(Duration::from_millis(200));
        let path = pipe.path.clone();
        let client = thread::spawn(move || {
            let mut stream = connect_with_retry(&path);
            let started = Instant::now();
            let mut wrote_for = Duration::ZERO;
            for _ in 0..40 {
                // No newline: only the deadline can end the read.
                if stream
                    .write_all(b"{")
                    .and_then(|()| stream.flush())
                    .is_err()
                {
                    break;
                }
                wrote_for = started.elapsed();
                thread::sleep(Duration::from_millis(50));
            }
            wrote_for
        });
        let wrote_for = client.join().unwrap();
        assert!(
            wrote_for < Duration::from_secs(1),
            "the read must end while bytes still arrive; the client wrote for {wrote_for:?}"
        );
    }

    /// Bytes after the first newline are not part of this request: the line is
    /// served without waiting for more input.
    #[test]
    fn trailing_bytes_after_the_newline_are_ignored() {
        let pipe = TestPipe::start(Duration::from_millis(500));
        let path = pipe.path.clone();
        let token = pipe.token.clone();
        let client = thread::spawn(move || {
            let mut stream = connect_with_retry(&path);
            let mut wire = serde_json::to_vec(&WireRequest::Roster(RosterRequest {
                token,
                id: "trailing-bytes".to_owned(),
            }))
            .unwrap();
            wire.push(b'\n');
            // No second newline: a reader that frames on the buffer's last
            // byte would wait for the deadline instead of serving the line.
            wire.extend_from_slice(b"{\"kind\":\"roster\"}");
            stream.write_all(&wire).unwrap();
            stream.flush().unwrap();
            serde_json::from_reader::<_, WireResponse>(BufReader::new(stream)).unwrap()
        });
        answer_one_roster(&pipe.events, Instant::now() + Duration::from_secs(2));
        assert_eq!(client.join().unwrap().status, "listed");
    }

    /// One scripted accept attempt.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum AcceptStep {
        CreateFails,
        ConnectFails,
        Connects,
    }

    /// The attempts a scripted listener will take, in order, and how many it
    /// consumed.
    struct Script {
        steps: VecDeque<AcceptStep>,
        attempts: u32,
    }

    impl Script {
        /// Consumes a scripted create failure. Any other step leaves instance
        /// creation to the real pipe.
        fn create_failed(&mut self) -> bool {
            if self.steps.front() == Some(&AcceptStep::CreateFails) {
                self.steps.pop_front();
                return true;
            }
            false
        }

        /// The connect step for this attempt, once creation succeeded.
        fn next_connect(&mut self) -> AcceptStep {
            self.steps.pop_front().unwrap_or(AcceptStep::ConnectFails)
        }
    }

    /// Only a completed connection resets the failure streak, and it resets it
    /// fully: mixed create and connect failures before a successful connection
    /// do not count toward the streak after it, and MAX_ACCEPT_FAILURES
    /// consecutive failures after it must still stop the listener.
    ///
    /// Mutations: moving `accept_failures.connected()` in front of
    /// `connect(handle)` resets the streak on every attempt, so the listener
    /// never stops and the attempt count runs past `expected`; removing the
    /// reset stops it at attempt `BEFORE + MAX` instead of `expected`.
    #[test]
    fn a_successful_connection_resets_the_accept_failure_streak() {
        const BEFORE: u32 = 3;
        let expected = BEFORE + 1 + MAX_ACCEPT_FAILURES;

        let mut steps = VecDeque::new();
        for attempt in 0..BEFORE {
            steps.push_back(if attempt % 2 == 0 {
                AcceptStep::CreateFails
            } else {
                AcceptStep::ConnectFails
            });
        }
        steps.push_back(AcceptStep::Connects);
        for attempt in 0..MAX_ACCEPT_FAILURES {
            steps.push_back(if attempt % 2 == 0 {
                AcceptStep::ConnectFails
            } else {
                AcceptStep::CreateFails
            });
        }

        let script = Arc::new(Mutex::new(Script { steps, attempts: 0 }));
        let path = test_pipe_path("streak");
        let (event_tx, _events) = mpsc::sync_channel(EVENT_QUEUE_CAPACITY);
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);

        let create_script = Arc::clone(&script);
        let create_stop = Arc::clone(&stop);
        let connect_script = Arc::clone(&script);
        let connect_path = path.clone();
        let listener = thread::spawn(move || {
            listener_loop(
                None,
                path,
                move |path| {
                    let mut script = create_script.lock().unwrap();
                    script.attempts = script.attempts.saturating_add(1);
                    // A listener that never stops would spin: stop it so the
                    // assertion fails instead of the test hanging.
                    if script.attempts > expected + 10 {
                        create_stop.store(true, Ordering::Relaxed);
                    }
                    if script.create_failed() {
                        return Err(io::Error::from(io::ErrorKind::PermissionDenied));
                    }
                    drop(script);
                    create_instance(path, false)
                },
                move |handle| match connect_script.lock().unwrap().next_connect() {
                    AcceptStep::Connects => {
                        // A real client completes the connect at once.
                        let client = connect_with_retry(&connect_path);
                        let result = connect_instance(handle);
                        drop(client);
                        result
                    }
                    _ => Err(io::Error::from(io::ErrorKind::ConnectionAborted)),
                },
                Vec::new(),
                0,
                event_tx,
                thread_stop,
                Duration::from_millis(500),
            );
        });

        listener.join().unwrap();
        assert_eq!(
            script.lock().unwrap().attempts,
            expected,
            "the listener must stop after the post-success streak, not before"
        );
    }

    /// A source that never reports an empty pipe must still end at the absolute
    /// deadline.
    ///
    /// Mutation: moving the deadline check into the `Fill::Empty` branch (the
    /// old check-only-when-empty loop) never reaches the deadline check; the
    /// guard error below then surfaces instead of TimedOut.
    #[test]
    fn a_continuously_available_stream_still_hits_the_deadline() {
        let stop = AtomicBool::new(false);
        let mut bytes = 0_u32;
        let started = Instant::now();
        // Bounds a mutated loop that ignores its deadline; the correct loop
        // ends at 200 ms, well before this.
        let guard = started + Duration::from_secs(1);
        let error = read_request_with(Duration::from_millis(200), &stop, |chunk| {
            if Instant::now() >= guard {
                return Err(io::Error::other("stream guard"));
            }
            // No newline, always one byte: the pipe is never empty.
            chunk[0] = b'{';
            bytes = bytes.saturating_add(1);
            Ok(Fill::Data(1))
        })
        .err()
        .expect("a continuously available stream must still end the read");
        let elapsed = started.elapsed();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(bytes > 1, "the stream must keep bytes available");
        assert!(
            elapsed < Duration::from_secs(2),
            "the read ended {elapsed:?} after it started"
        );
    }

    /// A stop request must end the read while bytes keep arriving.
    ///
    /// Mutation: the same empty-only placement leaves the stop flag unread, so
    /// the guard error below surfaces instead of Interrupted.
    #[test]
    fn a_stop_request_ends_a_continuously_available_stream() {
        let stop = Arc::new(AtomicBool::new(false));
        let setter = Arc::clone(&stop);
        let writer = thread::spawn(move || {
            // Let the read loop enter its byte-arriving path first.
            thread::sleep(Duration::from_millis(20));
            setter.store(true, Ordering::Relaxed);
        });
        let started = Instant::now();
        let guard = started + Duration::from_secs(1);
        let error = read_request_with(Duration::from_secs(5), &stop, |chunk| {
            if Instant::now() >= guard {
                return Err(io::Error::other("stream guard"));
            }
            chunk[0] = b'{';
            Ok(Fill::Data(1))
        })
        .err()
        .expect("a stop request must end the read");
        writer.join().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "a stop request must not wait for the read deadline"
        );
    }

    /// `Fill::Eof` parses the bytes that already arrived instead of waiting for
    /// more, and a source error propagates unchanged. Neither case is treated
    /// like an empty source.
    #[test]
    fn eof_parses_the_collected_bytes_and_source_errors_propagate() {
        let wire = serde_json::to_vec(&WireRequest::Roster(RosterRequest {
            token: "left".to_owned(),
            id: "eof-request".to_owned(),
        }))
        .unwrap();
        let mut sent = 0_usize;
        let request = read_request_with(Duration::from_secs(1), &AtomicBool::new(false), |chunk| {
            if sent >= wire.len() {
                return Ok(Fill::Eof);
            }
            let count = (wire.len() - sent).min(chunk.len());
            chunk[..count].copy_from_slice(&wire[sent..sent + count]);
            sent += count;
            Ok(Fill::Data(count))
        })
        .expect("a complete request followed by EOF must parse");
        match request {
            WireRequest::Roster(roster) => assert_eq!(roster.id, "eof-request"),
            _ => panic!("unexpected request kind"),
        }

        let error = read_request_with(Duration::from_secs(1), &AtomicBool::new(false), |_| {
            Err(io::Error::from(io::ErrorKind::PermissionDenied))
        })
        .err()
        .expect("a source error must surface");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    }
}
