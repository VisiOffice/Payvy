-- Per-bill card limits move from Mercury's daily rolling window to its
-- yearly one (docs/cards.md). Payvy needs to know when each card started
-- following bills: spend authorized before that moment is prior history
-- the yearly limit offsets, and spend after it that stays unresolved
-- keeps taking room.
ALTER TABLE vendor_cards ADD COLUMN per_bill_since timestamptz;

-- Existing per-bill cards keep following from when they started: the
-- latest switch to per_bill on the record, else the mode-change or
-- issue attempt that put the card into per_bill. A card with neither
-- (should not happen after 0062) starts at this migration's time, so
-- all of its earlier spend counts as prior history rather than Payvy
-- guessing an earlier switch it cannot prove.
-- The migration runs as the app role with no org selected, so forced
-- RLS would hide every row from the update and its subqueries; lift it
-- around the backfill (the 0024/0062 pattern) and force it again after.
ALTER TABLE vendor_cards NO FORCE ROW LEVEL SECURITY;
ALTER TABLE events NO FORCE ROW LEVEL SECURITY;
ALTER TABLE card_fundings NO FORCE ROW LEVEL SECURITY;
UPDATE vendor_cards k SET per_bill_since = COALESCE(
    (SELECT max(e.created_at) FROM events e
     WHERE e.org_id = k.org_id AND e.entity_id = k.id
       AND e.kind = 'card.funding_changed' AND e.payload->>'to' = 'per_bill'),
    (SELECT max(f.created_at) FROM card_fundings f
     WHERE f.org_id = k.org_id AND f.vendor_card_id = k.id
       AND f.purpose IN ('mode_change', 'issue')),
    now()
) WHERE k.funding = 'per_bill';
ALTER TABLE vendor_cards FORCE ROW LEVEL SECURITY;
ALTER TABLE events FORCE ROW LEVEL SECURITY;
ALTER TABLE card_fundings FORCE ROW LEVEL SECURITY;

-- Every per-bill card now carries when it started following bills, so
-- the database holds that from here on: a card cannot be per-bill
-- without a recorded start.
ALTER TABLE vendor_cards ADD CONSTRAINT vendor_cards_per_bill_since_check
    CHECK (funding <> 'per_bill' OR per_bill_since IS NOT NULL);

-- Charges recorded only so the yearly offset can see prior spend (back
-- to the start of the window, before the card's charges_from day).
-- They are history Payvy leaves alone: never matched, listed or shown
-- as waiting on a person.
ALTER TABLE card_charges ADD COLUMN history_only boolean NOT NULL DEFAULT false;
