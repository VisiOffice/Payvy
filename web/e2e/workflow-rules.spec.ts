// End-to-end flow for workflow rules and vendor groups:
// a person defines a group, adds a vendor to it, reviews an agent's proposed
// CEL rule with its plain-English reading and 90-day replay, accepts it, and
// a new bill waits showing the rule's name.
import { expect, test, type Page } from '@playwright/test';
import { agent, bill, vendor } from './api';

const toast = (page: Page, text: string | RegExp) =>
  page.getByRole('region', { name: 'Notifications' }).getByText(text);

test('a person defines a group, assigns a vendor, accepts a proposed rule after replay, and a bill waits with the rule name', async ({
  page,
}) => {
  const vendorId = await vendor('Juniper Concrete');

  // Create an existing bill from the last 90 days so the 90-day replay has a
  // concrete change to display before Accept.
  await bill({
    vendor_id: vendorId,
    invoice_number: 'JC-PRIOR-1',
    invoice_date: '2026-12-10',
    amount_cents: 450_000,
  });

  // 1. Person defines a vendor group in Settings › Workflows › Vendor groups.
  await page.goto('/settings/workflows');
  await page.getByRole('tab', { name: 'Vendor groups' }).click();
  await page.getByLabel('Group name').fill('subcontractor');
  await page.getByLabel('Description').fill('Field trade subcontractors');
  await page.getByRole('button', { name: 'Define group', exact: true }).click();
  await expect(toast(page, /Vendor group "subcontractor" defined/)).toBeVisible();
  await expect(page.getByText('subcontractor', { exact: true }).first()).toBeVisible();

  // 2. Person opens the vendor and adds it to the "subcontractor" group.
  await page.goto(`/vendors/${vendorId}`);
  await page.getByRole('combobox', { name: 'Add to group' }).click();
  await page.getByRole('option', { name: 'subcontractor', exact: true }).click();
  await page.getByRole('button', { name: 'Add to group', exact: true }).click();
  await expect(toast(page, /Added to group "subcontractor"/)).toBeVisible();

  // 3. Agent proposes a CEL rule targeting the "subcontractor" group.
  await agent('rule.propose', {
    reason: 'Hold subcontractor bills for 5 days before paying',
    rules: [
      {
        name: 'subcontractor_wait',
        description: 'Subcontractor bills wait 5 days before becoming payable',
        when: '"subcontractor" in vendor.groups',
        then: [{ action: 'wait_until', date: 'today + days(5)' }],
      },
    ],
  });

  // 4. Person reviews the CEL, plain-English reading, and 90-day replay, then clicks Accept.
  // The old #rules address opens the Rules tab.
  await page.goto('/settings/workflows#rules');
  await expect(page.getByRole('tab', { name: 'Rules', exact: true, selected: true })).toBeVisible();
  await expect(page.getByText('Proposed changes')).toBeVisible();
  await expect(page.getByText('when: "subcontractor" in vendor.groups')).toBeVisible();
  await expect(page.getByText('Subcontractor bills wait 5 days before becoming payable')).toBeVisible();
  await expect(page.getByText(/the vendor is in group "subcontractor"/)).toBeVisible();
  await expect(page.getByText(/would have waited 1 bill/)).toBeVisible();
  await page.getByRole('tab', { name: /^Replay \(/ }).click();
  await expect(page.getByRole('link', { name: /Juniper Concrete · JC-PRIOR-1/ })).toBeVisible();

  await page.getByRole('button', { name: 'Accept', exact: true }).click();
  await expect(toast(page, /Rule set accepted/)).toBeVisible();
  await expect(page.getByText('Version 1', { exact: true }).first()).toBeVisible();

  // 5. A new bill for Juniper Concrete pins Version 1 and waits with the rule's name.
  const newBillId = await bill({
    vendor_id: vendorId,
    invoice_number: 'JC-NEW-2',
    invoice_date: '2026-12-18',
    amount_cents: 320_000,
  });

  await page.goto(`/bills/${newBillId}`);
  await expect(page.getByText(/subcontractor_wait/).first()).toBeVisible();
  await expect(page.getByText(/Applied by workflow rule "subcontractor_wait"/)).toBeVisible();
});

test('an agent proposes a new vendor group and members with a rule, a person accepts on the Rules tab, and the vendor page shows the group', async ({
  page,
}) => {
  const vendorId = await vendor('Alder Rentals');

  // Prior bill from the last 90 days so the 90-day replay evaluates with the proposed group applied.
  await bill({
    vendor_id: vendorId,
    invoice_number: 'AR-PRIOR-1',
    invoice_date: '2026-12-10',
    amount_cents: 180_000,
  });

  // 1. Agent proposes a rule together with a new group ("rental") and member (Alder Rentals).
  await agent('rule.propose', {
    reason: 'Hold container rental bills for 5 days',
    rules: [
      {
        name: 'rental_wait',
        description: 'Rental bills wait 5 days before becoming payable',
        when: '"rental" in vendor.groups',
        then: [{ action: 'wait_until', date: 'today + days(5)' }],
      },
    ],
    groups: {
      define: [{ name: 'rental', description: 'Container rentals' }],
      add: [{ group: 'rental', vendor_ids: [vendorId] }],
    },
  });

  // 2. Person opens Settings › Workflows › Rules, sees proposed group + vendor name + replay, and accepts.
  await page.goto('/settings/workflows#rules');
  await expect(page.getByRole('tab', { name: 'Rules', exact: true, selected: true })).toBeVisible();
  await page.getByRole('tab', { name: /^Vendor groups \(/ }).click();
  await expect(page.getByText('Proposed vendor groups')).toBeVisible();
  await expect(page.getByText('Container rentals')).toBeVisible();
  await expect(page.getByRole('link', { name: 'Alder Rentals', exact: true })).toBeVisible();
  await expect(page.getByText(/would have waited 1 bill/)).toBeVisible();
  await page.getByRole('tab', { name: /^Replay \(/ }).click();
  await expect(page.getByRole('link', { name: /Alder Rentals · AR-PRIOR-1/ })).toBeVisible();

  await page.getByRole('button', { name: 'Accept', exact: true }).click();
  await expect(toast(page, /Rule set accepted/)).toBeVisible();

  // 3. The vendor page now shows the newly accepted "rental" group.
  await page.goto(`/vendors/${vendorId}`);
  await expect(page.getByRole('heading', { name: 'Groups' })).toBeVisible();
  await expect(page.getByText('rental', { exact: true }).first()).toBeVisible();
});

test('a stale proposal shows rules unchanged against its base, a warning banner, and a disabled Accept button', async ({
  page,
}) => {
  const vendorId = await vendor('Cedar Supply');

  // Inspect the currently active rule version and rules (Version 2 from the previous test).
  const current = await agent<{
    version: number;
    rules: Record<string, unknown>[];
  }>('rule.list', {});
  const baseVersion = current.version;

  // 1. Agent proposes P1: add Cedar Supply to `rental` with the current rules unchanged.
  await agent('rule.propose', {
    reason: 'Add Cedar Supply to rental',
    rules: current.rules,
    groups: {
      add: [{ group: 'rental', vendor_ids: [vendorId] }],
    },
  });

  // 2. Agent proposes P2: add a new rule on top of the current rules.
  await agent('rule.propose', {
    reason: 'Hold bills over $5,000 for a person',
    rules: [
      ...current.rules,
      {
        name: 'over_5k_hold',
        description: 'Hold bills over $5,000 for a person',
        when: 'bill.payable > usd(5000)',
        then: [{ action: 'hold_for_person', reason: 'over $5,000' }],
      },
    ],
  });

  // 3. Person accepts P2 (newest proposal, listed first), advancing the active version.
  await page.goto('/settings/workflows#rules');
  await expect(page.getByText('Hold bills over $5,000 for a person').first()).toBeVisible();
  await page.getByRole('button', { name: 'Accept', exact: true }).first().click();
  await expect(toast(page, /Rule set accepted/)).toBeVisible();

  // 4. P1 remains open, still shows "Rules unchanged" (computed against its base version),
  //    displays an out-of-date warning banner, disables Accept, and lets a person decline it.
  await expect(page.getByText('This proposal is out of date')).toBeVisible();
  await expect(
    page.getByText(
      `This proposal was made against version ${baseVersion}; version ${baseVersion + 1} is now active. Decline it and ask for a new proposal.`,
    ),
  ).toBeVisible();
  await expect(page.getByRole('tab', { name: 'Rules (unchanged)' })).toBeVisible();
  await expect(page.getByRole('button', { name: 'Accept', exact: true })).toBeDisabled();

  await page.getByRole('button', { name: 'Decline', exact: true }).click();
  await expect(toast(page, /Rule proposal declined/)).toBeVisible();
  await expect(page.getByText('This proposal is out of date')).not.toBeVisible();
});
