//! Who may connect, and as whom (upstream `AccessService`).
//!
//! The daemon is either open, where everyone who reaches it is its owner, or protected, where a
//! client proves itself with the key of an enrolled device, an invitation or the password. A
//! process with the local credential is always the owner.
use std::path::{Path, PathBuf};
use std::sync::{Mutex, RwLock};

use paseo_core::database::DatabaseError;
use paseo_protocol::{
    AccessAccountAvatarSetRequest, AccessAccountEntry, AccessAccountUpdateRequest,
    AccessAccountUpsertExternalRequest, AccessAvatarPayload, AccessCredentialSummary,
    AccessCurrentAccount, AccessInvitationCreateRequest, AccessInvitationSummary,
    AccessInvitationTargetKind, AccessMode, AccessPolicy, AccessPolicySetRequest, DaemonPermission,
};
use paseo_relay::DaemonKeyPair;
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::services::plugin::Identity;

mod avatars;
pub(crate) mod grant;
pub(crate) mod scope;
pub(crate) mod session;
mod store;

pub(crate) use session::Principal;
pub(crate) use store::{Account, Device, Pending};
use store::{Store, Updated};

pub(crate) const OWNER: &str = "owner";
const DEFAULT_INVITATION_TTL_MS: u64 = 24 * 60 * 60 * 1000;
const MAX_INVITATION_TTL_MS: u64 = 30 * 24 * 60 * 60 * 1000;
const MAX_LABEL: usize = 128;

/// What a caller lacks.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Requirement {
    Any(Vec<DaemonPermission>),
    All(Vec<DaemonPermission>),
    ProvenDevice,
    OwnerAccount,
    Scope,
}

impl Requirement {
    pub(crate) fn to_json(&self) -> Value {
        match self {
            Self::Any(permissions) => json!({"kind": "any_permission", "permissions": permissions}),
            Self::All(permissions) => {
                json!({"kind": "all_permissions", "permissions": permissions})
            }
            Self::ProvenDevice => json!({"kind": "proven_device"}),
            Self::OwnerAccount => json!({"kind": "owner_account"}),
            Self::Scope => json!({"kind": "scope"}),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct AccessError {
    pub code: &'static str,
    pub message: String,
    pub(crate) requirement: Option<Requirement>,
}

impl std::fmt::Display for AccessError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for AccessError {}

impl AccessError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            requirement: None,
        }
    }

    fn invalid(message: impl Into<String>) -> Self {
        Self::new("invalid_input", message)
    }

    fn denied(message: impl Into<String>, requirement: Requirement) -> Self {
        Self {
            requirement: Some(requirement),
            ..Self::new("permission_denied", message)
        }
    }
}

impl From<DatabaseError> for AccessError {
    fn from(error: DatabaseError) -> Self {
        // Only messages written for callers reach them.
        tracing::error!(%error, "Access request failed");
        Self::new("access_error", "Access request failed")
    }
}

type Result<T, E = AccessError> = std::result::Result<T, E>;

/// Who makes a change.
#[derive(Clone, Debug)]
pub(crate) struct Actor {
    pub(crate) account_id: String,
    pub(crate) permissions: Vec<DaemonPermission>,
    pub(crate) device: Option<Device>,
    /// Started on this machine, by its owner.
    pub(crate) local: bool,
    /// Connected over the relay.
    pub(crate) relay: bool,
}

impl Actor {
    fn owner() -> Self {
        Self {
            account_id: OWNER.to_owned(),
            permissions: DaemonPermission::ALL.to_vec(),
            device: None,
            local: true,
            relay: false,
        }
    }

    fn manages(&self) -> bool {
        self.permissions.contains(&DaemonPermission::AccessManage)
    }

    fn require_manage(&self) -> Result<()> {
        if self.manages() {
            return Ok(());
        }
        Err(AccessError::denied(
            "Operation requires access.manage permission",
            Requirement::Any(vec![DaemonPermission::AccessManage]),
        ))
    }

    /// Managers administer the other accounts, but the owner is the root of trust.
    /// The account a request edits: the actor's own unless it names one.
    fn edits(&self, account_id: Option<String>) -> Result<String> {
        let id = account_id
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| self.account_id.clone());
        if id != self.account_id {
            self.require_manage()?;
            self.require_owner_for(&id)?;
        }
        Ok(id)
    }

    fn require_owner_for(&self, account_id: &str) -> Result<()> {
        if account_id == OWNER && self.account_id != OWNER {
            return Err(AccessError::denied(
                "Only the owner can modify the owner account",
                Requirement::OwnerAccount,
            ));
        }
        Ok(())
    }

    /// Nobody grants more than they hold.
    fn require_within(&self, granted: &[DaemonPermission]) -> Result<()> {
        let mut missing: Vec<DaemonPermission> = Vec::new();
        for permission in granted {
            if !self.permissions.contains(permission) && !missing.contains(permission) {
                missing.push(*permission);
            }
        }
        if missing.is_empty() {
            return Ok(());
        }
        let names: Vec<String> = missing
            .iter()
            .filter_map(|permission| Some(json!(permission).as_str()?.to_owned()))
            .collect();
        Err(AccessError::denied(
            format!("Caller lacks permission to grant: {}", names.join(", ")),
            Requirement::All(missing),
        ))
    }
}

/// What a committed change did, for the sessions and plugins it concerns.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Change {
    Policy {
        previous: AccessPolicy,
        policy: AccessPolicy,
        enrolled: Option<String>,
    },
    AccountCreated(String),
    AccountUpdated {
        id: String,
        label_changed: bool,
        permissions_changed: bool,
    },
    AccountRevoked(String),
    CredentialRevoked {
        id: String,
        account_id: Option<String>,
        /// The key of the device.
        device: Option<String>,
    },
    Invitation {
        action: &'static str,
        id: String,
        account_id: Option<String>,
    },
}

impl Change {
    fn updated(updated: &Updated) -> Self {
        let id = updated.account.id.clone();
        if updated.created {
            return Self::AccountCreated(id);
        }
        Self::AccountUpdated {
            id,
            label_changed: updated.label_changed,
            permissions_changed: updated.permissions_changed,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct PasswordStatus {
    pub(crate) configured: bool,
    pub(crate) managed_by_env: bool,
}

/// How a device signs in.
#[derive(Debug, PartialEq)]
pub(crate) enum SignIn {
    /// No account has the key.
    Unknown,
    Admitted {
        account_id: String,
    },
    Revoked(AccessError),
}

/// What every connection asks for. The store is the only place that changes it.
struct Mirror {
    policy: AccessPolicy,
    accounts: Vec<Account>,
    credentials: Vec<AccessCredentialSummary>,
    password: PasswordStatus,
}

pub(crate) struct Access {
    home: PathBuf,
    store: Mutex<Store>,
    mirror: RwLock<Mirror>,
    changes: watch::Sender<()>,
    /// Clients pair with them over a relay. They also name this daemon in what a device signs.
    pub(crate) keys: DaemonKeyPair,
}

impl Access {
    pub(crate) fn open(home: &Path, password: PasswordStatus) -> Result<Self, String> {
        let keys = DaemonKeyPair::load_or_create(home)
            .map_err(|error| format!("Failed to load the daemon keypair: {error}"))?;
        let load = || -> Result<Self, DatabaseError> {
            let store = Store::open(home)?;
            Ok(Self {
                home: home.to_owned(),
                mirror: RwLock::new(Mirror {
                    policy: store.policy()?,
                    accounts: store.accounts()?,
                    credentials: store.credentials()?,
                    password,
                }),
                store: Mutex::new(store),
                changes: watch::channel(()).0,
                keys,
            })
        };
        let access = load().map_err(|error| error.to_string())?;
        access
            .record_password(None)
            .map_err(|error| error.message)?;
        Ok(access)
    }

    fn mirror(&self) -> std::sync::RwLockReadGuard<'_, Mirror> {
        self.mirror.read().expect("access mirror poisoned")
    }

    /// Runs a change and publishes what it left behind, also after a refusal: a refused
    /// request changed nothing.
    fn change<T>(&self, work: impl FnOnce(&Store) -> Result<T>) -> Result<T> {
        let store = self.store.lock().expect("access store poisoned");
        let result = work(&store)?;
        let (policy, accounts, credentials) =
            (store.policy()?, store.accounts()?, store.credentials()?);
        {
            let mut mirror = self.mirror.write().expect("access mirror poisoned");
            mirror.policy = policy;
            mirror.accounts = accounts;
            mirror.credentials = credentials;
        }
        self.changes.send_replace(());
        Ok(result)
    }

    /// Changes whenever the directory of accounts may look different.
    pub(crate) fn subscribe(&self) -> watch::Receiver<()> {
        self.changes.subscribe()
    }

    /// A password is a way in for the owner under access control, so having one turns it on.
    pub(crate) fn policy(&self) -> AccessPolicy {
        self.mirror().policy()
    }

    pub(crate) fn is_protected(&self) -> bool {
        self.policy().mode == AccessMode::Protected
    }

    /// Whether whoever connects this way has to sign in.
    pub(crate) fn requires_auth(&self, relay: bool) -> bool {
        let policy = self.policy();
        policy.mode == AccessMode::Protected || (relay && policy.relay_requires_auth)
    }

    pub(crate) fn password(&self) -> PasswordStatus {
        self.mirror().password
    }

    pub(crate) fn set_password(&self, password: PasswordStatus) {
        self.mirror
            .write()
            .expect("access mirror poisoned")
            .password = password;
    }

    /// The account, unless it is revoked.
    pub(crate) fn account(&self, id: &str) -> Option<Account> {
        self.mirror()
            .accounts
            .iter()
            .find(|account| account.id == id && !account.revoked)
            .cloned()
    }

    /// The credential a device signs in to the account with.
    pub(crate) fn credential(&self, account_id: &str, public_key_b64: &str) -> Option<String> {
        self.mirror()
            .credentials
            .iter()
            .find(|own| own.account_id == account_id && own.public_key_b64 == public_key_b64)
            .map(|own| own.id.clone())
    }

    /// The kinds of credentials a client may retry with (upstream `acceptedAuthMethods`).
    pub(crate) fn accepts(&self, reason: &str) -> &'static [&'static str] {
        match reason {
            "password_required" | "incorrect_password" => &["password"],
            "auth_required" | "invalid_credential" if self.password().configured => {
                &["password", "device_auth", "invite"]
            }
            "auth_required" | "invalid_credential" | "account_revoked" => {
                &["device_auth", "invite"]
            }
            "invalid_invite" | "invite_expired" => &["invite"],
            _ => &[],
        }
    }

    pub(crate) fn sign_in(&self, public_key_b64: &str) -> Result<SignIn> {
        let store = self.store.lock().expect("access store poisoned");
        let signed_in = store.signed_in(public_key_b64)?;
        if signed_in.is_some() {
            // The device was used just now.
            let credentials = store.credentials()?;
            let mut mirror = self.mirror.write().expect("access mirror poisoned");
            mirror.credentials = credentials;
        }
        Ok(match signed_in {
            None => SignIn::Unknown,
            Some((_, account)) if account.revoked => SignIn::Revoked(AccessError::new(
                "account_revoked",
                "Account has been revoked",
            )),
            Some((credential, _)) if credential.revoked_at.0.is_some() => SignIn::Revoked(
                AccessError::new("invalid_credential", "Device credential has been revoked"),
            ),
            Some((_, account)) => SignIn::Admitted {
                account_id: account.id,
            },
        })
    }

    /// Remembers the device of someone who knows the password.
    pub(crate) fn enroll_owner(&self, device: &Device) -> Result<String> {
        self.change(|store| Ok(store.enroll_owner(device)?))
    }

    pub(crate) fn invited(&self, token: &str) -> Result<Option<Pending>> {
        let store = self.store.lock().expect("access store poisoned");
        Ok(store.invited(token)?)
    }

    /// The account the device signs in to from now on.
    pub(crate) fn redeem(&self, token: &str, device: &Device) -> Result<(String, Vec<Change>)> {
        let redeemed = self.change(|store| store.redeem(token, device)?)?;
        let id = redeemed.account.id;
        let mut changes = Vec::new();
        if redeemed.created_account {
            changes.push(Change::AccountCreated(id.clone()));
        }
        changes.push(Change::Invitation {
            action: "redeemed",
            id: redeemed.invitation_id,
            account_id: Some(id.clone()),
        });
        Ok((id, changes))
    }

    pub(crate) fn status(&self, actor: &Actor) -> Result<(AccessPolicy, AccessCurrentAccount)> {
        let account = self.account(&actor.account_id).ok_or_else(|| {
            AccessError::new("account_revoked", "Account is revoked or unavailable")
        })?;
        Ok((
            self.policy(),
            AccessCurrentAccount {
                id: account.id,
                service: account.service,
                label: account.label,
                avatar_revision: account.avatar_revision.into(),
                permissions: account.permissions,
            },
        ))
    }

    /// The policy a request asks for.
    pub(crate) fn preview(&self, request: &AccessPolicySetRequest) -> AccessPolicy {
        let current = self.policy();
        let (mode, relay) = store::next_policy(&current, request.mode, request.relay_requires_auth);
        AccessPolicy {
            mode,
            relay_requires_auth: relay,
            updated_at: current.updated_at,
        }
    }

    pub(crate) fn set_policy(
        &self,
        actor: &Actor,
        request: &AccessPolicySetRequest,
    ) -> Result<Change> {
        actor.require_manage()?;
        let current = self.policy();
        let password = self.password();
        if request.mode == Some(AccessMode::Open) && password.configured {
            return Err(AccessError::invalid(if password.managed_by_env {
                "Access control cannot be disabled while PASEO_PASSWORD is set"
            } else {
                "Remove the daemon password before disabling access control"
            }));
        }
        if request.relay_requires_auth == Some(false) && current.relay_requires_auth {
            return Err(AccessError::invalid(
                "Invite-only relay cannot be turned off",
            ));
        }
        // A remote caller that turns access control on would lock itself out.
        let locks_out = request.mode == Some(AccessMode::Protected)
            || (actor.relay
                && request.relay_requires_auth == Some(true)
                && !current.relay_requires_auth);
        if locks_out && current.mode == AccessMode::Open && !actor.local && actor.device.is_none() {
            return Err(AccessError::denied(
                "Turning on authentication from a remote connection requires a proven device key",
                Requirement::ProvenDevice,
            ));
        }
        // An open daemon admits everyone as its owner.
        if request.mode == Some(AccessMode::Open)
            && current.mode == AccessMode::Protected
            && !DaemonPermission::ALL
                .iter()
                .all(|permission| actor.permissions.contains(permission))
        {
            return Err(AccessError::denied(
                "Relaxing the access policy requires every owner permission",
                Requirement::All(DaemonPermission::ALL.to_vec()),
            ));
        }
        self.apply_policy(Some(actor), request.mode, request.relay_requires_auth)
    }

    fn apply_policy(
        &self,
        actor: Option<&Actor>,
        mode: Option<AccessMode>,
        relay: Option<bool>,
    ) -> Result<Change> {
        let previous = self.policy();
        let enrolled = self.change(|store| {
            let stored = store.policy()?;
            let (next_mode, next_relay) = store::next_policy(&stored, mode, relay);
            let enrolls = next_mode == AccessMode::Protected
                || (relay == Some(true) && !stored.relay_requires_auth);
            let device = actor
                .filter(|_| enrolls)
                .and_then(|actor| Some((actor.account_id.as_str(), actor.device.as_ref()?)));
            store.set_policy(next_mode, next_relay, device)?
        })?;
        Ok(Change::Policy {
            previous,
            policy: self.policy(),
            enrolled,
        })
    }

    /// Call after a password is set. Removing it later leaves access control on.
    pub(crate) fn record_password(&self, actor: Option<&Actor>) -> Result<Option<Change>> {
        let password = self.password();
        // `PASEO_PASSWORD` is not written down: without it the stored policy is back.
        if !password.configured
            || password.managed_by_env
            || self.mirror().policy.mode == AccessMode::Protected
        {
            return Ok(None);
        }
        self.apply_policy(actor, Some(AccessMode::Protected), None)
            .map(Some)
    }

    /// Accounts and devices, and the open invitations for those who manage them.
    pub(crate) fn directory(
        &self,
        actor: &Actor,
    ) -> Result<(
        Vec<AccessAccountEntry>,
        Option<Vec<AccessInvitationSummary>>,
    )> {
        let manages = actor.manages();
        let accounts = {
            let mirror = self.mirror();
            let active = mirror.accounts.iter().filter(|account| !account.revoked);
            active.map(|account| mirror.entry(account, actor)).collect()
        };
        let invitations = if manages {
            Some(self.invitations(actor)?)
        } else {
            None
        };
        Ok((accounts, invitations))
    }

    pub(crate) fn update_account(
        &self,
        actor: &Actor,
        mut request: AccessAccountUpdateRequest,
    ) -> Result<(AccessAccountEntry, Vec<Change>)> {
        let id = actor.edits(request.account_id.take())?;
        // Both decide how an account is treated, so nobody edits their own.
        if request.permissions.is_some() || request.metadata.is_some() {
            actor.require_manage()?;
        }
        if let Some(permissions) = &request.permissions {
            if permissions.is_empty() {
                return Err(AccessError::invalid("At least one permission is required"));
            }
            actor.require_within(permissions)?;
        }
        if let Some(label) = &request.label {
            check_label(label)?;
        }
        let updated = self.change(|store| store.update_account(&id, request)?)?;
        Ok(self.updated(actor, updated))
    }

    /// The account and the revision of its new image.
    pub(crate) fn set_avatar(
        &self,
        actor: &Actor,
        request: AccessAccountAvatarSetRequest,
    ) -> Result<(String, Option<String>, Change)> {
        let id = actor.edits(request.account_id)?;
        let revision = self.change(|store| {
            store.live_account(&id)??;
            avatars::replace(&self.home, &id, &request.source, |revision| {
                Ok(store.set_avatar_revision(&id, revision)?)
            })
        })?;
        let change = Change::AccountUpdated {
            id: id.clone(),
            label_changed: false,
            permissions_changed: false,
        };
        Ok((id, revision, change))
    }

    /// The image of an account and its revision, unless it has none.
    pub(crate) fn avatar(&self, id: &str) -> Result<Option<(String, AccessAvatarPayload)>> {
        // Changes hold the store, so the image belongs to the revision.
        let _store = self.store.lock().expect("access store poisoned");
        let mirror = self.mirror();
        let account = mirror
            .accounts
            .iter()
            .find(|account| account.id == id)
            .ok_or_else(|| AccessError::new("account_not_found", "Account not found"))?;
        Ok(account
            .avatar_revision
            .clone()
            .and_then(|revision| Some((revision, avatars::read(&self.home, id)?))))
    }

    pub(crate) fn upsert_external(
        &self,
        actor: &Actor,
        request: AccessAccountUpsertExternalRequest,
    ) -> Result<(AccessAccountEntry, Vec<Change>)> {
        actor.require_manage()?;
        actor.require_within(&request.permissions)?;
        if request.provider.trim().is_empty()
            || request.subject.trim().is_empty()
            || request.permissions.is_empty()
        {
            return Err(AccessError::invalid(
                "provider, subject, label, and at least one permission are required",
            ));
        }
        check_label(&request.label)?;
        let updated = self.change(|store| store.upsert_external(request)?)?;
        Ok(self.updated(actor, updated))
    }

    /// The id of the account that a plugin signed someone in to (upstream
    /// `resolvePluginAuthenticatedAccount`).
    pub(crate) fn authenticated(&self, identity: Identity) -> Result<(String, Vec<Change>)> {
        let revoked = || AccessError::new("account_revoked", "Account is revoked");
        let refused = |message| AccessError::new("invalid_credential", message);
        let (provider, subject, label, permissions, service, metadata) = match identity {
            Identity::Account { account_id } => {
                let mirror = self.mirror();
                let account = mirror.accounts.iter().find(|own| own.id == account_id);
                return match account {
                    None => Err(refused("Account not found")),
                    Some(account) if account.revoked => Err(revoked()),
                    Some(_) => Ok((account_id, Vec::new())),
                };
            }
            Identity::External {
                provider,
                subject,
                label,
                permissions,
                service,
                metadata,
            } => (provider, subject, label, permissions, service, metadata),
        };
        let updated = self.change(|store| {
            let existing = store.external_account(provider.trim(), subject.trim())?;
            if existing.as_ref().is_some_and(|account| account.revoked) {
                return Err(revoked());
            }
            let (known_label, known_permissions) = existing
                .map(|account| (account.label, account.permissions))
                .unzip();
            let permissions = permissions
                .or(known_permissions)
                .filter(|permissions| !permissions.is_empty())
                .ok_or_else(|| refused("External identity requires at least one permission"))?;
            let label = label
                .or(known_label)
                .unwrap_or_else(|| subject.chars().take(MAX_LABEL).collect());
            store.upsert_external(AccessAccountUpsertExternalRequest {
                request_id: String::new(),
                provider,
                subject,
                label,
                service,
                permissions,
                metadata,
                allow_reactivate: None,
            })?
        })?;
        let id = updated.account.id.clone();
        Ok((id, vec![Change::updated(&updated)]))
    }

    fn updated(&self, actor: &Actor, updated: Updated) -> (AccessAccountEntry, Vec<Change>) {
        let change = Change::updated(&updated);
        (self.mirror().entry(&updated.account, actor), vec![change])
    }

    pub(crate) fn revoke_account(&self, actor: &Actor, id: &str) -> Result<Vec<Change>> {
        actor.require_manage()?;
        if id == OWNER {
            return Err(AccessError::new(
                "cannot_revoke_owner",
                "Built-in owner account cannot be revoked",
            ));
        }
        let revoked = self.change(|store| {
            let revoked = store.revoke_account(id)?;
            if revoked && let Err(error) = avatars::remove(&self.home, id) {
                tracing::warn!(%error, "Cannot remove the image of a revoked account");
            }
            Ok(revoked)
        })?;
        Ok(revoked
            .then(|| Change::AccountRevoked(id.to_owned()))
            .into_iter()
            .collect())
    }

    pub(crate) fn revoke_credential(&self, actor: &Actor, id: &str) -> Result<Vec<Change>> {
        let account_id = {
            let store = self.store.lock().expect("access store poisoned");
            store.credential_account(id)?
        };
        if actor.manages() {
            if let Some(account_id) = &account_id {
                actor.require_owner_for(account_id)?;
            }
        } else if account_id.as_ref() != Some(&actor.account_id) {
            // An unknown id gets the same answer, so nobody finds out which ones exist.
            return Err(AccessError::denied(
                "You can only revoke your own devices",
                Requirement::Any(vec![DaemonPermission::AccessManage]),
            ));
        }
        let device = {
            let mirror = self.mirror();
            let own = mirror.credentials.iter().find(|own| own.id == id);
            own.map(|own| own.public_key_b64.clone())
        };
        let revoked = self.change(|store| Ok(store.revoke_credential(id)?))?;
        Ok(revoked
            .then(|| Change::CredentialRevoked {
                id: id.to_owned(),
                account_id,
                device,
            })
            .into_iter()
            .collect())
    }

    pub(crate) fn invitations(&self, actor: &Actor) -> Result<Vec<AccessInvitationSummary>> {
        actor.require_manage()?;
        let store = self.store.lock().expect("access store poisoned");
        Ok(store.invitations()?)
    }

    pub(crate) fn create_invitation(
        &self,
        actor: &Actor,
        mut request: AccessInvitationCreateRequest,
    ) -> Result<(AccessInvitationSummary, String, Change)> {
        actor.require_manage()?;
        let expires_in = request.expires_in_ms.unwrap_or(DEFAULT_INVITATION_TTL_MS);
        if !(1..=MAX_INVITATION_TTL_MS).contains(&expires_in) {
            return Err(AccessError::invalid(format!(
                "expiresInMs must be between 1 and {MAX_INVITATION_TTL_MS}"
            )));
        }
        let label = request.target_label.take();
        let label = label
            .as_deref()
            .map(str::trim)
            .filter(|label| !label.is_empty());
        if let Some(label) = label {
            check_label(label)?;
        }
        let label = label.map(str::to_owned);
        if request.target_kind == AccessInvitationTargetKind::ExistingAccount {
            let id = request.target_account_id.as_deref().ok_or_else(|| {
                AccessError::invalid("targetAccountId is required for existing_account invitations")
            })?;
            let target = {
                let mirror = self.mirror();
                mirror.accounts.iter().find(|own| own.id == id).cloned()
            }
            .ok_or_else(|| AccessError::new("account_not_found", "Target account not found"))?;
            if target.revoked {
                return Err(AccessError::new(
                    "account_revoked",
                    "Target account is revoked",
                ));
            }
            actor.require_owner_for(id)?;
            actor.require_within(&target.permissions)?;
            request.target_label = label.or(Some(target.label));
        } else {
            let permissions = request.target_permissions.as_deref().unwrap_or_default();
            if permissions.is_empty() {
                return Err(AccessError::invalid(
                    "targetPermissions is required for new_account invitations",
                ));
            }
            actor.require_within(permissions)?;
            request.target_label = Some(label.ok_or_else(|| {
                AccessError::invalid("targetLabel is required for new_account invitations")
            })?);
        }
        let (invitation, token) = self.change(|store| {
            Ok(store.create_invitation(&actor.account_id, &request, expires_in as i64)?)
        })?;
        let change = Change::Invitation {
            action: "created",
            id: invitation.id.clone(),
            account_id: invitation.target_account_id.0.clone(),
        };
        Ok((invitation, token, change))
    }

    pub(crate) fn revoke_invitation(&self, actor: &Actor, id: &str) -> Result<Vec<Change>> {
        actor.require_manage()?;
        self.change(|store| {
            let Some(target) = store.open_invitation(id)? else {
                return Ok(Vec::new());
            };
            if let Some(account_id) = &target.account_id {
                actor.require_owner_for(account_id)?;
            }
            if !store.revoke_invitation(id)? {
                return Ok(Vec::new());
            }
            Ok(vec![Change::Invitation {
                action: "revoked",
                id: id.to_owned(),
                account_id: target.account_id,
            }])
        })
    }

    /// Whether the actor may end the sessions of these accounts.
    pub(crate) fn authorize_evict<'a>(
        &self,
        actor: &Actor,
        accounts: impl IntoIterator<Item = &'a str>,
    ) -> Result<()> {
        actor.require_manage()?;
        accounts
            .into_iter()
            .try_for_each(|id| actor.require_owner_for(id))
    }
}

impl Mirror {
    fn policy(&self) -> AccessPolicy {
        let mut policy = self.policy.clone();
        if self.password.configured {
            policy.mode = AccessMode::Protected;
            policy.relay_requires_auth = true;
        }
        policy
    }

    /// What the actor may see of an account. Everyone sees their own devices.
    fn entry(&self, account: &Account, actor: &Actor) -> AccessAccountEntry {
        let own = || {
            self.credentials
                .iter()
                .filter(|credential| credential.account_id == account.id)
                .cloned()
                .collect()
        };
        if actor.manages() {
            return account.entry(own());
        }
        AccessAccountEntry {
            credentials: (account.id == actor.account_id).then(own),
            ..account.public_entry()
        }
    }
}

fn check_label(label: &str) -> Result<()> {
    let length = label.trim().encode_utf16().count();
    if (1..=MAX_LABEL).contains(&length) {
        return Ok(());
    }
    Err(AccessError::invalid(format!(
        "The account name must have 1 to {MAX_LABEL} characters"
    )))
}

/// What the owner of a stopped daemon can do with its accounts, to get back in after a lockout.
/// The next start of the daemon reads what this wrote (upstream `openOfflineAccess`).
pub struct OfflineAccess(Access);

impl OfflineAccess {
    /// The caller holds the lock of the home, or knows that no daemon runs in it.
    pub fn open(home: &Path) -> Result<Self, String> {
        paseo_core::private_files::ensure_private_directory(home)
            .map_err(|error| error.to_string())?;
        // A damaged config must not block the way back in.
        let configured = paseo_core::read_persisted_config(home, false)
            .ok()
            .and_then(|config| config.daemon?.auth?.password)
            .is_some();
        let password = PasswordStatus {
            configured,
            managed_by_env: false,
        };
        Access::open(home, password).map(Self)
    }

    pub fn status(&self) -> Result<(AccessPolicy, AccessCurrentAccount)> {
        self.0.status(&Actor::owner())
    }

    pub fn set_policy(&self, request: &AccessPolicySetRequest) -> Result<AccessPolicy> {
        self.0.set_policy(&Actor::owner(), request)?;
        Ok(self.0.policy())
    }

    pub fn list(&self) -> Result<(Vec<AccessAccountEntry>, Vec<AccessInvitationSummary>)> {
        let (accounts, invitations) = self.0.directory(&Actor::owner())?;
        Ok((accounts, invitations.unwrap_or_default()))
    }

    pub fn create_invitation(
        &self,
        request: AccessInvitationCreateRequest,
    ) -> Result<(AccessInvitationSummary, String)> {
        let (invitation, token, _) = self.0.create_invitation(&Actor::owner(), request)?;
        Ok((invitation, token))
    }

    /// Whether there was anything to revoke.
    pub fn revoke_account(&self, id: &str) -> Result<bool> {
        Ok(!self.0.revoke_account(&Actor::owner(), id)?.is_empty())
    }

    pub fn revoke_credential(&self, id: &str) -> Result<bool> {
        Ok(!self.0.revoke_credential(&Actor::owner(), id)?.is_empty())
    }

    pub fn revoke_invitation(&self, id: &str) -> Result<bool> {
        Ok(!self.0.revoke_invitation(&Actor::owner(), id)?.is_empty())
    }
}

#[cfg(test)]
mod tests;
