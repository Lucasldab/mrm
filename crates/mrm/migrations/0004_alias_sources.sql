-- Cross-source series: one library row polled from several sites. Additive
-- and nullable: binaries built before this migration never read these.
--
-- chapter.source: the site this chapter was found on and is read from.
-- NULL means the series' own source (manhwa.source), which is what every
-- row written before this migration, and by older binaries, means.
ALTER TABLE chapter ADD COLUMN source TEXT;

-- Poll health of a linked source, kept apart from the series' own so one
-- site failing never hides or clears the other's ⚠.
ALTER TABLE manhwa_alias
    ADD COLUMN last_ok_at       TIMESTAMPTZ,
    ADD COLUMN last_error       TEXT,
    ADD COLUMN failing_since    TIMESTAMPTZ,
    ADD COLUMN chapter_conflict TEXT;
