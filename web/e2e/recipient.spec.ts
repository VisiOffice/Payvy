import { expect, test, type Page } from '@playwright/test';
import { agent, signedOut, state, vendor } from './api';
import { BASE_URL } from './env';
import { linkAfter, logMark } from './mail';

async function personCommand(page: Page, command: string, input: object) {
  const res = await page.request.post(`/api/commands/${command}`, {
    headers: { 'x-payvy-client': 'web' }, data: { mode: 'commit', input },
  });
  expect(res.ok(), await res.text()).toBeTruthy();
}

test('a person enters bank details, sees the sole-approver warning when alone, and accepts', async ({ page }) => {
  const id = await vendor('Typed-in vendor');
  await personCommand(page, 'bank.connect', { provider: 'mercury', environment: 'sandbox', token: 'fake-mercury-token', replace: true });
  try {
    await page.goto(`/vendors/${id}`);
    await page.getByRole('tab', { name: /^Payment/ }).click();
    await page.getByRole('button', { name: 'Enter bank details…' }).click();
    const dialog = page.getByRole('dialog');
    await dialog.getByLabel('Vendor email').fill('ar@typed.example');
    await dialog.getByLabel('Routing number').fill('121000248');
    await dialog.getByLabel('Account number').fill('000987654321');
    await dialog.getByLabel('Legal address').fill('1 Main St');
    await dialog.getByLabel('City').fill('Mesa');
    await dialog.getByLabel('State').fill('AZ');
    await dialog.getByLabel('ZIP').fill('85201');
    await dialog.getByRole('button', { name: 'Review' }).click();
    await expect(dialog.getByText(/to …4321/)).toBeVisible();
    expect((await (await fetch(`${state().mercuryUrl}/test/posts`)).json()).recipientPosts).toBe(0);
    await dialog.getByRole('button', { name: 'Create in Mercury' }).click();
    await expect(dialog).toHaveCount(0);
    expect((await (await fetch(`${state().mercuryUrl}/test/posts`)).json()).recipientPosts).toBe(1);
    expect(await page.locator('body').innerText()).not.toContain('000987654321');
    const detail = await agent<{ payees: { status: string; destination: string }[] }>('vendor.get', { vendor_id: id });
    expect(detail.payees).toHaveLength(1);
    expect(detail.payees[0]!.status).toBe('proposed');
    expect(detail.payees[0]!.destination).toBe('…4321');

    // Alone in the company: warning appears above Accept, and accepting activates it.
    await expect(page.getByText('You proposed this payee and nobody else in the company can accept it. Confirm the details with the vendor by phone before accepting.')).toBeVisible();
    await page.getByRole('button', { name: 'Accept', exact: true }).click();
    await expect(page.getByText('Accepted by', { exact: true })).toBeVisible();
    const after = await agent<{ payees: { status: string; destination: string }[] }>('vendor.get', { vendor_id: id });
    expect(after.payees[0]!.status).toBe('active');
  } finally {
    await personCommand(page, 'bank.disconnect', { provider: 'mercury' });
  }
});

test('choosing a recipient from the bank proposes it and respects the sole-approver warning', async ({ page }) => {
  const id = await vendor('Already-paid vendor');
  await personCommand(page, 'bank.connect', { provider: 'mercury', environment: 'sandbox', token: 'fake-mercury-token', replace: true });
  try {
    await page.goto(`/vendors/${id}`);
    await page.getByRole('tab', { name: /^Payment/ }).click();
    await page.getByRole('button', { name: 'Choose from your bank…' }).click();
    const dialog = page.getByRole('dialog');
    await dialog.getByLabel('Search recipients').fill('fake bank');
    await dialog.getByRole('button', { name: 'Choose Fake Bank Recipient by ACH' }).click();
    await expect(dialog.getByText(/by ACH to Fake Bank Recipient …6789\?/)).toBeVisible();
    await dialog.getByRole('button', { name: 'Propose', exact: true }).click();
    await expect(dialog).toHaveCount(0);
    await expect(page.getByText('Change proposed', { exact: true })).toBeVisible();
    await expect(page.getByText('You proposed this payee and nobody else in the company can accept it. Confirm the details with the vendor by phone before accepting.')).toBeVisible();
    await page.getByRole('button', { name: 'Accept', exact: true }).click();
    await expect(page.getByText('Change proposed')).toHaveCount(0);
    expect(await page.locator('body').innerText()).not.toContain('000123456789');
    const detail = await agent<{ payees: { status: string; destination: string }[] }>('vendor.get', { vendor_id: id });
    expect(detail.payees).toHaveLength(1);
    expect(detail.payees[0]!.status).toBe('active');
    expect(detail.payees[0]!.destination).toBe('…6789');
  } finally {
    await personCommand(page, 'bank.disconnect', { provider: 'mercury' });
  }
});

test('two people: proposer waits for someone else, and the second person accepts', async ({ page, browser }) => {
  test.setTimeout(60_000);
  const id = await vendor('Two-person payee vendor');
  await personCommand(page, 'bank.connect', { provider: 'mercury', environment: 'sandbox', token: 'fake-mercury-token', replace: true });
  await personCommand(page, 'person.add', {
    email: 'second-releaser@example.com',
    name: 'Sam Releaser',
    actor: 'sam-releaser',
    roles: ['payment_releaser'],
  });
  const ctx = await browser.newContext({ baseURL: BASE_URL, storageState: signedOut() });
  const second = await ctx.newPage();
  try {
    // First person enters bank details and cannot accept their own proposal.
    await page.goto(`/vendors/${id}`);
    await page.getByRole('tab', { name: /^Payment/ }).click();
    await page.getByRole('button', { name: 'Enter bank details…' }).click();
    const dialog = page.getByRole('dialog');
    await dialog.getByLabel('Vendor email').fill('ar@twoperson.example');
    await dialog.getByLabel('Routing number').fill('121000248');
    await dialog.getByLabel('Account number').fill('000987654321');
    await dialog.getByLabel('Legal address').fill('1 Main St');
    await dialog.getByLabel('City').fill('Mesa');
    await dialog.getByLabel('State').fill('AZ');
    await dialog.getByLabel('ZIP').fill('85201');
    await dialog.getByRole('button', { name: 'Review' }).click();
    await dialog.getByRole('button', { name: 'Create in Mercury' }).click();
    await expect(dialog).toHaveCount(0);

    await expect(page.getByText('Waiting for someone else to accept. You proposed this payee.')).toBeVisible();
    await expect(page.getByRole('button', { name: 'Accept', exact: true })).toHaveCount(0);

    // Waiting on you also lists it as waiting for someone else, without an Accept button.
    await page.goto('/');
    const ownCard = page.locator('div')
      .filter({ has: page.getByText('Two-person payee vendor', { exact: true }) })
      .filter({ has: page.getByRole('button', { name: 'Decline', exact: true }) })
      .last();
    await expect(ownCard.getByText('Waiting for someone else to accept. You proposed this payee.')).toBeVisible();
    await expect(ownCard.getByRole('button', { name: 'Accept', exact: true })).toHaveCount(0);

    // Second person signs in and accepts from Waiting on you.
    const mark = logMark(state().serverLog);
    await second.goto('/sign-in');
    await second.getByLabel('Work email').fill('second-releaser@example.com');
    await second.getByRole('button', { name: 'Email me a link' }).click();
    await second.goto(await linkAfter(state().serverLog, mark, 10_000, 'second-releaser@example.com'));
    await expect(second.getByRole('heading', { name: 'Waiting on you', exact: true })).toBeVisible();
    const card = second.locator('div')
      .filter({ has: second.getByText('Two-person payee vendor', { exact: true }) })
      .filter({ has: second.getByRole('button', { name: 'Accept', exact: true }) })
      .last();
    await card.getByRole('button', { name: 'Accept', exact: true }).click();
    await expect(second.getByText('Two-person payee vendor', { exact: true })).toHaveCount(0);

    const detail = await agent<{ payees: { status: string; decided_by: string | null }[] }>('vendor.get', { vendor_id: id });
    expect(detail.payees).toHaveLength(1);
    expect(detail.payees[0]!.status).toBe('active');
    expect(detail.payees[0]!.decided_by).toBe('sam-releaser');
  } finally {
    await ctx.close();
    await personCommand(page, 'person.remove', { actor: 'sam-releaser' }).catch(() => undefined);
    await personCommand(page, 'bank.disconnect', { provider: 'mercury' }).catch(() => undefined);
  }
});
