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
