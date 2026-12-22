//! Installs the application icon for each desktop platform when launching the live UI.

#[cfg(any(target_os = "macos", test))]
use std::path::Path;

#[cfg(any(target_os = "macos", test))]
const MACOS_APP_ICON: &[u8] = include_bytes!("../assets/AppIcon.icns");

#[cfg(any(
    all(target_os = "windows", not(target_env = "msvc")),
    all(
        unix,
        not(target_os = "macos"),
        not(target_os = "ios"),
        not(target_os = "android")
    ),
    test
))]
const WINDOW_APP_ICON_PNG: &[u8] = include_bytes!("../assets/AppIcon.png");

#[cfg(test)]
const WINDOWS_APP_ICON_ICO: &[u8] = include_bytes!("../assets/AppIcon.ico");

#[cfg(all(target_os = "windows", target_env = "msvc"))]
const WINDOWS_ICON_RESOURCE_ID: u16 = 1;

#[cfg(any(target_os = "macos", test))]
fn has_bundle_icon(exe: &Path) -> bool {
    exe.parent()
        .and_then(Path::parent)
        .is_some_and(|contents| contents.join("Resources/AppIcon.icns").is_file())
}

pub(crate) fn install() {
    #[cfg(target_os = "macos")]
    {
        if std::env::current_exe()
            .ok()
            .is_some_and(|exe| has_bundle_icon(&exe))
        {
            return;
        }
        if let Err(error) = rune::set_app_icon(MACOS_APP_ICON) {
            eprintln!("paseo-desktop: warning: failed to set app icon: {error}");
        }
    }
    #[cfg(all(target_os = "windows", target_env = "msvc"))]
    {
        rune::set_app_icon_resource(WINDOWS_ICON_RESOURCE_ID);
    }
    #[cfg(all(target_os = "windows", not(target_env = "msvc")))]
    {
        if let Err(error) = rune::set_app_icon(WINDOW_APP_ICON_PNG) {
            eprintln!("paseo-desktop: warning: failed to set app icon: {error}");
        }
    }
    #[cfg(all(
        unix,
        not(target_os = "macos"),
        not(target_os = "ios"),
        not(target_os = "android")
    ))]
    {
        rune::set_app_id("dev.paseo-rs.desktop");
        if let Err(error) = rune::set_app_icon(WINDOW_APP_ICON_PNG) {
            eprintln!("paseo-desktop: warning: failed to set app icon: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

    #[test]
    fn macos_icns_has_expected_png_chunks() {
        assert!(MACOS_APP_ICON.len() >= 8);
        assert_eq!(&MACOS_APP_ICON[..4], b"icns");
        let total_len = u32::from_be_bytes(MACOS_APP_ICON[4..8].try_into().unwrap()) as usize;
        assert_eq!(total_len, MACOS_APP_ICON.len());

        let mut tags = Vec::new();
        let mut pos = 8;
        while pos < MACOS_APP_ICON.len() {
            let tag: [u8; 4] = MACOS_APP_ICON[pos..pos + 4].try_into().unwrap();
            let len =
                u32::from_be_bytes(MACOS_APP_ICON[pos + 4..pos + 8].try_into().unwrap()) as usize;
            assert!(len >= 8 + PNG_SIGNATURE.len());
            assert!(pos + len <= MACOS_APP_ICON.len());
            let payload = &MACOS_APP_ICON[pos + 8..pos + len];
            assert_eq!(&payload[..8], PNG_SIGNATURE, "chunk {tag:?} is not PNG");
            tags.push(tag);
            pos += len;
        }
        assert_eq!(
            tags,
            [
                *b"icp4", *b"ic11", *b"icp5", *b"ic12", *b"ic07", *b"ic13", *b"ic08", *b"ic14",
                *b"ic09", *b"ic10",
            ]
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_app_icon_decodes_via_rune() {
        assert!(rune::set_app_icon(MACOS_APP_ICON).is_ok());
        rune::set_app_icon_choice(rune::AppIcon::Bundle).unwrap();
    }

    #[test]
    fn has_bundle_icon_detects_app_bundle_resources() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("Paseo.rs.app/Contents/MacOS/paseo-desktop");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        assert!(!has_bundle_icon(&exe));

        let icon = dir
            .path()
            .join("Paseo.rs.app/Contents/Resources/AppIcon.icns");
        std::fs::create_dir_all(icon.parent().unwrap()).unwrap();
        std::fs::write(&icon, b"icns").unwrap();
        assert!(has_bundle_icon(&exe));
    }

    #[test]
    fn window_png_is_256_rgba() {
        assert!(WINDOW_APP_ICON_PNG.len() >= 29);
        assert_eq!(&WINDOW_APP_ICON_PNG[..8], PNG_SIGNATURE);
        assert_eq!(&WINDOW_APP_ICON_PNG[12..16], b"IHDR");
        let width = u32::from_be_bytes(WINDOW_APP_ICON_PNG[16..20].try_into().unwrap());
        let height = u32::from_be_bytes(WINDOW_APP_ICON_PNG[20..24].try_into().unwrap());
        let bit_depth = WINDOW_APP_ICON_PNG[24];
        let color_type = WINDOW_APP_ICON_PNG[25];
        assert_eq!((width, height, bit_depth, color_type), (256, 256, 8, 6));
    }

    #[test]
    fn windows_ico_has_six_dibs_and_matching_256_png() {
        assert!(WINDOWS_APP_ICON_ICO.len() >= 6);
        let reserved = u16::from_le_bytes(WINDOWS_APP_ICON_ICO[0..2].try_into().unwrap());
        let ico_type = u16::from_le_bytes(WINDOWS_APP_ICON_ICO[2..4].try_into().unwrap());
        let count = u16::from_le_bytes(WINDOWS_APP_ICON_ICO[4..6].try_into().unwrap());
        assert_eq!((reserved, ico_type, count), (0, 1, 7));

        let expected_sizes = [16u32, 24, 32, 48, 64, 128, 256];
        for (index, expected) in expected_sizes.into_iter().enumerate() {
            let entry_offset = 6 + index * 16;
            let entry = &WINDOWS_APP_ICON_ICO[entry_offset..entry_offset + 16];
            let width = if entry[0] == 0 {
                256
            } else {
                u32::from(entry[0])
            };
            let height = if entry[1] == 0 {
                256
            } else {
                u32::from(entry[1])
            };
            assert_eq!((width, height), (expected, expected));
            let size = u32::from_le_bytes(entry[8..12].try_into().unwrap()) as usize;
            let offset = u32::from_le_bytes(entry[12..16].try_into().unwrap()) as usize;
            let payload = &WINDOWS_APP_ICON_ICO[offset..offset + size];
            if index < 6 {
                let bi_size = u32::from_le_bytes(payload[0..4].try_into().unwrap());
                let bi_bit_count = u16::from_le_bytes(payload[14..16].try_into().unwrap());
                assert_eq!(bi_size, 40);
                assert_eq!(bi_bit_count, 32);
            } else {
                assert_eq!(&payload[..8], PNG_SIGNATURE);
                assert_eq!(payload, WINDOW_APP_ICON_PNG);
            }
        }
    }
}
