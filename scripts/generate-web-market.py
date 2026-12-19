#!/usr/bin/env python3
"""Generate web/market.html from market/catalog.json and the firmware's built-in packs.

Sections:
  - Built into the OS (static list below)
  - Pre-installed apps (the firmware's BUILTIN_APPS seed list, parsed from apps.rs)
  - Download from the Market (catalog apps that are not seeded)
  - Themes (built-in + Market) as Settings-style cards from web/thumbs/themes/
  - Wallpapers, languages, emoji

Theme cards are drawn by the firmware's own preview code:
  cargo run -p metis-mesh-web-demo --example web_shots
"""

from __future__ import annotations

import html
import json
import pathlib
import re
import struct
import sys

ROOT = pathlib.Path(__file__).resolve().parents[1]
CATALOG = ROOT / "market" / "catalog.json"
ICONS = ROOT / "web" / "icons"
OUT = ROOT / "web" / "market.html"
WP_THUMBS = ROOT / "web" / "thumbs" / "wpaper"
THEME_THUMBS = ROOT / "web" / "thumbs" / "themes"
FW_PACKS = ROOT / "crates" / "metis-mesh-firmware" / "assets" / "packs"
APPS_RS = ROOT / "crates" / "metis-mesh-firmware" / "src" / "apps.rs"

ICON_FALLBACK = "market"

# Firmware screens that are part of the OS image (not `.mapp` bundles).
OS_APPS = [
    ("Chat", "channels", "Public and private channels plus DMs, with emoji, mentions, delivery hops and share links."),
    ("Contacts", "contacts", "Everyone heard on the mesh with signal, hops and favorites; claim and manage repeaters."),
    ("Maps", "map", "Offline OpenStreetMap tiles from microSD, contact pins, fuzzy search and the Wardrive trail."),
    ("Mentions", "search", "Every @mention in one inbox; swipe left to clear, or clear by age."),
    ("Admin", "repeaters", "Claimed repeaters: status, radio, position and reboot over the mesh."),
    ("Files", "files", "Browse, rename and delete on internal flash and microSD; format and repair."),
    ("Settings", "settings", "Profile, radio and region, channels, Wi-Fi and Bluetooth, display and themes, lock, sound, clock, battery."),
    ("Market", "market", "Install, update and move apps and packs over Wi-Fi or from microSD."),
]

# `mapp::perm` bits, in plain words.
PERMS = [
    (1 << 0, "GPS"),
    (1 << 1, "Radio (listen)"),
    (1 << 2, "Radio (send)"),
    (1 << 3, "Contacts"),
    (1 << 4, "Storage"),
    (1 << 5, "Audio"),
    (1 << 6, "Internet"),
    (1 << 7, "Bluetooth"),
    (1 << 8, "Bluetooth files"),
    (1 << 9, "Radio settings"),
]

LANG_NAMES = {
    "de": "Deutsch",
    "es": "Español",
    "fr": "Français",
    "it": "Italiano",
    "ja": "日本語 (Japanese)",
    "nl": "Nederlands",
    "pt": "Português",
}


def esc(v: object) -> str:
    return html.escape(str(v))


def icon_exists(name: str) -> bool:
    return (ICONS / f"{name}.svg").is_file()


def resolve_icon(name: str | None) -> str:
    key = (name or "").strip() or ICON_FALLBACK
    return key if icon_exists(key) else ICON_FALLBACK


def seeded_app_files() -> list[str]:
    """`BUILTIN_APPS` file names from the firmware (apps installed on first boot)."""
    src = APPS_RS.read_text(encoding="utf-8")
    block = re.search(r"const BUILTIN_APPS: &\[\(&str, &\[u8\]\)\] = &\[(.*?)\];", src, re.S)
    if not block:
        sys.exit("ERROR: BUILTIN_APPS not found in apps.rs")
    return re.findall(r'\("([A-Z0-9_]+\.MAP)"', block.group(1))


def mapp_permissions(path: pathlib.Path) -> int:
    raw = path.read_bytes()
    if raw[:4] != b"MAPP" or len(raw) < 12:
        return 0
    return struct.unpack_from("<I", raw, 8)[0]


def perm_words(bits: int) -> str:
    words = [w for b, w in PERMS if bits & b]
    return ", ".join(words) if words else "No special access"


def theme_name(path: pathlib.Path) -> str:
    raw = path.read_bytes()
    if raw[:4] != b"MTPK" or len(raw) < 13:
        return path.stem.title()
    n = raw[12]
    return raw[13 : 13 + n].decode("utf-8", "replace")


def lang_label(path: pathlib.Path) -> str:
    raw = path.read_bytes()
    if raw[:4] != b"MLPK" or len(raw) < 14:
        return path.stem
    code = raw[13 : 13 + raw[12]].decode("ascii", "replace")
    return LANG_NAMES.get(code, code)


def write_wallpaper_thumb(src: pathlib.Path, dest: pathlib.Path) -> str | None:
    """Writes a 160×120 JPEG preview; falls back to copying the PNG. Returns the web path."""
    dest.parent.mkdir(parents=True, exist_ok=True)
    try:
        from PIL import Image

        jpg = dest.with_suffix(".jpg")
        with Image.open(src) as im:
            im = im.convert("RGB")
            im.thumbnail((160, 120))
            im.save(jpg, "JPEG", quality=82, optimize=True)
        return f"thumbs/wpaper/{jpg.name}"
    except Exception:
        try:
            png = dest.with_suffix(".png")
            png.write_bytes(src.read_bytes())
            return f"thumbs/wpaper/{png.name}"
        except OSError:
            return None


def tag(text: str, kind: str = "") -> str:
    cls = f"tag {kind}".strip()
    return f'<span class="{cls}">{esc(text)}</span>'


def app_card(app: dict, source_tag: str) -> str:
    name = esc(app.get("name", ""))
    icon = resolve_icon(app.get("icon"))
    file_path = ROOT / "market" / str(app.get("file", ""))
    perms = perm_words(mapp_permissions(file_path)) if file_path.is_file() else ""
    size_kb = max(1, round(int(app.get("size", 0)) / 1024))
    tags = [tag(source_tag, "accent"), tag(f"v{app.get('version', '')}"), tag(f"{size_kb} KB")]
    min_fw = str(app.get("min_firmware", ""))
    # Every release runs API 2 apps; only call out newer requirements.
    if min_fw and min_fw != "0.1.0":
        tags.append(tag(f"Requires firmware v{min_fw}+", "warn"))
    return f"""          <article class="market-app">
            <div class="market-thumb" aria-hidden="true">
              <img src="icons/{esc(icon)}.svg" alt="" width="24" height="24" />
            </div>
            <div class="market-app-body">
              <h3>{name}</h3>
              <p>{esc(app.get("description", ""))}</p>
              <div class="tag-row">{"".join(tags)}</div>
              {f'<p class="perm-line">Uses: {esc(perms)}</p>' if perms else ""}
            </div>
            <span class="cat">{esc(app.get("category", ""))}</span>
          </article>
"""


def os_card(name: str, icon: str, desc: str) -> str:
    return f"""          <article class="market-app">
            <div class="market-thumb" aria-hidden="true">
              <img src="icons/{esc(resolve_icon(icon))}.svg" alt="" width="24" height="24" />
            </div>
            <div class="market-app-body">
              <h3>{esc(name)}</h3>
              <p>{esc(desc)}</p>
            </div>
            <span class="cat">Built in</span>
          </article>
"""


def theme_cards(files: list[pathlib.Path], source: str) -> list[str]:
    out = []
    for f in files:
        thumb = THEME_THUMBS / f"{f.stem.lower()}.png"
        if not thumb.is_file():
            print(f"warning: {thumb.relative_to(ROOT)} missing; run the web_shots example", file=sys.stderr)
            continue
        out.append(
            f"""          <figure class="theme-card">
            <img src="thumbs/themes/{esc(thumb.name)}" alt="{esc(theme_name(f))} theme preview" width="228" height="156" loading="lazy" />
            <figcaption><strong>{esc(theme_name(f))}</strong>{tag(source, "accent" if source == "Market" else "")}</figcaption>
          </figure>
"""
        )
    return out


def section(id_: str, label: str, icon: str, title: str, lede: str, body: str) -> str:
    return f"""
      <section class="section" aria-labelledby="{id_}">
        <p class="section-label"><span class="icon icon-sm icon-{icon}" aria-hidden="true"></span>{esc(label)}</p>
        <h2 id="{id_}">{esc(title)}</h2>
        <p>{lede}</p>
{body}      </section>
"""


def main() -> None:
    data = json.loads(CATALOG.read_text(encoding="utf-8"))
    apps = data.get("apps") or []
    packs = data.get("packs") or []
    seeded = set(seeded_app_files())
    pre = [a for a in apps if pathlib.Path(str(a.get("file", ""))).name in seeded]
    dl = [a for a in apps if a not in pre]

    builtin_themes = sorted((FW_PACKS / "THEMES").glob("*.THE"))
    # Default theme first, the rest alphabetical (matches the Settings strip start).
    builtin_themes.sort(key=lambda p: (p.stem != "CYAN", theme_name(p).lower()))
    market_themes = [ROOT / "market" / p["file"] for p in packs if p.get("kind") == "theme"]

    parts = [HEADER]
    parts.append(
        section(
            "os-title", "Built in", "home", "Part of the OS",
            "These screens are part of the firmware itself and always there, no install needed.",
            '        <div class="market-grid">\n' + "".join(os_card(*a) for a in OS_APPS) + "        </div>\n",
        )
    )
    parts.append(
        section(
            "pre-title", "Pre-installed", "market", f"Pre-installed apps ({len(pre)})",
            "Installed on first boot to internal flash, so they work without Wi-Fi or an SD card. "
            "The Market keeps them up to date; you can move them to microSD or remove them.",
            '        <div class="market-grid">\n' + "".join(app_card(a, "Pre-installed") for a in pre) + "        </div>\n",
        )
    )
    if dl:
        parts.append(
            section(
                "dl-title", "Market", "market", f"Download from the Market ({len(dl)})",
                "Open Market on the device over Wi-Fi and tap Install, or copy the <code>.MAP</code> file to "
                "<code>/sd/MARKET/</code> and install it from the SD list.",
                '        <div class="market-grid">\n' + "".join(app_card(a, "Market") for a in dl) + "        </div>\n",
            )
        )

    theme_html = theme_cards(builtin_themes, "Built-in") + theme_cards(market_themes, "Market")
    parts.append(
        section(
            "themes-title", "Look & feel", "theme", f"Themes ({len(theme_html)})",
            "Settings › Display &amp; Theme shows these as a swipeable strip; tap one to apply it instantly. "
            "Customize the accent, cards and background, then Save as theme to keep your own.",
            '        <div class="theme-grid">\n' + "".join(theme_html) + "        </div>\n",
        )
    )

    wall_cards = []
    for p in (q for q in packs if q.get("kind") == "wallpaper"):
        src = ROOT / "market" / str(p.get("file", ""))
        rel = write_wallpaper_thumb(src, WP_THUMBS / src.stem.lower()) if src.is_file() else None
        if rel:
            wall_cards.append(
                f"""          <figure class="wall-card">
            <img src="{esc(rel)}" alt="{esc(p.get("name", ""))} wallpaper" width="160" height="120" loading="lazy" />
            <figcaption>{esc(p.get("name", ""))}</figcaption>
          </figure>
"""
            )
    parts.append(
        section(
            "walls-title", "Wallpapers", "wallpaper", f"Wallpapers ({len(wall_cards)} + Theme and Black)",
            "Every theme also works with its own background or plain black. Image wallpapers download from the Market.",
            '        <div class="wall-grid">\n' + "".join(wall_cards) + "        </div>\n",
        )
    )

    builtin_langs = ["English"] + [lang_label(p) for p in sorted((FW_PACKS / "LANG").glob("*.LPK"))]
    market_langs = [lang_label(ROOT / "market" / p["file"]) for p in packs if p.get("kind") == "lang"]
    lang_html = (
        '        <div class="tag-row roomy">'
        + "".join(tag(n) for n in builtin_langs)
        + "".join(tag(f"{n} · Market", "accent") for n in market_langs)
        + "</div>\n"
    )
    parts.append(
        section(
            "lang-title", "Languages", "lang", f"Languages ({len(builtin_langs) + len(market_langs)})",
            "Switch the whole interface live in Settings, no reboot. Built-in languages are always there; "
            "more download from the Market.",
            lang_html,
        )
    )

    if any(p.get("kind") == "emoji" for p in packs):
        parts.append(
            section(
                "emoji-title", "Emoji", "theme", "Emoji",
                "Common emoji are built in. The full Twemoji pack (about 1 MB) downloads from the Market "
                "for chat bubbles and the emoji picker.",
                "",
            )
        )

    parts.append(FOOTER)
    OUT.write_text("".join(parts), encoding="utf-8")
    print(
        f"Wrote {OUT.relative_to(ROOT)} ({len(OS_APPS)} built in, {len(pre)} pre-installed, "
        f"{len(dl)} downloadable, {len(theme_html)} themes, {len(wall_cards)} wallpapers)"
    )


HEADER = """<!DOCTYPE html>
<html lang="en">
  <head>
    <meta charset="utf-8" />
    <meta name="viewport" content="width=device-width, initial-scale=1" />
    <title>Metis Mesh OS | Market: apps, themes and packs</title>
    <meta
      name="description"
      content="Every app, theme, wallpaper and language for Metis Mesh OS on the T-Deck Plus. All free."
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
        Everything that runs on Metis Mesh OS, and all of it free. Apps are signed
        <code>.mapp</code> bundles that run in a sandbox with only the access they
        list. Open Market on the device over Wi-Fi to install and update, or sideload
        from microSD.
      </p>
"""

FOOTER = """    </main>

    <footer class="site-footer">
      <a class="wordmark" href="./">
        <span class="metis">Metis</span> <span class="mesh">Mesh OS</span>
      </a>
      <span>
        Generated from <code>market/catalog.json</code> ·
        <a href="https://github.com/digitalexpl0it/Metis-Mesh-OS/">GitHub</a>
      </span>
    </footer>
  </body>
</html>
"""


if __name__ == "__main__":
    main()
