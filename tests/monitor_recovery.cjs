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

class FakeElement {
  constructor(tagName, id) {
    this.tagName = String(tagName).toUpperCase();
    this.id = id || "";
    this.classList = new FakeClassList(this);
    this.children = [];
    this.parentNode = null;
    this.listeners = new Map();
    this._text = "";
    this.type = "";
    this.value = "";
    this.selected = false;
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
    this.children = [];
    this._text = val === undefined || val === null ? "" : String(val);
  }

  appendChild(child) {
    if (child.parentNode) {
      child.parentNode.removeChild(child);
    }
    child.parentNode = this;
    this.children.push(child);
    return child;
  }

  removeChild(child) {
    const idx = this.children.indexOf(child);
    if (idx !== -1) {
      this.children.splice(idx, 1);
      child.parentNode = null;
    }
    return child;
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
    this.dispatch("click", { target: this });
  }
}

function findAll(root, predicate, out) {
  const acc = out || [];
  if (predicate(root)) {
    acc.push(root);
  }
  for (const child of root.children) {
    findAll(child, predicate, acc);
  }
  return acc;
}

function createFakeDocument() {
  const byId = new Map();
  const docListeners = new Map();

  function register(tag, id, className) {
    const el = new FakeElement(tag, id);
    if (className) {
      el.className = className;
    }
    byId.set(id, el);
    return el;
  }

  register("div", "actorPairPill", "actor-pair-pill");
  register("span", "bindingModeLabel", "");
  register("span", "activeRootPath", "root-path-text");
  register("select", "storeSelector", "store-select hidden");
  register("span", "refreshStatus", "refresh-status");
  register("span", "refreshStatusText", "");
  register("button", "refreshNowBtn", "btn");
  register("section", "banners", "banners hidden");
  register("main", "storePickerView", "center-panel hidden");
  register("main", "workspaceView", "workspace hidden");
  register("button", "followLatestBtn", "btn btn-active");
  register("div", "sidebarCounts", "sidebar-counts");
  register("div", "runList", "run-list");
  register("section", "detailCol", "detail-col");

  const doc = {
    hidden: false,
    getElementById(id) {
      const found = byId.get(id);
      if (!found) {
        throw new Error("Missing element in fake DOM: #" + id);
      }
      return found;
    },
    createElement(tag) {
      return new FakeElement(tag, "");
    },
    addEventListener(type, fn) {
      if (!docListeners.has(type)) {
        docListeners.set(type, []);
      }
      docListeners.get(type).push(fn);
    },
    dispatchEvent(type) {
      const fns = docListeners.get(type) || [];
      for (const fn of fns) {
        fn({ target: doc });
      }
    },
  };
  return { doc, byId };
}

function makeRun(runId, overrides) {
  return Object.assign(
    {
      run_id: runId,
      mode: "develop",
      source: "monitored",
      formal_state: "awaiting_review",
      display_status: "awaiting_review",
      next_actor: "orchestrator",
      orchestrator: { id: "codex", label: "Codex", model: null },
      executor: { id: "gemini", label: "Gemini", model: "gemini-4-neon-high" },
      created_at: "2026-04-01T10:00:00Z",
      delivered_at: "2026-04-01T10:01:00Z",
      claimed_at: null,
      resolved_at: null,
      acknowledged_at: null,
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
      status_note: null,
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
      generated_at: "2026-04-01T10:05:00Z",
      store_exists: true,
      total_runs: runs.length,
      pending_runs: runs.length,
      completed_runs: 0,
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

async function flushMicrotasks(rounds) {
  const n = rounds || 12;
  for (let i = 0; i < n; i += 1) {
    await Promise.resolve();
  }
  await new Promise((resolve) => setImmediate(resolve));
}

function createHarness(scriptSource, fetchHandler) {
  const { doc, byId } = createFakeDocument();
  const intervals = new Map();
  let nextTimerId = 1;
  const fetchCalls = [];

  function fakeSetInterval(fn, ms) {
    const id = nextTimerId++;
    intervals.set(id, { fn, ms });
    return id;
  }

  function fakeClearInterval(id) {
    intervals.delete(id);
  }

  function fakeFetch(url, opts) {
    const record = {
      url,
      opts: opts || {},
      signal: opts && opts.signal ? opts.signal : null,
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
    Date,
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

  function getNoticeBanners() {
    const banners = byId.get("banners");
    return findAll(banners, (el) => el.classList.contains("banner"));
  }

  return {
    doc,
    byId,
    fetchCalls,
    firePollTick,
    clearAllTimers,
    getPickerCards,
    findStoreButton,
    getNoticeBanners,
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
    check(h.byId.get("runList").textContent.includes("run-A-01"), "runList must show run-A-01");
    check(h.byId.get("detailCol").textContent.includes("run-A-01"), "detailCol must show run-A-01");

    // Invalidate A and trigger next poll.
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
    checkEqual(h.byId.get("runList").textContent, "", "old runList must be cleared");
    checkEqual(h.byId.get("detailCol").textContent, "", "old detailCol must be cleared");
    checkEqual(h.byId.get("sidebarCounts").textContent, "", "old sidebarCounts must be cleared");

    check(!h.byId.get("storePickerView").classList.contains("hidden"), "picker must be visible after recovery 200");
    checkEqual(h.getPickerCards().length, 1, "recovered picker must list only B");
    check(h.byId.get("storePickerView").textContent.includes("Repo-B"), "recovered picker must display Repo-B");
    check(!h.byId.get("storePickerView").textContent.includes("Repo-A"), "recovered picker must not list removed Repo-A");

    // Periodic poll while waiting on picker must NEVER re-request invalid tokA.
    const callsBeforeIdlePoll = h.fetchCalls.length;
    h.firePollTick();
    await flushMicrotasks();
    assertNoAsyncErrors("test1:idle-poll-on-picker");
    checkEqual(h.fetchCalls[callsBeforeIdlePoll].url, "/api/snapshot", "subsequent poll on picker must stay untokened");
    checkEqual(h.getNoticeBanners().length, 1, "single Chinese notice must remain intact without duplicating");

    // Reselect B and verify subsequent refresh works normally.
    const btnB = h.findStoreButton("Repo-B");
    check(btnB !== null, "must find button for Repo-B");
    btnB.click();
    await flushMicrotasks();
    assertNoAsyncErrors("test1:select-B");

    check(h.byId.get("storePickerView").classList.contains("hidden"), "picker must hide after selecting B");
    check(!h.byId.get("workspaceView").classList.contains("hidden"), "workspace must appear for B");
    check(h.byId.get("banners").classList.contains("hidden"), "invalidation notice must clear after selecting B");
    check(h.byId.get("runList").textContent.includes("run-B-01"), "runList must show run-B-01");
    check(h.byId.get("detailCol").textContent.includes("run-B-01"), "detailCol must show run-B-01");
    check(!h.byId.get("detailCol").textContent.includes("run-A-01"), "detailCol must not leak old A task");

    h.firePollTick();
    await flushMicrotasks();
    assertNoAsyncErrors("test1:refresh-B");
    checkEqual(
      h.fetchCalls[h.fetchCalls.length - 1].url,
      `/api/snapshot?store=${tokB}`,
      "refresh after selecting B must poll tokB"
    );
    check(h.byId.get("runList").textContent.includes("run-B-02"), "refresh must update B to run-B-02");
    check(h.byId.get("detailCol").textContent.includes("run-B-02"), "detailCol must update to run-B-02");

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
  function createDeferred() {
    let resolveFn;
    let rejectFn;
    const promise = new Promise((resolve, reject) => {
      resolveFn = resolve;
      rejectFn = reject;
    });
    return { promise, resolve: resolveFn, reject: rejectFn };
  }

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
    check(h.byId.get("detailCol").textContent.includes("run-A-initial"), "A should be loaded initially");

    // Step 3: slow poll for A (remains pending).
    h.firePollTick();
    await flushMicrotasks(2);
    checkEqual(deferred.length, 1, "slow poll for A should be pending");
    const slowPollA = deferred[0];
    checkEqual(slowPollA.url, `/api/snapshot?store=${tokA}`, "slow poll should target tokA");

    // Step 4: manual refresh for A aborts step 3 and returns 403 -> triggers step 5 recovery.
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

    // Resolve LATE step 3 with stale 200 OK for A BEFORE recovery completes!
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
    checkEqual(h.byId.get("detailCol").textContent, "", "late A response must NOT repopulate detailCol");
    check(!h.byId.get("runList").textContent.includes("run-A-LATE-STALE"), "late A run must be ignored");

    // Complete recovery with B only.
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

    // Select B (step 6), then immediately trigger manual refresh (step 7), resolve 7 first, then late 6!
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
    check(h.byId.get("detailCol").textContent.includes("run-B-FRESH"), "newer B response must render");

    // Now resolve late B with stale data AND ensure it does not overwrite fresh B.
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
    check(h.byId.get("detailCol").textContent.includes("run-B-FRESH"), "fresh B must remain displayed");
    check(!h.byId.get("detailCol").textContent.includes("run-B-STALE-OLD"), "late B must not overwrite fresh B");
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
    check(h.byId.get("runList").textContent.includes("run-solo-A"), "Solo-A should render");

    phase = "empty";
    const beforeCount = h.fetchCalls.length;
    h.firePollTick();
    await flushMicrotasks(20);
    assertNoAsyncErrors("test3:empty-manifest-recovery");

    check(h.byId.get("workspaceView").classList.contains("hidden"), "workspace must stay hidden on empty manifest");
    checkEqual(h.byId.get("detailCol").textContent, "", "detailCol must be cleared");
    checkEqual(h.getNoticeBanners().length, 1, "must display single invalidation notice on empty manifest");
    check(!h.byId.get("storePickerView").classList.contains("hidden"), "empty picker view must be visible");
    check(
      h.byId.get("storePickerView").textContent.includes("暂无可观测的 PairTern 存储"),
      "empty picker must display empty-state guidance"
    );
    checkEqual(h.getPickerCards().length, 0, "empty manifest must have 0 store cards");

    // Click "立即刷新列表" after B is registered -> picker shows B -> user can select B.
    phase = "repopulated";
    const refreshBtns = findAll(
      h.byId.get("storePickerView"),
      (el) => el.tagName === "BUTTON" && el.textContent.includes("立即刷新列表")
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
    check(h.byId.get("detailCol").textContent.includes("run-added-B"), "detailCol must show run-added-B");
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
    // 1. Initial default cwd binding MUST still work normally!
    await flushMicrotasks();
    assertNoAsyncErrors("test4:initial-cwd");
    check(!h.byId.get("workspaceView").classList.contains("hidden"), "initial default cwd must display workspace");
    check(h.byId.get("storePickerView").classList.contains("hidden"), "initial default cwd must hide picker");
    check(h.byId.get("detailCol").textContent.includes("run-CWD-SECRET-01"), "initial default cwd must show cwd run");
    checkEqual(h.byId.get("activeRootPath").textContent, "C:/ws/cwd-root", "initial cwd path must be shown");

    // Verify normal poll keeps polling tokCwd.
    h.firePollTick();
    await flushMicrotasks();
    checkEqual(
      h.fetchCalls[h.fetchCalls.length - 1].url,
      `/api/snapshot?store=${tokCwd}`,
      "normal cwd poll should request tokCwd"
    );

    // 2. Switch to Known-A via topbar storeSelector dropdown.
    const selector = h.byId.get("storeSelector");
    check(!selector.classList.contains("hidden"), "storeSelector should be visible when known_stores exist");
    selector.value = tokA;
    selector.dispatch("change", { target: selector });
    await flushMicrotasks();
    assertNoAsyncErrors("test4:switch-to-A");
    check(h.byId.get("detailCol").textContent.includes("run-A-01"), "workspace must switch to Known-A");

    // 3. Invalidate Known-A -> 403 -> recovery GET /api/snapshot returns auto-bound cwd!
    aInvalidated = true;
    const beforeInvalidation = h.fetchCalls.length;
    h.firePollTick();
    await flushMicrotasks(20);
    assertNoAsyncErrors("test4:a-403-recovery-with-cwd");

    // MUST NOT quietly display Cwd-Root's tasks or banners!
    check(h.byId.get("workspaceView").classList.contains("hidden"), "recovery with valid cwd must keep workspace hidden");
    checkEqual(h.byId.get("runList").textContent, "", "recovery must clear runList and not show cwd runs");
    checkEqual(h.byId.get("detailCol").textContent, "", "recovery must clear detailCol and not show cwd run detail");
    check(
      !h.byId.get("detailCol").textContent.includes("run-CWD-SECRET-01"),
      "cwd tasks must NOT silently appear during recovery"
    );
    check(
      !h.byId.get("banners").textContent.includes("正式协议记录不一致"),
      "unchosen cwd snapshot banners must NOT leak during recovery"
    );
    const banners = h.getNoticeBanners();
    checkEqual(banners.length, 1, "only the single store-invalidation notice banner should show");
    check(banners[0].textContent.includes("存储根选择已失效"), "invalidation notice must be displayed");
    checkEqual(h.byId.get("bindingModeLabel").textContent, "未选择存储根", "topbar must indicate no active root selected");

    // Picker must be visible and let user choose between Cwd-Root and Known-B.
    check(!h.byId.get("storePickerView").classList.contains("hidden"), "picker must be shown for user selection");
    check(h.findStoreButton("Known-B") !== null, "picker must offer Known-B");
    check(h.findStoreButton("Cwd-Root") !== null, "picker must offer Cwd-Root as an explicit choice");

    // Another periodic poll while waiting for user choice MUST STILL NOT quietly show cwd tasks or re-request tokA!
    const beforeWaitPoll = h.fetchCalls.length;
    h.firePollTick();
    await flushMicrotasks();
    assertNoAsyncErrors("test4:poll-while-waiting-manual-choice");
    checkEqual(h.fetchCalls[beforeWaitPoll].url, "/api/snapshot", "poll while waiting for choice must stay untokened");
    check(h.byId.get("workspaceView").classList.contains("hidden"), "workspace must stay hidden until user chooses");
    checkEqual(h.byId.get("detailCol").textContent, "", "detailCol must remain empty until user chooses");

    // 4. User actively chooses Cwd-Root -> now Cwd-Root tasks appear and refresh normally!
    h.findStoreButton("Cwd-Root").click();
    await flushMicrotasks();
    assertNoAsyncErrors("test4:explicitly-choose-cwd");
    checkEqual(
      h.fetchCalls[h.fetchCalls.length - 1].url,
      `/api/snapshot?store=${tokCwd}`,
      "explicitly choosing cwd card must request tokCwd"
    );
    check(!h.byId.get("workspaceView").classList.contains("hidden"), "workspace must appear after user chooses Cwd-Root");
    check(h.byId.get("detailCol").textContent.includes("run-CWD-SECRET-01"), "Cwd-Root run must display after user chooses it");
    check(
      !h.byId.get("banners").textContent.includes("存储根选择已失效"),
      "invalidation notice must clear after explicit choice"
    );

    const retriedA = h.fetchCalls.slice(beforeInvalidation + 1).filter((c) => c.url.includes(tokA));
    checkEqual(retriedA.length, 0, "invalid tokA must never be retried");

    // 5. Switch to B from cwd-auto-bind recovery as well (new session verifying picking B works cleanly).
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
      check(h2.byId.get("detailCol").textContent.includes("run-B-02"), "detailCol displays Known-B run");
      check(!h2.byId.get("detailCol").textContent.includes("run-CWD-SECRET-02"), "cwd task never leaks into B");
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
    check(h.byId.get("detailCol").textContent.includes("run-A-OK"), "Root-A should be active");

    mismatchMode = true;
    h.firePollTick();
    await flushMicrotasks(20);
    assertNoAsyncErrors("test6:mismatched-token-invalidation");
    check(h.byId.get("workspaceView").classList.contains("hidden"), "mismatched active_store must hide workspace");
    checkEqual(h.byId.get("detailCol").textContent, "", "mismatched active_store must not render other root");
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
    checkEqual(h.byId.get("bindingModeLabel").textContent, "显式绑定根", "explicit mode label must be preserved");
    check(h.byId.get("detailCol").textContent.includes("run-EXP-01"), "explicit run must render");

    h.firePollTick();
    await flushMicrotasks();
    assertNoAsyncErrors("test5:explicit-poll");
    checkEqual(
      h.fetchCalls[h.fetchCalls.length - 1].url,
      `/api/snapshot?store=${tokExp}`,
      "explicit poll must keep using explicit token"
    );
    check(h.byId.get("detailCol").textContent.includes("run-EXP-02"), "explicit poll must update run");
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

  check(totalAssertions >= 50, "regression suite must execute comprehensive assertions");
  process.stdout.write(`PASS: ${tests.length} tests, ${totalAssertions} assertions\n`);
}

main().catch((err) => {
  process.stderr.write(`FAIL: ${err && err.stack ? err.stack : String(err)}\n`);
  process.exit(1);
});
