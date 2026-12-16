//! Frameless Liquid Glass WebView2 GUI powered by `tao` + `wry`.

use std::env;
use std::path::PathBuf;
use std::thread;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use serde::{Deserialize, Serialize};
use tao::dpi::{LogicalSize, PhysicalPosition};
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::platform::windows::{WindowBuilderExtWindows, WindowExtWindows};
use tao::window::WindowBuilder;
use windows_sys::Win32::Foundation::RECT;
use windows_sys::Win32::UI::WindowsAndMessaging::{SystemParametersInfoW, SPI_GETWORKAREA};
use wry::{WebContext, WebViewBuilder};

use crate::install;
use crate::win_os;
use crate::{perform_install, perform_uninstall};

const UI_HTML_TEMPLATE: &str = include_str!("ui.html");
const BRAND_LOGO_PNG: &[u8] =
    include_bytes!("../../../assets/icons/brand/omnirec-logo-full-512.png");
const BANNER_JPEG: &[u8] = include_bytes!("../assets/banner-1600.jpg");

/// Primary monitor work area (taskbar excluded), in physical pixels.
fn primary_work_area() -> Option<(i32, i32, i32, i32)> {
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            &mut rect as *mut _ as *mut core::ffi::c_void,
            0,
        )
    };
    (ok != 0).then_some((
        rect.left,
        rect.top,
        rect.right - rect.left,
        rect.bottom - rect.top,
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuiMode {
    Install,
    Uninstall,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct BootState {
    mode: String,
    version: String,
    lang: String,
    dark: bool,
    install_dir: String,
    existing_install: bool,
    ffmpeg_found: bool,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "cmd", rename_all = "camelCase")]
enum IpcCommand {
    Drag,
    Minimize,
    Close,
    Theme {
        dark: bool,
    },
    Inspect {
        dir: String,
    },
    Browse {
        #[serde(rename = "currentDir")]
        current_dir: String,
        #[serde(default)]
        lang: Option<String>,
    },
    Install {
        dir: String,
        #[serde(rename = "desktopShortcut")]
        desktop_shortcut: bool,
        #[serde(default)]
        lang: Option<String>,
    },
    Launch {
        // The UI may send exePath, but only trusted_exe captured from installDone is used.
        #[serde(default)]
        lang: Option<String>,
    },
    Uninstall {
        dir: String,
        #[serde(rename = "purgeData", default)]
        purge_data: bool,
        #[serde(default)]
        lang: Option<String>,
    },
}

#[derive(Debug)]
enum AppEvent {
    Ipc(String),
    EmitJs(serde_json::Value),
}

fn build_html(boot: &BootState) -> String {
    let logo_uri = format!("data:image/png;base64,{}", BASE64.encode(BRAND_LOGO_PNG));
    let banner_uri = format!("data:image/jpeg;base64,{}", BASE64.encode(BANNER_JPEG));
    let boot_json = serde_json::to_string(boot)
        .unwrap_or_else(|_| "{}".to_string())
        .replace("</", "<\\/");
    UI_HTML_TEMPLATE
        .replace("__LOGO_DATA_URI__", &logo_uri)
        .replace("__BANNER_DATA_URI__", &banner_uri)
        .replace("__BOOT_JSON__", &boot_json)
}

pub fn run(mode: GuiMode, version: String) -> Result<(), String> {
    if mode == GuiMode::Uninstall {
        // GUI 卸载可能由资源管理器或系统设置以安装目录为 CWD 启动，先切到 %TEMP% 释放目录句柄。
        let _ = env::set_current_dir(env::temp_dir());
    }
    let zh = win_os::is_system_zh();
    if !win_os::is_webview2_installed() {
        win_os::prompt_webview2_download(zh);
        return Ok(());
    }

    let dark = win_os::is_system_dark();
    let initial_dir = match mode {
        GuiMode::Install => crate::preferred_install_dir(),
        GuiMode::Uninstall => crate::resolve_uninstall_dir(None)?,
    };
    let existing = install::has_existing_install(&initial_dir);

    let boot = BootState {
        mode: match mode {
            GuiMode::Install => "install".to_string(),
            GuiMode::Uninstall => "uninstall".to_string(),
        },
        version,
        lang: if zh {
            "zh".to_string()
        } else {
            "en".to_string()
        },
        dark,
        install_dir: initial_dir.display().to_string(),
        existing_install: existing,
        ffmpeg_found: install::detect_ffmpeg().is_some(),
    };
    let html = build_html(&boot);

    let event_loop = EventLoopBuilder::<AppEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    let window = WindowBuilder::new()
        .with_title(match mode {
            GuiMode::Install => "OmniRec Setup",
            GuiMode::Uninstall => "OmniRec Uninstall",
        })
        .with_inner_size(LogicalSize::new(500.0, 660.0))
        .with_decorations(false)
        .with_resizable(false)
        .with_undecorated_shadow(true)
        .with_visible(false)
        .build(&event_loop)
        .map_err(|e| format!("无法创建安装窗口：{e}"))?;

    // Center in the primary monitor work area and shrink the logical window on
    // high-DPI screens so the bottom action buttons are never hidden by the taskbar.
    if let Some(monitor) = window.primary_monitor() {
        let mon_pos = monitor.position();
        let mon_size = monitor.size();
        let scale = monitor.scale_factor();
        let (work_x, work_y, work_w, work_h) = primary_work_area().unwrap_or((
            mon_pos.x,
            mon_pos.y,
            mon_size.width as i32,
            mon_size.height as i32,
        ));
        let max_w = (work_w as f64 / scale - 32.0).max(400.0);
        let max_h = (work_h as f64 / scale - 24.0).max(440.0);
        let logical = LogicalSize::new(500.0_f64.min(max_w), 660.0_f64.min(max_h));
        window.set_inner_size(logical);
        let physical = logical.to_physical::<i32>(scale);
        let x = work_x + (work_w - physical.width) / 2;
        let y = work_y + (work_h - physical.height) / 2;
        window.set_outer_position(PhysicalPosition::new(x.max(0), y.max(0)));
    }

    win_os::apply_window_material(window.hwnd(), dark);

    // Keep WebView2 user data inside %TEMP% per-process so exit cleanup can remove it cleanly.
    let wv2_dir = env::temp_dir().join(format!("omnirec-installer-wv2-{}", std::process::id()));
    let mut web_context = Some(WebContext::new(Some(wv2_dir.clone())));
    let ipc_proxy = proxy.clone();
    let mut webview = Some(
        WebViewBuilder::new_with_web_context(web_context.as_mut().expect("web context"))
            .with_html(html)
            .with_devtools(false)
            .with_ipc_handler(move |req| {
                let _ = ipc_proxy.send_event(AppEvent::Ipc(req.body().clone()));
            })
            .build(&window)
            .map_err(|e| format!("无法初始化 WebView2 界面：{e}"))?,
    );

    window.set_visible(true);

    let mut busy = false;
    let mut browsing = false;
    let mut current_zh = zh;
    let mut trusted_exe: Option<PathBuf> = None;

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::LoopDestroyed => {
                // 先释放 WebView2 与上下文，再清理本次安装器在 %TEMP% 下创建的临时目录。
                drop(webview.take());
                drop(web_context.take());
                let _ = std::fs::remove_dir_all(&wv2_dir);
            }
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                if !busy && !browsing {
                    *control_flow = ControlFlow::Exit;
                }
            }
            Event::UserEvent(AppEvent::EmitJs(payload)) => {
                if matches!(payload["type"].as_str(),Some("dirSelected" | "browseCancelled")) { browsing = false; }
                if payload["type"].as_str() == Some("installDone") {
                    if let Some(p) = payload["exePath"].as_str().filter(|s| !s.is_empty()) {
                        trusted_exe = Some(PathBuf::from(p));
                    }
                }
                if matches!(
                    payload["type"].as_str(),
                    Some("installDone" | "uninstallDone" | "installDirError"
                        | "installAppRunning" | "installDirNonEmpty" | "error")
                ) {
                    busy = false;
                }
                if let Some(wv) = webview.as_ref() {
                    if let Ok(json) = serde_json::to_string(&payload) {
                        let js = format!("window.__installerEvent && window.__installerEvent({json});");
                        let _ = wv.evaluate_script(&js);
                    }
                }
            }
            Event::UserEvent(AppEvent::Ipc(raw)) => {
                let Ok(cmd) = serde_json::from_str::<IpcCommand>(&raw) else {
                    return;
                };
                match cmd {
                    IpcCommand::Drag => {
                        let _ = window.drag_window();
                    }
                    IpcCommand::Minimize => {
                        window.set_minimized(true);
                    }
                    IpcCommand::Close => {
                        if !busy && !browsing {
                            *control_flow = ControlFlow::Exit;
                        }
                    }
                    IpcCommand::Theme { dark } => {
                        win_os::apply_window_material(window.hwnd(), dark);
                    }
                    IpcCommand::Inspect { dir } => {
                        let worker_proxy = proxy.clone();
                        thread::spawn(move || {
                            let existing = install::validate_install_dir(&dir).is_ok_and(|dir| install::has_existing_install(&dir));
                            let _ = worker_proxy.send_event(AppEvent::EmitJs(serde_json::json!({"type":"dirInspected","dir":dir,"existing":existing})));
                        });
                    }
                    IpcCommand::Browse { current_dir, lang } => {
                        if mode != GuiMode::Install || busy || browsing { return; }
                        if let Some(l) = lang.as_deref() {
                            current_zh = l != "en";
                        }
                        let dialog_zh = current_zh;
                        browsing = true;
                        let init = PathBuf::from(current_dir);
                        // IFileOpenDialog::Show(hwnd) pumps the standard modal Win32
                        // message loop: run it on the tao UI thread with the window as
                        // owner so it can never deadlock across threads or fall behind
                        // a disabled installer window.
                        let chosen = win_os::pick_folder(window.hwnd(), &init, dialog_zh);
                        browsing = false;
                        if let Some(chosen) = chosen {
                            let resolved = install::normalize_browsed_dir(&chosen);
                            let existing = install::has_existing_install(&resolved);
                            let _ = proxy.send_event(AppEvent::EmitJs(serde_json::json!({
                                "type": "dirSelected",
                                "dir": resolved.display().to_string(),
                                "existing": existing,
                            })));
                        } else {
                            let _ = proxy.send_event(AppEvent::EmitJs(
                                serde_json::json!({"type":"browseCancelled"}),
                            ));
                        }
                    }
                    IpcCommand::Install {
                        dir,
                        desktop_shortcut,
                        lang,
                    } => {
                        if mode != GuiMode::Install || busy || browsing {
                            return;
                        }
                        if let Some(l) = lang.as_deref() {
                            current_zh = l != "en";
                        }
                        let is_zh = current_zh;
                        busy = true;
                        let worker_proxy = proxy.clone();
                        thread::spawn(move || {
                            let progress_proxy = worker_proxy.clone();
                            match perform_install(&dir, desktop_shortcut, |pct, stage| {
                                let _ = progress_proxy.send_event(AppEvent::EmitJs(
                                    serde_json::json!({
                                        "type": "progress",
                                        "percent": pct,
                                        "stage": stage,
                                    }),
                                ));
                            }) {
                                Ok((target, exe_path, upgrading)) => {
                                    let _ = worker_proxy.send_event(AppEvent::EmitJs(
                                        serde_json::json!({
                                            "type": "installDone",
                                            "existing": upgrading,
                                            "installDir": target.display().to_string(),
                                            "exePath": exe_path.display().to_string(),
                                        }),
                                    ));
                                }
                                Err(error) => {
                                    let mut payload = serde_json::json!(error);
                                    if !is_zh {
                                        if let Some(msg) = payload["message"].as_str().map(str::to_owned) {
                                            payload["message"] = serde_json::Value::String(localize_error_en(&msg));
                                        }
                                    }
                                    let _ = worker_proxy.send_event(AppEvent::EmitJs(payload));
                                }
                            }
                        });
                    }
                    IpcCommand::Launch { lang } => {
                        if let Some(l) = lang.as_deref() {
                            current_zh = l != "en";
                        }
                        let Some(exe) = trusted_exe.as_ref().filter(|p| p.is_file()) else {
                            let msg = if current_zh {
                                "找不到已安装的 omnirec.exe，无法启动。"
                            } else {
                                "Cannot find the installed omnirec.exe to launch."
                            };
                            let _ = proxy.send_event(AppEvent::EmitJs(
                                serde_json::json!({ "type": "error", "message": msg }),
                            ));
                            return;
                        };
                        if let Err(err) = win_os::launch_app(exe) {
                            let msg = if current_zh {
                                format!("启动 OmniRec 失败：{err}")
                            } else {
                                format!("Failed to launch OmniRec: {err}")
                            };
                            let _ = proxy.send_event(AppEvent::EmitJs(
                                serde_json::json!({ "type": "error", "message": msg }),
                            ));
                            return;
                        }
                        *control_flow = ControlFlow::Exit;
                    }
                    IpcCommand::Uninstall { dir, purge_data, lang } => {
                        if mode != GuiMode::Uninstall {
                            return;
                        }
                        if let Some(l) = lang.as_deref() {
                            current_zh = l != "en";
                        }
                        let is_zh = current_zh;
                        let target = match install::validate_install_dir(&dir) {
                            Ok(p) => p,
                            Err(msg) => {
                                let localized = if is_zh { msg } else { localize_error_en(&msg) };
                                let _ = proxy.send_event(AppEvent::EmitJs(
                                    serde_json::json!({ "type": "error", "message": localized }),
                                ));
                                return;
                            }
                        };
                        if busy {
                            return;
                        }
                        busy = true;
                        let worker_proxy = proxy.clone();
                        thread::spawn(move || match perform_uninstall(&target, purge_data) {
                            Ok(()) => {
                                let _ = worker_proxy.send_event(AppEvent::EmitJs(
                                    serde_json::json!({ "type": "progress", "percent": 100, "stage": 2 }),
                                ));
                                let _ = worker_proxy.send_event(AppEvent::EmitJs(
                                    serde_json::json!({ "type": "uninstallDone", "purgeData": purge_data }),
                                ));
                            }
                            Err(msg) => {
                                let localized = if is_zh { msg } else { localize_error_en(&msg) };
                                let _ = worker_proxy.send_event(AppEvent::EmitJs(
                                    serde_json::json!({ "type": "error", "message": localized }),
                                ));
                            }
                        });
                    }
                }
            }
            _ => {}
        }
    });
}

/// 在英文界面下将安装器后端常见中文提示转为英文，避免中英混杂。
fn localize_error_en(msg: &str) -> String {
    if msg.contains("无法确认") {
        return "Unable to verify whether OmniRec is running. Please close it and try again."
            .into();
    }
    if msg.contains("正在运行") {
        return "OmniRec is currently running. Please close it first and try again.".into();
    }
    if msg.contains("不能为空") {
        return "Install folder cannot be empty.".into();
    }
    if msg.contains("必须是包含盘符的绝对路径") || msg.contains("绝对路径") {
        return "Please choose an absolute path with a drive letter.".into();
    }
    if msg.contains("系统目录") || msg.contains("根目录") {
        return "Cannot install into a drive root or Windows system directory.".into();
    }
    if msg.contains("其他程序") || msg.contains("非空") {
        return "The chosen folder is not empty and does not belong to OmniRec. Choose an empty folder or a subfolder.".into();
    }
    if msg.contains("权限") || msg.contains("拒绝访问") {
        return format!("Permission denied: {msg}");
    }
    msg.to_string()
}
