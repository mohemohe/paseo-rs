//! The mark of a host account (upstream `AccountAvatar`).
use rune::{Color, El, Image, TextStyle, el, text};

use super::sidebar::identity_color;
use crate::accounts::{self, initial};
use crate::state::State;

/// A circle with the account's image, or its initial. The colour comes from the id, so that
/// renaming an account never recolours it.
pub(super) fn mark(account_id: &str, label: &str, image: Option<&Image>, size: f32) -> El {
    let circle = el().size(size, size).radius(size / 2.);
    match image {
        Some(image) => circle.pixels(image.pixels()),
        None => circle.fill(identity_color(account_id)).center().child(
            text(initial(label))
                .font(TextStyle::new((size * 0.55).round(), 500.).lh(size))
                .color(Color::WHITE),
        ),
    }
}

/// [`mark`] with the image the host has for the account.
pub(super) fn avatar(
    state: &State,
    server_id: &str,
    (account_id, label): (&str, &str),
    revision: Option<&str>,
    size: f32,
) -> El {
    let image = accounts::avatar(state, server_id, account_id, revision);
    mark(account_id, label, image.as_ref(), size)
}
