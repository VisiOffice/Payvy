-- When someone was last emailed an invitation to sign in, and by whom
-- (`person.add` with `send_invitation`, `person.invite`). Whether they have
-- signed in is read from `sessions`, never stored here.
ALTER TABLE people
    ADD COLUMN invited_at timestamptz,
    ADD COLUMN invited_by text,
    ADD CONSTRAINT people_invited_together CHECK ((invited_at IS NULL) = (invited_by IS NULL));
