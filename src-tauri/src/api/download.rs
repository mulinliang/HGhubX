//! Video download for direct files and HLS playlists.
//!
//! Only the URL resolved by the active playback call is accepted; every request
//! goes through the shared network client, so address policy, DNS pinning,
//! redirect checks and proxy handling stay identical to playback.

use crate::net::base;
use aes::cipher::{BlockDecrypt, KeyInit};
use aes::Aes128;
use once_cell::sync::Lazy;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::Manager;
use url::Url;

const MAX_MANIFEST_BYTES: usize = 4 * 1024 * 1024;
const MAX_VIDEO_BYTES: u64 = 8 * 1024 * 1024 * 1024;
const CHUNK_TIMEOUT: Duration = Duration::from_secs(20);

static TASKS: Lazy<Mutex<HashMap<String, Arc<AtomicBool>>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

struct Task {
    id: String,
    cancel: Arc<AtomicBool>,
}

impl Drop for Task {
    fn drop(&mut self) {
        if let Ok(mut tasks) = TASKS.lock() {
            tasks.remove(&self.id);
        }
    }
}

impl Task {
    fn check(&self) -> Result<(), String> {
        if self.cancel.load(Ordering::Relaxed) {
            Err("下载已取消".into())
        } else {
            Ok(())
        }
    }
}

fn register(id: &str) -> Result<Task, String> {
    let mut tasks = TASKS.lock().map_err(|_| "下载状态不可用".to_string())?;
    if tasks.contains_key(id) {
        return Err("该下载任务已在运行".into());
    }
    let cancel = Arc::new(AtomicBool::new(false));
    tasks.insert(id.to_string(), cancel.clone());
    Ok(Task { id: id.to_string(), cancel })
}

#[tauri::command]
pub async fn api_download_video(
    app: tauri::AppHandle,
    id: String,
    url: String,
    title: String,
    on_progress: tauri::ipc::Channel<Value>,
) -> Result<Value, String> {
    download(&app, &id, &url, &title, &on_progress).await
}

#[tauri::command]
pub fn api_download_cancel(id: String) -> bool {
    if let Ok(tasks) = TASKS.lock() {
        if let Some(flag) = tasks.get(&id) {
            flag.store(true, Ordering::Relaxed);
            return true;
        }
    }
    false
}

async fn download(
    app: &tauri::AppHandle,
    id: &str,
    url: &str,
    title: &str,
    channel: &tauri::ipc::Channel<Value>,
) -> Result<Value, String> {
    crate::network_policy::parse_target(url)?;
    let task = register(id)?;
    let dir = target_dir(app)?;
    let referer = {
        let base = base();
        if base.is_empty() { None } else { Some(format!("{base}/")) }
    };
    send(channel, "connecting", 0, None, Some(0));

    let mut response = crate::net::get(url, Duration::from_secs(30), None, referer.as_deref()).await?;
    if !response.status().is_success() {
        return Err(format!("HTTP {}", response.status().as_u16()));
    }
    let final_url = response.url().to_string();
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let head = tokio::time::timeout(CHUNK_TIMEOUT, response.chunk())
        .await
        .map_err(|_| "下载读取超时".to_string())?
        .map_err(|error| crate::net::err_text(&error))?
        .unwrap_or_default()
        .to_vec();
    if head.is_empty() && response.content_length() == Some(0) {
        return Err("返回内容为空".into());
    }
    let declares_hls = final_url.contains(".m3u8")
        || url.contains(".m3u8")
        || content_type.contains("mpegurl");
    let is_hls = declares_hls || is_manifest(&head);

    if is_hls {
        let text = read_manifest(response, head).await?;
        download_hls(&task, channel, &dir, title, &final_url, &text, referer.as_deref()).await
    } else {
        download_direct(&task, channel, &dir, title, response, head, &final_url, &content_type).await
    }
}

fn is_manifest(bytes: &[u8]) -> bool {
    let text = bytes.strip_prefix([0xEF_u8, 0xBB, 0xBF].as_slice()).unwrap_or(bytes);
    text.starts_with(b"#EXTM3U")
}

async fn read_manifest(mut response: reqwest::Response, head: Vec<u8>) -> Result<String, String> {
    let mut bytes = head;
    while let Some(chunk) = tokio::time::timeout(CHUNK_TIMEOUT, response.chunk())
        .await
        .map_err(|_| "下载播放列表超时".to_string())?
        .map_err(|error| crate::net::err_text(&error))?
    {
        if bytes.len() + chunk.len() > MAX_MANIFEST_BYTES {
            return Err("播放列表体积超出限制".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    String::from_utf8(bytes).map_err(|_| "播放列表不是 UTF-8 文本".to_string())
}

async fn download_direct(
    task: &Task,
    channel: &tauri::ipc::Channel<Value>,
    dir: &Path,
    title: &str,
    mut response: reqwest::Response,
    head: Vec<u8>,
    url: &str,
    content_type: &str,
) -> Result<Value, String> {
    let extension = guess_extension(url, content_type);
    let final_path = unique_path(dir, &safe_name(title), extension);
    let part = PartialFile::new(final_path.with_extension(format!("{extension}.part")));
    let total = response.content_length().filter(|size| *size > 0);
    if total.is_some_and(|size| size > MAX_VIDEO_BYTES) {
        return Err("文件体积超出安全限制".into());
    }
    let mut file = std::fs::File::create(&part.path).map_err(|_| "无法写入下载目录")?;
    let mut downloaded = 0_u64;
    let mut last_emit = Instant::now() - Duration::from_secs(1);
    let mut pending = Some(head);

    loop {
        task.check()?;
        let chunk = match pending.take() {
            Some(bytes) => bytes,
            None => {
                match tokio::time::timeout(CHUNK_TIMEOUT, response.chunk())
                    .await
                    .map_err(|_| "下载读取超时".to_string())?
                    .map_err(|error| crate::net::err_text(&error))?
                {
                    Some(bytes) => bytes.to_vec(),
                    None => break,
                }
            }
        };
        downloaded = downloaded
            .checked_add(chunk.len() as u64)
            .ok_or_else(|| "文件大小溢出".to_string())?;
        if downloaded > MAX_VIDEO_BYTES {
            return Err("文件体积超出安全限制".into());
        }
        file.write_all(&chunk)
            .map_err(|_| "写入文件失败（请检查存储空间）".to_string())?;
        if last_emit.elapsed() >= Duration::from_millis(150) {
            last_emit = Instant::now();
            let percent = total.map(|size| ((downloaded.saturating_mul(100)) / size).min(99) as u8);
            send(channel, "downloading", downloaded, total, percent);
        }
    }

    file.sync_all().map_err(|_| "刷新文件失败".to_string())?;
    drop(file);
    part.commit(&final_path)?;
    send(channel, "ready", downloaded, Some(downloaded), Some(100));
    Ok(json!({
        "path": final_path.to_string_lossy(),
        "bytes": downloaded,
        "kind": "file",
    }))
}

async fn download_hls(
    task: &Task,
    channel: &tauri::ipc::Channel<Value>,
    dir: &Path,
    title: &str,
    base_url: &str,
    text: &str,
    referer: Option<&str>,
) -> Result<Value, String> {
    if text.contains("#EXT-X-MEDIA:") && text.contains("TYPE=AUDIO") {
        return Err("该视频使用独立音轨，暂不支持下载".into());
    }
    let mut base = Url::parse(base_url).map_err(|_| "播放列表地址无效")?;
    let mut playlist_text = text.to_string();
    for _ in 0..3 {
        let Some((_, uri)) = pick_variant(&playlist_text) else { break };
        let next = base.join(&uri).map_err(|_| "变体地址无效")?;
        let (final_url, fetched) = fetch_manifest(next.as_str(), referer).await?;
        base = Url::parse(&final_url).map_err(|_| "播放列表地址无效")?;
        playlist_text = fetched;
    }

    let playlist = parse_media(&playlist_text, &base)?;
    let extension = if playlist.map.is_some() { "mp4" } else { "ts" };
    let final_path = unique_path(dir, &safe_name(title), extension);
    let part = PartialFile::new(final_path.with_extension(format!("{extension}.part")));
    let mut file = std::fs::File::create(&part.path).map_err(|_| "无法写入下载目录")?;
    let mut keys: HashMap<String, [u8; 16]> = HashMap::new();
    let mut downloaded = 0_u64;

    if let Some(map_uri) = &playlist.map {
        task.check()?;
        let (_, _, bytes) = crate::net::fetch_bytes_with_url(map_uri).await?;
        downloaded = downloaded.saturating_add(bytes.len() as u64);
        file.write_all(&bytes)
            .map_err(|_| "写入文件失败（请检查存储空间）".to_string())?;
    }

    let total_segments = playlist.segments.len() as u64;
    for (index, segment) in playlist.segments.iter().enumerate() {
        task.check()?;
        let (_, _, bytes) = crate::net::fetch_bytes_with_url(&segment.uri).await?;
        let data = match &segment.key {
            Some(key) => {
                if !key.method.eq_ignore_ascii_case("AES-128") {
                    return Err(format!("暂不支持 {} 加密的 HLS", key.method));
                }
                let material = key_material(&mut keys, &key.uri).await?;
                let iv = key
                    .iv
                    .unwrap_or_else(|| sequence_iv(playlist.media_sequence + index as u64));
                aes_cbc_decrypt(&bytes, &material, &iv)
                    .ok_or_else(|| "分片解密失败".to_string())?
            }
            None => bytes,
        };
        downloaded = downloaded
            .checked_add(data.len() as u64)
            .ok_or_else(|| "文件大小溢出".to_string())?;
        if downloaded > MAX_VIDEO_BYTES {
            return Err("文件体积超出安全限制".into());
        }
        file.write_all(&data)
            .map_err(|_| "写入文件失败（请检查存储空间）".to_string())?;
        let percent = (((index as u64) + 1) * 100 / total_segments).min(99) as u8;
        send(channel, "downloading", downloaded, None, Some(percent));
    }

    file.sync_all().map_err(|_| "刷新文件失败".to_string())?;
    drop(file);
    part.commit(&final_path)?;
    send(channel, "ready", downloaded, Some(downloaded), Some(100));
    Ok(json!({
        "path": final_path.to_string_lossy(),
        "bytes": downloaded,
        "kind": extension,
    }))
}

async fn fetch_manifest(url: &str, referer: Option<&str>) -> Result<(String, String), String> {
    let mut response = crate::net::get(url, Duration::from_secs(20), None, referer).await?;
    if !response.status().is_success() {
        return Err(format!("HTTP {}", response.status().as_u16()));
    }
    let final_url = response.url().to_string();
    let mut bytes = Vec::new();
    while let Some(chunk) = tokio::time::timeout(CHUNK_TIMEOUT, response.chunk())
        .await
        .map_err(|_| "下载播放列表超时".to_string())?
        .map_err(|error| crate::net::err_text(&error))?
    {
        if bytes.len() + chunk.len() > MAX_MANIFEST_BYTES {
            return Err("播放列表体积超出限制".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    let text = String::from_utf8(bytes).map_err(|_| "播放列表不是 UTF-8 文本".to_string())?;
    Ok((final_url, text))
}

async fn key_material(cache: &mut HashMap<String, [u8; 16]>, uri: &str) -> Result<[u8; 16], String> {
    if let Some(material) = cache.get(uri) {
        return Ok(*material);
    }
    let (_, bytes) = crate::net::fetch_bytes(uri).await?;
    let material: [u8; 16] = bytes
        .as_slice()
        .try_into()
        .map_err(|_| "AES 密钥长度不是 16 字节".to_string())?;
    cache.insert(uri.to_string(), material);
    Ok(material)
}

fn aes_cbc_decrypt(data: &[u8], key: &[u8; 16], iv: &[u8; 16]) -> Option<Vec<u8>> {
    if data.is_empty() || data.len() % 16 != 0 {
        return None;
    }
    let cipher = Aes128::new_from_slice(key).ok()?;
    let mut previous = *iv;
    let mut out = Vec::with_capacity(data.len());
    for chunk in data.chunks(16) {
        let mut ciphertext = [0_u8; 16];
        ciphertext.copy_from_slice(chunk);
        let mut block = ciphertext;
        cipher.decrypt_block((&mut block).into());
        for i in 0..16 {
            out.push(block[i] ^ previous[i]);
        }
        previous = ciphertext;
    }
    let padding = *out.last()? as usize;
    if padding == 0 || padding > 16 || padding > out.len() {
        return None;
    }
    if out[out.len() - padding..].iter().any(|byte| *byte as usize != padding) {
        return None;
    }
    out.truncate(out.len() - padding);
    Some(out)
}

#[derive(Clone)]
struct HlsKey {
    method: String,
    uri: String,
    iv: Option<[u8; 16]>,
}

struct HlsSegment {
    uri: String,
    key: Option<HlsKey>,
}

struct HlsPlaylist {
    segments: Vec<HlsSegment>,
    map: Option<String>,
    media_sequence: u64,
}

fn parse_media(text: &str, base: &Url) -> Result<HlsPlaylist, String> {
    let mut segments = Vec::new();
    let mut map = None;
    let mut media_sequence = 0_u64;
    let mut current_key: Option<HlsKey> = None;
    let mut has_end = false;
    let mut byterange = false;

    for raw in text.trim_start_matches('\u{feff}').lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            media_sequence = rest.trim().parse().unwrap_or(0);
        } else if let Some(rest) = line.strip_prefix("#EXT-X-KEY:") {
            current_key = parse_key(rest).map(|mut key| {
                key.uri = resolve(base, &key.uri);
                key
            });
        } else if let Some(rest) = line.strip_prefix("#EXT-X-MAP:") {
            map = attribute(rest, "URI").map(|uri| resolve(base, &uri));
        } else if line.starts_with("#EXT-X-BYTERANGE:") {
            byterange = true;
        } else if line == "#EXT-X-ENDLIST" {
            has_end = true;
        } else if !line.starts_with('#') {
            segments.push(HlsSegment {
                uri: resolve(base, line),
                key: current_key.clone(),
            });
        }
    }

    if byterange {
        return Err("暂不支持按字节范围切片的 HLS".into());
    }
    if !has_end {
        return Err("直播流暂不支持下载".into());
    }
    if segments.is_empty() {
        return Err("播放列表没有可下载的分片".into());
    }
    Ok(HlsPlaylist { segments, map, media_sequence })
}

fn parse_key(rest: &str) -> Option<HlsKey> {
    let method = attribute(rest, "METHOD")?;
    if method.eq_ignore_ascii_case("NONE") {
        return None;
    }
    let uri = attribute(rest, "URI")?;
    let iv = attribute(rest, "IV").and_then(|value| parse_iv(&value));
    Some(HlsKey { method, uri, iv })
}

fn sequence_iv(sequence: u64) -> [u8; 16] {
    let mut iv = [0_u8; 16];
    iv[8..].copy_from_slice(&sequence.to_be_bytes());
    iv
}

fn parse_iv(value: &str) -> Option<[u8; 16]> {
    let hex = value.trim();
    let hex = hex.strip_prefix("0x").or_else(|| hex.strip_prefix("0X")).unwrap_or(hex);
    if hex.is_empty() || hex.len() > 32 {
        return None;
    }
    u128::from_str_radix(hex, 16).ok().map(|value| value.to_be_bytes())
}

fn pick_variant(text: &str) -> Option<(u64, String)> {
    let mut best: Option<(u64, String)> = None;
    let mut bandwidth = 0_u64;
    let mut want_uri = false;
    for raw in text.lines() {
        let line = raw.trim();
        if let Some(rest) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            bandwidth = attribute(rest, "BANDWIDTH")
                .and_then(|value| value.parse().ok())
                .unwrap_or(0);
            want_uri = true;
        } else if want_uri && !line.is_empty() && !line.starts_with('#') {
            if best.as_ref().is_none_or(|(best_bandwidth, _)| bandwidth >= *best_bandwidth) {
                best = Some((bandwidth, line.to_string()));
            }
            want_uri = false;
        }
    }
    best
}

fn attribute(rest: &str, key: &str) -> Option<String> {
    for part in split_attributes(rest) {
        if let Some((name, value)) = part.split_once('=') {
            if name.trim().eq_ignore_ascii_case(key) {
                return Some(value.trim().trim_matches('"').to_string());
            }
        }
    }
    None
}

fn split_attributes(rest: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut quoted = false;
    let mut start = 0;
    for (index, ch) in rest.char_indices() {
        if ch == '"' {
            quoted = !quoted;
        } else if ch == ',' && !quoted {
            parts.push(&rest[start..index]);
            start = index + 1;
        }
    }
    parts.push(&rest[start..]);
    parts
}

fn resolve(base: &Url, target: &str) -> String {
    base.join(target)
        .map(|url| url.to_string())
        .unwrap_or_else(|_| target.to_string())
}

fn guess_extension(url: &str, content_type: &str) -> &'static str {
    if content_type.contains("webm") {
        return "webm";
    }
    if content_type.contains("quicktime") {
        return "mov";
    }
    if content_type.contains("matroska") {
        return "mkv";
    }
    if content_type.contains("audio/mp4") || content_type.contains("m4a") {
        return "m4a";
    }
    if content_type.contains("mp4") {
        return "mp4";
    }
    let path = url.split(['?', '#']).next().unwrap_or("");
    for extension in ["mp4", "webm", "mov", "mkv", "m4a"] {
        if path.to_ascii_lowercase().ends_with(&format!(".{extension}")) {
            return extension;
        }
    }
    "mp4"
}

fn safe_name(title: &str) -> String {
    let mut name = String::new();
    for ch in title.chars().take(80) {
        if ch.is_alphanumeric() || matches!(ch, ' ' | '-' | '_' | '(' | ')' | '[' | ']' | '·') {
            name.push(ch);
        } else {
            name.push('_');
        }
    }
    let name = name.trim().trim_matches('.').to_string();
    if name.is_empty() { "video".into() } else { name }
}

fn unique_path(dir: &Path, stem: &str, extension: &str) -> PathBuf {
    let mut path = dir.join(format!("{stem}.{extension}"));
    let mut index = 2;
    while path.exists() {
        path = dir.join(format!("{stem} ({index}).{extension}"));
        index += 1;
        if index > 999 {
            break;
        }
    }
    path
}

fn target_dir(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    #[cfg(target_os = "android")]
    {
        let package_dir = format!("Android/data/{}/files/Download", app.config().identifier);
        if let Ok(root) = std::env::var("EXTERNAL_STORAGE") {
            if !root.is_empty() {
                candidates.push(PathBuf::from(root).join(package_dir.as_str()));
            }
        }
        candidates.push(PathBuf::from("/storage/emulated/0").join(package_dir.as_str()));
    }
    if let Ok(dir) = app.path().download_dir() {
        candidates.push(dir);
    }
    if let Ok(dir) = app.path().video_dir() {
        candidates.push(dir);
    }
    if let Ok(dir) = app.path().app_data_dir() {
        candidates.push(dir.join("downloads"));
    }
    for dir in candidates {
        if writable(&dir) {
            return Ok(dir);
        }
    }
    Err("无法创建下载目录（请检查存储权限与剩余空间）".into())
}

fn writable(dir: &Path) -> bool {
    if std::fs::create_dir_all(dir).is_err() {
        return false;
    }
    let probe = dir.join(".hghubx-write-test");
    match std::fs::write(&probe, b"") {
        Ok(()) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

struct PartialFile {
    path: PathBuf,
}

impl PartialFile {
    fn new(path: PathBuf) -> Self {
        Self { path }
    }

    fn commit(self, target: &Path) -> Result<(), String> {
        std::fs::rename(&self.path, target).map_err(|_| "准备下载文件失败".to_string())?;
        std::mem::forget(self);
        Ok(())
    }
}

impl Drop for PartialFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn send(
    channel: &tauri::ipc::Channel<Value>,
    phase: &str,
    downloaded: u64,
    total: Option<u64>,
    percent: Option<u8>,
) {
    let _ = channel.send(json!({
        "phase": phase,
        "downloaded": downloaded,
        "total": total,
        "percent": percent,
    }));
}
