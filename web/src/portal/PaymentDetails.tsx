// Payment details in the vendor portal (#184). Nothing a vendor gives here
// changes where it is paid: it starts a review by a person at the company.
// How details are given follows how the company pays (`portal.payment_details`
// says which): its bank emails the contact its own page (bank_invite), or the
// contact fills in the bank's own form here (form), which is checked, sealed
// and never shown back. Statuses and labels are the server's.
import { useCallback, useEffect, useState } from 'react';
import { Badge } from '@astryxdesign/core/Badge';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { Heading } from '@astryxdesign/core/Heading';
import { HStack } from '@astryxdesign/core/HStack';
import { Link } from '@astryxdesign/core/Link';
import { Selector } from '@astryxdesign/core/Selector';
import { Spinner } from '@astryxdesign/core/Spinner';
import { Text } from '@astryxdesign/core/Text';
import { TextInput } from '@astryxdesign/core/TextInput';
import { VStack } from '@astryxdesign/core/VStack';
import { date } from '../money';
import { fieldProblem, startingValues, type FormField } from '../pages/AirwallexRecipientDialog';
import { Frame } from './Invoices';
import { PortalError, usePortal, type Whoami } from './api';

interface Submitted {
  id: string;
  submitted_at: string;
  method?: string;
  status: string;
  label: string;
  account?: string;
}

interface Overview {
  details: Submitted[];
  way: 'bank_invite' | 'form' | 'unavailable';
  open: string | null;
  remaining_today: number;
}

type Entity = 'company' | 'personal';
const ENTITY: Record<Entity, string> = { company: 'A business', personal: 'A person' };

const message = (e: unknown, fallback: string) => (e instanceof PortalError ? e.message : fallback);

function badgeVariant(status: string): 'info' | 'success' | 'warning' | 'neutral' | 'error' {
  if (status === 'accepted') return 'success';
  if (status === 'declined') return 'error';
  if (status === 'at_bank' || status === 'not_sent' || status === 'expired') return 'warning';
  if (status === 'pending') return 'info';
  return 'neutral';
}

export function PaymentDetailsPage({ me, onSignedOut }: { me: Whoami; onSignedOut: () => void }) {
  const [overview, setOverview] = useState<Overview | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [done, setDone] = useState<string | null>(null);
  const { run, base } = usePortal();

  const load = useCallback(async () => {
    try {
      setOverview(await run<Overview>('portal.payment_details'));
    } catch (e) {
      setError(message(e, 'Could not load your payment details.'));
    }
  }, [run]);
  useEffect(() => {
    void load();
  }, [load]);

  const finished = async (label: string) => {
    setDone(label);
    await load();
  };

  return (
    <Frame me={me} onSignedOut={onSignedOut}>
      <VStack gap={4}>
        <Link href={base}>Invoices</Link>
        <Heading level={1}>Payment details</Heading>
        <Text type="supporting">
          Where {me.company.name} pays {me.vendor.name}. Nothing you send here changes that until a person at{' '}
          {me.company.name} reviews it. If they call to check, it will be on a number they already have for you.
        </Text>
        {error && <Banner status="error" title={error} />}
        {done && <Banner status="success" title={done} />}
        {!overview && !error && <Spinner label="Loading" />}
        {overview && (
          <>
            {overview.details.length > 0 && <History details={overview.details} />}
            {overview.open ? (
              <Text type="supporting">You can send new details once these are decided.</Text>
            ) : overview.remaining_today === 0 ? (
              <Text type="supporting">You&apos;ve sent details several times today. Try again tomorrow.</Text>
            ) : overview.way === 'bank_invite' ? (
              <BankInvite me={me} onDone={finished} />
            ) : overview.way === 'form' ? (
              <DetailsForm me={me} onDone={finished} />
            ) : (
              <Banner
                status="info"
                title={`${me.company.name} can't take payment details here. Contact them to change how you're paid.`}
              />
            )}
          </>
        )}
      </VStack>
    </Frame>
  );
}

function History({ details }: { details: Submitted[] }) {
  return (
    <VStack gap={3}>
      {details.map((d) => (
        <HStack key={d.id} gap={3} hAlign="between" vAlign="center" wrap="wrap">
          <VStack gap={1}>
            <Text weight="semibold">{[d.method ?? 'Bank details', d.account].filter(Boolean).join(' · ')}</Text>
            <Text type="supporting">Sent {date(d.submitted_at)}</Text>
          </VStack>
          <Badge label={d.label} variant={badgeVariant(d.status)} />
        </HStack>
      ))}
    </VStack>
  );
}

/** The company's bank emails the contact its own page for the details. */
function BankInvite({ me, onDone }: { me: Whoami; onDone: (label: string) => Promise<void> }) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const { run, preview } = usePortal();
  // In a preview nobody is signed in, so there is no address to name.
  const email = me.contact?.email ?? 'your email address';
  async function start() {
    setBusy(true);
    setError(null);
    try {
      await run('portal.payment_details_invite');
      await onDone(`Check ${email}: ${me.company.name}'s bank sent you a page to enter your details.`);
    } catch (e) {
      setError(message(e, 'Could not start. Try again.'));
    } finally {
      setBusy(false);
    }
  }
  return (
    <VStack gap={3}>
      <Text>
        {me.company.name}&apos;s bank will email {email} a secure page to enter your bank details for ACH. They go
        to the bank, not through this portal.
      </Text>
      {error && <Banner status="error" title={error} />}
      <HStack>
        <Button label="Email me the bank's page" variant="primary" isDisabled={busy || preview !== null} onClick={() => void start()} />
      </HStack>
    </VStack>
  );
}

/** The bank's own form, filled in here. The values are sent once, sealed,
 *  and never shown back; they are dropped from the page when it's sent. */
function DetailsForm({ me, onDone }: { me: Whoami; onDone: (label: string) => Promise<void> }) {
  const [entity, setEntity] = useState<Entity>('company');
  const [fields, setFields] = useState<FormField[] | null>(null);
  const [values, setValues] = useState<Record<string, string>>({});
  const [touched, setTouched] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const { run, preview } = usePortal();
  // A preview shows the form as the vendor sees it and sends nothing.
  const [sending, setBusy] = useState(false);
  const busy = sending || preview !== null;

  useEffect(() => {
    let active = true;
    setFields(null);
    setError(null);
    setTouched(false);
    run<{ fields: FormField[] }>('portal.payment_details_form', { entity_type: entity })
      .then((r) => {
        if (!active) return;
        setFields(r.fields);
        setValues((old) => {
          const next = startingValues(r.fields, me.vendor.name);
          for (const f of r.fields) if (old[f.path]?.trim()) next[f.path] = old[f.path]!;
          return next;
        });
      })
      .catch((e) => {
        if (active) setError(message(e, 'Could not load the form.'));
      });
    return () => {
      active = false;
    };
  }, [entity, me.vendor.name, run]);

  const problems = (fields ?? []).map((f) => [f, fieldProblem(f, values[f.path] ?? '')] as const);
  const ready = fields !== null && problems.every(([, p]) => p === null);

  async function send() {
    setTouched(true);
    if (!ready) return;
    setBusy(true);
    setError(null);
    const sent: Record<string, string> = {};
    for (const f of fields ?? []) {
      const v = (values[f.path] ?? '').trim();
      if (v) sent[f.path] = v;
    }
    try {
      await run('portal.payment_details_submit', { entity_type: entity, fields: sent });
      setValues({});
      await onDone(`Sent. ${me.company.name} will review your details.`);
    } catch (e) {
      setError(message(e, 'Could not send. Try again.'));
    } finally {
      setBusy(false);
    }
  }

  return (
    <form
      onSubmit={(e) => {
        e.preventDefault();
        void send();
      }}
    >
      <VStack gap={3}>
        <Text>US bank account details for ACH. Your bank checks them; they are never shown here again.</Text>
        <Selector
          label="The account belongs to"
          value={entity}
          onChange={(v) => setEntity(v as Entity)}
          isDisabled={busy}
          options={(Object.keys(ENTITY) as Entity[]).map((value) => ({ value, label: ENTITY[value] }))}
        />
        {fields === null && !error && <Spinner label="Loading the form" />}
        {problems.map(([f, problem]) => {
          const status = touched && problem ? { type: 'error' as const, message: problem } : undefined;
          return f.input === 'select' ? (
            <Selector
              key={f.path}
              label={f.label}
              value={values[f.path] ?? ''}
              isDisabled={busy}
              placeholder={f.required ? 'Choose…' : 'Optional'}
              status={status}
              onChange={(v) => setValues((old) => ({ ...old, [f.path]: v }))}
              options={f.options}
            />
          ) : (
            <TextInput
              key={f.path}
              label={f.label}
              value={values[f.path] ?? ''}
              isDisabled={busy}
              isRequired={f.required}
              status={status}
              placeholder={f.example ?? undefined}
              autoComplete="off"
              onChange={(v) => setValues((old) => ({ ...old, [f.path]: v }))}
            />
          );
        })}
        {error && <Banner status="error" title={error} />}
        <HStack>
          <Button label="Send for review" variant="primary" type="submit" isDisabled={busy || fields === null} />
        </HStack>
      </VStack>
    </form>
  );
}
