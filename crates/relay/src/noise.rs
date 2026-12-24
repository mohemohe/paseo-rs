//! The handshake and the records (upstream `noise` and `protected-records`).
//!
//! One frame becomes one record of one or more Noise messages. Each carries what the frame is and
//! how long, so that the relay cannot merge, split, cut or repeat records unnoticed:
//!
//! ```text
//! chunk  = kind(1) || flags(1) || total length(u32 BE) || data
//! record = for each chunk: ciphertext length(u16 BE) || ciphertext
//! ```
use snow::resolvers::{DefaultResolver, FallbackResolver, RingResolver};
use snow::{Builder, HandshakeState, TransportState};

const PATTERN: &str = "Noise_NK_25519_ChaChaPoly_SHA256";
pub(crate) const PROLOGUE: &[u8] = b"paseo-relay-e2ee/1";
const MAX_MESSAGE: usize = 65535;
const TAG: usize = 16;
const HEADER: usize = 6;
const LENGTH: usize = 2;
const MAX_DATA: usize = MAX_MESSAGE - TAG - HEADER;
const FIRST: u8 = 1;
const FINAL: u8 = 2;

type Result<T> = std::result::Result<T, String>;

fn builder<'a>() -> Result<Builder<'a>> {
    let resolver = FallbackResolver::new(Box::new(RingResolver), Box::new(DefaultResolver));
    let params = PATTERN.parse().map_err(text)?;
    Ok(Builder::with_resolver(params, Box::new(resolver)))
}

fn text(error: snow::Error) -> String {
    error.to_string()
}

/// A new secret and its public key.
pub(crate) fn generate_keys() -> Result<([u8; 32], [u8; 32])> {
    let keys = builder()?.generate_keypair().map_err(text)?;
    let array = |key: Vec<u8>| <[u8; 32]>::try_from(key).map_err(|_| "Invalid key".to_owned());
    Ok((array(keys.private)?, array(keys.public)?))
}

/// The client's end, which knows the key of the daemon.
pub(crate) fn initiator(daemon: &[u8; 32]) -> Result<HandshakeState> {
    builder()?
        .prologue(PROLOGUE)
        .and_then(|builder| builder.remote_public_key(daemon))
        .and_then(Builder::build_initiator)
        .map_err(text)
}

pub(crate) fn responder(secret: &[u8; 32]) -> Result<HandshakeState> {
    builder()?
        .prologue(PROLOGUE)
        .and_then(|builder| builder.local_private_key(secret))
        .and_then(Builder::build_responder)
        .map_err(text)
}

pub(crate) fn write(state: &mut HandshakeState, payload: &[u8]) -> Result<Vec<u8>> {
    let mut message = vec![0; 256];
    let length = state.write_message(payload, &mut message).map_err(text)?;
    message.truncate(length);
    Ok(message)
}

pub(crate) fn read(state: &mut HandshakeState, message: &[u8]) -> Result<Vec<u8>> {
    let mut payload = vec![0; message.len()];
    let length = state.read_message(message, &mut payload).map_err(text)?;
    payload.truncate(length);
    Ok(payload)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Text,
    Binary,
}

fn chunks(length: usize) -> usize {
    length.div_ceil(MAX_DATA).max(1)
}

fn record_length(length: usize) -> usize {
    length + chunks(length) * (LENGTH + HEADER + TAG)
}

pub(crate) fn seal(state: &mut TransportState, kind: Kind, frame: &[u8]) -> Result<Vec<u8>> {
    let total = u32::try_from(frame.len()).map_err(|_| "frame too large".to_owned())?;
    let count = chunks(frame.len());
    let mut record = vec![0; record_length(frame.len())];
    let mut plain = Vec::with_capacity(HEADER + frame.len().min(MAX_DATA));
    let mut offset = 0;
    for index in 0..count {
        let start = index * MAX_DATA;
        let data = &frame[start..frame.len().min(start + MAX_DATA)];
        let first = if index == 0 { FIRST } else { 0 };
        let last = if index + 1 == count { FINAL } else { 0 };
        plain.clear();
        plain.push(u8::from(kind == Kind::Binary));
        plain.push(first | last);
        plain.extend(total.to_be_bytes());
        plain.extend(data);
        let length = state
            .write_message(&plain, &mut record[offset + LENGTH..])
            .map_err(text)?;
        record[offset..offset + LENGTH].copy_from_slice(&(length as u16).to_be_bytes());
        offset += LENGTH + length;
    }
    Ok(record)
}

/// The frame of a record. After an error the connection must end.
pub(crate) fn open(state: &mut TransportState, record: &[u8]) -> Result<(Kind, Vec<u8>)> {
    let fail = |reason: &str| Err(reason.to_owned());
    let mut rest = record;
    let mut frame = Vec::new();
    let mut known: Option<(u8, usize)> = None;
    let mut index = 0;
    let mut plain = vec![0; record.len().min(MAX_MESSAGE)];
    while !rest.is_empty() {
        let Some((length, tail)) = rest.split_first_chunk::<LENGTH>() else {
            return fail("record truncated");
        };
        let length = usize::from(u16::from_be_bytes(*length));
        if length < TAG + HEADER {
            return fail("invalid chunk length");
        }
        let Some((message, tail)) = tail.split_at_checked(length) else {
            return fail("record truncated");
        };
        rest = tail;
        let length = state.read_message(message, &mut plain).map_err(text)?;
        let (header, data) = plain[..length].split_at(HEADER);
        let (kind, flags) = (header[0], header[1]);
        let total = u32::from_be_bytes([header[2], header[3], header[4], header[5]]) as usize;
        if kind > 1 || flags & !(FIRST | FINAL) != 0 {
            return fail("invalid chunk header");
        }
        if (flags & FIRST != 0) != (index == 0) {
            return fail("FIRST flag mismatch");
        }
        match known {
            // The length must match what arrived before anything is allocated for it.
            None if record_length(total) != record.len() => return fail("record length mismatch"),
            None => {
                known = Some((kind, total));
                frame.reserve_exact(total);
            }
            Some(known) if known != (kind, total) => return fail("chunks disagree"),
            Some(_) => {}
        }
        let last = index + 1 == chunks(total);
        let expected = if last {
            total - index * MAX_DATA
        } else {
            MAX_DATA
        };
        if (flags & FINAL != 0) != last || data.len() != expected {
            return fail("chunk size mismatch");
        }
        if last && !rest.is_empty() {
            return fail("unexpected chunk after final");
        }
        frame.extend(data);
        index += 1;
    }
    match known {
        Some((kind, total)) if frame.len() == total => {
            let kind = if kind == 0 { Kind::Text } else { Kind::Binary };
            Ok((kind, frame))
        }
        _ => fail("record incomplete"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(text: &str) -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&text[at..at + 2], 16).unwrap())
            .collect()
    }

    fn pair() -> (TransportState, TransportState) {
        let (secret, public) = generate_keys().unwrap();
        let (mut client, mut daemon) = (initiator(&public).unwrap(), responder(&secret).unwrap());
        let hello = write(&mut client, b"a").unwrap();
        assert_eq!(read(&mut daemon, &hello).unwrap(), b"a");
        let ready = write(&mut daemon, b"b").unwrap();
        assert_eq!(read(&mut client, &ready).unwrap(), b"b");
        (
            client.into_transport_mode().unwrap(),
            daemon.into_transport_mode().unwrap(),
        )
    }

    /// The vector upstream checks its own implementation with.
    #[test]
    fn the_handshake_matches_the_published_vector() {
        let prologue = hex("4a6f686e2047616c74");
        let remote = hex("31e0303fd6418d2f8c0e78b91f22e8caed0fbe48656dcf4767e4834f701b8f62");
        let ephemeral = hex("893e28b9dc6ca8d611ab664754b8ceb7bac5117349a4439a6b0569da977c464a");
        let secret = hex("4a3acbfdb163dec651dfa3194dece676d437029c62a408b4c5ea9114246e4893");
        let answer = hex("bbdb4cdbd309f1a1f2e1456967fe288cadd6f712d65dc7b7793d5e63da6b375b");
        let mut client = builder()
            .unwrap()
            .prologue(&prologue)
            .unwrap()
            .remote_public_key(&remote)
            .unwrap()
            .fixed_ephemeral_key_for_testing_only(&ephemeral)
            .build_initiator()
            .unwrap();
        let mut daemon = builder()
            .unwrap()
            .prologue(&prologue)
            .unwrap()
            .local_private_key(&secret)
            .unwrap()
            .fixed_ephemeral_key_for_testing_only(&answer)
            .build_responder()
            .unwrap();
        let hello = write(&mut client, &hex("4c756477696720766f6e204d69736573")).unwrap();
        assert_eq!(
            hello,
            hex(
                "ca35def5ae56cec33dc2036731ab14896bc4c75dbb07a61f879f8e3afa4c79448134d00711fdb390\
                 a0d178fa008f6d47d2891e5ea18ae136c3b4c23ac384efb0"
            )
        );
        read(&mut daemon, &hello).unwrap();
        let ready = write(&mut daemon, &hex("4d757272617920526f746862617264")).unwrap();
        assert_eq!(
            ready,
            hex(
                "95ebc60d2b1fa672c1f46a8aa265ef51bfe38e7ccb39ec5be34069f1448088438ea16e3701bc0d77\
                 744f117bee22451c9afa7f4cdbbcff00c04a8ee0913c88"
            )
        );
        read(&mut client, &ready).unwrap();
        let mut client = client.into_transport_mode().unwrap();
        let mut message = [0; 64];
        let length = client
            .write_message(&hex("462e20412e20486179656b"), &mut message)
            .unwrap();
        assert_eq!(
            message[..length],
            hex("a62de29ce27cb80245d440d986ed816c156e9d757d7008df2198b0")
        );
    }

    #[test]
    fn frames_of_every_size_survive() {
        let (mut client, mut daemon) = pair();
        for size in [0, 1, MAX_DATA - 1, MAX_DATA, MAX_DATA + 1, 3 * MAX_DATA + 7] {
            let frame: Vec<u8> = (0..size).map(|at| at as u8).collect();
            let record = seal(&mut client, Kind::Binary, &frame).unwrap();
            assert_eq!(record.len(), record_length(size));
            assert_eq!(
                open(&mut daemon, &record).unwrap(),
                (Kind::Binary, frame.clone())
            );
            let record = seal(&mut daemon, Kind::Text, &frame).unwrap();
            assert_eq!(open(&mut client, &record).unwrap(), (Kind::Text, frame));
        }
    }

    /// What a relay makes of two records it was given to forward.
    type Tamper<'a> = &'a dyn Fn(Vec<u8>, Vec<u8>) -> Vec<u8>;

    #[test]
    fn a_relay_cannot_change_what_it_forwards() {
        let long = vec![7; MAX_DATA + 5];
        let tamper: [Tamper; 6] = [
            &|_, second| second,
            &|first, second| [first, second].concat(),
            &|first, _| first[..LENGTH + MAX_MESSAGE].to_vec(),
            &|first, _| first[LENGTH + MAX_MESSAGE..].to_vec(),
            &|mut first, _| {
                first[40] ^= 1;
                first
            },
            &|_, _| Vec::new(),
        ];
        for (at, tamper) in tamper.iter().enumerate() {
            let (mut client, mut daemon) = pair();
            let first = seal(&mut client, Kind::Text, &long).unwrap();
            let second = seal(&mut client, Kind::Text, b"second").unwrap();
            assert!(open(&mut daemon, &tamper(first, second)).is_err(), "{at}");
        }
        let (mut client, mut daemon) = pair();
        let record = seal(&mut client, Kind::Text, b"once").unwrap();
        assert!(open(&mut client, &record).is_err(), "reflected");
        assert!(open(&mut daemon, &record).is_ok());
        assert!(open(&mut daemon, &record).is_err(), "repeated");
    }
}
