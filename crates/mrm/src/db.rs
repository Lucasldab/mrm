use anyhow::Result;
use sqlx::{
    postgres::{PgPool, PgPoolOptions},
    PgConnection, Row,
};

use crate::types::{Chapter, Discovery, Manhwa, Status};

// ---------------------------------------------------------------------------
// Pool
// ---------------------------------------------------------------------------

pub async fn open_db(url: &str) -> Result<PgPool> {
    let pool = PgPoolOptions::new()
        .max_connections(5)
        .acquire_timeout(std::time::Duration::from_secs(10))
        .connect(url)
        .await?;
    // Older binaries must keep working after a newer one migrated (additive
    // migrations only), so unknown applied migrations are not an error.
    let mut migrator = sqlx::migrate!("./migrations");
    migrator.set_ignore_missing(true);
    migrator.run(&pool).await?;
    Ok(pool)
}

// ---------------------------------------------------------------------------
// Linked sources — one series polled from several sites (`manhwa_alias`).
// Each chapter number is stored once; the source that published it first
// keeps it (`chapter.source`, NULL = the series' own source).
// ---------------------------------------------------------------------------

/// One (series, site) pair the poller fetches: a series' own source, or a
/// source linked to it. Health fields are this pair's own, not merged.
#[derive(Debug, Clone)]
pub struct PollTarget {
    pub manhwa_id: i64,
    /// None for the series' own source.
    pub alias_id: Option<i64>,
    pub title: String,
    pub source: String,
    pub source_url: String,
    pub last_error: Option<String>,
    pub failing_since: Option<String>,
    pub chapter_conflict: Option<String>,
}

/// Every series' own source, then its linked ones, newest-updated series
/// first (the order `fetch_all_manhwa` lists them in).
pub async fn fetch_poll_targets(pool: &PgPool) -> Result<Vec<PollTarget>> {
    poll_targets(pool, None).await
}

/// One series' own source, then its linked ones. Empty when the series is gone.
pub async fn fetch_series_poll_targets(pool: &PgPool, manhwa_id: i64) -> Result<Vec<PollTarget>> {
    poll_targets(pool, Some(manhwa_id)).await
}

async fn poll_targets(pool: &PgPool, manhwa_id: Option<i64>) -> Result<Vec<PollTarget>> {
    let rows = sqlx::query(
        r#"
        SELECT * FROM (
            SELECT m.id AS manhwa_id, NULL::bigint AS alias_id, m.title, m.source,
                   m.source_url, m.last_error,
                   m.failing_since::text AS failing_since, m.chapter_conflict,
                   m.updated_at
            FROM manhwa m
            UNION ALL
            SELECT a.manhwa_id, a.id, m.title, a.source,
                   a.source_url, a.last_error,
                   a.failing_since::text, a.chapter_conflict,
                   m.updated_at
            FROM manhwa_alias a JOIN manhwa m ON m.id = a.manhwa_id
        ) t
        WHERE $1::bigint IS NULL OR manhwa_id = $1
        ORDER BY updated_at DESC, manhwa_id, alias_id NULLS FIRST
        "#,
    )
    .bind(manhwa_id)
    .fetch_all(pool)
    .await?;
    rows.into_iter()
        .map(|r| {
            Ok(PollTarget {
                manhwa_id: r.try_get("manhwa_id")?,
                alias_id: r.try_get("alias_id")?,
                title: r.try_get("title")?,
                source: r.try_get("source")?,
                source_url: r.try_get("source_url")?,
                last_error: r.try_get("last_error")?,
                failing_since: r.try_get("failing_since")?,
                chapter_conflict: r.try_get("chapter_conflict")?,
            })
        })
        .collect()
}

/// A linked source's poll result, atomically: its chapters (numbers another
/// source already holds are left alone), its conflict note, a followed
/// redirect and its health. pub_status and metadata stay the series' own.
/// Returns (newly inserted chapters, conflict note).
async fn apply_alias_poll_result(
    pool: &PgPool,
    alias_id: i64,
    series: &crate::scraper::SeriesData,
) -> Result<(usize, Option<String>)> {
    let mut tx = pool.begin().await?;
    let (manhwa_id, source): (i64, String) =
        sqlx::query_as("SELECT manhwa_id, source FROM manhwa_alias WHERE id = $1")
            .bind(alias_id)
            .fetch_one(&mut *tx)
            .await?;
    let stored = stored_urls_conn(&mut tx, manhwa_id, Some(&source)).await?;
    let (chapters, note) = crate::scraper::resolve_collisions(series.chapters.clone(), &stored);
    let inserted =
        upsert_chapters_conn(&mut tx, manhwa_id, &chapters, false, Some(&source)).await?;
    sqlx::query(
        r#"
        UPDATE manhwa_alias SET
            chapter_conflict = $2,
            last_ok_at = now(), last_error = NULL, failing_since = NULL,
            source_url = CASE
                WHEN source_url <> $3
                 AND NOT EXISTS (SELECT 1 FROM manhwa WHERE source_url = $3)
                 AND NOT EXISTS (SELECT 1 FROM manhwa_alias WHERE source_url = $3)
                THEN $3 ELSE source_url END
        WHERE id = $1
        "#,
    )
    .bind(alias_id)
    .bind(note.as_deref())
    .bind(&series.source_url)
    .execute(&mut *tx)
    .await?;
    if inserted > 0 {
        recompute_status_conn(&mut tx, manhwa_id).await?;
    }
    tx.commit().await?;
    Ok((inserted, note))
}

/// A linked source's poll failed: `record_poll_failure` for an alias row.
async fn record_alias_failure(pool: &PgPool, alias_id: i64, err: &str) -> Result<()> {
    let err: String = err.chars().take(MAX_POLL_ERROR_CHARS).collect();
    sqlx::query(
        "UPDATE manhwa_alias SET last_error = $1, failing_since = COALESCE(failing_since, now()) WHERE id = $2",
    )
    .bind(err)
    .bind(alias_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Store a poll result for either kind of target.
pub async fn apply_target_result(
    pool: &PgPool,
    target: &PollTarget,
    series: &crate::scraper::SeriesData,
) -> Result<(usize, Option<String>)> {
    match target.alias_id {
        None => apply_poll_result_noted(pool, target.manhwa_id, series).await,
        Some(alias_id) => apply_alias_poll_result(pool, alias_id, series).await,
    }
}

/// Record a failed poll for either kind of target.
pub async fn record_target_failure(pool: &PgPool, target: &PollTarget, err: &str) -> Result<()> {
    match target.alias_id {
        None => record_poll_failure(pool, target.manhwa_id, err).await,
        Some(alias_id) => record_alias_failure(pool, alias_id, err).await,
    }
}

/// Series whose titles match once case, punctuation and spacing are ignored,
/// on different sources: merge candidates for `mrm --merge`. Each group is
/// ordered most-read first (the natural one to keep).
pub async fn likely_duplicates(pool: &PgPool) -> Result<Vec<Vec<Manhwa>>> {
    fn key(title: &str) -> String {
        title
            .chars()
            .filter(|c| c.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect()
    }
    let mut groups: std::collections::BTreeMap<String, Vec<Manhwa>> = Default::default();
    for m in fetch_all_manhwa(pool).await? {
        groups.entry(key(&m.title)).or_default().push(m);
    }
    Ok(groups
        .into_values()
        .filter(|g| g.len() > 1 && g.iter().any(|m| m.source != g[0].source))
        .map(|mut g| {
            g.sort_by_key(|m| (std::cmp::Reverse(m.total - m.unread), m.id));
            g
        })
        .collect())
}

/// What `merge_series` did.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct MergeReport {
    /// Chapters only the merged series had, now part of the kept one.
    pub moved: u64,
    /// Chapters both had: the kept one's row stays, read marks combined.
    pub matched: u64,
    /// Sources linked to the kept series by this merge.
    pub linked: Vec<String>,
}

/// Merge series `from_id` into `keep_id`, in one transaction: chapters the
/// kept series lacks move over (still read from their own site, notification
/// state kept), chapters both have are matched by number and a read mark on
/// either side survives, and `from`'s source (and any sources linked to it)
/// becomes a linked source of `keep`. `from` is then deleted. The kept
/// series' title, cover, status and pub_status stay as they were.
///
/// Refused when the two share a source: chapters are matched by number, so
/// two lists from one site would only collide.
pub async fn merge_series(pool: &PgPool, keep_id: i64, from_id: i64) -> Result<MergeReport> {
    if keep_id == from_id {
        anyhow::bail!("cannot merge a series into itself");
    }
    let mut tx = pool.begin().await?;

    // Lock both rows; an id that does not exist is an error, not a no-op.
    let rows: Vec<(i64, String, String, String)> = sqlx::query_as(
        "SELECT id, title, source, source_url FROM manhwa WHERE id = ANY($1) ORDER BY id FOR UPDATE",
    )
    .bind(vec![keep_id, from_id])
    .fetch_all(&mut *tx)
    .await?;
    let find = |id: i64| rows.iter().find(|r| r.0 == id).cloned();
    let (_, keep_title, keep_source, _) =
        find(keep_id).ok_or_else(|| anyhow::anyhow!("series {keep_id} not found"))?;
    let (_, from_title, from_source, _) =
        find(from_id).ok_or_else(|| anyhow::anyhow!("series {from_id} not found"))?;

    let sources_of = |id: i64| {
        sqlx::query_scalar::<_, String>(
            "SELECT source FROM manhwa_alias WHERE manhwa_id = $1 ORDER BY id",
        )
        .bind(id)
    };
    let mut keep_sources = vec![keep_source];
    keep_sources.extend(sources_of(keep_id).fetch_all(&mut *tx).await?);
    let mut from_sources = vec![from_source.clone()];
    from_sources.extend(sources_of(from_id).fetch_all(&mut *tx).await?);
    if let Some(shared) = from_sources.iter().find(|s| keep_sources.contains(s)) {
        anyhow::bail!(
            "'{from_title}' and '{keep_title}' are both on {shared}; only series from different sources can be merged"
        );
    }

    // Read marks of chapters both have: keep whichever side got further.
    sqlx::query(
        r#"
        INSERT INTO progress (chapter_id, started_at, completed_at, scrolled_pct)
        SELECT k.id, fp.started_at, fp.completed_at, fp.scrolled_pct
        FROM chapter f
        JOIN progress fp ON fp.chapter_id = f.id
        JOIN chapter k ON k.manhwa_id = $1 AND k.number = f.number
        WHERE f.manhwa_id = $2
        ON CONFLICT (chapter_id) DO UPDATE SET
            started_at   = LEAST(progress.started_at, excluded.started_at),
            completed_at = COALESCE(progress.completed_at, excluded.completed_at),
            scrolled_pct = GREATEST(progress.scrolled_pct, excluded.scrolled_pct)
        "#,
    )
    .bind(keep_id)
    .bind(from_id)
    .execute(&mut *tx)
    .await?;
    let matched = sqlx::query(
        "DELETE FROM chapter f USING chapter k
         WHERE f.manhwa_id = $2 AND k.manhwa_id = $1 AND k.number = f.number",
    )
    .bind(keep_id)
    .bind(from_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    let moved = sqlx::query(
        "UPDATE chapter SET manhwa_id = $1, source = COALESCE(source, $3) WHERE manhwa_id = $2",
    )
    .bind(keep_id)
    .bind(from_id)
    .bind(&from_source)
    .execute(&mut *tx)
    .await?
    .rows_affected();

    sqlx::query("UPDATE manhwa_alias SET manhwa_id = $1 WHERE manhwa_id = $2")
        .bind(keep_id)
        .bind(from_id)
        .execute(&mut *tx)
        .await?;
    // The merged series' own poll health moves with its source.
    sqlx::query(
        r#"
        INSERT INTO manhwa_alias
            (manhwa_id, source, source_url, last_ok_at, last_error, failing_since, chapter_conflict)
        SELECT $1, source, source_url, last_ok_at, last_error, failing_since, chapter_conflict
        FROM manhwa WHERE id = $2
        "#,
    )
    .bind(keep_id)
    .bind(from_id)
    .execute(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM manhwa WHERE id = $1")
        .bind(from_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE manhwa SET updated_at = now() WHERE id = $1")
        .bind(keep_id)
        .execute(&mut *tx)
        .await?;
    recompute_status_conn(&mut tx, keep_id).await?;
    tx.commit().await?;

    Ok(MergeReport {
        moved,
        matched,
        linked: from_sources,
    })
}

// ---------------------------------------------------------------------------
// Manhwa queries
// ---------------------------------------------------------------------------

/// Poll health and linked sources of `manhwa m`, for a SELECT grouped by
/// m.id. A linked source's ⚠ shows when the series' own source has none,
/// prefixed with that source's name.
const MANHWA_HEALTH_SQL: &str = r#"
            COALESCE(m.last_error,
                (SELECT '[' || a.source || '] ' || a.last_error FROM manhwa_alias a
                 WHERE a.manhwa_id = m.id AND a.failing_since IS NOT NULL
                 ORDER BY a.id LIMIT 1)) AS last_error,
            COALESCE(m.failing_since,
                (SELECT MIN(a.failing_since) FROM manhwa_alias a
                 WHERE a.manhwa_id = m.id))::text AS failing_since,
            COALESCE(m.chapter_conflict,
                (SELECT '[' || a.source || '] ' || a.chapter_conflict FROM manhwa_alias a
                 WHERE a.manhwa_id = m.id AND a.chapter_conflict IS NOT NULL
                 ORDER BY a.id LIMIT 1)) AS chapter_conflict,
            ARRAY(SELECT a.source FROM manhwa_alias a
                  WHERE a.manhwa_id = m.id ORDER BY a.id) AS linked_sources,"#;

pub async fn fetch_all_manhwa(pool: &PgPool) -> Result<Vec<Manhwa>> {
    let rows = sqlx::query(&format!(
        r#"
        SELECT
            m.id,
            m.title,
            m.cover_url,
            m.source,
            m.pub_status,
            m.status,
            m.status_override,
            m.description,
            {MANHWA_HEALTH_SQL}
            COUNT(c.id)           AS total_chapters,
            COUNT(p.completed_at) AS read_chapters,
            LEFT(MAX(c.released_at) FILTER (WHERE c.released_at ~ '^[0-9]{{4}}-[0-9]{{2}}-[0-9]{{2}}'), 10)
                                  AS latest_release
        FROM manhwa m
        LEFT JOIN chapter  c ON c.manhwa_id = m.id
        LEFT JOIN progress p ON p.chapter_id = c.id
        GROUP BY m.id
        ORDER BY m.updated_at DESC
        "#
    ))
    .fetch_all(pool)
    .await?;

    let mut manhwa_list = Vec::with_capacity(rows.len());
    for row in rows {
        let total: i64 = row.try_get("total_chapters")?;
        let read: i64 = row.try_get("read_chapters")?;
        let unread = (total - read).max(0) as u32;

        manhwa_list.push(Manhwa {
            id: row.try_get("id")?,
            title: row.try_get("title")?,
            cover_url: row.try_get("cover_url")?,
            source: row.try_get("source")?,
            pub_status: row.try_get("pub_status")?,
            status: Status::from_str(row.try_get("status")?),
            status_override: row.try_get::<bool, _>("status_override")?,
            description: row.try_get("description").unwrap_or(None),
            unread,
            total: total.max(0) as u32,
            latest_release: row.try_get("latest_release")?,
            last_error: row.try_get("last_error")?,
            failing_since: row.try_get("failing_since")?,
            chapter_conflict: row.try_get("chapter_conflict")?,
            linked_sources: row.try_get("linked_sources")?,
        });
    }

    Ok(manhwa_list)
}

pub async fn fetch_manhwa(pool: &PgPool, manhwa_id: i64) -> Result<Manhwa> {
    let row = sqlx::query(&format!(
        r#"
        SELECT
            m.id, m.title, m.cover_url, m.source,
            m.pub_status, m.status, m.status_override, m.description,
            {MANHWA_HEALTH_SQL}
            COUNT(c.id)           AS total_chapters,
            COUNT(p.completed_at) AS read_chapters,
            LEFT(MAX(c.released_at) FILTER (WHERE c.released_at ~ '^[0-9]{{4}}-[0-9]{{2}}-[0-9]{{2}}'), 10)
                                  AS latest_release
        FROM manhwa m
        LEFT JOIN chapter  c ON c.manhwa_id = m.id
        LEFT JOIN progress p ON p.chapter_id = c.id
        WHERE m.id = $1
        GROUP BY m.id
        "#
    ))
    .bind(manhwa_id)
    .fetch_one(pool)
    .await?;

    let total: i64 = row.try_get("total_chapters")?;
    let read: i64 = row.try_get("read_chapters")?;
    let unread = (total - read).max(0) as u32;

    Ok(Manhwa {
        id: row.try_get("id")?,
        title: row.try_get("title")?,
        cover_url: row.try_get("cover_url")?,
        source: row.try_get("source")?,
        pub_status: row.try_get("pub_status")?,
        status: Status::from_str(row.try_get("status")?),
        status_override: row.try_get::<bool, _>("status_override")?,
        description: row.try_get("description").unwrap_or(None),
        unread,
        total: total.max(0) as u32,
        latest_release: row.try_get("latest_release")?,
        last_error: row.try_get("last_error")?,
        failing_since: row.try_get("failing_since")?,
        chapter_conflict: row.try_get("chapter_conflict")?,
        linked_sources: row.try_get("linked_sources")?,
    })
}

pub async fn set_manhwa_status(
    pool: &PgPool,
    manhwa_id: i64,
    status: &Status,
    is_override: bool,
) -> Result<()> {
    sqlx::query(
        "UPDATE manhwa SET status = $1, status_override = $2, updated_at = now()
         WHERE id = $3",
    )
    .bind(status.as_str())
    .bind(is_override)
    .bind(manhwa_id)
    .execute(pool)
    .await?;

    Ok(())
}

/// Insert a new manhwa and all its chapters in a single transaction.
///
/// Returns the new manhwa row id.
/// Returns Err if a manhwa with the same source_url already exists.
pub async fn insert_manhwa_with_chapters(
    pool: &PgPool,
    series: &crate::scraper::SeriesData,
    source: &str,
) -> Result<i64> {
    let mut tx = pool.begin().await?;

    // Check for duplicate source_url
    let holder: Option<String> = sqlx::query_scalar(
        "SELECT m.title FROM manhwa m WHERE m.source_url = $1
         UNION ALL
         SELECT m.title FROM manhwa_alias a JOIN manhwa m ON m.id = a.manhwa_id
         WHERE a.source_url = $1
         LIMIT 1",
    )
    .bind(&series.source_url)
    .fetch_optional(&mut *tx)
    .await?;

    if let Some(holder) = holder {
        if holder == series.title {
            return Err(anyhow::anyhow!("Already in library: {}", series.title));
        }
        return Err(anyhow::anyhow!(
            "Already in library: {} (a source of {holder})",
            series.title
        ));
    }

    let row = sqlx::query(
        r#"
        INSERT INTO manhwa (title, source, source_url, cover_url, pub_status,
                            description, status, status_override, updated_at)
        VALUES ($1, $2, $3, $4, $5, $6, 'looked_into', FALSE, now())
        RETURNING id
        "#,
    )
    .bind(&series.title)
    .bind(source)
    .bind(&series.source_url)
    .bind(&series.cover_url)
    .bind(&series.pub_status)
    .bind(&series.description)
    .fetch_one(&mut *tx)
    .await?;

    let manhwa_id: i64 = row.try_get("id")?;
    let (chapters, note) =
        crate::scraper::resolve_collisions(series.chapters.clone(), &Default::default());
    set_conflict_conn(&mut tx, manhwa_id, note.as_deref()).await?;

    // Upsert all chapters within the same transaction. Chapters of a series
    // added by hand are already known: mark them announced.
    upsert_chapters_conn(&mut tx, manhwa_id, &chapters, true, None).await?;

    tx.commit().await?;
    Ok(manhwa_id)
}

/// Id of the library row with this exact source URL, its own or a linked
/// source's, if any.
pub async fn manhwa_id_by_source_url(pool: &PgPool, source_url: &str) -> Result<Option<i64>> {
    Ok(sqlx::query_scalar(
        "SELECT id FROM manhwa WHERE source_url = $1
             UNION ALL
             SELECT manhwa_id FROM manhwa_alias WHERE source_url = $1
             LIMIT 1",
    )
    .bind(source_url)
    .fetch_optional(pool)
    .await?)
}

/// Delete a manhwa and all associated chapters and progress records.
/// Relies on ON DELETE CASCADE (confirmed in schema).
pub async fn delete_manhwa(pool: &PgPool, manhwa_id: i64) -> Result<()> {
    sqlx::query("DELETE FROM manhwa WHERE id = $1")
        .bind(manhwa_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Clear the status override for a manhwa, re-enabling auto-computation.
/// Returns the recomputed status.
pub async fn clear_status_override(pool: &PgPool, manhwa_id: i64) -> Result<Status> {
    let mut tx = pool.begin().await?;
    sqlx::query("UPDATE manhwa SET status_override = FALSE, updated_at = now() WHERE id = $1")
        .bind(manhwa_id)
        .execute(&mut *tx)
        .await?;
    let status = recompute_status_conn(&mut tx, manhwa_id).await?;
    tx.commit().await?;
    Ok(status)
}

// ---------------------------------------------------------------------------
// Chapter queries
// ---------------------------------------------------------------------------

pub async fn fetch_chapters(pool: &PgPool, manhwa_id: i64) -> Result<Vec<Chapter>> {
    let rows = sqlx::query(
        r#"
        SELECT
            c.id, c.manhwa_id, c.number, c.title, c.url, c.released_at,
            COALESCE(c.source, m.source)           AS source,
            COALESCE(p.scrolled_pct, 0.0)         AS scroll_pct,
            (p.completed_at IS NOT NULL)           AS completed
        FROM chapter c
        JOIN manhwa m ON m.id = c.manhwa_id
        LEFT JOIN progress p ON p.chapter_id = c.id
        WHERE c.manhwa_id = $1
        ORDER BY c.number ASC
        "#,
    )
    .bind(manhwa_id)
    .fetch_all(pool)
    .await?;

    // Surface schema/type drift instead of silently substituting `id = 0`
    // (which would collide with every other unparseable row and corrupt
    // progress tracking).
    let chapters: Result<Vec<Chapter>> = rows
        .iter()
        .map(|row| -> Result<Chapter> {
            Ok(Chapter {
                id: row.try_get("id")?,
                manhwa_id: row.try_get("manhwa_id")?,
                number: row.try_get("number")?,
                title: row.try_get("title").unwrap_or(None),
                url: row.try_get("url")?,
                released_at: row.try_get("released_at").unwrap_or(None),
                source: row.try_get("source")?,
                scroll_pct: row.try_get("scroll_pct").unwrap_or(0.0),
                completed: row.try_get::<bool, _>("completed").unwrap_or(false),
            })
        })
        .collect();

    chapters
}

/// The series a chapter belongs to, or None for an unknown chapter id.
pub async fn chapter_manhwa_id(pool: &PgPool, chapter_id: i64) -> Result<Option<i64>> {
    Ok(
        sqlx::query_scalar("SELECT manhwa_id FROM chapter WHERE id = $1")
            .bind(chapter_id)
            .fetch_optional(pool)
            .await?,
    )
}

/// (series id, chapter number) for a chapter id.
pub async fn chapter_position(pool: &PgPool, chapter_id: i64) -> Result<Option<(i64, f64)>> {
    Ok(
        sqlx::query_as("SELECT manhwa_id, number FROM chapter WHERE id = $1")
            .bind(chapter_id)
            .fetch_optional(pool)
            .await?,
    )
}

/// (chapter's source, chapter URL) for a chapter id: what the image fetch needs.
pub async fn chapter_source(pool: &PgPool, chapter_id: i64) -> Result<Option<(String, String)>> {
    let row = sqlx::query(
        "SELECT COALESCE(c.source, m.source) AS source, c.url
         FROM chapter c JOIN manhwa m ON m.id = c.manhwa_id WHERE c.id = $1",
    )
    .bind(chapter_id)
    .fetch_optional(pool)
    .await?;
    row.map(|r| Ok((r.try_get("source")?, r.try_get("url")?)))
        .transpose()
}

// ---------------------------------------------------------------------------
// Chapter upsert (coordinator writes)
// ---------------------------------------------------------------------------

/// number bits -> stored URL, for resolve_collisions.
/// Only the rows `owner` wrote count (None = the series' own source).
async fn stored_urls_conn(
    conn: &mut PgConnection,
    manhwa_id: i64,
    owner: Option<&str>,
) -> Result<std::collections::HashMap<u64, String>> {
    let rows = sqlx::query(
        "SELECT number, url FROM chapter WHERE manhwa_id = $1 AND source IS NOT DISTINCT FROM $2",
    )
    .bind(manhwa_id)
    .bind(owner)
    .fetch_all(&mut *conn)
    .await?;
    let mut map = std::collections::HashMap::with_capacity(rows.len());
    for r in rows {
        let n: f64 = r.try_get("number")?;
        map.insert(n.to_bits(), r.try_get::<String, _>("url")?);
    }
    Ok(map)
}

async fn set_conflict_conn(
    conn: &mut PgConnection,
    manhwa_id: i64,
    note: Option<&str>,
) -> Result<()> {
    sqlx::query("UPDATE manhwa SET chapter_conflict = $1 WHERE id = $2")
        .bind(note)
        .bind(manhwa_id)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Upsert a batch inside the caller's transaction, in one statement. Returns
/// how many rows were newly inserted (`xmax = 0` is true only for the INSERT
/// path of an upsert). Rows whose title, url and released_at are unchanged are
/// not rewritten. New rows start with notified_at NULL, or now() when
/// `announced`; updates never touch notified_at.
///
/// `owner` is the source the chapters came from (None = the series' own).
/// A number already stored from another source is left alone: whichever
/// source published a chapter first keeps it, with its read mark.
async fn upsert_chapters_conn(
    conn: &mut PgConnection,
    manhwa_id: i64,
    chapters: &[crate::scraper::ChapterData],
    announced: bool,
    owner: Option<&str>,
) -> Result<usize> {
    let chapters = last_per_number(chapters);
    if chapters.is_empty() {
        return Ok(0);
    }
    let numbers: Vec<f64> = chapters.iter().map(|c| c.number).collect();
    let titles: Vec<Option<String>> = chapters.iter().map(|c| c.title.clone()).collect();
    let urls: Vec<String> = chapters.iter().map(|c| c.url.clone()).collect();
    let released: Vec<Option<String>> = chapters.iter().map(|c| c.released_at.clone()).collect();
    let new: Vec<bool> = sqlx::query_scalar(
        r#"
        INSERT INTO chapter (manhwa_id, number, title, url, released_at, notified_at, source)
        SELECT $1, u.number, u.title, u.url, u.released_at,
               CASE WHEN $6 THEN now() END, $7
        FROM UNNEST($2::float8[], $3::text[], $4::text[], $5::text[])
             AS u(number, title, url, released_at)
        ON CONFLICT (manhwa_id, number) DO UPDATE SET
            title       = excluded.title,
            url         = excluded.url,
            released_at = excluded.released_at
        WHERE chapter.source IS NOT DISTINCT FROM excluded.source
          AND (chapter.title, chapter.url, chapter.released_at)
              IS DISTINCT FROM (excluded.title, excluded.url, excluded.released_at)
        RETURNING (xmax = 0)
        "#,
    )
    .bind(manhwa_id)
    .bind(&numbers)
    .bind(&titles)
    .bind(&urls)
    .bind(&released)
    .bind(announced)
    .bind(owner)
    .fetch_all(&mut *conn)
    .await?;
    Ok(new.into_iter().filter(|&n| n).count())
}

/// One chapter per number as Postgres compares them (0.0 = -0.0, NaN = NaN),
/// the last one winning, as row-by-row upserts would leave it. A single
/// INSERT .. ON CONFLICT DO UPDATE fails if two of its rows hit the same key.
fn last_per_number(chapters: &[crate::scraper::ChapterData]) -> Vec<&crate::scraper::ChapterData> {
    fn key(n: f64) -> u64 {
        if n == 0.0 {
            0
        } else if n.is_nan() {
            f64::NAN.to_bits()
        } else {
            n.to_bits()
        }
    }
    let mut pos: std::collections::HashMap<u64, usize> = std::collections::HashMap::new();
    let mut out: Vec<&crate::scraper::ChapterData> = Vec::with_capacity(chapters.len());
    for c in chapters {
        match pos.get(&key(c.number)) {
            Some(&i) => out[i] = c,
            None => {
                pos.insert(key(c.number), out.len());
                out.push(c);
            }
        }
    }
    out
}

/// One poll result for one series, atomically: chapters (number collisions
/// resolved in favour of the stored chapter), pub_status, the conflict note
/// and the status recompute (only when something it depends on changed). A
/// crash mid-way leaves nothing half-written (SCAN.md risks 1 and 3).
/// `RowNotFound` when the series is gone.
async fn apply_poll_result_noted(
    pool: &PgPool,
    manhwa_id: i64,
    series: &crate::scraper::SeriesData,
) -> Result<(usize, Option<String>)> {
    let mut tx = pool.begin().await?;
    // Compared under the row lock, so a concurrent poll's change is seen.
    let old_pub_status: String =
        sqlx::query_scalar("SELECT pub_status FROM manhwa WHERE id = $1 FOR UPDATE")
            .bind(manhwa_id)
            .fetch_one(&mut *tx)
            .await?;
    let stored = stored_urls_conn(&mut tx, manhwa_id, None).await?;
    let (chapters, note) = crate::scraper::resolve_collisions(series.chapters.clone(), &stored);
    let inserted = upsert_chapters_conn(&mut tx, manhwa_id, &chapters, false, None).await?;
    set_conflict_conn(&mut tx, manhwa_id, note.as_deref()).await?;
    // Follow a source-side move (Asura reports its post-redirect URL), so the
    // stored URL doesn't depend on the redirect chain staying alive. Skipped
    // when another library row already holds the new URL (UNIQUE).
    sqlx::query(
        r#"
        UPDATE manhwa SET source_url = $1
        WHERE id = $2 AND source_url <> $1
          AND NOT EXISTS (SELECT 1 FROM manhwa WHERE source_url = $1)
          AND NOT EXISTS (SELECT 1 FROM manhwa_alias WHERE source_url = $1)
        "#,
    )
    .bind(&series.source_url)
    .bind(manhwa_id)
    .execute(&mut *tx)
    .await?;
    let pub_changed = series.pub_status != old_pub_status;
    if pub_changed {
        update_pub_status_conn(&mut tx, manhwa_id, &series.pub_status).await?;
    }
    if inserted > 0 || pub_changed {
        recompute_status_conn(&mut tx, manhwa_id).await?;
    }
    // The poll worked: clear any failure streak.
    sqlx::query(
        "UPDATE manhwa SET last_ok_at = now(), last_error = NULL, failing_since = NULL WHERE id = $1",
    )
    .bind(manhwa_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok((inserted, note))
}

/// `apply_poll_result_noted` without the note.
#[cfg(test)]
async fn apply_poll_result(
    pool: &PgPool,
    manhwa_id: i64,
    series: &crate::scraper::SeriesData,
) -> Result<usize> {
    Ok(apply_poll_result_noted(pool, manhwa_id, series).await?.0)
}

/// Longest stored poll error, in characters.
const MAX_POLL_ERROR_CHARS: usize = 300;

/// A poll of this series failed: keep the error (truncated) and the start
/// of the failure streak, so Detail/Library can show "failing since".
async fn record_poll_failure(pool: &PgPool, manhwa_id: i64, err: &str) -> Result<()> {
    let err: String = err.chars().take(MAX_POLL_ERROR_CHARS).collect();
    sqlx::query(
        "UPDATE manhwa SET last_error = $1, failing_since = COALESCE(failing_since, now()) WHERE id = $2",
    )
    .bind(err)
    .bind(manhwa_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Claim every chapter no notifying poller has announced yet, in one statement
/// (row locks make concurrent claims disjoint). Returns (series id, title, count) for the
/// claimed chapters the user has not started; started/read ones are claimed
/// silently. Only notifying pollers call this - never the TUI's quiet poller.
/// Claim precedes the push: a failed push is not retried (at-most-once).
/// Rows are locked in id order and locked ones skipped, so a concurrent poll
/// transaction cannot deadlock with the claim.
pub async fn claim_unnotified(pool: &PgPool) -> Result<Vec<Claimed>> {
    let rows = sqlx::query(
        r#"
        WITH c AS (
            SELECT id FROM chapter WHERE notified_at IS NULL ORDER BY id FOR UPDATE SKIP LOCKED
        ),
        claimed AS (
            UPDATE chapter SET notified_at = now()
            FROM c WHERE chapter.id = c.id
            RETURNING chapter.id, chapter.manhwa_id
        )
        SELECT m.id, m.title, COUNT(*) AS n
        FROM claimed c
        JOIN manhwa m ON m.id = c.manhwa_id
        WHERE NOT EXISTS (SELECT 1 FROM progress p WHERE p.chapter_id = c.id)
        GROUP BY m.id, m.title
        ORDER BY m.title
        "#,
    )
    .fetch_all(pool)
    .await?;
    rows.iter()
        .map(|r| {
            Ok(Claimed {
                manhwa_id: r.try_get("id")?,
                title: r.try_get("title")?,
                chapters: r.try_get("n")?,
            })
        })
        .collect()
}

/// One series with freshly claimed, unstarted chapters (see [`claim_unnotified`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claimed {
    pub manhwa_id: i64,
    pub title: String,
    pub chapters: i64,
}

// ---------------------------------------------------------------------------
// Progress queries
// ---------------------------------------------------------------------------

async fn start_chapter_conn(conn: &mut PgConnection, chapter_id: i64) -> Result<()> {
    sqlx::query(
        r#"
        INSERT INTO progress (chapter_id, started_at, scrolled_pct)
        VALUES ($1, now(), 0.0)
        ON CONFLICT(chapter_id) DO NOTHING
        "#,
    )
    .bind(chapter_id)
    .execute(&mut *conn)
    .await?;

    Ok(())
}

/// Mark all chapters for a manhwa as read (insert progress rows with completed_at).
/// Used when the user sets status to "Up to Date".
pub async fn mark_all_chapters_read(pool: &PgPool, manhwa_id: i64) -> Result<()> {
    sqlx::query(
        r#"
        INSERT INTO progress (chapter_id, started_at, scrolled_pct, completed_at)
        SELECT c.id, now(), 1.0, now()
        FROM chapter c
        WHERE c.manhwa_id = $1
          AND c.id NOT IN (SELECT chapter_id FROM progress WHERE completed_at IS NOT NULL)
        ON CONFLICT(chapter_id) DO UPDATE SET
            scrolled_pct = 1.0,
            completed_at = COALESCE(progress.completed_at, now())
        "#,
    )
    .bind(manhwa_id)
    .execute(pool)
    .await?;

    Ok(())
}

/// Mark every chapter numbered `<= through` read and recompute the series'
/// status. Returns how many chapters became read, and the new status.
pub async fn read_through(pool: &PgPool, manhwa_id: i64, through: f64) -> Result<(u64, Status)> {
    let mut tx = pool.begin().await?;
    let done = mark_read_through_conn(&mut tx, manhwa_id, through).await?;
    let status = recompute_status_conn(&mut tx, manhwa_id).await?;
    tx.commit().await?;
    Ok((done, status))
}

/// A chapter marked read: whether this call completed it, and the series'
/// recomputed status.
#[derive(Debug, Clone, PartialEq)]
pub struct MarkedRead {
    pub newly_read: bool,
    pub status: Status,
}

/// Mark a chapter read (starting it if needed) and recompute its series'
/// status, in one transaction. `RowNotFound` when the chapter is gone.
pub async fn mark_read(pool: &PgPool, chapter_id: i64) -> Result<MarkedRead> {
    let mut tx = pool.begin().await?;
    let manhwa_id = chapter_series(&mut tx, chapter_id).await?;
    start_chapter_conn(&mut tx, chapter_id).await?;
    let newly_read = update_scroll_conn(&mut tx, chapter_id, 1.0).await?;
    let status = recompute_status_conn(&mut tx, manhwa_id).await?;
    tx.commit().await?;
    Ok(MarkedRead { newly_read, status })
}

/// Undo a chapter's completion and recompute its series' status, in one
/// transaction. `RowNotFound` when the chapter is gone.
pub async fn mark_unread(pool: &PgPool, chapter_id: i64) -> Result<Status> {
    let mut tx = pool.begin().await?;
    let manhwa_id = chapter_series(&mut tx, chapter_id).await?;
    mark_chapter_unread_conn(&mut tx, chapter_id).await?;
    let status = recompute_status_conn(&mut tx, manhwa_id).await?;
    tx.commit().await?;
    Ok(status)
}

/// Start a chapter (a progress row at 0%); a no-op when already started.
pub async fn start_chapter(pool: &PgPool, chapter_id: i64) -> Result<()> {
    start_chapter_conn(&mut *pool.acquire().await?, chapter_id).await
}

#[cfg(test)]
async fn update_scroll(pool: &PgPool, chapter_id: i64, pct: f64) -> Result<bool> {
    update_scroll_conn(&mut *pool.acquire().await?, chapter_id, pct).await
}

#[cfg(test)]
async fn mark_read_through(pool: &PgPool, manhwa_id: i64, through: f64) -> Result<u64> {
    mark_read_through_conn(&mut *pool.acquire().await?, manhwa_id, through).await
}

async fn chapter_series(conn: &mut PgConnection, chapter_id: i64) -> Result<i64> {
    Ok(
        sqlx::query_scalar("SELECT manhwa_id FROM chapter WHERE id = $1")
            .bind(chapter_id)
            .fetch_one(conn)
            .await?,
    )
}

/// Mark every chapter numbered `<= through` read. Returns how many chapters
/// became read.
async fn mark_read_through_conn(
    conn: &mut PgConnection,
    manhwa_id: i64,
    through: f64,
) -> Result<u64> {
    let done = sqlx::query(
        r#"
        INSERT INTO progress (chapter_id, started_at, scrolled_pct, completed_at)
        SELECT c.id, now(), 1.0, now()
        FROM chapter c
        WHERE c.manhwa_id = $1 AND c.number <= $2
        ON CONFLICT(chapter_id) DO UPDATE SET
            scrolled_pct = 1.0,
            completed_at = COALESCE(progress.completed_at, now())
        WHERE progress.completed_at IS NULL
        "#,
    )
    .bind(manhwa_id)
    .bind(through)
    .execute(&mut *conn)
    .await?;
    Ok(done.rows_affected())
}

/// Update scroll progress. Returns true if this call newly completed the chapter.
async fn update_scroll_conn(conn: &mut PgConnection, chapter_id: i64, pct: f64) -> Result<bool> {
    let pct = pct.clamp(0.0, 1.0);

    // Check if it was already completed before this update
    let was_completed: bool =
        sqlx::query("SELECT completed_at IS NOT NULL FROM progress WHERE chapter_id = $1")
            .bind(chapter_id)
            .fetch_optional(&mut *conn)
            .await?
            .map(|r| r.try_get::<bool, _>(0).unwrap_or(false))
            .unwrap_or(false);

    sqlx::query(
        r#"
        UPDATE progress
        SET scrolled_pct = GREATEST(scrolled_pct, $1),
            completed_at = COALESCE(completed_at, CASE WHEN $1 >= 1.0 THEN now() END)
        WHERE chapter_id = $2
        "#,
    )
    .bind(pct)
    .bind(chapter_id)
    .execute(&mut *conn)
    .await?;

    // Newly completed = pct hit 1.0 AND wasn't completed before
    Ok(pct >= 1.0 && !was_completed)
}

/// Undo a chapter's completion (the Detail screen's mark-unread); the
/// progress row itself stays.
async fn mark_chapter_unread_conn(conn: &mut PgConnection, chapter_id: i64) -> Result<()> {
    sqlx::query(
        "UPDATE progress SET completed_at = NULL, scrolled_pct = 0.0 WHERE chapter_id = $1",
    )
    .bind(chapter_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Refresh stored title/cover/pub_status/description from a freshly scraped
/// SeriesData. Used by the "refresh metadata" action on the detail screen.
pub async fn update_manhwa_metadata(
    pool: &PgPool,
    manhwa_id: i64,
    series: &crate::scraper::SeriesData,
) -> Result<()> {
    sqlx::query(
        r#"
        UPDATE manhwa
        SET title       = COALESCE(NULLIF($1, ''), title),
            cover_url   = COALESCE($2, cover_url),
            pub_status  = $3,
            description = COALESCE($4, description),
            updated_at  = now()
        WHERE id = $5
        "#,
    )
    .bind(&series.title)
    .bind(&series.cover_url)
    .bind(&series.pub_status)
    .bind(&series.description)
    .bind(manhwa_id)
    .execute(pool)
    .await?;
    Ok(())
}

pub(crate) async fn update_pub_status_conn(
    conn: &mut PgConnection,
    manhwa_id: i64,
    pub_status: &str,
) -> Result<()> {
    sqlx::query("UPDATE manhwa SET pub_status = $1, updated_at = now() WHERE id = $2")
        .bind(pub_status)
        .bind(manhwa_id)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// "Looked into" means the user has not yet read a meaningful sample: fewer
/// than five chapters read, or fewer than all of them when the series has
/// fewer than five. An empty series has nothing to be up to date with.
pub(crate) fn looked_into(read: i64, total: i64) -> bool {
    total == 0 || read < total.min(5)
}

/// Apply a status chosen in the picker. Up to date marks every chapter read
/// and writes that status explicitly (no override: later chapters resume
/// auto-tracking); any other status is a manual override.
pub async fn apply_picker_status(pool: &PgPool, manhwa_id: i64, chosen: &Status) -> Result<()> {
    if *chosen == Status::UpToDate {
        mark_all_chapters_read(pool, manhwa_id).await?;
        set_manhwa_status(pool, manhwa_id, chosen, false).await
    } else {
        set_manhwa_status(pool, manhwa_id, chosen, true).await
    }
}

/// Recompute and persist status for a manhwa (mirrors Python's apply_computed_status).
pub async fn recompute_status(pool: &PgPool, manhwa_id: i64) -> Result<Status> {
    let mut conn = pool.acquire().await?;
    recompute_status_conn(&mut conn, manhwa_id).await
}

pub(crate) async fn recompute_status_conn(
    conn: &mut PgConnection,
    manhwa_id: i64,
) -> Result<Status> {
    let row = sqlx::query(
        r#"
        SELECT
            COUNT(c.id)                    AS total,
            COUNT(p.completed_at)          AS read,
            COUNT(c.id) - COUNT(p.completed_at) AS unread,
            m.pub_status,
            m.status_override
        FROM manhwa m
        LEFT JOIN chapter  c ON c.manhwa_id = m.id
        LEFT JOIN progress p ON p.chapter_id = c.id
        WHERE m.id = $1
        GROUP BY m.id
        "#,
    )
    .bind(manhwa_id)
    .fetch_one(&mut *conn)
    .await?;

    let status_override: bool = row.try_get("status_override")?;
    if status_override {
        // User has manually set status — don't touch it
        let current = sqlx::query("SELECT status FROM manhwa WHERE id = $1")
            .bind(manhwa_id)
            .fetch_one(&mut *conn)
            .await?;
        return Ok(Status::from_str(current.try_get("status")?));
    }

    let read: i64 = row.try_get("read")?;
    let unread: i64 = row.try_get("unread")?;
    let pub_st: &str = row.try_get("pub_status")?;

    let total: i64 = row.try_get("total")?;
    let status = if looked_into(read, total) {
        Status::LookedInto
    } else if unread > 0 {
        Status::Reading
    } else if pub_st == "completed" {
        Status::Completed
    } else if pub_st == "hiatus" {
        Status::Paused
    } else {
        Status::UpToDate
    };

    sqlx::query("UPDATE manhwa SET status = $1, updated_at = now() WHERE id = $2")
        .bind(status.as_str())
        .bind(manhwa_id)
        .execute(&mut *conn)
        .await?;

    Ok(status)
}

// ---------------------------------------------------------------------------
// Discovery queries
// ---------------------------------------------------------------------------

/// SQL twin of `scraper::asura::slug_key` over a `source_url` column: last
/// path segment, trailing `/` ignored, `-hash8` suffix stripped.
const ASURA_SLUG_SQL: &str = r"regexp_replace(regexp_replace(rtrim(regexp_replace(source_url, '[?#].*$', ''), '/'), '^.*/', ''), '-[0-9a-f]{8}$', '')";

/// Insert a discovered entry if not already known in either library or
/// discoveries. Returns true if a new row was inserted.
pub async fn upsert_discovery(
    pool: &PgPool,
    source: &str,
    source_url: &str,
    title: &str,
    cover_url: Option<&str>,
    chapter_number: Option<f64>,
    released_at: Option<&str>,
) -> Result<bool> {
    // Asura rotates the -hash8 suffix (and has moved hosts), so its series
    // are matched by slug; other sources by exact URL.
    let slug: Option<String> = (source == "asura")
        .then(|| crate::scraper::asura::slug_key(source_url))
        .filter(|k| !k.is_empty());

    // Skip if already in library
    let in_lib: bool = sqlx::query_scalar(&format!(
        "SELECT EXISTS(SELECT 1 FROM \
           (SELECT source, source_url FROM manhwa \
            UNION ALL SELECT source, source_url FROM manhwa_alias) lib \
           WHERE source_url = $1 \
           OR ($2::text IS NOT NULL AND source = 'asura' AND {ASURA_SLUG_SQL} = $2))"
    ))
    .bind(source_url)
    .bind(&slug)
    .fetch_one(pool)
    .await?;
    if in_lib {
        return Ok(false);
    }

    // Known under another hash: move that row to the current URL, keeping
    // its dismissed flag, instead of surfacing the series again.
    if let Some(slug) = &slug {
        let moved = sqlx::query(&format!(
            r#"
            UPDATE discovered_manhwa SET
                source_url     = $1,
                title          = $3,
                cover_url      = COALESCE($4, cover_url),
                chapter_number = COALESCE($5, chapter_number),
                released_at    = COALESCE($6, released_at)
            WHERE id = (
                SELECT id FROM discovered_manhwa
                WHERE source = 'asura' AND {ASURA_SLUG_SQL} = $2 AND source_url <> $1
                ORDER BY id LIMIT 1
            )
              AND NOT EXISTS (SELECT 1 FROM discovered_manhwa WHERE source_url = $1)
            "#
        ))
        .bind(source_url)
        .bind(slug)
        .bind(title)
        .bind(cover_url)
        .bind(chapter_number)
        .bind(released_at)
        .execute(pool)
        .await?;
        if moved.rows_affected() > 0 {
            return Ok(false);
        }
    }

    // xmax = 0 only on a freshly inserted row, so RETURNING tells INSERT from
    // the ON CONFLICT UPDATE path in a single round trip.
    let inserted: bool = sqlx::query_scalar(
        r#"
        INSERT INTO discovered_manhwa
            (source, source_url, title, cover_url, chapter_number, released_at)
        VALUES ($1, $2, $3, $4, $5, $6)
        ON CONFLICT(source_url) DO UPDATE SET
            title          = excluded.title,
            cover_url      = COALESCE(excluded.cover_url, discovered_manhwa.cover_url),
            chapter_number = COALESCE(excluded.chapter_number, discovered_manhwa.chapter_number),
            released_at    = COALESCE(excluded.released_at, discovered_manhwa.released_at)
        RETURNING (xmax = 0) AS inserted
        "#,
    )
    .bind(source)
    .bind(source_url)
    .bind(title)
    .bind(cover_url)
    .bind(chapter_number)
    .bind(released_at)
    .fetch_one(pool)
    .await?;

    Ok(inserted)
}

/// Fetch all undismissed discoveries, newest first.
pub async fn fetch_discoveries(pool: &PgPool) -> Result<Vec<Discovery>> {
    let rows = sqlx::query(
        r#"
        SELECT id, source, source_url, title, cover_url,
               chapter_number, released_at, first_seen_at::text AS first_seen_at
        FROM discovered_manhwa
        WHERE dismissed = FALSE
        ORDER BY discovered_manhwa.first_seen_at DESC, id DESC
        "#,
    )
    .fetch_all(pool)
    .await?;

    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        out.push(Discovery {
            id: row.try_get("id")?,
            source: row.try_get("source")?,
            source_url: row.try_get("source_url")?,
            title: row.try_get("title")?,
            cover_url: row.try_get("cover_url")?,
            chapter_number: row.try_get("chapter_number")?,
            released_at: row.try_get("released_at")?,
            first_seen_at: row.try_get("first_seen_at")?,
        });
    }
    Ok(out)
}

/// Mark a discovery as dismissed (soft delete — kept so we don't re-surface it).
pub async fn dismiss_discovery(pool: &PgPool, id: i64) -> Result<()> {
    sqlx::query("UPDATE discovered_manhwa SET dismissed = TRUE WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Remove a discovery outright (called after the user adds it to the library
/// so the row in `manhwa` becomes the canonical entry).
pub async fn delete_discovery(pool: &PgPool, id: i64) -> Result<()> {
    sqlx::query("DELETE FROM discovered_manhwa WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Read a value from the discovery_meta key/value table.
pub async fn get_discovery_meta(pool: &PgPool, key: &str) -> Result<Option<String>> {
    let row = sqlx::query("SELECT value FROM discovery_meta WHERE key = $1")
        .bind(key)
        .fetch_optional(pool)
        .await?;
    Ok(row.and_then(|r| r.try_get("value").ok()))
}

/// Write a value to the discovery_meta key/value table.
pub async fn set_discovery_meta(pool: &PgPool, key: &str, value: &str) -> Result<()> {
    sqlx::query(
        r#"
        INSERT INTO discovery_meta (key, value) VALUES ($1, $2)
        ON CONFLICT(key) DO UPDATE SET value = excluded.value
        "#,
    )
    .bind(key)
    .bind(value)
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::scraper::{ChapterData, SeriesData};
    use std::sync::atomic::{AtomicUsize, Ordering};

    static N: AtomicUsize = AtomicUsize::new(0);

    /// A migrated pool on a fresh database, or None (test skipped) when
    /// MRM_TEST_DATABASE_URL is unset. Run via scripts/with-test-pg.
    pub(crate) async fn test_pool() -> Option<PgPool> {
        let base = std::env::var("MRM_TEST_DATABASE_URL").ok()?;
        let admin = PgPool::connect(&base).await.expect("connect test cluster");
        let name = format!(
            "mrm_t_{}_{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        );
        sqlx::query(&format!("CREATE DATABASE {name}"))
            .execute(&admin)
            .await
            .unwrap();
        let url = base.replacen("/mrm_test", &format!("/{name}"), 1);
        Some(open_db(&url).await.expect("open_db"))
    }

    pub(crate) fn series(n: usize, url: &str) -> SeriesData {
        SeriesData {
            title: format!("Series {url}"),
            cover_url: None,
            source_url: url.to_string(),
            pub_status: "ongoing".into(),
            description: None,
            chapters: (1..=n).map(|i| ch(i as f64, url)).collect(),
        }
    }

    pub(crate) fn ch(num: f64, url: &str) -> ChapterData {
        ChapterData {
            number: num,
            title: None,
            url: format!("{url}/ch/{num}"),
            released_at: Some("2026-11-05".into()),
        }
    }

    macro_rules! pool_or_skip {
        () => {
            match test_pool().await {
                Some(p) => p,
                None => {
                    eprintln!("skipped: MRM_TEST_DATABASE_URL unset");
                    return;
                }
            }
        };
    }

    #[tokio::test]
    async fn open_db_is_idempotent() {
        let pool = pool_or_skip!();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM information_schema.tables WHERE table_schema = 'public' AND table_name <> '_sqlx_migrations'")
            .fetch_one(&pool).await.unwrap();
        assert_eq!(n, 6);
    }

    #[tokio::test]
    async fn latest_release_is_the_newest_dated_chapter() {
        let pool = pool_or_skip!();
        let mut s = series(3, "https://x/dated");
        s.chapters[0].released_at = Some("2026-10-30".into());
        s.chapters[1].released_at = Some("2026-11-02T08:00:00Z".into());
        // Not a date: must not win the text comparison.
        s.chapters[2].released_at = Some("yesterday".into());
        let dated = insert_manhwa_with_chapters(&pool, &s, "mangadex")
            .await
            .unwrap();

        let mut u = series(1, "https://x/undated");
        u.chapters[0].released_at = None;
        let undated = insert_manhwa_with_chapters(&pool, &u, "mangadex")
            .await
            .unwrap();

        let m = fetch_manhwa(&pool, dated).await.unwrap();
        assert_eq!(m.latest_release.as_deref(), Some("2026-11-02"));
        assert_eq!(
            fetch_manhwa(&pool, undated).await.unwrap().latest_release,
            None
        );
        let all = fetch_all_manhwa(&pool).await.unwrap();
        let listed = all.iter().find(|x| x.id == dated).unwrap();
        assert_eq!(listed.latest_release.as_deref(), Some("2026-11-02"));
    }

    #[tokio::test]
    async fn insert_and_fetch_manhwa() {
        let pool = pool_or_skip!();
        let id = insert_manhwa_with_chapters(&pool, &series(3, "https://x/a"), "mangadex")
            .await
            .unwrap();
        let all = fetch_all_manhwa(&pool).await.unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].id, id);
        assert_eq!(all[0].unread, 3);
        assert!(!all[0].status_override);
        let chs = fetch_chapters(&pool, id).await.unwrap();
        assert_eq!(
            chs.iter().map(|c| c.number).collect::<Vec<_>>(),
            vec![1.0, 2.0, 3.0]
        );
        assert!(chs.iter().all(|c| !c.completed));
        assert!(
            insert_manhwa_with_chapters(&pool, &series(3, "https://x/a"), "mangadex")
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn progress_and_status() {
        let pool = pool_or_skip!();
        let id = insert_manhwa_with_chapters(&pool, &series(6, "https://x/b"), "mangadex")
            .await
            .unwrap();
        let chs = fetch_chapters(&pool, id).await.unwrap();
        for c in &chs[..5] {
            start_chapter(&pool, c.id).await.unwrap();
            assert!(update_scroll(&pool, c.id, 1.0).await.unwrap());
        }
        assert_eq!(recompute_status(&pool, id).await.unwrap(), Status::Reading);
        start_chapter(&pool, chs[5].id).await.unwrap();
        update_scroll(&pool, chs[5].id, 0.8).await.unwrap();
        update_scroll(&pool, chs[5].id, 0.5).await.unwrap();
        let pct: f64 =
            sqlx::query_scalar("SELECT scrolled_pct FROM progress WHERE chapter_id = $1")
                .bind(chs[5].id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(pct, 0.8);
        assert!(update_scroll(&pool, chs[5].id, 1.0).await.unwrap());
        assert!(!update_scroll(&pool, chs[5].id, 1.0).await.unwrap());
        assert_eq!(recompute_status(&pool, id).await.unwrap(), Status::UpToDate);
        let mut done = series(6, "https://x/b");
        done.pub_status = "completed".into();
        apply_poll_result(&pool, id, &done).await.unwrap();
        assert_eq!(
            recompute_status(&pool, id).await.unwrap(),
            Status::Completed
        );
        set_manhwa_status(&pool, id, &Status::Dropped, true)
            .await
            .unwrap();
        assert_eq!(recompute_status(&pool, id).await.unwrap(), Status::Dropped);
    }

    #[test]
    fn looked_into_rule() {
        assert!(looked_into(0, 0));
        assert!(looked_into(0, 3));
        assert!(!looked_into(3, 3));
        assert!(looked_into(3, 10));
        assert!(!looked_into(5, 10));
        assert!(!looked_into(4, 4));
    }

    #[tokio::test]
    async fn short_series_fully_read_is_up_to_date() {
        let pool = pool_or_skip!();
        let id = insert_manhwa_with_chapters(&pool, &series(3, "https://x/short"), "mangadex")
            .await
            .unwrap();
        assert_eq!(
            recompute_status(&pool, id).await.unwrap(),
            Status::LookedInto
        );
        mark_all_chapters_read(&pool, id).await.unwrap();
        assert_eq!(recompute_status(&pool, id).await.unwrap(), Status::UpToDate);
    }

    #[tokio::test]
    async fn long_series_with_three_read_is_looked_into() {
        let pool = pool_or_skip!();
        let id = insert_manhwa_with_chapters(&pool, &series(10, "https://x/long"), "mangadex")
            .await
            .unwrap();
        let chs = fetch_chapters(&pool, id).await.unwrap();
        for c in &chs[..3] {
            start_chapter(&pool, c.id).await.unwrap();
            update_scroll(&pool, c.id, 1.0).await.unwrap();
        }
        assert_eq!(
            recompute_status(&pool, id).await.unwrap(),
            Status::LookedInto
        );
    }

    #[tokio::test]
    async fn picker_up_to_date_sticks_even_for_completed_series() {
        let pool = pool_or_skip!();
        let mut s = series(3, "https://x/pick");
        s.pub_status = "completed".into();
        let id = insert_manhwa_with_chapters(&pool, &s, "mangadex")
            .await
            .unwrap();
        apply_picker_status(&pool, id, &Status::UpToDate)
            .await
            .unwrap();
        let m = fetch_manhwa(&pool, id).await.unwrap();
        assert_eq!(m.status, Status::UpToDate);
        assert_eq!(m.unread, 0);
        assert!(!m.status_override);
        apply_picker_status(&pool, id, &Status::Dropped)
            .await
            .unwrap();
        let m = fetch_manhwa(&pool, id).await.unwrap();
        assert_eq!(m.status, Status::Dropped);
        assert!(m.status_override);
    }

    #[tokio::test]
    async fn mark_all_read_and_delete_cascades() {
        let pool = pool_or_skip!();
        let id = insert_manhwa_with_chapters(&pool, &series(4, "https://x/c"), "mangadex")
            .await
            .unwrap();
        mark_all_chapters_read(&pool, id).await.unwrap();
        assert_eq!(fetch_manhwa(&pool, id).await.unwrap().unread, 0);
        delete_manhwa(&pool, id).await.unwrap();
        let left: i64 = sqlx::query_scalar(
            "SELECT (SELECT COUNT(*) FROM chapter) + (SELECT COUNT(*) FROM progress)",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(left, 0);
    }

    #[tokio::test]
    async fn discovery_novelty_and_dismiss() {
        let pool = pool_or_skip!();
        assert!(
            upsert_discovery(&pool, "asura", "https://x/d", "D", None, Some(3.0), None)
                .await
                .unwrap()
        );
        assert!(!upsert_discovery(
            &pool,
            "asura",
            "https://x/d",
            "D",
            Some("c.jpg"),
            None,
            None
        )
        .await
        .unwrap());
        let d = fetch_discoveries(&pool).await.unwrap();
        assert_eq!(
            (d.len(), d[0].cover_url.as_deref(), d[0].chapter_number),
            (1, Some("c.jpg"), Some(3.0))
        );
        insert_manhwa_with_chapters(&pool, &series(1, "https://x/e"), "asura")
            .await
            .unwrap();
        assert!(
            !upsert_discovery(&pool, "asura", "https://x/e", "E", None, None, None)
                .await
                .unwrap()
        );
        dismiss_discovery(&pool, d[0].id).await.unwrap();
        assert!(fetch_discoveries(&pool).await.unwrap().is_empty());
        set_discovery_meta(&pool, "k", "v1").await.unwrap();
        set_discovery_meta(&pool, "k", "v2").await.unwrap();
        assert_eq!(
            get_discovery_meta(&pool, "k").await.unwrap().as_deref(),
            Some("v2")
        );
    }

    #[tokio::test]
    async fn poll_counts_only_inserts() {
        let pool = pool_or_skip!();
        let mut s = series(3, "https://x/p");
        let id = insert_manhwa_with_chapters(&pool, &s, "mangadex")
            .await
            .unwrap();
        s.chapters.push(ch(4.0, "https://x/p"));
        assert_eq!(apply_poll_result(&pool, id, &s).await.unwrap(), 1);
        assert_eq!(apply_poll_result(&pool, id, &s).await.unwrap(), 0);
        s.pub_status = "completed".into();
        apply_poll_result(&pool, id, &s).await.unwrap();
        assert_eq!(
            fetch_manhwa(&pool, id).await.unwrap().pub_status,
            "completed"
        );
    }

    /// (number, ctid, notified) per chapter: ctid moves when a row is rewritten.
    async fn chapter_rows(pool: &PgPool, id: i64) -> Vec<(f64, String, bool)> {
        sqlx::query_as(
            "SELECT number, ctid::text, notified_at IS NOT NULL FROM chapter \
             WHERE manhwa_id = $1 ORDER BY number",
        )
        .bind(id)
        .fetch_all(pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn poll_upsert_counts_inserts_and_leaves_unchanged_rows_alone() {
        let pool = pool_or_skip!();
        let mut s = series(4, "https://x/batch");
        let id = insert_manhwa_with_chapters(&pool, &s, "mangadex")
            .await
            .unwrap();
        let before = chapter_rows(&pool, id).await;
        assert!(before.iter().all(|r| r.2), "added chapters start announced");

        // Same data again: nothing inserted, no row rewritten.
        assert_eq!(apply_poll_result(&pool, id, &s).await.unwrap(), 0);
        assert_eq!(chapter_rows(&pool, id).await, before);

        // One changed title, two new chapters: only those three rows move.
        s.chapters[1].title = Some("Renamed".into());
        s.chapters.push(ch(5.0, "https://x/batch"));
        s.chapters.push(ch(6.0, "https://x/batch"));
        assert_eq!(apply_poll_result(&pool, id, &s).await.unwrap(), 2);
        let after = chapter_rows(&pool, id).await;
        assert_eq!(after.len(), 6);
        assert_eq!(after[0], before[0]);
        assert_ne!(after[1].1, before[1].1, "changed row was updated");
        assert!(after[1].2, "an update keeps notified_at");
        assert_eq!(after[2], before[2]);
        assert_eq!(after[3], before[3]);
        assert!(!after[4].2 && !after[5].2, "polled chapters await a claim");
        let chs = fetch_chapters(&pool, id).await.unwrap();
        assert_eq!(chs[1].title.as_deref(), Some("Renamed"));

        // A cleared title is a change too (NULL-safe comparison).
        s.chapters[1].title = None;
        assert_eq!(apply_poll_result(&pool, id, &s).await.unwrap(), 0);
        let chs = fetch_chapters(&pool, id).await.unwrap();
        assert_eq!(chs[1].title, None);
        let claimed = claim_unnotified(&pool).await.unwrap();
        assert_eq!(claimed.len(), 1, "one push for the series");
    }

    #[tokio::test]
    async fn upsert_tolerates_numbers_postgres_considers_equal() {
        let pool = pool_or_skip!();
        let mut s = series(0, "https://x/zero");
        s.chapters = vec![ch(0.0, "https://x/zero"), ch(-0.0, "https://x/zero-neg")];
        s.chapters[1].url = "https://x/zero/neg".into();
        // resolve_collisions keys by bits, so both survive it; the single
        // statement must not see the same key twice.
        let id = insert_manhwa_with_chapters(&pool, &s, "mangadex")
            .await
            .unwrap();
        let chs = fetch_chapters(&pool, id).await.unwrap();
        assert_eq!(chs.len(), 1);
        assert_eq!(chs[0].url, "https://x/zero/neg", "last one wins");
        assert_eq!(apply_poll_result(&pool, id, &s).await.unwrap(), 0);
        let mut empty = series(0, "https://x/zero");
        empty.chapters.clear();
        assert_eq!(apply_poll_result(&pool, id, &empty).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn claim_notifies_new_chapters_once() {
        let pool = pool_or_skip!();
        let mut s = series(3, "https://x/q");
        let id = insert_manhwa_with_chapters(&pool, &s, "mangadex")
            .await
            .unwrap();
        assert!(
            claim_unnotified(&pool).await.unwrap().is_empty(),
            "back catalogue is never announced"
        );
        s.chapters.push(ch(4.0, "https://x/q"));
        s.chapters.push(ch(4.5, "https://x/q"));
        apply_poll_result(&pool, id, &s).await.unwrap();
        assert_eq!(
            claim_unnotified(&pool).await.unwrap(),
            vec![Claimed {
                manhwa_id: id,
                title: s.title.clone(),
                chapters: 2
            }]
        );
        assert!(claim_unnotified(&pool).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn concurrent_claims_never_double_notify() {
        let pool = pool_or_skip!();
        let mut s = series(1, "https://x/r");
        let id = insert_manhwa_with_chapters(&pool, &s, "mangadex")
            .await
            .unwrap();
        for n in 2..=21 {
            s.chapters.push(ch(n as f64, "https://x/r"));
        }
        apply_poll_result(&pool, id, &s).await.unwrap();
        let (a, b) = tokio::join!(claim_unnotified(&pool), claim_unnotified(&pool));
        let total: i64 = a
            .unwrap()
            .iter()
            .chain(b.unwrap().iter())
            .map(|c| c.chapters)
            .sum();
        assert_eq!(total, 20);
    }

    #[tokio::test]
    async fn claim_skips_rows_locked_by_a_poll() {
        let pool = pool_or_skip!();
        let mut s = series(1, "https://x/lk");
        let id = insert_manhwa_with_chapters(&pool, &s, "mangadex")
            .await
            .unwrap();
        s.chapters.push(ch(2.0, "https://x/lk"));
        s.chapters.push(ch(3.0, "https://x/lk"));
        apply_poll_result(&pool, id, &s).await.unwrap();
        // A concurrent poll transaction holds a lock on one unnotified chapter.
        let mut tx = pool.begin().await.unwrap();
        let locked: i64 = sqlx::query_scalar(
            "SELECT id FROM chapter WHERE manhwa_id = $1 AND number = 2 FOR UPDATE",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        let got = tokio::time::timeout(std::time::Duration::from_secs(5), claim_unnotified(&pool))
            .await
            .expect("claim must not block on locked rows")
            .unwrap();
        assert_eq!(
            got,
            vec![Claimed {
                manhwa_id: id,
                title: s.title.clone(),
                chapters: 1
            }]
        );
        tx.rollback().await.unwrap();
        let again = claim_unnotified(&pool).await.unwrap();
        assert_eq!(
            again,
            vec![Claimed {
                manhwa_id: id,
                title: s.title.clone(),
                chapters: 1
            }],
            "skipped row {locked} is claimed next time"
        );
    }

    #[tokio::test]
    async fn read_chapters_are_claimed_silently() {
        let pool = pool_or_skip!();
        let mut s = series(1, "https://x/s");
        let id = insert_manhwa_with_chapters(&pool, &s, "mangadex")
            .await
            .unwrap();
        s.chapters.push(ch(2.0, "https://x/s"));
        apply_poll_result(&pool, id, &s).await.unwrap();
        let c2 = fetch_chapters(&pool, id)
            .await
            .unwrap()
            .into_iter()
            .find(|c| c.number == 2.0)
            .unwrap();
        start_chapter(&pool, c2.id).await.unwrap();
        update_scroll(&pool, c2.id, 1.0).await.unwrap();
        assert!(claim_unnotified(&pool).await.unwrap().is_empty());
        let pending: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM chapter WHERE notified_at IS NULL")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(pending, 0);
    }

    // --- M7: an empty scraped title never blanks the stored one ---

    #[tokio::test]
    async fn metadata_refresh_with_empty_title_keeps_the_old_one() {
        let pool = pool_or_skip!();
        let mut s = series(1, "https://x/t");
        let id = insert_manhwa_with_chapters(&pool, &s, "asura")
            .await
            .unwrap();
        s.title = String::new();
        update_manhwa_metadata(&pool, id, &s).await.unwrap();
        assert_eq!(
            fetch_manhwa(&pool, id).await.unwrap().title,
            "Series https://x/t"
        );
        s.title = "Renamed".into();
        update_manhwa_metadata(&pool, id, &s).await.unwrap();
        assert_eq!(fetch_manhwa(&pool, id).await.unwrap().title, "Renamed");
    }

    // --- L12: redirects persisted; Asura discoveries compare by slug ---

    const ASURA_OLD: &str = "https://asurascans.com/comics/solo-leveling-1a2b3c4d";
    const ASURA_NEW: &str = "https://asurascans.com/comics/solo-leveling-9f8e7d6c";

    #[tokio::test]
    async fn poll_stores_the_post_redirect_source_url() {
        let pool = pool_or_skip!();
        let mut s = series(1, ASURA_OLD);
        let id = insert_manhwa_with_chapters(&pool, &s, "asura")
            .await
            .unwrap();
        s.source_url = ASURA_NEW.into();
        apply_poll_result(&pool, id, &s).await.unwrap();
        assert_eq!(
            fetch_series_poll_targets(&pool, id).await.unwrap()[0].source_url,
            ASURA_NEW
        );
    }

    #[tokio::test]
    async fn poll_redirect_onto_an_existing_row_keeps_both_and_succeeds() {
        let pool = pool_or_skip!();
        let mut s = series(1, ASURA_OLD);
        let id = insert_manhwa_with_chapters(&pool, &s, "asura")
            .await
            .unwrap();
        insert_manhwa_with_chapters(&pool, &series(1, ASURA_NEW), "asura")
            .await
            .unwrap();
        s.source_url = ASURA_NEW.into();
        s.chapters = vec![ch(2.0, ASURA_OLD)];
        assert_eq!(apply_poll_result(&pool, id, &s).await.unwrap(), 1);
        assert_eq!(
            fetch_series_poll_targets(&pool, id).await.unwrap()[0].source_url,
            ASURA_OLD
        );
    }

    #[tokio::test]
    async fn mark_read_through_marks_only_earlier_chapters() {
        let pool = pool_or_skip!();
        let id = insert_manhwa_with_chapters(&pool, &series(10, "https://x/import"), "asura")
            .await
            .unwrap();
        assert_eq!(mark_read_through(&pool, id, 6.0).await.unwrap(), 6);
        assert_eq!(
            mark_read_through(&pool, id, 6.0).await.unwrap(),
            0,
            "idempotent"
        );
        assert_eq!(recompute_status(&pool, id).await.unwrap(), Status::Reading);
        assert_eq!(mark_read_through(&pool, id, 99.0).await.unwrap(), 4);
        assert_eq!(recompute_status(&pool, id).await.unwrap(), Status::UpToDate);
    }

    #[tokio::test]
    async fn asura_discovery_ignores_hash_rotation() {
        let pool = pool_or_skip!();
        // In the library under the old hash: the rotated URL is not new.
        insert_manhwa_with_chapters(&pool, &series(1, ASURA_OLD), "asura")
            .await
            .unwrap();
        assert!(
            !upsert_discovery(&pool, "asura", ASURA_NEW, "SL", None, None, None)
                .await
                .unwrap()
        );
        assert!(fetch_discoveries(&pool).await.unwrap().is_empty());
        // A tracking query on the discovered URL changes nothing.
        let with_query = format!("{ASURA_NEW}?ref=home");
        assert!(
            !upsert_discovery(&pool, "asura", &with_query, "SL", None, None, None)
                .await
                .unwrap()
        );
        assert!(fetch_discoveries(&pool).await.unwrap().is_empty());

        // Dismissed under one hash, re-surfaced under another: stays dismissed.
        let a = "https://asurascans.com/comics/tower-of-god-00aa11bb";
        let b = "https://asuracomic.net/series/tower-of-god-22cc33dd/";
        assert!(
            upsert_discovery(&pool, "asura", a, "ToG", None, Some(1.0), None)
                .await
                .unwrap()
        );
        let d = fetch_discoveries(&pool).await.unwrap();
        dismiss_discovery(&pool, d[0].id).await.unwrap();
        assert!(
            !upsert_discovery(&pool, "asura", b, "ToG", None, Some(2.0), None)
                .await
                .unwrap()
        );
        assert!(fetch_discoveries(&pool).await.unwrap().is_empty());

        // Other sources still compare exact URLs.
        assert!(upsert_discovery(
            &pool,
            "mangack",
            "https://m/manga/solo-leveling-1a2b3c4d/",
            "SL",
            None,
            None,
            None
        )
        .await
        .unwrap());
    }

    // --- M9: per-series poll health ---

    #[tokio::test]
    async fn poll_failure_is_recorded_and_cleared_by_the_next_success() {
        let pool = pool_or_skip!();
        let s = series(1, "https://x/h");
        let id = insert_manhwa_with_chapters(&pool, &s, "mangack")
            .await
            .unwrap();
        let m = fetch_manhwa(&pool, id).await.unwrap();
        assert_eq!((m.last_error, m.failing_since), (None, None));

        record_poll_failure(&pool, id, "HTTP 404").await.unwrap();
        let m = fetch_manhwa(&pool, id).await.unwrap();
        assert_eq!(m.last_error.as_deref(), Some("HTTP 404"));
        let since = m.failing_since.clone().expect("failing_since set");
        assert!(since.starts_with("20"), "timestamp text: {since}");

        // A later failure updates the error but keeps the first failure time.
        sqlx::query("UPDATE manhwa SET failing_since = '2026-01-02 03:04:05+00' WHERE id = $1")
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        record_poll_failure(&pool, id, "HTTP 503").await.unwrap();
        let all = fetch_all_manhwa(&pool).await.unwrap();
        assert_eq!(all[0].last_error.as_deref(), Some("HTTP 503"));
        assert!(all[0]
            .failing_since
            .as_deref()
            .unwrap()
            .starts_with("2026-01-02"));

        apply_poll_result(&pool, id, &s).await.unwrap();
        let m = fetch_manhwa(&pool, id).await.unwrap();
        assert_eq!((m.last_error, m.failing_since), (None, None));
        let ok: bool =
            sqlx::query_scalar("SELECT last_ok_at IS NOT NULL FROM manhwa WHERE id = $1")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(ok, "success stamps last_ok_at");
    }

    #[tokio::test]
    async fn a_colliding_chapter_never_replaces_the_stored_one() {
        let pool = pool_or_skip!();
        let url = "https://m/manga/reset";
        let id = insert_manhwa_with_chapters(&pool, &series(2, url), "mangack")
            .await
            .unwrap();
        let ch1 = fetch_chapters(&pool, id)
            .await
            .unwrap()
            .into_iter()
            .find(|c| c.number == 1.0)
            .unwrap();
        mark_read_through(&pool, id, 1.0).await.unwrap();

        // Season 2 chapter 1 appears, listed first (newest first).
        let mut s = series(2, url);
        s.chapters.insert(0, ch(1.0, &format!("{url}/s2")));
        let (inserted, note) = apply_poll_result_noted(&pool, id, &s).await.unwrap();
        assert_eq!(inserted, 0);
        assert!(note
            .as_deref()
            .unwrap_or("")
            .contains("2 chapters share no. 1"));

        let after = fetch_chapters(&pool, id)
            .await
            .unwrap()
            .into_iter()
            .find(|c| c.number == 1.0)
            .unwrap();
        assert_eq!(after.id, ch1.id);
        assert_eq!(after.url, ch1.url, "stored URL was overwritten");
        assert!(after.completed, "read mark moved");
        assert!(fetch_manhwa(&pool, id)
            .await
            .unwrap()
            .chapter_conflict
            .is_some());

        // A clean poll clears the note.
        apply_poll_result(&pool, id, &series(2, url)).await.unwrap();
        assert_eq!(
            fetch_manhwa(&pool, id).await.unwrap().chapter_conflict,
            None
        );
    }

    #[tokio::test]
    async fn a_moved_chapter_url_still_updates() {
        let pool = pool_or_skip!();
        let id =
            insert_manhwa_with_chapters(&pool, &series(1, "https://a/comics/s-aaaaaaaa"), "asura")
                .await
                .unwrap();
        let moved = series(1, "https://a/comics/s-bbbbbbbb");
        let (_, note) = apply_poll_result_noted(&pool, id, &moved).await.unwrap();
        assert_eq!(note, None);
        let c = &fetch_chapters(&pool, id).await.unwrap()[0];
        assert!(
            c.url.starts_with("https://a/comics/s-bbbbbbbb"),
            "{}",
            c.url
        );
    }

    #[tokio::test]
    async fn adding_a_series_with_a_collision_records_it() {
        let pool = pool_or_skip!();
        let mut s = series(2, "https://m/manga/new-reset");
        s.chapters.push(ch(2.0, "https://m/manga/new-reset/s2"));
        let id = insert_manhwa_with_chapters(&pool, &s, "mangack")
            .await
            .unwrap();
        assert_eq!(fetch_chapters(&pool, id).await.unwrap().len(), 2);
        assert!(fetch_manhwa(&pool, id)
            .await
            .unwrap()
            .chapter_conflict
            .is_some());
    }

    #[tokio::test]
    async fn poll_failure_text_is_truncated_on_a_char_boundary() {
        let pool = pool_or_skip!();
        let id = insert_manhwa_with_chapters(&pool, &series(1, "https://x/u"), "mangack")
            .await
            .unwrap();
        let long = "한".repeat(400);
        record_poll_failure(&pool, id, &long).await.unwrap();
        let e = fetch_manhwa(&pool, id).await.unwrap().last_error.unwrap();
        assert_eq!(e.chars().count(), 300);
    }

    // -- linked sources ----------------------------------------------------

    const MC: &str = "https://mangack/s";
    const AS: &str = "https://asura/s";

    /// A mangack series with chapters 1..=n_mc and an asura one with
    /// 1..=n_as, both in the library, as the user had them before merging.
    async fn twins(pool: &PgPool, n_mc: usize, n_as: usize) -> (i64, i64) {
        let mc = insert_manhwa_with_chapters(pool, &series(n_mc, MC), "mangack")
            .await
            .unwrap();
        let asura = insert_manhwa_with_chapters(pool, &series(n_as, AS), "asura")
            .await
            .unwrap();
        (mc, asura)
    }

    #[tokio::test]
    async fn progress_writes_return_the_recomputed_status() {
        let pool = pool_or_skip!();
        let id = insert_manhwa_with_chapters(&pool, &series(2, "https://x/prog"), "mangadex")
            .await
            .unwrap();
        let chapters = fetch_chapters(&pool, id).await.unwrap();
        let first = mark_read(&pool, chapters[0].id).await.unwrap();
        assert!(first.newly_read);
        assert_eq!(first.status, fetch_manhwa(&pool, id).await.unwrap().status);
        assert!(!mark_read(&pool, chapters[0].id).await.unwrap().newly_read);
        let (n, all) = read_through(&pool, id, 2.0).await.unwrap();
        assert_eq!(
            (n, &all),
            (1, &fetch_manhwa(&pool, id).await.unwrap().status)
        );
        let after = mark_unread(&pool, chapters[1].id).await.unwrap();
        assert_ne!(after, all, "unreading the last chapter changes the status");
        assert_eq!(after, fetch_manhwa(&pool, id).await.unwrap().status);
        let gone = mark_read(&pool, -1).await.unwrap_err();
        assert!(matches!(
            gone.downcast_ref::<sqlx::Error>(),
            Some(sqlx::Error::RowNotFound)
        ));
    }

    async fn alias_target(pool: &PgPool, manhwa_id: i64) -> PollTarget {
        fetch_poll_targets(pool)
            .await
            .unwrap()
            .into_iter()
            .find(|t| t.manhwa_id == manhwa_id && t.alias_id.is_some())
            .unwrap()
    }

    #[tokio::test]
    async fn merge_moves_new_chapters_matches_shared_ones_and_links_the_source() {
        let pool = pool_or_skip!();
        let (mc, asura) = twins(&pool, 3, 5).await;
        mark_read_through(&pool, asura, 4.0).await.unwrap();
        mark_read_through(&pool, mc, 1.0).await.unwrap();

        let r = merge_series(&pool, mc, asura).await.unwrap();
        assert_eq!(
            r,
            MergeReport {
                moved: 2,
                matched: 3,
                linked: vec!["asura".into()]
            }
        );
        assert!(
            fetch_manhwa(&pool, asura).await.is_err(),
            "merged row is gone"
        );

        let m = fetch_manhwa(&pool, mc).await.unwrap();
        assert_eq!(m.linked_sources, vec!["asura".to_string()]);
        assert_eq!((m.total, m.unread), (5, 1), "reads from both sides survive");
        let chs = fetch_chapters(&pool, mc).await.unwrap();
        let srcs: Vec<(f64, &str, bool)> = chs
            .iter()
            .map(|c| (c.number, c.source.as_str(), c.completed))
            .collect();
        assert_eq!(
            srcs,
            vec![
                (1.0, "mangack", true),
                (2.0, "mangack", true),
                (3.0, "mangack", true),
                (4.0, "asura", true),
                (5.0, "asura", false),
            ]
        );
        let c5 = chs.last().unwrap().id;
        assert_eq!(
            chapter_source(&pool, c5).await.unwrap(),
            Some(("asura".into(), format!("{AS}/ch/5")))
        );
        assert_eq!(manhwa_id_by_source_url(&pool, AS).await.unwrap(), Some(mc));
    }

    #[tokio::test]
    async fn merge_refuses_a_shared_source_and_self() {
        let pool = pool_or_skip!();
        let a = insert_manhwa_with_chapters(&pool, &series(1, "https://x/a"), "asura")
            .await
            .unwrap();
        let b = insert_manhwa_with_chapters(&pool, &series(1, "https://x/b"), "asura")
            .await
            .unwrap();
        assert!(merge_series(&pool, a, b).await.is_err());
        assert!(merge_series(&pool, a, a).await.is_err());
        assert!(merge_series(&pool, a, 999_999).await.is_err());
        assert_eq!(
            fetch_all_manhwa(&pool).await.unwrap().len(),
            2,
            "nothing changed"
        );
    }

    #[tokio::test]
    async fn first_source_to_publish_a_number_keeps_it() {
        let pool = pool_or_skip!();
        let (mc, asura) = twins(&pool, 3, 3).await;
        merge_series(&pool, mc, asura).await.unwrap();
        claim_unnotified(&pool).await.unwrap();
        let t = alias_target(&pool, mc).await;

        // Asura posts 4 first: it is stored from asura and announced once.
        let mut s = series(4, AS);
        assert_eq!(apply_target_result(&pool, &t, &s).await.unwrap().0, 1);
        // MangaCK catches up with 4 and adds 5: only 5 is new, 4 stays asura's.
        let own = fetch_poll_targets(&pool)
            .await
            .unwrap()
            .into_iter()
            .find(|t| t.manhwa_id == mc && t.alias_id.is_none())
            .unwrap();
        assert_eq!(
            apply_target_result(&pool, &own, &series(5, MC))
                .await
                .unwrap()
                .0,
            1
        );
        let claimed = claim_unnotified(&pool).await.unwrap();
        assert_eq!(claimed.len(), 1, "one push for the series");
        let chs = fetch_chapters(&pool, mc).await.unwrap();
        let by_no = |n: f64| chs.iter().find(|c| c.number == n).unwrap();
        assert_eq!(
            (by_no(4.0).source.as_str(), by_no(4.0).url.clone()),
            ("asura", format!("{AS}/ch/4"))
        );
        assert_eq!(by_no(5.0).source, "mangack");

        // An asura edit of its own chapter 4 still applies; its copy of 5 doesn't.
        s.chapters[3].title = Some("Retitled".into());
        s.chapters.push(ch(5.0, AS));
        assert_eq!(apply_target_result(&pool, &t, &s).await.unwrap().0, 0);
        let chs = fetch_chapters(&pool, mc).await.unwrap();
        let by_no = |n: f64| chs.iter().find(|c| c.number == n).unwrap();
        assert_eq!(by_no(4.0).title.as_deref(), Some("Retitled"));
        assert_eq!(by_no(5.0).url, format!("{MC}/ch/5"));
    }

    #[tokio::test]
    async fn linked_source_health_is_its_own_and_shows_on_the_series() {
        let pool = pool_or_skip!();
        let (mc, asura) = twins(&pool, 1, 1).await;
        merge_series(&pool, mc, asura).await.unwrap();
        let t = alias_target(&pool, mc).await;

        record_target_failure(&pool, &t, "HTTP 503").await.unwrap();
        let m = fetch_manhwa(&pool, mc).await.unwrap();
        assert_eq!(m.last_error.as_deref(), Some("[asura] HTTP 503"));
        assert!(m.failing_since.is_some());
        // The series' own poll succeeding doesn't clear the linked source's ⚠.
        apply_poll_result(&pool, mc, &series(1, MC)).await.unwrap();
        assert!(fetch_manhwa(&pool, mc)
            .await
            .unwrap()
            .failing_since
            .is_some());
        // Its own success does.
        apply_target_result(&pool, &t, &series(1, AS))
            .await
            .unwrap();
        let m = fetch_manhwa(&pool, mc).await.unwrap();
        assert_eq!((m.last_error, m.failing_since), (None, None));
    }

    #[tokio::test]
    async fn a_linked_source_url_counts_as_in_library() {
        let pool = pool_or_skip!();
        let (mc, asura) = twins(&pool, 1, 1).await;
        merge_series(&pool, mc, asura).await.unwrap();
        let e = insert_manhwa_with_chapters(&pool, &series(1, AS), "asura")
            .await
            .unwrap_err();
        assert!(e.to_string().starts_with("Already in library"), "{e}");
        assert!(!upsert_discovery(&pool, "asura", AS, "S", None, None, None)
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn likely_duplicates_groups_titles_across_sources() {
        let pool = pool_or_skip!();
        let mut a = series(2, "https://x/1");
        a.title = "Return of the Mount Hua Sect".into();
        let mut b = series(1, "https://y/1");
        b.title = "Return Of The Mount-Hua Sect".into();
        let a = insert_manhwa_with_chapters(&pool, &a, "mangack")
            .await
            .unwrap();
        let b = insert_manhwa_with_chapters(&pool, &b, "asura")
            .await
            .unwrap();
        insert_manhwa_with_chapters(&pool, &series(1, "https://z/1"), "asura")
            .await
            .unwrap();
        mark_read_through(&pool, b, 1.0).await.unwrap();
        let g = likely_duplicates(&pool).await.unwrap();
        assert_eq!(g.len(), 1);
        assert_eq!(g[0].iter().map(|m| m.id).collect::<Vec<_>>(), vec![b, a]);
    }
}
