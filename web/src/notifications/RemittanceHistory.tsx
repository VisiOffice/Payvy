// Remittance delivery history on a bill's Activity tab: queued, sent,
// not sent (with the reason), and the payment later failing.
import { useCallback, useEffect, useState } from 'react';
import { Badge } from '@astryxdesign/core/Badge';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { HStack } from '@astryxdesign/core/HStack';
import { Spinner } from '@astryxdesign/core/Spinner';
import { Text } from '@astryxdesign/core/Text';
import { VStack } from '@astryxdesign/core/VStack';
import { run } from '../api/client';

interface Row {
  id: string;
  kind: 'bank' | 'card' | 'outside';
  email: string;
  status: string;
  reason: string | null;
  suppressed_by: string | null;
  payment_later: string | null;
  created_at: string;
  finished_at: string | null;
}

const LABEL: Record<string, string> = {
  queued: 'Queued', sending: 'Sending', sent: 'Sent to provider', logged: 'Logged only',
  failed: 'Failed', unknown: 'Delivery uncertain', cancelled: 'Not sent',
};
const KIND: Record<string, string> = { bank: 'Bank payment', card: 'Card on file', outside: 'Paid another way' };
const REASON: Record<string, string> = {
  company_off: 'Remittance emails are off for the company.',
  vendor_never: 'This vendor is set to never receive remittances.',
  no_address: 'No remittance address is set for this vendor.',
  opted_out: 'A person chose not to send this one.',
  address_changed: 'The remittance address changed before this was sent.',
  payment_not_sent: 'The payment is no longer sent.',
  rate_limited: 'The email provider is busy; a retry is scheduled.',
  rate_limit_exhausted: 'The email provider kept refusing requests; retries stopped.',
  provider_refused: 'The email provider refused this message.',
  provider_uncertain: 'The provider did not confirm the outcome. This message will not be resent automatically.',
  interrupted_send: 'Sending was interrupted. This message will not be resent automatically.',
};

export function RemittanceHistory({ billId }: { billId: string }) {
  const [open, setOpen] = useState(false);
  const [rows, setRows] = useState<Row[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const load = useCallback(async () => {
    try {
      setRows((await run<{ remittances: Row[] }>('remittance.list', { bill_id: billId })).result.remittances);
      setError(null);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  }, [billId]);
  useEffect(() => { if (open) void load(); }, [open, load]);
  return (
    <details onToggle={(e) => setOpen(e.currentTarget.open)}>
      <summary style={{ cursor: 'pointer', fontWeight: 600 }}>Remittance email</summary>
      {open && (
        <VStack gap={3} paddingBlock={3}>
          <HStack hAlign="between" gap={2}>
            <Text type="supporting">Sent means the email provider accepted it, not that it reached an inbox.</Text>
            <Button label="Refresh remittance" size="sm" variant="ghost" clickAction={load} />
          </HStack>
          {error && <Banner status="error" title="Couldn't load remittance history" description={error} />}
          {!rows && !error && <Spinner label="Loading remittance history" />}
          {rows?.length === 0 && (
            <Text type="supporting">No remittance for this bill. One is made when the payment goes out, if remittances are on for the company or this vendor.</Text>
          )}
          {rows?.map((n) => (
            <VStack key={n.id} gap={1}>
              <HStack gap={2} wrap="wrap">
                <Text weight="semibold">{KIND[n.kind] ?? n.kind}</Text>
                <Badge label={LABEL[n.status] ?? n.status} />
                {n.payment_later && <Badge label="Payment later failed" variant="warning" />}
              </HStack>
              <Text type="supporting">
                {n.status === 'cancelled' ? 'Not sent' : `To ${n.email}`} · {new Date(n.finished_at ?? n.created_at).toLocaleString()}
              </Text>
              {n.reason && (
                <Text type="supporting">
                  {REASON[n.reason] ?? n.reason}
                  {n.reason === 'opted_out' && n.suppressed_by ? ` Turned off by ${n.suppressed_by}.` : ''}
                </Text>
              )}
              {n.payment_later && (
                <Text type="supporting">The vendor was told this was paid; the payment later {n.payment_later === 'returned' ? 'was returned' : 'failed'}. No follow-up email was sent.</Text>
              )}
            </VStack>
          ))}
        </VStack>
      )}
    </details>
  );
}
