// 用系统默认浏览器（Chromium 内核）打开华为官方登录页，并通过本地 CDP 通道
// 自动读取登录后的 CSRFToken/userId。只访问 cloud.huawei.com 的官方页面，
// 不接收账号密码、不读用户日常浏览器 Cookie 文件、不访问任何第三方服务。
use std::ffi::c_void;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;
use tauri::{Emitter, Manager};

use crate::cred;

const CDP_PORT: u16 = 18765;
const LOGIN_PAGE: &str = "https://cloud.huawei.com/#/home";

#[cfg(target_os = "windows")]
#[link(name = "advapi32")]
extern "system" {
    fn RegOpenKeyExW(
        h_key: *mut c_void,
        lp_sub_key: *const u16,
        ul_options: u32,
        sam_desired: u32,
        ph_result: *mut *mut c_void,
    ) -> i32;
    fn RegQueryValueExW(
        h_key: *mut c_void,
        lp_value_name: *const u16,
        lp_reserved: *mut u32,
        lp_type: *mut u32,
        lp_data: *mut u8,
        lpcb_data: *mut u32,
    ) -> i32;
    fn RegCloseKey(h_key: *mut c_void) -> i32;
}

fn wide(s: &str) -> Vec<u16> {
    std::ffi::OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn reg_read(h_key: *mut c_void, sub: &str, value: Option<&str>) -> Option<String> {
    #[cfg(target_os = "windows")]
    {
        const KEY_READ: u32 = 0x0002_0019;
        let mut opened: *mut c_void = std::ptr::null_mut();
        let rc = unsafe { RegOpenKeyExW(h_key, wide(sub).as_ptr(), 0, KEY_READ, &mut opened) };
        if rc != 0 || opened.is_null() {
            return None;
        }
        let name_wide = value.map(wide);
        let name = name_wide
            .as_ref()
            .map(|v| v.as_ptr())
            .unwrap_or(std::ptr::null());
        let mut kind: u32 = 0;
        let mut size: u32 = 0;
        let rc = unsafe {
            RegQueryValueExW(opened, name, std::ptr::null_mut(), &mut kind, std::ptr::null_mut(), &mut size)
        };
        if rc != 0 || size == 0 {
            unsafe { RegCloseKey(opened) };
            return None;
        }
        let mut buf = vec![0u8; size as usize + 2];
        let rc = unsafe {
            RegQueryValueExW(opened, name, std::ptr::null_mut(), &mut kind, buf.as_mut_ptr(), &mut size)
        };
        unsafe { RegCloseKey(opened) };
        if rc != 0 {
            return None;
        }
        let units: Vec<u16> = buf
            .chunks_exact(2)
            .take((size as usize) / 2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        Some(String::from_utf16_lossy(&units).trim_end_matches('\0').to_string())
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (h_key, sub, value);
        None
    }
}

/// 选择可用于本地调试通道的 Chromium 浏览器。
/// 实测 Turbo 不接受 --remote-debugging-port，故优先使用系统自带 Edge（支持标准 CDP），
/// 再回退 Chrome；均不存在时才尝试默认浏览器。
fn login_browser_exe() -> Option<PathBuf> {
    let candidates = [
        r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
        r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
        r"C:\Program Files\Google\Chrome\Application\chrome.exe",
        r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
    ];
    for c in candidates {
        let p = PathBuf::from(c);
        if p.exists() {
            return Some(p);
        }
    }
    #[cfg(target_os = "windows")]
    {
        const HKEY_CURRENT_USER: *mut c_void = 0x8000_0001 as *mut c_void;
        const HKEY_CLASSES_ROOT: *mut c_void = 0x8000_0000 as *mut c_void;
        if let Some(prog_id) = reg_read(
            HKEY_CURRENT_USER,
            r"Software\Microsoft\Windows\CurrentVersion\Explorer\FileExts\.html\UserChoice",
            Some("ProgId"),
        ) {
            let cmd_key = format!(r"{}\shell\open\command", prog_id);
            if let Some(cmd) = reg_read(HKEY_CLASSES_ROOT, &cmd_key, None) {
                let exe = extract_exe(&cmd);
                let p = PathBuf::from(&exe);
                if p.exists() {
                    return Some(p);
                }
            }
        }
    }
    None
}

fn extract_exe(cmd: &str) -> String {
    let s = cmd.trim();
    if let Some(rest) = s.strip_prefix('"') {
        if let Some(end) = rest.find('"') {
            return rest[..end].to_string();
        }
    }
    s.split_whitespace().next().unwrap_or("").to_string()
}

/// 启动独立的浏览器配置目录（不影响用户日常浏览器与登录态），带本地调试端口。
fn launch_browser(profile_dir: PathBuf) -> Result<Child, String> {
    let exe = login_browser_exe().ok_or("未找到可用于登录的 Edge / Chrome 浏览器")?;
    std::fs::create_dir_all(&profile_dir)
        .map_err(|e| format!("创建登录浏览器配置目录失败：{}", e))?;
    Command::new(&exe)
        .arg(format!("--remote-debugging-port={}", CDP_PORT))
        .arg(format!("--user-data-dir={}", profile_dir.to_string_lossy()))
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg("--window-size=1100,760")
        .arg(LOGIN_PAGE)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("启动默认浏览器失败：{}", e))
}

fn http_get_local(path: &str) -> Result<String, String> {
    let mut stream = TcpStream::connect(("127.0.0.1", CDP_PORT))
        .map_err(|e| format!("连接本地调试通道失败：{}", e))?;
    stream.set_read_timeout(Some(Duration::from_secs(3))).ok();
    let req = format!(
        "GET {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n",
        path, CDP_PORT
    );
    stream.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&chunk[..n]);
                if raw.windows(4).any(|w| w == b"\r\n\r\n") {
                    let text = String::from_utf8_lossy(&raw);
                    let head = text.split("\r\n\r\n").next().unwrap_or("");
                    let expected = head
                        .lines()
                        .find(|l| l.to_ascii_lowercase().starts_with("content-length:"))
                        .and_then(|l| l.split(':').nth(1))
                        .and_then(|v| v.trim().parse::<usize>().ok());
                    let body_len = text.split("\r\n\r\n").nth(1).unwrap_or("").len();
                    if let Some(len) = expected {
                        if body_len >= len {
                            break;
                        }
                    } else {
                        break;
                    }
                }
            }
            Err(_) => break,
        }
    }
    let text = String::from_utf8_lossy(&raw);
    let body = text.split("\r\n\r\n").nth(1).unwrap_or("");
    Ok(body.to_string())
}

fn ws_send_text(stream: &mut TcpStream, text: &str) -> Result<(), String> {
    let payload = text.as_bytes();
    let mut frame = vec![0x81u8];
    let mask = [0x3a, 0x7c, 0x91, 0x4e];
    if payload.len() < 126 {
        frame.push(0x80 | payload.len() as u8);
    } else if payload.len() < 65536 {
        frame.push(0x80 | 126);
        frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    } else {
        frame.push(0x80 | 127);
        frame.extend_from_slice(&(payload.len() as u64).to_be_bytes());
    }
    frame.extend_from_slice(&mask);
    for (i, b) in payload.iter().enumerate() {
        frame.push(b ^ mask[i % 4]);
    }
    stream.write_all(&frame).map_err(|e| e.to_string())
}

fn ws_read_text(stream: &mut TcpStream) -> Result<String, String> {
    loop {
        let mut hdr = [0u8; 2];
        stream.read_exact(&mut hdr).map_err(|e| e.to_string())?;
        let opcode = hdr[0] & 0x0f;
        let masked = (hdr[1] & 0x80) != 0;
        let mut len = (hdr[1] & 0x7f) as u64;
        if len == 126 {
            let mut b = [0u8; 2];
            stream.read_exact(&mut b).map_err(|e| e.to_string())?;
            len = u16::from_be_bytes(b) as u64;
        } else if len == 127 {
            let mut b = [0u8; 8];
            stream.read_exact(&mut b).map_err(|e| e.to_string())?;
            len = u64::from_be_bytes(b);
        }
        let mask = if masked {
            let mut m = [0u8; 4];
            stream.read_exact(&mut m).map_err(|e| e.to_string())?;
            Some(m)
        } else {
            None
        };
        let mut data = vec![0u8; len as usize];
        stream.read_exact(&mut data).map_err(|e| e.to_string())?;
        if let Some(m) = mask {
            for (i, b) in data.iter_mut().enumerate() {
                *b ^= m[i % 4];
            }
        }
        match opcode {
            0x1 => {
                return String::from_utf8(data).map_err(|e| e.to_string());
            }
            0x8 => return Err("浏览器调试通道已关闭".to_string()),
            0x9 => continue,
            _ => continue,
        }
    }
}

/// 通过本地 CDP 读取浏览器中 cloud.huawei.com 的会话；只取 CSRFToken 与 userId。
fn cdp_cookie_header() -> Result<String, String> {
    let list = http_get_local("/json/list")?;
    let targets: Value = serde_json::from_str(list.trim()).map_err(|e| e.to_string())?;
    let arr = targets.as_array().ok_or("调试通道未返回浏览器标签页")?;
    let target = arr
        .iter()
        .find(|t| t["type"] == "page" && t["url"].as_str().unwrap_or("").contains("cloud.huawei.com"))
        .or_else(|| arr.iter().find(|t| t["type"] == "page"))
        .ok_or("未找到登录标签页")?;
    let ws_url = target["webSocketDebuggerUrl"]
        .as_str()
        .ok_or("调试通道缺少 WebSocket 地址")?;
    let rest = ws_url
        .strip_prefix("ws://")
        .ok_or("调试通道地址格式不支持")?;
    let (host_port, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let mut stream = TcpStream::connect(host_port).map_err(|e| e.to_string())?;
    stream.set_read_timeout(Some(Duration::from_secs(4))).ok();
    let handshake = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n",
        path, host_port
    );
    stream.write_all(handshake.as_bytes()).map_err(|e| e.to_string())?;
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        stream.read_exact(&mut byte).map_err(|e| e.to_string())?;
        head.push(byte[0]);
        if head.ends_with(b"\r\n\r\n") {
            break;
        }
        if head.len() > 8192 {
            return Err("调试通道握手响应过长".to_string());
        }
    }
    let head_str = String::from_utf8_lossy(&head);
    if !head_str.starts_with("HTTP/1.1 101") {
        return Err("调试通道握手失败".to_string());
    }

    // 优先 Network.getAllCookies；若浏览器版本不支持则回退 Storage.getCookies
    let mut header = String::new();
    let deadline = Instant::now() + Duration::from_secs(8);
    for (id, method) in [(1i64, "Network.getAllCookies"), (2i64, "Storage.getCookies")] {
        if Instant::now() >= deadline {
            break;
        }
        ws_send_text(
            &mut stream,
            &format!("{{\"id\":{},\"method\":\"{}\"}}", id, method),
        )?;
        while Instant::now() < deadline {
            let msg = match ws_read_text(&mut stream) {
                Ok(m) => m,
                Err(_) => break,
            };
            let v: Value = match serde_json::from_str(&msg) {
                Ok(v) => v,
                Err(_) => continue,
            };
            if v.get("id").and_then(|x| x.as_i64()) != Some(id) {
                continue;
            }
            let cookies = v["result"]["cookies"]
                .as_array()
                .ok_or("调试通道未返回 Cookie")?;
            let mut csrf = String::new();
            let mut uid = String::new();
            let mut parts: Vec<String> = Vec::new();
            for c in cookies {
                let domain = c["domain"].as_str().unwrap_or("").to_ascii_lowercase();
                if !domain.ends_with("huawei.com") {
                    continue;
                }
                let name = c["name"].as_str().unwrap_or("");
                let value = c["value"].as_str().unwrap_or("");
                if name.is_empty() || value.is_empty() {
                    continue;
                }
                if name == "CSRFToken" {
                    csrf = value.to_string();
                } else if name == "userId" {
                    uid = value.to_string();
                }
                parts.push(format!("{}={}", name, value));
            }
                if !csrf.is_empty() && !uid.is_empty() {
                    // 只保存最小必要会话项，避免把不同子域的同名 Cookie 混拼进请求头
                    header = format!("CSRFToken={}; userId={}", csrf, uid);
                }
            break;
        }
        if !header.is_empty() {
            break;
        }
    }
    Ok(header)
}

/// 供前端轮询：尝试取浏览器会话，必须在官方页面上下文内真正调通备忘录接口才算成功。
pub fn poll_browser_session(app: &tauri::AppHandle, remember: bool) -> Result<bool, String> {
    let header = cdp_cookie_header()?;
    if header.is_empty() {
        return Ok(false);
    }
    let trace = uuid::Uuid::new_v4().simple().to_string();
    let body = format!("{{\"guids\":\"\",\"traceId\":\"{}\"}}", trace);
    let extra = [
        ("Content-Type", "application/json"),
        ("x-hw-trace-id", trace.as_str()),
        ("x-hw-client-mode", "frontend"),
        ("x-hw-os-brand", "Web"),
        ("x-hw-app-brand-id", "1"),
        ("x-hw-device-brand", "HUAWEI"),
        ("x-hw-device-category", "Web"),
        ("x-hw-device-manufacturer", "HUAWEI"),
        ("x-hw-device-type", "7"),
        ("x-hw-account-brand-id", "0"),
        ("x-hw-device-id", "web"),
        ("x-hw-framework-type", "0"),
    ];
    let (status, _, _) = cdp_fetch("POST", "/notepad/simplenote/query", Some(&body), &extra)?;
    if status != 200 {
        return Ok(false);
    }
    cred::store_session(app, header, remember)?;
    Ok(true)
}

/// 通过 CDP Browser.close 干净关闭专用浏览器（避免残留子进程）。
fn cdp_browser_close() {
    let Ok(raw) = http_get_local("/json/version") else { return };
    let Ok(v) = serde_json::from_str::<Value>(raw.trim()) else { return };
    let Some(ws_url) = v["webSocketDebuggerUrl"].as_str() else { return };
    let Some(rest) = ws_url.strip_prefix("ws://") else { return };
    let Some(i) = rest.find('/') else { return };
    let (host_port, path) = (&rest[..i], &rest[i..]);
    let Ok(mut stream) = TcpStream::connect(host_port) else { return };
    stream.set_read_timeout(Some(Duration::from_secs(2))).ok();
    let handshake = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n",
        path, host_port
    );
    if stream.write_all(handshake.as_bytes()).is_err() {
        return;
    }
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    for _ in 0..8192 {
        if stream.read_exact(&mut byte).is_err() {
            return;
        }
        head.push(byte[0]);
        if head.ends_with(b"\r\n\r\n") {
            break;
        }
    }
    if String::from_utf8_lossy(&head).starts_with("HTTP/1.1 101") {
        let _ = ws_send_text(&mut stream, r#"{"id":99,"method":"Browser.close"}"#);
    }
}

/// 本地自检：验证默认浏览器能否带调试通道启动、CDP 能否正常读取会话（不打印凭据内容）。
pub fn probe_browser_channel() {
    let profile = std::env::temp_dir().join("harmonynote-browser-probe");
    let _ = std::fs::remove_dir_all(&profile);
    let mut child = match launch_browser(profile.clone()) {
        Ok(c) => c,
        Err(e) => {
            println!("BROWSER LOGIN PROBE: launch failed {}", e);
            return;
        }
    };
    let mut channel_ok = false;
    for _ in 0..30 {
        std::thread::sleep(Duration::from_millis(500));
        if http_get_local("/json/list").is_ok() {
            channel_ok = true;
            break;
        }
    }
    if channel_ok {
        println!("BROWSER LOGIN PROBE: CDP channel OK");
        match cdp_cookie_header() {
            Ok(h) if !h.is_empty() => println!("BROWSER LOGIN PROBE: session found (not printed)"),
            Ok(_) => println!("BROWSER LOGIN PROBE: no logged-in session yet (expected)"),
            Err(e) => println!("BROWSER LOGIN PROBE: cookie read failed {}", e),
        }
    } else {
        println!("BROWSER LOGIN PROBE: CDP channel unavailable");
    }
    cdp_browser_close();
    let _ = child.kill();
    let _ = std::fs::remove_dir_all(&profile);
}

/// 登录成功后的浏览器保持打开，会话才不会被华为云网关注销；同步直接复用该页面。
static PROFILE_PATH: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

fn profile_dir() -> PathBuf {
    if let Ok(guard) = PROFILE_PATH.lock() {
        if let Some(p) = guard.as_ref() {
            return p.clone();
        }
    }
    PathBuf::from(std::env::var("APPDATA").unwrap_or_default())
        .join("com.harmonynote.desktop")
        .join("hwbrowser")
}

/// 确保本地官方页面浏览器可用；若未打开则用同一独立配置拉起。
pub fn ensure_browser() -> Result<(), String> {
    if http_get_local("/json/list").is_ok() {
        return Ok(());
    }
    let mut child = launch_browser(profile_dir())?;
    // 线程退出时不 kill，让浏览器保持可用
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    for _ in 0..40 {
        std::thread::sleep(Duration::from_millis(500));
        if http_get_local("/json/list").is_ok() {
            return Ok(());
        }
    }
    Err("无法打开官方登录页面，请点击「打开 cloud.huawei.com 官方登录」".to_string())
}

/// 连接本地 CDP 页面通道，等待目标页面就绪。
fn connect_page_ws(timeout_secs: u64) -> Result<TcpStream, String> {
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    let ws_url = loop {
        let arr: Value = serde_json::from_str(http_get_local("/json/list")?.trim())
            .map_err(|e| e.to_string())?;
        let target = arr
            .as_array()
            .and_then(|a| {
                a.iter()
                    .find(|t| {
                        t["type"] == "page"
                            && t["url"].as_str().unwrap_or("").contains("cloud.huawei.com")
                            && t["title"].as_str().unwrap_or("").len() > 0
                    })
                    .or_else(|| a.iter().find(|t| t["type"] == "page"))
            })
            .ok_or("未找到 cloud.huawei.com 页面")?;
        if let Some(u) = target["webSocketDebuggerUrl"].as_str() {
            break u.to_string();
        }
        if Instant::now() >= deadline {
            return Err("等待官方页面就绪超时".to_string());
        }
        std::thread::sleep(Duration::from_millis(300));
    };
    let rest = ws_url.strip_prefix("ws://").ok_or("调试通道地址格式不支持")?;
    let (host_port, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let mut stream = TcpStream::connect(host_port).map_err(|e| e.to_string())?;
    stream.set_read_timeout(Some(Duration::from_secs(180))).ok();
    let handshake = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n",
        path, host_port
    );
    stream.write_all(handshake.as_bytes()).map_err(|e| e.to_string())?;
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        stream.read_exact(&mut byte).map_err(|e| e.to_string())?;
        head.push(byte[0]);
        if head.ends_with(b"\r\n\r\n") {
            break;
        }
        if head.len() > 8192 {
            return Err("调试通道握手响应过长".to_string());
        }
    }
    if !String::from_utf8_lossy(&head).starts_with("HTTP/1.1 101") {
        return Err("调试通道握手失败".to_string());
    }
    Ok(stream)
}

#[cfg(test)]
pub(crate) fn b64_encode(data: &[u8]) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let n = (chunk[0] as u32) << 16
            | (chunk.get(1).copied().unwrap_or(0) as u32) << 8
            | (chunk.get(2).copied().unwrap_or(0) as u32);
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 { TABLE[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[(n & 63) as usize] as char } else { '=' });
    }
    out
}

pub(crate) fn b64_decode(s: &str) -> Result<Vec<u8>, String> {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let clean: Vec<u8> = s.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    let mut out = Vec::with_capacity(clean.len() * 3 / 4);
    let mut acc: u32 = 0;
    let mut bits: u32 = 0;
    for b in clean {
        if b == b'=' {
            break;
        }
        let v = TABLE.iter().position(|&x| x == b).ok_or("base64 解码失败")? as u32;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((acc >> bits) & 0xff) as u8);
        }
    }
    Ok(out)
}

// 同一线程内复用 CDP WebSocket，避免每条笔记都重新握手（78 条详情可显著提速）
thread_local! {
    static CDP_STREAM: std::cell::RefCell<Option<TcpStream>> = const { std::cell::RefCell::new(None) };
}

fn cdp_eval(stream: &mut TcpStream, expr: &str) -> Result<String, String> {
    ws_send_text(
        stream,
        &serde_json::json!({
            "id": 1,
            "method": "Runtime.evaluate",
            "params": {"expression": expr, "awaitPromise": true, "returnByValue": true}
        })
        .to_string(),
    )?;
    for _ in 0..64 {
        let msg = ws_read_text(stream)?;
        let v: Value = serde_json::from_str(&msg).map_err(|e| e.to_string())?;
        if v.get("id").and_then(|x| x.as_i64()) != Some(1) {
            continue;
        }
        return v["result"]["result"]["value"]
            .as_str()
            .map(|s| s.to_string())
            .ok_or("官方页面未返回请求结果".to_string());
    }
    Err("等待官方页面响应超时".to_string())
}

/// 在官方 cloud.huawei.com 页面上下文内发起同域请求。
/// 使用浏览器原生 Cookie 域/路径、CSRF 与 TLS 指纹，避免网关 402 拦截；
/// 所有数据只在本机与 cloud.huawei.com 之间流转。
pub fn cdp_fetch(
    method: &str,
    path: &str,
    body: Option<&str>,
    extra_headers: &[(&str, &str)],
) -> Result<(u32, Vec<u8>, Option<String>), String> {
    ensure_browser()?;
    let mut hdr_map = serde_json::Map::new();
    for (k, v) in extra_headers {
        hdr_map.insert((*k).to_string(), serde_json::json!(v));
    }
    let args = serde_json::json!({
        "method": method,
        "path": path,
        "body": body,
        "headers": hdr_map
    });
    let expr = format!(
        r#"(async()=>{{
          const a = {};
          const m = document.cookie.match(/(?:^|;\s*)CSRFToken=([^;]+)/);
          const csrf = m ? m[1] : '';
          const headers = Object.assign({{}}, a.headers);
          if (csrf) headers['csrftoken'] = csrf;
          const opt = {{method:a.method, credentials:'include', headers}};
          if (a.body !== null) opt.body = a.body;
          const r = await fetch(a.path, opt);
          const buf = new Uint8Array(await r.arrayBuffer());
          let bin = '';
          for (let i = 0; i < buf.length; i += 32768) {{
            bin += String.fromCharCode.apply(null, buf.subarray(i, i + 32768));
          }}
          return JSON.stringify({{status:r.status, csrf:r.headers.get('CSRFToken')||'', b64:btoa(bin)}});
        }})()"#,
        args.to_string()
    );
    let mut stream = CDP_STREAM
        .with(|c| c.borrow_mut().take())
        .map(Ok)
        .unwrap_or_else(|| connect_page_ws(20))?;
    let text = match cdp_eval(&mut stream, &expr) {
        Ok(t) => t,
        Err(e) => {
            // 复用的连接可能已过期，重连一次再试
            let mut fresh = connect_page_ws(20).map_err(|_| e)?;
            let t = cdp_eval(&mut fresh, &expr)?;
            CDP_STREAM.with(|c| *c.borrow_mut() = Some(fresh));
            return parse_cdp_result(&t);
        }
    };
    CDP_STREAM.with(|c| *c.borrow_mut() = Some(stream));
    parse_cdp_result(&text)
}

fn parse_cdp_result(text: &str) -> Result<(u32, Vec<u8>, Option<String>), String> {
    let r: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let status = r["status"].as_u64().unwrap_or(0) as u32;
    let csrf = r["csrf"].as_str().unwrap_or("").to_string();
    let data = b64_decode(r["b64"].as_str().unwrap_or(""))?;
    Ok((status, data, if csrf.is_empty() { None } else { Some(csrf) }))
}

/// 拉起默认浏览器打开官方登录页；后台每 1.5s 通过本地 CDP 自动取会话并验证接口。
pub fn open_browser_login(app: tauri::AppHandle, remember: bool) -> Result<(), String> {
    let profile = app
        .path()
        .app_data_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join("hwbrowser");
    if let Ok(mut guard) = PROFILE_PATH.lock() {
        *guard = Some(profile.clone());
    }
    // 已有登录窗口时先关闭，避免两个实例争用同一调试端口
    cdp_browser_close();
    let mut child = launch_browser(profile)?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });

    std::thread::spawn(move || {
        let mut ok = false;
        for _ in 0..600 {
            std::thread::sleep(Duration::from_millis(1500));
            match poll_browser_session(&app, remember) {
                Ok(true) => {
                    ok = true;
                    break;
                }
                _ => continue,
            }
        }
        if ok {
            // 不关闭官方页面：关闭会使华为云会话失效，后续同步将被网关拒绝
            let _ = app.emit("huawei-login-done", "登录成功，会话已在官方页面确认并加密保存；请保持该浏览器窗口打开，手动点击「立即同步华为云备忘录」，同步完成后再关闭窗口");
        } else {
            let _ = app.emit("huawei-login-done", "登录超时，可重新打开官方页面登录");
        }
    });
    Ok(())
}
