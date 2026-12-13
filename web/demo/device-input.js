/**
 * Physical Q10 + trackball hit layer for the Try-demo device chrome.
 * Dispatches KeyboardEvents into Slint's hidden WASM <input> helper.
 */

/** Centers measured from tdeck_mmos.png (563×862). Values are % of device box. */
const KEY_LAYOUT = [
  // row 1
  { id: "q", label: "Q", x: 12.79, y: 67.98, alt: "#" },
  { id: "w", label: "W", x: 21.31, y: 67.98, alt: "1" },
  { id: "e", label: "E", x: 29.48, y: 67.98, alt: "2" },
  { id: "r", label: "R", x: 37.66, y: 67.98, alt: "3" },
  { id: "t", label: "T", x: 46.36, y: 67.98, alt: "(" },
  { id: "y", label: "Y", x: 54.53, y: 67.98, alt: ")" },
  { id: "u", label: "U", x: 61.99, y: 67.98, alt: "_" },
  { id: "i", label: "I", x: 70.69, y: 67.98, alt: "-" },
  { id: "o", label: "O", x: 79.75, y: 67.98, alt: "+" },
  { id: "p", label: "P", x: 86.32, y: 67.98, alt: "@" },
  // row 2
  { id: "a", label: "A", x: 12.79, y: 74.71, alt: "*" },
  { id: "s", label: "S", x: 20.96, y: 74.71, alt: "4" },
  { id: "d", label: "D", x: 28.95, y: 74.71, alt: "5" },
  { id: "f", label: "F", x: 37.48, y: 74.71, alt: "6" },
  { id: "g", label: "G", x: 45.29, y: 74.71, alt: "/" },
  { id: "h", label: "H", x: 55.77, y: 74.71, alt: ":" },
  { id: "j", label: "J", x: 62.88, y: 74.71, alt: ";" },
  { id: "k", label: "K", x: 70.16, y: 74.71, alt: "'" },
  { id: "l", label: "L", x: 78.33, y: 74.71, alt: '"' },
  { id: "Backspace", label: "⌫", x: 88.45, y: 74.71, w: 8.2 },
  // row 3
  { id: "Alt", label: "alt", x: 13.5, y: 82.13, w: 8.0, mod: "alt" },
  { id: "z", label: "Z", x: 21.49, y: 82.13, alt: "7" },
  { id: "x", label: "X", x: 30.37, y: 82.13, alt: "8" },
  { id: "c", label: "C", x: 37.48, y: 82.13, alt: "9" },
  { id: "v", label: "V", x: 45.65, y: 82.13, alt: "?" },
  { id: "b", label: "B", x: 54.0, y: 82.13, alt: "!" },
  { id: "n", label: "N", x: 61.99, y: 82.13, alt: "," },
  { id: "m", label: "M", x: 69.8, y: 82.13, alt: "." },
  { id: "$", label: "$", x: 78.86, y: 82.13, alt: "$" },
  { id: "Enter", label: "↵", x: 87.92, y: 82.13, w: 8.2 },
  // row 4
  { id: "Escape", label: "○", x: 14.21, y: 87.35, w: 7.5 },
  { id: "Shift", label: "⇧", x: 22.2, y: 87.35, w: 7.5, mod: "shift" },
  { id: "0", label: "0", x: 32.68, y: 87.35, alt: "0" },
  { id: " ", label: "␣", x: 50.0, y: 87.35, w: 20.0 },
  { id: "Sym", label: "sym", x: 69.45, y: 87.35, w: 7.5, mod: "sym" },
  { id: "ShiftR", label: "⇧", x: 77.98, y: 87.35, w: 7.5, mod: "shift" },
  { id: "EscapeR", label: "○", x: 88.45, y: 87.35, w: 7.5, key: "Escape" },
];

const TRACKBALL = { x: 48.91, y: 59.11, size: 9.0 };
const STEP_PX = 14;

/**
 * @param {HTMLCanvasElement} canvas
 * @param {{ showHits?: boolean }} [opts]
 */
export function wireDeviceInput(canvas, opts = {}) {
  const device = canvas.closest(".device");
  if (!device) return null;

  const layer = document.createElement("div");
  layer.className = "input-layer";
  layer.setAttribute("aria-hidden", "true");
  if (opts.showHits) layer.classList.add("show-hits");
  device.appendChild(layer);

  const state = {
    shift: false,
    alt: false,
    sym: false,
    inputEl: /** @type {HTMLInputElement | null} */ (null),
  };

  function resolveInput() {
    if (state.inputEl && document.contains(state.inputEl)) return state.inputEl;
    // Slint may insert a transparent <input> immediately before the canvas.
    const prev = canvas.previousElementSibling;
    if (prev && prev.tagName === "INPUT") {
      state.inputEl = /** @type {HTMLInputElement} */ (prev);
      return state.inputEl;
    }
    const found =
      device.querySelector("input") || document.querySelector("body > input, .device input");
    state.inputEl = found instanceof HTMLInputElement ? found : null;
    return state.inputEl;
  }

  /** Prefer Slint's helper input; otherwise the canvas (winit keyboard target). */
  function keyTarget() {
    return resolveInput() || canvas;
  }

  function focusSlint() {
    const el = keyTarget();
    if (!el) return;
    try {
      el.focus({ preventScroll: true });
    } catch {
      el.focus();
    }
  }

  /**
   * @param {string} key DOM KeyboardEvent.key
   * @param {"keydown" | "keyup"} type
   * @param {{ repeat?: boolean }} [extra]
   */
  function dispatchKey(key, type, extra = {}) {
    const target = keyTarget();
    focusSlint();
    const code = domCodeForKey(key);
    const init = {
      key,
      code,
      bubbles: true,
      cancelable: true,
      composed: true,
      repeat: !!extra.repeat,
    };
    target.dispatchEvent(new KeyboardEvent(type, init));
    // Some Slint/winit builds listen on window; avoid double-delivery when the
    // target already bubbles to window (canvas/input). Only re-dispatch for
    // non-bubbling edge cases is unnecessary — bubbling covers window listeners.
  }

  function tapKey(key) {
    dispatchKey(key, "keydown");
    dispatchKey(key, "keyup");
  }

  function flash(el) {
    el.classList.add("pressed");
    window.setTimeout(() => el.classList.remove("pressed"), 120);
  }

  function updateModClasses() {
    layer.classList.toggle("mod-shift", state.shift);
    layer.classList.toggle("mod-alt", state.alt || state.sym);
  }

  for (const spec of KEY_LAYOUT) {
    const btn = document.createElement("button");
    btn.type = "button";
    btn.className = "dev-key";
    btn.dataset.id = spec.id;
    btn.style.left = `${spec.x}%`;
    btn.style.top = `${spec.y}%`;
    const w = spec.w ?? 6.9;
    btn.style.width = `${w}%`;
    // Keep key aspect close to the photo (~38×34 on 563×862).
    btn.style.height = `${((w / 100) * 563 * (34 / 38)) / 862 * 100}%`;
    btn.title = spec.label;
    btn.setAttribute("aria-label", spec.label);
    if (spec.mod) btn.dataset.mod = spec.mod;

    btn.addEventListener("pointerdown", (e) => {
      e.preventDefault();
      e.stopPropagation();
      flash(btn);
      focusSlint();

      if (spec.mod === "shift") {
        state.shift = !state.shift;
        updateModClasses();
        return;
      }
      if (spec.mod === "alt" || spec.mod === "sym") {
        state.alt = !state.alt;
        state.sym = state.alt;
        updateModClasses();
        return;
      }

      const keyName = spec.key || spec.id;
      let out;
      if (keyName === "Backspace" || keyName === "Enter" || keyName === "Escape" || keyName === " ") {
        out = keyName === " " ? " " : keyName;
      } else if ((state.alt || state.sym) && spec.alt) {
        out = spec.alt;
        state.alt = false;
        state.sym = false;
        updateModClasses();
      } else if (state.shift) {
        out = keyName.length === 1 ? keyName.toUpperCase() : keyName;
        state.shift = false;
        updateModClasses();
      } else {
        out = keyName.length === 1 ? keyName.toLowerCase() : keyName;
      }
      tapKey(out);
    });

    layer.appendChild(btn);
  }

  // Trackball
  const ball = document.createElement("button");
  ball.type = "button";
  ball.className = "dev-trackball";
  ball.style.left = `${TRACKBALL.x}%`;
  ball.style.top = `${TRACKBALL.y}%`;
  ball.style.width = `${TRACKBALL.size}%`;
  ball.style.height = `${(TRACKBALL.size / 100) * (563 / 862) * 100}%`;
  ball.title = "Trackball: drag to move focus, click to select, hold to unlock";
  ball.setAttribute("aria-label", "Trackball");
  layer.appendChild(ball);

  let dragging = false;
  let moved = false;
  let lastX = 0;
  let lastY = 0;
  let accX = 0;
  let accY = 0;
  let holdArmed = false;

  ball.addEventListener("pointerdown", (e) => {
    e.preventDefault();
    e.stopPropagation();
    ball.setPointerCapture(e.pointerId);
    dragging = true;
    moved = false;
    holdArmed = true;
    lastX = e.clientX;
    lastY = e.clientY;
    accX = 0;
    accY = 0;
    flash(ball);
    focusSlint();
    // Hold-to-unlock / activate-pressed path uses Enter down.
    dispatchKey("Enter", "keydown");
  });

  ball.addEventListener("pointermove", (e) => {
    if (!dragging) return;
    const dx = e.clientX - lastX;
    const dy = e.clientY - lastY;
    lastX = e.clientX;
    lastY = e.clientY;
    accX += dx;
    accY += dy;
    if (Math.abs(accX) > 4 || Math.abs(accY) > 4) moved = true;

    while (Math.abs(accX) >= STEP_PX) {
      const dir = accX > 0 ? "ArrowRight" : "ArrowLeft";
      accX -= Math.sign(accX) * STEP_PX;
      // Cancel held Enter once we start navigating.
      if (holdArmed) {
        dispatchKey("Enter", "keyup");
        holdArmed = false;
      }
      tapKey(dir);
    }
    while (Math.abs(accY) >= STEP_PX) {
      const dir = accY > 0 ? "ArrowDown" : "ArrowUp";
      accY -= Math.sign(accY) * STEP_PX;
      if (holdArmed) {
        dispatchKey("Enter", "keyup");
        holdArmed = false;
      }
      tapKey(dir);
    }
  });

  function endTrackball(e) {
    if (!dragging) return;
    dragging = false;
    try {
      ball.releasePointerCapture(e.pointerId);
    } catch {
      /* already released */
    }
    if (holdArmed) {
      // Click = short Enter press (already down); release completes activate.
      dispatchKey("Enter", "keyup");
      holdArmed = false;
    } else if (!moved) {
      // Navigation already released Enter; fire a tap.
      tapKey("Enter");
    }
  }

  ball.addEventListener("pointerup", endTrackball);
  ball.addEventListener("pointercancel", endTrackball);

  ball.addEventListener(
    "wheel",
    (e) => {
      e.preventDefault();
      focusSlint();
      if (Math.abs(e.deltaY) >= Math.abs(e.deltaX)) {
        tapKey(e.deltaY > 0 ? "ArrowDown" : "ArrowUp");
      } else {
        tapKey(e.deltaX > 0 ? "ArrowRight" : "ArrowLeft");
      }
    },
    { passive: false }
  );

  // Keep Slint input focused when the user taps the LCD.
  canvas.addEventListener("pointerdown", () => {
    // Let Slint handle the pointer; just ensure keyboard target is ready.
    window.setTimeout(focusSlint, 0);
  });

  // PC keyboard: if focus drifted to body/header, refocus Slint on first key.
  window.addEventListener(
    "keydown",
    (e) => {
      const t = e.target;
      if (t instanceof HTMLInputElement && t !== resolveInput()) return;
      if (t instanceof HTMLAnchorElement || t instanceof HTMLButtonElement) {
        // Allow header / gesture toggle to keep focus unless it's a chrome key.
        if (t.closest(".input-layer")) return;
        if (t.id === "gesture-toggle") return;
      }
      const el = resolveInput();
      if (!el) return;
      if (document.activeElement !== el && document.activeElement !== canvas) {
        // Don't steal focus from the gesture toggle / nav links mid-click.
        if (
          document.activeElement instanceof HTMLAnchorElement ||
          document.activeElement instanceof HTMLButtonElement
        ) {
          return;
        }
        focusSlint();
      }
    },
    true
  );

  // Poll briefly until Slint mounts its helper input.
  let tries = 0;
  const poll = window.setInterval(() => {
    tries += 1;
    if (resolveInput() || tries > 40) window.clearInterval(poll);
  }, 100);

  return {
    layer,
    focusSlint,
    setShowHits(on) {
      layer.classList.toggle("show-hits", on);
    },
  };
}

/** @param {string} key */
function domCodeForKey(key) {
  if (key === " ") return "Space";
  if (key === "Enter") return "Enter";
  if (key === "Backspace") return "Backspace";
  if (key === "Escape") return "Escape";
  if (key.startsWith("Arrow")) return key;
  if (key.length === 1 && /[a-zA-Z]/.test(key)) {
    return `Key${key.toUpperCase()}`;
  }
  if (key.length === 1 && /[0-9]/.test(key)) return `Digit${key}`;
  return "Unidentified";
}
