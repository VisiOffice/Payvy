// Outgoing webhooks: an Admin adds one pointing at a fake receiver,
// copies the secret, a bill event is delivered signed, the delivery
// shows in the endpoint history, and a failing receiver is shown.
import { createHmac } from 'node:crypto';
import http from 'node:http';
import type { AddressInfo } from 'node:net';
import { expect, test, type Page } from '@playwright/test';
import { agent, bill, vendor } from './api';
import { API_URL } from './env';

async function personCommand<T = unknown>(page: Page, command: string, input: object): Promise<T> {
  const res = await page.request.post(`/api/commands/${command}`, {
    headers: { 'x-payvy-client': 'web' }, data: { mode: 'commit', input },
  });
  expect(res.ok(), await res.text()).toBeTruthy();
  return ((await res.json()) as { result: T }).result;
}

interface Hit { headers: http.IncomingHttpHeaders; body: string }

test('an admin adds a webhook and a signed delivery names the bill events', async ({ page }) => {
  test.setTimeout(120_000);
  const hits: Hit[] = [];
  let status = 200;
  const receiver = http.createServer((req, res) => {
    let body = '';
    req.on('data', (c) => { body += c; });
    req.on('end', () => {
      hits.push({ headers: req.headers, body });
      res.writeHead(status, { 'content-type': 'text/plain' });
      res.end('RECEIVER-MARKER-E2E');
    });
  });
  await new Promise<void>((resolve) => receiver.listen(0, '127.0.0.1', resolve));
  const port = (receiver.address() as AddressInfo).port;

  try {
    // A vendor and a payee, so a bill can be released and events flow.
    const v = await vendor('Webhook E2E Vendor');
    await personCommand(page, 'bank.connect', { provider: 'mercury', environment: 'sandbox', token: 'fake-mercury-token', replace: true });
    const proposal = await agent<{ proposal: { id: string } }>('vendor.propose_payee', {
      vendor_id: v, recipient_id: 'recipient-1', method: 'ach',
    });
    await personCommand(page, 'vendor.accept_payee', { proposal_id: proposal.proposal.id });

    // Add the webhook in Settings and copy the secret shown once.
    await page.goto('/settings/webhooks');
    await page.getByLabel(/Address/).fill(`http://127.0.0.1:${port}/hook`);
    await page.getByRole('button', { name: 'Add webhook' }).click();
    await expect(page.getByText('Copy this secret now')).toBeVisible();
    const secret = (await page.getByText(/^[0-9a-f]{64}$/).textContent())!.trim();
    await page.getByRole('button', { name: 'Done' }).click();

    // Release a bill; the worker nudges the receiver with its events.
    const billId = await bill({ vendor_id: v, invoice_number: 'WH-1', invoice_date: '2026-11-01', amount_cents: 12_000 });
    const preview = await page.request.post('/api/commands/bill.release', {
      headers: { 'x-payvy-client': 'web' }, data: { mode: 'preview', input: { bill_id: billId } },
    });
    const token = ((await preview.json()) as { confirm_token: string }).confirm_token;
    await page.request.post('/api/commands/bill.release', {
      headers: { 'x-payvy-client': 'web' },
      data: { mode: 'commit', input: { bill_id: billId }, confirm_token: token },
    });

    // The worker may deliver the webhook's own creation first: wait for
    // the delivery that names the release. Tick the worker (debug builds
    // only) instead of waiting for its next pass under load; events are
    // held back a few seconds by the feed's margin, so tick until it lands.
    const kinds = (body: string) => (JSON.parse(body) as { events: { kind: string }[] }).events.map((e) => e.kind);
    const released = () => hits.find((h) => kinds(h.body).includes('bill.released'));
    await expect.poll(async () => {
      await fetch(`${API_URL}/debug/tick-webhooks`, { method: 'POST' });
      return Boolean(released());
    }, { timeout: 30_000, intervals: [500, 1_000, 2_000] }).toBe(true);
    const hit = released()!;
    const sig = String(hit.headers['payvy-signature']);
    const [tPart, v1] = sig.split(',');
    const t = tPart!.split('=')[1];
    const expected = createHmac('sha256', secret).update(`${t}.${hit.body}`).digest('hex');
    expect(v1).toBe(`v1=${expected}`);

    // The delivery shows in the endpoint's history.
    await page.goto('/settings/webhooks');
    await page.getByRole('button', { name: 'Deliveries' }).click();
    await expect(page.getByText(/delivered/).first()).toBeVisible();

    // A failing receiver shows in the history after a test send.
    status = 500;
    await page.getByRole('button', { name: 'Send test' }).click();
    await expect(page.getByText(/failed/).first()).toBeVisible();
  } finally {
    receiver.close();
    await personCommand(page, 'bank.disconnect', { provider: 'mercury' }).catch(() => undefined);
  }
});
