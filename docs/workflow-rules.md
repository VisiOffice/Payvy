# Workflow rules

Workflow rules let a company express its own payment policies in **CEL** (Common
Expression Language) over a fixed set of additive actions, without putting
company-specific logic into Payvy's core.

A person describes the rule in words, an agent drafts the CEL and proposes it
with `rule.propose`, Payvy validates the expression against a typed fact schema
and replays it over the last 90 days of bills, and a person Admin reviews the
CEL, plain-English reading, and replay before running `rule.accept`.

## Language: CEL

Payvy evaluates rules in `payvy-domain` using the `cel` crate (`cel-rust/cel-rust`).
CEL is:

- **Non-Turing-complete:** always terminates.
- **Pure:** no I/O, no side effects, and no clock other than the company date `today`.
- **Deterministic:** identical facts always produce the identical result.
- **Budgeted:** expressions are bounded by source size (2,000 bytes), AST node count
  (256 nodes), nesting depth (32), and comprehension iteration budget (1,000
  iterations per evaluation).

### Evaluation errors never let a bill through

If a rule fails at evaluation time (for example, `bill.due_date` is missing,
`pos` is empty in `math.least(...)`, or the iteration budget trips), evaluation
produces:

```text
hold_for_person("rule <name> could not be evaluated: …")
```

A broken rule never approves, releases, or auto-pays a bill.

## The "only adds requirements" guarantee

Every rule has `{ name, description, when: <CEL bool>, then: [<action>...] }`.
The action vocabulary is fixed and strictly additive:

| Action | Effect |
| --- | --- |
| `require_approval(person: "<actor>")` / `require_approval(role: "approver" \| "admin", count: n)` | Adds an approval duty before payment, obeying the one-approval-per-person rule and `submitter_cannot_approve`. |
| `wait_until(<date expr>)` | Not payable before this company date (`Cx::today`). Checked in `workflow::evaluate` and re-checked under the payment gate advisory lock in `payments::submit`. |
| `pay_by(<date expr>)` | Shown on the bill as a target due date and raises a **Waiting on you** notice if unreleased by that date. Never pays anything by itself. |
| `hold_for_person("<reason>")` | Never auto-pays; an automatic pay step evaluates to `awaiting_release` with the reason, and `bill.auto_pay` / `payments::submit` refuse under the advisory lock. |
| `no_transfer("<reason>")` | Release sends no bank transfer; the bill is paid elsewhere and a person marks it paid with `bill.mark_paid`. |
| `flag("<reason>")` | Shown on the bill; blocks nothing. |

There is no `allow`, `skip`, or `bypass` action. No rule can weaken or remove
person sign-off, `person_only`, the payment gate, two-person rules, the
overrider-cannot-release rule, the auto-pay limit, disputes, pending revisions,
funding, or PO checks. The worst a wrong rule can do is make a bill wait.

## Facts and helpers

The server assembles a read-only fact object for each evaluation:

- **`bill`**:
  - `payable` (`int`, integer cents after disputes and credits)
  - `currency` (`string`, ISO 4217 code such as `"USD"`)
  - `invoice_date` (`date`)
  - `due_date` (`date | null`)
  - `entered_by` (`string`, actor name)
  - `line_count` (`int`)
- **`vendor`**:
  - `id` (`string`, UUID)
  - `name` (`string`)
  - `groups` (`list<string>`, person-only live vendor group names)
  - `terms_days` (`int`, `0` when unset)
  - `payments_count` (`int`, paid bills for this vendor)
  - `payee_age_days` (`int`, days since the vendor's active payee was accepted; `0` if none)
- **`pos`**: list of live PO allocations on the bill, each with:
  - `number` (`string`)
  - `period_start` (`date | null`)
  - `period_end` (`date | null`)
  - `funding` (`"full" | "held" | "partial" | "none"`)
- **`today`**: company calendar date (`Cx::today`).

**Off-limits:** custom fields (`bill.custom`, `vendor.custom`, PO metadata),
free text from the invoice (`memo`, line descriptions), and any wall clock
other than `today` are never exposed and are rejected by the static type checker.

### Pure helpers

- `days(n)` — duration of `n` calendar days (`date - days(2)`, `today + days(5)`).
- `usd(dollars)` — converts a dollar amount to integer cents (`usd(5000) == 500000`).
- `business_days_before(date, n)` — steps backward `n` weekdays (Mon–Fri, no holidays).
- `math.least(list)` / `math.greatest(list)` — minimum or maximum of a non-empty list of numbers or dates.
- `vendor_paid_within(days)` — integer cents paid to this vendor in the bill's currency over the last `N` days (`1..=366`), computed from server facts before evaluation.

## Vendor groups

Vendor groups are a first-class, person-only attribute on vendors that rules may
read (`"subcontractor" in vendor.groups`):

- `vendor_group.define` / `vendor_group.retire` — person-only Admin; never deleted,
  never renamed, maximum 50 live groups per company.
- `vendor.group_add` / `vendor.group_remove` — person-only Prepare; direct calls
  stay person-only.
- `vendor_group.list`, `vendor.get`, and `vendor.list` show live groups.
- **Proposing groups with rules:** `rule.propose` accepts an optional
  `groups: { define: [...], add: [...] }` alongside `rules`. Only additive
  changes (`define` and `add`) are allowed; removing a vendor from a group and
  retiring a group stay person-only commands. `rule.propose` validates group
  slugs, the 50-live limit including proposed groups, that every vendor exists
  and is visible, and that every group a rule names exists live or is defined in
  the same proposal. Nothing changes until a person Admin runs `rule.accept`,
  which re-validates and applies the group definitions, memberships (idempotent
  for existing members), and rule version in one transaction, emitting the same
  `vendor_group.defined` and `vendor.group_added` events with the accepting
  person as actor and `proposal_id`. Declining changes no groups. A proposal may
  carry group changes with an unchanged rule set; accepting it records the
  acceptance (`status = "accepted"`) without creating a new rule version.
- **Retired groups and rules:** Retiring a group does not edit the currently
  active rule version, so bills pinned to it keep evaluating as written.
  However, because `rule.propose` and `rule.accept` require every group named by
  any rule to exist live (or be defined in the same proposal), a rule naming a
  retired group blocks any proposal that keeps that rule (including group-only
  proposals) until the rule is updated or removed, or the group is re-defined.
  If a referenced group is retired between `rule.propose` and `rule.accept`,
  accepting the proposal is refused.

## Versioning, replay, and pinning

Rule sets are company-wide and immutable (`proposed → active → superseded`,
`proposed → accepted` for group-only proposals, or `proposed → declined`),
managed with `rule.propose` (Prepare, agents and people), `rule.accept` /
`rule.decline` (person-only Admin), `rule.list`, `rule.get`, and `rule.history`:

1. **Static check & readings:** `rule.propose` parses and type-checks every CEL
   expression against the fact schema, checks budgets, named approvers, group
   slugs/limits, vendor visibility, and referenced groups, records the active
   rule-set version (`base_version_id`, `null` when no version is active yet),
   and returns both the proposer's description and a mechanical plain-English
   rendering side by side (plus any proposed group changes with vendor names).
2. **90-day read-only replay:** `rule.propose` and `rule.list` replay the
   proposed rule set with any proposed groups and memberships applied in memory
   over the company's bills from the last 90 days, comparing each bill's
   evaluated status with and without the proposal ("would have waited 14 bills:
   …"). Replay never writes to the database.
3. **Accept & pin:** `rule.accept` checks under the rule lock that the currently
   active rule-set version still matches the proposal's `base_version_id`. If
   another proposal became active in the meantime, `rule.accept` refuses
   (`This proposal was made against version N; version M is now active. Ask for
   a new proposal.`) without changing rules or groups, and leaves the proposal
   open so a person Admin can decline it. This applies to every proposal (not
   only group-only ones), preventing a stale proposal from silently rolling back
   newer rules. Otherwise, `rule.accept` re-validates the proposal, applies any
   proposed group definitions and member additions in the same transaction, and
   — when rules changed — assigns the next version number and supersedes the
   prior active version (group-only proposals leave the active version in place
   and create no new version). Every bill created afterward pins
   `bills.rule_set_version_id`, so later rule changes never rewrite bills
   already in flight. Unpinned bills have no rules.

## Examples

1. **Subcontractor lead time:**
   - `when`: `"subcontractor" in vendor.groups`
   - `then`: `wait_until(math.least(pos.map(p, p.period_start)) - days(2))`
2. **Equipment rental after period ends:**
   - `when`: `"rental" in vendor.groups`
   - `then`: `wait_until(math.greatest(pos.map(p, p.period_end)))`
3. **Manual release over $5,000:**
   - `when`: `bill.payable > usd(5000)`
   - `then`: `hold_for_person("over $5,000")`
4. **Two approvers over $20,000:**
   - `when`: `bill.payable > usd(20000)`
   - `then`: `require_approval(role: "approver", count: 2)`
5. **Pay on terms, not early:**
   - `when`: `vendor.terms_days > 0`
   - `then`: `wait_until(business_days_before(bill.due_date, 3)); pay_by(bill.due_date)`
6. **Vendor paid outside Payvy:**
   - `when`: `vendor.id == "11111111-1111-1111-1111-111111111111"`
   - `then`: `no_transfer("paid on card")`
7. **New payee needs owner sign-off:**
   - `when`: `vendor.payments_count == 0 || vendor.payee_age_days < 30`
   - `then`: `require_approval(person: "owner")`
8. **Weekly vendor spend cap:**
   - `when`: `vendor_paid_within(7) + bill.payable > usd(10000)`
   - `then`: `hold_for_person("weekly cap")`
9. **Invoice dated before job start (unless `prepay`):**
   - `when`: `pos.exists(p, bill.invoice_date < p.period_start) && !("prepay" in vendor.groups)`
   - `then`: `flag("invoice dated before the job")`
