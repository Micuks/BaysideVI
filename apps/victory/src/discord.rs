//! Optional Discord Rich Presence for a run: a background helper that tells
//! the Discord app on this PC, over its local pipe, that the game is being
//! played. Nothing leaves the PC, and no account or token is involved.
//!
//! Off unless `VICTORY_DISCORD_APP_ID` names a Discord application (its
//! Application ID: Discord then knows which name and artwork to show).
//! `VICTORY_DISCORD_PRESENCE=0` turns it off; `VICTORY_DISCORD_DETAILS` and
//! `VICTORY_DISCORD_STATE` replace the two lines of text.
//!
//! The protocol is Discord's IPC: frame = opcode (u32 LE), length (u32 LE),
//! then a UTF-8 JSON payload. Opcode 0 is the handshake, 1 a command (we send
//! `SET_ACTIVITY`), 3 a ping the app answers with 4. The presence goes away
//! when the pipe closes with the process.
//!
//! Ported from victory-bogdy's `apps/victory/src/discord_presence.rs` and its
//! PowerShell helper, rewritten in Rust so no external helper is needed.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use windows_sys::Win32::Foundation::{
    CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, ReadFile,
    SECURITY_ANONYMOUS, SECURITY_SQOS_PRESENT, WriteFile,
};

/// The most a Discord IPC frame may carry.
const MOST: usize = 64 << 10;

/// A Discord application ID: a snowflake, 17 to 20 digits, not starting with 0.
fn app_id(value: Option<&str>) -> Option<String> {
    let id = value?.trim();
    (id.len() >= 17
        && id.len() <= 20
        && !id.starts_with('0')
        && id.bytes().all(|b| b.is_ascii_digit()))
    .then(|| id.to_owned())
}

/// Whether `VICTORY_DISCORD_PRESENCE` turns the presence off (`0`; anything
/// else, or unset, leaves it on).
fn disabled(value: Option<&str>) -> bool {
    value.is_some_and(|v| v.trim() == "0")
}

/// The JSON string for `s`: quotes, backslashes and control characters escaped.
fn json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The text the presence shows, from the environment where it is set.
fn lines() -> (String, String) {
    let details = std::env::var("VICTORY_DISCORD_DETAILS")
        .ok()
        .filter(|v| !v.trim().is_empty());
    let state = std::env::var("VICTORY_DISCORD_STATE")
        .ok()
        .filter(|v| !v.trim().is_empty());
    (
        details.unwrap_or_else(|| "Running on PC".to_owned()),
        state.unwrap_or_else(|| format!("ReVIctory v{}", env!("CARGO_PKG_VERSION"))),
    )
}

/// One IPC frame.
fn encode(op: u32, payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(8 + payload.len());
    frame.extend_from_slice(&op.to_le_bytes());
    frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    frame.extend_from_slice(payload);
    frame
}

/// The opcode and payload length of a frame header, if it may be one.
fn header(bytes: &[u8; 8]) -> Option<(u32, usize)> {
    let op = u32::from_le_bytes(bytes[0..4].try_into().ok()?);
    let len = u32::from_le_bytes(bytes[4..8].try_into().ok()?) as usize;
    (op <= 4 && len <= MOST).then_some((op, len))
}

/// The activity `SET_ACTIVITY` carries: what is being played and since when.
fn activity(pid: u32, started: u64) -> String {
    let (details, state) = lines();
    activity_for(pid, started, &details, &state)
}

/// [`activity`] with the two lines given, for a test.
fn activity_for(pid: u32, started: u64, details: &str, state: &str) -> String {
    format!(
        "{{\"cmd\":\"SET_ACTIVITY\",\"args\":{{\"pid\":{pid},\"activity\":{{\"details\":{},\"state\":{},\"timestamps\":{{\"start\":{started}}}}}}},\"nonce\":\"revictory-{pid}-{started}\"}}",
        json_string(details),
        json_string(state)
    )
}

/// A Win32 wide, NUL-terminated string.
fn wide(s: &str) -> Vec<u16> {
    OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// The handle of Discord's pipe `index`, if it is there.
///
/// `SECURITY_SQOS_PRESENT | SECURITY_ANONYMOUS` asks the server not to
/// impersonate us while reading: a local pipe squatter must not get this
/// process's token.
fn connect(index: u32) -> Option<HANDLE> {
    let path = wide(&format!(r"\\.\pipe\discord-ipc-{index}"));
    // SAFETY: a plain open of a named pipe by its path; no memory is kept.
    let handle = unsafe {
        CreateFileW(
            path.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL | SECURITY_SQOS_PRESENT | SECURITY_ANONYMOUS,
            std::ptr::null_mut(),
        )
    };
    (handle != INVALID_HANDLE_VALUE && !handle.is_null()).then_some(handle)
}

/// Writes all of `bytes` to `pipe`.
fn write_all(pipe: HANDLE, bytes: &[u8]) -> Option<()> {
    let mut left = bytes;
    while !left.is_empty() {
        let mut written = 0u32;
        // SAFETY: a plain write of the slice's bytes to the pipe.
        let ok = unsafe {
            WriteFile(
                pipe,
                left.as_ptr(),
                left.len() as u32,
                &mut written,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 || written == 0 {
            return None;
        }
        left = &left[written as usize..];
    }
    Some(())
}

/// Reads exactly `len` bytes from `pipe`.
fn read_exact(pipe: HANDLE, len: usize) -> Option<Vec<u8>> {
    let mut bytes = vec![0u8; len];
    let mut got = 0usize;
    while got < len {
        let mut read = 0u32;
        // SAFETY: a plain read into the vector's spare bytes.
        let ok = unsafe {
            ReadFile(
                pipe,
                bytes[got..].as_mut_ptr(),
                (len - got) as u32,
                &mut read,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 || read == 0 {
            return None;
        }
        got += read as usize;
    }
    Some(bytes)
}

/// The next frame's opcode and payload, whatever it says.
fn frame(pipe: HANDLE) -> Option<(u32, Vec<u8>)> {
    let head = read_exact(pipe, 8)?;
    let head: [u8; 8] = head.try_into().ok()?;
    let (op, len) = header(&head)?;
    Some((op, read_exact(pipe, len)?))
}

/// Whether a handshake answer is Discord's `READY`: its `evt` field says so
/// (a refused application gets an error instead).
fn is_ready(payload: &[u8]) -> bool {
    const READY: &[u8] = b"\"evt\":\"READY\"";
    payload.windows(READY.len()).any(|window| window == READY)
}

/// What became of a presence attempt.
enum Ended {
    /// No Discord pipe could be opened (`discord-ipc-0` to `-9`).
    NoPipe,
    /// A pipe answered, but with an error (the application ID was refused).
    Refused,
    /// The activity was set; then Discord closed it or the pipe went away.
    Closed,
}

/// Tries Discord's pipes `0` to `9` in turn: the first that takes the
/// handshake gets the activity, and its pings are answered until it closes
/// the activity (opcode 2) or the pipe goes away (the game ends, or Discord
/// does).
fn run(app: &str) -> Ended {
    for index in 0..10 {
        let Some(pipe) = connect(index) else {
            continue;
        };
        let handshake = format!("{{\"v\":1,\"client_id\":{}}}", json_string(app));
        let ready = write_all(pipe, &encode(0, handshake.as_bytes())).is_some()
            && frame(pipe).is_some_and(|(op, payload)| op == 1 && is_ready(&payload));
        if !ready {
            // SAFETY: the handle came from `connect` and is ours.
            unsafe { CloseHandle(pipe) };
            continue;
        }
        let started = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let shown = write_all(
            pipe,
            &encode(1, activity(std::process::id(), started).as_bytes()),
        )
        .is_some();
        if !shown {
            // SAFETY: as above.
            unsafe { CloseHandle(pipe) };
            return Ended::Refused;
        }
        tracing::info!(pipe = index, "Discord Rich Presence: showing the run");
        let ended = loop {
            let Some((op, payload)) = frame(pipe) else {
                break Ended::Closed;
            };
            // Opcode 2: Discord asks for the activity to be closed.
            if op == 2 {
                break Ended::Closed;
            }
            // A ping: answer it with the same payload, as the app expects. The
            // app's replies (the command's acknowledgement) are not needed.
            if op == 3 && write_all(pipe, &encode(4, &payload)).is_none() {
                break Ended::Closed;
            }
        };
        // SAFETY: the handle is ours and closed exactly once here.
        unsafe { CloseHandle(pipe) };
        return ended;
    }
    Ended::NoPipe
}

/// Starts the presence helper when it is asked for. Never blocks the caller and
/// never fails the run: a missing Discord app or a refused ID is just nothing.
pub(crate) fn start() {
    if disabled(std::env::var("VICTORY_DISCORD_PRESENCE").ok().as_deref()) {
        return;
    }
    let Some(app) = app_id(std::env::var("VICTORY_DISCORD_APP_ID").ok().as_deref()) else {
        return;
    };
    let spawned = std::thread::Builder::new()
        .name("discord-presence".to_owned())
        .spawn(move || {
            if let Ended::NoPipe | Ended::Refused = run(&app) {
                tracing::debug!("Discord Rich Presence: no Discord app took it, or the application ID was refused");
            }
        });
    if let Err(error) = spawned {
        tracing::warn!(%error, "Discord Rich Presence: could not start its thread");
    }
}

#[cfg(test)]
mod tests {
    use super::{activity_for, app_id, disabled, encode, header, is_ready, json_string};

    #[test]
    fn only_a_discord_application_id_is_taken() {
        assert_eq!(app_id(None), None);
        assert_eq!(app_id(Some("")), None);
        assert_eq!(app_id(Some("123")), None);
        assert_eq!(app_id(Some("012345678901234567")), None);
        assert_eq!(app_id(Some("1234567890123456x")), None);
        assert_eq!(
            app_id(Some(" 123456789012345678 ")),
            Some("123456789012345678".to_owned())
        );
        assert_eq!(
            app_id(Some("1234567890123456789")),
            Some("1234567890123456789".to_owned())
        );
    }

    #[test]
    fn presence_is_off_only_when_said_so() {
        assert!(!disabled(None));
        assert!(!disabled(Some("1")));
        assert!(disabled(Some("0")));
        assert!(disabled(Some(" 0 ")));
    }

    #[test]
    fn a_frame_is_an_opcode_and_a_length_before_its_payload() {
        let frame = encode(1, b"{\"cmd\":\"SET_ACTIVITY\"}");
        assert_eq!(&frame[0..4], &1u32.to_le_bytes());
        assert_eq!(&frame[4..8], &(frame.len() as u32 - 8).to_le_bytes());
        assert_eq!(&frame[8..], b"{\"cmd\":\"SET_ACTIVITY\"}");
        let head: [u8; 8] = frame[..8].try_into().unwrap();
        assert_eq!(header(&head), Some((1, frame.len() - 8)));
        // Not a frame: an opcode past the protocol's, or too long a payload.
        let bad = [9u8, 0, 0, 0, 1, 0, 0, 0];
        assert_eq!(header(&bad), None);
        let long = [1u8, 0, 0, 0, 1, 0, 1, 0];
        assert_eq!(header(&long), None);
    }

    #[test]
    fn a_ready_answer_says_so_in_its_evt_field() {
        assert!(is_ready(br#"{"cmd":"DISPATCH","evt":"READY","data":{}}"#));
        assert!(!is_ready(br#"{"cmd":"DISPATCH","evt":"ERROR","data":{}}"#));
        assert!(!is_ready(b"READY"));
        assert!(!is_ready(br#"{"evt": "READY"}"#));
    }

    #[test]
    fn text_is_escaped_into_json() {
        assert_eq!(json_string("plain"), "\"plain\"");
        assert_eq!(json_string("a\"b\\c"), "\"a\\\"b\\\\c\"");
        assert_eq!(json_string("line\nbreak\ttab"), "\"line\\nbreak\\ttab\"");
        assert_eq!(json_string("\u{1}"), "\"\\u0001\"");
    }

    #[test]
    fn the_activity_names_the_process_and_the_start() {
        let a = activity_for(7, 1_700_000_000, "Running on PC", "ReVIctory");
        assert!(a.starts_with("{\"cmd\":\"SET_ACTIVITY\",\"args\":{\"pid\":7,\"activity\":{\"details\":\"Running on PC\",\"state\":\"ReVIctory\""));
        assert!(a.contains("\"timestamps\":{\"start\":1700000000}"));
        assert!(a.ends_with("\"nonce\":\"revictory-7-1700000000\"}"));
    }
}
