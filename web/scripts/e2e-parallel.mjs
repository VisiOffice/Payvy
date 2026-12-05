#!/usr/bin/env node
// Runs the browser suite in parallel lanes. Each lane is a complete,
// isolated Playwright invocation (its own server, database, bucket,
// fake bank, fake model and server log — see web/e2e/env.ts), sharded
// with Playwright's --shard, so a test never sees another lane's data.
// This replaces one 7-minute serial run with N lanes in the same job,
// keeping the job (and its required check) a single name.
import { spawn } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const webDir = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
// Three lanes by default: each lane is a server, a browser and its
// workers, and four lanes measurably stall the servers they test on a
// loaded machine (30s API timeouts in the evidence runs). E2E_LANES
// overrides where the machine has room.
const lanes = Math.max(1, Number(process.env.E2E_LANES ?? process.env.PLAYWRIGHT_LANES ?? 3));
const args = process.argv.slice(2);
const playwrightBin = path.join(webDir, 'node_modules', '.bin', 'playwright');

function runLane(i) {
  return new Promise((resolve) => {
    const port = 17431 + i * 10;
    const env = {
      ...process.env,
      PAYVY_E2E_LANE: String(i),
      PAYVY_E2E_PORT: String(port),
      PAYVY_E2E_MODEL_PORT: String(port + 1),
      PAYVY_E2E_BANK_PORT: String(port + 2),
      // The fake OIDC provider (sso.spec.ts) binds a port per lane too.
      PAYVY_E2E_OIDC_PORT: String(port + 3),
      // Only lane 0 runs the Cloudflare edge (edge.spec.ts skips elsewhere).
      ...(i === 0 && process.env.PAYVY_E2E_EDGE_PORT
        ? { PAYVY_E2E_EDGE_PORT: process.env.PAYVY_E2E_EDGE_PORT }
        : { PAYVY_E2E_EDGE_PORT: '' }),
      PLAYWRIGHT_HTML_OUTPUT_DIR: path.join(webDir, `playwright-report-${i}`),
    };
    if (!process.env.PAYVY_E2E_EDGE_PORT) delete env.PAYVY_E2E_EDGE_PORT;
    const child = spawn(playwrightBin, ['test', `--shard=${i + 1}/${lanes}`, ...args], {
      cwd: webDir,
      env,
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    const outFile = path.join(webDir, 'e2e', `.lane-${i}.log`);
    const out = fs.createWriteStream(outFile);
    child.stdout.pipe(out);
    child.stderr.pipe(out);
    child.stdout.pipe(process.stdout, { end: false });
    child.on('exit', (code) => {
      // Keep this lane's server log beside its test log for diagnosis.
      try {
        fs.copyFileSync(
          path.join(webDir, 'e2e', `.state-${i}`, 'server.log'),
          path.join(webDir, 'e2e', `.lane-${i}-server.log`),
        );
      } catch { /* bank-only lanes may not have one */ }
      resolve({ lane: i, code: code ?? 1, outFile });
    });
  });
}

const started = Date.now();
const results = await Promise.all(Array.from({ length: lanes }, (_, i) => runLane(i)));
let failed = 0;
for (const r of results) {
  const text = fs.readFileSync(r.outFile, 'utf8');
  const summary = text.split('\n').filter((l) => /passed|failed|skipped|flaky/.test(l)).slice(-3).join(' · ');
  console.log(`lane ${r.lane}: exit ${r.code} — ${summary || 'see ' + r.outFile}`);
  if (r.code !== 0) failed = 1;
}
console.log(`e2e lanes: ${lanes} in ${Math.round((Date.now() - started) / 1000)}s on ${os.cpus().length} cpus`);
process.exit(failed);
