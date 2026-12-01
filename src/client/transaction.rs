use bytes::{BufMut, BytesMut};
use log::{debug, error, info, warn};
use std::future::{poll_fn, Future};
use std::ops::DerefMut;
use std::sync::atomic::Ordering;
use std::task::Poll;
use std::time::Duration;

use crate::utils::clock::now;

use crate::admin::handle_admin;
use crate::app::server::{
    CLIENTS_IN_TRANSACTIONS, MIGRATION_IN_PROGRESS, MIGRATION_TX, SHUTDOWN_IN_PROGRESS,
};
use crate::client::batch_handling::PARSE_COMPLETE_MSG;
use crate::client::core::{BatchOperation, Client, PreparedStatementKey};
use crate::client::util::{is_standalone_begin, QUERY_DEALLOCATE};
use crate::errors::Error;
use crate::messages::{
    deallocate_response, ends_with_idle_ready_for_query, error_response, error_response_terminal,
    has_error_response, insert_close_complete_after_last_close_complete, read_message_reuse,
    write_all_flush,
};
use crate::pool::CANCELED_PIDS;
use crate::server::protocol_io::ServerAvailable;
use crate::server::Server;
use crate::utils::buffering_writer::BufferingWriter;
use crate::utils::debug_messages::{log_client_to_server, log_server_to_client};
use crate::web::metrics::{POOLER_CHECK_QUERY_BACKEND_TOTAL, POOLER_CHECK_QUERY_CACHE_TOTAL};
use tokio::io::AsyncBufReadExt;

// =============================================================================
// PostgreSQL Extended Query Protocol - Documentation
// =============================================================================
//
// This module handles the PostgreSQL Extended Query Protocol, which allows
// clients to send multiple messages in a batch before requesting results.
//
// ## Protocol Message Types (Client → Server)
//
// | Code | Message      | Description                                      |
// |------|--------------|--------------------------------------------------|
// | 'P'  | Parse        | Prepare a statement (with optional name)         |
// | 'B'  | Bind         | Bind parameters to a prepared statement          |
// | 'E'  | Execute      | Execute a bound portal                           |
// | 'D'  | Describe     | Request description of statement or portal       |
// | 'C'  | Close        | Close a prepared statement or portal             |
// | 'S'  | Sync         | Synchronization point, requests results          |
// | 'H'  | Flush        | Request server to flush output (async mode)      |
// | 'Q'  | Query        | Simple query (not extended protocol)             |
// | 'F'  | FunctionCall | Fastpath function call                           |
// | 'X'  | Terminate    | Close connection                                 |
//
// ## Protocol Message Types (Server → Client)
//
// | Code | Message              | Description                              |
// |------|----------------------|------------------------------------------|
// | '1'  | ParseComplete        | Statement was parsed successfully        |
// | '2'  | BindComplete         | Parameters were bound successfully       |
// | 'T'  | RowDescription       | Description of result columns            |
// | 'D'  | DataRow              | A row of query results                   |
// | 'C'  | CommandComplete      | Command finished (with row count)        |
// | 't'  | ParameterDescription | Description of statement parameters      |
// | 'n'  | NoData               | Statement returns no data                |
// | '3'  | CloseComplete        | Statement/portal was closed              |
// | 'Z'  | ReadyForQuery        | Server ready for next query              |
// | 'V'  | FunctionCallResponse | Fastpath function result                 |
// | 'E'  | ErrorResponse        | An error occurred                        |
//
// ## Basic Extended Query Flow
//
// ```text
// Client                      Proxy                      Server
//   │                           │                           │
//   │──── Parse (P) ───────────>│                           │
//   │──── Bind (B) ────────────>│                           │
//   │──── Execute (E) ─────────>│                           │
//   │──── Sync (S) ────────────>│──── P,B,E,S ────────────>│
//   │                           │                           │
//   │                           │<─── ParseComplete (1) ────│
//   │                           │<─── BindComplete (2) ─────│
//   │                           │<─── DataRow... (D) ───────│
//   │                           │<─── CommandComplete (C) ──│
//   │<──── Response ────────────│<─── ReadyForQuery (Z) ────│
// ```
//
// ## Prepared Statement Caching
//
// pg_doorman caches prepared statements to avoid re-parsing identical queries.
// When a Parse message arrives:
//
// 1. If statement is NOT in cache → send Parse to server, cache it
// 2. If statement IS in cache AND server has it → skip Parse, inject ParseComplete
// 3. If statement IS in cache BUT server doesn't have it → send Parse to server
//
// ## Batch Processing with Cached Statements
//
// When some Parse messages are skipped (cached), we must inject ParseComplete
// responses in the correct order. Example:
//
// ```text
// Client sends:              Server receives:         Server responds:
// ┌─────────────────┐        ┌─────────────────┐      ┌─────────────────┐
// │ Parse "stmt1"   │──┐     │                 │      │                 │
// │ (cached,skip)   │  │     │                 │      │                 │
// ├─────────────────┤  │     ├─────────────────┤      ├─────────────────┤
// │ Parse "stmt2"   │──┼────>│ Parse "stmt2"   │─────>│ ParseComplete   │
// │ (new, send)     │  │     │                 │      │                 │
// ├─────────────────┤  │     ├─────────────────┤      ├─────────────────┤
// │ Bind to "stmt1" │──┼────>│ Bind to "stmt1" │─────>│ BindComplete    │
// ├─────────────────┤  │     ├─────────────────┤      ├─────────────────┤
// │ Sync            │──┘────>│ Sync            │─────>│ ReadyForQuery   │
// └─────────────────┘        └─────────────────┘      └─────────────────┘
//
// Proxy must reorder response to client:
// ┌─────────────────┐
// │ ParseComplete   │ ← injected for skipped "stmt1"
// │ ParseComplete   │ ← from server for "stmt2"
// │ BindComplete    │ ← from server
// │ ReadyForQuery   │ ← from server
// └─────────────────┘
// ```
//
// The `reorder_parse_complete_responses()` function handles this reordering
// by tracking batch operations and inserting synthetic ParseComplete messages
// at the correct positions in the response stream.
//
// ## Async Mode (Flush command)
//
// When client uses 'H' (Flush) instead of 'S' (Sync), it enters async mode.
// In async mode, prepared statement caching is disabled to avoid
// "prepared statement already exists" errors, because the client may
// send multiple Parse messages for the same statement before receiving
// responses.
//
// =============================================================================

/// Buffer flush threshold in bytes (8 KiB).
/// When the buffer reaches this size, it will be flushed to avoid excessive memory usage.
const BUFFER_FLUSH_THRESHOLD: usize = 8192;

/// RAII guard for CLIENTS_IN_TRANSACTIONS counter.
/// Increments on creation, decrements on drop.
struct TransactionGuard;

impl TransactionGuard {
    fn new() -> Self {
        CLIENTS_IN_TRANSACTIONS.fetch_add(1, Ordering::Relaxed);
        Self
    }
}

impl Drop for TransactionGuard {
    fn drop(&mut self) {
        CLIENTS_IN_TRANSACTIONS.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Result of waiting for the next client message while monitoring server liveness.
enum NextClientMessage {
    Message(BytesMut),
    ServerDead,
    /// Backend has readable bytes during an in-flight extended pipeline (e.g., early ErrorResponse).
    ServerReadable,
}

/// Action to take after processing a message in the transaction loop
enum TransactionAction {
    /// Continue processing messages in the transaction loop
    Continue,
    /// Break out of the transaction loop (release server)
    Break,
}

impl<S, T> Client<S, T>
where
    S: tokio::io::AsyncRead + std::marker::Unpin,
    T: tokio::io::AsyncWrite + std::marker::Unpin,
{
    #[inline(always)]
    fn complete_transaction_if_needed(&mut self, server: &Server, check_async: bool) -> bool {
        if server.in_transaction() {
            if self.session_xact_start.is_none() {
                self.session_xact_start = Some(crate::utils::clock::now());
            }
            return false;
        }

        self.stats.transaction();
        server
            .stats
            .transaction(self.server_parameters.get_application_name());

        if !self.transaction_mode {
            if let Some(start) = self.session_xact_start.take() {
                server
                    .stats
                    .add_xact_time_and_idle(start.elapsed().as_micros() as u64);
            }
        }

        if self.transaction_mode && !server.in_copy_mode() && (!check_async || !server.is_async()) {
            return true;
        }

        false
    }

    /// Ensure server is in copy mode, return error if not
    #[inline(always)]
    fn ensure_copy_mode(&mut self, server: &mut Server) -> Result<(), Error> {
        if !server.in_copy_mode() {
            self.stats.disconnect();
            server.mark_bad("client expects COPY mode but server is not in COPY mode");
            return Err(Error::ProtocolSyncError(
                "server not in copy mode".to_string(),
            ));
        }
        Ok(())
    }

    /// Wait for the next client message while monitoring server connection liveness.
    ///
    /// This method is called on **every** iteration of the transaction loop —
    /// for each SQL statement inside a `BEGIN ... COMMIT` block.  A typical
    /// ORM or batch client sends `BEGIN`, then 3-10 queries with 1-5 ms
    /// round-trip between them, then `COMMIT`.  Using `tokio::select!` with
    /// two sockets on every call doubles the epoll syscall overhead and
    /// measurably degrades throughput (5-10 % on real benchmarks).
    ///
    /// Three-level strategy keeps the hot path fast:
    ///
    /// 1. **Instant check** (`poll_fn`): single poll — if data is already in
    ///    the read buffer (common on localhost or when the client pipelines),
    ///    return immediately.  Zero extra syscalls, zero timer overhead.
    ///
    /// 2. **Short wait** (`timeout 100 ms`): covers real-world clients with
    ///    1-50 ms network round-trip.  `tokio::time::timeout` inserts one
    ///    entry into the in-memory timer wheel — no syscall, nanosecond cost.
    ///    The vast majority of transactional traffic completes here.
    ///
    /// 3. **Full monitor** (`select!`): client is truly idle (> 100 ms) — now
    ///    worth paying for the second epoll interest to race client read
    ///    against `server_readable()`.  Detects dead servers (e.g.
    ///    `pg_terminate_backend`, `idle_in_transaction_session_timeout`) and
    ///    releases the pool slot early instead of holding it indefinitely.
    async fn wait_for_next_message(
        &mut self,
        server: &mut Server,
    ) -> Result<NextClientMessage, Error> {
        let has_buffered_extended = !self.buffer.is_empty()
            && (!server.in_copy_mode() || server.in_extended_copy_mode())
            && !server.ignore_till_sync();
        let has_in_flight = server.has_in_flight_extended
            || server.pending_extended_copy_sync
            || server.in_extended_copy_mode();

        // Fast hot path: no in-flight or buffered extended messages -> original
        // 3-level strategy with zero extra syscalls.
        if !has_in_flight && !has_buffered_extended {
            let mut read_fut = std::pin::pin!(read_message_reuse(
                &mut self.read,
                &mut self.read_buf,
                self.max_memory_usage
            ));

            let instant = poll_fn(|cx| match read_fut.as_mut().poll(cx) {
                Poll::Ready(result) => Poll::Ready(Some(result)),
                Poll::Pending => Poll::Ready(None),
            })
            .await;

            if let Some(result) = instant {
                return result.map(NextClientMessage::Message);
            }

            if let Ok(result) =
                tokio::time::timeout(Duration::from_millis(100), &mut read_fut).await
            {
                return result.map(NextClientMessage::Message);
            }

            loop {
                tokio::select! {
                    biased;
                    result = &mut read_fut => {
                        return result.map(NextClientMessage::Message);
                    }
                    _ = server.server_readable() => {
                        if server.check_server_alive() {
                            continue;
                        }
                        return Ok(NextClientMessage::ServerDead);
                    }
                }
            }
        }

        // If client already has buffered bytes, read the next client message immediately.
        if !self.read.buffer().is_empty() {
            return read_message_reuse(&mut self.read, &mut self.read_buf, self.max_memory_usage)
                .await
                .map(NextClientMessage::Message);
        }

        let watch_server = server.has_in_flight_extended
            || server.pending_extended_copy_sync
            || server.in_extended_copy_mode();

        // If the backend already has a complete framed message sitting inside `ServerStream`
        // (or decrypted inside `TlsStream`), drain it immediately instead of awaiting raw
        // socket readiness (which would miss already-buffered userspace bytes).
        if watch_server && server.has_complete_buffered_frame().await {
            return Ok(NextClientMessage::ServerReadable);
        }

        // Buffered extended-protocol messages exist without Sync/Flush yet (both for the
        // first pipelined query and for subsequent queries after `has_in_flight_extended`
        // is already set). Wait up to 2 ms for coalescing before flushing to PostgreSQL so
        // multi-packet Sync batches still coalesce while paused pipeline clients receive
        // early ErrorResponse delivery (matching PostgreSQL elog.c:pq_flush()).
        if has_buffered_extended {
            let coalesce_timer = tokio::time::sleep(Duration::from_millis(2));
            tokio::pin!(coalesce_timer);
            tokio::select! {
                biased;
                fill_res = self.read.fill_buf() => {
                    return match fill_res {
                        Ok(_) => read_message_reuse(
                            &mut self.read,
                            &mut self.read_buf,
                            self.max_memory_usage,
                        )
                        .await
                        .map(NextClientMessage::Message),
                        Err(err) => Err(Error::SocketError(format!(
                            "Error reading from client socket: {err:?}"
                        ))),
                    };
                }
                _ = server.server_readable(), if watch_server => {
                    return Ok(NextClientMessage::ServerReadable);
                }
                _ = &mut coalesce_timer => {
                    if !self.buffer.is_empty() {
                        server
                            .send_and_flush_timeout(&self.buffer, Duration::from_secs(5))
                            .await?;
                        log_client_to_server(&self.addr_str, server.get_process_id(), &self.buffer);
                        self.buffer.clear();
                        if !server.in_copy_mode() {
                            server.has_in_flight_extended = true;
                        }
                    }
                }
            }
        }

        let watch_server = server.has_in_flight_extended
            || server.pending_extended_copy_sync
            || server.in_extended_copy_mode();

        // Re-check `ServerStream` after potential flush before parking in select!.
        if watch_server && server.has_complete_buffered_frame().await {
            return Ok(NextClientMessage::ServerReadable);
        }

        if !watch_server {
            return read_message_reuse(&mut self.read, &mut self.read_buf, self.max_memory_usage)
                .await
                .map(NextClientMessage::Message);
        }

        // In-flight extended pipeline mode: race cancel-safe `self.read.fill_buf()` against
        // `server.server_readable()` so zero client bytes are ever dropped if the server
        // wakes up simultaneously with a partial client frame.
        tokio::select! {
            biased;
            fill_res = self.read.fill_buf() => {
                match fill_res {
                    Ok(_) => read_message_reuse(
                        &mut self.read,
                        &mut self.read_buf,
                        self.max_memory_usage,
                    )
                    .await
                    .map(NextClientMessage::Message),
                    Err(err) => Err(Error::SocketError(format!(
                        "Error reading from client socket: {err:?}"
                    ))),
                }
            }
            _ = server.server_readable() => {
                Ok(NextClientMessage::ServerReadable)
            }
        }
    }

    /// Handle cancel mode - when client wants to cancel a previously issued query.
    /// Opens a new separate connection to the server, sends the backend_id
    /// and secret_key and then closes it for security reasons.
    async fn handle_cancel_mode(&self) -> Result<(), Error> {
        let target = match self
            .client_server_map
            .get(&(self.connection_id as i32, self.secret_key))
        {
            // We found the server the client is using for its query
            // that it wants to cancel.
            Some(entry) => {
                let t = entry.value();
                {
                    let mut cancel_guard = CANCELED_PIDS.lock();
                    cancel_guard.insert(t.process_id);
                }
                t.clone()
            }

            // The client doesn't know / got the wrong server,
            // we're closing the connection for security reasons.
            None => return Ok(()),
        };

        Server::cancel(
            &target.host,
            target.port,
            target.process_id,
            target.secret_key,
            &target.server_tls,
            target.connected_with_tls,
            &target.pool_name,
        )
        .await
    }

    /// Check for pooler health check and DEALLOCATE queries, handle them without server.
    /// Returns `Ok(true)` if query was handled (caller should continue to next iteration),
    /// `Ok(false)` if query needs normal processing.
    #[inline]
    async fn try_handle_without_server(
        &mut self,
        message: &BytesMut,
        pool: &crate::pool::ConnectionPool,
    ) -> Result<bool, Error> {
        if message[0] != b'Q' {
            return Ok(false);
        }

        // Pooler health-check query — byte-for-byte match against the
        // pre-encoded `general.pooler_check_query`. The same snapshot is
        // used as the cache key in `handle_pooler_check_query`, so a
        // RELOAD that races with an in-flight probe can never mix
        // request bytes from one config with a cache key from another.
        let snapshot = crate::config::POOLER_CHECK_QUERY_SNAPSHOT.load_full();
        if message.len() == snapshot.request_bytes.len()
            && snapshot.request_bytes.as_ref() == &message[..]
        {
            self.handle_pooler_check_query(message, pool, &snapshot)
                .await?;
            return Ok(true);
        }

        // Check for DEALLOCATE query and clear client prepared statements cache
        // Format: Q message = [Q:1][length:4][query][null:1]
        // QUERY_DEALLOCATE = "deallocate " (11 bytes)
        if message.len() < 60 && message.len() > QUERY_DEALLOCATE.len() + 6 {
            let query_bytes = &message[5..message.len() - 1]; // exclude null terminator

            // Case-insensitive check for "deallocate " prefix
            if query_bytes
                .get(..QUERY_DEALLOCATE.len())
                .map(|s| s.eq_ignore_ascii_case(QUERY_DEALLOCATE))
                .unwrap_or(false)
            {
                // Extract statement name after "deallocate "
                let statement_part = std::str::from_utf8(&query_bytes[QUERY_DEALLOCATE.len()..])
                    .unwrap_or("")
                    .trim()
                    .trim_end_matches(';');

                if statement_part.eq_ignore_ascii_case("all") {
                    // DEALLOCATE ALL - clear entire client cache
                    let count = self.prepared.cache.len();
                    self.prepared.cache.clear();
                    info!(
                        "[{}@{} #c{}] DEALLOCATE ALL: cleared {} entries from client prepared statement cache",
                        self.username, self.pool_name, self.connection_id, count
                    );
                } else if !statement_part.is_empty() {
                    // DEALLOCATE <name> - remove specific statement from cache
                    let key = PreparedStatementKey::Named(statement_part.to_string());
                    if self.prepared.cache.pop(&key).is_some() {
                        debug!(
                            "[{}@{} #c{}] DEALLOCATE {}: removed from client cache",
                            self.username, self.pool_name, self.connection_id, statement_part
                        );
                    }
                }

                write_all_flush(&mut self.write, &deallocate_response()).await?;
                return Ok(true);
            }
        }

        Ok(false)
    }

    /// Serve a `general.pooler_check_query` SimpleQuery. The first probe in
    /// the pool's lifetime (and the first after a RELOAD that changes the
    /// value) forwards the query to PostgreSQL; subsequent probes answer
    /// from the per-pool response cache without touching the backend.
    /// `ErrorResponse` and any response that does not end in
    /// `ReadyForQuery('I')dle` are forwarded to the client as-is and
    /// never cached — caching them would freeze a non-idle backend state
    /// and replay it to later probes.
    async fn handle_pooler_check_query(
        &mut self,
        message: &BytesMut,
        pool: &crate::pool::ConnectionPool,
        snapshot: &crate::config::PoolerCheckQuerySnapshot,
    ) -> Result<(), Error> {
        if let Some(cached) = pool.check_query_cache.get(&snapshot.query) {
            POOLER_CHECK_QUERY_CACHE_TOTAL.inc();
            write_all_flush(&mut self.write, cached.as_ref()).await?;
            return Ok(());
        }

        let mut conn = pool.database.get().await.map_err(|e| {
            Error::ClientError(format!(
                "pooler_check_query: failed to acquire backend: {e}"
            ))
        })?;

        if let Err(err) = conn.checkin_cleanup().await {
            conn.mark_bad(&format!(
                "pooler_check_query: checkin_cleanup failed: {err}"
            ));
            return Err(err);
        }

        if let Err(err) = conn.send_and_flush(message).await {
            conn.mark_bad(&format!("pooler_check_query: send failed: {err}"));
            return Err(err);
        }
        POOLER_CHECK_QUERY_BACKEND_TOTAL.inc();

        // Server::recv must be drained in a loop until is_data_available()
        // is false; otherwise responses larger than BUFFER_FLUSH_THRESHOLD
        // leave bytes in the backend socket and the next checked-out client
        // reads a desynced stream.
        let mut response = BytesMut::new();
        loop {
            let mut overflow_buf = BytesMut::new();
            let writer = BufferingWriter::new(&mut overflow_buf);
            let chunk = match conn.recv(writer, None).await {
                Ok(chunk) => chunk,
                Err(err) => {
                    conn.mark_bad(&format!("pooler_check_query: recv failed: {err}"));
                    return Err(err);
                }
            };
            response.extend_from_slice(&chunk);
            if !overflow_buf.is_empty() {
                response.extend_from_slice(&overflow_buf);
            }
            if !conn.is_data_available() {
                break;
            }
        }

        write_all_flush(&mut self.write, &response).await?;

        if !has_error_response(&response) && ends_with_idle_ready_for_query(&response) {
            pool.check_query_cache
                .set(snapshot.query.clone(), response.freeze());
        }

        Ok(())
    }

    /// Handle simple query (Q message).
    /// Returns the action to take after processing.
    #[inline]
    async fn handle_simple_query(
        &mut self,
        message: &BytesMut,
        server: &mut Server,
        query_start_at: quanta::Instant,
    ) -> Result<TransactionAction, Error> {
        // PostgreSQL discards all messages (including 'Q') while `ignore_till_sync`
        // is active (postgres.c:4839). Forward into buffer without waiting for 'Z'.
        if server.ignore_till_sync() {
            self.buffer.put(&message[..]);
            return Ok(TransactionAction::Continue);
        }

        // Simple query always ends with ReadyForQuery, so disable async mode
        // to wait for 'Z' instead of using expected_responses counter
        server.set_async_mode(false);
        server.set_expected_responses(0);

        // Defensively clear any pending extended-protocol attribution.
        // A simple query is opaque to the interner; whatever last_bound_for_top
        // held was from a prior extended batch and would otherwise leak its
        // hash into the next Sync.
        self.prepared.last_bound_for_top = None;

        self.execute_server_roundtrip(Some(message), server).await?;
        self.stats.query();
        server.stats.query(
            query_start_at.elapsed().as_micros() as u64,
            self.server_parameters.get_application_name(),
        );

        if self.complete_transaction_if_needed(server, false) {
            self.stats.idle_read();
            return Ok(TransactionAction::Break);
        }

        Ok(TransactionAction::Continue)
    }

    /// FunctionCall is a standalone fastpath round trip, outside an extended batch.
    /// ReadyForQuery decides whether transaction pooling may release the server.
    #[inline]
    async fn handle_function_call(
        &mut self,
        message: &BytesMut,
        server: &mut Server,
        query_start_at: quanta::Instant,
    ) -> Result<TransactionAction, Error> {
        if server.ignore_till_sync() {
            self.buffer.put(&message[..]);
            return Ok(TransactionAction::Continue);
        }

        server.set_async_mode(false);
        server.set_expected_responses(0);

        self.prepared.last_bound_for_top = None;

        self.execute_server_roundtrip(Some(message), server).await?;
        self.stats.query();
        server.stats.query(
            query_start_at.elapsed().as_micros() as u64,
            self.server_parameters.get_application_name(),
        );

        if self.complete_transaction_if_needed(server, false) {
            self.stats.idle_read();
            return Ok(TransactionAction::Break);
        }

        Ok(TransactionAction::Continue)
    }

    /// Handle Sync (S) or Flush (H) message.
    /// Returns the action to take after processing.
    #[inline]
    async fn handle_sync_flush(
        &mut self,
        message: &BytesMut,
        server: &mut Server,
        query_start_at: quanta::Instant,
        code: char,
    ) -> Result<TransactionAction, Error> {
        // Add the sync/flush message to buffer
        self.buffer.put(&message[..]);

        if code == 'H' {
            // For Flush, enter async mode
            server.set_async_mode(true);
            // Mark this client as async client forever
            self.prepared.async_client = true;
            self.stats.set_async_client();
            debug!(
                "[{}@{} #c{}] client {} entered async mode (Flush) pid={}",
                self.username,
                self.pool_name,
                self.connection_id,
                self.addr,
                server.get_process_id()
            );

            // If PostgreSQL is currently in `ignore_till_sync` after an earlier
            // extended-protocol ErrorResponse (postgres.c:4578), it will discard all
            // buffered messages and this Flush without sending any bytes back.
            // Forward the buffer (keeping wire fidelity) and return immediately
            // without waiting in server.recv() or emitting synthetic ParseComplete.
            if server.ignore_till_sync() {
                if let Err(err) = server
                    .send_and_flush_timeout(&self.buffer, Duration::from_secs(5))
                    .await
                {
                    if matches!(err, Error::FlushTimeout) && server.in_flight_large_frame.is_none()
                    {
                        let _ = error_response_terminal(
                            &mut self.write,
                            "pooler is shut down now (flush timeout: server did not accept data within the timeout period)",
                            "58006",
                        )
                        .await;
                    }
                    return Err(err);
                }
                log_client_to_server(&self.addr_str, server.get_process_id(), &self.buffer);
                server.set_expected_responses(0);
                self.buffer.clear();
                self.prepared.reset_batch();
                return Ok(TransactionAction::Continue);
            }

            // Calculate remaining expected responses from batch operations starting at DFA cursor.
            let expected = self.prepared.remaining_expected_responses();
            server.set_expected_responses(expected);
            debug!(
                "[{}@{} #c{}] flush: expecting {} responses from server",
                self.username, self.pool_name, self.connection_id, expected
            );

            // Only emit synthetic ParseComplete immediately when the remaining batch
            // consists exclusively of ParseSkipped (expected == 0, so the server has
            // nothing to flush). When any real server operation is in the batch,
            // `process_batch_responses()` interleaves synthetic ParseComplete in exact
            // batch order after server responses arrive.
            if !self.prepared.skipped_parses.is_empty()
                && expected == 0
                && self.prepared.remaining_ops_all_parse_skipped()
            {
                let count = self.prepared.remaining_skipped_parse_count();
                if count > 0 {
                    debug!(
                        "[{}@{} #c{}] flush: injecting {} synthetic ParseComplete for cached-only Parse batch",
                        self.username, self.pool_name, self.connection_id, count
                    );
                    let mut synthetic_response = BytesMut::with_capacity(count * 5);
                    for _ in 0..count {
                        synthetic_response.extend_from_slice(&PARSE_COMPLETE_MSG);
                    }
                    write_all_flush(&mut self.write, &synthetic_response).await?;
                }
                self.prepared.reset_batch();
            }
        } else {
            // For Sync, exit async mode
            server.set_async_mode(false);
            server.set_expected_responses(0);
        }

        self.execute_server_roundtrip(None, server).await?;

        // Extended query COPY FROM STDIN entered COPY IN mode (`CopyInResponse` 'G').
        // PostgreSQL silently consumed the trailing Sync/Flush (copyfromparse.c:327)
        // and now awaits CopyData + CopyDone/CopyFail + Sync from the client.
        // Do NOT send deferred eviction Closes here — Close ('C') is illegal during COPY IN.
        if server.in_copy_mode() {
            server.mark_extended_copy_mode();
            server.has_in_flight_extended = false;
            server.has_pending_cache_entries = false;
            self.buffer.clear();
            self.prepared.reset_batch();
            return Ok(TransactionAction::Continue);
        }

        // All responses up to this Sync/Flush have been drained from the backend.
        server.has_in_flight_extended = false;

        // Only Sync ('S') closes the implicit pipeline transaction and emits ReadyForQuery
        // (postgres.c:5048-5066). On Flush ('H'), keep `pending_extended_copy_sync` and
        // `async_mode` armed so a mid-pipeline disconnect fails closed in checkin_cleanup(),
        // and defer eviction Closes (which emit `Close + Sync`) until Sync.
        if code == 'S' {
            server.pending_extended_copy_sync = false;
            server.clear_ignore_till_sync();
            server.send_deferred_eviction_closes().await?;
        }

        // Buffer was flushed to PostgreSQL — all deferred Parse messages
        // have reached the server. Clear the pending flag so checkin_cleanup
        // won't trigger unnecessary DEALLOCATE ALL.
        server.has_pending_cache_entries = false;

        self.stats.query();
        // /api/top/queries duration accounting. The whole batch's elapsed
        // time is attributed to the last Bind's hash; multi-Bind batches
        // give the duration to whichever Bind was last (approximation).
        let micros = query_start_at.elapsed().as_micros() as u64;
        if let Some((hash, anon)) = self.prepared.last_bound_for_top.take() {
            crate::server::record_query_duration_us(hash, anon, micros);
        }
        server
            .stats
            .query(micros, self.server_parameters.get_application_name());

        self.buffer.clear();
        // Reset batch state for next batch
        self.prepared.reset_batch();

        if self.complete_transaction_if_needed(server, true) {
            return Ok(TransactionAction::Break);
        }

        Ok(TransactionAction::Continue)
    }

    /// Handle CopyData (d) message.
    /// Returns the action to take after processing.
    #[inline]
    async fn handle_copy_data(
        &mut self,
        message: &BytesMut,
        server: &mut Server,
    ) -> Result<TransactionAction, Error> {
        if server.ignore_till_sync() {
            // Backend already aborted extended COPY IN with an early ErrorResponse
            // and discards incoming messages until Sync (`postgres.c:4839`).
            return Ok(TransactionAction::Continue);
        }
        self.ensure_copy_mode(server)?;
        self.buffer.put(&message[..]);

        // Want to limit buffer size
        if self.buffer.len() > BUFFER_FLUSH_THRESHOLD {
            // Forward the data to the server
            server.send_and_flush(&self.buffer).await?;
            self.buffer.clear();
        }

        Ok(TransactionAction::Continue)
    }

    /// Handle CopyDone (c) or CopyFail (f) message.
    /// Returns the action to take after processing.
    async fn handle_copy_done_fail(
        &mut self,
        message: &BytesMut,
        server: &mut Server,
    ) -> Result<TransactionAction, Error> {
        if server.ignore_till_sync() {
            // Backend already aborted extended COPY IN with an early ErrorResponse
            // and discards CopyDone/CopyFail until Sync (`postgres.c:4839`).
            self.buffer.clear();
            return Ok(TransactionAction::Continue);
        }
        self.ensure_copy_mode(server)?;
        let is_extended_copy = server.in_extended_copy_mode();
        // We may already have some copy data in the buffer, add this message to buffer
        self.buffer.put(&message[..]);

        server.send_and_flush(&self.buffer).await?;

        // Clear the buffer
        self.buffer.clear();

        if is_extended_copy {
            // Extended query COPY FROM STDIN (postgres.c / libpq fe-exec.c:2801):
            // PostgreSQL buffers CommandComplete on CopyDone, or immediately flushes
            // ErrorResponse on CopyFail (elog.c:pq_flush()) while waiting for Sync ('S')
            // to emit ReadyForQuery. Keep backend monitoring active (`has_in_flight_extended`
            // / `pending_extended_copy_sync`) so an early ErrorResponse before Sync is
            // forwarded rather than misclassified as a dead backend after 100 ms.
            server.exit_copy_mode();
            server.pending_extended_copy_sync = true;
            server.has_in_flight_extended = true;
            self.prepared.batch_operations.push(BatchOperation::Execute);
            return Ok(TransactionAction::Continue);
        }

        let response = server
            .recv(&mut self.write, Some(&mut self.server_parameters))
            .await?;

        self.stats.active_write();
        match write_all_flush(&mut self.write, &response).await {
            Ok(_) => self.stats.active_idle(),
            Err(err) => {
                server.wait_available().await;
                server.mark_bad(
                    format!(
                        "failed to flush CopyDone response to client {}: {:?}",
                        self.addr, err
                    )
                    .as_str(),
                );
                return Err(err);
            }
        };

        if self.complete_transaction_if_needed(server, false) {
            return Ok(TransactionAction::Break);
        }

        Ok(TransactionAction::Continue)
    }

    /// Handle a connected and authenticated client.
    pub async fn handle(&mut self) -> Result<(), Error> {
        // The client wants to cancel a query it has issued previously.
        if self.cancel_mode {
            return self.handle_cancel_mode().await;
        }
        self.stats.register(self.stats.clone());
        let pool = match self.admin {
            true => None,
            false => Some(self.get_pool().await?),
        };

        let mut query_start_at: quanta::Instant;
        loop {
            self.stats.idle_read();

            // Try to migrate this client to the new process during graceful reload.
            // At this point: no server checked out, no pending transaction,
            // write buffer flushed from previous iteration.
            // Single atomic load — reused for both the deferred-log branch
            // and the actual migration branch to avoid redundant reads.
            #[cfg(unix)]
            if MIGRATION_IN_PROGRESS.load(Ordering::Relaxed) && !self.admin {
                if self.client_pending_begin.is_some() || !self.read.buffer().is_empty() {
                    debug!(
                        "[{}@{} #c{}] migration deferred: pending_begin={} read_buf={}",
                        self.username,
                        self.pool_name,
                        self.connection_id,
                        self.client_pending_begin.is_some(),
                        self.read.buffer().len()
                    );
                } else {
                    match MIGRATION_TX.get() {
                        None => {
                            warn!(
                                "[{}@{} #c{}] migration channel not ready",
                                self.username, self.pool_name, self.connection_id
                            );
                        }
                        Some(tx) => {
                            // Reserve a channel slot *before* duplicating the
                            // client fd. `prepare_migration` dups the socket
                            // (and the protocol state buffers) on every call;
                            // sending the resulting payload into a full channel
                            // is a no-op that immediately drops the dup, which
                            // closes the extra fd but still spent its kernel
                            // allocation along the way. On a tight nofile
                            // budget that can be the EMFILE that takes the
                            // process down. `try_reserve` tells us up front
                            // whether the migrator has room; if not, we let
                            // the client keep talking to the old process and
                            // the regular shutdown path will close the
                            // session.
                            match tx.try_reserve() {
                                Err(e) => {
                                    warn!(
                                        "[{}@{} #c{}] migration channel reserve failed: {e}",
                                        self.username, self.pool_name, self.connection_id
                                    );
                                }
                                Ok(permit) => match self.prepare_migration() {
                                    Err(e) => {
                                        warn!(
                                            "[{}@{} #c{}] prepare_migration failed: {e}",
                                            self.username, self.pool_name, self.connection_id
                                        );
                                        // Permit dropped here: the reserved
                                        // slot is released back to the channel
                                        // so a later client can use it.
                                    }
                                    Ok(payload) => {
                                        permit.send(payload);
                                        info!(
                                            "[{}@{} #c{}] client {} migrated to new process",
                                            self.username,
                                            self.pool_name,
                                            self.connection_id,
                                            self.addr
                                        );
                                        // Note: do NOT decrement CURRENT_CLIENT_COUNT here.
                                        // The caller (server.rs accept loop) decrements it
                                        // unconditionally after client_entrypoint() returns.
                                        return Ok(());
                                    }
                                },
                            }
                        }
                    }
                }
            }

            let message =
                match read_message_reuse(&mut self.read, &mut self.read_buf, self.max_memory_usage)
                    .await
                {
                    Ok(message) => message,
                    Err(err) => return self.process_error(err).await,
                };
            if message[0] as char == 'X' {
                debug!(
                    "[{}@{} #c{}] client {} sent Terminate",
                    self.username, self.pool_name, self.connection_id, self.addr
                );
                self.stats.disconnect();
                return Ok(());
            }
            if SHUTDOWN_IN_PROGRESS.load(Ordering::Relaxed)
                && !MIGRATION_IN_PROGRESS.load(Ordering::Relaxed)
                && !self.admin
            {
                warn!(
                    "[{}@{} #c{}] dropping client {}: shutting down",
                    self.username, self.pool_name, self.connection_id, self.addr
                );
                error_response_terminal(&mut self.write, "pooler is shut down now", "58006")
                    .await?;
                self.stats.disconnect();
                return Ok(());
            }
            // Handle admin database queries.
            if self.admin {
                handle_admin(&mut self.write, message, self.client_server_map.clone())
                    .await
                    .inspect_err(|_| self.stats.disconnect())?;
                continue;
            }

            query_start_at = now();
            let current_pool = pool.as_ref().unwrap();

            // Handle fast queries (pooler check, DEALLOCATE) without server
            if self
                .try_handle_without_server(&message, current_pool)
                .await?
            {
                continue;
            }

            // Micro-optimization: if first message is standalone BEGIN,
            // synthesize response and defer actual BEGIN to next query.
            // BEGIN itself doesn't perform any server operations, it only
            // reserves a connection which is wasteful if client is slow.
            if is_standalone_begin(&message) && self.client_pending_begin.is_none() {
                debug!(
                    "[{}@{} #c{}] deferring BEGIN for client {}",
                    self.username, self.pool_name, self.connection_id, self.addr
                );

                // Send synthetic response: CommandComplete('BEGIN') + ReadyForQuery('T')
                // CommandComplete: 'C' + len(10) + "BEGIN\0"
                // ReadyForQuery: 'Z' + len(5) + 'T' (in transaction)
                const SYNTHETIC_BEGIN_RESPONSE: &[u8] = &[
                    b'C', 0, 0, 0, 10, b'B', b'E', b'G', b'I', b'N', 0, // CommandComplete
                    b'Z', 0, 0, 0, 5, b'T', // ReadyForQuery('T')
                ];
                write_all_flush(&mut self.write, SYNTHETIC_BEGIN_RESPONSE).await?;

                // Store pending BEGIN for next query
                self.client_pending_begin = Some(message);
                continue; // Return to main loop, wait for next message
            }

            // Check if we have a pending BEGIN to send with this query
            let pending_begin = self.client_pending_begin.take();

            let shutdown_in_progress = {
                // start server.
                // Grab a server from the pool.
                let connecting_at = now();
                self.stats.waiting();
                let mut conn = loop {
                    match current_pool.database.get().await {
                        Ok(mut conn) => {
                            // check server candidate in canceled pids.
                            {
                                let mut guard = CANCELED_PIDS.lock();
                                if guard.contains(&conn.get_process_id()) {
                                    guard.remove(&conn.get_process_id());
                                    conn.mark_bad("connection was previously canceled");
                                    continue; // try to find another server.
                                }
                            }
                            // checkin_cleanup before give server to client.
                            match conn.checkin_cleanup().await {
                                Ok(()) => break conn,
                                Err(err) => {
                                    warn!(
                                        "[{}@{} #c{}] server cleanup error: {err}",
                                        self.username, self.pool_name, self.connection_id,
                                    );
                                    continue;
                                }
                            };
                        }
                        Err(err) => {
                            // Client is attempting to get results from the server,
                            // but we were unable to grab a connection from the pool
                            // We'll send back an error message and clean the extended
                            // protocol buffer
                            self.stats.idle_read();
                            // Mirrors the SQLSTATE in the ErrorResponse below
                            // so the per-pool breakdown reflects checkout
                            // failures alongside PG-side errors.
                            //
                            // Special case: PG itself rejected the
                            // operator-supplied startup_parameters cascade.
                            // Forward the verbatim sqlstate/message so the
                            // client receives the same PG-native error it
                            // would have seen connecting to PG directly,
                            // instead of the generic 53300
                            // (too_many_connections) checkout-fallback.
                            // Same shape as the rest of the branch (reset
                            // buffered state on 'S', error_response, log,
                            // return), only the SQLSTATE and message differ.
                            if let crate::pool::PoolError::Backend(
                                Error::ConnectResourceExhausted(msg),
                            ) = &err
                            {
                                current_pool.address.stats.error_with_sqlstate("53000");
                                self.stats.checkout_error();

                                if message[0] as char == 'S' {
                                    self.reset_buffered_state();
                                }

                                error_response(
                                    &mut self.write,
                                    &format!(
                                        "Connection pooler local resource exhausted: {msg}. Please try again later."
                                    ),
                                    "53000",
                                )
                                .await?;

                                error!(
                                    "[{}@{} #c{}] local resource exhausted while getting server connection: {err}",
                                    self.username, self.pool_name, self.connection_id,
                                );
                                return Err(Error::AllServersDown);
                            }

                            if let crate::pool::PoolError::Backend(
                                Error::ServerStartupParameterRejection {
                                    sqlstate,
                                    message: pg_message,
                                    ..
                                },
                            ) = &err
                            {
                                current_pool.address.stats.error_with_sqlstate(sqlstate);
                                self.stats.checkout_error();

                                if message[0] as char == 'S' {
                                    self.reset_buffered_state();
                                }

                                error_response(&mut self.write, pg_message, sqlstate).await?;

                                error!(
                                    "[{}@{} #c{}] PG rejected startup_parameters: sqlstate={} {}",
                                    self.username,
                                    self.pool_name,
                                    self.connection_id,
                                    sqlstate,
                                    pg_message,
                                );
                                return Err(Error::AllServersDown);
                            }

                            current_pool.address.stats.error_with_sqlstate("53300");
                            self.stats.checkout_error();

                            if message[0] as char == 'S' {
                                self.reset_buffered_state();
                            }

                            error_response(
                                &mut self.write,
                                format!("Could not get a database connection from the pool. All servers may be busy or down. Error details: {err}. Please try again later.").as_str(),
                                "53300",
                            )
                            .await?;

                            error!(
                                "[{}@{} #c{}] failed to get server connection: {err}",
                                self.username, self.pool_name, self.connection_id,
                            );
                            return Err(Error::AllServersDown);
                        }
                    };
                };
                let server = conn.deref_mut();
                server
                    .stats
                    .active(self.stats.application_name().to_string());
                let checkout_us = connecting_at.elapsed().as_micros() as u64;
                server
                    .stats
                    .checkout_time(checkout_us, self.stats.application_name().to_string());
                // Update client-side wait tracking so SHOW POOLS maxwait
                // reflects real checkout peaks, not the zero from init.
                self.stats
                    .total_wait_time
                    .fetch_add(checkout_us, Ordering::Relaxed);
                self.stats
                    .max_wait_time
                    .fetch_max(checkout_us, Ordering::Relaxed);
                if checkout_us >= 500_000 {
                    let status = current_pool.database.status();
                    let scaling = current_pool.database.scaling_stats();
                    warn!(
                        "[{}@{} #c{}] slow checkout: {}ms pid={} size={}/{} avail={} waiting={} inflight={} creates={} gate_waits={} bg_timeout={} antic_ok={} antic_to={} fallback={}",
                        self.username,
                        self.pool_name,
                        self.connection_id,
                        checkout_us / 1_000,
                        server.get_process_id(),
                        status.size, status.max_size,
                        status.available,
                        status.waiting,
                        scaling.inflight_creates,
                        scaling.creates_started,
                        scaling.burst_gate_waits,
                        scaling.burst_gate_budget_exhausted,
                        scaling.anticipation_wakes_notify,
                        scaling.anticipation_wakes_timeout,
                        scaling.create_fallback,
                    );
                }
                let server_active_at = now();

                // Server is assigned to the client in case the client wants to
                // cancel a query later.
                server.claim(self.connection_id as i32, self.secret_key);
                self.connected_to_server = true;

                // RAII guard: increments CLIENTS_IN_TRANSACTIONS now,
                // decrements automatically when this block exits (normal or early return).
                let _tx_guard = TransactionGuard::new();

                // Update statistics
                self.stats.active_idle();
                self.last_server_stats = Some(server.stats.clone());

                debug!(
                    "[{}@{} #c{}] client {} acquired server pid={}",
                    self.username,
                    self.pool_name,
                    self.connection_id,
                    self.addr,
                    server.get_process_id()
                );

                if current_pool.settings.sync_server_parameters {
                    server.sync_parameters(&self.server_parameters).await?;
                }
                server.set_async_mode(false);

                // If we deferred BEGIN, send it to server first (without forwarding response to client)
                // Client already received synthetic response, so we discard the real server response
                if let Some(begin_msg) = pending_begin {
                    debug!(
                        "[{}@{} #c{}] sending deferred BEGIN to server pid={}",
                        self.username,
                        self.pool_name,
                        self.connection_id,
                        server.get_process_id()
                    );

                    // Send BEGIN to server
                    if let Err(err) = server
                        .send_and_flush_timeout(&begin_msg, Duration::from_secs(5))
                        .await
                    {
                        if matches!(err, Error::FlushTimeout) {
                            let _ = error_response_terminal(
                                &mut self.write,
                                "pooler is shut down now (flush timeout: server did not accept data within the timeout period)",
                                "58006",
                            )
                            .await;
                        }
                        return Err(err);
                    }

                    // Receive and discard response (client already got synthetic response)
                    // Using sink() to avoid forwarding to client
                    loop {
                        match server
                            .recv(&mut tokio::io::sink(), Some(&mut self.server_parameters))
                            .await
                        {
                            Ok(_) => {
                                if !server.is_data_available() {
                                    break;
                                }
                            }
                            Err(err) => {
                                server.mark_bad(&format!("deferred BEGIN failed: {}", err));
                                return Err(err);
                            }
                        }
                    }

                    // Reset query_start_at for the actual query
                    query_start_at = now();
                }

                let mut initial_message = Some(message);

                // Transaction loop. Multiple queries can be issued by the client here.
                // The connection belongs to the client until the transaction is over,
                // or until the client disconnects if we are in session mode.
                //
                // If the client is in session mode, no more custom protocol
                // commands will be accepted.
                loop {
                    let message = match initial_message {
                        None => {
                            self.stats.active_read();
                            match self.wait_for_next_message(server).await {
                                Ok(NextClientMessage::Message(msg)) => msg,
                                Ok(NextClientMessage::ServerReadable) => {
                                    let was_extended_copy = server.in_extended_copy_mode();
                                    match server
                                        .recv_available(
                                            &mut self.write,
                                            Some(&mut self.server_parameters),
                                        )
                                        .await
                                    {
                                        Ok(ServerAvailable::WouldBlock) => continue,
                                        Ok(ServerAvailable::Closed) => {
                                            warn!(
                                                "[{}@{} #c{}] server died while pipelining pid={}",
                                                self.username,
                                                self.pool_name,
                                                self.connection_id,
                                                server.get_process_id()
                                            );
                                            server.mark_bad(
                                                "server closed while client had in-flight pipeline",
                                            );
                                            let _ = error_response(
                                                &mut self.write,
                                                "server closed the connection unexpectedly while client was idle in transaction",
                                                "08006",
                                            )
                                            .await;
                                            self.stats.disconnect();
                                            self.connected_to_server = false;
                                            self.release();
                                            return Ok(());
                                        }
                                        Ok(ServerAvailable::MidFrameClosed) => {
                                            warn!(
                                                "[{}@{} #c{}] server died mid-large-frame while pipelining pid={}",
                                                self.username,
                                                self.pool_name,
                                                self.connection_id,
                                                server.get_process_id()
                                            );
                                            server.mark_bad(
                                                "server closed mid-large-frame while pipelining",
                                            );
                                            self.stats.disconnect();
                                            self.connected_to_server = false;
                                            self.release();
                                            return Ok(());
                                        }
                                        Ok(ServerAvailable::Messages(mut response)) => {
                                            if !self.prepared.batch_operations.is_empty() {
                                                response =
                                                    self.process_batch_responses(response, false);
                                            }
                                            if was_extended_copy && server.ignore_till_sync() {
                                                self.buffer.clear();
                                            }
                                            if server.in_copy_mode() {
                                                server.mark_extended_copy_mode();
                                                if server.in_extended_copy_mode() {
                                                    server.has_in_flight_extended = false;
                                                    self.prepared.reset_batch();
                                                }
                                            }
                                            log_server_to_client(
                                                &self.addr_str,
                                                server.get_process_id(),
                                                &response,
                                            );
                                            self.stats.active_write();
                                            if let Err(err) =
                                                write_all_flush(&mut self.write, &response).await
                                            {
                                                server.mark_bad(&format!(
                                                    "failed to write early server response to client {}: {err:?}",
                                                    self.addr
                                                ));
                                                return Err(err);
                                            }
                                            self.stats.active_idle();
                                            continue;
                                        }
                                        Ok(ServerAvailable::LargeChunk { start_code, bytes }) => {
                                            self.stats.active_write();
                                            if let Some(code) = start_code {
                                                let prefix =
                                                    self.advance_batch_for_streaming_start(code);
                                                if !prefix.is_empty() {
                                                    if let Err(err) =
                                                        write_all_flush(&mut self.write, &prefix)
                                                            .await
                                                    {
                                                        server.mark_bad(&format!(
                                                            "failed to write streaming batch prefix to client {}: {err:?}",
                                                            self.addr
                                                        ));
                                                        return Err(err);
                                                    }
                                                }
                                            }
                                            if let Err(err) =
                                                write_all_flush(&mut self.write, &bytes).await
                                            {
                                                server.mark_bad(&format!(
                                                    "failed to write streaming server chunk to client {}: {err:?}",
                                                    self.addr
                                                ));
                                                return Err(err);
                                            }
                                            self.stats.active_idle();
                                            continue;
                                        }
                                        Err(err) => {
                                            self.stats.disconnect();
                                            self.connected_to_server = false;
                                            server.mark_bad(&format!(
                                                "server recv_available failed: {err}"
                                            ));
                                            self.release();
                                            return self.process_error(err).await;
                                        }
                                    }
                                }
                                Ok(NextClientMessage::ServerDead) => {
                                    warn!(
                                        "[{}@{} #c{}] server died while idle in transaction pid={}",
                                        self.username,
                                        self.pool_name,
                                        self.connection_id,
                                        server.get_process_id()
                                    );
                                    server
                                        .mark_bad("server closed while client idle in transaction");
                                    if server.in_flight_large_frame.is_none() {
                                        let _ = error_response(
                                            &mut self.write,
                                            "server closed the connection unexpectedly while client was idle in transaction",
                                            "08006",
                                        )
                                        .await;
                                    }
                                    self.stats.disconnect();
                                    self.connected_to_server = false;
                                    self.release();
                                    return Ok(());
                                }
                                Err(err) => {
                                    let mid_large_frame = server.in_flight_large_frame.is_some();
                                    self.stats.disconnect();
                                    self.connected_to_server = false;
                                    if mid_large_frame {
                                        server.mark_bad("client error mid-large-frame");
                                        self.release();
                                        return Err(err);
                                    }
                                    server.checkin_cleanup().await?;
                                    self.release();
                                    return self.process_error(err).await;
                                }
                            }
                        }

                        Some(message) => {
                            initial_message = None;
                            message
                        }
                    };
                    self.stats.active_idle();

                    // Session mode: reset query timer per message so query_time
                    // reflects individual queries, not cumulative session duration.
                    if !self.transaction_mode {
                        query_start_at = now();
                    }

                    // The message will be forwarded to the server intact. We still would like to
                    // parse it below to figure out what to do with it.

                    // Safe to unwrap because we know this message has a certain length and has the code
                    // This reads the first byte without advancing the internal pointer and mutating the bytes
                    let code = *message.first().unwrap() as char;

                    // Process message and get action
                    let action = match code {
                        // Query
                        'Q' => {
                            self.handle_simple_query(&message, server, query_start_at)
                                .await?
                        }

                        // FunctionCall
                        'F' => {
                            self.handle_function_call(&message, server, query_start_at)
                                .await?
                        }

                        // Terminate
                        'X' => {
                            if server.in_flight_large_frame.is_some() {
                                server.mark_bad("client terminated mid-large-frame");
                            } else {
                                server.checkin_cleanup().await?;
                            }
                            self.stats.disconnect();
                            self.connected_to_server = false;
                            self.release();
                            return Ok(());
                        }

                        // Parse
                        'P' => {
                            self.process_parse_immediate(message, current_pool, server)
                                .await?;
                            TransactionAction::Continue
                        }

                        // Bind
                        'B' => {
                            self.process_bind_immediate(message, current_pool, server)
                                .await?;
                            TransactionAction::Continue
                        }

                        // Describe
                        // Command a client can issue to describe a previously prepared named statement.
                        'D' => {
                            self.process_describe_immediate(message, current_pool, server)
                                .await?;
                            TransactionAction::Continue
                        }

                        // Execute
                        // Execute a prepared statement prepared in `P` and bound in `B`.
                        'E' => {
                            self.buffer.put(&message[..]);
                            if !server.ignore_till_sync() {
                                // Track Execute for correct ParseComplete insertion position
                                self.prepared.batch_operations.push(BatchOperation::Execute);
                            }
                            TransactionAction::Continue
                        }

                        // Close
                        // Close the prepared statement.
                        'C' => {
                            self.process_close_immediate(message, server)?;
                            TransactionAction::Continue
                        }

                        // Sync or Flush
                        // Frontend (client) is asking for the query result now.
                        'S' | 'H' => {
                            self.handle_sync_flush(&message, server, query_start_at, code)
                                .await?
                        }

                        // CopyData
                        'd' => self.handle_copy_data(&message, server).await?,

                        // CopyDone or CopyFail
                        // Copy is done, successfully or not.
                        'c' | 'f' => self.handle_copy_done_fail(&message, server).await?,

                        // Some unexpected message. We either did not implement the protocol correctly
                        // or this is not a Postgres client we're talking to.
                        _ => {
                            error!(
                                "[{}@{} #c{}] unexpected message code '{}' (ASCII: {}) from client {}",
                                self.username, self.pool_name, self.connection_id, code, code as u8, self.addr
                            );
                            TransactionAction::Continue
                        }
                    };

                    // Handle the action returned by message processor
                    match action {
                        TransactionAction::Continue => {}
                        TransactionAction::Break => break,
                    }
                }
                // Check if shutdown is in progress - if so, mark server as bad to release PG connection
                // and prepare to send error to client on next query
                let shutdown_in_progress = SHUTDOWN_IN_PROGRESS.load(Ordering::Relaxed);
                if shutdown_in_progress {
                    server.mark_bad("graceful shutdown - releasing server connection");
                } else if !server.is_async() {
                    server.checkin_cleanup().await?;
                }
                if self.transaction_mode {
                    server
                        .stats
                        .add_xact_time_and_idle(server_active_at.elapsed().as_micros() as u64);
                }
                // The server is no longer bound to us, we can't cancel it's queries anymore.
                self.release();
                server.stats.wait_idle();
                shutdown_in_progress
            }; // release server.

            if !self.client_last_messages_in_tx.is_empty() {
                self.stats.idle_write(); // go to idle_read if success.
                write_all_flush(&mut self.write, &self.client_last_messages_in_tx).await?;
                self.client_last_messages_in_tx.clear();
            }

            // TransactionGuard dropped at end of block above, counter already decremented.
            self.connected_to_server = false;

            // If shutdown is in progress and migration is not available,
            // send error to client and exit. When migration is active,
            // let the client return to idle loop where it will migrate.
            if shutdown_in_progress && !MIGRATION_IN_PROGRESS.load(Ordering::Relaxed) {
                error_response_terminal(&mut self.write, "pooler is shut down now", "58006")
                    .await?;
                self.stats.disconnect();
                return Ok(());
            }

            self.stats.idle_read();
            // capacity растет - вырастает rss у процесса.
            self.client_last_messages_in_tx.shrink_if_needed();
            self.buffer.shrink_if_needed();
        }
    }

    pub(crate) async fn execute_server_roundtrip(
        &mut self,
        message: Option<&BytesMut>,
        server: &mut Server,
    ) -> Result<(), Error> {
        if !self.transaction_mode && self.session_xact_start.is_none() {
            self.session_xact_start = Some(crate::utils::clock::now());
        }
        let message = message.unwrap_or(&self.buffer);

        // Send message with timeout
        if let Err(err) = server
            .send_and_flush_timeout(message, Duration::from_secs(5))
            .await
        {
            if matches!(err, Error::FlushTimeout) && server.in_flight_large_frame.is_none() {
                // Send ErrorResponse to client before closing connection.
                // Without this, the client gets a bare TCP RST which causes
                // "protocol violation" in drivers like Npgsql.
                // Use the same SQLSTATE 58006 and "pooler is shut down" pattern
                // as graceful shutdown so that clients can detect reconnection.
                let _ = error_response_terminal(
                    &mut self.write,
                    "pooler is shut down now (flush timeout: server did not accept data within the timeout period)",
                    "58006",
                )
                .await;
            }
            return Err(err);
        }

        // Debug log: client -> server
        log_client_to_server(&self.addr_str, server.get_process_id(), message);

        // Pre-calculate fast release conditions (avoids repeated checks)
        let can_fast_release = self.transaction_mode;

        // Single initial state update
        self.stats.active_idle();

        // Read all data the server has to offer, which can be multiple messages
        // buffered in 8 KiB chunks.
        loop {
            let mut response = match server
                .recv(&mut self.write, Some(&mut self.server_parameters))
                .await
            {
                Ok(msg) => msg,
                Err(err) => {
                    server.wait_available().await;
                    let mut msg = String::with_capacity(64);
                    use std::fmt::Write;
                    let _ = write!(
                        msg,
                        "server recv failed during client {} roundtrip: {:?}",
                        self.addr, err
                    );
                    server.mark_bad(&msg);
                    return Err(err);
                }
            };

            // Advance batch DFA cursor and insert synthetic ParseComplete messages
            // in exact batch_operations order (including trailing ParseSkipped on Flush).
            if !self.prepared.batch_operations.is_empty() {
                let is_final_chunk = !server.is_data_available();
                response = self.process_batch_responses(response, is_final_chunk);
            }

            // Insert pending CloseComplete messages after last CloseComplete from server
            if self.prepared.pending_close_complete > 0 {
                let (new_response, inserted) = insert_close_complete_after_last_close_complete(
                    response,
                    self.prepared.pending_close_complete,
                );
                response = new_response;
                self.prepared.pending_close_complete -= inserted;
            }

            // Debug log: server -> client (after all modifications to show what client actually receives)
            log_server_to_client(&self.addr_str, server.get_process_id(), &response);

            // Fast path: early release check before expensive operations
            // This is the most common case in transaction mode
            // Don't use fast_release when there are pending prepared statement operations
            // to avoid protocol violations if client disconnects before receiving the response
            if can_fast_release
                && !server.is_data_available()
                && !server.in_transaction()
                && !server.in_copy_mode()
                && !server.is_async()
                && self.prepared.skipped_parses.is_empty()
                && self.prepared.pending_close_complete == 0
            {
                self.client_last_messages_in_tx.put(&response[..]);
                break;
            }

            // Write response to client
            self.stats.active_write();
            if let Err(err_write) = write_all_flush(&mut self.write, &response).await {
                warn!(
                    "[{}@{} #c{}] write to client failed pid={}: {err_write}",
                    self.username,
                    self.pool_name,
                    self.connection_id,
                    server.get_process_id()
                );
                server.wait_available().await;
                if server.is_async() || server.in_copy_mode() {
                    server.mark_bad(
                        format!(
                            "failed to flush response to client {}: {:?}",
                            self.addr, err_write
                        )
                        .as_str(),
                    );
                    return Err(err_write);
                }
            }

            self.stats.active_idle();

            // Early exit check
            if !server.is_data_available() {
                break;
            }
        }

        Ok(())
    }
}
