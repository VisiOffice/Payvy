// Vendor page rules: hide pages -> Read again -> Create bill -> accept rule
// offer; untick pages -> Create bill -> same offer; Rules tab lists the rule;
// next file arrives with matching pages already hidden and marked with Show;
// removing the rule stops hiding on subsequent files.
import { expect, test, type Page } from '@playwright/test';
import { agent, vendor } from './api';
import { pdfPages } from './pdf';
import { shown } from './viewer';

async function uploadStatementBundle(vendorLabel: string, invoiceNo: string): Promise<string> {
  const bytes = pdfPages([
    ['STATEMENT', 'Page 1 of 2', vendorLabel, 'Account 16772', `Open invoices including ${invoiceNo}`],
    ['STATEMENT', 'Page 2 of 2', vendorLabel, 'BALANCE DUE 1,222.25'],
    ['INVOICE', vendorLabel, `Invoice # ${invoiceNo}`, 'Storage Container 99.00', 'TOTAL $99.00'],
  ]);
  const doc = await agent<{ id: string }>('document.upload', {
    filename: `${invoiceNo.toLowerCase()}.pdf`,
    content_base64: bytes.toString('base64'),
  });
  return doc.id;
}

const strip = (page: Page) => page.getByRole('region', { name: 'Pages' });
const history = (page: Page) => page.getByRole('list', { name: 'Page history' });

test('vendor page rules: hide + Read again offer, untick offer, auto-hide with Show, and remove rule', async ({ page }) => {
  // ── 1. Hide 2 statement pages -> Read again -> Create bill -> accept offer ──
  const canyonId = await vendor('Canyon Box Storage');
  const doc1 = await uploadStatementBundle('Canyon Box Storage', 'CB-101');
  await agent('document.extract', { document_id: doc1 });

  await page.goto(`/inbox/${doc1}`);
  await expect(strip(page).getByText('3 pages')).toBeVisible();

  // Hide pages 1 and 2 manually.
  await strip(page).getByRole('button', { name: 'Hide page 1' }).click();
  await expect(strip(page).getByText('3 pages · 1 hidden')).toBeVisible();
  await strip(page).getByRole('button', { name: 'Hide page 2' }).click();
  await expect(strip(page).getByText('3 pages · 2 hidden')).toBeVisible();

  // Press Read again (second reading covers only page 3).
  await page.getByRole('button', { name: 'Read again' }).first().click();
  await expect(page.getByText('Read before the pages were rearranged')).toHaveCount(0);

  // Create the bill -> lands on the bill page and still offers the statement rule.
  await page.getByRole('button', { name: 'Create bill' }).click();
  await expect(page).toHaveURL(/\/bills\//);
  await expect(
    page.getByText('You hid 2 statement pages. Future files from Canyon Box Storage can arrive with them already hidden.', { exact: false }),
  ).toBeVisible();
  await page.getByRole('button', { name: 'Always hide' }).click();
  await expect(
    page.getByText('You hid 2 statement pages. Future files from Canyon Box Storage can arrive with them already hidden.', { exact: false }),
  ).toHaveCount(0);

  // Vendor's Rules tab shows the rule.
  await page.goto(`/vendors/${canyonId}?tab=rules`);
  await expect(page.getByRole('tab', { name: 'Rules', selected: true })).toBeVisible();
  await expect(page.getByText('Statement pages are hidden on files from this vendor')).toBeVisible();

  // ── 2. Second file arrives with statement pages already hidden and marked ──
  const doc2 = await uploadStatementBundle('Canyon Box Storage', 'CB-102');
  await agent('document.extract', { document_id: doc2 });

  await page.goto(`/inbox/${doc2}`);
  await expect(strip(page).getByText('Hidden by a vendor rule')).toHaveCount(2);
  await expect(history(page).getByText(/Hidden by a vendor rule:/)).toBeVisible();
  await expect.poll(() => shown(page)).toEqual([3]);

  // Show brings page 1 back.
  await strip(page).getByRole('button', { name: 'Show page 1' }).click();
  await expect(strip(page).getByText('Hidden by a vendor rule')).toHaveCount(1);
  await expect.poll(() => shown(page)).toEqual([1, 3]);

  // ── 3. Removing the rule on the Rules tab stops it for a third file ──
  await page.goto(`/vendors/${canyonId}?tab=rules`);
  await page.getByRole('button', { name: 'Remove statement page rule' }).click();
  await expect(page.getByText('No page rules yet.')).toBeVisible();

  const doc3 = await uploadStatementBundle('Canyon Box Storage', 'CB-103');
  await agent('document.extract', { document_id: doc3 });

  await page.goto(`/inbox/${doc3}`);
  await expect(strip(page).getByText('Hidden by a vendor rule')).toHaveCount(0);
  await expect.poll(() => shown(page)).toEqual([1, 2, 3]);

  // ── 4. Unticking the two statement pages instead of hiding gets the offer too ──
  await vendor('Untick Box Storage');
  const doc4 = await uploadStatementBundle('Untick Box Storage', 'CB-201');
  await agent('document.extract', { document_id: doc4 });

  await page.goto(`/inbox/${doc4}`);
  await expect(strip(page).getByText('3 pages')).toBeVisible();
  await strip(page).getByRole('checkbox', { name: 'Include page 1 in bill' }).uncheck();
  await strip(page).getByRole('checkbox', { name: 'Include page 2 in bill' }).uncheck();
  await page.getByRole('button', { name: 'Create bill from 1 page' }).click();
  await expect(page).toHaveURL(/\/bills\//);
  await expect(
    page.getByText('You left out 2 statement pages. Future files from Untick Box Storage can arrive with them already hidden.', { exact: false }),
  ).toBeVisible();
  await page.getByRole('button', { name: 'Not now' }).click();
  await expect(
    page.getByText('You left out 2 statement pages. Future files from Untick Box Storage can arrive with them already hidden.', { exact: false }),
  ).toHaveCount(0);
});

test('a credit memo is labelled and leaving it out offers no vendor page rule', async ({ page }) => {
  const name = 'Amber Thistle Supply';
  await vendor(name);
  const pdf = pdfPages([['Invoice AT-1', 'Total $90.00'], ['Credit memo CM-5', 'Credit $5.00']]);
  const doc = await agent<{ id: string }>('document.upload', {
    filename: 'invoice-and-credit.pdf', content_base64: pdf.toString('base64'),
  });
  await agent('document.submit_reading', { document_id: doc.id, again: true, reading: {
    kind: 'invoice', vendor_name: name, invoice_number: 'AT-1', invoice_date: '2026-11-12',
    currency: 'USD', total: '90.00', lines: [{ description: 'Parts', amount: '90.00' }],
    page_kinds: [{ page: 1, kind: 'invoice' }, { page: 2, kind: 'credit_memo' }],
    credit_memos: [{ pages: [2], credit_number: 'CM-5', total: '(5.00)' }],
  } });

  await page.goto(`/inbox/${doc.id}`);
  await expect(strip(page).getByText('Page 2 · Credit memo', { exact: true })).toBeVisible();
  await strip(page).getByRole('checkbox', { name: 'Include page 2 in bill' }).uncheck();
  await page.getByRole('button', { name: 'Create bill from 1 page' }).click();
  await expect(page).toHaveURL(/\/bills\//);
  await expect(page.getByRole('button', { name: 'Always hide' })).toHaveCount(0);
});
