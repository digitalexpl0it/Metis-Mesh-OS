import { wireDeviceInput } from "./device-input.js";

const loading = document.getElementById("loading");
const error = document.getElementById("error");
const frame = document.querySelector(".device-frame");
const canvas = document.getElementById("canvas");
const gestureToggle = document.getElementById("gesture-toggle");
const gestureLayer = document.getElementById("gesture-layer");

let modePoll = 0;

function fail(msg) {
  loading.classList.add("hidden");
  error.hidden = false;
  error.textContent = msg;
}

function isControlFlowException(e) {
  const msg = String(e);
  return (
    msg.includes("Using exceptions for control flow") ||
    msg.includes("don't mind me")
  );
}

function waitForFrame() {
  if (!frame || frame.complete) return Promise.resolve();
  return new Promise((resolve, reject) => {
    frame.addEventListener("load", () => resolve(), { once: true });
    frame.addEventListener(
      "error",
      () => reject(new Error("Device frame image failed to load")),
      { once: true }
    );
  });
}

function nextFrames(n = 2) {
  return new Promise((resolve) => {
    const step = () => {
      if (n-- <= 0) resolve();
      else requestAnimationFrame(step);
    };
    requestAnimationFrame(step);
  });
}

function wireGestures() {
  if (!gestureToggle || !gestureLayer) return;
  const saved = sessionStorage.getItem("mmos-demo-gestures") === "1";
  setGestures(saved);
  gestureToggle.addEventListener("click", () => {
    setGestures(!(gestureToggle.getAttribute("aria-pressed") === "true"));
  });
}

function setGestures(on) {
  document.body.classList.toggle("gestures-on", on);
  gestureToggle.setAttribute("aria-pressed", on ? "true" : "false");
  gestureLayer.hidden = !on;
  sessionStorage.setItem("mmos-demo-gestures", on ? "1" : "0");
  if (on) startModePoll();
  else stopModePoll();
}

function startModePoll() {
  stopModePoll();
  syncGestureMode();
  modePoll = window.setInterval(syncGestureMode, 200);
}

function stopModePoll() {
  if (modePoll) {
    window.clearInterval(modePoll);
    modePoll = 0;
  }
}

function syncGestureMode() {
  if (!gestureLayer) return;
  // Published each Slint frame by the WASM demo (`window.__mmosUiMode`).
  const mode =
    typeof window.__mmosUiMode === "string" && window.__mmosUiMode
      ? window.__mmosUiMode
      : "none";
  if (gestureLayer.dataset.mode !== mode) {
    gestureLayer.dataset.mode = mode;
  }
}

async function boot() {
  wireGestures();

  if (location.protocol === "file:") {
    fail(
      "Open this demo over HTTP, not as a file. From the repo root run: python3 -m http.server -d web 8080 then visit http://127.0.0.1:8080/demo/"
    );
    return;
  }

  try {
    await waitForFrame();
    // Layout with non-zero LCD box before Slint/WebGL probes the canvas.
    await nextFrames(2);
    const box = canvas.getBoundingClientRect();
    if (box.width < 8 || box.height < 8) {
      fail(
        `Demo canvas has no size (${box.width.toFixed(0)}×${box.height.toFixed(0)}). Check the device frame CSS.`
      );
      return;
    }

    // Cache-bust both the JS glue and the .wasm (import.meta.url query is not
    // inherited by `new URL('*.wasm', import.meta.url)` inside wasm-bindgen).
    const wasmVer = "0.1.12-g7";
    const wasmMod = await import(`./pkg/metis_mesh_web_demo.js?v=${wasmVer}`);
    const init = wasmMod.default;
    const wasmUrl = new URL(
      `./pkg/metis_mesh_web_demo_bg.wasm?v=${wasmVer}`,
      import.meta.url
    );
    // ui.run() never resolves (winit control-flow throw). Init still wires the app.
    const running = init({ module_or_path: wasmUrl }).catch((e) => {
      if (!isControlFlowException(e)) throw e;
    });
    loading.classList.add("hidden");

    // Slint mounts shortly after start; begin mode polling if Gestures is on.
    await nextFrames(4);
    wireDeviceInput(canvas);
    if (document.body.classList.contains("gestures-on")) startModePoll();
    else syncGestureMode();

    running.catch((e) => {
      if (isControlFlowException(e)) return;
      fail(
        "Could not load the demo WASM. Build with ./scripts/prepare-web-demo.sh and hard-refresh. " +
          String(e)
      );
      console.error(e);
    });
  } catch (e) {
    if (isControlFlowException(e)) {
      loading.classList.add("hidden");
      return;
    }
    fail(
      "Could not load the demo WASM. Build with ./scripts/prepare-web-demo.sh, serve web/ over HTTP, then hard-refresh. " +
        String(e)
    );
    console.error(e);
  }
}

boot();
