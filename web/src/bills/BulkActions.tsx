// Release or mark paid several selected bills: one preview and one
// single-use token per bill, one commit per bill, exactly as from a
// bill's own page. No batch command exists; this is N single calls.
import { useCompanyDateInput } from '../useCompanyDateInput';
import { useEffect, useMemo, useRef, useState, type ComponentProps } from 'react';
import { useNavigate } from 'react-router';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { CheckboxInput } from '@astryxdesign/core/CheckboxInput';
import { DateInput } from '@astryxdesign/core/DateInput';
import { Dialog, DialogHeader } from '@astryxdesign/core/Dialog';
import { HStack } from '@astryxdesign/core/HStack';
import { Link } from '@astryxdesign/core/Link';
import { Selector } from '@astryxdesign/core/Selector';
import { Spinner } from '@astryxdesign/core/Spinner';
import { Table, pixel, proportional, type TableColumn } from '@astryxdesign/core/Table';
import { Text } from '@astryxdesign/core/Text';
import { TextInput } from '@astryxdesign/core/TextInput';
import { useToast } from '@astryxdesign/core/Toast';
import { VStack } from '@astryxdesign/core/VStack';
import { ApiError, preview, run } from '../api/client';
import { date, money } from '../money';
import { useCan } from '../permissions';
import { billStatus } from '../status';
import { cardFunding } from '../cards/funding';
import { BillingLink, describeRelease, NO_PAYMENTS_TITLE, planRefusedPayments, type CardPlan, type OutsidePlan, type OutsideWarning, type Plan } from '../inbox/ReleaseDialog';
import { SELECTION_CAP, statusOf, type Listed } from './BillsTable';
import { RemittanceToggle } from '../notifications/RemittanceChoice';
import { ReleaseWarnings, type CreditWarning } from '../credits/ReleaseWarnings';
import { NachaBatchDialog } from '../nacha/NachaBatchDialog';

type ISODate = NonNullable<ComponentProps<typeof DateInput>['value']>;

/** Why this bill can't be released now, in a few words; null when it can. */
export function releaseBlock(l: Listed): string | null {
  if (l.pending_revision_amount_cents != null) return 'has a pending revision';
  const s = statusOf(l);
  if (s === 'awaiting_release') return null;
  if (s === 'ready_to_pay') return 'pays automatically';
  if (s === 'awaiting_approval') return 'needs approval';
  return `is ${billStatus(s).label.toLocaleLowerCase()}`;
}

/** Why this bill can't be marked paid now; null when it can. */
export function markPaidBlock(l: Listed): string | null {
  const s = statusOf(l);
  if (s === 'released' || s === 'ready_to_pay') return null;
  if (s === 'awaiting_release') return 'is not released yet';
  if (s === 'awaiting_approval') return 'needs approval';
  return `is ${billStatus(s).label.toLocaleLowerCase()}`;
}

const PLURAL: [RegExp, string][] = [[/^is /, 'are '], [/^has /, 'have '], [/^needs /, 'need '], [/^pays /, 'pay ']];

function blockSummary(blocks: (string | null)[]): string | null {
  const counts = new Map<string, number>();
  for (const b of blocks) if (b) counts.set(b, (counts.get(b) ?? 0) + 1);
  if (!counts.size) return null;
  return [...counts.entries()]
    .map(([why, n]) => `${n} ${n === 1 ? why : PLURAL.reduce((w, [from, to]) => w.replace(from, to), why)}`)
    .join(', ');
}

export function BulkBar({ bills, onClear, onDone }: { bills: Listed[]; onClear: () => void; onDone: () => void }) {
  const can = useCan();
  const navigate = useNavigate();
  const toast = useToast();
  const [open, setOpen] = useState<'release' | 'mark_paid' | 'nacha_batch' | null>(null);
  const [isNacha, setIsNacha] = useState(false);

  useEffect(() => {
    let live = true;
    run<{ connection?: { provider?: string } | null }>('bank.get', {})
      .then((r) => { if (live) setIsNacha(r.result.connection?.provider === 'nacha'); })
      .catch(() => {});
    return () => { live = false; };
  }, []);

  const total = bills.reduce((sum, l) => sum + l.payable_cents, 0);
  const releaseWhy = blockSummary(bills.map(releaseBlock));
  const markWhy = blockSummary(bills.map(markPaidBlock));
  const canRelease = can('bill.release');
  const canNacha = isNacha && can('nacha.batch_create');
  const canMarkPaid = can('bill.mark_paid');
  if (!bills.length) return null;
  return (
    <>
      <HStack gap={3} vAlign="center" wrap="wrap">
        <Text weight="semibold">{bills.length} selected · {money(total)}</Text>
        {bills.length >= SELECTION_CAP && <Text type="supporting">That is the most you can pick at once (50).</Text>}
        {canNacha && (
          <Button label="Export NACHA batch…" variant="primary" size="sm" isDisabled={!!releaseWhy} onClick={() => setOpen('nacha_batch')} />
        )}
        {canRelease && (
          <Button label="Release…" variant={canNacha ? 'secondary' : 'primary'} size="sm" isDisabled={!!releaseWhy} onClick={() => setOpen('release')} />
        )}
        {canMarkPaid && (
          <Button label="Mark paid…" variant="secondary" size="sm" isDisabled={!!markWhy} onClick={() => setOpen('mark_paid')} />
        )}
        <Button label="Clear selection" variant="ghost" size="sm" onClick={onClear} />
      </HStack>
      {(canRelease || canNacha) && releaseWhy && <Text type="supporting">Can't release: {releaseWhy}.</Text>}
      {canMarkPaid && markWhy && <Text type="supporting">Can't mark paid: {markWhy}.</Text>}
      {open === 'nacha_batch' && (
        <NachaBatchDialog
          billIds={bills.map((b) => b.bill.id)}
          vendorIds={bills.map((b) => b.bill.vendor_id)}
          onClose={() => setOpen(null)}
          onExported={(batchId, filename) => {
            toast({ body: `Exported and downloaded ${filename}` });
            setOpen(null);
            onDone();
            navigate(`/nacha-batches/${batchId}`);
          }}
        />
      )}
      {open === 'release' && (
        <BulkReleaseDialog bills={bills} onClose={() => setOpen(null)} onDone={() => { setOpen(null); onDone(); }} />
      )}
      {open === 'mark_paid' && (
        <BulkMarkPaidDialog bills={bills} onClose={() => setOpen(null)} onDone={() => { setOpen(null); onDone(); }} />
      )}
    </>
  );
}

interface Row {
  listed: Listed;
  phase: 'previewing' | 'ready' | 'refused' | 'committing' | 'done' | 'failed';
  token?: string;
  plan?: Plan | null;
  cardPlan?: CardPlan | null;
  outsidePlan?: OutsidePlan | null;
  outsideWarning?: OutsideWarning | null;
  warnings?: CreditWarning[];
  message?: string;
  /** Payvy can't send this one, but releasing to pay another way still works. */
  why?: CantSend;
}

type CantSend = 'no_plan' | 'no_payee' | 'ramp' | 'cards';

/** Why the bank payment was refused, when paying another way gets past it. */
function cantSend(e: unknown): CantSend | undefined {
  if (planRefusedPayments(e)) return 'no_plan';
  if (!(e instanceof ApiError) || e.code !== 'conflict') return undefined;
  if (e.message.includes('Ramp payments are not enabled')) return 'ramp';
  if (e.message.includes("scoped to this bill's purchase orders")) return 'cards';
  if (e.message.includes('payee')) return 'no_payee';
  return undefined;
}

const CANT_SEND: Record<CantSend, string> = {
  no_plan: 'Not on your plan',
  no_payee: 'No bank details for this vendor',
  ramp: "Ramp payments aren't set up",
  cards: 'Two cards could pay this bill',
};

function RowLine({ row, detail }: { row: Row; detail: string }) {
  const l = row.listed;
  return (
    <HStack gap={3} hAlign="between" vAlign="center">
      <VStack gap={0}>
        <Text>{l.bill.vendor_name} · {l.bill.invoice_number} · {money(l.payable_cents)}</Text>
        <Text type="supporting">{detail}</Text>
      </VStack>
      {row.phase === 'previewing' && <Spinner label="Checking" />}
      {row.phase === 'committing' && <Spinner label="Working" />}
    </HStack>
  );
}

function rowDetail(row: Row): string {
  switch (row.phase) {
    case 'previewing': return 'Checking what will happen…';
    case 'ready': return row.message ?? 'Ready';
    case 'refused': return row.why ? CANT_SEND[row.why] : `Won't be included: ${row.message ?? 'refused'}`;
    case 'committing': return 'Working…';
    case 'done': return row.message ?? 'Done';
    case 'failed': return `Failed: ${row.message ?? 'failed'}`;
  }
}

interface GroupPreview {
  token?: string;
  warnings?: CreditWarning[];
  error?: string;
  total?: number;
  /** The one bank the combined payment goes through, when several pay (#242). */
  bank?: string;
}

function VendorReleaseReview({ rows, members, onePayment, onChange, groupPreview, onLeave }: {
  rows: Row[];
  members: Row[];
  onePayment: boolean;
  groupPreview?: GroupPreview;
  onLeave: () => void;
  onChange: (one: boolean) => void;
}) {
  const firstRow = rows[0]!;
  const name = firstRow.listed.bill.vendor_name;
  const first = firstRow.plan;
  const shared = first && rows.every((r) => r.phase === 'ready' && r.plan?.to === first.to
    && r.plan.method === first.method && r.plan.destination === first.destination);
  const total = groupPreview?.total ?? members.reduce((sum, r) => sum + r.plan!.amount_cents, 0);
  return (
    <section className="payvy-release-vendor" aria-label={name}>
      <header>
        <h3>{name}</h3>
        {shared && <p>{firstRow.message}</p>}
      </header>
      <table aria-label={`Invoices for ${name}`}>
        <thead><tr><th scope="col">Invoice</th><th scope="col">Amount</th></tr></thead>
        <tbody>{rows.map((r) => (
          <tr key={r.listed.bill.id}>
            <td>
              {r.listed.bill.invoice_number}
              {!shared && <span className="payvy-release-detail" data-phase={r.phase}>{rowDetail(r)}</span>}
              {r.phase === 'ready' && r.cardPlan && r.cardPlan.funding !== 'per_bill' && (
                <span className="payvy-release-detail">{cardFunding.open.releaseNote(name)}</span>
              )}
              {r.phase === 'ready' && r.plan && (r.cardPlan || r.outsidePlan || r.outsideWarning) && (
                <span className="payvy-release-detail">Separate payment · {r.cardPlan ? 'Card on file' : 'Outside payment declaration'}</span>
              )}
            </td>
            <td>{money(r.plan?.amount_cents ?? r.listed.payable_cents)}</td>
          </tr>
        ))}</tbody>
      </table>
      {rows.some(r => r.phase === 'ready') && <ReleaseWarnings
        warnings={onePayment && groupPreview?.token ? groupPreview.warnings : rows.find(r => r.warnings?.length)?.warnings}
        bills={rows.filter(r => r.phase === 'ready').map(r => r.listed.bill)} onLeave={onLeave} />}
      {onePayment && members.length > 1 && groupPreview?.error && <Banner status="error" title={groupPreview.error} />}
      {members.length > 1 && (
        <div className="payvy-release-grouping">
          <span>Pay {members.length} invoices</span>
          <Selector
            label={`Payment for ${name}`} isLabelHidden
            value={onePayment ? 'one' : 'separate'}
            onChange={(v) => onChange(v === 'one')}
            options={[
              { value: 'one', label: `One payment of ${money(total)}${groupPreview?.bank ? ` through ${groupPreview.bank}` : ''}` },
              { value: 'separate', label: 'Separate payments' },
            ]}
          />
        </div>
      )}
    </section>
  );
}

function BulkReleaseDialog({ bills: picked, onClose, onDone }: { bills: Listed[]; onClose: () => void; onDone: () => void }) {
  // The bills as picked when the dialog opened: a re-render of the page
  // behind it must never restart the previews while releases are going out.
  const [bills] = useState(picked);
  const [rows, setRows] = useState<Row[]>(() => bills.map((listed) => ({ listed, phase: 'previewing' as const })));
  const [groupPreviews, setGroupPreviews] = useState<Record<string, GroupPreview>>({});
  const [payElsewhere, setPayElsewhere] = useState(false);
  const [sendRemittance, setSendRemittance] = useState(true);
  // Per vendor: pay its bank-ready bills as one payment (the default)
  // or separately, as before.
  const [together, setTogether] = useState<Record<string, boolean>>({});
  const [running, setRunning] = useState(false);
  const [finished, setFinished] = useState(false);
  const stopRef = useRef(false);
  const rowsRef = useRef(rows);
  rowsRef.current = rows;

  useEffect(() => {
    let active = true;
    stopRef.current = false;
    setGroupPreviews({});
    setRows(bills.map((listed) => ({ listed, phase: 'previewing' as const })));
    (async () => {
      const groups = new Map<string, string[]>();
      for (const listed of bills) {
        if (!active || stopRef.current) return;
        try {
          const p = await preview<{ payment_plan?: Plan; card_plan?: CardPlan; outside_declaration_plan?: OutsidePlan; outside_declaration_warning?: OutsideWarning; warnings?: CreditWarning[] }>(
            'bill.release',
            { bill_id: listed.bill.id, ...(payElsewhere ? { pay_elsewhere: true } : {}), send_remittance: sendRemittance },
          );
          if (!active) return;
          const plan = p.result.payment_plan ?? null;
          const cardPlan = p.result.card_plan ?? null;
          const outsidePlan = p.result.outside_declaration_plan ?? null;
          if (plan && !cardPlan && !outsidePlan && !p.result.outside_declaration_warning) {
            const vendorId = listed.bill.vendor_id;
            const ids = groups.get(vendorId) ?? [];
            ids.push(listed.bill.id);
            groups.set(vendorId, ids);
          }
          setRows((prev) => prev.map((r) => r.listed.bill.id === listed.bill.id ? {
            ...r, phase: 'ready', token: p.confirm_token,
            plan, cardPlan, outsidePlan, warnings: p.result.warnings,
            outsideWarning: p.result.outside_declaration_warning ?? null,
            message: describeRelease(plan, outsidePlan, cardPlan),
          } : r));
        } catch (e) {
          if (!active) return;
          setRows((prev) => prev.map((r) => r.listed.bill.id === listed.bill.id
            ? { ...r, phase: 'refused', message: e instanceof Error ? e.message : String(e), why: cantSend(e) } : r));
        }
      }
      for (const [vendor, ids] of groups) {
        if (!active) return;
        if (ids.length < 2) continue;
        let group: GroupPreview;
        try {
          const p = await preview<{ payment: Plan; warnings?: CreditWarning[]; pays_through?: { provider_name: string; account_name: string } | null; bank_choices?: unknown[] }>('bill.release_together', {
            bill_ids: ids as [string, string, ...string[]], send_remittance: sendRemittance,
          });
          const through = p.result.pays_through;
          group = {
            token: p.confirm_token, warnings: p.result.warnings, total: p.result.payment.amount_cents,
            bank: through && (p.result.bank_choices?.length ?? 0) > 1 ? `${through.provider_name} · ${through.account_name}` : undefined,
          };
        } catch (e) {
          group = { error: e instanceof Error ? e.message : String(e) };
        }
        if (active) setGroupPreviews(prev => ({ ...prev, [vendor]: group }));
      }
    })();
    return () => { active = false; };
  }, [bills, payElsewhere, sendRemittance]);

  const ready = rows.filter((r) => r.phase === 'ready');
  const bankTotal = ready.reduce((sum, r) => sum + (r.plan?.amount_cents ?? 0), 0);
  const payees = new Set(ready.map((r) => r.plan?.to).filter(Boolean)).size;
  const sendsNothing = ready.filter((r) => !r.plan).length;
  const previewing = rows.some((r) => r.phase === 'previewing');
  // Bills that can pay together: bank plan, no card plan, no outside
  // declaration in play, grouped by vendor.
  const vendors = useMemo(() => {
    const byVendor = new Map<string, Row[]>();
    for (const row of rows) {
      const id = row.listed.bill.vendor_id;
      const group = byVendor.get(id);
      if (group) group.push(row);
      else byVendor.set(id, [row]);
    }
    return byVendor;
  }, [rows]);
  const vendorGroups = new Map<string, Row[]>();
  let bankPayments = ready.length - sendsNothing;
  for (const [id, group] of vendors) {
    const members = group.filter((r) => r.phase === 'ready' && r.plan && !r.cardPlan && !r.outsidePlan && !r.outsideWarning);
    if (members.length < 2 || payElsewhere) continue;
    vendorGroups.set(id, members);
    if (together[id] !== false) bankPayments -= members.length - 1;
  }
  const needsGroupPreview = [...vendorGroups.keys()].some(id => together[id] !== false && !groupPreviews[id]?.token);
  const cant = rows.filter((r) => r.phase === 'refused' && r.why);
  const reasons = new Set(cant.map((r) => r.why));
  const noPayee = new Map(cant.filter((r) => r.why === 'no_payee').map((r) => [r.listed.bill.vendor_id, r.listed.bill.vendor_name]));
  const cantTitle = reasons.size > 1 ? "Payvy can't send some of these payments"
    : reasons.has('cards') ? 'Two cards could pay some of these bills'
    : reasons.has('no_plan') ? NO_PAYMENTS_TITLE
    : reasons.has('ramp') ? "Ramp payments aren't set up"
    : noPayee.size === 1 ? `No bank details in Payvy for ${[...noPayee.values()][0]}`
    : `No bank details in Payvy for ${noPayee.size} vendors`;

  async function commitGroup(members: Row[], token: string) {
    const ids = members.map((r) => r.listed.bill.id) as [string, string, ...string[]];
    const mark = (phase: Row['phase'], message?: string) =>
      setRows((prev) => prev.map((r) => ids.includes(r.listed.bill.id) ? { ...r, phase, message } : r));
    mark('committing');
    try {
      await run('bill.release_together', { bill_ids: ids, send_remittance: sendRemittance }, token);
      mark('done', 'Released as one payment');
    } catch (e) {
      // Never retry a failed group commit automatically: it can send money.
      mark('failed', e instanceof Error ? e.message : String(e));
    }
  }

  async function commitAll() {
    setRunning(true);
    const grouped = new Set<string>();
    if (!payElsewhere) {
      for (const [vendorId, members] of vendorGroups) {
        if (stopRef.current) break;
        if (together[vendorId] === false) continue;
        const live = members.filter((m) => rowsRef.current.find((r) => r.listed.bill.id === m.listed.bill.id)?.phase === 'ready');
        if (live.length < 2) continue;
        live.forEach((m) => grouped.add(m.listed.bill.id));
        await commitGroup(live, groupPreviews[vendorId]!.token!);
      }
    }
    for (const row of rowsRef.current) {
      if (stopRef.current) break;
      if (grouped.has(row.listed.bill.id)) continue;
      if (row.phase !== 'ready' || !row.token) continue;
      setRows((prev) => prev.map((r) => r.listed.bill.id === row.listed.bill.id ? { ...r, phase: 'committing' } : r));
      try {
        const res = await run<{card_plan?:CardPlan}>('bill.release', { bill_id: row.listed.bill.id, ...(payElsewhere ? { pay_elsewhere: true } : {}), send_remittance: sendRemittance }, row.token);
        const state = res.result.card_plan?.state;
        const message = state === 'unknown' ? 'Waiting for Mercury to confirm the limit' : state === 'failed' ? 'Card funding failed. A person must release the bill again.' : 'Released';
        setRows((prev) => prev.map((r) => r.listed.bill.id === row.listed.bill.id ? { ...r, phase: state === 'failed' ? 'failed' : 'done', message } : r));
      } catch (e) {
        // Never retry a failed commit automatically: a release can send money.
        setRows((prev) => prev.map((r) => r.listed.bill.id === row.listed.bill.id
          ? { ...r, phase: 'failed', message: e instanceof Error ? e.message : String(e) } : r));
      }
    }
    setRunning(false);
    setFinished(true);
  }

  function close() {
    if (running) {
      // Stop after the bill in flight; what is committed stays committed.
      stopRef.current = true;
      onDone();
      return;
    }
    if (finished) { onDone(); return; }
    onClose();
  }

  return (
    <Dialog isOpen onOpenChange={(open) => !open && close()} width={600} purpose="form">
      <DialogHeader title={`Release ${bills.length} ${bills.length === 1 ? 'bill' : 'bills'}`} onOpenChange={(open) => !open && close()} />
      <div className="payvy-release-body">
        {cant.length > 0 && !payElsewhere && (
          <VStack gap={2}>
            <Banner status="warning" title={cantTitle} description="To release them anyway, tick the box and pay another way." />
            <CheckboxInput label="Pay these another way" value={payElsewhere} onChange={setPayElsewhere} />
            <RemittanceToggle vendorIds={bills.map(b => b.bill.vendor_id)} value={sendRemittance} onChange={setSendRemittance} />
            {reasons.has('no_plan') && <BillingLink />}
            {[...noPayee.entries()].slice(0, 3).map(([id, name]) => (
              <Link key={id} href={`/vendors/${id}?tab=payment`}>Add bank details for {name}</Link>
            ))}
          </VStack>
        )}
        {payElsewhere && <Text type="supporting">Paying another way: nothing is sent through the bank for any of these.</Text>}
        {Array.from(vendors, ([id, group]) => (
          <VendorReleaseReview key={id} rows={group} members={running || finished ? [] : vendorGroups.get(id) ?? []}
            onePayment={together[id] !== false} groupPreview={groupPreviews[id]} onLeave={close}
            onChange={(one) => setTogether((prev) => ({ ...prev, [id]: one }))} />
        ))}
        {rows.some((r) => r.outsideWarning) && (
          <Banner status="warning" title="Unmatched outside-payment declaration" description="A selected bill's purchase order has an unmatched outside-payment declaration. Review it before sending money so the bill isn't paid twice." />
        )}
        {running && <Text type="supporting">Closing this dialog stops after the bill in flight. What was already committed stays committed.</Text>}
      </div>
      <footer className="payvy-release-footer">
        {!previewing && !running && !finished && ready.length > 0 && (
          <div className="payvy-release-total" aria-live="polite">
            <div>
              <strong>Bank total</strong>
              {bankPayments > 0 && <span>{bankPayments} {bankPayments === 1 ? 'payment' : 'payments'} to {payees} {payees === 1 ? 'payee' : 'payees'}</span>}
              {sendsNothing > 0 && <span>{sendsNothing} {sendsNothing === 1 ? 'bill releases' : 'bills release'} without a bank payment</span>}
            </div>
            <b>{money(bankTotal)}</b>
          </div>
        )}
        <HStack gap={2} hAlign="end">
          <Button label={finished ? 'Done' : 'Cancel'} variant="ghost" onClick={close} />
          {!finished && (
            <Button label={`Release ${ready.length} ${ready.length === 1 ? 'bill' : 'bills'}`} variant="primary" isDisabled={previewing || needsGroupPreview || running || ready.length === 0} clickAction={commitAll} />
          )}
        </HStack>
      </footer>
    </Dialog>
  );
}

type PaidRow = { id: string; vendor: string; invoice: string; amount: number; isTotal: boolean };

const PAID_COLUMNS: TableColumn<PaidRow>[] = [
  { key: 'vendor', header: 'Vendor', width: proportional(3), renderCell: (row) => <Text weight={row.isTotal ? 'semibold' : undefined}>{row.vendor}</Text> },
  { key: 'invoice', header: 'Invoice', width: proportional(2), renderCell: (row) => row.invoice },
  {
    key: 'amount', header: 'Amount', width: pixel(110), align: 'end',
    renderCell: (row) => <Text weight={row.isTotal ? 'semibold' : undefined} hasTabularNumbers>{money(row.amount)}</Text>,
  },
];

const METHODS = [
  { value: 'ach', label: 'ACH' }, { value: 'check', label: 'Check' }, { value: 'wire', label: 'Wire' },
  { value: 'card', label: 'Card' }, { value: 'other', label: 'Other' },
] as const;
type Method = (typeof METHODS)[number]['value'];

function BulkMarkPaidDialog({ bills: picked, onClose, onDone }: { bills: Listed[]; onClose: () => void; onDone: () => void }) {
  const [bills] = useState(picked);
  const { today, date: paidOn, setDate: setPaidOn } = useCompanyDateInput();
  const [method, setMethod] = useState<Method>('card');
  const [reference, setReference] = useState('');
  const [sendRemittance, setSendRemittance] = useState(true);
  const [stage, setStage] = useState<'form' | 'preview' | 'running' | 'finished'>('form');
  const [rows, setRows] = useState<Row[]>(() => bills.map((listed) => ({ listed, phase: 'previewing' as const })));
  const stopRef = useRef(false);
  const rowsRef = useRef(rows);
  rowsRef.current = rows;
  const input = useMemo(() => ({
    paid_on: paidOn,
    method,
    send_remittance: sendRemittance,
    ...(reference.trim() ? { reference: reference.trim() } : {}),
  }), [paidOn, method, reference, sendRemittance]);
  const ready = rows.filter((r) => r.phase === 'ready');
  const previewing = rows.some((r) => r.phase === 'previewing');
  const future = paidOn > today;
  const total = bills.reduce((sum, l) => sum + l.payable_cents, 0);
  const readyTotal = ready.reduce((sum, r) => sum + r.listed.payable_cents, 0);

  async function check() {
    setStage('preview');
    setRows(bills.map((listed) => ({ listed, phase: 'previewing' as const })));
    for (const listed of bills) {
      if (stopRef.current) return;
      try {
        const p = await preview<{ payable_cents: number }>('bill.mark_paid', { bill_id: listed.bill.id, ...input });
        setRows((prev) => prev.map((r) => r.listed.bill.id === listed.bill.id ? {
          ...r, listed: { ...listed, payable_cents: p.result.payable_cents }, phase: 'ready', token: p.confirm_token,
          message: `Paid ${date(paidOn)} by ${METHODS.find((m) => m.value === method)?.label ?? method}${reference.trim() ? ` · ref ${reference.trim()}` : ''}`,
        } : r));
      } catch (e) {
        setRows((prev) => prev.map((r) => r.listed.bill.id === listed.bill.id
          ? { ...r, phase: 'refused', message: e instanceof Error ? e.message : String(e) } : r));
      }
    }
  }

  async function commitAll() {
    setStage('running');
    for (const row of rowsRef.current) {
      if (stopRef.current) break;
      if (row.phase !== 'ready' || !row.token) continue;
      setRows((prev) => prev.map((r) => r.listed.bill.id === row.listed.bill.id ? { ...r, phase: 'committing' } : r));
      try {
        await run('bill.mark_paid', { bill_id: row.listed.bill.id, ...input }, row.token);
        setRows((prev) => prev.map((r) => r.listed.bill.id === row.listed.bill.id ? { ...r, phase: 'done', message: `Marked paid ${date(paidOn)}` } : r));
      } catch (e) {
        setRows((prev) => prev.map((r) => r.listed.bill.id === row.listed.bill.id
          ? { ...r, phase: 'failed', message: e instanceof Error ? e.message : String(e) } : r));
      }
    }
    setStage('finished');
  }

  function close() {
    if (stage === 'running') { stopRef.current = true; onDone(); return; }
    if (stage === 'finished') { onDone(); return; }
    onClose();
  }

  return (
    <Dialog isOpen onOpenChange={(open) => !open && close()} width={560} purpose="form">
      <DialogHeader title={`Mark ${bills.length} ${bills.length === 1 ? 'bill' : 'bills'} paid`} subtitle={stage === 'form' ? `One payment of ${money(total)}` : undefined} onOpenChange={(open) => !open && close()} />
      <VStack gap={4} padding={4}>
        {stage === 'form' && (
          <Table
            data={[
              ...bills.map((l) => ({ id: l.bill.id, vendor: l.bill.vendor_name, invoice: l.bill.invoice_number, amount: l.payable_cents, isTotal: false })),
              { id: 'total', vendor: 'Total', invoice: '', amount: total, isTotal: true },
            ]}
            columns={PAID_COLUMNS}
            idKey="id"
            density="compact"
            dividers="grid"
          />
        )}
        <DateInput label="Paid on" format="date" value={/^\d{4}-\d{2}-\d{2}$/.test(paidOn) ? (paidOn as ISODate) : undefined}
          max={today} onChange={(v) => setPaidOn(v ?? '')} isRequired isDisabled={stage !== 'form'} />
        {future && <Banner status="error" title="Paid on can't be in the future" />}
        <Selector label="Method" value={method} onChange={(v) => setMethod(v as Method)} options={[...METHODS]} isDisabled={stage !== 'form'} />
        <TextInput label="Reference (optional)" value={reference} onChange={setReference}
          placeholder="Check number, confirmation number" isDisabled={stage !== 'form'} />
        {stage === 'form' && (
          <Text type="supporting">Each bill gets this date, method and reference. This does not create one combined payment.</Text>
        )}
        {stage === 'form' && <RemittanceToggle vendorIds={bills.map(b => b.bill.vendor_id)} value={sendRemittance} onChange={setSendRemittance} />}
        {stage !== 'form' && (
          <VStack gap={2}>
            {rows.map((row) => <RowLine key={row.listed.bill.id} row={row} detail={rowDetail(row)} />)}
          </VStack>
        )}
        {stage === 'running' && <Text type="supporting">Closing this dialog stops after the bill in flight. What was already committed stays committed.</Text>}
        <HStack gap={2} hAlign="end">
          <Button label={stage === 'finished' ? 'Done' : 'Cancel'} variant="ghost" onClick={close} />
          {stage === 'form' && (
            <Button label="Continue" variant="primary" isDisabled={!paidOn || future} clickAction={check} />
          )}
          {stage === 'preview' && (
            <Button label={`Mark ${ready.length} paid · ${money(readyTotal)}`} variant="primary" isDisabled={previewing || ready.length === 0} clickAction={commitAll} />
          )}
        </HStack>
      </VStack>
    </Dialog>
  );
}
