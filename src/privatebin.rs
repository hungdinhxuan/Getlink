use std::error::Error;
use std::io::Read;
use std::num::NonZeroU32;

use aes_gcm::{
    AesGcm, Nonce,
    aead::{Aead, KeyInit, Payload},
    aes::Aes256,
    aes::cipher::consts::U16,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use flate2::read::DeflateDecoder;
use reqwest::{Url, blocking::Client};
use ring::pbkdf2;
use serde_json::Value;

pub fn read_paste(client: &Client, mut url: Url) -> Result<String, Box<dyn Error>> {
    // PrivateBin v2 keeps the public paste's decryption key in the URL fragment.
    let fragment = url
        .fragment()
        .ok_or("Thiếu khóa đọc danh sách PrivateBin")?;
    let key = bs58::decode(fragment).into_vec()?;
    if key.len() > 32 || key.is_empty() {
        return Err("Khóa PrivateBin không hợp lệ".into());
    }
    let mut secret = [0; 32];
    secret[32 - key.len()..].copy_from_slice(&key);
    url.set_fragment(None);
    let response = client
        .get(url)
        .header("X-Requested-With", "JSONHttpRequest")
        .send()?
        .error_for_status()?;
    let mut json = Vec::new();
    response.take(2_000_000).read_to_end(&mut json)?;
    let envelope: Value = serde_json::from_slice(&json)?;
    if envelope["status"].as_u64() != Some(0) || envelope["v"].as_u64() != Some(2) {
        return Err("Danh sách PrivateBin không còn khả dụng hoặc sai định dạng".into());
    }
    let adata = &envelope["adata"];
    let spec = &adata[0];
    let iterations = spec[2]
        .as_u64()
        .filter(|n| *n <= 1_000_000)
        .and_then(|n| NonZeroU32::new(n as u32))
        .ok_or("Tham số PrivateBin không hợp lệ")?;
    let iv = STANDARD.decode(spec[0].as_str().unwrap_or_default())?;
    if iv.len() != 16 || spec[3] != 256 || spec[4] != 128 || spec[5] != "aes" || spec[6] != "gcm" {
        return Err("Định dạng mã hóa PrivateBin chưa được hỗ trợ".into());
    }
    let salt = STANDARD.decode(spec[1].as_str().unwrap_or_default())?;
    let encrypted = STANDARD.decode(envelope["ct"].as_str().ok_or("Thiếu dữ liệu PrivateBin")?)?;
    let mut derived = [0; 32];
    pbkdf2::derive(
        pbkdf2::PBKDF2_HMAC_SHA256,
        iterations,
        &salt,
        &secret,
        &mut derived,
    );
    let cipher = AesGcm::<Aes256, U16>::new((&derived).into());
    let aad = serde_json::to_vec(adata)?;
    let bytes = cipher
        .decrypt(
            Nonce::<U16>::from_slice(&iv),
            Payload {
                msg: &encrypted,
                aad: &aad,
            },
        )
        .map_err(|_| "Không mở được danh sách PrivateBin bằng khóa trong URL")?;
    let decoded = match spec[7].as_str() {
        Some("none") => bytes,
        Some("zlib") => {
            let mut out = Vec::new();
            DeflateDecoder::new(bytes.as_slice())
                .take(4_000_000)
                .read_to_end(&mut out)?;
            out
        }
        _ => return Err("Kiểu nén PrivateBin chưa được hỗ trợ".into()),
    };
    let data: Value = serde_json::from_slice(&decoded)?;
    Ok(data["paste"]
        .as_str()
        .ok_or("Danh sách PrivateBin không có nội dung văn bản")?
        .to_owned())
}
