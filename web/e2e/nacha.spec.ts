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
}

test('connect NACHA file export, add encrypted vendor ACH details, and accept with a second person', async ({
  page,
  browser,
}) => {
  test.setTimeout(60_000);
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
    await second.goto(await linkAfter(state().serverLog, mark));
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
  } finally {
    await ctx.close();
    await personCommand(page, 'person.remove', { actor: 'nora-releaser' }).catch(() => undefined);
    await personCommand(page, 'bank.disconnect', { provider: 'nacha' }).catch(() => undefined);
  }
});
