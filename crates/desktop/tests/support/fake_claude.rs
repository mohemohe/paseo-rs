use std::path::PathBuf;

pub fn find() -> Result<PathBuf, &'static str> {
    let name = format!("paseo-agent-fake-claude{}", std::env::consts::EXE_SUFFIX);
    // Cargo uses <profile>/deps, while mbx may nest tests below <profile>/build.
    let exe = std::env::current_exe().ok();
    let profile = exe.as_deref().and_then(|path| {
        path.ancestors()
            .find(|dir| dir.ends_with("debug") || dir.ends_with("release"))
    });
    // The workspace target symlink also works when the runner relocates the test.
    let target = PathBuf::from(
        std::env::var_os("CARGO_MANIFEST_DIR")
            .expect("CARGO_MANIFEST_DIR is missing. Run this test through Cargo"),
    )
    .join("../../target");
    profile
        .into_iter()
        .map(|dir| dir.join(&name))
        .chain([target.join("debug").join(&name)])
        .find(|path| path.is_file())
        .ok_or("missing paseo-agent-fake-claude; build it with: mbx build -p paseo-agent --bin paseo-agent-fake-claude --locked")
}
