use tauri::{
    menu::{Menu, MenuItem, PredefinedMenuItem},
    tray::TrayIconBuilder,
    App,
};

#[cfg(target_os = "windows")]
use tauri::tray::{MouseButton, MouseButtonState, TrayIconEvent};

use crate::desktop::open_main_window;

const OPEN_MENU_ID: &str = "tray-open";
const QUIT_MENU_ID: &str = "tray-quit";

pub fn create(
    app: &mut App,
    #[cfg(windows)] harness: cursor_server::local_app::CursorHarness,
) -> tauri::Result<()> {
    let open = MenuItem::with_id(app, OPEN_MENU_ID, "打开 Cursor BYOK", true, None::<&str>)?;
    let separator = PredefinedMenuItem::separator(app)?;
    let quit = MenuItem::with_id(app, QUIT_MENU_ID, "退出", true, None::<&str>)?;
    #[cfg(windows)]
    let ssh = MenuItem::with_id(
        app,
        "ssh-status",
        "Agents SSH · 等待本地代理",
        false,
        None::<&str>,
    )?;
    #[cfg(windows)]
    {
        let status = ssh.clone();
        let ports = harness.proxy_events();
        tauri::async_runtime::spawn(async move {
            let data = match cursor_server::config::managed_data_dir() {
                Ok(path) => path,
                Err(_) => {
                    let _ = status.set_text("Agents SSH · 配置目录不可用");
                    return;
                }
            };
            let Some(windows) = std::env::var_os("SystemRoot") else {
                return;
            };
            let exe = std::path::PathBuf::from(windows).join(r"System32\OpenSSH\ssh.exe");
            cursor_server::local_app::agent_ssh::supervise(ports, &data, &exe, |message| {
                let _ = status.set_text(format!("Agents SSH · {message}"));
            })
            .await;
        });
    }
    #[cfg(target_os = "windows")]
    let menu = Menu::with_items(app, &[&open, &ssh, &separator, &quit])?;
    #[cfg(not(target_os = "windows"))]
    let menu = Menu::with_items(app, &[&open, &separator, &quit])?;

    #[cfg(target_os = "macos")]
    let icon = tauri::include_image!("./icons/tray-macos.png");
    #[cfg(not(target_os = "macos"))]
    let icon = tauri::include_image!("./icons/32x32.png");

    TrayIconBuilder::with_id("main")
        .icon(icon)
        .icon_as_template(cfg!(target_os = "macos"))
        .tooltip("Cursor BYOK")
        .menu(&menu)
        .show_menu_on_left_click(cfg!(target_os = "macos"))
        .on_menu_event(|app, event| match event.id().as_ref() {
            OPEN_MENU_ID => {
                let _ = open_main_window(app);
            }
            QUIT_MENU_ID => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            #[cfg(target_os = "windows")]
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                let _ = open_main_window(tray.app_handle());
            }

            #[cfg(not(target_os = "windows"))]
            let _ = (tray, event);
        })
        .build(app)?;
    Ok(())
}
