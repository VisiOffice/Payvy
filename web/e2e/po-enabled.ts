import { expect, test as base, type Page } from '@playwright/test';
import { agent } from './api';

export async function personCommand<T = unknown>(page: Page, command: string, input: object): Promise<T> {
  const res = await page.request.post(`/api/commands/${command}`, {
    headers: { 'x-payvy-client': 'web' },
    data: { mode: 'commit', input },
  });
  expect(res.ok(), await res.text()).toBeTruthy();
  const body = (await res.json()) as { result: T };
  return body.result;
}

// Each lane shares a company. Playwright gives fixture teardown its own timeout
// so a failed browser action cannot use up the time needed to restore the switch.
export const test = base.extend({
  page: async ({ page }, use) => {
    const { enabled } = await agent<{ enabled: boolean }>('po.settings', {});
    if (!enabled) await personCommand(page, 'po.configure', { enabled: true });
    try {
      await use(page);
    } finally {
      if (!enabled) await personCommand(page, 'po.configure', { enabled: false });
    }
  },
});
