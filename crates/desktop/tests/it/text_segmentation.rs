#[test]
fn japanese_dictionary_keeps_bunshou_as_one_word() {
    let text = "日本語の文章を分割します";
    let start = text.find('文').unwrap();
    let ends = rune::text::segmenter::words(text);

    // Rune returns UTF-8 word ends. Consecutive boundaries exclude a split inside 文章.
    assert!(
        ends.windows(2)
            .any(|pair| pair == [start, start + "文章".len()]),
        "expected 文章 as a separate word in {text}, got word ends {ends:?}"
    );
}

/// Parley's `analyze_text` path segments Japanese with ICU4X's dictionaries only when
/// `segmenter-dictionaries` (`parley/complex-scripts`) is linked. Without it parley falls back to
/// the non-complex rule segmenter, so every CJK grapheme starts a word and ICU4X logs a missing
/// segmentation model. Run in a child process so no host dictionary segmenter installed by other
/// tests can mask the missing feature.
///
/// feature の退行検出として意味があるのは macOS と Windows。Linux では rune-text が常に
/// `parley/complex-scripts` をリンクするため、`segmenter-dictionaries` をワークスペースから
/// 外してもこのテストは通り、分割動作の確認にとどまる。
///
/// このレイアウトはホストのシステムフォントに依存する。rune と依存 crate に同梱されたフォントの
/// うち日本語のグリフを含むものを公開 API で取り出せないため、テスト用フォントは登録せず、
/// システムフォントのフォールバックに日本語フォントがある環境でだけグリフが組める。
#[test]
fn parley_layout_uses_dictionary_segmentation() {
    const CHILD: &str = "PASEO_TEXT_SEGMENTATION_CHILD";
    const DONE: &str = "PASEO_TEXT_SEGMENTATION_CHILD_DONE";
    if std::env::var_os(CHILD).is_some() {
        let text = "日本語の文章を分割します";
        // Lay out through parley directly, before anything installs a host dictionary segmenter,
        // so the word boundaries come from ICU4X alone. No test font is registered: Japanese
        // glyphs therefore come from the host's system fonts.
        let mut font_cx = rune::text::parley::FontContext::new();
        let mut layout_cx = rune::text::parley::LayoutContext::new();
        let mut builder = layout_cx.ranged_builder(&mut font_cx, text, 1.0, true);
        builder.push_default(rune::text::parley::StyleProperty::FontSize(16.0));
        let mut layout: rune::text::parley::Layout<()> = builder.build(text);
        layout.break_all_lines(None);
        let word_boundary = |ch: char| {
            let byte = text.find(ch).unwrap();
            rune::text::parley::Cluster::from_byte_index(&layout, byte)
                .unwrap_or_else(|| panic!("no cluster for {ch:?} in {text}"))
                .is_word_boundary()
        };
        assert!(word_boundary('文'), "expected a word to start at 文");
        assert!(
            !word_boundary('章'),
            "expected 文章 to be one dictionary word, but 章 starts a word"
        );
        // Also exercise rune's own layout entry, which runs the same analyze_text path.
        let lines = rune::text::measure_lines(text, rune::TextStyle::new(16.0, 400.0), Some(80.0));
        assert!(!lines.is_empty(), "expected laid-out lines for {text}");
        println!("{DONE}");
        return;
    }

    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "text_segmentation::parley_layout_uses_dictionary_segmentation",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stdout.contains(DONE),
        "child layout check failed: {}\nstdout:\n{stdout}\nstderr:\n{stderr}",
        output.status
    );
    assert!(
        !stderr.contains("No segmentation model"),
        "parley layout logged a missing segmentation model:\n{stderr}"
    );
}
