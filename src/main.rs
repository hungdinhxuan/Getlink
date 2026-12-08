use std::collections::HashSet;
use std::error::Error;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::Parser;
use reqwest::{Url, blocking::Client};
use scraper::{Html, Selector};

const DEFAULT_PAGE: &str = "https://fitgirl-repacks.site/onimusha-way-of-the-sword/";

#[derive(Parser)]
#[command(about = "Trích xuất liên kết từ HTML của một trang web")]
struct Args {
    /// URL của trang cần đọc
    #[arg(default_value = DEFAULT_PAGE)]
    url: Url,

    /// Chỉ lấy liên kết trong nội dung bài viết WordPress (.entry-content)
    #[arg(long)]
    post_only: bool,

    /// Ghi mỗi liên kết trên một dòng vào tệp UTF-8
    #[arg(short, long, value_name = "FILE")]
    output: Option<PathBuf>,
}

fn extract_links(html: &str, page_url: &Url, post_only: bool) -> Vec<Url> {
    let document = Html::parse_document(html);
    let base_selector = Selector::parse("base[href]").expect("valid base selector");
    let base_url = document
        .select(&base_selector)
        .next()
        .and_then(|element| element.attr("href"))
        .and_then(|href| page_url.join(href).ok());
    let base_url = base_url.as_ref().unwrap_or(page_url);

    let selector = if post_only {
        ".entry-content a[href], .entry-content area[href]"
    } else {
        "a[href], area[href]"
    };
    let link_selector = Selector::parse(selector).expect("valid link selector");
    let mut seen = HashSet::new();

    document
        .select(&link_selector)
        .filter_map(|element| element.attr("href").map(str::trim))
        .filter(|href| !href.is_empty())
        .filter_map(|href| base_url.join(href).ok())
        .filter(|url| url.scheme() != "javascript" && seen.insert(url.clone()))
        .collect()
}

fn write_links(mut writer: impl Write, links: &[Url]) -> io::Result<()> {
    for link in links {
        writeln!(writer, "{link}")?;
    }
    writer.flush()
}

fn run(args: Args) -> Result<(), Box<dyn Error>> {
    let client = Client::builder().timeout(Duration::from_secs(30)).build()?;
    let response = client.get(args.url).send()?.error_for_status()?;
    let page_url = response.url().clone();
    let links = extract_links(&response.text()?, &page_url, args.post_only);

    match args.output {
        Some(path) => write_links(BufWriter::new(File::create(path)?), &links)?,
        None => write_links(io::stdout().lock(), &links)?,
    }
    eprintln!("Đã lấy {} liên kết duy nhất.", links.len());
    Ok(())
}

fn main() -> ExitCode {
    match run(Args::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Lỗi: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_links_and_preserves_magnets_in_document_order() {
        let html = r##"
            <base href="/files/">
            <a href="../">Trang chủ</a>
            <div class="entry-content">
                <a href="part-one">Part 1</a>
                <a href="/files/part-one">Mirror</a>
                <a href="magnet:?xt=urn:btih:example&amp;dn=test">Magnet</a>
                <map><area href="//example.org/part-two"></map>
                <a href="#notes">Notes</a>
                <a href="javascript:void(0)">Menu</a>
            </div>
        "##;
        let page = Url::parse("https://example.com/articles/post/").unwrap();
        let all_links = extract_links(html, &page, false);
        let urls: Vec<_> = all_links.iter().map(Url::as_str).collect();

        assert_eq!(
            urls,
            [
                "https://example.com/",
                "https://example.com/files/part-one",
                "magnet:?xt=urn:btih:example&dn=test",
                "https://example.org/part-two",
                "https://example.com/files/#notes",
            ]
        );
        assert_eq!(extract_links(html, &page, true), all_links[1..]);
    }
}
