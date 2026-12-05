//! Polling: fetch a series from one of its sources and store what came back,
//! or the failure. The one write path behind the daemon's poll, `--once`, the
//! TUI's `R` and `POST /api/series/{id}/refresh`.

use anyhow::Result;
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;

use crate::db::{self, PollTarget};
use crate::scraper::{source_unavailable, Registry, Scraper, SeriesData};

/// What polling one target did.
#[derive(Debug)]
pub enum Polled {
    /// The result is stored: `new_chapters` inserted, `note` the target's
    /// chapter-conflict note.
    Stored {
        new_chapters: usize,
        note: Option<String>,
        series: SeriesData,
    },
    /// The fetch failed; the error is recorded on the target's ⚠ marker.
    Failed(String),
    /// Shutdown won the race against the fetch; nothing was written.
    Cancelled,
}

impl Polled {
    /// Whether the target's ⚠ marker or conflict note changed, so lists
    /// showing them should reload. A series that stays down with the same
    /// error does not count.
    pub fn health_changed(&self, target: &PollTarget) -> bool {
        match self {
            Polled::Stored { note, .. } => {
                *note != target.chapter_conflict || target.failing_since.is_some()
            }
            Polled::Failed(msg) => {
                target.failing_since.is_none() || target.last_error.as_deref() != Some(msg)
            }
            Polled::Cancelled => false,
        }
    }
}

/// Fetch one target and store the result or the failure. `Err` only for a
/// database error. `RowNotFound` means the series is gone.
pub async fn poll_target(
    pool: &PgPool,
    scraper: &dyn Scraper,
    target: &PollTarget,
    shutdown: &CancellationToken,
) -> Result<Polled> {
    let fetched = tokio::select! {
        biased;
        _ = shutdown.cancelled() => return Ok(Polled::Cancelled),
        r = scraper.get_series(&target.source_url) => r,
    };
    match fetched {
        Ok(series) => {
            let (new_chapters, note) = db::apply_target_result(pool, target, &series).await?;
            Ok(Polled::Stored {
                new_chapters,
                note,
                series,
            })
        }
        Err(e) => {
            let msg = format!("{e:#}");
            db::record_target_failure(pool, target, &msg).await?;
            Ok(Polled::Failed(msg))
        }
    }
}

/// A finished refresh.
#[derive(Debug)]
pub struct Refreshed {
    /// New chapters from the series' own and linked sources.
    pub new_chapters: usize,
    /// The cover the own source reported, for callers that cache covers.
    pub cover_url: Option<String>,
}

/// Why a refresh did not finish.
#[derive(Debug)]
pub enum RefreshError {
    /// The series is not (or no longer) in the library.
    Gone,
    /// Its own source is disabled or unknown here.
    SourceUnavailable(String),
    /// Its own source failed; the failure is recorded.
    Fetch(String),
    Db(anyhow::Error),
}

impl std::fmt::Display for RefreshError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RefreshError::Gone => f.write_str("series no longer in library"),
            RefreshError::SourceUnavailable(m) | RefreshError::Fetch(m) => f.write_str(m),
            RefreshError::Db(e) => write!(f, "{e:#}"),
        }
    }
}

impl From<anyhow::Error> for RefreshError {
    fn from(e: anyhow::Error) -> Self {
        if matches!(
            e.downcast_ref::<sqlx::Error>(),
            Some(sqlx::Error::RowNotFound)
        ) {
            RefreshError::Gone
        } else {
            RefreshError::Db(e)
        }
    }
}

/// Poll one series now, on request: its own source (new chapters, then
/// title/cover/pub_status/description), then its linked sources, best effort
/// (their failures land on their own ⚠). New chapters are never claimed, so
/// the daemon still pushes them.
pub async fn refresh(
    pool: &PgPool,
    registry: &Registry,
    manhwa_id: i64,
) -> std::result::Result<Refreshed, RefreshError> {
    let targets = db::fetch_series_poll_targets(pool, manhwa_id).await?;
    let (own, linked) = match targets.split_first() {
        Some((own, linked)) if own.alias_id.is_none() => (own, linked),
        _ => return Err(RefreshError::Gone),
    };
    let scraper = registry
        .get(own.source.as_str())
        .ok_or_else(|| RefreshError::SourceUnavailable(source_unavailable(&own.source)))?;
    let never = CancellationToken::new();
    let (mut new_chapters, series) = match poll_target(pool, scraper.as_ref(), own, &never).await? {
        Polled::Stored {
            new_chapters,
            series,
            ..
        } => (new_chapters, series),
        Polled::Failed(e) => return Err(RefreshError::Fetch(e)),
        Polled::Cancelled => unreachable!("the token is never cancelled"),
    };
    db::update_manhwa_metadata(pool, manhwa_id, &series).await?;

    for t in linked {
        let Some(scraper) = registry.get(t.source.as_str()) else {
            continue;
        };
        if let Polled::Stored {
            new_chapters: n, ..
        } = poll_target(pool, scraper.as_ref(), t, &never).await?
        {
            new_chapters += n;
        }
    }
    Ok(Refreshed {
        new_chapters,
        cover_url: series.cover_url,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use async_trait::async_trait;

    use super::*;
    use crate::db::tests::{series, test_pool};
    use crate::scraper::SearchResult;

    const MC: &str = "https://mangack/p";
    const AS: &str = "https://asura/p";

    /// `get_series` answers `chapters` chapters, or fails when None.
    struct Fake {
        name: &'static str,
        chapters: Option<usize>,
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Scraper for Fake {
        fn source_name(&self) -> &'static str {
            self.name
        }
        async fn search(&self, _: &str) -> Result<Vec<SearchResult>> {
            Ok(vec![])
        }
        async fn get_series(&self, url: &str) -> Result<SeriesData> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            match self.chapters {
                Some(n) => Ok(series(n, url)),
                None => anyhow::bail!("down"),
            }
        }
        async fn get_chapter_image_urls(&self, _: &str) -> Result<Vec<String>> {
            Ok(vec![])
        }
    }

    /// A mangack series with an asura source linked to it, and a registry
    /// whose fakes answer `mc` and `asura` chapters. Returns the asura calls.
    async fn linked(
        pool: &PgPool,
        mc: Option<usize>,
        asura: Option<usize>,
    ) -> (i64, Registry, Arc<AtomicUsize>) {
        let id = db::insert_manhwa_with_chapters(pool, &series(3, MC), "mangack")
            .await
            .unwrap();
        let other = db::insert_manhwa_with_chapters(pool, &series(3, AS), "asura")
            .await
            .unwrap();
        db::merge_series(pool, id, other).await.unwrap();
        let asura_calls = Arc::new(AtomicUsize::new(0));
        let mut reg = Registry::new();
        reg.insert(
            "mangack",
            Box::new(Fake {
                name: "mangack",
                chapters: mc,
                calls: Arc::default(),
            }),
        );
        reg.insert(
            "asura",
            Box::new(Fake {
                name: "asura",
                chapters: asura,
                calls: asura_calls.clone(),
            }),
        );
        (id, reg, asura_calls)
    }

    #[tokio::test]
    async fn refresh_polls_linked_sources_too() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let (id, reg, _) = linked(&pool, Some(3), Some(6)).await;
        let r = refresh(&pool, &reg, id).await.unwrap();
        assert_eq!(
            r.new_chapters, 3,
            "chapters 4-6 arrive from the linked source"
        );
        assert_eq!(db::fetch_chapters(&pool, id).await.unwrap().len(), 6);
    }

    #[tokio::test]
    async fn failed_own_source_is_recorded_and_skips_linked_ones() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let (id, reg, asura_calls) = linked(&pool, None, Some(6)).await;
        let r = refresh(&pool, &reg, id).await;
        assert!(
            matches!(&r, Err(RefreshError::Fetch(e)) if e == "down"),
            "{r:?}"
        );
        let own = &db::fetch_series_poll_targets(&pool, id).await.unwrap()[0];
        assert_eq!(own.last_error.as_deref(), Some("down"));
        assert_eq!(asura_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn failed_linked_source_lands_on_its_own_marker() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let (id, reg, _) = linked(&pool, Some(4), None).await;
        let r = refresh(&pool, &reg, id).await.unwrap();
        assert_eq!(r.new_chapters, 1);
        let targets = db::fetch_series_poll_targets(&pool, id).await.unwrap();
        assert_eq!(targets[0].last_error, None);
        assert_eq!(targets[1].last_error.as_deref(), Some("down"));
    }

    #[tokio::test]
    async fn refresh_without_the_source_says_so() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let (id, _, _) = linked(&pool, Some(3), Some(3)).await;
        let r = refresh(&pool, &Registry::new(), id).await;
        assert!(
            matches!(r, Err(RefreshError::SourceUnavailable(_))),
            "{r:?}"
        );
    }

    #[test]
    fn health_changes_only_when_the_marker_does() {
        let mut t = PollTarget {
            manhwa_id: 1,
            alias_id: None,
            title: "t".into(),
            source: "s".into(),
            source_url: "u".into(),
            last_error: None,
            failing_since: None,
            chapter_conflict: None,
        };
        let stored = |note: Option<&str>| Polled::Stored {
            new_chapters: 0,
            note: note.map(Into::into),
            series: series(0, "u"),
        };
        assert!(!stored(None).health_changed(&t));
        assert!(stored(Some("gap")).health_changed(&t));
        assert!(Polled::Failed("down".into()).health_changed(&t));
        t.last_error = Some("down".into());
        t.failing_since = Some("yesterday".into());
        assert!(!Polled::Failed("down".into()).health_changed(&t));
        assert!(Polled::Failed("503".into()).health_changed(&t));
        assert!(stored(None).health_changed(&t), "recovery clears the ⚠");
        assert!(!Polled::Cancelled.health_changed(&t));
    }
}
