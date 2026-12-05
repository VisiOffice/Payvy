// Two cards on one vendor, each scoped to its own purchase order, and
// replacing the bank token without losing the accepted payee.
import { expect, test, type Page } from '@playwright/test';
import { agent, bill, vendor } from './api';

async function personCommand<T = unknown>(page: Page, command: string, input: object, confirmTier = false): Promise<T> {
  const headers = { 'x-payvy-client': 'web' };
  if (confirmTier) {
    const prev = await page.request.post(`/api/commands/${command}`, { headers, data: { mode: 'preview', input } });
    expect(prev.ok(), await prev.text()).toBeTruthy();
    const token = ((await prev.json()) as { confirm_token: string }).confirm_token;
    const res = await page.request.post(`/api/commands/${command}`, { headers, data: { mode: 'commit', input, confirm_token: token } });
    expect(res.ok(), await res.text()).toBeTruthy();
    return ((await res.json()) as { result: T }).result;
  }
  const res = await page.request.post(`/api/commands/${command}`, { headers, data: { mode: 'commit', input } });
  expect(res.ok(), await res.text()).toBeTruthy();
  return ((await res.json()) as { result: T }).result;
}

async function activePo(page: Page, vendorId: string, number: string): Promise<string> {
  const created = await agent<{ id: string }>('po.create', {
    vendor_id: vendorId, po_number: number, owner: 'robert', authorized_cents: 100_000,
  });
  await personCommand(page, 'po.activate', { po_id: created.id });
  return created.id;
}

test('two cards scoped to two POs, and each bill shows its card', async ({ page }) => {
  test.setTimeout(90_000);
  const settings = await personCommand<{ enabled: boolean }>(page, 'po.settings', {});
  if (!settings.enabled) await personCommand(page, 'po.configure', { enabled: true });
  const v = await vendor('Scoped Card Vendor');
  await personCommand(page, 'bank.connect', { provider: 'mercury', environment: 'sandbox', token: 'fake-mercury-token' });
  try {
    const poA = await activePo(page, v, 'PO-SCA');
    await activePo(page, v, 'PO-SCB');

    await page.goto(`/vendors/${v}?tab=payment`);
    for (const [cardLabel, poNumber] of [['••4242', 'PO-SCA'], ['••1111', 'PO-SCB']] as const) {
      await page.getByRole('button', { name: 'Link a card…' }).click();
      await page.getByRole('combobox', { name: 'Card at the bank' }).click();
      await page.getByRole('option', { name: new RegExp(cardLabel.replace('•', '\\•')) }).click();
      await page.getByRole('combobox', { name: 'This card is for' }).click();
      await page.getByRole('option', { name: 'Specific purchase orders' }).click();
      await page.getByRole('combobox', { name: 'Purchase orders' }).click();
      await page.getByRole('option', { name: poNumber }).click();
      await page.keyboard.press('Escape');
      await page.getByRole('button', { name: 'Link card' }).click();
      await expect(page.getByText(poNumber, { exact: false }).first()).toBeVisible();
    }
    // The linked cards show in the page's list (a <dd> each). A bare
    // text match also hits the still-open link form's selector and its
    // options, so assert on the list entries themselves.
    await expect(page.locator('dd').filter({ hasText: '••4242' })).toBeVisible();
    await expect(page.locator('dd').filter({ hasText: '••1111' })).toBeVisible();

    // A bill on PO-SCA shows the first card on its Details tab.
    const b = await bill({ vendor_id: v, invoice_number: 'SC-1', invoice_date: '2026-11-01', amount_cents: 10_000 });
    await personCommand(page, 'po.match_apply', { bill_id: b, allocations: [{ po_id: poA, amount_cents: 10_000 }] }, true);
    await page.goto(`/bills/${b}`);
    await expect(page.getByText('Card on file')).toBeVisible();
    await expect(page.getByText('••4242').first()).toBeVisible();
  } finally {
    await personCommand(page, 'bank.disconnect', { provider: 'mercury' }).catch(() => undefined);
    if (!settings.enabled) await personCommand(page, 'po.configure', { enabled: false }).catch(() => undefined);
  }
});

test('replacing the token keeps the accepted payee', async ({ page }) => {
  test.setTimeout(90_000);
  const v = await vendor('Token Swap Vendor');
  await personCommand(page, 'bank.connect', { provider: 'mercury', environment: 'sandbox', token: 'fake-mercury-token' });
  try {
    const proposal = await agent<{ proposal: { id: string } }>('vendor.propose_payee', {
      vendor_id: v, recipient_id: 'recipient-1', method: 'ach',
    });
    await personCommand(page, 'vendor.accept_payee', { proposal_id: proposal.proposal.id });

    await page.goto('/settings/bank');
    await page.getByRole('button', { name: 'Replace token…' }).click();
    await page.getByLabel('New Mercury API token').fill('fake-mercury-token-2');
    await page.getByRole('button', { name: 'Review' }).click();
    await expect(page.getByText(/The new token reaches/)).toBeVisible();
    await page.getByRole('button', { name: 'Replace token', exact: true }).click();
    await expect(page.getByRole('region', { name: 'Notifications' }).getByText(/Token replaced/)).toBeVisible();

    // The payee is still accepted on the vendor's Payment tab.
    await page.goto(`/vendors/${v}?tab=payment`);
    await expect(page.getByText('Fake Bank Recipient')).toBeVisible();
    await expect(page.getByText(/Accepted by/)).toBeVisible();
  } finally {
    await personCommand(page, 'bank.disconnect', { provider: 'mercury' }).catch(() => undefined);
  }
});

test('an ambiguous bill can be released to pay another way', async ({ page }) => {
  test.setTimeout(90_000);
  const settings = await personCommand<{ enabled: boolean }>(page, 'po.settings', {});
  if (!settings.enabled) await personCommand(page, 'po.configure', { enabled: true });
  const v = await vendor('Ambiguous Card Vendor');
  await personCommand(page, 'bank.connect', { provider: 'mercury', environment: 'sandbox', token: 'fake-mercury-token' });
  try {
    const poA = await activePo(page, v, 'PO-AMB-A');
    const poB = await activePo(page, v, 'PO-AMB-B');
    await personCommand(page, 'vendor.link_card', { vendor_id: v, card_id: 'card-bins', po_ids: [poA] });
    await personCommand(page, 'vendor.link_card', { vendor_id: v, card_id: 'card-fuel', po_ids: [poB] });
    const b = await bill({ vendor_id: v, invoice_number: 'AMB-1', invoice_date: '2026-11-01', amount_cents: 60_000 });
    await personCommand(page, 'po.match_apply', {
      bill_id: b,
      allocations: [
        { po_id: poA, amount_cents: 30_000 },
        { po_id: poB, amount_cents: 30_000 },
      ],
    }, true);

    await page.goto(`/bills/${b}`);
    await page.getByRole('button', { name: 'Pay…' }).click();
    const dialog = page.getByRole('dialog');
    await expect(dialog.getByText('Two cards could pay this bill')).toBeVisible();
    await expect(dialog.getByText(/scoped to this bill's purchase orders/)).toBeVisible();
    await dialog.getByRole('button', { name: 'Pay it another way' }).click();
    await dialog.getByRole('button', { name: 'Release', exact: true }).click();
    await expect(page.getByText('To be marked paid', { exact: true })).toBeVisible();
  } finally {
    await personCommand(page, 'bank.disconnect', { provider: 'mercury' }).catch(() => undefined);
    if (!settings.enabled) await personCommand(page, 'po.configure', { enabled: false }).catch(() => undefined);
  }
});
