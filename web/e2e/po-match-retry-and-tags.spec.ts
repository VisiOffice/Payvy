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
    await expect(page.getByText('Click or enter invoice text to save a matching example for this vendor.')).toBeVisible();

    const addrInput = page.getByRole('textbox', { name: 'Service address', exact: true });
    await addrInput.click();
    const addrRun = page.locator('.payvy-viewer-canvas .payvy-copy-run[data-run="120 Main Street"]');
    await expect(addrRun).toBeVisible();
    await addrRun.click();
    // The copy also reaches the system clipboard, for pasting outside the app.
    expect(await page.evaluate(() => navigator.clipboard.readText())).toBe('120 Main Street');
    await expect(addrInput).toHaveValue('120 Main Street');

    await expect(page.getByRole('textbox', { name: 'PO number', exact: true })).toBeVisible();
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
      // A printed number that names no PO, or only a PO at another street, gives way to the
      // invoice's address, so the bill is already reserved against the PO at 48 Birch Road.
      const bill = await agent<{purchase_orders:{allocations:{allocation_id:string; po_number:string}[]}}>('bill.get',{bill_id:invoice.bill.id});
      expect(bill.purchase_orders.allocations.map(a => a.po_number)).toEqual([correct]);
      await agent('po.allocation_reverse', {allocation_id:bill.purchase_orders.allocations[0]!.allocation_id, reason:'Review the different address'});
      await page.goto(`/bills/${invoice.bill.id}`);
      await page.getByRole('tab',{name:/^Purchase orders/}).click();
      const available = page.getByRole('region',{name:'Available purchase orders'});
      const rows = available.locator('.payvy-po-row');
      await expect(rows.filter({hasText: correct})).toContainText('Same address');
      await expect(rows.first()).toContainText('In period');
      if (!override) await expect(available.getByRole('heading',{name:'Other purchase orders'})).toBeVisible();
      await available.getByRole('button',{name:`Reserve against ${wrong}`}).click();
      const dialog = page.getByRole('dialog');
      await expect(dialog).toContainText(`This invoice prints 48 Birch Rd., which matches ${correct} (Oct 27 – Nov 23, 2026). You selected ${wrong}.`);
      const read = () => agent<{purchase_orders:{allocations: {po_number:string}[]}}>('bill.get',{bill_id:invoice.bill.id});
      expect((await read()).purchase_orders.allocations).toHaveLength(0);
      await dialog.getByRole('button',{name: override ? 'Reserve here anyway' : `Use ${correct}`}).click();
      await expect(page.getByRole('region',{name:'Matched purchase orders'})).toContainText(override ? wrong : correct);
      expect((await read()).purchase_orders.allocations.map(a => a.po_number)).toEqual([override ? wrong : correct]);
      if (override) await expect(page.getByRole('button',{name:'Save example'})).toBeVisible();
    } finally {
      if (!settings.enabled) await personCommand(page, 'po.configure', {enabled:false});
    }
  });
}

test('a person saves a matching field and teaches a site from the invoice after correcting an unprinted reference', async ({page}) => {
  const settings = await agent<{enabled:boolean}>('po.settings', {});
  const review = await agent<{enabled:boolean; extraction_v2_enabled:boolean}>('invoice_review.settings', {});
  try {
    if (!settings.enabled) await personCommand(page, 'po.configure', {enabled:true});
    if (!review.extraction_v2_enabled) await personCommand(page, 'invoice_review.configure', {enabled:true, extraction_v2_enabled:true});
    const vendorId = await vendor('Flint Yard Rental');
    const {site} = await agent<{site:{id:string}}>('site.create', {
      vendor_id:vendorId, name:'Flint yard', service_address:'41 Flint Road',
    });
    const me = await (await page.request.get('/auth/session')).json();
    const po = await agent<{id:string}>('po.create', {
      vendor_id:vendorId, po_number:'FY-1', owner:me.person.actor, authorized_cents:8000, site_id:site.id,
    });
    await personCommand(page,'po.activate',{po_id:po.id});
    const doc = await agent<{id:string}>('document.upload', {
      filename:'yard-invoice.pdf', content_base64:pdfPages([[
        'Flint Yard Rental', 'Invoice FY-330', 'Date 2026-11-11', 'USD', 'Order FY-1', 'Unit YD-3301',
        'Disposal 2.5 ton 12.345 30.86', 'Total 30.86',
      ]]).toString('base64'),
    });
    await agent('document.extract',{document_id:doc.id});
    await page.goto(`/inbox/${doc.id}`);
    await page.getByRole('checkbox',{name:'I checked the invoice details, currency and all included pages against the original'}).check();
    await page.getByRole('button',{name:'Save review',exact:true}).click();
    await page.getByRole('button',{name:'Create bill',exact:true}).click();
    await expect(page).toHaveURL(/\/bills\//);
    await page.getByRole('tab',{name:/^Purchase orders/}).click();
    await page.getByRole('button',{name:'Reserve against FY-1'}).click();
    const reference = page.getByRole('textbox',{name:'Vendor reference',exact:true});
    const number = page.getByRole('textbox',{name:'PO number',exact:true});
    await reference.fill('YD-9999');
    await number.fill('FY-1');
    await expect(page.getByText("Will be saved as this site's reference")).toBeVisible();
    await expect(page.getByLabel('Matches',{exact:true})).toBeVisible();
    await page.getByRole('button',{name:'Save example'}).click();
    await expect(page.getByText("PO number saved. Vendor reference wasn't saved because the invoice text doesn't contain that value.")).toBeVisible();
    const readSite = async () => (await agent<{site:{vendor_reference:string | null}}>('site.get',{site_id:site.id})).site;
    expect((await readSite()).vendor_reference).toBeNull();
    const examples = await agent<{field_examples:{field:string;quote:string}[]}>('vendor.get',{vendor_id:vendorId});
    expect(examples.field_examples.map(e => [e.field,e.quote])).toEqual([['po_reference','FY-1']]);
    await expect(number).toHaveValue('');
    await reference.fill('YD-3301');
    await expect(page.getByText("Will be saved as this site's reference")).toBeVisible();
    await page.getByRole('button',{name:'Save example'}).click();
    await expect(reference).toBeHidden();
    expect((await readSite()).vendor_reference).toBe('YD-3301');
  } finally {
    if (!review.extraction_v2_enabled) await personCommand(page,'invoice_review.configure',{enabled:review.enabled,extraction_v2_enabled:review.extraction_v2_enabled});
    if (!settings.enabled) await personCommand(page,'po.configure',{enabled:false});
  }
});

test('Reserve all reviews each conflicting order and requires a choice for a short alternate', async ({page}) => {
  const settings = await agent<{enabled:boolean}>('po.settings', {});
  try {
    if (!settings.enabled) await personCommand(page,'po.configure',{enabled:true});
    const vendorId = await vendor('Juniper Mill');
    const me = await (await page.request.get('/auth/session')).json();
    for (const [number, address, cap] of [
      ['JM-11','11 Mill Road',350],['JM-12','12 Mill Road',500],['JM-13','13 Mill Road',500],
    ] as const) {
      const {id} = await agent<{id:string}>('po.create',{vendor_id:vendorId,po_number:number,owner:me.person.actor,
        service_address:address,authorized_cents:cap});
      await personCommand(page,'po.activate',{po_id:id});
    }
    const {bill} = await agent<{bill:{id:string}}>('bill.create',{vendor_id:vendorId,invoice_number:'JM-A',
      invoice_date:'2026-11-01',amount_cents:1200,service_address:'11 Mill Road'});
    await page.goto(`/bills/${bill.id}?tab=purchase-orders`);
    await page.getByRole('textbox',{name:'Amount for JM-11'}).fill('2.00');
    await page.getByRole('button',{name:/Reserve all/}).click();
    const dialog = page.getByRole('dialog');
    const original = await dialog.innerText();
    const remaining = original.includes('You selected JM-12') ? 'JM-13' : 'JM-12';
    await expect(dialog).toContainText('$3.50 available for the $7.00 requested');
    const amount = dialog.getByRole('textbox',{name:'Amount for JM-11'});
    await amount.fill('4.00');
    await expect(dialog.getByRole('button',{name:'Use JM-11'})).toBeDisabled();
    await amount.fill('3.00');
    await expect(dialog).toContainText('$4.00 of the requested amount will stay uncovered');
    await dialog.getByRole('button',{name:'Use JM-11'}).click();
    await expect(dialog).toContainText(`You selected ${remaining}`);
    const read = async () => (await agent<{purchase_orders:{allocations:{po_number:string;amount_cents:number}[]}}>('bill.get',{bill_id:bill.id})).purchase_orders.allocations;
    expect(await read()).toHaveLength(0);
    await dialog.getByRole('button',{name:'Reserve here anyway'}).click();
    await expect(dialog).toBeHidden();
    await expect(page.getByRole('region',{name:'Matched purchase orders'})).toContainText(remaining);
    expect((await read()).map(a => [a.po_number,a.amount_cents]).sort()).toEqual([['JM-11',300],[remaining,500]]);
  } finally {
    if (!settings.enabled) await personCommand(page,'po.configure',{enabled:false});
  }
});
