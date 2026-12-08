import { useEffect, useEffectEvent, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { useNavigate } from 'react-router';
import { CommandPalette, CommandPaletteInput, useCommandPaletteContext } from '@astryxdesign/core/CommandPalette';
import { createStaticSource, type SearchSource } from '@astryxdesign/core/Typeahead';
import { Kbd } from '@astryxdesign/core/Kbd';
import { NavIcon } from './NavIcon';
import { run } from './api/client';
import { statusOf, type Listed } from './bills/BillsTable';
import { date, money } from './money';
import { settingsHome, type Destination } from './navigation';
import type { PurchaseOrder } from './pages/PurchaseOrders';
import type { VendorSummary } from './pages/Vendors';
import { useCan } from './permissions';
import { billStatus } from './status';
import type { PageAction } from './usePageAction';

type Group = 'Go to' | 'Settings' | 'Actions' | 'Bills' | 'Vendors' | 'Purchase orders';
interface MenuDestination extends Destination {
  detail?: string;
  action?: PageAction | 'switch-company';
}
interface Entry extends MenuDestination {
  id: string;
  auxiliaryData: { group: Group };
}

function entry(group: Group, destination: MenuDestination): Entry {
  return { ...destination, id: group + ':' + (destination.action ?? destination.href), auxiliaryData: { group } };
}

export function SettingsShortcut() {
  return <span className="payvy-menu-keys" aria-hidden="true"><Kbd keys="g" /> then <Kbd keys="s" /></span>;
}

async function billEntries(q: string) {
  const { result } = await run<{ bills: Listed[] }>('bill.list', { q, limit: 5 });
  return result.bills.map(row => entry('Bills', {
    href: '/bills/' + row.bill.id,
    label: row.bill.invoice_number + ' · ' + row.bill.vendor_name,
    detail: money(row.payable_cents) + ' · ' + billStatus(statusOf(row), row).label,
    icon: 'bills',
  }));
}

async function vendorEntries(q: string) {
  const { result } = await run<{ vendors: Pick<VendorSummary, 'id' | 'name'>[] }>('vendor.list', { q });
  return result.vendors.slice(0, 5).map(v => entry('Vendors', { href: '/vendors/' + v.id, label: v.name, icon: 'vendors' }));
}

async function poEntries(q: string) {
  const { result } = await run<{ purchase_orders: PurchaseOrder[] }>('po.list', { q });
  return result.purchase_orders.slice(0, 5).map(po => entry('Purchase orders', {
    href: '/purchase-orders/' + po.id,
    label: po.po_number + ' · ' + po.vendor_name,
    detail: po.period_start || po.period_end ? (date(po.period_start) || '…') + ' – ' + (date(po.period_end) || '…') : 'No period',
    icon: 'orders',
  }));
}

type RecordGroup = 'bills' | 'vendors' | 'orders';
type RecordAnswer = { q: string; groups: Partial<Record<RecordGroup, Entry[]>> };

function useRecordSearch(q: string, purchaseOrders: boolean) {
  const can = useCan();
  const bills = can('bill.list');
  const vendors = can('vendor.list');
  const [answer, setAnswer] = useState<RecordAnswer | null>(null);
  useEffect(() => {
    if (q.length < 2) return;
    let current = true;
    async function collect(group: RecordGroup, request: Promise<Entry[]>) {
      const items = await request.catch(() => []);
      if (current) setAnswer(previous => ({
        q, groups: { ...(previous?.q === q ? previous.groups : {}), [group]: items },
      }));
    }
    const timer = window.setTimeout(() => {
      if (bills) void collect('bills', billEntries(q));
      if (vendors) void collect('vendors', vendorEntries(q));
      if (purchaseOrders) void collect('orders', poEntries(q));
    }, 200);
    return () => { current = false; window.clearTimeout(timer); };
  }, [q, bills, vendors, purchaseOrders]);
  const groups = answer?.q === q ? answer.groups : undefined;
  const pending = q.length >= 2 && ((bills && !groups?.bills) || (vendors && !groups?.vendors) || (purchaseOrders && !groups?.orders));
  return { answer, pending };
}

/** Astryx reads one snapshot per search. Ask it to read the same query again
 * when records arrive, keeping the person's highlighted local command. */
function MenuInput({ source, onQuery }: { source: SearchSource<Entry>; onQuery: (q: string) => void }) {
  const palette = useCommandPaletteContext()!;
  const previous = useRef(source);
  const query = useRef('');
  const keep = useRef<string | undefined>(undefined);
  const refresh = useEffectEvent(() => {
    keep.current = palette.selectableItems[palette.highlightedIndex]?.value;
    palette.setSearch(query.current);
  });
  useLayoutEffect(() => {
    if (source !== previous.current) {
      previous.current = source;
      refresh();
    }
  }, [source]);
  useLayoutEffect(() => {
    if (!palette.isBusy && palette.highlightedIndex < 0 && palette.selectableItems.length) {
      const index = palette.selectableItems.findIndex(item => item.value === keep.current);
      palette.setHighlightedIndex(Math.max(0, index));
      keep.current = undefined;
    }
  }, [palette]);
  return <CommandPaletteInput label="Search pages, actions and records" placeholder="Search pages, actions and records…"
    onChange={e => { query.current = e.currentTarget.value; keep.current = undefined; onQuery(query.current.trim()); }} />;
}

interface MenuProps {
  main: Destination[];
  settings: Destination[];
  back?: Destination;
  canSwitch: boolean;
  onSwitch: () => void;
  onClose: () => void;
}

export function CommandMenu({ main, settings, back, canSwitch, onSwitch, onClose }: MenuProps) {
  const navigate = useNavigate();
  const can = useCan();
  const upload = can('document.upload');
  const recordCredit = can('credit.create');
  const add = can('vendor.create');
  const start = can('request.create');
  const [q, setQuery] = useState('');
  const { answer, pending } = useRecordSearch(q, main.some(item => item.href === '/purchase-orders'));
  const local = useMemo(() => [
    ...[...main, settingsHome].map(d => entry('Go to', d)),
    ...(back ? [entry('Settings', back)] : []),
    ...settings.map(d => entry('Settings', d)),
    ...(upload ? [entry('Actions', { label: 'Upload a document', href: '/inbox', icon: 'upload', action: 'upload' })] : []),
    ...(recordCredit ? [entry('Actions', { label: 'Record a credit', href: '/vendors', icon: 'vendors', action: 'record-credit' })] : []),
    ...(add ? [entry('Actions', { label: 'Add a vendor', href: '/vendors', icon: 'vendors', action: 'add-vendor' })] : []),
    ...(start ? [entry('Actions', { label: 'Start a request', href: '/requests', icon: 'requests', action: 'start-request' })] : []),
    ...(canSwitch ? [entry('Actions', { label: 'Switch company', href: '/', icon: 'switch', action: 'switch-company' })] : []),
  ], [main, settings, back, canSwitch, upload, add, start, recordCredit]);
  const records = useMemo(() => [
    ...(answer?.groups.bills ?? []), ...(answer?.groups.vendors ?? []), ...(answer?.groups.orders ?? []),
  ], [answer]);
  const source = useMemo<SearchSource<Entry>>(() => {
    const pages = createStaticSource(local, { keywords: item => item.auxiliaryData.group === 'Settings' ? ['Settings ' + item.label] : [] });
    return {
      bootstrap: () => local.filter(item => item.auxiliaryData.group !== 'Settings'),
      search: async query => [...await pages.search(query), ...(query.trim() === answer?.q ? records : [])],
    };
  }, [local, answer?.q, records]);
  function select(id: string) {
    const visibleRecords = answer?.q === q ? records : [];
    const item = [...local, ...visibleRecords].find(row => row.id === id);
    if (!item) return;
    if (item.action === 'switch-company') onSwitch();
    else navigate(item.href, item.action ? { state: { action: item.action } } : undefined);
  }
  return <CommandPalette className="payvy-command-menu" label="Command menu" width={500} maxHeight="min(640px, 80dvh)" isOpen onOpenChange={open => { if (!open) onClose(); }}
    searchSource={source} onValueChange={select} footer={false}
    emptySearchText={pending ? 'Searching…' : 'No results'}
    input={<MenuInput source={source} onQuery={setQuery} />}
    renderItem={item => <>
      <NavIcon name={item.icon ?? 'settings'} solid />
      <span className="payvy-command-label" title={[item.label, item.detail].filter(Boolean).join(' · ')}><span>{item.label}</span>{item.detail && <small>{item.detail}</small>}</span>
      {item.href === settingsHome.href && <SettingsShortcut />}
    </>}
  />;
}
