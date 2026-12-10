import { type ComponentProps, useRef, useState } from 'react';
import { Badge } from '@astryxdesign/core/Badge';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { Card } from '@astryxdesign/core/Card';
import { DateInput } from '@astryxdesign/core/DateInput';
import { Dialog, DialogHeader } from '@astryxdesign/core/Dialog';
import { Heading } from '@astryxdesign/core/Heading';
import { HStack } from '@astryxdesign/core/HStack';
import { Link } from '@astryxdesign/core/Link';
import { Selector } from '@astryxdesign/core/Selector';
import { Text } from '@astryxdesign/core/Text';
import { TextInput } from '@astryxdesign/core/TextInput';
import { useToast } from '@astryxdesign/core/Toast';
import { VStack } from '@astryxdesign/core/VStack';
import { run } from '../api/client';
import { acceptFor, base64, chosen } from '../documents/upload';
import { useSession } from '../session';
import { ReasonDialog } from '../inbox/ReasonDialog';
import { date } from '../money';
import { Allowed, useCan } from '../permissions';
import {
  DOC_KINDS,
  docKindLabel,
  type DocKind,
  type VendorDocument,
  type VendorDocumentRequest,
  type VendorDocumentStatus,
  type VendorTaxId,
} from '../requests/model';
import type { PersonOption } from '../workflows/StepEditor';

type ISODate = NonNullable<ComponentProps<typeof DateInput>['value']>;
type BadgeVariant = 'neutral' | 'info' | 'warning' | 'success' | 'error';

const DOC_STATUS: Record<VendorDocumentStatus, { label: string; variant: BadgeVariant }> = {
  submitted: { label: 'Submitted', variant: 'info' },
  accepted: { label: 'Accepted', variant: 'success' },
  rejected: { label: 'Rejected', variant: 'error' },
  superseded: { label: 'Superseded', variant: 'neutral' },
};

const REQ_STATUS: Record<VendorDocumentRequest['status'], { label: string; variant: BadgeVariant }> = {
  open: { label: 'Open', variant: 'warning' },
  fulfilled: { label: 'Fulfilled', variant: 'success' },
  cancelled: { label: 'Cancelled', variant: 'neutral' },
};

function isoOrUndefined(v: string): ISODate | undefined {
  return /^\d{4}-\d{2}-\d{2}$/.test(v) ? (v as ISODate) : undefined;
}

export function maskTin(t: VendorTaxId): string {
  return t.type === 'ssn' ? `SSN · •••-••-${t.last4}` : `EIN · ••-•••${t.last4}`;
}

function expiryBadge(d: VendorDocument): { label: string; variant: BadgeVariant } | null {
  if (!d.expires_on || d.status !== 'accepted') return null;
  if (d.expiry_state === 'expired') {
    return { label: `Expired ${date(d.expires_on)}`, variant: 'error' };
  }
  if (d.expiry_state === 'expiring_soon') {
    if (d.days_until_expiry === 0) return { label: 'Expires today', variant: 'warning' };
    if (typeof d.days_until_expiry === 'number') {
      return { label: `Expires in ${d.days_until_expiry}d`, variant: 'warning' };
    }
    return { label: `Expires ${date(d.expires_on)}`, variant: 'warning' };
  }
  return { label: `Expires ${date(d.expires_on)}`, variant: 'neutral' };
}

export function VendorDocuments({
  vendorId,
  vendorName,
  documents,
  documentRequests,
  taxId,
  people = [],
  readOnly = false,
  onChanged,
}: {
  vendorId: string;
  vendorName: string;
  documents: VendorDocument[];
  documentRequests: VendorDocumentRequest[];
  taxId?: VendorTaxId | null;
  people?: PersonOption[];
  readOnly?: boolean;
  onChanged?: () => Promise<void>;
}) {
  const can = useCan();
  const toast = useToast();

  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const [accepting, setAccepting] = useState<VendorDocument | null>(null);
  const [rejecting, setRejecting] = useState<VendorDocument | null>(null);
  const [uploadOpen, setUploadOpen] = useState(false);
  const [requestOpen, setRequestOpen] = useState(false);
  const [tinOpen, setTinOpen] = useState(false);

  const nameOf = (actor: string) => people.find((p) => p.value === actor)?.label ?? actor;
  const openRequests = documentRequests.filter((r) => r.status === 'open');
  const closedRequests = documentRequests.filter((r) => r.status !== 'open');
  const canUpload = !readOnly && can('vendor.file_document') && can('document.upload');

  async function act(fn: () => Promise<void>) {
    setBusy(true);
    setError(null);
    try {
      await fn();
      if (onChanged) await onChanged();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  }

  return (
    <section aria-label="Vendor documents">
      <VStack gap={4}>
        <HStack gap={3} vAlign="center" hAlign="between" wrap="wrap">
          <Heading level={2}>Documents</Heading>
          {!readOnly && (
            <HStack gap={2} wrap="wrap">
              <Allowed command="vendor.request_document">
                <Button
                  label="Request document"
                  variant="secondary"
                  size="sm"
                  isDisabled={busy}
                  onClick={() => setRequestOpen(true)}
                />
              </Allowed>
              {canUpload && (
                <Button
                  label="Upload document"
                  variant="primary"
                  size="sm"
                  isDisabled={busy}
                  onClick={() => setUploadOpen(true)}
                />
              )}
            </HStack>
          )}
        </HStack>

        {error && <Banner status="error" title={error} />}

        {!readOnly && (
          <Card>
            <HStack gap={3} vAlign="center" hAlign="between" wrap="wrap">
              <VStack gap={1}>
                <Text weight="semibold">Taxpayer ID</Text>
                {taxId ? (
                  <HStack gap={2} vAlign="center" wrap="wrap">
                    <Text>{maskTin(taxId)}</Text>
                    <Text type="supporting">
                      Updated by {nameOf(taxId.updated_by)} on {date(taxId.updated_at)}
                    </Text>
                  </HStack>
                ) : (
                  <Text type="supporting">Not on file yet. Enter when accepting a W-9 or at any time.</Text>
                )}
              </VStack>
              <Allowed command="vendor.set_tax_id">
                <Button
                  label={taxId ? 'Update taxpayer ID' : 'Enter taxpayer ID'}
                  variant="secondary"
                  size="sm"
                  isDisabled={busy}
                  onClick={() => setTinOpen(true)}
                />
              </Allowed>
            </HStack>
          </Card>
        )}

        {(openRequests.length > 0 || closedRequests.length > 0) && (
          <Card>
            <VStack gap={3}>
              <Heading level={3}>Document requests</Heading>
              {openRequests.length === 0 ? (
                <Text type="supporting">No open document requests.</Text>
              ) : (
                <div className="payvy-row-list">
                  {openRequests.map((r) => (
                    <HStack key={r.id} gap={3} vAlign="center" hAlign="between" wrap="wrap">
                      <VStack gap={1}>
                        <HStack gap={2} vAlign="center" wrap="wrap">
                          <Text weight="semibold">{docKindLabel(r.kind)}</Text>
                          <Badge label={REQ_STATUS[r.status].label} variant={REQ_STATUS[r.status].variant} />
                          {r.overdue && <Badge label="Overdue" variant="error" />}
                          {r.due_on && <Text type="supporting">Due {date(r.due_on)}</Text>}
                        </HStack>
                        <Text type="supporting">
                          Requested by {nameOf(r.created_by)} on {date(r.created_at)}
                          {r.note ? ` · ${r.note}` : ''}
                        </Text>
                      </VStack>
                      {!readOnly && (
                        <Allowed command="vendor.cancel_document_request">
                          <Button
                            label="Cancel"
                            aria-label={`Cancel ${docKindLabel(r.kind)} request`}
                            variant="ghost"
                            size="sm"
                            isDisabled={busy}
                            clickAction={() =>
                              act(async () => {
                                await run('vendor.cancel_document_request', { request_id: r.id });
                                toast({ body: `${docKindLabel(r.kind)} request cancelled` });
                              })
                            }
                          />
                        </Allowed>
                      )}
                    </HStack>
                  ))}
                </div>
              )}
              {closedRequests.length > 0 && (
                <VStack gap={1}>
                  {closedRequests.map((r) => (
                    <HStack key={r.id} gap={2} vAlign="center" wrap="wrap">
                      <Text type="supporting">{docKindLabel(r.kind)}</Text>
                      <Badge label={REQ_STATUS[r.status].label} variant={REQ_STATUS[r.status].variant} />
                      <Text type="supporting">
                        {r.status === 'fulfilled' && r.fulfilled_at
                          ? `Fulfilled ${date(r.fulfilled_at)}`
                          : r.status === 'cancelled' && r.cancelled_at
                            ? `Cancelled ${date(r.cancelled_at)}`
                            : date(r.created_at)}
                      </Text>
                    </HStack>
                  ))}
                </VStack>
              )}
            </VStack>
          </Card>
        )}

        <Card>
          {documents.length === 0 ? (
            <Text type="supporting">
              No documents on file yet. Upload a W-9, W-8, certificate of insurance, or contract, or request one from this vendor.
            </Text>
          ) : (
            <div className="payvy-row-list">
              {documents.map((d) => {
                const st = d.status ?? 'submitted';
                const exp = expiryBadge(d);
                return (
                  <HStack key={d.id} gap={3} vAlign="start" hAlign="between" wrap="wrap">
                    <VStack gap={1}>
                      <HStack gap={2} vAlign="center" wrap="wrap">
                        <Link href={`/api/vendor-documents/${d.id}/file`} target="_blank" rel="noreferrer">
                          {d.filename}
                        </Link>
                        <Badge label={docKindLabel(d.kind)} variant="neutral" />
                        <Badge label={DOC_STATUS[st].label} variant={DOC_STATUS[st].variant} />
                        {exp && <Badge label={exp.label} variant={exp.variant} />}
                      </HStack>
                      <Text type="supporting">
                        Uploaded by {nameOf(d.uploaded_by)} on {date(d.uploaded_at)} ·{' '}
                        {Math.max(1, Math.round(d.size_bytes / 1024))} KB
                        {d.expires_on && st !== 'accepted' ? ` · Expires ${date(d.expires_on)}` : ''}
                        {d.accepted_by && d.accepted_at
                          ? ` · Accepted by ${nameOf(d.accepted_by)} on ${date(d.accepted_at)}`
                          : ''}
                      </Text>
                      {d.note && <Text type="supporting">{d.note}</Text>}
                      {st === 'rejected' && d.rejection_reason && (
                        <Text type="supporting">
                          Rejected by {d.rejected_by ? nameOf(d.rejected_by) : 'a person'}: {d.rejection_reason}
                        </Text>
                      )}
                    </VStack>
                    {!readOnly && (
                      <HStack gap={2} vAlign="center" wrap="wrap">
                        {st === 'submitted' && (
                          <>
                            <Allowed command="vendor.accept_document">
                              <Button
                                label="Accept"
                                aria-label={`Accept ${d.filename}`}
                                variant="primary"
                                size="sm"
                                isDisabled={busy}
                                onClick={() => setAccepting(d)}
                              />
                            </Allowed>
                            <Allowed command="vendor.reject_document">
                              <Button
                                label="Reject"
                                aria-label={`Reject ${d.filename}`}
                                variant="ghost"
                                size="sm"
                                isDisabled={busy}
                                onClick={() => setRejecting(d)}
                              />
                            </Allowed>
                          </>
                        )}
                        <Allowed command="vendor.remove_document">
                          <Button
                            label="Remove"
                            aria-label={`Remove ${d.filename}`}
                            variant="ghost"
                            size="sm"
                            isDisabled={busy}
                            clickAction={() =>
                              act(async () => {
                                await run('vendor.remove_document', { vendor_document_id: d.id });
                                toast({ body: `${d.filename} removed` });
                              })
                            }
                          />
                        </Allowed>
                      </HStack>
                    )}
                  </HStack>
                );
              })}
            </div>
          )}
        </Card>
      </VStack>

      {uploadOpen && (
        <UploadDocumentDialog
          vendorId={vendorId}
          vendorName={vendorName}
          onClose={() => setUploadOpen(false)}
          onUploaded={async (kind) => {
            setUploadOpen(false);
            toast({ body: `${docKindLabel(kind)} uploaded for review` });
            if (onChanged) await onChanged();
          }}
        />
      )}

      {accepting && (
        <AcceptDocumentDialog
          doc={accepting}
          onClose={() => setAccepting(null)}
          onAccepted={async () => {
            setAccepting(null);
            toast({ body: `${docKindLabel(accepting.kind)} accepted` });
            if (onChanged) await onChanged();
          }}
        />
      )}

      {rejecting && (
        <ReasonDialog
          title={`Reject ${rejecting.filename}?`}
          subtitle="A reason is required and kept on the vendor's record."
          actionLabel="Reject"
          isRequired
          onClose={() => setRejecting(null)}
          onSubmit={async (reason) => {
            await run('vendor.reject_document', {
              vendor_document_id: rejecting.id,
              reason,
            });
            setRejecting(null);
            toast({ body: `${rejecting.filename} rejected` });
            if (onChanged) await onChanged();
          }}
        />
      )}

      {requestOpen && (
        <RequestDocumentDialog
          vendorId={vendorId}
          vendorName={vendorName}
          openKinds={new Set(openRequests.map((r) => r.kind))}
          onClose={() => setRequestOpen(false)}
          onCreated={async (kind) => {
            setRequestOpen(false);
            toast({ body: `Requested ${docKindLabel(kind)} from ${vendorName}` });
            if (onChanged) await onChanged();
          }}
        />
      )}

      {tinOpen && (
        <TaxIdDialog
          vendorId={vendorId}
          vendorName={vendorName}
          existing={taxId ?? null}
          onClose={() => setTinOpen(false)}
          onSaved={async () => {
            setTinOpen(false);
            toast({ body: 'Taxpayer ID saved' });
            if (onChanged) await onChanged();
          }}
        />
      )}
    </section>
  );
}

function UploadDocumentDialog({
  vendorId,
  vendorName,
  onClose,
  onUploaded,
}: {
  vendorId: string;
  vendorName: string;
  onClose: () => void;
  onUploaded: (kind: DocKind) => Promise<void>;
}) {
  const officeAvailable = !!useSession().me.office_converter_available;
  const fileRef = useRef<HTMLInputElement>(null);
  const [kind, setKind] = useState<DocKind>('w9');
  const [expiresOn, setExpiresOn] = useState('');
  const [note, setNote] = useState('');
  const [file, setFile] = useState<File | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  async function submit() {
    if (!file) return;
    setBusy(true);
    setError(null);
    try {
      const { problems } = chosen([file], officeAvailable);
      if (problems.length) throw new Error(problems[0]);
      const uploaded = await run<{ id: string }>('document.upload', {
        vendor_document: true,
        filename: file.name,
        content_base64: await base64(file),
      });
      await run('vendor.file_document', {
        vendor_id: vendorId,
        document_id: uploaded.result.id,
        kind,
        ...(isoOrUndefined(expiresOn) ? { expires_on: expiresOn } : {}),
        ...(note.trim() ? { note: note.trim() } : {}),
      });
      await onUploaded(kind);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
      setBusy(false);
    }
  }

  const close = () => {
    if (!busy) onClose();
  };

  return (
    <Dialog isOpen onOpenChange={(o) => !o && close()} width={460} purpose="form">
      <DialogHeader
        title={`Upload document for ${vendorName}`}
        onOpenChange={(o) => !o && close()}
      />
      <VStack gap={4} padding={4}>
        <Selector
          label="Document kind"
          value={kind}
          onChange={(v) => setKind(v as DocKind)}
          isDisabled={busy}
          options={DOC_KINDS}
        />
        <DateInput
          label="Expires on"
          format="date"
          isOptional
          value={isoOrUndefined(expiresOn)}
          onChange={(v) => setExpiresOn(v ?? '')}
          isDisabled={busy}
        />
        <TextInput
          label="Note"
          isOptional
          value={note}
          onChange={setNote}
          placeholder="e.g. 2026 certificate or policy number"
          isDisabled={busy}
        />
        <VStack gap={2}>
          <HStack gap={2} vAlign="center" wrap="wrap">
            <Button
              label={file ? 'Change file' : 'Choose file'}
              variant="secondary"
              size="sm"
              isDisabled={busy}
              onClick={() => fileRef.current?.click()}
            />
            <Text type="supporting">
              {file ? `${file.name} (${Math.max(1, Math.round(file.size / 1024))} KB)` : 'No file selected'}
            </Text>
          </HStack>
          <input
            ref={fileRef}
            type="file"
            className="payvy-sr-only"
            accept={acceptFor(officeAvailable)}
            tabIndex={-1}
            aria-hidden="true"
            onChange={(e) => {
              const f = e.target.files?.[0] ?? null;
              e.target.value = '';
              setFile(f);
              setError(null);
            }}
          />
          <Text type="supporting">
            Uploaded files stay on the vendor and never enter the invoice inbox. A person must accept each document before it counts as active.
          </Text>
        </VStack>
        {error && <Banner status="error" title={error} />}
        <HStack gap={2} hAlign="end">
          <Button label="Cancel" variant="ghost" isDisabled={busy} onClick={close} />
          <Button
            label={busy ? 'Uploading…' : 'Upload document'}
            variant="primary"
            isDisabled={busy || !file}
            clickAction={submit}
          />
        </HStack>
      </VStack>
    </Dialog>
  );
}

function AcceptDocumentDialog({
  doc,
  onClose,
  onAccepted,
}: {
  doc: VendorDocument;
  onClose: () => void;
  onAccepted: () => Promise<void>;
}) {
  const [expiresOn, setExpiresOn] = useState(doc.expires_on ?? '');
  const [tinType, setTinType] = useState<'ein' | 'ssn'>('ein');
  const [tin, setTin] = useState('');
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  async function submit() {
    setBusy(true);
    setError(null);
    try {
      await run('vendor.accept_document', {
        vendor_document_id: doc.id,
        ...(isoOrUndefined(expiresOn) ? { expires_on: expiresOn } : {}),
        ...(doc.kind === 'w9' && tin.trim() ? { tin_type: tinType, tin: tin.trim() } : {}),
      });
      await onAccepted();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
      setBusy(false);
    }
  }

  const close = () => {
    if (!busy) onClose();
  };

  return (
    <Dialog isOpen onOpenChange={(o) => !o && close()} width={460} purpose="form">
      <DialogHeader
        title={`Accept ${docKindLabel(doc.kind)}`}
        subtitle={doc.filename}
        onOpenChange={(o) => !o && close()}
      />
      <VStack gap={4} padding={4}>
        <Text type="supporting">
          Accepting supersedes any previously accepted {docKindLabel(doc.kind)} on this vendor (history is kept) and fulfils matching open requests.
        </Text>
        <DateInput
          label="Expires on"
          format="date"
          isOptional
          value={isoOrUndefined(expiresOn)}
          onChange={(v) => setExpiresOn(v ?? '')}
          isDisabled={busy}
        />
        {doc.kind === 'w9' && (
          <VStack gap={3}>
            <Selector
              label="Taxpayer ID type"
              value={tinType}
              onChange={(v) => setTinType(v as 'ein' | 'ssn')}
              isDisabled={busy}
              options={[
                { value: 'ein', label: 'EIN (XX-XXXXXXX)' },
                { value: 'ssn', label: 'SSN (XXX-XX-XXXX)' },
              ]}
            />
            <TextInput
              label="Taxpayer ID"
              isOptional
              value={tin}
              onChange={setTin}
              placeholder={tinType === 'ein' ? '12-3456789' : '123-45-6789'}
              description="Stored encrypted; only the type and last four digits are shown."
              isDisabled={busy}
            />
          </VStack>
        )}
        {error && <Banner status="error" title={error} />}
        <HStack gap={2} hAlign="end">
          <Button label="Cancel" variant="ghost" isDisabled={busy} onClick={close} />
          <Button label="Accept document" variant="primary" isDisabled={busy} clickAction={submit} />
        </HStack>
      </VStack>
    </Dialog>
  );
}

function RequestDocumentDialog({
  vendorId,
  vendorName,
  openKinds,
  onClose,
  onCreated,
}: {
  vendorId: string;
  vendorName: string;
  openKinds: Set<DocKind>;
  onClose: () => void;
  onCreated: (kind: DocKind) => Promise<void>;
}) {
  const available = DOC_KINDS.filter((k) => !openKinds.has(k.value));
  const [kind, setKind] = useState<DocKind>(available[0]?.value ?? 'w9');
  const [dueOn, setDueOn] = useState('');
  const [note, setNote] = useState('');
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  async function submit() {
    setBusy(true);
    setError(null);
    try {
      await run('vendor.request_document', {
        vendor_id: vendorId,
        kind,
        ...(isoOrUndefined(dueOn) ? { due_on: dueOn } : {}),
        ...(note.trim() ? { note: note.trim() } : {}),
      });
      await onCreated(kind);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
      setBusy(false);
    }
  }

  const close = () => {
    if (!busy) onClose();
  };

  return (
    <Dialog isOpen onOpenChange={(o) => !o && close()} width={460} purpose="form">
      <DialogHeader
        title={`Request document from ${vendorName}`}
        onOpenChange={(o) => !o && close()}
      />
      <VStack gap={4} padding={4}>
        {available.length === 0 ? (
          <Text type="supporting">Every document kind already has an open request on this vendor.</Text>
        ) : (
          <>
            <Selector
              label="Document kind"
              value={kind}
              onChange={(v) => setKind(v as DocKind)}
              isDisabled={busy}
              options={available}
            />
            <DateInput
              label="Due date"
              format="date"
              isOptional
              value={isoOrUndefined(dueOn)}
              onChange={(v) => setDueOn(v ?? '')}
              isDisabled={busy}
            />
            <TextInput
              label="Note"
              isOptional
              value={note}
              onChange={setNote}
              placeholder="e.g. Updated certificate with $2M general liability"
              isDisabled={busy}
            />
            <Text type="supporting">
              Records the open request on this vendor. Email delivery and reminders arrive with the vendor portal.
            </Text>
          </>
        )}
        {error && <Banner status="error" title={error} />}
        <HStack gap={2} hAlign="end">
          <Button label="Cancel" variant="ghost" isDisabled={busy} onClick={close} />
          {available.length > 0 && (
            <Button label="Request document" variant="primary" isDisabled={busy} clickAction={submit} />
          )}
        </HStack>
      </VStack>
    </Dialog>
  );
}

function TaxIdDialog({
  vendorId,
  vendorName,
  existing,
  onClose,
  onSaved,
}: {
  vendorId: string;
  vendorName: string;
  existing: VendorTaxId | null;
  onClose: () => void;
  onSaved: () => Promise<void>;
}) {
  const [tinType, setTinType] = useState<'ein' | 'ssn'>(existing?.type ?? 'ein');
  const [tin, setTin] = useState('');
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  async function submit() {
    setBusy(true);
    setError(null);
    try {
      await run('vendor.set_tax_id', {
        vendor_id: vendorId,
        tin_type: tinType,
        tin: tin.trim(),
      });
      await onSaved();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
      setBusy(false);
    }
  }

  const close = () => {
    if (!busy) onClose();
  };

  return (
    <Dialog isOpen onOpenChange={(o) => !o && close()} width={460} purpose="form">
      <DialogHeader
        title={existing ? `Update taxpayer ID for ${vendorName}` : `Enter taxpayer ID for ${vendorName}`}
        subtitle={existing ? `Currently on file: ${maskTin(existing)}` : undefined}
        onOpenChange={(o) => !o && close()}
      />
      <VStack gap={4} padding={4}>
        <Selector
          label="Taxpayer ID type"
          value={tinType}
          onChange={(v) => setTinType(v as 'ein' | 'ssn')}
          isDisabled={busy}
          options={[
            { value: 'ein', label: 'EIN (XX-XXXXXXX)' },
            { value: 'ssn', label: 'SSN (XXX-XX-XXXX)' },
          ]}
        />
        <TextInput
          label="Taxpayer ID"
          isRequired
          value={tin}
          onChange={setTin}
          placeholder={tinType === 'ein' ? '12-3456789' : '123-45-6789'}
          description="9 digits. Sealed at rest; only the type and last four digits are shown."
          isDisabled={busy}
        />
        {error && <Banner status="error" title={error} />}
        <HStack gap={2} hAlign="end">
          <Button label="Cancel" variant="ghost" isDisabled={busy} onClick={close} />
          <Button
            label="Save taxpayer ID"
            variant="primary"
            isDisabled={busy || !tin.trim()}
            clickAction={submit}
          />
        </HStack>
      </VStack>
    </Dialog>
  );
}
