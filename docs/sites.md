# Recurring vendor sites

A site groups a vendor’s service at one address across purchase orders. Open **Sites** on the vendor page to create a site, change its display name or vendor reference, set its expected invoices, or retire it with a reason. Retiring preserves the PO, invoice and payment history. The address identifies the site. For a move, retire the old site and create one at the new address.

## Recording the location

People and agents with Prepare permission can use `site.create`, `site.update`, `site.retire`, `site.reactivate` and `po.set_site`. `site.list` takes a vendor ID and `site.get` takes a site ID. A Vendor owner sees site identity for their own vendors. Company-wide readers see invoice and payment history. Writes emit `site.created`, `site.updated`, `site.retired`, `site.reactivated` or `po.site_set`.

`po.create` and `po.upsert` accept an explicit live site belonging to the vendor. Otherwise, the PO’s normalized street address must name exactly one live site. When the PO has no address, its normalized vendor reference can identify one live site. A near address, an unusable address, a shared reference, or a retired site leaves the PO unassigned. Automatic attachments are recorded as `workflow`. Assigning or clearing a site by hand needs a reason. A sender omitting the site preserves a manual assignment or clear. `site.suggest` lists recurring unassigned PO addresses for people and agents to consider.

A bill belongs to a site only when every live allocation points to a PO of that same site. The bill page links there. Site information adds context to the PO diagnosis. Matching still requires the invoice itself to identify a qualifying PO under its pinned matching policy.

## From an invoice

On an open bill, choose **Create site from this invoice** under Purchase orders (under Details if purchase orders are off). The same action appears when reviewing a filed invoice. It is offered when the service address has a usable street key, the vendor has no live site at that address, and none of the bill’s live allocations names a site.

The form starts with the service address and payable amount. A reading’s explicitly identified location reference is offered only when its value is found in the stored invoice text. Enter a site name and choose a cadence if you want an expectation. Saving uses `site.create` and records its optional `source_bill_id` in the creation event. The result reports how many POs joined this site and which waiting bills matched.

## Expected invoices

Supply an expectation at creation or update. Send `expectation: null` to clear it.

```json
{
  "expected_cents": 9900,
  "cadence": "every_days",
  "every_days": 28,
  "anchor_date": "2026-06-01"
}
```

Monthly periods advance from the original anchor day. A January 31 anchor starts the next period on February 28 or 29 and the following period on March 31. Each period ends the day before the next begins. Periods and their missing-invoice
grace are measured in calendar days in the company's time zone (UTC by default).
Changing the zone in Settings → Company also applies to existing expectations. Live allocations count an invoice once in each distinct PO service period it covers. POs with identical start and end dates share a count. For example, with orders for October 27–November 23 and November 24–December 21, one invoice on each order fills two separate periods, even if the expectation starts October 28. The cadence still supplies missing-invoice checks for gaps.

For an invoice with no live allocation, an exact service address (or a unique vendor reference when the address is absent) can identify a live site for its expectation. Its invoice date then selects a single PO period, or the cadence window when no PO covers that date. Overlapping PO periods need a person to allocate the bill. This count does not assign the bill a site or change its card.

- **Missing invoice** appears once the period ended more than the grace interval ago. The default is ten days.
- **Extra invoice** appears when two or more distinct bills cover the same period.
- **Amount differs** compares the bill’s payable cents, including any dispute, with the expectation. The default tolerance is zero cents.

Findings appear on the site and in Waiting on you. The bill’s PO panel shows its extra-invoice and amount findings. An admin can set `site_expectation` to `enforce` through `po.policy_set`. The same command accepts nonnegative `site_grace_days` and `site_tolerance_cents`. Each bill keeps its pinned policy version. An enforced finding holds payment until resolved or permitted through `po.override`. An overridden bill requires a manual release by someone else. Missing invoices are notices.

## Cards and coding

A person with Pay permission can link a card directly to sites using `vendor.link_card` with `site_ids`, or change an existing card through `vendor.card_set_sites`. Each live site has at most one scoped card. New periods inherit that scope when their POs are attached. The resolver checks PO scopes, the bill’s site scope, then a general vendor card. A bill split across sites never picks a site card. If the sites have competing cards and no PO-specific card wins, release waits for a person. The vendor charges a resolved card. Payvy sends no bank transfer.

Site coding defaults use the connected ledger’s segment identifiers. Pick one active, posting segment per type. Line-specific coding has priority, then site defaults, then the ledger’s ordinary defaults. Posting validates the current ledger catalog. VisiBooks currently accepts one segment per bill line and refuses a posting that would lose a second dimension.

## The vendor's own reference

A vendor often prints its own number for a location (an account, unit or container number) that the
purchase orders never carried, because it is only known once the first invoice arrives. The site
keeps it as `vendor_reference`.

- Automatic matching compares an invoice's printed reference with a PO's number, the PO's vendor
  reference and **its site's vendor reference**, by the same exact key (letters and digits only,
  whole value). Nothing else about the rule changes: the period rule, full cover and no tie-break
  still apply, and an address never matches through a site.
- A reference that two live sites of a vendor share names neither.
- A person teaches it from an invoice: when matching a bill by hand (`po.match_apply` evidence or
  `po.match_tag`), a quote tagged as the vendor reference that is found in the invoice text is saved
  on the PO's site when the site has none. A quote not found in the text is refused; a site that
  already has a different reference is changed only with `site.update`. Agents cannot do this.
- When a site gains or changes its reference (learned or `site.update`), the vendor's open,
  unmatched bills are tried again and recorded as agent `workflow`.

## Deleting a site

`site.delete` removes a site made by mistake, and only while nothing uses it: no purchase order is
attached to it and no card is scoped to it. The deletion is recorded as `site.deleted` with the
site's details. Once a site has a purchase order or a card it has history, and is retired instead.
