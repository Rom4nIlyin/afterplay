use crate::ffmpeg::hidden_command;
use serde_json::{Value, json};
use std::path::Path;

const AUTOSTART_SUBKEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const AUTOSTART_VALUE: &str = "AFTERPLAY-Rust";

/// Checks whether the current executable's isolated Rust autostart key exists in HKCU Run.
#[cfg(windows)]
pub fn is_autostart_enabled() -> bool {
    use windows::Win32::System::Registry::{
        HKEY_CURRENT_USER, KEY_READ, RegCloseKey, RegOpenKeyExW, RegQueryValueExW,
    };
    use windows::core::w;

    let subkey: Vec<u16> = AUTOSTART_SUBKEY.encode_utf16().chain(Some(0)).collect();
    let val_name: Vec<u16> = AUTOSTART_VALUE.encode_utf16().chain(Some(0)).collect();
    let mut hkey = Default::default();
    let open = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            windows::core::PCWSTR(subkey.as_ptr()),
            Some(0),
            KEY_READ,
            &mut hkey,
        )
    };
    if open.is_err() {
        return false;
    }
    let _ = w!("");
    let exists = unsafe {
        RegQueryValueExW(
            hkey,
            windows::core::PCWSTR(val_name.as_ptr()),
            None,
            None,
            None,
            None,
        )
    }
    .is_ok();
    unsafe {
        let _ = RegCloseKey(hkey);
    }
    exists
}

#[cfg(not(windows))]
pub fn is_autostart_enabled() -> bool {
    false
}

/// Enables or disables Windows HKCU autostart under the isolated `AFTERPLAY-Rust` registry value.
#[cfg(windows)]
pub fn set_autostart(enabled: bool) -> Result<bool, String> {
    use windows::Win32::Foundation::ERROR_FILE_NOT_FOUND;
    use windows::Win32::System::Registry::{
        HKEY_CURRENT_USER, KEY_WRITE, REG_SZ, RegCloseKey, RegDeleteValueW, RegOpenKeyExW,
        RegSetValueExW,
    };
    use windows::core::PCWSTR;

    let subkey: Vec<u16> = AUTOSTART_SUBKEY.encode_utf16().chain(Some(0)).collect();
    let val_name: Vec<u16> = AUTOSTART_VALUE.encode_utf16().chain(Some(0)).collect();
    let mut hkey = Default::default();
    unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            Some(0),
            KEY_WRITE,
            &mut hkey,
        )
    }
    .ok()
    .map_err(|e| format!("Не удалось открыть автозапуск в реестре: {e}"))?;

    let result = if enabled {
        let exe =
            std::env::current_exe().map_err(|e| format!("Не найден путь к программе: {e}"))?;
        let cmd = format!("\"{}\" --autostart", exe.display());
        let wide: Vec<u16> = cmd.encode_utf16().chain(Some(0)).collect();
        let bytes: &[u8] =
            unsafe { std::slice::from_raw_parts(wide.as_ptr().cast(), wide.len() * 2) };
        unsafe {
            RegSetValueExW(
                hkey,
                PCWSTR(val_name.as_ptr()),
                Some(0),
                REG_SZ,
                Some(bytes),
            )
        }
        .ok()
        .map_err(|e| format!("Не удалось записать автозапуск: {e}"))
    } else {
        let err = unsafe { RegDeleteValueW(hkey, PCWSTR(val_name.as_ptr())) };
        if err.is_ok() || err == ERROR_FILE_NOT_FOUND {
            Ok(())
        } else {
            Err(format!("Не удалось отключить автозапуск: {:?}", err))
        }
    };

    unsafe {
        let _ = RegCloseKey(hkey);
    }
    result?;
    Ok(enabled)
}

#[cfg(not(windows))]
pub fn set_autostart(enabled: bool) -> Result<bool, String> {
    Ok(enabled)
}

/// Ensures an already-enabled autostart entry carries `--autostart` and points to the current exe.
pub fn refresh_autostart_if_enabled() {
    if is_autostart_enabled() {
        let _ = set_autostart(true);
    }
}

/// Creates a desktop `.lnk` shortcut for `AFTERPLAY-Rust.exe` via WScript.Shell.
pub fn create_desktop_shortcut() -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| format!("Не найден путь к exe: {e}"))?;
    let exe_dir = exe
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();

    let script = r#"
$desktop = [Environment]::GetFolderPath('Desktop')
$lnk = Join-Path $desktop $env:AFTERPLAY_LNK_NAME
$ws = New-Object -ComObject WScript.Shell
$sc = $ws.CreateShortcut($lnk)
$sc.TargetPath = $env:AFTERPLAY_EXE
$sc.WorkingDirectory = $env:AFTERPLAY_DIR
$sc.IconLocation = "$env:AFTERPLAY_EXE,0"
$sc.Description = 'AFTERPLAY'
$sc.Save()
Write-Output $lnk
"#;

    let out = hidden_command(Path::new("powershell.exe"))
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .env("AFTERPLAY_EXE", &exe)
        .env("AFTERPLAY_DIR", &exe_dir)
        .env("AFTERPLAY_LNK_NAME", "AFTERPLAY Rust.lnk")
        .output()
        .map_err(|e| format!("Не удалось создать ярлык: {e}"))?;

    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "Не удалось создать ярлык на рабочем столе: {}",
            err.trim()
        ));
    }

    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Creates a Start Menu Programs shortcut and opens Explorer selecting it so the user can pin it to Taskbar.
pub fn create_taskbar_shortcut() -> Result<Value, String> {
    let exe = std::env::current_exe().map_err(|e| format!("Не найден путь к exe: {e}"))?;
    let exe_dir = exe
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();

    let script = r#"
$programs = [Environment]::GetFolderPath('Programs')
$lnk = Join-Path $programs $env:AFTERPLAY_LNK_NAME
$ws = New-Object -ComObject WScript.Shell
$sc = $ws.CreateShortcut($lnk)
$sc.TargetPath = $env:AFTERPLAY_EXE
$sc.WorkingDirectory = $env:AFTERPLAY_DIR
$sc.IconLocation = "$env:AFTERPLAY_EXE,0"
$sc.Description = 'AFTERPLAY — видеотека и мгновенный повтор'
$sc.Save()
Write-Output $lnk
"#;

    let out = hidden_command(Path::new("powershell.exe"))
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .env("AFTERPLAY_EXE", &exe)
        .env("AFTERPLAY_DIR", &exe_dir)
        .env("AFTERPLAY_LNK_NAME", "AFTERPLAY Rust.lnk")
        .output()
        .map_err(|e| format!("Не удалось создать ярлык: {e}"))?;

    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "Не удалось создать ярлык в меню Пуск: {}",
            err.trim()
        ));
    }

    let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let _ = std::process::Command::new("explorer.exe")
        .arg(format!("/select,{path}"))
        .spawn();

    Ok(json!({
        "path": path,
        "pinned": false,
        "requires_windows_menu": true
    }))
}

/// Computes the top-left `(x, y)` popup coordinate inside a monitor work area for a given corner.
pub fn notice_rect_for_corner(
    work_left: i32,
    work_top: i32,
    work_right: i32,
    work_bottom: i32,
    width: i32,
    height: i32,
    position: &str,
) -> (i32, i32) {
    const MARGIN: i32 = 24;
    let x = match position {
        "top-left" | "bottom-left" => work_left + MARGIN,
        _ => (work_right - width - MARGIN).max(work_left + MARGIN),
    };
    let y = match position {
        "bottom-left" | "bottom-right" => (work_bottom - height - MARGIN).max(work_top + MARGIN),
        _ => work_top + MARGIN,
    };
    (x, y)
}

/// Shows a non-activating corner popup notification above games/apps without stealing focus.
#[allow(dead_code)]
pub fn show_overlay_notice(title: &str, subtitle: &str, position: &str) {
    let cfg = crate::feedback::NoticeConfig {
        position: position.to_string(),
        ..Default::default()
    };
    crate::feedback::show_animated_notice(
        crate::feedback::NoticeKind::Success,
        title,
        subtitle,
        cfg,
    );
}

/// Scrubs user paths, hostnames, and local session tokens before displaying or copying reports.
#[cfg(test)]
pub fn sanitize_report_text(raw: &str) -> String {
    let mut out = raw.to_string();

    if let Ok(profile) = std::env::var("USERPROFILE")
        && !profile.is_empty()
    {
        out = out.replace(&profile, "<USER_DIR>");
    }
    if let Ok(user) = std::env::var("USERNAME")
        && user.len() >= 2
    {
        out = out.replace(&format!("\\{user}\\"), "\\<USER>\\");
        out = out.replace(&format!("/{user}/"), "/<USER>/");
    }
    if let Ok(pc) = std::env::var("COMPUTERNAME")
        && pc.len() >= 2
    {
        out = out.replace(&pc, "<PC>");
    }

    // Mask ephemeral `http://127.0.0.1:<port>/<32-hex-token>/` URLs in host logs.
    let mut redacted = String::with_capacity(out.len());
    let mut rest = out.as_str();
    while let Some(pos) = rest.find("http://127.0.0.1:") {
        redacted.push_str(&rest[..pos]);
        let after = &rest[pos + "http://127.0.0.1:".len()..];
        if let Some(slash) = after.find('/') {
            let tail = &after[slash + 1..];
            if let Some(end_tok) = tail.find('/')
                && end_tok == 32
                && tail[..32].bytes().all(|b| b.is_ascii_hexdigit())
            {
                redacted.push_str("http://127.0.0.1:<PORT>/<TOKEN>/");
                rest = &tail[33..];
                continue;
            }
        }
        redacted.push_str("http://127.0.0.1:");
        rest = after;
    }
    redacted.push_str(rest);
    redacted
}

/// Copies plain text directly to the Windows clipboard via Win32 API (no external helper process).
#[cfg(windows)]
pub fn copy_text_to_clipboard(text: &str) -> Result<(), String> {
    use windows::Win32::Foundation::{GlobalFree, HANDLE};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};

    const CF_UNICODETEXT: u32 = 13;
    let wide: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
    let byte_len = wide.len() * std::mem::size_of::<u16>();

    unsafe {
        OpenClipboard(None).map_err(|e| format!("Не удалось открыть буфер обмена: {e}"))?;
        let res = (|| -> Result<(), String> {
            EmptyClipboard().map_err(|e| format!("Не удалось очистить буфер обмена: {e}"))?;
            let hmem = GlobalAlloc(GMEM_MOVEABLE, byte_len)
                .map_err(|e| format!("Не удалось выделить память для буфера обмена: {e}"))?;
            let ptr = GlobalLock(hmem);
            if ptr.is_null() {
                let _ = GlobalFree(Some(hmem));
                return Err("Не удалось заблокировать память буфера обмена".to_string());
            }
            std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr.cast::<u16>(), wide.len());
            let _ = GlobalUnlock(hmem);
            if SetClipboardData(CF_UNICODETEXT, Some(HANDLE(hmem.0))).is_err() {
                let _ = GlobalFree(Some(hmem));
                return Err("Не удалось записать отчёт в буфер обмена".to_string());
            }
            Ok(())
        })();
        let _ = CloseClipboard();
        res
    }
}

#[cfg(not(windows))]
pub fn copy_text_to_clipboard(_text: &str) -> Result<(), String> {
    Err("Буфер обмена поддерживается только в Windows".to_string())
}

#[cfg(test)]
mod tests {
    use super::{notice_rect_for_corner, sanitize_report_text};

    #[test]
    fn sanitizes_ephemeral_token_url() {
        let input = "HTTP server bound at http://127.0.0.1:52297/8ac238da085848c18d7f2b593e815635/";
        let out = sanitize_report_text(input);
        assert_eq!(out, "HTTP server bound at http://127.0.0.1:<PORT>/<TOKEN>/");
    }

    #[test]
    fn positions_overlay_notice_in_each_corner() {
        assert_eq!(
            notice_rect_for_corner(0, 0, 1920, 1040, 340, 76, "top-right"),
            (1556, 24)
        );
        assert_eq!(
            notice_rect_for_corner(0, 0, 1920, 1040, 340, 76, "top-left"),
            (24, 24)
        );
        assert_eq!(
            notice_rect_for_corner(0, 0, 1920, 1040, 340, 76, "bottom-left"),
            (24, 940)
        );
        assert_eq!(
            notice_rect_for_corner(0, 0, 1920, 1040, 340, 76, "bottom-right"),
            (1556, 940)
        );
    }
}
