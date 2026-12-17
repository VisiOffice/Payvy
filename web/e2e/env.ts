// Where the end-to-end run lives. Ports differ from development (7430) so a
// dev server can keep running.
import path from 'node:path';

export const ROOT = path.resolve(import.meta.dirname, '../..');
/**
 * Which parallel lane this invocation belongs to (scripts/e2e-parallel.mjs
 * sets it; a plain `playwright test` run has none and keeps the
 * historical single-lane layout). A lane has its own state directory,
 * ports, database, bucket and server log, so lanes never see each other.
 */
export const LANE = process.env.PAYVY_E2E_LANE ?? null;
export const STATE_DIR = path.join(import.meta.dirname, LANE ? `.state-${LANE}` : '.state');
export const TEST_CLOCK = path.join(STATE_DIR, 'clock.txt');
/** The signed-in browser state global setup saves. */
export const SIGNED_IN = path.join(STATE_DIR, 'signed-in.json');
/** What global setup made, for the tests: see State. */
export const STATE_FILE = path.join(STATE_DIR, 'state.json');

export const PORT = Number(process.env.PAYVY_E2E_PORT ?? 7431);
export const MODEL_PORT = Number(process.env.PAYVY_E2E_MODEL_PORT ?? 7432);
export const BANK_PORT = Number(process.env.PAYVY_E2E_BANK_PORT ?? 7433);
// 7434 and 7435 are used by wrangler dev (PAYVY_E2E_EDGE_PORT + inspector) in CI.
export const OIDC_PORT = Number(process.env.PAYVY_E2E_OIDC_PORT ?? 7436);
export const EDGE_PORT = process.env.PAYVY_E2E_EDGE_PORT ? Number(process.env.PAYVY_E2E_EDGE_PORT) : null;
export const API_URL = `http://127.0.0.1:${PORT}`;
export const BASE_URL = `http://127.0.0.1:${EDGE_PORT ?? PORT}`;

// The docker compose stores (see .env.example).
export const ADMIN_URL = process.env.PAYVY_TEST_ADMIN_URL ?? 'postgres://postgres:postgres@127.0.0.1:5446/postgres';
export const APP_URL = process.env.PAYVY_TEST_APP_URL ?? 'postgres://payvy:payvy@127.0.0.1:5446';
export const S3 = {
  endpoint: process.env.PAYVY_TEST_S3_ENDPOINT ?? 'http://127.0.0.1:8336',
  accessKey: process.env.PAYVY_TEST_S3_ACCESS_KEY ?? 'payvy-dev',
  secretKey: process.env.PAYVY_TEST_S3_SECRET_KEY ?? 'payvy-dev-secret',
  bucket: LANE ? `payvy-e2e-${LANE}` : 'payvy-e2e',
};

export const PERSON = { email: 'robert@example.com', name: 'Robert', actor: 'robert' };
export const SSO_PERSON = { email: 'sso-admin@sso-corp.test', name: 'SSO Admin', actor: 'sso-admin' };

export interface State {
  /** An agent key (claude-ap) for setting up data the way an agent would. */
  agentKey: string;
  mercuryUrl: string;
  airwallexUrl: string;
  /** The fake OIDC provider + DNS TXT stub URL for `sso.spec.ts`. */
  oidcUrl: string;
  /** Dedicated second company used by `sso.spec.ts` so requiring SSO never
   *  invalidates the shared `SIGNED_IN` link cookie for other specs. */
  ssoOrgId: string;
  /** The run's one company. */
  orgId: string;
  serverLog: string;
}

/** Browser storage in which the first-run checklist was skipped for this
 *  company ("Skip for now"), so `/` opens Waiting on you. */
export const skippedFirstRun = (orgId: string) => ({
  origin: BASE_URL,
  localStorage: [{ name: `payvy:start-skipped:${orgId}`, value: '1' }],
});
