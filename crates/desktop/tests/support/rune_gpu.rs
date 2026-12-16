//! GPU-adapter skip shared by the Rune headless tests: the scripted-input replays in
//! `src/tests.rs` and the PNG snapshots in `tests/it/headless_snapshots.rs`.
//!
//! Rune's offscreen renderer needs a wgpu adapter. A host with none (for example a sandbox or CI
//! container without a GPU) makes `App::try_run` fail, and the tests skip with one clear line, the
//! same way the daemon tests skip without the fake Claude binary. Any other Rune failure still
//! fails the test. Set `PASEO_REQUIRE_GPU_TESTS=1` on a machine that has a GPU to turn the skip
//! into a failure.

/// When set to `1`, a missing GPU adapter fails the Rune headless tests instead of skipping them.
pub const REQUIRE_GPU_ENV: &str = "PASEO_REQUIRE_GPU_TESTS";

/// Whether a `try_run` error reports that the host has no GPU adapter at all. Rune builds this
/// error as `no GPU adapter: <wgpu error>` when wgpu's adapter request fails (`rune-gpu`
/// `pick::request`), and its own GPU test helpers skip on exactly this prefix
/// (`rune_gpu::is_missing_adapter_error`, which `rune` does not re-export). A
/// `WGPU_ADAPTER_NAME` that matches no adapter (`no GPU adapter matches ...`), device creation
/// failures, rejected shaders and every other error are not a missing adapter.
pub fn is_missing_adapter_error(error: &str) -> bool {
    error.starts_with("no GPU adapter:")
}

/// Whether a failed Rune run should be skipped: only for a missing adapter, and only when
/// [`REQUIRE_GPU_ENV`] did not ask for the GPU tests to be mandatory.
pub fn should_skip(error: &str, gpu_required: bool) -> bool {
    !gpu_required && is_missing_adapter_error(error)
}

fn gpu_tests_required() -> bool {
    std::env::var_os(REQUIRE_GPU_ENV).is_some_and(|value| value == "1")
}

/// Handles an error from a headless Rune `try_run`: prints one skip line and returns `true` when
/// the host has no GPU adapter and [`REQUIRE_GPU_ENV`] is not `1`; panics with the error
/// otherwise.
pub fn skip_without_gpu_adapter(what: &str, error: &str) -> bool {
    let required = gpu_tests_required();
    if should_skip(error, required) {
        eprintln!(
            "skipping {what}: Rune found no GPU adapter for its offscreen renderer ({error}); \
             set {REQUIRE_GPU_ENV}=1 to fail instead"
        );
        return true;
    }
    if required && is_missing_adapter_error(error) {
        panic!("{what} failed: {error} ({REQUIRE_GPU_ENV}=1 requires a GPU adapter)");
    }
    panic!("{what} failed: {error}");
}
