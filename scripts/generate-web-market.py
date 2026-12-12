#!/usr/bin/env python3
"""Generate web/market.html from market/catalog.json."""

from __future__ import annotations

import html
import json
import pathlib

ROOT = pathlib.Path(__file__).resolve().parents[1]
CATALOG = ROOT / "market" / "catalog.json"
ICONS = ROOT / "web" / "icons"
OUT = ROOT / "web" / "market.html"

# Catalog icon names → files under web/icons/ (aliases already copied there).
ICON_FALLBACK = "market"

PACK_ICONS = {
    "theme": "emoji",
    "lang": "files",
    "wallpaper": "map",
    "emoji": "emoji",
}


def icon_exists(name: str) -> bool:
    return (ICONS / f"{name}.svg").is_file()


def resolve_icon(name: str | None) -> str:
    key = (name or "").strip() or ICON_FALLBACK
    if icon_exists(key):
        return key
    return ICON_FALLBACK if icon_exists(ICON_FALLBACK) else key


HEADER = """<!DOCTYPE html>
<html lang="en">
  <head>
    <meta charset="utf-8" />
    <meta name="viewport" content="width=device-width, initial-scale=1" />
    <title>Metis Mesh OS — Market</title>
    <meta
      name="description"
      content="Apps and packs available in Metis Market for Metis Mesh OS on the T-Deck Plus."
    />
    <link rel="stylesheet" href="css/site.css" />
    <style>
      .icon-app {{
        --icon: url("icons/{fallback}.svg");
      }}
{icon_rules}
    </style>
  </head>
  <body>
    <header class="site-header">
      <div class="site-header-inner">
        <a class="wordmark" href="./">
          <span class="metis">Metis</span> <span class="mesh">Mesh OS</span>
        </a>
        <nav class="nav" aria-label="Primary">
          <a href="./#flash"><span class="icon icon-sm icon-flash" aria-hidden="true"></span>Flash</a>
          <a href="demo/"><span class="icon icon-sm icon-demo" aria-hidden="true"></span>Demo</a>
          <a href="market.html" aria-current="page"><span class="icon icon-sm icon-market" aria-hidden="true"></span>Market</a>
          <a href="guide.html"><span class="icon icon-sm icon-guide" aria-hidden="true"></span>Guide</a>
        </nav>
      </div>
    </header>

    <main>
      <h1 class="page-title"><span class="icon icon-md icon-market" aria-hidden="true"></span> Market</h1>
      <p class="page-lede">
        Installable apps ship as signed <code>.mapp</code> bundles. On device,
        open Market over Wi‑Fi to sync the GitHub catalog, or sideload from
        microSD. Below is what the catalog currently lists.
      </p>

      <section class="section" style="border-top: 0; padding-top: 0" aria-labelledby="apps-title">
        <p class="section-label"><span class="icon icon-sm icon-market" aria-hidden="true"></span>Applications</p>
        <h2 id="apps-title">Apps</h2>
        <div class="market-grid">
"""

FOOTER_START = """
        </div>
      </section>

      <section class="section" aria-labelledby="packs-title">
        <p class="section-label"><span class="icon icon-sm icon-theme" aria-hidden="true"></span>Packs</p>
        <h2 id="packs-title">Themes, languages &amp; more</h2>
        <p>
          Packs install the same way as apps — themes, language packs,
          wallpapers, and the emoji pack stay off the OTA image and download
          when you need them.
        </p>
"""

FOOTER_END = """
      </section>
    </main>

    <footer class="site-footer">
      <a class="wordmark" href="./">
        <span class="metis">Metis</span> <span class="mesh">Mesh OS</span>
      </a>
      <span>Generated from <code>market/catalog.json</code></span>
    </footer>
  </body>
</html>
"""


def main() -> None:
    data = json.loads(CATALOG.read_text(encoding="utf-8"))
    apps = data.get("apps") or []
    packs = data.get("packs") or []

    icon_names: set[str] = {ICON_FALLBACK}
    for app in apps:
        icon_names.add(resolve_icon(app.get("icon")))
    for kind in PACK_ICONS.values():
        icon_names.add(kind)

    icon_rules = "\n".join(
        f'      .icon-app-{html.escape(name)} {{ --icon: url("icons/{html.escape(name)}.svg"); }}'
        for name in sorted(icon_names)
        if icon_exists(name)
    )

    parts = [
        HEADER.format(fallback=ICON_FALLBACK, icon_rules=icon_rules),
    ]
    for app in apps:
        name = html.escape(str(app.get("name", "")))
        cat = html.escape(str(app.get("category", "")))
        desc = html.escape(str(app.get("description", "")))
        ver = html.escape(str(app.get("version", "")))
        icon = resolve_icon(app.get("icon"))
        parts.append(
            f"""          <article class="market-app">
            <div class="market-thumb" aria-hidden="true">
              <span class="icon icon-app icon-app-{html.escape(icon)}"></span>
            </div>
            <div class="market-app-body">
              <h3>{name} <span style="color:var(--muted);font-weight:400;font-size:0.85rem">v{ver}</span></h3>
              <p>{desc}</p>
            </div>
            <span class="cat">{cat}</span>
          </article>
"""
        )
    parts.append(FOOTER_START)

    by_kind: dict[str, list[str]] = {}
    for pack in packs:
        kind = str(pack.get("kind", "pack"))
        by_kind.setdefault(kind, []).append(str(pack.get("name", "")))

    kind_labels = {
        "theme": "Themes",
        "lang": "Languages",
        "wallpaper": "Wallpapers",
        "emoji": "Emoji",
    }
    for kind, names in by_kind.items():
        label = html.escape(kind_labels.get(kind, kind.title()))
        pack_icon = PACK_ICONS.get(kind, ICON_FALLBACK)
        parts.append(
            f'        <p style="margin:1rem 0 0.35rem;color:var(--ink);display:flex;align-items:center;gap:0.45rem">'
            f'<span class="icon icon-sm icon-app-{html.escape(pack_icon)}" aria-hidden="true"></span>'
            f"<strong>{label}</strong></p>\n"
        )
        parts.append('        <div class="pack-strip">\n')
        for name in names:
            parts.append(f'          <span class="pack-chip">{html.escape(name)}</span>\n')
        parts.append("        </div>\n")

    parts.append(FOOTER_END)
    OUT.write_text("".join(parts), encoding="utf-8")
    print(f"Wrote {OUT.relative_to(ROOT)} ({len(apps)} apps, {len(packs)} packs)")


if __name__ == "__main__":
    main()
