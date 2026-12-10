use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use ring::digest::{SHA256, digest};
use serde::{Deserialize, Serialize};

use crate::{downloads::safe_name, mirrors::Part};

#[derive(Deserialize, Serialize)]
struct Receipt {
    name: String,
    size: u64,
    modified: SystemTime,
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
    fs::metadata(folder.join(&receipt.name)).is_ok_and(|file| {
        file.is_file()
            && file.len() == receipt.size
            && file.modified().ok() == Some(receipt.modified)
    })
}

pub fn record(folder: &Path, part: &Part, name: &str) -> io::Result<()> {
    let file = fs::metadata(folder.join(name))?;
    let path = receipt_path(folder, part);
    fs::create_dir_all(path.parent().expect("receipt has a directory"))?;
    write_json(
        &path,
        &Receipt {
            name: name.to_owned(),
            size: file.len(),
            modified: file.modified()?,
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
