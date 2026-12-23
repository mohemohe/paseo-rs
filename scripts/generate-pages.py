#!/usr/bin/env python3
"""Generate the GitHub Pages site that publishes Paseo.rs release information.

The desktop app reads `update.json` from the site and offers the published version in the
sidebar when it is newer than the running build. A signed macOS app installs it itself. The page itself is a
small human-readable release index backed by the GitHub releases API.

Usage: python3 scripts/generate-pages.py releases.json _site --repository owner/repo
"""

from __future__ import annotations

import argparse
import html
import json
import pathlib
import re
import sys

APP_NAME = "Paseo.rs"
# How long a release takes to reach every app that updates by itself. A line `<!-- rollout-hours: 0 -->`
# in the release notes changes it, for example for an urgent fix.
ROLLOUT_HOURS = 18
ROLLOUT_PATTERN = re.compile(r"<!--\s*rollout-hours:\s*([0-9]{1,3})\s*-->")
TAG_PATTERN = re.compile(
    r"^v?((?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)"
    r"(?:-(?:0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*)"
    r"(?:\.(?:0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*))*)?"
    r"(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?)$"
)


def fail(message: str) -> None:
    print(f"error: {message}", file=sys.stderr)
    raise SystemExit(1)


def parse_version(tag: str) -> tuple[tuple[int, int, int], tuple[str, ...]] | None:
    match = TAG_PATTERN.match(tag.strip())
    if not match:
        return None
    # Build metadata never participates in precedence and may itself contain hyphens.
    version = match.group(1).split("+", 1)[0]
    core_text, separator, prerelease_text = version.partition("-")
    major, minor, patch = (int(part) for part in core_text.split("."))
    prerelease = tuple(prerelease_text.split(".")) if separator else ()
    return (major, minor, patch), prerelease


def prerelease_order(identifier: str) -> tuple[int, int | str]:
    # SemVer: numeric identifiers sort before alphanumeric ones.
    if identifier.isdigit():
        return (0, int(identifier))
    return (1, identifier)


def sort_key(version: str) -> tuple[tuple[int, int, int], tuple[int, tuple]]:
    parsed = parse_version(version)
    if parsed is None:
        raise ValueError(f"not a SemVer version: {version}")
    core, prerelease = parsed
    if not prerelease:
        # A release sorts after its own prereleases.
        return core, (1, ())
    return core, (0, tuple(prerelease_order(identifier) for identifier in prerelease))


def release_version(release: dict) -> str | None:
    tag = release.get("tag_name") or ""
    if parse_version(tag) is None:
        return None
    return tag[1:] if tag.startswith("v") else tag


def published_releases(releases: list[dict]) -> list[dict]:
    selected = []
    for release in releases:
        if not isinstance(release, dict) or release.get("draft"):
            continue
        version = release_version(release)
        if version is None:
            continue
        selected.append({**release, "_version": version})
    selected.sort(key=lambda release: sort_key(release["_version"]), reverse=True)
    return selected


def rollout_hours(release: dict) -> int:
    match = ROLLOUT_PATTERN.search(release.get("body") or "")
    return int(match.group(1)) if match else ROLLOUT_HOURS


def installable_assets(release: dict) -> list[dict]:
    """The files the desktop app can verify after downloading them."""
    assets = []
    for asset in release.get("assets") or []:
        if not isinstance(asset, dict):
            continue
        algorithm, _, digest = (asset.get("digest") or "").partition(":")
        name, url, size = (asset.get(key) for key in ("name", "browser_download_url", "size"))
        if algorithm == "sha256" and digest and name and url and isinstance(size, int):
            assets.append({"name": name, "url": url, "size": size, "sha256": digest})
    return assets


def render_index(repository: str, releases: list[dict]) -> str:
    cards = []
    for release in releases:
        version = release["_version"]
        tag = release.get("tag_name") or f"v{version}"
        name = release.get("name") or f"{APP_NAME} {tag}"
        url = release.get("html_url") or f"https://github.com/{repository}/releases/tag/{tag}"
        published = (release.get("published_at") or release.get("created_at") or "")[:10]
        notes = (release.get("body") or "").strip()
        badges = []
        if release.get("prerelease"):
            badges.append('<span class="badge">プレリリース</span>')
        assets = [
            asset
            for asset in release.get("assets") or []
            if isinstance(asset, dict) and asset.get("browser_download_url")
        ]
        asset_links = "".join(
            f'<li><a href="{html.escape(asset["browser_download_url"], quote=True)}">'
            f'{html.escape(asset.get("name") or "download")}</a></li>'
            for asset in assets
        )
        cards.append(
            f"""
      <article class="release">
        <header>
          <h2><a href="{html.escape(url, quote=True)}">v{html.escape(version)}</a>{''.join(badges)}</h2>
          <p class="meta">{html.escape(name)} · {html.escape(published)}</p>
        </header>
        {f'<details><summary>リリースノート</summary><pre>{html.escape(notes)}</pre></details>' if notes else ''}
        {f'<ul class="assets">{asset_links}</ul>' if asset_links else ''}
      </article>"""
        )
    body = "\n".join(cards) if cards else '<p class="empty">公開済みのリリースはまだありません。</p>'
    return f"""<!doctype html>
<html lang="ja">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>{APP_NAME} リリース</title>
  <style>
    :root {{
      color-scheme: light dark;
      --background: #f7f7f8;
      --surface: #ffffff;
      --foreground: #1d1d1f;
      --muted: #6e6e73;
      --border: #d8d8dc;
      --accent: #0b6bcb;
    }}
    @media (prefers-color-scheme: dark) {{
      :root {{
        --background: #131315;
        --surface: #1c1c1f;
        --foreground: #f2f2f4;
        --muted: #9a9aa0;
        --border: #34343a;
        --accent: #6cb2ff;
      }}
    }}
    * {{ box-sizing: border-box; }}
    body {{
      margin: 0;
      padding: 48px 16px;
      background: var(--background);
      color: var(--foreground);
      font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif;
      line-height: 1.6;
    }}
    main {{ max-width: 760px; margin: 0 auto; }}
    h1 {{ margin: 0 0 4px; font-size: 28px; }}
    .lead {{ margin: 0 0 32px; color: var(--muted); }}
    .lead a {{ color: var(--accent); }}
    .release {{
      margin-bottom: 16px;
      padding: 20px;
      background: var(--surface);
      border: 1px solid var(--border);
      border-radius: 12px;
    }}
    .release h2 {{ margin: 0; font-size: 18px; }}
    .release h2 a {{ color: var(--foreground); text-decoration: none; }}
    .release h2 a:hover {{ color: var(--accent); }}
    .meta {{ margin: 2px 0 0; color: var(--muted); font-size: 13px; }}
    .badge {{
      margin-left: 8px;
      padding: 1px 8px;
      border: 1px solid var(--border);
      border-radius: 999px;
      color: var(--muted);
      font-size: 11px;
      vertical-align: 2px;
    }}
    details {{ margin-top: 12px; }}
    summary {{ cursor: pointer; color: var(--accent); }}
    pre {{
      overflow-x: auto;
      padding: 12px;
      background: var(--background);
      border-radius: 8px;
      white-space: pre-wrap;
      word-break: break-word;
      font-size: 13px;
    }}
    .assets {{ margin: 12px 0 0; padding-left: 20px; font-size: 13px; }}
    .assets a {{ color: var(--accent); }}
    .empty {{ color: var(--muted); }}
    footer {{ margin-top: 32px; color: var(--muted); font-size: 12px; }}
  </style>
</head>
<body>
  <main>
    <h1>{APP_NAME}</h1>
    <p class="lead">
      公開済みリリースの一覧です。アプリの更新情報は
      <a href="update.json">update.json</a> で配信しています。
      <a href="https://github.com/{html.escape(repository)}/releases">GitHub Releases</a>
    </p>
{body}
    <footer>Generated from GitHub Releases.</footer>
  </main>
</body>
</html>
"""


def write_json(path: pathlib.Path, value: object) -> None:
    path.write_text(
        json.dumps(value, ensure_ascii=False, indent=2, sort_keys=True) + "\n",
        encoding="utf-8",
    )


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("releases", type=pathlib.Path, help="JSON from the GitHub releases API")
    parser.add_argument("output", type=pathlib.Path, help="directory to write the site into")
    parser.add_argument("--repository", required=True, help="owner/repo used for links")
    args = parser.parse_args()

    try:
        raw = json.loads(args.releases.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as error:
        fail(f"could not read {args.releases}: {error}")
    if not isinstance(raw, list):
        fail("the releases API response must be a JSON array")

    releases = published_releases(raw)
    update = next(
        (release for release in releases if not release.get("prerelease")),
        None,
    )

    args.output.mkdir(parents=True, exist_ok=True)
    write_json(
        args.output / "releases.json",
        [
            {
                "version": release["_version"],
                "tag": release.get("tag_name"),
                "name": release.get("name"),
                "url": release.get("html_url"),
                "publishedAt": release.get("published_at"),
                "prerelease": bool(release.get("prerelease")),
                "assets": [
                    {
                        "name": asset.get("name"),
                        "url": asset.get("browser_download_url"),
                        "size": asset.get("size"),
                    }
                    for asset in release.get("assets") or []
                    if isinstance(asset, dict)
                ],
            }
            for release in releases
        ],
    )
    if update is not None:
        write_json(
            args.output / "update.json",
            {
                "version": update["_version"],
                "tag": update.get("tag_name"),
                "name": update.get("name"),
                "url": update.get("html_url"),
                "publishedAt": update.get("published_at"),
                "rolloutHours": rollout_hours(update),
                "assets": installable_assets(update),
            },
        )
    (args.output / "index.html").write_text(
        render_index(args.repository, releases), encoding="utf-8"
    )
    print(
        f"Wrote index.html, releases.json"
        f"{' and update.json (' + update['_version'] + ')' if update else ''}"
        f" to {args.output}"
    )


if __name__ == "__main__":
    main()
