use std::io::Write;
use std::process::{Command, Stdio};
use std::time::{Instant, Duration};
use std::collections::{HashMap, HashSet};
use crossterm::event::{self, Event, KeyCode};
use ratatui::prelude::*;
use crate::tui::{main, Page, PageAction, Spinner};
use crate::config::{Section, Feed, FeedId, FeedConfig, Post, Posts};
use crate::download::*;
use crate::database::*;

/// The download state of this feed.
enum DownloadState {
    /// It is queued to be downloaded but is not being downloaded yet.
    Queued,

    /// Is being downloaded.
    Downloading,
}

/// State of the feeds.
pub struct FeedState {
    /// A global spinner that can be used to draw a spin animation.
    pub spinner: Spinner,

    /// State of the feeds.
    feed_config: FeedConfig,

    /// A map of feeds that are currently queued to be downloaded.
    downloading: HashMap<FeedId, DownloadState>,

    /// A set of feeds whose last download failed.
    failed: HashSet<FeedId>,

    /// A list of downloaded feeds.
    ///
    /// Once a feed is downloaded, it is impossible to download again for the
    /// session.
    downloaded: HashSet<FeedId>,
}

impl FeedState {
    /// Create a new feed state.
    pub fn new(feed_config: FeedConfig) -> Self {
        Self {
            feed_config,
            downloading: HashMap::new(),
            spinner:     Spinner::new(),
            downloaded:  HashSet::new(),
            failed:      HashSet::new(),
        }
    }

    /// Check whether the `feed_id` is being currently downloaded.
    pub fn is_downloading(&self, feed_id: &FeedId) -> bool {
        self.downloading.get(&feed_id)
            .map(|state| matches!(state, DownloadState::Downloading))
            .unwrap_or(false)
    }

    /// Check whether the last download of `feed_id` failed.
    pub fn download_failed(&self, feed_id: &FeedId) -> bool {
        self.failed.contains(feed_id)
    }

    /// Get a reference to a feed.
    pub fn get_feed(&self, feed_id: &FeedId) -> Option<&Feed> {
        self.feed_config.sections.get(feed_id.section_idx)
            .map(|section| section.feeds.get(feed_id.feed_idx))
            .flatten()
    }

    /// Get a mutable reference to a feed.
    pub fn get_feed_mut(&mut self, feed_id: &FeedId) -> Option<&mut Feed> {
        self.feed_config.sections.get_mut(feed_id.section_idx)
            .map(|section| section.feeds.get_mut(feed_id.feed_idx))
            .flatten()
    }

    /// Get a reference to a section.
    pub fn get_section(&self, section_idx: usize) -> Option<&Section> {
        self.feed_config.sections.get(section_idx)
    }

    /// Check if the `feed` contains the following `post`.
    pub fn contains_post(&self, feed: &FeedId, post: &Post) -> bool {
        self.get_feed(feed)
            .map(|feed| feed.posts.contains(post))
            .unwrap()
    }

    /// Insert new `posts` into `feed`.
    pub fn insert_posts(&mut self, feed: &FeedId, posts: Posts) {
        let feed = self.get_feed_mut(feed).unwrap();
        feed.posts.append(posts);
    }
}

/// The application state.
///
/// The downloads and database are handled in separate threads that are started
/// at the creation of the application.
pub struct App {
    /// The TUI page stack.
    pages: Vec<Box<dyn Page>>,

    /// Application state.
    feed_state: FeedState,

    /// State of the background feed downloader.
    download: DownloadChannel,

    /// State of the background feed storage.
    database: DatabaseChannel,
}

impl App {
    /// Create a new application state given the `config`.
    pub fn new(mut feeds: FeedConfig) -> Self {
        let download = DownloadChannel::spawn_downloader_thread();
        let database = DatabaseChannel::spawn_database_thread(&mut feeds);
        let pages = vec![
            Box::new(main::MainPage::new(&feeds)) as Box<dyn Page>];
        let feed_state = FeedState::new(feeds);

        Self { download, database, pages, feed_state }
    }

    /// Run the application.
    pub fn run<B: Backend>(mut self, terminal: &mut Terminal<B>) {
        // Set the tick rate for animations.
        let fps = 60;
        let tick_rate = Duration::from_millis(1000 / fps);
        let mut last_tick = Instant::now();

        loop {
            // Draw the page.
            terminal.draw(|f| self.draw(f)).unwrap();

            // If there's an active download, we have to do ticks because of
            // animations and polls and stuff.
            if !self.feed_state.downloading.is_empty() {
                // Handle events from the background downloader.
                self.handle_download_events();

                // Our input handler _blocks_, so we will poll for events on a
                // timeout and only call the handler when we get an event.
                let timeout = tick_rate
                    .checked_sub(last_tick.elapsed())
                    .unwrap_or(Duration::ZERO);

                if event::poll(timeout).unwrap() {
                    if self.handle_input() {
                        break;
                    }
                }

                // Animate the global spinner.
                if last_tick.elapsed() >= tick_rate {
                    let now = Instant::now();
                    self.feed_state.spinner.tick(now);
                    last_tick = now;
                }
            } else {
                // No active download. We can block on input
                if self.handle_input() {
                    break;
                }
            }
        }
    }

    /// Handle the input for the app in a blocking manner.
    ///
    /// Returns whether we should exit the application.
    fn handle_input(&mut self) -> bool {
        // Get the key.
        let Event::Key(key) = event::read().unwrap() else {
            return false;
        };

        // Global escape: pop page if possible. If we're on the first page, we
        // allow this event to reach it, otherwise we use it to pop the current
        // page.
        if self.pages.len() > 1 {
            if matches!(key.code, KeyCode::Esc | KeyCode::Char('h')) {
                self.go_back();
                return false;
            }
        }

        // Shared list navigation hook for all pages. If we handle the input
        // here, it won't be passed to the page specific handler.
        let page = self.pages.last_mut().unwrap();
        let mut input_handled = true;
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => page.list().up(1),
            KeyCode::Down | KeyCode::Char('j') => page.list().down(1),
            KeyCode::PageUp | KeyCode::Char('K') => page.list().up(10),
            KeyCode::PageDown | KeyCode::Char('J') => page.list().down(10),
            KeyCode::Char('g') => page.list().up(usize::MAX),
            KeyCode::Char('G') => page.list().down(usize::MAX),
            KeyCode::Char('q') => return true,
            _ => input_handled = false,
        }

        // If we have handled the input above, there's nothing else to do.
        if input_handled {
            return false;
        }

        // We haven't handled the input above. The page might wanna handle it
        // instead.
        match page.on_key(key.code, &mut self.feed_state) {
            PageAction::None                  => {},
            PageAction::NewPage(p)            => self.new_page(p),
            PageAction::DownloadFeed(feed_id) => self.start_download(feed_id),
            PageAction::DownloadAllFeeds      => self.download_all(),
            PageAction::CopyToClipboard(url)  => Self::to_clipboard(&url),

            PageAction::MarkFeedRead(feed_id) => {
                // Crate the vector that will be saved in the database.
                let mut posts = Posts::new();

                // Go through each post in the feed and mark it as read.
                let feed = self.feed_state.get_feed_mut(&feed_id).unwrap();

                // Build a vector of unread posts.
                let posts_to_mark: Vec<Post> = feed.posts.as_ref().iter()
                    .filter(|post| !post.read)
                    .cloned()
                    .collect();

                // Mark the unread posts as read.
                for mut post in posts_to_mark.into_iter() {
                    feed.posts.mark_read(&post.id, true);
                    post.read = true;
                    posts.insert(post);
                }

                // Save the unread posts in our database.
                let feed_url = feed.url.as_str().into();
                self.database.request_tx.send(DatabaseRequest::SavePosts {
                    feed_url, posts
                }).expect("Database channel closed abruptly");
            },

            PageAction::TogglePostRead(feed_id, post_id) => {
                // Get the post and toggle its read state.
                let feed = self.feed_state.get_feed_mut(&feed_id).unwrap();
                feed.posts.toggle_read(&post_id);

                // Save the post in our database.
                let post = feed.posts.get_by_id(&post_id).unwrap();
                let posts = Posts::from(post.clone());
                let feed_url = feed.url.as_str().into();
                self.database.request_tx.send(DatabaseRequest::SavePosts {
                    feed_url, posts
                }).expect("Database channel closed abruptly");
            },
        }

        false
    }

    /// Copy the string `s` into the system clipboard using wl-copy.
    fn to_clipboard(s: &str) {
        let mut child = Command::new("wl-copy")
            .stdin(Stdio::piped())
            .spawn()
            .expect("Failed to spawn wl-copy");

        {
            let stdin = child
                .stdin
                .as_mut()
                .expect("Failed to open stdin for wl-copy");

            stdin
                .write_all(s.as_bytes())
                .expect("Failed to write to wl-copy stdin");
        }

        let status = child.wait().expect("Failed to wait on wl-copy");

        if !status.success() {
            panic!("wl-copy exited with non-zero status");
        }
    }

    /// Go back from the currently shown page to the one before.
    fn go_back(&mut self) {
        if self.pages.len() > 1 {
            self.pages.pop();
        }
    }

    /// Go from the current page to a new page.
    fn new_page(&mut self, mut page: Box<dyn Page>) {
        page.on_new(&mut self.feed_state, &self.database);
        self.pages.push(page);
    }

    /// Draw the page.
    fn draw(&mut self, f: &mut Frame) {
        self.pages.last_mut().unwrap().draw(f, &self.feed_state);
    }

    /// Start downloading a single feed.
    fn start_download(&mut self, feed: FeedId) {
        // If this feed was downloaded already, don't download it again.
        if self.feed_state.downloaded.contains(&feed) { return; }

        // Mark the feed as queued up for download.
        self.feed_state.downloading.insert(feed.clone(), DownloadState::Queued);

        // Send the request to the downloader.
        let url = self.feed_state.get_feed(&feed).unwrap().url.clone();
        self.download
            .request_tx
            .send(DownloadRequest::Feed { feed, url })
            .expect("The downloader has closed abruptly.");
    }

    /// Download all feeds.
    ///
    /// One downloader is spawned for each section.
    fn download_all(&mut self) {
        // Build the URL map for the request.
        let mut url_map = UrlMap::from(&self.feed_state.feed_config);

        // Queue up all feeds.
        for (section_idx, section) in url_map.0.iter_mut().enumerate() {
            for (feed_idx, url_opt) in section.iter_mut().enumerate() {
                let feed = FeedId { section_idx, feed_idx };

                // If this feed has been already downloaded, don't download it
                // again.
                if self.feed_state.downloaded.contains(&feed) {
                    *url_opt = None;
                    continue;
                }

                // If we're already downloading something, do not change the
                // queue state.
                //
                // NOTE We intentionally do not remove feeds from the map while
                // downloading. `FeedId` is index-based (section_idx, feed_idx),
                // so removing a feed would shift indices and invalidate
                // existing IDs.
                //
                // Re-queuing a feed that is already downloading is not ideal,
                // but in practice this is unlikely for my use case
                // (downloading all feeds at app startup), so we accept the
                // trade-off.
                if !self.feed_state.downloading.contains_key(&feed) {
                    self.feed_state.downloading
                        .insert(feed, DownloadState::Queued);
                }
            }
        }

        // Send the request to the downloader.
        self.download
            .request_tx
            .send(DownloadRequest::All(url_map))
            .expect("The downloader has closed abruptly.");
    }

    /// Handle events from the background downloader _in a non-blocking manner_.
    fn handle_download_events(&mut self) {
        for response in self.download.response_rx.try_iter() {
            match response {
                DownloadResponse::Started(feed) => {
                    self.feed_state.downloading.insert(
                        feed, DownloadState::Downloading);
                },
                DownloadResponse::Failed(feed) => {
                    self.feed_state.downloading.remove(&feed);
                    self.feed_state.failed.insert(feed);
                },
                DownloadResponse::Finished { feed, mut posts } => {
                    // Retain only new posts.
                    posts.retain(|p| !self.feed_state.contains_post(&feed, p));

                    // Save them in the feed.
                    self.feed_state.insert_posts(&feed, posts.clone());

                    // Save them in the database.
                    let feed_url = self.feed_state.get_feed(&feed)
                        .unwrap()
                        .url
                        .as_str()
                        .into();

                    self.database.request_tx.send(DatabaseRequest::SavePosts {
                        feed_url, posts
                    }).expect("The database channel closed abruptly.");

                    // Remove the feed's downloading status.
                    self.feed_state.downloading.remove(&feed);

                    // Mark the feed as downloaded.
                    self.feed_state.failed.remove(&feed);
                    self.feed_state.downloaded.insert(feed);
                },
            }
        }
    }

}
