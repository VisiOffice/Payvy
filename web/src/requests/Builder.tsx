// Request workflows, for Settings › Workflows › Request workflows. An Admin
// builds the intake form (sections and fields, with conditions) and the
// approval steps; saving makes a new immutable version, and requests in
// flight keep the version they started under. Checks here mirror the
// server's (problems in model.ts) for quick feedback; the server decides.
import { useCallback, useEffect, useMemo, useState } from 'react';
import { Badge } from '@astryxdesign/core/Badge';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { Card } from '@astryxdesign/core/Card';
import { CheckboxInput } from '@astryxdesign/core/CheckboxInput';
import { Heading } from '@astryxdesign/core/Heading';
import { HStack } from '@astryxdesign/core/HStack';
import { MultiSelector } from '@astryxdesign/core/MultiSelector';
import { SegmentedControl, SegmentedControlItem } from '@astryxdesign/core/SegmentedControl';
import { Selector } from '@astryxdesign/core/Selector';
import { Spinner } from '@astryxdesign/core/Spinner';
import { Text } from '@astryxdesign/core/Text';
import { TextArea } from '@astryxdesign/core/TextArea';
import { TextInput } from '@astryxdesign/core/TextInput';
import { useToast } from '@astryxdesign/core/Toast';
import { VStack } from '@astryxdesign/core/VStack';
import { run } from '../api/client';
import { useCan } from '../permissions';
import { useDraft } from './draft';
import { ProposalSummary, ProposalHeadline, type RequestProposalItem } from './ProposalSummary';
import { ReasonDialog } from '../inbox/ReasonDialog';
import {
  CORE_FIELD_LABELS, DOC_KINDS, OUTCOMES, describe, fieldsOf, problems, slug,
  type ApprovalStep, type Definition, type FieldType, type FormField, type FormSection, type Op, type Outcome,
  type PersonName, type Predicate, type RequestWorkflow,
} from './model';

const FIELD_TYPES: { value: FieldType; label: string }[] = [
  { value: 'text', label: 'Short text' }, { value: 'long_text', label: 'Long text' }, { value: 'money', label: 'Amount' },
  { value: 'number', label: 'Number' }, { value: 'single_select', label: 'Choice' }, { value: 'yes_no', label: 'Yes / no' },
  { value: 'date', label: 'Date' }, { value: 'person', label: 'Person' }, { value: 'file', label: 'File upload' },
  { value: 'notice', label: 'Notice (read-only)' },
];
const OPS: { value: Op; label: string }[] = [
  { value: 'eq', label: 'is' }, { value: 'neq', label: 'is not' }, { value: 'in', label: 'is one of' },
  { value: 'gte', label: 'is at least' }, { value: 'lt', label: 'is under' },
];

interface Draft { family_id?: string; name: string; description: string; outcome: Outcome; definition: Definition }

export function RequestWorkflows() {
  const can = useCan();
  const admin = can('request_workflow.save');
  const [rows, setRows] = useState<RequestWorkflow[] | null>(null);
  const [proposals, setProposals] = useState<RequestProposalItem[]>([]);
  const [declining, setDeclining] = useState<RequestProposalItem | null>(null);
  const toast = useToast();
  const [people, setPeople] = useState<PersonName[]>([]);
  const [editing, setEditing] = useState<Draft | null>(null);
  const [error, setError] = useState<string | null>(null);

  const load = useCallback(() => {
    run<{ workflows: RequestWorkflow[]; proposals?: RequestProposalItem[] }>('request_workflow.list', { include_archived: admin })
      .then(r => { setRows(r.result.workflows); setProposals(r.result.proposals ?? []); }, e => setError(e.message));
  }, [admin]);
  useEffect(load, [load]);
  useEffect(() => { run<{ people: PersonName[] }>('request.people', {}).then(r => setPeople(r.result.people), () => {}); }, []);
  const name = (a: string) => people.find(p => p.actor === a)?.name ?? a;

  async function fromTemplate() {
    const t = await run<{ template: { name: string; description: string; outcome: Outcome; definition: Definition } }>(
      'request_workflow.get', { template: 'new_vendor' });
    setEditing({ ...t.result.template });
  }

  if (editing) return <Editor draft={editing} people={people} onCancel={() => setEditing(null)} onSaved={() => { setEditing(null); load(); }} />;

  return (
    <VStack gap={4}>
      <Text type="supporting">
        Intake forms people fill in to ask for a vendor, and who approves them. Each saved change is a new version;
        requests already started keep the version they began under.
      </Text>
      {admin && <HStack gap={2}>
        <Button label="Start from New Vendor template" variant="primary" size="sm" clickAction={fromTemplate} />
        <Button label="Blank workflow" variant="secondary" size="sm" onClick={() => setEditing({
          name: '', description: '', outcome: 'existing_vendor',
          definition: { sections: [], steps: [{ id: 'finance', label: 'Finance' }], complete: { mode: 'manual' } },
        })} />
      </HStack>}
      {error && <Banner status="error" title="Couldn't load request workflows" description={error} />}
      {!rows && !error && <Spinner label="Loading" />}
      {rows && rows.length === 0 && <Text type="supporting">No request workflows yet.</Text>}
      {admin && proposals.length > 0 && (
        <VStack gap={3}>
          <Heading level={2}>Open proposals</Heading>
          <Text type="supporting">
            Proposed workflows wait here until an Admin accepts or declines them. Accepting activates exactly what was proposed.
          </Text>
          {proposals.map(item => (
            <Card key={item.proposal.id}>
              <VStack gap={3}>
                <HStack gap={2} vAlign="center" wrap="wrap">
                  <Heading level={3}>{item.proposal.name}</Heading>
                  <ProposalHeadline item={item} />
                </HStack>
                {item.proposal.description && <Text type="supporting">{item.proposal.description}</Text>}
                <Text type="supporting">
                  Proposed by {name(item.proposal.proposed_by)} on {item.proposal.proposed_at.slice(0, 10)}
                  {item.proposal.reason ? `: ${item.proposal.reason}` : ''}
                </Text>
                <ProposalSummary definition={item.proposal.definition} name={name} />
                <HStack gap={2} hAlign="end">
                  <Button label="Decline" variant="ghost" onClick={() => setDeclining(item)} />
                  <Button label="Accept" variant="primary" clickAction={async () => {
                    await run('request_workflow.accept', { proposal_id: item.proposal.id });
                    toast({ body: `${item.proposal.name} is now active` });
                    load();
                  }} />
                </HStack>
              </VStack>
            </Card>
          ))}
        </VStack>
      )}
      {declining && (
        <ReasonDialog
          title={`Decline \u201c${declining.proposal.name}\u201d?`}
          subtitle="Nothing changes; the current request workflow stays as it is."
          actionLabel="Decline"
          isRequired={false}
          onClose={() => setDeclining(null)}
          onSubmit={async (reason) => {
            await run('request_workflow.decline', { proposal_id: declining.proposal.id, ...(reason ? { reason } : {}) });
            toast({ body: 'Declined' });
            setDeclining(null);
            load();
          }}
        />
      )}
      {rows?.map(w => (
        <Card key={w.family_id}>
          <VStack gap={2}>
            <HStack gap={2} vAlign="center" wrap="wrap">
              <Heading level={3}>{w.name}</Heading>
              <Badge label={OUTCOMES.find(o => o.value === w.outcome)?.label ?? w.outcome} variant="neutral" />
              <Badge label={`v${w.version}`} variant="info" />
              {w.status === 'archived' && <Badge label="Archived" variant="warning" />}
              <span style={{ flex: 1 }} />
              {admin && <Button label={w.status === 'archived' ? 'Edit and reactivate' : 'Edit'} variant="secondary" size="sm"
                onClick={() => setEditing({ family_id: w.family_id, name: w.name, description: w.description, outcome: w.outcome, definition: w.definition })} />}
              {admin && w.status === 'active' && <Button label="Archive" variant="ghost" size="sm"
                clickAction={async () => { await run('request_workflow.archive', { workflow_id: w.family_id }); load(); }} />}
            </HStack>
            {w.description && <Text type="supporting">{w.description}</Text>}
            <ol className="payvy-milestones payvy-milestones-inline">
              {w.definition.steps.map(s => <li key={s.id} data-state="pending">
                <Text weight="semibold">{s.label}</Text><Text type="supporting">{describe(s, name)}</Text>
              </li>)}
            </ol>
          </VStack>
        </Card>
      ))}
    </VStack>
  );
}

function Editor({ draft, people, onCancel, onSaved }: { draft: Draft; people: PersonName[]; onCancel: () => void; onSaved: () => void }) {
  const toast = useToast();
  const [d, setD] = useState<Draft>(draft);
  const [error, setError] = useState<string | null>(null);
  const def = d.definition;
  const setDef = (patch: Partial<Definition>) => setD(x => ({ ...x, definition: { ...x.definition, ...patch } }));
  const sections = def.sections ?? [];
  const setSections = (next: FormSection[]) => setDef({ sections: next });
  const issues = useMemo(() => [...(d.name.trim() ? [] : ['Give the workflow a name.']), ...problems(def, d.outcome)], [d, def]);
  const taken = () => new Set([...sections.map(s => s.id), ...fieldsOf(def).map(f => f.id)]);

  async function save() {
    setError(null);
    try {
      await run('request_workflow.save', {
        ...(d.family_id ? { family_id: d.family_id } : {}),
        name: d.name, description: d.description, outcome: d.outcome,
        definition: def as never,
      });
      toast({ body: `Saved ${d.name}` });
      onSaved();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  }

  const move = <T,>(list: T[], i: number, by: number) => {
    const next = [...list];
    const j = i + by;
    if (j < 0 || j >= next.length) return next;
    [next[i], next[j]] = [next[j]!, next[i]!];
    return next;
  };

  return (
    <VStack gap={5}>
      <Card><VStack gap={4}>
        <Heading level={2}>Details & outcome</Heading>
        <TextInput label="Name" isRequired value={d.name} onChange={name => setD(x => ({ ...x, name }))} placeholder="New vendor" />
        <TextArea label="Description" isOptional value={d.description} onChange={description => setD(x => ({ ...x, description }))}
          description="Shown when someone picks a request type." />
        <Selector label="When approved" value={d.outcome} isDisabled={!!d.family_id}
          description={d.family_id ? "A workflow's outcome can't change; start a new workflow for a different one." : undefined}
          onChange={v => setD(x => ({
            ...x, outcome: v as Outcome,
            // Only a new vendor needs a W-9 before it's created.
            definition: v === 'new_vendor' ? x.definition
              : { ...x.definition, complete: { ...x.definition.complete, require_w9: false } },
          }))}
          options={OUTCOMES.map(o => ({ value: o.value, label: `${o.label} — ${o.description}` }))} />
        <CheckboxInput label="Require the expected amount" value={!!def.require_amount} onChange={v => setDef({ require_amount: v })} />
        <SegmentedControl label="Final step" value={def.complete?.mode ?? 'manual'} onChange={v => setDef({ complete: { ...def.complete, mode: v as 'auto' | 'manual' } })}>
          <SegmentedControlItem value="manual" label="Finance completes it" />
          <SegmentedControlItem value="auto" label="Automatic after last approval" />
        </SegmentedControl>
        {d.outcome === 'new_vendor' && <CheckboxInput label="Require a W-9 or W-8 before the vendor is created"
          value={!!def.complete?.require_w9} onChange={v => setDef({ complete: { ...def.complete, require_w9: v } })} />}
      </VStack></Card>

      <Card><VStack gap={4}>
        <Heading level={2}>Form sections & fields</Heading>
        <Text type="supporting">
          Every request already asks for the vendor's name, billing email, purpose, expected amount and owner.
          Add what else your company needs. Bank details are never asked for here.
        </Text>
        {sections.map((s, si) => (
          <Card key={si}><VStack gap={3}>
            <HStack gap={2} vAlign="end" wrap="wrap">
              <TextInput label="Section title" value={s.title} onChange={title => setSections(sections.map((x, i) => i === si ? { ...x, title } : x))} />
              <Button label="Up" variant="ghost" size="sm" isDisabled={si === 0} onClick={() => setSections(move(sections, si, -1))} />
              <Button label="Down" variant="ghost" size="sm" isDisabled={si === sections.length - 1} onClick={() => setSections(move(sections, si, 1))} />
              <Button label="Remove section" variant="ghost" size="sm" onClick={() => setSections(sections.filter((_, i) => i !== si))} />
            </HStack>
            {s.fields.map((f, fi) => (
              <FieldEditor key={fi} field={f} earlier={[...sections.slice(0, si).flatMap(x => x.fields), ...s.fields.slice(0, fi)]}
                onChange={nf => setSections(sections.map((x, i) => i === si ? { ...x, fields: x.fields.map((y, j) => j === fi ? nf : y) } : x))}
                onMove={by => setSections(sections.map((x, i) => i === si ? { ...x, fields: move(x.fields, fi, by) } : x))}
                onRemove={() => setSections(sections.map((x, i) => i === si ? { ...x, fields: x.fields.filter((_, j) => j !== fi) } : x))} />
            ))}
            <div><Button label="Add field" variant="secondary" size="sm" onClick={() => {
              const id = slug('field', taken());
              setSections(sections.map((x, i) => i === si ? { ...x, fields: [...x.fields, { id, label: '', type: 'text' } as FormField] } : x));
            }} /></div>
          </VStack></Card>
        ))}
        <div><Button label="Add section" variant="secondary" size="sm"
          onClick={() => setSections([...sections, { id: slug('section', taken()), title: '', fields: [] }])} /></div>
      </VStack></Card>

      <Card><VStack gap={4}>
        <Heading level={2}>Approval steps</Heading>
        <Text type="supporting">In order. A step that names nobody is for any Admin or Payment releaser. A reviewer named here
          needs no other role — an IT or legal lead can hold Vendor owner alone and still review what's routed to them.
          Whoever asked for or owns a request never reviews it.</Text>
        {def.steps.map((s, i) => (
          <StepEditor key={i} step={s} people={people} fields={fieldsOf(def)}
            onChange={ns => setDef({ steps: def.steps.map((x, j) => j === i ? ns : x) })}
            onMove={by => setDef({ steps: move(def.steps, i, by) })}
            onRemove={def.steps.length > 1 ? () => setDef({ steps: def.steps.filter((_, j) => j !== i) }) : undefined} />
        ))}
        <div><Button label="Add step" variant="secondary" size="sm" onClick={() => {
          const ids = new Set(def.steps.map(s => s.id));
          setDef({ steps: [...def.steps, { id: slug('step', ids), label: '' }] });
        }} /></div>
      </VStack></Card>

      {issues.length > 0 && <Banner status="warning" title="Before saving" description={<ul>{issues.map(p => <li key={p}>{p}</li>)}</ul>} />}
      {error && <Banner status="error" title="Couldn't save" description={error} />}
      <HStack gap={2}>
        <Button label={d.family_id ? 'Save as new version' : 'Save workflow'} variant="primary" isDisabled={issues.length > 0} clickAction={save} />
        <Button label="Cancel" variant="ghost" onClick={onCancel} />
      </HStack>
    </VStack>
  );
}

function FieldEditor({ field: f, earlier, onChange, onMove, onRemove }: {
  field: FormField; earlier: FormField[]; onChange: (f: FormField) => void; onMove: (by: number) => void; onRemove: () => void;
}) {
  const set = (patch: Partial<FormField>) => onChange({ ...f, ...patch } as FormField);
  const retype = (type: FieldType) => {
    const { id, label, help, required, show_when } = f;
    const base = { id, label, help, required, show_when };
    onChange((type === 'single_select' ? { ...base, type, options: ['Option 1'] }
      : type === 'file' ? { ...base, type, doc_kind: 'other' }
      : type === 'notice' ? { ...base, type, text: '', required: false }
      : { ...base, type }) as FormField);
  };
  return (
    <div className="payvy-builder-row">
      <VStack gap={3}>
        <HStack gap={2} vAlign="end" wrap="wrap">
          <TextInput label="Label" value={f.label} width={280} onChange={label => set({ label })} />
          <Selector label="Type" value={f.type} onChange={v => retype(v as FieldType)} options={FIELD_TYPES} width={180} />
          {f.type !== 'notice' && <CheckboxInput label="Required" value={!!f.required} onChange={required => set({ required })} />}
          <Button label="Up" variant="ghost" size="sm" onClick={() => onMove(-1)} />
          <Button label="Down" variant="ghost" size="sm" onClick={() => onMove(1)} />
          <Button label="Remove" variant="ghost" size="sm" onClick={onRemove} />
        </HStack>
        <Text type="supporting">Id: {f.id}</Text>
        {f.type === 'single_select' && <DraftText label="Options" description="Separated by commas."
          value={f.options} format={list} parse={unlist} onChange={options => set({ options } as Partial<FormField>)} />}
        {f.type === 'file' && <Selector label="Document kind" value={f.doc_kind} options={DOC_KINDS}
          onChange={v => set({ doc_kind: v } as Partial<FormField>)} />}
        {f.type === 'notice' && <>
          <TextArea label="Notice text" value={f.text} onChange={text => set({ text } as Partial<FormField>)} />
          <DraftText label="Link (optional)" description="Label | https://…" isOptional
            value={f.links ?? []} format={links => links.map(l => `${l.label} | ${l.url}`).join('')}
            parse={v => { const [label = '', url = ''] = v.split('|').map(s => s.trim()); return url ? [{ label: label || url, url }] : []; }}
            onChange={links => set({ links } as Partial<FormField>)} />
        </>}
        {f.type !== 'notice' && <TextInput label="Help text" isOptional value={f.help ?? ''} onChange={help => set({ help: help || undefined })} />}
        <Condition label="Show only when" value={f.show_when} fields={earlier} onChange={show_when => set({ show_when })} />
      </VStack>
    </div>
  );
}

function StepEditor({ step: s, people, fields, onChange, onMove, onRemove }: {
  step: ApprovalStep; people: PersonName[]; fields: FormField[]; onChange: (s: ApprovalStep) => void;
  onMove: (by: number) => void; onRemove?: () => void;
}) {
  const set = (patch: Partial<ApprovalStep>) => onChange({ ...s, ...patch });
  const approvers = s.approvers ?? [];
  return (
    <div className="payvy-builder-row">
      <VStack gap={3}>
        <HStack gap={2} vAlign="end" wrap="wrap">
          <TextInput label="Step" value={s.label} width={260} placeholder="Security review" onChange={label => set({ label })} />
          <Button label="Up" variant="ghost" size="sm" onClick={() => onMove(-1)} />
          <Button label="Down" variant="ghost" size="sm" onClick={() => onMove(1)} />
          {onRemove && <Button label="Remove" variant="ghost" size="sm" onClick={onRemove} />}
        </HStack>
        <MultiSelector label="Reviewed by" placeholder="Any Admin or Payment releaser" triggerDisplay="badges"
          options={people.map(p => ({ value: p.actor, label: p.name }))} value={approvers}
          onChange={next => set({ approvers: next, require: next.length > 1 ? (s.require ?? 'any') : 'any' })} />
        {approvers.length > 1 && <SegmentedControl label="Needs" value={s.require ?? 'any'} onChange={v => set({ require: v as 'any' | 'all' })}>
          <SegmentedControlItem value="any" label="Any one of them" />
          <SegmentedControlItem value="all" label="All of them" />
        </SegmentedControl>}
        <DraftText label="Only from (expected amount)" isOptional width={220} placeholder="10,000.00"
          value={s.min_amount_cents} format={c => (c == null ? '' : (c / 100).toFixed(2))} parse={toCents}
          onChange={min_amount_cents => set({ min_amount_cents })} />
        <Condition label="Only when" value={s.when} fields={fields} onChange={when => set({ when })} />
      </VStack>
    </div>
  );
}

const list = (v: string[]) => v.join(', ');
const unlist = (t: string) => t.split(',').map(o => o.trim()).filter(Boolean);
const toCents = (t: string) => {
  const n = Number(t.replace(/[$,\s]/g, ''));
  return t.trim() && Number.isFinite(n) && n >= 0 ? Math.round(n * 100) : undefined;
};

/** A text input standing for a parsed value; see useDraft. */
function DraftText<T>({ value, format, parse, onChange, ...props }: {
  value: T; format: (v: T) => string; parse: (t: string) => T; onChange: (v: T) => void;
  label: string; description?: string; isOptional?: boolean; isLabelHidden?: boolean; width?: number; placeholder?: string;
}) {
  const [text, type] = useDraft(value, format, parse);
  return <TextInput {...props} value={text} onChange={t => onChange(type(t))} />;
}

/** A condition on a built-in field or an earlier custom field. */
function Condition({ label, value, fields, onChange }: {
  label: string; value?: Predicate; fields: FormField[]; onChange: (p: Predicate | undefined) => void;
}) {
  const options = [
    ...['expected_amount_cents', 'spend_kind', 'preferred_method', 'terms_days'].map(k => ({ value: k, label: CORE_FIELD_LABELS[k]! })),
    ...fields.filter(f => f.type !== 'file' && f.type !== 'notice').map(f => ({ value: f.id, label: f.label || f.id })),
  ];
  const typeOf = (field: string) => fields.find(f => f.id === field)?.type;
  const isNumeric = (field: string) => ['expected_amount_cents', 'terms_days'].includes(field) || ['money', 'number'].includes(typeOf(field) ?? '');
  const isMoney = (field: string) => field === 'expected_amount_cents' || typeOf(field) === 'money';
  // A new target starts over: "is", with a value its type can hold.
  const start = (field: string): Predicate => ({ field, op: 'eq', value: typeOf(field) === 'yes_no' ? true : '' });

  if (!value) return <div><Button label={`${label}…`} variant="ghost" size="sm" isDisabled={!options.length}
    onClick={() => onChange(start(options[0]!.value))} /></div>;
  const numeric = isNumeric(value.field);
  const yesNo = typeOf(value.field) === 'yes_no';
  const one = (v: unknown) => (Array.isArray(v) ? v[0] : v);
  return (
    <HStack gap={2} vAlign="end" wrap="wrap">
      <Selector label={label} value={value.field} options={options} width={220}
        onChange={field => field !== value.field && onChange(start(field))} />
      <Selector label="Is" isLabelHidden value={value.op} width={140}
        options={OPS.filter(o => (numeric || (o.value !== 'gte' && o.value !== 'lt')) && !(yesNo && o.value === 'in'))}
        onChange={op => onChange({
          ...value, op: op as Op,
          value: op === 'in' ? (Array.isArray(value.value) ? value.value : value.value === '' ? [] : [value.value])
            : one(value.value) ?? '',
        })} />
      {yesNo
        ? <Selector label="Value" isLabelHidden value={value.value === true ? 'yes' : value.value === false ? 'no' : ''} width={100}
            options={[{ value: 'yes', label: 'Yes' }, { value: 'no', label: 'No' }]} onChange={v => onChange({ ...value, value: v === 'yes' })} />
        : <DraftText key={`${value.field}:${value.op === 'in'}`} label="Value" isLabelHidden width={200}
            placeholder={value.op === 'in' ? 'a, b, c' : numeric ? '10,000' : ''}
            value={value.value}
            format={v => {
              const show = (x: unknown) => (x === '' || x == null ? '' : isMoney(value.field) ? String(Number(x) / 100) : String(x));
              return Array.isArray(v) ? v.map(show).join(', ') : show(v);
            }}
            parse={t => {
              const each = (x: string): unknown => {
                if (!numeric) return x;
                const n = Number(x.replace(/[$,\s]/g, ''));
                return x.trim() === '' || !Number.isFinite(n) ? '' : isMoney(value.field) ? Math.round(n * 100) : n;
              };
              return value.op === 'in' ? unlist(t).map(each) : each(t);
            }}
            onChange={v => onChange({ ...value, value: v })} />}
      <Button label="Remove condition" variant="ghost" size="sm" onClick={() => onChange(undefined)} />
    </HStack>
  );
}
