//! Reads the fields of the HTML form that OMP 19.1 and later ask with (upstream
//! `omp/html-form.ts`). OMP checks the answer against its own reading of the same form, so names,
//! option values and defaults follow it. The layout becomes plain text.

use std::collections::HashMap;

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Control {
    Radio,
    Checkbox,
    Select,
}

#[derive(Clone)]
pub(super) struct FormOption {
    pub(super) value: String,
    pub(super) label: String,
    pub(super) checked: bool,
    pub(super) disabled: bool,
}

pub(super) enum Kind {
    Choice {
        control: Control,
        multi: bool,
        /// OMP accepts one typed answer beside the options.
        other: bool,
        options: Vec<FormOption>,
    },
    Text {
        value: String,
        placeholder: String,
    },
}

pub(super) struct Field {
    pub(super) name: String,
    /// The text before the field and its own label.
    pub(super) prompt: String,
    pub(super) required: bool,
    pub(super) kind: Kind,
}

pub(super) struct Form {
    /// One field per name, in the order of the document.
    pub(super) fields: Vec<Field>,
    /// The text after the last field.
    pub(super) notes: String,
}

/// Reads the first form, or the whole document when it has none.
pub(super) fn read(html: &str) -> Form {
    let document = parse(html);
    let root = find(&document, &|element| element.tag == "form").unwrap_or(&document);
    let mut reader = Reader::new(root);
    reader.walk(root, None);
    reader.flush();
    let mut fields = std::mem::take(&mut reader.fields);
    for field in &mut fields {
        if let Kind::Choice {
            control,
            other,
            options,
            ..
        } = &mut field.kind
            && *control != Control::Select
            && options.len() > 1
        {
            *other = !options.iter().any(|option| is_other(&option.label));
        }
    }
    let mut seen = Vec::new();
    fields.retain(|field| {
        let new = !field.name.is_empty() && !seen.contains(&field.name);
        if new {
            seen.push(field.name.clone());
        }
        new
    });
    Form {
        fields,
        notes: reader.take_context(),
    }
}

fn is_other(label: &str) -> bool {
    let word = label.trim_start().chars().take(6).collect::<String>();
    word.get(..5)
        .is_some_and(|word| word.eq_ignore_ascii_case("other"))
        && !word[5..].starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
}

#[derive(Default)]
struct Element {
    tag: String,
    attrs: Vec<(String, String)>,
    children: Vec<Node>,
}

enum Node {
    Text(String),
    Element(Element),
}

impl Element {
    fn attr(&self, name: &str) -> Option<&str> {
        let found = self.attrs.iter().find(|(key, _)| key == name)?;
        Some(&found.1)
    }

    fn elements(&self) -> impl Iterator<Item = &Self> {
        self.children.iter().filter_map(|child| match child {
            Node::Element(element) => Some(element),
            Node::Text(_) => None,
        })
    }

    fn raw_text(&self) -> String {
        let text = |child: &Node| match child {
            Node::Text(text) => text.clone(),
            Node::Element(element) => element.raw_text(),
        };
        self.children.iter().map(text).collect()
    }
}

fn find<'a>(element: &'a Element, matches: &dyn Fn(&Element) -> bool) -> Option<&'a Element> {
    element.elements().find_map(|child| {
        if matches(child) {
            return Some(child);
        }
        find(child, matches)
    })
}

fn collect<'a>(
    element: &'a Element,
    matches: &dyn Fn(&Element) -> bool,
    found: &mut Vec<&'a Element>,
) {
    for child in element.elements() {
        if matches(child) {
            found.push(child);
        }
        collect(child, matches, found);
    }
}

fn all<'a>(element: &'a Element, matches: &dyn Fn(&Element) -> bool) -> Vec<&'a Element> {
    let mut found = Vec::new();
    collect(element, matches, &mut found);
    found
}

fn is_skipped(tag: &str) -> bool {
    matches!(
        tag,
        "button"
            | "head"
            | "iframe"
            | "link"
            | "meta"
            | "noscript"
            | "script"
            | "style"
            | "svg"
            | "template"
            | "title"
    )
}

fn is_block(tag: &str) -> bool {
    matches!(
        tag,
        "address"
            | "article"
            | "aside"
            | "blockquote"
            | "dd"
            | "details"
            | "div"
            | "dl"
            | "dt"
            | "fieldset"
            | "figcaption"
            | "figure"
            | "footer"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "header"
            | "hr"
            | "legend"
            | "li"
            | "main"
            | "nav"
            | "p"
            | "section"
            | "summary"
    )
}

fn is_control(element: &Element) -> bool {
    matches!(element.tag.as_str(), "input" | "select" | "textarea")
}

fn is_cell(element: &Element) -> bool {
    matches!(element.tag.as_str(), "td" | "th")
}

/// Whitespace of the source, newlines included, shows as one space.
fn collapse(text: &str) -> String {
    let mut shown = String::new();
    for c in text.chars() {
        if !c.is_whitespace() {
            shown.push(c);
        } else if !shown.ends_with(' ') {
            shown.push(' ');
        }
    }
    shown
}

/// Collapses the spaces of each line that a `<br>` broke.
fn normalize(text: &str) -> String {
    let lines: Vec<String> = text
        .split('\n')
        .map(|line| collapse(line).trim().to_owned())
        .collect();
    lines.join("\n").trim().to_owned()
}

/// The visible text, without that of controls and, inside a label, of nested labels.
fn text_of(element: &Element, skip_labels: bool) -> String {
    fn visit(element: &Element, skip_labels: bool, text: &mut String) {
        for child in &element.children {
            let child = match child {
                Node::Text(own) => {
                    text.push_str(&collapse(own));
                    continue;
                }
                Node::Element(child) => child,
            };
            match child.tag.as_str() {
                tag if is_skipped(tag) || is_control(child) => {}
                "label" if skip_labels => {}
                "br" => text.push('\n'),
                "img" => text.push_str(child.attr("alt").unwrap_or_default()),
                tag => {
                    if is_block(tag) {
                        text.push(' ');
                    }
                    visit(child, skip_labels, text);
                }
            }
        }
    }
    let mut text = String::new();
    visit(element, skip_labels, &mut text);
    normalize(&text)
}

struct Reader<'a> {
    fields: Vec<Field>,
    /// The field of each group of radio buttons or checkboxes.
    groups: HashMap<(&'static str, String), usize>,
    label_for: HashMap<&'a str, &'a Element>,
    context: Vec<String>,
    inline: String,
}

impl<'a> Reader<'a> {
    fn new(root: &'a Element) -> Self {
        let controls = all(root, &is_control);
        let ids: Vec<&str> = controls.iter().filter_map(|c| c.attr("id")).collect();
        let mut label_for = HashMap::new();
        for label in all(root, &|element| element.tag == "label") {
            if let Some(target) = label.attr("for").filter(|target| ids.contains(target)) {
                label_for.entry(target).or_insert(label);
            }
        }
        Self {
            fields: Vec::new(),
            groups: HashMap::new(),
            label_for,
            context: Vec::new(),
            inline: String::new(),
        }
    }

    /// `label` is the text of the label around the element.
    fn walk(&mut self, element: &'a Element, label: Option<&str>) {
        for child in &element.children {
            match child {
                Node::Text(text) if label.is_none() => self.inline.push_str(&collapse(text)),
                Node::Text(_) => {}
                Node::Element(child) => self.visit(child, label),
            }
        }
    }

    fn visit(&mut self, element: &'a Element, label: Option<&str>) {
        let tag = element.tag.as_str();
        if is_skipped(tag) {
            return;
        }
        if is_control(element) {
            return self.control(element, label);
        }
        match tag {
            "label" => self.label(element),
            _ if label.is_some() => self.walk(element, label),
            "br" => self.inline.push('\n'),
            "img" => self
                .inline
                .push_str(element.attr("alt").unwrap_or_default()),
            "ul" | "ol" => self.list(element),
            "pre" => {
                self.flush();
                let text = element.raw_text();
                let text = text.strip_prefix('\n').unwrap_or(&text).trim_end();
                self.context.push(format!("```\n{text}\n```"));
            }
            "table" => self.table(element),
            _ if is_block(tag) => {
                self.flush();
                self.walk(element, None);
                self.flush();
            }
            _ => self.walk(element, None),
        }
    }

    fn label(&mut self, label: &'a Element) {
        let owner = label.attr("for").and_then(|id| self.label_for.get(id));
        if owner.is_some_and(|owner| std::ptr::eq(*owner, label)) {
            return;
        }
        if find(label, &is_control).is_none() {
            return self.walk(label, None);
        }
        self.flush();
        self.walk(label, Some(&text_of(label, true)));
    }

    fn list(&mut self, list: &'a Element) {
        self.flush();
        if find(list, &is_control).is_some() {
            self.walk(list, None);
            return self.flush();
        }
        let ordered = list.tag == "ol";
        let items = list.elements().filter(|child| child.tag == "li");
        let lines: Vec<String> = items
            .map(|item| text_of(item, false))
            .filter(|text| !text.is_empty())
            .enumerate()
            .map(|(index, text)| {
                if ordered {
                    format!("{}. {text}", index + 1)
                } else {
                    format!("- {text}")
                }
            })
            .collect();
        if !lines.is_empty() {
            self.context.push(lines.join("\n"));
        }
    }

    fn table(&mut self, table: &'a Element) {
        self.flush();
        if find(table, &is_control).is_some() {
            // A table of controls is layout.
            for cell in all(table, &is_cell) {
                self.walk(cell, None);
                self.flush();
            }
            return;
        }
        let rows: Vec<String> = all(table, &|element| element.tag == "tr")
            .into_iter()
            .map(|row| {
                let cells = row.elements().filter(|cell| is_cell(cell));
                let cells: Vec<_> = cells.map(|cell| text_of(cell, false)).collect();
                cells.join(" | ")
            })
            .filter(|row| !row.is_empty())
            .collect();
        if !rows.is_empty() {
            self.context.push(rows.join("\n"));
        }
    }

    fn control(&mut self, control: &'a Element, wrapping: Option<&str>) {
        self.flush();
        let label = match wrapping.filter(|label| !label.is_empty()) {
            Some(label) => label.to_owned(),
            None => self.detached_label(control),
        };
        let attr = |name: &str| control.attr(name).unwrap_or_default().to_owned();
        let has = |name: &str| control.attr(name).is_some();
        let (name, required) = (attr("name"), has("required"));
        let kind = match control.tag.as_str() {
            "select" => {
                let multi = has("multiple");
                let mut options: Vec<FormOption> = all(control, &|child| child.tag == "option")
                    .into_iter()
                    .map(|option| {
                        let label = collapse(&option.raw_text()).trim().to_owned();
                        FormOption {
                            value: option.attr("value").unwrap_or(&label).to_owned(),
                            checked: option.attr("selected").is_some(),
                            disabled: option.attr("disabled").is_some(),
                            label,
                        }
                    })
                    .collect();
                // A single choice always has one.
                if !multi
                    && !options.iter().any(|option| option.checked)
                    && let Some(first) = options.iter_mut().find(|option| !option.disabled)
                {
                    first.checked = true;
                }
                Kind::Choice {
                    control: Control::Select,
                    multi,
                    other: false,
                    options,
                }
            }
            "textarea" => {
                let text = control.raw_text();
                let text = text.strip_prefix('\r').unwrap_or(&text);
                Kind::Text {
                    value: text.strip_prefix('\n').unwrap_or(text).to_owned(),
                    placeholder: attr("placeholder"),
                }
            }
            _ => match control
                .attr("type")
                .unwrap_or("text")
                .to_ascii_lowercase()
                .as_str()
            {
                "button" | "file" | "hidden" | "image" | "reset" | "submit" => return,
                "radio" => {
                    return self.choice(control, Control::Radio, "radio", name, label, required);
                }
                "checkbox" => {
                    let kind = Control::Checkbox;
                    return self.choice(control, kind, "checkbox", name, label, required);
                }
                _ => Kind::Text {
                    value: attr("value"),
                    placeholder: attr("placeholder"),
                },
            },
        };
        let prompt = self.prompt(&label);
        self.fields.push(Field {
            name,
            prompt,
            required,
            kind,
        });
    }

    fn choice(
        &mut self,
        element: &Element,
        control: Control,
        kind: &'static str,
        name: String,
        label: String,
        required: bool,
    ) {
        let value = element.attr("value");
        let label = [label.as_str(), value.unwrap_or_default(), &name]
            .into_iter()
            .find(|label| !label.is_empty())
            .unwrap_or_default()
            .to_owned();
        let option = FormOption {
            value: value.unwrap_or("on").to_owned(),
            label,
            checked: element.attr("checked").is_some(),
            disabled: element.attr("disabled").is_some(),
        };
        let key = (kind, name.clone());
        if let Some(field) = self.groups.get(&key).map(|index| &mut self.fields[*index]) {
            if let Kind::Choice { options, .. } = &mut field.kind {
                options.push(option);
            }
            field.required |= required;
            return;
        }
        self.groups.insert(key, self.fields.len());
        let prompt = self.prompt("");
        self.fields.push(Field {
            name,
            prompt,
            required,
            kind: Kind::Choice {
                control,
                multi: control == Control::Checkbox,
                other: false,
                options: vec![option],
            },
        });
    }

    /// The label of a control that no label wraps.
    fn detached_label(&self, control: &Element) -> String {
        let label = control.attr("id").and_then(|id| self.label_for.get(id));
        if let Some(label) = label {
            return text_of(label, true);
        }
        let named = control.attr("aria-label").or_else(|| control.attr("title"));
        normalize(named.unwrap_or_default())
    }

    fn prompt(&mut self, label: &str) -> String {
        let context = self.take_context();
        let parts = [context.as_str(), label];
        let parts: Vec<_> = parts.into_iter().filter(|part| !part.is_empty()).collect();
        parts.join("\n\n")
    }

    fn take_context(&mut self) -> String {
        std::mem::take(&mut self.context).join("\n\n")
    }

    fn flush(&mut self) {
        let text = normalize(&std::mem::take(&mut self.inline));
        if !text.is_empty() {
            self.context.push(text);
        }
    }
}

/// Deeper elements join the one around them, so that no form can exhaust the stack.
const MAX_DEPTH: usize = 128;

/// Reads the elements the way a browser does, as far as the forms of a model need it.
fn parse(html: &str) -> Element {
    let mut open = vec![Element::default()];
    let mut rest = html;
    while !rest.is_empty() {
        let Some(at) = rest.find('<') else {
            push_text(&mut open, rest);
            break;
        };
        push_text(&mut open, &rest[..at]);
        rest = &rest[at..];
        if let Some(comment) = rest.strip_prefix("<!--") {
            rest = comment.split_once("-->").map_or("", |(_, rest)| rest);
        } else if rest.starts_with("<!") || rest.starts_with("<?") {
            rest = rest.split_once('>').map_or("", |(_, rest)| rest);
        } else if let Some(end) = rest
            .strip_prefix("</")
            .filter(|end| end.starts_with(|c: char| c.is_ascii_alphabetic()))
        {
            let (name, after) = end.split_once('>').unwrap_or((end, ""));
            let name = name.split_whitespace().next().unwrap_or_default();
            close(&mut open, &[&name.to_ascii_lowercase()], &[]);
            rest = after;
        } else if rest[1..].starts_with(|c: char| c.is_ascii_alphabetic()) {
            let (element, after) = read_tag(&rest[1..]);
            rest = after;
            close_implied(&mut open, &element.tag);
            let tag = element.tag.clone();
            if is_void(&tag) || open.len() >= MAX_DEPTH {
                append(&mut open, Node::Element(element));
                continue;
            }
            open.push(element);
            if matches!(tag.as_str(), "script" | "style" | "textarea" | "title") {
                let end = format!("</{tag}");
                // ASCII case changes no offsets.
                let at = rest.to_ascii_lowercase().find(&end).unwrap_or(rest.len());
                let (text, after) = rest.split_at(at);
                if matches!(tag.as_str(), "textarea" | "title") {
                    push_text(&mut open, text);
                }
                close(&mut open, &[&tag], &[]);
                rest = after.split_once('>').map_or("", |(_, rest)| rest);
            }
        } else {
            push_text(&mut open, "<");
            rest = &rest[1..];
        }
    }
    while open.len() > 1 {
        close_last(&mut open);
    }
    open.remove(0)
}

fn append(open: &mut [Element], node: Node) {
    if let Some(parent) = open.last_mut() {
        parent.children.push(node);
    }
}

fn push_text(open: &mut [Element], text: &str) {
    if !text.is_empty() {
        append(open, Node::Text(decode(text)));
    }
}

fn close_last(open: &mut Vec<Element>) {
    if let Some(element) = open.pop() {
        append(open, Node::Element(element));
    }
}

/// Closes the innermost of `tags` and what is open in it, unless one of `within` is nearer.
fn close(open: &mut Vec<Element>, tags: &[&str], within: &[&str]) {
    let mut at = open.len();
    while at > 1 {
        at -= 1;
        let tag = open[at].tag.as_str();
        if within.contains(&tag) {
            return;
        }
        if tags.contains(&tag) {
            while open.len() > at {
                close_last(open);
            }
            return;
        }
    }
}

/// Closes the elements whose end tag HTML lets a form leave out.
fn close_implied(open: &mut Vec<Element>, tag: &str) {
    match tag {
        "li" => close(open, &["li"], &["ul", "ol"]),
        "dt" | "dd" => close(open, &["dt", "dd"], &["dl"]),
        "option" => close(open, &["option"], &["select"]),
        "optgroup" => close(open, &["optgroup", "option"], &["select"]),
        "tr" => close(open, &["tr"], &["table"]),
        "td" | "th" => close(open, &["td", "th"], &["tr", "table"]),
        "tbody" | "tfoot" => close(open, &["thead", "tbody"], &["table"]),
        _ => {}
    }
    if is_block(tag) || matches!(tag, "form" | "ol" | "pre" | "table" | "ul") {
        close(open, &["p"], &["button", "td", "th", "li"]);
    }
}

fn is_void(tag: &str) -> bool {
    matches!(
        tag,
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "source"
            | "track"
            | "wbr"
    )
}

/// The element of a start tag, and what follows the tag.
fn read_tag(text: &str) -> (Element, &str) {
    let ends_name = |c: char| c.is_whitespace() || matches!(c, '/' | '>');
    let end = text.find(ends_name).unwrap_or(text.len());
    let mut element = Element {
        tag: text[..end].to_ascii_lowercase(),
        ..Element::default()
    };
    let mut rest = &text[end..];
    loop {
        rest = rest.trim_start_matches(|c: char| c.is_whitespace() || c == '/');
        if rest.is_empty() {
            return (element, "");
        }
        if let Some(after) = rest.strip_prefix('>') {
            return (element, after);
        }
        let end = rest[1..]
            .find(|c: char| ends_name(c) || c == '=')
            .map_or(rest.len(), |end| end + 1);
        // The first character can be longer than one byte.
        let end = (end..=rest.len())
            .find(|end| rest.is_char_boundary(*end))
            .unwrap_or(rest.len());
        let name = rest[..end].to_ascii_lowercase();
        rest = &rest[end..];
        let mut value = String::new();
        if let Some(after) = rest.trim_start().strip_prefix('=') {
            let after = after.trim_start();
            let quote = after.chars().next().filter(|c| matches!(c, '"' | '\''));
            let (own, following) = match quote {
                Some(quote) => after[1..].split_once(quote).unwrap_or((&after[1..], "")),
                None => {
                    let end = after.find(|c: char| c.is_whitespace() || c == '>');
                    after.split_at(end.unwrap_or(after.len()))
                }
            };
            value = decode(own);
            rest = following;
        }
        if element.attr(&name).is_none() {
            element.attrs.push((name, value));
        }
    }
}

/// Replaces the character references a model writes.
fn decode(text: &str) -> String {
    let mut decoded = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        decoded.push_str(&rest[..at]);
        rest = &rest[at + 1..];
        let end = rest.find(';').filter(|end| *end <= 10);
        match end.and_then(|end| Some((character(&rest[..end])?, end))) {
            Some((c, end)) => {
                decoded.push(c);
                rest = &rest[end + 1..];
            }
            None => decoded.push('&'),
        }
    }
    decoded + rest
}

fn character(name: &str) -> Option<char> {
    if let Some(number) = name.strip_prefix('#') {
        let code = match number.strip_prefix(['x', 'X']) {
            Some(hex) => u32::from_str_radix(hex, 16).ok()?,
            None => number.parse().ok()?,
        };
        return char::from_u32(code);
    }
    Some(match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => '\u{a0}',
        "copy" => '©',
        "times" => '×',
        "middot" => '·',
        "ndash" => '–',
        "mdash" => '—',
        "lsquo" => '‘',
        "rsquo" => '’',
        "ldquo" => '“',
        "rdquo" => '”',
        "bull" => '•',
        "hellip" => '…',
        "larr" => '←',
        "rarr" => '→',
        "check" => '✓',
        _ => return None,
    })
}
