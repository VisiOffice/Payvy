import { expect, test } from '@playwright/test';
import { bill, signedOut, state, vendor } from './api';
import { linkAfter, logMark } from './mail';

// A person asks the vendor a question on a bill; the vendor signs in to the
// portal, sees it flagged, and answers; the answer shows on the bill.
test('a message to the vendor is answered in the portal', async ({ page, browser }) => {
  const stamp = Date.now();
  const email = `pat-${stamp}@vendor.example`;
  const vendorId = await vendor(`Messages Vendor ${stamp}`);
  const billId = await bill({
    vendor_id: vendorId,
    invoice_number: `MSG-${stamp}`,
    invoice_date: '2027-01-05',
    amount_cents: 45_000,
  });

  await page.goto('/settings/vendor-portal');
  const portalSwitch = page.getByRole('switch', { name: 'Turn on the vendor portal' });
  await expect(portalSwitch).toBeVisible();
  const saved = page.waitForResponse((r) => r.url().endsWith('/api/commands/vendor_portal.configure') && r.ok());
  await portalSwitch.click();
  await saved;
  await expect(portalSwitch).toBeChecked();

  await page.goto(`/vendors/${vendorId}?tab=contacts`);
  await page.getByRole('tab', { name: 'Contacts' }).click();
  await page.getByLabel('Name').fill('Pat Vendor');
  await page.getByLabel('Email').fill(email);
  await page.getByRole('button', { name: 'Add contact' }).click();
  const log = state().serverLog;
  const mark = logMark(log);
  await page.getByRole('button', { name: 'Invite to the portal' }).click();
  const link = await linkAfter(log, mark, 10_000, email);

  await page.goto(`/bills/${billId}?tab=vendor`);
  await page.getByRole('tab', { name: 'Vendor' }).click();
  await expect(page.getByText('No messages yet.')).toBeVisible();
  await page.getByRole('textbox', { name: 'Message' }).fill('Which delivery does this invoice cover?');
  await page.getByRole('button', { name: 'Message vendor' }).click();
  await expect(page.getByText('To the vendor')).toBeVisible();
  await expect(page.getByRole('textbox', { name: 'Message' })).toHaveValue('');
  await expect(page.getByText('Which delivery does this invoice cover?')).toBeVisible();
  await expect(page.getByText(`Email to ${email}`)).toBeVisible();
  await expect(page.getByText('Visible to vendor as: Needs your attention')).toBeVisible();

  const context = await browser.newContext({ storageState: signedOut() });
  const portal = await context.newPage();
  await portal.goto(link);
  const row = portal.getByRole('link', { name: `MSG-${stamp}` });
  await expect(row).toBeVisible();
  await expect(portal.getByText('Needs your attention')).toBeVisible();
  await row.click();
  await expect(portal.getByText('Which delivery does this invoice cover?')).toBeVisible();
  await portal.getByRole('textbox', { name: 'Reply' }).fill('The January 3 delivery to the yard.');
  await portal.getByRole('button', { name: 'Reply', exact: true }).click();
  await expect(portal.getByRole('textbox', { name: 'Reply' })).toHaveValue('');
  await expect(portal.getByText('The January 3 delivery to the yard.')).toBeVisible();
  // The company doesn't take uploads here, so no file is offered; the
  // question is answered, so the invoice no longer asks for attention.
  await expect(portal.getByRole('button', { name: 'Add a file' })).toHaveCount(0);
  await expect(portal.getByText('Needs your attention')).toHaveCount(0);
  await portal.goto('/portal');
  await expect(portal.getByRole('link', { name: `MSG-${stamp}` })).toBeVisible();
  await expect(portal.getByText('Needs your attention')).toHaveCount(0);
  await context.close();

  await page.reload();
  await expect(page.getByText('From the vendor')).toBeVisible();
  await expect(page.getByText('The January 3 delivery to the yard.')).toBeVisible();

  await page.goto('/settings/vendor-portal');
  const off = page.waitForResponse((r) => r.url().endsWith('/api/commands/vendor_portal.configure') && r.ok());
  await page.getByRole('switch', { name: 'Turn on the vendor portal' }).click();
  await off;
  await expect(page.getByRole('switch', { name: 'Turn on the vendor portal' })).not.toBeChecked();
});
