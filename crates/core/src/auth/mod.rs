pub mod bcrypt;
pub mod local_credential;

pub use bcrypt::*;
pub use local_credential::*;

pub fn random_bytes<const N: usize>() -> std::io::Result<[u8; N]> {
    let mut bytes = [0; N];
    #[cfg(unix)]
    {
        use std::io::Read;
        std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    }
    #[cfg(not(unix))]
    for chunk in bytes.chunks_mut(6) {
        // Skip the fixed UUID version and variant bits.
        chunk.copy_from_slice(&uuid::Uuid::new_v4().as_bytes()[..chunk.len()]);
    }
    Ok(bytes)
}

fn base64(bytes: &[u8], alphabet: &[u8; 64]) -> String {
    let mut out = String::with_capacity((bytes.len() * 8).div_ceil(6));
    let mut bits = 0;
    let mut buffer = 0u16;
    for &byte in bytes {
        buffer = (buffer << 8) | u16::from(byte);
        bits += 8;
        while bits >= 6 {
            bits -= 6;
            out.push(alphabet[((buffer >> bits) & 63) as usize] as char);
        }
    }
    if bits != 0 {
        out.push(alphabet[((buffer << (6 - bits)) & 63) as usize] as char);
    }
    out
}

/// Passwords outside the HTTP token alphabet travel only in hello.auth.
pub fn bearer_headers(password: Option<&str>) -> Option<[(&'static str, String); 2]> {
    let token = password.filter(|s| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
    })?;
    Some([
        ("authorization", format!("Bearer {token}")),
        ("sec-websocket-protocol", format!("paseo.bearer.{token}")),
    ])
}
