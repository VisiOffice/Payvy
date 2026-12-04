// End-to-end custom fields flow: define a choice field for bills in Settings,
// set it on a bill, filter the bills list by it, retire the field, and verify
// the stored value remains shown read-only on the bill.
import { expect, test } from '@playwright/test';
import { bill, vendor } from './api';

test('admin defines a choice field, sets it on a bill, filters bills, and retires it read-only', async ({ page }) => {
  const v = await vendor('Canyon Civil Works');
  const billEng = await bill({
    vendor_id: v,
    invoice_number: 'CF-ENG-101',
    invoice_date: '2026-11-10',
    amount_cents: 12_500,
  });
  await bill({
    vendor_id: v,
    invoice_number: 'CF-OPS-102',
    invoice_date: '2026-11-11',
    amount_cents: 24_000,
  });

  // 1. Define a choice field for bills in Settings > Custom fields.
  await page.goto('/settings/custom-fields');
  await expect(page.getByRole('heading', { name: 'Custom fields', level: 1 })).toBeVisible();

  await page.getByLabel('Label').fill('Cost centre');
  await expect(page.getByLabel('Key')).toHaveValue('cost_centre');

  // Switch Kind selector to Choice.
  await page.getByRole('combobox', { name: 'Kind' }).click();
  await page.getByRole('option', { name: 'Choice', exact: true }).click();

  await page.getByLabel('Choice value').fill('Engineering');
  await page.getByRole('button', { name: 'Add choice' }).click();
  await page.getByLabel('Choice value').fill('Operations');
  await page.getByRole('button', { name: 'Add choice' }).click();

  await page.getByRole('button', { name: 'Define field' }).click();
  await expect(page.getByText('Live fields (1)')).toBeVisible();
  await expect(page.getByText('cost_centre', { exact: true })).toBeVisible();

  // 2. Open the bill and set Cost centre = Engineering in place.
  await page.goto(`/bills/${billEng}`);
  await expect(page.getByRole('heading', { name: 'Details', level: 2 })).toBeVisible();
  await page.getByRole('button', { name: 'Edit details' }).click();

  await page.getByRole('combobox', { name: 'Cost centre' }).click();
  await page.getByRole('option', { name: 'Engineering', exact: true }).click();
  await page.getByRole('button', { name: 'Save details' }).click();
  await expect(page.getByRole('button', { name: 'Edit details' })).toBeVisible();
  await expect(page.getByText('Engineering', { exact: true })).toBeVisible();

  // 3. Filter All bills by Cost centre = Engineering and verify chip + filtered results.
  await page.goto('/bills');
  await expect(page.getByRole('link', { name: 'CF-ENG-101' })).toBeVisible();
  await expect(page.getByRole('link', { name: 'CF-OPS-102' })).toBeVisible();

  await page.locator('.payvy-bill-filter-buttons').getByRole('button', { name: 'Cost centre' }).click();
  await page.getByLabel('Engineering').check();
  await page.getByRole('button', { name: 'Apply filters' }).click();

  await expect(page.getByText('Cost centre: Engineering')).toBeVisible();
  await expect(page.getByRole('link', { name: 'CF-ENG-101' })).toBeVisible();
  await expect(page.getByRole('link', { name: 'CF-OPS-102' })).toHaveCount(0);

  // 4. Retire the field in Settings > Custom fields.
  await page.goto('/settings/custom-fields');
  await expect(page.getByText('Live fields (1)')).toBeVisible();
  await page.getByRole('button', { name: 'Retire' }).click();
  await expect(page.getByText('Retired fields (1)')).toBeVisible();

  // 5. Reload the bill: stored value is still shown read-only with a Retired badge.
  await page.goto(`/bills/${billEng}`);
  await expect(page.getByRole('heading', { name: 'Details', level: 2 })).toBeVisible();
  await expect(page.getByText('Engineering', { exact: true })).toBeVisible();
  await expect(page.getByText('Retired', { exact: true })).toBeVisible();
  await expect(page.getByRole('button', { name: 'Edit details' })).toHaveCount(0);
});
