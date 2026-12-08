// Request workflows: an Admin sets up New vendor from the template, a Vendor
// owner asks for a vendor and sees only their own things, and the Admin
// approves and creates it.
import path from 'node:path';
import { expect, test, type Page } from '@playwright/test';
import { agent, signedOut, state } from './api';
import { BASE_URL, ROOT } from './env';
import { linkAfter, logMark } from './mail';

async function command(page: Page, name: string, input: object) {
  const r = await page.request.post(`/api/commands/${name}`, { headers: { 'x-payvy-client': 'web' }, data: { mode: 'commit', input } });
  expect(r.ok(), await r.text()).toBe(true);
  return (await r.json()).result;
}
async function select(page: Page, label: string | RegExp, option: string | RegExp) {
  await page.getByRole('combobox', { name: label }).click();
  await page.getByRole('option', typeof option === 'string' ? { name: option, exact: true } : { name: option }).click();
}

test('a vendor owner requests a new vendor, an admin approves and creates it', async ({ page, browser }, info) => {
  test.setTimeout(90_000);

  // The Admin builds the New vendor request type from the template.
  await page.goto('/workflows?tab=requests');
  await expect(page).toHaveURL(/\/settings\/workflows\?tab=requests/);
  await page.getByRole('button', { name: 'Start from New Vendor template' }).click();
  await expect(page.getByRole('textbox', { name: /^Name/ })).toHaveValue('New vendor');
  await page.screenshot({ path: info.outputPath('request-builder-basics.png'), fullPage: true });
  await page.getByRole('tab', { name: /^2\. Form/ }).click();
  await page.screenshot({ path: info.outputPath('request-builder-form.png'), fullPage: true });
  await page.getByRole('tab', { name: /^3\. Approvals/ }).click();
  await page.screenshot({ path: info.outputPath('request-builder-approvals.png'), fullPage: true });
  await page.getByRole('tab', { name: 'Preview' }).click();
  await expect(page.getByText('Interactive preview')).toBeVisible();
  await page.screenshot({ path: info.outputPath('request-builder-preview.png'), fullPage: true });
  await page.getByRole('button', { name: 'Save workflow' }).first().click();
  await expect(page.getByRole('heading', { name: 'New vendor', level: 3 })).toBeVisible();

  await command(page, 'person.add', { email: 'vera-owner@example.com', name: 'Vera Owner', actor: 'vera', roles: ['vendor_owner'] });

  const ctx = await browser.newContext({ baseURL: BASE_URL, storageState: signedOut() });
  const vera = await ctx.newPage();
  try {
    const mark = logMark(state().serverLog);
    await vera.goto('/sign-in');
    await vera.getByLabel('Work email').fill('vera-owner@example.com');
    await vera.getByRole('button', { name: 'Email me a link' }).click();
    await vera.goto(await linkAfter(state().serverLog, mark, 10_000, 'vera-owner@example.com'));
    await expect(vera.getByRole('heading', { name: 'Waiting on you', exact: true })).toBeVisible();

    // Only Waiting on you, Requests and Vendors; nothing company-wide.
    const nav = vera.getByRole('navigation').first();
    await expect(nav.getByRole('link', { name: 'Requests' })).toBeVisible();
    await expect(nav.getByRole('link', { name: 'All bills' })).toHaveCount(0);
    const denied = await vera.request.post('/api/commands/bill.list', { headers: { 'x-payvy-client': 'web' }, data: { mode: 'commit', input: {} } });
    expect(denied.status()).toBe(403);

    // Vera asks for a vendor.
    await vera.goto('/requests');
    await vera.getByRole('button', { name: 'New request' }).click();
    await vera.getByRole('dialog').getByText('New vendor', { exact: true }).click();
    await expect(vera).toHaveURL(/\/requests\/[0-9a-f-]+$/);
    await vera.getByRole('textbox', { name: /^Vendor name/ }).fill('Northwind Analytics');
    await vera.getByRole('textbox', { name: /^Billing email/ }).fill('billing@northwind.example');
    await vera.getByRole('textbox', { name: /^Purpose/ }).fill('Dashboards for the sales team');
    await vera.getByRole('textbox', { name: /^Expected amount/ }).fill('4,800');
    await select(vera, /^One-time or recurring/, 'Recurring');
    await select(vera, /^Will this vendor handle confidential data/, 'Yes');
    await expect(vera.getByText('need a signed NDA')).toBeVisible();
    await vera.locator('input[type=file]').first().setInputFiles(path.join(ROOT, 'fixtures/invoices/acme-supply-190412.pdf'));
    await expect(vera.getByRole('link', { name: /acme-supply-190412\.pdf/ })).toBeVisible();
    await vera.getByRole('button', { name: 'Submit request' }).click();
    await expect(vera.getByText('In review', { exact: true }).first()).toBeVisible();
    // Under $10,000, the large spend step doesn't apply.
    await expect(vera.getByText(/Skipped:/)).toBeVisible();
    await vera.screenshot({ path: info.outputPath('request-submitted.png'), fullPage: true });
    const requestUrl = vera.url();

    // The Admin finds it in Waiting on you, approves and creates the vendor.
    await page.goto('/');
    await page.getByRole('link', { name: /Northwind Analytics · New vendor/ }).click();
    await expect(page).toHaveURL(requestUrl);
    await page.getByRole('button', { name: 'Approve', exact: true }).click();
    await page.getByRole('button', { name: 'Approve & create vendor' }).click();
    await page.getByRole('dialog').getByRole('button', { name: 'Create vendor' }).click();
    // Creating it lands on the vendor's Payment tab, offering the bank details invite.
    await expect(page).toHaveURL(/\/vendors\/[0-9a-f-]+\?tab=payment&invite=1/);
    await expect(page.getByText('Ask Northwind Analytics for their bank details')).toBeVisible();

    // Vera owns it and sees only what's hers to see.
    await vera.goto('/vendors');
    await vera.getByRole('link', { name: 'Northwind Analytics' }).click();
    await expect(vera.getByText('Not set up yet')).toBeVisible();
    // The W-9 she attached carries the full taxpayer ID: it stays on her request,
    // never on the vendor page a vendor owner sees.
    await expect(vera.getByRole('link', { name: /acme-supply-190412\.pdf/ })).toHaveCount(0);
    await expect(vera.getByRole('tab')).toHaveCount(0);
    await vera.screenshot({ path: info.outputPath('owned-vendor.png'), fullPage: true });
    await vera.goto(requestUrl);
    await expect(vera.getByRole('link', { name: /acme-supply-190412\.pdf/ })).toBeVisible();
  } finally {
    await ctx.close();
  }
});

test('the request workflow builder keeps what a person types', async ({ page }, info) => {
  await page.goto('/settings/workflows?tab=requests');
  await page.getByRole('button', { name: 'Blank workflow' }).click();
  await page.screenshot({ path: info.outputPath('request-builder-blank.png'), fullPage: true });

  // Asking for a W-9 on a new vendor, then switching to an existing one,
  // doesn't leave a requirement that can no longer be unticked.
  await page.getByRole('radio', { name: /^New vendor/ }).click();
  await page.getByText('Require a W-9 or W-8 before the vendor is created').click();
  await expect(page.getByText(/needs a file field for a W-9 or W-8/)).toBeVisible();
  await page.getByRole('radio', { name: /^Existing vendor/ }).click();
  await expect(page.getByText('Require a W-9 or W-8 before the vendor is created')).toHaveCount(0);
  await expect(page.getByText(/Requiring a W-9/)).toHaveCount(0);

  // A choice's options: the comma that starts the next option stays.
  await page.getByRole('tab', { name: /^2\. Form/ }).click();
  await page.getByRole('button', { name: 'Add section' }).click();
  await page.getByRole('button', { name: 'Add field' }).click();
  await select(page, 'Type', 'Choice');
  const optionsBox = page.getByRole('textbox', { name: /^Options/ });
  await optionsBox.fill('');
  await optionsBox.pressSequentially('Design, ');
  await expect(optionsBox).toHaveValue('Design, ');
  await optionsBox.pressSequentially('Legal');
  await expect(optionsBox).toHaveValue('Design, Legal');

  // A step's amount isn't reformatted while it's typed.
  await page.getByRole('tab', { name: /^3\. Approvals/ }).click();
  const amount = page.getByRole('textbox', { name: /^Minimum amount/ });
  await amount.pressSequentially('12.5');
  await expect(amount).toHaveValue('12.5');
});

test('an agent proposes a request workflow and an admin accepts it', async ({ page }, info) => {
  test.setTimeout(90_000);
  await agent('request_workflow.propose', {
    name: 'Vendor intake (proposed)',
    outcome: 'new_vendor',
    reason: 'One form for every new vendor',
    definition: {
      sections: [{
        id: 'docs', title: 'Documents',
        fields: [{ id: 'w9', label: 'W-9', type: 'file', doc_kind: 'w9', required: true }],
      }],
      steps: [{ id: 'finance', label: 'Finance' }],
      complete: { mode: 'manual', require_w9: true },
    },
  });

  // Waiting on you shows the proposal; the Admin accepts it there.
  await page.goto('/');
  await expect(page.getByRole('heading', { name: 'Request workflow proposals' })).toBeVisible();
  await expect(page.getByText('Vendor intake (proposed)', { exact: true })).toBeVisible();
  await expect(page.getByText('New request workflow', { exact: true })).toBeVisible();
  await page.screenshot({ path: info.outputPath('request-proposal-inbox.png'), fullPage: true });

  // Settings shows the same open proposal with the full form.
  await page.goto('/settings/workflows?tab=requests');
  await expect(page.getByRole('heading', { name: 'Open proposals' })).toBeVisible();
  await expect(page.getByText('Documents', { exact: true })).toBeVisible();
  await page.getByRole('button', { name: 'Accept' }).click();
  await expect(page.getByRole('heading', { name: 'Vendor intake (proposed)', level: 3 })).toBeVisible();

  // It is selectable in New request.
  await page.goto('/requests');
  await page.getByRole('button', { name: 'New request' }).click();
  await page.getByRole('dialog').getByText('Vendor intake (proposed)', { exact: true }).click();
  await expect(page).toHaveURL(/\/requests\/[0-9a-f-]+$/);
});
