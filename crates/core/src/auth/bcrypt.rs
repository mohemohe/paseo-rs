use std::io;

pub const DAEMON_PASSWORD_COST: u32 = 12;
pub const MAX_PASSWORD_BYTES: usize = 72;

pub fn bcrypt_hash(password: &str, cost: u32) -> io::Result<String> {
    if !(4..=31).contains(&cost) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "bcrypt cost must be 4..=31",
        ));
    }
    Ok(bcrypt_hash_with_salt(
        password,
        cost,
        &super::random_bytes()?,
    ))
}

/// Panics if cost is outside 4..=31.
pub fn bcrypt_hash_with_salt(password: &str, cost: u32, salt: &[u8; 16]) -> String {
    bcrypt::hash_with_salt(password, cost, *salt)
        .expect("bcrypt cost must be 4..=31")
        .format_for_version(bcrypt::Version::TwoB)
}

pub fn bcrypt_verify(password: &str, hash: &str) -> bool {
    // The crate also accepts $2x$ and parses signed costs such as +4.
    matches!(
        hash.as_bytes(),
        [
            b'$',
            b'2',
            b'a' | b'b' | b'y',
            b'$',
            b'0'..=b'9',
            b'0'..=b'9',
            b'$',
            ..
        ]
    ) && bcrypt::verify(password, hash).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn vectors() {
        assert!(bcrypt_verify(
            "U*U",
            "$2a$05$CCCCCCCCCCCCCCCCCCCCC.E5YPO9kmyuRGyh0XouQYb4YMJKvyOeW"
        ));
        // Generated with htpasswd -bnBC 5 and checked with htpasswd -vb.
        assert!(bcrypt_verify(
            "",
            "$2y$05$D0Z5hQbY2bCafUxssPBBpeWc2R3hOO41BK8QiPjru0BM/O4jjmUTK"
        ));
        assert!(bcrypt_verify(
            "雪☃",
            "$2y$05$fzBSRswu8ONo9h.UJeO7QufgVAEDzldpHCL7APq0i9rp2WTJA2Ima"
        ));
        let long = "a".repeat(72);
        let hash = "$2y$05$XRjy9fSKZ5.TcBbytGJQ1Ocf9FwaYnsE0FhYzbwpt1ScZXWFmLr/S";
        assert!(bcrypt_verify(&format!("{long}xyz"), hash));
        assert!(bcrypt_verify(&long, hash));
    }
    #[test]
    fn round_trip_and_invalid_inputs() {
        let hash = bcrypt_hash("pass", 4).unwrap();
        assert!(hash.starts_with("$2b$04$"));
        assert!(bcrypt_verify("pass", &hash));
        assert!(!bcrypt_verify("wrong", &hash));
        for cost in [3, 32] {
            assert_eq!(
                bcrypt_hash("", cost).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
        for bad in [
            hash[..59].to_owned(),
            hash.replace("$2b", "$2x"),
            hash.replace("$04", "$03"),
            hash.replace("$04", "$+4"),
            format!("{}!", &hash[..59]),
            format!("{}é", &hash[..58]),
        ] {
            assert!(!bcrypt_verify("pass", &bad));
        }
    }

    #[test]
    fn bcryptjs_vectors() {
        // bcryptjs 3.0.3 hashSync with a zero salt. Byte 72 splits 雪.
        let long = format!("{}雪tail", "a".repeat(71));
        for (password, cost, hash) in [
            (
                "paseo",
                12,
                "$2b$12$......................z4/i6W5MlbohRaviA50NqospzvYT4c6",
            ),
            (
                "legacy",
                10,
                "$2a$10$......................kWHd9kTbYMKm1wR9tGNozGHv3.BJt3C",
            ),
            (
                "雪☃",
                4,
                "$2b$04$......................14Bqq6k.IIO/u7Zb7AelucokKUTH7Ue",
            ),
            (
                "",
                4,
                "$2b$04$......................w74bL5gU7LSJClZClCa.Pkz14aTv/XO",
            ),
            (
                &long,
                4,
                "$2b$04$......................cCNNdafgBxr/ETjZT6cznQx/Tn1ng2i",
            ),
            (
                "a\0b",
                4,
                "$2b$04$......................K57FuF8SmTqT01ikAqOGGXW9QYefs8O",
            ),
        ] {
            assert!(bcrypt_verify(password, hash));
            assert!(!bcrypt_verify("wrong", hash));
            assert_eq!(
                bcrypt_hash_with_salt(password, cost, &[0; 16]),
                hash.replacen("$2a$", "$2b$", 1)
            );
        }
    }

    #[test]
    #[should_panic]
    fn salted_hash_rejects_invalid_cost() {
        bcrypt_hash_with_salt("", 3, &[0; 16]);
    }
}
