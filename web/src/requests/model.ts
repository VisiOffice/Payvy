// Request workflows as the app sees them, and a mirror of the pure rules in
// payvy-domain/src/requests.rs (visibility, step skipping, evaluate) so the
// intake form can show its approval milestones live as answers change.
// Change both together; the server still decides.

export type Outcome = 'new_vendor' | 'existing_vendor';
export type Lifecycle = 'draft' | 'submitted' | 'sent_back' | 'completed' | 'declined' | 'withdrawn';
export type DocKind = 'w9' | 'w8' | 'order_form' | 'sow' | 'contract' | 'coi' | 'other';
export type Op = 'eq' | 'neq' | 'in' | 'gte' | 'lt';

export const DOC_KINDS: { value: DocKind; label: string }[] = [
  { value: 'w9', label: 'W-9' }, { value: 'w8', label: 'W-8' }, { value: 'order_form', label: 'Order form' },
  { value: 'sow', label: 'SOW' }, { value: 'contract', label: 'Contract' }, { value: 'coi', label: 'Certificate of insurance' },
  { value: 'other', label: 'Other' },
];
export const docKindLabel = (k: string) => DOC_KINDS.find(d => d.value === k)?.label ?? k;

export const LIFECYCLE: Record<Lifecycle, { label: string; variant: 'neutral' | 'info' | 'warning' | 'success' | 'error' }> = {
  draft: { label: 'Draft', variant: 'neutral' },
  submitted: { label: 'In review', variant: 'info' },
  sent_back: { label: 'Sent back', variant: 'warning' },
  completed: { label: 'Completed', variant: 'success' },
  declined: { label: 'Declined', variant: 'error' },
  withdrawn: { label: 'Withdrawn', variant: 'neutral' },
};

export const OUTCOMES: { value: Outcome; label: string; description: string }[] = [
  { value: 'new_vendor', label: 'New vendor', description: 'Completing a request creates the vendor.' },
  { value: 'existing_vendor', label: 'Existing vendor', description: 'A renewal or new contract: completing files its documents with the vendor.' },
];

export const PAYMENT_METHODS = [
  { value: 'ach', label: 'ACH' }, { value: 'check', label: 'Check' }, { value: 'domestic_wire', label: 'Domestic wire' },
  { value: 'card', label: 'Card' }, { value: 'other', label: 'Other' },
] as const;

export interface Predicate { field: string; op: Op; value: unknown }

export type FieldKind =
  | { type: 'text' } | { type: 'long_text' } | { type: 'money' } | { type: 'number' }
  | { type: 'single_select'; options: string[] } | { type: 'yes_no' } | { type: 'date' } | { type: 'person' }
  | { type: 'file'; doc_kind: DocKind }
  | { type: 'notice'; text: string; links?: { label: string; url: string }[] };
export type FieldType = FieldKind['type'];

export type FormField = { id: string; label: string; help?: string; required?: boolean; show_when?: Predicate } & FieldKind;
export interface FormSection { id: string; title: string; description?: string; fields: FormField[] }
export interface ApprovalStep {
  id: string; label: string; approvers?: string[]; require?: 'any' | 'all';
  min_amount_cents?: number; when?: Predicate;
}
export interface Definition {
  require_amount?: boolean;
  sections?: FormSection[];
  steps: ApprovalStep[];
  complete?: { mode?: 'auto' | 'manual'; require_w9?: boolean };
}

export interface RequestWorkflow {
  id: string; family_id: string; version: number; status: 'active' | 'superseded' | 'archived';
  name: string; description: string; outcome: Outcome; definition: Definition;
  created_by: string; created_at: string;
}

export interface Core {
  owner_actor?: string; purpose?: string; expected_amount_cents?: number; spend_kind?: 'one_time' | 'recurring';
  vendor_name?: string; email?: string; phone?: string; website?: string; terms_days?: number;
  account_number?: string; preferred_method?: string; vendor_id?: string;
}
export type Answers = Record<string, unknown>;

export interface StepProgress {
  id: string; label: string; describe: string;
  state: 'done' | 'skipped' | 'active' | 'pending'; at?: string; by?: string[]; reason?: string;
}
export interface Progress { steps: StepProgress[]; active_step?: string; waiting_on: string[]; approved: boolean }

export type VendorDocumentStatus = 'submitted' | 'accepted' | 'rejected' | 'superseded';
export type ExpiryState = 'expired' | 'expiring_soon' | 'valid';

export interface VendorDocument {
  id: string;
  request_id: string | null;
  vendor_id: string | null;
  document_id?: string | null;
  field_id: string | null;
  kind: DocKind;
  filename: string;
  content_type: string;
  size_bytes: number;
  expires_on?: string | null;
  expiry_state?: ExpiryState | null;
  days_until_expiry?: number | null;
  note?: string | null;
  status?: VendorDocumentStatus;
  accepted_by?: string | null;
  accepted_at?: string | null;
  rejected_by?: string | null;
  rejected_at?: string | null;
  rejection_reason?: string | null;
  superseded_by?: string | null;
  superseded_at?: string | null;
  uploaded_by: string;
  uploaded_at: string;
}

export interface VendorDocumentRequest {
  id: string;
  vendor_id: string;
  kind: DocKind;
  due_on: string | null;
  note: string | null;
  status: 'open' | 'fulfilled' | 'cancelled';
  created_by: string;
  created_at: string;
  fulfilled_by_document_id: string | null;
  fulfilled_at: string | null;
  cancelled_by: string | null;
  cancelled_at: string | null;
  overdue?: boolean;
}

export interface VendorTaxId {
  type: 'ein' | 'ssn';
  last4: string;
  source_document_id: string | null;
  updated_by: string;
  updated_at: string;
}

export interface VendorDocumentExpiry {
  today: string;
  within_days: number;
  expired_count: number;
  expiring_soon_count: number;
}

export interface Request {
  id: string; workflow_id: string; outcome: Outcome; lifecycle: Lifecycle; revision: number;
  requested_by: string; owner_actor: string; vendor_id: string | null; core: Core; answers: Answers;
  sent_back_note: string | null; sent_back_by: string | null; decline_reason: string | null; decided_by: string | null;
  created_at: string; updated_at: string; submitted_at: string | null; closed_at: string | null;
}

export interface Turn { step_id: string; can_act: boolean; refusal?: { code: string }; message?: string; others: string[] }

export interface RequestView {
  request: Request;
  workflow: RequestWorkflow;
  progress: Progress;
  turn: Turn | null;
  approvals: { id: string; revision: number; step_id: string; actor: string; note: string | null; approved_at: string }[];
  documents: VendorDocument[];
  visible_fields: string[];
  problems: { field: string; message: string }[];
  vendor: { id: string; name: string; owner_actor: string | null } | null;
  duplicates: { vendor_id: string; name: string; email: string | null; owner_actor: string | null; matched: string[] }[];
  can_edit: boolean;
  can_withdraw: boolean;
  can_send_back: boolean;
  can_decline: boolean;
  owner_can_approve_bills: boolean;
  can_complete: boolean;
  completion_blocked: string | null;
  next?: { vendor_id: string; invite_payee: { email: string | null; method: string | null; say: string } };
}

export interface RequestSummary extends Record<string, unknown> {
  id: string; workflow: { id: string; name: string; version: number }; outcome: Outcome; lifecycle: Lifecycle;
  revision: number; requested_by: string; owner_actor: string; vendor_id: string | null; vendor_name: string | null;
  purpose: string | null; expected_amount_cents: number | null; active_step: string | null;
  active_step_label: string | null; waiting_on: string[]; approved: boolean; can_act: boolean; may_review: boolean;
  sent_back_note: string | null; created_at: string; updated_at: string; submitted_at: string | null;
  action?: 'approve' | 'complete' | 'revise';
}

export interface PersonName { actor: string; name: string }

// ── The rules, mirrored ─────────────────────────────────────────────────────

const CORE_REFS = ['owner_actor', 'purpose', 'expected_amount_cents', 'spend_kind', 'vendor_name', 'email', 'terms_days', 'preferred_method'];
export const CORE_FIELD_LABELS: Record<string, string> = {
  owner_actor: 'Owner', purpose: 'Purpose', expected_amount_cents: 'Expected amount', spend_kind: 'One-time or recurring',
  vendor_name: 'Vendor name', email: 'Billing email', terms_days: 'Payment terms (days)', preferred_method: 'Preferred payment method',
};

export const fieldsOf = (def: Definition): FormField[] => (def.sections ?? []).flatMap(s => s.fields);

function blank(v: unknown) {
  return v === undefined || v === null || (typeof v === 'string' && v.trim() === '');
}

function lookup(core: Core, answers: Answers, field: string): unknown {
  const v = CORE_REFS.includes(field) ? (core as Record<string, unknown>)[field] : answers[field];
  return blank(v) ? undefined : v;
}

const same = (a: unknown, b: unknown) =>
  typeof a === 'number' && typeof b === 'number' ? a === b : JSON.stringify(a) === JSON.stringify(b);

export function holds(p: Predicate, core: Core, answers: Answers): boolean {
  const v = lookup(core, answers, p.field);
  switch (p.op) {
    case 'eq': return v !== undefined && same(v, p.value);
    case 'neq': return !(v !== undefined && same(v, p.value));
    case 'in': return v !== undefined && Array.isArray(p.value) && p.value.some(x => same(v, x));
    case 'gte': return typeof v === 'number' && typeof p.value === 'number' && v >= p.value;
    case 'lt': return typeof v === 'number' && typeof p.value === 'number' && v < p.value;
  }
}

export function visibleFields(def: Definition, core: Core, answers: Answers): Set<string> {
  const shown = new Set<string>();
  const ids = new Set(fieldsOf(def).map(f => f.id));
  for (const f of fieldsOf(def)) {
    const p = f.show_when;
    if (!p || ((!ids.has(p.field) || shown.has(p.field)) && holds(p, core, answers))) shown.add(f.id);
  }
  return shown;
}

export function skipReason(step: ApprovalStep, core: Core, answers: Answers): string | null {
  if (step.min_amount_cents != null && core.expected_amount_cents != null && core.expected_amount_cents < step.min_amount_cents)
    return `under ${dollars(step.min_amount_cents)}`;
  if (step.when && !holds(step.when, core, answers)) return "its condition doesn't apply";
  return null;
}

/** The milestones for answers not yet submitted: which steps apply. */
export function preview(def: Definition, core: Core, answers: Answers): StepProgress[] {
  return def.steps.map(s => {
    const reason = skipReason(s, core, answers);
    return { id: s.id, label: s.label, describe: describe(s), state: reason ? 'skipped' : 'pending', reason: reason ?? undefined };
  });
}

export function describe(s: ApprovalStep, names: (a: string) => string = a => a): string {
  const approvers = s.approvers ?? [];
  const who = approvers.length === 0 ? 'any Admin or Payment releaser'
    : approvers.length === 1 ? names(approvers[0]!)
    : `${s.require === 'all' ? 'all of' : 'any of'} ${approvers.map(names).join(', ')}`;
  const conds = [
    ...(s.min_amount_cents != null ? [`from ${dollars(s.min_amount_cents)}`] : []),
    ...(s.when ? ['when its condition holds'] : []),
  ];
  return conds.length ? `${who} (${conds.join(', ')})` : who;
}

export function dollars(cents: number): string {
  return (cents / 100).toLocaleString('en-US', { style: 'currency', currency: 'USD' });
}

const VALID_ID = /^[a-z0-9_-]{1,40}$/;
const BANK = /\b(routing|aba|iban|swift|bic)\b|sort code|bank account|account and routing/i;
const RESERVED = ['owner_actor', 'purpose', 'expected_amount_cents', 'spend_kind', 'vendor_name', 'email', 'phone', 'website', 'terms_days', 'account_number', 'preferred_method', 'vendor_id'];

/** Quick feedback in the builder, mirroring RequestWorkflowDef::validate. */
export function problems(def: Definition, outcome: Outcome): string[] {
  const out: string[] = [];
  if (!def.steps.length) out.push('Add at least one approval step.');
  if (def.complete?.require_w9 && outcome !== 'new_vendor') out.push('Requiring a W-9 applies to new-vendor workflows only.');
  if (def.complete?.require_w9 && !(def.sections ?? []).some(sec => sec.fields.some(f => f.type === 'file' && (f.doc_kind === 'w9' || f.doc_kind === 'w8'))))
    out.push('Requiring a W-9 needs a file field for a W-9 or W-8, so the requester can attach one.');
  const ids = new Set<string>();
  const known = new Map<string, FieldType | 'core'>(CORE_REFS.map(r => [r, 'core']));
  const check = (owner: string, p?: Predicate) => {
    if (!p) return;
    const kind = known.get(p.field);
    if (!kind) out.push(`${owner}: the condition must refer to a built-in field or an earlier field.`);
    else if (kind === 'file' || kind === 'notice') out.push(`${owner}: a condition can't refer to a file or notice.`);
    else if ((p.op === 'gte' || p.op === 'lt') && !['money', 'number'].includes(kind)
      && !(kind === 'core' && ['expected_amount_cents', 'terms_days'].includes(p.field)))
      out.push(`${owner}: "at least" and "under" compare amounts and numbers only.`);
  };
  for (const s of def.sections ?? []) {
    if (!VALID_ID.test(s.id)) out.push(`Section id "${s.id}" must be a-z, 0-9, _ or -.`);
    if (ids.has(s.id)) out.push(`"${s.id}" is used twice.`); ids.add(s.id);
    if (!s.title.trim()) out.push('Every section needs a title.');
    for (const f of s.fields) {
      if (!VALID_ID.test(f.id)) out.push(`Field id "${f.id}" must be a-z, 0-9, _ or -.`);
      if (RESERVED.includes(f.id)) out.push(`"${f.id}" is a built-in field's id.`);
      if (ids.has(f.id)) out.push(`"${f.id}" is used twice.`); ids.add(f.id);
      if (!f.label.trim()) out.push(`Field ${f.id} needs a label.`);
      if (f.type !== 'notice' && (BANK.test(f.label) || BANK.test(f.id.replace(/[_-]/g, ' '))))
        out.push(`${f.label || f.id}: a request never asks for bank details; the vendor gives them through the payee invite.`);
      if (f.type === 'single_select' && (!f.options.length || new Set(f.options.map(o => o.trim())).size !== f.options.length || f.options.some(o => !o.trim())))
        out.push(`${f.label || f.id}: a choice needs different, non-empty options.`);
      if (f.type === 'notice' && !f.text.trim()) out.push(`${f.label || f.id}: a notice needs text.`);
      if (f.type === 'notice' && (f.links ?? []).some(l => !l.url.startsWith('https://')))
        out.push(`${f.label || f.id}: notice links must start with https://.`);
      check(f.label || f.id, f.show_when);
      known.set(f.id, f.type);
    }
  }
  const stepIds = new Set<string>();
  for (const s of def.steps) {
    if (!VALID_ID.test(s.id)) out.push(`Step id "${s.id}" must be a-z, 0-9, _ or -.`);
    if (stepIds.has(s.id)) out.push(`Step "${s.id}" is used twice.`); stepIds.add(s.id);
    if (!s.label.trim()) out.push('Every step needs a label.');
    if (s.require === 'all' && !(s.approvers ?? []).length) out.push(`${s.label}: "all of" needs a list of approvers.`);
    check(s.label || s.id, s.when);
  }
  return out;
}

/** A field id from a label: "Will they handle PII?" → "will_they_handle_pii". */
export function slug(label: string, taken: Set<string>): string {
  const base = label.toLowerCase().replace(/[^a-z0-9]+/g, '_').replace(/^_+|_+$/g, '').slice(0, 32) || 'field';
  let id = base;
  for (let n = 2; taken.has(id) || RESERVED.includes(id); n++) id = `${base}_${n}`;
  return id;
}
