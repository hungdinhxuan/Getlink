use std::error::Error;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use reqwest::{
    Url,
    blocking::{Client, Response},
    header::{CONTENT_DISPOSITION, CONTENT_TYPE, REFERER},
};
use scraper::{Html, Selector};

use crate::mirrors::{self, Part};

#[derive(Clone, Debug, Default)]
pub struct Progress {
    pub current: usize,
    pub count: usize,
    pub name: String,
    pub bytes: u64,
    pub total: Option<u64>,
    pub bytes_per_second: f64,
    pub status: Option<&'static str>,
}

#[derive(Default)]
pub struct Summary {
    pub completed: usize,
    pub existing: usize,
    pub unavailable: usize,
    pub first_error: Option<String>,
    pub cancelled: bool,
}

pub fn client() -> Result<Client, reqwest::Error> {
    Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(30))
        .cookie_store(true)
        .build()
}

pub fn download_mirror(
    host: &str,
    parts: &[Part],
    folder: &Path,
    cancel: &AtomicBool,
    report: impl FnMut(&Progress),
) -> Result<Summary, Box<dyn Error>> {
    if host.eq_ignore_ascii_case("FuckingFast") {
        #[cfg(target_os = "windows")]
        return crate::browser::download_all(parts, folder, cancel, report);
    }
    Ok(download_all(&client()?, parts, folder, cancel, report))
}

fn checked(response: Response, step: &str) -> Result<Option<Response>, Box<dyn Error>> {
    match response.status().as_u16() {
        404 | 410 => Ok(None),
        403 if response.headers().contains_key("cf-mitigated") => Err(format!(
            "{} yêu cầu xác minh Cloudflare khi {step} (HTTP 403).",
            response.url().host_str().unwrap_or("Máy chủ"),
        )
        .into()),
        403 => Err("Máy chủ từ chối yêu cầu tải (HTTP 403).".into()),
        429 => Err("Máy chủ giới hạn lượt tải (HTTP 429). Hãy thử lại sau.".into()),
        _ => Ok(Some(response.error_for_status()?)),
    }
}

enum DownloadAction {
    Get(Url),
    Post(Url, Vec<(String, String)>),
    Htmx(Url),
}

fn download_action(html: &str, page: &Url) -> Result<DownloadAction, Box<dyn Error>> {
    let doc = Html::parse_document(html);
    let challenge = Selector::parse(".g-recaptcha, .h-captcha, .cf-turnstile, #challenge-form, input[name=cf-turnstile-response]").unwrap();
    if doc.select(&challenge).next().is_some() {
        return Err("Máy chủ yêu cầu xác minh trong trình duyệt.".into());
    }
    let links = Selector::parse("a[download][href], a#downloadbtn[href], a#downloadButton[href], a#download-button[href], a#download_link[href], a#direct_link[href]").unwrap();
    if let Some(url) = doc
        .select(&links)
        .filter_map(|a| page.join(a.attr("href")?).ok())
        .find(|url| mirrors::is_http(url) && url != page)
    {
        return Ok(DownloadAction::Get(url));
    }

    if page.host_str() == Some("fuckingfast.co") {
        let buttons = Selector::parse("button[hx-post]:not([disabled]), a[hx-post]").unwrap();
        if let Some(target) = doc
            .select(&buttons)
            .filter(|button| {
                button
                    .text()
                    .collect::<String>()
                    .to_ascii_lowercase()
                    .contains("download")
            })
            .filter_map(|button| page.join(button.attr("hx-post")?).ok())
            .find(|url| url.origin() == page.origin())
        {
            return Ok(DownloadAction::Htmx(target));
        }
    }

    // XFileSharing mirrors publish a normal download form on the file page.
    let forms = Selector::parse("form[method=post i]:has(input[name=op])").unwrap();
    let inputs = Selector::parse("input[type=hidden][name]").unwrap();
    let submit =
        Selector::parse("button[type=submit]:not([disabled]), input[type=submit]:not([disabled])")
            .unwrap();
    for form in doc.select(&forms) {
        if form.select(&submit).next().is_none() {
            continue;
        }
        let fields: Vec<_> = form
            .select(&inputs)
            .filter_map(|input| {
                Some((
                    input.attr("name")?.to_owned(),
                    input.attr("value").unwrap_or_default().to_owned(),
                ))
            })
            .collect();
        if !fields
            .iter()
            .any(|(k, v)| k == "op" && matches!(v.as_str(), "download1" | "download2"))
        {
            continue;
        }
        let target = page.join(form.attr("action").unwrap_or(""))?;
        if target.origin() == page.origin() {
            return Ok(DownloadAction::Post(target, fields));
        }
    }
    if page.host_str() == Some("datanodes.to") {
        let browser_required = Selector::parse("#downloadForm #method_free[disabled]").unwrap();
        if doc.select(&browser_required).next().is_some() {
            return Err("DataNodes cần JavaScript trong trình duyệt để mở nút Continue cho lượt tải miễn phí.".into());
        }
    }
    Err("Máy chủ trả về trang HTML mà app không tìm thấy nút tải tương thích.".into())
}

fn open_part(client: &Client, part: &Part) -> Result<Option<Response>, Box<dyn Error>> {
    let mut response = client.get(part.url.clone()).send()?;
    let mut step = "mở link part";
    for _ in 0..4 {
        let Some(valid) = checked(response, step)? else {
            return Ok(None);
        };
        response = valid;
        if response.status().as_u16() == 206 {
            return Err("Máy chủ chỉ trả về một phần tệp dù app yêu cầu toàn bộ.".into());
        }
        if let Some(url) = response
            .headers()
            .get("hx-redirect")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| response.url().join(value).ok())
            .filter(mirrors::is_http)
        {
            step = "mở link tải tệp";
            response = client.get(url).send()?;
            continue;
        }
        let html = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|mime| {
                mime.starts_with("text/html") || mime.starts_with("application/xhtml+xml")
            });
        if !html {
            return Ok(Some(response));
        }
        let page = response.url().clone();
        let mut body = String::new();
        response.take(2_000_000).read_to_string(&mut body)?;
        let action = download_action(&body, &page)?;
        let (request, next_step) = match action {
            DownloadAction::Get(url) => (client.get(url), "mở link tải tệp"),
            DownloadAction::Post(url, fields) => {
                (client.post(url).form(&fields), "gửi yêu cầu tải")
            }
            DownloadAction::Htmx(url) => (
                client.post(url).header("HX-Request", "true"),
                "gửi yêu cầu tải",
            ),
        };
        step = next_step;
        response = request.header(REFERER, page.as_str()).send()?;
    }
    Err("Máy chủ chuyển qua quá nhiều trang trung gian.".into())
}

fn response_name(response: &Response) -> Option<String> {
    let header = response
        .headers()
        .get(CONTENT_DISPOSITION)
        .and_then(|value| value.to_str().ok());
    header
        .into_iter()
        .flat_map(|value| value.split(';').skip(1))
        .filter_map(|piece| piece.trim().split_once('='))
        .find_map(|(key, value)| {
            if key.eq_ignore_ascii_case("filename*") {
                mirrors::archive_name(value.split_once("''")?.1)
            } else if key.eq_ignore_ascii_case("filename") {
                mirrors::archive_name(value.trim_matches('"'))
            } else {
                None
            }
        })
        .or_else(|| {
            response
                .url()
                .path_segments()?
                .next_back()
                .and_then(mirrors::archive_name)
        })
}

pub(crate) fn safe_name(name: &str) -> Result<&str, Box<dyn Error>> {
    let stem = name.split('.').next().unwrap_or_default().trim_end();
    let reserved = stem.eq_ignore_ascii_case("CON")
        || stem.eq_ignore_ascii_case("PRN")
        || stem.eq_ignore_ascii_case("AUX")
        || stem.eq_ignore_ascii_case("NUL")
        || ["COM", "LPT"].iter().any(|prefix| {
            let upper = stem.to_ascii_uppercase();
            upper.strip_prefix(prefix).is_some_and(|suffix| {
                matches!(
                    suffix,
                    "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
            })
        });
    if name.is_empty()
        || name.starts_with('.')
        || name.ends_with(['.', ' '])
        || reserved
        || name
            .chars()
            .any(|ch| ch.is_control() || "/\\:<>\"|?*".contains(ch))
    {
        return Err("Tên tệp từ máy chủ không thể lưu an toàn.".into());
    }
    Ok(name)
}

fn read_prefix(reader: &mut impl Read, buffer: &mut [u8]) -> io::Result<usize> {
    let mut offset = 0;
    while offset < buffer.len() {
        let len = reader.read(&mut buffer[offset..])?;
        if len == 0 {
            break;
        }
        offset += len;
    }
    Ok(offset)
}

fn copy_part(
    mut response: Response,
    folder: &Path,
    part: &Part,
    progress: &mut Progress,
    cancel: &AtomicBool,
    report: &mut impl FnMut(&Progress),
) -> Result<bool, Box<dyn Error>> {
    let name = part
        .name
        .clone()
        .or_else(|| response_name(&response))
        .ok_or("Thiếu tên tệp nén từ máy chủ.")?;
    let target = folder.join(safe_name(&name)?);
    progress.name = name;
    progress.total = response.content_length();
    report(progress);

    let mut buffer = vec![0; 128 * 1024];
    let prefix_len = read_prefix(&mut response, &mut buffer[..1024])?;
    let prefix = &buffer[..prefix_len];
    let sniff = String::from_utf8_lossy(prefix)
        .trim_start()
        .to_ascii_lowercase();
    if prefix_len == 0 || sniff.starts_with('<') || sniff.starts_with("{\"") {
        return Err("Máy chủ trả về nội dung lỗi thay cho tệp nén.".into());
    }
    if let Some(total) = progress.total
        && target.is_file()
    {
        let mut existing = File::open(&target)?;
        let mut existing_prefix = vec![0; prefix_len];
        if existing.metadata()?.len() == total
            && read_prefix(&mut existing, &mut existing_prefix)? == prefix_len
            && existing_prefix == prefix
        {
            return Ok(false);
        }
        return Err(format!("Đã có tệp khác cùng tên: {}", target.display()).into());
    }
    let mut temp = tempfile::Builder::new()
        .prefix(".getlink-")
        .suffix(".part")
        .tempfile_in(folder)?;
    temp.write_all(prefix)?;
    progress.bytes = prefix_len as u64;
    let mut sample_at = Instant::now();
    let mut sample_bytes = 0;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err("Đã dừng tải.".into());
        }
        let len = response.read(&mut buffer)?;
        if len == 0 {
            break;
        }
        temp.write_all(&buffer[..len])?;
        progress.bytes += len as u64;
        if sample_at.elapsed() >= Duration::from_millis(400) {
            progress.bytes_per_second =
                (progress.bytes - sample_bytes) as f64 / sample_at.elapsed().as_secs_f64();
            report(progress);
            sample_at = Instant::now();
            sample_bytes = progress.bytes;
        }
    }
    if progress.total.is_some_and(|total| total != progress.bytes) {
        return Err("Tệp tải về chưa đủ dung lượng máy chủ thông báo.".into());
    }
    temp.as_file().sync_all()?;
    temp.persist_noclobber(target)
        .map_err(|error| error.error)?;
    report(progress);
    Ok(true)
}

pub fn download_all(
    client: &Client,
    parts: &[Part],
    folder: &Path,
    cancel: &AtomicBool,
    mut report: impl FnMut(&Progress),
) -> Summary {
    let mut summary = Summary::default();
    for (index, part) in parts.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            summary.cancelled = true;
            break;
        }
        let mut progress = Progress {
            current: index + 1,
            count: parts.len(),
            name: part.name.clone().unwrap_or_default(),
            ..Progress::default()
        };
        report(&progress);
        let result = open_part(client, part).and_then(|response| {
            let Some(response) = response else {
                return Ok(None);
            };
            copy_part(response, folder, part, &mut progress, cancel, &mut report).map(Some)
        });
        match result {
            Ok(Some(true)) => summary.completed += 1,
            Ok(Some(false)) => summary.existing += 1,
            Ok(None) => summary.unavailable += 1,
            Err(error) => {
                summary.cancelled = cancel.load(Ordering::Relaxed);
                if !summary.cancelled {
                    summary.first_error = Some(format!(
                        "Tệp {}/{}: {error}",
                        progress.current, progress.count
                    ));
                }
                break;
            }
        }
    }
    summary
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;

    use super::*;

    #[test]
    #[ignore = "downloads every file from the configured live mirror"]
    fn download_live_mirror() {
        let url = Url::parse(&std::env::var("GETLINK_LIVE_URL").unwrap()).unwrap();
        let host = std::env::var("GETLINK_LIVE_HOST").unwrap_or_else(|_| "DataNodes".into());
        let destination = std::env::var_os("GETLINK_LIVE_DESTINATION").unwrap();
        let folder = Path::new(&destination);
        let client = client().unwrap();
        let groups = mirrors::load_article(&client, url).unwrap().mirrors;
        let group = groups
            .iter()
            .find(|group| group.host.eq_ignore_ascii_case(&host))
            .unwrap();
        println!(
            "{}: {} file(s) → {}",
            group.label,
            group.parts.len(),
            folder.display()
        );
        let parts = std::env::var("GETLINK_LIVE_PARTS").map_or_else(
            |_| group.parts.clone(),
            |indices| {
                indices
                    .split(',')
                    .map(|index| {
                        group.parts[index.parse::<usize>().unwrap().checked_sub(1).unwrap()].clone()
                    })
                    .collect()
            },
        );
        let verify_next = std::env::var_os("GETLINK_LIVE_VERIFY_NEXT").is_some();
        let cancel = AtomicBool::new(false);
        let mut current = 0;
        let mut status = None;
        let result = download_mirror(&group.host, &parts, folder, &cancel, |progress| {
            if progress.current != current {
                current = progress.current;
                println!("{}/{} {}", progress.current, progress.count, progress.name);
            }
            if progress.status != status {
                status = progress.status;
                if let Some(status) = status {
                    println!("{status}");
                }
            }
            if verify_next && progress.current == 2 && progress.bytes > 0 {
                println!("Second part receiving bytes: {}", progress.bytes);
                cancel.store(true, Ordering::Relaxed);
            }
        })
        .unwrap();
        assert_eq!(result.first_error, None);
        assert_eq!(result.unavailable, 0);
        if verify_next {
            assert_eq!(result.completed + result.existing, 1);
            assert!(result.cancelled);
            return;
        }
        assert_eq!(result.completed + result.existing, parts.len());
    }

    #[test]
    fn downloads_multiple_parts_via_public_link_and_skips_missing_parts() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = Url::parse(&format!("http://{}/", server.local_addr().unwrap())).unwrap();
        let worker = std::thread::spawn(move || {
            for socket in server.incoming().take(4) {
                let mut socket = socket.unwrap();
                let mut request = String::new();
                BufReader::new(&socket).read_line(&mut request).unwrap();
                let (status, mime, body): (_, _, &[u8]) =
                    match request.split_whitespace().nth(1).unwrap() {
                        "/landing" => (
                            "200 OK",
                            "text/html",
                            br#"<a download href="/one">Download</a>"#,
                        ),
                        "/one" => ("200 OK", "application/octet-stream", b"Rar!\x1a\x07\x00one"),
                        "/two" => ("200 OK", "application/octet-stream", b"Rar!\x1a\x07\x00two"),
                        "/missing" => ("404 Not Found", "text/html", b"Not found"),
                        path => panic!("unexpected path {path}"),
                    };
                write!(socket, "HTTP/1.1 {status}\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).unwrap();
                socket.write_all(body).unwrap();
            }
        });
        let folder = tempfile::tempdir().unwrap();
        let parts = ["landing", "missing", "two"].map(|path| Part {
            url: base.join(path).unwrap(),
            name: Some(format!("{path}.rar")),
        });
        let mut progress = Vec::new();
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let summary = download_all(
            &client,
            &parts,
            folder.path(),
            &AtomicBool::new(false),
            |p| {
                progress.push((p.current, p.bytes));
            },
        );
        assert_eq!(summary.first_error, None);
        assert_eq!(summary.completed, 2);
        assert_eq!(summary.unavailable, 1);
        assert!(progress.contains(&(2, 0)));
        assert!(progress.contains(&(3, 10)));
        assert_eq!(
            fs::read(folder.path().join("landing.rar")).unwrap(),
            b"Rar!\x1a\x07\x00one"
        );
        assert_eq!(
            fs::read(folder.path().join("two.rar")).unwrap(),
            b"Rar!\x1a\x07\x00two"
        );
        assert_eq!(fs::read_dir(folder.path()).unwrap().count(), 2);
        worker.join().unwrap();
    }
}
