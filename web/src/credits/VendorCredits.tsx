import { useEffect, useState } from 'react';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { Card } from '@astryxdesign/core/Card';
import { Dialog, DialogHeader } from '@astryxdesign/core/Dialog';
import { Heading } from '@astryxdesign/core/Heading';
import { HStack } from '@astryxdesign/core/HStack';
import { Link } from '@astryxdesign/core/Link';
import { Text } from '@astryxdesign/core/Text';
import { TextInput } from '@astryxdesign/core/TextInput';
import { VStack } from '@astryxdesign/core/VStack';
import { preview, run } from '../api/client';
import { date, money } from '../money';
import { useCan } from '../permissions';
import { RecordCredit, type CreditVendor } from './RecordCredit';
import type { Credit } from './types';

export function VendorCredits({ vendor, bills, onChanged }: {
  vendor: CreditVendor;
  bills?: { bill: { id: string; invoice_number: string } }[] | null;
  onChanged?: () => void;
}) {
  const can = useCan();
  useEffect(() => {
    if (window.location.hash === '#credits') document.getElementById('credits')?.scrollIntoView();
  }, [vendor.id]);
  const [credits, setCredits] = useState<Credit[]>();
  const [error, setError] = useState('');
  const [record, setRecord] = useState(false);
  const [voiding, setVoiding] = useState<Credit>();
  const [revision, setRevision] = useState(0);
  useEffect(() => {
    let current = true;
    run<{ credits: Credit[] }>('credit.list', { vendor_id: vendor.id }).then(
      r => { if (current) { setCredits(r.result.credits); setError(''); } },
      e => { if (current) setError(e.message); },
    );
    return () => { current = false; };
  }, [vendor.id, revision]);
  function changed() {
    setRecord(false);
    setVoiding(undefined);
    setRevision(n => n + 1);
    onChanged?.();
  }
  return <section id="credits" aria-label="Credits"><VStack gap={3}>
    <HStack hAlign="between" vAlign="center">
      <Heading level={2}>Credits</Heading>
      {can('credit.create') && <Button label="Record credit" variant="secondary" size="sm" onClick={() => setRecord(true)} />}
    </HStack>
    {error && <Banner status="error" title={error} />}
    {credits?.length === 0 && <Card><Text type="supporting">No credits recorded.</Text></Card>}
    {credits?.map(c => <Card key={c.id}><VStack gap={2}>
      <HStack hAlign="between" vAlign="center">
        <Text weight="semibold">{c.credit_number} · {date(c.credit_date)}</Text>
        {!c.voided_at && can('credit.void') && <Button label="Void" size="sm" variant="ghost" onClick={() => setVoiding(c)} />}
      </HStack>
      <Text>{money(c.amount_cents)} · {money(c.applied_cents)} applied · {money(c.remaining_cents)} remaining</Text>
      {c.voided_at && <Text type="supporting">Voided {date(c.voided_at)} · {c.void_reason}</Text>}
      {c.applications.map(a => {
        const invoice = bills?.find(row => row.bill.id === a.bill_id)?.bill.invoice_number;
        return <Text key={a.id}>{money(a.amount_cents)} applied to {can('bill.get')
          ? <Link href={`/bills/${a.bill_id}`}>{invoice ? `invoice ${invoice}` : 'bill'}</Link>
          : 'a bill'}</Text>;
      })}
    </VStack></Card>)}
    {record && can('credit.create') && <RecordCredit vendors={[vendor]} vendorId={vendor.id} onClose={() => setRecord(false)} onRecorded={changed} />}
    {voiding && can('credit.void') && <VoidCredit credit={voiding} onClose={() => setVoiding(undefined)} onDone={changed} />}
  </VStack></section>;
}

function VoidCredit({ credit, onClose, onDone }: { credit: Credit; onClose: () => void; onDone: () => void }) {
  const [reason, setReason] = useState('');
  const [confirmation, setConfirmation] = useState<{ token: string; reason: string; remaining: number }>();
  const [error, setError] = useState('');
  async function submit() {
    setError('');
    const input = { credit_id: credit.id, reason: confirmation?.reason ?? reason.trim() };
    try {
      if (confirmation) {
        await run('credit.void', input, confirmation.token);
        onDone();
      } else {
        const p = await preview<{ credit: Credit }>('credit.void', input);
        setConfirmation({ token: p.confirm_token!, reason: input.reason, remaining: p.result.credit.remaining_cents });
      }
    } catch (e) {
      setConfirmation(undefined);
      setError(e instanceof Error ? e.message : String(e));
    }
  }
  return <Dialog isOpen width={440} purpose="form" onOpenChange={open => !open && onClose()}>
    <DialogHeader title={`Void credit ${credit.credit_number}`} onOpenChange={open => !open && onClose()} />
    <VStack gap={3} padding={4}>
      {confirmation ? <>
        <Text>{money(confirmation.remaining)} will be removed from this vendor’s unused credit.</Text>
        <Text>Reason: {confirmation.reason}</Text>
      </> : <TextInput label="Reason" isRequired value={reason} onChange={setReason} />}
      {error && <Banner status="error" title={error} />}
      <HStack gap={2} hAlign="end"><Button label="Cancel" variant="ghost" onClick={onClose} />
        <Button label={confirmation ? 'Confirm void' : 'Preview void'} isDisabled={!confirmation && !reason.trim()} clickAction={submit} />
      </HStack>
    </VStack>
  </Dialog>;
}
