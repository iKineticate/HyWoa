//! Privilege-separated desktop UI and text-capture broker.
//!
//! Windows blocks OLE drag-and-drop from a medium-integrity process into an
//! elevated window.  A UIAccess token does not remove that OLE restriction, so
//! the process that owns the visible translation window must run at medium
//! integrity.  The bootstrap process stays elevated and serves selected-text
//! capture requests over a local named pipe; the UI process can therefore both
//! receive ordinary text drops and read selections from elevated programs.

use std::ffi::c_void;
use std::mem::size_of;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::os::windows::ffi::OsStrExt;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use windows::core::{w, PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, LocalFree, ERROR_NOT_ALL_ASSIGNED, ERROR_PIPE_CONNECTED, HANDLE,
    HLOCAL, WAIT_OBJECT_0,
};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
    ConvertStringSidToSidW, SDDL_REVISION_1,
};
use windows::Win32::Security::{
    AdjustTokenPrivileges, CreateRestrictedToken, DuplicateTokenEx, GetLengthSid,
    GetTokenInformation, LookupPrivilegeValueW, SecurityImpersonation, SetTokenInformation,
    TokenElevation, TokenIntegrityLevel, TokenPrimary, TokenUser, DISABLE_MAX_PRIVILEGE,
    PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES, SE_IMPERSONATE_NAME, SE_PRIVILEGE_ENABLED,
    SID_AND_ATTRIBUTES, TOKEN_ADJUST_PRIVILEGES, TOKEN_ALL_ACCESS, TOKEN_DUPLICATE,
    TOKEN_ELEVATION, TOKEN_MANDATORY_LABEL, TOKEN_PRIVILEGES, TOKEN_QUERY, TOKEN_USER,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FlushFileBuffers, ReadFile, WriteFile, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_NONE,
    OPEN_EXISTING, PIPE_ACCESS_DUPLEX,
};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientProcessId, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};
use windows::Win32::System::SystemServices::SE_GROUP_INTEGRITY;
use windows::Win32::System::Threading::{
    CreateProcessWithTokenW, GetCurrentProcess, GetCurrentProcessId, OpenProcess, OpenProcessToken,
    TerminateProcess, WaitForSingleObject, CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, INFINITE,
    PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, STARTUPINFOW,
};
use windows::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE};
use windows::Win32::UI::WindowsAndMessaging::{GetShellWindow, GetWindowThreadProcessId};

use crate::log_line;

/// Set only for the medium-integrity UI process created by the broker.
pub const UI_CHILD_ENV: &str = "HYWOA_UI_CHILD";
/// Named pipe endpoint inherited by the UI process.
pub const BROKER_PIPE_ENV: &str = "HYWOA_BROKER_PIPE";
/// The environment variable read by the local translation SDK.
pub const HEXAGON_ENV: &str = "GGML_HEXAGON_OPPOLL";

const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

struct OwnedHandle(HANDLE);

// SAFETY: this wrapper has exclusive ownership of an OS handle.  Win32 handles
// may be used from another thread; no thread-affine data is stored here.
unsafe impl Send for OwnedHandle {}

impl OwnedHandle {
    fn new(handle: HANDLE) -> Self {
        Self(handle)
    }

    fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

fn to_wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn is_ui_child() -> bool {
    std::env::var_os(UI_CHILD_ENV).is_some()
}

pub fn broker_pipe_name() -> Option<String> {
    std::env::var(BROKER_PIPE_ENV).ok()
}

/// Returns whether this process currently has an elevated token.
pub fn is_process_elevated() -> bool {
    let mut token = HANDLE::default();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.is_err() {
        return false;
    }
    let token = OwnedHandle::new(token);
    let mut elevation = TOKEN_ELEVATION::default();
    let mut returned = 0u32;
    let result = unsafe {
        GetTokenInformation(
            token.raw(),
            TokenElevation,
            Some(&mut elevation as *mut _ as *mut c_void),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned,
        )
    };
    result.is_ok() && elevation.TokenIsElevated != 0
}

/// The elevated side of the text-capture channel.
pub fn run() -> Result<()> {
    let pipe_name = format!(
        r"\\.\pipe\HyWoA-broker-{}-{}",
        unsafe { GetCurrentProcessId() },
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );

    let ui = spawn_ui_process(&pipe_name)?;
    let sddl = pipe_sddl(&ui.user_sid);
    if let Err(error) = start_pipe_server(
        pipe_name,
        Some(ui.pid),
        Some(sddl),
        capture_selected_text,
    ) {
        unsafe {
            let _ = TerminateProcess(ui.process.raw(), 1);
        }
        return Err(error.context("starting the capture pipe for the UI failed"));
    }
    log_line(&format!(
        "broker: capture pipe ready worker_pid={} ui_pid={}",
        unsafe { GetCurrentProcessId() },
        ui.pid
    ));
    log_line(&format!(
        "broker: medium-integrity UI process created pid={}",
        ui.pid
    ));

    let wait = unsafe { WaitForSingleObject(ui.process.raw(), INFINITE) };
    if wait != WAIT_OBJECT_0 {
        return Err(anyhow!("waiting for the UI process failed: {wait:?}"));
    }
    log_line("broker: UI process exited; shutting down");
    Ok(())
}

/// Calls the privileged selected-text capture implementation.  This runs on a
/// pipe handler thread in the elevated worker process.
fn capture_selected_text() -> Result<String, String> {
    // 测试用：不走 UIA/剪贴板，但仍经过完整的 UI → 命名管道 → 管理员进程链路。
    if let Ok(text) = std::env::var("HYWOA_TEST_BROKER_SELECTION_TEXT") {
        return Ok(text);
    }
    on_selected_text::get_selected_text()
        .map(|text| text.trim().to_string())
        .map_err(|error| error.to_string())
}

struct UiProcess {
    pid: u32,
    process: OwnedHandle,
    user_sid: String,
}

fn token_user_sid(token: HANDLE) -> Option<String> {
    let mut needed = 0u32;
    let _ = unsafe {
        GetTokenInformation(token, TokenUser, None, 0, &mut needed)
    };
    if needed == 0 {
        return None;
    }
    let mut buffer = vec![0u8; needed as usize];
    unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            Some(buffer.as_mut_ptr() as *mut c_void),
            needed,
            &mut needed,
        )
    }
    .ok()?;
    let user = unsafe { &*(buffer.as_ptr() as *const TOKEN_USER) };
    let mut sid_string = PWSTR::null();
    unsafe {
        ConvertSidToStringSidW(user.User.Sid, &mut sid_string).ok()?;
    }
    let result = unsafe { sid_string.to_string().ok() };
    unsafe {
        let _ = LocalFree(Some(HLOCAL(sid_string.0 as _)));
    }
    result
}

fn pipe_sddl(ui_user_sid: &str) -> String {
    // Only SYSTEM and the user that owns the UI token may open the pipe.
    // The Medium mandatory label overrides the high-integrity default so the
    // ordinary-permission UI can connect.  The server additionally checks that
    // the client process id is the UI child it launched.
    format!("D:P(A;;FA;;;SY)(A;;FA;;;{ui_user_sid})S:(ML;;NW;;;ME)")
}

fn token_is_elevated(token: HANDLE) -> Option<bool> {
    let mut elevation = TOKEN_ELEVATION::default();
    let mut returned = 0u32;
    unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elevation as *mut _ as *mut c_void),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned,
        )
    }
    .ok()?;
    Some(elevation.TokenIsElevated != 0)
}

/// Duplicates the desktop shell's ordinary-permission primary token.
///
/// The UAC linked-token API does not hand out a usable primary token to an
/// ordinary elevated administrator without SeTcbPrivilege.  Explorer already
/// runs with the same user's UAC-filtered medium-integrity token, which is
/// exactly the context the visible UI needs.
fn shell_medium_ui_token() -> Option<(OwnedHandle, String)> {
    let shell = unsafe { GetShellWindow() };
    if shell.0.is_null() {
        log_line("broker: no desktop shell window found for the UI token");
        return None;
    }
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(shell, Some(&mut pid));
    }
    if pid == 0 {
        log_line("broker: the desktop shell has no process id");
        return None;
    }
    let process = match unsafe {
        OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)
    } {
        Ok(process) => OwnedHandle::new(process),
        Err(error) => {
            log_line(&format!(
                "broker: cannot open the desktop shell process pid={pid}: {error}"
            ));
            return None;
        }
    };
    let mut token = HANDLE::default();
    if let Err(error) = unsafe {
        OpenProcessToken(
            process.raw(),
            TOKEN_DUPLICATE | TOKEN_QUERY,
            &mut token,
        )
    } {
        log_line(&format!(
            "broker: cannot open the desktop shell token pid={pid}: {error}"
        ));
        return None;
    }
    let token = OwnedHandle::new(token);

    let mut primary = HANDLE::default();
    if let Err(error) = unsafe {
        DuplicateTokenEx(
            token.raw(),
            TOKEN_ALL_ACCESS,
            None,
            SecurityImpersonation,
            TokenPrimary,
            &mut primary,
        )
    } {
        log_line(&format!(
            "broker: cannot duplicate the desktop shell token pid={pid}: {error}"
        ));
        return None;
    }
    let primary = OwnedHandle::new(primary);
    match token_is_elevated(primary.raw()) {
        Some(false) => {
            let user_sid = match token_user_sid(primary.raw()) {
                Some(sid) => sid,
                None => {
                    log_line("broker: cannot read the desktop shell token user SID");
                    return None;
                }
            };
            Some((primary, user_sid))
        }
        Some(true) => {
            log_line(
                "broker: desktop shell token is elevated; looking for a different medium token",
            );
            None
        }
        None => {
            log_line("broker: cannot read desktop shell token elevation");
            None
        }
    }
}

/// Creates a medium-integrity, UAC-filtered primary token for the UI process.
///
/// The token belongs to the same user as the elevated broker, but has the
/// Administrators group denied and all privileges disabled.  That keeps the
/// visible window at ordinary integrity so Windows permits OLE text drops from
/// other ordinary applications.
fn create_medium_ui_token() -> Result<(OwnedHandle, String)> {
    let mut own_token = HANDLE::default();
    unsafe {
        OpenProcessToken(GetCurrentProcess(), TOKEN_DUPLICATE | TOKEN_QUERY, &mut own_token)
            .context("OpenProcessToken for the UI token failed")?;
    }
    let own_token = OwnedHandle::new(own_token);

    if let Some(shell_token) = shell_medium_ui_token() {
        log_line("broker: using the desktop shell's medium-integrity token");
        return Ok(shell_token);
    }

    log_line("broker: no medium shell token; deriving a restricted medium-integrity token");
    let mut admin_sid = PSID::default();
    unsafe {
        ConvertStringSidToSidW(w!("S-1-5-32-544"), &mut admin_sid)
            .context("ConvertStringSidToSidW(Administrators) failed")?;
    }
    let disable_admin = [SID_AND_ATTRIBUTES {
        Sid: admin_sid,
        Attributes: 0,
    }];
    let mut restricted = HANDLE::default();
    let restricted_result = unsafe {
        CreateRestrictedToken(
            own_token.raw(),
            DISABLE_MAX_PRIVILEGE,
            Some(&disable_admin),
            None,
            None,
            &mut restricted,
        )
    };
    unsafe {
        let _ = LocalFree(Some(HLOCAL(admin_sid.0)));
    }
    restricted_result.context("CreateRestrictedToken failed")?;
    let restricted = OwnedHandle::new(restricted);

    let mut primary = HANDLE::default();
    unsafe {
        DuplicateTokenEx(
            restricted.raw(),
            TOKEN_ALL_ACCESS,
            None,
            SecurityImpersonation,
            TokenPrimary,
            &mut primary,
        )
        .context("DuplicateTokenEx(TokenPrimary) failed for the UI token")?;
    }
    let primary = OwnedHandle::new(primary);

    let mut medium_sid = PSID::default();
    unsafe {
        ConvertStringSidToSidW(w!("S-1-16-8192"), &mut medium_sid)
            .context("ConvertStringSidToSidW(Medium integrity) failed")?;
    }
    let mut label = TOKEN_MANDATORY_LABEL::default();
    label.Label.Sid = medium_sid;
    label.Label.Attributes = SE_GROUP_INTEGRITY as u32;
    let label_size = size_of::<TOKEN_MANDATORY_LABEL>() as u32 + unsafe { GetLengthSid(medium_sid) };
    let integrity_result = unsafe {
        SetTokenInformation(
            primary.raw(),
            TokenIntegrityLevel,
            &label as *const TOKEN_MANDATORY_LABEL as *const c_void,
            label_size,
        )
    };
    unsafe {
        let _ = LocalFree(Some(HLOCAL(medium_sid.0)));
    }
    integrity_result.context("SetTokenInformation(TokenIntegrityLevel=Medium) failed")?;

    // Without a UAC linked token (for example when UAC is disabled) the derived
    // token can still report TokenElevation=1.  Its integrity level is Medium,
    // which is what USER uses for the UIPI UI privilege level.
    if token_is_elevated(primary.raw()) == Some(true) {
        log_line("broker: warning: derived medium token still reports TokenElevation=1");
    }

    let user_sid = token_user_sid(primary.raw())
        .ok_or_else(|| anyhow!("cannot read the derived UI token user SID"))?;
    Ok((primary, user_sid))
}

/// Enables a privilege on the broker's own process token.
fn enable_process_privilege(name: PCWSTR) -> Result<()> {
    let mut token = HANDLE::default();
    unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        )
        .context("OpenProcessToken for privilege adjustment failed")?;
    }
    let token = OwnedHandle::new(token);
    let mut privileges = TOKEN_PRIVILEGES::default();
    privileges.PrivilegeCount = 1;
    unsafe {
        LookupPrivilegeValueW(
            PCWSTR::null(),
            name,
            &mut privileges.Privileges[0].Luid,
        )
        .context("LookupPrivilegeValueW failed")?;
    }
    privileges.Privileges[0].Attributes = SE_PRIVILEGE_ENABLED;
    unsafe {
        AdjustTokenPrivileges(
            token.raw(),
            false,
            Some(&privileges as *const TOKEN_PRIVILEGES),
            0,
            None,
            None,
        )
        .context("AdjustTokenPrivileges failed")?;
        if GetLastError() == ERROR_NOT_ALL_ASSIGNED {
            bail!("the broker token does not contain the requested privilege");
        }
    }
    Ok(())
}

/// Builds a Unicode environment block from the worker's environment plus the
/// three variables the UI child needs.  Keeping this explicit avoids changing
/// the worker's process-wide environment after the pipe threads have started.
fn ui_environment(pipe_name: &str) -> Vec<u16> {
    let mut variables: BTreeMap<String, (OsString, OsString)> = BTreeMap::new();
    for (key, value) in std::env::vars_os() {
        let sort_key = key.to_string_lossy().to_uppercase();
        variables.insert(sort_key, (key, value));
    }
    for (key, value) in [
        (UI_CHILD_ENV, "1"),
        (BROKER_PIPE_ENV, pipe_name),
        (HEXAGON_ENV, "0"),
    ] {
        variables.insert(
            key.to_uppercase(),
            (OsString::from(key), OsString::from(value)),
        );
    }

    let mut block = Vec::new();
    for (_, (key, value)) in variables {
        block.extend(key.encode_wide());
        block.push(b'=' as u16);
        block.extend(value.encode_wide());
        block.push(0);
    }
    block.push(0);
    block
}

/// Starts the UI process with the restricted medium-integrity token.
fn spawn_ui_process(pipe_name: &str) -> Result<UiProcess> {
    let exe = std::env::current_exe().context("cannot locate the HyWoA executable")?;
    let exe_text = exe.to_string_lossy();
    let exe_wide = to_wide(&exe_text);
    let mut command_line = format!("\"{exe_text}\"")
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect::<Vec<u16>>();
    // CreateProcessWithTokenW needs SeImpersonatePrivilege.  It is present in
    // an elevated administrator token and is usually already enabled.
    enable_process_privilege(SE_IMPERSONATE_NAME)
        .context("enabling SeImpersonatePrivilege for the UI child failed")?;

    let (token, user_sid) = create_medium_ui_token()?;
    let environment = ui_environment(pipe_name);

    let mut startup_info = STARTUPINFOW::default();
    startup_info.cb = size_of::<STARTUPINFOW>() as u32;
    let mut process_info = PROCESS_INFORMATION::default();
    let create_result = unsafe {
        CreateProcessWithTokenW(
            token.raw(),
            Default::default(),
            PCWSTR(exe_wide.as_ptr()),
            Some(PWSTR(command_line.as_mut_ptr())),
            CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW,
            Some(environment.as_ptr() as *const c_void),
            // Passing an explicit working directory through the secondary-logon
            // broker returned ERROR_DIRECTORY.  The child resolves its SDK and
            // model paths from current_exe(), so inheriting the broker's working
            // directory is sufficient.
            PCWSTR::null(),
            &startup_info,
            &mut process_info,
        )
    };
    create_result.context("CreateProcessWithTokenW for the medium-integrity UI failed")?;

    let pid = process_info.dwProcessId;
    unsafe {
        let _ = CloseHandle(process_info.hThread);
    }
    let process = OwnedHandle::new(process_info.hProcess);
    Ok(UiProcess {
        pid,
        process,
        user_sid,
    })
}

fn write_all(handle: HANDLE, mut data: &[u8]) -> Result<()> {
    while !data.is_empty() {
        let mut written = 0u32;
        unsafe {
            WriteFile(handle, Some(data), Some(&mut written), None)
                .context("WriteFile on the broker pipe failed")?;
        }
        if written == 0 {
            bail!("the broker pipe accepted zero bytes");
        }
        data = &data[written as usize..];
    }
    Ok(())
}

fn read_exact(handle: HANDLE, mut data: &mut [u8]) -> Result<()> {
    while !data.is_empty() {
        let mut read = 0u32;
        unsafe {
            ReadFile(handle, Some(data), Some(&mut read), None)
                .context("ReadFile on the broker pipe failed")?;
        }
        if read == 0 {
            bail!("the broker pipe closed before the response was complete");
        }
        data = &mut data[read as usize..];
    }
    Ok(())
}

fn read_response(handle: HANDLE) -> Result<Result<String, String>> {
    let mut header = [0u8; 5];
    read_exact(handle, &mut header)?;
    let status = header[0];
    let length = u32::from_le_bytes([header[1], header[2], header[3], header[4]]) as usize;
    if length > MAX_RESPONSE_BYTES {
        bail!("broker response is too large: {length} bytes");
    }
    let mut bytes = vec![0u8; length];
    read_exact(handle, &mut bytes)?;
    let text = String::from_utf8(bytes).context("broker response is not valid UTF-8")?;
    if status == 0 {
        Ok(Ok(text))
    } else {
        Ok(Err(text))
    }
}

fn write_response(handle: HANDLE, result: &Result<String, String>) -> Result<()> {
    let (status, bytes) = match result {
        Ok(text) => (0u8, text.as_bytes()),
        Err(error) => (1u8, error.as_bytes()),
    };
    if bytes.len() > MAX_RESPONSE_BYTES {
        return write_response(
            handle,
            &Err("selected text is too large for the broker pipe".to_string()),
        );
    }
    let mut header = [0u8; 5];
    header[0] = status;
    header[1..].copy_from_slice(&(bytes.len() as u32).to_le_bytes());
    write_all(handle, &header)?;
    write_all(handle, bytes)?;
    Ok(())
}

/// Handles one connected client.  The current protocol has a single request
/// byte (`1` means "capture the current selection").  The client must be the UI
/// process this broker spawned, not merely a process running as the same user.
fn handle_client<F>(handle: HANDLE, handler: &F, expected_pid: Option<u32>) -> Result<()>
where
    F: Fn() -> Result<String, String>,
{
    if let Some(expected) = expected_pid {
        let mut client_pid = 0u32;
        unsafe {
            GetNamedPipeClientProcessId(handle, &mut client_pid)
                .context("GetNamedPipeClientProcessId failed")?;
        }
        if client_pid != expected {
            bail!("broker pipe client pid {client_pid} is not the launched UI pid {expected}");
        }
    }

    let mut operation = [0u8; 1];
    read_exact(handle, &mut operation)?;
    let result = if operation[0] == 1 {
        handler()
    } else {
        Err("unknown broker operation".to_string())
    };
    write_response(handle, &result)?;
    unsafe {
        let _ = FlushFileBuffers(handle);
        let _ = windows::Win32::System::Pipes::DisconnectNamedPipe(handle);
    }
    Ok(())
}

fn create_pipe_instance(pipe_name: &str, security_sddl: Option<&str>) -> Result<OwnedHandle> {
    let name = to_wide(pipe_name);
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    let mut security_attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: std::ptr::null_mut(),
        bInheritHandle: false.into(),
    };
    let security_attributes = if let Some(sddl) = security_sddl {
        let sddl_wide = to_wide(sddl);
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(sddl_wide.as_ptr()),
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )
        }
        .context("ConvertStringSecurityDescriptorToSecurityDescriptorW failed for the pipe")?;
        security_attributes.lpSecurityDescriptor = descriptor.0;
        Some(&security_attributes as *const SECURITY_ATTRIBUTES)
    } else {
        None
    };

    let handle = unsafe {
        CreateNamedPipeW(
            PCWSTR(name.as_ptr()),
            PIPE_ACCESS_DUPLEX,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            0,
            0,
            0,
            security_attributes,
        )
    };
    if !descriptor.0.is_null() {
        unsafe {
            let _ = LocalFree(Some(HLOCAL(descriptor.0)));
        }
    }
    if handle.is_invalid() {
        bail!("CreateNamedPipeW failed: {:?}", unsafe { GetLastError() });
    }
    Ok(OwnedHandle::new(handle))
}

/// Starts a local named-pipe server.  Each request runs on its own handler
/// thread so a slow copy fallback cannot block the accept loop.
fn start_pipe_server<F>(
    pipe_name: String,
    expected_pid: Option<u32>,
    security_sddl: Option<String>,
    handler: F,
) -> Result<()>
where
    F: Fn() -> Result<String, String> + Send + Sync + 'static,
{
    let first = create_pipe_instance(&pipe_name, security_sddl.as_deref())?;
    let handler = Arc::new(handler);
    thread::spawn(move || {
        let mut first = Some(first);
        loop {
            let pipe = match first.take() {
                Some(pipe) => pipe,
                None => match create_pipe_instance(&pipe_name, security_sddl.as_deref()) {
                    Ok(pipe) => pipe,
                    Err(error) => {
                        log_line(&format!("broker: cannot create pipe instance: {error:#}"));
                        thread::sleep(Duration::from_millis(200));
                        continue;
                    }
                },
            };
            if let Err(error) = unsafe { ConnectNamedPipe(pipe.raw(), None) } {
                let code = unsafe { GetLastError() };
                if code != ERROR_PIPE_CONNECTED {
                    log_line(&format!(
                        "broker: ConnectNamedPipe failed: {error:?} (win32={code:?})"
                    ));
                    continue;
                }
            }
            let handler = Arc::clone(&handler);
            thread::spawn(move || {
                if let Err(error) =
                    handle_client(pipe.raw(), handler.as_ref(), expected_pid)
                {
                    log_line(&format!("broker: capture request failed: {error:#}"));
                }
            });
        }
    });
    Ok(())
}

/// Asks the privileged broker to read the current selection.  This runs in the
/// medium-integrity UI process, usually on the selection worker thread.
pub fn request_selected_text(pipe_name: &str) -> std::result::Result<String, String> {
    match request_selected_text_inner(pipe_name) {
        Ok(result) => result,
        Err(error) => Err(format!("{error:#}")),
    }
}

fn request_selected_text_inner(pipe_name: &str) -> Result<std::result::Result<String, String>> {
    let name = to_wide(pipe_name);
    let mut last_error = None;
    for _ in 0..20 {
        let handle = unsafe {
            CreateFileW(
                PCWSTR(name.as_ptr()),
                GENERIC_READ.0 | GENERIC_WRITE.0,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                None,
            )
        };
        match handle {
            Ok(handle) => {
                let handle = OwnedHandle::new(handle);
                write_all(handle.raw(), &[1])?;
                return read_response(handle.raw());
            }
            Err(error) => {
                last_error = Some(error);
                thread::sleep(Duration::from_millis(25));
            }
        }
    }
    Err(anyhow!(
        "cannot connect to the HyWoA capture broker: {}",
        last_error
            .map(|e| e.to_string())
            .unwrap_or_else(|| "unknown error".to_string())
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_pipe_name(label: &str) -> String {
        format!(
            r"\\.\pipe\HyWoA-test-{}-{}-{}",
            label,
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        )
    }

    #[test]
    fn pipe_round_trip_returns_unicode_text() {
        let name = unique_pipe_name("ok");
        start_pipe_server(
            name.clone(),
            Some(std::process::id()),
            None,
            || Ok("获取到的文本".to_string()),
        )
        .unwrap();
        let text = request_selected_text(&name).unwrap();
        assert_eq!(text, "获取到的文本");
    }

    #[test]
    fn pipe_round_trip_preserves_worker_errors() {
        let name = unique_pipe_name("err");
        start_pipe_server(
            name.clone(),
            Some(std::process::id()),
            None,
            || Err("no selection".to_string()),
        )
        .unwrap();
        let error = request_selected_text(&name).unwrap_err();
        assert_eq!(error, "no selection");
    }

    #[test]
    fn pipe_round_trip_handles_large_payload() {
        let name = unique_pipe_name("large");
        let payload = "x".repeat(128 * 1024);
        let expected = payload.clone();
        start_pipe_server(
            name.clone(),
            Some(std::process::id()),
            None,
            move || Ok(payload.clone()),
        )
        .unwrap();
        let text = request_selected_text(&name).unwrap();
        assert_eq!(text.len(), expected.len());
        assert_eq!(text, expected);
    }

    #[test]
    fn missing_pipe_returns_an_error_instead_of_panicking() {
        let name = unique_pipe_name("missing");
        let error = request_selected_text(&name).unwrap_err();
        assert!(error.contains("cannot connect"));
    }

    #[test]
    fn pipe_rejects_a_client_that_is_not_the_launched_ui() {
        let name = unique_pipe_name("pid");
        start_pipe_server(
            name.clone(),
            Some(std::process::id().wrapping_add(1)),
            None,
            || Ok("should not be returned".to_string()),
        )
        .unwrap();
        let error = request_selected_text(&name).unwrap_err();
        assert!(error.contains("did not match") || error.contains("pipe") || error.contains("closed"));
    }
}
