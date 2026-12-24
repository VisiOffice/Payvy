import { Allowed, useAccessVersion } from '../permissions';
import { useCallback, useEffect, useState } from 'react';
import { Badge } from '@astryxdesign/core/Badge';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { Card } from '@astryxdesign/core/Card';
import { EmptyState } from '@astryxdesign/core/EmptyState';
import { Heading } from '@astryxdesign/core/Heading';
import { HStack } from '@astryxdesign/core/HStack';
import { Link } from '@astryxdesign/core/Link';
import { MetadataList, MetadataListItem } from '@astryxdesign/core/MetadataList';
import { SegmentedControl, SegmentedControlItem } from '@astryxdesign/core/SegmentedControl';
import { Spinner } from '@astryxdesign/core/Spinner';
import { Table, pixel, proportional, type TableColumn } from '@astryxdesign/core/Table';
import { Text } from '@astryxdesign/core/Text';
import { useToast } from '@astryxdesign/core/Toast';
import { VStack } from '@astryxdesign/core/VStack';
import { Page } from '../Page';
import { preview, run } from '../api/client';
import { ChangeNoticeCheckbox } from '../inbox/ChangeNotice';
import { ReasonDialog } from '../inbox/ReasonDialog';
import { ReleaseDialog } from '../inbox/ReleaseDialog';
import { METHOD, type Bill, type BillItem, type Inbox as InboxData, type PayeeChange, type WorkflowProposal } from '../inbox/types';
import { ProposalSummary, ProposalHeadline, type RequestProposalItem } from '../requests/ProposalSummary';
import { DueText } from '../Due';
import { findings } from '../sites/period';
import { date, money, moneyIn } from '../money';
import { describeStep, type Names } from '../workflow';
import { loadPeople } from '../workflows/Builder';
import { waitingOnOthers } from '../approval';
import { dollars, type RequestSummary } from '../requests/model';

type Open =
  | { kind: 'release'; bill: Bill }
  | { kind: 'reject'; bill: Bill }
  | { kind: 'decline_payee'; change: PayeeChange }
  | { kind: 'decline_workflow'; proposal: WorkflowProposal }
  | { kind: 'decline_request_workflow'; item: RequestProposalItem }
  | null;

export function Inbox() {
  const access = useAccessVersion();
  const [view, setView] = useState('all');
  const [data, setData] = useState<InboxData | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [open, setOpen] = useState<Open>(null);
  const [names, setNames] = useState<Names>(() => (a: string) => a);
  const toast = useToast();

  // Steps name people by name, not by actor id. Without the list, ids will do.
  useEffect(() => {
    loadPeople()
      .then((ps) => setNames(() => (a: string) => ps.find((p) => p.value === a)?.label ?? a))
      .catch(() => {});
  }, []);

  const load = useCallback(() => {
    run<InboxData>('inbox.get', {})
      .then((r) => {
        setData(r.result);
        setError(null);
      })
      .catch((e) => setError(e.message));
  }, []);
  useEffect(() => { setOpen(null); load(); }, [load, access]);

  /** Runs an action, says what happened, and reloads the inbox. */
  const act = useCallback(
    async (fn: () => Promise<unknown>, done: string) => {
      try {
        await fn();
        toast({ body: done });
        setOpen(null);
        load();
      } catch (e) {
        toast({ body: e instanceof Error ? e.message : String(e), type: 'error' });
        throw e;
      }
    },
    [toast, load],
  );

  const queue = (action: 'approve' | 'release' | 'look') => {
    if (!data) return null;
      const items = data.bills.filter(b => b.action === action);
      if (!items.length || (view !== 'all' && view !== action)) return null;
      return <section className="payvy-queue-section" key={action} aria-label={action === 'approve' ? 'Bills to approve' : action === 'release' ? 'Bills to pay' : 'Bills waiting on someone else'}>
        <div className="payvy-section-heading">
          <Heading level={2}>{action === 'approve' ? 'Needs approval' : action === 'release' ? 'Ready to pay' : 'Waiting on someone else'}</Heading>
          <span className="payvy-count">{items.length}</span>
          <span className="payvy-section-total">{money(items.reduce((s, i) => s + i.bill.amount_cents, 0))}</span>
        </div>
        <div className="payvy-table payvy-grid"><Table
          data={items.map(item => ({ id: item.bill.id, item }))}
          columns={billColumns(names, {
            approve: (item) => act(() => run('bill.approve', { bill_id: item.bill.id }), `Approved ${item.bill.vendor_name} ${item.bill.invoice_number}`),
            release: (item) => setOpen({ kind: 'release', bill: item.bill }),
            reject: (item) => setOpen({ kind: 'reject', bill: item.bill }),
          })}
          idKey="id"
          density="compact"
          dividers="grid"
        /></div>
      </section>;
  };

  return (
    <Page title="Waiting on you" eyebrow="Action center" description="A clear path from invoice to paid. Here’s what needs your attention.">
      {data && data.count > 0 && <>
        <div className="payvy-overview">
          <div><span className="payvy-stat-label">Needs approval</span><strong>{data.bills.filter(b => b.action === 'approve').length}<span>{data.bills.filter(b => b.action === 'approve').length === 1 ? 'bill' : 'bills'}</span></strong></div>
          <div><span className="payvy-stat-label">Ready to pay</span><strong>{money(data.bills.filter(b => b.action === 'release').reduce((s, b) => s + b.bill.amount_cents, 0))}</strong></div>
          <div><span className="payvy-stat-label">Changes to review</span><strong>{changes(data)}<span>{changes(data) === 1 ? 'item' : 'items'}</span></strong></div>
        </div>
        <div className="payvy-viewbar">
          <SegmentedControl label="Queue view" size="sm" value={view} onChange={setView}>
            <SegmentedControlItem value="all" label="Everything" />
            <SegmentedControlItem value="approve" label="Approvals" />
            <SegmentedControlItem value="release" label="Payments" />
            <SegmentedControlItem value="changes" label="Changes" />
          </SegmentedControl>
          <span className="payvy-muted">{data.count} to review</span>
        </div>
      </>}

      {error && <Banner status="error" title="Couldn't load your inbox" description={error} />}
      {!data && !error && <Spinner label="Loading" />}
      {data && data.count === 0 && (
        <EmptyState
          title="Nothing is waiting on you"
          description="Bills that need your approval or release, and payee or workflow changes, show up here."
        />
      )}

      {queue('approve')}
      {queue('release')}
      {data && (view === 'all' || view === 'release') && !!data.pay_by_notices?.length && (
        <VStack gap={3}>
          <Heading level={2}>Pay-by notices</Heading>
          {data.pay_by_notices.map((n) => (
            <Card key={n.bill_id}>
              <HStack gap={2} hAlign="between" vAlign="center" wrap="wrap">
                <VStack gap={1}>
                  <HStack gap={2} vAlign="center" wrap="wrap">
                    <Link href={`/bills/${n.bill_id}`}>
                      {n.vendor_name} · {n.invoice_number}
                    </Link>
                    <Badge label={n.overdue ? 'Past pay-by' : 'Due today'} variant="warning" />
                  </HStack>
                  <Text type="supporting">
                    Pay by {n.pay_by} (rule {n.rule}) — not yet released.
                  </Text>
                </VStack>
                <Text hasTabularNumbers weight="semibold">
                  {moneyIn(n.payable_cents, n.currency)}
                </Text>
              </HStack>
            </Card>
          ))}
        </VStack>
      )}
      {data && (view === 'all' || view === 'release') && !!data.uncharged_bills?.length && (
        <VStack gap={3}>
          <Heading level={2}>Waiting for a card charge</Heading>
          {data.uncharged_bills.map(b => <Card key={b.bill_id}>
            <Link href={`/bills/${b.bill_id}`}>{b.vendor_name} · {b.invoice_number}</Link>
            <Text type="supporting">Card ••{b.last_four} funded {date(b.funded_at)}</Text>
          </Card>)}
        </VStack>
      )}
      {data && (view === 'all' || view === 'release') && !!data.ledger_notices?.length && (
        <VStack gap={3}>
          <Heading level={2}>Ledger invoice collisions</Heading>
          {data.ledger_notices.map((n) => (
            <Card key={n.bill_id}>
              <HStack gap={2} hAlign="between" vAlign="center" wrap="wrap">
                <VStack gap={1}>
                  <HStack gap={2} vAlign="center" wrap="wrap">
                    <Link href={`/bills/${n.bill_id}`}>
                      {n.vendor_name} · {n.invoice_number}
                    </Link>
                    <Badge label="Duplicate invoice" variant="warning" />
                  </HStack>
                  <Text type="supporting">
                    {n.message} Open the bill to check whether it is already in {n.provider_name} or needs a different invoice number.
                  </Text>
                </VStack>
                <Text hasTabularNumbers weight="semibold">
                  {moneyIn(n.amount_cents, n.currency)}
                </Text>
              </HStack>
            </Card>
          ))}
        </VStack>
      )}
      {data && (view === 'all' || view === 'release') && !!data.bank_notices?.length && (
        <VStack gap={3}>
          <Heading level={2}>Check Airwallex</Heading>
          {data.bank_notices.map((n) => (
            <Card key={n.payment_id}>
              <VStack gap={2}>
                <HStack gap={2} hAlign="between" vAlign="center" wrap="wrap">
                  <HStack gap={2} vAlign="center" wrap="wrap">
                    <Link href={`/bills/${n.bill_id}`}>Invoice {n.invoice_number}</Link>
                    <Badge label={n.kind === 'airwallex_unfunded' ? "Can't fund" : 'No clear answer'} variant="warning" />
                  </HStack>
                  <Text hasTabularNumbers weight="semibold">{money(n.amount_cents)}</Text>
                </HStack>
                <Text type="supporting">{n.message}. Since {date(n.since)}.</Text>
              </VStack>
            </Card>
          ))}
        </VStack>
      )}
      {data && (view === 'all' || view === 'release') && (data.stale_nacha_batches?.length ?? 0) > 0 && (
        <VStack gap={3}>
          <HStack gap={3} vAlign="center" wrap="wrap">
            <Heading level={2}>NACHA batches awaiting confirmation</Heading>
            <Text type="supporting">
              {data.stale_nacha_batches!.length} exported {data.stale_nacha_batches!.length === 1 ? 'batch is' : 'batches are'} more than 5 days past effective date
            </Text>
          </HStack>
          {data.stale_nacha_batches!.map((b) => (
            <Card key={b.id}>
              <VStack gap={2}>
                <HStack gap={2} hAlign="between" vAlign="center" wrap="wrap">
                  <HStack gap={2} vAlign="center" wrap="wrap">
                    <Link href={`/nacha-batches/${b.id}`}>{b.filename}</Link>
                    <Badge label="Exported" variant="warning" />
                  </HStack>
                  <Text hasTabularNumbers weight="semibold">{money(b.total_cents)}</Text>
                </HStack>
                <Text type="supporting">
                  {b.bill_count} {b.bill_count === 1 ? 'bill' : 'bills'} · Effective {date(b.effective_date)} ·{' '}
                  {b.download_count === 0 ? 'Never downloaded' : `Downloaded ${b.download_count}×`}. Mark the batch paid once it settles, or cancel it if it was never uploaded.
                </Text>
                <HStack gap={2} hAlign="end">
                  <Button label="Open batch" variant="secondary" size="sm" href={`/nacha-batches/${b.id}`} />
                </HStack>
              </VStack>
            </Card>
          ))}
        </VStack>
      )}
      {data && data.count > 0 && ((view === 'approve' && !data.bills.some(b => b.action === 'approve'))
        || (view === 'release' && !data.bills.some(b => b.action === 'release') && !(data.stale_nacha_batches?.length) && !data.bank_notices?.length && !data.uncharged_bills?.length)
        || view === 'changes' && !changes(data) && data.payee_changes.length === 0) &&
        <EmptyState title="You’re all caught up here" description="Choose another view to continue reviewing." />}

      {data && (view === 'all' || view === 'changes') && !!data.directory_notices?.length && (
        <VStack gap={3}>
          <Heading level={2}>Organisation directory</Heading>
          {data.directory_notices.map((n) => (
            <Card key={`${n.kind}:${n.subject_key}`}>
              <HStack gap={2} hAlign="between" vAlign="center" wrap="wrap">
                <VStack gap={1}>
                  <HStack gap={2} vAlign="center" wrap="wrap">
                    <Text weight="semibold">
                      {n.kind === 'last_admin_removal_blocked'
                        ? 'Last Admin left the organisation'
                        : n.kind === 'seat_refused'
                          ? 'Paid seat needed'
                          : n.kind === 'seat_pending'
                            ? 'Paid seat pending'
                            : 'Directory check paused'}
                    </Text>
                    <Badge
                      label={
                        n.kind === 'last_admin_removal_blocked'
                          ? 'Last Admin'
                          : n.kind === 'seat_refused'
                            ? 'Seat needed'
                            : n.kind === 'seat_pending'
                              ? 'Seat pending'
                              : 'Safety guard'
                      }
                      variant="warning"
                    />
                  </HStack>
                  <Text type="supporting">
                    {n.message} First seen {date(n.first_seen_at)}.
                  </Text>
                </VStack>
                <Button
                  label={
                    n.kind === 'last_admin_removal_blocked' ||
                    n.kind === 'seat_refused' ||
                    n.kind === 'seat_pending'
                      ? 'Open People'
                      : 'Shared sign-in'
                  }
                  variant="secondary"
                  size="sm"
                  href={
                    n.kind === 'last_admin_removal_blocked' ||
                    n.kind === 'seat_refused' ||
                    n.kind === 'seat_pending'
                      ? '/settings/people'
                      : '/settings/shared-sign-in'
                  }
                />
              </HStack>
            </Card>
          ))}
        </VStack>
      )}
      {data && (view === 'all' || view === 'changes') && data.payee_changes.length > 0 && (
        <VStack gap={3}>
          <HStack gap={3} vAlign="center" wrap="wrap">
            <Heading level={2}>Where vendors are paid</Heading>
            <Text type="supporting">{data.payee_changes.length} proposed change{data.payee_changes.length === 1 ? '' : 's'}</Text>
          </HStack>
          {data.payee_changes.some((c) => c.proposal.can_accept !== false) && (
            <Banner
              status="warning"
              title="Check each change with the vendor before accepting it"
              description="Call them at a number you already have, not one from the email that asked for the change. Changed bank details are how most AP fraud happens."
            />
          )}
          {data.payee_changes.map((c) => (
            <PayeeCard
              key={c.proposal.id}
              change={c}
              names={names}
              onAccept={(notify) =>
                act(
                  () => run('vendor.accept_payee', { proposal_id: c.proposal.id, notify_vendor: notify }),
                  `${c.vendor_name} will be paid to ${c.proposal.recipient_name} ${c.proposal.destination}`,
                )
              }
              onDecline={() => setOpen({ kind: 'decline_payee', change: c })}
            />
          ))}
        </VStack>
      )}

      {data && (view === 'all' || view === 'changes') && !!data.portal_payment_details?.length && (
        <VStack gap={3}>
          <Heading level={2}>Bank details from the vendor portal</Heading>
          {data.portal_payment_details.map((d) => (
            <Card key={d.id}>
              <VStack gap={3}>
                <Text weight="semibold">{d.vendor_name}</Text>
                <MetadataList>
                  <MetadataListItem label="Details">{d.destination ?? 'Bank details'}</MetadataListItem>
                  <MetadataListItem label="Sent">{date(d.submitted_at)}</MetadataListItem>
                  {d.expires_at && <MetadataListItem label="Held until">{date(d.expires_at)}</MetadataListItem>}
                </MetadataList>
                {d.create_attempt ? (
                  <Banner status="error" title="Airwallex didn't answer clearly" description={d.next} />
                ) : (
                  <Banner status="warning" title="Nothing changes until a person accepts" description={`${d.next} Accepting creates the beneficiary in Airwallex from these details and makes it this vendor's payee.`} />
                )}
                <HStack gap={2} hAlign="end">
                  <Button label="Open vendor" variant="ghost" href={`/vendors/${d.vendor_id}`} />
                  {d.can_accept && (
                    <Allowed command="vendor.accept_portal_details">
                      <Button
                        label="Accept"
                        variant="primary"
                        clickAction={() =>
                          act(async () => {
                            const p = await preview('vendor.accept_portal_details', { details_id: d.id });
                            if (!p.confirm_token) throw new Error('Could not prepare this. Try again.');
                            await run('vendor.accept_portal_details', { details_id: d.id }, p.confirm_token);
                          }, `${d.vendor_name} will be paid to ${d.destination ?? 'these details'}`)
                        }
                      />
                    </Allowed>
                  )}
                  {d.can_decline && (
                    <Button
                      label="Decline"
                      variant="secondary"
                      clickAction={() =>
                        act(
                          () => run('vendor.decline_portal_details', { details_id: d.id }),
                          `Declined ${d.vendor_name}'s details. They were deleted.`,
                        )
                      }
                    />
                  )}
                </HStack>
              </VStack>
            </Card>
          ))}
        </VStack>
      )}

      {data && (view === 'all' || view === 'changes') && !!data.vendor_payee_changes?.length && (
        <VStack gap={3}>
          <Heading level={2}>Vendors who changed where they are paid</Heading>
          {data.vendor_payee_changes.map((n) => (
            <Card key={n.id}>
              <VStack gap={3}>
                <Text weight="semibold">{n.title}</Text>
                <MetadataList>
                  {n.bank && <MetadataListItem label="Bank">{n.bank}</MetadataListItem>}
                  <MetadataListItem label="Was">{n.previous_last_four ? `••${n.previous_last_four}` : 'No bank account'}</MetadataListItem>
                  <MetadataListItem label="Now">{n.new_last_four ? `••${n.new_last_four}` : 'Bank details'}</MetadataListItem>
                  <MetadataListItem label="Changed">{date(n.changed_at)} in the vendor portal</MetadataListItem>
                </MetadataList>
                <Text type="supporting">
                  It took effect at once; the vendor's other contacts were emailed. If the vendor didn't ask for this, call them at a number you already had on file.
                </Text>
                <HStack gap={2} hAlign="end">
                  <Button label="Open vendor" variant="ghost" href={`/vendors/${n.vendor_id}`} />
                  <Allowed command="vendor.acknowledge_payee_change">
                    <Button
                      label="Seen"
                      variant="secondary"
                      clickAction={() => act(() => run('vendor.acknowledge_payee_change', { notice_id: n.id }), 'Marked as seen')}
                    />
                  </Allowed>
                </HStack>
              </VStack>
            </Card>
          ))}
        </VStack>
      )}

      {data && (view === 'all' || view === 'changes') && data.workflow_proposals.length > 0 && (
        <VStack gap={3}>
          <Heading level={2}>Workflow changes</Heading>
          {data.workflow_proposals.map((w) => (
            <WorkflowCard
              key={w.proposal.id}
              proposal={w}
              names={names}
              onAccept={() =>
                act(
                  () => run('workflow.accept', { proposal_id: w.proposal.id }),
                  `New bills from ${w.vendor_name ?? 'every vendor without its own'} follow the new workflow`,
                )
              }
              onDecline={() => setOpen({ kind: 'decline_workflow', proposal: w })}
            />
          ))}
        </VStack>
      )}

      {data && (view === 'all' || view === 'changes') && (data.rule_proposals?.length ?? 0) > 0 && (
        <VStack gap={3}>
          <Heading level={2}>Workflow rule proposals</Heading>
          {data.rule_proposals!.map((rp) => {
            const defCount = rp.groups?.define.length ?? 0;
            const addCount = rp.groups?.add.reduce((sum, a) => sum + a.vendors.length, 0) ?? 0;
            const groupSummary =
              defCount > 0 || addCount > 0
                ? [
                    defCount > 0 ? `${defCount} ${defCount === 1 ? 'group' : 'groups'}` : null,
                    addCount > 0 ? `${addCount} ${addCount === 1 ? 'vendor addition' : 'vendor additions'}` : null,
                  ]
                    .filter(Boolean)
                    .join(', ')
                : null;
            return (
            <Card key={rp.id}>
              <HStack gap={2} hAlign="between" vAlign="center" wrap="wrap">
                <VStack gap={1}>
                  <Text weight="semibold">
                    {rp.rules.length} {rp.rules.length === 1 ? 'rule' : 'rules'}
                    {groupSummary ? ` + ${groupSummary}` : ''} proposed by {rp.proposed_by} on {date(rp.proposed_at)}
                  </Text>
                  {rp.reason && <Text type="supporting">{rp.reason}</Text>}
                </VStack>
                <Button label="Review replay & decide" variant="secondary" href="/settings/workflows?tab=rules" />
              </HStack>
            </Card>
            );
          })}
        </VStack>
      )}

      {data && (view === 'all' || view === 'changes') && (data.request_workflow_proposals?.length ?? 0) > 0 && (
        <VStack gap={3}>
          <Heading level={2}>Request workflow proposals</Heading>
          {data.request_workflow_proposals.map((item) => (
            <RequestProposalCard
              key={item.proposal.id}
              item={item}
              names={names}
              onAccept={() =>
                act(
                  () => run('request_workflow.accept', { proposal_id: item.proposal.id }),
                  item.current ? `Bills and requests now follow the new version of ${item.proposal.name}` : `${item.proposal.name} is now an active request workflow`,
                )
              }
              onDecline={() => setOpen({ kind: 'decline_request_workflow', item })}
            />
          ))}
        </VStack>
      )}

      {data && (view === 'all' || view === 'changes') && !!data.site_notices?.length && (
        <VStack gap={2}>
          <Heading level={2}>Site invoices</Heading>
          {data.site_notices.map(n => (
            <Card key={n.site_id + n.period.start}>
              <Link href={`/vendors/${n.vendor_id}/sites/${n.site_id}`}>{n.name}</Link>
              <Text>{date(n.period.start)} – {date(n.period.end)} · {findings(n.period)}</Text>
            </Card>
          ))}
        </VStack>
      )}
      {data && (view === 'all' || view === 'changes') && (data.funding_withdrawn?.length ?? 0) > 0 && (
        <VStack gap={3}>
          <Heading level={2}>Customer funding withdrawn</Heading>
          {data.funding_withdrawn!.map((n) => (
            <Card key={n.bill_id}>
              <VStack gap={2}>
                <HStack gap={2} vAlign="center" wrap="wrap">
                  <Text weight="semibold">{n.vendor_name} {n.invoice_number}</Text>
                  <Badge label="Released, not paid" variant="warning" />
                </HStack>
                <Text type="supporting">
                  Customer funding was withdrawn after this bill was released
                  {n.unfunded_pos.length > 0 ? ` (PO ${n.unfunded_pos.map((x) => x.po_number).join(', PO ')} is not funded)` : ''}
                  {n.reason ? `: ${n.reason}` : ''}. Nothing is reversed; no action is needed.
                </Text>
                <HStack gap={2} hAlign="end">
                  <Button label="Open bill" variant="ghost" href={`/bills/${n.bill_id}`} />
                </HStack>
              </VStack>
            </Card>
          ))}
        </VStack>
      )}

      {data && (view === 'all' || view === 'changes') && ((data.requests?.length ?? 0) + (data.requests_sent_back?.length ?? 0)) > 0 && (
        <VStack gap={3}>
          <Heading level={2}>Requests</Heading>
          {[...(data.requests_sent_back ?? []), ...(data.requests ?? [])].map(r => <RequestCard key={r.id} r={r} names={names} />)}
        </VStack>
      )}

      {/* Last: nothing here is waiting on this person. */}
      {queue('look')}

      {open?.kind === 'release' && (
        <ReleaseDialog
          bill={open.bill}
          onClose={() => setOpen(null)}
          onReleased={(message) => {
            toast({ body: message });
            setOpen(null);
            load();
          }}
        />
      )}
      {open?.kind === 'reject' && (
        <ReasonDialog
          title={`Reject ${open.bill.vendor_name} ${open.bill.invoice_number}?`}
          subtitle={`${money(open.bill.amount_cents)}. It won't be paid.`}
          actionLabel="Reject"
          isRequired
          onClose={() => setOpen(null)}
          onSubmit={(reason) =>
            act(() => run('bill.reject', { bill_id: open.bill.id, reason }), 'Rejected')
          }
        />
      )}
      {open?.kind === 'decline_payee' && (
        <ReasonDialog
          title={`Decline the change for ${open.change.vendor_name}?`}
          subtitle="Bills keep being paid where they are now."
          actionLabel="Decline"
          isRequired={false}
          onClose={() => setOpen(null)}
          onSubmit={(reason) =>
            act(
              () =>
                run('vendor.decline_payee', {
                  proposal_id: open.change.proposal.id,
                  ...(reason ? { reason } : {}),
                }),
              'Declined',
            )
          }
        />
      )}
      {open?.kind === 'decline_request_workflow' && (
        <ReasonDialog
          title={`Decline \u201c${open.item.proposal.name}\u201d?`}
          subtitle="Nothing changes; the current request workflow stays as it is."
          actionLabel="Decline"
          isRequired={false}
          onClose={() => setOpen(null)}
          onSubmit={(reason) =>
            act(
              () =>
                run('request_workflow.decline', {
                  proposal_id: open.item.proposal.id,
                  ...(reason ? { reason } : {}),
                }),
              'Declined',
            )
          }
        />
      )}
      {open?.kind === 'decline_workflow' && (
        <ReasonDialog
          title="Decline this workflow?"
          subtitle="Bills keep following the current one."
          actionLabel="Decline"
          isRequired={false}
          onClose={() => setOpen(null)}
          onSubmit={(reason) =>
            act(
              () =>
                run('workflow.decline', {
                  proposal_id: open.proposal.proposal.id,
                  ...(reason ? { reason } : {}),
                }),
              'Declined',
            )
          }
        />
      )}
    </Page>
  );
}

type BillRow = { id: string; item: BillItem };

function billColumns(
  names: Names,
  on: { approve: (item: BillItem) => Promise<void>; release: (item: BillItem) => void; reject: (item: BillItem) => void },
): TableColumn<BillRow>[] {
  return [
    {
      key: 'vendor', header: 'Vendor', width: proportional(3),
      renderCell: ({ item }) => {
        const b = item.bill;
        return (
          <VStack gap={1}>
            <Link href={`/bills/${b.id}`} isStandalone>{b.vendor_name}</Link>
            {item.pending_revision_amount_cents != null && (
              <Text type="supporting">Revised invoice: this bill carries {money(b.amount_cents)}; the latest copy carries {money(item.pending_revision_amount_cents)}. It can't be paid until a person accepts or rejects the revision on the bill.</Text>
            )}
            {item.progress?.reason && <Text type="supporting">{item.progress.reason}</Text>}
            {item.approval && !item.approval.can_approve && (
              <Text type="supporting">{waitingOnOthers(item.approval, names)}</Text>
            )}
          </VStack>
        );
      },
    },
    {
      key: 'invoice', header: 'Invoice', width: proportional(3),
      renderCell: ({ item }) => (
        <HStack gap={2} vAlign="center" wrap="wrap">
          <Text>{item.bill.invoice_number}{item.bill.memo ? ` · ${item.bill.memo}` : ''}</Text>
          {item.received_count && item.received_count > 1 && <Badge label={`Sent ${item.received_count}×`} variant="info" />}
          {item.pending_revision_amount_cents != null && <Badge label="Revised" variant="warning" />}
          {item.vendor_has_unapplied_credit && <Badge label="Credit available" variant="info" />}
          {item.has_po_suggestion && <Badge label="PO suggested" variant="info" />}
          {item.funding_state === 'funded' && <Badge label="Funded" variant="success" />}
          {item.funding_state === 'held' && <Badge label="Held" variant="info" />}
          {item.funding_state === 'partial' && <Badge label="Part funded" variant="warning" />}
        </HStack>
      ),
    },
    {
      key: 'due', header: 'Due', width: pixel(170),
      renderCell: ({ item }) => (
        <HStack gap={2} vAlign="center" wrap="wrap">
          <Text>{item.bill.due_date ? date(item.bill.due_date) : 'No due date'}</Text>
          <DueText iso={item.bill.due_date} />
        </HStack>
      ),
    },
    {
      key: 'amount', header: 'Amount', width: pixel(110), align: 'end',
      renderCell: ({ item }) => <Text weight="semibold" hasTabularNumbers>{money(item.bill.amount_cents)}</Text>,
    },
    {
      key: 'actions', header: '', width: pixel(170), align: 'end',
      renderCell: ({ item }) => (
        <HStack gap={2} hAlign="end" vAlign="center">
          <Allowed command="bill.reject"><Button label="Reject" variant="ghost" size="sm" onClick={() => on.reject(item)} /></Allowed>
          {item.action === 'approve' && <Allowed command="bill.approve"><Button label="Approve" variant="primary" size="sm" clickAction={() => on.approve(item)} /></Allowed>}
          {item.action === 'release' && <Allowed command="bill.release"><Button label="Pay…" variant="primary" size="sm" onClick={() => on.release(item)} /></Allowed>}
        </HStack>
      ),
    },
  ];
}

function PayeeCard({
  change,
  names,
  onAccept,
  onDecline,
}: {
  change: PayeeChange;
  names: Names;
  onAccept: (notify: boolean) => Promise<void>;
  onDecline: () => void;
}) {
  const p = change.proposal;
  const cur = change.current;
  const canAccept = p.can_accept !== false;
  const [notify, setNotify] = useState(true);
  return (
    <Card>
      <VStack gap={3}>
        <Text weight="semibold">{change.vendor_name}</Text>
        <MetadataList>
          <MetadataListItem label="New">
            {p.recipient_name} · {METHOD[p.method] ?? p.method} · {p.destination}
          </MetadataListItem>
          {change.bank && <MetadataListItem label="Bank">{change.bank.account_name}</MetadataListItem>}
          <MetadataListItem label="Now">
            {cur ? `${cur.recipient_name} · ${METHOD[cur.method] ?? cur.method} · ${cur.destination}${change.current_is_current_connection ? '' : ' (previous connection)'}` : 'Not set'}
          </MetadataListItem>
          <MetadataListItem label="Proposed by">
            {p.from_vendor_portal ? 'The vendor, in the vendor portal' : names(p.origin)} on {date(p.created_at)}
          </MetadataListItem>
          {p.reason && <MetadataListItem label="Why">{p.reason}</MetadataListItem>}
        </MetadataList>
        {p.from_vendor_portal && p.confirm_by_phone && <Banner status="warning" title="From the vendor portal" description={p.confirm_by_phone} />}
        {!change.is_current_connection && <Banner status="warning" title="This proposal is for a previous bank connection" description="Decline it and propose a payee on the vendor page for the current connection." />}
        {canAccept && p.sole_approver && (
          <Banner
            status="warning"
            title="You proposed this payee and nobody else in the company can accept it. Confirm the details with the vendor by phone before accepting."
          />
        )}
        {!canAccept && p.accept_refusal && <Text type="supporting">{p.accept_refusal}</Text>}
        {canAccept && change.is_current_connection && <ChangeNoticeCheckbox to={p.change_notice_to} value={notify} onChange={setNotify} />}
        <HStack gap={2} hAlign="end">
          <Button label="Decline" variant="ghost" onClick={onDecline} />
          {canAccept && <Button label="Accept" variant="primary" isDisabled={!change.is_current_connection} clickAction={() => onAccept(notify)} />}
        </HStack>
      </VStack>
    </Card>
  );
}

function RequestProposalCard({
  item,
  names,
  onAccept,
  onDecline,
}: {
  item: RequestProposalItem;
  names: Names;
  onAccept: () => Promise<void>;
  onDecline: () => void;
}) {
  const p = item.proposal;
  return (
    <Card>
      <VStack gap={3}>
        <HStack gap={2} vAlign="center" wrap="wrap">
          <Text weight="semibold">{p.name}</Text>
          <ProposalHeadline item={item} />
        </HStack>
        {p.description && <Text type="supporting">{p.description}</Text>}
        <Text type="supporting">
          Proposed by {names(p.proposed_by)} on {date(p.proposed_at)}
          {p.reason ? `: ${p.reason}` : ''}
        </Text>
        <ProposalSummary definition={p.definition} name={names} />
        <HStack gap={2} hAlign="end">
          <Button label="Open in settings" variant="ghost" href="/settings/workflows?tab=requests" />
          <Button label="Decline" variant="ghost" onClick={onDecline} />
          <Button label="Accept" variant="primary" clickAction={onAccept} />
        </HStack>
      </VStack>
    </Card>
  );
}

function WorkflowCard({
  proposal,
  names,
  onAccept,
  onDecline,
}: {
  proposal: WorkflowProposal;
  names: Names;
  onAccept: () => Promise<void>;
  onDecline: () => void;
}) {
  const p = proposal.proposal;
  return (
    <Card>
      <VStack gap={3}>
        <Text weight="semibold">
          {proposal.vendor_name ?? 'Default for vendors without their own'}
        </Text>
        <HStack gap={6} wrap="wrap" vAlign="start">
          <Steps title="Proposed" steps={p.workflow.steps.map((s) => describeStep(s, names))} />
          <Steps
            title="Now"
            steps={proposal.current ? proposal.current.steps.map((s) => describeStep(s, names)) : ['The default workflow']}
          />
        </HStack>
        <Text type="supporting">
          Proposed by {p.proposed_by} on {date(p.created_at)}
          {p.reason ? `: ${p.reason}` : ''}
        </Text>
        <HStack gap={2} hAlign="end">
          <Button
            label="Open in builder"
            variant="ghost"
            href={p.vendor_id ? `/vendors/${p.vendor_id}#workflow` : '/settings/workflows'}
          />
          <Button label="Decline" variant="ghost" onClick={onDecline} />
          <Button label="Accept" variant="primary" clickAction={onAccept} />
        </HStack>
      </VStack>
    </Card>
  );
}

function Steps({ title, steps }: { title: string; steps: string[] }) {
  return (
    <VStack gap={1}>
      <Text type="label">{title}</Text>
      <ol style={{ margin: 0, paddingInlineStart: 20 }}>
        {steps.map((s, i) => (
          <li key={i}>
            <Text>{s}</Text>
          </li>
        ))}
      </ol>
    </VStack>
  );
}

/** Proposals and requests waiting on this person. */
function changes(d: InboxData) {
  return (
    d.payee_changes.filter((c) => c.proposal.can_accept !== false).length +
    d.workflow_proposals.length +
    (d.rule_proposals?.length ?? 0) +
    (d.pay_by_notices?.length ?? 0) +
    (d.request_workflow_proposals?.length ?? 0) +
    (d.site_notices?.length ?? 0) +
    (d.portal_payment_details?.length ?? 0) +
    (d.vendor_payee_changes?.length ?? 0) +
    (d.funding_withdrawn?.length ?? 0) +
    (d.directory_notices?.length ?? 0) +
    (d.requests?.length ?? 0) +
    (d.requests_sent_back?.length ?? 0)
  );
}

function RequestCard({ r, names }: { r: RequestSummary; names: Names }) {
  const what = r.action === 'revise' ? 'Sent back to you'
    : r.action === 'complete' ? 'Approved — ready to complete'
    : `${r.active_step_label ?? r.active_step} — your review`;
  return (
    <Card>
      <HStack gap={3} vAlign="center" wrap="wrap">
        <VStack gap={1}>
          <Link href={`/requests/${r.id}`}>{r.vendor_name || 'Untitled request'} · {r.workflow.name}</Link>
          <Text type="supporting">
            {what} · requested by {names(r.requested_by)}
            {r.expected_amount_cents != null ? ` · ${dollars(r.expected_amount_cents)}` : ''}
            {r.action === 'revise' && r.sent_back_note ? ` · “${r.sent_back_note}”` : ''}
          </Text>
        </VStack>
        <span style={{ flex: 1 }} />
        <Button label={r.action === 'revise' ? 'Revise' : r.action === 'complete' ? 'Complete' : 'Review'} variant="secondary" size="sm" href={`/requests/${r.id}`} />
      </HStack>
    </Card>
  );
}
