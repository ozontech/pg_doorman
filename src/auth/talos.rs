use crate::errors::Error;
use jwt::{Header, PKeyWithDigest, RegisteredClaims, SignWithKey, Token, VerifyWithKey};
use once_cell::sync::Lazy;
use openssl::hash::MessageDigest;
use openssl::pkey::{PKey, Public};
use openssl::rsa::Rsa;
use serde_derive::{Deserialize, Serialize};
use std::cmp::PartialEq;
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::RwLock;

#[derive(Debug)]
pub enum ExtractTalosTokenResult {
    ValidToken(TalosParsedToken),
    // Not even looks like jwt token.
    NotToken(Error),
    /// jwt token, but "kid" field in header is missing or empty, so cannot be verified
    NoKid(Error),
    /// jwt token, but we have no key to verify it with
    NoSuchKey(Error),
    /// jwt token, but verification failed
    VerifyFail(Error),
    /// The verified token, but failed claim or role check.
    AuthorizeFail(Error),
}

pub static TALOS_KEYS: Lazy<RwLock<HashMap<String, PKeyWithDigest<Public>>>> =
    Lazy::new(|| RwLock::new(HashMap::new()));

pub async fn load_talos_pub_key(key_filename: String) -> Result<(), Error> {
    let key = Path::new(&key_filename)
        .file_stem()
        .ok_or_else(|| Error::AuthError(format!("can't create filepath: {key_filename}")))?;

    let key = key.to_str().ok_or_else(|| {
        Error::AuthError(format!("can't convert filepath to string: {key_filename}"))
    })?;

    let pub_key_data =
        fs::read_to_string(&key_filename).map_err(|err| Error::JWTPubKey(err.to_string()))?;

    let pub_key = PKey::public_key_from_pem(pub_key_data.as_ref())
        .map_err(|err| Error::JWTPubKey(err.to_string()))?;
    let rs256_public_key = PKeyWithDigest {
        digest: MessageDigest::sha256(),
        key: pub_key,
    };
    let mut guard_write = TALOS_KEYS.write().await;
    guard_write.insert(key.to_string(), rs256_public_key);
    Ok(())
}

/// Source used to choose a Talos pool user.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum TalosUserSource {
    /// Pool user equals the JWT `clientId`.
    Personal,
    /// Pool user is `srv-<clientId>`.
    ServicePool,
    /// Pool user is the max token role.
    MaxRole,
}

/// Pool user selected for a Talos client.
#[derive(Debug, Clone)]
pub struct TalosResolution {
    pub username: String,
    pub source: TalosUserSource,
}

#[derive(PartialEq, Eq, PartialOrd, Ord, Debug, Copy, Clone)]
pub enum Role {
    Analyst = 0,
    ReadOnly = 1,
    ReadWrite = 2,
    Owner = 3,
}

#[derive(Debug, PartialEq, Eq)]
pub struct RoleFromStr(());

impl FromStr for Role {
    type Err = RoleFromStr;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "owner" => Ok(Role::Owner),
            "read_write" => Ok(Role::ReadWrite),
            "read_only" => Ok(Role::ReadOnly),
            "analyst" => Ok(Role::Analyst),
            _ => Err(RoleFromStr(())),
        }
    }
}

pub fn talos_role_to_string(r: Role) -> String {
    match r {
        Role::Owner => "owner".to_string(),
        Role::ReadWrite => "read_write".to_string(),
        Role::ReadOnly => "read_only".to_string(),
        Role::Analyst => "analyst".to_string(),
    }
}

/// Returns true when `client_id` can be used in pool lookup and logs.
fn is_routable_client_id(client_id: &str) -> bool {
    !client_id.is_empty() && client_id.bytes().all(|b| b >= 0x20 && b != 0x7F)
}

/// Selects a Talos pool user: `clientId`, `srv-<clientId>`, then max role.
///
/// Invalid `clientId` is ignored for routing, not for authentication.
/// User-issued tokens must skip personal and service-account
/// pools and use the highest authorized role.
pub fn resolve_talos_user(
    pool_name: &str,
    client_id: &str,
    iss_by_user: &str,
    max_role: Role,
    pool_exists: impl Fn(&str, &str) -> bool,
) -> TalosResolution {
    if iss_by_user.is_empty() && is_routable_client_id(client_id) {
        if pool_exists(pool_name, client_id) {
            return TalosResolution {
                username: client_id.to_string(),
                source: TalosUserSource::Personal,
            };
        }
        let service_name_by_client_id = format!("srv-{client_id}");
        if pool_exists(pool_name, &service_name_by_client_id) {
            return TalosResolution {
                username: service_name_by_client_id,
                source: TalosUserSource::ServicePool,
            };
        }
        // `s2i|service_name` -> srv-service_name
        if let Some(parsed_service_name) = client_id.split('|').nth(1) {
            let service_account = format!("srv-{parsed_service_name}");

            if pool_exists(pool_name, &service_account) {
                return TalosResolution {
                    username: service_account,
                    source: TalosUserSource::ServicePool,
                };
            }
        }
    } else if iss_by_user.is_empty() && !client_id.is_empty() {
        log::warn!(
            "[talos] client_id {client_id:?} contains control characters; using max-role pool"
        );
    }
    TalosResolution {
        username: talos_role_to_string(max_role),
        source: TalosUserSource::MaxRole,
    }
}

/// Logs the Talos routing choice without token material.
pub fn log_talos_routing(client_id: &str, pool_name: &str, iss_by_user: &str, role: Role, resolved: &TalosResolution) {
    let route = match resolved.source {
        TalosUserSource::Personal => "personal_pool",
        TalosUserSource::ServicePool => "service_pool",
        TalosUserSource::MaxRole => "max_role",
    };
    log::info!(
        "[talos] auth: client_id={} pool={} role={} username={} route={} issued_by={:?}",
        client_id,
        pool_name,
        talos_role_to_string(role),
        resolved.username,
        route,
        if iss_by_user.is_empty() {"none"} else {iss_by_user}
    );
}

fn get_max_role(roles: Vec<String>) -> Result<Role, Error> {
    if roles.is_empty() {
        return Err(Error::AuthError("empty roles in talos token".to_string()));
    }

    roles
        .iter()
        .map(|role| {
            Role::from_str(role)
                .map_err(|_| Error::AuthError(format!("unsupported role: {role} in talos token")))
        })
        .collect::<Result<Vec<Role>, Error>>()?
        .into_iter()
        .max()
        .ok_or_else(|| Error::AuthError("can't find max role in talos token".to_string()))
}

#[derive(Serialize, Deserialize, Debug)]
struct TalosClaimsRoles {
    #[serde(rename = "roles")]
    roles: Vec<String>,
}
#[derive(Serialize, Deserialize, Debug)]
struct TalosClaims {
    #[serde(flatten)]
    default_claims: RegisteredClaims, // https://tools.ietf.org/html/rfc7519#page-9
    #[serde(rename = "clientId")]
    client_id: String,
    #[serde(default, rename = "issuedByUser")]
    iss_by_user: String,
    #[serde(rename = "resource_access")]
    resource_access: HashMap<String, TalosClaimsRoles>,
}

#[derive(Debug)]
pub struct TalosParsedToken {
    pub role: Role,
    pub client_id: String,
    #[allow(dead_code)]
    pub valid_until: u64,
    pub iss_by_user: String,
}

impl TalosClaims {
    fn validate(&self) -> Result<(), Error> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|e| Error::JWTValidate(format!("Failed to get current time: {e}")))?
            .as_secs();

        // Check not_before claim
        if let Some(not_before) = self.default_claims.not_before {
            if now < not_before {
                return Err(Error::JWTValidate(format!(
                    "Token not yet valid. Current time: {now}, valid from: {not_before}"
                )));
            }
        }

        // Check expiration claim
        match self.default_claims.expiration {
            Some(expiration) => {
                if now >= expiration {
                    return Err(Error::JWTValidate(format!(
                        "Token has expired. Current time: {now}, expired at: {expiration}"
                    )));
                }
            }
            None => {
                return Err(Error::JWTValidate(
                    "Token missing required expiration claim".into(),
                ));
            }
        }

        // sanity
        if self.iss_by_user.contains('\0') {
            return Err(Error::JWTValidate(
                "Token `issuedByUser` claim contains a null character".into(),
            ));
        }

        Ok(())
    }
}

/// Extracts the key identifier from the JWT header.
fn get_key_from_token(header: &Header) -> Result<&str, Error> {
    let Some(key) = header.key_id.as_ref() else {
        return Err(Error::JWTValidate("JWT header is missing 'kid' field".into()));
    };
    if key.is_empty() {
        return Err(Error::JWTValidate("JWT header contains empty 'kid' field".into()));
    }
    Ok(key)
}

pub async fn extract_talos_token(
    access_token: &str,
    databases: &[String],
) -> ExtractTalosTokenResult {

    // parse token
    let unverified_token: Token<Header, _, _> =
    match Token::parse_unverified(access_token) {
        Ok(t) => t,
        Err(err) => {
            return ExtractTalosTokenResult::NotToken(Error::JWTValidate(format!(
                "Failed to parse password as JWT token: {err}"
            )));
        }
    };

    // get kid from token
    let key = match get_key_from_token(unverified_token.header()) {
        Ok(key) => key,
        Err(err) => return ExtractTalosTokenResult::NoKid(err),
    };

    // get key to verify token with
    let keys = TALOS_KEYS.read().await;
    let Some((key, pub_key)) = keys.get_key_value(key) else {
        return ExtractTalosTokenResult::NoSuchKey(
            Error::JWTPubKey(format!(
                "Talos public key '{key}' not found in loaded keys. Make sure the key is loaded before token validation."
        )));
    };

    // verify
    let token: Token<Header, TalosClaims, _> =
        match unverified_token.verify_with_key(pub_key) {
            Ok(token) => token,
            Err(err) => {
                return ExtractTalosTokenResult::VerifyFail(
                    Error::JWTValidate(format!(
                        "Failed to verify JWT token with key '{key}': {err}"
                )));
            }
        };
    drop(keys);

    // authorize
    let (_, claim) = token.into();
    match authorize_talos_claims(claim, databases) {
        Ok(parsed) => ExtractTalosTokenResult::ValidToken(parsed),
        Err(err) => ExtractTalosTokenResult::AuthorizeFail(err),
    }
}

fn authorize_talos_claims(
    claim: TalosClaims,
    databases: &[String],
) -> Result<TalosParsedToken, Error> {
    claim.validate()?;

    let mut string_roles = vec![];
    for (k, v) in claim.resource_access {
        // k = postgres.stg:pgstats
        if let Some((_, resource_database)) = k.split_once(':') {
            if databases.iter().any(|db| resource_database == db) {
                string_roles.extend(v.roles);
                // No need to continue checking other databases once we've found a match
            }
        }
    }

    let max_role = get_max_role(string_roles)
        .map_err(|err| Error::AuthError(format!(
                "Failed to determine user role for databases {databases:?}: {err}. Token may not contain valid roles for the requested databases."
            ))
        )?;

    Ok(TalosParsedToken {
        role: max_role,
        client_id: claim.client_id,
        valid_until: claim.default_claims.expiration.unwrap(),
        iss_by_user: claim.iss_by_user,
    })
}

#[allow(dead_code)]
async fn sign_with_jwt_priv_key(
    claims: TalosClaims,
    key_filename: String,
    key_id: String,
) -> Result<String, Error> {
    let priv_key_data =
        fs::read_to_string(&key_filename).map_err(|err| Error::JWTPrivKey(err.to_string()))?;

    let priv_key_rsa = Rsa::private_key_from_pem(priv_key_data.as_bytes())
        .map_err(|err| Error::JWTPrivKey(err.to_string()))?;

    let priv_key =
        PKey::from_rsa(priv_key_rsa).map_err(|err| Error::JWTPrivKey(err.to_string()))?;

    let rs256_priv_key = PKeyWithDigest {
        digest: MessageDigest::sha256(),
        key: priv_key,
    };

    let header = Header {
        algorithm: jwt::AlgorithmType::Rs256,
        key_id: Some(key_id),
        ..Default::default()
    };
    Token::new(header, claims)
        .sign_with_key(&rs256_priv_key)
        .map(|token| token.as_str().to_owned())
        .map_err(|err| Error::JWTPrivKey(err.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;
    use jwt::{Header, RegisteredClaims};
    use base64::prelude::*;

    // Helper function to generate temporary RSA key pair
    fn generate_temp_rsa_keys() -> (NamedTempFile, NamedTempFile) {
        // Generate RSA key pair
        let rsa = Rsa::generate(2048).unwrap();

        // Create private key PEM
        let private_pem = rsa.private_key_to_pem().unwrap();
        let mut private_file = NamedTempFile::new().unwrap();
        private_file.write_all(&private_pem).unwrap();
        private_file.flush().unwrap();

        // Create public key PEM
        let public_pem = rsa.public_key_to_pem().unwrap();
        let mut public_file = NamedTempFile::new().unwrap();
        public_file.write_all(&public_pem).unwrap();
        public_file.flush().unwrap();

        (private_file, public_file)
    }

    #[test]
    fn test_key() {
        let header = Header {
            key_id: Some("test-key".into()),
            ..Default::default()
        };
        assert_eq!(get_key_from_token(&header).unwrap(), "test-key");
    }

    #[test]
    fn test_key_missing() {
        let header = Header::default();
        assert!(get_key_from_token(&header).is_err());
    }

    #[test]
    fn test_key_empty() {
        let header = Header {
            key_id: Some(String::new()),
            ..Default::default()
        };

        assert!(get_key_from_token(&header).is_err());
    }

    #[test]
    fn test_max_role() {
        assert_eq!(
            get_max_role(vec![
                "owner".to_string(),
                "read_only".to_string(),
                "read_only".to_string()
            ])
            .unwrap(),
            Role::Owner
        )
    }

    #[test]
    fn test_max_role_empty() {
        // Test with empty roles vector
        let result = get_max_role(vec![]);
        assert!(result.is_err());
    }

    #[test]
    fn test_max_role_invalid() {
        // Test with invalid role
        let result = get_max_role(vec!["invalid_role".to_string()]);
        assert!(result.is_err());
    }

    #[test]
    fn test_talos_role_to_string() {
        // Test all role conversions
        assert_eq!(talos_role_to_string(Role::Owner), "owner");
        assert_eq!(talos_role_to_string(Role::ReadWrite), "read_write");
        assert_eq!(talos_role_to_string(Role::ReadOnly), "read_only");
        assert_eq!(talos_role_to_string(Role::Analyst), "analyst");
    }

    #[test]
    fn test_claims_validate() {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();

        // Valid claims (expiration in the future)
        let valid_claims = TalosClaims {
            default_claims: RegisteredClaims {
                expiration: Some(now + 3600), // 1 hour in the future
                not_before: Some(now - 3600), // 1 hour in the past
                ..Default::default()
            },
            client_id: "test-client".to_string(),
            resource_access: HashMap::new(),
            iss_by_user: String::new(),
        };
        assert!(valid_claims.validate().is_ok());

        // Invalid claims - expired token
        let expired_claims = TalosClaims {
            default_claims: RegisteredClaims {
                expiration: Some(now - 3600), // 1 hour in the past
                ..Default::default()
            },
            client_id: "test-client".to_string(),
            resource_access: HashMap::new(),
            iss_by_user: String::new(),
        };
        assert!(expired_claims.validate().is_err());

        // Invalid claims - token not yet valid
        let not_yet_valid_claims = TalosClaims {
            default_claims: RegisteredClaims {
                expiration: Some(now + 7200), // 2 hours in the future
                not_before: Some(now + 3600), // 1 hour in the future
                ..Default::default()
            },
            client_id: "test-client".to_string(),
            resource_access: HashMap::new(),
            iss_by_user: String::new(),
        };
        assert!(not_yet_valid_claims.validate().is_err());

        // Invalid claims - missing expiration
        let missing_expiration_claims = TalosClaims {
            default_claims: RegisteredClaims {
                expiration: None,
                ..Default::default()
            },
            client_id: "test-client".to_string(),
            resource_access: HashMap::new(),
            iss_by_user: String::new(),
        };
        assert!(missing_expiration_claims.validate().is_err());
    }

    #[tokio::test]
    async fn test_load_talos_pub_key() {
        let (_private_file, public_file) = generate_temp_rsa_keys();
        let public_path = public_file.path().to_str().unwrap().to_string();
        let key_name = public_file
            .path()
            .file_stem()
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();

        // Test loading a valid public key
        let result = load_talos_pub_key(public_path.clone()).await;
        assert!(result.is_ok());

        // Verify the key was loaded correctly
        {
            let guard_read = TALOS_KEYS.read().await;
            assert!(guard_read.contains_key(&key_name));
        }

        // Test loading a non-existent file
        let result = load_talos_pub_key("./non_existent_file.pem".to_string()).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_generate_and_validate() {
        let (private_file, public_file) = generate_temp_rsa_keys();
        let private_path = private_file.path().to_str().unwrap().to_string();
        let public_path = public_file.path().to_str().unwrap().to_string();
        let key_name = public_file
            .path()
            .file_stem()
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();

        let mut claims = TalosClaims {
            default_claims: Default::default(),
            client_id: "client-id".to_string(),
            resource_access: HashMap::new(),
            iss_by_user: String::new(),
        };
        claims.resource_access.insert(
            "postgres.stg:database-1".to_string(),
            TalosClaimsRoles {
                roles: vec!["read_only".to_string()],
            },
        );
        claims.resource_access.insert(
            "postgres.stg:database".to_string(),
            TalosClaimsRoles {
                roles: vec!["owner".to_string()],
            },
        );
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        claims.default_claims.expiration = Some(now + 3600);
        let token = sign_with_jwt_priv_key(claims, private_path.clone(), key_name.clone())
            .await
            .unwrap();
        load_talos_pub_key(public_path).await.unwrap();
        let databases = vec!["database".to_string(), "database-1".to_string()];
        let result = extract_talos_token(&token, &databases).await;
        let ExtractTalosTokenResult::ValidToken(parsed) = result else {
            panic!("Expected a valid token, got {result:?}");
        };
        assert_eq!(parsed.role, Role::Owner);
        assert_eq!(parsed.client_id, "client-id");
        assert_eq!(parsed.valid_until, now + 3600);

        let unauthorized = extract_talos_token(&token, &vec!["other".into()]).await;
        assert!(matches!(
            unauthorized,
            ExtractTalosTokenResult::AuthorizeFail(Error::AuthError(_))
        ));

        let (unsigned, _) = token.rsplit_once('.').unwrap();
        let rejected = extract_talos_token(&format!("{unsigned}.AAAA"), &databases).await;
        assert!(matches!(
            rejected,
            ExtractTalosTokenResult::VerifyFail(Error::JWTValidate(_))
        ));

        let expired = TalosClaims {
            default_claims: RegisteredClaims {
                expiration: Some(now - 1),
                ..Default::default()
            },
            client_id: "client-id".into(),
            resource_access: HashMap::new(),
            iss_by_user: String::new(),
        };
        let token = sign_with_jwt_priv_key(expired, private_path, key_name)
            .await
            .unwrap();
        assert!(matches!(
            extract_talos_token(&token, &databases).await,
            ExtractTalosTokenResult::AuthorizeFail(Error::JWTValidate(_))
        ));
    }

    fn billing_claims(roles: &[&str]) -> TalosClaims {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        TalosClaims {
            default_claims: RegisteredClaims {
                expiration: Some(now + 3600),
                ..Default::default()
            },
            client_id: "billing-api".into(),
            iss_by_user: String::new(),
            resource_access: HashMap::from([(
                "postgres.stg:billing".into(),
                TalosClaimsRoles {
                    roles: roles.iter().map(|role| role.to_string()).collect(),
                },
            )]),
        }
    }

    async fn extract_signed_billing_token(claims: TalosClaims) -> ExtractTalosTokenResult {
        let (private, public) = generate_temp_rsa_keys();
        extract_with_keys(claims, &private, &public).await
    }

    async fn extract_with_keys(
        claims: TalosClaims,
        private: &NamedTempFile,
        public: &NamedTempFile,
    ) -> ExtractTalosTokenResult {
        let key_id = public.path().file_stem().unwrap().to_str().unwrap();
        let token = sign_with_jwt_priv_key(
            claims,
            private.path().to_str().unwrap().into(),
            key_id.into(),
        )
        .await
        .unwrap();
        load_talos_pub_key(public.path().to_str().unwrap().into())
            .await
            .unwrap();
        let result = extract_talos_token(&token, &["billing".into()]).await;
        TALOS_KEYS.write().await.remove(key_id);
        result
    }

    #[tokio::test]
    async fn signed_billing_token_grants_the_requested_role() {
        let result = extract_signed_billing_token(billing_claims(&["read_only"])).await;
        assert!(matches!(
            result,
            ExtractTalosTokenResult::ValidToken(TalosParsedToken {
                role: Role::ReadOnly,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn signed_token_accepts_analyst_as_the_only_role() {
        let result = extract_signed_billing_token(billing_claims(&["analyst"])).await;
        assert!(matches!(
            result,
            ExtractTalosTokenResult::ValidToken(TalosParsedToken {
                role: Role::Analyst,
                ..
            })
        ));
    }

    #[test]
    fn analyst_has_the_lowest_priority() {
        for (name, expected) in [
            ("read_only", Role::ReadOnly),
            ("read_write", Role::ReadWrite),
            ("owner", Role::Owner),
        ] {
            for roles in [["analyst", name], [name, "analyst"]] {
                let parsed =
                    authorize_talos_claims(billing_claims(&roles), &["billing".into()]).unwrap();
                assert_eq!(parsed.role, expected, "{roles:?}");
            }
        }
    }

    #[tokio::test]
    async fn signed_token_with_future_not_before_fails_authorization() {
        let mut claims = billing_claims(&["read_only"]);
        claims.default_claims.not_before = Some(claims.default_claims.expiration.unwrap() - 1800);
        let result = extract_signed_billing_token(claims).await;
        assert!(matches!(
            result,
            ExtractTalosTokenResult::AuthorizeFail(Error::JWTValidate(_))
        ));
    }

    #[tokio::test]
    async fn signed_token_without_expiration_fails_authorization() {
        let mut claims = billing_claims(&["read_only"]);
        claims.default_claims.expiration = None;
        let result = extract_signed_billing_token(claims).await;
        assert!(matches!(
            result,
            ExtractTalosTokenResult::AuthorizeFail(Error::JWTValidate(_))
        ));
    }

    #[tokio::test]
    async fn signed_token_with_null_in_issued_by_user_fails_authorization() {
        let mut claims = billing_claims(&["read_only"]);
        claims.iss_by_user = "alice\0bob".into();
        let result = extract_signed_billing_token(claims).await;
        assert!(matches!(
            result,
            ExtractTalosTokenResult::AuthorizeFail(Error::JWTValidate(_))
        ));
    }

    #[tokio::test]
    async fn token_signed_by_a_different_key_fails_verification() {
        let (private, _) = generate_temp_rsa_keys();
        let (_, public) = generate_temp_rsa_keys();
        // The kid selects a loaded key, but the signer belongs to another pair.
        let result = extract_with_keys(billing_claims(&["read_only"]), &private, &public).await;
        assert!(matches!(
            result,
            ExtractTalosTokenResult::VerifyFail(Error::JWTValidate(_))
        ));
    }

    #[tokio::test]
    async fn signed_token_with_unsupported_role_fails_authorization() {
        let result = extract_signed_billing_token(billing_claims(&["unsupported"])).await;
        assert!(matches!(
            result,
            ExtractTalosTokenResult::AuthorizeFail(Error::AuthError(_))
        ));
    }

    #[tokio::test]
    async fn valid_role_does_not_override_an_unsupported_role() {
        let claims = billing_claims(&["owner", "unsupported"]);
        let result = extract_signed_billing_token(claims).await;
        assert!(matches!(
            result,
            ExtractTalosTokenResult::AuthorizeFail(Error::AuthError(_))
        ));
    }

    #[tokio::test]
    async fn test_extract_talos_token_not_token() {
        assert!(matches!(
            extract_talos_token("invalid_token", &[]).await,
            ExtractTalosTokenResult::NotToken(Error::JWTValidate(_))
        ));
    }

    #[tokio::test]
    async fn test_extract_talos_token_without_kid() {
        let payload = BASE64_URL_SAFE_NO_PAD.encode(
            r#"{"clientId":"test","resource_access":{}}"#
        );

        for header in [
            r#"{"alg":"RS256"}"#,
            r#"{"alg":"RS256","kid":""}"#,
        ] {
            let header = BASE64_URL_SAFE_NO_PAD.encode(header);
            let token = format!("{header}.{payload}.AAAA");

            assert!(matches!(
                extract_talos_token(&token, &[]).await,
                ExtractTalosTokenResult::NoKid(Error::JWTValidate(_))
            ));
        }
    }

    #[tokio::test]
    async fn test_extract_talos_token_unknown_key() {
        let header = BASE64_URL_SAFE_NO_PAD.encode(
            r#"{"alg":"RS256","kid":"non_existent_key"}"#
        );
        let payload = BASE64_URL_SAFE_NO_PAD.encode(
            r#"{"clientId":"test","resource_access":{}}"#
        );
        let token = format!("{header}.{payload}.AAAA");

        assert!(matches!(
            extract_talos_token(&token, &[]).await,
            ExtractTalosTokenResult::NoSuchKey(Error::JWTPubKey(_))
        ));
    }

    // --- resolve_talos_user + log_talos_routing tests ---

    #[test]
    fn talos_resolution_struct_is_constructible() {
        let resolved = TalosResolution {
            username: "owner".to_string(),
            source: TalosUserSource::MaxRole,
        };
        assert_eq!(resolved.source, TalosUserSource::MaxRole);
        assert_eq!(resolved.username, "owner");
    }

    #[test]
    fn resolve_personal_pool_wins() {
        let resolved = resolve_talos_user("billing_db", "billing-api", "", Role::Owner, |db, user| {
            db == "billing_db" && matches!(user, "billing-api" | "srv-billing-api")
        });
        assert_eq!(resolved.source, TalosUserSource::Personal);
        assert_eq!(resolved.username, "billing-api");
    }

    #[test]
    fn resolve_falls_through_to_service_pool() {
        let resolved =
            resolve_talos_user("billing_db", "billing-api", "", Role::ReadOnly, |_, user| {
                user == "srv-billing-api"
            });
        assert_eq!(resolved.source, TalosUserSource::ServicePool);
        assert_eq!(resolved.username, "srv-billing-api");
    }

    #[test]
    fn resolve_service_pool_from_prefixed_client_id() {
        let resolved =
            resolve_talos_user(
                "billing_db",
                "s2i|test-service", "",
                Role::Owner, |db, user| {
                db == "billing_db" && user == "srv-test-service"
            });
        assert_eq!(resolved.source, TalosUserSource::ServicePool);
        assert_eq!(resolved.username, "srv-test-service");
    }

    #[test]
    fn full_client_id_service_pool_wins_over_parsed_service_name() {
        let resolved = resolve_talos_user(
            "billing_db",
            "s2i|test-service",
            "",
            Role::ReadWrite,
            |db, user| {
                db == "billing_db" && matches!(user, "srv-s2i|test-service" | "srv-test-service")
            },
        );
        assert_eq!(resolved.source, TalosUserSource::ServicePool);
        assert_eq!(resolved.username, "srv-s2i|test-service");
    }

    #[test]
    fn resolve_falls_back_to_max_role_when_service_account_missing() {
        let resolved =
            resolve_talos_user("billing_db", "s2i|test-service", "", Role::ReadWrite, |_, _| {
                false
            });
        assert_eq!(resolved.source, TalosUserSource::MaxRole);
        assert_eq!(resolved.username, "read_write");
    }

    #[test]
    fn resolve_falls_through_to_max_role() {
        let resolved = resolve_talos_user("billing_db", "billing-api", "", Role::Owner, |_, _| false);
        assert_eq!(resolved.source, TalosUserSource::MaxRole);
        assert_eq!(resolved.username, "owner");
    }

    #[test]
    fn resolve_max_role_variations() {
        for (role, expected) in [
            (Role::Owner, "owner"),
            (Role::ReadWrite, "read_write"),
            (Role::ReadOnly, "read_only"),
            (Role::Analyst, "analyst"),
        ] {
            let resolved = resolve_talos_user("db", "billing-api", "", role, |_, _| false);
            assert_eq!(resolved.source, TalosUserSource::MaxRole);
            assert_eq!(resolved.username, expected);
        }
    }

    #[test]
    fn resolve_skips_personal_when_client_id_empty() {
        use std::cell::Cell;
        let calls = Cell::new(0u32);
        let resolved = resolve_talos_user("billing_db", "", "", Role::Owner, |_, _| {
            calls.set(calls.get() + 1);
            true
        });
        assert_eq!(resolved.source, TalosUserSource::MaxRole);
        assert_eq!(
            calls.get(),
            0,
            "pool_exists must not be called for empty client_id"
        );
    }

    #[test]
    fn resolve_skips_personal_when_client_id_has_null() {
        use std::cell::Cell;
        let calls = Cell::new(0u32);
        let resolved = resolve_talos_user("billing_db", "foo\0bar", "", Role::Owner, |_, _| {
            calls.set(calls.get() + 1);
            true
        });
        assert_eq!(resolved.source, TalosUserSource::MaxRole);
        assert_eq!(
            calls.get(),
            0,
            "pool_exists must not be called for control-char client_id"
        );
    }

    #[test]
    fn resolve_skips_personal_when_client_id_has_control_char() {
        let resolved = resolve_talos_user("billing_db", "foo\u{0001}", "", Role::Owner, |_, _| true);
        assert_eq!(resolved.source, TalosUserSource::MaxRole);
    }

    #[test]
    fn resolve_user_issued_token_always_uses_role() {
        for client_id in [
            "billing-api",
            "s2i|billing-api",
            "",
            "invalid\nclient",
        ] {
            let resolved = resolve_talos_user(
                "billing_db",
                client_id,
                "alice",
                Role::Analyst,
                |_, _| panic!("U2I token must skip pool lookup"),
            );
            assert_eq!(resolved.source, TalosUserSource::MaxRole);
            assert_eq!(resolved.username, "analyst");
        }
    }

    #[test]
    fn log_talos_routing_does_not_panic_per_branch() {
        for source in [
            TalosUserSource::Personal,
            TalosUserSource::ServicePool,
            TalosUserSource::MaxRole,
        ] {
            let resolved = TalosResolution {
                username: "user".to_string(),
                source,
            };
            log_talos_routing("client", "db", "", Role::Owner, &resolved);
        }
    }
}
