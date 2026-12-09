// Settings → Vendor portal → Invoice uploads: whether vendors may send
// invoices through the portal (off by default) and the limits. An upload is
// an inbox document read like an emailed invoice; Payvy never makes a bill
// from one by itself.
import { useState } from 'react';
import { Button } from '@astryxdesign/core/Button';
import { Card } from '@astryxdesign/core/Card';
import { HStack } from '@astryxdesign/core/HStack';
import { NumberInput } from '@astryxdesign/core/NumberInput';
import { Switch } from '@astryxdesign/core/Switch';
import { useToast } from '@astryxdesign/core/Toast';
import { VStack } from '@astryxdesign/core/VStack';
import { run } from '../api/client';
import { useCan } from '../permissions';

export interface UploadSettings {
  accept_uploads: boolean;
  max_mb: number;
  per_day: number;
}

export function VendorPortalUploads({ uploads, onSaved }: { uploads: UploadSettings; onSaved: () => void }) {
  const canConfigure = useCan()('vendor_portal.configure_uploads');
  const [busy, setBusy] = useState(false);
  const [maxMb, setMaxMb] = useState<number | null>(uploads.max_mb);
  const [perDay, setPerDay] = useState<number | null>(uploads.per_day);
  const toast = useToast();

  async function save(patch: { accept_uploads?: boolean; max_file_mb?: number; files_per_day?: number }) {
    setBusy(true);
    try {
      await run('vendor_portal.configure_uploads', { accept_uploads: uploads.accept_uploads, ...patch });
      toast({ body: 'Upload settings saved' });
    } catch (e) {
      toast({ body: e instanceof Error ? e.message : String(e), type: 'error' });
    } finally {
      setBusy(false);
      onSaved();
    }
  }

  const changed = maxMb !== uploads.max_mb || perDay !== uploads.per_day;
  return (
    <Card>
      <VStack gap={4}>
        <Switch
          label="Take invoices through the portal"
          value={uploads.accept_uploads}
          isDisabled={busy || !canConfigure}
          changeAction={(accept_uploads) => save({ accept_uploads })}
          description="Signed-in vendors can upload PDFs and photos of invoices. Each lands in your inbox marked From portal and is read like an emailed invoice. If it names a different vendor than the one who sent it, it waits for you."
        />
        <HStack gap={3} wrap="wrap">
          <NumberInput label="Largest file (MB)" value={maxMb} min={1} max={25} onChange={setMaxMb} isDisabled={!canConfigure} />
          <NumberInput label="Files per vendor a day" value={perDay} min={1} max={500} onChange={setPerDay} isDisabled={!canConfigure} />
        </HStack>
        {canConfigure && (
          <Button
            label="Save limits"
            variant="secondary"
            size="sm"
            isDisabled={busy || !changed || maxMb === null || perDay === null}
            clickAction={() => save({ max_file_mb: maxMb ?? undefined, files_per_day: perDay ?? undefined })}
          />
        )}
      </VStack>
    </Card>
  );
}
