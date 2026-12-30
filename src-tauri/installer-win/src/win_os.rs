//! Windows-specific OS integration (DWM styling, WebView2 check, folder picker,
//! shortcuts, Uninstall registry).

use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use windows_sys::core::GUID;
use windows_sys::Win32::Foundation::{
    GetLastError, ERROR_ALREADY_EXISTS, HWND, INVALID_HANDLE_VALUE, RPC_E_CHANGED_MODE,
};
use windows_sys::Win32::Globalization::GetUserDefaultUILanguage;
use windows_sys::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMSBT_MAINWINDOW, DWMWA_SYSTEMBACKDROP_TYPE,
    DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
};
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyTransactedW, RegDeleteTreeW, RegOpenKeyExW, RegQueryValueExW,
    RegSetValueExW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WRITE, REG_DWORD,
    REG_SZ,
};
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    MessageBoxW, IDYES, MB_ICONINFORMATION, MB_YESNO, SW_SHOWNORMAL,
};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const UNINSTALL_REG_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\omnirec";
const WEBVIEW2_DOWNLOAD_URL: &str = "https://go.microsoft.com/fwlink/p/?LinkId=2124703";

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn system32_exe(rel: &str) -> PathBuf {
    std::env::var_os("SystemRoot")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
        .join("System32")
        .join(rel)
}

fn powershell_exe() -> PathBuf {
    system32_exe(r"WindowsPowerShell\v1.0\powershell.exe")
}

fn tasklist_exe() -> PathBuf {
    system32_exe("tasklist.exe")
}

/// Apply Windows 11 rounded corners, Mica backdrop hint, and light/dark frame preference.
/// Safely ignored on Windows 10 where newer DWM attributes return an error HRESULT.
pub fn apply_window_material(hwnd: isize, dark: bool) {
    let hwnd = hwnd as HWND;
    let round: i32 = DWMWCP_ROUND;
    let dark_val: i32 = i32::from(dark);
    let backdrop: i32 = DWMSBT_MAINWINDOW;
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE as u32,
            (&raw const round).cast(),
            std::mem::size_of::<i32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE as u32,
            (&raw const dark_val).cast(),
            std::mem::size_of::<i32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_SYSTEMBACKDROP_TYPE as u32,
            (&raw const backdrop).cast(),
            std::mem::size_of::<i32>() as u32,
        );
    }
}

/// Read the localized VERSIONINFO resource without running the selected executable.
pub fn has_description(path: &Path, expected: &str) -> bool {
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW,
    };
    let name: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    unsafe {
        let len = GetFileVersionInfoSizeW(name.as_ptr(), std::ptr::null_mut());
        if len == 0 {
            return false;
        }
        let mut data = vec![0u32; (len as usize).div_ceil(4)];
        let ptr = data.as_mut_ptr().cast();
        if GetFileVersionInfoW(name.as_ptr(), 0, len, ptr) == 0 {
            return false;
        }
        let mut value = std::ptr::null_mut();
        let mut size = 0;
        if VerQueryValueW(
            ptr,
            to_wide(r"\VarFileInfo\Translation").as_ptr(),
            &mut value,
            &mut size,
        ) == 0
            || size < 4
        {
            return false;
        }
        let lang = value.cast::<u16>().read_unaligned();
        let code = value.cast::<u16>().add(1).read_unaligned();
        ["ProductName", "FileDescription"]
            .into_iter()
            .zip(["OmniRec", expected])
            .all(|(key, wanted)| {
                let key = to_wide(&format!(r"\StringFileInfo\{lang:04x}{code:04x}\{key}"));
                VerQueryValueW(ptr, key.as_ptr(), &mut value, &mut size) != 0
                    && size > 0
                    && String::from_utf16_lossy(std::slice::from_raw_parts(
                        value.cast(),
                        size as usize,
                    ))
                    .trim_end_matches('\0')
                        == wanted
            })
    }
}

pub fn show_package_error(message: &str) {
    let localized = crate::i18n::localize_error(message, is_system_zh());
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            to_wide(&localized).as_ptr(),
            to_wide("OmniRec Setup").as_ptr(),
            windows_sys::Win32::UI::WindowsAndMessaging::MB_ICONERROR,
        );
    }
}

pub fn is_system_zh() -> bool {
    let lang_id = unsafe { GetUserDefaultUILanguage() };
    (lang_id & 0x03ff) == 0x04
}

pub fn is_system_dark() -> bool {
    read_reg_dword(
        HKEY_CURRENT_USER,
        r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize",
        "AppsUseLightTheme",
    )
    .is_some_and(|v| v == 0)
}

pub fn is_webview2_installed() -> bool {
    const KEYS: [&str; 2] = [
        r"SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}",
        r"SOFTWARE\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}",
    ];
    for root in [HKEY_LOCAL_MACHINE, HKEY_CURRENT_USER] {
        for subkey in KEYS {
            if let Some(pv) = read_reg_string(root, subkey, "pv") {
                if !pv.trim().is_empty() && pv != "0.0.0.0" {
                    return true;
                }
            }
        }
    }
    false
}

pub fn prompt_webview2_download(zh: bool) {
    let (title, body) = if zh {
        (
            "需要 Microsoft Edge WebView2",
            "OmniRec 与安装程序需要 Microsoft Edge WebView2 Runtime。\n\n是否现在打开官方下载页面安装？安装完成后请重新运行本安装器。",
        )
    } else {
        (
            "Microsoft Edge WebView2 Required",
            "OmniRec and its installer require Microsoft Edge WebView2 Runtime.\n\nOpen Microsoft's official download page now? Re-run this installer after installing WebView2.",
        )
    };
    let title_w = to_wide(title);
    let body_w = to_wide(body);
    let choice = unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            body_w.as_ptr(),
            title_w.as_ptr(),
            MB_YESNO | MB_ICONINFORMATION,
        )
    };
    if choice == IDYES {
        let open_w = to_wide("open");
        let url_w = to_wide(WEBVIEW2_DOWNLOAD_URL);
        unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                open_w.as_ptr(),
                url_w.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            );
        }
    }
}

pub fn is_app_running() -> Result<bool, String> {
    let output = Command::new(tasklist_exe())
        .args(["/FI", "IMAGENAME eq omnirec.exe", "/NH"])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .output();
    match output {
        Ok(out) => {
            crate::win_logic::parse_tasklist_output(out.status.success(), &out.stdout, &out.stderr)
        }
        Err(error) => Err(format!(
            "无法确认 OmniRec 是否正在运行，请先关闭应用后重试：{error}"
        )),
    }
}

// ---------------------------------------------------------------------------
// Native COM helpers (no extra crates: raw vtables + ole32/shell32 imports)
// ---------------------------------------------------------------------------

#[link(name = "ole32")]
unsafe extern "system" {
    fn CoInitializeEx(pv_reserved: *const c_void, dw_co_init: u32) -> i32;
    fn CoUninitialize();
    fn CoCreateInstance(
        rclsid: *const GUID,
        punk_outer: *mut c_void,
        dw_cls_context: u32,
        riid: *const GUID,
        ppv: *mut *mut c_void,
    ) -> i32;
    fn CoTaskMemFree(pv: *const c_void);
}

#[link(name = "shell32")]
unsafe extern "system" {
    fn SHCreateItemFromParsingName(
        psz_path: *const u16,
        pbc: *mut c_void,
        riid: *const GUID,
        ppv: *mut *mut c_void,
    ) -> i32;
}

const CLSID_FILE_OPEN_DIALOG: GUID = GUID::from_u128(0xdc1c5a9c_e88a_4dde_a5a1_60f82a20aef7);
const IID_IFILE_OPEN_DIALOG: GUID = GUID::from_u128(0xd57c7288_d4ad_4768_be02_9d969532d960);
const IID_ISHELL_ITEM: GUID = GUID::from_u128(0x43826d1e_e718_42ee_bc55_a1e261c37bfe);
const CLSID_SHELL_LINK: GUID = GUID::from_u128(0x00021401_0000_0000_c000_000000000046);
const IID_ISHELL_LINK_W: GUID = GUID::from_u128(0x000214f9_0000_0000_c000_000000000046);
const IID_IPERSIST_FILE: GUID = GUID::from_u128(0x0000010b_0000_0000_c000_000000000046);
const FOLDERID_DESKTOP: GUID = GUID::from_u128(0xb4bfcc3a_db2c_424c_b029_7fe99a87c641);
const FOLDERID_PROGRAMS: GUID = GUID::from_u128(0xa77f5d77_2e2b_44c3_a6a2_aba601054a51);

const CLSCTX_INPROC_SERVER: u32 = 1;
const COINIT_APARTMENTTHREADED: u32 = 0x2;
const COINIT_DISABLE_OLE1DDE: u32 = 0x4;
const E_FAIL: i32 = 0x8000_4005u32 as i32;
const FOS_PICKFOLDERS: u32 = 0x20;
const FOS_FORCEFILESYSTEM: u32 = 0x40;
const FOS_PATHMUSTEXIST: u32 = 0x800;
const SIGDN_FILESYSPATH: i32 = 0x8005_8000u32 as i32;
const STGM_READ: u32 = 0;
const SLGP_RAWPATH: u32 = 4;

#[repr(C)]
#[allow(dead_code)]
struct IUnknownVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
}

#[repr(C)]
#[allow(dead_code)]
struct IFileOpenDialogVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    // IModalWindow
    show: unsafe extern "system" fn(*mut c_void, HWND) -> i32,
    // IFileDialog
    set_file_types: usize,
    set_file_type_index: usize,
    get_file_type_index: usize,
    advise: usize,
    unadvise: usize,
    set_options: unsafe extern "system" fn(*mut c_void, u32) -> i32,
    get_options: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32,
    set_default_folder: usize,
    set_folder: unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32,
    get_folder: usize,
    get_current_selection: usize,
    set_file_name: usize,
    get_file_name: usize,
    set_title: unsafe extern "system" fn(*mut c_void, *const u16) -> i32,
    set_ok_button_label: usize,
    set_file_name_label: usize,
    get_result: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32,
    add_place: usize,
    set_default_extension: usize,
    close: usize,
    set_client_guid: usize,
    clear_client_data: usize,
    set_filter: usize,
    // IFileOpenDialog
    get_results: usize,
    get_selected_items: usize,
}

#[repr(C)]
#[allow(dead_code)]
struct IShellItemVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    bind_to_handler: usize,
    get_parent: usize,
    get_display_name: unsafe extern "system" fn(*mut c_void, i32, *mut *mut u16) -> i32,
    get_attributes: usize,
    compare: usize,
}

#[repr(C)]
#[allow(dead_code)]
struct IShellLinkWVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    get_path: unsafe extern "system" fn(*mut c_void, *mut u16, i32, *mut c_void, u32) -> i32,
    get_id_list: usize,
    set_id_list: usize,
    get_description: usize,
    set_description: unsafe extern "system" fn(*mut c_void, *const u16) -> i32,
    get_working_directory: usize,
    set_working_directory: unsafe extern "system" fn(*mut c_void, *const u16) -> i32,
    get_arguments: usize,
    set_arguments: usize,
    get_hotkey: usize,
    set_hotkey: usize,
    get_show_cmd: usize,
    set_show_cmd: usize,
    get_icon_location: usize,
    set_icon_location: unsafe extern "system" fn(*mut c_void, *const u16, i32) -> i32,
    set_relative_path: usize,
    resolve: usize,
    set_path: unsafe extern "system" fn(*mut c_void, *const u16) -> i32,
}

#[repr(C)]
#[allow(dead_code)]
struct IPersistFileVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    get_class_id: usize,
    is_dirty: usize,
    load: unsafe extern "system" fn(*mut c_void, *const u16, u32) -> i32,
    save: unsafe extern "system" fn(*mut c_void, *const u16, i32) -> i32,
    save_completed: usize,
    get_cur_file: usize,
}

struct ComPtr(*mut c_void);

impl Drop for ComPtr {
    fn drop(&mut self) {
        if self.0.is_null() {
            return;
        }
        unsafe {
            let vtbl = *(self.0 as *const *const IUnknownVtbl);
            ((*vtbl).release)(self.0);
        }
    }
}

struct ComInit(bool);

impl Drop for ComInit {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

fn init_com() -> Result<ComInit, i32> {
    let hr = unsafe {
        CoInitializeEx(
            std::ptr::null(),
            COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE,
        )
    };
    if hr >= 0 {
        Ok(ComInit(true))
    } else if hr == RPC_E_CHANGED_MODE {
        // COM already initialized on this thread with another apartment model;
        // keep using it but do not call CoUninitialize for this failed call.
        Ok(ComInit(false))
    } else {
        Err(hr)
    }
}

fn create_com_instance(clsid: &GUID, iid: &GUID) -> Result<ComPtr, i32> {
    let mut raw: *mut c_void = std::ptr::null_mut();
    let hr = unsafe {
        CoCreateInstance(
            clsid,
            std::ptr::null_mut(),
            CLSCTX_INPROC_SERVER,
            iid,
            &mut raw,
        )
    };
    if hr < 0 {
        return Err(hr);
    }
    if raw.is_null() {
        return Err(E_FAIL);
    }
    Ok(ComPtr(raw))
}

fn query_interface(ptr: *mut c_void, iid: &GUID) -> Result<ComPtr, i32> {
    let mut raw: *mut c_void = std::ptr::null_mut();
    let hr = unsafe {
        let vtbl = *(ptr as *const *const IUnknownVtbl);
        ((*vtbl).query_interface)(ptr, iid, &mut raw)
    };
    if hr < 0 {
        return Err(hr);
    }
    if raw.is_null() {
        return Err(E_FAIL);
    }
    Ok(ComPtr(raw))
}

fn path_to_wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain(Some(0)).collect()
}

/// Read and free a NUL-terminated string allocated by COM (`CoTaskMemAlloc`).
fn take_com_wide_string(raw: *mut u16) -> String {
    if raw.is_null() {
        return String::new();
    }
    unsafe {
        let mut len = 0usize;
        while *raw.add(len) != 0 {
            len += 1;
        }
        let text = String::from_utf16_lossy(std::slice::from_raw_parts(raw, len));
        CoTaskMemFree(raw as *const c_void);
        text
    }
}

fn nearest_existing_dir(initial: &Path) -> Option<PathBuf> {
    initial
        .ancestors()
        .find(|ancestor| !ancestor.as_os_str().is_empty() && ancestor.is_dir())
        .map(Path::to_path_buf)
}

/// Show the native `IFileOpenDialog` folder picker owned by `owner_hwnd`.
/// Must be called on the owning UI thread: `Show(hwnd)` runs the standard Win32
/// modal message loop, keeping the dialog above the installer window.
pub fn pick_folder(owner_hwnd: isize, initial: &Path, zh: bool) -> Option<PathBuf> {
    let description = if zh {
        "选择 OmniRec 安装目录"
    } else {
        "Choose OmniRec install folder"
    };
    let _com = init_com().ok()?;
    let dialog = create_com_instance(&CLSID_FILE_OPEN_DIALOG, &IID_IFILE_OPEN_DIALOG).ok()?;
    unsafe {
        let dialog_vtbl = *(dialog.0 as *const *const IFileOpenDialogVtbl);
        let dialog_vtbl = &*dialog_vtbl;

        let mut options = 0u32;
        let _ = (dialog_vtbl.get_options)(dialog.0, &mut options);
        options |= FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST;
        let _ = (dialog_vtbl.set_options)(dialog.0, options);
        let title = to_wide(description);
        let _ = (dialog_vtbl.set_title)(dialog.0, title.as_ptr());

        if let Some(initial_dir) = nearest_existing_dir(initial) {
            let wide = path_to_wide(&initial_dir);
            let mut folder: *mut c_void = std::ptr::null_mut();
            let hr = SHCreateItemFromParsingName(
                wide.as_ptr(),
                std::ptr::null_mut(),
                &IID_ISHELL_ITEM,
                &mut folder,
            );
            if hr >= 0 && !folder.is_null() {
                let folder = ComPtr(folder);
                let _ = (dialog_vtbl.set_folder)(dialog.0, folder.0);
            }
        }

        let show_hr = (dialog_vtbl.show)(dialog.0, owner_hwnd as HWND);
        if show_hr < 0 {
            return None;
        }
        let mut result: *mut c_void = std::ptr::null_mut();
        if (dialog_vtbl.get_result)(dialog.0, &mut result) < 0 || result.is_null() {
            return None;
        }
        let result = ComPtr(result);
        let item_vtbl = *(result.0 as *const *const IShellItemVtbl);
        let item_vtbl = &*item_vtbl;
        let mut display_name: *mut u16 = std::ptr::null_mut();
        let hr = (item_vtbl.get_display_name)(result.0, SIGDN_FILESYSPATH, &mut display_name);
        if hr < 0 || display_name.is_null() {
            return None;
        }
        let raw_name = take_com_wide_string(display_name);
        let cleaned = crate::install::sanitize_dir_input(&raw_name);
        if cleaned.is_empty() {
            None
        } else {
            Some(PathBuf::from(cleaned))
        }
    }
}

pub fn operation_lock() -> Result<OwnedHandle, String> {
    let name = to_wide(r"Local\OMNIREC-Install-Uninstall");
    unsafe {
        let raw =
            windows_sys::Win32::System::Threading::CreateMutexW(std::ptr::null(), 0, name.as_ptr());
        let error = GetLastError();
        if raw.is_null() {
            return Err(format!("无法锁定安装状态：{error}"));
        }
        let handle = OwnedHandle::from_raw_handle(raw);
        if error == ERROR_ALREADY_EXISTS {
            return Err("另一个安装或卸载操作正在进行".into());
        }
        Ok(handle)
    }
}

// Resolve shortcut locations identically during installation and removal, including redirected
// desktops and APPDATA overrides used by isolated upgrade smoke tests.
fn known_folder_path(id: &GUID) -> Option<PathBuf> {
    let mut raw: *mut u16 = std::ptr::null_mut();
    let hr = unsafe {
        windows_sys::Win32::UI::Shell::SHGetKnownFolderPath(id, 0, std::ptr::null_mut(), &mut raw)
    };
    if hr < 0 || raw.is_null() {
        return None;
    }
    let text = take_com_wide_string(raw);
    if text.is_empty() {
        None
    } else {
        Some(PathBuf::from(text))
    }
}

fn shortcut_paths(desktop: bool) -> Vec<PathBuf> {
    let appdata = std::env::var_os("APPDATA");
    let programs_fallback = if appdata.as_deref().is_none_or(|value| value.is_empty()) {
        known_folder_path(&FOLDERID_PROGRAMS)
    } else {
        None
    };
    let desktop_dir = if desktop {
        known_folder_path(&FOLDERID_DESKTOP)
    } else {
        None
    };
    crate::win_logic::resolve_shortcut_paths(
        desktop,
        appdata.as_deref(),
        programs_fallback.as_deref(),
        desktop_dir.as_deref(),
    )
}

fn create_shell_link() -> Result<(ComPtr, ComPtr), String> {
    let link = create_com_instance(&CLSID_SHELL_LINK, &IID_ISHELL_LINK_W)
        .map_err(|hr| format!("创建快捷方式 COM 对象失败（HRESULT {hr:#x}）"))?;
    let persist = query_interface(link.0, &IID_IPERSIST_FILE)
        .map_err(|hr| format!("获取 IPersistFile 接口失败（HRESULT {hr:#x}）"))?;
    Ok((link, persist))
}

/// Create the staged `.lnk` with native Unicode COM `IShellLinkW` + `IPersistFile`
/// (no PowerShell/C# compilation, so it also works in Constrained Language Mode).
pub fn stage_shortcut(exe: &Path, desktop: bool, staging: &Path) -> Result<Vec<PathBuf>, String> {
    let _com = init_com().map_err(|hr| format!("初始化 COM 失败（HRESULT {hr:#x}）"))?;
    let (link, persist) = create_shell_link()?;
    let exe_wide = path_to_wide(exe);
    let working_wide = path_to_wide(exe.parent().unwrap_or_else(|| Path::new("")));
    let description = to_wide("OmniRec Live Recording Studio");
    let staged = staging.join("OmniRec.lnk");
    let staged_wide = path_to_wide(&staged);
    unsafe {
        let link_vtbl = *(link.0 as *const *const IShellLinkWVtbl);
        let link_vtbl = &*link_vtbl;
        let persist_vtbl = *(persist.0 as *const *const IPersistFileVtbl);
        let persist_vtbl = &*persist_vtbl;
        let hr = (link_vtbl.set_path)(link.0, exe_wide.as_ptr());
        if hr < 0 {
            return Err(format!("设置快捷方式目标失败（HRESULT {hr:#x}）"));
        }
        let hr = (link_vtbl.set_working_directory)(link.0, working_wide.as_ptr());
        if hr < 0 {
            return Err(format!("设置快捷方式工作目录失败（HRESULT {hr:#x}）"));
        }
        let hr = (link_vtbl.set_icon_location)(link.0, exe_wide.as_ptr(), 0);
        if hr < 0 {
            return Err(format!("设置快捷方式图标失败（HRESULT {hr:#x}）"));
        }
        let hr = (link_vtbl.set_description)(link.0, description.as_ptr());
        if hr < 0 {
            return Err(format!("设置快捷方式描述失败（HRESULT {hr:#x}）"));
        }
        let hr = (persist_vtbl.save)(persist.0, staged_wide.as_ptr(), 1);
        if hr < 0 {
            return Err(format!("保存快捷方式失败（HRESULT {hr:#x}）"));
        }
    }
    Ok(shortcut_paths(desktop))
}

fn read_shortcut_target(path: &Path) -> Option<String> {
    let (link, persist) = create_shell_link().ok()?;
    let path_wide = path_to_wide(path);
    unsafe {
        let persist_vtbl = *(persist.0 as *const *const IPersistFileVtbl);
        let persist_vtbl = &*persist_vtbl;
        if (persist_vtbl.load)(persist.0, path_wide.as_ptr(), STGM_READ) < 0 {
            return None;
        }
        let link_vtbl = *(link.0 as *const *const IShellLinkWVtbl);
        let link_vtbl = &*link_vtbl;
        let mut buffer = vec![0u16; 32768];
        let mut hr = (link_vtbl.get_path)(
            link.0,
            buffer.as_mut_ptr(),
            buffer.len() as i32,
            std::ptr::null_mut(),
            0,
        );
        if hr < 0 || buffer[0] == 0 {
            buffer.fill(0);
            hr = (link_vtbl.get_path)(
                link.0,
                buffer.as_mut_ptr(),
                buffer.len() as i32,
                std::ptr::null_mut(),
                SLGP_RAWPATH,
            );
        }
        if hr < 0 {
            return None;
        }
        let len = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
        if len == 0 {
            return None;
        }
        Some(String::from_utf16_lossy(&buffer[..len]))
    }
}

pub fn remove_shortcuts(exe: &Path) -> Result<(), String> {
    let _com = init_com().map_err(|hr| format!("初始化 COM 失败（HRESULT {hr:#x}）"))?;
    let expected = exe.to_string_lossy();
    for path in shortcut_paths(true) {
        if !path.is_file() {
            continue;
        }
        let Some(target) = read_shortcut_target(&path) else {
            continue;
        };
        if crate::win_logic::shortcut_target_matches(&target, &expected) {
            let _ = std::fs::remove_file(&path);
        }
    }
    Ok(())
}

pub fn write_uninstall_registry(
    install_dir: &Path,
    exe_path: &Path,
    uninstall_exe: &Path,
    version: &str,
    estimated_kb: u32,
) -> Result<(), String> {
    use windows_sys::Win32::Storage::FileSystem::{CommitTransaction, CreateTransaction};
    let raw = unsafe {
        CreateTransaction(
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            0,
            0,
            0,
            0,
            std::ptr::null(),
        )
    };
    if raw == INVALID_HANDLE_VALUE {
        return Err(std::io::Error::last_os_error().to_string());
    }
    // Closing an uncommitted transaction rolls back all of its registry changes.
    let transaction = unsafe { OwnedHandle::from_raw_handle(raw) };
    let subkey_w = to_wide(UNINSTALL_REG_SUBKEY);
    let mut hkey: HKEY = std::ptr::null_mut();
    let rc = unsafe {
        RegCreateKeyTransactedW(
            HKEY_CURRENT_USER,
            subkey_w.as_ptr(),
            0,
            std::ptr::null(),
            0,
            KEY_WRITE,
            std::ptr::null(),
            &raw mut hkey,
            std::ptr::null_mut(),
            transaction.as_raw_handle(),
            std::ptr::null(),
        )
    };
    if rc != 0 {
        return Err(format!("写入卸载注册表失败（错误码 {rc}）"));
    }

    let uninstall_cmd = format!("\"{}\" --uninstall", uninstall_exe.display());
    let quiet_cmd = format!("\"{}\" --uninstall --silent", uninstall_exe.display());
    let icon_val = format!("{},0", exe_path.display());

    let res = (|| -> Result<(), String> {
        set_reg_sz(hkey, "DisplayName", "OmniRec")?;
        set_reg_sz(hkey, "DisplayVersion", version)?;
        set_reg_sz(hkey, "Publisher", "OmniRec")?;
        set_reg_sz(hkey, "InstallLocation", &install_dir.display().to_string())?;
        set_reg_sz(hkey, "DisplayIcon", &icon_val)?;
        set_reg_sz(hkey, "UninstallString", &uninstall_cmd)?;
        set_reg_sz(hkey, "QuietUninstallString", &quiet_cmd)?;
        set_reg_dword(hkey, "NoModify", 1)?;
        set_reg_dword(hkey, "NoRepair", 1)?;
        set_reg_dword(hkey, "EstimatedSize", estimated_kb)?;
        Ok(())
    })();

    unsafe {
        RegCloseKey(hkey);
    }
    res?;
    if unsafe { CommitTransaction(transaction.as_raw_handle()) } == 0 {
        return Err(format!(
            "提交卸载登记失败：{}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

pub fn read_installed_dir() -> Option<PathBuf> {
    read_reg_string(HKEY_CURRENT_USER, UNINSTALL_REG_SUBKEY, "InstallLocation").and_then(|s| {
        let clean = crate::install::sanitize_dir_input(&s);
        let trimmed = clean.as_str();
        let path = trimmed
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .unwrap_or(trimmed);
        crate::install::validate_install_dir(path).ok()
    })
}

pub fn read_installed_version() -> Option<String> {
    read_reg_string(HKEY_CURRENT_USER, UNINSTALL_REG_SUBKEY, "DisplayVersion").and_then(|s| {
        let trimmed = crate::install::sanitize_dir_input(&s);
        (!trimmed.is_empty()).then_some(trimmed)
    })
}

pub fn delete_uninstall_registry() -> Result<(), String> {
    let subkey_w = to_wide(UNINSTALL_REG_SUBKEY);
    let rc = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, subkey_w.as_ptr()) };
    if rc == 0 {
        Ok(())
    } else {
        Err(format!("清除卸载登记失败：{rc}"))
    }
}

pub fn launch_app(exe_path: &Path) -> Result<(), String> {
    let mut cmd = Command::new(exe_path);
    if let Some(parent) = exe_path.parent() {
        cmd.current_dir(parent);
    }
    cmd.spawn()
        .map(|_| ())
        .map_err(|e| format!("无法启动 OmniRec：{e}"))
}

/// Remove the old uninstaller executable and remove `install_dir` ONLY if it is still
/// the same empty directory. The old uninstaller has already been atomically renamed to
/// a unique per-run path when possible, so a freshly reinstalled `uninstall.exe` at the
/// original path can never be deleted. Falls back to strict file identity verification
/// (length + SHA-256 + creation/modified timestamps) if the rename failed.
pub fn schedule_self_cleanup(
    plan: &crate::self_cleanup::SelfCleanupPlan,
    install_dir: &Path,
) -> Result<(), String> {
    use crate::self_cleanup::{self, SelfCleanupTarget};

    let self_exe = plan.delete_path();
    let mode = match &plan.target {
        SelfCleanupTarget::Renamed(_) => "renamed",
        SelfCleanupTarget::Verified { path, identity } => {
            // Re-check immediately before launching the delayed cleanup: if the original
            // path no longer points to the exact old uninstaller (for example a reinstall
            // just happened), skip cleanup entirely instead of risking deleting a new file.
            let current = self_cleanup::file_identity(path)?;
            if !self_cleanup::identity_matches(identity, &current) {
                return Ok(());
            }
            "identity"
        }
    };

    // Wait for the actual uninstaller (GUI users can keep its completion screen open).
    // An unregistered nonempty directory cannot be reused by the installer until cleanup finishes.
    let script = r#"
$parent = Get-Process -Id $env:OMNIREC_PARENT -ErrorAction SilentlyContinue
if ($parent) { $parent.WaitForExit() }
$target = $env:OMNIREC_SELF
$shouldDelete = $false
if ($env:OMNIREC_SELF_MODE -eq 'identity') {
    if (Test-Path -LiteralPath $target -PathType Leaf) {
        $item = Get-Item -LiteralPath $target -ErrorAction SilentlyContinue
        if ($item -and $item.Length -eq [int64]$env:OMNIREC_SELF_LEN) {
            $hash = $null
            try { $hash = (Get-FileHash -LiteralPath $target -Algorithm SHA256 -ErrorAction Stop).Hash } catch { $hash = $null }
            $created = $item.CreationTimeUtc.ToFileTimeUtc().ToString()
            $modified = $item.LastWriteTimeUtc.ToFileTimeUtc().ToString()
            if ($hash -and $hash.ToLowerInvariant() -eq $env:OMNIREC_SELF_SHA256 -and $created -eq $env:OMNIREC_SELF_CREATED -and $modified -eq $env:OMNIREC_SELF_MODIFIED) {
                $shouldDelete = $true
            }
        }
    }
} else {
    $shouldDelete = $true
}
if ($shouldDelete) {
    for ($i = 0; $i -lt 100; $i++) {
        if (-not [IO.File]::Exists($target)) { break }
        try { [IO.File]::Delete($target); break } catch { Start-Sleep -Milliseconds 100 }
    }
}
if ($env:OMNIREC_CLEAN_DIR_CREATED) {
    for ($i = 0; $i -lt 20; $i++) {
        try {
            if (-not [IO.Directory]::Exists($env:OMNIREC_CLEAN_DIR)) { break }
            $info = New-Object IO.DirectoryInfo($env:OMNIREC_CLEAN_DIR)
            if ($info.CreationTimeUtc.ToFileTimeUtc().ToString() -ne $env:OMNIREC_CLEAN_DIR_CREATED) { break }
            if ([IO.Directory]::GetFileSystemEntries($env:OMNIREC_CLEAN_DIR).Length -ne 0) { break }
            [IO.Directory]::Delete($env:OMNIREC_CLEAN_DIR, $false)
            break
        } catch [IO.DirectoryNotFoundException] {
            break
        } catch {
            Start-Sleep -Milliseconds 100
        }
    }
}
"#;
    let mut command = Command::new(powershell_exe());
    command
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .current_dir(std::env::temp_dir())
        .env("OMNIREC_PARENT", std::process::id().to_string())
        .env("OMNIREC_SELF", self_exe)
        .env("OMNIREC_SELF_MODE", mode)
        .env("OMNIREC_CLEAN_DIR", install_dir)
        .env(
            "OMNIREC_CLEAN_DIR_CREATED",
            plan.install_dir_created_ticks.as_deref().unwrap_or(""),
        );
    if let SelfCleanupTarget::Verified { identity, .. } = &plan.target {
        command
            .env("OMNIREC_SELF_LEN", identity.len.to_string())
            .env("OMNIREC_SELF_SHA256", &identity.sha256)
            .env(
                "OMNIREC_SELF_CREATED",
                identity.created_ticks.as_deref().unwrap_or(""),
            )
            .env(
                "OMNIREC_SELF_MODIFIED",
                identity.modified_ticks.as_deref().unwrap_or(""),
            );
    }
    command
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("无法启动卸载清理：{e}"))
}

fn set_reg_sz(hkey: HKEY, name: &str, value: &str) -> Result<(), String> {
    let name_w = to_wide(name);
    let val_w = to_wide(value);
    let byte_len = (val_w.len() * std::mem::size_of::<u16>()) as u32;
    let rc = unsafe {
        RegSetValueExW(
            hkey,
            name_w.as_ptr(),
            0,
            REG_SZ,
            val_w.as_ptr().cast(),
            byte_len,
        )
    };
    if rc != 0 {
        return Err(format!("写入注册表项 {name} 失败（错误码 {rc}）"));
    }
    Ok(())
}

fn set_reg_dword(hkey: HKEY, name: &str, value: u32) -> Result<(), String> {
    let name_w = to_wide(name);
    let bytes = value.to_le_bytes();
    let rc = unsafe {
        RegSetValueExW(
            hkey,
            name_w.as_ptr(),
            0,
            REG_DWORD,
            bytes.as_ptr(),
            bytes.len() as u32,
        )
    };
    if rc != 0 {
        return Err(format!("写入注册表项 {name} 失败（错误码 {rc}）"));
    }
    Ok(())
}

fn read_reg_dword(root: HKEY, subkey: &str, name: &str) -> Option<u32> {
    let subkey_w = to_wide(subkey);
    let mut hkey: HKEY = std::ptr::null_mut();
    let rc = unsafe { RegOpenKeyExW(root, subkey_w.as_ptr(), 0, KEY_READ, &raw mut hkey) };
    if rc != 0 {
        return None;
    }
    let name_w = to_wide(name);
    let mut value_type = 0u32;
    let mut data = [0u8; 4];
    let mut data_len = data.len() as u32;
    let qrc = unsafe {
        RegQueryValueExW(
            hkey,
            name_w.as_ptr(),
            std::ptr::null(),
            &raw mut value_type,
            data.as_mut_ptr(),
            &raw mut data_len,
        )
    };
    unsafe {
        RegCloseKey(hkey);
    }
    if qrc == 0 && value_type == REG_DWORD && data_len == 4 {
        Some(u32::from_le_bytes(data))
    } else {
        None
    }
}

fn read_reg_string(root: HKEY, subkey: &str, name: &str) -> Option<String> {
    let subkey_w = to_wide(subkey);
    let mut hkey: HKEY = std::ptr::null_mut();
    let rc = unsafe { RegOpenKeyExW(root, subkey_w.as_ptr(), 0, KEY_READ, &raw mut hkey) };
    if rc != 0 {
        return None;
    }
    let name_w = to_wide(name);
    let mut value_type = 0u32;
    let mut byte_len = 0u32;
    let q1 = unsafe {
        RegQueryValueExW(
            hkey,
            name_w.as_ptr(),
            std::ptr::null(),
            &raw mut value_type,
            std::ptr::null_mut(),
            &raw mut byte_len,
        )
    };
    if q1 != 0 || value_type != REG_SZ || byte_len < 2 {
        unsafe {
            RegCloseKey(hkey);
        }
        return None;
    }
    let mut buf = vec![0u16; (byte_len as usize).div_ceil(2)];
    let q2 = unsafe {
        RegQueryValueExW(
            hkey,
            name_w.as_ptr(),
            std::ptr::null(),
            &raw mut value_type,
            buf.as_mut_ptr().cast(),
            &raw mut byte_len,
        )
    };
    unsafe {
        RegCloseKey(hkey);
    }
    if q2 != 0 {
        return None;
    }
    let valid_u16s = (byte_len as usize) / 2;
    if valid_u16s < buf.len() {
        buf.truncate(valid_u16s);
    }
    if let Some(nul_pos) = buf.iter().position(|&c| c == 0) {
        buf.truncate(nul_pos);
    }
    Some(String::from_utf16_lossy(&buf))
}
