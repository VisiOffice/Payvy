import { readFileSync } from 'node:fs';
import { expect, test, type Page } from '@playwright/test';
import { agent, signedOut, state, vendor } from './api';
import { BASE_URL } from './env';
import { linkAfter, logMark } from './mail';

async function personCommand(page: Page, command: string, input: object) {
  const res = await page.request.post(`/api/commands/${command}`, {
    headers: { 'x-payvy-client': 'web' },
    data: { mode: 'commit', input },
  });
  expect(res.ok(), await res.text()).toBeTruthy();
  return (await res.json()) as { result: Record<string, unknown> };
}

test('NACHA end-to-end: connect, two-person payee, export batch with first-payment flag, download .ach, cancel guard, mark paid', async ({
  page,
  browser,
}) => {
  test.setTimeout(90_000);
  const v = await vendor('NACHA Commercial Vendor');
  await personCommand(page, 'person.add', {
    email: 'nacha-releaser@example.com',
    name: 'Nora Releaser',
    actor: 'nora-releaser',
    roles: ['payment_releaser'],
  });
  const ctx = await browser.newContext({ baseURL: BASE_URL, storageState: signedOut() });
  const second = await ctx.newPage();
  try {
    // 1. Admin connects NACHA file export in Settings > Bank.
    await page.goto('/settings/bank');
    await page.getByRole('radio', { name: 'NACHA file export (any US bank)' }).click();
    await page.getByLabel('Bank name').fill('First Commercial Bank');
    await page.getByLabel('Destination routing number').fill('021000021');
    await page.getByLabel('Immediate Origin ID').fill('1987654321');
    await page.getByLabel('Company name').fill('Acme Corp');
    await page.getByRole('button', { name: 'Bank-specific options' }).click();
    await page.getByLabel('ODFI routing number (optional)').fill('091000019');
    await page.getByRole('checkbox', { name: 'Include addenda records' }).check();
    await page.getByRole('button', { name: 'Connect NACHA' }).click();

    await expect(page.getByText('First Commercial Bank', { exact: true })).toBeVisible();
    await expect(page.getByText('021000021 (ODFI 091000019)')).toBeVisible();
    await expect(page.getByText(/ID ••4321/)).toBeVisible();
    expect(await page.locator('body').innerText()).not.toContain('1987654321');

    // 2. First person adds vendor ACH details (proposer waits for second person).
    await page.goto(`/vendors/${v}`);
    await page.getByRole('tab', { name: /^Payment/ }).click();
    await page.getByRole('button', { name: 'Add ACH bank details…' }).click();
    const dialog = page.getByRole('dialog');
    await dialog.getByLabel(/^Beneficiary name/).fill('NACHA Vendor LLC');
    await dialog.getByLabel(/^Routing number/).fill('121000248');
    await dialog.getByLabel(/^Account number/).fill('000987654321');
    await dialog.getByLabel(/^Confirm account number/).fill('000987654321');
    await dialog.getByRole('button', { name: 'Review' }).click();
    await expect(dialog.getByText('Checking ••4321')).toBeVisible();
    await dialog.getByRole('button', { name: 'Save & propose' }).click();
    await expect(dialog).toHaveCount(0);

    expect(await page.locator('body').innerText()).not.toContain('000987654321');
    await expect(page.getByText('Checking ••4321')).toBeVisible();
    await expect(page.getByText('Waiting for someone else to accept. You proposed this payee.')).toBeVisible();
    await expect(page.getByRole('button', { name: 'Accept', exact: true })).toHaveCount(0);

    // 3. Second person signs in and accepts the NACHA payee.
    const mark = logMark(state().serverLog);
    await second.goto('/sign-in');
    await second.getByLabel('Work email').fill('nacha-releaser@example.com');
    await second.getByRole('button', { name: 'Email me a link' }).click();
    await second.goto(await linkAfter(state().serverLog, mark, 10_000, 'nacha-releaser@example.com'));
    await expect(second.getByRole('heading', { name: 'Waiting on you', exact: true })).toBeVisible();
    const card = second
      .locator('div')
      .filter({ has: second.getByText('NACHA Commercial Vendor', { exact: true }) })
      .filter({ has: second.getByRole('button', { name: 'Accept', exact: true }) })
      .last();
    await card.getByRole('button', { name: 'Accept', exact: true }).click();
    await expect(second.getByText('NACHA Commercial Vendor', { exact: true })).toHaveCount(0);

    const detail = await agent<{ payees: { status: string; destination: string; decided_by: string | null }[] }>(
      'vendor.get',
      { vendor_id: v },
    );
    expect(detail.payees).toHaveLength(1);
    expect(detail.payees[0]!.status).toBe('active');
    expect(detail.payees[0]!.destination).toBe('Checking ••4321');
    expect(detail.payees[0]!.decided_by).toBe('nora-releaser');

    // 4. Create a bill ready for release on this vendor and export a NACHA batch from All bills.
    const wfProp = await agent<{ proposal_id: string }>('workflow.propose', {
      vendor_id: v,
      workflow: { steps: [{ id: 'pay', type: 'pay' }] },
      reason: 'NACHA e2e test',
    });
    await personCommand(page, 'workflow.accept', { proposal_id: wfProp.proposal_id });
    const createdBill = await agent<{ bill: { id: string } }>('bill.create', {
      vendor_id: v,
      invoice_number: 'NACHA-E2E-100',
      invoice_date: '2026-12-01',
      amount_cents: 45_000,
    });

    await page.goto('/bills');
    const billRow = page.getByRole('row').filter({ hasText: 'NACHA-E2E-100' });
    await expect(billRow).toBeVisible();
    await billRow.getByRole('checkbox').click();
    await page.getByRole('button', { name: 'Export NACHA batch…' }).click();

    const exportDialog = page.getByRole('dialog');
    await expect(exportDialog.getByText('First payment', { exact: true })).toBeVisible();
    await expect(exportDialog.getByText('New bank details', { exact: true })).toBeVisible();
    await expect(exportDialog.getByText(/Checking ••4321/)).toBeVisible();
    expect(await exportDialog.innerText()).not.toContain('000987654321');

    // Export commits the batch, issues a single-use ticket, POSTs /api/nacha-batches/download, and saves .ach.
    const downloadPromise = page.waitForEvent('download');
    await exportDialog.getByRole('button', { name: 'Export & download .ach' }).click();
    const download = await downloadPromise;
    expect(download.suggestedFilename()).toMatch(/^payvy-ach-\d{8}-[A-Z0-9]\.ach$/);
    const achPath = await download.path();
    expect(achPath).toBeTruthy();
    const achBody = readFileSync(achPath!, 'utf8');
    const achLines = achBody.split(/\r?\n/).filter((l) => l.length > 0);
    expect(achLines.length % 10).toBe(0);
    for (const line of achLines) {
      expect(line.length).toBe(94);
    }
    expect(achBody).toContain('NACHA VENDOR LLC');

    // Lands on the NACHA batch detail page with Downloaded 1× and Exported status.
    await expect(page).toHaveURL(/\/nacha-batches\//);
    await expect(page.getByText(/Downloaded 1×/)).toBeVisible();
    await expect(page.getByText('Exported', { exact: true }).first()).toBeVisible();

    // 5. Cancel dialog warns about prior download and requires explicit upload confirmation checkbox.
    await page.getByRole('button', { name: 'Cancel batch…' }).click();
    const cancelDialog = page.getByRole('dialog');
    await expect(cancelDialog.getByText(/This file was downloaded 1 time/)).toBeVisible();
    await expect(
      cancelDialog.getByRole('checkbox', { name: 'I confirm this file was not uploaded to the bank' }),
    ).toBeVisible();
    await cancelDialog.getByRole('button', { name: 'Keep batch' }).click();
    await expect(cancelDialog).toHaveCount(0);

    // 6. Mark batch paid settles the batch and marks the bill paid.
    await page.getByRole('button', { name: 'Mark batch paid…' }).click();
    const paidDialog = page.getByRole('dialog');
    await expect(paidDialog.getByText(/Records bank settlement only/)).toBeVisible();
    await paidDialog.getByRole('button', { name: 'Confirm batch paid' }).click();
    await expect(paidDialog).toHaveCount(0);

    await expect(page.getByText('Paid', { exact: true }).first()).toBeVisible();
    const afterBill = await agent<{ bill: { state: string } }>('bill.get', {
      bill_id: createdBill.bill.id,
    });
    expect(afterBill.bill.state).toBe('paid');
  } finally {
    await ctx.close();
    await personCommand(page, 'person.remove', { actor: 'nora-releaser' }).catch(() => undefined);
    await personCommand(page, 'bank.disconnect', { provider: 'nacha' }).catch(() => undefined);
  }
});
