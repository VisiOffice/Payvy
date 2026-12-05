// One request. Its requester fills it in (a draft, or sent back for
// changes) with the approval milestones updating live in the left rail;
// reviewers see the answers, attachments, possible duplicate vendors, and
// act on the step they're on. Every action is a command; the server decides.
import { useCallback, useEffect, useMemo, useState } from 'react';
import { useNavigate, useParams } from 'react-router';
import { Badge } from '@astryxdesign/core/Badge';
import { Banner } from '@astryxdesign/core/Banner';
import { BreadcrumbItem, Breadcrumbs } from '@astryxdesign/core/Breadcrumbs';
import { Button } from '@astryxdesign/core/Button';
import { Card } from '@astryxdesign/core/Card';
import { CheckboxInput } from '@astryxdesign/core/CheckboxInput';
import { Dialog, DialogHeader } from '@astryxdesign/core/Dialog';
import { Heading } from '@astryxdesign/core/Heading';
import { HStack } from '@astryxdesign/core/HStack';
import { Link } from '@astryxdesign/core/Link';
import { NumberInput } from '@astryxdesign/core/NumberInput';
import { Spinner } from '@astryxdesign/core/Spinner';
import { Text } from '@astryxdesign/core/Text';
import { TextInput } from '@astryxdesign/core/TextInput';
import { useToast } from '@astryxdesign/core/Toast';
import { VStack } from '@astryxdesign/core/VStack';
import { Page } from '../Page';
import { run } from '../api/client';
import { useCan } from '../permissions';
import { ReasonDialog } from '../inbox/ReasonDialog';
import { deliveryLabel, isDeliveryProblem, requestEmails, type RequestEmail } from '../notifications/billEmail';
import { DocumentLink, RequestForm } from '../requests/Form';
import {
  LIFECYCLE, preview, visibleFields, type Answers, type Core, type PersonName, type RequestView, type StepProgress,
} from '../requests/model';

type Open = 'send_back' | 'decline' | 'complete' | null;

export function RequestPage() {
  const { id = '' } = useParams();
  const navigate = useNavigate();
  const toast = useToast();
  const can = useCan();
  const [view, setView] = useState<RequestView | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [people, setPeople] = useState<PersonName[]>([]);
  const [vendors, setVendors] = useState<{ id: string; name: string }[]>([]);
  const [core, setCore] = useState<Core>({});
  const [answers, setAnswers] = useState<Answers>({});
  const [dirty, setDirty] = useState(false);
  const [tried, setTried] = useState(false);
  const [busy, setBusy] = useState(false);
  const [open, setOpen] = useState<Open>(null);
  const [emails, setEmails] = useState<RequestEmail[]>([]);
  // Who was emailed is company-wide information: a Vendor owner alone
  // never sees it (the server refuses them too).
  const seesEmails = can('request_notification.list');

  const take = useCallback((v: RequestView) => {
    setView(v);
    setCore(v.request.core);
    setAnswers(v.request.answers);
    setDirty(false);
  }, []);
  const load = useCallback(() => {
    run<RequestView>('request.get', { request_id: id }).then(r => { take(r.result); setError(null); }, e => setError(e.message));
  }, [id, take]);
  useEffect(load, [load]);
  const lifecycle = view?.request.lifecycle;
  const revision = view?.request.revision;
  useEffect(() => {
    if (!seesEmails || !lifecycle) return;
    requestEmails(id).then(setEmails, () => setEmails([]));
  }, [id, seesEmails, lifecycle, revision]);
  useEffect(() => {
    run<{ people: PersonName[] }>('request.people', {}).then(r => setPeople(r.result.people), () => {});
    run<{ vendors: { id: string; name: string }[] }>('vendor.list', {}).then(r => setVendors(r.result.vendors), () => {});
  }, []);
  const name = (a: string) => people.find(p => p.actor === a)?.name ?? a;

  const def = view?.workflow.definition;
  const editable = !!view?.can_edit;
  const shown = useMemo(
    () => (def ? (editable ? visibleFields(def, core, answers) : new Set(view!.visible_fields)) : new Set<string>()),
    [def, editable, core, answers, view],
  );
  const milestones: StepProgress[] = !view || !def ? [] : editable ? preview(def, core, answers) : view.progress.steps;
  const problems = new Map((tried || view?.request.lifecycle === 'sent_back' ? view?.problems ?? [] : []).map(p => [p.field, p.message]));

  async function act<R>(fn: () => Promise<{ result: R }>, done: string, after?: (r: R) => void): Promise<void> {
    setBusy(true);
    try {
      const r = await fn();
      toast({ body: done });
      after?.(r.result);
    } catch (e) {
      toast({ body: e instanceof Error ? e.message : String(e), type: 'error' });
      throw e;
    } finally {
      setBusy(false);
    }
  }

  async function save(): Promise<RequestView | null> {
    if (!dirty || !view) return view;
    const nulls = (before: Record<string, unknown>, after: Record<string, unknown>) =>
      Object.fromEntries([...Object.keys(before).filter(k => !(k in after)).map(k => [k, null]), ...Object.entries(after)]);
    const r = await run<RequestView>('request.update', {
      request_id: id,
      core: nulls(view.request.core as Record<string, unknown>, core as Record<string, unknown>),
      answers: nulls(view.request.answers, answers),
    });
    take(r.result);
    return r.result;
  }

  async function submit() {
    setTried(true);
    setBusy(true);
    try {
      await save();
      const r = await run<RequestView>('request.submit', { request_id: id });
      take(r.result);
      toast({ body: 'Submitted for review' });
    } catch (e) {
      load();
      toast({ body: e instanceof Error ? e.message : String(e), type: 'error' });
    } finally {
      setBusy(false);
    }
  }

  if (error) return <Page title="Request"><Banner status="error" title="Couldn't load this request" description={error} /></Page>;
  if (!view || !def) return <Spinner label="Loading" />;
  const r = view.request;
  const title = r.core.vendor_name || view.vendor?.name || view.workflow.name;
  const lc = LIFECYCLE[r.lifecycle];

  return (
    <Page wide
      above={<Breadcrumbs><BreadcrumbItem href="/requests">Requests</BreadcrumbItem><BreadcrumbItem isCurrent>{title}</BreadcrumbItem></Breadcrumbs>}
      title={<HStack gap={2} vAlign="center"><span>{title}</span><Badge label={lc.label} variant={lc.variant} /></HStack>}
      tabTitle={title}
      description={`${view.workflow.name} · requested by ${name(r.requested_by)}${r.revision > 1 ? ` · revision ${r.revision}` : ''}`}
      actions={<HStack gap={2}>
        {editable && <Button label="Save draft" variant="secondary" size="sm" isDisabled={busy || !dirty}
          clickAction={() => act(async () => ({ result: await save() }), 'Saved')} />}
        {editable && <Button label={r.lifecycle === 'sent_back' ? 'Resubmit' : 'Submit request'} variant="primary" size="sm"
          isDisabled={busy} clickAction={submit} />}
        {view.can_withdraw && <Button label="Withdraw" variant="ghost" size="sm" isDisabled={busy}
            clickAction={() => act(() => run<RequestView>('request.withdraw', { request_id: id }), 'Withdrawn', take)} />}
      </HStack>}
    >
      <div className="payvy-request-layout">
        <aside className="payvy-request-rail" aria-label="Progress">
          <VStack gap={5}>
            <VStack gap={2}>
              <Text type="supporting" weight="semibold">Step 1: General information</Text>
              <ul className="payvy-checklist">
                <li data-done={!problems.size || ![...problems.keys()].some(k => !def.sections?.some(s => s.fields.some(f => f.id === k)))}>General information</li>
                {(def.sections ?? []).filter(s => s.fields.some(f => shown.has(f.id))).map(s => (
                  <li key={s.id} data-done={!s.fields.some(f => problems.has(f.id))}>{s.title}</li>
                ))}
              </ul>
            </VStack>
            <VStack gap={2}>
              <Text type="supporting" weight="semibold">Step 2: Approval milestones</Text>
              <ol className="payvy-milestones">
                {milestones.map(s => (
                  <li key={s.id} data-state={s.state}>
                    <Text weight="semibold">{s.label}</Text>
                    <Text type="supporting">{
                      s.state === 'skipped' ? `Skipped: ${s.reason}`
                        : s.state === 'done' ? `Approved by ${(s.by ?? []).map(name).join(', ')}`
                        : s.state === 'active' ? `Waiting on ${view.progress.waiting_on.length ? view.progress.waiting_on.map(name).join(', ') : 'an Admin or Payment releaser'}`
                        : s.describe
                    }</Text>
                  </li>
                ))}
                <li data-state={r.lifecycle === 'completed' ? 'done' : 'pending'}>
                  <Text weight="semibold">{view.workflow.outcome === 'new_vendor' ? 'Vendor created' : 'Filed with the vendor'}</Text>
                  <Text type="supporting">{def.complete?.mode === 'auto' ? 'Automatically, after the last approval' : 'By finance, after the last approval'}</Text>
                </li>
              </ol>
            </VStack>
          </VStack>
        </aside>

        <VStack gap={5}>
          {r.lifecycle === 'sent_back' && <Banner status="warning" title={`Sent back by ${name(r.sent_back_by ?? '')}`}
            description={`${r.sent_back_note ?? ''} Change what's needed and resubmit; approvals start over.`} />}
          {r.lifecycle === 'declined' && <Banner status="error" title={`Declined by ${name(r.decided_by ?? '')}`} description={r.decline_reason ?? ''} />}
          {r.lifecycle === 'completed' && r.vendor_id && <Banner status="success"
            title={view.workflow.outcome === 'new_vendor' ? 'The vendor was created' : 'Filed with the vendor'}
            description={view.workflow.outcome === 'new_vendor' && can('vendor.invite_payee')
              ? <Link href={`/vendors/${r.vendor_id}?tab=payment&invite=1`}>Open the vendor to send them a bank details invite</Link>
              : <Link href={`/vendors/${r.vendor_id}`}>Open the vendor</Link>} />}
          {view.duplicates.length > 0 && !r.vendor_id && <Banner status="warning" title="This may be a vendor you already have"
            description={<VStack gap={1}>{view.duplicates.map(d => <span key={d.vendor_id}>
              <Link href={`/vendors/${d.vendor_id}`}>{d.name}</Link> — same {d.matched.map(m => m.replace('_', ' ')).join(', ')}
            </span>)}</VStack>} />}
          {view.turn && !view.turn.can_act && view.turn.message && r.lifecycle === 'submitted' && !editable &&
            <Banner status="info" title={withNames(view.turn.message, people)} />}

          {r.lifecycle === 'submitted' && (view.turn?.can_act || view.can_send_back || view.can_decline || view.progress.approved) && (
            <Card><HStack gap={2} wrap="wrap" vAlign="center">
              <Text weight="semibold">{view.progress.approved ? 'Every step is approved.'
                : view.workflow.definition.steps.find(s => s.id === view.turn?.step_id)?.label}</Text>
              <span style={{ flex: 1 }} />
              {view.progress.approved && view.completion_blocked && <Text type="supporting">{view.completion_blocked}</Text>}
              {view.turn?.can_act && <Button label="Approve" variant="primary" size="sm" isDisabled={busy}
                clickAction={() => act(() => run<RequestView>('request.approve', { request_id: id, step_id: view.turn!.step_id }), 'Approved', take)} />}
              {view.can_complete && <Button label={view.workflow.outcome === 'new_vendor' ? 'Approve & create vendor' : 'Complete'}
                variant="primary" size="sm" isDisabled={busy} onClick={() => setOpen('complete')} />}
              {view.can_send_back && <Button label="Send back" variant="secondary" size="sm" isDisabled={busy} onClick={() => setOpen('send_back')} />}
              {view.can_decline && <Button label="Decline" variant="destructive" size="sm" isDisabled={busy} onClick={() => setOpen('decline')} />}
            </HStack></Card>
          )}

          <RequestForm outcome={view.workflow.outcome} def={def} core={core} answers={answers} shown={shown}
            people={people} vendors={view.vendor ? [view.vendor, ...vendors.filter(v => v.id !== view.vendor!.id)] : vendors}
            documents={view.documents} problems={problems} editable={editable}
            onCore={patch => { setCore(c => strip({ ...c, ...patch })); setDirty(true); }}
            onAnswer={(fid, v) => { setAnswers(a => strip({ ...a, [fid]: v })); setDirty(true); }}
            onUpload={async (file, kind, fieldId, content) => {
              await save();
              const res = await run<RequestView>('request.upload_document', {
                request_id: id, filename: file.name, content_base64: content,
                kind: kind as 'w9', ...(fieldId ? { field_id: fieldId } : {}),
              });
              take(res.result);
              toast({ body: `Attached ${file.name}` });
            }} />

          {view.documents.some(d => !d.field_id) && <Card><VStack gap={2}>
            <Heading level={2}>Other documents</Heading>
            {view.documents.filter(d => !d.field_id).map(d => <DocumentLink key={d.id} d={d} />)}
          </VStack></Card>}

          {view.approvals.length > 0 && <Card><VStack gap={2}>
            <Heading level={2}>History</Heading>
            {view.approvals.map(a => <Text key={a.id} type="supporting">
              {name(a.actor)} approved {view.workflow.definition.steps.find(s => s.id === a.step_id)?.label ?? a.step_id}
              {a.revision !== r.revision ? ` (revision ${a.revision})` : ''} · {new Date(a.approved_at).toLocaleString()}
              {a.note ? ` — ${a.note}` : ''}
            </Text>)}
          </VStack></Card>}

          {seesEmails && emails.length > 0 && <Card><VStack gap={2}>
            <Heading level={2}>Emails</Heading>
            {emails.map(m => <VStack key={m.id} gap={1}>
              <HStack gap={2} wrap="wrap" vAlign="center">
                <Text>{m.subject} · {name(m.actor)}</Text>
                <Badge label={deliveryLabel(m.status, 'notification')} variant={isDeliveryProblem(m.status) ? 'warning' : 'neutral'} />
              </HStack>
              <Text type="supporting">
                {m.step_id ? `${view.workflow.definition.steps.find(s => s.id === m.step_id)?.label ?? m.step_id} · ` : ''}
                {m.revision !== r.revision ? `revision ${m.revision} · ` : ''}{new Date(m.at).toLocaleString()}
                {m.reason ? ` — ${m.reason}` : ''}
              </Text>
            </VStack>)}
          </VStack></Card>}
        </VStack>
      </div>

      {open === 'send_back' && <ReasonDialog title="Send back for changes" actionLabel="Send back" isRequired
        onClose={() => setOpen(null)}
        onSubmit={note => act(() => run<RequestView>('request.send_back', { request_id: id, note }), 'Sent back', v => { take(v); setOpen(null); }).then(() => {})} />}
      {open === 'decline' && <ReasonDialog title="Decline this request" actionLabel="Decline" isRequired
        onClose={() => setOpen(null)}
        onSubmit={reason => act(() => run<RequestView>('request.decline', { request_id: id, reason }), 'Declined', v => { take(v); setOpen(null); }).then(() => {})} />}
      {open === 'complete' && <CompleteDialog view={view} ownerName={name(r.owner_actor)} canSetWorkflow={can('workflow.accept')}
        onClose={() => setOpen(null)}
        onDone={v => {
          take(v); setOpen(null);
          if (v.next?.vendor_id) navigate(`/vendors/${v.next.vendor_id}?tab=payment&invite=1`);
        }} />}
    </Page>
  );
}

/** Drops cleared values, so the server sees them removed. */
function strip<T extends object>(o: T): T {
  return Object.fromEntries(Object.entries(o).filter(([, v]) => v !== undefined && v !== null && v !== '')) as T;
}

/** The server's messages name people by actor; show their names. One pass,
 *  longest actor first, so one actor inside another's never half-matches. */
function withNames(message: string, people: PersonName[]) {
  if (!people.length) return message;
  const escape = (s: string) => s.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
  const byActor = new Map(people.map(p => [p.actor, p.name]));
  const actors = [...byActor.keys()].sort((a, b) => b.length - a.length).map(escape);
  return message.replace(new RegExp(`(?<![\\w.+-])(${actors.join('|')})(?![\\w+-]|\\.\\w)`, 'g'), a => byActor.get(a) ?? a);
}

function CompleteDialog({ view, ownerName, canSetWorkflow, onClose, onDone }: {
  view: RequestView; ownerName: string; canSetWorkflow: boolean; onClose: () => void; onDone: (v: RequestView) => void;
}) {
  const c = view.request.core;
  const isNew = view.workflow.outcome === 'new_vendor';
  const [vendorName, setVendorName] = useState(c.vendor_name ?? '');
  const [email, setEmail] = useState(c.email ?? '');
  const [terms, setTerms] = useState<number | null>(c.terms_days ?? null);
  const [ownerApproves, setOwnerApproves] = useState(false);
  const [error, setError] = useState<string | null>(null);

  async function complete() {
    setError(null);
    try {
      const r = await run<RequestView>('request.complete', {
        request_id: view.request.id,
        ...(isNew ? { vendor_name: vendorName, email, ...(terms != null ? { terms_days: terms } : {}), owner_approves_bills: ownerApproves } : {}),
      });
      onDone(r.result);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  }

  return (
    <Dialog isOpen onOpenChange={o => !o && onClose()} width={480} purpose="form">
      <DialogHeader title={isNew ? 'Create the vendor' : 'Complete this request'} onOpenChange={o => !o && onClose()} />
      <VStack gap={4} padding={4}>
        {isNew ? <>
          <TextInput label="Vendor name" isRequired value={vendorName} onChange={setVendorName} />
          <TextInput label="Billing email" value={email} onChange={setEmail} />
          <NumberInput label="Payment terms (days)" isOptional value={terms} min={0} max={365} onChange={setTerms} />
          {canSetWorkflow && <CheckboxInput label={`Have ${ownerName} approve bills from this vendor`} value={ownerApproves}
            onChange={setOwnerApproves} isDisabled={!view.owner_can_approve_bills}
            description={view.owner_can_approve_bills ? undefined : `${ownerName} can't approve bills: give them the Approver role first.`} />}
          <Text type="supporting">Next you'll be offered to send the vendor an invite to enter their own bank details.</Text>
        </> : <Text>The request's documents are filed with {view.vendor?.name}.</Text>}
        {error && <Banner status="error" title={error} />}
        <HStack gap={2} hAlign="end">
          <Button label="Cancel" variant="ghost" onClick={onClose} />
          <Button label={isNew ? 'Create vendor' : 'Complete'} variant="primary" clickAction={complete} isDisabled={isNew && !vendorName.trim()} />
        </HStack>
      </VStack>
    </Dialog>
  );
}
