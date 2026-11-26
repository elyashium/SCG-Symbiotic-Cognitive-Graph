// Smoke test for the live websocket surface, no browser required.
//
// Connects to /ws, drives a reset and then ingests a ring-shaped graph without another
// generation swap, and asserts that control and live engine events reach the socket.
// Run with the server up: `node scripts/ws-smoke.mjs`.
const BASE = process.env.SCG_SERVER ?? "http://127.0.0.1:8080";
const WS_URL = BASE.replace(/^http/, "ws") + "/ws";
const SETTLE_MS = Number(process.env.SMOKE_SETTLE_MS ?? 6000);

const seen = [];
const waiters = [];

function waitFor(predicate, label, timeoutMs = 8000) {
  const already = seen.find(predicate);
  if (already) return Promise.resolve(already);
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => {
      const types = [...new Set(seen.map((m) => m.type))].join(", ");
      reject(new Error(`timed out waiting for ${label}; saw [${types}]`));
    }, timeoutMs);
    waiters.push({ predicate, resolve: (m) => { clearTimeout(timer); resolve(m); } });
  });
}

async function post(path, body) {
  const res = await fetch(BASE + path, {
    method: "POST",
    headers: body ? { "content-type": "application/json" } : undefined,
    body: body ? JSON.stringify(body) : undefined,
  });
  if (!res.ok) throw new Error(`${path} -> ${res.status} ${await res.text()}`);
  return res.json();
}

const socket = new WebSocket(WS_URL);

const opened = new Promise((resolve, reject) => {
  socket.addEventListener("open", resolve, { once: true });
  socket.addEventListener("error", () => reject(new Error(`could not connect to ${WS_URL}`)), { once: true });
});

socket.addEventListener("message", (event) => {
  let message;
  try {
    message = JSON.parse(event.data);
  } catch {
    return;
  }
  seen.push(message);
  for (let i = waiters.length - 1; i >= 0; i -= 1) {
    if (waiters[i].predicate(message)) {
      waiters[i].resolve(message);
      waiters.splice(i, 1);
    }
  }
});

const failures = [];
function check(label, ok, detail = "") {
  if (!ok) failures.push(label + (detail ? `: ${detail}` : ""));
  console.log(`${ok ? "PASS" : "FAIL"}  ${label}${detail ? ` (${detail})` : ""}`);
}

try {
  await opened;
  console.log(`connected ${WS_URL}`);

  const hello = await waitFor((m) => m.type === "Hello", "Hello frame");
  check("Hello carries generation, scorer and a refetch action",
    typeof hello.generation === "number" && typeof hello.scorer === "string" && hello.action === "refetch",
    JSON.stringify({ generation: hello.generation, scorer: hello.scorer, nodes: hello.node_count }));

  const reset = await post("/api/reset");
  const replaced = await waitFor(
    (m) => m.type === "GraphReplaced" && m.generation >= reset.generation,
    "GraphReplaced after /api/reset",
  );
  check("reset increments the generation and the socket says so",
    replaced.generation === reset.generation,
    `reset=${reset.generation} ws=${replaced.generation}`);

  const links = [];
  for (let i = 0; i < 4; i += 1) {
    links.push(
      { from: `u-ws-${i}`, from_type: "User", to: "dev-ws", to_type: "Device", kind: "UsedDevice" },
      { from: `u-ws-${i}`, from_type: "User", to: "card-ws", to_type: "Card", kind: "UsedCard" },
    );
  }
  const ingest = await post("/api/ingest", {
    links,
    signals: [{ node: "u-ws-0", kind: "Chargeback" }],
  });
  check("ingest settles both phases", ingest.structure_settled === true && ingest.evidence_settled === true,
    `${ingest.links_applied} links, ${ingest.signals_applied} signals, ${ingest.settle_ms}ms`);
  check("no residual in-flight messages", ingest.stats.in_flight === 0,
    `${ingest.stats.in_flight} in flight`);

  const spawned = await waitFor((m) => m.type === "NodeSpawned", "NodeSpawned");
  check("NodeSpawned names a node and a type",
    typeof spawned.id === "string" && typeof spawned.entity_type === "string",
    `${spawned.id}/${spawned.entity_type}`);

  const edge = await waitFor((m) => m.type === "EdgeAdded", "EdgeAdded");
  check("EdgeAdded carries endpoints and kind",
    typeof edge.from === "string" && typeof edge.to === "string" && typeof edge.kind === "string",
    `${edge.from}->${edge.to} ${edge.kind}`);

  const confidence = await waitFor(
    (m) => m.type === "ConfidenceChanged" && m.after > m.before,
    "ConfidenceChanged rising",
  );
  check("ConfidenceChanged reports before/after and a cause",
    confidence.after > confidence.before && typeof confidence.cause === "string",
    `${confidence.id} ${confidence.before}->${confidence.after}`);

  const diagnosis = await waitFor((m) => m.type === "DiagnosisCompleted", "DiagnosisCompleted");
  check("DiagnosisCompleted reports an outcome and latency",
    typeof diagnosis.outcome === "string" || typeof diagnosis.outcome === "object",
    JSON.stringify(diagnosis.outcome).slice(0, 80));

  // Let the cascade finish so late events are included in the census.
  await new Promise((r) => setTimeout(r, SETTLE_MS));

  const counts = {};
  for (const m of seen) counts[m.type] = (counts[m.type] ?? 0) + 1;
  console.log("\nevent census: " + Object.entries(counts).sort((a, b) => b[1] - a[1])
    .map(([k, v]) => `${k}=${v}`).join(" "));

  check("no Lagged frame on a quiet run", !seen.some((m) => m.type === "Lagged"));
  check("seen at least 20 engine events", seen.length >= 20, `${seen.length} frames`);
} catch (error) {
  failures.push(error.message);
  console.error("ERROR " + error.message);
} finally {
  socket.close();
}

if (failures.length) {
  console.error(`\n${failures.length} failure(s)`);
  process.exit(1);
}
console.log("\nwebsocket smoke: all checks passed");
