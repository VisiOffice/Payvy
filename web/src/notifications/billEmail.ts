// Both outboxes use the same delivery states. Their subjects and suppression reasons differ.
import { run } from '../api/client';

interface MailRow {
  id: string;
  email: string;
  status: string;
  reason: string | null;
  created_at: string;
  finished_at: string | null;
}
interface Notice extends MailRow { action: string; step_id: string; reminder: number }
interface Remittance extends MailRow { kind: string; suppressed_by: string | null; payment_later: string | null }

export interface BillEmail {
  id: string;
  source: 'notification' | 'remittance';
  subject: string;
  recipient: string;
  status: string;
  at: string;
  reason?: string;
  paymentLater?: string;
}

const reasons: Record<string, string> = {
  rate_limited: 'The email provider is busy. A retry is scheduled.',
  rate_limit_exhausted: 'The provider kept refusing requests. Retries have stopped.',
  provider_refused: 'The provider refused this message. An administrator can check the sender and recipient.',
  provider_uncertain: 'The provider did not confirm receipt. The message will not be resent automatically.',
  interrupted_send: 'Sending was interrupted. The message will not be resent automatically.',
  no_longer_actionable: 'The person no longer needs this notice, or approval reminders were switched off.',
  company_off: 'Remittance emails are off for the company.',
  vendor_never: 'Remittance emails are off for this vendor.',
  no_address: 'The vendor has no remittance address.',
  opted_out: 'A person chose to skip this remittance.',
  address_changed: 'The remittance address changed before sending.',
  payment_not_sent: 'The payment is no longer marked as sent.',
};
export function deliveryReason(reason?: string | null) {
  return reason ? reasons[reason] ?? reason.replaceAll('_', ' ') : undefined;
}
export function isDeliveryProblem(status?: string): status is 'failed' | 'unknown' {
  return status === 'failed' || status === 'unknown';
}
export function deliveryLabel(status: string, source: BillEmail['source']) {
  const labels: Record<string, string> = {
    queued: 'Queued', sending: 'Sending', sent: 'Sent to provider', logged: 'Logged only',
    failed: 'Failed', unknown: 'Delivery uncertain', cancelled: source === 'notification' ? 'No longer needed' : 'Not sent',
  };
  return labels[status] ?? status;
}

export async function workflowEmails(billId: string): Promise<BillEmail[]> {
  const { result } = await run<{ notifications: Notice[] }>('notification.list', { bill_id: billId });
  return result.notifications.map(n => ({
    id: n.id, source: 'notification', status: n.status, at: n.finished_at ?? n.created_at,
    subject: n.reminder ? `Approval reminder ${n.reminder}` : n.action === 'approve' ? 'Approval needed' : 'Ready for payment release',
    recipient: [n.email, n.step_id].filter(Boolean).join(' · '), reason: deliveryReason(n.reason),
  }));
}
export async function remittanceEmails(billId: string): Promise<BillEmail[]> {
  const { result } = await run<{ remittances: Remittance[] }>('remittance.list', { bill_id: billId });
  const kinds: Record<string, string> = { bank: 'Bank payment', card: 'Card on file', outside: 'Paid another way' };
  return result.remittances.map(n => ({
    id: n.id, source: 'remittance', status: n.status, at: n.finished_at ?? n.created_at,
    subject: kinds[n.kind] ?? n.kind, recipient: n.email ? `To ${n.email}` : '',
    reason: n.reason === 'opted_out' && n.suppressed_by ? `Skipped by ${n.suppressed_by}.` : deliveryReason(n.reason),
    paymentLater: n.payment_later ? `Payment later ${n.payment_later === 'returned' ? 'returned' : 'failed'}. No follow-up email was sent.` : undefined,
  }));
}

interface RequestNotice extends MailRow { kind: string; step_id: string; revision: number; reminder: number; actor: string }
export interface RequestEmail { id: string; subject: string; actor: string; status: string; at: string; reason?: string; revision: number; step_id: string }
const requestSubjects: Record<string, string> = {
  approve: 'Approval needed', complete: 'Ready to complete', sent_back: 'Sent back for changes',
  completed: 'Request completed', declined: 'Request declined',
};
export async function requestEmails(requestId: string): Promise<RequestEmail[]> {
  const { result } = await run<{ notifications: RequestNotice[] }>('request_notification.list', { request_id: requestId });
  return result.notifications.map(n => ({
    id: n.id, actor: n.actor, status: n.status, at: n.finished_at ?? n.created_at, revision: n.revision, step_id: n.step_id,
    subject: n.reminder ? `Approval reminder ${n.reminder}` : requestSubjects[n.kind] ?? n.kind,
    reason: deliveryReason(n.reason),
  }));
}
