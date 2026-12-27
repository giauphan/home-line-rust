#[cfg(windows)]
use std::cell::RefCell;
use std::collections::VecDeque;
use std::env;
use std::fs;
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
#[cfg(windows)]
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use eframe::egui;

pub const ICON_DIM: u32 = 64;
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
#[cfg(windows)]
const RUN_REG_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
#[cfg(windows)]
const RUN_REG_VALUE: &str = "FreeHomeLine";

#[cfg(windows)]
thread_local! {
    static WIN_TRAY: RefCell<Option<tray_icon::TrayIcon>> = const { RefCell::new(None) };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CliLaunchMode {
    NormalGui,
    MinimizedToTray,
    HeadlessDaemon,
}

pub fn parse_cli_mode(args: &[String]) -> CliLaunchMode {
    for arg in args.iter().skip(1) {
        let a = arg.trim();
        if a.eq_ignore_ascii_case("--headless") || a.eq_ignore_ascii_case("--service") {
            return CliLaunchMode::HeadlessDaemon;
        }
        if a.eq_ignore_ascii_case("--minimized")
            || a.eq_ignore_ascii_case("--tray")
            || a.eq_ignore_ascii_case("--background")
        {
            return CliLaunchMode::MinimizedToTray;
        }
    }
    CliLaunchMode::NormalGui
}

pub fn has_relaunch_wait_flag(args: &[String]) -> bool {
    args.iter()
        .skip(1)
        .any(|a| a.trim().eq_ignore_ascii_case("--relaunch-wait"))
}

pub fn reclaim_legacy_instance_if_port_busy(port: u16) -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    if TcpStream::connect_timeout(&addr, Duration::from_millis(120)).is_err() {
        return false;
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let my_pid = std::process::id();
        let pid_filter = format!("PID ne {my_pid}");
        let mut killed = false;
        for exe_name in ["FreeHomeLine-Windows-x64.exe", "FreeHomeLine.exe"] {
            let ok = Command::new("taskkill")
                .args(["/F", "/FI", &pid_filter, "/IM", exe_name])
                .creation_flags(CREATE_NO_WINDOW)
                .output()
                .map(|o| {
                    o.status.success() && String::from_utf8_lossy(&o.stdout).contains("SUCCESS")
                })
                .unwrap_or(false);
            if ok {
                killed = true;
            }
        }
        if killed {
            std::thread::sleep(Duration::from_millis(320));
        }
        killed
    }
    #[cfg(not(windows))]
    {
        false
    }
}

pub fn build_app_icon_rgba() -> Vec<u8> {
    let mut rgba = Vec::with_capacity((ICON_DIM * ICON_DIM * 4) as usize);
    let cx = 32.0_f32;
    let cy = 32.0_f32;
    let half = 28.0_f32;
    let r = 13.0_f32;

    for y in 0..ICON_DIM {
        let fy = y as f32 + 0.5;
        let t = (fy / 64.0).clamp(0.0, 1.0);
        for x in 0..ICON_DIM {
            let fx = x as f32 + 0.5;
            let qx = (fx - cx).abs() - (half - r);
            let qy = (fy - cy).abs() - (half - r);
            let out_dist = qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r;

            if out_dist > 0.8 {
                rgba.extend_from_slice(&[0, 0, 0, 0]);
                continue;
            }
            let edge_alpha = ((0.8 - out_dist) / 1.6).clamp(0.0, 1.0);
            let mut red = (16.0 + 8.0 * (1.0 - t)) as u8;
            let mut green = (24.0 + 28.0 * (1.0 - t)) as u8;
            let mut blue = (30.0 + 20.0 * (1.0 - t)) as u8;

            if out_dist > -2.4 {
                red = 39;
                green = 196;
                blue = 122;
            }

            let dx = (fx - cx).abs();
            let roof_y = 17.0 + dx * 0.78;
            let on_roof = dx <= 16.5 && (fy - roof_y).abs() <= 2.4;
            let on_walls = (10.5..=13.3).contains(&dx) && (28.0..=45.5).contains(&fy);
            let on_base = dx <= 13.3 && (43.0..=45.8).contains(&fy);
            let on_core = (fx - cx).hypot(fy - 36.0) <= 4.6;

            if on_roof || on_walls || on_base {
                red = 242;
                green = 250;
                blue = 246;
            } else if on_core {
                red = 46;
                green = 213;
                blue = 132;
            }
            rgba.extend_from_slice(&[red, green, blue, (edge_alpha * 255.0) as u8]);
        }
    }
    rgba
}

#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    ShowWindow,
    StartGateway,
    StopGateway,
    QuitApp,
}

#[cfg(windows)]
fn set_win_tray_tooltip(tip: &str) {
    WIN_TRAY.with(|cell| {
        if let Ok(borrow) = cell.try_borrow() {
            if let Some(ref tray) = *borrow {
                let _ = tray.set_tooltip(Some(tip));
            }
        }
    });
}

pub fn cleanup_tray_icon() {
    #[cfg(windows)]
    {
        WIN_TRAY.with(|cell| {
            if let Ok(mut borrow) = cell.try_borrow_mut() {
                let _ = borrow.take();
            }
        });
    }
}

pub struct TrayController {
    actions: Arc<Mutex<VecDeque<TrayAction>>>,
    available: bool,
    #[cfg(windows)]
    last_state: Option<(bool, bool)>,
}

impl TrayController {
    pub fn init(
        ctx: &egui::Context,
        main_hwnd: Option<isize>,
        direct_handler: Arc<dyn Fn(TrayAction) + Send + Sync>,
    ) -> Self {
        let actions: Arc<Mutex<VecDeque<TrayAction>>> = Arc::new(Mutex::new(VecDeque::new()));

        #[cfg(windows)]
        {
            use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
            use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

            let q_click = actions.clone();
            let ctx_click = ctx.clone();
            let cb_click = direct_handler.clone();
            TrayIconEvent::set_event_handler(Some(move |event| {
                let should_show = matches!(
                    event,
                    TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } | TrayIconEvent::DoubleClick {
                        button: MouseButton::Left,
                        ..
                    }
                );
                if should_show {
                    if let Some(hwnd) = main_hwnd {
                        win_hwnd_ffi::show_and_focus_hwnd(hwnd);
                    }
                    cb_click(TrayAction::ShowWindow);
                    q_click
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push_back(TrayAction::ShowWindow);
                    ctx_click.request_repaint();
                }
            }));

            let q_menu = actions.clone();
            let ctx_menu = ctx.clone();
            MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
                let mapped = match event.id.as_ref() {
                    "show" => Some(TrayAction::ShowWindow),
                    "start" => Some(TrayAction::StartGateway),
                    "stop" => Some(TrayAction::StopGateway),
                    "quit" => Some(TrayAction::QuitApp),
                    _ => None,
                };
                if let Some(act) = mapped {
                    if act == TrayAction::ShowWindow {
                        if let Some(hwnd) = main_hwnd {
                            win_hwnd_ffi::show_and_focus_hwnd(hwnd);
                        }
                    }
                    direct_handler(act);
                    match act {
                        TrayAction::StartGateway => {
                            set_win_tray_tooltip("Free Home Line — Đang chạy ngầm");
                        }
                        TrayAction::StopGateway => {
                            set_win_tray_tooltip("Free Home Line — Đã dừng");
                        }
                        TrayAction::QuitApp => {
                            cleanup_tray_icon();
                            win_hwnd_ffi::release_single_instance();
                            std::process::exit(0);
                        }
                        TrayAction::ShowWindow => {}
                    }
                    q_menu
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push_back(act);
                    ctx_menu.request_repaint();
                }
            }));

            let item_show = MenuItem::with_id("show", "Mở Bảng Điều Khiển (Open)", true, None);
            let item_start = MenuItem::with_id("start", "Khởi Chạy Gateway (Start)", true, None);
            let item_stop = MenuItem::with_id("stop", "Dừng Gateway (Stop)", true, None);
            let sep = PredefinedMenuItem::separator();
            let item_quit = MenuItem::with_id("quit", "Thoát Hẳn (Quit)", true, None);

            let built = Icon::from_rgba(build_app_icon_rgba(), ICON_DIM, ICON_DIM)
                .ok()
                .and_then(|icon| {
                    let menu = Menu::new();
                    let _ = menu.append(&item_show);
                    let _ = menu.append(&item_start);
                    let _ = menu.append(&item_stop);
                    let _ = menu.append(&sep);
                    let _ = menu.append(&item_quit);
                    TrayIconBuilder::new()
                        .with_tooltip("Free Home Line")
                        .with_menu_on_left_click(false)
                        .with_menu(Box::new(menu))
                        .with_icon(icon)
                        .build()
                        .ok()
                });

            let available = built.is_some();
            WIN_TRAY.with(|cell| {
                if let Ok(mut borrow) = cell.try_borrow_mut() {
                    *borrow = built;
                }
            });

            Self {
                actions,
                available,
                last_state: None,
            }
        }

        #[cfg(not(windows))]
        {
            let _ = (ctx, main_hwnd, direct_handler);
            Self {
                actions,
                available: false,
            }
        }
    }

    pub fn is_available(&self) -> bool {
        self.available
    }

    pub fn action_queue(&self) -> Arc<Mutex<VecDeque<TrayAction>>> {
        self.actions.clone()
    }

    pub fn poll_actions(&self) -> Vec<TrayAction> {
        let mut guard = self.actions.lock().unwrap_or_else(|e| e.into_inner());
        guard.drain(..).collect()
    }

    pub fn sync_status(&mut self, is_running: bool, is_vi: bool) {
        #[cfg(windows)]
        {
            let next = (is_running, is_vi);
            if self.last_state == Some(next) {
                return;
            }
            self.last_state = Some(next);
            let tip = match (is_running, is_vi) {
                (true, true) => "Free Home Line — Đang chạy ngầm",
                (false, true) => "Free Home Line — Đã dừng",
                (true, false) => "Free Home Line — Gateway Running",
                (false, false) => "Free Home Line — Gateway Stopped",
            };
            set_win_tray_tooltip(tip);
        }
        #[cfg(not(windows))]
        {
            let _ = (is_running, is_vi);
        }
    }
}

impl Drop for TrayController {
    fn drop(&mut self) {
        cleanup_tray_icon();
    }
}

pub fn is_autostart_enabled() -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        Command::new("reg")
            .args(["query", RUN_REG_KEY, "/v", RUN_REG_VALUE])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }
    #[cfg(not(windows))]
    {
        false
    }
}

pub fn set_autostart_minimized(enable: bool, target_exe: Option<&Path>) -> Result<String, String> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        if enable {
            let exe = match target_exe {
                Some(p) => p.to_path_buf(),
                None => env::current_exe().map_err(|e| format!("Cannot locate EXE: {e}"))?,
            };
            let cmd_val = format!("\"{}\" --minimized", exe.display());
            let out = Command::new("reg")
                .args([
                    "add",
                    RUN_REG_KEY,
                    "/v",
                    RUN_REG_VALUE,
                    "/t",
                    "REG_SZ",
                    "/d",
                    &cmd_val,
                    "/f",
                ])
                .creation_flags(CREATE_NO_WINDOW)
                .output()
                .map_err(|e| format!("Failed running reg.exe: {e}"))?;
            if !out.status.success() {
                return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
            }
            Ok(format!("Enabled Windows startup ({cmd_val})"))
        } else {
            let _ = Command::new("reg")
                .args(["delete", RUN_REG_KEY, "/v", RUN_REG_VALUE, "/f"])
                .creation_flags(CREATE_NO_WINDOW)
                .output();
            Ok("Disabled Windows startup".to_string())
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (enable, target_exe);
        Err("Windows startup integration is only available on Windows".to_string())
    }
}

pub fn start_menu_shortcut_path() -> Option<PathBuf> {
    env::var_os("APPDATA").map(|app| {
        PathBuf::from(app)
            .join("Microsoft")
            .join("Windows")
            .join("Start Menu")
            .join("Programs")
            .join("Free Home Line.lnk")
    })
}

pub fn desktop_shortcut_path() -> Option<PathBuf> {
    env::var_os("USERPROFILE").map(|p| PathBuf::from(p).join("Desktop").join("Free Home Line.lnk"))
}

pub fn has_start_menu_shortcut() -> bool {
    start_menu_shortcut_path().is_some_and(|p| p.exists())
}

#[cfg(windows)]
fn escape_ps_single_quoted(s: &str) -> String {
    s.replace('\'', "''")
}

#[cfg(windows)]
fn create_shortcut_lnk(lnk_path: &Path, target_exe: &Path, work_dir: &Path) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    if let Some(parent) = lnk_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let lnk = escape_ps_single_quoted(&lnk_path.display().to_string());
    let exe = escape_ps_single_quoted(&target_exe.display().to_string());
    let dir = escape_ps_single_quoted(&work_dir.display().to_string());
    let script = format!(
        "$w = New-Object -ComObject WScript.Shell; \
         $s = $w.CreateShortcut('{lnk}'); \
         $s.TargetPath = '{exe}'; \
         $s.WorkingDirectory = '{dir}'; \
         $s.IconLocation = '{exe},0'; \
         $s.Description = 'Free Home Line Residential Proxy & CGNAT Gateway'; \
         $s.Save()"
    );
    let out = Command::new("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-Command",
            &script,
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("Failed running PowerShell shortcut builder: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    Ok(())
}

pub fn pin_current_to_start_menu(work_dir: &Path) -> Result<PathBuf, String> {
    #[cfg(windows)]
    {
        let exe = env::current_exe().map_err(|e| format!("Cannot locate EXE: {e}"))?;
        let lnk = start_menu_shortcut_path()
            .ok_or_else(|| "APPDATA environment variable missing".to_string())?;
        create_shortcut_lnk(&lnk, &exe, work_dir)?;
        Ok(lnk)
    }
    #[cfg(not(windows))]
    {
        let _ = work_dir;
        Err("Start Menu shortcut is only supported on Windows".to_string())
    }
}

pub fn create_desktop_shortcut(work_dir: &Path) -> Result<PathBuf, String> {
    #[cfg(windows)]
    {
        let exe = env::current_exe().map_err(|e| format!("Cannot locate EXE: {e}"))?;
        let lnk = desktop_shortcut_path()
            .ok_or_else(|| "USERPROFILE environment variable missing".to_string())?;
        create_shortcut_lnk(&lnk, &exe, work_dir)?;
        Ok(lnk)
    }
    #[cfg(not(windows))]
    {
        let _ = work_dir;
        Err("Desktop shortcut is only supported on Windows".to_string())
    }
}

pub fn install_to_local_appdata_and_pin(
    current_root: &Path,
    enable_autostart: bool,
) -> Result<(PathBuf, Option<PathBuf>), String> {
    #[cfg(windows)]
    {
        let local_app = env::var_os("LOCALAPPDATA")
            .ok_or_else(|| "LOCALAPPDATA environment variable missing".to_string())?;
        let dest_dir = PathBuf::from(local_app).join("FreeHomeLine");
        fs::create_dir_all(&dest_dir)
            .map_err(|e| format!("Failed creating {}: {e}", dest_dir.display()))?;

        let current_exe = env::current_exe().map_err(|e| format!("Cannot locate EXE: {e}"))?;
        let dest_exe = dest_dir.join("FreeHomeLine.exe");
        let switched_exe = if current_exe != dest_exe {
            fs::copy(&current_exe, &dest_exe)
                .map_err(|e| format!("Failed copying EXE to {}: {e}", dest_exe.display()))?;
            Some(dest_exe.clone())
        } else {
            None
        };
        for cfg_name in ["relay.env", "users.json", "lines.json"] {
            let src_f = current_root.join(cfg_name);
            let dst_f = dest_dir.join(cfg_name);
            if src_f.exists() && src_f != dst_f {
                let _ = fs::copy(&src_f, &dst_f);
            }
        }

        if let Some(lnk) = start_menu_shortcut_path() {
            create_shortcut_lnk(&lnk, &dest_exe, &dest_dir)?;
        }
        if enable_autostart {
            let _ = set_autostart_minimized(true, Some(&dest_exe));
        }
        Ok((dest_dir, switched_exe))
    }
    #[cfg(not(windows))]
    {
        let _ = (current_root, enable_autostart);
        Err("Local AppData installation is only supported on Windows".to_string())
    }
}

pub fn spawn_installed_exe(dest_exe: &Path, dest_dir: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        Command::new(dest_exe)
            .arg("--relaunch-wait")
            .current_dir(dest_dir)
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("Failed launching {}: {e}", dest_exe.display()))
    }
    #[cfg(not(windows))]
    {
        let _ = (dest_exe, dest_dir);
        Err("Windows only".to_string())
    }
}

pub fn open_start_menu_folder() {
    #[cfg(windows)]
    {
        if let Some(dir) = start_menu_shortcut_path().as_deref().and_then(Path::parent) {
            let _ = Command::new("explorer").arg(dir).spawn();
        }
    }
}

pub fn remove_all_windows_integrations() -> String {
    let _ = set_autostart_minimized(false, None);
    if let Some(sm) = start_menu_shortcut_path() {
        let _ = fs::remove_file(sm);
    }
    if let Some(dt) = desktop_shortcut_path() {
        let _ = fs::remove_file(dt);
    }
    "Removed Windows startup entry, Start Menu shortcut & Desktop shortcut".to_string()
}

#[cfg(test)]
mod tests {
    use super::{
        build_app_icon_rgba, has_relaunch_wait_flag, parse_cli_mode, CliLaunchMode, ICON_DIM,
    };

    #[test]
    fn test_cli_mode_and_relaunch_flags() {
        assert_eq!(
            parse_cli_mode(&["app.exe".to_string()]),
            CliLaunchMode::NormalGui
        );
        assert_eq!(
            parse_cli_mode(&["app.exe".to_string(), "--minimized".to_string()]),
            CliLaunchMode::MinimizedToTray
        );
        assert_eq!(
            parse_cli_mode(&["app.exe".to_string(), "--TRAY".to_string()]),
            CliLaunchMode::MinimizedToTray
        );
        assert_eq!(
            parse_cli_mode(&["app.exe".to_string(), "--headless".to_string()]),
            CliLaunchMode::HeadlessDaemon
        );
        assert!(!has_relaunch_wait_flag(&["app.exe".to_string()]));
        assert!(has_relaunch_wait_flag(&[
            "app.exe".to_string(),
            "--relaunch-wait".to_string()
        ]));
    }

    #[test]
    fn test_icon_rgba_dimensions_and_alpha() {
        let rgba = build_app_icon_rgba();
        assert_eq!(rgba.len(), (ICON_DIM * ICON_DIM * 4) as usize);
        let center_idx = ((32 * ICON_DIM + 32) * 4) as usize;
        assert_eq!(rgba[center_idx + 3], 255);
        assert_eq!(rgba[3], 0);
    }
}
