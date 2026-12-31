mod account;
mod broker;
mod chat_archive;
mod clock;
mod commands;
mod credential;
mod cross_clip;
mod danmaku;
mod db;
mod disk;
mod douyin_auth;
mod douyin_ws;
mod douyu_auth;
mod emote_frames;
mod error;
mod ffmpeg;
mod filename;
mod fsutil;
mod huya_auth;
mod i18n;
mod instance;
mod jce;
mod jobs;
mod labels;
mod lifecycle;
mod local;
mod logging;
mod monitor;
mod orphan;
mod paths;
mod platform;
mod post;
mod postprocess;
mod power;
mod process;
mod proxy;
mod recorder;
mod replay_index;
mod retention;
mod scene;
mod secret;
mod segment;
mod session_cache;
mod settings;
mod soop_auth;
mod state;
mod stream;
mod task_center;
mod thumbs;
mod tray;
mod uninstall_mac;
mod update_bridge;
mod update_files;
#[cfg(windows)]
mod update_registry;
mod updater;
mod view;
mod window_state;

use state::AppState;
use std::sync::Arc;
use tauri::Manager;
use tauri_plugin_notification::NotificationExt;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    if updater::helper_mode() {
        return;
    }
    logging::init();
    // 通知可能在设置读出来之前发出：先按系统语言初始化，AppState::init 会覆盖为设置值。
    i18n::set_preference("system");
    tracing::info!(version = env!("CARGO_PKG_VERSION"), "OmniRec 进程启动");

    let app = tauri::Builder::default()
        .plugin(tauri_plugin_notification::init())
        .setup(|app| {
            let handle = app.handle().clone();
            crate::lifecycle::install_exit_handle(handle.clone());

            let paths = paths::resolve(&handle).unwrap_or_else(|err| {
                let context = i18n::text("无法解析 OmniRec 应用目录", "Cannot resolve OmniRec application folders");
                exit_startup(&handle, 1, &format!("{context}: {err}"));
            });

            // 单实例锁：两个进程同时录同一批房间会抢分片、抢缩略图缓存（A7）。
            // 锁跟着进程走，崩溃遗留的 lock 文件不会挡住下次启动。
            let lock = match crate::instance::acquire(&paths.data_dir) {
                Ok(lock) => lock,
                Err(err) if err.kind() != std::io::ErrorKind::WouldBlock => {
                    let message = if i18n::is_english() {
                        format!(
                            "Cannot access the OmniRec data folder {}: {err}. Check the folder type and write permissions.",
                            paths.data_dir.display()
                        )
                    } else {
                        format!(
                            "无法访问 OmniRec 数据目录 {}：{err}。请检查目录类型和写入权限。",
                            paths.data_dir.display()
                        )
                    };
                    exit_startup(&handle, 1, &message);
                }
                Err(err) => {
                    tracing::debug!(%err, "单实例锁已被占用");
                    exit_startup(
                        &handle,
                        0,
                        i18n::text(
                            "OmniRec 已在运行，本次启动已退出",
                            "OmniRec is already running. This launch has exited.",
                        ),
                    );
                }
            };
            app.manage(lock);
            if let Err(e) = updater::before_start(&paths.data_dir) {
                tracing::error!(error = %e, "Update handoff failed");
                exit_startup(&handle,1,i18n::text("无法确认更新或原档案完整性。请检查原数据目录、数据库及配套密钥，保留恢复点并重新运行安装程序。","Could not verify the update or original profile. Check the data folder, database and paired key. Keep recovery files and rerun setup."));
            }

            // 启动阶段只做轻量初始化：建目录 + 打开数据库 + 绑定回环端口 + 起监控循环。
            let state = match tauri::async_runtime::block_on(AppState::init(&handle, &paths)) {
                Ok(state) => state,
                Err(err) => {
                    let context = i18n::text("OmniRec 初始化失败", "OmniRec initialization failed");
                    exit_startup(&handle, 1, &format!("{context}: {err}"));
                }
            };
            let media_fallback = state.media_fallback.clone();
            let log_fallback = state.log_fallback.clone();
            app.manage(state);
            if updater::waiting_for_ui() {
                let watchdog=handle.clone();
                tauri::async_runtime::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_secs(70)).await;
                    if updater::waiting_for_ui() {
                        exit_startup(&watchdog,1,i18n::text("更新后未能确认界面和数据，已保留恢复点，请重新启动。","Update startup could not be confirmed. Recovery files were kept. Please restart."));
                    }
                });
            }
            #[cfg(target_os = "macos")]
            if let Err(err) = crate::lifecycle::install_macos_quit_handler() {
                tracing::error!(%err, "无法安装 macOS 退出请求保护");
            }
            // 媒体目录回落是「静默改了用户设置」，必须明确告诉用户（H2）。
            if let Some((configured, actual)) = media_fallback {
                if let Err(err) = handle
                    .notification()
                    .builder()
                    .title(i18n::text(
                        "OmniRec 媒体目录已切换",
                        "OmniRec media folder changed",
                    ))
                    .body(if i18n::is_english() {
                        format!(
                            "{configured} is unavailable. New recordings will use {actual} for this session."
                        )
                    } else {
                        format!(
                            "{configured} 当前不可用，本次启动的新录像改存到 {actual}"
                        )
                    })
                    .show()
                {
                    tracing::warn!(%err, "系统通知发送失败");
                }
            }
            // 日志目录与媒体目录不同：用户设置保留原值，只把实际写入目录降级。
            if let Some((configured, actual)) = log_fallback {
                if let Err(err) = handle
                    .notification()
                    .builder()
                    .title(i18n::text(
                        "OmniRec 日志目录已切换",
                        "OmniRec log folder changed",
                    ))
                    .body(if i18n::is_english() {
                        format!(
                            "{configured} is unavailable. Logs for this session are written to {actual}; the setting keeps the original path."
                        )
                    } else {
                        format!(
                            "{configured} 当前不可用，本次日志写入 {actual}；设置里仍保留原路径"
                        )
                    })
                    .show()
                {
                    tracing::warn!(%err, "系统通知发送失败");
                }
            }

            {
                let state = app.state::<AppState>();
                tracing::info!(
                    target: "omnirec_lib",
                    version = env!("CARGO_PKG_VERSION"),
                    data_dir = %paths.data_dir.display(),
                    cache_dir = %paths.cache_dir.display(),
                    media_root = %state.media_root.display(),
                    log_dir = %logging::status().dir,
                    "应用启动完成"
                );
            }

            // 运行中磁盘/权限变化也可能让日志目录失效：后台发现降级后补一条通知。
            let fallback_handle = handle.clone();
            tauri::async_runtime::spawn(async move {
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                    if let Some((configured, actual)) = logging::take_fallback() {
                        if let Err(err) = fallback_handle
                            .notification()
                            .builder()
                            .title(i18n::text(
                                "OmniRec 日志目录已切换",
                                "OmniRec log folder changed",
                            ))
                            .body(if i18n::is_english() {
                                format!(
                                    "{configured} is not writable. Logs have been redirected to {actual}; the setting keeps the original path."
                                )
                            } else {
                                format!(
                                    "{configured} 当前不可写，日志已改写到 {actual}；设置里仍保留原路径"
                                )
                            })
                            .show()
                        {
                            tracing::warn!(%err, "系统通知发送失败");
                        }
                    }
                }
            });

            // 防休眠只在真正录制/观看时持有电源断言。2 秒轮询覆盖自动开录、手动开录、
            // 观看开关、后处理等所有入口，避免只改设置却忘了同步实际状态。
            let power_handle = handle.clone();
            tauri::async_runtime::spawn(async move {
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                    let Some(state) = power_handle.try_state::<AppState>() else {
                        continue;
                    };
                    let wanted = state
                        .db
                        .get_setting(crate::settings::KEY_PREVENT_SLEEP)
                        .ok()
                        .flatten()
                        .as_deref()
                        == Some("true");
                    let busy = prevent_sleep_busy(
                        state.recorder.active_count() > 0,
                        state.recorder.starting_count() > 0
                            || !state.recorder.scene_work_rooms().is_empty()
                            || !state.recorder.finalizing_rooms().is_empty()
                            || !state.recorder.finalize_sessions().is_empty(),
                        !state.view.snapshot().is_empty(),
                        state.local.is_active(),
                        crate::post::active_count() > 0,
                        !state.jobs.list().is_empty(),
                    );
                    if let Err(err) = crate::power::apply(should_prevent_sleep(wanted, busy)) {
                        tracing::warn!(error = %err, "设置防休眠失败");
                    }
                }
            });

            // 托盘：关闭窗口只隐藏，录制与监控继续跑。托盘建不出来就退回「关窗即退出」。
            let tray_ready = match crate::tray::build(&handle) {
                Ok(()) => true,
                Err(err) => {
                    tracing::warn!("托盘创建失败：{err}");
                    false
                }
            };
            // 主窗口在 setup 内动态创建，便于按需通过 OMNIREC_WEBVIEW_DIR 指定 WebView2 数据目录。
            // 先隐藏创建，应用完历史窗口尺寸/位置后再显示，避免启动瞬间闪烁跳变。
            let theme = crate::settings::startup_theme(&app.state::<AppState>().db);
            // 与 CSS 的 --c-canvas 一致。只设初始底色，不锁定原生系统主题。
            let dark = tauri::window::Color(19, 18, 17, 255);
            let light = tauri::window::Color(246, 247, 249, 255);
            let mut win_builder = tauri::WebviewWindowBuilder::new(
                app,
                "main",
                tauri::WebviewUrl::App("index.html".into()),
            )
            .title("OmniRec")
            .inner_size(1320.0, 860.0)
            .min_inner_size(
                crate::window_state::MIN_LOGICAL_WIDTH,
                crate::window_state::MIN_LOGICAL_HEIGHT,
            )
            .background_color(if theme == "dark" { dark } else { light })
            .initialization_script(include_str!("startup-theme.js").replace("__MODE__", theme))
            .visible(false)
            .resizable(true);

            #[cfg(target_os = "macos")]
            {
                win_builder = win_builder
                    .title_bar_style(tauri::TitleBarStyle::Overlay)
                    .hidden_title(true);
            }

            #[cfg(target_os = "windows")]
            {
                // Windows 没有 macOS 的 Overlay 标题栏：去掉原生边框，由前端顶栏统一画标题、导航与窗口按钮。
                win_builder = win_builder.decorations(false);
                if let Some(webview_dir) = &paths.webview_data_dir {
                    if let Err(err) = std::fs::create_dir_all(webview_dir) {
                        tracing::warn!(
                            dir = %webview_dir.display(),
                            error = %err,
                            "创建 WebView2 数据目录失败，回落到系统默认目录"
                        );
                    } else {
                        win_builder = win_builder.data_directory(webview_dir.clone());
                    }
                }
            }

            let window = win_builder.build().unwrap_or_else(|err| {
                let context = i18n::text("无法创建 OmniRec 主窗口", "Cannot create the OmniRec main window");
                exit_startup(&handle, 1, &format!("{context}: {err}"));
            });

            if theme == "system" && matches!(window.theme(), Ok(tauri::Theme::Dark)) {
                let _ = window.set_background_color(Some(dark));
            }
            let window_tracker = Arc::new(crate::window_state::WindowStateTracker::default());
            app.manage(Arc::clone(&window_tracker));
            {
                let state = app.state::<AppState>();
                crate::window_state::restore_and_show(&window, &state.db, &window_tracker);
            }

            let target = window.clone();
            window.on_window_event(move |event| match event {
                tauri::WindowEvent::CloseRequested { api, .. } => {
                    api.prevent_close();
                    if crate::lifecycle::should_quit_on_close(target.app_handle(), tray_ready) {
                        // quit_now 内部异步收尾后再 exit，不阻塞主线程。
                        crate::lifecycle::quit_now(target.app_handle());
                    }
                }
                tauri::WindowEvent::Resized(_)
                | tauri::WindowEvent::Moved(_)
                | tauri::WindowEvent::ScaleFactorChanged { .. } => {
                    crate::window_state::schedule_save(target.app_handle());
                }
                _ => {}
            });

            // dev 服务器重启 / 系统注销发的是 SIGTERM，它不会触发 RunEvent::Exit；
            // 不接住就会留下一堆还在写文件的 ffmpeg。
            #[cfg(unix)]
            {
                let handle = handle.clone();
                tauri::async_runtime::spawn(async move {
                    use tokio::signal::unix::{signal, SignalKind};
                    let Ok(mut term) = signal(SignalKind::terminate()) else {
                        return;
                    };
                    term.recv().await;
                    tracing::info!("收到 SIGTERM，开始收尾");
                    drain_app_tasks(&handle).await;
                    // 走统一出口：置上 force 标记，避免 ExitRequested 再把退出拦下来。
                    crate::lifecycle::quit_now(&handle);
                });
            }
            Ok(())
        })
        .plugin(tauri_plugin_dialog::init())
        .invoke_handler(tauri::generate_handler![
            commands::app_info,
            commands::ui_language_set,
            commands::app_open_data_dir,
            commands::app_check_update,
            commands::app_download_update,
            commands::app_cancel_update,
            commands::app_discard_update,
            commands::app_cached_update,
            commands::app_install_update,
            commands::app_update_ready,
            commands::app_uninstall_preview,
            commands::app_uninstall_execute,
            commands::ffmpeg_status,
            #[cfg(debug_assertions)]
            commands::demo_stream,
            commands::rooms_list,
            commands::room_aux_counts,
            commands::removed_rooms,
            commands::room_restore,
            commands::monitor_status,
            commands::room_add,
            commands::room_remove,
            commands::room_refresh,
            commands::room_set_auto_record,
            commands::room_set_rules,
            commands::room_set_quality,
            commands::room_stream_options,
            commands::room_set_line,
            commands::room_set_monitor,
            commands::record_start,
            commands::record_stop,
            commands::session_summary,
            commands::recording_usage,
            commands::view_slots,
            commands::view_open,
            commands::view_close,
            commands::view_replace,
            commands::view_suspend,
            commands::view_set_quality,
            commands::view_set_line,
            commands::view_retry,
            commands::view_playback_feedback,
            commands::session_remux,
            commands::session_burn_preflight,
            commands::session_burn_danmaku,
            commands::session_burn_retry,
            commands::post_retry,
            commands::post_cancel,
            commands::finalize_retry,
            commands::session_export_danmaku,
            commands::media_danmaku,
            commands::media_begin_danmaku_search,
            commands::media_end_danmaku_search,
            commands::media_search_danmaku,
            chat_archive::media_chat_summary,
            chat_archive::media_export_raw_chat,
            cross_clip::media_chat_protected,
            commands::sessions_merge,
            commands::settings_get,
            emote_frames::danmaku_emote_frames,
            commands::danmaku_profile_get,
            commands::danmaku_profile_save,
            commands::settings_update,
            commands::settings_preferences,
            stream::server::proxy_images,
            danmaku::danmaku_connection_status,
            commands::proxy_test,
            commands::proxy_runtime,
            commands::proxy_recheck,
            commands::proxy_claim_notice,
            commands::filename_preview,
            commands::layout_get,
            commands::layout_set,
            commands::credentials_list,
            soop_auth::soop_login,
            soop_auth::soop_cancel_login,
            soop_auth::soop_verify,
            soop_auth::soop_forget,
            soop_auth::soop_room_password,
            soop_auth::soop_room_password_status,
            commands::credential_save,
            commands::credential_delete,
            commands::bilibili_qr_start,
            commands::bilibili_qr_cancel,
            commands::bilibili_qr_poll,
            commands::bilibili_refresh_now,
            commands::douyu_qr_start,
            commands::douyu_qr_poll,
            commands::douyu_qr_cancel,
            commands::douyu_refresh_now,
            commands::douyin_refresh_now,
            commands::huya_qr_start,
            commands::huya_qr_cancel,
            commands::huya_qr_poll,
            commands::huya_refresh_now,
            commands::bilibili_followings,
            commands::bilibili_follow_statuses,
            commands::douyin_follow_page,
            commands::douyin_live_follows,
            commands::douyin_pool_add,
            commands::douyin_pool_list,
            commands::douyin_pool_update,
            commands::douyin_pool_remove,
            commands::douyu_follow_page,
            commands::huya_follow_page,
            platform::soop_follow::soop_follow_page,
            platform::soop_follow::soop_cancel_follow,
            commands::rooms_import,
            commands::media_list,
            commands::media_group_clips,
            commands::media_clip_summary,
            commands::recording_reports,
            commands::media_overlap,
            commands::merge_preview,
            commands::auto_merge::auto_merge_items,
            commands::auto_merge::auto_merge_dismiss,
            commands::media_delete_group,
            commands::media_reveal,
            commands::media_reveal_source,
            commands::media_reveal_file,
            commands::media_delete_source,
            commands::media_play,
            commands::media_stop,
            commands::media_stop_variant,
            commands::active_tasks,
            commands::task_center,
            commands::task_run_events,
            commands::task_event_search,
            commands::task_events_export,
            commands::media_files,
            commands::trash_info,
            commands::trash_open,
            commands::close_quit_now,
            commands::close_arm_quit,
            commands::close_cancel_quit,
            commands::logs_status,
            commands::logs_open,
            commands::open_url,
            commands::ui_log
        ])
        .build(tauri::generate_context!())
        .expect("failed to build OmniRec");

    app.run(|handle, event| {
        // Tauri 发出的退出请求也要检查活动任务，已确认的退出由 quit_now 放行。
        if let tauri::RunEvent::ExitRequested { api, .. } = &event {
            if !crate::lifecycle::force_quit() {
                let tasks = handle
                    .try_state::<AppState>()
                    .map(|state| crate::lifecycle::active_tasks(&state))
                    .unwrap_or_default();
                if !tasks.is_empty() {
                    tracing::warn!(tasks = tasks.len(), "退出请求被拦下：仍有进行中的任务");
                    api.prevent_exit();
                    crate::lifecycle::on_quit_requested(handle);
                } else {
                    tracing::info!("退出请求放行：没有进行中的任务");
                    crate::window_state::flush_now(handle);
                }
            } else {
                tracing::info!("退出请求放行：已确认强制退出");
            }
        }
        // macOS：点 Dock 图标把藏起来的窗口拿回来。
        #[cfg(target_os = "macos")]
        if let tauri::RunEvent::Reopen { .. } = event {
            tracing::info!("收到 macOS Reopen，重新显示主窗口");
            crate::lifecycle::show_main(handle);
        }
        if let tauri::RunEvent::Exit = event {
            tracing::info!("应用开始退出收尾");
            // 在最终退出时幂等收尾，并补写尚在防抖期的窗口几何。
            crate::window_state::flush_now(handle);
            tauri::async_runtime::block_on(drain_app_tasks(handle));
            tracing::info!("应用退出收尾完成");
            logging::shutdown();
        }
    });
}

/// Tauri 会将 setup 返回的错误变成 panic，需在回调内完成诊断和退出。
fn exit_startup(app: &tauri::AppHandle, code: i32, message: &str) -> ! {
    use std::io::Write;

    if code == 0 {
        tracing::warn!("{message}");
    } else {
        tracing::error!("{message}");
    }
    let _ = writeln!(std::io::stderr().lock(), "{message}");
    if let Err(err) = app
        .notification()
        .builder()
        .title("OmniRec")
        .body(message)
        .show()
    {
        tracing::warn!(%err, "系统通知发送失败");
    }
    if app.try_state::<AppState>().is_some() {
        tauri::async_runtime::block_on(drain_app_tasks(app));
    }
    // 给系统通知留出送达时间，并确保日志线程完成收尾。
    std::thread::sleep(std::time::Duration::from_millis(300));
    logging::shutdown();
    std::process::exit(code);
}

/// 退出收尾最多等多久；超过后主线程继续退出，避免一个卡死的 FFmpeg 让
/// 应用看起来“永远关不掉”。实际子进程会由上面的取消信号尽力杀掉。
const DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
/// 等手动媒体命令释放读锁的上限。长合并/分片收尾会被 cancel 信号打断，
/// 但损坏的第三方 IO 仍可能卡住，所以不能无限期等写锁。
const MEDIA_QUIESCE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

pub(crate) async fn drain_app_tasks(app: &tauri::AppHandle) {
    static DRAINED: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();
    DRAINED
        .get_or_init(|| async {
            if let Some(state) = app.try_state::<AppState>() {
                // 先广播全局退出信号：合并/分片收尾/探测都会在下一个轮询点
                // 杀子进程；再按顺序收尾。
                crate::process::begin_shutdown();
                state.recorder.begin_shutdown();
                // 取消在途后处理必须早于等待 watcher 排空：否则 watcher 持有的
                // post::run 会等 post::shutdown()，而 post::shutdown() 又排在
                // shutdown_all 之后，形成退出环形死锁。
                crate::post::begin_shutdown();
                let drain = async {
                    let post_shutdown = crate::post::shutdown();
                    tokio::pin!(post_shutdown);
                    tokio::join!(
                        async {
                            post_shutdown.await;
                        },
                        state.local.stop_all(),
                        state.recorder.shutdown_all(app),
                        state.view.shutdown_all(app),
                    );
                    state.danmaku.shutdown_all();
                    // A preflight can already have been admitted without a Jobs row yet.
                    // Once existing commands release their guards all media writes are finished.
                    if wait_media_idle(&state.media_commands, MEDIA_QUIESCE_TIMEOUT).await {
                        tracing::info!("退出前后台任务已收尾");
                        updater::complete_drain();
                    } else {
                        tracing::warn!(
                            timeout_secs = MEDIA_QUIESCE_TIMEOUT.as_secs(),
                            "退出时仍有媒体命令未释放读锁，继续退出"
                        );
                    }
                };
                if tokio::time::timeout(DRAIN_TIMEOUT, drain).await.is_err() {
                    tracing::warn!(
                        timeout_secs = DRAIN_TIMEOUT.as_secs(),
                        "退出收尾超时，剩余后台任务交由进程退出处理"
                    );
                }
            }
        })
        .await;
}

/// 防休眠轮询的活跃判定：录制、开录、观看、本地回放、后处理、任务中心
/// 任一在跑都必须保活，避免仅本地回放录像时系统进入空闲休眠（F-58）。
fn prevent_sleep_busy(
    recording: bool,
    starting: bool,
    viewing: bool,
    local_playback: bool,
    post: bool,
    jobs: bool,
) -> bool {
    recording || starting || viewing || local_playback || post || jobs
}

fn should_prevent_sleep(wanted: bool, busy: bool) -> bool {
    wanted && busy
}

async fn wait_media_idle(lock: &tokio::sync::RwLock<()>, timeout: std::time::Duration) -> bool {
    tokio::time::timeout(timeout, lock.write()).await.is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_playback_alone_keeps_system_awake() {
        assert!(
            prevent_sleep_busy(false, false, false, true, false, false),
            "仅本地回放活跃也属于忙碌状态"
        );
        assert!(should_prevent_sleep(
            true,
            prevent_sleep_busy(false, false, false, true, false, false)
        ));
        assert!(!prevent_sleep_busy(
            false, false, false, false, false, false
        ));
        assert!(
            !should_prevent_sleep(false, true),
            "关闭防休眠时不能持有断言"
        );
        assert!(!should_prevent_sleep(true, false), "空闲时不能持有断言");
    }

    #[tokio::test]
    async fn media_quiesce_never_waits_forever_for_a_stuck_reader() {
        let lock = tokio::sync::RwLock::new(());
        let guard = lock.read().await;
        assert!(
            !wait_media_idle(&lock, std::time::Duration::from_millis(30)).await,
            "读者不释放时必须超时返回"
        );
        drop(guard);
        assert!(
            wait_media_idle(&lock, std::time::Duration::from_millis(30)).await,
            "读者释放后应立即拿到写锁"
        );
    }
}
