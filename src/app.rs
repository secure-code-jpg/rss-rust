use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::num::NonZeroU32;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use anyhow::{Context, Result, ensure};
use egui::{Color32, Label, RichText, ScrollArea, TextEdit, TextWrapMode};
use url::Url;
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::platform::wayland::WindowAttributesExtWayland;
use winit::window::{Theme, Window, WindowId};

use crate::articles::{CachedFeed, DeletedArticle, Status};
use crate::render::Painter;
use crate::store::{self, CacheError, RemovedCache, Store, Subscription};
use crate::worker::Client;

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
    FetchProgress(String),
    Fetch(Box<FetchReport>),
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
    fn message(&self) -> &str {
        match self {
            Self::Failed(message) => message,
            Self::NeedsLocalApproval => "Allow local access, then fetch this feed.",
            Self::NotStarted => "The worker stopped before this feed could start.",
        }
    }
}

struct FetchReport {
    client: Client,
    outcomes: Vec<(usize, Url, Result<String, FetchProblem>)>,
    stopped: bool,
    new_counts: HashMap<Url, usize>,
}

// Read one bounded cache at a time; retain only the counts.
fn new_counts<'a>(store: &Store, urls: impl IntoIterator<Item = &'a Url>) -> HashMap<Url, usize> {
    urls.into_iter()
        .filter_map(|url| {
            store.load_cache(url).ok().map(|cache| (url.clone(), cache.new_count()))
        })
        .collect()
}

pub fn run(mut client: Result<Client>) -> Result<()> {
    let store = Store::open()?;
    let subscriptions = store
        .subscriptions(client.as_mut().ok())
        .context("Reading saved subscriptions")?;
    let event_loop = EventLoop::with_user_event().build()?;
    let proxy = event_loop.create_proxy();
    let ctx = egui::Context::default();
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
        reader,
        display: None,
        deadline: None,
        error: None,
    };
    event_loop.run_app(&mut app)?;
    app.error.map_or(Ok(()), Err)
}

struct Reader<P = EventLoopProxy<Notification>> {
    ctx: egui::Context,
    proxy: P,
    store: Store,
    subscriptions: Vec<Subscription>,
    subscription_rows: Vec<SubscriptionRow>,
    new_counts: HashMap<Url, usize>,
    cache: CachedFeed,
    cache_error: Option<CacheError>,
    cache_stamp: Option<store::CacheStamp>,
    confirming_reset: bool,
    selected_feed: Option<usize>,
    selected_article: Option<usize>,
    bulk_selection: Option<BTreeSet<usize>>,
    undo: VecDeque<Deletion>,
    new_url: String,
    busy: bool,
    stop_fetch: Option<Arc<AtomicBool>>,
    fetch_problems: HashMap<Url, FetchProblem>,
    show_fetch_problems: bool,
    status: Option<String>,
    client: Option<Client>,
}

#[derive(Clone, Copy)]
enum SubscriptionRow {
    Heading(&'static str),
    Feed(usize),
}

fn subscription_rows(feeds: &[Subscription]) -> Vec<SubscriptionRow> {
    let mut rows = Vec::with_capacity(feeds.len() + 2);
    for (youtube, heading) in [(false, "Feeds"), (true, "YouTube")] {
        rows.push(SubscriptionRow::Heading(heading));
        rows.extend(feeds.iter().enumerate().filter_map(|(index, feed)| {
            (crate::feed::youtube_channel_id(&feed.url).is_some() == youtube)
                .then_some(SubscriptionRow::Feed(index))
        }));
    }
    rows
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
        let mut reader = Self {
            ctx,
            proxy,
            subscription_rows: subscription_rows(&subscriptions),
            new_counts: new_counts(&store, subscriptions.iter().map(|feed| &feed.url)),
            store,
            subscriptions,
            cache: CachedFeed::default(),
            cache_error: None,
            cache_stamp: None,
            confirming_reset: false,
            selected_feed: None,
            selected_article: None,
            bulk_selection: None,
            undo: VecDeque::new(),
            new_url: String::new(),
            busy: false,
            stop_fetch: None,
            fetch_problems: HashMap::new(),
            show_fetch_problems: false,
            status,
            client,
        };
        if !reader.subscriptions.is_empty() {
            reader.select_feed(0);
        }
        reader
    }

    fn select_feed(&mut self, index: usize) {
        self.selected_feed = Some(index);
        self.cache_error = None;
        self.confirming_reset = false;
        let url = &self.subscriptions[index].url;
        self.cache = match self.store.load_selection(url) {
            Ok((cache, stamp)) => {
                self.cache_stamp = stamp;
                self.new_counts.insert(url.clone(), cache.new_count());
                cache
            }
            Err(error) => {
                self.new_counts.remove(url);
                self.cache_stamp = None;
                self.cache_error = Some(error);
                CachedFeed::default()
            }
        };
        self.selected_article = None;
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
        self.new_counts.retain(|url, _| subscribed.contains(url));
        for feed in &feeds {
            if !self.new_counts.contains_key(&feed.url)
                && let Ok(cache) = self.store.load_cache(&feed.url)
            {
                self.new_counts.insert(feed.url.clone(), cache.new_count());
            }
        }
        self.subscription_rows = subscription_rows(&feeds);
        self.subscriptions = feeds;
    }

    fn refresh_new_counts(&mut self) {
        self.new_counts = new_counts(&self.store, self.subscriptions.iter().map(|feed| &feed.url));
        self.ctx.request_repaint();
    }

    fn update_selected_new_count(&mut self) {
        if let Some(index) = self.selected_feed {
            let url = &self.subscriptions[index].url;
            let count = self.cache.new_count();
            if self.new_counts.insert(url.clone(), count) != Some(count) {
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
                    || channel.is_some_and(|id| {
                        crate::feed::youtube_channel_id(&feed.url) == Some(id)
                    })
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
            self.selected_article = None;
            self.bulk_selection = None;
            self.cache = CachedFeed::default();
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
        let mut cache = self.cache.clone();
        let deleted = cache.delete(indices)?;
        let saved = self
            .store
            .save_cache_tracking_growth(&url, &cache, &mut self.cache_stamp);
        if !matches!(&saved, Ok(false)) {
            self.refresh_new_counts();
        }
        if let Err(error) = saved {
            self.select_feed(index);
            return Err(error);
        }
        self.remember(Deletion::Articles { url, deleted });
        self.cache = cache;
        self.update_selected_new_count();
        self.selected_article = None;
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
        let result = self.restore(&deletion);
        // Restoring articles can grow the cache and evict another feed.
        self.refresh_new_counts();
        if let Err(error) = result {
            self.undo.push_back(deletion);
            if let Some(index) = self.selected_feed {
                self.select_feed(index);
            }
            return Err(error);
        }
        Ok(())
    }

    fn restore(&mut self, deletion: &Deletion) -> Result<()> {
        match deletion {
            Deletion::Articles { url, deleted } => {
                let index = self
                    .subscriptions
                    .iter()
                    .position(|feed| &feed.url == url)
                    .context("Resubscribe to this feed to restore its articles")?;
                let mut cache = self.store.load_cache(url)?;
                cache.restore(deleted);
                self.store.save_cache(url, &cache)?;
                self.select_feed(index);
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
                    self.store.restore_subscription(url, cache, None)?;
                    self.select_feed(existing);
                } else {
                    ensure!(
                        self.subscriptions.len() < store::MAX_FEEDS,
                        "Subscription limit reached"
                    );
                    let mut feeds = self.subscriptions.clone();
                    let index = (*index).min(feeds.len());
                    feeds.insert(index, subscription.clone());
                    self.store.restore_subscription(url, cache, Some(&feeds))?;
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
        let index = self.selected_feed.context("Select a feed first")?;
        let url = &self.subscriptions[index].url;
        let mut may_have_evicted = false;
        let result = self.cache.mark_read(article, read, |cache| {
            // A failed growing write may already have evicted another feed.
            may_have_evicted = true;
            may_have_evicted =
                self.store
                    .save_cache_tracking_growth(url, cache, &mut self.cache_stamp)?;
            Ok(())
        });
        if may_have_evicted {
            self.refresh_new_counts();
        }
        if result.is_ok() {
            self.update_selected_new_count();
        } else {
            self.select_feed(index);
        }
        result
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
        let subscriptions: Vec<_> = self
            .subscriptions
            .iter()
            .enumerate()
            .filter(|(index, feed)| match target {
                FetchTarget::Selected(selected) => *index == selected,
                FetchTarget::All => true,
                FetchTarget::Failed => matches!(
                    self.fetch_problems.get(&feed.url),
                    Some(FetchProblem::Failed(_))
                ),
            })
            .map(|(index, feed)| (index, feed.clone()))
            .collect();
        let Some(mut client) = self.client.take_if(|_| !subscriptions.is_empty()) else {
            return;
        };
        let proxy = self.proxy.clone();
        let store = self.store.clone();
        let stop = Arc::new(AtomicBool::new(false));
        self.stop_fetch = Some(stop.clone());
        self.busy = true;
        self.status = Some(format!("Fetching {} feeds…", subscriptions.len()));
        let urls: Vec<_> = self.subscriptions.iter().map(|feed| feed.url.clone()).collect();
        std::thread::spawn(move || {
            let count = subscriptions.len();
            let mut outcomes = Vec::with_capacity(count);
            let mut stopped = false;
            let mut cache = store.cache_writer();
            for (position, (index, subscription)) in subscriptions.into_iter().enumerate() {
                if stop.load(Ordering::Relaxed) {
                    stopped = true;
                    break;
                }
                let result = if !client.is_usable() {
                    Err(FetchProblem::NotStarted)
                } else if !subscription.local_access
                    && crate::feed::local_candidate(&subscription.url)
                {
                    Err(FetchProblem::NeedsLocalApproval)
                } else {
                    let host = subscription.url.host_str().unwrap_or("feed");
                    let progress = format!("Fetching {}/{} · {host}", position + 1, count);
                    let _ = proxy.send_event(Notification::FetchProgress(progress));
                    cache
                        .as_mut()
                        .map_err(|error| anyhow::anyhow!("Could not open article cache: {error:#}"))
                        .and_then(|cache| {
                            let feed = client.fetch(
                                &subscription.url,
                                subscription.local_access,
                                subscription.allow_http,
                            )?;
                            let title = feed.title.clone();
                            cache.save_feed(&subscription.url, feed)?;
                            Ok(title)
                        })
                        .map_err(|error| {
                            FetchProblem::Failed(crate::feed::clean_title(&format!("{error:#}")))
                        })
                };
                outcomes.push((index, subscription.url, result));
            }
            let _ = proxy.send_event(Notification::Fetch(Box::new(FetchReport {
                client,
                outcomes,
                stopped,
                new_counts: new_counts(&store, &urls),
            })));
        });
    }

    fn handle_result(&mut self, notification: Notification) {
        if let Notification::FetchProgress(message) = notification {
            if self
                .stop_fetch
                .as_ref()
                .is_some_and(|stop| !stop.load(Ordering::Relaxed))
            {
                self.status = Some(message);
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
                let FetchReport {
                    client,
                    outcomes,
                    stopped,
                    new_counts,
                } = *report;
                self.new_counts = new_counts;
                self.stop_fetch = None;
                self.client = client.is_usable().then_some(client);
                let mut titles = Vec::new();
                let mut updated = 0;
                let mut failed = 0;
                let mut skipped = 0;
                let mut not_started = 0;
                for (index, url, outcome) in outcomes {
                    match outcome {
                        Ok(title) => {
                            updated += 1;
                            self.fetch_problems.remove(&url);
                            if self.subscriptions[index].title.is_empty() && !title.is_empty() {
                                titles.push((index, title));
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
                if skipped > 0 {
                    status.push_str(&format!(" · {skipped} local feeds need approval"));
                }
                if not_started > 0 {
                    status.push_str(&format!(" · {not_started} not started"));
                }
                if self.client.is_none() {
                    status.push_str(" · Restart Plain RSS to resume fetching");
                } else if stopped {
                    status.push_str(" · Stopped");
                }
                if !titles.is_empty() {
                    let mut feeds = self.subscriptions.clone();
                    for (index, title) in titles {
                        feeds[index].title = title;
                    }
                    if let Err(error) = self.apply_subscriptions(feeds) {
                        status.push_str(&format!(" · Could not save feed titles ({error:#})"));
                    }
                }
                // Another feed's fetch may have evicted the selected cache.
                if let Some(index) = self.selected_feed {
                    let article_id = self
                        .selected_article
                        .map(|article| self.cache.articles[article].id.clone());
                    self.select_feed(index);
                    self.selected_article = article_id.and_then(|id| {
                        self.cache
                            .articles
                            .iter()
                            .position(|article| article.id == id)
                    });
                }
                Ok(status)
            }
            Notification::Repaint(_) | Notification::FetchProgress(_) => unreachable!(),
        };
        self.status = Some(status.unwrap_or_else(|error| format!("{error:#}")));
    }

    fn ui(&mut self, root: &mut egui::Ui, window: &Arc<Window>) {
        let mut editing_url = false;
        egui::Panel::top("toolbar").show(root, |ui| {
            ui.add_enabled_ui(!self.busy, |ui| {
                ui.horizontal_wrapped(|ui| {
                    let field = ui.add(
                        TextEdit::singleline(&mut self.new_url)
                            .hint_text("Feed, Mastodon or YouTube channel URL")
                            .desired_width(220.0)
                            .char_limit(store::MAX_URL),
                    );
                    editing_url = field.has_focus();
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
            if let Some(stop) = &self.stop_fetch
                && ui
                    .add_enabled(
                        !stop.load(Ordering::Relaxed),
                        egui::Button::new("Stop after current"),
                    )
                    .clicked()
            {
                stop.store(true, Ordering::Relaxed);
                self.status = Some("Stopping after the current feed…".to_owned());
            }
        });
        if !self.busy
            && !editing_url
            && root.input_mut(|input| input.consume_key(egui::Modifiers::CTRL, egui::Key::Z))
            && let Err(error) = self.undo_deletion()
        {
            self.status = Some(format!("{error:#}"));
        }

        if self.status.is_some() || !self.fetch_problems.is_empty() {
            egui::Panel::bottom("status").show(root, |ui| self.fetch_status(ui));
        }

        egui::Panel::left("feeds")
            .default_size(218.0)
            .size_range(156.0..=340.0)
            .resizable(true)
            .show(root, |ui| {
                ui.horizontal(|ui| {
                    ui.strong("Subscriptions");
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
                ui.separator();
                let mut selection = None;
                ScrollArea::vertical()
                    .id_salt("subscriptions")
                    .auto_shrink([false, false])
                    .show_rows(ui, 24.0, self.subscription_rows.len(), |ui, rows| {
                        for position in rows {
                            let index = match self.subscription_rows[position] {
                                SubscriptionRow::Heading(heading) => {
                                    ui.add_sized(
                                        [ui.available_width(), 24.0],
                                        Label::new(RichText::new(heading).strong()),
                                    );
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
                            let label = match self.new_counts.get(&feed.url) {
                                Some(&count) if count > 0 => format!("{count} new · {title}"),
                                _ => title.to_owned(),
                            };
                            if row(ui, &label, Some(index) == self.selected_feed)
                                .on_hover_text(feed.url.as_str())
                                .clicked()
                            {
                                selection = Some(index);
                            }
                        }
                    });
                if let Some(index) = selection {
                    self.select_feed(index);
                }
            });

        egui::CentralPanel::default().show(root, |ui| {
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
            ui.add_enabled_ui(!self.busy, |ui| self.article_controls(ui));
            let mut opened = None;
            let max_list = (ui.available_height() * 0.32).clamp(72.0, 164.0);
            ScrollArea::vertical()
                .id_salt(("headlines", feed_index))
                .max_height(max_list)
                .auto_shrink([false, true])
                .show_rows(ui, 24.0, self.cache.articles.len(), |ui, rows| {
                    for index in rows {
                        ui.add_enabled_ui(!self.busy, |ui| {
                            let article = &self.cache.articles[index];
                            let state = match self.cache.status(index) {
                                Status::New => "New",
                                Status::Unread => "Unread",
                                Status::Read => "Read",
                            };
                            let label = format!("{state} · {}", article.title);
                            let selected = self.bulk_selection.as_ref().map_or_else(
                                || Some(index) == self.selected_article,
                                |indices| indices.contains(&index),
                            );
                            if row(ui, &label, selected).clicked() {
                                if let Some(indices) = self.bulk_selection.as_mut() {
                                    if !indices.remove(&index) {
                                        indices.insert(index);
                                    }
                                } else {
                                    opened = Some(index);
                                }
                            }
                        });
                    }
                });
            if let Some(index) = opened {
                self.selected_article = Some(index);
                if !matches!(self.cache.status(index), Status::Read)
                    && let Err(error) = self.mark_read(index, true)
                {
                    self.status = Some(format!("{error:#}"));
                }
            }
            ui.separator();
            if let Some(index) = self.selected_article {
                let article = &self.cache.articles[index];
                ScrollArea::vertical()
                    .id_salt(("article", feed_index, index))
                    .show(ui, |ui| {
                        ui.add(
                            Label::new(RichText::new(&article.title).size(21.0).strong()).wrap(),
                        );
                        if let Some(date) = &article.date {
                            ui.weak(date);
                        }
                        ui.add_space(8.0);
                        if youtube {
                            if let Some(link) = article.video_url() {
                                if ui.button("Copy video link").clicked() {
                                    ui.ctx().copy_text(link.clone());
                                }
                                ui.add(Label::new(link).wrap().selectable(true));
                            } else {
                                ui.weak("Fetch this channel again to obtain video links.");
                            }
                        } else if article.text.is_empty() {
                            ui.weak("This feed supplied no article text.");
                        } else {
                            ui.add(Label::new(&article.text).wrap().selectable(true));
                        }
                    });
            } else {
                ui.label(if youtube {
                    "Select a video to copy its link."
                } else {
                    "Select an article to read it."
                });
            }
        });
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

    fn article_controls(&mut self, ui: &mut egui::Ui) {
        let mut deleting = None;
        ui.horizontal_wrapped(|ui| {
            if let Some(indices) = self.bulk_selection.as_mut() {
                if ui.button("Select all").clicked() {
                    indices.extend(0..self.cache.articles.len());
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
                if ui.button("Select articles").clicked() {
                    self.bulk_selection = Some(BTreeSet::new());
                }
                if let Some(index) = self.selected_article {
                    if ui.button("Delete article").clicked() {
                        deleting = Some(BTreeSet::from([index]));
                    }
                    let read = matches!(self.cache.status(index), Status::Read);
                    if ui
                        .button(if read { "Mark unread" } else { "Mark read" })
                        .clicked()
                        && let Err(error) = self.mark_read(index, !read)
                    {
                        self.status = Some(format!("{error:#}"));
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

fn row(ui: &mut egui::Ui, title: &str, selected: bool) -> egui::Response {
    ui.add_sized(
        [ui.available_width(), 24.0],
        egui::Button::selectable(selected, title).wrap_mode(TextWrapMode::Truncate),
    )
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
        let output = ctx.run_ui(input, |ui| reader.ui(ui, window));
        self.input.handle_platform_output_with_event_loop(
            window,
            event_loop,
            output.platform_output,
        );
        self.painter.update_textures(&output.textures_delta);
        let shapes = ctx.tessellate(output.shapes, output.pixels_per_point);
        self.surface
            .resize(width, height)
            .map_err(|error| anyhow::anyhow!("Resizing Wayland buffer: {error}"))?;
        let mut buffer = self
            .surface
            .buffer_mut()
            .map_err(|error| anyhow::anyhow!("Reading Wayland buffer: {error}"))?;
        let background = match self.window.theme() {
            Some(Theme::Dark) => Color32::from_rgb(25, 27, 29),
            _ => Color32::from_rgb(249, 249, 249),
        };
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
        self.painter.free_textures(&output.textures_delta);
        Ok(())
    }
}

struct Desktop {
    reader: Reader,
    display: Option<Display>,
    deadline: Option<Instant>,
    error: Option<anyhow::Error>,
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
                    video_id: None,
                }],
            },
        )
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
        assert!(!reader.new_counts.contains_key(&url));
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
        assert_eq!(reader.new_counts[&url], 0);
        populate(&reader, &url)?;
        drop(reader);
        let reader = start(root.path())?;
        assert_eq!(reader.new_counts[&url], 1);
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
        assert!(!reader.new_counts.contains_key(&url));
        assert!(reader.cache_error.is_some());
        assert_eq!(fs::read(path)?, b"{");
        Ok(())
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
        assert!(reader.remove(0).is_err());
        assert_eq!(fs::read(&path)?, original);
        assert_eq!(reader.selected_feed, Some(0));
        assert!(reader.undo.is_empty());
        assert_eq!(reader.new_counts[&url], 1);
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
        assert!(reader.new_counts.is_empty());
        fs::remove_dir(&list)?;
        fs::rename(&hold, &list)?;
        reader.undo_deletion()?;
        assert_eq!(reader.new_counts[&url], 1);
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
        assert_eq!(reader.new_counts[&url], 1);

        fs::set_permissions(&path, fs::Permissions::from_mode(0))?;
        reader.select_feed(0);
        assert!(matches!(reader.cache_error, Some(CacheError::Permission)));
        assert!(!reader.new_counts.contains_key(&url));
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
}
