use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use crate::output::CliError;
use base64::{Engine, engine::general_purpose::STANDARD};
use paseo_core::Utf16Text;
use paseo_protocol::{AgentActiveTurnBehavior, AgentTimelineEntry, ImageAttachment};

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

pub fn format_recent_activity(entries: Vec<AgentTimelineEntry>) -> Utf16Text {
    super::agent_activity::preview_utf16(entries.into_iter().map(|entry| entry.item).collect())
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

pub fn append_activity(base: &str, transcript: Option<&Utf16Text>) -> Utf16Text {
    match transcript.filter(|s| !s.lossy().trim().is_empty()) {
        Some(text) => {
            let mut units: Vec<u16> = base.encode_utf16().collect();
            units.extend("\nLast 5 activity items:\n".encode_utf16());
            units.extend_from_slice(text.units());
            Utf16Text::from_units(units)
        }
        None => Utf16Text::from(base),
    }
}

pub fn render_status_yaml(
    agent_id: &str,
    status: &str,
    message: &Utf16Text,
    behavior: Option<AgentActiveTurnBehavior>,
) -> Result<String, CliError> {
    let mut value = serde_json::json!({"agentId": agent_id, "status": status});
    if let Some(behavior) = behavior {
        value["activeTurnBehavior"] = serde_json::json!(behavior);
    }
    if !has_unpaired_surrogate(message.units()) {
        value["message"] = message.lossy().into();
        return crate::output::render_structured(&value, crate::output::OutputFormat::Yaml);
    }
    let behavior_text = value
        .get("activeTurnBehavior")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let mut suffix = 0_u32;
    let placeholder = loop {
        let candidate = format!("PASEOUTF16MESSAGE{suffix}");
        if ![agent_id, status, behavior_text.as_str()]
            .iter()
            .any(|text| text.contains(&candidate))
        {
            break candidate;
        }
        suffix += 1;
    };
    value["message"] = serde_json::Value::String(placeholder.clone());
    let rendered = crate::output::render_structured(&value, crate::output::OutputFormat::Yaml)?;
    let escaped = yaml_double_quoted(message.units(), "message:".len() + 1);
    Ok(rendered.replacen(&placeholder, &escaped, 1))
}

fn has_unpaired_surrogate(units: &[u16]) -> bool {
    let mut index = 0;
    while index < units.len() {
        let unit = units[index];
        if (0xd800..=0xdbff).contains(&unit) {
            if index + 1 < units.len() && (0xdc00..=0xdfff).contains(&units[index + 1]) {
                index += 2;
                continue;
            }
            return true;
        }
        if (0xdc00..=0xdfff).contains(&unit) {
            return true;
        }
        index += 1;
    }
    false
}

/// Matches JSON.stringify for a UTF-16 string with lone surrogates escaped as `\udxxx`.
fn json_stringify_units(units: &[u16]) -> Vec<u16> {
    fn push_ascii(out: &mut Vec<u16>, text: &str) {
        out.extend(text.encode_utf16());
    }
    let mut out = Vec::with_capacity(units.len() + 2);
    out.push(b'"' as u16);
    let mut index = 0;
    while index < units.len() {
        let unit = units[index];
        match unit {
            0x22 => push_ascii(&mut out, "\\\""),
            0x5c => push_ascii(&mut out, "\\\\"),
            0x08 => push_ascii(&mut out, "\\b"),
            0x09 => push_ascii(&mut out, "\\t"),
            0x0a => push_ascii(&mut out, "\\n"),
            0x0c => push_ascii(&mut out, "\\f"),
            0x0d => push_ascii(&mut out, "\\r"),
            0x00..=0x1f => push_ascii(&mut out, &format!("\\u{unit:04x}")),
            0xd800..=0xdbff => {
                if let Some(&low) = units
                    .get(index + 1)
                    .filter(|&&low| (0xdc00..=0xdfff).contains(&low))
                {
                    out.push(unit);
                    out.push(low);
                    index += 2;
                    continue;
                }
                push_ascii(&mut out, &format!("\\u{unit:04x}"));
            }
            0xdc00..=0xdfff => push_ascii(&mut out, &format!("\\u{unit:04x}")),
            _ => out.push(unit),
        }
        index += 1;
    }
    out.push(b'"' as u16);
    out
}

/// Port of the `yaml` npm package's double-quoted string serializer (default options),
/// including its folding rules, so upstream output formatting is preserved.
fn yaml_double_quoted(units: &[u16], indent_at_start: usize) -> String {
    const MIN_MULTI_LINE_LENGTH: usize = 40;
    let json = json_stringify_units(units);
    let mut out: Vec<u16> = Vec::new();
    let mut start = 0_usize;
    let mut index = 0_usize;
    let mut ch = json.get(index).copied().unwrap_or(0);
    while ch != 0 {
        let mut current = ch;
        if current == b' ' as u16
            && json.get(index + 1) == Some(&(b'\\' as u16))
            && json.get(index + 2) == Some(&(b'n' as u16))
        {
            out.extend_from_slice(&json[start..index]);
            out.extend("\\ ".encode_utf16());
            index += 1;
            start = index;
            current = b'\\' as u16;
        }
        if current == b'\\' as u16 {
            match json.get(index + 1).copied() {
                Some(next) if next == b'u' as u16 => {
                    out.extend_from_slice(&json[start..index]);
                    let code = String::from_utf16_lossy(&json[index + 2..index + 6]);
                    match code.as_str() {
                        "0000" => out.extend("\\0".encode_utf16()),
                        "0007" => out.extend("\\a".encode_utf16()),
                        "000b" => out.extend("\\v".encode_utf16()),
                        "001b" => out.extend("\\e".encode_utf16()),
                        "0085" => out.extend("\\N".encode_utf16()),
                        "00a0" => out.extend("\\_".encode_utf16()),
                        "2028" => out.extend("\\L".encode_utf16()),
                        "2029" => out.extend("\\P".encode_utf16()),
                        _ if code.starts_with("00") => {
                            out.extend("\\x".encode_utf16());
                            out.extend(code[2..].encode_utf16());
                        }
                        _ => out.extend_from_slice(&json[index..index + 6]),
                    }
                    index += 5;
                    start = index + 1;
                }
                Some(next) if next == b'n' as u16 => {
                    if json.get(index + 2) == Some(&(b'"' as u16))
                        || json.len() < MIN_MULTI_LINE_LENGTH
                    {
                        index += 1;
                    } else {
                        out.extend_from_slice(&json[start..index]);
                        out.extend("\n\n".encode_utf16());
                        while json.get(index + 2) == Some(&(b'\\' as u16))
                            && json.get(index + 3) == Some(&(b'n' as u16))
                            && json.get(index + 4) != Some(&(b'"' as u16))
                        {
                            out.push(b'\n' as u16);
                            index += 2;
                        }
                        out.extend("  ".encode_utf16());
                        if json.get(index + 2) == Some(&(b' ' as u16)) {
                            out.push(b'\\' as u16);
                        }
                        index += 1;
                        start = index + 1;
                    }
                }
                _ => index += 1,
            }
        }
        index += 1;
        ch = json.get(index).copied().unwrap_or(0);
    }
    if start != 0 {
        out.extend_from_slice(&json[start..]);
    } else {
        out = json;
    }
    let folded = fold_flow_quoted(&out, 80, 20, indent_at_start);
    String::from_utf16_lossy(&folded)
}

// Keep a surrogate pair on one side of the fold so lossy conversion cannot turn it into U+FFFD.
fn fold_outside_surrogate_pair(text: &[u16], fold: isize) -> isize {
    if fold > 1 {
        let position = fold as usize;
        if position + 1 < text.len()
            && (0xd800..=0xdbff).contains(&text[position])
            && (0xdc00..=0xdfff).contains(&text[position + 1])
        {
            return fold - 1;
        }
    }
    fold
}

fn fold_flow_quoted(
    text: &[u16],
    line_width: usize,
    min_content_width: usize,
    indent_at_start: usize,
) -> Vec<u16> {
    let indent: Vec<u16> = "  ".encode_utf16().collect();
    let mut min_content_width = min_content_width;
    if line_width == 0 || line_width < min_content_width {
        if line_width == 0 {
            return text.to_vec();
        }
        min_content_width = 0;
    }
    let end_step = (1 + min_content_width).max(1 + line_width - indent.len());
    if text.len() <= end_step {
        return text.to_vec();
    }
    let mut folds: Vec<isize> = Vec::new();
    let mut escaped_folds: Vec<isize> = Vec::new();
    let mut end = (line_width - indent.len()) as isize;
    if indent_at_start > line_width - 2.max(min_content_width) {
        folds.push(0);
    } else {
        end = (line_width - indent_at_start) as isize;
    }
    let mut split: Option<isize> = None;
    let mut prev: Option<u16> = None;
    let mut index: isize = -1;
    let mut esc_start: isize = -1;
    let mut esc_end: isize = -1;
    loop {
        index += 1;
        let position = index as usize;
        let Some(mut ch) = text.get(position).copied().filter(|&unit| unit != 0) else {
            break;
        };
        if ch == b'\\' as u16 {
            esc_start = index;
            index += match text.get(position + 1).copied() {
                Some(c) if c == b'x' as u16 => 3,
                Some(c) if c == b'u' as u16 => 5,
                Some(c) if c == b'U' as u16 => 9,
                _ => 1,
            };
            esc_end = index;
        }
        if ch == b'\n' as u16 {
            end = index + indent.len() as isize + end_step as isize;
            split = None;
        } else {
            if ch == b' ' as u16
                && prev.is_some_and(|p| p != b' ' as u16 && p != b'\n' as u16 && p != b'\t' as u16)
                && text
                    .get(position + 1)
                    .is_some_and(|&n| n != b' ' as u16 && n != b'\n' as u16 && n != b'\t' as u16)
            {
                split = Some(index);
            }
            if index >= end {
                if let Some(fold) = split {
                    folds.push(fold);
                    end = fold + end_step as isize;
                    split = None;
                } else {
                    while prev == Some(b' ' as u16) || prev == Some(b'\t' as u16) {
                        prev = Some(ch);
                        index += 1;
                        ch = text.get(index as usize).copied().unwrap_or(0);
                    }
                    let fold = if index > esc_end + 1 {
                        index - 2
                    } else {
                        esc_start - 1
                    };
                    let fold = fold_outside_surrogate_pair(text, fold);
                    if escaped_folds.contains(&fold) {
                        return text.to_vec();
                    }
                    folds.push(fold);
                    escaped_folds.push(fold);
                    end = fold + end_step as isize;
                    split = None;
                }
            }
        }
        prev = Some(ch);
    }
    if folds.is_empty() {
        return text.to_vec();
    }
    let mut out: Vec<u16> = Vec::new();
    if folds[0] > 0 {
        out.extend_from_slice(&text[..folds[0] as usize]);
    }
    for (position, &fold) in folds.iter().enumerate() {
        let slice_end = folds
            .get(position + 1)
            .copied()
            .filter(|&next| next != 0)
            .map_or(text.len(), |next| next as usize)
            .min(text.len());
        if fold == 0 {
            out.clear();
            out.extend("\n".encode_utf16());
            out.extend_from_slice(&indent);
            out.extend_from_slice(&text[..slice_end]);
        } else {
            if escaped_folds.contains(&fold) {
                out.push(text[fold as usize]);
                out.push(b'\\' as u16);
            }
            out.extend("\n".encode_utf16());
            out.extend_from_slice(&indent);
            let from = (fold + 1).max(0) as usize;
            if from < slice_end {
                out.extend_from_slice(&text[from..slice_end]);
            }
        }
    }
    out
}

pub fn render_status_json(
    agent_id: &str,
    status: &str,
    message: &Utf16Text,
    behavior: Option<AgentActiveTurnBehavior>,
) -> String {
    let quote =
        |value: &str| serde_json::to_string(value).expect("serializing a string is infallible");
    let mut fields = vec![("agentId", quote(agent_id)), ("status", quote(status))];
    if let Some(behavior) = behavior {
        fields.push((
            "activeTurnBehavior",
            serde_json::to_string(&behavior).expect("serializing a string is infallible"),
        ));
    }
    fields.push(("message", message.to_json_string()));
    let mut rendered = String::from("{");
    for (index, (key, value)) in fields.iter().enumerate() {
        rendered.push_str(if index == 0 { "\n  " } else { ",\n  " });
        rendered.push_str(&quote(key));
        rendered.push_str(": ");
        rendered.push_str(value);
    }
    rendered.push_str("\n}");
    rendered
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
            format_recent_activity(entries.to_vec()),
            "[User] hi\n[Thought] hmm\nok\n[Tasks]\n- [x] one\n- [ ] two"
        );
        assert_eq!(
            format_recent_activity(entries[5..].to_vec()),
            "No activity to display."
        );
        assert_eq!(format_recent_activity(vec![]), "No activity to display.");
    }

    #[test]
    fn yaml_status_preserves_lone_surrogates_like_upstream_yaml() {
        let mut units: Vec<u16> = "a\"b\\c\td\nd".encode_utf16().collect();
        units.push(0xd800);
        units.extend("e".encode_utf16());
        let message = Utf16Text::from_units(units);
        assert_eq!(
            render_status_yaml("abc", "idle", &message, None).unwrap(),
            "agentId: abc\nstatus: idle\nmessage: \"a\\\"b\\\\c\\td\\nd\\ud800e\"\n"
        );
        let mut long: Vec<u16> = "Agent is idle.\nLast 5 activity items:\n[docs.search] "
            .encode_utf16()
            .collect();
        long.extend("x".repeat(100).encode_utf16());
        long.push(0xd83d);
        long.extend("...".encode_utf16());
        let long = Utf16Text::from_units(long);
        assert_eq!(
            render_status_yaml("abc", "idle", &long, None).unwrap(),
            "agentId: abc\nstatus: idle\nmessage: \"Agent is idle.\n\n  Last 5 activity items:\n\n  [docs.search]\n  xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\\\n  xxxxxxxxxxxxxxxxxxxxxxx\\ud83d...\"\n"
        );
    }

    #[test]
    fn fold_does_not_split_surrogate_pair() {
        // 1 quote + 68 chars puts the emoji's high surrogate at index 69, where the fold lands.
        let mut text: Vec<u16> = "\"".encode_utf16().collect();
        text.extend("x".repeat(68).encode_utf16());
        text.extend("😀".encode_utf16());
        text.extend("y".repeat(40).encode_utf16());
        text.push(0xd800);
        text.push(b'"' as u16);
        let folded = fold_flow_quoted(&text, 80, 20, 9);
        let rendered = String::from_utf16_lossy(&folded);
        assert!(rendered.contains('😀'), "{rendered:?}");
        assert_eq!(rendered.matches('\u{fffd}').count(), 1, "{rendered:?}");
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
        let ok = Utf16Text::from("ok");
        assert_eq!(
            append_activity("idle", Some(&ok)),
            "idle\nLast 5 activity items:\nok"
        );
        assert_eq!(append_activity("idle", None), "idle");
    }
}
