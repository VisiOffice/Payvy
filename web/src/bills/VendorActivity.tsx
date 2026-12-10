// A vendor's bills and what has been paid to it, in one list a person can
// narrow to either and search. Bills alone keep selection for bulk actions.
import { useCallback, useEffect, useMemo, useState } from 'react';
import { Badge } from '@astryxdesign/core/Badge';
import { Banner } from '@astryxdesign/core/Banner';
import { Card } from '@astryxdesign/core/Card';
import { EmptyState } from '@astryxdesign/core/EmptyState';
import { Link } from '@astryxdesign/core/Link';
import { SegmentedControl, SegmentedControlItem } from '@astryxdesign/core/SegmentedControl';
import { Spinner } from '@astryxdesign/core/Spinner';
import { Table, pixel, proportional, type TableColumn } from '@astryxdesign/core/Table';
import { Text } from '@astryxdesign/core/Text';
import { TextInput } from '@astryxdesign/core/TextInput';
import { VStack } from '@astryxdesign/core/VStack';
import { run } from '../api/client';
import { METHOD } from '../inbox/types';
import { date, money } from '../money';
import { billStatus } from '../status';
import { BillsTable, statusOf, type Listed } from './BillsTable';
import { BulkBar } from './BulkActions';

type Variant = 'neutral' | 'info' | 'success' | 'warning' | 'error';

export interface VendorPayment {
  kind: 'bank' | 'card' | 'outside';
  id: string;
  at: string;
  amount_cents: number;
  method: string | null;
  status: string;
  bill_id: string | null;
  invoice_number: string | null;
  card_last_four: string | null;
  link: string | null;
}

interface Row extends Record<string, unknown> {
  id: string;
  kind: 'bill' | 'payment';
  /** Sorts the list; a calendar date or a timestamp. */
  when: string;
  dateText: string;
  invoice: string | null;
  billId: string | null;
  detail: string;
  amount: string;
  status: { label: string; variant: Variant };
  haystack: string;
}

const PAYMENT_STATUS: Record<string, { label: string; variant: Variant }> = {
  submitting: { label: 'Sending', variant: 'info' },
  awaiting_bank_approval: { label: 'Awaiting approval in the bank', variant: 'warning' },
  pending: { label: 'Pending', variant: 'info' },
  exported: { label: 'Exported (NACHA)', variant: 'warning' },
  sent: { label: 'Sent', variant: 'success' },
  failed: { label: 'Failed', variant: 'error' },
  cancelled: { label: 'Cancelled', variant: 'error' },
  rejected: { label: 'Rejected', variant: 'error' },
  returned: { label: 'Returned', variant: 'error' },
  posted: { label: 'Charged', variant: 'success' },
  reversed: { label: 'Reversed', variant: 'error' },
  dismissed: { label: 'Set aside', variant: 'neutral' },
  recorded: { label: 'Recorded as paid', variant: 'success' },
};

function words(s: string): string {
  const t = s.replaceAll('_', ' ');
  return t.charAt(0).toUpperCase() + t.slice(1);
}

function how(p: VendorPayment): string {
  if (p.kind === 'card') return p.card_last_four ? `Card ••${p.card_last_four}` : 'Card';
  const method = p.method ? (METHOD[p.method] ?? words(p.method)) : 'Payment';
  return p.kind === 'outside' ? `${method}, paid outside Payvy` : method;
}

function billRow(l: Listed): Row {
  const status = billStatus(statusOf(l), l);
  const when = l.bill.invoice_date ?? l.bill.due_date ?? '';
  const amount = money(l.bill.amount_cents);
  return {
    id: `bill:${l.bill.id}`,
    kind: 'bill',
    when,
    dateText: date(when),
    invoice: l.bill.invoice_number,
    billId: l.bill.id,
    detail: l.bill.due_date ? `Due ${date(l.bill.due_date)}` : '',
    amount,
    status,
    haystack: `bill ${l.bill.invoice_number} ${amount} ${status.label}`.toLocaleLowerCase(),
  };
}

function paymentRow(p: VendorPayment): Row {
  const status = PAYMENT_STATUS[p.status] ?? { label: words(p.status), variant: 'neutral' as Variant };
  // A payment recorded another way has only a calendar date.
  const when = p.kind === 'outside' ? p.at.slice(0, 10) : p.at;
  const amount = money(p.amount_cents);
  const detail = how(p);
  return {
    id: `${p.kind}:${p.id}`,
    kind: 'payment',
    when,
    dateText: date(when),
    invoice: p.invoice_number,
    billId: p.bill_id,
    detail,
    amount,
    status,
    haystack: `payment ${p.invoice_number ?? ''} ${amount} ${detail} ${status.label}`.toLocaleLowerCase(),
  };
}

const COLUMNS: TableColumn<Row>[] = [
  { key: 'dateText', header: 'Date', width: pixel(128) },
  {
    key: 'kind',
    header: 'Type',
    width: pixel(82),
    renderCell: (row) => <Badge label={row.kind === 'bill' ? 'Bill' : 'Payment'} variant={row.kind === 'bill' ? 'neutral' : 'info'} />,
  },
  {
    key: 'invoice',
    header: 'Invoice',
    width: proportional(2),
    renderCell: (row) =>
      row.invoice && row.billId ? <Link href={`/bills/${row.billId}`}>{row.invoice}</Link> : <Text type="supporting">Not paired with a bill</Text>,
  },
  { key: 'detail', header: 'Details', width: proportional(2) },
  {
    key: 'amount',
    header: 'Amount',
    width: pixel(108),
    align: 'end',
    renderCell: (row) => <Text weight="semibold" hasTabularNumbers>{row.amount}</Text>,
  },
  {
    key: 'status',
    header: 'Status',
    width: pixel(150),
    renderCell: (row) => <Badge label={row.status.label} variant={row.status.variant} />,
  },
];

export function VendorActivity({ vendorId, bills, onReloadBills }: {
  vendorId: string;
  bills: Listed[] | null;
  onReloadBills: () => Promise<void>;
}) {
  const [payments, setPayments] = useState<VendorPayment[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [show, setShow] = useState('all');
  const [search, setSearch] = useState('');
  const [selectedIds, setSelectedIds] = useState<Set<string>>(new Set());

  const loadPayments = useCallback(async () => {
    const r = await run<{ payments: VendorPayment[] }>('vendor.payments', { vendor_id: vendorId });
    setPayments(r.result.payments);
  }, [vendorId]);

  useEffect(() => {
    setPayments(null);
    setError(null);
    setSelectedIds(new Set());
    loadPayments().catch((e) => setError(e instanceof Error ? e.message : String(e)));
  }, [loadPayments]);

  const needle = search.trim().toLocaleLowerCase();
  const billRows = useMemo(() => (bills ?? []).map((l) => ({ listed: l, row: billRow(l) })), [bills]);
  const shownBills = useMemo(() => billRows.filter((b) => b.row.haystack.includes(needle)).map((b) => b.listed), [billRows, needle]);
  const rows = useMemo(() => {
    const list = [
      ...(show === 'payments' ? [] : billRows.map((b) => b.row)),
      ...(show === 'bills' ? [] : (payments ?? []).map(paymentRow)),
    ].filter((r) => r.haystack.includes(needle));
    return list.sort((a, b) => b.when.localeCompare(a.when));
  }, [billRows, payments, show, needle]);

  const loading = !bills || (!payments && !error);
  const total = (bills?.length ?? 0) + (payments?.length ?? 0);
  const count = show === 'bills' ? shownBills.length : rows.length;
  const noun = show === 'bills' ? 'bill' : show === 'payments' ? 'payment' : 'item';

  return (
    <VStack gap={3}>
      {!loading && total > 0 && (
        <div className="payvy-toolbar">
          <TextInput label="Search bills and payments" isLabelHidden type="search" placeholder="Search invoice, amount or method…"
            value={search} onChange={setSearch} width="100%" />
          <SegmentedControl label="Show" value={show} onChange={(v) => { setShow(v); setSelectedIds(new Set()); }}>
            <SegmentedControlItem value="all" label="All" />
            <SegmentedControlItem value="bills" label="Bills" />
            <SegmentedControlItem value="payments" label="Payments" />
          </SegmentedControl>
        </div>
      )}
      {error && <Banner status="error" title="Couldn't load payments" description={error} />}
      {loading && <Spinner label="Loading bills and payments" />}
      {!loading && total === 0 && !error && (
        <Card>
          <Text type="supporting">No bills or payments from this vendor yet.</Text>
        </Card>
      )}
      {!loading && total > 0 && <>
        <div className="payvy-list-caption"><span>{count} {count === 1 ? noun : `${noun}s`}</span></div>
        {count === 0 ? <EmptyState title="Nothing matches" description="Try another invoice number or amount, or show everything." />
          : show === 'bills' ? <>
              <BulkBar bills={shownBills.filter((b) => selectedIds.has(b.bill.id))} onClear={() => setSelectedIds(new Set())}
                onDone={async () => {
                  setSelectedIds(new Set());
                  await Promise.all([onReloadBills(), loadPayments()]);
                }} />
              <BillsTable bills={shownBills} showVendor={false} selectedIds={selectedIds} onSelectedIdsChange={setSelectedIds} />
            </>
          : <div className="payvy-table payvy-grid"><Table data={rows} columns={COLUMNS} idKey="id" hasHover /></div>}
      </>}
    </VStack>
  );
}
