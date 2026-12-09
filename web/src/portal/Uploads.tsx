// Sending the company an invoice: a PDF or a photo, when the company takes
// them through the portal. Each upload lands in the company's inbox and is
// read like an emailed invoice; the answer here is the server's (received,
// duplicate with the date the earlier copy arrived, or not accepted).
import { useCallback, useEffect, useRef, useState } from 'react';
import { Badge } from '@astryxdesign/core/Badge';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { Heading } from '@astryxdesign/core/Heading';
import { HStack } from '@astryxdesign/core/HStack';
import { Link } from '@astryxdesign/core/Link';
import { Spinner } from '@astryxdesign/core/Spinner';
import { Text } from '@astryxdesign/core/Text';
import { TextInput } from '@astryxdesign/core/TextInput';
import { VStack } from '@astryxdesign/core/VStack';
import { acceptFor, base64, isOfficeFile } from '../documents/upload';
import { date } from '../money';
import { Frame } from './Invoices';
import { PortalError, usePortal, type Whoami } from './api';

export interface PublicUpload {
  id: string;
  filename: string;
  size_bytes: number;
  uploaded_at: string;
  status: 'received' | 'duplicate' | 'not_accepted';
  label: string;
  received_on?: string;
  po_number?: string;
  invoice_id?: string;
}

interface Uploads {
  accepting: boolean;
  office_converter_available?: boolean;
  max_file_mb: number;
  files_per_day: number;
  remaining_today: number;
  uploads: PublicUpload[];
}

function badgeVariant(status: PublicUpload['status']): 'info' | 'warning' | 'neutral' {
  if (status === 'received') return 'info';
  if (status === 'not_accepted') return 'warning';
  return 'neutral';
}

function statusLine(upload: PublicUpload): string {
  if (upload.status === 'duplicate' && upload.received_on) return `Already received on ${date(upload.received_on)}`;
  if (upload.status === 'not_accepted') return "This file wasn't accepted. Send it another way, or send a clean copy.";
  return `Sent ${new Date(upload.uploaded_at).toLocaleString()}`;
}

export function UploadPage({ me, onSignedOut }: { me: Whoami; onSignedOut: () => void }) {
  const [data, setData] = useState<Uploads | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [problems, setProblems] = useState<string[]>([]);
  const [poNumber, setPoNumber] = useState('');
  const [busy, setBusy] = useState<string | null>(null);
  const input = useRef<HTMLInputElement>(null);
  const { run, base, preview } = usePortal();
  const readOnly = preview !== null;

  const load = useCallback(() => {
    run<Uploads>('portal.uploads')
      .then((result) => {
        setData(result);
        setError(null);
      })
      .catch((e) => setError(e instanceof PortalError ? e.message : 'Could not load your uploads.'));
  }, [run]);
  useEffect(load, [load]);

  const officeAvailable = !!data?.office_converter_available;

  async function send(files: File[]) {
    if (!data || files.length === 0) return;
    const limit = data.max_file_mb * 1024 * 1024;
    const failed: string[] = [];
    for (const [index, file] of files.entries()) {
      if (!officeAvailable && isOfficeFile(file)) {
        failed.push(`${file.name} is a Word or Excel file, and this server can't convert them; send a PDF`);
        continue;
      }
      if (file.size > limit) {
        failed.push(`${file.name} is larger than ${data.max_file_mb} MB`);
        continue;
      }
      setBusy(`Sending ${index + 1} of ${files.length}: ${file.name}`);
      try {
        await run<{ upload: PublicUpload }>('portal.upload', {
          filename: file.name,
          content_base64: await base64(file),
          ...(poNumber.trim() ? { po_number: poNumber.trim() } : {}),
        });
      } catch (e) {
        failed.push(`${file.name}: ${e instanceof PortalError ? e.message : 'could not be sent'}`);
        if (e instanceof PortalError && e.status === 429) break;
      }
    }
    setBusy(null);
    setProblems(failed);
    setPoNumber('');
    load();
  }

  return (
    <Frame me={me} onSignedOut={onSignedOut}>
      <VStack gap={4}>
        <Link href={base}>Invoices</Link>
        <Heading level={1}>Send an invoice</Heading>
        {error && <Banner status="error" title={error} />}
        {!data && !error && <Spinner label="Loading" />}
        {data && !data.accepting && (
          <Text type="supporting">{me.company.name} doesn&apos;t take invoices here. Send them the way you do now.</Text>
        )}
        {data && data.accepting && (
          <VStack gap={3}>
            <Text type="supporting">
              {officeAvailable ? 'PDFs, photos, Word or Excel files' : 'PDFs and photos'}, up to {data.max_file_mb} MB each. {data.remaining_today} of {data.files_per_day} files left
              today. Each one reaches {me.company.name}&apos;s inbox and shows under Invoices once it has been read.
            </Text>
            <TextInput
              label="PO number (optional)"
              value={poNumber}
              onChange={setPoNumber}
              isDisabled={readOnly}
              placeholder="If the company gave you one"
            />
            <HStack gap={3} vAlign="center" wrap="wrap">
              <Button
                label="Choose files"
                variant="primary"
                isDisabled={readOnly || busy !== null || data.remaining_today === 0}
                onClick={() => input.current?.click()}
              />
              {busy && <Spinner size="sm" label={busy} />}
            </HStack>
            <input
              ref={input}
              type="file"
              className="payvy-sr-only"
              accept={acceptFor(officeAvailable)}
              multiple
              tabIndex={-1}
              aria-hidden="true"
              onChange={(e) => {
                void send(Array.from(e.target.files ?? []));
                e.target.value = '';
              }}
            />
            {problems.length > 0 && <Banner status="error" title={problems.join('. ')} />}
          </VStack>
        )}
        {data && data.uploads.length > 0 && (
          <VStack gap={3}>
            <Heading level={2}>Sent</Heading>
            {data.uploads.map((upload) => (
              <HStack key={upload.id} gap={3} hAlign="between" vAlign="center" wrap="wrap">
                <VStack gap={1}>
                  {upload.invoice_id ? (
                    <Link href={`${base}/invoices/${upload.invoice_id}`}>{upload.filename}</Link>
                  ) : (
                    <Text>{upload.filename}</Text>
                  )}
                  <Text type="supporting">
                    {statusLine(upload)}
                    {upload.po_number ? ` · PO ${upload.po_number}` : ''}
                  </Text>
                </VStack>
                <Badge label={upload.label} variant={badgeVariant(upload.status)} />
              </HStack>
            ))}
          </VStack>
        )}
      </VStack>
    </Frame>
  );
}
