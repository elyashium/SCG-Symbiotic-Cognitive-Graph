// Import each mapped domain fixture through the public HTTP ingest path.
// Usage: node scripts/domain-scenario-smoke.mjs
// The server must be running; set SCG_BASE_URL to use a different address.
import { readFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const base = (process.env.SCG_BASE_URL ?? "http://127.0.0.1:8080").replace(/\/$/, "");
const root = resolve(dirname(fileURLToPath(import.meta.url)), "../examples/scenarios/domains");
const files = [
  "healthcare-outbreak.json",
  "cyber-lateral-movement.json",
  "supply-chain-recall.json",
];

for (const file of files) {
  const fixture = JSON.parse(readFileSync(resolve(root, file), "utf8"));
  const reset = await fetch(`${base}/api/reset`, { method: "POST" });
  if (!reset.ok) throw new Error(`${file}: reset failed (${reset.status})`);

  const response = await fetch(`${base}/api/ingest`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(fixture.ingest),
  });
  const result = await response.json();
  const passed = response.ok
    && result.links_rejected === 0
    && result.signals_undeliverable === 0
    && result.links_applied === fixture.ingest.links.length
    && result.signals_applied === fixture.ingest.signals.length
    && result.structure_settled === true
    && result.evidence_settled === true;
  console.log(`${passed ? "PASS" : "FAIL"} ${fixture.domain}: ${result.links_applied}/${fixture.ingest.links.length} links, ${result.signals_applied}/${fixture.ingest.signals.length} signals, ${result.settle_ms}ms`);
  if (!passed) throw new Error(`${file}: ${JSON.stringify(result)}`);
}
