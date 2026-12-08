import { useState } from 'react';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { HStack } from '@astryxdesign/core/HStack';
import { useToast } from '@astryxdesign/core/Toast';
import { VStack } from '@astryxdesign/core/VStack';
import { run } from '../api/client';
import { useCan } from '../permissions';
import type { PageClassification, PageKind } from './pages';

export type PageRuleKind = 'statement' | 'remittance' | 'terms' | 'cover';

export const ALLOWED_RULE_KINDS: readonly PageRuleKind[] = ['statement', 'remittance', 'terms', 'cover'];

export const RULE_KIND_LABEL: Record<PageRuleKind, string> = {
  statement: 'Statement',
  remittance: 'Remittance',
  terms: 'Terms',
  cover: 'Cover',
};

export const RULE_KIND_SENTENCE: Record<PageRuleKind, string> = {
  statement: 'Statement pages are hidden on files from this vendor',
  remittance: 'Remittance pages are hidden on files from this vendor',
  terms: 'Terms pages are hidden on files from this vendor',
  cover: 'Cover pages are hidden on files from this vendor',
};

export interface PageRuleOfferItem {
  vendorId: string;
  vendorName: string;
  pageKind: PageRuleKind;
  count: number;
  via: 'hidden' | 'unticked';
}

function isRuleKind(kind: PageKind): kind is PageRuleKind {
  return (ALLOWED_RULE_KINDS as readonly string[]).includes(kind);
}

function dismissKey(vendorId: string, pageKind: PageRuleKind): string {
  return `payvy.page_rule_offer.dismissed.${vendorId}.${pageKind}`;
}

export function isOfferDismissed(vendorId: string, pageKind: PageRuleKind): boolean {
  try {
    return window.localStorage.getItem(dismissKey(vendorId, pageKind)) === '1';
  } catch {
    return false;
  }
}

export function rememberOfferDismissed(vendorId: string, pageKind: PageRuleKind): void {
  try {
    window.localStorage.setItem(dismissKey(vendorId, pageKind), '1');
  } catch {
    // Storage may be unavailable in private browsing or restricted contexts.
  }
}

/**
 * Decides which "Always hide … pages?" offers to show after a person creates a
 * bill having left pages out (by hiding or by unticking).
 *
 * Returns nothing if any left-out page has no known kind or a disallowed kind
 * (`invoice`, `credit_memo`, `other`). Filters out kinds that already have an active rule on
 * the vendor or were dismissed with "Not now".
 */
export function buildPageRuleOffers({
  vendorId,
  vendorName,
  hiddenPages,
  untickedPages,
  pageKinds,
  existingRuleKinds,
}: {
  vendorId: string;
  vendorName: string;
  hiddenPages: number[];
  untickedPages: number[];
  pageKinds: PageClassification[];
  existingRuleKinds: string[];
}): PageRuleOfferItem[] {
  const leftOut: { page: number; via: 'hidden' | 'unticked' }[] = [
    ...hiddenPages.map((page) => ({ page, via: 'hidden' as const })),
    ...untickedPages.map((page) => ({ page, via: 'unticked' as const })),
  ];
  if (leftOut.length === 0) return [];

  const kindOf = new Map<number, PageKind>(pageKinds.map((p) => [p.page, p.kind]));
  const counts = new Map<PageRuleKind, { count: number; allHidden: boolean }>();

  for (const item of leftOut) {
    const kind = kindOf.get(item.page);
    if (!kind || !isRuleKind(kind)) {
      return [];
    }
    const prev = counts.get(kind);
    if (prev) {
      prev.count += 1;
      prev.allHidden = prev.allHidden && item.via === 'hidden';
    } else {
      counts.set(kind, { count: 1, allHidden: item.via === 'hidden' });
    }
  }

  const offers: PageRuleOfferItem[] = [];
  for (const [pageKind, info] of counts) {
    if (existingRuleKinds.includes(pageKind)) continue;
    if (isOfferDismissed(vendorId, pageKind)) continue;
    offers.push({
      vendorId,
      vendorName,
      pageKind,
      count: info.count,
      via: info.allHidden ? 'hidden' : 'unticked',
    });
  }
  return offers;
}

// A short question as the title; what happened and what the rule does
// go underneath, so the banner reads well in a narrow column.
function offerTitle(offer: PageRuleOfferItem): string {
  return `Always hide ${offer.pageKind} pages?`;
}

function offerDetail(offer: PageRuleOfferItem): string {
  const pages = `${offer.count} ${offer.pageKind} ${offer.count === 1 ? 'page' : 'pages'}`;
  const verb = offer.via === 'hidden' ? 'hid' : 'left out';
  return `You ${verb} ${pages}. Future files from ${offer.vendorName} can arrive with them already hidden. You can show them again any time.`;
}

export function PageRuleOfferBanner({
  offers,
  onUpdate,
}: {
  offers: PageRuleOfferItem[];
  onUpdate: (next: PageRuleOfferItem[]) => void;
}) {
  const can = useCan();
  const toast = useToast();
  const [busyKind, setBusyKind] = useState<string | null>(null);

  if (offers.length === 0 || !can('vendor.page_rule_add')) return null;

  async function accept(offer: PageRuleOfferItem) {
    setBusyKind(offer.pageKind);
    try {
      await run('vendor.page_rule_add', {
        vendor_id: offer.vendorId,
        page_kind: offer.pageKind,
      });
      toast({
        body: `${RULE_KIND_LABEL[offer.pageKind]} pages will be hidden on files from ${offer.vendorName}`,
      });
      onUpdate(offers.filter((o) => !(o.vendorId === offer.vendorId && o.pageKind === offer.pageKind)));
    } catch (e) {
      toast({ body: e instanceof Error ? e.message : String(e), type: 'error' });
    } finally {
      setBusyKind(null);
    }
  }

  function dismiss(offer: PageRuleOfferItem) {
    rememberOfferDismissed(offer.vendorId, offer.pageKind);
    onUpdate(offers.filter((o) => !(o.vendorId === offer.vendorId && o.pageKind === offer.pageKind)));
  }

  return (
    <VStack gap={2}>
      {offers.map((offer) => (
        <Banner
          key={`${offer.vendorId}:${offer.pageKind}`}
          status="info"
          title={offerTitle(offer)}
          description={
            <VStack gap={2}>
              <span>{offerDetail(offer)}</span>
              <HStack gap={2} wrap="wrap">
                <Button
                  label="Always hide"
                  size="sm"
                  variant="primary"
                  isDisabled={busyKind !== null}
                  clickAction={() => accept(offer)}
                />
                <Button
                  label="Not now"
                  size="sm"
                  variant="ghost"
                  isDisabled={busyKind !== null}
                  onClick={() => dismiss(offer)}
                />
              </HStack>
            </VStack>
          }
        />
      ))}
    </VStack>
  );
}
