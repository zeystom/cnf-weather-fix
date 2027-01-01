//! `cnf_weather_fix.dll` — standalone weather progression & Story Seasons mod for `cnf`
//! loaded via `scarlettdoppler/cnf-loader` (`avrt.dll` -> `bin\mods\cnf_weather_fix.dll`).

mod detour;
mod weather;

use std::ffi::c_void;
use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

const DLL_PROCESS_ATTACH: u32 = 1;
const LDR_DLL_NOTIFICATION_REASON_LOADED: u32 = 1;

#[repr(C)]
struct UnicodeString {
    length: u16,
    maximum_length: u16,
    buffer: *const u16,
}

#[repr(C)]
struct LdrDllLoadNotificationData {
    flags: u32,
    full_dll_name: *const UnicodeString,
    base_dll_name: *const UnicodeString,
    dll_base: usize,
    size_of_image: u32,
}

type LdrDllNotificationFunction =
    unsafe extern "system" fn(u32, *const LdrDllLoadNotificationData, *mut c_void);
type LdrRegisterDllNotificationFn =
    unsafe extern "system" fn(u32, LdrDllNotificationFunction, *mut c_void, *mut usize) -> i32;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetModuleFileNameW(module: usize, filename: *mut u16, size: u32) -> u32;
    fn GetModuleHandleW(module_name: *const u16) -> usize;
    fn GetProcAddress(module: usize, proc_name: *const u8) -> usize;
}

static LOG_PATH: OnceLock<Mutex<PathBuf>> = OnceLock::new();
static INSTALLED: AtomicBool = AtomicBool::new(false);

pub fn log_line(msg: &str) {
    let Some(lock) = LOG_PATH.get() else {
        return;
    };
    if let Ok(path) = lock.lock()
        && let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&*path)
    {
        let _ = writeln!(f, "[cnf-weather-fix] {msg}");
    }
}

fn wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

fn module_path(module: usize) -> Option<PathBuf> {
    let mut buf = vec![0u16; 4096];
    let len = unsafe { GetModuleFileNameW(module, buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if len == 0 || len >= buf.len() {
        return None;
    }
    Some(PathBuf::from(String::from_utf16_lossy(&buf[..len])))
}

unsafe extern "system" fn on_dll_notification(
    reason: u32,
    data: *const LdrDllLoadNotificationData,
    _context: *mut c_void,
) {
    if reason != LDR_DLL_NOTIFICATION_REASON_LOADED || data.is_null() {
        return;
    }
    let _ = std::panic::catch_unwind(|| unsafe {
        let info = &*data;
        if info.base_dll_name.is_null() {
            return;
        }
        let u = &*info.base_dll_name;
        if u.buffer.is_null() || u.length == 0 {
            return;
        }
        let slice = std::slice::from_raw_parts(u.buffer, usize::from(u.length) / 2);
        let name = String::from_utf16_lossy(slice);

        // `cnf-loader` reports the mapped & patched title image as `larp-image-...`
        // at `0x140000000` right before the title's entry point executes.
        if (name.starts_with("larp-image-") || info.dll_base == 0x1_4000_0000)
            && !INSTALLED.swap(true, Ordering::AcqRel)
        {
            log_line(&format!(
                "Title image reported by cnf-loader: {name} @ {:#x} (size {:#x})",
                info.dll_base, info.size_of_image
            ));
            weather::install(info.dll_base);
        }
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn DllMain(module: *mut c_void, reason: u32, _reserved: *mut c_void) -> i32 {
    if reason == DLL_PROCESS_ATTACH {
        let _ = std::panic::catch_unwind(|| {
            if let Some(own) = module_path(module as usize) {
                let log = own.with_extension("log");
                let _ = std::fs::write(
                    &log,
                    concat!("[cnf-weather-fix] v", env!("CARGO_PKG_VERSION"), " loaded into process\n"),
                );
                let _ = LOG_PATH.set(Mutex::new(log));
                weather::load_or_create_ini(&own.with_extension("ini"));
            }
            unsafe {
                let ntdll = GetModuleHandleW(wide_null("ntdll.dll").as_ptr());
                if ntdll == 0 {
                    log_line("ERROR: ntdll.dll not found");
                    return;
                }
                let proc = GetProcAddress(ntdll, c"LdrRegisterDllNotification".as_ptr().cast());
                if proc == 0 {
                    log_line("ERROR: LdrRegisterDllNotification not found");
                    return;
                }
                let register: LdrRegisterDllNotificationFn = std::mem::transmute(proc);
                let mut cookie: usize = 0;
                let status = register(0, on_dll_notification, std::ptr::null_mut(), &mut cookie);
                if status == 0 {
                    log_line("Registered LdrRegisterDllNotification; waiting for title entry point...");
                } else {
                    log_line(&format!("ERROR: LdrRegisterDllNotification returned NTSTATUS {status:#x}"));
                }
            }
        });
    }
    1
}
