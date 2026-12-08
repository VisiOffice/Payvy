import { expect, test } from '@playwright/test';
import { agent, bill, vendor } from './api';
import { pdfPages } from './pdf';

test('record a bundled memo, apply it, review it before paying, remove it and void it', async ({ page }) => {
  test.setTimeout(90_000);
  const name = 'Saffron Spool Works';
  const vendorId = await vendor(name);
  const first = await bill({ vendor_id: vendorId, invoice_number: 'SS-31', invoice_date: '2026-11-01', amount_cents: 10000 });
  const second = await bill({ vendor_id: vendorId, invoice_number: 'SS-32', invoice_date: '2026-11-02', amount_cents: 1200 });
  const doc = await agent<{ id: string }>('document.upload', {
    filename: 'statement-and-memo.pdf',
    content_base64: pdfPages([['Statement', name, 'SS-31 $100.00'], ['Credit memo CM-19', name, 'Invoice SS-31', 'Credit $25.00']]).toString('base64'),
  });
  await agent('document.submit_reading', { document_id: doc.id, again: true, reading: {
    kind: 'statement', vendor_name: name, currency: 'USD', lines: [],
    page_kinds: [{ page: 1, kind: 'statement' }, { page: 2, kind: 'credit_memo' }],
    credit_memos: [{ pages: [2], credit_number: 'CM-19', credit_date: '2026-11-05', total: '(25.00)', names_invoice_number: 'SS-31' }],
  } });

  await page.goto(`/inbox/${doc.id}`);
  await page.getByRole('button', { name: 'Record credit' }).click();
  const dialog = page.getByRole('dialog');
  await expect(dialog.getByRole('button', { name: `Vendor ${name}`, exact: true })).toBeVisible();
  await expect(dialog.getByLabel('Credit number')).toHaveValue('CM-19');
  await expect(dialog.getByLabel('Amount', { exact: false })).toHaveValue('25.00');
  await expect(dialog.getByLabel(/Invoice number named/)).toHaveValue('SS-31');
  await dialog.getByRole('button', { name: 'Record credit' }).click();
  const recorded = page.getByRole('link', { name: /CM-19/ });
  await expect(recorded).toHaveAttribute('href', `/vendors/${vendorId}#credits`);
  await page.reload();
  await expect(recorded).toBeVisible();
  await expect(page.getByRole('button', { name: /Create bill/ })).toHaveCount(0);
  await page.getByRole('button', { name: 'Record credit' }).click();
  await dialog.getByRole('button', { name: 'Record credit' }).click();
  await expect(dialog.getByText(/this vendor already has credit CM-19/)).toBeVisible();
  await dialog.getByRole('button', { name: 'Cancel' }).click();
  await recorded.click();
  const credits = page.getByRole('region', { name: 'Credits', exact: true });
  await expect(credits).toContainText('CM-19 · Nov 5, 2026');
  await expect(credits).toContainText('$25.00 · $0.00 applied · $25.00 remaining');

  await page.goto('/bills');
  await page.getByLabel('Search bills').fill('SS-31');
  await expect(page.getByRole('row').filter({ hasText: 'SS-31' })).toContainText('Credit available');
  await page.goto('/');
  await expect(page.getByRole('row').filter({ hasText: 'SS-31' })).toContainText('Credit available');
  await page.goto(`/bills/${first}`);
  await expect(page.getByText('This vendor has $25.00 in unused credit')).toBeVisible();
  await page.getByRole('button', { name: 'Apply credit' }).click();
  await expect(dialog.getByRole('combobox', { name: 'Credit' })).toContainText('Names this invoice');
  await expect(dialog.getByLabel('Amount to apply')).toHaveValue('25.00');
  await dialog.getByRole('button', { name: 'Apply credit' }).click();
  await expect(page.getByText('Applied credits', { exact: true })).toBeVisible();
  const value = (name: string) => page.locator('dt').filter({ hasText: new RegExp('^' + name + '$') }).locator('xpath=following-sibling::dd[1]');
  await expect(value('Invoiced')).toHaveText('$100.00');
  await expect(value('Credited')).toHaveText('$25.00');
  await expect(value('Withheld')).toHaveText('$0.00');
  await expect(value('Payable')).toHaveText('$75.00');
  await page.getByRole('button', { name: 'Pay…' }).click();
  await expect(dialog.getByRole('button', { name: 'Release', exact: true })).toBeEnabled();
  await expect(dialog.getByText(/in unused credit/)).toHaveCount(0);
  await dialog.getByRole('button', { name: 'Cancel' }).click();
  await page.goto(`/vendors/${vendorId}`);
  await expect(credits.getByRole('link', { name: 'invoice SS-31' })).toHaveAttribute('href', `/bills/${first}`);
  await credits.getByRole('link', { name: 'invoice SS-31' }).click();
  await page.getByRole('button', { name: 'Remove', exact: true }).click();
  await expect(page.getByText('Applied credits', { exact: true })).toHaveCount(0);
  await expect(page.getByText('This vendor has $25.00 in unused credit')).toBeVisible();

  await page.goto(`/bills/${second}`);
  await page.getByRole('button', { name: 'Pay…' }).click();
  await expect(dialog.getByText('This vendor has $25.00 in unused credit')).toBeVisible();
  await expect(dialog.getByText('CM-19', { exact: true })).toBeVisible();
  await expect(dialog.getByRole('button', { name: 'Release', exact: true })).toBeEnabled();
  await dialog.getByRole('link', { name: 'Apply credit' }).click();
  await expect(dialog.getByLabel('Amount to apply')).toHaveValue('11.99');
  await dialog.getByRole('button', { name: 'Cancel' }).click();

  await page.goto(`/vendors/${vendorId}`);
  await credits.getByRole('button', { name: 'Void', exact: true }).click();
  await expect(dialog.getByRole('button', { name: 'Preview void' })).toBeDisabled();
  await dialog.getByLabel('Reason').fill('Vendor replaced this memo');
  await dialog.getByRole('button', { name: 'Preview void' }).click();
  await expect(dialog.getByText(/\$25.00 will be removed/)).toBeVisible();
  await dialog.getByRole('button', { name: 'Confirm void' }).click();
  await expect(credits).toContainText(/Voided .*Vendor replaced this memo/);
  await page.goto(`/bills/${first}`);
  await expect(page.getByRole('button', { name: 'Pay…' })).toBeVisible();
  await expect(page.getByText(/in unused credit/)).toHaveCount(0);
});

test('standalone and mixed readings offer the right actions for their pages', async ({ page }) => {
  const name = 'Copper Bobbin Workshop';
  await vendor(name);
  for (const mixed of [false, true]) {
    const pages = mixed ? [['Invoice CB-7', '$40.00'], ['Credit memo CM-8', '$3.00']] : [['Credit memo CM-8', '$3.00']];
    const doc = await agent<{ id: string }>('document.upload', {
      filename: mixed ? 'invoice-and-memo.pdf' : 'memo.pdf', content_base64: pdfPages(pages).toString('base64'),
    });
    await agent('document.submit_reading', { document_id: doc.id, again: true, reading: {
      kind: mixed ? 'invoice' : 'credit_memo', vendor_name: name, invoice_date: '2026-11-08',
      invoice_number: mixed ? 'CB-7' : 'CM-8', currency: 'USD', total: mixed ? '40.00' : '(3.00)', lines: [],
      page_kinds: mixed ? [{ page: 1, kind: 'invoice' }, { page: 2, kind: 'credit_memo' }] : [{ page: 1, kind: 'credit_memo' }],
      credit_memos: [{ pages: [pages.length], credit_number: 'CM-8', credit_date: '2026-11-08', total: '(3.00)' }],
    } });
    await page.goto(`/inbox/${doc.id}`);
    await expect(page.getByRole('button', { name: 'Record credit' })).toBeVisible();
    if (mixed) {
      await expect(page.getByRole('listitem').filter({ hasText: 'Credit memo pages' }).getByRole('button', { name: 'Record credit' })).toBeVisible();
      await expect(page.getByRole('button', { name: 'Create bill from 1 page' })).toBeVisible();
    } else {
      await expect(page.getByRole('button', { name: /Create bill/ })).toHaveCount(0);
    }
  }
});
