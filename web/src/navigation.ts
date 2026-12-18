import { useEffect, useState } from 'react';
import type { CommandName } from './api/commands.gen';
import { run } from './api/client';
import type { NavIconName } from './NavIcon';
import { useCan } from './permissions';
import { useSession } from './session';
import { useSetup } from './setup';

export interface Destination {
  href: string;
  label: string;
  icon?: NavIconName;
}

export const settingsHome = { href: '/settings', label: 'Settings' } as const;

/** Settings are grouped by task. Each command gates the corresponding page. */
const SETTINGS: { title: string; items: { href: string; label: string; command?: CommandName; hostedOnly?: boolean; suiteOnly?: boolean }[] }[] = [
  { title: 'Personal', items: [{ href: '/settings/preferences', label: 'Preferences' }] },
  {
    title: 'Company',
    items: [
      { href: '/settings/company', label: 'Company' },
      { href: '/settings/people', label: 'People', command: 'person.list' },
      { href: '/settings/agents', label: 'Agents', command: 'agent_key.create' },
      { href: '/settings/billing', label: 'Billing', command: 'billing.checkout', hostedOnly: true },
      { href: '/settings/notifications', label: 'Notifications', command: 'notification.configure' },
      { href: '/settings/vendor-portal', label: 'Vendor portal', command: 'vendor_portal.configure' },
      { href: '/settings/webhooks', label: 'Webhooks', command: 'webhook.list' },
      { href: '/settings/sso', label: 'Single sign-on', command: 'sso.get' },
      { href: '/settings/shared-sign-in', label: 'Shared sign-in', command: 'suite.get', suiteOnly: true },
      { href: '/settings/custom-fields', label: 'Custom fields', command: 'custom_field.define' },
    ],
  },
  { title: 'Bills in', items: [{ href: '/settings/email', label: 'Email-in address', command: 'email.new_address' }] },
  {
    title: 'Paying',
    items: [
      { href: '/settings/workflows', label: 'Workflows', command: 'workflow.get' },
      { href: '/settings/approvals', label: 'Approvals', command: 'approval_rules.set' },
      { href: '/settings/bank', label: 'Bank', command: 'bank.connect' },
      { href: '/settings/auto-pay', label: 'Auto-pay limit', command: 'auto_pay.raise_limit' },
      { href: '/settings/purchase-orders', label: 'Purchase orders', command: 'po.configure' },
      { href: '/settings/ledger', label: 'Ledger', command: 'ledger.configure' },
    ],
  },
];

export function useNavigation() {
  const { me } = useSession();
  const can = useCan();
  const setup = useSetup();
  const canSeeBatches = can('bill.list') && can('nacha.batch_list');
  const [hasBatchesOrConnection, setHasBatchesOrConnection] = useState(false);

  useEffect(() => {
    let generation = 0;
    setHasBatchesOrConnection(false);
    if (!canSeeBatches) return;
    const refresh = async () => {
      const current = ++generation;
      const [bank, list] = await Promise.all([
        run<{ connection?: { provider?: string } | null }>('bank.get', {}).catch(() => null),
        run<{ batches: unknown[] }>('nacha.batch_list', { limit: 1 }).catch(() => null),
      ]);
      if (generation === current) {
        setHasBatchesOrConnection(bank?.result.connection?.provider === 'nacha' || !!list?.result.batches.length);
      }
    };
    void refresh();
    window.addEventListener('payvy:changed', refresh);
    return () => { generation++; window.removeEventListener('payvy:changed', refresh); };
  }, [canSeeBatches, me.organization.id]);

  const main = [
    { href: '/', label: 'Waiting on you', icon: 'inbox', visible: can('inbox.get') },
    { href: '/inbox', label: 'Inbox', icon: 'documents', visible: can('document.list') },
    { href: '/bills', label: 'All bills', icon: 'bills', visible: can('bill.list') },
    { href: '/requests', label: 'Requests', icon: 'requests', visible: can('request.list') },
    { href: '/vendors', label: 'Vendors', icon: 'vendors', visible: can('vendor.list') },
    { href: '/purchase-orders', label: 'Purchase orders', icon: 'orders', visible: me.features.purchase_orders && can('po.list') },
    { href: '/nacha-batches', label: 'NACHA batches', icon: 'batches', visible: canSeeBatches && hasBatchesOrConnection },
    { href: '/start', label: 'Get started', icon: 'start', visible: setup.loaded && !setup.failed && !setup.done },
  ] as const;
  const settings = SETTINGS.map(group => ({
    ...group,
    items: group.items.filter(
      item =>
        (!item.command || can(item.command))
        && (!item.hostedOnly || me.plan?.billing)
        && (!item.suiteOnly || me.suite?.configured || me.suite?.linked),
    ),
  })).filter(group => group.items.length);
  return { main: main.filter(item => item.visible), settings };
}
