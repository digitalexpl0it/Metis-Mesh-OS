# Changelog

All notable changes to **Metis Mesh OS** are documented here.

## [0.1.0] — 2026-11-26 (Desktop Simulator Milestone)

### Added
- **SD Files & Local Flash App (`sd_files_view.slint`):**
  - Clickable **Internal Flash (16 MB)** and **microSD (32 GB)** storage cards with live used/free progress bars and percentages.
  - Auto-updating **Quick Folders** that react live to `sd-card-mounted` and Settings `save-to-sd`.
  - Full File Explorer with directory navigation, **Rename** overlay, **Delete** confirmation overlay, and **Format SD Card (FAT32)** with automatic unreadable-card overlay.
- **Channel & DM Settings (`chat_view.slint`):**
  - Top-left Settings (`⚙`) button and far-left Home button in open threads.
  - Adaptive Channel/DM Settings overlay: Mark as Read, Reset Path (DM), Region & Scope overlay page (Channel), 2-column Mute Messages / Mute Mentions pill cards (Channel), Share Secret with tap-to-copy & Copy Key button (Channel), Blocked Users jump to Settings → Contacts, Delete History, and Remove Channel / Delete DM Chat.
- **System Settings & Battery Stats (`settings_view.slint`, `battery.rs`):**
  - New **System** settings page with Keep Chat History selector (`Forever`, `1h`–`30d`), Factory Reset confirmation overlay, Save to SD Card toggle (with SD mount check), and Export/Import SD Backups.
  - **Battery Stats** overlay with 24h 10-minute line graph (respecting 12h/24h clock format), Awake Cycles, Screen On %, and Sleep %.
  - Battery calibration (`Calibrate as Full`) applied across all OS battery indicators and capped at `100%`.
- **UI & Navigation Polish:**
  - Full-screen `320×240` Chat view (expands over top bar while preserving top-edge swipe-down for Quick Settings).
  - Horizontally paged 4×3 **All Apps** drawer with swipe-down to close and clickable page indicator dots.
  - Updated All Apps lineup: added Mentions, Advertise, Signal, Discover, Spectrum, Terminal, Airtime, and GPS; removed Radar, Regions, Radio, Repeaters, and Skyplot placeholders.
  - Converted Settings toggles across Profile, Radio & Mesh, Contacts, Connections, Lock, Sound & Keys, Clock, and Battery to touch-friendly `PillToggleCard` and `FillSliderCard` components.
  - Full live theme audit across every page, overlay, Quick Settings shade, and Lock Screen, plus live OS-wide i18n (`English (US)`, `Español`, `Deutsch`, `Français`).
