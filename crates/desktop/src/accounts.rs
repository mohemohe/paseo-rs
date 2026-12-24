//! The accounts of a host as everyone on it sees them: their images, and who wrote a prompt.

use std::collections::{HashMap, HashSet};

use base64::prelude::*;
use paseo_protocol::{AccessAccountEntry, OptionalNullable, UserMessageAuthor};
use rune::{Image, ImageCache};

use crate::bridge::BridgeCommand;
use crate::state::State;
use crate::timeline::{Slot, TimelineEntry, TimelineKind};

/// The side of the largest mark drawn for an account.
pub(crate) const AVATAR_POINTS: f32 = 40.;

enum Avatar {
    Fetching,
    Decoding(Image),
    Ready(Image),
    Missing,
}

/// The images of accounts, by host, account and revision: a revision names one image for good.
#[derive(Default)]
pub(crate) struct Avatars(HashMap<(String, String, String), Avatar>);

impl Avatars {
    pub(crate) fn received(
        &mut self,
        key: (String, String, String),
        data: Option<String>,
        images: &ImageCache,
    ) {
        let avatar = match data.and_then(|data| BASE64_STANDARD.decode(data).ok()) {
            Some(bytes) => Avatar::Decoding(images.load_scaled(bytes, AVATAR_POINTS, 2.)),
            None => Avatar::Missing,
        };
        self.0.insert(key, avatar);
    }

    /// Shows the images that finished decoding.
    pub(crate) fn poll(&mut self) -> bool {
        let mut changed = false;
        for avatar in self.0.values_mut() {
            if let Avatar::Decoding(image) = avatar
                && image.is_ready()
            {
                *avatar = if image.error().is_none() {
                    Avatar::Ready(image.clone())
                } else {
                    Avatar::Missing
                };
                changed = true;
            }
        }
        changed
    }

    /// Answers of the previous connection never arrive, and what failed there may work now.
    pub(crate) fn reconnected(&mut self) {
        self.0
            .retain(|_, avatar| matches!(avatar, Avatar::Decoding(_) | Avatar::Ready(_)));
    }
}

/// The image behind an account's mark, asked for when it is first drawn.
pub(crate) fn avatar(
    state: &State,
    server_id: &str,
    account_id: &str,
    revision: Option<&str>,
) -> Option<Image> {
    let revision = revision?;
    let mut avatars = state.avatars.borrow_mut();
    let key = (
        server_id.to_owned(),
        account_id.to_owned(),
        revision.to_owned(),
    );
    match avatars.0.get(&key) {
        Some(Avatar::Ready(image)) => return Some(image.clone()),
        Some(_) => return None,
        None => {}
    }
    if state.is_connected()
        && let Some(commands) = &state.bridge_commands
        && commands
            .send(BridgeCommand::FetchAccountAvatar {
                server_id: key.0.clone(),
                account_id: key.1.clone(),
                revision: key.2.clone(),
            })
            .is_ok()
    {
        avatars.0.insert(key, Avatar::Fetching);
    }
    None
}

/// The one uppercase character that stands for an account without an image.
pub(crate) fn initial(label: &str) -> String {
    label
        .trim()
        .chars()
        .next()
        .and_then(|first| first.to_uppercase().next())
        .unwrap_or('?')
        .to_string()
}

/// The accounts the host with this id lists, while they are known.
pub(crate) fn listed<'a>(state: &'a State, server_id: &str) -> Option<&'a [AccessAccountEntry]> {
    state.accounts.get(server_id).map(Vec::as_slice)
}

/// The author to draw above each prompt, by the prompt's id (upstream `user-attribution`). The
/// thread of one person, on a host with one person's account, draws none. Otherwise the first
/// prompt of each run names its author: as the host lists the account now, or as the prompt
/// recorded it once the account is gone.
pub(crate) fn authors(
    rows: &[TimelineEntry],
    slots: &[Slot],
    accounts: Option<&[AccessAccountEntry]>,
) -> HashMap<String, UserMessageAuthor> {
    fn stamped(row: &TimelineEntry) -> Option<&UserMessageAuthor> {
        row.author.as_ref().filter(|_| row.sender.is_none())
    }
    // Prompts from one author, or from one agent, read as one run.
    fn run(row: &TimelineEntry) -> (bool, &str) {
        match &row.sender {
            Some(sender) => (true, sender.id.as_str()),
            None => (false, stamped(row).map_or("", |own| &own.account_id)),
        }
    }
    let wrote: HashSet<&str> = rows
        .iter()
        .filter_map(stamped)
        .map(|own| own.account_id.as_str())
        .collect();
    if wrote.is_empty() {
        return HashMap::new();
    }
    let live = |id: &str| accounts?.iter().find(|own| own.id == id);
    // Service accounts do not make a host shared, but one that writes in a thread is an author.
    let shared = wrote.len() > 1
        || accounts.is_some_and(|all| {
            all.iter().filter(|own| !own.service).count() > 1
                || wrote.iter().any(|id| live(id).is_none())
        });
    if !shared {
        return HashMap::new();
    }
    let mut above: Option<&TimelineEntry> = None;
    let mut named = HashMap::new();
    for slot in slots {
        let prompt = slot
            .first_row()
            .and_then(|index| rows.get(index))
            .filter(|row| row.kind == TimelineKind::User);
        if let Some(row) = prompt
            && above.is_none_or(|above| run(above) != run(row))
            && let Some(own) = stamped(row)
        {
            let author = live(&own.account_id).map_or_else(
                || own.clone(),
                |account| UserMessageAuthor {
                    account_id: account.id.clone(),
                    label: account.label.clone(),
                    avatar_revision: match &account.avatar_revision.0 {
                        Some(revision) => OptionalNullable::Value(revision.clone()),
                        None => OptionalNullable::Null,
                    },
                },
            );
            named.insert(row.id.clone(), author);
        }
        above = prompt;
    }
    named
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn account(id: &str, service: bool) -> AccessAccountEntry {
        serde_json::from_value(json!({
            "id":id,"service":service,"label":format!("{id} now"),"avatarRevision":"custom:2"
        }))
        .unwrap()
    }

    fn row(id: &str, author: Option<&str>) -> TimelineEntry {
        TimelineEntry {
            id: id.into(),
            kind: TimelineKind::User,
            author: author.map(|author| UserMessageAuthor {
                account_id: author.into(),
                label: format!("{author} then"),
                avatar_revision: Default::default(),
            }),
            ..Default::default()
        }
    }

    fn named(rows: &[TimelineEntry], accounts: Option<&[AccessAccountEntry]>) -> Vec<String> {
        let slots: Vec<_> = (0..rows.len())
            .map(|index| Slot::Row {
                index,
                streaming: false,
                footer_below: false,
            })
            .collect();
        let authors = authors(rows, &slots, accounts);
        rows.iter()
            .map(|row| {
                authors
                    .get(&row.id)
                    .map_or(String::new(), |own| own.label.clone())
            })
            .collect()
    }

    #[test]
    fn a_thread_of_one_person_names_nobody() {
        let rows = [row("1", Some("me")), row("2", Some("me"))];
        assert_eq!(named(&rows, None), ["", ""]);
        let solo = [account("me", false), account("bot", true)];
        assert_eq!(named(&rows, Some(&solo)), ["", ""]);
    }

    #[test]
    fn a_shared_thread_names_the_author_of_each_run() {
        let reply = TimelineEntry {
            id: "reply".into(),
            kind: TimelineKind::Assistant,
            ..Default::default()
        };
        let rows = [
            row("1", Some("me")),
            row("2", Some("me")),
            row("3", Some("gone")),
            reply,
            row("4", Some("gone")),
            row("5", None),
        ];
        let accounts = [account("me", false), account("you", false)];
        assert_eq!(
            named(&rows, Some(&accounts)),
            ["me now", "", "gone then", "", "gone then", ""]
        );
    }

    #[test]
    fn an_account_without_a_name_has_a_mark() {
        assert_eq!(initial("  élan"), "É");
        assert_eq!(initial(" "), "?");
    }
}
