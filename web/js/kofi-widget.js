/**
 * Mount the Ko-fi floating-chat overlay (bottom-left).
 */
const KOFI_HANDLE = "digitalexpl0it";

export function mountKofiWidget() {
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
