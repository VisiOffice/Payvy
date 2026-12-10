// Vendor page tabs (Overview, Payment, Purchase orders, Workflow) and Bill
// page tabs (Details, Purchase orders, Activity), deep links, phone width with
// no side scroll, and untruncated action buttons.
import { expect, test, type Page } from '@playwright/test';
import { agent, bill, vendor } from './api';
import { pdfPages } from './pdf';

async function personCommand<T = unknown>(page: Page, command: string, input: object): Promise<T> {
  const res = await page.request.post(`/api/commands/${command}`, {
    headers: { 'x-payvy-client': 'web' },
    data: { mode: 'commit', input },
  });
  expect(res.ok(), await res.text()).toBeTruthy();
  return ((await res.json()) as { result: T }).result;
}

async function noSideScroll(page: Page) {
  const overflow = await page.evaluate(
    () => document.documentElement.scrollWidth - document.documentElement.clientWidth,
  );
  expect(overflow).toBeLessThanOrEqual(0);
}

test('vendor #workflow opens Workflow tab, and Add bank details link lands on Payment tab', async ({ page }) => {
  const name = `Tabs Deep Link Vendor ${Date.now()}`;
  const vendorId = await vendor(name);
  await personCommand(page, 'bank.connect', {
    provider: 'mercury',
    environment: 'sandbox',
    token: 'fake-mercury-token',
    replace: true,
  });
  try {
    // 1. /vendors/:id#workflow lands directly on the Workflow tab.
    await page.goto(`/vendors/${vendorId}#workflow`);
    // The tab list renders once the vendor has loaded; wait for the
    // page itself before asking about its tabs.
    await expect(page.getByRole('tab').first()).toBeVisible();
    const workflowTab = page.getByRole('tab', { name: /^Workflow/ });
    await expect(workflowTab).toHaveAttribute('aria-selected', 'true');
    await expect(page.getByRole('button', { name: 'Close editor', exact: true })).toBeVisible();

    // Switching tabs updates the URL query and leaves Workflow cleanly.
    await page.getByRole('tab', { name: 'Overview', exact: true }).click();
    await expect(page).toHaveURL(`/vendors/${vendorId}`);
    await expect(page.getByRole('heading', { name: 'Account numbers' })).toBeVisible();

    // 2. Bulk release dialog's "Add bank details" link lands on ?tab=payment.
    const billId = await bill({
      vendor_id: vendorId,
      invoice_number: 'LINK-PAY-1',
      invoice_date: '2026-11-10',
      amount_cents: 12_500,
    });
    await page.goto('/bills');
    await page.getByLabel('Search bills').fill(name);
    await page.getByRole('checkbox', { name: /invoice LINK-PAY-1$/ }).check();
    await page.getByRole('button', { name: 'Release…' }).click();
    const bulkDialog = page.getByRole('dialog');
    const bulkLink = bulkDialog.getByRole('link', { name: `Add bank details for ${name}` });
    await expect(bulkLink).toHaveAttribute('href', `/vendors/${vendorId}?tab=payment`);
    await bulkLink.click();
    await expect(page).toHaveURL(`/vendors/${vendorId}?tab=payment`);
    await expect(page.getByRole('tab', { name: /^Payment/ })).toHaveAttribute('aria-selected', 'true');
    await expect(page.getByRole('heading', { name: 'Paid to' })).toBeVisible();
    await expect(page.getByRole('heading', { name: 'Card on file' })).toBeVisible();
    await expect(page.getByRole('heading', { name: 'Auto-pay limit' })).toBeVisible();

    // 3. Single-bill release dialog's "Add bank details" link also lands on ?tab=payment.
    await page.goto(`/bills/${billId}`);
    await page.getByRole('button', { name: 'Pay…' }).click();
    const releaseDialog = page.getByRole('dialog');
    const singleLink = releaseDialog.getByRole('link', { name: `Add bank details for ${name}` });
    await expect(singleLink).toHaveAttribute('href', `/vendors/${vendorId}?tab=payment`);
    await singleLink.click();
    await expect(page).toHaveURL(`/vendors/${vendorId}?tab=payment`);
    await expect(page.getByRole('tab', { name: /^Payment/ })).toHaveAttribute('aria-selected', 'true');
  } finally {
    await personCommand(page, 'bank.disconnect', { provider: 'mercury' });
  }
});

test('uncovered bill shows amount on Purchase orders tab, Details line switches to it, and tabs fit a phone', async ({
  page,
}, info) => {
  const before = await agent<{ enabled: boolean }>('po.settings', {});
  if (!before.enabled) {
    await personCommand(page, 'po.configure', { enabled: true });
  }
  try {
    const meRes = await page.request.get('/auth/session', { headers: { 'x-payvy-client': 'web' } });
    const owner = ((await meRes.json()) as { person: { actor: string } }).person.actor;

    const v = await vendor(`Tabs PO Vendor ${Date.now()}`);
    await personCommand(page, 'po.set_vendor_settings', { vendor_id: v, require_po: true });
    const po = await personCommand<{ id: string }>(page, 'po.create', {
      vendor_id: v,
      po_number: 'PO-TAB-955',
      owner,
      authorized_cents: 150_000,
      service_address: '440 Oak Ave, Mesa AZ',
    });
    await personCommand(page, 'po.activate', { po_id: po.id });

    const doc = await agent<{ id: string }>('document.upload', {
      filename: `tabs-po-${Date.now()}.pdf`,
      content_base64: pdfPages([['TABS PO VENDOR', 'Invoice #TPO-1', 'Total $955.00', '440 Oak Ave']]).toString(
        'base64',
      ),
    });
    const created = await agent<{ bill: { id: string } }>('bill.create', {
      vendor_id: v,
      invoice_number: 'TPO-1',
      invoice_date: '2026-11-12',
      amount_cents: 95_500,
      document_id: doc.id,
    });
    const billId = created.bill.id;

    // Bill arrives on Details (does not auto-switch) with the uncovered amount on the PO tab.
    await page.goto(`/bills/${billId}`);
    await expect(page.getByRole('tab', { name: 'Details', exact: true })).toHaveAttribute('aria-selected', 'true');
    const poTab = page.getByRole('tab', { name: 'Purchase orders · $955.00 uncovered' });
    await expect(poTab).toBeVisible();
    await expect(page.getByText('$955.00 uncovered by purchase orders.')).toBeVisible();

    // Clicking the Details summary button switches to Purchase orders.
    await page.getByRole('button', { name: 'Review purchase orders', exact: true }).click();
    await expect(poTab).toHaveAttribute('aria-selected', 'true');
    await expect(page).toHaveURL(`/bills/${billId}?tab=purchase-orders`);

    // Reserve button must not be truncated at desktop split width or at 320px.
    const reserveBtn = page.getByRole('button', { name: /^Reserve/ }).first();
    await expect(reserveBtn).toBeVisible();
    for (const width of [1440, 320]) {
      await page.setViewportSize({ width, height: 844 });
      const truncated = await reserveBtn.evaluate((el) => el.scrollWidth > el.clientWidth + 1);
      expect(truncated, `Reserve button truncated at ${width}px`).toBe(false);
    }

    // Capture desktop + phone, light + dark screenshots of every Bill tab and verify zero side scroll.
    const setTheme = async (theme: 'light' | 'dark') => {
      await page.emulateMedia({ colorScheme: theme });
    };
    const billTabs: [string, RegExp][] = [
      ['details', /^Details$/],
      ['po', /^Purchase orders/],
      ['activity', /^Activity$/],
    ];
    for (const [vpName, width, height] of [
      ['desktop', 1440, 900],
      ['phone', 390, 844],
    ] as const) {
      await page.setViewportSize({ width, height });
      for (const theme of ['light', 'dark'] as const) {
        await setTheme(theme);
        for (const [slug, tabName] of billTabs) {
          const t = page.getByRole('tab', { name: tabName });
          await t.click();
          await expect(t).toHaveAttribute('aria-selected', 'true');
          if (vpName === 'phone') await noSideScroll(page);
          await page.screenshot({
            path: info.outputPath(`bill-${slug}-${vpName}-${theme}.png`),
            animations: 'disabled',
          });
        }
      }
    }
    await setTheme('light');

    // Reserve so Reverse… and Save example appear, and confirm neither truncates at 320px.
    await page.setViewportSize({ width: 320, height: 844 });
    const poTabBtn = page.getByRole('tab', { name: /^Purchase orders/ });
    await poTabBtn.click();
    await expect(poTabBtn).toHaveAttribute('aria-selected', 'true');
    await reserveBtn.click();
    const saveExampleBtn = page.getByRole('button', { name: 'Save example', exact: true });
    const reverseBtn = page.getByRole('button', { name: 'Reverse…', exact: true });
    await expect(saveExampleBtn).toBeVisible();
    await expect(reverseBtn).toBeVisible();
    expect(await saveExampleBtn.evaluate((el) => el.scrollWidth > el.clientWidth + 1)).toBe(false);
    expect(await reverseBtn.evaluate((el) => el.scrollWidth > el.clientWidth + 1)).toBe(false);
    await page.getByRole('button', { name: 'Skip', exact: true }).click();

    // Capture desktop + phone, light + dark screenshots of every Vendor tab and verify zero side scroll.
    await page.goto(`/vendors/${v}`);
    const vendorTabs: [string, RegExp][] = [
      ['overview', /^Overview$/],
      ['payment', /^Payment/],
      ['documents', /^Documents/],
      ['po', /^Purchase orders$/],
      ['workflow', /^Workflow/],
    ];
    for (const [vpName, width, height] of [
      ['desktop', 1440, 900],
      ['phone', 390, 844],
    ] as const) {
      await page.setViewportSize({ width, height });
      for (const theme of ['light', 'dark'] as const) {
        await setTheme(theme);
        for (const [slug, tabName] of vendorTabs) {
          const t = page.getByRole('tab', { name: tabName });
          await t.click();
          await expect(t).toHaveAttribute('aria-selected', 'true');
          if (vpName === 'phone') await noSideScroll(page);
          await page.screenshot({
            path: info.outputPath(`vendor-${slug}-${vpName}-${theme}.png`),
            animations: 'disabled',
          });
        }
      }
    }
    await setTheme('light');
  } finally {
    if (!before.enabled) {
      await personCommand(page, 'po.configure', { enabled: false });
    }
  }
});
