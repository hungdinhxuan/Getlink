use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use ring::digest::{SHA256, digest};
use serde::{Deserialize, Serialize};

use crate::{downloads::safe_name, mirrors::Part};

pub const PREFIX_BYTES: usize = 1024;

#[derive(Deserialize, Serialize)]
struct Receipt {
    name: String,
    #[serde(flatten)]
    stamp: FileStamp,
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
pub struct FileStamp {
    size: u64,
    modified: SystemTime,
}

impl FileStamp {
    fn read(path: &Path) -> io::Result<Self> {
        let metadata = fs::symlink_metadata(path)?;
        if !metadata.is_file() {
            return Err(conflict(path));
        }
        Ok(Self {
            size: metadata.len(),
            modified: metadata.modified()?,
        })
    }
}

pub enum Existing {
    Missing,
    Complete,
    Partial(FileStamp),
}

pub fn conflict(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!("Đã có tệp khác cùng tên: {}", path.display()),
    )
}

pub fn check_existing(target: &Path, total: u64, prefix: &[u8]) -> io::Result<Existing> {
    let stamp = match FileStamp::read(target) {
        Ok(stamp) => stamp,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Existing::Missing),
        Err(error) => return Err(error),
    };
    if stamp.size > total {
        return Err(conflict(target));
    }
    let length = stamp.size.min(prefix.len() as u64) as usize;
    let mut actual = vec![0; length];
    File::open(target)?.read_exact(&mut actual)?;
    if actual != prefix[..length] {
        return Err(conflict(target));
    }
    if stamp.size == total {
        Ok(Existing::Complete)
    } else {
        Ok(Existing::Partial(stamp))
    }
}

pub fn install(staged: tempfile::TempPath, target: &Path, existing: Existing) -> io::Result<bool> {
    let backup = match existing {
        Existing::Missing => None,
        Existing::Complete => return Ok(false),
        Existing::Partial(stamp) => {
            if FileStamp::read(target)? != stamp {
                return Err(conflict(target));
            }
            let folder = target.parent().expect("download target has a folder");
            let directory = tempfile::Builder::new()
                .prefix(".getlink-incomplete-")
                .tempdir_in(folder)?;
            let backup = directory.path().join(target.file_name().unwrap());
            fs::rename(target, &backup)?;
            let _ = directory.keep();
            if !FileStamp::read(&backup).is_ok_and(|moved| moved == stamp) {
                restore_backup(&backup, target);
                return Err(conflict(target));
            }
            Some(backup)
        }
    };
    if let Err(error) = staged.persist_noclobber(target) {
        if let Some(backup) = backup {
            restore_backup(&backup, target);
        }
        return Err(error.error);
    }
    Ok(true)
}

fn restore_backup(backup: &Path, target: &Path) {
    if fs::hard_link(backup, target).is_ok() {
        let _ = fs::remove_file(backup);
        let _ = fs::remove_dir(backup.parent().unwrap());
    }
}

fn receipt_path(folder: &Path, part: &Part) -> PathBuf {
    let key = format!("{}\n{}", part.url, part.name.as_deref().unwrap_or_default());
    let key: String = digest(&SHA256, key.as_bytes())
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    folder.join(".getlink-resume").join(format!("{key}.json"))
}

pub fn is_complete(folder: &Path, part: &Part) -> bool {
    let Some(receipt) = File::open(receipt_path(folder, part))
        .ok()
        .and_then(|file| serde_json::from_reader::<_, Receipt>(file).ok())
    else {
        return false;
    };
    if safe_name(&receipt.name).is_err()
        || part.name.as_ref().is_some_and(|name| *name != receipt.name)
    {
        return false;
    }
    FileStamp::read(&folder.join(&receipt.name)).is_ok_and(|stamp| stamp == receipt.stamp)
}

pub fn record(folder: &Path, part: &Part, name: &str) -> io::Result<()> {
    let stamp = FileStamp::read(&folder.join(name))?;
    let path = receipt_path(folder, part);
    fs::create_dir_all(path.parent().expect("receipt has a directory"))?;
    write_json(
        &path,
        &Receipt {
            name: name.to_owned(),
            stamp,
        },
    )
}

pub fn write_json(path: &Path, value: &impl Serialize) -> io::Result<()> {
    let mut file =
        tempfile::NamedTempFile::new_in(path.parent().unwrap_or_else(|| Path::new(".")))?;
    serde_json::to_writer(&mut file, value)?;
    file.as_file().sync_all()?;
    file.persist(path).map_err(|error| error.error)?;
    Ok(())
}
