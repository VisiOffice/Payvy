// A remittance email to a vendor: an Admin turns it on with a reply-to,
// sets the vendor's remittance address on its Payment tab, releases a
// bill through the fake bank, and the bill's Activity tab shows the
// remittance as sent once the bank reports the payment sent.
import fs from 'node:fs';
import { expect, test, type Page } from '@playwright/test';
import { agent, bill, state, vendor } from './api';

async function personCommand<T = unknown>(page: Page, command: string, input: object, mode: 'commit' | 'preview' = 'commit'): Promise<T> {
  const body: Record<string, unknown> = { mode, input };
  if (mode === 'preview') {
    const res = await page.request.post(`/api/commands/${command}`, { headers: { 'x-payvy-client': 'web' }, data: body });
    expect(res.ok(), await res.text()).toBeTruthy();
    const token = ((await res.json()) as { confirm_token: string }).confirm_token;
    const res2 = await page.request.post(`/api/commands/${command}`, {
      headers: { 'x-payvy-client': 'web' }, data: { mode: 'commit', input, confirm_token: token },
    });
    expect(res2.ok(), await res2.text()).toBeTruthy();
    return ((await res2.json()) as { result: T }).result;
  }
  const res = await page.request.post(`/api/commands/${command}`, { headers: { 'x-payvy-client': 'web' }, data: body });
  expect(res.ok(), await res.text()).toBeTruthy();
  return ((await res.json()) as { result: T }).result;
}

function logText(from: number): string {
  return fs.readFileSync(state().serverLog, 'latin1').slice(from);
}

test('a vendor is emailed a remittance when the bank reports the payment sent', async ({ page }, info) => {
  test.setTimeout(90_000);
  const name = 'Remittance Vendor';
  const v = await vendor(name);
  await personCommand(page, 'bank.connect', { provider: 'mercury', environment: 'sandbox', token: 'fake-mercury-token', replace: true });
  try {
    const proposal = await agent<{ proposal: { id: string } }>('vendor.propose_payee', {
      vendor_id: v, recipient_id: 'recipient-1', method: 'ach',
    });
    await personCommand(page, 'vendor.accept_payee', { proposal_id: proposal.proposal.id });
    const billId = await bill({ vendor_id: v, invoice_number: 'REM-1', invoice_date: '2026-11-01', amount_cents: 42_500 });

    await page.goto(`/bills/${billId}?tab=activity`);
    const activity = page.getByRole('region', { name: 'Bill activity', exact: true });
    await expect(activity.getByRole('heading', { name: 'Bill history' })).toBeVisible();
    await expect(activity.getByText('Bill entered', { exact: true })).toBeVisible();
    await expect(activity.getByText('No messages yet')).toBeVisible();
    await expect(activity.getByRole('button', { name: 'Refresh' })).toHaveCount(0);
    await page.setViewportSize({ width: 390, height: 844 });
    await activity.screenshot({ path: info.outputPath('activity-empty-mobile.png') });
    await activity.getByText('Email activity', { exact: true }).click();
    await expect(activity.getByRole('button', { name: 'Refresh', exact: true })).toBeVisible();
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
    await page.setViewportSize({ width: 1440, height: 900 });

    // An Admin turns remittances on and sets the reply-to.
    await page.goto('/settings/notifications');
    await page.getByRole('switch', { name: 'Email a vendor when its payment goes out' }).click();
    await page.getByLabel('Reply-to (optional)').fill('ap@example.com');
    await page.getByRole('button', { name: 'Save reply-to' }).click();
    await expect(page.getByRole('region', { name: 'Notifications' }).getByText('Remittance settings saved').first()).toBeVisible();
    const remitSettings = await personCommand<{ settings: { enabled: boolean } }>(page, 'remittance.settings', {});
    expect(remitSettings.settings.enabled).toBe(true);

    // The vendor's remittance address, on its Payment tab.
    await page.goto(`/vendors/${v}?tab=payment`);
    await page.getByLabel('Remittance address').fill('ar@remit.example');
    await page.getByRole('button', { name: 'Set address' }).click();
    await expect(page.getByRole('button', { name: 'Save address' })).toBeVisible();

    // Release the bill; the checkbox is offered and left ticked.
    const mark = fs.statSync(state().serverLog).size;
    await page.goto(`/bills/${billId}`);
    await page.getByRole('button', { name: 'Pay…' }).click();
    const dialog = page.getByRole('dialog');
    await expect(dialog.getByRole('checkbox', { name: `Email a remittance to ${name}` })).toBeChecked();
    await dialog.getByRole('button', { name: /^Release/ }).click();
    await expect(page.getByText('Waiting for approval at Mercury', { exact: true })).toBeVisible();

    // The bank approves and reports it sent; Payvy records that, queues
    // the remittance, and the worker's deliver settles it.
    await fetch(`${state().mercuryUrl}/test/approve`, { method: 'POST' });
    const detail = await agent<{ payments: { id: string }[] }>('bill.get', { bill_id: billId });
    await personCommand(page, 'payment.refresh', { payment_id: detail.payments[0]!.id });
    const rows = await agent<{ remittances: { id: string; status: string }[] }>('remittance.list', { bill_id: billId });
    expect(rows.remittances).toHaveLength(1);
    // The worker ticks every minute and may deliver this first; deliver
    // by hand only while it is still queued, then wait for it to settle.
    if (rows.remittances[0]!.status === 'queued') {
      await personCommand(page, 'remittance.deliver', { remittance_id: rows.remittances[0]!.id }).catch(() => undefined);
    }
    await expect.poll(async () =>
      (await agent<{ remittances: { status: string }[] }>('remittance.list', { bill_id: billId })).remittances[0]?.status,
    ).toMatch(/^(sent|logged)$/);

    // The bill's Activity tab shows it sent, to that address.
    await page.goto(`/bills/${billId}`);
    await page.getByRole('tab', { name: 'Activity' }).click();
    await page.getByText('Email activity', { exact: true }).click();
    await expect(page.getByText('Bank payment')).toBeVisible();
    await expect(page.getByText('Logged only')).toBeVisible(); // the development sender logs mail
    await expect(page.getByText(/ar@remit\.example/)).toBeVisible();

    // And the mail itself is in the server log (the development sender).
    const log = logText(mark);
    expect(log).toContain('Payment from');
    expect(log).toContain('invoice REM-1');
    expect(log).toContain('ar@remit.example');
  } finally {
    await personCommand(page, 'bank.disconnect', { provider: 'mercury' }).catch(() => undefined);
    await personCommand(page, 'remittance.configure', { enabled: false }).catch(() => undefined);
  }
});
