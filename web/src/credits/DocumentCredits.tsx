import { useState } from 'react';
import { Button } from '@astryxdesign/core/Button';
import { HStack } from '@astryxdesign/core/HStack';
import { Link } from '@astryxdesign/core/Link';
import { Text } from '@astryxdesign/core/Text';
import { VStack } from '@astryxdesign/core/VStack';
import type { Doc } from '../documents/types';
import { date, money } from '../money';
import { useCan } from '../permissions';
import { describePages } from '../documents/pages';
import { RecordCredit, type CreditVendor } from './RecordCredit';
import { invoiceKey, type CreditDraft } from './types';

export function DocumentCredits({ documentId, drafts, vendors, vendorId, recorded, onRecorded }: {
  recorded: Doc['recorded_credits']; onRecorded: () => void;
  documentId: string; drafts: CreditDraft[]; vendors: CreditVendor[]; vendorId?: string;
}) {
  const can = useCan();
  const [editing, setEditing] = useState<CreditDraft>();
  const liveKeys = new Set(recorded.filter(c => !c.voided_at).map(c => invoiceKey(c.credit_number)));
  const pending = drafts.filter(draft => !liveKeys.has(invoiceKey(draft.credit_number ?? '')));
  return <VStack gap={2}>
    {pending.map((draft, i) => <HStack key={i} gap={2} vAlign="center" wrap="wrap">
      <Text>{[draft.credit_number || 'Credit memo', draft.credit_date && date(draft.credit_date),
        draft.amount_cents != null && money(draft.amount_cents), draft.names_invoice_number && `Invoice ${draft.names_invoice_number}`,
        draft.pages.length > 0 && describePages(draft.pages)].filter(Boolean).join(' · ')}</Text>
      {can('credit.create') && <Button label="Record credit" size="sm" onClick={() => setEditing(draft)} />}
    </HStack>)}
    {recorded.map(c => <Text key={c.id}>
      Recorded as <Link href={`/vendors/${c.vendor_id}#credits`}>credit {c.credit_number}</Link>
      {c.voided_at && ' · Voided'}
    </Text>)}
    {editing && can('credit.create') && <RecordCredit vendors={vendors} vendorId={vendorId} draft={editing} documentId={documentId}
      onClose={() => setEditing(undefined)} onRecorded={() => { setEditing(undefined); onRecorded(); }} />}
  </VStack>;
}
