// End-to-end test for directory-backed invitations, pending grants, and paid
// seat previews in a linked company (#289, PR 2).
import crypto from 'node:crypto';
import fs from 'node:fs';
import { expect, test } from '@playwright/test';
import { STATE_FILE, type State } from './env';

const state = (): State => JSON.parse(fs.readFileSync(STATE_FILE, 'utf8'));

// Start signed out so we sign in via shared sign-in into a dedicated linked company.
test.use({ storageState: { cookies: [], origins: [] } });

test('in a linked company, Add person shows Adds 1 paid seat, Pending shows the grant, and Cancel removes it', async ({
  page,
}) => {
  const s = state();
  const dirOrgId = crypto.randomUUID();
  const ownerEmail = 'dir-owner@linked-e2e.test';
  const ownerSub = 'sub-dir-owner-e2e';
  const existingEmail = 'existing@linked-e2e.test';
  const pendingEmail = 'newcomer@linked-e2e.test';

  await page.request.post(`${s.oidcUrl}/_test/directory/org`, {
    data: {
      organisation_id: dirOrgId,
      name: 'Linked Test Org',
      app_enabled: true,
      members: [
        {
          sub: ownerSub,
          name: 'Dir Owner',
          email: ownerEmail,
          role: 'owner',
          joined_at: new Date().toISOString(),
        },
        {
          sub: 'sub-existing-e2e',
          name: 'Existing Member',
          email: existingEmail,
          role: 'member',
          joined_at: new Date().toISOString(),
        },
      ],
    },
  });

  await page.request.post(`${s.oidcUrl}/_test/user`, {
    data: { email: ownerEmail, sub: ownerSub },
  });

  try {
    // Sign in through shared sign-in and create a linked company for the directory org.
    await page.goto('/sign-in');
    await page.getByRole('button', { name: 'Sign in with shared account' }).click();
    await expect(page.getByRole('heading', { name: 'Fake Identity Provider' })).toBeVisible();
    await page.getByRole('button', { name: 'Continue to Payvy' }).click();
    await page.getByRole('button', { name: 'Create company for Linked Test Org' }).click();
    await expect(page).not.toHaveURL(/\/sign-in/);

    // Go to Settings -> People.
    await page.goto('/settings/people');
    await expect(page.getByRole('heading', { name: 'People', level: 1 })).toBeVisible();

    // 1. Add a non-member: dialog shows "Adds 1 paid seat when they join",
    //    submitting creates a pending grant shown in the Pending section.
    await page.getByRole('button', { name: 'Add person' }).click();
    let dialog = page.getByRole('dialog');
    await dialog.getByLabel('Name').fill('Newcomer Person');
    await dialog.getByLabel('Email').fill(pendingEmail);
    await expect(dialog.getByText('Adds 1 paid seat when they join')).toBeVisible();
    await dialog.getByRole('button', { name: 'Add person' }).click();
    await expect(dialog).toHaveCount(0);

    await expect(page.getByRole('heading', { name: 'Pending', level: 2 })).toBeVisible();
    await expect(page.getByText('Newcomer Person', { exact: true })).toBeVisible();
    await expect(page.getByText(pendingEmail, { exact: true })).toBeVisible();
    await expect(
      page.getByText('Invited through your organisation; takes effect when they join', { exact: true }),
    ).toBeVisible();

    // 2. Add an existing organisation member: dialog shows "Adds 1 paid seat",
    //    submitting adds them directly to active people.
    await page.getByRole('button', { name: 'Add person' }).click();
    dialog = page.getByRole('dialog');
    await dialog.getByLabel('Name').fill('Existing Member');
    await dialog.getByLabel('Email').fill(existingEmail);
    await expect(dialog.getByText('Adds 1 paid seat', { exact: true })).toBeVisible();
    await dialog.getByRole('button', { name: 'Add person' }).click();
    await expect(dialog).toHaveCount(0);
    await expect(page.getByText(existingEmail, { exact: true })).toBeVisible();

    // 3. Cancel removes the pending grant from Pending.
    await page.getByRole('button', { name: 'Cancel pending grant for Newcomer Person' }).click();
    await expect(page.getByText(pendingEmail, { exact: true })).toHaveCount(0);
    await expect(page.getByRole('heading', { name: 'Pending', level: 2 })).toHaveCount(0);
  } finally {
    // Restore default fake OIDC user so sso.spec.ts sees its expected user.
    await page.request.post(`${s.oidcUrl}/_test/user`, {
      data: { email: 'sso-admin@sso-corp.test', sub: 'oidc-sub-sso-admin' },
    });
  }
});
