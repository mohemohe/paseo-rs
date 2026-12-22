//! Where a plugin's author takes support (upstream `pluginFundingLinks` and `funding-brand.ts`).

use std::collections::BTreeSet;

use rune::Icon;
use url::Url;

use crate::state::PluginFundingLink;

pub(crate) struct Platform {
    /// How listings spell the platform, without punctuation.
    aliases: &'static [&'static str],
    pub(crate) label: &'static str,
    pub(crate) mark: Icon,
    pub(crate) light: Palette,
    pub(crate) dark: Palette,
}

/// The button's colors, the surfaces with their opacity.
pub(crate) struct Palette {
    pub(crate) icon: &'static str,
    pub(crate) fill: (&'static str, f32),
    pub(crate) border: (&'static str, f32),
}

static PLATFORMS: [Platform; 8] = [
    Platform {
        aliases: &["github", "githubsponsors", "gh", "ghsponsors"],
        label: "GitHub でスポンサー",
        mark: Icon {
            name: "funding-github",
            view: 16.0,
            body: r#"<path fill="currentColor" d="M4.25 2.5c-1.336 0-2.75 1.164-2.75 3 0 2.15 1.58 4.144 3.365 5.682A20.565 20.565 0 0 0 8 13.393a20.561 20.561 0 0 0 3.135-2.211C12.92 9.644 14.5 7.65 14.5 5.5c0-1.836-1.414-3-2.75-3-1.373 0-2.609.986-3.029 2.456a.749.749 0 0 1-1.442 0C6.859 3.486 5.623 2.5 4.25 2.5ZM8 14.25l-.345.666-.002-.001-.006-.003-.018-.01a7.643 7.643 0 0 1-.31-.17 22.075 22.075 0 0 1-3.434-2.414C2.045 10.731 0 8.35 0 5.5 0 2.836 2.086 1 4.25 1 5.797 1 7.153 1.802 8 3.02 8.847 1.802 10.203 1 11.75 1 13.914 1 16 2.836 16 5.5c0 2.85-2.045 5.231-3.885 6.818a22.08 22.08 0 0 1-3.744 2.584l-.018.01-.006.003h-.002L8 14.25Z"/>"#,
        },
        light: Palette {
            icon: "#bf3989",
            fill: ("#bf3989", 0.08),
            border: ("#bf3989", 0.30),
        },
        dark: Palette {
            icon: "#ea7bb3",
            fill: ("#db61a2", 0.10),
            border: ("#db61a2", 0.32),
        },
    },
    Platform {
        aliases: &["kofi"],
        label: "Ko-fi で支援",
        mark: Icon {
            name: "funding-kofi",
            view: 24.0,
            body: r#"<path fill="currentColor" d="M23.881 8.948c-.773-4.085-4.859-4.593-4.859-4.593H.723c-.604 0-.679.798-.679.798s-.082 7.324-.022 11.822c.164 2.424 2.586 2.672 2.586 2.672s8.267-.023 11.966-.049c2.438-.426 2.683-2.566 2.658-3.734 4.352.24 7.422-2.831 6.649-6.916zm-11.062 3.511c-1.246 1.453-4.011 3.976-4.011 3.976s-.121.119-.31.023c-.076-.057-.108-.09-.108-.09-.443-.441-3.368-3.049-4.034-3.954-.709-.965-1.041-2.7-.091-3.71.951-1.01 3.005-1.086 4.363.407 0 0 1.565-1.782 3.468-.963 1.904.82 1.832 3.011.723 4.311zm6.173.478c-.928.116-1.682.028-1.682.028V7.284h1.77s1.971.551 1.971 2.638c0 1.913-.985 2.667-2.059 3.015z"/>"#,
        },
        light: Palette {
            icon: "#d94340",
            fill: ("#d94340", 0.08),
            border: ("#d94340", 0.30),
        },
        dark: Palette {
            icon: "#ff7a78",
            fill: ("#ff5e5b", 0.10),
            border: ("#ff5e5b", 0.32),
        },
    },
    Platform {
        aliases: &["buymeacoffee", "bmc"],
        label: "Buy Me a Coffee",
        mark: Icon {
            name: "funding-buymeacoffee",
            view: 24.0,
            body: r#"<path fill="currentColor" d="M20.216 6.415l-.132-.666c-.119-.598-.388-1.163-1.001-1.379-.197-.069-.42-.098-.57-.241-.152-.143-.196-.366-.231-.572-.065-.378-.125-.756-.192-1.133-.057-.325-.102-.69-.25-.987-.195-.4-.597-.634-.996-.788a5.723 5.723 0 00-.626-.194c-1-.263-2.05-.36-3.077-.416a25.834 25.834 0 00-3.7.062c-.915.083-1.88.184-2.75.5-.318.116-.646.256-.888.501-.297.302-.393.77-.177 1.146.154.267.415.456.692.58.36.162.737.284 1.123.366 1.075.238 2.189.331 3.287.37 1.218.05 2.437.01 3.65-.118.299-.033.598-.073.896-.119.354-.054.577.313.438.589-.067.133-.198.248-.342.29-.441.129-.9.205-1.356.262-1.216.152-2.444.19-3.666.153-1.26-.04-2.517-.156-3.75-.433-.504-.113-.997-.273-1.452-.517a2.927 2.927 0 01-.312-.19c-.185-.13-.441-.015-.456.21l-.002.026c-.043.652.008 1.326.155 1.96.133.572.37 1.125.714 1.602.185.257.414.487.68.654.252.16.544.249.84.287.179.023.359.035.539.043l.716 6.279c.074.647.149 1.294.222 1.94.086.75.172 1.5.258 2.25.048.414.122.847.344 1.208.288.468.78.742 1.297.878.938.247 1.947.274 2.912.238.94-.035 1.915-.126 2.81-.425.432-.144.847-.39 1.104-.778.18-.271.263-.594.303-.914.095-.76.178-1.522.266-2.283.144-1.257.287-2.514.432-3.77l.378-3.307c.19-.015.38-.035.568-.065.573-.09 1.117-.368 1.464-.844.369-.506.484-1.158.404-1.77-.026-.2-.062-.398-.1-.596zm-3.82 10.675c-.06.516-.122 1.031-.182 1.547-.026.224-.051.45-.124.664-.114.337-.374.544-.707.649-.726.229-1.533.275-2.291.281-.768.006-1.573-.043-2.307-.277-.29-.093-.567-.246-.733-.508-.135-.214-.175-.468-.204-.716l-.395-3.443-.363-3.173c1.019.069 2.043.095 3.065.08 1.023-.015 2.045-.071 3.06-.18l-.819 5.08z"/>"#,
        },
        light: Palette {
            icon: "#a67400",
            fill: ("#ffdd00", 0.16),
            border: ("#b58100", 0.34),
        },
        dark: Palette {
            icon: "#ffdd00",
            fill: ("#ffdd00", 0.09),
            border: ("#ffdd00", 0.30),
        },
    },
    Platform {
        aliases: &["opencollective", "oc"],
        label: "Open Collective でスポンサー",
        mark: Icon {
            name: "funding-opencollective",
            view: 24.0,
            body: r#"<path fill="currentColor" d="M12 0C5.373 0 0 5.373 0 12s5.373 12 12 12c2.54 0 4.894-.79 6.834-2.135l-3.107-3.109a7.715 7.715 0 1 1 0-13.512l3.107-3.109A11.943 11.943 0 0 0 12 0z"/><path fill="currentColor" opacity="0.55" d="M21.865 5.166l-3.109 3.107a7.7 7.7 0 0 1 0 7.454l3.109 3.107A11.948 11.948 0 0 0 24 12c0-2.54-.79-4.894-2.135-6.834z"/>"#,
        },
        light: Palette {
            icon: "#2b6cb0",
            fill: ("#2b6cb0", 0.08),
            border: ("#2b6cb0", 0.30),
        },
        dark: Palette {
            icon: "#7fb3f5",
            fill: ("#7fb3f5", 0.10),
            border: ("#7fb3f5", 0.30),
        },
    },
    Platform {
        aliases: &["patreon"],
        label: "Patreon で支援",
        mark: Icon {
            name: "funding-patreon",
            view: 24.0,
            body: r#"<path fill="currentColor" d="M22.957 7.21c-.004-3.064-2.391-5.576-5.191-6.482-3.478-1.125-8.064-.962-11.384.604C2.357 3.231 1.093 7.391 1.046 11.54c-.039 3.411.302 12.396 5.369 12.46 3.765.047 4.326-4.804 6.068-7.141 1.24-1.662 2.836-2.132 4.801-2.618 3.376-.836 5.678-3.501 5.673-7.031Z"/>"#,
        },
        light: Palette {
            icon: "#c93b27",
            fill: ("#c93b27", 0.08),
            border: ("#c93b27", 0.30),
        },
        dark: Palette {
            icon: "#ff6b57",
            fill: ("#ff6b57", 0.10),
            border: ("#ff6b57", 0.30),
        },
    },
    Platform {
        aliases: &["polar", "polarsh"],
        label: "Polar でスポンサー",
        mark: Icon {
            name: "funding-polar",
            view: 24.0,
            body: r#"<path fill="currentColor" d="M12 1C5.925 1 1 5.925 1 12s4.925 11 11 11 11-4.925 11-11S18.075 1 12 1zm0 2.2c4.86 0 8.8 3.94 8.8 8.8 0 4.86-3.94 8.8-8.8 8.8-1.76 0-3.4-.52-4.78-1.41 3.78-.7 6.66-4.01 6.66-7.99 0-3.38-2.06-6.28-5-7.52A8.74 8.74 0 0 1 12 3.2zm-1.15 2.4c2.99.55 5.25 3.17 5.25 6.32 0 3.55-2.88 6.43-6.43 6.43-.88 0-1.72-.18-2.49-.5 2.26-1.08 3.82-3.39 3.82-6.06 0-2.55-1.42-4.77-3.51-5.91a6.4 6.4 0 0 1 3.36-.28z"/>"#,
        },
        light: Palette {
            icon: "#0052cc",
            fill: ("#0062ff", 0.07),
            border: ("#0052cc", 0.28),
        },
        dark: Palette {
            icon: "#6ea8ff",
            fill: ("#5c9cff", 0.10),
            border: ("#5c9cff", 0.30),
        },
    },
    Platform {
        aliases: &["liberapay"],
        label: "Liberapay で寄付",
        mark: Icon {
            name: "funding-liberapay",
            view: 24.0,
            body: r#"<path fill="currentColor" d="M12 0C5.373 0 0 5.373 0 12s5.373 12 12 12 12-5.373 12-12S18.627 0 12 0zm-1.158 5.23h3.07l-1.925 9.094c-.114.534-.134.938-.06 1.213.073.274.267.448.58.523.314.074.742.063 1.285-.034l-.435 2.238c-.974.212-1.894.253-2.761.124-.868-.13-1.484-.472-1.85-1.028-.366-.555-.465-1.32-.298-2.295L10.842 5.23z"/>"#,
        },
        light: Palette {
            icon: "#9c7600",
            fill: ("#f6c915", 0.15),
            border: ("#9c7600", 0.32),
        },
        dark: Palette {
            icon: "#f6c915",
            fill: ("#f6c915", 0.09),
            border: ("#f6c915", 0.30),
        },
    },
    Platform {
        aliases: &["paypal", "paypalme"],
        label: "PayPal で寄付",
        mark: Icon {
            name: "funding-paypal",
            view: 24.0,
            body: r#"<path fill="currentColor" d="M7.076 21.337H2.47a.641.641 0 0 1-.633-.74L4.944.901C5.026.382 5.474 0 5.998 0h7.46c2.57 0 4.578.543 5.69 1.81 1.01 1.15 1.304 2.42 1.012 4.287-.023.143-.047.288-.077.437-.983 5.05-4.349 6.797-8.647 6.797h-2.19c-.524 0-.968.382-1.05.9l-1.12 7.106zm14.146-14.42a3.35 3.35 0 0 0-.607-.541c-.013.076-.026.175-.041.254-.93 4.778-4.005 7.201-9.138 7.201h-2.19a.563.563 0 0 0-.556.479l-1.187 7.527h-.506l-.24 1.516a.56.56 0 0 0 .554.647h3.882c.46 0 .85-.334.922-.788.06-.26.76-4.852.816-5.09a.932.932 0 0 1 .923-.788h.58c3.76 0 6.705-1.528 7.565-5.946.36-1.847.174-3.388-.777-4.471z"/>"#,
        },
        light: Palette {
            icon: "#005ea6",
            fill: ("#0070ba", 0.07),
            border: ("#005ea6", 0.28),
        },
        dark: Palette {
            icon: "#5eadff",
            fill: ("#4da3ff", 0.10),
            border: ("#4da3ff", 0.30),
        },
    },
];

/// The platform a listing names, else the one its address belongs to.
pub(crate) fn platform(link: &PluginFundingLink) -> Option<&'static Platform> {
    let named = |name: &str| {
        PLATFORMS
            .iter()
            .find(|platform| platform.aliases.contains(&name))
    };
    let declared: String = link
        .platform
        .iter()
        .flat_map(|name| name.chars())
        .map(|c| c.to_ascii_lowercase())
        .filter(char::is_ascii_alphanumeric)
        .collect();
    named(&declared).or_else(|| {
        let url = Url::parse(&link.url).ok()?;
        let path = url.path().to_lowercase();
        let mut segments = path.split('/').filter(|segment| !segment.is_empty());
        named(match host(&url) {
            "github.com" if segments.next() == Some("sponsors") && segments.next().is_some() => {
                "github"
            }
            "ko-fi.com" => "kofi",
            "buymeacoffee.com" | "buymeacoff.ee" => "buymeacoffee",
            "opencollective.com" => "opencollective",
            "patreon.com" => "patreon",
            "polar.sh" => "polar",
            "liberapay.com" => "liberapay",
            "paypal.me" => "paypal",
            "paypal.com"
                if ["/paypalme/", "/donate", "/cgi-bin/webscr"]
                    .iter()
                    .any(|prefix| path.starts_with(prefix)) =>
            {
                "paypal"
            }
            _ => return None,
        })
    })
}

/// The links in their order, without those that lead to an address already listed.
pub(crate) fn distinct(mut links: Vec<PluginFundingLink>) -> Vec<PluginFundingLink> {
    let mut seen = BTreeSet::new();
    links.retain(|link| {
        let Ok(url) = Url::parse(&link.url) else {
            return false;
        };
        let path = url.path().trim_end_matches('/');
        let path = if CASELESS_HOSTS.contains(&host(&url)) {
            path.to_lowercase()
        } else {
            path.to_owned()
        };
        let rest = (
            url.query().map(str::to_owned),
            url.fragment().map(str::to_owned),
        );
        seen.insert((host(&url).to_owned(), url.port(), path, rest))
    });
    links
}

/// Hosts whose paths ignore case.
const CASELESS_HOSTS: [&str; 10] = [
    "github.com",
    "ko-fi.com",
    "buymeacoffee.com",
    "buymeacoff.ee",
    "opencollective.com",
    "patreon.com",
    "polar.sh",
    "liberapay.com",
    "paypal.me",
    "paypal.com",
];

fn host(url: &Url) -> &str {
    let host = url.host_str().unwrap_or_default();
    host.strip_prefix("www.").unwrap_or(host)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn platforms_come_from_the_listing_or_the_address() {
        let label = |platform: Option<&str>, url: &str| {
            super::platform(&PluginFundingLink {
                url: url.into(),
                platform: platform.map(str::to_owned),
                label: None,
            })
            .map(|platform| platform.label)
        };
        for (name, url, wanted) in [
            (Some("Ko-Fi"), "https://example.com", Some("Ko-fi で支援")),
            (
                None,
                "https://github.com/sponsors/acme",
                Some("GitHub でスポンサー"),
            ),
            (None, "https://github.com/acme", None),
            (
                Some("custom"),
                "https://www.paypal.com/donate?id=1",
                Some("PayPal で寄付"),
            ),
            (None, "https://paypal.com/about", None),
            (None, "https://acme.dev/tip", None),
        ] {
            assert_eq!(label(name, url), wanted, "{url}");
        }
    }

    #[test]
    fn links_to_the_same_address_appear_once() {
        let links = [
            "https://github.com/sponsors/acme",
            "https://www.github.com/Sponsors/acme/",
            "https://paypal.com/donate?id=Ab",
            "https://paypal.com/donate?id=aB",
            "https://acme.dev/Tip",
            "https://acme.dev/tip",
        ];
        let links = links.map(|url| PluginFundingLink {
            url: url.into(),
            ..Default::default()
        });
        let kept: Vec<_> = distinct(links.to_vec())
            .into_iter()
            .map(|l| l.url)
            .collect();
        assert_eq!(kept.len(), 5);
        assert!(!kept.contains(&links[1].url));
    }
}
