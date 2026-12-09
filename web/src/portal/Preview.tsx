// "View vendor portal": a person at the company sees a vendor's portal as
// the vendor does, read-only. Nobody signs in as a contact: opening the
// preview is the person's own command (`vendor.portal_preview`, on the
// record), which returns a ticket; the portal's pages then run their reads
// on the company's command route with that ticket, as this person. The
// server answers only the portal's reads and refuses everything else with
// "Preview is read-only", so the disabled buttons here are a courtesy.
import { useEffect, useMemo, useState } from 'react';
import { useParams } from 'react-router';
import { Banner } from '@astryxdesign/core/Banner';
import { Spinner } from '@astryxdesign/core/Spinner';
import { run as runCommand } from '../api/client';
import { Button } from '@astryxdesign/core/Button';
import { Center } from '@astryxdesign/core/Center';
import { VStack } from '@astryxdesign/core/VStack';
import { PortalPages } from './PortalApp';
import { PortalError, PortalViewContext, type PortalView, type Run, type Whoami } from './api';

interface Opened {
  vendor: { id: string; name: string };
  portal: { enabled: boolean };
  ticket: string;
  header: string;
}

const open = (vendorId: string) =>
  runCommand<Opened>('vendor.portal_preview', { vendor_id: vendorId }).then((r) => r.result);

async function read<R>(opened: Opened, name: string, input: Record<string, unknown>): Promise<R> {
  const res = await fetch(`/api/commands/${name}`, {
    method: 'POST',
    credentials: 'same-origin',
    headers: {
      'x-payvy-client': 'web',
      'content-type': 'application/json',
      [opened.header]: `${opened.vendor.id}:${opened.ticket}`,
    },
    body: JSON.stringify({ input }),
  });
  const text = await res.text();
  const data = text ? JSON.parse(text) : null;
  if (!res.ok) {
    const e = data?.error ?? {};
    throw new PortalError(res.status, e.code ?? 'error', e.message ?? res.statusText);
  }
  return data.result as R;
}

export function PortalPreview() {
  const { id = '' } = useParams();
  const [opened, setOpened] = useState<Opened | null>(null);
  const [me, setMe] = useState<Whoami | null>(null);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    let cancel = false;
    setOpened(null);
    setMe(null);
    setError(null);
    open(id)
      .then(async (o) => {
        const who = await read<Whoami>(o, 'portal.whoami', {});
        if (cancel) return;
        setOpened(o);
        setMe(who);
      })
      .catch((e) => {
        if (!cancel) setError(e instanceof Error ? e.message : String(e));
      });
    return () => {
      cancel = true;
    };
  }, [id]);

  const view = useMemo<PortalView | null>(() => {
    if (!opened) return null;
    // A ticket lasts half an hour. When it runs out the preview is opened
    // again, once, which is recorded like the first time.
    let current = opened;
    const run: Run = async <R,>(name: string, input: Record<string, unknown> = {}) => {
      try {
        return await read<R>(current, name, input);
      } catch (e) {
        if (!(e instanceof PortalError) || e.status !== 403 || !e.message.includes('preview has ended')) throw e;
        current = await open(opened.vendor.id);
        return read<R>(current, name, input);
      }
    };
    return {
      run,
      base: `/vendors/${opened.vendor.id}/portal`,
      preview: { portalEnabled: opened.portal.enabled, back: `/vendors/${opened.vendor.id}` },
    };
  }, [opened]);

  if (error) {
    return (
      <Center height="100%">
        <VStack gap={3}>
          <Banner status="error" title="Couldn't open the preview" description={error} />
          <Button label="Back to the vendor" variant="secondary" href={`/vendors/${id}`} />
        </VStack>
      </Center>
    );
  }
  if (!view || !me) {
    return (
      <Center height="100%">
        <Spinner size="lg" label="Opening the preview" />
      </Center>
    );
  }
  return (
    <PortalViewContext.Provider value={view}>
      <PortalPages base={view.base} nested me={me} onSignedOut={() => {}} />
    </PortalViewContext.Provider>
  );
}
