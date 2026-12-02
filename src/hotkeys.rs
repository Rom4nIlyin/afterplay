use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct ParsedHotkey {
    pub canonical: String,
    pub mods: u32,
    pub vk: u32,
}

pub fn parse_hotkey(raw: &str) -> Result<ParsedHotkey, String> {
    let cleaned = raw.replace(' ', "");
    let parts: Vec<&str> = cleaned.split('+').collect();
    if parts.is_empty() {
        return Err("Ожидалась комбинация клавиш".to_string());
    }

    let mut has_ctrl = false;
    let mut has_alt = false;
    let mut has_shift = false;

    for &part in &parts[..parts.len() - 1] {
        match part.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => {
                if has_ctrl {
                    return Err("Повторяющийся модификатор Ctrl".to_string());
                }
                has_ctrl = true;
            }
            "alt" => {
                if has_alt {
                    return Err("Повторяющийся модификатор Alt".to_string());
                }
                has_alt = true;
            }
            "shift" => {
                if has_shift {
                    return Err("Повторяющийся модификатор Shift".to_string());
                }
                has_shift = true;
            }
            _ => return Err("Используйте Ctrl, Alt, Shift и одну клавишу".to_string()),
        }
    }

    let key_raw = parts[parts.len() - 1];
    let (key_canon, vk, is_fn) = if let Some(rest) = key_raw.strip_prefix(['F', 'f'])
        && !rest.is_empty()
        && rest.bytes().all(|b| b.is_ascii_digit())
        && let Ok(n) = rest.parse::<u32>()
        && (1..=24).contains(&n)
    {
        if n == 12 {
            return Err("F12 зарезервирована Windows; выберите другую клавишу".to_string());
        }
        (format!("F{n}"), 0x6F + n, true)
    } else if key_raw.len() == 1 {
        let ch = key_raw.chars().next().unwrap().to_ascii_uppercase();
        if ch.is_ascii_alphanumeric() {
            (ch.to_string(), ch as u32, false)
        } else {
            return Err("Выберите букву, цифру, F1–F24 или служебную клавишу".to_string());
        }
    } else {
        match key_raw.to_ascii_lowercase().as_str() {
            "space" => ("Space".to_string(), 0x20, false),
            "insert" => ("Insert".to_string(), 0x2D, false),
            "delete" => ("Delete".to_string(), 0x2E, false),
            "home" => ("Home".to_string(), 0x24, false),
            "end" => ("End".to_string(), 0x23, false),
            "pageup" => ("PageUp".to_string(), 0x21, false),
            "pagedown" => ("PageDown".to_string(), 0x22, false),
            "up" => ("Up".to_string(), 0x26, false),
            "down" => ("Down".to_string(), 0x28, false),
            "left" => ("Left".to_string(), 0x25, false),
            "right" => ("Right".to_string(), 0x27, false),
            "pause" => ("Pause".to_string(), 0x13, false),
            _ => return Err("Выберите букву, цифру, F1–F24 или служебную клавишу".to_string()),
        }
    };

    if !has_ctrl && !has_alt && !has_shift && !is_fn {
        return Err("Для этой клавиши добавьте Ctrl, Alt или Shift".to_string());
    }

    let mut mods = 0u32;
    let mut labels = Vec::new();
    if has_ctrl {
        mods |= 0x0002;
        labels.push("Ctrl".to_string());
    }
    if has_alt {
        mods |= 0x0001;
        labels.push("Alt".to_string());
    }
    if has_shift {
        mods |= 0x0004;
        labels.push("Shift".to_string());
    }
    labels.push(key_canon);

    Ok(ParsedHotkey {
        canonical: labels.join("+"),
        mods,
        vk,
    })
}

pub fn validate_hotkeys(args: &Value) -> Result<Map<String, Value>, String> {
    let mut out = Map::new();
    let save_raw = args
        .get("save")
        .and_then(Value::as_str)
        .unwrap_or("Ctrl+Alt+F10");
    let win_raw = args
        .get("window")
        .and_then(Value::as_str)
        .unwrap_or("Ctrl+Alt+F8");

    out.insert("save".to_string(), json!(parse_hotkey(save_raw)?.canonical));
    out.insert(
        "window".to_string(),
        json!(parse_hotkey(win_raw)?.canonical),
    );

    for opt in ["mark", "record", "clip_1", "clip_2", "mic"] {
        if let Some(v) = args.get(opt).and_then(Value::as_str)
            && !v.trim().is_empty()
        {
            out.insert(opt.to_string(), json!(parse_hotkey(v)?.canonical));
        }
    }

    let mut unique = HashSet::new();
    for val in out.values() {
        if let Some(s) = val.as_str()
            && !unique.insert(s.to_string())
        {
            return Err("Для каждого действия нужна отдельная комбинация".to_string());
        }
    }

    Ok(out)
}

#[derive(Debug)]
enum HotkeyCmd {
    Configure(HashMap<String, String>, Sender<Result<(), String>>),
    Editing(bool, Sender<Result<(), String>>),
    Shutdown,
}

#[derive(Clone)]
pub struct GlobalHotkeys {
    tx: Sender<HotkeyCmd>,
    tid: u32,
    status: Arc<Mutex<(bool, String)>>,
}

impl GlobalHotkeys {
    pub fn start<F>(initial: HashMap<String, String>, on_trigger: F) -> Result<Self, String>
    where
        F: Fn(&str) + Send + Sync + 'static,
    {
        let (cmd_tx, cmd_rx) = mpsc::channel::<HotkeyCmd>();
        let (ready_tx, ready_rx) = mpsc::channel::<u32>();
        let status = Arc::new(Mutex::new((false, String::new())));
        let st_clone = status.clone();
        let cb = Arc::new(on_trigger);

        thread::spawn(move || {
            run_hotkey_loop(cmd_rx, ready_tx, st_clone, cb);
        });

        let tid = ready_rx
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| "Поток горячих клавиш не отвечает".to_string())?;

        let mgr = Self {
            tx: cmd_tx,
            tid,
            status,
        };
        let _ = mgr.configure(initial);
        Ok(mgr)
    }

    pub fn configure(&self, bindings: HashMap<String, String>) -> Result<(), String> {
        let (tx, rx) = mpsc::channel();
        self.tx
            .send(HotkeyCmd::Configure(bindings, tx))
            .map_err(|_| "Поток горячих клавиш остановлен".to_string())?;
        self.wake_thread();
        rx.recv_timeout(Duration::from_secs(5))
            .map_err(|_| "Горячие клавиши не ответили вовремя".to_string())?
    }

    pub fn set_editing(&self, enabled: bool) -> Result<(), String> {
        let (tx, rx) = mpsc::channel();
        self.tx
            .send(HotkeyCmd::Editing(enabled, tx))
            .map_err(|_| "Поток горячих клавиш остановлен".to_string())?;
        self.wake_thread();
        rx.recv_timeout(Duration::from_secs(5))
            .map_err(|_| "Горячие клавиши не ответили вовремя".to_string())?
    }

    pub fn state(&self) -> (bool, String) {
        self.status.lock().expect("hotkey status lock").clone()
    }

    pub fn shutdown(&self) {
        let _ = self.tx.send(HotkeyCmd::Shutdown);
        self.wake_thread();
    }

    #[cfg(windows)]
    fn wake_thread(&self) {
        use windows::Win32::Foundation::{LPARAM, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::PostThreadMessageW;
        unsafe {
            let _ = PostThreadMessageW(self.tid, 0x8001, WPARAM(0), LPARAM(0));
        }
    }

    #[cfg(not(windows))]
    fn wake_thread(&self) {}
}

#[cfg(windows)]
fn run_hotkey_loop<F>(
    cmd_rx: mpsc::Receiver<HotkeyCmd>,
    ready_tx: Sender<u32>,
    status: Arc<Mutex<(bool, String)>>,
    cb: Arc<F>,
) where
    F: Fn(&str) + Send + Sync + 'static,
{
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        HOT_KEY_MODIFIERS, MOD_NOREPEAT, RegisterHotKey, UnregisterHotKey,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetMessageW, MSG, PM_NOREMOVE, PeekMessageW, SetTimer, WM_HOTKEY, WM_TIMER,
    };

    let tid = unsafe { GetCurrentThreadId() };
    let mut msg = MSG::default();
    unsafe {
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
        let _ = SetTimer(None, 1, 1000, None);
    }
    let _ = ready_tx.send(tid);

    let mut registered: HashMap<String, i32> = HashMap::new();
    let mut id_to_action: HashMap<i32, String> = HashMap::new();
    let mut desired: HashMap<String, String> = HashMap::new();
    let mut next_id: i32 = 100;
    let mut edit_until: Option<Instant> = None;

    let bind = |values: &HashMap<String, String>,
                registered: &mut HashMap<String, i32>,
                id_to_action: &mut HashMap<i32, String>,
                next_id: &mut i32,
                status: &Arc<Mutex<(bool, String)>>|
     -> Result<(), String> {
        let mut additions: HashMap<String, i32> = HashMap::new();
        for combo in values.values() {
            if registered.contains_key(combo) || additions.contains_key(combo) {
                continue;
            }
            let parsed = match parse_hotkey(combo) {
                Ok(p) => p,
                Err(e) => {
                    for id in additions.values() {
                        unsafe {
                            let _ = UnregisterHotKey(None, *id);
                        }
                    }
                    *status.lock().unwrap() = (false, e.clone());
                    return Err(e);
                }
            };
            *next_id += 1;
            let id = *next_id;
            let mods = HOT_KEY_MODIFIERS(parsed.mods) | MOD_NOREPEAT;
            let ok = unsafe { RegisterHotKey(None, id, mods, parsed.vk) };
            if ok.is_err() {
                for aid in additions.values() {
                    unsafe {
                        let _ = UnregisterHotKey(None, *aid);
                    }
                }
                let err =
                    format!("{combo} уже занята другой программой. Выберите другую комбинацию.");
                *status.lock().unwrap() = (false, err.clone());
                return Err(err);
            }
            additions.insert(combo.clone(), id);
        }

        let keep: HashSet<&String> = values.values().collect();
        registered.retain(|k, id| {
            if keep.contains(k) {
                true
            } else {
                unsafe {
                    let _ = UnregisterHotKey(None, *id);
                }
                false
            }
        });
        registered.extend(additions);
        id_to_action.clear();
        for (action, combo) in values {
            if let Some(id) = registered.get(combo) {
                id_to_action.insert(*id, action.clone());
            }
        }
        *status.lock().unwrap() = (true, String::new());
        Ok(())
    };

    loop {
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                HotkeyCmd::Configure(vals, reply) => {
                    let res = bind(
                        &vals,
                        &mut registered,
                        &mut id_to_action,
                        &mut next_id,
                        &status,
                    );
                    if res.is_ok() {
                        desired = vals;
                        edit_until = None;
                    }
                    let _ = reply.send(res);
                }
                HotkeyCmd::Editing(enabled, reply) => {
                    if enabled {
                        let empty = HashMap::new();
                        let _ = bind(
                            &empty,
                            &mut registered,
                            &mut id_to_action,
                            &mut next_id,
                            &status,
                        );
                        edit_until = Some(Instant::now() + Duration::from_secs(15));
                        let _ = reply.send(Ok(()));
                    } else {
                        edit_until = None;
                        let res = bind(
                            &desired,
                            &mut registered,
                            &mut id_to_action,
                            &mut next_id,
                            &status,
                        );
                        let _ = reply.send(res);
                    }
                }
                HotkeyCmd::Shutdown => {
                    for id in registered.values() {
                        unsafe {
                            let _ = UnregisterHotKey(None, *id);
                        }
                    }
                    return;
                }
            }
        }

        let got = unsafe { GetMessageW(&mut msg, None, 0, 0) }.0;
        if got <= 0 {
            break;
        }
        if msg.message == WM_TIMER
            && let Some(until) = edit_until
            && Instant::now() >= until
        {
            edit_until = None;
            let _ = bind(
                &desired,
                &mut registered,
                &mut id_to_action,
                &mut next_id,
                &status,
            );
        } else if msg.message == WM_HOTKEY && edit_until.is_none() {
            let id = msg.wParam.0 as i32;
            if let Some(action) = id_to_action.get(&id).cloned() {
                let cb_ref = cb.clone();
                thread::spawn(move || cb_ref(&action));
            }
        }
    }

    for id in registered.values() {
        unsafe {
            let _ = UnregisterHotKey(None, *id);
        }
    }
}

#[cfg(not(windows))]
fn run_hotkey_loop<F>(
    _cmd_rx: mpsc::Receiver<HotkeyCmd>,
    ready_tx: Sender<u32>,
    _status: Arc<Mutex<(bool, String)>>,
    _cb: Arc<F>,
) where
    F: Fn(&str) + Send + Sync + 'static,
{
    let _ = ready_tx.send(0);
}

#[cfg(test)]
mod tests {
    use super::{parse_hotkey, validate_hotkeys};
    use serde_json::json;

    #[test]
    fn parses_and_validates_hotkeys() {
        let p = parse_hotkey("ctrl + alt + f10").unwrap();
        assert_eq!(p.canonical, "Ctrl+Alt+F10");
        assert!(parse_hotkey("F12").is_err());
        assert!(parse_hotkey("A").is_err());

        let valid = validate_hotkeys(&json!({
            "save": "Ctrl+Alt+F10",
            "window": "Ctrl+Alt+F8",
            "clip_1": "Ctrl+Alt+F6"
        }))
        .unwrap();
        assert_eq!(valid["save"].as_str(), Some("Ctrl+Alt+F10"));
        assert!(
            validate_hotkeys(&json!({
                "save": "Ctrl+Alt+F10",
                "window": "Ctrl+Alt+F10"
            }))
            .is_err()
        );
    }
}
