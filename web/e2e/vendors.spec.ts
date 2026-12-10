import { expect, test } from '@playwright/test';
import { agent, bill, vendor } from './api';

test('a person adds a vendor before its first bill and lands on its page', async ({ page }) => {
  const name = `Added ahead ${Date.now()}`;
  await page.goto('/vendors');
  await page.getByRole('button', { name: 'Add vendor' }).click();
  const dialog = page.getByRole('dialog');
  await dialog.getByLabel('Name').fill(name);
  await dialog.getByLabel('Email').fill('ar@ahead.example');
  await dialog.getByLabel('Payment terms (days)').fill('30');
  await dialog.getByRole('button', { name: 'Add vendor' }).click();
  await expect(page).toHaveURL(/\/vendors\/[0-9a-f-]{36}$/);
  await expect(page.getByRole('heading', { level: 1, name })).toBeVisible();
  const { vendors } = await agent<{ vendors: { name: string }[] }>('vendor.list', {});
  expect(vendors.filter((v) => v.name === name)).toHaveLength(1);
});

test('adding a vendor that already exists points to the one on file', async ({ page }) => {
  const name = `Already here ${Date.now()}`;
  await vendor(name);
  await page.goto('/vendors');
  await page.getByRole('button', { name: 'Add vendor' }).click();
  const dialog = page.getByRole('dialog');
  await dialog.getByLabel('Name').fill(name.toUpperCase());
  await expect(dialog.getByText(`${name} is already a vendor`)).toBeVisible();
  await expect(dialog.getByRole('button', { name: 'Add vendor' })).toBeDisabled();
});

test('a person edits a vendor and manages its account numbers', async ({ page }) => {
  const name = `Misspeled ${Date.now()}`;
  const id = await vendor(name);
  await page.goto(`/vendors/${id}`);

  await page.getByRole('button', { name: 'Edit vendor' }).click();
  const dialog = page.getByRole('dialog');
  await expect(dialog.getByLabel('Name')).toHaveValue(name);
  const fixed = name.replace('Misspeled', 'Misspelled');
  await dialog.getByLabel('Name').fill(fixed);
  await dialog.getByLabel('Email').fill('ar@fixed.example');
  await expect(dialog.getByText(/new payment-detail invitations go to it/)).toBeVisible();
  await dialog.getByLabel('Payment terms (days)').fill('45');
  await dialog.getByRole('button', { name: 'Save' }).click();
  await expect(dialog).toHaveCount(0);
  await expect(page.getByRole('heading', { level: 1, name: fixed })).toBeVisible();
  await expect(page.getByText(/ar@fixed\.example · Net 45/)).toBeVisible();

  await expect(page.getByText('No bills or payments from this vendor yet.')).toBeVisible();
  await expect(page.getByRole('searchbox', { name: 'Search bills and payments' })).toHaveCount(0);

  await page.getByRole('button', { name: 'Add', exact: true }).click();
  const accountDialog = page.getByRole('dialog');
  await accountDialog.getByLabel(/^Account number/).fill('99-4417');
  await accountDialog.getByLabel(/^Location/).fill('1420 Elm St site');
  await accountDialog.getByRole('button', { name: 'Add', exact: true }).click();
  await expect(accountDialog).toHaveCount(0);
  await expect(page.getByText('1420 Elm St site')).toBeVisible();
  await page.getByRole('button', { name: 'Remove account number 99-4417' }).click();
  await expect(page.getByText('1420 Elm St site')).toHaveCount(0);

  await page.getByRole('tab', { name: /^Documents/ }).click();
  await expect(page).toHaveURL(`/vendors/${id}?tab=documents`);
  await expect(page.getByRole('button', { name: 'Upload document' })).toBeVisible();
  await expect(page.getByRole('button', { name: 'Request document' })).toBeVisible();
  await expect(page.getByRole('button', { name: 'Enter taxpayer ID' })).toBeVisible();

  const detail = await agent<{ vendor: { name: string; email: string; terms_days: number }; accounts: unknown[] }>(
    'vendor.get',
    { vendor_id: id },
  );
  expect(detail.vendor).toMatchObject({ name: fixed, email: 'ar@fixed.example', terms_days: 45 });
  expect(detail.accounts).toHaveLength(0);
});

test("a vendor's page lists its bills and payments together, narrowed by kind and search", async ({ page }) => {
  const id = await vendor(`Bills And Payments ${Date.now()}`);
  await bill({ vendor_id: id, invoice_number: 'VBP-OPEN', invoice_date: '2026-11-10', amount_cents: 12_500 });
  const paid = await bill({ vendor_id: id, invoice_number: 'VBP-PAID', invoice_date: '2026-11-01', amount_cents: 40_000 });
  const headers = { 'x-payvy-client': 'web' };
  // Released to pay another way, then recorded as paid by check.
  for (const [command, input] of [
    ['bill.release', { bill_id: paid, pay_elsewhere: true }],
    ['bill.mark_paid', { bill_id: paid, paid_on: '2026-11-15', method: 'check' }],
  ] as const) {
    const preview = await page.request.post(`/api/commands/${command}`, { headers, data: { mode: 'preview', input } });
    expect(preview.ok(), await preview.text()).toBeTruthy();
    const token = ((await preview.json()) as { confirm_token: string }).confirm_token;
    const done = await page.request.post(`/api/commands/${command}`, { headers, data: { mode: 'commit', input, confirm_token: token } });
    expect(done.ok(), await done.text()).toBeTruthy();
  }

  await page.goto(`/vendors/${id}`);
  await expect(page.getByRole('heading', { name: 'Bills and payments', exact: true })).toBeVisible();
  // Two bills and the one payment, each naming its invoice.
  await expect(page.locator('tbody tr')).toHaveCount(3);
  const payment = page.locator('tbody tr', { hasText: 'Check, paid outside Payvy' });
  await expect(payment).toContainText('VBP-PAID');
  await expect(payment).toContainText('$400.00');
  await expect(payment).toContainText('Nov 15, 2026');
  await expect(payment).toContainText('Recorded as paid');

  const show = page.getByRole('combobox', { name: 'Show' });
  await show.click();
  await page.getByRole('option', { name: 'Payments', exact: true }).click();
  await expect(page.locator('tbody tr')).toHaveCount(1);
  await expect(page.locator('tbody tr')).toContainText('VBP-PAID');

  // Bills alone can be selected for bulk actions.
  await show.click();
  await page.getByRole('option', { name: 'Bills', exact: true }).click();
  await expect(page.locator('tbody tr')).toHaveCount(2);
  await expect(page.getByRole('checkbox', { name: /invoice VBP-OPEN$/ })).toBeVisible();

  await page.getByRole('searchbox', { name: 'Search bills and payments' }).fill('vbp-open');
  await expect(page.locator('tbody tr')).toHaveCount(1);
  await show.click();
  await page.getByRole('option', { name: 'Bills and payments' }).click();
  await expect(page.locator('tbody tr')).toHaveCount(1);
  await page.getByRole('searchbox', { name: 'Search bills and payments' }).fill('125.00');
  await expect(page.locator('tbody tr')).toContainText('VBP-OPEN');
  await page.getByRole('searchbox', { name: 'Search bills and payments' }).fill('no such thing');
  await expect(page.getByRole('heading', { name: 'Nothing matches' })).toBeVisible();
});
