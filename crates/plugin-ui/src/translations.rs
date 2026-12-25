//! `defineTranslations` and what resolves its messages, as upstream's `translations.tsx` does
//! with i18next.

use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap};

use boa_engine::object::builtins::{JsArray, JsFunction};
use boa_engine::object::{JsObject, ObjectInitializer};
use boa_engine::property::{Attribute, PropertyDescriptor, PropertyKey};
use boa_engine::{
    Context, JsError, JsNativeError, JsResult, JsString, JsValue, NativeFunction, js_string,
};
use icu_collator::options::{AlternateHandling, CaseLevel, CollatorOptions, Strength};
use icu_collator::preferences::{CollationCaseFirst, CollationNumericOrdering};
use icu_collator::{Collator, CollatorBorrowed, CollatorPreferences};
use icu_locale_core::Locale;

use crate::host::{HostStateHandle, type_error};

/// How deep `$t()` may refer to further messages.
const MAX_NESTING: usize = 10;
const PLURAL_FORMS: [&str; 6] = ["zero", "one", "two", "few", "many", "other"];

fn error(message: impl Into<String>) -> JsError {
    JsNativeError::error().with_message(message.into()).into()
}

pub(crate) fn presenting_locale(context: &Context) -> JsResult<String> {
    Ok(HostStateHandle::get(context)?.0.borrow().locale.clone())
}

// ---------------------------------------------------------------------------
// Definitions
// ---------------------------------------------------------------------------

pub(crate) fn define_translations(
    _: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let definition = args
        .first()
        .and_then(JsValue::as_object)
        .ok_or_else(|| type_error("defineTranslations expects a definition object"))?;
    let resources = definition.get(js_string!("resources"), context)?;
    let english = validate_resources(&resources, context)?;
    let message = NativeFunction::from_copy_closure_with_captures(
        |_, args, (resources, english), context| {
            let key = args
                .first()
                .and_then(JsValue::as_string)
                .map(|value| value.to_std_string_escaped())
                .unwrap_or_default();
            let source = english
                .get(&key)
                .or_else(|| english.get(&format!("{key}_other")))
                .ok_or_else(|| error(format!("Unknown translation key: {key}")))?;
            let options = args.get(1).cloned().unwrap_or_else(JsValue::undefined);
            for name in placeholders(source) {
                let value = match options.as_object() {
                    Some(options) => options.get(JsString::from(name.as_str()), context)?,
                    None => JsValue::undefined(),
                };
                if value.is_undefined() {
                    return Err(error(format!("Missing translation value: {name} ({key})")));
                }
            }
            let result = ObjectInitializer::new(context)
                .property(
                    js_string!("__paseoResources"),
                    resources.clone(),
                    Attribute::all(),
                )
                .property(
                    js_string!("__paseoKey"),
                    JsString::from(key),
                    Attribute::all(),
                )
                .property(js_string!("__paseoOptions"), options, Attribute::all())
                .build();
            Ok(result.into())
        },
        (resources.clone(), english),
    )
    .to_js_function(context.realm());
    let result = ObjectInitializer::new(context)
        .property(js_string!("resources"), resources, Attribute::all())
        .property(js_string!("message"), message, Attribute::all())
        .build();
    Ok(result.into())
}

/// The English messages by their dotted path, once every other language fits them.
fn validate_resources(
    resources: &JsValue,
    context: &mut Context,
) -> JsResult<BTreeMap<String, String>> {
    let resources = resources
        .as_object()
        .ok_or_else(|| error("Translation resources must be objects of strings"))?;
    let mut english = BTreeMap::new();
    let table = resources.get(js_string!("en"), context)?;
    flatten(&table, "", &mut english, context)?;
    if english.is_empty() {
        return Err(error("Plugin translations require English messages"));
    }
    for locale in resources.own_property_keys(context)? {
        let table = resources.get(locale.clone(), context)?;
        let Some(locale) = property_name(&locale) else {
            continue;
        };
        if canonical_locale(&locale).as_deref() != Some(locale.as_str()) {
            return Err(error(format!(
                "Translation locale must be canonical: {locale}"
            )));
        }
        let mut messages = BTreeMap::new();
        flatten(&table, "", &mut messages, context)?;
        for (key, text) in messages {
            let source = english
                .get(&key)
                .or_else(|| english.get(&format!("{}_other", plural_base(&key))))
                .ok_or_else(|| error(format!("Unknown translation key in {locale}: {key}")))?;
            if placeholders(&text) != placeholders(source) {
                return Err(error(format!(
                    "Translation placeholders differ in {locale}: {key}"
                )));
            }
        }
    }
    Ok(english)
}

fn flatten(
    resource: &JsValue,
    prefix: &str,
    messages: &mut BTreeMap<String, String>,
    context: &mut Context,
) -> JsResult<()> {
    let resource = resource
        .as_object()
        .filter(|resource| !resource.is_array())
        .ok_or_else(|| error("Translation resources must be objects of strings"))?;
    for key in resource.own_property_keys(context)? {
        let value = resource.get(key.clone(), context)?;
        let Some(key) = property_name(&key) else {
            continue;
        };
        if key.is_empty()
            || key.contains('.')
            || matches!(key.as_str(), "__proto__" | "constructor" | "prototype")
        {
            return Err(error(format!("Invalid translation key: {key}")));
        }
        let path = if prefix.is_empty() {
            key
        } else {
            format!("{prefix}.{key}")
        };
        if let Some(text) = value.as_string() {
            messages.insert(path, text.to_std_string_escaped());
        } else {
            flatten(&value, &path, messages, context)?;
        }
    }
    Ok(())
}

fn property_name(key: &PropertyKey) -> Option<String> {
    match key {
        PropertyKey::String(name) => Some(name.to_std_string_escaped()),
        PropertyKey::Index(index) => Some(index.get().to_string()),
        PropertyKey::Symbol(_) => None,
    }
}

fn plural_base(key: &str) -> &str {
    PLURAL_FORMS
        .iter()
        .find_map(|form| key.strip_suffix(form)?.strip_suffix('_'))
        .unwrap_or(key)
}

/// The names between `{{` and `}}`, without a leading `-` or a format.
fn placeholders(text: &str) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    let mut rest = text;
    while let Some((_, tail)) = rest.split_once("{{") {
        let Some((inner, after)) = tail.split_once("}}") else {
            break;
        };
        let name = placeholder(inner).0;
        if !name.is_empty() {
            names.insert(name.to_owned());
        }
        rest = after;
    }
    names
}

/// The name and the format of `name`, `- name` or `name, format`.
fn placeholder(inner: &str) -> (&str, &str) {
    let (name, format) = inner.split_once(',').unwrap_or((inner, ""));
    let name = name.trim();
    let name = name.strip_prefix('-').unwrap_or(name).trim();
    (name, format.trim())
}

/// What `Intl.getCanonicalLocales` makes of a tag of language, script, region and variants.
fn canonical_locale(tag: &str) -> Option<String> {
    let alphabetic = |part: &str| part.bytes().all(|byte| byte.is_ascii_alphabetic());
    let mut parts = tag.split('-');
    let language = parts.next()?;
    if !matches!(language.len(), 2 | 3 | 5..=8) || !alphabetic(language) {
        return None;
    }
    let mut canonical = language.to_ascii_lowercase();
    for part in parts {
        if part.is_empty() || part.len() > 8 || !part.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return None;
        }
        canonical.push('-');
        if part.len() == 4 && alphabetic(part) {
            canonical.push_str(&part[..1].to_ascii_uppercase());
            canonical.push_str(&part[1..].to_ascii_lowercase());
        } else if part.len() == 2 && alphabetic(part) {
            canonical.push_str(&part.to_ascii_uppercase());
        } else {
            canonical.push_str(&part.to_ascii_lowercase());
        }
    }
    Some(canonical)
}

// ---------------------------------------------------------------------------
// Resolution
// ---------------------------------------------------------------------------

/// The text of `key` as i18next resolves it: in the presenting locale, its base language, then
/// English, preferring the form for `count` and `context` to the bare key.
pub(crate) fn translate(
    resources: &JsObject,
    key: &str,
    options: Option<&JsObject>,
    context: &mut Context,
) -> JsResult<Option<String>> {
    translate_nested(resources, key, options, 0, context)
}

fn translate_nested(
    resources: &JsObject,
    key: &str,
    options: Option<&JsObject>,
    depth: usize,
    context: &mut Context,
) -> JsResult<Option<String>> {
    let locale = presenting_locale(context)?;
    let base = locale.split('-').next().unwrap_or_default();
    let mut count = None;
    let mut variant = None;
    if let Some(options) = options {
        count = options.get(js_string!("count"), context)?.as_number();
        let value = options.get(js_string!("context"), context)?;
        if value.is_string() || value.is_number() {
            variant = Some(value.to_string(context)?.to_std_string_escaped());
        }
    }
    let mut stems = Vec::new();
    if let Some(variant) = variant.filter(|variant| !variant.is_empty()) {
        stems.push(format!("{key}_{variant}"));
    }
    stems.push(key.to_owned());
    for language in [locale.as_str(), base, "en"] {
        for stem in &stems {
            let mut keys = Vec::new();
            if let Some(count) = count {
                if count == 0.0 {
                    keys.push(format!("{stem}_zero"));
                }
                let singular = count == 1.0 && !language.starts_with("ja");
                keys.push(format!("{stem}_{}", if singular { "one" } else { "other" }));
            }
            keys.push(stem.clone());
            for key in keys {
                if let Some(text) = lookup(resources, language, &key, context)? {
                    return expand(resources, &text, options, depth, context).map(Some);
                }
            }
        }
    }
    Ok(None)
}

fn lookup(
    resources: &JsObject,
    locale: &str,
    key: &str,
    context: &mut Context,
) -> JsResult<Option<String>> {
    let mut current = resources.get(JsString::from(locale), context)?;
    for segment in key.split('.') {
        let Some(table) = current.as_object() else {
            return Ok(None);
        };
        current = table.get(JsString::from(segment), context)?;
    }
    Ok(current.as_string().map(|text| text.to_std_string_escaped()))
}

/// Fills in the values of a message and the messages it nests with `$t(key)` or
/// `$t(key, {"count": 1})`.
fn expand(
    resources: &JsObject,
    text: &str,
    options: Option<&JsObject>,
    depth: usize,
    context: &mut Context,
) -> JsResult<String> {
    let mut result = String::new();
    let mut rest = text;
    while depth < MAX_NESTING
        && let Some((before, tail)) = rest.split_once("$t(")
        && let Some((call, after)) = tail.split_once(')')
    {
        result.push_str(&interpolate(before, options, context)?);
        let (key, arguments) = call.split_once(',').unwrap_or((call, ""));
        let key = interpolate(key.trim(), options, context)?;
        let arguments = interpolate(arguments.trim(), options, context)?;
        let merged = match serde_json::from_str(&arguments.replace('\'', "\"")) {
            Ok(extra @ serde_json::Value::Object(_)) => {
                let merged = JsObject::with_object_proto(context.intrinsics());
                let extra = JsValue::from_json(&extra, context)?;
                for source in options.cloned().into_iter().chain(extra.as_object()) {
                    for key in source.own_property_keys(context)? {
                        let value = source.get(key.clone(), context)?;
                        merged.create_data_property_or_throw(key, value, context)?;
                    }
                }
                Some(merged)
            }
            _ => options.cloned(),
        };
        let nested = translate_nested(resources, &key, merged.as_ref(), depth + 1, context)?;
        result.push_str(&nested.unwrap_or(key));
        rest = after;
    }
    result.push_str(&interpolate(rest, options, context)?);
    Ok(result)
}

/// Replaces `{{name}}`, the unescaped `{{- name}}` and the formatted `{{name, format}}`.
fn interpolate(text: &str, options: Option<&JsObject>, context: &mut Context) -> JsResult<String> {
    let mut result = String::new();
    let mut rest = text;
    while let Some((before, (inner, after))) = rest
        .split_once("{{")
        .and_then(|(before, tail)| Some((before, tail.split_once("}}")?)))
    {
        result.push_str(before);
        let (name, format) = placeholder(inner);
        let mut value = options.cloned().map_or(JsValue::undefined(), JsValue::from);
        for segment in name.split('.') {
            value = match value.as_object() {
                Some(object) => object.get(JsString::from(segment), context)?,
                None => JsValue::undefined(),
            };
        }
        if !value.is_null_or_undefined() {
            result.push_str(&format_value(&value, format, name, options, context)?);
        }
        rest = after;
    }
    Ok(result + rest)
}

/// i18next's built-in formats. Anything else leaves the value alone.
///
/// The options come from the format's own arguments, then the message's options, then its
/// `formatParams` for this placeholder.
fn format_value(
    value: &JsValue,
    format: &str,
    placeholder: &str,
    options: Option<&JsObject>,
    context: &mut Context,
) -> JsResult<String> {
    let (name, arguments) = match format.split_once('(') {
        Some((name, tail)) => (name.trim(), tail.trim_end().trim_end_matches(')')),
        None => (format, ""),
    };
    let name = name.to_ascii_lowercase();
    // What a single argument without a name says.
    let unnamed = match name.as_str() {
        "currency" => Some("currency"),
        "relativetime" if !arguments.trim().is_empty() => Some("range"),
        _ => None,
    };
    let arguments: BTreeMap<&str, &str> = match unnamed {
        Some(unnamed) if !arguments.contains(':') => BTreeMap::from([(unnamed, arguments.trim())]),
        _ => arguments
            .split(';')
            .filter_map(|argument| argument.split_once(':'))
            .map(|(name, value)| (name.trim(), value.trim().trim_matches(['\'', '"'])))
            .collect(),
    };
    let settings = JsObject::with_object_proto(context.intrinsics());
    for (name, value) in &arguments {
        let value = match *value {
            "true" => true.into(),
            "false" => false.into(),
            text => match text.parse::<i32>() {
                Ok(number) => number.into(),
                Err(_) => JsValue::from(JsString::from(text)),
            },
        };
        settings.create_data_property_or_throw(JsString::from(*name), value, context)?;
    }
    if let Some(options) = options {
        let params = options.get(js_string!("formatParams"), context)?;
        let params = match params.as_object() {
            Some(params) => params.get(JsString::from(placeholder), context)?,
            None => JsValue::undefined(),
        };
        for source in [Some(options.clone()), params.as_object()]
            .into_iter()
            .flatten()
        {
            for key in source.own_property_keys(context)? {
                let value = source.get(key.clone(), context)?;
                settings.create_data_property_or_throw(key, value, context)?;
            }
        }
    }
    let word = |name: &str, context: &mut Context| -> JsResult<String> {
        let word = settings.get(JsString::from(name), context)?;
        let word = word.as_string().map(|word| word.to_std_string_escaped());
        Ok(word.unwrap_or_default())
    };
    let digits = |name: &str, context: &mut Context| -> JsResult<Option<usize>> {
        let digits = settings.get(JsString::from(name), context)?;
        Ok(digits
            .as_number()
            .map(|digits| digits.clamp(0.0, 100.0) as usize))
    };
    match name.as_str() {
        "number" | "currency" => {
            let number = value.to_number(context)?;
            if !number.is_finite() {
                return Ok(value.to_string(context)?.to_std_string_escaped());
            }
            let least = digits("minimumFractionDigits", context)?;
            let most = digits("maximumFractionDigits", context)?;
            let style = settings.get(js_string!("style"), context)?;
            let style = style
                .as_string()
                .map_or_else(|| name.clone(), |style| style.to_std_string_escaped());
            if style == "percent" {
                let least = least.unwrap_or(0);
                let text = grouped(hundredfold(number), least, most.unwrap_or(least));
                return Ok(format!("{text}%"));
            }
            if style != "currency" {
                let least = least.unwrap_or(0);
                return Ok(grouped(number, least, most.unwrap_or(3.max(least))));
            }
            let japanese = presenting_locale(context)?.starts_with("ja");
            let currency = settings.get(js_string!("currency"), context)?;
            let currency = currency
                .as_string()
                .map_or_else(|| "USD".to_owned(), |code| code.to_std_string_escaped());
            let (symbol, places) = currency_symbol(&currency, japanese);
            let least = least.unwrap_or(places);
            let amount = grouped(number.abs(), least, most.unwrap_or(places.max(least)));
            let sign = if number < 0.0 { "-" } else { "" };
            Ok(format!("{sign}{symbol}{amount}"))
        }
        "datetime" => {
            let date = context.global_object().get(js_string!("Date"), context)?;
            let Some(date) = date.as_constructor() else {
                return Ok(String::new());
            };
            let date = date.construct(std::slice::from_ref(value), None, context)?;
            let mut chosen = false;
            for part in DATE_PARTS {
                chosen |= !settings.get(JsString::from(*part), context)?.is_undefined();
            }
            // `Intl.DateTimeFormat` writes the date unless asked for parts of the time.
            let method = if chosen {
                js_string!("toLocaleString")
            } else {
                js_string!("toLocaleDateString")
            };
            let method = date
                .get(method, context)?
                .as_callable()
                .ok_or_else(|| type_error("dates cannot be formatted"))?;
            let text = method.call(
                &date.into(),
                &[JsValue::undefined(), settings.into()],
                context,
            )?;
            Ok(text.to_string(context)?.to_std_string_escaped())
        }
        "relativetime" => {
            let number = value.to_number(context)?;
            if !number.is_finite() {
                return Ok(value.to_string(context)?.to_std_string_escaped());
            }
            let unit = word("range", context)?;
            let (style, numeric) = (word("style", context)?, word("numeric", context)?);
            let japanese = presenting_locale(context)?.starts_with("ja");
            let text = relative_time(number, &unit, &style, numeric == "auto", japanese);
            Ok(text.unwrap_or(value.to_string(context)?.to_std_string_escaped()))
        }
        "list" => {
            let Some(list) = value.as_object().filter(JsObject::is_array) else {
                return Ok(value.to_string(context)?.to_std_string_escaped());
            };
            let length = list
                .get(js_string!("length"), context)?
                .to_length(context)?;
            let mut items = Vec::new();
            for index in 0..length {
                let item = list.get(index, context)?.to_string(context)?;
                items.push(item.to_std_string_escaped());
            }
            let (kind, style) = (word("type", context)?, word("style", context)?);
            let japanese = presenting_locale(context)?.starts_with("ja");
            Ok(listed(&items, &kind, &style, japanese))
        }
        _ => Ok(value.to_string(context)?.to_std_string_escaped()),
    }
}

/// `Intl.RelativeTimeFormat` in English or Japanese. `None` for a unit it does not know.
fn relative_time(
    number: f64,
    unit: &str,
    style: &str,
    words: bool,
    japanese: bool,
) -> Option<String> {
    let unit = match unit.strip_suffix('s').unwrap_or(unit) {
        "" => "day",
        unit => unit,
    };
    // The name of the unit in Japanese and English, shortened, in one letter, and the words for
    // the last, this and the next one.
    let (ja, short, narrow, ja_words, en_words) = match unit {
        "year" => (
            "年",
            "yr.",
            "y",
            ["昨年", "今年", "来年"],
            ["last yr.", "this yr.", "next yr."],
        ),
        "quarter" => (
            "四半期",
            "qtr.",
            "q",
            ["前四半期", "今四半期", "翌四半期"],
            ["last qtr.", "this qtr.", "next qtr."],
        ),
        "month" => (
            "か月",
            "mo.",
            "mo",
            ["先月", "今月", "来月"],
            ["last mo.", "this mo.", "next mo."],
        ),
        "week" => (
            "週間",
            "wk.",
            "w",
            ["先週", "今週", "来週"],
            ["last wk.", "this wk.", "next wk."],
        ),
        "day" => (
            "日",
            "day",
            "d",
            ["昨日", "今日", "明日"],
            ["yesterday", "today", "tomorrow"],
        ),
        "hour" => (
            "時間",
            "hr.",
            "h",
            ["", "1 時間以内", ""],
            ["", "this hour", ""],
        ),
        "minute" => (
            "分",
            "min.",
            "m",
            ["", "1 分以内", ""],
            ["", "this minute", ""],
        ),
        "second" => ("秒", "sec.", "s", ["", "今", ""], ["", "now", ""]),
        _ => return None,
    };
    let past = number.is_sign_negative();
    if words {
        let word = match number {
            -2.0 if japanese && unit == "day" => "一昨日",
            2.0 if japanese && unit == "day" => "明後日",
            -1.0 => (if japanese { ja_words } else { en_words })[0],
            0.0 => (if japanese { ja_words } else { en_words })[1],
            1.0 => (if japanese { ja_words } else { en_words })[2],
            _ => "",
        };
        if !word.is_empty() {
            let long = !japanese && !matches!(style, "short" | "narrow");
            return Some(if long {
                word.replace(short, unit)
            } else {
                word.to_owned()
            });
        }
    }
    let amount = grouped(number.abs(), 0, 3);
    if japanese {
        let space = if style == "narrow" { "" } else { " " };
        let side = if past { "前" } else { "後" };
        return Some(format!("{amount}{space}{ja}{side}"));
    }
    let one = amount == "1";
    let amount = match style {
        "narrow" => format!("{amount}{narrow}"),
        "short" if unit == "quarter" && !one => format!("{amount} qtrs."),
        "short" if unit == "day" && !one => format!("{amount} days"),
        "short" => format!("{amount} {short}"),
        _ if one => format!("{amount} {unit}"),
        _ => format!("{amount} {unit}s"),
    };
    Some(if past {
        format!("{amount} ago")
    } else {
        format!("in {amount}")
    })
}

/// `Intl.ListFormat` in English or Japanese.
fn listed(items: &[String], kind: &str, style: &str, japanese: bool) -> String {
    let (comma, two, last) = match (kind, japanese, style) {
        ("unit", true, "narrow") => ("", "", ""),
        ("unit", true, _) | ("unit", false, "narrow") => (" ", " ", " "),
        ("unit", false, _) | ("" | "conjunction", false, "narrow") => (", ", ", ", ", "),
        ("disjunction", true, _) => ("、", "または", "、または"),
        ("disjunction", false, _) => (", ", " or ", ", or "),
        (_, true, _) => ("、", "、", "、"),
        (_, false, "short") => (", ", " & ", ", & "),
        (_, false, _) => (", ", " and ", ", and "),
    };
    match items {
        [first, second] => format!("{first}{two}{second}"),
        [all @ .., end] if !all.is_empty() => format!("{}{last}{end}", all.join(comma)),
        _ => items.concat(),
    }
}

/// The formats of messages, for the `Intl` of intl.js.
pub(crate) fn native_formats(context: &mut Context) -> JsObject {
    fn word(args: &[JsValue], index: usize) -> String {
        let word = args.get(index).and_then(JsValue::as_string);
        word.map(|word| word.to_std_string_escaped())
            .unwrap_or_default()
    }
    fn number(args: &[JsValue], index: usize) -> f64 {
        args.get(index)
            .and_then(JsValue::as_number)
            .unwrap_or_default()
    }
    fn flag(args: &[JsValue], index: usize) -> bool {
        args.get(index).is_some_and(JsValue::to_boolean)
    }
    let decimal = NativeFunction::from_fn_ptr(|_, args, _| {
        let (least, most) = (number(args, 1) as usize, number(args, 2) as usize);
        Ok(JsString::from(rounded(number(args, 0), least, most, &word(args, 3))).into())
    });
    let whole = NativeFunction::from_fn_ptr(|_, args, _| {
        Ok(JsString::from(separated(&word(args, 0))).into())
    });
    let currency = NativeFunction::from_fn_ptr(|_, args, context| {
        let (symbol, places) = currency_symbol(&word(args, 0), flag(args, 1));
        let symbol = JsValue::from(JsString::from(symbol));
        Ok(JsArray::from_iter([symbol, (places as i32).into()], context).into())
    });
    let relative = NativeFunction::from_fn_ptr(|_, args, _| {
        let (unit, style) = (word(args, 1), word(args, 2));
        let text = relative_time(number(args, 0), &unit, &style, flag(args, 3), flag(args, 4));
        Ok(JsString::from(text.unwrap_or_default()).into())
    });
    let list = NativeFunction::from_fn_ptr(|_, args, context| {
        let mut items = Vec::new();
        if let Some(list) = args.first().and_then(JsValue::as_object) {
            let length = list
                .get(js_string!("length"), context)?
                .to_length(context)?;
            for index in 0..length {
                let item = list.get(index, context)?.to_string(context)?;
                items.push(item.to_std_string_escaped());
            }
        }
        let text = listed(&items, &word(args, 1), &word(args, 2), flag(args, 3));
        Ok(JsString::from(text).into())
    });
    let canonical = NativeFunction::from_fn_ptr(|_, args, _| {
        Ok(canonical_locale(&word(args, 0))
            .map_or(JsValue::undefined(), |tag| JsString::from(tag).into()))
    });
    let percent = NativeFunction::from_fn_ptr(|_, args, _| Ok(hundredfold(number(args, 0)).into()));
    let compare = NativeFunction::from_fn_ptr(|_, args, _| {
        let units = |index: usize| {
            args.get(index)
                .and_then(JsValue::as_string)
                .unwrap_or_default()
                .to_vec()
        };
        let order = compared(&word(args, 0), &units(1), &units(2));
        Ok((order as i32).into())
    });
    ObjectInitializer::new(context)
        .function(percent, js_string!("percent"), 1)
        .function(compare, js_string!("compare"), 3)
        .function(decimal, js_string!("decimal"), 4)
        .function(whole, js_string!("whole"), 1)
        .function(currency, js_string!("currency"), 2)
        .function(relative, js_string!("relative"), 5)
        .function(list, js_string!("list"), 4)
        .function(canonical, js_string!("canonical"), 1)
        .build()
}

/// Orders two texts as `Intl.Collator` does. `how` is its locale, sensitivity, `caseFirst`,
/// and the flags it has on, with a space between them.
fn compared(how: &str, left: &[u16], right: &[u16]) -> Ordering {
    thread_local! {
        static COLLATORS: RefCell<HashMap<String, CollatorBorrowed<'static>>> = RefCell::default();
    }
    COLLATORS.with_borrow_mut(|collators| {
        if !collators.contains_key(how) {
            collators.insert(how.to_owned(), collator(how));
        }
        collators[how].compare_utf16(left, right)
    })
}

fn collator(how: &str) -> CollatorBorrowed<'static> {
    let mut words = how.split(' ');
    let locale = words.next().unwrap_or_default();
    let locale: Locale = locale.parse().unwrap_or(Locale::UNKNOWN);
    let mut preferences = CollatorPreferences::from(&locale);
    let mut options = CollatorOptions::default();
    options.strength = Some(Strength::Tertiary);
    for word in words {
        match word {
            "base" => options.strength = Some(Strength::Primary),
            "accent" => options.strength = Some(Strength::Secondary),
            "case" => {
                options.strength = Some(Strength::Primary);
                options.case_level = Some(CaseLevel::On);
            }
            "upper" => preferences.case_first = Some(CollationCaseFirst::Upper),
            "lower" => preferences.case_first = Some(CollationCaseFirst::Lower),
            "numeric" => preferences.numeric_ordering = Some(CollationNumericOrdering::True),
            "punctuation" => options.alternate_handling = Some(AlternateHandling::Shifted),
            _ => {}
        }
    }
    Collator::try_new(preferences, options).expect("compiled ICU collation data")
}

/// The `Intl.DateTimeFormat` options that choose what a date shows.
const DATE_PARTS: &[&str] = &[
    "weekday",
    "year",
    "month",
    "day",
    "dayPeriod",
    "hour",
    "minute",
    "second",
    "fractionalSecondDigits",
    "dateStyle",
    "timeStyle",
];

/// How `Intl.NumberFormat` marks a currency in English or Japanese, and its fraction digits.
fn currency_symbol(code: &str, japanese: bool) -> (String, usize) {
    let code = code.to_ascii_uppercase();
    let places = if matches!(code.as_str(), "JPY" | "KRW" | "VND" | "CLP") {
        0
    } else {
        2
    };
    let symbol = match (code.as_str(), japanese) {
        ("USD", _) => "$",
        ("EUR", _) => "€",
        ("GBP", _) => "£",
        ("JPY", true) => "￥",
        ("JPY", false) => "¥",
        ("CNY", true) => "元\u{a0}",
        ("CNY", false) => "CN¥",
        ("KRW", _) => "₩",
        ("INR", _) => "₹",
        ("CAD", _) => "CA$",
        ("AUD", _) => "A$",
        ("NZD", _) => "NZ$",
        ("MXN", _) => "MX$",
        ("BRL", _) => "R$",
        ("TWD", _) => "NT$",
        ("HKD", _) => "HK$",
        ("VND", _) => "₫",
        _ => return (format!("{code}\u{a0}"), places),
    };
    (symbol.to_owned(), places)
}

/// Digits with a comma after each three.
fn separated(whole: &str) -> String {
    let mut result = String::new();
    for (index, digit) in whole.chars().enumerate() {
        if index > 0 && (whole.len() - index).is_multiple_of(3) {
            result.push(',');
        }
        result.push(digit);
    }
    result
}

/// A ratio in percent, without the noise of multiplying a binary fraction.
fn hundredfold(number: f64) -> f64 {
    format!("{number}e2").parse().unwrap_or(number * 100.0)
}

/// `Intl.NumberFormat` as English and Japanese write a number: `1,234.568`.
fn grouped(number: f64, least: usize, most: usize) -> String {
    rounded(number, least, most, "halfExpand")
}

/// [`grouped`] with a `roundingMode` that does not depend on the sign.
fn rounded(number: f64, least: usize, most: usize, mode: &str) -> String {
    // Rounds the digits a person sees, so that 1.005 becomes 1.01.
    let shown = number.abs().to_string();
    let (whole, fraction) = shown.split_once('.').unwrap_or((&shown, ""));
    let mut digits: Vec<u8> = whole.bytes().chain(fraction.bytes()).collect();
    let dropped = fraction.as_bytes().get(most..).unwrap_or_default();
    let rest = dropped.iter().skip(1).any(|digit| *digit != b'0');
    let half = dropped.first().map(|digit| digit.cmp(&b'5'));
    let up = match (mode, half) {
        (_, None) | ("trunc", _) => false,
        ("expand", _) => dropped.iter().any(|digit| *digit != b'0'),
        ("halfTrunc", Some(Ordering::Equal)) => rest,
        ("halfEven", Some(Ordering::Equal)) => rest || digits[whole.len() + most - 1] % 2 == 1,
        (_, Some(half)) => half.is_ge(),
    };
    digits.resize(whole.len() + most, b'0');
    if up {
        let nines = digits
            .iter()
            .rev()
            .take_while(|digit| **digit == b'9')
            .count();
        let end = digits.len() - nines;
        digits[end..].fill(b'0');
        match end.checked_sub(1) {
            Some(last) => digits[last] += 1,
            None => digits.insert(0, b'1'),
        }
    }
    let text = String::from_utf8_lossy(&digits);
    let (whole, fraction) = text.split_at(text.len() - most);
    let mut result = String::from(if number < 0.0 { "-" } else { "" });
    result.push_str(&separated(whole));
    let mut fraction = fraction;
    while fraction.len() > least && fraction.ends_with('0') {
        fraction = &fraction[..fraction.len() - 1];
    }
    if !fraction.is_empty() {
        result.push('.');
        result.push_str(fraction);
    }
    result
}

// ---------------------------------------------------------------------------
// What plugins call
// ---------------------------------------------------------------------------

/// The text of a message `defineTranslations` made, which falls back to its key as in i18next.
/// `None` for any other value.
pub(crate) fn message_text(value: &JsValue, context: &mut Context) -> JsResult<Option<String>> {
    let Some(message) = value.as_object() else {
        return Ok(None);
    };
    let resources = message.get(js_string!("__paseoResources"), context)?;
    let key = message.get(js_string!("__paseoKey"), context)?;
    let (Some(resources), Some(key)) = (resources.as_object(), key.as_string()) else {
        return Ok(None);
    };
    let key = key.to_std_string_escaped();
    let options = message.get(js_string!("__paseoOptions"), context)?;
    let text = translate(&resources, &key, options.as_object().as_ref(), context)?;
    Ok(Some(text.unwrap_or(key)))
}

/// `t(messages, key, options)`.
pub(crate) fn translation_t(
    _: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let messages = args
        .first()
        .and_then(JsValue::as_object)
        .ok_or_else(|| type_error("t expects the messages of defineTranslations"))?;
    let message = messages
        .get(js_string!("message"), context)?
        .as_callable()
        .ok_or_else(|| type_error("t expects the messages of defineTranslations"))?;
    let message = message.call(&JsValue::undefined(), &args[1..], context)?;
    let text = message_text(&message, context)?.unwrap_or_default();
    Ok(JsString::from(text).into())
}

pub(crate) fn use_translation(
    _: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let messages = args
        .first()
        .and_then(JsValue::as_object)
        .ok_or_else(|| type_error("useTranslation expects the messages of defineTranslations"))?;
    let locale = JsValue::from(JsString::from(presenting_locale(context)?));
    // `t` stays the same function between renders until the language changes.
    let bound = messages
        .get(js_string!("__paseoT"), context)?
        .as_object()
        .filter(JsObject::is_array);
    if let Some(bound) = bound
        && bound.get(0, context)? == locale
    {
        return translation_result(locale, bound.get(1, context)?, context);
    }
    let t = NativeFunction::from_copy_closure_with_captures(
        |this, args, messages, context| {
            let args = [&[messages.clone().into()], args].concat();
            translation_t(this, &args, context)
        },
        messages.clone(),
    )
    .to_js_function(context.realm());
    let bound = JsArray::from_iter([locale.clone(), t.clone().into()], context);
    let hidden = PropertyDescriptor::builder()
        .value(bound)
        .enumerable(false)
        .configurable(true);
    messages.define_property_or_throw(js_string!("__paseoT"), hidden, context)?;
    translation_result(locale, t.into(), context)
}

fn translation_result(locale: JsValue, t: JsValue, context: &mut Context) -> JsResult<JsValue> {
    let result = ObjectInitializer::new(context)
        .property(js_string!("locale"), locale, Attribute::all())
        .property(js_string!("t"), t, Attribute::all())
        .build();
    Ok(result.into())
}

/// `client.i18n`, whose `locale` follows the app.
pub(crate) fn client_i18n(context: &mut Context) -> JsObject {
    let t = NativeFunction::from_copy_closure(translation_t).to_js_function(context.realm());
    let locale: JsFunction = NativeFunction::from_copy_closure(|_, _, context| {
        Ok(JsString::from(presenting_locale(context)?).into())
    })
    .to_js_function(context.realm());
    ObjectInitializer::new(context)
        .accessor(js_string!("locale"), Some(locale), None, Attribute::all())
        .property(js_string!("t"), t, Attribute::all())
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locales_and_placeholders_read_like_the_platform() {
        for (tag, canonical) in [
            ("en", Some("en")),
            ("PT-br", Some("pt-BR")),
            ("zh-hans-cn", Some("zh-Hans-CN")),
            ("es-419", Some("es-419")),
            ("en_US", None),
            ("e", None),
        ] {
            assert_eq!(canonical_locale(tag).as_deref(), canonical, "{tag}");
        }
        let names: Vec<_> = placeholders("{{b, number}} {{- a}} {{a}} {{ open")
            .into_iter()
            .collect();
        assert_eq!(names, ["a", "b"]);
        assert_eq!(plural_base("items_other"), "items");
        assert_eq!(plural_base("brother"), "brother");
    }
}
