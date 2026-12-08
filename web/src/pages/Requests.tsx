// Requests: start one (choose a request type, or pick up a draft), and follow
// the ones you asked for, own or review. Company-wide roles see every
// submitted request; a Vendor owner sees only theirs.
import { useCallback, useEffect, useState } from 'react';
import { useNavigate } from 'react-router';
import { Badge } from '@astryxdesign/core/Badge';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { ClickableCard } from '@astryxdesign/core/ClickableCard';
import { Dialog, DialogHeader } from '@astryxdesign/core/Dialog';
import { EmptyState } from '@astryxdesign/core/EmptyState';
import { Heading } from '@astryxdesign/core/Heading';
import { Link } from '@astryxdesign/core/Link';
import { SegmentedControl, SegmentedControlItem } from '@astryxdesign/core/SegmentedControl';
import { Spinner } from '@astryxdesign/core/Spinner';
import { Table, type TableColumn } from '@astryxdesign/core/Table';
import { Text } from '@astryxdesign/core/Text';
import { VStack } from '@astryxdesign/core/VStack';
import { useCan } from '../permissions';
import { Page } from '../Page';
import { run } from '../api/client';
import { usePageAction } from '../usePageAction';
import { useSession } from '../session';
import { LIFECYCLE, dollars, type PersonName, type RequestSummary, type RequestView, type RequestWorkflow } from '../requests/model';

export function Requests() {
  const { me } = useSession();
  const [view, setView] = useState('mine');
  const [rows, setRows] = useState<RequestSummary[] | null>(null);
  const [people, setPeople] = useState<PersonName[]>([]);
  const [error, setError] = useState<string | null>(null);
  const [starting, setStarting] = useState(false);
  const can = useCan();
  usePageAction('start-request', () => { if (can('request.create')) setStarting(true); });

  const load = useCallback(() => {
    run<{ requests: RequestSummary[] }>('request.list', view === 'mine' ? { mine: true } : {})
      .then(r => { setRows(r.result.requests); setError(null); })
      .catch(e => setError(e.message));
  }, [view]);
  useEffect(load, [load]);
  useEffect(() => { run<{ people: PersonName[] }>('request.people', {}).then(r => setPeople(r.result.people), () => {}); }, []);
  const name = (a: string) => people.find(p => p.actor === a)?.name ?? a;
  const drafts = (rows ?? []).filter(r => r.lifecycle === 'draft' && r.requested_by === me.person.actor);

  const columns: TableColumn<RequestSummary>[] = [
    { key: 'vendor', header: 'Vendor', renderCell: r => <Link href={`/requests/${r.id}`}>{r.vendor_name || 'Untitled request'}</Link> },
    { key: 'type', header: 'Type', renderCell: r => r.workflow.name },
    { key: 'status', header: 'Status', renderCell: r => <Badge label={LIFECYCLE[r.lifecycle].label} variant={LIFECYCLE[r.lifecycle].variant} /> },
    {
      key: 'step', header: 'Waiting on', renderCell: r =>
        r.lifecycle === 'submitted'
          ? (r.approved ? 'Finance, to complete' : `${r.active_step_label ?? r.active_step}${r.waiting_on.length ? ` · ${r.waiting_on.map(name).join(', ')}` : ''}`)
          : r.lifecycle === 'sent_back' ? `${name(r.requested_by)}, to revise` : '—',
    },
    { key: 'amount', header: 'Expected', renderCell: r => (r.expected_amount_cents != null ? dollars(r.expected_amount_cents) : '—') },
    { key: 'owner', header: 'Owner', renderCell: r => name(r.owner_actor) },
  ];

  return (
    <Page title="Requests" eyebrow="Vendors" wide
      description="Ask for a new vendor or a renewal. Each request follows its type's approval steps, and a new vendor is created when it's approved."
      actions={<Button label="New request" variant="primary" size="sm" onClick={() => setStarting(true)} />}>
      <div className="payvy-viewbar">
        <SegmentedControl label="Which requests" size="sm" value={view} onChange={setView}>
          <SegmentedControlItem value="mine" label="Mine" />
          <SegmentedControlItem value="all" label="All I can see" />
        </SegmentedControl>
      </div>
      {error && <Banner status="error" title="Couldn't load requests" description={error} />}
      {!rows && !error && <Spinner label="Loading" />}
      {rows && rows.length === 0 && <EmptyState title="No requests yet"
        description="Start one with New request. Drafts are saved as you go." />}
      {rows && rows.length > 0 && <div className="payvy-table payvy-grid">
        <Table data={rows} columns={columns} idKey="id" hasHover density="compact" dividers="grid" />
      </div>}
      {starting && <NewRequestDialog drafts={drafts} onClose={() => setStarting(false)} />}
    </Page>
  );
}

/** "Select a request type": the active workflows, and your drafts. */
export function NewRequestDialog({ drafts, onClose }: { drafts: RequestSummary[]; onClose: () => void }) {
  const navigate = useNavigate();
  const [types, setTypes] = useState<RequestWorkflow[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  useEffect(() => {
    run<{ workflows: RequestWorkflow[] }>('request_workflow.list', {})
      .then(r => setTypes(r.result.workflows.filter(w => w.status === 'active')), e => setError(e.message));
  }, []);

  async function start(w: RequestWorkflow) {
    setBusy(true);
    try {
      const r = await run<RequestView>('request.create', { workflow_id: w.id });
      navigate(`/requests/${r.result.request.id}`);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
      setBusy(false);
    }
  }

  return (
    <Dialog isOpen onOpenChange={open => !open && onClose()} width={560} purpose="form">
      <DialogHeader title="Select a request type" onOpenChange={open => !open && onClose()} />
      <VStack gap={4} padding={4}>
        {error && <Banner status="error" title={error} />}
        {!types && !error && <Spinner label="Loading" />}
        {types && types.length === 0 && <Text type="supporting">
          No request types yet. An Admin sets them up in Settings › Workflows › Request workflows.
        </Text>}
        {types?.map(w => (
          <ClickableCard key={w.id} onClick={() => !busy && void start(w)} label={w.name}>
            <VStack gap={1}>
              <Text weight="semibold">{w.name}</Text>
              {w.description && <Text type="supporting">{w.description}</Text>}
            </VStack>
          </ClickableCard>
        ))}
        {drafts.length > 0 && <VStack gap={2}>
          <Heading level={3}>Drafts ({drafts.length})</Heading>
          {drafts.map(d => <Link key={d.id} href={`/requests/${d.id}`}>
            {d.vendor_name || 'Untitled'} · {d.workflow.name}
          </Link>)}
        </VStack>}
      </VStack>
    </Dialog>
  );
}
