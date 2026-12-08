// Phase 1 PO matching: an unmatched bill explains why, a person matches it by
// hand and tags the printed service address by clicking the text on the
// invoice, and the vendor page lists the learned example.
import { expect, test, type Page } from '@playwright/test';
import { agent, vendor } from './api';
import { pdfPages } from './pdf';

async function personCommand<T = unknown>(page: Page, command: string, input: object): Promise<T> {
  const res = await page.request.post(`/api/commands/${command}`, {
    headers: { 'x-payvy-client': 'web' },
    data: { mode: 'commit', input },
  });
  expect(res.ok(), await res.text()).toBeTruthy();
  const body = (await res.json()) as { result: T };
  return body.result;
}

test('unmatched bill shows why, person matches and tags address by clicking text, vendor lists example', async ({ page, context }) => {
  await context.grantPermissions(['clipboard-read', 'clipboard-write']);
  const before = await agent<{ enabled: boolean }>('po.settings', {});
  if (!before.enabled) {
    await personCommand(page, 'po.configure', { enabled: true });
  }
  try {
    const vendorId = await vendor('Tagging Vendor');
    const meRes = await page.request.get('/auth/session', { headers: { 'x-payvy-client': 'web' } });
    expect(meRes.ok(), await meRes.text()).toBeTruthy();
    const ownerActor = ((await meRes.json()) as { person: { actor: string } }).person.actor;

    const po = await personCommand<{ id: string }>(page, 'po.create', {
      vendor_id: vendorId,
      po_number: 'PO-TAG-E2E',
      owner: ownerActor,
      authorized_cents: 100_000,
      service_address: '120 Main St, Austin, TX',
    });
    await personCommand(page, 'po.activate', { po_id: po.id });

    const doc = await agent<{ id: string }>('document.upload', {
      filename: `tag-invoice-${Date.now()}.pdf`,
      content_base64: pdfPages([
        ['TAGGING VENDOR', 'Invoice #: TAG-100', 'Total: $450.00', '120 Main Street'],
      ]).toString('base64'),
    });

    const today = new Date().toISOString().slice(0, 10);
    const created = await agent<{ bill: { id: string } }>('bill.create', {
      vendor_id: vendorId,
      invoice_number: 'TAG-100',
      invoice_date: today,
      amount_cents: 45_000,
      document_id: doc.id,
    });
    const billId = created.bill.id;

    // Bill page shows why it did not match and offers Try again.
    await page.goto(`/bills/${billId}`);
    await page.getByRole('tab', { name: /^Purchase orders/ }).click();
    await expect(
      page.getByText(/No PO number or service address was read from this invoice\. This vendor has 1 open purchase order\./),
    ).toBeVisible();
    await expect(page.getByRole('button', { name: 'Try again', exact: true })).toBeVisible();

    // Reserve against PO-TAG-E2E, then tag the service address by clicking text on the PDF.
    await page.getByRole('button', { name: /^Reserve against / }).click();
    await expect(page.getByText('Click text on the invoice that identifies this purchase order, or skip. Only what matches is saved.')).toBeVisible();

    const addrInput = page.getByRole('textbox', { name: 'Service address', exact: true });
    await addrInput.click();
    const addrRun = page.locator('.payvy-viewer-canvas .payvy-copy-run[data-run="120 Main Street"]');
    await expect(addrRun).toBeVisible();
    await addrRun.click();
    // The copy also reaches the system clipboard, for pasting outside the app.
    expect(await page.evaluate(() => navigator.clipboard.readText())).toBe('120 Main Street');
    await expect(addrInput).toHaveValue('120 Main Street');

    await expect(page.getByRole('textbox', { name: 'PO number', exact: true })).toHaveCount(0);
    const reference = page.getByRole('textbox', {name: 'Vendor reference', exact: true});
    await reference.fill('RO-999');
    await expect(page.getByText("Doesn't match this order's reference")).toBeVisible();
    await expect(page.getByLabel('Matches', {exact:true})).toBeVisible();
    await page.getByRole('button', { name: 'Save example', exact: true }).click();
    await expect(addrInput).toHaveCount(0);

    // Vendor page lists the learned example with Retire…
    await page.goto(`/vendors/${vendorId}`);
    await page.getByRole('tab', { name: 'Purchase orders', exact: true }).click();
    const poSection = page.locator('#purchase-orders');
    await expect(poSection.getByText('Learned PO matching examples')).toBeVisible();
    await expect(poSection.getByText('“120 Main Street”')).toBeVisible();
    await expect(poSection.getByRole('button', { name: 'Retire…', exact: true })).toHaveCount(1);
    await expect(poSection.getByText(/RO-999/)).toHaveCount(0);
  } finally {
    if (!before.enabled) {
      await personCommand(page, 'po.configure', { enabled: false });
    }
  }
});

for (const override of [false, true]) {
  test(`wrong address warns before reserving and allows ${override ? 'keeping the choice' : 'the matching order'}`, async ({page}) => {
    const settings = await agent<{enabled:boolean}>('po.settings', {});
    if (!settings.enabled) await personCommand(page, 'po.configure', {enabled:true});
    try {
      const vendorId = await vendor(`Birch Workshop ${override ? 'East' : 'West'}`);
      const me = await (await page.request.get('/auth/session')).json();
      const correct = override ? 'PO-510' : 'PO-410';
      const wrong = override ? 'PO-501' : 'PO-401';
      for (const [number, address] of [[correct, '48 Birch Road'], [wrong, '84 Birch Road']]) {
        const po = await agent<{id:string}>('po.create', {vendor_id: vendorId, po_number:number, owner:me.person.actor,
          service_address:address, period_start:'2026-10-27',period_end:'2026-11-23',authorized_cents:10000});
        await personCommand(page, 'po.activate', {po_id:po.id});
      }
      const invoice = await agent<{bill:{id:string}}>('bill.create', {vendor_id:vendorId, invoice_number:'WS-01',
        invoice_date:'2026-11-01',amount_cents:1200,service_address:'48 Birch Rd.',po_number:override ? wrong : 'unrecognized'});
      if (override) {
        const bill = await agent<{purchase_orders:{allocations:{allocation_id:string}[]}}>('bill.get',{bill_id:invoice.bill.id});
        await agent('po.allocation_reverse', {allocation_id:bill.purchase_orders.allocations[0]!.allocation_id, reason:'Review the different address'});
      }
      await page.goto(`/bills/${invoice.bill.id}`);
      await page.getByRole('tab',{name:/^Purchase orders/}).click();
      const available = page.getByRole('region',{name:'Available purchase orders'});
      const rows = available.locator('.payvy-po-row');
      await expect(rows.filter({hasText: correct})).toContainText('Same address');
      await expect(rows.first()).toContainText('In period');
      if (!override) await expect(available.getByRole('heading',{name:'Other purchase orders'})).toBeVisible();
      await available.getByRole('button',{name:`Reserve against ${wrong}`}).click();
      const dialog = page.getByRole('dialog');
      await expect(dialog).toContainText(`This invoice prints 48 Birch Rd., which matches ${correct} (Oct 27 – Nov 23, 2026), not this one.`);
      const read = () => agent<{purchase_orders:{allocations: {po_number:string}[]}}>('bill.get',{bill_id:invoice.bill.id});
      expect((await read()).purchase_orders.allocations).toHaveLength(0);
      await dialog.getByRole('button',{name: override ? 'Reserve here anyway' : `Use ${correct}`}).click();
      await expect(page.getByRole('region',{name:'Matched purchase orders'})).toContainText(override ? wrong : correct);
      expect((await read()).purchase_orders.allocations.map(a => a.po_number)).toEqual([override ? wrong : correct]);
      if (override) await expect(page.getByRole('button',{name:'Save example'})).toHaveCount(0);
    } finally {
      if (!settings.enabled) await personCommand(page, 'po.configure', {enabled:false});
    }
  });
}
