// Adding and removing vendors on a PO sender: in Settings, with the
// remove confirm, and from a vendor's own page.
import { expect, test, type Page } from '@playwright/test';
import { vendor } from './api';

async function personCommand<T = unknown>(page: Page, command: string, input: object): Promise<T> {
  const res = await page.request.post(`/api/commands/${command}`, {
    headers: { 'x-payvy-client': 'web' },
    data: { mode: 'commit', input },
  });
  expect(res.ok(), await res.text()).toBeTruthy();
  return ((await res.json()) as { result: T }).result;
}

test('an admin adds and removes vendors on a sender, in Settings and on the vendor page', async ({ page }) => {
  const settings = await personCommand<{ enabled: boolean }>(page, 'po.settings', {});
  if (!settings.enabled) await personCommand(page, 'po.configure', { enabled: true });
  const one = await vendor('Sender One');
  const two = await vendor('Sender Two');
  const key = await personCommand<{ id: string; key: string }>(page, 'agent_key.create', { name: 'acme-ops' });
  const me = await page.request.get('/auth/session', { headers: { 'x-payvy-client': 'web' } });
  const owner = ((await me.json()) as { person: { actor: string } }).person.actor;
  await personCommand(page, 'po.source_authorize', {
    source: 'acme-ops', key_id: key.id, vendor_ids: [one], max_cents: 500_000, owner,
  });

  try {
  // Settings: add Sender Two to the sender and see it listed. (The
  // multi-select's trigger is a combobox in short lists and a button
  // once the list is long enough to search.)
  await page.goto('/settings/purchase-orders');
  const grant = page.locator('li').filter({ hasText: 'acme-ops' });
  await expect(grant.getByText('Sender One')).toBeVisible();
  await grant.getByRole('button', { name: 'Add vendors to acme-ops' }).click();
  await grant.getByRole('combobox', { name: 'Add vendors' })
    .or(grant.getByRole('button', { name: 'Add vendors' }))
    .click();
  const search = page.getByRole('searchbox');
  if (await search.count()) await search.first().fill('Sender Two');
  await page.getByRole('option', { name: 'Sender Two' }).click();
  await page.keyboard.press('Escape');
  await grant.getByRole('button', { name: 'Add', exact: true }).click();
  await expect(grant.getByText('Sender Two')).toBeVisible();

  // The vendor page says the sender covers it, and offers Remove. It
  // lists every sender in the company, and other specs add their own,
  // so look only at this sender's line.
  await page.goto(`/vendors/${two}`);
  const senderLine = page.getByText(/^acme-ops\b/);
  await page.getByRole('tab', { name: 'Purchase orders', exact: true }).click();
  await expect(page.getByText('Systems that can send purchase orders for this vendor')).toBeVisible();
  await expect(senderLine.getByText('can send for this vendor')).toBeVisible();
  await page.getByRole('button', { name: 'Remove this vendor from acme-ops' }).click();
  const confirmRemove = page.getByRole('alertdialog');
  await expect(confirmRemove.getByText(/no longer create or change/)).toBeVisible();
  await confirmRemove.getByRole('button', { name: 'Remove' }).click();
  await expect(senderLine.getByText('does not cover this vendor')).toBeVisible();

  // Back on the vendor page: Add puts it back.
  await page.getByRole('button', { name: 'Add this vendor to acme-ops' }).click();
  await expect(senderLine.getByText('can send for this vendor')).toBeVisible();

  // Settings again: remove Sender Two with the confirm.
  await page.goto('/settings/purchase-orders');
  await grant.getByRole('button', { name: 'Remove Sender Two from acme-ops' }).click();
  const dialog = page.getByRole('alertdialog');
  await expect(dialog.getByText(/no longer create or change/)).toBeVisible();
  await dialog.getByRole('button', { name: 'Remove' }).click();
  await expect(grant.getByText('Sender Two')).toHaveCount(0);
  } finally {
    // Leave the company as this test found it: other specs expect PO off.
    if (!settings.enabled) await personCommand(page, 'po.configure', { enabled: false }).catch(() => undefined);
  }
});
