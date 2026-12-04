import { useEffect, useMemo, useState, type ComponentProps } from 'react';
import { Badge } from '@astryxdesign/core/Badge';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { DateInput } from '@astryxdesign/core/DateInput';
import { Dialog, DialogHeader } from '@astryxdesign/core/Dialog';
import { HStack } from '@astryxdesign/core/HStack';
import { Spinner } from '@astryxdesign/core/Spinner';
import { Text } from '@astryxdesign/core/Text';
import { VStack } from '@astryxdesign/core/VStack';
import { ApiError, downloadNachaBatch, preview, run } from '../api/client';
import { BillingLink, NO_PAYMENTS_TITLE, planRefusedPayments } from '../inbox/ReleaseDialog';
import { date, money } from '../money';
import { RemittanceToggle } from '../notifications/RemittanceChoice';

type ISODate = NonNullable<ComponentProps<typeof DateInput>['value']>;

export interface NachaBatchBillPreview {
  bill_id: string;
  vendor_id: string;
  vendor_name: string;
  invoice_number: string;
  amount_cents: number;
  invoiced_cents: number;
  beneficiary_name: string;
  routing_number: string;
  destination: string;
  sec_code: string;
  first_payment: boolean;
  recently_accepted: boolean;
  accepted_at: string | null;
}

export interface NachaBatchPreview {
  bank: string;
  connection_id: string;
  effective_date: string;
  bill_count: number;
  total_cents: number;
  bills: NachaBatchBillPreview[];
  flagged_first_payment_count: number;
  flagged_recently_accepted_count: number;
}

export function NachaBatchDialog({
  billIds,
  vendorIds,
  onClose,
  onExported,
}: {
  billIds: string[];
  vendorIds: string[];
  onClose: () => void;
  onExported: (batchId: string, filename: string) => void;
}) {
  const [effectiveDate, setEffectiveDate] = useState<string>('');
  const [sendRemittance, setSendRemittance] = useState(true);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [noPlan, setNoPlan] = useState(false);
  const [data, setData] = useState<NachaBatchPreview | null>(null);
  const [token, setToken] = useState<string | null>(null);
  const [tokenInput, setTokenInput] = useState<{
    bill_ids: string[];
    effective_date?: string;
    send_remittance: boolean;
  } | null>(null);
  const [submitting, setSubmitting] = useState(false);

  const stableIds = useMemo(() => [...billIds], [billIds]);

  useEffect(() => {
    let active = true;
    setLoading(true);
    setError(null);
    setNoPlan(false);
    setToken(null);
    setTokenInput(null);
    const input = {
      bill_ids: stableIds,
      ...(effectiveDate ? { effective_date: effectiveDate } : {}),
      send_remittance: sendRemittance,
    };
    preview<NachaBatchPreview>('nacha.batch_create', input)
      .then((p) => {
        if (!active) return;
        setData(p.result);
        setToken(p.confirm_token ?? null);
        setTokenInput(input);
        if (!effectiveDate && p.result.effective_date) {
          setEffectiveDate(p.result.effective_date);
        }
        setLoading(false);
      })
      .catch((e: unknown) => {
        if (!active) return;
        if (planRefusedPayments(e)) {
          setNoPlan(true);
        } else {
          setError(e instanceof ApiError ? e.message : e instanceof Error ? e.message : String(e));
        }
        setLoading(false);
      });
    return () => {
      active = false;
    };
  }, [stableIds, effectiveDate, sendRemittance]);

  async function exportAndDownload() {
    if (!token || !tokenInput || !data) return;
    setSubmitting(true);
    setError(null);
    try {
      const created = await run<{ batch: { id: string; filename: string } }>(
        'nacha.batch_create',
        tokenInput,
        token,
      );
      const batchId = created.result.batch.id;
      const dl = await downloadNachaBatch(batchId);
      onExported(batchId, dl.filename);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
      setSubmitting(false);
    }
  }

  return (
    <Dialog isOpen onOpenChange={(open) => !open && !submitting && onClose()} width={620} purpose="form">
      <DialogHeader
        title={`Export NACHA batch (${stableIds.length} ${stableIds.length === 1 ? 'bill' : 'bills'})`}
        subtitle={data ? `${data.bank} · ${money(data.total_cents)}` : 'Review entries before generating the .ach file'}
        onOpenChange={(open) => !open && !submitting && onClose()}
      />
      <VStack gap={4} padding={4}>
        <DateInput
          label="Effective entry date"
          value={(effectiveDate || data?.effective_date || '') as ISODate}
          onChange={(v) => setEffectiveDate(v ?? '')}
        />
        <RemittanceToggle vendorIds={vendorIds} value={sendRemittance} onChange={setSendRemittance} />

        {loading && <Spinner label="Checking bills and bank details" />}

        {noPlan && (
          <VStack gap={2}>
            <Banner
              status="warning"
              title={NO_PAYMENTS_TITLE}
              description="Exporting a new NACHA batch requires an active payments plan."
            />
            <BillingLink />
          </VStack>
        )}

        {error && <Banner status="error" title="Cannot export NACHA batch" description={error} />}

        {!loading && data && (
          <VStack gap={3}>
            {(data.flagged_first_payment_count > 0 || data.flagged_recently_accepted_count > 0) && (
              <Banner
                status="warning"
                title="Verify flagged vendor bank details before uploading"
                description="One or more vendors in this batch are receiving their first payment to these details or had new bank details accepted within the last 7 days."
              />
            )}

            <VStack gap={2}>
              {data.bills.map((b) => (
                <HStack key={b.bill_id} hAlign="between" vAlign="center" gap={3}>
                  <VStack gap={0}>
                    <HStack gap={2} vAlign="center" wrap="wrap">
                      <Text weight="semibold">{b.vendor_name} · {b.invoice_number}</Text>
                      {b.first_payment && <Badge label="First payment" variant="warning" />}
                      {b.recently_accepted && <Badge label="New bank details" variant="warning" />}
                    </HStack>
                    <Text type="supporting">
                      {b.beneficiary_name} · {b.destination} · Routing {b.routing_number} · {b.sec_code}
                      {b.recently_accepted && b.accepted_at ? ` · Accepted ${date(b.accepted_at)}` : ''}
                    </Text>
                  </VStack>
                  <VStack gap={0} hAlign="end">
                    <Text hasTabularNumbers weight="semibold">{money(b.amount_cents)}</Text>
                    {b.amount_cents !== b.invoiced_cents && (
                      <Text type="supporting">of {money(b.invoiced_cents)}</Text>
                    )}
                  </VStack>
                </HStack>
              ))}
            </VStack>

            <Text type="supporting">
              Generating the file releases these {data.bill_count === 1 ? 'bill' : `${data.bill_count} bills`} into an exported NACHA batch for{' '}
              {date(data.effective_date)}. Upload the downloaded `.ach` file to your bank portal, then mark the batch paid once it settles.
            </Text>
          </VStack>
        )}

        <HStack gap={2} hAlign="end">
          <Button label="Cancel" variant="ghost" isDisabled={submitting} onClick={onClose} />
          <Button
            label={submitting ? 'Exporting…' : 'Export & download .ach'}
            variant="primary"
            isDisabled={loading || submitting || !token || !data || !!error || noPlan}
            onClick={exportAndDownload}
          />
        </HStack>
      </VStack>
    </Dialog>
  );
}
