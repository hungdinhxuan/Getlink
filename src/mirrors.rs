use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::io::Read;
use std::sync::LazyLock;

use percent_encoding::percent_decode_str;
use regex::Regex;
use reqwest::{Url, blocking::Client};
use scraper::{Html, Selector};

use crate::privatebin;

static ARCHIVE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\.(?:rar|zip|7z|r\d{2}|z\d{2}|\d{3})$").unwrap());
static PASTE_URL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"https?://[^\s<>"`\[\]()]+"#).unwrap());
static REPACK_SIZE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\bRepack Size:\s*([0-9]+(?:\.[0-9]+)?)\s*(KB|MB|GB|TB)\s*$").unwrap()
});

#[derive(Clone, Debug)]
pub struct Part {
    pub url: Url,
    pub name: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Mirror {
    pub host: String,
    pub label: String,
    pub parts: Vec<Part>,
    paste: Option<Url>,
}

pub struct Article {
    pub title: String,
    pub mirrors: Vec<Mirror>,
    pub size_hint: Option<u64>,
}

fn article_details(html: &str) -> (String, Option<u64>) {
    let document = Html::parse_document(html);
    let title = document
        .select(&Selector::parse("h1.entry-title").unwrap())
        .next()
        .map(|heading| heading.text().collect::<String>().trim().to_owned())
        .unwrap_or_default();
    let sizes = Selector::parse(".entry-content p").unwrap();
    let mut matches = document.select(&sizes).filter_map(|element| {
        let text = element.text().collect::<String>();
        let groups = REPACK_SIZE.captures(&text)?;
        let size = groups[1].parse::<f64>().ok()?;
        let power = match &groups[2].to_ascii_uppercase()[..] {
            "KB" => 1,
            "MB" => 2,
            "GB" => 3,
            _ => 4,
        };
        let bytes = size * 1024_f64.powi(power);
        (bytes.is_finite() && bytes >= 1.0 && bytes < u64::MAX as f64).then_some(bytes as u64)
    });
    let size_hint = matches
        .next()
        .filter(|first| matches.all(|size| *first == size));
    (title, size_hint)
}

pub fn is_http(url: &Url) -> bool {
    matches!(url.scheme(), "https" | "http") && url.host_str().is_some()
}

pub fn archive_name(name: &str) -> Option<String> {
    let name = percent_decode_str(name.trim()).decode_utf8_lossy();
    ARCHIVE.is_match(&name).then(|| name.into_owned())
}

fn part(url: Url, text: &str) -> Part {
    let name = url
        .fragment()
        .and_then(archive_name)
        .or_else(|| url.path_segments()?.next_back().and_then(archive_name))
        .or_else(|| archive_name(text));
    Part { url, name }
}

fn parse_mirrors(html: &str, page: &Url) -> Vec<Mirror> {
    let doc = Html::parse_document(html);
    let selector = Selector::parse(
        ".entry-content h2, .entry-content h3, .entry-content h4, .entry-content a[href]",
    )
    .unwrap();
    let mut mirrors: Vec<Mirror> = Vec::new();
    let mut direct = false;
    let mut active = None;
    for element in doc.select(&selector) {
        let text = element.text().collect::<String>();
        let text = text.trim();
        if element.value().name() != "a" {
            direct = text
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .eq_ignore_ascii_case("Download Mirrors (Direct Links)");
            active = None;
            continue;
        }
        if !direct {
            continue;
        }
        let Some(url) = element
            .attr("href")
            .and_then(|href| page.join(href).ok())
            .filter(is_http)
        else {
            continue;
        };
        if let Some(host) = text
            .strip_prefix("Filehoster:")
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            active = Some(mirrors.len());
            let paste = (url.host_str() == Some("paste.fitgirl-repacks.site")
                && url.fragment().is_some())
            .then_some(url);
            mirrors.push(Mirror {
                host: host.into(),
                label: host.into(),
                parts: Vec::new(),
                paste,
            });
        } else if let Some(index) = active {
            let part = part(url, text);
            if part.name.is_some() {
                mirrors[index].parts.push(part);
            }
        }
    }
    mirrors
}

pub fn load_article(client: &Client, url: Url) -> Result<Article, Box<dyn Error>> {
    let response = client.get(url).send()?.error_for_status()?;
    let page = response.url().clone();
    let mut html = String::new();
    response.take(12_000_000).read_to_string(&mut html)?;
    let mut mirrors = parse_mirrors(&html, &page);
    let mut paste_error = None;
    for mirror in &mut mirrors {
        if mirror.parts.is_empty()
            && let Some(paste) = mirror.paste.take()
        {
            match privatebin::read_paste(client, paste) {
                Ok(text) => mirror.parts.extend(
                    PASTE_URL
                        .find_iter(&text)
                        .filter_map(|m| Url::parse(m.as_str()).ok())
                        .filter(is_http)
                        .map(|url| part(url, "")),
                ),
                Err(error) => paste_error = Some(error),
            }
        }
        let mut seen = HashSet::new();
        mirror.parts.retain(|part| seen.insert(part.url.clone()));
    }
    mirrors.retain(|mirror| !mirror.parts.is_empty());
    if mirrors.is_empty() {
        return Err(
            paste_error.unwrap_or_else(|| "Không tìm thấy mục mirror có tệp tải xuống.".into())
        );
    }
    let mut totals = HashMap::new();
    for mirror in &mirrors {
        *totals.entry(mirror.host.to_ascii_lowercase()).or_insert(0) += 1;
    }
    let mut occurrences = HashMap::new();
    for mirror in &mut mirrors {
        let host = mirror.host.to_ascii_lowercase();
        if totals[&host] > 1 {
            let number = occurrences.entry(host).or_insert(0);
            *number += 1;
            mirror.label = format!("{} · Bộ {number}", mirror.host);
        }
    }
    let (title, size_hint) = article_details(&html);
    Ok(Article {
        title,
        mirrors,
        size_hint,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_uses_an_unambiguous_size_hint() {
        let meta = |size| {
            format!(
                r#"<h1 class="entry-title">Game</h1><div class="entry-content"><p>Repack Size: <strong>{size}</strong></p></div>"#
            )
        };
        assert_eq!(
            article_details(&meta("2.5 GB")),
            ("Game".into(), Some(2_684_354_560))
        );
        assert_eq!(article_details(&meta("from 1.2 GB")).1, None);
        assert_eq!(article_details(&meta("2.5–4.1 GB")).1, None);
    }

    #[test]
    fn direct_mirrors_keep_duplicate_hosts_and_ignore_torrents() {
        let html = r##"<div class="entry-content">
          <h3>Download Mirrors (Direct Links)</h3><ul>
          <li><a href="/list">Filehoster: DataNodes</a></li>
          <div><a href="https://datanodes.to/a/game.part01.rar">Part 1</a></div>
          <li><a href="/list">Filehoster: FileKeeper.net</a></li>
          <div><a href="/b#game.part02.rar">Part 2</a></div></ul>
          <h3>Download Mirrors (Torrent)</h3><a href="/unrelated.rar">Other</a>
          <h3>Download Mirrors (Direct Links)</h3>
          <a href="/next">Filehoster: DataNodes</a><a href="/c/game.part01.rar">Part 1</a>
        </div>"##;
        let mirrors = parse_mirrors(html, &Url::parse("https://example.test/").unwrap());
        assert_eq!(
            mirrors.iter().map(|m| m.host.as_str()).collect::<Vec<_>>(),
            ["DataNodes", "FileKeeper.net", "DataNodes"]
        );
        assert!(mirrors.iter().all(|m| m.parts.len() == 1));
        assert_eq!(mirrors[1].parts[0].name.as_deref(), Some("game.part02.rar"));
    }
}
