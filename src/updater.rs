use std::error::Error;
use std::fs;
use std::io::{self, Read, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use base64::{Engine, engine::general_purpose::STANDARD};
use reqwest::{Url, blocking::Client, redirect::Policy};
use ring::digest::{Context, SHA256};
use serde_json::Value;
use tempfile::NamedTempFile;

const REPOSITORY: &str = "hungdinhxuan/Getlink";
const RELEASE_API: &str = "https://api.github.com/repos/hungdinhxuan/Getlink/releases/latest";
const MAX_ASSET_SIZE: u64 = 100 * 1024 * 1024;

struct Release {
    version: String,
    url: Url,
    bytes: u64,
    sha256: String,
}

pub struct Update {
    pub version: String,
    target: PathBuf,
    original_sha256: String,
    sha256: String,
    staged: NamedTempFile,
}

fn version(value: &str) -> Option<[u64; 3]> {
    let mut parts = value.split('.').map(|segment| {
        if segment.len() > 1 && segment.starts_with('0')
            || !segment.bytes().all(|byte| byte.is_ascii_digit())
        {
            return None;
        }
        segment.parse().ok()
    });
    let segments = [parts.next()??, parts.next()??, parts.next()??];
    (parts.next().is_none()).then_some(segments)
}

fn release_from_json(document: &Value, installed: &str) -> Result<Option<Release>, Box<dyn Error>> {
    if document["draft"].as_bool() != Some(false) || document["prerelease"].as_bool() != Some(false)
    {
        return Ok(None);
    }
    let tag = document["tag_name"]
        .as_str()
        .ok_or("Bản phát hành thiếu số phiên bản.")?;
    let Some(published) = tag.strip_prefix('v') else {
        return Ok(None);
    };
    let Some(new_version) = version(published) else {
        return Ok(None);
    };
    if new_version <= version(installed).ok_or("Phiên bản Getlink hiện tại không hợp lệ.")?
    {
        return Ok(None);
    }

    let file_name = format!("Getlink-{tag}-windows-x64.exe");
    let asset = document["assets"]
        .as_array()
        .and_then(|assets| {
            assets
                .iter()
                .find(|asset| asset["name"] == file_name && asset["state"] == "uploaded")
        })
        .ok_or("Bản mới chưa có tệp Windows x64.")?;
    let url = format!("https://github.com/{REPOSITORY}/releases/download/{tag}/{file_name}");
    if asset["browser_download_url"].as_str() != Some(&url) {
        return Err("Địa chỉ tải bản cập nhật không hợp lệ.".into());
    }
    let bytes = asset["size"]
        .as_u64()
        .filter(|size| (1..=MAX_ASSET_SIZE).contains(size))
        .ok_or("Dung lượng bản cập nhật không hợp lệ.")?;
    let sha256 = asset["digest"]
        .as_str()
        .and_then(|digest| digest.strip_prefix("sha256:"))
        .filter(|digest| digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .ok_or("Bản phát hành thiếu mã SHA-256 hợp lệ.")?;
    Ok(Some(Release {
        version: published.into(),
        url: Url::parse(&url)?,
        bytes,
        sha256: sha256.to_ascii_lowercase(),
    }))
}

fn copy_with_hash(mut reader: impl Read, mut output: impl Write) -> io::Result<(u64, String)> {
    let mut digest = Context::new(&SHA256);
    let mut buffer = [0u8; 64 * 1024];
    let mut bytes = 0;
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        let block = &buffer[..read];
        digest.update(block);
        output.write_all(block)?;
        bytes += read as u64;
    }
    Ok((
        bytes,
        digest
            .finish()
            .as_ref()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect(),
    ))
}

fn stage_update(
    release: Release,
    target: PathBuf,
    input: impl Read,
) -> Result<Update, Box<dyn Error>> {
    let directory = target.parent().ok_or("Không tìm thấy thư mục Getlink.")?;
    let original_sha256 = copy_with_hash(fs::File::open(&target)?, io::sink())?.1;
    let mut staged = tempfile::Builder::new()
        .prefix(".getlink-update-")
        .suffix(".tmp")
        .tempfile_in(directory)?;
    let (received, digest) = copy_with_hash(input.take(release.bytes + 1), &mut staged)?;
    if received != release.bytes || digest != release.sha256 {
        return Err("Dung lượng hoặc SHA-256 của bản cập nhật không khớp.".into());
    }
    staged.as_file().sync_all()?;
    Ok(Update {
        version: release.version,
        target,
        original_sha256,
        sha256: digest,
        staged,
    })
}

pub fn check() -> Result<Option<Update>, Box<dyn Error>> {
    check_for(env!("CARGO_PKG_VERSION"), std::env::current_exe()?)
}

fn check_for(installed: &str, target: PathBuf) -> Result<Option<Update>, Box<dyn Error>> {
    let client = Client::builder()
        .user_agent(concat!("Getlink/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(120))
        .redirect(Policy::custom(|attempt| {
            let url = attempt.url();
            if attempt.previous().len() >= 5
                || url.scheme() != "https"
                || !matches!(
                    url.host_str(),
                    Some(
                        "github.com"
                            | "api.github.com"
                            | "release-assets.githubusercontent.com"
                            | "objects.githubusercontent.com"
                    )
                )
            {
                attempt.error("Unexpected update redirect")
            } else {
                attempt.follow()
            }
        }))
        .build()?;
    let response = client
        .get(RELEASE_API)
        .header("Accept", "application/vnd.github+json")
        .send()?
        .error_for_status()?;
    let mut json = Vec::new();
    response.take(1_048_576).read_to_end(&mut json)?;
    let Some(release) = release_from_json(&serde_json::from_slice(&json)?, installed)? else {
        return Ok(None);
    };
    let input = client.get(release.url.clone()).send()?.error_for_status()?;
    stage_update(release, target, input).map(Some)
}

// The helper waits for Windows to release the running executable before replacing it.
const INSTALL: &str = r#"
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$stage = $env:GETLINK_UPDATE_STAGE
$target = $env:GETLINK_UPDATE_TARGET
try {
    $parent = Get-Process -Id ([int]$env:GETLINK_UPDATE_PID) -ErrorAction SilentlyContinue
    if ($parent -and !$parent.WaitForExit(60000)) { throw 'Getlink is still running' }
    if ((Get-FileHash -LiteralPath $stage -Algorithm SHA256).Hash -ne $env:GETLINK_UPDATE_SHA) { throw 'Update hash mismatch' }
    if ((Get-FileHash -LiteralPath $target -Algorithm SHA256).Hash -ne $env:GETLINK_UPDATE_ORIGINAL) { throw 'Getlink executable changed' }
    [IO.File]::Replace($stage, $target, [System.Management.Automation.Language.NullString]::Value)
    if ($env:GETLINK_UPDATE_RESTART -eq '1') { [Diagnostics.Process]::Start($target) | Out-Null }
} catch {
    exit 1
} finally {
    if ([IO.File]::Exists($stage)) { [IO.File]::Delete($stage) }
}
"#;

impl Update {
    pub fn install(self, restart: bool) -> Result<(), Box<dyn Error>> {
        self.launch_installer(std::process::id(), restart)
            .map(|_| ())
    }

    fn launch_installer(self, parent_pid: u32, restart: bool) -> Result<Child, Box<dyn Error>> {
        let windows = std::env::var_os("SystemRoot").ok_or("Không tìm thấy thư mục Windows.")?;
        let powershell =
            Path::new(&windows).join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
        let encoded = STANDARD.encode(
            INSTALL
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>(),
        );
        let stage = self.staged.into_temp_path().keep()?;
        let child = Command::new(powershell)
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-EncodedCommand",
                &encoded,
            ])
            .env("GETLINK_UPDATE_PID", parent_pid.to_string())
            .env("GETLINK_UPDATE_TARGET", self.target)
            .env("GETLINK_UPDATE_STAGE", &stage)
            .env("GETLINK_UPDATE_SHA", self.sha256)
            .env("GETLINK_UPDATE_ORIGINAL", self.original_sha256)
            .env("GETLINK_UPDATE_RESTART", if restart { "1" } else { "0" })
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
            .spawn();
        if child.is_err() {
            let _ = fs::remove_file(stage);
        }
        Ok(child?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release_json() -> Value {
        serde_json::json!({
            "draft": false, "prerelease": false, "tag_name": "v0.10.0",
            "assets": [{
                "name": "Getlink-v0.10.0-windows-x64.exe", "state": "uploaded", "size": 100,
                "browser_download_url": "https://github.com/hungdinhxuan/Getlink/releases/download/v0.10.0/Getlink-v0.10.0-windows-x64.exe",
                "digest": format!("sha256:{}", "a".repeat(64)),
            }],
        })
    }

    #[test]
    fn selects_newer_stable_release_for_its_exact_repository_and_platform() {
        let mut json = release_json();
        assert_eq!(
            release_from_json(&json, "0.9.1").unwrap().unwrap().version,
            "0.10.0"
        );
        assert!(release_from_json(&json, "0.10.0").unwrap().is_none());
        json["assets"][0]["browser_download_url"] = "https://example.com/Getlink.exe".into();
        assert!(release_from_json(&json, "0.9.1").is_err());
        json["prerelease"] = true.into();
        assert!(release_from_json(&json, "0.9.1").unwrap().is_none());
    }

    #[test]
    fn validates_download_and_replaces_the_binary_only_after_its_process_exits() {
        let folder = tempfile::tempdir().unwrap();
        let windows = std::env::var_os("SystemRoot").unwrap();
        let target = folder.path().join("Getlink thử.exe");
        fs::copy(Path::new(&windows).join(r"System32\cmd.exe"), &target).unwrap();
        let payload = b"replacement test content";
        let mut release = release_from_json(&release_json(), "0.9.1")
            .unwrap()
            .unwrap();
        release.bytes = payload.len() as u64;
        assert!(stage_update(release, target.clone(), &payload[..]).is_err());
        assert_eq!(fs::read_dir(folder.path()).unwrap().count(), 1);

        let mut release = release_from_json(&release_json(), "0.9.1")
            .unwrap()
            .unwrap();
        release.bytes = payload.len() as u64;
        release.sha256 = copy_with_hash(&payload[..], io::sink()).unwrap().1;
        let update = stage_update(release, target.clone(), &payload[..]).unwrap();
        let mut running = Command::new(&target)
            .arg("/D")
            .creation_flags(0x0800_0000)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut installer = update.launch_installer(running.id(), false).unwrap();
        assert_ne!(fs::read(&target).unwrap(), payload);
        running
            .stdin
            .take()
            .unwrap()
            .write_all(b"exit\r\n")
            .unwrap();
        assert!(running.wait().unwrap().success());
        assert!(installer.wait().unwrap().success());
        assert_eq!(fs::read(&target).unwrap(), payload);
        assert_eq!(fs::read_dir(folder.path()).unwrap().count(), 1);
    }

    #[test]
    #[ignore = "downloads the latest public release and installs it into a temporary folder"]
    fn public_release_downloads_and_installs() {
        let folder = tempfile::tempdir().unwrap();
        let target = folder.path().join("Getlink.exe");
        fs::write(&target, b"original test content").unwrap();
        let update = check_for("0.0.0", target.clone()).unwrap().unwrap();
        let sha256 = update.sha256.clone();
        let windows = std::env::var_os("SystemRoot").unwrap();
        let mut finished = Command::new(Path::new(&windows).join(r"System32\cmd.exe"))
            .arg("/D")
            .creation_flags(0x0800_0000)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let pid = finished.id();
        finished
            .stdin
            .take()
            .unwrap()
            .write_all(b"exit\r\n")
            .unwrap();
        assert!(finished.wait().unwrap().success());
        assert!(
            update
                .launch_installer(pid, false)
                .unwrap()
                .wait()
                .unwrap()
                .success()
        );
        assert_eq!(
            copy_with_hash(fs::File::open(&target).unwrap(), io::sink())
                .unwrap()
                .1,
            sha256
        );
    }
}
