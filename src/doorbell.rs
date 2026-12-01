//! Authenticated local envelopes entering through a Unix socket.

#[cfg(unix)]
mod client_unix;
#[cfg(windows)]
mod client_windows;
mod commands;
mod protocol;
#[cfg(unix)]
#[path = "doorbell/server_unix.rs"]
mod server;
#[cfg(windows)]
#[path = "doorbell/server_windows.rs"]
mod server;
#[cfg(not(any(unix, windows)))]
#[path = "doorbell/server_unsupported.rs"]
mod server;

pub(crate) use commands::{
    control_command, discard_command, held_command, pulse_command, roster_command, send_command,
    session_report_command,
};
#[cfg(test)]
pub(crate) use protocol::TestAnswers;
pub(crate) use protocol::{
    ControlAction, DoorbellEnvelope, DoorbellEvent, DoorbellSessionReport, Effort, HeldReply,
    HeldRow, HeldStatus, ModelCatalogue, PulseSource, PulseState, RoomCapabilities, RosterRoom,
    SupportedControl,
};
#[cfg(test)]
pub(crate) use protocol::{DoorbellControl, DoorbellRoster};
pub(crate) use server::Doorbell;

/// Test-only: one real `held` request through the real Unix client transport,
/// for an in-process end-to-end test that owns the socket path.
#[cfg(all(test, unix))]
pub(crate) fn test_held(
    path: &std::path::Path,
    token: &str,
    room: usize,
) -> Result<HeldReply, String> {
    let response = client_unix::send_to(
        path,
        &protocol::WireRequest::Held(protocol::HeldRequest {
            token: token.to_owned(),
            id: "held-end-to-end".to_owned(),
            room: Some(room),
        }),
    )
    .map_err(|error| error.to_string())?;
    if response.ok {
        response
            .held
            .ok_or_else(|| "listed without a held reply".to_owned())
    } else {
        Err(response
            .error
            .unwrap_or_else(|| "held request rejected".to_owned()))
    }
}

/// Test-only: one real `discard` request through the real Unix client.
#[cfg(all(test, unix))]
pub(crate) fn test_discard(
    path: &std::path::Path,
    token: &str,
    room: usize,
    message: &str,
    hash: &str,
    hold_sha256: &str,
) -> Result<(String, Option<String>), String> {
    let response = client_unix::send_to(
        path,
        &protocol::WireRequest::Discard(protocol::DiscardRequest {
            token: token.to_owned(),
            id: "discard-end-to-end".to_owned(),
            room,
            message: message.to_owned(),
            hash: hash.to_owned(),
            hold_sha256: hold_sha256.to_owned(),
        }),
    )
    .map_err(|error| error.to_string())?;
    if response.ok {
        Ok((response.status, response.warning))
    } else {
        Err(response
            .error
            .unwrap_or_else(|| "discard request rejected".to_owned()))
    }
}
