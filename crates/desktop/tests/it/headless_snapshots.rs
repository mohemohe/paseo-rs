//! Headless PNG snapshots of every registered desktop scene, rendered by Rune's own `--snap`
//! tooling (offscreen, no window) and compared against the golden PNGs in `tests/golden/`.
//!
//! Rune renders headless frames on a fixed virtual clock with the app's own fonts and font
//! smoothing ([`paseo_desktop::spec`], [`paseo_desktop::app`]), so the same machine produces
//! byte-identical PNGs run after run. Other GPUs and drivers may round
//! anti-aliased edges differently, so the comparison allows a small per-channel difference on a
//! small fraction of pixels. Regenerate the goldens after an intentional UI change with
//! `PASEO_UPDATE_GOLDEN=1 cargo test -p paseo-desktop-app --test it -- headless_snapshots::`, then look at
//! every changed PNG before committing it.
//!
//! Scenes render in the dark (`paseo`) theme, Rune's headless default, with the app's own
//! titlebar and the macOS traffic lights drawn (`--chrome`); [`LIGHT_SCENES`] are rendered once
//! more in the light theme.
//!
//! On a host without a GPU adapter the snapshot test skips with one line (see
//! `support/rune_gpu.rs`); `PASEO_REQUIRE_GPU_TESTS=1` makes that a failure instead.

use crate::{png_decode, rune_gpu, test_paths};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// Every scene `paseo_desktop::spec()` registers, in registration order.
const SCENES: [&str; 103] = [
    "default",
    "external-link-prompt",
    "split-panes",
    "explorer-files",
    "explorer-pull-request",
    "explorer-changes",
    "working-diff",
    "explorer-search",
    "file-tab",
    "file-markdown",
    "explorer-rename",
    "session-streaming",
    "timeline-lightbox",
    "timeline-image",
    "timeline-history-error",
    "timeline-initial-loading",
    "timeline-scroll-to-bottom",
    "timeline-find",
    "timeline-outline",
    "timeline-tools",
    "timeline-cards",
    "timeline-thinking",
    "timeline-collapsed-turn",
    "timeline-long-prompt",
    "timeline-peer-message",
    "turn-stats",
    "context-details",
    "pending-permission",
    "plugin-counter",
    "live-plugin-panel",
    "plugin-provider-icons",
    "plugin-greeting-screen",
    "plugin-footer",
    "plugin-sidebar-popover",
    "plugin-sidebar-view",
    "browser",
    "disconnected",
    "visible-error",
    "onboarding",
    "settings",
    "settings-plugin-theme",
    "settings-host-picker",
    "settings-connected-hosts",
    "settings-devices",
    "settings-devices-access",
    "settings-devices-invite",
    "settings-devices-invite-link",
    "settings-mcp-server",
    "settings-mcp-server-connect",
    "mcp-server-approval",
    "host-refusal",
    "settings-agent-profiles",
    "settings-remote-daemon",
    "settings-remote-projects",
    "settings-remote-plugins",
    "provider-detail",
    "provider-account",
    "settings-plugins",
    "history",
    "schedules-empty",
    "schedules-list",
    "schedules-mixed",
    "schedules-form",
    "schedules-ended",
    "schedules-details",
    "schedules-logs",
    "command-center",
    "command-center-plugins",
    "command-center-archived",
    "import-session",
    "composer-attachments",
    "composer-workspace-file",
    "quit-unsaved",
    "update-ready",
    "composer-forge-picker",
    "composer-autocomplete",
    "composer-tracks",
    "composer-plugin-popover",
    "header-plugin-buttons",
    "composer-plugin-tooltip",
    "file-panel-picker",
    "composer-subagents",
    "composer-queue",
    "composer-provider-switch",
    "composer-cancelling",
    "provider-toast",
    "model-menu",
    "mode-menu",
    "git-menu",
    "sidebar-row-menu",
    "sidebar-display-menu",
    "sidebar-badges",
    "sidebar-label-create",
    "sidebar-selection",
    "sidebar-archived",
    "archive-confirm",
    "add-project",
    "new-workspace-form",
    "new-workspace-form-plugin-items",
    "new-workspace-form-ref-picker",
    "setup-completed",
    "setup-failed",
    "workspace-scripts",
];

/// Scenes also rendered in the light theme, as `<scene>-light.png`.
const LIGHT_SCENES: [&str; 8] = [
    "default",
    "composer-attachments",
    "pending-permission",
    "model-menu",
    "schedules-list",
    "explorer-files",
    "timeline-tools",
    "settings-plugins",
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct View {
    theme: &'static str,
    points: (u32, u32),
    scale: u32,
}

impl View {
    fn pixels(self) -> (u32, u32) {
        (self.points.0 * self.scale, self.points.1 * self.scale)
    }
}

const DARK: View = View {
    theme: "dark",
    points: (1280, 800),
    scale: 1,
};
const SELECTED: &[&str] = &["default", "composer-attachments"];

// Each view starts with its own reference image.
const VIEWS: &[(View, &str, &[&str])] = &[
    (DARK, "", &SCENES),
    (
        View {
            theme: "light",
            ..DARK
        },
        "-light",
        &LIGHT_SCENES,
    ),
    (View { scale: 2, ..DARK }, "-2x", SELECTED),
    (
        View {
            points: (960, 640),
            ..DARK
        },
        "-960x640",
        SELECTED,
    ),
];

/// A pixel differs when any channel differs by more than this.
const CHANNEL_TOLERANCE: u8 = 16;
const MAX_UNEXPLAINED_FRACTION: f64 = 0.0002;
const MAX_EXPLAINABLE_FRACTION: f64 = 0.005;

const UPDATE_ENV: &str = "PASEO_UPDATE_GOLDEN";

fn golden_dir() -> PathBuf {
    test_paths::manifest_dir().join("tests/golden")
}

fn update_requested() -> bool {
    std::env::var_os(UPDATE_ENV).is_some_and(|value| value == "1")
}

/// Renders `scene` in `view` to a PNG through Rune's `--snap` tooling and returns the file's
/// bytes under `name`. `None` (after one skip line) when the host has no GPU adapter.
fn snap(scene: &str, view: View, name: &str, dir: &Path) -> Option<Vec<u8>> {
    let out = dir.join(format!("{name}.png"));
    let mut args = vec![
        "--scene".to_owned(),
        scene.to_owned(),
        "--snap".to_owned(),
        out.display().to_string(),
        "--scale".to_owned(),
        view.scale.to_string(),
        "--size".to_owned(),
        format!("{}x{}", view.points.0, view.points.1),
        "--theme".to_owned(),
        view.theme.to_owned(),
        "--chrome".to_owned(),
    ];
    if scene == "timeline-long-prompt" {
        // The disclosure button appears after Rune measures the unclipped bubble.
        args.push("--settle".to_owned());
    }
    let spec = paseo_desktop::spec();
    let run = paseo_desktop::app(spec).args(args).try_run();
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
        png_decode::decode(bytes).unwrap_or_else(|error| panic!("{what}: {error}"));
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

struct Differences {
    total: usize,
    raw: usize,
    explainable: usize,
}

impl Differences {
    fn unexplained(&self) -> usize {
        self.raw - self.explainable
    }

    fn passes(&self) -> bool {
        self.unexplained() as f64 <= self.total as f64 * MAX_UNEXPLAINED_FRACTION
            && self.explainable as f64 <= self.total as f64 * MAX_EXPLAINABLE_FRACTION
    }
}

fn matches(a: &[u8; 4], b: &[u8; 4]) -> bool {
    a.iter()
        .zip(b)
        .all(|(a, b)| a.abs_diff(*b) <= CHANNEL_TOLERANCE)
}

fn luma([r, g, b, a]: [u8; 4]) -> f64 {
    let alpha = f64::from(a) / 255.0;
    let blend = |c: u8| 255.0 + (f64::from(c) - 255.0) * alpha;
    0.29889531 * blend(r) + 0.58662247 * blend(g) + 0.11448223 * blend(b)
}

fn neighbors(image: &Decoded, i: usize) -> impl Iterator<Item = usize> {
    let width = image.width as usize;
    let (x, y) = (i % width, i / width);
    let rows = y.saturating_sub(1)..=(y + 1).min(image.height as usize - 1);
    (x.saturating_sub(1)..=(x + 1).min(width - 1))
        .flat_map(move |col| rows.clone().map(move |row| row * width + col))
        .filter(move |&j| j != i)
}

fn has_many_siblings(image: &Decoded, i: usize) -> bool {
    let width = image.width as usize;
    let (x, y) = (i % width, i / width);
    let border = x == 0 || y == 0 || x + 1 == width || y + 1 == image.height as usize;
    let pixels = image.pixels();
    let mut count = usize::from(border);
    for j in neighbors(image, i) {
        if pixels[j] == pixels[i] {
            count += 1;
            if count >= 3 {
                return true;
            }
        }
    }
    false
}

// Pixelmatch treats an intermediate shade as AA only when at least one
// extreme belongs to a flat region at the same position in both images.
fn antialiased(image: &Decoded, i: usize, other: &Decoded) -> bool {
    let pixels = image.pixels();
    let center = luma(pixels[i]);
    let mut zeroes = 0;
    let mut darkest = (0.0, i);
    let mut brightest = (0.0, i);
    for j in neighbors(image, i) {
        let delta = luma(pixels[j]) - center;
        if delta == 0.0 {
            zeroes += 1;
            if zeroes > 2 {
                return false;
            }
        } else if delta < darkest.0 {
            darkest = (delta, j);
        } else if delta > brightest.0 {
            brightest = (delta, j);
        }
    }
    if darkest.1 == i || brightest.1 == i {
        return false;
    }
    [darkest.1, brightest.1]
        .into_iter()
        .any(|j| has_many_siblings(image, j) && has_many_siblings(other, j))
}

fn compare(a: &Decoded, b: &Decoded) -> Differences {
    assert_eq!((a.width, a.height), (b.width, b.height));
    let mut diff = Differences {
        total: a.pixels().len(),
        raw: 0,
        explainable: 0,
    };
    for (i, (left, right)) in a.pixels().iter().zip(b.pixels()).enumerate() {
        if matches(left, right) {
            continue;
        }
        diff.raw += 1;
        if antialiased(a, i, b) || antialiased(b, i, a) {
            diff.explainable += 1;
        }
    }
    diff
}

fn fixture(black: impl Fn(u32, u32) -> bool) -> Decoded {
    grayscale(100, 100, |x, y| if black(x, y) { 0 } else { 255 })
}

fn grayscale(width: u32, height: u32, shade: impl Fn(u32, u32) -> u8) -> Decoded {
    let rgba = (0..width * height)
        .flat_map(|i| {
            let c = shade(i % width, i / width);
            [c, c, c, 255]
        })
        .collect();
    Decoded {
        width,
        height,
        rgba,
    }
}

#[test]
fn identical_images_pass() {
    let image = fixture(|x, _| x < 50);
    let diff = compare(&image, &image);
    assert_eq!(diff.raw, 0);
    assert!(diff.passes());
}

fn gray_edge(width: u32, height: u32, changed: u32) -> Decoded {
    grayscale(width, height, |x, y| match y {
        0..50 => 0,
        50 if x < changed => 128,
        50 => 64,
        _ => 255,
    })
}

#[test]
fn edge_aa_noise_passes_up_to_the_limit() {
    let edge = gray_edge(100, 100, 0);
    let diff = compare(&edge, &gray_edge(100, 100, 50));
    assert_eq!((diff.raw, diff.explainable), (50, 50));
    assert!(diff.passes());
    let over = compare(&edge, &gray_edge(100, 100, 51));
    assert_eq!(over.explainable, 51);
    assert!(!over.passes());
}

#[test]
fn thinning_an_opaque_border_fails() {
    let border = |rows: u32| {
        grayscale(500, 200, |_, y| {
            if (100..100 + rows).contains(&y) {
                0
            } else {
                255
            }
        })
    };
    let diff = compare(&border(2), &border(1));
    assert_eq!((diff.raw, diff.unexplained()), (500, 500));
    assert!(!diff.passes());
}

#[test]
fn changing_edge_coverage_passes() {
    let diff = compare(&gray_edge(400, 200, 0), &gray_edge(400, 200, 400));
    assert_eq!((diff.raw, diff.explainable), (400, 400));
    assert!(diff.passes());
}

#[test]
fn solid_block_change_fails() {
    let block = fixture(|x, y| x < 20 && y < 20);
    let diff = compare(&block, &fixture(|_, _| false));
    assert_eq!(diff.unexplained(), 400);
    assert!(!diff.passes());
}

#[test]
fn missing_text_fails_even_when_background_matches_nearby() {
    let letter_h = fixture(|x, y| {
        (40..=46).contains(&y) && (40..=44).contains(&x) && (x == 40 || x == 44 || y == 43)
    });
    let blank = fixture(|_, _| false);
    for diff in [compare(&blank, &letter_h), compare(&letter_h, &blank)] {
        assert_eq!(diff.unexplained(), 17);
        assert!(!diff.passes());
    }
}

/// Keeps a failing render where a developer can open it next to the golden.
fn keep_actual(scene: &str, bytes: &[u8]) -> PathBuf {
    let dir = test_paths::manifest_dir()
        .join("../../target/tmp")
        .join("paseo-desktop-snapshots");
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
    if crate::isolated::in_child(
        "headless_snapshots::scene_snapshots_render_headlessly_and_match_golden_pngs",
        |_, _| {},
    ) {
        check_snapshots("main");
    }
}

#[test]
fn desktop_setup_and_scripts_snapshots() {
    if crate::isolated::in_child(
        "headless_snapshots::desktop_setup_and_scripts_snapshots",
        |_, _| {},
    ) {
        check_snapshots("setup");
    }
}

#[test]
fn new_workspace_form_snapshots() {
    if crate::isolated::in_child(
        "headless_snapshots::new_workspace_form_snapshots",
        |_, _| {},
    ) {
        check_snapshots("new-workspace");
    }
}

#[test]
fn remote_host_snapshots() {
    if crate::isolated::in_child("headless_snapshots::remote_host_snapshots", |_, _| {}) {
        check_snapshots("remote-host");
    }
}

#[test]
fn history_snapshots() {
    if crate::isolated::in_child("headless_snapshots::history_snapshots", |_, _| {}) {
        check_snapshots("history");
    }
}

mod timeline_image {
    #[test]
    fn snapshot() {
        if crate::isolated::in_child("headless_snapshots::timeline_image::snapshot", |_, _| {}) {
            super::check_snapshots("timeline-image");
        }
    }
}

fn check_golden(scene: &str, bytes: &[u8], actual: &Decoded, update: bool) -> Result<(), String> {
    let path = golden_dir().join(format!("{scene}.png"));
    let file = path.display();
    if update {
        std::fs::create_dir_all(golden_dir()).expect("create golden directory");
        return std::fs::write(&path, bytes).map_err(|error| format!("{file}: {error}"));
    }
    let expected = std::fs::read(&path).map_err(|error| {
        format!("{scene}: no golden at {file} ({error}); run with {UPDATE_ENV}=1 to create it")
    })?;
    let golden = decode(&expected, &file.to_string());
    if (golden.width, golden.height) != (actual.width, actual.height) {
        return Err(format!(
            "{scene}: size {}x{} differs from golden {}x{} (actual kept at {})",
            actual.width,
            actual.height,
            golden.width,
            golden.height,
            keep_actual(scene, bytes).display()
        ));
    }
    let diff = compare(actual, &golden);
    if !diff.passes() {
        return Err(format!(
            "{scene}: raw={}, AA={}, unexplained={} compared with {file} (actual kept at {}; \
             run with {UPDATE_ENV}=1 after an intentional UI change)",
            diff.raw,
            diff.explainable,
            diff.unexplained(),
            keep_actual(scene, bytes).display()
        ));
    }
    Ok(())
}

// Rendering a scene permanently fixes the process-wide timestamp locale. Keep
// that setting out of live desktop tests even when the GPU groups run in parallel.
fn check_snapshots(group: &str) {
    let dir = tempfile::tempdir().expect("temporary snapshot directory");
    let update = update_requested();
    let mut failures = Vec::new();
    for &(view, suffix, scenes) in VIEWS {
        let mut reference = None;
        for &scene in scenes {
            let name = format!("{scene}{suffix}");
            // Each group compares against default, but only the main group updates it.
            let owner = match scene {
                "setup-completed" | "setup-failed" | "workspace-scripts" => "setup",
                "new-workspace-form"
                | "new-workspace-form-plugin-items"
                | "new-workspace-form-ref-picker" => "new-workspace",
                "history" => "history",
                "timeline-image" => "timeline-image",
                "settings-devices"
                | "settings-devices-access"
                | "settings-devices-invite"
                | "settings-devices-invite-link"
                | "settings-mcp-server"
                | "settings-mcp-server-connect"
                | "settings-agent-profiles"
                | "settings-remote-daemon"
                | "settings-remote-plugins"
                | "settings-remote-projects" => "remote-host",
                _ => "main",
            };
            if owner != group && name != "default" {
                continue;
            }
            let Some(bytes) = snap(scene, view, &name, dir.path()) else {
                return;
            };
            let scene = name.as_str();
            assert_eq!(
                png_header_size(&bytes),
                view.pixels(),
                "{scene}: PNG header size"
            );
            let actual = decode(&bytes, scene);
            assert_eq!((actual.width, actual.height), view.pixels(), "{scene}");
            assert_not_blank(&actual, scene);

            if owner == group
                && let Err(error) = check_golden(scene, &bytes, &actual, update)
            {
                failures.push(error);
            }
            if let Some(default) = &reference {
                assert!(
                    compare(&actual, default).raw as f64
                        > actual.pixels().len() as f64 * MAX_UNEXPLAINED_FRACTION,
                    "{scene} renders the same pixels as default{suffix}"
                );
            } else {
                assert_eq!(name, format!("default{suffix}"));
                reference = Some(actual);
            }
        }
    }

    assert!(
        failures.is_empty(),
        "snapshot mismatches:\n{}",
        failures.join("\n")
    );
}

#[test]
fn golden_dimensions() {
    // Updates write the same files concurrently. Check those on the comparison run.
    if update_requested() {
        return;
    }
    let mut expected = std::collections::HashMap::new();
    for &(view, suffix, scenes) in VIEWS {
        for scene in scenes {
            expected.insert(format!("{scene}{suffix}.png"), view.pixels());
        }
    }
    expected.insert("markdown-reply.png".into(), (1280, 1140));
    for entry in std::fs::read_dir(golden_dir()).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|ext| ext != "png") {
            continue;
        }
        let name = path.file_name().unwrap().to_str().unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let start = std::time::Instant::now();
        let image = decode(&bytes, name);
        if name.ends_with("-2x.png") {
            eprintln!("{name} decoded in {:?}", start.elapsed());
        }
        assert_eq!(
            expected.remove(name),
            Some((image.width, image.height)),
            "{name}"
        );
    }
    assert!(expected.is_empty(), "missing goldens: {expected:?}");
}

#[test]
fn rejects_bad_crc_and_truncation() {
    let mut bytes = std::fs::read(golden_dir().join("markdown-reply.png")).unwrap();
    assert!(png_decode::decode(&bytes[..bytes.len() - 1]).is_err());
    *bytes.last_mut().unwrap() ^= 1;
    assert!(png_decode::decode(&bytes).unwrap_err().contains("CRC"));
}
