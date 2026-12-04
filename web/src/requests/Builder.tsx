// Request workflows, for Settings › Workflows › Request workflows. An Admin
// builds the intake form (sections and fields, with conditions) and the
// approval steps across focused tabs (Basics, Form, Approvals, Preview);
// saving makes a new immutable version, and requests in flight keep the
// version they started under. Checks here mirror the server's (problems in
// model.ts) for quick feedback; the server decides.
import { useCallback, useEffect, useMemo, useState, type ReactNode } from 'react';
import { Badge } from '@astryxdesign/core/Badge';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { Card } from '@astryxdesign/core/Card';
import { CheckboxInput } from '@astryxdesign/core/CheckboxInput';
import { Divider } from '@astryxdesign/core/Divider';
import { Heading } from '@astryxdesign/core/Heading';
import { HStack } from '@astryxdesign/core/HStack';
import { MultiSelector } from '@astryxdesign/core/MultiSelector';
import { SegmentedControl, SegmentedControlItem } from '@astryxdesign/core/SegmentedControl';
import { Selector } from '@astryxdesign/core/Selector';
import { Spinner } from '@astryxdesign/core/Spinner';
import { Tab, TabList } from '@astryxdesign/core/TabList';
import { Text } from '@astryxdesign/core/Text';
import { TextArea } from '@astryxdesign/core/TextArea';
import { TextInput } from '@astryxdesign/core/TextInput';
import { useToast } from '@astryxdesign/core/Toast';
import { VStack } from '@astryxdesign/core/VStack';
import { Page } from '../Page';
import { run } from '../api/client';
import { useCan } from '../permissions';
import { RequestForm } from './Form';
import { ProposalSummary, ProposalHeadline, type RequestProposalItem } from './ProposalSummary';
import { ReasonDialog } from '../inbox/ReasonDialog';
import { useDraft } from './draft';
import {
  CORE_FIELD_LABELS, DOC_KINDS, OUTCOMES, describe, docKindLabel, dollars, fieldsOf, preview, problems, slug,
  visibleFields,
  type Answers, type ApprovalStep, type Core, type Definition, type FieldType, type FormField, type FormSection,
  type Op, type Outcome, type PersonName, type Predicate, type RequestWorkflow,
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

type EditorTab = 'basics' | 'form' | 'approvals' | 'preview';
interface Draft { family_id?: string; name: string; description: string; outcome: Outcome; definition: Definition }

export function RequestWorkflows({ tabs }: { tabs?: ReactNode }) {
  const can = useCan();
  const admin = can('request_workflow.save');
  const [rows, setRows] = useState<RequestWorkflow[] | null>(null);
  const [people, setPeople] = useState<PersonName[]>([]);
  const [editing, setEditing] = useState<Draft | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [proposals, setProposals] = useState<RequestProposalItem[]>([]);
  const [declining, setDeclining] = useState<RequestProposalItem | null>(null);
  const toast = useToast();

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

  if (editing) {
    return <Editor draft={editing} people={people} onCancel={() => setEditing(null)} onSaved={() => { setEditing(null); load(); }} />;
  }

  return (
    <Page
      title="Workflows"
      description="Intake forms for asking for a vendor, and the approvals each request goes through before the vendor is created."
    >
      {tabs}
      <div role="tabpanel" id="workflows-requests">
        <VStack gap={4}>
          <Text type="supporting">
            Intake forms people fill in to ask for a vendor, and who approves them. Each saved change is a new version;
            requests already started keep the version they began under.
          </Text>
          {admin && <HStack gap={2} wrap="wrap">
            <Button label="Start from New Vendor template" variant="primary" size="sm" clickAction={fromTemplate} />
            <Button label="Blank workflow" variant="secondary" size="sm" onClick={() => setEditing({
              name: '', description: '', outcome: 'existing_vendor',
              definition: { sections: [], steps: [{ id: 'finance', label: 'Finance' }], complete: { mode: 'manual' } },
            })} />
          </HStack>}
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
          {error && <Banner status="error" title="Couldn't load request workflows" description={error} />}
          {!rows && !error && <Spinner label="Loading" />}
          {rows && rows.length === 0 && <Text type="supporting">No request workflows yet.</Text>}
          {rows?.map(w => {
            const count = fieldsOf(w.definition).length;
            return (
              <Card key={w.family_id}>
                <VStack gap={3}>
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
                  <HStack gap={3} vAlign="center" wrap="wrap">
                    {count > 0 && <Text type="supporting">{count} custom {count === 1 ? 'field' : 'fields'}</Text>}
                    <ol className="payvy-milestones payvy-milestones-inline">
                      {w.definition.steps.map(s => <li key={s.id} data-state="pending">
                        <Text weight="semibold">{s.label}</Text><Text type="supporting">{describe(s, name)}</Text>
                      </li>)}
                    </ol>
                  </HStack>
                </VStack>
              </Card>
            );
          })}
        </VStack>
      </div>
    </Page>
  );
}

function Editor({ draft, people, onCancel, onSaved }: { draft: Draft; people: PersonName[]; onCancel: () => void; onSaved: () => void }) {
  const toast = useToast();
  const [d, setD] = useState<Draft>(draft);
  const [tab, setTab] = useState<EditorTab>('basics');
  const [openField, setOpenField] = useState<string | null>(null);
  const [openStep, setOpenStep] = useState<string | null>(() => (draft.definition.steps.length === 1 ? draft.definition.steps[0]!.id : null));
  const [tried, setTried] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [previewCore, setPreviewCore] = useState<Core>({});
  const [previewAnswers, setPreviewAnswers] = useState<Answers>({});

  const def = d.definition;
  const setDef = (patch: Partial<Definition>) => setD(x => ({ ...x, definition: { ...x.definition, ...patch } }));
  const sections = def.sections ?? [];
  const setSections = (next: FormSection[]) => setDef({ sections: next });
  const allFields = useMemo(() => fieldsOf(def), [def]);
  const issues = useMemo(() => [...(d.name.trim() ? [] : ['Give the workflow a name.']), ...problems(def, d.outcome)], [d, def]);
  const hasTaxField = useMemo(
    () => allFields.some(f => f.type === 'file' && (f.doc_kind === 'w9' || f.doc_kind === 'w8')),
    [allFields],
  );
  const missingTaxField = d.outcome === 'new_vendor' && !!def.complete?.require_w9 && !hasTaxField;
  const taken = () => new Set([...sections.map(s => s.id), ...allFields.map(f => f.id)]);
  const personName = (a: string) => people.find(p => p.actor === a)?.name ?? a;

  async function save() {
    setTried(true);
    setError(null);
    if (issues.length > 0) return;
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

  function addW9Field() {
    const ids = taken();
    const fieldId = slug('w9', ids);
    const w9Field: FormField = { id: fieldId, label: 'W-9 (or W-8 for a foreign vendor)', type: 'file', doc_kind: 'w9', required: true };
    const docIdx = sections.findIndex(s => /document/i.test(s.title));
    if (docIdx >= 0) {
      setSections(sections.map((s, i) => i === docIdx ? { ...s, fields: [w9Field, ...s.fields] } : s));
    } else {
      setSections([{ id: slug('documents', ids), title: 'Documents', fields: [w9Field] }, ...sections]);
    }
    toast({ body: 'Added W-9 upload field to the Form tab' });
  }

  const move = <T,>(list: T[], i: number, by: number) => {
    const next = [...list];
    const j = i + by;
    if (j < 0 || j >= next.length) return next;
    [next[i], next[j]] = [next[j]!, next[i]!];
    return next;
  };

  const title = d.name.trim() || 'New request workflow';
  const saveLabel = d.family_id ? 'Save as new version' : 'Save workflow';
  const shownPreview = useMemo(() => visibleFields(def, previewCore, previewAnswers), [def, previewCore, previewAnswers]);
  const previewSteps = useMemo(() => preview(def, previewCore, previewAnswers), [def, previewCore, previewAnswers]);

  return (
    <Page
      above={<div><Button label="← Request workflows" variant="ghost" size="sm" onClick={onCancel} /></div>}
      title={title}
      description={d.family_id
        ? 'Saving creates a new version; requests in flight keep the version they started under.'
        : 'Configure what this request does, any extra questions, and who approves it.'}
      actions={
        <HStack gap={2}>
          <Button label="Cancel" variant="ghost" size="sm" onClick={onCancel} />
          <Button label={saveLabel} variant="primary" size="sm" clickAction={save} />
        </HStack>
      }
    >
      <TabList value={tab} onChange={v => setTab(v as EditorTab)} hasDivider role="tablist">
        <Tab value="basics" label="1. Basics" panelId="rw-basics" />
        <Tab value="form" label={allFields.length ? `2. Form (${allFields.length})` : '2. Form'} panelId="rw-form" />
        <Tab value="approvals" label={`3. Approvals (${def.steps.length})`} panelId="rw-approvals" />
        <Tab value="preview" label="Preview" panelId="rw-preview" />
      </TabList>

      {tried && issues.length > 0 && (
        <Banner status="warning" title="Before saving" description={<ul>{issues.map(p => <li key={p}>{p}</li>)}</ul>} />
      )}
      {error && <Banner status="error" title="Couldn't save" description={error} />}

      {tab === 'basics' && (
        <div role="tabpanel" id="rw-basics">
          <VStack gap={5}>
            <Card><VStack gap={4}>
              <TextInput label="Name" isRequired value={d.name} onChange={name => setD(x => ({ ...x, name }))} placeholder="New vendor" />
              <TextArea label="Description" isOptional value={d.description} onChange={description => setD(x => ({ ...x, description }))}
                description="Shown when someone picks a request type." />
            </VStack></Card>

            <Card><VStack gap={4}>
              <VStack gap={1}>
                <Heading level={2}>When approved</Heading>
                {d.family_id && <Text type="supporting">A workflow's outcome can't change; start a new workflow for a different one.</Text>}
              </VStack>
              <div className="payvy-choice-grid" role="radiogroup" aria-label="When approved">
                {OUTCOMES.map(o => (
                  <button key={o.value} type="button" role="radio" aria-checked={d.outcome === o.value}
                    disabled={!!d.family_id} className="payvy-choice-card"
                    onClick={() => setD(x => ({
                      ...x, outcome: o.value,
                      definition: o.value === 'new_vendor' ? x.definition
                        : { ...x.definition, complete: { ...x.definition.complete, require_w9: false } },
                    }))}>
                    <Text weight="semibold">{o.label}</Text>
                    <Text type="supporting">{o.description}</Text>
                  </button>
                ))}
              </div>
              <Divider />
              <SegmentedControl label="Final step" value={def.complete?.mode ?? 'manual'} onChange={v => setDef({ complete: { ...def.complete, mode: v as 'auto' | 'manual' } })}>
                <SegmentedControlItem value="manual" label="Finance completes it" />
                <SegmentedControlItem value="auto" label="Automatic after last approval" />
              </SegmentedControl>
              <VStack gap={2}>
                <CheckboxInput label="Require the expected amount" value={!!def.require_amount} onChange={v => setDef({ require_amount: v })} />
                {d.outcome === 'new_vendor' && (
                  <VStack gap={2}>
                    <CheckboxInput label="Require a W-9 or W-8 before the vendor is created"
                      value={!!def.complete?.require_w9} onChange={v => setDef({ complete: { ...def.complete, require_w9: v } })} />
                    {missingTaxField && (
                      <HStack gap={2} vAlign="center" wrap="wrap">
                        <Text type="supporting">Requiring a W-9 needs a file field for a W-9 or W-8 on the Form tab.</Text>
                        <Button label="Add W-9 field" variant="secondary" size="sm" onClick={addW9Field} />
                      </HStack>
                    )}
                  </VStack>
                )}
              </VStack>
            </VStack></Card>

            <div className="payvy-builder-footer">
              <span />
              <Button label="Next: Form →" variant="secondary" size="sm" onClick={() => setTab('form')} />
            </div>
          </VStack>
        </div>
      )}

      {tab === 'form' && (
        <div role="tabpanel" id="rw-form">
          <VStack gap={4}>
            <Text type="supporting">
              Every request already asks for the vendor's name, billing email, purpose, expected amount, and owner.
              Add any extra questions or document uploads below. Bank details are never asked for here.
            </Text>

            {sections.length === 0 && (
              <Card>
                <VStack gap={3}>
                  <Text type="supporting">No extra sections yet. Add a section for documents, security checks, or policy notices — or continue straight to Approvals.</Text>
                  <div><Button label="Add section" variant="secondary" size="sm"
                    onClick={() => setSections([{ id: slug('section', taken()), title: '', fields: [] }])} /></div>
                </VStack>
              </Card>
            )}

            {sections.map((s, si) => (
              <Card key={s.id}>
                <VStack gap={3}>
                  <div className="payvy-builder-section-head">
                    <TextInput label="Section title" isLabelHidden placeholder="Section title (e.g. Documents)"
                      value={s.title} onChange={title => setSections(sections.map((x, i) => i === si ? { ...x, title } : x))} />
                    <Button label="Up" variant="ghost" size="sm" isDisabled={si === 0} onClick={() => setSections(move(sections, si, -1))} />
                    <Button label="Down" variant="ghost" size="sm" isDisabled={si === sections.length - 1} onClick={() => setSections(move(sections, si, 1))} />
                    <Button label="Remove section" variant="ghost" size="sm" onClick={() => setSections(sections.filter((_, i) => i !== si))} />
                  </div>

                  {s.fields.length > 0 && (
                    <div className="payvy-builder-list">
                      {s.fields.map((f, fi) => (
                        <FieldRow key={f.id} field={f} open={openField === f.id}
                          onToggle={() => setOpenField(openField === f.id ? null : f.id)}
                          earlier={[...sections.slice(0, si).flatMap(x => x.fields), ...s.fields.slice(0, fi)]}
                          canUp={fi > 0} canDown={fi < s.fields.length - 1}
                          onChange={nf => setSections(sections.map((x, i) => i === si ? { ...x, fields: x.fields.map((y, j) => j === fi ? nf : y) } : x))}
                          onMove={by => setSections(sections.map((x, i) => i === si ? { ...x, fields: move(x.fields, fi, by) } : x))}
                          onRemove={() => {
                            if (openField === f.id) setOpenField(null);
                            setSections(sections.map((x, i) => i === si ? { ...x, fields: x.fields.filter((_, j) => j !== fi) } : x));
                          }} />
                      ))}
                    </div>
                  )}

                  <div><Button label="Add field" variant="secondary" size="sm" onClick={() => {
                    const id = slug('field', taken());
                    setSections(sections.map((x, i) => i === si ? { ...x, fields: [...x.fields, { id, label: '', type: 'text' } as FormField] } : x));
                    setOpenField(id);
                  }} /></div>
                </VStack>
              </Card>
            ))}

            {sections.length > 0 && (
              <div><Button label="Add section" variant="secondary" size="sm"
                onClick={() => setSections([...sections, { id: slug('section', taken()), title: '', fields: [] }])} /></div>
            )}

            <div className="payvy-builder-footer">
              <Button label="← Basics" variant="ghost" size="sm" onClick={() => setTab('basics')} />
              <Button label="Next: Approvals →" variant="secondary" size="sm" onClick={() => setTab('approvals')} />
            </div>
          </VStack>
        </div>
      )}

      {tab === 'approvals' && (
        <div role="tabpanel" id="rw-approvals">
          <VStack gap={4}>
            <Text type="supporting">
              Steps run in order. A step naming nobody goes to any Admin or Payment releaser; a named reviewer can hold Vendor owner alone.
              Requesters never review their own requests.
            </Text>

            <Card>
              <VStack gap={3}>
                <div className="payvy-builder-list">
                  {def.steps.map((s, i) => (
                    <StepRow key={s.id} index={i} step={s} open={openStep === s.id}
                      onToggle={() => setOpenStep(openStep === s.id ? null : s.id)}
                      people={people} personName={personName} fields={allFields}
                      canUp={i > 0} canDown={i < def.steps.length - 1}
                      onChange={ns => setDef({ steps: def.steps.map((x, j) => j === i ? ns : x) })}
                      onMove={by => setDef({ steps: move(def.steps, i, by) })}
                      onRemove={def.steps.length > 1 ? () => {
                        if (openStep === s.id) setOpenStep(null);
                        setDef({ steps: def.steps.filter((_, j) => j !== i) });
                      } : undefined} />
                  ))}
                </div>
                <div><Button label="Add step" variant="secondary" size="sm" onClick={() => {
                  const ids = new Set(def.steps.map(s => s.id));
                  const id = slug('step', ids);
                  setDef({ steps: [...def.steps, { id, label: '' }] });
                  setOpenStep(id);
                }} /></div>
              </VStack>
            </Card>

            <div className="payvy-builder-footer">
              <Button label="← Form" variant="ghost" size="sm" onClick={() => setTab('form')} />
              <Button label={saveLabel} variant="primary" size="sm" clickAction={save} />
            </div>
          </VStack>
        </div>
      )}

      {tab === 'preview' && (
        <div role="tabpanel" id="rw-preview">
          <VStack gap={4}>
            <Banner status="info" title="Interactive preview"
              description="Try answering questions below to see how conditional fields, notices, and approval steps react." />
            <Card>
              <VStack gap={2}>
                <Text type="supporting" weight="semibold">Approval milestones</Text>
                <ol className="payvy-milestones payvy-milestones-inline">
                  {previewSteps.map(s => (
                    <li key={s.id} data-state={s.state}>
                      <Text weight="semibold">{s.label || 'Untitled step'}</Text>
                      <Text type="supporting">{s.state === 'skipped' ? `Skipped: ${s.reason}` : s.describe}</Text>
                    </li>
                  ))}
                  <li data-state="pending">
                    <Text weight="semibold">{d.outcome === 'new_vendor' ? 'Vendor created' : 'Filed with the vendor'}</Text>
                    <Text type="supporting">{def.complete?.mode === 'auto' ? 'Automatically' : 'By finance'}</Text>
                  </li>
                </ol>
              </VStack>
            </Card>
            <RequestForm
              outcome={d.outcome} def={def} core={previewCore} answers={previewAnswers}
              shown={shownPreview} people={people} vendors={[{ id: 'preview', name: 'Sample Vendor' }]}
              documents={[]} problems={new Map()} editable
              onCore={patch => setPreviewCore(c => ({ ...c, ...patch }))}
              onAnswer={(fid, v) => setPreviewAnswers(a => ({ ...a, [fid]: v }))}
            />
          </VStack>
        </div>
      )}
    </Page>
  );
}

function summarizePredicate(p: Predicate, fields: FormField[]): string {
  const fieldLabel = CORE_FIELD_LABELS[p.field] ?? (fields.find(f => f.id === p.field)?.label || p.field);
  const opLabel = OPS.find(o => o.value === p.op)?.label ?? p.op;
  const isMoney = p.field === 'expected_amount_cents' || fields.find(f => f.id === p.field)?.type === 'money';
  const fmt = (v: unknown) => (v === true ? 'Yes' : v === false ? 'No' : isMoney && typeof v === 'number' ? dollars(v) : String(v ?? ''));
  const val = Array.isArray(p.value) ? p.value.map(fmt).join(', ') : fmt(p.value);
  return `If ${fieldLabel} ${opLabel} ${val || '…'}`;
}

function fieldSummary(f: FormField, earlier: FormField[]): string {
  const kind = f.type === 'file' ? `File (${docKindLabel(f.doc_kind)})`
    : FIELD_TYPES.find(t => t.value === f.type)?.label ?? f.type;
  const parts = [kind];
  if (f.type !== 'notice') parts.push(f.required ? 'Required' : 'Optional');
  if (f.show_when) parts.push(summarizePredicate(f.show_when, earlier));
  return parts.join(' · ');
}

function FieldRow({ field: f, open, onToggle, earlier, canUp, canDown, onChange, onMove, onRemove }: {
  field: FormField; open: boolean; onToggle: () => void; earlier: FormField[];
  canUp: boolean; canDown: boolean;
  onChange: (f: FormField) => void; onMove: (by: number) => void; onRemove: () => void;
}) {
  const [showHelp, setShowHelp] = useState(!!f.help);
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
    <div className="payvy-builder-item">
      <div className="payvy-builder-summary">
        <button type="button" className="payvy-builder-summary-btn" aria-expanded={open} onClick={onToggle}>
          <span className="payvy-builder-summary-text">
            <span className="payvy-builder-summary-title">{f.label.trim() || 'Untitled field'}</span>
            <span className="payvy-builder-summary-meta">{fieldSummary(f, earlier)}</span>
          </span>
        </button>
        <div className="payvy-builder-summary-actions">
          <Button label={open ? 'Done' : 'Edit'} variant="ghost" size="sm" onClick={onToggle} />
          <Button label="↑" variant="ghost" size="sm" isDisabled={!canUp} onClick={() => onMove(-1)} />
          <Button label="↓" variant="ghost" size="sm" isDisabled={!canDown} onClick={() => onMove(1)} />
          <Button label="Remove" variant="ghost" size="sm" onClick={onRemove} />
        </div>
      </div>

      {open && (
        <div className="payvy-builder-item-body">
          <VStack gap={3}>
            <div className="payvy-builder-pair">
              <TextInput label="Label" value={f.label} placeholder="e.g. Will this vendor handle PII?" onChange={label => set({ label })} />
              <Selector label="Type" value={f.type} onChange={v => retype(v as FieldType)} options={FIELD_TYPES} />
            </div>
            {f.type === 'single_select' && (
              <DraftText label="Options" description="Separated by commas."
                value={f.options} format={list} parse={unlist} onChange={options => set({ options } as Partial<FormField>)} />
            )}
            {f.type === 'file' && (
              <Selector label="Document kind" value={f.doc_kind} options={DOC_KINDS}
                onChange={v => set({ doc_kind: v } as Partial<FormField>)} />
            )}
            {f.type === 'notice' && <>
              <TextArea label="Notice text" value={f.text} onChange={text => set({ text } as Partial<FormField>)} />
              <DraftText label="Link" description="Label | https://…" isOptional
                value={f.links ?? []} format={links => links.map(l => `${l.label} | ${l.url}`).join('')}
                parse={v => { const [label = '', url = ''] = v.split('|').map(s => s.trim()); return url ? [{ label: label || url, url }] : []; }}
                onChange={links => set({ links } as Partial<FormField>)} />
            </>}
            {f.type !== 'notice' && (showHelp || !!f.help) && (
              <TextInput label="Help text" isOptional value={f.help ?? ''} onChange={help => set({ help: help || undefined })} />
            )}
            {f.show_when && (
              <Condition label="Show only when" value={f.show_when} fields={earlier} onChange={show_when => set({ show_when })} />
            )}
            <HStack gap={3} vAlign="center" wrap="wrap">
              {f.type !== 'notice' && <CheckboxInput label="Required" value={!!f.required} onChange={required => set({ required })} />}
              {f.type !== 'notice' && !showHelp && !f.help && (
                <Button label="+ Help text" variant="ghost" size="sm" onClick={() => setShowHelp(true)} />
              )}
              {!f.show_when && (
                <Condition label="Show only when" value={undefined} fields={earlier} onChange={show_when => set({ show_when })} />
              )}
            </HStack>
          </VStack>
        </div>
      )}
    </div>
  );
}

function StepRow({ index, step: s, open, onToggle, people, personName, fields, canUp, canDown, onChange, onMove, onRemove }: {
  index: number; step: ApprovalStep; open: boolean; onToggle: () => void;
  people: PersonName[]; personName: (a: string) => string; fields: FormField[];
  canUp: boolean; canDown: boolean;
  onChange: (s: ApprovalStep) => void; onMove: (by: number) => void; onRemove?: () => void;
}) {
  const set = (patch: Partial<ApprovalStep>) => onChange({ ...s, ...patch });
  const approvers = s.approvers ?? [];
  const metaParts = [describe({ ...s, min_amount_cents: undefined, when: undefined }, personName)];
  if (s.min_amount_cents != null) metaParts.push(`From ${dollars(s.min_amount_cents)}`);
  if (s.when) metaParts.push(summarizePredicate(s.when, fields));

  return (
    <div className="payvy-builder-item">
      <div className="payvy-builder-summary">
        <button type="button" className="payvy-builder-summary-btn" aria-expanded={open} onClick={onToggle}>
          <span className="payvy-builder-step-num">{index + 1}</span>
          <span className="payvy-builder-summary-text">
            <span className="payvy-builder-summary-title">{s.label.trim() || 'Untitled step'}</span>
            <span className="payvy-builder-summary-meta">{metaParts.join(' · ')}</span>
          </span>
        </button>
        <div className="payvy-builder-summary-actions">
          <Button label={open ? 'Done' : 'Edit'} variant="ghost" size="sm" onClick={onToggle} />
          <Button label="↑" variant="ghost" size="sm" isDisabled={!canUp} onClick={() => onMove(-1)} />
          <Button label="↓" variant="ghost" size="sm" isDisabled={!canDown} onClick={() => onMove(1)} />
          {onRemove && <Button label="Remove" variant="ghost" size="sm" onClick={onRemove} />}
        </div>
      </div>

      {open && (
        <div className="payvy-builder-item-body">
          <VStack gap={3}>
            <div className="payvy-builder-pair">
              <TextInput label="Step" value={s.label} placeholder="e.g. Security review" onChange={label => set({ label })} />
              <DraftText label="Minimum amount" isOptional placeholder="Any amount"
                value={s.min_amount_cents} format={c => (c == null ? '' : (c / 100).toFixed(2))} parse={toCents}
                onChange={min_amount_cents => set({ min_amount_cents })} />
            </div>
            <MultiSelector label="Reviewed by" placeholder="Any Admin or Payment releaser" triggerDisplay="badges"
              options={people.map(p => ({ value: p.actor, label: p.name }))} value={approvers}
              onChange={next => set({ approvers: next, require: next.length > 1 ? (s.require ?? 'any') : 'any' })} />
            {approvers.length > 1 && (
              <SegmentedControl label="Needs" value={s.require ?? 'any'} onChange={v => set({ require: v as 'any' | 'all' })}>
                <SegmentedControlItem value="any" label="Any one of them" />
                <SegmentedControlItem value="all" label="All of them" />
              </SegmentedControl>
            )}
            <Condition label="Only when" value={s.when} fields={fields} onChange={when => set({ when })} />
          </VStack>
        </div>
      )}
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

  if (!value) return <div><Button label={`+ ${label}…`} variant="ghost" size="sm" isDisabled={!options.length}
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
