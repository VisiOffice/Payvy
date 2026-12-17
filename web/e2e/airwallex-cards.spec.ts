// Cards on file through Airwallex Issuing: linking an existing card, matching
// and dismissing charges, issuing a virtual commercial card under a delegate
// cardholder, per-bill ALL_TIME limits on release, and Bank settings scopes.
import { expect, test, type Page } from '@playwright/test';
import { agent, bill, state, vendor } from './api';

async function personCommand<T = unknown>(page: Page, command: string, input: object, check = expect): Promise<T> {
  const res = await page.request.post(`/api/commands/${command}`, {
    headers: { 'x-payvy-client': 'web' },
    data: { mode: 'commit', input },
  });
  const text = await res.text();
  check(res.ok(), text).toBeTruthy();
  return JSON.parse(text).result as T;
}

async function airwallexCharge(
  id: string,
  dollars: number,
  cardId = 'awx-card-bins',
  opts: { status?: string; direction?: string; lifecycleId?: string } = {},
) {
  return fetch(`${state().airwallexUrl}/test/charge`, {
    method: 'POST',
    body: JSON.stringify({
      id,
      cardId,
      amount: dollars,
      status: opts.status ?? 'CLEARED',
      direction: opts.direction ?? 'DEBIT',
      lifecycleId: opts.lifecycleId ?? id,
      at: new Date().toISOString(),
    }),
  });
}

test('Airwallex bank settings show Issuing scopes and a person links an Airwallex card', async ({ page }) => {
  await page.goto('/settings/bank');
  // Open Airwallex tab in the connect card and verify Issuing permissions + non-needed note.
  const addBtn = page.getByRole('button', { name: 'Add another bank' });
  if (await addBtn.isVisible().catch(() => false)) await addBtn.click();
  await page.getByRole('radio', { name: 'Airwallex' }).click();
  await expect(page.getByText(/Issuing → Cardholders: Read \/ Write/)).toBeVisible();
  await expect(page.getByText(/Issuing → Cards: Read \/ Write/)).toBeVisible();
  await expect(page.getByText(/Issuing → Authorizations and Transactions: Read/)).toBeVisible();
  await expect(page.getByText('PAN Tokens and Digital Wallet Tokens are not needed.')).toBeVisible();

  const id = await vendor('Ridgeway Hauling');
  await expect(agent('vendor.link_card', { vendor_id: id, card_id: 'awx-card-bins' })).rejects.toThrow(/403|person/);

  const connected = await personCommand<{ connection: { id: string } }>(page, 'bank.connect', {
    provider: 'airwallex',
    client_id: 'fake-awx-cid',
    api_key: 'fake-awx-key',
    environment: 'sandbox',
    replace: true,
  });
  try {
    await page.goto(`/vendors/${id}`);
    await page.getByRole('tab', { name: /^Payment/ }).click();
    await expect(page.getByRole('heading', { name: 'Card on file' })).toBeVisible();
    await page.getByRole('button', { name: 'Link a card…' }).click();
    await page.getByRole('combobox', { name: 'Card at the bank' }).click();
    await page.getByRole('option', { name: /••6142 · Ridgeway Bins/ }).click();
    await page.getByRole('button', { name: 'Link card' }).click();
    const funding = page.getByRole('dialog');
    await expect(funding.getByRole('heading', { name: "Let Payvy set card ••6142's limit?" })).toBeVisible();
    await funding.getByRole('button', { name: "I'll set it at the bank" }).click();
    await expect(page.getByText('Limit set at the bank', { exact: true })).toBeVisible();
    await expect(page.getByRole('cell').filter({ hasText: '••6142 · Ridgeway Bins' })).toBeVisible();

    // Two $750 bills: a $750 cleared charge is ambiguous, so a person matches it and dismisses a fee.
    const today = new Date().toISOString().slice(0, 10);
    const first = await bill({ vendor_id: id, invoice_number: 'AWX-1', invoice_date: today, amount_cents: 75_000 });
    await bill({ vendor_id: id, invoice_number: 'AWX-2', invoice_date: today, amount_cents: 75_000 });
    expect((await airwallexCharge('lc-awx-1', 750)).ok).toBeTruthy();
    expect((await airwallexCharge('lc-awx-fee', 25)).ok).toBeTruthy();
    await agent('card.sync', {});
    await page.reload();
    await expect(page.getByText(/match it to a bill, or dismiss it/)).toHaveCount(2);

    await page.getByRole('button', { name: 'Match to a bill…' }).last().click();
    await page.getByRole('combobox', { name: 'Bill this charge paid' }).click();
    await page.getByRole('option', { name: /AWX-1/ }).click();
    await page.getByRole('button', { name: 'Match', exact: true }).click();
    await expect(page.getByText(/charged before the bill was released/)).toBeVisible();

    await page.getByRole('button', { name: 'Dismiss…' }).click();
    await page.getByLabel('Why it pays no bill').fill('disputed service fee');
    await page.getByRole('button', { name: 'Dismiss', exact: true }).click();
    await expect(page.getByText('Dismissed: disputed service fee')).toBeVisible();

    const matched = await agent<{ card_charge: { transaction_id: string; rule: string } }>('bill.get', { bill_id: first });
    expect(matched.card_charge).toMatchObject({ transaction_id: 'lc-awx-1', rule: 'person' });
  } finally {
    await personCommand(page, 'bank.disconnect', { connection_id: connected.connection.id }, expect.soft);
  }
});

test('an Airwallex virtual card funds released bills on an all-time limit', async ({ page }) => {
  test.setTimeout(90_000);
  const settings = await agent<{ enabled: boolean }>('po.settings', {});
  if (!settings.enabled) await personCommand(page, 'po.configure', { enabled: true });

  const vendorId = await vendor('Pinecrest Freight');
  const connected = await personCommand<{ connection: { id: string } }>(page, 'bank.connect', {
    provider: 'airwallex',
    client_id: 'fake-awx-cid',
    api_key: 'fake-awx-key',
    environment: 'sandbox',
    replace: true,
  });
  try {
    const po = await agent<{ id: string }>('po.create', {
      vendor_id: vendorId,
      po_number: 'PINE-AWX',
      owner: 'robert',
      authorized_cents: 100_000,
    });
    await personCommand(page, 'po.activate', { po_id: po.id });

    await page.goto(`/vendors/${vendorId}?tab=payment`);
    await page.getByRole('button', { name: 'Issue a virtual card' }).click();
    const dialog = page.getByRole('dialog');
    await expect(dialog.getByRole('combobox', { name: 'Delegate cardholder' })).toBeVisible();
    await dialog.getByRole('combobox', { name: 'Use this card for' }).click();
    await page.getByRole('option', { name: 'Specific purchase orders' }).click();
    await dialog.getByRole('combobox', { name: 'Purchase orders' }).click();
    await page.getByRole('option', { name: /PINE-AWX/ }).click();
    await page.keyboard.press('Escape');
    await dialog.getByRole('button', { name: 'Review card' }).click();
    await expect(dialog.getByText('$0.00 all-time')).toBeVisible();
    await dialog.getByRole('button', { name: 'Confirm and issue card' }).click();

    await expect(page.locator('.payvy-card-table').getByText('Limit follows released bills', { exact: true })).toBeVisible();
    const { cards } = await agent<{ cards: { id: string; last_four: string; on_file_with?: { vendor_id: string } }[] }>(
      'bank.cards',
      { connection_id: connected.connection.id },
    );
    const issued = cards.find(c => c.on_file_with?.vendor_id === vendorId)!;
    expect(issued.last_four).toMatch(/^85\d\d$/);

    // Zero all-time limit declines any charge before release.
    expect((await airwallexCharge('lc-pre-release', 0.01, issued.id)).status).toBe(422);

    const proposal = await agent<{ proposal_id: string }>('workflow.propose', {
      vendor_id: vendorId,
      workflow: { steps: [{ id: 'pay', type: 'pay', release: 'manual' }] },
    });
    await personCommand(page, 'workflow.accept', { proposal_id: proposal.proposal_id });

    const today = new Date().toISOString().slice(0, 10);
    const invoice = await agent<{ bill: { id: string } }>('bill.create', {
      vendor_id: vendorId,
      invoice_number: 'PINE-100',
      invoice_date: today,
      amount_cents: 10_000,
      po_number: 'PINE-AWX',
    });

    await page.goto(`/bills/${invoice.bill.id}`);
    await page.getByRole('button', { name: 'Pay…', exact: true }).click();
    await expect(page.getByText(`••${issued.last_four} · Sets the card's limit to cover this bill's $100.00`)).toBeVisible();
    await page.getByRole('button', { name: 'Release', exact: true }).click();
    await expect(page.getByText(/Funded · waiting for the charge since/)).toBeVisible();

    // $100.01 declines; $100.00 clears and marks the bill paid; all-time limit stays $100.00 (remaining $0).
    expect((await airwallexCharge('lc-over', 100.01, issued.id)).status).toBe(422);
    expect((await airwallexCharge('lc-pine-100', 100, issued.id)).status).toBe(200);
    await agent('card.sync', {});
    expect((await agent<{ bill: { state: string } }>('bill.get', { bill_id: invoice.bill.id })).bill.state).toBe('paid');

    await page.goto(`/vendors/${vendorId}?tab=payment`);
    await expect(page.getByText('$100.00 all-time', { exact: true })).toBeVisible();
    expect((await airwallexCharge('lc-after', 0.01, issued.id)).status).toBe(422);
  } finally {
    await personCommand(page, 'bank.disconnect', { connection_id: connected.connection.id }, expect.soft);
    if (!settings.enabled) await personCommand(page, 'po.configure', { enabled: false }, expect.soft);
  }
});
