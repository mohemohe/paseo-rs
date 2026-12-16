use std::fs;
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub const LOCAL_CREDENTIAL_FILE: &str = "local-credential";
const URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

pub fn local_credential_path(paseo_home: &Path) -> PathBuf {
    paseo_home.join(LOCAL_CREDENTIAL_FILE)
}

pub fn write_local_credential(paseo_home: &Path) -> io::Result<String> {
    let token = super::base64(&super::random_bytes::<32>()?, URL);
    let temp = paseo_home.join(format!(
        "{LOCAL_CREDENTIAL_FILE}.{}.tmp",
        uuid::Uuid::new_v4()
    ));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(&temp)?;
    let result = (move || {
        writeln!(file, "{token}")?;
        #[cfg(unix)]
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        drop(file);
        Ok::<_, io::Error>(token)
    })()
    .and_then(|token| {
        fs::rename(&temp, local_credential_path(paseo_home))?;
        Ok(token)
    });
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

pub fn read_local_credential(paseo_home: &Path) -> Option<String> {
    let contents = fs::read_to_string(local_credential_path(paseo_home)).ok()?;
    let token = contents.trim();
    (token.len() == 43 && token.bytes().all(|b| URL.contains(&b))).then(|| token.to_owned())
}

pub fn remove_local_credential(paseo_home: &Path) {
    let _ = fs::remove_file(local_credential_path(paseo_home));
}

pub fn tokens_equal(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0;
    for (x, y) in a.bytes().zip(b.bytes()) {
        diff |= std::hint::black_box(x ^ y);
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn lifecycle() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let home = dir.path();
        let path = home.join("local-credential");
        let first = write_local_credential(home)?;
        let token = write_local_credential(home)?;
        assert!(!tokens_equal(&first, &token));
        assert!(tokens_equal(&token, &read_local_credential(home).unwrap()));
        assert_eq!(fs::read_to_string(&path)?, format!("{token}\n"));
        #[cfg(unix)]
        assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);
        remove_local_credential(home);
        assert!(!path.exists());
        assert_eq!(read_local_credential(home), None);
        Ok(())
    }
    #[test]
    fn validation() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let home = dir.path();
        let path = local_credential_path(home);
        let token = format!("{}-_", "A".repeat(41));
        fs::write(&path, format!("  {token}\n"))?;
        assert_eq!(read_local_credential(home), Some(token));
        for bad in ["a".repeat(42), "a".repeat(44), "=".repeat(43)] {
            fs::write(&path, bad)?;
            assert_eq!(read_local_credential(home), None);
        }
        assert!(!tokens_equal("ab", "abc"));
        Ok(())
    }
}
