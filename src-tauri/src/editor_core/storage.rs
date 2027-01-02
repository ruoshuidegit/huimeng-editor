use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use super::model::{editor_data_root, load_project, EditOp, EditorError, ProjectFile};

pub const DEFAULT_GC_MIN_AGE: Duration = Duration::from_secs(600);

const CLEANABLE_CACHE_DIR_NAMES: &[&str] = &[
    "previews",
    "render_overlays",
    "post_finish_overlays",
    "sep_tmp",
    "stems_tmp",
    "clips_zip_tmp",
    "contact_sheets",
];

const STALE_TEMP_DIR_NAMES: &[&str] = &[
    "sep_tmp",
    "stems_tmp",
    "clips_zip_tmp",
    "render_overlays",
    "post_finish_overlays",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportArtifactWarning {
    pub name: String,
    pub path: String,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectDeletePlan {
    pub project_path: String,
    pub project_dir: String,
    pub project_name: String,
    pub project_dir_bytes: u64,
    pub project_cache_bytes: u64,
    pub exclusive_cloud_cache_bytes: u64,
    pub exclusive_cloud_cache_file_count: usize,
    pub shared_cloud_cache_file_count: usize,
    pub has_local_external_media: bool,
    pub in_dir_exports: Vec<ExportArtifactWarning>,
    pub unreadable_sibling_projects: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectDeleteOutcome {
    pub deleted_project_path: String,
    pub deleted_dir: String,
    pub freed_project_bytes: u64,
    pub freed_cloud_cache_bytes: u64,
    pub deleted_cloud_cache_files: usize,
    pub total_freed_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheClearOutcome {
    pub project_path: String,
    pub freed_bytes: u64,
    pub removed_entries: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GcOutcome {
    pub freed_bytes: u64,
    pub removed_entries: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageOverview {
    #[serde(default)]
    pub projects_snapshot: String,
    pub data_root: String,
    pub total_bytes: u64,
    pub projects_total_bytes: u64,
    pub projects_cache_bytes: u64,
    pub projects_count: usize,
    pub cloud_cache_total_bytes: u64,
    pub cloud_cache_orphan_bytes: u64,
    pub cloud_cache_orphan_files: usize,
    pub scoring_jobs_total_bytes: u64,
    pub scoring_jobs_orphan_bytes: u64,
    pub scoring_jobs_orphan_files: usize,
    pub toolbox_total_bytes: u64,
    pub toolbox_cleanable_bytes: u64,
    pub samples_total_bytes: u64,
    pub unreadable_projects: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StorageCleanupRequest {
    #[serde(default)]
    pub clear_project_caches: bool,
    #[serde(default)]
    pub clear_orphan_cloud_cache: bool,
    #[serde(default)]
    pub clear_orphan_scoring_jobs: bool,
    #[serde(default)]
    pub clear_toolbox_outputs: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageCleanupOutcome {
    pub freed_bytes: u64,
    pub removed_entries: usize,
    pub overview: StorageOverview,
}

pub(crate) fn canonical_or_clean(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| dunce::simplified(path).to_path_buf())
}

pub(crate) fn is_strictly_within(root: &Path, candidate: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(candidate) else {
        return false;
    };
    if meta.file_type().is_symlink() {
        return false;
    }
    let Ok(canon_root) = fs::canonicalize(root) else {
        return false;
    };
    let Ok(canon_cand) = fs::canonicalize(candidate) else {
        return false;
    };
    canon_cand != canon_root && canon_cand.starts_with(&canon_root)
}

pub(crate) fn dir_size_bytes(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.file_type().is_symlink() {
        return 0;
    }
    if meta.is_file() {
        return meta.len();
    }
    if !meta.is_dir() {
        return 0;
    }
    let mut total: u64 = 0;
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    for entry in entries.flatten() {
        total = total.saturating_add(dir_size_bytes(&entry.path()));
    }
    total
}

fn push_raw_path<'a>(set: &mut HashSet<&'a str>, raw: &'a str) {
    let trimmed = raw.trim();
    if !trimmed.is_empty() {
        set.insert(trimmed);
    }
}

pub fn collect_project_referenced_paths(project: &ProjectFile) -> HashSet<PathBuf> {
    let mut raw_paths: HashSet<&str> = HashSet::new();
    // 无损定格静帧在撤销、重做及当前工程中都属于素材，不能当作缓存覆盖。
    let snapshots=project.undo_stack.iter().chain(&project.redo_stack).map(|s|&s.edits);
    for edits in std::iter::once(&project.workspace.edits).chain(snapshots){
        for origin in edits.picture.values(){
            if let Some(file)=origin.still.as_deref().and_then(Path::to_str){push_raw_path(&mut raw_paths,file);}
        }
    }
    for media in &project.source_media {
        push_raw_path(&mut raw_paths, &media.path);
        if let Some(preview) = &media.preview {
            if let Some(poster) = &preview.poster_path {
                push_raw_path(&mut raw_paths, poster);
            }
            if let Some(filmstrip) = &preview.filmstrip_path {
                push_raw_path(&mut raw_paths, filmstrip);
            }
        }
    }
    for clip in &project.audio_clips {
        push_raw_path(&mut raw_paths, &clip.path);
    }
    if let Some(ending) = &project.ending_preset {
        if let Some(sfx) = &ending.ending_sfx_path {
            push_raw_path(&mut raw_paths, sfx);
        }
    }
    for ch in &project.cloud_characters {
        if let Some(portrait) = &ch.portrait_path {
            push_raw_path(&mut raw_paths, portrait);
        }
    }
    if let Some(score_plan) = &project.score_plan {
        for cue in &score_plan.cues {
            if let Some(bed) = &cue.local_bed_path {
                push_raw_path(&mut raw_paths, bed);
            }
            if let Some(music) = &cue.local_music_path {
                push_raw_path(&mut raw_paths, music);
            }
        }
    }
    for draft in &project.pending_drafts {
        for op in &draft.ops {
            if let EditOp::AddAudioClip { path, .. } = op {
                push_raw_path(&mut raw_paths, path);
            }
        }
    }
    for snap in project.undo_stack.iter().chain(project.redo_stack.iter()) {
        if let Some(state)=&snap.source_state {
            for media in &state.media { push_raw_path(&mut raw_paths,&media.path); }
            for ch in &state.characters { if let Some(path)=&ch.portrait_path{push_raw_path(&mut raw_paths,path);} }
        }
        for clip in &snap.audio_clips {
            push_raw_path(&mut raw_paths, &clip.path);
        }
        if let Some(ending) = &snap.ending_preset {
            if let Some(sfx) = &ending.ending_sfx_path {
                push_raw_path(&mut raw_paths, sfx);
            }
        }
        if let Some(score_plan) = &snap.score_plan {
            for cue in &score_plan.cues {
                if let Some(bed) = &cue.local_bed_path {
                    push_raw_path(&mut raw_paths, bed);
                }
                if let Some(music) = &cue.local_music_path {
                    push_raw_path(&mut raw_paths, music);
                }
            }
        }
    }
    let mut refs = HashSet::with_capacity(raw_paths.len());
    for raw in raw_paths {
        if let Ok(canon) = fs::canonicalize(Path::new(raw)) {
            refs.insert(canon);
        }
    }
    refs
}

// 清缓存时同时保护成片。导出冲突检查仍只看工程输入，允许返修后写回原成片路径。
pub(super) fn cache_protected_paths(project: &ProjectFile) -> HashSet<PathBuf> {
    let mut paths = collect_project_referenced_paths(project);
    for path in [
        project.last_delivery.as_ref().map(|v| &v.output_path),
        project.last_render.as_ref().map(|v| &v.output_path),
        project.last_stems_export.as_ref().map(|v| &v.zip_path),
        project.last_clips_zip_export.as_ref().map(|v| &v.zip_path),
        project.last_jianying_export.as_ref().map(|v| &v.draft_dir),
    ]
    .into_iter()
    .flatten()
    {
        if let Ok(file) = fs::canonicalize(path) {
            paths.insert(file);
        }
    }
    paths
}

// 最近的导出版本仍可从工作台回看。只保护已发布的文件，不把它们加入导出输入冲突检查。
pub(super) fn project_cache_refs(path: &Path, project: &ProjectFile) -> HashSet<PathBuf> {
    let mut refs = cache_protected_paths(project);
    if let Some(pointer) =
        super::live::read_live_pointer(path).filter(|ptr| ptr.project_id == project.project_id)
    {
        for entry in pointer.versions {
            if matches!(entry.kind.as_str(), "render.mp4" | "render.post_finish") {
                if let Some(file) = entry.preview_path.and_then(|p| fs::canonicalize(p).ok()) {
                    refs.insert(file);
                }
            }
        }
    }
    refs
}

pub fn collect_other_projects_refs_in(
    projects_root: &Path,
    exclude_dir: Option<&Path>,
) -> (HashSet<PathBuf>, usize) {
    let (refs, unreadable, _) = scan_project_references(projects_root, exclude_dir);
    (refs, unreadable)
}

fn scan_project_references(
    projects_root: &Path,
    exclude_dir: Option<&Path>,
) -> (
    HashSet<PathBuf>,
    usize,
    std::collections::BTreeMap<PathBuf, String>,
) {
    scan_with_projects(projects_root, exclude_dir, |_, _, _| {})
}

// 列表、清理统计和清理执行使用同一批工程收集引用，避免在两轮读取之间混入迁移结果。
pub(super) fn scan_with_projects(
    projects_root: &Path,
    exclude_dir: Option<&Path>,
    mut visit: impl FnMut(&Path, &ProjectFile, &HashSet<PathBuf>),
) -> (
    HashSet<PathBuf>,
    usize,
    std::collections::BTreeMap<PathBuf, String>,
) {
    let mut snapshots = std::collections::BTreeMap::new();
    let mut refs = HashSet::new();
    let mut unreadable_count = 0usize;
    let entries = match fs::read_dir(projects_root) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return (refs, 0, snapshots),
        Err(_) => return (refs, 1, snapshots),
    };
    let excluded = exclude_dir.map(canonical_or_clean);
    for entry in entries {
        let Ok(entry) = entry else {
            unreadable_count += 1;
            continue;
        };
        if entry.file_name().to_string_lossy().starts_with(".hm-copy-") {
            continue;
        }
        let dir = entry.path();
        let Ok(meta) = fs::symlink_metadata(&dir) else {
            unreadable_count += 1;
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        if let Some(ref ex) = excluded {
            if canonical_or_clean(&dir) == *ex {
                continue;
            }
        }
        let candidate = dir.join("project.hmproj.json");
        match fs::symlink_metadata(&candidate) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Ok(meta) if meta.is_file() => {}
            _ => {
                unreadable_count += 1;
                continue;
            }
        }
        match load_project(&candidate) {
            Ok(proj) => {
                if let Ok(id) = super::projects::snapshot_id(&candidate, &proj) {
                    let local = project_cache_refs(&candidate, &proj);
                    visit(&candidate, &proj, &local);
                    snapshots.insert(candidate, id);
                    refs.extend(local);
                } else {
                    unreadable_count += 1;
                }
            }
            Err(_) => unreadable_count += 1,
        }
    }
    (refs, unreadable_count, snapshots)
}

fn dir_contains_any_ref(dir: &Path, refs: &HashSet<PathBuf>) -> bool {
    if refs.is_empty() {
        return false;
    }
    let Ok(canon_dir) = fs::canonicalize(dir) else {
        return false;
    };
    refs.iter().any(|r| r.starts_with(&canon_dir))
}

fn is_cleanable_cache_dir_name(name: &str) -> bool {
    name.starts_with("render-")
        || name.starts_with("preview-a1-")
        || name.starts_with("mrx_local_")
        || CLEANABLE_CACHE_DIR_NAMES.contains(&name)
}

fn is_stale_temp_dir_name(name: &str) -> bool {
    name.starts_with("preview-a1-")
        || name.starts_with("mrx_local_")
        || STALE_TEMP_DIR_NAMES.contains(&name)
}

fn is_cleanable_cache_file_name(name: &str) -> bool {
    name == "asr_audio_16k.mp3" || name.ends_with(".part") || name.ends_with(".tmp")
}

pub fn inspect_project_cache_targets_with_refs(
    project_dir: &Path,
    refs: &HashSet<PathBuf>,
) -> (Vec<PathBuf>, u64) {
    let cache_dir = project_dir.join(".hm_cache");
    let Ok(cache_meta) = fs::symlink_metadata(&cache_dir) else {
        return (Vec::new(), 0);
    };
    if cache_meta.file_type().is_symlink() || !cache_meta.is_dir() {
        return (Vec::new(), 0);
    }
    let Ok(entries) = fs::read_dir(&cache_dir) else {
        return (Vec::new(), 0);
    };
    let mut targets = Vec::new();
    let mut total_bytes = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if matches!(name.as_str(), "live_pointer.json" | "dubbing" | "detached" | "preview") {
            continue;
        }
        if meta.is_dir() {
            // 当前成片仍依赖校验时钟，封存前不能将其列为普通临时目录。
            if name.starts_with("render-") && path.join("receipt.json").is_file()
                && path.join("clock.mov").is_file(){continue}
            if !is_cleanable_cache_dir_name(&name) {
                continue;
            }
            if dir_contains_any_ref(&path, refs) {
                continue;
            }
            total_bytes = total_bytes.saturating_add(dir_size_bytes(&path));
            targets.push(path);
        } else if meta.is_file() {
            if !is_cleanable_cache_file_name(&name) {
                continue;
            }
            if fs::canonicalize(&path).is_ok_and(|c| refs.contains(&c)) {
                continue;
            }
            total_bytes = total_bytes.saturating_add(meta.len());
            targets.push(path);
        }
    }
    targets.sort();
    (targets, total_bytes)
}

pub fn inspect_project_cache_targets(
    project_dir: &Path,
    project: Option<&ProjectFile>,
) -> (Vec<PathBuf>, u64) {
    let refs = project
        .map(cache_protected_paths)
        .unwrap_or_default();
    inspect_project_cache_targets_with_refs(project_dir, &refs)
}

pub fn project_cache_bytes(project_dir: &Path, project: &ProjectFile) -> u64 {
    inspect_project_cache_targets(project_dir, Some(project)).1
}

pub fn inspect_in_dir_exports(project_dir: &Path) -> Vec<ExportArtifactWarning> {
    let Ok(entries) = fs::read_dir(project_dir) else {
        return Vec::new();
    };
    let mut items = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.')
            || matches!(
                name.as_str(),
                "project.hmproj.json" | "project.hmproj.json.tmp" | ".hm_cache"
            )
        {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        let size_bytes = dir_size_bytes(&path);
        items.push(ExportArtifactWarning {
            name,
            path: dunce::simplified(&path).display().to_string(),
            size_bytes,
        });
    }
    items.sort_by(|a, b| b.size_bytes.cmp(&a.size_bytes).then_with(|| a.name.cmp(&b.name)));
    items
}

pub fn project_cloud_cache_bytes_with_refs_in(
    data_root: &Path,
    refs: &HashSet<PathBuf>,
) -> u64 {
    let Ok(canon_cloud) = fs::canonicalize(data_root.join("cloud-cache")) else {
        return 0;
    };
    let mut total = 0u64;
    for path in refs {
        if path == &canon_cloud || !path.starts_with(&canon_cloud) {
            continue;
        }
        if let Ok(meta) = fs::symlink_metadata(path) {
            if !meta.file_type().is_symlink() && meta.is_file() {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

pub fn project_cloud_cache_bytes_with_refs(refs: &HashSet<PathBuf>) -> u64 {
    let Ok(root) = editor_data_root() else {
        return 0;
    };
    project_cloud_cache_bytes_with_refs_in(&root, refs)
}

pub fn project_cloud_cache_bytes_in(data_root: &Path, project: &ProjectFile) -> u64 {
    let refs = collect_project_referenced_paths(project);
    project_cloud_cache_bytes_with_refs_in(data_root, &refs)
}

pub fn project_cloud_cache_bytes(project: &ProjectFile) -> u64 {
    let Ok(root) = editor_data_root() else {
        return 0;
    };
    project_cloud_cache_bytes_in(&root, project)
}

fn validate_managed_project_dir(
    projects_root: &Path,
    project_path: &Path,
) -> Result<(PathBuf, PathBuf), EditorError> {
    if project_path.file_name().and_then(|s| s.to_str()) != Some("project.hmproj.json") {
        return Err(EditorError::invalid_input(
            "安全保护：只能操作托管的 project.hmproj.json 工程文件",
        ));
    }
    if !projects_root.is_dir() {
        return Err(EditorError::not_found("本地工程根目录不存在"));
    }
    let Some(project_dir) = project_path.parent() else {
        return Err(EditorError::invalid_input("无效的工程目录路径"));
    };
    if !project_dir.is_dir() {
        return Err(EditorError::not_found("目标工程目录不存在"));
    }
    if !project_path.is_file() || project_path.is_symlink() {
        return Err(super::workspace::conflict());
    }
    let dir_meta = fs::symlink_metadata(project_dir)
        .map_err(|err| EditorError::io_error(format!("校验目标工程目录失败: {err}")))?;
    if dir_meta.file_type().is_symlink() {
        return Err(EditorError::new(
            "FORBIDDEN_PATH",
            403,
            "安全保护：拒绝操作符号链接工程目录",
        ));
    }
    let canon_root = fs::canonicalize(projects_root)
        .map_err(|err| EditorError::io_error(format!("校验工程根目录失败: {err}")))?;
    let canon_dir = fs::canonicalize(project_dir)
        .map_err(|err| EditorError::io_error(format!("校验目标工程目录失败: {err}")))?;
    if canon_dir.parent() != Some(canon_root.as_path()) {
        return Err(EditorError::new(
            "FORBIDDEN_PATH",
            403,
            "安全保护：仅允许管理本地托管目录（~/.huimeng/editor/projects）内的直属工程，且绝不删除原始视频",
        ));
    }
    Ok((canon_dir, canon_root))
}

fn partition_cloud_cache_refs(
    data_root: &Path,
    project: &ProjectFile,
    other_refs: &HashSet<PathBuf>,
    unreadable_siblings: usize,
) -> (Vec<(PathBuf, u64)>, usize) {
    let Ok(canon_cloud) = fs::canonicalize(data_root.join("cloud-cache")) else {
        return (Vec::new(), 0);
    };
    let refs = collect_project_referenced_paths(project);
    let mut exclusive = Vec::new();
    let mut shared_count = 0usize;
    for path in refs {
        if path == canon_cloud || !path.starts_with(&canon_cloud) {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        if other_refs.contains(&path) {
            shared_count += 1;
        } else if unreadable_siblings == 0 {
            exclusive.push((path, meta.len()));
        } else {
            // 存在无法读取的兄弟工程时保守跳过，避免误删可能被其引用的缓存素材。
            shared_count += 1;
        }
    }
    exclusive.sort_by(|a, b| a.0.cmp(&b.0));
    (exclusive, shared_count)
}

fn detect_local_external_media(data_root: &Path, project_dir: &Path, project: &ProjectFile) -> bool {
    let cloud_root = canonical_or_clean(&data_root.join("cloud-cache"));
    let proj_dir_canon = canonical_or_clean(project_dir);
    project.source_media.iter().any(|media| {
        let trimmed = media.path.trim();
        if trimmed.is_empty() {
            return false;
        }
        let path = canonical_or_clean(Path::new(trimmed));
        !path.starts_with(&cloud_root) && !path.starts_with(&proj_dir_canon)
    })
}

pub fn inspect_project_delete_in(
    data_root: &Path,
    project_path: &Path,
) -> Result<ProjectDeletePlan, EditorError> {
    let projects_root = data_root.join("projects");
    let (canon_dir, canon_projects_root) =
        validate_managed_project_dir(&projects_root, project_path)?;
    let loaded = load_project(project_path).ok();
    let project_name = loaded
        .as_ref()
        .map(|p| p.name.clone())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| {
            canon_dir
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("未命名工程")
                .to_string()
        });
    let project_dir_bytes = dir_size_bytes(&canon_dir);
    let (other_refs, unreadable_sibling_projects) =
        collect_other_projects_refs_in(&canon_projects_root, Some(&canon_dir));
    let project_cache_bytes = loaded
        .as_ref()
        .filter(|_| unreadable_sibling_projects == 0)
        .map_or(0, |project| {
            let mut refs = project_cache_refs(project_path, project);
            refs.extend(
                other_refs
                    .iter()
                    .filter(|p| p.starts_with(&canon_dir))
                    .cloned(),
            );
            inspect_project_cache_targets_with_refs(&canon_dir, &refs).1
        });
    let (exclusive_files, shared_cloud_cache_file_count) = loaded
        .as_ref()
        .map(|p| partition_cloud_cache_refs(data_root, p, &other_refs, unreadable_sibling_projects))
        .unwrap_or_default();
    let exclusive_cloud_cache_bytes = exclusive_files
        .iter()
        .fold(0u64, |acc, (_, sz)| acc.saturating_add(*sz));
    let exclusive_cloud_cache_file_count = exclusive_files.len();
    let has_local_external_media = match loaded.as_ref() {
        Some(p) => {
            detect_local_external_media(data_root, &canon_dir, p)
                || (p.cloud_binding.is_none() && p.source_media.is_empty())
        }
        None => true,
    };
    let in_dir_exports = inspect_in_dir_exports(&canon_dir);

    Ok(ProjectDeletePlan {
        project_path: dunce::simplified(project_path).display().to_string(),
        project_dir: dunce::simplified(&canon_dir).display().to_string(),
        project_name,
        project_dir_bytes,
        project_cache_bytes,
        exclusive_cloud_cache_bytes,
        exclusive_cloud_cache_file_count,
        shared_cloud_cache_file_count,
        has_local_external_media,
        in_dir_exports,
        unreadable_sibling_projects,
    })
}

pub fn inspect_project_delete(project_path: &Path) -> Result<ProjectDeletePlan, EditorError> {
    let root = editor_data_root()?;
    inspect_project_delete_in(&root, project_path)
}

fn prune_empty_ancestors(start_dir: &Path, stop_root: &Path) {
    let Ok(canon_stop) = fs::canonicalize(stop_root) else {
        return;
    };
    let mut current = start_dir.to_path_buf();
    loop {
        let Ok(canon_cur) = fs::canonicalize(&current) else {
            break;
        };
        if canon_cur == canon_stop || !canon_cur.starts_with(&canon_stop) {
            break;
        }
        let Ok(entries) = fs::read_dir(&canon_cur) else {
            break;
        };
        let mut names = Vec::new();
        for entry in entries.flatten() {
            names.push((entry.file_name().to_string_lossy().to_string(), entry.path()));
        }
        if names.len() == 1 && names[0].0 == ".DS_Store" {
            let _ = fs::remove_file(&names[0].1);
            names.clear();
        }
        if !names.is_empty() {
            break;
        }
        if fs::remove_dir(&canon_cur).is_err() {
            break;
        }
        let Some(parent) = canon_cur.parent() else {
            break;
        };
        current = parent.to_path_buf();
    }
}

pub fn delete_project_with_options_in(
    data_root: &Path,
    project_path: &Path,
    delete_exclusive_cloud_cache: bool,
) -> Result<ProjectDeleteOutcome, EditorError> {
    delete_checked_in(data_root, project_path, delete_exclusive_cloud_cache, None)
}

pub(crate) fn delete_checked_in(
    data_root: &Path,
    project_path: &Path,
    delete_exclusive_cloud_cache: bool,
    expected: Option<(&str, &ProjectDeletePlan)>,
) -> Result<ProjectDeleteOutcome, EditorError> {
    let projects_root = data_root.join("projects");
    let (canon_dir, canon_projects_root) =
        validate_managed_project_dir(&projects_root, project_path)?;
    if let Some((id, plan)) = expected {
        super::projects::load_selection(project_path, Some(id))?;
        let latest = inspect_project_delete_in(data_root, project_path)?;
        if super::workspace::digest(&latest)? != super::workspace::digest(plan)? {
            return Err(EditorError::invalid_input(
                "目录或占用已变化，请重新核对删除范围",
            ));
        }
    }
    let freed_project_bytes = dir_size_bytes(&canon_dir);
    let (other_refs, unreadable_siblings) =
        collect_other_projects_refs_in(&canon_projects_root, Some(&canon_dir));
    if dir_contains_any_ref(&canon_dir, &other_refs) {
        return Err(EditorError::invalid_input(
            "其他工程仍在引用此目录中的素材，请先重连素材后再删除",
        ));
    }

    let exclusive_files = if delete_exclusive_cloud_cache {
        if let Ok(loaded) = load_project(project_path) {
            if unreadable_siblings == 0 {
                partition_cloud_cache_refs(data_root, &loaded, &other_refs, 0).0
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };

    if let Some((id, _)) = expected {
        super::projects::load_selection(project_path, Some(id))?;
    }
    fs::remove_dir_all(&canon_dir)
        .map_err(|err| EditorError::io_error(format!("删除工程目录失败: {err}")))?;

    let cloud_cache_root = data_root.join("cloud-cache");
    let mut freed_cloud_cache_bytes = 0u64;
    let mut deleted_cloud_cache_files = 0usize;
    if !exclusive_files.is_empty() && cloud_cache_root.is_dir() {
        for (file, sz) in exclusive_files {
            if !is_strictly_within(&cloud_cache_root, &file) {
                continue;
            }
            if fs::remove_file(&file).is_ok() {
                freed_cloud_cache_bytes = freed_cloud_cache_bytes.saturating_add(sz);
                deleted_cloud_cache_files += 1;
                if let Some(parent) = file.parent() {
                    prune_empty_ancestors(parent, &cloud_cache_root);
                }
            }
        }
    }

    Ok(ProjectDeleteOutcome {
        deleted_project_path: dunce::simplified(project_path).display().to_string(),
        deleted_dir: dunce::simplified(&canon_dir).display().to_string(),
        freed_project_bytes,
        freed_cloud_cache_bytes,
        deleted_cloud_cache_files,
        total_freed_bytes: freed_project_bytes.saturating_add(freed_cloud_cache_bytes),
    })
}

pub fn delete_project_with_options(
    project_path: &Path,
    delete_exclusive_cloud_cache: bool,
) -> Result<ProjectDeleteOutcome, EditorError> {
    let root = editor_data_root()?;
    delete_project_with_options_in(&root, project_path, delete_exclusive_cloud_cache)
}

fn remove_path_checked(root: &Path, target: &Path) -> u64 {
    if !is_strictly_within(root, target) {
        return 0;
    }
    let size = dir_size_bytes(target);
    let Ok(meta) = fs::symlink_metadata(target) else {
        return 0;
    };
    let res = if meta.is_dir() {
        fs::remove_dir_all(target)
    } else if meta.is_file() {
        fs::remove_file(target)
    } else {
        return 0;
    };
    if res.is_ok() {
        size
    } else {
        0
    }
}

pub fn clear_project_cache_in(
    projects_root: &Path,
    project_path: &Path,
) -> Result<CacheClearOutcome, EditorError> {
    clear_checked_in(projects_root, project_path, None, None)
}

pub(crate) fn clear_checked_in(
    projects_root: &Path,
    project_path: &Path,
    expected: Option<&str>,
    shared: Option<&HashSet<PathBuf>>,
) -> Result<CacheClearOutcome, EditorError> {
    let (canon_dir, _) = validate_managed_project_dir(projects_root, project_path)?;
    let _lock = super::workspace::lock(&super::workspace::root(project_path).join("write.lock"))?;
    let project = super::projects::load_selection(project_path, expected)?;
    let cache_dir = canon_dir.join(".hm_cache");
    let mut refs = project_cache_refs(project_path, &project);
    if let Some(all) = shared {
        refs.extend(all.iter().filter(|f| f.starts_with(&canon_dir)).cloned());
    }
    // 批量扫描完成后，另一个工程可能刚开始引用本目录。只为确有候选的工程重新核实。
    let candidates = inspect_project_cache_targets_with_refs(&canon_dir, &refs).0;
    let _cache_lock = if !candidates.is_empty() {
        Some(super::workspace::try_cache_lock(&cache_dir)?)
    } else {
        None
    };
    if shared.is_none() || !candidates.is_empty() {
        let (others, unreadable) = collect_other_projects_refs_in(projects_root, Some(&canon_dir));
        if unreadable > 0 {
            return Err(EditorError::invalid_input(
                "其他工程无法读取，暂不能核实缓存引用，请检查后重试",
            ));
        }
        refs.extend(others);
    }
    // 只缩小先前扫描范围，扫描期间新建的缓存留给下次操作。
    let targets = if candidates.is_empty() {
        Vec::new()
    } else {
        inspect_project_cache_targets_with_refs(&canon_dir, &refs)
            .0
            .into_iter()
            .filter(|target| candidates.binary_search(target).is_ok())
            .collect()
    };
    super::workspace::check_base(project_path, &project)?;
    let mut freed_bytes = 0u64;
    let mut removed_entries = 0usize;
    for target in targets {
        if cache_dir.is_symlink()
            || project_path.is_symlink()
            || project_path.parent().is_some_and(Path::is_symlink)
        {
            return Err(super::workspace::conflict());
        }
        let removed = remove_path_checked(&cache_dir, &target);
        if removed == 0 && target.try_exists().map_err(super::workspace::io_error)? {
            return Err(EditorError::io_error(
                "部分缓存仍在使用或无法清理，请刷新后重试",
            ));
        }
        if removed > 0 || !target.exists() {
            freed_bytes = freed_bytes.saturating_add(removed);
            removed_entries += 1;
        }
    }
    Ok(CacheClearOutcome {
        project_path: dunce::simplified(project_path).display().to_string(),
        freed_bytes,
        removed_entries,
    })
}

pub fn clear_project_cache(project_path: &Path) -> Result<CacheClearOutcome, EditorError> {
    let projects_root = editor_data_root()?.join("projects");
    clear_project_cache_in(&projects_root, project_path)
}

fn metadata_older_than(meta: &fs::Metadata, now: SystemTime, min_age: Duration) -> bool {
    meta.modified()
        .ok()
        .and_then(|mtime| now.duration_since(mtime).ok())
        .is_some_and(|age| age >= min_age)
}

fn is_dir_older_than(dir: &Path, min_age: Duration) -> bool {
    if min_age.is_zero() {
        return true;
    }
    let now = SystemTime::now();
    let Ok(dir_meta) = fs::symlink_metadata(dir) else {
        return false;
    };
    if !metadata_older_than(&dir_meta, now, min_age) {
        return false;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for entry in entries {
        let Ok(entry) = entry else {
            return false;
        };
        let Ok(meta) = fs::symlink_metadata(entry.path()) else {
            return false;
        };
        if !metadata_older_than(&meta, now, min_age) {
            return false;
        }
    }
    true
}

pub fn gc_stale_temp_dirs_with_age_in(data_root: &Path, min_age: Duration) -> GcOutcome {
    let mut outcome = GcOutcome::default();
    let projects_root = data_root.join("projects");
    let (refs, unreadable) = collect_other_projects_refs_in(&projects_root, None);
    if unreadable != 0 { return outcome; }
    let Ok(proj_entries) = fs::read_dir(&projects_root) else {
        return outcome;
    };
    for proj_entry in proj_entries.flatten() {
        let proj_dir = proj_entry.path();
        if proj_entry.file_name().to_string_lossy().starts_with(".hm-copy-") { continue; }
        let Ok(proj_meta) = fs::symlink_metadata(&proj_dir) else {
            continue;
        };
        if proj_meta.file_type().is_symlink() || !proj_meta.is_dir() {
            continue;
        }
        let proj_file = proj_dir.join("project.hmproj.json");
        if !proj_file.is_file() || proj_file.is_symlink() {
            continue;
        }
        let cache_dir = proj_dir.join(".hm_cache");
        let Ok(cache_meta) = fs::symlink_metadata(&cache_dir) else {
            continue;
        };
        if cache_meta.file_type().is_symlink() || !cache_meta.is_dir() {
            continue;
        }
        let Ok(cache_entries) = fs::read_dir(&cache_dir) else {
            continue;
        };
        let _cache_lock = if cache_dir.join("render.lock").exists() {
            let Ok(lock) = super::workspace::try_cache_lock(&cache_dir) else {continue};
            Some(lock)
        } else {None};
        for cache_entry in cache_entries.flatten() {
            let path = cache_entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() || !meta.is_dir() {
                continue;
            }
            let name = cache_entry.file_name().to_string_lossy().to_string();
            if is_stale_temp_dir_name(&name) {
                if dir_contains_any_ref(&path, &refs) || !is_dir_older_than(&path, min_age) {
                    continue;
                }
                let freed = remove_path_checked(&cache_dir, &path);
                if !path.exists() {
                    outcome.freed_bytes = outcome.freed_bytes.saturating_add(freed);
                    outcome.removed_entries += 1;
                }
            } else if name.starts_with("render-") {
                let Ok(render_entries) = fs::read_dir(&path) else {
                    continue;
                };
                for r_entry in render_entries.flatten() {
                    let r_path = r_entry.path();
                    let Ok(r_meta) = fs::symlink_metadata(&r_path) else {
                        continue;
                    };
                    if r_meta.file_type().is_symlink() || !r_meta.is_dir() {
                        continue;
                    }
                    let r_name = r_entry.file_name().to_string_lossy().to_string();
                    if r_name.starts_with("encode-")
                        && !dir_contains_any_ref(&r_path, &refs)
                        && is_dir_older_than(&r_path, min_age)
                    {
                        let freed = remove_path_checked(&path, &r_path);
                        if !r_path.exists() {
                            outcome.freed_bytes = outcome.freed_bytes.saturating_add(freed);
                            outcome.removed_entries += 1;
                        }
                    }
                }
            }
        }
    }
    outcome
}

pub fn gc_stale_temp_dirs_in(data_root: &Path) -> GcOutcome {
    gc_stale_temp_dirs_with_age_in(data_root, Duration::ZERO)
}

pub fn gc_stale_temp_dirs() -> GcOutcome {
    let Ok(root) = editor_data_root() else {
        return GcOutcome::default();
    };
    gc_stale_temp_dirs_with_age_in(&root, DEFAULT_GC_MIN_AGE)
}

fn collect_files_recursive(dir: &Path, skip_dir_names: &[&str], out: &mut Vec<(PathBuf, u64)>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            if skip_dir_names.contains(&name.as_str()) {
                continue;
            }
            collect_files_recursive(&path, skip_dir_names, out);
        } else if meta.is_file() && name != ".DS_Store" {
            out.push((path, meta.len()));
        }
    }
}

fn is_scoring_file_referenced(file: &Path, refs: &HashSet<PathBuf>) -> bool {
    if let Ok(canon) = fs::canonicalize(file) {
        if refs.contains(&canon) {
            return true;
        }
        if canon.extension().and_then(|s| s.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("json")) {
            for audio_ext in ["wav", "mp3", "flac", "m4a"] {
                let sibling = canon.with_extension(audio_ext);
                if refs.contains(&sibling) {
                    return true;
                }
            }
        }
    }
    false
}

fn collect_orphan_cloud_cache_files(
    data_root: &Path,
    all_refs: &HashSet<PathBuf>,
    unreadable_projects: usize,
) -> (Vec<(PathBuf, u64)>, u64) {
    let cloud_root = data_root.join("cloud-cache");
    if !cloud_root.is_dir() {
        return (Vec::new(), 0);
    }
    let total_bytes = dir_size_bytes(&cloud_root);
    if unreadable_projects > 0 {
        return (Vec::new(), total_bytes);
    }
    let mut all_files = Vec::new();
    collect_files_recursive(&cloud_root, &[], &mut all_files);
    let orphans = all_files
        .into_iter()
        .filter(|(p, _)| fs::canonicalize(p).is_ok_and(|c| !all_refs.contains(&c)))
        .collect();
    (orphans, total_bytes)
}

fn collect_orphan_scoring_job_files(
    data_root: &Path,
    all_refs: &HashSet<PathBuf>,
    unreadable_projects: usize,
) -> (Vec<(PathBuf, u64)>, u64) {
    let scoring_root = data_root.join("scoring-jobs");
    if !scoring_root.is_dir() {
        return (Vec::new(), 0);
    }
    let total_bytes = dir_size_bytes(&scoring_root);
    if unreadable_projects > 0 {
        return (Vec::new(), total_bytes);
    }
    let mut combined_refs = all_refs.clone();
    let motif_dir = scoring_root.join("motif_bank");
    if motif_dir.is_dir() {
        if let Ok(entries) = fs::read_dir(&motif_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.extension().and_then(|s| s.to_str()) != Some("json") {
                    continue;
                }
                let Ok(raw) = fs::read_to_string(&p) else {
                    continue;
                };
                let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
                    continue;
                };
                if let Some(items) = val["entries"].as_array() {
                    for item in items {
                        if let Some(wav) = item["wav_path"].as_str().filter(|s| !s.trim().is_empty()) {
                            if let Ok(canon) = fs::canonicalize(Path::new(wav)) {
                                combined_refs.insert(canon);
                            }
                        }
                    }
                }
            }
        }
    }
    let mut all_files = Vec::new();
    collect_files_recursive(&scoring_root, &["motif_bank"], &mut all_files);
    let orphans = all_files
        .into_iter()
        .filter(|(p, _)| !is_scoring_file_referenced(p, &combined_refs))
        .collect();
    (orphans, total_bytes)
}

fn collect_cleanable_toolbox_files(
    data_root: &Path,
    all_refs: &HashSet<PathBuf>,
    unreadable_projects: usize,
) -> (Vec<(PathBuf, u64)>, u64) {
    let toolbox_root = data_root.join("toolbox");
    if !toolbox_root.is_dir() {
        return (Vec::new(), 0);
    }
    let total_bytes = dir_size_bytes(&toolbox_root);
    if unreadable_projects > 0 {
        return (Vec::new(), total_bytes);
    }
    let mut all_files = Vec::new();
    collect_files_recursive(&toolbox_root, &[], &mut all_files);
    let cleanable = all_files
        .into_iter()
        .filter(|(p, _)| fs::canonicalize(p).is_ok_and(|c| !all_refs.contains(&c)))
        .collect();
    (cleanable, total_bytes)
}

pub fn inspect_storage_overview_in(data_root: &Path) -> Result<StorageOverview, EditorError> {
    let projects_root = data_root.join("projects");
    let (all_refs, unreadable_projects, snapshots) = scan_project_references(&projects_root, None);

    let mut projects_total_bytes = 0u64;
    let mut projects_cache_bytes = 0u64;
    let mut projects_count = 0usize;
    if let Ok(entries) = fs::read_dir(&projects_root) {
        for entry in entries.flatten() {
            let dir = entry.path();
            let Ok(meta) = fs::symlink_metadata(&dir) else {
                continue;
            };
            if meta.file_type().is_symlink() || !meta.is_dir() {
                continue;
            }
            let proj_file = dir.join("project.hmproj.json");
            if !proj_file.is_file() {
                continue;
            }
            projects_count += 1;
            projects_total_bytes = projects_total_bytes.saturating_add(dir_size_bytes(&dir));
            if unreadable_projects == 0 {
                projects_cache_bytes = projects_cache_bytes.saturating_add(
                    inspect_project_cache_targets_with_refs(&dir, &all_refs).1);
            }
        }
    }

    let (cloud_orphans, cloud_cache_total_bytes) =
        collect_orphan_cloud_cache_files(data_root, &all_refs, unreadable_projects);
    let cloud_cache_orphan_bytes = cloud_orphans
        .iter()
        .fold(0u64, |acc, (_, sz)| acc.saturating_add(*sz));
    let cloud_cache_orphan_files = cloud_orphans.len();

    let (scoring_orphans, scoring_jobs_total_bytes) =
        collect_orphan_scoring_job_files(data_root, &all_refs, unreadable_projects);
    let scoring_jobs_orphan_bytes = scoring_orphans
        .iter()
        .fold(0u64, |acc, (_, sz)| acc.saturating_add(*sz));
    let scoring_jobs_orphan_files = scoring_orphans.len();

    let (toolbox_files, toolbox_total_bytes) =
        collect_cleanable_toolbox_files(data_root, &all_refs, unreadable_projects);
    let toolbox_cleanable_bytes = toolbox_files
        .iter()
        .fold(0u64, |acc, (_, sz)| acc.saturating_add(*sz));

    let samples_total_bytes = dir_size_bytes(&data_root.join("samples"));
    let total_bytes = dir_size_bytes(data_root);

    Ok(StorageOverview {
        projects_snapshot: super::workspace::digest(&snapshots)?,
        data_root: dunce::simplified(data_root).display().to_string(),
        total_bytes,
        projects_total_bytes,
        projects_cache_bytes,
        projects_count,
        cloud_cache_total_bytes,
        cloud_cache_orphan_bytes,
        cloud_cache_orphan_files,
        scoring_jobs_total_bytes,
        scoring_jobs_orphan_bytes,
        scoring_jobs_orphan_files,
        toolbox_total_bytes,
        toolbox_cleanable_bytes,
        samples_total_bytes,
        unreadable_projects,
    })
}

pub fn inspect_storage_overview() -> Result<StorageOverview, EditorError> {
    let root = editor_data_root()?;
    inspect_storage_overview_in(&root)
}

pub fn cleanup_storage_in(
    data_root: &Path,
    req: &StorageCleanupRequest,
) -> Result<StorageCleanupOutcome, EditorError> {
    cleanup_checked_in(data_root, req, None)
}

pub(crate) fn cleanup_checked_in(
    data_root: &Path,
    req: &StorageCleanupRequest,
    expected: Option<&str>,
) -> Result<StorageCleanupOutcome, EditorError> {
    let projects_root = data_root.join("projects");
    let (all_refs, unreadable_projects, snapshots) = scan_project_references(&projects_root, None);
    if let Some(key) = expected {
        if unreadable_projects > 0 || super::workspace::digest(&snapshots)? != key {
            return Err(EditorError::invalid_input(
                "工程列表或引用已变化，请刷新统计后重新核对",
            ));
        }
    }
    let mut freed_bytes = 0u64;
    let mut removed_entries = 0usize;

    if req.clear_project_caches && unreadable_projects == 0 {
        for (path, id) in &snapshots {
            let res = clear_checked_in(&projects_root, path, Some(id), Some(&all_refs))?;
            freed_bytes = freed_bytes.saturating_add(res.freed_bytes);
            removed_entries += res.removed_entries;
        }
    }

    // 清理工程缓存期间可能发生重连，不能再用旧清单判断孤儿资源。
    if req.clear_project_caches && (req.clear_orphan_cloud_cache || req.clear_orphan_scoring_jobs || req.clear_toolbox_outputs) {
        let (_, pending, latest) = scan_project_references(&projects_root,None);
        if pending!=unreadable_projects || latest!=snapshots {
            return Err(EditorError::invalid_input("工程引用已变化，已停止后续清理，请刷新统计后重试"));
        }
    }
    if req.clear_orphan_cloud_cache && unreadable_projects == 0 {
        let cloud_root = data_root.join("cloud-cache");
        let (orphans, _) = collect_orphan_cloud_cache_files(data_root, &all_refs, 0);
        for (file, sz) in orphans {
            if !is_strictly_within(&cloud_root, &file) {
                continue;
            }
            if fs::remove_file(&file).is_ok() {
                freed_bytes = freed_bytes.saturating_add(sz);
                removed_entries += 1;
                if let Some(parent) = file.parent() {
                    prune_empty_ancestors(parent, &cloud_root);
                }
            }
        }
    }

    if req.clear_orphan_scoring_jobs && unreadable_projects == 0 {
        let scoring_root = data_root.join("scoring-jobs");
        let (orphans, _) = collect_orphan_scoring_job_files(data_root, &all_refs, 0);
        for (file, sz) in orphans {
            if !is_strictly_within(&scoring_root, &file) {
                continue;
            }
            if fs::remove_file(&file).is_ok() {
                freed_bytes = freed_bytes.saturating_add(sz);
                removed_entries += 1;
                if let Some(parent) = file.parent() {
                    prune_empty_ancestors(parent, &scoring_root);
                }
            }
        }
    }

    if req.clear_toolbox_outputs && unreadable_projects == 0 {
        let toolbox_root = data_root.join("toolbox");
        let (cleanable, _) = collect_cleanable_toolbox_files(data_root, &all_refs, 0);
        for (file, sz) in cleanable {
            if !is_strictly_within(&toolbox_root, &file) {
                continue;
            }
            if fs::remove_file(&file).is_ok() {
                freed_bytes = freed_bytes.saturating_add(sz);
                removed_entries += 1;
                if let Some(parent) = file.parent() {
                    prune_empty_ancestors(parent, &toolbox_root);
                }
            }
        }
    }

    let overview = inspect_storage_overview_in(data_root)?;
    Ok(StorageCleanupOutcome {
        freed_bytes,
        removed_entries,
        overview,
    })
}

pub fn cleanup_storage(req: &StorageCleanupRequest) -> Result<StorageCleanupOutcome, EditorError> {
    let root = editor_data_root()?;
    cleanup_storage_in(&root, req)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor_core::model::{
        init_project_from_media, save_project_atomic, AudioClip, MediaAsset, PreviewAssets,
    };

    fn make_media(id: &str, path: &Path, poster: Option<&Path>) -> MediaAsset {
        MediaAsset {
            media_id: id.into(),
            path: path.display().to_string(),
            duration_ms: 4000,
            width: 1080,
            height: 1920,
            fps: 30.0,
            has_audio: true,
            size_bytes: 10,
            sha256_prefix: "abcd".into(),
            source_clock: None,
            preview: poster.map(|p| PreviewAssets {
                poster_proof: None,
                proof: None,
                poster_path: Some(p.display().to_string()),
                filmstrip_path: None,
                filmstrip_frames: 0,
                waveform_peaks: Vec::new(),
            }),
        }
    }

    fn make_audio_clip(id: &str, path: &Path) -> AudioClip {
        AudioClip {
            word_anchor: None,
            clip_id: id.into(),
            track_id: "a3".into(),
            label: "bgm".into(),
            path: path.display().to_string(),
            start_ms: 0,
            duration_ms: 3000,
            source_in_ms: 0,
            source_duration_ms: 3000,
            speed: 1.0,
            volume: 0.5,
            muted: false,
            locked: false,
            fade_in_ms: 0,
            fade_out_ms: 0,
            gain_points: Vec::new(),
            subtitle_cue_id: None,
            voice_name: None,
            provider: None,
            stem_origin: None,
            waveform_peaks: Vec::new(),
        }
    }

    #[test]
    fn deletes_exclusive_cloud_cache_only_and_keeps_shared_and_external_media() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let proj_root = root.join("projects");
        let cloud_dir = root.join("cloud-cache/tapxflow_com/p270");
        fs::create_dir_all(&proj_root).unwrap();
        fs::create_dir_all(&cloud_dir).unwrap();

        let shared_mp4 = cloud_dir.join("shared.mp4");
        let only_a_mp4 = cloud_dir.join("only_a.mp4");
        let external_mp4 = root.join("raw_external.mp4");
        fs::write(&shared_mp4, vec![1u8; 1200]).unwrap();
        fs::write(&only_a_mp4, vec![2u8; 2500]).unwrap();
        fs::write(&external_mp4, vec![3u8; 500]).unwrap();

        let mut pa = init_project_from_media(Some("A".into()), make_media("m1", &only_a_mp4, None));
        pa.source_media.push(make_media("m2", &shared_mp4, None));
        pa.source_media.push(make_media("m3", &external_mp4, None));
        let pa_path = proj_root.join("proj-a/project.hmproj.json");
        save_project_atomic(&pa_path, &pa).unwrap();

        let pb = init_project_from_media(Some("B".into()), make_media("m2", &shared_mp4, None));
        let pb_path = proj_root.join("proj-b/project.hmproj.json");
        save_project_atomic(&pb_path, &pb).unwrap();

        let plan = inspect_project_delete_in(root, &pa_path).unwrap();
        assert_eq!(plan.exclusive_cloud_cache_file_count, 1);
        assert_eq!(plan.exclusive_cloud_cache_bytes, 2500);
        assert_eq!(plan.shared_cloud_cache_file_count, 1);
        assert!(plan.has_local_external_media);
        assert_eq!(plan.unreadable_sibling_projects, 0);

        let out = delete_project_with_options_in(root, &pa_path, true).unwrap();
        assert!(!pa_path.exists());
        assert!(!only_a_mp4.exists());
        assert!(shared_mp4.is_file());
        assert!(external_mp4.is_file());
        assert_eq!(out.deleted_cloud_cache_files, 1);
        assert_eq!(out.freed_cloud_cache_bytes, 2500);
        assert!(out.total_freed_bytes >= 2500);

        // Delete B now: shared_mp4 becomes exclusive and empty ancestor dirs should be pruned.
        let out_b = delete_project_with_options_in(root, &pb_path, true).unwrap();
        assert_eq!(out_b.deleted_cloud_cache_files, 1);
        assert!(!shared_mp4.exists());
        assert!(!cloud_dir.exists());
        assert!(root.join("cloud-cache").is_dir());
        assert!(external_mp4.is_file());
    }

    #[test]
    fn unreadable_sibling_blocks_orphan_and_exclusive_cloud_deletion() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let proj_root = root.join("projects");
        let cloud_dir = root.join("cloud-cache/tapxflow_com/p9");
        let scoring_dir = root.join("scoring-jobs");
        fs::create_dir_all(&proj_root).unwrap();
        fs::create_dir_all(&cloud_dir).unwrap();
        fs::create_dir_all(&scoring_dir).unwrap();

        let cloud_file = cloud_dir.join("clip.mp4");
        let orphan_wav = scoring_dir.join("cue.wav");
        fs::write(&cloud_file, vec![9u8; 400]).unwrap();
        fs::write(&orphan_wav, vec![8u8; 600]).unwrap();

        let pa = init_project_from_media(Some("A".into()), make_media("m1", &cloud_file, None));
        let pa_path = proj_root.join("proj-a/project.hmproj.json");
        save_project_atomic(&pa_path, &pa).unwrap();

        let broken_path = proj_root.join("proj-broken/project.hmproj.json");
        fs::create_dir_all(broken_path.parent().unwrap()).unwrap();
        fs::write(&broken_path, "{ invalid json").unwrap();

        let plan = inspect_project_delete_in(root, &pa_path).unwrap();
        assert_eq!(plan.unreadable_sibling_projects, 1);
        assert_eq!(plan.exclusive_cloud_cache_bytes, 0);
        assert_eq!(plan.shared_cloud_cache_file_count, 1);

        let overview = inspect_storage_overview_in(root).unwrap();
        assert_eq!(overview.unreadable_projects, 1);
        assert_eq!(overview.cloud_cache_orphan_bytes, 0);
        assert_eq!(overview.scoring_jobs_orphan_bytes, 0);

        let cleanup = cleanup_storage_in(
            root,
            &StorageCleanupRequest {
                clear_project_caches: false,
                clear_orphan_cloud_cache: true,
                clear_orphan_scoring_jobs: true,
                clear_toolbox_outputs: false,
            },
        )
        .unwrap();
        assert_eq!(cleanup.freed_bytes, 0);
        assert!(orphan_wav.is_file());

        let del = delete_project_with_options_in(root, &pa_path, true).unwrap();
        assert_eq!(del.deleted_cloud_cache_files, 0);
        assert!(cloud_file.is_file());
    }

    #[test]
    fn detects_in_dir_exports_on_delete_inspect() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let proj_dir = root.join("projects/ep1");
        fs::create_dir_all(&proj_dir).unwrap();
        let raw = root.join("raw.mp4");
        fs::write(&raw, b"raw").unwrap();
        let proj = init_project_from_media(Some("EP1".into()), make_media("m1", &raw, None));
        let proj_path = proj_dir.join("project.hmproj.json");
        save_project_atomic(&proj_path, &proj).unwrap();

        let exported_mp4 = proj_dir.join("自动精剪成品.mp4");
        fs::write(&exported_mp4, vec![7u8; 4096]).unwrap();
        fs::write(proj_dir.join(".DS_Store"), b"ds").unwrap();

        let plan = inspect_project_delete_in(root, &proj_path).unwrap();
        assert_eq!(plan.in_dir_exports.len(), 1);
        assert_eq!(plan.in_dir_exports[0].name, "自动精剪成品.mp4");
        assert_eq!(plan.in_dir_exports[0].size_bytes, 4096);
    }

    #[test]
    fn output_in_cache_is_protected_without_becoming_a_source() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("projects");
        let dir = root.join("episode");
        let cache = dir.join(".hm_cache/previews");
        fs::create_dir_all(&cache).unwrap();
        let out = cache.join("result.mp4");
        fs::write(&out, b"delivery").unwrap();
        let mut p = super::super::phase_one::init(temp.path());
        p.last_delivery = Some(
            super::super::delivery::DeliveryReceipt::record(&p, "render.mp4", &out, true, None)
                .unwrap(),
        );
        let path = dir.join("project.hmproj.json");
        save_project_atomic(&path, &p).unwrap();
        assert!(!collect_project_referenced_paths(&p).contains(&out.canonicalize().unwrap()));
        assert!(cache_protected_paths(&p).contains(&out.canonicalize().unwrap()));
        assert_eq!(clear_project_cache_in(&root, &path).unwrap().freed_bytes, 0);
        assert!(out.is_file());
    }

    #[test]
    fn concurrent_render_and_late_sibling_reference_block_cache_removal() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("projects");
        let owner = root.join("a/project.hmproj.json");
        let other = root.join("b/project.hmproj.json");
        let cache = root.join("a/.hm_cache");
        let temp = cache.join("render-test/encode-active/ref.mp4");
        fs::create_dir_all(temp.parent().unwrap()).unwrap();
        fs::write(&temp, b"active").unwrap();
        let p = super::super::phase_one::init(dir.path());
        save_project_atomic(&owner, &p).unwrap();
        let (prior, _, snapshots) = scan_project_references(&root, None);
        let rendering = super::super::workspace::lock(&cache.join("render.lock")).unwrap();
        assert!(clear_project_cache_in(&root, &owner).is_err());
        assert_eq!(gc_stale_temp_dirs_in(dir.path()).freed_bytes, 0);
        assert_eq!(fs::read(&temp).unwrap(), b"active");
        drop(rendering);
        // 在全局扫描和实际清理之间，另一工程把该文件选为原片。
        let sibling = init_project_from_media(None, make_media("other", &temp, None));
        save_project_atomic(&other, &sibling).unwrap();
        let result =
            clear_checked_in(&root, &owner, Some(&snapshots[&owner]), Some(&prior)).unwrap();
        assert_eq!(result.freed_bytes, 0);
        assert_eq!(fs::read(&temp).unwrap(), b"active");
    }

    #[test]
    fn cross_project_cache_references_survive_single_bulk_and_startup_cleanup() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("projects");
        let a = root.join("a/project.hmproj.json");
        let b = root.join("b/project.hmproj.json");
        let cache = root.join("a/.hm_cache");
        let shared = cache.join("preview-a1-shared/take.wav");
        let own = cache.join("render_overlays/temporary.png");
        for file in [&shared, &own] {
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, b"test").unwrap();
        }
        let raw = temp.path().join("raw.mp4");
        fs::write(&raw, b"clip").unwrap();
        let p = init_project_from_media(None, make_media("m1", &raw, None));
        save_project_atomic(&a, &p).unwrap();
        let mut other = init_project_from_media(None, make_media("m2", &raw, None));
        other.audio_clips.push(make_audio_clip("a2", &shared));
        save_project_atomic(&b, &other).unwrap();
        let listed = super::super::projects::list_projects_in(&root);
        assert_eq!(listed.iter().map(|s| s.cache_bytes).sum::<u64>(), 4);
        assert_eq!(
            inspect_storage_overview_in(temp.path())
                .unwrap()
                .projects_cache_bytes,
            4
        );
        let old_scope = inspect_storage_overview_in(temp.path())
            .unwrap()
            .projects_snapshot;
        super::super::projects::rename_project(&b, "重命名").unwrap();
        let request = StorageCleanupRequest {
            clear_project_caches: true,
            clear_orphan_cloud_cache: false,
            clear_orphan_scoring_jobs: false,
            clear_toolbox_outputs: false,
        };
        assert!(cleanup_checked_in(temp.path(), &request, Some(&old_scope)).is_err());
        assert!(own.is_file());
        assert!(delete_project_with_options_in(temp.path(), &a, false).is_err());
        assert_eq!(clear_project_cache_in(&root, &a).unwrap().freed_bytes, 4);
        assert!(shared.is_file() && !own.exists());
        assert_eq!(gc_stale_temp_dirs_in(temp.path()).freed_bytes, 0);
        let req = StorageCleanupRequest {
            clear_project_caches: true,
            clear_orphan_cloud_cache: false,
            clear_orphan_scoring_jobs: false,
            clear_toolbox_outputs: false,
        };
        assert_eq!(
            cleanup_storage_in(temp.path(), &req).unwrap().freed_bytes,
            0
        );
        assert!(shared.is_file());
        fs::write(&b, b"bad").unwrap();
        assert!(clear_project_cache_in(&root, &a).is_err());
        assert_eq!(
            inspect_storage_overview_in(temp.path())
                .unwrap()
                .projects_cache_bytes,
            0
        );
        assert_eq!(
            cleanup_storage_in(temp.path(), &req).unwrap().freed_bytes,
            0
        );
        assert!(shared.is_file());
    }

    #[test]
    fn clears_project_cache_preserving_posters_dubbing_detached_and_live_pointer() {
        let tmp = tempfile::tempdir().unwrap();
        let proj_root = tmp.path().join("projects");
        let proj_dir = proj_root.join("ep1");
        let cache = proj_dir.join(".hm_cache");
        fs::create_dir_all(cache.join("render-abc123/encode-xyz")).unwrap();
        fs::create_dir_all(cache.join("preview-a1-temp1")).unwrap();
        fs::create_dir_all(cache.join("previews")).unwrap();
        fs::create_dir_all(cache.join("preview/m1")).unwrap();
        fs::create_dir_all(cache.join("dubbing")).unwrap();
        fs::create_dir_all(cache.join("detached")).unwrap();

        let poster = cache.join("preview/m1/poster.jpg");
        let dub = cache.join("dubbing/d1.mp3");
        let detached = cache.join("detached/a.wav");
        let live_ptr = cache.join("live_pointer.json");
        let master = cache.join("render-abc123/master.mp4");
        let encode = cache.join("render-abc123/encode-xyz/tmp.mp4");
        let preview_a1 = cache.join("preview-a1-temp1/preview.wav");
        let previews_mp4 = cache.join("previews/v1.mp4");
        let asr_mp3 = cache.join("asr_audio_16k.mp3");
        for (p, n) in [
            (&poster, 100usize),
            (&dub, 200),
            (&detached, 300),
            (&live_ptr, 50),
            (&master, 1000),
            (&encode, 500),
            (&preview_a1, 700),
            (&previews_mp4, 400),
            (&asr_mp3, 150),
        ] {
            fs::write(p, vec![1u8; n]).unwrap();
        }

        let raw = tmp.path().join("raw.mp4");
        fs::write(&raw, b"raw").unwrap();
        let proj = init_project_from_media(Some("EP1".into()), make_media("m1", &raw, Some(&poster)));
        let proj_path = proj_dir.join("project.hmproj.json");
        save_project_atomic(&proj_path, &proj).unwrap();

        let cleared = clear_project_cache_in(&proj_root, &proj_path).unwrap();
        assert_eq!(cleared.freed_bytes, 1000 + 500 + 700 + 400 + 150);
        assert!(proj_path.is_file());
        assert!(poster.is_file());
        assert!(dub.is_file());
        assert!(detached.is_file());
        assert!(live_ptr.is_file());
        assert!(!master.exists());
        assert!(!preview_a1.exists());
        assert!(!previews_mp4.exists());
        assert!(!asr_mp3.exists());
    }

    #[test]
    fn gc_removes_stale_temp_dirs_and_keeps_rendered_master() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let proj_dir = root.join("projects/ep1");
        let cache = proj_dir.join(".hm_cache");
        fs::create_dir_all(cache.join("preview-a1-crash1")).unwrap();
        fs::create_dir_all(cache.join("render-999/encode-crash2")).unwrap();
        fs::create_dir_all(cache.join("mrx_local_abc")).unwrap();
        fs::write(cache.join("preview-a1-crash1/preview.wav"), vec![1u8; 800]).unwrap();
        fs::write(cache.join("render-999/encode-crash2/part.mp4"), vec![1u8; 400]).unwrap();
        fs::write(cache.join("render-999/master.mp4"), vec![1u8; 2000]).unwrap();
        fs::write(cache.join("mrx_local_abc/tmp.wav"), vec![1u8; 300]).unwrap();

        let raw = root.join("raw.mp4");
        fs::write(&raw, b"raw").unwrap();
        let proj = init_project_from_media(Some("EP1".into()), make_media("m1", &raw, None));
        save_project_atomic(&proj_dir.join("project.hmproj.json"), &proj).unwrap();

        let gc = gc_stale_temp_dirs_in(root);
        assert_eq!(gc.freed_bytes, 800 + 400 + 300);
        assert_eq!(gc.removed_entries, 3);
        assert!(cache.join("render-999/master.mp4").is_file());
        assert!(!cache.join("preview-a1-crash1").exists());
        assert!(!cache.join("render-999/encode-crash2").exists());
        assert!(!cache.join("mrx_local_abc").exists());
    }

    #[test]
    fn storage_overview_and_cleanup_handle_orphans_and_protect_motif_bank() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let proj_dir = root.join("projects/ep1");
        let cloud_dir = root.join("cloud-cache/tapxflow_com/p269");
        let scoring_dir = root.join("scoring-jobs");
        let motif_dir = scoring_dir.join("motif_bank");
        let toolbox_dir = root.join("toolbox/audio");
        let samples_dir = root.join("samples/demo");
        for d in [&proj_dir, &cloud_dir, &motif_dir, &toolbox_dir, &samples_dir] {
            fs::create_dir_all(d).unwrap();
        }

        let used_wav = scoring_dir.join("used-c01.wav");
        let used_json = scoring_dir.join("used-c01.json");
        let orphan_wav = scoring_dir.join("orphan-c02.wav");
        let orphan_json = scoring_dir.join("orphan-c02.json");
        let motif_json = motif_dir.join("bank_1.json");
        let orphan_cloud = cloud_dir.join("m1.mp4");
        let toolbox_file = toolbox_dir.join("out.mp3");
        let sample_file = samples_dir.join("s.mp4");

        fs::write(&used_wav, vec![1u8; 500]).unwrap();
        fs::write(&used_json, vec![1u8; 100]).unwrap();
        fs::write(&orphan_wav, vec![1u8; 700]).unwrap();
        fs::write(&orphan_json, vec![1u8; 120]).unwrap();
        fs::write(&motif_json, vec![1u8; 80]).unwrap();
        fs::write(&orphan_cloud, vec![1u8; 900]).unwrap();
        fs::write(&toolbox_file, vec![1u8; 300]).unwrap();
        fs::write(&sample_file, vec![1u8; 1000]).unwrap();

        let raw = root.join("raw.mp4");
        fs::write(&raw, b"raw").unwrap();
        let mut proj = init_project_from_media(Some("EP1".into()), make_media("m1", &raw, None));
        proj.audio_clips.push(make_audio_clip("a1", &used_wav));
        save_project_atomic(&proj_dir.join("project.hmproj.json"), &proj).unwrap();

        let overview = inspect_storage_overview_in(root).unwrap();
        assert_eq!(overview.cloud_cache_orphan_bytes, 900);
        assert_eq!(overview.cloud_cache_orphan_files, 1);
        assert_eq!(overview.scoring_jobs_orphan_bytes, 820);
        assert_eq!(overview.scoring_jobs_orphan_files, 2);
        assert_eq!(overview.toolbox_cleanable_bytes, 300);
        assert_eq!(overview.samples_total_bytes, 1000);

        let cleaned = cleanup_storage_in(
            root,
            &StorageCleanupRequest {
                clear_project_caches: true,
                clear_orphan_cloud_cache: true,
                clear_orphan_scoring_jobs: true,
                clear_toolbox_outputs: true,
            },
        )
        .unwrap();
        assert_eq!(cleaned.freed_bytes, 900 + 820 + 300);
        assert!(used_wav.is_file());
        assert!(used_json.is_file());
        assert!(motif_json.is_file());
        assert!(sample_file.is_file());
        assert!(!orphan_wav.exists());
        assert!(!orphan_json.exists());
        assert!(!orphan_cloud.exists());
        assert!(!toolbox_file.exists());
    }

    #[test]
    fn protects_score_plan_snapshot_score_plan_and_pending_draft_audio_refs() {
        use crate::editor_core::model::{
            capture_project_snapshot, DraftStatus, EditDraft, ScoreCue, ScorePlan,
        };

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let proj_dir = root.join("projects/ep1");
        let scoring_dir = root.join("scoring-jobs/local-mrx");
        let cloud_sfx_dir = root.join("cloud-cache/sound-library");
        fs::create_dir_all(&proj_dir).unwrap();
        fs::create_dir_all(&scoring_dir).unwrap();
        fs::create_dir_all(&cloud_sfx_dir).unwrap();

        let bed_wav = scoring_dir.join("active_bed.wav");
        let music_wav = scoring_dir.join("active_music.wav");
        let snap_bed_wav = scoring_dir.join("undo_bed.wav");
        let draft_sfx_mp3 = cloud_sfx_dir.join("pending_sfx.mp3");
        let orphan_wav = scoring_dir.join("orphan.wav");
        for (p, sz) in [
            (&bed_wav, 300usize),
            (&music_wav, 400),
            (&snap_bed_wav, 500),
            (&draft_sfx_mp3, 250),
            (&orphan_wav, 700),
        ] {
            fs::write(p, vec![1u8; sz]).unwrap();
        }

        let raw = root.join("raw.mp4");
        fs::write(&raw, b"raw").unwrap();
        let mut proj = init_project_from_media(Some("EP1".into()), make_media("m1", &raw, None));

        proj.score_plan = Some(ScorePlan {
            source_key: "k1".into(),
            materialized: Some(false),
            created_track_ids: None,
            cues: vec![ScoreCue {
                title: "old".into(),
                reason: String::new(),
                music_prompt: String::new(),
                action: "replace".into(),
                start_ms: 0,
                end_ms: 1000,
                locked: false,
                bed_id: None,
                bed_in_ms: 0,
                music_id: None,
                music_in_ms: 0,
                auto_mix: false,
                gain: 1.0,
                fade_in_ms: 0,
                return_ms: 0,
                local_bed_path: Some(snap_bed_wav.display().to_string()),
                local_music_path: None,
                local_source: None,
            }],
        });
        proj.undo_stack.push(capture_project_snapshot(&proj, "prev"));

        proj.score_plan = Some(ScorePlan {
            source_key: "k2".into(),
            materialized: Some(false),
            created_track_ids: None,
            cues: vec![ScoreCue {
                title: "cur".into(),
                reason: String::new(),
                music_prompt: String::new(),
                action: "replace".into(),
                start_ms: 0,
                end_ms: 1000,
                locked: false,
                bed_id: None,
                bed_in_ms: 0,
                music_id: None,
                music_in_ms: 0,
                auto_mix: false,
                gain: 1.0,
                fade_in_ms: 0,
                return_ms: 0,
                local_bed_path: Some(bed_wav.display().to_string()),
                local_music_path: Some(music_wav.display().to_string()),
                local_source: None,
            }],
        });

        proj.pending_drafts.push(EditDraft {
            draft_id: "d1".into(),
            base_revision: proj.revision,
            source: "agent".into(),
            author: "tester".into(),
            summary: "add sfx".into(),
            status: DraftStatus::Pending,
            ops: vec![EditOp::AddAudioClip {
                clip_id: None,
                track_id: "a3".into(),
                label: "sfx".into(),
                path: draft_sfx_mp3.display().to_string(),
                start_ms: 0,
                duration_ms: None,
                volume: None,
                subtitle_cue_id: None,
                voice_name: None,
                provider: None,
                stem_origin: None,
            }],
            warnings: Vec::new(),
            resolves_note_ids: Vec::new(),
            created_at: "2026-12-28T00:00:00Z".into(),
        });

        save_project_atomic(&proj_dir.join("project.hmproj.json"), &proj).unwrap();

        let overview = inspect_storage_overview_in(root).unwrap();
        assert_eq!(overview.scoring_jobs_orphan_bytes, 700);
        assert_eq!(overview.scoring_jobs_orphan_files, 1);
        assert_eq!(overview.cloud_cache_orphan_bytes, 0);

        let cleaned = cleanup_storage_in(
            root,
            &StorageCleanupRequest {
                clear_project_caches: false,
                clear_orphan_cloud_cache: true,
                clear_orphan_scoring_jobs: true,
                clear_toolbox_outputs: false,
            },
        )
        .unwrap();
        assert_eq!(cleaned.freed_bytes, 700);
        assert!(bed_wav.is_file());
        assert!(music_wav.is_file());
        assert!(snap_bed_wav.is_file());
        assert!(draft_sfx_mp3.is_file());
        assert!(!orphan_wav.exists());
    }

    #[test]
    fn gc_respects_min_age_before_removing_fresh_temp_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let proj_dir = root.join("projects/ep1");
        let cache = proj_dir.join(".hm_cache");
        fs::create_dir_all(cache.join("preview-a1-fresh")).unwrap();
        fs::create_dir_all(cache.join("render-999/encode-fresh")).unwrap();
        fs::write(cache.join("preview-a1-fresh/preview.wav"), vec![1u8; 500]).unwrap();
        fs::write(cache.join("render-999/encode-fresh/part.mp4"), vec![1u8; 300]).unwrap();

        let raw = root.join("raw.mp4");
        fs::write(&raw, b"raw").unwrap();
        let proj = init_project_from_media(Some("EP1".into()), make_media("m1", &raw, None));
        save_project_atomic(&proj_dir.join("project.hmproj.json"), &proj).unwrap();

        let skipped = gc_stale_temp_dirs_with_age_in(root, DEFAULT_GC_MIN_AGE);
        assert_eq!(skipped.freed_bytes, 0);
        assert_eq!(skipped.removed_entries, 0);
        assert!(cache.join("preview-a1-fresh").is_dir());
        assert!(cache.join("render-999/encode-fresh").is_dir());

        let cleaned = gc_stale_temp_dirs_with_age_in(root, Duration::ZERO);
        assert_eq!(cleaned.freed_bytes, 800);
        assert_eq!(cleaned.removed_entries, 2);
        assert!(!cache.join("preview-a1-fresh").exists());
        assert!(!cache.join("render-999/encode-fresh").exists());
    }

    #[test]
    fn unreadable_project_reports_external_media_conservatively_on_delete_inspect() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let proj_dir = root.join("projects/broken");
        fs::create_dir_all(&proj_dir).unwrap();
        let proj_path = proj_dir.join("project.hmproj.json");
        fs::write(&proj_path, "{ broken json").unwrap();

        let plan = inspect_project_delete_in(root, &proj_path).unwrap();
        assert!(plan.has_local_external_media);
        assert_eq!(plan.exclusive_cloud_cache_bytes, 0);
    }
}
