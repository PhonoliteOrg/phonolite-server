import { clearInlineError, fetchJson, showInlineError, startPolling } from "./shared.js";

// The VIBE card on the settings page: the live switch, the index and stop buttons, and counts polled while the page is
// open. Every change answers with the new status, so the card always shows what the server holds.
export function setupVibeSettings(scope) {
  const toggle = document.getElementById("vibe-toggle");
  const controls = document.getElementById("vibe-index-controls");
  const indexButton = document.getElementById("vibe-index");
  const stopButton = document.getElementById("vibe-stop");
  const summary = document.getElementById("vibe-summary");
  const error = document.getElementById("vibe-error");
  if (!toggle || !controls || !indexButton || !stopButton || !summary || !error) return;
  const count = new Intl.NumberFormat();

  function describe(status) {
    if (!status.enabled) return "VIBE shuffle is off.";
    const parts = [];
    if (status.progress) {
      const { total, indexed, unreadable } = status.progress;
      parts.push(`Indexing: ${count.format(indexed + unreadable)} of ${count.format(total)} tracks done.`);
    }
    const counts = status.summary;
    if (counts) {
      parts.push(`${count.format(counts.indexed)} of ${count.format(counts.tracks)} tracks indexed, ${count.format(counts.waiting)} waiting.`);
      if (counts.unreadable) parts.push(`${count.format(counts.unreadable)} could not be read; indexing again retries them.`);
    } else {
      parts.push("Track counts appear once the library is ready.");
    }
    if (status.indexing && !status.running) parts.push("New and changed tracks are indexed after each scan.");
    return parts.join(" ");
  }

  function render(status) {
    toggle.checked = status.enabled;
    controls.hidden = !status.enabled;
    indexButton.hidden = status.running;
    stopButton.hidden = !status.running && !status.indexing;
    summary.textContent = describe(status);
  }

  function apply(element, label, url, params, onError) {
    clearInlineError(error);
    return scope.run(element, label, async () => {
      const status = await scope.request(url, params);
      if (!scope.signal.aborted) render(status);
    }, (failure) => { onError?.(); showInlineError(error, failure.message); });
  }

  scope.listen(toggle, "change", async () => {
    const enabled = toggle.checked;
    const params = new URLSearchParams();
    if (enabled) params.set("enabled", "true");
    toggle.disabled = true;
    try { await apply(toggle.closest("label") || toggle, "Updating VIBE", "/settings/vibe/toggle", params, () => { toggle.checked = !enabled; }); }
    finally { toggle.disabled = false; }
  });
  scope.listen(indexButton, "click", () => apply(indexButton, "Starting indexing", "/settings/vibe/index", new URLSearchParams()));
  scope.listen(stopButton, "click", () => apply(stopButton, "Stopping indexing", "/settings/vibe/stop", new URLSearchParams()));

  const stopPolling = startPolling(async (signal) => {
    const status = await fetchJson("/settings/vibe/status", undefined, { signal });
    if (!scope.signal.aborted) render(status);
  }, 3000);
  scope.onDispose(stopPolling);
}
