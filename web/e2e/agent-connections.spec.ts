import { createHash } from 'node:crypto';
import { expect, test } from '@playwright/test';
import { signedOut, state } from './api';
import { BASE_URL, PERSON } from './env';
import { linkAfter, logMark } from './mail';

function pkcePair(seed: string) {
  const verifier = `${seed}-0123456789abcdefghijklmnopqrstuvwxyzABCDEFG`;
  const challenge = createHash('sha256')
    .update(verifier)
    .digest('base64')
    .replace(/\+/g, '-')
    .replace(/\//g, '_')
    .replace(/=+$/, '');
  return { verifier, challenge };
}

test('approve an agent connection, use it on /mcp, and revoke it in Settings > Agents', async ({
  page,
  request,
}) => {
  const origin = new URL(BASE_URL).origin;
  const redirectUri = 'http://127.0.0.1:19999/oauth/callback';

  // Register a test OAuth client.
  const regRes = await request.post(`${origin}/oauth/register`, {
    data: {
      client_name: 'E2E AI Client',
      redirect_uris: [redirectUri],
      token_endpoint_auth_method: 'none',
    },
  });
  expect(regRes.status()).toBe(201);
  const reg = (await regRes.json()) as { client_id: string };

  const { verifier, challenge } = pkcePair('e2e-approve');
  const authUrl = new URL('/connect/authorize', origin);
  authUrl.searchParams.set('client_id', reg.client_id);
  authUrl.searchParams.set('redirect_uri', redirectUri);
  authUrl.searchParams.set('response_type', 'code');
  authUrl.searchParams.set('code_challenge', challenge);
  authUrl.searchParams.set('code_challenge_method', 'S256');
  authUrl.searchParams.set('resource', `${origin}/mcp`);
  authUrl.searchParams.set('scope', 'read prepare');
  authUrl.searchParams.set('state', 'e2e-state-1');

  await page.goto(authUrl.toString());

  // Shows registered client name, real redirect host, agent disclaimer, and prepare unchecked.
  await expect(page.getByText('E2E AI Client')).toBeVisible();
  await expect(page.getByText('127.0.0.1:19999').first()).toBeVisible();
  await expect(page.getByText(/never approve, release, mark paid, void or accept/i)).toBeVisible();
  await expect(page.getByRole('checkbox', { name: /Prepare/i })).not.toBeChecked();

  // Intercept the redirect to the fake loopback callback so we can grab the code.
  let capturedUrl = '';
  await page.route(`${redirectUri}*`, async (route) => {
    capturedUrl = route.request().url();
    await route.fulfill({ status: 200, contentType: 'text/plain', body: 'ok' });
  });

  await page.getByRole('button', { name: 'Approve', exact: true }).click();
  await expect.poll(() => capturedUrl).toContain('code=');
  const cb = new URL(capturedUrl);
  expect(cb.searchParams.get('state')).toBe('e2e-state-1');
  const code = cb.searchParams.get('code')!;

  // Exchange the code for an access token.
  const tokRes = await request.post(`${origin}/oauth/token`, {
    form: {
      grant_type: 'authorization_code',
      code,
      redirect_uri: redirectUri,
      code_verifier: verifier,
      client_id: reg.client_id,
      resource: `${origin}/mcp`,
    },
  });
  expect(tokRes.status()).toBe(200);
  const tok = (await tokRes.json()) as { access_token: string; scope: string };
  expect(tok.scope).toBe('read');

  // List tools on /mcp: read tools present, non-read tools absent.
  const mcpRes = await request.post(`${origin}/mcp`, {
    headers: { Authorization: `Bearer ${tok.access_token}` },
    data: { jsonrpc: '2.0', id: 1, method: 'tools/list' },
  });
  expect(mcpRes.status()).toBe(200);
  const mcpBody = (await mcpRes.json()) as { result: { tools: Array<{ name: string }> } };
  const names = mcpBody.result.tools.map((t) => t.name);
  expect(names).toContain('vendor_list');
  expect(names).not.toContain('vendor_create');

  // Open Settings > Agents > Connected agents, see the connection, narrow its toolsets, and revoke it.
  await page.goto(`${origin}/settings/agents`);
  await page.getByRole('tab', { name: 'Connected agents' }).click();
  await expect(page.getByText('E2E AI Client')).toBeVisible();
  await expect(page.getByText('Read only')).toBeVisible();

  await page.getByRole('button', { name: /Edit toolsets for e2e-ai-client/i }).click();
  const dialog = page.getByRole('dialog');
  await dialog.getByRole('checkbox', { name: /Limit listed toolsets/i }).check();
  await dialog.getByRole('checkbox', { name: /Documents & email/i }).uncheck();
  await dialog.getByRole('checkbox', { name: /Vendors & sites/i }).uncheck();
  await dialog.getByRole('button', { name: 'Save', exact: true }).click();
  await expect(page.getByText('Toolsets for e2e-ai-client updated').first()).toBeVisible();

  // Narrowed connection now lists only read tools in the `bills` toolset.
  const narrowedRes = await request.post(`${origin}/mcp`, {
    headers: { Authorization: `Bearer ${tok.access_token}` },
    data: { jsonrpc: '2.0', id: 10, method: 'tools/list' },
  });
  expect(narrowedRes.status()).toBe(200);
  const narrowedBody = (await narrowedRes.json()) as { result: { tools: Array<{ name: string }> } };
  const narrowedNames = narrowedBody.result.tools.map((t) => t.name);
  expect(narrowedNames).toContain('bill_list');
  expect(narrowedNames).not.toContain('vendor_list');
  expect(narrowedNames).not.toContain('bill_create');

  await page.getByRole('button', { name: /Revoke connection for e2e-ai-client/i }).click();
  await page.getByRole('alertdialog').getByRole('button', { name: 'Revoke', exact: true }).click();
  // Wait for the command's own answer: 'Revoked' alone can match text already on the page.
  await expect(page.getByText('Connection for e2e-ai-client revoked').first()).toBeVisible();

  // Token immediately fails on /mcp.
  const afterRevoke = await request.post(`${origin}/mcp`, {
    headers: { Authorization: `Bearer ${tok.access_token}` },
    data: { jsonrpc: '2.0', id: 2, method: 'ping' },
  });
  expect(afterRevoke.status()).toBe(401);
});

test.describe('signed out', () => {
  test.use({ storageState: async ({}, use) => use(signedOut()) });

  test('starts signed out, follows email link, and returns to /connect/authorize', async ({
    page,
    request,
  }) => {
    const { serverLog: log } = state();
    const origin = new URL(BASE_URL).origin;
    const redirectUri = 'http://127.0.0.1:19998/oauth/callback';

    const regRes = await request.post(`${origin}/oauth/register`, {
      data: {
        client_name: 'Signed-Out Client',
        redirect_uris: [redirectUri],
        token_endpoint_auth_method: 'none',
      },
    });
    expect(regRes.status()).toBe(201);
    const reg = (await regRes.json()) as { client_id: string };
    const { challenge } = pkcePair('e2e-signed-out');

    const authUrl = new URL('/connect/authorize', origin);
    authUrl.searchParams.set('client_id', reg.client_id);
    authUrl.searchParams.set('redirect_uri', redirectUri);
    authUrl.searchParams.set('response_type', 'code');
    authUrl.searchParams.set('code_challenge', challenge);
    authUrl.searchParams.set('code_challenge_method', 'S256');
    authUrl.searchParams.set('resource', `${origin}/mcp`);
    authUrl.searchParams.set('state', 'signed-out-state');

    await page.goto(authUrl.toString());
    await expect(page).toHaveURL(/\/sign-in$/);
    await expect(page.getByText(/approve the agent connection/i)).toBeVisible();

    const mark = logMark(log);
    await page.getByLabel('Work email').fill(PERSON.email);
    await page.getByRole('button', { name: 'Email me a link' }).click();
    await expect(page.getByText(`Check ${PERSON.email}`)).toBeVisible();

    const link = await linkAfter(log, mark, 10_000, 'robert@example.com');
    await page.goto(link);

    await expect(page).toHaveURL(/\/connect\/authorize\?/);
    await expect(page.getByText('Signed-Out Client')).toBeVisible();
    await expect(page.getByText('127.0.0.1:19998').first()).toBeVisible();
  });
});
