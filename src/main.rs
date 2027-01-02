#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

slint::include_modules!();

mod sdk;
mod broker;
mod single_instance;
mod text_drop;
mod ocr;
mod screenshot;

pub const APP_NAME: &str = "HyWoA";

/// 设置页的模型合集链接。
const MODEL_COLLECTION_URL: &str = "https://huggingface.co/collections/tencent/hy-mt3";

use single_instance::SingleInstance;

use std::cell::RefCell;
use std::fs;
use std::net::{SocketAddr, TcpStream};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use arboard::Clipboard;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use serde::{Deserialize, Serialize};
use slint::{ComponentHandle, PhysicalPosition, Timer, TimerMode, WindowPosition};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{
    CloseHandle, LocalFree, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMWA_BORDER_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE,
    DWMWA_WINDOW_CORNER_PREFERENCE, DWM_WINDOW_CORNER_PREFERENCE,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromPoint, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows::Win32::Security::{
    GetTokenInformation, TokenIntegrityLevel, TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{
    AttachThreadInput, GetCurrentProcess, GetCurrentThread, GetCurrentThreadId, OpenProcessToken,
    SetThreadPriority, THREAD_PRIORITY_TIME_CRITICAL,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    keybd_event, GetAsyncKeyState, RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS,
    KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, FindWindowW, GetCursorPos, GetForegroundWindow, GetMessageW, GetWindowRect,
    GetWindowThreadProcessId, IsIconic, IsWindowVisible, SetForegroundWindow, SetTimer, SetWindowPos,
    SetWindowsHookExW, ShowWindow, UnhookWindowsHookEx, HHOOK, HWND_NOTOPMOST, HWND_TOPMOST,
    KBDLLHOOKSTRUCT, MSG, MSLLHOOKSTRUCT, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
    SW_SHOW, SW_SHOWNORMAL, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_HOTKEY, WM_KEYDOWN, WM_KEYUP,
    WM_LBUTTONDOWN, WM_MBUTTONDOWN, WM_RBUTTONDOWN, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_TIMER,
};

// ---- 配置 ----

#[derive(Clone, Serialize, Deserialize, Debug)]
struct LocalConfig {
    #[serde(default = "default_local_url")]
    url: String,
    #[serde(default = "default_local_model")]
    model: String,
    #[serde(default = "default_geniex_exe")]
    geniex_exe: String,
    #[serde(default = "default_true")]
    auto_start: bool,
}

impl Default for LocalConfig {
    fn default() -> Self {
        Self {
            url: default_local_url(),
            model: default_local_model(),
            geniex_exe: default_geniex_exe(),
            auto_start: true,
        }
    }
}

#[derive(Clone, Serialize, Deserialize, Debug)]
struct Config {
    #[serde(default = "default_hotkey")]
    hotkey: String,
    #[serde(default = "default_screenshot_hotkey")]
    screenshot_hotkey: String,
    #[serde(default = "default_true")]
    auto_copy: bool,
    #[serde(default)]
    pinned: bool,
    #[serde(default = "default_true")]
    wrap_enabled: bool,
    #[serde(default = "default_theme")]
    theme: String,
    #[serde(default)]
    hide_on_click_outside: bool,
    #[serde(default)]
    debug_mode: bool,
    #[serde(default)]
    local: LocalConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            hotkey: default_hotkey(),
            screenshot_hotkey: default_screenshot_hotkey(),
            auto_copy: true,
            pinned: true,
            wrap_enabled: true,
            theme: default_theme(),
            hide_on_click_outside: false,
            debug_mode: false,
            local: LocalConfig::default(),
        }
    }
}

fn default_hotkey() -> String {
    "Alt+F".into()
}
fn default_screenshot_hotkey() -> String {
    "Alt+G".into()
}
fn default_true() -> bool {
    true
}
fn default_theme() -> String {
    "auto".into()
}

/// 读取系统主题：AppsUseLightTheme=0 表示深色。
fn is_system_dark_mode() -> bool {
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
    let mut value: u32 = 1;
    let mut size = std::mem::size_of::<u32>() as u32;
    let rc = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut value as *mut u32 as *mut std::ffi::c_void),
            Some(&mut size),
        )
    };
    if rc == ERROR_SUCCESS {
        value == 0
    } else {
        false
    }
}

/// 后台监听系统主题变化。
fn spawn_theme_watch(tx: mpsc::Sender<UiEvent>) {
    thread::spawn(move || {
        let mut last = is_system_dark_mode();
        let _ = tx.send(UiEvent::SystemTheme(last));
        loop {
            thread::sleep(Duration::from_secs(2));
            let cur = is_system_dark_mode();
            if cur != last {
                last = cur;
                let _ = tx.send(UiEvent::SystemTheme(cur));
            }
        }
    });
}
static WINDOW_HWND: AtomicIsize = AtomicIsize::new(0);
static CLICK_TX: OnceLock<mpsc::Sender<UiEvent>> = OnceLock::new();

unsafe extern "system" fn mouse_hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        let msg = wparam.0 as u32;
        if msg == WM_LBUTTONDOWN || msg == WM_RBUTTONDOWN || msg == WM_MBUTTONDOWN {
            let ptr = WINDOW_HWND.load(Ordering::Relaxed);
            if ptr != 0 {
                let hwnd = HWND(ptr as *mut std::ffi::c_void);
                if unsafe { IsWindowVisible(hwnd) }.as_bool() {
                    let info = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
                    let mut rect = RECT::default();
                    if unsafe { GetWindowRect(hwnd, &mut rect) }.is_ok() {
                        let p = info.pt;
                        if p.x < rect.left
                            || p.x >= rect.right
                            || p.y < rect.top
                            || p.y >= rect.bottom
                        {
                            if let Some(tx) = CLICK_TX.get() {
                                let _ = tx.send(UiEvent::ClickOutside);
                            }
                        }
                    }
                }
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// 低层鼠标钩子：窗口外点击时通知 UI 隐藏。
fn spawn_click_outside_watch(tx: mpsc::Sender<UiEvent>) {
    let _ = CLICK_TX.set(tx);
    thread::spawn(move || unsafe {
        let module_handle = GetModuleHandleW(None).ok();
        match SetWindowsHookExW(
            WH_MOUSE_LL,
            Some(mouse_hook_proc),
            module_handle.map(|m| windows::Win32::Foundation::HINSTANCE(m.0)),
            0,
        ) {
            Ok(hook) => {
                log_line("mouse hook installed");
                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).as_bool() {}
                let _ = UnhookWindowsHookEx(hook);
            }
            Err(e) => log_line(&format!("mouse hook failed: {e}")),
        }
    });
}

fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

fn open_url(url: &str) {
    let op: Vec<u16> = "open".encode_utf16().chain(std::iter::once(0)).collect();
    let url_w: Vec<u16> = url.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let _ = ShellExecuteW(
            None,
            PCWSTR(op.as_ptr()),
            PCWSTR(url_w.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}

fn default_local_url() -> String {
    "http://127.0.0.1:18181".into()
}
fn default_local_model() -> String {
    "tencent/Hy-MT3-7B-GGUF:Q4_K_M".into()
}
fn default_geniex_exe() -> String {
    let local = std::env::var("LOCALAPPDATA").unwrap_or_default();
    format!(r"{local}\GenieX CLI\geniex.exe")
}

fn data_dir() -> PathBuf {
    static DATA_DIR: OnceLock<PathBuf> = OnceLock::new();
    DATA_DIR
        .get_or_init(|| {
            let mut candidates: Vec<PathBuf> = Vec::new();
            if let Some(d) = std::env::var_os("HYWOA_DATA_DIR") {
                candidates.push(PathBuf::from(d));
            }
            if let Some(a) = std::env::var_os("APPDATA") {
                candidates.push(PathBuf::from(a).join("HyWoA"));
            }
            if let Some(l) = std::env::var_os("LOCALAPPDATA") {
                candidates.push(PathBuf::from(l).join("HyWoA"));
            }
            for c in &candidates {
                if fs::create_dir_all(c).is_ok() {
                    // 目录必须可写，不能只验证创建成功。
                    let probe = c.join(".write_test");
                    if fs::write(&probe, b"ok").is_ok() {
                        let _ = fs::remove_file(&probe);
                        return c.clone();
                    }
                }
            }
            PathBuf::from(".")
        })
        .clone()
}

fn config_path() -> PathBuf {
    data_dir().join("config.json")
}

fn load_config() -> Config {
    let p = config_path();
    let existed = p.exists();
    let mut changed = !existed;
    let raw = fs::read_to_string(&p).ok();
    if let Some(text) = &raw {
        if let Ok(value) =
            serde_json::from_str::<serde_json::Value>(text.trim_start_matches('\u{feff}'))
        {
            // The cloud translation feature was removed.  Drop its stored
            // settings (including any plaintext DeepSeek API key).
            if value.get("cloud").is_some() {
                changed = true;
            }
        }
    }
    let mut c = raw
        .as_deref()
        .and_then(|s| serde_json::from_str::<Config>(s.trim_start_matches('\u{feff}')).ok())
        .unwrap_or_default();
    if parse_hotkey(&c.hotkey).is_err() {
        c.hotkey = default_hotkey();
        changed = true;
    }
    if parse_hotkey(&c.screenshot_hotkey).is_err() {
        c.screenshot_hotkey = default_screenshot_hotkey();
        changed = true;
    }
    let main_combo = parse_hotkey(&c.hotkey).ok();
    let screenshot_combo = parse_hotkey(&c.screenshot_hotkey).ok();
    if main_combo.is_some() && main_combo == screenshot_combo {
        // Preserve the selected-text hotkey unless it is the default screenshot
        // hotkey, in which case keep the screenshot one and move selection back
        // to Alt+F.
        if main_combo == Some((MOD_ALT, SCREENSHOT_HOTKEY_VK)) {
            c.hotkey = default_hotkey();
        } else {
            c.screenshot_hotkey = default_screenshot_hotkey();
        }
        changed = true;
    }
    if changed {
        save_config(&c);
    }
    c
}

fn save_config(c: &Config) {
    let p = config_path();
    if let Some(dir) = p.parent() {
        let _ = fs::create_dir_all(dir);
    }
    if let Ok(s) = serde_json::to_string_pretty(c) {
        let _ = fs::write(&p, s);
    }
}

static DEBUG_LOG: AtomicBool = AtomicBool::new(false);

fn set_debug_logging(enabled: bool) {
    DEBUG_LOG.store(enabled, Ordering::Relaxed);
}

fn log_line(msg: &str) {
    if !DEBUG_LOG.load(Ordering::Relaxed) {
        return;
    }
    static LOG_LOCK: Mutex<()> = Mutex::new(());
    let _guard = LOG_LOCK.lock().unwrap();
    let p = data_dir().join("debug.log");
    if let Some(dir) = p.parent() {
        let _ = fs::create_dir_all(dir);
    }
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&p) {
        use std::io::Write;
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let _ = writeln!(f, "[{secs}] {msg}");
    }
}

// ---- UI 事件 ----

enum UiEvent {
    HotkeyPressed,
    ScreenshotHotkey,
    ScreenshotDone(Result<Option<String>, String>, bool),
    ShowWindowAtCursor,
    SystemTheme(bool),
    ClickOutside,
    SelectedText(String),
    DroppedText(String),
    LocalBusy(bool),
    LocalStream(String),
    LocalResult(Result<String, String>, f64),
    Status(String),
}

// ---- 翻译 ----

fn contains_cjk(text: &str) -> bool {
    text.chars().any(|c| {
        ('\u{4e00}'..='\u{9fff}').contains(&c)
            || ('\u{3400}'..='\u{4dbf}').contains(&c)
            || ('\u{3040}'..='\u{30ff}').contains(&c)
    })
}

fn build_prompt(text: &str) -> String {
    if contains_cjk(text) {
        format!("把下面这段文字翻译成英文，只输出译文，不要任何解释：\n{text}")
    } else {
        format!("把下面这段文字翻译成中文，只输出译文，不要任何解释：\n{text}")
    }
}

fn request_chat_completion(
    url: &str,
    model: &str,
    prompt: &str,
    max_tokens: u32,
) -> Result<String, String> {
    let body = serde_json::json!({
        "model": model,
        "messages": [{ "role": "user", "content": prompt }],
        "max_tokens": max_tokens,
        "stream": false
    });
    let mut res = ureq::post(url)
        .send_json(body)
        .map_err(|e| format!("请求失败：{e}"))?;
    let v: serde_json::Value = res
        .body_mut()
        .read_json()
        .map_err(|e| format!("解析响应失败：{e}"))?;
    let content = v
        .pointer("/choices/0/message/content")
        .and_then(|c| c.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if content.is_empty() {
        return Err("模型返回内容为空".into());
    }
    Ok(content)
}

fn translate_local(local: &LocalConfig, text: &str, max_tokens: u32) -> Result<String, String> {
    // 有随程序分发的 SDK 时优先使用进程内 NPU。
    if sdk::is_available() {
        return sdk::translate(&local.model, &build_prompt(text), max_tokens);
    }
    let url = format!("{}/v1/chat/completions", local.url.trim_end_matches('/'));
    request_chat_completion(&url, &local.model, &build_prompt(text), max_tokens)
}

fn copy_to_clipboard(s: &str) -> Result<(), String> {
    let mut last = String::new();
    for _ in 0..8 {
        match Clipboard::new().and_then(|mut c| c.set_text(s.to_string())) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last = e.to_string();
                thread::sleep(Duration::from_millis(40));
            }
        }
    }
    Err(last)
}

fn host_from_url(url: &str) -> String {
    let s = url.trim();
    let s = s
        .strip_prefix("http://")
        .or_else(|| s.strip_prefix("https://"))
        .unwrap_or(s);
    s.split('/').next().unwrap_or("127.0.0.1:18181").to_string()
}

fn is_service_ready(local: &LocalConfig) -> bool {
    let host = host_from_url(&local.url);
    let addr: SocketAddr = host
        .parse()
        .unwrap_or_else(|_| "127.0.0.1:18181".parse().unwrap());
    TcpStream::connect_timeout(&addr, Duration::from_millis(250)).is_ok()
}

/// 确保外部本地服务已启动，并预热模型。
fn ensure_http_model_service(tx: mpsc::Sender<UiEvent>, cfg: Arc<Mutex<Config>>) {
    thread::spawn(move || {
        let local = { cfg.lock().unwrap().local.clone() };
        log_line("ensure model service: start");
        if !is_service_ready(&local) {
            if local.auto_start && !local.geniex_exe.trim().is_empty() {
                let _ = tx.send(UiEvent::Status("正在启动本地模型服务…".into()));
                let host = host_from_url(&local.url);
                let res = Command::new(local.geniex_exe.trim())
                    .args([
                        "serve",
                        "--host",
                        &host,
                        "--keepalive",
                        "31536000",
                        "--model",
                        local.model.trim(),
                        "--compute",
                        "npu",
                        "--think=false",
                        "--nctx",
                        "4096",
                    ])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
                    .spawn();
                match res {
                    Ok(_) => {
                        let start = Instant::now();
                        let mut up = false;
                        while start.elapsed() < Duration::from_secs(60) {
                            if is_service_ready(&local) {
                                up = true;
                                break;
                            }
                            thread::sleep(Duration::from_millis(300));
                        }
                        if !up {
                            let _ = tx.send(UiEvent::Status("本地模型服务启动超时".into()));
                            return;
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(UiEvent::Status(format!("启动本地模型失败：{e}")));
                        return;
                    }
                }
            } else {
                let _ = tx.send(UiEvent::Status(
                    "本地模型服务未运行（自动启动已关闭）".into(),
                ));
                return;
            }
        }
        let _ = tx.send(UiEvent::Status("本地模型加载中…".into()));
        let t0 = Instant::now();
        match translate_local(&local, "Hello", 1) {
            Ok(_) => {
                let _ = tx.send(UiEvent::Status(format!(
                    "本地模型已就绪（{:.1}s）",
                    t0.elapsed().as_secs_f32()
                )));
                log_line(&format!(
                    "model ready in {:.1}s",
                    t0.elapsed().as_secs_f32()
                ));
            }
            Err(e) => {
                let _ = tx.send(UiEvent::Status(format!("本地模型加载失败：{e}")));
                log_line(&format!("model load failed: {e}"));
            }
        }
    });
}

/// 在后台线程预加载进程内 SDK 模型。
fn warm_up_sdk(tx: mpsc::Sender<UiEvent>, cfg: Arc<Mutex<Config>>) {
    thread::spawn(move || {
        let local = { cfg.lock().unwrap().local.clone() };
        log_line("sdk warmup: start");
        let _ = tx.send(UiEvent::Status("本地模型加载中…".into()));
        let t0 = Instant::now();
        match sdk::warm_up(&local.model) {
            Ok(()) => {
                let secs = t0.elapsed().as_secs_f32();
                log_line(&format!("sdk model ready in {secs:.1}s"));
                let _ = tx.send(UiEvent::Status(format!(
                    "本地模型已就绪（SDK，{secs:.1}s）"
                )));
            }
            Err(e) => {
                log_line(&format!("sdk warmup failed: {e}"));
                let _ = tx.send(UiEvent::Status(format!("本地模型加载失败：{e}")));
            }
        }
    });
}

/// 周期性请求本地服务，避免模型因空闲被卸载。
fn spawn_keep_alive(tx: mpsc::Sender<UiEvent>, cfg: Arc<Mutex<Config>>) {
    thread::spawn(move || loop {
        thread::sleep(Duration::from_secs(240));
        let local = { cfg.lock().unwrap().local.clone() };
        if is_service_ready(&local) {
            match translate_local(&local, "ping", 1) {
                Ok(_) => log_line("keepalive ok"),
                Err(e) => log_line(&format!("keepalive failed: {e}")),
            }
        } else {
            log_line("keepalive: local service not running, restarting");
            let _ = tx.send(UiEvent::Status("本地模型服务不在，正在重新启动…".into()));
            ensure_http_model_service(tx.clone(), cfg.clone());
        }
    });
}

// ---- 全局热键 ----

const HOTKEY_ID: i32 = 0x4857; // 'HW'
const SCREENSHOT_HOTKEY_ID: i32 = 0x4858;
const SCREENSHOT_HOTKEY_VK: u32 = 0x47; // G
const MOD_ALT: u32 = 0x0001;
const MOD_CONTROL: u32 = 0x0002;
const MOD_SHIFT: u32 = 0x0004;
const MOD_WIN: u32 = 0x0008;
const MOD_NOREPEAT: u32 = 0x4000;

static HOTKEY_TX: OnceLock<mpsc::Sender<UiEvent>> = OnceLock::new();

struct HookState {
    vk: AtomicU32,
    mods: AtomicU32,
    trigger_down: AtomicBool,
    menu_mask: AtomicBool,
}

impl HookState {
    const fn new() -> Self {
        Self {
            vk: AtomicU32::new(0),
            mods: AtomicU32::new(0),
            trigger_down: AtomicBool::new(false),
            menu_mask: AtomicBool::new(false),
        }
    }

    fn reset(&self) {
        self.vk.store(0, Ordering::Relaxed);
        self.mods.store(0, Ordering::Relaxed);
        self.trigger_down.store(false, Ordering::Relaxed);
        self.menu_mask.store(false, Ordering::Relaxed);
    }
}

static MAIN_HOOK: HookState = HookState::new();
static SCREENSHOT_HOOK: HookState = HookState::new();

#[derive(Clone, Copy)]
enum HotkeyKind {
    Selection,
    Screenshot,
}

fn parse_hotkey(s: &str) -> Result<(u32, u32), String> {
    let parts: Vec<&str> = s
        .split('+')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    if parts.len() < 2 {
        return Err("至少需要 修饰键+主键，例如 Alt+F".into());
    }
    let mut mods = 0u32;
    for p in &parts[..parts.len() - 1] {
        match p.to_ascii_lowercase().as_str() {
            "win" | "windows" | "super" | "meta" => mods |= MOD_WIN,
            "ctrl" | "control" => mods |= MOD_CONTROL,
            "shift" => mods |= MOD_SHIFT,
            "alt" | "menu" => mods |= MOD_ALT,
            other => return Err(format!("不认识的修饰键：{other}")),
        }
    }
    let key = parts[parts.len() - 1].to_ascii_uppercase();
    let vk = if key.len() == 1 {
        let c = key.chars().next().unwrap();
        if c.is_ascii_alphanumeric() {
            c as u32
        } else {
            return Err(format!("不支持的按键：{key}"));
        }
    } else if let Some(rest) = key.strip_prefix('F') {
        let n: u32 = rest.parse().map_err(|_| format!("不支持的按键：{key}"))?;
        if (1..=24).contains(&n) {
            0x70 + n - 1
        } else {
            return Err(format!("不支持的按键：{key}"));
        }
    } else {
        match key.as_str() {
            "SPACE" => 0x20,
            "TAB" => 0x09,
            "ENTER" => 0x0D,
            "ESC" | "ESCAPE" => 0x1B,
            "DELETE" | "DEL" => 0x2E,
            _ => return Err(format!("不支持的按键：{key}")),
        }
    };
    Ok((mods, vk))
}

fn is_key_down(vk: i32) -> bool {
    unsafe { (GetAsyncKeyState(vk) as u16 & 0x8000) != 0 }
}

/// Low-level keyboard hook fallback shared by both configurable hotkeys.
unsafe fn hotkey_hook_common(
    state: &HookState,
    kind: HotkeyKind,
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if code >= 0 && lparam.0 != 0 {
        let kb = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        let vk = kb.vkCode;
        let msg = wparam.0 as u32;
        let is_down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
        let is_up = msg == WM_KEYUP || msg == WM_SYSKEYUP;
        let target_vk = state.vk.load(Ordering::Relaxed);
        let want = state.mods.load(Ordering::Relaxed);

        if is_down && vk == target_vk {
            // 吞掉自动重复，只触发一次。
            if state.trigger_down.load(Ordering::Relaxed) {
                return LRESULT(1);
            }
            let win = is_key_down(0x5B) || is_key_down(0x5C);
            let ctrl = is_key_down(0x11) || is_key_down(0xA2) || is_key_down(0xA3);
            let shift = is_key_down(0x10) || is_key_down(0xA0) || is_key_down(0xA1);
            let alt = is_key_down(0x12) || is_key_down(0xA4) || is_key_down(0xA5);
            let matched = win == ((want & MOD_WIN) != 0)
                && ctrl == ((want & MOD_CONTROL) != 0)
                && shift == ((want & MOD_SHIFT) != 0)
                && alt == ((want & MOD_ALT) != 0);
            if matched {
                state.trigger_down.store(true, Ordering::Relaxed);
                if (want & MOD_WIN) != 0 {
                    state.menu_mask.store(true, Ordering::Relaxed);
                }
                if let Some(tx) = HOTKEY_TX.get() {
                    let _ = tx.send(match kind {
                        HotkeyKind::Selection => UiEvent::HotkeyPressed,
                        HotkeyKind::Screenshot => UiEvent::ScreenshotHotkey,
                    });
                }
                return LRESULT(1);
            }
        } else if is_up && vk == target_vk {
            if state.trigger_down.swap(false, Ordering::Relaxed) {
                return LRESULT(1);
            }
        } else if is_up && (vk == 0x5B || vk == 0x5C) && state.menu_mask.load(Ordering::Relaxed) {
            // 在放行 Win-up 前注入并释放 Ctrl，避免系统弹出开始菜单。
            unsafe {
                keybd_event(0xA2, 0, KEYBD_EVENT_FLAGS(0), 0);
                keybd_event(0xA2, 0, KEYEVENTF_KEYUP, 0);
            }
            state.menu_mask.store(false, Ordering::Relaxed);
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

unsafe extern "system" fn selection_hook_proc(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe { hotkey_hook_common(&MAIN_HOOK, HotkeyKind::Selection, code, wparam, lparam) }
}

unsafe extern "system" fn screenshot_hook_proc(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe { hotkey_hook_common(&SCREENSHOT_HOOK, HotkeyKind::Screenshot, code, wparam, lparam) }
}

fn install_hotkey(
    id: i32,
    hotkey: &str,
    hook_state: &'static HookState,
    hook_proc: windows::Win32::UI::WindowsAndMessaging::HOOKPROC,
    tx: &mpsc::Sender<UiEvent>,
    label: &str,
) -> (Option<(u32, u32)>, Option<HHOOK>) {
    match parse_hotkey(hotkey) {
        Ok((mods, vk)) => {
            let result = unsafe {
                RegisterHotKey(
                    None,
                    id,
                    HOT_KEY_MODIFIERS(mods | MOD_NOREPEAT),
                    vk,
                )
            };
            if result.is_ok() {
                log_line(&format!("RegisterHotKey ok: {label} {hotkey}"));
                let _ = tx.send(UiEvent::Status(format!("{label}快捷键 {hotkey} 已注册")));
                return (Some((mods, vk)), None);
            }

            log_line(&format!(
                "RegisterHotKey failed for {label} {hotkey}, installing LL hook"
            ));
            hook_state.vk.store(vk, Ordering::Relaxed);
            hook_state.mods.store(mods, Ordering::Relaxed);
            hook_state.trigger_down.store(false, Ordering::Relaxed);
            hook_state.menu_mask.store(false, Ordering::Relaxed);
            let module_handle = unsafe { GetModuleHandleW(None) }
                .ok()
                .map(|module| windows::Win32::Foundation::HINSTANCE(module.0));
            match unsafe {
                SetWindowsHookExW(WH_KEYBOARD_LL, hook_proc, module_handle, 0)
            } {
                Ok(hook) => {
                    log_line(&format!("LL hook installed for {label} {hotkey}"));
                    let _ = tx.send(UiEvent::Status(format!(
                        "{label}快捷键 {hotkey} 被系统占用，已改用键盘钩子接管"
                    )));
                    (None, Some(hook))
                }
                Err(error) => {
                    log_line(&format!("LL hook failed for {label} {hotkey}: {error}"));
                    let _ = tx.send(UiEvent::Status(format!(
                        "{label}快捷键 {hotkey} 注册失败，键盘钩子也失败：{error}"
                    )));
                    (None, None)
                }
            }
        }
        Err(error) => {
            let _ = tx.send(UiEvent::Status(format!("{label}快捷键格式错误：{error}")));
            (None, None)
        }
    }
}

fn spawn_hotkey_thread(
    pending: Arc<Mutex<Option<(String, String)>>>,
    tx: mpsc::Sender<UiEvent>,
) {
    let _ = HOTKEY_TX.set(tx.clone());
    thread::spawn(move || {
        // 钩子线程使用高优先级，避免系统在负载下摘钩。
        unsafe {
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
        }
        let mut main_registered: Option<(u32, u32)> = None;
        let mut main_hook: Option<HHOOK> = None;
        let mut screenshot_registered: Option<(u32, u32)> = None;
        let mut screenshot_hook: Option<HHOOK> = None;
        // 每 50ms 唤醒线程检查快捷键变更。
        unsafe {
            SetTimer(None, 1, 50, None);
        }
        let mut apply_pending = true;

        loop {
            if apply_pending {
                apply_pending = false;
                let next = pending.lock().unwrap().take();
                if let Some((main_hotkey, screenshot_hotkey)) = next {
                    if main_registered.is_some() {
                        unsafe {
                            let _ = UnregisterHotKey(None, HOTKEY_ID);
                        }
                    }
                    if screenshot_registered.is_some() {
                        unsafe {
                            let _ = UnregisterHotKey(None, SCREENSHOT_HOTKEY_ID);
                        }
                    }
                    if let Some(h) = main_hook.take() {
                        unsafe {
                            let _ = UnhookWindowsHookEx(h);
                        }
                    }
                    if let Some(h) = screenshot_hook.take() {
                        unsafe {
                            let _ = UnhookWindowsHookEx(h);
                        }
                    }
                    MAIN_HOOK.reset();
                    SCREENSHOT_HOOK.reset();
                    (main_registered, main_hook) = install_hotkey(
                        HOTKEY_ID,
                        &main_hotkey,
                        &MAIN_HOOK,
                        Some(selection_hook_proc),
                        &tx,
                        "划词",
                    );
                    (screenshot_registered, screenshot_hook) = install_hotkey(
                        SCREENSHOT_HOTKEY_ID,
                        &screenshot_hotkey,
                        &SCREENSHOT_HOOK,
                        Some(screenshot_hook_proc),
                        &tx,
                        "截图",
                    );
                }
            }

            // GetMessage 负责分派钩子回调。
            let mut msg: MSG = unsafe { std::mem::zeroed() };
            let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) };
            if ret.0 <= 0 {
                unsafe {
                    let _ = UnregisterHotKey(None, HOTKEY_ID);
                    let _ = UnregisterHotKey(None, SCREENSHOT_HOTKEY_ID);
                }
                break;
            }
            match msg.message {
                WM_TIMER => apply_pending = true,
                WM_HOTKEY => {
                    if msg.wParam.0 as i32 == SCREENSHOT_HOTKEY_ID {
                        log_line("WM_HOTKEY message: screenshot");
                        let _ = tx.send(UiEvent::ScreenshotHotkey);
                    } else {
                        log_line("WM_HOTKEY message");
                        let _ = tx.send(UiEvent::HotkeyPressed);
                    }
                }
                _ => {}
            }
        }
    });
}

// ---- Windows 小工具 ----

fn window_hwnd(w: &slint::Window) -> Option<HWND> {
    let wh = w.window_handle();
    let handle = wh.window_handle().ok()?;
    match handle.as_raw() {
        RawWindowHandle::Win32(h) => Some(HWND(h.hwnd.get() as *mut std::ffi::c_void)),
        _ => None,
    }
}

#[derive(Clone, Copy)]
struct DragState {
    win_x: i32,
    win_y: i32,
    cur_x: i32,
    cur_y: i32,
}

static DRAG_STATE: Mutex<Option<DragState>> = Mutex::new(None);

fn cursor_pos() -> Option<(i32, i32)> {
    let mut pt = POINT { x: 0, y: 0 };
    unsafe { GetCursorPos(&mut pt).ok()? };
    Some((pt.x, pt.y))
}

/// 当前进程完整性级别，例如 "S-1-16-4096"（Low）/"S-1-16-8192"（Medium）。
fn integrity_level() -> Option<String> {
    unsafe {
        let mut token = windows::Win32::Foundation::HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).ok()?;
        let mut len = 0u32;
        let _ = GetTokenInformation(token, TokenIntegrityLevel, None, 0, &mut len);
        if len == 0 {
            let _ = CloseHandle(token);
            return None;
        }
        let mut buf = vec![0u8; len as usize];
        if GetTokenInformation(
            token,
            TokenIntegrityLevel,
            Some(buf.as_mut_ptr() as *mut std::ffi::c_void),
            len,
            &mut len,
        )
        .is_err()
        {
            let _ = CloseHandle(token);
            return None;
        }
        let label = &*(buf.as_ptr() as *const TOKEN_MANDATORY_LABEL);
        let mut sid_str = windows::core::PWSTR::null();
        let converted = ConvertSidToStringSidW(label.Label.Sid, &mut sid_str).is_ok();
        let result = if converted {
            sid_str.to_string().ok()
        } else {
            None
        };
        if converted {
            let _ = LocalFree(Some(windows::Win32::Foundation::HLOCAL(sid_str.0 as _)));
        }
        let _ = CloseHandle(token);
        result
    }
}

/// 窗口所在显示器 / 鼠标所在显示器的工作区。
fn monitor_work_area(hwnd: HWND, near_cursor: bool) -> Option<windows::Win32::Foundation::RECT> {
    let monitor = unsafe {
        if near_cursor {
            let mut pt = POINT { x: 0, y: 0 };
            GetCursorPos(&mut pt).ok()?;
            MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST)
        } else {
            MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST)
        }
    };
    let mut info: MONITORINFO = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
    let ok = unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool();
    if ok {
        Some(info.rcWork)
    } else {
        None
    }
}

fn window_rect(hwnd: HWND) -> Option<windows::Win32::Foundation::RECT> {
    let mut rect = windows::Win32::Foundation::RECT::default();
    unsafe { GetWindowRect(hwnd, &mut rect).ok()? };
    Some(rect)
}

/// 把窗口居中到它所在显示器的工作区。
fn center_window(ui: &MainWindow) {
    if let Some(h) = window_hwnd(ui.window()) {
        if let (Some(rect), Some(area)) = (window_rect(h), monitor_work_area(h, false)) {
            let w = rect.right - rect.left;
            let hgt = rect.bottom - rect.top;
            let x = area.left + ((area.right - area.left) - w) / 2;
            let y = area.top + ((area.bottom - area.top) - hgt) / 2;
            log_line(&format!("center window -> {x},{y}"));
            unsafe {
                let _ = SetWindowPos(
                    h,
                    None,
                    x,
                    y,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
        }
    }
}

/// 把窗口放到鼠标指针旁边（右下优先，超出屏幕则翻到左上）。
fn place_window_near_cursor(ui: &MainWindow) {
    let Some(h) = window_hwnd(ui.window()) else {
        return;
    };
    let Some(rect) = window_rect(h) else {
        center_window(ui);
        return;
    };
    // 拿不到鼠标位置（锁屏 / 非交互桌面）时退回居中
    let (Some((cx, cy)), Some(area)) = (cursor_pos(), monitor_work_area(h, true)) else {
        center_window(ui);
        return;
    };
    let w = rect.right - rect.left;
    let hgt = rect.bottom - rect.top;
    let gap = (12.0 * ui.window().scale_factor()) as i32;
    let mut x = cx + gap;
    let mut y = cy + gap;
    if x + w > area.right {
        x = cx - w - gap;
    }
    if y + hgt > area.bottom {
        y = cy - hgt - gap;
    }
    let max_x = (area.right - w).max(area.left);
    let max_y = (area.bottom - hgt).max(area.top);
    let x = x.clamp(area.left, max_x);
    let y = y.clamp(area.top, max_y);
    unsafe {
        let _ = SetWindowPos(
            h,
            None,
            x,
            y,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

/// 第二个实例启动时，把已经在运行的窗口叫出来。
fn existing_main_window() -> Option<HWND> {
    unsafe {
        FindWindowW(PCWSTR::null(), w!("HyWoA")).or_else(|_| {
            // 隐藏时改按窗口类查找。
            FindWindowW(w!("Window Class"), w!("HyWoA"))
        })
        .ok()
    }
}

fn activate_existing_window() {
    if let Some(h) = existing_main_window() {
        unsafe {
            let _ = ShowWindow(h, SW_SHOW);
            let _ = SetForegroundWindow(h);
        }
    }
}

fn show_and_focus(ui: &MainWindow) {
    // 重新显示窗口时关闭设置浮层。
    ui.set_show_settings(false);
    ui.set_animation_enabled(true);
    let _ = ui.show();
    if let Some(h) = window_hwnd(ui.window()) {
        unsafe {
            let fg = GetForegroundWindow();
            let fg_tid = if fg.0.is_null() {
                0
            } else {
                GetWindowThreadProcessId(fg, None)
            };
            let cur_tid = GetCurrentThreadId();
            let attached = fg_tid != 0
                && fg_tid != cur_tid
                && AttachThreadInput(fg_tid, cur_tid, true).as_bool();
            let _ = ShowWindow(h, SW_SHOW);
            let _ = SetForegroundWindow(h);
            if attached {
                let _ = AttachThreadInput(fg_tid, cur_tid, false);
            }
        }
    }
}

/// Asks Windows to start a second, elevated instance of HyWoA.  That instance
/// owns the single-instance mutex and the selected-text broker, then starts the
/// ordinary-permission UI.  Returns true when the elevated instance was
/// actually launched; a canceled UAC prompt returns false.
fn request_elevated_broker() -> bool {
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(error) => {
            log_line(&format!("launcher: cannot locate executable: {error}"));
            return false;
        }
    };
    let verb: Vec<u16> = "runas".encode_utf16().chain(std::iter::once(0)).collect();
    let exe: Vec<u16> = exe
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let result = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(verb.as_ptr()),
            PCWSTR(exe.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    (result.0 as isize) > 32
}

fn apply_topmost(ui: &MainWindow, pinned: bool) {
    if let Some(h) = window_hwnd(ui.window()) {
        unsafe {
            let after = if pinned {
                Some(HWND_TOPMOST)
            } else {
                Some(HWND_NOTOPMOST)
            };
            let _ = SetWindowPos(
                h,
                after,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }
}

/// 设置窗口圆角与边框颜色。
fn apply_window_chrome(ui: &MainWindow, dark: bool) {
    if let Some(h) = window_hwnd(ui.window()) {
        unsafe {
            let corner = DWM_WINDOW_CORNER_PREFERENCE(2); // DWMWCP_ROUND
            let _ = DwmSetWindowAttribute(
                h,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                &corner as *const _ as *const std::ffi::c_void,
                std::mem::size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
            );
            let dark_flag: u32 = if dark { 1 } else { 0 };
            let _ = DwmSetWindowAttribute(
                h,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                &dark_flag as *const _ as *const std::ffi::c_void,
                4,
            );
            let border: u32 = if dark { 0x003d3a2f } else { 0x00c0c6c9 };
            let _ = DwmSetWindowAttribute(
                h,
                DWMWA_BORDER_COLOR,
                &border as *const _ as *const std::ffi::c_void,
                4,
            );
        }
    }
}

// ---- 选中文字 → 本地翻译 ----

/// 在后台执行本地翻译并更新 UI 状态。
fn run_local_translation(tx: mpsc::Sender<UiEvent>, cfg: Arc<Mutex<Config>>, text: String) {
    let _ = tx.send(UiEvent::LocalBusy(true));
    let _ = tx.send(UiEvent::Status("本地翻译中…".into()));
    let local = { cfg.lock().unwrap().local.clone() };
    let t0 = Instant::now();
    let result: Result<(String, f64), String> = if sdk::is_available() {
        // 流式：每个 token 到达就追加到本地翻译框
        let tx_tok = tx.clone();
        let mut on_token = move |tok: &str| {
            let _ = tx_tok.send(UiEvent::LocalStream(tok.to_string()));
        };
        sdk::translate_streaming(&local.model, &build_prompt(&text), 1024, &mut on_token)
    } else {
        translate_local(&local, &text, 1024).map(|text| (text, 0.0))
    };
    match result {
        Ok((tr, speed)) => {
            let _ = tx.send(UiEvent::LocalResult(Ok(tr.clone()), speed));
            let auto = { cfg.lock().unwrap().auto_copy };
            if auto {
                match copy_to_clipboard(&tr) {
                    Ok(()) => {
                        let _ = tx.send(UiEvent::Status(format!(
                            "本地翻译完成（{:.1}s）并已复制",
                            t0.elapsed().as_secs_f32()
                        )));
                    }
                    Err(e) => {
                        let _ = tx.send(UiEvent::Status(format!(
                            "翻译完成（{:.1}s），但复制失败：{e}",
                            t0.elapsed().as_secs_f32()
                        )));
                    }
                }
            } else {
                let _ = tx.send(UiEvent::Status(format!(
                    "本地翻译完成（{:.1}s）",
                    t0.elapsed().as_secs_f32()
                )));
            }
        }
        Err(e) => {
            let _ = tx.send(UiEvent::LocalResult(Err(format!("翻译失败：{e}")), 0.0));
            let _ = tx.send(UiEvent::Status(format!("本地翻译失败：{e}")));
        }
    }
    let _ = tx.send(UiEvent::LocalBusy(false));
}

fn run_selection_translate(tx: mpsc::Sender<UiEvent>, cfg: Arc<Mutex<Config>>) {
    thread::spawn(move || {
        log_line("selection worker: start");
        let selected = if let Ok(t) = std::env::var("HYWOA_TEST_TEXT") {
            t
        } else {
            match capture_current_selection() {
                Ok(t) => t,
                Err(e) => {
                    log_line(&format!("get_selected_text err: {e}"));
                    let _ = tx.send(UiEvent::ShowWindowAtCursor);
                    let _ = tx.send(UiEvent::LocalBusy(false));
                    let _ = tx.send(UiEvent::Status(format!(
                        "获取选中文本失败：{e}（该程序可能不支持读取选区，可把文字粘贴到原文框后点「翻译」）"
                    )));
                    return;
                }
            }
        };
        if selected.is_empty() {
            log_line("get_selected_text empty");
            let _ = tx.send(UiEvent::ShowWindowAtCursor);
            let _ = tx.send(UiEvent::LocalBusy(false));
            let _ = tx.send(UiEvent::Status(
                "没有获取到选中的文本（请先在别的窗口里选中文字，或把文字粘贴到原文框后点「翻译」）".into(),
            ));
            return;
        }
        log_line(&format!("selected {} chars", selected.chars().count()));
        let _ = tx.send(UiEvent::SelectedText(selected.clone()));
        let _ = tx.send(UiEvent::ShowWindowAtCursor);
        run_local_translation(tx, cfg, selected);
    });
}

/// Reads the current selection.  The normal path asks the elevated broker, so
/// selections inside administrator programs are readable even though the UI
/// itself runs at medium integrity for drag-and-drop.  If the broker is absent
/// (for example during a local debug run), fall back to in-process capture.
fn capture_current_selection() -> Result<String, String> {
    if let Some(pipe) = broker::broker_pipe_name() {
        match broker::request_selected_text(&pipe) {
            Ok(text) => {
                let text = text.trim().to_string();
                log_line(&format!(
                    "broker capture ok: {} chars",
                    text.chars().count()
                ));
                return Ok(text);
            }
            Err(error) => {
                log_line(&format!(
                    "broker capture failed: {error}; falling back to local capture"
                ));
            }
        }
    }
    on_selected_text::get_selected_text()
        .map(|text| text.trim().to_string())
        .map_err(|error| error.to_string())
}

// ---- 程序入口 ----

fn run_ui(cfg: Arc<Mutex<Config>>) -> Result<(), slint::PlatformError> {
    let (tx, rx) = mpsc::channel::<UiEvent>();
    let rx = Rc::new(RefCell::new(rx));
    let pending_hotkey: Arc<Mutex<Option<(String, String)>>> = Arc::new(Mutex::new(None));

    let ui = MainWindow::new()?;
    let tray = TrayIcon::new()?;

    {
        let c = cfg.lock().unwrap().clone();
        ui.set_hotkey_text(c.hotkey.clone().into());
        ui.set_screenshot_hotkey_text(c.screenshot_hotkey.clone().into());
        // 模型名从 GGUF 元数据读取。
        let (model_label, model_info) = sdk::detect_model(&c.local.model);
        ui.set_local_model_label(model_label.clone().into());
        ui.set_local_model_info(model_info.clone().into());
        log_line(&format!("model: {model_label} | {model_info}"));
        ui.set_pinned(c.pinned);
        ui.set_wrap_enabled(c.wrap_enabled);
        ui.set_auto_copy(c.auto_copy);
        let dark = if let Ok(t) = std::env::var("HYWOA_TEST_THEME") {
            t == "dark"
        } else {
            match c.theme.as_str() {
                "dark" => true,
                "light" => false,
                _ => is_system_dark_mode(),
            }
        };
        ui.set_dark_theme(dark);
        ui.set_edit_follow_system(c.theme == "auto");
        ui.set_edit_hide_on_click(c.hide_on_click_outside);
        ui.set_edit_debug(c.debug_mode);
        ui.set_status("就绪".into());
        tray.set_hotkey_text(c.hotkey.clone().into());
        tray.set_screenshot_hotkey_text(c.screenshot_hotkey.clone().into());
        *pending_hotkey.lock().unwrap() =
            Some((c.hotkey.clone(), c.screenshot_hotkey.clone()));
    }

    // ---- 窗口拖动 ----
    {
        let w = ui.as_weak();
        ui.on_drag_start(move || {
            if let Some(ui) = w.upgrade() {
                if let Some((cx, cy)) = cursor_pos() {
                    let pos = ui.window().position();
                    *DRAG_STATE.lock().unwrap() = Some(DragState {
                        win_x: pos.x,
                        win_y: pos.y,
                        cur_x: cx,
                        cur_y: cy,
                    });
                }
            }
        });
    }
    {
        let w = ui.as_weak();
        ui.on_drag_move(move || {
            if let Some(ui) = w.upgrade() {
                if let Some((cx, cy)) = cursor_pos() {
                    let state = *DRAG_STATE.lock().unwrap();
                    if let Some(st) = state {
                        let nx = st.win_x + (cx - st.cur_x);
                        let ny = st.win_y + (cy - st.cur_y);
                        ui.window()
                            .set_position(WindowPosition::Physical(PhysicalPosition::new(nx, ny)));
                    }
                }
            }
        });
    }
    {
        ui.on_drag_end(move || {
            *DRAG_STATE.lock().unwrap() = None;
        });
    }

    // ---- 置顶 ----
    {
        let w = ui.as_weak();
        let cfg = cfg.clone();
        ui.on_toggle_pin(move || {
            if let Some(ui) = w.upgrade() {
                let new = !ui.get_pinned();
                ui.set_pinned(new);
                apply_topmost(&ui, new);
                let mut c = cfg.lock().unwrap();
                c.pinned = new;
                save_config(&c);
            }
        });
    }

    // ---- 关闭（隐藏到托盘） ----
    {
        let w = ui.as_weak();
        ui.on_close_clicked(move || {
            if let Some(ui) = w.upgrade() {
                // 隐藏到托盘时一并收起设置浮层，避免重新显示时残留。
                ui.set_show_settings(false);
                ui.set_animation_enabled(false);
                let _ = ui.hide();
            }
        });
    }

    // ---- 复制 ----
    {
        let w = ui.as_weak();
        let tx = tx.clone();
        ui.on_copy_local(move || {
            if let Some(ui) = w.upgrade() {
                let text = ui.get_local_text().to_string();
                if text.trim().is_empty() {
                    let _ = tx.send(UiEvent::Status("没有可复制的内容".into()));
                } else {
                    match copy_to_clipboard(&text) {
                        Ok(()) => {
                            let _ = tx.send(UiEvent::Status("已复制".into()));
                        }
                        Err(e) => {
                            let _ = tx.send(UiEvent::Status(format!("复制失败：{e}")));
                        }
                    }
                }
            }
        });
    }

    // ---- 手动翻译（原文框里输入/粘贴后点「翻译」） ----
    {
        let w = ui.as_weak();
        let cfg = cfg.clone();
        let tx = tx.clone();
        ui.on_translate_manual(move || {
            if let Some(ui) = w.upgrade() {
                if ui.get_local_busy() {
                    let _ = tx.send(UiEvent::Status("本地翻译仍在进行中".into()));
                    return;
                }
                let text = ui.get_selected_text().to_string();
                if text.trim().is_empty() {
                    let _ = tx.send(UiEvent::Status("原文为空，先输入或粘贴要翻译的文字".into()));
                    return;
                }
                ui.set_local_busy(true);
                ui.set_local_text("".into());
                let _ = tx.send(UiEvent::Status("正在翻译…".into()));
                let cfg2 = cfg.clone();
                let tx2 = tx.clone();
                thread::spawn(move || run_local_translation(tx2, cfg2, text));
            }
        });
    }

    // ---- 设置弹层 ----
    {
        let w = ui.as_weak();
        let cfg = cfg.clone();
        ui.on_open_settings(move || {
            if let Some(ui) = w.upgrade() {
                let c = cfg.lock().unwrap().clone();
                ui.set_edit_hotkey(c.hotkey.clone().into());
                ui.set_edit_screenshot_hotkey(c.screenshot_hotkey.clone().into());
                ui.set_edit_wrap(c.wrap_enabled);
                ui.set_edit_auto_copy(c.auto_copy);
                ui.set_edit_follow_system(c.theme == "auto");
                ui.set_edit_hide_on_click(c.hide_on_click_outside);
                ui.set_edit_debug(c.debug_mode);
                ui.set_show_settings(true);
            }
        });
    }
    {
        let w = ui.as_weak();
        ui.on_close_settings(move || {
            if let Some(ui) = w.upgrade() {
                ui.set_show_settings(false);
            }
        });
    }
    {
        let w = ui.as_weak();
        ui.on_cancel_settings(move || {
            if let Some(ui) = w.upgrade() {
                ui.set_show_settings(false);
            }
        });
    }
    {
        let cfg = cfg.clone();
        ui.on_quit_app(move || {
            save_config(&cfg.lock().unwrap());
            std::process::exit(0);
        });
    }
    // ---- 标题栏主题切换 ----
    {
        let w = ui.as_weak();
        let cfg = cfg.clone();
        ui.on_toggle_theme(move || {
            if let Some(ui) = w.upgrade() {
                let dark = !ui.get_dark_theme();
                ui.set_dark_theme(dark);
                ui.set_edit_follow_system(false);
                {
                    let mut c = cfg.lock().unwrap();
                    c.theme = if dark { "dark".into() } else { "light".into() };
                    save_config(&c);
                }
                apply_window_chrome(&ui, dark);
                log_line(&format!(
                    "theme toggled -> {}",
                    if dark { "dark" } else { "light" }
                ));
            }
        });
    }
    // ---- 设置：下载模型 / 打开模型文件夹 ----
    {
        ui.on_open_model_link(move || {
            open_url(MODEL_COLLECTION_URL);
        });
    }
    {
        ui.on_open_model_folder(move || {
            let dir = exe_dir().join("models");
            let _ = fs::create_dir_all(&dir);
            let _ = Command::new("explorer.exe").arg(&dir).spawn();
        });
    }
    {
        let w = ui.as_weak();
        let tray_w = tray.as_weak();
        let cfg = cfg.clone();
        let tx = tx.clone();
        let pending = pending_hotkey.clone();
        ui.on_save_settings(move || {
            if let Some(ui) = w.upgrade() {
                let hotkey = ui.get_edit_hotkey().trim().to_string();
                let hotkey = if hotkey.is_empty() {
                    default_hotkey()
                } else {
                    hotkey
                };
                if let Err(e) = parse_hotkey(&hotkey) {
                    let _ = tx.send(UiEvent::Status(format!("划词快捷键格式错误：{e}")));
                    return;
                }
                let screenshot_hotkey = ui.get_edit_screenshot_hotkey().trim().to_string();
                let screenshot_hotkey = if screenshot_hotkey.is_empty() {
                    default_screenshot_hotkey()
                } else {
                    screenshot_hotkey
                };
                if let Err(e) = parse_hotkey(&screenshot_hotkey) {
                    let _ = tx.send(UiEvent::Status(format!("截图快捷键格式错误：{e}")));
                    return;
                }
                if parse_hotkey(&hotkey).ok() == parse_hotkey(&screenshot_hotkey).ok() {
                    let _ = tx.send(UiEvent::Status(
                        "划词快捷键和截图快捷键不能相同".into(),
                    ));
                    return;
                }
                let wrap = ui.get_edit_wrap();
                let auto_copy = ui.get_edit_auto_copy();
                let follow = ui.get_edit_follow_system();
                let hide_on_click = ui.get_edit_hide_on_click();
                let debug_mode = ui.get_edit_debug();
                let theme = if follow {
                    "auto".to_string()
                } else if ui.get_dark_theme() {
                    "dark".to_string()
                } else {
                    "light".to_string()
                };
                {
                    let mut c = cfg.lock().unwrap();
                    c.hotkey = hotkey.clone();
                    c.screenshot_hotkey = screenshot_hotkey.clone();
                    c.wrap_enabled = wrap;
                    c.auto_copy = auto_copy;
                    c.theme = theme.clone();
                    c.hide_on_click_outside = hide_on_click;
                    c.debug_mode = debug_mode;
                    save_config(&c);
                }
                set_debug_logging(debug_mode);
                ui.set_hotkey_text(hotkey.clone().into());
                ui.set_screenshot_hotkey_text(screenshot_hotkey.clone().into());
                ui.set_wrap_enabled(wrap);
                ui.set_auto_copy(auto_copy);
                let dark = if theme == "auto" {
                    is_system_dark_mode()
                } else {
                    theme == "dark"
                };
                ui.set_dark_theme(dark);
                apply_window_chrome(&ui, dark);
                ui.set_show_settings(false);
                if let Some(t) = tray_w.upgrade() {
                    t.set_hotkey_text(hotkey.clone().into());
                    t.set_screenshot_hotkey_text(screenshot_hotkey.clone().into());
                }
                *pending.lock().unwrap() = Some((hotkey, screenshot_hotkey));
                let _ = tx.send(UiEvent::Status("设置已保存".into()));
            }
        });
    }

    // ---- 托盘事件 ----
    {
        let w = ui.as_weak();
        tray.on_show_window(move || {
            if let Some(ui) = w.upgrade() {
                center_window(&ui);
                show_and_focus(&ui);
            }
        });
    }
    {
        let cfg = cfg.clone();
        tray.on_quit(move || {
            save_config(&cfg.lock().unwrap());
            std::process::exit(0);
        });
    }

    // ---- 主循环事件泵（40ms） ----
    let event_timer = Timer::default();
    event_timer.start(TimerMode::Repeated, Duration::from_millis(40), {
        let w = ui.as_weak();
        let rx = rx.clone();
        let tx = tx.clone();
        let cfg = cfg.clone();
        // 流式结束后先滚到底部，再切回可编辑视图，避免跳到顶部。
        let mut pending_scroll = false;
        let mut reveal_after_scroll = false;
        let mut text_drop_registration: Option<text_drop::TextDropRegistration> = None;
        let mut text_drop_attempted = false;
        move || {
            let scroll_this_tick = pending_scroll;
            pending_scroll = false;
            let Some(ui) = w.upgrade() else { return };
            if scroll_this_tick {
                let ch = ui.get_local_content_h();
                let vh = ui.get_local_visible_h();
                let target = if ch > vh { vh - ch } else { 0.0 };
                if (target - ui.get_local_scroll_y()).abs() > 0.5 {
                    ui.set_local_scroll_y(target);
                }
                if reveal_after_scroll {
                    reveal_after_scroll = false;
                    ui.set_local_streaming(false);
                }
            }
            // Pause the visual animations whenever the window is hidden,
            // minimized, or otherwise not visible to the user.
            let stored = WINDOW_HWND.load(Ordering::Relaxed);
            let hwnd = window_hwnd(ui.window())
                .or_else(|| (stored != 0).then(|| HWND(stored as *mut std::ffi::c_void)));
            if let Some(h) = hwnd {
                let active = unsafe { IsWindowVisible(h).as_bool() && !IsIconic(h).as_bool() };
                if ui.get_animation_enabled() != active {
                    ui.set_animation_enabled(active);
                }
            }
            // Slint creates the winit window lazily after the event loop starts,
            // so install the native text drop target on the first real HWND.
            if text_drop_registration.is_none() && !text_drop_attempted {
                if let Some(h) = hwnd {
                    text_drop_attempted = true;
                    match text_drop::register(h, tx.clone()) {
                        Ok(registration) => {
                            log_line(&format!(
                                "native text drop target registered hwnd=0x{:x}",
                                h.0 as usize
                            ));
                            text_drop_registration = Some(registration);
                        }
                        Err(e) => {
                            log_line(&format!("native text drop target unavailable: {e}"));
                        }
                    }
                }
            }
            let mut got_hotkey = false;
            let mut got_screenshot = false;
            {
                let guard = rx.borrow_mut();
                while let Ok(ev) = guard.try_recv() {
                    match ev {
                        UiEvent::HotkeyPressed => got_hotkey = true,
                        UiEvent::ScreenshotHotkey => got_screenshot = true,
                        UiEvent::ScreenshotDone(result, was_visible) => match result {
                            Ok(Some(text)) => {
                                log_line(&format!(
                                    "screenshot OCR completed: {} chars",
                                    text.chars().count()
                                ));
                                ui.set_selected_text(text.clone().into());
                                ui.set_local_text("".into());
                                ui.set_local_speed("".into());
                                ui.set_local_busy(true);
                                ui.set_local_streaming(false);
                                pending_scroll = false;
                                reveal_after_scroll = false;
                                let _ = tx.send(UiEvent::ShowWindowAtCursor);
                                let _ = tx.send(UiEvent::Status(
                                    "截图识别完成，正在翻译…".into(),
                                ));
                                let cfg2 = cfg.clone();
                                let tx2 = tx.clone();
                                thread::spawn(move || {
                                    run_local_translation(tx2, cfg2, text);
                                });
                            }
                            Ok(None) => {
                                log_line("screenshot selection cancelled");
                                ui.set_local_busy(false);
                                ui.set_local_streaming(false);
                                if was_visible {
                                    let _ = tx.send(UiEvent::ShowWindowAtCursor);
                                }
                                let _ = tx.send(UiEvent::Status("已取消截图翻译".into()));
                            }
                            Err(error) => {
                                log_line(&format!("screenshot OCR failed: {error}"));
                                ui.set_local_busy(false);
                                ui.set_local_streaming(false);
                                let _ = tx.send(UiEvent::ShowWindowAtCursor);
                                let _ = tx.send(UiEvent::Status(error));
                            }
                        },
                        UiEvent::ShowWindowAtCursor => {
                            place_window_near_cursor(&ui);
                            show_and_focus(&ui);
                        }
                        UiEvent::SystemTheme(dark) => {
                            let is_auto = cfg.lock().unwrap().theme == "auto";
                            if is_auto && ui.get_dark_theme() != dark {
                                ui.set_dark_theme(dark);
                                apply_window_chrome(&ui, dark);
                                log_line(&format!(
                                    "system theme -> {}",
                                    if dark { "dark" } else { "light" }
                                ));
                            }
                        }
                        UiEvent::ClickOutside => {
                            // 翻译进行中不因点击外部而隐藏。
                            let busy = ui.get_local_busy();
                            if cfg.lock().unwrap().hide_on_click_outside && !busy {
                                ui.set_show_settings(false);
                                ui.set_animation_enabled(false);
                                let _ = ui.hide();
                                log_line("hide on click outside");
                            }
                        }
                        UiEvent::SelectedText(t) => ui.set_selected_text(t.into()),
                        UiEvent::DroppedText(text) => {
                            if ui.get_local_busy() {
                                ui.set_status("翻译仍在进行中，请稍后再拖入文本".into());
                            } else {
                                let text = text.trim().to_string();
                                if text.is_empty() {
                                    ui.set_status("拖入的文本为空".into());
                                } else {
                                    log_line(&format!(
                                        "dropped text: {} chars",
                                        text.chars().count()
                                    ));
                                    ui.set_selected_text(text.clone().into());
                                    ui.set_local_text("".into());
                                    ui.set_local_speed("".into());
                                    ui.set_local_busy(true);
                                    ui.set_local_streaming(false);
                                    pending_scroll = false;
                                    reveal_after_scroll = false;
                                    let _ = tx.send(UiEvent::Status(
                                        "正在翻译拖入的文本…".into(),
                                    ));
                                    let cfg2 = cfg.clone();
                                    let tx2 = tx.clone();
                                    thread::spawn(move || {
                                        run_local_translation(tx2, cfg2, text);
                                    });
                                }
                            }
                        }
                        UiEvent::LocalBusy(b) => {
                            ui.set_local_busy(b);
                            if b {
                                ui.set_local_streaming(false);
                                ui.set_local_speed("".into());
                                pending_scroll = false;
                                reveal_after_scroll = false;
                            }
                        }
                        UiEvent::LocalStream(t) => {
                            if !ui.get_local_streaming() {
                                ui.set_local_streaming(true);
                            }
                            let mut text = ui.get_local_text().to_string();
                            text.push_str(&t);
                            ui.set_local_text(text.into());
                        }
                        UiEvent::LocalResult(Ok(t), speed) => {
                            // 文本一致时无需重复赋值。
                            if ui.get_local_text().as_str() != t.as_str() {
                                ui.set_local_text(t.into());
                            }
                            let speed_text = if speed.is_finite() && speed > 0.0 {
                                format!("{speed:.1} tok/s")
                            } else {
                                String::new()
                            };
                            ui.set_local_speed(speed_text.into());
                            if ui.get_local_streaming() {
                                pending_scroll = true;
                                reveal_after_scroll = true;
                            }
                        }
                        UiEvent::LocalResult(Err(e), _) => {
                            ui.set_local_text(e.into());
                            ui.set_local_speed("".into());
                            ui.set_local_streaming(false);
                        }
                        UiEvent::Status(s) => ui.set_status(s.into()),
                    }
                }
            }
            if got_screenshot {
                if ui.get_local_busy() {
                    log_line("screenshot hotkey ignored while translation is busy");
                    let _ = tx.send(UiEvent::Status(
                        "翻译仍在进行中，请稍后再截图翻译".into(),
                    ));
                } else {
                    let was_visible = window_hwnd(ui.window())
                        .map(|hwnd| unsafe { IsWindowVisible(hwnd).as_bool() })
                        .unwrap_or(false);
                    log_line(&format!(
                        "screenshot hotkey -> hide ui (was_visible={was_visible}) and start capture worker"
                    ));
                    let _ = ui.hide();
                    ui.set_local_busy(true);
                    ui.set_local_streaming(false);
                    pending_scroll = false;
                    reveal_after_scroll = false;
                    let _ = tx.send(UiEvent::Status("正在选择截图区域…".into()));
                    let tx2 = tx.clone();
                    thread::spawn(move || {
                        // Give DWM time to remove the HyWoA window from the
                        // captured desktop before taking the screenshot.
                        thread::sleep(Duration::from_millis(100));
                        let result = (|| -> Result<Option<String>, String> {
                            let Some(region) = screenshot::capture_selection()? else {
                                return Ok(None);
                            };
                            let bmp = screenshot::to_bmp(&region);
                            let payload = ocr::recognize_bmp_in_subprocess(&bmp)?;
                            let text = payload.text.trim().to_string();
                            if text.is_empty() {
                                return Err("截图里没有识别到文字".into());
                            }
                            log_line(&format!(
                                "screenshot OCR ok: chars={} regions={} image={}x{} engine_init_ms={:.0} ocr_ms={:.0}",
                                text.chars().count(),
                                payload.regions.len(),
                                payload.width,
                                payload.height,
                                payload.engine_init_ms,
                                payload.ocr_ms,
                            ));
                            Ok(Some(text))
                        })();
                        let _ = tx2.send(UiEvent::ScreenshotDone(result, was_visible));
                    });
                }
            }
            if got_hotkey {
                if ui.get_local_busy() {
                    log_line("hotkey ignored while local translation is busy");
                } else {
                    log_line("hotkey event -> start selection worker");
                    // 先读取选区，再显示窗口，避免抢焦点。
                    ui.set_selected_text("".into());
                    ui.set_local_text("".into());
                    ui.set_local_speed("".into());
                    ui.set_local_busy(true);
                    ui.set_local_streaming(false);
                    pending_scroll = false;
                    reveal_after_scroll = false;
                    let _ = tx.send(UiEvent::Status("正在获取选中文本…".into()));
                    run_selection_translate(tx.clone(), cfg.clone());
                }
            }
        }
    });

    // ---- 启动时应用置顶 ----
    let topmost_timer = Timer::default();
    {
        let w = ui.as_weak();
        topmost_timer.start(
            TimerMode::SingleShot,
            Duration::from_millis(500),
            move || {
                if let Some(ui) = w.upgrade() {
                    center_window(&ui);
                    apply_topmost(&ui, ui.get_pinned());
                    apply_window_chrome(&ui, ui.get_dark_theme());
                    if let Some(h) = window_hwnd(ui.window()) {
                        WINDOW_HWND.store(h.0 as isize, Ordering::Relaxed);
                    }
                }
            },
        );
    }

    // ---- 热键线程 ----
    spawn_hotkey_thread(pending_hotkey.clone(), tx.clone());
    // ---- 系统主题监听 ----
    spawn_theme_watch(tx.clone());
    // ---- 窗口外点击隐藏 ----
    spawn_click_outside_watch(tx.clone());

    // ---- 模型服务 ----
    if sdk::is_available() {
        log_line(&format!("sdk mode: {:?}", sdk::dll_path()));
        warm_up_sdk(tx.clone(), cfg.clone());
    } else {
        ensure_http_model_service(tx.clone(), cfg.clone());
        spawn_keep_alive(tx.clone(), cfg.clone());
    }

    // 测试用：设置 HYWOA_TEST_TEXT 后自动触发一次翻译（绕过获取选中文本）
    if std::env::var_os("HYWOA_TEST_TEXT").is_some() {
        let tx = tx.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(1500));
            let _ = tx.send(UiEvent::HotkeyPressed);
        });
    }
    // 测试用：只触发热键，不绕过选中文本读取。配合管理员进程中的
    // HYWOA_TEST_BROKER_SELECTION_TEXT 可以验证完整的分工链路。
    if std::env::var_os("HYWOA_TEST_HOTKEY").is_some() {
        let tx = tx.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(1500));
            let _ = tx.send(UiEvent::HotkeyPressed);
        });
    }
    // 测试用：模拟 Alt+G 截图翻译热键，不经过真实按键注入，但会走完整的
    // 截图覆盖层、OCR 子进程、弹窗和本地翻译链路。
    if std::env::var_os("HYWOA_TEST_SCREENSHOT").is_some() {
        let tx = tx.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(1500));
            let _ = tx.send(UiEvent::ScreenshotHotkey);
        });
    }
    // 测试用：模拟一次文本拖入，验证替换原文与自动翻译链路。
    if let Ok(text) = std::env::var("HYWOA_TEST_DROPPED_TEXT") {
        if !text.trim().is_empty() {
            let tx = tx.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(1500));
                let _ = tx.send(UiEvent::DroppedText(text));
            });
        }
    }

    // 测试用：设置 HYWOA_TEST_PREVIEW 后填入演示文本并显示主窗口（用于视觉回归）
    if std::env::var_os("HYWOA_TEST_PREVIEW").is_some() {
        ui.set_selected_text("Synthesize information. Subtract limits. Equal infinity.".into());
        ui.set_local_text("汇聚信息。减去限制。等于无限。".into());
        // Preview fixture: do not fabricate a token rate.  The real local
        // translation path fills local_speed from the measured runtime.
        ui.set_local_speed("".into());
        ui.set_status("界面预览".into());
        ui.set_animation_enabled(true);
        let _ = ui.show();
    }

    // 测试用：设置 HYWOA_TEST_SETTINGS 后直接展开设置浮层（并显示窗口）
    if std::env::var_os("HYWOA_TEST_SETTINGS").is_some() {
        let c = cfg.lock().unwrap().clone();
        ui.set_edit_hotkey(c.hotkey.clone().into());
        ui.set_edit_screenshot_hotkey(c.screenshot_hotkey.clone().into());
        ui.set_edit_wrap(c.wrap_enabled);
        ui.set_edit_auto_copy(c.auto_copy);
        ui.set_edit_follow_system(c.theme == "auto");
        ui.set_edit_hide_on_click(c.hide_on_click_outside);
        ui.set_edit_debug(c.debug_mode);
        ui.set_show_settings(true);
        ui.set_animation_enabled(true);
        let _ = ui.show();
    }

    // 启动时只驻留托盘，窗口保持隐藏。
    slint::run_event_loop()
}

fn main() -> Result<(), slint::PlatformError> {
    // Same-exe OCR subprocess.  It must exit before any UAC, single-instance,
    // broker, or Slint initialization happens.
    if ocr::is_worker_invocation() {
        std::process::exit(ocr::run_worker());
    }

    // The visible UI runs at medium integrity so Windows lets other ordinary
    // programs drop text into it.  The elevated process that started it stays
    // alive as a capture broker.
    let ui_child = broker::is_ui_child();
    let elevated = broker::is_process_elevated();

    // Keep the HTP backend asleep through the whole process tree.  The UI child
    // inherits this value, so it does not need a self-relaunch.
    if std::env::var_os(broker::HEXAGON_ENV).is_none() {
        // SAFETY: no window or worker thread exists yet.
        unsafe { std::env::set_var(broker::HEXAGON_ENV, "0"); }
    }

    let cfg = Arc::new(Mutex::new(load_config()));
    set_debug_logging(cfg.lock().unwrap().debug_mode);

    // Release starts asInvoker so the same executable is allowed to run at
    // medium integrity.  Before showing any UI, ask UAC for the elevated broker
    // instance.  That instance owns the mutex and launches this UI child.
    if !ui_child
        && !elevated
        && !cfg!(debug_assertions)
        && std::env::var_os("HYWOA_NO_ELEVATE").is_none()
    {
        if existing_main_window().is_some() {
            activate_existing_window();
            log_line("launcher: activated the existing UI window");
            return Ok(());
        }
        log_line("launcher: requesting elevation for the privileged broker");
        if request_elevated_broker() {
            log_line("launcher: elevated broker requested; exiting");
            return Ok(());
        }
        log_line(
            "launcher: elevation was canceled or unavailable; starting the UI without the admin broker",
        );
    }

    if ui_child || !elevated {
        if ui_child {
            // Do not let helpers spawned by the UI inherit UI-only mode.
            // SAFETY: no threads or Slint objects exist yet in this process.
            unsafe { std::env::remove_var(broker::UI_CHILD_ENV); }
        } else {
            // Debug builds (and any deliberately non-elevated launch) run the
            // UI directly.  Selected-text capture then has the same integrity
            // as before; Release launched normally uses the broker path below.
            // SAFETY: no threads or Slint objects exist yet in this process.
            unsafe { std::env::remove_var(broker::BROKER_PIPE_ENV); }
        }
        log_line(if ui_child {
            "app start (ui child)"
        } else {
            "app start (direct ui)"
        });
        log_line(&format!("ui role: integrity={:?}", integrity_level()));
        return run_ui(cfg);
    }

    log_line("app start (privileged broker)");
    log_line(&format!("broker role: integrity={:?}", integrity_level()));

    // 单实例：已有实例在跑就唤醒它的窗口并退出。互斥量由常驻的 broker
    // 持有，UI 子进程不再次创建，才能正常完成这个分工。
    let _single_instance = match SingleInstance::new() {
        Ok(instance) => instance,
        Err(e) => {
            log_line(&format!("single-instance: {e}"));
            activate_existing_window();
            return Ok(());
        }
    };

    match broker::run() {
        Ok(()) => Ok(()),
        Err(error) => {
            log_line(&format!("broker failed: {error:#}"));
            Err(slint::PlatformError::Other(error.to_string()))
        }
    }
}
