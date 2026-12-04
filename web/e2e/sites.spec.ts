import { expect, test, type Page } from '@playwright/test';
import fs from 'node:fs';
import { TEST_CLOCK } from './env';
import { agent, vendor } from './api';

async function person(page: Page, command: string, input: object) {
  const res = await page.request.post('/api/commands/' + command, {
    headers: { 'x-payvy-client': 'web' },
    data: { mode: 'commit', input },
  });
  expect(res.ok(), await res.text()).toBeTruthy();
}
test('a site keeps its card across periods and shows the invoice that is missing', async ({ page }, info) => {
  test.setTimeout(90_000);
  const v = await vendor('Harbor Services');
  const settings = await agent<{ enabled: boolean }>('po.settings', {});
  if (!settings.enabled) await person(page, 'po.configure', { enabled: true });
  await person(page, 'bank.connect', {
    provider: 'mercury',
    environment: 'sandbox',
    token: 'fake-mercury-token',
  });
  let id = '';
  try {
    const now = new Date();
    const day = (offset: number) =>
      new Date(Date.UTC(now.getUTCFullYear(), now.getUTCMonth(), now.getUTCDate() + offset))
        .toISOString()
        .slice(0, 10);
    await page.goto(`/vendors/${v}?tab=sites`);
    await page.getByRole('button', { name: 'New site' }).click();
    const dialog = page.getByRole('dialog');
    await dialog.getByLabel('Site name').fill('North warehouse');
    await dialog.getByLabel('Service address').fill('18 Harbor Road');
    await dialog.getByLabel('Vendor reference').fill('WH-18');
    await dialog.getByRole('combobox', { name: 'Expected invoice' }).click();
    await page.getByRole('option', { name: 'Every set number of days', exact: true }).click();
    await dialog.getByLabel('Days per period').fill('7');
    await dialog.getByLabel('Expected amount').fill('99.00');
    await dialog
      .getByLabel('First period starts')
      .fill(
        new Date(day(-31) + 'T12:00:00').toLocaleDateString('en-US', {
          month: 'short',
          day: 'numeric',
          year: 'numeric',
        }),
      );
    await dialog.getByRole('button', { name: 'Create site' }).click();
    const site = page.getByRole('link', { name: 'North warehouse' });
    await expect(site).toBeVisible();
    id = (await site.getAttribute('href'))!.split('/').pop()!;
    await page.goto(`/vendors/${v}?tab=payment`);
    await page.getByRole('button', { name: 'Link a card…' }).click();
    await page.getByRole('combobox', { name: 'Card at the bank' }).click();
    await page.getByRole('option', { name: /4242/ }).click();
    await page.getByRole('combobox', { name: 'This card is for' }).click();
    await page.getByRole('option', { name: 'Specific sites' }).click();
    await page.getByRole('combobox', { name: 'Sites', exact: true }).click();
    await page.getByRole('option', { name: 'North warehouse' }).click();
    await page.keyboard.press('Escape');
    await page.getByRole('button', { name: 'Link card', exact: true }).click();
    await expect(page.getByRole('definition').filter({ hasText: 'North warehouse' })).toBeVisible();
    for (const week of [0, 1]) {
      const number = 'WH-PO-' + week;
      const p = await agent<{ id: string; site_id: string }>('po.create', {
        vendor_id: v,
        owner: 'robert',
        po_number: number,
        authorized_cents: 9900,
        service_address: '18 Harbor Rd.',
        period_start: day(-31 + 7 * week),
        period_end: day(-25 + 7 * week),
      });
      expect(p.site_id).toBe(id);
      await person(page, 'po.activate', { po_id: p.id });
      const b = await agent<{ bill: { id: string } }>('bill.create', {
        vendor_id: v,
        invoice_number: 'WH-' + week,
        invoice_date: day(-30 + 7 * week),
        amount_cents: 9900,
        po_number: number,
      });
      const detail = await agent<{ card_on_file: { card: { last_four: string } } }>('bill.get', {
        bill_id: b.bill.id,
      });
      expect(detail.card_on_file.card.last_four).toBe('4242');
    }
    // The third seven-day period ended eleven days before today. Cross the exact
    // ten-day grace boundary on the server, while reading the same saved history.
    fs.writeFileSync(TEST_CLOCK, day(-1) + 'T23:59:00Z');
    await page.goto(`/vendors/${v}/sites/${id}`);
    for (const m of [0, 1])
      await expect(page.getByRole('link', { name: 'WH-' + m, exact: true })).toBeVisible();
    await expect(page.getByText('Missing invoice', { exact: true })).toHaveCount(0);
    fs.writeFileSync(TEST_CLOCK, day(0) + 'T00:01:00Z');
    await page.reload();
    await expect(page.getByText('Missing invoice', { exact: true })).toBeVisible();
    for (const [width, scheme] of [
      [1280, 'light'],
      [390, 'dark'],
    ] as const) {
      await page.setViewportSize({ width, height: 850 });
      await page.emulateMedia({ colorScheme: scheme });
      expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
      await page.screenshot({ path: info.outputPath('sites-' + scheme + '.png') });
    }
  } finally {
    fs.rmSync(TEST_CLOCK, { force: true });
    if (id) await agent('site.retire', { site_id: id, reason: 'End of test' });
    await person(page, 'bank.disconnect', { provider: 'mercury' });
    if (!settings.enabled) await person(page, 'po.configure', { enabled: false });
  }
});
