//! Shared fixtures for Talos claim and client startup tests.
use super::{load_talos_pub_key, TALOS_KEYS};
use jwt::{AlgorithmType, Header, PKeyWithDigest, SignWithKey, Token};
use openssl::{
    hash::MessageDigest,
    pkey::{PKey, Private},
    rsa::Rsa,
};
use serde_json::{json, Value};
use std::time::{SystemTime, UNIX_EPOCH};
use tempfile::NamedTempFile;

pub(crate) fn billing_claims(roles: &[&str]) -> Value {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    json!({
        "clientId": "billing-api",
        "exp": now + 3600,
        "resource_access": {"postgres:billing": {"roles": roles}}
    })
}

pub(crate) struct TestKey {
    signer: PKeyWithDigest<Private>,
    public: NamedTempFile,
}

impl TestKey {
    pub(crate) fn generate() -> Self {
        let key = PKey::from_rsa(Rsa::generate(2048).unwrap()).unwrap();
        let public = NamedTempFile::new().unwrap();
        std::fs::write(public.path(), key.public_key_to_pem().unwrap()).unwrap();
        let signer = PKeyWithDigest {
            key,
            digest: MessageDigest::sha256(),
        };
        Self { signer, public }
    }

    pub(crate) fn kid(&self) -> &str {
        self.public.path().file_stem().unwrap().to_str().unwrap()
    }

    pub(crate) async fn load(&self) {
        load_talos_pub_key(self.public.path().to_str().unwrap().into())
            .await
            .unwrap();
    }

    pub(crate) async fn unload(&self) {
        // Other tests may be using the registry concurrently.
        TALOS_KEYS.write().await.remove(self.kid());
    }

    /// Pass a different key's ID to exercise signature verification failures.
    pub(crate) fn sign(&self, claims: impl serde::Serialize, kid: &str) -> String {
        let header = Header {
            algorithm: AlgorithmType::Rs256,
            key_id: Some(kid.into()),
            ..Default::default()
        };
        Token::new(header, claims)
            .sign_with_key(&self.signer)
            .unwrap()
            .as_str()
            .to_owned()
    }
}

/// Preserve the exact body, including any missing or embedded NULs.
pub(crate) fn password_packet(body: &[u8]) -> Vec<u8> {
    let mut packet = vec![b'p'];
    packet.extend_from_slice(&(4 + body.len() as i32).to_be_bytes());
    packet.extend_from_slice(body);
    packet
}

pub(crate) const PASSWORD_CHALLENGE: &[u8] = b"R\0\0\0\x08\0\0\0\x03";

/// Expect exactly one cleartext challenge followed by one terminal ErrorResponse.
#[track_caller]
pub(crate) fn assert_fatal_response(response: &[u8], sqlstate: &str, case: &str) {
    let error = response
        .strip_prefix(PASSWORD_CHALLENGE)
        .and_then(|rest| rest.strip_prefix(b"E"))
        .unwrap_or_else(|| panic!("{case}: expected a challenge and an error"));
    let len = u32::from_be_bytes(error[..4].try_into().unwrap()) as usize;
    assert_eq!(len, error.len(), "{case}");
    let mut fields = error[4..].split(|&byte| byte == 0);
    assert!(fields.clone().any(|f| f == b"SFATAL"), "{case}");
    assert!(
        fields.any(|f| f.strip_prefix(b"C") == Some(sqlstate.as_bytes())),
        "{case}: expected SQLSTATE {sqlstate}"
    );
}
