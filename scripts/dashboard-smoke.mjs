// End-to-end dashboard smoke test over the Chrome DevTools Protocol.
//
// Launches headless Edge against the running Vite dev server, waits for the graph to
// render, clicks the "Model returns garbage" scenario, and waits for every planted node
// to reach NeedsHumanReview. It checks the node audit outcomes as well as the UI, captures
// a screenshot, and reports any console errors or failed requests.
//
// Usage: node scripts/dashboard-smoke.mjs   (server + `npm run dev` must be up)
import { spawn } from "node:child_process";
import { mkdtempSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const BASE = process.env.SCG_DASHBOARD ?? "http://localhost:5173";
const EDGE = process.env.EDGE_PATH ??
  "C:\\Program Files (x86)\\Microsoft\\Edge\\Application\\msedge.exe";
const PORT = Number(process.env.CDP_PORT ?? 9333);
const SHOT = process.env.SHOT_PATH ?? "docs/dashboard-malformed.png";
const userDataDir = mkdtempSync(join(tmpdir(), "scg-cdp-"));

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

async function poll(fn, label, timeoutMs = 15000, interval = 200) {
  const start = Date.now();
  let last;
  while (Date.now() - start < timeoutMs) {
    try {
      last = await fn();
      if (last) return last;
    } catch (error) {
      last = error.message;
    }
    await sleep(interval);
  }
  throw new Error(`timed out waiting for ${label}${last ? `; last=${last}` : ""}`);
}

const browser = spawn(
  EDGE,
  [
    "--headless=new",
    "--disable-gpu",
    "--hide-scrollbars",
    "--no-first-run",
    "--no-default-browser-check",
    `--remote-debugging-port=${PORT}`,
    `--user-data-dir=${userDataDir}`,
    "--window-size=1440,900",
    "about:blank",
  ],
  { stdio: "ignore" },
);

let ws;
const pending = new Map();
const listeners = new Map();
let nextId = 1;
const consoleErrors = [];
const failedRequests = [];

function send(method, params = {}) {
  const id = nextId++;
  return new Promise((resolve, reject) => {
    pending.set(id, { resolve, reject });
    ws.send(JSON.stringify({ id, method, params }));
  });
}

function once(method, timeoutMs = 15000) {
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error(`no ${method} within ${timeoutMs}ms`)), timeoutMs);
    const list = listeners.get(method) ?? [];
    list.push((params) => {
      clearTimeout(timer);
      resolve(params);
    });
    listeners.set(method, list);
  });
}

async function evaluate(expression) {
  const result = await send("Runtime.evaluate", {
    expression,
    awaitPromise: true,
    returnByValue: true,
  });
  if (result.exceptionDetails) {
    throw new Error(result.exceptionDetails.text ?? "evaluate failed");
  }
  return result.result.value;
}

async function fillField(selector, value) {
  return evaluate(`(() => {
    const element = document.querySelector(${JSON.stringify(selector)});
    if (!element) return false;
    const setter = Object.getOwnPropertyDescriptor(Object.getPrototypeOf(element), "value")?.set;
    if (!setter) return false;
    setter.call(element, ${JSON.stringify(value)});
    element.dispatchEvent(new Event("input", { bubbles: true }));
    element.dispatchEvent(new Event("change", { bubbles: true }));
    return true;
  })()`);
}

const failures = [];
function check(label, ok, detail = "") {
  if (!ok) failures.push(label + (detail ? `: ${detail}` : ""));
  console.log(`${ok ? "PASS" : "FAIL"}  ${label}${detail ? ` (${detail})` : ""}`);
}

try {
  const target = await poll(async () => {
    const res = await fetch(`http://127.0.0.1:${PORT}/json/list`);
    const list = await res.json();
    return list.find((t) => t.type === "page") ?? null;
  }, "DevTools page target", 20000, 300);

  ws = new WebSocket(target.webSocketDebuggerUrl);
  await new Promise((resolve, reject) => {
    ws.addEventListener("open", resolve, { once: true });
    ws.addEventListener("error", () => reject(new Error("CDP socket failed")), { once: true });
  });

  ws.addEventListener("message", (event) => {
    const msg = JSON.parse(event.data);
    if (msg.id) {
      const waiter = pending.get(msg.id);
      if (!waiter) return;
      pending.delete(msg.id);
      if (msg.error) waiter.reject(new Error(msg.error.message));
      else waiter.resolve(msg.result);
      return;
    }
    if (msg.method === "Runtime.consoleAPICalled" && msg.params.type === "error") {
      consoleErrors.push(msg.params.args.map((a) => a.value ?? a.description ?? "").join(" "));
    }
    if (msg.method === "Runtime.exceptionThrown") {
      consoleErrors.push(msg.params.exceptionDetails.exception?.description ??
        msg.params.exceptionDetails.text);
    }
    if (msg.method === "Log.entryAdded" && msg.params.entry.level === "error") {
      consoleErrors.push(msg.params.entry.text);
    }
    if (msg.method === "Network.loadingFailed" && !msg.params.canceled) {
      failedRequests.push(`${msg.params.type} ${msg.params.errorText}`);
    }
    for (const fn of listeners.get(msg.method) ?? []) fn(msg.params);
  });

  await send("Runtime.enable");
  await send("Page.enable");
  await send("Log.enable");
  await send("Network.enable");

  const loaded = once("Page.loadEventFired");
  await send("Page.navigate", { url: BASE + "/" });
  await loaded;

  const scenarioButtons = await poll(
    () => evaluate(`document.querySelectorAll(".scenarios button").length`),
    "scenario list to render",
  );
  check("all six demo scenarios are offered", scenarioButtons === 6, `${scenarioButtons} buttons`);

  await poll(
    () => evaluate(`document.querySelectorAll(".meta span").length > 2`),
    "graph metadata",
  );
  const initial = await evaluate(`(() => {
    const meta = document.querySelector(".meta")?.innerText ?? "";
    return {
      meta,
      nodes: document.querySelector(".graph-canvas") !== null,
      status: document.querySelector(".conn")?.innerText ?? "",
    };
  })()`);
  check("stream connects", initial.status.startsWith("stream open"), initial.status);
  check("canvas is mounted", initial.nodes === true);
  check("header shows a graph and node count", /graph \d+/.test(initial.meta) && /\d+ nodes/.test(initial.meta),
    initial.meta.replace(/\s+/g, " "));

  const titles = await evaluate(`[...document.querySelectorAll(".scenarios .sc-title")].map(e => e.textContent)`);
  check("scenario titles are the documented ones",
    titles.includes("Model returns garbage") && titles.includes("Sharded ring"),
    titles.join(" | "));

  async function clickScenario(title) {
    await poll(
      () => evaluate(`!document.querySelector(".scenarios button:disabled")`),
      "scenario controls to unlock",
    );
    return evaluate(`(() => {
      const button = [...document.querySelectorAll(".scenarios button")]
        .find(b => b.querySelector(".sc-title")?.textContent === ${JSON.stringify(title)});
      if (!button || button.disabled) return false;
      button.click();
      return true;
    })()`);
  }

  async function waitForScenario(id, timeoutMs = 20000) {
    return poll(async () => {
      const response = await fetch(BASE + "/api/graph");
      if (!response.ok) throw new Error(`/api/graph -> ${response.status}`);
      const view = await response.json();
      return view.scenario === id && view.planted?.nodes > 0 &&
        view.nodes.length > 0 && view.stats.in_flight === 0
        ? view
        : null;
    }, `${id} scenario to settle`, timeoutMs, 250);
  }

  const basicScenarios = [
    { id: "sharded_ring", title: "Sharded ring" },
    { id: "shared_tablet", title: "Shared tablet (household)" },
    { id: "cafe_wifi", title: "Café wifi (30 accounts, 1 IP)" },
    { id: "dark_ring", title: "Ring with no chargeback" },
    { id: "twin_rings", title: "Twin rings (no shared edge)" },
  ];
  for (const scenario of basicScenarios) {
    const clickedScenario = await clickScenario(scenario.title);
    check(`clicked ${scenario.title}`, clickedScenario === true);
    const view = await waitForScenario(scenario.id, scenario.id === "twin_rings" ? 20000 : 12000);
    check(`${scenario.id} loads a graph with no undeliverable signals`,
      view.nodes.length > 0 && view.stats.undeliverable === 0,
      `${view.nodes.length} nodes`);

    if (scenario.id === "sharded_ring") {
      const nodes = new Map(view.nodes.map((node) => [node.id, node]));
      const allFlagged = view.planted.expected_flagged.length > 0 &&
        view.planted.expected_flagged.every((id) => nodes.get(id)?.above_line);
      check("sharded ring reaches every documented account, device, and card",
        allFlagged, `${view.planted.expected_flagged.filter((id) => nodes.get(id)?.above_line).length}/${view.planted.expected_flagged.length}`);
    }

    if (scenario.id === "shared_tablet") {
      const sourceIds = new Set(view.nodes.filter((node) => node.hard_signals.length > 0).map((node) => node.id));
      const otherNodes = view.nodes.filter((node) => !sourceIds.has(node.id));
      const localized = otherNodes.every((node) => node.confidence < view.display_flag_line);
      check("household signal stays on its source account",
        localized && view.agreement.false_alarms === 1,
        `${view.agreement.false_alarms} false alarm; ${otherNodes.length} other nodes below the line`);
    }

    if (scenario.id === "cafe_wifi") {
      const ips = view.nodes.filter((node) => node.entity_type === "Ip");
      check("café IP remains below the display line",
        ips.length > 0 && ips.every((node) => node.confidence < view.display_flag_line),
        `${ips.filter((node) => node.confidence < view.display_flag_line).length}/${ips.length} IP nodes`);
    }

    if (scenario.id === "dark_ring") {
      check("ring without a hard signal stays below the display line",
        view.nodes.every((node) => node.confidence < view.display_flag_line));
    }

    if (scenario.id === "twin_rings") {
      const swept = await poll(async () => {
        const response = await fetch(BASE + "/api/graph");
        if (!response.ok) throw new Error(`/api/graph -> ${response.status}`);
        const current = await response.json();
        return current.scenario === scenario.id && current.edges.some((edge) => edge.implicit)
          ? current
          : null;
      }, "twin-ring implicit edges from the scheduled sweep", 20000, 250);
      check("twin rings receive implicit edges after the reorganizer sweep",
        swept.edges.some((edge) => edge.implicit),
        `${swept.edges.filter((edge) => edge.implicit).length} implicit edges`);
    }
    await poll(
      () => evaluate(`(document.querySelector(".meta")?.innerText ?? "").includes("scenario ${scenario.id}")`),
      `dashboard to show ${scenario.id}`,
    );
  }

  const clicked = await clickScenario("Model returns garbage");
  check("clicked the malformed-input scenario", clicked === true);

  const reviewSnapshot = await poll(async () => {
    const response = await fetch(BASE + "/api/graph");
    if (!response.ok) throw new Error(`/api/graph -> ${response.status}`);
    const view = await response.json();
    if (view.scenario !== "malformed_input" || !view.planted) return null;
    const affected = view.planted.expected_flagged ?? [];
    const nodes = new Map(view.nodes.map((node) => [node.id, node]));
    return affected.length > 0 && affected.every((id) => nodes.get(id)?.needs_review)
      ? { view, affected }
      : null;
  }, "every affected node to reach NeedsHumanReview", 20000, 250);

  const auditResults = await Promise.all(reviewSnapshot.affected.map(async (id) => {
    const response = await fetch(`${BASE}/api/node/${encodeURIComponent(id)}`);
    if (!response.ok) throw new Error(`/api/node/${id} -> ${response.status}`);
    const result = await response.json();
    const outcomes = result.snapshot.audit
      .filter((entry) => entry.inference !== null)
      .map((entry) => entry.inference.outcome.kind);
    return { id, needsReview: result.snapshot.needs_review, outcomes };
  }));
  const everyAuditReviews = auditResults.every((result) =>
    result.needsReview && result.outcomes.length > 0 && result.outcomes.every((kind) => kind === "NeedsHumanReview"),
  );
  check("all affected nodes have review-only inference audits",
    everyAuditReviews,
    `${auditResults.filter((r) => r.needsReview).length}/${reviewSnapshot.affected.length} review; no scored inference`);

  const malformed = await poll(async () => {
    const state = await evaluate(`(() => {
      const meta = document.querySelector(".meta")?.innerText ?? "";
      const cards = [...document.querySelectorAll(".card")];
      const card = cards.find(c => c.querySelector("h3")?.textContent === "This graph");
      const dts = card ? [...card.querySelectorAll("dt")] : [];
      const find = (label) => {
        const dt = dts.find(d => d.textContent.trim() === label);
        return dt?.nextElementSibling?.textContent?.trim() ?? null;
      };
      return {
        meta: meta.replace(/\\s+/g, " "),
        review: find("needs review"),
        flagged: find("at or above the line"),
        status: document.querySelector(".card .dim.small:last-child")?.textContent ?? "",
        conn: document.querySelector(".conn")?.innerText ?? "",
      };
    })()`);
    return state.meta.includes("scenario malformed_input") &&
      state.meta.includes("model:malformed-fixture") &&
      Number(state.review) === reviewSnapshot.affected.length
      ? state
      : null;
  }, "all malformed reviews to render", 20000, 250);

  check("header switches to the malformed scenario and scorer",
    malformed.meta.includes("scenario malformed_input") &&
      malformed.meta.includes("model:malformed-fixture"),
    malformed.meta);
  check("every affected node is counted as needing review",
    Number(malformed.review) === reviewSnapshot.affected.length,
    `${malformed.review} review / ${malformed.flagged} flagged`);
  check("the stream stays open through the reset", malformed.conn.startsWith("stream open"), malformed.conn);

  const directiveText = "Recall response protocol: lot-17 is an affected lot; quarantine the affected lot before contacting distributors.";
  check("memory document field is available", await fillField("#memory-doc", "dashboard-recall-protocol"));
  check("memory text field is available", await fillField("#memory-text", directiveText));
  const submittedMemory = await evaluate(`(() => {
    const form = document.querySelector(".memory-agent-card > form");
    if (!form) return false;
    form.requestSubmit();
    return true;
  })()`);
  check("submitted the recall protocol from the dashboard", submittedMemory === true);
  await poll(
    () => evaluate(`Boolean(document.querySelector("#knowledge-source")?.value)`),
    "stored memory chunk to become selectable",
  );

  const clickedExtract = await evaluate(`(() => {
    const button = [...document.querySelectorAll(".knowledge-workflow button")]
      .find(item => item.textContent.includes("extract fact and action suggestions"));
    if (!button || button.disabled) return false;
    button.click();
    return true;
  })()`);
  check("clicked deterministic action extraction", clickedExtract === true);
  await poll(
    () => evaluate(`[...document.querySelectorAll(".knowledge-candidate")]
      .some(item => item.textContent.toLowerCase().includes("quarantine"))`),
    "quarantine candidate to render from the stored chunk",
  );
  const offlineFactNote = await poll(
    () => evaluate(`[...document.querySelectorAll(".knowledge-workflow p")]
      .some(item => item.textContent.includes("does not generate structured facts"))`),
    "offline extraction limits to be visible",
  );
  check("dashboard explains the no-model extraction fallback", offlineFactNote === true);
  const usedSuggestion = await evaluate(`(() => {
    const candidate = [...document.querySelectorAll(".knowledge-candidate")]
      .find(item => item.textContent.toLowerCase().includes("quarantine"));
    const button = candidate?.querySelector("button");
    if (!button) return false;
    button.click();
    return true;
  })()`);
  check("selected the grounded quarantine suggestion", usedSuggestion === true);
  const quoteIncludesSubject = await evaluate(`
    document.querySelector("#knowledge-quote")?.value.includes("lot-17") === true`);
  check("suggested quote retains the target identifier", quoteIncludesSubject === true);
  const submittedFact = await evaluate(`(() => {
    const form = document.querySelector(".knowledge-workflow form");
    if (!form) return false;
    form.requestSubmit();
    return true;
  })()`);
  check("submitted the cited action fact", submittedFact === true);
  await poll(
    () => evaluate(`[...document.querySelectorAll(".knowledge-action")]
      .some(item => item.textContent.includes("quarantine") && item.textContent.includes("lot-17"))`),
    "deterministic quarantine proposal to render",
  );
  const approved = await evaluate(`(() => {
    const item = [...document.querySelectorAll(".knowledge-action")]
      .find(node => node.textContent.includes("quarantine") && node.textContent.includes("lot-17"));
    const button = item && [...item.querySelectorAll("button")]
      .find(node => node.textContent.includes("approve proposal"));
    if (!button) return false;
    button.click();
    return true;
  })()`);
  check("approved the local proposal from the dashboard", approved === true);
  const approvedStatus = await poll(
    () => evaluate(`[...document.querySelectorAll(".knowledge-action")]
      .some(item => item.textContent.includes("approved"))`),
    "approved status to render",
  );
  check("approval status appears without external execution", approvedStatus === true);
  const simulated = await evaluate(`(() => {
    const item = [...document.querySelectorAll(".knowledge-action")]
      .find(node => node.textContent.includes("quarantine") && node.textContent.includes("lot-17"));
    const button = item && [...item.querySelectorAll("button")]
      .find(node => node.textContent.includes("simulate approved action"));
    if (!button) return false;
    button.click();
    return true;
  })()`);
  check("ran the approved proposal through the local simulator", simulated === true);
  const simulatedStatus = await poll(
    () => evaluate(`[...document.querySelectorAll(".knowledge-action")]
      .some(item => item.textContent.includes("simulated") && item.textContent.includes("local-simulator/v1"))`),
    "local simulation receipt to render",
  );
  check("simulation receipt is visible and local", simulatedStatus === true);

  const shot = await send("Page.captureScreenshot", { format: "png", captureBeyondViewport: false });
  writeFileSync(SHOT, Buffer.from(shot.data, "base64"));
  console.log(`screenshot: ${SHOT}`);

  const benign = (text) =>
    /favicon|net::ERR_ABORTED|Failed to load resource.*404/i.test(text);
  const realConsole = consoleErrors.filter((t) => !benign(t));
  const realRequests = failedRequests.filter((t) => !/favicon/i.test(t));
  check("no console errors", realConsole.length === 0, realConsole.slice(0, 3).join(" || "));
  check("no failed network requests", realRequests.length === 0, realRequests.slice(0, 3).join(" || "));
} catch (error) {
  failures.push(error.message);
  console.error("ERROR " + error.message);
} finally {
  try {
    ws?.close();
  } catch {}
  browser.kill();
}

if (failures.length) {
  console.error(`\n${failures.length} failure(s)`);
  process.exit(1);
}
console.log("\ndashboard smoke: all checks passed");
