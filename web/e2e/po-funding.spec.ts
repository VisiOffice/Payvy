// Customer funding on a PO: a vendor requires it, a matched bill shows
// the banner naming the PO, a person records the customer's payment on
// the PO page, the bill can be released, and withdrawing the funding
// before release brings the banner back.
import { expect, test, type Page } from '@playwright/test';
import { bill, vendor } from './api';

async function personCommand<T = unknown>(page: Page, command: string, input: object, mode: 'commit' | 'preview' = 'commit'): Promise<T> {
  if (mode === 'preview') {
    const prev = await page.request.post(`/api/commands/${command}`, {
      headers: { 'x-payvy-client': 'web' },
      data: { mode: 'preview', input },
    });
    expect(prev.ok(), await prev.text()).toBeTruthy();
    const { confirm_token } = (await prev.json()) as { confirm_token: string };
    const res = await page.request.post(`/api/commands/${command}`, {
      headers: { 'x-payvy-client': 'web' },
      data: { mode: 'commit', input, confirm_token },
    });
    expect(res.ok(), await res.text()).toBeTruthy();
    return ((await res.json()) as { result: T }).result;
  }
  const res = await page.request.post(`/api/commands/${command}`, {
    headers: { 'x-payvy-client': 'web' },
    data: { mode: 'commit', input },
  });
  expect(res.ok(), await res.text()).toBeTruthy();
  return ((await res.json()) as { result: T }).result;
}

test('customer funding on a PO gates a bill until a person records it', async ({ page }) => {
  test.setTimeout(90_000);
  const before = await personCommand<{ enabled: boolean }>(page, 'po.settings', {});
  if (!before.enabled) await personCommand(page, 'po.configure', { enabled: true });
  const vendorId = await vendor('Funded E2E Vendor');
  const proposed = await personCommand<{ proposal_id: string }>(page, 'workflow.propose', {
    vendor_id: vendorId,
    workflow: { steps: [{ id: 'pay', type: 'pay', release: 'manual' }] },
    reason: 'Manual release for funding test',
  });
  await personCommand(page, 'workflow.accept', { proposal_id: proposed.proposal_id });
  await personCommand(page, 'po.set_vendor_settings', {
    vendor_id: vendorId, require_po: true, require_funding: true,
  });

  // A PO created and activated here, and a bill matched to it.
  const meRes = await page.request.get('/auth/session', { headers: { 'x-payvy-client': 'web' } });
  const ownerActor = ((await meRes.json()) as { person: { actor: string } }).person.actor;
  const po = await personCommand<{ id: string }>(page, 'po.create', {
    vendor_id: vendorId, po_number: 'PO-FUND-1', authorized_cents: 100_000, owner: ownerActor,
  });
  await personCommand(page, 'po.activate', { po_id: po.id });
  const billId = await bill({
    vendor_id: vendorId, invoice_number: 'FUND-1', invoice_date: '2026-11-01', amount_cents: 40_000,
  });
  await personCommand(page, 'po.match_apply', {
    bill_id: billId, allocations: [{ po_id: po.id, amount_cents: 40_000 }],
  }, 'preview');

  // The bill's Purchase orders tab names the unfunded PO.
  await page.goto(`/bills/${billId}?tab=purchase-orders`);
  await expect(page.getByText(/PO PO-FUND-1 is not funded/)).toBeVisible();
  await expect(page.getByText('Customer funding is recorded on the purchase order')).toBeVisible();

  // A person records the customer's payment on the PO page.
  await page.goto('/purchase-orders');
  await page.getByRole('button', { name: 'PO-FUND-1' }).click();
  await expect(page.getByText('Not funded', { exact: true })).toBeVisible();
  await page.getByRole('button', { name: 'Record customer payment…' }).click();
  const dialog = page.getByRole('dialog');
  await dialog.getByLabel(/Payment id/).fill('cust-pay-1');
  await dialog.getByLabel(/Received/).fill('400');
  await dialog.getByRole('button', { name: 'Record payment' }).click();
  await expect(page.getByText('Funded', { exact: true }).first()).toBeVisible();
  await expect(page.getByText('Paid in full')).toBeVisible();

  // The bill can now be released.
  await page.goto(`/bills/${billId}?tab=purchase-orders`);
  await expect(page.getByText('Funded', { exact: true }).first()).toBeVisible();
  await page.getByRole('button', { name: 'Pay…' }).click();
  await page.getByRole('dialog').getByRole('button', { name: /^Release/ }).click();
  await expect(page.getByText('To be marked paid', { exact: true })).toBeVisible();

  // Reset for the withdrawal half: a second bill, funded, then withdrawn
  // before release brings the banner back.
  const bill2 = await bill({
    vendor_id: vendorId, invoice_number: 'FUND-2', invoice_date: '2026-11-02', amount_cents: 10_000,
  });
  await personCommand(page, 'po.match_apply', {
    bill_id: bill2, allocations: [{ po_id: po.id, amount_cents: 10_000 }],
  }, 'preview');
  await page.goto('/purchase-orders');
  await page.getByRole('button', { name: 'PO-FUND-1' }).click();
  await page.getByRole('button', { name: 'Withdraw…' }).click();
  await page.getByRole('dialog').getByLabel('Why').fill('Customer payment was refunded');
  await page.getByRole('dialog').getByRole('button', { name: 'Withdraw' }).click();
  await expect(page.getByText('Withdrawn', { exact: true })).toBeVisible();

  await page.goto(`/bills/${bill2}?tab=purchase-orders`);
  await expect(page.getByText(/PO PO-FUND-1 is not funded/)).toBeVisible();

  // Leave the shared company as this test found it.
  if (!before.enabled) await personCommand(page, 'po.configure', { enabled: false });
});
