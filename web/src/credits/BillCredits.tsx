import { useEffect, useState } from 'react';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { Card } from '@astryxdesign/core/Card';
import { Dialog, DialogHeader } from '@astryxdesign/core/Dialog';
import { HStack } from '@astryxdesign/core/HStack';
import { Selector } from '@astryxdesign/core/Selector';
import { Spinner } from '@astryxdesign/core/Spinner';
import { Text } from '@astryxdesign/core/Text';
import { TextInput } from '@astryxdesign/core/TextInput';
import { VStack } from '@astryxdesign/core/VStack';
import { run } from '../api/client';
import { cents, dollars, money } from '../money';
import { useCan } from '../permissions';
import type { BillCredits, Credit } from './types';

export function CreditCard({ detail, onApply, onChanged }: {
  detail: BillCredits & { bill: { id: string; vendor_id: string } };
  onApply: () => void;
  onChanged: () => void;
}) {
  const can = useCan();
  const unused = detail.vendor_unapplied_credit_cents;
  const removable = unused != null && can('credit.unapply');
  const [memos, setMemos] = useState<Credit[]>();
  const [error, setError] = useState('');
  useEffect(() => {
    setMemos(undefined);
    setError('');
    if (!removable || !detail.credits?.length) return;
    let current = true;
    // bill.get has the applied amounts. credit.list also identifies each application.
    run<{ credits: Credit[] }>('credit.list', { vendor_id: detail.bill.vendor_id }).then(
      r => { if (current) setMemos(r.result.credits); },
      e => { if (current) setError(e.message); },
    );
    return () => { current = false; };
  }, [detail, removable]);

  async function remove(id: string) {
    try {
      await run('credit.unapply', { application_id: id });
      onChanged();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  }
  const applied = memos && removable
    ? memos.flatMap(c => c.applications.filter(a => a.bill_id === detail.bill.id)
      .map(a => ({ id: a.id, credit_number: c.credit_number, amount_cents: a.amount_cents })))
    : detail.credits?.map(c => ({ ...c, id: null })) ?? [];
  return <>
    {applied.length > 0 && <Card><VStack gap={2}>
      <Text weight="semibold">Applied credits</Text>
      {applied.map((a, index) => <HStack key={a.id ?? index} gap={2} vAlign="center" hAlign="between">
        <Text>{a.credit_number} · {money(a.amount_cents)}</Text>
        {a.id && <Button label="Remove" variant="ghost" size="sm" clickAction={() => remove(a.id!)} />}
      </HStack>)}
    </VStack></Card>}
    {unused != null && unused > 0 && <Banner status="info" title={`This vendor has ${money(unused)} in unused credit`}
      endContent={can('credit.apply') && <Button label="Apply credit" size="sm" onClick={onApply} />} />}
    {error && <Banner status="error" title={error} />}
  </>;
}

export function CreditedDisputeWarning() {
  return <Banner status="warning" title="A dispute on this bill was closed as credited"
        description="Applying a credit for the same charge would reduce this bill twice." />;
}

export function ApplyCredit({ billId, vendorId, payable, suggested, creditedDispute, onClose, onDone }: {
  billId: string; vendorId: string; payable: number; suggested: BillCredits['suggested_credits']; creditedDispute: boolean;
  onClose: () => void; onDone: () => void;
}) {
  const [requestId] = useState(() => crypto.randomUUID());
  const [credits, setCredits] = useState<Credit[]>();
  const [selected, setSelected] = useState('');
  const [amount, setAmount] = useState('');
  const [error, setError] = useState('');
  const namesInvoice = (c: Credit) => suggested?.some(s => s.credit_id === c.id);
  function choose(credit: Credit) {
    setSelected(credit.id);
    setAmount(dollars(Math.min(credit.remaining_cents, payable - 1)));
  }
  useEffect(() => {
    let current = true;
    run<{ credits: Credit[] }>('credit.list', { vendor_id: vendorId, open_only: true }).then(
      r => {
        if (!current) return;
        const sorted = r.result.credits.sort((a, b) => Number(!!namesInvoice(b)) - Number(!!namesInvoice(a)));
        setCredits(sorted);
        if (sorted[0]) choose(sorted[0]);
      },
      e => { if (current) setError(e.message); },
    );
    return () => { current = false; };
  }, [vendorId, payable, suggested]);
  const value = cents(amount);
  async function apply() {
    if (!value) return;
    try {
      await run('credit.apply', { bill_id: billId, credit_id: selected, amount_cents: value, request_id: requestId });
      onDone();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  }
  return <Dialog isOpen width={480} purpose="form" onOpenChange={open => !open && onClose()}>
    <DialogHeader title="Apply credit" onOpenChange={open => !open && onClose()} />
    <VStack gap={3} padding={4}>
      {creditedDispute && <CreditedDisputeWarning />}
      {!credits && !error && <Spinner label="Loading credits" />}
      {credits?.length === 0 && <Text>No unused credit remains.</Text>}
      {!!credits?.length && <>
        <Selector label="Credit" value={selected} onChange={id => choose(credits.find(c => c.id === id)!)}
          options={credits.map(c => ({ value: c.id, label: `${c.credit_number} · ${money(c.remaining_cents)} remaining${namesInvoice(c) ? ' · Names this invoice' : ''}` }))} />
        <TextInput label="Amount to apply" value={amount} onChange={setAmount} description={`Payable before credit: ${money(payable)}`} />
      </>}
      {error && <Banner status="error" title={error} />}
      <HStack gap={2} hAlign="end"><Button label="Cancel" variant="ghost" onClick={onClose} />
        <Button label="Apply credit" variant="primary" isDisabled={!selected || !value || !Number.isSafeInteger(value)} clickAction={apply} />
      </HStack>
    </VStack>
  </Dialog>;
}
