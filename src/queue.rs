use std::path::{Path, PathBuf};

use reqwest::Url;
use ring::digest::{SHA256, digest};

use crate::{
    downloads::{Progress, Summary},
    mirrors::{self, Article, Mirror},
};

pub const DEFAULT_HOST: &str = "FuckingFast";

pub enum State {
    Pending,
    Reading,
    Ready,
    Downloading,
    Stopped(String),
    Finished { detail: String, failed: bool },
    ReadFailed(String),
}

pub struct Item {
    pub url: Url,
    pub title: String,
    pub size_hint: Option<u64>,
    pub mirrors: Vec<Mirror>,
    pub selected: Option<usize>,
    pub state: State,
    pub directory: Option<PathBuf>,
}

impl Item {
    fn new(url: Url) -> Self {
        let title = url
            .path_segments()
            .and_then(|mut segments| segments.rfind(|part| !part.is_empty()))
            .map(|slug| slug.replace('-', " "))
            .unwrap_or_else(|| url.to_string());
        Self {
            url,
            title,
            size_hint: None,
            mirrors: Vec::new(),
            selected: None,
            state: State::Pending,
            directory: None,
        }
    }

    pub fn set_article(&mut self, article: Article) {
        if !article.title.is_empty() {
            self.title = article.title;
        }
        self.size_hint = article.size_hint;
        self.mirrors = article.mirrors;
        self.selected = self
            .mirrors
            .iter()
            .position(|mirror| mirror.host.eq_ignore_ascii_case(DEFAULT_HOST));
        self.state = State::Ready;
    }

    pub fn mirror(&self) -> Option<&Mirror> {
        self.mirrors.get(self.selected?)
    }

    pub fn is_eligible(&self) -> bool {
        matches!(self.state, State::Pending | State::Reading)
            || matches!(self.state, State::Ready | State::Stopped(_)) && self.mirror().is_some()
    }

    pub fn finish(&mut self, summary: Summary) {
        let available = summary.completed + summary.existing;
        if summary.cancelled {
            self.state = State::Stopped(format!("Đã dừng. Có {available} tệp trong thư mục."));
            return;
        }
        let failed = summary.first_error.is_some() || summary.unavailable > 0;
        let mut detail = if failed {
            format!("Có {available} tệp trong thư mục.")
        } else {
            format!("Hoàn tất {available} tệp.")
        };
        if summary.unavailable > 0 {
            detail.push_str(&format!(
                " Máy chủ báo không tìm thấy {} tệp (HTTP 404/410).",
                summary.unavailable
            ));
        }
        if let Some(error) = summary.first_error {
            detail.push('\n');
            detail.push_str(&error);
        }
        self.state = State::Finished { detail, failed };
    }

    pub fn select(&mut self, selected: Option<usize>) {
        self.selected = selected;
        self.state = State::Ready;
    }

    pub fn destination(&mut self, root: &Path, use_subfolder: bool) -> PathBuf {
        self.directory
            .get_or_insert_with(|| {
                if !use_subfolder {
                    return root.to_owned();
                }
                let slug = self
                    .url
                    .path_segments()
                    .and_then(|mut pieces| pieces.rfind(|piece| !piece.is_empty()))
                    .unwrap_or("bai-viet");
                let slug: String = slug
                    .chars()
                    .take(90)
                    .map(|character| {
                        if character.is_ascii_alphanumeric() || matches!(character, '-' | '_') {
                            character
                        } else {
                            '-'
                        }
                    })
                    .collect();
                let hash = digest(&SHA256, self.url.as_str().as_bytes());
                let suffix: String = hash.as_ref()[..5]
                    .iter()
                    .map(|value| format!("{value:02x}"))
                    .collect();
                root.join(format!("{slug}-{suffix}"))
            })
            .clone()
    }
}

#[derive(Default)]
pub struct Added {
    pub count: usize,
    pub duplicates: usize,
    pub invalid: Vec<String>,
}

pub fn add_urls(items: &mut Vec<Item>, input: &str) -> Added {
    let mut result = Added::default();
    for token in input.split_whitespace() {
        let Some(mut url) = Url::parse(token).ok().filter(mirrors::is_http) else {
            result.invalid.push(token.to_owned());
            continue;
        };
        url.set_fragment(None);
        if items.iter().any(|item| item.url == url) {
            result.duplicates += 1;
        } else {
            items.push(Item::new(url));
            result.count += 1;
        }
    }
    result
}

#[derive(Default)]
pub struct Estimate {
    pub speed: f64,
    current: usize,
    sizes: Vec<Option<u64>>,
}

impl Estimate {
    pub fn observe(&mut self, progress: &Progress) {
        let speed = progress.bytes_per_second;
        self.speed = if self.current == progress.current && speed > 0.0 && self.speed > 0.0 {
            self.speed * 0.75 + speed * 0.25
        } else {
            speed
        };
        self.current = progress.current;
        self.sizes.resize(progress.count, None);
        if let Some(size) = progress.total.filter(|size| *size > 0)
            && let Some(slot) = progress
                .current
                .checked_sub(1)
                .and_then(|index| self.sizes.get_mut(index))
        {
            *slot = Some(size);
        }
    }

    pub fn typical_part(&self) -> Option<u64> {
        let (bytes, count) = self
            .sizes
            .iter()
            .flatten()
            .fold((0u64, 0), |(bytes, count), size| {
                (bytes.saturating_add(*size), count + 1)
            });
        bytes.checked_div(count)
    }

    pub fn remaining(&self, progress: &Progress, hint: Option<u64>) -> Option<u64> {
        let index = progress.current.checked_sub(1)?;
        let earlier = self.sizes.get(..index)?;
        let remaining = self.sizes.get(index..)?;
        let known = remaining
            .iter()
            .flatten()
            .fold(0u64, |bytes, size| bytes.saturating_add(*size));
        let current_bytes = if remaining.first().is_some_and(Option::is_some) {
            progress.bytes
        } else {
            0
        };
        let exact_remaining = known.saturating_sub(current_bytes);
        let unknown = remaining.iter().filter(|size| size.is_none()).count() as u64;
        if unknown == 0 {
            return Some(exact_remaining);
        }

        let typical = self.typical_part();
        if let Some(hint) = hint {
            let processed = earlier.iter().fold(progress.bytes, |bytes, size| {
                bytes.saturating_add(
                    size.or(typical)
                        .unwrap_or(hint / progress.count.max(1) as u64),
                )
            });
            let hinted_remaining = hint.saturating_sub(processed);
            if hinted_remaining > exact_remaining {
                return Some(hinted_remaining);
            }
        }
        Some(
            known
                .saturating_add(typical?.saturating_mul(unknown))
                .saturating_sub(progress.bytes),
        )
    }
}

pub fn waiting_bytes(items: &[Item], typical_part: Option<u64>) -> Option<u64> {
    items
        .iter()
        .filter(|item| item.is_eligible())
        .try_fold(0u64, |bytes, item| {
            let count = item.mirror()?.parts.len() as u64;
            let size = item
                .size_hint
                .or_else(|| typical_part.map(|typical| typical.saturating_mul(count)))?;
            Some(bytes.saturating_add(size))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adds_urls_in_order_ignoring_repeated_fragments_and_rejecting_invalid_lines() {
        let mut items = Vec::new();
        let added = add_urls(
            &mut items,
            "https://example.com/a/#one\nhttps://example.com/b/ https://example.com/a/#two\ninvalid",
        );
        assert_eq!(added.count, 2);
        assert_eq!(added.duplicates, 1);
        assert_eq!(added.invalid, ["invalid"]);
        assert_eq!(items[0].url.path(), "/a/");
        assert_eq!(items[1].url.path(), "/b/");
    }

    #[test]
    fn estimates_remaining_parts_from_article_size_or_observed_transfer_sizes() {
        let mut estimate = Estimate::default();
        let mut progress = Progress {
            current: 1,
            count: 3,
            bytes: 20,
            total: Some(100),
            ..Default::default()
        };
        estimate.observe(&progress);
        assert_eq!(estimate.remaining(&progress, Some(260)), Some(240));
        assert_eq!(estimate.remaining(&progress, None), Some(280));
        progress.current = 3;
        progress.total = Some(60);
        estimate.observe(&progress);
        assert_eq!(estimate.remaining(&progress, Some(260)), Some(40));
    }
}
