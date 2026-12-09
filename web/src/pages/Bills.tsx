import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { useSearchParams } from 'react-router';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { EmptyState } from '@astryxdesign/core/EmptyState';
import { Kbd } from '@astryxdesign/core/Kbd';
import { Selector } from '@astryxdesign/core/Selector';
import { Spinner } from '@astryxdesign/core/Spinner';
import { SegmentedControl, SegmentedControlItem } from '@astryxdesign/core/SegmentedControl';
import { TextInput } from '@astryxdesign/core/TextInput';
import { Page } from '../Page';
import { run } from '../api/client';
import { BillsTable, type Listed } from '../bills/BillsTable';
import { BulkBar } from '../bills/BulkActions';
import { WaitingBills } from '../bills/WaitingBills';
import { typing as typingIn } from '../documents/InboxViews';
import { FilterChips, ListFilters, type Vendor } from '../bills/ListFilters';
import { readView, sorts, tabs, type TabId, type Update } from '../bills/view';
import type { CustomFieldDef } from '../customFields/CustomFields';
import { moneyIn } from '../money';

interface Total {
  count: number;
  total_cents: number;
}
interface Result {
  bills: Listed[];
  tabs?: Record<TabId, Total>;
  total: Total;
  total_by_currency?: { currency: string; count: number; total_cents: number }[];
  next_cursor: string | null;
  truncated: boolean;
}

function Search({
  value,
  update,
  onPending,
}: {
  value: string;
  update: Update;
  onPending: (pending: boolean) => void;
}) {
  const [draft, setDraft] = useState(value);
  const timer = useRef<ReturnType<typeof setTimeout> | undefined>(undefined);
  const updateView = useRef(update);
  useLayoutEffect(() => {
    updateView.current = update;
  }, [update]);
  useLayoutEffect(() => {
    setDraft(value);
    onPending(false);
    return () => clearTimeout(timer.current);
  }, [value, onPending]);
  return (
    <TextInput
      label="Search bills"
      isLabelHidden
      type="search"
      placeholder="Search vendor or invoice…"
      value={draft}
      onChange={(text) => {
        clearTimeout(timer.current);
        setDraft(text);
        onPending(text.trim() !== value);
        timer.current = setTimeout(() => {
          if (text.trim() !== value) updateView.current({ q: text.trim() || null });
        }, 250);
      }}
      width="100%"
    />
  );
}

function AllBills() {
  const [params, setParams] = useSearchParams();
  const view = useMemo(() => readView(params), [params]);
  const update = useCallback<Update>(
    (changes) => {
      const next = new URLSearchParams(params);
      for (const [key, value] of Object.entries(changes)) {
        next.delete(key);
        for (const v of Array.isArray(value) ? value : value ? [value] : []) next.append(key, v);
      }
      if (next.toString() !== params.toString()) setParams(next);
    },
    [params, setParams],
  );
  const [typing, setTyping] = useState(false);
  const [loaded, setData] = useState<(Result & { view: typeof view }) | null>(null);
  const data = loaded?.view === view ? loaded : null;
  const [error, setError] = useState('');
  const [busy, setBusy] = useState(false);
  const [selected, setSelected] = useState(new Set<string>());
  const [vendors, setVendors] = useState<Vendor[]>([]);
  const [customDefs, setCustomDefs] = useState<CustomFieldDef[]>([]);
  const [vendorError, setVendorError] = useState('');
  const generation = useRef(0);
  const loading = useRef(false);
  useEffect(() => {
    let live = true;
    run<{ vendors: Vendor[] }>('vendor.list', {})
      .then((r) => {
        if (live) setVendors(r.result.vendors);
      })
      .catch((e) => {
        if (live) setVendorError(e.message);
      });
    run<{ custom_fields: CustomFieldDef[] }>('custom_field.list', { include_retired: true, applies_to: 'bill' })
      .then((r) => {
        if (live) setCustomDefs(r.result.custom_fields);
      })
      .catch(() => {});
    return () => {
      live = false;
    };
  }, []);
  const load = useCallback(
    (cursor?: string) => {
      if (cursor && loading.current) return;
      const id = ++generation.current;
      loading.current = true;
      setBusy(true);
      setError('');
      if (!cursor) {
        setSelected(new Set());
        setData(null);
      }
      run<Result>('bill.list', { ...view.input, cursor, counts: !cursor })
        .then(({ result }) => {
          if (generation.current !== id) return;
          setData((prev) => ({
            ...result, view,
            tabs: cursor ? prev?.tabs : result.tabs,
            truncated: result.truncated || Boolean(cursor && prev?.truncated),
            bills: cursor && prev?.view === view ? [...prev.bills, ...result.bills] : result.bills,
          }));
        })
        .catch((e) => {
          if (generation.current === id) setError(e.message);
        })
        .finally(() => {
          if (generation.current === id) {
            loading.current = false;
            setBusy(false);
          }
        });
    },
    [view],
  );
  useEffect(() => {
    load();
    return () => {
      generation.current++;
    };
  }, [load]);
  const sortChoices = Object.entries(sorts).filter(
    ([k]) => !['released_desc', 'paid_desc'].includes(k) || k === view.tab.sort || k === view.sort,
  );
  const changeTab = (id: string) =>
    update({
      tab: id === 'open' ? null : id,
      sort: null,
      status: null,
      ...(view.dateField === 'paid' && id !== 'all' && id !== 'paid' && { date: null, from: null, to: null }),
    });
  // O, N, R, I, P and A pick a list, as R, F and N do in the inbox.
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (typingIn(e) || e.shiftKey) return;
      const t = tabs.find((x) => x.key === e.key.toLowerCase());
      if (!t) return;
      e.preventDefault();
      if (t.id !== view.tab.id) changeTab(t.id);
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  });
  return (
    <Page
      wide
      title="All bills"
      eyebrow="Accounts payable"
      actions={<Button label="Add invoices" href="/inbox" variant="primary" size="sm" />}
    >
      {/* The same switch the inbox uses for its lists, with each list's count after its name. */}
      <div className="payvy-bill-tabs">
        <SegmentedControl label="Which bills" value={view.tab.id} onChange={changeTab}>
          {tabs.map((t) => (
            <SegmentedControlItem
              key={t.id}
              value={t.id}
              label={t.label}
              aria-keyshortcuts={t.key.toUpperCase()}
              icon={
                <span className="payvy-bill-tab-end">
                  <span className="payvy-bill-count">{data?.tabs?.[t.id].count.toLocaleString() ?? '…'}</span>
                  <Kbd keys={t.key} aria-hidden />
                </span>
              }
            />
          ))}
        </SegmentedControl>
      </div>
      <div className="payvy-bill-toolbar">
        <Search value={view.q ?? ''} update={update} onPending={setTyping} />
        <ListFilters view={view} vendors={vendors} customDefs={customDefs} error={vendorError} update={update} />
        <Selector
          label="Sort bills"
          isLabelHidden
          value={view.sort}
          onChange={(sort) => update({ sort: sort === view.tab.sort ? null : sort })}
          options={sortChoices.map(([value, label]) => ({ value, label }))}
          width={165}
        />
      </div>
      <FilterChips view={view} vendors={vendors} customDefs={customDefs} update={update} />
      <section
        id="bill-results"
        role="region"
        aria-label={view.tab.label}
        className="payvy-bill-results"
        aria-busy={busy || typing}
      >
        {error && <Banner status="error" title="Couldn't load bills" description={error} />}
        {(typing || (!data && busy)) && <Spinner label="Loading bills" />}
        {!typing && data && (
          <>
            <div className="payvy-list-caption">
              {data.total.count.toLocaleString()} {data.total.count === 1 ? 'bill' : 'bills'} ·{' '}
              {data.total_by_currency && data.total_by_currency.length > 1
                ? data.total_by_currency.map((r) => moneyIn(r.total_cents, r.currency)).join(' · ')
                : moneyIn(data.total.total_cents, data.total_by_currency?.[0]?.currency)}
            </div>
            {data.truncated && (
              <p>
                Workflow statuses cover the newest 5,000 matching open bills. Narrow the filters to see the
                rest.
              </p>
            )}
            {data.bills.length === 0 ? (
              <EmptyState title="No matching bills" description="Try another tab or change the filters." />
            ) : (
              <>
                <BulkBar
                  bills={data.bills.filter((r) => selected.has(r.bill.id))}
                  onClear={() => setSelected(new Set())}
                  onDone={() => load()}
                />
                <BillsTable
                  bills={data.bills}
                  paidDate={view.tab.id === 'paid'}
                  selectedIds={selected}
                  onSelectedIdsChange={setSelected}
                />
                {data.next_cursor && (
                  <Button
                    label={busy ? 'Loading…' : 'Load more'}
                    variant="secondary"
                    isDisabled={busy}
                    onClick={() => load(data.next_cursor!)}
                  />
                )}
              </>
            )}
          </>
        )}
      </section>
    </Page>
  );
}

export function Bills({ mine = false }: { mine?: boolean }) {
  return mine ? <WaitingBills /> : <AllBills />;
}
