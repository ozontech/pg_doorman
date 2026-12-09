use std::collections::HashMap;

use crate::messages::constants::SCRAM_SHA_256;
use bytes::{BufMut, BytesMut};
use md5::{Digest, Md5};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::config::startup_parameters::full_packet_bytes;
use crate::errors::Error;
use crate::messages::socket::{write_all, write_all_flush};
use crate::messages::types::DataType;

const PARSE_COMPLETE_SIZE: usize = 5; // '1' (1) + length (4)
const PARSE_COMPLETE_MSG: [u8; 5] = [b'1', 0, 0, 0, 4];
const CLOSE_COMPLETE_SIZE: usize = 5; // '3' (1) + length (4)
const CLOSE_COMPLETE_MSG: [u8; 5] = [b'3', 0, 0, 0, 4];
const READY_FOR_QUERY_SIZE: usize = 6; // 'Z' (1) + length (4) + status (1)

/// Generate md5 password challenge.
pub async fn md5_challenge<S>(stream: &mut S) -> Result<[u8; 4], Error>
where
    S: tokio::io::AsyncWrite + std::marker::Unpin,
{
    // let mut rng = rand::thread_rng();
    let salt: [u8; 4] = [
        rand::random(),
        rand::random(),
        rand::random(),
        rand::random(),
    ];

    let mut res = BytesMut::new();
    res.put_u8(b'R');
    res.put_i32(12);
    res.put_i32(5); // MD5
    res.put_slice(&salt[..]);

    match stream.write_all(&res).await {
        Ok(_) => Ok(salt),
        Err(err) => Err(Error::SocketError(format!(
            "Failed to write MD5 challenge to socket: {err}"
        ))),
    }
}

/// Generate plain password challenge.
pub async fn plain_password_challenge<S>(stream: &mut S) -> Result<(), Error>
where
    S: tokio::io::AsyncWrite + std::marker::Unpin,
{
    let mut res = BytesMut::new();
    res.put_u8(b'R');
    res.put_i32(8);
    res.put_i32(3); // Plain password

    match stream.write_all(&res).await {
        Ok(_) => Ok(()),
        Err(err) => Err(Error::SocketError(format!(
            "Failed to write plain password challenge to socket: {err}"
        ))),
    }
}

/// Generate SCRAM-SHA-256 challenge.
pub async fn scram_start_challenge<S>(stream: &mut S) -> Result<(), Error>
where
    S: tokio::io::AsyncWrite + std::marker::Unpin,
{
    let mut res = BytesMut::new();
    res.put_u8(b'R');
    res.put_i32(23);
    res.put_i32(10); // SCRAM-SHA-256
    res.put_slice(SCRAM_SHA_256.as_bytes());
    res.put_u8(0);
    res.put_u8(0);

    match stream.write_all(&res).await {
        Ok(_) => Ok(()),
        Err(err) => Err(Error::SocketError(format!(
            "Failed to write SCRAM-SHA-256 challenge to socket: {err}"
        ))),
    }
}

/// Send SCRAM-SHA-256 server response.
pub async fn scram_server_response<S>(stream: &mut S, code: i32, data: &str) -> Result<(), Error>
where
    S: tokio::io::AsyncWrite + std::marker::Unpin,
{
    let mut res = BytesMut::new();
    res.put_u8(b'R');
    res.put_i32(4 + 4 + data.len() as i32);
    res.put_i32(code);
    res.put_slice(data.as_bytes());

    match stream.write_all(&res).await {
        Ok(_) => Ok(()),
        Err(err) => Err(Error::SocketError(format!(
            "Failed to write SCRAM-SHA-256 server response to socket: {err}"
        ))),
    }
}

/// Read password from client.
pub async fn read_password<S>(stream: &mut S) -> Result<Vec<u8>, Error>
where
    S: tokio::io::AsyncRead + std::marker::Unpin,
{
    let mut code = [0u8; 1];
    match stream.read_exact(&mut code).await {
        Ok(_) => {}
        Err(err) => {
            return Err(Error::SocketError(format!(
                "Failed to read password message type identifier: {err}"
            )))
        }
    }

    if code[0] != b'p' {
        return Err(Error::ProtocolSyncError(format!(
            "Protocol synchronization error: Expected password message (p), received '{}' instead",
            code[0] as char
        )));
    }

    let mut len_buf = [0u8; 4];
    match stream.read_exact(&mut len_buf).await {
        Ok(_) => {}
        Err(err) => {
            return Err(Error::SocketError(format!(
                "Failed to read password message length: {err}"
            )))
        }
    }

    let len = i32::from_be_bytes(len_buf);
    let mut password = vec![0u8; (len - 4) as usize];
    match stream.read_exact(&mut password).await {
        Ok(_) => {}
        Err(err) => {
            return Err(Error::SocketError(format!(
                "Failed to read password message content: {err}"
            )))
        }
    }

    Ok(password)
}

/// Create a simple query message.
#[inline]
pub fn simple_query(query: &str) -> BytesMut {
    let mut bytes = BytesMut::with_capacity(1 + 4 + query.len() + 1);
    bytes.put_u8(b'Q');
    bytes.put_i32(4 + query.len() as i32 + 1);
    bytes.put_slice(query.as_bytes());
    bytes.put_u8(0);
    bytes
}

/// Send startup message to the server.
///
/// Required parameters (`user`, `application_name`, `database`) keep their
/// historical wire order when `extra_params` is empty. Additional parameters
/// are appended in BTreeMap order. `extra_params["application_name"]`
/// overrides the default application name.
pub async fn startup<S>(
    stream: &mut S,
    user: &str,
    database: &str,
    application_name: &str,
    extra_params: &std::collections::BTreeMap<String, String>,
) -> Result<(), Error>
where
    S: tokio::io::AsyncWrite + std::marker::Unpin,
{
    // Pre-compute the wire size so the StartupMessage fits in one allocation
    // and the length prefix can be written in place.
    let total_size = full_packet_bytes(user, database, application_name, extra_params);
    let mut startup = BytesMut::with_capacity(total_size);

    // Length prefix (includes itself).
    startup.put_i32(total_size as i32);
    // Protocol version 3.0.
    startup.put_i32(196608);

    // User.
    startup.put(&b"user\0"[..]);
    startup.put_slice(user.as_bytes());
    startup.put_u8(0);

    // Application name. Operator-supplied value in `extra_params` wins over
    // the pg_doorman-managed default.
    let effective_app_name = extra_params
        .get("application_name")
        .map(String::as_str)
        .unwrap_or(application_name);
    startup.put(&b"application_name\0"[..]);
    startup.put_slice(effective_app_name.as_bytes());
    startup.put_u8(0);

    // Database.
    startup.put(&b"database\0"[..]);
    startup.put_slice(database.as_bytes());
    startup.put_u8(0);

    // Operator-supplied extras (already-handled application_name is skipped).
    for (key, value) in extra_params {
        if key == "application_name" {
            continue;
        }
        startup.put_slice(key.as_bytes());
        startup.put_u8(0);
        startup.put_slice(value.as_bytes());
        startup.put_u8(0);
    }

    // Parameter-list terminator.
    startup.put_u8(0);

    debug_assert_eq!(
        startup.len(),
        total_size,
        "full_packet_bytes drifted from the actual startup serializer"
    );

    match stream.write_all(&startup).await {
        Ok(_) => Ok(()),
        Err(err) => Err(Error::SocketError(format!(
            "Failed to write startup message to server socket: {err}"
        ))),
    }
}

/// Send SSL request to the server.
pub async fn ssl_request(stream: &mut tokio::net::TcpStream) -> Result<(), Error> {
    let mut bytes = BytesMut::with_capacity(12);

    bytes.put_i32(8);
    bytes.put_i32(80877103);

    match stream.write_all(&bytes).await {
        Ok(_) => Ok(()),
        Err(err) => Err(Error::SocketError(format!(
            "Failed to write SSL request to server socket: {err}"
        ))),
    }
}

/// Parse startup parameters formatted as PostgreSQL NUL-terminated key/value pairs.
///
/// Protocol rules (`postgres/src/backend/tcop/backend_startup.c:ProcessStartupPacket`):
/// - Each entry consists of a non-empty NUL-terminated parameter name followed by a
///   NUL-terminated parameter value (which may be empty, e.g. `options\0\0`).
/// - An empty parameter name (`\0`) marks the end of the parameter list; no trailing
///   bytes may follow the terminator.
/// - Missing NUL terminators, odd key-without-value entries, empty lists, or invalid
///   UTF-8 are rejected fail-closed with `Error::ProtocolSyncError` (never panicking).
pub fn parse_params(bytes: BytesMut) -> Result<HashMap<String, String>, Error> {
    let slice = bytes.as_ref();
    let mut result = HashMap::new();
    let mut pos = 0usize;
    let mut saw_terminator = false;

    while pos < slice.len() {
        // An empty parameter name ('\0') terminates the startup parameter list.
        if slice[pos] == 0 {
            if pos + 1 != slice.len() {
                return Err(Error::ProtocolSyncError(
                    "Invalid client startup message: trailing bytes after parameter list terminator"
                        .to_string(),
                ));
            }
            saw_terminator = true;
            break;
        }

        let Some(key_rel_end) = slice[pos..].iter().position(|&b| b == 0) else {
            return Err(Error::ProtocolSyncError(
                "Invalid client startup message: unterminated parameter name".to_string(),
            ));
        };
        let key_bytes = &slice[pos..pos + key_rel_end];
        let key = std::str::from_utf8(key_bytes).map_err(|_| {
            Error::ProtocolSyncError(
                "Invalid client startup message: parameter name is not valid UTF-8".to_string(),
            )
        })?;
        pos += key_rel_end + 1;

        if pos >= slice.len() {
            return Err(Error::ProtocolSyncError(format!(
                "Invalid client startup message: parameter '{key}' is missing its value"
            )));
        }

        let Some(val_rel_end) = slice[pos..].iter().position(|&b| b == 0) else {
            return Err(Error::ProtocolSyncError(format!(
                "Invalid client startup message: unterminated value for parameter '{key}'"
            )));
        };
        let val_bytes = &slice[pos..pos + val_rel_end];
        let value = std::str::from_utf8(val_bytes).map_err(|_| {
            Error::ProtocolSyncError(format!(
                "Invalid client startup message: value for parameter '{key}' is not valid UTF-8"
            ))
        })?;
        pos += val_rel_end + 1;

        let _ = result.insert(key.to_string(), value.to_string());
    }

    if !saw_terminator {
        return Err(Error::ProtocolSyncError(
            "Invalid client startup message: missing final NUL parameter list terminator"
                .to_string(),
        ));
    }

    if result.is_empty() {
        return Err(Error::ProtocolSyncError(
            "Invalid client startup message: expected at least one key-value pair".to_string(),
        ));
    }

    Ok(result)
}

/// Parse StartupMessage parameters.
/// e.g. user, database, application_name, etc.
pub fn parse_startup(bytes: BytesMut) -> Result<HashMap<String, String>, Error> {
    let mut result = parse_params(bytes)?;

    // Minimum required parameters: PostgreSQL `ProcessStartupPacket` rejects an
    // omitted or empty `user`, and defaults an explicitly empty `database` to `user`.
    let Some(user) = result.get("user").filter(|u| !u.is_empty()).cloned() else {
        return Err(Error::ClientBadStartup);
    };
    if matches!(result.get("database"), Some(db) if db.is_empty()) {
        let _ = result.insert("database".to_string(), user);
    }

    Ok(result)
}

/// Create md5 password hash given a salt.
pub fn md5_hash_password(user: &str, password: &str, salt: &[u8]) -> Vec<u8> {
    let mut md5 = Md5::new();

    // First pass
    md5.update(password.as_bytes());
    md5.update(user.as_bytes());

    let output = md5.finalize_reset();

    // Second pass
    md5_hash_second_pass(&(format!("{output:x}")), salt)
}

pub fn md5_hash_second_pass(hash: &str, salt: &[u8]) -> Vec<u8> {
    let mut md5 = Md5::new();
    // Second pass
    md5.update(hash);
    md5.update(salt);

    let mut password = format!("md5{:x}", md5.finalize())
        .chars()
        .map(|x| x as u8)
        .collect::<Vec<u8>>();
    password.push(0);

    password
}

/// Send password challenge response to the server.
/// Handles the MD5 challenge.
pub async fn md5_password<S>(
    stream: &mut S,
    user: &str,
    password: &str,
    salt: &[u8],
) -> Result<(), Error>
where
    S: tokio::io::AsyncWrite + std::marker::Unpin,
{
    let password = md5_hash_password(user, password, salt);

    let mut message = BytesMut::with_capacity(password.len() as usize + 5);

    message.put_u8(b'p');
    message.put_i32(password.len() as i32 + 4);
    message.put_slice(&password[..]);

    write_all(stream, message).await
}

pub async fn md5_password_with_hash<S>(stream: &mut S, hash: &str, salt: &[u8]) -> Result<(), Error>
where
    S: tokio::io::AsyncWrite + std::marker::Unpin,
{
    let password = md5_hash_second_pass(hash, salt);
    let mut message = BytesMut::with_capacity(password.len() as usize + 5);

    message.put_u8(b'p');
    message.put_i32(password.len() as i32 + 4);
    message.put_slice(&password[..]);

    write_all(stream, message).await
}

pub async fn error_response<S>(stream: &mut S, message: &str, code: &str) -> Result<(), Error>
where
    S: tokio::io::AsyncWrite + std::marker::Unpin,
{
    let mut buf = error_message(message, code);
    buf.put(ready_for_query(false));
    write_all_flush(stream, &buf).await
}

pub fn error_message(message: &str, code: &str) -> BytesMut {
    let mut error = BytesMut::new();
    // Error level
    error.put_u8(b'S');
    error.put_slice(&b"FATAL\0"[..]);
    // Error level (non-translatable)
    error.put_u8(b'V');
    error.put_slice(&b"FATAL\0"[..]);

    // Error code: not sure how much this matters.
    error.put_u8(b'C');
    error.put_slice(format!("{code}\0").as_bytes());

    // The short error message.
    error.put_u8(b'M');
    error.put_slice(format!("{message}\0").as_bytes());

    // No more fields follow.
    error.put_u8(0);

    // Compose the two message reply.
    let mut res = BytesMut::with_capacity(error.len() + 5);

    res.put_u8(b'E');
    res.put_i32(error.len() as i32 + 4);
    res.put(error);
    res
}

pub async fn error_response_terminal<S>(
    stream: &mut S,
    message: &str,
    code: &str,
) -> Result<(), Error>
where
    S: tokio::io::AsyncWrite + std::marker::Unpin,
{
    let res = error_message(message, code);
    write_all_flush(stream, &res).await
}

pub async fn wrong_password<S>(stream: &mut S, user: &str) -> Result<(), Error>
where
    S: tokio::io::AsyncWrite + std::marker::Unpin,
{
    let mut error = BytesMut::new();

    // Error level
    error.put_u8(b'S');
    error.put_slice(&b"FATAL\0"[..]);

    // Error level (non-translatable)
    error.put_u8(b'V');
    error.put_slice(&b"FATAL\0"[..]);

    // Error code: not sure how much this matters.
    error.put_u8(b'C');
    error.put_slice(&b"28P01\0"[..]); // system_error, see Appendix A.

    // The short error message.
    error.put_u8(b'M');
    error.put_slice(format!("password authentication failed for user \"{user}\"\0").as_bytes());

    // No more fields follow.
    error.put_u8(0);

    // Compose the two message reply.
    let mut res = BytesMut::new();

    res.put_u8(b'E');
    res.put_i32(error.len() as i32 + 4);

    res.put(error);

    write_all(stream, res).await
}

/// Create a row description message.
pub fn row_description(columns: &Vec<(&str, DataType)>) -> BytesMut {
    let mut res = BytesMut::new();
    let mut row_desc = BytesMut::new();

    // how many columns we are storing
    row_desc.put_i16(columns.len() as i16);

    for (name, data_type) in columns {
        // Column name
        row_desc.put_slice(format!("{name}\0").as_bytes());

        // Doesn't belong to any table
        row_desc.put_i32(0);

        // Doesn't belong to any table
        row_desc.put_i16(0);

        // Text
        row_desc.put_i32(data_type.into());

        // Text size = variable (-1)
        let type_size = match data_type {
            DataType::Text => -1,
            DataType::Int4 => 4,
            DataType::Numeric => -1,
            DataType::Bool => 1,
            DataType::Oid => 4,
            DataType::AnyArray => -1,
            DataType::Any => -1,
        };

        row_desc.put_i16(type_size);

        // Type modifier
        row_desc.put_i32(-1);

        // Text format code = 0
        row_desc.put_i16(0);
    }

    res.put_u8(b'T');
    res.put_i32(row_desc.len() as i32 + 4);
    res.put(row_desc);

    res
}

/// Create a data row message.
pub fn data_row<S: AsRef<str>>(row: &[S]) -> BytesMut {
    let mut res = BytesMut::new();
    let mut data_row = BytesMut::new();

    // how many columns we are storing
    data_row.put_i16(row.len() as i16);

    for value in row {
        // Column value
        let s = value.as_ref();
        data_row.put_i32(s.len() as i32);
        data_row.put_slice(s.as_bytes());
    }

    res.put_u8(b'D');
    res.put_i32(data_row.len() as i32 + 4);
    res.put(data_row);

    res
}

/// Create a data row message with nullable values.
pub fn data_row_nullable(row: &Vec<Option<String>>) -> BytesMut {
    let mut res = BytesMut::new();
    let mut data_row = BytesMut::new();

    // how many columns we are storing
    data_row.put_i16(row.len() as i16);

    for value in row {
        // Column value
        match value {
            Some(value) => {
                data_row.put_i32(value.len() as i32);
                data_row.put_slice(value.as_bytes());
            }
            None => {
                data_row.put_i32(-1);
            }
        }
    }

    res.put_u8(b'D');
    res.put_i32(data_row.len() as i32 + 4);
    res.put(data_row);

    res
}

/// Create a command complete message.
#[inline]
pub fn command_complete(command: &str) -> BytesMut {
    let mut res = BytesMut::with_capacity(1 + 4 + command.len() + 1);
    res.put_u8(b'C');
    res.put_i32(command.len() as i32 + 4 + 1);
    res.put_slice(command.as_bytes());
    res.put_u8(0);
    res
}

/// Create a notification message.
/// NotificationResponse format (PostgreSQL protocol):
///   'A' (1 byte) + length (4 bytes) + process_id (4 bytes) + channel (null-terminated) + payload (null-terminated)
pub fn notify(channel: &str, payload: String) -> BytesMut {
    let mut res = BytesMut::new();
    let mut notify = BytesMut::new();

    // Process ID (4 bytes) - must be first
    notify.put_i32(0);

    // Channel name (null-terminated string)
    notify.put_slice(channel.as_bytes());
    notify.put_u8(0);

    // Payload (null-terminated string)
    notify.put_slice(payload.as_bytes());
    notify.put_u8(0);

    res.put_u8(b'A');
    res.put_i32(notify.len() as i32 + 4);
    res.put(notify);

    res
}

/// Create a flush message.
#[inline]
pub fn flush() -> BytesMut {
    let mut bytes = BytesMut::with_capacity(5);
    bytes.put_u8(b'H');
    bytes.put_i32(4);
    bytes
}

/// Create a sync message.
#[inline]
pub fn sync() -> BytesMut {
    let mut bytes = BytesMut::with_capacity(5);
    bytes.put_u8(b'S');
    bytes.put_i32(4);
    bytes
}

/// Create a parse complete message.
#[inline]
pub fn parse_complete() -> BytesMut {
    let mut bytes = BytesMut::with_capacity(5);
    bytes.put_u8(b'1');
    bytes.put_i32(4);
    bytes
}

/// Returns `true` iff `bytes` ends with a complete `ReadyForQuery('I')dle`
/// frame: `Z 00 00 00 05 I`. The check confirms that the backend left the
/// SimpleQuery cycle cleanly and is not in a transaction or error block —
/// the only state in which the response is safe to cache and replay.
pub fn ends_with_idle_ready_for_query(bytes: &[u8]) -> bool {
    const RFQ_IDLE: &[u8] = &[b'Z', 0, 0, 0, 5, b'I'];
    bytes.ends_with(RFQ_IDLE)
}

/// Scan a buffered response stream for an `ErrorResponse` (tag `b'E'`) frame.
/// Returns `true` if any frame in `bytes` has the error tag.
///
/// The buffer is expected to contain zero or more PostgreSQL backend messages
/// in wire format (`tag:1 + len:4 + body`). A truncated trailing frame is
/// treated as "no error here" and stops the scan without panicking.
pub fn has_error_response(bytes: &[u8]) -> bool {
    let mut offset = 0;
    while offset + 5 <= bytes.len() {
        let tag = bytes[offset];
        if tag == b'E' {
            return true;
        }
        let len = i32::from_be_bytes([
            bytes[offset + 1],
            bytes[offset + 2],
            bytes[offset + 3],
            bytes[offset + 4],
        ]);
        if len < 4 {
            return false;
        }
        let frame_end = match offset.checked_add(1 + len as usize) {
            Some(end) => end,
            None => return false,
        };
        if frame_end > bytes.len() {
            return false;
        }
        offset = frame_end;
    }
    false
}

/// Create a deallocate response message.
#[inline]
pub fn deallocate_response() -> BytesMut {
    // ParseComplete(5) + CommandComplete("DEALLOCATE" = 10 + 1 + 4 + 1 = 16) + ReadyForQuery(6) = 27
    let mut bytes = BytesMut::with_capacity(27);
    bytes.put(parse_complete());
    bytes.put(command_complete("DEALLOCATE"));
    bytes.put(ready_for_query(false));
    bytes
}

/// Create a ready for query message.
#[inline]
pub fn ready_for_query(in_transaction: bool) -> BytesMut {
    let mut bytes = BytesMut::with_capacity(6);
    bytes.put_u8(b'Z');
    bytes.put_i32(5);
    bytes.put_u8(if in_transaction { b'T' } else { b'I' });
    bytes
}

/// Create a server parameter message.
#[inline]
pub fn server_parameter_message(key: &str, value: &str) -> BytesMut {
    let mut server_info = BytesMut::with_capacity(1 + 4 + key.len() + 1 + value.len() + 1);
    server_info.put_u8(b'S');
    server_info.put_i32(4 + key.len() as i32 + 1 + value.len() as i32 + 1);
    server_info.put_slice(key.as_bytes());
    server_info.put_u8(0);
    server_info.put_slice(value.as_bytes());
    server_info.put_u8(0);
    server_info
}

// Helper to check if message type needs ParseComplete before it
// BindComplete ('2') or ParameterDescription ('t')
// Note: NoData ('n') comes AFTER BindComplete, not as a replacement for ParseComplete
#[inline]
fn needs_parse_complete(msg_type: u8) -> bool {
    msg_type == b'2' || msg_type == b't'
}

/// Insert ParseComplete messages before BindComplete, ParameterDescription, or NoData messages
/// that don't already have a preceding ParseComplete.
/// This ensures proper message ordering in the PostgreSQL extended protocol.
///
/// Handles both:
/// - Parse + Bind flow: ParseComplete before BindComplete ('2')
/// - Parse + Describe flow: ParseComplete before ParameterDescription ('t') or NoData ('n')
///
/// Returns (modified buffer, number of ParseComplete messages inserted).
pub fn insert_parse_complete_before_bind_complete(buffer: BytesMut, count: u32) -> (BytesMut, u32) {
    if count == 0 {
        return (buffer, 0);
    }

    let bytes = buffer.as_ref();
    let len = bytes.len();

    // Fast path: count=1, find first position without Vec allocation
    if count == 1 {
        let mut pos = 0;
        let mut prev_msg_type: u8 = 0;

        while pos < len {
            if pos + 5 > len {
                break;
            }
            let msg_type = bytes[pos];
            let msg_len = i32::from_be_bytes([
                bytes[pos + 1],
                bytes[pos + 2],
                bytes[pos + 3],
                bytes[pos + 4],
            ]) as usize;

            if needs_parse_complete(msg_type) && prev_msg_type != b'1' {
                // Found position for insertion
                let mut result = BytesMut::with_capacity(len + PARSE_COMPLETE_SIZE);
                result.extend_from_slice(&bytes[..pos]);
                result.extend_from_slice(&PARSE_COMPLETE_MSG);
                result.extend_from_slice(&bytes[pos..]);
                return (result, 1);
            }

            prev_msg_type = msg_type;
            pos += 1 + msg_len;
        }
        return (buffer, 0);
    }

    // Slow path: multiple insertions
    // Use stack-allocated array for small counts to avoid heap allocation
    let mut bind_positions_stack: [usize; 8] = [0; 8];
    let mut bind_positions_heap: Vec<usize> = Vec::new();
    let mut num_positions = 0;
    let mut pos = 0;
    let mut prev_msg_type: u8 = 0;

    // Lazy parsing: stop after finding 'count' positions
    while pos < len && num_positions < count as usize {
        if pos + 5 > len {
            break;
        }
        let msg_type = bytes[pos];
        let msg_len = i32::from_be_bytes([
            bytes[pos + 1],
            bytes[pos + 2],
            bytes[pos + 3],
            bytes[pos + 4],
        ]) as usize;

        if needs_parse_complete(msg_type) && prev_msg_type != b'1' {
            // BindComplete/ParameterDescription/NoData without preceding ParseComplete
            if num_positions < 8 {
                bind_positions_stack[num_positions] = pos;
            } else {
                if bind_positions_heap.is_empty() {
                    bind_positions_heap.reserve(count as usize - 8);
                }
                bind_positions_heap.push(pos);
            }
            num_positions += 1;
        }

        prev_msg_type = msg_type;
        pos += 1 + msg_len;
    }

    if num_positions == 0 {
        return (buffer, 0);
    }

    // Single allocation with exact size
    let mut result = BytesMut::with_capacity(len + PARSE_COMPLETE_SIZE * num_positions);
    let mut last_pos = 0;

    for i in 0..num_positions {
        let bind_pos = if i < 8 {
            bind_positions_stack[i]
        } else {
            bind_positions_heap[i - 8]
        };

        result.extend_from_slice(&bytes[last_pos..bind_pos]);
        result.extend_from_slice(&PARSE_COMPLETE_MSG);
        last_pos = bind_pos;
    }
    result.extend_from_slice(&bytes[last_pos..]);

    (result, num_positions as u32)
}

/// Insert CloseComplete messages after the last CloseComplete from server.
/// If no CloseComplete found, insert before ReadyForQuery.
/// Returns (modified_buffer, inserted_count).
pub fn insert_close_complete_after_last_close_complete(
    buffer: BytesMut,
    count: u32,
) -> (BytesMut, u32) {
    if count == 0 {
        return (buffer, 0);
    }

    let bytes = buffer.as_ref();
    let mut pos = 0;
    let mut last_close_complete_pos: Option<usize> = None;

    // Find the last CloseComplete ('3') message
    while pos < bytes.len() {
        if pos + 5 > bytes.len() {
            break;
        }

        let msg_type = bytes[pos];
        let msg_len = i32::from_be_bytes([
            bytes[pos + 1],
            bytes[pos + 2],
            bytes[pos + 3],
            bytes[pos + 4],
        ]) as usize;

        if msg_type == b'3' {
            last_close_complete_pos = Some(pos + 1 + msg_len);
        }

        pos += 1 + msg_len;
    }

    let insert_size = CLOSE_COMPLETE_SIZE * count as usize;
    let mut result = BytesMut::with_capacity(buffer.len() + insert_size);

    if let Some(insert_pos) = last_close_complete_pos {
        // Insert after last CloseComplete
        result.extend_from_slice(&bytes[..insert_pos]);
        for _ in 0..count {
            result.extend_from_slice(&CLOSE_COMPLETE_MSG);
        }
        result.extend_from_slice(&bytes[insert_pos..]);
        (result, count)
    } else {
        // No CloseComplete found, insert before ReadyForQuery if present
        let len = bytes.len();
        if len >= READY_FOR_QUERY_SIZE && bytes[len - READY_FOR_QUERY_SIZE] == b'Z' {
            result.extend_from_slice(&bytes[..len - READY_FOR_QUERY_SIZE]);
            for _ in 0..count {
                result.extend_from_slice(&CLOSE_COMPLETE_MSG);
            }
            result.extend_from_slice(&bytes[len - READY_FOR_QUERY_SIZE..]);
            (result, count)
        } else {
            // No ReadyForQuery either, return unchanged
            (buffer, 0)
        }
    }
}

/// Insert ParseComplete messages before each ParameterDescription ('t') message.
/// Used by the Describe flow when Parse was skipped due to caching.
///
/// Describe response for a statement is:
/// - ParameterDescription ('t') followed by RowDescription ('T') or NoData ('n')
///
/// So ParseComplete should be inserted before 't' only, not before 'n'.
/// Returns (modified_buffer, inserted_count).
pub fn insert_parse_complete_before_parameter_description(
    buffer: BytesMut,
    count: u32,
) -> (BytesMut, u32) {
    if count == 0 {
        return (buffer, 0);
    }

    let bytes = buffer.as_ref();
    let mut insert_positions = Vec::new();

    // Find all ParameterDescription ('t') messages only
    // Note: NoData ('n') comes AFTER ParameterDescription, not instead of it
    let mut pos = 0;
    while pos + 5 <= bytes.len() && insert_positions.len() < count as usize {
        let msg_type = bytes[pos];
        if msg_type == b't' {
            insert_positions.push(pos);
        }
        let msg_len = i32::from_be_bytes([
            bytes[pos + 1],
            bytes[pos + 2],
            bytes[pos + 3],
            bytes[pos + 4],
        ]) as usize;
        pos += 1 + msg_len;
    }

    if insert_positions.is_empty() {
        return (buffer, 0);
    }

    let inserted_count = insert_positions.len();
    let mut result = BytesMut::with_capacity(buffer.len() + inserted_count * PARSE_COMPLETE_SIZE);
    let mut last_pos = 0;

    // Insert ParseComplete before each found position
    for insert_at in insert_positions {
        result.extend_from_slice(&bytes[last_pos..insert_at]);
        result.extend_from_slice(&PARSE_COMPLETE_MSG);
        last_pos = insert_at;
    }

    // Append remaining bytes
    result.extend_from_slice(&bytes[last_pos..]);
    (result, inserted_count as u32)
}

/// Insert CloseComplete messages before ReadyForQuery in the response buffer.
/// This ensures proper message ordering in the PostgreSQL extended protocol.
pub fn insert_close_complete_before_ready_for_query(mut buffer: BytesMut, count: u32) -> BytesMut {
    if count == 0 {
        return buffer;
    }

    let insert_size = CLOSE_COMPLETE_SIZE * count as usize;
    let len = buffer.len();

    // Check if ReadyForQuery is at the end
    if len >= READY_FOR_QUERY_SIZE && buffer[len - READY_FOR_QUERY_SIZE] == b'Z' {
        // Try in-place modification if we have enough capacity
        if buffer.capacity() - len >= insert_size {
            // SAFETY: We have verified that:
            // 1. buffer has enough capacity for the insertion
            // 2. We're moving non-overlapping memory regions (ReadyForQuery moves right)
            // 3. We update the length after all writes are complete
            unsafe {
                let ptr = buffer.as_mut_ptr();
                let rfq_start = len - READY_FOR_QUERY_SIZE;

                // Move ReadyForQuery to the right to make space for CloseComplete messages
                std::ptr::copy(
                    ptr.add(rfq_start),
                    ptr.add(rfq_start + insert_size),
                    READY_FOR_QUERY_SIZE,
                );

                // Write CloseComplete messages in the gap
                let mut offset = rfq_start;
                for _ in 0..count {
                    std::ptr::copy_nonoverlapping(
                        CLOSE_COMPLETE_MSG.as_ptr(),
                        ptr.add(offset),
                        CLOSE_COMPLETE_SIZE,
                    );
                    offset += CLOSE_COMPLETE_SIZE;
                }

                // Update buffer length
                buffer.set_len(len + insert_size);
            }
            return buffer;
        }

        // Fallback: copy with optimization
        let mut result = BytesMut::with_capacity(len + insert_size);
        result.extend_from_slice(&buffer[..len - READY_FOR_QUERY_SIZE]);

        // Insert CloseComplete messages
        for _ in 0..count {
            result.extend_from_slice(&CLOSE_COMPLETE_MSG);
        }

        result.extend_from_slice(&buffer[len - READY_FOR_QUERY_SIZE..]);
        result
    } else {
        // No ReadyForQuery found, append CloseComplete at the end
        buffer.reserve(insert_size);
        for _ in 0..count {
            buffer.extend_from_slice(&CLOSE_COMPLETE_MSG);
        }
        buffer
    }
}

#[cfg(test)]
mod startup_tests {
    use super::*;
    use std::collections::BTreeMap;

    #[tokio::test]
    async fn startup_with_extra_params_includes_them_in_order() {
        let mut buf: Vec<u8> = Vec::new();
        let mut params = BTreeMap::new();
        params.insert(
            "plan_cache_mode".to_string(),
            "force_custom_plan".to_string(),
        );
        params.insert("work_mem".to_string(), "64MB".to_string());

        startup(&mut buf, "alice", "appdb", "myapp", &params)
            .await
            .expect("startup");

        // Skip the 4-byte length prefix and 4-byte protocol version.
        let body = &buf[8..];
        let body_str = String::from_utf8_lossy(body);
        assert!(
            body_str.contains("user\0alice"),
            "user pair not on wire: {body_str:?}"
        );
        assert!(
            body_str.contains("database\0appdb"),
            "database pair not on wire: {body_str:?}"
        );
        assert!(
            body_str.contains("application_name\0myapp"),
            "default application_name not on wire: {body_str:?}"
        );
        assert!(body_str.contains("plan_cache_mode\0force_custom_plan"));
        // `\x00` (explicit hex) instead of `\0` here because the following
        // digits `64` would otherwise look like an octal escape to clippy.
        assert!(body_str.contains("work_mem\x0064MB"));
        // The parameter list terminates with a single NUL byte right before the
        // end of the packet body. Buffer always ends with that terminator.
        assert_eq!(*buf.last().expect("non-empty buffer"), 0);
    }

    #[tokio::test]
    async fn startup_with_empty_params_keeps_pre_feature_format() {
        let mut buf: Vec<u8> = Vec::new();
        startup(&mut buf, "alice", "appdb", "myapp", &BTreeMap::new())
            .await
            .expect("startup");
        let body = &buf[8..];
        let s = String::from_utf8_lossy(body);
        assert!(s.contains("user\0alice"));
        assert!(s.contains("database\0appdb"));
        assert!(s.contains("application_name\0myapp"));
    }

    #[tokio::test]
    async fn startup_application_name_operator_override_wins() {
        let mut buf: Vec<u8> = Vec::new();
        let mut params = BTreeMap::new();
        params.insert("application_name".to_string(), "operator_app".to_string());

        startup(&mut buf, "alice", "appdb", "ignored", &params)
            .await
            .expect("startup");

        let body = &buf[8..];
        let s = String::from_utf8_lossy(body);
        // Operator-supplied wins over the pg_doorman-managed default.
        assert!(s.contains("application_name\0operator_app"));
        // pg_doorman's own application_name argument value must not be on the wire.
        assert!(!s.contains("application_name\0ignored"));
    }

    /// The length prefix must match the byte count PostgreSQL reads.
    #[tokio::test]
    async fn startup_length_prefix_matches_body() {
        let mut buf: Vec<u8> = Vec::new();
        let mut params = BTreeMap::new();
        params.insert("k1".to_string(), "v1".to_string());
        params.insert("k2".to_string(), "v2".to_string());

        startup(&mut buf, "u", "d", "a", &params)
            .await
            .expect("startup");

        let claimed_len = i32::from_be_bytes(buf[0..4].try_into().expect("4 bytes"));
        assert_eq!(
            claimed_len as usize,
            buf.len(),
            "claimed length {claimed_len} != actual {} bytes",
            buf.len()
        );
    }
}
