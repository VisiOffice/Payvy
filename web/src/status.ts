// Plain words for where a bill stands and what happened to it.
type Variant = 'neutral' | 'info' | 'success' | 'warning' | 'error';

const STATUS: Record<string, { label: string; variant: Variant }> = {
  awaiting_approval: { label: 'Needs approval', variant: 'warning' },
  awaiting_release: { label: 'Ready to pay', variant: 'info' },
  ready_to_pay: { label: 'Pays automatically', variant: 'info' },
  held: { label: 'On hold', variant: 'neutral' },
  waiting_for: { label: 'Waiting', variant: 'neutral' },
  waiting_until: { label: 'Waiting', variant: 'neutral' },
  released: { label: 'Released', variant: 'neutral' },
  paid: { label: 'Paid', variant: 'success' },
  rejected: { label: 'Rejected', variant: 'error' },
  void: { label: 'Void', variant: 'neutral' },
};

function shortCalendarDate(iso: string): string {
  const d = new Date(`${iso.slice(0, 10)}T00:00:00`);
  return d.toLocaleDateString('en-US', { month: 'short', day: 'numeric' });
}

/** A bill's evaluated status (or its closed state) as a badge. */
export interface ReleaseContext {
  payment_status?: string | null;
  payment_bank?: string | null;
  released_to_card?: boolean;
  outside_payment?: { state: string } | null;
  progress?: unknown;
}
export function billStatus(s: string, context?: ReleaseContext): { label: string; variant: Variant } {
  if (s === 'waiting_until' && context && typeof context.progress === 'object' && context.progress !== null) {
    const p = context.progress as { until?: string; days_after?: number; reason?: string; what?: string; rule_cause?: { rule: string; action: string } | null };
    if (p.rule_cause && typeof p.until === 'string') {
      return { label: `Waiting until ${shortCalendarDate(p.until)} (rule ${p.rule_cause.rule})`, variant: 'neutral' };
    }
    if (typeof p.until === 'string') {
      const when = shortCalendarDate(p.until);
      const extra = typeof p.days_after === 'number' ? p.days_after : 0;
      const label =
        extra === 0
          ? `Waiting until ${when}, after the period ends`
          : extra === 1
            ? `Waiting until ${when} (1 day after period ends)`
            : `Waiting until ${when} (${extra} days after period ends)`;
      return { label, variant: 'neutral' };
    }
    if (typeof p.reason === 'string' && p.reason) {
      return { label: `Waiting · ${p.reason}`, variant: 'neutral' };
    }
  }
  if (s === 'released' && context) {
    if (context.payment_status === 'awaiting_bank_approval') {
      const bank = context.payment_bank;
      return { label: 'Waiting for approval at ' + (bank ? bank[0]!.toUpperCase() + bank.slice(1) : 'the bank'), variant: 'warning' };
    }
    if (context.payment_status === 'submitting' || context.payment_status === 'pending') return { label: 'Payment on its way', variant: 'info' };
    if (context.payment_status === 'exported') return { label: 'Exported (NACHA)', variant: 'warning' };
    if (!context.released_to_card && !context.outside_payment && 'payment_status' in context) return { label: 'To be marked paid', variant: 'neutral' };
  }
  return STATUS[s] ?? { label: sentence(s), variant: 'neutral' };
}

const EVENT: Record<string, string> = {
  'remittance.queued': 'Remittance email queued',
  'remittance.not_sent': 'Remittance not sent',
  'remittance.sending': 'Remittance email sending',
  'remittance.delivery': 'Remittance delivery updated',
  'remittance.settings_changed': 'Remittance settings changed',
  'vendor.remittance_email_set': 'Remittance address set',
  'vendor.remittance_email_cleared': 'Remittance address cleared',
  'vendor.remittance_mode_set': 'Remittance override changed',
  'notification.queued': 'Email notification queued',
  'notification.sending': 'Email sending started',
  'notification.delivery': 'Email delivery updated',
  'request_notification.queued': 'Email notification queued',
  'request_notification.sending': 'Email sending started',
  'request_notification.delivery': 'Email delivery updated',
  'bill.created': 'Bill entered',
  'document.filed': 'Invoice filed',
  'document.unfiled': 'Returned to inbox',
  'po.match_applied': 'Purchase order matched',
  'po.allocation_accepted': 'PO allocation accepted',
  'bill.invoice_received': 'Invoice received again',
  'bill.revision_accepted': 'Revision accepted',
  'bill.revision_rejected': 'Revision rejected',
  'bill.approved': 'Approved',
  'bill.rejected': 'Rejected',
  'bill.released': 'Released for payment',
  'bill.auto_released': 'Paid automatically by its workflow',
  'bill.signalled': 'Signal received',
  'bill.paid': 'Paid',
  'bill.payment_failed': 'Payment failed',
  'bill.payment_returned': 'Payment returned',
  'bill.voided': 'Voided',
  'bill.pages_arranged': 'Pages rearranged',
  'bill.custom_changed': 'Details updated',
  'bill.message_drafted': 'Message drafted',
  'bill.message_sent': 'Message sent to the vendor',
  'bill.message_received': 'Vendor replied',
  'bill.message_sending': 'Message email sending',
  'bill.message_delivery': 'Message email updated',
  'card.receipt_attached': 'Receipt attached',
  'card.receipt_detached': 'Receipt detached',
  'rule.proposed': 'Workflow rules proposed',
  'rule.accepted': 'Workflow rules accepted',
  'rule.declined': 'Workflow rules declined',
  'vendor_group.defined': 'Vendor group defined',
  'vendor_group.retired': 'Vendor group retired',
  'vendor.group_added': 'Added to vendor group',
  'vendor.group_removed': 'Removed from vendor group',
};

/** An event kind like `bill.created` as words. */
export function eventLabel(kind: string, payload?: { credit_id?: string; credit_number?: string; charge_id?: string }): string {
  if (kind === 'document.filed' && payload?.credit_id) return `Filed with credit ${payload.credit_number ?? payload.credit_id}`;
  if (kind === 'document.filed' && payload?.charge_id) return 'Filed as card receipt';
  return EVENT[kind] ?? sentence(kind.split('.').pop() ?? kind);
}

function sentence(s: string): string {
  const t = s.replaceAll('_', ' ');
  return t.charAt(0).toUpperCase() + t.slice(1);
}
