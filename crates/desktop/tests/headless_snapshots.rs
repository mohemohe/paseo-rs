//! Headless PNG snapshots of every registered desktop scene, rendered by Rune's own `--snap`
//! tooling (offscreen, no window) and compared against the golden PNGs in `tests/golden/`.
//!
//! Rune renders headless frames on a fixed virtual clock with the app's own fonts and font
//! smoothing ([`paseo_desktop::spec`], [`paseo_desktop::app`]), so the same machine produces
//! byte-identical PNGs run after run. Other GPUs and drivers may round
//! anti-aliased edges differently, so the comparison allows a small per-channel difference on a
//! small fraction of pixels. Regenerate the goldens after an intentional UI change with
//! `PASEO_UPDATE_GOLDEN=1 cargo test -p paseo-desktop --test headless_snapshots`, then look at
//! every changed PNG before committing it.
//!
//! Scenes render in the dark (`paseo`) theme, Rune's headless default, with the app's own
//! titlebar and the macOS traffic lights drawn (`--chrome`); [`LIGHT_SCENES`] are rendered once
//! more in the light theme.
//!
//! On a host without a GPU adapter the snapshot test skips with one line (see
//! `support/rune_gpu.rs`); `PASEO_REQUIRE_GPU_TESTS=1` makes that a failure instead.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

#[path = "support/rune_gpu.rs"]
mod rune_gpu;

/// Every scene `paseo_desktop::spec()` registers, in registration order.
const SCENES: [&str; 20] = [
    "default",
    "session-streaming",
    "timeline-tools",
    "timeline-thinking",
    "turn-stats",
    "pending-permission",
    "plugin-counter",
    "live-plugin-panel",
    "disconnected",
    "visible-error",
    "settings",
    "settings-plugins",
    "history",
    "command-center",
    "composer-attachments",
    "model-menu",
    "sidebar-row-menu",
    "sidebar-label-create",
    "sidebar-selection",
    "archive-confirm",
];

/// Scenes also rendered in the light theme, as `<scene>-light.png`.
const LIGHT_SCENES: [&str; 3] = ["default", "timeline-tools", "settings-plugins"];

/// The app's window size in points, rendered at `--scale 1`.
const WIDTH: u32 = 1280;
const HEIGHT: u32 = 800;

/// A pixel differs when any channel differs by more than this.
const CHANNEL_TOLERANCE: u8 = 16;
/// At most this fraction of pixels may differ: about 200 pixels at 1280x800, room for
/// anti-aliasing differences between GPUs but well under a changed word of text (the
/// `default` and `plugin-counter` scenes differ by a few short labels, about 0.15%).
const MAX_DIFFERING_FRACTION: f64 = 0.0002;

const UPDATE_ENV: &str = "PASEO_UPDATE_GOLDEN";

fn golden_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden")
}

fn update_requested() -> bool {
    std::env::var_os(UPDATE_ENV).is_some_and(|value| value == "1")
}

/// Renders `scene` in `theme` to a PNG through Rune's `--snap` tooling and returns the file's
/// bytes under `name`. `None` (after one skip line) when the host has no GPU adapter.
fn snap(scene: &str, theme: &str, name: &str, dir: &Path) -> Option<Vec<u8>> {
    let out = dir.join(format!("{name}.png"));
    let run = paseo_desktop::app(paseo_desktop::spec())
        .args([
            "--scene".to_owned(),
            scene.to_owned(),
            "--snap".to_owned(),
            out.display().to_string(),
            "--scale".to_owned(),
            "1".to_owned(),
            "--theme".to_owned(),
            theme.to_owned(),
            "--chrome".to_owned(),
        ])
        .try_run();
    if let Err(error) = run {
        rune_gpu::skip_without_gpu_adapter(&format!("headless snap of {name}"), &error);
        return None;
    }
    Some(std::fs::read(&out).unwrap_or_else(|error| panic!("{}: {error}", out.display())))
}

/// Checks the PNG signature and the IHDR chunk by hand, independently of any decoder, and
/// returns the width and height it declares.
fn png_header_size(bytes: &[u8]) -> (u32, u32) {
    assert!(
        bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "missing PNG signature"
    );
    assert!(bytes.len() > 33, "PNG is too short for an IHDR chunk");
    assert_eq!(
        u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]),
        13,
        "IHDR length"
    );
    assert_eq!(&bytes[12..16], b"IHDR", "first chunk must be IHDR");
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    (width, height)
}

struct Decoded {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

impl Decoded {
    fn pixels(&self) -> &[[u8; 4]] {
        self.rgba.as_chunks::<4>().0
    }
}

fn decode(bytes: &[u8], what: &str) -> Decoded {
    let (width, height, rgba) =
        rune::image::png_rgba_bytes(bytes).unwrap_or_else(|| panic!("{what} does not decode"));
    assert_eq!(rgba.len(), width as usize * height as usize * 4, "{what}");
    Decoded {
        width,
        height,
        rgba,
    }
}

/// A rendered screen has many colours (text anti-aliasing, cards, accents), not one fill.
fn assert_not_blank(image: &Decoded, scene: &str) {
    let colours: HashSet<[u8; 4]> = image.pixels().iter().copied().collect();
    assert!(
        colours.len() >= 64,
        "{scene} looks blank: only {} distinct colours",
        colours.len()
    );
    let opaque = image
        .pixels()
        .iter()
        .filter(|pixel| pixel[3] == 255)
        .count();
    assert_eq!(
        opaque,
        image.width as usize * image.height as usize,
        "{scene}: the window background is opaque"
    );
}

/// The fraction of pixels whose largest channel difference exceeds [`CHANNEL_TOLERANCE`].
fn differing_fraction(actual: &Decoded, golden: &Decoded) -> f64 {
    let differing = actual
        .pixels()
        .iter()
        .zip(golden.pixels())
        .filter(|(a, g)| {
            a.iter()
                .zip(g.iter())
                .any(|(a, g)| a.abs_diff(*g) > CHANNEL_TOLERANCE)
        })
        .count();
    differing as f64 / (actual.width as f64 * actual.height as f64)
}

/// Keeps a failing render where a developer can open it next to the golden.
fn keep_actual(scene: &str, bytes: &[u8]) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("paseo-desktop-snapshots");
    std::fs::create_dir_all(&dir).expect("create snapshot output directory");
    let path = dir.join(format!("{scene}.png"));
    std::fs::write(&path, bytes).expect("write failing snapshot");
    path
}

#[test]
fn registered_scenes_match_the_snapshot_list() {
    let spec = paseo_desktop::spec();
    let registered: Vec<&str> = spec.scenes.iter().map(|scene| scene.0).collect();
    assert_eq!(
        registered, SCENES,
        "every scene needs a golden PNG in tests/golden/"
    );
}

#[test]
fn scene_snapshots_render_headlessly_and_match_golden_pngs() {
    let dir = tempfile::tempdir().expect("temporary snapshot directory");
    let update = update_requested();
    let mut failures = Vec::new();
    let mut rendered = Vec::new();

    let renders = SCENES
        .iter()
        .map(|scene| (*scene, "dark", (*scene).to_owned()))
        .chain(
            LIGHT_SCENES
                .iter()
                .map(|scene| (*scene, "light", format!("{scene}-light"))),
        );
    for (scene, theme, name) in renders {
        let Some(bytes) = snap(scene, theme, &name, dir.path()) else {
            return;
        };
        let scene = name.as_str();
        assert_eq!(
            png_header_size(&bytes),
            (WIDTH, HEIGHT),
            "{scene}: PNG header size"
        );
        let actual = decode(&bytes, scene);
        assert_eq!((actual.width, actual.height), (WIDTH, HEIGHT), "{scene}");
        assert_not_blank(&actual, scene);

        let golden_path = golden_dir().join(format!("{scene}.png"));
        if update {
            std::fs::create_dir_all(golden_dir()).expect("create golden directory");
            std::fs::write(&golden_path, &bytes)
                .unwrap_or_else(|error| panic!("{}: {error}", golden_path.display()));
        } else {
            match std::fs::read(&golden_path) {
                Err(error) => failures.push(format!(
                    "{scene}: no golden at {} ({error}); run with {UPDATE_ENV}=1 to create it",
                    golden_path.display()
                )),
                Ok(golden_bytes) => {
                    let golden = decode(&golden_bytes, &golden_path.display().to_string());
                    if (golden.width, golden.height) != (actual.width, actual.height) {
                        let kept = keep_actual(scene, &bytes);
                        failures.push(format!(
                            "{scene}: size {}x{} differs from golden {}x{} (actual kept at {})",
                            actual.width,
                            actual.height,
                            golden.width,
                            golden.height,
                            kept.display()
                        ));
                    } else {
                        let fraction = differing_fraction(&actual, &golden);
                        if fraction > MAX_DIFFERING_FRACTION {
                            let kept = keep_actual(scene, &bytes);
                            failures.push(format!(
                                "{scene}: {:.3}% of pixels differ from {} (allowed {:.3}%; actual kept at {}; \
                                 run with {UPDATE_ENV}=1 after an intentional UI change)",
                                fraction * 100.0,
                                golden_path.display(),
                                MAX_DIFFERING_FRACTION * 100.0,
                                kept.display()
                            ));
                        }
                    }
                }
            }
        }
        rendered.push((scene.to_owned(), actual));
    }

    // Different scenes must not collapse into the same picture (for example a scene that
    // silently fails to apply and renders the default state).
    let (_, default) = &rendered[0];
    for (scene, image) in &rendered[1..] {
        assert!(
            differing_fraction(image, default) > MAX_DIFFERING_FRACTION,
            "{scene} renders the same pixels as default"
        );
    }

    assert!(
        failures.is_empty(),
        "snapshot mismatches:\n{}",
        failures.join("\n")
    );
}
