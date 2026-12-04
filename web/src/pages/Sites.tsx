import { useCallback, useEffect, useState, type ComponentProps } from 'react';
import { useParams } from 'react-router';
import { Badge } from '@astryxdesign/core/Badge';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { DateInput } from '@astryxdesign/core/DateInput';
import { Dialog, DialogHeader } from '@astryxdesign/core/Dialog';
import { Heading } from '@astryxdesign/core/Heading';
import { HStack } from '@astryxdesign/core/HStack';
import { Link } from '@astryxdesign/core/Link';
import { MultiSelector } from '@astryxdesign/core/MultiSelector';
import { Selector } from '@astryxdesign/core/Selector';
import { Spinner } from '@astryxdesign/core/Spinner';
import { Text } from '@astryxdesign/core/Text';
import { TextInput } from '@astryxdesign/core/TextInput';
import { VStack } from '@astryxdesign/core/VStack';
import { findings, type SitePeriod } from '../sites/period';
import { Page } from '../Page';
import { run } from '../api/client';
import { date, cents, dollars, money } from '../money';
import { Allowed, useCan } from '../permissions';
import { billStatus } from '../status';

interface Expectation {
  cadence: 'monthly' | 'every_days';
  every_days?: number;
  expected_cents: number;
  anchor_date: string;
}
interface Entry {
  po_id: string;
  po_number: string;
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
type Segment = { value: string; label: string };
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

function SiteEditor({
  vendorId,
  site,
  segments,
  close,
  saved,
}: {
  vendorId: string;
  site: Site | null;
  segments: Segment[];
  close: () => void;
  saved: () => Promise<void>;
}) {
  const [name, setName] = useState(site?.name ?? '');
  const [address, setAddress] = useState(site?.service_address ?? '');
  const [reference, setReference] = useState(site?.vendor_reference ?? '');
  const [cadence, setCadence] = useState<Expectation['cadence'] | 'none'>(
    site?.expectation?.cadence ?? 'none',
  );
  const [amount, setAmount] = useState(site?.expectation ? dollars(site.expectation.expected_cents) : '');
  const [anchor, setAnchor] = useState(site?.expectation?.anchor_date ?? '');
  const [days, setDays] = useState(String(site?.expectation?.every_days ?? 28));
  const [ids, setIds] = useState<string[]>(site?.ledger_segment_ids ?? []);
  const [error, setError] = useState('');
  const expected = cents(amount);
  const valid =
    name.trim() &&
    address.trim() &&
    (cadence === 'none' ||
      (expected !== null &&
        anchor &&
        (cadence === 'monthly' ||
          (Number.isInteger(Number(days)) && Number(days) >= 1 && Number(days) <= 366))));
  async function save() {
    const fields = {
      name,
      vendor_reference: reference.trim() || null,
      expectation:
        cadence === 'none'
          ? null
          : {
              cadence,
              expected_cents: expected!,
              anchor_date: anchor,
              ...(cadence === 'every_days' ? { every_days: Number(days) } : {}),
            },
      ...(ids.join() !== (site?.ledger_segment_ids ?? []).join() ? { ledger_segment_ids: ids } : {}),
    };
    try {
      if (site) await run('site.update', { site_id: site.id, ...fields });
      else await run('site.create', { vendor_id: vendorId, service_address: address, ...fields });
      await saved();
    } catch (e) {
      setError((e as Error).message);
    }
  }
  return (
    <Dialog isOpen purpose="form" width={500} onOpenChange={(open) => !open && close()}>
      <DialogHeader title={site ? 'Edit site' : 'New site'} onOpenChange={(open) => !open && close()} />
      <VStack gap={3} padding={3}>
        <TextInput label="Site name" value={name} onChange={setName} isRequired />
        <TextInput
          label="Service address"
          value={address}
          onChange={setAddress}
          isReadOnly={!!site}
          isRequired
        />
        <TextInput label="Vendor reference" value={reference} onChange={setReference} />
        <Selector
          label="Expected invoice"
          value={cadence}
          onChange={(v) => setCadence(v as typeof cadence)}
          options={[
            { value: 'none', label: 'No expectation' },
            { value: 'monthly', label: 'Monthly' },
            { value: 'every_days', label: 'Every set number of days' },
          ]}
        />
        {cadence !== 'none' && (
          <>
            <TextInput label="Expected amount" value={amount} onChange={setAmount} />
            <DateInput
              label="First period starts"
              format="date"
              value={(anchor || undefined) as ComponentProps<typeof DateInput>['value']}
              onChange={(v) => setAnchor(v ?? '')}
              isRequired
            />
            {cadence === 'every_days' && (
              <TextInput label="Days per period" value={days} onChange={setDays} />
            )}
          </>
        )}
        {segments.length > 0 && (
          <MultiSelector label="Ledger segments" value={ids} onChange={setIds} options={segments} />
        )}
        {error && <Banner status="error" title={error} />}
        <HStack gap={2} hAlign="end">
          <Button label="Cancel" variant="ghost" onClick={close} />
          <Button
            label={site ? 'Save changes' : 'Create site'}
            variant="primary"
            isDisabled={!valid}
            clickAction={save}
          />
        </HStack>
      </VStack>
    </Dialog>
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
                  <td>{r.po_number}</td>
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
                <section className="payvy-site-period" key={p.start}>
                  <header>
                    <strong>
                      {date(p.start)} – {date(p.end)}
                    </strong>
                    {findings(p) && <Badge variant="warning" label={findings(p)} />}
                  </header>
                  {table(entries.filter((r) => p.po_ids.includes(r.po_id)))}
                  {p.po_ids.length === 0 && <p>No purchase order for this period.</p>}
                </section>
              ))}
              {table(entries.filter((r) => !covered.has(r.po_id)))}
              {!periods.length && !entries.length && <p>No periods or purchase orders yet.</p>}
            </>
          )}
        </VStack>
      )}
    </Page>
  );
}
