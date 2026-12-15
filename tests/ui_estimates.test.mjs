// Exercise the actual inline estimator, without the dashboard DOM or a local ledger.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { runInNewContext } from "node:vm";

const html = readFileSync(new URL("../src/ui.html", import.meta.url), "utf8");
function section(from, to) {
  const start = html.indexOf(from);
  const end = html.indexOf(to, start);
  assert.ok(start >= 0 && end > start);
  return html.slice(start, end);
}
const estimate = runInNewContext([
  section("let PRESETS =", "function applySavingsConfig("),
  section("function normalizePresetId(", "function inferHostPreset("),
  section("function activeRate(", "function applyTheme("),
  "const lsGet = (_, fallback) => fallback, tr = k => k;",
  "let st; (totals, state) => { st = {...DEFAULTS, ...state}; return calcEstimates(totals); }",
].join("\n"));

const close = (actual, expected) => assert.ok(Math.abs(actual - expected) < 1e-9);

test("custom and empty manual estimates do not imply client mapping", () => {
  const totals = { shell_trimmed_b: 3300 };
  const manual = { presetExplicit: true };
  const custom = estimate(totals, { ...manual, preset: "custom", customRate: 2 });
  assert.equal(custom.mappedShare, 0);
  assert.equal(custom.tokens, 1000);
  close(custom.moneyUsd, 0.002);
  close(custom.lowUsd, custom.highUsd);
  assert.equal(estimate(totals, manual).mappedShare, 1);
  const zero = estimate({}, manual);
  assert.equal(zero.mappedShare, 0);
  assert.equal(zero.tokens, 0);
  assert.equal(zero.moneyUsd, 0);
});

test("the CLI and desktop mixed-rate fixture gives the same live Web estimate", () => {
  const by_client = [
    { id: "claude-code", preset_id: "claude", shell_trimmed_b: 3300, web_trimmed_b: 4200 },
    { id: "antigravity", preset_id: "gemini", shell_trimmed_b: 3300, turns_avoided: 1 },
    { id: "cursor", shell_trimmed_b: 3300 },
  ];
  const mixed = estimate({
    shell_trimmed_b: 9900, web_trimmed_b: 4200, turns_avoided: 1, builtin_jobs: 1,
  }, { snap: { by_client } });
  assert.equal(mixed.tokens, 14000);
  close(mixed.mappedShare, 13 / 14);
  close(mixed.rate, 1.5);
  close(mixed.moneyUsd, 0.021);
  close(mixed.lowUsd, 0.021);
  close(mixed.highUsd, 0.02275);
  close(mixed.timeSec, 2.8);
});
