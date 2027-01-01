//! 分集独立的本地作业清单。不切换工作台工程，不自动重试外部请求。
use super::{media_index::required, model::*, workspace as ws};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Weak},
};
type Result<T> = std::result::Result<T, EditorError>;

#[derive(Serialize, Deserialize)]
struct Item {
    path: PathBuf,
    project: String,
    revision: u64,
    inputs: String,
    #[serde(default)]
    content: Option<String>,
    steps: Vec<String>,
    done: Vec<String>,
    status: String,
    error: Option<String>,
    output: Option<String>,
    digest: Option<String>,
    #[serde(default)]
    artifact_id: Option<String>,
    #[serde(default)]
    sealed_id: Option<String>,
    estimated_bytes: u64,
}
#[derive(Serialize, Deserialize)]
struct Queue {
    #[serde(default,skip_serializing_if="Option::is_none")]
    owner_scope:Option<String>,
    id: String,
    owner: String,
    status: String,
    items: Vec<Item>,
    created: String,
}
#[cfg(unix)]
pub(super) fn available(path: &Path) -> Result<u64> {
    let out = std::process::Command::new("/bin/df")
        .arg("-Pk")
        .arg(path)
        .output()
        .map_err(ws::io_error)?;
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .nth(1)
        .and_then(|s| s.split_whitespace().nth(3))
        .and_then(|s| s.parse::<u64>().ok())
        .map(|n| n.saturating_mul(1024))
        .ok_or_else(|| EditorError::io_error("无法估算目标盘空间"))
}
#[cfg(windows)]
pub(super) fn available(path: &Path) -> Result<u64> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "Kernel32")]
    extern "system" {
        fn GetDiskFreeSpaceExW(
            path: *const u16,
            free: *mut u64,
            total: *mut u64,
            all: *mut u64,
        ) -> i32;
    }
    let wide: Vec<_> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut free = 0;
    // SAFETY: wide 以 0 结尾，free 可写，其余两个输出可空。
    if unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    } == 0
    {
        return Err(ws::io_error(std::io::Error::last_os_error()));
    }
    Ok(free)
}
fn key(p: &ProjectFile) -> Result<String> {
    let base=ws::digest(&(
        env!("CARGO_PKG_VERSION"),
        "queue-v1",
        hex::encode(super::av_sync::timeline_key(p)?),
        &p.cloud_binding,
        &p.workspace.episodes,
    ))?;
    if p.workspace.sound_style.empty(){Ok(base)}else{ws::digest(&(base,&p.workspace.sound_style))}
}
/// 作业绑定提交时的活动工程。切换工程或退出账号时只留检查点，恢复需重新打开原工程。
struct Scope {
    server: Option<Weak<super::server::LocalServerHandle>>,
    path: PathBuf,
    owner: String,
    account: Option<(String, i64)>,
    binding: Option<(String, i64)>,
    session: Option<String>,
}
impl Scope {
    fn new(
        server: Option<&Arc<super::server::LocalServerHandle>>,
        p: &ProjectFile,
        path: &Path,
    ) -> Self {
        Self {
            server: server.map(Arc::downgrade),
            session: server
                .filter(|s| s.is_bridge_enabled())
                .map(|s| s.bridge_meta_snapshot().0),
            path: path.into(),
            owner: p.project_id.clone(),
            account: if server.is_some() || p.cloud_binding.is_some() {
                super::review_windows::owner()
            } else {
                None
            },
            binding: p
                .cloud_binding
                .as_ref()
                .map(|b| (b.base_url.clone(), b.project_id)),
        }
    }
    // 重连允许新会话读取同账号的旧检查点。运行中的线程不能沿用已经撤销的联动会话。
    fn owner_scope(&self) -> Result<Option<String>> {
        if self.account.is_none() && self.binding.is_none() {
            return Ok(None);
        }
        ws::digest(&(&self.owner, &self.account, &self.binding)).map(Some)
    }
    fn active(&self) -> Result<()> {
        if let Some(server) = &self.server {
            let live = server.upgrade().ok_or_else(ws::conflict)?;
            if self.session.as_ref().is_some_and(|session| {
                !live.is_bridge_enabled() || live.bridge_meta_snapshot().0 != *session
            }) {
                return Err(ws::conflict());
            }
            let active = live.state.lock().map_err(|_| ws::conflict())?;
            if active.project_path.as_deref() != Some(self.path.as_path())
                || active
                    .project
                    .as_ref()
                    .is_none_or(|v| v.project_id != self.owner)
            {
                return Err(ws::conflict());
            }
        }
        if (self.server.is_some() || self.binding.is_some())
            && self.account != super::review_windows::owner()
        {
            return Err(ws::conflict());
        }
        Ok(())
    }
    fn check(&self, p: &ProjectFile) -> Result<()> {
        self.active()?;
        if self.binding.is_some() != p.cloud_binding.is_some() {
            return Err(ws::conflict());
        }
        if let Some(b) = &p.cloud_binding {
            let (site, user) = self.account.as_ref().ok_or_else(ws::conflict)?;
            if !super::cloud::is_same_origin(site, &b.base_url)
                || self.binding.as_ref().is_none_or(|(url, id)| {
                    *id != b.project_id || !super::cloud::is_same_origin(url, &b.base_url)
                })
                || b.episode_ids.is_empty()
                || b.episode_ids.iter().any(|id| {
                    p.workspace
                        .episodes
                        .get(&id.to_string())
                        .is_none_or(|v| v["account"] != *user)
                })
            {
                return Err(ws::conflict());
            }
        }
        Ok(())
    }
}

fn item(path: &Path, steps: Vec<String>) -> Result<Item> {
    let path = path.canonicalize().map_err(ws::io_error)?;
    let p = load_project(&path)?;
    ws::editable(&p)?;
    if p.cloud_binding.is_some() && steps.iter().any(|s| s == "render") {
        return Err(EditorError::new(
            "PRODUCTION_SCOPE_MISMATCH",
            409,
            "云绑定工程须逐集核对制作确认后导出",
        ));
    }
    let size = p
        .source_media
        .iter()
        .map(|m| m.size_bytes)
        .fold(0u64, u64::saturating_add);
    let content = super::media_index::sources(&p)
        .and_then(|v| ws::digest(&v))
        .ok();
    Ok(Item {
        path,
        project: p.project_id.clone(),
        revision: p.revision,
        inputs: key(&p)?,
        content,
        steps: steps.clone(),
        status: "queued".into(),
        done: vec![],
        output: None,
        digest: None,
        artifact_id: None,
        sealed_id: None,
        error: None,
        estimated_bytes: if steps.iter().any(|s| s == "render") {
            size.saturating_mul(3).saturating_add(64 << 20)
        } else {
            4 << 20
        },
    })
}
fn run_item(row: &mut Item, cancel: &Path, state: &Path, scope: &Scope) -> Result<()> {
    let mut p = load_project(&row.path)?;
    scope.check(&p)?;
    if p.project_id != row.project || p.revision != row.revision || row.inputs != key(&p)? {
        return Err(ws::conflict());
    }
    ws::recover(&row.path)?;
    p = load_project(&row.path)?;
    scope.check(&p)?;
    ws::editable(&p)?;
    if p.cloud_binding.is_some() && row.steps.iter().any(|s| s == "render") {
        return Err(ws::conflict());
    }
    if p.project_id != row.project || p.revision != row.revision || row.inputs != key(&p)? {
        return Err(ws::conflict());
    }
    let digest = ws::digest(&super::media_index::sources(&p)?)?;
    if let Some(old) = &row.content {
        if *old != digest {
            return Err(ws::conflict());
        }
    } else if row.done.is_empty()
        && p.source_media.iter().all(|m| m.sha256_prefix.len() == 64)
        && p.audio_clips.is_empty()
    {
        // 离线工程恢复时只能以入队前已登记的完整内容摘要为准。
        row.content = Some(digest);
    } else {
        return Err(ws::conflict());
    }
    if let (Some(path), Some(sha)) = (&row.output, &row.digest) {
        if super::delivery::fingerprint(Path::new(path))? != *sha {
            return Err(ws::conflict());
        }
    }
    if let Some(id) = &row.artifact_id {
        if p.last_delivery
            .as_ref()
            .is_none_or(|r| &r.artifact_id != id)
        {
            return Err(ws::conflict());
        }
    }
    if let Some(id) = &row.sealed_id {
        super::review::movie(&row.path, super::review::version(&p, id)?)?;
    }
    if row.done.iter().any(|s| s == "analysis") {
        for m in p.source_media.clone() {
            let v = super::media_index::handle(
                "media.query",
                &json!({"media_id":m.media_id}),
                &mut p,
                &row.path,
            )?;
            if v["coverage"] != "full" {
                row.done.retain(|s| s != "analysis");
                break;
            }
        }
    }
    if row.done.iter().any(|s| s == "verify")
        && super::delivery::inspect_at(&p, &row.path)["status"] != "passed"
    {
        row.done.retain(|s| s != "verify");
    }
    let home = row.path.parent().ok_or_else(ws::conflict)?;
    for step in row.steps.clone() {
        if row.done.contains(&step) {
            continue;
        }
        scope.check(&p)?;
        ws::check_base(&row.path, &p)?;
        if cancel.exists() {
            return Err(EditorError::new("CANCELLED", 409, "已取消待执行步骤"));
        }
        if available(home)? < row.estimated_bytes {
            return Err(EditorError::new(
                "DISK_FULL",
                409,
                "磁盘空间不足，请释放空间后继续",
            ));
        }
        row.status = format!("running:{step}");
        // 来源摘要已在进入步骤前完整核对，纯来源检查只提交一次完成记录。
        if step != "sources" {
            ws::write(state, row)?;
        }
        match step.as_str() {
            "sources" => {}
            "analysis" => {
                for m in p.source_media.clone() {
                    scope.check(&p)?;
                    if cancel.exists() {
                        return Err(EditorError::new("CANCELLED", 409, "已取消分析"));
                    }
                    super::media_index::handle(
                        "analysis.request",
                        &json!({"media_id":m.media_id}),
                        &mut p,
                        &row.path,
                    )
                    .and_then(|v| {
                        if v["coverage"] == "full" {
                            Ok(())
                        } else {
                            Err(EditorError::invalid_input("素材未检查完整"))
                        }
                    })?;
                }
            }
            "render" | "seal" => {
                let method = if step == "render" {
                    "render.mp4"
                } else {
                    "version.seal"
                };
                let id = ws::digest(&(state, step.clone(), &row.inputs))?;
                if !p.workspace.requests.contains_key(&id) {
                    let result = super::rpc::execute_on_loaded_project(
                        method,
                        &json!({}),
                        &mut p,
                        &row.path,
                    )?;
                    if cancel.exists() {
                        return Err(EditorError::new("CANCELLED", 409, "已取消本次提交"));
                    }
                    p.workspace.requests.insert(
                        id.clone(),
                        ws::Request {
                            digest: row.inputs.clone(),
                            result,
                        },
                    );
                    scope.check(&p)?;
                    save_project_atomic(&row.path, &p)?;
                }
                let saved = p.workspace.requests.get(&id).ok_or_else(ws::conflict)?;
                let receipt = p.last_delivery.as_ref().ok_or_else(ws::conflict)?;
                if saved.digest != row.inputs
                    || super::delivery::for_file(&p, Path::new(&receipt.output_path)).is_none()
                {
                    return Err(ws::conflict());
                }
                if step == "seal" {
                    let sealed = super::review::version(&p, required(&saved.result, "id")?)?;
                    if sealed.artifact_id != receipt.artifact_id {
                        return Err(ws::conflict());
                    }
                    super::review::movie(&row.path, sealed)?;
                    row.sealed_id = Some(sealed.id.clone());
                } else if saved.result["output_path"] != receipt.output_path {
                    return Err(ws::conflict());
                }
                row.artifact_id = Some(receipt.artifact_id.clone());
                row.output = Some(receipt.output_path.clone());
                row.digest = Some(receipt.sha256.clone());
            }
            "verify" => {
                if super::delivery::inspect_at(&p, &row.path)["status"] != "passed" {
                    return Err(EditorError::new("REVIEW_REQUIRED", 409, "成片还需验收"));
                }
            }
            _ => return Err(EditorError::invalid_input("不支持的本地队列阶段")),
        }
        if cancel.exists() && !matches!(step.as_str(), "render" | "seal") {
            return Err(EditorError::new("CANCELLED", 409, "已取消后续步骤"));
        }
        scope.check(&p)?;
        ws::check_base(&row.path, &p)?;
        row.done.push(step);
        // 例如重建丢失的分析证据后，已通过的导出和封存仍保持原步骤顺序。
        row.done
            .sort_by_key(|name| row.steps.iter().position(|v| v == name));
        if row.done.len() < row.steps.len() {
            ws::write(state, row)?;
        }
    }
    Ok(())
}
fn checkpoint(row: &Item, state: &Path) -> Result<Item> {
    let mut last: Item = ws::read(state)?;
    last.done
        .sort_by_key(|name| last.steps.iter().position(|v| v == name));
    if last.project != row.project
        || last.revision != row.revision
        || last.inputs != row.inputs
        || last.path != row.path
        || last.steps != row.steps
        || row.content.is_some() && last.content != row.content
        || last.done.iter().any(|step| !row.steps.contains(step))
        || last.done.windows(2).any(|w| w[0] == w[1])
        || last.done.iter().any(|step| {
            step == "render"
                && (last.artifact_id.is_none() || last.output.is_none() || last.digest.is_none())
                || step == "seal" && last.sealed_id.is_none()
        })
        || (last.status == "succeeded" && last.done != last.steps)
    {
        return Err(ws::conflict());
    }
    Ok(last)
}

fn restore_rows(q: &mut Queue, dir: &Path) -> Result<()> {
    for (i, row) in q.items.iter_mut().enumerate() {
        let path = dir.join(format!("item-{i}.json"));
        if path.is_file() {
            *row = checkpoint(row, &path)?;
        }
    }
    Ok(())
}
pub fn handle(method: &str, args: &Value, p: &ProjectFile, path: &Path) -> Result<Value> {
    start(method, args, p, path, None)
}
pub(crate) fn start(
    method: &str,
    args: &Value,
    p: &ProjectFile,
    path: &Path,
    server: Option<&Arc<super::server::LocalServerHandle>>,
) -> Result<Value> {
    if !matches!(
        method,
        "queue.submit" | "queue.resume" | "queue.cancel" | "queue.status"
    ) {
        return Err(ws::conflict());
    }
    let scope = Scope::new(server, p, path);
    scope.check(p)?;
    let owner_scope=scope.owner_scope()?;
    if args["expected_project_id"]
        .as_str()
        .is_some_and(|id| id != p.project_id)
        || args["expected_revision"]
            .as_u64()
            .is_some_and(|rev| rev != p.revision)
        || args["expected_write_seq"]
            .as_u64()
            .is_some_and(|seq| seq != p.write_seq.get())
    {
        return Err(ws::conflict());
    }

    let base = ws::root(path).join("queue");
    ws::dir(&base)?;
    if method == "queue.status" && args.get("id").is_none() {
        let mut items = vec![];
        for f in fs::read_dir(&base).map_err(ws::io_error)? {
            let f = f.map_err(ws::io_error)?;
            if f.file_type().map_err(ws::io_error)?.is_dir()
                && f.path().join("queue.json").is_file()
            {
                let q: Queue = ws::read(&f.path().join("queue.json"))?;
                if q.owner == p.project_id && q.owner_scope==owner_scope {
                    items.push(json!({"id":q.id,"status":q.status,"created":q.created}))
                }
            }
        }
        return Ok(json!({"queues":items}));
    }
    let id = if method == "queue.submit" {
        uuid::Uuid::new_v4().to_string()
    } else {
        ws::checked_id(required(args, "id")?)?.into()
    };
    let dir = base.join(&id);
    ws::dir(&dir)?;
    let file = dir.join("queue.json");
    let cancel = dir.join("cancel");
    if method == "queue.submit" {
        let paths: Vec<PathBuf> = serde_json::from_value(args["paths"].clone())
            .map_err(|_| EditorError::invalid_input("请选择工程列表"))?;
        let steps: Vec<String> = serde_json::from_value(args["steps"].clone())
            .map_err(|_| EditorError::invalid_input("请选择本地步骤"))?;
        if paths.is_empty()
            || paths.len() > 80
            || steps.is_empty()
            || steps.iter().any(|s| {
                !matches!(
                    s.as_str(),
                    "sources" | "analysis" | "render" | "seal" | "verify"
                )
            })
        {
            return Err(EditorError::invalid_input("队列范围或步骤无效"));
        }
        let mut items = vec![];
        let order = ["sources", "analysis", "render", "seal", "verify"];
        if steps.windows(2).any(|pair| {
            order.iter().position(|s| *s == pair[0]) >= order.iter().position(|s| *s == pair[1])
        }) {
            return Err(EditorError::invalid_input("队列阶段重复或执行顺序不正确"));
        }
        for f in paths {
            scope.check(p)?;
            let row = match item(&f, steps.clone()) {
                Ok(row) => row,
                Err(e) => {
                    // 读不到身份的工程不能自动恢复写入。其余集继续执行。
                    Item {
                        path: f.canonicalize().unwrap_or(f),
                        project: String::new(),
                        revision: 0,
                        inputs: String::new(),
                        content: None,
                        steps: steps.clone(),
                        done: vec![],
                        status: "failed".into(),
                        error: Some(format!("{}，请核对后单独重新入队", e.message)),
                        output: None,
                        digest: None,
                        artifact_id: None,
                        sealed_id: None,
                        estimated_bytes: 0,
                    }
                }
            };
            if items.iter().any(|r: &Item| r.path == row.path) {
                return Err(EditorError::invalid_input("同一工程不可重复入队"));
            }
            items.push(row)
        }
        ws::write(
            &file,
            &Queue {
                id: id.clone(),
                owner: p.project_id.clone(),
                owner_scope:owner_scope.clone(),
                items,
                status: "queued".into(),
                created: now_iso(),
            },
        )?;
    }
    let mut q: Queue = ws::read(&file)?;
    if q.owner != p.project_id || q.id != id || q.owner_scope!=owner_scope {
        return Err(ws::conflict());
    }

    let lease = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(dir.join("worker.lock"))
        .map_err(ws::io_error)?;
    let running = match lease.try_lock() {
        Ok(()) => false,
        Err(fs::TryLockError::WouldBlock) => true,
        Err(fs::TryLockError::Error(e)) => return Err(ws::io_error(e)),
    };
    if !running {
        q = ws::read(&file)?;
        if q.owner!=p.project_id||q.id!=id||q.owner_scope!=owner_scope{return Err(ws::conflict())}
    }
    if method == "queue.cancel" {
        if matches!(q.status.as_str(), "succeeded" | "cancelled") {
            return Ok(json!(q));
        }
        ws::atomic(&cancel, b"cancel")?;
        if running {
            return Ok(json!({"id":id,"status":"cancel_requested"}));
        }
        if q.status == "running" {
            restore_rows(&mut q, &dir)?;
        }
        q.status = "cancelled".into();
        for row in &mut q.items {
            if row.status == "queued" || row.status.starts_with("running") {
                row.status = "cancelled".into();
            }
        }
        ws::write(&file, &q)?;
        return Ok(json!(q));
    }
    if running {
        if q.status == "running" && cancel.exists() {
            q.status = "cancel_requested".into();
        }
        if matches!(q.status.as_str(), "running" | "cancel_requested") {
            restore_rows(&mut q, &dir)?;
        }
        return Ok(json!(q));
    }
    if method == "queue.status" {
        if q.status == "running" {
            q.status = if cancel.exists() {
                "cancelled"
            } else {
                "interrupted"
            }
            .into();
            restore_rows(&mut q, &dir)?;
            for row in &mut q.items {
                if row.status.starts_with("running") {
                    row.status = q.status.clone();
                }
            }
        }
        return Ok(json!(q));
    }
    if method == "queue.resume" && cancel.exists() {
        fs::remove_file(&cancel).map_err(ws::io_error)?;
    }
    scope.check(p)?;
    q.status = "running".into();
    ws::write(&file, &q)?;
    let worker = std::thread::Builder::new()
        .name("hm-episode-queue".into())
        .spawn(move || {
            let _lease = lease;
            let mut run = || -> Result<()> {
                for i in 0..q.items.len() {
                    if scope.active().is_err() {
                        q.status = "interrupted".into();
                        ws::write(&file, &q)?;
                        return Ok(());
                    }
                    let state = dir.join(format!("item-{i}.json"));
                    let row = &mut q.items[i];
                    if row.project.is_empty() {
                        continue;
                    }
                    if state.is_file() {
                        let Ok(last) = checkpoint(row, &state) else {
                            row.status = "waiting".into();
                            row.error =
                                Some("本集检查点缺失、损坏或与原任务不符，请核对原工程".into());
                            continue;
                        };
                        *row = last;
                    }
                    let completed = row.status == "succeeded" && row.done == row.steps;
                    if cancel.exists() && row.status != "succeeded" {
                        row.status = "cancelled".into();
                    } else {
                        match run_item(row, &cancel, &state, &scope) {
                            Ok(()) => {
                                row.status = "succeeded".into();
                                row.error = None;
                            }
                            Err(e) => {
                                row.status = match e.code.as_str() {
                                    "CANCELLED" => "cancelled",
                                    "REVIEW_REQUIRED" | "PROJECT_CHANGED" | "DISK_FULL" => {
                                        "waiting"
                                    }
                                    _ => "failed",
                                }
                                .into();
                                row.error = Some(e.message);
                            }
                        }
                    }
                    // 分集文件是运行中的恢复依据。整份清单只在状态切换时发布。
                    if !completed || row.status != "succeeded" {
                        ws::write(&state, row)?;
                    }
                }
                q.status = if cancel.exists() {
                    "cancelled"
                } else if q.items.iter().all(|r| r.status == "succeeded") {
                    "succeeded"
                } else {
                    "needs_review"
                }
                .into();
                ws::write(&file, &q)
            };
            if let Err(e) = run() {
                eprintln!("队列持久化失败: {}", e.code);
            }
        })
        .map_err(ws::io_error)?;
    if std::env::current_exe()
        .ok()
        .as_ref()
        .and_then(|p| p.file_stem())
        .is_some_and(|s| s == "hm-edit")
    {
        worker
            .join()
            .map_err(|_| EditorError::io_error("队列线程中断"))?;
        return ws::read(&base.join(&id).join("queue.json"));
    }
    Ok(json!({"id":id,"status":"running"}))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn checkpoints_survive_budget_cancel_and_episode_failure() {
        let d = tempfile::tempdir().unwrap();
        let media = d.path().join("media.mp4");
        fs::write(&media, b"sample").unwrap();
        let asset = MediaAsset {
            media_id: "m".into(),
            path: media.display().to_string(),
            duration_ms: 1000,
            width: 640,
            height: 360,
            fps: 25.,
            has_audio: false,
            size_bytes: 6,
            sha256_prefix: ws::hash(b"sample"),
            source_clock: None,
            preview: None,
        };
        let p = init_project_from_media(None, asset.clone());
        let first = d.path().join("a.json");
        save_project_atomic(&first, &p).unwrap();
        let cancel = d.path().join("cancel");
        let state = d.path().join("item.json");
        let mut row = item(&first, vec!["sources".into()]).unwrap();
        let server =
            super::super::server::start_local_server_ephemeral(Arc::new(|_, _| {})).unwrap();
        server.set_active_project(first.clone(), p.clone());
        let bound = Scope::new(Some(&server), &p, &first);
        server.set_active_project(d.path().join("other.json"), p.clone());
        assert_eq!(
            run_item(&mut row, &cancel, &state, &bound)
                .unwrap_err()
                .code,
            "PROJECT_CHANGED"
        );
        assert!(!state.exists());
        server.set_active_project(first.clone(), p.clone());
        assert!(bound.active().is_ok());
        server.disable_bridge();
        assert!(bound.active().is_err());
        server.enable_bridge_for_test(None,None);
        assert!(bound.active().is_err());
        server.stop();
        let mut corrupt = item(&first, vec!["sources".into(), "render".into()]).unwrap();
        corrupt.done = corrupt.steps.clone();
        corrupt.status = "succeeded".into();
        let corrupt_state = d.path().join("corrupt.json");
        ws::write(&corrupt_state, &corrupt).unwrap();
        assert!(checkpoint(&corrupt, &corrupt_state).is_err());
        let scope = Scope::new(None, &p, &first);
        row.estimated_bytes = u64::MAX;
        assert_eq!(
            run_item(&mut row, &cancel, &state, &scope)
                .unwrap_err()
                .code,
            "DISK_FULL"
        );
        assert!(row.done.is_empty());
        ws::atomic(&cancel, b"cancel").unwrap();
        assert_eq!(
            run_item(&mut row, &cancel, &state, &scope)
                .unwrap_err()
                .code,
            "CANCELLED"
        );
        let mut paths = vec![first.clone()];
        for i in 1..80 {
            let file = d.path().join(format!("ep-{i}.json"));
            let mut copy = init_project_from_media(None, asset.clone());
            if i == 9 {
                copy.source_media[0].path = d.path().join("missing.mp4").display().to_string();
            }
            if i == 43 {
                fs::write(&file, b"{").unwrap();
            } else {
                save_project_atomic(&file, &copy).unwrap();
            }
            paths.push(file);
        }
        let batch = handle(
            "queue.submit",
            &json!({"paths":&paths[..20],"steps":["sources"]}),
            &p,
            &first,
        )
        .unwrap();
        let batch_id = json!({"id":batch["id"]});
        let switched = init_project_from_media(None, asset.clone());
        assert!(handle("queue.resume", &batch_id, &switched, &first).is_err());
        let job = handle(
            "queue.submit",
            &json!({"paths":paths,"steps":["sources"]}),
            &p,
            &first,
        )
        .unwrap();
        let args = json!({"id":job["id"]});
        let wait = || {
            for _ in 0..200 {
                let result = handle("queue.status", &args, &p, &first).unwrap();
                if result["status"] != "running" {
                    return result;
                }
                std::thread::sleep(std::time::Duration::from_millis(20))
            }
            panic!("本地检查队列未结束")
        };
        let report = wait();
        assert_eq!(report["status"], "needs_review");
        assert_eq!(report["items"][9]["status"], "failed");
        assert_eq!(report["items"][19]["status"], "succeeded");
        assert_eq!(report["items"][43]["status"], "failed");
        assert_eq!(report["items"][79]["status"], "succeeded");
        let status = handle("queue.status", &batch_id, &p, &first).unwrap();
        assert_eq!(status["items"].as_array().unwrap().len(), 20);
        assert_eq!(status["items"][19]["done"], json!(["sources"]));
        // 模拟客户端超时后进程退出，只有落盘的检查点可用。
        let state = ws::root(&first)
            .join("queue")
            .join(job["id"].as_str().unwrap())
            .join("queue.json");
        let mut interrupted: Queue = ws::read(&state).unwrap();
        interrupted.status = "running".into();
        interrupted.items[79].status = "running".into();
        interrupted.items[79].done.clear();
        ws::write(&state, &interrupted).unwrap();
        let reopened = load_project(&first).unwrap();
        let restored = handle("queue.status", &args, &reopened, &first).unwrap();
        assert_eq!(restored["status"], "interrupted");
        assert_eq!(restored["items"][79]["done"], json!(["sources"]));
        let stopped = handle("queue.cancel", &args, &p, &first).unwrap();
        assert_eq!(stopped["status"], "cancelled");
        assert_eq!(stopped["items"][0]["status"], "succeeded");
        assert_eq!(stopped["items"][79]["done"], json!(["sources"]));
        handle("queue.resume", &args, &p, &first).unwrap();
        let next = wait();
        assert_eq!(next["items"][0]["done"], json!(["sources"]));
        fs::write(&media, b"change").unwrap();
        handle("queue.resume", &args, &p, &first).unwrap();
        assert_ne!(wait()["items"][0]["status"], "succeeded");
    }
}
