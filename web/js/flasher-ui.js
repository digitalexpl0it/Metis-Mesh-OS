import { flash, webSerialSupported } from "./flash-engine.js";

const MANIFESTS = {
  upgrade: "./manifest-update.json",
  fresh: "./manifest-fresh.json",
};

function $(sel, root = document) {
  return root.querySelector(sel);
}

function appendLog(el, line) {
  const stamp = new Date().toLocaleTimeString();
  el.textContent += `[${stamp}] ${line}\n`;
  el.scrollTop = el.scrollHeight;
}

function setProgress(bar, fill, label, pct, message) {
  const clamped = Math.max(0, Math.min(100, pct ?? 0));
  fill.style.width = `${clamped}%`;
  bar.setAttribute("aria-valuenow", String(clamped));
  label.textContent = message || `${clamped}%`;
}

async function requestPort() {
  try {
    return await navigator.serial.requestPort();
  } catch (err) {
    if (err && err.name === "NotFoundError") {
      throw new Error("No serial port selected.");
    }
    throw err;
  }
}

function init() {
  const openBtn = $("#btn-open-flash");
  const overlay = $("#flash-overlay");
  if (!openBtn || !overlay) return;

  const unsupported = $("#flash-unsupported");
  const panelSetup = $("#flash-setup");
  const panelProgress = $("#flash-progress");
  const modeUpgrade = $("#mode-upgrade");
  const modeFresh = $("#mode-fresh");
  const eraseBox = $("#opt-erase");
  const eraseHint = $("#erase-hint");
  const startBtn = $("#btn-start-flash");
  const closeBtns = overlay.querySelectorAll("[data-flash-close]");
  const statusEl = $("#flash-status");
  const bar = $("#flash-progress-bar");
  const fill = $("#flash-progress-fill");
  const pctLabel = $("#flash-progress-label");
  const logEl = $("#flash-log");
  const logToggle = $("#flash-log-toggle");
  const logPanel = $("#flash-log-panel");
  const doneBtn = $("#btn-flash-done");

  if (!webSerialSupported()) {
    openBtn.hidden = true;
    if (unsupported) unsupported.hidden = false;
    return;
  }

  function syncEraseUi() {
    const fresh = modeFresh.checked;
    eraseBox.disabled = !fresh;
    if (!fresh) eraseBox.checked = false;
    eraseHint.textContent = fresh
      ? "Erases the whole chip before writing. Wipes settings, identity, chats, and /flash."
      : "Erase is only available with Fresh install (Upgrade keeps your data).";
  }

  modeUpgrade.addEventListener("change", syncEraseUi);
  modeFresh.addEventListener("change", syncEraseUi);
  syncEraseUi();

  function openOverlay() {
    overlay.hidden = false;
    overlay.setAttribute("aria-hidden", "false");
    document.body.style.overflow = "hidden";
    panelSetup.hidden = false;
    panelProgress.hidden = true;
    startBtn.disabled = false;
    doneBtn.hidden = true;
    logEl.textContent = "";
    setProgress(bar, fill, pctLabel, 0, "Ready");
    statusEl.textContent = "";
    statusEl.className = "flash-status";
  }

  function closeOverlay() {
    if (startBtn.dataset.busy === "1") return;
    overlay.hidden = true;
    overlay.setAttribute("aria-hidden", "true");
    document.body.style.overflow = "";
  }

  openBtn.addEventListener("click", openOverlay);
  closeBtns.forEach((btn) => btn.addEventListener("click", closeOverlay));
  overlay.addEventListener("click", (e) => {
    if (e.target === overlay) closeOverlay();
  });
  document.addEventListener("keydown", (e) => {
    if (e.key === "Escape" && !overlay.hidden) closeOverlay();
  });

  logToggle.addEventListener("click", () => {
    const open = logPanel.hidden;
    logPanel.hidden = !open;
    logToggle.setAttribute("aria-expanded", open ? "true" : "false");
    logToggle.textContent = open ? "Hide console" : "Show console";
  });

  startBtn.addEventListener("click", async () => {
    const mode = modeFresh.checked ? "fresh" : "upgrade";
    const eraseFirst = mode === "fresh" && eraseBox.checked;
    const manifestPath = MANIFESTS[mode];

    panelSetup.hidden = true;
    panelProgress.hidden = false;
    startBtn.dataset.busy = "1";
    doneBtn.hidden = true;
    logEl.textContent = "";
    setProgress(bar, fill, pctLabel, 0, "Requesting serial port…");
    appendLog(logEl, `Mode: ${mode}${eraseFirst ? " + erase" : ""}`);
    appendLog(logEl, `Manifest: ${manifestPath}`);

    let port;
    try {
      // Keep the port closed. ESPLoader must open it so USB-JTAG reset runs.
      port = await requestPort();
      const info = (port.getInfo && port.getInfo()) || {};
      appendLog(
        logEl,
        `Port selected (VID=${info.usbVendorId != null ? "0x" + info.usbVendorId.toString(16) : "?"}, PID=${info.usbProductId != null ? "0x" + info.usbProductId.toString(16) : "?"})`,
      );
    } catch (err) {
      statusEl.textContent = err.message || String(err);
      statusEl.className = "flash-status error";
      appendLog(logEl, `Error: ${err.message || err}`);
      setProgress(bar, fill, pctLabel, 0, "Cancelled");
      startBtn.dataset.busy = "0";
      doneBtn.hidden = false;
      panelSetup.hidden = false;
      return;
    }

    let manifest;
    try {
      const resp = await fetch(manifestPath);
      if (!resp.ok) throw new Error(`Manifest fetch failed (${resp.status})`);
      manifest = await resp.json();
      appendLog(
        logEl,
        `Firmware ${manifest.version || "?"} · ${manifest.name || "Metis Mesh OS"}`,
      );
    } catch (err) {
      statusEl.textContent = err.message || String(err);
      statusEl.className = "flash-status error";
      appendLog(logEl, `Error: ${err.message || err}`);
      startBtn.dataset.busy = "0";
      doneBtn.hidden = false;
      return;
    }

    await flash(
      (ev) => {
        appendLog(logEl, ev.message || ev.state);
        if (ev.state === "writing" && ev.details && typeof ev.details.percentage === "number") {
          setProgress(
            bar,
            fill,
            pctLabel,
            ev.details.percentage,
            ev.message,
          );
        } else if (ev.state === "erasing") {
          setProgress(bar, fill, pctLabel, ev.details?.done ? 5 : 2, ev.message);
        } else if (ev.state === "preparing") {
          setProgress(bar, fill, pctLabel, ev.details?.done ? 8 : 4, ev.message);
        } else if (ev.state === "initializing") {
          setProgress(bar, fill, pctLabel, ev.details?.done ? 3 : 1, ev.message);
        } else if (ev.state === "finished") {
          setProgress(bar, fill, pctLabel, 100, "All done!");
          statusEl.textContent =
            "Flash complete. Device should reboot into Metis Mesh OS.";
          statusEl.className = "flash-status ok";
        } else if (ev.state === "error") {
          statusEl.textContent = ev.message;
          statusEl.className = "flash-status error";
        }
      },
      port,
      manifestPath,
      manifest,
      eraseFirst,
    );

    try {
      if (port.readable || port.writable) await port.close();
    } catch (_) {
      /* already closed by engine */
    }

    startBtn.dataset.busy = "0";
    doneBtn.hidden = false;
  });

  doneBtn.addEventListener("click", () => {
    startBtn.dataset.busy = "0";
    panelProgress.hidden = true;
    panelSetup.hidden = false;
    doneBtn.hidden = true;
    statusEl.textContent = "";
    statusEl.className = "flash-status";
    setProgress(bar, fill, pctLabel, 0, "Ready");
  });
}

if (document.readyState === "loading") {
  document.addEventListener("DOMContentLoaded", init);
} else {
  init();
}
