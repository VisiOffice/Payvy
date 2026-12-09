// Payments a vendor has been sent. Every field is the public one
// `portal.payments` returns: the same facts as a remittance.
import { useEffect, useState } from 'react';
import { useParams } from 'react-router';
import { Badge } from '@astryxdesign/core/Badge';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { Heading } from '@astryxdesign/core/Heading';
import { HStack } from '@astryxdesign/core/HStack';
import { Link } from '@astryxdesign/core/Link';
import { MetadataList, MetadataListItem } from '@astryxdesign/core/MetadataList';
import { Spinner } from '@astryxdesign/core/Spinner';
import { Text } from '@astryxdesign/core/Text';
import { VStack } from '@astryxdesign/core/VStack';
import { date, money } from '../money';
import { Frame } from './Invoices';
import { PortalError, usePortal, type Whoami } from './api';

interface PublicCredit {
  number: string;
  amount_cents: number;
}

interface PublicLine {
  id: string;
  number: string;
  date: string;
  invoiced_cents: number;
  paid_cents: number;
  credits?: PublicCredit[];
  withheld_cents?: number;
}

interface PublicPayment {
  id: string;
  date: string;
  amount_cents: number;
  method?: string;
  account_mask?: string;
  bank_memo?: string;
  reference?: string;
  returned: boolean;
  invoices: PublicLine[];
}

function how(payment: PublicPayment): string {
  return [date(payment.date), payment.method ?? '', payment.account_mask ?? ''].filter((part) => part !== '').join(' · ');
}

export function PaymentList({ me, onSignedOut }: { me: Whoami; onSignedOut: () => void }) {
  const [payments, setPayments] = useState<PublicPayment[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const { run } = usePortal();

  useEffect(() => {
    let cancel = false;
    run<{ payments: PublicPayment[] }>('portal.payments')
      .then((result) => {
        if (!cancel) {
          setPayments(result.payments);
          setError(null);
        }
      })
      .catch((e) => {
        if (!cancel) setError(e instanceof PortalError ? e.message : 'Could not load payments.');
      });
    return () => {
      cancel = true;
    };
  }, [run]);

  return (
    <Frame me={me} onSignedOut={onSignedOut}>
      <VStack gap={4}>
        <Heading level={1}>Payments</Heading>
        {error && <Banner status="error" title={error} />}
        {payments === null && !error && <Spinner label="Loading payments" />}
        {payments && payments.length === 0 && <Text type="supporting">No payments yet.</Text>}
        {payments && payments.length > 0 && (
          <VStack gap={3}>
            {payments.map((payment) => (
              <PaymentRow key={payment.id} payment={payment} />
            ))}
          </VStack>
        )}
      </VStack>
    </Frame>
  );
}

function PaymentRow({ payment }: { payment: PublicPayment }) {
  const invoices = payment.invoices.map((invoice) => invoice.number).join(', ');
  const { base } = usePortal();
  return (
    <HStack gap={3} hAlign="between" vAlign="center" wrap="wrap">
      <VStack gap={1}>
        <HStack gap={2} vAlign="center" wrap="wrap">
          <Link href={`${base}/payments/${payment.id}`}>{how(payment)}</Link>
          {payment.returned && <Badge label="Returned" variant="warning" />}
        </HStack>
        <Text type="supporting">
          {invoices}
          {payment.bank_memo ? ` · ${payment.bank_memo}` : ''}
        </Text>
      </VStack>
      <Text weight="semibold" hasTabularNumbers>
        {money(payment.amount_cents)}
      </Text>
    </HStack>
  );
}

export function PaymentPage({ me, onSignedOut }: { me: Whoami; onSignedOut: () => void }) {
  const { id } = useParams();
  const [payment, setPayment] = useState<PublicPayment | null>(null);
  const [missing, setMissing] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [downloading, setDownloading] = useState(false);
  const { run, base } = usePortal();

  useEffect(() => {
    if (!id) return;
    let cancel = false;
    run<{ payment: PublicPayment }>('portal.payment', { id })
      .then((result) => {
        if (!cancel) setPayment(result.payment);
      })
      .catch((e) => {
        if (cancel) return;
        if (e instanceof PortalError && e.status === 404) setMissing(true);
        else setError(e instanceof PortalError ? e.message : 'Could not load this payment.');
      });
    return () => {
      cancel = true;
    };
  }, [id, run]);

  async function download() {
    if (!id) return;
    setDownloading(true);
    setError(null);
    try {
      const file = await run<{ filename: string; pdf_base64: string }>('portal.payment_pdf', { id });
      const bytes = Uint8Array.from(atob(file.pdf_base64), (c) => c.charCodeAt(0));
      const url = URL.createObjectURL(new Blob([bytes], { type: 'application/pdf' }));
      const link = document.createElement('a');
      link.href = url;
      link.download = file.filename;
      document.body.appendChild(link);
      link.click();
      link.remove();
      window.setTimeout(() => URL.revokeObjectURL(url), 1000);
    } catch (e) {
      setError(e instanceof PortalError ? e.message : 'Could not download the remittance.');
    } finally {
      setDownloading(false);
    }
  }

  return (
    <Frame me={me} onSignedOut={onSignedOut}>
      <VStack gap={4}>
        <Link href={`${base}/payments`}>Payments</Link>
        {missing && <Banner status="warning" title="That payment isn't available." />}
        {error && <Banner status="error" title={error} />}
        {!payment && !missing && !error && <Spinner label="Loading payment" />}
        {payment && (
          <VStack gap={4}>
            <HStack gap={2} vAlign="center" wrap="wrap">
              <Heading level={1}>{money(payment.amount_cents)}</Heading>
              {payment.returned && <Badge label="Returned" variant="warning" />}
            </HStack>
            <MetadataList>
              <MetadataListItem label="Date">{date(payment.date)}</MetadataListItem>
              {payment.method && <MetadataListItem label="Method">{payment.method}</MetadataListItem>}
              {payment.account_mask && <MetadataListItem label="Account">{payment.account_mask}</MetadataListItem>}
              {payment.bank_memo && <MetadataListItem label="Bank memo">{payment.bank_memo}</MetadataListItem>}
              {payment.reference && <MetadataListItem label="Reference">{payment.reference}</MetadataListItem>}
            </MetadataList>
            <Heading level={2}>Invoices</Heading>
            <VStack gap={3}>
              {payment.invoices.map((invoice) => (
                <VStack key={invoice.id} gap={1}>
                  <Link href={`${base}/invoices/${invoice.id}`}>{invoice.number}</Link>
                  <Text type="supporting">
                    {date(invoice.date)} · Paid {money(invoice.paid_cents)}
                    {invoice.paid_cents !== invoice.invoiced_cents ? ` of ${money(invoice.invoiced_cents)}` : ''}
                  </Text>
                  {invoice.credits?.map((credit) => (
                    <Text key={credit.number} type="supporting" hasTabularNumbers>
                      Credit {credit.number}: {money(credit.amount_cents)}
                    </Text>
                  ))}
                  {invoice.withheld_cents != null && (
                    <Text type="supporting" hasTabularNumbers>
                      Withheld as disputed {money(invoice.withheld_cents)}
                    </Text>
                  )}
                </VStack>
              ))}
            </VStack>
            <Button
              label="Download remittance"
              variant="secondary"
              size="sm"
              isDisabled={downloading}
              onClick={() => void download()}
            />
          </VStack>
        )}
      </VStack>
    </Frame>
  );
}
