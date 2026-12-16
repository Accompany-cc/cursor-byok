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

#[cfg(target_os = "windows")]
const SSH_MENU_ID: &str = "tray-ssh-agent";

#[cfg(target_os = "windows")]
fn open_ssh_agent(app: &tauri::AppHandle) -> tauri::Result<()> {
    use std::{os::windows::process::CommandExt, process::Command};
    use tauri::Manager;

    let dir = app.path().resource_dir()?.join("ssh-agent");
    let windows = std::env::var_os("SystemRoot")
        .ok_or_else(|| std::io::Error::other("SystemRoot is missing"))?;
    let shell =
        std::path::PathBuf::from(windows).join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    // Prompt for the SSH target in the visible console. The user owns its lifetime.
    Command::new(shell)
        .current_dir(&dir)
        .args([
            "-NoProfile",
            "-NoExit",
            "-ExecutionPolicy",
            "RemoteSigned",
            "-File",
        ])
        .arg(dir.join("Start-ByokSsh.ps1"))
        .arg("-Start")
        .creation_flags(windows_sys::Win32::System::Threading::CREATE_NEW_CONSOLE)
        .spawn()?;
    Ok(())
}

pub fn create(app: &mut App) -> tauri::Result<()> {
    let open = MenuItem::with_id(app, OPEN_MENU_ID, "打开 Cursor BYOK", true, None::<&str>)?;
    let separator = PredefinedMenuItem::separator(app)?;
    let quit = MenuItem::with_id(app, QUIT_MENU_ID, "退出", true, None::<&str>)?;
    #[cfg(target_os = "windows")]
    let ssh = MenuItem::with_id(
        app,
        SSH_MENU_ID,
        "启动 Agents SSH 代理…",
        true,
        None::<&str>,
    )?;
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
            #[cfg(target_os = "windows")]
            SSH_MENU_ID => {
                if let Err(error) = open_ssh_agent(app) {
                    tracing::error!(%error, "failed to launch SSH bridge");
                    rfd::MessageDialog::new()
                        .set_title("Cursor BYOK")
                        .set_description(format!("无法启动 SSH 代理：{error}"))
                        .set_level(rfd::MessageLevel::Error)
                        .show();
                }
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
