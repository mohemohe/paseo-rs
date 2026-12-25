use boa_engine::{Context, Source};

/// The answers of a browser (V8 with ICU 78).
const EXPECTED: &str = include_str!("intl_expected.txt");

#[test]
fn intl_writes_what_a_browser_does() {
    let mut context = Context::default();
    crate::runtime::install_locale(&mut context, "en-US").unwrap();
    let cases = Source::from_bytes(include_str!("intl_cases.js"));
    let written = context
        .eval(cases)
        .unwrap_or_else(|error| panic!("{error}"));
    let written = written.as_string().unwrap().to_std_string_escaped();
    let cases = include_str!("intl_cases.js")
        .lines()
        .filter(|line| line.starts_with("    () =>"));
    let differ: Vec<String> = cases
        .zip(written.lines().zip(EXPECTED.lines()))
        .filter(|(_, (written, expected))| written != expected)
        .map(|(case, (written, expected))| format!("{case}\n  {written}\n  {expected}"))
        .collect();
    assert!(differ.is_empty(), "{}", differ.join("\n"));
    assert_eq!(written.lines().count(), EXPECTED.lines().count());
}
