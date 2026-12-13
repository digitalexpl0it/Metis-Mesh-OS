/**
 * Thin flash engine adapted from esp-web-tools@10.1.0 flash.js,
 * using the vendored esptool-js ESM bundle.
 *
 * T-Deck Plus uses ESP32-S3 native USB Serial/JTAG (VID 0x303A, PID 0x1001).
 * That path needs UsbJtagSerialReset, not classic DTR/RTS UART-bridge reset.
 */
import {
  ESPLoader,
  Transport,
  UsbJtagSerialReset,
  HardReset,
} from "../vendor/esptool-js/bundle.js";

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

/** Espressif USB Serial/JTAG product id (ESP32-S3 native USB). */
const USB_JTAG_SERIAL_PID = 0x1001;
/** Espressif USB vendor id. */
const ESPRESSIF_VID = 0x303a;

/**
 * Vendored esptool-js writeFlash() still takes a binary *string* (uses charCodeAt).
 * Passing Uint8Array throws `A.charCodeAt is not a function`.
 */
function uint8ToBinaryString(bytes) {
  const u8 = bytes instanceof Uint8Array ? bytes : new Uint8Array(bytes);
  const chunk = 0x8000;
  let out = "";
  for (let i = 0; i < u8.length; i += chunk) {
    out += String.fromCharCode.apply(null, u8.subarray(i, Math.min(i + chunk, u8.length)));
  }
  return out;
}

async function hardResetTransport(transport) {
  try {
    await new HardReset(transport).reset();
  } catch {
    try {
      await transport.device.setSignals({
        dataTerminalReady: false,
        requestToSend: true,
      });
      await sleep(200);
      await transport.device.setSignals({
        dataTerminalReady: false,
        requestToSend: false,
      });
      await sleep(200);
    } catch {
      /* ignore */
    }
  }
}

function portLooksLikeUsbJtag(port) {
  const info = (port.getInfo && port.getInfo()) || {};
  if (info.usbProductId === USB_JTAG_SERIAL_PID) return true;
  if (info.usbVendorId === ESPRESSIF_VID) return true;
  // Chromium sometimes omits IDs; this flasher is T-Deck native USB only.
  if (info.usbProductId == null && info.usbVendorId == null) return true;
  return false;
}

/**
 * Vendored esptool-js picks UsbJtagSerialReset only when getPid() === 0x1001.
 * Force that path for Espressif / unknown IDs so we match meshcore.io / WADAMESH.
 */
function forceUsbJtagPid(transport) {
  const original = transport.getPid.bind(transport);
  transport.getPid = () => {
    try {
      const pid = original();
      if (pid === USB_JTAG_SERIAL_PID) return pid;
    } catch {
      /* fall through */
    }
    return USB_JTAG_SERIAL_PID;
  };
}

/**
 * Older esptool-js detectChip() calls connect(mode, romBaudrate), passing 115200
 * as the *attempt count*. Clamp absurd attempt counts back to a sane retry budget.
 */
function patchConnectAttempts(esploader) {
  const original = esploader.connect.bind(esploader);
  esploader.connect = async (mode = "default_reset", attempts = 7, detecting = false) => {
    if (typeof attempts === "number" && attempts > 32) {
      attempts = 9;
    }
    return original(mode, attempts, detecting);
  };
}

/**
 * @param {(state: object) => void} onEvent
 * @param {SerialPort} port  Must be closed; ESPLoader opens it.
 * @param {string} manifestPath
 * @param {object} manifest
 * @param {boolean} eraseFirst
 */
export async function flash(onEvent, port, manifestPath, manifest, eraseFirst) {
  let build;
  let chipFamily;

  const fire = (stateUpdate) =>
    onEvent({
      ...stateUpdate,
      manifest,
      build,
      chipFamily,
    });

  // Port must stay closed here. Opening it in the UI first makes transport.connect()
  // throw "already open" and skips UsbJtagSerialReset entirely.
  if (port.readable || port.writable) {
    try {
      await port.close();
    } catch {
      /* ignore */
    }
  }

  const transport = new Transport(port);
  const useUsbJtag = portLooksLikeUsbJtag(port);
  if (useUsbJtag) {
    forceUsbJtagPid(transport);
  }

  const esploader = new ESPLoader({
    transport,
    baudrate: 115200,
    romBaudrate: 115200,
    enableTracing: false,
  });
  patchConnectAttempts(esploader);

  fire({
    state: "initializing",
    message: useUsbJtag
      ? "Initializing (USB-JTAG download mode)…"
      : "Initializing…",
    details: { done: false },
  });

  try {
    // Prefetch the class used by constructResetSequency when getPid() is 0x1001.
    if (useUsbJtag && typeof UsbJtagSerialReset !== "function") {
      throw new Error("UsbJtagSerialReset missing from esptool-js bundle");
    }
    await esploader.main();
    await esploader.flashId();
  } catch (err) {
    console.error(err);
    const detail = err && err.message ? String(err.message) : String(err);
    fire({
      state: "error",
      message:
        "Failed to initialize. Close any serial monitor (cargo/espflash), unplug/replug, then retry. " +
        "If it still fails: hold BOOT, tap RESET, release BOOT. " +
        `(${detail})`,
      details: { error: "failed_initialize", details: err },
    });
    try {
      await hardResetTransport(transport);
      await transport.disconnect();
    } catch (_) {
      /* ignore */
    }
    return;
  }

  chipFamily = esploader.chip.CHIP_NAME;
  fire({
    state: "initializing",
    message: `Initialized. Found ${chipFamily}`,
    details: { done: true },
  });

  build = manifest.builds.find((b) => b.chipFamily === chipFamily);
  if (!build) {
    fire({
      state: "error",
      message: `Your ${chipFamily} board is not supported.`,
      details: { error: "not_supported", details: chipFamily },
    });
    await hardResetTransport(transport);
    await transport.disconnect();
    return;
  }

  fire({
    state: "preparing",
    message: "Downloading firmware images…",
    details: { done: false },
  });

  const manifestURL = new URL(manifestPath, location.toString()).toString();
  const fileArray = [];
  let totalSize = 0;

  for (const part of build.parts) {
    const url = new URL(part.path, manifestURL).toString();
    const resp = await fetch(url);
    if (!resp.ok) {
      fire({
        state: "error",
        message: `Downloading ${part.path} failed (${resp.status})`,
        details: { error: "failed_firmware_download" },
      });
      await hardResetTransport(transport);
      await transport.disconnect();
      return;
    }
    const buffer = await resp.arrayBuffer();
    const raw = new Uint8Array(buffer);
    // Binary string required by this esptool-js writeFlash path.
    fileArray.push({ data: uint8ToBinaryString(raw), address: part.offset });
    totalSize += raw.length;
  }

  fire({
    state: "preparing",
    message: "Firmware ready",
    details: { done: true },
  });

  if (eraseFirst) {
    fire({
      state: "erasing",
      message: "Erasing flash…",
      details: { done: false },
    });
    await esploader.eraseFlash();
    fire({
      state: "erasing",
      message: "Device erased",
      details: { done: true },
    });
  }

  fire({
    state: "writing",
    message: "Writing progress: 0%",
    details: { bytesTotal: totalSize, bytesWritten: 0, percentage: 0 },
  });

  let totalWritten = 0;
  try {
    await esploader.writeFlash({
      fileArray,
      flashSize: "keep",
      flashMode: "keep",
      flashFreq: "keep",
      eraseAll: false,
      compress: true,
      reportProgress: (fileIndex, written, total) => {
        const fileLen = fileArray[fileIndex].data.length;
        const uncompressedWritten = (written / total) * fileLen;
        const newPct = Math.floor(
          ((totalWritten + uncompressedWritten) / totalSize) * 100,
        );
        if (written === total) {
          totalWritten += uncompressedWritten;
          return;
        }
        fire({
          state: "writing",
          message: `Writing progress: ${newPct}%`,
          details: {
            bytesTotal: totalSize,
            bytesWritten: totalWritten + written,
            percentage: newPct,
          },
        });
      },
    });
  } catch (err) {
    fire({
      state: "error",
      message: err.message || "Write failed",
      details: { error: "write_failed", details: err },
    });
    await hardResetTransport(transport);
    await transport.disconnect();
    return;
  }

  fire({
    state: "writing",
    message: "Writing complete",
    details: {
      bytesTotal: totalSize,
      bytesWritten: totalWritten || totalSize,
      percentage: 100,
    },
  });

  await sleep(100);
  await hardResetTransport(transport);
  await transport.disconnect();

  fire({
    state: "finished",
    message: "All done!",
  });
}

export function webSerialSupported() {
  return "serial" in navigator && window.isSecureContext;
}
