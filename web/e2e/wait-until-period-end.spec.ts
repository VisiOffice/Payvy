// End-to-end wait_until (po_period_end) flow: add the step in the workflow
// builder, save through workflow.propose + workflow.accept, see a matched bill
// held with the date on its page and in All bills, move the test clock past
// the period end, and see the bill become ready without running any command.
import fs from 'node:fs';
import { expect, test, type Page } from '@playwright/test';
import { agent, vendor } from './api';
import { TEST_CLOCK } from './env';

const toast = (page: Page, text: string | RegExp) =>
  page.getByRole('region', { name: 'Notifications' }).getByText(text);

const node = (page: Page, text: string | RegExp) =>
  page.getByRole('list', { name: 'Workflow being edited' }).locator('.payvy-wf-node').filter({ hasText: text });

function utcDay(offsetDays: number): string {
  const d = new Date();
  d.setUTCDate(d.getUTCDate() + offsetDays);
  return d.toISOString().slice(0, 10);
}

function shortDate(iso: string): string {
  const d = new Date(`${iso}T00:00:00`);
  return d.toLocaleDateString('en-US', { month: 'short', day: 'numeric' });
}

test('workflow builder adds wait_until po_period_end, holds bill with date, and lifts when clock moves', async ({
  page,
}) => {
  const prevSettings = await agent<{ enabled: boolean }>('po.settings', {});
  const periodStart = utcDay(-14);
  const periodEnd = utcDay(0);
  const readyDay = utcDay(1);
  const expectedWait = `Waiting until ${shortDate(readyDay)}, after the period ends`;

  fs.writeFileSync(TEST_CLOCK, `${periodEnd}T12:00:00Z`);
  try {
    if (!prevSettings.enabled) {
      await page.goto('/settings/purchase-orders');
      const toggle = page.getByRole('switch', { name: /Purchase orders/i });
      if (!(await toggle.isChecked())) {
        await toggle.click();
        await expect(toggle).toBeChecked();
      }
    }

    const vendorId = await vendor('Desert Container Rentals');

    // 1. Add wait_until (po_period_end) in the vendor's workflow builder and save.
    await page.goto(`/vendors/${vendorId}#workflow`);
    await page.getByRole('button', { name: /Add a step before Payment released by anyone/ }).click();
    await page.getByRole('menuitem', { name: /Wait until/ }).click();

    await expect(node(page, /Wait until the purchase order's period has ended/)).toBeVisible();
    await page.getByLabel('Why the change').fill('Hold container bills until the rental period ends');
    await page.getByRole('button', { name: 'Save', exact: true }).click();
    await expect(toast(page, /New bills from Desert Container Rentals follow this workflow/)).toBeVisible();

    // 2. Create and activate a PO ending today (periodEnd), and a bill matched to it.
    await agent<{ id: string }>('po.create', {
      vendor_id: vendorId,
      po_number: 'PO-RENT-DEC',
      owner: 'robert',
      authorized_cents: 100_000,
      period_start: periodStart,
      period_end: periodEnd,
    });
    await page.goto('/purchase-orders');
    await page.getByRole('button', { name: 'PO-RENT-DEC', exact: true }).click();
    await page.getByRole('button', { name: 'Activate', exact: true }).click();
    await expect(toast(page, /PO-RENT-DEC is active/)).toBeVisible();

    const created = await agent<{ bill: { id: string } }>('bill.create', {
      vendor_id: vendorId,
      invoice_number: 'CR-DEC-1',
      invoice_date: periodStart,
      amount_cents: 35_000,
      po_number: 'PO-RENT-DEC',
    });
    const billId = created.bill.id;

    // 3. On periodEnd: bill page and All bills both show "Waiting until <readyDay>, after the period ends".
    await page.goto(`/bills/${billId}`);
    await expect(page.getByText(expectedWait)).toBeVisible();
    await expect(page.getByRole('button', { name: 'Pay…' })).toHaveCount(0);

    await page.goto('/bills');
    const row = page.getByRole('row', { name: /CR-DEC-1/ });
    await expect(row.getByText(expectedWait)).toBeVisible();

    // 4. Move the clock past period end (readyDay 00:01Z) with NO command run -> bill is ready!
    fs.writeFileSync(TEST_CLOCK, `${readyDay}T00:01:00Z`);
    await page.goto(`/bills/${billId}`);
    await expect(page.getByText('Ready to pay', { exact: true })).toBeVisible();
    await expect(page.getByRole('button', { name: 'Pay…' })).toBeVisible();
  } finally {
    fs.rmSync(TEST_CLOCK, { force: true });
    if (!prevSettings.enabled) {
      await page.goto('/settings/purchase-orders');
      const toggle = page.getByRole('switch', { name: /Purchase orders/i });
      if (await toggle.isChecked()) {
        await toggle.click();
        await expect(toggle).not.toBeChecked();
      }
    }
  }
});
