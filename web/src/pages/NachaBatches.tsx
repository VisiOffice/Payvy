import { useCallback, useEffect, useState, type ComponentProps } from 'react';
import { useParams } from 'react-router';
import { Badge } from '@astryxdesign/core/Badge';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { Card } from '@astryxdesign/core/Card';
import { CheckboxInput } from '@astryxdesign/core/CheckboxInput';
import { DateInput } from '@astryxdesign/core/DateInput';
import { Dialog, DialogHeader } from '@astryxdesign/core/Dialog';
import { EmptyState } from '@astryxdesign/core/EmptyState';
import { Heading } from '@astryxdesign/core/Heading';
import { HStack } from '@astryxdesign/core/HStack';
import { Link } from '@astryxdesign/core/Link';
import { MetadataList, MetadataListItem } from '@astryxdesign/core/MetadataList';
import { SegmentedControl, SegmentedControlItem } from '@astryxdesign/core/SegmentedControl';
import { Spinner } from '@astryxdesign/core/Spinner';
import { Table, pixel, proportional, type TableColumn } from '@astryxdesign/core/Table';
import { Text } from '@astryxdesign/core/Text';
import { TextInput } from '@astryxdesign/core/TextInput';
import { useToast } from '@astryxdesign/core/Toast';
import { VStack } from '@astryxdesign/core/VStack';
import { Page } from '../Page';
import { downloadNachaBatch, preview, run } from '../api/client';
import { date, money } from '../money';
import { Allowed } from '../permissions';

type ISODate = NonNullable<ComponentProps<typeof DateInput>['value']>;
type Variant = ComponentProps<typeof Badge>['variant'];

export interface NachaBatchSummary {
  id: string;
  connection_id: string;
  status: 'exported' | 'paid' | 'partially_returned' | 'all_returned' | 'cancelled';
  creation_date: string;
  file_id_modifier: string;
  effective_date: string;
  bill_count: number;
  total_cents: number;
  filename: string;
  sha256: string;
  file_available: boolean;
  file_purged_at: string | null;
  download_count: number;
  downloaded_at: string | null;
  downloaded_by: string | null;
  created_by: string;
  created_at: string;
  closed_at: string | null;
  settled_by: string | null;
  settled_at: string | null;
  cancelled_by: string | null;
  cancelled_at: string | null;
  cancel_reason: string | null;
}

interface BatchPaymentItem {
  payment: {
    id: string;
    bill_id: string;
    amount_cents: number;
    status: string;
    failure: string | null;
    created_at: string;
  };
  bill_id: string;
  vendor_id: string | null;
  vendor_name: string | null;
  invoice_number: string | null;
  bill_state: string | null;
  to: string | null;
  destination: string | null;
}

const BATCH_STATUS: Record<NachaBatchSummary['status'], { label: string; variant: Variant }> = {
  exported: { label: 'Exported', variant: 'warning' },
  paid: { label: 'Paid', variant: 'success' },
  partially_returned: { label: 'Partially returned', variant: 'warning' },
  all_returned: { label: 'All returned', variant: 'error' },
  cancelled: { label: 'Cancelled', variant: 'neutral' },
};

const PAYMENT_STATUS: Record<string, { label: string; variant: Variant }> = {
  exported: { label: 'Exported', variant: 'warning' },
  sent: { label: 'Paid', variant: 'success' },
  returned: { label: 'Returned', variant: 'error' },
  cancelled: { label: 'Cancelled', variant: 'neutral' },
};

interface BatchRow extends Record<string, unknown> {
  id: string;
  item: NachaBatchSummary;
}

export function NachaBatches() {
  const [filter, setFilter] = useState('all');
  const [batches, setBatches] = useState<NachaBatchSummary[] | null>(null);
  const [error, setError] = useState<string | null>(null);

  const load = useCallback(() => {
    setError(null);
    run<{ batches: NachaBatchSummary[] }>('nacha.batch_list', { limit: 200 })
      .then((r) => setBatches(r.result.batches))
      .catch((e) => setError(e instanceof Error ? e.message : String(e)));
  }, []);

  useEffect(() => {
    load();
  }, [load]);

  const filtered = (batches ?? []).filter((b) => {
    if (filter === 'all') return true;
    if (filter === 'returned') return b.status === 'partially_returned' || b.status === 'all_returned';
    return b.status === filter;
  });

  const rows: BatchRow[] = filtered.map((item) => ({ id: item.id, item }));

  const columns: TableColumn<BatchRow>[] = [
    {
      key: 'filename',
      header: 'Batch file',
      width: proportional(2),
      renderCell: ({ item }) => (
        <VStack gap={0}>
          <Link href={`/nacha-batches/${item.id}`}>{item.filename}</Link>
          <Text type="supporting">Created {date(item.created_at)} by {item.created_by}</Text>
        </VStack>
      ),
    },
    {
      key: 'effective',
      header: 'Effective date',
      width: pixel(140),
      renderCell: ({ item }) => <Text>{date(item.effective_date)}</Text>,
    },
    {
      key: 'bills',
      header: 'Bills',
      width: pixel(90),
      renderCell: ({ item }) => <Text hasTabularNumbers>{item.bill_count}</Text>,
    },
    {
      key: 'total',
      header: 'Total',
      width: pixel(130),
      renderCell: ({ item }) => <Text hasTabularNumbers weight="semibold">{money(item.total_cents)}</Text>,
    },
    {
      key: 'downloads',
      header: 'Downloads',
      width: pixel(120),
      renderCell: ({ item }) => (
        <Text type="supporting">
          {item.download_count === 0 ? 'Not downloaded' : `${item.download_count}×`}
        </Text>
      ),
    },
    {
      key: 'status',
      header: 'Status',
      width: pixel(150),
      renderCell: ({ item }) => {
        const s = BATCH_STATUS[item.status] ?? { label: item.status, variant: 'neutral' as Variant };
        return <Badge label={s.label} variant={s.variant} />;
      },
    },
  ];

  return (
    <Page
      wide
      title="NACHA batches"
      eyebrow="Paying"
      description="Exported .ach payment files for upload to your commercial bank portal."
      actions={<Button label="Select bills to export" href="/bills" variant="primary" size="sm" />}
    >
      <div className="payvy-viewbar">
        <SegmentedControl label="Batch status" size="sm" value={filter} onChange={setFilter}>
          <SegmentedControlItem value="all" label="All" />
          <SegmentedControlItem value="exported" label="Exported" />
          <SegmentedControlItem value="paid" label="Paid" />
          <SegmentedControlItem value="returned" label="Returned" />
          <SegmentedControlItem value="cancelled" label="Cancelled" />
        </SegmentedControl>
      </div>

      {error && <Banner status="error" title="Couldn't load NACHA batches" description={error} />}
      {!batches && !error && <Spinner label="Loading NACHA batches" />}
      {batches && filtered.length === 0 && (
        <EmptyState
          title="No NACHA batches yet"
          description="Select approved bills on All bills and choose Export NACHA batch to create your first .ach file."
        />
      )}
      {batches && filtered.length > 0 && (
        <div className="payvy-table payvy-grid">
          <Table data={rows} columns={columns} idKey="id" density="compact" dividers="grid" />
        </div>
      )}
    </Page>
  );
}

export function NachaBatchDetail() {
  const { id } = useParams();
  const toast = useToast();
  const [batch, setBatch] = useState<NachaBatchSummary | null>(null);
  const [payments, setPayments] = useState<BatchPaymentItem[]>([]);
  const [error, setError] = useState<string | null>(null);
  const [downloading, setDownloading] = useState(false);
  const [modal, setModal] = useState<
    | null
    | { kind: 'mark_paid' }
    | { kind: 'cancel' }
    | { kind: 'return'; item: BatchPaymentItem }
  >(null);

  const load = useCallback(() => {
    if (!id) return;
    setError(null);
    run<{ batch: NachaBatchSummary; payments: BatchPaymentItem[] }>('nacha.batch_get', { batch_id: id })
      .then((r) => {
        setBatch(r.result.batch);
        setPayments(r.result.payments);
      })
      .catch((e) => setError(e instanceof Error ? e.message : String(e)));
  }, [id]);

  useEffect(() => {
    load();
  }, [load]);

  async function onDownload() {
    if (!batch) return;
    setDownloading(true);
    try {
      const dl = await downloadNachaBatch(batch.id);
      toast({ body: `Downloaded ${dl.filename}` });
      load();
    } catch (e) {
      toast({ body: e instanceof Error ? e.message : String(e), type: 'error' });
    } finally {
      setDownloading(false);
    }
  }

  const allExported = payments.length > 0 && payments.every((p) => p.payment.status === 'exported');
  const anyExported = payments.some((p) => p.payment.status === 'exported');
  const statusBadge = batch ? BATCH_STATUS[batch.status] : null;

  return (
    <Page
      wide
      title={batch?.filename ?? 'NACHA batch'}
      eyebrow="NACHA batch"
      description={batch ? `${batch.bill_count} ${batch.bill_count === 1 ? 'bill' : 'bills'} · ${money(batch.total_cents)} · Effective ${date(batch.effective_date)}` : undefined}
      actions={<Button label="All NACHA batches" href="/nacha-batches" variant="ghost" size="sm" />}
    >
      {error && <Banner status="error" title="Couldn't load NACHA batch" description={error} />}
      {!batch && !error && <Spinner label="Loading NACHA batch" />}

      {batch && (
        <VStack gap={5}>
          <Card>
            <VStack gap={4}>
              <HStack hAlign="between" vAlign="center" wrap="wrap" gap={3}>
                <HStack gap={2} vAlign="center">
                  <Heading level={2}>Batch summary</Heading>
                  {statusBadge && <Badge label={statusBadge.label} variant={statusBadge.variant} />}
                </HStack>
                <HStack gap={2} wrap="wrap">
                  <Allowed command="nacha.batch_download">
                    <Button
                      label={downloading ? 'Downloading…' : 'Download .ach'}
                      variant={batch.download_count === 0 ? 'primary' : 'secondary'}
                      size="sm"
                      isDisabled={!batch.file_available || downloading}
                      onClick={onDownload}
                    />
                  </Allowed>
                  {anyExported && !batch.cancelled_at && (
                    <Allowed command="nacha.batch_mark_paid">
                      <Button
                        label="Mark batch paid…"
                        variant={batch.download_count > 0 ? 'primary' : 'secondary'}
                        size="sm"
                        isDisabled={batch.download_count === 0}
                        onClick={() => setModal({ kind: 'mark_paid' })}
                      />
                    </Allowed>
                  )}
                  {allExported && !batch.cancelled_at && (
                    <Allowed command="nacha.batch_cancel">
                      <Button
                        label="Cancel batch…"
                        variant="ghost"
                        size="sm"
                        onClick={() => setModal({ kind: 'cancel' })}
                      />
                    </Allowed>
                  )}
                </HStack>
              </HStack>

              {anyExported && batch.download_count === 0 && (
                <Banner
                  status="info"
                  title="Download and upload this file before marking it paid"
                  description="Mark batch paid unlocks after the .ach file has been downloaded at least once."
                />
              )}

              {!batch.file_available && (
                <Banner
                  status="info"
                  title="File purged after 14-day retention"
                  description={`The encrypted .ach file was purged${batch.file_purged_at ? ` on ${date(batch.file_purged_at)}` : ''}. Its SHA-256 hash, totals, and audit trail remain on record.`}
                />
              )}

              {batch.cancelled_at && (
                <Banner
                  status="warning"
                  title={`Cancelled on ${date(batch.cancelled_at)} by ${batch.cancelled_by ?? 'unknown'}`}
                  description={batch.cancel_reason ?? 'All included bills were reopened.'}
                />
              )}

              <MetadataList>
                <MetadataListItem label="Total">{money(batch.total_cents)}</MetadataListItem>
                <MetadataListItem label="Effective date">{date(batch.effective_date)}</MetadataListItem>
                <MetadataListItem label="File ID modifier">
                  {batch.creation_date} · {batch.file_id_modifier}
                </MetadataListItem>
                <MetadataListItem label="Downloads">
                  {batch.download_count === 0
                    ? 'Never downloaded'
                    : `Downloaded ${batch.download_count}×${batch.downloaded_by ? ` (last by ${batch.downloaded_by}${batch.downloaded_at ? ` on ${date(batch.downloaded_at)}` : ''})` : ''}`}
                </MetadataListItem>
                <MetadataListItem label="SHA-256">{batch.sha256}</MetadataListItem>
                {batch.settled_at && (
                  <MetadataListItem label="Marked paid">
                    {date(batch.settled_at)} by {batch.settled_by ?? 'unknown'}
                  </MetadataListItem>
                )}
              </MetadataList>
            </VStack>
          </Card>

          <VStack gap={3}>
            <Heading level={2}>Included bills ({payments.length})</Heading>
            {payments.map((item) => {
              const st = PAYMENT_STATUS[item.payment.status] ?? {
                label: item.payment.status,
                variant: 'neutral' as Variant,
              };
              const canReturn = item.payment.status === 'exported' || item.payment.status === 'sent';
              return (
                <Card key={item.payment.id}>
                  <HStack hAlign="between" vAlign="center" gap={3} wrap="wrap">
                    <VStack gap={0}>
                      <HStack gap={2} vAlign="center" wrap="wrap">
                        <Link href={`/bills/${item.bill_id}`}>
                          {item.vendor_name ?? 'Vendor'} · {item.invoice_number ?? item.bill_id}
                        </Link>
                        <Badge label={st.label} variant={st.variant} />
                      </HStack>
                      <Text type="supporting">
                        {item.to ?? ''} {item.destination ? `· ${item.destination}` : ''}
                      </Text>
                      {item.payment.failure && (
                        <Text type="supporting">Return / note: {item.payment.failure}</Text>
                      )}
                    </VStack>
                    <HStack gap={3} vAlign="center">
                      <Text hasTabularNumbers weight="semibold">{money(item.payment.amount_cents)}</Text>
                      {canReturn && (
                        <Allowed command="nacha.payment_return">
                          <Button
                            label="Record return…"
                            variant="ghost"
                            size="sm"
                            onClick={() => setModal({ kind: 'return', item })}
                          />
                        </Allowed>
                      )}
                    </HStack>
                  </HStack>
                </Card>
              );
            })}
          </VStack>
        </VStack>
      )}

      {batch && modal?.kind === 'mark_paid' && (
        <MarkBatchPaidDialog
          batch={batch}
          onClose={() => setModal(null)}
          onDone={(msg) => {
            toast({ body: msg });
            setModal(null);
            load();
          }}
        />
      )}

      {batch && modal?.kind === 'cancel' && (
        <CancelBatchDialog
          batch={batch}
          onClose={() => setModal(null)}
          onDone={(msg) => {
            toast({ body: msg });
            setModal(null);
            load();
          }}
        />
      )}

      {modal?.kind === 'return' && (
        <RecordReturnDialog
          item={modal.item}
          onClose={() => setModal(null)}
          onDone={(msg) => {
            toast({ body: msg });
            setModal(null);
            load();
          }}
        />
      )}
    </Page>
  );
}

function MarkBatchPaidDialog({
  batch,
  onClose,
  onDone,
}: {
  batch: NachaBatchSummary;
  onClose: () => void;
  onDone: (message: string) => void;
}) {
  const today = new Date().toISOString().slice(0, 10) as ISODate;
  const [settledOn, setSettledOn] = useState<string>(today);
  const [token, setToken] = useState<string | null>(null);
  const [summary, setSummary] = useState<{ settled_count: number; settled_cents: number; already_returned_count: number } | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [loading, setLoading] = useState(true);
  const [submitting, setSubmitting] = useState(false);

  useEffect(() => {
    let active = true;
    setLoading(true);
    setError(null);
    preview<{ settled_count: number; settled_cents: number; already_returned_count: number }>(
      'nacha.batch_mark_paid',
      { batch_id: batch.id, settled_on: settledOn },
    )
      .then((p) => {
        if (!active) return;
        setSummary(p.result);
        setToken(p.confirm_token ?? null);
        setLoading(false);
      })
      .catch((e) => {
        if (!active) return;
        setError(e instanceof Error ? e.message : String(e));
        setLoading(false);
      });
    return () => {
      active = false;
    };
  }, [batch.id, settledOn]);

  async function confirm() {
    if (!token) return;
    setSubmitting(true);
    setError(null);
    try {
      const res = await run<{ settled_count: number }>(
        'nacha.batch_mark_paid',
        { batch_id: batch.id, settled_on: settledOn },
        token,
      );
      onDone(`Marked ${res.result.settled_count} ${res.result.settled_count === 1 ? 'bill' : 'bills'} paid`);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
      setSubmitting(false);
    }
  }

  return (
    <Dialog isOpen onOpenChange={(open) => !open && !submitting && onClose()} width={480} purpose="form">
      <DialogHeader
        title="Mark batch paid"
        subtitle={batch.filename}
        onOpenChange={(open) => !open && !submitting && onClose()}
      />
      <VStack gap={4} padding={4}>
        <Banner
          status="info"
          title="Records bank settlement only"
          description="This records that your bank settled the uploaded NACHA file. Payvy does not initiate transfers. Opted-in vendors will receive remittance emails."
        />
        <DateInput label="Settlement date" value={settledOn as ISODate} onChange={(v) => setSettledOn(v ?? today)} />
        {loading && <Spinner label="Checking batch" />}
        {error && <Banner status="error" title={error} />}
        {!loading && summary && (
          <Text>
            Will mark <strong>{summary.settled_count}</strong> {summary.settled_count === 1 ? 'bill' : 'bills'} paid for{' '}
            <strong>{money(summary.settled_cents)}</strong>
            {summary.already_returned_count > 0 ? ` (${summary.already_returned_count} already recorded as returned)` : ''}.
          </Text>
        )}
        <HStack gap={2} hAlign="end">
          <Button label="Cancel" variant="ghost" isDisabled={submitting} onClick={onClose} />
          <Button
            label={submitting ? 'Saving…' : 'Confirm batch paid'}
            variant="primary"
            isDisabled={loading || submitting || !token || !!error}
            onClick={confirm}
          />
        </HStack>
      </VStack>
    </Dialog>
  );
}

function CancelBatchDialog({
  batch,
  onClose,
  onDone,
}: {
  batch: NachaBatchSummary;
  onClose: () => void;
  onDone: (message: string) => void;
}) {
  const [reason, setReason] = useState('');
  const [confirmedNotUploaded, setConfirmedNotUploaded] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [submitting, setSubmitting] = useState(false);

  const needsConfirm = batch.download_count > 0;
  const ready = reason.trim().length > 0 && (!needsConfirm || confirmedNotUploaded);

  async function confirmCancel() {
    if (!ready) return;
    setSubmitting(true);
    setError(null);
    try {
      const input = {
        batch_id: batch.id,
        reason: reason.trim(),
        confirmed_not_uploaded: confirmedNotUploaded,
      };
      const p = await preview('nacha.batch_cancel', input);
      await run('nacha.batch_cancel', input, p.confirm_token);
      onDone(`Cancelled ${batch.filename} and reopened its bills`);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
      setSubmitting(false);
    }
  }

  return (
    <Dialog isOpen onOpenChange={(open) => !open && !submitting && onClose()} width={500} purpose="form">
      <DialogHeader
        title="Cancel NACHA batch"
        subtitle={batch.filename}
        onOpenChange={(open) => !open && !submitting && onClose()}
      />
      <VStack gap={4} padding={4}>
        {needsConfirm && (
          <Banner
            status="warning"
            title={`This file was downloaded ${batch.download_count} ${batch.download_count === 1 ? 'time' : 'times'}`}
            description="Cancelling reopens every included bill. If the file was already uploaded to your bank, cancelling could result in paying those bills twice."
          />
        )}
        <TextInput
          label="Reason for cancellation"
          isRequired
          placeholder="e.g. Wrong effective date; regenerating before upload"
          value={reason}
          onChange={setReason}
        />
        {needsConfirm && (
          <CheckboxInput
            label="I confirm this file was not uploaded to the bank"
            value={confirmedNotUploaded}
            onChange={setConfirmedNotUploaded}
          />
        )}
        {error && <Banner status="error" title={error} />}
        <HStack gap={2} hAlign="end">
          <Button label="Keep batch" variant="ghost" isDisabled={submitting} onClick={onClose} />
          <Button
            label={submitting ? 'Cancelling…' : 'Cancel batch'}
            variant="destructive"
            isDisabled={!ready || submitting}
            onClick={confirmCancel}
          />
        </HStack>
      </VStack>
    </Dialog>
  );
}

function RecordReturnDialog({
  item,
  onClose,
  onDone,
}: {
  item: BatchPaymentItem;
  onClose: () => void;
  onDone: (message: string) => void;
}) {
  const [returnCode, setReturnCode] = useState('R01');
  const [reason, setReason] = useState('');
  const [error, setError] = useState<string | null>(null);
  const [submitting, setSubmitting] = useState(false);

  const ready = returnCode.trim().length > 0 && reason.trim().length > 0;

  async function confirmReturn() {
    if (!ready) return;
    setSubmitting(true);
    setError(null);
    try {
      const input = {
        payment_id: item.payment.id,
        return_code: returnCode.trim().toUpperCase(),
        reason: reason.trim(),
      };
      const p = await preview('nacha.payment_return', input);
      await run('nacha.payment_return', input, p.confirm_token);
      onDone(`Recorded return ${input.return_code} and reopened ${item.invoice_number ?? 'bill'}`);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
      setSubmitting(false);
    }
  }

  return (
    <Dialog isOpen onOpenChange={(open) => !open && !submitting && onClose()} width={480} purpose="form">
      <DialogHeader
        title="Record ACH return"
        subtitle={`${item.vendor_name ?? 'Vendor'} · ${item.invoice_number ?? ''} · ${money(item.payment.amount_cents)}`}
        onOpenChange={(open) => !open && !submitting && onClose()}
      />
      <VStack gap={4} padding={4}>
        <Text type="supporting">
          Only this bill will be reopened for release. Other payments in the batch are unaffected.
        </Text>
        <TextInput
          label="Return code"
          isRequired
          placeholder="R01, R03, R04…"
          value={returnCode}
          onChange={setReturnCode}
        />
        <TextInput
          label="Reason"
          isRequired
          placeholder="e.g. No Account / Unable to Locate Account"
          value={reason}
          onChange={setReason}
        />
        {error && <Banner status="error" title={error} />}
        <HStack gap={2} hAlign="end">
          <Button label="Cancel" variant="ghost" isDisabled={submitting} onClick={onClose} />
          <Button
            label={submitting ? 'Recording…' : 'Record return'}
            variant="destructive"
            isDisabled={!ready || submitting}
            onClick={confirmReturn}
          />
        </HStack>
      </VStack>
    </Dialog>
  );
}
