use anyhow::{anyhow, Context, Result};
use windows::{
    core::PCWSTR,
    Win32::{
        Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE},
        System::Threading::{CreateMutexW, ReleaseMutex},
    },
};

use crate::APP_NAME;

pub struct SingleInstance {
    handle: Option<HANDLE>,
}

impl SingleInstance {
    /// 创建系统级互斥量，保证只运行一个实例。
    pub fn new() -> Result<Self> {
        // Debug builds use a separate mutex so they can be tested while the
        // installed release instance is running.
        let mutex_name = if cfg!(debug_assertions) {
            format!("Global\\{APP_NAME}-debug")
        } else {
            format!("Global\\{APP_NAME}")
        };
        let name = to_wide(&mutex_name);

        let handle = unsafe { CreateMutexW(None, false, PCWSTR(name.as_ptr())) }
            .context("Failed to create single instance mutex.")?;

        if handle.is_invalid() {
            return Err(anyhow!(
                "Failed to create single instance mutex: {:?}",
                unsafe { GetLastError() }
            ));
        }

        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            return Err(anyhow!(
                "{APP_NAME} already running, exit the new process: {:?}",
                unsafe { GetLastError() }
            ));
        }

        Ok(SingleInstance {
            handle: Some(handle),
        })
    }

    /// 提前释放互斥量（例如重新拉起进程前）。
    pub fn release(&mut self) {
        if let Some(handle) = self.handle.take() {
            unsafe {
                let _ = ReleaseMutex(handle);
                let _ = CloseHandle(handle);
            }
        }
    }
}

impl Drop for SingleInstance {
    fn drop(&mut self) {
        self.release();
    }
}

/// 转成以 NUL 结尾的 UTF-16 缓冲区。
fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}
