// Disputing part of a bill on its page: the dispute card, the
// "Pay a different amount" action, and closing a dispute. The bill
// keeps the invoiced amount; Payvy pays the rest.
import { useState } from 'react';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { Card } from '@astryxdesign/core/Card';
import { Dialog, DialogHeader } from '@astryxdesign/core/Dialog';
import { HStack } from '@astryxdesign/core/HStack';
import { Link } from '@astryxdesign/core/Link';
import { Selector } from '@astryxdesign/core/Selector';
import { Text } from '@astryxdesign/core/Text';
import { TextArea } from '@astryxdesign/core/TextArea';
import { TextInput } from '@astryxdesign/core/TextInput';
import { VStack } from '@astryxdesign/core/VStack';
import { run } from '../api/client';
import { cents, date, dollars, money } from '../money';
import { Allowed } from '../permissions';

export interface Dispute {
  id: string;
  disputed_cents: number;
  reason: string;
  vendor_note: string | null;
  evidence_document_id: string | null;
  status: 'open' | 'closed';
  outcome: string | null;
  note: string | null;
  opened_by: string;
  opened_at: string;
  closed_by: string | null;
  closed_at: string | null;
}

// How a person closes a dispute. A corrected invoice closes it by
// itself when it is accepted on the bill.
const OUTCOME_LABEL: Record<string, string> = {
  withdrawn: 'Withdrawn (the full amount is owed again)',
  credited: 'Credited (the vendor issued a credit)',
  written_off: 'Written off (the vendor let it go)',
};

const CLOSED_AS: Record<string, string> = {
  withdrawn: 'withdrawn',
  corrected: 'a corrected invoice was accepted',
  credited: 'credited by the vendor',
  written_off: 'written off',
};

export function DisputeCard({ dispute, invoiced, documents, onChanged }: {
  dispute: Dispute | null;
  invoiced: number;
  documents: { id: string; filename: string }[];
  onChanged: () => void;
}) {
  const [closing, setClosing] = useState(false);
  const [outcome, setOutcome] = useState('withdrawn');
  const [note, setNote] = useState('');
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  if (!dispute) return null;
  const evidence = documents.find((d) => d.id === dispute.evidence_document_id);
  const needsNote = outcome === 'credited' || outcome === 'written_off';

  async function close() {
    setBusy(true);
    setError(null);
    try {
      await run('bill.dispute_close', {
        dispute_id: dispute!.id, outcome: outcome as 'withdrawn' | 'credited' | 'written_off',
        ...(note.trim() ? { note: note.trim() } : {}),
      });
      setClosing(false);
      onChanged();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  }

  return (
    <Card>
      <VStack gap={3}>
        <Text weight="semibold">{dispute.status === 'open' ? 'Part of this bill is disputed' : 'Dispute closed'}</Text>
        <Text>
          {money(dispute.disputed_cents)} of {money(invoiced)} withheld
        </Text>
        <Text type="supporting">Internal. The vendor never sees this: {dispute.reason}</Text>
        {dispute.vendor_note ? (
          <Text>Shown to the vendor: {dispute.vendor_note}</Text>
        ) : (
          <Text type="supporting">The vendor sees only the amount withheld.</Text>
        )}
        <Text type="supporting">
          Opened by {dispute.opened_by} on {date(dispute.opened_at)}
          {dispute.status === 'closed' && dispute.outcome
            ? ` · closed by ${dispute.closed_by} on ${date(dispute.closed_at)}: ${CLOSED_AS[dispute.outcome] ?? dispute.outcome}${dispute.note ? ` — ${dispute.note}` : ''}`
            : ''}
        </Text>
        {evidence && <Link href={`/documents/${evidence.id}`}>Evidence: {evidence.filename}</Link>}
        {dispute.status === 'open' && !closing && (
          <Allowed command="bill.dispute_close">
            <HStack><Button label="Close the dispute…" variant="secondary" size="sm" onClick={() => setClosing(true)} /></HStack>
          </Allowed>
        )}
        {closing && (
          <VStack gap={3}>
            <Selector label="How it was settled" value={outcome} onChange={setOutcome}
              options={Object.entries(OUTCOME_LABEL).map(([value, label]) => ({ value, label }))} />
            {outcome === 'withdrawn' && (
              <Text type="supporting">The full amount is owed again. If the bill was already paid short, a new bill is created for the rest.</Text>
            )}
            <TextInput label={needsNote ? 'Note (required)' : 'Note (optional)'} value={note} onChange={setNote} />
            {error && <Banner status="error" title={error} />}
            <HStack gap={2} hAlign="end">
              <Button label="Cancel" variant="ghost" onClick={() => setClosing(false)} />
              <Button label="Close dispute" variant="primary" isDisabled={busy || (needsNote && !note.trim())} clickAction={close} />
            </HStack>
          </VStack>
        )}
      </VStack>
    </Card>
  );
}

export function DisputeDialog({ billId, invoiced, payableNow, documents, onClose, onDone }: {
  billId: string;
  invoiced: number;
  payableNow: number;
  documents: { id: string; filename: string }[];
  onClose: () => void;
  onDone: () => void;
}) {
  const [pay, setPay] = useState(dollars(payableNow));
  const [reason, setReason] = useState('');
  const [vendorNote, setVendorNote] = useState('');
  const [evidence, setEvidence] = useState<string | undefined>();
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const payCents = cents(pay);
  const withheld = payCents == null ? null : payableNow - payCents;
  const valid = payCents != null && withheld != null && withheld > 0 && withheld < payableNow && reason.trim().length > 0;

  async function submit() {
    setBusy(true);
    setError(null);
    try {
      await run('bill.dispute', {
        bill_id: billId, disputed_cents: withheld!, reason: reason.trim(),
        ...(vendorNote.trim() ? { vendor_note: vendorNote.trim() } : {}),
        ...(evidence ? { evidence_document_id: evidence } : {}),
      });
      onDone();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  }

  return (
    <Dialog isOpen onOpenChange={(open) => !open && onClose()} width={480} purpose="form">
      <DialogHeader title="Pay a different amount" subtitle={`Invoiced ${money(invoiced)}`} onOpenChange={(open) => !open && onClose()} />
      <VStack gap={4} padding={4}>
        <TextInput label="Amount to pay" value={pay} onChange={setPay} description="What Payvy will pay; the rest is withheld as disputed." />
        {withheld != null && withheld > 0 && (
          <Text type="supporting">Withheld as disputed: {money(withheld)}</Text>
        )}
        <TextInput label="Reason (required)" value={reason} onChange={setReason}
          description="Internal. The vendor never sees this." />
        <TextArea label="Note for the vendor" isOptional value={vendorNote} onChange={setVendorNote}
          description="Shown to the vendor with the amount withheld. Leave it blank and the vendor sees only the amount." />
        {documents.length > 0 && (
          <Selector label="Evidence (optional)" value={evidence ?? ''} onChange={(v) => setEvidence(v || undefined)}
            options={[{ value: '', label: 'None' }, ...documents.map((d) => ({ value: d.id, label: d.filename }))]} />
        )}
        {error && <Banner status="error" title={error} />}
        <HStack gap={2} hAlign="end">
          <Button label="Cancel" variant="ghost" onClick={onClose} />
          <Button label="Dispute this amount" variant="primary" isDisabled={busy || !valid} clickAction={submit} />
        </HStack>
      </VStack>
    </Dialog>
  );
}
