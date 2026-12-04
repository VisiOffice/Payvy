// Settings › Webhooks: addresses that get a signed nudge when events
// happen. A delivery lists event ids and kinds only; the receiver
// reads the events from the event feed with its own key.
import { useCallback, useEffect, useState } from 'react';
import { Badge } from '@astryxdesign/core/Badge';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { Card } from '@astryxdesign/core/Card';
import { CheckboxInput } from '@astryxdesign/core/CheckboxInput';
import { Heading } from '@astryxdesign/core/Heading';
import { HStack } from '@astryxdesign/core/HStack';
import { Spinner } from '@astryxdesign/core/Spinner';
import { Text } from '@astryxdesign/core/Text';
import { TextInput } from '@astryxdesign/core/TextInput';
import { useToast } from '@astryxdesign/core/Toast';
import { VStack } from '@astryxdesign/core/VStack';
import { preview, run } from '../api/client';
import { Page } from '../Page';
import { ReasonDialog } from '../inbox/ReasonDialog';

interface Endpoint {
  id: string;
  url: string;
  kinds: string[];
  status: 'active' | 'paused' | 'failing' | 'deleted';
  delivered_through_id: number;
  consecutive_failures: number;
  last_success_at: string | null;
  last_failure_at: string | null;
  last_status_code: number | null;
  last_delivery?: Delivery | null;
}

interface Delivery {
  id: string;
  from_id: number;
  to_id: number;
  event_count: number;
  status: string;
  failure: string | null;
  status_code: number | null;
  attempt: number;
  started_at: string;
  finished_at: string | null;
}

const COMMON_KINDS: { pattern: string; label: string }[] = [
  { pattern: 'bill.*', label: 'Bills (paid, released, returned…)' },
  { pattern: 'payment.*', label: 'Payments' },
  { pattern: 'vendor.*', label: 'Vendors and payees' },
  { pattern: 'request.*', label: 'Requests' },
  { pattern: 'po.*', label: 'Purchase orders' },
];

const STATUS_BADGE: Record<Endpoint['status'], { label: string; variant: 'success' | 'warning' | 'error' | 'neutral' }> = {
  active: { label: 'Active', variant: 'success' },
  paused: { label: 'Paused', variant: 'warning' },
  failing: { label: 'Failing', variant: 'error' },
  deleted: { label: 'Deleted', variant: 'neutral' },
};

async function confirmed<R>(name: string, input: object): Promise<R> {
  const p = await preview(name as never, input as never);
  return (await run(name as never, input as never, p.confirm_token)).result as R;
}

export function Webhooks() {
  const [endpoints, setEndpoints] = useState<Endpoint[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [url, setUrl] = useState('');
  const [everything, setEverything] = useState(true);
  const [kinds, setKinds] = useState<string[]>([]);
  const [secret, setSecret] = useState<string | null>(null);
  const [openId, setOpenId] = useState<string | null>(null);
  const [deliveries, setDeliveries] = useState<Record<string, Delivery[]>>({});
  const [deleting, setDeleting] = useState<Endpoint | null>(null);
  const toast = useToast();

  const load = useCallback(() => {
    run<{ endpoints: Endpoint[] }>('webhook.list', {})
      .then((r) => { setEndpoints(r.result.endpoints); setError(null); })
      .catch((e) => setError(e.message));
  }, []);
  useEffect(load, [load]);

  async function copy(text: string, what: string) {
    try {
      await navigator.clipboard.writeText(text);
      toast({ body: `${what} copied` });
    } catch {
      toast({ body: `Couldn't copy; select the ${what.toLowerCase()} and copy it`, type: 'error' });
    }
  }

  async function add() {
    try {
      const r = await confirmed<{ endpoint: Endpoint; secret: string }>('webhook.create', {
        url: url.trim(),
        kinds: everything ? [] : kinds,
      });
      setSecret(r.secret);
      setUrl('');
      toast({ body: 'Webhook added' });
      load();
    } catch (e) {
      toast({ body: e instanceof Error ? e.message : String(e), type: 'error' });
    }
  }

  async function act(name: string, endpoint: Endpoint, confirmIt = false) {
    try {
      if (confirmIt) await confirmed(name, { endpoint_id: endpoint.id });
      else await run(name as never, { endpoint_id: endpoint.id } as never);
      toast({ body: 'Done' });
      load();
    } catch (e) {
      toast({ body: e instanceof Error ? e.message : String(e), type: 'error' });
    }
  }

  async function rotate(endpoint: Endpoint) {
    try {
      const r = await confirmed<{ secret: string }>('webhook.rotate_secret', { endpoint_id: endpoint.id });
      setSecret(r.secret);
      toast({ body: 'Secret rotated; the old one works for 24 hours' });
      load();
    } catch (e) {
      toast({ body: e instanceof Error ? e.message : String(e), type: 'error' });
    }
  }

  async function sendTest(endpoint: Endpoint) {
    try {
      const r = (await run('webhook.test', { endpoint_id: endpoint.id })).result as { status_code: number | null; failure: string | null };
      toast({
        body: r.status_code ? `Test delivered (HTTP ${r.status_code})` : `Test failed: ${r.failure ?? 'no answer'}`,
        type: r.status_code && r.status_code < 300 ? undefined : 'error',
      });
      loadDeliveries(endpoint.id);
    } catch (e) {
      toast({ body: e instanceof Error ? e.message : String(e), type: 'error' });
    }
  }

  async function loadDeliveries(id: string) {
    const r = await run<{ deliveries: Delivery[] }>('webhook.deliveries', { endpoint_id: id });
    setDeliveries((prev) => ({ ...prev, [id]: r.result.deliveries }));
  }

  return (
    <Page title="Webhooks" narrow description="Tell another system when something happens. A delivery lists event ids and kinds only; the receiver reads the events from the event feed.">
      {error && <Banner status="error" title="Couldn't load webhooks" description={error} />}
      {!endpoints && !error && <Spinner label="Loading" />}
      <VStack gap={4}>
        <Card>
          <VStack gap={3}>
            <Heading level={2}>Add a webhook</Heading>
            <TextInput label="Address (https)" value={url} onChange={setUrl} placeholder="https://hooks.example.com/payvy" />
            <CheckboxInput label="Everything" value={everything} onChange={setEverything} />
            {!everything && COMMON_KINDS.map((k) => (
              <CheckboxInput
                key={k.pattern}
                label={k.label}
                value={kinds.includes(k.pattern)}
                onChange={(v) => setKinds((prev) => v ? [...prev, k.pattern] : prev.filter((x) => x !== k.pattern))}
              />
            ))}
            <HStack gap={2}>
              <Button label="Add webhook" variant="primary" isDisabled={!url.trim() || (!everything && kinds.length === 0)} clickAction={add} />
            </HStack>
            <Text type="supporting">The signing secret is shown once, after you save. Private or internal addresses are refused.</Text>
          </VStack>
        </Card>

        {secret && (
          <Banner status="warning" title="Copy this secret now" description="It will not be shown again. The receiver checks the Payvy-Signature header with it." collapsible={false}>
            <VStack gap={2}>
              <Text>{secret}</Text>
              <HStack gap={2}>
                <Button label="Copy secret" variant="primary" size="sm" onClick={() => void copy(secret, 'Secret')} />
                <Button label="Done" variant="ghost" size="sm" onClick={() => setSecret(null)} />
              </HStack>
            </VStack>
          </Banner>
        )}

        {endpoints?.map((e) => (
          <Card key={e.id}>
            <VStack gap={3}>
              <HStack gap={2} vAlign="center" wrap="wrap">
                <Text weight="semibold">{e.url}</Text>
                <Badge label={STATUS_BADGE[e.status].label} variant={STATUS_BADGE[e.status].variant} />
                <span style={{ flex: 1 }} />
                <Button label={openId === e.id ? 'Hide' : 'Deliveries'} variant="ghost" size="sm" onClick={() => {
                  const next = openId === e.id ? null : e.id;
                  setOpenId(next);
                  if (next) void loadDeliveries(e.id);
                }} />
              </HStack>
              <Text type="supporting">
                {e.kinds.length === 0 ? 'Every kind of event' : e.kinds.join(', ')}
                {` · acknowledged through event ${e.delivered_through_id}`}
                {e.last_delivery ? ` · last delivery ${e.last_delivery.status}${e.last_delivery.status_code ? ` (HTTP ${e.last_delivery.status_code})` : ''}` : ''}
              </Text>
              {e.status === 'failing' && (
                <Banner status="error" title="Deliveries are failing"
                  description={`Last failure ${e.last_failure_at ?? ''}${e.last_status_code ? ` (HTTP ${e.last_status_code})` : ''}. Resume continues from event ${e.delivered_through_id}; nothing was lost.`} />
              )}
              <HStack gap={2} wrap="wrap">
                <Button label="Send test" variant="secondary" size="sm" clickAction={() => sendTest(e)} />
                {e.status === 'active' && <Button label="Pause" variant="ghost" size="sm" clickAction={() => act('webhook.pause', e)} />}
                {e.status !== 'active' && <Button label="Resume" variant="secondary" size="sm" clickAction={() => act('webhook.resume', e)} />}
                <Button label="Rotate secret" variant="ghost" size="sm" clickAction={() => rotate(e)} />
                <Button label="Delete" variant="ghost" size="sm" onClick={() => setDeleting(e)} />
              </HStack>
              {openId === e.id && (
                <VStack gap={1}>
                  {(deliveries[e.id] ?? []).length === 0 && <Text type="supporting">No deliveries yet.</Text>}
                  {(deliveries[e.id] ?? []).map((d) => (
                    <Text key={d.id} type="supporting">
                      {d.started_at.slice(0, 19).replace('T', ' ')} · events {d.from_id}–{d.to_id} ({d.event_count}) · {d.status}
                      {d.status_code ? ` · HTTP ${d.status_code}` : ''}{d.failure ? ` · ${d.failure}` : ''}
                    </Text>
                  ))}
                </VStack>
              )}
            </VStack>
          </Card>
        ))}
        {endpoints?.length === 0 && <Text type="supporting">No webhooks yet.</Text>}
      </VStack>

      {deleting && (
        <ReasonDialog
          title={`Delete the webhook for ${deleting.url}?`}
          subtitle="Deliveries stop. The history stays."
          actionLabel="Delete"
          isRequired={false}
          onClose={() => setDeleting(null)}
          onSubmit={async () => {
            await act('webhook.delete', deleting, true);
            setDeleting(null);
          }}
        />
      )}
    </Page>
  );
}
