// Disputing part of a bill: the payment preview drops, the dispute
// shows on the bill, and closing it offers the four outcomes.
import { expect, test, type Page } from '@playwright/test';
import { agent, bill, vendor } from './api';

async function personCommand<T = unknown>(page: Page, command: string, input: object, confirmTier = false): Promise<T> {
  const headers = { 'x-payvy-client': 'web' };
  if (confirmTier) {
    const prev = await page.request.post(`/api/commands/${command}`, { headers, data: { mode: 'preview', input } });
    expect(prev.ok(), await prev.text()).toBeTruthy();
    const token = ((await prev.json()) as { confirm_token: string }).confirm_token;
    const res = await page.request.post(`/api/commands/${command}`, { headers, data: { mode: 'commit', input, confirm_token: token } });
    expect(res.ok(), await res.text()).toBeTruthy();
    return ((await res.json()) as { result: T }).result;
  }
  const res = await page.request.post(`/api/commands/${command}`, { headers, data: { mode: 'commit', input } });
  expect(res.ok(), await res.text()).toBeTruthy();
  return ((await res.json()) as { result: T }).result;
}

test('a person disputes part of a bill and sees it everywhere it matters', async ({ page }) => {
  test.setTimeout(90_000);
  const v = await vendor('Dispute Vendor');
  await personCommand(page, 'bank.connect', { provider: 'mercury', environment: 'sandbox', token: 'fake-mercury-token' });
  try {
    const proposal = await agent<{ proposal: { id: string } }>('vendor.propose_payee', {
      vendor_id: v, recipient_id: 'recipient-1', method: 'ach',
    });
    await personCommand(page, 'vendor.accept_payee', { proposal_id: proposal.proposal.id });
    const b = await bill({ vendor_id: v, invoice_number: 'DSP-1', invoice_date: '2026-11-01', amount_cents: 45_500 });

    await page.goto(`/bills/${b}`);
    await page.getByRole('button', { name: 'Pay a different amount' }).click();
    const dialog = page.getByRole('dialog');
    await dialog.getByLabel('Amount to pay').fill('435');
    await expect(dialog.getByText('Withheld as disputed: $20.00')).toBeVisible();
    await dialog.getByLabel('Reason (required)').fill('Delivery fee above the quote');
    await dialog.getByRole('button', { name: 'Dispute this amount' }).click();

    // It shows on the bill everywhere it matters.
    await expect(page.getByText('Part of this bill is disputed')).toBeVisible();
    await expect(page.getByText(/withheld/)).toBeVisible();
    await page.goto('/bills');
    await page.getByLabel('Search bills').fill('DSP-1');
    await expect(page.getByText('Disputed', { exact: true })).toBeVisible();
    await expect(page.getByText('$435.00').first()).toBeVisible();

    // The person who opened it doesn't release it: the dialog says so
    // (that the release pays $435 is covered by the server tests).
    await page.goto(`/bills/${b}`);
    await page.getByRole('button', { name: 'Pay…' }).click();
    const release = page.getByRole('dialog');
    await expect(release.getByText(/someone else must release it/)).toBeVisible();
    await release.getByRole('button', { name: 'Close' }).click();

    // Closing it offers the four outcomes.
    await page.getByRole('button', { name: 'Close the dispute…' }).click();
    await page.getByRole('combobox', { name: 'How it was settled' }).click();
    await expect(page.getByRole('option', { name: 'Withdrawn (the full amount is owed again)' })).toBeVisible();
    await page.getByRole('option', { name: 'Credited (the vendor issued a credit)' }).click();
    await expect(page.getByLabel('Note (required)')).toBeVisible();
  } finally {
    await personCommand(page, 'bank.disconnect', { provider: 'mercury' }).catch(() => undefined);
  }
});
