// 发布版使用 Windows GUI 子系统：双击快捷方式不再弹出黑色命令行窗口。
// 调试版仍保留控制台，方便看日志。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod cred;
mod browser_login;
mod hwcloud;

use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path as AxPath, Request, State};
use axum::http::{header, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use mdns_sd::{ServiceDaemon, ServiceInfo};
use tauri::Manager;
use tokio::sync::watch;

pub const PORT: u16 = 8787;

/// 端口是否成功监听：被别的进程占用时前端要能看出来
static BOUND: AtomicBool = AtomicBool::new(false);

/// 应用全局状态：笔记根目录
pub struct AppState {
    pub notes_dir: Mutex<PathBuf>,
}

#[derive(Clone)]
struct AppStateShared(Arc<AppState>);

// ---------------- 文件名与墓碑 ----------------

pub(crate) fn safe_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 200
        && !name.contains("..")
        && !name.contains('/')
        && !name.contains('\\')
}

fn tomb_path(dir: &Path) -> PathBuf {
    dir.join("_tombstones.json")
}

/// 区分笔记来源：huawei-cloud（华为云下行）与 local（Win/手机端在云记事中自建）。
/// 新数据看 source，旧数据按 deviceId 兼容推断。
pub(crate) fn note_source(note: &serde_json::Value) -> &'static str {
    match note.get("source").and_then(|x| x.as_str()) {
        Some("huawei-cloud") => "huawei-cloud",
        Some("local") => "local",
        _ => {
            if note.get("deviceId").and_then(|x| x.as_str()) == Some("huawei-cloud") {
                "huawei-cloud"
            } else {
                "local"
            }
        }
    }
}

/// 墓碑：记录被“彻底删除”的笔记 id，供鸿蒙端拉取后删本地副本
fn read_tombs(dir: &Path) -> Vec<String> {
    let txt = match std::fs::read_to_string(tomb_path(dir)) {
        Ok(t) => t,
        Err(_) => return Vec::new(),
    };
    let v: serde_json::Value = match serde_json::from_str(&txt) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    v.get("ids")
        .and_then(|x| x.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default()
}

fn write_tombs(dir: &Path, ids: &[String]) {
    let v = serde_json::json!({ "ids": ids });
    let _ = std::fs::write(tomb_path(dir), v.to_string());
}

pub(crate) fn add_tomb(dir: &Path, id: &str) {
    let mut ids = read_tombs(dir);
    if !ids.iter().any(|x| x == id) {
        ids.push(id.to_string());
    }
    // 只保留最近 500 条，避免无限增长
    if ids.len() > 500 {
        let n = ids.len() - 500;
        ids.drain(0..n);
    }
    write_tombs(dir, &ids);
}

fn remove_tomb(dir: &Path, id: &str) {
    let mut ids = read_tombs(dir);
    let before = ids.len();
    ids.retain(|x| x != id);
    if ids.len() != before {
        write_tombs(dir, &ids);
    }
}

// ---------------- HTTP handlers ----------------

async fn put_file(
    State(st): State<AppStateShared>,
    AxPath(name): AxPath<String>,
    body: Bytes,
) -> Response {
    if !safe_name(&name) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let dir = st.0.notes_dir.lock().unwrap().clone();
    if std::fs::create_dir_all(&dir).is_err() {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }

    // 版本守卫：手机上可能残留旧副本（例如离线期间电脑已改过），
    // 这类「版本号更低」的写入一律拒绝，否则电脑端刚编辑的内容会被旧数据还原。
    if name.ends_with(".json") {
        let old_path = dir.join(&name);
        if let Ok(old_bytes) = std::fs::read(&old_path) {
            if let (Ok(old), Ok(new)) = (
                serde_json::from_slice::<serde_json::Value>(&old_bytes),
                serde_json::from_slice::<serde_json::Value>(&body),
            ) {
                let ov = old.get("version").and_then(|v| v.as_i64()).unwrap_or(0);
                let nv = new.get("version").and_then(|v| v.as_i64()).unwrap_or(0);
                if nv < ov {
                    // 409 = 电脑端已有更新版本，本次写入作废
                    return (
                        StatusCode::CONFLICT,
                        axum::Json(serde_json::json!({
                            "error": "stale",
                            "localVersion": ov,
                            "incomingVersion": nv
                        })),
                    )
                        .into_response();
                }
            }
        }
    }

    // 统一标注来源（huawei-cloud / local）：来源是不可变身份属性，
    // 手机端编辑后 deviceId 会变成 ohos-*，因此新数据缺 source 时继承旧文件的来源，
    // 保证云端删除只会作用到明确来自华为云的笔记。
    let body = if name.ends_with(".json") {
        match serde_json::from_slice::<serde_json::Value>(&body) {
            Ok(mut v) => {
                let old_source = std::fs::read(dir.join(&name))
                    .ok()
                    .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
                    .map(|o| note_source(&o).to_string());
                let src: &str = if v.get("source").and_then(|x| x.as_str()).is_some() {
                    note_source(&v)
                } else if let Some(old) = old_source.as_deref() {
                    old
                } else {
                    note_source(&v)
                };
                if let Some(obj) = v.as_object_mut() {
                    obj.insert("source".to_string(), serde_json::json!(src));
                }
                serde_json::to_vec(&v).unwrap_or_else(|_| body.to_vec())
            }
            Err(_) => body.to_vec(),
        }
    } else {
        body.to_vec()
    };

    // 先写临时文件再 rename，避免对端读到半个文件
    let tmp = dir.join(format!(".{}.part", name));
    if std::fs::write(&tmp, &body).is_err() {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    if std::fs::rename(&tmp, dir.join(&name)).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    // 收到活的笔记 JSON，说明该 id 重新存在，清掉对应墓碑
    if let Some(stem) = name.strip_suffix(".json") {
        remove_tomb(&dir, stem);
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn get_file(State(st): State<AppStateShared>, AxPath(name): AxPath<String>) -> Response {
    if !safe_name(&name) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let dir = st.0.notes_dir.lock().unwrap().clone();
    match std::fs::read(dir.join(&name)) {
        Ok(bytes) => bytes.into_response(),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

/// 图片/语音笔记可能用到的媒体扩展名（彻底删除时一并清理）
const MEDIA_EXTS: &[&str] = &[
    "jpg", "jpeg", "png", "gif", "webp", "bmp",
    "webm", "m4a", "wav", "mp3", "ogg", "aac",
];

/// 删除一条笔记的配套文件：.ink、JSON 中记录的 mediaPath，以及兜底扫描常见媒体扩展名
pub(crate) fn remove_note_companions(dir: &Path, stem: &str, note_bytes: Option<&[u8]>) {
    let _ = std::fs::remove_file(dir.join(format!("{}.ink", stem)));
    let mut media_name = String::new();
    if let Some(bytes) = note_bytes {
        if let Ok(v) = serde_json::from_slice::<serde_json::Value>(bytes) {
            if let Some(mp) = v.get("mediaPath").and_then(|x| x.as_str()) {
                if safe_name(mp) && mp != format!("{}.json", stem) {
                    media_name = mp.to_string();
                }
            }
        }
    }
    if !media_name.is_empty() {
        let _ = std::fs::remove_file(dir.join(&media_name));
    }
    for ext in MEDIA_EXTS {
        let p = dir.join(format!("{}.{}", stem, ext));
        if p.exists() {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// 彻底删除：删 .json 与其配套 .ink / 媒体文件，并写入墓碑
async fn delete_file(State(st): State<AppStateShared>, AxPath(name): AxPath<String>) -> Response {
    if !safe_name(&name) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let dir = st.0.notes_dir.lock().unwrap().clone();
    let stem = name
        .rsplit_once('.')
        .map(|(a, _)| a.to_string())
        .unwrap_or_else(|| name.clone());
    let bytes = std::fs::read(dir.join(&name)).ok();
    let _ = std::fs::remove_file(dir.join(&name));
    remove_note_companions(&dir, &stem, bytes.as_deref());
    add_tomb(&dir, &stem);
    StatusCode::NO_CONTENT.into_response()
}

async fn get_tombstones(State(st): State<AppStateShared>) -> Response {
    let dir = st.0.notes_dir.lock().unwrap().clone();
    let ids = read_tombs(&dir);
    axum::Json(serde_json::json!({ "ids": ids })).into_response()
}

/// 笔记文件清单：手机端据此做「拉取」方向的增量同步。
/// 除文件名与时间外，还带上 version/deleted/title，
/// 让手机端不下载正文就能判断哪条更新，避免每次同步全量传输。
async fn list_files(State(st): State<AppStateShared>) -> Response {
    let dir = st.0.notes_dir.lock().unwrap().clone();
    // 手机端每次同步都会先调本接口，借此记录「上次连接时间」供界面显示
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let _ = std::fs::write(dir.join("_last_pull"), now_ms.to_string());

    let mut files = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for e in entries.flatten() {
            let p = e.path();
            let name = p
                .file_name()
                .and_then(|x| x.to_str())
                .unwrap_or("")
                .to_string();
            if name.is_empty() || name.starts_with('_') || name.starts_with('.') {
                continue;
            }
            let mtime = e
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);

            let mut version = 0i64;
            let mut deleted = false;
            let mut title = String::new();
            let mut ntype = 0i64;
            let mut updated_at = 0i64;
            if name.ends_with(".json") {
                if let Ok(bytes) = std::fs::read(&p) {
                    if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&bytes) {
                        version = v.get("version").and_then(|x| x.as_i64()).unwrap_or(0);
                        deleted = v.get("deleted").and_then(|x| x.as_bool()).unwrap_or(false);
                        title = v
                            .get("title")
                            .and_then(|x| x.as_str())
                            .unwrap_or("")
                            .to_string();
                        ntype = v.get("type").and_then(|x| x.as_i64()).unwrap_or(0);
                        updated_at = v.get("updatedAt").and_then(|x| x.as_i64()).unwrap_or(0);
                    }
                }
            }

            files.push(serde_json::json!({
                "name": name,
                "mtime": mtime,
                "version": version,
                "deleted": deleted,
                "title": title,
                "type": ntype,
                "updatedAt": updated_at
            }));
        }
    }
    axum::Json(serde_json::json!({ "files": files })).into_response()
}

async fn ping() -> &'static str {
    "harmonynote"
}

// ---------------- CORS ----------------

fn add_cors(res: &mut Response) {
    let h = res.headers_mut();
    h.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    h.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET,PUT,DELETE,OPTIONS"),
    );
    h.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("*"),
    );
    h.insert(
        header::ACCESS_CONTROL_MAX_AGE,
        HeaderValue::from_static("86400"),
    );
}

/// Tauri 的 WebView 源是 http://tauri.localhost，访问 127.0.0.1:8787 属跨域。
/// 没有这层中间件，前端 fetch 会被浏览器拦掉——表现就是“列表空的、点开也是空白”。
async fn cors_mw(req: Request, next: Next) -> Response {
    if *req.method() == Method::OPTIONS {
        let mut res = StatusCode::NO_CONTENT.into_response();
        add_cors(&mut res);
        return res;
    }
    let mut res = next.run(req).await;
    add_cors(&mut res);
    res
}

// ---------------- 网络信息 ----------------

fn local_ipv4() -> Option<Ipv4Addr> {
    // UDP connect 只做路由选路，不实际发包
    for target in [
        "8.8.8.8:80",
        "114.114.114.114:80",
        "223.5.5.5:80",
        "192.168.1.1:80",
        "10.255.255.255:1",
    ] {
        if let Ok(sock) = std::net::UdpSocket::bind("0.0.0.0:0") {
            if sock.connect(target).is_ok() {
                if let Ok(std::net::SocketAddr::V4(a)) = sock.local_addr() {
                    let ip = *a.ip();
                    if !ip.is_loopback() && !ip.is_unspecified() {
                        return Some(ip);
                    }
                }
            }
        }
    }
    None
}

pub fn start_file_server(
    notes_dir: PathBuf,
    port: u16,
) -> (watch::Receiver<bool>, std::thread::JoinHandle<()>) {
    let (tx, rx) = watch::channel(false);
    let state = AppStateShared(Arc::new(AppState {
        notes_dir: Mutex::new(notes_dir.clone()),
    }));

    let handle = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        rt.block_on(async move {
            let app = Router::new()
                .route("/api/ping", get(ping))
                .route("/api/tombstones", get(get_tombstones))
                .route("/api/notes", get(list_files))
                .route(
                    "/api/files/:name",
                    get(get_file).put(put_file).delete(delete_file),
                )
                .with_state(state)
                // 图片/语音附件可能达数 MB，放宽 axum 默认 2MB 请求体限制
                .layer(DefaultBodyLimit::max(64 * 1024 * 1024))
                .layer(middleware::from_fn(cors_mw));
            let listener = match tokio::net::TcpListener::bind(("0.0.0.0", port)).await {
                Ok(l) => {
                    eprintln!("文件服务已监听 0.0.0.0:{}", port);
                    l
                }
                Err(e) => {
                    eprintln!("文件服务端口 {} 绑定失败: {}", port, e);
                    return;
                }
            };
            let _ = tx.send(true);
            BOUND.store(true, Ordering::SeqCst);
            if let Err(e) = axum::serve(listener, app).await {
                eprintln!("文件服务退出: {}", e);
            }
        });
    });
    (rx, handle)
}

/// mDNS 广播，让鸿蒙端自动发现本机
pub fn advertise(port: u16) -> Option<ServiceDaemon> {
    let v4: Ipv4Addr = local_ipv4()?;
    let ip: std::net::IpAddr = v4.into(); // mdns-sd 0.11 要求 IpAddr
    let daemon = ServiceDaemon::new().ok()?;
    let props: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    // 把 IP 编进服务名（192.168.1.8 → harmonynote-192-168-1-8）
    // 手机端若解析不到 host 的 A 记录，可以直接从服务名里取 IP 兜底
    let instance = format!("harmonynote-{}", v4.to_string().replace('.', "-"));
    let service_type = "_harmonynote._tcp.local.";
    let host = format!("harmonynote-{}.local.", uuid::Uuid::new_v4().simple());
    let info = ServiceInfo::new(service_type, &instance, &host, ip, port, Some(props)).ok()?;
    if let Err(e) = daemon.register(info) {
        eprintln!("mDNS 注册失败: {}", e);
        return None;
    }
    Some(daemon)
}

// ---------------- Tauri commands ----------------

#[tauri::command]
fn notes_dir(app: tauri::AppHandle) -> String {
    let dir = app
        .path()
        .app_data_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join("notes");
    std::fs::create_dir_all(&dir).ok();
    dir.to_string_lossy().to_string()
}

#[tauri::command]
fn open_notes_dir(dir: String) {
    #[cfg(target_os = "windows")]
    std::process::Command::new("explorer")
        .arg(&dir)
        .spawn()
        .ok();
    #[cfg(not(target_os = "windows"))]
    {
        let _ = dir;
    }
}

/// 用系统默认浏览器打开笔记里的外部链接（仅允许 http/https）
#[tauri::command]
fn open_external_url(url: String) -> Result<(), String> {
    if !url.starts_with("https://") && !url.starts_with("http://") {
        return Err("只允许打开 http/https 链接".to_string());
    }
    #[cfg(target_os = "windows")]
    std::process::Command::new("rundll32")
        .args(["url.dll,FileProtocolHandler", &url])
        .spawn()
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// 扫描笔记目录，返回全部笔记（含回收站里的软删除项）
#[tauri::command]
fn list_notes(app: tauri::AppHandle) -> Vec<serde_json::Value> {
    let dir = app
        .path()
        .app_data_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join("notes");
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for e in entries.flatten() {
            let p = e.path();
            let name = p.file_name().and_then(|x| x.to_str()).unwrap_or("");
            if name.starts_with('_') || name.starts_with('.') {
                continue; // 跳过墓碑与临时文件
            }
            if p.extension().map(|x| x == "json").unwrap_or(false) {
                if let Ok(text) = std::fs::read_to_string(&p) {
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
                        out.push(v);
                    }
                }
            }
        }
    }
    out
}

/// 供界面显示本机地址与「手机上次连入时间」
#[tauri::command]
fn server_info(app: tauri::AppHandle) -> serde_json::Value {
    let dir = app
        .path()
        .app_data_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join("notes");
    let last_pull = std::fs::read_to_string(dir.join("_last_pull"))
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0);
    serde_json::json!({
        "ip": local_ipv4().map(|x| x.to_string()).unwrap_or_default(),
        "port": PORT,
        "bound": BOUND.load(Ordering::SeqCst),
        "lastPull": last_pull
    })
}

/// 手动清空回收站（彻底删除全部软删除项）
#[tauri::command]
fn purge_trash(app: tauri::AppHandle) -> u32 {
    let dir = app
        .path()
        .app_data_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join("notes");
    let mut n = 0u32;
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for e in entries.flatten() {
            let p = e.path();
            if p.extension()
                .and_then(|x| x.to_str())
                .map(|x| x != "json")
                .unwrap_or(true)
            {
                continue;
            }
            if let Ok(bytes) = std::fs::read(&p) {
                let v: serde_json::Value = match serde_json::from_slice(&bytes) {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                if v.get("deleted").and_then(|x| x.as_bool()).unwrap_or(false) {
                    let id = v
                        .get("id")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_string();
                    let _ = std::fs::remove_file(&p);
                    if !id.is_empty() {
                        remove_note_companions(&dir, &id, Some(&bytes));
                        add_tomb(&dir, &id);
                    }
                    n += 1;
                }
            }
        }
    }
    n
}

// ---------------- 防火墙 ----------------

const FW_RULE: &str = "CloudNote-LAN-8787";
const FW_RULE_OLD: &str = "HarmonyNote-LAN";

/// 判断放行规则是否已存在（静默执行，不闪黑框）。
/// 兼容旧版本装过的 HarmonyNote-LAN 规则，避免升级后重复弹 UAC。
#[cfg(target_os = "windows")]
fn firewall_rule_exists() -> bool {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    for name in [FW_RULE, FW_RULE_OLD] {
        let args: Vec<String> = vec![
            "advfirewall".into(),
            "firewall".into(),
            "show".into(),
            "rule".into(),
            format!("name={}", name),
        ];
        let out = std::process::Command::new("netsh")
            .args(args)
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        if let Ok(o) = out {
            let txt = String::from_utf8_lossy(&o.stdout);
            if o.status.success() && txt.contains(name) {
                return true;
            }
        }
    }
    false
}

#[cfg(not(target_os = "windows"))]
fn firewall_rule_exists() -> bool {
    true
}

/// 前端启动时查询，决定是否提示用户放行
#[tauri::command]
fn firewall_status() -> bool {
    firewall_rule_exists()
}

/// 弹 UAC 请求管理员权限并添加放行规则；返回最终是否已放行。
/// 用户点「否」或账号无管理员权限时返回 false，前端会给出可重试的提示。
#[tauri::command]
async fn open_firewall() -> bool {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let script = format!(
            "$p = Start-Process -FilePath netsh -ArgumentList 'advfirewall','firewall','add','rule','name={}','dir=in','action=allow','protocol=TCP','localport={}','profile=any' -Verb RunAs -PassThru -WindowStyle Hidden -Wait; exit $p.ExitCode",
            FW_RULE, PORT
        );
        let ps_args: Vec<String> = vec![
            "-NoProfile".into(),
            "-NonInteractive".into(),
            "-WindowStyle".into(),
            "Hidden".into(),
            "-Command".into(),
            script,
        ];
        let out = std::process::Command::new("powershell")
            .args(ps_args)
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        if let Ok(o) = out {
            if o.status.success() {
                return true;
            }
        }
        // UAC 取消 / 权限不足时，再确认一次规则状态
        return firewall_rule_exists();
    }
    #[cfg(not(target_os = "windows"))]
    {
        true
    }
}

/// 本地自检：不启动 GUI，直接验证 8787 文件服务的媒体写入、版本守卫与配套清理。
/// 仅使用系统临时目录，不触碰用户笔记数据，也不发任何外网请求。
fn run_self_test() {
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::time::Duration;

    fn req(port: u16, method: &str, path: &str, body: &[u8]) -> (u16, Vec<u8>) {
        let mut s = TcpStream::connect(("127.0.0.1", port)).expect("connect selftest server");
        let head = format!(
            "{} {} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            method, path, body.len()
        );
        s.write_all(head.as_bytes()).expect("write head");
        s.write_all(body).expect("write body");
        let mut buf = Vec::new();
        s.read_to_end(&mut buf).expect("read resp");
        let end = buf.windows(4).position(|w| w == b"\r\n\r\n").expect("http header") + 4;
        let code: u16 = String::from_utf8_lossy(&buf[..end])
            .split_whitespace()
            .nth(1)
            .expect("status code")
            .parse()
            .expect("parse code");
        (code, buf[end..].to_vec())
    }

    let port = 18787u16;
    let dir = std::env::temp_dir().join("harmonynote-selftest");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create selftest dir");

    let (_rx, _jh) = start_file_server(dir.clone(), port);
    for _ in 0..40 {
        if let Ok(mut s) = TcpStream::connect(("127.0.0.1", port)) {
            let _ = s.write_all(b"GET /api/ping HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
            let mut b = Vec::new();
            let _ = s.read_to_end(&mut b);
            if String::from_utf8_lossy(&b).contains("harmonynote") {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    let id = "selftest-media-0001";
    let jpg: Vec<u8> = b"\xff\xd8\xff".iter().copied().chain(vec![0x5a; 3 * 1024 * 1024]).collect();
    let note = serde_json::json!({
        "id": id, "type": 2, "title": "自检图片", "content": "", "caption": "",
        "mediaPath": format!("{}.jpg", id), "mediaMime": "image/jpeg",
        "version": 2, "deleted": false, "updatedAt": 1, "deviceId": "selftest", "history": []
    });
    let note_bytes = note.to_string().into_bytes();

    let mut ok = true;
    let (c, _) = req(port, "PUT", &format!("/api/files/{}.jpg", id), &jpg);
    println!("PUT 3MB jpg -> {}", c);
    ok &= c == 204;
    let (c, _) = req(port, "PUT", &format!("/api/files/{}.json", id), &note_bytes);
    println!("PUT json -> {}", c);
    ok &= c == 204;
    let (c, body) = req(port, "GET", &format!("/api/files/{}.jpg", id), &[]);
    println!("GET jpg -> {} size={} match={}", c, body.len(), body.len() == jpg.len());
    ok &= c == 200 && body.len() == jpg.len();
    let (c, body) = req(port, "GET", "/api/notes", &[]);
    let listed = String::from_utf8_lossy(&body);
    let has_media = listed.contains(&format!("{}.jpg", id));
    println!("GET /api/notes -> {} listedMedia={}", c, has_media);
    ok &= c == 200 && has_media;
    let mut stale = note.clone();
    stale["version"] = serde_json::json!(1);
    let (c, _) = req(port, "PUT", &format!("/api/files/{}.json", id), stale.to_string().as_bytes());
    println!("PUT stale version guard -> {}", c);
    ok &= c == 409;
    let (c, _) = req(port, "DELETE", &format!("/api/files/{}.json", id), &[]);
    println!("DELETE json -> {}", c);
    ok &= c == 204;
    let (c, _) = req(port, "GET", &format!("/api/files/{}.jpg", id), &[]);
    println!("GET companion jpg (expect 404) -> {}", c);
    ok &= c == 404;
    let (c, body) = req(port, "GET", "/api/tombstones", &[]);
    let tomb = String::from_utf8_lossy(&body).contains(id);
    println!("GET /api/tombstones -> {} hasId={}", c, tomb);
    ok &= c == 200 && tomb;

    let _ = std::fs::remove_dir_all(&dir);
    println!("SELF TEST {}", if ok { "PASSED" } else { "FAILED" });
    std::process::exit(if ok { 0 } else { 1 });
}

fn main() {
    if std::env::args().any(|a| a == "--self-test") {
        run_self_test();
    }
    if std::env::args().any(|a| a == "--hwcloud-probe") {
        hwcloud::probe_endpoint();
        std::process::exit(0);
    }
    if std::env::args().any(|a| a == "--browser-login-probe") {
        browser_login::probe_browser_channel();
        std::process::exit(0);
    }
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .setup(move |app| {
            // 防火墙规则由安装程序（NSIS 钩子）在提权状态下添加；
            // 若被安全软件拦截或使用绿色版，前端启动时会检测并弹窗请求 UAC 放行。
            let dir = app
                .path()
                .app_data_dir()
                .unwrap_or_else(|_| PathBuf::from("."))
                .join("notes");
            std::fs::create_dir_all(&dir).ok();

            eprintln!("setup: starting file server in {:?}", dir);
            let (_rx, _jh) = start_file_server(dir.clone(), PORT);
            eprintln!("setup: file server thread spawned");

            // 关键：ServiceDaemon 一旦 drop 就会注销服务，mDNS 广播随之消失。
            // 之前用局部变量接住，函数返回即被释放，所以手机永远发现不到电脑。
            if let Some(daemon) = advertise(PORT) {
                std::mem::forget(daemon); // 常驻进程生命周期
            } else {
                eprintln!("mDNS 广播未启动（未取到本机 IPv4），请用手机端「用IP同步」");
            }

            println!(
                "云记事文件服务已启动: http://{}:{}  笔记目录 {:?}",
                local_ipv4()
                    .map(|x| x.to_string())
                    .unwrap_or_else(|| "127.0.0.1".into()),
                PORT,
                dir
            );
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            notes_dir,
            open_notes_dir,
            open_external_url,
            list_notes,
            server_info,
            purge_trash,
            firewall_status,
            open_firewall,
            cred::save_credential,
            cred::load_credential,
            cred::has_credential,
            cred::clear_credential,
            cred::open_huawei_login,
            hwcloud::sync_huawei_notes
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
