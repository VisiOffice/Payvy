import { useCallback, useEffect, useState } from 'react';
import { useParams } from 'react-router';
import { Badge } from '@astryxdesign/core/Badge';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { Dialog, DialogHeader } from '@astryxdesign/core/Dialog';
import { Heading } from '@astryxdesign/core/Heading';
import { HStack } from '@astryxdesign/core/HStack';
import { Link } from '@astryxdesign/core/Link';
import { Spinner } from '@astryxdesign/core/Spinner';
import { Text } from '@astryxdesign/core/Text';
import { TextInput } from '@astryxdesign/core/TextInput';
import { VStack } from '@astryxdesign/core/VStack';
import { SiteEditor, type Expectation, type Segment } from '../sites/SiteEditor';
import { findings, type SitePeriod } from '../sites/period';
import { Page } from '../Page';
import { run } from '../api/client';
import { date, money } from '../money';
import { Allowed, useCan } from '../permissions';
import { billStatus } from '../status';

interface Entry {
  po_id: string | null;
  po_number: string | null;
  period_start: string | null;
  period_end: string | null;
  bill_id: string | null;
  invoice_number: string | null;
  amount_cents: number | null;
  paid_on: string | null;
  paid_method: string | null;
  outcome?: { status: string; payment: { method: string; status: string } | null };
}
interface Site {
  id: string;
  vendor_id: string;
  name: string;
  service_address: string;
  vendor_reference: string | null;
  expectation?: Expectation | null;
  ledger_segment_ids?: string[];
  retired_at: string | null;
  retirement_reason?: string | null;
  card_last_four?: string | null;
  deletable?: boolean;
  next_period_start?: string | null;
  findings: SitePeriod[];
  periods?: SitePeriod[];
  entries?: Entry[];
}

function expectation(e: Expectation) {
  return `${money(e.expected_cents)} ${e.cadence === 'monthly' ? 'monthly' : `every ${e.every_days} days`}`;
}
export function VendorSites({ vendorId }: { vendorId: string }) {
  const [sites, setSites] = useState<Site[] | null>(null);
  const [segments, setSegments] = useState<Segment[]>([]);
  const [error, setError] = useState('');
  const [edit, setEdit] = useState<Site | 'new' | null>(null);
  const [retire, setRetire] = useState<Site | null>(null);
  const [remove, setRemove] = useState<Site | null>(null);
  const [reason, setReason] = useState('');
  const [actionError, setActionError] = useState('');
  const load = useCallback(async () => {
    const r = await run<{ sites: Site[]; segments?: Segment[] }>('site.list', { vendor_id: vendorId });
    setSites(r.result.sites);
    setSegments(r.result.segments ?? []);
    setError('');
  }, [vendorId]);
  useEffect(() => {
    void load().catch((e) => setError(e.message));
  }, [load]);
  return (
    <VStack gap={3}>
      <HStack hAlign="between" vAlign="center">
        <Heading level={2}>Sites</Heading>
        <Allowed command="site.create">
          <Button label="New site" variant="secondary" size="sm" onClick={() => setEdit('new')} />
        </Allowed>
      </HStack>
      {error && <Banner status="error" title={error} />}
      {!sites && !error && <Spinner label="Loading sites" />}
      {sites?.length === 0 && <p>No sites for this vendor yet.</p>}
      {sites?.map((s) => (
        <article className="payvy-site-card" key={s.id}>
          <div>
            <Link href={`/vendors/${vendorId}/sites/${s.id}`}>{s.name}</Link>
            {s.retired_at && (
              <>
                {' '}
                <Badge variant="neutral" label="Retired" />
              </>
            )}
            <p>
              {s.service_address}
              {s.vendor_reference && ` · ${s.vendor_reference}`}
            </p>
          </div>
          <div>
            {s.expectation && <strong>{expectation(s.expectation)}</strong>}
            {s.next_period_start && <p>Next period {date(s.next_period_start)}</p>}
            {s.card_last_four && <p>Card ••{s.card_last_four}</p>}
            {s.findings.length > 0 && (
              <Badge
                variant="warning"
                label={Array.from(new Set(s.findings.flatMap((p) => findings(p).split(' · ')))).join(' · ')}
              />
            )}
          </div>
          <Allowed command="site.update">
            <HStack gap={1} wrap="wrap">
              <Button label="Edit" variant="ghost" size="sm" onClick={() => setEdit(s)} />
              <Button
                label={s.retired_at ? 'Reactivate' : 'Retire'}
                variant="ghost"
                size="sm"
                onClick={() => {
                  setRetire(s);
                  setReason('');
                  setActionError('');
                }}
              />
              {s.deletable && (
                <Button
                  label="Delete"
                  variant="ghost"
                  size="sm"
                  onClick={() => {
                    setRemove(s);
                    setActionError('');
                  }}
                />
              )}
            </HStack>
          </Allowed>
        </article>
      ))}
      {edit && (
        <SiteEditor
          vendorId={vendorId}
          site={edit === 'new' ? null : edit}
          segments={segments}
          close={() => setEdit(null)}
          saved={async () => {
            await load();
            setEdit(null);
          }}
        />
      )}
      {remove && (
        <Dialog isOpen onOpenChange={(open) => !open && setRemove(null)} purpose="form">
          <DialogHeader title={`Delete ${remove.name}?`} />
          <VStack gap={3} padding={3}>
            <Text>
              Nothing uses this site yet, so it can be deleted. A site with purchase orders or a card is retired instead.
            </Text>
            {actionError && <Banner status="error" title={actionError} />}
            <HStack gap={2} hAlign="end">
              <Button label="Cancel" variant="ghost" onClick={() => setRemove(null)} />
              <Button
                label="Delete site"
                variant="destructive"
                clickAction={async () => {
                  try {
                    await run('site.delete', { site_id: remove.id });
                    await load();
                    setRemove(null);
                  } catch (e) {
                    setActionError((e as Error).message);
                  }
                }}
              />
            </HStack>
          </VStack>
        </Dialog>
      )}
      {retire && (
        <Dialog isOpen onOpenChange={(open) => !open && setRetire(null)} purpose="form">
          <DialogHeader title={`${retire.retired_at ? 'Reactivate' : 'Retire'} ${retire.name}`} />
          <VStack gap={3} padding={3}>
            <TextInput label="Reason" value={reason} onChange={setReason} isRequired />
            {actionError && <Banner status="error" title={actionError} />}
            <HStack gap={2} hAlign="end">
              <Button label="Cancel" variant="ghost" onClick={() => setRetire(null)} />
              <Button
                label={retire.retired_at ? 'Reactivate site' : 'Retire site'}
                isDisabled={!reason.trim()}
                clickAction={async () => {
                  try {
                    await run(retire.retired_at ? 'site.reactivate' : 'site.retire', {
                      site_id: retire.id,
                      reason,
                    });
                    await load();
                    setRetire(null);
                  } catch (e) {
                    setActionError((e as Error).message);
                  }
                }}
              />
            </HStack>
          </VStack>
        </Dialog>
      )}
    </VStack>
  );
}

export function SitePage() {
  const { id = '', siteId = '' } = useParams();
  const can = useCan();
  const [site, setSite] = useState<Site | null>(null);
  const [error, setError] = useState('');
  useEffect(() => {
    let live = true;
    setSite(null);
    setError('');
    run<{ site: Site }>('site.get', { site_id: siteId }).then(
      (r) => {
        if (!live) return;
        if (r.result.site.vendor_id !== id) setError('Site not found');
        else setSite(r.result.site);
      },
      (e) => live && setError(e.message),
    );
    return () => {
      live = false;
    };
  }, [id, siteId]);
  const entries = site?.entries ?? [];
  const periods = site?.periods ?? [];
  const covered = new Set(periods.flatMap((p) => p.po_ids));
  const counted = new Set(periods.flatMap((p) => p.bill_ids));
  function table(rows: Entry[]) {
    return (
      rows.length > 0 && (
        <div className="payvy-site-scroll">
          <table>
            <thead>
              <tr>
                <th>Purchase order</th>
                <th>Invoice</th>
                <th>Payment</th>
                <th>Amount</th>
              </tr>
            </thead>
            <tbody>
              {rows.map((r) => (
                <tr key={r.po_id + '-' + r.bill_id}>
                  <td>{r.po_number ?? 'Unallocated'}</td>
                  <td>
                    {r.bill_id ? <Link href={`/bills/${r.bill_id}`}>{r.invoice_number}</Link> : '—'}
                    {r.outcome && <small>{billStatus(r.outcome.status).label}</small>}
                  </td>
                  <td>
                    {r.paid_on
                      ? `${r.paid_method ?? 'Paid'} · ${date(r.paid_on)}`
                      : r.outcome?.payment
                        ? `${r.outcome.payment.method} · ${r.outcome.payment.status}`
                        : '—'}
                  </td>
                  <td>{r.amount_cents === null ? '—' : money(r.amount_cents)}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )
    );
  }
  return (
    <Page title={site?.name ?? 'Site'} above={<Link href={`/vendors/${id}?tab=sites`}>Vendor sites</Link>}>
      {error ? (
        <Banner status="error" title={error} />
      ) : !site ? (
        <Spinner label="Loading site" />
      ) : (
        <VStack gap={4}>
          <div>
            {site.service_address}
            {site.vendor_reference && ` · ${site.vendor_reference}`}
            {site.expectation && <p>{expectation(site.expectation)}</p>}
          </div>
          {can('bill.list') && (
            <>
              <Heading level={2}>Periods</Heading>
              {periods.map((p) => (
                <section className="payvy-site-period" key={p.start + p.end}>
                  <header>
                    <strong>
                      {date(p.start)} – {date(p.end)}
                    </strong>
                    {findings(p) && <Badge variant="warning" label={findings(p)} />}
                  </header>
                  {table(entries.filter((r) => r.po_id ? p.po_ids.includes(r.po_id) : r.bill_id && p.bill_ids.includes(r.bill_id)))}
                  {p.po_ids.length === 0 && <p>No purchase order for this period.</p>}
                </section>
              ))}
              {table(entries.filter((r) => r.po_id ? !covered.has(r.po_id) : r.bill_id && !counted.has(r.bill_id)))}
              {!periods.length && !entries.length && <p>No periods or purchase orders yet.</p>}
            </>
          )}
        </VStack>
      )}
    </Page>
  );
}
