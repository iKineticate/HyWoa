//! 进程内 GenieX SDK（llama_cpp / NPU）。
//! 依赖 exe 同目录下的 `sdk\geniex.dll` 和 `sdk\llama_cpp`；模型优先用
//! `HYWOA_SDK_MODEL`，其次 `models\*.gguf`，最后 GenieX 缓存。
#![allow(non_snake_case, non_camel_case_types, dead_code)]

use std::ffi::{c_char, c_void, CStr, CString};
use std::fs::File;
use std::io::{self, BufReader, Read};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::Mutex;

#[repr(C)]
struct LlmChatMessage {
    role: *const c_char,
    content: *const c_char,
    tool_calls: *mut c_void,
    tool_call_count: i32,
    tool_call_id: *const c_char,
    tool_name: *const c_char,
    reasoning_content: *const c_char,
}

#[repr(C)]
struct GrammarTrigger {
    trigger_type: i32,
    value: *mut c_char,
    token: i32,
}

#[repr(C)]
struct ChatTemplateGrammar {
    grammar_type: i32,
    grammar: *mut c_char,
    lazy: bool,
    generation_prompt: *mut c_char,
    triggers: *mut GrammarTrigger,
    trigger_count: i32,
    preserved_tokens: *mut i32,
    preserved_token_count: i32,
}

#[repr(C)]
struct ModelConfig {
    n_ctx: i32,
    n_threads: i32,
    n_threads_batch: i32,
    n_batch: i32,
    n_ubatch: i32,
    n_seq_max: i32,
    n_gpu_layers: i32,
    chat_template_path: *const c_char,
    chat_template_content: *const c_char,
    spec_type: *const c_char,
    spec_draft_model: *const c_char,
    spec_n_max: i32,
    spec_n_min: i32,
    spec_p_min: f32,
    power_mode: i32,
    load_mode: *const c_char,
    lazy_mode: *const c_char,
    no_repack: bool,
}

#[repr(C)]
struct LlmCreateInput {
    model_path: *const c_char,
    tokenizer_path: *const c_char,
    config: ModelConfig,
    plugin_id: *const c_char,
    device_id: *const c_char,
}

#[repr(C)]
struct LlmApplyChatTemplateInput {
    messages: *mut LlmChatMessage,
    message_count: i32,
    tools: *const c_char,
    enable_thinking: bool,
    add_generation_prompt: bool,
    parallel_tool_calls: bool,
}

#[repr(C)]
struct LlmApplyChatTemplateOutput {
    formatted_text: *mut c_char,
    chat_template_grammar: ChatTemplateGrammar,
}

#[repr(C)]
struct SamplerConfig {
    temperature: f32,
    top_p: f32,
    top_k: i32,
    min_p: f32,
    repetition_penalty: f32,
    presence_penalty: f32,
    frequency_penalty: f32,
    seed: i32,
    grammar_path: *const c_char,
    grammar_string: *const c_char,
    ignore_eos: bool,
    chat_template_grammar: ChatTemplateGrammar,
    set_fields: u32,
}

#[repr(C)]
struct GenerationConfig {
    max_tokens: i32,
    stop: *const *const c_char,
    stop_count: i32,
    sampler_config: *mut SamplerConfig,
    image_paths: *mut *const c_char,
    image_count: i32,
    audio_paths: *mut *const c_char,
    audio_count: i32,
    sliding_window: bool,
    sliding_window_n_keep: i32,
}

#[repr(C)]
struct LlmGenerateInput {
    prompt_utf8: *const c_char,
    config: *const GenerationConfig,
    on_token: Option<unsafe extern "system" fn(*const c_char, *mut c_void) -> bool>,
    user_data: *mut c_void,
    input_ids: *const i32,
    input_ids_count: i32,
    input_embd: *const f32,
    input_embd_count: i32,
    input_embd_dim: i32,
}

#[repr(C)]
struct GetPluginListOutput {
    plugin_ids: *mut *const c_char,
    plugin_count: i32,
}

#[link(name = "kernel32")]
extern "system" {
    fn LoadLibraryW(lpFileName: *const u16) -> *mut c_void;
    fn GetProcAddress(hModule: *mut c_void, lpProcName: *const c_char) -> *mut c_void;
}

type InitFn = unsafe extern "system" fn() -> i32;
type DeinitFn = unsafe extern "system" fn() -> i32;
type GetErrFn = unsafe extern "system" fn(i32) -> *const c_char;
type GetPluginsFn = unsafe extern "system" fn(*mut GetPluginListOutput) -> i32;
type LlmCreateFn = unsafe extern "system" fn(*const LlmCreateInput, *mut *mut c_void) -> i32;
type LlmApplyFn = unsafe extern "system" fn(
    *mut c_void,
    *const LlmApplyChatTemplateInput,
    *mut LlmApplyChatTemplateOutput,
) -> i32;
type LlmGenerateFn =
    unsafe extern "system" fn(*mut c_void, *const LlmGenerateInput, *mut c_void) -> i32;
type LlmDestroyFn = unsafe extern "system" fn(*mut c_void) -> i32;
type LlmResetFn = unsafe extern "system" fn(*mut c_void) -> i32;
type FreeFn = unsafe extern "system" fn(*mut c_void);

struct Sdk {
    init: InitFn,
    deinit: DeinitFn,
    get_err: GetErrFn,
    get_plugins: GetPluginsFn,
    llm_create: LlmCreateFn,
    llm_apply: LlmApplyFn,
    llm_generate: LlmGenerateFn,
    llm_destroy: LlmDestroyFn,
    llm_reset: LlmResetFn,
    free_fn: FreeFn,
    handle: *mut c_void,
    model_id: String,
}
// geniex_llm 句柄只能串行使用，下面用 Mutex 保护。
unsafe impl Send for Sdk {}

static SDK_STATE: Mutex<Option<Sdk>> = Mutex::new(None);

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// 定位随程序分发的 geniex.dll。
pub fn dll_path() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("HYWOA_SDK_DLL") {
        let p = PathBuf::from(p);
        if p.exists() {
            return Some(p);
        }
    }
    let dir = exe_dir();
    [
        dir.join("sdk").join("geniex.dll"),
        dir.join("geniex.dll"),
        dir.join("runtime").join("geniex.dll"),
    ]
    .into_iter()
    .find(|p| p.exists())
}

pub fn is_available() -> bool {
    dll_path().is_some()
}

/// GGUF 中读到的模型显示信息。
#[derive(Clone, Debug, Default)]
pub struct ModelInfo {
    pub label: String,
    pub info: String,
}

fn gguf_u32<R: Read>(r: &mut R) -> io::Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}
fn gguf_u64<R: Read>(r: &mut R) -> io::Result<u64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b)?;
    Ok(u64::from_le_bytes(b))
}
fn gguf_skip<R: Read>(r: &mut R, mut n: u64) -> io::Result<()> {
    let mut buf = [0u8; 8192];
    while n > 0 {
        let take = n.min(buf.len() as u64) as usize;
        r.read_exact(&mut buf[..take])?;
        n -= take as u64;
    }
    Ok(())
}
fn gguf_string<R: Read>(r: &mut R) -> io::Result<String> {
    let n = gguf_u64(r)?;
    if n > 64 * 1024 * 1024 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "GGUF string too large",
        ));
    }
    let mut b = vec![0u8; n as usize];
    r.read_exact(&mut b)?;
    Ok(String::from_utf8_lossy(&b).into_owned())
}
fn gguf_skip_value<R: Read>(r: &mut R, ty: u32) -> io::Result<()> {
    match ty {
        0 | 1 | 7 => gguf_skip(r, 1),
        2 | 3 => gguf_skip(r, 2),
        4..=6 => gguf_skip(r, 4),
        8 => {
            let n = gguf_u64(r)?;
            gguf_skip(r, n)
        }
        9 => {
            let elem = gguf_u32(r)?;
            let count = gguf_u64(r)?;
            for _ in 0..count {
                gguf_skip_value(r, elem)?;
            }
            Ok(())
        }
        10..=12 => gguf_skip(r, 8),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unknown GGUF value type",
        )),
    }
}
fn gguf_quant(ft: u32) -> &'static str {
    match ft {
        0 => "F32",
        1 => "F16",
        2 => "Q4_0",
        3 => "Q4_1",
        7 => "Q8_0",
        8 => "Q5_0",
        9 => "Q5_1",
        10 => "Q2_K",
        11 => "Q3_K_S",
        12 => "Q3_K_M",
        13 => "Q3_K_L",
        14 => "Q4_K_S",
        15 => "Q4_K_M",
        16 => "Q5_K_S",
        17 => "Q5_K_M",
        18 => "Q6_K",
        19 => "IQ2_XXS",
        20 => "IQ2_XS",
        21 => "IQ3_XXS",
        22 => "IQ1_S",
        23 => "IQ4_NL",
        24 => "IQ3_S",
        25 => "IQ2_S",
        26 => "IQ4_XS",
        27 => "I8",
        28 => "I16",
        29 => "BF16",
        _ => "GGUF",
    }
}
fn gguf_model_label(base: &str, size: &str) -> String {
    let base = base.strip_prefix("tencent.").unwrap_or(base).trim();
    if base.is_empty() {
        return "未知模型".into();
    }
    let size = size.trim();
    if !size.is_empty() && !base.to_lowercase().contains(&size.to_lowercase()) {
        format!("{base}-{size}")
    } else {
        base.to_string()
    }
}

/// 读取 GGUF 的 general.* 元数据，得到实际模型名。
pub fn probe_model(path: &Path) -> Option<ModelInfo> {
    let mut r = BufReader::new(File::open(path).ok()?);
    let mut magic = [0u8; 4];
    r.read_exact(&mut magic).ok()?;
    if &magic != b"GGUF" {
        return None;
    }
    let _version = gguf_u32(&mut r).ok()?;
    let _tensors = gguf_u64(&mut r).ok()?;
    let kv_count = gguf_u64(&mut r).ok()?;
    let mut name: Option<String> = None;
    let mut base: Option<String> = None;
    let mut size: Option<String> = None;
    let mut file_type: Option<u32> = None;
    for _ in 0..kv_count {
        let key = gguf_string(&mut r).ok()?;
        let ty = gguf_u32(&mut r).ok()?;
        match (key.as_str(), ty) {
            ("general.name", 8) => name = Some(gguf_string(&mut r).ok()?),
            ("general.basename", 8) => base = Some(gguf_string(&mut r).ok()?),
            ("general.size_label", 8) => size = Some(gguf_string(&mut r).ok()?),
            ("general.file_type", 4) => file_type = Some(gguf_u32(&mut r).ok()?),
            _ => gguf_skip_value(&mut r, ty).ok()?,
        }
        if (name.is_some() || base.is_some()) && size.is_some() && file_type.is_some() {
            break;
        }
    }
    let raw = base.or(name).unwrap_or_default();
    let label = gguf_model_label(&raw, size.as_deref().unwrap_or(""));
    let quant = file_type.map(gguf_quant).unwrap_or("GGUF");
    let info = format!("{label} · {quant}");
    Some(ModelInfo { label, info })
}

fn pick_gguf(dir: &Path) -> Option<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.extension()
                .map(|e| e.eq_ignore_ascii_case("gguf"))
                .unwrap_or(false)
        })
        .collect();
    // 多个 .gguf 时取最近修改的。
    files.sort_by(|a, b| {
        let ma = a.metadata().and_then(|m| m.modified()).ok();
        let mb = b.metadata().and_then(|m| m.modified()).ok();
        mb.cmp(&ma).then_with(|| a.cmp(b))
    });
    files.into_iter().next()
}

pub fn resolve_model_path(model_id: &str) -> Option<PathBuf> {
    if let Ok(p) = std::env::var("HYWOA_SDK_MODEL") {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Some(p);
        }
    }
    // 1) exe 同目录的 models\，其次 exe 目录。
    let dir = exe_dir();
    for d in [dir.join("models"), dir] {
        if let Some(p) = pick_gguf(&d) {
            return Some(p);
        }
    }
    // 2) GenieX 缓存目录。
    let repo = model_id.split(':').next().unwrap_or(model_id);
    let home = std::env::var_os("USERPROFILE")?;
    let models = PathBuf::from(home)
        .join(".cache")
        .join("geniex")
        .join("models");
    pick_gguf(&models.join(repo))
}

/// 返回 (标题用模型名, 设置页的“模型名 · 量化”)。
pub fn detect_model(model_id: &str) -> (String, String) {
    if let Some(p) = resolve_model_path(model_id) {
        if let Some(info) = probe_model(&p) {
            return (info.label, info.info);
        }
        let stem = p
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "未知模型".into());
        return (stem.clone(), stem);
    }
    ("未找到模型".into(), "未找到本地模型".into())
}

fn resolve_symbol<T: Copy>(module: *mut c_void, name: &str) -> Result<T, String> {
    let c = CString::new(name).unwrap();
    let p = unsafe { GetProcAddress(module, c.as_ptr()) };
    if p.is_null() {
        return Err(format!("SDK 缺少符号 {name}"));
    }
    let out: T = unsafe { std::mem::transmute_copy(&p) };
    Ok(out)
}

fn error_text(sdk: &Sdk, code: i32) -> String {
    unsafe {
        let p = (sdk.get_err)(code);
        if p.is_null() {
            format!("SDK 错误 {code}")
        } else {
            CStr::from_ptr(p).to_string_lossy().to_string()
        }
    }
}

fn load_llm(model_id: &str) -> Result<Sdk, String> {
    // 让 HTP 后端睡眠等待，降低 CPU 占用。
    if std::env::var_os("GGML_HEXAGON_OPPOLL").is_none() {
        std::env::set_var("GGML_HEXAGON_OPPOLL", "0");
    }
    crate::log_line(&format!(
        "sdk: GGML_HEXAGON_OPPOLL={:?}",
        std::env::var("GGML_HEXAGON_OPPOLL")
    ));
    let dll = dll_path().ok_or_else(|| "没有找到 sdk\\geniex.dll".to_string())?;
    let model_path =
        resolve_model_path(model_id).ok_or_else(|| format!("找不到本地模型文件：{model_id}"))?;
    let dll_abs = std::fs::canonicalize(&dll)
        .map(|p| p.to_string_lossy().trim_start_matches(r"\\?\").to_string())
        .unwrap_or_else(|_| dll.to_string_lossy().to_string());
    let model_abs = model_path.to_string_lossy().to_string();

    let hmodule = unsafe { LoadLibraryW(to_wide(&dll_abs).as_ptr()) };
    if hmodule.is_null() {
        return Err(format!(
            "加载 {dll_abs} 失败：{}",
            std::io::Error::last_os_error()
        ));
    }
    let init: InitFn = resolve_symbol(hmodule, "geniex_init")?;
    let deinit: DeinitFn = resolve_symbol(hmodule, "geniex_deinit")?;
    let get_err: GetErrFn = resolve_symbol(hmodule, "geniex_get_error_message")?;
    let get_plugins: GetPluginsFn = resolve_symbol(hmodule, "geniex_get_plugin_list")?;
    let llm_create: LlmCreateFn = resolve_symbol(hmodule, "geniex_llm_create")?;
    let llm_apply: LlmApplyFn = resolve_symbol(hmodule, "geniex_llm_apply_chat_template")?;
    let llm_generate: LlmGenerateFn = resolve_symbol(hmodule, "geniex_llm_generate")?;
    let llm_destroy: LlmDestroyFn = resolve_symbol(hmodule, "geniex_llm_destroy")?;
    let llm_reset: LlmResetFn = resolve_symbol(hmodule, "geniex_llm_reset")?;
    let free_fn: FreeFn = resolve_symbol(hmodule, "geniex_free")?;

    let rc = unsafe { init() };
    if rc != 0 {
        return Err(format!("geniex_init 失败：{rc}"));
    }

    // 确认存在 llama_cpp 插件。
    let mut list = GetPluginListOutput {
        plugin_ids: ptr::null_mut(),
        plugin_count: 0,
    };
    let rc = unsafe { get_plugins(&mut list) };
    let mut has_llama = false;
    if rc == 0 && !list.plugin_ids.is_null() {
        for i in 0..list.plugin_count {
            let p = unsafe { *list.plugin_ids.add(i as usize) };
            if !p.is_null() {
                let name = unsafe { CStr::from_ptr(p).to_string_lossy().to_string() };
                if name == "llama_cpp" {
                    has_llama = true;
                }
            }
        }
        unsafe { free_fn(list.plugin_ids as *mut c_void) };
    }
    if !has_llama {
        unsafe { deinit() };
        return Err("SDK 里没有找到 llama_cpp 插件（检查 sdk\\llama_cpp 目录）".into());
    }

    let model_c = CString::new(model_abs.clone()).map_err(|e| e.to_string())?;
    let plugin_c = CString::new("llama_cpp").unwrap();
    let device_c = CString::new("HTP0").unwrap();
    let config = ModelConfig {
        n_ctx: 4096,
        n_threads: 4,
        n_threads_batch: 8,
        n_batch: 2048,
        n_ubatch: 1024,
        n_seq_max: 1,
        n_gpu_layers: -1,
        chat_template_path: ptr::null(),
        chat_template_content: ptr::null(),
        spec_type: ptr::null(),
        spec_draft_model: ptr::null(),
        spec_n_max: 0,
        spec_n_min: 0,
        spec_p_min: 0.0,
        power_mode: 7, // BURST
        load_mode: ptr::null(),
        lazy_mode: ptr::null(),
        no_repack: false,
    };
    let create = LlmCreateInput {
        model_path: model_c.as_ptr(),
        tokenizer_path: model_c.as_ptr(),
        config,
        plugin_id: plugin_c.as_ptr(),
        device_id: device_c.as_ptr(),
    };
    let mut handle: *mut c_void = ptr::null_mut();
    let rc = unsafe { llm_create(&create, &mut handle) };
    if rc != 0 {
        let msg = {
            let tmp = Sdk {
                init,
                deinit,
                get_err,
                get_plugins,
                llm_create,
                llm_apply,
                llm_generate,
                llm_destroy,
                llm_reset,
                free_fn,
                handle: ptr::null_mut(),
                model_id: String::new(),
            };
            error_text(&tmp, rc)
        };
        unsafe { deinit() };
        return Err(format!("模型加载失败（{rc}）：{msg}"));
    }

    crate::log_line(&format!(
        "sdk: loaded {} + {} (llama_cpp/HTP0)",
        dll_abs, model_abs
    ));

    Ok(Sdk {
        init,
        deinit,
        get_err,
        get_plugins,
        llm_create,
        llm_apply,
        llm_generate,
        llm_destroy,
        llm_reset,
        free_fn,
        handle,
        model_id: model_id.to_string(),
    })
}

struct TokenSink<'a> {
    buf: String,
    on: Option<&'a mut dyn FnMut(&str)>,
}

unsafe extern "system" fn token_cb(token: *const c_char, user: *mut c_void) -> bool {
    if token.is_null() || user.is_null() {
        return true;
    }
    let s = CStr::from_ptr(token).to_string_lossy();
    let sink = &mut *(user as *mut TokenSink);
    sink.buf.push_str(&s);
    if let Some(f) = sink.on.as_mut() {
        f(&s);
    }
    true
}

unsafe fn free_template_output(sdk: &Sdk, out: &mut LlmApplyChatTemplateOutput) {
    if !out.formatted_text.is_null() {
        (sdk.free_fn)(out.formatted_text as *mut c_void);
        out.formatted_text = ptr::null_mut();
    }
    let g = &mut out.chat_template_grammar;
    if !g.grammar.is_null() {
        (sdk.free_fn)(g.grammar as *mut c_void);
    }
    if !g.generation_prompt.is_null() {
        (sdk.free_fn)(g.generation_prompt as *mut c_void);
    }
    if !g.triggers.is_null() {
        (sdk.free_fn)(g.triggers as *mut c_void);
    }
    if !g.preserved_tokens.is_null() {
        (sdk.free_fn)(g.preserved_tokens as *mut c_void);
    }
}

fn apply_template(sdk: &Sdk, prompt: &str) -> Result<String, String> {
    let role = CString::new("user").unwrap();
    let content = CString::new(prompt).map_err(|e| format!("prompt 非法：{e}"))?;
    let mut msg = LlmChatMessage {
        role: role.as_ptr(),
        content: content.as_ptr(),
        tool_calls: ptr::null_mut(),
        tool_call_count: 0,
        tool_call_id: ptr::null(),
        tool_name: ptr::null(),
        reasoning_content: ptr::null(),
    };
    let input = LlmApplyChatTemplateInput {
        messages: &mut msg,
        message_count: 1,
        tools: ptr::null(),
        enable_thinking: false,
        add_generation_prompt: true,
        parallel_tool_calls: false,
    };
    let mut out: LlmApplyChatTemplateOutput = unsafe { std::mem::zeroed() };
    let rc = unsafe { (sdk.llm_apply)(sdk.handle, &input, &mut out) };
    if rc != 0 {
        return Err(format!("apply_chat_template 失败：{}", error_text(sdk, rc)));
    }
    let text = if out.formatted_text.is_null() {
        String::new()
    } else {
        unsafe {
            CStr::from_ptr(out.formatted_text)
                .to_string_lossy()
                .to_string()
        }
    };
    unsafe { free_template_output(sdk, &mut out) };
    if text.is_empty() {
        return Err("chat template 输出为空".into());
    }
    Ok(text)
}

fn generate(
    sdk: &Sdk,
    formatted: &str,
    max_tokens: u32,
    on: Option<&mut dyn FnMut(&str)>,
) -> Result<(String, f64), String> {
    let mut sampler = SamplerConfig {
        temperature: 0.0,
        top_p: 0.0,
        top_k: 0,
        min_p: 0.0,
        repetition_penalty: 0.0,
        presence_penalty: 0.0,
        frequency_penalty: 0.0,
        seed: 0,
        grammar_path: ptr::null(),
        grammar_string: ptr::null(),
        ignore_eos: false,
        chat_template_grammar: unsafe { std::mem::zeroed() },
        set_fields: 1, // temperature=0 强制贪心
    };
    let cfg = GenerationConfig {
        max_tokens: max_tokens.clamp(1, 2048) as i32,
        stop: ptr::null(),
        stop_count: 0,
        sampler_config: &mut sampler,
        image_paths: ptr::null_mut(),
        image_count: 0,
        audio_paths: ptr::null_mut(),
        audio_count: 0,
        sliding_window: false,
        sliding_window_n_keep: 0,
    };
    let prompt_c = CString::new(formatted).map_err(|e| format!("prompt 非法：{e}"))?;
    let mut sink = TokenSink {
        buf: String::new(),
        on,
    };
    let input = LlmGenerateInput {
        prompt_utf8: prompt_c.as_ptr(),
        config: &cfg,
        on_token: Some(token_cb),
        user_data: &mut sink as *mut TokenSink as *mut c_void,
        input_ids: ptr::null(),
        input_ids_count: 0,
        input_embd: ptr::null(),
        input_embd_count: 0,
        input_embd_dim: 0,
    };
    // 输出缓冲区：full_text 指针后跟 ProfileData。
    let mut outbuf = [0u64; 128];
    let rc = unsafe {
        (sdk.llm_reset)(sdk.handle);
        (sdk.llm_generate)(sdk.handle, &input, outbuf.as_mut_ptr() as *mut c_void)
    };
    if rc != 0 {
        return Err(format!("生成失败：{}", error_text(sdk, rc)));
    }
    let full_ptr = unsafe { *(outbuf.as_ptr() as *const *mut c_char) };
    // ProfileData 记录 prefill/decode 用时与速度。
    let (prefill_us, decode_us, prompt_tokens, gen_tokens, prefill_speed, decode_speed) = unsafe {
        let base = outbuf.as_ptr() as *const u8;
        let p = base.add(8) as *const i64;
        (
            *p.add(2),
            *p.add(3),
            *p.add(4),
            *p.add(6),
            *(base.add(8 + 56) as *const f64),
            *(base.add(8 + 64) as *const f64),
        )
    };
    crate::log_line(&format!(
        "sdk gen: prefill {:.2}s ({} tok, {:.1} tok/s) decode {:.2}s ({} tok, {:.1} tok/s)",
        prefill_us as f64 / 1e6,
        prompt_tokens,
        prefill_speed,
        decode_us as f64 / 1e6,
        gen_tokens,
        decode_speed
    ));
    let mut result = sink.buf;
    if !full_ptr.is_null() {
        if result.trim().is_empty() {
            result = unsafe { CStr::from_ptr(full_ptr).to_string_lossy().to_string() };
        }
        unsafe { (sdk.free_fn)(full_ptr as *mut c_void) };
    }
    if result.trim().is_empty() {
        return Err("模型返回内容为空".into());
    }
    Ok((result, decode_speed))
}

fn ensure_loaded(model_id: &str) -> Result<(), String> {
    let mut guard = SDK_STATE.lock().map_err(|_| "SDK 状态锁失败".to_string())?;
    if let Some(sdk) = guard.as_mut() {
        if sdk.model_id != model_id {
            // 换模型时先释放旧实例。
            unsafe {
                (sdk.llm_destroy)(sdk.handle);
                (sdk.deinit)();
            }
            *guard = None;
        }
    }
    if guard.is_none() {
        *guard = Some(load_llm(model_id)?);
    }
    Ok(())
}

/// 启动时预加载模型（不生成内容）。
pub fn warm_up(model_id: &str) -> Result<(), String> {
    ensure_loaded(model_id)
}

/// 用本地模型翻译文本（进程内 NPU）。
pub fn translate(model_id: &str, prompt: &str, max_tokens: u32) -> Result<String, String> {
    ensure_loaded(model_id)?;
    let guard = SDK_STATE.lock().map_err(|_| "SDK 状态锁失败".to_string())?;
    let sdk = guard.as_ref().ok_or_else(|| "SDK 未初始化".to_string())?;
    let formatted = apply_template(sdk, prompt)?;
    generate(sdk, &formatted, max_tokens, None).map(|(text, _)| text)
}

/// 流式翻译：每生成一个 token 就调用一次 `on_token`（作用在后台线程里）。
/// 返回 (译文, decode tok/s)；tok/s 来自 GenieX 的 ProfileData。
pub fn translate_streaming(
    model_id: &str,
    prompt: &str,
    max_tokens: u32,
    on_token: &mut dyn FnMut(&str),
) -> Result<(String, f64), String> {
    ensure_loaded(model_id)?;
    let guard = SDK_STATE.lock().map_err(|_| "SDK 状态锁失败".to_string())?;
    let sdk = guard.as_ref().ok_or_else(|| "SDK 未初始化".to_string())?;
    let formatted = apply_template(sdk, prompt)?;
    generate(sdk, &formatted, max_tokens, Some(on_token))
}
