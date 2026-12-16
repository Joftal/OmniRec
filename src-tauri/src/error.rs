use std::path::PathBuf;

/// 统一错误类型：IPC 返回给前端时转成 `{ code, message }`，
/// 前端只按 code 分支，message 仅用于展示与日志。
#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("ffmpeg failed: {0}")]
    Ffmpeg(String),

    #[error("ffmpeg not found in PATH")]
    FfmpegMissing,

    #[error("path is not accessible: {0}")]
    Path(String),

    #[error("internal error: {0}")]
    Internal(String),

    /// 面向用户的拒绝原因（磁盘不足、冷却中等），message 直接展示，不加前缀。
    #[error("{0}")]
    User(String),

    #[error("database error: {0}")]
    Db(String),

    /// 平台侧错误：code 直接沿用 platform 层的错误码，前端按 code 分支。
    #[error("{message}")]
    Platform { code: &'static str, message: String },

    /// 成品已经发布到磁盘，但数据库登记失败。调用方必须保留补登记信息，
    /// 不能被退出/取消路径改写成“后处理已取消”。
    #[error("烧录成品已保存到 {path}，重试或重启可补登记：{message}")]
    Published { path: String, message: String },
}

impl AppError {
    pub fn code(&self) -> &'static str {
        match self {
            AppError::Io(_) => "io",
            AppError::Ffmpeg(_) => "ffmpeg_failed",
            AppError::FfmpegMissing => "ffmpeg_missing",
            AppError::Path(_) => "path_invalid",
            AppError::Internal(_) => "internal",
            AppError::User(_) => "user",
            AppError::Db(_) => "db",
            AppError::Platform { code, .. } => code,
            AppError::Published { .. } => "user",
        }
    }

    pub fn from_io(err: std::io::Error, path: impl Into<PathBuf>) -> Self {
        let path: PathBuf = path.into();
        AppError::Path(format!("{} ({})", path.display(), err))
    }

    /// 展示给用户/写进通知的文案。日志仍用 Display 的中文原文。
    pub fn localized_message(&self) -> String {
        self.localized_message_for(crate::i18n::is_english())
    }

    pub fn localized_message_for(&self, english: bool) -> String {
        let tr = |msg: &str| {
            if english {
                crate::i18n::translate_to_english(msg)
            } else {
                msg.to_string()
            }
        };
        match self {
            AppError::FfmpegMissing => if english {
                "ffmpeg was not found. Install it or set its path in Settings later."
            } else {
                "未找到 ffmpeg，请检查安装或稍后在设置中指定路径。"
            }
            .to_string(),
            AppError::Ffmpeg(message) => {
                let translated = tr(message);
                if english {
                    format!("FFmpeg failed: {translated}")
                } else {
                    translated
                }
            }
            AppError::Io(err) => {
                if english {
                    format!("File I/O error: {err}")
                } else {
                    format!("文件读写失败：{err}")
                }
            }
            AppError::Path(message) => {
                let translated = tr(message);
                if english {
                    format!("Path is not accessible: {translated}")
                } else {
                    format!("路径不可访问：{translated}")
                }
            }
            AppError::Db(message) => {
                let translated = tr(message);
                if english {
                    format!("Database error: {translated}")
                } else {
                    format!("数据库读写失败：{translated}")
                }
            }
            AppError::User(message) => tr(message),
            AppError::Platform { message, .. } => tr(message),
            AppError::Internal(message) => tr(message),
            AppError::Published { path, message } => {
                let translated = tr(message);
                if english {
                    format!(
                        "Burned video was saved to {path}. Retry or restart to register it: {translated}"
                    )
                } else {
                    format!("烧录成品已保存到 {path}，重试或重启可补登记：{translated}")
                }
            }
        }
    }
}

impl From<crate::platform::PlatformError> for AppError {
    fn from(err: crate::platform::PlatformError) -> Self {
        AppError::Platform {
            code: err.code(),
            message: err.to_string(),
        }
    }
}

impl serde::Serialize for AppError {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut st = serializer.serialize_struct("AppError", 2)?;
        st.serialize_field("code", self.code())?;
        st.serialize_field("message", &self.localized_message())?;
        st.end()
    }
}

#[cfg(test)]
mod tests {
    use super::AppError;

    #[test]
    fn localized_errors_hide_raw_english_prefixes_in_zh_cn() {
        assert_eq!(
            AppError::FfmpegMissing.localized_message_for(false),
            "未找到 ffmpeg，请检查安装或稍后在设置中指定路径。"
        );
        let ffmpeg_msg =
            AppError::Ffmpeg("启动 ffmpeg 失败：权限不足".into()).localized_message_for(false);
        assert!(!ffmpeg_msg.contains("ffmpeg failed:"));
        assert!(ffmpeg_msg.contains("启动 ffmpeg 失败"));

        let io_msg = AppError::Io(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "denied",
        ))
        .localized_message_for(false);
        assert!(io_msg.starts_with("文件读写失败："));
        assert!(!io_msg.contains("io error:"));

        let path_msg = AppError::Path("/tmp/test".into()).localized_message_for(false);
        assert!(path_msg.starts_with("路径不可访问："));

        let db_msg = AppError::Db("locked".into()).localized_message_for(false);
        assert!(db_msg.starts_with("数据库读写失败："));

        assert_eq!(
            AppError::FfmpegMissing.localized_message_for(true),
            "ffmpeg was not found. Install it or set its path in Settings later."
        );
        assert!(AppError::Ffmpeg("ffmpeg 执行失败".into())
            .localized_message_for(true)
            .starts_with("FFmpeg failed: "));
        assert_eq!(
            crate::i18n::translate_to_english("未找到 ffmpeg，请检查安装或稍后在设置中指定路径。"),
            "ffmpeg was not found. Install it or set its path in Settings later."
        );
    }

    #[test]
    fn localized_errors_have_no_raw_prefixes_in_either_language() {
        let io = || {
            AppError::Io(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "denied",
            ))
        };
        let variants: Vec<(&str, AppError)> = vec![
            (
                "ffmpeg",
                AppError::Ffmpeg("启动 ffmpeg 失败：权限不足".into()),
            ),
            ("io", io()),
            ("path", AppError::Path("/tmp/test (denied)".into())),
            ("internal", AppError::Internal("内部错误".into())),
            ("db", AppError::Db("locked".into())),
            ("user", AppError::User("房间已移除".into())),
            ("ffmpeg_missing", AppError::FfmpegMissing),
        ];
        let raw_prefixes = [
            "ffmpeg failed:",
            "io error:",
            "path is not accessible:",
            "internal error:",
            "database error:",
        ];
        for (name, error) in &variants {
            for english in [false, true] {
                let message = error.localized_message_for(english);
                assert!(!message.trim().is_empty(), "{name} ({english}) 不应为空");
                for prefix in raw_prefixes {
                    if english && name == &"ffmpeg" && prefix == "ffmpeg failed:" {
                        assert!(
                            !message.contains(prefix),
                            "{name} ({english}) 泄漏小写原始前缀: {message}"
                        );
                        continue;
                    }
                    assert!(
                        !message.contains(prefix),
                        "{name} ({english}) 泄漏原始前缀 {prefix}: {message}"
                    );
                }
                if !english {
                    assert!(
                        !message.contains("未找到 ffmpeg，请检查安装") || name == &"ffmpeg_missing",
                        "{name} 中文不应保留英文 Finder 文案"
                    );
                }
            }
        }
        let ffmpeg_zh =
            AppError::Ffmpeg("启动 ffmpeg 失败：权限不足".into()).localized_message_for(false);
        assert_eq!(ffmpeg_zh, "启动 ffmpeg 失败：权限不足");
        let ffmpeg_en =
            AppError::Ffmpeg("启动 ffmpeg 失败：权限不足".into()).localized_message_for(true);
        assert!(ffmpeg_en.starts_with("FFmpeg failed: "));
        assert!(ffmpeg_en.contains("Failed to start FFmpeg"));
    }
}
