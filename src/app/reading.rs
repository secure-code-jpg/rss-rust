#![forbid(unsafe_code)]

use super::{BTreeSet, CachedFeed, FetchTarget, FolderDialog, Reader, Status};
use egui::{Event, Key, Modifiers};

// Keep original cache indices so reading, deleting and undoing always address
// the same articles. Only rebuild the list when the selected cache changes.
#[derive(Default)]
pub(super) struct Headlines {
    pub(super) only_unread: bool,
    unread: Vec<usize>,
    reveal: Option<usize>,
}

impl Headlines {
    pub(super) fn clear(&mut self) {
        self.unread.clear();
        self.reveal = None;
    }

    pub(super) fn index(&mut self, cache: &CachedFeed) -> usize {
        self.unread.clear();
        let mut new = 0;
        for index in 0..cache.articles.len() {
            let status = cache.status(index);
            if !matches!(status, Status::Read) {
                self.unread.push(index);
                new += usize::from(matches!(status, Status::New));
            }
        }
        new
    }

    pub(super) fn has_unread(&self) -> bool {
        !self.unread.is_empty()
    }

    pub(super) fn rows(&self, total: usize) -> usize {
        if self.only_unread {
            self.unread.len()
        } else {
            total
        }
    }

    pub(super) fn article(&self, row: usize) -> usize {
        if self.only_unread {
            self.unread[row]
        } else {
            row
        }
    }

    pub(super) fn take_scroll_row(&mut self) -> Option<usize> {
        let index = self.reveal.take()?;
        // A newly read headline disappears in unread mode. Keep the adjacent
        // row in view, including when returning from full screen.
        Some(if self.only_unread {
            self.unread
                .partition_point(|&i| i < index)
                .min(self.unread.len().saturating_sub(1))
        } else {
            index
        })
    }

    fn adjacent_unread(&self, current: Option<usize>, backwards: bool) -> Option<usize> {
        let unread = &self.unread;
        if backwards {
            unread
                .iter()
                .rev()
                .find(|&&i| current.is_none_or(|c| i < c))
                .or_else(|| unread.last())
        } else {
            unread
                .iter()
                .find(|&&i| current.is_none_or(|c| i > c))
                .or_else(|| unread.first())
        }
        .copied()
    }
}

impl<P> Reader<P> {
    pub(super) fn read_article(&mut self, index: usize) {
        self.open_article(Some(index));
        if self.cache.unread(index)
            && let Err(error) = self.mark_read(index, true)
        {
            self.status = Some(format!("{error:#}"));
        }
        self.ctx.request_repaint();
    }

    pub(super) fn navigate_unread(&mut self, backwards: bool) {
        if let Some(index) = self
            .headlines
            .adjacent_unread(self.selected_article, backwards)
        {
            self.headlines.reveal = Some(index);
            self.read_article(index);
        }
    }

    pub(super) fn mark_all_read(&mut self) {
        if self.headlines.has_unread()
            && let Err(error) = self.set_read(0..self.cache.articles.len(), true)
        {
            self.status = Some(format!("{error:#}"));
        }
    }

    pub(super) fn toggle_read(&mut self) {
        if let Some(index) = self.selected_article
            && let Err(error) = self.mark_read(index, self.cache.unread(index))
        {
            self.status = Some(format!("{error:#}"));
        }
    }

    pub(super) fn copy_link(&mut self) {
        if let Some(url) = self.publisher() {
            self.ctx.copy_text(url.as_str().to_owned());
            self.status = Some("Article link copied".into());
        } else if let (Some(feed), Some(index)) = (self.selected_feed, self.selected_article)
            && crate::feed::youtube_channel_id(&self.subscriptions[feed].url).is_some()
            && let Some(link) = self.cache.articles[index].video_url()
        {
            self.ctx.copy_text(link);
            self.status = Some("Video link copied".into());
        }
    }

    pub(super) fn shortcuts(&mut self) -> Option<FetchTarget> {
        if self.busy || self.folder_dialog.is_some() {
            return None;
        }
        // Match modifiers exactly: egui's consume_key also matches extra Shift
        // or Alt. A held key must never mark or delete a run of articles.
        let (key, mods) = self.ctx.input(|i| {
            i.events.iter().find_map(|event| {
                if let Event::Key {
                    key,
                    pressed: true,
                    repeat: false,
                    modifiers,
                    ..
                } = event
                {
                    Some((*key, *modifiers))
                } else {
                    None
                }
            })
        })?;
        if self.ctx.text_edit_focused() || self.ctx.any_popup_open() {
            return None;
        }
        let ctrl_shift = Modifiers::CTRL | Modifiers::SHIFT;
        if !self.fullscreen && key == Key::Z && mods.matches_exact(Modifiers::CTRL) {
            if let Err(error) = self.undo_deletion() {
                self.status = Some(format!("{error:#}"));
            }
            return None;
        }
        if self.bulk_selection.is_some() {
            return None;
        }
        let feed = self.selected_feed?;
        match key {
            Key::J | Key::N | Key::K if mods.is_none() => self.navigate_unread(key == Key::K),
            Key::M if mods.is_none() => self.toggle_read(),
            Key::C if mods.matches_exact(ctrl_shift) => self.copy_link(),
            _ if self.fullscreen => {}
            Key::U if mods.is_none() => self.headlines.only_unread ^= true,
            Key::M if mods.matches_exact(Modifiers::SHIFT) => self.mark_all_read(),
            Key::F if mods.matches_exact(ctrl_shift) => {
                self.folder_dialog = Some(FolderDialog::default())
            }
            Key::R if mods.matches_exact(ctrl_shift) => return Some(FetchTarget::All),
            Key::R if mods.matches_exact(Modifiers::CTRL) => {
                return Some(FetchTarget::Selected(feed));
            }
            Key::Delete if mods.is_none() => {
                if let Some(index) = self.selected_article
                    && let Err(error) = self.delete_articles(&BTreeSet::from([index]))
                {
                    self.status = Some(format!("{error:#}"));
                }
            }
            _ => {}
        }
        None
    }
}
