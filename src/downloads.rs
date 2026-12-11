use std::error::Error;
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

use crate::{
    mirrors::{self, Part},
    resume,
};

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
    pub total: usize,
    pub next: Option<usize>,
    pub first_error: Option<String>,
    pub cancelled: bool,
}

pub struct Plan<'a> {
    pub count: usize,
    pub pending: Vec<(usize, &'a Part)>,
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
) -> Summary {
    let mut summary = Summary {
        total: parts.len(),
        next: (!parts.is_empty()).then_some(1),
        ..Default::default()
    };
    let result = (|| -> Result<(), Box<dyn Error>> {
        std::fs::create_dir_all(folder)?;
        let pending: Vec<_> = parts
            .iter()
            .enumerate()
            .filter(|(_, part)| !resume::is_complete(folder, part))
            .map(|(index, part)| (index + 1, part))
            .collect();
        summary.existing = parts.len() - pending.len();
        summary.next = pending.first().map(|&(number, _)| number);
        if pending.is_empty() {
            return Ok(());
        }
        if cancel.load(Ordering::Relaxed) {
            summary.cancelled = true;
            return Ok(());
        }
        let plan = Plan {
            count: parts.len(),
            pending,
        };
        #[cfg(target_os = "windows")]
        if host.eq_ignore_ascii_case("FuckingFast") {
            return crate::browser::download_all(plan, folder, cancel, &mut summary, report);
        }
        let _ = host;
        download_all(&client()?, plan, folder, cancel, &mut summary, report)
    })();
    if let Err(error) = result {
        summary.cancelled = cancel.load(Ordering::Relaxed);
        if !summary.cancelled {
            summary.first_error = Some(error.to_string());
        }
    }
    summary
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
    response
        .headers()
        .get(CONTENT_DISPOSITION)
        .and_then(|value| value.to_str().ok())
        .and_then(content_disposition_name)
        .or_else(|| {
            response
                .url()
                .path_segments()?
                .next_back()
                .and_then(mirrors::archive_name)
        })
}

pub(crate) fn content_disposition_name(header: &str) -> Option<String> {
    header
        .split(';')
        .skip(1)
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

pub(crate) fn read_prefix(reader: &mut impl Read, buffer: &mut [u8]) -> io::Result<usize> {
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

    let mut prefix = [0; resume::PREFIX_BYTES];
    let prefix_len = read_prefix(&mut response, &mut prefix)?;
    let prefix = &prefix[..prefix_len];
    let sniff = String::from_utf8_lossy(prefix)
        .trim_start()
        .to_ascii_lowercase();
    if prefix_len == 0 || sniff.starts_with('<') || sniff.starts_with("{\"") {
        return Err("Máy chủ trả về nội dung lỗi thay cho tệp nén.".into());
    }
    let existing = progress
        .total
        .map(|total| resume::check_existing(&target, total, prefix))
        .transpose()?;
    if matches!(existing, Some(resume::Existing::Complete)) {
        let _ = resume::record(folder, part, &progress.name);
        return Ok(false);
    }
    let mut temp = tempfile::Builder::new()
        .prefix(".getlink-")
        .suffix(".part")
        .tempfile_in(folder)?;
    temp.write_all(prefix)?;
    progress.bytes = prefix_len as u64;
    let mut buffer = vec![0; 128 * 1024];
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
    let existing = match existing {
        Some(existing) => existing,
        None => resume::check_existing(&target, progress.bytes, prefix)?,
    };
    temp.as_file().sync_all()?;
    let installed = resume::install(temp.into_temp_path(), &target, existing)?;
    let _ = resume::record(folder, part, &progress.name);
    report(progress);
    Ok(installed)
}

fn download_all(
    client: &Client,
    plan: Plan<'_>,
    folder: &Path,
    cancel: &AtomicBool,
    summary: &mut Summary,
    mut report: impl FnMut(&Progress),
) -> Result<(), Box<dyn Error>> {
    for (number, part) in plan.pending {
        summary.next = Some(number);
        if cancel.load(Ordering::Relaxed) {
            summary.cancelled = true;
            return Ok(());
        }
        let mut progress = Progress {
            current: number,
            count: plan.count,
            name: part.name.clone().unwrap_or_default(),
            ..Progress::default()
        };
        report(&progress);
        let response =
            open_part(client, part)?.ok_or("Máy chủ báo không tìm thấy tệp (HTTP 404/410).")?;
        if copy_part(response, folder, part, &mut progress, cancel, &mut report)? {
            summary.completed += 1;
        } else {
            summary.existing += 1;
        }
    }
    summary.next = None;
    Ok(())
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
        });
        assert_eq!(result.first_error, None);
        if verify_next {
            assert_eq!(result.completed + result.existing, 1);
            assert!(result.cancelled);
            return;
        }
        assert_eq!(result.completed + result.existing, parts.len());
    }

    #[test]
    fn retries_from_missing_part_without_reopening_completed_links() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = Url::parse(&format!("http://{}/", server.local_addr().unwrap())).unwrap();
        let worker = std::thread::spawn(move || {
            let mut first_missing = true;
            for expected in ["/landing", "/one", "/missing", "/missing", "/two"] {
                let (mut socket, _) = server.accept().unwrap();
                let mut request = String::new();
                BufReader::new(&socket).read_line(&mut request).unwrap();
                assert_eq!(request.split_whitespace().nth(1), Some(expected));
                let (status, mime, body): (_, _, &[u8]) =
                    match request.split_whitespace().nth(1).unwrap() {
                        "/landing" => (
                            "200 OK",
                            "text/html",
                            br#"<a download href="/one">Download</a>"#,
                        ),
                        "/one" => ("200 OK", "application/octet-stream", b"Rar!\x1a\x07\x00one"),
                        "/two" => ("200 OK", "application/octet-stream", b"Rar!\x1a\x07\x00two"),
                        "/missing" if std::mem::replace(&mut first_missing, false) => {
                            ("404 Not Found", "text/html", b"Not found")
                        }
                        "/missing" => (
                            "200 OK",
                            "application/octet-stream",
                            b"Rar!\x1a\x07\x00found",
                        ),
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
        let summary = download_mirror(
            "DataNodes",
            &parts,
            folder.path(),
            &AtomicBool::new(false),
            |p| {
                progress.push((p.current, p.bytes));
            },
        );
        assert!(summary.first_error.unwrap().contains("HTTP 404/410"));
        assert_eq!(summary.completed, 1);
        assert_eq!(summary.next, Some(2));
        assert!(progress.contains(&(2, 0)));
        assert!(!folder.path().join("two.rar").exists());
        progress.clear();
        let summary = download_mirror(
            "DataNodes",
            &parts,
            folder.path(),
            &AtomicBool::new(false),
            |p| {
                progress.push((p.current, p.bytes));
            },
        );
        assert_eq!(summary.first_error, None);
        assert_eq!(summary.completed, 2);
        assert_eq!(summary.existing, 1);
        assert_eq!(summary.next, None);
        assert_eq!(progress.first(), Some(&(2, 0)));
        assert!(progress.contains(&(3, 10)));
        assert_eq!(
            fs::read(folder.path().join("landing.rar")).unwrap(),
            b"Rar!\x1a\x07\x00one"
        );
        assert_eq!(
            fs::read(folder.path().join("two.rar")).unwrap(),
            b"Rar!\x1a\x07\x00two"
        );
        assert!(folder.path().join("missing.rar").is_file());
        worker.join().unwrap();
    }

    #[test]
    fn resumes_interrupted_part_45_then_continues_at_46_after_pause() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = Url::parse(&format!("http://{}/", server.local_addr().unwrap())).unwrap();
        let payload = |number: usize| {
            let mut archive = vec![number as u8; 2048];
            archive[..7].copy_from_slice(b"Rar!\x1a\x07\x00");
            archive
        };
        let worker = std::thread::spawn(move || {
            for (number, interrupted) in (1..=45)
                .map(|number| (number, number == 45))
                .chain((45..=76).map(|number| (number, false)))
            {
                let (mut socket, _) = server.accept().unwrap();
                let mut request = String::new();
                BufReader::new(&socket).read_line(&mut request).unwrap();
                assert_eq!(
                    request.split_whitespace().nth(1).unwrap(),
                    format!("/{number}")
                );
                let size = 2048;
                write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {size}\r\nConnection: close\r\n\r\n").unwrap();
                let sent = if interrupted { 1024 } else { size };
                socket.write_all(&payload(number)[..sent]).unwrap();
            }
        });
        let folder = tempfile::tempdir().unwrap();
        let parts: Vec<_> = (1..=76)
            .map(|number| Part {
                url: base.join(&number.to_string()).unwrap(),
                name: Some(format!("game.part{number:02}.rar")),
            })
            .collect();
        let cancel = AtomicBool::new(false);
        let summary = download_mirror("DataNodes", &parts, folder.path(), &cancel, |_| {});
        assert!(summary.first_error.is_some());
        assert_eq!(summary.completed, 44);
        assert_eq!(summary.next, Some(45));
        assert!(!folder.path().join("game.part45.rar").exists());
        assert!(fs::read_dir(folder.path()).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".part")
        }));

        let summary = download_mirror("DataNodes", &parts, folder.path(), &cancel, |progress| {
            assert_eq!((progress.current, progress.count), (45, 76));
            if progress.bytes == 2048 {
                cancel.store(true, Ordering::Relaxed);
            }
        });
        assert!(summary.cancelled);
        assert_eq!(summary.completed + summary.existing, 45);
        assert_eq!(summary.next, Some(46));

        let mut first = None;
        let summary = download_mirror(
            "DataNodes",
            &parts,
            folder.path(),
            &AtomicBool::new(false),
            |progress| {
                first.get_or_insert((progress.current, progress.count));
            },
        );
        assert_eq!(first, Some((46, 76)));
        assert_eq!(summary.first_error, None);
        assert_eq!(summary.completed + summary.existing, 76);
        assert_eq!(summary.next, None);
        for (index, part) in parts.iter().enumerate() {
            let target = folder.path().join(part.name.as_ref().unwrap());
            assert_eq!(fs::read(target).unwrap(), payload(index + 1));
        }
        worker.join().unwrap();
    }

    #[test]
    fn skips_legacy_complete_files_and_recovers_only_matching_partial_files() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = Url::parse(&format!("http://{}/", server.local_addr().unwrap())).unwrap();
        let payload = [42; 2048];
        let worker = std::thread::spawn(move || {
            for (expected, sent) in [("/1", 2048), ("/2", 1024), ("/2", 2048), ("/3", 2048)] {
                let (mut socket, _) = server.accept().unwrap();
                let mut request = String::new();
                BufReader::new(&socket).read_line(&mut request).unwrap();
                assert_eq!(request.split_whitespace().nth(1), Some(expected));
                socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: 2048\r\nConnection: close\r\n\r\n").unwrap();
                let _ = socket.write_all(&payload[..sent]);
            }
        });
        let folder = tempfile::tempdir().unwrap();
        let parts: Vec<_> = (1..=3)
            .map(|number| Part {
                url: base.join(&number.to_string()).unwrap(),
                name: Some(format!("game.part{number}.rar")),
            })
            .collect();
        let complete = folder.path().join("game.part1.rar");
        let partial = folder.path().join("game.part2.rar");
        let conflicting = folder.path().join("game.part3.rar");
        fs::write(&complete, payload).unwrap();
        fs::write(&partial, &payload[..100]).unwrap();
        fs::write(&conflicting, b"different content").unwrap();

        let cancel = AtomicBool::new(false);
        let first = download_mirror("DataNodes", &parts, folder.path(), &cancel, |_| {});
        assert_eq!(first.existing, 1);
        assert_eq!(first.next, Some(2));
        assert!(first.first_error.is_some());
        assert_eq!(fs::read(&partial).unwrap(), &payload[..100]);

        let retry = download_mirror("DataNodes", &parts, folder.path(), &cancel, |_| {});
        assert_eq!(retry.existing, 1);
        assert_eq!(retry.completed, 1);
        assert_eq!(retry.next, Some(3));
        assert!(retry.first_error.unwrap().contains("tệp khác cùng tên"));
        assert_eq!(fs::read(&complete).unwrap(), payload);
        assert_eq!(fs::read(&partial).unwrap(), payload);
        assert_eq!(fs::read(conflicting).unwrap(), b"different content");
        let backup = fs::read_dir(folder.path())
            .unwrap()
            .map(Result::unwrap)
            .find(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".getlink-incomplete-")
            })
            .unwrap();
        assert_eq!(
            fs::read(backup.path().join(partial.file_name().unwrap())).unwrap(),
            &payload[..100]
        );
        worker.join().unwrap();
    }
}
