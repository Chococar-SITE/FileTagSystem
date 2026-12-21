-- Schema v3 — tag-system hardening (§4.1, §5.11).
--
-- 1. field_types.description: what belongs in the field, shown when tagging so
--    the vocabulary stays consistent (§5.10 "每個欄位只裝同一種東西").
-- 2. DB-level guard for allow_multi = FALSE (§4.1): the application clears the
--    old value first; this trigger catches any path that forgets to.
-- 3. DB-level guard that a value is applied under its own field type.
-- 4. Lookup index for sibling-name uniqueness checks.

ALTER TABLE field_types ADD COLUMN description TEXT NOT NULL DEFAULT '';

CREATE TRIGGER file_fields_single_value
BEFORE INSERT ON file_fields
WHEN (SELECT allow_multi FROM field_types WHERE id = NEW.field_type_id) = 0
 AND EXISTS (SELECT 1 FROM file_fields
             WHERE file_id = NEW.file_id
               AND field_type_id = NEW.field_type_id
               AND field_value_id <> NEW.field_value_id)
BEGIN
  SELECT RAISE(ABORT, 'single-value field already has a value');
END;

CREATE TRIGGER file_fields_type_match
BEFORE INSERT ON file_fields
WHEN (SELECT field_type_id FROM field_values WHERE id = NEW.field_value_id) IS NOT NEW.field_type_id
BEGIN
  SELECT RAISE(ABORT, 'field value does not belong to field type');
END;

CREATE INDEX idx_field_values_parent ON field_values(field_type_id, parent_id, value);
