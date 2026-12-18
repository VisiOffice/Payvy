import { RecordCredit, type CreditVendor } from '../credits/RecordCredit';
import { usePageAction } from '../usePageAction';
import { Allowed, useCan } from '../permissions';
import { useEffect, useState } from 'react';
import { Badge } from '@astryxdesign/core/Badge';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { EmptyState } from '@astryxdesign/core/EmptyState';
import { HStack } from '@astryxdesign/core/HStack';
import { Link } from '@astryxdesign/core/Link';
import { Spinner } from '@astryxdesign/core/Spinner';
import { Table, pixel, proportional, type TableColumn } from '@astryxdesign/core/Table';
import { Text } from '@astryxdesign/core/Text';
import { useNavigate } from 'react-router';
import { Page } from '../Page';
import { VendorDialog } from './VendorDialog';
import { run } from '../api/client';
import { money } from '../money';
import {
  buildCustomFilterPayload,
  CustomFilterBar,
  type CustomFieldDef,
} from '../customFields/CustomFields';

/** A row of vendor.list. */
export interface VendorSummary extends Record<string, unknown> {
  id: string;
  name: string;
  groups?: string[];
  open_bills: number;
  open_cents: number;
  own_workflow: boolean;
  workflow_proposals: number;
  owner_actor?: string | null;
}

/** What a Vendor owner sees of their own vendors (vendor.list, scope owned). */
interface OwnedVendor extends Record<string, unknown> {
  id: string; name: string; email: string | null; terms_days: number | null;
  payment_setup: 'ready' | 'invite_pending' | 'not_set';
}
const SETUP = { ready: 'Ready to pay', invite_pending: 'Invite sent', not_set: 'Not set up' } as const;
const ownedColumns: TableColumn<OwnedVendor>[] = [
  { key: 'name', header: 'Vendor', width: proportional(3), renderCell: (row) => <Link href={`/vendors/${row.id}`}>{row.name}</Link> },
  { key: 'email', header: 'Billing email', width: proportional(2), renderCell: (row) => row.email ?? '—' },
  { key: 'payment_setup', header: 'Payment details', width: pixel(160), renderCell: (row) => <Badge label={SETUP[row.payment_setup]} variant={row.payment_setup === 'ready' ? 'success' : 'neutral'} /> },
];

/** "Its own" or "The default", with any proposals waiting. */
export function WorkflowCell({ v }: { v: VendorSummary }) {
  return (
    <HStack gap={2} vAlign="center">
      {v.own_workflow ? <Text>Its own</Text> : <Text type="supporting">The default</Text>}
      {v.workflow_proposals > 0 && (
        <Badge
          variant="warning"
          label={`${v.workflow_proposals} proposed change${v.workflow_proposals === 1 ? '' : 's'}`}
        />
      )}
    </HStack>
  );
}

const columns: TableColumn<VendorSummary>[] = [
  {
    key: 'name',
    header: 'Vendor',
    width: proportional(3),
    renderCell: (row) => (
      <HStack gap={2} vAlign="center" wrap="wrap">
        <Link href={`/vendors/${row.id}`}>{row.name}</Link>
        {(row.groups ?? []).map((g) => (
          <Badge key={g} label={g} variant="info" />
        ))}
      </HStack>
    ),
  },
  {
    key: 'open_bills',
    header: 'Open bills',
    width: pixel(120),
    align: 'end',
    renderCell: (row) => (row.open_bills ? String(row.open_bills) : '—'),
  },
  {
    key: 'open_cents',
    header: 'Open amount',
    width: pixel(150),
    align: 'end',
    renderCell: (row) => (row.open_bills ? money(row.open_cents) : '—'),
  },
  { key: 'own_workflow', header: 'Workflow', width: proportional(2), renderCell: (row) => <WorkflowCell v={row} /> },
];

export function Vendors() {
  const [vendors, setVendors] = useState<VendorSummary[] | null>(null);
  const [customDefs, setCustomDefs] = useState<CustomFieldDef[]>([]);
  const [q, setQ] = useState('');
  const [customFilters, setCustomFilters] = useState<Record<string, string[]>>({});
  const [scope, setScope] = useState<'company' | 'owned'>('company');
  const [error, setError] = useState<string | null>(null);
  const [adding, setAdding] = useState(false);
  const navigate = useNavigate();
  const can = useCan();
  const [creditVendors, setCreditVendors] = useState<CreditVendor[]>();
  usePageAction('record-credit', () => {
    if (can('credit.create')) run<{ vendors: CreditVendor[] }>('vendor.list', {})
      .then(r => setCreditVendors(r.result.vendors)).catch(e => setError(e.message));
  });
  usePageAction('add-vendor', () => { if (can('vendor.create')) setAdding(true); });

  useEffect(() => {
    run<{ custom_fields: CustomFieldDef[] }>('custom_field.list', {
      include_retired: true,
      applies_to: 'vendor',
    })
      .then((r) => setCustomDefs(r.result.custom_fields))
      .catch(() => {});
  }, []);

  useEffect(() => {
    const customPayload = buildCustomFilterPayload(customFilters);
    run<{ vendors: VendorSummary[]; scope?: 'company' | 'owned' }>('vendor.list', {
      ...(q.trim() ? { q: q.trim() } : {}),
      ...(customPayload ? { custom: customPayload } : {}),
    })
      .then((r) => {
        setVendors(r.result.vendors);
        setScope(r.result.scope ?? 'company');
        setError(null);
      })
      .catch((e) => setError(e.message));
  }, [q, customFilters]);

  const filtered = Boolean(q.trim() || Object.keys(customFilters).length > 0);

  return (
    <Page
      wide
      title="Vendors"
      description={scope === 'owned' ? 'The vendors you own. To add one, start a request.' : "Who you pay, what's open with each, and how their bills are approved."}
      actions={vendors && (scope === 'owned'
        ? <Button label="New request" variant="primary" href="/requests" />
        : <Allowed command="vendor.create"><Button label="Add vendor" variant="primary" onClick={() => setAdding(true)} /></Allowed>)}
    >
      {error && <Banner status="error" title="Couldn't load vendors" description={error} />}
      {(customDefs.length > 0 || filtered || (vendors && vendors.length > 0)) && (
        <CustomFilterBar
          defs={customDefs}
          q={q}
          onQChange={setQ}
          searchPlaceholder="Search vendors…"
          active={customFilters}
          onChange={setCustomFilters}
        />
      )}
      {!vendors && !error && <Spinner label="Loading vendors" />}
      {vendors && vendors.length === 0 && (
        <EmptyState
          title={filtered ? 'No matching vendors' : 'No vendors yet'}
          description={
            filtered
              ? 'Try clearing or changing the search and filters.'
              : 'Vendors are added as their bills come in, or add one now to set it up ahead of time.'
          }
        />
      )}
      {vendors && vendors.length > 0 && scope === 'company' && <div className="payvy-table payvy-grid"><Table data={vendors} columns={columns} idKey="id" hasHover /></div>}
      {vendors && vendors.length > 0 && scope === 'owned' && <div className="payvy-table payvy-grid"><Table data={vendors as unknown as OwnedVendor[]} columns={ownedColumns} idKey="id" hasHover /></div>}
      {creditVendors && can('credit.create') && <RecordCredit vendors={creditVendors} onClose={() => setCreditVendors(undefined)}
        onRecorded={c => { setCreditVendors(undefined); navigate(`/vendors/${c.vendor_id}#credits`); }} />}
      {adding && <VendorDialog onClose={() => setAdding(false)} onSaved={(v) => navigate(`/vendors/${v.id}`)} />}
    </Page>
  );
}
