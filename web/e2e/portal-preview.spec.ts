// "View vendor portal": a person at the company opens a vendor's portal as
// the vendor sees it, from the vendor's page, with no contact invited. It
// is read-only: the write controls are disabled, and the server refuses
// every portal write whatever the page does.
import { expect, test, type Page } from '@playwright/test';
import { bill, vendor } from './api';

async function personCommand<T = unknown>(page: Page, command: string, input: object): Promise<T> {
  const res = await page.request.post(`/api/commands/${command}`, {
    headers: { 'x-payvy-client': 'web' },
    data: { mode: 'commit', input },
  });
  expect(res.ok(), await res.text()).toBeTruthy();
  return ((await res.json()) as { result: T }).result;
}

test('a person views a vendor portal read-only from the vendor page', async ({ page }) => {
  test.setTimeout(90_000);
  const v = await vendor('Preview Vendor');
  const invoice = await bill({ vendor_id: v, invoice_number: 'PRE-1', invoice_date: '2026-11-01', amount_cents: 42_500 });
  const settings = await personCommand<{ settings: { enabled: boolean } }>(page, 'vendor_portal.settings', {});

  await page.goto(`/vendors/${v}`);
  await page.getByRole('link', { name: 'View vendor portal' }).click();
  await expect(page).toHaveURL(new RegExp(`/vendors/${v}/portal$`));
  await expect(
    page.getByText('Preview: this is what Preview Vendor sees in the vendor portal. Nothing you do here is sent.'),
  ).toBeVisible();
  const off = page.getByText("The vendor portal is off for your company, so vendors can't see this yet.");
  await expect(off).toHaveCount(settings.settings.enabled ? 0 : 1);
  await expect(page.getByRole('heading', { name: 'Invoices' })).toBeVisible();
  await expect(page.getByRole('button', { name: 'Sign out' })).toHaveCount(0);
  if (process.env.PAYVY_E2E_SHOTS) await page.screenshot({ path: `${process.env.PAYVY_E2E_SHOTS}/preview-invoices.png`, fullPage: true });

  // The invoice as the vendor sees it, and nothing to send.
  await page.getByRole('link', { name: 'PRE-1' }).click();
  await expect(page).toHaveURL(new RegExp(`/vendors/${v}/portal/invoices/${invoice}$`));
  await expect(page.getByRole('heading', { name: 'PRE-1' })).toBeVisible();
  await expect(page.getByText('No messages yet.')).toBeVisible();
  await expect(page.getByLabel('Reply')).toBeDisabled();
  await expect(page.getByRole('button', { name: 'Reply' })).toBeDisabled();

  await page.getByRole('link', { name: 'Payments', exact: true }).click();
  await expect(page.getByText('No payments yet.')).toBeVisible();

  await page.getByRole('link', { name: 'Payment details' }).click();
  await expect(page.getByRole('heading', { name: 'Payment details' })).toBeVisible();
  await expect(page.getByText(/Preview: this is what Preview Vendor sees/)).toBeVisible();
  if (process.env.PAYVY_E2E_SHOTS) await page.screenshot({ path: `${process.env.PAYVY_E2E_SHOTS}/preview-details.png`, fullPage: true });

  await page.getByRole('link', { name: 'API keys' }).click();
  await expect(page.getByText('No API keys yet.')).toBeVisible();
  await expect(page.getByLabel('Name for a new key')).toBeDisabled();
  await expect(page.getByRole('button', { name: 'Create key' })).toBeDisabled();

  // No vendor contact was signed in to show any of it.
  const cookies = await page.context().cookies();
  expect(cookies.some((cookie) => cookie.name.includes('portal'))).toBe(false);

  // The server holds the line: with a preview's ticket the reads answer and
  // every write is refused; without one a person runs no portal command.
  const opened = await personCommand<{ ticket: string; header: string }>(page, 'vendor.portal_preview', { vendor_id: v });
  const call = (command: string, input: object, ticket: boolean) =>
    page.request.post(`/api/commands/${command}`, {
      headers: { 'x-payvy-client': 'web', ...(ticket ? { [opened.header]: `${v}:${opened.ticket}` } : {}) },
      data: { input },
    });
  const read = await call('portal.invoices', {}, true);
  expect(read.status()).toBe(200);
  expect((await read.json()).result.invoices.map((i: { invoice_number: string }) => i.invoice_number)).toEqual(['PRE-1']);
  for (const [command, input] of [
    ['portal.reply', { id: invoice, body: 'from a preview' }],
    ['portal.key_create', { name: 'from a preview' }],
    ['portal.payment_details_invite', {}],
  ] as const) {
    const refused = await call(command, input, true);
    expect(refused.status(), command).toBe(403);
    expect((await refused.json()).error.message, command).toBe('Preview is read-only');
  }
  expect((await call('portal.invoices', {}, false)).status()).toBe(403);

  await page.getByRole('link', { name: 'Close preview' }).click();
  await expect(page).toHaveURL(new RegExp(`/vendors/${v}$`));
  await expect(page.getByRole('heading', { name: 'Preview Vendor' })).toBeVisible();
});
