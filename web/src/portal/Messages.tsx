// The vendor's side of a bill's messages. Bodies are rendered as text.
// A file, a credit memo, or one corrected invoice can go with a reply.
// A corrected invoice goes to the company to be read and reviewed like any
// invoice; nothing typed here becomes an amount.
import { useEffect, useRef, useState } from 'react';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { Heading } from '@astryxdesign/core/Heading';
import { HStack } from '@astryxdesign/core/HStack';
import { Selector } from '@astryxdesign/core/Selector';
import { Text } from '@astryxdesign/core/Text';
import { TextArea } from '@astryxdesign/core/TextArea';
import { VStack } from '@astryxdesign/core/VStack';
import { acceptFor, base64 } from '../documents/upload';
import { money } from '../money';
import { PortalError, usePortal } from './api';

interface Attachment {
  document_id: string;
  filename: string;
  kind: string;
}

interface PortalMessage {
  id: string;
  direction: 'to_vendor' | 'from_vendor';
  body: string;
  created_at: string;
  yours: boolean;
  attachments: Attachment[];
}

interface Thread {
  messages: PortalMessage[];
  dispute?: { withheld_cents: number; vendor_note?: string };
}

type Kind = 'file' | 'credit_memo' | 'corrected_invoice';

interface PendingFile {
  filename: string;
  content_base64: string;
  kind: Kind;
  size: number;
}

// The server takes 36 MB a request, and base64 adds a third.
const REPLY_FILES_MB = 24;

const KIND: { value: Kind; label: string }[] = [
  { value: 'file', label: 'File' },
  { value: 'credit_memo', label: 'Credit memo' },
  { value: 'corrected_invoice', label: 'Corrected invoice' },
];

export function Messages({
  invoiceId,
  company,
  officeAvailable = false,
  onChanged,
}: {
  invoiceId: string;
  company: string;
  officeAvailable?: boolean;
  /** After a reply: the invoice's status may have changed. */
  onChanged: () => void;
}) {
  const input = useRef<HTMLInputElement>(null);
  const { run, preview } = usePortal();
  const readOnly = preview !== null;
  const [thread, setThread] = useState<Thread | null>(null);
  const [text, setText] = useState('');
  const [files, setFiles] = useState<PendingFile[]>([]);
  const [error, setError] = useState<string | null>(null);
  const [note, setNote] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  // A file on a reply is an upload, so it is offered only when the company takes them.
  const [takesFiles, setTakesFiles] = useState(false);
  const [maxMb, setMaxMb] = useState(0);

  useEffect(() => {
    let cancel = false;
    run<{ accepting: boolean; max_file_mb: number }>('portal.uploads', {})
      .then((result) => {
        if (cancel) return;
        setTakesFiles(result.accepting);
        setMaxMb(result.max_file_mb);
      })
      .catch(() => {});
    return () => {
      cancel = true;
    };
  }, [run]);

  function load() {
    run<Thread>('portal.messages', { id: invoiceId })
      .then((result) => {
        setThread(result);
        setError(null);
      })
      .catch((e) => setError(e instanceof PortalError ? e.message : 'Could not load messages.'));
  }

  useEffect(() => {
    let cancel = false;
    run<Thread>('portal.messages', { id: invoiceId })
      .then((result) => {
        if (cancel) return;
        setThread(result);
        setError(null);
      })
      .catch((e) => {
        if (!cancel) setError(e instanceof PortalError ? e.message : 'Could not load messages.');
      });
    return () => {
      cancel = true;
    };
  }, [invoiceId, run]);

  async function addFiles(list: File[]) {
    setError(null);
    const next = list.slice(0, 3 - files.length);
    let total = files.reduce((sum, file) => sum + file.size, 0);
    const ready: PendingFile[] = [];
    for (const file of next) {
      if (maxMb > 0 && file.size > maxMb * 1024 * 1024) {
        setError(`${file.name} is larger than ${maxMb} MB.`);
        continue;
      }
      if (total + file.size > REPLY_FILES_MB * 1024 * 1024) {
        setError(`The files on one reply can total ${REPLY_FILES_MB} MB. Send ${file.name} in another reply.`);
        continue;
      }
      total += file.size;
      ready.push({ filename: file.name, content_base64: await base64(file), kind: 'file', size: file.size });
    }
    setFiles((current) => [...current, ...ready].slice(0, 3));
  }

  // One corrected invoice a reply: choosing it on a second file moves it.
  function setKind(index: number, kind: Kind) {
    setFiles((current) =>
      current.map((file, i) => {
        if (i === index) return { ...file, kind };
        if (kind === 'corrected_invoice' && file.kind === 'corrected_invoice') return { ...file, kind: 'file' };
        return file;
      }),
    );
  }

  async function openFile(documentId: string) {
    setError(null);
    // Opened before the request, while the click still counts as the
    // person's: a window opened after an await is blocked as a popup.
    const tab = window.open('', '_blank');
    try {
      const file = await run<{ download_url: string }>('portal.attachment', { document_id: documentId });
      if (tab) {
        tab.opener = null;
        tab.location.replace(file.download_url);
      } else {
        window.location.assign(file.download_url);
      }
    } catch (e) {
      tab?.close();
      setError(e instanceof PortalError ? e.message : 'Could not open that file.');
    }
  }

  async function reply() {
    const body = text.trim();
    if (!body) return;
    const attachments = files.map((file) => ({
      filename: file.filename,
      content_base64: file.content_base64,
      kind: file.kind,
    }));
    setBusy(true);
    setError(null);
    setNote(null);
    try {
      const result = await run<{
        corrected_invoice_received?: boolean;
        not_accepted?: string[];
        message: PortalMessage;
      }>('portal.reply', { id: invoiceId, body, ...(attachments.length > 0 ? { attachments } : {}) });
      setText('');
      setFiles([]);
      const notes: string[] = [];
      if (result.not_accepted?.length) {
        notes.push(`Your reply was sent, but ${result.not_accepted.join(', ')} wasn't accepted.`);
      }
      if (result.corrected_invoice_received) {
        notes.push(`${company} has the corrected invoice and will review it. The amount here changes only if they accept it.`);
      }
      if (result.message.attachments.some((file) => file.kind === 'credit_memo')) {
        notes.push('The credit memo is filed with the invoice. It does not change what is owed by itself.');
      }
      setNote(notes.length > 0 ? notes.join(' ') : null);
      load();
      onChanged();
    } catch (e) {
      setError(e instanceof PortalError ? e.message : 'Could not send that reply.');
    } finally {
      setBusy(false);
    }
  }

  return (
    <VStack gap={4}>
      <Heading level={2}>Messages</Heading>
      {thread?.dispute && (
        <VStack gap={1}>
          <Text hasTabularNumbers>Withheld as disputed: {money(thread.dispute.withheld_cents)}</Text>
          {thread.dispute.vendor_note && <Text className="payvy-message-body">{thread.dispute.vendor_note}</Text>}
        </VStack>
      )}
      {error && <Banner status="error" title={error} />}
      {note && <Banner status="info" title={note} />}
      {thread === null && !error && <Text type="supporting">Loading messages…</Text>}
      {thread && thread.messages.length === 0 && <Text type="supporting">No messages yet.</Text>}
      {thread?.messages.map((message) => (
        <VStack key={message.id} gap={1}>
          <Text weight="semibold">{message.yours ? 'You' : company}</Text>
          <Text className="payvy-message-body">{message.body}</Text>
          {message.attachments.map((file) => (
            <HStack key={file.document_id}>
              <Button label={file.filename} variant="ghost" size="sm" onClick={() => void openFile(file.document_id)} />
            </HStack>
          ))}
          <Text type="supporting">{new Date(message.created_at).toLocaleString()}</Text>
        </VStack>
      ))}
      <TextArea
        label="Reply"
        value={text}
        onChange={setText}
        isDisabled={readOnly}
        description={`This is sent to ${company} as you write it.`}
      />
      {files.map((file, index) => (
        <VStack key={`${file.filename}-${index}`} gap={2}>
          <Text>{file.filename}</Text>
          <Selector
            label="Kind"
            value={file.kind}
            onChange={(value) => setKind(index, value as Kind)}
            options={KIND}
          />
          <HStack>
            <Button
              label="Remove file"
              variant="ghost"
              size="sm"
              onClick={() => setFiles((current) => current.filter((_, i) => i !== index))}
            />
          </HStack>
        </VStack>
      ))}
      <HStack gap={2} wrap="wrap">
        {takesFiles && (
          <Button
            label="Add a file"
            variant="secondary"
            isDisabled={readOnly || busy || files.length >= 3}
            onClick={() => input.current?.click()}
          />
        )}
        <Button
          label="Reply"
          variant="primary"
          isDisabled={readOnly || busy || text.trim().length === 0}
          clickAction={reply}
        />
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
          void addFiles(Array.from(e.target.files ?? []));
          e.target.value = '';
        }}
      />
    </VStack>
  );
}
