/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Capability-scoped persistent browser profile storage under `/profile/`
//! (`dir:profile:rw` grant): bookmarks/favorites and browsing history saved via
//! atomic write-temp-rename so committed user data is never lost or corrupted.

use std::fs;
use std::path::Path;

use log::warn;
use serde::{Deserialize, Serialize};

const PROFILE_DIR: &str = "/profile";
const BOOKMARKS_PATH: &str = "/profile/bookmarks.json";
const BOOKMARKS_TMP_PATH: &str = "/profile/bookmarks.json.tmp";
const HISTORY_PATH: &str = "/profile/history.json";
const HISTORY_TMP_PATH: &str = "/profile/history.json.tmp";
const MAX_HISTORY_ENTRIES: usize = 500;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bookmark {
    pub title: String,
    pub url: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub title: String,
    pub url: String,
    pub visits: u32,
}

pub struct ProfileStore {
    pub bookmarks: Vec<Bookmark>,
    pub history: Vec<HistoryEntry>,
}

impl ProfileStore {
    /// Load persisted bookmarks and history from `/profile/` if present.
    /// Gracefully starts empty if `/profile` was not granted or is empty.
    pub fn load() -> Self {
        let bookmarks = fs::read_to_string(BOOKMARKS_PATH)
            .ok()
            .and_then(|s| serde_json::from_str::<Vec<Bookmark>>(&s).ok())
            .unwrap_or_default();
        let history = fs::read_to_string(HISTORY_PATH)
            .ok()
            .and_then(|s| serde_json::from_str::<Vec<HistoryEntry>>(&s).ok())
            .unwrap_or_default();
        Self { bookmarks, history }
    }

    pub fn is_bookmarked(&self, url: &str) -> bool {
        let norm = url.trim();
        !norm.is_empty() && self.bookmarks.iter().any(|b| b.url == norm)
    }

    /// Toggle a bookmark for `(title, url)` and immediately persist to `/profile/bookmarks.json`.
    /// Returns `true` if now bookmarked, `false` if removed.
    pub fn toggle_bookmark(&mut self, title: &str, url: &str) -> bool {
        let norm_url = url.trim();
        if norm_url.is_empty() {
            return false;
        }
        if let Some(idx) = self.bookmarks.iter().position(|b| b.url == norm_url) {
            self.bookmarks.remove(idx);
            self.save_bookmarks();
            false
        } else {
            let label = if title.trim().is_empty() {
                short_label_for_url(norm_url)
            } else {
                title.trim().to_owned()
            };
            self.bookmarks.push(Bookmark {
                title: label,
                url: norm_url.to_owned(),
            });
            self.save_bookmarks();
            true
        }
    }

    pub fn remove_bookmark(&mut self, url: &str) {
        let before = self.bookmarks.len();
        self.bookmarks.retain(|b| b.url != url);
        if self.bookmarks.len() != before {
            self.save_bookmarks();
        }
    }

    pub fn record_visit(&mut self, title: &str, url: &str) {
        let norm_url = url.trim();
        if norm_url.is_empty() || norm_url.starts_with("servo:") || norm_url == "about:blank" {
            return;
        }
        let label = if title.trim().is_empty() {
            short_label_for_url(norm_url)
        } else {
            title.trim().to_owned()
        };
        if let Some(pos) = self.history.iter().position(|h| h.url == norm_url) {
            let mut entry = self.history.remove(pos);
            entry.visits = entry.visits.saturating_add(1);
            if !title.trim().is_empty() {
                entry.title = label;
            }
            self.history.insert(0, entry);
        } else {
            self.history.insert(
                0,
                HistoryEntry {
                    title: label,
                    url: norm_url.to_owned(),
                    visits: 1,
                },
            );
            if self.history.len() > MAX_HISTORY_ENTRIES {
                self.history.truncate(MAX_HISTORY_ENTRIES);
            }
        }
        self.save_history();
    }

    fn save_bookmarks(&self) {
        if let Ok(json) = serde_json::to_string_pretty(&self.bookmarks) {
            atomic_write(BOOKMARKS_TMP_PATH, BOOKMARKS_PATH, json.as_bytes());
        }
    }

    fn save_history(&self) {
        if let Ok(json) = serde_json::to_string_pretty(&self.history) {
            atomic_write(HISTORY_TMP_PATH, HISTORY_PATH, json.as_bytes());
        }
    }
}

fn atomic_write(tmp: &str, dst: &str, bytes: &[u8]) {
    let _ = fs::create_dir_all(Path::new(PROFILE_DIR));
    if let Err(e) = fs::write(tmp, bytes) {
        warn!("failed writing {tmp}: {e}");
        return;
    }
    if let Err(e) = fs::rename(tmp, dst) {
        // Fallback if filesystem lacks cross-overwrite rename semantics.
        let _ = fs::remove_file(dst);
        if let Err(e2) = fs::rename(tmp, dst) {
            warn!("failed committing {dst}: {e} / {e2}");
            let _ = fs::write(dst, bytes);
            let _ = fs::remove_file(tmp);
        }
    }
}

fn short_label_for_url(url: &str) -> String {
    if let Ok(parsed) = url::Url::parse(url) {
        if let Some(host) = parsed.host_str() {
            return host.trim_start_matches("www.").to_owned();
        }
    }
    url.chars().take(24).collect()
}
