use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use bytes::{BufMut, BytesMut};
use dashmap::DashMap;
use openssl::asn1::Asn1Time;
use openssl::hash::MessageDigest;
use openssl::nid::Nid;
use openssl::pkey::PKey;
use openssl::rsa::Rsa;
use openssl::x509::{X509Builder, X509NameBuilder};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;
use tokio::time::timeout;
use tokio_native_tls::TlsAcceptor;

use pg_doorman::client::client_entrypoint;
use pg_doorman::pool::{ClientServerMap, ConnectionPool};

static TEST_HARNESS_LOCK: Mutex<()> = Mutex::const_new(());
static NEXT_CONN_ID: AtomicU64 = AtomicU64::new(1);

fn make_tls_acceptor() -> TlsAcceptor {
    let rsa = Rsa::generate(2048).unwrap();
    let pkey = PKey::from_rsa(rsa).unwrap();

    let mut name = X509NameBuilder::new().unwrap();
    name.append_entry_by_nid(Nid::COMMONNAME, "127.0.0.1")
        .unwrap();
    let name = name.build();

    let mut builder = X509Builder::new().unwrap();
    builder.set_version(2).unwrap();
    builder.set_subject_name(&name).unwrap();
    builder.set_issuer_name(&name).unwrap();
    builder.set_pubkey(&pkey).unwrap();
    let not_before = Asn1Time::days_from_now(0).unwrap();
    let not_after = Asn1Time::days_from_now(30).unwrap();
    builder.set_not_before(&not_before).unwrap();
    builder.set_not_after(&not_after).unwrap();
    builder.sign(&pkey, MessageDigest::sha256()).unwrap();
    let cert = builder.build();

    let cert_pem = cert.to_pem().unwrap();
    let key_pem = pkey.private_key_to_pem_pkcs8().unwrap();
    let identity = native_tls::Identity::from_pkcs8(&cert_pem, &key_pem).unwrap();
    TlsAcceptor::from(native_tls::TlsAcceptor::new(identity).unwrap())
}

fn fe_startup(user: &str, database: &str) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&196608_i32.to_be_bytes());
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

fn fe_query(sql: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(6 + sql.len());
    out.push(b'Q');
    out.extend_from_slice(&((sql.len() + 5) as i32).to_be_bytes());
    out.extend_from_slice(sql.as_bytes());
    out.push(0);
    out
}

fn be_msg(code: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + payload.len());
    out.push(code);
    out.extend_from_slice(&((payload.len() + 4) as i32).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

fn be_param_status(name: &str, val: &str) -> Vec<u8> {
    let mut p = Vec::new();
    p.extend_from_slice(name.as_bytes());
    p.push(0);
    p.extend_from_slice(val.as_bytes());
    p.push(0);
    be_msg(b'S', &p)
}

async fn read_be_msg(stream: &mut TcpStream) -> Option<(u8, Vec<u8>)> {
    let code = match stream.read_u8().await {
        Ok(c) => c,
        Err(_) => return None,
    };
    let len = stream.read_i32().await.ok()?;
    assert!(len >= 4, "invalid msg len {len}");
    let mut body = vec![0u8; (len - 4) as usize];
    stream.read_exact(&mut body).await.ok()?;
    Some((code, body))
}

async fn run_mock_tls_pg(
    mut raw: TcpStream,
    acceptor: TlsAcceptor,
    pid: i32,
    drop_after_begin: Arc<AtomicBool>,
) {
    // 1. PostgreSQL SSLRequest (len=8, code=80877103) -> reply 'S'
    let ssl_len = match raw.read_i32().await {
        Ok(l) => l,
        Err(_) => return,
    };
    let ssl_code = match raw.read_i32().await {
        Ok(c) => c,
        Err(_) => return,
    };
    assert_eq!((ssl_len, ssl_code), (8, 80877103));
    if raw.write_all(b"S").await.is_err() {
        return;
    }

    let mut tls = match acceptor.accept(raw).await {
        Ok(s) => s,
        Err(_) => return,
    };

    // 2. StartupMessage over TLS
    let len = match tls.read_i32().await {
        Ok(l) if l >= 8 => l as usize,
        _ => return,
    };
    let mut startup = vec![0u8; len - 4];
    if tls.read_exact(&mut startup).await.is_err() {
        return;
    }

    let mut init = BytesMut::new();
    init.put_slice(&be_msg(b'R', &0_i32.to_be_bytes()));
    init.put_slice(&be_param_status("server_version", "19.0"));
    init.put_slice(&be_param_status("client_encoding", "UTF8"));
    init.put_slice(&be_param_status("DateStyle", "ISO, MDY"));
    init.put_slice(&be_param_status("TimeZone", "UTC"));
    init.put_slice(&be_param_status("standard_conforming_strings", "on"));
    init.put_slice(&be_param_status("application_name", "tls_idle_test"));
    let mut kd = Vec::with_capacity(8);
    kd.extend_from_slice(&pid.to_be_bytes());
    kd.extend_from_slice(&7777_i32.to_be_bytes());
    init.put_slice(&be_msg(b'K', &kd));
    init.put_slice(&be_msg(b'Z', b"I"));
    if tls.write_all(&init).await.is_err() {
        return;
    }
    let _ = tls.flush().await;

    let mut in_tx = false;
    loop {
        let code = match tls.read_u8().await {
            Ok(c) => c,
            Err(_) => return,
        };
        let flen = match tls.read_i32().await {
            Ok(l) if l >= 4 => l as usize,
            _ => return,
        };
        let mut body = vec![0u8; flen - 4];
        if tls.read_exact(&mut body).await.is_err() {
            return;
        }
        if code == b'X' {
            return;
        }
        if code == b'Q' {
            let sql = String::from_utf8_lossy(&body)
                .trim_end_matches('\0')
                .trim()
                .to_uppercase();
            if sql.starts_with("BEGIN") {
                in_tx = true;
                let mut reply = BytesMut::new();
                reply.put_slice(&be_msg(b'C', b"BEGIN\0"));
                reply.put_slice(&be_msg(b'Z', b"T"));
                let _ = tls.write_all(&reply).await;
                let _ = tls.flush().await;
                if drop_after_begin.load(Ordering::Relaxed) {
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    let _ = tls.shutdown().await;
                    return;
                }
            } else if sql.starts_with("COMMIT") {
                in_tx = false;
                let mut reply = BytesMut::new();
                reply.put_slice(&be_msg(b'C', b"COMMIT\0"));
                reply.put_slice(&be_msg(b'Z', b"I"));
                let _ = tls.write_all(&reply).await;
                let _ = tls.flush().await;
            } else {
                let pid_bytes = pid.to_string().into_bytes();
                let mut row = Vec::new();
                row.extend_from_slice(&1_i16.to_be_bytes());
                row.extend_from_slice(&(pid_bytes.len() as i32).to_be_bytes());
                row.extend_from_slice(&pid_bytes);
                let mut reply = BytesMut::new();
                reply.put_slice(&be_msg(b'D', &row));
                reply.put_slice(&be_msg(b'C', b"SELECT 1\0"));
                reply.put_slice(&be_msg(b'Z', if in_tx { b"T" } else { b"I" }));
                let _ = tls.write_all(&reply).await;
                let _ = tls.flush().await;
            }
        }
    }
}

async fn start_tls_harness(drop_after_begin: Arc<AtomicBool>) -> SocketAddr {
    let acceptor = make_tls_acceptor();
    let pg_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let pg_port = pg_listener.local_addr().unwrap().port();

    tokio::spawn(async move {
        let mut next_pid = 9000_i32;
        while let Ok((stream, _)) = pg_listener.accept().await {
            let _ = stream.set_nodelay(true);
            let pid = next_pid;
            next_pid += 1;
            let acc = acceptor.clone();
            let flag = drop_after_begin.clone();
            tokio::spawn(run_mock_tls_pg(stream, acc, pid, flag));
        }
    });

    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    let cfg_toml = format!(
        r#"
[general]
host = "127.0.0.1"
port = {proxy_port}
admin_username = "admin"
admin_password = "admin"
pg_hba.content = "host all all 127.0.0.1/32 trust"
prepared_statements = false
server_tls_mode = "require"

[pools.p0]
server_host = "127.0.0.1"
server_port = {pg_port}
server_database = "p0"
pool_mode = "transaction"
cleanup_server_connections = true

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
        "pg_doorman_tls_idle_{}_{}.toml",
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

    tokio::spawn(async move {
        while let Ok((stream, _)) = proxy_listener.accept().await {
            let _ = stream.set_nodelay(true);
            let map = client_server_map.clone();
            let cid = NEXT_CONN_ID.fetch_add(1, Ordering::Relaxed);
            tokio::spawn(async move {
                let _ = client_entrypoint(stream, map, false, None, None, cid).await;
            });
        }
    });

    proxy_addr
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tls_backend_survives_over_100ms_idle_in_transaction() {
    let _guard = TEST_HARNESS_LOCK.lock().await;
    let drop_flag = Arc::new(AtomicBool::new(false));
    let proxy_addr = start_tls_harness(drop_flag).await;

    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    client
        .write_all(&fe_startup("postgres", "p0"))
        .await
        .unwrap();
    loop {
        let (code, _) = timeout(Duration::from_secs(3), read_be_msg(&mut client))
            .await
            .unwrap()
            .unwrap();
        if code == b'Z' {
            break;
        }
    }

    // Enter transaction over TLS 1.3 backend.
    client.write_all(&fe_query("BEGIN")).await.unwrap();
    loop {
        let (code, body) = timeout(Duration::from_secs(3), read_be_msg(&mut client))
            .await
            .unwrap()
            .unwrap();
        assert_ne!(code, b'E', "unexpected BEGIN error: {body:?}");
        if code == b'Z' {
            assert_eq!(body, b"T");
            break;
        }
    }

    // Pause 250 ms (> 100 ms threshold in wait_for_next_message) so server_readable()
    // + check_server_alive() run against the TLS 1.3 backend!
    tokio::time::sleep(Duration::from_millis(250)).await;

    client.write_all(&fe_query("SELECT 1")).await.unwrap();
    let mut saw_row = false;
    loop {
        let (code, body) = timeout(Duration::from_secs(3), read_be_msg(&mut client))
            .await
            .unwrap()
            .expect("TLS backend falsely killed while idle > 100 ms in transaction");
        assert_ne!(
            code,
            b'E',
            "TLS backend falsely marked dead: {:?}",
            String::from_utf8_lossy(&body)
        );
        if code == b'D' {
            saw_row = true;
        }
        if code == b'Z' {
            assert_eq!(body, b"T");
            break;
        }
    }
    assert!(saw_row);

    client.write_all(&fe_query("COMMIT")).await.unwrap();
    loop {
        let (code, body) = timeout(Duration::from_secs(3), read_be_msg(&mut client))
            .await
            .unwrap()
            .unwrap();
        if code == b'Z' {
            assert_eq!(body, b"I");
            break;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dead_tls_backend_idle_in_transaction_emits_terminal_error_without_rfq() {
    let _guard = TEST_HARNESS_LOCK.lock().await;
    let drop_flag = Arc::new(AtomicBool::new(true));
    let proxy_addr = start_tls_harness(drop_flag).await;

    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    client
        .write_all(&fe_startup("postgres", "p0"))
        .await
        .unwrap();
    loop {
        let (code, _) = timeout(Duration::from_secs(3), read_be_msg(&mut client))
            .await
            .unwrap()
            .unwrap();
        if code == b'Z' {
            break;
        }
    }

    client.write_all(&fe_query("BEGIN")).await.unwrap();
    loop {
        let (code, body) = timeout(Duration::from_secs(3), read_be_msg(&mut client))
            .await
            .unwrap()
            .unwrap();
        if code == b'Z' {
            assert_eq!(body, b"T");
            break;
        }
    }

    // Backend drops TLS connection 40 ms after BEGIN; after the 100 ms idle threshold,
    // pg_doorman must emit FATAL 08006 ('E') and close immediately WITHOUT sending
    // a bogus trailing ReadyForQuery ('Z' / 0x5a).
    let (code, body) = timeout(Duration::from_secs(3), read_be_msg(&mut client))
        .await
        .unwrap()
        .expect("expected FATAL 08006 ErrorResponse");
    assert_eq!(code, b'E');
    assert!(
        String::from_utf8_lossy(&body).contains("08006"),
        "expected SQLSTATE 08006, got {:?}",
        String::from_utf8_lossy(&body)
    );

    let trailing = timeout(Duration::from_secs(2), read_be_msg(&mut client))
        .await
        .unwrap();
    assert!(
        trailing.is_none(),
        "terminal 08006 disconnect must not emit trailing ReadyForQuery (0x5a), got {trailing:?}"
    );
}
