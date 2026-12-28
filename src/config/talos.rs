//! Talos authentication configuration.

use serde_derive::{Deserialize, Serialize};

use crate::auth::talos::load_talos_pub_key;
use crate::errors::Error;

#[derive(Clone, PartialEq, Serialize, Deserialize, Debug, Hash, Eq)]
pub struct Talos {
    #[serde(default = "Talos::default_username")]
    pub username: String,
    #[serde(default)]
    pub allow_auth_fallback: bool,
    pub keys: Vec<String>,
    pub databases: Vec<String>,
}

impl Default for Talos {
    fn default() -> Self {
        Self::empty()
    }
}

impl Talos {
    pub fn empty() -> Self {
        Self {
            username: Self::default_username(),
            allow_auth_fallback: false,
            keys: vec![],
            databases: vec![],
        }
    }

    fn default_username() -> String {
        "talos".to_owned()
    }

    /// Keep wildcard matching out of the admin console's password exchange.
    pub(crate) fn matches_username(&self, client_username: &str) -> bool {
        match self.username.as_str() {
            "*" => true,
            talos_username => talos_username == client_username,
        }
    }

    pub async fn validate(&mut self) -> Result<(), Error> {
        for key_file in self.keys.iter() {
            load_talos_pub_key(key_file.to_string()).await?
        }
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn username_defaults_to_talos() {
        let legacy: Talos = serde_yaml::from_str("keys: []\ndatabases: []").unwrap();
        assert_eq!(legacy.username, "talos");
        assert!(!legacy.allow_auth_fallback);
        assert!(legacy.is_empty());
    }

    #[test]
    fn wildcard_matches_all_pool_users() {
        for cfg in [
            "username: '*'\nkeys: []\ndatabases: []",
            "username: \"*\"\nkeys: []\ndatabases: []",
        ] {
            let talos: Talos = serde_yaml::from_str(cfg).unwrap();
            assert!(talos.matches_username("alice"));
            assert!(talos.matches_username("talos"));
        }
    }

    #[test]
    fn only_a_standalone_star_is_a_wildcard() {
        let talos = Talos {
            username: "app*".to_owned(),
            ..Talos::default()
        };
        assert!(talos.matches_username("app*"));
        assert!(!talos.matches_username("app1"));
    }

    #[test]
    fn custom_username_survives_serialization() {
        let custom: Talos = toml::from_str(
            "username = 'sso'\nallow_auth_fallback = true\nkeys = []\ndatabases = []",
        )
        .unwrap();
        assert_eq!(custom.username, "sso");
        assert!(custom.allow_auth_fallback);
        assert!(!custom.is_empty());
        let yaml = serde_yaml::to_string(&custom).unwrap();
        assert_eq!(serde_yaml::from_str::<Talos>(&yaml).unwrap(), custom);
    }
}
