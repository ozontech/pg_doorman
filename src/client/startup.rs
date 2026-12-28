use bytes::{Buf, BufMut, BytesMut};
use log::error;
use std::ffi::CStr;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tokio::io::{split, AsyncReadExt, BufReader, ReadHalf, WriteHalf};
use tokio::net::TcpStream;

use crate::auth::authenticate_with_fallback;
use crate::auth::hba::CheckResult;
use crate::auth::talos::{
    extract_talos_token, log_talos_routing, resolve_talos_user, ExtractTalosTokenResult,
    TalosParsedToken,
};
use crate::config::{check_hba, config_arc, get_config, Talos};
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
pub(crate) enum ClientConnectionType {
    Startup,
    Tls,
    CancelQuery,
}

enum ValidateTalosTokenResult {
    Valid(TalosParsedToken),
    Invalid(Error),
    NotToken(Error),
    Malformed,
    NotUTF,
}
enum TalosAuth {
    Skipped,
    Fallback(Vec<u8>),
    Authenticated { user_issued: bool },
}

/// Handle the first message the client sends.
pub(crate) async fn get_startup<S>(
    stream: &mut S,
) -> Result<(ClientConnectionType, BytesMut), Error>
where
    S: tokio::io::AsyncRead + std::marker::Unpin + tokio::io::AsyncWrite,
{
    // Get startup message length.
    let len = match stream.read_i32().await {
        Ok(len) => len,
        Err(_) => return Err(Error::ClientBadStartup),
    };

    // Validate message length: minimum is 8 bytes (4 for length field + 4 for protocol code).
    // Also reject negative or excessively large lengths to prevent overflow/DoS.
    if !(8..=8 * 1024).contains(&len) {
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
        // Client is requesting SSL (TLS).
        SSL_REQUEST_CODE => Ok((ClientConnectionType::Tls, bytes)),

        // Client wants to use plain text, requesting regular startup.
        PROTOCOL_VERSION_NUMBER => Ok((ClientConnectionType::Startup, bytes)),

        // Client is requesting to cancel a running query (plain text connection).
        CANCEL_REQUEST_CODE => Ok((ClientConnectionType::CancelQuery, bytes)),

        REQUEST_GSSENCMODE_CODE => {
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
    Client<
        ReadHalf<tokio_native_tls::TlsStream<TcpStream>>,
        WriteHalf<tokio_native_tls::TlsStream<TcpStream>>,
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
        }

        Ok((ClientConnectionType::CancelQuery, bytes)) => {
            CANCEL_CONNECTION_COUNTER.fetch_add(1, Ordering::Relaxed);
            let (read, write) = split(stream);
            // Continue with cancel query request.
            Client::cancel(read, write, addr, bytes, client_server_map).await
        }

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

        // This parameter is mandatory by the protocol.
        let username_from_parameters = match parameters.get("user") {
            Some(user) => user,
            None => {
                return Err(Error::ClientError(
                    "Missing 'user' parameter in connection string. Please specify a username in your connection string.".into(),
                ))
            }
        };

        let pool_name = parameters
            .get("database")
            .unwrap_or(username_from_parameters)
            .to_string();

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
        let admin = matches!(pool_name.as_str(), "pgdoorman" | "pgbouncer");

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

        let talos_result = Self::try_authenticate_talos(
            &mut read,
            &mut write,
            &mut client_identifier,
            admin,
            &config_arc().talos,
        )
        .await?;
        let (password_response, use_app_name_from_talos_token) = match talos_result {
            TalosAuth::Skipped => (None, false),
            TalosAuth::Fallback(password) => (Some(password), false),
            TalosAuth::Authenticated { user_issued } => (None, user_issued),
        };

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
        let auth_outcome = authenticate_with_fallback(
            &mut read,
            &mut write,
            admin,
            &mut client_identifier,
            &pool_name,
            username_from_parameters,
            password_response,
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

        // A verified Talos issuer overrides the application's name supplied by the client
        if use_app_name_from_talos_token
            && !auth_outcome.operator_managed_keys.as_ref().is_some_and(
                |keys| keys.contains("application_name"))
        {
            server_parameters.set_param("application_name", &client_identifier.application_name, true);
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

    /// Only a plain password can be passed on to PAM. Token failures are terminal.
    async fn try_authenticate_talos(
        read: &mut S,
        write: &mut T,
        client_identifier: &mut ClientIdentifier,
        admin: bool,
        talos: &Talos,
    ) -> Result<TalosAuth, Error> {
        if client_identifier.hba_md5 != CheckResult::Allow
            && client_identifier.hba_scram != CheckResult::Allow
        {
            return Ok(TalosAuth::Skipped);
        }

        if admin {
            return Ok(TalosAuth::Skipped);
        }

        let username = &client_identifier.username;
        if !talos.matches_username(username) {
            return Ok(TalosAuth::Skipped);
        }

        plain_password_challenge(write).await?;
        let password = read_password(read).await?;
        let token = match Self::validate_talos_token(username, &password, talos).await {
            ValidateTalosTokenResult::Malformed => {
                error_response_terminal(
                    write,
                    "Invalid Talos token format. Token must be a nonempty null-terminated string.",
                    "28P01").await?;
                return Err(Error::AuthError(
                    format!("Failed to convert Talos token to string for user: {username}. Token must be null-terminated.")));
            }
            // not UTF, fallback to PAM is impossible
            ValidateTalosTokenResult::NotUTF => {
                error_response_terminal(
                    write,
                    "Invalid Talos token format. Token must be valid UTF-8 text.",
                    "28P01").await?;
                return Err(Error::AuthError(
                    format!("Failed to parse Talos token as UTF-8 for user: {username}")));
            }
            // not a token
            ValidateTalosTokenResult::NotToken(e) => {
                if talos.allow_auth_fallback {
                    log::debug!("[talos] user {username} password response cannot be recognized as Talos token, trying fallback");
                    return Ok(TalosAuth::Fallback(password));
                }
                error_response_terminal(
                    write,
                    "Invalid Talos token.",
                    "28P01").await?;
                return Err(Error::AuthError(
                    format!("Invalid Talos token from user {username}: {e:?}")));
            }
            // invalid token
            ValidateTalosTokenResult::Invalid(e) => {
                error_response_terminal(
                    write,
                    "Talos authentication failed",
                    "28000").await?;
                return Err(Error::AuthError(
                    format!("Talos authentication failed for {username}: {e:?}")));
            }
            // valid token
            ValidateTalosTokenResult::Valid(token) => token,
        };

        let resolved = resolve_talos_user(
            &client_identifier.pool_name,
            &token.client_id,
            &token.iss_by_user,
            token.role,
            crate::pool::static_pool_exists,
        );
        log_talos_routing(
            &token.client_id,
            &client_identifier.pool_name,
            &token.iss_by_user,
            token.role,
            &resolved,
        );
        let user_issued = !token.iss_by_user.is_empty();
        client_identifier.application_name = if user_issued {token.iss_by_user} else {token.client_id};
        client_identifier.username = resolved.username;
        client_identifier.is_talos = true;
        Ok(TalosAuth::Authenticated {user_issued})
    }

    async fn validate_talos_token(
        username: &str,
        talos_token_response: &[u8],
        talos: &Talos,
    ) -> ValidateTalosTokenResult {
        use ExtractTalosTokenResult::*;

        // response sanity
        let Ok(token) = CStr::from_bytes_with_nul(talos_token_response) else {
            return ValidateTalosTokenResult::Malformed;
        };
        if token.is_empty() {
            return ValidateTalosTokenResult::Malformed;
        }
        let Ok(talos_token) = token.to_str() else {
            return ValidateTalosTokenResult::NotUTF;
        };

        match extract_talos_token(username,talos_token, &talos.databases).await {
            // valid token
            ValidToken(token) => ValidateTalosTokenResult::Valid(token),
            // not a token
            NotToken(err) => {
                ValidateTalosTokenResult::NotToken(err)
            }
            // invalid token
            NoKid(err) | NoSuchKey(err) | VerifyFail(err) | AuthorizeFail(err) => {
                ValidateTalosTokenResult::Invalid(err)
            }
        }
    }

    /// Handle cancel request.
    pub async fn cancel(
        read: S,
        write: T,
        addr: std::net::SocketAddr,
        mut bytes: BytesMut, // The rest of the startup message.
        client_server_map: ClientServerMap,
    ) -> Result<Client<S, T>, Error> {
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
mod talos_tests {
    use super::*;
    use base64::prelude::{Engine, BASE64_URL_SAFE_NO_PAD};

    use crate::auth::talos::test_utils::{
        assert_fatal_response, billing_claims, password_packet, TestKey, PASSWORD_CHALLENGE,
    };
    use serde_json::{json, Value};

    #[track_caller]
    fn assert_client_unchanged(
        client: &ClientIdentifier,
        username: &str,
        application_name: &str,
        case: &str,
    ) {
        assert!(!client.is_talos, "{case}");
        assert_eq!(client.username, username, "{case}");
        assert_eq!(client.application_name, application_name, "{case}");
        assert_eq!(client.pool_name, "billing", "{case}");
    }

    async fn authenticate_signed_token(
        username: &str,
        claims: Value,
        signing_key: &TestKey,
        trusted_key: &TestKey,
        allow_auth_fallback: bool,
    ) -> (Result<TalosAuth, Error>, ClientIdentifier, Vec<u8>) {
        let mut token = signing_key.sign(claims, trusted_key.kid()).into_bytes();
        token.push(0);
        let packet = password_packet(&token);
        let talos = Talos {
            username: "*".into(),
            databases: vec!["billing".into()],
            allow_auth_fallback,
            ..Talos::default()
        };
        let mut client = ClientIdentifier::new("client-app", username, "billing", "localhost");
        client.hba_scram = CheckResult::Allow;
        let mut read = packet.as_slice();
        let mut write = Vec::new();
        trusted_key.load().await;
        let result =
            Client::try_authenticate_talos(&mut read, &mut write, &mut client, false, &talos).await;
        trusted_key.unload().await;
        assert!(read.is_empty());
        (result, client, write)
    }

    #[tokio::test]
    async fn authenticated_talos_distinguishes_user_and_service_tokens() {
        let key = TestKey::generate();
        for (issuer, expected_name, expected_user_issued) in [
            (Some("alice"), "alice", true),
            (Some("Иван"), "Иван", true),
            (Some("alice@example.com"), "alice@example.com", true),
            (Some("alice smith"), "alice smith", true),
            (Some("gsmolkin"), "gsmolkin", true),
            (None, "billing-api", false),
            (Some(""), "billing-api", false),
        ] {
            let mut claims = billing_claims(&["analyst"]);
            if let Some(user) = issuer {
                claims["issuedByUser"] = user.into();
            }
            let username = issuer.filter(|name| !name.is_empty()).unwrap_or("talos");
            let (result, client, write) =
                authenticate_signed_token(username, claims, &key, &key, true).await;
            assert!(matches!(
                result.unwrap(),
                TalosAuth::Authenticated { user_issued } if user_issued == expected_user_issued
            ));
            assert!(client.is_talos);
            assert_eq!(client.username, "analyst");
            assert_eq!(client.application_name, expected_name);
            assert_eq!(write, PASSWORD_CHALLENGE);
        }
    }

    #[tokio::test]
    async fn issuer_username_mismatch_never_triggers_pam_fallback() {
        let key = TestKey::generate();
        for enabled in [false, true] {
            let case = format!("issuer mismatch, fallback={enabled}");
            let mut claims = billing_claims(&["analyst"]);
            claims["issuedByUser"] = json!("bob");
            let (result, client, write) =
                authenticate_signed_token("alice", claims, &key, &key, enabled).await;
            assert!(matches!(result, Err(Error::AuthError(_))), "{case}");
            assert_client_unchanged(&client, "alice", "client-app", &case);
            assert_fatal_response(&write, "28000", &case);
        }
    }

    #[tokio::test]
    async fn explicit_null_issuer_authenticates_as_service_token() {
        let key = TestKey::generate();
        for enabled in [true, false] {
            let case = format!("issuedByUser=null, fallback={enabled}");
            let mut claims = billing_claims(&["analyst"]);
            claims["issuedByUser"] = Value::Null;
            let (result, client, write) =
                authenticate_signed_token("talos", claims, &key, &key, enabled).await;
            assert!(
                matches!(result, Ok(TalosAuth::Authenticated { user_issued: false })),
                "{case}"
            );
            assert!(client.is_talos, "{case}");
            assert_eq!(client.username, "analyst", "{case}");
            assert_eq!(client.application_name, "billing-api", "{case}");
            assert_eq!(write, PASSWORD_CHALLENGE, "{case}");
        }
    }

    #[tokio::test]
    async fn non_string_issuers_follow_unparseable_credential_policy() {
        let key = TestKey::generate();
        // Non-null values must still be strings.
        for issuer in [json!(42), json!(true), json!([]), json!({})] {
            for enabled in [false, true] {
                let case = format!("issuedByUser={issuer}, fallback={enabled}");
                let mut claims = billing_claims(&["analyst"]);
                claims["issuedByUser"] = issuer.clone();
                let (result, client, write) =
                    authenticate_signed_token("talos", claims, &key, &key, enabled).await;
                assert_client_unchanged(&client, "talos", "client-app", &case);
                if enabled {
                    assert!(matches!(result, Ok(TalosAuth::Fallback(_))), "{case}");
                    assert_eq!(write, PASSWORD_CHALLENGE, "{case}");
                } else {
                    assert!(matches!(result, Err(Error::AuthError(_))), "{case}");
                    assert_fatal_response(&write, "28P01", &case);
                }
            }
        }
    }

    #[tokio::test]
    async fn fallback_rejects_invalid_signed_tokens() {
        let key = TestKey::generate();
        let other_key = TestKey::generate();
        let mut expired = billing_claims(&["analyst"]);
        expired["exp"] = json!(1);
        let mut future = billing_claims(&["analyst"]);
        future["nbf"] = json!(future["exp"].as_u64().unwrap() - 60);
        let mut missing_exp = billing_claims(&["analyst"]);
        missing_exp.as_object_mut().unwrap().remove("exp");
        let unsupported = billing_claims(&["unsupported"]);
        let mut other_db = billing_claims(&["analyst"]);
        other_db["resource_access"] = json!({"postgres:inventory": {"roles": ["analyst"]}});
        let mut invalid_issuer = billing_claims(&["analyst"]);
        invalid_issuer["issuedByUser"] = json!("alice\0bob");
        let mut nul_only = billing_claims(&["analyst"]);
        nul_only["issuedByUser"] = json!("\0");

        for (case, claims, signer) in [
            (
                "invalid signature",
                billing_claims(&["analyst"]),
                &other_key,
            ),
            ("expired", expired, &key),
            ("future nbf", future, &key),
            ("missing exp", missing_exp, &key),
            ("unsupported role", unsupported, &key),
            ("no matching database", other_db, &key),
            ("NUL in issuer", invalid_issuer, &key),
            ("NUL-only issuer", nul_only, &key),
        ] {
            let (result, client, write) =
                authenticate_signed_token("talos", claims, signer, &key, true).await;
            assert!(matches!(result, Err(Error::AuthError(_))), "{case}");
            assert_client_unchanged(&client, "talos", "client-app", case);
            assert_fatal_response(&write, "28000", case);
        }
    }

    #[tokio::test]
    async fn fallback_to_pam_reuses_single_password_response() {
        use crate::auth::mocks::{PamStub, PAM_STUB};
        use crate::pool::retain::build_auth_test_pool;

        enum Expected {
            RejectedByTalos,
            RejectedBeforePam,
            RejectedByPam,
            AuthenticatedByPam,
        }

        struct TestCase {
            name: &'static str,
            fallback_enabled: bool,
            pool_user: &'static str,
            dynamic: bool,
            pam_service: Option<&'static str>,
            pam_available: bool,
            expected: Expected,
        }

        let working = TestCase {
            name: "PAM accepted",
            fallback_enabled: true,
            pool_user: "alice",
            dynamic: false,
            pam_service: Some("test-pam"),
            pam_available: true,
            expected: Expected::AuthenticatedByPam,
        };
        let packet = password_packet(b"secret\0");
        for test in [
            TestCase {
                name: "fallback disabled",
                fallback_enabled: false,
                expected: Expected::RejectedByTalos,
                ..working
            },
            TestCase {
                name: "PAM unavailable",
                pam_available: false,
                expected: Expected::RejectedByPam,
                ..working
            },
            TestCase {
                name: "PAM unconfigured",
                pam_service: None,
                expected: Expected::RejectedBeforePam,
                ..working
            },
            TestCase {
                name: "dynamic pool",
                dynamic: true,
                expected: Expected::RejectedBeforePam,
                ..working
            },
            TestCase {
                name: "missing static pool for alice",
                pool_user: "bob",
                expected: Expected::RejectedBeforePam,
                ..working
            },
            working,
        ] {
            let case = test.name;
            let talos = Talos {
                username: "alice".into(),
                allow_auth_fallback: test.fallback_enabled,
                ..Talos::default()
            };
            let mut client = ClientIdentifier::new("app", "alice", "billing", "localhost");
            client.hba_md5 = CheckResult::Allow;
            client.hba_scram = CheckResult::NotMatched;
            let mut read = packet.as_slice();
            let mut write = Vec::new();
            let mut pool = build_auth_test_pool("billing", test.pool_user);
            // Without PAM, falling through to MD5 would send a second challenge.
            pool.settings.user.password = "md500000000000000000000000000000000".into();
            pool.settings.user.auth_pam_service = test.pam_service.map(str::to_owned);
            let stub = PamStub {
                pool,
                dynamic: test.dynamic,
                available: test.pam_available,
                calls: Default::default(),
            };
            PAM_STUB
                .scope(stub, async {
                    let result = Client::try_authenticate_talos(
                        &mut read,
                        &mut write,
                        &mut client,
                        false,
                        &talos,
                    )
                    .await;
                    assert!(read.is_empty(), "{case}");
                    assert_client_unchanged(&client, "alice", "app", case);

                    let (expect_pam_call, expect_success) = match test.expected {
                        Expected::RejectedByTalos => {
                            assert!(matches!(result, Err(Error::AuthError(_))), "{case}");
                            assert_fatal_response(&write, "28P01", case);
                            assert!(
                                PAM_STUB.with(|stub| stub.calls.borrow().is_empty()),
                                "{case}"
                            );
                            return;
                        }
                        Expected::RejectedBeforePam => (false, false),
                        Expected::RejectedByPam => (true, false),
                        Expected::AuthenticatedByPam => (true, true),
                    };

                    let Ok(TalosAuth::Fallback(password)) = result else {
                        panic!("{case}: expected Talos fallback");
                    };
                    assert_eq!(password, b"secret\0", "{case}");
                    let outcome = authenticate_with_fallback(
                        &mut read,
                        &mut write,
                        false,
                        &mut client,
                        "billing",
                        "alice",
                        Some(password),
                    )
                    .await;
                    assert_client_unchanged(&client, "alice", "app", case);

                    let calls = PAM_STUB.with(|stub| stub.calls.take());
                    if expect_pam_call {
                        assert_eq!(
                            calls,
                            [("test-pam".into(), "alice".into(), "secret".into())],
                            "{case}"
                        );
                    } else {
                        assert!(calls.is_empty(), "{case}");
                    }
                    if expect_success {
                        outcome.unwrap();
                        assert_eq!(write, PASSWORD_CHALLENGE, "{case}");
                    } else {
                        assert!(matches!(outcome, Err(Error::AuthError(_))), "{case}");
                        assert_fatal_response(&write, "28P01", case);
                    }
                })
                .await;
        }
    }

    #[tokio::test]
    async fn unparseable_credentials_are_returned_only_when_fallback_is_enabled() {
        let header = BASE64_URL_SAFE_NO_PAD.encode(r#"{"alg":"RS256","kid":"missing"}"#);
        let missing_claims = format!("{header}.e30.AAAA\0");
        for (case, body) in [
            ("one dot", b"pass.word\0".as_slice()),
            ("multiple dots", b"my.secret.password\0"),
            ("malformed token", b"bad.header.signature\0"),
            ("truncated token", b"eyJraWQiOiJtaXNzaW5nIn0.e30\0"),
            ("missing Talos claims", missing_claims.as_bytes()),
        ] {
            let packet = password_packet(body);
            for enabled in [false, true] {
                let talos = Talos {
                    username: "*".into(),
                    allow_auth_fallback: enabled,
                    ..Talos::default()
                };
                let mut client = ClientIdentifier::new("app", "alice", "billing", "localhost");
                client.hba_scram = CheckResult::Allow;
                let mut read = packet.as_slice();
                let mut write = Vec::new();
                let result = Client::try_authenticate_talos(
                    &mut read,
                    &mut write,
                    &mut client,
                    false,
                    &talos,
                )
                .await;
                assert!(read.is_empty(), "{case}");
                assert_client_unchanged(&client, "alice", "app", case);
                if enabled {
                    assert!(
                        matches!(result.unwrap(), TalosAuth::Fallback(password) if password == body),
                        "{case}"
                    );
                    assert_eq!(write, PASSWORD_CHALLENGE, "{case}");
                } else {
                    assert!(matches!(result, Err(Error::AuthError(_))), "{case}");
                    assert_fatal_response(&write, "28P01", case);
                }
            }
        }
    }

    #[tokio::test]
    async fn fallback_rejects_key_errors_and_invalid_password_messages() {
        let talos = Talos {
            username: "*".into(),
            allow_auth_fallback: true,
            ..Talos::default()
        };
        let header = BASE64_URL_SAFE_NO_PAD.encode(r#"{"alg":"RS256","kid":"missing"}"#);
        let claims = BASE64_URL_SAFE_NO_PAD.encode(r#"{"clientId":"test","resource_access":{}}"#);
        let unknown_key = format!("{header}.{claims}.AAAA\0");
        let no_kid = BASE64_URL_SAFE_NO_PAD.encode(r#"{"alg":"RS256"}"#);
        let missing_key_id = format!("{no_kid}.{claims}.AAAA\0");
        assert!(matches!(
            Client::<&[u8], Vec<u8>>::validate_talos_token("alice", unknown_key.as_bytes(), &talos)
                .await,
            ValidateTalosTokenResult::Invalid(Error::JWTPubKey(_))
        ));

        for (case, body, sqlstate) in [
            ("unknown key", unknown_key.as_bytes(), "28000"),
            ("missing kid", missing_key_id.as_bytes(), "28000"),
            ("missing NUL", b"secret", "28P01"),
            ("embedded NUL", b"secret\0extra\0", "28P01"),
            ("empty password", b"\0", "28P01"),
            ("invalid UTF-8", b"secret\xff\0", "28P01"),
        ] {
            let mut client = ClientIdentifier::new("app", "alice", "billing", "localhost");
            client.hba_scram = CheckResult::Allow;
            let packet = password_packet(body);
            let mut read = packet.as_slice();
            let mut write = Vec::new();
            let result =
                Client::try_authenticate_talos(&mut read, &mut write, &mut client, false, &talos)
                    .await;
            assert!(matches!(result, Err(Error::AuthError(_))), "{case}");
            assert!(read.is_empty(), "{case}");
            assert_client_unchanged(&client, "alice", "app", case);
            assert_fatal_response(&write, sqlstate, case);
        }
    }

    #[tokio::test]
    async fn talos_requires_explicit_md5_or_scram_allow() {
        use CheckResult::{Allow, Deny, NotMatched, Trust};

        let packet = password_packet(b"secret\0");
        let scram_decisions = [Allow, Trust, Deny, NotMatched];
        for (md5, expected_attempts) in [
            (Allow, [true, true, true, true]),
            (Trust, [true, false, false, false]),
            (Deny, [true, false, false, false]),
            (NotMatched, [true, false, false, false]),
        ] {
            for (scram, attempt) in scram_decisions.into_iter().zip(expected_attempts) {
                for allow_auth_fallback in [false, true] {
                    let case =
                        format!("md5={md5:?}, scram={scram:?}, fallback={allow_auth_fallback}");
                    let talos = Talos {
                        allow_auth_fallback,
                        ..Talos::default()
                    };
                    let mut client = ClientIdentifier::new("app", "talos", "billing", "localhost");
                    client.hba_md5 = md5;
                    client.hba_scram = scram;
                    let mut read = packet.as_slice();
                    let mut write = Vec::new();
                    let result = Client::try_authenticate_talos(
                        &mut read,
                        &mut write,
                        &mut client,
                        false,
                        &talos,
                    )
                    .await;

                    assert_client_unchanged(&client, "talos", "app", &case);
                    if !attempt {
                        assert!(matches!(result, Ok(TalosAuth::Skipped)), "{case}");
                        assert_eq!(read, packet, "{case}");
                        assert!(write.is_empty(), "{case}");
                        continue;
                    }

                    assert!(read.is_empty(), "{case}");
                    if allow_auth_fallback {
                        assert!(
                            matches!(result, Ok(TalosAuth::Fallback(body)) if body == b"secret\0"),
                            "{case}"
                        );
                        assert_eq!(write, PASSWORD_CHALLENGE, "{case}");
                    } else {
                        assert!(matches!(result, Err(Error::AuthError(_))), "{case}");
                        assert_fatal_response(&write, "28P01", &case);
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn admin_always_skips_talos_without_consuming_the_password() {
        for username in ["alice", "*"] {
            for allow_auth_fallback in [false, true] {
                let talos = Talos {
                    username: username.into(),
                    allow_auth_fallback,
                    ..Talos::default()
                };
                let mut client = ClientIdentifier::new("app", "alice", "pgdoorman", "localhost");
                client.hba_md5 = CheckResult::Allow;
                let packet = password_packet(b"secret\0");
                let mut read = packet.as_slice();
                let mut write = Vec::new();

                let response = Client::try_authenticate_talos(
                    &mut read,
                    &mut write,
                    &mut client,
                    true,
                    &talos,
                )
                .await
                .unwrap();

                assert!(matches!(response, TalosAuth::Skipped));
                assert_eq!(read, packet);
                assert!(write.is_empty());
                assert!(!client.is_talos);
                assert_eq!(client.username, "alice");
                assert_eq!(client.application_name, "app");
            }
        }
    }

    #[tokio::test]
    async fn unmatched_user_keeps_the_normal_password_exchange() {
        let talos = Talos {
            allow_auth_fallback: true,
            ..Talos::default()
        };
        let mut client = ClientIdentifier::new("app", "alice", "billing", "localhost");
        client.hba_md5 = CheckResult::Allow;
        let mut write = Vec::new();
        let response = Client::try_authenticate_talos(
            &mut tokio::io::empty(),
            &mut write,
            &mut client,
            false,
            &talos,
        )
        .await
        .unwrap();
        assert!(matches!(response, TalosAuth::Skipped));
        assert!(write.is_empty());
        assert!(!client.is_talos);
    }
}
