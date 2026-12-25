use std::path::PathBuf;
use std::sync::Arc;

use grammers_client::client::{LoginToken, PasswordToken};
use grammers_client::{Client, SenderPool, SignInError};
use grammers_client::media::Media;
use grammers_client::peer::Peer;
mod session;
use session::SqliteSession;
use serde::{Deserialize, Serialize};
use tauri::{Manager, State};
use tokio::sync::Mutex;

struct TelegramRuntime {
    client: Client,
    handle: grammers_client::sender::SenderPoolFatHandle,
    _runner: tauri::async_runtime::JoinHandle<()>,
    api_hash: String,
}

#[derive(Default)]
pub struct TelegramState {
    runtime: Mutex<Option<TelegramRuntime>>,
    login_token: Mutex<Option<LoginToken>>,
    password_token: Mutex<Option<PasswordToken>>,
    videos: Mutex<Vec<TelegramVideo>>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct TelegramVideo {
    pub channel: String,
    pub message_id: i32,
    pub title: String,
    pub posted_at: String,
    pub size: u64,
    pub mime_type: String,
}

#[derive(Serialize)]
pub struct TelegramStatus {
    pub authorized: bool,
    pub message: String,
}

fn session_path(app_data: PathBuf) -> Result<PathBuf, String> {
    std::fs::create_dir_all(&app_data).map_err(|e| e.to_string())?;
    Ok(app_data.join("telegram.session"))
}

#[tauri::command]
pub async fn telegram_request_code(
    state: State<'_, TelegramState>,
    app: tauri::AppHandle,
    api_id: i32,
    api_hash: String,
    phone: String,
) -> Result<TelegramStatus, String> {
    if api_id <= 0 || api_hash.trim().is_empty() || phone.trim().is_empty() {
        return Err("请填写有效的 API ID、API Hash 和国际格式手机号".into());
    }
    let data = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let session = Arc::new(
        SqliteSession::open(session_path(data)?)
            .await
            .map_err(|e| e.to_string())?,
    );
    let SenderPool { runner, handle, .. } = SenderPool::new(session, api_id);
    let client = Client::new(handle.clone());
    let runner = tauri::async_runtime::spawn(runner.run());
    let runtime = TelegramRuntime { client, handle, _runner: runner, api_hash: api_hash.trim().into() };
    if runtime.client.is_authorized().await.map_err(|e| e.to_string())? {
        *state.runtime.lock().await = Some(runtime);
        return Ok(TelegramStatus { authorized: true, message: "已恢复本机 Telegram 会话".into() });
    }
    let token = runtime.client.request_login_code(phone.trim(), &runtime.api_hash).await.map_err(|e| e.to_string())?;
    *state.login_token.lock().await = Some(token);
    *state.password_token.lock().await = None;
    *state.runtime.lock().await = Some(runtime);
    Ok(TelegramStatus { authorized: false, message: "验证码已发送，请在应用中输入".into() })
}

#[tauri::command]
pub async fn telegram_sign_in(
    state: State<'_, TelegramState>,
    code: String,
) -> Result<TelegramStatus, String> {
    let runtime = state.runtime.lock().await;
    let runtime = runtime.as_ref().ok_or("请先请求验证码")?;
    let token = state.login_token.lock().await.take().ok_or("验证码请求已过期，请重新请求")?;
    match runtime.client.sign_in(&token, code.trim()).await {
        Ok(_) => Ok(TelegramStatus { authorized: true, message: "Telegram 登录成功，会话已保存在本机".into() }),
        Err(SignInError::PasswordRequired(token)) => {
            *state.password_token.lock().await = Some(token);
            Ok(TelegramStatus { authorized: false, message: "此账号启用了两步验证，请输入 Telegram 云密码".into() })
        }
        Err(err) => Err(err.to_string()),
    }
}

#[tauri::command]
pub async fn telegram_check_password(
    state: State<'_, TelegramState>,
    password: String,
) -> Result<TelegramStatus, String> {
    let runtime = state.runtime.lock().await;
    let runtime = runtime.as_ref().ok_or("请先完成验证码登录")?;
    let token = state.password_token.lock().await.take().ok_or("当前没有待验证的两步验证")?;
    runtime.client.check_password(token, &password).await.map_err(|e| e.to_string())?;
    Ok(TelegramStatus { authorized: true, message: "Telegram 登录成功，会话已保存在本机".into() })
}

#[tauri::command]
pub async fn telegram_logout(state: State<'_, TelegramState>, app: tauri::AppHandle) -> Result<(), String> {
    if let Some(runtime) = state.runtime.lock().await.take() {
        runtime.handle.quit();
        let _ = runtime._runner.await;
    }
    *state.login_token.lock().await = None;
    *state.password_token.lock().await = None;
    let data = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let path = session_path(data)?;
    if path.exists() {
        std::fs::remove_file(path).map_err(|e| e.to_string())?;
    }
    Ok(())
}


#[tauri::command]
pub async fn telegram_index_channels(
    state: State<'_, TelegramState>,
    app: tauri::AppHandle,
    channels: Vec<String>,
) -> Result<usize, String> {
    let client = state.runtime.lock().await.as_ref().ok_or("请先登录 Telegram")?.client.clone();
    let mut indexed = state.videos.lock().await;
    let data = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let index_path = data.join("telegram-index.json");
    if indexed.is_empty() {
        if let Ok(content) = tokio::fs::read(&index_path).await {
            *indexed = serde_json::from_slice(&content).unwrap_or_default();
        }
    }
    let mut handles = channels.into_iter().map(|s| s.trim().trim_start_matches('@').to_ascii_lowercase()).collect::<Vec<_>>();
    handles.sort();
    handles.dedup();
    if handles.is_empty() || handles.len() > 100 || handles.iter().any(|s| !valid_username(s)) {
        return Err("请输入 1 到 100 个公开频道用户名（不带 @）".into());
    }
    for username in handles {
        let peer = client.resolve_username(&username).await.map_err(|e| e.to_string())?
            .ok_or_else(|| format!("未找到公开频道 @{username}"))?;
        let Peer::Channel(channel) = peer else { return Err(format!("@{username} 不是广播频道")); };
        if channel.raw.left || channel.raw.noforwards || channel.username().is_none() {
            return Err(format!("@{username} 不可公开索引或频道禁止转发"));
        }
        let peer_ref = channel.to_ref().await.map_err(|e| e.to_string())?.ok_or("频道引用不可用")?;
        let mut messages = client.iter_messages(peer_ref);
        while let Some(message) = messages.next().await.map_err(|e| e.to_string())? {
            let Some(Media::Document(document)) = message.media() else { continue; };
            let Some(raw) = document.raw.document.as_ref() else { continue; };
            let grammers_client::tl::enums::Document::Document(raw) = raw else { continue; };
            let is_video = raw.attributes.iter().any(|attr| matches!(attr, grammers_client::tl::enums::DocumentAttribute::Video(_)))
                || raw.mime_type.starts_with("video/");
            if !is_video { continue; }
            let body = message.text().trim();
            let title = if body.is_empty() { format!("视频 #{}", message.id()) } else { body.chars().take(180).collect() };
            let entry = TelegramVideo {
                channel: username.clone(),
                message_id: message.id(),
                title,
                posted_at: message.date().to_string(),
                size: raw.size as u64,
                mime_type: raw.mime_type.clone(),
            };
            if let Some(old) = indexed.iter_mut().find(|old| old.channel == username && old.message_id == entry.message_id) {
                *old = entry;
            } else {
                indexed.push(entry);
            }
        }
    }
    let count = indexed.len();
    let serialized = serde_json::to_vec(&*indexed).map_err(|e| e.to_string())?;
    tokio::fs::create_dir_all(&data).await.map_err(|e| e.to_string())?;
    tokio::fs::write(index_path, serialized).await.map_err(|e| e.to_string())?;
    Ok(count)
}

#[tauri::command]
pub async fn telegram_list_channels(state: State<'_, TelegramState>) -> Result<Vec<String>, String> {
    let client = state.runtime.lock().await.as_ref().ok_or("请先登录 Telegram")?.client.clone();
    let mut dialogs = client.iter_dialogs();
    let mut names = Vec::new();
    while let Some(dialog) = dialogs.next().await.map_err(|e| e.to_string())? {
        if let Peer::Channel(channel) = dialog.peer() {
            if channel.username().is_some() && !channel.raw.left && !channel.raw.noforwards {
                names.push(channel.username().unwrap().to_string());
            }
        }
    }
    names.sort();
    names.dedup();
    Ok(names)
}

fn valid_username(value: &str) -> bool {
    (5..=32).contains(&value.len()) && value.bytes().enumerate().all(|(i, b)| {
        b.is_ascii_alphanumeric() || (b == b'_' && i > 0)
    })
}

#[tauri::command]
pub async fn telegram_search(
    state: State<'_, TelegramState>,
    app: tauri::AppHandle,
    keyword: String,
) -> Result<Vec<TelegramVideo>, String> {
    let mut videos = state.videos.lock().await;
    if videos.is_empty() {
        let path = app.path().app_data_dir().map_err(|e| e.to_string())?.join("telegram-index.json");
        if let Ok(content) = tokio::fs::read(path).await { *videos = serde_json::from_slice(&content).unwrap_or_default(); }
    }
    let needle = keyword.trim().to_lowercase();
    Ok(videos.iter().filter(|v| needle.is_empty() || v.title.to_lowercase().contains(&needle) || v.channel.contains(&needle)).take(200).cloned().collect())
}

#[tauri::command]
pub async fn telegram_stream_url(state: State<'_, TelegramState>, app: tauri::AppHandle, channel: String, message_id: i32) -> Result<String, String> {
    if !valid_username(&channel) || message_id <= 0 { return Err("无效的 Telegram 视频编号".into()); }
    let mut videos = state.videos.lock().await;
    if videos.is_empty() {
        let path = app.path().app_data_dir().map_err(|e| e.to_string())?.join("telegram-index.json");
        if let Ok(bytes) = tokio::fs::read(path).await { *videos = serde_json::from_slice(&bytes).unwrap_or_default(); }
    }
    if !videos.iter().any(|v| v.channel == channel && v.message_id == message_id) {
        return Err("视频不在本机索引中，请先同步频道".into());
    }
    Ok(format!("tgstream://localhost/{channel}/{message_id}"))
}

pub async fn telegram_stream_response(app: &tauri::AppHandle, path: &str, range_header: Option<&str>, head: bool) -> tauri::http::Response<Vec<u8>> {
    use tauri::http::Response;
    let fail = |status, message: &str| Response::builder().status(status).header("Access-Control-Allow-Origin", "*").header("Access-Control-Expose-Headers", "Content-Length, Content-Range, Accept-Ranges").header("Cache-Control", "no-store").body(message.as_bytes().to_vec()).unwrap();
    let mut parts = path.split('/');
    let Some(name) = parts.next() else { return fail(400,"invalid path"); };
    let Some(id) = parts.next() else { return fail(400,"invalid path"); };
    if parts.next().is_some() || !valid_username(name) { return fail(400,"invalid path"); }
    let Ok(id) = id.parse::<i32>() else { return fail(400,"invalid id"); };
    if id <= 0 { return fail(400,"invalid id"); }
    let state = app.state::<TelegramState>();
    let guard = state.runtime.lock().await;
    let Some(rt) = guard.as_ref() else { return fail(503,"Telegram disconnected"); };
    let Ok(Some(Peer::Channel(channel))) = rt.client.resolve_username(name).await else { return fail(404,"channel unavailable"); };
    if channel.raw.left || channel.raw.noforwards || channel.username().is_none() { return fail(403,"channel playback unavailable"); }
    let Ok(Some(peer)) = channel.to_ref().await else { return fail(502,"peer unavailable"); };
    let Ok(messages) = rt.client.get_messages_by_id(peer,&[id]).await else { return fail(502,"message fetch failed"); };
    let Some(Some(msg)) = messages.into_iter().next() else { return fail(404,"message missing"); };
    let Some(Media::Document(doc)) = msg.media() else { return fail(415,"not a video document"); };
    let Some(size) = doc.size() else { return fail(502,"size unavailable"); };
    let total = size as u64;
    let Some(raw) = doc.raw.document.as_ref() else { return fail(404,"document missing"); };
    let grammers_client::tl::enums::Document::Document(raw) = raw else { return fail(404,"document missing"); };
    if !raw.attributes.iter().any(|a| matches!(a,grammers_client::tl::enums::DocumentAttribute::Video(_))) && !raw.mime_type.starts_with("video/") { return fail(415,"not a video"); }
    let (start,requested_end,partial) = match range_header {
        None if total <= 8*1024*1024 => (0,total,false),
        None => (0,8*1024*1024,true),
        Some(r) => match parse_byte_range(r,total) { Some((a,b)) => (a,b,true), None => return Response::builder().status(416).header("Content-Range",format!("bytes */{total}")).header("Access-Control-Allow-Origin","*").body(Vec::new()).unwrap() }
    };
    let end = requested_end.min(start.saturating_add(8 * 1024 * 1024));
    let mime = raw.mime_type.clone();
    if head {
        let mut b=Response::builder().status(if partial {206}else{200}).header("Content-Type",mime).header("Accept-Ranges","bytes").header("Content-Length",end-start).header("Access-Control-Allow-Origin","*").header("Access-Control-Expose-Headers","Content-Length, Content-Range, Accept-Ranges").header("Cache-Control","no-store");
        if partial { b=b.header("Content-Range",format!("bytes {start}-{}/{total}",end-1)); }
        return b.body(Vec::new()).unwrap();
    }
    let chunk=128*1024u64; let aligned=start/chunk*chunk;
    let mut dl=rt.client.iter_download(&doc).chunk_size(chunk as i32).skip_chunks((aligned/chunk) as i32);
    let mut out=Vec::with_capacity(end.saturating_sub(start).min(8*1024*1024) as usize); let mut pos=aligned;
    while pos<end {
        let Ok(Some(bytes))=dl.next().await else { return fail(502,"Telegram range read failed"); };
        let next=pos+bytes.len() as u64; let a=start.saturating_sub(pos).min(bytes.len() as u64) as usize; let b=end.saturating_sub(pos).min(bytes.len() as u64) as usize;
        if b>a {out.extend_from_slice(&bytes[a..b]);} pos=next; if bytes.is_empty(){break;}
    }
    if out.len() as u64 != end-start {return fail(502,"Telegram returned incomplete range");}
    let mut b=Response::builder().status(if partial {206}else{200}).header("Content-Type",mime).header("Accept-Ranges","bytes").header("Content-Length",out.len()).header("Access-Control-Allow-Origin","*").header("Access-Control-Expose-Headers","Content-Length, Content-Range, Accept-Ranges").header("Cache-Control","no-store");
    if partial {b=b.header("Content-Range",format!("bytes {start}-{}/{total}",end-1));}
    b.body(out).unwrap()
}

fn parse_byte_range(value:&str,size:u64)->Option<(u64,u64)> {
    let range=value.strip_prefix("bytes=")?; if range.contains(','){return None;} let (l,r)=range.split_once('-')?;
    if l.is_empty(){let suffix=r.parse::<u64>().ok()?.min(size);if suffix==0{return None;}return Some((size-suffix,size));}
    let start=l.parse::<u64>().ok()?;let end=if r.is_empty(){size}else{r.parse::<u64>().ok()?.saturating_add(1).min(size)};
    (start<end&&start<size).then_some((start,end))
}

#[cfg(test)]
mod tests {
    use super::parse_byte_range;

    #[test]
    fn parses_closed_open_and_suffix_ranges() {
        assert_eq!(parse_byte_range("bytes=10-19", 100), Some((10, 20)));
        assert_eq!(parse_byte_range("bytes=90-", 100), Some((90, 100)));
        assert_eq!(parse_byte_range("bytes=-8", 100), Some((92, 100)));
    }

    #[test]
    fn rejects_malformed_and_out_of_bounds_ranges() {
        assert_eq!(parse_byte_range("bytes=100-", 100), None);
        assert_eq!(parse_byte_range("bytes=9-2", 100), None);
        assert_eq!(parse_byte_range("bytes=0-1,4-5", 100), None);
        assert_eq!(parse_byte_range("items=0-1", 100), None);
        assert_eq!(parse_byte_range("bytes=-0", 100), None);
    }
}
