// Phase 2 PO match suggestions: a model locates printed text on an invoice,
// Payvy grounds it and checks it with the plain rule, and the bill page shows
// the suggestion card with Accept and Choose another….
import { expect, type Page } from '@playwright/test';
import { agent, vendor } from './api';
import { personCommand, test } from './po-enabled';
import { pdfPages } from './pdf';

async function createActivePo(
  page: Page,
  vendorId: string,
  owner: string,
  poNumber: string,
  serviceAddress: string,
) {
  const created = await personCommand<{ id: string }>(page, 'po.create', {
    vendor_id: vendorId,
    po_number: poNumber,
    owner,
    authorized_cents: 200_000,
    service_address: serviceAddress,
    period_start: '2026-11-01',
    period_end: '2026-12-31',
  });
  await personCommand(page, 'po.activate', { po_id: created.id });
  return created.id;
}

async function uploadAndCreateUnmatchedBill(vendorId: string, invoiceNumber: string, lines: string[]) {
  const bytes = pdfPages([lines]);
  const doc = await agent<{ id: string }>('document.upload', {
    filename: `${invoiceNumber}-${Date.now()}.pdf`,
    content_base64: bytes.toString('base64'),
  });
  const created = await agent<{ bill: { id: string } }>('bill.create', {
    vendor_id: vendorId,
    invoice_number: invoiceNumber,
    invoice_date: '2026-11-15',
    amount_cents: 50_000,
    document_id: doc.id,
  });
  return created.bill.id;
}

test('suggestion card accepts a verified suggestion and lets a person choose another PO', async ({ page }) => {
  const meRes = await page.request.get('/auth/session', { headers: { 'x-payvy-client': 'web' } });
  expect(meRes.ok(), await meRes.text()).toBeTruthy();
  const owner = ((await meRes.json()) as { person: { actor: string } }).person.actor;

  const v = await vendor('Canyon Concrete');
  await createActivePo(page, v, owner, 'PO-4471', '120 Main St, Mesa AZ');
  await createActivePo(page, v, owner, 'PO-4472', '900 Pine Rd, Mesa AZ');

  // 1. Accept the suggested PO.
  const bill1 = await uploadAndCreateUnmatchedBill(v, 'CC-2001', [
    'Canyon Concrete',
    'Invoice CC-2001',
    'Deliver to: 120 Main St',
    'Total $500.00',
  ]);
  await agent('po.match_suggest', { bill_id: bill1 });

  const previewPath = '**/api/commands/po.match_preview';
  // Fail the preview with the PDF text. The earlier preview can legitimately
  // refresh when the viewer finishes loading the invoice.
  await page.route(previewPath, route => {
    if (!route.request().postDataJSON().input.invoice_text?.includes('CC-2001')) return route.continue();
    return route.fulfill({ status: 503, json: { error: { message: 'Preview unavailable' } } });
  });
  await page.goto(`/bills/${bill1}`);
  await page.getByRole('tab', { name: /^Purchase orders/ }).click();
  const card1 = page.getByRole('region', { name: 'PO match suggestion' });
  await expect(card1).toBeVisible();
  await expect(card1).toContainText("Suggested: PO PO-4471, because the invoice prints '120 Main St'");
  await expect(page.getByText('Preview unavailable')).toBeVisible();
  await expect(card1.getByRole('button', { name: 'Accept', exact: true })).toBeDisabled();
  await page.unroute(previewPath);
  await page.getByRole('button', { name: 'Retry', exact: true }).click();
  await card1.getByRole('button', { name: 'Accept', exact: true }).click();
  await expect(card1).toBeHidden();
  await expect(page.getByRole('main')).toContainText('Covered in full');
  await expect(page.getByRole('main')).toContainText('$500.00');

  // 2. Reject and choose another PO.
  const bill2 = await uploadAndCreateUnmatchedBill(v, 'CC-2002', [
    'Canyon Concrete',
    'Invoice CC-2002',
    'Deliver to: 120 Main St',
    'Total $500.00',
  ]);
  await agent('po.match_suggest', { bill_id: bill2 });

  // Even if the original cannot load, the suggestion already has a grounded address.
  await page.route('**/api/documents/*/file', route => route.fulfill({ status: 503 }));
  await page.goto(`/bills/${bill2}`);
  await expect(page.getByText('Couldn’t open the original', { exact: true })).toBeVisible();
  await page.getByRole('tab', { name: /^Purchase orders/ }).click();
  const card2 = page.getByRole('region', { name: 'PO match suggestion' });
  await expect(card2).toBeVisible();
  await card2.getByRole('button', { name: 'Choose another…', exact: true }).click();
  await card2.getByRole('button', { name: 'Choose PO-4472', exact: true }).click();
  const warning = page.getByRole('dialog');
  await expect(warning).toContainText('120 Main St');
  await warning.getByRole('button', { name: 'Reserve here anyway' }).click();
  await expect(card2).toBeHidden();
  await expect(page.getByRole('main')).toContainText('Covered in full');
  await expect(page.getByRole('main')).toContainText('$500.00');
  await expect(page.getByRole('main')).toContainText('PO-4472');
  const { purchase_orders } = await agent<{ purchase_orders: { allocations: unknown[] } }>('bill.get', { bill_id: bill2 });
  expect(purchase_orders.allocations).toEqual([expect.objectContaining({ po_number: 'PO-4472', amount_cents: 50_000 })]);
});
