import { expect, test, type Page } from '@playwright/test';
import { agent, bill, vendor } from './api';
import { pdfPages } from './pdf';

// What only a person may do (turn POs on, set a vendor's PO rule) goes
// through the signed-in session; the rest is set up as an agent would.
async function command(page: Page, name: string, input: object) {
  const r = await page.request.post(`/api/commands/${name}`, { headers: { 'x-payvy-client': 'web' }, data: { mode: 'commit', input } });
  expect(r.ok(), await r.text()).toBe(true);
  return (await r.json()).result;
}

const poNav = (page: Page) => page.locator('a[href="/purchase-orders"]');

test('an admin turns purchase orders on, a bill is matched to one, and turning them off hides it all', async ({ page }, info) => {
  await page.goto('/');
  await expect(page.getByRole('heading', { name: 'Waiting on you', exact: true })).toBeVisible();
  // Off by default: no Purchase orders in the workspace nav.
  await expect(poNav(page)).toHaveCount(0);

  await page.goto('/settings/purchase-orders');
  await expect(page.getByRole('heading', { name: 'Purchase orders', exact: true })).toBeVisible();
  const toggle = page.getByRole('switch', { name: 'Use purchase orders', exact: true });
  await expect(toggle).not.toBeChecked();
  await toggle.click();
  await expect(toggle).toBeChecked();
  await expect(page.getByText(/Last changed by robert/)).toBeVisible();
  await page.screenshot({ path: info.outputPath('po-settings.png'), fullPage: true });
  // Settings has its own nav; back in the app, Purchase orders is there now.
  await page.getByRole('link', { name: 'Back to app' }).click();
  await expect(poNav(page)).toHaveCount(1);

  let id = '';
  try {
    // A vendor whose bills need a PO, a draft PO an agent made, and a bill.
    const v = await vendor('PO Test Hauler');
    await command(page, 'po.set_vendor_settings', { vendor_id: v, require_po: true });
    await agent('po.create', { vendor_id: v, po_number: 'PO-E2E-1', owner: 'robert', authorized_cents: 100_000 });
    id = await bill({ vendor_id: v, invoice_number: 'PO-E2E-INV', invoice_date: '2026-11-10', amount_cents: 40_000 });

    // A person activates the PO in the app.
    await poNav(page).click();
    await expect(page.getByRole('heading', { name: 'Purchase orders', exact: true })).toBeVisible();
    await page.getByRole('button', { name: 'PO-E2E-1', exact: true }).click();
    await page.getByRole('button', { name: 'Activate', exact: true }).click();
    await expect(page.getByText('PO-E2E-1 is active').first()).toBeVisible();

    // The bill can't be paid until it is matched; reserving clears it.
    await page.goto(`/bills/${id}`);
    await page.getByRole('tab', { name: /^Purchase orders/ }).click();
    await expect(page.getByText('Needs a purchase order')).toBeVisible();
    await page.getByRole('button', { name: /^Reserve against / }).click();
    await expect(page.getByText('Reserved against the purchase order').first()).toBeVisible();
    await expect(page.getByText('Needs a purchase order')).toHaveCount(0);
    const matched = page.getByRole('region', { name: 'Matched purchase orders' });
    await expect(matched).toContainText('PO-E2E-1');
    await expect(matched).toContainText('$400.00');
    await expect(matched.getByText('Reserved', { exact: true })).toBeVisible();

    // Closed with the reservation standing: nothing is shown available,
    // and what is reserved still is.
    const po = (await command(page, 'po.list', {})).purchase_orders.find((p: { po_number: string }) => p.po_number === 'PO-E2E-1');
    await command(page, 'po.close', { po_id: po.id, reason: 'fulfilled' });
    await poNav(page).click();
    await page.getByRole('button', { name: 'PO-E2E-1', exact: true }).click();
    await expect(page.getByText(/Reserved \$400\.00 · Consumed \$0\.00 · Nothing available \(closed\)/)).toBeVisible();
    await expect(page.getByText(/Available \$600\.00/)).toHaveCount(0);
  } finally {
    // Turning them off hides the nav and the bill's PO section.
    await page.goto('/settings/purchase-orders');
    const off = page.getByRole('switch', { name: 'Use purchase orders', exact: true });
    await expect(off).toBeChecked();
    await off.click();
    await expect(off).not.toBeChecked();
    // The switch shows off before the save lands; wait for the server
    // to agree, or the next page can still read features as on.
    await expect.poll(async () => {
      const r = await page.request.post('/api/commands/po.settings', { headers: { 'x-payvy-client': 'web' }, data: { mode: 'commit', input: {} } });
      return ((await r.json()) as { result: { enabled: boolean } }).result.enabled;
    }).toBe(false);
  }
  await page.getByRole('link', { name: 'Back to app' }).click();
  await expect(poNav(page)).toHaveCount(0);
  await page.goto(`/bills/${id}`);
  await expect(page.getByText('PO-E2E-INV').first()).toBeVisible();
  await expect(page.getByRole('tab', { name: /^Purchase orders/ })).toHaveCount(0);
});

test('the settings page fits a phone', async ({ page }, info) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await page.goto('/settings/purchase-orders');
  await expect(page.getByRole('switch', { name: 'Use purchase orders', exact: true })).toBeVisible();
  const overflow = await page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth);
  expect(overflow).toBeLessThanOrEqual(0);
  await page.screenshot({ path: info.outputPath('po-settings-390.png'), fullPage: true });
});

test("a vendor's PO rules are set on its page and persist", async ({ page }) => {
  await page.goto('/');
  await expect(page.getByRole('heading', { name: 'Waiting on you', exact: true })).toBeVisible();
  await page.goto('/settings/purchase-orders');
  const toggle = page.getByRole('switch', { name: 'Use purchase orders', exact: true });
  if (!(await toggle.isChecked())) await toggle.click();
  await expect(toggle).toBeChecked();

  const v = await vendor('PO Settings Vendor');
  await page.goto(`/vendors/${v}`);
  await page.getByRole('tab', { name: 'Purchase orders', exact: true }).click();
  const requireSwitch = page.getByRole('switch', { name: 'Bills from this vendor require a PO', exact: true });
  await expect(requireSwitch).not.toBeChecked();
  await requireSwitch.click();
  await expect(page.getByText('PO settings saved').first()).toBeVisible();
  await page.getByLabel('Overage cap ($)', { exact: true }).fill('25');
  await page.getByLabel('Overage cap (%)', { exact: true }).fill('5');
  // The toast from the switch may still be showing, so wait for this save's
  // own answer before asking the server what it holds.
  const saved = page.waitForResponse(
    (r) => r.url().endsWith('/api/commands/po.set_vendor_settings') && r.request().postData()?.includes('2500') === true,
  );
  await page.getByRole('button', { name: 'Save caps', exact: true }).click();
  expect((await saved).ok()).toBe(true);

  // The server agrees, and a reload shows the same values.
  const settings = await command(page, 'po.vendor_settings', { vendor_id: v });
  expect(settings).toMatchObject({ require_po: true, overage_cents_cap: 2500, overage_percent_bp: 500 });
  await page.reload();
  await expect(page.getByRole('switch', { name: 'Bills from this vendor require a PO', exact: true })).toBeChecked();
  await expect(page.getByLabel('Overage cap ($)', { exact: true })).toHaveValue('25.00');
  await expect(page.getByLabel('Overage cap (%)', { exact: true })).toHaveValue('5');

  // The funding switch shows what the server holds, and turns off again.
  const funding = page.getByRole('switch', { name: 'Wait for the customer to fund the bill', exact: true });
  await expect(funding).not.toBeChecked();
  const on = page.waitForResponse((r) => r.url().endsWith('/api/commands/po.set_vendor_settings'));
  await funding.click();
  expect((await on).ok()).toBe(true);
  expect(await command(page, 'po.vendor_settings', { vendor_id: v })).toMatchObject({ require_funding: true });
  await page.reload();
  await expect(funding).toBeChecked();
  const off = page.waitForResponse((r) => r.url().endsWith('/api/commands/po.set_vendor_settings'));
  await funding.click();
  expect((await off).ok()).toBe(true);
  expect(await command(page, 'po.vendor_settings', { vendor_id: v })).toMatchObject({ require_funding: false, require_po: true });
  await page.reload();
  await expect(funding).not.toBeChecked();
});

test('candidate POs sort fitting period first, show each address, and reserve whole bill in one click', async ({ page }, info) => {
  test.setTimeout(90_000);
  const before = await agent<{ enabled: boolean }>('po.settings', {});
  if (!before.enabled) {
    await command(page, 'po.configure', { enabled: true });
  }
  try {
    const v = await vendor('Site Storage Co');
    await command(page, 'po.set_vendor_settings', { vendor_id: v, require_po: true });

    // Create 3 active POs at the exact same address, with the out-of-period ones first
    // so sorting puts the fitting November period at the top.
    const address = '742 Evergreen Terrace, Springfield, IL 62704';
    for (const [num, start, end, cents] of [
      ['PO-SITE-2026-10-P14', '2026-10-06', '2026-11-02', 9_900],
      ['PO-SITE-2026-12-P16', '2026-12-01', '2026-12-28', 9_900],
      ['PO-SITE-2026-11-P15', '2026-11-03', '2026-11-30', 9_900],
    ] as const) {
      const created = await agent<{ id: string }>('po.create', {
        vendor_id: v,
        po_number: num,
        owner: 'robert',
        authorized_cents: cents,
        service_address: address,
        period_start: start,
        period_end: end,
      });
      await command(page, 'po.activate', { po_id: created.id });
    }

    // Upload a PDF invoice so the bill renders in its real ~440px split side column.
    const doc1 = await agent<{ id: string }>('document.upload', {
      filename: `site-nov-${Date.now()}.pdf`,
      content_base64: pdfPages([
        ['SITE STORAGE CO', 'Invoice #SITE-1101', 'Date: Nov 10, 2026', 'Monthly rental', 'Total: $99.00'],
      ]).toString('base64'),
    });
    const b1 = await agent<{ bill: { id: string } }>('bill.create', {
      vendor_id: v,
      invoice_number: 'SITE-1101',
      invoice_date: '2026-11-10',
      amount_cents: 9_900,
      document_id: doc1.id,
    });

    await page.setViewportSize({ width: 1440, height: 900 });
    await page.emulateMedia({ colorScheme: 'dark' });
    await page.goto(`/bills/${b1.bill.id}`);
    await page.getByRole('tab', { name: /^Purchase orders/ }).click();

    const available = page.getByRole('region', { name: 'Available purchase orders' });
    await expect(available).toBeVisible();

    // Each row shows its full service address.
    await expect(available.locator('.payvy-po-row-primary').filter({hasText: address})).toHaveCount(3);

    // Fitting period is listed first; the other two carry "Outside its period".
    const rows = available.locator('.payvy-po-row');
    await expect(rows).toHaveCount(3);
    await expect(rows.nth(0)).toContainText('Nov 3 – Nov 30, 2026');
    await expect(rows.nth(0)).toContainText('In period');
    await expect(rows.nth(1)).toContainText('Oct 6 – Nov 2, 2026');
    await expect(rows.nth(1)).toContainText('Outside its period');
    await expect(rows.nth(2)).toContainText('Dec 1 – Dec 28, 2026');
    await expect(rows.nth(2)).toContainText('Outside its period');

    await page.screenshot({ path: info.outputPath('po-tab-unmatched-dark.png'), animations: 'disabled' });
    await page.emulateMedia({ colorScheme: 'light' });
    await page.screenshot({ path: info.outputPath('po-tab-unmatched-light.png'), animations: 'disabled' });
    await page.emulateMedia({ colorScheme: 'dark' });

    // Clicking Reserve on the first row reserves the whole bill without needing an amount box.
    await rows.nth(0).getByRole('button', { name: 'Reserve against PO-SITE-2026-11-P15' }).click();
    await expect(page.getByText('Reserved against the purchase order').first()).toBeVisible();
    await expect(page.getByRole('button', { name: 'Save example' })).toHaveCount(0);

    const coverage = page.getByRole('region', { name: 'Coverage' });
    await expect(coverage).toContainText('Covered in full');
    await expect(coverage).toContainText('$99.00');
    const matched = page.getByRole('region', { name: 'Matched purchase orders' });
    await expect(matched).toContainText('PO-SITE-2026-11-P15');
    await expect(matched).toContainText('$99.00');
    await expect(matched.getByText('Reserved', { exact: true })).toBeVisible();

    await page.screenshot({ path: info.outputPath('po-tab-matched-dark.png'), animations: 'disabled' });

    // Partly covered bill with an exception (bill is $150, only $99 PO remains on a second vendor).
    const v2 = await vendor('Partial Cover Co');
    await command(page, 'po.set_vendor_settings', { vendor_id: v2, require_po: true });
    const partialPo = await agent<{ id: string }>('po.create', {
      vendor_id: v2,
      po_number: 'PO-PART-2026-11',
      owner: 'robert',
      authorized_cents: 9_900,
      service_address: '880 Harbor Way, Long Beach, CA',
      period_start: '2026-11-01',
      period_end: '2026-11-30',
    });
    await command(page, 'po.activate', { po_id: partialPo.id });
    const doc2 = await agent<{ id: string }>('document.upload', {
      filename: `partial-${Date.now()}.pdf`,
      content_base64: pdfPages([
        ['PARTIAL COVER CO', 'Invoice #PART-1', 'Date: Nov 12, 2026', 'Total: $150.00'],
      ]).toString('base64'),
    });
    const b2 = await agent<{ bill: { id: string } }>('bill.create', {
      vendor_id: v2,
      invoice_number: 'PART-1',
      invoice_date: '2026-11-12',
      amount_cents: 15_000,
      document_id: doc2.id,
    });
    const prev = await page.request.post('/api/commands/po.match_apply', {
      headers: { 'x-payvy-client': 'web' },
      data: { mode: 'preview', input: { bill_id: b2.bill.id, allocations: [{ po_id: partialPo.id, amount_cents: 9_900 }] } },
    });
    const tok = (await prev.json()).confirm_token as string;
    const app = await page.request.post('/api/commands/po.match_apply', {
      headers: { 'x-payvy-client': 'web' },
      data: { mode: 'commit', confirm_token: tok, input: { bill_id: b2.bill.id, allocations: [{ po_id: partialPo.id, amount_cents: 9_900 }] } },
    });
    expect(app.ok(), await app.text()).toBe(true);

    await page.goto(`/bills/${b2.bill.id}`);
    await page.getByRole('tab', { name: /^Purchase orders/ }).click();
    await expect(page.getByRole('region', { name: 'Coverage' })).toContainText('Partly covered');
    await expect(page.getByText('Exceeds available PO amount')).toBeVisible();
    await expect(page.getByText('$51.00 of this bill is not covered by a PO')).toBeVisible();
    await expect(page.getByRole('region', { name: 'Matched purchase orders' })).toContainText('Nov 1 – Nov 30, 2026');

    await page.screenshot({ path: info.outputPath('po-tab-partly-covered-dark.png'), animations: 'disabled' });
    await page.emulateMedia({ colorScheme: 'light' });
  } finally {
    if (!before.enabled) {
      await command(page, 'po.configure', { enabled: false });
    }
  }
});
