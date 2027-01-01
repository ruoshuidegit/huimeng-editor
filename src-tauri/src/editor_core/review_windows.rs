//! 托管精剪窗口只拥有自己的切点。邻窗仅供阅读，不接收重复的剪辑决定。
use super::{cloud, model::*, server::LocalServerHandle, workspace as ws};
use serde_json::{json, Value};
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
type Result<T> = std::result::Result<T, EditorError>;
pub struct Permit<'a> {
    server: &'a LocalServerHandle,
    path: PathBuf,
    project: String,
    seq: u64,
    owner: Option<(String, i64)>,
    started: Instant,
    pub scope: String,
    pub policy: String,
    pub hosted: bool,
}
pub(super) fn owner() -> Option<(String, i64)> {
    cloud::current_desktop_session_summary().map(|s| (s.base_url, s.user_id))
}
fn denied() -> EditorError {
    EditorError::new(
        "REVIEW_CONSENT_REQUIRED",
        403,
        "本次精剪未获外发授权或授权已失效，未继续发送",
    )
}
pub fn authorize<'a>(
    server: &'a LocalServerHandle,
    path: &Path,
    p: &ProjectFile,
    scope: &str,
    policy: &str,
    ranges: &[(u64, u64)],
) -> Result<Permit<'a>> {
    let identity = owner();
    let hosted = cloud::has_desktop_device_session() || cfg!(feature = "commercial-gui");
    if hosted && identity.is_none() {
        return Err(denied());
    }
    if let Some(binding) = &p.cloud_binding {
        let (url, user) = identity.as_ref().ok_or_else(denied)?;
        if binding.episode_ids.is_empty()
            || binding.episode_ids.iter().any(|id| {
                p.workspace
                    .episodes
                    .get(&id.to_string())
                    .is_none_or(|v| v["account"] != *user)
            })
            || !cloud::is_same_origin(url, &binding.base_url)
            || p.workspace
                .episodes
                .values()
                .any(|v| v["account"].as_i64().is_some_and(|id| id != *user))
        {
            return Err(denied());
        }
    }
    let target = if hosted {
        "慧梦托管精剪"
    } else {
        "已配置的 Codex 视频工具"
    };
    let content = match scope {
        "text" if hosted => "分镜、剧本、对白、原词与时间证据，不发送图像",
        "frames" => "分镜、剧本、对白、原词与抽样画面",
        "frames_and_portraits" if hosted => "分镜、剧本、对白、原词、抽样画面与可用定妆图",
        _ => return Err(denied()),
    };
    let spans = partition(
        p,
        ranges,
        if scope == "frames_and_portraits" {
            10
        } else {
            16
        },
    )?;
    let message=format!("接收方：{target}\n工程 {} · r{}\n本次范围 0–{} ms，共 {} 个镜头，预计 {} 个窗口。\n{}。不含审片附件和原声。{}\n仅授权本次分析，可拒绝。",p.name,p.revision,p.total_duration_ms(),ranges.len(),spans.len(),content,if hosted{"每窗最多 16 张图。"}else{"使用无声代理片。"});
    if !server.confirm_review(message) {
        return Err(denied());
    }
    let permit = Permit {
        server,
        path: path.into(),
        project: p.project_id.clone(),
        seq: p.write_seq.get(),
        owner: identity,
        started: Instant::now(),
        scope: scope.into(),
        policy: policy.into(),
        hosted,
    };
    permit.check()?;
    Ok(permit)
}
impl Permit<'_> {
    pub fn check(&self) -> Result<()> {
        // 长片分析逐窗口核验，确认后失效的账号或租约不能继续外发。
        if cfg!(feature = "commercial-gui") && self.hosted {
            let lease = super::entitlement::load_verified_active_lease().map_err(|_| denied())?;
            if self.owner.as_ref().is_none_or(|(_, uid)| *uid != lease.uid)
                || !lease.features.iter().any(|f| f == "ai_cloud_polish")
            {
                return Err(denied());
            }
        }
        if self.started.elapsed() > Duration::from_secs(1800)
            || owner() != self.owner
            || self.hosted
                != (cloud::has_desktop_device_session() || cfg!(feature = "commercial-gui"))
        {
            return Err(denied());
        }
        let (path, active) = self.server.snapshot();
        let p = active.ok_or_else(denied)?;
        if path.as_deref() != Some(&self.path)
            || p.project_id != self.project
            || p.write_seq.get() != self.seq
        {
            return Err(denied());
        }
        ws::check_base(&self.path, &p).map_err(|_| denied())
    }
    pub fn send(
        &self,
        body: &Value,
        transport: impl FnOnce(&Value) -> Result<Value>,
    ) -> Result<Value> {
        self.check()?;
        validate_scope(body, &self.scope)?;
        if body["creative_context"]["review_contract"]["policy"] != self.policy {
            return Err(denied());
        }
        let key = ws::digest(&(&self.owner, &self.project, self.hosted, body))?;
        send_once(
            &ws::root(&self.path).join("review-windows"),
            &key,
            body,
            |request| {
                self.check()?;
                transport(request)
            },
        )
    }
}
pub(super) fn validate_scope(body: &Value, scope: &str) -> Result<()> {
    if !matches!(scope, "text" | "frames" | "frames_and_portraits") {
        return Err(denied());
    }
    let spec = &body["creative_context"]["review_contract"];
    if spec.is_object() && (spec["scope"] != scope || spec["version"] != 2) {
        return Err(denied());
    }
    for key in ["frames_b64", "frame_shots", "cast_reference_images"] {
        if !body[key].is_null() && !body[key].is_array() {
            return Err(denied());
        }
    }
    if body["frames_b64"]
        .as_array()
        .is_some_and(|rows| rows.iter().any(|v| !v.is_string()))
    {
        return Err(denied());
    }
    let frames = body["frames_b64"].as_array().map_or(0, Vec::len);
    let refs = body["cast_reference_images"].as_array().map_or(0, Vec::len);
    if (scope == "text" && frames + refs != 0)
        || (scope != "frames_and_portraits" && refs != 0)
        || refs > 8
        || frames + refs > 16
        || frames != body["frame_shots"].as_array().map_or(0, Vec::len)
    {
        return Err(denied());
    }
    fn safe(v: &Value) -> bool {
        match v {
            Value::Object(map) => map.iter().all(|(k, v)| {
                !matches!(
                    k.to_ascii_lowercase().as_str(),
                    "path"
                        | "file"
                        | "portrait_path"
                        | "url"
                        | "crop_id"
                        | "attachment"
                        | "image_b64"
                        | "frames_b64"
                        | "cast_reference_images"
                        | "project_path"
                ) && !k.to_ascii_lowercase().ends_with("_path")
                    && safe(v)
            }),
            Value::Array(items) => items.iter().all(safe),
            Value::String(s) => {
                let s = s.to_ascii_lowercase().replace(char::from(92), "/");
                !s.contains(":/")
                    && !s.trim_start().starts_with("//")
                    && !s.contains("/private/")
                    && !s.contains(".hm_data/")
                    && !s.contains("data:audio/")
                    && !s.contains("data:video/")
                    && !s.contains("/users/")
                    && !s.contains("/home/")
                    && !s.contains("/tmp/")
                    && !s.contains("/var/")
                    && !s.contains("/volumes/")
                    && !s.contains("~/")
                    && !s.contains(".hm_cache")
                    && !s.contains("data:image/")
            }
            _ => true,
        }
    }
    if body["cast_reference_images"].as_array().is_some_and(|v| {
        v.iter().any(|r| {
            !r["name"].is_string()
                || !r["image_b64"].is_string()
                || !safe(&r["name"])
                || r.as_object().is_none_or(|fields| {
                    fields
                        .keys()
                        .any(|k| !matches!(k.as_str(), "name" | "image_b64"))
                })
        })
    }) {
        return Err(denied());
    }
    let mut facts = body.clone();
    for key in ["frames_b64", "cast_reference_images"] {
        facts.as_object_mut().ok_or_else(denied)?.remove(key);
    }
    if !safe(&facts) {
        return Err(denied());
    }
    Ok(())
}

pub(super) fn send_once(
    dir: &Path,
    key: &str,
    body: &Value,
    transport: impl FnOnce(&Value) -> Result<Value>,
) -> Result<Value> {
    ws::checked_id(key)?;
    let _guard = ws::lock(&dir.join(format!("{key}.lock")))?;
    let record = dir.join(format!("{key}.json"));
    if record.exists() {
        let old: Value = ws::read(&record)?;
        if old["state"] == "received" && old["digest"] == ws::digest(body)? {
            return Ok(old["result"].clone());
        }
        return Err(EditorError::new(
            "REVIEW_RESULT_UNKNOWN",
            409,
            "上次请求结果未知，请人工核对，未自动重发",
        ));
    }
    let id = uuid::Uuid::new_v4().to_string();
    let mut request = body.clone();
    request["client_request_id"] = json!(id);
    let mut receipt =
        json!({"state":"sending","request_id":id,"digest":ws::digest(body)?,"at":now_iso()});
    ws::write(&record, &receipt)?;
    let result = transport(&request)?;
    receipt["state"] = json!("received");
    receipt["result"] = result.clone();
    ws::write(&record, &receipt)?;
    Ok(result)
}
pub(super) fn fits(p: &ProjectFile, a: u64, b: u64) -> bool {
    b > a
        && b - a <= 60000
        && p.subtitles
            .iter()
            .filter(|c| c.start_ms < b && a < c.end_ms)
            .take(513)
            .count()
            <= 512
        && p.findings
            .iter()
            .filter(|f| f.start_ms >= a && f.end_ms <= b && f.safe_to_trim && !f.in_speech)
            .take(129)
            .count()
            <= 128
        && p.overlays
            .iter()
            .filter(|x| x.start_ms < b && a < x.end_ms)
            .take(65)
            .count()
            <= 64
}
pub(super) fn partition(
    p: &ProjectFile,
    windows: &[(u64, u64)],
    limit: usize,
) -> Result<Vec<(usize, usize)>> {
    if limit == 0
        || windows.iter().any(|(a, b)| b <= a)
        || windows.windows(2).any(|v| v[0].1 > v[1].0)
    {
        return Err(EditorError::invalid_input("分析窗口重叠或时长无效"));
    }
    let mut spans = vec![];
    let mut first = 0;
    while first < windows.len() {
        let a = windows[first].0;
        let mut end = first;
        while end < windows.len() && end - first < limit.min(16) {
            let b = windows[end].1;
            if !fits(p, a, b) {
                break;
            }
            end += 1;
        }
        // 单镜资料超限时隔离该镜，由调用方登记缺口，其他窗口仍可独立审查。
        if end == first {
            end += 1;
        }
        spans.push((first, end));
        first = end;
    }
    Ok(spans)
}
pub fn instance(p: &ProjectFile, i: usize, range: (u64, u64)) -> String {
    let clip = p.primary_video_track().and_then(|v| {
        v.clips
            .iter()
            .find(|c| c.start_ms <= range.0 && range.0 < c.end_ms())
    });
    stable_uuid(
        &p.project_id,
        &format!(
            "shot:{}:{i}:{}:{}",
            clip.map_or("", |c| c.clip_id.as_str()),
            range.0,
            range.1
        ),
    )
}
pub fn neighbors(p: &ProjectFile, ranges: &[(u64, u64)], first: usize, stop: usize) -> Vec<Value> {
    [first.checked_sub(1),Some(stop)].into_iter().flatten().filter_map(|i|{
    let &(a,b)=ranges.get(i)?;
    let clip=p.primary_video_track().and_then(|v|v.clips.iter().find(|c|c.start_ms<=a&&a<c.end_ms()));
    let words:Vec<_>=p.subtitles.iter().filter(|v|v.start_ms<b&&a<v.end_ms).take(12).map(|v|json!([v.start_ms,v.end_ms,v.text.chars().take(160).collect::<String>()])).collect();
    Some(json!({"instance_id":instance(p,i,(a,b)),"start_ms":a,"end_ms":b,"read_only":true,"dialogue":words,"clip_id":clip.map(|c|&c.clip_id),"source_draft_id":clip.and_then(|c|c.cloud_ref.as_ref().map(|r|&r.draft_id)),"events":p.workspace.edits.protected.iter().filter(|e|e.start_ms<b&&a<e.end_ms).map(|e|json!([e.start_ms,e.end_ms,e.kind])).collect::<Vec<_>>()}))
 }).collect()
}
pub(super) fn accept(body: &Value, reply: &Value) -> Result<Vec<Value>> {
    let spec = &body["creative_context"]["review_contract"];
    if reply["protocol_version"] != 2 || reply["window_id"] != spec["window_id"] {
        return Err(ws::conflict());
    }
    let rows = reply["shots"].as_array().ok_or_else(ws::conflict)?;
    let expected = body["shots"].as_array().ok_or_else(ws::conflict)?;
    if body["frame_shots"].as_array().map_or(0, Vec::len)
        != body["frames_b64"].as_array().map_or(0, Vec::len)
    {
        return Err(ws::conflict());
    }
    for frame in body["frame_shots"].as_array().into_iter().flatten() {
        if !expected.iter().any(|r| {
            r["index"] == frame["shot_index"]
                && r["instance_id"] == frame["instance_id"]
                && frame["at_ms"].as_u64().is_some_and(|t| {
                    r["start_ms"].as_u64().is_some_and(|s| s <= t)
                        && r["end_ms"].as_u64().is_some_and(|e| e > t)
                })
        }) {
            return Err(ws::conflict());
        }
    }
    let sampled: BTreeSet<_> = body["frame_shots"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v["shot_index"].as_u64())
        .collect();
    if expected.len() != rows.len() {
        return Err(ws::conflict());
    }
    let mut out = vec![];
    for src in expected {
        let mut matches = rows
            .iter()
            .filter(|v| v["index"] == src["index"] && v["instance_id"] == src["instance_id"]);
        let row = matches.next().ok_or_else(ws::conflict)?;
        if matches.next().is_some() {
            return Err(ws::conflict());
        }
        let observed = sampled.contains(&src["index"].as_u64().ok_or_else(ws::conflict)?)
            && row["observed"] == true;
        let verified = observed
            && row["risks"].is_array()
            && row["confidence"]
                .as_u64()
                .is_some_and(|v| (80..=100).contains(&v))
            && matches!(
                row["purpose"].as_str(),
                Some(
                    "dialogue"
                        | "narration"
                        | "reaction"
                        | "insert"
                        | "action"
                        | "silence"
                        | "pause"
                )
            );
        let times = body["frame_shots"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|m| m["shot_index"] == src["index"])
            .map(|m| m["at_ms"].clone())
            .collect::<Vec<_>>();
        let cross = body["subtitles"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|line| {
                let (Some(a), Some(b), Some(s), Some(e)) = (
                    line[0].as_u64(),
                    line[1].as_u64(),
                    src["start_ms"].as_u64(),
                    src["end_ms"].as_u64(),
                ) else {
                    return true;
                };
                a < e && s < b
            });
        out.push(json!({"sample_ms":times,"instance_id":src["instance_id"],"clip_id":src["clip_id"],"index":src["index"],"source_draft_id":src["source_draft_id"],
        "take_id":src["take_id"],"source_version":src["source_version"],"range":[src["start_ms"],src["end_ms"]],"source_range":src["source_range"],
        "policy":spec["policy"],"window_id":spec["window_id"],"observed":observed,"verified":verified,"purpose":row["purpose"],
        "reason":row["reason"],"confidence":row["confidence"],"alternative":row["alternative"],"risks":row["risks"],"words":src["words"],
        "preserve":cross||!verified||matches!(row["purpose"].as_str(),Some("dialogue"|"narration"|"reaction"|"pause"))||src["protected"]==true||src["words"].as_array().is_some_and(|v|!v.is_empty())||row["preserve_pause"]==true||spec["policy"]=="manual"||row["risks"].as_array().is_some_and(|a|!a.is_empty())}));
    }
    Ok(out)
}
