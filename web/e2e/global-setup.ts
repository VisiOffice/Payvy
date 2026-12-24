// Starts a real Payvy for the run: a fresh database, the docker compose S3
// store, a fake model for extraction, and the built web app. Signs one
// person in through an emailed link. Returns the teardown.
import { execFileSync, spawn } from 'node:child_process';
import { createHash, createHmac, randomBytes, randomUUID } from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import pg from 'pg';
import { startFakeBank } from './fake-bank';
import { startFakeModel } from './fake-model';
import { OIDC_CLIENT_ID, OIDC_CLIENT_SECRET, startFakeOidc } from './fake-oidc';
import { linkAfter, logMark } from './mail';
import {
  ADMIN_URL,
  APP_URL,
  API_URL,
  BASE_URL,
  EDGE_PORT,
  MODEL_PORT,
  BANK_PORT,
  OIDC_PORT,
  PERSON,
  SSO_PERSON,
  PORT,
  ROOT,
  S3,
  SIGNED_IN,
  STATE_DIR,
  TEST_CLOCK,
  STATE_FILE,
  skippedFirstRun,
  type State,
} from './env';

const BIN = path.join(ROOT, 'target/debug/payvy');
const WEB = path.join(ROOT, 'web/dist');

/** The Cloudflare Worker in local workerd, as a separate `wrangler dev` process. */
async function startEdge(port: number) {
  const log = path.join(STATE_DIR, 'edge.log');
  const out = fs.openSync(log, 'w');
  const edge = spawn(
    path.join(ROOT, 'web/node_modules/.bin/wrangler'),
    [
      'dev', 'worker/index.ts',
      '--config', 'wrangler.jsonc', '--env', 'local',
      '--ip', '127.0.0.1', '--port', String(port), '--inspector-port', String(port + 1),
      '--var', `API_ORIGIN:${API_URL}`,
      '--persist-to', path.join(STATE_DIR, 'wrangler'),
      '--show-interactive-dev-session=false', '--live-reload=false', '--log-level', 'warn',
    ],
    {
      cwd: path.join(ROOT, 'web'),
      env: { ...process.env, WRANGLER_SEND_METRICS: 'false', CI: 'true' },
      stdio: ['ignore', out, out],
    },
  );
  const until = Date.now() + 60_000;
  for (;;) {
    if (edge.exitCode !== null) {
      throw new Error(`wrangler dev exited (${edge.exitCode}):\n${fs.readFileSync(log, 'utf8')}`);
    }
    try {
      if ((await fetch(`http://127.0.0.1:${port}/`)).ok) return edge;
    } catch {
      // not listening yet
    }
    if (Date.now() > until) {
      edge.kill('SIGTERM');
      throw new Error(`wrangler dev did not start:\n${fs.readFileSync(log, 'utf8')}`);
    }
    await new Promise((r) => setTimeout(r, 250));
  }
}

async function waitForHealth(server: ReturnType<typeof spawn>, log: string) {
  const until = Date.now() + 30_000;
  for (;;) {
    if (server.exitCode !== null) {
      throw new Error(`payvy serve exited (${server.exitCode}):\n${fs.readFileSync(log, 'utf8')}`);
    }
    try {
      if ((await fetch(`${API_URL}/health`)).ok) return;
    } catch {
      // not listening yet
    }
    if (Date.now() > until) throw new Error(`payvy serve didn't come up:\n${fs.readFileSync(log, 'utf8')}`);
    await new Promise((r) => setTimeout(r, 200));
  }
}

const hmac = (key: Buffer | string, data: string) => createHmac('sha256', key).update(data).digest();

/** One signed S3 request, just enough to empty and drop the run's bucket. */
async function s3(method: string, pathAndQuery: string, body = ''): Promise<{ status: number; text: string }> {
  const url = new URL(S3.endpoint + pathAndQuery);
  const now = new Date();
  const amzDate = now.toISOString().replace(/[-:]/g, '').replace(/\.\d{3}/, '');
  const date = amzDate.slice(0, 8);
  const payloadHash = createHash('sha256').update(body).digest('hex');
  const headers: Record<string, string> = {
    host: url.host,
    'x-amz-content-sha256': payloadHash,
    'x-amz-date': amzDate,
  };
  const names = Object.keys(headers).sort();
  const canonical = names.map((n) => `${n}:${headers[n]}`).join('\n') + '\n';
  const signed = names.join(';');
  const scope = `${date}/us-east-1/s3/aws4_request`;
  const toSign = ['AWS4-HMAC-SHA256', amzDate, scope,
    createHash('sha256').update([method, url.pathname, url.search.slice(1), canonical, signed, payloadHash].join('\n')).digest('hex')].join('\n');
  let key: Buffer | string = `AWS4${S3.secretKey}`;
  for (const part of [date, 'us-east-1', 's3', 'aws4_request']) key = hmac(key, part);
  headers.authorization = `AWS4-HMAC-SHA256 Credential=${S3.accessKey}/${scope}, SignedHeaders=${signed}, Signature=${hmac(key, toSign).toString('hex')}`;
  const res = await fetch(url, { method, headers, body: body || undefined });
  return { status: res.status, text: await res.text() };
}

/** Empty this run's bucket and delete it, so a lane leaves nothing behind. */
async function dropBucket() {
  if (process.env.PAYVY_E2E_BANK_ONLY === 'true') return;
  try {
    const listed = await s3('GET', `/${S3.bucket}?list-type=2`);
    const keys = [...listed.text.matchAll(/<Key>([^<]+)<\/Key>/g)].map((m) => m[1]!);
    for (const k of keys) await s3('DELETE', `/${S3.bucket}/${k}`);
    await s3('DELETE', `/${S3.bucket}`);
  } catch {
    // Teardown best effort: the next run's create would fail loudly anyway.
  }
}

export default async function globalSetup() {
  for (const [what, p, hint] of [
    ['the server', BIN, 'cargo build -p payvy-server'],
    ['the web app', path.join(WEB, 'index.html'), 'pnpm --dir web build'],
  ] as const) {
    if (!fs.existsSync(p)) throw new Error(`${what} isn't built (${p}); run ${hint}, or use pnpm e2e`);
  }
  fs.rmSync(STATE_DIR, { recursive: true, force: true });
  fs.mkdirSync(STATE_DIR, { recursive: true });

  // A database of its own, dropped at the end. The name is generated, so
  // formatting it into SQL is safe.
  const db = `payvy_e2e_${randomUUID().replaceAll('-', '')}`;
  const admin = new pg.Client({ connectionString: ADMIN_URL });
  await admin.connect();
  await admin.query(`CREATE DATABASE ${db} OWNER payvy`);
  await admin.end();

  const model = await startFakeModel(MODEL_PORT);
  const bank = await startFakeBank(BANK_PORT);
  const oidc = await startFakeOidc(OIDC_PORT);
  const oidcUrl = `http://127.0.0.1:${OIDC_PORT}`;

  // Only what this run needs: nothing from the developer's shell that could
  // point it at a real bank, mailer or model.
  const env: NodeJS.ProcessEnv = {
    PATH: process.env.PATH,
    HOME: process.env.HOME,
    RUST_LOG: 'info',
    NO_COLOR: '1',
    DATABASE_URL: `${APP_URL}/${db}`,
    PAYVY_BIND: `127.0.0.1:${PORT}`,
    PAYVY_API_KEY: randomBytes(24).toString('hex'),
    PAYVY_PUBLIC_URL: BASE_URL,
    PAYVY_E2E_CLOCK_FILE: TEST_CLOCK,
    PAYVY_WEB_DIR: WEB,
    PAYVY_S3_ENDPOINT: S3.endpoint,
    PAYVY_S3_BUCKET: S3.bucket,
    PAYVY_S3_REGION: 'us-east-1',
    PAYVY_S3_ACCESS_KEY: S3.accessKey,
    PAYVY_S3_SECRET_KEY: S3.secretKey,
    PAYVY_S3_CREATE_BUCKET: 'true',
    PAYVY_EXTRACT_AUTO: 'false',
    PAYVY_EXTRACT_PROVIDER: 'openai-compatible',
    PAYVY_EXTRACT_MODEL: 'fake',
    PAYVY_EXTRACT_BASE_URL: `http://127.0.0.1:${MODEL_PORT}`,
    PAYVY_EXTRACT_API_KEY: 'fake',
    PAYVY_SECRETS_KEY: randomBytes(32).toString('hex'),
    PAYVY_NACHA_KEY: randomBytes(32).toString('hex'),
    PAYVY_INBOUND_DOMAIN: 'in.payvy.test',
    PAYVY_INBOUND_SECRET: randomBytes(32).toString('hex'),
    PAYVY_MERCURY_SANDBOX_URL: `http://127.0.0.1:${BANK_PORT}/mercury`,
    PAYVY_AIRWALLEX_SANDBOX_URL: `http://127.0.0.1:${BANK_PORT}/airwallex`,
    PAYVY_RHO_SANDBOX_URL: `http://127.0.0.1:${BANK_PORT}/rho`,
    PAYVY_SSO_TEST_DNS_URL: oidcUrl,
    PAYVY_SUITE_ISSUER: oidcUrl,
    PAYVY_SUITE_CLIENT_ID: OIDC_CLIENT_ID,
    PAYVY_SUITE_CLIENT_SECRET: OIDC_CLIENT_SECRET,
    PAYVY_DIRECTORY_URL: oidcUrl,
    PAYVY_MEMBERSHIP_WEBHOOK_SECRET: 'e2e-membership-webhook-secret-0123456789',
    // A documentation address (RFC 5737): Settings > Bank shows it for Mercury's allowlist.
    PAYVY_OUTBOUND_IP: '203.0.113.7',
    PAYVY_RAMP_CLIENT_ID: 'fake-client',
    PAYVY_RAMP_CLIENT_SECRET: 'fake-secret',
    PAYVY_RAMP_REDIRECT_URI: `${BASE_URL}/settings/bank`,
    PAYVY_RAMP_ENVIRONMENT: 'sandbox',
    PAYVY_RAMP_SANDBOX_URL: `http://127.0.0.1:${BANK_PORT}`,

  };
  // The bank-only run needs no document store. Full suites still use real S3.
  if (process.env.PAYVY_E2E_BANK_ONLY === 'true') {
    for (const key of Object.keys(env)) if (key.startsWith('PAYVY_S3_')) delete env[key];
  }
  const serverLog = path.join(STATE_DIR, 'server.log');
  const out = fs.openSync(serverLog, 'w');
  const server = spawn(BIN, ['serve'], { env, stdio: ['ignore', out, out] });
  await waitForHealth(server, serverLog);

  // Exercise the same asset routing and streaming proxy as Cloudflare, against
  // this run's isolated Rust server. No production API or bank is contacted.
  // `wrangler dev` runs as its own process: loaded into Playwright's process,
  // wrangler 4.40 crashed the whole run whenever the Worker logged an error
  // (miniflare's source mapping reads require.cache, which is undefined there).
  const edge = EDGE_PORT ? await startEdge(EDGE_PORT) : null;

  const cli = (...args: string[]) => execFileSync(BIN, args, { env, encoding: 'utf8', stdio: 'pipe' });
  cli('person', 'add', '--email', PERSON.email, '--name', PERSON.name);
  const agentKey = /pv_[0-9a-f]+/.exec(cli('key', 'create', '--kind', 'agent', '--actor', 'claude-ap'))?.[0];
  if (!agentKey) throw new Error('payvy key create printed no key');
  const ssoOrg = JSON.parse(
    cli('org', 'create', '--name', 'SSO Corp', '--admin-email', SSO_PERSON.email, '--admin-name', SSO_PERSON.name, '--admin-actor', SSO_PERSON.actor),
  ) as { organization: { id: string } };
  const ssoOrgId = ssoOrg.organization.id;

  // Sign in the way a person does, and keep the cookie for the tests.
  const mark = logMark(serverLog);
  await fetch(`${BASE_URL}/auth/link`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ email: PERSON.email }),
  });
  const token = (await linkAfter(serverLog, mark)).split('#token=')[1];
  const res = await fetch(`${BASE_URL}/auth/session`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ token }),
  });
  const cookie = /payvy_session=([0-9a-f]+)/.exec(res.headers.get('set-cookie') ?? '')?.[1];
  if (!res.ok || !cookie) throw new Error(`signing in failed: ${res.status} ${await res.text()}`);
  const orgId = ((await res.json()) as { organization: { id: string } }).organization.id;
  fs.writeFileSync(
    SIGNED_IN,
    JSON.stringify({
      cookies: [
        {
          name: 'payvy_session',
          value: cookie,
          domain: '127.0.0.1',
          path: '/',
          expires: -1,
          httpOnly: true,
          secure: false,
          sameSite: 'Lax',
        },
      ],
      // The run's company is new, so `/` would open the first-run checklist
      // (first-run.spec.ts covers that). These tests are about the rest of
      // the app: their browser has already skipped it.
      origins: [skippedFirstRun(orgId)],
    }),
  );
  fs.writeFileSync(STATE_FILE, JSON.stringify({ agentKey, orgId, ssoOrgId, oidcUrl, serverLog, mercuryUrl: `http://127.0.0.1:${BANK_PORT}/mercury`, airwallexUrl: `http://127.0.0.1:${BANK_PORT}/airwallex` } satisfies State));

  return async () => {
    if (edge && edge.exitCode === null) {
      edge.kill('SIGTERM');
      await new Promise((r) => edge.once('exit', r));
    }
    server.kill('SIGTERM');
    await new Promise((r) => server.once('exit', r));
    model.close();
    bank.close();
    oidc.close();
    const admin = new pg.Client({ connectionString: ADMIN_URL });
    await admin.connect();
    await admin.query(`DROP DATABASE IF EXISTS ${db} WITH (FORCE)`);
    await admin.end();
    await dropBucket();
  };
}
