// The vendor's side of a bill's messages. Bodies are rendered as text.
// A file, a credit memo, or one corrected invoice can go with a reply.
// A corrected invoice is not the amount owed until the company accepts it.
import { useEffect, useRef, useState } from 'react';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { Heading } from '@astryxdesign/core/Heading';
import { HStack } from '@astryxdesign/core/HStack';
import { Selector } from '@astryxdesign/core/Selector';
import { Text } from '@astryxdesign/core/Text';
import { TextArea } from '@astryxdesign/core/TextArea';
import { TextInput } from '@astryxdesign/core/TextInput';
import { VStack } from '@astryxdesign/core/VStack';
import { ACCEPT, base64 } from '../documents/upload';
import { cents, money } from '../money';
import { PortalError, portal } from './api';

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
  amount: string;
}

const KIND: { value: Kind; label: string }[] = [
  { value: 'file', label: 'File' },
  { value: 'credit_memo', label: 'Credit memo' },
  { value: 'corrected_invoice', label: 'Corrected invoice' },
];

export function Messages({
  invoiceId,
  company,
  onChanged,
}: {
  invoiceId: string;
  company: string;
  /** After a reply: the invoice's status may have changed. */
  onChanged: () => void;
}) {
  const input = useRef<HTMLInputElement>(null);
  const [thread, setThread] = useState<Thread | null>(null);
  const [text, setText] = useState('');
  const [files, setFiles] = useState<PendingFile[]>([]);
  const [error, setError] = useState<string | null>(null);
  const [note, setNote] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  // A file on a reply is an upload, so it is offered only when the company takes them.
  const [takesFiles, setTakesFiles] = useState(false);

  useEffect(() => {
    let cancel = false;
    portal
      .run<{ accepting: boolean }>('portal.uploads', {})
      .then((result) => {
        if (!cancel) setTakesFiles(result.accepting);
      })
      .catch(() => {});
    return () => {
      cancel = true;
    };
  }, []);

  function load() {
    portal
      .run<Thread>('portal.messages', { id: invoiceId })
      .then((result) => {
        setThread(result);
        setError(null);
      })
      .catch((e) => setError(e instanceof PortalError ? e.message : 'Could not load messages.'));
  }

  useEffect(() => {
    let cancel = false;
    portal
      .run<Thread>('portal.messages', { id: invoiceId })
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
  }, [invoiceId]);

  async function addFiles(list: File[]) {
    const room = 3 - files.length;
    const next = list.slice(0, room);
    const ready: PendingFile[] = [];
    for (const file of next) {
      ready.push({
        filename: file.name,
        content_base64: await base64(file),
        kind: 'file',
        amount: '',
      });
    }
    setFiles((current) => [...current, ...ready].slice(0, 3));
  }

  function setKind(index: number, kind: Kind) {
    setFiles((current) =>
      current.map((file, i) => {
        if (i !== index) {
          if (kind === 'corrected_invoice' && file.kind === 'corrected_invoice') {
            return { ...file, kind: 'file' };
          }
          return file;
        }
        return { ...file, kind, amount: kind === 'corrected_invoice' ? file.amount : '' };
      }),
    );
  }

  async function openFile(documentId: string) {
    setError(null);
    try {
      const file = await portal.run<{ download_url: string }>('portal.attachment', { document_id: documentId });
      window.open(file.download_url, '_blank', 'noopener');
    } catch (e) {
      setError(e instanceof PortalError ? e.message : 'Could not open that file.');
    }
  }

  async function reply() {
    const body = text.trim();
    if (!body) return;
    const attachments = [];
    for (const file of files) {
      if (file.kind === 'corrected_invoice') {
        const amount = cents(file.amount);
        if (amount == null || amount < 1) {
          setError('A corrected invoice needs an amount.');
          return;
        }
        attachments.push({
          filename: file.filename,
          content_base64: file.content_base64,
          kind: file.kind,
          amount_cents: amount,
        });
      } else {
        attachments.push({
          filename: file.filename,
          content_base64: file.content_base64,
          kind: file.kind,
        });
      }
    }
    setBusy(true);
    setError(null);
    setNote(null);
    try {
      const result = await portal.run<{
        arrival?: { kind: string; pending: boolean };
        message: PortalMessage;
      }>('portal.reply', { id: invoiceId, body, ...(attachments.length > 0 ? { attachments } : {}) });
      setText('');
      setFiles([]);
      if (result.arrival?.pending) {
        setNote('The company has the corrected invoice. It is not the amount owed until they accept it.');
      } else if (result.arrival) {
        setNote('The company recorded this copy. The amount is unchanged.');
      } else if (result.message.attachments.some((file) => file.kind === 'credit_memo')) {
        setNote('The credit memo is filed with the invoice. It does not change what is owed by itself.');
      }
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
          {thread.dispute.vendor_note && <Text>{thread.dispute.vendor_note}</Text>}
        </VStack>
      )}
      {error && <Banner status="error" title={error} />}
      {note && <Banner status="info" title={note} />}
      {thread === null && !error && <Text type="supporting">Loading messages…</Text>}
      {thread && thread.messages.length === 0 && <Text type="supporting">No messages yet.</Text>}
      {thread?.messages.map((message) => (
        <VStack key={message.id} gap={1}>
          <Text weight="semibold">{message.yours ? 'You' : company}</Text>
          <Text>{message.body}</Text>
          {message.attachments.map((file) => (
            <HStack key={file.document_id}>
              <Button label={file.filename} variant="ghost" size="sm" onClick={() => void openFile(file.document_id)} />
            </HStack>
          ))}
          <Text type="supporting">{new Date(message.created_at).toLocaleString()}</Text>
        </VStack>
      ))}
      <TextArea label="Reply" value={text} onChange={setText} description={`This is sent to ${company} as you write it.`} />
      {files.map((file, index) => (
        <VStack key={`${file.filename}-${index}`} gap={2}>
          <Text>{file.filename}</Text>
          <Selector
            label="Kind"
            value={file.kind}
            onChange={(value) => setKind(index, value as Kind)}
            options={KIND}
          />
          {file.kind === 'corrected_invoice' && (
            <TextInput
              label="Corrected amount"
              value={file.amount}
              onChange={(amount) =>
                setFiles((current) => current.map((item, i) => (i === index ? { ...item, amount } : item)))
              }
              description="What the corrected invoice charges. The company accepts it before it is owed."
            />
          )}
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
            isDisabled={busy || files.length >= 3}
            onClick={() => input.current?.click()}
          />
        )}
        <Button label="Reply" variant="primary" isDisabled={busy || text.trim().length === 0} clickAction={reply} />
      </HStack>
      <input
        ref={input}
        type="file"
        className="payvy-sr-only"
        accept={ACCEPT}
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
