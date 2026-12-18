import { Allowed, useCan } from '../permissions';
// One vendor: Overview (bills, payments and account numbers), Payment (paid to, card on
// file, auto-pay limit), Purchase orders (when enabled), and Workflow.
import { useCallback, useEffect, useState } from 'react';
import { useLocation, useNavigate, useParams, useSearchParams } from 'react-router';
import { Button } from '@astryxdesign/core/Button';
import { Badge } from '@astryxdesign/core/Badge';
import { Banner } from '@astryxdesign/core/Banner';
import { BreadcrumbItem, Breadcrumbs } from '@astryxdesign/core/Breadcrumbs';
import { Card } from '@astryxdesign/core/Card';
import { Heading } from '@astryxdesign/core/Heading';
import { HStack } from '@astryxdesign/core/HStack';
import { Link } from '@astryxdesign/core/Link';
import { MetadataList, MetadataListItem } from '@astryxdesign/core/MetadataList';
import { Selector } from '@astryxdesign/core/Selector';
import { Spinner } from '@astryxdesign/core/Spinner';
import { Tab, TabList } from '@astryxdesign/core/TabList';
import { Text } from '@astryxdesign/core/Text';
import { TextInput } from '@astryxdesign/core/TextInput';
import { useToast } from '@astryxdesign/core/Toast';
import { VStack } from '@astryxdesign/core/VStack';
import { run } from '../api/client';
import { Page } from '../Page';
import { useSession } from '../session';
import { ReasonDialog } from '../inbox/ReasonDialog';
import { PayeeInvites, type PayeeInvite } from './PayeeInvites';
import { RampPayee } from './RampPayee';
import { VendorDialog } from './VendorDialog';
import { VendorAutoPayLimit } from './AutoPaySettings';
import { VendorPoSettings, type FieldExample } from './VendorPoSettings';
import { VendorRules, type VendorPageRule } from './VendorRules';
import { VendorCardOnFile, type CardCharge, type CardOnFile } from './VendorCardOnFile';
import { VendorRemittance } from './VendorRemittance';
import { VendorCredits } from '../credits/VendorCredits';
import { VendorContacts } from './VendorContacts';
import { VendorDocuments } from './VendorDocuments';
import { OpenDisputes } from '../bills/OpenDisputes';
import type { Listed } from '../bills/BillsTable';
import { VendorActivity } from '../bills/VendorActivity';
import { METHOD } from '../inbox/types';
import { date } from '../money';
import { describeStep, type Current } from '../workflow';
import { Builder, loadPeople } from '../workflows/Builder';
import type { PersonOption } from '../workflows/StepEditor';
import {
  LIFECYCLE,
  type RequestSummary,
  type VendorDocument,
  type VendorDocumentExpiry,
  type VendorDocumentRequest,
  type VendorTaxId,
} from '../requests/model';
import {
  CustomDetailsCard,
  type CustomFieldDef,
  type ProjectedCustomField,
} from '../customFields/CustomFields';

import { VendorSites } from './Sites';
import { ChangeNoticeCheckbox } from '../inbox/ChangeNotice';
type VendorTab = 'contacts' | 'sites' | 'overview' | 'payment' | 'purchase-orders' | 'rules' | 'workflow';

interface VendorMarker {
  id: string;
  vendor_id: string;
  quote: string;
  key: string;
  document_id: string;
  page: number | null;
  source: 'person_selected' | 'printed_name';
  created_by: string;
  created_at: string;
}

interface VendorDetail {
  vendor: { id: string; name: string; email: string | null; terms_days: number | null; remittance_email: string | null; remittance_mode: 'follow' | 'always' | 'never'; owner_actor?: string | null; groups?: string[] };
  groups?: string[];
  documents?: VendorDocument[];
  document_requests?: VendorDocumentRequest[];
  document_expiry?: VendorDocumentExpiry;
  tax_id?: VendorTaxId | null;
  requests?: RequestSummary[];
  accounts: { id: string; account_number: string; location: string | null }[];
  markers?: VendorMarker[];
  workflow: Current;
  auto_pay_limit: Parameters<typeof VendorAutoPayLimit>[0]['limit'];
  payee_invites: PayeeInvite[];
  card: CardOnFile | null;
  cards: CardOnFile[];
  card_charges: CardCharge[];
  pending_card_issue?: string | null;
  pending_card_issue_bank?: { connection_id: string; provider: string; provider_name: string } | null;
  field_examples?: FieldExample[];
  page_rules?: VendorPageRule[];
  custom?: Record<string, unknown>;
  custom_fields?: ProjectedCustomField[];
  missing_required_custom?: { key: string; label: string }[];
  /** The live paying banks, with this vendor's accepted payee at each (#242). */
  banks?: VendorBank[];
  preferred_connection_id?: string | null;
  payees: {
    id: string;
    connection_id: string;
    recipient_name: string;
    is_current_connection: boolean;
    method: string;
    destination: string;
    status: string;
    proposed_by: string;
    origin: string;
    can_accept?: boolean;
    sole_approver?: boolean;
    change_notice_to?: string[];
    accept_refusal?: string;
    decided_by: string | null;
    created_at: string;
  }[];
}

interface VendorBank {
  connection_id: string;
  provider?: string;
  provider_name: string;
  account_name: string;
  is_default: boolean;
  is_preferred: boolean;
  can_pay: boolean;
  can_cards?: boolean;
  payee: { recipient_name: string; method: string; destination: string; decided_by: string | null } | null;
}

/** The vendor's preferred paying bank: release pays through it when the vendor
 *  has a payee there, and auto-pay uses it, else the company's default. */
function PreferredBank({ vendorId, banks, preferred, onChanged }: {
  vendorId: string;
  banks: VendorBank[];
  preferred: string | null;
  onChanged: () => Promise<void>;
}) {
  const toast = useToast();
  const [busy, setBusy] = useState(false);
  const payable = banks.filter((b) => b.can_pay);
  if (payable.length < 2) return null;
  return (
    <Allowed command="vendor.set_preferred_bank">
      <Selector
        label="Preferred bank"
        value={preferred ?? ''}
        isDisabled={busy}
        onChange={async (v) => {
          setBusy(true);
          try {
            await run('vendor.set_preferred_bank', { vendor_id: vendorId, connection_id: v || null });
            await onChanged();
          } catch (e) {
            toast({ body: e instanceof Error ? e.message : String(e), type: 'error' });
          } finally {
            setBusy(false);
          }
        }}
        options={[
          { value: '', label: "The company's default bank" },
          ...payable.map((b) => ({ value: b.connection_id, label: `${b.provider_name} · ${b.account_name}` })),
        ]}
      />
    </Allowed>
  );
}

/** Company-wide roles see everything about a vendor; a Vendor owner alone
 *  sees what's theirs to see of the vendors they own. */
export function VendorPage() {
  const can = useCan();
  return can('bill.list') ? <CompanyVendorPage /> : <OwnedVendorPage />;
}

function CompanyVendorPage() {
  const can = useCan();
  const { me } = useSession();
  const { id = '' } = useParams();
  const { hash } = useLocation();
  const [params] = useSearchParams();
  const navigate = useNavigate();
  const [detail, setDetail] = useState<VendorDetail | null>(null);
  const [customDefs, setCustomDefs] = useState<CustomFieldDef[]>([]);
  const [people, setPeople] = useState<PersonOption[] | null>(null);
  const [bills, setBills] = useState<Listed[] | null>(null);
  const [poEnabled, setPoEnabled] = useState(Boolean(me.features?.purchase_orders));
  const [error, setError] = useState<string | null>(null);
  const [editingWorkflow, setEditingWorkflow] = useState(hash === '#workflow');
  const [editing, setEditing] = useState(false);
  const [accountNumber, setAccountNumber] = useState('');
  const [location, setLocation] = useState('');
  const [accountError, setAccountError] = useState<string | null>(null);
  const [accountBusy, setAccountBusy] = useState(false);
  const [availableGroups, setAvailableGroups] = useState<{ id: string; name: string; description: string | null }[]>([]);
  const [selectedGroup, setSelectedGroup] = useState('');
  const [groupBusy, setGroupBusy] = useState(false);
  const [groupError, setGroupError] = useState<string | null>(null);
  const [decliningPayee, setDecliningPayee] = useState<VendorDetail['payees'][number] | null>(null);
  const [retiringMarker, setRetiringMarker] = useState<VendorMarker | null>(null);
  const [noNotice, setNoNotice] = useState<Set<string>>(() => new Set());
  const toast = useToast();

  const loadVendor = useCallback(async () => {
    const r = await run<VendorDetail>('vendor.get', { vendor_id: id });
    setDetail(r.result);
  }, [id]);

  useEffect(() => {
    setDetail(null);
    setBills(null);
    Promise.all([
      loadVendor(),
      loadPeople().then(setPeople),
      run<{ bills: Listed[] }>('bill.list', { vendor_id: id, limit: 100 }).then((r) => setBills(r.result.bills)),
      run<{ custom_fields: CustomFieldDef[] }>('custom_field.list', { include_retired: true, applies_to: 'vendor' })
        .then((r) => setCustomDefs(r.result.custom_fields))
        .catch(() => {}),
      run<{ groups: { id: string; name: string; description: string | null }[] }>('vendor_group.list', {})
        .then((r) => setAvailableGroups(r.result.groups))
        .catch(() => {}),
      run<{ enabled: boolean }>('po.settings', {})
        .then((r) => setPoEnabled(r.result.enabled))
        .catch(() => setPoEnabled(Boolean(me.features?.purchase_orders))),
    ]).catch((e) => setError(e instanceof Error ? e.message : String(e)));
  }, [id, loadVendor, me.features?.purchase_orders]);

  // A bank may have been replaced in another tab while this vendor stayed open.
  useEffect(() => {
    const refresh = () => { loadVendor().catch(e => setError(e instanceof Error ? e.message : String(e))); };
    window.addEventListener('focus', refresh);
    return () => window.removeEventListener('focus', refresh);
  }, [loadVendor]);

  // Links to a vendor's workflow (/vendors/:id#workflow) open the Workflow tab with the editor ready.
  useEffect(() => {
    if (hash === '#workflow') setEditingWorkflow(true);
  }, [hash]);

  const rawTab = params.get('tab');
  const tab: VendorTab =
    rawTab === 'contacts' && can('vendor.contacts') ? 'contacts' : rawTab === 'sites' ? 'sites' : rawTab === 'payment'
      ? 'payment'
      : rawTab === 'purchase-orders' && poEnabled
        ? 'purchase-orders'
        : rawTab === 'rules'
          ? 'rules'
          : rawTab === 'workflow'
            ? 'workflow'
            : rawTab === 'overview'
              ? 'overview'
              : hash === '#workflow'
                ? 'workflow'
                : hash === '#auto-pay'
                  ? 'payment'
                  : hash === '#rules'
                    ? 'rules'
                    : hash === '#purchase-orders' && poEnabled
                      ? 'purchase-orders'
                      : 'overview';

  function selectTab(next: string) {
    const url = next === 'overview' ? `/vendors/${id}` : `/vendors/${id}?tab=${next}`;
    navigate(url, { replace: true });
  }

  if (error)
    return (
      <Page title="Vendor">
        <Banner status="error" title="Couldn't load this vendor" description={error} />
      </Page>
    );
  if (!detail || !people)
    return (
      <Page title="">
        <Spinner label="Loading" />
      </Page>
    );
  const { vendor } = detail;

  async function changeAccounts(change: () => Promise<unknown>) {
    setAccountBusy(true);
    setAccountError(null);
    try {
      await change();
      await loadVendor();
    } catch (e) {
      setAccountError(e instanceof Error ? e.message : String(e));
    } finally {
      setAccountBusy(false);
    }
  }
  // Accepted payees at live banks; one left on a disconnected bank no longer applies.
  const active = detail.payees.find((p) => p.status === 'active' && p.is_current_connection);
  const proposed = detail.payees.filter((p) => p.status === 'proposed');
  const stalePayee = !active && detail.payees.some((p) => p.status === 'active' && !p.is_current_connection);
  const banks = detail.banks ?? [];
  const severalBanks = banks.length > 1;
  const bankName = (connectionId: string) => {
    const b = banks.find((x) => x.connection_id === connectionId);
    return b ? `${b.provider_name} · ${b.account_name}` : null;
  };
  const paymentAttention = proposed.length + (stalePayee ? 1 : 0);
  const workflowAttention = detail.workflow.proposals.length;

  return (
    <Page
      title={vendor.name}
      actions={
        <HStack gap={2}>
          <Allowed command="vendor.portal_preview"><Button label="View vendor portal" variant="secondary" href={`/vendors/${vendor.id}/portal`} /></Allowed>
          <Allowed command="vendor.update"><Button label="Edit vendor" variant="secondary" onClick={() => setEditing(true)} /></Allowed>
        </HStack>
      }
      above={
        <Breadcrumbs>
          <BreadcrumbItem href="/vendors">Vendors</BreadcrumbItem>
          <BreadcrumbItem isCurrent>{vendor.name}</BreadcrumbItem>
        </Breadcrumbs>
      }
      description={
        <>
          {vendor.email ? `${vendor.email} · ` : ''}
          {vendor.owner_actor ? `Owner: ${people.find(p => p.value === vendor.owner_actor)?.label ?? vendor.owner_actor} · ` : ''}
          {vendor.terms_days == null
            ? 'No payment terms: a bill is due when its invoice says'
            : `Net ${vendor.terms_days}: a bill is due ${vendor.terms_days} days after its invoice date`}
        </>
      }
    >
      {stalePayee && (
        <Banner
          status="warning"
          title="This payee belongs to a previous bank connection"
          description="Choose and propose a payee for the current bank. A person must accept the new mapping before it can be used."
        />
      )}

      <TabList value={tab} onChange={selectTab} hasDivider role="tablist">
        <Tab value="overview" label="Overview" panelId="vendor-overview" />
        <Tab
          value="payment"
          label="Payment"
          panelId="vendor-payment"
          endContent={paymentAttention > 0 ? <Badge label={String(paymentAttention)} variant="warning" /> : undefined}
        />
        {poEnabled && <Tab value="purchase-orders" label="Purchase orders" panelId="vendor-purchase-orders" />}
        <Tab value="sites" label="Sites" panelId="vendor-sites" />
        {can('vendor.contacts') && <Tab value="contacts" label="Contacts" panelId="vendor-contacts" />}
        <Tab value="rules" label="Rules" panelId="vendor-rules" />
        <Tab
          value="workflow"
          label="Workflow"
          panelId="vendor-workflow"
          endContent={workflowAttention > 0 ? <Badge label={String(workflowAttention)} variant="warning" /> : undefined}
        />
      </TabList>

      {tab === 'overview' && (
        <div role="tabpanel" id="vendor-overview">
          <VStack gap={6}>
            <VStack gap={3}>
              <Heading level={2}>Bills and payments</Heading>
              <VendorActivity vendorId={id} bills={bills} onReloadBills={async () => {
                const r = await run<{ bills: Listed[] }>('bill.list', { vendor_id: id, limit: 100 });
                setBills(r.result.bills);
              }} />
            </VStack>

            <Allowed command="credit.list"><VendorCredits key={vendor.id} vendor={vendor} bills={bills}
              onChanged={() => { run<{ bills: Listed[] }>('bill.list', { vendor_id: id, limit: 100 })
                .then(r => setBills(r.result.bills)).catch(e => setError(e.message)); }} /></Allowed>
            <OpenDisputes vendorId={id} bills={bills} />

            <div style={{ maxWidth: 560 }}>
              <CustomDetailsCard
                entity="vendor"
                fields={detail.custom_fields ?? []}
                defs={customDefs}
                canEdit={can('vendor.update')}
                onSave={async (custom) => {
                  await run('vendor.update', { vendor_id: vendor.id, custom });
                  toast({ body: 'Details saved' });
                  await loadVendor();
                }}
              />
            </div>

            <VStack gap={3} maxWidth={560}>
              <Heading level={2}>Groups</Heading>
              <Card>
                <VStack gap={3}>
                  {(detail.groups ?? []).length === 0 ? (
                    <Text type="supporting">
                      Not in any group. Workflow rules can match vendors by group (for example <code>&quot;subcontractor&quot; in vendor.groups</code>).
                    </Text>
                  ) : (
                    <HStack gap={2} wrap="wrap" vAlign="center">
                      {(detail.groups ?? []).map((g) => (
                        <HStack key={g} gap={1} vAlign="center">
                          <Badge label={g} variant="info" />
                          <Allowed command="vendor.group_remove">
                            <Button
                              label="Remove"
                              aria-label={`Remove from group ${g}`}
                              variant="ghost"
                              size="sm"
                              isDisabled={groupBusy}
                              clickAction={async () => {
                                setGroupBusy(true);
                                setGroupError(null);
                                try {
                                  await run('vendor.group_remove', { vendor_id: vendor.id, group: g });
                                  toast({ body: `Removed from group "${g}"` });
                                  await loadVendor();
                                } catch (e) {
                                  setGroupError(e instanceof Error ? e.message : String(e));
                                } finally {
                                  setGroupBusy(false);
                                }
                              }}
                            />
                          </Allowed>
                        </HStack>
                      ))}
                    </HStack>
                  )}
                  <Allowed command="vendor.group_add">
                    {availableGroups.filter((g) => !(detail.groups ?? []).includes(g.name)).length > 0 ? (
                      <HStack gap={2} wrap="wrap" vAlign="end">
                        <Selector
                          label="Add to group"
                          value={selectedGroup}
                          onChange={setSelectedGroup}
                          isDisabled={groupBusy}
                          options={[
                            { value: '', label: 'Choose a group…' },
                            ...availableGroups
                              .filter((g) => !(detail.groups ?? []).includes(g.name))
                              .map((g) => ({ value: g.name, label: g.name })),
                          ]}
                        />
                        <Button
                          label="Add to group"
                          variant="secondary"
                          isDisabled={groupBusy || !selectedGroup}
                          clickAction={async () => {
                            if (!selectedGroup) return;
                            setGroupBusy(true);
                            setGroupError(null);
                            try {
                              await run('vendor.group_add', { vendor_id: vendor.id, group: selectedGroup });
                              toast({ body: `Added to group "${selectedGroup}"` });
                              setSelectedGroup('');
                              await loadVendor();
                            } catch (e) {
                              setGroupError(e instanceof Error ? e.message : String(e));
                            } finally {
                              setGroupBusy(false);
                            }
                          }}
                        />
                      </HStack>
                    ) : (
                      <Text type="supporting">
                        {availableGroups.length === 0 ? (
                          <>No vendor groups defined yet. An Admin can define groups in <Link href="/settings/workflows?tab=groups">Settings › Workflows › Vendor groups</Link>.</>
                        ) : (
                          'This vendor belongs to every live group.'
                        )}
                      </Text>
                    )}
                  </Allowed>
                  {groupError && <Banner status="error" title={groupError} />}
                </VStack>
              </Card>
            </VStack>

            <VStack gap={3} maxWidth={560}>
              <Heading level={2}>Account numbers</Heading>
              <Card>
                <VStack gap={3}>
                  {detail.accounts.length === 0 ? (
                    <Text type="supporting">None yet. Invoices that print one help match bills to this vendor.</Text>
                  ) : (
                    <MetadataList>
                      {detail.accounts.map((a) => (
                        <MetadataListItem key={a.id} label={a.account_number}>
                          <HStack gap={2} vAlign="center" hAlign="between">
                            <Text>{a.location ?? '—'}</Text>
                            <Allowed command="vendor.remove_account"><Button
                              label="Remove"
                              aria-label={`Remove account number ${a.account_number}`}
                              variant="ghost"
                              size="sm"
                              isDisabled={accountBusy}
                              clickAction={() =>
                                changeAccounts(() => run('vendor.remove_account', { vendor_id: vendor.id, account_id: a.id }))
                              }
                            /></Allowed>
                          </HStack>
                        </MetadataListItem>
                      ))}
                    </MetadataList>
                  )}
                  <HStack gap={2} wrap="wrap" vAlign="end">
                    <TextInput label="Account number" value={accountNumber} onChange={setAccountNumber} isDisabled={accountBusy} />
                    <TextInput label="Location" value={location} onChange={setLocation} placeholder="Optional, e.g. a job site" isDisabled={accountBusy} />
                    <Allowed command="vendor.add_account"><Button
                      label="Add"
                      variant="secondary"
                      isDisabled={accountBusy || !accountNumber.trim()}
                      clickAction={() =>
                        changeAccounts(async () => {
                          await run('vendor.add_account', {
                            vendor_id: vendor.id,
                            account_number: accountNumber.trim(),
                            ...(location.trim() ? { location: location.trim() } : {}),
                          });
                          setAccountNumber('');
                          setLocation('');
                        })
                      }
                    /></Allowed>
                  </HStack>
                  {accountError && <Banner status="error" title={accountError} />}
                </VStack>
              </Card>
            </VStack>
            <VStack gap={3} maxWidth={560}>
              <Heading level={2}>Invoice markers</Heading>
              <Card>
                <VStack gap={3}>
                  {(detail.markers ?? []).length === 0 ? (
                    <Text type="supporting">
                      None yet. Select identifying text during invoice review (or remember an unmatched printed name) to teach Payvy how to recognise this vendor&apos;s invoices.
                    </Text>
                  ) : (
                    <VStack gap={3}>
                      {(detail.markers ?? []).map((m) => (
                        <HStack key={m.id} gap={2} hAlign="between" vAlign="center" wrap="wrap">
                          <VStack gap={0}>
                            <HStack gap={2} vAlign="center" wrap="wrap">
                              <Text weight="semibold">“{m.quote}”</Text>
                              <Badge
                                label={m.source === 'printed_name' ? 'Printed name' : 'Selected from invoice'}
                                variant="neutral"
                              />
                            </HStack>
                            <Text type="supporting">
                              Added by {people.find((p) => p.value === m.created_by)?.label ?? m.created_by} on {date(m.created_at)}
                              {m.page != null ? ` · Page ${m.page}` : ''}
                            </Text>
                          </VStack>
                          <Allowed command="vendor.marker_retire">
                            <Button
                              label="Retire"
                              aria-label={`Retire marker ${m.quote}`}
                              variant="ghost"
                              size="sm"
                              onClick={() => setRetiringMarker(m)}
                            />
                          </Allowed>
                        </HStack>
                      ))}
                    </VStack>
                  )}
                </VStack>
              </Card>
            </VStack>
            <VendorDocuments
              vendorId={vendor.id}
              vendorName={vendor.name}
              documents={detail.documents ?? []}
              documentRequests={detail.document_requests ?? []}
              taxId={detail.tax_id ?? null}
              people={people}
              onChanged={loadVendor}
            />
            <VendorRequests requests={detail.requests ?? []} />
          </VStack>
        </div>
      )}

      {tab === 'payment' && (
        <div role="tabpanel" id="vendor-payment">
          <VStack gap={6}>
            {params.get('invite') === '1' && !active && (
              <Banner status="info" title={`Ask ${vendor.name} for their bank details`}
                description={`Send ${vendor.email ?? 'the vendor'} an invite below to enter their own bank details, or link a recipient you already have in your bank. Payvy never asks for account numbers in a request.`} />
            )}
            <div className="payvy-vendor-payment">
              <VStack gap={3}>
                <Heading level={2}>Paid to</Heading>
                <Card>
                  <VStack gap={3}>
                    {severalBanks ? (
                      <VStack gap={3}>
                        {banks.map((b) => (
                          <VStack key={b.connection_id} gap={1}>
                            <HStack gap={2} vAlign="center" wrap="wrap">
                              <Text weight="semibold">{b.provider_name} · {b.account_name}</Text>
                              {b.is_default && <Badge label="Default" variant="success" />}
                              {b.is_preferred && <Badge label="Preferred" variant="info" />}
                            </HStack>
                            {b.payee ? (
                              <MetadataList>
                                <MetadataListItem label="Recipient">{b.payee.recipient_name}</MetadataListItem>
                                <MetadataListItem label="How">
                                  {METHOD[b.payee.method] ?? b.payee.method} · {b.payee.destination}
                                </MetadataListItem>
                                <MetadataListItem label="Accepted by">{b.payee.decided_by ?? '—'}</MetadataListItem>
                              </MetadataList>
                            ) : (
                              <Text type="supporting">No payee at this bank.</Text>
                            )}
                          </VStack>
                        ))}
                        <PreferredBank
                          vendorId={vendor.id}
                          banks={banks}
                          preferred={detail.preferred_connection_id ?? null}
                          onChanged={loadVendor}
                        />
                      </VStack>
                    ) : active ? (
                      <MetadataList>
                        <MetadataListItem label="Recipient">{active.recipient_name}</MetadataListItem>
                        <MetadataListItem label="How">
                          {METHOD[active.method] ?? active.method} · {active.destination}
                        </MetadataListItem>
                        <MetadataListItem label="Accepted by">{active.decided_by ?? '—'}</MetadataListItem>
                      </MetadataList>
                    ) : (
                      <Text type="supporting">
                        Not set. An AP clerk can propose a mapping; a payment releaser accepts it in Waiting on you.
                      </Text>
                    )}
                    <RampPayee key={`ramp:${vendor.id}`} vendorId={vendor.id} vendorName={vendor.name} onChanged={loadVendor} />
                    <PayeeInvites key={vendor.id} vendor={vendor} invites={detail.payee_invites} payees={detail.payees} onChanged={loadVendor} />
                    {proposed.map((p) => (
                      <VStack key={p.id} gap={2}>
                        <HStack gap={2} vAlign="center" wrap="wrap">
                          <Badge variant="warning" label={p.is_current_connection ? 'Change proposed' : 'Previous connection'} />
                          {severalBanks && p.is_current_connection && <Badge variant="info" label={bankName(p.connection_id) ?? 'Bank'} />}
                          <Text>
                            {p.recipient_name} · {METHOD[p.method] ?? p.method} · {p.destination}, by{' '}
                            {people?.find((x) => x.value === p.origin)?.label ?? p.origin} on {date(p.created_at)}.
                          </Text>
                        </HStack>
                        {p.can_accept && p.sole_approver && (
                          <Banner
                            status="warning"
                            title="You proposed this payee and nobody else in the company can accept it. Confirm the details with the vendor by phone before accepting."
                          />
                        )}
                        {!p.can_accept && p.accept_refusal && (
                          <Text type="supporting">{p.accept_refusal}</Text>
                        )}
                        {p.can_accept && p.is_current_connection && (
                          <ChangeNoticeCheckbox
                            to={p.change_notice_to}
                            value={!noNotice.has(p.id)}
                            onChange={(on) =>
                              setNoNotice((s) => {
                                const next = new Set(s);
                                if (on) next.delete(p.id);
                                else next.add(p.id);
                                return next;
                              })
                            }
                          />
                        )}
                        <HStack gap={2} vAlign="center" wrap="wrap">
                          {p.can_accept && (
                            <Button
                              label="Accept"
                              variant="primary"
                              size="sm"
                              isDisabled={!p.is_current_connection}
                              clickAction={async () => {
                                try {
                                  await run('vendor.accept_payee', { proposal_id: p.id, notify_vendor: !noNotice.has(p.id) });
                                  toast({ body: `${vendor.name} will be paid to ${p.recipient_name} ${p.destination}` });
                                  await loadVendor();
                                } catch (e) {
                                  toast({ body: e instanceof Error ? e.message : String(e), type: 'error' });
                                  throw e;
                                }
                              }}
                            />
                          )}
                          <Allowed command="vendor.decline_payee">
                            <Button
                              label="Decline"
                              variant="ghost"
                              size="sm"
                              onClick={() => setDecliningPayee(p)}
                            />
                          </Allowed>
                          <Link href="/">Review in Waiting on you</Link>
                        </HStack>
                      </VStack>
                    ))}
                  </VStack>
                </Card>
              </VStack>

              <VendorRemittance vendor={vendor} onChanged={loadVendor} />
              <div className="payvy-vendor-payment-wide"><VStack gap={3}>
                <Heading level={2}>Card on file</Heading>
                <Card>
                  <VendorCardOnFile
                    vendorId={vendor.id}
                    vendorName={vendor.name}
                    cardBanks={(detail.banks ?? [])
                      .filter((b) => b.can_cards)
                      .map((b) => ({
                        connection_id: b.connection_id,
                        provider: b.provider ?? 'mercury',
                        provider_name: b.provider_name,
                        account_name: b.account_name,
                      }))}
                    cardsOnFile={detail.cards ?? []}
                    pendingIssue={detail.pending_card_issue}
                    pendingIssueBank={detail.pending_card_issue_bank}
                    charges={detail.card_charges}
                    bills={bills}
                    onChanged={async () => {
                      await loadVendor();
                      const r = await run<{ bills: Listed[] }>('bill.list', { vendor_id: id, limit: 100 });
                      setBills(r.result.bills);
                    }}
                  />
                </Card>
              </VStack></div>
              <div className="payvy-vendor-payment-wide"><VendorAutoPayLimit vendorId={vendor.id} limit={detail.auto_pay_limit} onSaved={() => void loadVendor()} /></div>
            </div>
          </VStack>
        </div>
      )}

      {tab === 'purchase-orders' && poEnabled && (
        <div role="tabpanel" id="vendor-purchase-orders">
          <VendorPoSettings vendorId={vendor.id} examples={detail.field_examples ?? []} onExamplesChanged={loadVendor} />
        </div>
      )}

      {tab === 'contacts' && <div role="tabpanel" id="vendor-contacts"><VendorContacts key={vendor.id} vendorId={vendor.id} /></div>}
      {tab === 'sites' && <div role="tabpanel" id="vendor-sites"><VendorSites key={vendor.id} vendorId={vendor.id} /></div>}
      {tab === 'rules' && (
        <div role="tabpanel" id="vendor-rules">
          <VendorRules
            vendorId={vendor.id}
            rules={detail.page_rules ?? []}
            people={people}
            onChanged={loadVendor}
          />
        </div>
      )}

      {tab === 'workflow' && (
        <div role="tabpanel" id="vendor-workflow">
          <section id="workflow">
            <div className="payvy-section-heading">
              <span className="payvy-muted">{detail.workflow.source === 'vendor' ? 'For this vendor' : 'Company default'}</span>
              <Allowed command="workflow.propose"><Button label={editingWorkflow ? 'Close editor' : 'Edit workflow'} variant="secondary" size="sm"
                onClick={() => setEditingWorkflow(v => !v)} aria-expanded={editingWorkflow} /></Allowed>
            </div>
            {editingWorkflow ? <Builder vendor={{ id: vendor.id, name: vendor.name }} current={detail.workflow}
              people={people} onSaved={loadVendor} /> : <div className="payvy-workflow-summary">
              {detail.workflow.workflow.steps.map((step, index) => <div key={step.id}>
                <span className="payvy-step-number">{index + 1}</span>
                <span>{describeStep(step, actor => people.find(p => p.value === actor)?.label ?? actor)}</span>
              </div>)}
              {can('workflow.accept') && detail.workflow.proposals.length > 0 && <Button label={`Review ${detail.workflow.proposals.length} proposed changes`}
                variant="secondary" onClick={() => setEditingWorkflow(true)} />}
            </div>}
          </section>
        </div>
      )}

      {retiringMarker && (
        <ReasonDialog
          title={`Retire marker “${retiringMarker.quote}”`}
          subtitle="Future invoices printing this text will no longer match this vendor by it."
          actionLabel="Retire"
          isRequired
          onClose={() => setRetiringMarker(null)}
          onSubmit={async (reason) => {
            try {
              await run('vendor.marker_retire', { marker_id: retiringMarker.id, reason });
              toast({ body: 'Marker retired' });
              setRetiringMarker(null);
              await loadVendor();
            } catch (e) {
              toast({ body: e instanceof Error ? e.message : String(e), type: 'error' });
              throw e;
            }
          }}
        />
      )}

      {decliningPayee && (
        <ReasonDialog
          title={`Decline the change for ${vendor.name}?`}
          subtitle="Bills keep being paid where they are now."
          actionLabel="Decline"
          isRequired={false}
          onClose={() => setDecliningPayee(null)}
          onSubmit={async (reason) => {
            try {
              await run('vendor.decline_payee', {
                proposal_id: decliningPayee.id,
                ...(reason ? { reason } : {}),
              });
              toast({ body: 'Declined' });
              setDecliningPayee(null);
              await loadVendor();
            } catch (e) {
              toast({ body: e instanceof Error ? e.message : String(e), type: 'error' });
              throw e;
            }
          }}
        />
      )}

      {editing && (
        <VendorDialog
          vendor={{ ...vendor, custom: detail.custom }}
          onClose={() => setEditing(false)}
          onSaved={async () => {
            await loadVendor();
            setEditing(false);
          }}
        />
      )}
    </Page>
  );
}

/** Onboarding and existing-vendor requests linked to this vendor. */
function VendorRequests({ requests }: { requests: RequestSummary[] }) {
  if (!requests.length) return null;
  return (
    <VStack gap={3} maxWidth={560}>
      <Heading level={2}>Requests</Heading>
      <Card><VStack gap={2}>{requests.map(r => <HStack key={r.id} gap={2} vAlign="center">
        <Link href={`/requests/${r.id}`}>{r.workflow.name}</Link>
        <Badge label={LIFECYCLE[r.lifecycle].label} variant={LIFECYCLE[r.lifecycle].variant} />
        <Text type="supporting">{date(r.created_at)}</Text>
      </HStack>)}</VStack></Card>
    </VStack>
  );
}

interface OwnedDetail {
  vendor: { id: string; name: string; email: string | null; terms_days: number | null; owner_actor: string | null; payment_setup: 'ready' | 'invite_pending' | 'not_set' };
  documents: VendorDocument[];
  document_requests?: VendorDocumentRequest[];
  requests: RequestSummary[];
  custom?: Record<string, unknown>;
  custom_fields?: ProjectedCustomField[];
}

/** What a Vendor owner sees of a vendor they own: who it is, whether it can
 *  be paid, and its paperwork. No bills, banks or company figures. */
function OwnedVendorPage() {
  const { id = '' } = useParams();
  const [detail, setDetail] = useState<OwnedDetail | null>(null);
  const [error, setError] = useState<string | null>(null);
  useEffect(() => {
    run<OwnedDetail>('vendor.get', { vendor_id: id }).then(r => setDetail(r.result), e => setError(e.message));
  }, [id]);
  if (error) return <Page title="Vendor"><Banner status="error" title="Couldn't load this vendor" description={error} /></Page>;
  if (!detail) return <Page title=""><Spinner label="Loading" /></Page>;
  const v = detail.vendor;
  const setup = { ready: 'Ready to pay', invite_pending: 'Bank details invite sent', not_set: 'Not set up yet' }[v.payment_setup];
  return (
    <Page title={v.name}
      above={<Breadcrumbs><BreadcrumbItem href="/vendors">Vendors</BreadcrumbItem><BreadcrumbItem isCurrent>{v.name}</BreadcrumbItem></Breadcrumbs>}
      actions={
        <HStack gap={2}>
          <Allowed command="vendor.portal_preview"><Button label="View vendor portal" variant="secondary" href={`/vendors/${v.id}/portal`} /></Allowed>
          <Button label="New request" variant="secondary" href="/requests" />
        </HStack>
      }>
      <VStack gap={6}>
        <Card maxWidth={560}><MetadataList>
          <MetadataListItem label="Billing email">{v.email ?? '—'}</MetadataListItem>
          <MetadataListItem label="Terms">{v.terms_days == null ? '—' : `Net ${v.terms_days}`}</MetadataListItem>
          <MetadataListItem label="Payment details">{setup}</MetadataListItem>
        </MetadataList></Card>
        <div style={{ maxWidth: 560 }}>
          <CustomDetailsCard
            entity="vendor"
            fields={detail.custom_fields ?? []}
            defs={[]}
            canEdit={false}
          />
        </div>
        <Allowed command="credit.list"><VendorCredits key={v.id} vendor={v} /></Allowed>
        <VendorSites key={v.id} vendorId={v.id} />
        <VendorDocuments
          vendorId={v.id}
          vendorName={v.name}
          documents={detail.documents}
          documentRequests={detail.document_requests ?? []}
          readOnly
        />
        <VendorRequests requests={detail.requests} />
      </VStack>
    </Page>
  );
}
