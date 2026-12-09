import { useEffect, useState } from 'react';
import { Badge } from '@astryxdesign/core/Badge';
import { Button } from '@astryxdesign/core/Button';
import { Heading } from '@astryxdesign/core/Heading';
import { Text } from '@astryxdesign/core/Text';
import { date } from '../money';
import { eventLabel } from '../status';
import { type BillEmail, deliveryLabel, deliveryReason, isDeliveryProblem, remittanceEmails, workflowEmails } from '../notifications/billEmail';

export interface BillEvent {
  id: number;
  kind: string;
  actor: string;
  at: string;
  payload?: { credit_id?: string; credit_number?: string; filename?: string; summary?: string; status?: string; reason?: string; remittance_id?: string; notification_id?: string; body?: string };
}

interface ActivityItem {
  key: string;
  at: string;
  title: string;
  actor?: string;
  body?: string;
  problem?: { recipient?: string; reason?: string };
}

function timeline(history: BillEvent[], mail: BillEmail[]) {
  const emails = new Map(mail.map(message => [message.id, message]));
  const reported = new Set<string>();
  const items: ActivityItem[] = history.map(h => {
    const item: ActivityItem = {
      key: String(h.id), at: h.at, actor: h.actor === 'workflow' ? 'Automatic workflow' : h.actor,
      title: eventLabel(h.kind, h.payload),
    };
    if (h.kind === 'bill.pages_arranged' && h.payload?.summary) item.title += `: ${h.payload.summary}`;
    if (
      (h.kind === 'bill.message_drafted' || h.kind === 'bill.message_sent' || h.kind === 'bill.message_received') &&
      h.payload?.body
    ) {
      item.body = h.payload.body;
    }
    if (h.kind === 'bill.document_attached') item.title = `Attached supporting document ${h.payload?.filename ?? ''}`.trim();
    if (h.kind === 'bill.document_detached') item.title = `Returned supporting document ${h.payload?.filename ?? ''} to the inbox`.trim();
    const source = h.kind === 'remittance.delivery' ? 'remittance' : h.kind === 'notification.delivery' ? 'notification' : undefined;
    const status = h.payload?.status;
    if (source && isDeliveryProblem(status)) {
      const id = h.payload?.remittance_id ?? h.payload?.notification_id;
      const message = id ? emails.get(id) : undefined;
      if (id && message?.status === status) reported.add(id);
      item.title = problemTitle(source, status);
      item.problem = { recipient: message?.recipient, reason: deliveryReason(h.payload?.reason) ?? (message?.status === status ? message.reason : undefined) };
    }
    return item;
  });
  // A shared payment can have its delivery event on another bill. Also cover
  // updates from Refresh and messages older than the bill's audit-event window.
  for (const message of mail) {
    if (isDeliveryProblem(message.status) && !reported.has(message.id)) {
      items.push({ key: message.id, at: message.at, title: problemTitle(message.source, message.status), problem: message });
    }
  }
  // Events written together share a timestamp: the later one still comes first.
  items.sort((a, b) => Date.parse(b.at) - Date.parse(a.at) || (Number(b.key) || 0) - (Number(a.key) || 0));
  const days = new Map<string, ActivityItem[]>();
  for (const item of items) {
    const day = date(item.at);
    if (!days.has(day)) days.set(day, []);
    days.get(day)!.push(item);
  }
  return days;
}

function problemTitle(source: BillEmail['source'], status: string) {
  const name = source === 'remittance' ? 'Remittance email' : 'Notification email';
  return status === 'failed' ? `${name} failed` : `${name} delivery uncertain`;
}

function EmailRow({ message }: { message: BillEmail }) {
  return (
    <li>
      <div className="payvy-email-title">
        <Text weight="semibold">{message.subject}</Text>
        <Badge label={deliveryLabel(message.status, message.source)} variant={isDeliveryProblem(message.status) ? 'warning' : 'neutral'} />
        {message.paymentLater && <Badge label="Payment later failed" variant="warning" />}
      </div>
      <Text type="supporting">{[message.recipient, new Date(message.at).toLocaleString()].filter(Boolean).join(' · ')}</Text>
      {message.reason && <Text type="supporting">{message.reason}</Text>}
      {message.paymentLater && <Text type="supporting">{message.paymentLater}</Text>}
    </li>
  );
}

export function BillActivity({ billId, history }: { billId: string; history: BillEvent[] }) {
  const [revision, setRevision] = useState(0);
  const [mail, setMail] = useState<BillEmail[]>([]);
  const [errors, setErrors] = useState<string[]>([]);
  const [loading, setLoading] = useState(true);
  useEffect(() => {
    let live = true;
    setLoading(true);
    Promise.allSettled([workflowEmails(billId), remittanceEmails(billId)]).then(results => {
      if (!live) return;
      const messages: BillEmail[] = [];
      const failures: string[] = [];
      results.forEach((result, index) => {
        if (result.status === 'fulfilled') messages.push(...result.value);
        else failures.push(index === 0 ? 'Workflow notifications could not be loaded.' : 'Vendor remittances could not be loaded.');
      });
      setMail(messages);
      setErrors(failures);
      setLoading(false);
    });
    return () => { live = false; };
  }, [billId, revision, history]);

  const days = timeline(history, mail);
  let summary = mail.length ? 'View messages' : 'No messages yet';
  if (errors.length) summary = 'Couldn’t load all emails';
  if (mail.some(m => isDeliveryProblem(m.status))) summary = 'Delivery needs attention';
  if (loading) summary = 'Checking…';

  return (
    <section className="payvy-bill-activity" aria-label="Bill activity">
      <Heading level={2}>Bill history</Heading>
      {days.size === 0 && <Text type="supporting">No activity recorded yet.</Text>}
      {Array.from(days, ([day, items]) => (
        <section key={day} aria-label={day} className="payvy-activity-day">
          <h3>{day}</h3>
          <ol>
            {items.map(item => (
              <li key={item.key} className={item.problem ? 'payvy-activity-problem' : undefined}>
                {item.problem ? (
                  <details>
                    <summary>{item.title}</summary>
                    <div className="payvy-delivery-detail">
                      {item.problem.recipient && <Text type="supporting">{item.problem.recipient}</Text>}
                      <Text type="supporting">{item.problem.reason ?? 'No further delivery details were recorded.'}</Text>
                    </div>
                  </details>
                ) : <Text weight="semibold">{item.title}</Text>}
                {item.body && <Text>{item.body}</Text>}
                <div className="payvy-event-meta">
                  {item.actor && <>{item.actor} · </>}
                  <time dateTime={item.at}>{new Date(item.at).toLocaleTimeString([], { hour: 'numeric', minute: '2-digit' })}</time>
                </div>
              </li>
            ))}
          </ol>
        </section>
      ))}
      <details className="payvy-email-activity">
        <summary><strong>Email activity</strong><span>{summary}</span></summary>
        <div className="payvy-email-body">
          <div className="payvy-email-refresh"><Button label="Refresh" variant="ghost" size="sm" isDisabled={loading} clickAction={() => setRevision(n => n + 1)} /></div>
          {errors.map(error => <p role="alert" key={error}>{error}</p>)}
          {(['notification', 'remittance'] as const).map(source => {
            const messages = mail.filter(m => m.source === source);
            if (!messages.length) return null;
            return <section key={source}>
              <h3>{source === 'notification' ? 'Workflow notifications' : 'Vendor remittances'}</h3>
              <ul>{messages.map(m => <EmailRow key={m.id} message={m} />)}</ul>
            </section>;
          })}
          {!loading && !errors.length && !mail.length && <Text type="supporting">Approval notices, release notices and vendor remittances will appear here.</Text>}
          {mail.some(m => m.status === 'sent') && <Text type="supporting">“Sent to provider” means the email provider accepted the message. Inbox delivery is unconfirmed.</Text>}
        </div>
      </details>
    </section>
  );
}
