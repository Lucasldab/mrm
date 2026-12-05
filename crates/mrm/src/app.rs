use std::collections::HashMap;
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui_image::picker::Picker;
use ratatui_image::protocol::StatefulProtocol;
use sqlx::postgres::PgPool;
use std::sync::Arc;

use tokio::sync::{mpsc, Notify};
use tokio::task::JoinHandle;

use crate::cover_cache::CoverCache;
use crate::db;
use crate::poll::{RefreshError, Refreshed};
use crate::reader::{ReaderEvent, ReaderExit, ReaderSession, ViewerSettings};
use crate::scraper::{search_registry, source_unavailable, Registry, SearchResult, SeriesData};
use crate::types::{AppEvent, Chapter, Discovery, Manhwa, Screen, SortMode, Status};

/// Stable cache id for a search result, derived from its source_url so the
/// same series hits the on-disk cache across queries.
pub fn search_result_id(source_url: &str) -> i64 {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut h = DefaultHasher::new();
    source_url.hash(&mut h);
    h.finish() as i64
}

// ---------------------------------------------------------------------------
// App state
// ---------------------------------------------------------------------------

pub struct App {
    pub pool: PgPool,
    pub screen: Screen,
    pub should_quit: bool,

    // Library
    pub manhwa_list: Vec<Manhwa>,
    pub library_sel: usize,
    pub search_query: String,
    pub search_active: bool,
    pub sort_mode: SortMode,

    // Detail
    pub current_manhwa: Option<Manhwa>,
    pub chapter_list: Vec<Chapter>,
    pub chapter_sel: usize,

    // Status picker
    pub status_sel: usize,

    /// The chapter open in the Reader, if any; dropping it closes the viewer.
    pub reader: Option<ReaderSession>,

    pub status_msg: Option<String>,
    /// When `status_msg` was last set; expiry is measured from here.
    status_msg_at: Option<Instant>,

    // AddSearch screen state
    pub add_search_query: String,
    pub add_search_results: Vec<crate::scraper::SearchResult>,
    pub add_search_grid_cols: usize,
    pub search_cover_cache: CoverCache,
    pub search_cover_protocols: HashMap<i64, StatefulProtocol>,
    pub add_search_sel: usize,
    pub add_search_loading: bool,
    pub add_search_error: Option<String>,
    pub add_search_input_active: bool, // true = typing mode, false = browsing results
    /// Identifies the in-flight search so cancelled/stale results are dropped.
    pub search_job: SearchJob,
    /// The spawned search task, aborted on Esc.
    search_task: Option<JoinHandle<()>>,

    /// Manhwa id whose Detail refresh (`R`) is in flight.
    pub refreshing: Option<i64>,

    /// The process's scraper registry (enabled sources only), shared with
    /// spawned tasks and the coordinator.
    pub registry: Arc<Registry>,
    /// Wakes the coordinator to poll immediately (Library `poll_now` key).
    pub poll_now: Arc<Notify>,
    /// Spawned network tasks report back through here into `handle_event`.
    app_tx: mpsc::UnboundedSender<AppEvent>,

    // Delete confirmation
    pub confirm_delete_id: Option<i64>, // Some(id) = waiting for confirmation keypress

    // Cover cache and image rendering
    pub cover_cache: CoverCache,
    pub picker: Option<Picker>,
    pub cover_protocols: HashMap<i64, StatefulProtocol>,
    pub cover_tick: u8,

    // Discover screen state — undismissed candidates found by the coordinator's
    // daily latest-chapters pass. Covers go in a separate cache so their ids
    // can't collide with library manhwa ids on disk.
    pub discoveries: Vec<Discovery>,
    pub discover_sel: usize,
    pub discover_grid_cols: usize,
    pub discover_cover_cache: CoverCache,
    pub discover_cover_protocols: HashMap<i64, StatefulProtocol>,
    pub discover_adding: bool,
    pub discover_error: Option<String>,

    // Grid layout (computed during render, used for navigation)
    pub grid_cols: usize,

    // Config
    pub keys: crate::config::KeysConfig,
    pub theme: crate::config::ThemeConfig,
    pub viewer: ViewerSettings,

    // Vim-style gg: true when first g was pressed, waiting for second
    pub pending_g: bool,

    // Help overlay: `?` toggles, any key dismisses
    pub show_help: bool,
}

impl App {
    pub async fn new(
        pool: PgPool,
        picker: Option<Picker>,
        config: crate::config::Config,
        app_tx: mpsc::UnboundedSender<AppEvent>,
    ) -> Result<Self> {
        let manhwa_list = db::fetch_all_manhwa(&pool).await?;
        let registry = Arc::new(crate::scraper::build_registry(&config));

        Ok(Self {
            pool,
            screen: Screen::Library,
            should_quit: false,
            manhwa_list,
            library_sel: 0,
            search_query: String::new(),
            search_active: false,
            sort_mode: SortMode::Title,
            current_manhwa: None,
            chapter_list: Vec::new(),
            chapter_sel: 0,
            status_sel: 0,
            reader: None,
            status_msg: None,
            status_msg_at: None,
            add_search_query: String::new(),
            add_search_results: Vec::new(),
            add_search_grid_cols: 1,
            search_cover_cache: CoverCache::with_subdir(Some("search")),
            search_cover_protocols: HashMap::new(),
            add_search_sel: 0,
            add_search_loading: false,
            add_search_error: None,
            add_search_input_active: true,
            search_job: SearchJob::default(),
            search_task: None,
            refreshing: None,
            registry,
            poll_now: Arc::new(Notify::new()),
            app_tx,
            confirm_delete_id: None,
            cover_cache: CoverCache::new(),
            picker,
            cover_protocols: HashMap::new(),
            cover_tick: 0,
            discoveries: Vec::new(),
            discover_sel: 0,
            discover_grid_cols: 1,
            discover_cover_cache: CoverCache::with_subdir(Some("discover")),
            discover_cover_protocols: HashMap::new(),
            discover_adding: false,
            discover_error: None,
            grid_cols: 1,
            keys: config.keys.clone(),
            theme: config.theme.clone(),
            viewer: ViewerSettings::from_config(&config),
            pending_g: false,
            show_help: false,
        })
    }

    // -----------------------------------------------------------------------
    // Filtered library list
    // -----------------------------------------------------------------------

    pub fn visible_manhwa(&self) -> Vec<&Manhwa> {
        let mut list: Vec<&Manhwa> = if self.search_query.is_empty() {
            self.manhwa_list.iter().collect()
        } else {
            let q = self.search_query.to_lowercase();
            self.manhwa_list
                .iter()
                .filter(|m| m.title.to_lowercase().contains(&q))
                .collect()
        };

        match self.sort_mode {
            SortMode::Title => list.sort_by_key(|a| a.title.to_lowercase()),
            SortMode::Unread => {
                list.sort_by(|a, b| b.unread.cmp(&a.unread).then(a.title.cmp(&b.title)))
            }
            SortMode::Status => list.sort_by(|a, b| {
                let sa = a.status.sort_rank();
                let sb = b.status.sort_rank();
                sa.cmp(&sb).then(a.title.cmp(&b.title))
            }),
        }

        list
    }

    /// Id of the series under the library cursor, if any.
    fn selected_manhwa_id(&self) -> Option<i64> {
        self.visible_manhwa().get(self.library_sel).map(|m| m.id)
    }

    /// Point the library cursor back at `prev_id` after the visible list was
    /// reloaded, re-sorted or re-filtered (clamped if that series is gone).
    fn restore_library_selection(&mut self, prev_id: Option<i64>) {
        let ids: Vec<i64> = self.visible_manhwa().iter().map(|m| m.id).collect();
        self.library_sel = reselect(prev_id, &ids, self.library_sel);
    }

    /// Reload the library from the database, keeping the selection on the
    /// same series.
    async fn reload_manhwa(&mut self) -> Result<()> {
        let prev = self.selected_manhwa_id();
        self.manhwa_list = db::fetch_all_manhwa(&self.pool).await?;
        self.restore_library_selection(prev);
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Event handler
    // -----------------------------------------------------------------------

    pub async fn handle_event(&mut self, event: AppEvent) -> Result<()> {
        match event {
            AppEvent::Key(key) => self.handle_key(key).await?,
            AppEvent::Tick => {
                let events = self.reader.as_mut().map(|r| r.tick()).unwrap_or_default();
                for event in events {
                    match event {
                        ReaderEvent::Message(m) => self.set_msg(m),
                        ReaderEvent::ViewerClosed => {
                            if let Screen::Reader {
                                manhwa_id,
                                chapter_id,
                            } = self.screen
                            {
                                // Viewer closed on its own: save progress, back to Detail.
                                self.close_reader(manhwa_id, chapter_id, ReaderExit::ViewerClosed)
                                    .await;
                                self.open_detail(manhwa_id).await?;
                            } else {
                                self.reader = None;
                            }
                        }
                    }
                }
                // Periodically re-check disk for newly downloaded covers
                // (background preload runs async, covers appear over time).
                // Every ~2 seconds (8 ticks × 250ms).
                self.cover_tick += 1;
                if self.cover_tick >= 8 {
                    self.cover_tick = 0;
                    self.cover_cache.reload_from_disk(&self.manhwa_list);
                    // Invalidate protocols for covers that just became available
                    // so they get recreated with the actual image data.
                    let stale_ids: Vec<i64> = self.cover_protocols.keys().copied().collect();
                    for id in stale_ids {
                        if self.cover_cache.get(id).is_some() {
                            // Protocol exists and image exists — keep it
                        } else {
                            // Protocol was for a placeholder — remove so it gets recreated
                            self.cover_protocols.remove(&id);
                        }
                    }
                    // Same sweep for Discover covers.
                    if !self.discoveries.is_empty() {
                        self.discover_cover_cache.reload_from_disk_ids(
                            self.discoveries
                                .iter()
                                .map(|d| (d.id, d.cover_url.as_deref())),
                        );
                        let stale: Vec<i64> =
                            self.discover_cover_protocols.keys().copied().collect();
                        for id in stale {
                            if self.discover_cover_cache.get(id).is_none() {
                                self.discover_cover_protocols.remove(&id);
                            }
                        }
                    }
                    // Same sweep for Search covers.
                    if !self.add_search_results.is_empty() {
                        self.search_cover_cache.reload_from_disk_ids(
                            self.add_search_results
                                .iter()
                                .map(|r| (search_result_id(&r.source_url), r.cover_url.as_deref())),
                        );
                        let stale: Vec<i64> = self.search_cover_protocols.keys().copied().collect();
                        for id in stale {
                            if self.search_cover_cache.get(id).is_none() {
                                self.search_cover_protocols.remove(&id);
                            }
                        }
                    }
                }
            }
            AppEvent::DataRefreshed => {
                self.reload_manhwa().await?;
                self.cover_cache.reload_from_disk(&self.manhwa_list);
            }
            AppEvent::ScraperMsg(ev) => self.handle_scraper_event(ev).await?,
            AppEvent::SearchDone {
                seq,
                results,
                errors,
            } => {
                self.on_search_done(seq, results, errors);
            }
            AppEvent::AddDone { source, result } => self.on_add_done(source, result).await?,
            AppEvent::RefreshDone { manhwa_id, result } => {
                self.on_refresh_done(manhwa_id, result).await?;
            }
            AppEvent::DiscoveryAddDone {
                discovery_id,
                source,
                result,
            } => {
                self.on_discovery_add_done(discovery_id, source, result)
                    .await?;
            }
        }
        Ok(())
    }

    /// Handle a ScraperEvent from the background coordinator.
    pub async fn handle_scraper_event(
        &mut self,
        event: crate::scraper::ScraperEvent,
    ) -> Result<()> {
        use crate::scraper::ScraperEvent;
        match event {
            ScraperEvent::NewChapters { titles } => {
                self.reload_manhwa().await?;
                if !titles.is_empty() {
                    let count = titles.len();
                    let preview = titles.first().map(|s| s.as_str()).unwrap_or("");
                    if count == 1 {
                        self.set_msg(format!("New chapters: {preview}"));
                    } else {
                        self.set_msg(format!("New chapters in {count} titles"));
                    }
                }
            }
            ScraperEvent::NewDiscoveries { count } => {
                // Refresh so the Discover screen shows them immediately if
                // the user has it open, and surface a banner either way.
                self.refresh_discoveries().await?;
                self.set_msg(format!("{count} new manhwa discovered — press D to browse"));
            }
        }
        Ok(())
    }

    /// Typing a query on the Add screen. `add_search_input_active` is only
    /// meaningful there; it rests at `true` on every other screen.
    fn in_search_input(&self) -> bool {
        self.screen == Screen::Search && self.add_search_input_active
    }

    async fn handle_key(&mut self, key: KeyEvent) -> Result<()> {
        // Help overlay: `?` toggles, any key dismisses.
        if self.show_help {
            self.show_help = false;
            return Ok(());
        }
        if key.code == KeyCode::Char('?')
            && !self.search_active
            && !self.in_search_input()
            && !matches!(self.screen, Screen::Reader { .. })
        {
            self.show_help = true;
            return Ok(());
        }

        if key.code == KeyCode::Char('q') && !self.search_active && self.screen == Screen::Library {
            self.should_quit = true;
            return Ok(());
        }
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            if let Screen::Reader {
                manhwa_id,
                chapter_id,
            } = self.screen
            {
                self.close_reader(manhwa_id, chapter_id, ReaderExit::Quit)
                    .await;
            }
            self.should_quit = true;
            return Ok(());
        }

        // Vim-style gg: first g sets pending, second g fires top()
        if self.pending_g {
            self.pending_g = false;
            if key.code == KeyCode::Char('g') {
                let top_key = KeyEvent::new(self.keys.top(), KeyModifiers::NONE);
                match self.screen.clone() {
                    Screen::Library => self.handle_library_key(top_key).await?,
                    Screen::Detail { manhwa_id } => {
                        self.handle_detail_key(top_key, manhwa_id).await?
                    }
                    _ => {}
                }
                return Ok(());
            }
            // Not g — fall through and process the actual key normally
        }
        if key.code == KeyCode::Char('g')
            && !key.modifiers.contains(KeyModifiers::SHIFT)
            && !self.search_active
            && matches!(self.screen, Screen::Library | Screen::Detail { .. })
        {
            self.pending_g = true;
            return Ok(());
        }

        match self.screen.clone() {
            Screen::Library => self.handle_library_key(key).await?,
            Screen::Detail { manhwa_id } => self.handle_detail_key(key, manhwa_id).await?,
            Screen::Reader {
                manhwa_id,
                chapter_id,
            } => self.handle_reader_key(key, manhwa_id, chapter_id).await?,
            Screen::StatusPicker { manhwa_id } => {
                self.handle_status_picker_key(key, manhwa_id).await?
            }
            Screen::Search => self.handle_search_key(key).await?,
            Screen::Discover => self.handle_discover_key(key).await?,
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Delete
    // -----------------------------------------------------------------------

    async fn do_delete_manhwa(&mut self, manhwa_id: i64) -> Result<()> {
        db::delete_manhwa(&self.pool, manhwa_id).await?;
        // Ids may be reused — drop the cached cover file and any
        // in-memory entry so a future series that lands on this id doesn't
        // inherit stale artwork.
        let _ = std::fs::remove_file(
            self.cover_cache
                .cache_dir()
                .join(format!("{manhwa_id}.jpg")),
        );
        self.cover_cache.invalidate(manhwa_id);
        self.cover_protocols.remove(&manhwa_id);
        self.reload_manhwa().await?;
        self.confirm_delete_id = None;
        self.set_msg("Deleted");
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Library keys
    // -----------------------------------------------------------------------

    async fn handle_library_key(&mut self, key: KeyEvent) -> Result<()> {
        let count = self.visible_manhwa().len();
        let k = key.code;

        // If awaiting delete confirmation, handle only delete (confirm) or back (cancel)
        if let Some(id) = self.confirm_delete_id {
            if k == self.keys.delete() {
                self.do_delete_manhwa(id).await?;
            } else if k == KeyCode::Esc {
                self.confirm_delete_id = None;
                self.set_msg("Delete cancelled");
            }
            return Ok(());
        }

        if self.search_active {
            match k {
                KeyCode::Esc | KeyCode::Enter => {
                    self.search_active = false;
                }
                KeyCode::Backspace => {
                    let prev = self.selected_manhwa_id();
                    self.search_query.pop();
                    self.restore_library_selection(prev);
                }
                KeyCode::Char(c) => {
                    let prev = self.selected_manhwa_id();
                    self.search_query.push(c);
                    self.restore_library_selection(prev);
                }
                _ => {}
            }
            return Ok(());
        }

        let cols = self.grid_cols.max(1);
        if k == self.keys.down() || k == KeyCode::Down {
            if count > 0 {
                let next = self.library_sel + cols;
                self.library_sel = if next < count { next } else { count - 1 };
            }
        } else if k == self.keys.up() || k == KeyCode::Up {
            self.library_sel = self.library_sel.saturating_sub(cols);
        } else if k == self.keys.right() || k == KeyCode::Right {
            if count > 0 {
                self.library_sel = (self.library_sel + 1).min(count - 1);
            }
        } else if k == self.keys.left() || k == KeyCode::Left {
            self.library_sel = self.library_sel.saturating_sub(1);
        } else if k == self.keys.top() {
            self.library_sel = 0;
        } else if k == self.keys.bottom() {
            self.library_sel = count.saturating_sub(1);
        } else if k == self.keys.search() {
            let prev = self.selected_manhwa_id();
            self.search_active = true;
            self.search_query.clear();
            self.restore_library_selection(prev);
        } else if k == self.keys.add() {
            self.add_search_query.clear();
            self.add_search_results.clear();
            self.add_search_sel = 0;
            self.add_search_input_active = true;
            self.screen = Screen::Search;
        } else if k == KeyCode::Char('D') {
            // Capital D (shift+d) opens Discover — lowercase 'd' is delete.
            self.refresh_discoveries().await?;
            self.discover_sel = 0;
            self.screen = Screen::Discover;
        } else if k == self.keys.poll_now() {
            self.poll_now.notify_one();
            self.set_msg("Checking sources for new chapters...");
        } else if k == self.keys.sort() {
            let prev = self.selected_manhwa_id();
            self.sort_mode = self.sort_mode.next();
            self.restore_library_selection(prev);
            self.set_msg(format!("Sort: {}", self.sort_mode.label()));
        } else if k == self.keys.delete() {
            if let Some(manhwa) = self.visible_manhwa().get(self.library_sel).copied() {
                self.confirm_delete_id = Some(manhwa.id);
            }
        } else if k == KeyCode::Esc || k == self.keys.back() {
            if !self.search_query.is_empty() {
                let prev = self.selected_manhwa_id();
                self.search_query.clear();
                self.restore_library_selection(prev);
            }
        } else if k == self.keys.open() || k == KeyCode::Enter {
            if let Some(manhwa) = self.visible_manhwa().get(self.library_sel).copied() {
                self.open_detail(manhwa.id).await?;
            }
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Detail keys
    // -----------------------------------------------------------------------

    async fn handle_detail_key(&mut self, key: KeyEvent, manhwa_id: i64) -> Result<()> {
        let k = key.code;
        if k == KeyCode::Esc || k == self.keys.back() {
            self.screen = Screen::Library;
            self.chapter_list.clear();
            self.current_manhwa = None;
        } else if k == self.keys.down() || k == KeyCode::Down {
            let len = self.chapter_list.len();
            if len > 0 {
                self.chapter_sel = (self.chapter_sel + 1).min(len - 1);
            }
        } else if k == self.keys.up() || k == KeyCode::Up {
            self.chapter_sel = self.chapter_sel.saturating_sub(1);
        } else if k == self.keys.top() {
            self.chapter_sel = 0;
        } else if k == self.keys.bottom() {
            self.chapter_sel = self.chapter_list.len().saturating_sub(1);
        } else if k == self.keys.set_status() {
            let current_idx = self
                .current_manhwa
                .as_ref()
                .and_then(|m| Status::all().iter().position(|s| s == &m.status))
                .unwrap_or(0);
            self.status_sel = current_idx;
            self.screen = Screen::StatusPicker { manhwa_id };
        } else if k == self.keys.mark_unread() {
            if let Some(ch) = self.chapter_list.get(self.chapter_sel) {
                let chapter_id = ch.id;
                db::mark_unread(&self.pool, chapter_id).await?;
                self.refresh_detail(manhwa_id).await?;
                self.set_msg("Marked as unread");
            }
        } else if k == self.keys.mark_read() {
            if let Some(ch) = self.chapter_list.get(self.chapter_sel) {
                let chapter_id = ch.id;
                db::mark_read(&self.pool, chapter_id).await?;
                self.refresh_detail(manhwa_id).await?;
                self.reload_manhwa().await?;
                self.set_msg("Marked as read");
            }
        } else if k == self.keys.clear_override() {
            if let Some(manhwa) = &self.current_manhwa {
                if manhwa.status_override {
                    db::clear_status_override(&self.pool, manhwa_id).await?;
                    self.refresh_detail(manhwa_id).await?;
                    self.reload_manhwa().await?;
                    self.set_msg("Status override cleared — auto-tracking resumed");
                } else {
                    self.set_msg("No override active");
                }
            }
        } else if k == self.keys.open() || k == KeyCode::Enter {
            if let Some(ch) = self.chapter_list.get(self.chapter_sel) {
                let chapter_id = ch.id;
                self.open_reader(manhwa_id, chapter_id).await?;
            }
        } else if k == KeyCode::Char('R') {
            self.do_refresh_metadata(manhwa_id);
        }
        Ok(())
    }

    /// Start a re-fetch of the series from its source (`R` on the detail
    /// screen). The result arrives as `AppEvent::RefreshDone`.
    pub fn do_refresh_metadata(&mut self, manhwa_id: i64) {
        if self.refreshing.is_some() {
            self.set_msg("Refresh already running");
            return;
        }
        if self.current_manhwa.is_none() {
            return;
        }
        self.refreshing = Some(manhwa_id);
        let (pool, registry, tx) = (
            self.pool.clone(),
            self.registry.clone(),
            self.app_tx.clone(),
        );
        tokio::spawn(async move {
            let result = crate::poll::refresh(&pool, &registry, manhwa_id).await;
            let _ = tx.send(AppEvent::RefreshDone { manhwa_id, result });
        });
    }

    /// Show a finished refresh (`poll::refresh` already stored it).
    async fn on_refresh_done(
        &mut self,
        manhwa_id: i64,
        result: std::result::Result<Refreshed, RefreshError>,
    ) -> Result<()> {
        if self.refreshing == Some(manhwa_id) {
            self.refreshing = None;
        }
        let refreshed = match result {
            Ok(r) => r,
            Err(RefreshError::Gone) => {
                self.set_msg("Refresh skipped: series no longer in library");
                return Ok(());
            }
            Err(RefreshError::SourceUnavailable(e)) => {
                self.set_msg(e);
                return Ok(());
            }
            Err(RefreshError::Fetch(e)) => {
                // The ⚠ marker changed; the failure message wins over any
                // error refreshing the views.
                if self.screen == (Screen::Detail { manhwa_id }) {
                    let _ = self.refresh_detail(manhwa_id).await;
                }
                let _ = self.reload_manhwa().await;
                self.set_msg(format!("Refresh failed: {e}"));
                return Ok(());
            }
            Err(RefreshError::Db(e)) => return Err(e),
        };
        let new_chapters = refreshed.new_chapters;
        if self.screen == (Screen::Detail { manhwa_id }) {
            self.refresh_detail(manhwa_id).await?;
        }
        self.reload_manhwa().await?;

        // Re-pull cover so any new artwork shows up — invalidate cached
        // protocol so the next render re-creates it from the fresh image.
        // Use refetch_covers (not preload) so a stale on-disk file gets
        // overwritten instead of skipped.
        self.cover_protocols.remove(&manhwa_id);
        self.cover_cache.invalidate(manhwa_id);
        tokio::spawn(crate::cover_cache::refetch_covers(
            self.cover_cache.cache_dir().clone(),
            vec![(manhwa_id, refreshed.cover_url)],
        ));

        self.set_msg(match new_chapters {
            0 => "Refreshed — no new chapters".to_string(),
            n => format!("Refreshed — {n} new chapter(s)"),
        });
        Ok(())
    }

    /// Fetch `source_url` with the registry's scraper on a spawned task and
    /// send `done(result)` back to the event loop. Callers check that the
    /// source is in the registry first, so the UI can say so synchronously.
    fn spawn_series_fetch<F>(&self, source: String, source_url: String, done: F)
    where
        F: FnOnce(std::result::Result<SeriesData, String>) -> AppEvent + Send + 'static,
    {
        let registry = self.registry.clone();
        let tx = self.app_tx.clone();
        tokio::spawn(async move {
            let result = match registry.get(source.as_str()) {
                Some(scraper) => scraper
                    .get_series(&source_url)
                    .await
                    .map_err(|e| format!("{e:#}")),
                None => Err(source_unavailable(&source)),
            };
            let _ = tx.send(done(result));
        });
    }

    // -----------------------------------------------------------------------
    // Reader keys
    // -----------------------------------------------------------------------

    async fn handle_reader_key(
        &mut self,
        key: KeyEvent,
        manhwa_id: i64,
        chapter_id: i64,
    ) -> Result<()> {
        let k = key.code;
        if k == KeyCode::Esc || k == self.keys.back() {
            self.close_reader(manhwa_id, chapter_id, ReaderExit::Back)
                .await;
            self.open_detail(manhwa_id).await?;
        } else if k == self.keys.next_chapter() {
            self.close_reader(manhwa_id, chapter_id, ReaderExit::NextChapter)
                .await;
            self.open_next_chapter(manhwa_id, chapter_id).await?;
        } else if k == self.keys.prev_chapter() {
            self.close_reader(manhwa_id, chapter_id, ReaderExit::PrevChapter)
                .await;
            self.open_prev_chapter(manhwa_id, chapter_id).await?;
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Status picker keys
    // -----------------------------------------------------------------------

    async fn handle_status_picker_key(&mut self, key: KeyEvent, manhwa_id: i64) -> Result<()> {
        let options = Status::all();
        let k = key.code;
        if k == KeyCode::Esc || k == self.keys.back() {
            self.screen = Screen::Detail { manhwa_id };
        } else if k == self.keys.down() || k == KeyCode::Down {
            self.status_sel = (self.status_sel + 1).min(options.len() - 1);
        } else if k == self.keys.up() || k == KeyCode::Up {
            self.status_sel = self.status_sel.saturating_sub(1);
        } else if k == self.keys.open() || k == KeyCode::Enter {
            let chosen = options[self.status_sel].clone();
            db::apply_picker_status(&self.pool, manhwa_id, &chosen).await?;
            self.refresh_detail(manhwa_id).await?;
            self.reload_manhwa().await?;
            self.screen = Screen::Detail { manhwa_id };
            self.set_msg(format!("Status set to: {}", chosen.as_str()));
        }
        Ok(())
    }

    async fn handle_search_key(&mut self, key: KeyEvent) -> Result<()> {
        let k = key.code;
        if self.add_search_loading {
            // Only a running search can be cancelled; an add is a write and
            // finishes on its own.
            if (k == KeyCode::Esc || k == self.keys.back()) && self.cancel_search() {
                self.set_msg("Search cancelled");
            }
            return Ok(());
        }

        if self.add_search_input_active {
            // Text input: only the literal Esc/Enter act, so a remapped
            // back/open letter is typed like any other character.
            if k == KeyCode::Esc {
                self.screen = Screen::Library;
                self.add_search_query.clear();
                self.add_search_results.clear();
                self.search_cover_protocols.clear();
                self.add_search_input_active = true;
            } else if k == KeyCode::Enter {
                self.start_search();
            } else if k == KeyCode::Backspace {
                self.add_search_query.pop();
            } else if let KeyCode::Char(c) = k {
                self.add_search_query.push(c);
            }
        } else {
            // Browsing results grid
            let count = self.add_search_results.len();
            let cols = self.add_search_grid_cols.max(1);
            if k == KeyCode::Esc || k == self.keys.back() || k == self.keys.input_mode() {
                self.add_search_input_active = true;
            } else if k == self.keys.down() || k == KeyCode::Down {
                if count > 0 {
                    let next = self.add_search_sel + cols;
                    self.add_search_sel = if next < count { next } else { count - 1 };
                }
            } else if k == self.keys.up() || k == KeyCode::Up {
                self.add_search_sel = self.add_search_sel.saturating_sub(cols);
            } else if k == self.keys.right() || k == KeyCode::Right {
                if count > 0 {
                    self.add_search_sel = (self.add_search_sel + 1).min(count - 1);
                }
            } else if k == self.keys.left() || k == KeyCode::Left {
                self.add_search_sel = self.add_search_sel.saturating_sub(1);
            } else if k == self.keys.top() {
                self.add_search_sel = 0;
            } else if k == self.keys.bottom() {
                self.add_search_sel = count.saturating_sub(1);
            } else if k == KeyCode::Enter || k == self.keys.open() {
                self.do_add_manhwa();
            }
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Discover keys
    // -----------------------------------------------------------------------

    async fn handle_discover_key(&mut self, key: KeyEvent) -> Result<()> {
        if self.discover_adding {
            return Ok(());
        }
        let k = key.code;
        let count = self.discoveries.len();
        let cols = self.discover_grid_cols.max(1);

        if k == KeyCode::Esc || k == self.keys.back() {
            self.screen = Screen::Library;
            self.discover_error = None;
        } else if k == self.keys.down() || k == KeyCode::Down {
            if count > 0 {
                let next = self.discover_sel + cols;
                self.discover_sel = if next < count { next } else { count - 1 };
            }
        } else if k == self.keys.up() || k == KeyCode::Up {
            self.discover_sel = self.discover_sel.saturating_sub(cols);
        } else if k == self.keys.right() || k == KeyCode::Right {
            if count > 0 {
                self.discover_sel = (self.discover_sel + 1).min(count - 1);
            }
        } else if k == self.keys.left() || k == KeyCode::Left {
            self.discover_sel = self.discover_sel.saturating_sub(1);
        } else if k == self.keys.top() {
            self.discover_sel = 0;
        } else if k == self.keys.bottom() {
            self.discover_sel = count.saturating_sub(1);
        } else if k == KeyCode::Char('a') || k == KeyCode::Enter || k == self.keys.open() {
            if count > 0 {
                self.do_add_discovery();
            }
        } else if k == KeyCode::Char('x') && count > 0 {
            self.do_dismiss_discovery().await?;
        }
        Ok(())
    }

    /// Start a search across every enabled source on a spawned task. The
    /// result arrives as `AppEvent::SearchDone`; Esc cancels it meanwhile.
    pub fn start_search(&mut self) {
        let query = self.add_search_query.clone();
        if query.trim().is_empty() {
            self.add_search_results.clear();
            return;
        }
        self.cancel_search();
        let seq = self.search_job.start();
        self.add_search_loading = true;
        self.add_search_error = None;
        self.add_search_results.clear();
        self.search_cover_protocols.clear();

        let registry = self.registry.clone();
        let tx = self.app_tx.clone();
        self.search_task = Some(tokio::spawn(async move {
            let (results, errors) = search_registry(&registry, &query).await;
            let _ = tx.send(AppEvent::SearchDone {
                seq,
                results,
                errors,
            });
        }));
    }

    /// Abort the running search, if any. Returns whether one was running.
    fn cancel_search(&mut self) -> bool {
        if let Some(task) = self.search_task.take() {
            task.abort();
        }
        let was_running = self.search_job.cancel();
        if was_running {
            self.add_search_loading = false;
        }
        was_running
    }

    fn on_search_done(&mut self, seq: u64, results: Vec<SearchResult>, errors: Vec<String>) {
        if !self.search_job.finish(seq) {
            return; // cancelled or superseded
        }
        self.search_task = None;
        self.add_search_error = if errors.is_empty() {
            None
        } else {
            Some(errors.join("  "))
        };
        self.add_search_results = results;
        self.add_search_sel = 0;
        self.add_search_loading = false;
        self.add_search_input_active = false; // move focus to results grid
        self.search_cover_protocols.clear();

        // Kick off cover preload for all results so the grid fills in covers.
        let preload: Vec<(i64, Option<String>)> = self
            .add_search_results
            .iter()
            .map(|r| (search_result_id(&r.source_url), r.cover_url.clone()))
            .collect();
        if !preload.is_empty() {
            tokio::spawn(crate::cover_cache::preload_covers(
                self.search_cover_cache.cache_dir().clone(),
                preload,
            ));
        }
    }

    /// Start fetching the selected search result's full series; the insert
    /// happens in `on_add_done`.
    pub fn do_add_manhwa(&mut self) {
        let result = match self.add_search_results.get(self.add_search_sel) {
            Some(r) => r.clone(),
            None => {
                self.add_search_error = Some(
                    "No result selected. Run a search and pick a result before pressing Enter."
                        .into(),
                );
                return;
            }
        };
        if !self.registry.contains_key(result.source.as_str()) {
            self.add_search_error = Some(source_unavailable(&result.source));
            return;
        }

        self.add_search_loading = true;
        self.add_search_error = None;
        let source = result.source.clone();
        self.spawn_series_fetch(result.source, result.source_url, move |result| {
            AppEvent::AddDone { source, result }
        });
    }

    async fn on_add_done(
        &mut self,
        source: String,
        result: std::result::Result<SeriesData, String>,
    ) -> Result<()> {
        self.add_search_loading = false;
        let series = match result {
            Ok(s) => s,
            Err(e) => {
                self.add_search_error = Some(format!("Fetch failed: {e}"));
                return Ok(());
            }
        };

        match db::insert_manhwa_with_chapters(&self.pool, &series, &source).await {
            Ok(new_id) => {
                self.reload_manhwa().await?;
                // Kick off cover download for the newly added entry so it
                // shows up on the library grid without requiring a restart.
                tokio::spawn(crate::cover_cache::preload_covers(
                    self.cover_cache.cache_dir().clone(),
                    vec![(new_id, series.cover_url.clone())],
                ));
                self.set_msg(format!("Added: {}", series.title));
                // Reset search state and return to library (only if the user
                // is still on the Search screen).
                if self.screen == Screen::Search {
                    self.add_search_query = String::new();
                    self.add_search_results = Vec::new();
                    self.add_search_sel = 0;
                    self.add_search_input_active = true;
                    self.search_cover_protocols.clear();
                    self.screen = Screen::Library;
                }
            }
            Err(e) => {
                self.add_search_error = Some(e.to_string());
            }
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Navigation
    // -----------------------------------------------------------------------

    pub async fn open_detail(&mut self, manhwa_id: i64) -> Result<()> {
        self.current_manhwa = Some(db::fetch_manhwa(&self.pool, manhwa_id).await?);
        self.chapter_list = db::fetch_chapters(&self.pool, manhwa_id).await?;
        self.chapter_sel = self.first_unread_idx();
        self.screen = Screen::Detail { manhwa_id };
        Ok(())
    }

    async fn refresh_detail(&mut self, manhwa_id: i64) -> Result<()> {
        self.current_manhwa = Some(db::fetch_manhwa(&self.pool, manhwa_id).await?);
        self.chapter_list = db::fetch_chapters(&self.pool, manhwa_id).await?;
        Ok(())
    }

    pub async fn open_reader(&mut self, manhwa_id: i64, chapter_id: i64) -> Result<()> {
        db::start_chapter(&self.pool, chapter_id).await?;
        self.reader = None; // the old viewer goes before the new download starts
        self.reader = self
            .chapter_list
            .iter()
            .find(|c| c.id == chapter_id)
            .cloned()
            .map(|ch| ReaderSession::open(ch, self.registry.clone(), self.viewer.clone()));
        self.screen = Screen::Reader {
            manhwa_id,
            chapter_id,
        };
        Ok(())
    }

    async fn open_next_chapter(&mut self, manhwa_id: i64, chapter_id: i64) -> Result<()> {
        let next = self
            .chapter_list
            .iter()
            .skip_while(|c| c.id != chapter_id)
            .nth(1)
            .map(|c| c.id);
        if let Some(id) = next {
            self.open_reader(manhwa_id, id).await?;
        } else {
            self.set_msg("No next chapter");
            self.open_detail(manhwa_id).await?;
        }
        Ok(())
    }

    async fn open_prev_chapter(&mut self, manhwa_id: i64, chapter_id: i64) -> Result<()> {
        let prev = self
            .chapter_list
            .iter()
            .position(|c| c.id == chapter_id)
            .and_then(|i| i.checked_sub(1))
            .map(|i| self.chapter_list[i].id);
        if let Some(id) = prev {
            self.open_reader(manhwa_id, id).await?;
        } else {
            self.set_msg("No previous chapter");
            self.open_detail(manhwa_id).await?;
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Leaving the Reader
    // -----------------------------------------------------------------------

    /// Close the Reader session: mark the chapter read if the session says
    /// `exit` finished it, then drop the session (viewer, downloads, tempdir).
    /// A DB failure becomes a status message so leaving the Reader never
    /// depends on the DB.
    async fn close_reader(&mut self, manhwa_id: i64, chapter_id: i64, exit: ReaderExit) {
        let Some(session) = self.reader.take() else {
            return;
        };
        if session.completes_chapter(exit) {
            if let Err(e) = self.mark_finished(manhwa_id, chapter_id).await {
                self.set_msg(format!("progress not saved: {e:#}"));
            }
        }
        drop(session);
    }

    async fn mark_finished(&mut self, manhwa_id: i64, chapter_id: i64) -> Result<()> {
        if db::mark_read(&self.pool, chapter_id).await?.newly_read {
            self.reload_manhwa().await?;
            self.refresh_detail(manhwa_id).await?;
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Helpers
    // -----------------------------------------------------------------------

    fn first_unread_idx(&self) -> usize {
        self.chapter_list
            .iter()
            .position(|c| !c.completed)
            .unwrap_or(0)
    }

    pub fn set_msg(&mut self, msg: impl Into<String>) {
        self.status_msg = Some(msg.into());
        self.status_msg_at = Some(Instant::now());
    }
    pub fn clear_msg(&mut self) {
        self.status_msg = None;
        self.status_msg_at = None;
    }
    /// Clear the status message if it has been showing for at least `STATUS_MSG_TTL`.
    pub fn expire_msg(&mut self, now: Instant) {
        if let Some(at) = self.status_msg_at {
            if msg_expired(at, now, STATUS_MSG_TTL) {
                self.clear_msg();
            }
        }
    }

    /// Get or create a StatefulProtocol for a manhwa's cover image.
    pub fn get_cover_protocol(&mut self, manhwa_id: i64) -> Option<&mut StatefulProtocol> {
        if self.cover_protocols.contains_key(&manhwa_id) {
            return self.cover_protocols.get_mut(&manhwa_id);
        }
        let img = self.cover_cache.get(manhwa_id)?.clone();
        let picker = self.picker.as_mut()?;
        let protocol = picker.new_resize_protocol(img);
        self.cover_protocols.insert(manhwa_id, protocol);
        self.cover_protocols.get_mut(&manhwa_id)
    }

    /// Same as get_cover_protocol but for the Discover cache namespace.
    pub fn get_discover_cover_protocol(
        &mut self,
        discover_id: i64,
    ) -> Option<&mut StatefulProtocol> {
        if self.discover_cover_protocols.contains_key(&discover_id) {
            return self.discover_cover_protocols.get_mut(&discover_id);
        }
        let img = self.discover_cover_cache.get(discover_id)?.clone();
        let picker = self.picker.as_mut()?;
        let protocol = picker.new_resize_protocol(img);
        self.discover_cover_protocols.insert(discover_id, protocol);
        self.discover_cover_protocols.get_mut(&discover_id)
    }

    /// Same as get_cover_protocol but for the Search cache namespace.
    pub fn get_search_cover_protocol(&mut self, result_id: i64) -> Option<&mut StatefulProtocol> {
        if self.search_cover_protocols.contains_key(&result_id) {
            return self.search_cover_protocols.get_mut(&result_id);
        }
        let img = self.search_cover_cache.get(result_id)?.clone();
        let picker = self.picker.as_mut()?;
        let protocol = picker.new_resize_protocol(img);
        self.search_cover_protocols.insert(result_id, protocol);
        self.search_cover_protocols.get_mut(&result_id)
    }

    // -----------------------------------------------------------------------
    // Discover
    // -----------------------------------------------------------------------

    /// Load undismissed discoveries from the DB and spawn a background preload
    /// for any covers not yet on disk. Called when opening the Discover screen
    /// and whenever the coordinator signals new finds.
    pub async fn refresh_discoveries(&mut self) -> Result<()> {
        self.discoveries = db::fetch_discoveries(&self.pool).await?;
        let list: Vec<(i64, Option<String>)> = self
            .discoveries
            .iter()
            .map(|d| (d.id, d.cover_url.clone()))
            .collect();
        tokio::spawn(crate::cover_cache::preload_covers(
            self.discover_cover_cache.cache_dir().clone(),
            list,
        ));
        if self.discover_sel >= self.discoveries.len() {
            self.discover_sel = self.discoveries.len().saturating_sub(1);
        }
        Ok(())
    }

    /// Fetch the selected discovery's full series data and insert into the
    /// library. Removes the entry from discovered_manhwa on success and spawns
    /// a cover preload for the library copy.
    pub fn do_add_discovery(&mut self) {
        let discovery = match self.discoveries.get(self.discover_sel) {
            Some(d) => d.clone(),
            None => return,
        };
        if !self.registry.contains_key(discovery.source.as_str()) {
            self.discover_error = Some(source_unavailable(&discovery.source));
            return;
        }

        self.discover_adding = true;
        self.discover_error = None;
        let (discovery_id, source) = (discovery.id, discovery.source.clone());
        self.spawn_series_fetch(discovery.source, discovery.source_url, move |result| {
            AppEvent::DiscoveryAddDone {
                discovery_id,
                source,
                result,
            }
        });
    }

    async fn on_discovery_add_done(
        &mut self,
        discovery_id: i64,
        source: String,
        result: std::result::Result<SeriesData, String>,
    ) -> Result<()> {
        self.discover_adding = false;
        let series = match result {
            Ok(s) => s,
            Err(e) => {
                self.discover_error = Some(format!("Fetch failed: {e}"));
                return Ok(());
            }
        };

        match db::insert_manhwa_with_chapters(&self.pool, &series, &source).await {
            Ok(new_id) => {
                let _ = db::delete_discovery(&self.pool, discovery_id).await;
                self.reload_manhwa().await?;
                tokio::spawn(crate::cover_cache::preload_covers(
                    self.cover_cache.cache_dir().clone(),
                    vec![(new_id, series.cover_url.clone())],
                ));
                self.refresh_discoveries().await?;
                self.set_msg(format!("Added: {}", series.title));
            }
            Err(e) => {
                self.discover_error = Some(e.to_string());
            }
        }
        Ok(())
    }

    /// Dismiss the selected discovery (soft-delete so it won't resurface on
    /// future discovery polls).
    pub async fn do_dismiss_discovery(&mut self) -> Result<()> {
        let id = match self.discoveries.get(self.discover_sel) {
            Some(d) => d.id,
            None => return Ok(()),
        };
        db::dismiss_discovery(&self.pool, id).await?;
        self.discover_cover_protocols.remove(&id);
        self.discover_cover_cache.invalidate(id);
        self.refresh_discoveries().await?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Spawned-task helpers
// ---------------------------------------------------------------------------

/// Tracks the one in-flight search: `start` hands out a sequence number,
/// `finish` accepts only the current one, so a cancelled or superseded
/// search's late result is dropped.
#[derive(Debug, Default)]
pub struct SearchJob {
    last_seq: u64,
    current: Option<u64>,
}

impl SearchJob {
    pub fn start(&mut self) -> u64 {
        self.last_seq += 1;
        self.current = Some(self.last_seq);
        self.last_seq
    }

    /// Returns whether a search was running.
    pub fn cancel(&mut self) -> bool {
        self.current.take().is_some()
    }

    /// Returns whether `seq` is the running search (and marks it finished).
    pub fn finish(&mut self, seq: u64) -> bool {
        if self.current == Some(seq) {
            self.current = None;
            true
        } else {
            false
        }
    }

    pub fn running(&self) -> bool {
        self.current.is_some()
    }
}

/// How long a status-bar message stays visible.
pub const STATUS_MSG_TTL: Duration = Duration::from_secs(2);

/// True once a message set at `set_at` has been visible for `ttl` as of `now`.
pub fn msg_expired(set_at: Instant, now: Instant, ttl: Duration) -> bool {
    now.saturating_duration_since(set_at) >= ttl
}

/// Where the library cursor goes after the visible list changed: the same
/// series if it is still shown, else the old index clamped into the list.
pub(crate) fn reselect(prev_id: Option<i64>, visible_ids: &[i64], prev_index: usize) -> usize {
    if let Some(id) = prev_id {
        if let Some(i) = visible_ids.iter().position(|&v| v == id) {
            return i;
        }
    }
    prev_index.min(visible_ids.len().saturating_sub(1))
}

#[cfg(test)]
mod msg_tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn expiry_is_relative_to_when_set() {
        let t0 = Instant::now();
        let ttl = Duration::from_secs(2);
        assert!(!msg_expired(t0, t0 + Duration::from_millis(1999), ttl));
        assert!(msg_expired(t0, t0 + ttl, ttl));
        // A message set later is not expired by an earlier message's age.
        let t1 = t0 + Duration::from_millis(1900);
        assert!(!msg_expired(t1, t0 + Duration::from_millis(2100), ttl));
    }

    #[test]
    fn now_before_set_is_not_expired() {
        let t0 = Instant::now();
        assert!(!msg_expired(
            t0 + Duration::from_secs(1),
            t0,
            Duration::from_secs(2)
        ));
    }
}

#[cfg(test)]
mod reselect_tests {
    use super::reselect;

    #[test]
    fn follows_the_series_when_the_order_changes() {
        assert_eq!(reselect(Some(7), &[3, 9, 7, 1], 0), 2);
    }

    #[test]
    fn clamps_when_the_series_is_gone() {
        assert_eq!(reselect(Some(7), &[3, 9], 2), 1);
        assert_eq!(reselect(Some(7), &[3, 9, 1], 1), 1);
    }

    #[test]
    fn empty_list_and_no_previous_selection() {
        assert_eq!(reselect(Some(7), &[], 4), 0);
        assert_eq!(reselect(None, &[5, 6, 8], 9), 2);
        assert_eq!(reselect(None, &[5, 6, 8], 1), 1);
    }
}

#[cfg(test)]
mod task_tests {
    use super::*;
    use crate::db::tests::{series, test_pool};
    use crate::scraper::{Scraper, SearchResult, SeriesData};
    use async_trait::async_trait;

    // --- SearchJob: start / done / cancel transitions -----------------------

    #[test]
    fn finished_search_is_accepted_once() {
        let mut j = SearchJob::default();
        let s = j.start();
        assert!(j.running());
        assert!(j.finish(s));
        assert!(!j.running());
        assert!(!j.finish(s), "a result must not be applied twice");
    }

    #[test]
    fn cancelled_search_result_is_dropped() {
        let mut j = SearchJob::default();
        let s = j.start();
        assert!(j.cancel());
        assert!(!j.running());
        assert!(!j.finish(s));
        assert!(!j.cancel(), "nothing left to cancel");
    }

    #[test]
    fn superseded_search_result_is_dropped() {
        let mut j = SearchJob::default();
        let old = j.start();
        let new = j.start();
        assert!(!j.finish(old));
        assert!(j.running());
        assert!(j.finish(new));
    }

    // --- search_registry ----------------------------------------------------

    /// Answers search with one result titled after itself, or fails.
    struct Fake {
        name: &'static str,
        fail: bool,
    }

    #[async_trait]
    impl Scraper for Fake {
        fn source_name(&self) -> &'static str {
            self.name
        }
        async fn search(&self, q: &str) -> Result<Vec<SearchResult>> {
            if self.fail {
                anyhow::bail!("down");
            }
            Ok(vec![SearchResult {
                title: format!("{} {q}", self.name),
                cover_url: None,
                source_url: format!("https://{}/{q}", self.name),
                pub_status: "ongoing".into(),
                source: self.name.into(),
            }])
        }
        async fn get_series(&self, url: &str) -> Result<SeriesData> {
            if self.fail {
                anyhow::bail!("down");
            }
            Ok(series(3, url))
        }
        async fn get_chapter_image_urls(&self, _: &str) -> Result<Vec<String>> {
            Ok(vec![])
        }
    }

    fn registry(entries: &[(&'static str, bool)]) -> Registry {
        let mut r = Registry::new();
        for &(name, fail) in entries {
            r.insert(name, Box::new(Fake { name, fail }));
        }
        r
    }

    #[tokio::test]
    async fn search_merges_in_source_order_and_labels_errors() {
        let reg = registry(&[("asura", false), ("mangack", true), ("mangadex", false)]);
        let (results, errors) = search_registry(&reg, "q").await;
        let titles: Vec<_> = results.iter().map(|r| r.title.as_str()).collect();
        assert_eq!(titles, vec!["mangadex q", "asura q"]);
        assert_eq!(errors, vec!["MangaCK: down".to_string()]);
    }

    #[tokio::test]
    async fn search_with_no_sources_says_so() {
        let (results, errors) = search_registry(&Registry::new(), "q").await;
        assert!(results.is_empty());
        assert_eq!(errors.len(), 1);
    }

    // --- App event flow (needs the test database) ---------------------------

    async fn test_app(reg: Registry) -> Option<(App, mpsc::UnboundedReceiver<AppEvent>)> {
        let pool = test_pool().await?;
        let config = crate::config::parse_config(
            "[notifications]\nenabled = false\npoll_interval_minutes = 30\n[sources]\n",
        )
        .unwrap();
        let (tx, rx) = mpsc::unbounded_channel();
        let mut app = App::new(pool, None, config, tx).await.unwrap();
        app.registry = Arc::new(reg);
        Some((app, rx))
    }

    fn key(code: KeyCode) -> AppEvent {
        AppEvent::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    /// A chapter open in the Reader with every page loaded and the viewer
    /// (`sleep page`, see `reader::test_session`) launched.
    async fn reader_with_loaded_chapter(app: &mut App, url: &str, page: &str) -> (i64, i64) {
        let mid =
            db::insert_manhwa_with_chapters(&app.pool, &crate::db::tests::series(3, url), "asura")
                .await
                .unwrap();
        let ch = db::fetch_chapters(&app.pool, mid).await.unwrap().remove(0);
        let cid = ch.id;
        db::start_chapter(&app.pool, cid).await.unwrap(); // what opening a chapter does
        app.screen = Screen::Reader {
            manhwa_id: mid,
            chapter_id: cid,
        };
        app.reader = Some(crate::reader::test_session(ch, &[Some(page)]));
        app.handle_event(AppEvent::Tick).await.unwrap();
        assert!(app.reader.as_ref().is_some_and(|r| r.viewer_open()));
        (mid, cid)
    }

    async fn completed(app: &App, mid: i64, cid: i64) -> bool {
        db::fetch_chapters(&app.pool, mid)
            .await
            .unwrap()
            .into_iter()
            .find(|c| c.id == cid)
            .unwrap()
            .completed
    }

    #[tokio::test]
    async fn esc_in_the_reader_does_not_mark_the_chapter_read() {
        let Some((mut app, _rx)) = test_app(registry(&[])).await else {
            return;
        };
        let (mid, cid) = reader_with_loaded_chapter(&mut app, "https://x/esc-reader", "30").await;
        app.handle_event(key(KeyCode::Esc)).await.unwrap();
        assert_eq!(app.screen, Screen::Detail { manhwa_id: mid });
        assert!(app.reader.is_none(), "Esc must close the session");
        assert!(
            !completed(&app, mid, cid).await,
            "Esc marked the chapter read"
        );
    }

    #[tokio::test]
    async fn closing_the_viewer_marks_the_chapter_read() {
        let Some((mut app, _rx)) = test_app(registry(&[])).await else {
            return;
        };
        let (mid, cid) = reader_with_loaded_chapter(&mut app, "https://x/close-viewer", "0").await;
        for _ in 0..500 {
            if app.screen
                != (Screen::Reader {
                    manhwa_id: mid,
                    chapter_id: cid,
                })
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
            app.handle_event(AppEvent::Tick).await.unwrap();
        }
        assert_eq!(app.screen, Screen::Detail { manhwa_id: mid });
        assert!(app.reader.is_none());
        assert!(completed(&app, mid, cid).await);
    }

    #[tokio::test]
    async fn esc_cancels_a_running_search_and_its_late_result_is_ignored() {
        let Some((mut app, _rx)) = test_app(registry(&[("mangadex", false)])).await else {
            return;
        };
        app.screen = Screen::Search;
        app.add_search_query = "solo".into();
        app.start_search();
        assert!(
            app.add_search_loading,
            "loading flag must be set before the result arrives"
        );
        let seq = app.search_job.last_seq;

        app.handle_event(key(KeyCode::Esc)).await.unwrap();
        assert!(!app.add_search_loading);
        assert!(!app.search_job.running());
        assert_eq!(app.screen, Screen::Search);

        app.handle_event(AppEvent::SearchDone {
            seq,
            results: vec![],
            errors: vec!["late".into()],
        })
        .await
        .unwrap();
        assert!(
            app.add_search_error.is_none(),
            "cancelled search result was applied"
        );
        assert!(app.add_search_input_active);
    }

    fn press(c: KeyCode) -> AppEvent {
        AppEvent::Key(KeyEvent::new(c, KeyModifiers::NONE))
    }

    #[tokio::test]
    async fn question_mark_opens_help_outside_the_search_input() {
        let Some((mut app, _rx)) = test_app(Registry::new()).await else {
            return;
        };
        assert!(
            app.add_search_input_active,
            "rests at true off the Search screen"
        );
        app.handle_event(press(KeyCode::Char('?'))).await.unwrap();
        assert!(app.show_help);
        app.handle_event(press(KeyCode::Char('x'))).await.unwrap();
        assert!(!app.show_help);
        // Typing '?' into the Add query must not open help.
        app.screen = Screen::Search;
        app.handle_event(press(KeyCode::Char('?'))).await.unwrap();
        assert!(!app.show_help);
        assert_eq!(app.add_search_query, "?");
    }

    #[tokio::test]
    async fn remapped_back_and_open_letters_are_typed_in_the_search_input() {
        let Some((mut app, _rx)) = test_app(Registry::new()).await else {
            return;
        };
        app.keys.back = "h".into();
        app.keys.open = "l".into();
        app.screen = Screen::Search;
        for c in "hello".chars() {
            app.handle_event(press(KeyCode::Char(c))).await.unwrap();
        }
        assert_eq!(app.screen, Screen::Search);
        assert_eq!(app.add_search_query, "hello");
        assert!(!app.add_search_loading);
        app.handle_event(press(KeyCode::Esc)).await.unwrap();
        assert_eq!(app.screen, Screen::Library);
    }

    #[tokio::test]
    async fn library_selection_follows_the_series_across_a_reload() {
        let Some((mut app, _rx)) = test_app(Registry::new()).await else {
            return;
        };
        for (i, t) in ["a", "b", "c"].iter().enumerate() {
            let mut s = crate::db::tests::series(1, &format!("https://x/sel{i}"));
            s.title = t.to_string();
            crate::db::insert_manhwa_with_chapters(&app.pool, &s, "mangadex")
                .await
                .unwrap();
        }
        app.reload_manhwa().await.unwrap();
        app.sort_mode = SortMode::Title;
        app.library_sel = 1;
        let id = app.selected_manhwa_id().unwrap();
        // A new series sorting before the selection shifts it down one.
        let mut s = crate::db::tests::series(1, "https://x/sel-new");
        s.title = "0".into();
        crate::db::insert_manhwa_with_chapters(&app.pool, &s, "mangadex")
            .await
            .unwrap();
        app.reload_manhwa().await.unwrap();
        assert_eq!(app.library_sel, 2);
        assert_eq!(app.selected_manhwa_id(), Some(id));
    }

    #[tokio::test]
    async fn refresh_of_a_deleted_series_says_so() {
        let Some((mut app, _rx)) = test_app(Registry::new()).await else {
            return;
        };
        let s = crate::db::tests::series(1, "https://x/gone");
        let id = crate::db::insert_manhwa_with_chapters(&app.pool, &s, "mangadex")
            .await
            .unwrap();
        crate::db::delete_manhwa(&app.pool, id).await.unwrap();
        let result = crate::poll::refresh(&app.pool, &app.registry, id).await;
        assert!(matches!(result, Err(RefreshError::Gone)), "{result:?}");
        app.handle_event(AppEvent::RefreshDone {
            manhwa_id: id,
            result,
        })
        .await
        .unwrap();
        assert_eq!(
            app.status_msg.as_deref(),
            Some("Refresh skipped: series no longer in library")
        );
    }

    #[tokio::test]
    async fn refresh_db_error_is_not_mislabelled_as_deleted() {
        let Some((mut app, _rx)) = test_app(Registry::new()).await else {
            return;
        };
        let s = crate::db::tests::series(1, "https://x/dberr");
        let id = crate::db::insert_manhwa_with_chapters(&app.pool, &s, "mangadex")
            .await
            .unwrap();
        app.pool.close().await;
        let result = crate::poll::refresh(&app.pool, &app.registry, id).await;
        assert!(matches!(result, Err(RefreshError::Db(_))), "{result:?}");
        let r = app
            .handle_event(AppEvent::RefreshDone {
                manhwa_id: id,
                result,
            })
            .await;
        assert!(r.is_err(), "a database failure must propagate");
        assert_ne!(
            app.status_msg.as_deref(),
            Some("Refresh skipped: series no longer in library")
        );
    }

    #[tokio::test]
    async fn opening_the_library_filter_keeps_the_selected_series() {
        let Some((mut app, _rx)) = test_app(Registry::new()).await else {
            return;
        };
        for (i, t) in ["a", "b", "c"].iter().enumerate() {
            let mut s = crate::db::tests::series(1, &format!("https://x/flt{i}"));
            s.title = t.to_string();
            crate::db::insert_manhwa_with_chapters(&app.pool, &s, "mangadex")
                .await
                .unwrap();
        }
        app.reload_manhwa().await.unwrap();
        app.sort_mode = SortMode::Title;
        app.search_query = "c".into(); // an active filter showing only "c"
        app.library_sel = 0;
        let id = app.selected_manhwa_id().unwrap();
        app.handle_event(press(KeyCode::Char('/'))).await.unwrap();
        assert!(app.search_query.is_empty());
        assert_eq!(
            app.selected_manhwa_id(),
            Some(id),
            "cursor must stay on the same series"
        );
    }

    #[tokio::test]
    async fn search_result_arrives_as_an_event() {
        let Some((mut app, mut rx)) = test_app(registry(&[("mangadex", false)])).await else {
            return;
        };
        app.screen = Screen::Search;
        app.add_search_query = "solo".into();
        app.start_search();
        let ev = rx.recv().await.unwrap();
        app.handle_event(ev).await.unwrap();
        assert!(!app.add_search_loading);
        assert_eq!(app.add_search_results.len(), 1);
        assert!(!app.add_search_input_active);
    }

    #[tokio::test]
    async fn disabled_source_is_never_fetched_for_add() {
        let Some((mut app, _rx)) = test_app(Registry::new()).await else {
            return;
        };
        app.screen = Screen::Search;
        app.add_search_results = vec![SearchResult {
            title: "t".into(),
            cover_url: None,
            source_url: "https://x/t".into(),
            pub_status: "ongoing".into(),
            source: "asura".into(),
        }];
        app.do_add_manhwa();
        assert!(!app.add_search_loading);
        assert!(app
            .add_search_error
            .as_deref()
            .unwrap_or("")
            .contains("disabled"));
    }

    #[tokio::test]
    async fn refresh_applies_new_chapters_without_claiming() {
        let Some((mut app, mut rx)) = test_app(registry(&[("mangadex", false)])).await else {
            return;
        };
        let url = "https://x/refresh";
        let id = db::insert_manhwa_with_chapters(&app.pool, &series(1, url), "mangadex")
            .await
            .unwrap();
        app.open_detail(id).await.unwrap();
        assert_eq!(app.chapter_list.len(), 1);

        app.handle_event(key(KeyCode::Char('R'))).await.unwrap();
        assert_eq!(
            app.refreshing,
            Some(id),
            "refresh flag must be set before the result arrives"
        );
        let ev = rx.recv().await.unwrap();
        app.handle_event(ev).await.unwrap();

        assert_eq!(app.refreshing, None);
        assert_eq!(
            app.chapter_list.len(),
            3,
            "fetched chapters were not applied"
        );
        let unclaimed: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM chapter WHERE manhwa_id = $1 AND notified_at IS NULL",
        )
        .bind(id)
        .fetch_one(&app.pool)
        .await
        .unwrap();
        assert_eq!(
            unclaimed, 2,
            "refresh must leave new chapters for the notifying poller"
        );
    }

    #[tokio::test]
    async fn failed_refresh_marks_the_series_failing() {
        let Some((mut app, mut rx)) = test_app(registry(&[("mangadex", true)])).await else {
            return;
        };
        let id = db::insert_manhwa_with_chapters(&app.pool, &series(1, "https://x/rf"), "mangadex")
            .await
            .unwrap();
        app.open_detail(id).await.unwrap();

        app.handle_event(key(KeyCode::Char('R'))).await.unwrap();
        let ev = rx.recv().await.unwrap();
        app.handle_event(ev).await.unwrap();

        assert!(app
            .status_msg
            .as_deref()
            .unwrap_or("")
            .starts_with("Refresh failed"));
        let m = app.current_manhwa.as_ref().unwrap();
        assert_eq!(m.last_error.as_deref(), Some("down"));
        assert!(
            m.failing_since.is_some(),
            "the detail view must see the failure"
        );
    }

    #[tokio::test]
    async fn poll_now_key_wakes_the_coordinator() {
        let Some((mut app, _rx)) = test_app(Registry::new()).await else {
            return;
        };
        let poll_now = app.poll_now.clone();
        app.handle_event(key(KeyCode::Char('p'))).await.unwrap();
        tokio::time::timeout(Duration::from_millis(100), poll_now.notified())
            .await
            .expect("poll_now key did not notify");
    }
}
