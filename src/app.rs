#![forbid(unsafe_code)]

mod folders;
mod reading;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use egui::{Color32, Label, RichText, ScrollArea, TextEdit, TextWrapMode};
use url::Url;
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, KeyCode, ModifiersState, NamedKey, PhysicalKey};
use winit::platform::wayland::WindowAttributesExtWayland;
use winit::window::{Fullscreen, Window, WindowId};

use crate::articles::{CachedFeed, DeletedArticle, Status};
use crate::feed::full::Content;
use crate::render::Painter;
use crate::store::{self, CacheError, RemovedCache, Store, Subscription};
use crate::worker::{Client, FeedRequest, FeedSource, MAX_ACTIVE};
use folders::{Folder, FolderDialog};
use reading::Headlines;

const MAX_UNDO: usize = 5;

enum Deletion {
    Articles {
        url: Url,
        deleted: Vec<DeletedArticle>,
    },
    Feed {
        index: usize,
        subscription: Subscription,
        cache: RemovedCache,
    },
}

enum Notification {
    Repaint(Instant),
    Import(Client, Result<Option<Vec<Subscription>>>),
    Export(Result<bool>),
    Fetch(Box<(Client, FetchReport)>),
    Article(Box<(Client, ArticleRequest, Result<Content>)>),
}

struct ArticleRequest {
    feed: Url,
    id: String,
    url: Url,
    number: u64,
}

#[derive(Default)]
enum ArticleView {
    #[default]
    Feed,
    Loading,
    Ready {
        content: Content,
        show_full: bool,
    },
    Failed,
}

impl ArticleView {
    fn visible(&self) -> Option<&Content> {
        match self {
            Self::Ready {
                content,
                show_full: true,
            } => Some(content),
            _ => None,
        }
    }

    fn toggle(&mut self) {
        if let Self::Ready { show_full, .. } = self {
            *show_full = !*show_full;
        }
    }
}

enum FetchTarget {
    Selected(usize),
    All,
    Failed,
}

enum FetchProblem {
    Failed(String),
    NeedsLocalApproval,
    NotStarted,
}

impl FetchProblem {
    fn failed(error: anyhow::Error) -> Self {
        Self::Failed(crate::feed::clean_title(&format!("{error:#}")))
    }

    fn message(&self) -> &str {
        match self {
            Self::Failed(message) => message,
            Self::NeedsLocalApproval => "Allow local access, then fetch this feed.",
            Self::NotStarted => "The worker stopped before this feed could start.",
        }
    }
}

struct SavedFeed {
    title: String,
    new_count: usize,
}

struct FetchProgress {
    stop: AtomicBool,
    pending: AtomicUsize,
    total: usize,
}

impl FetchProgress {
    fn new(total: usize) -> Self {
        Self {
            stop: AtomicBool::new(false),
            pending: AtomicUsize::new(0),
            total,
        }
    }

    // Keep only the newest count between frames. The final report wakes the
    // reader itself. Neither atomic publishes any other data.
    fn record(&self, completed: usize) -> bool {
        self.pending.swap(completed, Ordering::Relaxed) == 0 && completed < self.total
    }

    fn take(&self) -> usize {
        self.pending.swap(0, Ordering::Relaxed)
    }
}

struct FetchReport {
    outcomes: Vec<(usize, Url, Result<SavedFeed, FetchProblem>)>,
    cancelled: usize,
    evictions: Evictions,
}

#[derive(Default)]
struct Evictions {
    files: HashSet<PathBuf>,
    rebuild: bool,
}

impl Evictions {
    fn record(&mut self, path: &Path) {
        // Unsubscribed files can also be evicted. Bound the whole batch,
        // including a long series of partial saves.
        if self.files.len() == store::MAX_FEEDS {
            self.rebuild = true;
        } else {
            self.files.insert(path.to_owned());
        }
    }
}

fn refresh(
    store: &Store,
    subscriptions: Vec<(usize, Subscription)>,
    stop: &AtomicBool,
    source: &mut impl FeedSource,
    mut progress: impl FnMut(usize),
) -> FetchReport {
    let count = subscriptions.len();
    let mut report = FetchReport {
        outcomes: Vec::with_capacity(count),
        cancelled: 0,
        evictions: Evictions::default(),
    };
    let mut writer = store.cache_writer();
    let mut pending = subscriptions.into_iter();
    let mut active = [const { None }; MAX_ACTIVE];
    let mut retry = None;
    loop {
        let unconditional = retry.is_some();
        let request = if !stop.load(Ordering::Relaxed)
            && let Some(slot) = active.iter().position(Option::is_none)
            && let Some((index, sub)) = retry.take().or_else(|| pending.next())
        {
            let problem = if !sub.local_access && crate::feed::local_candidate(&sub.url) {
                Some(FetchProblem::NeedsLocalApproval)
            } else if let Err(error) = &writer {
                let message =
                    crate::feed::clean_title(&format!("Could not open article cache: {error:#}"));
                Some(FetchProblem::Failed(message))
            } else {
                None
            };
            if let Some(problem) = problem {
                report.outcomes.push((index, sub.url, Err(problem)));
                progress(report.outcomes.len());
                continue;
            }
            let condition = if unconditional {
                None
            } else {
                store.condition(&sub.url)
            };
            // Stop may have been pressed while checking the disk cache.
            if stop.load(Ordering::Relaxed) {
                report.cancelled += 1;
                continue;
            }
            let (_, subscription, condition) = &*active[slot].insert((index, sub, condition));
            let validator = condition.as_ref().map(|(value, _)| value);
            if count == 1 {
                FeedRequest::Single(subscription, validator)
            } else {
                FeedRequest::Start(slot, subscription, validator)
            }
        } else if active.iter().any(Option::is_some) {
            FeedRequest::Next // Drain the active jobs, including after Stop.
        } else {
            break;
        };

        // The launcher may return an earlier result while accepting new work.
        // Only the original subscription is allowed to select a cache file.
        let can_queue = matches!(request, FeedRequest::Start(..));
        let completed = match source.fetch(request) {
            Ok(None) if can_queue => continue,
            Ok(None) => Err(anyhow::anyhow!("Missing feed response")),
            Ok(Some(reply)) => active
                .get_mut(reply.slot)
                .and_then(Option::take)
                .map(|job| (job, reply.result))
                .context("Unexpected feed slot"),
            Err(error) => Err(error),
        };
        let ((index, sub, condition), result) = match completed {
            Ok(completed) => completed,
            Err(error) => {
                source.abort();
                let message = crate::feed::clean_title(&format!("{error:#}"));
                for (index, sub, _) in active.into_iter().flatten() {
                    report.outcomes.push((
                        index,
                        sub.url,
                        Err(FetchProblem::Failed(message.clone())),
                    ));
                }
                if !stop.load(Ordering::Relaxed) {
                    report.outcomes.extend(
                        pending
                            .by_ref()
                            .map(|(index, sub)| (index, sub.url, Err(FetchProblem::NotStarted))),
                    );
                }
                break;
            }
        };
        // Finish the cache write before replacing this slot. No reply queue.
        let saved = result.map_err(FetchProblem::failed).and_then(|update| {
            let cache = writer.as_mut().map_err(|_| FetchProblem::NotStarted)?;
            cache
                .save_feed_with_evictions(
                    &sub.url,
                    update,
                    condition.map(|(_, stamp)| stamp),
                    |path| {
                        report.evictions.record(path);
                    },
                )
                .map_err(FetchProblem::failed)
        });
        let outcome = match saved {
            Ok(None) => {
                if stop.load(Ordering::Relaxed) {
                    report.cancelled += 1;
                } else {
                    retry = Some((index, sub));
                }
                continue;
            }
            Err(error) => Err(error),
            Ok(Some((count, title))) => {
                // The same feed can be evicted and later repopulated in this batch.
                if !report.evictions.files.is_empty() {
                    report.evictions.files.remove(&store.article_path(&sub.url));
                }
                Ok(SavedFeed {
                    title: if sub.title.is_empty() {
                        title
                    } else {
                        String::new()
                    },
                    new_count: count,
                })
            }
        };
        report.outcomes.push((index, sub.url, outcome));
        progress(report.outcomes.len());
    }
    report.cancelled += pending.len() + usize::from(retry.is_some());
    report
}

const GROUP_LABELS: [[&str; 2]; 2] = [["▼ Feeds", "▶ Feeds"], ["▼ YouTube", "▶ YouTube"]];

fn group_index(url: &Url) -> usize {
    usize::from(crate::feed::youtube_channel_id(url).is_some())
}

#[derive(Default)]
struct NewCounts {
    by_feed: HashMap<Url, usize>,
    totals: [usize; 2],
    folders: BTreeMap<String, Folder>,
}

impl NewCounts {
    // Rebuild membership only on subscription changes. Never open another
    // feed's article cache to move a subscription or update a folder badge.
    fn regroup(&mut self, feeds: &[Subscription]) {
        self.totals = [0; 2];
        for folder in self.folders.values_mut() {
            folder.members.clear();
            folder.new_count = 0;
        }
        for (index, feed) in feeds.iter().enumerate() {
            let count = self.by_feed.get(&feed.url).copied().unwrap_or(0);
            if feed.folder.is_empty() {
                self.totals[group_index(&feed.url)] += count;
            } else {
                let folder = match self.folders.get_mut(&feed.folder) {
                    Some(folder) => folder,
                    None => self.folders.entry(feed.folder.clone()).or_default(),
                };
                folder.members.push(index);
                folder.new_count += count;
            }
        }
        self.folders.retain(|_, folder| !folder.members.is_empty());
    }

    // Read one bounded cache at a time; retain only the counts.
    fn load<'a>(&mut self, store: &Store, feeds: impl Iterator<Item = &'a Subscription>) {
        for feed in feeds {
            if let Ok(cache) = store.load_cache(&feed.url) {
                self.set(feed, cache.new_count());
            }
        }
    }

    fn total(&mut self, feed: &Subscription) -> &mut usize {
        if let Some(folder) = self.folders.get_mut(&feed.folder) {
            &mut folder.new_count
        } else {
            &mut self.totals[group_index(&feed.url)]
        }
    }

    fn set(&mut self, feed: &Subscription, count: usize) -> bool {
        let old = if let Some(value) = self.by_feed.get_mut(&feed.url) {
            if *value == count {
                return false;
            }
            std::mem::replace(value, count)
        } else {
            self.by_feed.insert(feed.url.clone(), count);
            0
        };
        // Each feed contributes once, bounded by MAX_FEEDS * MAX_ARTICLES.
        let total = self.total(feed);
        *total = *total - old + count;
        true
    }

    fn clear(&mut self) {
        self.by_feed.clear();
        self.totals = [0; 2];
        for folder in self.folders.values_mut() {
            folder.new_count = 0;
        }
    }

    fn remove(&mut self, feed: &Subscription) {
        if let Some(count) = self.by_feed.remove(&feed.url) {
            *self.total(feed) -= count;
        }
    }
}

pub fn run(mut client: Result<Client>) -> Result<()> {
    let store = Store::open()?;
    let subscriptions = store
        .subscriptions(client.as_mut().ok())
        .context("Reading saved subscriptions")?;
    let event_loop = EventLoop::with_user_event().build()?;
    let proxy = event_loop.create_proxy();
    let ctx = egui::Context::default();
    crate::fonts::install(&ctx);
    ctx.options_mut(|options| options.zoom_with_keyboard = false);
    let repaint_proxy = proxy.clone();
    ctx.set_request_repaint_callback(move |request| {
        if let Some(deadline) = Instant::now().checked_add(request.delay) {
            let _ = repaint_proxy.send_event(Notification::Repaint(deadline));
        }
    });
    let (client, status) = match client {
        Ok(client) => (Some(client), None),
        Err(error) => (None, Some(format!("Fetching unavailable · {error:#}"))),
    };
    let reader = Reader::new(ctx, proxy, store, subscriptions, client, status);
    let mut app = Desktop {
        modifiers: ModifiersState::empty(),
        reader,
        display: None,
        deadline: None,
        error: None,
    };
    event_loop.run_app(&mut app)?;
    app.error.map_or(Ok(()), Err)
}

// The caller has already reserved the gap between the two panes.
fn headline_width(available: f32) -> Option<f32> {
    const MIN_LIST: f32 = 190.0;
    const MIN_BODY: f32 = 380.0;
    (available >= MIN_LIST + MIN_BODY).then(|| (available / 3.0).clamp(MIN_LIST, 320.0))
}

// show_rows only lays out the visible range. A keyboard jump or folder
// move may target a row outside that range.
fn reveal_row(ui: &egui::Ui, first_visible: usize, target: usize, height: f32) {
    let y = (target as f32 - first_visible as f32) * (height + ui.spacing().item_spacing.y);
    let pos = ui.max_rect().left_top() + egui::vec2(0.0, y);
    ui.scroll_to_rect(
        egui::Rect::from_min_size(pos, egui::vec2(1.0, height)),
        None,
    );
}

struct Reader<P = EventLoopProxy<Notification>> {
    ctx: egui::Context,
    proxy: P,
    store: Store,
    subscriptions: Vec<Subscription>,
    subscription_rows: Vec<SubscriptionRow>,
    collapsed: [bool; 2],
    new_counts: NewCounts,
    folder_dialog: Option<FolderDialog>,
    reveal_feed: bool,
    cache: CachedFeed,
    cache_error: Option<CacheError>,
    cache_stamp: Option<store::CacheStamp>,
    confirming_reset: bool,
    selected_feed: Option<usize>,
    selected_article: Option<usize>,
    headlines: Headlines,
    article_view: ArticleView,
    request_number: u64,
    reset_scroll: bool,
    text_size: i32,
    fullscreen: bool,
    bulk_selection: Option<BTreeSet<usize>>,
    undo: VecDeque<Deletion>,
    new_url: String,
    busy: bool,
    fetch_progress: Option<Arc<FetchProgress>>,
    fetch_problems: HashMap<Url, FetchProblem>,
    show_fetch_problems: bool,
    status: Option<String>,
    client: Option<Client>,
}

#[derive(Clone, Copy)]
enum SubscriptionRow {
    Heading(usize),
    Folder(usize),
    Feed(usize),
}

impl<P> Reader<P> {
    fn new(
        ctx: egui::Context,
        proxy: P,
        store: Store,
        subscriptions: Vec<Subscription>,
        client: Option<Client>,
        status: Option<String>,
    ) -> Self {
        let mut new_counts = NewCounts::default();
        new_counts.regroup(&subscriptions);
        new_counts.load(&store, subscriptions.iter().skip(1));
        let mut reader = Self {
            ctx,
            proxy,
            subscription_rows: Vec::with_capacity(
                subscriptions.len() + new_counts.folders.len() + 2,
            ),
            collapsed: [false; 2],
            new_counts,
            folder_dialog: None,
            reveal_feed: false,
            store,
            subscriptions,
            cache: CachedFeed::default(),
            cache_error: None,
            cache_stamp: None,
            confirming_reset: false,
            selected_feed: None,
            selected_article: None,
            headlines: Headlines::default(),
            article_view: ArticleView::Feed,
            request_number: 0,
            reset_scroll: false,
            text_size: 20,
            fullscreen: false,
            bulk_selection: None,
            undo: VecDeque::new(),
            new_url: String::new(),
            busy: false,
            fetch_progress: None,
            fetch_problems: HashMap::new(),
            show_fetch_problems: false,
            status,
            client,
        };
        reader.rebuild_rows();
        if !reader.subscriptions.is_empty() {
            reader.select_feed(0);
        }
        reader
    }

    fn resize_text(&mut self, delta: i32) {
        self.text_size = if delta == 0 {
            20
        } else {
            (self.text_size + delta).clamp(12, 52)
        };
    }

    fn open_article(&mut self, index: Option<usize>) {
        if self.selected_article != index {
            self.article_view = ArticleView::Feed;
            self.reset_scroll = true;
            self.selected_article = index;
        }
    }

    fn publisher(&self) -> Option<&Url> {
        let feed = &self.subscriptions.get(self.selected_feed?)?.url;
        if crate::feed::is_profile_feed(feed) || crate::feed::youtube_channel_id(feed).is_some() {
            return None;
        }
        let article = self.cache.articles.get(self.selected_article?)?;
        article.article_url.as_ref()
    }

    fn begin_article(&mut self) -> Option<ArticleRequest> {
        if self.busy || !matches!(self.article_view, ArticleView::Feed | ArticleView::Failed) {
            return None;
        }
        let url = self.publisher()?.clone();
        self.request_number = self.request_number.wrapping_add(1);
        let request = ArticleRequest {
            feed: self.subscriptions[self.selected_feed?].url.clone(),
            id: self.cache.articles[self.selected_article?].id.clone(),
            url,
            number: self.request_number,
        };
        self.article_view = ArticleView::Loading;
        Some(request)
    }

    fn finish_article(&mut self, request: ArticleRequest, result: Result<Content>) {
        if !matches!(self.article_view, ArticleView::Loading)
            || self.request_number != request.number
            || self.selected_feed.map(|i| &self.subscriptions[i].url) != Some(&request.feed)
            || self.selected_article.map(|i| &self.cache.articles[i].id) != Some(&request.id)
            || self.publisher() != Some(&request.url)
        {
            return;
        }
        self.article_view = match result {
            Ok(content) => {
                self.reset_scroll = true;
                ArticleView::Ready {
                    content,
                    show_full: true,
                }
            }
            Err(_) => ArticleView::Failed,
        };
    }

    fn rebuild_rows(&mut self) {
        let rows = &mut self.subscription_rows;
        rows.clear();
        for (group, hidden) in self.collapsed.into_iter().enumerate() {
            rows.push(SubscriptionRow::Heading(group));
            if hidden {
                continue;
            }
            for (index, feed) in self.subscriptions.iter().enumerate() {
                if feed.folder.is_empty() && group_index(&feed.url) == group {
                    rows.push(SubscriptionRow::Feed(index));
                }
            }
        }
        for folder in self.new_counts.folders.values() {
            if let Some(&first) = folder.members.first() {
                rows.push(SubscriptionRow::Folder(first));
                if !folder.collapsed {
                    rows.extend(folder.members.iter().copied().map(SubscriptionRow::Feed));
                }
            }
        }
    }

    fn toggle_group(&mut self, group: usize) {
        self.collapsed[group] = !self.collapsed[group];
        self.rebuild_rows();
        self.ctx.request_repaint();
    }

    fn toggle_folder(&mut self, first: usize) {
        if let Some(folder) = self
            .new_counts
            .folders
            .get_mut(&self.subscriptions[first].folder)
        {
            folder.collapsed = !folder.collapsed;
            self.rebuild_rows();
            self.ctx.request_repaint();
        }
    }

    fn select_feed(&mut self, index: usize) {
        let selection = self.store.load_selection(&self.subscriptions[index].url);
        self.install_selection(index, selection);
    }

    fn install_selection(
        &mut self,
        index: usize,
        selection: Result<(CachedFeed, Option<store::CacheStamp>), CacheError>,
    ) {
        self.selected_feed = Some(index);
        self.cache_error = None;
        self.confirming_reset = false;
        self.headlines.clear();
        let feed = &self.subscriptions[index];
        self.cache = match selection {
            Ok((cache, stamp)) => {
                self.cache_stamp = stamp;
                self.new_counts.set(feed, self.headlines.index(&cache));
                cache
            }
            Err(error) => {
                self.new_counts.remove(feed);
                self.cache_stamp = None;
                self.cache_error = Some(error);
                CachedFeed::default()
            }
        };
        self.open_article(None);
        self.bulk_selection = None;
    }

    fn apply_subscriptions(&mut self, feeds: Vec<Subscription>) -> Result<()> {
        self.store.save_subscriptions(&feeds)?;
        self.install_subscriptions(feeds);
        Ok(())
    }

    fn install_subscriptions(&mut self, feeds: Vec<Subscription>) {
        let subscribed: HashSet<_> = feeds.iter().map(|feed| &feed.url).collect();
        self.fetch_problems
            .retain(|url, _| subscribed.contains(url));
        self.new_counts
            .by_feed
            .retain(|url, _| subscribed.contains(url));
        self.new_counts.regroup(&feeds);
        self.subscriptions = feeds;
        self.rebuild_rows();
    }

    // Only reload the selection that is current at completion. A user can
    // switch feeds while a fetch is in flight, even after a cache was written.
    fn reconcile_caches(&mut self, evictions: Evictions, mut reload: bool) {
        if evictions.rebuild || !evictions.files.is_empty() {
            self.ctx.request_repaint();
        }
        if evictions.rebuild {
            self.new_counts.clear();
            self.new_counts.load(&self.store, self.subscriptions.iter());
            reload = true;
        } else if !evictions.files.is_empty() {
            for (index, sub) in self.subscriptions.iter().enumerate() {
                if evictions.files.contains(&self.store.article_path(&sub.url)) {
                    self.new_counts.set(sub, 0);
                    reload |= self.selected_feed == Some(index);
                }
            }
        }
        if reload && let Some(index) = self.selected_feed {
            let url = &self.subscriptions[index].url;
            if self.cache_stamp.is_none_or(|stamp| {
                Store::check_cache(&self.store.article_path(url), stamp).is_err()
            }) {
                let id = self
                    .selected_article
                    .and_then(|i| self.cache.articles.get_mut(i))
                    .map(|a| std::mem::take(&mut a.id));
                self.select_feed(index);
                self.selected_article =
                    id.and_then(|id| self.cache.articles.iter().position(|a| a.id == id));
            }
        }
    }

    fn update_headlines(&mut self) {
        if let Some(index) = self.selected_feed {
            let sub = &self.subscriptions[index];
            let count = self.headlines.index(&self.cache);
            if self.new_counts.set(sub, count) {
                self.ctx.request_repaint();
            }
        }
    }

    fn add(&mut self) -> Result<()> {
        let url = crate::feed::new_subscription_url(store::feed_url(&self.new_url)?)?;
        let channel = crate::feed::youtube_channel_id(&url);
        ensure!(
            !self.subscriptions.iter().any(|feed| {
                feed.url == url
                    || channel
                        .is_some_and(|id| crate::feed::youtube_channel_id(&feed.url) == Some(id))
            }),
            "Already subscribed to this feed"
        );
        ensure!(
            self.subscriptions.len() < store::MAX_FEEDS,
            "Subscription limit reached"
        );
        let mut feeds = self.subscriptions.clone();
        let index = feeds.len();
        feeds.push(Subscription {
            url,
            title: String::new(),
            folder: String::new(),
            local_access: false,
            allow_http: false,
        });
        self.apply_subscriptions(feeds)?;
        self.new_url.clear();
        self.status = Some("Feed added".to_owned());
        self.select_feed(index);
        Ok(())
    }

    fn remove(&mut self, index: usize) -> Result<()> {
        let mut feeds = self.subscriptions.clone();
        let subscription = feeds.remove(index);
        let cache = self.store.remove_subscription(&subscription.url, &feeds)?;
        self.install_subscriptions(feeds);
        self.status = Some(match &cache {
            RemovedCache::Retained(error) => {
                format!("Feed removed · Cache kept · Undo restores only the subscription · {error}")
            }
            _ => "Feed removed · Ctrl+Z to undo".to_owned(),
        });
        self.remember(Deletion::Feed {
            index,
            subscription,
            cache,
        });
        if self.subscriptions.is_empty() {
            self.selected_feed = None;
            self.cache_error = None;
            self.cache_stamp = None;
            self.confirming_reset = false;
            self.open_article(None);
            self.bulk_selection = None;
            self.cache = CachedFeed::default();
            self.headlines.clear();
        } else {
            self.select_feed(index.min(self.subscriptions.len() - 1));
        }
        Ok(())
    }

    fn finish_reset(&mut self, discard: bool) -> Result<()> {
        ensure!(
            std::mem::take(&mut self.confirming_reset),
            "Select Reset cache first"
        );
        if !discard {
            return Ok(());
        }
        ensure!(!self.busy, "Wait for the current operation to finish");
        let index = self.selected_feed.context("Select a feed first")?;
        let url = &self.subscriptions[index].url;
        let stamp = self
            .cache_error
            .as_ref()
            .and_then(CacheError::damage)
            .context("This cache cannot be reset")?;
        if let Err(error) = self.store.reset_damaged_cache(url, stamp) {
            self.select_feed(index);
            return Err(error);
        }
        self.undo.retain(|action| match action {
            Deletion::Articles { url: previous, .. } => previous != url,
            Deletion::Feed { subscription, .. } => &subscription.url != url,
        });
        self.fetch_problems.remove(url);
        self.select_feed(index);
        self.status = Some("Cache reset · Use Fetch selected to update this feed".to_owned());
        Ok(())
    }

    fn remember(&mut self, deletion: Deletion) {
        if self.undo.len() == MAX_UNDO {
            self.undo.pop_front();
        }
        self.undo.push_back(deletion);
    }

    fn delete_articles(&mut self, indices: &BTreeSet<usize>) -> Result<()> {
        let index = self.selected_feed.context("Select a feed first")?;
        let url = self.subscriptions[index].url.clone();
        let deleted = self.cache.delete(indices)?;
        let mut evictions = Evictions::default();
        let saved = self.store.save_cache_with_evictions(
            &url,
            &self.cache,
            &mut self.cache_stamp,
            |path| evictions.record(path),
        );
        self.reconcile_caches(evictions, false);
        if let Err(error) = saved {
            // Roll back the in-memory deletion from the last committed file.
            self.select_feed(index);
            return Err(error);
        }
        self.remember(Deletion::Articles { url, deleted });
        self.update_headlines();
        self.open_article(None);
        self.bulk_selection = None;
        self.status = Some(format!(
            "Deleted {} · Ctrl+Z to undo",
            if indices.len() == 1 {
                "1 article".to_owned()
            } else {
                format!("{} articles", indices.len())
            }
        ));
        Ok(())
    }

    fn undo_deletion(&mut self) -> Result<()> {
        let Some(deletion) = self.undo.pop_back() else {
            return Ok(());
        };
        let mut evictions = Evictions::default();
        let result = self.restore(&deletion, &mut evictions);
        self.reconcile_caches(evictions, false);
        if let Err(error) = result {
            self.undo.push_back(deletion);
            return Err(error);
        }
        Ok(())
    }

    fn restore(&mut self, deletion: &Deletion, evictions: &mut Evictions) -> Result<()> {
        match deletion {
            Deletion::Articles { url, deleted } => {
                let index = self
                    .subscriptions
                    .iter()
                    .position(|feed| &feed.url == url)
                    .context("Resubscribe to this feed to restore its articles")?;
                let selected = self.selected_feed == Some(index);
                // Reuse the displayed cache. The save checks its stamp, and a
                // failed edit must reload the original before returning to the UI.
                let (mut cache, mut stamp) = if selected && self.cache_stamp.is_some() {
                    (std::mem::take(&mut self.cache), self.cache_stamp.take())
                } else {
                    self.store.load_selection(url)?
                };
                cache.restore(deleted);
                if let Err(error) =
                    self.store
                        .save_cache_with_evictions(url, &cache, &mut stamp, |path| {
                            evictions.record(path)
                        })
                {
                    if selected {
                        self.select_feed(index);
                    }
                    return Err(error);
                }
                self.install_selection(index, Ok((cache, stamp)));
                self.status = Some("Article deletion undone".to_owned());
            }
            Deletion::Feed {
                index,
                subscription,
                cache,
            } => {
                let url = &subscription.url;
                if let Some(existing) = self.subscriptions.iter().position(|feed| &feed.url == url)
                {
                    self.store
                        .restore_subscription(url, cache, None, |path| evictions.record(path))?;
                    self.select_feed(existing);
                } else {
                    ensure!(
                        self.subscriptions.len() < store::MAX_FEEDS,
                        "Subscription limit reached"
                    );
                    let mut feeds = self.subscriptions.clone();
                    let index = (*index).min(feeds.len());
                    feeds.insert(index, subscription.clone());
                    self.store
                        .restore_subscription(url, cache, Some(&feeds), |path| {
                            evictions.record(path)
                        })?;
                    self.install_subscriptions(feeds);
                    self.select_feed(index);
                }
                self.status = Some(if self.cache_error.is_some() {
                    "Subscription restored · Cached articles, reading history and saved deletions remain unavailable"
                } else {
                    "Feed restored"
                }.to_owned());
            }
        }
        Ok(())
    }

    fn mark_read(&mut self, article: usize, read: bool) -> Result<()> {
        self.set_read(article..article + 1, read)
    }

    fn set_read(&mut self, articles: std::ops::Range<usize>, read: bool) -> Result<()> {
        let index = self.selected_feed.context("Select a feed first")?;
        let url = &self.subscriptions[index].url;
        let mut evictions = Evictions::default();
        let result = self.cache.mark_read(articles, read, |cache| {
            self.store
                .save_cache_with_evictions(url, cache, &mut self.cache_stamp, |path| {
                    evictions.record(path)
                })
        });
        self.reconcile_caches(evictions, result.is_err());
        result?;
        self.update_headlines();
        Ok(())
    }

    fn merge(&mut self, incoming: Vec<Subscription>) -> Result<usize> {
        let mut feeds = self.subscriptions.clone();
        let before = feeds.len();
        let mut seen = feeds
            .iter()
            .map(|feed| crate::feed::profile_feed_url(feed.url.clone()))
            .collect::<Result<HashSet<_>>>()?;
        feeds.extend(
            incoming
                .into_iter()
                .filter(|feed| seen.insert(feed.url.clone())),
        );
        ensure!(
            feeds.len() <= store::MAX_FEEDS,
            "Import would exceed the subscription limit"
        );
        let added = feeds.len() - before;
        if added > 0 {
            self.apply_subscriptions(feeds)?;
            if self.selected_feed.is_none() {
                self.select_feed(0);
            }
            let added_feeds = self
                .subscriptions
                .iter()
                .enumerate()
                .skip(before)
                .filter(|(index, _)| self.selected_feed != Some(*index))
                .map(|(_, sub)| sub);
            self.new_counts.load(&self.store, added_feeds);
        }
        Ok(added)
    }

    fn set_local_access(&mut self, index: usize, enabled: bool) -> Result<()> {
        let mut feeds = self.subscriptions.clone();
        let feed = &mut feeds[index];
        ensure!(
            crate::feed::local_candidate(&feed.url),
            "This feed does not have a local address"
        );
        feed.local_access = enabled;
        self.apply_subscriptions(feeds)?;
        self.status = Some(if enabled {
            "Local access approved for this feed".to_owned()
        } else {
            "Local access removed for this feed".to_owned()
        });
        Ok(())
    }

    fn set_http_access(&mut self, index: usize, enabled: bool) -> Result<()> {
        let mut feeds = self.subscriptions.clone();
        let feed = &mut feeds[index];
        ensure!(
            crate::feed::public_http_candidate(&feed.url),
            "Select a public HTTP feed"
        );
        feed.allow_http = enabled;
        self.apply_subscriptions(feeds)?;
        self.status = Some(
            if enabled {
                "HTTP approved for this feed"
            } else {
                "HTTPS required for this feed"
            }
            .to_owned(),
        );
        Ok(())
    }

    fn fetch_targets(&self, target: FetchTarget) -> Vec<(usize, Subscription)> {
        if let FetchTarget::Selected(index) = target {
            return vec![(index, self.subscriptions[index].clone())];
        }
        self.subscriptions
            .iter()
            .enumerate()
            .filter(|(_, feed)| {
                !matches!(target, FetchTarget::Failed)
                    || matches!(
                        self.fetch_problems.get(&feed.url),
                        Some(FetchProblem::Failed(_))
                    )
            })
            .map(|(index, feed)| (index, feed.clone()))
            .collect()
    }

    fn finish_fetch(&mut self, report: FetchReport) -> String {
        let FetchReport {
            outcomes,
            cancelled,
            evictions,
        } = report;
        let mut reload = false;
        let mut filled_titles = Vec::new();
        let mut updated = 0;
        let mut failed = 0;
        let mut skipped = 0;
        let mut not_started = 0;
        for (index, url, outcome) in outcomes {
            match outcome {
                Ok(SavedFeed { title, new_count }) => {
                    if let Some(sub) = self.subscriptions.get(index).filter(|s| s.url == url) {
                        self.new_counts.set(sub, new_count);
                    }
                    reload |= self
                        .selected_feed
                        .is_some_and(|i| self.subscriptions[i].url == url);
                    updated += 1;
                    self.fetch_problems.remove(&url);
                    if !title.is_empty()
                        && let Some(sub) = self.subscriptions.get_mut(index)
                        && sub.url == url
                        && sub.title.is_empty()
                    {
                        sub.title = title;
                        filled_titles.push(index);
                    }
                }
                Err(problem) => {
                    match problem {
                        FetchProblem::Failed(_) => failed += 1,
                        FetchProblem::NeedsLocalApproval => skipped += 1,
                        FetchProblem::NotStarted => not_started += 1,
                    }
                    self.fetch_problems.insert(url, problem);
                    self.show_fetch_problems = true;
                }
            }
        }
        let mut status = format!("Fetched {updated} · Failed {failed}");
        if skipped == 1 {
            status.push_str(" · 1 local feed needs approval");
        } else if skipped > 1 {
            status.push_str(&format!(" · {skipped} local feeds need approval"));
        }
        if cancelled > 0 {
            status.push_str(&format!(" · Stopped · {cancelled} not started"));
        }
        if not_started > 0 {
            status.push_str(&format!(" · {not_started} not started"));
        }
        if self.client.is_none() {
            status.push_str(" · Restart Plain RSS to resume fetching");
        }
        // Filling empty titles leaves ordering, groups and URLs unchanged.
        // Roll back just those titles if the atomic replacement failed.
        if !filled_titles.is_empty()
            && let Err(error) = self.store.save_subscriptions(&self.subscriptions)
        {
            for index in filled_titles {
                self.subscriptions[index].title = String::new();
            }
            status.push_str(&format!(" · Could not save feed titles ({error:#})"));
        }
        self.reconcile_caches(evictions, reload);
        status
    }
}

impl Reader {
    fn file_dialog(&mut self, window: Arc<Window>, importing: bool) {
        if self.busy {
            return;
        }
        let client = if importing {
            let Some(client) = self.client.take() else {
                return;
            };
            Some(client)
        } else {
            None
        };
        self.busy = true;
        self.status = None;
        let proxy = self.proxy.clone();
        let feeds = if importing {
            Vec::new()
        } else {
            self.subscriptions.clone()
        };
        std::thread::spawn(move || {
            let dialog = rfd::FileDialog::new()
                .set_parent(&*window)
                .add_filter("Subscription XML", &["xml", "opml"]);
            let notification = if let Some(mut client) = client {
                let result = dialog
                    .set_title("Import subscriptions")
                    .pick_file()
                    .map(|path| client.import_opml(&store::read_opml_bytes(&path)?))
                    .transpose();
                Notification::Import(client, result)
            } else {
                let path = dialog
                    .set_title("Export subscriptions")
                    .set_file_name("subscriptions.xml")
                    .save_file();
                Notification::Export(
                    path.map(|path| store::export_opml(&path, &feeds))
                        .transpose()
                        .map(|result| result.is_some()),
                )
            };
            let _ = proxy.send_event(notification);
        });
    }

    fn fetch(&mut self, target: FetchTarget) {
        if self.busy || self.client.is_none() {
            return;
        }
        let subscriptions = self.fetch_targets(target);
        let Some(mut client) = self.client.take_if(|_| !subscriptions.is_empty()) else {
            return;
        };
        let proxy = self.proxy.clone();
        let store = self.store.clone();
        let progress = Arc::new(FetchProgress::new(subscriptions.len()));
        self.fetch_progress = Some(Arc::clone(&progress));
        self.busy = true;
        self.status = Some(if progress.total == 1 {
            "Fetching feed…".into()
        } else {
            format!("Fetching {} feeds…", progress.total)
        });
        std::thread::spawn(move || {
            let report = refresh(
                &store,
                subscriptions,
                &progress.stop,
                &mut client,
                |completed| {
                    if progress.record(completed) {
                        let deadline = Instant::now() + Duration::from_millis(50);
                        let _ = proxy.send_event(Notification::Repaint(deadline));
                    }
                },
            );
            let _ = proxy.send_event(Notification::Fetch(Box::new((client, report))));
        });
    }

    fn fetch_article(&mut self) {
        if self.client.is_none() {
            return;
        }
        let Some(request) = self.begin_article() else {
            return;
        };
        let mut client = self.client.take().expect("checked above");
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            let result = client.fetch_article(&request.url);
            let reply = Box::new((client, request, result));
            let _ = proxy.send_event(Notification::Article(reply));
        });
    }

    fn handle_result(&mut self, notification: Notification) {
        // Keep navigation available during article downloads. Only the client
        // is borrowed, so a late reply must not clear another operation's busy flag.
        if let Notification::Article(reply) = notification {
            let (client, request, result) = *reply;
            self.client = client.is_usable().then_some(client);
            self.finish_article(request, result);
            if self.client.is_none() {
                self.status = Some("Download worker stopped. Restart to fetch again.".into());
            }
            return;
        }
        self.busy = false;
        let status = match notification {
            Notification::Import(client, result) => {
                self.client = client.is_usable().then_some(client);
                match result {
                    Ok(Some(feeds)) => self
                        .merge(feeds)
                        .map(|added| format!("Imported {added} subscriptions")),
                    Ok(None) => return,
                    Err(error) => Err(error),
                }
            }
            Notification::Export(Ok(true)) => Ok("Subscriptions exported".to_owned()),
            Notification::Export(Ok(false)) => return,
            Notification::Export(Err(error)) => Err(error),
            Notification::Fetch(report) => {
                let (client, report) = *report;
                self.fetch_progress = None;
                self.client = client.is_usable().then_some(client);
                Ok(self.finish_fetch(report))
            }
            Notification::Repaint(_) | Notification::Article(_) => {
                unreachable!()
            }
        };
        self.status = Some(status.unwrap_or_else(|error| format!("{error:#}")));
    }

    fn set_fullscreen(&mut self, window: &Window, enabled: bool) {
        self.fullscreen = enabled;
        window.set_fullscreen(enabled.then_some(Fullscreen::Borderless(None)));
        window.request_redraw();
    }

    fn reading_controls(&mut self, ui: &mut egui::Ui, window: &Window) {
        let label = if self.fullscreen {
            "Exit full screen"
        } else {
            "Full screen"
        };
        if ui.button(label).on_hover_text("F11").clicked() {
            self.set_fullscreen(window, !self.fullscreen);
        }
        if ui.button("A−").on_hover_text("Ctrl+-").clicked() {
            self.resize_text(-2);
        }
        if ui.button("A+").on_hover_text("Ctrl++").clicked() {
            self.resize_text(2);
        }
        let size = format!("{} pt", self.text_size);
        if ui.button(size).on_hover_text("Reset · Ctrl+0").clicked() {
            self.resize_text(0);
        }
    }

    fn ui(&mut self, root: &mut egui::Ui, window: &Arc<Window>) {
        if let Some(target) = self.shortcuts() {
            self.fetch(target);
        }
        // The software painter clears the whole buffer to the panel color once.
        let center = egui::CentralPanel::default()
            .frame(egui::Frame::central_panel(root.style()).fill(Color32::TRANSPARENT));
        if self.fullscreen {
            if let (Some(feed), Some(_)) = (self.selected_feed, self.selected_article) {
                center.show(root, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        self.reading_controls(ui, window);
                        ui.add_enabled_ui(!self.busy, |ui| self.content_controls(ui));
                    });
                    ui.separator();
                    self.article_body(ui, feed, false);
                });
                return;
            }
            self.set_fullscreen(window, false);
        }
        let edge = egui::Frame::side_top_panel(root.style()).fill(Color32::TRANSPARENT);
        let toolbar = egui::Panel::top("toolbar").frame(edge);
        toolbar.show(root, |ui| {
            ui.add_enabled_ui(!self.busy, |ui| {
                ui.horizontal_wrapped(|ui| {
                    let field = ui.add(
                        TextEdit::singleline(&mut self.new_url)
                            .hint_text("Feed, Mastodon or YouTube channel URL")
                            .desired_width(220.0)
                            .char_limit(store::MAX_URL),
                    );
                    let submit = ui
                        .add_enabled(!self.new_url.trim().is_empty(), egui::Button::new("Add"))
                        .clicked()
                        || (field.lost_focus()
                            && ui.input(|input| input.key_pressed(egui::Key::Enter)));
                    if !self.busy
                        && submit
                        && let Err(error) = self.add()
                    {
                        self.status = Some(format!("{error:#}"));
                    }
                    ui.separator();
                    if ui
                        .add_enabled(
                            self.client.is_some() && self.selected_feed.is_some(),
                            egui::Button::new("Fetch selected"),
                        )
                        .on_hover_text("Ctrl+R")
                        .clicked()
                        && let Some(index) = self.selected_feed
                    {
                        self.fetch(FetchTarget::Selected(index));
                    }
                    if ui
                        .add_enabled(
                            self.client.is_some() && !self.subscriptions.is_empty(),
                            egui::Button::new("Fetch all"),
                        )
                        .on_hover_text("Ctrl+Shift+R")
                        .clicked()
                    {
                        self.fetch(FetchTarget::All);
                    }
                    if ui
                        .add_enabled(self.client.is_some(), egui::Button::new("Import XML"))
                        .clicked()
                    {
                        self.file_dialog(window.clone(), true);
                    }
                    if ui.button("Export XML").clicked() {
                        self.file_dialog(window.clone(), false);
                    }
                    if ui
                        .add_enabled(!self.undo.is_empty(), egui::Button::new("Undo deletion"))
                        .on_hover_text("Ctrl+Z")
                        .clicked()
                        && let Err(error) = self.undo_deletion()
                    {
                        self.status = Some(format!("{error:#}"));
                    }
                });
            });
            if let Some(progress) = &self.fetch_progress {
                if progress.stop.load(Ordering::Relaxed) {
                    ui.label("Finishing active fetches…");
                } else if ui.button("Stop after active fetches").clicked() {
                    progress.stop.store(true, Ordering::Relaxed);
                }
                let completed = progress.take();
                if completed > 0 {
                    self.status = Some(format!("Processed {completed}/{} feeds", progress.total));
                }
            }
        });
        if self.status.is_some() || !self.fetch_problems.is_empty() {
            egui::Panel::bottom("status")
                .frame(edge)
                .show(root, |ui| self.fetch_status(ui));
        }

        egui::Panel::left("feeds")
            .frame(edge)
            .default_size(218.0)
            .size_range(192.0..=340.0)
            .resizable(true)
            .show(root, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.strong("Subscriptions");
                    if self.selected_feed.is_some()
                        && ui.add_enabled(!self.busy, egui::Button::new("Folder…"))
                            .on_hover_text("Move this subscription or manage folders (Ctrl+Shift+F)").clicked()
                    {
                        self.folder_dialog = Some(FolderDialog::default());
                    }
                    if let Some(index) = self.selected_feed
                        && ui
                            .add_enabled(!self.busy, egui::Button::new("Remove"))
                            .clicked()
                        && let Err(error) = self.remove(index)
                    {
                        self.status = Some(format!("{error:#}"));
                    }
                });
                if let Some(index) = self.selected_feed {
                    let subscription = &self.subscriptions[index];
                    if crate::feed::local_candidate(&subscription.url) {
                        ui.label(subscription.url.origin().ascii_serialization())
                            .on_hover_text(subscription.url.as_str());
                        let approved = subscription.local_access;
                        let label = if approved {
                            "Block local feed"
                        } else {
                            "Allow local feed"
                        };
                        if ui
                            .add_enabled(!self.busy, egui::Button::new(label))
                            .on_hover_text(subscription.url.as_str())
                            .clicked()
                            && let Err(error) = self.set_local_access(index, !approved)
                        {
                            self.status = Some(format!("{error:#}"));
                        }
                    } else if crate::feed::public_http_candidate(&subscription.url) {
                        let approved = subscription.allow_http;
                        let label = if approved { "Require HTTPS" } else { "Allow HTTP for this feed" };
                        if ui.add_enabled(!self.busy, egui::Button::new(label))
                            .on_hover_text("HTTP traffic is unencrypted. This permission applies only to this feed's origin.")
                            .clicked()
                            && let Err(error) = self.set_http_access(index, !approved)
                        {
                            self.status = Some(format!("{error:#}"));
                        }
                    }
                }
                let size = 15.0;
                let font = egui::FontId::proportional(size);
                let line = ui.ctx().fonts_mut(|fonts| fonts.row_height(&font));
                let height = (line.ceil() + 8.0).max(ui.spacing().interact_size.y);
                ui.separator();
                let mut selection = None;
                let mut toggle = None;
                ScrollArea::vertical()
                    .id_salt("subscriptions")
                    .auto_shrink([false, false])
                    .show_rows(ui, height, self.subscription_rows.len(), |ui, rows| {
                        if std::mem::take(&mut self.reveal_feed)
                            && let Some(row) = self.subscription_rows.iter().position(|r| {
                                matches!(r, SubscriptionRow::Feed(i) if Some(*i) == self.selected_feed)
                            })
                        {
                            reveal_row(ui, rows.start, row, height);
                        }
                        let row_size = egui::vec2(ui.available_width(), height);
                        for position in rows {
                            let row = self.subscription_rows[position];
                            let mut heading = |title: RichText, count: usize| {
                                let total = RichText::new(format!("{count} new")).size(size);
                                let button = egui::Button::new(title.size(size).strong()).right_text(total)
                                    .wrap_mode(TextWrapMode::Truncate);
                                if ui.add(button.min_size(row_size)).clicked() {
                                    toggle = Some(row);
                                }
                            };
                            let index = match row {
                                SubscriptionRow::Heading(group) => {
                                    let label = GROUP_LABELS[group][usize::from(self.collapsed[group])];
                                    heading(RichText::new(label), self.new_counts.totals[group]);
                                    continue;
                                }
                                SubscriptionRow::Folder(first) => {
                                    let name = &self.subscriptions[first].folder;
                                    let folder = &self.new_counts.folders[name];
                                    let arrow = if folder.collapsed { "▶" } else { "▼" };
                                    heading(RichText::new(format!("{arrow} {name}")), folder.new_count);
                                    continue;
                                }
                                SubscriptionRow::Feed(index) => index,
                            };
                            let feed = &self.subscriptions[index];
                            let title = if feed.title.is_empty() {
                                feed.url.as_str()
                            } else {
                                &feed.title
                            };
                            let selected = Some(index) == self.selected_feed;
                            let title = RichText::new(title).size(size);
                            let mut button = egui::Button::selectable(selected, title)
                                .wrap_mode(TextWrapMode::Truncate);
                            if let Some(&count) = self.new_counts.by_feed.get(&feed.url)
                                && count > 0
                            {
                                button = button.right_text(RichText::new(format!("{count} new")).size(size));
                            }
                            let response = ui.horizontal(|ui| {
                                ui.add_space(size);
                                ui.add(button.min_size(egui::vec2(ui.available_width(), height)))
                            }).inner;
                            if response.clicked() {
                                selection = Some(index);
                            }
                            // on_hover_text owns the URL even when the tooltip is hidden.
                            if response.hovered() || response.ctx.has_accesskit_node(response.id) {
                                response.on_hover_text(feed.url.as_str());
                            }
                        }
                    });
                match toggle {
                    Some(SubscriptionRow::Heading(group)) => self.toggle_group(group),
                    Some(SubscriptionRow::Folder(first)) => self.toggle_folder(first),
                    _ => {}
                }
                if let Some(index) = selection {
                    self.select_feed(index);
                }
            });

        center.show(root, |ui| {
            let Some(feed_index) = self.selected_feed else {
                ui.label("Add a feed URL or import a subscription list.");
                return;
            };
            if let Some(error) = &self.cache_error {
                ui.label(error.to_string());
                ui.label("Remove keeps the unreadable file. Undo restores only the subscription. Cached articles, reading history and saved deletions may remain unavailable.");
                if error.damage().is_some() {
                    ui.add_enabled_ui(!self.busy, |ui| {
                        if self.confirming_reset {
                            ui.label("Permanently discard cached articles, reading history and saved deletions for this feed? This also clears its undo history.");
                            ui.horizontal_wrapped(|ui| {
                                let cancel = ui.button("Cancel").clicked();
                                let discard = ui.button("Permanently discard cache").clicked();
                                if (cancel || discard)
                                    && let Err(error) = self.finish_reset(!cancel)
                                {
                                    self.status = Some(format!("{error:#}"));
                                }
                            });
                        } else if ui.button("Reset cache…").clicked() {
                            self.confirming_reset = true;
                        }
                    });
                } else {
                    ui.label("Check the file and its permissions, then select the feed again.");
                }
                return;
            }
            let youtube =
                crate::feed::youtube_channel_id(&self.subscriptions[feed_index].url).is_some();
            if self.cache.articles.is_empty() {
                ui.label(if youtube {
                    "No videos cached. Select Fetch selected to check for uploads."
                } else {
                    "No articles cached. Select Fetch selected to update this feed."
                });
                return;
            }
            let gap = ui.spacing().item_spacing.x;
            let width = headline_width(ui.available_width() - gap);
            if width.is_none()
                && self.selected_article.is_some()
                && self.bulk_selection.is_none()
                && ui.button("Back to headlines").clicked()
            {
                self.open_article(None);
            }
            ui.add_enabled_ui(!self.busy, |ui| self.article_controls(ui, window, youtube));
            ui.separator();
            let mut list = ui.available_rect_before_wrap();
            let mut body = list;
            let show_list = self.selected_article.is_none() || self.bulk_selection.is_some();
            if let Some(width) = width {
                list.max.x = list.min.x + width;
                body.min.x = list.max.x + gap;
            }
            // Use the same child IDs in both layouts to retain scroll positions.
            if width.is_some() || show_list {
                let builder = egui::UiBuilder::new().id_salt("list").max_rect(list);
                self.headlines(&mut ui.new_child(builder), feed_index);
            }
            if width.is_some() || !show_list {
                let builder = egui::UiBuilder::new().id_salt("story").max_rect(body);
                self.article_body(&mut ui.new_child(builder), feed_index, youtube);
            }
        });
        self.show_folders();
    }

    fn headlines(&mut self, ui: &mut egui::Ui, feed_index: usize) {
        const HEIGHT: f32 = 24.0;
        let count = self.headlines.rows(self.cache.articles.len());
        let reveal = self.headlines.take_scroll_row();
        if count == 0 {
            ui.weak("No unread items in this feed.");
            return;
        }
        let mut opened = None;
        ScrollArea::vertical()
            .id_salt((
                "headlines",
                self.subscriptions[feed_index].url.as_str(),
                self.headlines.only_unread,
            ))
            .auto_shrink([false, false])
            .show_rows(ui, HEIGHT, count, |ui, rows| {
                if let Some(row) = reveal {
                    reveal_row(ui, rows.start, row, HEIGHT);
                }
                for row in rows {
                    let index = self.headlines.article(row);
                    let article = &self.cache.articles[index];
                    let state = match self.cache.status(index) {
                        Status::New => "New",
                        Status::Unread => "Unread",
                        Status::Read => "Read",
                    };
                    let label = [state, " · ", &article.title].concat();
                    let selected = self.bulk_selection.as_ref().map_or_else(
                        || Some(index) == self.selected_article,
                        |indices| indices.contains(&index),
                    );
                    let button = egui::Button::selectable(selected, label)
                        .wrap_mode(TextWrapMode::Truncate)
                        .min_size(egui::vec2(ui.available_width(), HEIGHT));
                    let response = ui.add_enabled(!self.busy, button);
                    if response.clicked() {
                        if let Some(indices) = self.bulk_selection.as_mut() {
                            if !indices.remove(&index) {
                                indices.insert(index);
                            }
                        } else {
                            opened = Some(index);
                        }
                    }
                    if response.hovered() || response.ctx.has_accesskit_node(response.id) {
                        response.on_hover_text(&article.title);
                    }
                }
            });
        if let Some(index) = opened {
            self.read_article(index);
        }
    }

    fn article_body(&mut self, ui: &mut egui::Ui, feed_index: usize, youtube: bool) {
        if let Some(index) = self.selected_article {
            let url = &self.subscriptions[feed_index].url;
            let profile = crate::feed::is_profile_feed(url);
            let full = self.article_view.visible();
            let size = self.text_size as f32;
            let article = &mut self.cache.articles[index];
            let preview = profile && article.profile_title_is_preview();
            let mut scroll = ScrollArea::vertical()
                .id_salt(("article", url.as_str(), article.id.as_str()))
                .auto_shrink([false, false]);
            if std::mem::take(&mut self.reset_scroll) {
                scroll = scroll.vertical_scroll_offset(0.0);
            }
            scroll.show(ui, |ui| {
                ui.add_space(6.0);
                if !preview {
                    let title = RichText::new(&article.title).size(size + 5.0).strong();
                    ui.add(Label::new(title).wrap());
                }
                if let Some(date) = &article.date {
                    ui.weak(date);
                }
                if !preview || article.date.is_some() {
                    ui.add_space(8.0);
                }
                if youtube {
                    if let Some(link) = article.video_url() {
                        if ui
                            .button("Copy video link")
                            .on_hover_text("Ctrl+Shift+C")
                            .clicked()
                        {
                            ui.ctx().copy_text(link.clone());
                            self.status = Some("Video link copied".into());
                        }
                        ui.add(Label::new(link).wrap().selectable(true));
                    } else {
                        ui.weak("Fetch this channel again to obtain video links.");
                    }
                } else if let Some(content) = full {
                    let text = RichText::new(&content.text).size(size);
                    ui.add(Label::new(text).wrap().selectable(true));
                    if content.truncated {
                        ui.weak("Article truncated at 128 KiB.");
                    }
                } else if article.text.is_empty() {
                    ui.weak("This feed supplied no article text.");
                } else {
                    let text = RichText::new(&article.text).size(size);
                    ui.add(Label::new(text).wrap().selectable(true));
                }
            });
        } else {
            ui.label(if youtube {
                "Select a video to copy its link."
            } else {
                "Select an article to read it."
            });
        }
    }

    fn fetch_status(&mut self, ui: &mut egui::Ui) {
        let failures = self
            .fetch_problems
            .values()
            .filter(|problem| matches!(problem, FetchProblem::Failed(_)))
            .count();
        ui.horizontal_wrapped(|ui| {
            if let Some(status) = &self.status {
                ui.add(Label::new(status).wrap_mode(TextWrapMode::Truncate))
                    .on_hover_text(status);
            }
            if self.fetch_problems.is_empty() {
                return;
            }
            ui.toggle_value(
                &mut self.show_fetch_problems,
                format!("Fetch issues ({})", self.fetch_problems.len()),
            );
            if failures > 0
                && ui
                    .add_enabled(
                        !self.busy && self.client.is_some(),
                        egui::Button::new(format!("Retry failed ({failures})")),
                    )
                    .clicked()
            {
                self.fetch(FetchTarget::Failed);
            }
        });
        if !self.show_fetch_problems || self.fetch_problems.is_empty() {
            return;
        }

        let mut selected = None;
        ScrollArea::vertical()
            .id_salt("fetch-issues")
            .max_height(150.0)
            .show(ui, |ui| {
                for (index, feed) in self.subscriptions.iter().enumerate() {
                    let Some(problem) = self.fetch_problems.get(&feed.url) else {
                        continue;
                    };
                    let title = if feed.title.is_empty() {
                        feed.url.as_str()
                    } else {
                        &feed.title
                    };
                    if ui.link(title).on_hover_text(feed.url.as_str()).clicked() {
                        selected = Some(index);
                    }
                    ui.label(problem.message());
                }
            });
        if let Some(index) = selected {
            self.select_feed(index);
        }
    }

    fn content_controls(&mut self, ui: &mut egui::Ui) {
        let Some(host) = self.publisher().and_then(Url::host_str) else {
            return;
        };
        let copy = ui
            .button("Copy article link")
            .on_hover_text("Ctrl+Shift+C")
            .clicked();
        match &self.article_view {
            ArticleView::Loading => {
                ui.weak(format!("Fetching from {host}…"));
            }
            ArticleView::Ready { show_full, .. } => {
                let label = if *show_full {
                    "Show feed text"
                } else {
                    "Show full content"
                };
                if ui.button(label).clicked() {
                    self.article_view.toggle();
                    self.reset_scroll = true;
                }
            }
            ArticleView::Feed | ArticleView::Failed => {
                let failed = matches!(self.article_view, ArticleView::Failed);
                let button = egui::Button::new("Fetch full content");
                let clicked = ui.add_enabled(self.client.is_some(), button).clicked();
                ui.weak(host);
                if failed {
                    ui.weak("Could not load readable text. Try again.");
                }
                if clicked {
                    self.fetch_article();
                }
            }
        }
        if copy {
            self.copy_link();
        }
    }

    fn article_controls(&mut self, ui: &mut egui::Ui, window: &Window, youtube: bool) {
        let mut deleting = None;
        ui.horizontal_wrapped(|ui| {
            if let Some(indices) = self.bulk_selection.as_mut() {
                if ui.button("Select all").clicked() {
                    let count = self.headlines.rows(self.cache.articles.len());
                    indices.extend((0..count).map(|row| self.headlines.article(row)));
                }
                if ui
                    .add_enabled(
                        !indices.is_empty(),
                        egui::Button::new(format!("Delete selected ({})", indices.len())),
                    )
                    .clicked()
                {
                    deleting = Some(indices.clone());
                }
                if ui.button("Cancel selection").clicked() {
                    self.bulk_selection = None;
                }
            } else {
                ui.checkbox(&mut self.headlines.only_unread, "Unread only")
                    .on_hover_text("U");
                let unread = self.headlines.has_unread();
                if ui
                    .add_enabled(unread, egui::Button::new("Next unread"))
                    .on_hover_text("J for next unread · K for previous unread")
                    .clicked()
                {
                    self.navigate_unread(false);
                }
                if ui
                    .add_enabled(unread, egui::Button::new("Mark all as read"))
                    .on_hover_text("Mark this feed as read (Shift+M)")
                    .clicked()
                {
                    self.mark_all_read();
                }
                if ui
                    .add_enabled(
                        !self.headlines.only_unread || unread,
                        egui::Button::new("Select articles"),
                    )
                    .clicked()
                {
                    self.bulk_selection = Some(BTreeSet::new());
                }
                if let Some(index) = self.selected_article {
                    if ui
                        .button("Delete article")
                        .on_hover_text("Delete")
                        .clicked()
                    {
                        deleting = Some(BTreeSet::from([index]));
                    }
                    let read = !self.cache.unread(index);
                    if ui
                        .button(if read { "Mark unread" } else { "Mark read" })
                        .on_hover_text("M")
                        .clicked()
                    {
                        self.toggle_read();
                    }
                    if deleting.is_none() && !youtube {
                        self.reading_controls(ui, window);
                        self.content_controls(ui);
                    }
                }
            }
        });
        if let Some(indices) = deleting
            && let Err(error) = self.delete_articles(&indices)
        {
            self.status = Some(format!("{error:#}"));
        }
    }
}

struct Display {
    window: Arc<Window>,
    input: egui_winit::State,
    surface: softbuffer::Surface<Arc<Window>, Arc<Window>>,
    painter: Painter,
}

impl Display {
    fn open(event_loop: &ActiveEventLoop, ctx: &egui::Context) -> Result<Self> {
        let window = Arc::new(
            event_loop.create_window(
                Window::default_attributes()
                    .with_title("Plain RSS")
                    .with_name(crate::APP_ID, "")
                    .with_inner_size(LogicalSize::new(860.0, 560.0))
                    .with_min_inner_size(LogicalSize::new(550.0, 320.0)),
            )?,
        );
        let context = softbuffer::Context::new(window.clone())
            .map_err(|error| anyhow::anyhow!("Creating Wayland buffer context: {error}"))?;
        let surface = softbuffer::Surface::new(&context, window.clone())
            .map_err(|error| anyhow::anyhow!("Creating Wayland buffer: {error}"))?;
        let input = egui_winit::State::new(
            ctx.clone(),
            egui::ViewportId::ROOT,
            &*window,
            Some(window.scale_factor() as f32),
            window.theme(),
            Some(2048),
        );
        window.request_redraw();
        Ok(Self {
            window,
            input,
            surface,
            painter: Painter::default(),
        })
    }

    fn draw(&mut self, reader: &mut Reader, event_loop: &ActiveEventLoop) -> Result<()> {
        let size = self.window.inner_size();
        let Some(width) = NonZeroU32::new(size.width) else {
            return Ok(());
        };
        let Some(height) = NonZeroU32::new(size.height) else {
            return Ok(());
        };
        ensure!(
            u64::from(size.width) * u64::from(size.height) <= 32_000_000,
            "Window is too large to render"
        );
        let ctx = reader.ctx.clone();
        let input = self.input.take_egui_input(&self.window);
        let window = &self.window;
        let mut background = Color32::TRANSPARENT;
        let output = ctx.run_ui(input, |ui| {
            background = ui.visuals().panel_fill;
            // Scroll fades need the background color even though we paint it ourselves.
            let info = egui::UiStackInfo::default().with_frame(egui::Frame::NONE.fill(background));
            let mut root = ui.new_child(egui::UiBuilder::new().ui_stack_info(info));
            reader.ui(&mut root, window);
        });
        self.input.handle_platform_output_with_event_loop(
            window,
            event_loop,
            output.platform_output,
        );
        let retired = self.painter.update_textures(output.textures_delta);
        let shapes = ctx.tessellate(output.shapes, output.pixels_per_point);
        self.surface
            .resize(width, height)
            .map_err(|error| anyhow::anyhow!("Resizing Wayland buffer: {error}"))?;
        let mut buffer = self
            .surface
            .buffer_mut()
            .map_err(|error| anyhow::anyhow!("Reading Wayland buffer: {error}"))?;
        self.painter.paint(
            &mut buffer,
            size.width as usize,
            background,
            &shapes,
            output.pixels_per_point,
        );
        self.window.pre_present_notify();
        buffer
            .present()
            .map_err(|error| anyhow::anyhow!("Presenting Wayland buffer: {error}"))?;
        self.painter.free_textures(retired);
        Ok(())
    }
}

struct Desktop {
    modifiers: ModifiersState,
    reader: Reader,
    display: Option<Display>,
    deadline: Option<Instant>,
    error: Option<anyhow::Error>,
}

fn zoom_key(key: &Key, physical: PhysicalKey) -> Option<i32> {
    if let Key::Character(symbol) = key {
        match symbol.as_str() {
            "+" | "=" => return Some(2),
            "-" | "−" => return Some(-2),
            "0" => return Some(0),
            _ => {}
        }
    }
    match physical {
        PhysicalKey::Code(KeyCode::Equal | KeyCode::NumpadAdd) => Some(2),
        PhysicalKey::Code(KeyCode::Minus | KeyCode::NumpadSubtract) => Some(-2),
        PhysicalKey::Code(KeyCode::Digit0 | KeyCode::Numpad0) => Some(0),
        _ => None,
    }
}

impl ApplicationHandler<Notification> for Desktop {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.display.is_none() {
            match Display::open(event_loop, &self.reader.ctx) {
                Ok(display) => self.display = Some(display),
                Err(error) => {
                    self.error = Some(error);
                    event_loop.exit();
                }
            }
        }
    }

    fn user_event(&mut self, _: &ActiveEventLoop, event: Notification) {
        if let Notification::Repaint(deadline) = event {
            self.deadline = Some(self.deadline.map_or(deadline, |other| other.min(deadline)));
        } else {
            self.reader.handle_result(event);
            if let Some(display) = &self.display {
                display.window.request_redraw();
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if let Some(deadline) = self.deadline {
            if deadline > Instant::now() {
                event_loop.set_control_flow(ControlFlow::WaitUntil(deadline));
                return;
            }
            self.deadline = None;
            if let Some(display) = &self.display {
                display.window.request_redraw();
            }
        }
        event_loop.set_control_flow(ControlFlow::Wait);
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        let Some(display) = &mut self.display else {
            return;
        };
        if display.window.id() != id {
            return;
        }
        match &event {
            WindowEvent::ModifiersChanged(modifiers) => self.modifiers = modifiers.state(),
            WindowEvent::Focused(false) => self.modifiers = ModifiersState::empty(),
            WindowEvent::KeyboardInput { event, .. } if event.state.is_pressed() => {
                if self.modifiers.control_key()
                    && !self.modifiers.alt_key()
                    && !self.modifiers.super_key()
                    && let Some(delta) = zoom_key(&event.logical_key, event.physical_key)
                {
                    self.reader.resize_text(delta);
                    display.window.request_redraw();
                    return;
                }
                let toggle = event.logical_key == Key::Named(NamedKey::F11);
                let exit = event.logical_key == Key::Named(NamedKey::Escape);
                let active = self.reader.fullscreen;
                let readable = self.reader.folder_dialog.is_none()
                    && self.reader.selected_article.is_some()
                    && self.reader.bulk_selection.is_none()
                    && self.reader.selected_feed.is_some_and(|index| {
                        crate::feed::youtube_channel_id(&self.reader.subscriptions[index].url)
                            .is_none()
                    });
                if !event.repeat && ((toggle && readable) || (exit && active)) {
                    self.reader.set_fullscreen(&display.window, !active);
                    return;
                }
            }
            _ => {}
        }
        if event == WindowEvent::CloseRequested {
            event_loop.exit();
        } else if event == WindowEvent::RedrawRequested {
            if let Err(error) = display.draw(&mut self.reader, event_loop) {
                self.error = Some(error);
                event_loop.exit();
            }
        } else if display
            .input
            .on_window_event(&display.window, &event)
            .repaint
            || matches!(
                event,
                WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. }
            )
        {
            display.window.request_redraw();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::feed::{Article, Feed};
    use crate::worker::FeedResult;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    fn start(root: &Path) -> Result<Reader<()>> {
        let store = Store::open_in(root.to_owned())?;
        let feeds = store.subscriptions(None)?;
        Ok(Reader::new(
            egui::Context::default(),
            (),
            store,
            feeds,
            None,
            None,
        ))
    }

    fn populate(reader: &Reader<()>, url: &Url) -> Result<()> {
        reader.store.cache_writer()?.save_feed(
            url,
            Feed {
                title: String::new(),
                articles: vec![Article {
                    id: "1".repeat(64),
                    title: "News".to_owned(),
                    date: None,
                    text: String::new(),
                    title_is_preview: None,
                    video_id: None,
                    article_url: None,
                }],
            },
        )
    }

    fn issue(ids: &[u8], bytes: usize) -> Feed {
        Feed {
            title: "News".into(),
            articles: ids
                .iter()
                .map(|id| Article {
                    id: format!("{id:064x}"),
                    title: format!("Article {id}"),
                    date: None,
                    text: "a".repeat(bytes),
                    title_is_preview: None,
                    video_id: None,
                    article_url: None,
                })
                .collect(),
        }
    }

    fn subscriptions() -> Result<Vec<Subscription>> {
        ["https://a.example/feed", "https://b.example/feed"]
            .into_iter()
            .map(|url| {
                Ok(Subscription {
                    url: store::feed_url(url)?,
                    title: String::new(),
                    allow_http: false,
                    folder: String::new(),
                    local_access: false,
                })
            })
            .collect()
    }

    // Rebuild the reference from disk without using the incremental code or new_count.
    fn check_counts(reader: &Reader<()>) -> Result<()> {
        let mut totals = [0; 2];
        let mut folders = BTreeMap::<&str, usize>::new();
        for (index, sub) in reader.subscriptions.iter().enumerate() {
            let cache = reader.store.load_cache(&sub.url)?;
            let count = (0..cache.articles.len())
                .filter(|&i| matches!(cache.status(i), Status::New))
                .count();
            assert_eq!(
                reader.new_counts.by_feed.get(&sub.url),
                Some(&count),
                "{}",
                sub.url
            );
            if sub.folder.is_empty() {
                totals[group_index(&sub.url)] += count;
            } else {
                *folders.entry(&sub.folder).or_default() += count;
            }
            if Some(index) == reader.selected_feed {
                assert_eq!(
                    serde_json::to_vec(&reader.cache)?,
                    serde_json::to_vec(&cache)?
                );
            }
        }
        assert_eq!(reader.new_counts.by_feed.len(), reader.subscriptions.len());
        assert_eq!(reader.new_counts.folders.len(), folders.len());
        for (name, count) in folders {
            assert_eq!(reader.new_counts.folders[name].new_count, count);
        }
        assert_eq!(reader.new_counts.totals, totals);
        Ok(())
    }

    fn fetch_batch(
        store: &Store,
        subscriptions: Vec<(usize, Subscription)>,
        stop: &AtomicBool,
        fetch: impl FnMut(usize, &Subscription) -> Result<Feed>,
    ) -> FetchReport {
        struct Immediate<F>(F, usize);
        impl<F: FnMut(usize, &Subscription) -> Result<Feed>> FeedSource for Immediate<F> {
            fn fetch(&mut self, request: FeedRequest<'_>) -> Result<Option<FeedResult>> {
                let (slot, sub) = match request {
                    FeedRequest::Single(sub, _) => (0, sub),
                    FeedRequest::Start(slot, sub, _) => (slot, sub),
                    FeedRequest::Next => anyhow::bail!("missing test feed"),
                };
                let result =
                    (self.0)(self.1, sub).map(|feed| crate::feed::Update::Fresh(feed, None));
                self.1 += 1;
                Ok(Some(FeedResult { slot, result }))
            }
            fn abort(&mut self) {}
        }
        refresh(store, subscriptions, stop, &mut Immediate(fetch, 0), |_| {})
    }

    #[test]
    fn unchanged_feed_keeps_read_status_and_retries_once_after_eviction() -> Result<()> {
        use crate::feed::{Update, Validator};

        struct Server<'a> {
            store: &'a Store,
            requests: usize,
        }
        impl FeedSource for Server<'_> {
            fn fetch(&mut self, request: FeedRequest<'_>) -> Result<Option<FeedResult>> {
                let FeedRequest::Single(sub, validator) = request else {
                    anyhow::bail!("expected single feed")
                };
                self.requests += 1;
                let update = match self.requests {
                    1 | 4 => {
                        ensure!(validator.is_none());
                        let mut headers = ureq::http::HeaderMap::new();
                        headers.insert("etag", r#""v1""#.parse()?);
                        Update::Fresh(
                            issue(&[1, 2], 0),
                            Validator::from_headers(&sub.url, &sub.url, &headers),
                        )
                    }
                    2 | 3 => {
                        ensure!(validator.is_some());
                        if self.requests == 3 {
                            let mut compact = self.store.load_cache(&sub.url)?;
                            compact.articles.clear();
                            compact.validator = None;
                            self.store.save_cache(&sub.url, &compact)?;
                        }
                        Update::Unchanged
                    }
                    _ => anyhow::bail!("unexpected retry"),
                };
                Ok(Some(FeedResult {
                    slot: 0,
                    result: Ok(update),
                }))
            }
            fn abort(&mut self) {}
        }

        let root = tempfile::tempdir()?;
        let store = Store::open_in(root.path().to_owned())?;
        let sub = subscriptions()?.remove(0);
        let mut server = Server {
            store: &store,
            requests: 0,
        };
        for pass in 0..3 {
            let mut progress = Vec::new();
            let report = refresh(
                &store,
                vec![(0, sub.clone())],
                &AtomicBool::new(false),
                &mut server,
                |n| progress.push(n),
            );
            assert_eq!(progress, [1]);
            assert!(report.outcomes[0].2.is_ok());
            let mut cached = store.load_cache(&sub.url)?;
            if pass == 0 {
                assert_eq!(cached.new_count(), 2);
                cached.mark_read(0..1, true, |feed| store.save_cache(&sub.url, feed))?;
            } else {
                assert!(matches!(cached.status(0), Status::Read));
                assert!(matches!(cached.status(1), Status::Unread));
            }
        }
        assert_eq!(server.requests, 4);
        Ok(())
    }

    #[test]
    fn refresh_refills_one_slot_then_drains_on_stop() -> Result<()> {
        struct Held(Vec<(usize, u8)>);
        impl FeedSource for Held {
            fn fetch(&mut self, request: FeedRequest<'_>) -> Result<Option<FeedResult>> {
                if let FeedRequest::Start(slot, sub, _) = request {
                    ensure!(self.0.len() < 50);
                    self.0.push((slot, sub.title.parse()?));
                    return Ok(None);
                }
                ensure!(matches!(request, FeedRequest::Next));
                let (slot, id) = self.0.pop().context("missing active feed")?;
                Ok(Some(FeedResult {
                    slot,
                    result: Ok(crate::feed::Update::Fresh(issue(&[id], 0), None)),
                }))
            }
            fn abort(&mut self) {
                panic!("unexpected batch failure");
            }
        }

        let root = tempfile::tempdir()?;
        let mut reader = start(root.path())?;
        let mut feeds = Vec::new();
        for id in 0..52 {
            feeds.push(Subscription {
                title: id.to_string(),
                url: store::feed_url(&format!("https://example.org/{id}"))?,
                folder: String::new(),
                local_access: false,
                allow_http: false,
            });
        }
        reader.merge(feeds)?;
        let progress = FetchProgress::new(52);
        let mut wakes = 0;
        let mut held = Held(Vec::new());
        let report = refresh(
            &reader.store,
            reader.fetch_targets(FetchTarget::All),
            &progress.stop,
            &mut held,
            |done| {
                wakes += usize::from(progress.record(done));
                if done == 2 {
                    assert_eq!(progress.take(), 2);
                    progress.stop.store(true, Ordering::Relaxed);
                }
            },
        );
        assert!(held.0.is_empty());
        assert_eq!(report.cancelled, 1);
        assert_eq!(wakes, 2);
        assert_eq!(progress.take(), 51);
        assert_eq!(report.outcomes.len(), 51);
        assert_eq!((report.outcomes[0].0, report.outcomes[1].0), (49, 50));
        for (index, url, outcome) in &report.outcomes {
            assert!(outcome.is_ok());
            assert_eq!(
                reader.store.load_cache(url)?.articles[0].title,
                format!("Article {index}")
            );
        }
        let status = reader.finish_fetch(report);
        assert!(status.contains("Stopped · 1 not started"));
        check_counts(&reader)
    }

    #[test]
    fn skipped_and_unwritable_feeds_advance_progress_without_downloading() -> Result<()> {
        struct NoNetwork;
        impl FeedSource for NoNetwork {
            fn fetch(&mut self, _: FeedRequest<'_>) -> Result<Option<FeedResult>> {
                panic!("unexpected download");
            }
            fn abort(&mut self) {
                panic!("unexpected abort");
            }
        }

        let root = tempfile::tempdir()?;
        let mut reader = start(root.path())?;
        let mut feeds = subscriptions()?;
        feeds[0].url = store::feed_url("http://127.0.0.1/feed")?;
        reader.merge(feeds)?;
        fs::remove_dir(root.path().join("articles"))?;
        let mut completed = 0;
        let report = refresh(
            &reader.store,
            reader.fetch_targets(FetchTarget::All),
            &AtomicBool::new(false),
            &mut NoNetwork,
            |done| {
                completed += 1;
                assert_eq!(done, completed);
            },
        );
        assert_eq!(completed, 2);
        let status = reader.finish_fetch(report);
        assert!(status.contains("Failed 1 · 1 local feed needs approval"));
        let retry = reader.fetch_targets(FetchTarget::Failed);
        assert_eq!(retry.len(), 1);
        assert_eq!(retry[0].0, 1);
        Ok(())
    }

    fn batch(
        reader: &Reader<()>,
        target: FetchTarget,
        mut feed: impl FnMut(usize) -> Feed,
    ) -> FetchReport {
        fetch_batch(
            &reader.store,
            reader.fetch_targets(target),
            &AtomicBool::new(false),
            |i, _| Ok(feed(i)),
        )
    }

    #[test]
    fn reader_fits_both_panes_or_shows_one() {
        assert_eq!(headline_width(300.0), None);
        assert_eq!(headline_width(569.9), None);
        assert_eq!(headline_width(570.0), Some(190.0));
        assert_eq!(headline_width(630.0), Some(210.0));
        assert_eq!(headline_width(1500.0), Some(320.0));
    }

    #[test]
    fn reading_shortcuts_follow_filtered_indices_and_keep_other_feeds_unread() -> Result<()> {
        use egui::{Event, Key, Modifiers, OutputCommand};
        let root = tempfile::tempdir()?;
        let mut reader = start(root.path())?;
        reader.merge(subscriptions()?)?;
        let link = Url::parse("https://a.example/story")?;
        let report = batch(&reader, FetchTarget::All, |_| {
            let mut feed = issue(&[1, 2, 3, 4], 0);
            feed.articles[2].article_url = Some(link.clone());
            feed
        });
        reader.finish_fetch(report);
        let ctx = reader.ctx.clone();
        let press = |reader: &mut Reader<()>, key, modifiers| {
            let mut input = egui::RawInput::default();
            for pressed in [true, false] {
                input.events.push(Event::Key {
                    key,
                    physical_key: None,
                    modifiers,
                    pressed,
                    repeat: false,
                });
            }
            let mut output = ctx.run_ui(input, |_| {
                reader.shortcuts();
                reader.show_folders();
            });
            output.textures_delta.clear();
            output.platform_output.commands
        };
        reader.mark_read(1, true)?;
        press(&mut reader, Key::U, Modifiers::NONE);
        assert_eq!(reader.headlines.rows(4), 3);
        assert_eq!(reader.headlines.article(1), 2);
        press(&mut reader, Key::J, Modifiers::NONE);
        assert_eq!(reader.selected_article, Some(0));
        press(&mut reader, Key::J, Modifiers::NONE);
        assert_eq!(reader.selected_article, Some(2));
        let commands = press(&mut reader, Key::C, Modifiers::CTRL | Modifiers::SHIFT);
        assert!(
            matches!(commands.as_slice(), [OutputCommand::CopyText(url)] if url == link.as_str())
        );
        press(&mut reader, Key::M, Modifiers::NONE);
        assert!(reader.cache.unread(2));
        press(&mut reader, Key::K, Modifiers::NONE);
        assert_eq!(reader.selected_article, Some(3));
        press(&mut reader, Key::M, Modifiers::SHIFT);
        assert_eq!(reader.headlines.rows(4), 0);
        assert_eq!(reader.selected_article, Some(3));
        assert_eq!(reader.new_counts.totals, [4, 0]);
        press(&mut reader, Key::F, Modifiers::CTRL | Modifiers::SHIFT);
        assert!(reader.folder_dialog.is_some());
        press(&mut reader, Key::U, Modifiers::NONE);
        assert!(reader.headlines.only_unread);
        let mut input = egui::RawInput::default();
        input.events.push(Event::Text("Daily".into()));
        let mut output = ctx.run_ui(input, |_| reader.show_folders());
        output.textures_delta.clear();
        press(&mut reader, Key::Enter, Modifiers::NONE);
        assert!(reader.folder_dialog.is_none());
        assert_eq!(reader.subscriptions[0].folder, "Daily");
        drop(reader);
        let reader = start(root.path())?;
        assert!(!reader.headlines.has_unread());
        check_counts(&reader)
    }

    #[test]
    fn folders_preserve_selection_counts_and_membership_across_restart() -> Result<()> {
        use folders::Change;
        let root = tempfile::tempdir()?;
        let mut reader = start(root.path())?;
        let mut feeds = subscriptions()?;
        feeds[1].url = store::feed_url(
            "https://www.youtube.com/feeds/videos.xml?channel_id=UCabcdefghijklmnopqrstuv",
        )?;
        reader.merge(feeds)?;
        let report = batch(&reader, FetchTarget::All, |_| issue(&[1, 2], 0));
        reader.finish_fetch(report);
        reader.read_article(0);
        reader.change_folder(Change::Move("Daily".into()))?;
        assert_eq!(reader.selected_article, Some(0));
        reader.select_feed(1);
        reader.change_folder(Change::Move("Daily".into()))?;
        reader.toggle_folder(0);
        reader.mark_all_read();
        assert_eq!(reader.new_counts.totals, [0, 0]);
        assert_eq!(reader.new_counts.folders["Daily"].new_count, 1);
        assert_eq!(reader.subscription_rows.len(), 3);
        check_counts(&reader)?;
        reader.change_folder(Change::Rename("Daily & weekly".into()))?;
        reader.remove(1)?;
        reader.undo_deletion()?;
        drop(reader);
        let mut reader = start(root.path())?;
        assert_eq!(reader.new_counts.folders["Daily & weekly"].members, [0, 1]);
        reader.change_folder(Change::Ungroup)?;
        assert!(reader.new_counts.folders.is_empty());
        assert_eq!(reader.new_counts.totals, [1, 0]);
        check_counts(&reader)
    }

    #[test]
    fn collapsed_groups_keep_totals_and_selection() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut reader = start(root.path())?;
        let mut feeds = subscriptions()?;
        for suffix in ["uv", "wx"] {
            let mut channel = feeds[0].clone();
            channel.url = store::feed_url(&format!(
                "https://www.youtube.com/feeds/videos.xml?channel_id=UCabcdefghijklmnopqrst{suffix}"
            ))?;
            feeds.push(channel);
        }
        reader.merge(feeds)?;
        let report = batch(&reader, FetchTarget::All, |i| {
            issue(if i < 2 { &[1] } else { &[1, 2] }, 0)
        });
        reader.finish_fetch(report);
        assert_eq!(reader.new_counts.totals, [2, 4]);
        reader.selected_article = Some(0);
        reader.toggle_group(0);
        reader.toggle_group(1);
        assert!(matches!(
            reader.subscription_rows.as_slice(),
            [SubscriptionRow::Heading(0), SubscriptionRow::Heading(1)]
        ));
        assert_eq!(reader.selected_feed, Some(0));
        assert_eq!(reader.selected_article, Some(0));
        reader.mark_read(0, true)?;
        assert_eq!(reader.new_counts.totals, [1, 4]);
        reader.select_feed(2);
        reader.delete_articles(&BTreeSet::from([0]))?;
        assert_eq!(reader.new_counts.totals, [1, 3]);
        reader.undo_deletion()?;
        assert_eq!(reader.new_counts.totals, [1, 4]);
        reader.toggle_group(1);
        assert!(matches!(
            reader.subscription_rows.as_slice(),
            [
                SubscriptionRow::Heading(0),
                SubscriptionRow::Heading(1),
                SubscriptionRow::Feed(2),
                SubscriptionRow::Feed(3)
            ]
        ));
        check_counts(&reader)
    }

    #[test]
    fn incremental_counts_follow_import_edits_undo_and_restart() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut reader = start(root.path())?;
        assert!(reader.selected_feed.is_none());
        check_counts(&reader)?;
        let feeds = subscriptions()?;
        populate(&reader, &feeds[1].url)?;
        assert_eq!(reader.merge(feeds)?, 2);
        check_counts(&reader)?;
        let report = batch(&reader, FetchTarget::Selected(0), |_| {
            issue(&[1, 2, 3, 4], 10)
        });
        reader.finish_fetch(report);
        check_counts(&reader)?;
        reader.mark_read(0, true)?;
        check_counts(&reader)?;
        reader.mark_read(0, false)?;
        check_counts(&reader)?;
        reader.delete_articles(&BTreeSet::from([1]))?;
        check_counts(&reader)?;
        reader.undo_deletion()?;
        check_counts(&reader)?;
        reader.delete_articles(&BTreeSet::from([0, 2]))?;
        check_counts(&reader)?;
        reader.selected_article = Some(0);
        let report = batch(&reader, FetchTarget::Selected(0), |_| issue(&[5, 4, 2], 10));
        reader.finish_fetch(report);
        assert_eq!(reader.selected_article, Some(2));
        check_counts(&reader)?;
        reader.select_feed(1);
        reader.undo_deletion()?;
        assert_eq!(reader.selected_feed, Some(0));
        assert_eq!(reader.cache.new_count(), 1);
        check_counts(&reader)?;
        reader.remove(0)?;
        check_counts(&reader)?;
        reader.undo_deletion()?;
        check_counts(&reader)?;
        let expected = reader.new_counts.by_feed.clone();
        drop(reader);
        let reader = start(root.path())?;
        assert_eq!(reader.new_counts.by_feed, expected);
        check_counts(&reader)
    }

    #[test]
    fn partial_fetch_retry_and_selection_changes_keep_unaffected_state() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut reader = start(root.path())?;
        reader.merge(subscriptions()?)?;
        let report = batch(&reader, FetchTarget::All, |_| issue(&[1, 2], 1));
        reader.finish_fetch(report);
        check_counts(&reader)?;
        reader.selected_article = Some(1);
        let stamp = reader.cache_stamp;
        let report = fetch_batch(
            &reader.store,
            reader.fetch_targets(FetchTarget::All),
            &AtomicBool::new(false),
            |i, _| {
                if i == 0 {
                    Err(anyhow::anyhow!("offline"))
                } else {
                    Ok(issue(&[3], 1))
                }
            },
        );
        reader.finish_fetch(report);
        assert_eq!(reader.cache_stamp, stamp);
        assert_eq!(reader.selected_article, Some(1));
        check_counts(&reader)?;
        let targets = reader.fetch_targets(FetchTarget::Failed);
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].0, 0);
        reader.select_feed(1);
        reader.bulk_selection = Some(BTreeSet::from([0]));
        let report = fetch_batch(&reader.store, targets, &AtomicBool::new(false), |_, _| {
            Ok(issue(&[2], 1))
        });
        reader.finish_fetch(report);
        assert!(reader.fetch_problems.is_empty());
        assert!(reader.bulk_selection.is_some());
        check_counts(&reader)?;

        let stop = AtomicBool::new(false);
        let report = fetch_batch(
            &reader.store,
            reader.fetch_targets(FetchTarget::All),
            &stop,
            |_, _| {
                stop.store(true, Ordering::Relaxed);
                Ok(issue(&[7, 8, 9], 1))
            },
        );
        assert_eq!(report.cancelled, 1);
        assert_eq!(report.outcomes.len(), 1);
        // The UI can select a freshly written cache before the result arrives.
        reader.select_feed(0);
        reader.bulk_selection = Some(BTreeSet::from([1]));
        reader.finish_fetch(report);
        assert!(reader.bulk_selection.is_some());
        check_counts(&reader)
    }

    fn fill_budget(reader: &Reader<()>) -> Result<()> {
        let mut remaining = store::MAX_ARTICLE_CACHE;
        for sub in &reader.subscriptions {
            let path = reader.store.article_path(&sub.url);
            if path.try_exists()? {
                remaining = remaining
                    .checked_sub(fs::metadata(path)?.len())
                    .context("cache full")?;
            }
        }
        let filler = store::feed_url("https://damaged.example/feed")?;
        fs::File::create(reader.store.article_path(&filler))?.set_len(remaining)?;
        Ok(())
    }

    #[test]
    fn selected_eviction_and_repopulation_follow_actual_commit_order() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut reader = start(root.path())?;
        reader.merge(subscriptions()?)?;
        let report = batch(&reader, FetchTarget::Selected(0), |_| issue(&[1], 4096));
        reader.finish_fetch(report);
        fill_budget(&reader)?;
        reader.select_feed(1);
        let targets = reader.fetch_targets(FetchTarget::Selected(1));
        reader.select_feed(0);
        reader.selected_article = Some(0);
        let report = fetch_batch(&reader.store, targets, &AtomicBool::new(false), |_, _| {
            Ok(issue(&[2], 2048))
        });
        reader.finish_fetch(report);
        assert!(reader.cache.articles.is_empty());
        assert!(reader.selected_article.is_none());
        check_counts(&reader)?;

        fill_budget(&reader)?;
        // A evicts B, then B is repopulated and evicts A.
        let report = batch(&reader, FetchTarget::All, |i| {
            issue(&[3], if i == 0 { 1600 } else { 1100 })
        });
        assert!(report.outcomes.iter().all(|(_, _, result)| result.is_ok()));
        reader.finish_fetch(report);
        assert_eq!(reader.new_counts.by_feed[&reader.subscriptions[0].url], 0);
        assert_eq!(reader.new_counts.by_feed[&reader.subscriptions[1].url], 1);
        check_counts(&reader)
    }

    #[test]
    fn failed_article_edits_restore_the_display_and_undo_stack() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut reader = start(root.path())?;
        reader.merge(subscriptions()?)?;
        let report = batch(&reader, FetchTarget::Selected(0), |_| issue(&[1, 2], 50));
        reader.finish_fetch(report);
        let directory = root.path().join("articles");
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o500))?;
        assert!(reader.set_read(0..2, true).is_err());
        assert_eq!(reader.cache.new_count(), 2);
        check_counts(&reader)?;
        assert!(reader.delete_articles(&BTreeSet::from([0])).is_err());
        assert!(reader.undo.is_empty());
        check_counts(&reader)?;
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
        reader.delete_articles(&BTreeSet::from([0]))?;
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o500))?;
        assert!(reader.undo_deletion().is_err());
        assert_eq!(reader.undo.len(), 1);
        check_counts(&reader)?;
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
        reader.undo_deletion()?;
        check_counts(&reader)
    }

    #[test]
    fn failed_subscription_undo_reports_committed_eviction() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut reader = start(root.path())?;
        reader.merge(subscriptions()?)?;
        let report = batch(&reader, FetchTarget::All, |i| {
            issue(&[1], if i == 0 { 4096 } else { 10 })
        });
        reader.finish_fetch(report);
        reader.remove(1)?;
        fill_budget(&reader)?;
        let list = root.path().join("subscriptions.json");
        let held = root.path().join("held");
        fs::rename(&list, &held)?;
        fs::create_dir(&list)?;
        assert!(reader.undo_deletion().is_err());
        assert!(reader.cache.articles.is_empty());
        assert_eq!(reader.undo.len(), 1);
        check_counts(&reader)?;
        fs::remove_dir(&list)?;
        fs::rename(&held, &list)?;
        reader.undo_deletion()?;
        check_counts(&reader)
    }

    #[test]
    fn damaged_cache_survives_remove_undo_restart_and_cancel() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut reader = start(root.path())?;
        let url = store::feed_url("https://news.example/feed")?;
        let path = reader.store.article_path(&url);
        fs::write(&path, b"{")?;
        reader.new_url = url.to_string();
        reader.add()?;
        assert!(reader.cache_error.is_some());
        assert!(!reader.new_counts.by_feed.contains_key(&url));
        reader.remove(0)?;
        assert!(reader.store.subscriptions(None)?.is_empty());
        assert!(reader.selected_feed.is_none());
        assert_eq!(fs::read(&path)?, b"{");
        reader.undo_deletion()?;
        assert!(reader.cache_error.is_some());
        drop(reader);

        let mut reader = start(root.path())?;
        assert!(reader.cache_error.is_some());
        reader.confirming_reset = true;
        reader.finish_reset(false)?;
        assert!(reader.finish_reset(true).is_err());
        assert!(populate(&reader, &url).is_err());
        assert_eq!(fs::read(&path)?, b"{");
        reader.confirming_reset = true;
        reader.finish_reset(true)?;
        assert!(!path.try_exists()?);
        assert_eq!(reader.new_counts.by_feed[&url], 0);
        populate(&reader, &url)?;
        drop(reader);
        let reader = start(root.path())?;
        assert_eq!(reader.new_counts.by_feed[&url], 1);
        assert_eq!(reader.cache.articles.len(), 1);
        Ok(())
    }

    #[test]
    fn stale_edits_cannot_overwrite_damaged_history() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut reader = start(root.path())?;
        let url = store::feed_url("https://news.example/feed")?;
        populate(&reader, &url)?;
        reader.new_url = url.to_string();
        reader.add()?;
        reader.mark_read(0, true)?;
        reader.mark_read(0, false)?;
        let path = reader.store.article_path(&url);
        fs::write(&path, b"{")?;
        assert!(reader.delete_articles(&BTreeSet::from([0])).is_err());
        assert!(reader.undo.is_empty());
        assert!(!reader.new_counts.by_feed.contains_key(&url));
        assert!(reader.cache_error.is_some());
        assert_eq!(fs::read(path)?, b"{");
        Ok(())
    }

    #[test]
    fn failed_title_save_keeps_cached_articles_and_original_titles() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut reader = start(root.path())?;
        let mut feeds = subscriptions()?;
        feeds[1].title = "Custom".into();
        reader.merge(feeds)?;
        let report = batch(&reader, FetchTarget::All, |_| issue(&[1], 0));
        let list = root.path().join("subscriptions.json");
        fs::rename(&list, root.path().join("held"))?;
        fs::create_dir(list)?;
        let status = reader.finish_fetch(report);
        assert!(status.contains("Could not save feed titles"));
        assert!(reader.subscriptions[0].title.is_empty());
        assert_eq!(reader.subscriptions[1].title, "Custom");
        assert_eq!(reader.cache.new_count(), 1);
        check_counts(&reader)
    }

    #[test]
    fn failed_subscription_writes_preserve_cache_and_undo() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut reader = start(root.path())?;
        let url = store::feed_url("https://news.example/feed")?;
        populate(&reader, &url)?;
        reader.new_url = url.to_string();
        reader.add()?;
        let path = reader.store.article_path(&url);
        let original = fs::read(&path)?;
        let list = root.path().join("subscriptions.json");
        let hold = root.path().join("held");
        fs::rename(&list, &hold)?;
        fs::create_dir(&list)?;
        assert!(
            reader
                .change_folder(folders::Change::Move("News".into()))
                .is_err()
        );
        assert!(reader.subscriptions[0].folder.is_empty());
        assert!(reader.new_counts.folders.is_empty());
        assert!(reader.remove(0).is_err());
        assert_eq!(fs::read(&path)?, original);
        assert_eq!(reader.selected_feed, Some(0));
        assert!(reader.undo.is_empty());
        assert_eq!(reader.new_counts.by_feed[&url], 1);
        fs::remove_dir(&list)?;
        fs::rename(&hold, &list)?;
        reader.remove(0)?;
        assert!(!path.try_exists()?);
        fs::rename(&list, &hold)?;
        fs::create_dir(&list)?;
        assert!(reader.undo_deletion().is_err());
        assert!(!path.try_exists()?);
        assert_eq!(reader.undo.len(), 1);
        assert!(reader.subscriptions.is_empty());
        assert!(reader.new_counts.by_feed.is_empty());
        fs::remove_dir(&list)?;
        fs::rename(&hold, &list)?;
        reader.undo_deletion()?;
        assert_eq!(reader.new_counts.by_feed[&url], 1);
        assert_eq!(reader.store.subscriptions(None)?, reader.subscriptions);
        assert_eq!(reader.cache.articles.len(), 1);
        Ok(())
    }

    #[test]
    fn failed_cache_removal_keeps_data_and_allows_undo() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut reader = start(root.path())?;
        let url = store::feed_url("https://news.example/feed")?;
        populate(&reader, &url)?;
        reader.new_url = url.to_string();
        reader.add()?;
        let path = reader.store.article_path(&url);
        let original = fs::read(&path)?;
        let articles = root.path().join("articles");
        fs::set_permissions(&articles, fs::Permissions::from_mode(0o500))?;
        reader.remove(0)?;
        assert!(reader.store.subscriptions(None)?.is_empty());
        assert_eq!(fs::read(&path)?, original);
        reader.undo_deletion()?;
        assert_eq!(reader.new_counts.by_feed[&url], 1);

        fs::set_permissions(&path, fs::Permissions::from_mode(0o000))?;
        reader.select_feed(0);
        assert!(matches!(reader.cache_error, Some(CacheError::Permission)));
        assert!(!reader.new_counts.by_feed.contains_key(&url));
        assert!(populate(&reader, &url).is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        fs::write(&path, b"{")?;
        reader.select_feed(0);
        reader.confirming_reset = true;
        assert!(reader.finish_reset(true).is_err());
        assert_eq!(fs::read(&path)?, b"{");
        assert_eq!(reader.subscriptions.len(), 1);
        assert!(reader.cache_error.is_some());
        fs::set_permissions(articles, fs::Permissions::from_mode(0o700))?;
        Ok(())
    }

    #[test]
    fn full_content_is_manual_temporary_and_scoped_to_one_request() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut reader = start(root.path())?;
        reader.apply_subscriptions(subscriptions()?)?;
        let mut feed = issue(&[1, 2], 24);
        feed.articles[0].article_url = Some(Url::parse("https://example.org/story")?);
        reader
            .store
            .cache_writer()?
            .save_feed(&reader.subscriptions[0].url, feed)?;
        reader.select_feed(0);
        reader.open_article(Some(0));
        let original = serde_json::to_vec(&reader.cache)?;
        let _ = reader.fetch_targets(FetchTarget::All);
        let _ = reader.fetch_targets(FetchTarget::Selected(0));
        assert_eq!(reader.request_number, 0);

        let stale = reader.begin_article().unwrap();
        assert!(reader.begin_article().is_none());
        assert_eq!(reader.request_number, 1);
        reader.open_article(Some(1));
        assert!(reader.begin_article().is_none());
        reader.open_article(Some(0));
        let retry = reader.begin_article().unwrap();
        let content = || Content {
            text: "Here is the complete article from the publisher.".into(),
            truncated: false,
        };
        reader.finish_article(stale, Ok(content()));
        assert!(matches!(reader.article_view, ArticleView::Loading));
        let timeout = std::io::Error::from(std::io::ErrorKind::TimedOut);
        reader.finish_article(retry, Err(timeout.into()));
        assert!(matches!(reader.article_view, ArticleView::Failed));
        let request = reader.begin_article().unwrap();
        reader.finish_article(request, Ok(content()));
        assert_eq!(reader.article_view.visible().unwrap().text, content().text);
        reader.article_view.toggle();
        assert!(reader.article_view.visible().is_none());
        reader.article_view.toggle();
        assert!(reader.article_view.visible().is_some());
        assert_eq!(reader.request_number, 3);
        assert_eq!(serde_json::to_vec(&reader.cache)?, original);
        reader.select_feed(1);
        assert!(reader.article_view.visible().is_none());
        Ok(())
    }

    #[test]
    fn reading_zoom_handles_shifted_keys_keypad_and_limits() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut reader = start(root.path())?;
        let plus = Key::Character("+".into());
        assert_eq!(zoom_key(&plus, KeyCode::Equal.into()), Some(2));
        assert_eq!(zoom_key(&plus, KeyCode::Minus.into()), Some(2));
        let key = Key::Named(NamedKey::Enter);
        assert_eq!(zoom_key(&key, KeyCode::NumpadSubtract.into()), Some(-2));
        assert_eq!(zoom_key(&key, KeyCode::NumpadAdd.into()), Some(2));
        assert_eq!(zoom_key(&key, KeyCode::Digit0.into()), Some(0));
        assert_eq!(zoom_key(&key, KeyCode::KeyZ.into()), None);
        reader.resize_text(50);
        assert_eq!(reader.text_size, 52);
        reader.resize_text(-50);
        assert_eq!(reader.text_size, 12);
        reader.resize_text(0);
        assert_eq!(reader.text_size, 20);
        Ok(())
    }
}
