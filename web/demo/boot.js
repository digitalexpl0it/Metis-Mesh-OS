const loading = document.getElementById("loading");
const error = document.getElementById("error");
const frame = document.querySelector(".device-frame");
const canvas = document.getElementById("canvas");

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

async function boot() {
  if (location.protocol === "file:") {
    fail(
      "Open this demo over HTTP, not as a file. From the repo root run: python3 -m http.server -d web 8080 — then visit http://127.0.0.1:8080/demo/"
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

    const init = (await import("./pkg/metis_mesh_web_demo.js")).default;
    // ui.run() never resolves — hide loading as soon as WASM starts.
    const running = init();
    loading.classList.add("hidden");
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
