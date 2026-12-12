#!/usr/bin/env python3
"""Generate web/market.html from market/catalog.json."""

from __future__ import annotations

import json
import pathlib
import html

ROOT = pathlib.Path(__file__).resolve().parents[1]
CATALOG = ROOT / "market" / "catalog.json"
OUT = ROOT / "web" / "market.html"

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
  </head>
  <body>
    <header class="site-header">
      <div class="site-header-inner">
        <a class="wordmark" href="./">
          <span class="metis">Metis</span> <span class="mesh">Mesh OS</span>
        </a>
        <nav class="nav" aria-label="Primary">
          <a href="./#flash">Flash</a>
          <a href="./#demo">Demo</a>
          <a href="market.html" aria-current="page">Market</a>
          <a href="guide.html">Guide</a>
        </nav>
      </div>
    </header>

    <main>
      <h1 class="page-title">Market</h1>
      <p class="page-lede">
        Installable apps ship as signed <code>.mapp</code> bundles. On device,
        open Market over Wi‑Fi to sync the GitHub catalog, or sideload from
        microSD. Below is what the catalog currently lists.
      </p>

      <section class="section" style="border-top: 0; padding-top: 0" aria-labelledby="apps-title">
        <p class="section-label">Applications</p>
        <h2 id="apps-title">Apps</h2>
        <div class="market-grid">
"""

FOOTER_START = """
        </div>
      </section>

      <section class="section" aria-labelledby="packs-title">
        <p class="section-label">Packs</p>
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

    parts = [HEADER]
    for app in apps:
        name = html.escape(str(app.get("name", "")))
        cat = html.escape(str(app.get("category", "")))
        desc = html.escape(str(app.get("description", "")))
        ver = html.escape(str(app.get("version", "")))
        parts.append(
            f"""          <article class="market-app">
            <h3>{name} <span style="color:var(--muted);font-weight:400;font-size:0.85rem">v{ver}</span></h3>
            <span class="cat">{cat}</span>
            <p>{desc}</p>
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
        parts.append(f'        <p style="margin:1rem 0 0.35rem;color:var(--ink)"><strong>{label}</strong></p>\n')
        parts.append('        <div class="pack-strip">\n')
        for name in names:
            parts.append(f'          <span class="pack-chip">{html.escape(name)}</span>\n')
        parts.append("        </div>\n")

    parts.append(FOOTER_END)
    OUT.write_text("".join(parts), encoding="utf-8")
    print(f"Wrote {OUT.relative_to(ROOT)} ({len(apps)} apps, {len(packs)} packs)")


if __name__ == "__main__":
    main()
