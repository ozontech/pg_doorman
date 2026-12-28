use crate::extended::helpers::{get_session, parse_datarow_fields};
use crate::pg_connection::PgConnection;
use crate::world::DoormanWorld;
use cucumber::{given, then, when};
use jwt::{Header, PKeyWithDigest, SignWithKey, Token};
use openssl::hash::MessageDigest;
use openssl::pkey::PKey;
use openssl::rsa::Rsa;
use serde::Serialize;
use std::collections::HashMap;
use std::io::Write;
use std::time::{SystemTime, UNIX_EPOCH};
use tempfile::NamedTempFile;

/// Generates an RSA keypair and stores its paths in `world.vars`.
/// The public key file stem is the Talos `kid`.
#[given(regex = r"^keypair '(.+)' generated for talos with kid '(.+)'$")]
pub async fn generate_keypair(world: &mut DoormanWorld, name: String, kid: String) {
    let rsa = Rsa::generate(2048).expect("failed to generate RSA keypair");

    let mut priv_file = NamedTempFile::new().expect("priv tempfile");
    priv_file
        .write_all(&rsa.private_key_to_pem().expect("private pem"))
        .expect("write priv pem");
    priv_file.flush().expect("flush priv pem");

    let pub_dir = tempfile::tempdir().expect("pub dir");
    let pub_path = pub_dir.path().join(format!("{kid}.pem"));
    std::fs::write(&pub_path, rsa.public_key_to_pem().expect("public pem")).expect("write pub pem");

    let upper = name.to_uppercase();
    world.vars.insert(
        format!("{upper}_PUBKEY_PATH"),
        pub_path.to_str().unwrap().to_string(),
    );
    world.vars.insert(
        format!("{upper}_PRIVKEY_PATH"),
        priv_file.path().to_str().unwrap().to_string(),
    );
    world.vars.insert(format!("{upper}_KID"), kid);

    world.talos_pub_keys.push(pub_dir);
    world.talos_priv_keys.push(priv_file);
}

#[given(expr = "the next Talos token is issued by {string}")]
async fn talos_issuer(world: &mut DoormanWorld, issuer: String) {
    world.vars.insert("TALOS_NEXT_ISSUER".into(), issuer);
}

#[given(expr = "the next Talos session supplies application_name {string}")]
async fn talos_application_name(world: &mut DoormanWorld, name: String) {
    world
        .vars
        .insert("TALOS_NEXT_APPLICATION_NAME".into(), name);
}

/// Log in as the token issuer, or as `talos` for service tokens.
/// Any auth error fails the step.
#[when(
    regex = r#"^we open Talos session '([^']+)' as client_id '([^']+)' role '([^']+)' database '([^']+)' signed with '([^']+)'$"#
)]
pub async fn open_talos_session(
    world: &mut DoormanWorld,
    session_name: String,
    client_id: String,
    role: String,
    database: String,
    keypair_name: String,
) {
    let upper = keypair_name.to_uppercase();
    let priv_path = world
        .vars
        .get(&format!("{upper}_PRIVKEY_PATH"))
        .expect("keypair not generated; missing Given step")
        .clone();
    let kid = world
        .vars
        .get(&format!("{upper}_KID"))
        .expect("kid not stored")
        .clone();

    let issuer = world.vars.remove("TALOS_NEXT_ISSUER");
    let username = issuer.as_deref().filter(|s| !s.is_empty()).unwrap_or("talos");
    let token = build_talos_jwt(
        &client_id,
        &role,
        &database,
        &priv_path,
        &kid,
        issuer.as_deref(),
    );

    let doorman_port = world.doorman_port.expect("pg_doorman not started");
    let addr = format!("127.0.0.1:{doorman_port}");

    let mut conn = PgConnection::connect(&addr)
        .await
        .expect("failed to connect to pg_doorman");
    let app_name = world.vars.remove("TALOS_NEXT_APPLICATION_NAME");
    let extra = app_name.as_deref().map(|name| ("application_name", name));
    conn.send_startup_with_params(username, &database, extra.as_slice())
        .await
        .expect("failed to send startup");
    conn.authenticate(username, &token)
        .await
        .expect("Talos authentication failed");

    world.named_sessions.insert(session_name, conn);
}

#[then(
    expr = "pg_stat_activity shows application_name {string} for session {string} on shared backend {string}"
)]
async fn check_talos_activity(
    world: &mut DoormanWorld,
    expected: String,
    session: String,
    backend: String,
) {
    let conn = get_session(&mut world.named_sessions, &session);
    // Read both fields in one checkout so a replacement backend cannot mask a leak.
    conn.send_simple_query(
        "SELECT pid, application_name FROM pg_stat_activity WHERE pid = pg_backend_pid()",
    )
    .await
    .unwrap();
    let messages = conn.read_all_messages_until_ready().await.unwrap();
    let mut rows = messages.iter().filter(|(kind, _)| *kind == 'D');
    let (_, row) = rows
        .next()
        .unwrap_or_else(|| panic!("no activity row: {messages:?}"));
    assert!(rows.next().is_none());
    let fields = parse_datarow_fields(row);
    assert_eq!(fields.len(), 2);
    assert_eq!(fields[1], expected, "session {session}");
    let pid = world
        .vars
        .entry(format!("TALOS_BACKEND_{backend}"))
        .or_insert_with(|| fields[0].clone());
    assert_eq!(*pid, fields[0], "session {session} used another backend");
}

#[derive(Serialize)]
struct BddTalosRoles<'a> {
    roles: Vec<&'a str>,
}

#[derive(Serialize)]
struct BddTalosClaims<'a> {
    exp: u64,
    nbf: u64,
    #[serde(rename = "clientId")]
    client_id: &'a str,
    #[serde(rename = "issuedByUser", skip_serializing_if = "Option::is_none")]
    issuer: Option<&'a str>,
    resource_access: HashMap<String, BddTalosRoles<'a>>,
}

fn build_talos_jwt(
    client_id: &str,
    role: &str,
    database: &str,
    priv_path: &str,
    kid: &str,
    issuer: Option<&str>,
) -> String {
    let priv_pem = std::fs::read_to_string(priv_path).expect("read priv");
    let rsa = Rsa::private_key_from_pem(priv_pem.as_bytes()).expect("rsa from pem");
    let pkey = PKey::from_rsa(rsa).expect("pkey from rsa");
    let signer = PKeyWithDigest {
        digest: MessageDigest::sha256(),
        key: pkey,
    };

    let header = Header {
        algorithm: jwt::AlgorithmType::Rs256,
        key_id: Some(kid.to_string()),
        type_: Some(jwt::header::HeaderType::JsonWebToken),
        content_type: None,
    };

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_secs();

    let mut resource_access = HashMap::new();
    resource_access.insert(
        format!("postgres.local:{database}"),
        BddTalosRoles { roles: vec![role] },
    );

    let claims = BddTalosClaims {
        exp: now + 60,
        nbf: now.saturating_sub(5),
        client_id,
        issuer,
        resource_access,
    };

    Token::new(header, claims)
        .sign_with_key(&signer)
        .expect("sign jwt")
        .as_str()
        .to_string()
}
