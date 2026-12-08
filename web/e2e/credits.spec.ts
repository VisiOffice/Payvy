import { expect, test, type Page } from '@playwright/test';
import { agent, bill, vendor } from './api';
import { PERSON } from './env';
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
  await dialog.getByRole('combobox', { name: 'Apply to a bill (optional)' }).click();
  await page.getByRole('option', { name: "Don't apply yet" }).click();
  await dialog.getByRole('button', { name: 'Record credit' }).click();
  const recorded = page.getByRole('link', { name: /CM-19/ });
  await expect(recorded).toHaveAttribute('href', `/vendors/${vendorId}#credits`);
  await page.reload();
  await expect(recorded).toBeVisible();
  await expect(page.getByRole('button', { name: /Create bill/ })).toHaveCount(0);
  await page.getByRole('button', { name: 'Record credit' }).click();
  await dialog.getByRole('button', { name: 'Record and apply' }).click();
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
  await expect(value('Withheld')).toHaveCount(0);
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

test('record and apply the named invoice from a document, leaving one cent payable', async ({ page }) => {
  const name = 'Moonfern Looms';
  const vendorId = await vendor(name);
  const billId = await bill({ vendor_id: vendorId, invoice_number: 'ML-17', invoice_date: '2026-10-30', amount_cents: 2400 });
  const doc = await agent<{ id: string }>('document.upload', {
    filename: 'moonfern-credit.pdf', content_base64: pdfPages([[name, 'Credit CL-4', 'Invoice ml 0017', '$30.00']]).toString('base64'),
  });
  await agent('document.submit_reading', { document_id: doc.id, reading: {
    kind: 'credit_memo', vendor_name: name, lines: [], page_kinds: [{ page: 1, kind: 'credit_memo' }],
    credit_memos: [{ pages: [1], credit_number: 'CL-4', credit_date: '2026-11-05', total: '(30.00)', names_invoice_number: 'ml 0017' }],
  } });
  await page.goto(`/inbox/${doc.id}`);
  await page.getByRole('button', { name: 'Record credit' }).click();
  const dialog = page.getByRole('dialog');
  await expect(dialog.getByRole('combobox', { name: 'Apply to a bill (optional)' })).toContainText('ML-17 · Oct 30, 2026 · $24.00 payable');
  await expect(dialog).toContainText('Applies $23.99 to invoice ML-17; it will pay $0.01. $6.01 stays as unused credit.');
  await dialog.getByRole('button', { name: 'Record and apply' }).click();
  await expect(page.getByText('Recorded as credit CL-4')).toBeVisible();
  await page.goto('/inbox');
  const toReview = page.getByRole('region', { name: 'To review', exact: true });
  await expect(toReview).toBeVisible();
  await expect(toReview.getByRole('link', { name: 'moonfern-credit.pdf' })).toHaveCount(0);
  await page.keyboard.press('f');
  const filed = page.getByRole('region', { name: 'Filed', exact: true });
  await expect(filed.getByRole('row').filter({ hasText: 'moonfern-credit.pdf' })).toContainText('Recorded as credit CL-4');
  await page.goto(`/bills/${billId}`);
  await expect(page.locator('dt').filter({ hasText: /^Payable$/ }).locator('xpath=following-sibling::dd[1]')).toHaveText('$0.01');
  await expect(page.getByText('CL-4 · $23.99')).toBeVisible();
});

test('record by hand keeps the recorded memo and the server refusal when a bill changes', async ({ page }) => {
  const vendorId = await vendor('Blue Alder Weaving');
  const invoice = { vendor_id: vendorId, invoice_number: 'BA-8', invoice_date: '2026-11-03', amount_cents: 4200 };
  const billId = await bill(invoice);
  await page.goto(`/bills/${billId}`);
  await page.getByRole('button', { name: 'Pay a different amount' }).click();
  await page.getByLabel('Amount to pay').fill('40');
  await page.getByLabel('Reason (required)').fill('Freight allowance');
  await page.getByRole('button', { name: 'Dispute this amount' }).click();
  await page.getByRole('button', { name: 'Close the dispute…' }).click();
  await page.getByRole('combobox', { name: 'How it was settled' }).click();
  await page.getByRole('option', { name: 'Credited (the vendor issued a credit)' }).click();
  await page.getByLabel('Note (required)').fill('Vendor agreed to the allowance');
  await page.getByRole('button', { name: 'Close dispute' }).click();
  await expect(page.getByText('Dispute closed', { exact: true })).toBeVisible();
  await page.goto(`/vendors/${vendorId}#credits`);
  const credits = page.getByRole('region', { name: 'Credits', exact: true });
  await credits.getByRole('button', { name: 'Record credit' }).click();
  const dialog = page.getByRole('dialog');
  await dialog.getByLabel('Credit number').fill('BA-C2');
  await dialog.getByLabel('Amount', { exact: false }).fill('5.00');
  const picker = dialog.getByRole('combobox', { name: 'Apply to a bill (optional)' });
  await expect(picker).toContainText("Don't apply yet");
  await picker.click();
  await page.getByRole('option', { name: /BA-8/ }).click();
  await expect(dialog.getByLabel(/Invoice number named/)).toHaveValue('BA-8');
  await expect(dialog.getByText('Applying a credit for the same charge would reduce this bill twice.')).toBeVisible();
  await agent('bill.create', { ...invoice, amount_cents: 4300 });
  const response = page.waitForResponse(r => r.url().endsWith('/api/commands/credit.apply'));
  await dialog.getByRole('button', { name: 'Record and apply' }).click();
  const refusal = await response;
  expect(refusal.status()).toBe(409);
  await expect(dialog.getByText((await refusal.json()).error.message, { exact: true })).toBeVisible();
  await expect(dialog.getByText('Credit BA-C2 was recorded.')).toBeVisible();
  await expect(dialog.getByRole('link', { name: 'Open bill' })).toHaveAttribute('href', `/bills/${billId}`);
  await expect(dialog.getByRole('button', { name: /Record/ })).toHaveCount(0);
  await dialog.getByRole('link', { name: 'Open bill' }).click();
  await expect(page).toHaveURL(`/bills/${billId}`);
  await expect(page.getByText('This vendor has $5.00 in unused credit')).toBeVisible();
});

async function personCommand(page: Page, command: string, input: object, confirmed = false) {
  const post = (mode: string, confirm_token?: string) => page.request.post(`/api/commands/${command}`, {
    headers: { 'x-payvy-client': 'web' }, data: { mode, input, confirm_token },
  });
  let token: string | undefined;
  if (confirmed) {
    const preview = await post('preview');
    expect(preview.ok(), await preview.text()).toBeTruthy();
    token = (await preview.json()).confirm_token;
  }
  const response = await post('commit', token);
  expect(response.ok(), await response.text()).toBeTruthy();
}

test('a vendor with only released and paid bills gets the plain Record credit dialog', async ({ page }) => {
  const vendorId = await vendor('Spindle Pond');
  for (const number of ['SP-1', 'SP-2']) {
    const id = await bill({ vendor_id: vendorId, invoice_number: number, invoice_date: '2026-11-01', amount_cents: 1200 });
    await personCommand(page, 'bill.release', { bill_id: id, pay_elsewhere: true }, true);
    if (number === 'SP-2') await personCommand(page, 'bill.mark_paid', { bill_id: id, paid_on: '2026-11-02', method: 'check' }, true);
  }
  await page.goto(`/vendors/${vendorId}#credits`);
  const credits = page.getByRole('region', { name: 'Credits', exact: true });
  await credits.getByRole('button', { name: 'Record credit' }).click();
  const dialog = page.getByRole('dialog');
  await dialog.getByLabel('Credit number').fill('SP-C3');
  await dialog.getByLabel('Amount', { exact: false }).fill('5.00');
  const record = dialog.getByRole('button', { name: 'Record credit', exact: true });
  await expect(record).toBeEnabled();
  await expect(dialog.getByText(/Apply to a bill/)).toHaveCount(0);
  await expect(dialog.getByRole('combobox', { name: /Apply to a bill/ })).toHaveCount(0);
  await record.click();
  await expect(credits).toContainText('$5.00 · $0.00 applied · $5.00 remaining');
});

test('the open bill picks up a later PO match and refreshes a refused reservation', async ({ page }) => {
  const before = await agent<{ enabled: boolean }>('po.settings', {});
  if (!before.enabled) await personCommand(page, 'po.configure', { enabled: true });
  try {
    const vendorId = await vendor('Silvercone Twine');
    await personCommand(page, 'po.set_vendor_settings', { vendor_id: vendorId, require_funding: true });
    const po = await agent<{ id: string }>('po.create', {
      vendor_id: vendorId, po_number: 'PO-SC', owner: PERSON.actor, authorized_cents: 45_500,
    });
    await personCommand(page, 'po.activate', { po_id: po.id });
    await personCommand(page, 'po.declare_funded', {
      po_id: po.id, event_key: 'twine-delivery', status: 'full', received_cents: 60_000, funded_on: '2026-10-30',
    });
    const first = await bill({ vendor_id: vendorId, invoice_number: 'SC-1', invoice_date: '2026-10-30', amount_cents: 2000 });
    await page.goto(`/bills/${first}?tab=purchase-orders`);
    const reserve = page.getByRole('button', { name: 'Reserve against PO-SC' });
    const matched = page.getByRole('region', { name: 'Matched purchase orders' });
    const fundingWarning = page.getByText("Customer funding isn't recorded yet", { exact: true });
    await expect(reserve).toBeVisible();
    await expect(fundingWarning).toBeVisible();
    // Someone else takes this reservation while the candidate is still on screen.
    await personCommand(page, 'po.match_apply', {
      bill_id: first, allocations: [{ po_id: po.id, amount_cents: 2000 }],
    }, true);
    await reserve.click();
    await expect(page.getByRole('region', { name: 'Notifications' })).toContainText('This bill is already matched for $20.00, which is all it pays.');
    await expect(matched).toContainText('$20.00');
    await expect(reserve).toHaveCount(0);
    await expect(fundingWarning).toHaveCount(0);

    // The PO now has $435 left. The bill can only match after the credit reduces its payable.
    const { bill: second } = await agent<{ bill: { id: string } }>('bill.create', {
      vendor_id: vendorId, invoice_number: 'SC-2', invoice_date: '2026-11-01', amount_cents: 44_500, po_number: 'PO-SC',
    });
    await agent('credit.create', { vendor_id: vendorId, credit_number: 'SC-C1', credit_date: '2026-11-02', amount_cents: 1000 });
    await page.goto(`/bills/${second.id}?tab=purchase-orders`);
    await expect(fundingWarning).toBeVisible();
    await expect(matched).toHaveCount(0);
    await page.getByRole('button', { name: 'Apply credit' }).click();
    await page.getByRole('dialog').getByRole('button', { name: 'Apply credit' }).click();
    await expect(page.getByText('SC-C1 · $10.00', { exact: true })).toBeVisible();
    // Run the worker's command outside the page, after the immediate credit refresh.
    const match = await page.request.post('/api/commands/po.match_suggest', {
      headers: { 'x-payvy-client': 'web' }, data: { mode: 'commit', input: { bill_id: second.id } },
    });
    if (match.status() === 409) {
      // The worker can win the race on its own.
      expect((await match.json()).error.message).toBe('bill already has purchase order allocations');
    } else {
      expect(match.ok(), await match.text()).toBeTruthy();
      expect((await match.json()).result.matched.po_number).toBe('PO-SC');
    }
    await expect(matched).toContainText('$435.00');
    await expect(matched).toContainText('Funded');
    await expect(reserve).toHaveCount(0);
    await expect(fundingWarning).toHaveCount(0);
  } finally {
    if (!before.enabled) await personCommand(page, 'po.configure', { enabled: false });
  }
});
