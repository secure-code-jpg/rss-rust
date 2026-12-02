use std::num::NonZeroU32;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use anyhow::{Context, Result, ensure};
use egui::{Color32, Label, RichText, ScrollArea, TextEdit, TextWrapMode};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::platform::wayland::WindowAttributesExtWayland;
use winit::window::{Theme, Window, WindowId};

use crate::feed::Article;
use crate::render::Painter;
use crate::store::{self, Store, Subscription};
use crate::worker::Client;

enum Notification {
    Repaint(Instant),
    Import(Client, Result<Option<Vec<Subscription>>>),
    Export(Result<bool>),
    FetchProgress(String),
    Fetch(Box<FetchReport>),
}

struct FetchReport {
    client: Client,
    titles: Vec<(usize, String)>,
    updated: usize,
    failed: usize,
    skipped: usize,
    stopped: bool,
    first_error: Option<String>,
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
    let mut reader = Reader {
        ctx,
        proxy,
        store,
        subscriptions,
        articles: Vec::new(),
        selected_feed: None,
        selected_article: None,
        new_url: String::new(),
        busy: false,
        stop_fetch: None,
        status,
        client,
    };
    if !reader.subscriptions.is_empty() {
        reader.select_feed(0);
    }
    let mut app = Desktop {
        reader,
        display: None,
        deadline: None,
        error: None,
    };
    event_loop.run_app(&mut app)?;
    app.error.map_or(Ok(()), Err)
}

struct Reader {
    ctx: egui::Context,
    proxy: EventLoopProxy<Notification>,
    store: Store,
    subscriptions: Vec<Subscription>,
    articles: Vec<Article>,
    selected_feed: Option<usize>,
    selected_article: Option<usize>,
    new_url: String,
    busy: bool,
    stop_fetch: Option<Arc<AtomicBool>>,
    status: Option<String>,
    client: Option<Client>,
}

impl Reader {
    fn select_feed(&mut self, index: usize) {
        self.selected_feed = Some(index);
        self.articles = match self.store.articles(&self.subscriptions[index].url) {
            Ok(articles) => articles,
            Err(error) => {
                self.status = Some(format!("Could not read the article cache · {error:#}"));
                Vec::new()
            }
        };
        self.selected_article = (!self.articles.is_empty()).then_some(0);
    }

    fn apply_subscriptions(&mut self, feeds: Vec<Subscription>) -> Result<()> {
        self.store.save_subscriptions(&feeds)?;
        self.subscriptions = feeds;
        Ok(())
    }

    fn add(&mut self) -> Result<()> {
        let url = crate::feed::profile_feed_url(store::feed_url(&self.new_url)?)?;
        ensure!(
            !self.subscriptions.iter().any(|feed| feed.url == url),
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
        });
        self.apply_subscriptions(feeds)?;
        self.new_url.clear();
        self.status = Some("Feed added".to_owned());
        self.select_feed(index);
        Ok(())
    }

    fn remove(&mut self, index: usize) -> Result<()> {
        let mut feeds = self.subscriptions.clone();
        let removed = feeds.remove(index);
        self.apply_subscriptions(feeds)?;
        self.store.remove_feed(&removed.url);
        self.status = Some("Feed removed".to_owned());
        if self.subscriptions.is_empty() {
            self.selected_feed = None;
            self.selected_article = None;
            self.articles.clear();
        } else {
            self.select_feed(index.min(self.subscriptions.len() - 1));
        }
        Ok(())
    }

    fn merge(&mut self, incoming: Vec<Subscription>) -> Result<usize> {
        let mut feeds = self.subscriptions.clone();
        let before = feeds.len();
        let mut seen: std::collections::HashSet<_> =
            feeds.iter().map(|feed| feed.url.clone()).collect();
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

    fn fetch(&mut self, selected: Option<usize>) {
        if self.busy {
            return;
        }
        let Some(mut client) = self.client.take() else {
            return;
        };
        let subscriptions: Vec<_> = match selected {
            Some(index) => vec![(index, self.subscriptions[index].clone())],
            None => self.subscriptions.iter().cloned().enumerate().collect(),
        };
        let proxy = self.proxy.clone();
        let store = self.store.clone();
        let stop = Arc::new(AtomicBool::new(false));
        self.stop_fetch = Some(stop.clone());
        self.busy = true;
        self.status = Some(format!("Fetching {} feeds…", subscriptions.len()));
        std::thread::spawn(move || {
            let mut titles = Vec::new();
            let mut updated = 0;
            let mut failed = 0;
            let mut skipped = 0;
            let mut first_error = None;
            let mut stopped = false;
            let mut cache = store.cache_writer();
            for (position, (index, subscription)) in subscriptions.iter().enumerate() {
                if stop.load(Ordering::Relaxed) {
                    stopped = true;
                    break;
                }
                if !subscription.local_access && crate::feed::local_candidate(&subscription.url) {
                    skipped += 1;
                    continue;
                }
                let host = subscription.url.host_str().unwrap_or("feed");
                let progress =
                    format!("Fetching {}/{} · {host}", position + 1, subscriptions.len(),);
                let _ = proxy.send_event(Notification::FetchProgress(progress));
                let result = cache
                    .as_mut()
                    .map_err(|error| anyhow::anyhow!("Could not open article cache: {error:#}"))
                    .and_then(|cache| {
                        let feed = client.fetch(&subscription.url, subscription.local_access)?;
                        cache.save_feed(&subscription.url, &feed)?;
                        Ok(feed.title)
                    });
                match result {
                    Ok(title) => {
                        updated += 1;
                        if subscription.title.is_empty() && !title.is_empty() {
                            titles.push((*index, title));
                        }
                    }
                    Err(error) => {
                        failed += 1;
                        first_error.get_or_insert_with(|| format!("{host} · {error:#}"));
                    }
                }
                if !client.is_usable() {
                    failed += subscriptions.len() - position - 1;
                    break;
                }
            }
            let _ = proxy.send_event(Notification::Fetch(Box::new(FetchReport {
                client,
                titles,
                updated,
                failed,
                skipped,
                stopped,
                first_error,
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
                    titles,
                    updated,
                    failed,
                    skipped,
                    stopped,
                    first_error,
                } = *report;
                self.stop_fetch = None;
                self.client = client.is_usable().then_some(client);
                let mut status = format!("Fetched {updated} · Failed {failed}");
                if skipped > 0 {
                    status.push_str(&format!(" · {skipped} local feeds need approval"));
                }
                if stopped {
                    status.push_str(" · Stopped");
                }
                if let Some(error) = first_error {
                    status.push_str(" · ");
                    status.push_str(&error);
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
                if let Some(index) = self.selected_feed {
                    self.select_feed(index);
                }
                Ok(status)
            }
            Notification::Repaint(_) | Notification::FetchProgress(_) => unreachable!(),
        };
        self.status = Some(status.unwrap_or_else(|error| format!("{error:#}")));
    }

    fn ui(&mut self, root: &mut egui::Ui, window: &Arc<Window>) {
        egui::Panel::top("toolbar").show(root, |ui| {
            ui.add_enabled_ui(!self.busy, |ui| {
                ui.horizontal_wrapped(|ui| {
                    let field = ui.add(
                        TextEdit::singleline(&mut self.new_url)
                            .hint_text("Feed or Mastodon profile URL")
                            .desired_width(220.0)
                            .char_limit(store::MAX_URL),
                    );
                    let submit = ui
                        .add_enabled(!self.new_url.trim().is_empty(), egui::Button::new("Add"))
                        .clicked()
                        || (field.lost_focus()
                            && ui.input(|input| input.key_pressed(egui::Key::Enter)));
                    if submit && let Err(error) = self.add() {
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
                        self.fetch(Some(index));
                    }
                    if ui
                        .add_enabled(
                            self.client.is_some() && !self.subscriptions.is_empty(),
                            egui::Button::new("Fetch all"),
                        )
                        .clicked()
                    {
                        self.fetch(None);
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

        if let Some(status) = &self.status {
            egui::Panel::bottom("status").show(root, |ui| {
                ui.add(Label::new(status).wrap_mode(TextWrapMode::Truncate))
                    .on_hover_text(status);
            });
        }

        egui::Panel::left("feeds")
            .default_size(218.0)
            .size_range(156.0..=340.0)
            .resizable(true)
            .show(root, |ui| {
                ui.horizontal(|ui| {
                    ui.strong("Feeds");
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
                    }
                }
                ui.separator();
                let mut selection = None;
                ScrollArea::vertical()
                    .id_salt("subscriptions")
                    .auto_shrink([false, false])
                    .show_rows(ui, 24.0, self.subscriptions.len(), |ui, rows| {
                        for index in rows {
                            let feed = &self.subscriptions[index];
                            let title = if feed.title.is_empty() {
                                feed.url.as_str()
                            } else {
                                &feed.title
                            };
                            if row(ui, title, Some(index) == self.selected_feed)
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
            if self.articles.is_empty() {
                ui.label("No articles cached. Select Fetch to load this feed.");
                return;
            }
            let max_list = (ui.available_height() * 0.32).clamp(72.0, 164.0);
            ScrollArea::vertical()
                .id_salt(("headlines", feed_index))
                .max_height(max_list)
                .auto_shrink([false, true])
                .show_rows(ui, 24.0, self.articles.len(), |ui, rows| {
                    for index in rows {
                        let article = &self.articles[index];
                        if row(ui, &article.title, Some(index) == self.selected_article).clicked() {
                            self.selected_article = Some(index);
                        }
                    }
                });
            ui.separator();
            if let Some(index) = self.selected_article {
                let article = &self.articles[index];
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
                        if article.text.is_empty() {
                            ui.weak("This feed supplied no article text.");
                        } else {
                            ui.add(Label::new(&article.text).wrap().selectable(true));
                        }
                    });
            }
        });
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
