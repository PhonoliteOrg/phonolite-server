import { closeModal, confirmAction, openModal, setupDialogs } from "./dialogs.js";
import { beginBusy, clearInlineError, fetchJson, navigateConsole, refreshAfterSuccess, showInlineError, startPolling, toParams } from "./shared.js";

export function libraryIndexStatusText(data) {
  const count = (value) => Number.isSafeInteger(value) && value >= 0;
  const backup = data?.backup;
  const workingBackup = ["preparing", "uploading", "checking", "restoring"].includes(backup?.phase);
  if (workingBackup && backup.message) return backup.message;
  if (data?.status === "scanning") {
    const progress = data.progress;
    if (progress?.phase === "discovering") return "Finding albums…";
    if (progress?.phase === "committing") return "Saving library…";
    if (count(progress?.completed) && count(progress?.total)) {
      const completed = Math.min(progress.completed, progress.total).toLocaleString();
      const total = progress.total.toLocaleString();
      if (progress.phase === "reading_tracks") return `Reading ${completed}/${total} tracks`;
      if (progress.phase === "indexing_albums") return `Indexing ${completed}/${total} albums`;
    }
    return "Indexing library…";
  }
  if (data?.status === "ready" && backup?.message) return backup.message;
  if (data?.status === "ready") {
    const metadata = data.metadata;
    if (!metadata?.phase) return "";
    let label = {
      artists: "Artist sweep",
      album_artists: "Album credits sweep",
      albums: "Album sweep",
    }[metadata.phase] || "Metadata sweep";
    const progress = metadata.progress?.phase === metadata.phase ? metadata.progress : undefined;
    if (progress?.interactive === true) {
      label = { artists: "Artist metadata", album_artists: "Album credits", albums: "Album metadata" }[metadata.phase] || "Metadata";
    }
    const current = progress?.current;
    const hasPosition = progress?.interactive !== true && count(progress?.checked) && count(progress?.total);
    if (hasPosition) {
      // Logs number the item being processed, before its lookup finishes.
      const position = Math.min(Math.min(progress.checked, progress.total) + (current ? 1 : 0), progress.total);
      label += ` [${position}/${progress.total}]`;
    }
    const artist = typeof current?.artist === "string" ? current.artist.trim() : "";
    const album = typeof current?.album === "string" ? current.album.trim() : "";
    const target = metadata.phase === "artists" ? artist : [artist, album].filter(Boolean).join(" — ");
    return target ? `${label}: ${target}` : `${label}${hasPosition ? "" : "…"}`;
  }
  if (data?.status === "unconfigured") return "";
  if (data?.status === "missing") return "Music folder unavailable";
  if (data?.status === "error") return "Indexing failed";
  return "Library status unavailable";
}

const BACKUP_WORKING = ["preparing", "uploading", "checking", "restoring"];

function progressCount(done, total) {
  const count = (value) => Number.isSafeInteger(value) && value >= 0;
  return count(done) && count(total) && total > 0 ? { done: Math.min(done, total), total } : {};
}

// One sidebar line per kind of work, so a scan, a metadata sweep, VIBE indexing and a backup can all show at once.
// `done` and `total` are present only when the work can say how far it has got.
export function libraryStatusLines(data) {
  const lines = [];
  const status = data?.status;
  if (status === "scanning") {
    const progress = data.progress;
    const counted = ["reading_tracks", "indexing_albums"].includes(progress?.phase) ? progressCount(progress.completed, progress.total) : {};
    lines.push({ key: "scan", name: "Scan", status: "scanning", detail: libraryIndexStatusText({ status, progress }), ...counted });
  } else if (status === "missing" || status === "error") {
    lines.push({ key: "library", name: libraryIndexStatusText({ status }), status });
  } else if (status !== undefined && status !== "ready" && status !== "unconfigured") {
    // No status yet (a backup event before the first poll) is not a failed poll.
    lines.push({ key: "library", name: libraryIndexStatusText({ status: "unavailable" }), status: "unavailable" });
  }
  const metadata = data?.metadata;
  if (status === "ready" && metadata?.phase) {
    const progress = metadata.progress?.phase === metadata.phase && metadata.progress?.interactive !== true ? metadata.progress : undefined;
    // Logs number the item being looked up, so the ring counts it as started.
    const counted = progress ? progressCount(progress.checked, progress.total) : {};
    if (counted.total !== undefined && progress.current) counted.done = Math.min(counted.done + 1, counted.total);
    lines.push({ key: "metadata", name: "Metadata", status: "metadata", detail: libraryIndexStatusText({ status, metadata }), ...counted });
  }
  const vibe = data?.vibe;
  if (vibe) {
    const remaining = Number.isSafeInteger(vibe.remaining_seconds) && vibe.remaining_seconds > 0 ? { remaining: vibe.remaining_seconds } : {};
    lines.push({ key: "vibe", name: "VIBE Embeddings", status: "vibe", detail: "Indexing…", ...progressCount(vibe.indexed + vibe.unreadable, vibe.total), ...remaining });
  }
  const backup = data?.backup;
  if (BACKUP_WORKING.includes(backup?.phase) && backup.message) {
    lines.push({ key: "backup", name: backup.kind === "export" ? "Backup" : "Restore", status: "backup", detail: backup.message });
  } else if (backup?.message && status !== "missing") {
    lines.push({ key: "backup", name: backup.message, status: backup.phase === "failed" ? "error" : "backup-waiting" });
  }
  return lines;
}

const statusCount = new Intl.NumberFormat();

// "4 h 12 min left", rounded up to the minute.
export function remainingText(seconds) {
  const minutes = Math.ceil(seconds / 60);
  if (minutes < 1) return "";
  const days = Math.floor(minutes / 1440);
  const hours = Math.floor((minutes % 1440) / 60);
  const parts = days > 0 ? [`${days} d`, hours > 0 && `${hours} h`] : [hours > 0 && `${hours} h`, minutes % 60 > 0 && `${minutes % 60} min`];
  return `${parts.filter(Boolean).join(" ")} left`;
}

function renderStatusLine(element, line) {
  if (element.dataset.status !== line.status) element.dataset.status = line.status;
  const name = element.querySelector(".status-name");
  if (name.textContent !== line.name) name.textContent = line.name;
  let indicator = element.querySelector(".status-progress");
  // Lines that report a state rather than running work have no ring.
  if (!line.detail) { indicator?.remove(); return; }
  if (!indicator) {
    indicator = document.createElement("span");
    indicator.className = "status-progress";
    indicator.tabIndex = 0;
    indicator.setAttribute("role", "img");
    const ring = document.createElement("span");
    ring.className = "status-ring";
    indicator.append(ring);
    element.append(indicator);
  }
  const counted = line.total !== undefined;
  const remaining = counted && line.remaining ? remainingText(line.remaining) : "";
  const suffix = remaining ? ` · ${remaining}` : "";
  const label = counted ? `${statusCount.format(line.done)} of ${statusCount.format(line.total)}${suffix}` : line.detail;
  const tooltip = counted ? `${statusCount.format(line.done)} / ${statusCount.format(line.total)}${suffix}` : line.detail;
  if (indicator.getAttribute("aria-label") !== label) indicator.setAttribute("aria-label", label);
  if (indicator.dataset.tooltip !== tooltip) indicator.dataset.tooltip = tooltip;
  const ring = indicator.querySelector(".status-ring");
  ring.classList.toggle("determinate", counted);
  if (counted) ring.style?.setProperty("--progress", `${Math.round((line.done / line.total) * 100)}%`);
  else ring.style?.removeProperty("--progress");
}

export function setupNavigation() {
  const listeners = [];
  function listen(target, name, callback) {
    if (!target) return;
    target.addEventListener(name, callback);
    listeners.push(() => target.removeEventListener(name, callback));
  }
  const navigationToggle = document.getElementById("navigation-toggle");
  const navigation = document.getElementById("primary-nav");
  const drawer = document.getElementById("navigation-drawer");
  const backdrop = document.getElementById("navigation-backdrop");
  const close = document.getElementById("navigation-close");
  const nav = navigationToggle?.closest(".nav");
  document.documentElement.classList.add("js");
  if (!navigationToggle || !drawer || !nav) return () => {};
  const desktop = window.matchMedia("(min-width: 980px)");

  function markExpanded(expanded) {
    navigationToggle?.setAttribute("aria-expanded", String(expanded));
    navigationToggle?.setAttribute("aria-label", expanded ? "Close navigation" : "Open navigation");
    nav?.classList.toggle("nav-expanded", expanded);
    document.documentElement.classList.toggle("navigation-open", expanded);
  }

  function closeNavigation() {
    closeModal(drawer);
  }

  function syncLayout() {
    const wasExpanded = navigationToggle.getAttribute("aria-expanded") === "true";
    const hadDrawerFocus = drawer.contains(document.activeElement);
    closeNavigation();
    markExpanded(false);
    drawer.inert = !desktop.matches;
    if (desktop.matches) {
      for (const attribute of ["role", "aria-modal", "aria-hidden", "tabindex"]) drawer.removeAttribute(attribute);
      if (wasExpanded && !nav.inert) {
        (navigation?.querySelector('a[aria-current="page"]') || navigation?.querySelector("a[href]"))?.focus();
      }
    } else {
      drawer.setAttribute("aria-hidden", "true");
      if (hadDrawerFocus && !nav.inert) navigationToggle.focus();
    }
  }

  listen(navigationToggle, "click", () => {
    if (desktop.matches) return;
    if (navigationToggle.getAttribute("aria-expanded") === "true") closeNavigation();
    else {
      drawer.inert = false;
      markExpanded(true);
      openModal(drawer);
      close?.focus();
    }
  });
  listen(backdrop, "click", closeNavigation);
  listen(close, "click", closeNavigation);
  listen(drawer, "click", (event) => {
    if (event.defaultPrevented) return;
    if (event.target.closest("a[href]")) closeNavigation();
  });
  listen(drawer, "dialog:close", () => {
    markExpanded(false);
    drawer.inert = !desktop.matches;
    if (!desktop.matches && !nav.inert) navigationToggle.focus();
  });
  listen(document.getElementById("nav-modal"), "dialog:close", () => {
    if (!desktop.matches && navigationToggle.getAttribute("aria-expanded") !== "true") navigationToggle.focus();
  });
  listen(desktop, "change", syncLayout);
  syncLayout();
  return () => {
    closeNavigation();
    markExpanded(false);
    listeners.forEach((remove) => remove());
  };
}

export function setupShell() {
  setupDialogs();
  let navigationNode;
  let disposeBindings;
  let stopStatus;
  let libraryStatus;
  let disposed = false;

  function bindNavigation() {
    const disposeNavigation = setupNavigation();
    const controller = new AbortController();
    const listeners = [];
    function listen(target, name, callback) {
      if (!target) return;
      target.addEventListener(name, callback);
      listeners.push(() => target.removeEventListener(name, callback));
    }
    const toggle = document.getElementById("nav-menu-toggle");
    const modal = document.getElementById("nav-modal");
    const actionError = document.getElementById("server-action-error");
    listen(toggle, "click", () => { clearInlineError(actionError); openModal(modal); });
    listen(modal, "submit", async (event) => {
      const form = event.target;
      if (event.defaultPrevented || !form.matches('form[action="/logout"]')) return;
      event.preventDefault();
      const button = form.querySelector('button[type="submit"]');
      if (button?.disabled) return;
      clearInlineError(actionError);
      const finish = beginBusy(button, "Signing out");
      try {
        const data = await fetchJson("/logout", toParams(form), { signal: controller.signal });
        if (!controller.signal.aborted) await navigateConsole(data.redirect || "/login", { replace: true, force: true });
      } catch (error) {
        if (error.name !== "AbortError" && !controller.signal.aborted) showInlineError(actionError, error.message);
      } finally {
        finish();
      }
    });
    listen(modal, "click", async (event) => {
      const button = event.target.closest("button[data-action]");
      if (!button || button.disabled) return;
      const action = button.dataset.action;
      if (action !== "restart" && action !== "shutdown") return;
      const label = action === "restart" ? "restart" : "shut down";
      if (!(await confirmAction({
        title: action === "restart" ? "Restart server?" : "Shut down server?",
        message: `Are you sure you want to ${label} the server?`,
        confirmLabel: action === "restart" ? "Restart server" : "Shut down",
        danger: true,
      }))) return;
      if (controller.signal.aborted) return;
      clearInlineError(actionError);
      const finish = beginBusy(button, action === "restart" ? "Restarting server" : "Shutting down server");
      try {
        await fetchJson(`/actions/${action}`, new URLSearchParams(), { signal: controller.signal });
        if (controller.signal.aborted) return;
        closeModal(modal);
      } catch (error) {
        if (error.name !== "AbortError" && !controller.signal.aborted) showInlineError(actionError, error.message);
      } finally {
        finish();
      }
    });
    return () => {
      controller.abort();
      listeners.forEach((remove) => remove());
      disposeNavigation();
    };
  }

  function stopWatchingLibrary() {
    const stop = stopStatus;
    stopStatus = undefined;
    stop?.();
  }

  // Lines are updated in place, so a focused ring keeps its focus and tooltip across polls.
  function updateIndexStatus(data) {
    const list = document.getElementById("library-index-status");
    if (!list) return;
    const lines = libraryStatusLines(data);
    const existing = new Map(Array.from(list.querySelectorAll(".nav-library-status"), (element) => [element.dataset.line, element]));
    lines.forEach((line, index) => {
      let element = existing.get(line.key);
      existing.delete(line.key);
      if (!element) {
        element = document.createElement("p");
        element.className = "nav-library-status";
        element.dataset.line = line.key;
        const name = document.createElement("span");
        name.className = "status-name";
        element.append(name);
      }
      renderStatusLine(element, line);
      // Moving a node drops its focus, so only lines out of place are moved.
      if (list.children[index] !== element) list.insertBefore(element, list.children[index] || null);
    });
    existing.forEach((element) => element.remove());
    const hidden = lines.length === 0;
    if (list.hidden !== hidden) list.hidden = hidden;
  }

  function watchLibrary() {
    if (disposed || !navigationNode || stopStatus) return;
    stopStatus = startPolling(async (signal) => {
      try {
        const data = await fetchJson("/status/library", undefined, { signal });
        if (signal.aborted || disposed || !navigationNode) return;
        // The initial view can be rendered during a scan that finishes before
        // the first poll. Keep that state as layout-free page metadata.
        const wasScanning = libraryStatus?.status === "scanning" ||
          (!libraryStatus && Boolean(document.querySelector('[data-library-scanning="true"]')));
        const wasGatheringMetadata = Boolean(libraryStatus?.metadata?.phase);
        const backupRestored = data?.backup?.kind === "restore" && data.backup.phase === "complete" &&
          (libraryStatus?.backup?.id !== data.backup.id || libraryStatus?.backup?.phase !== "complete");
        libraryStatus = data;
        updateIndexStatus(data);
        const scanFinished = wasScanning && data?.status && data.status !== "scanning";
        // Refresh Library when stored data changes; retain other mounted pages.
        if ((scanFinished || backupRestored || (data?.status === "ready" && wasGatheringMetadata && !data.metadata?.phase)) && document.body.dataset.page === "library") await refreshAfterSuccess();
      } catch (error) {
        if (error.name !== "AbortError" && !signal.aborted && !disposed) updateIndexStatus({ status: "unavailable" });
      }
    }, 2000);
  }
  function scanStarted() {
    if (disposed || !navigationNode) return;
    libraryStatus = { status: "scanning", progress: { phase: "discovering" } };
    updateIndexStatus(libraryStatus);
    stopWatchingLibrary();
    watchLibrary();
  }
  document.addEventListener("library:scan-started", scanStarted);
  function backupUpdated(event) {
    if (disposed || !navigationNode) return;
    updateIndexStatus({ ...libraryStatus, backup: event.detail });
    stopWatchingLibrary();
    watchLibrary();
  }
  document.addEventListener("library:backup-updated", backupUpdated);

  function sync() {
    if (disposed) return;
    const navigation = document.getElementById("primary-nav");
    if (navigation !== navigationNode) {
      stopWatchingLibrary();
      libraryStatus = undefined;
      disposeBindings?.();
      navigationNode = navigation;
      disposeBindings = navigation ? bindNavigation() : undefined;
    }
    if (!navigationNode) stopWatchingLibrary();
    else watchLibrary();
  }
  function dispose() {
    if (disposed) return;
    disposed = true;
    stopWatchingLibrary();
    document.removeEventListener("library:scan-started", scanStarted);
    document.removeEventListener("library:backup-updated", backupUpdated);
    disposeBindings?.();
  }
  dispose.sync = sync;
  sync();
  return dispose;
}
