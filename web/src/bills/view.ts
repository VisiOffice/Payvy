import type { BillListInput } from '../api/commands.gen';
import { cents } from '../money';

export const tabs = [
  { id: 'open', label: 'Open', sort: 'due_asc', key: 'o' },
  { id: 'awaiting_approval', label: 'Needs approval', sort: 'due_asc', key: 'n' },
  { id: 'ready_to_pay', label: 'Ready to pay', sort: 'due_asc', key: 'r' },
  { id: 'released', label: 'In payment', sort: 'released_desc', key: 'i' },
  { id: 'paid', label: 'Paid', sort: 'paid_desc', key: 'p' },
  { id: 'all', label: 'All', sort: 'received_desc', key: 'a' },
] as const;
export const sorts = {
  due_asc: 'Due date',
  amount_desc: 'Largest amount',
  received_desc: 'Newest received',
  vendor_asc: 'Vendor A to Z',
  paid_desc: 'Newest paid',
  released_desc: 'Newest released',
};
export const dates = { invoice: 'Invoice date', due: 'Due date', received: 'Received date', paid: 'Paid date' };
export const statuses = {
  awaiting_approval: 'Needs approval',
  awaiting_release: 'Ready for release',
  ready_to_pay: 'Pays automatically',
  held: 'On hold',
  waiting_for: 'Waiting for a signal',
  waiting_until: 'Waiting for period end',
  released: 'In payment',
  paid: 'Paid',
  rejected: 'Rejected',
  void: 'Void',
};
export type TabId = (typeof tabs)[number]['id'];
export type DateField = keyof typeof dates;
export type Update = (changes: Record<string, string | string[] | null>) => void;
const uuid = /^[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/i;

function day(raw: string | null) {
  if (!raw || !/^\d{4}-\d{2}-\d{2}$/.test(raw) || raw.startsWith('0000')) return undefined;
  const value = new Date(raw + 'T00:00:00Z');
  return Number.isFinite(value.valueOf()) && value.toISOString().startsWith(raw) ? raw : undefined;
}
export function amount(raw: string | null) {
  const value = raw && cents(raw);
  return typeof value === 'number' && Number.isSafeInteger(value) ? value : undefined;
}
function known<T extends string>(value: string | null, choices: Record<T, string>): value is T {
  return value !== null && Object.hasOwn(choices, value);
}
export function readView(params: URLSearchParams) {
  const tab = tabs.find((t) => t.id === params.get('tab')) ?? tabs[0];
  const sortParam = params.get('sort');
  const sort = known(sortParam, sorts) ? sortParam : tab.sort;
  const vendors = [...new Set(params.getAll('vendor').filter((v) => uuid.test(v)))];
  const fine = tab.id === 'open' || tab.id === 'all';
  const allowedStatuses = Object.keys(statuses).filter(
    (s) => tab.id === 'all' || !['released', 'paid', 'rejected', 'void'].includes(s),
  );
  const status = params.get('status');
  const narrow = fine && known(status, statuses) && allowedStatuses.includes(status) ? status : undefined;
  const paidDates = tab.id === 'paid' || tab.id === 'all';
  const field = params.get('date') ?? 'invoice';
  const dateField = known(field, dates) && (field !== 'paid' || paidDates) ? field : undefined;
  let from = dateField && day(params.get('from'));
  let to = dateField && day(params.get('to'));
  if (from && to && from > to) {
    from = undefined;
    to = undefined;
  }
  let min = amount(params.get('min'));
  let max = amount(params.get('max'));
  if (min !== undefined && max !== undefined && min > max) {
    min = undefined;
    max = undefined;
  }
  const q = params.get('q')?.trim() || undefined;
  const customFilters: Record<string, string[]> = {};
  const customKeys: string[] = [];
  for (const [k, v] of params.entries()) {
    if (!k.startsWith('cf_')) continue;
    const fieldKey = k.slice(3);
    if (!/^[a-z0-9_]{1,40}$/.test(fieldKey)) continue;
    const trimmed = v.trim();
    if (!trimmed) continue;
    let list = customFilters[fieldKey];
    if (!list) {
      if (customKeys.length >= 3) continue;
      customKeys.push(fieldKey);
      list = [];
      customFilters[fieldKey] = list;
    }
    if (!list.includes(trimmed)) {
      list.push(trimmed);
    }
  }
  const customPayload: Record<string, string | string[]> | undefined =
    customKeys.length > 0
      ? Object.fromEntries(
          customKeys.map((k) => {
            const vals = customFilters[k] ?? [];
            return [k, vals.length === 1 ? (vals[0] ?? '') : vals];
          }),
        )
      : undefined;
  const input: BillListInput = {
    sort,
    limit: 100,
    tab: tab.id === 'open' ? 'open' : tab.id === 'released' ? 'in_payment' : undefined,
    q,
    vendor_ids: vendors.length ? vendors : undefined,
    min_cents: min,
    max_cents: max,
    date_field: from || to ? dateField : undefined,
    date_from: from,
    date_to: to,
    states: tab.id === 'all' ? undefined : [tab.id === 'paid' ? 'paid' : 'open'],
    statuses: narrow
      ? [narrow]
      : tab.id === 'ready_to_pay'
        ? ['awaiting_release', 'ready_to_pay']
        : tab.id === 'awaiting_approval'
          ? [tab.id]
          : undefined,
    custom: customPayload,
  };
  return {
    tab,
    sort,
    vendors,
    fine,
    narrow,
    allowedStatuses,
    paidDates,
    dateField,
    from,
    to,
    min,
    max,
    q,
    customFilters,
    input,
  };
}
export type View = ReturnType<typeof readView>;
export const clearFilters = {
  vendor: null,
  date: null,
  from: null,
  to: null,
  min: null,
  max: null,
  status: null,
  q: null,
};

export function clearFiltersFor(view: View): Record<string, null> {
  const customClears = Object.fromEntries(Object.keys(view.customFilters).map((k) => [`cf_${k}`, null]));
  return { ...clearFilters, ...customClears };
}

// UTC arithmetic keeps these plain dates independent of the browser's time zone.
const calendarDate = (year: number, month: number, day: number) =>
  new Date(Date.UTC(year, month, day)).toISOString().slice(0, 10);

export function presetRange(preset: string, today: string) {
  const date = new Date(today);
  const y = date.getUTCFullYear();
  const m = date.getUTCMonth();
  switch (preset) {
    case 'Last month': return [calendarDate(y, m - 1, 1), calendarDate(y, m, 0)] as const;
    case 'Last 30 days': return [calendarDate(y, m, date.getUTCDate() - 29), today] as const;
    case 'This year': return [calendarDate(y, 0, 1), calendarDate(y, 11, 31)] as const;
    default: return [calendarDate(y, m, 1), calendarDate(y, m + 1, 0)] as const;
  }
}
