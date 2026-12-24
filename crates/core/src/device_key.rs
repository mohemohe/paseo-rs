//! The key a device proves itself to daemons with (upstream `device-auth`).
use std::io;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair as _, UnparsedPublicKey};
use serde::{Deserialize, Serialize};

use crate::auth::random_bytes;
use crate::private_files::{
    ensure_private_directory, ensure_private_file, write_new_private_file_atomic,
    write_private_file_atomic,
};

pub const CLIENT_KEYPAIR_FILENAME: &str = "client-keypair.json";

pub struct DeviceKey {
    pair: Ed25519KeyPair,
    public_key_b64: String,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Stored {
    v: u8,
    alg: String,
    public_key_b64: String,
    private_key_b64: String,
}

impl DeviceKey {
    fn from_seed(seed: &[u8; 32]) -> Option<Self> {
        let pair = Ed25519KeyPair::from_seed_unchecked(seed).ok()?;
        let public_key_b64 = STANDARD.encode(pair.public_key());
        Some(Self {
            pair,
            public_key_b64,
        })
    }

    fn parse(raw: &[u8]) -> Option<Self> {
        let stored: Stored = serde_json::from_slice(raw).ok()?;
        let key = Self::from_seed(&decode(&stored.private_key_b64)?)?;
        (stored.v == 1 && stored.alg == "ed25519" && stored.public_key_b64 == key.public_key_b64)
            .then_some(key)
    }

    pub fn public_key_b64(&self) -> &str {
        &self.public_key_b64
    }

    pub fn sign_b64(&self, message: &[u8]) -> String {
        STANDARD.encode(self.pair.sign(message))
    }

    /// The key of this machine's clients. Daemons know it, so the first one written stays.
    pub fn load_or_create(paseo_home: &Path) -> io::Result<Self> {
        let path: PathBuf = paseo_home.join(CLIENT_KEYPAIR_FILENAME);
        let read = || match std::fs::read(&path) {
            Ok(raw) => Ok(Self::parse(&raw)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        };
        if let Some(key) = read()? {
            ensure_private_file(&path);
            return Ok(key);
        }
        let seed = random_bytes()?;
        let key = Self::from_seed(&seed).ok_or_else(|| io::Error::other("Invalid device key"))?;
        let mut data = serde_json::to_string_pretty(&Stored {
            v: 1,
            alg: "ed25519".to_owned(),
            public_key_b64: key.public_key_b64.clone(),
            private_key_b64: STANDARD.encode(seed),
        })?;
        data.push('\n');
        if !paseo_home.exists() {
            ensure_private_directory(paseo_home)?;
        }
        match write_new_private_file_atomic(&path, &data) {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                if let Some(winner) = read()? {
                    return Ok(winner);
                }
                // The file holds no usable key.
                write_private_file_atomic(&path, &data)?;
            }
            written => written?,
        }
        Ok(key)
    }
}

/// Only the canonical spelling of exactly `N` bytes.
fn decode<const N: usize>(text: &str) -> Option<[u8; N]> {
    STANDARD.decode(text).ok()?.try_into().ok()
}

pub fn is_public_key_b64(text: &str) -> bool {
    decode::<32>(text).is_some()
}

pub fn verify_b64(public_key_b64: &str, message: &[u8], signature_b64: &str) -> bool {
    let (Some(key), Some(signature)) = (decode::<32>(public_key_b64), decode::<64>(signature_b64))
    else {
        return false;
    };
    UnparsedPublicKey::new(&ED25519, key)
        .verify(message, &signature)
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_device_keeps_its_key_and_proves_it() {
        let home = tempfile::tempdir().unwrap();
        let key = DeviceKey::load_or_create(home.path()).unwrap();
        let again = DeviceKey::load_or_create(home.path()).unwrap();
        assert_eq!(key.public_key_b64(), again.public_key_b64());
        assert!(is_public_key_b64(key.public_key_b64()));

        let signature = again.sign_b64(b"challenge");
        assert!(verify_b64(key.public_key_b64(), b"challenge", &signature));
        assert!(!verify_b64(key.public_key_b64(), b"another", &signature));
        assert!(!verify_b64(key.public_key_b64(), b"challenge", "AAAA"));

        let path = home.path().join(CLIENT_KEYPAIR_FILENAME);
        std::fs::write(&path, "{}").unwrap();
        let replaced = DeviceKey::load_or_create(home.path()).unwrap();
        assert_ne!(replaced.public_key_b64(), key.public_key_b64());
        let stored = DeviceKey::load_or_create(home.path()).unwrap();
        assert_eq!(stored.public_key_b64(), replaced.public_key_b64());
    }

    #[test]
    fn upstream_reads_the_same_key() {
        // RFC 8032, 7.1, test 1.
        let seed = [
            0x9d, 0x61, 0xb1, 0x9d, 0xef, 0xfd, 0x5a, 0x60, 0xba, 0x84, 0x4a, 0xf4, 0x92, 0xec,
            0x2c, 0xc4, 0x44, 0x49, 0xc5, 0x69, 0x7b, 0x32, 0x69, 0x19, 0x70, 0x3b, 0xac, 0x03,
            0x1c, 0xae, 0x7f, 0x60,
        ];
        let raw = serde_json::json!({
            "v": 1,
            "alg": "ed25519",
            "publicKeyB64": "11qYAYKxCrfVS/7TyWQHOg7hcvPapiMlrwIaaPcHURo=",
            "privateKeyB64": STANDARD.encode(seed),
        });
        assert!(DeviceKey::parse(raw.to_string().as_bytes()).is_some());
    }
}
