// End-to-end OpenID Connect SSO flow against the real server and fake OIDC
// provider (RS256): configure, test sign-in, activate, verify domain via DNS
// TXT stub, sign out, sign in by email via provider redirect, require SSO,
// confirm email links no longer sign in, and verify the failure page for an
// unknown address at the verified domain.
import fs from 'node:fs';
import { expect, test } from '@playwright/test';
import { BASE_URL, SSO_PERSON, STATE_FILE, skippedFirstRun, type State } from './env';
import { OIDC_CLIENT_ID, OIDC_CLIENT_SECRET } from './fake-oidc';
import { linkAfter, logMark } from './mail';

const state = (): State => JSON.parse(fs.readFileSync(STATE_FILE, 'utf8'));

test.use({ storageState: { cookies: [], origins: [] } });

test('admin configures, tests, activates, verifies domain, signs in via SSO, requires SSO, blocks links, and shows failure page', async ({
  page,
  context,
}) => {
  const s = state();

  // Sign in to the dedicated SSO test company by emailed link first.
  const mark = logMark(s.serverLog);
  await page.goto('/sign-in');
  await page.getByLabel('Work email').fill(SSO_PERSON.email);
  await page.getByRole('button', { name: 'Email me a link' }).click();
  await expect(page.getByText(/a link is on its way/i)).toBeVisible();
  const link = await linkAfter(s.serverLog, mark);
  const skipKey = skippedFirstRun(s.ssoOrgId).localStorage[0]!.name;
  await page.evaluate(
    ([k, v]) => window.localStorage.setItem(k, v),
    [skipKey, '1'] as const,
  );
  await page.goto(link);
  await expect(page).not.toHaveURL(/\/sign-in/);

  // Also grab a second link token BEFORE requiring SSO so we can prove that
  // emailed links stop working once SSO is required.
  const preMark = logMark(s.serverLog);
  await page.request.post(`${BASE_URL}/auth/link`, { data: { email: SSO_PERSON.email } });
  const preRequireLink = await linkAfter(s.serverLog, preMark);

  // Open Settings > Single sign-on and configure the fake OIDC provider.
  await page.goto('/settings/sso');
  await expect(page.getByRole('heading', { name: 'Single sign-on', level: 1 })).toBeVisible();
  await expect(page.getByText(`${BASE_URL}/auth/sso/callback`)).toBeVisible();

  await page.getByLabel('Issuer URL').fill(s.oidcUrl);
  await page.getByLabel('Client ID').fill(OIDC_CLIENT_ID);
  await page.getByLabel('Client secret').fill(OIDC_CLIENT_SECRET);
  await page.getByRole('button', { name: 'Save provider' }).click();
  await expect(page.getByText('Draft', { exact: true })).toBeVisible();
  await expect(page.getByRole('button', { name: 'Activate' })).toBeDisabled();

  // Click Test sign-in (opens the fake provider in a new tab) and complete it.
  const popupPromise = context.waitForEvent('page');
  await page.getByRole('button', { name: 'Test sign-in' }).click();
  const popup = await popupPromise;
  await expect(popup.getByRole('heading', { name: 'Fake Identity Provider' })).toBeVisible();
  await popup.getByRole('button', { name: 'Continue to Payvy' }).click();
  await expect(popup).toHaveURL(/\/settings\/sso\?tested=1/);
  await expect(popup.getByText('Test sign-in succeeded')).toBeVisible();
  await popup.close();

  // Back in the main tab, reload/focus and Activate.
  await page.reload();
  await expect(page.getByRole('button', { name: 'Activate' })).toBeEnabled();
  await page.getByRole('button', { name: 'Activate' }).click();
  await expect(page.getByText('Active', { exact: true })).toBeVisible();

  // Add domain `sso-corp.test`, publish the TXT record to the test DNS stub, and Verify.
  await page.getByLabel('Domain').fill('sso-corp.test');
  await page.getByRole('button', { name: 'Add domain' }).click();
  const txtCode = page.locator('code', { hasText: /^payvy-verify=/ });
  await expect(txtCode).toBeVisible();
  const txtRecord = (await txtCode.innerText()).trim();

  await page.request.post(`${s.oidcUrl}/_test/dns-txt`, {
    data: { domain: 'sso-corp.test', records: [txtRecord] },
  });
  await page.getByRole('button', { name: 'Verify' }).click();
  await expect(page.getByText('Verified', { exact: true })).toBeVisible();

  // Require single sign-on is disabled from a link session.
  await expect(page.getByRole('button', { name: 'Require single sign-on' })).toBeDisabled();

  // Sign out, enter email on /sign-in, land at fake provider, and return signed in via SSO.
  await page.request.delete(`${BASE_URL}/auth/session`, {
    headers: { 'x-payvy-client': 'web' },
  });
  await page.goto('/sign-in');
  await page.getByLabel('Work email').fill(SSO_PERSON.email);
  await page.getByRole('button', { name: 'Email me a link' }).click();
  await expect(page.getByRole('heading', { name: 'Fake Identity Provider' })).toBeVisible();
  await page.getByRole('button', { name: 'Continue to Payvy' }).click();
  await expect(page).not.toHaveURL(/\/sign-in/);

  // Now signed in via SSO: open /settings/sso and turn on Require single sign-on.
  await page.goto('/settings/sso');
  await expect(page.getByRole('button', { name: 'Require single sign-on' })).toBeEnabled();
  await page.getByRole('button', { name: 'Require single sign-on' }).click();
  await expect(page.getByText('Required', { exact: true })).toBeVisible();

  // Verify the previously emailed link can no longer sign in.
  const token = preRequireLink.split('#token=')[1];
  const redeemRes = await page.request.post(`${BASE_URL}/auth/session`, {
    data: { token },
  });
  expect(redeemRes.status()).toBe(401);

  // Sign out and submit an address at the verified domain that the company doesn't have:
  // still redirects to the provider, and the callback lands on the plain SSO failure page.
  await page.request.delete(`${BASE_URL}/auth/session`, {
    headers: { 'x-payvy-client': 'web' },
  });
  await page.goto('/sign-in');
  await page.getByLabel('Work email').fill('unknown-person@sso-corp.test');
  await page.getByRole('button', { name: 'Email me a link' }).click();
  await expect(page.getByRole('heading', { name: 'Fake Identity Provider' })).toBeVisible();
  await page.getByRole('button', { name: 'Continue to Payvy' }).click();
  await expect(page).toHaveURL(/\/sign-in\?sso_error=account/);
  await expect(
    page.getByRole('heading', { name: "We couldn't sign you in through your company's provider" }),
  ).toBeVisible();

  // The address may belong to another company with no provider: an emailed
  // link can still be asked for, and answers as it does for any address.
  await page.getByRole('button', { name: 'Use an emailed link instead' }).click();
  await page.getByLabel('Work email').fill('unknown-person@sso-corp.test');
  await page.getByRole('button', { name: 'Email me a link', exact: true }).click();
  await expect(page.getByText('Check unknown-person@sso-corp.test')).toBeVisible();
});
