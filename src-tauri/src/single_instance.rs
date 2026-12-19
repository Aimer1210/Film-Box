use std::ffi::c_void;
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::thread;

const ERROR_ALREADY_EXISTS: u32 = 183;
const EVENT_MODIFY_STATE: u32 = 0x0002;
const INFINITE: u32 = 0xFFFF_FFFF;

const MUTEX_NAME: &str = "Local\\ComAimerFilmBoxSingleInstanceMutex";
const WAKE_EVENT_NAME: &str = "Local\\ComAimerFilmBoxSingleInstanceWakeEvent";

#[link(name = "kernel32")]
extern "system" {
    fn CreateMutexW(
        lp_mutex_attributes: *mut c_void,
        b_initial_owner: i32,
        lp_name: *const u16,
    ) -> *mut c_void;
    fn CreateEventW(
        lp_event_attributes: *mut c_void,
        b_manual_reset: i32,
        b_initial_state: i32,
        lp_name: *const u16,
    ) -> *mut c_void;
    fn OpenEventW(dw_desired_access: u32, b_inherit_handle: i32, lp_name: *const u16)
        -> *mut c_void;
    fn SetEvent(h_event: *mut c_void) -> i32;
    fn WaitForSingleObject(h_handle: *mut c_void, dw_milliseconds: u32) -> u32;
    fn CloseHandle(h_object: *mut c_void) -> i32;
    fn GetLastError() -> u32;
}

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

pub struct SingleInstanceGuard {
    mutex: *mut c_void,
    event: *mut c_void,
}

unsafe impl Send for SingleInstanceGuard {}
unsafe impl Sync for SingleInstanceGuard {}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        unsafe {
            if !self.event.is_null() {
                CloseHandle(self.event);
            }
            if !self.mutex.is_null() {
                CloseHandle(self.mutex);
            }
        }
    }
}

/// 尝试获取单实例锁：
/// - 首次启动：返回 `Some(guard)`，持有锁并准备接收后续重复启动的唤醒信号；
/// - 已有实例在运行：向已有实例发送唤醒信号后返回 `None`，当前新进程应直接退出。
pub fn try_acquire() -> Option<SingleInstanceGuard> {
    let mutex_w = to_wide(MUTEX_NAME);
    let event_w = to_wide(WAKE_EVENT_NAME);

    unsafe {
        let mutex = CreateMutexW(std::ptr::null_mut(), 0, mutex_w.as_ptr());
        if mutex.is_null() {
            // 极端情况下创建失败不阻断启动
            return Some(SingleInstanceGuard {
                mutex: std::ptr::null_mut(),
                event: std::ptr::null_mut(),
            });
        }
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let ev = OpenEventW(EVENT_MODIFY_STATE, 0, event_w.as_ptr());
            if !ev.is_null() {
                SetEvent(ev);
                CloseHandle(ev);
            }
            CloseHandle(mutex);
            return None;
        }
        // 自动重置事件（b_manual_reset = 0）：每次被唤醒后自动复位，等待下一次双击启动
        let event = CreateEventW(std::ptr::null_mut(), 0, 0, event_w.as_ptr());
        Some(SingleInstanceGuard { mutex, event })
    }
}

impl SingleInstanceGuard {
    pub fn spawn_wake_listener<F>(&self, on_wake: F)
    where
        F: Fn() + Send + 'static,
    {
        if self.event.is_null() {
            return;
        }
        let raw_ev = self.event as usize;
        thread::spawn(move || {
            let ev = raw_ev as *mut c_void;
            loop {
                let res = unsafe { WaitForSingleObject(ev, INFINITE) };
                if res == 0 {
                    on_wake();
                } else {
                    break;
                }
            }
        });
    }
}
