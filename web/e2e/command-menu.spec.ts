import { expect, test, type Page } from '@playwright/test';
import { bill, signedOut, state, vendor } from './api';
import { BASE_URL } from './env';
import { linkAfter, logMark } from './mail';

async function openMenu(page: Page) {
  await page.keyboard.press('Control+k');
  const menu = page.getByRole('dialog', { name: 'Command menu' });
  await expect(menu.getByRole('combobox')).toBeFocused();
  return menu;
}

test('search from a field, navigate by keyboard, and return to the page shortcuts', async ({ page }) => {
  await page.goto('/inbox');
  await page.getByRole('textbox', { name: 'Search documents' }).focus();
  const menu = await openMenu(page);
  const list = menu.getByRole('listbox');
  await expect(list.getByRole('group', { name: 'Go to' }).getByRole('option', { name: 'All bills' })).toBeVisible();
  await expect(list.getByRole('group', { name: 'Actions' }).getByRole('option', { name: 'Start a request' })).toBeVisible();

  const input = menu.getByRole('combobox');
  await expect(menu.locator('[data-highlighted]')).toHaveText('Waiting on you');
  await input.press('ArrowDown');
  await expect(menu.locator('[data-highlighted]')).toHaveText('Inbox');
  await input.fill('all bills');
  await expect(list.getByRole('option', { name: 'Inbox', exact: true })).toHaveCount(0);
  const match = list.getByRole('option', { name: 'All bills', exact: true });
  await expect(match).toBeVisible();
  await expect(input).toHaveAttribute('aria-activedescendant', (await match.getAttribute('id'))!);
  await input.press('Enter');
  await expect(page).toHaveURL('/bills');

  await openMenu(page);
  await input.press('g');
  await input.press('s');
  await expect(input).toHaveValue('gs');
  await input.press('Escape');
  await expect(menu).toBeHidden();
  await page.keyboard.press('g');
  await page.keyboard.press('s');
  await expect(page).toHaveURL('/settings/preferences');

  await page.setViewportSize({ width: 390, height: 844 });
  await page.getByRole('button', { name: 'Search', exact: true }).click();
  await expect(input).toBeFocused();
  await page.keyboard.press('Control+k');
  await expect(menu).toBeHidden();
});

test('invoice and vendor results open the matching records', async ({ page }) => {
  const name = 'Command Menu Supply';
  const invoice = 'MENU-67412';
  const vendorId = await vendor(name);
  const billId = await bill({ vendor_id: vendorId, invoice_number: invoice, invoice_date: '2026-11-10', amount_cents: 67412 });
  await page.goto('/vendors');
  await expect(page.getByRole('heading', { name: 'Vendors', exact: true })).toBeVisible();
  const menu = await openMenu(page);
  const input = menu.getByRole('combobox');
  await input.fill(invoice);
  const result = menu.getByRole('group', { name: 'Bills', exact: true }).getByRole('option', { name: /MENU-67412/ });
  await expect(result).toContainText(name);
  await expect(result).toContainText('$674.12');
  await expect(input).toHaveAttribute('aria-activedescendant', (await result.getAttribute('id'))!);
  await input.press('Enter');
  await expect(page).toHaveURL('/bills/' + billId);
  await expect(page.getByRole('heading', { name, exact: true })).toBeVisible();

  await openMenu(page);
  await input.fill(name);
  await menu.getByRole('group', { name: 'Vendors', exact: true }).getByRole('option', { name, exact: true }).click();
  await expect(page).toHaveURL('/vendors/' + vendorId);
  await expect(page.getByRole('heading', { name, exact: true })).toBeVisible();
});

test('a vendor owner sees requests and only searches records they can list', async ({ page, browser }) => {
  const actor = 'menu-owner';
  const email = 'menu-owner@example.com';
  const command = (name: string, input: object) => page.request.post('/api/commands/' + name, {
    headers: { 'x-payvy-client': 'web' }, data: { mode: 'commit', input },
  });
  const added = await command('person.add', { actor, email, name: 'Menu Owner', roles: ['vendor_owner'] });
  expect(added.ok(), await added.text()).toBe(true);
  const ctx = await browser.newContext({ baseURL: BASE_URL, storageState: signedOut() });
  try {
    const owner = await ctx.newPage();
    const mark = logMark(state().serverLog);
    await owner.goto('/sign-in');
    await owner.getByLabel('Work email').fill(email);
    await owner.getByRole('button', { name: 'Email me a link' }).click();
    await owner.goto(await linkAfter(state().serverLog, mark, 10_000, email));
    await expect(owner.getByRole('heading', { name: 'Waiting on you', exact: true })).toBeVisible();

    const menu = await openMenu(owner);
    await expect(menu.getByRole('option', { name: 'Start a request' })).toBeVisible();
    await expect(menu.getByRole('option', { name: 'All bills' })).toHaveCount(0);
    await expect(menu.getByRole('option', { name: 'Add a vendor' })).toHaveCount(0);
    const searches: string[] = [];
    owner.on('request', r => {
      if (r.url().includes('/api/commands/') && r.postDataJSON()?.input?.q === 'people') searches.push(r.url().split('/').pop()!);
    });
    const vendors = owner.waitForResponse(r => r.url().endsWith('/api/commands/vendor.list') && r.request().postDataJSON().input.q === 'people');
    await menu.getByRole('combobox').fill('people');
    await vendors;
    await expect(menu.getByRole('option', { name: 'People', exact: true })).toHaveCount(0);
    expect(searches).toEqual(['vendor.list']);
  } finally {
    await ctx.close();
    const removed = await command('person.remove', { actor });
    expect(removed.ok(), await removed.text()).toBe(true);
  }
});
