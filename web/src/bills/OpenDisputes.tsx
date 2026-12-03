// A vendor's open disputes, on its page: each withheld amount, why,
// and a link to the bill.
import { useCallback, useEffect, useState } from 'react';
import { Card } from '@astryxdesign/core/Card';
import { Heading } from '@astryxdesign/core/Heading';
import { Link } from '@astryxdesign/core/Link';
import { Text } from '@astryxdesign/core/Text';
import { VStack } from '@astryxdesign/core/VStack';
import { run } from '../api/client';
import { date, money } from '../money';

interface Row {
  id: string;
  bill_id: string;
  disputed_cents: number;
  reason: string;
  opened_by: string;
  opened_at: string;
}

export function OpenDisputes({ vendorId, bills }: {
  vendorId: string;
  bills: { bill: { id: string; invoice_number: string } }[] | null;
}) {
  const [rows, setRows] = useState<Row[] | null>(null);
  const load = useCallback(async () => {
    try {
      const r = await run<{ disputes: Row[] }>('bill.disputes', { vendor_id: vendorId, status: 'open' });
      setRows(r.result.disputes);
    } catch {
      setRows([]);
    }
  }, [vendorId]);
  useEffect(() => { void load(); }, [load]);
  if (!rows || rows.length === 0) return null;
  const total = rows.reduce((sum, r) => sum + r.disputed_cents, 0);
  const invoiceOf = (billId: string) => bills?.find((b) => b.bill.id === billId)?.bill.invoice_number ?? '';
  return (
    <VStack gap={3}>
      <Heading level={2}>Open disputes</Heading>
      <Card>
        <VStack gap={2}>
          <Text type="supporting">{rows.length} open · {money(total)} withheld in total</Text>
          {rows.map((r) => (
            <Text key={r.id}>
              <Link href={`/bills/${r.bill_id}`}>Invoice {invoiceOf(r.bill_id)}</Link>
              {' · '}{money(r.disputed_cents)} — {r.reason}
              <Text type="supporting"> by {r.opened_by} on {date(r.opened_at)}</Text>
            </Text>
          ))}
        </VStack>
      </Card>
    </VStack>
  );
}
