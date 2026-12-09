import { useEffect, useState } from 'react';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { Dialog, DialogHeader } from '@astryxdesign/core/Dialog';
import { HStack } from '@astryxdesign/core/HStack';
import { Link } from '@astryxdesign/core/Link';
import { MetadataList, MetadataListItem } from '@astryxdesign/core/MetadataList';
import { Selector } from '@astryxdesign/core/Selector';
import { Spinner } from '@astryxdesign/core/Spinner';
import { Text } from '@astryxdesign/core/Text';
import { VStack } from '@astryxdesign/core/VStack';
import { ApiError, preview, run } from '../api/client';
import { cardFunding, type FundingMode } from '../cards/funding';
import { money } from '../money';
import { useCan } from '../permissions';
import { useSession } from '../session';
import { ReleaseWarnings, type CreditWarning } from '../credits/ReleaseWarnings';
import { RemittanceChoice } from '../notifications/RemittanceChoice';
import { NachaBatchDialog } from '../nacha/NachaBatchDialog';
import { METHOD, type Bill } from './types';

export interface Plan {
  bank: string;
  connection_id?: string;
  from_account: string;
  mode: string;
  to: string;
  destination: string;
  method: string;
  amount_cents: number;
  then: string;
}

/** A paying bank a release can go through, with the vendor's payee there (#242). */
export interface BankChoice {
  connection_id: string;
  provider: string;
  provider_name: string;
  account_name: string;
  is_default: boolean;
  is_preferred: boolean;
  payee: { id: string; recipient_name: string; method: string; destination: string };
}

/** How a bank reads in a picker: "Airwallex · Airwallex USD wallet (default)". */
export function bankLabel(b: BankChoice): string {
  const tags = [b.is_preferred ? 'preferred' : null, b.is_default ? 'default' : null].filter(Boolean);
  return `${b.provider_name} · ${b.account_name}${tags.length ? ` (${tags.join(', ')})` : ''}`;
}

export interface CardPlan {
  // The release command adds funding only when it schedules a limit update.
  funding?: FundingMode;
  amount_cents?: number;
  target?: { limit_cents: number };
  state?: 'unknown' | 'applied' | 'failed';
  card: string;
  nickname: string | null;
  then: string;
}

/** One line saying what releasing this bill will do, from its preview. */
export function describeRelease(plan: Plan | null, outsidePlan: OutsidePlan | null, cardPlan: CardPlan | null): string {
  if (plan) return `To ${plan.to} · ${METHOD[plan.method] ?? plan.method} · ${plan.destination}`;
  if (outsidePlan) return `Paid outside Payvy per declaration on ${outsidePlan.po_number}; releasing sends no payment and marks it paid`;
  if (cardPlan?.funding === 'per_bill' && cardPlan.amount_cents != null && cardPlan.target)
    return `${cardPlan.card} · Sets the card's limit to cover this bill's ${money(cardPlan.amount_cents)}`;
  if (cardPlan) return `${cardPlan.card} · ${cardPlan.then}`;
  return "Payvy won't send this payment. Pay it however you normally do, then mark it paid.";
}

/** The plan refused a payment through the bank (hosted Payvy). Releasing to
 *  pay another way is never refused for that, so the dialogs offer it. */
export function planRefusedPayments(e: unknown): boolean {
  return e instanceof ApiError && e.code === 'not_entitled';
}

export const NO_PAYMENTS_TITLE = "Your plan doesn't include paying through Payvy";

/** Where to fix it, for someone who can open Settings > Billing. */
export function BillingLink() {
  const { me } = useSession();
  const can = useCan();
  if (!me.plan?.billing || !can('billing.checkout')) return null;
  return <Link href="/settings/billing">Want Payvy to send payments? See plans</Link>;
}

export interface OutsidePlan {
  po_number: string;
  amount_cents: number;
  method: string;
  paid_on: string;
  reference: string | null;
  effective: boolean;
}

export interface OutsideWarning {
  po_number: string;
  count: number;
  message: string;
}

type State =
  | { kind: 'loading' }
  | {
      kind: 'ready';
      token: string;
      payable: number;
      warnings?: CreditWarning[];
      plan: Plan | null;
      paysThrough: BankChoice | null;
      choices: BankChoice[];
      cardPlan: CardPlan | null;
      outsidePlan: OutsidePlan | null;
      outsideWarning: OutsideWarning | null;
    }
  | { kind: 'needs_payee'; message: string }
  | { kind: 'card_conflict'; message: string }
  | { kind: 'ramp_setup' }
  | { kind: 'nacha_batch' }
  | { kind: 'no_payments' }
  | { kind: 'error'; message: string };

/**
 * Releasing moves money, so it shows exactly what will be sent (the server's
 * preview) and commits only that, with the preview's one-use token.
 */
export function ReleaseDialog({
  bill,
  onClose,
  onReleased,
}: {
  bill: Bill;
  onClose: () => void;
  onReleased: (message: string) => void;
}) {
  const [payElsewhere, setPayElsewhere] = useState(false);
  const [sendRemittance, setSendRemittance] = useState(true);
  // A person's choice of bank, when the vendor can be paid through more than one.
  const [connectionId, setConnectionId] = useState<string | null>(null);
  const [nachaOpen, setNachaOpen] = useState(false);
  const [state, setState] = useState<State>({ kind: 'loading' });
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    let current = true;
    setState({ kind: 'loading' });
    preview<{
      payable_cents: number;
      warnings?: CreditWarning[];
      payment_plan?: Plan;
      pays_through?: BankChoice | null;
      bank_choices?: BankChoice[];
      card_plan?: CardPlan;
      outside_declaration_plan?: OutsidePlan;
      outside_declaration_warning?: OutsideWarning;
    }>('bill.release', {
      bill_id: bill.id,
      ...(payElsewhere ? { pay_elsewhere: true } : {}),
      ...(connectionId && !payElsewhere ? { connection_id: connectionId } : {}),
      send_remittance: sendRemittance,
    })
      .then((p) =>
        current && setState({
          kind: 'ready',
          token: p.confirm_token!,
          payable: p.result.payable_cents,
          warnings: p.result.warnings,
          plan: p.result.payment_plan ?? null,
          paysThrough: p.result.pays_through ?? null,
          choices: p.result.bank_choices ?? [],
          cardPlan: p.result.card_plan ?? null,
          outsidePlan: p.result.outside_declaration_plan ?? null,
          outsideWarning: p.result.outside_declaration_warning ?? null,
        }),
      )
      .catch((e: unknown) => {
        if (!current) return;
        const message = e instanceof Error ? e.message : String(e);
        if (planRefusedPayments(e)) {
          setState({ kind: 'no_payments' });
        } else if (e instanceof ApiError && e.code === 'conflict' && message.includes('Ramp payments are not enabled')) {
          setState({ kind: 'ramp_setup' });
        } else if (e instanceof ApiError && e.code === 'conflict' && message.includes('NACHA connections pay by batch export')) {
          setState({ kind: 'nacha_batch' });
        } else if (e instanceof ApiError && e.code === 'conflict' && message.includes("scoped to this bill's purchase orders")) {
          setState({ kind: 'card_conflict', message });
        } else if (e instanceof ApiError && e.code === 'conflict' && message.includes('payee')) {
          setState({ kind: 'needs_payee', message });
        } else {
          setState({ kind: 'error', message });
        }
      });
    return () => { current = false; };
  }, [bill.id, payElsewhere, sendRemittance, connectionId]);

  async function release() {
    if (state.kind !== 'ready') return;
    setError(null);
    try {
      const r = await run<{ payments?: { status: string }[]; card_plan?: CardPlan }>(
        'bill.release',
        {
          bill_id: bill.id,
          ...(payElsewhere ? { pay_elsewhere: true } : {}),
          ...(connectionId && !payElsewhere ? { connection_id: connectionId } : {}),
          send_remittance: sendRemittance,
        },
        state.token,
      );
      const status = r.result.payments?.[0]?.status;
      onReleased(
        r.result.card_plan?.state === 'unknown' ? 'Waiting for Mercury to confirm the card limit'
        : r.result.card_plan?.state === 'failed' ? 'Mercury did not fund the card. The bill is back for release.'
        : r.result.card_plan ? 'Released. Waiting for the vendor’s card charge.'
        : status === 'awaiting_bank_approval'
          ? `Sent to Mercury for approval: ${money(state.payable)} to ${bill.vendor_name}`
          : status === 'failed'
            ? `The bank refused the payment to ${bill.vendor_name}; it's back in your inbox`
            : state.outsidePlan
              ? `Marked paid per outside-payment declaration on ${state.outsidePlan.po_number}; no payment was sent`
            : state.plan
              ? `Paying ${money(state.payable)} to ${bill.vendor_name}`
              : `Released. Mark it paid once you've paid it.`,
      );
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  }

  if (nachaOpen) {
    return (
      <NachaBatchDialog
        billIds={[bill.id]}
        vendorIds={[bill.vendor_id]}
        onClose={onClose}
        onExported={(_batchId, filename) => {
          onReleased(`Exported and downloaded ${filename}`);
        }}
      />
    );
  }

  return (
    <Dialog isOpen onOpenChange={(open) => !open && onClose()} width={480} purpose="form">
      <DialogHeader
        title={`Release ${money(state.kind === 'ready' ? state.payable : bill.amount_cents)} to ${bill.vendor_name}`}
        subtitle={`Invoice ${bill.invoice_number}`}
        onOpenChange={(open) => !open && onClose()}
      />
      <VStack gap={4} padding={4}>
        {state.kind === 'loading' && <Spinner label="Checking what will be sent" />}
        {state.kind === 'error' && <Banner status="error" title={state.message} />}
        {state.kind === 'nacha_batch' && (
          <VStack gap={3}>
            <Banner
              status="info"
              title="NACHA connections pay by batch export"
              description="Export this bill into a NACHA .ach file for your bank portal, select multiple bills on All bills to batch them together, or pay it another way."
            />
            <HStack gap={2} hAlign="end" wrap="wrap">
              <Button label="Cancel" variant="ghost" onClick={onClose} />
              <Button label="Pay it another way" variant="secondary" onClick={() => setPayElsewhere(true)} />
              <Button label="Export NACHA batch…" variant="primary" onClick={() => setNachaOpen(true)} />
            </HStack>
          </VStack>
        )}
        {(state.kind === 'needs_payee' || state.kind === 'ramp_setup') && (
          <VStack gap={3}>
            <Banner
              status="warning"
              title={state.kind === 'ramp_setup' ? 'Ramp payments are not enabled yet' : `${bill.vendor_name} has no bank details in Payvy yet`}
              description={state.kind === 'ramp_setup' ? 'You can release this bill to pay outside Payvy, then mark it paid.' : 'Payvy needs to know where to send the money. Add bank details on the vendor’s page, or release this bill and pay it yourself.'}
            />
            {state.kind === 'needs_payee' && (
              <Link href={`/vendors/${bill.vendor_id}?tab=payment`}>Add bank details for {bill.vendor_name}</Link>
            )}
            <HStack gap={2} hAlign="end">
              <Button label="Cancel" variant="ghost" onClick={onClose} />
              <Button label="Pay it another way" onClick={() => setPayElsewhere(true)} />
            </HStack>
          </VStack>
        )}
        {state.kind === 'card_conflict' && (
          <VStack gap={3}>
            <Banner
              status="warning"
              title="Two cards could pay this bill"
              description={`${state.message} You can release this bill to pay another way, then mark it paid.`}
            />
            <HStack gap={2} hAlign="end">
              <Button label="Cancel" variant="ghost" onClick={onClose} />
              <Button label="Pay it another way" onClick={() => setPayElsewhere(true)} />
            </HStack>
          </VStack>
        )}
        {state.kind === 'no_payments' && (
          <VStack gap={3}>
            <Banner
              status="warning"
              title={NO_PAYMENTS_TITLE}
              description="You can release this bill, pay it another way, then mark it paid."
            />
            <BillingLink />
            <HStack gap={2} hAlign="end">
              <Button label="Cancel" variant="ghost" onClick={onClose} />
              <Button label="Pay it another way" onClick={() => setPayElsewhere(true)} />
            </HStack>
          </VStack>
        )}
        {state.kind === 'ready' && (
          <VStack gap={4}>
            <ReleaseWarnings warnings={state.warnings} bills={[bill]} onLeave={onClose} />
            {state.outsideWarning && (
              <Banner
                status="warning"
                title={`Unmatched outside-payment declaration on ${state.outsideWarning.po_number}`}
                description={`${state.outsideWarning.message}. Review the PO before sending money so this bill isn't paid twice.`}
              />
            )}
            {state.plan ? (
              <MetadataList>
                <MetadataListItem label="Amount">
                  <Text size="lg" weight="semibold" hasTabularNumbers>
                    {money(state.plan.amount_cents)}
                  </Text>
                </MetadataListItem>
                <MetadataListItem label="To">
                  <Text weight="semibold">{state.plan.to}</Text>
                </MetadataListItem>
                <MetadataListItem label="Account">{state.plan.destination}</MetadataListItem>
                <MetadataListItem label="Method">
                  {METHOD[state.plan.method] ?? state.plan.method}
                </MetadataListItem>
                <MetadataListItem label="Pays through">
                  {state.choices.length > 1 ? (
                    <Selector
                      label="Pays through"
                      isLabelHidden
                      value={state.paysThrough?.connection_id ?? ''}
                      onChange={(v) => setConnectionId(v || null)}
                      options={state.choices.map((b) => ({ value: b.connection_id, label: bankLabel(b) }))}
                    />
                  ) : (
                    state.paysThrough ? `${state.paysThrough.provider_name} · ${state.plan.from_account}` : state.plan.from_account
                  )}
                </MetadataListItem>
                <MetadataListItem label="Then">{state.plan.then}</MetadataListItem>
              </MetadataList>
            ) : state.cardPlan ? (
              <VStack gap={1}>
                <Text>{describeRelease(null, null, state.cardPlan)}</Text>
                {state.cardPlan.funding !== 'per_bill' && <Text>{cardFunding.open.releaseNote(bill.vendor_name)}</Text>}
              </VStack>
            ) : state.outsidePlan ? (
              <Text>
                Paid outside Payvy per declaration on {state.outsidePlan.po_number}. Releasing sends no payment and marks this bill paid immediately.
              </Text>
            ) : (
              <Text>
                Payvy won't send this payment. Pay it however you normally do, then mark it paid.
              </Text>
            )}
            <RemittanceChoice vendorId={bill.vendor_id} vendorName={bill.vendor_name} value={sendRemittance} onChange={setSendRemittance} />
            {error && <Banner status="error" title={error} />}
            <HStack gap={2} hAlign="end">
              <Button label="Cancel" variant="ghost" onClick={onClose} />
              {/* Already paid some other way, or this one shouldn't go through the bank. */}
              {state.plan && <Button label="Pay it another way" variant="ghost" onClick={() => setPayElsewhere(true)} />}
              <Button
                label={state.plan ? `Release ${money(state.plan.amount_cents)}` : 'Release'}
                variant="primary"
                clickAction={release}
              />
            </HStack>
          </VStack>
        )}
      </VStack>
    </Dialog>
  );
}
