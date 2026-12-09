// Read-only API keys for this vendor: made and revoked here by a signed-in
// contact, used by the vendor's own systems as a bearer token on the
// read-only portal commands. The secret is in the result of making the key
// only; Payvy keeps a hash, so this page shows it once and forgets it.
import { useCallback, useEffect, useState } from 'react';
import { Badge } from '@astryxdesign/core/Badge';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { Heading } from '@astryxdesign/core/Heading';
import { HStack } from '@astryxdesign/core/HStack';
import { Spinner } from '@astryxdesign/core/Spinner';
import { Text } from '@astryxdesign/core/Text';
import { TextInput } from '@astryxdesign/core/TextInput';
import { VStack } from '@astryxdesign/core/VStack';
import { Frame } from './Invoices';
import { usePortal, type Whoami } from './api';

interface VendorKey {
  id: string;
  name: string;
  created_at: string;
  expires_at: string | null;
  last_used_at: string | null;
  revoked_at: string | null;
}

const day = (at: string) => new Date(at).toLocaleDateString();
const message = (e: unknown) => (e instanceof Error ? e.message : String(e));

function describe(key: VendorKey, now: number): string {
  if (key.revoked_at) return `Revoked ${day(key.revoked_at)}`;
  const expired = key.expires_at !== null && new Date(key.expires_at).getTime() <= now;
  const ends = key.expires_at ? `${expired ? 'expired' : 'expires'} ${day(key.expires_at)}` : '';
  const used = key.last_used_at ? `last used ${day(key.last_used_at)}` : 'never used';
  return [`Created ${day(key.created_at)}`, ends, used].filter((part) => part !== '').join(' · ');
}

export function ApiKeysPage({ me, onSignedOut }: { me: Whoami; onSignedOut: () => void }) {
  const [keys, setKeys] = useState<VendorKey[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [name, setName] = useState('');
  const [made, setMade] = useState<{ name: string; key: string } | null>(null);
  const [copied, setCopied] = useState(false);
  const [busy, setBusy] = useState(false);
  const { run, preview } = usePortal();
  const readOnly = preview !== null;

  const load = useCallback(async () => {
    try {
      setKeys((await run<{ keys: VendorKey[] }>('portal.key_list')).keys);
      setError(null);
    } catch (e) {
      setError(message(e));
    }
  }, [run]);
  useEffect(() => {
    void load();
  }, [load]);

  async function act(fn: () => Promise<void>) {
    setBusy(true);
    try {
      await fn();
      await load();
    } catch (e) {
      setError(message(e));
    } finally {
      setBusy(false);
    }
  }

  const create = () =>
    act(async () => {
      const label = name.trim();
      const result = await run<{ key: string }>('portal.key_create', { name: label });
      setMade({ name: label, key: result.key });
      setCopied(false);
      setName('');
    });

  const revoke = (key: VendorKey) =>
    act(async () => {
      await run('portal.key_revoke', { id: key.id });
    });

  async function copy(text: string) {
    try {
      await navigator.clipboard.writeText(text);
      setCopied(true);
    } catch {
      setError("Couldn't copy; select the key and copy it.");
    }
  }

  const now = Date.now();
  return (
    <Frame me={me} onSignedOut={onSignedOut}>
      <VStack gap={4}>
        <Heading level={1}>API keys</Heading>
        <Text type="supporting">
          A key lets your own software check invoice and payment status with {me.company.name} without anyone signing
          in. It reads what you see here for {me.vendor.name} and changes nothing. Send it as{' '}
          <code>Authorization: Bearer &lt;key&gt;</code> to <code>POST /portal/api/commands/portal.invoices</code> (or{' '}
          <code>portal.invoice</code>, <code>portal.payments</code>, <code>portal.payment</code>), or connect an agent
          to <code>/mcp</code> with it.
        </Text>
        {error && <Banner status="error" title={error} />}
        {made && (
          <Banner
            status="success"
            title={`Key ${made.name} created. Copy it now: it isn't shown again.`}
            description={
              <HStack gap={2} vAlign="end" wrap="wrap">
                <div style={{ flex: '1 1 20rem', minWidth: 0 }}>
                  <TextInput label="Key" value={made.key} onChange={() => {}} isReadOnly />
                </div>
                <Button
                  label={copied ? 'Copied' : 'Copy key'}
                  variant="secondary"
                  onClick={() => void copy(made.key)}
                />
              </HStack>
            }
          />
        )}
        {keys === null && !error && <Spinner label="Loading keys" />}
        {keys?.length === 0 && <Text type="supporting">No API keys yet.</Text>}
        {keys?.map((key) => (
          <HStack key={key.id} gap={3} hAlign="between" vAlign="center" wrap="wrap">
            <VStack gap={1}>
              <HStack gap={2} vAlign="center" wrap="wrap">
                <Text weight="semibold">{key.name}</Text>
                {key.revoked_at && <Badge label="Revoked" variant="neutral" />}
              </HStack>
              <Text type="supporting">{describe(key, now)}</Text>
            </VStack>
            {!key.revoked_at && (
              <Button
                label="Revoke"
                aria-label={`Revoke key ${key.name}`}
                variant="ghost"
                size="sm"
                isDisabled={readOnly || busy}
                onClick={() => void revoke(key)}
              />
            )}
          </HStack>
        ))}
        <form
          onSubmit={(e) => {
            e.preventDefault();
            void create();
          }}
        >
          <VStack gap={3}>
            <TextInput
              label="Name for a new key"
              description="What will use it, so you can tell keys apart. It lasts a year."
              value={name}
              onChange={setName}
              isDisabled={readOnly}
            />
            <HStack>
              <Button label="Create key" variant="secondary" type="submit" isDisabled={readOnly || busy || !name.trim()} />
            </HStack>
          </VStack>
        </form>
      </VStack>
    </Frame>
  );
}
