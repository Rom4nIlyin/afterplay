use serde::Serialize;
use std::collections::HashMap;
use std::path::Path;

pub const PROCESS_LOOPBACK_BUILD: u32 = 19041;

#[derive(Debug, Clone, Serialize)]
pub struct MonitorInfo {
    pub id: String,
    pub name: String,
    pub width: i32,
    pub height: i32,
    pub left: i32,
    pub top: i32,
    pub primary: bool,
    pub wgc_index: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct AppWindowInfo {
    pub pid: u32,
    pub hwnd: usize,
    pub path: String,
    pub name: String,
    pub title: String,
    pub width: i32,
    pub height: i32,
    pub minimized: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct AudioAppInfo {
    pub pid: u32,
    pub path: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct AudioDeviceInfo {
    pub id: String,
    pub name: String,
    pub default: bool,
}

pub fn process_audio_supported() -> bool {
    windows_build_number() >= PROCESS_LOOPBACK_BUILD
}

#[cfg(windows)]
pub fn windows_build_number() -> u32 {
    use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
    use windows::Win32::System::SystemInformation::OSVERSIONINFOW;
    use windows::core::{PCSTR, w};

    type RtlGetVersionFn = unsafe extern "system" fn(*mut OSVERSIONINFOW) -> i32;
    unsafe {
        let Ok(ntdll) = GetModuleHandleW(w!("ntdll.dll")) else {
            return 0;
        };
        let Some(proc) = GetProcAddress(ntdll, PCSTR(c"RtlGetVersion".as_ptr().cast())) else {
            return 0;
        };
        let rtl_get_version: RtlGetVersionFn = std::mem::transmute(proc);
        let mut info = OSVERSIONINFOW {
            dwOSVersionInfoSize: std::mem::size_of::<OSVERSIONINFOW>() as u32,
            ..Default::default()
        };
        if rtl_get_version(&mut info) == 0 {
            info.dwBuildNumber
        } else {
            0
        }
    }
}

#[cfg(not(windows))]
pub fn windows_build_number() -> u32 {
    0
}

#[cfg(windows)]
pub fn list_monitors() -> Vec<MonitorInfo> {
    use windows::Win32::Foundation::{LPARAM, RECT};
    use windows::Win32::Graphics::Gdi::{
        EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW,
    };
    use windows::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
    };
    use windows::core::BOOL;

    unsafe extern "system" fn enum_proc(
        monitor: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        let list = unsafe { &mut *(lparam.0 as *mut Vec<MonitorInfo>) };
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if unsafe { GetMonitorInfoW(monitor, &mut info.monitorInfo) }.as_bool() {
            let r = info.monitorInfo.rcMonitor;
            let len = info
                .szDevice
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(info.szDevice.len());
            let device = String::from_utf16_lossy(&info.szDevice[..len]);
            let primary = (info.monitorInfo.dwFlags & 1) != 0;
            let idx = list.len() + 1;
            list.push(MonitorInfo {
                id: device.clone(),
                name: format!("Монитор {idx}"),
                width: r.right - r.left,
                height: r.bottom - r.top,
                left: r.left,
                top: r.top,
                primary,
                wgc_index: idx,
            });
        }
        BOOL(1)
    }

    let mut monitors = Vec::new();
    unsafe {
        let prev = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let ptr = (&raw mut monitors) as isize;
        let _ = EnumDisplayMonitors(None, None, Some(enum_proc), LPARAM(ptr));
        if !prev.is_invalid() {
            let _ = SetThreadDpiAwarenessContext(prev);
        }
    }
    monitors
}

#[cfg(not(windows))]
pub fn list_monitors() -> Vec<MonitorInfo> {
    Vec::new()
}

#[cfg(windows)]
pub fn list_applications() -> Vec<AppWindowInfo> {
    use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, RECT};
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    use windows::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetClientRect, GetWindowRect, GetWindowTextLengthW, GetWindowTextW,
        GetWindowThreadProcessId, IsIconic, IsWindowVisible,
    };
    use windows::core::{BOOL, PWSTR};

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let map = unsafe { &mut *(lparam.0 as *mut HashMap<u32, AppWindowInfo>) };
        if unsafe { !IsWindowVisible(hwnd).as_bool() } {
            return BOOL(1);
        }
        let len = unsafe { GetWindowTextLengthW(hwnd) };
        if len <= 0 {
            return BOOL(1);
        }
        let mut title_buf = vec![0u16; (len + 1) as usize];
        let got = unsafe { GetWindowTextW(hwnd, &mut title_buf) };
        let title = String::from_utf16_lossy(&title_buf[..got as usize]);

        let mut pid = 0u32;
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
        }
        if pid == 0 {
            return BOOL(1);
        }
        if let Ok(handle) = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
            let mut path_buf = vec![0u16; 1024];
            let mut size = path_buf.len() as u32;
            let ok = unsafe {
                QueryFullProcessImageNameW(
                    handle,
                    PROCESS_NAME_FORMAT(0),
                    PWSTR(path_buf.as_mut_ptr()),
                    &mut size,
                )
            };
            unsafe {
                let _ = CloseHandle(handle);
            }
            if ok.is_ok() {
                let path = String::from_utf16_lossy(&path_buf[..size as usize]);
                let name = Path::new(&path)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("app.exe")
                    .to_string();
                let mut rect = RECT::default();
                let mut width = 0i32;
                let mut height = 0i32;
                unsafe {
                    let has_client = GetClientRect(hwnd, &mut rect).is_ok()
                        && rect.right >= 16
                        && rect.bottom >= 16;
                    if has_client || GetWindowRect(hwnd, &mut rect).is_ok() {
                        width = rect.right - rect.left;
                        height = rect.bottom - rect.top;
                    }
                }
                let candidate = AppWindowInfo {
                    pid,
                    hwnd: hwnd.0 as usize,
                    path,
                    name,
                    title,
                    width,
                    height,
                    minimized: unsafe { IsIconic(hwnd).as_bool() },
                };
                let area = width.max(0) as i64 * height.max(0) as i64;
                let replace = match map.get(&pid) {
                    Some(prev) => {
                        let prev_area = prev.width.max(0) as i64 * prev.height.max(0) as i64;
                        area > prev_area
                    }
                    None => true,
                };
                if replace {
                    map.insert(pid, candidate);
                }
            }
        }
        BOOL(1)
    }

    let mut map: HashMap<u32, AppWindowInfo> = HashMap::new();
    unsafe {
        let prev = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let ptr = (&raw mut map) as isize;
        let _ = EnumWindows(Some(enum_proc), LPARAM(ptr));
        if !prev.is_invalid() {
            let _ = SetThreadDpiAwarenessContext(prev);
        }
    }
    let mut list: Vec<AppWindowInfo> = map.into_values().collect();
    list.sort_by_key(|a| a.name.to_lowercase());
    list
}

#[cfg(not(windows))]
pub fn list_applications() -> Vec<AppWindowInfo> {
    Vec::new()
}

#[cfg(windows)]
pub fn list_audio_applications() -> Vec<AudioAppInfo> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    use windows::core::PWSTR;

    let mut by_exe: HashMap<String, AudioAppInfo> = HashMap::new();
    let Ok(snap) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return Vec::new();
    };
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut has = unsafe { Process32FirstW(snap, &mut entry) }.is_ok();
    while has {
        let pid = entry.th32ProcessID;
        if pid > 4
            && let Ok(handle) =
                unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }
        {
            let mut path_buf = vec![0u16; 1024];
            let mut size = path_buf.len() as u32;
            let ok = unsafe {
                QueryFullProcessImageNameW(
                    handle,
                    PROCESS_NAME_FORMAT(0),
                    PWSTR(path_buf.as_mut_ptr()),
                    &mut size,
                )
            };
            unsafe {
                let _ = CloseHandle(handle);
            }
            if ok.is_ok() {
                let path = String::from_utf16_lossy(&path_buf[..size as usize]);
                let lower = path.to_lowercase();
                if !lower.starts_with("c:\\windows\\")
                    && let Some(name) = Path::new(&path).file_name().and_then(|s| s.to_str())
                {
                    by_exe.entry(lower).or_insert(AudioAppInfo {
                        pid,
                        path: path.clone(),
                        name: name.to_string(),
                    });
                }
            }
        }
        has = unsafe { Process32NextW(snap, &mut entry) }.is_ok();
    }
    unsafe {
        let _ = CloseHandle(snap);
    }
    let mut list: Vec<AudioAppInfo> = by_exe.into_values().collect();
    list.sort_by_key(|a| a.name.to_lowercase());
    list
}

#[cfg(not(windows))]
pub fn list_audio_applications() -> Vec<AudioAppInfo> {
    Vec::new()
}

#[cfg(windows)]
pub fn list_audio_endpoints(capture: bool) -> Vec<AudioDeviceInfo> {
    use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
    use windows::Win32::Media::Audio::{
        DEVICE_STATE_ACTIVE, IMMDeviceEnumerator, MMDeviceEnumerator, eCapture, eConsole, eRender,
    };
    use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
    use windows::Win32::System::Com::{
        CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
        CoUninitialize, STGM_READ,
    };

    let mut out = Vec::new();
    unsafe {
        let com_init = CoInitializeEx(None, COINIT_MULTITHREADED);
        let res = (|| -> windows::core::Result<()> {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let flow = if capture { eCapture } else { eRender };
            let default_id = enumerator
                .GetDefaultAudioEndpoint(flow, eConsole)
                .ok()
                .and_then(|d| d.GetId().ok())
                .map(|p| {
                    let s = p.to_string().unwrap_or_default();
                    CoTaskMemFree(Some(p.0 as *const _));
                    s
                });

            let collection = enumerator.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE)?;
            let count = collection.GetCount()?;
            for i in 0..count {
                let Ok(dev) = collection.Item(i) else {
                    continue;
                };
                let Ok(id_pwstr) = dev.GetId() else {
                    continue;
                };
                let id = id_pwstr.to_string().unwrap_or_default();
                CoTaskMemFree(Some(id_pwstr.0 as *const _));

                let mut friendly = String::new();
                if let Ok(store) = dev.OpenPropertyStore(STGM_READ)
                    && let Ok(prop) = store.GetValue(&PKEY_Device_FriendlyName)
                    && let Ok(pw) = PropVariantToStringAlloc(&prop)
                {
                    friendly = pw.to_string().unwrap_or_default();
                    CoTaskMemFree(Some(pw.0 as *const _));
                }
                if friendly.is_empty() {
                    friendly = format!(
                        "{} {}",
                        if capture {
                            "Микрофон"
                        } else {
                            "Устройство"
                        },
                        i + 1
                    );
                }
                let is_default = default_id.as_deref() == Some(id.as_str());
                out.push(AudioDeviceInfo {
                    id,
                    name: friendly,
                    default: is_default,
                });
            }
            Ok(())
        })();
        let _ = res;
        if com_init.is_ok() {
            CoUninitialize();
        }
    }
    out
}

#[cfg(not(windows))]
pub fn list_audio_endpoints(_capture: bool) -> Vec<AudioDeviceInfo> {
    Vec::new()
}
