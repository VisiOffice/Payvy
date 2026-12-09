import { test, expect } from '@playwright/test';
import { agent, vendor } from './api';
import { pdf, pdfPages } from './pdf';

async function enabled(page: import('@playwright/test').Page, on: boolean) {
  await page.goto('/settings/company');
  const button = page.getByRole('button',{name:on ? 'Enable invoice line review' : 'Turn off new line reviews'});
  await expect(page.getByRole('button',{name:/Enable invoice line review|Turn off new line reviews/})).toBeVisible();
  if (await button.count()) await button.click();
  await expect(page.getByRole('button',{name:on ? 'Turn off new line reviews' : 'Enable invoice line review'})).toBeVisible();
}

test.afterEach(async ({page}) => { await enabled(page,false); });

test('discount lines can be corrected, saved, reloaded and carried to the bill', async ({page}) => {
  await enabled(page,true);
  {
    // A unique vendor exercises the unresolved-vendor path: lines must still show.
    const id = await vendor('Line review electric');
    const doc = await agent<{id:string}>('document.upload',{filename:'line-review.pdf',content_base64:pdf(['Invoice 30117','Line review pilot','12/2 Romex, 250 ft (2) 238.00','20A breakers (10) 112.50','Contractor discount 10% -35.05','Tax 26.18','Total 341.63']).toString('base64')});
    await agent('document.extract',{document_id:doc.id});
    await page.goto(`/inbox/${doc.id}`);
    await expect(page.getByLabel('Line amount 3',{exact:true})).toHaveValue('-35.05');
    await page.getByRole('button',{name:/^Vendor/}).click();
    await page.getByRole('option',{name:'Line review electric',exact:true}).click();
    await page.getByRole('combobox',{name:'Tax treatment',exact:true}).click();
    await page.getByRole('option',{name:'Add tax once to the rows',exact:true}).click();
    await page.getByRole('textbox',{name:/^Amount/}).fill('342.00');
    await expect(page.getByLabel('Line amount 3',{exact:true})).toHaveValue('-35.05');
    await expect(page.getByText('Difference: $0.37',{exact:true})).toBeVisible();
    await page.getByRole('textbox',{name:/^Amount/}).fill('341.63');
    await page.getByRole('checkbox',{name:'I checked the invoice details, currency and all included pages against the original'}).check();
    await page.getByRole('button',{name:'Save review',exact:true}).click();
    await expect(page.getByRole('button',{name:'Create bill',exact:true})).toBeEnabled();
    await page.reload();
    await expect(page.getByLabel('Line amount 3',{exact:true})).toHaveValue('-35.05');
    await expect(page.getByRole('button',{name:'Create bill',exact:true})).toBeEnabled();
    // A new model read cannot discard a saved correction.
    await page.getByLabel('Description 1',{exact:true}).fill('Cable for workshop');
    await page.getByRole('button',{name:'Save review',exact:true}).click();
    await expect(page.getByText('Saved · revision 2',{exact:true})).toBeVisible();
    await page.locator('.payvy-review-row').first().scrollIntoViewIfNeeded();
    await page.screenshot({path:'/tmp/payvy-invoice-review-desktop.png'});
    await page.setViewportSize({width:390,height:844});
    await page.locator('.payvy-review-row').first().scrollIntoViewIfNeeded();
    await expect(page.getByLabel('Line amount 3',{exact:true})).toBeVisible();
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)).toBe(true);
    await page.screenshot({path:'/tmp/payvy-invoice-review-mobile.png'});
    await page.setViewportSize({width:1440,height:900});
    await page.getByRole('button',{name:'Read again',exact:true}).last().click();
    await expect(page.getByText('A newer reading is available',{exact:true})).toBeVisible();
    await expect(page.getByLabel('Description 1',{exact:true})).toHaveValue('Cable for workshop');
    await page.getByRole('button',{name:'Create bill',exact:true}).click();
    await expect(page).toHaveURL(/\/bills\//);
    await expect(page.getByText('Cable for workshop',{exact:true})).toBeVisible();
    await expect(page.getByText('-$35.05',{exact:true})).toBeVisible();
    await expect(page.getByText('Invoice review · revision 2',{exact:true})).toBeVisible();
    const billId = page.url().split('/').pop()!;
    const saved=await agent<{bill:{vendor_id:string;amount_cents:number};lines:{amount_cents:number}[]}>('bill.get',{bill_id:billId});
    expect(saved.bill.vendor_id).toBe(id); expect(saved.bill.amount_cents).toBe(34163); expect(saved.lines.map(l=>l.amount_cents)).toEqual([23800,11250,-3505,2618]);
    await expect(page.getByText('Pages changed after line review',{exact:true})).toHaveCount(0);
    await agent('document.arrange',{document_id:doc.id,expected_version:0,pages:[{page:1,rotation:90}]});
    await page.reload();
    await expect(page.getByText('Pages changed after line review',{exact:true})).toBeVisible();
    await expect(page.getByText('Cable for workshop',{exact:true})).toBeVisible();
    await expect(page.getByText('-$35.05',{exact:true})).toBeVisible();
    await page.getByRole('tab',{name:'Activity',exact:true}).click();
    await expect(page.getByText('Pages rearranged: rotated page 1 to 90°')).toBeVisible();
    const changed=await agent<{invoice_review_pages_changed:boolean;lines:{amount_cents:number}[]}>('bill.get',{bill_id:billId});
    expect(changed.invoice_review_pages_changed).toBe(true);
    expect(changed.lines).toEqual(saved.lines);
    await page.getByText('Pages changed after line review',{exact:true}).scrollIntoViewIfNeeded();
    await page.screenshot({path:'/tmp/payvy-pages-after-review.png'});
  }
});

test('summary-only is an explicit person decision and editing invalidates it', async ({page}) => {
  await enabled(page,true);
  {
    await vendor('Summary review vendor');
    const doc=await agent<{id:string}>('document.upload',{filename:'summary-review.pdf',content_base64:pdf(['Sonoran Pest Control','Invoice SR-7781','summary-review-test','Total 185.00']).toString('base64')});
    await agent('document.extract',{document_id:doc.id});
    await page.goto(`/inbox/${doc.id}`);
    await page.getByRole('button',{name:/^Vendor/}).click();
    await page.getByRole('option',{name:'Summary review vendor',exact:true}).click();
    await expect(page.getByText('No line items captured',{exact:true})).toBeVisible();
    await page.getByRole('checkbox',{name:'I checked the invoice details, currency and all included pages against the original'}).check();
    await page.getByRole('button',{name:'Save review',exact:true}).click();
    await expect(page.getByRole('button',{name:'Create bill',exact:true})).toBeDisabled();
    await page.getByRole('button',{name:'Use summary-only bill…',exact:true}).click();
    await page.getByRole('textbox',{name:/^Summary-only reason/}).fill('This invoice only prints a total');
    await page.getByRole('button',{name:'Accept summary-only',exact:true}).click();
    await expect(page.getByRole('button',{name:'Create bill',exact:true})).toBeEnabled();
    await page.getByRole('textbox',{name:/^Amount/}).fill('186.00');
    await expect(page.getByRole('button',{name:'Create bill',exact:true})).toBeDisabled();
    await page.getByRole('button',{name:'Save review',exact:true}).click();
    await expect(page.getByText('Saved · revision 3',{exact:true})).toBeVisible();
    await page.reload();
    await expect(page.getByRole('button',{name:'Create bill',exact:true})).toBeDisabled();
  }
});


test('multi-invoice review splits the selected pages before creating a bill', async ({page}) => {
  await enabled(page,true);
  const doc=await agent<{id:string}>('document.upload',{filename:'review-split.pdf',content_base64:pdfPages([
    ['American Reclamation','Invoice 85273','Continued on next page','review-split'],
    ['American Reclamation','Invoice 85273 continued','Total $8,034.89','review-split'],
    ['American Reclamation','Invoice 85274','Total $1,200.00','review-split'],
    ['American Reclamation','Account balance $26,923.52','review-split'],
  ]).toString('base64')});
  await page.goto(`/inbox/${doc.id}`);
  await page.getByRole('button',{name:'Read it',exact:true}).click();
  await expect(page.getByText('This file has 2 invoices')).toBeVisible();
  // One invoice at a time is the Pages view; the cards make them all at once.
  await page.getByRole('radio',{name:'Pages',exact:true}).click();
  await expect(page.getByRole('button',{name:/^Create bill/})).toBeDisabled();
  await page.getByRole('button',{name:'Split selected pages',exact:true}).click();
  await expect(page).not.toHaveURL(new RegExp(doc.id));
  await expect(page.getByRole('region',{name:'Pages'}).getByText('2 pages')).toBeVisible();
  await expect(page.getByRole('region',{name:'Line item review'})).toBeVisible();
  await expect(page.getByRole('button',{name:/^Create bill/})).toBeDisabled();
});


test('richer reader checks source and quantity and pins reviewed metadata', async ({page}) => {
  await enabled(page,true);
  await page.getByRole('button',{name:'Enable richer reader',exact:true}).click();
  await expect(page.getByRole('button',{name:'Turn off richer reader',exact:true})).toBeVisible();
  await vendor('Richer review vendor');
  const doc=await agent<{id:string}>('document.upload',{filename:'richer.pdf',content_base64:pdf(['Richer review vendor','Invoice V2-UI','Date 2026-11-11','USD','Disposal 2.5 ton 12.345 30.86','Total 30.86']).toString('base64')});
  await agent('document.extract',{document_id:doc.id});
  await page.goto(`/inbox/${doc.id}`);
  await page.getByText('Details and source · line 1',{exact:true}).click();
  await expect(page.getByLabel('Quantity 1',{exact:true})).toHaveValue('2.5');
  await expect(page.getByLabel('Unit price 1',{exact:true})).toHaveValue('12.345');
  await page.getByRole('button',{name:'Show quantity on page 1',exact:true}).click();
  await page.getByLabel('Quantity 1',{exact:true}).fill('3');
  await page.getByRole('checkbox',{name:'I checked the invoice details, currency and all included pages against the original'}).check();
  await page.getByRole('button',{name:'Save review',exact:true}).click();
  await expect(page.getByText('Saved · revision 1',{exact:true})).toBeVisible();
  await expect(page.getByRole('button',{name:'Create bill',exact:true})).toBeDisabled();
  await expect(page.getByText(/Quantity × rate differs/)).toBeVisible();
  await page.getByLabel('Quantity 1',{exact:true}).fill('2.5');
  await page.getByRole('button',{name:'Save review',exact:true}).click();
  await expect(page.getByText('Saved · revision 2',{exact:true})).toBeVisible();
  await expect(page.getByRole('button',{name:'Create bill',exact:true})).toBeEnabled();
  await page.setViewportSize({width:390,height:844});
  await page.getByRole('radio',{name:'Invoice details',exact:true}).click();
  await page.getByLabel('Quantity 1',{exact:true}).scrollIntoViewIfNeeded();
  expect(await page.evaluate(()=>document.documentElement.scrollWidth <= innerWidth)).toBe(true);
  await page.screenshot({path:'/tmp/payvy-extraction-v2-mobile.png'});
  await page.setViewportSize({width:1440,height:900});
  await page.getByLabel('Quantity 1',{exact:true}).scrollIntoViewIfNeeded();
  await page.screenshot({path:'/tmp/payvy-extraction-v2-desktop.png'});
  await page.getByRole('button',{name:'Create bill',exact:true}).click();
  await expect(page).toHaveURL(/\/bills\//);
  await expect(page.getByText(/unit price: 12.345/)).toBeVisible();
  const bill=await agent<{invoice_review:{payload:{rows:{details:{quantity:string;unit_price:string}}[]}}}>('bill.get',{bill_id:page.url().split('/').pop()!});
  expect(bill.invoice_review.payload.rows[0]!.details.quantity).toBe('2.5');
  expect(bill.invoice_review.payload.rows[0]!.details.unit_price).toBe('12.345');
});

test('a manual saved review keeps its null extraction when a reading arrives', async ({ page }) => {
  await enabled(page, true);
  const chosen = await vendor('Clover Ledge');
  const doc = await agent<{id: string}>('document.upload', {
    filename: 'clover.pdf', content_base64: pdf(['Clover Ledge - East', 'Invoice CL-41', 'Account CL-7', 'Service 12.00']).toString('base64'),
  });
  await agent('document.review_save', { document_id: doc.id, extraction_id: null, request_id: crypto.randomUUID(),
    expected_version: 0, arrangement_version: 0, payload: { vendor_id: chosen, invoice_number: 'CL-41',
      invoice_date: '2026-11-11', due_date: null, total: '12.00', currency: 'USD', memo: '', tax: '',
      tax_basis: 'included', source_checked: true, rows: [{id: 'service', description: 'Service', amount: '12.00'}] },
  });
  await agent('document.submit_reading', { document_id: doc.id, reading: {
    kind: 'invoice', vendor_name: 'Clover Ledge - East', account_number: 'CL-7', invoice_number: 'CL-41',
    invoice_date: '2026-11-11', total: '12.00', currency: 'USD', lines: [{description: 'Service', amount: '12.00'}],
  } });
  await page.goto(`/inbox/${doc.id}`);
  await expect(page.getByText('A newer reading is available', { exact: true })).toBeVisible();
  await expect(page.getByRole('checkbox', { name: /Remember account/ })).toHaveCount(0);
  const request = page.waitForRequest('**/api/commands/bill.create');
  await page.getByRole('button', { name: 'Create bill', exact: true }).click();
  const input = (await request).postDataJSON().input;
  expect(input).not.toHaveProperty('extraction_id');
  expect(input).not.toHaveProperty('remember_account');
  await expect(page).toHaveURL(/\/bills\//);
});
