//! The images of accounts (upstream `AccountAvatarStore`). The database only holds a revision.
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use paseo_protocol::{AccessAvatarPayload, AccessAvatarSource};
use sha2::{Digest, Sha256};

use super::{AccessError, Result};
use crate::services::workspace::project_icon;

fn path(home: &Path, account: &str) -> PathBuf {
    home.join("accounts")
        .join("avatars")
        .join(format!("{:x}.bin", Sha256::digest(account.as_bytes())))
}

/// The bytes the source stands for. `None` removes the image.
fn decode(source: &AccessAvatarSource) -> Result<Option<(Vec<u8>, String)>> {
    let AccessAvatarSource::Upload { data } = source else {
        return Ok(None);
    };
    let invalid = |message: &str| AccessError::new("invalid_avatar", message);
    let digits = data.trim_end_matches('=');
    let canonical = data.len().is_multiple_of(4)
        && data.len() - digits.len() <= 2
        && digits
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/'));
    if !canonical {
        return Err(invalid("Avatar data must be canonical base64"));
    }
    let image = project_icon::decode_square(data)
        .map_err(|error| invalid(&error.replace("Icon", "Avatar").replace("icon", "avatar")))?;
    let revision = project_icon::revision("custom", &project_icon::payload(&image));
    Ok(Some((image, revision)))
}

/// Replaces the image, unless `record` cannot note its revision.
pub(super) fn replace(
    home: &Path,
    account: &str,
    source: &AccessAvatarSource,
    record: impl FnOnce(Option<&str>) -> Result<()>,
) -> Result<Option<String>> {
    let failed = |error: std::io::Error| AccessError::new("access_error", error.to_string());
    let image = decode(source)?;
    let path = path(home, account);
    let previous = fs::read(&path).ok();
    let (bytes, revision) = image.unzip();
    match &bytes {
        Some(bytes) => paseo_core::write_private_file_atomic(&path, bytes).map_err(failed)?,
        None => remove(home, account).map_err(failed)?,
    }
    if let Err(error) = record(revision.as_deref()) {
        let _ = match previous {
            Some(previous) => paseo_core::write_private_file_atomic(&path, &previous),
            None => remove(home, account),
        };
        return Err(error);
    }
    Ok(revision)
}

pub(super) fn remove(home: &Path, account: &str) -> std::io::Result<()> {
    match fs::remove_file(path(home, account)) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

pub(super) fn read(home: &Path, account: &str) -> Option<AccessAvatarPayload> {
    let icon = project_icon::read_square(&path(home, account))?;
    Some(AccessAvatarPayload {
        data: icon.data,
        mime_type: icon.mime_type,
    })
}
