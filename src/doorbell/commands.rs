//! Doorbell command-line clients.

use std::{
    env,
    io::{self, IsTerminal, Read},
    process,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::Deserialize;

use crate::room_detail::DetailEvent;

#[cfg(unix)]
use super::client_unix::send_request;
#[cfg(windows)]
use super::client_windows::send_request;
use super::protocol::*;

pub(super) struct SendArgs {
    pub(super) target: usize,
    pub(super) task: Option<String>,
    pub(super) role: Option<String>,
    pub(super) body: String,
}

const SEND_USAGE: &str = "usage: crowded send ROOM [--task ID] [--role ROLE] [--] MESSAGE";

#[cfg(not(any(unix, windows)))]
fn send_request(_: &WireRequest) -> Result<WireResponse, ExchangeError> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "Doorbell local transport is not available on this platform",
    )
    .into())
}

pub(super) fn parse_send_args(args: impl IntoIterator<Item = String>) -> Result<SendArgs, String> {
    let mut args = args.into_iter();
    let target = args
        .next()
        .ok_or_else(|| SEND_USAGE.to_owned())?
        .parse()
        .map_err(|_| SEND_USAGE.to_owned())?;
    let mut task = None;
    let mut role = None;
    let mut body = Vec::new();

    while let Some(argument) = args.next() {
        match argument.as_str() {
            "--task" => {
                let value = args
                    .next()
                    .ok_or_else(|| "--task requires an ID".to_owned())?;
                if task.replace(value).is_some() {
                    return Err("--task may appear only once".to_owned());
                }
            }
            "--role" => {
                let value = args
                    .next()
                    .ok_or_else(|| "--role requires a role".to_owned())?;
                if role.replace(value).is_some() {
                    return Err("--role may appear only once".to_owned());
                }
            }
            "--" => {
                body.extend(args);
                break;
            }
            _ => {
                body.push(argument);
                body.extend(args);
                break;
            }
        }
    }

    let body = body.join(" ");
    if body.is_empty() {
        return Err(SEND_USAGE.to_owned());
    }
    validate_label("task", task.as_deref())?;
    validate_label("role", role.as_deref())?;
    Ok(SendArgs {
        target,
        task,
        role,
        body,
    })
}

pub(crate) fn send_command() -> Result<(), Box<dyn std::error::Error>> {
    let args = parse_send_args(env::args().skip(2))?;

    let token = env::var("CROWDED_TOKEN").map_err(|_| "CROWDED_TOKEN is not set")?;
    let room = env::var("CROWDED_ROOM").unwrap_or_else(|_| "external".to_owned());
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let request = WireRequest::Message(MessageRequest {
        token,
        id: format!("{room}-{}-{now}", process::id()),
        to: args.target,
        body: args.body,
        task: args.task,
        role: args.role,
        hop: 0,
    });

    let response = send_within(request, CLIENT_DEADLINE).map_err(queued_advice)?;
    println!("{}", serde_json::to_string(&response)?);
    if let Some(advice) = pending_advice(&response) {
        eprintln!("{advice}");
    }
    response.into_result("Doorbell rejected envelope")
}

const CONTROL_USAGE: &str = "usage: crowded control ROOM clear | resume | model MODEL | \
     effort LEVEL | model MODEL effort LEVEL";

pub(super) fn parse_control_args(
    args: impl IntoIterator<Item = String>,
) -> Result<(usize, ControlAction), String> {
    let mut args = args.into_iter().peekable();
    let target = args
        .next()
        .ok_or_else(|| CONTROL_USAGE.to_owned())?
        .parse()
        .map_err(|_| CONTROL_USAGE.to_owned())?;
    if args.peek().is_some_and(|next| next == "clear") {
        args.next();
        if args.next().is_none() {
            return Ok((target, ControlAction::ClearContext));
        }
        return Err(CONTROL_USAGE.to_owned());
    }
    if args.peek().is_some_and(|next| next == "resume") {
        args.next();
        if args.next().is_none() {
            return Ok((target, ControlAction::Resume));
        }
        return Err(CONTROL_USAGE.to_owned());
    }
    let mut model = None;
    let mut effort = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "clear" | "resume" => return Err(CONTROL_USAGE.to_owned()),
            "model" => {
                if model.is_some() {
                    return Err(CONTROL_USAGE.to_owned());
                }
                let value = args.next().ok_or_else(|| CONTROL_USAGE.to_owned())?;
                model = Some(value);
            }
            "effort" => {
                if effort.is_some() {
                    return Err(CONTROL_USAGE.to_owned());
                }
                let value = args.next().ok_or_else(|| CONTROL_USAGE.to_owned())?;
                let parsed = match value.as_str() {
                    "low" => Effort::Low,
                    "medium" => Effort::Medium,
                    "high" => Effort::High,
                    "xhigh" => Effort::Xhigh,
                    "max" => Effort::Max,
                    _ => return Err(CONTROL_USAGE.to_owned()),
                };
                effort = Some(parsed);
            }
            _ => return Err(CONTROL_USAGE.to_owned()),
        }
    }
    if model.is_none() && effort.is_none() {
        return Err(CONTROL_USAGE.to_owned());
    }
    Ok((target, ControlAction::Configure { model, effort }))
}

pub(crate) fn control_command() -> Result<(), Box<dyn std::error::Error>> {
    let (target, action) = parse_control_args(env::args().skip(2))?;
    let token = env::var("CROWDED_TOKEN").map_err(|_| "CROWDED_TOKEN is not set")?;
    let room = env::var("CROWDED_ROOM").unwrap_or_else(|_| "external".to_owned());
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let request = WireRequest::Control(ControlRequest {
        token,
        id: format!("{room}-control-{}-{now}", process::id()),
        to: target,
        action,
    });

    let response = send_within(request, CLIENT_DEADLINE).map_err(queued_advice)?;
    println!("{}", serde_json::to_string(&response)?);
    if let Some(advice) = pending_advice(&response) {
        eprintln!("{advice}");
    }
    response.into_result("Doorbell rejected control")
}

pub(crate) fn pulse_command() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args().skip(2);
    let state = match args.next().as_deref() {
        Some("starting") => PulseState::Starting,
        Some("thinking") => PulseState::Thinking,
        Some("working") => PulseState::Working,
        Some("ready") => PulseState::Ready,
        Some("error") => PulseState::Error,
        Some("offline") => PulseState::Offline,
        _ => {
            return Err(PULSE_USAGE.into());
        }
    };
    let mut model: Option<String> = None;
    let mut detail = None;
    let mut from_hook = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--model" => {
                let value = args.next().ok_or(PULSE_USAGE)?;
                if value.is_empty() {
                    return Err(PULSE_USAGE.into());
                }
                model = Some(value);
            }
            "--hook-stdin" => from_hook = true,
            _ => return Err(PULSE_USAGE.into()),
        }
    }
    if from_hook {
        if model.is_some() {
            return Err("--model and --hook-stdin cannot be combined".into());
        }
        let mut text = String::new();
        let captured = (!io::stdin().is_terminal())
            .then(|| io::stdin().read_to_string(&mut text).ok().map(|_| &text))
            .flatten();
        if let Some(text) = captured {
            model = hook_payload_model(text.as_bytes());
            detail = Some(hook_payload_detail(text.as_bytes()));
        }
    }
    let token = env::var("CROWDED_TOKEN").map_err(|_| "CROWDED_TOKEN is not set")?;
    let room = env::var("CROWDED_ROOM").unwrap_or_else(|_| "external".to_owned());
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let response = send_within(
        WireRequest::Pulse(PulseRequest {
            token,
            id: format!("{room}-pulse-{}-{now}", process::id()),
            state,
            model,
            detail,
        }),
        CLIENT_DEADLINE,
    )?;
    response.into_result("Doorbell rejected pulse")
}

const PULSE_USAGE: &str = "usage: crowded pulse starting|thinking|working|ready|error|offline [--model MODEL | --hook-stdin]";

/// A permissive view of a vendor hook payload: the pulse hook reads the
/// optional active `model` and Claude Code's sub-agent events. Unknown fields
/// are ignored so the same reader works for Claude, Codex, and any future hook
/// shape.
#[derive(Deserialize)]
struct HookPayload {
    model: Option<String>,
    hook_event_name: Option<String>,
    agent_id: Option<String>,
    agent_type: Option<String>,
}

/// Reads a vendor hook JSON payload and returns its `model` field when present
/// and usable, so a generated hook command can hand the runtime-reported model
/// to `crowded pulse --hook-stdin` without shell-side JSON parsing. Returns
/// `None` when the input is not JSON, carries no model, or the model is not
/// a usable slug; the pulse then degrades to the plain no-model report.
fn hook_payload_model<R: io::Read>(mut input: R) -> Option<String> {
    let mut text = String::new();
    input.read_to_string(&mut text).ok()?;
    let payload: HookPayload = serde_json::from_str(&text).ok()?;
    payload.model.filter(|model| {
        !model.is_empty()
            && model.len() <= MAX_MODEL_BYTES
            && !model.starts_with('-')
            && !model.chars().any(char::is_control)
    })
}

/// Reads a vendor hook JSON payload and returns the sub-agent events it
/// describes. Claude Code emits `SubagentStart`/`SubagentStop`; every other
/// event name or payload yields an empty list.
fn hook_payload_detail<R: io::Read>(mut input: R) -> Vec<DetailEvent> {
    let mut text = String::new();
    if input.read_to_string(&mut text).is_err() {
        return Vec::new();
    }
    let Ok(payload) = serde_json::from_str::<HookPayload>(&text) else {
        return Vec::new();
    };
    hook_detail_events(&payload)
}

fn hook_detail_events(payload: &HookPayload) -> Vec<DetailEvent> {
    let mut events = Vec::new();
    match payload.hook_event_name.as_deref() {
        Some("SubagentStart") => {
            if let Some(id) = payload.agent_id.as_deref() {
                events.push(DetailEvent::SubAgentStarted {
                    id: id.to_owned(),
                    kind: payload
                        .agent_type
                        .clone()
                        .unwrap_or_else(|| "task".to_owned()),
                });
            }
        }
        Some("SubagentStop") => {
            if let Some(id) = payload.agent_id.as_deref() {
                events.push(DetailEvent::SubAgentStopped { id: id.to_owned() });
            }
        }
        _ => {}
    }
    events
}

const SESSION_REPORT_USAGE: &str = "usage: crowded session-report [--session ID] [--pending] [--ack] (the id may also arrive as JSON on stdin with session_id or sessionID). Without --ack the command is silent and always exits 0, so a hook never breaks its CLI. With --ack it exits 0 only when Crowded accepted the report: 2 usage or nothing to report, 3 invalid session id, 4 not configured (no token or unusable environment), 5 Crowded unreachable or silent for 4 seconds, 6 report rejected, 7 queued but not yet confirmed";

/// The most a report exchange (connect, write, read) may take. A hook must
/// never hang, and a server that accepts the request and never answers would
/// otherwise block the command forever. The shared clients set no deadline, so
/// `session-report` bounds the whole exchange itself: a worker thread does the
/// exchange and the command stops waiting for it, which works the same on the
/// Unix socket and the Windows pipe, where std has no connect timeout.
const SESSION_REPORT_DEADLINE: Duration = Duration::from_secs(4);

/// The most a plain doorbell command (send, control, pulse, roster) may take.
/// Longer than the server's worst case (a 5 s request read plus a 2 s reply
/// wait), so a queued request is not cut short before its answer can arrive.
const CLIENT_DEADLINE: Duration = Duration::from_secs(10);

/// Why one doorbell exchange produced no answer. A stalled exchange (possibly
/// queued) is distinct from a transport error (nothing was sent).
enum SendFailure {
    /// No answer arrived before the deadline; the request may be queued.
    NoAnswer { deadline: Duration },
    /// The transport itself failed, so nothing was delivered.
    Transport(ExchangeError),
}

impl std::fmt::Display for SendFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoAnswer { deadline } => write!(
                formatter,
                "Crowded did not answer within {} seconds",
                deadline.as_secs()
            ),
            Self::Transport(error) => error.fmt(formatter),
        }
    }
}

impl std::fmt::Debug for SendFailure {
    /// `main` returns `Result`, so the runtime prints `Err` with `Debug`.
    /// A timeout must read as the plain message, and a transport error must
    /// read exactly as it did before the exchange gained a deadline.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoAnswer { .. } => std::fmt::Display::fmt(self, formatter),
            Self::Transport(error) => std::fmt::Debug::fmt(error, formatter),
        }
    }
}

impl std::error::Error for SendFailure {}

/// A command failure whose CLI text is its Display text. The runtime prints
/// `Err` from `main` with `Debug`, so Debug must not add quotes or a wrapper.
struct CliMessage(String);

impl std::fmt::Display for CliMessage {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::fmt::Debug for CliMessage {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, formatter)
    }
}

impl std::error::Error for CliMessage {}

/// A stalled send or control may already be queued, so its error says not to
/// resend. Roster and pulse stay retry-safe and keep the plain text.
fn queued_advice(failure: SendFailure) -> Box<dyn std::error::Error> {
    match failure {
        SendFailure::NoAnswer { deadline } => Box::new(CliMessage(format!(
            "Crowded did not answer within {} seconds; the request may have been queued, do not resend",
            deadline.as_secs()
        ))),
        SendFailure::Transport(error) => error,
    }
}

fn send_within(request: WireRequest, deadline: Duration) -> Result<WireResponse, SendFailure> {
    send_within_using(deadline, move || send_request(&request))
}

/// Runs one exchange on a worker thread and waits at most `deadline`. The
/// shared clients set no socket deadline, so this bound is the only thing
/// between a stalled server and a hung CLI. A timed-out worker is left to die
/// with the short-lived command process: the command performs one exchange and
/// exits, so joining a blocked worker would only turn a timeout into a hang.
fn send_within_using(
    deadline: Duration,
    exchange: impl FnOnce() -> Result<WireResponse, ExchangeError> + Send + 'static,
) -> Result<WireResponse, SendFailure> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let _ = sender.send(exchange().map_err(SendFailure::Transport));
    });
    receiver
        .recv_timeout(deadline)
        .unwrap_or_else(|_| Err(SendFailure::NoAnswer { deadline }))
}

/// How `--ack` reports a failed report: each cause has its own exit status so a
/// caller that needs proof of delivery can tell them apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReportFailure {
    Usage,
    InvalidId,
    NotConfigured,
    Unreachable,
    Rejected,
    Pending,
}

impl ReportFailure {
    fn exit_code(self) -> i32 {
        match self {
            ReportFailure::Usage => 2,
            ReportFailure::InvalidId => 3,
            ReportFailure::NotConfigured => 4,
            ReportFailure::Unreachable => 5,
            ReportFailure::Rejected => 6,
            ReportFailure::Pending => 7,
        }
    }
}

/// A queued-but-unconfirmed answer is not a rejection and not a success: the
/// app may have acted, so `--ack` must report it distinctly and the hook must
/// not resend.
fn report_result(response: WireResponse) -> Result<(), (ReportFailure, String)> {
    if !response.ok {
        return Err((
            ReportFailure::Rejected,
            response.error.unwrap_or_else(|| response.status.clone()),
        ));
    }
    if response.status == "pending" {
        return Err((
            ReportFailure::Pending,
            "queued, not yet confirmed by Crowded".to_owned(),
        ));
    }
    Ok(())
}

/// What the hook reported: a session id, a between-sessions mark, or both.
struct SessionReport {
    session: Option<String>,
    pending: bool,
}

fn parse_session_report_args(
    args: impl IntoIterator<Item = String>,
) -> Result<SessionReport, String> {
    let mut args = args.into_iter();
    let mut session = None;
    let mut pending = false;
    let mut ack = false;
    while let Some(argument) = args.next() {
        match argument.as_str() {
            "--session" => {
                let value = args
                    .next()
                    .ok_or_else(|| "--session requires an ID".to_owned())?;
                if session.replace(value).is_some() {
                    return Err("--session may appear only once".to_owned());
                }
            }
            "--pending" => {
                if pending {
                    return Err("--pending may appear only once".to_owned());
                }
                pending = true;
            }
            "--ack" => {
                if ack {
                    return Err("--ack may appear only once".to_owned());
                }
                ack = true;
            }
            _ => return Err(SESSION_REPORT_USAGE.to_owned()),
        }
    }
    Ok(SessionReport { session, pending })
}

/// What stdin said, when the caller gave no `--session`. A hook either pipes
/// a JSON payload and closes, or leaves the pipe open; the read below is
/// bounded so an open pipe can never hang the hook.
enum StdinSession {
    /// Nothing arrived, or nothing parseable: proceed without a session id.
    Absent,
    /// A session key arrived but its value is unusable: reject before
    /// contacting the server, even with `--pending`.
    Invalid,
    /// A usable session id from `session_id` (Codex) or `sessionID`.
    Valid(String),
}

/// How long a piped stdin may take to deliver its bytes before the command
/// proceeds without them. Genuine hook payloads are already waiting; only an
/// open pipe that never delivers anything waits the whole bound. This is the
/// bound for `--pending`, which can answer from the mark alone and must never
/// make a hook wait.
const STDIN_WAIT: Duration = Duration::from_millis(500);

/// How long `session-report` waits for stdin when stdin is the only place a
/// report can come from: no `--session` and no `--pending`, so a JSON payload
/// on the pipe is the whole report. A hook that creates a session during a
/// slow frame may write well after the command starts, so this bound is long
/// enough to catch such a payload and still ends the process in time.
const STDIN_REPORT_WAIT: Duration = Duration::from_secs(5);

/// Reads a hook payload from already-collected stdin bytes. Unknown fields
/// are ignored so the same reader works for Claude, Codex, and any future
/// hook shape. Only a truncated or malformed document counts as absent,
/// never a false rejection: a key that is present with any non-string
/// value, `null` included, is invalid, and only a missing key is absent.
fn parse_session_payload(bytes: &[u8]) -> StdinSession {
    if bytes.is_empty() {
        return StdinSession::Absent;
    }
    // Anything that is not one whole JSON document has not arrived yet, so
    // the caller keeps waiting rather than calling it absent.
    let Ok(payload) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        return StdinSession::Absent;
    };
    for key in ["session_id", "sessionID"] {
        match payload.get(key) {
            // Only a missing key is absent.
            None => {}
            Some(serde_json::Value::String(id)) => {
                return if valid_session_id(id) {
                    StdinSession::Valid(id.clone())
                } else {
                    StdinSession::Invalid
                };
            }
            // Present with a value no session id can have, null included:
            // reject it before contacting the server instead of pretending
            // the key was not there.
            Some(_) => return StdinSession::Invalid,
        }
    }
    StdinSession::Absent
}

/// Whether stdin already holds one whole JSON document. The payload is then
/// as complete as it will ever get, so waiting for EOF would add nothing.
fn payload_is_complete(bytes: &[u8]) -> bool {
    !bytes.is_empty() && serde_json::from_slice::<serde_json::Value>(bytes).is_ok()
}

/// Collects stdin until the payload is complete, EOF arrives, or `bound`
/// expires. An open pipe that never delivers anything yields whatever
/// (possibly nothing) arrived in time.
fn read_stdin_bounded(bound: Duration) -> Vec<u8> {
    let buffer = Arc::new(Mutex::new(Vec::new()));
    let worker = Arc::clone(&buffer);
    let at_end = Arc::new(AtomicBool::new(false));
    let worker_at_end = Arc::clone(&at_end);
    let (arrival, arrived) = mpsc::channel::<()>();
    thread::spawn(move || {
        let mut chunk = [0u8; 4096];
        let stdin = io::stdin();
        let mut locked = stdin.lock();
        loop {
            match locked.read(&mut chunk) {
                Ok(0) => break,
                Ok(count) => {
                    worker
                        .lock()
                        .expect("stdin buffer is never poisoned")
                        .extend_from_slice(&chunk[..count]);
                    let _ = arrival.send(());
                }
                Err(_) => break,
            }
        }
        worker_at_end.store(true, Ordering::SeqCst);
        let _ = arrival.send(());
    });
    let started = Instant::now();
    loop {
        {
            let held = buffer.lock().expect("stdin buffer is never poisoned");
            if at_end.load(Ordering::SeqCst) || payload_is_complete(&held) {
                return held.clone();
            }
        }
        let remaining = bound.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            break;
        }
        let _ = arrived.recv_timeout(remaining);
    }
    buffer
        .lock()
        .expect("stdin buffer is never poisoned")
        .clone()
}

/// A hook may deliver the id as JSON on stdin, as `session_id` (Codex) or
/// `sessionID` (Claude/OpenCode). Anything else yields no id.
/// Test-only now: production reads through [`parse_session_payload`].
#[cfg(test)]
fn session_id_from_reader<R: io::Read>(mut input: R) -> Option<String> {
    let mut text = Vec::new();
    input.read_to_end(&mut text).ok()?;
    match parse_session_payload(&text) {
        StdinSession::Valid(id) => Some(id),
        StdinSession::Absent | StdinSession::Invalid => None,
    }
}

/// A session id is an opaque hook string: non-empty, bounded, and a
/// conservative charset. Anything else is rejected before contacting the
/// server, so a malformed payload can never rebind a room.
fn valid_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_SESSION_BYTES
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

/// Reports this room's session to Crowded from a hook. Silent on stdout in
/// every outcome: hook stdout can become model context. Failures get at most
/// one short stderr line. Without `--ack` it always exits 0, so a hook never
/// breaks its CLI; with `--ack` the exit status says whether Crowded accepted
/// the report (see `SESSION_REPORT_USAGE`).
pub(crate) fn session_report_command() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = env::args().skip(2).collect();
    let ack = args.iter().any(|argument| argument == "--ack");
    match deliver_session_report(args) {
        Ok(()) => Ok(()),
        Err((failure, message)) => {
            eprintln!("crowded session-report: {message}");
            if ack {
                process::exit(failure.exit_code());
            }
            Ok(())
        }
    }
}

fn deliver_session_report(args: Vec<String>) -> Result<(), (ReportFailure, String)> {
    let report = parse_session_report_args(args).map_err(|error| (ReportFailure::Usage, error))?;
    let malformed = || {
        (
            ReportFailure::InvalidId,
            "ignoring a malformed session id".to_owned(),
        )
    };
    let session = match report.session {
        Some(id) => {
            if !valid_session_id(&id) {
                return Err(malformed());
            }
            Some(id)
        }
        // An explicit id needs no stdin at all, and a terminal never carries
        // a hook payload. Otherwise read whatever piped stdin holds, bounded
        // so an open pipe can never hang the hook: `--pending` may still be
        // answered by the mark alone, so it keeps the short bound, while
        // without either flag stdin is the report's only possible input and
        // gets the longer one.
        None if io::stdin().is_terminal() => None,
        None => {
            let bound = if report.pending {
                STDIN_WAIT
            } else {
                STDIN_REPORT_WAIT
            };
            match parse_session_payload(&read_stdin_bounded(bound)) {
                StdinSession::Absent => None,
                StdinSession::Valid(id) => Some(id),
                StdinSession::Invalid => return Err(malformed()),
            }
        }
    };
    if session.is_none() && !report.pending {
        return Err((
            ReportFailure::Usage,
            "nothing to report: pass --session, --pending, or JSON on stdin".to_owned(),
        ));
    }
    let token = env::var("CROWDED_TOKEN").map_err(|_| {
        (
            ReportFailure::NotConfigured,
            "CROWDED_TOKEN is not set".to_owned(),
        )
    })?;
    let room = env::var("CROWDED_ROOM").unwrap_or_else(|_| "external".to_owned());
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| {
            (
                ReportFailure::NotConfigured,
                "the system clock is before the epoch".to_owned(),
            )
        })?
        .as_nanos();
    let response = send_within(
        WireRequest::SessionReport(SessionReportRequest {
            token,
            id: format!("{room}-session-report-{now}"),
            session,
            pending: report.pending,
            launch: env::var("CROWDED_LAUNCH_GENERATION")
                .ok()
                .and_then(|value| value.parse::<u64>().ok()),
        }),
        SESSION_REPORT_DEADLINE,
    )
    .map_err(|error| (ReportFailure::Unreachable, error.to_string()))?;
    report_result(response)
}

pub(crate) fn roster_command() -> Result<(), Box<dyn std::error::Error>> {
    match (env::args().nth(2).as_deref(), env::args().nth(3)) {
        (None, None) | (Some("--json"), None) => {}
        _ => return Err("usage: crowded roster [--json]".into()),
    }
    let token = env::var("CROWDED_TOKEN").map_err(|_| "CROWDED_TOKEN is not set")?;
    let room = env::var("CROWDED_ROOM").unwrap_or_else(|_| "external".to_owned());
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let response = send_within(
        WireRequest::Roster(RosterRequest {
            token,
            id: format!("{room}-roster-{}-{now}", process::id()),
        }),
        CLIENT_DEADLINE,
    )?;
    println!("{}", serde_json::to_string(&response)?);
    response.into_result("Doorbell rejected roster request")
}

const HELD_USAGE: &str = "usage: crowded held [ROOM]";
const HELD_HELP: &str = "\
usage: crowded held [ROOM]

List native mail that is held or uncertain, with its room, id, status, hold
reason, age and hash. The message text is never included. ROOM limits the
list to that room number.

The list is a snapshot as of the router's last outbox reply; normally about
100 ms old, but a slow outbox pass can make it older. There is no hard bound.
";

pub(crate) fn held_command() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = env::args().skip(2).collect();
    let room = match args.as_slice() {
        [flag] if flag == "--help" || flag == "-h" => {
            print!("{HELD_HELP}");
            return Ok(());
        }
        [] => None,
        [room] => {
            let room: usize = room.parse().map_err(|_| HELD_USAGE)?;
            if room == 0 {
                return Err(HELD_USAGE.into());
            }
            Some(room)
        }
        _ => return Err(HELD_USAGE.into()),
    };
    let token = env::var("CROWDED_TOKEN").map_err(|_| "CROWDED_TOKEN is not set")?;
    let own = env::var("CROWDED_ROOM").unwrap_or_else(|_| "external".to_owned());
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let response = send_within(
        WireRequest::Held(HeldRequest {
            token,
            id: format!("{own}-held-{}-{now}", process::id()),
            room,
        }),
        CLIENT_DEADLINE,
    )?;
    println!("{}", serde_json::to_string(&response)?);
    response.into_result("Doorbell rejected held request")
}

const DISCARD_USAGE: &str = "usage: crowded discard ROOM ID --hash HASH --hold-sha256 SHA256";
const DISCARD_HELP: &str = "usage: crowded discard ROOM ID --hash HASH --hold-sha256 SHA256

Discard one held native message without sending it. ID, --hash and
--hold-sha256 are copied from `crowded held` for that row; they are checked
against the row's current state, so a stale list is refused with a reason.

The row becomes failed with 'discarded by the operator; not resent', frees its
capacity slot, and is never sent again.

If the doorbell does not answer within its reply wait, the outcome is unknown:
run `crowded held` again before retrying.
";

pub(crate) fn discard_command() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = env::args().skip(2).collect();
    if matches!(args.as_slice(), [flag] if flag == "--help" || flag == "-h") {
        print!("{DISCARD_HELP}");
        return Ok(());
    }
    let mut positional = Vec::new();
    let mut hash = None;
    let mut hold = None;
    let mut iter = args.iter();
    while let Some(argument) = iter.next() {
        match argument.as_str() {
            "--hash" => hash = iter.next(),
            "--hold-sha256" => hold = iter.next(),
            other if other.starts_with("--") => return Err(DISCARD_USAGE.into()),
            other => positional.push(other),
        }
    }
    if positional.len() != 2 {
        return Err(DISCARD_USAGE.into());
    }
    let room: usize = positional[0].parse().map_err(|_| DISCARD_USAGE)?;
    if room == 0 {
        return Err(DISCARD_USAGE.into());
    }
    let (Some(hash), Some(hold)) = (hash, hold) else {
        return Err(DISCARD_USAGE.into());
    };
    let token = env::var("CROWDED_TOKEN").map_err(|_| "CROWDED_TOKEN is not set")?;
    let own = env::var("CROWDED_ROOM").unwrap_or_else(|_| "external".to_owned());
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let response = send_within(
        WireRequest::Discard(DiscardRequest {
            token,
            id: format!("{own}-discard-{}-{now}", process::id()),
            room,
            message: positional[1].to_owned(),
            hash: hash.to_owned(),
            hold_sha256: hold.to_owned(),
        }),
        CLIENT_DEADLINE,
    )?;
    if let Some(warning) = response.warning.as_deref() {
        eprintln!("crowded: discarded, but {warning}");
    }
    println!("{}", serde_json::to_string(&response)?);
    response.into_result("Doorbell rejected discard request")
}

/// Send and control stay successful on a `pending` answer: a warning on
/// stderr tells the caller not to resend, while `error` still means failure.
fn pending_advice(response: &WireResponse) -> Option<&'static str> {
    (response.ok && response.status == "pending")
        .then_some("crowded: queued, not yet confirmed by Crowded; do not resend")
}

impl WireResponse {
    fn into_result(self, fallback: &'static str) -> Result<(), Box<dyn std::error::Error>> {
        if self.ok {
            Ok(())
        } else {
            Err(self.error.unwrap_or_else(|| fallback.to_owned()).into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hook_payload_model_extracts_the_active_model_when_present() {
        assert_eq!(
            hook_payload_model(
                br#"{"session_id":"s","hook_event_name":"PreToolUse","model":"o4-mini"}"#
                    .as_slice()
            ),
            Some("o4-mini".to_owned())
        );
        assert_eq!(
            hook_payload_model(br#"{"model":"deepseek/deepseek-v4-flash"}"#.as_slice()),
            Some("deepseek/deepseek-v4-flash".to_owned())
        );
    }

    #[test]
    fn hook_payload_model_degrades_when_the_payload_carries_no_usable_model() {
        assert_eq!(hook_payload_model(br#"{}"#.as_slice()), None);
        assert_eq!(
            hook_payload_model(br#"{"session_id":"s"}"#.as_slice()),
            None
        );
        assert_eq!(hook_payload_model(br#"{"model":""}"#.as_slice()), None);
        assert_eq!(hook_payload_model(b"not json".as_slice()), None);
        assert_eq!(hook_payload_model(b"".as_slice()), None);
    }

    #[test]
    fn hook_payload_model_rejects_a_model_that_would_fail_server_validation() {
        assert_eq!(
            hook_payload_model(br#"{"model":"-startswith-dash"}"#.as_slice()),
            None
        );
        assert_eq!(
            hook_payload_model(br#"{"model":"has\ncontrol"}"#.as_slice()),
            None
        );
        let oversized = format!(r#"{{"model":"{}"}}"#, "x".repeat(129));
        assert_eq!(hook_payload_model(oversized.as_bytes()), None);
    }

    #[test]
    fn hook_payload_detail_extracts_sub_agent_events() {
        assert_eq!(
            hook_payload_detail(
                br#"{"hook_event_name":"SubagentStart","agent_id":"a1","agent_type":"Task"}"#
                    .as_slice()
            ),
            vec![DetailEvent::SubAgentStarted {
                id: "a1".to_owned(),
                kind: "Task".to_owned()
            }]
        );
        assert_eq!(
            hook_payload_detail(
                br#"{"hook_event_name":"SubagentStop","agent_id":"a1"}"#.as_slice()
            ),
            vec![DetailEvent::SubAgentStopped {
                id: "a1".to_owned()
            }]
        );
    }

    #[test]
    fn a_real_pre_tool_use_payload_carries_no_detail() {
        // Captured from Claude Code 2.1.328 with a PreToolUse hook. The event
        // name stays "PreToolUse" and the tool name is a separate field, so a
        // matcher on a tool name can never reach the detail arms.
        let payload = br#"{"hook_event_name":"PreToolUse","tool_name":"TaskCreate","tool_input":{"subject":"probe","description":"probe"}}"#;
        assert_eq!(
            hook_payload_detail(payload.as_slice()),
            Vec::<DetailEvent>::new()
        );
    }

    #[test]
    fn hook_payload_detail_ignores_unrelated_and_malformed_payloads() {
        assert_eq!(
            hook_payload_detail(
                br#"{"hook_event_name":"PreToolUse","model":"o4-mini"}"#.as_slice()
            ),
            Vec::<DetailEvent>::new()
        );
        assert_eq!(hook_payload_detail(br#"{}"#.as_slice()), Vec::new());
        assert_eq!(hook_payload_detail(b"not json".as_slice()), Vec::new());
        assert_eq!(hook_payload_detail(b"".as_slice()), Vec::new());
        // A SubagentStart without an id carries no usable event.
        assert_eq!(
            hook_payload_detail(
                br#"{"hook_event_name":"SubagentStart","agent_type":"Task"}"#.as_slice()
            ),
            Vec::<DetailEvent>::new()
        );
    }

    #[test]
    fn hook_payload_model_and_detail_read_the_same_payload() {
        let payload = br#"{"hook_event_name":"SubagentStart","agent_id":"a1","model":"o4-mini"}"#;
        assert_eq!(
            hook_payload_model(payload.as_slice()),
            Some("o4-mini".to_owned())
        );
        assert_eq!(hook_payload_detail(payload.as_slice()).len(), 1);
    }

    #[test]
    fn session_report_args_parse_each_shape_once() {
        let parsed = parse_session_report_args(["--session", "ses-x"].map(str::to_owned)).unwrap();
        assert_eq!(parsed.session.as_deref(), Some("ses-x"));
        assert!(!parsed.pending);
        let parsed = parse_session_report_args(["--pending".to_owned()]).unwrap();
        assert_eq!(parsed.session, None);
        assert!(parsed.pending);
        let parsed =
            parse_session_report_args(["--session", "ses-x", "--pending"].map(str::to_owned))
                .unwrap();
        assert_eq!(parsed.session.as_deref(), Some("ses-x"));
        assert!(parsed.pending);
        assert!(parse_session_report_args(Vec::<String>::new()).is_ok());
        assert!(parse_session_report_args(["--session".to_owned()]).is_err());
        assert!(
            parse_session_report_args(["--session", "a", "--session", "b"].map(str::to_owned))
                .is_err()
        );
        assert!(parse_session_report_args(["--pending", "--pending"].map(str::to_owned)).is_err());
        assert!(parse_session_report_args(["--model", "x"].map(str::to_owned)).is_err());
        assert!(parse_session_report_args(["ses-x".to_owned()]).is_err());
    }

    #[test]
    fn session_stdin_distinguishes_absent_from_invalid() {
        assert!(matches!(parse_session_payload(b""), StdinSession::Absent));
        assert!(matches!(
            parse_session_payload(b"not json"),
            StdinSession::Absent
        ));
        assert!(matches!(
            parse_session_payload(br#"{}"#,),
            StdinSession::Absent
        ));
        assert!(matches!(
            parse_session_payload(br#"{"other":1}"#),
            StdinSession::Absent
        ));
        assert!(matches!(
            parse_session_payload(br#"{"session_id":"ses-x"}"#),
            StdinSession::Valid(_)
        ));
        assert!(matches!(
            parse_session_payload(br#"{"sessionID":"ses-x"}"#),
            StdinSession::Valid(_)
        ));
        // A present but unusable id is Invalid, never silently dropped.
        assert!(matches!(
            parse_session_payload(br#"{"session_id":""}"#),
            StdinSession::Invalid
        ));
        assert!(matches!(
            parse_session_payload(br#"{"session_id":"has space"}"#),
            StdinSession::Invalid
        ));
        assert!(matches!(
            parse_session_payload(br#"{"sessionID":"bad/id"}"#),
            StdinSession::Invalid
        ));
        let oversized = format!(r#"{{"session_id":"{}"}}"#, "s".repeat(129));
        assert!(matches!(
            parse_session_payload(oversized.as_bytes()),
            StdinSession::Invalid
        ));
        // A truncated payload is absent, not a false rejection.
        assert!(matches!(
            parse_session_payload(br#"{"session_id":"se"#,),
            StdinSession::Absent
        ));
    }

    #[test]
    fn session_report_reads_either_session_key_from_stdin() {
        assert_eq!(
            session_id_from_reader(br#"{"session_id":"ses-codex-1"}"#.as_slice()),
            Some("ses-codex-1".to_owned())
        );
        assert_eq!(
            session_id_from_reader(br#"{"sessionID":"ses-open-2"}"#.as_slice()),
            Some("ses-open-2".to_owned())
        );
        assert_eq!(
            session_id_from_reader(br#"{"session_id":"first","sessionID":"second"}"#.as_slice()),
            Some("first".to_owned())
        );
        assert_eq!(session_id_from_reader(br#"{}"#.as_slice()), None);
        assert_eq!(session_id_from_reader(b"not json".as_slice()), None);
        assert_eq!(session_id_from_reader(b"".as_slice()), None);
        assert_eq!(
            session_id_from_reader(br#"{"session_id":""}"#.as_slice()),
            None
        );
        assert_eq!(
            session_id_from_reader(br#"{"session_id":"has space"}"#.as_slice()),
            None
        );
    }

    #[test]
    fn session_report_allows_only_conservative_session_characters() {
        for good in [
            "ses_abc",
            "ses-ABC.1",
            "11111111-2222-3333-4444-555555555555",
            "x",
        ] {
            assert!(valid_session_id(good), "{good} must pass");
        }
        for bad in ["", "has space", "tab\there", "semi;colon", "quote\"q"] {
            assert!(!valid_session_id(bad), "{bad:?} must fail");
        }
        assert!(!valid_session_id(&"s".repeat(129)));
        assert!(valid_session_id(&"s".repeat(128)));
    }

    #[test]
    fn session_report_command_never_prints_to_stdout() {
        // Hook stdout can become model context, so the whole command body is
        // held to silence: no println!, only eprintln! for the single short
        // stderr line. The production CLI returns Ok(()) on every path.
        let source = include_str!("commands.rs");
        let production = &source[..source.find("\n#[cfg(test)]\nmod tests").unwrap()];
        let command = &production[production.find("fn session_report_command(").unwrap()..];
        let command = &command[..command.find("\npub(crate) fn ").unwrap()];
        let without_stderr = command.replace("eprintln!", "");
        assert!(
            !without_stderr.contains("println!"),
            "session-report must stay silent on stdout"
        );
    }

    #[test]
    fn applying_hooked_events_builds_the_room_detail() {
        let mut detail = crate::room_detail::RoomDetail::default();
        for event in hook_payload_detail(
            br#"{"hook_event_name":"SubagentStart","agent_id":"a1","agent_type":"Task"}"#
                .as_slice(),
        ) {
            crate::room_detail::apply_detail_event(&mut detail, event);
        }
        for event in hook_payload_detail(
            br#"{"hook_event_name":"PreToolUse","tool_name":"TodoWrite","tool_input":{"todos":[{"content":"Build","status":"completed"}]}}"#.as_slice(),
        ) {
            crate::room_detail::apply_detail_event(&mut detail, event);
        }
        assert_eq!(detail.sub_agents.len(), 1);
        assert_eq!(detail.sub_agents[0].kind, "Task");
        assert!(detail.todos.is_empty());
    }

    #[test]
    fn a_pending_reply_warns_without_failing_send_or_control() {
        let advice = pending_advice(&WireResponse::accepted("pending", None));
        assert_eq!(
            advice,
            Some("crowded: queued, not yet confirmed by Crowded; do not resend")
        );
        // The warning is advice only: `ok` still means exit 0.
        assert!(
            WireResponse::accepted("pending", None)
                .into_result("fallback")
                .is_ok()
        );
        assert_eq!(
            pending_advice(&WireResponse::accepted("applied", None)),
            None
        );
        assert_eq!(pending_advice(&WireResponse::rejected("no")), None);
    }

    #[test]
    fn a_pending_session_report_has_its_own_ack_exit_code() {
        assert_eq!(ReportFailure::Pending.exit_code(), 7);
        assert!(report_result(WireResponse::accepted("recorded", None)).is_ok());
        let pending = report_result(WireResponse::accepted("pending", None)).unwrap_err();
        assert_eq!(pending.0, ReportFailure::Pending);
        let rejected = report_result(WireResponse::rejected("no")).unwrap_err();
        assert_eq!(rejected.0, ReportFailure::Rejected);
    }

    /// Runs `work` on its own thread and fails the test when it has not
    /// returned in `guard`: a regression that removes the deadline must fail
    /// here instead of hanging the whole suite.
    fn must_finish<T: Send + 'static>(
        guard: Duration,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            let _ = sender.send(work());
        });
        receiver
            .recv_timeout(guard)
            .expect("the doorbell exchange must stay bounded")
    }

    /// The server accepts the request and never answers. The client bound, not
    /// the transport, is what ends the wait.
    #[cfg(unix)]
    #[test]
    fn a_silent_listener_returns_no_answer_instead_of_hanging() {
        use std::{
            io::{BufReader, Write},
            os::unix::net::{UnixListener, UnixStream},
        };

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("silent.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let accepted = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&accepted);
        let server = thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                flag.store(true, Ordering::SeqCst);
                // Accepted and held open, but never answered.
                thread::sleep(Duration::from_secs(5));
                drop(stream);
            }
        });
        let silence = path.clone();
        let started = Instant::now();
        let failure = match must_finish(Duration::from_secs(2), move || {
            send_within_using(Duration::from_millis(300), move || {
                let mut stream = UnixStream::connect(&silence)?;
                serde_json::to_writer(
                    &mut stream,
                    &WireRequest::Roster(RosterRequest {
                        token: "token".to_owned(),
                        id: "silent".to_owned(),
                    }),
                )?;
                stream.write_all(b"\n")?;
                stream.flush()?;
                Ok(serde_json::from_reader(BufReader::new(stream))?)
            })
        }) {
            Ok(_) => panic!("a silent listener must not produce an answer"),
            Err(failure) => failure,
        };
        assert!(matches!(failure, SendFailure::NoAnswer { .. }));
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(accepted.load(Ordering::SeqCst), "the listener must accept");
        drop(server);
    }

    /// A server that answers promptly still completes well inside the bound.
    #[cfg(unix)]
    #[test]
    fn a_prompt_answer_completes_within_the_deadline() {
        use std::{
            io::{BufRead, BufReader, Write},
            os::unix::net::{UnixListener, UnixStream},
        };

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("answering.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            serde_json::to_writer(&mut stream, &WireResponse::accepted("listed", None)).unwrap();
            stream.write_all(b"\n").unwrap();
        });
        let answer_path = path.clone();
        let response = send_within_using(Duration::from_secs(2), move || {
            let mut stream = UnixStream::connect(&answer_path)?;
            serde_json::to_writer(
                &mut stream,
                &WireRequest::Roster(RosterRequest {
                    token: "token".to_owned(),
                    id: "prompt".to_owned(),
                }),
            )?;
            stream.write_all(b"\n")?;
            stream.flush()?;
            Ok(serde_json::from_reader(BufReader::new(stream))?)
        })
        .unwrap();
        assert_eq!(response.status, "listed");
        server.join().unwrap();
    }

    #[test]
    fn only_a_stalled_send_or_control_tells_the_caller_not_to_resend() {
        let stalled = || SendFailure::NoAnswer {
            deadline: CLIENT_DEADLINE,
        };
        let advice = queued_advice(stalled());
        assert_eq!(
            advice.to_string(),
            "Crowded did not answer within 10 seconds; the request may have been queued, do not resend"
        );
        // `main` prints Err with Debug, so Debug must be that same text.
        assert_eq!(format!("{advice:?}"), advice.to_string());
        // Roster and pulse are retry-safe, so they keep the plain text.
        let plain = stalled();
        assert_eq!(
            plain.to_string(),
            "Crowded did not answer within 10 seconds"
        );
        assert_eq!(format!("{plain:?}"), plain.to_string());
        assert!(!plain.to_string().contains("do not resend"));
    }

    #[test]
    fn a_transport_error_keeps_the_base_cli_text() {
        let transport = || {
            SendFailure::Transport(Box::new(io::Error::new(
                io::ErrorKind::NotFound,
                "no socket",
            )))
        };
        assert_eq!(transport().to_string(), "no socket");
        // Debug is what main prints: no `Transport(...)` wrapper, exactly the
        // underlying error's own Debug form.
        let base = r#"Custom { kind: NotFound, error: "no socket" }"#;
        assert_eq!(format!("{:?}", transport()), base);
        assert_eq!(format!("{:?}", queued_advice(transport())), base);
    }
}
