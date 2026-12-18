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
  await expect(page.getByRole('tab', { name: 'Rules', selected: true })).toBeVisible();
  await expect(page.getByText('Proposed changes')).toBeVisible();
  await expect(page.getByText('when: "subcontractor" in vendor.groups')).toBeVisible();
  await expect(page.getByText('Subcontractor bills wait 5 days before becoming payable')).toBeVisible();
  await expect(page.getByText(/the vendor is in group "subcontractor"/)).toBeVisible();
  await expect(page.getByText(/would have waited 1 bill/)).toBeVisible();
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
