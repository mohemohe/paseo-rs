pub fn paseo_rs() -> std::path::PathBuf {
    std::env::var_os("CARGO_BIN_EXE_paseo-rs")
        .expect("CARGO_BIN_EXE_paseo-rs is missing. Run this test through Cargo")
        .into()
}
