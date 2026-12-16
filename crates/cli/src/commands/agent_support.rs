use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use base64::{Engine, engine::general_purpose::STANDARD};
use paseo_protocol::{
    AgentMessageEvent, AgentTimelineEntry, AgentTimelineItem, CompactionStatus, ImageAttachment,
    ToolCallDetail,
};

use crate::output::CliError;

pub fn parse_duration_ms(input: &str) -> Result<u64, String> {
    match duration_ms_allow_zero(input)? {
        0 => Err("Timeout must be positive".into()),
        ms => Ok(ms),
    }
}

pub(super) fn duration_ms_allow_zero(input: &str) -> Result<u64, String> {
    let invalid =
        || format!("Invalid duration format: {input}. Use formats like: 5m, 30s, 1h, 2h30m, 1d");
    let trimmed = input.trim();
    let mut rest = trimmed;
    let mut total = 0u64;
    loop {
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        let (number, suffix) = rest.split_at(digits);
        let amount = number.parse::<u64>().map_err(|_| invalid())?;
        let factor = match suffix.as_bytes().first() {
            None if rest == trimmed => 1000,
            Some(b's') => 1000,
            Some(b'm') => 60_000,
            Some(b'h') => 3_600_000,
            Some(b'd') => 86_400_000,
            _ => return Err(invalid()),
        };
        total = amount
            .checked_mul(factor)
            .and_then(|ms| total.checked_add(ms))
            .ok_or_else(invalid)?;
        if suffix.len() <= 1 {
            break;
        }
        rest = &suffix[1..];
    }
    Ok(total)
}

pub fn parse_timeout_option(
    input: Option<&str>,
    message: &str,
) -> Result<Option<Duration>, CliError> {
    input
        .filter(|s| !s.is_empty())
        .map(|s| {
            parse_duration_ms(s)
                .map(Duration::from_millis)
                .map_err(|details| CliError::new("INVALID_TIMEOUT", message).with_details(details))
        })
        .transpose()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum KeyValueKind {
    Env,
    Label,
}

pub fn parse_key_values(
    values: &[String],
    kind: KeyValueKind,
) -> Result<BTreeMap<String, String>, CliError> {
    let mut map = BTreeMap::new();
    for value in values {
        let Some((key, val)) = value.split_once('=') else {
            return Err(match kind {
                KeyValueKind::Env => CliError::new(
                    "INVALID_ENV",
                    format!("Invalid environment variable format: {value}"),
                )
                .with_details("Environment variables must be in key=value format"),
                KeyValueKind::Label => {
                    CliError::new("INVALID_LABEL", format!("Invalid label format: {value}"))
                        .with_details("Labels must be in key=value format")
                }
            });
        };
        map.insert(key.to_owned(), val.to_owned());
    }
    Ok(map)
}

pub fn resolve_provider_model(
    provider: Option<&str>,
    model: Option<&str>,
) -> Result<(Option<String>, Option<String>), CliError> {
    let model = model.map(str::trim);
    if model == Some("") {
        return Err(CliError::new("INVALID_MODEL", "--model cannot be empty"));
    }
    let Some(provider) = provider.map(str::trim) else {
        return Ok((None, model.map(str::to_owned)));
    };
    if provider.is_empty() {
        return Err(CliError::new("MISSING_PROVIDER", "Provider is required"));
    }
    let Some((name, inline)) = provider.split_once('/') else {
        return Ok((Some(provider.into()), model.map(str::to_owned)));
    };
    let (name, inline) = (name.trim(), inline.trim());
    if name.is_empty() || inline.is_empty() {
        return Err(
            CliError::new("INVALID_PROVIDER", "Invalid --provider value")
                .with_details("Use --provider <provider> or --provider <provider>/<model>"),
        );
    }
    if let Some(explicit) = model.filter(|m| *m != inline) {
        return Err(CliError::new(
            "CONFLICTING_MODEL_OPTIONS",
            "Conflicting model values provided",
        )
        .with_details(format!(
            "--provider specifies model {inline}, but --model specifies {explicit}"
        )));
    }
    Ok((Some(name.into()), Some(inline.into())))
}

pub fn validate_thinking(value: Option<&str>) -> Result<Option<String>, CliError> {
    match value.map(str::trim) {
        Some("") => Err(CliError::new("INVALID_THINKING_OPTION","--thinking cannot be empty").with_details(r#"Provide a thinking option ID. Use "paseo provider models <provider> --thinking" to list valid IDs."#)),
        trimmed => Ok(trimmed.map(str::to_owned))
    }
}

#[derive(Clone, Copy)]
enum ImageCommand {
    Run,
    Send,
}

fn image_mime(ext: &str, command: ImageCommand) -> &'static str {
    match ext {
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "jpg" | "jpeg" | "jpe" => "image/jpeg",
        _ if matches!(command, ImageCommand::Send) => "image/jpeg",
        // mime-db 1.52.0 and 1.54.0, preferring registered types for duplicates.
        "exr" => "image/aces",
        "apng" => "image/apng",
        "avci" => "image/avci",
        "avcs" => "image/avcs",
        "avif" => "image/avif",
        "bmp" | "dib" => "image/bmp",
        "cgm" => "image/cgm",
        "drle" => "image/dicom-rle",
        "dpx" => "image/dpx",
        "emf" => "image/emf",
        "fits" => "image/fits",
        "g3" => "image/g3fax",
        "heic" => "image/heic",
        "heics" => "image/heic-sequence",
        "heif" => "image/heif",
        "heifs" => "image/heif-sequence",
        "hej2" => "image/hej2k",
        "hsj2" => "image/hsj2",
        "ief" => "image/ief",
        "jaii" => "image/jaii",
        "jais" => "image/jais",
        "jls" => "image/jls",
        "jp2" | "jpg2" => "image/jp2",
        "jph" => "image/jph",
        "jhc" => "image/jphc",
        "jpm" | "jpgm" => "image/jpm",
        "jpx" | "jpf" => "image/jpx",
        "jxl" => "image/jxl",
        "jxr" => "image/jxr",
        "jxra" => "image/jxra",
        "jxrs" => "image/jxrs",
        "jxs" => "image/jxs",
        "jxsc" => "image/jxsc",
        "jxsi" => "image/jxsi",
        "jxss" => "image/jxss",
        "ktx" => "image/ktx",
        "ktx2" => "image/ktx2",
        "jfif" => "image/pjpeg",
        "btif" | "btf" => "image/prs.btif",
        "pti" => "image/prs.pti",
        "sgi" => "image/sgi",
        "svg" | "svgz" => "image/svg+xml",
        "t38" => "image/t38",
        "tif" | "tiff" => "image/tiff",
        "tfx" => "image/tiff-fx",
        "psd" => "image/vnd.adobe.photoshop",
        "azv" => "image/vnd.airzip.accelerator.azv",
        "uvi" | "uvvi" | "uvg" | "uvvg" => "image/vnd.dece.graphic",
        "djvu" | "djv" => "image/vnd.djvu",
        "sub" => "image/vnd.dvb.subtitle",
        "dwg" => "image/vnd.dwg",
        "dxf" => "image/vnd.dxf",
        "fbs" => "image/vnd.fastbidsheet",
        "fpx" => "image/vnd.fpx",
        "fst" => "image/vnd.fst",
        "mmr" => "image/vnd.fujixerox.edmics-mmr",
        "rlc" => "image/vnd.fujixerox.edmics-rlc",
        "ico" => "image/vnd.microsoft.icon",
        "dds" => "image/vnd.ms-dds",
        "mdi" => "image/vnd.ms-modi",
        "wdp" | "hdp" => "image/vnd.ms-photo",
        "npx" => "image/vnd.net-fpx",
        "b16" => "image/vnd.pco.b16",
        "tap" => "image/vnd.tencent.tap",
        "vtf" => "image/vnd.valve.source.texture",
        "wbmp" => "image/vnd.wap.wbmp",
        "xif" => "image/vnd.xiff",
        "pcx" => "image/vnd.zbrush.pcx",
        "wmf" => "image/wmf",
        "3ds" => "image/x-3ds",
        "dng" => "image/x-adobe-dng",
        "ras" => "image/x-cmu-raster",
        "cmx" => "image/x-cmx",
        "fh" | "fhc" | "fh4" | "fh5" | "fh7" => "image/x-freehand",
        "jng" => "image/x-jng",
        "sid" => "image/x-mrsid-image",
        "pic" | "pct" => "image/x-pict",
        "pnm" => "image/x-portable-anymap",
        "pbm" => "image/x-portable-bitmap",
        "pgm" => "image/x-portable-graymap",
        "ppm" => "image/x-portable-pixmap",
        "rgb" => "image/x-rgb",
        "tga" => "image/x-tga",
        "xbm" => "image/x-xbitmap",
        "xpm" => "image/x-xpixmap",
        "xwd" => "image/x-xwindowdump",
        "txt" | "text" | "log" => "text/plain",
        "html" | "htm" => "text/html",
        "csv" => "text/csv",
        "md" => "text/markdown",
        "json" => "application/json",
        "pdf" => "application/pdf",
        "xml" => "application/xml",
        "zip" => "application/zip",
        _ => "application/octet-stream",
    }
}

fn read_images(
    paths: &[String],
    base: &Path,
    command: ImageCommand,
) -> Result<Vec<ImageAttachment>, CliError> {
    paths
        .iter()
        .map(|path| {
            let failure = |reason: String| {
                let msg = format!("Failed to read image {path}: {reason}");
                match command {
                    ImageCommand::Run => CliError::new(
                        "AGENT_CREATE_FAILED",
                        format!("Failed to create agent: {msg}"),
                    ),
                    ImageCommand::Send => CliError::new("IMAGE_READ_ERROR", msg),
                }
            };
            let resolved = base.join(path);
            let bytes = std::fs::read(&resolved).map_err(|e| failure(e.to_string()))?;
            let ext = resolved
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
            let mime = image_mime(&ext, command);
            if !mime.starts_with("image/") {
                return Err(failure(format!(
                    "File is not an image: {path} (detected type: {mime})"
                )));
            }
            Ok(ImageAttachment {
                data: STANDARD.encode(bytes),
                mime_type: mime.into(),
            })
        })
        .collect()
}

pub fn read_run_images(paths: &[String], base: &Path) -> Result<Vec<ImageAttachment>, CliError> {
    read_images(paths, base, ImageCommand::Run)
}
pub fn read_send_images(paths: &[String], base: &Path) -> Result<Vec<ImageAttachment>, CliError> {
    read_images(paths, base, ImageCommand::Send)
}

fn truncate(text: &str, limit: usize, keep: usize) -> String {
    if text.chars().nth(limit).is_some() {
        text.chars().take(keep).chain("...".chars()).collect()
    } else {
        text.to_owned()
    }
}

// Upstream's isLikelyExternalToolName. Timeline items don't expose item.mcp.
fn external_tool_display(name: &str) -> Option<String> {
    let name = name.trim();
    let speak = name
        .rsplit(|c: char| !c.is_ascii_alphanumeric())
        .find(|token| !token.is_empty())
        .is_some_and(|token| token.eq_ignore_ascii_case("speak"));
    if name.contains(['.', ':', '/']) || (speak && name.contains("__")) {
        return Some(name.to_owned());
    }
    if speak {
        let mut label = name
            .split(['_', '-', ' '])
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();
        if let Some(first) = label.get_mut(..1) {
            first.make_ascii_uppercase();
        }
        return Some(label);
    }
    // A two-part custom name only qualifies if its suffix contains an underscore.
    let mut parts = name.split("__").filter(|s| !s.is_empty());
    let second = parts.nth(1)?;
    (second.contains('_') || parts.next().is_some()).then(|| name.to_owned())
}

// Approximate upstream display from typed details, without provider metadata
// overrides or cwd shortening. Unknown tools use common input keys or JSON.
fn tool_line(name: &str, detail: &ToolCallDetail) -> String {
    use ToolCallDetail::*;
    let fallback;
    let (display, summary): (&str, &str) = match detail {
        Shell { command, .. } => ("Shell", command),
        Read { file_path, .. } => ("Read", file_path),
        Edit { file_path, .. } => ("Edit", file_path),
        Write { file_path, .. } => ("Write", file_path),
        Search(search) => ("Search", &search.query),
        Fetch(fetch) => ("Fetch", &fetch.url),
        WorktreeSetup { branch_name, .. } => ("Worktree setup", branch_name),
        SubAgent {
            sub_agent_type,
            description,
            ..
        } => (
            sub_agent_type.as_deref().unwrap_or("Task"),
            description.as_deref().unwrap_or_default(),
        ),
        PlainText { label, .. } => (name, label.as_deref().unwrap_or_default()),
        Plan { .. } => ("Plan", ""),
        Unknown { input, .. } => {
            if let Some(display) = external_tool_display(name) {
                return format!("[{display}] {}", truncate(&input.to_string(), 400, 400));
            }
            let hint = [
                "command",
                "file_path",
                "filePath",
                "path",
                "pattern",
                "query",
                "url",
                "description",
            ]
            .iter()
            .find_map(|key| input.get(*key)?.as_str().filter(|s| !s.trim().is_empty()));
            if let Some(text) = hint {
                (name, text)
            } else if input.is_null() {
                (name, "")
            } else {
                fallback = input.to_string();
                (name, &fallback)
            }
        }
    };
    let summary = summary.split_whitespace().collect::<Vec<_>>().join(" ");
    if summary.is_empty() {
        format!("[{display}]")
    } else {
        format!("[{display}] {}", truncate(&summary, 200, 197))
    }
}

pub fn format_recent_activity(entries: &[AgentTimelineEntry]) -> Option<String> {
    format_activity(
        entries[entries.len().saturating_sub(5)..]
            .iter()
            .map(|entry| &entry.item),
    )
}

pub fn format_activity<'a>(
    items: impl IntoIterator<Item = &'a AgentTimelineItem>,
) -> Option<String> {
    use AgentTimelineItem::*;
    let mut lines = Vec::new();
    for item in items {
        match item {
            UserMessage { text, .. } if !text.trim().is_empty() => {
                lines.push(format!("[User] {}", text.trim()))
            }
            AssistantMessage { text, .. } if !text.trim().is_empty() => {
                lines.push(text.trim().into())
            }
            Reasoning { text } if !text.trim().is_empty() => {
                lines.push(format!("[Thought] {}", text.trim()))
            }
            ToolCall {
                agent_message: Some(msg),
                ..
            } if msg.event == AgentMessageEvent::Message => {
                let sender = msg
                    .sender
                    .title
                    .as_deref()
                    .unwrap_or(msg.sender.id.as_str());
                lines.push(format!("[Message received] {sender}"));
                if !msg.text.trim().is_empty() {
                    lines.push(msg.text.trim().to_owned());
                }
            }
            ToolCall { name, detail, .. } => lines.push(tool_line(name, detail)),
            Todo { items } => {
                lines.push("[Tasks]".into());
                for item in items {
                    let check = if item.completed { "x" } else { " " };
                    lines.push(format!("- [{check}] {}", item.text));
                }
            }
            Error { message } if !message.trim().is_empty() => {
                lines.push(format!("[Error] {message}"))
            }
            Compaction {
                status: CompactionStatus::Completed,
                ..
            } => lines.push("[Compacted]".into()),
            ProviderSwitch {
                from_provider,
                to_provider,
                ..
            } => lines.push(format!(
                "[Switched provider: {from_provider} -> {to_provider}]"
            )),
            _ => {}
        }
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

pub fn wait_timeout_message(agent_id: &str, timeout: Option<Duration>) -> String {
    let base = match timeout {
        Some(duration) => {
            let seconds = duration.as_secs();
            let unit = if seconds == 1 { "second" } else { "seconds" };
            format!("Agent did not finish within {seconds} {unit}.")
        }
        None => "Agent wait timed out.".into(),
    };
    format!("{base} Run `paseo wait {agent_id}` again to keep waiting.")
}

pub fn permission_message(kind: Option<&str>) -> String {
    let base = "Agent is waiting for permission";
    match kind {
        Some(kind) => format!("{base}: {kind}"),
        None => base.into(),
    }
}

pub fn append_activity(base: String, transcript: Option<&str>) -> String {
    match transcript.filter(|s| !s.trim().is_empty()) {
        Some(text) => format!("{base}\nLast 5 activity items:\n{text}"),
        None => base,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn run_image_extensions_keep_send_jpeg_fallback() {
        for (ext, mime) in [
            ("ppm", "image/x-portable-pixmap"),
            ("svgz", "image/svg+xml"),
            ("dds", "image/vnd.ms-dds"),
            ("hdp", "image/vnd.ms-photo"),
            ("jxr", "image/jxr"),
        ] {
            assert_eq!(image_mime(ext, ImageCommand::Run), mime);
            assert_eq!(image_mime(ext, ImageCommand::Send), "image/jpeg");
        }
    }

    #[test]
    fn duration_grammar() {
        for (s, ms) in [
            ("30", 30000),
            ("30s", 30000),
            ("5m", 300000),
            ("1h", 3600000),
            ("1d", 86400000),
            ("2h30m", 9000000),
            ("1m30s", 90000),
            ("1s1m1s", 62000),
            (" 5m ", 300000),
            ("0s1m", 60000),
        ] {
            assert_eq!(parse_duration_ms(s), Ok(ms), "{s}");
        }
        for s in ["0", "0s", "0h0m"] {
            assert_eq!(
                parse_duration_ms(s).unwrap_err(),
                "Timeout must be positive"
            );
        }
        for s in [
            "",
            "  ",
            "-1",
            "+1",
            "1.5m",
            "500ms",
            "1H",
            "1h 30m",
            "1h30",
            "1.5",
            " 2X ",
            "18446744073709551615d",
        ] {
            assert_eq!(
                parse_duration_ms(s).unwrap_err(),
                format!("Invalid duration format: {s}. Use formats like: 5m, 30s, 1h, 2h30m, 1d")
            );
        }
        for s in [None, Some("")] {
            assert_eq!(parse_timeout_option(s, "unused"), Ok(None));
        }
        assert_eq!(
            parse_timeout_option(Some("1m"), "unused"),
            Ok(Some(Duration::from_secs(60)))
        );
        let msg = "Invalid wait timeout value";
        assert_eq!(
            parse_timeout_option(Some(" "), msg),
            Err(CliError::new("INVALID_TIMEOUT", msg)
                .with_details(parse_duration_ms(" ").unwrap_err()))
        );
    }

    #[test]
    fn key_values() {
        for (kind, code, details) in [
            (
                KeyValueKind::Env,
                "INVALID_ENV",
                "Environment variables must be in key=value format",
            ),
            (
                KeyValueKind::Label,
                "INVALID_LABEL",
                "Labels must be in key=value format",
            ),
        ] {
            let map = parse_key_values(
                &["A=1", "B=x=y", "A=2", "empty=", "=value", " a = b "].map(String::from),
                kind,
            )
            .unwrap();
            assert_eq!(map["A"], "2");
            assert_eq!(map["B"], "x=y");
            assert_eq!(map["empty"], "");
            assert_eq!(map[""], "value");
            assert_eq!(map[" a "], " b ");
            let err = parse_key_values(&["bad".into()], kind).unwrap_err();
            assert_eq!(err.code, code);
            assert_eq!(err.details.as_deref(), Some(details));
        }
    }

    #[test]
    fn provider_model_and_thinking() {
        assert_eq!(
            resolve_provider_model(None, Some(" m ")),
            Ok((None, Some("m".into())))
        );
        for provider in ["", "  "] {
            assert_eq!(
                resolve_provider_model(Some(provider), None),
                Err(CliError::new("MISSING_PROVIDER", "Provider is required"))
            );
        }
        for provider in [" openrouter ", " openrouter / vendor/model "] {
            assert_eq!(
                resolve_provider_model(Some(provider), Some(" vendor/model ")),
                Ok((Some("openrouter".into()), Some("vendor/model".into())))
            );
        }
        assert_eq!(
            resolve_provider_model(Some("codex/gpt"), None),
            Ok((Some("codex".into()), Some("gpt".into())))
        );
        for (provider, model, code) in [
            ("/m", None, "INVALID_PROVIDER"),
            ("p/ ", None, "INVALID_PROVIDER"),
            ("p", Some(" "), "INVALID_MODEL"),
            ("p/m", Some("x"), "CONFLICTING_MODEL_OPTIONS"),
        ] {
            assert_eq!(
                resolve_provider_model(Some(provider), model)
                    .unwrap_err()
                    .code,
                code
            );
        }
        assert_eq!(validate_thinking(None), Ok(None));
        assert_eq!(
            validate_thinking(Some(" custom ")),
            Ok(Some("custom".into()))
        );
        assert_eq!(
            validate_thinking(Some("  ")).unwrap_err().code,
            "INVALID_THINKING_OPTION"
        );
    }

    #[test]
    fn image_rules() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        let paths = [
            "a.PNG", "b.jpg", "c.JPEG", "d.gif", "e.WebP", "f.svg", "g.heic",
        ]
        .map(String::from);
        for (i, path) in paths.iter().enumerate() {
            std::fs::write(base.join(path), [i as u8]).unwrap();
        }
        let run = read_run_images(&paths, base).unwrap();
        assert_eq!(
            run.iter()
                .map(|img| img.mime_type.as_str())
                .collect::<Vec<_>>(),
            [
                "image/png",
                "image/jpeg",
                "image/jpeg",
                "image/gif",
                "image/webp",
                "image/svg+xml",
                "image/heic"
            ]
        );
        assert_eq!(run[1].data, "AQ==");
        let send = read_send_images(&paths, base).unwrap();
        assert_eq!(send[..5], run[..5]);
        assert_eq!(send[5].mime_type, "image/jpeg");
        for (path, mime) in [
            ("a.txt", "text/plain"),
            ("a.zzz", "application/octet-stream"),
        ] {
            std::fs::write(base.join(path), [255]).unwrap();
            let err = read_run_images(&[path.into()], base).unwrap_err();
            assert_eq!(
                err,
                CliError::new(
                    "AGENT_CREATE_FAILED",
                    format!(
                        "Failed to create agent: Failed to read image {path}: File is not an image: {path} (detected type: {mime})"
                    )
                )
            );
            assert_eq!(
                read_send_images(&[path.into()], base).unwrap()[0].mime_type,
                "image/jpeg"
            );
        }
        let missing = ["missing.txt".into()];
        assert_eq!(
            read_run_images(&missing, base).unwrap_err().code,
            "AGENT_CREATE_FAILED"
        );
        assert_eq!(
            read_send_images(&missing, base).unwrap_err().code,
            "IMAGE_READ_ERROR"
        );
    }

    fn entry(item: serde_json::Value) -> AgentTimelineEntry {
        AgentTimelineEntry {
            provider: "claude".into(),
            item: serde_json::from_value(item).unwrap(),
            turn_id: None,
            timestamp: String::new(),
            seq_start: 0,
            seq_end: 0,
            source_seq_ranges: vec![],
            collapsed: vec![],
            turn_metrics: None,
        }
    }

    #[test]
    fn activity_window() {
        let entries = [
            entry(json!({"type":"assistant_message","text":"older"})),
            entry(json!({"type":"user_message","text":" hi "})),
            entry(json!({"type":"reasoning","text":" hmm "})),
            entry(json!({"type":"assistant_message","text":" ok "})),
            entry(
                json!({"type":"todo","items":[{"text":"one","completed":true},{"text":"two","completed":false}]}),
            ),
            entry(json!({"type":"assistant_message","text":"  "})),
        ];
        assert_eq!(
            format_recent_activity(&entries).as_deref(),
            Some("[User] hi\n[Thought] hmm\nok\n[Tasks]\n- [x] one\n- [ ] two")
        );
        assert_eq!(format_recent_activity(&entries[5..]), None);
        assert_eq!(format_recent_activity(&[]), None);
    }

    #[test]
    fn external_preview_preserves_input_before_summary_rules() {
        let input = json!({"query":"two  words", "filters":["open"]});
        let detail = ToolCallDetail::Unknown {
            input: input.clone(),
            output: json!(null),
        };
        for name in [
            "mcp__docs__search",
            "docs.search",
            "docs:search",
            "docs/search",
            "docs__search_all",
        ] {
            assert_eq!(tool_line(name, &detail), format!("[{name}] {input}"));
        }
        assert_eq!(tool_line("speak", &detail), format!("[Speak] {input}"));
        assert_eq!(
            tool_line("custom__search", &detail),
            "[custom__search] two words"
        );
    }

    #[test]
    fn external_json_and_known_summary_have_separate_limits() {
        for len in [400, 401] {
            let input = json!("界".repeat(len - 2));
            let expected = if len == 400 {
                input.to_string()
            } else {
                format!("\"{}...", "界".repeat(399))
            };
            let detail = ToolCallDetail::Unknown {
                input,
                output: json!(null),
            };
            assert_eq!(
                tool_line("docs.search", &detail),
                format!("[docs.search] {expected}")
            );
        }
        let known = ToolCallDetail::PlainText {
            label: Some("x".repeat(201)),
            text: None,
            icon: None,
        };
        assert_eq!(
            tool_line("docs.search", &known),
            format!("[docs.search] {}...", "x".repeat(197))
        );
    }

    #[test]
    fn tool_summaries() {
        let unknown = |input| ToolCallDetail::Unknown {
            input,
            output: serde_json::Value::Null,
        };
        assert_eq!(
            tool_line("Bash", &unknown(json!({"command":" echo\n   hello "}))),
            "[Bash] echo hello"
        );
        assert_eq!(
            tool_line("Custom", &unknown(json!({"a":1}))),
            r#"[Custom] {"a":1}"#
        );
        assert_eq!(
            tool_line("Read", &unknown(json!({"file_path":"界".repeat(201)}))),
            format!("[Read] {}...", "界".repeat(197))
        );
    }

    #[test]
    fn wait_messages() {
        for (ms, expected) in [
            (Some(1999), "Agent did not finish within 1 second."),
            (Some(90000), "Agent did not finish within 90 seconds."),
            (None, "Agent wait timed out."),
        ] {
            assert_eq!(
                wait_timeout_message("abc", ms.map(Duration::from_millis)),
                format!("{expected} Run `paseo wait abc` again to keep waiting.")
            );
        }
        assert_eq!(permission_message(None), "Agent is waiting for permission");
        assert_eq!(
            permission_message(Some("edit")),
            "Agent is waiting for permission: edit"
        );
        assert_eq!(
            append_activity("idle".into(), Some("ok")),
            "idle\nLast 5 activity items:\nok"
        );
        assert_eq!(append_activity("idle".into(), None), "idle");
    }
}
