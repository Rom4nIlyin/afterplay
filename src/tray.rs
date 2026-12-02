use crate::assets::load_tray_rgba;
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

pub struct TrayController {
    tray: TrayIcon,
    idle_icon: Icon,
    rec_icon: Option<Icon>,
    recording: bool,
    pub open_id: MenuId,
    pub save_id: MenuId,
    pub toggle_replay_id: MenuId,
    pub exit_id: MenuId,
}

pub fn create_tray() -> Result<TrayController, String> {
    let (rgba, width, height) = load_tray_rgba("afterplay.ico")
        .ok_or_else(|| "Не найдена встроенная иконка afterplay.ico".to_string())?;
    let idle_icon = Icon::from_rgba(rgba, width, height)
        .map_err(|e| format!("Ошибка декодирования иконки трея: {e}"))?;
    let rec_icon = load_tray_rgba("afterplay-recording.ico")
        .and_then(|(r, w, h)| Icon::from_rgba(r, w, h).ok());

    let menu = Menu::new();
    let open_item = MenuItem::new("Открыть AFTERPLAY", true, None);
    let save_item = MenuItem::new("Сохранить повтор", true, None);
    let toggle_replay_item = MenuItem::new("Повтор: вкл / выкл", true, None);
    let sep = PredefinedMenuItem::separator();
    let exit_item = MenuItem::new("Выйти полностью", true, None);
    let open_id = open_item.id().clone();
    let save_id = save_item.id().clone();
    let toggle_replay_id = toggle_replay_item.id().clone();
    let exit_id = exit_item.id().clone();

    menu.append(&open_item).map_err(|e| e.to_string())?;
    menu.append(&save_item).map_err(|e| e.to_string())?;
    menu.append(&toggle_replay_item)
        .map_err(|e| e.to_string())?;
    menu.append(&sep).map_err(|e| e.to_string())?;
    menu.append(&exit_item).map_err(|e| e.to_string())?;

    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip("AFTERPLAY")
        .with_icon(idle_icon.clone())
        .build()
        .map_err(|e| format!("Ошибка создания трея: {e}"))?;

    Ok(TrayController {
        tray,
        idle_icon,
        rec_icon,
        recording: false,
        open_id,
        save_id,
        toggle_replay_id,
        exit_id,
    })
}

impl TrayController {
    /// Updates the tray icon and tooltip to reflect whether capture is active.
    pub fn set_recording(&mut self, active: bool) {
        if self.recording == active {
            return;
        }
        self.recording = active;
        if active {
            if let Some(ref icon) = self.rec_icon {
                let _ = self.tray.set_icon(Some(icon.clone()));
            }
            let _ = self.tray.set_tooltip(Some("AFTERPLAY · Идёт запись"));
        } else {
            let _ = self.tray.set_icon(Some(self.idle_icon.clone()));
            let _ = self.tray.set_tooltip(Some("AFTERPLAY"));
        }
    }
}

pub fn try_recv_menu_event() -> Option<MenuEvent> {
    MenuEvent::receiver().try_recv().ok()
}
