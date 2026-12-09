// Selecting several bills on All bills and releasing or marking them
// paid together: one preview and one token per bill, as from each bill's
// own page. Setup is through the command API; the person's part is here.
import { expect, test, type Page } from '@playwright/test';
import { agent, bill, signedOut, state, vendor } from './api';
import { BASE_URL } from './env';
import { linkAfter, logMark } from './mail';

async function personCommand(page: Page, command: string, input: object) {
  const res = await page.request.post(`/api/commands/${command}`, {
    headers: { 'x-payvy-client': 'web' }, data: { mode: 'commit', input },
  });
  expect(res.ok(), await res.text()).toBeTruthy();
  return (await res.json()).result;
}

function selectBox(page: Page, invoice: string) {
  return page.getByRole('checkbox', { name: new RegExp(`invoice ${invoice}$`) });
}

async function transfers(): Promise<{ amount: number }[]> {
  return (await (await fetch(`${state().mercuryUrl}/test/posts`)).json()).transfers;
}

test('three bills release together through the fake bank', async ({ page }) => {
  const name = 'Multi Release Vendor';
  const v = await vendor(name);
  await personCommand(page, 'bank.connect', { provider: 'mercury', environment: 'sandbox', token: 'fake-mercury-token', replace: true });
  try {
    const proposal = await agent<{ proposal: { id: string } }>('vendor.propose_payee', {
      vendor_id: v, recipient_id: 'recipient-1', method: 'ach',
    });
    await personCommand(page, 'vendor.accept_payee', { proposal_id: proposal.proposal.id });
    const amounts = [10_000, 20_000, 30_000];
    for (const [i, amount_cents] of amounts.entries()) {
      await bill({ vendor_id: v, invoice_number: `MR-${i + 1}`, invoice_date: '2026-11-01', amount_cents });
    }
    const before = (await transfers()).length;

    await page.goto('/bills');
    await page.getByLabel('Search bills').fill(name);
    for (const n of [1, 2, 3]) await selectBox(page, `MR-${n}`).check();
    await expect(page.getByText('3 selected · $600.00')).toBeVisible();
    await page.getByRole('button', { name: 'Release…' }).click();
    const dialog = page.getByRole('dialog');
    await expect(dialog.getByText(/Fake Bank Recipient/).first()).toBeVisible();
    await expect(dialog.getByText('$600.00', { exact: true })).toBeVisible();
    await expect(dialog.getByText('1 payment to 1 payee')).toBeVisible();
    // Separate payments: this spec is about several bills released on
    // their own; one payment for the total is bank-together.spec.ts.
    await dialog.getByRole('combobox', { name: /Payment for Multi Release Vendor/ }).click();
    await page.getByRole('option', { name: 'Separate payments' }).click();
    await dialog.getByRole('button', { name: 'Release 3 bills' }).click();
    await expect(dialog.getByText('Released', { exact: true }).first()).toBeVisible();
    await dialog.getByRole('button', { name: 'Done' }).click();
    await page.locator('.payvy-bill-tabs [role="radio"]').filter({ hasText: 'In payment' }).click();
    await expect(page.getByText('Waiting for approval at Mercury', { exact: true })).toHaveCount(3);

    const sent = (await transfers()).slice(before);
    expect(sent).toHaveLength(3);
    expect(sent.map((t) => t.amount).sort((a, b) => a - b)).toEqual([100, 200, 300]);
  } finally {
    await personCommand(page, 'bank.disconnect', { provider: 'mercury' });
  }
});

test('four bills mark paid together by card with one reference', async ({ page }) => {
  const name = 'Multi Card Vendor';
  const v = await vendor(name);
  const ids: string[] = [];
  for (const n of [1, 2, 3, 4]) {
    ids.push(await bill({ vendor_id: v, invoice_number: `MC-${n}`, invoice_date: '2026-11-01', amount_cents: 5_000 * n }));
  }
  await page.goto('/bills');
  await page.getByLabel('Search bills').fill(name);

  // No payee and no bank: release sends nothing, then mark them paid.
  for (const n of [1, 2, 3, 4]) await selectBox(page, `MC-${n}`).check();
  await page.getByRole('button', { name: 'Release…' }).click();
  let dialog = page.getByRole('dialog');
  await dialog.getByRole('button', { name: 'Release 4 bills' }).click();
  await expect(dialog.getByText('Released', { exact: true }).first()).toBeVisible();
  await dialog.getByRole('button', { name: 'Done' }).click();

  await page.locator('.payvy-bill-tabs [role="radio"]').filter({ hasText: 'In payment' }).click();
  for (const n of [1, 2, 3, 4]) await selectBox(page, `MC-${n}`).check();
  await expect(page.getByText('4 selected')).toBeVisible();
  await page.getByRole('button', { name: 'Mark paid…' }).click();
  dialog = page.getByRole('dialog');
  await expect(dialog.getByText(/does not create one combined payment/)).toBeVisible();
  // What is being paid: each bill, and the total, before anything is typed.
  await expect(dialog.getByText('One payment of $500.00', { exact: true })).toBeVisible();
  const grid = dialog.getByRole('table');
  await expect(grid.getByRole('columnheader', { name: 'Invoice' })).toBeVisible();
  await expect(grid.getByRole('row').filter({ hasText: 'MC-4' })).toContainText('$200.00');
  await expect(grid.getByRole('row').filter({ hasText: 'Total' })).toContainText('$500.00');
  await dialog.getByLabel('Reference (optional)').fill('CARD-BATCH-1');
  await dialog.getByRole('button', { name: 'Continue' }).click();
  await dialog.getByRole('button', { name: 'Mark 4 paid · $500.00' }).click();
  await expect(dialog.getByText(/Marked paid/).first()).toBeVisible();
  await dialog.getByRole('button', { name: 'Done' }).click();
  await page.locator('.payvy-bill-tabs [role="radio"]').filter({ hasText: 'Paid' }).click();
  await expect(page.locator('table').getByText('Paid', { exact: true }).first()).toBeVisible();

  const today = new Date().toISOString().slice(0, 10);
  for (const id of ids) {
    const detail = await agent<{ bill: { state: string; paid_on: string; paid_method: string; paid_reference: string } }>(
      'bill.get', { bill_id: id });
    expect(detail.bill).toMatchObject({ state: 'paid', paid_on: today, paid_method: 'card', paid_reference: 'CARD-BATCH-1' });
  }
});

test('a plan without payments offers releasing to pay another way, with a link to Billing', async ({ page }) => {
  const name = 'Multi No Plan Vendor';
  const v = await vendor(name);
  const ids: string[] = [];
  for (const n of [1, 2]) {
    ids.push(await bill({ vendor_id: v, invoice_number: `NP-${n}`, invoice_date: '2026-11-01', amount_cents: 11_109 }));
  }
  // The run's server is self-hosted, so the two hosted answers are given
  // here: a session whose plan has billing, and the plan's refusal of a
  // release that would pay through the bank.
  await page.route('**/auth/session', async (route) => {
    if (route.request().method() !== 'GET') return route.continue();
    const res = await route.fetch();
    const me = await res.json();
    await route.fulfill({
      response: res,
      json: {
        ...me,
        commands: [...new Set([...me.commands, 'billing.checkout'])],
        plan: { hosted: true, billing: true, reader: true, payments: true },
      },
    });
  });
  await page.route('**/api/commands/bill.release', (route) => {
    if (route.request().postData()?.includes('pay_elsewhere')) return route.continue();
    return route.fulfill({
      status: 403,
      json: { error: { code: 'not_entitled', message: "this company's plan doesn't include payments right now" } },
    });
  });

  await page.goto('/bills');
  await page.getByLabel('Search bills').fill(name);
  for (const n of [1, 2]) await selectBox(page, `NP-${n}`).check();
  await page.getByRole('button', { name: 'Release…' }).click();
  const dialog = page.getByRole('dialog');
  await expect(dialog.getByText("Your plan doesn't include paying through Payvy", { exact: true })).toBeVisible();
  await expect(dialog.getByText('Not on your plan', { exact: true })).toHaveCount(2);
  await expect(dialog.getByText(/bill\.mark_paid/)).toHaveCount(0);
  await expect(dialog.getByRole('link', { name: 'Want Payvy to send payments? See plans' })).toHaveAttribute('href', '/settings/billing');
  await expect(dialog.getByRole('button', { name: 'Release 0 bills' })).toBeDisabled();

  // Ticking it swaps the checkbox for a note, so click and look for the note.
  await dialog.getByLabel('Pay these another way').click();
  await expect(dialog.getByText('Paying another way: nothing is sent through the bank for any of these.', { exact: true })).toBeVisible();
  await expect(dialog.getByText("Your plan doesn't include paying through Payvy", { exact: true })).toHaveCount(0);
  await dialog.getByRole('button', { name: 'Release 2 bills' }).click();
  await expect(dialog.getByText('Released', { exact: true }).first()).toBeVisible();
  await dialog.getByRole('button', { name: 'Done' }).click();
  for (const id of ids) {
    const detail = await agent<{ bill: { released_at: string | null } }>('bill.get', { bill_id: id });
    expect(detail.bill.released_at).not.toBeNull();
  }
});

test('a vendor with no payee gets a short reason, a link to its page, and paying another way', async ({ page }) => {
  const name = 'Multi No Payee Vendor';
  const v = await vendor(name);
  await personCommand(page, 'bank.connect', { provider: 'mercury', environment: 'sandbox', token: 'fake-mercury-token', replace: true });
  try {
    for (const n of [1, 2]) {
      await bill({ vendor_id: v, invoice_number: `NY-${n}`, invoice_date: '2026-11-01', amount_cents: 11_109 });
    }
    const before = (await transfers()).length;

    await page.goto('/bills');
    await page.getByLabel('Search bills').fill(name);
    for (const n of [1, 2]) await selectBox(page, `NY-${n}`).check();
    await page.getByRole('button', { name: 'Release…' }).click();
    const dialog = page.getByRole('dialog');
    await expect(dialog.getByText(`No bank details in Payvy for ${name}`, { exact: true })).toBeVisible();
    await expect(dialog.getByText('No bank details for this vendor', { exact: true })).toHaveCount(2);
    await expect(dialog.getByText(/propose_payee|pay_elsewhere/)).toHaveCount(0);
    await expect(dialog.getByRole('link', { name: `Add bank details for ${name}` })).toHaveAttribute('href', `/vendors/${v}?tab=payment`);

    await dialog.getByLabel('Pay these another way').click();
    await dialog.getByRole('button', { name: 'Release 2 bills' }).click();
    await expect(dialog.getByText('Released', { exact: true }).first()).toBeVisible();
    await dialog.getByRole('button', { name: 'Done' }).click();
    expect((await transfers()).length).toBe(before);
  } finally {
    await personCommand(page, 'bank.disconnect', { provider: 'mercury' });
  }
});

test('a bill with a pending revision blocks release until deselected', async ({ page }) => {
  const name = 'Multi Revision Vendor';
  const v = await vendor(name);
  await bill({ vendor_id: v, invoice_number: 'RV-1', invoice_date: '2026-11-01', amount_cents: 10_000 });
  await bill({ vendor_id: v, invoice_number: 'RV-2', invoice_date: '2026-11-01', amount_cents: 20_000 });
  // A second copy at a different amount stacks as a pending revision.
  await agent('bill.create', { vendor_id: v, invoice_number: 'RV-2', invoice_date: '2026-11-01', amount_cents: 25_000 });

  await page.goto('/bills');
  await page.getByLabel('Search bills').fill(name);
  await selectBox(page, 'RV-1').check();
  await selectBox(page, 'RV-2').check();
  await expect(page.getByRole('button', { name: 'Release…' })).toBeDisabled();
  await expect(page.getByText(/Can't release: 1 has a pending revision/)).toBeVisible();

  await selectBox(page, 'RV-2').uncheck();
  await expect(page.getByRole('button', { name: 'Release…' })).toBeEnabled();
  // The dialog shows the preview refusal shape too: RV-1 alone releases.
  await page.getByRole('button', { name: 'Release…' }).click();
  const dialog = page.getByRole('dialog');
  await dialog.getByRole('button', { name: 'Release 1 bill' }).click();
  await expect(dialog.getByText('Released', { exact: true })).toBeVisible();
  await dialog.getByRole('button', { name: 'Done' }).click();
});

test('the header checkbox selects only the rows shown', async ({ page }) => {
  const name = 'Multi Filter Vendor';
  const v = await vendor(name);
  await bill({ vendor_id: v, invoice_number: 'HF-1', invoice_date: '2026-11-01', amount_cents: 10_000 });
  await bill({ vendor_id: v, invoice_number: 'HF-2', invoice_date: '2026-11-01', amount_cents: 20_000 });
  const other = await vendor('Other Filter Vendor');
  await bill({ vendor_id: other, invoice_number: 'HF-9', invoice_date: '2026-11-01', amount_cents: 90_000 });

  await page.goto('/bills');
  await page.getByLabel('Search bills').fill(name);
  await page.locator('thead').getByRole('checkbox').check();
  await expect(page.getByText('2 selected · $300.00')).toBeVisible();
});

test('a preview refusal is shown per bill and the rest still mark paid', async ({ page }) => {
  const name = 'Multi Refusal Vendor';
  const v = await vendor(name);
  // Released first (nothing sent), so mark_paid previews can run.
  const a = await bill({ vendor_id: v, invoice_number: 'RF-1', invoice_date: '2026-11-20', amount_cents: 10_000 });
  await bill({ vendor_id: v, invoice_number: 'RF-2', invoice_date: '2026-11-01', amount_cents: 20_000 });
  await page.goto('/bills');
  await page.getByLabel('Search bills').fill(name);
  for (const n of [1, 2]) await selectBox(page, `RF-${n}`).check();
  await page.getByRole('button', { name: 'Release…' }).click();
  let dialog = page.getByRole('dialog');
  await dialog.getByRole('button', { name: 'Release 2 bills' }).click();
  await dialog.getByRole('button', { name: 'Done' }).click();

  await page.locator('.payvy-bill-tabs [role="radio"]').filter({ hasText: 'In payment' }).click();
  // A paid_on before RF-1's invoice date is refused for that bill only.
  for (const n of [1, 2]) await selectBox(page, `RF-${n}`).check();
  await page.getByRole('button', { name: 'Mark paid…' }).click();
  dialog = page.getByRole('dialog');
  await dialog.getByLabel('Paid on').fill('Nov 10, 2026');
  await dialog.getByRole('button', { name: 'Continue' }).click();
  await expect(dialog.getByText(/Won't be included:.*paid_on is before the invoice date/)).toBeVisible();
  await dialog.getByRole('button', { name: 'Mark 1 paid' }).click();
  await expect(dialog.getByText(/Marked paid/).first()).toBeVisible();
  await dialog.getByRole('button', { name: 'Done' }).click();
  const detail = await agent<{ bill: { state: string } }>('bill.get', { bill_id: a });
  expect(detail.bill.state).toBe('open');
});

test('a person without the Pay permission sees no bulk actions', async ({ page, browser }) => {
  test.setTimeout(60_000);
  const name = 'Multi Roles Vendor';
  const v = await vendor(name);
  await bill({ vendor_id: v, invoice_number: 'RL-1', invoice_date: '2026-11-01', amount_cents: 10_000 });
  await personCommand(page, 'person.add', {
    email: 'multi-clerk@example.com', name: 'Multi Clerk', actor: 'multi-clerk', roles: ['ap_clerk'],
  });
  const ctx = await browser.newContext({ baseURL: BASE_URL, storageState: signedOut() });
  const clerk = await ctx.newPage();
  try {
    const mark = logMark(state().serverLog);
    await clerk.goto('/sign-in');
    await clerk.getByLabel('Work email').fill('multi-clerk@example.com');
    await clerk.getByRole('button', { name: 'Email me a link' }).click();
    await clerk.goto(await linkAfter(state().serverLog, mark, 10_000, 'multi-clerk@example.com'));
    await expect(clerk.getByRole('heading', { name: 'Waiting on you', exact: true })).toBeVisible();
    await clerk.goto('/bills');
    await clerk.getByLabel('Search bills').fill(name);
    await selectBox(clerk, 'RL-1').check();
    await expect(clerk.getByText('1 selected')).toBeVisible();
    await expect(clerk.getByRole('button', { name: 'Release…' })).toHaveCount(0);
    await expect(clerk.getByRole('button', { name: 'Mark paid…' })).toHaveCount(0);
  } finally {
    await ctx.close();
    await personCommand(page, 'person.remove', { actor: 'multi-clerk' }).catch(() => undefined);
  }
});
