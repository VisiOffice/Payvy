// A table of bills, for All bills and a vendor's page.
import { Badge } from '@astryxdesign/core/Badge';
import { Link } from '@astryxdesign/core/Link';
import { Table, pixel, proportional, useTableSelection, type TableColumn } from '@astryxdesign/core/Table';
import { Text } from '@astryxdesign/core/Text';
import { DueText } from '../Due';
import { date, moneyIn } from '../money';
import { billStatus, type ReleaseContext } from '../status';

interface BillRow extends Record<string, unknown> {
  id: string;
  vendor: string;
  invoice: string;
  due: string;
  dueIso: string | null;
  amount: string;
  /** awaiting_release, paid, … */
  status: string;
  sent: string | null;
  revised: boolean;
  disputed: boolean;
  creditAvailable: boolean;
  poSuggested: boolean;
  fundingState: 'funded' | 'held' | 'partial' | 'none';
  outsideState: string | null;
  paidDate: string;
  badge: ReturnType<typeof billStatus>;
}

export interface Listed extends ReleaseContext {
  bill: {
    id: string;
    vendor_id: string;
    vendor_name: string;
    invoice_number: string;
    invoice_date?: string;
    paid_on?: string | null;
    due_date: string | null;
    amount_cents: number;
    currency?: string;
    state: string;
  };
  progress: unknown;
  /** How many copies of this invoice have arrived (2+ shows “Sent N×”). */
  received_count?: number;
  /** A revised copy's amount while it awaits a person's decision. */
  pending_revision_amount_cents?: number | null;
  has_po_suggestion?: boolean;
  funding_state?: 'funded' | 'held' | 'partial' | 'none';
  outside_payment?: { state: string; po_number: string } | null;
  disputed_cents?: number;
  vendor_has_unapplied_credit?: boolean;
  payable_cents: number;
}

/** Open bills' progress is a status object, closed ones have none. */
export function statusOf(l: Listed): string {
  const p = l.progress as { status?: string } | string | null;
  const s = typeof p === 'string' ? p : (p?.status ?? l.bill.state);
  return s;
}


const COLUMNS: TableColumn<BillRow>[] = [
  { key: 'vendor', header: 'Vendor', width: proportional(3), renderCell: (row) => <Link href={`/bills/${row.id}`}>{row.vendor}</Link> },
  {
    key: 'invoice',
    width: proportional(2),
    header: 'Invoice',
    renderCell: (row) => (
      <>
        <Link href={`/bills/${row.id}`}>{row.invoice}</Link>
        {row.sent && <> <Badge label={row.sent} variant="info" /></>}
        {row.revised && <> <Badge label="Revised" variant="warning" /></>}
        {row.creditAvailable && <> <Badge label="Credit available" variant="info" /></>}
        {row.disputed && <> <Badge label="Disputed" variant="warning" /></>}
        {row.poSuggested && <> <Badge label="PO suggested" variant="info" /></>}
        {row.fundingState === 'funded' && <> <Badge label="Funded" variant="success" /></>}
        {row.fundingState === 'held' && <> <Badge label="Held" variant="info" /></>}
        {row.fundingState === 'partial' && <> <Badge label="Part funded" variant="warning" /></>}
        {row.outsideState && (
          <>
            {' '}
            <Badge
              label={
                row.outsideState === 'paid'
                  ? 'Paid outside Payvy'
                  : row.outsideState === 'awaiting_confirmation'
                    ? 'Paid outside · confirm'
                    : row.outsideState === 'awaiting_release'
                      ? 'Paid outside · release'
                      : 'Paid outside · review'
              }
              variant={
                row.outsideState === 'paid'
                  ? 'success'
                  : row.outsideState === 'ambiguous' || row.outsideState === 'live_payment_conflict'
                    ? 'warning'
                    : 'info'
              }
            />
          </>
        )}
      </>
    ),
  },
  {
    key: 'due',
    header: 'Due',
    width: pixel(200),
    renderCell: (row) =>
      row.due ? (
        <>
          {row.due} {isOpen(row.status) && <DueText iso={row.dueIso} />}
        </>
      ) : (
        <Text type="supporting">Not set</Text>
      ),
  },
  {
    key: 'amount',
    header: 'Amount',
    width: pixel(140),
    align: 'end',
    renderCell: (row) => (
      <Text weight="semibold" hasTabularNumbers>
        {row.amount}
      </Text>
    ),
  },
  {
    key: 'status',
    header: 'Status',
    width: pixel(280),
    renderCell: (row) => {
      const s = row.badge;
      return <Badge label={s.label} variant={s.variant} />;
    },
  },
];


/** Paid, released, rejected and void bills are past caring when they were due. */
function isOpen(status: string): boolean {
  return !['paid', 'released', 'rejected', 'void'].includes(status);
}

export function rows(bills: Listed[]): BillRow[] {
  return bills.map((l) => ({
    id: l.bill.id,
    vendor: l.bill.vendor_name,
    invoice: l.bill.invoice_number,
    due: date(l.bill.due_date),
    dueIso: l.bill.due_date,
    amount: moneyIn(l.payable_cents, l.bill.currency),
    status: statusOf(l),
    badge: billStatus(statusOf(l), l),
    paidDate: date(l.bill.paid_on),
    sent: l.received_count && l.received_count > 1 ? `Sent ${l.received_count}×` : null,
    revised: l.pending_revision_amount_cents != null,
    disputed: !!l.disputed_cents,
    creditAvailable: !!l.vendor_has_unapplied_credit,
    poSuggested: !!l.has_po_suggestion,
    fundingState: l.funding_state ?? 'none',
    outsideState: l.outside_payment?.state ?? null,
  }));
}

/** Most bills a person can act on at once. */
export const SELECTION_CAP = 50;

/** Without `showVendor` (on a vendor's own page) the invoice number links to the bill.
 * Selection is opt-in: pass `selectedIds` and `onSelectedIdsChange`. */
export function BillsTable({ bills, showVendor = true, paidDate = false, selectedIds, onSelectedIdsChange }: {
  bills: Listed[];
  showVendor?: boolean;
  paidDate?: boolean;
  selectedIds?: ReadonlySet<string>;
  onSelectedIdsChange?: (next: Set<string>) => void;
}) {
  const columns = COLUMNS.filter(c => showVendor || c.key !== 'vendor').map(c => paidDate && c.key === 'due' ? {...c, key:'paidDate', header:'Paid', renderCell:(row:BillRow)=>row.paidDate} : c);
  const selectable = selectedIds !== undefined && onSelectedIdsChange !== undefined;
  const selection = useTableSelection<BillRow>({
    getIsItemSelected: (row) => selectedIds?.has(row.id) ?? false,
    onSelectItem: ({ item, isSelected }) => {
      if (!selectedIds || !onSelectedIdsChange) return;
      const next = new Set(selectedIds);
      if (isSelected) {
        if (next.size >= SELECTION_CAP) return;
        next.add(item.id);
      } else next.delete(item.id);
      onSelectedIdsChange(next);
    },
    onSelectAll: ({ isAllSelected }) => {
      if (!selectedIds || !onSelectedIdsChange) return;
      const next = new Set(selectedIds);
      // The plugin passes the new desired state, not the current one.
      if (isAllSelected) {
        for (const b of bills) {
          if (next.size >= SELECTION_CAP) break;
          next.add(b.bill.id);
        }
      } else {
        for (const b of bills) next.delete(b.bill.id);
      }
      onSelectedIdsChange(next);
    },
    getIsAllSelected: () => bills.length > 0 && bills.every((b) => selectedIds?.has(b.bill.id)),
    getIsIndeterminate: () => bills.some((b) => selectedIds?.has(b.bill.id)) && !bills.every((b) => selectedIds?.has(b.bill.id)),
    getRowLabel: (row) => `${row.vendor} invoice ${row.invoice}`,
  });
  return (
    <div className="payvy-table payvy-grid">
      <Table data={rows(bills)} columns={columns} idKey="id" hasHover {...(selectable ? { plugins: { selection } } : {})} />
    </div>
  );
}
