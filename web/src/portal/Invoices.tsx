// The vendor's invoices. Every field is the public one `portal.invoices`
// returns: the status label is the server's, and a due date is shown only
// when the company has turned that on.
import { useEffect, useState, type ReactNode } from 'react';
import { useParams } from 'react-router';
import { Badge } from '@astryxdesign/core/Badge';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { Card } from '@astryxdesign/core/Card';
import { Center } from '@astryxdesign/core/Center';
import { Heading } from '@astryxdesign/core/Heading';
import { HStack } from '@astryxdesign/core/HStack';
import { Link } from '@astryxdesign/core/Link';
import { MetadataList, MetadataListItem } from '@astryxdesign/core/MetadataList';
import { Spinner } from '@astryxdesign/core/Spinner';
import { Text } from '@astryxdesign/core/Text';
import { TextInput } from '@astryxdesign/core/TextInput';
import { VStack } from '@astryxdesign/core/VStack';
import { date, money } from '../money';
import { PortalError, portal, type Whoami } from './api';
import { Messages } from './Messages';

export interface PublicInvoice {
  id: string;
  invoice_number: string;
  invoice_date: string;
  amount_cents: number;
  payable_cents?: number;
  status: string;
  label: string;
  due?: string;
  site?: string;
  account?: string;
  paid_on?: string;
  method?: string;
  account_mask?: string;
  duplicate_of?: string;
  custom?: { label: string; value: string }[];
  withheld_cents?: number;
  vendor_note?: string;
}

function badgeVariant(status: string): 'info' | 'success' | 'warning' | 'neutral' {
  if (status === 'paid') return 'success';
  if (status === 'partly_paid' || status === 'needs_attention') return 'warning';
  if (status === 'in_review' || status === 'approved' || status === 'scheduled') return 'info';
  return 'neutral';
}

function paidLine(invoice: PublicInvoice): string | null {
  const parts = [invoice.paid_on ? date(invoice.paid_on) : '', invoice.method ?? '', invoice.account_mask ?? ''].filter(
    (part) => part !== '',
  );
  if (parts.length === 0) return null;
  return parts.join(' · ');
}

export function Frame({
  me,
  onSignedOut,
  children,
}: {
  me: Whoami;
  onSignedOut: () => void;
  children: ReactNode;
}) {
  const [busy, setBusy] = useState(false);
  async function signOut() {
    setBusy(true);
    try {
      await portal.signOut();
    } finally {
      onSignedOut();
    }
  }
  return (
    <Center>
      <div>
        <HStack gap={3} hAlign="between" vAlign="end" wrap="wrap">
          <div>
            <div className="payvy-wordmark">
              Payvy<span>.</span>
            </div>
            <Text type="supporting">
              {me.company.name} · {me.vendor.name}
            </Text>
            <HStack gap={3}>
              <Link href="/portal">Invoices</Link>
              <Link href="/portal/payments">Payments</Link>
              <Link href="/portal/payment-details">Payment details</Link>
            </HStack>
          </div>
          <HStack gap={3} vAlign="center">
            <Link href="/portal/api-keys">API keys</Link>
            <Button label="Sign out" variant="secondary" size="sm" isDisabled={busy} onClick={() => void signOut()} />
          </HStack>
        </HStack>
        <Card width={720} maxWidth="calc(100vw - 32px)" padding={6}>
          {children}
        </Card>
      </div>
    </Center>
  );
}

export function InvoiceList({ me, onSignedOut }: { me: Whoami; onSignedOut: () => void }) {
  const [q, setQ] = useState('');
  const [invoices, setInvoices] = useState<PublicInvoice[] | null>(null);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    let cancel = false;
    const query = q.trim();
    portal
      .run<{ invoices: PublicInvoice[] }>('portal.invoices', query ? { q: query } : {})
      .then((result) => {
        if (!cancel) {
          setInvoices(result.invoices);
          setError(null);
        }
      })
      .catch((e) => {
        if (!cancel) setError(e instanceof PortalError ? e.message : 'Could not load invoices.');
      });
    return () => {
      cancel = true;
    };
  }, [q]);

  const searching = q.trim() !== '';
  return (
    <Frame me={me} onSignedOut={onSignedOut}>
      <VStack gap={4}>
        <HStack gap={3} hAlign="between" vAlign="center" wrap="wrap">
          <Heading level={1}>Invoices</Heading>
          <Link href="/portal/upload">Send an invoice</Link>
        </HStack>
        <TextInput label="Search" value={q} onChange={setQ} placeholder="Invoice number or amount" />
        {error && <Banner status="error" title={error} />}
        {invoices === null && !error && <Spinner label="Loading invoices" />}
        {invoices && invoices.length === 0 && (
          <Text type="supporting">{searching ? 'No invoices match.' : 'No invoices yet.'}</Text>
        )}
        {invoices && invoices.length > 0 && (
          <VStack gap={3}>
            {invoices.map((invoice) => (
              <InvoiceRow key={invoice.id} invoice={invoice} />
            ))}
          </VStack>
        )}
      </VStack>
    </Frame>
  );
}

function InvoiceRow({ invoice }: { invoice: PublicInvoice }) {
  const where = invoice.site ?? invoice.account;
  return (
    <HStack gap={3} hAlign="between" vAlign="center" wrap="wrap">
      <VStack gap={1}>
        <Link href={`/portal/invoices/${invoice.id}`}>{invoice.invoice_number}</Link>
        <Text type="supporting">
          {date(invoice.invoice_date)}
          {where ? ` · ${where}` : ''}
        </Text>
      </VStack>
      <HStack gap={3} vAlign="center" wrap="wrap">
        <VStack gap={0}>
          <Text weight="semibold" hasTabularNumbers>
            {money(invoice.amount_cents)}
          </Text>
          {invoice.payable_cents != null && (
            <Text type="supporting" hasTabularNumbers>
              Payable {money(invoice.payable_cents)}
            </Text>
          )}
          {invoice.withheld_cents != null && (
            <Text type="supporting" hasTabularNumbers>
              Withheld {money(invoice.withheld_cents)}
            </Text>
          )}
        </VStack>
        <Badge label={invoice.label} variant={badgeVariant(invoice.status)} />
      </HStack>
    </HStack>
  );
}

export function InvoicePage({ me, onSignedOut }: { me: Whoami; onSignedOut: () => void }) {
  const { id } = useParams();
  const [invoice, setInvoice] = useState<PublicInvoice | null>(null);
  const [missing, setMissing] = useState(false);
  const [error, setError] = useState<string | null>(null);
  // Bumped after a reply: answering a question changes the invoice's status.
  const [version, setVersion] = useState(0);

  useEffect(() => {
    if (!id) return;
    let cancel = false;
    portal
      .run<{ invoice: PublicInvoice }>('portal.invoice', { id })
      .then((result) => {
        if (!cancel) setInvoice(result.invoice);
      })
      .catch((e) => {
        if (cancel) return;
        if (e instanceof PortalError && e.status === 404) setMissing(true);
        else setError(e instanceof PortalError ? e.message : 'Could not load this invoice.');
      });
    return () => {
      cancel = true;
    };
  }, [id, version]);

  const paid = invoice ? paidLine(invoice) : null;
  return (
    <Frame me={me} onSignedOut={onSignedOut}>
      <VStack gap={4}>
        <Link href="/portal">Invoices</Link>
        {missing && <Banner status="warning" title="That invoice isn't available." />}
        {error && <Banner status="error" title={error} />}
        {!invoice && !missing && !error && <Spinner label="Loading invoice" />}
        {invoice && (
          <VStack gap={4}>
            <HStack gap={2} vAlign="center" wrap="wrap">
              <Heading level={1}>{invoice.invoice_number}</Heading>
              <Badge label={invoice.label} variant={badgeVariant(invoice.status)} />
            </HStack>
            <Text size="xl" weight="semibold" hasTabularNumbers>
              {money(invoice.amount_cents)}
            </Text>
            {invoice.payable_cents != null && (
              <Text hasTabularNumbers>Payable {money(invoice.payable_cents)}</Text>
            )}
            <MetadataList>
              <MetadataListItem label="Invoice date">{date(invoice.invoice_date)}</MetadataListItem>
              {invoice.due && <MetadataListItem label="Due">{date(invoice.due)}</MetadataListItem>}
              {invoice.site && <MetadataListItem label="Site">{invoice.site}</MetadataListItem>}
              {invoice.account && <MetadataListItem label="Account">{invoice.account}</MetadataListItem>}
              {paid && <MetadataListItem label="Paid">{paid}</MetadataListItem>}
            </MetadataList>
            {invoice.duplicate_of && (
              <Link href={`/portal/invoices/${invoice.duplicate_of}`}>This matches an earlier invoice</Link>
            )}
            {invoice.custom && invoice.custom.length > 0 && (
              <MetadataList>
                {invoice.custom.map((field) => (
                  <MetadataListItem key={field.label} label={field.label}>
                    {field.value}
                  </MetadataListItem>
                ))}
              </MetadataList>
            )}
            <Messages key={invoice.id} invoiceId={invoice.id} company={me.company.name} onChanged={() => setVersion((n) => n + 1)} />
          </VStack>
        )}
      </VStack>
    </Frame>
  );
}
