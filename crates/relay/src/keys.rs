//! The key clients know the daemon by (upstream `daemon-keypair`).
use std::io;
use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use paseo_core::private_files::{
    ensure_private_directory, ensure_private_file, write_private_file_atomic,
};
use serde::{Deserialize, Serialize};

use crate::noise;

const FILENAME: &str = "daemon-keypair.json";

pub struct DaemonKeyPair {
    pub(crate) secret: [u8; 32],
    public_b64: String,
}

#[derive(Serialize, Deserialize)]
struct Stored {
    v: u8,
    #[serde(rename = "publicKeyB64")]
    public: String,
    #[serde(rename = "secretKeyB64")]
    secret: String,
}

/// Decodes a public key only as everyone writes it: padded, and with nothing left over.
pub(crate) fn decode_key(encoded: &str) -> Option<[u8; 32]> {
    STANDARD.decode(encoded).ok()?.try_into().ok()
}

impl DaemonKeyPair {
    pub fn generate() -> io::Result<Self> {
        let (secret, public) = noise::generate_keys().map_err(io::Error::other)?;
        Ok(Self {
            secret,
            public_b64: STANDARD.encode(public),
        })
    }

    pub fn public_key_b64(&self) -> &str {
        &self.public_b64
    }

    fn parse(raw: &[u8]) -> Option<Self> {
        let stored: Stored = serde_json::from_slice(raw).ok()?;
        let secret = decode_key(&stored.secret)?;
        decode_key(&stored.public)?;
        (stored.v == 2).then_some(Self {
            secret,
            public_b64: stored.public,
        })
    }

    /// The keys of the daemon of this home. Every paired client depends on them, so only a file
    /// that holds none is replaced.
    pub fn load_or_create(paseo_home: &Path) -> io::Result<Self> {
        let path = paseo_home.join(FILENAME);
        match std::fs::read(&path) {
            Ok(raw) => {
                if let Some(keys) = Self::parse(&raw) {
                    ensure_private_file(&path);
                    return Ok(keys);
                }
                tracing::warn!("Failed to load the daemon keypair, regenerating");
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let keys = Self::generate()?;
        let mut data = serde_json::to_string_pretty(&Stored {
            v: 2,
            public: keys.public_b64.clone(),
            secret: STANDARD.encode(keys.secret),
        })?;
        data.push('\n');
        if !paseo_home.exists() {
            ensure_private_directory(paseo_home)?;
        }
        write_private_file_atomic(&path, data)?;
        Ok(keys)
    }
}
