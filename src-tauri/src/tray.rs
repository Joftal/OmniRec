//! 托盘图标：菜单、点击唤回窗口、按监控和录制状态换图标。
//!
//! 关闭主窗口不退出应用（录制要继续跑），只把窗口藏起来；真正退出走托盘菜单或 Cmd+Q。

use tauri::image::Image;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Runtime};

pub const TRAY_ID: &str = "omnirec-tray";

const MENU_SHOW: &str = "tray:show";
const MENU_QUIT: &str = "tray:quit";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TrayStatus {
    Idle,
    Monitoring,
    Recording,
    Paused,
    Error,
}

impl TrayStatus {
    /// 录制优先于异常，异常优先于监控，监控优先于暂停，最后才是待机。
    pub(crate) fn from_activity(
        recording: bool,
        error: bool,
        monitoring: bool,
        paused: bool,
    ) -> Self {
        if recording {
            Self::Recording
        } else if error {
            Self::Error
        } else if monitoring {
            Self::Monitoring
        } else if paused {
            Self::Paused
        } else {
            Self::Idle
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct TrayAppearance {
    status: TrayStatus,
    #[cfg(windows)]
    light_taskbar: bool,
    #[cfg(windows)]
    icon_size: u32,
    /// `None` 表示还没拿到主窗口的明暗主题，先退回模板图。
    #[cfg(target_os = "macos")]
    dark_menubar: Option<bool>,
}

impl TrayAppearance {
    pub(crate) fn current<R: Runtime>(app: &AppHandle<R>, status: TrayStatus) -> Self {
        // 菜单栏配色刷新要回主线程读 NSStatusBarWindow；这里提交，
        // 下一个同步周期即可用上新配色。
        #[cfg(target_os = "macos")]
        macos::refresh_async(app);
        #[cfg(not(target_os = "macos"))]
        let _ = app;
        Self {
            status,
            #[cfg(windows)]
            light_taskbar: windows::light_taskbar(),
            #[cfg(windows)]
            icon_size: windows::small_icon_size(),
            #[cfg(target_os = "macos")]
            dark_menubar: macos::dark_menubar(),
        }
    }

    #[cfg(windows)]
    fn image(self) -> tauri::Result<Image<'static>> {
        windows::image(self)
    }

    #[cfg(target_os = "macos")]
    fn image(self) -> tauri::Result<Image<'static>> {
        macos::image(self.status, self.dark_menubar)
    }

    #[cfg(all(not(windows), not(target_os = "macos")))]
    fn image(self) -> tauri::Result<Image<'static>> {
        let bytes: &[u8] = match self.status {
            TrayStatus::Idle => {
                include_bytes!("../../assets/icons/common/png/tray/dark/tray-idle-24.png")
            }
            TrayStatus::Monitoring => {
                include_bytes!("../../assets/icons/common/png/tray/dark/tray-monitoring-24.png")
            }
            TrayStatus::Recording => {
                include_bytes!("../../assets/icons/common/png/tray/dark/tray-recording-24.png")
            }
            TrayStatus::Paused => {
                include_bytes!("../../assets/icons/common/png/tray/dark/tray-paused-24.png")
            }
            TrayStatus::Error => {
                include_bytes!("../../assets/icons/common/png/tray/dark/tray-error-24.png")
            }
        };
        Image::from_bytes(bytes)
    }

    /// 彩色菜单栏图标不能交给系统反色；主题未知时才用 Template 图。
    fn as_template(self) -> bool {
        #[cfg(target_os = "macos")]
        {
            self.dark_menubar.is_none()
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }

    pub(crate) fn sync<R: Runtime>(self, app: &AppHandle<R>, applied: &mut Option<Self>) {
        if *applied == Some(self) {
            return;
        }
        let Some(tray) = app.tray_by_id(TRAY_ID) else {
            return;
        };
        match self
            .image()
            .and_then(|icon| tray.set_icon_with_as_template(Some(icon), self.as_template()))
        {
            Ok(()) => {
                *applied = Some(self);
                #[cfg(target_os = "macos")]
                tracing::debug!(
                    status = ?self.status,
                    dark_menubar = ?self.dark_menubar,
                    template = self.as_template(),
                    "托盘图标已更新"
                );
                #[cfg(not(target_os = "macos"))]
                tracing::debug!(status = ?self.status, "托盘图标已更新");
            }
            Err(err) => tracing::warn!(error = %err, "更新托盘图标失败"),
        }
    }
}

pub(crate) fn labels() -> (&'static str, &'static str) {
    (
        crate::i18n::text("显示 OmniRec", "Show OmniRec"),
        crate::i18n::text("退出 OmniRec", "Quit OmniRec"),
    )
}

fn build_menu<R: Runtime>(app: &AppHandle<R>) -> tauri::Result<Menu<R>> {
    let (show, quit) = labels();
    let show_item = MenuItem::with_id(app, MENU_SHOW, show, true, None::<&str>)?;
    let quit_item = MenuItem::with_id(app, MENU_QUIT, quit, true, None::<&str>)?;
    Menu::with_items(app, &[&show_item, &quit_item])
}

pub fn build<R: Runtime>(app: &AppHandle<R>) -> tauri::Result<()> {
    let menu = build_menu(app)?;
    let appearance = TrayAppearance::current(app, TrayStatus::Idle);
    let builder = TrayIconBuilder::with_id(TRAY_ID)
        .tooltip("OmniRec")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .icon(appearance.image()?)
        .on_menu_event(|app, event| match event.id().as_ref() {
            MENU_SHOW => crate::lifecycle::show_main(app),
            MENU_QUIT => crate::lifecycle::on_quit_requested(app),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                crate::lifecycle::show_main(tray.app_handle());
            }
        });
    // 拿到菜单栏明暗时用彩色视网膜图，保留录制红点/监控青波；
    // 主题未知时退回模板图，让 macOS 自动反色。
    #[cfg(target_os = "macos")]
    let builder = builder.icon_as_template(appearance.as_template());
    builder.build(app)?;
    // 托盘创建后菜单栏窗口才存在，立刻再读一次配色，避免开头几秒停留在 Template。
    #[cfg(target_os = "macos")]
    {
        macos::refresh_sync();
        let refreshed = TrayAppearance::current(app, TrayStatus::Idle);
        refreshed.sync(app, &mut None);
    }
    tracing::info!("系统托盘已创建");
    Ok(())
}

/// 界面语言变化后刷新托盘菜单。
pub fn refresh<R: Runtime>(app: &AppHandle<R>) {
    let Some(tray) = app.tray_by_id(TRAY_ID) else {
        tracing::debug!("托盘尚未创建，跳过刷新");
        return;
    };
    match build_menu(app) {
        Ok(menu) => {
            if let Err(err) = tray.set_menu(Some(menu)) {
                tracing::warn!(error = %err, "更新托盘菜单失败");
            }
        }
        Err(err) => tracing::warn!(error = %err, "重建托盘菜单失败"),
    }
}

#[cfg(test)]
mod tests {
    use super::TrayStatus;

    #[test]
    fn status_prioritizes_recording_then_error_then_monitoring_then_paused() {
        assert_eq!(
            TrayStatus::from_activity(true, true, true, true),
            TrayStatus::Recording
        );
        assert_eq!(
            TrayStatus::from_activity(false, true, true, true),
            TrayStatus::Error
        );
        assert_eq!(
            TrayStatus::from_activity(false, false, true, true),
            TrayStatus::Monitoring
        );
        assert_eq!(
            TrayStatus::from_activity(false, false, false, true),
            TrayStatus::Paused
        );
        assert_eq!(
            TrayStatus::from_activity(false, false, false, false),
            TrayStatus::Idle
        );
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::{c_char, CStr};
    use std::sync::atomic::{AtomicU8, Ordering};

    use objc2::runtime::AnyObject;
    use objc2::{class, msg_send};
    use tauri::{AppHandle, Runtime};

    use super::{Image, TrayStatus};

    const THEME_UNKNOWN: u8 = 0;
    const THEME_LIGHT: u8 = 1;
    const THEME_DARK: u8 = 2;
    static MENUBAR_THEME: AtomicU8 = AtomicU8::new(THEME_UNKNOWN);

    /// 菜单栏可能因壁纸染色而与系统外观不同，必须看 NSStatusBarWindow 的
    /// effectiveAppearance（VibrantDark / VibrantLight），不能只看主窗口主题。
    pub(super) fn refresh_sync() {
        let theme = match query_menubar_is_dark() {
            Some(true) => THEME_DARK,
            Some(false) => THEME_LIGHT,
            None => THEME_UNKNOWN,
        };
        MENUBAR_THEME.store(theme, Ordering::Relaxed);
    }

    pub(super) fn refresh_async<R: Runtime>(app: &AppHandle<R>) {
        if let Err(err) = app.run_on_main_thread(refresh_sync) {
            tracing::debug!(error = %err, "提交 macOS 菜单栏主题刷新失败");
        }
    }

    pub(super) fn dark_menubar() -> Option<bool> {
        match MENUBAR_THEME.load(Ordering::Relaxed) {
            THEME_DARK => Some(true),
            THEME_LIGHT => Some(false),
            _ => None,
        }
    }

    /// 只在主线程调用。NSStatusBarWindow 是菜单栏所在的系统窗口，
    /// 隐藏的旧窗口也返回同一配色，因此取第一个匹配项即可。
    fn query_menubar_is_dark() -> Option<bool> {
        unsafe {
            let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
            if app.is_null() {
                return None;
            }
            let windows: *mut AnyObject = msg_send![app, windows];
            if windows.is_null() {
                return None;
            }
            let count: usize = msg_send![windows, count];
            for index in 0..count {
                let window: *mut AnyObject = msg_send![windows, objectAtIndex: index];
                if window.is_null() {
                    continue;
                }
                let class_name: *mut AnyObject = msg_send![window, className];
                if nsstring_to_string(class_name).as_deref() != Some("NSStatusBarWindow") {
                    continue;
                }
                let appearance: *mut AnyObject = msg_send![window, effectiveAppearance];
                let appearance_name: *mut AnyObject = msg_send![appearance, name];
                if let Some(name) = nsstring_to_string(appearance_name) {
                    return Some(name.contains("Dark"));
                }
            }
        }
        None
    }

    fn nsstring_to_string(value: *mut AnyObject) -> Option<String> {
        if value.is_null() {
            return None;
        }
        unsafe {
            let utf8: *const c_char = msg_send![value, UTF8String];
            if utf8.is_null() {
                return None;
            }
            Some(CStr::from_ptr(utf8).to_string_lossy().into_owned())
        }
    }

    pub(super) fn image(
        status: TrayStatus,
        dark_menubar: Option<bool>,
    ) -> tauri::Result<Image<'static>> {
        // 彩色版保留录制朱红、监控翡翠绿、暂停琥珀黄与异常感叹号，按菜单栏明暗选浅墨/曜石黑主笔触；
        // 主题未知时用 Template 图，让系统按菜单栏颜色自动反色。
        let bytes: &[u8] = match (status, dark_menubar) {
            (TrayStatus::Idle, Some(true)) => {
                include_bytes!("../../assets/icons/macos/tray/color/dark/tray-idle@2x.png")
            }
            (TrayStatus::Idle, Some(false)) => {
                include_bytes!("../../assets/icons/macos/tray/color/light/tray-idle@2x.png")
            }
            (TrayStatus::Monitoring, Some(true)) => {
                include_bytes!("../../assets/icons/macos/tray/color/dark/tray-monitoring@2x.png")
            }
            (TrayStatus::Monitoring, Some(false)) => {
                include_bytes!("../../assets/icons/macos/tray/color/light/tray-monitoring@2x.png")
            }
            (TrayStatus::Recording, Some(true)) => {
                include_bytes!("../../assets/icons/macos/tray/color/dark/tray-recording@2x.png")
            }
            (TrayStatus::Recording, Some(false)) => {
                include_bytes!("../../assets/icons/macos/tray/color/light/tray-recording@2x.png")
            }
            (TrayStatus::Paused, Some(true)) => {
                include_bytes!("../../assets/icons/macos/tray/color/dark/tray-paused@2x.png")
            }
            (TrayStatus::Paused, Some(false)) => {
                include_bytes!("../../assets/icons/macos/tray/color/light/tray-paused@2x.png")
            }
            (TrayStatus::Error, Some(true)) => {
                include_bytes!("../../assets/icons/macos/tray/color/dark/tray-error@2x.png")
            }
            (TrayStatus::Error, Some(false)) => {
                include_bytes!("../../assets/icons/macos/tray/color/light/tray-error@2x.png")
            }
            (TrayStatus::Idle, None) => {
                include_bytes!("../../assets/icons/macos/tray/template/tray-idleTemplate@2x.png")
            }
            (TrayStatus::Monitoring, None) => include_bytes!(
                "../../assets/icons/macos/tray/template/tray-monitoringTemplate@2x.png"
            ),
            (TrayStatus::Recording, None) => include_bytes!(
                "../../assets/icons/macos/tray/template/tray-recordingTemplate@2x.png"
            ),
            (TrayStatus::Paused, None) => {
                include_bytes!("../../assets/icons/macos/tray/template/tray-pausedTemplate@2x.png")
            }
            (TrayStatus::Error, None) => {
                include_bytes!("../../assets/icons/macos/tray/template/tray-errorTemplate@2x.png")
            }
        };
        Image::from_bytes(bytes)
    }

    #[cfg(test)]
    #[test]
    fn decodes_all_status_variants() {
        for status in [
            TrayStatus::Idle,
            TrayStatus::Monitoring,
            TrayStatus::Recording,
            TrayStatus::Paused,
            TrayStatus::Error,
        ] {
            for dark_menubar in [None, Some(false), Some(true)] {
                let icon = image(status, dark_menubar).unwrap();
                assert_eq!((icon.width(), icon.height()), (44, 44));
            }
        }
    }
}

#[cfg(windows)]
mod windows {
    use std::io::{Cursor, Error, ErrorKind};
    use std::ptr::{null, null_mut};
    use windows_sys::core::w;
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
    use windows_sys::Win32::UI::HiDpi::{GetDpiForSystem, GetDpiForWindow, GetSystemMetricsForDpi};
    use windows_sys::Win32::UI::WindowsAndMessaging::{FindWindowW, SM_CXSMICON};

    use super::{Image, TrayAppearance, TrayStatus};

    pub(super) fn light_taskbar() -> bool {
        let mut value = 0u32;
        let mut size = std::mem::size_of_val(&value) as u32;
        // Windows 的系统配色和应用配色可以独立设置。
        let result = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
                w!("SystemUsesLightTheme"),
                RRF_RT_REG_DWORD,
                null_mut(),
                (&mut value as *mut u32).cast(),
                &mut size,
            )
        };
        result == ERROR_SUCCESS && value != 0
    }

    pub(super) fn small_icon_size() -> u32 {
        // 通知区域随主任务栏所在的屏幕缩放，窗口可以放在另一块屏幕。
        unsafe {
            let taskbar = FindWindowW(w!("Shell_TrayWnd"), null());
            let dpi = GetDpiForWindow(taskbar);
            let dpi = if dpi == 0 { GetDpiForSystem() } else { dpi };
            let size = GetSystemMetricsForDpi(SM_CXSMICON, dpi);
            if size > 0 {
                size as u32
            } else {
                16
            }
        }
    }

    pub(super) fn image(appearance: TrayAppearance) -> tauri::Result<Image<'static>> {
        let bytes: &[u8] = match (appearance.status, appearance.light_taskbar) {
            (TrayStatus::Idle, false) => {
                include_bytes!("../../assets/icons/windows/tray/ico/dark/tray-idle.ico")
            }
            (TrayStatus::Idle, true) => {
                include_bytes!("../../assets/icons/windows/tray/ico/light/tray-idle.ico")
            }
            (TrayStatus::Monitoring, false) => {
                include_bytes!("../../assets/icons/windows/tray/ico/dark/tray-monitoring.ico")
            }
            (TrayStatus::Monitoring, true) => {
                include_bytes!("../../assets/icons/windows/tray/ico/light/tray-monitoring.ico")
            }
            (TrayStatus::Recording, false) => {
                include_bytes!("../../assets/icons/windows/tray/ico/dark/tray-recording.ico")
            }
            (TrayStatus::Recording, true) => {
                include_bytes!("../../assets/icons/windows/tray/ico/light/tray-recording.ico")
            }
            (TrayStatus::Paused, false) => {
                include_bytes!("../../assets/icons/windows/tray/ico/dark/tray-paused.ico")
            }
            (TrayStatus::Paused, true) => {
                include_bytes!("../../assets/icons/windows/tray/ico/light/tray-paused.ico")
            }
            (TrayStatus::Error, false) => {
                include_bytes!("../../assets/icons/windows/tray/ico/dark/tray-error.ico")
            }
            (TrayStatus::Error, true) => {
                include_bytes!("../../assets/icons/windows/tray/ico/light/tray-error.ico")
            }
        };
        let icon = ico::IconDir::read(Cursor::new(bytes))?;
        let size = appearance.icon_size;
        // 先找足够大的最小切图，超出最大档时才放大。
        let frame = icon
            .entries()
            .iter()
            .min_by_key(|entry| (entry.width() < size, entry.width().abs_diff(size)))
            .ok_or_else(|| Error::new(ErrorKind::InvalidData, "托盘 ICO 缺少切图"))?
            .decode()?;
        let (width, height) = (frame.width(), frame.height());
        Ok(Image::new_owned(frame.into_rgba_data(), width, height))
    }

    #[cfg(test)]
    #[test]
    fn decodes_each_variant_at_taskbar_dpi() {
        let states = [
            TrayStatus::Idle,
            TrayStatus::Monitoring,
            TrayStatus::Recording,
            TrayStatus::Paused,
            TrayStatus::Error,
        ];
        let sizes = [
            (16, 16),
            (20, 20),
            (24, 24),
            (32, 32),
            (40, 48),
            (48, 48),
            (64, 48),
        ];
        for status in states {
            for light_taskbar in [false, true] {
                for (icon_size, expected) in sizes {
                    let icon = image(TrayAppearance {
                        status,
                        light_taskbar,
                        icon_size,
                    })
                    .unwrap();
                    assert_eq!((icon.width(), icon.height()), (expected, expected));
                }
            }
        }
    }
}
