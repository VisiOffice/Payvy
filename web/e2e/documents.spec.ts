// Adding an invoice from the browser: it's uploaded, read, and opened for review.
import { expect, test, type Page } from '@playwright/test';
import { agent, vendor } from './api';
import { pdf, pdfPages } from './pdf';
import { personCommand } from './po-enabled';

/** A file drag on the inbox. `dragenter` shows the overlay; `drop` hands the file over. */
async function dragFile(page: Page, kind: 'dragenter' | 'drop', file: { name: string; type: string; base64?: string; bytes?: number }) {
  await page.evaluate(({ kind, name, type, base64, bytes }) => {
    const data = base64
      ? Uint8Array.from(atob(base64), (c) => c.charCodeAt(0))
      : new Uint8Array(bytes!);
    const dt = new DataTransfer();
    dt.items.add(new File([data], name, { type }));
    window.dispatchEvent(new DragEvent(kind, { bubbles: true, cancelable: true, dataTransfer: dt }));
  }, { kind, name: file.name, type: file.type, base64: file.base64, bytes: file.bytes });
}

test('an uploaded invoice is read and opened for review', async ({ page }) => {
  await vendor('Sonoran Pest Control');
  await page.goto('/inbox');
  await page.locator('input[type=file]').setInputFiles({
    name: 'sonoran-sr-7781.pdf',
    mimeType: 'application/pdf',
    buffer: pdf(['Sonoran Pest Control', 'Invoice SR-7781', 'Date 11/03/2026', 'Total 185.00']),
  });

  // The review opens at once, with the document on screen, and the
  // details fill in when the reading finishes.
  await expect(page).toHaveURL(/\/inbox\/[0-9a-f-]{36}$/);
  await expect(page.getByLabel('Invoice number')).toHaveValue('SR-7781');
  await expect(page.getByLabel('Amount')).toHaveValue('185.00');
  await expect(page.getByText(/Matched Sonoran Pest Control/)).toBeVisible();
  await expect(page.locator('.payvy-hl[data-hl="invoice_number"]')).toBeVisible();

  // The same file again is refused, and says so.
  await page.goto('/inbox');
  await page.locator('input[type=file]').setInputFiles({
    name: 'again.pdf',
    mimeType: 'application/pdf',
    buffer: pdf(['Sonoran Pest Control', 'Invoice SR-7781', 'Date 11/03/2026', 'Total 185.00']),
  });
  await expect(page.getByRole('region', { name: 'Notifications' }).getByText(/already/)).toBeVisible();
  await expect(page.getByRole('link', { name: 'sonoran-sr-7781.pdf' })).toBeVisible();
});

test('without a converter the uploader does not offer Word files', async ({ page }) => {
  // The e2e server has no PAYVY_OFFICE_CONVERTER, so Word and Excel are
  // not offered: the picker takes PDFs and photos only.
  await page.goto('/inbox');
  const input = page.locator('input[type=file]');
  await expect(input).toHaveCount(1);
  const accept = await input.getAttribute('accept');
  expect(accept).toContain('application/pdf');
  expect(accept).not.toContain('docx');
  expect(accept).not.toContain('xlsx');
  await expect(page.getByText(/Word or Excel/)).toHaveCount(0);
});

test('dropping a PDF on the inbox adds it, and a file over 25 MB is refused by name', async ({ page }) => {
  // The fake reader knows DR-4410; the reference keeps each run's file new, so it isn't refused as a copy.
  await vendor('Dropped Hauling');
  const file = pdf(['Dropped Hauling', 'Invoice DR-4410', `Ref ${Date.now()}`, 'Date 11/03/2026', 'Total 42.00']);
  await page.goto('/inbox');
  await expect(page.getByRole('button', { name: 'Add invoices' })).toBeVisible();

  // The page listens for drags once it has mounted; a drag sent before then is lost, so try again.
  await expect(async () => {
    await dragFile(page, 'dragenter', { name: 'dropped.pdf', type: 'application/pdf', base64: file.toString('base64') });
    await expect(page.getByText('Drop to add invoices')).toBeVisible({ timeout: 1000 });
  }).toPass();
  await dragFile(page, 'drop', { name: 'dropped.pdf', type: 'application/pdf', base64: file.toString('base64') });
  await expect(page).toHaveURL(/\/inbox\/[0-9a-f-]{36}$/);
  await expect(page.getByLabel('Invoice number')).toHaveValue('DR-4410');

  await page.goto('/inbox');
  await expect(page.getByRole('button', { name: 'Add invoices' })).toBeVisible();
  await expect(async () => {
    await dragFile(page, 'dragenter', { name: 'too-big.pdf', type: 'application/pdf', bytes: 26 * 1024 * 1024 });
    await expect(page.getByText('Drop to add invoices')).toBeVisible({ timeout: 1000 });
  }).toPass();
  await dragFile(page, 'drop', { name: 'too-big.pdf', type: 'application/pdf', bytes: 26 * 1024 * 1024 });
  await expect(page.getByRole('region', { name: 'Notifications' }).getByText('too-big.pdf is larger than 25 MB')).toBeVisible();
  await expect(page).toHaveURL(/\/inbox$/);
});

test('correcting a branch invoice remembers its account for the next invoice', async ({ page }) => {
  await vendor('Wren Hollow');
  await vendor('Lantern Vale');
  async function uploadInvoice(invoice: string) {
    await page.goto('/inbox');
    await page.locator('input[type=file]').setInputFiles({
      name: `${invoice}.pdf`, mimeType: 'application/pdf',
      buffer: pdf(['Wren Hollow - East', `Invoice ${invoice}`, 'Account WH-0041', 'Date 11/11/2026', 'Service 12.00', 'Total 12.00']),
    });
    await expect(page.getByLabel('Invoice number')).toHaveValue(invoice);
  }
  await uploadInvoice('WH-701');
  await expect(page.getByRole('button', { name: 'Add Wren Hollow - East as a new vendor' })).toBeVisible();
  await page.getByRole('button', { name: 'Use Wren Hollow', exact: true }).click();
  const remember = page.getByRole('checkbox', { name: 'Remember account WH-0041 for Wren Hollow' });
  await expect(remember).toBeVisible();
  await expect(remember).not.toBeChecked();
  await remember.check();
  await page.getByRole('button', { name: 'Create bill', exact: true }).click();
  await expect(page).toHaveURL(/\/bills\/[0-9a-f-]{36}$/);

  await expect(page.getByRole('region', { name: 'Notifications' }).getByText('Account WH-0041 saved for Wren Hollow')).toBeVisible();

  await uploadInvoice('WH-702');
  await expect(page.getByText(/Matched Wren Hollow: account number WH-0041 is on file/)).toBeVisible();
  await expect(page.getByRole('checkbox', { name: /Remember account/ })).toHaveCount(0);
  await page.getByRole('button', { name: /^Vendor/ }).click();
  await page.getByRole('option', { name: 'Lantern Vale', exact: true }).click();
  await expect(page.getByText('Account WH-0041 is already on file for Wren Hollow.')).toBeVisible();
  await expect(page.getByRole('checkbox', { name: /Remember account/ })).toHaveCount(0);
  const request = page.waitForRequest('**/api/commands/bill.create');
  await page.getByRole('button', { name: 'Create bill', exact: true }).click();
  expect((await request).postDataJSON().input).not.toHaveProperty('remember_account');
  await expect(page).toHaveURL(/\/bills\/[0-9a-f-]{36}$/);
});

test('bill creation retries only an older API refusing the remember_account field', async ({ page }) => {
  const name = 'Brindle Loom';
  const id = await vendor(name);
  const original = pdf([name + ' - West', 'Invoice L-401', 'Account L-09', 'Date 11/11/2026', 'Service 8.00', 'Total 8.00']);
  const doc = await agent<{ id: string }>('document.upload', {
    filename: 'loom.pdf', content_base64: original.toString('base64'),
  });
  await agent('document.submit_reading', { document_id: doc.id, reading: {
    kind: 'invoice', vendor_name: name + ' - West', account_number: 'L-09', invoice_number: 'L-401',
    invoice_date: '2026-11-11', currency: 'USD', total: '8.00', lines: [{ description: 'Service', amount: '8.00' }],
  } });
  await page.goto(`/inbox/${doc.id}`);
  await page.getByRole('button', { name: /^Vendor/ }).click();
  await page.getByRole('option', { name, exact: true }).click();
  const checkbox = page.getByRole('checkbox', { name: /Remember account L-09/ });
  await expect(checkbox).toBeChecked();

  const inputs: Record<string, unknown>[] = [];
  await page.route('**/api/commands/bill.create', async route => {
    const input = route.request().postDataJSON().input;
    inputs.push(input);
    if (inputs.length > 2) return route.continue();
    // Other validation errors must stay visible and preserve the person's choice.
    const message = inputs.length === 1 ? 'invalid input: invoice needs review' : "invalid input: unknown field `remember_account`";
    await route.fulfill({ status: 422, json: { error: { code: 'invalid_input', message } } });
  });
  const create = page.getByRole('button', { name: 'Create bill', exact: true });
  await create.click();
  const notices = page.getByRole('region', { name: 'Notifications' });
  await expect(notices.getByText('invalid input: invoice needs review')).toBeVisible();
  expect(inputs).toHaveLength(1);
  await create.click();
  await expect(page).toHaveURL(/\/bills\/[0-9a-f-]{36}$/);
  await expect(notices.getByText(/The account was not remembered/)).toBeVisible();
  const { remember_account, ...bill } = inputs[0]!;
  expect(remember_account).toBe(true);
  expect(inputs).toEqual([inputs[0], inputs[0], bill]);
  const got = await agent<{ accounts: unknown[] }>('vendor.get', { vendor_id: id });
  expect(got.accounts).toEqual([]);
});

test('a file-wide account is hidden on a group, partial selection or older reading', async ({ page }) => {
  const name = 'Fern Quay';
  const chosen = await vendor(name);
  const doc = await agent<{id: string}>('document.upload', {
    filename: 'two-vendors.pdf', content_base64: pdfPages([
      ['Mallow Ridge', 'Invoice MR-1', 'Account 4417', 'Total 12.00'],
      [name, 'Invoice FQ-2', 'Total 9.00'],
    ]).toString('base64'),
  });
  const single = { kind: 'invoice', vendor_name: 'Mallow Ridge', account_number: '4417', invoice_number: 'MR-1',
    invoice_date: '2026-11-11', currency: 'USD', total: '12.00', lines: [{ description: 'Service', amount: '12.00' }] };
  const multi = await personCommand<{extraction: {id: string}}>(page, 'document.submit_reading', {
    document_id: doc.id, reading: { ...single, invoices: [
      { pages: [1], invoice_number: 'MR-1', total: '12.00' }, { pages: [2], invoice_number: 'FQ-2', total: '9.00' },
    ] },
  });
  await page.goto(`/inbox/${doc.id}`);
  await page.getByRole('button', { name: 'Select Invoice FQ-2' }).click();
  const pickVendor = async () => {
    await page.getByRole('button', { name: /^Vendor/ }).click();
    await page.getByRole('option', { name, exact: true }).click();
  };
  await pickVendor();
  const checkbox = page.getByRole('checkbox', { name: /Remember account/ });
  await expect(page.getByRole('textbox', { name: 'Invoice number' })).toHaveValue('FQ-2');
  await expect(checkbox).toHaveCount(0);
  const refused = await page.request.post('/api/commands/bill.create', {
    headers: { 'x-payvy-client': 'web' }, data: { mode: 'commit', input: {
      vendor_id: chosen, document_id: doc.id, pages: [2], extraction_id: multi.extraction.id,
      invoice_number: 'FQ-2', invoice_date: '2026-11-11', amount_cents: 900, remember_account: true,
    } },
  });
  expect((await refused.json()).error).toMatchObject({code: 'invalid_input', message: expect.stringContaining('single invoice')});
  const strip = page.getByRole('region', { name: 'Pages' });
  await strip.getByRole('button', { name: 'Select all pages' }).click();
  await expect(checkbox).toHaveCount(0);

  await agent('document.submit_reading', { document_id: doc.id, reading: single, again: true });
  await page.reload();
  await pickVendor();
  await expect(checkbox).toBeChecked();
  await strip.getByRole('checkbox', { name: 'Include page 1 in bill' }).uncheck();
  await expect(checkbox).toHaveCount(0);
  await agent('document.arrange', { document_id: doc.id, expected_version: 0, pages: [{page: 1, rotation: 90}, {page: 2}] });
  await page.reload();
  await pickVendor();
  await expect(checkbox).toHaveCount(0);
});
