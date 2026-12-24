//! The sign-in pages a browser sees. They are plain HTML without scripts.

const WAITING_PAGE_REFRESH_SECONDS: u32 = 2;

const STYLE: &str = r#"
  :root { color-scheme: light dark; }
  body { margin: 0; font: 15px/1.5 system-ui, -apple-system, "Segoe UI", sans-serif;
    display: flex; min-height: 100vh; align-items: center; justify-content: center;
    background: Canvas; color: CanvasText; }
  main { width: min(420px, calc(100vw - 32px)); padding: 24px; border-radius: 12px;
    border: 1px solid color-mix(in srgb, CanvasText 14%, transparent); }
  h1 { font-size: 18px; margin: 0 0 12px; }
  p { margin: 0 0 12px; }
  .muted { opacity: 0.7; font-size: 13px; }
  .code { font: 600 28px/1.2 ui-monospace, SFMono-Regular, Menlo, monospace;
    letter-spacing: 0.08em; margin: 16px 0; }
  .error { color: #d33; }
  dl { display: grid; grid-template-columns: auto 1fr; gap: 4px 12px; margin: 0 0 12px; }
  dt { opacity: 0.7; }
  dd { margin: 0; overflow-wrap: anywhere; }
  input { font: inherit; padding: 8px; width: 100%; box-sizing: border-box; margin: 0 0 12px;
    text-transform: uppercase; letter-spacing: 0.08em; }
  button { font: inherit; padding: 8px 14px; border-radius: 8px; cursor: pointer; }
  a { color: inherit; }
"#;

fn escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn page(title: &str, body: &str, refresh: bool) -> String {
    let refresh = if refresh {
        format!(r#"<meta http-equiv="refresh" content="{WAITING_PAGE_REFRESH_SECONDS}">"#)
    } else {
        String::new()
    };
    format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="robots" content="noindex">
{refresh}
<title>{}</title>
<style>{STYLE}</style>
</head>
<body><main>{body}</main></body>
</html>"#,
        escape(title)
    )
}

pub(super) fn error(title: &str, message: &str) -> String {
    let body = format!("<h1>{}</h1><p>{}</p>", escape(title), escape(message));
    page(title, &body, false)
}

pub(super) fn waiting(
    client: &str,
    redirect_host: &str,
    verification_code: &str,
    code_path: &str,
) -> String {
    let body = format!(
        r#"<h1>Approve this sign-in in Paseo</h1>
<p>Open Paseo on any device connected to this computer. Check that it shows the same code.</p>
<p class="code">{}</p>
<dl>
<dt>App</dt><dd>{}</dd>
<dt>Returns to</dt><dd>{}</dd>
</dl>
<p class="muted">This page continues on its own after you approve.</p>
<p class="muted">Have an approval code? <a href="{}">Enter an approval code</a></p>"#,
        escape(verification_code),
        escape(client),
        escape(redirect_host),
        escape(code_path)
    );
    page("Approve in Paseo", &body, true)
}

pub(super) struct CodePage<'a> {
    pub client: &'a str,
    pub redirect_host: &'a str,
    pub form_path: &'a str,
    pub waiting_path: &'a str,
    /// Why the browser landed here instead of waiting for the owner.
    pub notice: Option<&'a str>,
    pub error: Option<&'a str>,
}

pub(super) fn code(input: CodePage<'_>) -> String {
    let line = |class: &str, text: Option<&str>| {
        text.map(|text| format!("<p{class}>{}</p>\n", escape(text)))
            .unwrap_or_default()
    };
    let body = format!(
        r#"<h1>Enter an approval code</h1>
{}<p>Create a code in Paseo under Settings, MCP Server.</p>
<dl>
<dt>App</dt><dd>{}</dd>
<dt>Returns to</dt><dd>{}</dd>
</dl>
{}<form method="post" action="{}">
<input name="code" autocomplete="one-time-code" autocapitalize="characters" spellcheck="false"
  maxlength="32" placeholder="XXXXX-XXXXX" required autofocus aria-label="Approval code">
<button type="submit">Approve</button>
</form>
<p class="muted"><a href="{}">Approve in Paseo instead</a></p>"#,
        line("", input.notice),
        escape(input.client),
        escape(input.redirect_host),
        line(r#" class="error""#, input.error),
        escape(input.form_path),
        escape(input.waiting_path)
    );
    page("Enter an approval code", &body, false)
}

#[cfg(test)]
#[test]
fn what_an_app_says_is_escaped() {
    let html = waiting(
        "<script>\"'&",
        "h",
        "123-456",
        "/oauth/authorize/code?a=1&b=2",
    );
    assert!(html.contains("&lt;script&gt;&quot;&#39;&amp;") && !html.contains("<script>"));
    assert!(html.contains("/oauth/authorize/code?a=1&amp;b=2"));
}
