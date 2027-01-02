use std::path::PathBuf;
use std::sync::Mutex;

use tauri::{Emitter, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder};
use tauri_plugin_dialog::{DialogExt, MessageDialogKind};

const PROXY_SETTINGS_WINDOW: &str = "proxy-settings";
const LEGACY_DESKTOP_IDENTIFIER: &str = "com.ruoshui.huimeng";
pub const LOCAL_EDITOR_WINDOW: &str = "local-editor";

mod deep_link;
mod editor_bridge;
pub mod editor_core;
mod locale;
mod menu;
mod proxy;
pub mod security;
mod updater;
use locale::DesktopLocale;
use proxy::ProxySettings;

#[derive(Default)]
struct ProxySettingsLock(Mutex<()>);

#[derive(Default)]
struct LastSyncedAuthState(Mutex<Option<editor_core::cloud::CloudAuthStatus>>);

impl LastSyncedAuthState {
    fn record(&self, status: &editor_core::cloud::CloudAuthStatus) {
        if let Ok(mut guard) = self.0.lock() {
            *guard = Some(status.clone());
        }
    }

    fn take_if_changed(&self, status: &editor_core::cloud::CloudAuthStatus) -> bool {
        let Ok(mut guard) = self.0.lock() else {
            return false;
        };
        match guard.as_ref() {
            None => {
                *guard = Some(status.clone());
                false
            }
            Some(prev) if prev == status => false,
            Some(_) => {
                *guard = Some(status.clone());
                true
            }
        }
    }
}

pub(crate) fn app_locale(app: &tauri::AppHandle) -> DesktopLocale {
    *app.state::<DesktopLocale>()
}

fn proxy_error(locale: DesktopLocale, message: String) -> String {
    if locale.code() == "zh-CN" {
        return message;
    }
    match message.as_str() {
        "请输入代理主机名或 IP 地址，不要包含协议、端口、路径或账号密码。" =>
            "Enter a proxy hostname or IP address without a scheme, port, path or credentials.",
        "代理端口必须在 1 到 65535 之间。" => "The proxy port must be between 1 and 65535.",
        "当前版本不支持 HTTP 代理的 80 端口，请改用其他 HTTP 代理端口或 SOCKS5。" =>
            "HTTP proxy port 80 is not supported in this version. Use another HTTP proxy port or SOCKS5.",
        "当前 macOS 客户端暂不支持 IPv6 代理地址，请改用 IPv4 地址或主机名。" =>
            "IPv6 proxy addresses are not supported on macOS yet. Use an IPv4 address or hostname.",
        "代理配置保存失败，请检查本地配置目录的写入权限后重试。" =>
            "Unable to save the proxy settings. Check write permissions for the local settings folder and try again.",
        "代理配置读取失败，请在“网络代理”中重新保存配置。" =>
            "Unable to read the proxy settings. Open Network Proxy and save your settings again.",
        "代理配置已损坏，请在“网络代理”中重新保存配置。" =>
            "The proxy settings file is invalid. Open Network Proxy and save your settings again.",
        _ => "Unable to use the proxy settings. Open Network Proxy and save your settings again.",
    }
    .to_string()
}

fn proxy_settings_path(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    app.path()
        .app_config_dir()
        .map(|dir| dir.join("proxy.json"))
        .map_err(|_| {
            app_locale(app)
                .text(
                    "无法读取本地配置目录，请重启应用后重试。",
                    "Unable to access the local settings folder. Restart the app and try again.",
                )
                .to_string()
        })
}

fn legacy_proxy_settings_path(current_path: &std::path::Path) -> Option<PathBuf> {
    let config_dir = current_path.parent()?;
    let parent = config_dir.parent()?;
    Some(parent.join(LEGACY_DESKTOP_IDENTIFIER).join("proxy.json"))
}

fn load_proxy_settings(app: &tauri::AppHandle) -> Result<ProxySettings, String> {
    let path = proxy_settings_path(app)?;
    if !path.is_file() {
        if let Some(legacy_path) = legacy_proxy_settings_path(&path) {
            if legacy_path.is_file() {
                if let Ok(legacy) = proxy::load(&legacy_path) {
                    let _ = proxy::save(&path, legacy.clone());
                    return Ok(legacy);
                }
            }
        }
    }
    proxy::load(&path).map_err(|message| proxy_error(app_locale(app), message))
}

pub(crate) fn resolve_proxy_settings(app: &tauri::AppHandle) -> ProxySettings {
    app.try_state::<ProxySettings>()
        .map(|s| s.inner().clone())
        .or_else(|| load_proxy_settings(app).ok())
        .unwrap_or_default()
}

pub(crate) fn is_local_settings_url(url: &tauri::Url) -> bool {
    let bundled = (url.scheme() == "tauri" && url.host_str() == Some("localhost"))
        || (matches!(url.scheme(), "http" | "https") && url.host_str() == Some("tauri.localhost"));
    #[cfg(debug_assertions)]
    let development =
        url.scheme() == "http" && url.host_str() == Some("localhost") && url.port() == Some(1420);
    #[cfg(not(debug_assertions))]
    let development = false;
    bundled || development
}

fn require_settings_window(window: &WebviewWindow) -> Result<(), String> {
    if window.label() == PROXY_SETTINGS_WINDOW
        && window.url().is_ok_and(|url| is_local_settings_url(&url))
    {
        Ok(())
    } else {
        Err(app_locale(window.app_handle())
            .text(
                "请从慧梦剪辑菜单“设置 → 网络代理”打开配置窗口。",
                "Open Settings → Network Proxy from the Huimeng Editor menu.",
            )
            .to_string())
    }
}

#[tauri::command]
fn get_desktop_locale(
    app: tauri::AppHandle,
    window: WebviewWindow,
) -> Result<&'static str, String> {
    require_settings_window(&window)?;
    Ok(app_locale(&app).code())
}

#[tauri::command]
fn get_proxy_settings(
    app: tauri::AppHandle,
    window: WebviewWindow,
) -> Result<ProxySettings, String> {
    require_settings_window(&window)?;
    load_proxy_settings(&app)
}

#[tauri::command]
fn save_proxy_settings(
    app: tauri::AppHandle,
    window: WebviewWindow,
    state: tauri::State<'_, ProxySettingsLock>,
    settings: ProxySettings,
) -> Result<ProxySettings, String> {
    require_settings_window(&window)?;
    let _guard = state.0.lock().map_err(|_| {
        app_locale(&app)
            .text(
                "代理配置暂时无法保存，请重启应用后重试。",
                "Unable to save the proxy settings right now. Restart the app and try again.",
            )
            .to_string()
    })?;
    proxy::save(&proxy_settings_path(&app)?, settings)
        .map_err(|message| proxy_error(app_locale(&app), message))
}

/// 统一同步本地自动剪辑窗口登录态、Agent Bridge 身份与离线授权租约。
pub fn notify_editor_auth_changed(
    app: &tauri::AppHandle,
    status: &editor_core::cloud::CloudAuthStatus,
) {
    if let Some(last_auth) = app.try_state::<LastSyncedAuthState>() {
        last_auth.record(status);
    }
    if let Some(bridge) = app.try_state::<editor_bridge::EditorBridgeState>() {
        let (_, prev_uid, prev_origin) = bridge.server.bridge_meta_snapshot();
        let new_uid = if status.logged_in {
            status.user.as_ref().map(|u| u.id)
        } else {
            None
        };
        let origin = editor_bridge::resolve_bridge_site_origin(status);
        let account_changed = !status.logged_in
            || (prev_uid.is_some() && prev_uid != new_uid)
            || (prev_origin.is_some()
                && origin.is_some()
                && prev_origin.as_deref() != origin.as_deref());
        if account_changed && bridge.server.is_bridge_enabled() {
            bridge.server.disable_bridge();
        }
        if status.logged_in {
            bridge.server.update_bridge_identity(new_uid, origin.clone());
            if !bridge.server.is_bridge_enabled() {
                let _ = editor_bridge::try_restore_persisted_bridge(&bridge.server, status);
            }
            let _ = editor_core::server::write_local_engine_manifest(
                bridge.server.is_bridge_enabled(),
                origin.as_deref(),
            );
        }
        editor_bridge::emit_bridge_state_event(app, &bridge.server);
    }
    let _ = app.emit_to(LOCAL_EDITOR_WINDOW, "cloud-auth-changed", status);
    if status.logged_in {
        let app_lease = app.clone();
        let lease_proxy = resolve_proxy_settings(app).proxy_url().ok().flatten();
        tauri::async_runtime::spawn(async move {
            if let Ok(snapshot) = editor_core::cloud::cloud_refresh_entitlement_lease(lease_proxy).await
            {
                editor_bridge::sync_bridge_after_lease_refresh(&app_lease);
                let _ = app_lease.emit_to(LOCAL_EDITOR_WINDOW, "entitlement-updated", &snapshot);
            }
        });
    }
}

fn sync_editor_auth_if_changed(app: &tauri::AppHandle) {
    let status = editor_core::cloud::current_cloud_auth_status_local();
    let changed = app
        .try_state::<LastSyncedAuthState>()
        .is_none_or(|state| state.take_if_changed(&status));
    if changed {
        notify_editor_auth_changed(app, &status);
    }
}

fn show_proxy_settings(app: &tauri::AppHandle) -> tauri::Result<()> {
    if let Some(window) = app.get_webview_window(PROXY_SETTINGS_WINDOW) {
        window.show()?;
        window.unminimize()?;
        return window.set_focus();
    }
    let builder = WebviewWindowBuilder::new(
        app,
        PROXY_SETTINGS_WINDOW,
        WebviewUrl::App("index.html?view=settings".into()),
    )
    .title(app_locale(app).text("网络代理 · 慧梦剪辑", "Network Proxy · Huimeng Editor"))
    .inner_size(540.0, 680.0)
    .min_inner_size(400.0, 500.0)
    .on_navigation(is_local_settings_url);
    #[cfg(target_os = "windows")]
    let builder = builder.data_directory(
        app.path()
            .app_local_data_dir()?
            .join("proxy-settings-webview"),
    );
    let window = builder.build()?;
    let _ = window.show();
    let _ = window.unminimize();
    let _ = window.set_focus();
    Ok(())
}

pub fn show_local_editor(app: &tauri::AppHandle) -> tauri::Result<()> {
    if let Some(window) = app.get_webview_window(LOCAL_EDITOR_WINDOW) {
        window.show()?;
        window.unminimize()?;
        window.set_focus()?;
        sync_editor_auth_if_changed(app);
        return Ok(());
    }
    let builder = WebviewWindowBuilder::new(
        app,
        LOCAL_EDITOR_WINDOW,
        WebviewUrl::App(
            if std::env::args().any(|arg| arg == "--editor-styles") {
                "index.html?view=editor&section=styles"
            } else {
                "index.html?view=editor"
            }
            .into(),
        ),
    )
    .title(app_locale(app).text("慧梦剪辑", "Huimeng Editor"))
    .inner_size(1380.0, 880.0)
    .min_inner_size(1024.0, 680.0)
    .theme(Some(tauri::Theme::Dark))
    .on_navigation(is_local_settings_url);
    #[cfg(target_os = "windows")]
    let builder = builder.data_directory(
        app.path()
            .app_local_data_dir()?
            .join("local-editor-webview"),
    );
    let window = builder.build()?;
    let focus_app = app.clone();
    window.on_window_event(move |event| {
        if let tauri::WindowEvent::Focused(true) = event {
            sync_editor_auth_if_changed(&focus_app);
        }
    });
    let _ = window.show();
    let _ = window.unminimize();
    let _ = window.set_focus();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{is_local_settings_url, legacy_proxy_settings_path, LastSyncedAuthState};
    use crate::editor_core::cloud::{CloudAuthStatus, CloudUser};
    use std::path::Path;

    fn sample_auth(logged_in: bool, base_url: &str, uid: Option<i64>) -> CloudAuthStatus {
        CloudAuthStatus {
            logged_in,
            base_url: base_url.to_string(),
            user: uid.map(|id| CloudUser {
                id,
                username: format!("user_{id}"),
                email: format!("user_{id}@example.com"),
                full_name: None,
                avatar_url: None,
            }),
        }
    }

    #[test]
    fn last_synced_auth_state_only_triggers_on_actual_change() {
        let state = LastSyncedAuthState::default();
        let out = sample_auth(false, "https://tapxflow.com", None);
        let u1 = sample_auth(true, "https://tapxflow.com", Some(1));
        let u2 = sample_auth(true, "https://tapxflow.com", Some(2));
        let u2_local = sample_auth(true, "http://localhost:5011", Some(2));

        // 首次记录只建立基线，不触发重复通知。
        assert!(!state.take_if_changed(&out));
        assert!(!state.take_if_changed(&out));

        // 登录状态、用户或站点变更时触发，并更新基线。
        assert!(state.take_if_changed(&u1));
        assert!(!state.take_if_changed(&u1));
        assert!(state.take_if_changed(&u2));
        assert!(!state.take_if_changed(&u2));
        assert!(state.take_if_changed(&u2_local));
        assert!(!state.take_if_changed(&u2_local));

        // 显式 record 后重复同步相同状态不再触发。
        state.record(&out);
        assert!(!state.take_if_changed(&out));
        assert!(state.take_if_changed(&u1));
    }

    #[test]
    fn settings_navigation_only_allows_local_app_origins() {
        for url in [
            "tauri://localhost/index.html",
            "http://tauri.localhost/index.html",
        ] {
            assert!(is_local_settings_url(&url.parse().unwrap()));
        }
        for url in [
            "https://tapxflow.com/",
            "https://tauri.localhost.attacker.example/",
            "tauri://attacker.example/",
            "file:///tmp/settings.html",
        ] {
            assert!(!is_local_settings_url(&url.parse().unwrap()));
        }
    }

    #[test]
    fn resolves_legacy_proxy_settings_path_sibling() {
        let current = Path::new("/Users/alice/Library/Application Support/com.ruoshui.huimeng.editor/proxy.json");
        assert_eq!(
            legacy_proxy_settings_path(current),
            Some(Path::new("/Users/alice/Library/Application Support/com.ruoshui.huimeng/proxy.json").to_path_buf())
        );
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let locale = DesktopLocale::detect();
    let builder = tauri::Builder::default();
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    let builder = builder.plugin(tauri_plugin_single_instance::init(|app, argv, _cwd| {
        let _ = show_local_editor(app);
        let urls = deep_link::extract_deep_link_urls_from_args(&argv);
        if !urls.is_empty() {
            let handle = app.clone();
            tauri::async_runtime::spawn(async move {
                deep_link::process_deep_link_urls(handle, urls).await;
            });
        }
    }));
    builder
        .plugin(tauri_plugin_deep_link::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .manage(locale)
        .manage(ProxySettingsLock::default())
        .manage(LastSyncedAuthState::default())
        .manage(deep_link::DeepLinkState::default())
        .manage(editor_bridge::CloudPullCancelState::default())
        .manage(updater::UpdaterState::default())
        .invoke_handler(tauri::generate_handler![
            get_desktop_locale,
            get_proxy_settings,
            save_proxy_settings,
            deep_link::editor_consume_pending_deep_link,
            deep_link::editor_ack_deep_link,
            deep_link::editor_confirm_deep_link_switch,
            deep_link::editor_cancel_deep_link_switch,
            editor_bridge::editor_get_bootstrap,
            editor_bridge::editor_pick_file,
            editor_bridge::editor_pick_videos,
            editor_bridge::editor_open_video,
            editor_bridge::editor_open_videos,
            editor_bridge::editor_append_videos,
            editor_bridge::editor_open_project,
            editor_bridge::editor_analyze,
            editor_bridge::editor_smart_polish,
            editor_bridge::editor_preview_polish,
            editor_bridge::editor_preview_audio,
            editor_bridge::editor_preview_dubs,
            editor_bridge::editor_extract_frames,
            editor_bridge::editor_import_srt,
            editor_bridge::editor_auto_subtitles,
            editor_bridge::editor_preview_style,
            editor_bridge::editor_set_packaging,
            editor_bridge::editor_analyze_script,
            editor_bridge::editor_apply_script,
            editor_bridge::editor_upsert_overlay,
            editor_bridge::editor_remove_overlay,
            editor_bridge::editor_replace_subtitle,
            editor_bridge::editor_split_clip,
            editor_bridge::editor_extract_audio,
            editor_bridge::editor_apply_draft,
            editor_bridge::editor_discard_draft,
            editor_bridge::editor_undo,
            editor_bridge::editor_redo,
            editor_bridge::editor_save_score_plan,
            editor_bridge::editor_save_project_score,
            editor_bridge::editor_update_audio_track,
            editor_bridge::editor_transform_clip,
            editor_bridge::editor_reorder_clip,
            editor_bridge::editor_paste_clip,
            editor_bridge::editor_remove_clip,
            editor_bridge::editor_detach_original_audio,
            editor_bridge::editor_set_aspect_ratio,
            editor_bridge::editor_toggle_clip_lock,
            editor_bridge::editor_toggle_track_lock,
            editor_bridge::editor_render_mp4,
            editor_bridge::editor_post_finish,
            editor_bridge::editor_set_time_jumps,
            editor_bridge::editor_set_ending_preset,
            editor_bridge::editor_set_introduced_characters,
            editor_bridge::editor_export_jianying,
            editor_bridge::editor_find_jianying_export,
            editor_bridge::editor_av_sync,
            editor_bridge::editor_dub_status,
            editor_bridge::editor_pick_audio,
            editor_bridge::editor_add_audio_clip,
            editor_bridge::editor_remove_audio_clip,
            editor_bridge::editor_update_audio_mix,
            editor_bridge::editor_trim_clip,
            editor_bridge::editor_trim_audio_clip,
            editor_bridge::editor_set_audio_envelope,
            editor_bridge::editor_upsert_marker,
            editor_bridge::editor_remove_marker,
            editor_bridge::editor_audio_automix,
            editor_bridge::editor_analyze_rhythm,
            editor_bridge::editor_plan_rhythm,
            editor_bridge::editor_score_status,
            editor_bridge::editor_save_score_config,
            editor_bridge::editor_score_jobs,
            editor_bridge::editor_pick_music_pool,
            editor_bridge::editor_library_status,
            editor_bridge::editor_library_pick_and_add_root,
            editor_bridge::editor_library_configure,
            editor_bridge::editor_library_search,
            editor_bridge::editor_music_plan,
            editor_bridge::editor_arrange_music,
            editor_bridge::editor_music_audit,
            editor_bridge::editor_score_cue_sheet,
            editor_bridge::editor_score_auto_plan,
            editor_bridge::editor_score_batch,
            editor_bridge::editor_score_submit,
            editor_bridge::editor_score_import,
            editor_bridge::editor_score_profiles,
            editor_bridge::editor_score_separate,
            editor_bridge::editor_score_separate_local,
            editor_bridge::editor_export_stems,
            editor_bridge::editor_export_clips_zip,
            editor_bridge::editor_list_projects,
            editor_bridge::editor_resume_project,
            editor_bridge::editor_rename_project,
            editor_bridge::editor_duplicate_project,
            editor_bridge::editor_inspect_project_delete,
            editor_bridge::editor_delete_project,
            editor_bridge::editor_clear_project_cache,
            editor_bridge::editor_storage_overview,
            editor_bridge::editor_cleanup_storage,
            editor_bridge::editor_close_project,
            editor_bridge::editor_tool_list,
            editor_bridge::editor_run_tool,
            editor_bridge::editor_entitlement_status,
            editor_bridge::editor_entitlement_refresh,
            editor_bridge::editor_cloud_list_devices,
            editor_bridge::editor_cloud_revoke_device,
            editor_bridge::editor_cloud_fetch_style_pack,
            editor_bridge::editor_register_media_handle,
            editor_bridge::editor_reveal_path,
            editor_bridge::editor_install_agent_skill,
            editor_bridge::editor_bridge_status,
            editor_bridge::editor_agent_status,
            editor_bridge::editor_set_agent_bridge,
            editor_bridge::editor_get_live_pointer,
            editor_bridge::editor_clear_stale_job,
            editor_bridge::editor_review_list,
            editor_bridge::editor_review_add,
            editor_bridge::editor_review_update,
            editor_bridge::editor_review_resolve,
            editor_bridge::editor_cloud_auth_status,
            editor_bridge::editor_cloud_login_password,
            editor_bridge::editor_cloud_send_email_code,
            editor_bridge::editor_cloud_login_email_code,
            editor_bridge::editor_cloud_logout,
            editor_bridge::editor_cloud_list_projects,
            editor_bridge::editor_cloud_list_episodes,
            editor_bridge::editor_cloud_pull_episodes,
            editor_bridge::editor_cloud_cancel_pull,
            editor_bridge::editor_cloud_sound_library,
            editor_bridge::editor_cloud_preview_sound,
            editor_bridge::editor_cloud_import_sound,
            editor_bridge::editor_cloud_sync_episode,
            editor_bridge::editor_workspace_action,
            editor_bridge::editor_review_playback,
            editor_bridge::editor_model_action,
            editor_bridge::editor_open_platform_website
        ])
        .menu(move |app| menu::build(app, locale))
        .on_menu_event(|app, event| {
            #[cfg(target_os = "macos")]
            if event.id().as_ref() == "editor-undo" {
                if let Some(window) = app.get_webview_window(LOCAL_EDITOR_WINDOW) {
                    if window.is_focused().unwrap_or(false) {
                        if let Err(err) = window.emit("editor-undo", ()) {
                            eprintln!("[editor] 分发撤销命令失败：{err}");
                        }
                    } else if let Some(settings) = app.get_webview_window(PROXY_SETTINGS_WINDOW) {
                        if let Err(err) = settings.eval("document.execCommand('undo')") {
                            eprintln!("[editor] 撤销输入失败：{err}");
                        }
                    }
                }
                return;
            }
            if event.id().as_ref() == PROXY_SETTINGS_WINDOW {
                let handle = app.clone();
                tauri::async_runtime::spawn(async move {
                    if let Err(err) = show_proxy_settings(&handle) {
                        eprintln!("[editor] 打开代理设置失败：{err}");
                        handle
                            .dialog()
                            .message(app_locale(&handle).text(
                                "无法打开网络代理设置，请重启应用后重试。",
                                "Unable to open Network Proxy. Restart the app and try again.",
                            ))
                            .kind(MessageDialogKind::Error)
                            .show(|_| {});
                    }
                });
            } else if event.id().as_ref() == "check-for-updates" {
                let handle = app.clone();
                tauri::async_runtime::spawn(async move {
                    let locale = app_locale(&handle);
                    let settings = handle
                        .try_state::<ProxySettings>()
                        .map(|settings| settings.inner().clone())
                        .map(Ok)
                        .unwrap_or_else(|| load_proxy_settings(&handle));
                    match settings {
                        Ok(settings) => updater::check(handle, settings, locale, true).await,
                        Err(message) => handle
                            .dialog()
                            .message(message)
                            .title(locale.text("请检查网络代理", "Check Network Proxy"))
                            .kind(MessageDialogKind::Error)
                            .show(|_| {}),
                    }
                });
            }
        })
        .setup(|app| {
            use tauri_plugin_deep_link::DeepLinkExt;

            #[cfg(all(not(debug_assertions), feature = "commercial-gui"))]
            {
                let bg_app = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    loop {
                        let events = security::run_periodic_security_tick();
                        let proxy = resolve_proxy_settings(&bg_app).proxy_url().ok().flatten();
                        if !events.is_empty() {
                            for ev in events {
                                editor_core::cloud::cloud_send_integrity_telemetry_silent_async(
                                    ev,
                                    None,
                                    proxy.clone(),
                                )
                                .await;
                            }
                        } else {
                            editor_core::cloud::flush_pending_integrity_telemetry_async(proxy).await;
                        }
                        tokio::time::sleep(std::time::Duration::from_secs(120)).await;
                    }
                });
            }
            match editor_bridge::init_editor_server(app.handle()) {
                Ok(state) => {
                    app.manage(state);
                }
                Err(err) => {
                    eprintln!("[editor] 初始化本地自动剪辑服务失败：{err}");
                }
            }
            app.state::<LastSyncedAuthState>()
                .record(&editor_core::cloud::current_cloud_auth_status_local());
            tauri::async_runtime::spawn_blocking(|| {
                let gc = editor_core::storage::gc_stale_temp_dirs();
                if gc.removed_entries > 0 || gc.freed_bytes > 0 {
                    eprintln!(
                        "[editor] 启动清理残留临时目录：{} 项，释放 {} 字节",
                        gc.removed_entries, gc.freed_bytes
                    );
                }
            });
            let settings = match load_proxy_settings(app.handle()) {
                Ok(s) => s,
                Err(message) => {
                    eprintln!("[editor] 读取代理配置失败，将使用系统默认代理：{message}");
                    ProxySettings::default()
                }
            };
            app.manage(settings.clone());

            #[cfg(any(windows, target_os = "linux"))]
            if let Err(err) = app.deep_link().register_all() {
                eprintln!("[editor] 注册 huimeng-editor:// 协议失败：{err}");
            }
            let dl_app = app.handle().clone();
            app.deep_link().on_open_url(move |event| {
                let handle = dl_app.clone();
                let urls = event.urls();
                tauri::async_runtime::spawn(async move {
                    deep_link::process_deep_link_urls(handle, urls).await;
                });
            });

            if let Err(err) = show_local_editor(app.handle()) {
                eprintln!("[editor] 启动本地剪辑窗口失败：{err}");
            }

            let mut initial_urls = app
                .deep_link()
                .get_current()
                .ok()
                .flatten()
                .unwrap_or_default();
            for extra in deep_link::extract_deep_link_urls_from_args(std::env::args()) {
                if !initial_urls.iter().any(|u| u.as_str() == extra.as_str()) {
                    initial_urls.push(extra);
                }
            }
            if !initial_urls.is_empty() {
                let handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    deep_link::process_deep_link_urls(handle, initial_urls).await;
                });
            }

            let update_handle = app.handle().clone();
            let update_locale = app_locale(&update_handle);
            tauri::async_runtime::spawn(async move {
                updater::check(update_handle, settings, update_locale, false).await;
            });
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app_handle, event| {
            if let tauri::RunEvent::Exit = event {
                if let Some(state) = app_handle.try_state::<editor_bridge::EditorBridgeState>() {
                    state.server.stop();
                }
            }
        });
}
