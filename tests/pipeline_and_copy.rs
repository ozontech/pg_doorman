use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use bytes::{BufMut, BytesMut};
use dashmap::DashMap;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;
use tokio::time::timeout;

use pg_doorman::client::client_entrypoint;
use pg_doorman::pool::{ClientServerMap, ConnectionPool};

/// Serialize integration tests sharing global `CONFIG` / `POOLS`.
static TEST_HARNESS_LOCK: Mutex<()> = Mutex::const_new(());
static NEXT_CONN_ID: AtomicU64 = AtomicU64::new(1);

// =============================================================================
// PostgreSQL v3 Wire Helpers (Frontend & Backend)
// =============================================================================

fn fe_startup(user: &str, database: &str) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&196608_i32.to_be_bytes()); // v3.0
    body.extend_from_slice(b"user\0");
    body.extend_from_slice(user.as_bytes());
    body.push(0);
    body.extend_from_slice(b"database\0");
    body.extend_from_slice(database.as_bytes());
    body.push(0);
    body.push(0);

    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&((body.len() + 4) as i32).to_be_bytes());
    out.extend_from_slice(&body);
    out
}

fn fe_msg(code: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + payload.len());
    out.push(code);
    out.extend_from_slice(&((payload.len() + 4) as i32).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

fn fe_query(sql: &str) -> Vec<u8> {
    let mut p = sql.as_bytes().to_vec();
    p.push(0);
    fe_msg(b'Q', &p)
}

fn fe_parse(stmt_name: &str, sql: &str) -> Vec<u8> {
    let mut p = Vec::new();
    p.extend_from_slice(stmt_name.as_bytes());
    p.push(0);
    p.extend_from_slice(sql.as_bytes());
    p.push(0);
    p.extend_from_slice(&0_i16.to_be_bytes()); // 0 param OIDs
    fe_msg(b'P', &p)
}

fn fe_bind(portal: &str, stmt_name: &str) -> Vec<u8> {
    let mut p = Vec::new();
    p.extend_from_slice(portal.as_bytes());
    p.push(0);
    p.extend_from_slice(stmt_name.as_bytes());
    p.push(0);
    p.extend_from_slice(&0_i16.to_be_bytes()); // param formats
    p.extend_from_slice(&0_i16.to_be_bytes()); // param values
    p.extend_from_slice(&0_i16.to_be_bytes()); // result formats
    fe_msg(b'B', &p)
}

fn fe_describe_portal(portal: &str) -> Vec<u8> {
    let mut p = Vec::new();
    p.push(b'P');
    p.extend_from_slice(portal.as_bytes());
    p.push(0);
    fe_msg(b'D', &p)
}

fn fe_execute(portal: &str, max_rows: i32) -> Vec<u8> {
    let mut p = Vec::new();
    p.extend_from_slice(portal.as_bytes());
    p.push(0);
    p.extend_from_slice(&max_rows.to_be_bytes());
    fe_msg(b'E', &p)
}

fn fe_sync() -> Vec<u8> {
    fe_msg(b'S', &[])
}

fn fe_flush() -> Vec<u8> {
    fe_msg(b'H', &[])
}

fn fe_copy_data(data: &[u8]) -> Vec<u8> {
    fe_msg(b'd', data)
}

fn fe_copy_done() -> Vec<u8> {
    fe_msg(b'c', &[])
}

fn fe_copy_fail(reason: &str) -> Vec<u8> {
    let mut p = reason.as_bytes().to_vec();
    p.push(0);
    fe_msg(b'f', &p)
}

fn fe_terminate() -> Vec<u8> {
    fe_msg(b'X', &[])
}

fn be_msg(code: u8, payload: &[u8]) -> Vec<u8> {
    fe_msg(code, payload)
}

fn be_param_status(k: &str, v: &str) -> Vec<u8> {
    let mut p = Vec::new();
    p.extend_from_slice(k.as_bytes());
    p.push(0);
    p.extend_from_slice(v.as_bytes());
    p.push(0);
    be_msg(b'S', &p)
}

fn be_row_description_one_col(col_name: &str) -> Vec<u8> {
    let mut p = Vec::new();
    p.extend_from_slice(&1_i16.to_be_bytes());
    p.extend_from_slice(col_name.as_bytes());
    p.push(0);
    p.extend_from_slice(&0_i32.to_be_bytes()); // table oid
    p.extend_from_slice(&0_i16.to_be_bytes()); // col attr
    p.extend_from_slice(&23_i32.to_be_bytes()); // int4 oid
    p.extend_from_slice(&4_i16.to_be_bytes()); // type size
    p.extend_from_slice(&(-1_i32).to_be_bytes()); // type mod
    p.extend_from_slice(&0_i16.to_be_bytes()); // text format
    be_msg(b'T', &p)
}

fn be_data_row_one_val(val: &str) -> Vec<u8> {
    let mut p = Vec::new();
    p.extend_from_slice(&1_i16.to_be_bytes());
    p.extend_from_slice(&(val.len() as i32).to_be_bytes());
    p.extend_from_slice(val.as_bytes());
    be_msg(b'D', &p)
}

fn be_command_complete(tag: &str) -> Vec<u8> {
    let mut p = tag.as_bytes().to_vec();
    p.push(0);
    be_msg(b'C', &p)
}

fn be_error(sqlstate: &str, message: &str) -> Vec<u8> {
    let mut p = Vec::new();
    p.push(b'S');
    p.extend_from_slice(b"ERROR\0");
    p.push(b'V');
    p.extend_from_slice(b"ERROR\0");
    p.push(b'C');
    p.extend_from_slice(sqlstate.as_bytes());
    p.push(0);
    p.push(b'M');
    p.extend_from_slice(message.as_bytes());
    p.push(0);
    p.push(0);
    be_msg(b'E', &p)
}

fn be_ready_for_query(status: u8) -> Vec<u8> {
    be_msg(b'Z', &[status])
}

fn be_copy_in_response() -> Vec<u8> {
    // format=0 (text), num_cols=1, col_format=0
    be_msg(b'G', &[0, 0, 1, 0, 0])
}

fn read_cstr(buf: &[u8], offset: &mut usize) -> String {
    let start = *offset;
    let end = buf[start..]
        .iter()
        .position(|&b| b == 0)
        .map(|pos| start + pos)
        .unwrap_or(buf.len());
    *offset = (end + 1).min(buf.len());
    String::from_utf8_lossy(&buf[start..end]).to_string()
}

async fn read_be_msg(stream: &mut TcpStream) -> (u8, Vec<u8>) {
    let code = stream.read_u8().await.expect("read backend msg code");
    let len = stream.read_i32().await.expect("read backend msg len");
    assert!(len >= 4, "invalid backend msg len {len}");
    let mut body = vec![0u8; (len - 4) as usize];
    stream
        .read_exact(&mut body)
        .await
        .expect("read backend msg body");
    (code, body)
}

async fn read_be_msg_timeout(stream: &mut TcpStream, dur: Duration) -> (u8, Vec<u8>) {
    timeout(dur, read_be_msg(stream))
        .await
        .expect("timed out waiting for backend message")
}

fn parse_data_row_single(body: &[u8]) -> String {
    let len = i32::from_be_bytes([body[2], body[3], body[4], body[5]]) as usize;
    String::from_utf8_lossy(&body[6..6 + len]).to_string()
}

fn parse_error_sqlstate(body: &[u8]) -> String {
    let mut i = 0;
    while i < body.len() && body[i] != 0 {
        let field = body[i];
        i += 1;
        let val = read_cstr(body, &mut i);
        if field == b'C' {
            return val;
        }
    }
    String::new()
}

// =============================================================================
// Authentic PostgreSQL 19 Mock Backend
// =============================================================================
// Implements exact PG 19 protocol invariants:
// - postgres.c:4578 & 4839 (`ignore_till_sync`)
// - elog.c:4163 (immediate `pq_flush()` on ErrorResponse)
// - copyfromparse.c:327-335 (ignoring trailing Sync/Flush during COPY FROM STDIN)
// - postgres.c:4913 & 5048-5066 (extended Execute buffers CommandComplete until Sync/Flush)

#[derive(Clone, Copy, PartialEq, Eq)]
enum MockCopyState {
    None,
    Simple,
    Extended,
}

async fn run_mock_pg_backend(mut stream: TcpStream, copy_sink: Arc<Mutex<Vec<Vec<u8>>>>, pid: i32) {
    // Handle StartupMessage (or SSLRequest followed by StartupMessage).
    loop {
        let Ok(len) = stream.read_i32().await else {
            return;
        };
        let mut startup = vec![0u8; (len - 4) as usize];
        if stream.read_exact(&mut startup).await.is_err() {
            return;
        }
        let code = i32::from_be_bytes([startup[0], startup[1], startup[2], startup[3]]);
        if code == 80877103 {
            // SSLRequest -> decline TLS
            let _ = stream.write_all(b"N").await;
            continue;
        }
        break;
    }

    let mut hello = BytesMut::new();
    hello.put_slice(&be_msg(b'R', &0_i32.to_be_bytes())); // AuthenticationOk
    hello.put_slice(&be_param_status("application_name", ""));
    hello.put_slice(&be_param_status("client_encoding", "UTF8"));
    hello.put_slice(&be_param_status("DateStyle", "ISO, MDY"));
    hello.put_slice(&be_param_status("integer_datetimes", "on"));
    hello.put_slice(&be_param_status("server_encoding", "UTF8"));
    hello.put_slice(&be_param_status("server_version", "19.0"));
    hello.put_slice(&be_param_status("standard_conforming_strings", "on"));
    hello.put_slice(&be_param_status("TimeZone", "UTC"));
    let mut key_data = Vec::new();
    key_data.extend_from_slice(&pid.to_be_bytes());
    key_data.extend_from_slice(&42_i32.to_be_bytes());
    hello.put_slice(&be_msg(b'K', &key_data));
    hello.put_slice(&be_ready_for_query(b'I'));
    if stream.write_all(&hello).await.is_err() {
        return;
    }

    let mut prepared: HashMap<String, String> = HashMap::new();
    let mut portals: HashMap<String, String> = HashMap::new();
    let mut out_buf = BytesMut::new();
    let mut ignore_till_sync = false;
    let mut copy_state = MockCopyState::None;
    let mut copy_rows_this_cmd: usize = 0;

    loop {
        let Ok(code) = stream.read_u8().await else {
            return;
        };
        let Ok(len) = stream.read_i32().await else {
            return;
        };
        let mut payload = vec![0u8; (len - 4) as usize];
        if stream.read_exact(&mut payload).await.is_err() {
            return;
        }

        // COPY FROM STDIN sub-protocol (copyfromparse.c:286-338)
        if copy_state != MockCopyState::None {
            match code {
                b'd' => {
                    let delayed = payload.windows(16).any(|w| w == b"DELAYED_BAD_ROW\n");
                    if delayed || payload.windows(8).any(|w| w == b"BAD_ROW\n") {
                        if delayed {
                            tokio::time::sleep(Duration::from_millis(150)).await;
                        }
                        let was_simple = copy_state == MockCopyState::Simple;
                        copy_state = MockCopyState::None;
                        copy_rows_this_cmd = 0;
                        out_buf.put_slice(&be_error(
                            "22P02",
                            "invalid input syntax for type integer: \"BAD_ROW\"",
                        ));
                        if was_simple {
                            out_buf.put_slice(&be_ready_for_query(b'I'));
                        } else {
                            ignore_till_sync = true;
                        }
                        if stream.write_all(&out_buf).await.is_err() {
                            return;
                        }
                        let _ = stream.flush().await;
                        out_buf.clear();
                        continue;
                    }
                    copy_sink.lock().await.push(payload);
                    copy_rows_this_cmd += 1;
                    continue;
                }
                b'S' | b'H' => {
                    // copyfromparse.c:327-335: silently ignore trailing Sync/Flush during COPY IN
                    continue;
                }
                b'c' => {
                    let tag = format!("COPY {copy_rows_this_cmd}");
                    out_buf.put_slice(&be_command_complete(&tag));
                    let was_simple = copy_state == MockCopyState::Simple;
                    copy_state = MockCopyState::None;
                    copy_rows_this_cmd = 0;
                    if was_simple {
                        out_buf.put_slice(&be_ready_for_query(b'I'));
                        if stream.write_all(&out_buf).await.is_err() {
                            return;
                        }
                        out_buf.clear();
                    }
                    // Extended COPY IN: CommandComplete stays buffered until client sends Sync/Flush!
                    continue;
                }
                b'f' => {
                    let mut off = 0;
                    let reason = read_cstr(&payload, &mut off);
                    if reason == "delayed_backend_err" {
                        tokio::time::sleep(Duration::from_millis(150)).await;
                    }
                    let was_simple = copy_state == MockCopyState::Simple;
                    copy_state = MockCopyState::None;
                    copy_rows_this_cmd = 0;
                    out_buf.put_slice(&be_error(
                        "57014",
                        &format!("COPY from stdin failed: {reason}"),
                    ));
                    if was_simple {
                        out_buf.put_slice(&be_ready_for_query(b'I'));
                    } else {
                        ignore_till_sync = true;
                    }
                    if stream.write_all(&out_buf).await.is_err() {
                        return;
                    }
                    out_buf.clear();
                    continue;
                }
                other => {
                    copy_state = MockCopyState::None;
                    out_buf.put_slice(&be_error(
                        "08P01",
                        &format!("unexpected message type 0x{other:02X} during COPY from stdin"),
                    ));
                    ignore_till_sync = true;
                    let _ = stream.write_all(&out_buf).await;
                    out_buf.clear();
                    continue;
                }
            }
        }

        // postgres.c:4839: ignore all messages until Sync when ignore_till_sync is set
        if ignore_till_sync {
            if code == b'S' {
                ignore_till_sync = false;
                out_buf.put_slice(&be_ready_for_query(b'I'));
                if stream.write_all(&out_buf).await.is_err() {
                    return;
                }
                out_buf.clear();
            } else if code == b'X' {
                return;
            }
            continue;
        }

        match code {
            b'X' => return,
            b'Q' => {
                let mut off = 0;
                let sql = read_cstr(&payload, &mut off);
                let upper = sql.trim().to_ascii_uppercase();
                if upper.starts_with("COPY ") && upper.contains("FROM STDIN") {
                    copy_state = MockCopyState::Simple;
                    copy_rows_this_cmd = 0;
                    out_buf.put_slice(&be_copy_in_response());
                    if stream.write_all(&out_buf).await.is_err() {
                        return;
                    }
                    out_buf.clear();
                } else if upper.contains("DEALLOCATE ALL") {
                    prepared.clear();
                    out_buf.put_slice(&be_command_complete("DEALLOCATE ALL"));
                    out_buf.put_slice(&be_ready_for_query(b'I'));
                    if stream.write_all(&out_buf).await.is_err() {
                        return;
                    }
                    out_buf.clear();
                } else if upper.contains("RESET") || upper.contains("DISCARD") {
                    let tag = if upper.contains("DISCARD ALL") {
                        prepared.clear();
                        "DISCARD ALL"
                    } else {
                        "RESET"
                    };
                    out_buf.put_slice(&be_command_complete(tag));
                    out_buf.put_slice(&be_ready_for_query(b'I'));
                    if stream.write_all(&out_buf).await.is_err() {
                        return;
                    }
                    out_buf.clear();
                } else if sql.trim() == "SELECT big_12k" {
                    // Emulate PostgreSQL 19 `internal_putbytes()` (pqcomm.c:1285-1315):
                    // emit 12 KiB of DataRows and flush strictly 8192 bytes (mid-frame!)
                    // when `out_buf` reaches the 8 KiB `PqSendBuffer` threshold, leaving the
                    // remainder buffered until Sync/Flush!
                    let row_val = "A".repeat(120);
                    for _ in 0..100 {
                        out_buf.put_slice(&be_data_row_one_val(&row_val));
                    }
                    out_buf.put_slice(&be_command_complete("SELECT 100"));
                    if out_buf.len() >= 8192 {
                        let chunk = out_buf.split_to(8192);
                        if stream.write_all(&chunk).await.is_err() {
                            return;
                        }
                        let _ = stream.flush().await;
                    }
                } else if sql.trim() == "SELECT big_12k_then_err" {
                    // Emit 70 DataRows (~9.1 KiB), flush strictly 8192 bytes mid-frame,
                    // pause so recv_available() observes the partial frame and hits WouldBlock,
                    // then flush the remainder of the partial frame + ErrorResponse WITHOUT
                    // waiting for Sync (exact PostgreSQL elog.c:pq_flush() mid-scan error path).
                    let row_val = "B".repeat(120);
                    for _ in 0..70 {
                        out_buf.put_slice(&be_data_row_one_val(&row_val));
                    }
                    let chunk = out_buf.split_to(8192);
                    if stream.write_all(&chunk).await.is_err() {
                        return;
                    }
                    let _ = stream.flush().await;

                    tokio::time::sleep(Duration::from_millis(40)).await;

                    out_buf.put_slice(&be_error("22012", "division by zero after 8 KiB flush"));
                    ignore_till_sync = true;
                    if stream.write_all(&out_buf).await.is_err() {
                        return;
                    }
                    let _ = stream.flush().await;
                    out_buf.clear();
                } else if sql.trim() == "SELECT fragmented_huge_err" {
                    // Hostile/malformed backend: flush 1-byte 'E' tag first so recv_available()
                    // probes a 1-byte buffer, then send a declared length > MAX_MESSAGE_SIZE.
                    out_buf.clear();
                    if stream.write_all(b"E").await.is_err() {
                        return;
                    }
                    let _ = stream.flush().await;
                    tokio::time::sleep(Duration::from_millis(25)).await;
                    let bad_len = (256_i32 * 1024 * 1024) + 1;
                    let _ = stream.write_all(&bad_len.to_be_bytes()).await;
                    let _ = stream.flush().await;
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    return;
                } else if sql.trim() == "SELECT large_row_then_err" {
                    // Single 10 KiB DataRow exceeding `message_size_to_be_stream = 4KB`:
                    // flush 8192 bytes mid-frame, pause so `recv_available()` starts
                    // `InFlightLargeFrame` and hits `WouldBlock`, then flush the remainder + ErrorResponse.
                    let big_val = "L".repeat(10_240);
                    out_buf.put_slice(&be_data_row_one_val(&big_val));
                    let chunk = out_buf.split_to(8192);
                    if stream.write_all(&chunk).await.is_err() {
                        return;
                    }
                    let _ = stream.flush().await;
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    out_buf.put_slice(&be_error("22012", "error after large streaming row"));
                    ignore_till_sync = true;
                    if stream.write_all(&out_buf).await.is_err() {
                        return;
                    }
                    let _ = stream.flush().await;
                    out_buf.clear();
                } else if sql.trim() == "SELECT large_row_then_ok" {
                    // Single 10 KiB DataRow exceeding `message_size_to_be_stream = 4KB`:
                    // flush 8192 bytes mid-frame, leaving the remaining tail buffered until Sync!
                    let big_val = "M".repeat(10_240);
                    out_buf.put_slice(&be_data_row_one_val(&big_val));
                    out_buf.put_slice(&be_command_complete("SELECT 1"));
                    let chunk = out_buf.split_to(8192);
                    if stream.write_all(&chunk).await.is_err() {
                        return;
                    }
                    let _ = stream.flush().await;
                } else if sql.trim() == "SELECT large_row_then_eof" {
                    // Single 10 KiB DataRow exceeding `message_size_to_be_stream = 4KB`:
                    // flush 8192 bytes mid-frame so `recv_available()` forwards the header +
                    // partial payload to the client, pause 40 ms, then drop the TCP socket (EOF).
                    let big_val = "L".repeat(10_240);
                    out_buf.put_slice(&be_data_row_one_val(&big_val));
                    let chunk = out_buf.split_to(8192);
                    if stream.write_all(&chunk).await.is_err() {
                        return;
                    }
                    let _ = stream.flush().await;
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    return;
                } else if let Some(val) = sql.trim().strip_prefix("SELECT ") {
                    if val == "aaaa" {
                        out_buf.put_slice(&be_error("42703", "column \"aaaa\" does not exist"));
                    } else {
                        out_buf.put_slice(&be_row_description_one_col("?column?"));
                        out_buf.put_slice(&be_data_row_one_val(val.trim_end_matches(';')));
                        out_buf.put_slice(&be_command_complete("SELECT 1"));
                    }
                    out_buf.put_slice(&be_ready_for_query(b'I'));
                    if stream.write_all(&out_buf).await.is_err() {
                        return;
                    }
                    out_buf.clear();
                } else {
                    out_buf.put_slice(&be_command_complete("OK"));
                    out_buf.put_slice(&be_ready_for_query(b'I'));
                    if stream.write_all(&out_buf).await.is_err() {
                        return;
                    }
                    out_buf.clear();
                }
            }
            b'P' => {
                let mut off = 0;
                let stmt = read_cstr(&payload, &mut off);
                let sql = read_cstr(&payload, &mut off);
                if sql.trim() == "SELECT aaaa" {
                    // Immediate flush on error (elog.c:4163) + ignore_till_sync (postgres.c:4578)
                    out_buf.put_slice(&be_error("42703", "column \"aaaa\" does not exist"));
                    ignore_till_sync = true;
                    if stream.write_all(&out_buf).await.is_err() {
                        return;
                    }
                    out_buf.clear();
                } else if !stmt.is_empty() && prepared.contains_key(&stmt) {
                    out_buf.put_slice(&be_error(
                        "42P05",
                        &format!("prepared statement \"{stmt}\" already exists"),
                    ));
                    ignore_till_sync = true;
                    if stream.write_all(&out_buf).await.is_err() {
                        return;
                    }
                    out_buf.clear();
                } else {
                    prepared.insert(stmt, sql);
                    out_buf.put_slice(&be_msg(b'1', &[])); // ParseComplete
                }
            }
            b'B' => {
                let mut off = 0;
                let portal = read_cstr(&payload, &mut off);
                let stmt = read_cstr(&payload, &mut off);
                match prepared.get(&stmt).cloned() {
                    Some(sql) => {
                        portals.insert(portal, sql);
                        out_buf.put_slice(&be_msg(b'2', &[])); // BindComplete
                    }
                    None => {
                        out_buf.put_slice(&be_error(
                            "26000",
                            &format!("prepared statement \"{stmt}\" does not exist"),
                        ));
                        ignore_till_sync = true;
                        if stream.write_all(&out_buf).await.is_err() {
                            return;
                        }
                        out_buf.clear();
                    }
                }
            }
            b'D' => {
                let target = payload[0];
                let mut off = 1;
                let name = read_cstr(&payload, &mut off);
                let sql = if target == b'P' {
                    portals.get(&name).cloned()
                } else {
                    prepared.get(&name).cloned()
                };
                match sql {
                    Some(sql) => {
                        if target == b'S' {
                            out_buf.put_slice(&be_msg(b't', &0_i16.to_be_bytes()));
                        }
                        if sql.trim().to_ascii_uppercase().starts_with("COPY ") {
                            out_buf.put_slice(&be_msg(b'n', &[])); // NoData
                        } else {
                            out_buf.put_slice(&be_row_description_one_col("?column?"));
                        }
                    }
                    None => {
                        out_buf.put_slice(&be_error("26000", "statement or portal does not exist"));
                        ignore_till_sync = true;
                        if stream.write_all(&out_buf).await.is_err() {
                            return;
                        }
                        out_buf.clear();
                    }
                }
            }
            b'E' => {
                let mut off = 0;
                let portal = read_cstr(&payload, &mut off);
                let sql = portals.get(&portal).cloned().unwrap_or_default();
                let upper = sql.trim().to_ascii_uppercase();
                if upper.starts_with("COPY ") && upper.contains("FROM STDIN") {
                    copy_state = MockCopyState::Extended;
                    copy_rows_this_cmd = 0;
                    out_buf.put_slice(&be_copy_in_response());
                    // BeginCopyFrom flushes CopyInResponse immediately so client can send CopyData
                    if stream.write_all(&out_buf).await.is_err() {
                        return;
                    }
                    out_buf.clear();
                } else if sql.trim() == "SELECT big_12k" {
                    // Emulate PostgreSQL 19 `internal_putbytes()` (pqcomm.c:1285-1315):
                    // emit 12 KiB of DataRows and flush strictly 8192 bytes (mid-frame!)
                    // when `out_buf` reaches the 8 KiB `PqSendBuffer` threshold, leaving the
                    // remainder buffered until Sync/Flush!
                    let row_val = "A".repeat(120);
                    for _ in 0..100 {
                        out_buf.put_slice(&be_data_row_one_val(&row_val));
                    }
                    out_buf.put_slice(&be_command_complete("SELECT 100"));
                    if out_buf.len() >= 8192 {
                        let chunk = out_buf.split_to(8192);
                        if stream.write_all(&chunk).await.is_err() {
                            return;
                        }
                        let _ = stream.flush().await;
                    }
                } else if sql.trim() == "SELECT big_12k_then_err" {
                    // Emit 70 DataRows (~9.1 KiB), flush strictly 8192 bytes mid-frame,
                    // pause so recv_available() observes the partial frame and hits WouldBlock,
                    // then flush the remainder of the partial frame + ErrorResponse WITHOUT
                    // waiting for Sync (exact PostgreSQL elog.c:pq_flush() mid-scan error path).
                    let row_val = "B".repeat(120);
                    for _ in 0..70 {
                        out_buf.put_slice(&be_data_row_one_val(&row_val));
                    }
                    let chunk = out_buf.split_to(8192);
                    if stream.write_all(&chunk).await.is_err() {
                        return;
                    }
                    let _ = stream.flush().await;

                    tokio::time::sleep(Duration::from_millis(40)).await;

                    out_buf.put_slice(&be_error("22012", "division by zero after 8 KiB flush"));
                    ignore_till_sync = true;
                    if stream.write_all(&out_buf).await.is_err() {
                        return;
                    }
                    let _ = stream.flush().await;
                    out_buf.clear();
                } else if sql.trim() == "SELECT fragmented_huge_err" {
                    // Hostile/malformed backend: flush 1-byte 'E' tag first so recv_available()
                    // probes a 1-byte buffer, then send a declared length > MAX_MESSAGE_SIZE.
                    out_buf.clear();
                    if stream.write_all(b"E").await.is_err() {
                        return;
                    }
                    let _ = stream.flush().await;
                    tokio::time::sleep(Duration::from_millis(25)).await;
                    let bad_len = (256_i32 * 1024 * 1024) + 1;
                    let _ = stream.write_all(&bad_len.to_be_bytes()).await;
                    let _ = stream.flush().await;
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    return;
                } else if sql.trim() == "SELECT large_row_then_err" {
                    // Single 10 KiB DataRow exceeding `message_size_to_be_stream = 4KB`:
                    // flush 8192 bytes mid-frame, pause so `recv_available()` starts
                    // `InFlightLargeFrame` and hits `WouldBlock`, then flush the remainder + ErrorResponse.
                    let big_val = "L".repeat(10_240);
                    out_buf.put_slice(&be_data_row_one_val(&big_val));
                    let chunk = out_buf.split_to(8192);
                    if stream.write_all(&chunk).await.is_err() {
                        return;
                    }
                    let _ = stream.flush().await;
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    out_buf.put_slice(&be_error("22012", "error after large streaming row"));
                    ignore_till_sync = true;
                    if stream.write_all(&out_buf).await.is_err() {
                        return;
                    }
                    let _ = stream.flush().await;
                    out_buf.clear();
                } else if sql.trim() == "SELECT large_row_then_ok" {
                    // Single 10 KiB DataRow exceeding `message_size_to_be_stream = 4KB`:
                    // flush 8192 bytes mid-frame, leaving the remaining tail buffered until Sync!
                    let big_val = "M".repeat(10_240);
                    out_buf.put_slice(&be_data_row_one_val(&big_val));
                    out_buf.put_slice(&be_command_complete("SELECT 1"));
                    let chunk = out_buf.split_to(8192);
                    if stream.write_all(&chunk).await.is_err() {
                        return;
                    }
                    let _ = stream.flush().await;
                } else if sql.trim() == "SELECT large_row_then_eof" {
                    // Single 10 KiB DataRow exceeding `message_size_to_be_stream = 4KB`:
                    // flush 8192 bytes mid-frame so `recv_available()` forwards the header +
                    // partial payload to the client, pause 40 ms, then drop the TCP socket (EOF).
                    let big_val = "L".repeat(10_240);
                    out_buf.put_slice(&be_data_row_one_val(&big_val));
                    let chunk = out_buf.split_to(8192);
                    if stream.write_all(&chunk).await.is_err() {
                        return;
                    }
                    let _ = stream.flush().await;
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    return;
                } else if let Some(val) = sql.trim().strip_prefix("SELECT ") {
                    out_buf.put_slice(&be_data_row_one_val(val.trim_end_matches(';')));
                    out_buf.put_slice(&be_command_complete("SELECT 1"));
                } else {
                    out_buf.put_slice(&be_command_complete("OK"));
                }
            }
            b'C' => {
                let target = payload[0];
                let mut off = 1;
                let name = read_cstr(&payload, &mut off);
                if target == b'S' {
                    prepared.remove(&name);
                } else {
                    portals.remove(&name);
                }
                out_buf.put_slice(&be_msg(b'3', &[])); // CloseComplete
            }
            b'H' => {
                // Flush: flush output buffer without ReadyForQuery
                if !out_buf.is_empty() {
                    if stream.write_all(&out_buf).await.is_err() {
                        return;
                    }
                    out_buf.clear();
                }
            }
            b'S' => {
                // Sync: append ReadyForQuery and flush
                out_buf.put_slice(&be_ready_for_query(b'I'));
                if stream.write_all(&out_buf).await.is_err() {
                    return;
                }
                out_buf.clear();
            }
            _ => {}
        }
    }
}

// =============================================================================
// Proxy Harness (Real ConnectionPool + Real client_entrypoint)
// =============================================================================

struct ProxyHarness {
    proxy_addr: SocketAddr,
    copy_sink: Arc<Mutex<Vec<Vec<u8>>>>,
    _pg_task: tokio::task::JoinHandle<()>,
    _proxy_task: tokio::task::JoinHandle<()>,
}

impl ProxyHarness {
    async fn start() -> Self {
        Self::start_with_stream_threshold(None).await
    }

    async fn start_with_stream_threshold(stream_threshold: Option<&str>) -> Self {
        let copy_sink = Arc::new(Mutex::new(Vec::new()));
        let pg_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let pg_port = pg_listener.local_addr().unwrap().port();

        let sink_clone = copy_sink.clone();
        let pg_task = tokio::spawn(async move {
            let mut next_pid = 1000_i32;
            while let Ok((stream, _)) = pg_listener.accept().await {
                let _ = stream.set_nodelay(true);
                let sink = sink_clone.clone();
                let pid = next_pid;
                next_pid += 1;
                tokio::spawn(run_mock_pg_backend(stream, sink, pid));
            }
        });

        let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        let stream_line = stream_threshold
            .map(|v| format!("message_size_to_be_stream = \"{v}\"\n"))
            .unwrap_or_default();

        let cfg_toml = format!(
            r#"
[general]
host = "127.0.0.1"
port = {proxy_port}
admin_username = "admin"
admin_password = "admin"
pg_hba.content = "host all all 127.0.0.1/32 trust"
prepared_statements = true
prepared_statements_cache_size = 200
server_prepared_statements_cache_size = 200
{stream_line}
[pools.p0]
server_host = "127.0.0.1"
server_port = {pg_port}
server_database = "p0"
server_tls_mode = "disable"
pool_mode = "transaction"

[[pools.p0.users]]
username = "postgres"
server_username = "postgres"
password = ""
pool_size = 1
"#,
            proxy_port = proxy_addr.port(),
            pg_port = pg_port,
        );

        let cfg_path = std::env::temp_dir().join(format!(
            "pg_doorman_pipeline_copy_{}_{}.toml",
            std::process::id(),
            pg_port
        ));
        std::fs::write(&cfg_path, cfg_toml).unwrap();
        pg_doorman::config::parse(cfg_path.to_str().unwrap())
            .await
            .unwrap();
        let _ = std::fs::remove_file(&cfg_path);

        let client_server_map: ClientServerMap = Arc::new(DashMap::new());
        ConnectionPool::from_config(client_server_map.clone())
            .await
            .unwrap();

        let proxy_task = tokio::spawn(async move {
            while let Ok((stream, _)) = proxy_listener.accept().await {
                let _ = stream.set_nodelay(true);
                let map = client_server_map.clone();
                let cid = NEXT_CONN_ID.fetch_add(1, Ordering::Relaxed);
                tokio::spawn(async move {
                    let _ = client_entrypoint(stream, map, false, None, None, cid).await;
                });
            }
        });

        Self {
            proxy_addr,
            copy_sink,
            _pg_task: pg_task,
            _proxy_task: proxy_task,
        }
    }

    async fn connect_client(&self) -> TcpStream {
        let mut client = TcpStream::connect(self.proxy_addr).await.unwrap();
        let _ = client.set_nodelay(true);
        client
            .write_all(&fe_startup("postgres", "p0"))
            .await
            .unwrap();
        client.flush().await.unwrap();
        // Consume auth + ParameterStatus + BackendKeyData until ReadyForQuery ('Z')
        loop {
            let (code, _body) = read_be_msg_timeout(&mut client, Duration::from_secs(3)).await;
            if code == b'Z' {
                break;
            }
        }
        client
    }
}

// =============================================================================
// Integration tests for pipelined prepared statements, extended COPY IN,
// and pipeline abort (#285, #286, #287, #288, #289)
// =============================================================================

#[tokio::test]
async fn issue_285_288_pipelined_prepared_statements_reused_server() {
    let _guard = TEST_HARNESS_LOCK.lock().await;
    let harness = ProxyHarness::start().await;

    // Client 1: prepare and execute SELECT 1, then disconnect so server returns to pool
    // with DOORMAN_N cached for SELECT 1.
    {
        let mut c1 = harness.connect_client().await;
        let mut batch = Vec::new();
        batch.extend_from_slice(&fe_parse("_pg3_0", "SELECT 1"));
        batch.extend_from_slice(&fe_bind("", "_pg3_0"));
        batch.extend_from_slice(&fe_describe_portal(""));
        batch.extend_from_slice(&fe_execute("", 0));
        batch.extend_from_slice(&fe_sync());
        c1.write_all(&batch).await.unwrap();
        c1.flush().await.unwrap();

        let expected_codes = *b"12TDCZ";
        for exp in expected_codes {
            let (code, body) = read_be_msg_timeout(&mut c1, Duration::from_secs(3)).await;
            assert_eq!(code as char, exp as char);
            if code == b'D' {
                assert_eq!(parse_data_row_single(&body), "1");
            }
        }
        c1.write_all(&fe_terminate()).await.unwrap();
        c1.flush().await.unwrap();
    }

    // Give pool a moment to check the backend back in.
    tokio::time::sleep(Duration::from_millis(20)).await;

    // Client 2: reuses the SAME backend (pool_size=1), reuses statement name "_pg3_0"
    // with DIFFERENT text ("SELECT 2") followed by "_pg3_1" with ALREADY-CACHED "SELECT 1",
    // flushed via Flush ('H') inside a pipeline (repro for #285 and #288).
    let mut c2 = harness.connect_client().await;
    let mut pipeline = Vec::new();
    pipeline.extend_from_slice(&fe_parse("_pg3_0", "SELECT 2"));
    pipeline.extend_from_slice(&fe_bind("", "_pg3_0"));
    pipeline.extend_from_slice(&fe_describe_portal(""));
    pipeline.extend_from_slice(&fe_execute("", 0));
    pipeline.extend_from_slice(&fe_parse("_pg3_1", "SELECT 1"));
    pipeline.extend_from_slice(&fe_bind("", "_pg3_1"));
    pipeline.extend_from_slice(&fe_describe_portal(""));
    pipeline.extend_from_slice(&fe_execute("", 0));
    pipeline.extend_from_slice(&fe_flush());
    c2.write_all(&pipeline).await.unwrap();
    c2.flush().await.unwrap();

    // Must arrive in EXACT protocol order: ParseComplete for SELECT 1 MUST appear
    // right before the second BindComplete, NOT before SELECT 2's ParseComplete!
    let expected = *b"12TDC12TDC";
    let mut rows = Vec::new();
    let mut actual_codes = Vec::new();
    for _ in 0..expected.len() {
        let (code, body) = read_be_msg_timeout(&mut c2, Duration::from_secs(3)).await;
        actual_codes.push(code as char);
        if code == b'D' {
            rows.push(parse_data_row_single(&body));
        }
    }
    let expected_chars: Vec<char> = expected.iter().map(|&c| c as char).collect();
    assert_eq!(
        actual_codes, expected_chars,
        "pipeline response order broken"
    );
    assert_eq!(rows, vec!["2".to_string(), "1".to_string()]);

    // Close pipeline with Sync -> ReadyForQuery('I')
    c2.write_all(&fe_sync()).await.unwrap();
    c2.flush().await.unwrap();
    let (code, body) = read_be_msg_timeout(&mut c2, Duration::from_secs(3)).await;
    assert_eq!(code as char, 'Z');
    assert_eq!(body, vec![b'I']);
}

#[tokio::test]
async fn pipelined_trailing_skipped_parse_before_flush() {
    let _guard = TEST_HARNESS_LOCK.lock().await;
    let harness = ProxyHarness::start().await;

    // Warm server cache with SELECT 1
    {
        let mut c1 = harness.connect_client().await;
        let mut batch = Vec::new();
        batch.extend_from_slice(&fe_parse("s1", "SELECT 1"));
        batch.extend_from_slice(&fe_sync());
        c1.write_all(&batch).await.unwrap();
        c1.flush().await.unwrap();
        let (c, _) = read_be_msg_timeout(&mut c1, Duration::from_secs(3)).await;
        assert_eq!(c as char, '1');
        let (c, _) = read_be_msg_timeout(&mut c1, Duration::from_secs(3)).await;
        assert_eq!(c as char, 'Z');
    }
    tokio::time::sleep(Duration::from_millis(20)).await;

    // Client 2: ParseSent("SELECT 3") + Bind + Execute + trailing ParseSkipped("SELECT 1") + Flush
    let mut c2 = harness.connect_client().await;
    let mut batch = Vec::new();
    batch.extend_from_slice(&fe_parse("a", "SELECT 3"));
    batch.extend_from_slice(&fe_bind("", "a"));
    batch.extend_from_slice(&fe_execute("", 0));
    batch.extend_from_slice(&fe_parse("b", "SELECT 1")); // ParseSkipped at tail before Flush!
    batch.extend_from_slice(&fe_flush());
    c2.write_all(&batch).await.unwrap();
    c2.flush().await.unwrap();

    let expected = ['1', '2', 'D', 'C', '1'];
    let mut got = Vec::new();
    for _ in 0..expected.len() {
        let (c, _) = read_be_msg_timeout(&mut c2, Duration::from_secs(3)).await;
        got.push(c as char);
    }
    assert_eq!(got, expected);

    c2.write_all(&fe_sync()).await.unwrap();
    c2.flush().await.unwrap();
    let (c, _) = read_be_msg_timeout(&mut c2, Duration::from_secs(3)).await;
    assert_eq!(c as char, 'Z');

    // Also test a pure cached-only ParseSkipped + Flush batch on a fresh client
    let mut c3 = harness.connect_client().await;
    let mut pure_skipped = Vec::new();
    pure_skipped.extend_from_slice(&fe_parse("only_cached", "SELECT 1"));
    pure_skipped.extend_from_slice(&fe_flush());
    c3.write_all(&pure_skipped).await.unwrap();
    c3.flush().await.unwrap();
    let (c, _) = read_be_msg_timeout(&mut c3, Duration::from_secs(3)).await;
    assert_eq!(c as char, '1');
    c3.write_all(&fe_sync()).await.unwrap();
    c3.flush().await.unwrap();
    let (c, _) = read_be_msg_timeout(&mut c3, Duration::from_secs(3)).await;
    assert_eq!(c as char, 'Z');
}

#[tokio::test]
async fn issue_287_extended_copy_from_stdin_copy_done_flush_then_sync() {
    let _guard = TEST_HARNESS_LOCK.lock().await;
    let harness = ProxyHarness::start().await;

    let mut client = harness.connect_client().await;
    let mut req = Vec::new();
    req.extend_from_slice(&fe_parse("", "COPY t(i) FROM STDIN"));
    req.extend_from_slice(&fe_bind("", ""));
    req.extend_from_slice(&fe_describe_portal(""));
    req.extend_from_slice(&fe_execute("", 0));
    req.extend_from_slice(&fe_flush());
    client.write_all(&req).await.unwrap();
    client.flush().await.unwrap();

    for exp in ['1', '2', 'n', 'G'] {
        let (c, _) = read_be_msg_timeout(&mut client, Duration::from_secs(3)).await;
        assert_eq!(c as char, exp);
    }

    // Non-libpq driver sends CopyData + CopyDone + Flush (without Sync yet)
    let mut payload = Vec::new();
    payload.extend_from_slice(&fe_copy_data(b"7\n"));
    payload.extend_from_slice(&fe_copy_done());
    payload.extend_from_slice(&fe_flush());
    client.write_all(&payload).await.unwrap();
    client.flush().await.unwrap();

    let (c1, b1) = read_be_msg_timeout(&mut client, Duration::from_secs(3)).await;
    assert_eq!(c1 as char, 'C');
    assert_eq!(b1, b"COPY 1\0");

    // Finish with Sync -> ReadyForQuery('I')
    client.write_all(&fe_sync()).await.unwrap();
    client.flush().await.unwrap();
    let (c2, b2) = read_be_msg_timeout(&mut client, Duration::from_secs(3)).await;
    assert_eq!(c2 as char, 'Z');
    assert_eq!(b2, vec![b'I']);
}

#[tokio::test]
async fn issue_287_extended_copy_from_stdin_copy_done_sync() {
    let _guard = TEST_HARNESS_LOCK.lock().await;
    let harness = ProxyHarness::start().await;

    let mut client = harness.connect_client().await;

    // Run TWICE: first time ParseSent, second time ParseSkipped (cached COPY statement)!
    for round in 0..2 {
        harness.copy_sink.lock().await.clear();

        // Exact PQsendQueryParams("COPY t(i) FROM STDIN", []) wire sequence
        let mut req = Vec::new();
        req.extend_from_slice(&fe_parse("", "COPY t(i) FROM STDIN"));
        req.extend_from_slice(&fe_bind("", ""));
        req.extend_from_slice(&fe_describe_portal(""));
        req.extend_from_slice(&fe_execute("", 0));
        req.extend_from_slice(&fe_sync());
        client.write_all(&req).await.unwrap();
        client.flush().await.unwrap();

        let expected_start = ['1', '2', 'n', 'G'];
        let mut got_start = Vec::new();
        for _ in 0..expected_start.len() {
            let (c, _) = read_be_msg_timeout(&mut client, Duration::from_secs(3)).await;
            got_start.push(c as char);
        }
        assert_eq!(
            got_start, expected_start,
            "round {round}: expected CopyInResponse handshake"
        );

        // Exact PQputCopyData + PQputCopyEnd(NULL) wire sequence (fe-exec.c:2801 appends Sync!)
        let mut copy_payload = Vec::new();
        copy_payload.extend_from_slice(&fe_copy_data(b"1\n"));
        copy_payload.extend_from_slice(&fe_copy_data(b"2\n"));
        copy_payload.extend_from_slice(&fe_copy_done());
        copy_payload.extend_from_slice(&fe_sync());
        client.write_all(&copy_payload).await.unwrap();
        client.flush().await.unwrap();

        let (c1, b1) = read_be_msg_timeout(&mut client, Duration::from_secs(3)).await;
        assert_eq!(c1 as char, 'C', "round {round}: expected CommandComplete");
        assert_eq!(b1, b"COPY 2\0");

        let (c2, b2) = read_be_msg_timeout(&mut client, Duration::from_secs(3)).await;
        assert_eq!(c2 as char, 'Z', "round {round}: expected ReadyForQuery");
        assert_eq!(b2, vec![b'I']);

        let rows = harness.copy_sink.lock().await.clone();
        assert_eq!(rows, vec![b"1\n".to_vec(), b"2\n".to_vec()]);
    }
}

#[tokio::test]
async fn issue_287_extended_copy_from_stdin_copy_fail_sync() {
    let _guard = TEST_HARNESS_LOCK.lock().await;
    let harness = ProxyHarness::start().await;

    let mut client = harness.connect_client().await;
    let mut req = Vec::new();
    req.extend_from_slice(&fe_parse("", "COPY t(i) FROM STDIN"));
    req.extend_from_slice(&fe_bind("", ""));
    req.extend_from_slice(&fe_describe_portal(""));
    req.extend_from_slice(&fe_execute("", 0));
    req.extend_from_slice(&fe_sync());
    client.write_all(&req).await.unwrap();
    client.flush().await.unwrap();

    for exp in ['1', '2', 'n', 'G'] {
        let (c, _) = read_be_msg_timeout(&mut client, Duration::from_secs(3)).await;
        assert_eq!(c as char, exp);
    }

    // Client aborts COPY via PQputCopyEnd("abort") -> CopyFail + Sync
    let mut abort_payload = Vec::new();
    abort_payload.extend_from_slice(&fe_copy_data(b"bad\n"));
    abort_payload.extend_from_slice(&fe_copy_fail("client abort"));
    abort_payload.extend_from_slice(&fe_sync());
    client.write_all(&abort_payload).await.unwrap();
    client.flush().await.unwrap();

    let (c1, b1) = read_be_msg_timeout(&mut client, Duration::from_secs(3)).await;
    assert_eq!(c1 as char, 'E');
    assert_eq!(parse_error_sqlstate(&b1), "57014");

    let (c2, b2) = read_be_msg_timeout(&mut client, Duration::from_secs(3)).await;
    assert_eq!(c2 as char, 'Z');
    assert_eq!(b2, vec![b'I']);

    // Follow-up query must still work cleanly
    client.write_all(&fe_query("SELECT 42")).await.unwrap();
    client.flush().await.unwrap();
    for exp in ['T', 'D', 'C', 'Z'] {
        let (c, b) = read_be_msg_timeout(&mut client, Duration::from_secs(3)).await;
        assert_eq!(c as char, exp);
        if c == b'D' {
            assert_eq!(parse_data_row_single(&b), "42");
        }
    }
}

#[tokio::test]
async fn issue_287_simple_copy_from_stdin_regression() {
    let _guard = TEST_HARNESS_LOCK.lock().await;
    let harness = ProxyHarness::start().await;

    let mut client = harness.connect_client().await;
    client
        .write_all(&fe_query("COPY t(i) FROM STDIN"))
        .await
        .unwrap();
    client.flush().await.unwrap();

    let (c, _) = read_be_msg_timeout(&mut client, Duration::from_secs(3)).await;
    assert_eq!(c as char, 'G');

    // Simple COPY IN: CopyData + CopyDone WITHOUT Sync!
    let mut payload = Vec::new();
    payload.extend_from_slice(&fe_copy_data(b"9\n"));
    payload.extend_from_slice(&fe_copy_done());
    client.write_all(&payload).await.unwrap();
    client.flush().await.unwrap();

    let (c1, b1) = read_be_msg_timeout(&mut client, Duration::from_secs(3)).await;
    assert_eq!(c1 as char, 'C');
    assert_eq!(b1, b"COPY 1\0");

    let (c2, b2) = read_be_msg_timeout(&mut client, Duration::from_secs(3)).await;
    assert_eq!(c2 as char, 'Z');
    assert_eq!(b2, vec![b'I']);
}

#[tokio::test]
async fn issue_289_pipeline_error_without_flush_surfaces_early_and_preserves_abort() {
    let _guard = TEST_HARNESS_LOCK.lock().await;
    let harness = ProxyHarness::start().await;

    let mut client = harness.connect_client().await;

    // Exact #289 step 1: send failing extended query WITHOUT Flush or Sync and wait 100ms
    let mut q1 = Vec::new();
    q1.extend_from_slice(&fe_parse("", "SELECT aaaa"));
    q1.extend_from_slice(&fe_bind("", ""));
    q1.extend_from_slice(&fe_describe_portal(""));
    q1.extend_from_slice(&fe_execute("", 0));
    client.write_all(&q1).await.unwrap();
    client.flush().await.unwrap();

    // Direct PG flushes ErrorResponse immediately (elog.c:4163); proxy must deliver it
    // without forcing the client to send Flush/Sync first so libpq enters PQ_PIPELINE_ABORTED!
    let (code, body) = read_be_msg_timeout(&mut client, Duration::from_millis(500)).await;
    assert_eq!(code as char, 'E', "expected early ErrorResponse");
    assert_eq!(parse_error_sqlstate(&body), "42703");

    // Step 2: client queues SELECT 123 + Flush while PG is in ignore_till_sync, then Sync.
    let mut q2 = Vec::new();
    q2.extend_from_slice(&fe_parse("", "SELECT 123"));
    q2.extend_from_slice(&fe_bind("", ""));
    q2.extend_from_slice(&fe_describe_portal(""));
    q2.extend_from_slice(&fe_execute("", 0));
    q2.extend_from_slice(&fe_flush());
    q2.extend_from_slice(&fe_sync());
    client.write_all(&q2).await.unwrap();
    client.flush().await.unwrap();

    // PG discarded SELECT 123 + Flush and responds ONLY with ReadyForQuery('I') for Sync.
    let (code, body) = read_be_msg_timeout(&mut client, Duration::from_secs(3)).await;
    assert_eq!(
        code as char, 'Z',
        "must receive ReadyForQuery with no spurious ParseComplete"
    );
    assert_eq!(body, vec![b'I']);

    // Step 3: follow-up query after pipeline exit succeeds cleanly.
    client.write_all(&fe_query("SELECT 42")).await.unwrap();
    client.flush().await.unwrap();
    for exp in ['T', 'D', 'C', 'Z'] {
        let (c, b) = read_be_msg_timeout(&mut client, Duration::from_secs(3)).await;
        assert_eq!(c as char, exp);
        if c == b'D' {
            assert_eq!(parse_data_row_single(&b), "42");
        }
    }
}

#[tokio::test]
async fn issue_289_pipeline_error_with_flush_then_cached_query_flush_and_sync() {
    let _guard = TEST_HARNESS_LOCK.lock().await;
    let harness = ProxyHarness::start().await;

    // Warm server cache with SELECT 1
    {
        let mut c1 = harness.connect_client().await;
        let mut batch = Vec::new();
        batch.extend_from_slice(&fe_parse("s1", "SELECT 1"));
        batch.extend_from_slice(&fe_sync());
        c1.write_all(&batch).await.unwrap();
        c1.flush().await.unwrap();
        let (c, _) = read_be_msg_timeout(&mut c1, Duration::from_secs(3)).await;
        assert_eq!(c as char, '1');
        let (c, _) = read_be_msg_timeout(&mut c1, Duration::from_secs(3)).await;
        assert_eq!(c as char, 'Z');
    }
    tokio::time::sleep(Duration::from_millis(20)).await;

    let mut client = harness.connect_client().await;

    // Batch 1: failing query + Flush -> ErrorResponse, PG enters ignore_till_sync
    let mut b1 = Vec::new();
    b1.extend_from_slice(&fe_parse("", "SELECT aaaa"));
    b1.extend_from_slice(&fe_bind("", ""));
    b1.extend_from_slice(&fe_describe_portal(""));
    b1.extend_from_slice(&fe_execute("", 0));
    b1.extend_from_slice(&fe_flush());
    client.write_all(&b1).await.unwrap();
    client.flush().await.unwrap();

    let (code, body) = read_be_msg_timeout(&mut client, Duration::from_secs(3)).await;
    assert_eq!(code as char, 'E');
    assert_eq!(parse_error_sqlstate(&body), "42703");

    // Batch 2: cached query ("SELECT 1") + Flush while in ignore_till_sync ->
    // MUST NOT hang waiting for server responses AND MUST NOT emit synthetic ParseComplete!
    let mut b2 = Vec::new();
    b2.extend_from_slice(&fe_parse("s1", "SELECT 1"));
    b2.extend_from_slice(&fe_bind("", "s1"));
    b2.extend_from_slice(&fe_describe_portal(""));
    b2.extend_from_slice(&fe_execute("", 0));
    b2.extend_from_slice(&fe_flush());
    b2.extend_from_slice(&fe_sync());
    client.write_all(&b2).await.unwrap();
    client.flush().await.unwrap();

    let (code, body) = read_be_msg_timeout(&mut client, Duration::from_secs(3)).await;
    assert_eq!(
        code as char, 'Z',
        "must not inject synthetic ParseComplete during ignore_till_sync"
    );
    assert_eq!(body, vec![b'I']);

    // Subsequent query succeeds
    client.write_all(&fe_query("SELECT 42")).await.unwrap();
    client.flush().await.unwrap();
    for exp in ['T', 'D', 'C', 'Z'] {
        let (c, b) = read_be_msg_timeout(&mut client, Duration::from_secs(3)).await;
        assert_eq!(c as char, exp);
        if c == b'D' {
            assert_eq!(parse_data_row_single(&b), "42");
        }
    }
}

#[tokio::test]
async fn pg_8kib_mid_frame_flush_during_in_flight_pipeline_does_not_deadlock() {
    let _guard = TEST_HARNESS_LOCK.lock().await;
    let harness = ProxyHarness::start().await;

    let mut client = harness.connect_client().await;

    // Send a pipelined query returning 12 KiB of DataRows WITHOUT Flush or Sync.
    // After 2 ms proxy flushes to PG; mock PG flushes exactly 8192 bytes ending
    // mid-DataRow (matching PG 19 pqcomm.c:1285-1315) and buffers the rest until Sync.
    let mut req = Vec::new();
    req.extend_from_slice(&fe_parse("", "SELECT big_12k"));
    req.extend_from_slice(&fe_bind("", ""));
    req.extend_from_slice(&fe_describe_portal(""));
    req.extend_from_slice(&fe_execute("", 0));
    client.write_all(&req).await.unwrap();
    client.flush().await.unwrap();

    // Pause long enough for early flush + PG's 8192-byte mid-frame flush to hit recv_available().
    tokio::time::sleep(Duration::from_millis(30)).await;

    // Now send Sync: proxy MUST NOT be deadlocked in recv_available() and MUST deliver
    // all 100 DataRows + CommandComplete + ReadyForQuery in intact framing!
    client.write_all(&fe_sync()).await.unwrap();
    client.flush().await.unwrap();

    let (c, _) = read_be_msg_timeout(&mut client, Duration::from_secs(3)).await;
    assert_eq!(c as char, '1');
    let (c, _) = read_be_msg_timeout(&mut client, Duration::from_secs(3)).await;
    assert_eq!(c as char, '2');
    let (c, _) = read_be_msg_timeout(&mut client, Duration::from_secs(3)).await;
    assert_eq!(c as char, 'T');

    let mut row_count = 0usize;
    loop {
        let (c, b) = read_be_msg_timeout(&mut client, Duration::from_secs(3)).await;
        match c as char {
            'D' => {
                assert_eq!(parse_data_row_single(&b).len(), 120);
                row_count += 1;
            }
            'C' => {
                assert_eq!(b, b"SELECT 100\0");
                break;
            }
            other => panic!("unexpected backend msg '{other}' during 12 KiB pipeline"),
        }
    }
    assert_eq!(row_count, 100);

    let (c, b) = read_be_msg_timeout(&mut client, Duration::from_secs(3)).await;
    assert_eq!(c as char, 'Z');
    assert_eq!(b, vec![b'I']);
}

#[tokio::test]
async fn second_pipelined_query_flushes_early_after_valid_first_query() {
    let _guard = TEST_HARNESS_LOCK.lock().await;
    let harness = ProxyHarness::start().await;

    let mut client = harness.connect_client().await;

    // Query 1: valid, <8 KiB, no Flush/Sync -> triggers 2 ms early flush and sets has_in_flight_extended.
    let mut q1 = Vec::new();
    q1.extend_from_slice(&fe_parse("", "SELECT 1"));
    q1.extend_from_slice(&fe_bind("", ""));
    q1.extend_from_slice(&fe_describe_portal(""));
    q1.extend_from_slice(&fe_execute("", 0));
    client.write_all(&q1).await.unwrap();
    client.flush().await.unwrap();

    tokio::time::sleep(Duration::from_millis(20)).await;

    // Query 2: failing, no Flush/Sync -> MUST also flush after 2 ms and surface ErrorResponse early!
    let mut q2 = Vec::new();
    q2.extend_from_slice(&fe_parse("", "SELECT aaaa"));
    q2.extend_from_slice(&fe_bind("", ""));
    q2.extend_from_slice(&fe_describe_portal(""));
    q2.extend_from_slice(&fe_execute("", 0));
    client.write_all(&q2).await.unwrap();
    client.flush().await.unwrap();

    // PG flushes buffered Q1 responses followed by Q2's ErrorResponse ('E') before Sync!
    let mut got_error = false;
    for _ in 0..8 {
        let (c, b) = read_be_msg_timeout(&mut client, Duration::from_millis(500)).await;
        if c == b'E' {
            assert_eq!(parse_error_sqlstate(&b), "42703");
            got_error = true;
            break;
        }
    }
    assert!(
        got_error,
        "expected early ErrorResponse for second pipelined query"
    );

    // Finish pipeline with Sync -> ReadyForQuery('I')
    client.write_all(&fe_sync()).await.unwrap();
    client.flush().await.unwrap();
    let (c, b) = read_be_msg_timeout(&mut client, Duration::from_secs(3)).await;
    assert_eq!(c as char, 'Z');
    assert_eq!(b, vec![b'I']);
}

#[tokio::test]
async fn bind_missing_on_server_during_in_flight_pipeline_preserves_q1_results() {
    let _guard = TEST_HARNESS_LOCK.lock().await;
    let harness = ProxyHarness::start().await;

    let mut client = harness.connect_client().await;

    // Step 1: prepare named statement "cached_s" in client cache (also goes to server #1),
    // then force server reset via DEALLOCATE ALL on a simple query? No, DEALLOCATE is
    // intercepted for client cache — use DISCARD ALL so the server drops prepared statements
    // while the client keeps "cached_s" in its per-client cache!
    let mut prep = Vec::new();
    prep.extend_from_slice(&fe_parse("cached_s", "SELECT 77"));
    prep.extend_from_slice(&fe_sync());
    client.write_all(&prep).await.unwrap();
    client.flush().await.unwrap();
    let (c, _) = read_be_msg_timeout(&mut client, Duration::from_secs(3)).await;
    assert_eq!(c as char, '1');
    let (c, _) = read_be_msg_timeout(&mut client, Duration::from_secs(3)).await;
    assert_eq!(c as char, 'Z');

    // Clear server's prepared cache via DISCARD ALL (client still retains "cached_s" in its cache).
    client.write_all(&fe_query("DISCARD ALL")).await.unwrap();
    client.flush().await.unwrap();
    let (c, _) = read_be_msg_timeout(&mut client, Duration::from_secs(3)).await;
    assert_eq!(c as char, 'C');
    let (c, _) = read_be_msg_timeout(&mut client, Duration::from_secs(3)).await;
    assert_eq!(c as char, 'Z');

    // Step 2: start a pipeline with Q1 (no Flush/Sync) and pause >2 ms so has_in_flight_extended=true.
    let mut q1 = Vec::new();
    q1.extend_from_slice(&fe_parse("", "SELECT 11"));
    q1.extend_from_slice(&fe_bind("", ""));
    q1.extend_from_slice(&fe_describe_portal(""));
    q1.extend_from_slice(&fe_execute("", 0));
    client.write_all(&q1).await.unwrap();
    client.flush().await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;

    // Step 3: send Bind + DescribePortal + Execute for "cached_s" (missing on server!) + Sync.
    // Proxy must inject Parse into buffer (NOT Parse+Sync+sink) and suppress its ParseComplete!
    let mut q2 = Vec::new();
    q2.extend_from_slice(&fe_bind("", "cached_s"));
    q2.extend_from_slice(&fe_describe_portal(""));
    q2.extend_from_slice(&fe_execute("", 0));
    q2.extend_from_slice(&fe_sync());
    client.write_all(&q2).await.unwrap();
    client.flush().await.unwrap();

    // Expected exact sequence:
    //   Q1: '1', '2', 'T', 'D'("11"), 'C'
    //   Q2: '2', 'T', 'D'("77"), 'C'  (NO spurious '1' from proxy-injected Parse!)
    //   Sync: 'Z'('I')
    let expected = ['1', '2', 'T', 'D', 'C', '2', 'T', 'D', 'C', 'Z'];
    let mut got_codes = Vec::new();
    let mut got_rows = Vec::new();
    for _ in 0..expected.len() {
        let (c, b) = read_be_msg_timeout(&mut client, Duration::from_secs(3)).await;
        got_codes.push(c as char);
        if c == b'D' {
            got_rows.push(parse_data_row_single(&b));
        }
    }
    assert_eq!(got_codes, expected);
    assert_eq!(got_rows, vec!["11".to_string(), "77".to_string()]);
}

#[tokio::test]
async fn pg_8kib_mid_frame_flush_then_delayed_error_surfaces_without_sync() {
    let _guard = TEST_HARNESS_LOCK.lock().await;
    let harness = ProxyHarness::start().await;

    let mut client = harness.connect_client().await;

    // Unsynchronized query emits 8192 bytes ending mid-DataRow, pauses 40 ms, and then
    // emits the remainder + ErrorResponse("22012") without waiting for client Sync.
    let mut req = Vec::new();
    req.extend_from_slice(&fe_parse("", "SELECT big_12k_then_err"));
    req.extend_from_slice(&fe_bind("", ""));
    req.extend_from_slice(&fe_describe_portal(""));
    req.extend_from_slice(&fe_execute("", 0));
    client.write_all(&req).await.unwrap();
    client.flush().await.unwrap();

    // Client waits for early ErrorResponse BEFORE sending Sync — must NOT deadlock!
    assert_eq!(
        read_be_msg_timeout(&mut client, Duration::from_secs(2))
            .await
            .0 as char,
        '1'
    );
    assert_eq!(
        read_be_msg_timeout(&mut client, Duration::from_secs(2))
            .await
            .0 as char,
        '2'
    );
    assert_eq!(
        read_be_msg_timeout(&mut client, Duration::from_secs(2))
            .await
            .0 as char,
        'T'
    );

    let mut rows = 0usize;
    loop {
        let (code, body) = read_be_msg_timeout(&mut client, Duration::from_secs(2)).await;
        match code as char {
            'D' => {
                assert_eq!(parse_data_row_single(&body).len(), 120);
                rows += 1;
            }
            'E' => {
                assert_eq!(parse_error_sqlstate(&body), "22012");
                break;
            }
            other => panic!("unexpected frame '{other}' waiting for post-8KiB ErrorResponse"),
        }
    }
    assert_eq!(rows, 70);

    // Send Sync to exit aborted pipeline and verify subsequent query succeeds.
    client.write_all(&fe_sync()).await.unwrap();
    client.flush().await.unwrap();
    let (c, b) = read_be_msg_timeout(&mut client, Duration::from_secs(2)).await;
    assert_eq!(c as char, 'Z');
    assert_eq!(b, vec![b'I']);

    client.write_all(&fe_query("SELECT 42")).await.unwrap();
    client.flush().await.unwrap();
    for exp in ['T', 'D', 'C', 'Z'] {
        let (c, _) = read_be_msg_timeout(&mut client, Duration::from_secs(2)).await;
        assert_eq!(c as char, exp);
    }
}

#[tokio::test]
async fn extended_copy_fail_waits_for_error_before_sync_past_100ms_threshold() {
    let _guard = TEST_HARNESS_LOCK.lock().await;
    let harness = ProxyHarness::start().await;

    let mut client = harness.connect_client().await;

    // Round 1: immediate backend ErrorResponse, client waits >150 ms before reading/sending Sync.
    for reason in ["immediate_abort", "delayed_backend_err"] {
        let mut req = Vec::new();
        req.extend_from_slice(&fe_parse("", "COPY t(i) FROM STDIN"));
        req.extend_from_slice(&fe_bind("", ""));
        req.extend_from_slice(&fe_describe_portal(""));
        req.extend_from_slice(&fe_execute("", 0));
        req.extend_from_slice(&fe_sync());
        client.write_all(&req).await.unwrap();
        client.flush().await.unwrap();

        for exp in ['1', '2', 'n', 'G'] {
            let (c, _) = read_be_msg_timeout(&mut client, Duration::from_secs(2)).await;
            assert_eq!(c as char, exp);
        }

        // Send CopyData + CopyFail WITHOUT Sync!
        let mut abort_only = Vec::new();
        abort_only.extend_from_slice(&fe_copy_data(b"bad\n"));
        abort_only.extend_from_slice(&fe_copy_fail(reason));
        client.write_all(&abort_only).await.unwrap();
        client.flush().await.unwrap();

        if reason == "immediate_abort" {
            // Sleep >100 ms before reading so wait_for_next_message crosses the 100 ms mark.
            tokio::time::sleep(Duration::from_millis(160)).await;
        }

        // Must receive the real 57014 ErrorResponse, NOT a synthetic 08006 disconnect!
        let (c1, b1) = read_be_msg_timeout(&mut client, Duration::from_secs(2)).await;
        assert_eq!(c1 as char, 'E');
        assert_eq!(parse_error_sqlstate(&b1), "57014", "reason={reason}");

        // Now send Sync to drain ReadyForQuery('I')
        client.write_all(&fe_sync()).await.unwrap();
        client.flush().await.unwrap();
        let (c2, b2) = read_be_msg_timeout(&mut client, Duration::from_secs(2)).await;
        assert_eq!(c2 as char, 'Z');
        assert_eq!(b2, vec![b'I']);
    }

    // Follow-up query must succeed cleanly.
    client.write_all(&fe_query("SELECT 42")).await.unwrap();
    client.flush().await.unwrap();
    for exp in ['T', 'D', 'C', 'Z'] {
        let (c, _) = read_be_msg_timeout(&mut client, Duration::from_secs(2)).await;
        assert_eq!(c as char, exp);
    }
}

#[tokio::test]
async fn fragmented_oversized_error_response_rejected_without_oom() {
    let _guard = TEST_HARNESS_LOCK.lock().await;
    let harness = ProxyHarness::start().await;

    let mut client = harness.connect_client().await;

    let mut req = Vec::new();
    req.extend_from_slice(&fe_parse("", "SELECT fragmented_huge_err"));
    req.extend_from_slice(&fe_bind("", ""));
    req.extend_from_slice(&fe_describe_portal(""));
    req.extend_from_slice(&fe_execute("", 0));
    client.write_all(&req).await.unwrap();
    client.flush().await.unwrap();

    // Proxy must reject the oversized fragmented ErrorResponse with terminal ErrorResponse or EOF
    // within 2 seconds without attempting a 256 MiB+ allocation.
    let mut saw_disconnect_or_err = false;
    for _ in 0..8 {
        let mut hdr = [0u8; 5];
        match timeout(Duration::from_secs(2), client.read_exact(&mut hdr)).await {
            Ok(Err(_)) => {
                saw_disconnect_or_err = true;
                break;
            }
            Ok(Ok(_)) => {
                let code = hdr[0];
                let len = i32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]);
                assert!(
                    (4..=65536).contains(&len),
                    "proxy forwarded unvalidated length {len}"
                );
                let mut body = vec![0u8; (len - 4) as usize];
                client.read_exact(&mut body).await.unwrap();
                if code == b'E' {
                    saw_disconnect_or_err = true;
                    break;
                }
            }
            Err(_) => panic!("timed out waiting for proxy rejection of oversized ErrorResponse"),
        }
    }
    assert!(saw_disconnect_or_err);
}

#[tokio::test]
async fn large_streaming_row_mid_frame_then_error_and_sync_resume() {
    let _guard = TEST_HARNESS_LOCK.lock().await;
    let harness = ProxyHarness::start_with_stream_threshold(Some("4KB")).await;

    let mut client = harness.connect_client().await;

    // Part 1: 10 KiB DataRow (> 4 KiB streaming threshold) flushes 8 KiB mid-frame,
    // pauses 40 ms, then flushes the remainder + ErrorResponse without waiting for Sync.
    let mut req1 = Vec::new();
    req1.extend_from_slice(&fe_parse("", "SELECT large_row_then_err"));
    req1.extend_from_slice(&fe_bind("", ""));
    req1.extend_from_slice(&fe_describe_portal(""));
    req1.extend_from_slice(&fe_execute("", 0));
    client.write_all(&req1).await.unwrap();
    client.flush().await.unwrap();

    for exp in ['1', '2', 'T'] {
        let (c, _) = read_be_msg_timeout(&mut client, Duration::from_secs(2)).await;
        assert_eq!(c as char, exp);
    }
    let (cd, bd) = read_be_msg_timeout(&mut client, Duration::from_secs(2)).await;
    assert_eq!(cd as char, 'D');
    assert_eq!(parse_data_row_single(&bd), "L".repeat(10_240));

    let (ce, be) = read_be_msg_timeout(&mut client, Duration::from_secs(2)).await;
    assert_eq!(ce as char, 'E');
    assert_eq!(parse_error_sqlstate(&be), "22012");

    client.write_all(&fe_sync()).await.unwrap();
    client.flush().await.unwrap();
    let (cz, bz) = read_be_msg_timeout(&mut client, Duration::from_secs(2)).await;
    assert_eq!(cz as char, 'Z');
    assert_eq!(bz, vec![b'I']);

    // Part 2: 10 KiB DataRow (> 4 KiB) flushes 8 KiB mid-frame and waits for Sync;
    // when client sends Sync after 40 ms, `recv()` seamlessly finishes the remaining tail!
    let mut req2 = Vec::new();
    req2.extend_from_slice(&fe_parse("", "SELECT large_row_then_ok"));
    req2.extend_from_slice(&fe_bind("", ""));
    req2.extend_from_slice(&fe_describe_portal(""));
    req2.extend_from_slice(&fe_execute("", 0));
    client.write_all(&req2).await.unwrap();
    client.flush().await.unwrap();

    tokio::time::sleep(Duration::from_millis(40)).await;
    client.write_all(&fe_sync()).await.unwrap();
    client.flush().await.unwrap();

    for exp in ['1', '2', 'T'] {
        let (c, _) = read_be_msg_timeout(&mut client, Duration::from_secs(2)).await;
        assert_eq!(c as char, exp);
    }
    let (cd2, bd2) = read_be_msg_timeout(&mut client, Duration::from_secs(2)).await;
    assert_eq!(cd2 as char, 'D');
    assert_eq!(parse_data_row_single(&bd2), "M".repeat(10_240));

    let (cc, bc) = read_be_msg_timeout(&mut client, Duration::from_secs(2)).await;
    assert_eq!(cc as char, 'C');
    assert_eq!(bc, b"SELECT 1\0");

    let (cz2, bz2) = read_be_msg_timeout(&mut client, Duration::from_secs(2)).await;
    assert_eq!(cz2 as char, 'Z');
    assert_eq!(bz2, vec![b'I']);
}

#[tokio::test]
async fn large_streaming_row_backend_eof_closes_client_without_corrupting_payload() {
    let _guard = TEST_HARNESS_LOCK.lock().await;
    let harness = ProxyHarness::start_with_stream_threshold(Some("4KB")).await;

    let mut client = harness.connect_client().await;

    let mut req = Vec::new();
    req.extend_from_slice(&fe_parse("", "SELECT large_row_then_eof"));
    req.extend_from_slice(&fe_bind("", ""));
    req.extend_from_slice(&fe_describe_portal(""));
    req.extend_from_slice(&fe_execute("", 0));
    client.write_all(&req).await.unwrap();
    client.flush().await.unwrap();

    for exp in ['1', '2', 'T'] {
        let (c, _) = read_be_msg_timeout(&mut client, Duration::from_secs(2)).await;
        assert_eq!(c as char, exp);
    }

    // Read the 5-byte DataRow header (`D` + declared length) followed by all bytes until EOF.
    let mut hdr = [0u8; 5];
    timeout(Duration::from_secs(2), client.read_exact(&mut hdr))
        .await
        .expect("timed out reading DataRow header")
        .expect("read DataRow header");
    assert_eq!(hdr[0], b'D');
    let declared_len = i32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
    assert!(declared_len > 10_240);

    let mut remaining = Vec::new();
    timeout(Duration::from_secs(2), client.read_to_end(&mut remaining))
        .await
        .expect("timed out waiting for client EOF after mid-frame backend EOF")
        .expect("read_to_end after mid-frame backend EOF");

    // Must be cleanly truncated (< declared_len - 4) with ZERO synthetic ErrorResponse
    // ('E' / "08006") bytes spliced inside the DataRow payload!
    assert!(
        remaining.len() < declared_len - 4,
        "expected truncated DataRow on backend EOF, got {} of {} bytes",
        remaining.len(),
        declared_len - 4
    );
    assert!(remaining.len() > 6, "expected partial DataRow payload");
    assert_eq!(&remaining[0..2], &[0, 1], "1 column expected");
    assert!(
        remaining[6..].iter().all(|&b| b == b'L'),
        "synthetic ErrorResponse or non-payload bytes were injected into truncated DataRow!"
    );

    // Dead backend must have been evicted; a fresh client connection succeeds cleanly.
    let mut client2 = harness.connect_client().await;
    client2.write_all(&fe_query("SELECT 42")).await.unwrap();
    client2.flush().await.unwrap();
    for exp in ['T', 'D', 'C', 'Z'] {
        let (c, _) = read_be_msg_timeout(&mut client2, Duration::from_secs(2)).await;
        assert_eq!(c as char, exp);
    }
}

#[tokio::test]
async fn extended_copy_in_mid_stream_backend_error_before_copy_done_past_100ms() {
    let _guard = TEST_HARNESS_LOCK.lock().await;
    let harness = ProxyHarness::start().await;

    let mut client = harness.connect_client().await;

    for bad_marker in [&b"BAD_ROW\n"[..], &b"DELAYED_BAD_ROW\n"[..]] {
        let mut req = Vec::new();
        req.extend_from_slice(&fe_parse("", "COPY t(i) FROM STDIN"));
        req.extend_from_slice(&fe_bind("", ""));
        req.extend_from_slice(&fe_describe_portal(""));
        req.extend_from_slice(&fe_execute("", 0));
        req.extend_from_slice(&fe_sync());
        client.write_all(&req).await.unwrap();
        client.flush().await.unwrap();

        for exp in ['1', '2', 'n', 'G'] {
            let (c, _) = read_be_msg_timeout(&mut client, Duration::from_secs(2)).await;
            assert_eq!(c as char, exp);
        }

        // Send > 8 KiB of CopyData plus a malformed row WITHOUT CopyDone/Sync:
        // Round 1 (`BAD_ROW\n`): backend errors immediately, client sleeps 160 ms before reading.
        // Round 2 (`DELAYED_BAD_ROW\n`): backend sleeps 150 ms while `CopyMode::Extended` is active.
        let mut stream_data = Vec::new();
        for _ in 0..90 {
            stream_data.extend_from_slice(&fe_copy_data(&[b'1'; 100]));
        }
        stream_data.extend_from_slice(&fe_copy_data(bad_marker));
        client.write_all(&stream_data).await.unwrap();
        client.flush().await.unwrap();

        if bad_marker == b"BAD_ROW\n" {
            tokio::time::sleep(Duration::from_millis(160)).await;
        }

        // Must receive PostgreSQL's real 22P02 ErrorResponse, NOT a synthetic 08006 disconnect!
        let (ce, be) = read_be_msg_timeout(&mut client, Duration::from_secs(2)).await;
        assert_eq!(ce as char, 'E');
        assert_eq!(parse_error_sqlstate(&be), "22P02");

        // Trailing CopyData + CopyDone + Sync sent while PG is in `ignore_till_sync` must be
        // absorbed cleanly and yield ReadyForQuery('I') without disconnecting the client.
        let mut finish = Vec::new();
        finish.extend_from_slice(&fe_copy_data(b"999\n"));
        finish.extend_from_slice(&fe_copy_done());
        finish.extend_from_slice(&fe_sync());
        client.write_all(&finish).await.unwrap();
        client.flush().await.unwrap();

        let (cz, bz) = read_be_msg_timeout(&mut client, Duration::from_secs(2)).await;
        assert_eq!(cz as char, 'Z');
        assert_eq!(bz, vec![b'I']);
    }

    // Follow-up query on the same client session succeeds cleanly.
    client.write_all(&fe_query("SELECT 42")).await.unwrap();
    client.flush().await.unwrap();
    for exp in ['T', 'D', 'C', 'Z'] {
        let (c, b) = read_be_msg_timeout(&mut client, Duration::from_secs(2)).await;
        assert_eq!(c as char, exp);
        if c == b'D' {
            assert_eq!(parse_data_row_single(&b), "42");
        }
    }
}
