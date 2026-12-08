import { useEffect, useState } from 'react';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { DateInput, type DateInputProps } from '@astryxdesign/core/DateInput';
import { Dialog, DialogHeader } from '@astryxdesign/core/Dialog';
import { HStack } from '@astryxdesign/core/HStack';
import { Link } from '@astryxdesign/core/Link';
import { Selector } from '@astryxdesign/core/Selector';
import { Text } from '@astryxdesign/core/Text';
import { TextInput } from '@astryxdesign/core/TextInput';
import { VStack } from '@astryxdesign/core/VStack';
import { run } from '../api/client';
import { cents, date as formatDate, dollars, money } from '../money';
import { useCan } from '../permissions';
import { useSession } from '../session';
import { expectCreditBillMatch } from './billMatch';
import { CreditedDisputeWarning } from './BillCredits';
import type { Credit, CreditDraft } from './types';

export interface CreditVendor { id: string; name: string }

interface BillPage { bills: ListedBill[]; next_cursor: string | null }

interface ListedBill {
  bill: { id: string; invoice_number: string; invoice_date: string; released_at: string | null };
  payable_cents: number;
  credited_dispute: boolean;
}

// Match payvy_domain::bills::invoice_key, including zeros at the start of each digit run.
function invoiceKey(number: string) {
  const key = number.replace(/[0-9]+/g, digits => digits.replace(/^0+/, ''))
    .replace(/[^\p{Alphabetic}\p{N}]/gu, '').toUpperCase();
  return key || (number.includes('0') ? '0' : '');
}

export function RecordCredit({ vendors, vendorId, documentId, draft, onClose, onRecorded }: {
  vendors: CreditVendor[];
  vendorId?: string;
  documentId?: string;
  draft?: CreditDraft;
  onClose: () => void;
  onRecorded: (credit: Credit) => void;
}) {
  const { me } = useSession();
  const mayApply = useCan()('credit.apply');
  const [vendor, setVendor] = useState(vendorId ?? '');
  const [number, setNumber] = useState(draft?.credit_number ?? '');
  const [date, setDate] = useState(draft ? draft.credit_date ?? '' : me.today);
  const [amount, setAmount] = useState(draft?.amount_cents == null ? '' : dollars(draft.amount_cents));
  const [invoice, setInvoice] = useState(draft?.names_invoice_number ?? '');
  const [list, setList] = useState<{ vendor: string; bills: ListedBill[]; error?: string }>();
  const [choice, setChoice] = useState<string>();
  const [busy, setBusy] = useState(false);
  const [refused, setRefused] = useState<{ credit: Credit; bill: string; reason: string }>();
  const [error, setError] = useState('');
  useEffect(() => {
    if (!mayApply || !vendor) return;
    let current = true;
    async function load() {
      const bills: ListedBill[] = [];
      let cursor: string | undefined;
      do {
        const { result }: { result: BillPage } = await run<BillPage>('bill.list', { vendor_id: vendor, state: 'open', limit: 500, cursor });
        if (!current) return;
        bills.push(...result.bills.filter(row => !row.bill.released_at));
        cursor = result.next_cursor ?? undefined;
      } while (cursor);
      setList({ vendor, bills });
    }
    load().catch(e => { if (current) setList({ vendor, bills: [], error: e.message }); });
    return () => { current = false; };
  }, [mayApply, vendor]);

  const available = mayApply && list?.vendor === vendor ? list : undefined;
  const key = invoiceKey(invoice);
  const matches = key ? available?.bills.filter(row => invoiceKey(row.bill.invoice_number) === key) : [];
  const selected = choice === undefined && matches?.length === 1
    ? matches[0] : available?.bills.find(row => row.bill.id === choice);
  const value = cents(amount);
  const applying = selected && value != null ? Math.min(value, selected.payable_cents - 1) : 0;
  const loading = mayApply && !!vendor && !available;
  const valid = vendor && number.trim() && date && value != null && value > 0 && Number.isSafeInteger(value)
    && !loading && (!selected || applying > 0);

  function close() {
    if (busy) return;
    if (refused) onRecorded(refused.credit);
    else onClose();
  }

  async function record() {
    if (!valid || value == null || busy || refused) return;
    setBusy(true);
    setError('');
    try {
      const { result } = await run<{ credit: Credit }>('credit.create', {
        vendor_id: vendor, credit_number: number.trim(), credit_date: date, amount_cents: value,
        ...(invoice.trim() ? { names_invoice_number: invoice.trim() } : {}),
        ...(documentId ? { document_id: documentId } : {}),
      });
      if (selected) {
        try {
          await run('credit.apply', { credit_id: result.credit.id, bill_id: selected.bill.id,
            amount_cents: applying, request_id: crypto.randomUUID() });
          expectCreditBillMatch(selected.bill.id);
        } catch (e) {
          setRefused({ credit: result.credit, bill: selected.bill.id, reason: e instanceof Error ? e.message : String(e) });
          return;
        }
      }
      onRecorded(result.credit);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally { setBusy(false); }
  }

  return <Dialog isOpen width={480} purpose="form" onOpenChange={open => !open && close()}>
    <DialogHeader title="Record credit" onOpenChange={open => !open && close()} />
    {refused ? <VStack padding={4} gap={3}>
      <Text>Credit {refused.credit.credit_number} was recorded.</Text>
      <Banner status="error" title={refused.reason} />
      <HStack gap={2} hAlign="end"><Link href={`/bills/${refused.bill}`} onClick={() => expectCreditBillMatch(refused.bill)}>Open bill</Link>
        <Button label="Done" onClick={close} /></HStack>
    </VStack> : <VStack padding={4} gap={3}>
      <Selector label="Vendor" value={vendor || undefined} placeholder="Choose a vendor" hasSearch isDisabled={busy}
        options={vendors.map(v => ({ value: v.id, label: v.name }))} onChange={id => { if (vendor !== id) { setVendor(id); setList(undefined); setChoice(undefined); } }} />
      <TextInput label="Credit number" isDisabled={busy} isRequired value={number} onChange={setNumber} />
      <DateInput label="Credit date" isDisabled={busy} isRequired format="date" value={(date || undefined) as DateInputProps['value']}
        onChange={v => setDate(v ?? '')} />
      <TextInput label="Amount" isDisabled={busy} isRequired value={amount} onChange={setAmount} placeholder="0.00" />
      {available?.error && <Banner status="error" title="Couldn't load bills" description={available.error} />}
      {!!available?.bills.length && <>
        <Selector label="Apply to a bill (optional)" value={selected?.bill.id ?? 'none'} isDisabled={busy}
          options={[{ value: 'none', label: "Don't apply yet" }, ...available.bills.map(({ bill, payable_cents }) => ({
            value: bill.id, label: `${bill.invoice_number} · ${formatDate(bill.invoice_date)} · ${money(payable_cents)} payable`,
          }))]} onChange={id => {
            setChoice(id);
            const picked = available.bills.find(row => row.bill.id === id);
            if (picked && !invoice.trim()) setInvoice(picked.bill.invoice_number);
          }} />
        {selected?.credited_dispute && <CreditedDisputeWarning />}
        {selected && selected.payable_cents <= 1 && <Text>At least one cent must remain payable.</Text>}
        {selected && value != null && applying > 0 && <Text>
          Applies {money(applying)} to invoice {selected.bill.invoice_number}; it will pay {money(selected.payable_cents - applying)}.
          {value > applying && ` ${money(value - applying)} stays as unused credit.`}
        </Text>}
      </>}
      <TextInput label="Invoice number named on credit (optional)" isDisabled={busy} value={invoice} onChange={v => { setInvoice(v); setChoice(undefined); }} />
      {error && <Banner status="error" title={error} />}
      <HStack gap={2} hAlign="end">
        <Button label="Cancel" variant="ghost" isDisabled={busy} onClick={close} />
        <Button label={selected ? 'Record and apply' : 'Record credit'} variant="primary" isDisabled={!valid || busy} clickAction={record} />
      </HStack>
    </VStack>}
  </Dialog>;
}
