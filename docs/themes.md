# Themes, wallpapers & the Display filmstrip

Every theme is a `.THE` pack (MTPK, CRC-checked). There are no Slint-side presets: the
picker, firmware and simulator all resolve palettes in Rust and push plain colours into the
`Theme` global.

## Sources

| Tag        | Location                          | Notes |
|------------|-----------------------------------|-------|
| Built-in   | `crates/metis-mesh-firmware/assets/packs/THEMES/*.THE` | Seeded to `/flash/THEMES` on boot (`packs::seed_builtin_packs`, write only if missing/different). Cyan Steel (default), Amber Night, Daylight Crisp, High Contrast, Solar Amber, Nordic Frost, Emerald Night. |
| Market     | `/flash/THEMES` (+ `/sd/THEMES` fallback) | Installed over Wi‑Fi from `market/packs/THEMES/`. |
| Mine       | `/flash/THEMES/USRn.THE`          | Written by **Save as theme** (temp file + rename, power-cut safe). |

Pre-pack settings migrate once and deterministically (`Settings::migrate_legacy_theme`,
triggered by a record without tag 80): `theme::legacy_preset_to_pack` maps the old preset
names (e.g. `Emerald Tactical` → `Emerald Night`); a `"Custom"` look starts from Daylight
Crisp (light) or Cyan Steel and keeps its accent / card edits as overrides; an old High
Contrast flag stays on as the accessibility switch.

## Palette layering

```
pack (.THE) → user overrides (override mask) → high-contrast override → ResolvedTheme → Theme global
```

- `metis_mesh_core::theme::ThemePrefs` holds the user choice: `theme_pack`, `override_mask`,
  `accent_name`, `card_tint`, `card_gradient`, `bg_mode`, `bg_solid`, `bg_grad_start/end`,
  `bg_image_name`, `high_contrast`.
- `override_mask` (`Settings.theme_override_mask`, TLV tag **80**) has bits
  `ov::ACCENT = 1`, `ov::CARD_TINT = 2`, `ov::CARD_GRADIENT = 4`. Only overridden fields win
  over the pack; everything else follows the selected theme.
- Background mode `Theme` uses the pack's gradient; `Black`, `Image`, `Gradient` and `Color`
  are user choices. Selecting a theme clears the mask and turns a custom Gradient/Color
  background back into `Theme` (Black / Image wallpapers are kept).
- High Contrast is both a built-in theme and an accessibility switch (Display & Theme →
  Layout, under Text Size). The switch overrides any theme and is never written into a saved
  user theme.

## UI pieces

- `ui/theme.slint`: `Theme` (plain palette, in-out) and `ThemeSettings` (prefs, card / swatch
  models, `select-theme`, `select-wallpaper`, `customize(kind, index)`, `save-theme(name)`,
  `open-market(kind)`, `thumbs-needed()`).
- `ui/theme_picker.slint`: `PickerStrip` (swipe + edge arrows; tap any card to apply; the strip
  centres the selection but starts flush-left and ends flush-right) and `SwatchRow`.
- `src/theme_catalog.rs`: `ThemeController` owns the theme list and wallpaper thumbnails,
  polls `ThemeSettings` every frame without allocating (`prefs_match`), resolves + applies
  on change and rebuilds the card models. Customize kinds: `accent`, `tint`, `gradient`,
  `bg-gradient`, `bg-solid`, `reset`.
- `src/theme_preview.rs`: card previews are drawn in Rust into PSRAM images (theme 114×78:
  mini window + 5 palette dots; wallpaper 80×60). Unselected previews are cached; wallpaper
  thumbnails are box-filtered from the decoded RGB565 wallpaper, one per loop iteration,
  only after the Display page has been opened (`MAX_THUMBS = 24`).
- Firmware: `theme_ui.rs` (`ThemeUi::poll` — reloads on `request_theme_refresh` /
  `request_wallpaper_refresh`, saves, loads thumbnails, syncs). Settings persist through the
  normal debounced settings write.
- Simulator: `sim_themes.rs` uses the same packs (`include_bytes!`), Market packs from
  `market/packs/`, and user themes in `.cache/THEMES/`.

## Size rules (OTA budget)

The filmstrip costs ~25.5 KiB of the 5 MiB OTA slot. Keep it that way:

- Only use literal font sizes already in the image (11 / 13 / 15 / 20 / 32 px) or
  `* Theme.font-scale` expressions — each new literal size embeds a full glyph set.
- Avoid new glyphs in `.slint` literals (e.g. `＋`, `▴`); reuse `✓ ◀ ▶ ↺ · ▾`.
- Draw previews in Rust instead of Slint component trees; mark multi-call-site helpers
  `#[inline(never)]`.
- No float-constant ternaries such as `opacity: c ? 1.0 : 0.72` (crashes the Xtensa LLVM
  backend); use an overlay rectangle instead.
- Always pass the ELF explicitly to `scripts/check-firmware-size.sh` when building with a
  custom `CARGO_TARGET_DIR`; the default path can point at a stale build.

## Tests

- `cargo test -p metis-mesh-core` — resolve / customize / migration / user-theme names.
- `cargo test -p metis-mesh-ui --test theme_picker` — renders Display & Theme with the
  software renderer using the real packs and wallpapers; checks live apply, override
  clearing, wallpaper pick, High Contrast and Reset. `THEME_SNAPSHOT_DIR=/tmp/snap` writes
  PPM snapshots.
