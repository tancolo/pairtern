"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

const MONITOR_HTML_PATH = path.resolve(__dirname, "..", "assets", "monitor.html");

let totalAssertions = 0;
function check(condition, message) {
  totalAssertions += 1;
  assert.ok(condition, message);
}

function checkEqual(actual, expected, message) {
  totalAssertions += 1;
  assert.strictEqual(actual, expected, message);
}

function extractEmbeddedScript(html) {
  const openTag = "<script>";
  const closeTag = "</script>";
  const start = html.indexOf(openTag);
  assert.notStrictEqual(start, -1, "monitor.html must contain <script>");
  const bodyStart = start + openTag.length;
  const end = html.indexOf(closeTag, bodyStart);
  assert.notStrictEqual(end, -1, "monitor.html must contain </script>");
  assert.strictEqual(
    html.indexOf(openTag, end + closeTag.length),
    -1,
    "monitor.html must contain exactly one <script> block"
  );
  return html.slice(bodyStart, end);
}

class FakeClassList {
  constructor(owner) {
    this._owner = owner;
    this._set = new Set();
  }
  _syncFromString(str) {
    this._set.clear();
    for (const part of String(str || "").split(/\s+/)) {
      if (part) {
        this._set.add(part);
      }
    }
  }
  _toString() {
    return Array.from(this._set).join(" ");
  }
  add(...tokens) {
    for (const tok of tokens) {
      if (tok) {
        this._set.add(String(tok));
      }
    }
  }
  remove(...tokens) {
    for (const tok of tokens) {
      this._set.delete(String(tok));
    }
  }
  contains(tok) {
    return this._set.has(String(tok));
  }
}

class FakeTextNode {
  constructor(text) {
    this.nodeType = 3;
    this.tagName = "#TEXT";
    this.textContent = text === undefined || text === null ? "" : String(text);
    this.parentNode = null;
    this.children = [];
  }
  cloneNode() {
    return new FakeTextNode(this.textContent);
  }
}

class FakeElement {
  constructor(tagName, id, ownerDoc) {
    this.nodeType = 1;
    this.tagName = String(tagName).toUpperCase();
    this.id = id || "";
    this._ownerDoc = ownerDoc || null;
    this.classList = new FakeClassList(this);
    this.attributes = new Map();
    this.children = [];
    this.parentNode = null;
    this.listeners = new Map();
    this._text = "";
    this.type = "";
    this.value = "";
    this.selected = false;
    this.disabled = false;
    this.title = "";
    this.open = false;
    this.scrollTop = 0;
    this.focusCount = 0;
  }

  get className() {
    return this.classList._toString();
  }

  set className(val) {
    this.classList._syncFromString(val);
  }

  get firstChild() {
    return this.children.length > 0 ? this.children[0] : null;
  }

  get textContent() {
    if (this.children.length === 0) {
      return this._text;
    }
    return this._text + this.children.map((c) => c.textContent).join("");
  }

  set textContent(val) {
    for (const ch of this.children) {
      ch.parentNode = null;
    }
    this.children = [];
    this._text = val === undefined || val === null ? "" : String(val);
  }

  get isConnected() {
    if (!this._ownerDoc || !this._ownerDoc._byId) {
      return false;
    }
    let cur = this;
    while (cur) {
      if (cur.id && this._ownerDoc._byId.get(cur.id) === cur) {
        return true;
      }
      cur = cur.parentNode;
    }
    return false;
  }

  setAttribute(name, value) {
    this.attributes.set(String(name), String(value));
  }

  getAttribute(name) {
    return this.attributes.has(String(name)) ? this.attributes.get(String(name)) : null;
  }

  removeAttribute(name) {
    this.attributes.delete(String(name));
  }

  appendChild(child) {
    if (child.parentNode) {
      child.parentNode.removeChild(child);
    }
    child.parentNode = this;
    this.children.push(child);
    return child;
  }

  insertBefore(newNode, referenceNode) {
    if (newNode.parentNode) {
      newNode.parentNode.removeChild(newNode);
    }
    newNode.parentNode = this;
    if (!referenceNode) {
      this.children.push(newNode);
      return newNode;
    }
    const idx = this.children.indexOf(referenceNode);
    if (idx === -1) {
      this.children.push(newNode);
    } else {
      this.children.splice(idx, 0, newNode);
    }
    return newNode;
  }

  removeChild(child) {
    const idx = this.children.indexOf(child);
    if (idx !== -1) {
      this.children.splice(idx, 1);
      child.parentNode = null;
    }
    return child;
  }

  cloneNode(deep) {
    const copy = new FakeElement(this.tagName, "", this._ownerDoc);
    copy.className = this.className;
    for (const [k, v] of this.attributes.entries()) {
      copy.attributes.set(k, v);
    }
    copy._text = this._text;
    if (deep) {
      for (const ch of this.children) {
        copy.appendChild(ch.cloneNode(true));
      }
    }
    return copy;
  }

  addEventListener(type, fn) {
    if (!this.listeners.has(type)) {
      this.listeners.set(type, []);
    }
    this.listeners.get(type).push(fn);
  }

  dispatch(type, eventObj) {
    const fns = this.listeners.get(type) || [];
    for (const fn of fns) {
      fn(eventObj || { target: this });
    }
  }

  click() {
    if (this.disabled) {
      return;
    }
    this.dispatch("click", { target: this });
  }

  focus() {
    if (!this.isConnected || this.disabled) {
      return;
    }
    this.focusCount += 1;
    if (this._ownerDoc) {
      this._ownerDoc.activeElement = this;
    }
  }

  showModal() {
    this.open = true;
  }

  close() {
    this.open = false;
  }

  getBoundingClientRect() {
    return { left: 100, right: 700, top: 80, bottom: 580 };
  }
}

function findAll(root, predicate, out) {
  const acc = out || [];
  if (root && root.nodeType === 1 && predicate(root)) {
    acc.push(root);
  }
  if (root && root.children) {
    for (const child of root.children) {
      findAll(child, predicate, acc);
    }
  }
  return acc;
}

function createFakeDocument() {
  const byId = new Map();
  const docListeners = new Map();

  const doc = {
    _byId: byId,
    hidden: false,
    activeElement: null,
    getElementById(id) {
      const found = byId.get(id);
      if (!found) {
        throw new Error("Missing element in fake DOM: #" + id);
      }
      return found;
    },
    createElement(tag) {
      return new FakeElement(tag, "", doc);
    },
    createTextNode(text) {
      return new FakeTextNode(text);
    },
    addEventListener(type, fn) {
      if (!docListeners.has(type)) {
        docListeners.set(type, []);
      }
      docListeners.get(type).push(fn);
    },
    dispatchEvent(type, ev) {
      const fns = docListeners.get(type) || [];
      for (const fn of fns) {
        fn(Object.assign({ target: doc, preventDefault() {} }, ev || {}));
      }
    },
  };

  function register(tag, id, className) {
    const el = new FakeElement(tag, id, doc);
    if (className) {
      el.className = className;
    }
    byId.set(id, el);
    return el;
  }

  const iconBank = register("div", "iconBank", "hidden");
  for (const name of [
    "arrow",
    "right",
    "down",
    "close",
    "check",
    "layers",
    "spark",
    "play",
    "clock",
    "timer",
    "steps",
    "pulse",
    "file",
    "box",
    "code",
    "review",
    "follow",
    "refresh",
    "warn",
  ]) {
    const ic = new FakeElement("svg", "", doc);
    ic.setAttribute("data-ic", name);
    iconBank.appendChild(ic);
  }

  register("div", "appShell", "app-shell theme-neutral");
  register("div", "actorPair", "pair");
  register("span", "rootBadge", "root-chip hidden");
  register("select", "storeSelector", "root-select hidden");
  register("i", "liveDot", "live-dot");
  register("strong", "clock", "");
  register("span", "modeTag", "mode-tag hidden");
  register("section", "banners", "banners hidden");
  register("main", "storePickerView", "picker-panel hidden");
  register("main", "workspaceView", "workspace-main hidden");
  register("b", "taskLabel", "choose-label");
  register("time", "taskTime", "");
  register("select", "taskPicker", "");
  register("h1", "statusHeading", "");
  register("span", "statusChip", "status-chip hidden");
  register("div", "modelBox", "model");
  register("span", "modelName", "model-name");
  register("b", "goalText", "");
  register("div", "stageTrack", "track");
  register("section", "statsBar", "box stats");
  register("b", "statStart", "");
  register("span", "statDurationLabel", "");
  register("b", "statDuration", "");
  register("b", "statSteps", "");
  register("b", "statLastActivity", "");
  register("button", "allLogBtn", "link-btn");
  register("ul", "timeline", "timeline");
  register("div", "docs", "docs");
  register("button", "techDetailBtn", "");
  register("span", "footerMeta", "footer-note");
  register("button", "followLatestBtn", "outline-btn");
  register("button", "refreshNowBtn", "primary-btn");
  register("dialog", "detailDialog", "");
  register("h2", "dialogHeading", "");
  register("button", "dialogCloseBtn", "");
  register("div", "dialogContext", "dialog-context");
  register("div", "dialogBody", "dialog-body");

  return { doc, byId };
}

function makeRun(runId, overrides) {
  return Object.assign(
    {
      run_id: runId,
      mode: "worktree",
      source: "monitored",
      formal_state: "awaiting_review",
      display_status: "awaiting_review",
      next_actor: "orchestrator",
      orchestrator: { kind: "codex", label: "Codex", model: null },
      executor: { kind: "gemini", label: "Gemini", model: "gemini-4-neon-high" },
      task_code: null,
      task_title: null,
      created_at: "2026-04-01T10:00:00Z",
      delivered_at: "2026-04-01T10:01:00Z",
      claimed_at: null,
      resolved_at: null,
      acknowledged_at: null,
      updated_at: "2026-04-01T10:01:00Z",
      last_event_at: "2026-04-01T10:01:00Z",
      delivery_outcome: "success",
      resolution_decision: null,
      resolution_note: null,
      verify_ack_only: false,
      stage: "finished_success",
      liveness: "not_observed",
      observed_steps: 3,
      active_step: null,
      silent_secs: null,
      timeout_secs: 300,
      workspace_label: "demo-wt",
      allowed_count: 1,
      allowed_preview: ["assets/monitor.html"],
      recent_events: [],
      truncated_events: 0,
      dropped_events: 0,
      sidecar_degraded: false,
      issue_count: 0,
      status_note: "Delivery recorded; awaiting review.",
      notification: {
        status: "accepted",
        binding_valid: true,
        reason_code: null,
        uncertain_reason: null,
        detail_code: null,
      },
      delivery_summary: {
        verified: true,
        changed_file_count: 1,
        changed_files_truncated: false,
        changed_files_preview: ["assets/monitor.html"],
        command_count: 1,
        has_unknown_exit_code: false,
        file_mutation_after_last_command: false,
        failure_stage: null,
        failure_code: null,
      },
    },
    overrides || {}
  );
}

function makeSnapshot(runs, overrides) {
  return Object.assign(
    {
      schema: "pairtern.monitor.snapshot.v1",
      generated_at: "2026-04-01T10:05:00Z",
      store_exists: true,
      total_runs: runs.length,
      pending_runs: runs.length,
      completed_runs: 0,
      limit: 50,
      omitted_runs: 0,
      truncated: false,
      has_inconsistent: false,
      last_preflight_error: null,
      runs,
    },
    overrides || {}
  );
}

function makeStoreOption(token, label, pathDisplay) {
  return {
    token,
    label,
    path_display: pathDisplay,
    has_store_dir: true,
    last_seen_at: "2026-04-01T10:00:00Z",
  };
}

function makeJsonResponse(status, bodyObj) {
  return {
    ok: status >= 200 && status < 300,
    status,
    json() {
      return Promise.resolve(bodyObj);
    },
  };
}

function createDeferred() {
  let resolveFn;
  let rejectFn;
  const promise = new Promise((resolve, reject) => {
    resolveFn = resolve;
    rejectFn = reject;
  });
  return { promise, resolve: resolveFn, reject: rejectFn };
}

async function flushMicrotasks(rounds) {
  const n = rounds || 12;
  for (let i = 0; i < n; i += 1) {
    await Promise.resolve();
  }
  await new Promise((resolve) => setImmediate(resolve));
}

function createHarness(scriptSource, fetchHandler, options) {
  const opts = options || {};
  const { doc, byId } = createFakeDocument();
  const intervals = new Map();
  let nextTimerId = 1;
  const fetchCalls = [];
  let fakeNowMs =
    typeof opts.initialNowMs === "number"
      ? opts.initialNowMs
      : Date.parse("2026-04-01T10:05:00Z");

  const RealDate = Date;
  function FakeDate(...args) {
    if (args.length === 0) {
      return new RealDate(fakeNowMs);
    }
    return new RealDate(...args);
  }
  FakeDate.now = () => fakeNowMs;
  FakeDate.parse = RealDate.parse;
  FakeDate.UTC = RealDate.UTC;
  FakeDate.prototype = RealDate.prototype;

  function fakeSetInterval(fn, ms) {
    const id = nextTimerId++;
    intervals.set(id, { fn, ms });
    return id;
  }

  function fakeClearInterval(id) {
    intervals.delete(id);
  }

  function fakeFetch(url, reqOpts) {
    const record = {
      url,
      opts: reqOpts || {},
      signal: reqOpts && reqOpts.signal ? reqOpts.signal : null,
      aborted: false,
    };
    if (record.signal && typeof record.signal.addEventListener === "function") {
      record.signal.addEventListener("abort", () => {
        record.aborted = true;
      });
    }
    fetchCalls.push(record);
    return Promise.resolve(fetchHandler(url, record, fetchCalls.length));
  }

  const sandbox = {
    document: doc,
    fetch: fakeFetch,
    AbortController: globalThis.AbortController,
    setInterval: fakeSetInterval,
    clearInterval: fakeClearInterval,
    encodeURIComponent,
    Date: FakeDate,
    Intl: globalThis.Intl,
    isFinite,
    String,
    Array,
    Object,
    Boolean,
    Number,
    Math,
    Error,
    Promise,
    console,
  };

  const context = vm.createContext(sandbox);
  vm.runInContext(scriptSource, context, { filename: "assets/monitor.html#inline-script" });

  function firePollTick() {
    const active = Array.from(intervals.values()).filter((t) => t.ms === 2500);
    assert.strictEqual(active.length, 1, "expected exactly one active 2500ms poll timer");
    active[0].fn();
  }

  function fireClockTick(advanceMs) {
    if (typeof advanceMs === "number") {
      fakeNowMs += advanceMs;
    }
    const active = Array.from(intervals.values()).filter((t) => t.ms === 1000);
    assert.strictEqual(active.length, 1, "expected exactly one active 1000ms clock timer");
    active[0].fn();
  }

  function fireKeepaliveTick() {
    const active = Array.from(intervals.values()).filter((t) => t.ms === 20000);
    assert.strictEqual(active.length, 1, "expected exactly one active 20000ms keepalive timer");
    active[0].fn();
  }

  function activeTimerIntervals() {
    return Array.from(intervals.values()).map((t) => t.ms).sort((a, b) => a - b);
  }

  function clearAllTimers() {
    intervals.clear();
  }

  function getPickerCards() {
    const picker = byId.get("storePickerView");
    return findAll(picker, (el) => el.classList.contains("store-card"));
  }

  function findStoreButton(labelSubstring) {
    const cards = getPickerCards();
    for (const card of cards) {
      if (card.textContent.includes(labelSubstring)) {
        const btns = findAll(card, (el) => el.tagName === "BUTTON");
        if (btns.length > 0) {
          return btns[0];
        }
      }
    }
    return null;
  }

  function findDocButton(kind) {
    const docs = byId.get("docs");
    const btns = findAll(
      docs,
      (el) => el.tagName === "BUTTON" && el.getAttribute("data-detail-kind") === kind
    );
    return btns.length > 0 ? btns[0] : null;
  }

  function getNoticeBanners() {
    const banners = byId.get("banners");
    return findAll(banners, (el) => el.classList.contains("banner"));
  }

  function workspaceSummaryText() {
    return [
      byId.get("taskLabel").textContent,
      byId.get("taskPicker").textContent,
      byId.get("statusHeading").textContent,
      byId.get("goalText").textContent,
      byId.get("timeline").textContent,
      byId.get("docs").textContent,
    ].join(" | ");
  }

  return {
    doc,
    byId,
    fetchCalls,
    firePollTick,
    fireClockTick,
    fireKeepaliveTick,
    activeTimerIntervals,
    clearAllTimers,
    getPickerCards,
    findStoreButton,
    findDocButton,
    getNoticeBanners,
    workspaceSummaryText,
    advanceTime(ms) {
      fakeNowMs += ms;
    },
  };
}

const unhandledErrors = [];
process.on("unhandledRejection", (err) => {
  unhandledErrors.push(err);
});
process.on("uncaughtException", (err) => {
  unhandledErrors.push(err);
});

function assertNoAsyncErrors(stageLabel) {
  if (unhandledErrors.length > 0) {
    const first = unhandledErrors[0];
    const detail = first && first.stack ? first.stack : String(first);
    throw new Error(`Unhandled async error during [${stageLabel}]: ${detail}`);
  }
}

// =========================================================================
// Baseline 1-6: Store invalidation, late responses, empty manifest, cwd,
// explicit binding, mismatched token (upgraded to compact UI DOM)
// =========================================================================

async function testInvalidatedStoreRecoveryAndReselectB(scriptSource) {
  const tokA = "st_aaaaaaaaaaaaaaaa";
  const tokB = "st_bbbbbbbbbbbbbbbb";
  const optA = makeStoreOption(tokA, "Repo-A", "C:/ws/repo-a");
  const optB = makeStoreOption(tokB, "Repo-B", "C:/ws/repo-b");

  let aInvalidated = false;
  let bRefreshCount = 0;

  const h = createHarness(scriptSource, (url) => {
    if (url === "/api/snapshot") {
      return makeJsonResponse(200, {
        ok: true,
        server_time: "2026-04-01T10:05:00Z",
        store_binding_mode: "unbound",
        selection_required: true,
        active_store: null,
        known_stores: aInvalidated ? [optB] : [optA, optB],
        known_stores_degraded: false,
        served_from_cache: false,
        cache_age_ms: 0,
        snapshot: null,
      });
    }
    if (url === `/api/snapshot?store=${tokA}`) {
      if (aInvalidated) {
        return makeJsonResponse(403, { error: "store_selection_invalid" });
      }
      return makeJsonResponse(200, {
        ok: true,
        server_time: "2026-04-01T10:05:01Z",
        store_binding_mode: "unbound",
        selection_required: false,
        active_store: { token: tokA, label: "Repo-A", path_display: "C:/ws/repo-a" },
        known_stores: [optA, optB],
        known_stores_degraded: false,
        served_from_cache: false,
        cache_age_ms: 0,
        snapshot: makeSnapshot([makeRun("run-A-01")]),
      });
    }
    if (url === `/api/snapshot?store=${tokB}`) {
      bRefreshCount += 1;
      const runId = bRefreshCount === 1 ? "run-B-01" : "run-B-02";
      return makeJsonResponse(200, {
        ok: true,
        server_time: "2026-04-01T10:06:00Z",
        store_binding_mode: "unbound",
        selection_required: false,
        active_store: { token: tokB, label: "Repo-B", path_display: "C:/ws/repo-b" },
        known_stores: [optB],
        known_stores_degraded: false,
        served_from_cache: false,
        cache_age_ms: 0,
        snapshot: makeSnapshot([makeRun(runId)]),
      });
    }
    throw new Error("Unexpected fetch URL: " + url);
  });

  try {
    await flushMicrotasks();
    assertNoAsyncErrors("test1:initial-list");
    checkEqual(h.fetchCalls[0].url, "/api/snapshot", "initial fetch must be untokened");
    check(!h.byId.get("storePickerView").classList.contains("hidden"), "initial picker must be visible");
    checkEqual(h.getPickerCards().length, 2, "initial picker must show A and B");

    const btnA = h.findStoreButton("Repo-A");
    check(btnA !== null, "must find button for Repo-A");
    btnA.click();
    await flushMicrotasks();
    assertNoAsyncErrors("test1:select-A");

    check(!h.byId.get("workspaceView").classList.contains("hidden"), "workspace must be visible for A");
    check(h.byId.get("taskPicker").textContent.includes("run-A-01"), "taskPicker must show run-A-01");
    check(h.byId.get("taskLabel").textContent.includes("run-A-01"), "taskLabel must show run-A-01");

    aInvalidated = true;
    const callsBeforeInvalidation = h.fetchCalls.length;
    h.firePollTick();
    await flushMicrotasks(20);
    assertNoAsyncErrors("test1:a-403-and-recovery");

    const callsAfterInvalidation = h.fetchCalls.slice(callsBeforeInvalidation).map((c) => c.url);
    checkEqual(callsAfterInvalidation[0], `/api/snapshot?store=${tokA}`, "poll must detect stale A");
    checkEqual(callsAfterInvalidation[1], "/api/snapshot", "recovery must fetch untokened /api/snapshot");
    checkEqual(callsAfterInvalidation.length, 2, "must not retry invalid token A");

    const banners = h.getNoticeBanners();
    check(!h.byId.get("banners").classList.contains("hidden"), "banners container must be visible");
    checkEqual(banners.length, 1, "must display exactly one Chinese notice banner");
    check(
      banners[0].textContent.includes("存储根选择已失效"),
      "notice banner must explain store selection invalidation in Chinese"
    );

    check(h.byId.get("workspaceView").classList.contains("hidden"), "workspace must be hidden after invalidation");
    checkEqual(h.byId.get("taskPicker").textContent, "", "old taskPicker must be cleared");
    checkEqual(h.byId.get("taskLabel").textContent, "", "old taskLabel must be cleared");
    checkEqual(h.byId.get("docs").textContent, "", "old docs must be cleared");
    checkEqual(h.byId.get("timeline").textContent, "", "old timeline must be cleared");

    check(!h.byId.get("storePickerView").classList.contains("hidden"), "picker must be visible after recovery 200");
    checkEqual(h.getPickerCards().length, 1, "recovered picker must list only B");
    check(h.byId.get("storePickerView").textContent.includes("Repo-B"), "recovered picker must display Repo-B");
    check(!h.byId.get("storePickerView").textContent.includes("Repo-A"), "recovered picker must not list removed Repo-A");

    const callsBeforeIdlePoll = h.fetchCalls.length;
    h.firePollTick();
    await flushMicrotasks();
    assertNoAsyncErrors("test1:idle-poll-on-picker");
    checkEqual(h.fetchCalls[callsBeforeIdlePoll].url, "/api/snapshot", "subsequent poll on picker must stay untokened");
    checkEqual(h.getNoticeBanners().length, 1, "single Chinese notice must remain intact without duplicating");

    const btnB = h.findStoreButton("Repo-B");
    check(btnB !== null, "must find button for Repo-B");
    btnB.click();
    await flushMicrotasks();
    assertNoAsyncErrors("test1:select-B");

    check(h.byId.get("storePickerView").classList.contains("hidden"), "picker must hide after selecting B");
    check(!h.byId.get("workspaceView").classList.contains("hidden"), "workspace must appear for B");
    check(h.byId.get("banners").classList.contains("hidden"), "invalidation notice must clear after selecting B");
    check(h.byId.get("taskPicker").textContent.includes("run-B-01"), "taskPicker must show run-B-01");
    check(h.byId.get("taskLabel").textContent.includes("run-B-01"), "taskLabel must show run-B-01");
    check(!h.workspaceSummaryText().includes("run-A-01"), "workspace must not leak old A task");

    h.firePollTick();
    await flushMicrotasks();
    assertNoAsyncErrors("test1:refresh-B");
    checkEqual(
      h.fetchCalls[h.fetchCalls.length - 1].url,
      `/api/snapshot?store=${tokB}`,
      "refresh after selecting B must poll tokB"
    );
    check(h.byId.get("taskPicker").textContent.includes("run-B-02"), "refresh must update B to run-B-02");
    check(h.byId.get("taskLabel").textContent.includes("run-B-02"), "taskLabel must update to run-B-02");

    const postInvalidationTokACalls = h.fetchCalls
      .slice(callsBeforeInvalidation + 1)
      .filter((c) => c.url.includes(tokA));
    checkEqual(postInvalidationTokACalls.length, 0, "invalid tokA must never be requested again after 403");
  } finally {
    h.clearAllTimers();
  }
}

async function testLateResponsesIgnored(scriptSource) {
  const tokA = "st_1111111111111111";
  const tokB = "st_2222222222222222";
  const optA = makeStoreOption(tokA, "Store-A", "C:/ws/a");
  const optB = makeStoreOption(tokB, "Store-B", "C:/ws/b");

  const deferred = [];
  let step = 0;
  const h = createHarness(scriptSource, (url, record) => {
    step += 1;
    if (step === 1 && url === "/api/snapshot") {
      return makeJsonResponse(200, {
        ok: true,
        server_time: "2026-04-01T10:00:00Z",
        store_binding_mode: "unbound",
        selection_required: true,
        active_store: null,
        known_stores: [optA, optB],
        known_stores_degraded: false,
        served_from_cache: false,
        cache_age_ms: 0,
        snapshot: null,
      });
    }
    if (step === 2 && url === `/api/snapshot?store=${tokA}`) {
      return makeJsonResponse(200, {
        ok: true,
        server_time: "2026-04-01T10:00:01Z",
        store_binding_mode: "unbound",
        selection_required: false,
        active_store: { token: tokA, label: "Store-A", path_display: "C:/ws/a" },
        known_stores: [optA, optB],
        known_stores_degraded: false,
        served_from_cache: false,
        cache_age_ms: 0,
        snapshot: makeSnapshot([makeRun("run-A-initial")]),
      });
    }
    const d = createDeferred();
    deferred.push({ step, url, record, d });
    return d.promise;
  });

  try {
    await flushMicrotasks();
    h.findStoreButton("Store-A").click();
    await flushMicrotasks();
    check(h.byId.get("taskLabel").textContent.includes("run-A-initial"), "A should be loaded initially");

    h.firePollTick();
    await flushMicrotasks(2);
    checkEqual(deferred.length, 1, "slow poll for A should be pending");
    const slowPollA = deferred[0];
    checkEqual(slowPollA.url, `/api/snapshot?store=${tokA}`, "slow poll should target tokA");

    h.byId.get("refreshNowBtn").click();
    await flushMicrotasks(2);
    check(slowPollA.record.aborted, "newer request must abort older in-flight request");
    checkEqual(deferred.length, 2, "manual refresh should be queued");
    const refreshA403 = deferred[1];
    refreshA403.d.resolve(makeJsonResponse(403, { error: "store_selection_invalid" }));
    await flushMicrotasks(10);
    assertNoAsyncErrors("test2:403-triggered-recovery");

    checkEqual(deferred.length, 3, "invalidation must start recovery request");
    const recoveryReq = deferred[2];
    checkEqual(recoveryReq.url, "/api/snapshot", "recovery request must be untokened");

    slowPollA.d.resolve(
      makeJsonResponse(200, {
        ok: true,
        server_time: "2026-04-01T10:00:02Z",
        store_binding_mode: "unbound",
        selection_required: false,
        active_store: { token: tokA, label: "Store-A", path_display: "C:/ws/a" },
        known_stores: [optA, optB],
        known_stores_degraded: false,
        served_from_cache: false,
        cache_age_ms: 0,
        snapshot: makeSnapshot([makeRun("run-A-LATE-STALE")]),
      })
    );
    await flushMicrotasks(10);
    assertNoAsyncErrors("test2:late-A-ignored");

    check(h.byId.get("workspaceView").classList.contains("hidden"), "late A response must NOT reopen workspace");
    checkEqual(h.byId.get("taskLabel").textContent, "", "late A response must NOT repopulate taskLabel");
    check(!h.workspaceSummaryText().includes("run-A-LATE-STALE"), "late A run must be ignored");

    recoveryReq.d.resolve(
      makeJsonResponse(200, {
        ok: true,
        server_time: "2026-04-01T10:00:05Z",
        store_binding_mode: "unbound",
        selection_required: true,
        active_store: null,
        known_stores: [optB],
        known_stores_degraded: false,
        served_from_cache: false,
        cache_age_ms: 0,
        snapshot: null,
      })
    );
    await flushMicrotasks(10);
    assertNoAsyncErrors("test2:recovery-resolved");
    check(!h.byId.get("storePickerView").classList.contains("hidden"), "picker must appear after recovery");
    checkEqual(h.getNoticeBanners().length, 1, "single Chinese notice must be shown");

    h.findStoreButton("Store-B").click();
    await flushMicrotasks(2);
    const slowB = deferred[3];
    checkEqual(slowB.url, `/api/snapshot?store=${tokB}`, "step 6 must target tokB");

    h.byId.get("refreshNowBtn").click();
    await flushMicrotasks(2);
    check(slowB.record.aborted, "newer B refresh must abort older B request");
    const newerB = deferred[4];
    newerB.d.resolve(
      makeJsonResponse(200, {
        ok: true,
        server_time: "2026-04-01T10:00:08Z",
        store_binding_mode: "unbound",
        selection_required: false,
        active_store: { token: tokB, label: "Store-B", path_display: "C:/ws/b" },
        known_stores: [optB],
        known_stores_degraded: false,
        served_from_cache: false,
        cache_age_ms: 0,
        snapshot: makeSnapshot([makeRun("run-B-FRESH")]),
      })
    );
    await flushMicrotasks(10);
    check(h.byId.get("taskLabel").textContent.includes("run-B-FRESH"), "newer B response must render");

    slowB.d.resolve(
      makeJsonResponse(200, {
        ok: true,
        server_time: "2026-04-01T10:00:06Z",
        store_binding_mode: "unbound",
        selection_required: false,
        active_store: { token: tokB, label: "Store-B", path_display: "C:/ws/b" },
        known_stores: [optB],
        known_stores_degraded: false,
        served_from_cache: false,
        cache_age_ms: 0,
        snapshot: makeSnapshot([makeRun("run-B-STALE-OLD")]),
      })
    );
    await flushMicrotasks(10);
    assertNoAsyncErrors("test2:late-B-ignored");
    check(h.byId.get("taskLabel").textContent.includes("run-B-FRESH"), "fresh B must remain displayed");
    check(!h.workspaceSummaryText().includes("run-B-STALE-OLD"), "late B must not overwrite fresh B");
  } finally {
    h.clearAllTimers();
  }
}

async function testEmptyManifestRecovery(scriptSource) {
  const tokA = "st_3333333333333333";
  const tokB = "st_4444444444444444";
  const optA = makeStoreOption(tokA, "Solo-A", "C:/ws/solo-a");
  const optB = makeStoreOption(tokB, "Added-B", "C:/ws/added-b");

  let phase = "initial";
  const h = createHarness(scriptSource, (url) => {
    if (url === "/api/snapshot") {
      const stores = phase === "initial" ? [optA] : phase === "empty" ? [] : [optB];
      return makeJsonResponse(200, {
        ok: true,
        server_time: "2026-04-01T11:00:00Z",
        store_binding_mode: "unbound",
        selection_required: true,
        active_store: null,
        known_stores: stores,
        known_stores_degraded: false,
        served_from_cache: false,
        cache_age_ms: 0,
        snapshot: null,
      });
    }
    if (url === `/api/snapshot?store=${tokA}`) {
      if (phase !== "initial") {
        return makeJsonResponse(403, { error: "store_selection_invalid" });
      }
      return makeJsonResponse(200, {
        ok: true,
        server_time: "2026-04-01T11:00:01Z",
        store_binding_mode: "unbound",
        selection_required: false,
        active_store: { token: tokA, label: "Solo-A", path_display: "C:/ws/solo-a" },
        known_stores: [optA],
        known_stores_degraded: false,
        served_from_cache: false,
        cache_age_ms: 0,
        snapshot: makeSnapshot([makeRun("run-solo-A")]),
      });
    }
    if (url === `/api/snapshot?store=${tokB}`) {
      return makeJsonResponse(200, {
        ok: true,
        server_time: "2026-04-01T11:02:00Z",
        store_binding_mode: "unbound",
        selection_required: false,
        active_store: { token: tokB, label: "Added-B", path_display: "C:/ws/added-b" },
        known_stores: [optB],
        known_stores_degraded: false,
        served_from_cache: false,
        cache_age_ms: 0,
        snapshot: makeSnapshot([makeRun("run-added-B")]),
      });
    }
    throw new Error("Unexpected URL in empty manifest test: " + url);
  });

  try {
    await flushMicrotasks();
    h.findStoreButton("Solo-A").click();
    await flushMicrotasks();
    check(h.byId.get("taskLabel").textContent.includes("run-solo-A"), "Solo-A should render");

    phase = "empty";
    const beforeCount = h.fetchCalls.length;
    h.firePollTick();
    await flushMicrotasks(20);
    assertNoAsyncErrors("test3:empty-manifest-recovery");

    check(h.byId.get("workspaceView").classList.contains("hidden"), "workspace must stay hidden on empty manifest");
    checkEqual(h.byId.get("taskLabel").textContent, "", "taskLabel must be cleared");
    checkEqual(h.getNoticeBanners().length, 1, "must display single invalidation notice on empty manifest");
    check(!h.byId.get("storePickerView").classList.contains("hidden"), "empty picker view must be visible");
    check(
      h.byId.get("storePickerView").textContent.includes("欢迎使用 PairTern"),
      "empty picker must display empty-state guidance"
    );
    const emptyGuide = h.byId.get("storePickerView").textContent;
    check(emptyGuide.includes(".\\pairtern.exe simulate flawed"), "offline demo command must be copyable");
    check(emptyGuide.includes("--store-root") && emptyGuide.includes("rejected"), "explain demo and alternate stores");
    checkEqual(h.getPickerCards().length, 0, "empty manifest must have 0 store cards");

    phase = "repopulated";
    const refreshBtns = findAll(
      h.byId.get("storePickerView"),
      (el) => el.tagName === "BUTTON" && el.textContent.includes("刷新任务列表")
    );
    checkEqual(refreshBtns.length, 1, "empty state must have refresh list button");
    refreshBtns[0].click();
    await flushMicrotasks();
    assertNoAsyncErrors("test3:refresh-after-empty");

    checkEqual(h.getPickerCards().length, 1, "refreshed picker must list Added-B");
    h.findStoreButton("Added-B").click();
    await flushMicrotasks();
    assertNoAsyncErrors("test3:select-added-B");

    check(!h.byId.get("workspaceView").classList.contains("hidden"), "workspace must show Added-B");
    check(h.byId.get("taskLabel").textContent.includes("run-added-B"), "taskLabel must show run-added-B");
    check(h.byId.get("banners").classList.contains("hidden"), "notice banner must clear after picking Added-B");

    const staleRetries = h.fetchCalls.slice(beforeCount + 1).filter((c) => c.url.includes(tokA));
    checkEqual(staleRetries.length, 0, "must never retry removed Solo-A token");
  } finally {
    h.clearAllTimers();
  }
}

async function testCwdAutoBindRecoveryDoesNotQuietlyShowCwdTasks(scriptSource) {
  const tokCwd = "st_cccccccccccccccc";
  const tokA = "st_aaaaaaaaaaaaaaaa";
  const tokB = "st_bbbbbbbbbbbbbbbb";
  const optA = makeStoreOption(tokA, "Known-A", "C:/ws/known-a");
  const optB = makeStoreOption(tokB, "Known-B", "C:/ws/known-b");

  let aInvalidated = false;

  const h = createHarness(scriptSource, (url) => {
    if (url === "/api/snapshot" || url === `/api/snapshot?store=${tokCwd}`) {
      return makeJsonResponse(200, {
        ok: true,
        server_time: "2026-04-01T12:00:00Z",
        store_binding_mode: "cwd",
        selection_required: false,
        active_store: { token: tokCwd, label: "Cwd-Root", path_display: "C:/ws/cwd-root" },
        known_stores: aInvalidated ? [optB] : [optA, optB],
        known_stores_degraded: false,
        served_from_cache: false,
        cache_age_ms: 0,
        snapshot: makeSnapshot([makeRun("run-CWD-SECRET-01")], { has_inconsistent: true }),
      });
    }
    if (url === `/api/snapshot?store=${tokA}`) {
      if (aInvalidated) {
        return makeJsonResponse(403, { error: "store_selection_invalid" });
      }
      return makeJsonResponse(200, {
        ok: true,
        server_time: "2026-04-01T12:01:00Z",
        store_binding_mode: "unbound",
        selection_required: false,
        active_store: { token: tokA, label: "Known-A", path_display: "C:/ws/known-a" },
        known_stores: [optA, optB],
        known_stores_degraded: false,
        served_from_cache: false,
        cache_age_ms: 0,
        snapshot: makeSnapshot([makeRun("run-A-01")]),
      });
    }
    if (url === `/api/snapshot?store=${tokB}`) {
      return makeJsonResponse(200, {
        ok: true,
        server_time: "2026-04-01T12:02:00Z",
        store_binding_mode: "unbound",
        selection_required: false,
        active_store: { token: tokB, label: "Known-B", path_display: "C:/ws/known-b" },
        known_stores: [optB],
        known_stores_degraded: false,
        served_from_cache: false,
        cache_age_ms: 0,
        snapshot: makeSnapshot([makeRun("run-B-01")]),
      });
    }
    throw new Error("Unexpected URL in cwd test: " + url);
  });

  try {
    await flushMicrotasks();
    assertNoAsyncErrors("test4:initial-cwd");
    check(!h.byId.get("workspaceView").classList.contains("hidden"), "initial default cwd must display workspace");
    check(h.byId.get("storePickerView").classList.contains("hidden"), "initial default cwd must hide picker");
    check(h.byId.get("taskLabel").textContent.includes("run-CWD-SECRET-01"), "initial default cwd must show cwd run");

    h.firePollTick();
    await flushMicrotasks();
    checkEqual(
      h.fetchCalls[h.fetchCalls.length - 1].url,
      `/api/snapshot?store=${tokCwd}`,
      "normal cwd poll should request tokCwd"
    );

    const selector = h.byId.get("storeSelector");
    check(!selector.classList.contains("hidden"), "storeSelector should be visible when known_stores exist");
    selector.value = tokA;
    selector.dispatch("change", { target: selector });
    await flushMicrotasks();
    assertNoAsyncErrors("test4:switch-to-A");
    check(h.byId.get("taskLabel").textContent.includes("run-A-01"), "workspace must switch to Known-A");

    aInvalidated = true;
    const beforeInvalidation = h.fetchCalls.length;
    h.firePollTick();
    await flushMicrotasks(20);
    assertNoAsyncErrors("test4:a-403-recovery-with-cwd");

    check(h.byId.get("workspaceView").classList.contains("hidden"), "recovery with valid cwd must keep workspace hidden");
    checkEqual(h.byId.get("taskPicker").textContent, "", "recovery must clear taskPicker and not show cwd runs");
    checkEqual(h.byId.get("taskLabel").textContent, "", "recovery must clear taskLabel and not show cwd run");
    check(
      !h.workspaceSummaryText().includes("run-CWD-SECRET-01"),
      "cwd tasks must NOT silently appear during recovery"
    );
    check(
      !h.byId.get("banners").textContent.includes("任务记录异常"),
      "unchosen cwd snapshot banners must NOT leak during recovery"
    );
    const banners = h.getNoticeBanners();
    checkEqual(banners.length, 1, "only the single store-invalidation notice banner should show");
    check(banners[0].textContent.includes("存储根选择已失效"), "invalidation notice must be displayed");
    check(h.byId.get("actorPair").textContent.includes("请选择存储根"), "topbar must indicate no active root selected");

    check(!h.byId.get("storePickerView").classList.contains("hidden"), "picker must be shown for user selection");
    check(h.findStoreButton("Known-B") !== null, "picker must offer Known-B");
    check(h.findStoreButton("Cwd-Root") !== null, "picker must offer Cwd-Root as an explicit choice");

    const beforeWaitPoll = h.fetchCalls.length;
    h.firePollTick();
    await flushMicrotasks();
    assertNoAsyncErrors("test4:poll-while-waiting-manual-choice");
    checkEqual(h.fetchCalls[beforeWaitPoll].url, "/api/snapshot", "poll while waiting for choice must stay untokened");
    check(h.byId.get("workspaceView").classList.contains("hidden"), "workspace must stay hidden until user chooses");
    checkEqual(h.byId.get("taskLabel").textContent, "", "taskLabel must remain empty until user chooses");

    h.findStoreButton("Cwd-Root").click();
    await flushMicrotasks();
    assertNoAsyncErrors("test4:explicitly-choose-cwd");
    checkEqual(
      h.fetchCalls[h.fetchCalls.length - 1].url,
      `/api/snapshot?store=${tokCwd}`,
      "explicitly choosing cwd card must request tokCwd"
    );
    check(!h.byId.get("workspaceView").classList.contains("hidden"), "workspace must appear after user chooses Cwd-Root");
    check(h.byId.get("taskLabel").textContent.includes("run-CWD-SECRET-01"), "Cwd-Root run must display after user chooses it");
    check(
      !h.byId.get("banners").textContent.includes("存储根选择已失效"),
      "invalidation notice must clear after explicit choice"
    );

    const retriedA = h.fetchCalls.slice(beforeInvalidation + 1).filter((c) => c.url.includes(tokA));
    checkEqual(retriedA.length, 0, "invalid tokA must never be retried");

    const h2 = createHarness(scriptSource, (url) => {
      if (url === "/api/snapshot") {
        return makeJsonResponse(200, {
          ok: true,
          server_time: "2026-04-01T12:10:00Z",
          store_binding_mode: "cwd",
          selection_required: false,
          active_store: { token: tokCwd, label: "Cwd-Root", path_display: "C:/ws/cwd-root" },
          known_stores: aInvalidated ? [optB] : [optA, optB],
          known_stores_degraded: false,
          served_from_cache: false,
          cache_age_ms: 0,
          snapshot: makeSnapshot([makeRun("run-CWD-SECRET-02")]),
        });
      }
      if (url === `/api/snapshot?store=${tokA}`) {
        return aInvalidated
          ? makeJsonResponse(403, { error: "store_selection_invalid" })
          : makeJsonResponse(200, {
              ok: true,
              server_time: "2026-04-01T12:10:01Z",
              store_binding_mode: "unbound",
              selection_required: false,
              active_store: { token: tokA, label: "Known-A", path_display: "C:/ws/known-a" },
              known_stores: [optA, optB],
              known_stores_degraded: false,
              served_from_cache: false,
              cache_age_ms: 0,
              snapshot: makeSnapshot([makeRun("run-A-02")]),
            });
      }
      if (url === `/api/snapshot?store=${tokB}`) {
        return makeJsonResponse(200, {
          ok: true,
          server_time: "2026-04-01T12:10:02Z",
          store_binding_mode: "unbound",
          selection_required: false,
          active_store: { token: tokB, label: "Known-B", path_display: "C:/ws/known-b" },
          known_stores: [optB],
          known_stores_degraded: false,
          served_from_cache: false,
          cache_age_ms: 0,
          snapshot: makeSnapshot([makeRun("run-B-02")]),
        });
      }
      throw new Error("Unexpected URL in cwd->B subtest: " + url);
    });
    try {
      aInvalidated = false;
      await flushMicrotasks();
      const sel2 = h2.byId.get("storeSelector");
      sel2.value = tokA;
      sel2.dispatch("change", { target: sel2 });
      await flushMicrotasks();
      aInvalidated = true;
      h2.firePollTick();
      await flushMicrotasks(20);
      assertNoAsyncErrors("test4:cwd-recovery-select-B");
      check(h2.byId.get("workspaceView").classList.contains("hidden"), "cwd tasks stay hidden before picking B");
      h2.findStoreButton("Known-B").click();
      await flushMicrotasks();
      check(!h2.byId.get("workspaceView").classList.contains("hidden"), "workspace shows Known-B after selection");
      check(h2.byId.get("taskLabel").textContent.includes("run-B-02"), "taskLabel displays Known-B run");
      check(!h2.workspaceSummaryText().includes("run-CWD-SECRET-02"), "cwd task never leaks into B");
    } finally {
      h2.clearAllTimers();
    }
  } finally {
    h.clearAllTimers();
  }
}

async function testMismatchedTokenResponseTriggersSafeInvalidation(scriptSource) {
  const tokA = "st_5555555555555555";
  const tokOther = "st_6666666666666666";
  const optA = makeStoreOption(tokA, "Root-A", "C:/ws/root-a");
  const optOther = makeStoreOption(tokOther, "Root-Other", "C:/ws/root-other");

  let mismatchMode = false;
  const h = createHarness(scriptSource, (url) => {
    if (url === "/api/snapshot") {
      return makeJsonResponse(200, {
        ok: true,
        server_time: "2026-04-01T14:00:00Z",
        store_binding_mode: "unbound",
        selection_required: true,
        active_store: null,
        known_stores: mismatchMode ? [optOther] : [optA, optOther],
        known_stores_degraded: false,
        served_from_cache: false,
        cache_age_ms: 0,
        snapshot: null,
      });
    }
    if (url === `/api/snapshot?store=${tokA}`) {
      if (mismatchMode) {
        return makeJsonResponse(200, {
          ok: true,
          server_time: "2026-04-01T14:00:02Z",
          store_binding_mode: "unbound",
          selection_required: false,
          active_store: { token: tokOther, label: "Root-Other", path_display: "C:/ws/root-other" },
          known_stores: [optOther],
          known_stores_degraded: false,
          served_from_cache: false,
          cache_age_ms: 0,
          snapshot: makeSnapshot([makeRun("run-OTHER-MISMATCH")]),
        });
      }
      return makeJsonResponse(200, {
        ok: true,
        server_time: "2026-04-01T14:00:01Z",
        store_binding_mode: "unbound",
        selection_required: false,
        active_store: { token: tokA, label: "Root-A", path_display: "C:/ws/root-a" },
        known_stores: [optA, optOther],
        known_stores_degraded: false,
        served_from_cache: false,
        cache_age_ms: 0,
        snapshot: makeSnapshot([makeRun("run-A-OK")]),
      });
    }
    throw new Error("Unexpected URL in mismatch test: " + url);
  });

  try {
    await flushMicrotasks();
    h.findStoreButton("Root-A").click();
    await flushMicrotasks();
    check(h.byId.get("taskLabel").textContent.includes("run-A-OK"), "Root-A should be active");

    mismatchMode = true;
    h.firePollTick();
    await flushMicrotasks(20);
    assertNoAsyncErrors("test6:mismatched-token-invalidation");
    check(h.byId.get("workspaceView").classList.contains("hidden"), "mismatched active_store must hide workspace");
    checkEqual(h.byId.get("taskLabel").textContent, "", "mismatched active_store must not render other root");
    check(!h.byId.get("storePickerView").classList.contains("hidden"), "picker must be displayed after mismatch recovery");
    checkEqual(h.getNoticeBanners().length, 1, "single invalidation notice must be shown");
  } finally {
    h.clearAllTimers();
  }
}

async function testExplicitBindingPreserved(scriptSource) {
  const tokExp = "st_eeeeeeeeeeeeeeee";
  let count = 0;

  const h = createHarness(scriptSource, (url) => {
    count += 1;
    if (url === "/api/snapshot" || url === `/api/snapshot?store=${tokExp}`) {
      return makeJsonResponse(200, {
        ok: true,
        server_time: "2026-04-01T13:00:00Z",
        store_binding_mode: "explicit",
        selection_required: false,
        active_store: { token: tokExp, label: "Explicit-Root", path_display: "C:/ws/explicit" },
        known_stores: [],
        known_stores_degraded: false,
        served_from_cache: false,
        cache_age_ms: 0,
        snapshot: makeSnapshot([makeRun(count === 1 ? "run-EXP-01" : "run-EXP-02")]),
      });
    }
    throw new Error("Unexpected URL in explicit test: " + url);
  });

  try {
    await flushMicrotasks();
    assertNoAsyncErrors("test5:explicit-initial");
    check(!h.byId.get("workspaceView").classList.contains("hidden"), "explicit binding must show workspace");
    check(h.byId.get("storePickerView").classList.contains("hidden"), "explicit binding must hide picker");
    check(h.byId.get("storeSelector").classList.contains("hidden"), "explicit binding must hide storeSelector");
    check(h.byId.get("rootBadge").textContent.includes("指定目录"), "explicit mode badge must use clear Chinese 指定目录");
    check(!h.byId.get("rootBadge").textContent.includes("显式绑定"), "explicit mode badge must not use stiff 显式绑定");
    check(h.byId.get("taskLabel").textContent.includes("run-EXP-01"), "explicit run must render");

    h.firePollTick();
    await flushMicrotasks();
    assertNoAsyncErrors("test5:explicit-poll");
    checkEqual(
      h.fetchCalls[h.fetchCalls.length - 1].url,
      `/api/snapshot?store=${tokExp}`,
      "explicit poll must keep using explicit token"
    );
    check(h.byId.get("taskLabel").textContent.includes("run-EXP-02"), "explicit poll must update run");
  } finally {
    h.clearAllTimers();
  }
}

// =========================================================================
// New Compact UI & Detail Contract Regressions (7-13)
// =========================================================================

async function testDropdownLegacyFallbackLongTitlesAndFollowLatest(scriptSource) {
  const tok = "st_7777777777777777";
  const longTitle =
    "这是一个非常长的中文任务目标标题用于验证省略与完整查看能力以及SupercalifragilisticLongEnglishIdentifierToken1234567890";
  const runs = [
    makeRun("run-tagged-latest", {
      task_code: "TASK-044-COMPACT",
      task_title: longTitle,
      created_at: "2026-04-01T10:10:00Z",
    }),
    makeRun("run-tagged-earlier", {
      task_code: "TASK-044-COMPACT",
      task_title: "同编号早期运行",
      created_at: "2026-04-01T09:50:00Z",
    }),
    makeRun("legacy-20260401-abcdef123456", {
      mode: "develop",
      source: "formal_only",
      task_code: null,
      task_title: null,
      created_at: "2026-04-01T08:15:00Z",
    }),
  ];

  const h = createHarness(scriptSource, () =>
    makeJsonResponse(200, {
      ok: true,
      server_time: "2026-04-01T10:12:00Z",
      store_binding_mode: "explicit",
      selection_required: false,
      active_store: { token: tok, label: "Main", path_display: "C:/ws/main" },
      known_stores: [],
      known_stores_degraded: false,
      served_from_cache: false,
      cache_age_ms: 0,
      snapshot: makeSnapshot(runs),
    })
  );

  try {
    await flushMicrotasks();
    const picker = h.byId.get("taskPicker");
    checkEqual(picker.children.length, 3, "dropdown must contain all 3 runs");
    check(
      picker.children[0].textContent.includes("TASK-044-COMPACT") &&
        picker.children[0].textContent.includes("#"),
      "duplicate task_code runs must append short run_id disambiguator"
    );
    checkEqual(h.byId.get("goalText").textContent, longTitle, "full long Chinese+English title must be in goalText");
    checkEqual(h.byId.get("goalText").title, longTitle, "long title must also be set on tooltip title");
    checkEqual(h.byId.get("followLatestBtn").getAttribute("aria-pressed"), "true", "followLatest starts true");

    // Switch dropdown to legacy untitled run.
    picker.value = "legacy-20260401-abcdef123456";
    picker.dispatch("change", { target: picker });
    checkEqual(h.byId.get("followLatestBtn").getAttribute("aria-pressed"), "false", "manual dropdown switch disables followLatest");
    check(h.byId.get("taskLabel").textContent.includes("开发任务"), "legacy fallback label must include mode");
    check(h.byId.get("taskLabel").textContent.includes("legacy-2"), "legacy fallback label must include short id");
    check(!h.byId.get("goalText").textContent.includes("无显式标题"), "legacy goal must NOT repeat 无显式标题");
    check(h.byId.get("goalText").textContent.includes("开发任务"), "legacy goal must include mode");
    check(h.byId.get("goalText").textContent.includes("legacy-2"), "legacy goal must include short run id");

    // Clicking followLatest jumps back to runs[0].
    h.byId.get("followLatestBtn").click();
    checkEqual(h.byId.get("followLatestBtn").getAttribute("aria-pressed"), "true", "clicking followLatest re-enables follow");
    check(h.byId.get("goalText").textContent.includes("Supercalifragilistic"), "followLatest must restore latest run");
  } finally {
    h.clearAllTimers();
  }
}

async function testClockAndElapsedFreezeOnEnded(scriptSource) {
  const tok = "st_8888888888888888";
  const runs = [
    makeRun("run-active-01", {
      formal_state: "created",
      display_status: "running",
      stage: "executing",
      liveness: "lock_held",
      created_at: "2026-04-01T10:00:00Z",
      delivered_at: null,
      delivery_outcome: null,
      delivery_summary: null,
    }),
    makeRun("run-ended-01", {
      formal_state: "completed",
      display_status: "completed_accepted",
      resolution_decision: "accepted",
      created_at: "2026-04-01T09:00:00Z",
      delivered_at: "2026-04-01T09:04:00Z",
      resolved_at: "2026-04-01T09:05:10Z",
      acknowledged_at: "2026-04-01T09:05:30Z",
    }),
  ];

  const h = createHarness(
    scriptSource,
    () =>
      makeJsonResponse(200, {
        ok: true,
        server_time: "2026-04-01T10:02:05Z",
        store_binding_mode: "explicit",
        selection_required: false,
        active_store: { token: tok, label: "ClockStore", path_display: "C:/ws/clock" },
        known_stores: [],
        known_stores_degraded: false,
        served_from_cache: false,
        cache_age_ms: 0,
        snapshot: makeSnapshot(runs, { generated_at: "2026-04-01T10:02:05Z" }),
      }),
    { initialNowMs: Date.parse("2026-04-01T10:02:05Z") }
  );

  try {
    await flushMicrotasks();
    const clockBefore = h.byId.get("clock").textContent;
    check(/^\d{2}:\d{2}:\d{2}$/.test(clockBefore), "top clock must display HH:MM:SS local time");
    check(h.byId.get("clock").title.includes("本地时区"), "clock tooltip must show local timezone");
    checkEqual(h.byId.get("statDurationLabel").textContent, "已用时间", "active run shows 已用时间");
    checkEqual(h.byId.get("statDuration").textContent, "2分5秒", "active run starts at 2分5秒");

    h.fireClockTick(5000);
    const clockAfter = h.byId.get("clock").textContent;
    check(clockAfter !== clockBefore, "clock must advance when time moves forward");
    checkEqual(h.byId.get("statDuration").textContent, "2分10秒", "active elapsed must tick live by +5s");

    // Switch to ended run -> must show 总用时 and freeze at 5分30秒!
    const picker = h.byId.get("taskPicker");
    picker.value = "run-ended-01";
    picker.dispatch("change", { target: picker });
    checkEqual(h.byId.get("statDurationLabel").textContent, "总用时", "completed run shows 总用时");
    checkEqual(h.byId.get("statDuration").textContent, "5分30秒", "completed run uses acknowledged_at - created_at");

    h.fireClockTick(120000);
    checkEqual(h.byId.get("statDuration").textContent, "5分30秒", "ended run elapsed duration MUST remain frozen");
  } finally {
    h.clearAllTimers();
  }
}

async function testFiveStagesStatusesVendorNeutralAndModelHonesty(scriptSource) {
  const tok = "st_9999999999999999";
  const runs = [
    makeRun("st-running", {
      formal_state: "created",
      display_status: "running",
      stage: "executing",
      liveness: "lock_held",
      orchestrator: { kind: "claude", label: "Claude", model: "claude-opus" },
      executor: { kind: "codex_cli", label: "Codex CLI", model: "gpt-5" },
      delivered_at: null,
      delivery_outcome: null,
      delivery_summary: null,
    }),
    makeRun("st-silent", {
      formal_state: "created",
      display_status: "running_silent",
      stage: "executing",
      liveness: "lock_held",
      silent_secs: 135,
      orchestrator: { kind: "codex", label: "Codex", model: "gpt-5-orch" },
      executor: { kind: "gemini", label: "Gemini", model: null },
      delivered_at: null,
      delivery_outcome: null,
      delivery_summary: null,
    }),
    makeRun("st-awaiting", {
      formal_state: "awaiting_review",
      display_status: "awaiting_review",
      delivery_outcome: "success",
      orchestrator: { kind: "codex", label: "Codex", model: null },
      executor: { kind: "gemini", label: "Gemini", model: "unknown" },
    }),
    makeRun("st-reviewing", {
      formal_state: "review_claimed",
      display_status: "review_claimed",
      claimed_at: "2026-04-01T10:02:00Z",
    }),
    makeRun("st-ack", {
      formal_state: "ack_pending",
      display_status: "ack_pending",
      resolution_decision: "accepted",
      verify_ack_only: true,
    }),
    makeRun("st-accepted", {
      formal_state: "completed",
      display_status: "completed_accepted",
      resolution_decision: "accepted",
      resolved_at: "2026-04-01T10:03:00Z",
      acknowledged_at: "2026-04-01T10:03:10Z",
    }),
    makeRun("st-rejected", {
      formal_state: "completed",
      display_status: "completed_rejected",
      resolution_decision: "rejected",
      resolved_at: "2026-04-01T10:03:00Z",
      acknowledged_at: "2026-04-01T10:03:10Z",
    }),
    makeRun("st-interrupted", {
      formal_state: "created",
      display_status: "interrupted",
      liveness: "stale_lock",
      delivered_at: null,
      delivery_outcome: null,
      delivery_summary: null,
    }),
    makeRun("st-inconsistent", {
      formal_state: "inconsistent",
      display_status: "inconsistent",
      issue_count: 2,
    }),
    makeRun("st-sim", {
      mode: "simulation",
      source: "simulation",
      formal_state: "completed",
      display_status: "completed_accepted",
      resolution_decision: "accepted",
      orchestrator: null,
      executor: null,
      delivery_summary: {
        verified: true,
        changed_file_count: null,
        changed_files_truncated: false,
        changed_files_preview: [],
        command_count: null,
        has_unknown_exit_code: null,
        file_mutation_after_last_command: null,
      },
    }),
  ];

  const h = createHarness(scriptSource, () =>
    makeJsonResponse(200, {
      ok: true,
      server_time: "2026-04-01T10:05:00Z",
      store_binding_mode: "explicit",
      selection_required: false,
      active_store: { token: tok, label: "Matrix", path_display: "C:/ws/matrix" },
      known_stores: [],
      known_stores_degraded: false,
      served_from_cache: false,
      cache_age_ms: 0,
      snapshot: makeSnapshot(runs),
    })
  );

  function selectRun(id) {
    const p = h.byId.get("taskPicker");
    p.value = id;
    p.dispatch("change", { target: p });
  }

  function stepClasses() {
    return findAll(h.byId.get("stageTrack"), (el) => el.classList.contains("step")).map((el) => el.className);
  }

  try {
    await flushMicrotasks();
    // 1. running (Claude -> Codex CLI, model gpt-5)
    check(h.byId.get("actorPair").textContent.includes("Claude"), "vendor-neutral orchestrator Claude");
    check(h.byId.get("actorPair").textContent.includes("Codex CLI"), "vendor-neutral executor Codex CLI");
    check(h.byId.get("statusHeading").textContent.includes("Codex CLI 正在执行"), "running heading uses executor name");
    checkEqual(h.byId.get("modelName").textContent, "gpt-5", "designated executor model displayed");
    checkEqual(stepClasses().length, 5, "must render 5 stages");
    check(stepClasses()[0].includes("done") && stepClasses()[1].includes("now"), "running highlights stage 2");
    check(h.findDocButton("delivery").disabled, "delivery button disabled while created");
    check(h.findDocButton("files").disabled, "files button disabled while created");
    check(h.findDocButton("review").disabled, "review button disabled while created");

    // 2. running_silent (executor model null -> MUST NOT borrow orchestrator model gpt-5-orch!)
    selectRun("st-silent");
    check(h.byId.get("statusHeading").textContent.includes("静默执行中"), "running_silent heading");
    check(h.byId.get("statusChip").textContent.includes("并非失败"), "running_silent clarifies non-failure");
    checkEqual(h.byId.get("modelName").textContent, "未指定", "missing executor model must show 未指定, never guess");

    // 3. awaiting_review (success delivery != accepted, unknown model -> 未指定)
    selectRun("st-awaiting");
    check(h.byId.get("statusHeading").textContent.includes("等待 Codex 复核"), "awaiting_review heading");
    check(h.byId.get("statusChip").textContent.includes("已交付，尚未验收"), "awaiting_review clearly distinguishes delivery from acceptance");
    check(!h.byId.get("statusChip").textContent.includes("已交付 · 非验收"), "awaiting_review must not use stiff 已交付 · 非验收");
    checkEqual(h.byId.get("modelName").textContent, "未指定", "unknown executor model must show 未指定");
    check(stepClasses()[2].includes("now") && !stepClasses()[4].includes("done"), "awaiting_review highlights stage 3 only");

    // 4. review_claimed
    selectRun("st-reviewing");
    check(h.byId.get("statusHeading").textContent.includes("正在复核"), "review_claimed heading");
    check(stepClasses()[3].includes("now"), "review_claimed highlights stage 4");

    // 5. ack_pending
    selectRun("st-ack");
    check(h.byId.get("statusChip").textContent.includes("请勿重审"), "ack_pending warns not to re-review");
    check(stepClasses()[4].includes("now"), "ack_pending highlights stage 5 pending confirmation");

    // 6. completed_accepted
    selectRun("st-accepted");
    check(h.byId.get("statusHeading").textContent.includes("复核通过，任务完成"), "completed_accepted heading");
    check(h.byId.get("statusChip").textContent.includes("默认未合并"), "completed_accepted clarifies not merged");
    check(stepClasses()[4].includes("done"), "completed_accepted marks all 5 stages done");

    // 7. completed_rejected
    selectRun("st-rejected");
    check(h.byId.get("statusHeading").textContent.includes("复核未通过"), "completed_rejected heading");
    check(stepClasses()[4].includes("now") && !stepClasses()[4].includes("done"), "completed_rejected does not mark green done");

    // 8. interrupted
    selectRun("st-interrupted");
    check(h.byId.get("statusHeading").textContent.includes("疑似中断"), "interrupted heading");
    check(h.byId.get("statusChip").textContent.includes("请勿自动重派"), "interrupted warns against auto-redispatch");

    // 9. inconsistent
    selectRun("st-inconsistent");
    check(h.byId.get("statusHeading").textContent.includes("记录异常"), "inconsistent heading");
    check(h.findDocButton("task").disabled, "inconsistent disables task button");

    // 10. simulation
    selectRun("st-sim");
    checkEqual(h.byId.get("modeTag").textContent, "离线模拟", "simulation must display explicit 离线模拟 badge");
    check(h.findDocButton("files").disabled, "simulation files button disabled as non-worktree");
  } finally {
    h.clearAllTimers();
  }
}

async function testRecentSixAllLogTechModalAndAccessibility(scriptSource) {
  const tok = "st_aaaaaaaaaaaaaaaa";
  const events = [
    {
      at: "2026-04-01T10:00:01Z",
      kind: "session_started",
      summary: "Session started",
      exit_code: null,
    },
    {
      at: "2026-04-01T10:00:02Z",
      kind: "file_read",
      summary: "Step #1: reading assets/monitor.html",
      exit_code: null,
      step_id: "1",
      step_lifecycle: "done",
    },
    {
      at: "2026-04-01T10:00:03Z",
      kind: "file_edit",
      summary: "Step #2: edited assets/monitor.html",
      exit_code: null,
      step_id: "2",
      step_lifecycle: "done",
    },
    {
      at: "2026-04-01T10:00:04Z",
      kind: "command",
      summary: "Step #3: command finished (exit 0)",
      exit_code: 0,
      step_id: "3",
      step_lifecycle: "done",
    },
    {
      at: "2026-04-01T10:00:05Z",
      kind: "agent",
      summary: "Unrecognized vendor custom summary xyz",
      exit_code: null,
    },
    {
      at: "2026-04-01T10:00:06Z",
      kind: "unknown_future_kind",
      summary: "Mystery future payload",
      exit_code: null,
    },
    // Real TASK-044 recent 6 events:
    {
      at: "2026-04-01T10:00:07Z",
      kind: "agent",
      summary: "Step #118: agent activity",
      exit_code: null,
      step_id: "118",
      step_lifecycle: "done",
    },
    {
      at: "2026-04-01T10:00:08Z",
      kind: "agent",
      summary: "Executor stream finished (provisional)",
      exit_code: null,
    },
    {
      at: "2026-04-01T10:00:09Z",
      kind: "stage_changed",
      summary: "Host verifying worktree",
      exit_code: null,
    },
    {
      at: "2026-04-01T10:00:10Z",
      kind: "stage_changed",
      summary: "Recording formal delivery",
      exit_code: null,
    },
    {
      at: "2026-04-01T10:00:11Z",
      kind: "stage_changed",
      summary: "Dispatching origin notification",
      exit_code: null,
    },
    {
      at: "2026-04-01T10:00:12Z",
      kind: "stage_changed",
      summary: "Dispatch finished (success)",
      exit_code: null,
    },
  ];
  const run = makeRun("run-history-01", {
    task_code: "TASK-HIST-01",
    task_title: "历史记录与技术详情验证",
    formal_state: "completed",
    display_status: "completed_rejected",
    resolution_decision: "rejected",
    observed_steps: 118,
    recent_events: events,
    truncated_events: 4,
    dropped_events: 1,
  });

  const h = createHarness(scriptSource, () =>
    makeJsonResponse(200, {
      ok: true,
      server_time: "2026-04-01T10:05:00Z",
      store_binding_mode: "explicit",
      selection_required: false,
      active_store: { token: tok, label: "HistStore", path_display: "C:/ws/hist" },
      known_stores: [],
      known_stores_degraded: false,
      served_from_cache: true,
      cache_age_ms: 120,
      snapshot: makeSnapshot([run]),
    })
  );

  try {
    await flushMicrotasks();
    // Last delivery event (Dispatch finished (success)) must NOT override formal review rejected state!
    check(
      h.byId.get("statusHeading").textContent.includes("复核未通过"),
      "last delivery event must never overwrite formal review rejected status"
    );

    const items = h.byId.get("timeline").children;
    checkEqual(items.length, 6, "main timeline must show latest 6 events");
    check(items[0].classList.contains("latest-item"), "newest item highlighted");
    check(items[0].textContent.includes("派发完成（已提交交付）"), "row 1 translates Dispatch finished (success)");
    check(items[1].textContent.includes("正在发送完成通知"), "row 2 translates Dispatching origin notification");
    check(items[2].textContent.includes("正在保存正式交付"), "row 3 translates Recording formal delivery");
    check(items[3].textContent.includes("正在核验工作树改动"), "row 4 translates Host verifying worktree");
    check(items[4].textContent.includes("执行输出已结束（待核验）"), "row 5 translates Executor stream finished (provisional)");
    check(items[5].textContent.includes("步骤 #118：执行端处理"), "row 6 translates Step #118: agent activity");

    const timelineText = h.byId.get("timeline").textContent;
    for (const rawEn of [
      "Dispatch finished",
      "Dispatching origin",
      "Recording formal",
      "Host verifying",
      "Executor stream",
      "agent activity",
      "Unrecognized vendor",
    ]) {
      check(!timelineText.includes(rawEn), `main timeline must not leak English '${rawEn}'`);
    }

    // Open All Log modal -> shows all 12 events in clean Chinese, preserves relative paths,
    // never turns exit 0 into 测试通过, falls back unknown summaries safely, and omits ACK/L0/侧车.
    const logBtn = h.byId.get("allLogBtn");
    logBtn.click();
    check(h.byId.get("detailDialog").open, "dialog opens for all logs");
    checkEqual(h.byId.get("dialogHeading").textContent, "全部活动记录", "all log heading");
    const logBodyText = h.byId.get("dialogBody").textContent;
    check(logBodyText.includes("执行会话已启动"), "all log translates Session started");
    check(logBodyText.includes("已修改 assets/monitor.html"), "all log preserves relative file path verbatim");
    check(logBodyText.includes("步骤 #3：命令已结束（退出码 0）"), "command exit 0 rendered accurately without duplicating exit code");
    check(!logBodyText.includes("测试通过"), "command exit 0 must NEVER be described as 测试通过");
    check(!logBodyText.includes("Unrecognized vendor custom summary xyz"), "unknown summary must fall back to Chinese category in all log");
    check(!logBodyText.includes("Mystery future payload"), "unknown kind summary must fall back safely in all log");
    check(logBodyText.includes("最终确认") && !logBodyText.includes("ACK"), "all log modal uses 最终确认 instead of ACK");
    check(h.byId.get("dialogContext").textContent.includes("已省略较早记录 4 条"), "all log modal shows omitted count");

    // Esc closes dialog, clears body, and restores focus to trigger button!
    const beforeFocus = logBtn.focusCount;
    h.doc.dispatchEvent("keydown", { key: "Escape" });
    check(!h.byId.get("detailDialog").open, "Escape must close dialog");
    checkEqual(h.byId.get("dialogBody").textContent, "", "closing dialog must clear dialogBody");
    checkEqual(logBtn.focusCount, beforeFocus + 1, "Escape must restore focus to trigger button");

    // Open Tech Details modal -> shows technical L0/ACK/哈希/侧车/持锁 fields AND raw safe summaries.
    const techBtn = h.byId.get("techDetailBtn");
    techBtn.click();
    check(h.byId.get("detailDialog").open, "dialog opens for tech details");
    const techText = h.byId.get("dialogBody").textContent;
    check(techText.includes("run-history-01"), "tech details exposes run_id");
    check(techText.includes("completed"), "tech details exposes formal_state");
    check(techText.includes("L0 正式状态"), "tech details retains L0 diagnostic label");
    check(techText.includes("交付产物哈希校验"), "tech details retains 哈希 diagnostic label");
    check(techText.includes("侧车阶段"), "tech details retains 侧车 diagnostic label");
    check(techText.includes("C:/ws/hist"), "tech details exposes active store path");
    check(techText.includes("assets/monitor.html"), "tech details exposes allowed_preview");
    check(techText.includes("Unrecognized vendor custom summary xyz"), "tech details preserves raw safe summary for diagnostics");
    check(techText.includes("Dispatch finished (success)"), "tech details preserves raw stage summary for diagnostics");

    // Close button closes and restores focus to techDetailBtn.
    const beforeTechFocus = techBtn.focusCount;
    h.byId.get("dialogCloseBtn").click();
    check(!h.byId.get("detailDialog").open, "close button closes dialog");
    checkEqual(h.byId.get("dialogBody").textContent, "", "close button clears dialogBody");
    checkEqual(techBtn.focusCount, beforeTechFocus + 1, "close button restores focus to techDetailBtn");
  } finally {
    h.clearAllTimers();
  }
}

async function testFourDetailEndpointsFullTextSummaryFilesAndUnavailable(scriptSource) {
  const tok = "st_dddddddddddddddd";
  const runId = "run-detail-01";
  const run = makeRun(runId, {
    task_code: "TASK-043-DETAIL",
    task_title: "四类只读详情接口联调",
    formal_state: "completed",
    display_status: "completed_accepted",
    resolution_decision: "accepted",
    delivery_summary: {
      verified: true,
      changed_file_count: 68,
      changed_files_truncated: true,
      changed_files_preview: ["assets/monitor.html"],
      command_count: 2,
      has_unknown_exit_code: false,
      file_mutation_after_last_command: false,
    },
  });

  let deliveryMode = "absent";

  const h = createHarness(scriptSource, (url) => {
    if (url === "/api/snapshot" || url === `/api/snapshot?store=${tok}`) {
      return makeJsonResponse(200, {
        ok: true,
        server_time: "2026-04-01T12:00:00Z",
        store_binding_mode: "explicit",
        selection_required: false,
        active_store: { token: tok, label: "DetStore", path_display: "C:/ws/det" },
        known_stores: [],
        known_stores_degraded: false,
        served_from_cache: false,
        cache_age_ms: 0,
        snapshot: makeSnapshot([run]),
      });
    }
    if (url === `/api/detail?store=${tok}&run=${runId}&kind=task`) {
      return makeJsonResponse(200, {
        ok: true,
        schema: "pairtern.monitor.detail.v1",
        server_time: "2026-04-01T12:00:01Z",
        store_binding_mode: "explicit",
        active_store: { token: tok, label: "DetStore", path_display: "C:/ws/det" },
        run_id: runId,
        kind: "task",
        detail: {
          schema: "pairtern.monitor.detail.v1",
          run_id: runId,
          kind: "task",
          content_type: "full_text",
          content_source: "display_copy",
          content_timestamp: "2026-04-01T11:55:00Z",
          formal_timestamp: "2026-04-01T11:50:00Z",
          state_code: "ready",
          state_note: "Loaded non-authoritative display copy.",
          display_copy: {
            supported: true,
            state: "loaded",
            non_authoritative: true,
            prepared_by: "Codex",
            prepared_at: "2026-04-01T11:55:00Z",
            binding_record: "run.json",
          },
          full_text: "任务正文第一行\n任务正文第二行",
          task_summary: {
            run_id: runId,
            source: "monitored",
            mode: "worktree",
            formal_state: "completed",
            display_status: "completed_accepted",
            metadata_status: "valid",
            task_code: "TASK-043-DETAIL",
            task_title: "四类只读详情接口联调",
            orchestrator: { kind: "codex", label: "Codex", model: null },
            executor: { kind: "gemini", label: "Gemini", model: "gemini-4-neon-high" },
            workspace_label: "demo-wt",
            started_at: "2026-04-01T11:50:00Z",
            created_at: "2026-04-01T11:50:00Z",
            timeout_secs: 600,
            allowed_count: 2,
            allowed_preview: ["assets/monitor.html", "tests/monitor_recovery.cjs"],
            allowed_truncated: false,
            sidecar_degraded: false,
          },
        },
      });
    }
    if (url === `/api/detail?store=${tok}&run=${runId}&kind=delivery`) {
      if (deliveryMode === "unavailable") {
        return makeJsonResponse(200, {
          ok: true,
          schema: "pairtern.monitor.detail.v1",
          server_time: "2026-04-01T12:00:02Z",
          store_binding_mode: "explicit",
          active_store: { token: tok, label: "DetStore", path_display: "C:/ws/det" },
          run_id: runId,
          kind: "delivery",
          detail: {
            schema: "pairtern.monitor.detail.v1",
            run_id: runId,
            kind: "delivery",
            content_type: "unavailable",
            content_source: "unavailable",
            formal_timestamp: "2026-04-01T11:56:00Z",
            state_code: "artifact_corrupt",
            state_note: "Delivery artifact failed integrity check.",
            display_copy: {
              supported: true,
              state: "blocked_stage",
              non_authoritative: true,
              rejection_code: "artifact_unverified",
            },
          },
        });
      }
      return makeJsonResponse(200, {
        ok: true,
        schema: "pairtern.monitor.detail.v1",
        server_time: "2026-04-01T12:00:02Z",
        store_binding_mode: "explicit",
        active_store: { token: tok, label: "DetStore", path_display: "C:/ws/det" },
        run_id: runId,
        kind: "delivery",
        detail: {
          schema: "pairtern.monitor.detail.v1",
          run_id: runId,
          kind: "delivery",
          content_type: "summary",
          content_source: "verified_artifact",
          content_timestamp: "2026-04-01T11:56:00Z",
          formal_timestamp: "2026-04-01T11:56:00Z",
          state_code: "delivery_succeeded",
          state_note: "Strictly verified delivery summary.",
          display_copy: {
            supported: true,
            state: deliveryMode,
            non_authoritative: true,
            rejection_code: deliveryMode === "fallback_invalid" ? "binding_mismatch" : null,
          },
          delivery_summary: {
            formal_state: "completed",
            display_status: "completed_accepted",
            verified: true,
            delivery_outcome: "success",
            delivered_at: "2026-04-01T11:56:00Z",
            artifact_kind: "worktree_v2",
            changed_file_count: 68,
            change_kind_counts: { added: 10, modified: 58, deleted: 0, other: 0 },
            changed_files_preview: ["assets/monitor.html"],
            changed_files_truncated: true,
            command_count: 2,
            has_unknown_exit_code: false,
            file_mutation_after_last_command: false,
            host_checks: [{ name: "worktree_snapshot_stable", exit_code: 0, passed: true }],
            self_reported_tests_are_not_acceptance: true,
          },
        },
      });
    }
    if (url === `/api/detail?store=${tok}&run=${runId}&kind=files`) {
      return makeJsonResponse(200, {
        ok: true,
        schema: "pairtern.monitor.detail.v1",
        server_time: "2026-04-01T12:00:03Z",
        store_binding_mode: "explicit",
        active_store: { token: tok, label: "DetStore", path_display: "C:/ws/det" },
        run_id: runId,
        kind: "files",
        detail: {
          schema: "pairtern.monitor.detail.v1",
          run_id: runId,
          kind: "files",
          content_type: "summary",
          content_source: "verified_artifact",
          formal_timestamp: "2026-04-01T11:56:00Z",
          state_code: "ready",
          state_note: "Verified changed-file manifest.",
          display_copy: { supported: false, state: "not_supported", non_authoritative: true },
          files_summary: {
            verified: true,
            delivered_at: "2026-04-01T11:56:00Z",
            total_files: 68,
            shown_files: 64,
            truncated: true,
            omitted_files: 4,
            max_files: 64,
            omitted_unsafe_files: 0,
            kind_counts: { added: 10, modified: 58, deleted: 0, other: 0 },
            files: [
              { path: "assets/monitor.html", kind: "modified" },
              { path: "tests/monitor_recovery.cjs", kind: "added" },
            ],
          },
        },
      });
    }
    if (url === `/api/detail?store=${tok}&run=${runId}&kind=review`) {
      return makeJsonResponse(200, {
        ok: true,
        schema: "pairtern.monitor.detail.v1",
        server_time: "2026-04-01T12:00:04Z",
        store_binding_mode: "explicit",
        active_store: { token: tok, label: "DetStore", path_display: "C:/ws/det" },
        run_id: runId,
        kind: "review",
        detail: {
          schema: "pairtern.monitor.detail.v1",
          run_id: runId,
          kind: "review",
          content_type: "summary",
          content_source: "formal_record",
          formal_timestamp: "2026-04-01T11:59:00Z",
          state_code: "completed",
          state_note: "Formal resolution and ACK recorded.",
          display_copy: { supported: true, state: "absent", non_authoritative: true },
          review_summary: {
            formal_state: "completed",
            display_status: "completed_accepted",
            delivery_outcome: "success",
            reviewed: true,
            resolution_decision: "accepted",
            claimed_at: "2026-04-01T11:57:00Z",
            resolved_at: "2026-04-01T11:58:00Z",
            acknowledged_at: "2026-04-01T11:59:00Z",
            next_actor: "none",
            verify_ack_only: false,
            pending_action: "No pending protocol action.",
            merge_boundary_note: "Handled does NOT imply merged.",
            not_merged_by_default: true,
            self_reported_tests_are_not_acceptance: true,
          },
        },
      });
    }
    throw new Error("Unexpected URL in detail test: " + url);
  });

  try {
    await flushMicrotasks();
    // Initial screen BEFORE any click must NOT prefetch /api/detail and must show 查看详情 (files: 查看清单)!
    const initialDetailCalls = h.fetchCalls.filter((c) => c.url.startsWith("/api/detail"));
    checkEqual(initialDetailCalls.length, 0, "must NEVER prefetch /api/detail before user click");
    checkEqual(h.findDocButton("task").textContent, "查看详情", "initial task button must show 查看详情 before knowing content_type");
    checkEqual(h.findDocButton("delivery").textContent, "查看详情", "initial delivery button must show 查看详情 before knowing content_type");
    checkEqual(h.findDocButton("files").textContent, "查看清单", "initial files button must show 查看清单");
    checkEqual(h.findDocButton("review").textContent, "查看详情", "initial review button must show 查看详情 before knowing content_type");

    // 1. Task -> full_text marked non-authoritative with source, button updates to 查看正文,
    //    AND closing dialog restores focus to the NEW connected button (not the detached old button!).
    const oldTaskBtn = h.findDocButton("task");
    oldTaskBtn.click();
    await flushMicrotasks();
    const newTaskBtn = h.findDocButton("task");
    check(oldTaskBtn !== newTaskBtn, "renderDocs recreates task button after detail loads");
    check(!oldTaskBtn.isConnected, "old task button is detached from DOM");
    check(newTaskBtn.isConnected, "new task button is connected to DOM");
    check(h.byId.get("detailDialog").open, "task detail dialog opens");
    check(h.byId.get("dialogContext").textContent.includes("非权威展示正文"), "full_text must be explicitly marked non-authoritative");
    check(h.byId.get("dialogContext").textContent.includes("来源：独立展示副本（Codex）"), "full_text must state display copy source");
    check(!h.byId.get("dialogBody").textContent.includes("L0"), "ordinary task modal must not leak L0");
    check(!h.byId.get("dialogBody").textContent.includes("哈希"), "ordinary task modal must not leak 哈希");
    check(h.byId.get("dialogBody").textContent.includes("任务正文第一行"), "task full_text rendered verbatim");
    checkEqual(newTaskBtn.textContent, "查看正文", "task button upgrades to 查看正文 after full_text confirmed");
    check(h.byId.get("docs").textContent.includes("展示版 · Codex"), "task row notes display copy source");

    // Poll while dialog is open -> recreates buttons AGAIN -> closing via Close button focuses newest live button!
    h.firePollTick();
    await flushMicrotasks();
    const liveTaskBtnAfterPoll = h.findDocButton("task");
    check(liveTaskBtnAfterPoll !== newTaskBtn && liveTaskBtnAfterPoll.isConnected, "poll recreates live connected task button");
    check(!newTaskBtn.isConnected, "previous task button detached by poll renderDocs");
    h.byId.get("dialogCloseBtn").click();
    checkEqual(oldTaskBtn.focusCount, 0, "detached old button must not receive focus");
    checkEqual(liveTaskBtnAfterPoll.focusCount, 1, "closing dialog must focus currently connected task button");
    checkEqual(h.doc.activeElement, liveTaskBtnAfterPoll, "document.activeElement must be connected task button");

    // 2. Delivery -> absent display copy -> clearly marked summary & button updates to 查看摘要.
    h.findDocButton("delivery").click();
    await flushMicrotasks();
    check(h.byId.get("dialogContext").textContent.includes("只读摘要"), "absent copy must be labeled 只读摘要");
    check(h.byId.get("dialogBody").textContent.includes("自报测试与完成通知均不等于独立复核验收"), "delivery boundary warning present");
    check(h.byId.get("dialogBody").textContent.includes("工作树快照稳定性检查"), "host checks translated to Chinese");
    check(!h.byId.get("dialogBody").textContent.includes("worktree_snapshot_stable"), "raw host check enum must not leak in ordinary delivery modal");
    check(!h.byId.get("dialogBody").textContent.includes("worktree_v2"), "raw artifact_kind enum must not leak in ordinary delivery modal");
    checkEqual(h.findDocButton("delivery").textContent, "查看摘要", "delivery button updates to 查看摘要 after summary confirmed");
    h.doc.dispatchEvent("keydown", { key: "Escape" });
    checkEqual(h.doc.activeElement, h.findDocButton("delivery"), "Escape restores focus to connected delivery button");

    // 2b. Delivery -> fallback_invalid -> explains rejection reason in Chinese without leaking raw enum.
    deliveryMode = "fallback_invalid";
    h.findDocButton("delivery").click();
    await flushMicrotasks();
    check(h.byId.get("dialogBody").textContent.includes("展示副本与当前正式记录不匹配"), "fallback_invalid explains mismatch in Chinese");
    check(!h.byId.get("dialogBody").textContent.includes("binding_mismatch"), "raw rejection_code must not leak in ordinary modal");
    h.byId.get("dialogCloseBtn").click();

    // 2c. Delivery -> unavailable -> clearly shows Chinese reason (no raw English state_note), button updates to 暂不可用, retry works!
    deliveryMode = "unavailable";
    h.findDocButton("delivery").click();
    await flushMicrotasks();
    check(h.byId.get("dialogContext").textContent.includes("不可用"), "unavailable badge displayed");
    check(h.byId.get("dialogBody").textContent.includes("完整性核验失败"), "unavailable reason explained in Chinese");
    check(!h.byId.get("dialogBody").textContent.includes("Delivery artifact failed"), "raw English state_note must not leak in ordinary modal");
    checkEqual(h.findDocButton("delivery").textContent, "暂不可用", "delivery button reflects unavailable state");
    check(!h.findDocButton("delivery").disabled, "unavailable button stays clickable for retry/reason inspection");
    const retryBtns = findAll(h.byId.get("dialogBody"), (n) => n.tagName === "BUTTON" && n.textContent.includes("重新读取"));
    checkEqual(retryBtns.length, 1, "unavailable dialog provides retry button");
    deliveryMode = "absent";
    retryBtns[0].click();
    await flushMicrotasks();
    checkEqual(h.findDocButton("delivery").textContent, "查看摘要", "retry inside dialog refreshes delivery to summary");
    h.byId.get("dialogCloseBtn").click();

    // 3. Files -> verified manifest with truncation count & verbatim relative paths.
    h.findDocButton("files").click();
    await flushMicrotasks();
    check(h.byId.get("dialogContext").textContent.includes("已校验变更文件清单"), "files dialog badge");
    check(h.byId.get("dialogBody").textContent.includes("省略 4 个"), "files truncation count displayed");
    check(h.byId.get("dialogBody").textContent.includes("assets/monitor.html"), "file path displayed verbatim");
    checkEqual(h.findDocButton("files").textContent, "查看清单", "files button stays 查看清单");
    h.byId.get("dialogCloseBtn").click();

    // 4. Review -> summary in clean Chinese (no raw English merge_boundary_note / pending_action / formal_state / ACK).
    h.findDocButton("review").click();
    await flushMicrotasks();
    check(h.byId.get("dialogContext").textContent.includes("只读摘要"), "review summary badge");
    const revBody = h.byId.get("dialogBody").textContent;
    check(revBody.includes("默认未自动合并或提交代码"), "review unmerged boundary displayed in Chinese");
    check(revBody.includes("最终确认时间"), "review timestamps use 最终确认时间 instead of ACK");
    for (const leaked of ["Handled does NOT imply merged", "No pending protocol action", "completed", "ACK"]) {
      check(!revBody.includes(leaked), `ordinary review modal must not leak '${leaked}'`);
    }
    checkEqual(h.findDocButton("review").textContent, "查看摘要", "review button updates to 查看摘要");
    h.byId.get("dialogCloseBtn").click();

    // 5. Cache TTL expiration -> advancing clock >30s and polling expires stale cached button labels back to 查看详情 without prefetching!
    const detailCountBeforeExpiry = h.fetchCalls.filter((c) => c.url.startsWith("/api/detail")).length;
    h.advanceTime(35000);
    h.firePollTick();
    await flushMicrotasks();
    checkEqual(
      h.fetchCalls.filter((c) => c.url.startsWith("/api/detail")).length,
      detailCountBeforeExpiry,
      "TTL expiry must NEVER trigger background detail prefetch"
    );
    checkEqual(h.findDocButton("task").textContent, "查看详情", "expired task label resets to 查看详情");
    checkEqual(h.findDocButton("delivery").textContent, "查看详情", "expired delivery label resets to 查看详情");
    checkEqual(h.findDocButton("review").textContent, "查看详情", "expired review label resets to 查看详情");
    checkEqual(h.findDocButton("files").textContent, "查看清单", "files label remains 查看清单");
  } finally {
    h.clearAllTimers();
  }
}

async function testLateDetailResponsesAndInvalidationCleanup(scriptSource) {
  const tokA = "st_a1a1a1a1a1a1a1a1";
  const tokB = "st_b2b2b2b2b2b2b2b2";
  const optA = makeStoreOption(tokA, "Root-A", "C:/ws/a");
  const optB = makeStoreOption(tokB, "Root-B", "C:/ws/b");
  const pendingDetails = [];

  let aInvalid = false;

  const h = createHarness(scriptSource, (url, record) => {
    if (url === "/api/snapshot") {
      return makeJsonResponse(200, {
        ok: true,
        server_time: "2026-04-01T12:00:00Z",
        store_binding_mode: "unbound",
        selection_required: true,
        active_store: null,
        known_stores: aInvalid ? [optB] : [optA, optB],
        known_stores_degraded: false,
        served_from_cache: false,
        cache_age_ms: 0,
        snapshot: null,
      });
    }
    if (url === `/api/snapshot?store=${tokA}`) {
      return makeJsonResponse(200, {
        ok: true,
        server_time: "2026-04-01T12:00:01Z",
        store_binding_mode: "unbound",
        selection_required: false,
        active_store: { token: tokA, label: "Root-A", path_display: "C:/ws/a" },
        known_stores: [optA, optB],
        known_stores_degraded: false,
        served_from_cache: false,
        cache_age_ms: 0,
        snapshot: makeSnapshot([makeRun("run-A-1"), makeRun("run-A-2")]),
      });
    }
    if (url === `/api/snapshot?store=${tokB}`) {
      return makeJsonResponse(200, {
        ok: true,
        server_time: "2026-04-01T12:00:02Z",
        store_binding_mode: "unbound",
        selection_required: false,
        active_store: { token: tokB, label: "Root-B", path_display: "C:/ws/b" },
        known_stores: [optB],
        known_stores_degraded: false,
        served_from_cache: false,
        cache_age_ms: 0,
        snapshot: makeSnapshot([makeRun("run-B-1")]),
      });
    }
    if (url.startsWith("/api/detail?")) {
      const d = createDeferred();
      pendingDetails.push({ url, record, d });
      return d.promise;
    }
    throw new Error("Unexpected URL in late detail test: " + url);
  });

  try {
    await flushMicrotasks();
    h.findStoreButton("Root-A").click();
    await flushMicrotasks();

    // 1. Open slow task detail for run-A-1, then switch run to run-A-2 -> dialog closes & late response ignored!
    h.findDocButton("task").click();
    await flushMicrotasks(2);
    checkEqual(pendingDetails.length, 1, "slow detail for run-A-1 queued");
    check(h.byId.get("detailDialog").open, "dialog open while loading");

    const picker = h.byId.get("taskPicker");
    picker.value = "run-A-2";
    picker.dispatch("change", { target: picker });
    check(!h.byId.get("detailDialog").open, "switching run must close detail dialog");
    check(pendingDetails[0].record.aborted, "switching run must abort pending detail fetch");
    checkEqual(h.byId.get("dialogBody").textContent, "", "switching run must clear dialog body");

    pendingDetails[0].d.resolve(
      makeJsonResponse(200, {
        ok: true,
        schema: "pairtern.monitor.detail.v1",
        server_time: "2026-04-01T12:00:05Z",
        store_binding_mode: "unbound",
        active_store: { token: tokA, label: "Root-A", path_display: "C:/ws/a" },
        run_id: "run-A-1",
        kind: "task",
        detail: {
          schema: "pairtern.monitor.detail.v1",
          run_id: "run-A-1",
          kind: "task",
          content_type: "full_text",
          content_source: "display_copy",
          state_code: "ready",
          state_note: "late",
          display_copy: { supported: true, state: "loaded", non_authoritative: true },
          full_text: "STALE_RUN_A1_DETAIL_MUST_NOT_APPEAR",
        },
      })
    );
    await flushMicrotasks(10);
    check(!h.byId.get("detailDialog").open, "late detail must not reopen dialog");
    checkEqual(h.byId.get("dialogBody").textContent, "", "late detail must not populate closed dialog");

    // 2. Open slow task detail for run-A-2, close via Esc, open delivery detail -> resolve delivery then late task.
    h.findDocButton("task").click();
    await flushMicrotasks(2);
    const slowTaskA2 = pendingDetails[1];
    h.doc.dispatchEvent("keydown", { key: "Escape" });
    check(slowTaskA2.record.aborted, "Esc must abort in-flight detail request");

    h.findDocButton("delivery").click();
    await flushMicrotasks(2);
    const fastDelA2 = pendingDetails[2];
    fastDelA2.d.resolve(
      makeJsonResponse(200, {
        ok: true,
        schema: "pairtern.monitor.detail.v1",
        server_time: "2026-04-01T12:00:06Z",
        store_binding_mode: "unbound",
        active_store: { token: tokA, label: "Root-A", path_display: "C:/ws/a" },
        run_id: "run-A-2",
        kind: "delivery",
        detail: {
          schema: "pairtern.monitor.detail.v1",
          run_id: "run-A-2",
          kind: "delivery",
          content_type: "full_text",
          content_source: "display_copy",
          state_code: "delivery_succeeded",
          state_note: "ok",
          display_copy: { supported: true, state: "loaded", non_authoritative: true },
          full_text: "CURRENT_DELIVERY_A2_OK",
        },
      })
    );
    await flushMicrotasks(10);
    check(h.byId.get("dialogBody").textContent.includes("CURRENT_DELIVERY_A2_OK"), "current delivery detail shown");

    slowTaskA2.d.resolve(
      makeJsonResponse(200, {
        ok: true,
        schema: "pairtern.monitor.detail.v1",
        server_time: "2026-04-01T12:00:04Z",
        store_binding_mode: "unbound",
        active_store: { token: tokA, label: "Root-A", path_display: "C:/ws/a" },
        run_id: "run-A-2",
        kind: "task",
        detail: {
          schema: "pairtern.monitor.detail.v1",
          run_id: "run-A-2",
          kind: "task",
          content_type: "full_text",
          content_source: "display_copy",
          state_code: "ready",
          state_note: "stale",
          display_copy: { supported: true, state: "loaded", non_authoritative: true },
          full_text: "STALE_TASK_A2_OVERWRITE_ATTEMPT",
        },
      })
    );
    await flushMicrotasks(10);
    check(h.byId.get("dialogBody").textContent.includes("CURRENT_DELIVERY_A2_OK"), "fresh delivery remains intact");
    check(!h.byId.get("dialogBody").textContent.includes("STALE_TASK_A2_OVERWRITE_ATTEMPT"), "late task must not overwrite");

    // 3. Detail endpoint returning 403 store_selection_invalid closes dialog & triggers safe store recovery!
    h.byId.get("dialogCloseBtn").click();
    aInvalid = true;
    h.findDocButton("review").click();
    await flushMicrotasks(2);
    const rev403 = pendingDetails[3];
    rev403.d.resolve(makeJsonResponse(403, { error: "store_selection_invalid" }));
    await flushMicrotasks(20);
    check(!h.byId.get("detailDialog").open, "403 from /api/detail must close dialog");
    check(h.byId.get("workspaceView").classList.contains("hidden"), "403 from /api/detail must hide workspace");
    check(!h.byId.get("storePickerView").classList.contains("hidden"), "403 from /api/detail must recover to picker");
    check(h.byId.get("banners").textContent.includes("存储根选择已失效"), "403 from /api/detail shows Chinese invalidation banner");
  } finally {
    h.clearAllTimers();
  }
}

async function testXssInjectionMissingFieldsVisibilityKeepaliveAndDisconnect(scriptSource, htmlSource) {
  // Static security & anti-demo checks on monitor.html.
  for (const forbidden of [
    "http://",
    "https://",
    "innerHTML",
    "outerHTML",
    "insertAdjacentHTML",
    "document.write",
    "eval(",
    " style=\"",
    "模拟数据",
    "演示下一步",
    "仅演示",
    "unsafe-inline",
  ]) {
    check(!htmlSource.includes(forbidden), `monitor.html must not contain '${forbidden}'`);
  }

  const tok = "st_f0f0f0f0f0f0f0f0";
  const xssCode = "<script>alert(1)</script>";
  const xssTitle = "<img src=x onerror=alert(2)>\u202E目标";
  const xssEvent = "<svg onload=alert(3)>\x1b[31m活动";
  const xssFull = "<iframe src=x></iframe>\n第二行安全文本";

  let failRequests = false;
  let emptyStoreMode = false;

  const h = createHarness(scriptSource, (url) => {
    if (failRequests) {
      return Promise.reject(new Error("connection_refused"));
    }
    if (url === "/api/snapshot?keepalive=1") {
      return makeJsonResponse(200, { ok: true, keepalive: true, server_time: "2026-04-01T12:10:00Z" });
    }
    if (url.startsWith("/api/detail?")) {
      return makeJsonResponse(200, {
        ok: true,
        schema: "pairtern.monitor.detail.v1",
        server_time: "2026-04-01T12:00:05Z",
        store_binding_mode: "explicit",
        active_store: { token: tok, label: "Safe", path_display: "C:/ws/safe" },
        run_id: "xss-run-01",
        kind: "task",
        detail: {
          schema: "pairtern.monitor.detail.v1",
          run_id: "xss-run-01",
          kind: "task",
          content_type: "full_text",
          content_source: "display_copy",
          state_code: "ready",
          state_note: "ok",
          display_copy: { supported: true, state: "loaded", non_authoritative: true },
          full_text: xssFull,
        },
      });
    }
    if (emptyStoreMode) {
      return makeJsonResponse(200, {
        ok: true,
        server_time: "2026-04-01T12:05:00Z",
        store_binding_mode: "explicit",
        selection_required: false,
        active_store: { token: tok, label: "Safe", path_display: "C:/ws/safe" },
        known_stores: [],
        known_stores_degraded: false,
        served_from_cache: false,
        cache_age_ms: 0,
        snapshot: makeSnapshot([], { store_exists: false }),
      });
    }
    const runs = [
      makeRun("xss-run-01", {
        task_code: xssCode,
        task_title: xssTitle,
        orchestrator: { kind: "x", label: "<b>Orch</b>", model: null },
        executor: { kind: "y", label: "<i>Exec</i>", model: "<script>m</script>" },
        recent_events: [{ at: "2026-04-01T12:00:01Z", kind: "agent", summary: xssEvent }],
      }),
      {
        run_id: "partial-missing-run",
        mode: "unknown",
        source: "formal_only",
        formal_state: "created",
        display_status: "created_unknown",
        next_actor: "unknown",
        verify_ack_only: false,
        liveness: "not_observed",
        sidecar_degraded: true,
        issue_count: 0,
      },
    ];
    return makeJsonResponse(200, {
      ok: true,
      server_time: "2026-04-01T12:00:02Z",
      store_binding_mode: "explicit",
      selection_required: false,
      active_store: { token: tok, label: "Safe", path_display: "C:/ws/safe" },
      known_stores: [],
      known_stores_degraded: true,
      served_from_cache: false,
      cache_age_ms: 0,
      snapshot: makeSnapshot(runs, {
        truncated: true,
        omitted_runs: 7,
        total_runs: 9,
        last_preflight_error: {
          at: "2026-04-01T12:00:01Z",
          mode: "worktree",
          diagnostic_code: "worktree_dirty",
          label: "wt-1",
        },
      }),
    });
  });

  try {
    await flushMicrotasks();
    // All XSS tags remain inert textContent; zero injected SCRIPT/IMG/IFRAME nodes created.
    checkEqual(h.byId.get("taskLabel").textContent, xssCode, "XSS task_code stays plain text");
    check(!h.byId.get("goalText").textContent.includes("\u202E"), "bidi override character stripped");
    check(h.byId.get("goalText").textContent.includes("<img src=x onerror=alert(2)>"), "HTML tag stays literal text");
    checkEqual(findAll(h.byId.get("workspaceView"), (n) => n.tagName === "SCRIPT" || n.tagName === "IMG" || n.tagName === "IFRAME").length, 0, "zero injected HTML elements in workspace");
    check(h.byId.get("banners").textContent.includes("工作树存在未清理改动"), "preflight error banner translates worktree_dirty to Chinese");
    check(!h.byId.get("banners").textContent.includes("worktree_dirty"), "preflight error banner must not leak raw enum worktree_dirty");
    check(h.byId.get("banners").textContent.includes("省略 7 条"), "truncation banner shown");

    // Tech details retains raw preflight diagnostic code and raw safe XSS event text as inert textContent.
    h.byId.get("techDetailBtn").click();
    check(h.byId.get("dialogBody").textContent.includes("worktree_dirty"), "tech details preserves raw preflight diagnostic_code");
    check(h.byId.get("dialogBody").textContent.includes("<svg onload=alert(3)>"), "tech details preserves raw event summary as inert text");
    checkEqual(findAll(h.byId.get("dialogBody"), (n) => n.tagName === "SVG" || n.tagName === "SCRIPT").length, 0, "zero injected SVG/SCRIPT in tech details");
    h.byId.get("dialogCloseBtn").click();

    // Detail full_text with HTML stays inert textContent.
    h.findDocButton("task").click();
    await flushMicrotasks();
    check(h.byId.get("dialogBody").textContent.includes("<iframe src=x></iframe>"), "detail full_text preserves literal text");
    checkEqual(findAll(h.byId.get("dialogBody"), (n) => n.tagName === "IFRAME").length, 0, "zero injected iframe in dialog");
    h.byId.get("dialogCloseBtn").click();

    // Missing/partial fields run renders cleanly without throwing and never exposes 侧车 or L0.
    const picker = h.byId.get("taskPicker");
    picker.value = "partial-missing-run";
    picker.dispatch("change", { target: picker });
    assertNoAsyncErrors("test13:partial-missing-fields");
    checkEqual(h.byId.get("modelName").textContent, "未指定", "missing executor yields 未指定");
    checkEqual(h.byId.get("statStart").textContent, "—", "missing created_at yields —");
    checkEqual(h.byId.get("modeTag").textContent, "实时记录受限", "sidecar_degraded shows user-friendly 实时记录受限 badge");
    check(!h.byId.get("timeline").textContent.includes("侧车"), "legacy empty timeline must not mention 侧车");
    check(!h.byId.get("timeline").textContent.includes("L0"), "legacy empty timeline must not mention L0");
    check(!h.byId.get("statusChip").textContent.includes("锁"), "created_unknown chip must not expose 锁 diagnostic");

    // Empty store (0 runs) renders cleanly.
    emptyStoreMode = true;
    h.byId.get("refreshNowBtn").click();
    await flushMicrotasks();
    check(h.byId.get("taskLabel").textContent.includes("存储目录尚未创建"), "empty store shows zero-write hint");
    check(h.byId.get("techDetailBtn").disabled, "techDetailBtn disabled when no runs");

    // Visibility hidden pauses 2.5s poll & 1s clock and starts 20s keepalive.
    h.doc.hidden = true;
    h.doc.dispatchEvent("visibilitychange");
    checkEqual(h.activeTimerIntervals().join(","), "20000", "hidden tab must run only 20s keepalive timer");
    h.fireKeepaliveTick();
    await flushMicrotasks();
    checkEqual(h.fetchCalls[h.fetchCalls.length - 1].url, "/api/snapshot?keepalive=1", "hidden keepalive hits lightweight endpoint");
    checkEqual(h.byId.get("modeTag").textContent, "后台保活", "hidden keepalive displays 后台保活 badge");

    // Disconnect during keepalive marks non-realtime & prompts reopen.
    failRequests = true;
    h.fireKeepaliveTick();
    await flushMicrotasks();
    check(h.byId.get("workspaceView").classList.contains("stale-overlay-dim"), "disconnected dims stale workspace");
    checkEqual(h.byId.get("modeTag").textContent, "非实时", "disconnected displays 非实时 badge");
    check(h.byId.get("banners").textContent.includes("并非实时状态"), "disconnected banner warns non-realtime");
    check(h.byId.get("banners").textContent.includes("请重新双击"), "disconnected banner instructs reopen");
  } finally {
    h.clearAllTimers();
  }
}

async function testEmptyStatesStoreAndTaskSwitchLabelIsolationAndFocusRecovery(scriptSource) {
  const tokA = "st_e1e1e1e1e1e1e1e1";
  const tokB = "st_e2e2e2e2e2e2e2e2";
  const optA = makeStoreOption(tokA, "Root-Alpha", "C:/ws/alpha");
  const optB = makeStoreOption(tokB, "Root-Beta", "C:/ws/beta");

  let runA1UpdatedAt = "2026-04-01T10:01:00Z";
  let runA1FormalState = "awaiting_review";
  let detailErrorOnce = false;

  const h = createHarness(scriptSource, (url) => {
    if (url === "/api/snapshot") {
      return makeJsonResponse(200, {
        ok: true,
        server_time: "2026-04-01T10:05:00Z",
        store_binding_mode: "unbound",
        selection_required: true,
        active_store: null,
        known_stores: [optA, optB],
        known_stores_degraded: false,
        served_from_cache: false,
        cache_age_ms: 0,
        snapshot: null,
      });
    }
    if (url === `/api/snapshot?store=${tokA}`) {
      return makeJsonResponse(200, {
        ok: true,
        server_time: "2026-04-01T10:05:01Z",
        store_binding_mode: "unbound",
        selection_required: false,
        active_store: { token: tokA, label: "Root-Alpha", path_display: "C:/ws/alpha" },
        known_stores: [optA, optB],
        known_stores_degraded: false,
        served_from_cache: false,
        cache_age_ms: 0,
        snapshot: makeSnapshot([
          makeRun("run-alpha-1", {
            formal_state: runA1FormalState,
            display_status: runA1FormalState === "completed" ? "completed_accepted" : "awaiting_review",
            updated_at: runA1UpdatedAt,
            recent_events: [],
          }),
          makeRun("run-alpha-sim", {
            mode: "simulation",
            source: "simulation",
            formal_state: "completed",
            display_status: "completed_accepted",
            resolution_decision: "accepted",
            recent_events: [],
          }),
          makeRun("run-alpha-legacy", {
            mode: "develop",
            source: "formal_only",
            formal_state: "completed",
            display_status: "completed_accepted",
            resolution_decision: "accepted",
            recent_events: [],
          }),
        ]),
      });
    }
    if (url === `/api/snapshot?store=${tokB}`) {
      return makeJsonResponse(200, {
        ok: true,
        server_time: "2026-04-01T10:05:02Z",
        store_binding_mode: "unbound",
        selection_required: false,
        active_store: { token: tokB, label: "Root-Beta", path_display: "C:/ws/beta" },
        known_stores: [optA, optB],
        known_stores_degraded: false,
        served_from_cache: false,
        cache_age_ms: 0,
        snapshot: makeSnapshot([
          makeRun("run-beta-1", {
            formal_state: "awaiting_review",
            display_status: "awaiting_review",
            recent_events: [],
          }),
        ]),
      });
    }
    if (url.startsWith("/api/detail?")) {
      if (detailErrorOnce) {
        detailErrorOnce = false;
        return makeJsonResponse(500, { error: "internal_error" });
      }
      const isAlpha = url.includes(tokA);
      const runId = url.includes("run-alpha-1")
        ? "run-alpha-1"
        : url.includes("run-alpha-sim")
        ? "run-alpha-sim"
        : url.includes("run-alpha-legacy")
        ? "run-alpha-legacy"
        : "run-beta-1";
      return makeJsonResponse(200, {
        ok: true,
        schema: "pairtern.monitor.detail.v1",
        server_time: "2026-04-01T10:05:05Z",
        store_binding_mode: "unbound",
        active_store: isAlpha
          ? { token: tokA, label: "Root-Alpha", path_display: "C:/ws/alpha" }
          : { token: tokB, label: "Root-Beta", path_display: "C:/ws/beta" },
        run_id: runId,
        kind: "task",
        detail: {
          schema: "pairtern.monitor.detail.v1",
          run_id: runId,
          kind: "task",
          content_type: "full_text",
          content_source: "display_copy",
          content_timestamp: "2026-04-01T10:02:00Z",
          formal_timestamp: "2026-04-01T10:00:00Z",
          state_code: "ready",
          state_note: "ok",
          display_copy: {
            supported: true,
            state: "loaded",
            non_authoritative: true,
            prepared_by: "Codex",
          },
          full_text: "独立展示版正文内容",
        },
      });
    }
    throw new Error("Unexpected URL in scenario 14: " + url);
  });

  try {
    await flushMicrotasks();
    h.findStoreButton("Root-Alpha").click();
    await flushMicrotasks();

    // 1. Initial task button is 查看详情 (no prefetch), then becomes 查看正文 after click.
    checkEqual(h.findDocButton("task").textContent, "查看详情", "initial task button on Root-Alpha is 查看详情");
    const firstBtn = h.findDocButton("task");
    firstBtn.click();
    await flushMicrotasks();
    const secondBtn = h.findDocButton("task");
    checkEqual(secondBtn.textContent, "查看正文", "task button becomes 查看正文 after full_text");
    check(!firstBtn.isConnected && secondBtn.isConnected, "old button detached, new button connected");
    // Backdrop click outside dialog rect closes dialog and restores focus to live connected button!
    h.byId.get("detailDialog").dispatch("click", {
      target: h.byId.get("detailDialog"),
      clientX: 10,
      clientY: 10,
    });
    check(!h.byId.get("detailDialog").open, "backdrop click closes dialog");
    checkEqual(h.doc.activeElement, secondBtn, "backdrop close focuses connected task button");
    checkEqual(firstBtn.focusCount, 0, "detached trigger never focused");

    // 2. Run state progression on SAME run invalidates stale button label without prefetching.
    const detailCallsBeforeProgress = h.fetchCalls.filter((c) => c.url.startsWith("/api/detail")).length;
    runA1FormalState = "completed";
    runA1UpdatedAt = "2026-04-01T10:04:00Z";
    h.firePollTick();
    await flushMicrotasks();
    checkEqual(
      h.fetchCalls.filter((c) => c.url.startsWith("/api/detail")).length,
      detailCallsBeforeProgress,
      "state progression must not prefetch /api/detail"
    );
    checkEqual(h.findDocButton("task").textContent, "查看详情", "run state change resets remembered button to 查看详情");

    // Re-open task -> 查看正文, then switch task to simulation -> MUST NOT reuse 查看正文!
    h.findDocButton("task").click();
    await flushMicrotasks();
    checkEqual(h.findDocButton("task").textContent, "查看正文", "task re-confirmed as 查看正文");
    h.byId.get("dialogCloseBtn").click();

    const picker = h.byId.get("taskPicker");
    picker.value = "run-alpha-sim";
    picker.dispatch("change", { target: picker });
    checkEqual(h.findDocButton("task").textContent, "查看详情", "switching to simulation run must NOT reuse old 查看正文 label");
    // Simulation empty state in timeline & all-log modal: no 侧车 / L0 / ACK.
    const simTimeline = h.byId.get("timeline").textContent;
    check(simTimeline.includes("离线模拟任务无实时过程记录"), "simulation empty timeline uses plain Chinese");
    check(!simTimeline.includes("侧车") && !simTimeline.includes("L0"), "simulation empty timeline hides 侧车 and L0");
    h.byId.get("allLogBtn").click();
    const simAllLog = h.byId.get("dialogBody").textContent;
    check(simAllLog.includes("离线模拟任务，不包含实时过程记录"), "simulation all-log empty notice uses plain Chinese");
    check(!simAllLog.includes("侧车") && !simAllLog.includes("L0") && !simAllLog.includes("ACK"), "simulation all-log hides technical terms");
    h.byId.get("dialogCloseBtn").click();

    // Switch to legacy formal_only run: empty state uses plain Chinese without 侧车 / L0 / ACK.
    picker.value = "run-alpha-legacy";
    picker.dispatch("change", { target: picker });
    const legacyTimeline = h.byId.get("timeline").textContent;
    check(legacyTimeline.includes("历史任务无实时过程记录"), "legacy empty timeline uses plain Chinese");
    check(!legacyTimeline.includes("侧车") && !legacyTimeline.includes("L0"), "legacy empty timeline hides 侧车 and L0");
    h.byId.get("allLogBtn").click();
    const legacyAllLog = h.byId.get("dialogBody").textContent;
    check(legacyAllLog.includes("历史任务记录，不包含实时过程记录"), "legacy all-log empty notice uses plain Chinese");
    check(!legacyAllLog.includes("侧车") && !legacyAllLog.includes("L0") && !legacyAllLog.includes("ACK"), "legacy all-log hides technical terms");
    h.byId.get("dialogCloseBtn").click();

    // Switch back to run-alpha-1 -> cache was cleared on task switch, so label is 查看详情!
    picker.value = "run-alpha-1";
    picker.dispatch("change", { target: picker });
    checkEqual(h.findDocButton("task").textContent, "查看详情", "switching back to earlier run does not reuse stale cached label");

    // 3. HTTP 500 error in /api/detail shows Chinese error notice with retry button, and retry succeeds!
    detailErrorOnce = true;
    h.findDocButton("task").click();
    await flushMicrotasks();
    check(h.byId.get("dialogBody").textContent.includes("读取只读详情失败"), "HTTP 500 shows Chinese error notice");
    const errRetryBtn = findAll(h.byId.get("dialogBody"), (n) => n.tagName === "BUTTON" && n.textContent.includes("重新读取"))[0];
    check(Boolean(errRetryBtn), "HTTP 500 detail dialog provides retry button");
    errRetryBtn.click();
    await flushMicrotasks();
    checkEqual(h.findDocButton("task").textContent, "查看正文", "retry recovers from transient detail HTTP error");
    h.byId.get("dialogCloseBtn").click();

    // 4. Switch root from Root-Alpha to Root-Beta -> MUST NOT reuse Root-Alpha's 查看正文 label!
    const storeSel = h.byId.get("storeSelector");
    storeSel.value = tokB;
    storeSel.dispatch("change", { target: storeSel });
    await flushMicrotasks();
    checkEqual(h.findDocButton("task").textContent, "查看详情", "switching store root must NOT reuse previous root's 查看正文 label");
  } finally {
    h.clearAllTimers();
  }
}

async function main() {
  const html = fs.readFileSync(MONITOR_HTML_PATH, "utf8");
  const scriptSource = extractEmbeddedScript(html);

  const tests = [
    ["invalidated_store_recovery_and_reselect_b", testInvalidatedStoreRecoveryAndReselectB],
    ["late_responses_ignored", testLateResponsesIgnored],
    ["empty_manifest_recovery", testEmptyManifestRecovery],
    ["cwd_auto_bind_recovery_waits_for_user_selection", testCwdAutoBindRecoveryDoesNotQuietlyShowCwdTasks],
    ["explicit_binding_preserved", testExplicitBindingPreserved],
    ["mismatched_token_triggers_safe_invalidation", testMismatchedTokenResponseTriggersSafeInvalidation],
    ["dropdown_legacy_fallback_long_titles_and_follow_latest", testDropdownLegacyFallbackLongTitlesAndFollowLatest],
    ["clock_and_elapsed_freeze_on_ended", testClockAndElapsedFreezeOnEnded],
    ["five_stages_statuses_vendor_neutral_and_model_honesty", testFiveStagesStatusesVendorNeutralAndModelHonesty],
    ["recent_six_all_log_tech_modal_and_accessibility", testRecentSixAllLogTechModalAndAccessibility],
    ["four_detail_endpoints_full_text_summary_files_and_unavailable", testFourDetailEndpointsFullTextSummaryFilesAndUnavailable],
    ["late_detail_responses_and_invalidation_cleanup", testLateDetailResponsesAndInvalidationCleanup],
    ["xss_injection_missing_fields_visibility_keepalive_and_disconnect", (src) => testXssInjectionMissingFieldsVisibilityKeepaliveAndDisconnect(src, html)],
    ["empty_states_store_and_task_switch_label_isolation_and_focus_recovery", testEmptyStatesStoreAndTaskSwitchLabelIsolationAndFocusRecovery],
  ];

  for (const [name, fn] of tests) {
    const beforeAssertions = totalAssertions;
    await fn(scriptSource);
    await flushMicrotasks(5);
    assertNoAsyncErrors(name);
    check(
      totalAssertions > beforeAssertions,
      `test ${name} must execute at least one assertion`
    );
    process.stdout.write(`ok - ${name} (${totalAssertions - beforeAssertions} assertions)\n`);
  }

  check(totalAssertions >= 180, "regression suite must execute comprehensive assertions");
  process.stdout.write(`PASS: ${tests.length} tests, ${totalAssertions} assertions\n`);
}

main().catch((err) => {
  process.stderr.write(`FAIL: ${err && err.stack ? err.stack : String(err)}\n`);
  process.exit(1);
});
