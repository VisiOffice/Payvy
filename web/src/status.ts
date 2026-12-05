// Plain words for where a bill stands and what happened to it.
type Variant = 'neutral' | 'info' | 'success' | 'warning' | 'error';

const STATUS: Record<string, { label: string; variant: Variant }> = {
  awaiting_approval: { label: 'Needs approval', variant: 'warning' },
  awaiting_release: { label: 'Ready to pay', variant: 'info' },
  ready_to_pay: { label: 'Pays automatically', variant: 'info' },
  held: { label: 'On hold', variant: 'neutral' },
  waiting_for: { label: 'Waiting', variant: 'neutral' },
  released: { label: 'Released', variant: 'neutral' },
  paid: { label: 'Paid', variant: 'success' },
  rejected: { label: 'Rejected', variant: 'error' },
  void: { label: 'Void', variant: 'neutral' },
};

/** A bill's evaluated status (or its closed state) as a badge. */
export interface ReleaseContext {
  payment_status?: string | null;
  payment_bank?: string | null;
  released_to_card?: boolean;
  outside_payment?: { state: string } | null;
}
export function billStatus(s: string, context?: ReleaseContext): { label: string; variant: Variant } {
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
};

/** An event kind like `bill.created` as words. */
export function eventLabel(kind: string): string {
  return EVENT[kind] ?? sentence(kind.split('.').pop() ?? kind);
}

function sentence(s: string): string {
  const t = s.replaceAll('_', ' ');
  return t.charAt(0).toUpperCase() + t.slice(1);
}
