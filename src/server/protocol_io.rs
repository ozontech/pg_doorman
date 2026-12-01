//! PostgreSQL protocol I/O operations for server connections.
//!
//! This module handles communication with PostgreSQL servers, including:
//! - Sending messages to the server with timeout support
//! - Receiving and parsing server responses
//! - Handling large messages and COPY protocol
//! - Managing server state based on protocol messages

use std::future::poll_fn;
use std::mem;
use std::task::Poll;
use std::time::{Duration, SystemTime};

use bytes::{Buf, BufMut, BytesMut};
use log::{error, info, warn};

/// Replace newlines and carriage returns to keep log lines single-line.
fn sanitize_for_log(s: &str) -> String {
    if s.contains(['\n', '\r']) {
        s.replace('\n', "\\n").replace('\r', "\\r")
    } else {
        s.to_string()
    }
}
use tokio::time::timeout;

use crate::config::get_config;
use crate::errors::Error;
use crate::errors::Error::MaxMessageSize;
use crate::messages::PgErrorMsg;
use crate::messages::MAX_MESSAGE_SIZE;
use crate::messages::{
    proxy_copy_data, proxy_copy_data_with_timeout, read_message_body_reuse, read_message_header,
    write_all_flush, BytesMutReader,
};

use super::parameters::ServerParameters;
use super::server_backend::{CopyMode, InFlightLargeFrame, Server};
use super::stream::ProbeOutcome;

/// Maximum bounded chunk size used when streaming an in-flight large message
/// (`> max_message_size`) inside `recv_available()`.
const LARGE_PIPELINE_CHUNK_BYTES: usize = 64 * 1024;

#[inline]
fn streaming_kind(code_u8: u8) -> &'static str {
    match code_u8 as char {
        'D' => "data_row",
        'd' => "copy_data",
        'V' => "function_call_response",
        _ => "data_row",
    }
}

/// Outcome of a non-blocking drain of currently available backend messages.
pub(crate) enum ServerAvailable {
    /// Socket readiness was spurious (no bytes currently available).
    WouldBlock,
    /// Backend closed the connection (EOF) at a clean message boundary.
    Closed,
    /// Backend closed the connection mid-frame after a prior `LargeChunk` had already
    /// written the 5-byte frame header (and partial payload) to the client stream.
    /// Caller MUST close the client stream without writing any PostgreSQL frame.
    MidFrameClosed,
    /// One or more complete PostgreSQL backend messages were received.
    Messages(BytesMut),
    /// Bounded chunk of an in-flight large `'D'`/`'d'`/`'V'` streaming frame.
    /// `start_code` is `Some(code)` on the first chunk (carrying the 5-byte header)
    /// so `Client` can emit any preceding `ParseSkipped` before flushing to wire.
    LargeChunk {
        start_code: Option<char>,
        bytes: BytesMut,
    },
}

// PostgreSQL CommandComplete message payloads for tracking session state changes.
//
// A checkin-time `RESET ALL` / `DEALLOCATE ALL` / `CLOSE ALL` is a heuristic
// upper bound: we arm the `needs_cleanup_*` flags when we see a statement that
// *might* have mutated the session, and we disarm them when we see a statement
// that has since restored it. Disarming matters because otherwise a client that
// performs its own reset batch (e.g. pgx on internal context deadline sends
// `SET SESSION AUTHORIZATION DEFAULT; RESET ALL; CLOSE ALL; UNLISTEN *;
// DISCARD PLANS; ...`) leaves pg_doorman thinking the connection is still dirty
// and triggers a second, redundant `RESET ALL` round-trip on checkin.

/// `SET` statement CommandComplete tag — arms the `needs_cleanup_set` flag.
/// Returned for any `SET foo = ...`, including `SET SESSION AUTHORIZATION ...`.
const COMMAND_COMPLETE_BY_SET: &[u8; 4] = b"SET\0";
/// `RESET` statement CommandComplete tag — disarms `needs_cleanup_set`.
/// PostgreSQL returns this tag both for `RESET ALL` and for `RESET foo.bar`;
/// the per-GUC form is still safe to treat as a reset because the only state
/// pg_doorman tracked is the `SET` flag — the next `SET` will re-arm it.
const COMMAND_COMPLETE_BY_RESET: &[u8; 6] = b"RESET\0";
/// `DECLARE CURSOR` CommandComplete tag — arms the `needs_cleanup_declare` flag.
const COMMAND_COMPLETE_BY_DECLARE: &[u8; 15] = b"DECLARE CURSOR\0";
/// `CLOSE ALL` CommandComplete tag — disarms `needs_cleanup_declare`.
/// Note the server emits `CLOSE CURSOR ALL`, not `CLOSE ALL`.
const COMMAND_COMPLETE_BY_CLOSE_CURSOR_ALL: &[u8; 17] = b"CLOSE CURSOR ALL\0";
/// `DEALLOCATE ALL` CommandComplete tag — clears prepared statement cache
/// and disarms `needs_cleanup_prepare`.
const COMMAND_COMPLETE_BY_DEALLOCATE_ALL: &[u8; 15] = b"DEALLOCATE ALL\0";
/// `DISCARD ALL` CommandComplete tag — equivalent to `RESET ALL; DEALLOCATE ALL;
/// CLOSE ALL; UNLISTEN *; ...`, so disarms every `needs_cleanup_*` flag.
const COMMAND_COMPLETE_BY_DISCARD_ALL: &[u8; 12] = b"DISCARD ALL\0";

/// Buffer flush threshold in bytes (8 KiB).
/// When the buffer reaches this size, it will be flushed to avoid excessive memory usage.
const BUFFER_FLUSH_THRESHOLD: usize = 8192;

/// Flushes messages within `duration`; timeout marks the server bad.
pub(crate) async fn send_and_flush_timeout(
    server: &mut Server,
    messages: &BytesMut,
    duration: Duration,
) -> Result<(), Error> {
    match timeout(duration, send_and_flush(server, messages)).await {
        Ok(result) => result,
        Err(err) => {
            server.mark_bad("flush timeout");
            error!(
                "[{}@{}] flush timeout pid={}: {err}",
                server.address.username,
                server.address.pool_name,
                server.get_process_id(),
            );
            Err(Error::FlushTimeout)
        }
    }
}

/// Flushes messages and records write stats/activity.
pub(crate) async fn send_and_flush(server: &mut Server, messages: &BytesMut) -> Result<(), Error> {
    server.stats.data_sent(messages.len());
    server.stats.wait_writing();

    match write_all_flush(&mut server.stream, messages).await {
        Ok(_) => {
            // Successfully sent to server
            server.stats.wait_idle();
            server.last_activity = SystemTime::now();
            Ok(())
        }
        Err(err) => {
            server.stats.wait_idle();
            error!(
                "[{}@{}] server connection terminated pid={}: {err}",
                server.address.username,
                server.address.pool_name,
                server.get_process_id(),
            );
            server.mark_bad("failed to flush data to server");
            Err(err)
        }
    }
}

// ============================================================================
// Helper functions
// ============================================================================

/// Handles large DataRow ('D') messages that exceed max_message_size.
/// Streams the message directly to the client without buffering.
async fn handle_large_data_row<C>(
    server: &mut Server,
    client_stream: &mut C,
    code_u8: u8,
    message_len: i32,
) -> Result<BytesMut, Error>
where
    C: tokio::io::AsyncWrite + std::marker::Unpin,
{
    // Send current buffer + header
    server.buffer.put_u8(code_u8);
    server.buffer.put_i32(message_len);
    let prev_bad = server.bad;
    server.bad = true;
    write_all_flush(client_stream, &server.buffer).await?;

    // Header (1 byte type code + 4 byte length field) already left
    // pg_doorman in `write_all_flush` above; the payload is what
    // `proxy_copy_data_with_timeout` streams. The counter is bumped
    // by header + actually-forwarded payload so a partial copy is
    // recorded as the bytes that actually reached the wire, not the
    // declared frame size that promised more than was delivered.
    const HEADER_BYTES: u64 = 1 + mem::size_of::<i32>() as u64;
    let mut payload_copied: usize = 0;
    let res = proxy_copy_data_with_timeout(
        get_config().general.proxy_copy_data_timeout.as_std(),
        &mut server.stream,
        client_stream,
        message_len as usize - mem::size_of::<i32>(),
        &mut payload_copied,
    )
    .await;
    record_streaming(
        server,
        "data_row",
        res.is_ok(),
        HEADER_BYTES + payload_copied as u64,
    );
    if let Err(err) = res {
        server.mark_bad(err.to_string().as_str());
        return Err(err);
    }

    if !prev_bad {
        server.bad = false;
    }

    server
        .stats
        .data_received(server.buffer.len() + message_len as usize);
    server.last_activity = SystemTime::now();
    server.data_available = true;
    server.buffer.clear();
    server.stats.wait_idle();
    Ok(server.buffer.clone())
}

/// Handles large FunctionCallResponse ('V') messages that exceed max_message_size.
/// Streams the message directly to the client without buffering.
async fn handle_large_function_call_response<C>(
    server: &mut Server,
    client_stream: &mut C,
    code_u8: u8,
    message_len: i32,
) -> Result<BytesMut, Error>
where
    C: tokio::io::AsyncWrite + std::marker::Unpin,
{
    server.buffer.put_u8(code_u8);
    server.buffer.put_i32(message_len);
    let prev_bad = server.bad;
    server.bad = true;
    write_all_flush(client_stream, &server.buffer).await?;

    const HEADER_BYTES: u64 = 1 + mem::size_of::<i32>() as u64;
    let mut payload_copied: usize = 0;
    let res = proxy_copy_data_with_timeout(
        get_config().general.proxy_copy_data_timeout.as_std(),
        &mut server.stream,
        client_stream,
        message_len as usize - mem::size_of::<i32>(),
        &mut payload_copied,
    )
    .await;
    record_streaming(
        server,
        "function_call_response",
        res.is_ok(),
        HEADER_BYTES + payload_copied as u64,
    );
    if let Err(err) = res {
        server.mark_bad(err.to_string().as_str());
        return Err(err);
    }

    if !prev_bad {
        server.bad = false;
    }

    server
        .stats
        .data_received(server.buffer.len() + message_len as usize);
    server.last_activity = SystemTime::now();
    server.data_available = true;
    server.buffer.clear();
    server.stats.wait_idle();
    Ok(server.buffer.clone())
}

/// Handles large CopyData ('d') messages that exceed max_message_size.
/// Streams the message directly to the client without buffering.
async fn handle_large_copy_data<C>(
    server: &mut Server,
    client_stream: &mut C,
    code_u8: u8,
    message_len: i32,
) -> Result<BytesMut, Error>
where
    C: tokio::io::AsyncWrite + std::marker::Unpin,
{
    // Send current buffer + header
    server.buffer.put_u8(code_u8);
    server.buffer.put_i32(message_len);
    let prev_bad = server.bad;
    server.bad = true;
    write_all_flush(client_stream, &server.buffer).await?;

    // Same wire-bytes contract as in `handle_large_data_row`: header
    // is on the wire after the buffer flush above, the payload is
    // counted from what `proxy_copy_data` actually shipped.
    const HEADER_BYTES: u64 = 1 + mem::size_of::<i32>() as u64;
    let mut payload_copied: usize = 0;
    let res = proxy_copy_data(
        &mut server.stream,
        client_stream,
        message_len as usize - mem::size_of::<i32>(),
        &mut payload_copied,
    )
    .await;
    record_streaming(
        server,
        "copy_data",
        res.is_ok(),
        HEADER_BYTES + payload_copied as u64,
    );
    res?;

    server.bad = prev_bad;
    server
        .stats
        .data_received(server.buffer.len() + message_len as usize);
    server.last_activity = SystemTime::now();
    server.buffer.clear();
    server.stats.wait_idle();
    Ok(server.buffer.clone())
}

/// Helper that bumps both streaming counters from the streaming handlers.
/// `kind` is "data_row", "copy_data", or "function_call_response"; the
/// boolean carries the proxy outcome and is mapped to the "ok"/"error" label.
fn record_streaming(server: &Server, kind: &'static str, ok: bool, total_bytes: u64) {
    let user = server.address.username.as_str();
    let database = server.address.database.as_str();
    let result = if ok { "ok" } else { "error" };
    crate::web::metrics::observe_streaming_event(user, database, kind, result);
    crate::web::metrics::observe_streaming_bytes(user, database, kind, total_bytes);
}

/// Handles ReadyForQuery ('Z') message - indicates server is ready for a new query.
/// Updates transaction state based on the transaction status indicator.
fn handle_ready_for_query(server: &mut Server, message: &mut BytesMut) -> Result<(), Error> {
    let transaction_state = message.get_u8() as char;

    match transaction_state {
        // 'T' - In transaction block
        'T' => {
            server.in_transaction = true;
        }

        // 'I' - Idle (not in transaction)
        'I' => {
            server.in_transaction = false;
        }

        // 'E' - In failed transaction block (requires ROLLBACK)
        'E' => {
            server.in_transaction = true;
            if let Ok(msg) = PgErrorMsg::parse(message) {
                let mut details =
                    format!(
                    "[{}@{}] transaction rolled back pid={}: severity={}, code={}, message=\"{}\"",
                    server.address.username, server.address.pool_name, server.get_process_id(),
                    msg.severity, msg.code, sanitize_for_log(&msg.message),
                );
                if let Some(ref hint) = msg.hint {
                    details.push_str(&format!(", hint=\"{}\"", sanitize_for_log(hint)));
                }
                error!("{details}");
            } else {
                error!(
                    "[{}@{}] transaction error pid={}: could not parse error details",
                    server.address.username,
                    server.address.pool_name,
                    server.get_process_id(),
                );
            }
        }

        // Unknown transaction state - protocol error
        _ => {
            let err = Error::ProtocolSyncError(format!(
                "Protocol synchronization error with server {} (database: {}, user: {}). Received unknown transaction state character: '{}' (ASCII: {}). This may indicate an incompatible PostgreSQL server version or a corrupted message.",
                server.address.host,
                server.address.database,
                server.address.username,
                transaction_state,
                transaction_state as u8
            ));
            error!("{err}");
            server.mark_bad(
                format!("Protocol sync error: unknown transaction state '{transaction_state}'")
                    .as_str(),
            );
            return Err(err);
        }
    };

    // No more data available from the server after ReadyForQuery; Sync point clears
    // pipeline abort/in-flight/copy-sync tracking.
    server.data_available = false;
    server.ignore_till_sync = false;
    server.has_in_flight_extended = false;
    server.in_flight_large_frame = None;
    server.pending_extended_copy_sync = false;
    Ok(())
}

/// Handles ErrorResponse ('E') message from the server.
/// Logs the error and updates server state accordingly.
fn handle_error_response(server: &mut Server, message: &mut BytesMut) {
    if let Ok(msg) = PgErrorMsg::parse(message) {
        let mut details = format!(
            "[{}@{}] server error pid={}: severity={}, code={}, message=\"{}\", in_transaction={}, in_copy={}",
            server.address.username, server.address.pool_name, server.get_process_id(),
            msg.severity, msg.code, sanitize_for_log(&msg.message),
            server.in_transaction, server.in_copy_mode(),
        );
        if let Some(ref hint) = msg.hint {
            details.push_str(&format!(", hint=\"{}\"", sanitize_for_log(hint)));
        }
        if let Some(ref detail) = msg.detail {
            details.push_str(&format!(", detail=\"{}\"", sanitize_for_log(detail)));
        }
        error!("{details}");
        server.address.stats.error_with_sqlstate(&msg.code);
        // Let `small_simple_query` return SQL-level failures as `Err`.
        server.last_sql_error = Some((msg.code.clone(), msg.message.clone()));
    } else {
        error!(
            "[{}@{}] server error pid={}: could not parse error details",
            server.address.username,
            server.address.pool_name,
            server.get_process_id(),
        );
        server.address.stats.error();
        // SQLSTATE XX000 = `internal_error`: closest standard match for
        // "PG sent an ErrorResponse we couldn't parse". 00000 would
        // collide with `successful_completion` and pollute SQLSTATE
        // dashboards.
        server.last_sql_error = Some((
            "XX000".to_string(),
            "<unparseable ErrorResponse>".to_string(),
        ));
    }

    // Exit COPY mode on error; remember if extended COPY IN was active so
    // `ignore_till_sync` and `pending_extended_copy_sync` stay armed until Sync.
    let was_extended_copy = server.in_extended_copy_mode();
    if server.in_copy_mode() {
        server.copy_mode = CopyMode::None;
    }

    // Reset prepared statements cache on error
    if server.prepared_statement_cache.is_some() {
        server.cleanup_state.needs_cleanup_prepare = true;
    }

    // A Parse error means PostgreSQL did not install any pending prepared
    // statement names. Drop the optimistic LRU entries so the next Bind
    // re-Parses instead of hitting a stale DOORMAN_N.
    if !server.registering_prepared_statement.is_empty() {
        let pending: Vec<String> = server.registering_prepared_statement.drain(..).collect();
        for name in &pending {
            server.remove_prepared_statement_from_cache(name);
        }
        // Nothing pending remains to reconcile at check-in.
        server.has_pending_cache_entries = false;
    }

    // Handle async/pipeline mode errors: PostgreSQL sets `ignore_till_sync = true`
    // (postgres.c:4578) and discards all subsequent extended messages until Sync.
    if server.is_async()
        || server.has_in_flight_extended
        || server.pending_extended_copy_sync
        || was_extended_copy
    {
        if was_extended_copy {
            server.pending_extended_copy_sync = true;
        }
        server.ignore_till_sync = true;
        server.data_available = false;
        server.cleanup_state.needs_cleanup();
        if !server.session_mode {
            server.mark_bad("PostgreSQL error in asynchronous operation mode");
        }
    }
}

/// Effect a single CommandComplete tag has on the server's cleanup tracking.
///
/// Extracted from [`handle_command_complete`] so the tag-matching logic can be
/// unit-tested without constructing a full `Server`. See the tests at the bottom
/// of this file for the exhaustive tag coverage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CommandCompleteEffect {
    /// Tag does not influence cleanup tracking (e.g. SELECT, INSERT).
    None,
    /// `SET ...` — session GUC potentially mutated; arm set-cleanup.
    ArmSet,
    /// `DECLARE CURSOR` — a server-side cursor may now be open; arm declare-cleanup.
    ArmDeclare,
    /// `RESET` / `RESET ALL` — session GUCs are back to the server defaults;
    /// disarm set-cleanup because the subsequent checkin RESET would be a no-op.
    DisarmSet,
    /// `CLOSE CURSOR ALL` — no server-side cursors remain; disarm declare-cleanup.
    DisarmDeclare,
    /// `DEALLOCATE ALL` — every prepared statement is gone server-side; disarm
    /// prepare-cleanup and drop the LRU so the next checkout starts from scratch.
    DisarmPrepare,
    /// `DISCARD ALL` — equivalent to `RESET ALL; DEALLOCATE ALL; CLOSE ALL;
    /// UNLISTEN *; ...` executed atomically; disarm every `needs_cleanup_*` flag
    /// and drop the LRU.
    DisarmAll,
}

/// Pure classifier for CommandComplete tags relevant to session cleanup tracking.
///
/// The tags are compared byte-for-byte; `PartialEq for [u8]` already short-circuits
/// on length, so non-matching messages (the common case on the hot path) cost a
/// single length comparison per arm.
fn classify_command_complete(tag: &[u8]) -> CommandCompleteEffect {
    if tag == COMMAND_COMPLETE_BY_SET {
        CommandCompleteEffect::ArmSet
    } else if tag == COMMAND_COMPLETE_BY_RESET {
        CommandCompleteEffect::DisarmSet
    } else if tag == COMMAND_COMPLETE_BY_DECLARE {
        CommandCompleteEffect::ArmDeclare
    } else if tag == COMMAND_COMPLETE_BY_CLOSE_CURSOR_ALL {
        CommandCompleteEffect::DisarmDeclare
    } else if tag == COMMAND_COMPLETE_BY_DEALLOCATE_ALL {
        CommandCompleteEffect::DisarmPrepare
    } else if tag == COMMAND_COMPLETE_BY_DISCARD_ALL {
        CommandCompleteEffect::DisarmAll
    } else {
        CommandCompleteEffect::None
    }
}

/// Drop the pg_doorman-side prepared statement LRU after the server confirms it
/// just executed an equivalent of `DEALLOCATE ALL` or `DISCARD ALL`.
fn drop_prepared_statement_cache_on_reset(server: &mut Server, reason: &'static str) {
    server.registering_prepared_statement.clear();
    let Some(cache_size) = server
        .prepared_statement_cache
        .as_ref()
        .map(|cache| cache.len())
    else {
        return;
    };
    warn!(
        "[{}@{}] clearing prepared statement cache pid={}: {reason} ({cache_size} entries)",
        server.address.username,
        server.address.pool_name,
        server.get_process_id(),
    );
    if let Some(cache) = server.prepared_statement_cache.as_mut() {
        cache.clear();
    }
}

/// Handles CommandComplete ('C') message - indicates successful completion of a command.
/// Tracks commands that may require cleanup (SET, DECLARE, ...) and disarms the
/// cleanup flags when the session has since been restored by a RESET / DISCARD /
/// DEALLOCATE / CLOSE ALL statement in the same or a later batch — so that the
/// next checkin does not issue a redundant `RESET ALL` round-trip on a connection
/// the client has already cleaned up.
fn handle_command_complete(server: &mut Server, message: &BytesMut) {
    // Exit COPY mode if we were in it
    if server.in_copy_mode() {
        server.copy_mode = CopyMode::None;
    }

    match classify_command_complete(&message[..]) {
        CommandCompleteEffect::None => {}
        CommandCompleteEffect::ArmSet => {
            server.cleanup_state.needs_cleanup_set = true;
        }
        CommandCompleteEffect::ArmDeclare => {
            server.cleanup_state.needs_cleanup_declare = true;
        }
        CommandCompleteEffect::DisarmSet => {
            server.cleanup_state.needs_cleanup_set = false;
        }
        CommandCompleteEffect::DisarmDeclare => {
            server.cleanup_state.needs_cleanup_declare = false;
        }
        CommandCompleteEffect::DisarmPrepare => {
            server.cleanup_state.needs_cleanup_prepare = false;
            drop_prepared_statement_cache_on_reset(server, "DEALLOCATE ALL");
        }
        CommandCompleteEffect::DisarmAll => {
            server.cleanup_state.reset();
            drop_prepared_statement_cache_on_reset(server, "DISCARD ALL");
        }
    }
}

/// Handles ParameterStatus ('S') message - server runtime parameter change notification.
/// Updates both server and client parameter tracking.
fn handle_parameter_status(
    server: &mut Server,
    message: &mut BytesMut,
    client_server_parameters: &mut Option<&mut ServerParameters>,
) {
    let key = message.read_string().unwrap();
    let value = message.read_string().unwrap();

    // Update client parameters if tracking is enabled
    if let Some(client_server_parameters) = client_server_parameters.as_mut() {
        client_server_parameters.set_param(&key, &value, false);
        if server.log_client_parameter_status_changes {
            info!(
                "[{}@{}] parameter changed pid={}: {key}={value}",
                server.address.username,
                server.address.pool_name,
                server.get_process_id()
            )
        }
    }

    // Always update server parameters
    server.server_parameters.set_param(key, value, false);
}

/// Receive data from the server in response to a client request.
/// Must be called multiple times while `server.is_data_available()` is true.
pub(crate) async fn recv<C>(
    server: &mut Server,
    mut client_stream: C,
    mut client_server_parameters: Option<&mut ServerParameters>,
) -> Result<BytesMut, Error>
where
    C: tokio::io::AsyncWrite + std::marker::Unpin,
{
    // Finish streaming any partially-forwarded large `'D'`/`'d'`/`'V'` frame started
    // during an auto-flushed pipeline in `recv_available()` before reading subsequent frames.
    if let Some(state) = server.in_flight_large_frame {
        let kind = streaming_kind(state.code_u8);
        let prev_bad = server.bad;
        server.bad = true;
        let mut payload_copied: usize = 0;
        let res = if state.code_u8 == b'd' {
            proxy_copy_data(
                &mut server.stream,
                &mut client_stream,
                state.remaining_payload,
                &mut payload_copied,
            )
            .await
        } else {
            proxy_copy_data_with_timeout(
                get_config().general.proxy_copy_data_timeout.as_std(),
                &mut server.stream,
                &mut client_stream,
                state.remaining_payload,
                &mut payload_copied,
            )
            .await
        };
        record_streaming(
            server,
            kind,
            res.is_ok(),
            state.forwarded_bytes + payload_copied as u64,
        );
        if let Err(err) = res {
            server.mark_bad(err.to_string().as_str());
            return Err(err);
        }
        server.in_flight_large_frame = None;
        server.bad = prev_bad;
        server.stats.data_received(payload_copied);
        server.last_activity = SystemTime::now();
        if state.code_u8 != b'd' {
            server.data_available = true;
        }
        server.stats.wait_idle();
    }

    // Handle deferred large message from previous recv() call.
    // When recv() encounters a large backend message but the buffer already has
    // accumulated messages, it returns the buffer first (for response ordering)
    // and saves the large message header here for the next call.
    if let Some((code_u8, message_len)) = server.pending_large_message {
        let result = match code_u8 as char {
            'D' => handle_large_data_row(server, &mut client_stream, code_u8, message_len).await,
            'd' => handle_large_copy_data(server, &mut client_stream, code_u8, message_len).await,
            'V' => {
                handle_large_function_call_response(
                    server,
                    &mut client_stream,
                    code_u8,
                    message_len,
                )
                .await
            }
            _ => unreachable!("pending_large_message should only contain 'D', 'd', or 'V'"),
        };
        if result.is_ok() {
            // Clear deferred header only after successful handling.
            // On error we must keep it, otherwise the next recv() call
            // starts from the middle of a large frame and breaks protocol sync.
            server.pending_large_message = None;
        }
        return result;
    }

    loop {
        server.stats.wait_reading();

        // In async mode, check if all expected responses have been received
        if server.is_async() && server.expected_responses() == 0 {
            server.data_available = false;
            break;
        }

        let (code_u8, message_len) = read_message_header(&mut server.stream).await?;
        // Handle large DataRow messages that exceed max_message_size
        if server.max_message_size > 0
            && message_len > server.max_message_size
            && code_u8 as char == 'D'
        {
            // If buffer has accumulated messages (e.g. BindComplete, RowDescription),
            // return them first so execute_server_roundtrip can run
            // reorder_parse_complete_responses before we stream to client.
            if !server.buffer.is_empty() {
                server.pending_large_message = Some((code_u8, message_len));
                server.data_available = true;
                let result = server.buffer.clone();
                server.buffer.clear();
                server.stats.data_received(result.len());
                server.last_activity = SystemTime::now();
                return Ok(result);
            }
            return handle_large_data_row(server, &mut client_stream, code_u8, message_len).await;
        }

        // Handle large CopyData messages that exceed max_message_size
        if server.max_message_size > 0
            && message_len > server.max_message_size
            && code_u8 as char == 'd'
        {
            if !server.buffer.is_empty() {
                server.pending_large_message = Some((code_u8, message_len));
                server.data_available = true;
                let result = server.buffer.clone();
                server.buffer.clear();
                server.stats.data_received(result.len());
                server.last_activity = SystemTime::now();
                return Ok(result);
            }
            return handle_large_copy_data(server, &mut client_stream, code_u8, message_len).await;
        }

        // Handle large FunctionCallResponse messages that exceed max_message_size
        if server.max_message_size > 0
            && message_len > server.max_message_size
            && code_u8 as char == 'V'
        {
            if !server.buffer.is_empty() {
                server.pending_large_message = Some((code_u8, message_len));
                server.data_available = true;
                let result = server.buffer.clone();
                server.buffer.clear();
                server.stats.data_received(result.len());
                server.last_activity = SystemTime::now();
                return Ok(result);
            }
            return handle_large_function_call_response(
                server,
                &mut client_stream,
                code_u8,
                message_len,
            )
            .await;
        }

        if message_len > MAX_MESSAGE_SIZE {
            error!(
                "[{}@{}] message size limit exceeded pid={}: received={} bytes, max={} bytes",
                server.address.username,
                server.address.pool_name,
                server.get_process_id(),
                message_len,
                MAX_MESSAGE_SIZE,
            );
            server.mark_bad(
                format!(
                    "Message size limit exceeded: {message_len} bytes (max: {MAX_MESSAGE_SIZE} bytes)"
                )
                .as_str(),
            );
            return Err(MaxMessageSize);
        }

        // Read body into per-connection reusable buffer (header already consumed above).
        let mut message = match read_message_body_reuse(
            &mut server.stream,
            &mut server.read_buf,
            code_u8,
            message_len,
        )
        .await
        {
            Ok(message) => {
                server.stats.wait_idle();
                message
            }
            Err(err) => {
                error!(
                    "[{}@{}] server connection terminated pid={}: {err}",
                    server.address.username,
                    server.address.pool_name,
                    server.get_process_id(),
                );
                server.mark_bad(format!("Failed to read message data: {err}").as_str());
                return Err(err);
            }
        };

        // Buffer the message we'll forward to the client later.
        server.buffer.put(&message[..]);

        let code = message.get_u8() as char;
        let _len = message.get_i32();

        if apply_backend_message(server, code, &mut message, &mut client_server_parameters)? {
            break;
        }
    }

    Ok(take_server_buffer(server))
}

/// Apply state transitions for a single decoded backend message.
/// Returns `Ok(true)` when the caller's recv loop should stop and flush the accumulated buffer.
fn apply_backend_message(
    server: &mut Server,
    code: char,
    message: &mut BytesMut,
    client_server_parameters: &mut Option<&mut ServerParameters>,
) -> Result<bool, Error> {
    match code {
        // ReadyForQuery - server is ready for a new query
        'Z' => {
            handle_ready_for_query(server, message)?;
            return Ok(true);
        }

        // ErrorResponse - server encountered an error
        'E' => {
            handle_error_response(server, message);
            // In async mode, error aborts remaining operations in pipeline
            if server.is_async() {
                server.reset_expected_responses();
            }
        }

        // CommandComplete - command executed successfully
        'C' => {
            handle_command_complete(server, message);
            // In async mode, this ends an Execute operation
            if server.is_async() {
                server.decrement_expected();
            }
        }

        // ParameterStatus - server parameter changed
        'S' => {
            handle_parameter_status(server, message, client_server_parameters);
        }

        // DataRow
        'D' => {
            // More data is available after this message, this is not the end of the reply.
            server.data_available = true;

            // Don't flush yet, the more we buffer, the faster this goes...up to a limit.
            if server.buffer.len() >= BUFFER_FLUSH_THRESHOLD {
                return Ok(true);
            }
        }

        // CopyInResponse: copy is starting from client to server.
        'G' => {
            server.copy_mode = CopyMode::Simple;
            server.data_available = false;
            if server.is_async() {
                server.reset_expected_responses();
            }
            return Ok(true);
        }

        // CopyOutResponse: copy is starting from the server to the client.
        'H' => {
            server.copy_mode = CopyMode::CopyOut;
            server.data_available = true;
            return Ok(true);
        }

        // CopyData
        'd' => {
            // Don't flush yet, buffer until we reach limit
            if server.buffer.len() >= BUFFER_FLUSH_THRESHOLD {
                return Ok(true);
            }
        }

        // CopyDone
        // Buffer until ReadyForQuery shows up, so don't exit the loop yet.
        'c' => (),

        // ParseComplete
        // Response to Parse message in extended query protocol.
        // Confirms the head of `registering_prepared_statement` was
        // accepted by PostgreSQL: drop it from the pending list so a
        // later ErrorResponse only rolls back the still-unconfirmed
        // names. Without this pop, an error on Parse #N rolled back
        // every Parse in the batch — even the ones PG had already
        // ParseComplete'd — which Java pgjdbc surfaced as
        // "Connection reset by peer" on its eighth pipelined batch.
        '1' => {
            let _ = server.registering_prepared_statement.pop_front();
            if server.is_async() {
                server.decrement_expected();
            }
        }

        // BindComplete
        // Response to Bind message in extended query protocol
        '2' => {
            if server.is_async() {
                server.decrement_expected();
            }
        }

        // CloseComplete
        // Response to Close message in extended query protocol
        '3' => {
            if server.is_async() {
                server.decrement_expected();
            }
        }

        // ParameterDescription
        // Response to Describe message for a statement
        't' => {
            if server.is_async() {
                server.decrement_expected();
            }
        }

        // PortalSuspended
        // Indicates that Execute completed but portal still has rows
        's' => {
            if server.is_async() {
                server.decrement_expected();
            }
        }

        // NoData
        // Response to Describe when statement/portal produces no rows
        // https://www.postgresql.org/docs/current/protocol-flow.html
        'n' => {
            if server.is_async() {
                server.decrement_expected();
            }
        }

        // FunctionCallResponse
        // Response to FunctionCall (F). The message body is opaque binary
        // function output and transaction state is reported by the later
        // ReadyForQuery message.
        'V' => {}

        // RowDescription
        // Response to Describe for a portal (or statement if it returns rows)
        'T' => {
            if server.is_async() {
                server.decrement_expected();
            }
        }

        // EmptyQueryResponse
        // Response to Execute with an empty query string
        'I' => {
            if server.is_async() {
                server.decrement_expected();
            }
        }

        // Anything else, e.g. notices, etc.
        // Keep buffering until ReadyForQuery shows up.
        _ => (),
    }

    Ok(false)
}

fn take_server_buffer(server: &mut Server) -> BytesMut {
    let bytes = server.buffer.clone();
    server.stats.data_received(bytes.len());
    if server.buffer.len() > BUFFER_FLUSH_THRESHOLD {
        server.buffer = BytesMut::with_capacity(BUFFER_FLUSH_THRESHOLD);
    } else {
        server.buffer.clear();
    }
    server.last_activity = SystemTime::now();
    bytes
}

/// Non-blockingly check whether `server.stream` already holds at least one
/// complete backend frame, a chunk of an active large streaming frame, or a
/// terminal protocol error / EOF.
pub(crate) async fn has_complete_buffered_frame(server: &mut Server) -> bool {
    if server.pending_large_message.is_some() {
        return false;
    }
    if server.in_flight_large_frame.is_some() {
        return poll_fn(|cx| match server.stream.poll_has_any_bytes(cx) {
            Poll::Pending => Poll::Ready(false),
            Poll::Ready(ready) => Poll::Ready(ready),
        })
        .await;
    }
    let max_msg_size = server.max_message_size;
    poll_fn(
        |cx| match server.stream.poll_probe_frame(cx, max_msg_size) {
            Poll::Pending | Poll::Ready(Ok(ProbeOutcome::PartialWouldBlock)) => Poll::Ready(false),
            Poll::Ready(Ok(
                ProbeOutcome::Ready
                | ProbeOutcome::LargeStreaming
                | ProbeOutcome::InvalidLength(_)
                | ProbeOutcome::Closed,
            )) => Poll::Ready(true),
            Poll::Ready(Err(_)) => Poll::Ready(true),
        },
    )
    .await
}

/// Non-blockingly check whether the backend has sent complete messages (or bounded
/// chunks of a large `'D'`/`'d'`/`'V'` streaming message) and drain them without
/// ever blocking on a mid-frame 8 KiB `PqSendBuffer` flush (`pqcomm.c:1285-1315`)
/// or disabling future `server_readable()` wakeups.
pub(crate) async fn recv_available<C>(
    server: &mut Server,
    _client_stream: C,
    mut client_server_parameters: Option<&mut ServerParameters>,
) -> Result<ServerAvailable, Error>
where
    C: tokio::io::AsyncWrite + std::marker::Unpin,
{
    // If a deferred large message from an earlier recv() is pending, do not
    // mis-parse its payload bytes as a header here.
    if server.pending_large_message.is_some() {
        return Ok(ServerAvailable::WouldBlock);
    }

    if let Some(mut state) = server.in_flight_large_frame {
        let want = state.remaining_payload.min(LARGE_PIPELINE_CHUNK_BYTES);
        let mut chunk = BytesMut::with_capacity(want.min(16 * 1024));
        let poll_res = poll_fn(|cx| {
            match server
                .stream
                .poll_read_available_up_to(cx, want, &mut chunk)
            {
                Poll::Pending => Poll::Ready(Ok(None)),
                Poll::Ready(Ok(n)) => Poll::Ready(Ok(Some(n))),
                Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
            }
        })
        .await;

        return match poll_res {
            Ok(None) => Ok(ServerAvailable::WouldBlock),
            Ok(Some(0)) => {
                record_streaming(
                    server,
                    streaming_kind(state.code_u8),
                    false,
                    state.forwarded_bytes,
                );
                server.in_flight_large_frame = None;
                server.mark_bad("unexpected EOF mid-large-frame while pipelining");
                Ok(ServerAvailable::MidFrameClosed)
            }
            Ok(Some(n)) => {
                state.remaining_payload -= n;
                state.forwarded_bytes += n as u64;
                server.stats.data_received(n);
                server.last_activity = SystemTime::now();
                if state.remaining_payload == 0 {
                    record_streaming(
                        server,
                        streaming_kind(state.code_u8),
                        true,
                        state.forwarded_bytes,
                    );
                    server.in_flight_large_frame = None;
                } else {
                    server.in_flight_large_frame = Some(state);
                }
                Ok(ServerAvailable::LargeChunk {
                    start_code: None,
                    bytes: chunk,
                })
            }
            Err(err) => {
                record_streaming(
                    server,
                    streaming_kind(state.code_u8),
                    false,
                    state.forwarded_bytes,
                );
                server.in_flight_large_frame = None;
                server.mark_bad(&format!("server read error mid-large-frame: {err}"));
                Err(Error::ProtocolSyncError(format!(
                    "Error streaming large server frame: {err:?}"
                )))
            }
        };
    }

    let max_msg_size = server.max_message_size;
    let mut drained_any = false;

    loop {
        let probe = poll_fn(
            |cx| match server.stream.poll_probe_frame(cx, max_msg_size) {
                Poll::Pending => Poll::Ready(Ok(None)),
                Poll::Ready(Ok(outcome)) => Poll::Ready(Ok(Some(outcome))),
                Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
            },
        )
        .await;

        match probe {
            Ok(None) | Ok(Some(ProbeOutcome::PartialWouldBlock)) => break,
            Ok(Some(ProbeOutcome::LargeStreaming)) => {
                if drained_any {
                    // Flush preceding buffered messages first so Client runs
                    // `process_batch_responses()` in strict protocol order; the next
                    // iteration will enter here with `drained_any == false`.
                    break;
                }
                let (code_u8, message_len) = read_message_header(&mut server.stream).await?;
                let payload_total = (message_len as usize) - mem::size_of::<i32>();
                let want = payload_total.min(LARGE_PIPELINE_CHUNK_BYTES);
                let mut chunk = BytesMut::with_capacity(5 + want.min(16 * 1024));
                chunk.put_u8(code_u8);
                chunk.put_i32(message_len);

                let mut payload = BytesMut::with_capacity(want.min(16 * 1024));
                let body_poll = poll_fn(|cx| {
                    match server
                        .stream
                        .poll_read_available_up_to(cx, want, &mut payload)
                    {
                        Poll::Pending => Poll::Ready(Ok(None)),
                        Poll::Ready(Ok(n)) => Poll::Ready(Ok(Some(n))),
                        Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
                    }
                })
                .await;

                match body_poll {
                    Ok(None) => {
                        let state = InFlightLargeFrame {
                            code_u8,
                            remaining_payload: payload_total,
                            forwarded_bytes: 5,
                        };
                        if payload_total == 0 {
                            record_streaming(server, streaming_kind(code_u8), true, 5);
                        } else {
                            server.in_flight_large_frame = Some(state);
                        }
                    }
                    Ok(Some(0)) if payload_total > 0 => {
                        record_streaming(server, streaming_kind(code_u8), false, 0);
                        server.mark_bad("unexpected EOF after large frame header while pipelining");
                        return Ok(ServerAvailable::Closed);
                    }
                    Ok(Some(n)) => {
                        chunk.extend_from_slice(&payload);
                        let rem = payload_total - n;
                        let forwarded = 5 + n as u64;
                        if rem == 0 {
                            record_streaming(server, streaming_kind(code_u8), true, forwarded);
                        } else {
                            server.in_flight_large_frame = Some(InFlightLargeFrame {
                                code_u8,
                                remaining_payload: rem,
                                forwarded_bytes: forwarded,
                            });
                        }
                    }
                    Err(err) => {
                        record_streaming(server, streaming_kind(code_u8), false, 0);
                        server.mark_bad(&format!(
                            "server read error starting large frame while pipelining: {err}"
                        ));
                        return Err(Error::SocketError(format!(
                            "Error starting large server frame: {err:?}"
                        )));
                    }
                }

                server.stats.data_received(chunk.len());
                server.last_activity = SystemTime::now();
                return Ok(ServerAvailable::LargeChunk {
                    start_code: Some(code_u8 as char),
                    bytes: chunk,
                });
            }
            Ok(Some(ProbeOutcome::Closed)) => {
                if drained_any {
                    break;
                }
                return Ok(ServerAvailable::Closed);
            }
            Ok(Some(ProbeOutcome::InvalidLength(bad_len))) => {
                if bad_len > MAX_MESSAGE_SIZE {
                    server.mark_bad(
                        format!(
                            "Message size limit exceeded: {bad_len} bytes (max: {MAX_MESSAGE_SIZE} bytes)"
                        )
                        .as_str(),
                    );
                    return Err(MaxMessageSize);
                }
                server.mark_bad(&format!("Invalid backend message length: {bad_len}"));
                return Err(Error::ProtocolSyncError(format!(
                    "Message length is too small: {bad_len}"
                )));
            }
            Ok(Some(ProbeOutcome::Ready)) => {}
            Err(err) => {
                server.mark_bad(&format!("server read error while pipelining: {err}"));
                return Err(Error::SocketError(format!(
                    "Error probing server stream: {err:?}"
                )));
            }
        }

        server.stats.wait_reading();
        let (code_u8, message_len) = read_message_header(&mut server.stream).await?;
        let mut message = match read_message_body_reuse(
            &mut server.stream,
            &mut server.read_buf,
            code_u8,
            message_len,
        )
        .await
        {
            Ok(message) => {
                server.stats.wait_idle();
                message
            }
            Err(err) => {
                server.mark_bad(&format!("Failed to read message data: {err}"));
                return Err(err);
            }
        };

        drained_any = true;
        server.buffer.put(&message[..]);
        let code = message.get_u8() as char;
        let _len = message.get_i32();

        let should_stop =
            apply_backend_message(server, code, &mut message, &mut client_server_parameters)?;
        if should_stop || code == 'E' || server.buffer.len() >= BUFFER_FLUSH_THRESHOLD {
            break;
        }
    }

    if !drained_any {
        return Ok(ServerAvailable::WouldBlock);
    }

    Ok(ServerAvailable::Messages(take_server_buffer(server)))
}

#[cfg(test)]
mod tests {
    //! Pure-function tests for CommandComplete tag classification.
    //!
    //! The tag strings were captured empirically against PostgreSQL 16 by
    //! connecting with `psql` and inspecting the CommandComplete payload —
    //! PostgreSQL does not expose the tag list as a public contract, so these
    //! tests pin the bytes pg_doorman relies on.
    //!
    //! Note the two non-obvious cases:
    //! * `RESET ALL` is reported as `RESET\0`, not `RESET ALL\0`.
    //! * `CLOSE ALL` is reported as `CLOSE CURSOR ALL\0`, not `CLOSE ALL\0`.

    use super::{classify_command_complete, CommandCompleteEffect};

    #[test]
    fn set_tag_arms_set_cleanup() {
        assert_eq!(
            classify_command_complete(b"SET\0"),
            CommandCompleteEffect::ArmSet,
        );
    }

    #[test]
    fn reset_tag_disarms_set_cleanup() {
        // PostgreSQL emits the same `RESET\0` tag for `RESET ALL` and
        // `RESET foo.bar`; both restore GUCs to their default so either one
        // legitimately disarms pg_doorman's heuristic flag.
        assert_eq!(
            classify_command_complete(b"RESET\0"),
            CommandCompleteEffect::DisarmSet,
        );
    }

    #[test]
    fn declare_cursor_tag_arms_declare_cleanup() {
        assert_eq!(
            classify_command_complete(b"DECLARE CURSOR\0"),
            CommandCompleteEffect::ArmDeclare,
        );
    }

    #[test]
    fn close_cursor_all_tag_disarms_declare_cleanup() {
        assert_eq!(
            classify_command_complete(b"CLOSE CURSOR ALL\0"),
            CommandCompleteEffect::DisarmDeclare,
        );
    }

    #[test]
    fn close_single_cursor_tag_is_inert() {
        // Closing one named cursor is not the same as `CLOSE ALL` — other
        // cursors may still be open, so this tag must NOT disarm declare-cleanup.
        assert_eq!(
            classify_command_complete(b"CLOSE CURSOR\0"),
            CommandCompleteEffect::None,
        );
    }

    #[test]
    fn deallocate_all_tag_disarms_prepare_cleanup() {
        assert_eq!(
            classify_command_complete(b"DEALLOCATE ALL\0"),
            CommandCompleteEffect::DisarmPrepare,
        );
    }

    #[test]
    fn discard_all_tag_disarms_every_cleanup_flag() {
        assert_eq!(
            classify_command_complete(b"DISCARD ALL\0"),
            CommandCompleteEffect::DisarmAll,
        );
    }

    #[test]
    fn partial_discard_tags_are_inert() {
        // DISCARD PLANS drops the plan cache, DISCARD TEMP drops temp tables,
        // DISCARD SEQUENCES resets sequence caches. None of them revert SET
        // state or drop prepared statements, so none should influence the
        // cleanup flags on their own.
        assert_eq!(
            classify_command_complete(b"DISCARD PLANS\0"),
            CommandCompleteEffect::None,
        );
        assert_eq!(
            classify_command_complete(b"DISCARD TEMP\0"),
            CommandCompleteEffect::None,
        );
        assert_eq!(
            classify_command_complete(b"DISCARD SEQUENCES\0"),
            CommandCompleteEffect::None,
        );
    }

    #[test]
    fn regular_command_tags_are_inert() {
        // A representative sample of data-plane tags. If any of these ever
        // start influencing cleanup tracking it will be a correctness bug.
        for tag in [
            &b"SELECT 1\0"[..],
            b"INSERT 0 1\0",
            b"UPDATE 5\0",
            b"DELETE 10\0",
            b"BEGIN\0",
            b"COMMIT\0",
            b"ROLLBACK\0",
            b"UNLISTEN\0",
            b"SAVEPOINT\0",
        ] {
            assert_eq!(
                classify_command_complete(tag),
                CommandCompleteEffect::None,
                "tag {:?} should not influence cleanup",
                std::str::from_utf8(tag).unwrap_or("<non-utf8>"),
            );
        }
    }

    #[test]
    fn length_only_matches_do_not_confuse_classifier() {
        // Both DECLARE CURSOR and DEALLOCATE ALL are 15 bytes long with the
        // trailing NUL; the classifier must dispatch on content, not length.
        assert_eq!(
            classify_command_complete(b"DECLARE CURSOR\0"),
            CommandCompleteEffect::ArmDeclare,
        );
        assert_eq!(
            classify_command_complete(b"DEALLOCATE ALL\0"),
            CommandCompleteEffect::DisarmPrepare,
        );
        // Same length as DEALLOCATE ALL but unrelated content — must be inert.
        assert_eq!(
            classify_command_complete(b"MADE UP TAG 01\0"),
            CommandCompleteEffect::None,
        );
    }

    #[test]
    fn empty_or_missing_nul_is_inert() {
        assert_eq!(classify_command_complete(b""), CommandCompleteEffect::None,);
        // Without the trailing NUL the length never matches the expected one.
        assert_eq!(
            classify_command_complete(b"SET"),
            CommandCompleteEffect::None,
        );
        assert_eq!(
            classify_command_complete(b"RESET"),
            CommandCompleteEffect::None,
        );
    }
}
