//! The name and image of the signed-in account (upstream `edit-profile-form`).
use super::host_access::MAX_ACCOUNT_LABEL;
use super::*;
use base64::prelude::*;
use paseo_protocol::AccessAvatarSource;
use rune::Image;
use std::time::Duration;

/// The host refuses a larger file.
const MAX_AVATAR_BYTES: usize = 512 * 1024;

#[derive(Default)]
enum AvatarChoice {
    #[default]
    Unchanged,
    Initials,
    Upload {
        data: String,
        preview: Image,
        drawn: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[doc(hidden)]
pub enum ProfileField {
    Name,
    Avatar,
}

/// What a save achieved. A name the host took stays saved when the image fails.
#[derive(Clone, Debug, PartialEq)]
#[doc(hidden)]
pub struct ProfileSaved {
    pub label: Option<String>,
    pub result: Result<(), (ProfileField, String)>,
}

#[derive(Default)]
pub(crate) struct ProfileForm {
    pub account_id: String,
    pub name: TextEdit,
    pub revision: Option<String>,
    pub saving: bool,
    pub error: Option<(ProfileField, String)>,
    saved_label: String,
    choice: AvatarChoice,
    picker: Option<crate::project_icons::ImagePicker>,
}

impl ProfileForm {
    /// The name to mark the account with while it is edited.
    pub(crate) fn label(&self) -> &str {
        match self.name.text.trim() {
            "" => &self.saved_label,
            name => name,
        }
    }

    pub(crate) fn has_image(&self) -> bool {
        match &self.choice {
            AvatarChoice::Unchanged => self.revision.is_some(),
            AvatarChoice::Initials => false,
            AvatarChoice::Upload { .. } => true,
        }
    }

    /// The image to draw instead of the saved one: `Some(None)` is the initial.
    pub(crate) fn preview(&self) -> Option<Option<&Image>> {
        match &self.choice {
            AvatarChoice::Unchanged => None,
            AvatarChoice::Initials => Some(None),
            AvatarChoice::Upload { preview, drawn, .. } => {
                Some((*drawn && preview.error().is_none()).then_some(preview))
            }
        }
    }

    pub(crate) fn picking(&self) -> bool {
        self.picker.is_some()
    }

    fn changes(&self) -> Option<(Option<String>, Option<AccessAvatarSource>)> {
        let name = self.name.text.trim();
        if name.is_empty() || name.encode_utf16().count() > MAX_ACCOUNT_LABEL {
            return None;
        }
        let label = (name != self.saved_label).then(|| name.to_owned());
        let avatar = match &self.choice {
            AvatarChoice::Unchanged => None,
            AvatarChoice::Initials => Some(AccessAvatarSource::Default),
            AvatarChoice::Upload { data, .. } => {
                Some(AccessAvatarSource::Upload { data: data.clone() })
            }
        };
        (label.is_some() || avatar.is_some()).then_some((label, avatar))
    }

    pub(crate) fn can_save(&self) -> bool {
        !self.saving && self.changes().is_some()
    }
}

impl State {
    fn profile(&mut self) -> Option<&mut ProfileForm> {
        self.remote_settings.devices.access.profile.as_mut()
    }

    pub(crate) fn edit_profile(&mut self) {
        let access = &mut self.remote_settings.devices.access;
        let Some(snapshot) = &access.snapshot else {
            return;
        };
        let account = &snapshot.current_account;
        access.profile = Some(ProfileForm {
            account_id: account.id.clone(),
            name: TextEdit::new(account.label.clone()),
            saved_label: account.label.clone(),
            revision: account.avatar_revision.0.clone(),
            ..ProfileForm::default()
        });
    }

    pub(crate) fn close_profile(&mut self) {
        if self.profile().is_some_and(|form| !form.saving) {
            self.remote_settings.devices.access.profile = None;
        }
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn pick_profile_image(&mut self) {
        let title = tr(self.settings.lang(), "画像を選択");
        if let Some(form) = self.profile()
            && !form.saving
            && form.picker.is_none()
        {
            form.picker = Some(crate::project_icons::pick_image(title));
        }
    }

    pub(crate) fn use_profile_initials(&mut self) {
        if let Some(form) = self.profile()
            && !form.saving
        {
            // An account without an image is on its initial already.
            form.choice = match form.revision {
                Some(_) => AvatarChoice::Initials,
                None => AvatarChoice::Unchanged,
            };
            form.error = None;
        }
    }

    pub(crate) fn take_profile_image(&mut self, bytes: Vec<u8>) {
        let too_large = tr(self.settings.lang(), "画像が大きすぎます");
        let images = self.compose.image_cache.clone();
        let Some(form) = self.profile() else {
            return;
        };
        if bytes.len() > MAX_AVATAR_BYTES {
            form.error = Some((ProfileField::Avatar, too_large.to_owned()));
            return;
        }
        form.error = None;
        form.choice = AvatarChoice::Upload {
            data: BASE64_STANDARD.encode(&bytes),
            preview: images.load_scaled(bytes, crate::accounts::AVATAR_POINTS, 2.),
            drawn: false,
        };
    }

    pub(crate) fn save_profile(&mut self) {
        let Some(changes) = self.profile().filter(|form| form.can_save()) else {
            return;
        };
        let (label, avatar) = changes.changes().unwrap_or_default();
        let sent = self.send_access(|server_id| BridgeCommand::SaveHostProfile {
            server_id,
            label,
            avatar,
        });
        let offline = tr(self.settings.lang(), "ホストが利用できません");
        if let Some(form) = self.profile() {
            form.saving = sent;
            form.error = (!sent).then(|| (ProfileField::Name, offline.to_owned()));
        }
    }

    pub(super) fn apply_profile(&mut self, saved: ProfileSaved) {
        let done = tr(self.settings.lang(), "プロフィールを更新しました");
        let Some(form) = self.profile() else {
            return;
        };
        form.saving = false;
        if let Some(label) = saved.label {
            form.saved_label = label;
        }
        match saved.result {
            Ok(()) => {
                self.remote_settings.devices.access.profile = None;
                crate::sidebar_archive::toast(self, done);
            }
            Err(error) => form.error = Some(error),
        }
    }

    /// Takes the file the user picked, and shows it once it is decoded.
    pub(super) fn tick_profile(&mut self, tx: &mut rune::Tx) -> bool {
        use std::sync::mpsc::TryRecvError;
        let Some(form) = self.profile() else {
            return false;
        };
        if let Some(picker) = &form.picker {
            match picker.try_recv() {
                Err(TryRecvError::Empty) => tx.wake_after(Duration::from_millis(100)),
                picked => {
                    form.picker = None;
                    match picked {
                        Ok(Ok(Some(bytes))) => self.take_profile_image(bytes),
                        Ok(Err(error)) => form.error = Some((ProfileField::Avatar, error)),
                        _ => {}
                    }
                    return true;
                }
            }
        }
        if let AvatarChoice::Upload { preview, drawn, .. } = &mut form.choice
            && !*drawn
            && preview.is_ready()
        {
            *drawn = true;
            return true;
        }
        false
    }
}
