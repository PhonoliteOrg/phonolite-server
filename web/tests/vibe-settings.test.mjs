import test, { afterEach } from "node:test";
import assert from "node:assert/strict";
import { fetchJson } from "../static/js/shared.js";
import { setupVibeSettings } from "../static/js/vibe-settings.js";

const original = { document: globalThis.document, fetch: globalThis.fetch, window: globalThis.window };
const cleanups = [];
afterEach(() => { cleanups.splice(0).forEach((dispose) => dispose()); Object.assign(globalThis, original); });
async function settle() { for (let i = 0; i < 25; i++) await Promise.resolve(); }

function status(overrides = {}) {
  return { enabled: true, indexing: false, running: false, model_name: "vibe-small-v1", model_label: "VIBE v1",
    summary: { tracks: 1200, indexed: 200, unreadable: 0, waiting: 1000 }, progress: null, ...overrides };
}

class Element {
  hidden = false; checked = false; disabled = false; textContent = ""; listeners = new Map();
  classList = { add() {}, remove() {} };
  addEventListener(type, callback) { this.listeners.set(type, callback); }
  removeEventListener(type) { this.listeners.delete(type); }
  closest() { return null; }
  setAttribute() {}
  async emit(type) { return this.listeners.get(type)?.({}); }
}

function harness(responder) {
  const ids = ["vibe-toggle", "vibe-index-controls", "vibe-index", "vibe-stop", "vibe-summary", "vibe-error"];
  const elements = Object.fromEntries(ids.map((id) => [id, new Element()]));
  const requests = [];
  const timers = new Map();
  let nextTimer = 0;
  globalThis.document = { hidden: false, getElementById: (id) => elements[id] ?? null, addEventListener() {}, removeEventListener() {} };
  globalThis.window = {
    setTimeout: (callback) => { timers.set(++nextTimer, callback); return nextTimer; },
    clearTimeout: (timer) => { timers.delete(timer); },
    addEventListener() {}, removeEventListener() {}, location: { href: "https://console.example/settings" },
  };
  globalThis.fetch = async (url, options) => {
    requests.push({ url, method: options.method, body: options.body?.toString() ?? null });
    const [code, data] = responder(url);
    return { ok: code < 400, status: code, url: "", redirected: false, json: async () => data };
  };
  const controller = new AbortController();
  const disposers = [];
  setupVibeSettings({
    signal: controller.signal,
    onDispose: (callback) => disposers.push(callback),
    listen: (element, name, callback) => element?.addEventListener(name, callback),
    async run(element, label, task, onError) { try { return await task(); } catch (error) { onError(error); } },
    request: (url, params) => fetchJson(url, params, { signal: controller.signal }),
  });
  cleanups.push(() => { controller.abort(); disposers.forEach((dispose) => dispose()); });
  const fireTimers = () => { const pending = [...timers.values()]; timers.clear(); pending.forEach((callback) => callback()); };
  return { ...elements, requests, fireTimers, toggle: elements["vibe-toggle"], controls: elements["vibe-index-controls"],
    index: elements["vibe-index"], stop: elements["vibe-stop"], summary: elements["vibe-summary"], error: elements["vibe-error"] };
}

test("the VIBE rows show counts from the first status poll", async () => {
  const card = harness(() => [200, status()]);
  await settle();

  assert.deepEqual(card.requests.map(({ url, method }) => [url, method]), [["/settings/vibe/status", "GET"]]);
  assert.equal(card.toggle.checked, true);
  assert.equal(card.controls.hidden, false);
  assert.equal(card.index.hidden, false);
  assert.equal(card.stop.hidden, true);
  assert.equal(card.summary.textContent, "200 of 1,200 indexed.");
});

test("starting indexing swaps in the stop button and keeps the done counts", async () => {
  const running = status({ indexing: true, running: true, progress: { total: 1000, indexed: 40, unreadable: 2 } });
  const card = harness((url) => [200, url === "/settings/vibe/index" ? running : status()]);
  await settle();

  await card.index.emit("click");
  await settle();

  assert.deepEqual(card.requests.at(-1), { url: "/settings/vibe/index", method: "POST", body: "" });
  assert.equal(card.index.hidden, true);
  assert.equal(card.stop.hidden, false);
  assert.equal(card.summary.textContent, "200 of 1,200 indexed.", "progress of the pass shows in the sidebar");
});

test("turning VIBE off hides the controls", async () => {
  const card = harness((url) => [200, url === "/settings/vibe/toggle" ? status({ enabled: false }) : status()]);
  await settle();
  card.toggle.checked = false;

  await card.toggle.emit("change");
  await settle();

  assert.deepEqual(card.requests.at(-1), { url: "/settings/vibe/toggle", method: "POST", body: "" });
  assert.equal(card.controls.hidden, true);
  assert.equal(card.summary.textContent, "");
  assert.equal(card.toggle.disabled, false);
});

test("unreadable tracks are counted after the indexed ones", async () => {
  const card = harness(() => [200, status({ summary: { tracks: 1200, indexed: 1190, unreadable: 3, waiting: 7 } })]);
  await settle();

  assert.equal(card.summary.textContent, "1,190 of 1,200 indexed. 3 unreadable.");
});

test("a refused switch is put back and the server's message shown", async () => {
  const card = harness((url) => (url === "/settings/vibe/toggle" ? [500, { error: "could not save config" }] : [200, status({ enabled: false })]));
  await settle();
  card.toggle.checked = true;

  await card.toggle.emit("change");
  await settle();

  assert.equal(card.requests.at(-1).body, "enabled=true");
  assert.equal(card.toggle.checked, false);
  assert.equal(card.error.textContent, "could not save config");
});

test("the card polls again until the settings page is disposed", async () => {
  const card = harness(() => [200, status()]);
  await settle();
  card.fireTimers();
  await settle();
  assert.equal(card.requests.length, 2);

  cleanups.splice(0).forEach((dispose) => dispose());
  card.fireTimers();
  await settle();

  assert.equal(card.requests.length, 2);
});
