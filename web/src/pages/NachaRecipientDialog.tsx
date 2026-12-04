import { useState } from 'react';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { Dialog, DialogHeader } from '@astryxdesign/core/Dialog';
import { HStack } from '@astryxdesign/core/HStack';
import { MetadataList, MetadataListItem } from '@astryxdesign/core/MetadataList';
import { Selector } from '@astryxdesign/core/Selector';
import { Text } from '@astryxdesign/core/Text';
import { TextInput } from '@astryxdesign/core/TextInput';
import { VStack } from '@astryxdesign/core/VStack';
import { preview, run } from '../api/client';

const message = (e: unknown) => (e instanceof Error ? e.message : String(e));

function routingValid(r: string): boolean {
  if (!/^\d{9}$/.test(r) || r === '000000000') return false;
  const d = [...r].map((c) => Number(c));
  return (3 * (d[0]! + d[3]! + d[6]!) + 7 * (d[1]! + d[4]! + d[7]!) + (d[2]! + d[5]! + d[8]!)) % 10 === 0;
}

interface Plan {
  token: string;
  input: {
    vendor_id: string;
    beneficiary_name: string;
    routing_number: string;
    account_number: string;
    account_type: 'checking' | 'savings';
    sec_code: 'CCD' | 'PPD';
  };
  beneficiary_name: string;
  routing_number: string;
  destination: string;
  sec_code: string;
  bank: string;
}

/** A person types a vendor's ACH details for NACHA batch export. Payvy stores
 *  the account number encrypted as an immutable recipient and proposes it as
 *  the vendor's payee for two-person acceptance. */
export function NachaRecipientDialog({
  vendor,
  defaultSecCode,
  onClose,
  onChanged,
}: {
  vendor: { id: string; name: string };
  defaultSecCode: 'CCD' | 'PPD';
  onClose: () => void;
  onChanged: () => Promise<void>;
}) {
  const [beneficiaryName, setBeneficiaryName] = useState(vendor.name.slice(0, 22));
  const [routing, setRouting] = useState('');
  const [account, setAccount] = useState('');
  const [confirmAccount, setConfirmAccount] = useState('');
  const [accountType, setAccountType] = useState<'checking' | 'savings'>('checking');
  const [secCode, setSecCode] = useState<'CCD' | 'PPD'>(defaultSecCode);
  const [plan, setPlan] = useState<Plan | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  const mismatch = confirmAccount.length > 0 && account !== confirmAccount;
  const badRouting = routing.length === 9 && !routingValid(routing);

  async function review() {
    if (account !== confirmAccount) {
      setError('Account numbers do not match.');
      return;
    }
    setBusy(true);
    setError(null);
    try {
      const input = {
        vendor_id: vendor.id,
        beneficiary_name: beneficiaryName,
        routing_number: routing,
        account_number: account,
        account_type: accountType,
        sec_code: secCode,
      };
      const p = await preview<{
        beneficiary_name: string;
        routing_number: string;
        destination: string;
        sec_code: string;
        bank: string;
      }>('nacha.recipient_create', input);
      if (!p.confirm_token) throw new Error('Could not prepare the recipient. Try again.');
      setPlan({
        token: p.confirm_token,
        input,
        beneficiary_name: p.result.beneficiary_name,
        routing_number: p.result.routing_number,
        destination: p.result.destination,
        sec_code: p.result.sec_code,
        bank: p.result.bank,
      });
    } catch (e) {
      setError(message(e));
    } finally {
      setBusy(false);
    }
  }

  async function save() {
    if (!plan) return;
    setBusy(true);
    setError(null);
    try {
      await run('nacha.recipient_create', plan.input, plan.token);
      await onChanged();
      onClose();
    } catch (e) {
      setError(message(e));
      setPlan(null);
    } finally {
      setBusy(false);
    }
  }

  const close = () => {
    if (!busy) onClose();
  };
  const ready =
    beneficiaryName.trim().length > 0 &&
    routing.length > 0 &&
    account.length > 0 &&
    confirmAccount.length > 0 &&
    !mismatch;

  return (
    <Dialog isOpen onOpenChange={(o) => !o && close()} width={500} purpose="form">
      <DialogHeader title="Add ACH bank details" subtitle={vendor.name} onOpenChange={(o) => !o && close()} />
      <VStack gap={4} padding={4}>
        {plan ? (
          <VStack gap={3}>
            <MetadataList>
              <MetadataListItem label="Beneficiary">{plan.beneficiary_name}</MetadataListItem>
              <MetadataListItem label="Destination">{plan.destination}</MetadataListItem>
              <MetadataListItem label="Routing">{plan.routing_number}</MetadataListItem>
              <MetadataListItem label="SEC code">{plan.sec_code}</MetadataListItem>
              <MetadataListItem label="Bank">{plan.bank}</MetadataListItem>
            </MetadataList>
            <Text type="supporting">
              Payvy encrypts the account number as an immutable recipient and proposes it as this vendor's payee. A
              second person accepts it before bills are paid there (or you may accept as sole approver after confirming
              by phone).
            </Text>
          </VStack>
        ) : (
          <>
            <Text type="supporting">
              Bank details are encrypted with the NACHA vault key and can never be edited in place. Changing them later
              creates a new proposal requiring fresh acceptance.
            </Text>
            <TextInput
              label="Beneficiary name"
              description="Up to 22 printable ASCII characters shown on the ACH entry."
              value={beneficiaryName}
              onChange={setBeneficiaryName}
              isRequired
              isDisabled={busy}
            />
            <TextInput
              label="Routing number"
              description={badRouting ? 'That 9-digit routing number fails the ABA check digit.' : 'Exact 9-digit ABA routing number.'}
              value={routing}
              onChange={setRouting}
              isRequired
              isDisabled={busy}
              autoComplete="off"
            />
            <TextInput
              label="Account number"
              description="4 to 17 letters, digits, or hyphens (no spaces)."
              type="password"
              value={account}
              onChange={setAccount}
              isRequired
              isDisabled={busy}
              autoComplete="off"
            />
            <TextInput
              label="Confirm account number"
              description={mismatch ? 'Account numbers do not match.' : undefined}
              type="password"
              value={confirmAccount}
              onChange={setConfirmAccount}
              isRequired
              isDisabled={busy}
              autoComplete="off"
            />
            <HStack gap={2} wrap="wrap">
              <Selector
                label="Account type"
                value={accountType}
                onChange={(v) => setAccountType(v === 'savings' ? 'savings' : 'checking')}
                isDisabled={busy}
                options={[
                  { value: 'checking', label: 'Checking' },
                  { value: 'savings', label: 'Savings' },
                ]}
              />
              <Selector
                label="SEC code"
                value={secCode}
                onChange={(v) => setSecCode(v === 'PPD' ? 'PPD' : 'CCD')}
                isDisabled={busy}
                options={[
                  { value: 'CCD', label: 'CCD (business)' },
                  { value: 'PPD', label: 'PPD (individual)' },
                ]}
              />
            </HStack>
          </>
        )}
        {error && <Banner status="error" title={error} />}
        <HStack gap={2} hAlign="end">
          <Button
            label={plan ? 'Back' : 'Cancel'}
            variant="ghost"
            isDisabled={busy}
            onClick={() => (plan ? setPlan(null) : close())}
          />
          <Button
            label={plan ? 'Save & propose' : 'Review'}
            variant="primary"
            isDisabled={busy || (!plan && !ready)}
            clickAction={plan ? save : review}
          />
        </HStack>
      </VStack>
    </Dialog>
  );
}
