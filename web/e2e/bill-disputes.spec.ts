// Disputing part of a bill: the payment preview drops, the dispute
// shows on the bill, and closing it offers the four outcomes.
import { expect, test, type Page } from '@playwright/test';
import { agent, bill, signedOut, state, vendor } from './api';
import { BASE_URL } from './env';
import { linkAfter, logMark } from './mail';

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
  await personCommand(page, 'bank.connect', { provider: 'mercury', environment: 'sandbox', token: 'fake-mercury-token', replace: true });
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
    await expect(page.getByText('$20.00 of $455.00 withheld', { exact: true })).toBeVisible();
    // The reason is internal; with no note the vendor is shown only the amount.
    await expect(page.getByText('Internal. The vendor never sees this: Delivery fee above the quote')).toBeVisible();
    await expect(page.getByText('The vendor sees only the amount withheld.')).toBeVisible();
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

test('bulk Mark paid shows the payable amount through confirmation', async ({ page, browser }) => {
  const company = 'Bulk Dispute Supply';
  const v = await vendor(company);
  const disputed = await bill({ vendor_id: v, invoice_number: 'BD-1', invoice_date: '2026-11-01', amount_cents: 45_500 });
  const plain = await bill({ vendor_id: v, invoice_number: 'BD-2', invoice_date: '2026-11-01', amount_cents: 6_500 });
  await personCommand(page, 'person.add', {
    email: 'bulk-reviewer@example.com', actor: 'bulk-reviewer', name: 'Bulk Reviewer', roles: ['approver'],
  });
  const context = await browser.newContext({ baseURL: BASE_URL, storageState: signedOut() });
  try {
    const reviewer = await context.newPage();
    const mark = logMark(state().serverLog);
    await reviewer.goto('/sign-in');
    await reviewer.getByLabel('Work email').fill('bulk-reviewer@example.com');
    await reviewer.getByRole('button', { name: 'Email me a link' }).click();
    await reviewer.goto(await linkAfter(state().serverLog, mark));
    await expect(reviewer.getByRole('heading', { name: 'Waiting on you', exact: true })).toBeVisible();
    await personCommand(reviewer, 'bill.dispute', { bill_id: disputed, disputed_cents: 2_000, reason: 'Delivery fee' });
  } finally {
    await context.close();
    await personCommand(page, 'person.remove', { actor: 'bulk-reviewer' });
  }

  for (const id of [disputed, plain]) {
    await personCommand(page, 'bill.release', { bill_id: id, pay_elsewhere: true }, true);
  }
  await page.goto('/bills');
  // Released bills have left Open for In payment.
  await page.locator('.payvy-bill-tabs [role="radio"]').filter({ hasText: 'In payment' }).click();
  await page.getByLabel('Search bills').fill(company);
  for (const invoice of ['BD-1', 'BD-2']) {
    await page.getByRole('checkbox', { name: new RegExp('invoice ' + invoice + '$') }).check();
  }
  await expect(page.getByText('2 selected · $500.00')).toBeVisible();
  await page.getByRole('button', { name: 'Mark paid…' }).click();
  const dialog = page.getByRole('dialog');
  await expect(dialog.getByRole('row').filter({ hasText: 'BD-1' })).toContainText('$435.00');
  await expect(dialog.getByRole('row').filter({ hasText: 'BD-2' })).toContainText('$65.00');
  await expect(dialog.getByRole('row').filter({ hasText: 'Total' })).toContainText('$500.00');
  await dialog.getByRole('button', { name: 'Continue' }).click();
  await expect(dialog.getByText(company + ' · BD-1 · $435.00')).toBeVisible();
  await dialog.getByRole('button', { name: 'Mark 2 paid · $500.00' }).click();
  await expect(dialog.getByText(/Marked paid/)).toHaveCount(2);
  const detail = await agent<{ payable_cents: number; bill: { state: string } }>('bill.get', { bill_id: disputed });
  expect(detail).toMatchObject({ payable_cents: 43_500, bill: { state: 'paid' } });
});
