// Vendor markers: selecting text on the invoice review page teaches Payvy how
// a vendor's invoices identify it, so the next upload with the same layout
// matches automatically, and retiring the marker on the vendor page stops it.
import { expect, test } from '@playwright/test';
import { agent } from './api';
import { pdf } from './pdf';

async function uploadAndExtract(filename: string, lines: string[]): Promise<string> {
  const doc = await agent<{ id: string }>('document.upload', {
    filename,
    content_base64: pdf(lines).toString('base64'),
  });
  await agent('document.extract', { document_id: doc.id });
  return doc.id;
}

test('select text from invoice, remember it for the vendor, and match the next upload', async ({ page }) => {
  const tag = `${Date.now()}`;
  const vendorName = `Northwind Dumpsters ${tag}`;
  const vendor = await agent<{ id: string }>('vendor.create', { name: vendorName });
  const markerPhrase = `NORTHWIND DISPATCH ${tag}`;

  // First invoice: reader returns no vendor_name and no account number.
  const firstDoc = await uploadAndExtract(`northwind-1-${tag}.pdf`, [
    markerPhrase,
    'Invoice #: VM-401',
    'Invoice date: 2026-11-14',
    'Total: $240.00',
  ]);

  await page.goto(`/inbox/${firstDoc}`);
  await expect(page.getByRole('button', { name: 'Select from invoice' })).toBeVisible();
  await expect(page.locator('.payvy-viewer-canvas [data-page="1"]')).toBeVisible();

  // Start drag-to-select on the vendor field.
  await page.getByRole('button', { name: 'Select from invoice' }).click();
  await expect(page.locator('.payvy-select-banner')).toContainText('Drag over text on the page to select for Vendor');

  // Drag across NORTHWIND -> DISPATCH -> <tag> on page 1.
  const firstWord = page.locator('[data-select-layer] [data-word="NORTHWIND"]').first();
  const lastWord = page.locator(`[data-select-layer] [data-word="${tag}"]`).first();
  await expect(firstWord).toBeVisible();
  await expect(lastWord).toBeVisible();
  const b1 = (await firstWord.boundingBox())!;
  const b2 = (await lastWord.boundingBox())!;
  await page.mouse.move(b1.x + 2, b1.y + b1.height / 2);
  await page.mouse.down();
  await page.mouse.move(b2.x + b2.width - 2, b2.y + b2.height / 2, { steps: 6 });
  await page.mouse.up();

  // The selected quote appears next to the vendor field.
  await expect(page.locator('.payvy-marker-quote')).toContainText(markerPhrase);

  // Pick the vendor: "Remember this for <vendor>" is shown and checked by default.
  const vendorTrigger = page.locator('[data-copy-field="vendor_name"] button').first();
  await vendorTrigger.click();
  await page.getByRole('combobox', { name: 'Search options' }).fill(vendorName);
  await page.getByRole('option', { name: vendorName }).click();

  const rememberBox = page.getByRole('checkbox', { name: `Remember this for ${vendorName}` });
  await expect(rememberBox).toBeVisible();
  await expect(rememberBox).toBeChecked();

  // Create the bill — saves the marker atomically.
  await page.getByRole('button', { name: 'Create bill' }).click();
  await expect(page).toHaveURL(/\/bills\//);

  // Second upload of the same layout matches automatically at High confidence.
  const secondDoc = await uploadAndExtract(`northwind-2-${tag}.pdf`, [
    `Remit to: ${markerPhrase}`,
    'Invoice #: VM-402',
    'Invoice date: 2026-11-14',
    'Total: $240.00',
  ]);

  await page.goto(`/inbox/${secondDoc}`);
  await expect(page.locator('[data-copy-field="vendor_name"]')).toContainText(vendorName);
  await expect(page.locator('[data-copy-field="vendor_name"]')).toContainText(
    `printed '${markerPhrase}', remembered for ${vendorName}`,
  );

  // The vendor page shows the marker and lets a person retire it with a reason.
  await page.goto(`/vendors/${vendor.id}`);
  await expect(page.getByRole('heading', { name: 'Invoice markers' })).toBeVisible();
  await expect(page.getByText(`“${markerPhrase}”`)).toBeVisible();
  await page.getByRole('button', { name: `Retire marker ${markerPhrase}` }).click();
  await page.getByRole('textbox', { name: 'Why' }).fill('Vendor changed invoice header');
  await page.getByRole('button', { name: 'Retire', exact: true }).click();
  await expect(page.getByText(`“${markerPhrase}”`)).toHaveCount(0);
});

test('remember an unmatched printed vendor name without selecting text', async ({ page }) => {
  const tag = `${Date.now()}`;
  const vendorName = `Cedar Ridge Waste ${tag}`;
  const vendor = await agent<{ id: string }>('vendor.create', { name: vendorName });

  // First invoice prints "NW Dumpsters LLC" (unmatched), no account number.
  const firstDoc = await uploadAndExtract(`cedar-1-${tag}.pdf`, [
    'NW Dumpsters LLC',
    'Invoice #: VMP-501',
    'Invoice date: 2026-11-15',
    'Total: $180.00',
    `Ref ${tag}`,
  ]);

  await page.goto(`/inbox/${firstDoc}`);
  const vendorTrigger = page.locator('[data-copy-field="vendor_name"] button').first();
  await vendorTrigger.click();
  await page.getByRole('combobox', { name: 'Search options' }).fill(vendorName);
  await page.getByRole('option', { name: vendorName }).click();

  // Checkbox offers to remember the printed name (checked by default) without selection.
  const rememberBox = page.getByRole('checkbox', { name: `Remember this for ${vendorName}` });
  await expect(rememberBox).toBeVisible();
  await expect(rememberBox).toBeChecked();

  await page.getByRole('button', { name: 'Create bill' }).click();
  await expect(page).toHaveURL(/\/bills\//);

  // Next invoice printing the same name matches automatically.
  const secondDoc = await uploadAndExtract(`cedar-2-${tag}.pdf`, [
    'NW Dumpsters LLC',
    'Invoice #: VMP-502',
    'Invoice date: 2026-11-15',
    'Total: $180.00',
    `Ref ${tag}-2`,
  ]);
  await page.goto(`/inbox/${secondDoc}`);
  await expect(page.locator('[data-copy-field="vendor_name"]')).toContainText(vendorName);

  // Clean up the global printed_name marker so later specs in the same DB don't collide.
  await page.goto(`/vendors/${vendor.id}`);
  await page.getByRole('button', { name: 'Retire marker NW Dumpsters LLC' }).click();
  await page.getByRole('textbox', { name: 'Why' }).fill('Test cleanup');
  await page.getByRole('button', { name: 'Retire', exact: true }).click();
  await expect(page.getByText('“NW Dumpsters LLC”')).toHaveCount(0);
});
