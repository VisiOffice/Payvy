import { expect, test, type Page } from '@playwright/test';
import fs from 'node:fs';
import { pdf } from './pdf';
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
    replace: true,
  });
  let id = '';
  try {
    const now = new Date();
    const day = (offset: number) =>
      new Date(Date.UTC(now.getUTCFullYear(), now.getUTCMonth(), now.getUTCDate() + offset))
        .toISOString()
        .slice(0, 10);
    const displayDay = (offset: number) => new Date(day(offset) + 'T12:00:00').toLocaleDateString('en-US', {
      month: 'short', day: 'numeric', year: 'numeric',
    });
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
    await dialog.getByLabel('First period starts').fill(displayDay(-31));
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
    await page.getByRole('button', {name: "I'll set it at the bank"}).click();
    const cardRow = page.getByRole('row').filter({ hasText: '••4242' });
    await expect(cardRow.getByRole('cell', { name: 'North warehouse', exact: true })).toBeVisible();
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
    const period = (start: number, end: number) => page.locator('section').filter({
      has: page.getByText(`${displayDay(start)} – ${displayDay(end)}`, { exact: true }),
    });
    for (const week of [0, 1]) {
      const slot = period(-31 + 7 * week, -25 + 7 * week);
      await expect(slot.getByRole('link', { name: 'WH-' + week, exact: true })).toBeVisible();
    }
    await expect(period(-17, -11).getByText('No purchase order for this period.')).toBeVisible();
    await expect(page.getByText('Missing invoice', { exact: true })).toHaveCount(0);
    fs.writeFileSync(TEST_CLOCK, day(0) + 'T00:01:00Z');
    await page.reload();
    await expect(page.getByText('Missing invoice', { exact: true })).toBeVisible();
    await expect(period(-17, -11).getByText('Missing invoice', { exact: true })).toBeVisible();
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

test('a filed invoice offers its grounded location and creates a site that matches the bill', async ({
  page,
}, info) => {
  const po = await agent<{ enabled: boolean }>('po.settings', {});
  const review = await agent<{ enabled: boolean; extraction_v2_enabled: boolean }>(
    'invoice_review.settings',
    {},
  );
  const v = await vendor('Harbor Equipment');
  const action = page.getByRole('button', { name: 'Create site from this invoice' });
  let created: string | undefined;
  try {
    if (!po.enabled) await person(page, 'po.configure', { enabled: true });
    if (review.enabled) await person(page, 'invoice_review.configure', { enabled: false });
    const order = await agent<{ id: string }>('po.create', {
      vendor_id: v,
      owner: 'robert',
      po_number: 'H-501',
      authorized_cents: 50000,
      service_address: '18 Harbor Rd.',
    });
    await person(page, 'po.activate', { po_id: order.id });
    const doc = await agent<{ id: string }>('document.upload', {
      filename: 'harbor-service.pdf',
      content_base64: pdf([
        'Harbor Equipment',
        'Invoice SITE-104',
        'Date 2026-11-11',
        'USD',
        'Service at 18 Harbor Road',
        'Location LOC-104',
        'PO LOC-104',
        'Disposal 2.5 ton 12.345 30.86',
        'Total 30.86',
      ]).toString('base64'),
    });
    await agent('document.extract', { document_id: doc.id });
    await page.goto(`/inbox/${doc.id}`);
    await expect(action).toHaveCount(0);
    await page.getByRole('button', { name: 'Create bill', exact: true }).click();
    await expect(page).toHaveURL(/\/bills\//);
    const billURL = page.url();
    await page.goto(`/inbox/${doc.id}`);
    await action.click();
    await expect(page.getByRole('dialog').getByLabel('Vendor reference')).toHaveValue('LOC-104');
    await page.getByRole('button', { name: 'Cancel', exact: true }).click();
    await page.goto(billURL + '?tab=purchase-orders');
    await action.click();
    const dialog = page.getByRole('dialog');
    await expect(dialog.getByLabel('Site name')).toHaveValue('');
    await expect(dialog.getByLabel('Service address')).toHaveValue('18 Harbor Road');
    await expect(dialog.getByLabel('Vendor reference')).toHaveValue('LOC-104');
    await expect(dialog.getByLabel('Expected amount')).toHaveValue('30.86');
    await expect(dialog.getByRole('combobox', { name: 'Expected invoice' })).toContainText('No expectation');
    await expect(dialog.getByRole('button', { name: 'Create site', exact: true })).toBeDisabled();
    for (const [width, scheme] of [
      [1280, 'light'],
      [390, 'dark'],
    ] as const) {
      await page.setViewportSize({ width, height: 850 });
      await page.emulateMedia({ colorScheme: scheme });
      const bounds = await dialog.boundingBox();
      expect(bounds!.x).toBeGreaterThanOrEqual(0);
      expect(bounds!.x + bounds!.width).toBeLessThanOrEqual(width);
      await page.screenshot({
        path: info.outputPath(`site-from-invoice-${scheme}.png`),
        animations: 'disabled',
      });
    }
    await dialog.getByLabel('Site name').fill('Harbor depot');
    await dialog.getByRole('button', { name: 'Create site', exact: true }).click();
    await expect(
      page
        .getByRole('region', { name: 'Notifications' })
        // The printed "PO LOC-104" names no PO, so the bill already matched H-501 by address.
        .getByText('Created Harbor depot. 1 purchase order joined. 0 waiting bills matched.'),
    ).toBeVisible();
    await expect(action).toHaveCount(0);
    const link = page.getByRole('link', { name: 'Harbor depot' });
    await expect(link).toBeVisible();
    created = (await link.getAttribute('href'))!.split('/').pop();
    const site = await agent<{ site: { expectation: unknown } }>('site.get', { site_id: created });
    expect(site.site.expectation).toBeNull();
    await page.goto(`/inbox/${doc.id}`);
    await expect(page.getByText('This document is a bill')).toBeVisible();
    await expect(action).toHaveCount(0);
  } finally {
    if (created) await agent('site.retire', { site_id: created, reason: 'End of test' });
    if (review.enabled)
      await person(page, 'invoice_review.configure', {
        enabled: review.enabled,
        extraction_v2_enabled: review.extraction_v2_enabled,
      });
    if (!po.enabled) await person(page, 'po.configure', { enabled: false });
  }
});
