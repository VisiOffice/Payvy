import { useParams } from 'react-router';
import { useCompanyDateInput } from '../useCompanyDateInput';
import { useCallback, useEffect, useState, type ComponentProps } from 'react';
import { Badge } from '@astryxdesign/core/Badge';
import { BreadcrumbItem, Breadcrumbs } from '@astryxdesign/core/Breadcrumbs';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { Card } from '@astryxdesign/core/Card';
import { Collapsible } from '@astryxdesign/core/Collapsible';
import { DateInput } from '@astryxdesign/core/DateInput';
import { Dialog, DialogHeader } from '@astryxdesign/core/Dialog';
import { EmptyState } from '@astryxdesign/core/EmptyState';
import { HStack } from '@astryxdesign/core/HStack';
import { Link } from '@astryxdesign/core/Link';
import { MetadataList, MetadataListItem } from '@astryxdesign/core/MetadataList';
import { Selector } from '@astryxdesign/core/Selector';
import { Spinner } from '@astryxdesign/core/Spinner';
import { Table, pixel, proportional, type TableColumn } from '@astryxdesign/core/Table';
import { Text } from '@astryxdesign/core/Text';
import { TextInput } from '@astryxdesign/core/TextInput';
import { useToast } from '@astryxdesign/core/Toast';
import { VStack } from '@astryxdesign/core/VStack';
import { run } from '../api/client';
import { Page } from '../Page';
import { cents as toCents, dollars, money } from '../money';
import { ReasonDialog } from '../inbox/ReasonDialog';
import { RemittanceChoice } from '../notifications/RemittanceChoice';
import { useSession } from '../session';
import { useCan } from '../permissions';
import {
  buildCustomFilterPayload,
  CustomDetailsCard,
  CustomFilterBar,
  CustomValuesEditor,
  draftsToPayload,
  type CustomFieldDef,
  type FieldKind,
  type ProjectedCustomField,
} from '../customFields/CustomFields';

export interface PoAmounts {
  authorized_cents: number;
  reserved_cents: number;
  consumed_cents: number;
  allowance_cents: number;
  available_cents: number;
  progress: string;
}

export interface OutsidePayment {
  id: string;
  po_id: string;
  vendor_id: string;
  amount_cents: number;
  method: 'card' | 'check' | 'ach' | 'wire' | 'cash' | 'other';
  paid_on: string;
  reference: string | null;
  note: string;
  invoice_number: string | null;
  declared_by: string;
  declared_by_source: boolean;
  declared_at: string;
  status: 'declared' | 'confirmed' | 'withdrawn';
  confirmed_by: string | null;
  confirmed_at: string | null;
  withdrawn_by: string | null;
  withdrawn_at: string | null;
  withdrawn_reason: string | null;
  bill_id: string | null;
}

export interface PurchaseOrder extends Record<string, unknown> {
  id: string;
  vendor_id: string;
  vendor_name: string;
  po_number: string;
  status: 'draft' | 'active' | 'suspended' | 'closed' | 'canceled';
  owner: string | null;
  activated_by: string | null;
  vendor_reference: string | null;
  site_id?: string | null;
  site_name?: string | null;
  service_address: string | null;
  period_start: string | null;
  period_end: string | null;
  final_period: boolean;
  metadata: Record<string, unknown>;
  custom?: Record<string, unknown>;
  custom_fields?: ProjectedCustomField[];
  missing_required_custom?: { key: string; label: string }[];
  other_metadata?: Record<string, unknown>;
  custom_unrecognised?: string[];
  amounts: PoAmounts;
  revision: { revision: number; authorized_cents: number; allowance_cents: number } | null;
  lines: { description: string; amount_cents: number }[];
  allocations: { id: string; bill_id: string | null; amount_cents: number; state: string; kind: string }[];
  outside_payments: OutsidePayment[];
  funding: {
    funded: boolean;
    state: 'funded' | 'held' | 'partial' | 'none';
    live_keys: string[];
    rows: FundingRow[];
  };
}

export interface FundingRow {
  id: string;
  event_key: string;
  status: 'full' | 'held' | 'partial';
  received_cents: number;
  due_cents: number | null;
  funded_on: string;
  method: string | null;
  reference: string | null;
  note: string | null;
  recorded_by: string;
  recorded_at: string;
  withdrawn_by: string | null;
  withdrawn_at: string | null;
  withdrawn_reason: string | null;
}

const OUTSIDE_STATUS_BADGE: Record<OutsidePayment['status'], { label: string; variant: 'info' | 'success' | 'neutral' }> = {
  declared: { label: 'Declared', variant: 'info' },
  confirmed: { label: 'Confirmed', variant: 'success' },
  withdrawn: { label: 'Withdrawn', variant: 'neutral' },
};

const OUTSIDE_METHOD_LABEL: Record<OutsidePayment['method'], string> = {
  card: 'Card',
  check: 'Check',
  ach: 'ACH',
  wire: 'Wire',
  cash: 'Cash',
  other: 'Other',
};

const STATUS_BADGE: Record<PurchaseOrder['status'], { label: string; variant: 'success' | 'neutral' | 'warning' }> = {
  draft: { label: 'Draft', variant: 'neutral' },
  active: { label: 'Active', variant: 'success' },
  suspended: { label: 'Suspended', variant: 'warning' },
  closed: { label: 'Closed', variant: 'neutral' },
  canceled: { label: 'Canceled', variant: 'warning' },
};

const columns: TableColumn<PurchaseOrder>[] = [
  { key: 'po_number', header: 'PO', width: proportional(1), renderCell: (r) => <Text weight="semibold">{r.po_number}</Text> },
  { key: 'vendor_name', header: 'Vendor', width: proportional(2), renderCell: (r) => <Link href={`/vendors/${r.vendor_id}`}>{r.vendor_name}</Link> },
  {
    key: 'status', header: 'Status', width: proportional(2),
    renderCell: (r) => (
      <HStack gap={2} vAlign="center">
        <Badge label={STATUS_BADGE[r.status].label} variant={STATUS_BADGE[r.status].variant} />
        {r.funding.state === 'funded' && <Badge label="Funded" variant="success" />}
        {r.funding.state === 'held' && <Badge label="Held" variant="info" />}
        {r.funding.state === 'partial' && <Badge label="Part funded" variant="warning" />}
        <Text type="supporting">{r.amounts.progress.replaceAll('_', ' ')}</Text>
      </HStack>
    ),
  },
  { key: 'authorized', header: 'Authorized', align: 'end', width: pixel(130), renderCell: (r) => money(r.amounts.authorized_cents) },
  { key: 'reserved', header: 'Reserved', align: 'end', width: pixel(130), renderCell: (r) => money(r.amounts.reserved_cents) },
  { key: 'consumed', header: 'Consumed', align: 'end', width: pixel(130), renderCell: (r) => money(r.amounts.consumed_cents) },
  {
    key: 'available', header: 'Available', align: 'end', width: pixel(130),
    // A closed or canceled PO takes no more bills; the server reports 0.
    renderCell: (r) => (r.status === 'closed' || r.status === 'canceled' ? <Text type="supporting">None</Text> : money(r.amounts.available_cents)),
  },
];

export function PurchaseOrders() {
  const { id } = useParams();
  const { me } = useSession();
  const can = useCan();
  if (!me.features.purchase_orders) {
    return (
      <Page title="Purchase orders">
        <Banner
          status="info"
          title="Purchase orders are turned off"
          description={can('po.configure')
            ? 'Turn them on in Settings > Purchase orders.'
            : 'An admin can turn them on in Settings > Purchase orders.'}
        />
        {can('po.configure') && <Link href="/settings/purchase-orders">Purchase order settings</Link>}
      </Page>
    );
  }
  return <PurchaseOrderList key={id ?? 'list'} detailId={id} />;
}

function PurchaseOrderList({ detailId }: { detailId?: string }) {
  const { me } = useSession();
  const can = useCan();
  const [pos, setPos] = useState<PurchaseOrder[] | null>(null);
  const [selected, setSelected] = useState<PurchaseOrder | null>(null);
  const [customDefs, setCustomDefs] = useState<CustomFieldDef[]>([]);
  const [q, setQ] = useState('');
  const [customFilters, setCustomFilters] = useState<Record<string, string[]>>({});
  const [promotingKey, setPromotingKey] = useState<string | null>(null);
  const [declRemit, setDeclRemit] = useState<Record<string, boolean>>({});
  const [error, setError] = useState<string | null>(null);
  const [creating, setCreating] = useState(false);
  const [ending, setEnding] = useState<'po.close' | 'po.cancel' | 'po.suspend' | null>(null);
  const [declaring, setDeclaring] = useState(false);
  const [withdrawing, setWithdrawing] = useState<OutsidePayment | null>(null);
  const [fundingOpen, setFundingOpen] = useState(false);
  const [withdrawingFunding, setWithdrawingFunding] = useState<FundingRow | null>(null);
  const [revise, setRevise] = useState('');
  const toast = useToast();

  const loadDefs = useCallback(() => {
    run<{ custom_fields: CustomFieldDef[] }>('custom_field.list', {
      include_retired: true,
      applies_to: 'purchase_order',
    })
      .then((r) => setCustomDefs(r.result.custom_fields))
      .catch(() => {});
  }, []);

  useEffect(loadDefs, [loadDefs]);

  const selectedListId = detailId ? undefined : selected?.id;
  const load = useCallback(() => {
    if (detailId) {
      run<PurchaseOrder>('po.get', { po_id: detailId })
        .then(r => { setSelected(r.result); setError(null); }, e => setError(e.message));
      return;
    }
    const customPayload = buildCustomFilterPayload(customFilters);
    run<{ purchase_orders: PurchaseOrder[] }>('po.list', {
      ...(q.trim() ? { q: q.trim() } : {}),
      ...(customPayload ? { custom: customPayload } : {}),
    })
      .then((r) => {
        setPos(r.result.purchase_orders);
        setError(null);
        if (selectedListId) {
          const fresh = r.result.purchase_orders.find((p) => p.id === selectedListId);
          if (fresh) setSelected(fresh);
        }
      })
      .catch((e) => setError(e.message));
  }, [detailId, selectedListId, q, customFilters]);
  useEffect(load, [load]);

  async function promoteSenderKey(key: string, sampleValue: unknown) {
    setPromotingKey(key);
    try {
      const kind: FieldKind =
        typeof sampleValue === 'boolean'
          ? 'boolean'
          : typeof sampleValue === 'string' && /^\d{4}-\d{2}-\d{2}$/.test(sampleValue.trim())
            ? 'date'
            : typeof sampleValue === 'string' && /^-?\d+(?:\.\d+)?$/.test(sampleValue.trim()) && sampleValue.trim().length < 8
              ? 'number'
              : 'text';
      const label = key
        .split('_')
        .filter(Boolean)
        .map((part, i) => (i === 0 ? part.charAt(0).toUpperCase() + part.slice(1) : part))
        .join(' ');
      await run('custom_field.define', {
        key,
        label,
        applies_to: ['purchase_order'],
        kind,
      });
      toast({ body: `Defined custom field "${label}"` });
      loadDefs();
      load();
    } catch (e) {
      toast({ body: e instanceof Error ? e.message : String(e), type: 'error' });
    } finally {
      setPromotingKey(null);
    }
  }

  async function act(name: 'po.activate' | 'po.reactivate', po: PurchaseOrder) {
    try {
      const r = await run<PurchaseOrder>(name, { po_id: po.id });
      setSelected(r.result);
      toast({ body: `${po.po_number} is active` });
      load();
    } catch (e) {
      toast({ body: e instanceof Error ? e.message : String(e), type: 'error' });
    }
  }

  async function doRevise(po: PurchaseOrder) {
    const amount = toCents(revise);
    if (amount === null) return;
    try {
      const r = await run<PurchaseOrder>('po.update', { po_id: po.id, authorized_cents: amount, reason: 'revised in the app' });
      setSelected(r.result);
      setRevise('');
      toast({ body: `${po.po_number} revised` });
      load();
    } catch (e) {
      toast({ body: e instanceof Error ? e.message : String(e), type: 'error' });
    }
  }

  const selectColumns: TableColumn<PurchaseOrder>[] = columns.map((c) =>
    c.key === 'po_number'
      ? { ...c, renderCell: (r: PurchaseOrder) => <Button label={r.po_number} variant="ghost" onClick={() => setSelected(r)} /> }
      : c,
  );

  return (
    <Page
      wide
      title={detailId ? selected?.po_number ?? 'Purchase order' : 'Purchase orders'}
      above={detailId ? <Breadcrumbs><BreadcrumbItem href="/purchase-orders">Purchase orders</BreadcrumbItem><BreadcrumbItem isCurrent>{selected?.po_number ?? 'Purchase order'}</BreadcrumbItem></Breadcrumbs> : undefined}
      description={detailId ? undefined : "What each vendor is authorized to bill, what's reserved and consumed against it, and what's left."}
      actions={pos && <Button label="New purchase order" variant="primary" onClick={() => setCreating(true)} />}
    >
      {error && <Banner status="error" title="Couldn't load purchase orders" description={error} />}
      {!detailId && (customDefs.length > 0 || q || Object.keys(customFilters).length > 0 || (pos && pos.length > 0)) && (
        <CustomFilterBar
          defs={customDefs}
          q={q}
          onQChange={setQ}
          searchPlaceholder="Search PO number, vendor, or details…"
          active={customFilters}
          onChange={setCustomFilters}
        />
      )}
      {!(detailId ? selected : pos) && !error && <Spinner label="Loading purchase orders" />}
      {pos && pos.length === 0 && (
        <EmptyState
          title={q || Object.keys(customFilters).length > 0 ? 'No matching purchase orders' : 'No purchase orders yet'}
          description={
            q || Object.keys(customFilters).length > 0
              ? 'Try clearing or changing the search and filters.'
              : 'Create one for a vendor, have a person activate it, and bills can be reserved against it as they arrive.'
          }
        />
      )}
      {pos && pos.length > 0 && (
        <div className="payvy-table payvy-grid"><Table columns={selectColumns} data={pos} idKey="id" hasHover /></div>
      )}

      {selected && (
        <VStack gap={3} padding={4}>
          <HStack gap={2} vAlign="center" wrap="wrap">
            {!detailId && <Text size="lg" weight="semibold">{selected.po_number}</Text>}
            <Badge label={STATUS_BADGE[selected.status].label} variant={STATUS_BADGE[selected.status].variant} />
            <Text type="supporting">
              {selected.vendor_name}
              {selected.owner ? ` · owner ${selected.owner}` : ' · no owner'}
              {selected.revision ? ` · revision ${selected.revision.revision}` : ''}
            </Text>
          </HStack>
          <Text>
            Authorized {money(selected.amounts.authorized_cents)} · Reserved {money(selected.amounts.reserved_cents)} ·
            Consumed {money(selected.amounts.consumed_cents)} ·{' '}
            {selected.status === 'closed' || selected.status === 'canceled'
              ? `Nothing available (${STATUS_BADGE[selected.status].label.toLowerCase()})`
              : `Available ${money(selected.amounts.available_cents)}`}
            {selected.amounts.allowance_cents > 0 && ` (includes ${money(selected.amounts.allowance_cents)} overage allowance)`}
          </Text>
          {selected.site_id && <Link href={`/vendors/${selected.vendor_id}/sites/${selected.site_id}`}>{selected.site_name ?? 'Site'}</Link>}
          {(selected.vendor_reference || selected.service_address || selected.period_start || selected.final_period) && (
            <Text type="supporting">
              {selected.final_period ? 'Final period' : 'Period'}
              {selected.period_start || selected.period_end
                ? ` ${selected.period_start ?? '…'} – ${selected.period_end ?? '…'}`
                : ''}
              {selected.vendor_reference ? ` · contract ${selected.vendor_reference}` : ''}
              {selected.service_address ? ` · ${selected.service_address}` : ''}
            </Text>
          )}
          <CustomDetailsCard
            entity="purchase_order"
            headingLevel={3}
            fields={selected.custom_fields ?? []}
            defs={customDefs}
            canEdit={can('po.update') && selected.status !== 'closed' && selected.status !== 'canceled'}
            onSave={async (custom) => {
              const r = await run<PurchaseOrder>('po.set_custom', { po_id: selected.id, custom });
              setSelected(r.result);
              toast({ body: 'Details saved' });
              load();
            }}
          />
          {selected.other_metadata && Object.keys(selected.other_metadata).length > 0 && (
            <Collapsible
              defaultIsOpen={false}
              trigger={
                <Text weight="semibold">
                  Other data from the sender ({Object.keys(selected.other_metadata).length})
                </Text>
              }
            >
              <Card>
                <MetadataList>
                  {Object.entries(selected.other_metadata).map(([k, v]) => (
                    <MetadataListItem key={k} label={k}>
                      <HStack gap={2} hAlign="between" vAlign="center" wrap="wrap">
                        <Text>{typeof v === 'string' || typeof v === 'number' || typeof v === 'boolean' ? String(v) : JSON.stringify(v)}</Text>
                        {can('custom_field.define') && /^[a-z0-9_]{1,40}$/.test(k) && (
                          <Button
                            label={promotingKey === k ? 'Defining…' : 'Make this a field'}
                            variant="secondary"
                            size="sm"
                            isDisabled={promotingKey !== null}
                            onClick={() => void promoteSenderKey(k, v)}
                          />
                        )}
                      </HStack>
                    </MetadataListItem>
                  ))}
                </MetadataList>
              </Card>
            </Collapsible>
          )}
          {selected.lines.length > 0 && (
            <VStack gap={1}>
              {selected.lines.map((l, i) => (
                <HStack key={i} hAlign="between" gap={3}>
                  <Text>{l.description}</Text>
                  <Text hasTabularNumbers>{money(l.amount_cents)}</Text>
                </HStack>
              ))}
            </VStack>
          )}
          {selected.allocations.length > 0 && (
            <VStack gap={1}>
              <Text weight="semibold">Allocations</Text>
              {selected.allocations.map((a) => (
                <Text key={a.id} type="supporting">
                  {money(a.amount_cents)} · {a.state}
                  {a.kind === 'opening_consumption' ? ' · opening consumption from import' : ''}
                </Text>
              ))}
            </VStack>
          )}
          <HStack gap={2} wrap="wrap">
            {selected.status === 'draft' && (
              <Button label="Activate" variant="primary" clickAction={() => act('po.activate', selected)} />
            )}
            {selected.status === 'active' && (
              <Button label="Suspend…" variant="ghost" onClick={() => setEnding('po.suspend')} />
            )}
            {selected.status === 'suspended' && (
              <Button label="Reactivate" variant="primary" clickAction={() => act('po.reactivate', selected)} />
            )}
            {(selected.status === 'draft' || selected.status === 'active' || selected.status === 'suspended') && (
              <>
                <Button label="Close…" variant="ghost" onClick={() => setEnding('po.close')} />
                <Button label="Cancel…" variant="ghost" onClick={() => setEnding('po.cancel')} />
              </>
            )}
          </HStack>
          {selected.status !== 'closed' && selected.status !== 'canceled' && (
            <HStack gap={2} vAlign="end">
              <TextInput label="Revise authorized amount ($)" value={revise} onChange={setRevise} placeholder={dollars(selected.amounts.authorized_cents)} />
              <Button label="Revise" variant="secondary" onClick={() => doRevise(selected)} />
            </HStack>
          )}
          <VStack gap={2}>
            <HStack gap={2} hAlign="between" vAlign="center" wrap="wrap">
              <Text weight="semibold">Paid outside Payvy</Text>
              {(selected.status === 'active' || selected.status === 'suspended') && can('po.declare_paid') && (
                <Button
                  label="Record a payment made outside Payvy…"
                  variant="secondary"
                  size="sm"
                  onClick={() => setDeclaring(true)}
                />
              )}
            </HStack>
            {selected.outside_payments.length === 0 ? (
              <Text type="supporting">No outside payments declared on this PO.</Text>
            ) : (
              <VStack gap={2}>
                {selected.outside_payments.map((d) => (
                  <VStack key={d.id} gap={1} padding={3}>
                    <HStack gap={2} vAlign="center" hAlign="between" wrap="wrap">
                      <HStack gap={2} vAlign="center" wrap="wrap">
                        <Text weight="semibold" hasTabularNumbers>{money(d.amount_cents)}</Text>
                        <Text>{OUTSIDE_METHOD_LABEL[d.method] ?? d.method}</Text>
                        <Text type="supporting">{d.paid_on}</Text>
                        <Badge
                          label={d.bill_id ? 'Paid' : OUTSIDE_STATUS_BADGE[d.status].label}
                          variant={d.bill_id ? 'success' : OUTSIDE_STATUS_BADGE[d.status].variant}
                        />
                      </HStack>
                      <HStack gap={2}>
                        {d.status === 'declared' && can('po.confirm_paid') && d.declared_by !== me.person.actor && (
                          <HStack gap={2} vAlign="center">
                          <RemittanceChoice vendorId={selected.vendor_id} value={declRemit[d.id] ?? true} onChange={(v) => setDeclRemit(m => ({ ...m, [d.id]: v }))} />
                          <Button
                            label="Confirm"
                            variant="primary"
                            size="sm"
                            clickAction={async () => {
                              try {
                                const r = await run<{ purchase_order: PurchaseOrder }>('po.confirm_paid', { declaration_id: d.id, send_remittance: declRemit[d.id] ?? true });
                                setSelected(r.result.purchase_order);
                                toast({ body: 'Outside payment confirmed' });
                                load();
                              } catch (e) {
                                toast({ body: e instanceof Error ? e.message : String(e), type: 'error' });
                              }
                            }}
                          />
                          </HStack>
                        )}
                        {d.status !== 'withdrawn' && !d.bill_id && can('po.withdraw_paid') && (
                          <Button
                            label="Withdraw…"
                            variant="ghost"
                            size="sm"
                            onClick={() => setWithdrawing(d)}
                          />
                        )}
                      </HStack>
                    </HStack>
                    <Text type="supporting">
                      Declared by {d.declared_by}
                      {d.reference ? ` · ref ${d.reference}` : ''}
                      {d.invoice_number ? ` · invoice ${d.invoice_number}` : ''}
                      {d.confirmed_by ? ` · confirmed by ${d.confirmed_by}` : ''}
                      {d.withdrawn_by ? ` · withdrawn by ${d.withdrawn_by} (${d.withdrawn_reason ?? ''})` : ''}
                    </Text>
                    <Text>{d.note}</Text>
                    {d.bill_id && (
                      <Text type="supporting">
                        Settled bill <Link href={`/bills/${d.bill_id}`}>{d.bill_id.slice(0, 8)}</Link>
                      </Text>
                    )}
                  </VStack>
                ))}
              </VStack>
            )}
          </VStack>
        </VStack>
      )}

      {selected && (
        <Card>
          <VStack gap={3}>
            <HStack gap={2} hAlign="between" vAlign="center" wrap="wrap">
              <Text weight="semibold">Customer funding</Text>
              <HStack gap={2} vAlign="center">
                <Badge
                  label={
                    selected.funding.state === 'funded'
                      ? 'Funded'
                      : selected.funding.state === 'held'
                        ? 'Held'
                        : selected.funding.state === 'partial'
                          ? 'Part funded'
                          : 'Not funded'
                  }
                  variant={
                    selected.funding.state === 'funded'
                      ? 'success'
                      : selected.funding.state === 'held'
                        ? 'info'
                        : selected.funding.state === 'partial'
                          ? 'warning'
                          : 'neutral'
                  }
                />
                {selected.status !== 'canceled' && can('po.declare_funded') && (
                  <Button label="Record customer payment…" variant="secondary" size="sm" onClick={() => setFundingOpen(true)} />
                )}
              </HStack>
            </HStack>
            <Text type="supporting">
              The customer has paid for what this PO covers, recorded by the system that sent it or a person. Amounts are the customer's; they aren't compared with this PO. A report, not verified payment.
            </Text>
            {selected.funding.rows.length === 0 ? (
              <Text type="supporting">No customer funding recorded on this PO.</Text>
            ) : (
              <VStack gap={2}>
                {selected.funding.rows.map((r) => (
                  <VStack key={r.id} gap={1} padding={3}>
                    <HStack gap={2} vAlign="center" hAlign="between" wrap="wrap">
                      <HStack gap={2} vAlign="center" wrap="wrap">
                        <Text weight="semibold" hasTabularNumbers>{money(r.received_cents)}</Text>
                        {r.due_cents != null && <Text type="supporting">of {money(r.due_cents)} due</Text>}
                        <Text>{r.funded_on}</Text>
                        <Badge
                          label={
                            r.withdrawn_at
                              ? 'Withdrawn'
                              : r.status === 'full'
                                ? 'Paid in full'
                                : r.status === 'held'
                                  ? 'Held'
                                  : 'Part paid'
                          }
                          variant={
                            r.withdrawn_at
                              ? 'neutral'
                              : r.status === 'full'
                                ? 'success'
                                : r.status === 'held'
                                  ? 'info'
                                  : 'warning'
                          }
                        />
                      </HStack>
                      {!r.withdrawn_at && can('po.withdraw_funded') && (
                        <Button label="Withdraw…" variant="ghost" size="sm" onClick={() => setWithdrawingFunding(r)} />
                      )}
                    </HStack>
                    <Text type="supporting">
                      {r.event_key}
                      {r.method ? ` · ${r.method}` : ''}
                      {r.reference ? ` · ref ${r.reference}` : ''}
                      {` · recorded by ${r.recorded_by}`}
                      {r.withdrawn_by ? ` · withdrawn by ${r.withdrawn_by} (${r.withdrawn_reason ?? ''})` : ''}
                    </Text>
                    {r.note && <Text>{r.note}</Text>}
                  </VStack>
                ))}
              </VStack>
            )}
          </VStack>
        </Card>
      )}

      {fundingOpen && selected && (
        <RecordFundingDialog
          po={selected}
          onClose={() => setFundingOpen(false)}
          onSaved={(po) => {
            setFundingOpen(false);
            setSelected(po);
            toast({ body: `Recorded customer payment on ${po.po_number}` });
            load();
          }}
        />
      )}
      {withdrawingFunding && selected && (
        <ReasonDialog
          title={`Withdraw customer payment ${withdrawingFunding.event_key} on ${selected.po_number}`}
          subtitle="Bills waiting on this funding go back to waiting. For a per-bill card not yet charged, its room is lowered and the bill waits for a person. A bank payment or charge already made is not reversed."
          actionLabel="Withdraw"
          isRequired
          onClose={() => setWithdrawingFunding(null)}
          onSubmit={async (reason) => {
            const r = await run<{ purchase_order: PurchaseOrder }>('po.withdraw_funded', {
              po_id: selected.id,
              event_key: withdrawingFunding.event_key,
              reason,
            });
            setSelected(r.result.purchase_order);
            setWithdrawingFunding(null);
            toast({ body: 'Customer funding withdrawn' });
            load();
          }}
        />
      )}
      {creating && (
        <CreatePoDialog
          onClose={() => setCreating(false)}
          onSaved={(po) => {
            setCreating(false);
            setSelected(po);
            load();
          }}
        />
      )}
      {declaring && selected && (
        <DeclarePaidDialog
          po={selected}
          onClose={() => setDeclaring(false)}
          onSaved={(po) => {
            setDeclaring(false);
            setSelected(po);
            toast({ body: `Recorded outside payment on ${po.po_number}` });
            load();
          }}
        />
      )}
      {withdrawing && selected && (
        <ReasonDialog
          title={`Withdraw ${money(withdrawing.amount_cents)} declaration on ${selected.po_number}`}
          actionLabel="Withdraw"
          isRequired
          onClose={() => setWithdrawing(null)}
          onSubmit={async (reason) => {
            const r = await run<{ purchase_order: PurchaseOrder }>('po.withdraw_paid', {
              declaration_id: withdrawing.id,
              reason,
            });
            setSelected(r.result.purchase_order);
            setWithdrawing(null);
            toast({ body: 'Declaration withdrawn' });
            load();
          }}
        />
      )}
      {ending && selected && (
        <ReasonDialog
          title={`${ending === 'po.close' ? 'Close' : ending === 'po.suspend' ? 'Suspend' : 'Cancel'} ${selected.po_number}`}
          actionLabel={ending === 'po.close' ? 'Close' : ending === 'po.suspend' ? 'Suspend' : 'Cancel'}
          isRequired
          onClose={() => setEnding(null)}
          onSubmit={async (reason) => {
            const r = await run<PurchaseOrder>(ending, { po_id: selected.id, reason });
            setSelected(r.result);
            setEnding(null);
            load();
          }}
        />
      )}
    </Page>
  );
}

function CreatePoDialog({ onClose, onSaved }: { onClose: () => void; onSaved: (po: PurchaseOrder) => void }) {
  const [vendors, setVendors] = useState<{ id: string; name: string }[]>([]);
  const [vendorId, setVendorId] = useState('');
  const [number, setNumber] = useState('');
  const [owner, setOwner] = useState('');
  const [amount, setAmount] = useState('');
  const [customDefs, setCustomDefs] = useState<CustomFieldDef[]>([]);
  const [customDrafts, setCustomDrafts] = useState<Record<string, string>>({});
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  useEffect(() => {
    run<{ vendors: { id: string; name: string }[] }>('vendor.list', {})
      .then((r) => {
        setVendors(r.result.vendors);
        if (r.result.vendors[0]) setVendorId(r.result.vendors[0].id);
      })
      .catch(() => {});
    run<{ custom_fields: CustomFieldDef[] }>('custom_field.list', { applies_to: 'purchase_order' })
      .then((r) => setCustomDefs(r.result.custom_fields))
      .catch(() => {});
  }, []);

  const cents = amount.trim() === '' ? null : toCents(amount);
  async function save() {
    if (!vendorId || !number.trim() || cents === null) return;
    setBusy(true);
    setError(null);
    try {
      const customPayload = draftsToPayload(customDefs, customDrafts, false);
      const r = await run<PurchaseOrder>('po.create', {
        vendor_id: vendorId,
        po_number: number.trim(),
        ...(owner.trim() ? { owner: owner.trim() } : {}),
        authorized_cents: cents,
        ...(Object.keys(customPayload).length > 0 ? { custom: customPayload } : {}),
      });
      onSaved(r.result);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
      setBusy(false);
    }
  }

  return (
    <Dialog isOpen onOpenChange={(o) => !o && !busy && onClose()} width={480} purpose="form">
      <DialogHeader title="New purchase order" onOpenChange={(o) => !o && !busy && onClose()} />
      <VStack gap={4} padding={4}>
        <Text type="supporting">
          It starts as a draft. A person activates it before any bill can be reserved against it.
        </Text>
        <Selector
          label="Vendor"
          value={vendorId}
          onChange={setVendorId}
          options={vendors.map((v) => ({ value: v.id, label: v.name }))}
        />
        <TextInput label="PO number" value={number} onChange={setNumber} isRequired isDisabled={busy} />
        <TextInput label="Owner" value={owner} onChange={setOwner} placeholder="Who is responsible for this PO" isDisabled={busy} />
        <TextInput label="Authorized amount ($)" value={amount} onChange={setAmount} isRequired isDisabled={busy} />
        {customDefs.length > 0 && (
          <CustomValuesEditor
            defs={customDefs}
            entity="purchase_order"
            values={customDrafts}
            onChange={setCustomDrafts}
            disabled={busy}
          />
        )}
        {error && <Banner status="error" title="Couldn't create it" description={error} />}
        <HStack gap={2}>
          <Button label="Create draft" variant="primary" onClick={save} isDisabled={busy || !vendorId || !number.trim() || cents === null} />
          <Button label="Cancel" variant="ghost" onClick={onClose} isDisabled={busy} />
        </HStack>
      </VStack>
    </Dialog>
  );
}

type ISODate = NonNullable<ComponentProps<typeof DateInput>['value']>;

function DeclarePaidDialog({
  po,
  onClose,
  onSaved,
}: {
  po: PurchaseOrder;
  onClose: () => void;
  onSaved: (po: PurchaseOrder) => void;
}) {
  const [amount, setAmount] = useState('');
  const [method, setMethod] = useState<OutsidePayment['method']>('card');
  const { today, date: paidOn, setDate: setPaidOn } = useCompanyDateInput();
  const [reference, setReference] = useState('');
  const [invoiceNumber, setInvoiceNumber] = useState('');
  const [note, setNote] = useState('');
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  const cents = amount.trim() === '' ? null : toCents(amount);

  async function save() {
    if (cents === null || !paidOn.trim() || !note.trim()) return;
    setBusy(true);
    setError(null);
    try {
      const r = await run<{ purchase_order: PurchaseOrder }>('po.declare_paid', {
        po_id: po.id,
        amount_cents: cents,
        method,
        paid_on: paidOn.trim(),
        note: note.trim(),
        ...(reference.trim() ? { reference: reference.trim() } : {}),
        ...(invoiceNumber.trim() ? { invoice_number: invoiceNumber.trim() } : {}),
      });
      onSaved(r.result.purchase_order);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
      setBusy(false);
    }
  }

  return (
    <Dialog isOpen onOpenChange={(o) => !o && !busy && onClose()} width={480} purpose="form">
      <DialogHeader
        title={`Record payment made outside Payvy`}
        subtitle={`${po.po_number} · ${po.vendor_name}`}
        onOpenChange={(o) => !o && !busy && onClose()}
      />
      <VStack gap={4} padding={4}>
        <Text type="supporting">
          This blocks Payvy from paying matching bills on this PO. Someone else confirms it before the bill is marked paid.
        </Text>
        <TextInput label="Amount ($)" value={amount} onChange={setAmount} isRequired isDisabled={busy} />
        <Selector
          label="Method"
          value={method}
          onChange={(v) => setMethod(v as OutsidePayment['method'])}
          options={[
            { value: 'card', label: 'Card' },
            { value: 'check', label: 'Check' },
            { value: 'ach', label: 'ACH' },
            { value: 'wire', label: 'Wire' },
            { value: 'cash', label: 'Cash' },
            { value: 'other', label: 'Other' },
          ]}
        />
        <DateInput
          label="Paid on"
          format="date"
          value={/^\d{4}-\d{2}-\d{2}$/.test(paidOn) ? (paidOn as ISODate) : undefined}
          max={today}
          onChange={(v) => setPaidOn(v ?? '')}
          isRequired
          isDisabled={busy}
        />
        <TextInput
          label="Reference (optional)"
          value={reference}
          onChange={setReference}
          placeholder="Check number, auth code, or bank trace (max 64 chars; never a card or account number)"
          isDisabled={busy}
        />
        <TextInput
          label="Invoice number (optional)"
          value={invoiceNumber}
          onChange={setInvoiceNumber}
          placeholder="Vendor invoice number, if known"
          isDisabled={busy}
        />
        <TextInput
          label="Note"
          value={note}
          onChange={setNote}
          placeholder="What it paid for and who agreed to it"
          isRequired
          isDisabled={busy}
        />
        {error && <Banner status="error" title="Couldn't record declaration" description={error} />}
        <HStack gap={2}>
          <Button
            label="Record payment"
            variant="primary"
            onClick={save}
            isDisabled={busy || cents === null || !paidOn.trim() || !note.trim()}
          />
          <Button label="Cancel" variant="ghost" onClick={onClose} isDisabled={busy} />
        </HStack>
      </VStack>
    </Dialog>
  );
}

function RecordFundingDialog({
  po,
  onClose,
  onSaved,
}: {
  po: PurchaseOrder;
  onClose: () => void;
  onSaved: (po: PurchaseOrder) => void;
}) {
  const [eventKey, setEventKey] = useState('');
  const [status, setStatus] = useState<'full' | 'held' | 'partial'>('full');
  const [received, setReceived] = useState('');
  const [due, setDue] = useState('');
  const { today, date: fundedOn, setDate: setFundedOn } = useCompanyDateInput();
  const [method, setMethod] = useState('');
  const [reference, setReference] = useState('');
  const [note, setNote] = useState('');
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  const receivedCents = received.trim() === '' ? null : toCents(received);
  const dueCents = due.trim() === '' ? null : toCents(due);

  async function save() {
    if (!eventKey.trim() || receivedCents === null || !fundedOn.trim()) return;
    setBusy(true);
    setError(null);
    try {
      const r = await run<{ purchase_order: PurchaseOrder }>('po.declare_funded', {
        po_id: po.id,
        event_key: eventKey.trim(),
        status,
        received_cents: receivedCents,
        ...(dueCents !== null ? { due_cents: dueCents } : {}),
        funded_on: fundedOn.trim(),
        ...(method ? { method } : {}),
        ...(reference.trim() ? { reference: reference.trim() } : {}),
        ...(note.trim() ? { note: note.trim() } : {}),
      });
      onSaved(r.result.purchase_order);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
      setBusy(false);
    }
  }

  return (
    <Dialog isOpen onOpenChange={(o) => !o && !busy && onClose()} width={480} purpose="form">
      <DialogHeader
        title="Record customer payment"
        subtitle={`${po.po_number} · ${po.vendor_name}`}
        onOpenChange={(o) => !o && !busy && onClose()}
      />
      <VStack gap={4} padding={4}>
        <Text type="supporting">
          The customer has paid for what this PO covers. The amounts are the customer's and aren't compared with this PO. A report, not verified payment.
        </Text>
        <TextInput label="Payment id (event key)" value={eventKey} onChange={setEventKey} placeholder="The paying system's id for this payment" isRequired isDisabled={busy} />
        <Selector
          label="Funding level"
          value={status}
          onChange={(v) => setStatus(v as 'full' | 'held' | 'partial')}
          options={[
            { value: 'full', label: 'Paid in full', description: 'Customer funds are settled.' },
            { value: 'held', label: 'Held', description: 'Secured (card hold, pending ACH, escrow) but not yet settled.' },
            { value: 'partial', label: 'Part paid', description: 'Customer paid in part.' },
          ]}
        />
        <TextInput label="Received ($)" value={received} onChange={setReceived} isRequired isDisabled={busy} />
        <TextInput label="Due ($) (optional)" value={due} onChange={setDue} isDisabled={busy} />
        <DateInput
          label="Funded on"
          format="date"
          value={/^\d{4}-\d{2}-\d{2}$/.test(fundedOn) ? (fundedOn as ISODate) : undefined}
          max={today}
          onChange={(v) => setFundedOn(v ?? '')}
          isRequired
          isDisabled={busy}
        />
        <Selector
          label="Method (optional)"
          value={method}
          onChange={setMethod}
          options={[
            { value: '', label: 'Not recorded' },
            { value: 'card', label: 'Card' },
            { value: 'check', label: 'Check' },
            { value: 'ach', label: 'ACH' },
            { value: 'wire', label: 'Wire' },
            { value: 'cash', label: 'Cash' },
            { value: 'other', label: 'Other' },
          ]}
        />
        <TextInput
          label="Reference (optional)"
          value={reference}
          onChange={setReference}
          placeholder="Check number, auth code, or bank trace (max 64 chars; never a card or account number)"
          isDisabled={busy}
        />
        <TextInput label="Note (optional)" value={note} onChange={setNote} isDisabled={busy} />
        {error && <Banner status="error" title="Couldn't record it" description={error} />}
        <HStack gap={2}>
          <Button label="Record payment" variant="primary" onClick={save} isDisabled={busy || !eventKey.trim() || receivedCents === null || !fundedOn.trim()} />
          <Button label="Cancel" variant="ghost" onClick={onClose} isDisabled={busy} />
        </HStack>
      </VStack>
    </Dialog>
  );
}
