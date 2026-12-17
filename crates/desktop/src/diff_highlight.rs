//! Fill missing diff tokens once, while accepting a changes snapshot.
use paseo_protocol::checkout::{DiffLine, DiffLineType, HighlightToken, ParsedDiffFile};
use rune_kit::syntax::{self, Paint, Syntax};

pub(crate) fn enrich(file: &mut ParsedDiffFile) {
    let Some(lang) = syntax::lang_for_path(&file.path).filter(|lang| syntax::known(lang)) else {
        return;
    };
    let lines = file.hunks.iter().flat_map(|hunk| &hunk.lines);
    if lines.clone().take(2001).count() > 2000
        || lines.map(|line| line.content.len() + 1).sum::<usize>() > 128 * 1024
    {
        return;
    }
    for hunk in &mut file.hunks {
        // Context is displayed with the new side's tokens but informs both lexers.
        highlight_side(lang, &mut hunk.lines, DiffLineType::Add);
        highlight_side(lang, &mut hunk.lines, DiffLineType::Remove);
    }
}

fn highlight_side(lang: &str, lines: &mut [DiffLine], side: DiffLineType) {
    let included = |line: &DiffLine| line.r#type == side || line.r#type == DiffLineType::Context;
    if !lines
        .iter()
        .any(|line| included(line) && line.tokens.is_none())
    {
        return;
    }
    let mut source = String::new();
    for line in lines.iter().filter(|line| included(line)) {
        source.push_str(&line.content);
        source.push('\n');
    }
    let highlights = syntax::highlight(Some(lang), &source);
    let mut offset = 0;
    for line in lines.iter_mut().filter(|line| included(line)) {
        let start = offset;
        let end = start + line.content.len();
        offset = end + 1;
        if line.tokens.is_some() {
            continue;
        }
        let mut tokens = Vec::new();
        let mut cursor = start;
        let first = highlights.partition_point(|(range, _)| range.end <= start);
        for (range, paint) in &highlights[first..] {
            if range.start >= end {
                break;
            }
            let from = range.start.max(start);
            let to = range.end.min(end);
            if cursor < from {
                tokens.push(token(&source[cursor..from], None));
            }
            tokens.push(token(&source[from..to], style(*paint)));
            cursor = to;
        }
        if cursor < end {
            tokens.push(token(&source[cursor..end], None));
        }
        line.tokens = Some(tokens);
    }
}

fn token(text: &str, style: Option<&str>) -> HighlightToken {
    HighlightToken {
        text: text.to_owned(),
        style: style.map(str::to_owned).into(),
    }
}

fn style(paint: Paint) -> Option<&'static str> {
    let Paint::Kind(kind) = paint else {
        return None;
    };
    Some(match kind {
        Syntax::Keyword => "keyword",
        Syntax::String => "string",
        Syntax::Number => "number",
        Syntax::Comment => "comment",
        Syntax::Type => "type",
        Syntax::Function => "function",
        Syntax::Property => "property",
        Syntax::Punctuation => "punctuation",
        Syntax::Parameter | Syntax::Variable => "variable",
        Syntax::Heading => "heading",
        Syntax::Link => "link",
        Syntax::Operator => "operator",
        Syntax::Regex => "regexp",
        Syntax::Attribute => "attribute",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str) -> ParsedDiffFile {
        serde_json::from_value(serde_json::json!({
            "path": path, "isNew": false, "isDeleted": false, "additions": 1, "deletions": 1,
            "hunks": [{
                "oldStart": 1, "newStart": 1, "oldCount": 2, "newCount": 2,
                "lines": [
                    {"type":"remove","content":"/* old"},
                    {"type":"add","content":"fn main() {}"},
                    {"type":"context","content":"// 猫"}
                ]
            }]
        }))
        .unwrap()
    }

    #[test]
    fn highlights_added_rust_independently_and_preserves_wire_tokens() {
        let mut file = file("src/main.rs");
        let wire = Some(vec![token("// 猫", Some("meta"))]);
        file.hunks[0].lines[2].tokens = wire.clone();
        enrich(&mut file);
        let lines = &file.hunks[0].lines;
        assert_eq!(lines[2].tokens, wire);
        let tokens = lines[1].tokens.as_ref().unwrap();
        assert!(tokens.iter().any(|token| {
            token.text.trim() == "fn" && token.style.0.as_deref() == Some("keyword")
        }));
        assert_eq!(
            tokens.iter().map(|t| t.text.as_str()).collect::<String>(),
            lines[1].content
        );
    }

    #[test]
    fn skips_unknown_and_oversized_files() {
        let mut file = file("main.unknown");
        enrich(&mut file);
        assert!(file.hunks[0].lines[1].tokens.is_none());
        file.path = "main.rs".into();
        let line = file.hunks[0].lines[1].clone();
        file.hunks[0].lines.resize(2001, line);
        enrich(&mut file);
        assert!(file.hunks[0].lines[1].tokens.is_none());
    }
}
