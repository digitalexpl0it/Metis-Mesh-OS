# Wallpaper sources

Canonical Market / device files live in [`market/packs/WPAPER/`](../../market/packs/WPAPER/)
as FAT 8.3 names. This folder holds the original authoring copies; edit here, then export
into `market/packs/WPAPER/` before catalog sync.

| Source                  | Device file     | Label              |
|-------------------------|-----------------|--------------------|
| `AlpineMesh.png`        | `ALPINE.PNG`    | Alpine Mesh        |
| `DeepOrbit.png`         | `ORBIT.PNG`     | Deep Orbit         |
| `SierraDusk.png`        | `SIERRA.PNG`    | Sierra Dusk        |
| `TopoRidge.png`         | `TOPO.PNG`      | Topo Ridge         |
| `meshcolor.png`         | `MESHCOL.PNG`   | Mesh Color         |
| `PCBschematic.jpg`      | `PCBSCHEM.PNG`  | PCB Schematic      |
| `PCBschematic_dark.jpg` | `PCBDARK.PNG`   | PCB Dark           |
| `electrowave.jpg`       | `EWAVE.PNG`     | Electro Wave       |
| `electrowavecolor.jpg`  | `EWAVECOL.PNG`  | Electro Wave Color |
| `radiowaves.jpg`        | `RADIOWAV.PNG`  | Radio Waves        |
| `radiowavecolor.jpg`    | `RWAVECOL.PNG`  | Radio Wave Color   |
| `solarsystem.jpg`       | `SOLARSYS.PNG`  | Solar System       |
| `soundwave.jpg`         | `SNDWAVE.PNG`   | Sound Wave         |

## Device spec

- **320×240**, non-interlaced PNG (RGB8 or palette), **≤ 96 KiB** (`MAX_WALLPAPER_BYTES`).
- 8.3 stem (≤ 8 chars, `A-Z0-9_-`) + `.PNG`.
- Larger sources (e.g. 1152×864, also 4:3) are resized with Lanczos and the channels are
  pre-rounded to RGB565 levels (the LCD's colour depth). That loses nothing on the device
  and roughly halves the PNG size, keeping colourful art under the 96 KiB cap.

## Adding a wallpaper

1. Export the PNG into `market/packs/WPAPER/` (spec above).
2. Add a label for the stem in `metis_mesh_core::wallpaper::pretty_label` (otherwise the
   picker shows the raw stem).
3. Add a `kind: "wallpaper"` entry to `market/catalog.json`, then
   `./scripts/sign-market-catalog.sh --secret <FILE>` (refreshes size/sha256 and signs).
4. `python3 scripts/generate-web-market.py` (web Market page + thumbnail).
5. Optional: add it to `WALLPAPERS` in `crates/metis-mesh-web-demo/src/demo_themes.rs`.
6. `cargo test -p metis-mesh-ui --test theme_picker` checks every Market wallpaper against
   the device decoder and label table.
