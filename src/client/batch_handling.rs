//! Batch handling for PostgreSQL Extended Query Protocol.
//!
//! Tracks the exact sequential cursor over `batch_operations` to mirror
//! PostgreSQL's own `PostgresMain` execution order and inject synthetic
//! `ParseComplete` ('1') responses for cached/skipped `Parse` operations at
//! their exact protocol positions.
//!
//! Key invariants (PostgreSQL 19 `postgres.c:4578, 4839`):
//! - Each `ParseSkipped` before an operation that produces a response (including
//!   an `ErrorResponse` for that operation) already succeeded and emits `'1'`.
//! - Once `ErrorResponse` ('E') is observed, PostgreSQL sets `ignore_till_sync = true`
//!   and discards every subsequent message until `Sync` ('S'). Any `ParseSkipped`
//!   *after* the failing operation MUST NOT emit a synthetic `'1'`.
//! - On a `Flush` ('H') batch ending with `ParseSkipped` (no `'Z'` in server output),
//!   trailing `ParseSkipped` operations emit `'1'` on the final chunk (`is_final_chunk`).

use bytes::BytesMut;
use log::debug;

use super::core::{BatchOperation, Client, PreparedStatementState};

/// Static ParseComplete message: '1' (1 byte) + length 4 (4 bytes big-endian).
pub(crate) const PARSE_COMPLETE_MSG: [u8; 5] = [b'1', 0, 0, 0, 4];

/// Advance the batch DFA cursor for a single server response message, optionally
/// writing synthetic `ParseComplete` messages into `out` (when `out` is `Some`).
/// Returns `true` if the backend message itself should be forwarded to the client,
/// or `false` if it must be suppressed (e.g. `ParseComplete` for `BatchOperation::ParseInjected`).
fn step_batch_dfa(
    state: &mut PreparedStatementState,
    msg_type: char,
    mut out: Option<&mut BytesMut>,
) -> bool {
    let emit_leading_skipped = |state: &mut PreparedStatementState,
                                out: &mut Option<&mut BytesMut>| {
        if state.batch_aborted {
            return;
        }
        while matches!(
            state.batch_operations.get(state.batch_op_cursor),
            Some(BatchOperation::ParseSkipped { .. })
        ) {
            if let Some(buf) = out.as_mut() {
                buf.extend_from_slice(&PARSE_COMPLETE_MSG);
            }
            state.batch_op_cursor += 1;
        }
    };

    match msg_type {
        // Asynchronous / out-of-band messages do not correspond to a batch operation.
        'N' | 'S' | 'A' => {}

        // ParseComplete ('1') completes a ParseSent (forwarded) or ParseInjected (suppressed).
        '1' => {
            emit_leading_skipped(state, &mut out);
            match state.batch_operations.get(state.batch_op_cursor) {
                Some(BatchOperation::ParseSent { .. }) => {
                    state.batch_op_cursor += 1;
                }
                Some(BatchOperation::ParseInjected) => {
                    state.batch_op_cursor += 1;
                    return false;
                }
                _ => {}
            }
        }

        // BindComplete ('2') completes a Bind operation.
        '2' => {
            emit_leading_skipped(state, &mut out);
            if matches!(
                state.batch_operations.get(state.batch_op_cursor),
                Some(BatchOperation::Bind { .. })
            ) {
                state.batch_op_cursor += 1;
            }
        }

        // CloseComplete ('3') completes a Close operation.
        '3' => {
            emit_leading_skipped(state, &mut out);
            if matches!(
                state.batch_operations.get(state.batch_op_cursor),
                Some(BatchOperation::Close)
            ) {
                state.batch_op_cursor += 1;
            }
        }

        // ParameterDescription ('t') is the first of two responses for Describe Statement.
        't' => {
            emit_leading_skipped(state, &mut out);
            if matches!(
                state.batch_operations.get(state.batch_op_cursor),
                Some(BatchOperation::Describe { .. })
            ) {
                state.describe_got_param_desc = true;
            }
        }

        // RowDescription ('T') or NoData ('n') completes Describe Statement (after 't')
        // or Describe Portal.
        'T' | 'n' => {
            emit_leading_skipped(state, &mut out);
            match state.batch_operations.get(state.batch_op_cursor) {
                Some(BatchOperation::Describe { .. }) if state.describe_got_param_desc => {
                    state.describe_got_param_desc = false;
                    state.batch_op_cursor += 1;
                }
                Some(BatchOperation::DescribePortal) => {
                    state.batch_op_cursor += 1;
                }
                _ => {}
            }
        }

        // Streaming messages inside an Execute response: emit any leading ParseSkipped
        // before Execute starts, without advancing past Execute yet.
        'D' | 'H' | 'd' | 'c' => {
            emit_leading_skipped(state, &mut out);
        }

        // Terminal messages of an Execute response (CommandComplete, EmptyQueryResponse,
        // PortalSuspended, or CopyInResponse).
        'C' | 'I' | 's' | 'G' => {
            emit_leading_skipped(state, &mut out);
            if matches!(
                state.batch_operations.get(state.batch_op_cursor),
                Some(BatchOperation::Execute)
            ) {
                state.batch_op_cursor += 1;
            }
        }

        // ErrorResponse ('E'): emit any ParseSkipped that strictly preceded the failing
        // operation, then mark batch_aborted so subsequent ParseSkipped entries are suppressed
        // (matching PostgreSQL `ignore_till_sync = true`).
        'E' => {
            emit_leading_skipped(state, &mut out);
            state.batch_aborted = true;
            state.describe_got_param_desc = false;
        }

        // ReadyForQuery ('Z'): Sync point reached. Emit any trailing ParseSkipped if the
        // batch did not abort, then clear aborted flag.
        'Z' => {
            if !state.batch_aborted {
                emit_leading_skipped(state, &mut out);
            }
            state.batch_aborted = false;
            state.describe_got_param_desc = false;
        }

        _ => {}
    }

    true
}

/// Core DFA transformation operating directly on `PreparedStatementState`.
/// Separated from `Client` so unit tests can exercise all protocol edge cases directly.
pub(crate) fn process_batch_responses_state(
    state: &mut PreparedStatementState,
    response: BytesMut,
    is_final_chunk: bool,
) -> BytesMut {
    if state.batch_operations.is_empty() {
        return response;
    }

    let remaining_ops = state
        .batch_operations
        .get(state.batch_op_cursor..)
        .unwrap_or(&[]);
    let need_rewrite = remaining_ops.iter().any(|op| {
        matches!(
            op,
            BatchOperation::ParseSkipped { .. } | BatchOperation::ParseInjected
        )
    });

    if !need_rewrite {
        // Fast zero-allocation path: advance DFA cursor in place without copying response.
        let mut pos = 0;
        while pos + 5 <= response.len() {
            let msg_type = response[pos] as char;
            let msg_len = u32::from_be_bytes([
                response[pos + 1],
                response[pos + 2],
                response[pos + 3],
                response[pos + 4],
            ]) as usize;
            let msg_end = pos + 1 + msg_len;
            if msg_end > response.len() {
                break;
            }
            let _ = step_batch_dfa(state, msg_type, None);
            pos = msg_end;
        }
        return response;
    }

    let remaining_skipped = state.remaining_skipped_parse_count();
    let mut new_response = BytesMut::with_capacity(response.len() + remaining_skipped * 5);
    let mut pos = 0;

    while pos < response.len() {
        if pos + 5 > response.len() {
            new_response.extend_from_slice(&response[pos..]);
            break;
        }

        let msg_type = response[pos] as char;
        let msg_len = u32::from_be_bytes([
            response[pos + 1],
            response[pos + 2],
            response[pos + 3],
            response[pos + 4],
        ]) as usize;

        let msg_end = pos + 1 + msg_len;
        if msg_end > response.len() {
            new_response.extend_from_slice(&response[pos..]);
            break;
        }

        if step_batch_dfa(state, msg_type, Some(&mut new_response)) {
            new_response.extend_from_slice(&response[pos..msg_end]);
        }
        pos = msg_end;
    }

    // Flush ('H') responses do not end with ReadyForQuery ('Z'). On the final chunk
    // of a non-aborted batch, emit any trailing ParseSkipped operations now.
    if is_final_chunk && !state.batch_aborted {
        while matches!(
            state.batch_operations.get(state.batch_op_cursor),
            Some(BatchOperation::ParseSkipped { .. })
        ) {
            new_response.extend_from_slice(&PARSE_COMPLETE_MSG);
            state.batch_op_cursor += 1;
        }
    }

    new_response
}

impl<S, T> Client<S, T>
where
    S: tokio::io::AsyncRead + std::marker::Unpin,
    T: tokio::io::AsyncWrite + std::marker::Unpin,
{
    /// Advance the batch DFA cursor and inject synthetic `ParseComplete` messages
    /// at the exact protocol positions corresponding to `batch_operations`.
    pub(crate) fn process_batch_responses(
        &mut self,
        response: BytesMut,
        is_final_chunk: bool,
    ) -> BytesMut {
        if self.prepared.batch_operations.is_empty() {
            return response;
        }

        debug!(
            "[{}@{} #c{}] processing batch responses: cursor={}/{}, skipped_parses={}, final_chunk={}",
            self.username,
            self.pool_name,
            self.connection_id,
            self.prepared.batch_op_cursor,
            self.prepared.batch_operations.len(),
            self.prepared.skipped_parses.len(),
            is_final_chunk
        );

        process_batch_responses_state(&mut self.prepared, response, is_final_chunk)
    }

    /// Advance the batch DFA cursor when a large streaming backend message
    /// (`'D'`/`'d'`/`'V'`) starts via `ServerAvailable::LargeChunk`, returning any
    /// synthetic `ParseComplete` prefix that must be written ahead of the header.
    pub(crate) fn advance_batch_for_streaming_start(&mut self, msg_type: char) -> BytesMut {
        let mut prefix = BytesMut::new();
        if !self.prepared.batch_operations.is_empty() {
            let _ = step_batch_dfa(&mut self.prepared, msg_type, Some(&mut prefix));
        }
        prefix
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::core::{ParseCompleteTarget, SkippedParse};

    fn msg(code: u8, payload: &[u8]) -> Vec<u8> {
        let mut v = Vec::with_capacity(5 + payload.len());
        v.push(code);
        v.extend_from_slice(&((payload.len() + 4) as i32).to_be_bytes());
        v.extend_from_slice(payload);
        v
    }

    fn decode_codes(buf: &BytesMut) -> Vec<char> {
        let mut codes = Vec::new();
        let mut pos = 0;
        while pos + 5 <= buf.len() {
            codes.push(buf[pos] as char);
            let len = u32::from_be_bytes([buf[pos + 1], buf[pos + 2], buf[pos + 3], buf[pos + 4]])
                as usize;
            pos += 1 + len;
        }
        assert_eq!(pos, buf.len());
        codes
    }

    fn skipped(name: &str) -> SkippedParse {
        SkippedParse {
            statement_name: name.to_string(),
            target: ParseCompleteTarget::BindComplete,
            insert_at_beginning: false,
            has_bind: true,
        }
    }

    #[test]
    fn mixed_parse_sent_and_parse_skipped_flush_order() {
        let mut state = PreparedStatementState::new(true, 0);
        state.skipped_parses.push(skipped("DOORMAN_1"));
        state.batch_operations = vec![
            BatchOperation::ParseSent {
                statement_name: "DOORMAN_2".into(),
            },
            BatchOperation::Bind {
                statement_name: "DOORMAN_2".into(),
            },
            BatchOperation::DescribePortal,
            BatchOperation::Execute,
            BatchOperation::ParseSkipped {
                statement_name: "DOORMAN_1".into(),
            },
            BatchOperation::Bind {
                statement_name: "DOORMAN_1".into(),
            },
            BatchOperation::DescribePortal,
            BatchOperation::Execute,
        ];

        let mut raw = BytesMut::new();
        raw.extend_from_slice(&msg(b'1', &[]));
        raw.extend_from_slice(&msg(b'2', &[]));
        raw.extend_from_slice(&msg(b'T', &[]));
        raw.extend_from_slice(&msg(b'D', &[]));
        raw.extend_from_slice(&msg(b'C', b"SELECT 1\0"));
        raw.extend_from_slice(&msg(b'2', &[]));
        raw.extend_from_slice(&msg(b'T', &[]));
        raw.extend_from_slice(&msg(b'D', &[]));
        raw.extend_from_slice(&msg(b'C', b"SELECT 1\0"));

        let out = process_batch_responses_state(&mut state, raw, true);
        assert_eq!(
            decode_codes(&out),
            vec!['1', '2', 'T', 'D', 'C', '1', '2', 'T', 'D', 'C']
        );
        assert_eq!(state.remaining_expected_responses(), 0);
    }

    #[test]
    fn error_suppresses_following_parse_skipped_but_keeps_preceding() {
        let mut state = PreparedStatementState::new(true, 0);
        state.skipped_parses.push(skipped("DOORMAN_BEFORE"));
        state.skipped_parses.push(skipped("DOORMAN_AFTER"));
        state.batch_operations = vec![
            BatchOperation::ParseSkipped {
                statement_name: "DOORMAN_BEFORE".into(),
            },
            BatchOperation::Bind {
                statement_name: "DOORMAN_BEFORE".into(),
            },
            BatchOperation::Execute,
            BatchOperation::ParseSkipped {
                statement_name: "DOORMAN_AFTER".into(),
            },
            BatchOperation::Bind {
                statement_name: "DOORMAN_AFTER".into(),
            },
            BatchOperation::Execute,
        ];

        // Bind #1 fails with ErrorResponse; PG discards everything after until Sync -> Z.
        let mut raw = BytesMut::new();
        raw.extend_from_slice(&msg(b'E', b"SERROR\0\0"));
        raw.extend_from_slice(&msg(b'Z', b"I"));

        let out = process_batch_responses_state(&mut state, raw, true);
        assert_eq!(decode_codes(&out), vec!['1', 'E', 'Z']);
    }

    #[test]
    fn trailing_parse_skipped_emitted_on_final_flush_chunk() {
        let mut state = PreparedStatementState::new(true, 0);
        state.skipped_parses.push(skipped("DOORMAN_TAIL"));
        state.batch_operations = vec![
            BatchOperation::Bind {
                statement_name: "DOORMAN_1".into(),
            },
            BatchOperation::Execute,
            BatchOperation::ParseSkipped {
                statement_name: "DOORMAN_TAIL".into(),
            },
        ];

        // Chunk 1 (not final): BindComplete + DataRow
        let mut chunk1 = BytesMut::new();
        chunk1.extend_from_slice(&msg(b'2', &[]));
        chunk1.extend_from_slice(&msg(b'D', &[]));
        let out1 = process_batch_responses_state(&mut state, chunk1, false);
        assert_eq!(decode_codes(&out1), vec!['2', 'D']);

        // Chunk 2 (final, Flush -> no 'Z'): CommandComplete -> trailing '1' emitted
        let mut chunk2 = BytesMut::new();
        chunk2.extend_from_slice(&msg(b'C', b"SELECT 1\0"));
        let out2 = process_batch_responses_state(&mut state, chunk2, true);
        assert_eq!(decode_codes(&out2), vec!['C', '1']);
    }

    #[test]
    fn parse_injected_suppresses_proxy_internal_parse_complete() {
        let mut state = PreparedStatementState::new(true, 0);
        state.batch_operations = vec![
            BatchOperation::ParseSent {
                statement_name: "DOORMAN_1".into(),
            },
            BatchOperation::Bind {
                statement_name: "DOORMAN_1".into(),
            },
            BatchOperation::Execute,
            BatchOperation::ParseInjected,
            BatchOperation::Bind {
                statement_name: "DOORMAN_2".into(),
            },
            BatchOperation::Execute,
        ];
        assert_eq!(state.remaining_expected_responses(), 6);

        let mut raw = BytesMut::new();
        raw.extend_from_slice(&msg(b'1', &[])); // Q1 ParseComplete (forwarded)
        raw.extend_from_slice(&msg(b'2', &[])); // Q1 BindComplete
        raw.extend_from_slice(&msg(b'C', b"SELECT 1\0")); // Q1 CommandComplete
        raw.extend_from_slice(&msg(b'1', &[])); // ParseInjected ParseComplete (SUPPRESSED!)
        raw.extend_from_slice(&msg(b'2', &[])); // Q2 BindComplete
        raw.extend_from_slice(&msg(b'C', b"SELECT 1\0")); // Q2 CommandComplete
        raw.extend_from_slice(&msg(b'Z', b"I"));

        let out = process_batch_responses_state(&mut state, raw, true);
        assert_eq!(decode_codes(&out), vec!['1', '2', 'C', '2', 'C', 'Z']);
        assert_eq!(state.remaining_expected_responses(), 0);
    }
}
