use bytes::{Buf, BufMut, BytesMut};
use log::error;
use std::ffi::CStr;
use std::str;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tokio::io::{split, AsyncReadExt, BufReader, ReadHalf, WriteHalf};
use tokio::net::TcpStream;

use crate::auth::authenticate;
use crate::auth::hba::CheckResult;
use crate::auth::talos::{extract_talos_token, log_talos_routing, resolve_talos_user};
use crate::config::{check_hba, get_config};
use crate::errors::{ClientIdentifier, Error};
use crate::messages::constants::*;
use crate::messages::{
    error_response_terminal, parse_startup, plain_password_challenge, read_password,
    ready_for_query, write_all_flush,
};
use crate::pool::ClientServerMap;
use crate::server::ServerParameters;
use crate::stats::{ClientStats, CANCEL_CONNECTION_COUNTER};
use crate::transport::ClientTransport;

use super::buffer_pool::PooledBuffer;
use super::core::{Client, PreparedStatementState};

/// Type of connection received from client.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ClientConnectionType {
    Startup,
    Tls,
    CancelQuery,
    /// Client closed the socket cleanly before sending any startup bytes
    /// (e.g., load-balancer TCP health probe or `sslmode=require` disconnect after `'N'`).
    CleanEof,
}

/// Maximum permitted StartupMessage packet length in bytes (including the 4-byte length field).
const MAX_STARTUP_PACKET_LEN: i32 = 8 * 1024;

/// Handle the first message the client sends.
pub(crate) async fn get_startup<S>(
    stream: &mut S,
) -> Result<(ClientConnectionType, BytesMut), Error>
where
    S: tokio::io::AsyncRead + std::marker::Unpin + tokio::io::AsyncWrite,
{
    // Read the 4-byte startup length prefix while distinguishing a clean 0-byte EOF
    // (e.g., load-balancer TCP health probe) from a truncated 1..3-byte header.
    let mut len_buf = [0u8; 4];
    let mut read_so_far = 0usize;
    while read_so_far < len_buf.len() {
        match stream.read(&mut len_buf[read_so_far..]).await {
            Ok(0) => {
                if read_so_far == 0 {
                    log::debug!("Client closed connection cleanly before sending StartupMessage");
                    return Ok((ClientConnectionType::CleanEof, BytesMut::new()));
                }
                return Err(Error::ProtocolSyncError(format!(
                    "Truncated client startup header: received {read_so_far} of 4 bytes before EOF"
                )));
            }
            Ok(n) => read_so_far += n,
            Err(_) => return Err(Error::ClientBadStartup),
        }
    }
    let len = i32::from_be_bytes(len_buf);

    // Validate message length strictly BEFORE allocating the packet buffer:
    // minimum is 8 bytes (4 for length field + 4 for protocol code),
    // maximum is MAX_STARTUP_PACKET_LEN (8 KiB) to prevent OOM DoS.
    if !(8..=MAX_STARTUP_PACKET_LEN).contains(&len) {
        return Err(Error::ClientBadStartup);
    }

    // Get the rest of the message.
    let mut startup = vec![0u8; (len - 4) as usize];
    match stream.read_exact(&mut startup).await {
        Ok(_) => (),
        Err(_) => return Err(Error::ClientBadStartup),
    };

    let mut bytes = BytesMut::from(&startup[..]);
    let code = bytes.get_i32();

    match code {
        // Client is requesting SSL (TLS): exact 8-byte SSLRequest packet.
        SSL_REQUEST_CODE => {
            if !bytes.is_empty() {
                return Err(Error::ProtocolSyncError(format!(
                    "Invalid SSLRequest packet length: expected 8 bytes, got {len}"
                )));
            }
            Ok((ClientConnectionType::Tls, bytes))
        }

        // Client wants to use plain text, requesting regular startup.
        PROTOCOL_VERSION_NUMBER => Ok((ClientConnectionType::Startup, bytes)),

        // Client is requesting to cancel a running query (exact 16-byte v3.0 CancelRequest).
        CANCEL_REQUEST_CODE => {
            if bytes.len() != 8 {
                return Err(Error::ProtocolSyncError(format!(
                    "Invalid CancelRequest packet length: expected 16 bytes, got {len}"
                )));
            }
            Ok((ClientConnectionType::CancelQuery, bytes))
        }

        REQUEST_GSSENCMODE_CODE => {
            if !bytes.is_empty() {
                return Err(Error::ProtocolSyncError(format!(
                    "Invalid GSSENCRequest packet length: expected 8 bytes, got {len}"
                )));
            }
            // Rejecting client request for GSSENCMODE.
            let mut no = BytesMut::new();
            no.put_u8(b'G');
            write_all_flush(stream, &no).await?;
            Err(Error::AuthError("GSSENCMODE is unsupported".to_string()))
        }

        // Something else, probably something is wrong, and it's not our fault,
        // e.g. badly implemented Postgres client.
        _ => Err(Error::ProtocolSyncError(format!(
            "Unexpected startup code: {code}"
        ))),
    }
}

/// Handle TLS connection negotiation.
pub async fn startup_tls(
    stream: TcpStream,
    client_server_map: ClientServerMap,
    admin_only: bool,
    tls_acceptor: tokio_native_tls::TlsAcceptor,
    connection_id: u64,
) -> Result<
    Option<
        Client<
            ReadHalf<tokio_native_tls::TlsStream<TcpStream>>,
            WriteHalf<tokio_native_tls::TlsStream<TcpStream>>,
        >,
    >,
    Error,
> {
    // Negotiate TLS.
    let addr = match stream.peer_addr() {
        Ok(addr) => addr,
        Err(err) => {
            return Err(Error::SocketError(format!(
                "Failed to get peer address: {err:?}"
            )));
        }
    };

    // Capture TCP fd before TLS wrapping — needed for migration
    #[cfg(unix)]
    let tcp_raw_fd = {
        use std::os::unix::io::AsRawFd;
        stream.as_raw_fd()
    };

    let mut stream = match tls_acceptor.accept(stream).await {
        Ok(stream) => stream,

        // TLS negotiation failed.
        Err(err) => {
            crate::web::metrics::record_listener_rejection("tls_handshake_fail");
            error!("TLS negotiation failed: {err}");
            return Err(Error::TlsError);
        }
    };

    // TLS negotiation successful.
    // Continue with regular startup using encrypted connection.
    match get_startup::<tokio_native_tls::TlsStream<TcpStream>>(&mut stream).await {
        // Got good startup message, proceeding like normal except we
        // are encrypted now.
        Ok((ClientConnectionType::Startup, bytes)) => {
            #[cfg(unix)]
            let raw_fd = Some(tcp_raw_fd);
            // SSL* pointer for TLS migration — only with vendored patched OpenSSL on Linux
            #[cfg(all(target_os = "linux", feature = "tls-migration"))]
            let ssl_ptr = Some(crate::client::core::SslRawPtr(
                stream.get_ref().ssl_raw_ptr(),
            ));
            let (read, write) = split(stream);

            Client::startup(
                read,
                write,
                ClientTransport::Tcp {
                    peer: addr,
                    ssl: true,
                },
                bytes,
                client_server_map,
                admin_only,
                connection_id,
                #[cfg(unix)]
                raw_fd,
                #[cfg(all(unix, feature = "tls-migration"))]
                ssl_ptr,
            )
            .await
            .map(Some)
        }

        Ok((ClientConnectionType::CancelQuery, bytes)) => {
            CANCEL_CONNECTION_COUNTER.fetch_add(1, Ordering::Relaxed);
            let (read, write) = split(stream);
            // Continue with cancel query request.
            Client::cancel(read, write, addr, bytes, client_server_map)
                .await
                .map(Some)
        }

        Ok((ClientConnectionType::CleanEof, _)) => Ok(None),

        Ok((ClientConnectionType::Tls, _)) => {
            crate::web::metrics::record_listener_rejection("protocol_error");
            Err(Error::ProtocolSyncError("Bad postgres client (tls)".into()))
        }

        Err(err) => {
            crate::web::metrics::record_listener_rejection("invalid_startup");
            Err(err)
        }
    }
}

fn resolve_startup_identity(
    parameters: &std::collections::HashMap<String, String>,
) -> Result<(&str, String), Error> {
    // Match PostgreSQL `ProcessStartupPacket` (`backend_startup.c`): an omitted or
    // empty `user` is rejected, and an omitted or empty `database` defaults to `user`.
    let username = match parameters.get("user").filter(|u| !u.is_empty()) {
        Some(user) => user.as_str(),
        None => {
            return Err(Error::ClientError(
                "Missing 'user' parameter in connection string. Please specify a username in your connection string.".into(),
            ))
        }
    };

    let pool_name = parameters
        .get("database")
        .filter(|d| !d.is_empty())
        .map_or(username, String::as_str)
        .to_string();

    Ok((username, pool_name))
}

impl<S, T> Client<S, T>
where
    S: tokio::io::AsyncRead + std::marker::Unpin,
    T: tokio::io::AsyncWrite + std::marker::Unpin,
{
    /// Handle Postgres client startup after TLS negotiation is complete
    /// or over plain text.
    #[allow(clippy::too_many_arguments)]
    pub async fn startup(
        mut read: S,
        mut write: T,
        transport: ClientTransport,
        bytes: BytesMut, // The rest of the startup message.
        client_server_map: ClientServerMap,
        admin_only: bool,
        connection_id: u64,
        #[cfg(unix)] raw_fd: Option<std::os::unix::io::RawFd>,
        #[cfg(all(unix, feature = "tls-migration"))] ssl_ptr: Option<super::core::SslRawPtr>,
    ) -> Result<Client<S, T>, Error> {
        // Unix sockets have no peer address; we pin a sentinel loopback
        // value into the Client struct so the many transaction-level log
        // lines that interpolate `self.addr` keep compiling. A follow-up
        // refactor should replace this with a typed PeerAddress field.
        let addr = match transport {
            ClientTransport::Tcp { peer, .. } => peer,
            ClientTransport::Unix => {
                std::net::SocketAddr::from((std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 0))
            }
        };
        let use_tls = transport.is_tls();
        let parameters = parse_startup(bytes)?;
        let (username_from_parameters, pool_name) = resolve_startup_identity(&parameters)?;

        let application_name = match parameters.get("application_name") {
            Some(application_name) => application_name,
            None => "pg_doorman",
        };

        let mut client_identifier = ClientIdentifier::new(
            application_name,
            username_from_parameters,
            &pool_name,
            transport.peer_display().as_str(),
        );
        client_identifier.hba_md5 =
            check_hba(&transport, "md5", username_from_parameters, &pool_name);
        client_identifier.hba_scram = check_hba(
            &transport,
            "scram-sha-256",
            username_from_parameters,
            &pool_name,
        );
        {
            // If md5 or scram is allowed, we can try to authenticate with Talos.
            let hba_ok = client_identifier.hba_md5 == CheckResult::Allow
                || client_identifier.hba_scram == CheckResult::Allow;
            if username_from_parameters == TALOS_USERNAME && hba_ok {
                plain_password_challenge(&mut write).await?;
                let talos_token_response = read_password(&mut read).await?;
                let talos_token_with_nul = match str::from_utf8(&talos_token_response) {
                    Ok(token) => token,
                    Err(_) => {
                        error_response_terminal(
                            &mut write,
                            "Invalid Talos token format. Token must be valid UTF-8 text.",
                            "3D000",
                        )
                        .await?;
                        return Err(Error::AuthError(format!(
                            "Failed to parse Talos token as UTF-8 for user: {TALOS_USERNAME}"
                        )));
                    }
                };
                let talos_token = match CStr::from_bytes_until_nul(talos_token_with_nul.as_ref()) {
                    Ok(token) => match token.to_str() {
                        Ok(s) => s.to_string(),
                        Err(_) => {
                            error_response_terminal(
                                &mut write,
                                "Invalid Talos token: contains non-UTF-8 bytes.",
                                "28000",
                            )
                            .await?;
                            return Err(Error::AuthError(
                                "Talos token contains non-UTF-8 bytes".to_string(),
                            ));
                        }
                    },
                    Err(_) => {
                        error_response_terminal(
                            &mut write,
                            "Invalid Talos token format. Token must be a null-terminated string.",
                            "3D000",
                        )
                        .await?;
                        return Err(Error::AuthError(format!(
                            "Failed to convert Talos token to string for user: {TALOS_USERNAME}. Token must be null-terminated."
                        )));
                    }
                };
                let talos_databases = get_config().talos.databases;
                let token = match extract_talos_token(talos_token, talos_databases).await {
                    Ok(token) => token,
                    Err(err) => {
                        error_response_terminal(
                            &mut write,
                            format!("Invalid Talos token: {err:?}").as_str(),
                            "3D000",
                        )
                        .await?;
                        return Err(Error::AuthError(format!("Invalid Talos token: {err:?}")));
                    }
                };
                let resolved = resolve_talos_user(
                    pool_name.as_str(),
                    &token.client_id,
                    token.role,
                    crate::pool::pool_exists,
                );
                log_talos_routing(&token.client_id, pool_name.as_str(), token.role, &resolved);
                client_identifier.application_name = token.client_id.clone();
                client_identifier.username = resolved.username;
                client_identifier.is_talos = true;
            }
        }

        let admin = ["pgdoorman", "pgbouncer"]
            .iter()
            .filter(|db| **db == pool_name)
            .count()
            == 1;

        // Kick any client that's not admin while we're in admin-only mode.
        if !admin && admin_only {
            error_response_terminal(
                &mut write,
                "is admin only mode: pooler is shut down now",
                "58006",
            )
            .await?;
            return Err(Error::ShuttingDown);
        }

        // Final HBA decision: if neither md5 nor scram is explicitly allowed or trusted,
        // the connection is not permitted by HBA. `Deny` indicates explicit `reject` rule,
        // while `NotMatched` means no rule matched.
        let hba_ok_final = matches!(
            client_identifier.hba_scram,
            CheckResult::Allow | CheckResult::Trust
        ) || matches!(
            client_identifier.hba_md5,
            CheckResult::Allow | CheckResult::Trust
        );
        if !hba_ok_final {
            error_response_terminal(
                &mut write,
                format!("Connection from {} to {}@{} (TLS: {}) is not permitted by HBA configuration. Please contact your database administrator.",
                        transport.peer_display(), username_from_parameters, pool_name, use_tls).as_str(),
                "28000"
            )
                .await?;
            crate::web::metrics::record_listener_rejection("hba");
            return Err(Error::HbaForbiddenError(format!(
                "Connection not permitted by HBA configuration for client: {} from {}",
                client_identifier,
                transport.peer_display()
            )));
        }

        // Derive process_id for Cancel Protocol from monotonic connection_id.
        // Wrapping is intentional: PostgreSQL uses 32-bit PIDs with the same
        // wrapping behavior. Sequential values give fewer collisions than random
        // at <50K concurrent clients. The random secret_key (below) provides
        // collision resistance after wrap-around (~2^31 connections).
        let process_id: i32 = connection_id as i32;
        let secret_key: i32 = rand::random();

        // Authenticate user
        let auth_outcome = authenticate(
            &mut read,
            &mut write,
            admin,
            &mut client_identifier,
            &pool_name,
            username_from_parameters,
        )
        .await?;
        let transaction_mode = auth_outcome.transaction_mode;
        let mut server_parameters = auth_outcome.server_parameters;
        let prepared_statements_enabled = auth_outcome.prepared_statements_enabled;

        // Merge safe client StartupMessage parameters into the client
        // snapshot. Configured startup_parameters win, because
        // the backend will run with those values. `startup = true`
        // keeps non-ParameterStatus GUCs such as search_path and role
        // available for checkout sync.
        for (key, value) in &parameters {
            if !crate::server::parameters::is_safe_client_startup_key(key) {
                continue;
            }
            if let Some(keys) = auth_outcome.operator_managed_keys.as_ref() {
                let canonical = crate::server::parameters::canonicalize_param_name(key.clone());
                if keys.contains(&canonical) {
                    continue;
                }
            }
            let _ = server_parameters.set_param(key.clone(), value.clone(), true);
        }
        let mut buf = BytesMut::new();
        {
            let mut auth_ok = BytesMut::with_capacity(9);
            auth_ok.put_u8(b'R');
            auth_ok.put_i32(8);
            auth_ok.put_i32(0);
            buf.put(auth_ok);
            let server_params_buf: BytesMut = (&server_parameters).into();
            buf.put(server_params_buf);
            let mut key_data = BytesMut::from(&b"K"[..]);
            key_data.put_i32(12);
            key_data.put_i32(process_id);
            key_data.put_i32(secret_key);
            buf.put(key_data);
            buf.put(ready_for_query(false));
        }
        write_all_flush(&mut write, &buf).await?;

        let stats = Arc::new(ClientStats::new(
            connection_id,
            client_identifier.application_name.as_str(),
            client_identifier.username.as_str(),
            &pool_name,
            addr.to_string().as_str(),
            crate::utils::clock::now(),
            use_tls,
        ));

        let config = get_config();
        let anon_cache_size =
            crate::pool::resolve_client_anon_cache_size(&pool_name, &config.general);
        Ok(Client {
            read: BufReader::new(read),
            write,
            addr_str: addr.to_string(),
            addr,
            read_buf: BytesMut::with_capacity(8192),
            buffer: PooledBuffer::new(),
            cancel_mode: false,
            transaction_mode,
            connection_id,
            secret_key,
            client_server_map,
            stats,
            admin,
            last_server_stats: None,
            connected_to_server: false,
            session_xact_start: None,
            pool_name,
            username: std::mem::take(&mut client_identifier.username),
            server_parameters,
            prepared: PreparedStatementState::new(prepared_statements_enabled, anon_cache_size),
            client_last_messages_in_tx: PooledBuffer::new(),
            max_memory_usage: config.general.max_memory_usage.as_bytes(),
            client_pending_begin: None,
            #[cfg(unix)]
            raw_fd,
            #[cfg(all(unix, feature = "tls-migration"))]
            ssl_ptr,
        })
    }

    /// Handle cancel request.
    pub async fn cancel(
        read: S,
        write: T,
        addr: std::net::SocketAddr,
        mut bytes: BytesMut, // The rest of the startup message.
        client_server_map: ClientServerMap,
    ) -> Result<Client<S, T>, Error> {
        if bytes.len() < 8 {
            return Err(Error::ProtocolSyncError(format!(
                "Truncated CancelRequest body: expected 8 bytes, got {}",
                bytes.len()
            )));
        }
        let target_process_id = bytes.get_i32();
        let target_secret_key = bytes.get_i32();
        // In cancel mode, connection_id stores the target's process_id for lookup.
        Ok(Client {
            read: BufReader::new(read),
            write,
            addr_str: addr.to_string(),
            addr,
            read_buf: BytesMut::with_capacity(8192),
            connection_id: target_process_id as u64,
            buffer: PooledBuffer::new(),
            cancel_mode: true,
            transaction_mode: false,
            secret_key: target_secret_key,
            client_server_map,
            stats: Arc::new(ClientStats::default()),
            admin: false,
            last_server_stats: None,
            pool_name: String::from("undefined"),
            username: String::from("undefined"),
            server_parameters: ServerParameters::new(),
            prepared: PreparedStatementState::default(),
            connected_to_server: false,
            session_xact_start: None,
            client_last_messages_in_tx: PooledBuffer::new(),
            max_memory_usage: 128 * 1024 * 1024,
            client_pending_begin: None,
            #[cfg(unix)]
            raw_fd: None,
            #[cfg(all(unix, feature = "tls-migration"))]
            ssl_ptr: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn get_startup_clean_eof_vs_truncated_header() {
        // Clean 0-byte EOF (e.g., load balancer TCP health probe) -> CleanEof (no error/metric noise)
        let (writer, mut reader) = tokio::io::duplex(64);
        drop(writer);
        let (kind, body) = get_startup(&mut reader).await.unwrap();
        assert_eq!(kind, ClientConnectionType::CleanEof);
        assert!(body.is_empty());

        // Truncated 2-byte header before EOF -> ProtocolSyncError
        let (mut writer, mut reader) = tokio::io::duplex(64);
        writer.write_all(&[0u8, 0u8]).await.unwrap();
        drop(writer);
        let err = get_startup(&mut reader).await.err().unwrap();
        assert!(matches!(err, Error::ProtocolSyncError(_)));
    }

    #[tokio::test]
    async fn get_startup_rejects_short_cancel_request_and_trailing_ssl_bytes_without_panic() {
        // 8-byte CancelRequest (missing pid + secret_key) must fail closed without panicking.
        let (mut writer, mut reader) = tokio::io::duplex(64);
        writer.write_all(&8_i32.to_be_bytes()).await.unwrap();
        writer
            .write_all(&CANCEL_REQUEST_CODE.to_be_bytes())
            .await
            .unwrap();
        drop(writer);
        let err = get_startup(&mut reader).await.err().unwrap();
        assert!(matches!(err, Error::ProtocolSyncError(_)));

        // Valid 16-byte CancelRequest succeeds with 8-byte payload.
        let (mut writer, mut reader) = tokio::io::duplex(64);
        writer.write_all(&16_i32.to_be_bytes()).await.unwrap();
        writer
            .write_all(&CANCEL_REQUEST_CODE.to_be_bytes())
            .await
            .unwrap();
        writer.write_all(&1234_i32.to_be_bytes()).await.unwrap();
        writer.write_all(&5678_i32.to_be_bytes()).await.unwrap();
        drop(writer);
        let (kind, body) = get_startup(&mut reader).await.unwrap();
        assert_eq!(kind, ClientConnectionType::CancelQuery);
        assert_eq!(body.len(), 8);

        // 12-byte SSLRequest (trailing garbage) must fail closed.
        let (mut writer, mut reader) = tokio::io::duplex(64);
        writer.write_all(&12_i32.to_be_bytes()).await.unwrap();
        writer
            .write_all(&SSL_REQUEST_CODE.to_be_bytes())
            .await
            .unwrap();
        writer.write_all(&0_i32.to_be_bytes()).await.unwrap();
        drop(writer);
        let err = get_startup(&mut reader).await.err().unwrap();
        assert!(matches!(err, Error::ProtocolSyncError(_)));
    }

    #[tokio::test]
    async fn get_startup_rejects_oversized_and_undersized_length_before_alloc() {
        for bad_len in [-1_i32, 0_i32, 7_i32, MAX_STARTUP_PACKET_LEN + 1, i32::MAX] {
            let (mut writer, mut reader) = tokio::io::duplex(64);
            writer.write_all(&bad_len.to_be_bytes()).await.unwrap();
            drop(writer);
            let err = get_startup(&mut reader).await.err().unwrap();
            assert!(
                matches!(err, Error::ClientBadStartup),
                "expected ClientBadStartup for len={bad_len}, got {err:?}"
            );
        }
    }

    #[test]
    fn resolve_startup_identity_defaults_empty_database_and_rejects_empty_user() {
        let mut payload = BytesMut::new();
        payload.extend_from_slice(b"user\0app_user\0database\0\0options\0\0\0");
        let params = parse_startup(payload).unwrap();
        assert_eq!(params.get("options").map(String::as_str), Some(""));
        let (user, pool_name) = resolve_startup_identity(&params).unwrap();
        assert_eq!(user, "app_user");
        assert_eq!(pool_name, "app_user");

        let mut raw = std::collections::HashMap::new();
        raw.insert("user".to_string(), "app_user".to_string());
        raw.insert("database".to_string(), String::new());
        let (user2, pool2) = resolve_startup_identity(&raw).unwrap();
        assert_eq!(user2, "app_user");
        assert_eq!(pool2, "app_user");

        raw.insert("user".to_string(), String::new());
        let err = resolve_startup_identity(&raw).unwrap_err();
        assert!(matches!(err, Error::ClientError(_)));
    }
}
