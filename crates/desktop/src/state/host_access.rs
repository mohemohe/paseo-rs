//! Who may connect to the host the settings page shows (upstream `devices/access`).
use super::*;
use paseo_protocol::{
    AccessAccountEntry, AccessCurrentAccount, AccessInvitationCreateRequest,
    AccessInvitationCreateResponsePayload, AccessInvitationSummary, AccessInvitationTargetKind,
    AccessMode, AccessPolicy, DaemonPermission, DaemonSessionSummary, DaemonSessionTransport,
    ExtraListenerState, TailscaleState, role_permissions,
};
use std::collections::HashSet;
use std::time::Duration;

/// The root of trust: only that account may change it.
const BUILT_IN_OWNER: &str = "owner";
/// Short on purpose: the link is a credential that goes through a chat or a QR code.
const INVITE_EXPIRES_IN_MS: u64 = 10 * 60_000;
/// The daemon refuses a longer account label.
pub(super) const MAX_ACCOUNT_LABEL: usize = 128;

#[derive(Clone, Debug, PartialEq)]
#[doc(hidden)]
pub struct AccessSnapshot {
    /// What the session may do. Hosts that omit it grant everything.
    pub permissions: Option<Vec<DaemonPermission>>,
    pub policy: AccessPolicy,
    pub current_account: AccessCurrentAccount,
    pub accounts: Vec<AccessAccountEntry>,
    pub invitations: Vec<AccessInvitationSummary>,
    /// The key of this device, unless it never paired.
    pub device_key: Option<String>,
}

impl AccessSnapshot {
    pub(crate) fn may(&self, permission: DaemonPermission) -> bool {
        self.permissions
            .as_ref()
            .is_none_or(|held| held.contains(&permission))
    }
}

/// A change to who may connect.
#[derive(Clone, PartialEq, Eq)]
#[doc(hidden)]
pub enum AccessChange {
    Protect,
    /// One way: the host keeps asking for invitations over the relay from then on.
    RequireRelayInvites,
    /// The password keeps access control on, so it goes along.
    Open {
        remove_password: bool,
        current_password: Option<String>,
    },
    RevokeAccount(String),
    RevokeCredential(String),
    RevokeInvitation(String),
}

/// A change that waits for the user to confirm it, and who it is about.
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum AccessConfirm {
    Protect,
    RequireRelayInvites,
    Open,
    Revoke { change: AccessChange, name: String },
}

#[derive(Default)]
#[doc(hidden)]
pub struct HostAccess {
    pub snapshot: Option<AccessSnapshot>,
    pub error: Option<String>,
    pub(crate) toggled: HashSet<String>,
    pub(crate) confirm: Option<AccessConfirm>,
    pub(crate) current_password: TextEdit,
    pub(crate) saving: bool,
    pub(crate) change_error: Option<String>,
    pub(crate) invite: Option<InviteForm>,
    pub(crate) profile: Option<ProfileForm>,
    /// When the remaining times were last drawn.
    drawn_at: i64,
}

#[derive(Debug, PartialEq)]
pub(crate) struct DeviceView {
    pub id: String,
    pub label: String,
    pub last_used_at: String,
    pub this_device: bool,
    /// `None` while the live sessions are unknown, which is not the same as offline.
    pub online: Option<bool>,
    pub can_revoke: bool,
}

#[derive(Debug, PartialEq)]
pub(crate) struct AccountView {
    pub id: String,
    pub label: String,
    pub avatar_revision: Option<String>,
    pub owner: bool,
    pub devices: Vec<DeviceView>,
    pub can_add_device: bool,
    pub can_revoke: bool,
}

#[derive(Debug, PartialEq)]
pub(crate) struct InvitationView {
    pub id: String,
    pub label: Option<String>,
    pub owner: bool,
    pub expires_in_ms: i64,
    pub can_revoke: bool,
}

/// What the Devices page shows for a host with accounts.
#[derive(Debug, PartialEq)]
pub(crate) struct AccessScreen {
    /// Whoever cannot manage access sees only their own account.
    pub manages: bool,
    pub protected: bool,
    pub relay_requires_auth: bool,
    pub yours: Option<AccountView>,
    pub shared: Vec<AccountView>,
    pub invitations: Vec<InvitationView>,
    /// The sessions no account card stands for, once a card lists a device.
    pub others: Option<Vec<DaemonSessionSummary>>,
}

fn grants_access(permissions: Option<&[DaemonPermission]>) -> bool {
    permissions.is_some_and(|own| own.contains(&DaemonPermission::AccessManage))
}

struct Context<'a> {
    access: &'a AccessSnapshot,
    clients: Option<&'a [DaemonSessionSummary]>,
}

impl Context<'_> {
    fn is_current(&self, account: &str) -> bool {
        self.access.current_account.id == account
    }

    fn may_change(&self, account: &str) -> bool {
        account != BUILT_IN_OWNER || self.is_current(BUILT_IN_OWNER)
    }

    fn device(&self, account: &str, own: &paseo_protocol::AccessCredentialSummary) -> DeviceView {
        let session = self.clients.and_then(|sessions| {
            sessions
                .iter()
                .find(|session| session.credential_id.as_value() == Some(&own.id))
        });
        let this_device = self.access.device_key.as_ref() == Some(&own.public_key_b64)
            || session.is_some_and(|session| session.is_current_session);
        // A session without sockets is a device that dropped and has not come back yet.
        let connected = this_device || session.is_some_and(|session| session.socket_count > 0);
        DeviceView {
            id: own.id.clone(),
            label: own.label.clone(),
            last_used_at: own.last_used_at.clone(),
            this_device,
            online: (connected || self.clients.is_some()).then_some(connected),
            // Revoking the device in use locks the user out.
            can_revoke: !this_device && self.may_change(account),
        }
    }

    fn account(&self, entry: &AccessAccountEntry) -> AccountView {
        let current = self.is_current(&entry.id);
        let permissions = entry.permissions.as_deref();
        let mut devices: Vec<_> = entry
            .credentials
            .iter()
            .flatten()
            .filter(|own| own.revoked_at.0.is_none())
            .map(|own| self.device(&entry.id, own))
            .collect();
        devices.sort_by(|a, b| {
            let order = |own: &DeviceView| (!own.this_device, own.online != Some(true));
            order(a)
                .cmp(&order(b))
                .then_with(|| b.last_used_at.cmp(&a.last_used_at))
        });
        // The host refuses an invitation that grants more than the inviting session holds.
        let holds_all = permissions
            .unwrap_or_default()
            .iter()
            .all(|permission| self.access.may(*permission));
        let may_change = !current && self.may_change(&entry.id);
        AccountView {
            id: entry.id.clone(),
            label: entry.label.clone(),
            avatar_revision: entry.avatar_revision.0.clone(),
            owner: entry.id == BUILT_IN_OWNER || grants_access(permissions),
            devices,
            can_add_device: may_change && holds_all,
            can_revoke: may_change && entry.id != BUILT_IN_OWNER,
        }
    }

    fn yours(&self) -> AccountView {
        let current = &self.access.current_account;
        let listed = self.access.accounts.iter().find(|own| own.id == current.id);
        self.account(&AccessAccountEntry {
            id: current.id.clone(),
            service: current.service,
            label: listed.map_or(&current.label, |own| &own.label).clone(),
            avatar_revision: current.avatar_revision.clone(),
            permissions: Some(current.permissions.clone()),
            metadata: None,
            created_at: None,
            credentials: listed.and_then(|own| own.credentials.clone()),
        })
    }

    fn invitation(
        &self,
        invitation: &AccessInvitationSummary,
        cards: &[&AccountView],
        now_ms: i64,
    ) -> Option<InvitationView> {
        let expires_at = crate::sidebar_model::iso_millis(&invitation.expires_at)?;
        let expires_in_ms = expires_at - now_ms;
        let account = invitation.target_account_id.0.as_deref();
        let target = cards.iter().find(|card| Some(card.id.as_str()) == account);
        (expires_in_ms > 0).then(|| InvitationView {
            id: invitation.id.clone(),
            label: invitation
                .target_label
                .0
                .clone()
                .or_else(|| target.map(|card| card.label.clone())),
            owner: match &invitation.target_permissions.0 {
                Some(permissions) => grants_access(Some(permissions)),
                None => target.is_some_and(|card| card.owner),
            },
            expires_in_ms,
            can_revoke: account.is_none_or(|account| self.may_change(account)),
        })
    }
}

/// Upstream `buildDevicesScreenModel`. `clients` is `None` until the live sessions are known.
pub(crate) fn access_screen(
    access: &AccessSnapshot,
    clients: Option<&[DaemonSessionSummary]>,
    now_ms: i64,
) -> AccessScreen {
    let context = Context { access, clients };
    let yours = context.yours();
    let manages = access.may(DaemonPermission::AccessManage);
    let protected = access.policy.mode == AccessMode::Protected;
    let relay_requires_auth = access.policy.relay_requires_auth;
    if !manages {
        return AccessScreen {
            manages,
            protected,
            relay_requires_auth,
            yours: Some(yours),
            shared: Vec::new(),
            invitations: Vec::new(),
            others: None,
        };
    }
    let shared: Vec<_> = access
        .accounts
        .iter()
        .filter(|entry| !context.is_current(&entry.id) && !entry.service)
        .map(|entry| context.account(entry))
        .collect();
    let cards: Vec<_> = std::iter::once(&yours).chain(&shared).collect();
    let mut invitations: Vec<_> = access
        .invitations
        .iter()
        .filter_map(|invitation| context.invitation(invitation, &cards, now_ms))
        .collect();
    invitations.sort_by_key(|invitation| invitation.expires_in_ms);
    let listed: HashSet<_> = cards
        .iter()
        .flat_map(|card| card.devices.iter().map(|device| device.id.as_str()))
        .collect();
    let others = (protected || !listed.is_empty()).then(|| {
        clients
            .unwrap_or_default()
            .iter()
            .filter(|session| {
                session.serves_host_link != Some(true)
                    && session
                        .credential_id
                        .as_value()
                        .is_none_or(|id| !listed.contains(id.as_str()))
            })
            .cloned()
            .collect()
    });
    let show_yours = protected || relay_requires_auth || !yours.devices.is_empty();
    AccessScreen {
        manages,
        protected,
        relay_requires_auth,
        others,
        yours: show_yours.then_some(yours),
        shared,
        invitations,
    }
}

/// Who stays connected and who does not once the host asks for an invitation. It ends every
/// session that signed in with nothing, except the one that asked.
pub(crate) fn access_impact(
    clients: &[DaemonSessionSummary],
    relay_only: bool,
) -> [Vec<&DaemonSessionSummary>; 2] {
    let (ends, stays) = clients
        .iter()
        .filter(|session| !relay_only || session.transport == DaemonSessionTransport::Relay)
        .partition(|session| {
            !session.is_current_session
                && session
                    .auth_method
                    .as_value()
                    .is_some_and(|method| method == "unprotected")
        });
    [stays, ends]
}

/// Upstream `describeInviteExpiry`: `templates` are for minutes, hours and days.
pub(crate) fn expiry_text(remaining_ms: i64, templates: [&'static str; 3], lang: Lang) -> String {
    const MINUTE: i64 = 60_000;
    const HOUR: i64 = 60 * MINUTE;
    const DAY: i64 = 24 * HOUR;
    let minutes = (remaining_ms.max(0) + MINUTE - 1).div_euclid(MINUTE).max(1);
    let (template, count) = match minutes {
        // 59m30s rounds up to 60 minutes, which reads better as 1 hour.
        ..60 => (templates[0], minutes),
        _ if remaining_ms < DAY => (templates[1], (remaining_ms / HOUR).max(1)),
        _ => (templates[2], remaining_ms / DAY),
    };
    trf(lang, template, &[&count.to_string()])
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InviteConnection {
    Relay,
    Direct,
    Tailscale,
}

/// The account a new device goes to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct InviteTarget {
    pub id: String,
    pub label: String,
    pub owner: bool,
}

pub(crate) struct InviteShare {
    pub link: String,
    /// Opens Paseo by itself, rather than being pasted into Add host.
    pub opens: bool,
    pub expires_at_ms: i64,
}

/// Upstream `invite-form-model`.
#[derive(Default)]
pub(crate) struct InviteForm {
    pub target: Option<InviteTarget>,
    pub for_other: bool,
    pub name: TextEdit,
    pub owner: bool,
    pub choice: Option<InviteConnection>,
    /// The way last shown as chosen, so that its disappearance is not silent.
    pub shown: Option<InviteConnection>,
    pub creating: Option<String>,
    pub name_error: Option<String>,
    pub error: Option<String>,
    pub share: Option<InviteShare>,
}

impl InviteForm {
    pub(crate) fn recipient(&self) -> Option<&str> {
        match &self.target {
            Some(target) => Some(&target.label),
            None => {
                let name = self.name.text.trim();
                (self.for_other && !name.is_empty()).then_some(name)
            }
        }
    }

    /// The way that was shown as chosen and is gone while others remain.
    pub(crate) fn lost(&self, ways: &[(InviteConnection, bool)]) -> Option<InviteConnection> {
        self.shown
            .filter(|shown| !ways.is_empty() && !ways.iter().any(|(way, _)| way == shown))
    }

    /// The chosen way in, else the first one that works. Nothing once the one shown is gone, so
    /// that no invitation goes out over a way the user did not pick.
    pub(crate) fn connection(&self, ways: &[(InviteConnection, bool)]) -> Option<InviteConnection> {
        let offered = |choice: &InviteConnection| ways.iter().any(|(way, _)| way == choice);
        if let Some(choice) = self.choice.filter(offered) {
            return Some(choice);
        }
        if self.lost(ways).is_some() {
            return None;
        }
        ways.iter()
            .find(|(_, ready)| *ready)
            .or(ways.first())
            .map(|(way, _)| *way)
    }
}

impl HostDevices {
    /// The host has said how it can be reached.
    pub(crate) fn invite_ready(&self) -> bool {
        self.access.snapshot.is_some()
            && (self.pairing.is_some() || self.unsupported || self.pairing_error.is_some())
    }

    /// Remembers which way in the invite form shows as chosen.
    pub(super) fn note_invite_way(&mut self) {
        if !self.invite_ready() {
            return;
        }
        let ways = self.invite_ways();
        if let Some(form) = &mut self.access.invite
            && let Some(way) = form.connection(&ways)
        {
            form.shown = Some(way);
        }
    }

    fn tailscale_address(&self) -> Option<&str> {
        self.tailscale
            .as_ref()
            .filter(|status| status.state == TailscaleState::On)
            .and_then(|status| status.address.as_option())
            .map(String::as_str)
    }

    fn invite_link(&self, way: InviteConnection, token: &str) -> Option<String> {
        let tailscale = self.tailscale_address();
        match way {
            InviteConnection::Relay => {
                let offer = self.pairing.as_ref().filter(|offer| offer.relay_enabled)?;
                paseo_client::relay_invite_link(&offer.url, token)
            }
            InviteConnection::Direct => self
                .listen
                .iter()
                .flat_map(|listen| listen.split(','))
                .chain(
                    self.extra_listeners
                        .iter()
                        .filter(|extra| extra.state == ExtraListenerState::Listening)
                        .map(|extra| extra.address.as_str()),
                )
                .map(str::trim)
                .filter(|address| Some(*address) != tailscale)
                .find_map(|address| paseo_client::direct_invite_link(address, token)),
            InviteConnection::Tailscale => paseo_client::direct_invite_link(tailscale?, token),
        }
    }

    /// The ways to reach the host, and whether each can hand out a link right now.
    pub(crate) fn invite_ways(&self) -> Vec<(InviteConnection, bool)> {
        // Which links exist does not depend on the token.
        let mut ways: Vec<_> = [
            InviteConnection::Relay,
            InviteConnection::Direct,
            InviteConnection::Tailscale,
        ]
        .into_iter()
        .filter_map(|way| self.invite_link(way, "probe").map(|_| (way, true)))
        .collect();
        let manages = self
            .access
            .snapshot
            .as_ref()
            .is_some_and(|access| access.may(DaemonPermission::DaemonManage));
        if manages
            && self
                .pairing
                .as_ref()
                .is_some_and(|offer| !offer.relay_enabled)
        {
            ways.insert(0, (InviteConnection::Relay, false));
        }
        ways
    }

    /// Whether the chosen way also lets a device without an invitation in as the owner, so that
    /// the role of the invitation limits nothing.
    pub(crate) fn invite_is_moot(&self, way: Option<InviteConnection>, password: bool) -> bool {
        let (Some(way), Some(form), Some(access)) =
            (way, &self.access.invite, &self.access.snapshot)
        else {
            return false;
        };
        let owner = match &form.target {
            Some(target) => target.owner,
            None => !form.for_other || form.owner,
        };
        !owner
            && !password
            && access.policy.mode == AccessMode::Open
            && !(way == InviteConnection::Relay && access.policy.relay_requires_auth)
    }
}

impl State {
    /// The clock of the page.
    pub(crate) fn access_now_ms(&self) -> i64 {
        if self.live_mode {
            crate::pull_request::now_millis()
        } else {
            self.sidebar_now_ms
        }
    }

    pub(crate) fn confirm_access(&mut self, confirm: AccessConfirm) {
        let access = &mut self.remote_settings.devices.access;
        if !access.saving {
            access.confirm = Some(confirm);
            access.current_password = TextEdit::default().secure();
            access.change_error = None;
        }
    }

    pub(crate) fn cancel_access(&mut self) {
        let access = &mut self.remote_settings.devices.access;
        if !access.saving {
            access.confirm = None;
            access.change_error = None;
        }
    }

    /// Runs the change the user confirmed. `needs_current` asks for the password first.
    pub(crate) fn change_access(&mut self, needs_current: bool) {
        let lang = self.settings.lang();
        let remove_password = self.remote_settings.password_configured == Some(true);
        let access = &mut self.remote_settings.devices.access;
        if access.saving {
            return;
        }
        let current = &access.current_password.text;
        let change = match &access.confirm {
            None => return,
            Some(AccessConfirm::Protect) => AccessChange::Protect,
            Some(AccessConfirm::RequireRelayInvites) => AccessChange::RequireRelayInvites,
            Some(AccessConfirm::Revoke { change, .. }) => change.clone(),
            Some(AccessConfirm::Open) if needs_current && current.is_empty() => {
                access.change_error =
                    Some(tr(lang, "現在のパスワードを入力してください。").to_owned());
                return;
            }
            Some(AccessConfirm::Open) => AccessChange::Open {
                remove_password,
                current_password: needs_current.then(|| current.clone()),
            },
        };
        let sent =
            self.send_access(|server_id| BridgeCommand::ChangeHostAccess { server_id, change });
        let access = &mut self.remote_settings.devices.access;
        access.saving = sent;
        access.change_error = (!sent).then(|| tr(lang, "ホストが利用できません").to_owned());
    }

    pub(super) fn send_access(&mut self, command: impl FnOnce(String) -> BridgeCommand) -> bool {
        let target = self.settings_target_server_id().map(str::to_owned);
        self.settings_online() && target.is_some_and(|id| send_host_command(self, command(id)))
    }

    pub(crate) fn open_invite(&mut self, target: Option<InviteTarget>) {
        // The ways in may have changed since the page was opened.
        self.fetch_host_devices();
        self.remote_settings.devices.access.invite = Some(InviteForm {
            target,
            ..InviteForm::default()
        });
    }

    pub(crate) fn submit_invite(&mut self) {
        let lang = self.settings.lang();
        let devices = &mut self.remote_settings.devices;
        let ready = devices.invite_ready();
        let ways = devices.invite_ways();
        let Some(access) = &devices.access.snapshot else {
            return;
        };
        let account = access.current_account.id.clone();
        let Some(form) = devices.access.invite.as_mut() else {
            return;
        };
        let way = form.connection(&ways);
        if !ready
            || form.creating.is_some()
            || form.share.is_some()
            || !way.is_some_and(|way| ways.contains(&(way, true)))
        {
            return;
        }
        let new_account = form.target.is_none() && form.for_other;
        let name = form.name.text.trim().to_owned();
        form.name_error = if !new_account {
            None
        } else if name.is_empty() {
            Some(tr(lang, "名前を入力してください").to_owned())
        } else if name.encode_utf16().count() > MAX_ACCOUNT_LABEL {
            Some(trf(
                lang,
                "{0}文字以内で入力してください",
                &[&MAX_ACCOUNT_LABEL.to_string()],
            ))
        } else {
            None
        };
        if form.name_error.is_some() {
            return;
        }
        form.choice = way;
        form.shown = way;
        let request_id = paseo_client::new_request_id();
        let request = AccessInvitationCreateRequest {
            request_id: request_id.clone(),
            target_kind: if new_account {
                AccessInvitationTargetKind::NewAccount
            } else {
                AccessInvitationTargetKind::ExistingAccount
            },
            target_account_id: (!new_account).then(|| {
                form.target
                    .as_ref()
                    .map_or(account, |target| target.id.clone())
            }),
            target_label: new_account.then_some(name),
            target_permissions: new_account.then(|| role_permissions(form.owner)),
            expires_in_ms: Some(INVITE_EXPIRES_IN_MS),
        };
        let sent = self.send_access(|server_id| BridgeCommand::InviteToHost {
            server_id,
            request: Box::new(request),
        });
        if let Some(form) = &mut self.remote_settings.devices.access.invite {
            form.creating = sent.then_some(request_id);
            form.error = (!sent).then(|| tr(lang, "ホストが利用できません").to_owned());
        }
    }

    pub(super) fn apply_access_change(&mut self, result: Result<(), String>) {
        let access = &mut self.remote_settings.devices.access;
        access.saving = false;
        match result {
            Ok(()) => access.confirm = None,
            Err(error) => access.change_error = Some(error),
        }
        // A refused change can still have removed the password.
        self.fetch_host_devices();
    }

    pub(super) fn apply_invitation(
        &mut self,
        request_id: &str,
        result: Result<AccessInvitationCreateResponsePayload, String>,
    ) {
        let lang = self.settings.lang();
        let now = self.access_now_ms();
        let devices = &mut self.remote_settings.devices;
        let choice = match &devices.access.invite {
            Some(form) if form.creating.as_deref() == Some(request_id) => form.choice,
            _ => None,
        };
        let created = result.is_ok();
        let Some(way) = choice else {
            if created {
                self.fetch_host_devices();
            }
            return;
        };
        let shared = result.and_then(|answer| {
            let link = devices.invite_link(way, &answer.token).ok_or_else(|| {
                tr(
                    lang,
                    "招待の作成中にホストのアドレスが変わりました。もう一度お試しください。",
                )
                .to_owned()
            })?;
            // Both times come from the clock of the host, so their difference holds here too.
            let at = |iso: &str| crate::sidebar_model::iso_millis(iso);
            let lifetime = at(&answer.invitation.expires_at)
                .zip(at(&answer.invitation.created_at))
                .map_or(INVITE_EXPIRES_IN_MS as i64, |(end, start)| end - start);
            Ok(InviteShare {
                link,
                opens: way == InviteConnection::Relay,
                expires_at_ms: now + lifetime,
            })
        });
        if let Some(form) = &mut devices.access.invite {
            form.creating = None;
            match shared {
                Ok(share) => form.share = Some(share),
                Err(error) => form.error = Some(error),
            }
        }
        if created {
            self.fetch_host_devices();
        }
    }

    /// Watches the host while the page is shown.
    fn watch_devices(&mut self, shown: bool) {
        let watching = self.remote_settings.devices.watching;
        if shown && !watching && self.bridge_commands.is_some() && self.settings_online() {
            self.fetch_host_devices();
        } else if !shown && watching {
            self.remote_settings.devices.watching = false;
            send_host_command(self, BridgeCommand::LeaveHostDevices);
        }
    }

    /// Keeps the page current: what the host reports, and the remaining times of the invitations.
    pub(crate) fn tick_access(&mut self, tx: &mut rune::Tx) -> bool {
        let shown =
            self.page == Page::Settings && self.settings_section == SettingsSection::Devices;
        self.watch_devices(shown);
        let changed = self.avatars.get_mut().poll() | self.tick_profile(tx);
        changed | self.tick_invitations(shown, tx)
    }

    fn tick_invitations(&mut self, shown: bool, tx: &mut rune::Tx) -> bool {
        let now = self.access_now_ms();
        let access = &mut self.remote_settings.devices.access;
        let pending = access
            .snapshot
            .as_ref()
            .is_some_and(|snapshot| !snapshot.invitations.is_empty());
        let sharing = access
            .invite
            .as_ref()
            .is_some_and(|form| form.share.is_some());
        if !shown || !(pending || sharing) {
            return false;
        }
        // An invitation runs out at any second of the minute.
        tx.wake_after(Duration::from_secs(5));
        std::mem::replace(&mut access.drawn_at, now / 5_000) != now / 5_000
    }
}

#[cfg(test)]
#[path = "host_access_tests.rs"]
mod tests;
