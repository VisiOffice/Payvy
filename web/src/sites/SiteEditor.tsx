import { useState, type ComponentProps } from 'react';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { DateInput } from '@astryxdesign/core/DateInput';
import { Dialog, DialogHeader } from '@astryxdesign/core/Dialog';
import { HStack } from '@astryxdesign/core/HStack';
import { MultiSelector } from '@astryxdesign/core/MultiSelector';
import { Selector } from '@astryxdesign/core/Selector';
import { TextInput } from '@astryxdesign/core/TextInput';
import { useToast } from '@astryxdesign/core/Toast';
import { VStack } from '@astryxdesign/core/VStack';
import { run } from '../api/client';
import { cents, dollars } from '../money';

export type Segment = { value: string; label: string };
export interface SiteOffer {
  service_address: string;
  vendor_reference: string | null;
  expected_cents: number;
}
interface CreatedSite {
  site: { name: string };
  joined_po_count: number;
  matched: { bill_id: string }[];
}

export interface Expectation {
  cadence: 'monthly' | 'every_days';
  every_days?: number;
  expected_cents: number;
  anchor_date: string;
}
export function SiteEditor({
  invoice,
  vendorId,
  site,
  segments,
  close,
  saved,
}: {
  vendorId: string;
  invoice?: { billId: string; offer: SiteOffer };
  site: {
    id: string;
    name: string;
    service_address: string;
    vendor_reference: string | null;
    expectation?: Expectation | null;
    ledger_segment_ids?: string[];
  } | null;
  segments: Segment[];
  close: () => void;
  saved: (result?: CreatedSite) => void | Promise<void>;
}) {
  const [name, setName] = useState(site?.name ?? '');
  const [address, setAddress] = useState(site?.service_address ?? invoice?.offer.service_address ?? '');
  const [reference, setReference] = useState(site?.vendor_reference ?? invoice?.offer.vendor_reference ?? '');
  const [cadence, setCadence] = useState<Expectation['cadence'] | 'none'>(
    site?.expectation?.cadence ?? 'none',
  );
  const [amount, setAmount] = useState(
    site?.expectation
      ? dollars(site.expectation.expected_cents)
      : invoice
        ? dollars(invoice.offer.expected_cents)
        : '',
  );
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
      if (site) {
        await run('site.update', { site_id: site.id, ...fields });
        await saved();
      } else {
        const { result } = await run<CreatedSite>('site.create', {
          vendor_id: vendorId,
          service_address: address,
          ...fields,
          ...(invoice && { source_bill_id: invoice.billId }),
        });
        await saved(result);
      }
    } catch (e) {
      setError((e as Error).message);
    }
  }
  return (
    <Dialog isOpen purpose="form" width={500} onOpenChange={(open) => !open && close()}>
      <DialogHeader
        title={site ? 'Edit site' : invoice ? 'Create site from this invoice' : 'New site'}
        onOpenChange={(open) => !open && close()}
      />
      <VStack gap={3} padding={3}>
        <TextInput label="Site name" value={name} onChange={setName} isRequired />
        <TextInput
          label="Service address"
          value={address}
          onChange={setAddress}
          isReadOnly={!!site}
          isRequired
        />
        <TextInput
          label="Vendor reference"
          description="The vendor’s own number for this location. Invoices printing it can match this site’s purchase orders."
          value={reference}
          onChange={setReference}
        />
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
        {(invoice || cadence !== 'none') && (
          <TextInput
            label="Expected amount"
            value={amount}
            onChange={setAmount}
            description={
              invoice && cadence === 'none' ? 'Choose a cadence to save an expectation.' : undefined
            }
          />
        )}
        {cadence !== 'none' && (
          <>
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

export function InvoiceSiteAction({
  billId,
  vendorId,
  offer,
  refresh,
}: {
  billId: string;
  vendorId: string;
  offer: SiteOffer;
  refresh: () => void;
}) {
  const [segments, setSegments] = useState<Segment[] | null>(null);
  const toast = useToast();
  return (
    <>
      <Button
        label="Create site from this invoice"
        variant="secondary"
        size="sm"
        clickAction={async () => {
          try {
            const { result } = await run<{ segments: Segment[] }>('site.list', { vendor_id: vendorId });
            setSegments(result.segments);
          } catch (e) {
            toast({ body: (e as Error).message, type: 'error' });
          }
        }}
      />
      {segments && (
        <SiteEditor
          site={null}
          vendorId={vendorId}
          segments={segments}
          invoice={{ billId, offer }}
          close={() => setSegments(null)}
          saved={(result) => {
            if (!result) return;
            const joined = result.joined_po_count;
            const matched = result.matched.length;
            toast({
              body: `Created ${result.site.name}. ${joined} purchase order${joined === 1 ? '' : 's'} joined. ${matched} waiting bill${matched === 1 ? '' : 's'} matched.`,
            });
            setSegments(null);
            refresh();
          }}
        />
      )}
    </>
  );
}
