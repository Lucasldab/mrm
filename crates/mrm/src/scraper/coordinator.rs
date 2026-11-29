//! Background scraper coordinator — Rust replacement for scraper/daemon.py.
//!
//! Spawned from main() as a tokio task. Shares the PgPool with the TUI.
//! Communicates new-chapter events to the TUI via an mpsc Sender<ScraperEvent>.
//! Shuts down cleanly when the provided CancellationToken is cancelled.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use chrono::{DateTime, Utc};
use futures::FutureExt;
use sqlx::postgres::PgPool;
use tokio::sync::{mpsc, Notify};
use tokio_util::sync::CancellationToken;

use crate::config::Config;
use crate::db;
use crate::notifier;
use crate::scraper::{Registry, Scraper};

// ---------------------------------------------------------------------------
// Event types
// ---------------------------------------------------------------------------

/// Events the coordinator sends to the TUI event loop.
#[derive(Debug)]
pub enum ScraperEvent {
    /// One or more manhwa have new chapters. TUI should refresh the library list.
    NewChapters { titles: Vec<String> },
    /// Discovery pass found N new unknown manhwa across enabled sources.
    NewDiscoveries { count: usize },
}

/// Minimum interval between discovery polls. The chapter poll fires much more
/// often; we gate discovery to once per day so we don't hammer source homepages.
const DISCOVERY_MIN_INTERVAL_HOURS: i64 = 23;
const DISCOVERY_META_KEY: &str = "last_discovery_poll_at";

// ---------------------------------------------------------------------------
// Public entry point
// ---------------------------------------------------------------------------

/// Delay before the first poll after launch: soon enough that a fresh session
/// shows new chapters, late enough not to compete with startup work.
/// No spurious pushes result: only unclaimed chapters are ever announced.
pub const FIRST_POLL_DELAY: Duration = Duration::from_secs(10);

/// Run the scraper coordinator until the CancellationToken is cancelled.
///
/// Arguments:
///   pool        — shared PgPool
///   config      — loaded at startup; poll_interval_minutes controls cadence
///   registry    — the process's scraper registry (`scraper::build_registry`)
///   shutdown    — cancelled by main() on quit / Ctrl-C; an in-flight poll
///                 stops at its next network call
///   poll_now    — `notify_one()` starts a poll immediately (TUI "poll now" key)
///   scraper_tx  — sends ScraperEvent to the TUI run_loop
///   quiet       — when true, suppress stderr progress logs (TUI alternate-screen
///                 would otherwise get corrupted by mid-render writes)
pub async fn coordinator_task(
    pool: PgPool,
    config: Config,
    registry: Arc<Registry>,
    shutdown: CancellationToken,
    poll_now: Arc<Notify>,
    scraper_tx: mpsc::Sender<ScraperEvent>,
    quiet: bool,
) {
    let period = Duration::from_secs(config.notifications.poll_interval_minutes.max(1) * 60);
    let mut interval =
        tokio::time::interval_at(tokio::time::Instant::now() + FIRST_POLL_DELAY, period);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            _ = shutdown.cancelled() => break,
            _ = interval.tick() => {}
            _ = poll_now.notified() => {
                // A manual poll restarts the cadence.
                interval.reset();
            }
        }
        // poll_all races every network call against `shutdown` itself and
        // returns at once when it fires. It is not dropped from out here, so a
        // claim already made still gets its push (within stop_coordinator's
        // grace period) instead of being cut off mid-request.
        let _ = poll_all(&pool, &config, &registry, &shutdown, &scraper_tx, quiet).await;
        // A "poll now" pressed while that poll ran is already answered by it;
        // drop the stored permit instead of starting a second poll at once.
        let _ = poll_now.notified().now_or_never();
    }
}

/// Stop a spawned coordinator: cancel it, wait at most `grace`, then abort.
/// Aborting mid-poll is safe: each series' write is one transaction, and a
/// claim whose push is cut off counts as a failed push (at-most-once).
pub async fn stop_coordinator(
    shutdown: &CancellationToken,
    mut handle: tokio::task::JoinHandle<()>,
    grace: Duration,
) {
    shutdown.cancel();
    if tokio::time::timeout(grace, &mut handle).await.is_err() {
        handle.abort();
        let _ = handle.await;
    }
}

// ---------------------------------------------------------------------------
// Poll cycle
// ---------------------------------------------------------------------------

/// Consecutive `get_series` failures from one source after which the rest of
/// that source's series are skipped for this poll (it is down or blocking us;
/// the next poll tries again).
pub(crate) const SOURCE_FAILURE_LIMIT: usize = 3;

/// Per-source consecutive-failure counts within one poll.
#[derive(Debug, Default)]
pub(crate) struct SourceStreaks(std::collections::HashMap<String, usize>);

impl SourceStreaks {
    pub(crate) fn failed(&mut self, source: &str) {
        *self.0.entry(source.to_string()).or_default() += 1;
    }

    pub(crate) fn succeeded(&mut self, source: &str) {
        self.0.remove(source);
    }

    /// True once `source` has failed `SOURCE_FAILURE_LIMIT` times in a row.
    pub(crate) fn skip(&self, source: &str) -> bool {
        self.0
            .get(source)
            .is_some_and(|&n| n >= SOURCE_FAILURE_LIMIT)
    }
}

async fn poll_all(
    pool: &PgPool,
    config: &Config,
    registry: &Registry,
    shutdown: &CancellationToken,
    scraper_tx: &mpsc::Sender<ScraperEvent>,
    quiet: bool,
) -> Result<()> {
    macro_rules! log {
        ($($arg:tt)*) => { if !quiet { eprintln!($($arg)*); } };
    }

    log!("mrm: poll started");

    let manhwa_list = db::fetch_poll_targets(pool).await?;
    log!("mrm: checking {} series sources", manhwa_list.len());

    // Sources are polled concurrently, each one's series in list order, so a
    // site sees no more traffic than before while a slow or blocked source no
    // longer holds up the others.
    let mut by_source: Vec<(&dyn Scraper, Vec<Queued>)> = Vec::new();
    for (i, manhwa) in manhwa_list.iter().enumerate() {
        let scraper = match registry.get(manhwa.source.as_str()) {
            Some(s) => s.as_ref(),
            None => {
                log!(
                    "mrm: no scraper for source '{}', skipping '{}'",
                    manhwa.source,
                    manhwa.title
                );
                continue;
            }
        };
        match by_source
            .iter_mut()
            .find(|(_, list)| list[0].1.source == manhwa.source)
        {
            Some((_, list)) => list.push((i, manhwa)),
            None => by_source.push((scraper, vec![(i, manhwa)])),
        }
    }

    let results = futures::future::join_all(
        by_source
            .into_iter()
            .map(|(scraper, list)| poll_source(pool, scraper, list, shutdown, quiet)),
    )
    .await;

    // Titles in list order, as the sequential poll reported them.
    let mut updated: Vec<(usize, String)> = Vec::new();
    let mut health_changed = false;
    for r in results {
        updated.extend(r.updated);
        health_changed |= r.health_changed;
    }
    updated.sort_by_key(|(i, _)| *i);
    let updated_titles: Vec<String> = updated.into_iter().map(|(_, t)| t).collect();

    if shutdown.is_cancelled() {
        return Ok(());
    }

    // Notifying pollers (daemon) announce whatever no poller has announced yet,
    // including chapters a laptop's quiet poller inserted first. The quiet TUI
    // poller never claims, so it cannot swallow the phone push.
    if !quiet && !notifier::can_push(&config.notifications) {
        log!("mrm: no ntfy sink in this build/config — leaving chapters for the notifying host");
    } else if !quiet {
        match db::claim_unnotified(pool).await {
            Ok(claimed) if !claimed.is_empty() && config.notifications.enabled => {
                let ids: Vec<i64> = claimed.iter().map(|c| c.manhwa_id).collect();
                let titles: Vec<String> = claimed.into_iter().map(|c| c.title).collect();
                notifier::send_grouped(&titles);
                notifier::send_grouped_remote(&config.notifications, &titles, &ids).await;
            }
            Ok(_) => {}
            Err(e) => log!("mrm: claim error: {e}"),
        }
    }
    if !updated_titles.is_empty() || health_changed {
        // Signal TUI to refresh library list (empty titles = reload without a
        // banner); ignore send error (TUI may be exiting)
        let _ = scraper_tx
            .send(ScraperEvent::NewChapters {
                titles: updated_titles,
            })
            .await;
    }

    // Piggyback the discovery pass on the same tick, but gated so it runs at
    // most once a day regardless of how often the coordinator wakes up.
    if should_run_discovery(pool).await {
        let discovered = tokio::select! {
            biased;
            _ = shutdown.cancelled() => return Ok(()),
            r = run_discovery(pool, registry, quiet) => r,
        };
        match discovered {
            Ok(count) if count > 0 => {
                let _ = scraper_tx
                    .send(ScraperEvent::NewDiscoveries { count })
                    .await;
            }
            Ok(_) => {}
            Err(e) => {
                log!("mrm: discovery error: {e}");
            }
        }
    }

    log!("mrm: poll complete");
    Ok(())
}

/// A series source waiting in its site's queue, with its position in the poll.
type Queued<'a> = (usize, &'a db::PollTarget);

/// What one source's share of a poll changed.
#[derive(Default)]
struct SourcePoll {
    /// (position in the poll's list, title) of series with new chapters.
    updated: Vec<(usize, String)>,
    /// A ⚠ marker appeared or cleared: the TUI should reload its list.
    health_changed: bool,
}

/// Poll one source's series one after another, stopping at shutdown or once
/// the source has failed `SOURCE_FAILURE_LIMIT` times in a row.
async fn poll_source(
    pool: &PgPool,
    scraper: &dyn Scraper,
    list: Vec<Queued<'_>>,
    shutdown: &CancellationToken,
    quiet: bool,
) -> SourcePoll {
    macro_rules! log {
        ($($arg:tt)*) => { if !quiet { eprintln!($($arg)*); } };
    }
    let mut out = SourcePoll::default();
    let mut streaks = SourceStreaks::default();

    for (i, manhwa) in list {
        if streaks.skip(&manhwa.source) {
            log!(
                "mrm: skipping '{}': {} failed {SOURCE_FAILURE_LIMIT} times in a row this poll",
                manhwa.title,
                manhwa.source
            );
            continue;
        }

        // Fetch latest series data (scraper has built-in retry). Shutdown
        // wins over a slow source.
        let fetched = tokio::select! {
            biased;
            _ = shutdown.cancelled() => {
                log!("mrm: poll interrupted by shutdown");
                return out;
            }
            r = scraper.get_series(&manhwa.source_url) => r,
        };
        let series = match fetched {
            Ok(s) => s,
            Err(e) => {
                log!("mrm: failed to fetch '{}': {e:#}", manhwa.title);
                streaks.failed(&manhwa.source);
                let msg = format!("{e:#}");
                match db::record_target_failure(pool, manhwa, &msg).await {
                    // Reload the TUI only when the ⚠ appears or its text
                    // changes, not on every poll of a series that stays down.
                    Ok(()) => {
                        out.health_changed |= manhwa.failing_since.is_none()
                            || manhwa.last_error.as_deref() != Some(msg.as_str())
                    }
                    Err(db_err) => log!(
                        "mrm: could not record failure for '{}': {db_err}",
                        manhwa.title
                    ),
                }
                continue;
            }
        };
        streaks.succeeded(&manhwa.source);

        let new_count = match db::apply_target_result(pool, manhwa, &series).await {
            Ok((n, note)) => {
                if let Some(note) = &note {
                    log!(
                        "mrm: '{}' [{}] chapter conflict: {note}",
                        manhwa.title,
                        manhwa.source
                    );
                }
                out.health_changed |= note != manhwa.chapter_conflict;
                n
            }
            Err(e) => {
                log!("mrm: poll write error for '{}': {e}", manhwa.title);
                continue;
            }
        };
        out.health_changed |= manhwa.failing_since.is_some();
        if new_count > 0 {
            log!(
                "mrm: '{}' +{} new chapter(s) from {}",
                manhwa.title,
                new_count,
                manhwa.source
            );
            out.updated.push((i, manhwa.title.clone()));
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Discovery
// ---------------------------------------------------------------------------

async fn should_run_discovery(pool: &PgPool) -> bool {
    let last = match db::get_discovery_meta(pool, DISCOVERY_META_KEY).await {
        Ok(v) => v,
        Err(_) => return true,
    };
    let last: Option<DateTime<Utc>> = last
        .and_then(|s| DateTime::parse_from_rfc3339(&s).ok())
        .map(|d| d.with_timezone(&Utc));
    match last {
        Some(t) => (Utc::now() - t).num_hours() >= DISCOVERY_MIN_INTERVAL_HOURS,
        None => true,
    }
}

/// Walk every enabled scraper, call latest_chapters(), and upsert any entries
/// not already in the library into discovered_manhwa. Returns how many new
/// rows were inserted (existing + dismissed entries don't count).
async fn run_discovery(pool: &PgPool, registry: &Registry, quiet: bool) -> Result<usize> {
    macro_rules! log {
        ($($arg:tt)*) => { if !quiet { eprintln!($($arg)*); } };
    }
    log!("mrm: discovery started");

    let mut new_count = 0usize;
    for (name, scraper) in registry {
        let entries = match scraper.latest_chapters().await {
            Ok(e) => e,
            Err(e) => {
                log!("mrm: discovery '{name}' failed: {e}");
                continue;
            }
        };
        if entries.is_empty() {
            continue;
        }
        for entry in entries {
            match db::upsert_discovery(
                pool,
                name,
                &entry.source_url,
                &entry.title,
                entry.cover_url.as_deref(),
                entry.chapter_number,
                entry.released_at.as_deref(),
            )
            .await
            {
                Ok(true) => new_count += 1,
                Ok(false) => {}
                Err(e) => log!("mrm: discovery upsert error: {e}"),
            }
        }
    }

    // Record the poll timestamp even if nothing new — otherwise we'd retry on
    // the very next coordinator tick.
    if let Err(e) = db::set_discovery_meta(pool, DISCOVERY_META_KEY, &Utc::now().to_rfc3339()).await
    {
        log!("mrm: discovery meta write failed: {e}");
    }

    log!("mrm: discovery complete: {new_count} new");
    Ok(new_count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::tests::{series, test_pool};
    use crate::scraper::{DiscoveryEntry, Scraper, SearchResult, SeriesData};
    use async_trait::async_trait;

    /// A source that never answers: `get_series` signals that it was called
    /// and then hangs, like a Cloudflare-blocked host mid-retry.
    struct HangingScraper(Arc<Notify>);

    #[async_trait]
    impl Scraper for HangingScraper {
        fn source_name(&self) -> &'static str {
            "hang"
        }
        async fn search(&self, _q: &str) -> Result<Vec<SearchResult>> {
            Ok(vec![])
        }
        async fn get_series(&self, _url: &str) -> Result<SeriesData> {
            self.0.notify_one();
            std::future::pending().await
        }
        async fn get_chapter_image_urls(&self, _url: &str) -> Result<Vec<String>> {
            Ok(vec![])
        }
        async fn latest_chapters(&self) -> Result<Vec<DiscoveryEntry>> {
            Ok(vec![])
        }
    }

    fn test_config() -> Config {
        crate::config::parse_config(
            "[notifications]\nenabled = false\npoll_interval_minutes = 30\n[sources]\n",
        )
        .unwrap()
    }

    #[tokio::test]
    async fn poll_now_polls_immediately_and_shutdown_interrupts_the_poll() {
        let Some(pool) = test_pool().await else {
            eprintln!("skipped: MRM_TEST_DATABASE_URL unset");
            return;
        };
        db::insert_manhwa_with_chapters(&pool, &series(1, "https://x/hang"), "hang")
            .await
            .unwrap();

        let entered = Arc::new(Notify::new());
        let mut reg: Registry = Registry::new();
        reg.insert("hang", Box::new(HangingScraper(entered.clone())));

        let shutdown = CancellationToken::new();
        let poll_now = Arc::new(Notify::new());
        let (tx, _rx) = mpsc::channel(4);
        let handle = tokio::spawn(coordinator_task(
            pool,
            test_config(),
            Arc::new(reg),
            shutdown.clone(),
            poll_now.clone(),
            tx,
            true,
        ));

        // Neither the 30-minute interval nor the first-poll delay has elapsed:
        // only the poll_now wake can start this poll.
        poll_now.notify_one();
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .expect("poll_now did not start a poll");

        shutdown.cancel();
        tokio::time::timeout(Duration::from_millis(500), handle)
            .await
            .expect("coordinator kept polling after shutdown")
            .unwrap();
    }

    /// A source whose `get_series` always fails, counting calls.
    struct FailingScraper(Arc<std::sync::atomic::AtomicUsize>);

    #[async_trait]
    impl Scraper for FailingScraper {
        fn source_name(&self) -> &'static str {
            "dead"
        }
        async fn search(&self, _q: &str) -> Result<Vec<SearchResult>> {
            Ok(vec![])
        }
        async fn get_series(&self, _url: &str) -> Result<SeriesData> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err(anyhow::anyhow!("HTTP 403"))
        }
        async fn get_chapter_image_urls(&self, _url: &str) -> Result<Vec<String>> {
            Ok(vec![])
        }
    }

    #[test]
    fn a_source_is_benched_after_three_consecutive_failures() {
        let mut streaks = SourceStreaks::default();
        for _ in 0..2 {
            streaks.failed("a");
        }
        assert!(!streaks.skip("a"));
        streaks.succeeded("a");
        for _ in 0..2 {
            streaks.failed("a");
        }
        assert!(!streaks.skip("a"), "a success resets the streak");
        streaks.failed("a");
        assert!(streaks.skip("a"));
        assert!(!streaks.skip("b"), "other sources are unaffected");
    }

    #[tokio::test]
    async fn poll_records_failures_and_skips_a_dead_source() {
        let Some(pool) = test_pool().await else {
            eprintln!("skipped: MRM_TEST_DATABASE_URL unset");
            return;
        };
        for i in 0..5 {
            db::insert_manhwa_with_chapters(
                &pool,
                &series(1, &format!("https://x/dead{i}")),
                "dead",
            )
            .await
            .unwrap();
        }
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut reg: Registry = Registry::new();
        reg.insert("dead", Box::new(FailingScraper(calls.clone())));
        // Discovery is not due: keep this test to the chapter poll.
        db::set_discovery_meta(&pool, DISCOVERY_META_KEY, &Utc::now().to_rfc3339())
            .await
            .unwrap();

        let (tx, mut rx) = mpsc::channel(4);
        poll_all(
            &pool,
            &test_config(),
            &reg,
            &CancellationToken::new(),
            &tx,
            true,
        )
        .await
        .unwrap();

        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            SOURCE_FAILURE_LIMIT
        );
        match rx.try_recv() {
            Ok(ScraperEvent::NewChapters { titles }) => assert!(titles.is_empty()),
            other => panic!("TUI was not told to reload for the ⚠ markers: {other:?}"),
        }
        let failing: Vec<_> = db::fetch_all_manhwa(&pool)
            .await
            .unwrap()
            .into_iter()
            .filter(|m| m.failing_since.is_some())
            .collect();
        assert_eq!(
            failing.len(),
            SOURCE_FAILURE_LIMIT,
            "skipped series are not marked failing"
        );
        assert!(failing
            .iter()
            .all(|m| m.last_error.as_deref() == Some("HTTP 403")));
    }

    #[tokio::test]
    async fn a_series_that_stays_down_does_not_reload_the_tui_again() {
        let Some(pool) = test_pool().await else {
            eprintln!("skipped: MRM_TEST_DATABASE_URL unset");
            return;
        };
        db::insert_manhwa_with_chapters(&pool, &series(1, "https://x/dead"), "dead")
            .await
            .unwrap();
        let mut reg: Registry = Registry::new();
        reg.insert(
            "dead",
            Box::new(FailingScraper(Arc::new(Default::default()))),
        );
        db::set_discovery_meta(&pool, DISCOVERY_META_KEY, &Utc::now().to_rfc3339())
            .await
            .unwrap();

        let (tx, mut rx) = mpsc::channel(4);
        poll_all(
            &pool,
            &test_config(),
            &reg,
            &CancellationToken::new(),
            &tx,
            true,
        )
        .await
        .unwrap();
        assert!(rx.try_recv().is_ok(), "the first failure shows the ⚠");
        poll_all(
            &pool,
            &test_config(),
            &reg,
            &CancellationToken::new(),
            &tx,
            true,
        )
        .await
        .unwrap();
        assert!(
            rx.try_recv().is_err(),
            "same error again: nothing changed for the TUI"
        );
    }

    /// A source that records its calls and the most it ever had in flight.
    /// Its first call waits at `meet` until another source's first call
    /// arrives there too, which only happens if sources poll concurrently.
    struct RecordingScraper {
        name: &'static str,
        meet: Arc<tokio::sync::Barrier>,
        calls: std::sync::Mutex<Vec<String>>,
        in_flight: std::sync::atomic::AtomicUsize,
        max_in_flight: std::sync::atomic::AtomicUsize,
    }

    impl RecordingScraper {
        fn new(name: &'static str, meet: Arc<tokio::sync::Barrier>) -> Arc<Self> {
            Arc::new(Self {
                name,
                meet,
                calls: Default::default(),
                in_flight: Default::default(),
                max_in_flight: Default::default(),
            })
        }
    }

    struct Shared(Arc<RecordingScraper>);

    #[async_trait]
    impl Scraper for Shared {
        fn source_name(&self) -> &'static str {
            self.0.name
        }
        async fn search(&self, _q: &str) -> Result<Vec<SearchResult>> {
            Ok(vec![])
        }
        async fn get_series(&self, url: &str) -> Result<SeriesData> {
            use std::sync::atomic::Ordering::SeqCst;
            let s = &self.0;
            let n = s.in_flight.fetch_add(1, SeqCst) + 1;
            s.max_in_flight.fetch_max(n, SeqCst);
            let first = {
                let mut calls = s.calls.lock().unwrap();
                calls.push(url.to_string());
                calls.len() == 1
            };
            if first {
                s.meet.wait().await;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
            s.in_flight.fetch_sub(1, SeqCst);
            if url.ends_with("/fail") {
                return Err(anyhow::anyhow!("HTTP 500"));
            }
            // One chapter more than the library has: always "new".
            Ok(series(2, url))
        }
        async fn get_chapter_image_urls(&self, _url: &str) -> Result<Vec<String>> {
            Ok(vec![])
        }
    }

    #[tokio::test]
    async fn sources_poll_concurrently_each_in_list_order() {
        let Some(pool) = test_pool().await else {
            eprintln!("skipped: MRM_TEST_DATABASE_URL unset");
            return;
        };
        // Interleaved in the library, as sources usually are.
        for (src, url) in [
            ("a", "https://a/1"),
            ("b", "https://b/1"),
            ("a", "https://a/fail"),
            ("b", "https://b/2"),
            ("a", "https://a/2"),
            ("gone", "https://gone/1"),
        ] {
            db::insert_manhwa_with_chapters(&pool, &series(1, url), src)
                .await
                .unwrap();
        }
        db::set_discovery_meta(&pool, DISCOVERY_META_KEY, &Utc::now().to_rfc3339())
            .await
            .unwrap();
        let list = db::fetch_all_manhwa(&pool).await.unwrap();

        let meet = Arc::new(tokio::sync::Barrier::new(2));
        let a = RecordingScraper::new("a", meet.clone());
        let b = RecordingScraper::new("b", meet);
        let mut reg: Registry = Registry::new();
        reg.insert("a", Box::new(Shared(a.clone())));
        reg.insert("b", Box::new(Shared(b.clone())));

        let (tx, mut rx) = mpsc::channel(4);
        tokio::time::timeout(
            Duration::from_secs(5),
            poll_all(
                &pool,
                &test_config(),
                &reg,
                &CancellationToken::new(),
                &tx,
                true,
            ),
        )
        .await
        .expect("sources were polled one after another")
        .unwrap();

        for (src, s) in [("a", &a), ("b", &b)] {
            let want: Vec<String> = list
                .iter()
                .filter(|m| m.source == src)
                .map(|m| m.source_url.clone())
                .collect();
            assert_eq!(*s.calls.lock().unwrap(), want, "{src}: list order");
            assert_eq!(
                s.max_in_flight.load(std::sync::atomic::Ordering::SeqCst),
                1,
                "{src}: one request at a time"
            );
        }

        // Same titles, same order as the sequential poll would report.
        let want: Vec<String> = list
            .iter()
            .filter(|m| m.source != "gone" && !m.source_url.ends_with("/fail"))
            .map(|m| m.title.clone())
            .collect();
        match rx.try_recv() {
            Ok(ScraperEvent::NewChapters { titles }) => assert_eq!(titles, want),
            other => panic!("no reload event: {other:?}"),
        }
        let failing: Vec<_> = db::fetch_all_manhwa(&pool)
            .await
            .unwrap()
            .into_iter()
            .filter(|m| m.failing_since.is_some())
            .map(|m| m.source_url)
            .collect();
        assert_eq!(failing, vec!["https://a/fail".to_string()]);
    }

    #[tokio::test]
    async fn stop_coordinator_aborts_a_task_that_ignores_shutdown() {
        let shutdown = CancellationToken::new();
        let handle = tokio::spawn(std::future::pending::<()>());
        let t0 = std::time::Instant::now();
        stop_coordinator(&shutdown, handle, Duration::from_millis(100)).await;
        assert!(shutdown.is_cancelled());
        assert!(t0.elapsed() < Duration::from_secs(1));
    }
}
