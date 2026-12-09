import { useRef, useState } from 'react';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { Heading } from '@astryxdesign/core/Heading';
import { HStack } from '@astryxdesign/core/HStack';
import { Link } from '@astryxdesign/core/Link';
import { Selector } from '@astryxdesign/core/Selector';
import { Text } from '@astryxdesign/core/Text';
import { TextInput } from '@astryxdesign/core/TextInput';
import { VStack } from '@astryxdesign/core/VStack';
import { run } from '../api/client';
import { acceptFor, base64, chosen } from '../documents/upload';
import { useSession } from '../session';
import { useCan } from '../permissions';

export interface SupportingDocument {
  document_id: string;
  filename: string;
  page_count: number | null;
  added_at: string;
  added_by: string;
  note: string | null;
}

type InboxFile = { id: string; filename: string };

export function SupportingDocuments({ billId, closed, documents, changed }: {
  billId: string; closed: boolean; documents: SupportingDocument[]; changed: () => void;
}) {
  const officeAvailable = !!useSession().me.office_converter_available;
  const can = useCan();
  const file = useRef<HTMLInputElement>(null);
  const [inbox, setInbox] = useState<InboxFile[] | null>(null);
  const [selected, setSelected] = useState('');
  const [note, setNote] = useState('');
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');

  async function act(action: () => Promise<void>) {
    setBusy(true);
    setError('');
    try { await action(); }
    catch (e) { setError(e instanceof Error ? e.message : String(e)); }
    finally { setBusy(false); }
  }

  async function attach(id: string) {
    await run('bill.attach_document', { bill_id: billId, document_id: id, note: note.trim() || undefined });
    setInbox(null);
    setSelected('');
    setNote('');
    changed();
  }

  async function upload(chosenFile: File) {
    const { problems } = chosen([chosenFile], officeAvailable);
    if (problems.length) throw new Error(problems[0]);
    const { result } = await run<InboxFile>('document.upload', {
      supporting: true, filename: chosenFile.name, content_base64: await base64(chosenFile),
    });
    // If attaching fails, the uploaded file is in the list to try again.
    setInbox([...(inbox ?? []), result]);
    setSelected(result.id);
    await attach(result.id);
  }

  return (
    <section aria-label="Supporting documents">
      <VStack gap={3}>
        <VStack gap={1}>
          <Heading level={2}>Supporting documents</Heading>
          <Text type="supporting">
            Added beside the bill, such as a delivery ticket. They are not part of the invoice pages that were approved.
          </Text>
        </VStack>
        {documents.map(d => (
          <HStack key={d.document_id} gap={3} vAlign="center" hAlign="between">
            <VStack gap={1}>
              <Link href={`/inbox/${d.document_id}`}>{d.filename}</Link>
              <Text type="supporting">
                Added by {d.added_by} · <time dateTime={d.added_at}>{new Date(d.added_at).toLocaleString()}</time>
                {d.page_count !== null && ` · ${d.page_count} ${d.page_count === 1 ? 'page' : 'pages'}`}
              </Text>
              {d.note && <Text>{d.note}</Text>}
            </VStack>
            {can('bill.detach_document') && (
              <Button label="Return to inbox" size="sm" variant="secondary" isDisabled={busy}
                onClick={() => act(async () => {
                  await run('bill.detach_document', { bill_id: billId, document_id: d.document_id });
                  setInbox(null);
                  changed();
                })} />
            )}
          </HStack>
        ))}
        {!closed && can('bill.attach_document') && (inbox === null ? (
          <HStack>
            <Button label="Add supporting document" variant="secondary" isDisabled={busy} onClick={() => act(async () => {
              const result = await run<{ documents: InboxFile[] }>('document.list', { status: 'inbox', limit: 500 });
              setInbox(result.result.documents);
            })} />
          </HStack>
        ) : (
          <VStack gap={3}>
            <Selector label="Document from inbox" placeholder="Choose a file" hasSearch
              options={inbox.map(d => ({ value: d.id, label: d.filename }))}
              value={selected} onChange={setSelected} isDisabled={busy} />
            <TextInput label="Note" isOptional value={note} onChange={setNote} isDisabled={busy}
              description="Up to 240 characters, shown with the file." />
            <HStack gap={2}>
              <Button label="Attach document" variant="primary" isDisabled={!selected || busy}
                onClick={() => act(() => attach(selected))} />
              {can('document.upload') && (
                <Button label="Upload a file" variant="secondary" isDisabled={busy} onClick={() => file.current?.click()} />
              )}
              <Button label="Cancel" variant="ghost" isDisabled={busy} onClick={() => setInbox(null)} />
            </HStack>
            <input ref={file} type="file" className="payvy-sr-only" accept={acceptFor(officeAvailable)} tabIndex={-1} aria-hidden="true"
              onChange={e => {
                const chosenFile = e.target.files?.[0];
                e.target.value = '';
                if (chosenFile) void act(() => upload(chosenFile));
              }} />
          </VStack>
        ))}
        {error && <Banner status="error" title={error} />}
      </VStack>
    </section>
  );
}
