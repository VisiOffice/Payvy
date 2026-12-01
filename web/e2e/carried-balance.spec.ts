// A monthly invoice carrying a previous balance: prefilled with this invoice's
// own charges, showing the balance check and carried-balance notice, and
// creating the bill without correcting the amount.
import path from 'node:path';
import { expect, test } from '@playwright/test';
import { bill, vendor } from './api';
import { ROOT } from './env';

test('carried-balance invoice prefills current charges, shows check and notice, and creates bill as-is', async ({ page }) => {
  const acme = await vendor('Acme Supply');
  await bill({
    vendor_id: acme,
    invoice_number: '189900',
    invoice_date: '2026-11-01',
    amount_cents: 11_109,
  });

  await page.goto('/inbox');
  await page.locator('input[type=file]').setInputFiles(
    path.join(ROOT, 'fixtures/invoices/acme-supply-190412.pdf'),
  );

  await expect(page).toHaveURL(/\/inbox\/[0-9a-f-]{36}$/);
  const details = page.getByRole('region', { name: 'Invoice details' });
  await expect(details.getByLabel('Invoice number')).toHaveValue('190412');
  await expect(details.getByLabel('Amount')).toHaveValue('111.09');
  await expect(
    details.getByText('Carries $111.09 from earlier invoices; this invoice is $111.09 of the $222.18 due', { exact: true }),
  ).toBeVisible();
  await expect(
    details.getByText('The $111.09 carried forward is bill 189900', { exact: true }),
  ).toBeVisible();

  await details.getByRole('button', { name: 'Create bill' }).click();
  await expect(page).toHaveURL(/\/bills\/[0-9a-f-]{36}$/);
  await expect(
    page.getByRole('main').getByText('The $111.09 carried forward is bill 189900', { exact: true }),
  ).toBeVisible();
  await expect(page.getByRole('main').getByText('$111.09').first()).toBeVisible();
});
