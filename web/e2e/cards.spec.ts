// A vendor that keeps one of the company's cards: a person links the card on
// the vendor page, Payvy reads its charges from the (fake) bank, and a person
// decides the charges Payvy can't pair with a bill on its own.
import { expect, test, type Page } from '@playwright/test';
import { agent, bill, state, vendor } from './api';
import fs from 'node:fs';
import { TEST_CLOCK } from './env';

async function personCommand(page: Page, command: string, input: object, check = expect) {
  const res = await page.request.post(`/api/commands/${command}`, {
    headers: { 'x-payvy-client': 'web' }, data: { mode: 'commit', input },
  });
  check(res.ok(), await res.text()).toBeTruthy();
}

async function charge(id: string, dollars: number, cardId = 'card-bins') {
  const res = await fetch(`${state().mercuryUrl}/test/charge`, {
    method: 'POST',
    body: JSON.stringify({ id, cardId, amount: -dollars, at: new Date().toISOString() }),
  });
  expect(res.ok, await res.text()).toBeTruthy();
}

test('a person links the card a vendor keeps, then matches and dismisses its charges', async ({ page }) => {
  const id = await vendor('Card vendor');
  await expect(agent('vendor.link_card', { vendor_id: id, card_id: 'card-bins' })).rejects.toThrow(/403|person/);
  await personCommand(page, 'bank.connect', { provider: 'mercury', environment: 'sandbox', token: 'fake-mercury-token', replace: true });
  try {
    await page.goto(`/vendors/${id}`);
    await page.getByRole('tab', { name: /^Payment/ }).click();
    await expect(page.getByRole('heading', { name: 'Card on file' })).toBeVisible();
    await page.getByRole('button', { name: 'Link a card…' }).click();
    await page.getByRole('combobox', { name: 'Card at the bank' }).click();
    await page.getByRole('option', { name: /••4242 · Bins/ }).click();
    await page.getByRole('button', { name: 'Link card' }).click();
    const funding = page.getByRole('dialog');
    await expect(funding.getByRole('heading', {name: "Let Payvy set card ••4242's limit?"})).toBeVisible();
    await expect(funding.getByText('Nothing released yet')).toBeVisible();
    if (process.env.PAYVY_E2E_SHOTS) await page.waitForTimeout(600);
    if (process.env.PAYVY_E2E_SHOTS) await page.screenshot({ path: `${process.env.PAYVY_E2E_SHOTS}/funding-dialog-new.png` });
    await funding.getByRole('button', { name: "I'll set it at the bank" }).click();
    await expect(page.getByText('Limit set at the bank', {exact: true})).toBeVisible();
    const linked = await agent<{cards: {funding: string}[]}>('vendor.get', {vendor_id: id});
    expect(linked.cards.map(c => c.funding)).toEqual(['open']);
    await expect(page.getByRole('cell').filter({ hasText: '••4242 · Bins' })).toBeVisible();
    await expect(page.getByText(/releasing a bill sends no transfer/)).toBeVisible();

    // Two bills of $750: a $750 charge could be either, so a person says which.
    const today = new Date().toISOString().slice(0, 10);
    const first = await bill({ vendor_id: id, invoice_number: 'CARD-1', invoice_date: today, amount_cents: 75_000 });
    await bill({ vendor_id: id, invoice_number: 'CARD-2', invoice_date: today, amount_cents: 75_000 });
    await charge('card-txn-1', 750);
    await charge('card-txn-fee', 35);
    await agent('card.sync', {});
    await page.reload();
    await expect(page.getByText(/match it to a bill, or dismiss it/)).toHaveCount(2);

    // Newest first: the fee, then the $750. Only open charges offer a choice.
    await page.getByRole('button', { name: 'Match to a bill…' }).last().click();
    await page.getByRole('combobox', { name: 'Bill this charge paid' }).click();
    await page.getByRole('option', { name: /CARD-1/ }).click();
    await page.getByRole('button', { name: 'Match', exact: true }).click();
    // Not released yet: the charge waits on the bill's release.
    await expect(page.getByText(/charged before the bill was released/)).toBeVisible();

    await page.getByRole('button', { name: 'Dismiss…' }).click();
    await page.getByLabel('Why it pays no bill').fill('late fee, disputed');
    await page.getByRole('button', { name: 'Dismiss', exact: true }).click();
    await expect(page.getByText('Dismissed: late fee, disputed')).toBeVisible();
    await expect(page.getByText(/match it to a bill, or dismiss it/)).toHaveCount(0);

    const matched = await agent<{ card_charge: { transaction_id: string; rule: string } }>('bill.get', { bill_id: first });
    expect(matched.card_charge).toMatchObject({ transaction_id: 'card-txn-1', rule: 'person' });

    await page.setViewportSize({ width: 390, height: 844 });
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)).toBe(true);
    const panel = page.locator('.payvy-card-table');
    expect(await panel.locator('.astryx-table-scroll-wrapper').evaluate(el => el.scrollWidth <= el.clientWidth)).toBe(true);
    const actions = await panel.getByRole('button', {name: 'Actions for card 4242'}).boundingBox();
    const bounds = await panel.boundingBox();
    expect(actions!.x + actions!.width).toBeLessThanOrEqual(bounds!.x + bounds!.width);
    await page.getByRole('heading', { name: 'Card on file' }).scrollIntoViewIfNeeded();
    await page.screenshot({ path: 'test-results/card-on-file-mobile.png', fullPage: true });
  } finally {
    await personCommand(page, 'bank.disconnect', { provider: 'mercury' });
  }
});

test('a site card funds its released bill and rests at zero after the vendor charges it', async ({ page }, info) => {
  test.setTimeout(90_000);
  const settings = await agent<{enabled:boolean}>('po.settings', {});
  if (!settings.enabled) await personCommand(page, 'po.configure', {enabled:true});
  const vendorId = await vendor('Harbor Maintenance');
  const site = await agent<{ site: { id: string } }>('site.create', { vendor_id: vendorId, name: 'North depot', service_address: '18 Harbor Way' });
  await personCommand(page, 'bank.connect', { provider: 'mercury', environment: 'sandbox', token: 'fake-mercury-token', replace: true });
  try {
    await page.goto(`/vendors/${vendorId}?tab=payment`);
    await page.getByRole('button', { name: 'Issue a virtual card' }).click();
    const dialog = page.getByRole('dialog');
    await dialog.getByRole('combobox', { name: 'Cardholder' }).click();
    await page.getByRole('option', { name: 'Test Cardholder' }).click();
    await dialog.getByRole('combobox', { name: 'Use this card for' }).click();
    await page.getByRole('option', { name: 'Specific sites' }).click();
    await dialog.getByRole('combobox', { name: 'Sites', exact: true }).click();
    await page.getByRole('option', { name: 'North depot' }).click();
    await page.keyboard.press('Escape');
    await dialog.getByRole('button', { name: 'Review card' }).click();
    await expect(dialog.getByText('$0.00 yearly')).toBeVisible();
    for (const [width, scheme] of [[1280,'light'],[390,'dark']] as const) {
      await page.setViewportSize({width,height:840});
      await page.emulateMedia({colorScheme:scheme});
      await page.screenshot({path:info.outputPath(`issue-funded-card-${scheme}.png`),animations:'disabled'});
    }
    await dialog.getByRole('button', { name: 'Confirm and issue card' }).click();
    // The review names the mode too, so wait for the card's own row.
    await expect(page.locator('.payvy-card-table').getByText('Limit follows released bills', { exact: true })).toBeVisible();
    const { cards } = await agent<{ cards: { id: string; last_four: string; on_file_with?: { vendor_id: string } }[] }>('bank.cards', {});
    const issued = cards.find(c => c.on_file_with?.vendor_id === vendorId)!;
    expect(issued.last_four).toBe('8402');
    const response = await fetch(`${state().mercuryUrl}/test/charge`, {method:'POST',body:JSON.stringify({id:'declined-before-release',cardId:issued.id,amount:-0.01})});
    expect(response.status).toBe(422);
    const vendorRecord = await agent<{cards: {id: string; site_ids: string[]}[]}>('vendor.get',{vendor_id:vendorId});
    expect(vendorRecord.cards[0]?.site_ids).toEqual([site.site.id]);

    const proposal = await agent<{proposal_id:string}>('workflow.propose', {vendor_id:vendorId, workflow:{steps:[{id:'pay',type:'pay',release:'manual'}]}});
    await personCommand(page, 'workflow.accept', {proposal_id:proposal.proposal_id});
    const today = new Date().toISOString().slice(0,10);
    const po = await agent<{id:string;site_id:string}>('po.create', {vendor_id:vendorId,po_number:'NORTH-FUNDED',owner:'robert',authorized_cents:10000,service_address:'18 Harbor Way'});
    expect(po.site_id).toBe(site.site.id);
    await personCommand(page, 'po.activate', {po_id:po.id});
    const invoice = await agent<{bill:{id:string}}>('bill.create', {vendor_id:vendorId,invoice_number:'NORTH-100',invoice_date:today,amount_cents:10000,po_number:'NORTH-FUNDED'});
    await page.goto(`/bills/${invoice.bill.id}`);
    await page.getByRole('button', {name:'Pay…',exact:true}).click();
    await expect(page.getByText("••8402 · Sets the card's limit to cover this bill's $100.00")).toBeVisible();
    await page.screenshot({path:info.outputPath('funded-release.png'),animations:'disabled'});
    await page.getByRole('button',{name:'Release', exact:true}).click();
    await expect(page.getByText(/Funded · waiting for the charge since/)).toBeVisible();
    const authorizedAt = new Date();
    let now = authorizedAt.toISOString();
    const purchase = async (id:string, amount:number) => fetch(`${state().mercuryUrl}/test/charge`, {method:'POST',body:JSON.stringify({id,cardId:issued.id,amount:-amount,at:now})});
    expect((await purchase('over-release',100.01)).status).toBe(422);
    expect((await purchase('unmatched',30)).status).toBe(200);
    await agent('card.sync', {});
    expect((await purchase('too-much-inside',100)).status).toBe(422);
    // A day later the $30 stray still counts against the yearly limit:
    // the bank limit stays at $100 and the room stays $70.
    now = new Date(authorizedAt.getTime() + 24*60*60*1000).toISOString();
    fs.writeFileSync(TEST_CLOCK, now);
    await Promise.all([
      agent('card.sync', {}),
      agent('card.reconcile', {vendor_card_id: vendorRecord.cards[0]!.id}),
    ]);
    await expect.poll(async () => {
      const {cards} = await agent<{cards: {id: string; last_limit_cents: number}[]}>('vendor.get', {vendor_id: vendorId});
      return cards.find(c => c.id === vendorRecord.cards[0]!.id)?.last_limit_cents;
    }).toBe(10000);
    expect((await purchase('too-much-after-a-day',100)).status).toBe(422);
    // Thirty days later it still counts: a paid amount never comes back
    // on its own under a yearly window.
    now = new Date(authorizedAt.getTime() + 31*24*60*60*1000).toISOString();
    fs.writeFileSync(TEST_CLOCK, now);
    await agent('card.sync', {});
    expect((await purchase('too-much-after-a-month',100)).status).toBe(422);
    // Back to the real clock before using the signed-in page again: a
    // month of test time would expire its session.
    fs.rmSync(TEST_CLOCK, {force:true});
    await page.goto(`/vendors/${vendorId}?tab=payment`);
    await expect(page.getByText('$100.00 yearly', {exact:true})).toBeVisible();
    await page.getByRole('button', {name:'Dismiss…'}).click();
    await page.getByLabel('Why it pays no bill').fill('Settled separately by accounting');
    await page.getByRole('button', {name:'Dismiss',exact:true}).click();
    // Dismissing offsets the stray in the bank limit, so the limit
    // figure rises to $130 while the chargeable room is the $100 bill.
    await expect(page.getByText('$130.00 yearly', {exact:true})).toBeVisible();
    expect((await purchase('vendor-charge',100)).status).toBe(200);
    await agent('card.sync', {});
    expect((await agent<{bill:{state:string}}>('bill.get',{bill_id:invoice.bill.id})).bill.state).toBe('paid');
    await page.goto(`/vendors/${vendorId}?tab=payment`);
    await expect(page.getByText('$0.00 yearly', {exact:true})).toBeVisible();
    expect((await purchase('after-pairing',0.01)).status).toBe(422);
  } finally {
    fs.rmSync(TEST_CLOCK, {force:true});
    await personCommand(page, 'bank.disconnect', {provider:'mercury'}, expect.soft);
    if (!settings.enabled) await personCommand(page, 'po.configure', {enabled:false}, expect.soft);
  }
});

test('releasing on a card with its limit set at the bank explains what the vendor can charge', async ({ page }) => {
  const name = 'Card release vendor';
  const id = await vendor(name);
  const proposal = await agent<{proposal_id: string}>('workflow.propose', {
    vendor_id: id, workflow: {steps: [{id: 'pay', type: 'pay', release: 'manual'}]},
  });
  await personCommand(page, 'workflow.accept', {proposal_id: proposal.proposal_id});
  await personCommand(page, 'bank.connect', {provider: 'mercury', environment: 'sandbox', token: 'fake-mercury-token', replace: true});
  try {
    await personCommand(page, 'vendor.link_card', {vendor_id: id, card_id: 'card-bins'});
    const number = 'CARD-RELEASE';
    const b = await bill({vendor_id: id, invoice_number: number, invoice_date: new Date().toISOString().slice(0, 10), amount_cents: 22995});
    const note = `This card's limit is set at the bank, so releasing won't change what ${name} can charge.`;
    const dialog = page.getByRole('dialog');
    await page.goto('/bills');
    await page.getByLabel('Search bills').fill(number);
    await page.getByRole('checkbox', {name: new RegExp(`invoice ${number}$`)}).check();
    await page.getByRole('button', {name: 'Release…'}).click();
    await expect(dialog.getByText(note)).toBeVisible();

    await page.goto(`/bills/${b}`);
    await page.getByRole('button', {name: 'Pay…', exact: true}).click();
    await expect(dialog.getByText(note)).toBeVisible();
    await dialog.getByRole('button', {name: 'Release', exact: true}).click();
    await expect(dialog).toHaveCount(0);
    await page.goto(`/vendors/${id}?tab=payment`);
    const funding = page.getByRole('cell').filter({hasText: 'Limit set at the bank'});
    await funding.getByRole('button', {name: 'Change', exact: true}).click();
    await expect(dialog.getByRole('heading', {name: "Let Payvy set card ••4242's limit?"})).toBeVisible();
    await expect(dialog.getByText(/only for bills you've released/)).toBeVisible();
    await expect(dialog.getByText('$229.95', {exact: true}).first()).toBeVisible();
    await expect(dialog.getByText('1 released bill')).toBeVisible();
    await expect(dialog.getByText(/Limit after this change: .* yearly\./)).toBeVisible();
    if (process.env.PAYVY_E2E_SHOTS) await page.waitForTimeout(600);
    if (process.env.PAYVY_E2E_SHOTS) await page.screenshot({ path: `${process.env.PAYVY_E2E_SHOTS}/funding-dialog.png` });
    // Following bills is routine, so the preview carries no confirmation token.
    await dialog.getByRole('button', {name: 'Let Payvy set it'}).click();
    await expect(dialog).toHaveCount(0);
    await expect(page.getByText('Limit follows released bills', {exact: true})).toBeVisible();
    const after = await agent<{cards: {id: string; funding: string}[]}>('vendor.get', {vendor_id: id});
    expect(after.cards.map(c => c.funding)).toEqual(['per_bill']);
    // Hand the limit back so the bank can be disconnected.
    await page.getByRole('cell').filter({hasText: 'Limit follows released bills'}).getByRole('button', {name: 'Change', exact: true}).click();
    await expect(dialog.getByText(/Payvy will stop changing this card's limit/)).toBeVisible();
    await dialog.getByRole('button', {name: 'Stop following bills'}).click();
    await expect(dialog).toHaveCount(0);
    await expect(page.getByText('Limit set at the bank', {exact: true})).toBeVisible();
  } finally {
    await personCommand(page, 'bank.disconnect', {provider: 'mercury'});
  }
});

test('a person matches one card charge to several bills in the browser', async ({ page }) => {
  const id = await vendor('North Haulers');
  await personCommand(page, 'bank.connect', { provider: 'mercury', environment: 'sandbox', token: 'fake-mercury-token', replace: true });
  try {
    await personCommand(page, 'vendor.link_card', { vendor_id: id, card_id: 'card-fuel' });
    const today = new Date().toISOString().slice(0, 10);
    // Unreleased bills so Payvy leaves the $689.85 charge for a person.
    const b1 = await bill({ vendor_id: id, invoice_number: 'MULTI-1', invoice_date: today, amount_cents: 22_995 });
    const b2 = await bill({ vendor_id: id, invoice_number: 'MULTI-2', invoice_date: today, amount_cents: 22_995 });
    const b3 = await bill({ vendor_id: id, invoice_number: 'MULTI-3', invoice_date: today, amount_cents: 22_995 });
    await charge('card-txn-multi', 689.85, 'card-fuel');
    await agent('card.sync', {});

    await page.goto(`/vendors/${id}?tab=payment`);
    await expect(page.getByText('$689.85')).toBeVisible();
    await page.getByRole('button', { name: 'Match to a bill…' }).click();
    await page.getByRole('combobox', { name: 'Bill this charge paid' }).click();
    await page.getByRole('option', { name: /MULTI-1/ }).click();
    await page.getByRole('option', { name: /MULTI-2/ }).click();
    await page.getByRole('option', { name: /MULTI-3/ }).click();
    await expect(page.getByText(/Selected 3 bills · \$689\.85/)).toBeVisible();
    await page.getByRole('button', { name: 'Match', exact: true }).click();

    await expect(page.getByRole('link', { name: 'MULTI-1' })).toBeVisible();
    await expect(page.getByRole('link', { name: 'MULTI-2' })).toBeVisible();
    await expect(page.getByRole('link', { name: 'MULTI-3' })).toBeVisible();

    for (const billId of [b1, b2, b3]) {
      const got = await agent<{ card_charge: { transaction_id: string; rule: string; bills: { bill_id: string }[] } }>('bill.get', { bill_id: billId });
      expect(got.card_charge.transaction_id).toBe('card-txn-multi');
      expect(got.card_charge.rule).toBe('person');
      expect(got.card_charge.bills).toHaveLength(3);
    }

    await page.goto(`/bills/${b1}`);
    await expect(page.getByText('Paid together with')).toBeVisible();
    await expect(page.getByRole('link', { name: 'MULTI-2' })).toBeVisible();
    await expect(page.getByRole('link', { name: 'MULTI-3' })).toBeVisible();
  } finally {
    await personCommand(page, 'bank.disconnect', { provider: 'mercury' });
  }
});
