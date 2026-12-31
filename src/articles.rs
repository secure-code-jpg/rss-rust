#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::feed::{Article, Feed, MAX_ARTICLES, valid_id, validate_articles};

const MAX_HISTORY: usize = 1_024;
const MAX_DELETIONS: usize = 8_192;

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
struct ArticleState {
    read: bool,
    new: bool,
    last_seen: u64,
}

pub enum Status {
    New,
    Unread,
    Read,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CachedFeed {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) validator: Option<crate::feed::Validator>,
    pub(crate) title: String,
    pub articles: Vec<Article>,
    #[serde(default)]
    generation: u64,
    #[serde(default)]
    history: BTreeMap<String, ArticleState>,
    #[serde(default)]
    deleted: BTreeSet<String>,
}

pub struct DeletedArticle {
    index: usize,
    article: Article,
    state: ArticleState,
}

impl CachedFeed {
    pub fn validate(&self) -> Result<()> {
        validate_articles(&self.title, &self.articles)?;
        ensure!(
            self.history.len() <= MAX_HISTORY && self.deleted.len() <= MAX_DELETIONS,
            "Article history is too large"
        );
        ensure!(
            self.history
                .keys()
                .chain(self.deleted.iter())
                .all(|id| valid_id(id)),
            "Invalid identifier in article history"
        );
        Ok(())
    }

    pub fn migrate(&mut self) {
        let original_len = self.articles.len();
        let mut ids = BTreeSet::new();
        self.articles.retain_mut(|article| {
            if article.id.is_empty() {
                article.id = article.fingerprint();
            }
            !self.deleted.contains(&article.id) && ids.insert(article.id.clone())
        });
        if self.articles.is_empty()
            || self.articles.len() != original_len
            || self.validator.as_ref().is_some_and(|v| !v.valid())
        {
            self.validator = None;
        }
        for id in ids {
            self.history.entry(id).or_default();
        }
        self.trim_history();
    }

    pub fn refresh(&mut self, feed: Feed) {
        self.validator = None;
        self.title = feed.title;
        self.generation = self.generation.saturating_add(1);
        let mut ids = BTreeSet::new();
        self.articles = feed
            .articles
            .into_iter()
            .filter(|article| {
                if self.deleted.contains(&article.id) {
                    return false;
                }
                // Older entries may have used a content hash before the feed supplied an ID.
                let fingerprint = (!self.deleted.is_empty()).then(|| article.fingerprint());
                if fingerprint
                    .as_ref()
                    .is_some_and(|id| self.deleted.contains(id))
                    || !ids.insert(article.id.clone())
                {
                    return false;
                }
                if let Some(state) = self.history.get_mut(&article.id) {
                    state.new = false;
                    state.last_seen = self.generation;
                    return true;
                }
                let fingerprint = fingerprint.unwrap_or_else(|| article.fingerprint());
                let previous = self.history.get(&fingerprint);
                self.history.insert(
                    article.id.clone(),
                    ArticleState {
                        read: previous.is_some_and(|state| state.read),
                        new: previous.is_none(),
                        last_seen: self.generation,
                    },
                );
                true
            })
            .collect();
        self.trim_history();
    }

    pub fn unchanged(&mut self) {
        self.generation = self.generation.saturating_add(1);
        for article in &self.articles {
            if let Some(state) = self.history.get_mut(&article.id) {
                state.new = false;
                state.last_seen = self.generation;
            }
        }
    }

    pub fn status(&self, index: usize) -> Status {
        match self.history.get(&self.articles[index].id) {
            Some(state) if state.read => Status::Read,
            Some(state) if state.new => Status::New,
            _ => Status::Unread,
        }
    }

    pub fn new_count(&self) -> usize {
        (0..self.articles.len())
            .filter(|&index| matches!(self.status(index), Status::New))
            .count()
    }

    pub fn unread(&self, index: usize) -> bool {
        !matches!(self.status(index), Status::Read)
    }

    pub fn mark_read(
        &mut self,
        indices: std::ops::Range<usize>,
        read: bool,
        save: impl FnOnce(&Self) -> Result<()>,
    ) -> Result<()> {
        // Only the two flags on cached articles change. Save once and keep
        // enough to roll back without copying the text or older history.
        let articles = self
            .articles
            .get(indices)
            .context("Invalid article range")?;
        let mut previous = [None; MAX_ARTICLES];
        let edit =
            articles
                .iter()
                .zip(&mut previous)
                .try_for_each(|(article, old)| -> Result<()> {
                    let state = self
                        .history
                        .get_mut(&article.id)
                        .context("Missing article reading history")?;
                    *old = Some((state.read, state.new));
                    state.read = read;
                    state.new = false;
                    Ok(())
                });
        let result = edit.and_then(|()| save(self));
        if result.is_err() {
            for (article, old) in articles.iter().zip(previous) {
                if let Some(flags) = old
                    && let Some(state) = self.history.get_mut(&article.id)
                {
                    (state.read, state.new) = flags;
                }
            }
        }
        result
    }

    pub fn delete(&mut self, indices: &BTreeSet<usize>) -> Result<Vec<DeletedArticle>> {
        ensure!(
            self.deleted.len() + indices.len() <= MAX_DELETIONS,
            "This feed has reached its saved deletion limit"
        );
        let mut deleted = Vec::new();
        for &index in indices.iter().rev() {
            let article = self.articles.remove(index);
            let state = self.history.remove(&article.id).unwrap_or_default();
            self.deleted.insert(article.id.clone());
            deleted.push(DeletedArticle {
                index,
                article,
                state,
            });
        }
        self.validator = None;
        deleted.reverse();
        Ok(deleted)
    }

    pub fn restore(&mut self, deleted: &[DeletedArticle]) {
        self.validator = None;
        let mut restored = BTreeSet::new();
        for entry in deleted {
            let id = &entry.article.id;
            restored.insert(id);
            self.deleted.remove(id);
            if !self.articles.iter().any(|article| &article.id == id) {
                self.articles
                    .insert(entry.index.min(self.articles.len()), entry.article.clone());
                let mut state = entry.state;
                state.new = state.new && state.last_seen == self.generation;
                self.history.insert(id.clone(), state);
            }
        }
        while self.articles.len() > MAX_ARTICLES {
            let index = self
                .articles
                .iter()
                .rposition(|article| !restored.contains(&article.id))
                .expect("an undo action contains at most one feed's articles");
            self.articles.remove(index);
        }
        self.trim_history();
    }

    pub fn has_history(&self) -> bool {
        !self.history.is_empty() || !self.deleted.is_empty()
    }

    fn trim_history(&mut self) {
        if self.history.len() <= MAX_HISTORY {
            return;
        }
        let visible: BTreeSet<_> = self.articles.iter().map(|article| &article.id).collect();
        let mut older: Vec<_> = self
            .history
            .iter()
            .filter(|(id, _)| !visible.contains(id))
            .map(|(id, state)| (state.last_seen, id.clone()))
            .collect();
        older.sort_unstable();
        let excess = self.history.len() - MAX_HISTORY;
        for (_, id) in older.into_iter().take(excess) {
            self.history.remove(&id);
        }
    }
}
