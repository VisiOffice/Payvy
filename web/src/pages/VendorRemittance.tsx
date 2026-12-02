// The vendor's remittance address and override, on its Payment tab.
// The address is set only by a person: the vendor's ordinary email can
// be written by agents and extraction, so it is never mailed
// automatically; it is offered here as a one-click suggestion only.
import { useState } from 'react';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { Card } from '@astryxdesign/core/Card';
import { Heading } from '@astryxdesign/core/Heading';
import { HStack } from '@astryxdesign/core/HStack';
import { Selector } from '@astryxdesign/core/Selector';
import { Text } from '@astryxdesign/core/Text';
import { TextInput } from '@astryxdesign/core/TextInput';
import { VStack } from '@astryxdesign/core/VStack';
import { run } from '../api/client';
import { Allowed, useCan } from '../permissions';

export interface RemitVendor {
  id: string;
  name: string;
  email: string | null;
  remittance_email: string | null;
  remittance_mode: 'follow' | 'always' | 'never';
}

const MODE_OPTIONS = [
  { value: 'follow', label: 'Follow the company setting' },
  { value: 'always', label: 'Always send' },
  { value: 'never', label: 'Never send' },
];

const message = (e: unknown) => (e instanceof Error ? e.message : String(e));

export function VendorRemittance({ vendor, onChanged }: { vendor: RemitVendor; onChanged: () => Promise<void> | void }) {
  const canSet = useCan()('vendor.set_remittance_email');
  const [draft, setDraft] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const value = draft ?? vendor.remittance_email ?? '';

  async function act(fn: () => Promise<unknown>) {
    setBusy(true);
    setError(null);
    try {
      await fn();
      setDraft(null);
      await onChanged();
    } catch (e) {
      setError(message(e));
    } finally {
      setBusy(false);
    }
  }

  return (
    <VStack gap={3} width={420} maxWidth="100%">
      <Heading level={2}>Remittance email</Heading>
      <Card>
        <VStack gap={3}>
          {canSet ? (
            <>
              <TextInput
                label="Remittance address"
                value={value}
                onChange={setDraft}
                placeholder="ap@vendor.example"
                description="Where the email that says a payment went out is sent. Set by a person; it is not the vendor's contact email."
              />
              <HStack gap={2} wrap="wrap">
                <Button
                  label={vendor.remittance_email ? 'Save address' : 'Set address'}
                  variant="secondary"
                  size="sm"
                  isDisabled={busy || !value.trim() || value.trim() === vendor.remittance_email}
                  clickAction={() => act(() => run('vendor.set_remittance_email', { vendor_id: vendor.id, email: value.trim() }))}
                />
                {!vendor.remittance_email && vendor.email && (
                  <Button
                    label={`Use ${vendor.email}`}
                    variant="ghost"
                    size="sm"
                    isDisabled={busy}
                    onClick={() => setDraft(vendor.email)}
                  />
                )}
                {vendor.remittance_email && (
                  <Allowed command="vendor.clear_remittance_email">
                    <Button
                      label="Clear"
                      variant="ghost"
                      size="sm"
                      isDisabled={busy}
                      clickAction={() => act(() => run('vendor.clear_remittance_email', { vendor_id: vendor.id }))}
                    />
                  </Allowed>
                )}
              </HStack>
            </>
          ) : (
            <Text type="supporting">
              {vendor.remittance_email
                ? `Remittances go to ${vendor.remittance_email}.`
                : 'No remittance address set: no remittance emails go to this vendor.'}
            </Text>
          )}
          <Selector
            label="Remittance for this vendor"
            value={vendor.remittance_mode}
            onChange={(v) => void act(() => run('vendor.set_remittance_mode', { vendor_id: vendor.id, mode: v as RemitVendor['remittance_mode'] }))}
            options={MODE_OPTIONS}
            isDisabled={busy || !canSet}
            description="Always and never override the company setting in Settings → Notifications."
          />
          {error && <Banner status="error" title={error} />}
        </VStack>
      </Card>
    </VStack>
  );
}
