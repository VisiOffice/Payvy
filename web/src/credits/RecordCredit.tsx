import { useState } from 'react';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { DateInput, type DateInputProps } from '@astryxdesign/core/DateInput';
import { Dialog, DialogHeader } from '@astryxdesign/core/Dialog';
import { HStack } from '@astryxdesign/core/HStack';
import { Selector } from '@astryxdesign/core/Selector';
import { TextInput } from '@astryxdesign/core/TextInput';
import { VStack } from '@astryxdesign/core/VStack';
import { run } from '../api/client';
import { cents, dollars } from '../money';
import { useSession } from '../session';
import type { Credit, CreditDraft } from './types';

export interface CreditVendor { id: string; name: string }

export function RecordCredit({ vendors, vendorId, documentId, draft, onClose, onRecorded }: {
  vendors: CreditVendor[];
  vendorId?: string;
  documentId?: string;
  draft?: CreditDraft;
  onClose: () => void;
  onRecorded: (credit: Credit) => void;
}) {
  const { me } = useSession();
  const [vendor, setVendor] = useState(vendorId ?? '');
  const [number, setNumber] = useState(draft?.credit_number ?? '');
  const [date, setDate] = useState(draft ? draft.credit_date ?? '' : me.today);
  const [amount, setAmount] = useState(draft?.amount_cents == null ? '' : dollars(draft.amount_cents));
  const [invoice, setInvoice] = useState(draft?.names_invoice_number ?? '');
  const [error, setError] = useState('');
  const value = cents(amount);
  const valid = vendor && number.trim() && date && value != null && value > 0 && Number.isSafeInteger(value);

  async function record() {
    if (!valid || value == null) return;
    setError('');
    try {
      const { result } = await run<{ credit: Credit }>('credit.create', {
        vendor_id: vendor, credit_number: number.trim(), credit_date: date, amount_cents: value,
        ...(invoice.trim() ? { names_invoice_number: invoice.trim() } : {}),
        ...(documentId ? { document_id: documentId } : {}),
      });
      onRecorded(result.credit);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  }

  return <Dialog isOpen width={480} purpose="form" onOpenChange={open => !open && onClose()}>
    <DialogHeader title="Record credit" onOpenChange={open => !open && onClose()} />
    <VStack padding={4} gap={3}>
      <Selector label="Vendor" value={vendor || undefined} placeholder="Choose a vendor" hasSearch
        options={vendors.map(v => ({ value: v.id, label: v.name }))} onChange={setVendor} />
      <TextInput label="Credit number" isRequired value={number} onChange={setNumber} />
      <DateInput label="Credit date" isRequired format="date" value={(date || undefined) as DateInputProps['value']}
        onChange={v => setDate(v ?? '')} />
      <TextInput label="Amount" isRequired value={amount} onChange={setAmount} placeholder="0.00" />
      <TextInput label="Invoice number named on credit (optional)" value={invoice} onChange={setInvoice} />
      {error && <Banner status="error" title={error} />}
      <HStack gap={2} hAlign="end">
        <Button label="Cancel" variant="ghost" onClick={onClose} />
        <Button label="Record credit" variant="primary" isDisabled={!valid} clickAction={record} />
      </HStack>
    </VStack>
  </Dialog>;
}
