// The period_rule policy on the vendor's Purchase orders tab: two
// per-period POs, two rent-in-advance bills, each landing on its own PO.
import { expect, test, type Page } from '@playwright/test';
import { agent, vendor } from './api';

async function command(page: Page, name: string, input: object) {
  const r = await page.request.post(`/api/commands/${name}`, { headers: { 'x-payvy-client': 'web' }, data: { mode: 'commit', input } });
  expect(r.ok(), await r.text()).toBe(true);
  return (await r.json()).result;
}

test('nearest_start puts each rent bill on its own period', async ({ page }) => {
  test.setTimeout(90_000);
  await page.goto('/settings/purchase-orders');
  const toggle = page.getByRole('switch', { name: 'Use purchase orders', exact: true });
  if (!(await toggle.isChecked())) await toggle.click();
  await expect(toggle).toBeChecked();
  try {
    const v = await vendor('Period Rent Co');
    for (const [number, start, end] of [
      ['PO-PRD-15', '2026-11-03', '2026-11-30'],
      ['PO-PRD-16', '2026-12-01', '2026-12-28'],
    ] as const) {
      const created = await agent<{ id: string }>('po.create', {
        vendor_id: v, po_number: number, owner: 'robert', authorized_cents: 9_900,
        service_address: '1 Site Rd, Springfield', period_start: start, period_end: end,
      });
      await command(page, 'po.activate', { po_id: created.id });
    }

    // Set the policy on the vendor's Purchase orders tab.
    await page.goto(`/vendors/${v}`);
    await page.getByRole('tab', { name: 'Purchase orders', exact: true }).click();
    await page.getByRole('combobox', { name: 'Which period a bill belongs to' }).click();
    await page.getByRole('option', { name: /period starting nearest/ }).click();
    await expect(page.getByRole('region', { name: 'Notifications' }).getByText('Matching policy saved')).toBeVisible();

    const bNov = await agent<{ bill: { id: string } }>('bill.create', {
      vendor_id: v, invoice_number: 'PRD-NOV', invoice_date: '2026-11-05', amount_cents: 9_900,
      service_address: '1 Site Rd, Springfield',
    });
    const bDec = await agent<{ bill: { id: string } }>('bill.create', {
      vendor_id: v, invoice_number: 'PRD-DEC', invoice_date: '2026-11-25', amount_cents: 9_900,
      service_address: '1 Site Rd, Springfield',
    });

    for (const [billId, poNumber] of [[bNov.bill.id, 'PO-PRD-15'], [bDec.bill.id, 'PO-PRD-16']] as const) {
      await page.goto(`/bills/${billId}`);
      await page.getByRole('tab', { name: /^Purchase orders/ }).click();
      await expect(page.getByText(new RegExp(poNumber)).first()).toBeVisible();
      await expect(page.getByText(/out of period/i)).toHaveCount(0);
    }
  } finally {
    await page.goto('/settings/purchase-orders');
    if (await toggle.isChecked()) await toggle.click();
    await expect(toggle).not.toBeChecked();
  }
});
