// Enter a vendor's bank details for Airwallex (#212). The form is Airwallex's:
// `bank.recipient_form` gives the fields for the method and entity type (path,
// label, whether required, validation pattern, options), so there is no
// hand-made form per country. Review has Airwallex check every field and
// create nothing; confirming creates the beneficiary once and proposes it as
// the vendor's payee for a person to accept. The numbers go to Airwallex and
// are dropped from this form when it closes.
import { useEffect, useState } from 'react';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { Dialog, DialogHeader } from '@astryxdesign/core/Dialog';
import { HStack } from '@astryxdesign/core/HStack';
import { Selector } from '@astryxdesign/core/Selector';
import { Spinner } from '@astryxdesign/core/Spinner';
import { Text } from '@astryxdesign/core/Text';
import { TextInput } from '@astryxdesign/core/TextInput';
import { VStack } from '@astryxdesign/core/VStack';
import { preview, run } from '../api/client';
import type { CommandInputs } from '../api/commands.gen';
import { METHOD } from '../inbox/types';

type Input = CommandInputs['vendor.create_recipient'];
type FormInput = CommandInputs['bank.recipient_form'];
type Method = FormInput['method'];
type Entity = NonNullable<FormInput['entity_type']>;

/** One field of Airwallex's form, as `bank.recipient_form` gives it. */
export interface FormField {
  path: string;
  label: string;
  description: string | null;
  example: string | null;
  required: boolean;
  pattern: string | null;
  default: string | null;
  input: 'text' | 'select';
  options: { value: string; label: string }[];
}

const METHODS: Method[] = ['ach', 'domestic_wire', 'fednow', 'check'];
const ENTITY: Record<Entity, string> = { company: 'Business', personal: 'Individual' };
const message = (e: unknown) => (e instanceof Error ? e.message : String(e));

/** Airwallex's patterns are JavaScript regular expressions; one that doesn't
 *  compile here is left to Airwallex's own check on Review. */
export function fieldProblem(f: FormField, value: string): string | null {
  const v = value.trim();
  if (!v) return f.required ? `${f.label} is required` : null;
  if (f.input === 'select' && f.options.length && !f.options.some((o) => o.value === v)) return `Choose a ${f.label.toLowerCase()}`;
  if (!f.pattern) return null;
  try {
    return new RegExp(f.pattern).test(v) ? null : `This doesn't look like a valid ${f.label.toLowerCase()}`;
  } catch {
    return null;
  }
}

/** Starting values: Airwallex's defaults, and the vendor's name for names. */
export function startingValues(fields: FormField[], vendorName: string): Record<string, string> {
  const out: Record<string, string> = {};
  for (const f of fields) {
    if (/(account_name|company_name)$|^nickname$/.test(f.path)) out[f.path] = vendorName;
    else if (f.default && (f.input !== 'select' || f.options.some((o) => o.value === f.default))) out[f.path] = f.default;
  }
  return out;
}

export function AirwallexRecipientDialog({ vendor, onClose, onChanged }: {
  vendor: { id: string; name: string };
  onClose: () => void;
  onChanged: () => Promise<void>;
}) {
  const [method, setMethod] = useState<Method>('ach');
  const [entity, setEntity] = useState<Entity>('company');
  const [fields, setFields] = useState<FormField[] | null>(null);
  const [values, setValues] = useState<Record<string, string>>({});
  const [touched, setTouched] = useState(false);
  const [plan, setPlan] = useState<{ token: string; input: Input; destination: string; name: string } | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  useEffect(() => {
    let active = true;
    setFields(null); setError(null); setTouched(false);
    run<{ fields: FormField[] }>('bank.recipient_form', { method, entity_type: entity })
      .then((r) => {
        if (!active) return;
        setFields(r.result.fields);
        // Keep what was typed for fields the new form still has.
        setValues((old) => {
          const next = startingValues(r.result.fields, vendor.name);
          for (const f of r.result.fields) if (old[f.path]?.trim()) next[f.path] = old[f.path]!;
          return next;
        });
      })
      .catch((e) => { if (active) setError(message(e)); });
    return () => { active = false; };
  }, [method, entity, vendor.name]);

  const problems = (fields ?? []).map((f) => [f, fieldProblem(f, values[f.path] ?? '')] as const);
  const ready = fields !== null && problems.every(([, p]) => p === null);

  function input(): Input {
    const sent: Record<string, string> = {};
    for (const f of fields ?? []) {
      const v = (values[f.path] ?? '').trim();
      if (v) sent[f.path] = v;
    }
    return { vendor_id: vendor.id, method, entity_type: entity, fields: sent };
  }
  async function review() {
    setTouched(true);
    if (!ready) return;
    setBusy(true); setError(null);
    try {
      const i = input();
      const p = await preview<{ destination: string; recipient_name: string }>('vendor.create_recipient', i);
      if (!p.confirm_token) throw new Error('Could not prepare the beneficiary. Try again.');
      setPlan({ token: p.confirm_token, input: i, destination: p.result.destination, name: p.result.recipient_name });
    } catch (e) { setError(message(e)); } finally { setBusy(false); }
  }
  async function create() {
    if (!plan) return;
    setBusy(true); setError(null);
    try {
      await run('vendor.create_recipient', plan.input, plan.token);
      await onChanged(); onClose();
    } catch (e) {
      setError(message(e)); setPlan(null);
      await onChanged().catch(() => {});
    } finally { setBusy(false); }
  }
  const close = () => { if (!busy) onClose(); };
  return <Dialog isOpen onOpenChange={(o) => !o && close()} width={560} purpose="form">
    <DialogHeader title="Enter bank details" subtitle={vendor.name} onOpenChange={(o) => !o && close()} />
    <VStack gap={4} padding={4}>
      {plan ? <VStack gap={2}>
        <Text>Airwallex checked these details. Confirming adds {plan.name} as a beneficiary in your Airwallex account, paid by {METHOD[plan.input.method]} to {plan.destination}.</Text>
        <Text type="supporting">It then waits in Waiting on you. Before accepting it, confirm the details with the vendor by phone, on a number you already had: changed bank details are the most common way payments get stolen.</Text>
      </VStack> : <>
        <Text type="supporting">The details go straight to Airwallex, which asks for these fields for a US bank account. Payvy keeps only the last four digits.</Text>
        <HStack gap={2} wrap="wrap">
          <Selector label="Payment method" value={method} onChange={(v) => setMethod(v as Method)} isDisabled={busy}
            options={METHODS.map((value) => ({ value, label: METHOD[value] ?? value }))} />
          <Selector label="Paid to" value={entity} onChange={(v) => setEntity(v as Entity)} isDisabled={busy}
            options={(Object.keys(ENTITY) as Entity[]).map((value) => ({ value, label: ENTITY[value] }))} />
        </HStack>
        {fields === null && !error && <Spinner />}
        {problems.map(([f, problem]) => {
          const status = touched && problem ? { type: 'error' as const, message: problem } : undefined;
          return f.input === 'select'
            ? <Selector key={f.path} label={f.label} value={values[f.path] ?? ''} isDisabled={busy}
                placeholder={f.required ? 'Choose…' : 'Optional'} status={status}
                onChange={(v) => setValues((old) => ({ ...old, [f.path]: v }))}
                options={f.options} />
            : <TextInput key={f.path} label={f.label} value={values[f.path] ?? ''} isDisabled={busy}
                isRequired={f.required} description={f.description && f.description !== f.label ? f.description : undefined} status={status}
                placeholder={f.example ?? undefined} autoComplete="off"
                onChange={(v) => setValues((old) => ({ ...old, [f.path]: v }))} />;
        })}
      </>}
      {error && <Banner status="error" title={error} />}
      <HStack gap={2} hAlign="end">
        <Button label={plan ? 'Back' : 'Cancel'} variant="ghost" isDisabled={busy} onClick={() => plan ? setPlan(null) : close()} />
        <Button label={plan ? 'Create in Airwallex' : 'Review'} variant="primary" isDisabled={busy || fields === null} clickAction={plan ? create : review} />
      </HStack>
    </VStack>
  </Dialog>;
}
