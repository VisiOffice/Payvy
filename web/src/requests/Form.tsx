// A request's form: the built-in fields for its outcome, then the
// workflow's own sections. Editable while it's a draft or sent back to you,
// read-only for reviewers. Hidden fields (show_when) aren't shown or asked.
import { useRef, useState, type ComponentProps } from 'react';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { Card } from '@astryxdesign/core/Card';
import { DateInput } from '@astryxdesign/core/DateInput';
import { Heading } from '@astryxdesign/core/Heading';
import { HStack } from '@astryxdesign/core/HStack';
import { Link } from '@astryxdesign/core/Link';
import { MetadataList, MetadataListItem } from '@astryxdesign/core/MetadataList';
import { NumberInput } from '@astryxdesign/core/NumberInput';
import { Selector } from '@astryxdesign/core/Selector';
import { Text } from '@astryxdesign/core/Text';
import { TextArea } from '@astryxdesign/core/TextArea';
import { TextInput } from '@astryxdesign/core/TextInput';
import { VStack } from '@astryxdesign/core/VStack';
import { acceptFor, base64, chosen } from '../documents/upload';
import { useSession } from '../session';
import { useDraft } from './draft';
import {
  PAYMENT_METHODS, docKindLabel, type Answers, type Core, type Definition, type FormField, type Outcome,
  type PersonName, type VendorDocument,
} from './model';

type ISODate = NonNullable<ComponentProps<typeof DateInput>['value']>;

export interface FormProps {
  outcome: Outcome;
  def: Definition;
  core: Core;
  answers: Answers;
  shown: Set<string>;
  people: PersonName[];
  /** Vendors this person may pick, for an existing-vendor request. */
  vendors: { id: string; name: string }[];
  documents: VendorDocument[];
  problems: Map<string, string>;
  editable: boolean;
  onCore: (patch: Partial<Core>) => void;
  onAnswer: (id: string, value: unknown) => void;
  onUpload?: (file: File, kind: string, fieldId: string | null, content: string) => Promise<void>;
}

const cents = (v: number | null | undefined) => (v == null ? '' : (v / 100).toFixed(2));
const toCents = (s: string): number | undefined => {
  const n = Number(s.replace(/[$,\s]/g, ''));
  return s.trim() === '' || !Number.isFinite(n) || n < 0 ? undefined : Math.round(n * 100);
};

/** An amount in dollars, kept as integer cents. */
function MoneyInput({ label, value, onChange, isRequired, isDisabled, status }: {
  label: string; value: number | undefined; onChange: (c: number | undefined) => void;
  isRequired?: boolean; isDisabled?: boolean; status?: string;
}) {
  const [text, type] = useDraft(value, cents, toCents);
  return <TextInput label={label} value={text} isRequired={isRequired} isOptional={!isRequired} isDisabled={isDisabled}
    placeholder="0.00" width={220} status={status ? { type: 'error', message: status } : undefined}
    onChange={t => onChange(type(t))} />;
}

export function RequestForm(p: FormProps) {
  const name = (a: string) => p.people.find(x => x.actor === a)?.name ?? a;
  const err = (f: string) => p.problems.get(f);
  const status = (f: string) => (err(f) ? { type: 'error' as const, message: err(f)! } : undefined);

  if (!p.editable) return <ReadOnly {...p} name={name} />;

  return (
    <VStack gap={5}>
      <Card>
        <VStack gap={4}>
          <Heading level={2}>General information</Heading>
          {p.outcome === 'existing_vendor' && (
            <Selector label="Vendor" isRequired value={p.core.vendor_id ?? ''} status={status('vendor_id')}
              onChange={v => p.onCore({ vendor_id: v || undefined })}
              options={[{ value: '', label: p.vendors.length ? 'Choose a vendor' : 'You have no vendors yet' },
                ...p.vendors.map(v => ({ value: v.id, label: v.name }))]} />
          )}
          {p.outcome === 'new_vendor' && <>
            <TextInput label="Vendor name" isRequired value={p.core.vendor_name ?? ''} status={status('vendor_name')}
              onChange={v => p.onCore({ vendor_name: v })} />
            <TextInput label="Billing email" isRequired type="email" value={p.core.email ?? ''} status={status('email')}
              description="Where the vendor sends invoices and receives remittances."
              onChange={v => p.onCore({ email: v })} />
            <HStack gap={3} wrap="wrap">
              <TextInput label="Phone" isOptional value={p.core.phone ?? ''} onChange={v => p.onCore({ phone: v })} width={220} />
              <TextInput label="Website" isOptional value={p.core.website ?? ''} onChange={v => p.onCore({ website: v })} width={280} />
            </HStack>
            <HStack gap={3} wrap="wrap" vAlign="start">
              <TextInput label="Account number" isOptional value={p.core.account_number ?? ''}
                description="The customer number on their invoices — not a bank account."
                onChange={v => p.onCore({ account_number: v })} width={280} />
              <NumberInput label="Payment terms (days)" isOptional value={p.core.terms_days ?? null} min={0} max={365}
                onChange={v => p.onCore({ terms_days: v ?? undefined })} />
            </HStack>
            <Selector label="Preferred payment method" isOptional value={p.core.preferred_method ?? ''}
              onChange={v => p.onCore({ preferred_method: v || undefined })}
              options={[{ value: '', label: 'No preference' }, ...PAYMENT_METHODS.map(m => ({ ...m }))]} />
            <Text type="supporting">Bank details never go in a request. Once the vendor exists, finance sends them an invite to enter their own.</Text>
          </>}
          <TextArea label="Purpose" isRequired value={p.core.purpose ?? ''} status={status('purpose')}
            description="What this vendor is for." onChange={v => p.onCore({ purpose: v })} />
          <HStack gap={3} wrap="wrap" vAlign="end">
            <MoneyInput label="Expected amount" value={p.core.expected_amount_cents} isRequired={!!p.def.require_amount}
              status={err('expected_amount_cents')} onChange={c => p.onCore({ expected_amount_cents: c })} />
            <Selector label="One-time or recurring" isRequired value={p.core.spend_kind ?? ''} status={status('spend_kind')}
              onChange={v => p.onCore({ spend_kind: (v || undefined) as Core['spend_kind'] })}
              options={[{ value: '', label: 'Choose' }, { value: 'one_time', label: 'One-time' }, { value: 'recurring', label: 'Recurring' }]} />
            <Selector label="Owner" value={p.core.owner_actor ?? ''} description="Who owns the relationship with this vendor."
              onChange={v => p.onCore({ owner_actor: v || undefined })}
              options={p.people.map(x => ({ value: x.actor, label: x.name }))} />
          </HStack>
        </VStack>
      </Card>

      {(p.def.sections ?? []).map(section => {
        const fields = section.fields.filter(f => p.shown.has(f.id));
        if (!fields.length) return null;
        return <Card key={section.id}><VStack gap={4}>
          <VStack gap={1}>
            <Heading level={2}>{section.title}</Heading>
            {section.description && <Text type="supporting">{section.description}</Text>}
          </VStack>
          {fields.map(f => <Field key={f.id} f={f} {...p} />)}
        </VStack></Card>;
      })}
    </VStack>
  );
}

function Field({ f, ...p }: { f: FormField } & FormProps) {
  const v = p.answers[f.id];
  const problem = p.problems.get(f.id);
  const status = problem ? { type: 'error' as const, message: problem } : undefined;
  const common = { label: f.label, description: f.help, isRequired: !!f.required, isOptional: !f.required, status };
  switch (f.type) {
    case 'notice':
      return <Banner status="info" title={f.label} description={<VStack gap={1}>
        <span>{f.text}</span>
        {(f.links ?? []).map(l => <Link key={l.url} href={l.url} target="_blank" rel="noreferrer">{l.label}</Link>)}
      </VStack>} />;
    case 'text':
      return <TextInput {...common} value={(v as string) ?? ''} onChange={x => p.onAnswer(f.id, x)} />;
    case 'long_text':
      return <TextArea {...common} value={(v as string) ?? ''} onChange={x => p.onAnswer(f.id, x)} />;
    case 'money':
      return <MoneyInput label={f.label} isRequired={!!f.required} status={problem} value={v as number | undefined}
        onChange={c => p.onAnswer(f.id, c ?? null)} />;
    case 'number':
      return <NumberInput {...common} value={(v as number) ?? null} onChange={x => p.onAnswer(f.id, x ?? null)} />;
    case 'single_select':
      return <Selector {...common} value={(v as string) ?? ''} onChange={x => p.onAnswer(f.id, x || null)}
        options={[{ value: '', label: 'Choose' }, ...f.options.map(o => ({ value: o, label: o }))]} />;
    case 'yes_no':
      return <Selector {...common} value={v === true ? 'yes' : v === false ? 'no' : ''}
        onChange={x => p.onAnswer(f.id, x === 'yes' ? true : x === 'no' ? false : null)}
        options={[{ value: '', label: 'Choose' }, { value: 'yes', label: 'Yes' }, { value: 'no', label: 'No' }]} />;
    case 'date':
      return <DateInput {...common} format="date" value={/^\d{4}-\d{2}-\d{2}$/.test(String(v ?? '')) ? (v as ISODate) : undefined}
        onChange={x => p.onAnswer(f.id, x ?? null)} />;
    case 'person':
      return <Selector {...common} value={(v as string) ?? ''} onChange={x => p.onAnswer(f.id, x || null)}
        options={[{ value: '', label: 'Choose' }, ...p.people.map(x => ({ value: x.actor, label: x.name }))]} />;
    case 'file':
      return <FileField f={f} {...p} />;
  }
}

/** Drop or choose files for a file field. Each is checked by the server. */
function FileField({ f, ...p }: { f: Extract<FormField, { type: 'file' }> } & FormProps) {
  const officeAvailable = !!useSession().me.office_converter_available;
  const input = useRef<HTMLInputElement>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [over, setOver] = useState(false);
  const files = p.documents.filter(d => d.field_id === f.id);
  const problem = p.problems.get(f.id);

  async function take(list: File[]) {
    const { ok, problems } = chosen(list, officeAvailable);
    setError(problems[0] ?? null);
    if (!ok.length || !p.onUpload) return;
    setBusy(true);
    try {
      for (const file of ok) await p.onUpload(file, f.doc_kind, f.id, await base64(file));
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  }

  return (
    <VStack gap={2}>
      <Text weight="semibold">{f.label}{f.required ? '' : ' (optional)'}</Text>
      {f.help && <Text type="supporting">{f.help}</Text>}
      <div className={`payvy-dropzone${over ? ' payvy-dropzone-over' : ''}`}
        onDragOver={e => { e.preventDefault(); setOver(true); }}
        onDragLeave={() => setOver(false)}
        onDrop={e => { e.preventDefault(); setOver(false); void take(Array.from(e.dataTransfer.files)); }}>
        <HStack gap={2} vAlign="center" wrap="wrap">
          <Button label={busy ? 'Uploading…' : `Attach ${docKindLabel(f.doc_kind)}`} variant="secondary" size="sm"
            isDisabled={busy} onClick={() => input.current?.click()} />
          <Text type="supporting">or drop a PDF or photo here</Text>
        </HStack>
        <input ref={input} type="file" className="payvy-sr-only" accept={acceptFor(officeAvailable)} multiple tabIndex={-1} aria-hidden="true"
          onChange={e => { void take(Array.from(e.target.files ?? [])); e.target.value = ''; }} />
      </div>
      {files.map(d => <DocumentLink key={d.id} d={d} />)}
      {(error || problem) && <Banner status="error" title={error ?? problem ?? ''} />}
    </VStack>
  );
}

export function DocumentLink({ d }: { d: VendorDocument }) {
  return <HStack gap={2} vAlign="center">
    <Link href={`/api/vendor-documents/${d.id}/file`} target="_blank" rel="noreferrer">{d.filename}</Link>
    <Text type="supporting">{docKindLabel(d.kind)} · {Math.max(1, Math.round(d.size_bytes / 1024))} KB</Text>
  </HStack>;
}

function show(f: FormField, v: unknown, name: (a: string) => string): string {
  if (v === undefined || v === null || v === '') return '—';
  switch (f.type) {
    case 'yes_no': return v ? 'Yes' : 'No';
    case 'money': return typeof v === 'number' ? (v / 100).toLocaleString('en-US', { style: 'currency', currency: 'USD' }) : String(v);
    case 'person': return name(String(v));
    default: return String(v);
  }
}

function ReadOnly(p: FormProps & { name: (a: string) => string }) {
  const c = p.core;
  const method = PAYMENT_METHODS.find(m => m.value === c.preferred_method)?.label;
  return <VStack gap={5}>
    <Card><VStack gap={3}>
      <Heading level={2}>General information</Heading>
      <MetadataList>
        {p.outcome === 'new_vendor' && <>
          <MetadataListItem label="Vendor name">{c.vendor_name || '—'}</MetadataListItem>
          <MetadataListItem label="Billing email">{c.email || '—'}</MetadataListItem>
          {c.phone && <MetadataListItem label="Phone">{c.phone}</MetadataListItem>}
          {c.website && <MetadataListItem label="Website">{c.website}</MetadataListItem>}
          {c.account_number && <MetadataListItem label="Account number">{c.account_number}</MetadataListItem>}
          {c.terms_days != null && <MetadataListItem label="Terms">Net {c.terms_days}</MetadataListItem>}
          {method && <MetadataListItem label="Preferred method">{method}</MetadataListItem>}
        </>}
        {p.outcome === 'existing_vendor' && <MetadataListItem label="Vendor">
          {p.vendors.find(v => v.id === c.vendor_id)?.name ?? '—'}
        </MetadataListItem>}
        <MetadataListItem label="Purpose">{c.purpose || '—'}</MetadataListItem>
        <MetadataListItem label="Expected amount">{c.expected_amount_cents != null ? (c.expected_amount_cents / 100).toLocaleString('en-US', { style: 'currency', currency: 'USD' }) : '—'}</MetadataListItem>
        <MetadataListItem label="Spend">{c.spend_kind === 'recurring' ? 'Recurring' : c.spend_kind === 'one_time' ? 'One-time' : '—'}</MetadataListItem>
        <MetadataListItem label="Owner">{c.owner_actor ? p.name(c.owner_actor) : '—'}</MetadataListItem>
      </MetadataList>
    </VStack></Card>
    {(p.def.sections ?? []).map(section => {
      const fields = section.fields.filter(f => p.shown.has(f.id));
      if (!fields.length) return null;
      return <Card key={section.id}><VStack gap={3}>
        <Heading level={2}>{section.title}</Heading>
        <MetadataList>
          {fields.filter(f => f.type !== 'notice').map(f => <MetadataListItem key={f.id} label={f.label}>
            {f.type === 'file'
              ? <VStack gap={1}>{p.documents.filter(d => d.field_id === f.id).map(d => <DocumentLink key={d.id} d={d} />)}
                  {!p.documents.some(d => d.field_id === f.id) && '—'}</VStack>
              : show(f, p.answers[f.id], p.name)}
          </MetadataListItem>)}
        </MetadataList>
      </VStack></Card>;
    })}
  </VStack>;
}
