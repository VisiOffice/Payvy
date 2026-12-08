import { useEffect, useState } from 'react';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { HStack } from '@astryxdesign/core/HStack';
import { Link } from '@astryxdesign/core/Link';
import { Text } from '@astryxdesign/core/Text';
import { VStack } from '@astryxdesign/core/VStack';
import { run } from '../api/client';
import { date, money } from '../money';
import { useCan } from '../permissions';
import { describePages } from '../documents/pages';
import { RecordCredit, type CreditVendor } from './RecordCredit';
import type { Credit, CreditDraft } from './types';

export function DocumentCredits({ documentId, drafts, vendors, vendorId }: {
  documentId: string; drafts: CreditDraft[]; vendors: CreditVendor[]; vendorId?: string;
}) {
  const can = useCan();
  const [editing, setEditing] = useState<CreditDraft>();
  const [recorded, setRecorded] = useState<Credit[]>([]);
  const [error, setError] = useState('');
  const [lookup, setLookup] = useState<{ vendor_id?: string }>({});
  const readable = can('credit.list');
  useEffect(() => {
    if (!readable) return;
    let current = true;
    async function read() {
      // A person can correct both the vendor and the number. On reopening,
      // only the document ID reliably identifies all the recorded memos.
      const { result } = await run<{ credits: Credit[] }>('credit.list', lookup);
      if (current) {
        const found = result.credits.filter(c => c.document_id === documentId);
        setRecorded(previous => lookup.vendor_id
          ? [...previous.filter(c => c.vendor_id !== lookup.vendor_id), ...found]
          : found);
        setError('');
      }
    }
    read().catch(e => { if (current) setError(e.message); });
    return () => { current = false; };
  }, [documentId, readable, lookup]);
  return <VStack gap={2}>
    {drafts.map((draft, i) => <HStack key={i} gap={2} vAlign="center" wrap="wrap">
      <Text>{[draft.credit_number || 'Credit memo', draft.credit_date && date(draft.credit_date),
        draft.amount_cents != null && money(draft.amount_cents), draft.names_invoice_number && `Invoice ${draft.names_invoice_number}`,
        draft.pages.length > 0 && describePages(draft.pages)].filter(Boolean).join(' · ')}</Text>
      {can('credit.create') && <Button label="Record credit" size="sm" onClick={() => setEditing(draft)} />}
    </HStack>)}
    {recorded.map(c => <Text key={c.id}>
      Recorded as <Link href={`/vendors/${c.vendor_id}#credits`}>{c.credit_number} · {vendors.find(v => v.id === c.vendor_id)?.name ?? 'Vendor credits'}</Link>
      {c.voided_at && ' · Voided'}
    </Text>)}
    {error && <Banner status="error" title={error} />}
    {editing && can('credit.create') && <RecordCredit vendors={vendors} vendorId={vendorId} draft={editing} documentId={documentId}
      onClose={() => setEditing(undefined)} onRecorded={credit => { setEditing(undefined); setLookup({ vendor_id: credit.vendor_id }); }} />}
  </VStack>;
}
