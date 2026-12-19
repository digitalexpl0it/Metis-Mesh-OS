#!/usr/bin/env python3
"""Generate web/market.html from market/catalog.json.

Also:
  - decodes MTPK theme packs for palette swatches
  - writes wallpaper thumbnails under web/thumbs/wpaper/
"""

from __future__ import annotations

import html
import json
import pathlib
import struct

ROOT = pathlib.Path(__file__).resolve().parents[1]
CATALOG = ROOT / "market" / "catalog.json"
ICONS = ROOT / "web" / "icons"
OUT = ROOT / "web" / "market.html"
THUMB_DIR = ROOT / "web" / "thumbs" / "wpaper"

ICON_FALLBACK = "market"

PACK_ICONS = {
    "theme": "emoji",
    "lang": "files",
    "wallpaper": "map",
    "emoji": "emoji",
}

# Prefer these MTPK tags for the swatch row (bg → accent → text → accent soft).
SWATCH_PRIORITY = (
    "bg_deep",
    "bg_solid",
    "bg_grad_start",
    "accent",
    "text_primary",
    "bg_grad_end",
    "bg_mid",
    "card_tint",
)

TAG_NAMES = {
    0x01: "bg_deep",
    0x02: "bg_mid",
    0x05: "card_tint",
    0x0A: "text_primary",
    0x0D: "accent",
    0x0F: "bg_solid",
    0x10: "bg_grad_start",
    0x11: "bg_grad_end",
}


def icon_exists(name: str) -> bool:
    return (ICONS / f"{name}.svg").is_file()


def resolve_icon(name: str | None) -> str:
    key = (name or "").strip() or ICON_FALLBACK
    if icon_exists(key):
        return key
    return ICON_FALLBACK if icon_exists(ICON_FALLBACK) else key


def decode_theme_colors(path: pathlib.Path) -> list[str]:
    """Return up to 4 distinct #RRGGBB swatches from an MTPK theme pack."""
    raw = path.read_bytes()
    if len(raw) < 12 or raw[:4] != b"MTPK":
        return []
    body = raw[12:]
    off = 0
    try:
        nlen = body[off]
        off += 1 + nlen
        alen = body[off]
        off += 1 + alen
        tlv_count = struct.unpack_from("<H", body, off)[0]
        off += 2
    except (IndexError, struct.error):
        return []

    colors: dict[str, str] = {}
    for _ in range(tlv_count):
        if off + 3 > len(body):
            break
        tag = body[off]
        off += 1
        ln = struct.unpack_from("<H", body, off)[0]
        off += 2
        if off + ln > len(body):
            break
        val = body[off : off + ln]
        off += ln
        if tag in TAG_NAMES and ln == 4:
            argb = struct.unpack_from("<I", val)[0]
            colors[TAG_NAMES[tag]] = f"#{argb & 0xFFFFFF:06x}"

    out: list[str] = []
    seen: set[str] = set()
    for key in SWATCH_PRIORITY:
        hex_c = colors.get(key)
        if not hex_c or hex_c in seen:
            continue
        seen.add(hex_c)
        out.append(hex_c)
        if len(out) >= 4:
            break
    return out


def write_wallpaper_thumb(src: pathlib.Path, dest: pathlib.Path) -> bool:
    """Write a small JPEG/PNG preview; falls back to copying the PNG."""
    dest.parent.mkdir(parents=True, exist_ok=True)
    try:
        from PIL import Image

        with Image.open(src) as im:
            im = im.convert("RGB")
            im.thumbnail((160, 120))
            dest = dest.with_suffix(".jpg")
            im.save(dest, "JPEG", quality=82, optimize=True)
        return True
    except Exception:
        try:
            dest.write_bytes(src.read_bytes())
            return True
        except OSError:
            return False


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


def render_pack_card(pack: dict) -> str:
    kind = str(pack.get("kind", "pack"))
    name = html.escape(str(pack.get("name", "")))
    file_rel = str(pack.get("file", ""))
    file_path = ROOT / "market" / file_rel if file_rel else None

    extras = ""
    if kind == "theme" and file_path and file_path.is_file():
        swatches = decode_theme_colors(file_path)
        if swatches:
            dots = "".join(
                f'<span class="pack-dot" style="background:{html.escape(c)}" title="{html.escape(c)}"></span>'
                for c in swatches
            )
            extras = f'<div class="pack-swatches" aria-hidden="true">{dots}</div>'
    elif kind == "wallpaper" and file_path and file_path.is_file():
        stem = file_path.stem.lower()
        thumb_rel = f"thumbs/wpaper/{stem}.jpg"
        thumb_path = ROOT / "web" / thumb_rel
        if write_wallpaper_thumb(file_path, thumb_path):
            # Prefer .jpg; fall back if copy kept .png
            if not thumb_path.is_file():
                png = thumb_path.with_suffix(".png")
                if png.is_file():
                    thumb_rel = f"thumbs/wpaper/{stem}.png"
            extras = (
                f'<div class="pack-wp-thumb">'
                f'<img src="{html.escape(thumb_rel)}" alt="" width="160" height="120" loading="lazy" />'
                f"</div>"
            )

    return (
        f'          <div class="pack-card">\n'
        f'            <span class="pack-chip">{name}</span>\n'
        f"            {extras}\n"
        f"          </div>\n"
    )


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

    parts = [HEADER.format(fallback=ICON_FALLBACK, icon_rules=icon_rules)]
    for app in apps:
        name = html.escape(str(app.get("name", "")))
        cat = html.escape(str(app.get("category", "")))
        desc = html.escape(str(app.get("description", "")))
        ver = html.escape(str(app.get("version", "")))
        icon = resolve_icon(app.get("icon"))
        min_fw = str(app.get("min_firmware", ""))
        # Every release runs API 2 apps; only call out newer requirements.
        req = (
            f'<p style="color:#f59e0b;font-weight:600;font-size:0.8rem;margin-top:0.25rem">'
            f"Requires firmware v{html.escape(min_fw)}+</p>"
            if min_fw and min_fw != "0.1.0"
            else ""
        )
        parts.append(
            f"""          <article class="market-app">
            <div class="market-thumb" aria-hidden="true">
              <img src="icons/{html.escape(icon)}.svg" alt="" width="24" height="24" />
            </div>
            <div class="market-app-body">
              <h3>{name} <span style="color:var(--muted);font-weight:400;font-size:0.85rem">v{ver}</span></h3>
              <p>{desc}</p>{req}
            </div>
            <span class="cat">{cat}</span>
          </article>
"""
        )
    parts.append(FOOTER_START)

    by_kind: dict[str, list[dict]] = {}
    for pack in packs:
        kind = str(pack.get("kind", "pack"))
        by_kind.setdefault(kind, []).append(pack)

    kind_labels = {
        "theme": "Themes",
        "lang": "Languages",
        "wallpaper": "Wallpapers",
        "emoji": "Emoji",
    }
    # Stable order: themes, langs, wallpapers, emoji, then anything else.
    kind_order = ["theme", "lang", "wallpaper", "emoji"] + [
        k for k in by_kind if k not in ("theme", "lang", "wallpaper", "emoji")
    ]

    for kind in kind_order:
        pack_list = by_kind.get(kind) or []
        if not pack_list:
            continue
        label = html.escape(kind_labels.get(kind, kind.title()))
        pack_icon = PACK_ICONS.get(kind, ICON_FALLBACK)
        parts.append(
            f'        <p style="margin:1rem 0 0.35rem;color:var(--ink);display:flex;align-items:center;gap:0.45rem">'
            f'<span class="icon icon-sm icon-app-{html.escape(pack_icon)}" aria-hidden="true"></span>'
            f"<strong>{label}</strong></p>\n"
        )
        parts.append('        <div class="pack-strip">\n')
        for pack in pack_list:
            parts.append(render_pack_card(pack))
        parts.append("        </div>\n")

    parts.append(FOOTER_END)
    OUT.write_text("".join(parts), encoding="utf-8")
    print(f"Wrote {OUT.relative_to(ROOT)} ({len(apps)} apps, {len(packs)} packs)")


if __name__ == "__main__":
    main()
