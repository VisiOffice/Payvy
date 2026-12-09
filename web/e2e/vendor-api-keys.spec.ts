// A vendor's read-only API key: a contact signs in to the portal with the
// emailed link, makes a key on the API keys page and sees it once; the key
// reads that vendor's invoices and nothing else; the company sees the key
// on the vendor's Contacts tab and a person there revokes it.
import { expect, test, type Page } from '@playwright/test';
import { bill, signedOut, state, vendor } from './api';
import { BASE_URL } from './env';
import { linkAfter, logMark } from './mail';

async function personCommand<T = unknown>(page: Page, command: string, input: object): Promise<T> {
  const res = await page.request.post(`/api/commands/${command}`, {
    headers: { 'x-payvy-client': 'web' },
    data: { mode: 'commit', input },
  });
  expect(res.ok(), await res.text()).toBeTruthy();
  return ((await res.json()) as { result: T }).result;
}

/** A call the vendor's own software would make: no cookie, only the key. */
async function withKey(key: string, path: string, input: object = {}) {
  const res = await fetch(`${BASE_URL}${path}`, {
    method: 'POST',
    headers: { 'content-type': 'application/json', authorization: `Bearer ${key}` },
    body: JSON.stringify({ input }),
  });
  return { status: res.status, body: (await res.json().catch(() => null)) as Record<string, any> | null };
}

test('a vendor contact makes a read-only key, uses it, and the company revokes it', async ({ page, browser }) => {
  test.setTimeout(90_000);
  const email = 'ar-keys@vendor.example';
  const v = await vendor('Key Vendor');
  const other = await vendor('Key Other Vendor');
  await bill({ vendor_id: v, invoice_number: 'KEY-1', invoice_date: '2026-11-01', amount_cents: 42_500 });
  const foreign = await bill({ vendor_id: other, invoice_number: 'KEY-OTHER', invoice_date: '2026-11-01', amount_cents: 100 });
  await personCommand(page, 'vendor_portal.configure', { enabled: true });
  try {
    const added = await personCommand<{ contact: { id: string } }>(page, 'vendor.contact_add', {
      vendor_id: v, email, name: 'Pat Receivable',
    });
    const mark = logMark(state().serverLog);
    await personCommand(page, 'vendor.portal_invite', { contact_id: added.contact.id });

    // The contact opens the emailed link and makes a key in the portal.
    const context = await browser.newContext({ baseURL: BASE_URL, storageState: signedOut() });
    let key = '';
    try {
      const portal = await context.newPage();
      await portal.goto(await linkAfter(state().serverLog, mark, 10_000, email));
      await expect(portal.getByRole('heading', { name: 'Invoices' })).toBeVisible();
      await portal.getByRole('link', { name: 'API keys' }).click();
      await expect(portal.getByRole('heading', { name: 'API keys' })).toBeVisible();
      await expect(portal.getByText('No API keys yet.')).toBeVisible();
      await expect(portal.getByRole('button', { name: 'Create key' })).toBeDisabled();
      await portal.getByLabel('Name for a new key').fill('ar-agent');
      await portal.getByRole('button', { name: 'Create key' }).click();
      await expect(portal.getByText("Key ar-agent created. Copy it now: it isn't shown again.")).toBeVisible();
      key = await portal.getByLabel('Key', { exact: true }).inputValue();
      expect(key).toMatch(/^pvk_[0-9a-f-]{36}_[0-9a-f]{64}$/);
      await expect(portal.getByText('ar-agent', { exact: true })).toBeVisible();
      await expect(portal.getByText(/never used/)).toBeVisible();
      expect(await portal.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);

      // The key reads this vendor's invoices, and only reads.
      const list = await withKey(key, '/portal/api/commands/portal.invoices');
      expect(list.status).toBe(200);
      expect(list.body!.result.invoices.map((i: { invoice_number: string }) => i.invoice_number)).toEqual(['KEY-1']);
      expect((await withKey(key, '/portal/api/commands/portal.invoice', { id: foreign })).status).toBe(404);
      expect((await withKey(key, '/portal/api/commands/portal.key_create', { name: 'more' })).status).toBe(403);
      expect((await withKey(key, '/api/commands/bill.list')).status).toBe(401);

      // Shown once: after a reload the page lists the key but not the secret.
      await portal.reload();
      await expect(portal.getByText('ar-agent', { exact: true })).toBeVisible();
      await expect(portal.getByText(/last used/)).toBeVisible();
      await expect(portal.getByLabel('Key', { exact: true })).toHaveCount(0);
      expect(await portal.content()).not.toContain(key);
    } finally {
      await context.close();
    }

    // The company sees the key on the vendor's Contacts tab and revokes it.
    await page.goto(`/vendors/${v}?tab=contacts`);
    await expect(page.getByRole('heading', { name: 'API keys' })).toBeVisible();
    await expect(page.getByText('ar-agent', { exact: true })).toBeVisible();
    await expect(page.getByText(/by Pat Receivable.*last used/)).toBeVisible();
    await expect(page.getByText(/Pat Receivable created a read-only API key/)).toBeVisible();
    expect(await page.content()).not.toContain(key);
    await page.getByRole('button', { name: 'Revoke key ar-agent' }).click();
    await expect(page.getByRole('region', { name: 'Notifications' }).getByText('Key ar-agent revoked')).toBeVisible();
    await expect(page.getByRole('button', { name: 'Revoke key ar-agent' })).toHaveCount(0);
    expect((await withKey(key, '/portal/api/commands/portal.invoices')).status).toBe(401);

    // A vendor with no keys has no section.
    await page.goto(`/vendors/${other}?tab=contacts`);
    await expect(page.getByRole('heading', { name: 'Contacts' })).toBeVisible();
    await expect(page.getByRole('heading', { name: 'API keys' })).toHaveCount(0);
  } finally {
    await personCommand(page, 'vendor_portal.configure', { enabled: false });
  }
});
