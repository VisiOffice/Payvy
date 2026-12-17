// Held customer funding and the `funding_counts` PO policy through the app:
// record held funding on a PO, verify "Held" displays distinctly on the PO,
// the bill, and the inbox, and configure `funding_counts` on the vendor.
import { expect, test, type Page } from '@playwright/test';
import { agent, vendor } from './api';

async function command(page: Page, name: string, input: object) {
  const r = await page.request.post(`/api/commands/${name}`, {
    headers: { 'x-payvy-client': 'web' },
    data: { mode: 'commit', input },
  });
  expect(r.ok(), await r.text()).toBe(true);
  return (await r.json()).result;
}

async function settingsEnabled(page: Page): Promise<boolean> {
  return (await command(page, 'po.settings', {}) as { enabled: boolean }).enabled;
}

test('held customer funding shows Held distinctly on PO, bill, and inbox, and funding_counts policy gates it', async ({ page }) => {
  test.setTimeout(90_000);
  await page.goto('/settings/purchase-orders');
  const toggle = page.getByRole('switch', { name: 'Use purchase orders', exact: true });
  if (!(await toggle.isChecked())) await toggle.click();
  await expect(toggle).toBeChecked();

  try {
    const v = await vendor('Pinecrest Hauling');
    await command(page, 'po.set_vendor_settings', {
      vendor_id: v,
      require_po: true,
      require_funding: true,
    });
    const created = await agent<{ id: string }>('po.create', {
      vendor_id: v,
      po_number: 'PO-HELD-UI',
      owner: 'robert',
      authorized_cents: 50_000,
    });
    await command(page, 'po.activate', { po_id: created.id });

    // Record `held` funding on the PO through the UI dialog.
    await page.goto('/purchase-orders');
    await page.getByRole('button', { name: 'PO-HELD-UI', exact: true }).click();
    await page.getByRole('button', { name: 'Record customer payment…' }).click();
    const dialog = page.getByRole('dialog');
    await dialog.getByLabel('Payment id (event key)').fill('auth-ui-1');
    await dialog.getByRole('combobox', { name: 'Funding level' }).click();
    await page.getByRole('option', { name: /Held/ }).click();
    await dialog.getByLabel('Received ($)').fill('500.00');
    await dialog.getByRole('button', { name: 'Record payment' }).click();
    await expect(dialog).not.toBeVisible();
    await expect(page.getByText('Held', { exact: true }).first()).toBeVisible();

    // Set `funding_counts: held` on the vendor's Purchase orders tab.
    await page.goto(`/vendors/${v}`);
    await page.getByRole('tab', { name: 'Purchase orders', exact: true }).click();
    await page.getByRole('combobox', { name: 'What customer funding counts' }).click();
    await page.getByRole('option', { name: /Held or settled/ }).click();
    await expect(
      page.getByRole('region', { name: 'Notifications' }).getByText('Matching policy saved'),
    ).toBeVisible();

    // Create a bill under the new `held` policy and match it to the held PO.
    const b = await agent<{ bill: { id: string } }>('bill.create', {
      vendor_id: v,
      invoice_number: 'HELD-UI-1',
      invoice_date: '2027-01-15',
      amount_cents: 50_000,
      po_number: 'PO-HELD-UI',
    });

    // Bill page shows "Held" distinctly and has no funding_not_verified exception.
    await page.goto(`/bills/${b.bill.id}`);
    await expect(page.getByText('Held', { exact: true }).first()).toBeVisible();
    await page.getByRole('tab', { name: /^Purchase orders/ }).click();
    await expect(page.getByText('Held', { exact: true }).last()).toBeVisible();
    await expect(page.getByText("Customer funding isn't recorded yet")).toHaveCount(0);

    // Waiting on you (inbox) shows "Held" badge on the waiting bill.
    await page.goto('/');
    const row = page.locator('tr', { hasText: 'HELD-UI-1' });
    await expect(row).toBeVisible();
    await expect(row.getByText('Held', { exact: true })).toBeVisible();

    // All bills list also shows "Held" distinctly.
    await page.goto('/bills');
    const billsRow = page.locator('tr', { hasText: 'HELD-UI-1' });
    await expect(billsRow).toBeVisible();
    await expect(billsRow.getByText('Held', { exact: true })).toBeVisible();
  } finally {
    await page.goto('/settings/purchase-orders');
    if (await toggle.isChecked()) await toggle.click();
    await expect(toggle).not.toBeChecked();
    await expect.poll(() => settingsEnabled(page)).toBe(false);
  }
});
