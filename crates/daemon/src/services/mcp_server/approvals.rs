//! Sign-ins waiting for the owner, and approval codes the owner made. Both live only in memory and
//! expire quickly. A browser holds a secret key to its sign-in; Paseo clients see only its ID.
use std::collections::HashMap;

use paseo_core::auth::random_bytes;
use paseo_protocol::{DaemonPermission, McpServerApproval};

use super::base64url_encode;
use super::oauth::Request;
use crate::integrations::sha256_hex;
use crate::router::iso8601_utc_from_unix_ms;

pub(super) const APPROVAL_TTL_MS: i64 = 3 * 60_000;
const MAX_PENDING_APPROVALS: usize = 20;
const APPROVAL_CODE_TTL_MS: i64 = 10 * 60_000;
const MAX_APPROVAL_CODES: usize = 10;
/// Crockford base32, so a code read aloud or retyped stays unambiguous.
const CODE_ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const CODE_LENGTH: usize = 10;

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Outcome {
    Pending,
    Approved(Vec<DaemonPermission>),
    Denied,
}

#[derive(Clone)]
pub(super) struct Waiting {
    pub approval: McpServerApproval,
    pub request: Request,
    pub outcome: Outcome,
    browser_key: String,
    expires_at: i64,
}

impl Waiting {
    fn undecided(&self, now: i64) -> bool {
        self.outcome == Outcome::Pending && self.expires_at > now
    }

    /// Whether this is the same attempt: the same client with the same PKCE challenge.
    fn is_for(&self, request: &Request) -> bool {
        self.request.client.id == request.client.id
            && self.request.code_challenge == request.code_challenge
    }
}

struct Code {
    permissions: Vec<DaemonPermission>,
    expires_at: i64,
}

#[derive(Default)]
pub(super) struct Approvals {
    /// Oldest first. Anyone who reaches the listener can fill it, so a code never needs a place.
    waiting: Vec<Waiting>,
    codes: HashMap<String, Code>,
}

#[derive(Debug)]
pub(super) enum OpenError {
    Limit,
    Io(std::io::Error),
}

impl From<std::io::Error> for OpenError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

fn normalize(code: &str) -> String {
    code.to_uppercase()
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .map(|c| match c {
            'I' | 'L' => '1',
            'O' => '0',
            c => c,
        })
        .collect()
}

impl Approvals {
    /// Approvals the owner can still decide.
    pub(super) fn list(&self, now: i64) -> Vec<McpServerApproval> {
        self.waiting
            .iter()
            .filter(|entry| entry.undecided(now))
            .map(|entry| entry.approval.clone())
            .collect()
    }

    /// Forgets the sign-ins that ran out of time. Whether there were any.
    pub(super) fn expire(&mut self, now: i64) -> bool {
        let before = self.waiting.len();
        self.waiting.retain(|entry| entry.expires_at > now);
        self.waiting.len() != before
    }

    /// The key of the browser that waits for the owner, and whether it is new. A reloaded page
    /// does not ask the owner twice.
    pub(super) fn open(
        &mut self,
        request: &Request,
        now: i64,
    ) -> Result<(String, bool), OpenError> {
        self.expire(now);
        if let Some(entry) = self
            .waiting
            .iter()
            .find(|entry| entry.undecided(now) && entry.is_for(request))
        {
            return Ok((entry.browser_key.clone(), false));
        }
        if self.waiting.len() >= MAX_PENDING_APPROVALS {
            return Err(OpenError::Limit);
        }
        let browser_key = base64url_encode(&random_bytes::<32>()?);
        let digits = u64::from_le_bytes(random_bytes()?) % 1_000_000;
        let expires_at = now + APPROVAL_TTL_MS;
        self.waiting.push(Waiting {
            approval: McpServerApproval {
                id: base64url_encode(&random_bytes::<12>()?),
                client_name: request.client.name.clone(),
                redirect_host: request.redirect_host(),
                verification_code: format!("{:03}-{:03}", digits / 1_000, digits % 1_000),
                created_at: iso8601_utc_from_unix_ms(now),
                expires_at: iso8601_utc_from_unix_ms(expires_at),
            },
            request: request.clone(),
            outcome: Outcome::Pending,
            browser_key: browser_key.clone(),
            expires_at,
        });
        Ok((browser_key, true))
    }

    /// The sign-in a browser key belongs to. One the owner settled is handed over only once.
    pub(super) fn take(&mut self, browser_key: &str, now: i64) -> Option<Waiting> {
        self.expire(now);
        let index = self
            .waiting
            .iter()
            .position(|entry| entry.browser_key == browser_key)?;
        Some(match self.waiting[index].outcome {
            Outcome::Pending => self.waiting[index].clone(),
            _ => self.waiting.remove(index),
        })
    }

    /// Whether the sign-in still waited for a decision.
    pub(super) fn decide(&mut self, id: &str, outcome: Outcome, now: i64) -> bool {
        let entry = self
            .waiting
            .iter_mut()
            .find(|entry| entry.approval.id == id && entry.undecided(now));
        let Some(entry) = entry else { return false };
        entry.outcome = outcome;
        true
    }

    /// Spends a valid code on `request` and settles a sign-in waiting for the same attempt. Codes
    /// carry 50 random bits and at most ten are open, so guessing one is not practical.
    pub(super) fn redeem(
        &mut self,
        request: &Request,
        input: &str,
        now: i64,
    ) -> Option<Vec<DaemonPermission>> {
        let key = sha256_hex(normalize(input).as_bytes());
        if self.codes.get(&key)?.expires_at <= now {
            return None;
        }
        let code = self.codes.remove(&key)?;
        self.waiting
            .retain(|entry| !(entry.undecided(now) && entry.is_for(request)));
        Some(code.permissions)
    }

    /// The code and when it expires.
    pub(super) fn create_code(
        &mut self,
        permissions: Vec<DaemonPermission>,
        now: i64,
    ) -> Result<(String, i64), OpenError> {
        self.codes.retain(|_, code| code.expires_at > now);
        if self.codes.len() >= MAX_APPROVAL_CODES {
            return Err(OpenError::Limit);
        }
        let code: String = random_bytes::<CODE_LENGTH>()?
            .iter()
            .map(|byte| CODE_ALPHABET[usize::from(byte % 32)] as char)
            .collect();
        let expires_at = now + APPROVAL_CODE_TTL_MS;
        self.codes.insert(
            sha256_hex(code.as_bytes()),
            Code {
                permissions,
                expires_at,
            },
        );
        Ok((format!("{}-{}", &code[..5], &code[5..]), expires_at))
    }

    /// Forgets everything, as when sign-in is turned off. Whether a sign-in was waiting.
    pub(super) fn clear(&mut self) -> bool {
        self.codes.clear();
        let waited = !self.waiting.is_empty();
        self.waiting.clear();
        waited
    }
}

pub(super) fn code_limit() -> String {
    format!("At most {MAX_APPROVAL_CODES} approval codes can be open. Wait for one to expire.")
}

#[cfg(test)]
mod tests {
    use super::super::oauth::{OAuthServer, params, tests::CHALLENGE};
    use super::*;
    use DaemonPermission as P;
    use serde_json::json;

    fn request(name: &str) -> Request {
        let server = OAuthServer::new([1; 32]);
        let client = server
            .register(&json!({"client_name":name,"redirect_uris":["https://app.example/cb"]}))
            .unwrap();
        let query = format!(
            "client_id={}&redirect_uri=https://app.example/cb&response_type=code\
             &code_challenge={CHALLENGE}&code_challenge_method=S256",
            client.id
        );
        server
            .check(&params(query.as_bytes()), "https://mcp.example.com")
            .unwrap()
    }

    #[test]
    fn a_reloaded_page_waits_for_the_same_decision_and_gets_it_once() {
        let mut approvals = Approvals::default();
        let app = request("App");
        let (key, new) = approvals.open(&app, 0).unwrap();
        assert!(new);
        assert_eq!(approvals.open(&app, 1).unwrap(), (key.clone(), false));
        let listed = approvals.list(1);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].redirect_host, "app.example");
        assert!(approvals.take(&key, 1).unwrap().outcome == Outcome::Pending);
        let approve = || Outcome::Approved(vec![P::DaemonRead]);
        assert!(approvals.decide(&listed[0].id, approve(), 2));
        assert!(!approvals.decide(&listed[0].id, Outcome::Denied, 2));
        assert!(approvals.list(2).is_empty());
        assert!(approvals.take(&key, 3).unwrap().outcome == approve());
        assert!(approvals.take(&key, 3).is_none());
    }

    #[test]
    fn a_sign_in_expires_and_only_twenty_wait() {
        let mut approvals = Approvals::default();
        for index in 0..MAX_PENDING_APPROVALS {
            approvals
                .open(&request(&format!("App {index}")), 0)
                .unwrap();
        }
        let late = request("Late");
        assert!(matches!(approvals.open(&late, 1), Err(OpenError::Limit)));
        assert!(approvals.open(&late, APPROVAL_TTL_MS).is_ok());
        assert_eq!(approvals.list(APPROVAL_TTL_MS).len(), 1);
    }

    #[test]
    fn a_code_is_typed_loosely_and_works_once() {
        let mut approvals = Approvals::default();
        let app = request("App");
        approvals.open(&app, 0).unwrap();
        let (code, expires_at) = approvals.create_code(vec![P::WorkspaceRead], 0).unwrap();
        assert_eq!(code.len(), 11);
        let typed = format!(
            " {} ",
            code.to_lowercase().replace('-', " ").replace('1', "l")
        );
        assert_eq!(approvals.redeem(&app, &typed, expires_at), None);
        assert_eq!(
            approvals.redeem(&app, &typed, 1),
            Some(vec![P::WorkspaceRead])
        );
        assert_eq!(approvals.redeem(&app, &code, 1), None);
        assert!(approvals.list(1).is_empty());
        for _ in 0..MAX_APPROVAL_CODES {
            approvals.create_code(Vec::new(), 1).unwrap();
        }
        assert!(approvals.create_code(Vec::new(), 1).is_err());
    }
}
