// 华为云空间备忘录「本地下行同步」：仅访问 cloud.huawei.com 官方域名，
// 请求由官方登录页面上下文（本地 CDP）发出，凭据只来自本机浏览器会话，
// 不落明文、不写日志、不上传第三方。当前仅实现下行；本地删除不回写云端。
use std::collections::HashSet;
use std::path::Path;

use serde_json::{json, Value};
use tauri::{Emitter, Manager};
use uuid::Uuid;

use crate::browser_login;
use crate::cred;

struct HttpResp {
    status: u32,
    body: Vec<u8>,
    csrf: Option<String>,
}

/// 在官方 cloud.huawei.com 页面上下文内发请求；path 必须以 / 开头，不含 host。
fn https_request(
    method: &str,
    path: &str,
    _cookie: &str,
    extra_headers: &[(&str, &str)],
    body: &[u8],
) -> Result<HttpResp, String> {
    let body_str = if body.is_empty() {
        None
    } else {
        Some(String::from_utf8_lossy(body).to_string())
    };
    let (status, data, csrf) = browser_login::cdp_fetch(method, path, body_str.as_deref(), extra_headers)?;
    Ok(HttpResp { status, body: data, csrf })
}

fn cookie_value(cookie: &str, name: &str) -> String {
    for part in cookie.split(';') {
        let p = part.trim();
        if let Some((k, v)) = p.split_once('=') {
            if k.trim() == name {
                return v.trim().to_string();
            }
        }
    }
    String::new()
}

fn make_trace() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let rand: String = (0..8)
        .map(|_| (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos() % 9 + 1).to_string())
        .collect();
    format!("03133_02_{}_{}", secs, rand)
}

fn set_cookie_value(cookie: &mut String, name: &str, value: &str) {
    let mut parts: Vec<String> = cookie
        .split(';')
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .collect();
    let prefix = format!("{}=", name);
    if let Some(p) = parts.iter_mut().find(|p| p.starts_with(&prefix)) {
        *p = format!("{}{}", prefix, value);
    } else {
        parts.push(format!("{}{}", prefix, value));
    }
    *cookie = parts.join("; ");
}

fn post_json(path: &str, cookie: &mut String, payload: &Value) -> Result<Value, String> {
    let trace = payload
        .get("traceId")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let trace = if trace.is_empty() { Uuid::new_v4().simple().to_string() } else { trace };
    let mut body = payload.clone();
    if let Some(obj) = body.as_object_mut() {
        obj.insert("traceId".to_string(), json!(trace));
    }
    let csrf = cookie_value(cookie, "CSRFToken");
    let extra = [
        ("Content-Type", "application/json"),
        ("csrftoken", csrf.as_str()),
        ("x-hw-trace-id", trace.as_str()),
        ("x-hw-account-brand-id", "0"),
        ("x-hw-device-id", "web"),
        ("x-hw-framework-type", "0"),
    ];
    let resp = https_request("POST", path, cookie, &extra, body.to_string().as_bytes())?;
    if let Some(new_csrf) = resp.csrf {
        if !new_csrf.is_empty() {
            set_cookie_value(cookie, "CSRFToken", &new_csrf);
        }
    }
    if resp.status != 200 {
        return Err(format!(
            "华为云返回 HTTP {} @ {}（官方页面会话未生效或已失效，请保持登录窗口打开并重新点击官方登录）",
            resp.status, path
        ));
    }
    let txt = String::from_utf8_lossy(&resp.body);
    let v: Value = serde_json::from_str(&txt).map_err(|_| format!("非 JSON 响应 @ {}", path))?;
    if let Some(code) = v.get("Result").and_then(|r| r.get("code")).and_then(|c| c.as_str()) {
        if !code.is_empty() && code != "0" && code != "200" {
            return Err(format!("业务错误 code={}", code));
        }
    }
    Ok(v)
}

fn load_data(item: &Value) -> Value {
    if let Some(s) = item.get("data").and_then(|d| d.as_str()) {
        serde_json::from_str(s).unwrap_or(json!({}))
    } else {
        item.get("data").cloned().unwrap_or(json!({}))
    }
}

/// 解码华为云富文本里的 HTML 实体（含 &#22914; / &#x4e2d; 数字实体）。
fn decode_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'&' {
            if let Some(semi) = s[i..].find(';') {
                let ent = &s[i + 1..i + semi];
                let ch = if let Some(hex) = ent.strip_prefix("#x").or_else(|| ent.strip_prefix("#X")) {
                    u32::from_str_radix(hex, 16).ok().and_then(char::from_u32)
                } else if let Some(dec) = ent.strip_prefix('#') {
                    dec.parse::<u32>().ok().and_then(char::from_u32)
                } else {
                    match ent {
                        "amp" => Some('&'),
                        "lt" => Some('<'),
                        "gt" => Some('>'),
                        "quot" => Some('"'),
                        "apos" => Some('\''),
                        "nbsp" => Some(' '),
                        _ => None,
                    }
                };
                if let Some(c) = ch {
                    out.push(if c == '\u{00a0}' { ' ' } else { c });
                    i += semi + 1;
                    continue;
                }
            }
        }
        let c = s[i..].chars().next().unwrap();
        out.push(c);
        i += c.len_utf8();
    }
    out
}

fn nested_json(v: Option<&Value>) -> Option<Value> {
    match v {
        Some(Value::String(s)) => serde_json::from_str(s).ok(),
        Some(Value::Object(_)) => v.cloned(),
        _ => None,
    }
}

/// 列表接口里 `item.data` 经 load_data 解析后得到的就是 summary 对象本身
/// （data8 / data5 / data6 直接挂在它下面）；兼容测试里再包一层 `data` 的写法。
fn summary_obj(summary: &Value) -> Value {
    nested_json(summary.get("data")).unwrap_or_else(|| summary.clone())
}

/// 直接添加的网页链接卡片：链接藏在 summary.data8 的嵌套 JSON 中
/// （data8.data6 是 URL，data8.data10.data1 是描述/digest）。
fn link_extra(summary: &Value) -> (String, String) {
    let sd = summary_obj(summary);
    let d8 = nested_json(sd.get("data8")).unwrap_or(Value::Null);
    let url = d8
        .get("data6")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    if !url.starts_with("http") {
        return (String::new(), String::new());
    }
    let d10 = nested_json(d8.get("data10")).unwrap_or(Value::Null);
    let raw = d10
        .get("data1")
        .or_else(|| d10.get("digest"))
        .and_then(|x| x.as_str())
        .unwrap_or("");
    // 过滤华为云对空网页自动生成的无用 AI 摘要
    let desc = if raw.contains("原文未提供具体内容") || raw.contains("抱歉无法按照您的要求执行") {
        String::new()
    } else {
        decode_entities(raw.trim()).trim().to_string()
    };
    (url, desc)
}

/// 华为云手写/图片笔记：详情 content.mContentData5 内嵌整页笔迹渲染图（data:image/webp;base64,...）。
/// 直接落盘为图片笔记，双端都能原样查看手写笔迹（含颜色/粗细），无需依赖附件签名下载。
fn embedded_image(content: &Value) -> Option<(String, String, Vec<u8>)> {
    let raw = content
        .get("mContentData5")
        .and_then(|x| x.as_str())
        .unwrap_or("");
    if !raw.starts_with("data:image/") {
        return None;
    }
    let (head, b64) = raw.split_once(',')?;
    let (ext, mime) = if head.contains("webp") {
        ("webp", "image/webp")
    } else if head.contains("png") {
        ("png", "image/png")
    } else if head.contains("gif") {
        ("gif", "image/gif")
    } else {
        ("jpg", "image/jpeg")
    };
    let blob = crate::browser_login::b64_decode(b64).ok()?;
    if blob.len() < 32 {
        return None;
    }
    Some((ext.to_string(), mime.to_string(), blob))
}

/// 列表摘要中是否含手写/图片块（data5.data3 里 mType 1/2），用于判断是否必须重拉图片笔记
fn has_handwriting_blocks(summary: &Value) -> bool {
    summary_block_types(summary)
        .iter()
        .any(|t| t == "1" || t == "2")
}

/// 是否含手写笔迹块（mType 1），用于标注「手写笔迹」附言
fn has_ink_blocks(summary: &Value) -> bool {
    summary_block_types(summary).iter().any(|t| t == "1")
}

fn summary_block_types(summary: &Value) -> Vec<String> {
    let sd = summary_obj(summary);
    let d5 = nested_json(sd.get("data5")).unwrap_or(Value::Null);
    let blocks = nested_json(d5.get("data3")).unwrap_or(Value::Null);
    let arr = match blocks.as_array() {
        Some(a) => a,
        None => return Vec::new(),
    };
    arr.iter()
        .filter_map(|b| {
            b.get("mType")
                .and_then(|x| x.as_str().map(|s| s.to_string()).or_else(|| x.as_i64().map(|n| n.to_string())))
        })
        .collect()
}

/// 过滤旧 Android 备份迁移留下的本地路径行（如 /data/data/com.example.android.notepad/images/...）
fn clean_body(text: &str) -> String {
    text.lines()
        .filter(|l| {
            let t = l.trim();
            !t.is_empty()
                && !t.contains("/data/data/")
                && !t.contains("com.example.android.notepad")
        })
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

fn text_from_content(content: &Value) -> String {
    let raw = content
        .get("html_content")
        .or_else(|| content.get("content"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    // 华为备忘录的 html_content 使用十进制数字实体编码中文，需先完整解码再去标签
    let unescaped = decode_entities(&raw);
    let mut out = String::new();
    let bytes = unescaped.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            let end = unescaped[i..].find('>').map(|p| i + p + 1).unwrap_or(bytes.len());
            let tag = &unescaped[i..end];
            if tag.starts_with("</element") || tag.starts_with("</p") || tag.starts_with("<br") {
                out.push('\n');
            }
            i = end;
        } else {
            let ch = unescaped[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out.lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

/// 确定性映射：华为云 guid -> 云记事 UUID 形状 id（不依赖外部加密库）
fn guid_to_id(guid: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in guid.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x1000_0000_01b3);
    }
    let mut h2: u64 = h ^ 0x9e37_79b9_7f4a_7c15;
    h2 = h2.wrapping_mul(0x1000_0000_01b3);
    let hex = format!("{:016x}{:016x}", h, h2);
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

fn read_json(path: &Path) -> Value {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or(json!({}))
}

fn write_json(path: &Path, v: &Value) -> Result<(), String> {
    std::fs::write(path, v.to_string()).map_err(|e| e.to_string())
}

/// 华为云附件路径必须对所有非 unreserved 字符做百分号编码（连 `/` 也编成 %2F），
/// 否则 preProcess 签名的 URL 与实际 GET 的 URL 不一致，必然 404。
fn percent_encode_all(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.' || b == b'~' {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

/// 按文件头魔数判断真实媒体类型；华为云附件的 usage 后缀常与实际格式不符
/// （实测 .png 附件实际是 JPEG），因此以二进制头为准。
fn sniff_media(blob: &[u8], usage: &str) -> (String, String, i64) {
    let u = usage.to_lowercase();
    if blob.starts_with(&[0xFF, 0xD8, 0xFF]) {
        ("jpg".into(), "image/jpeg".into(), 2)
    } else if blob.starts_with(b"\x89PNG\r\n\x1a\n") {
        ("png".into(), "image/png".into(), 2)
    } else if blob.starts_with(b"RIFF") && blob.get(8..12) == Some(b"WEBP") {
        ("webp".into(), "image/webp".into(), 2)
    } else if blob.starts_with(b"GIF87a") || blob.starts_with(b"GIF89a") {
        ("gif".into(), "image/gif".into(), 2)
    } else if blob.starts_with(b"RIFF") && blob.get(8..12) == Some(b"WAVE") {
        ("wav".into(), "audio/wav".into(), 3)
    } else if blob.starts_with(b"ID3") || blob.starts_with(&[0xFF, 0xFB]) || blob.starts_with(&[0xFF, 0xF3]) {
        ("mp3".into(), "audio/mpeg".into(), 3)
    } else if blob.get(4..8) == Some(b"ftyp") {
        ("m4a".into(), "audio/mp4".into(), 3)
    } else if blob.starts_with(b"#!AMR") {
        ("amr".into(), "audio/amr".into(), 3)
    } else if u.contains("wav") || u.contains("m4a") || u.contains("mp3") || u.contains("amr") || u.contains("audio") {
        ("wav".into(), "audio/wav".into(), 3)
    } else if u.contains("png") {
        ("png".into(), "image/png".into(), 2)
    } else if u.contains("webp") {
        ("webp".into(), "image/webp".into(), 2)
    } else {
        ("jpg".into(), "image/jpeg".into(), 2)
    }
}

/// 下载单个附件（需 preProcess 换取 timeStamp）；raw_path 为 /v2/dataSync/... 原始路径
fn download_asset(cookie: &mut String, raw_path: &str) -> Result<Vec<u8>, String> {
    let file_path = format!("/proxy/v1/download/{}", percent_encode_all(raw_path));
    let trace = make_trace();
    let payload = json!({
        "needToSignUrl": file_path,
        "httpMethod": "GET",
        "generateSignFlag": true,
        "traceId": trace
    });
    let pre_csrf = cookie_value(cookie, "CSRFToken");
    let pre_uid = cookie_value(cookie, "userId");
    let extra = [
        ("Content-Type", "application/json"),
        ("csrftoken", pre_csrf.as_str()),
        ("userid", pre_uid.as_str()),
        ("x-hw-trace-id", trace.as_str()),
        ("x-hw-account-brand-id", "0"),
        ("x-hw-device-id", "web"),
        ("x-hw-framework-type", "0"),
    ];
    let resp = https_request(
        "POST",
        "/proxyserver/driveFileProxy/preProcess",
        cookie,
        &extra,
        payload.to_string().as_bytes(),
    )?;
    if let Some(new_csrf) = resp.csrf {
        if !new_csrf.is_empty() {
            set_cookie_value(cookie, "CSRFToken", &new_csrf);
        }
    }
    if resp.status != 200 {
        return Err(format!("签名 HTTP {}", resp.status));
    }
    let v: Value = serde_json::from_slice(&resp.body).map_err(|_| "签名响应解析失败".to_string())?;
    let ts = v
        .get("requestTimeStamp")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    if ts.is_empty() {
        return Err("签名服务未返回时间戳".to_string());
    }
    let get_path = format!("{}?timeStamp={}", file_path, ts);
    let get_trace = make_trace();
    let get_extra = [("x-hw-trace-id", get_trace.as_str())];
    let r = https_request("GET", &get_path, cookie, &get_extra, &[])?;
    if r.status != 200 {
        return Err(format!("附件 HTTP {}", r.status));
    }
    Ok(r.body)
}

/// 华为云备忘录下行同步（仅本机写入 notes 目录）。
/// 放到后台阻塞线程执行，避免 78 条详情逐条请求时卡住 Tauri 主线程导致「程序未响应」。
#[tauri::command]
pub async fn sync_huawei_notes(app: tauri::AppHandle) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || sync_huawei_notes_blocking(&app))
        .await
        .map_err(|e| format!("同步任务异常：{}", e))?
}

/// 云端列表是否足以作为「全量删除比对」依据。
/// 防止接口临时返回空/残缺列表时误删本机所有云端副本。
fn safe_to_delete_cloud_gaps(items_len: usize, prev_count: usize) -> bool {
    if prev_count == 0 {
        return false;
    }
    items_len > 0 && items_len * 5 >= prev_count
}

/// 找出「上次同步存在、本次云端列表已消失」的 guid。
fn missing_cloud_guids(map: &Value, cloud_guids: &HashSet<String>) -> Vec<String> {
    map.get("guid_to_id")
        .and_then(|x| x.as_object())
        .map(|obj| {
            obj.keys()
                .filter(|g| !cloud_guids.contains(*g))
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

fn sync_huawei_notes_blocking(app: &tauri::AppHandle) -> Result<String, String> {
    let mut cookie = cred::session_cookie()
        .ok_or("尚未登录华为云空间，请先点击「打开 cloud.huawei.com 官方登录」")?;
    let dir = app
        .path()
        .app_data_dir()
        .unwrap_or_else(|_| std::path::PathBuf::from("."))
        .join("notes");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let map_path = dir.join("_hwcloud_map.json");
    let mut map = read_json(&map_path);
    if map.get("guid_to_id").is_none() {
        map["guid_to_id"] = json!({});
    }
    if map.get("etag").is_none() {
        map["etag"] = json!({});
    }

    let _ = app.emit("huawei-sync-progress", "正在读取华为云备忘录列表…");
    // 1) 全量列表（1 请求），按 etag/modified 对比只拉变化详情
    let list = post_json(
        "/notepad/simplenote/query",
        &mut cookie,
        &json!({"guids": "", "traceId": Uuid::new_v4().simple().to_string()}),
    )?;
    let start_cursor = list.get("startCursor").and_then(|v| v.as_str()).unwrap_or("").to_string();
    // 列表是删除比对的唯一依据：结构缺失时直接中止，绝不按空列表处理。
    let items = list
        .get("rspInfo")
        .and_then(|r| r.get("noteList"))
        .and_then(|n| n.as_array())
        .ok_or("华为云列表响应缺少 noteList，已中止同步以避免误删")?
        .clone();

    // 2) 分类标签
    let mut tags: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    if let Ok(tag_data) = post_json(
        "/notepad/notetag/query",
        &mut cookie,
        &json!({"traceId": Uuid::new_v4().simple().to_string()}),
    ) {
        if let Some(list) = tag_data.get("rspInfo").and_then(|r| r.get("backLoglist")).and_then(|x| x.as_array()) {
            for it in list {
                let d = load_data(it);
                let c = if d.get("content").map(|v| v.is_object()).unwrap_or(false) {
                    d.get("content").unwrap()
                } else {
                    &d
                };
                let g = c.get("guid").or_else(|| it.get("guid")).and_then(|x| x.as_str()).unwrap_or("");
                let name = c.get("name").and_then(|x| x.as_str()).unwrap_or("");
                if !g.is_empty() && !name.is_empty() {
                    tags.insert(g.to_string(), name.to_string());
                }
            }
        }
    }

    let mut created = 0usize;
    let mut updated = 0usize;
    let mut skipped = 0usize;
    let mut failed = 0usize;
    let mut new_groups: Vec<String> = Vec::new();

    let mut cloud_guids: HashSet<String> = HashSet::new();
    let total = items.len();
    for (idx, item) in items.iter().enumerate() {
        if idx % 3 == 0 || idx + 1 == total {
            let _ = app.emit("huawei-sync-progress", format!("正在同步 {}/{} …", idx + 1, total));
        }
        let summary = load_data(item);
        let guid = summary
            .get("guid")
            .or_else(|| item.get("guid"))
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        if guid.is_empty() {
            continue;
        }
        cloud_guids.insert(guid.clone());
        let note_id = guid_to_id(&guid);
        let kind = item.get("kind").and_then(|x| x.as_str()).unwrap_or("newnote").to_string();
        // 华为云毫秒时间戳；仅当本地笔记也保存了相同时间戳时才跳过，
        // 这样旧版误写成「拉取时间」的笔记会在本次同步自动修复。
        let stamp = summary
            .get("modified")
            .or_else(|| summary.get("modifyTime"))
            .and_then(|x| x.as_i64())
            .or_else(|| summary.get("created").and_then(|x| x.as_i64()))
            .unwrap_or(0);
        let old_stamp = map["etag"].get(&guid).and_then(|x| x.as_i64()).unwrap_or(-1);
        let hw_blocks = has_handwriting_blocks(&summary);
        let has_attachment = summary
            .get("has_attachment")
            .and_then(|x| x.as_i64().or_else(|| x.as_bool().map(|b| b as i64)))
            .unwrap_or(0)
            != 0
            || !summary
                .get("first_attach_name")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .is_empty();
        if old_stamp == stamp && old_stamp >= 0 {
            let local = read_json(&dir.join(format!("{}.json", note_id)));
            let local_content = local.get("content").and_then(|x| x.as_str()).unwrap_or("");
            let local_media_ok = !(hw_blocks || has_attachment)
                || (matches!(local.get("type").and_then(|x| x.as_i64()), Some(2) | Some(3))
                    && local
                        .get("mediaPath")
                        .and_then(|x| x.as_str())
                        .map(|mp| dir.join(mp).exists())
                        .unwrap_or(false));
            let local_body_ok = !local_content.contains("/data/data/")
                && !local_content.contains("com.example.android.notepad");
            let local_ok = local.get("updatedAt").and_then(|x| x.as_i64()) == Some(stamp)
                && local_media_ok
                && local_body_ok
                && !(link_extra(&summary).0.starts_with("http")
                    && !local_content.contains("链接："));
            if local_ok {
                skipped += 1;
                continue;
            }
        }
        let detail = match post_json(
            "/notepad/note/query",
            &mut cookie,
            &json!({
                "ctagNoteInfo": "", "startCursor": start_cursor,
                "guid": guid, "kind": kind,
                "traceId": Uuid::new_v4().simple().to_string()
            }),
        ) {
            Ok(d) => d,
            Err(_) => {
                failed += 1;
                continue;
            }
        };
        let drsp = detail.get("rspInfo").unwrap_or(&Value::Null);
        let ddetail = load_data(&json!({"data": drsp.get("data")}));
        let content = if ddetail.get("content").map(|v| v.is_object()).unwrap_or(false) {
            ddetail.get("content").unwrap()
        } else {
            &ddetail
        };
        let raw_title = summary
            .get("title")
            .or_else(|| content.get("title"))
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        let title = decode_entities(raw_title.lines().next().unwrap_or("")).trim().to_string();
        let html_text = text_from_content(content);
        let text = if !html_text.is_empty() {
            html_text
        } else if let Some((_, rest)) = raw_title.split_once('\n') {
            decode_entities(rest).trim().to_string()
        } else {
            String::new()
        };
        // 网页链接卡片补全描述与 URL
        let (url, desc) = link_extra(&summary);
        let text = if url.is_empty() {
            text
        } else {
            let mut parts: Vec<String> = Vec::new();
            if !desc.is_empty() {
                parts.push(desc);
            }
            if !text.is_empty() {
                parts.push(text);
            }
            parts.push(format!("链接：{}", url));
            parts.join("\n")
        };
        let path = dir.join(format!("{}.json", note_id));
        let existing = if path.exists() {
            read_json(&path)
        } else {
            json!({})
        };
        let version = existing.get("version").and_then(|v| v.as_i64()).unwrap_or(0) + 1;
        let tag_id = summary.get("tag_id").and_then(|x| x.as_str()).unwrap_or("");
        let group = tags.get(tag_id).cloned().unwrap_or_default();
        if !group.is_empty() && !new_groups.contains(&group) {
            new_groups.push(group.clone());
        }

        // 优先下载附件原图/原音频（真高清）；路径必须整体百分号编码，
        // 文件类型按魔数判定（华为云 usage 后缀常与真实格式不符）。
        let mut note_type = 0i64;
        let mut media_path = String::new();
        let mut media_mime = String::new();
        if let Some(atts) = drsp.get("attachments").and_then(|x| x.as_array()) {
            for att in atts.iter().take(3) {
                let asset_id = att.get("assetId").and_then(|x| x.as_str()).unwrap_or("");
                let version_id = att.get("versionId").and_then(|x| x.as_str()).unwrap_or("");
                let usage = att.get("usage").or_else(|| att.get("name")).and_then(|x| x.as_str()).unwrap_or("");
                let u = usage.to_lowercase();
                let is_media = u.contains("wav") || u.contains("m4a") || u.contains("mp3")
                    || u.contains("amr") || u.contains("audio") || u.contains("jpg")
                    || u.contains("jpeg") || u.contains("png") || u.contains("webp")
                    || u.contains("gif");
                if !is_media || asset_id.is_empty() || version_id.is_empty() {
                    continue;
                }
                let raw_path = format!(
                    "/v2/dataSync/callback/v1/1001/kind/{}/record/{}/assets/{}/revisions/{}",
                    kind, guid, asset_id, version_id
                );
                if let Ok(blob) = download_asset(&mut cookie, &raw_path) {
                    let (ext, mime, ntype) = sniff_media(&blob, usage);
                    let mp = format!("{}.{}", note_id, ext);
                    if std::fs::write(dir.join(&mp), blob).is_ok() {
                        media_path = mp;
                        media_mime = mime;
                        note_type = ntype;
                        break;
                    }
                }
            }
        }
        // 附件签名不可用时，退回详情内嵌的整页 WebP 渲染图（手写笔迹尤其依赖此通道）
        if media_path.is_empty() {
            if let Some((ext, mime, blob)) = embedded_image(content) {
                let mp = format!("{}.{}", note_id, ext);
                if std::fs::write(dir.join(&mp), blob).is_ok() {
                    media_path = mp;
                    media_mime = mime;
                    note_type = 2;
                }
            }
        }
        // 清理旧版遗留的同 id 其他扩展名媒体，避免 LAN 推送多余文件
        if !media_path.is_empty() {
            for ext in ["jpg", "jpeg", "png", "gif", "webp", "wav", "m4a", "mp3", "amr"] {
                let old = format!("{}.{}", note_id, ext);
                if old != media_path {
                    let _ = std::fs::remove_file(dir.join(&old));
                }
            }
        }

        let text = if !media_path.is_empty() && has_ink_blocks(&summary) {
            let mut s = "✍️ 手写笔迹（华为云原图，双端可查看）".to_string();
            if !url.is_empty() {
                s.push_str(&format!("\n链接：{}", url));
            }
            s
        } else {
            clean_body(&text)
        };
        let final_title = if title.is_empty() { "未命名".to_string() } else { title };
        let updated_at = if stamp > 0 { stamp } else { Date::now_ms() };
        let note = json!({
            "id": note_id,
            "type": note_type,
            "title": final_title,
            "content": text,
            "caption": text,
            "mediaPath": media_path,
            "mediaMime": media_mime,
            "durationMs": 0,
            "pages": [],
            "inkPath": "",
            "updatedAt": updated_at,
            "deviceId": "huawei-cloud",
            "source": "huawei-cloud",
            "version": version,
            "deleted": false,
            "group": group,
            "history": [{
                "t": updated_at, "act": "edit",
                "detail": "同步自华为云备忘录", "dev": "huawei-cloud"
            }]
        });
        if let Err(_) = write_json(&path, &note) {
            failed += 1;
            continue;
        }
        map["guid_to_id"][&guid] = json!(note_id);
        map["etag"][&guid] = json!(stamp);
        if existing.get("id").is_none() {
            created += 1;
        } else {
            updated += 1;
        }
    }

    // 3) 云端已删除的条目：只清理映射表内来源于华为云的本地副本，
    //    本机自建笔记不在 guid_to_id 中，不会被误删；同时写墓碑让手机端 LAN 同步跟进。
    let prev_count = map["guid_to_id"].as_object().map(|o| o.len()).unwrap_or(0);
    let mut deleted_cloud = 0usize;
    let mut protected_local = 0usize;
    let mut delete_guard = false;
    if safe_to_delete_cloud_gaps(items.len(), prev_count) {
        let gaps = missing_cloud_guids(&map, &cloud_guids);
        if !gaps.is_empty() {
            let _ = app.emit("huawei-sync-progress", format!("清理云端已删除 {} 条…", gaps.len()));
        }
        for guid in gaps {
            let nid = map["guid_to_id"].get(&guid).and_then(|x| x.as_str()).unwrap_or("").to_string();
            if !nid.is_empty() && crate::safe_name(&nid) {
                let json_path = dir.join(format!("{}.json", nid));
                let bytes = std::fs::read(&json_path).ok();
                // 二次校验：即便映射表残留，也只删明确来源于华为云的笔记，
                // 云记事自身创建的笔记（source=local / deviceId=windows-pc|ohos-*）绝不触碰。
                let is_cloud = bytes.as_deref()
                    .and_then(|b| serde_json::from_slice::<Value>(b).ok())
                    .map(|v| crate::note_source(&v) == "huawei-cloud")
                    .unwrap_or(false);
                if json_path.exists() {
                    if is_cloud && std::fs::remove_file(&json_path).is_ok() {
                        crate::remove_note_companions(&dir, &nid, bytes.as_deref());
                        crate::add_tomb(&dir, &nid);
                        deleted_cloud += 1;
                    } else if !is_cloud {
                        protected_local += 1;
                    }
                }
            }
            if let Some(o) = map["guid_to_id"].as_object_mut() {
                o.remove(&guid);
            }
            if let Some(o) = map["etag"].as_object_mut() {
                o.remove(&guid);
            }
        }
        map["last_cloud_count"] = json!(items.len());
    } else if prev_count > 0 {
        delete_guard = true;
    }

    if !new_groups.is_empty() {
        let gp = dir.join("_groups.json");
        let mut gf = read_json(&gp);
        let mut arr: Vec<String> = gf
            .get("groups")
            .and_then(|x| x.as_array())
            .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect())
            .unwrap_or_default();
        for g in new_groups {
            if !arr.contains(&g) {
                arr.push(g);
            }
        }
        gf["groups"] = json!(arr);
        let _ = write_json(&gp, &gf);
    }
    let _ = write_json(&map_path, &map);
    cred::refresh_session_cookie(cookie);

    let guard_tip = if delete_guard {
        "；云端清单异常偏少，已跳过删除保护"
    } else {
        ""
    };
    let protect_tip = if protected_local > 0 {
        format!("；保护本机自建 {} 条", protected_local)
    } else {
        String::new()
    };
    Ok(format!(
        "华为云备忘录下行完成：新增 {} 条 / 更新 {} 条 / 未变化 {} 条 / 云端已删除 {} 条 / 失败 {} 条{}{}；仅写入本机，未改动云端。现在可以关闭官方登录窗口了。",
        created, updated, skipped, deleted_cloud, failed, guard_tip, protect_tip
    ))
}

/// 仅自检：同步请求走官方页面上下文，不再构造占位 Cookie 发起外部请求。
pub fn probe_endpoint() {
    println!("HWCloud probe: official browser context channel ready (no synthetic request)");
}

struct Date;
impl Date {
    fn now_ms() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guid_mapping_is_stable_uuid() {
        let a = guid_to_id("Fg3slva35Sf8Halkr7cZDi5ZSR_lJ-p5_");
        let b = guid_to_id("Fg3slva35Sf8Halkr7cZDi5ZSR_lJ-p5_");
        assert_eq!(a, b);
        assert_eq!(a.len(), 36);
        assert_eq!(a.matches('-').count(), 4);
        assert_ne!(a, guid_to_id("another-guid"));
    }

    #[test]
    fn html_text_extraction() {
        let v = json!({"html_content": "<note><element type=\"Text\">第一行</element><element type=\"Text\">第二行 &amp; 更多</element></note>"});
        assert_eq!(text_from_content(&v), "第一行\n第二行 & 更多");
        let v2 = json!({"html_content": "<note><element type=\"Text\"><hw_font size=\"1.0\">&#22914;&#26524;&#36935;&#21040;&#20107;&#24773;&#24819;&#19981;&#24320;</hw_font></element><element type=\"Text\">&#x4E2D;&#25991;&#160;test</element></note>"});
        assert_eq!(text_from_content(&v2), "如果遇到事情想不开\n中文 test");
    }

    #[test]
    fn link_note_extraction() {
        let d10 = serde_json::to_string(&json!({"data1": "&#22768;&#38899;", "digest": "ignored"})).unwrap();
        let d8 = serde_json::to_string(&json!({"data6": "https://example.com/p", "data10": d10})).unwrap();
        let summary = json!({"data": serde_json::to_string(&json!({"data8": d8})).unwrap()});
        assert_eq!(
            link_extra(&summary),
            ("https://example.com/p".to_string(), "声音".to_string())
        );
        let d10b = serde_json::to_string(&json!({"data1": "原文未提供具体内容需要总结"})).unwrap();
        let d8b = serde_json::to_string(&json!({"data6": "https://example.com/q", "data10": d10b})).unwrap();
        let summary2 = json!({"data": serde_json::to_string(&json!({"data8": d8b})).unwrap()});
        assert_eq!(link_extra(&summary2), ("https://example.com/q".to_string(), String::new()));
        // 真实列表接口：load_data(item) 后的 summary 已带 data8，没有外层 data
        let real = json!({"data8": d8});
        assert_eq!(link_extra(&real), ("https://example.com/p".to_string(), "声音".to_string()));
    }

    #[test]
    fn embedded_handwriting_image() {
        let sample = b"RIFF0123456789abcdefghijklmnopqrstuvwxyz";
        let data_url = format!("data:image/webp;base64,{}", crate::browser_login::b64_encode(sample));
        let c = json!({"mContentData5": data_url});
        let (ext, mime, blob) = embedded_image(&c).unwrap();
        assert_eq!(ext, "webp");
        assert_eq!(mime, "image/webp");
        assert_eq!(blob, sample);
    }

    #[test]
    fn handwriting_block_detection() {
        let blocks = serde_json::to_string(&json!([{"mType": "1"}])).unwrap();
        let d5 = serde_json::to_string(&json!({"data3": blocks})).unwrap();
        let summary = json!({"data": serde_json::to_string(&json!({"data5": d5})).unwrap()});
        assert!(has_handwriting_blocks(&summary));
        assert!(has_handwriting_blocks(&json!({"data5": d5})));
        assert!(!has_handwriting_blocks(&json!({})));
    }

    #[test]
    fn attachment_path_encoding_and_magic_sniff() {
        let raw = "/v2/dataSync/callback/v1/1001/kind/newnote/record/ABC/assets/123/revisions/456";
        let enc = percent_encode_all(raw);
        assert!(enc.starts_with("%2Fv2%2FdataSync%2F"));
        assert!(!enc.contains('/'));
        let (ext, mime, ntype) = sniff_media(b"\xff\xd8\xff\xe1dummy", "xxx.png");
        assert_eq!((ext.as_str(), mime.as_str(), ntype), ("jpg", "image/jpeg", 2));
        let (ext, _, ntype) = sniff_media(b"RIFF0000WAVEdata", "rec.wav");
        assert_eq!((ext.as_str(), ntype), ("wav", 3));
    }

    #[test]
    fn android_path_body_is_cleaned() {
        let raw = "图片备忘\n/data/data/com.example.android.notepad/images/47131776$c628.png";
        assert_eq!(clean_body(raw), "图片备忘");
    }

    #[test]
    fn cloud_deletion_diff_and_guard() {
        let map = json!({
            "guid_to_id": {"g1": "id1", "g2": "id2", "g3": "id3"},
            "etag": {"g1": 1, "g2": 2, "g3": 3}
        });
        let cloud: HashSet<String> = ["g1", "g3"].iter().map(|s| s.to_string()).collect();
        let mut gaps = missing_cloud_guids(&map, &cloud);
        gaps.sort();
        assert_eq!(gaps, vec!["g2"]);
        assert!(safe_to_delete_cloud_gaps(2, 3));
        assert!(safe_to_delete_cloud_gaps(20, 79));
        assert!(!safe_to_delete_cloud_gaps(0, 3));
        assert!(!safe_to_delete_cloud_gaps(1, 79));
        assert!(!safe_to_delete_cloud_gaps(10, 0));
    }

    #[test]
    fn note_source_distinguishes_cloud_and_local() {
        // source 优先于 deviceId：手机编辑云端笔记后 deviceId 会变成 ohos-*，来源不变
        assert_eq!(crate::note_source(&json!({"source": "huawei-cloud", "deviceId": "ohos-abc"})), "huawei-cloud");
        assert_eq!(crate::note_source(&json!({"source": "local", "deviceId": "huawei-cloud"})), "local");
        // 旧数据按 deviceId 兼容推断
        assert_eq!(crate::note_source(&json!({"deviceId": "huawei-cloud"})), "huawei-cloud");
        assert_eq!(crate::note_source(&json!({"deviceId": "windows-pc"})), "local");
        assert_eq!(crate::note_source(&json!({"deviceId": "ohos-abc"})), "local");
    }
}
