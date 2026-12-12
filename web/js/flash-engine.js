/**
 * Thin flash engine adapted from esp-web-tools@10.1.0 flash.js,
 * using the vendored esptool-js@0.5.3 ESM bundle.
 */
import { ESPLoader, Transport } from "../vendor/esptool-js/bundle.js";

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

async function resetTransport(transport) {
  await transport.device.setSignals({
    dataTerminalReady: false,
    requestToSend: true,
  });
  await sleep(250);
  await transport.device.setSignals({
    dataTerminalReady: false,
    requestToSend: false,
  });
  await sleep(250);
}

/**
 * @param {(state: object) => void} onEvent
 * @param {SerialPort} port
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

  const transport = new Transport(port);
  const esploader = new ESPLoader({
    transport,
    baudrate: 115200,
    romBaudrate: 115200,
    enableTracing: false,
  });

  fire({
    state: "initializing",
    message: "Initializing…",
    details: { done: false },
  });

  try {
    await esploader.main();
    await esploader.flashId();
  } catch (err) {
    console.error(err);
    fire({
      state: "error",
      message:
        "Failed to initialize. Hold BOOT, tap RESET, release BOOT, then try again.",
      details: { error: "failed_initialize", details: err },
    });
    try {
      await resetTransport(transport);
      await transport.disconnect();
    } catch (_) {
      /* ignore */
    }
    return;
  }

  chipFamily = esploader.chip.CHIP_NAME;
  fire({
    state: "initializing",
    message: `Initialized — found ${chipFamily}`,
    details: { done: true },
  });

  build = manifest.builds.find((b) => b.chipFamily === chipFamily);
  if (!build) {
    fire({
      state: "error",
      message: `Your ${chipFamily} board is not supported.`,
      details: { error: "not_supported", details: chipFamily },
    });
    await resetTransport(transport);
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
      await resetTransport(transport);
      await transport.disconnect();
      return;
    }
    const buffer = await resp.arrayBuffer();
    const data = new Uint8Array(buffer);
    fileArray.push({ data, address: part.offset });
    totalSize += data.length;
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
        const uncompressedWritten =
          (written / total) * fileArray[fileIndex].data.length;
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
    await resetTransport(transport);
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
  await resetTransport(transport);
  await transport.disconnect();

  fire({
    state: "finished",
    message: "All done!",
  });
}

export function webSerialSupported() {
  return "serial" in navigator && window.isSecureContext;
}
