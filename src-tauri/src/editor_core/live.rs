//! 工程级 `live_pointer.json` 原子读写、T0→T1→T2 状态机、僵尸任务自愈与预览缓存 LRU 淘汰。
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::model::{now_iso, EditorError};
use super::rpc::project_work_dir;

pub const LIVE_POINTER_SCHEMA_VERSION: u32 = 1;
pub const MAX_LIVE_VERSIONS: usize = 8;
pub const JOB_STALE_TIMEOUT_SECS: i64 = 90;
pub const DEFAULT_PREVIEW_CACHE_MAX_BYTES: u64 = 500 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LivePhase {
    Preparing,
    ReviewReady,
    Finalized,
}

impl Default for LivePhase {
    fn default() -> Self {
        Self::Preparing
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveAuditStatus {
    Auditing,
    Passed,
    IssuesFound,
}

impl Default for LiveAuditStatus {
    fn default() -> Self {
        Self::Auditing
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveJobState {
    pub job_id: String,
    pub label: String,
    pub stage: String,
    pub progress_pct: u8,
    pub owner_pid: u32,
    pub started_at: String,
    pub heartbeat_at: String,
    #[serde(default)]
    pub stale: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveVersionEntry {
    pub version_id: String,
    pub label: String,
    pub revision: u64,
    pub kind: String,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveFocusHint {
    pub start_ms: u64,
    pub end_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LivePointer {
    pub schema_version: u32,
    pub pointer_id: String,
    pub project_path: String,
    pub project_id: String,
    pub active_revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_artifact_id: Option<String>,
    pub phase: LivePhase,
    pub audit_status: LiveAuditStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_job: Option<LiveJobState>,
    #[serde(default)]
    pub versions: Vec<LiveVersionEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus_hint: Option<LiveFocusHint>,
    pub updated_at: String,
}

pub fn live_pointer_path_for(project_path: &Path) -> PathBuf {
    project_work_dir(project_path).join("live_pointer.json")
}

pub fn preview_cache_dir_for(project_path: &Path) -> PathBuf {
    project_work_dir(project_path).join("previews")
}

fn new_default_pointer(project_path: &Path, project_id: &str, active_revision: u64) -> LivePointer {
    let now = now_iso();
    LivePointer {
        schema_version: LIVE_POINTER_SCHEMA_VERSION,
        pointer_id: format!("ptr_{}", Uuid::new_v4().simple()),
        project_path: dunce::simplified(project_path).display().to_string(),
        project_id: project_id.to_string(),
        active_revision,
        delivery_artifact_id: None,
        phase: LivePhase::Preparing,
        audit_status: LiveAuditStatus::Auditing,
        current_job: None,
        versions: Vec::new(),
        focus_hint: None,
        updated_at: now,
    }
}

fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    if pid == std::process::id() {
        return true;
    }
    #[cfg(unix)]
    {
        extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        // sig == 0 仅探测进程存在与权限，不发送实际信号。
        let rc = unsafe { kill(pid as i32, 0) };
        if rc == 0 {
            return true;
        }
        return std::io::Error::last_os_error().raw_os_error() == Some(1);
    }
    #[cfg(windows)]
    {
        // Windows 侧主要依赖 90 秒心跳超时判定僵尸任务，避免额外进程句柄权限依赖。
        true
    }
    #[cfg(not(any(unix, windows)))]
    {
        true
    }
}

fn heartbeat_is_stale(heartbeat_iso: &str, now_secs: i64) -> bool {
    let Ok(dt) = DateTime::parse_from_rfc3339(heartbeat_iso) else {
        return true;
    };
    let hb_secs = dt.with_timezone(&Utc).timestamp();
    now_secs.saturating_sub(hb_secs) > JOB_STALE_TIMEOUT_SECS
}

pub fn apply_zombie_detection(pointer: &mut LivePointer) {
    let now_secs = Utc::now().timestamp();
    if let Some(job) = pointer.current_job.as_mut() {
        if heartbeat_is_stale(&job.heartbeat_at, now_secs) || !is_pid_alive(job.owner_pid) {
            job.stale = true;
        }
    }
}

pub fn read_live_pointer(project_path: &Path) -> Option<LivePointer> {
    let path = live_pointer_path_for(project_path);
    let raw = fs::read_to_string(path).ok()?;
    let mut pointer: LivePointer = serde_json::from_str(&raw).ok()?;
    apply_zombie_detection(&mut pointer);
    Some(pointer)
}

/// 仅复核签收指针。其他任务完成后，同版上一次 MP4 的通过记录不能改变本次任务状态。
pub(crate) fn current_pointer(
    path: &Path,
    project: &super::model::ProjectFile,
    delivery: &serde_json::Value,
) -> Option<LivePointer> {
    let mut ptr = read_live_pointer(path)?;
    if ptr.project_id != project.project_id
        || ptr.active_revision != project.revision
        || Path::new(&ptr.project_path) != dunce::simplified(path)
    {
        return None;
    }
    let bound = ptr.delivery_artifact_id.is_some()
        && ptr.delivery_artifact_id.as_deref() == delivery["artifact_id"].as_str();
    if ptr.audit_status == LiveAuditStatus::Passed || ptr.phase == LivePhase::Finalized || (bound && ptr.current_job.is_none() && delivery["status"]=="passed") {
        let status = if bound && ptr.current_job.is_none() {
            delivery["status"].as_str().unwrap_or("pending")
        } else {
            "stale"
        };
        (ptr.phase, ptr.audit_status) = super::delivery::live_state(status);
    } else if ptr.delivery_artifact_id.is_some() && !bound {
        ptr.phase = LivePhase::ReviewReady;
        ptr.audit_status = LiveAuditStatus::IssuesFound;
    }
    Some(ptr)
}

pub(crate) fn checked_pointer(
    path: &Path,
    project: &super::model::ProjectFile,
) -> Option<LivePointer> {
    current_pointer(path, project, &super::delivery::inspect_at(project,path))
}

pub fn write_live_pointer_atomic(
    project_path: &Path,
    pointer: &LivePointer,
) -> Result<PathBuf, EditorError> {
    let path = live_pointer_path_for(project_path);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| EditorError::io_error(format!("创建实时状态目录失败: {e}")))?;
    }
    let tmp = path.with_extension(format!("json.{}.tmp", Uuid::new_v4().simple()));
    let body = serde_json::to_string_pretty(pointer)
        .map_err(|e| EditorError::io_error(format!("序列化 live_pointer 失败: {e}")))?;
    fs::write(&tmp, body)
        .map_err(|e| EditorError::io_error(format!("写入 live_pointer 临时文件失败: {e}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    }
    fs::rename(&tmp, &path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        EditorError::io_error(format!("原子更新 live_pointer 失败: {e}"))
    })?;
    Ok(path)
}

pub struct LiveProgressUpdate<'a> {
    pub delivery_artifact_id: Option<&'a str>,
    pub phase: Option<LivePhase>,
    pub audit_status: Option<LiveAuditStatus>,
    pub job_id: Option<&'a str>,
    pub label: Option<&'a str>,
    pub stage: Option<&'a str>,
    pub progress_pct: Option<u8>,
    pub owner_pid: Option<u32>,
    pub clear_job: bool,
    pub focus_hint: Option<LiveFocusHint>,
}

pub fn update_live_progress(
    project_path: &Path,
    project_id: &str,
    active_revision: u64,
    update: LiveProgressUpdate<'_>,
) -> Result<LivePointer, EditorError> {
    let mut ptr = read_live_pointer(project_path)
        .filter(|p| p.project_id == project_id && Path::new(&p.project_path) == dunce::simplified(project_path))
        .unwrap_or_else(|| new_default_pointer(project_path, project_id, active_revision));
    let now = now_iso();
    ptr.project_path = dunce::simplified(project_path).display().to_string();
    ptr.project_id = project_id.to_string();
    if ptr.active_revision != active_revision || (update.job_id.is_some() && !update.clear_job) {
        ptr.phase = LivePhase::ReviewReady;
        ptr.audit_status = LiveAuditStatus::Auditing;
    }
    ptr.delivery_artifact_id = update.delivery_artifact_id.map(str::to_owned);
    if ptr.delivery_artifact_id.is_none() && (ptr.audit_status == LiveAuditStatus::Passed || ptr.phase == LivePhase::Finalized) {
        ptr.phase = LivePhase::ReviewReady;
        ptr.audit_status = LiveAuditStatus::Auditing;
    }
    ptr.active_revision = active_revision;
    if update.clear_job && update.job_id.zip(ptr.current_job.as_ref()).is_some_and(|(id, current)| id != current.job_id) {
        return Err(EditorError::invalid_input("后台任务已切换，不能清除新任务进度"));
    }
    if let Some(p) = update.phase {
        ptr.phase = p;
    }
    if let Some(a) = update.audit_status {
        ptr.audit_status = a;
    }
    if let Some(hint) = update.focus_hint {
        ptr.focus_hint = Some(hint);
    }
    if update.clear_job {
        ptr.current_job = None;
    } else if update.job_id.is_some()
        || update.label.is_some()
        || update.stage.is_some()
        || update.progress_pct.is_some()
    {
        let existing = ptr.current_job.take();
        let job_id = update
            .job_id
            .map(ToString::to_string)
            .or_else(|| existing.as_ref().map(|j| j.job_id.clone()))
            .unwrap_or_else(|| format!("job_{}", Uuid::new_v4().simple()));
        let same_job = existing.as_ref().is_some_and(|j| j.job_id == job_id);
        let started_at = if same_job {
            existing
                .as_ref()
                .map(|j| j.started_at.clone())
                .unwrap_or_else(|| now.clone())
        } else {
            now.clone()
        };
        let label = update
            .label
            .map(ToString::to_string)
            .or_else(|| existing.as_ref().filter(|_| same_job).map(|j| j.label.clone()))
            .unwrap_or_else(|| "后台剪辑任务".to_string());
        let stage = update
            .stage
            .map(ToString::to_string)
            .or_else(|| existing.as_ref().filter(|_| same_job).map(|j| j.stage.clone()))
            .unwrap_or_else(|| "running".to_string());
        let progress_pct = update
            .progress_pct
            .or_else(|| existing.as_ref().filter(|_| same_job).map(|j| j.progress_pct))
            .unwrap_or(0)
            .min(100);
        let owner_pid = update
            .owner_pid
            .or_else(|| existing.as_ref().filter(|_| same_job).map(|j| j.owner_pid))
            .unwrap_or_else(std::process::id);
        ptr.current_job = Some(LiveJobState {
            job_id,
            label,
            stage,
            progress_pct,
            owner_pid,
            started_at,
            heartbeat_at: now.clone(),
            stale: false,
        });
    }
    ptr.updated_at = now;
    write_live_pointer_atomic(project_path, &ptr)?;
    Ok(ptr)
}

pub fn publish_live_version(
    project_path: &Path,
    project_id: &str,
    entry: LiveVersionEntry,
    phase: LivePhase,
    audit_status: LiveAuditStatus,
    focus_hint: Option<LiveFocusHint>,
    clear_job: bool,
) -> Result<LivePointer, EditorError> {
    let mut ptr = read_live_pointer(project_path)
        .filter(|p| p.project_id == project_id && Path::new(&p.project_path) == dunce::simplified(project_path))
        .unwrap_or_else(|| new_default_pointer(project_path, project_id, entry.revision));
    let now = now_iso();
    ptr.project_path = dunce::simplified(project_path).display().to_string();
    ptr.project_id = project_id.to_string();
    ptr.active_revision = entry.revision;
    ptr.delivery_artifact_id = matches!(entry.kind.as_str(), "render.mp4" | "render.post_finish")
        .then(|| entry.version_id.clone());
    ptr.phase = phase;
    ptr.audit_status = audit_status;
    if let Some(hint) = focus_hint {
        ptr.focus_hint = Some(hint);
    }
    if clear_job {
        ptr.current_job = None;
    }
    ptr.versions.retain(|v| v.version_id != entry.version_id);
    ptr.versions.push(entry);
    if ptr.versions.len() > MAX_LIVE_VERSIONS {
        let excess = ptr.versions.len() - MAX_LIVE_VERSIONS;
        ptr.versions.drain(0..excess);
    }
    ptr.updated_at = now;
    write_live_pointer_atomic(project_path, &ptr)?;
    if let Err(err) = prune_with_owner(&preview_cache_dir_for(project_path), DEFAULT_PREVIEW_CACHE_MAX_BYTES, Some(project_path)) {
        eprintln!("未回收预览缓存：{}",err.code);
    }
    Ok(ptr)
}

pub fn clear_stale_job(project_path: &Path) -> Result<Option<LivePointer>, EditorError> {
    clear_job(project_path, None)
}

pub(super) fn clear_job_if_current(
    project_path: &Path,
    job_id: &str,
) -> Result<Option<LivePointer>, EditorError> {
    clear_job(project_path, Some(job_id))
}

fn clear_job(
    project_path: &Path,
    job_id: Option<&str>,
) -> Result<Option<LivePointer>, EditorError> {
    let Some(mut ptr) = read_live_pointer(project_path) else {
        return Ok(None);
    };
    if ptr
        .current_job
        .as_ref()
        .is_some_and(|j| job_id.map_or(j.stale, |id| j.job_id == id))
    {
        ptr.current_job = None;
        ptr.updated_at = now_iso();
        write_live_pointer_atomic(project_path, &ptr)?;
    }
    Ok(Some(ptr))
}

/// 按 LRU（优先 accessed，其次 modified）淘汰超出上限的预览 MP4，绝不删除源媒体或工程文件。
pub fn prune_preview_cache_lru(cache_dir: &Path, max_bytes: u64) -> Result<u64, EditorError> {
    let owner = cache_dir
        .parent()
        .filter(|p| p.file_name().is_some_and(|name| name == ".hm_cache"))
        .and_then(Path::parent)
        .map(|p| p.join("project.hmproj.json"));
    prune_with_owner(cache_dir, max_bytes, owner.as_deref())
}

fn prune_with_owner(
    cache_dir: &Path,
    max_bytes: u64,
    owner: Option<&Path>,
) -> Result<u64, EditorError> {
    if !cache_dir.is_dir()
        || cache_dir.is_symlink()
        || cache_dir.parent().is_some_and(Path::is_symlink)
    {
        return Ok(0);
    }
    let mut entries: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
    let mut total: u64 = 0;
    let Ok(rd) = fs::read_dir(cache_dir) else {
        return Ok(0);
    };
    for item in rd.flatten() {
        let path = item.path();
        if !path.is_file() {
            continue;
        }
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if !matches!(ext.as_str(), "mp4" | "mov" | "webm" | "m4v" | "part") {
            continue;
        }
        let Ok(meta) = item.metadata() else {
            continue;
        };
        let len = meta.len();
        let ts = meta
            .accessed()
            .ok()
            .or_else(|| meta.modified().ok())
            .unwrap_or(UNIX_EPOCH);
        total = total.saturating_add(len);
        entries.push((path, len, ts));
    }
    if total <= max_bytes {
        return Ok(0);
    }
    // 只有实际超额时才扫描工程引用。不能让自动淘汰绕开手动清理的保护。
    let mut protected = std::collections::HashSet::new();
    if let Some(path) = owner {
        let Ok(p) = super::model::load_project(path) else {
            return Ok(0);
        };
        protected = super::storage::project_cache_refs(path, &p);
        if path.file_name().is_some_and(|n| n == "project.hmproj.json") {
            if let Some(root) = path
                .parent()
                .and_then(Path::parent)
                .filter(|p| p.file_name().is_some_and(|s| s == "projects"))
            {
                let (other, unknown) =
                    super::storage::collect_other_projects_refs_in(root, path.parent());
                if unknown != 0 {
                    return Ok(0);
                }
                protected.extend(other);
            }
        }
    }
    entries.sort_by_key(|(_, _, ts)| *ts);
    let mut removed: u64 = 0;
    for (path, len, _) in entries {
        if total <= max_bytes {
            break;
        }
        let Ok(canonical) = path.canonicalize() else {
            continue;
        };
        if path.is_symlink() || protected.contains(&canonical) {
            continue;
        }
        if fs::remove_file(&path).is_ok() {
            total = total.saturating_sub(len);
            removed = removed.saturating_add(len);
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_pointer_versions_capped_and_stale_job_detected() {
        let dir = tempfile::tempdir().unwrap();
        let proj_path = dir.path().join("ep01.hmproj.json");
        let mut last = None;
        for rev in 1..=10 {
            last = Some(
                publish_live_version(
                    &proj_path,
                    "p1",
                    LiveVersionEntry {
                        version_id: format!("rev_{rev}"),
                        label: format!("版本 {rev}"),
                        revision: rev,
                        kind: "draft_snapshot".into(),
                        created_at: now_iso(),
                        preview_path: None,
                    },
                    LivePhase::ReviewReady,
                    LiveAuditStatus::Auditing,
                    Some(LiveFocusHint {
                        start_ms: 1000,
                        end_ms: 2000,
                        note_id: None,
                    }),
                    false,
                )
                .unwrap(),
            );
        }
        let ptr = last.unwrap();
        assert_eq!(ptr.versions.len(), MAX_LIVE_VERSIONS);
        assert_eq!(ptr.versions[0].revision, 3);
        assert_eq!(ptr.versions.last().unwrap().revision, 10);

        // Simulate stale heartbeat and dead PID.
        let mut stale_ptr = read_live_pointer(&proj_path).unwrap();
        stale_ptr.current_job = Some(LiveJobState {
            job_id: "j1".into(),
            label: "测试任务".into(),
            stage: "qc".into(),
            progress_pct: 50,
            owner_pid: 999_999,
            started_at: "2020-01-01T00:00:00Z".into(),
            heartbeat_at: "2020-01-01T00:00:00Z".into(),
            stale: false,
        });
        write_live_pointer_atomic(&proj_path, &stale_ptr).unwrap();
        let reloaded = read_live_pointer(&proj_path).unwrap();
        assert!(reloaded.current_job.unwrap().stale);
    }

    #[test]
    fn preview_cache_lru_preserves_shared_input_and_export_history() {
        use super::super::model::{init_project_from_media, save_project_atomic};
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("projects");
        let a = home.join("a/project.hmproj.json");
        let b = home.join("b/project.hmproj.json");
        let cache = preview_cache_dir_for(&a);
        fs::create_dir_all(&cache).unwrap();
        let p = super::super::phase_one::init(root.path());
        save_project_atomic(&a, &p).unwrap();
        let shared = cache.join("used-by-b.mp4");
        let published = cache.join("published.mp4");
        let unused = cache.join("unused.mp4");
        for path in [&shared, &published, &unused] {
            fs::write(path, b"sample").unwrap();
        }
        let mut media = p.source_media[0].clone();
        media.path = shared.display().to_string();
        let other = init_project_from_media(None, media);
        save_project_atomic(&b, &other).unwrap();
        publish_live_version(
            &a,
            &p.project_id,
            LiveVersionEntry {
                version_id: "saved".into(),
                label: "已导出".into(),
                kind: "render.mp4".into(),
                created_at: now_iso(),
                revision: p.revision,
                preview_path: Some(published.display().to_string()),
            },
            LivePhase::ReviewReady,
            LiveAuditStatus::Auditing,
            None,
            false,
        )
        .unwrap();
        assert_eq!(prune_preview_cache_lru(&cache, 0).unwrap(), 6);
        assert!(shared.is_file() && published.is_file() && !unused.exists());
        assert_eq!(
            super::super::storage::clear_project_cache_in(&home, &a)
                .unwrap()
                .freed_bytes,
            0
        );
        fs::write(&b, b"invalid").unwrap();
        fs::write(&unused, b"new").unwrap();
        assert_eq!(prune_preview_cache_lru(&cache, 0).unwrap(), 0);
        assert!(unused.is_file());
    }

    #[test]
    fn preview_cache_lru_prunes_oldest_mp4_only() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("previews");
        fs::create_dir_all(&cache).unwrap();
        let f1 = cache.join("a.mp4");
        let f2 = cache.join("b.mp4");
        let keep_json = cache.join("meta.json");
        fs::write(&f1, vec![1u8; 60]).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(&f2, vec![2u8; 60]).unwrap();
        fs::write(&keep_json, b"{}").unwrap();
        let removed = prune_preview_cache_lru(&cache, 80).unwrap();
        assert_eq!(removed, 60);
        assert!(!f1.exists());
        assert!(f2.exists());
        assert!(keep_json.exists());
    }
}
