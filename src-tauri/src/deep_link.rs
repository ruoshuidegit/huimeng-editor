//! `huimeng-editor://` 协议唤起、一次性 SSO 票据换取与短剧分集定位。
//!
//! 安全约束：
//! - 正式商业版（`!debug_assertions && feature = "commercial-gui"`）固定将换票目标锁定为
//!   `https://tapxflow.com`，忽略 URL 中任何环境参数，防止恶意网页诱导把票据发往第三方站点。
//! - 票据（`ticket`）绝不写入日志，也不下发给前端 WebView JS；异号切换时仅在 Rust 内存暂存 60 秒并等待用户确认。

use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, State, WebviewWindow};
use url::Url;
use uuid::Uuid;

use crate::editor_bridge::{require_editor_window, EditorBridgeState};
use crate::editor_core::cloud::{self, CloudAuthStatus};

pub const DEEP_LINK_SCHEME: &str = "huimeng-editor";
const PROD_BASE_URL: &str = "https://tapxflow.com";
#[cfg(not(all(not(debug_assertions), feature = "commercial-gui")))]
const LOCAL_BASE_URL: &str = "http://localhost:5011";
const SWITCH_TICKET_TTL: Duration = Duration::from_secs(60);
const URL_DEDUP_TTL: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeepLinkSwitchPrompt {
    pub switch_id: String,
    pub incoming_uid: Option<i64>,
    pub base_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeepLinkOpenPayload {
    pub event_id: String,
    pub open_cloud_pull: bool,
    pub project_id: Option<i64>,
    pub episode_id: Option<i64>,
    pub switch_prompt: Option<DeepLinkSwitchPrompt>,
    pub auth_error: Option<String>,
}

impl DeepLinkOpenPayload {
    pub fn new(
        open_cloud_pull: bool,
        project_id: Option<i64>,
        episode_id: Option<i64>,
        switch_prompt: Option<DeepLinkSwitchPrompt>,
        auth_error: Option<String>,
    ) -> Self {
        Self {
            event_id: Uuid::new_v4().to_string(),
            open_cloud_pull,
            project_id,
            episode_id,
            switch_prompt,
            auth_error,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeepLinkSwitchResult {
    pub auth_status: CloudAuthStatus,
    pub project_id: Option<i64>,
    pub episode_id: Option<i64>,
}

struct PendingAccountSwitch {
    switch_id: String,
    ticket: String,
    target_base_url: String,
    incoming_uid: Option<i64>,
    project_id: Option<i64>,
    episode_id: Option<i64>,
    expires_at: Instant,
}

#[derive(Default)]
pub struct DeepLinkState {
    pending_open: Mutex<Option<DeepLinkOpenPayload>>,
    pending_switch: Mutex<Option<PendingAccountSwitch>>,
    recent_urls: Mutex<Vec<(String, Instant)>>,
}

impl DeepLinkState {
    pub fn claim_raw_url(&self, raw_url: &str, now: Instant) -> bool {
        let normalized = raw_url.trim();
        if normalized.is_empty() {
            return false;
        }
        let Ok(mut guard) = self.recent_urls.lock() else {
            return true;
        };
        guard.retain(|(_, ts)| now.saturating_duration_since(*ts) < URL_DEDUP_TTL);
        if guard.iter().any(|(seen, _)| seen == normalized) {
            return false;
        }
        guard.push((normalized.to_string(), now));
        true
    }
}

pub fn extract_deep_link_urls_from_args<I, S>(args: I) -> Vec<Url>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut out = Vec::new();
    for raw in args.into_iter().skip(1) {
        let candidate = raw.as_ref().trim().trim_matches('"').trim();
        if !candidate.starts_with("huimeng-editor://") {
            continue;
        }
        if let Ok(url) = Url::parse(candidate) {
            if url.scheme() == DEEP_LINK_SCHEME && !out.iter().any(|u: &Url| u.as_str() == url.as_str()) {
                out.push(url);
            }
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeepLinkRequest {
    pub ticket: Option<String>,
    pub invalid_ticket: bool,
    pub uid: Option<i64>,
    pub project_id: Option<i64>,
    pub episode_id: Option<i64>,
    pub target_base_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeepLinkAction {
    ExchangeAndOpen { ticket: String },
    ReuseAndOpen,
    PromptSwitch { ticket: String },
    OpenOnly,
    InvalidTicket,
}

fn resolve_target_base_url_inner(
    env_hint: Option<&str>,
    current_base_url: Option<&str>,
    lock_to_prod: bool,
) -> String {
    if lock_to_prod {
        return PROD_BASE_URL.to_string();
    }
    #[cfg(not(all(not(debug_assertions), feature = "commercial-gui")))]
    {
        match env_hint.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("local") => return LOCAL_BASE_URL.to_string(),
            Some("prod") => return PROD_BASE_URL.to_string(),
            _ => {}
        }
        if let Some(cur) = current_base_url {
            let trimmed = cur.trim().trim_end_matches('/');
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    let _ = (env_hint, current_base_url);
    PROD_BASE_URL.to_string()
}

fn parse_positive_i64(raw: &str) -> Option<i64> {
    let val = raw.trim().parse::<i64>().ok()?;
    (val > 0).then_some(val)
}

pub fn parse_deep_link_with_mode(
    url: &Url,
    current_base_url: Option<&str>,
    lock_to_prod: bool,
) -> Option<DeepLinkRequest> {
    if url.scheme() != DEEP_LINK_SCHEME {
        return None;
    }
    if let Some(host) = url.host_str() {
        if !host.is_empty() && !host.eq_ignore_ascii_case("open") {
            return None;
        }
    }
    let mut ticket: Option<String> = None;
    let mut invalid_ticket = false;
    let mut uid: Option<i64> = None;
    let mut project_id: Option<i64> = None;
    let mut episode_id: Option<i64> = None;
    let mut env_hint: Option<String> = None;

    for (key, value) in url.query_pairs() {
        match key.as_ref() {
            "ticket" => {
                let clean = value.trim();
                if !clean.is_empty() {
                    if cloud::is_valid_sso_ticket(clean) {
                        ticket = Some(clean.to_string());
                        invalid_ticket = false;
                    } else {
                        ticket = None;
                        invalid_ticket = true;
                    }
                }
            }
            "uid" => uid = parse_positive_i64(&value),
            "project_id" => project_id = parse_positive_i64(&value),
            "episode_id" => episode_id = parse_positive_i64(&value),
            "env" => {
                let clean = value.trim();
                if !clean.is_empty() {
                    env_hint = Some(clean.to_string());
                }
            }
            _ => {}
        }
    }

    let target_base_url =
        resolve_target_base_url_inner(env_hint.as_deref(), current_base_url, lock_to_prod);
    Some(DeepLinkRequest {
        ticket,
        invalid_ticket,
        uid,
        project_id,
        episode_id,
        target_base_url,
    })
}

pub fn parse_deep_link(url: &Url, current_base_url: Option<&str>) -> Option<DeepLinkRequest> {
    parse_deep_link_with_mode(
        url,
        current_base_url,
        cfg!(all(not(debug_assertions), feature = "commercial-gui")),
    )
}

pub fn decide_deep_link_action(req: &DeepLinkRequest, current: &CloudAuthStatus) -> DeepLinkAction {
    if req.invalid_ticket {
        return DeepLinkAction::InvalidTicket;
    }
    let Some(ref ticket) = req.ticket else {
        return DeepLinkAction::OpenOnly;
    };
    if !current.logged_in {
        return DeepLinkAction::ExchangeAndOpen {
            ticket: ticket.clone(),
        };
    }
    let same_origin = cloud::is_same_origin(&current.base_url, &req.target_base_url);
    let current_uid = current.user.as_ref().map(|u| u.id);
    let same_user = match req.uid {
        Some(target_uid) => current_uid == Some(target_uid),
        None => true,
    };
    if same_origin && same_user {
        DeepLinkAction::ReuseAndOpen
    } else {
        DeepLinkAction::PromptSwitch {
            ticket: ticket.clone(),
        }
    }
}

fn dispatch_open_payload(app: &AppHandle, payload: DeepLinkOpenPayload) {
    if let Some(state) = app.try_state::<DeepLinkState>() {
        if let Ok(mut slot) = state.pending_open.lock() {
            *slot = Some(payload.clone());
        }
    }
    let _ = app.emit_to(crate::LOCAL_EDITOR_WINDOW, "editor-deep-link-open", payload);
}

fn store_pending_switch(app: &AppHandle, pending: PendingAccountSwitch) {
    if let Some(state) = app.try_state::<DeepLinkState>() {
        if let Ok(mut slot) = state.pending_switch.lock() {
            *slot = Some(pending);
        }
    }
}

fn take_pending_switch(state: &DeepLinkState, switch_id: &str) -> Option<PendingAccountSwitch> {
    let mut slot = state.pending_switch.lock().ok()?;
    let pending = slot.take()?;
    if pending.expires_at <= Instant::now() || pending.switch_id != switch_id {
        if pending.expires_at > Instant::now() {
            *slot = Some(pending);
        }
        return None;
    }
    Some(pending)
}

pub async fn process_deep_link_urls(app: AppHandle, urls: Vec<Url>) {
    let current = cloud::current_cloud_auth_status_local();
    let current_base = if current.base_url.trim().is_empty() {
        None
    } else {
        Some(current.base_url.as_str())
    };
    let Some((matched_url, req)) = urls
        .iter()
        .find_map(|u| parse_deep_link(u, current_base).map(|r| (u, r)))
    else {
        return;
    };
    if let Some(state) = app.try_state::<DeepLinkState>() {
        if !state.claim_raw_url(matched_url.as_str(), Instant::now()) {
            return;
        }
    }

    let _ = crate::show_local_editor(&app);
    let proxy = crate::resolve_proxy_settings(&app).proxy_url().ok().flatten();
    cloud::set_runtime_proxy_url(proxy.clone());

    let has_target = req.project_id.is_some() || req.episode_id.is_some();
    match decide_deep_link_action(&req, &current) {
        DeepLinkAction::InvalidTicket => {
            dispatch_open_payload(
                &app,
                DeepLinkOpenPayload::new(
                    true,
                    req.project_id,
                    req.episode_id,
                    None,
                    Some("唤起链接中的授权票据格式无效，请从网页端重试或直接登录。".to_string()),
                ),
            );
        }
        DeepLinkAction::OpenOnly => {
            if has_target {
                dispatch_open_payload(
                    &app,
                    DeepLinkOpenPayload::new(true, req.project_id, req.episode_id, None, None),
                );
            }
        }
        DeepLinkAction::ReuseAndOpen => {
            dispatch_open_payload(
                &app,
                DeepLinkOpenPayload::new(has_target, req.project_id, req.episode_id, None, None),
            );
        }
        DeepLinkAction::ExchangeAndOpen { ticket } => {
            match cloud::cloud_exchange_sso_ticket_to_desktop(
                req.target_base_url.clone(),
                ticket,
                proxy,
            )
            .await
            {
                Ok(status) => {
                    crate::notify_editor_auth_changed(&app, &status);
                    dispatch_open_payload(
                        &app,
                        DeepLinkOpenPayload::new(true, req.project_id, req.episode_id, None, None),
                    );
                }
                Err(err) => {
                    dispatch_open_payload(
                        &app,
                        DeepLinkOpenPayload::new(
                            true,
                            req.project_id,
                            req.episode_id,
                            None,
                            Some(err.message),
                        ),
                    );
                }
            }
        }
        DeepLinkAction::PromptSwitch { ticket } => {
            let switch_id = Uuid::new_v4().to_string();
            let prompt = DeepLinkSwitchPrompt {
                switch_id: switch_id.clone(),
                incoming_uid: req.uid,
                base_url: req.target_base_url.clone(),
            };
            store_pending_switch(
                &app,
                PendingAccountSwitch {
                    switch_id,
                    ticket,
                    target_base_url: req.target_base_url,
                    incoming_uid: req.uid,
                    project_id: req.project_id,
                    episode_id: req.episode_id,
                    expires_at: Instant::now() + SWITCH_TICKET_TTL,
                },
            );
            dispatch_open_payload(
                &app,
                DeepLinkOpenPayload::new(
                    true,
                    req.project_id,
                    req.episode_id,
                    Some(prompt),
                    None,
                ),
            );
        }
    }
}

#[tauri::command]
pub fn editor_consume_pending_deep_link(
    window: WebviewWindow,
    state: State<'_, DeepLinkState>,
) -> Result<Option<DeepLinkOpenPayload>, String> {
    require_editor_window(&window)?;
    let mut slot = state.pending_open.lock().map_err(|_| "读取唤起状态失败".to_string())?;
    Ok(slot.take())
}

#[tauri::command]
pub fn editor_ack_deep_link(
    window: WebviewWindow,
    state: State<'_, DeepLinkState>,
    event_id: String,
) -> Result<(), String> {
    require_editor_window(&window)?;
    let clean = event_id.trim();
    if clean.is_empty() {
        return Ok(());
    }
    let mut slot = state
        .pending_open
        .lock()
        .map_err(|_| "更新唤起状态失败".to_string())?;
    if slot.as_ref().is_some_and(|p| p.event_id == clean) {
        *slot = None;
    }
    Ok(())
}

#[tauri::command]
pub async fn editor_confirm_deep_link_switch(
    app: AppHandle,
    window: WebviewWindow,
    dl_state: State<'_, DeepLinkState>,
    bridge_state: State<'_, EditorBridgeState>,
    switch_id: String,
) -> Result<DeepLinkSwitchResult, String> {
    require_editor_window(&window)?;
    if bridge_state.server.has_active_jobs() {
        return Err("当前存在正在执行的本地剪辑或导出任务，请等待任务完成后再切换账号。".to_string());
    }
    let pending = take_pending_switch(&dl_state, switch_id.trim())
        .ok_or_else(|| "切换账号请求已过期或无效，请从网页端重新唤起。".to_string())?;
    let proxy = crate::resolve_proxy_settings(&app).proxy_url().ok().flatten();
    cloud::set_runtime_proxy_url(proxy.clone());

    let previous = cloud::current_cloud_auth_status_local();
    if previous.logged_in {
        bridge_state.server.disable_bridge();
        let _ = cloud::cloud_logout_local_only();
    }
    let status = cloud::cloud_exchange_sso_ticket_to_desktop(
        pending.target_base_url,
        pending.ticket,
        proxy,
    )
    .await
    .map_err(|err| {
        let current = cloud::current_cloud_auth_status_local();
        crate::notify_editor_auth_changed(&app, &current);
        err.message
    })?;
    let _ = pending.incoming_uid;
    crate::notify_editor_auth_changed(&app, &status);
    Ok(DeepLinkSwitchResult {
        auth_status: status,
        project_id: pending.project_id,
        episode_id: pending.episode_id,
    })
}

#[tauri::command]
pub fn editor_cancel_deep_link_switch(
    window: WebviewWindow,
    state: State<'_, DeepLinkState>,
    switch_id: String,
) -> Result<(), String> {
    require_editor_window(&window)?;
    let _ = take_pending_switch(&state, switch_id.trim());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor_core::cloud::CloudUser;

    const VALID_TICKET: &str = "hm_sso_abcdefghijklmnopqrstuvwxyz123456";

    fn logged_in_status(base_url: &str, uid: i64) -> CloudAuthStatus {
        CloudAuthStatus {
            logged_in: true,
            base_url: base_url.to_string(),
            user: Some(CloudUser {
                id: uid,
                username: format!("user_{uid}"),
                email: format!("user_{uid}@example.com"),
                full_name: None,
                avatar_url: None,
            }),
        }
    }

    fn logged_out_status() -> CloudAuthStatus {
        CloudAuthStatus {
            logged_in: false,
            base_url: PROD_BASE_URL.to_string(),
            user: None,
        }
    }

    #[test]
    fn parses_open_url_with_ticket_and_target_ids() {
        let url = Url::parse(&format!(
            "huimeng-editor://open?ticket={VALID_TICKET}&uid=42&project_id=101&episode_id=202&env=local"
        ))
        .unwrap();
        let req = parse_deep_link_with_mode(&url, None, false).expect("应成功解析");
        assert_eq!(req.ticket.as_deref(), Some(VALID_TICKET));
        assert!(!req.invalid_ticket);
        assert_eq!(req.uid, Some(42));
        assert_eq!(req.project_id, Some(101));
        assert_eq!(req.episode_id, Some(202));
        assert_eq!(req.target_base_url, "http://localhost:5011");
    }

    #[test]
    fn commercial_mode_locks_target_base_url_to_prod_and_ignores_env_and_origin() {
        let url = Url::parse(&format!(
            "huimeng-editor://open?ticket={VALID_TICKET}&env=local&origin=https://evil.example"
        ))
        .unwrap();
        let req = parse_deep_link_with_mode(&url, Some("http://localhost:5011"), true)
            .expect("应成功解析");
        assert_eq!(req.target_base_url, "https://tapxflow.com");
    }

    #[test]
    fn rejects_wrong_scheme_or_host_and_flags_bad_ticket() {
        let wrong_scheme = Url::parse("https://tapxflow.com/open").unwrap();
        assert!(parse_deep_link_with_mode(&wrong_scheme, None, false).is_none());

        let wrong_host = Url::parse("huimeng-editor://settings").unwrap();
        assert!(parse_deep_link_with_mode(&wrong_host, None, false).is_none());

        let bad_ticket = Url::parse("huimeng-editor://open?ticket=bad&project_id=7").unwrap();
        let req = parse_deep_link_with_mode(&bad_ticket, None, false).unwrap();
        assert!(req.invalid_ticket);
        assert!(req.ticket.is_none());
        assert_eq!(req.project_id, Some(7));
        assert_eq!(
            decide_deep_link_action(&req, &logged_out_status()),
            DeepLinkAction::InvalidTicket
        );
    }

    #[test]
    fn decides_exchange_reuse_and_switch_prompt_properly() {
        let url = Url::parse(&format!(
            "huimeng-editor://open?ticket={VALID_TICKET}&uid=7&project_id=12&episode_id=34"
        ))
        .unwrap();
        let req = parse_deep_link_with_mode(&url, None, true).unwrap();

        assert_eq!(
            decide_deep_link_action(&req, &logged_out_status()),
            DeepLinkAction::ExchangeAndOpen {
                ticket: VALID_TICKET.to_string(),
            }
        );
        assert_eq!(
            decide_deep_link_action(&req, &logged_in_status("https://tapxflow.com", 7)),
            DeepLinkAction::ReuseAndOpen
        );
        assert_eq!(
            decide_deep_link_action(&req, &logged_in_status("https://tapxflow.com", 99)),
            DeepLinkAction::PromptSwitch {
                ticket: VALID_TICKET.to_string(),
            }
        );
        assert_eq!(
            decide_deep_link_action(&req, &logged_in_status("http://localhost:5011", 7)),
            DeepLinkAction::PromptSwitch {
                ticket: VALID_TICKET.to_string(),
            }
        );
    }

    #[test]
    fn switch_ticket_expires_and_rejects_mismatched_id() {
        let state = DeepLinkState::default();
        *state.pending_switch.lock().unwrap() = Some(PendingAccountSwitch {
            switch_id: "sw-1".into(),
            ticket: VALID_TICKET.into(),
            target_base_url: PROD_BASE_URL.into(),
            incoming_uid: Some(9),
            project_id: Some(1),
            episode_id: Some(2),
            expires_at: Instant::now() + Duration::from_secs(30),
        });
        assert!(take_pending_switch(&state, "wrong-id").is_none());
        assert!(take_pending_switch(&state, "sw-1").is_some());
        assert!(take_pending_switch(&state, "sw-1").is_none());

        *state.pending_switch.lock().unwrap() = Some(PendingAccountSwitch {
            switch_id: "sw-expired".into(),
            ticket: VALID_TICKET.into(),
            target_base_url: PROD_BASE_URL.into(),
            incoming_uid: Some(9),
            project_id: None,
            episode_id: None,
            expires_at: Instant::now() - Duration::from_secs(1),
        });
        assert!(take_pending_switch(&state, "sw-expired").is_none());
    }

    #[test]
    fn extracts_deep_link_urls_from_multi_arg_invocations() {
        let urls = extract_deep_link_urls_from_args([
            "huimeng-editor://ignored-as-argv0",
            "--editor-styles",
            "\"huimeng-editor://open?project_id=5&episode_id=9\"",
            "https://tapxflow.com/download",
            "huimeng-editor://open?project_id=5&episode_id=9",
            "--flag",
            "huimeng-editor://open?project_id=6",
        ]);
        assert_eq!(urls.len(), 2);
        assert_eq!(urls[0].as_str(), "huimeng-editor://open?project_id=5&episode_id=9");
        assert_eq!(urls[1].as_str(), "huimeng-editor://open?project_id=6");
    }

    #[test]
    fn deduplicates_recent_raw_urls_within_ttl_window() {
        let state = DeepLinkState::default();
        let t0 = Instant::now();
        let url = "huimeng-editor://open?ticket=hm_sso_abcdefghijklmnopqrstuvwxyz123456";
        assert!(state.claim_raw_url(url, t0));
        assert!(!state.claim_raw_url(url, t0 + Duration::from_secs(1)));
        assert!(state.claim_raw_url(url, t0 + Duration::from_secs(4)));
    }
}
