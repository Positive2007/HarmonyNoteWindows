// 本地会话凭据管理：仅使用 Windows DPAPI（CurrentUser + 应用熵）加密，
// 不写明文、不写日志、不上传任何第三方服务。
use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::Mutex;

use tauri::Manager;

const ENTROPY: &[u8] = b"CloudNote-HuaweiSession-v1";
static MEM_SESSION: Mutex<Option<String>> = Mutex::new(None);

#[repr(C)]
struct DataBlob {
    cb_data: u32,
    pb_data: *mut u8,
}

#[cfg(target_os = "windows")]
#[link(name = "crypt32")]
extern "system" {
    fn CryptProtectData(
        p_data_in: *const DataBlob,
        sz_data_descr: *const u16,
        p_optional_entropy: *const DataBlob,
        p_reserved: *mut c_void,
        p_prompt_struct: *mut c_void,
        dw_flags: u32,
        p_data_out: *mut DataBlob,
    ) -> i32;
    fn CryptUnprotectData(
        p_data_in: *const DataBlob,
        p_sz_data_descr: *mut *const u16,
        p_optional_entropy: *const DataBlob,
        p_reserved: *mut c_void,
        p_prompt_struct: *mut c_void,
        dw_flags: u32,
        p_data_out: *mut DataBlob,
    ) -> i32;
}

#[cfg(target_os = "windows")]
#[link(name = "kernel32")]
extern "system" {
    fn LocalFree(h_mem: *mut c_void) -> *mut c_void;
}

fn dpapi_protect(plain: &[u8]) -> Result<Vec<u8>, String> {
    #[cfg(target_os = "windows")]
    {
        let input = DataBlob {
            cb_data: plain.len() as u32,
            pb_data: plain.as_ptr() as *mut u8,
        };
        let entropy = DataBlob {
            cb_data: ENTROPY.len() as u32,
            pb_data: ENTROPY.as_ptr() as *mut u8,
        };
        let mut output = DataBlob {
            cb_data: 0,
            pb_data: std::ptr::null_mut(),
        };
        let ok = unsafe {
            CryptProtectData(
                &input,
                std::ptr::null(),
                &entropy,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                0,
                &mut output,
            )
        };
        if ok == 0 {
            return Err("DPAPI 加密失败".to_string());
        }
        let out = unsafe {
            std::slice::from_raw_parts(output.pb_data, output.cb_data as usize).to_vec()
        };
        unsafe {
            LocalFree(output.pb_data as *mut c_void);
        }
        Ok(out)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = plain;
        Err("仅支持 Windows DPAPI".to_string())
    }
}

fn dpapi_unprotect(cipher: &[u8]) -> Result<Vec<u8>, String> {
    #[cfg(target_os = "windows")]
    {
        let input = DataBlob {
            cb_data: cipher.len() as u32,
            pb_data: cipher.as_ptr() as *mut u8,
        };
        let entropy = DataBlob {
            cb_data: ENTROPY.len() as u32,
            pb_data: ENTROPY.as_ptr() as *mut u8,
        };
        let mut output = DataBlob {
            cb_data: 0,
            pb_data: std::ptr::null_mut(),
        };
        let ok = unsafe {
            CryptUnprotectData(
                &input,
                std::ptr::null_mut(),
                &entropy,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                0,
                &mut output,
            )
        };
        if ok == 0 {
            return Err("DPAPI 解密失败（凭据可能属于其他 Windows 账户）".to_string());
        }
        let out = unsafe {
            std::slice::from_raw_parts(output.pb_data, output.cb_data as usize).to_vec()
        };
        unsafe {
            LocalFree(output.pb_data as *mut c_void);
        }
        Ok(out)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = cipher;
        Err("仅支持 Windows DPAPI".to_string())
    }
}

fn cred_file(app: &tauri::AppHandle) -> PathBuf {
    app.path()
        .app_data_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join("cred.bin")
}

/// 供本地华为云同步模块读取当前会话（仅内存，不经前端传递、不落明文）
pub fn session_cookie() -> Option<String> {
    if let Ok(guard) = MEM_SESSION.lock() {
        return guard.clone();
    }
    None
}

/// 同步过程中若服务端轮换 CSRFToken，仅更新内存会话；不落盘、不打印。
pub fn refresh_session_cookie(cookie: String) {
    if let Ok(mut guard) = MEM_SESSION.lock() {
        *guard = Some(cookie);
    }
}

/// 内部保存会话：仅内存或本机 DPAPI 加密落盘，不打印、不上传。
pub fn store_session(app: &tauri::AppHandle, cookie: String, remember: bool) -> Result<(), String> {
    let cookie = cookie.trim().to_string();
    if cookie.is_empty() {
        return Err("会话 Cookie 不能为空".to_string());
    }
    if !cookie.contains("CSRFToken=") || !cookie.contains("userId=") {
        return Err("未识别到完整的华为云空间登录会话".to_string());
    }
    if remember {
        let cipher = dpapi_protect(cookie.as_bytes())?;
        std::fs::write(cred_file(app), cipher)
            .map_err(|e| format!("保存加密凭据失败：{}", e))?;
    } else {
        let _ = std::fs::remove_file(cred_file(app));
    }
    if let Ok(mut guard) = MEM_SESSION.lock() {
        *guard = Some(cookie);
    }
    Ok(())
}

#[tauri::command]
pub fn save_credential(app: tauri::AppHandle, cookie: String, remember: bool) -> Result<(), String> {
    store_session(&app, cookie, remember)
}

#[tauri::command]
pub fn load_credential(app: tauri::AppHandle) -> Option<String> {
    if let Ok(guard) = MEM_SESSION.lock() {
        if let Some(ref s) = *guard {
            return Some(s.clone());
        }
    }
    let p = cred_file(&app);
    let cipher = std::fs::read(p).ok()?;
    let plain = dpapi_unprotect(&cipher).ok()?;
    let s = String::from_utf8(plain).ok()?;
    if let Ok(mut guard) = MEM_SESSION.lock() {
        *guard = Some(s.clone());
    }
    Some(s)
}

#[tauri::command]
pub fn has_credential(app: tauri::AppHandle) -> bool {
    if let Ok(guard) = MEM_SESSION.lock() {
        if guard.is_some() {
            return true;
        }
    }
    cred_file(&app).exists()
}

#[tauri::command]
pub fn clear_credential(app: tauri::AppHandle) {
    let _ = std::fs::remove_file(cred_file(&app));
    if let Ok(mut guard) = MEM_SESSION.lock() {
        *guard = None;
    }
}

/// 拉起系统默认浏览器打开华为官方登录页；登录由华为官方页面完成，
/// 本程序通过本机 CDP 通道自动读取会话并加密保存，不接收账号密码。
#[tauri::command]
pub fn open_huawei_login(app: tauri::AppHandle, remember: bool) -> Result<(), String> {
    crate::browser_login::open_browser_login(app, remember)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dpapi_roundtrip() {
        let plain = b"CSRFToken=__selftest__;userId=__selftest__";
        let cipher = dpapi_protect(plain).expect("protect");
        assert_ne!(cipher, plain);
        let back = dpapi_unprotect(&cipher).expect("unprotect");
        assert_eq!(back, plain);
    }
}
