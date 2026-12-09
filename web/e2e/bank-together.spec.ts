// Paying several bills to one vendor as one payment: select bills on
// All bills, release as one payment (the default) and see one payment
// at the fake bank for the total; then the same selection with
// Separate payments chosen sends one per bill.
import { expect, test, type Page } from '@playwright/test';
import { agent, bill, state, vendor } from './api';

async function personCommand<T = unknown>(page: Page, command: string, input: object): Promise<T> {
  const res = await page.request.post(`/api/commands/${command}`, {
    headers: { 'x-payvy-client': 'web' }, data: { mode: 'commit', input },
  });
  expect(res.ok(), await res.text()).toBeTruthy();
  return ((await res.json()) as { result: T }).result;
}

function selectBox(page: Page, invoice: string) {
  return page.getByRole('checkbox', { name: new RegExp(`invoice ${invoice}$`) });
}

async function transfers(): Promise<{ amount: number }[]> {
  return (await (await fetch(`${state().mercuryUrl}/test/posts`)).json()).transfers;
}

test('two bills pay together as one payment, or separately when chosen', async ({ page }) => {
  test.setTimeout(90_000);
  const name = 'Together Vendor';
  const v = await vendor(name);
  await personCommand(page, 'bank.connect', { provider: 'mercury', environment: 'sandbox', token: 'fake-mercury-token', replace: true });
  try {
    const proposal = await agent<{ proposal: { id: string } }>('vendor.propose_payee', {
      vendor_id: v, recipient_id: 'recipient-1', method: 'ach',
    });
    await personCommand(page, 'vendor.accept_payee', { proposal_id: proposal.proposal.id });

    const b1 = await bill({ vendor_id: v, invoice_number: 'TG-1', invoice_date: '2026-11-01', amount_cents: 10_000 });
    const b2 = await bill({ vendor_id: v, invoice_number: 'TG-2', invoice_date: '2026-11-01', amount_cents: 20_000 });
    await agent('credit.create', {
      vendor_id: v, credit_number: 'TG-C1', credit_date: '2026-11-01', amount_cents: 500,
    });
    const before = (await transfers()).length;

    // One payment (the default).
    await page.goto('/bills');
    await page.getByLabel('Search bills').fill(name);
    await selectBox(page, 'TG-1').check();
    await selectBox(page, 'TG-2').check();
    await page.getByRole('button', { name: 'Release…' }).click();
    const dialog = page.getByRole('dialog');
    await expect(dialog.getByRole('combobox', { name: /Payment for Together Vendor/ })).toContainText('One payment of $300.00');
    await expect(dialog.getByText('This vendor has $5.00 in unused credit')).toBeVisible();
    await expect(dialog.getByText('TG-C1', { exact: true })).toBeVisible();
    await expect(dialog.getByRole('link', { name: 'Apply credit to TG-1' })).toHaveAttribute('href', `/bills/${b1}?applyCredit=1`);
    const invoices = dialog.getByRole('table', { name: 'Invoices for Together Vendor' });
    await expect(invoices.getByRole('columnheader', { name: 'Amount' })).toBeVisible();
    await expect(invoices.getByRole('row').filter({ hasText: 'TG-1' })).toContainText('$100.00');
    await expect(invoices.getByRole('row').filter({ hasText: 'TG-2' })).toContainText('$200.00');
    await expect(dialog.getByText(/Fake Bank Recipient/)).toHaveCount(1);
    await expect(dialog.getByText('1 payment to 1 payee')).toBeVisible();
    await page.setViewportSize({ width: 360, height: 740 });
    await expect(dialog.getByRole('button', { name: 'Release 2 bills' })).toBeInViewport();
    expect(await dialog.evaluate(el => el.scrollWidth <= el.clientWidth)).toBe(true);
    await page.setViewportSize({ width: 1440, height: 900 });
    await dialog.getByRole('button', { name: 'Release 2 bills' }).click();
    await expect(dialog.getByText('Released as one payment').first()).toBeVisible();
    await dialog.getByRole('button', { name: 'Done' }).click();

    const sent = (await transfers()).slice(before);
    expect(sent).toHaveLength(1);
    expect(sent[0]!.amount).toBe(300);

    // The bank settles it; both bills are paid and say so together.
    await fetch(`${state().mercuryUrl}/test/approve`, { method: 'POST' });
    const detail = await personCommand<{ payments: { id: string }[] }>(page, 'bill.get', { bill_id: b1 });
    await personCommand(page, 'payment.refresh', { payment_id: detail.payments[0]!.id });
    await page.goto(`/bills/${b1}`);
    await page.getByRole('tab', { name: 'Activity' }).click();
    await expect(page.getByText(/Paid together with/)).toBeVisible();
    await expect(page.getByRole('link', { name: 'TG-2' })).toBeVisible();
    await expect(page.getByText('Paid', { exact: true }).first()).toBeVisible();
    const detail2 = await personCommand<{ bill: { state: string } }>(page, 'bill.get', { bill_id: b2 });
    expect(detail2.bill.state).toBe('paid');

    // Separate payments, when chosen, send one per bill.
    const b3 = await bill({ vendor_id: v, invoice_number: 'TG-3', invoice_date: '2026-11-02', amount_cents: 5_000 });
    const b4 = await bill({ vendor_id: v, invoice_number: 'TG-4', invoice_date: '2026-11-02', amount_cents: 7_000 });
    void b3; void b4;
    const before2 = (await transfers()).length;
    await page.goto('/bills');
    await page.getByLabel('Search bills').fill(name);
    await selectBox(page, 'TG-3').check();
    await selectBox(page, 'TG-4').check();
    await page.getByRole('button', { name: 'Release…' }).click();
    const dialog2 = page.getByRole('dialog');
    await dialog2.getByRole('combobox', { name: /Payment for Together Vendor/ }).click();
    await page.getByRole('option', { name: 'Separate payments' }).click();
    await expect(dialog2.getByText('2 payments to 1 payee')).toBeVisible();
    await dialog2.getByRole('button', { name: 'Release 2 bills' }).click();
    await expect(dialog2.getByText('Released', { exact: true }).first()).toBeVisible();
    await dialog2.getByRole('button', { name: 'Done' }).click();
    const sent2 = (await transfers()).slice(before2);
    expect(sent2.map((t) => t.amount).sort((a, b) => a - b)).toEqual([50, 70]);
  } finally {
    await personCommand(page, 'bank.disconnect', { provider: 'mercury' });
  }
});
