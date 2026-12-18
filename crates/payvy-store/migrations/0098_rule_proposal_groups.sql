-- Allow rule proposals to carry optional vendor group definitions and member
-- additions (`groups: { define, add }`), applied atomically on `rule.accept`.
-- Group-only proposals (rules unchanged) transition to `accepted` without
-- creating a new rule set version (`version` stays NULL).
-- Record the active rule set version at propose time (`base_version_id`, NULL
-- when no version was active) so stale proposals cannot silently overwrite a
-- newer active rule set.

ALTER TABLE rule_set_versions
    DROP CONSTRAINT rule_set_versions_status_check;

ALTER TABLE rule_set_versions
    ADD CONSTRAINT rule_set_versions_status_check
    CHECK (status IN ('proposed', 'active', 'superseded', 'accepted', 'declined'));

ALTER TABLE rule_set_versions
    ADD COLUMN group_changes jsonb
    CHECK (group_changes IS NULL OR jsonb_typeof(group_changes) = 'object');

ALTER TABLE rule_set_versions
    ADD COLUMN base_version_id uuid REFERENCES rule_set_versions(id);
