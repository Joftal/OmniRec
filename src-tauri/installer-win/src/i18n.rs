//! Installer/uninstaller error message localization.
//!
//! All user-visible error paths in the installer emit Chinese source messages.
//! The GUI translates them before showing them to the user, and non-GUI
//! message boxes (`show_package_error`) localize them based on the system UI
//! language. Keeping the mapping in one ordered function avoids substring
//! collisions (for example `无法确认` appearing in both the running-process
//! probe and the foreign `omnirec.exe` check).

/// Localize a backend error message according to the active UI language.
pub fn localize_error(message: &str, zh: bool) -> String {
    if zh {
        message.to_string()
    } else {
        localize_error_en(message)
    }
}

/// Translate Chinese installer error messages into English while preserving
/// dynamic details such as paths, system error strings and HRESULT/error codes.
///
/// More specific patterns are matched before shorter substrings.
pub fn localize_error_en(message: &str) -> String {
    exact_translation(message).unwrap_or_else(|| dynamic_translation(message))
}

fn exact_translation(message: &str) -> Option<String> {
    let translated = match message {
        "检测到旧便携档案，请保留整个 data 目录。退出旧版后，使用 OMNIREC_DATA_DIR 指向原档案并在独立目录安装" => "Keep the entire portable data folder. Close the old app, set OMNIREC_DATA_DIR to that folder and install separately.",
        "无法核对旧版本安装标记或数据路径，请保留原数据并检查安装目录" => "Could not verify this installation or its profile. Preserve your data and check the installation folder.",
        // install.rs: CLI / payload / path validation / directory policy
        "用法: --pack <stub.exe> <omnirec.exe> <version> <out-setup.exe>" => {
            "Usage: --pack <stub.exe> <omnirec.exe> <version> <out-setup.exe>"
        }
        "安装包缺少有效载荷或已损坏，请重新下载安装包。" => {
            "The installer is missing its payload or is corrupted. Please download the installer again."
        }
        "--dir 需要传入目标目录" => {
            "--dir requires a destination folder."
        }
        "安装路径不能为空" => "Install folder cannot be empty.",
        "请选择完整的绝对路径" => "Please choose a complete absolute path with a drive letter.",
        "请选择未包含特殊路径段的安装子目录" => {
            "Please choose an install subfolder without special path segments."
        }
        "不能直接安装到系统目录" => {
            "Cannot install directly into a Windows system directory. Please choose a subfolder."
        }
        "安装目录包含重解析点" => {
            "The install folder contains a disallowed reparse point (symlink or junction)."
        }
        "不能直接安装到磁盘根目录，请选择子文件夹" => {
            "Cannot install directly into a drive root. Please choose a subfolder."
        }
        "不能直接安装到系统目录，请在子目录中安装（例如 ...\\omnirec）" => {
            "Cannot install directly into a Windows system directory. Please install into a subfolder (for example, ...\\omnirec)."
        }
        "所选路径不是有效文件夹" => "The chosen path is not a valid folder.",
        // This is the foreign `omnirec.exe` check, NOT the running-process probe.
        "所选目录含有无法确认为 OmniRec 的同名程序" => {
            "The chosen folder contains an omnirec.exe that cannot be verified as OmniRec. Choose a dedicated folder."
        }
        "安装标记冲突，请选择新的专用目录" => {
            "Install marker conflict. Please choose a new dedicated folder."
        }
        "所选目录含有其他卸载程序" => {
            "The chosen folder contains another program's uninstaller."
        }
        "检测到 OmniRec 主程序与其他文件混放，请选择专用安装目录" => {
            "OmniRec executable is mixed with other files. Please choose a dedicated install folder."
        }
        "请使用已登记的安装目录升级，或先卸载原版本" => {
            "Please upgrade using the registered installation folder, or uninstall the previous version first."
        }

        // main.rs: packing / self-test / install / uninstall / self cleanup
        "无法定位卸载程序目录" => "Unable to locate the uninstaller folder.",
        "卸载目标与卸载程序所在目录不一致" => {
            "The uninstall target does not match the uninstaller's folder."
        }
        "目标路径缺少上级目录" => "The target path has no parent folder.",
        "检测到 OmniRec 正在运行，请先关闭应用后再安装或升级。" => {
            "OmniRec is currently running. Please close it before installing or upgrading."
        }
        "目录非空，请选择新的 OmniRec 专用子目录" => {
            "The folder is not empty. Please choose a new dedicated folder for OmniRec."
        }
        "当前程序不包含内嵌载荷，请下载正式安装包。" => {
            "This program does not contain an embedded payload. Please download the official installer."
        }
        "卸载目录与当前安装登记不符" => {
            "The uninstall folder does not match the current installation registration."
        }
        "检测到 OmniRec 正在运行，请先关闭应用后再卸载。" => {
            "OmniRec is currently running. Please close it before uninstalling."
        }
        "登记目录的主程序与产品不符，已保留目录内容" => {
            "The application in the registered folder does not match OmniRec. The folder contents were kept."
        }
        "没有可用的自删重命名目标" => {
            "No available destination for relocating the uninstaller for self-cleanup."
        }
        "GUI 安装界面仅支持 Windows 运行；非 Windows 环境请使用 --pack / --self-test / --silent。" => {
            "The GUI installer only runs on Windows. On non-Windows platforms use --pack / --self-test / --silent."
        }

        // win_os.rs / win_logic.rs: OS integration
        "另一个安装或卸载操作正在进行" => {
            "Another install or uninstall operation is already in progress."
        }
        "选择 OmniRec 安装目录" => "Choose OmniRec install folder",
        "需要 Microsoft Edge WebView2" => "Microsoft Edge WebView2 Required",
        "OmniRec 与安装程序需要 Microsoft Edge WebView2 Runtime。\n\n是否现在打开官方下载页面安装？安装完成后请重新运行本安装器。" => {
            "OmniRec and its installer require Microsoft Edge WebView2 Runtime.\n\nOpen Microsoft's official download page now? Re-run this installer after installing WebView2."
        }

        // cleanup.rs
        "删除 WebView2 缓存失败" => "Failed to delete the WebView2 cache.",
        "删除安装器临时目录失败" => "Failed to delete the installer temp folder.",

        // gui.rs already-localized UI fallbacks
        "找不到已安装的 omnirec.exe，无法启动。" => {
            "Cannot find the installed omnirec.exe to launch."
        }

        // payload.rs
        "安装包尾部元信息损坏" => "The installer trailer metadata is corrupted.",
        "安装包长度溢出" => "The installer length overflowed.",
        "安装包结构不完整" => "The installer structure is incomplete.",
        "当前程序不包含内嵌安装载荷" => {
            "This program does not contain an embedded installation payload."
        }
        "内嵌载荷 SHA-256 校验失败" => "The embedded payload failed SHA-256 verification.",
        "写入卸载程序不完整" => "Writing the uninstaller was incomplete.",

        // Generic OS permission wording (if surfaced directly by Rust).
        "拒绝访问" | "拒绝访问。" | "权限不足" => "Permission denied.",

        // win_logic.rs queue probes (older shared logic)
        "无法确认 OmniRec 是否正在运行，请先关闭应用后重试" => {
            "Unable to verify whether OmniRec is running. Please close it and try again."
        }
        _ => return None,
    };
    Some(translated.to_string())
}

fn dynamic_translation(message: &str) -> String {
    if let Some(rest) = message.strip_prefix("未知参数：") {
        return format!("Unknown argument: {rest}");
    }
    if let Some(code) = message
        .strip_prefix("安装路径包含非法控制字符（U+")
        .and_then(|s| s.strip_suffix("）"))
    {
        return format!("Install folder path contains an invalid control character (U+{code}).");
    }
    if let Some(rest) = message.strip_prefix("打包安装器失败：") {
        return format!("Failed to pack the installer: {rest}");
    }
    if let Some(rest) = message.strip_prefix("无法获取自身路径：") {
        return format!("Failed to determine the executable path: {rest}");
    }
    if let Some(rest) = message.strip_prefix("安装包自检失败：") {
        return format!("Installer self-test failed: {rest}");
    }
    if let Some(rest) = message.strip_prefix("目标不是文件：") {
        return format!("The target is not a file: {rest}");
    }
    if let Some((path, error)) = message
        .strip_prefix("备份 ")
        .and_then(|s| s.split_once(" 失败："))
    {
        return format!("Failed to back up {path}: {error}");
    }
    if let Some((path, error)) = message
        .strip_prefix("写入 ")
        .filter(|s| !s.starts_with("注册表项 "))
        .and_then(|s| s.split_once(" 失败："))
    {
        return format!("Failed to write {path}: {error}");
    }
    if let Some((path, rest)) = message
        .strip_prefix("恢复 ")
        .and_then(|s| s.split_once(" 失败："))
    {
        if let Some((error, backup)) = rest.split_once("，原文件备份在 ") {
            return format!(
                "Failed to restore {path}: {error}; the original file was backed up at {backup}"
            );
        }
    }
    if let Some(rest) = message.strip_prefix("无法获取安装程序路径：") {
        return format!("Failed to determine the installer path: {rest}");
    }
    if let Some(rest) = message.strip_prefix("读取安装包结构失败：") {
        return format!("Failed to read the installer structure: {rest}");
    }
    if let Some(rest) = message.strip_prefix("释放主程序失败：") {
        return format!("Failed to extract the application binary: {rest}");
    }
    if let Some(rest) = message.strip_prefix("写入卸载程序失败：") {
        return format!("Failed to write the uninstaller: {rest}");
    }
    if let Some(rest) = message.strip_prefix("删除主程序失败：") {
        return format!("Failed to delete the application binary: {rest}");
    }
    if let Some(rest) = message.strip_prefix("读取文件元数据失败：") {
        return format!("Failed to read file metadata: {rest}");
    }
    if let Some(rest) = message.strip_prefix("读取文件摘要失败：") {
        return format!("Failed to read the file digest: {rest}");
    }
    if let Some(rest) = message.strip_prefix("无法重命名旧卸载程序：") {
        return format!("Failed to rename the old uninstaller: {rest}");
    }
    if let Some(rest) = message.strip_prefix("无法确认 OmniRec 是否正在运行，请先关闭应用后重试：")
    {
        return format!(
            "Unable to verify whether OmniRec is running. Please close it and try again: {rest}"
        );
    }
    if let Some(rest) = message.strip_prefix("无法锁定安装状态：") {
        return format!("Failed to lock the installation state: {rest}");
    }
    if let Some(rest) = message
        .strip_prefix("创建快捷方式 COM 对象失败（")
        .and_then(|s| s.strip_suffix("）"))
    {
        return format!("Failed to create the shortcut COM object ({rest})");
    }
    if let Some(rest) = message
        .strip_prefix("获取 IPersistFile 接口失败（")
        .and_then(|s| s.strip_suffix("）"))
    {
        return format!("Failed to get the IPersistFile interface ({rest})");
    }
    if let Some(rest) = message
        .strip_prefix("初始化 COM 失败（")
        .and_then(|s| s.strip_suffix("）"))
    {
        return format!("Failed to initialize COM ({rest})");
    }
    if let Some(rest) = message
        .strip_prefix("设置快捷方式目标失败（")
        .and_then(|s| s.strip_suffix("）"))
    {
        return format!("Failed to set the shortcut target ({rest})");
    }
    if let Some(rest) = message
        .strip_prefix("设置快捷方式工作目录失败（")
        .and_then(|s| s.strip_suffix("）"))
    {
        return format!("Failed to set the shortcut working directory ({rest})");
    }
    if let Some(rest) = message
        .strip_prefix("设置快捷方式图标失败（")
        .and_then(|s| s.strip_suffix("）"))
    {
        return format!("Failed to set the shortcut icon ({rest})");
    }
    if let Some(rest) = message
        .strip_prefix("设置快捷方式描述失败（")
        .and_then(|s| s.strip_suffix("）"))
    {
        return format!("Failed to set the shortcut description ({rest})");
    }
    if let Some(rest) = message
        .strip_prefix("保存快捷方式失败（")
        .and_then(|s| s.strip_suffix("）"))
    {
        return format!("Failed to save the shortcut ({rest})");
    }
    if let Some(rest) = message
        .strip_prefix("写入卸载注册表失败（")
        .and_then(|s| s.strip_suffix("）"))
    {
        if let Some(code) = rest.strip_prefix("错误码 ") {
            return format!("Failed to write the uninstall registry entry (error code {code})");
        }
        return format!("Failed to write the uninstall registry entry ({rest})");
    }
    if let Some(rest) = message.strip_prefix("提交卸载登记失败：") {
        return format!("Failed to commit the uninstall registration: {rest}");
    }
    if let Some(rest) = message.strip_prefix("清除卸载登记失败：") {
        return format!("Failed to delete the uninstall registration: {rest}");
    }
    if let Some(rest) = message.strip_prefix("无法启动 OmniRec：") {
        return format!("Failed to launch OmniRec: {rest}");
    }
    if let Some(rest) = message.strip_prefix("启动 OmniRec 失败：") {
        return format!("Failed to launch OmniRec: {rest}");
    }
    if let Some(rest) = message.strip_prefix("无法启动卸载清理：") {
        return format!("Failed to start the uninstall cleanup: {rest}");
    }
    if let Some(rest) = message.strip_prefix("写入注册表项 ") {
        if let Some((name, detail)) = rest
            .split_once(" 失败（")
            .and_then(|(name, detail)| detail.strip_suffix("）").map(|detail| (name, detail)))
        {
            if let Some(code) = detail.strip_prefix("错误码 ") {
                return format!("Failed to write registry value {name} (error code {code})");
            }
            return format!("Failed to write registry value {name} ({detail})");
        }
    }
    if let Some(rest) = message.strip_prefix("无法核对录像位置：") {
        return format!("Failed to verify recording locations: {rest}");
    }
    if let Some(rest) = message.strip_prefix("清理运行文件失败：") {
        return format!("Failed to clean runtime files: {rest}");
    }
    if let Some(rest) = message.strip_prefix("清理账号设置失败：") {
        return format!("Failed to clean account settings: {rest}");
    }
    if let Some(rest) = message.strip_prefix("无法创建安装窗口：") {
        return format!("Failed to create the installer window: {rest}");
    }
    if let Some(rest) = message.strip_prefix("无法初始化 WebView2 界面：") {
        return format!("Failed to initialize the WebView2 UI: {rest}");
    }
    if let Some(rest) = message.strip_prefix("元数据解析失败：") {
        return format!("Failed to parse metadata: {rest}");
    }
    if let Some((expected, actual)) = message
        .strip_prefix("安装包完整性校验失败：预期 ")
        .and_then(|s| s.split_once("，实际 "))
    {
        return format!("Installer integrity check failed: expected {expected}, actual {actual}");
    }
    message.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_no_chinese(original: &str, translated: &str) {
        assert!(
            !translated.chars().any(|c| {
                matches!(
                    c,
                    '\u{3400}'..='\u{4dbf}'
                        | '\u{4e00}'..='\u{9fff}'
                        | '\u{f900}'..='\u{faff}'
                        | '\u{3000}'..='\u{303f}'
                        | '\u{ff00}'..='\u{ffef}'
                )
            }),
            "translation of {original:?} still contains CJK characters: {translated:?}"
        );
    }

    #[test]
    fn every_typical_chinese_error_path_translates_cleanly_to_english() {
        let messages = [
            "用法: --pack <stub.exe> <omnirec.exe> <version> <out-setup.exe>",
            "安装包缺少有效载荷或已损坏，请重新下载安装包。",
            "--dir 需要传入目标目录",
            "未知参数：--bogus",
            "安装路径不能为空",
            "安装路径包含非法控制字符（U+000A）",
            "请选择完整的绝对路径",
            "请选择未包含特殊路径段的安装子目录",
            "不能直接安装到系统目录",
            "安装目录包含重解析点",
            "不能直接安装到磁盘根目录，请选择子文件夹",
            "不能直接安装到系统目录，请在子目录中安装（例如 ...\\omnirec）",
            "所选路径不是有效文件夹",
            "所选目录含有无法确认为 OmniRec 的同名程序",
            "安装标记冲突，请选择新的专用目录",
            "所选目录含有其他卸载程序",
            "检测到 OmniRec 主程序与其他文件混放，请选择专用安装目录",
            "请使用已登记的安装目录升级，或先卸载原版本",
            "打包安装器失败：io error",
            "无法获取自身路径：io error",
            "安装包自检失败：io error",
            "无法定位卸载程序目录",
            "卸载目标与卸载程序所在目录不一致",
            "目标路径缺少上级目录",
            "目标不是文件：C:\\Apps\\omnirec.exe",
            "备份 C:\\Apps\\omnirec.exe 失败：access denied",
            "写入 C:\\Apps\\omnirec.exe 失败：access denied",
            "恢复 C:\\Apps\\omnirec.exe 失败：access denied，原文件备份在 C:\\Temp\\keep",
            "检测到 OmniRec 正在运行，请先关闭应用后再安装或升级。",
            "目录非空，请选择新的 OmniRec 专用子目录",
            "无法获取安装程序路径：io error",
            "读取安装包结构失败：io error",
            "当前程序不包含内嵌载荷，请下载正式安装包。",
            "释放主程序失败：io error",
            "写入卸载程序失败：io error",
            "卸载目录与当前安装登记不符",
            "检测到 OmniRec 正在运行，请先关闭应用后再卸载。",
            "登记目录的主程序与产品不符，已保留目录内容",
            "删除主程序失败：io error",
            "读取文件元数据失败：io error",
            "读取文件摘要失败：io error",
            "没有可用的自删重命名目标",
            "无法重命名旧卸载程序：C:\\a -> C:\\b: access denied",
            "GUI 安装界面仅支持 Windows 运行；非 Windows 环境请使用 --pack / --self-test / --silent。",
            "无法确认 OmniRec 是否正在运行，请先关闭应用后重试：io error",
            "无法锁定安装状态：5",
            "另一个安装或卸载操作正在进行",
            "创建快捷方式 COM 对象失败（HRESULT 0x80004005）",
            "获取 IPersistFile 接口失败（HRESULT 0x80004005）",
            "初始化 COM 失败（HRESULT 0x80004005）",
            "设置快捷方式目标失败（HRESULT 0x80004005）",
            "设置快捷方式工作目录失败（HRESULT 0x80004005）",
            "设置快捷方式图标失败（HRESULT 0x80004005）",
            "设置快捷方式描述失败（HRESULT 0x80004005）",
            "保存快捷方式失败（HRESULT 0x80004005）",
            "写入卸载注册表失败（错误码 5）",
            "提交卸载登记失败：access denied",
            "清除卸载登记失败：5",
            "无法启动 OmniRec：io error",
            "无法启动卸载清理：io error",
            "写入注册表项 DisplayName 失败（错误码 5）",
            "删除 WebView2 缓存失败",
            "删除安装器临时目录失败",
            "需要 Microsoft Edge WebView2",
            "OmniRec 与安装程序需要 Microsoft Edge WebView2 Runtime。\n\n是否现在打开官方下载页面安装？安装完成后请重新运行本安装器。",
            "选择 OmniRec 安装目录",
            "找不到已安装的 omnirec.exe，无法启动。",
            "启动 OmniRec 失败：io error",
            "无法核对录像位置：io error",
            "清理运行文件失败：io error",
            "清理账号设置失败：io error",
            "无法创建安装窗口：io error",
            "无法初始化 WebView2 界面：io error",
            "安装包尾部元信息损坏",
            "安装包长度溢出",
            "安装包结构不完整",
            "元数据解析失败：expected value",
            "安装包完整性校验失败：预期 100 (aaa)，实际 50 (bbb)",
            "当前程序不包含内嵌安装载荷",
            "内嵌载荷 SHA-256 校验失败",
            "写入卸载程序不完整",
        ];
        for original in messages {
            let translated = localize_error(original, false);
            assert_ne!(
                translated, original,
                "message was not translated: {original:?}"
            );
            assert_no_chinese(original, &translated);
            // Dynamic details are preserved.
            if original.contains("C:\\Apps\\omnirec.exe") {
                assert!(translated.contains("C:\\Apps\\omnirec.exe"));
            }
            if original.contains("0x80004005") {
                assert!(translated.contains("0x80004005"));
            }
            if original.contains("HRESULT") {
                assert!(translated.contains("HRESULT"));
            }
            if original.contains("错误码 5") || original.contains("失败：5") {
                assert!(translated.contains('5'));
            }
        }
    }

    #[test]
    fn foreign_same_name_exe_message_is_not_mistranslated_as_app_running() {
        let foreign = "所选目录含有无法确认为 OmniRec 的同名程序";
        let translated = localize_error_en(foreign);
        assert_eq!(
            translated,
            "The chosen folder contains an omnirec.exe that cannot be verified as OmniRec. Choose a dedicated folder."
        );
        assert!(!translated.to_ascii_lowercase().contains("running"));
        assert!(translated.contains("omnirec.exe"));
        assert!(translated.contains("verified"));

        // The actual running-process probe must still translate to the running copy.
        let running = "无法确认 OmniRec 是否正在运行，请先关闭应用后重试：access denied";
        let translated_running = localize_error_en(running);
        assert!(translated_running.to_ascii_lowercase().contains("running"));
        assert!(translated_running.contains("access denied"));
    }

    #[test]
    fn chinese_mode_keeps_original_message_and_english_passthrough_is_stable() {
        let original = "所选目录含有无法确认为 OmniRec 的同名程序";
        assert_eq!(localize_error(original, true), original);
        assert_eq!(
            localize_error_en("Already English message."),
            "Already English message."
        );
    }
}
