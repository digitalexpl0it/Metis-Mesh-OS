/**
 * Mount the Ko-fi floating-chat overlay.
 * Prefer the default body float (Ko-fi's intended layout). Also keep a static
 * Donate control in #kofi-widget-slot so support is visible even if CSP/CDN fails.
 */
const KOFI_HANDLE = "digitalexpl0it";
const KOFI_URL = `https://ko-fi.com/${KOFI_HANDLE}`;

function ensureStaticDonateButton(slot) {
  if (slot.querySelector("[data-kofi-static]")) return;
  const link = document.createElement("a");
  link.dataset.kofiStatic = "1";
  link.className = "kofi-donate-btn";
  link.href = KOFI_URL;
  link.target = "_blank";
  link.rel = "noopener noreferrer";
  link.textContent = "Donate";
  link.title = "Support on Ko-fi";
  slot.appendChild(link);
}

export function mountKofiWidget() {
  const slot = document.getElementById("kofi-widget-slot");
  if (slot) ensureStaticDonateButton(slot);

  if (typeof document === "undefined") return;
  if (document.querySelector('script[data-kofi-overlay="1"]')) return;

  const script = document.createElement("script");
  script.src = "https://storage.ko-fi.com/cdn/scripts/overlay-widget.js";
  script.async = true;
  script.dataset.kofiOverlay = "1";
  script.onload = () => {
    if (
      !window.kofiWidgetOverlay ||
      typeof window.kofiWidgetOverlay.draw !== "function"
    ) {
      console.warn("Ko-fi widget failed to load");
      return;
    }
    // No containerId: use Ko-fi's default floating-chat (bottom-left).
    // Stuffing it into a Flash slot fights their CSS (opacity/height/display).
    window.kofiWidgetOverlay.draw(KOFI_HANDLE, {
      type: "floating-chat",
      "floating-chat.donateButton.text": "Donate",
      "floating-chat.donateButton.background-color": "#ffffff",
      "floating-chat.donateButton.text-color": "#323842",
      "floating-chat.stylesheets": "[]",
    });
  };
  script.onerror = () => {
    console.warn("Ko-fi overlay script blocked or unreachable");
  };
  document.body.appendChild(script);
}
