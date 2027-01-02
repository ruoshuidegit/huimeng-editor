use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::model::{
    editor_data_root, load_project, save_project_atomic, EditorError, ProjectFile,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectSummary {
    // 仅用于工程列表操作的并发校验，不写入工程文件。
    #[serde(default)]
    pub snapshot_id: String,
    pub project_id: String,
    pub name: String,
    pub project_path: String,
    pub project_dir: String,
    pub poster_path: Option<String>,
    pub duration_ms: u64,
    pub width: u32,
    pub height: u32,
    pub aspect_ratio: String,
    pub fps: f64,
    pub revision: u64,
    pub clip_count: usize,
    pub subtitle_count: usize,
    pub overlay_count: usize,
    pub dub_count: usize,
    pub bgm_count: usize,
    pub has_render: bool,
    pub last_render_path: Option<String>,
    pub has_jianying_export: bool,
    pub last_jianying_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud_source_label: Option<String>,
    pub updated_at: String,
    pub modified_secs: u64,
    pub disk_bytes: u64,
    #[serde(default)]
    pub cache_bytes: u64,
    #[serde(default)]
    pub cloud_cache_bytes: u64,
}

pub fn projects_root_dir() -> Result<PathBuf, EditorError> {
    Ok(editor_data_root()?.join("projects"))
}

fn sanitize_project_folder_prefix(raw: &str) -> String {
    let s: String = raw
        .trim()
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' || c as u32 >= 0x4e00 {
                c
            } else {
                '_'
            }
        })
        .take(32)
        .collect();
    if s.is_empty() {
        "project".to_string()
    } else {
        s
    }
}

// 首页按主轨的播放顺序选图，不使用素材库中已移出时间轴的镜头。
fn project_poster(project_path: &Path, project: &ProjectFile) -> Option<String> {
    let cache = super::rpc::project_work_dir(project_path);
    let track = project.primary_video_track()?;
    let mut clips = track.clips.iter().collect::<Vec<_>>();
    clips.sort_by_key(|clip| clip.start_ms);
    let mut seen = std::collections::HashSet::new();
    clips
        .into_iter()
        .filter(|clip| seen.insert(&clip.media_id))
        .find_map(|clip| {
            let asset = project.find_media(&clip.media_id)?;
            super::ffmpeg::local_poster(&cache, asset)
        })
}

pub(super) fn snapshot_id(path: &Path, project: &ProjectFile) -> Result<String, EditorError> {
    let digest = project
        .write_seq
        .digest()
        .ok_or_else(super::workspace::conflict)?;
    let normalized: PathBuf = dunce::simplified(path).components().collect();
    super::workspace::digest(&(&normalized, &project.project_id, digest))
}

pub(crate) fn load_selection(
    path: &Path,
    expected: Option<&str>,
) -> Result<ProjectFile, EditorError> {
    let Some(expected) = expected else {
        return load_project(path);
    };
    let changed = || {
        EditorError::new(
            "PROJECT_CHANGED",
            409,
            "工程已移动、替换或更新，请刷新列表后重新选择",
        )
    };
    if path.is_symlink() || path.parent().is_some_and(Path::is_symlink) {
        return Err(changed());
    }
    let p = load_project(path).map_err(|_| changed())?;
    if snapshot_id(path, &p)? != expected {
        return Err(changed());
    }
    Ok(p)
}

pub fn summarize_project(project_path: &Path) -> Result<ProjectSummary, EditorError> {
    let clean_proj = dunce::simplified(project_path).to_path_buf();
    let project = load_project(&clean_proj)?;
    let refs = super::storage::project_cache_refs(&clean_proj, &project);
    let mut summary = describe_project(&clean_proj, &project, &refs)?;
    summary.cache_bytes = super::storage::inspect_project_cache_targets_with_refs(
        Path::new(&summary.project_dir),
        &refs,
    )
    .1;
    Ok(summary)
}

fn describe_project(
    path: &Path,
    project: &ProjectFile,
    refs: &std::collections::HashSet<PathBuf>,
) -> Result<ProjectSummary, EditorError> {
    let clean_proj = dunce::simplified(path);
    let meta = fs::metadata(clean_proj)
        .map_err(|err| EditorError::io_error(format!("读取工程属性失败: {err}")))?;
    let modified_secs = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let proj_dir = clean_proj
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));

    let poster_path = project_poster(clean_proj, project);

    let clip_count = project
        .primary_video_track()
        .map(|t| t.clips.len())
        .unwrap_or(0);
    let dub_count = project
        .audio_clips
        .iter()
        .filter(|c| c.track_id == "a2")
        .count();
    let bgm_count = project
        .audio_clips
        .iter()
        .filter(|c| c.track_id == "a3")
        .count();

    // “已导出”保留旧工程的历史入口。签收仍只使用重新核验过的产物。
    let last_render_path = project
        .last_delivery
        .as_ref()
        .filter(|r| r.project_id == project.project_id)
        .map(|r| r.output_path.clone())
        .filter(|p| Path::new(p).is_file())
        .or_else(|| {
            project
                .last_render
                .as_ref()
                .filter(|r| Path::new(&r.output_path).is_file())
                .map(|r| r.output_path.clone())
        });
    let last_jianying_dir = project
        .last_jianying_export
        .as_ref()
        .map(|e| e.draft_dir.clone())
        .filter(|d| Path::new(d).is_dir());

    let cloud_source_label = project.cloud_binding.as_ref().map(|binding| {
        let mut nums = binding.episode_numbers.clone();
        nums.sort_unstable();
        nums.dedup();
        match nums.as_slice() {
            [] => "云端工程".to_string(),
            [single] => format!("云端 · 第{single}集"),
            [first, .., last] if nums.windows(2).all(|w| w[1] == w[0] + 1) => {
                format!("云端 · 第{first}-{last}集")
            }
            _ => format!("云端 · {}集", nums.len()),
        }
    });

    let cloud_cache_bytes = super::storage::project_cloud_cache_bytes_with_refs(refs);

    Ok(ProjectSummary {
        snapshot_id: snapshot_id(clean_proj, project)?,
        project_id: project.project_id.clone(),
        name: project.name.clone(),
        project_path: clean_proj.display().to_string(),
        project_dir: proj_dir.display().to_string(),
        poster_path,
        duration_ms: project.total_duration_ms(),
        width: project.width,
        height: project.height,
        aspect_ratio: project.aspect_ratio.clone(),
        fps: project.fps,
        revision: project.revision,
        clip_count,
        subtitle_count: project.subtitles.len(),
        overlay_count: project.overlays.len(),
        dub_count,
        bgm_count,
        has_render: last_render_path.is_some(),
        last_render_path,
        has_jianying_export: last_jianying_dir.is_some(),
        last_jianying_dir,
        cloud_source_label,
        updated_at: project.updated_at.clone(),
        modified_secs,
        disk_bytes: super::storage::dir_size_bytes(&proj_dir),
        cache_bytes: 0,
        cloud_cache_bytes,
    })
}

pub fn list_projects_in(root: &Path) -> Vec<ProjectSummary> {
    let mut items = Vec::new();
    let (refs, unreadable, _) =
        super::storage::scan_with_projects(root, None, |path, project, local| {
            if let Ok(summary) = describe_project(path, project, local) {
                items.push(summary);
            }
        });
    if unreadable == 0 {
        for item in &mut items {
            item.cache_bytes = super::storage::inspect_project_cache_targets_with_refs(
                Path::new(&item.project_dir),
                &refs,
            )
            .1;
        }
    }
    items.sort_by(|a, b| {
        b.modified_secs
            .cmp(&a.modified_secs)
            .then_with(|| a.name.cmp(&b.name))
    });
    items
}

pub fn list_projects() -> Vec<ProjectSummary> {
    let Ok(root) = projects_root_dir() else {
        return Vec::new();
    };
    list_projects_in(&root)
}

pub fn rename_project(project_path: &Path, new_name: &str) -> Result<ProjectSummary, EditorError> {
    rename_selected_project(project_path, new_name, None)
}

pub(crate) fn rename_selected_project(
    project_path: &Path,
    new_name: &str,
    expected: Option<&str>,
) -> Result<ProjectSummary, EditorError> {
    let trimmed = new_name.trim();
    if trimmed.is_empty() {
        return Err(EditorError::invalid_input("工程名称不能为空"));
    }
    let clean_proj = dunce::simplified(project_path).to_path_buf();
    let mut proj = load_selection(&clean_proj, expected)?;
    proj.name = trimmed.chars().take(80).collect();
    proj.touch();
    save_project_atomic(&clean_proj, &proj)?;
    summarize_project(&clean_proj)
}

/// 外部原片仍共享。由工程管理的静帧、倒放、曲线片、分轨等跟随副本，避免再依赖原工程目录。
fn duplicate_local_media(
    p: &mut ProjectFile,
    original: &Path,
    stage: &Path,
    final_dir: &Path,
) -> Result<(), EditorError> {
    use super::workspace as ws;
    let home = original
        .canonicalize()
        .map_err(ws::io_error)?
        .parent()
        .ok_or_else(ws::conflict)?
        .to_owned();
    let mut copied = std::collections::BTreeMap::new();
    let mut copy = |raw: &mut String, expected: Option<&str>| -> Result<(), EditorError> {
        if raw.is_empty() {
            return Ok(());
        }
        let path = home.join(&*raw);
        let src = match path.canonicalize() {
            Ok(src) => src,
            Err(_) if !path.starts_with(&home) => return Ok(()),
            Err(e) => return Err(ws::io_error(e)),
        };
        if !src.starts_with(&home) {
            return Ok(());
        }
        if let Some(existing) = copied.get(&src) {
            raw.clone_from(existing);
            return Ok(());
        }
        let sha = super::delivery::fingerprint(&src)?;
        if expected.is_some_and(|v| v.len() == 64 && v != sha) {
            return Err(ws::conflict());
        }
        let ext = src
            .extension()
            .and_then(|v| v.to_str())
            .filter(|s| s.len() <= 16 && s.bytes().all(|b| b.is_ascii_alphanumeric()))
            .unwrap_or("media");
        let rel = PathBuf::from("Media").join(format!("{sha}.{ext}"));
        let tmp = stage.join(&rel);
        ws::dir(tmp.parent().ok_or_else(ws::conflict)?)?;
        if !tmp.exists() {
            fs::copy(&src, &tmp).map_err(ws::io_error)?;
        }
        if super::delivery::fingerprint(&tmp)? != sha {
            return Err(ws::conflict());
        }
        *raw = dunce::simplified(&final_dir.join(&rel))
            .display()
            .to_string();
        copied.insert(src, raw.clone());
        Ok(())
    };
    let first = p.primary_video_track()
        .and_then(|t| t.clips.iter().min_by_key(|c| c.start_ms))
        .map(|clip| clip.media_id.clone());
    for m in &mut p.source_media {
        m.preview = super::ffmpeg::copy_preview(
            original,
            &stage.join("project.hmproj.json"),
            &final_dir.join("project.hmproj.json"),
            m,
            first.as_ref() == Some(&m.media_id),
        )?;
        copy(&mut m.path, Some(&m.sha256_prefix))?;
    }
    for origin in p.workspace.edits.picture.values_mut() {
        if let Some(still) = origin.still.as_mut() {
            let mut name = still.to_str().ok_or_else(ws::conflict)?.to_owned();
            copy(&mut name, origin.still_sha256.as_deref())?;
            *still = PathBuf::from(name);
        }
    }
    for c in &mut p.audio_clips {
        copy(&mut c.path, None)?;
    }
    for ch in &mut p.cloud_characters {
        if let Some(v) = &mut ch.portrait_path {
            copy(v, None)?;
        }
    }
    if let Some(s) = p
        .ending_preset
        .as_mut()
        .and_then(|v| v.ending_sfx_path.as_mut())
    {
        copy(s, None)?;
    }
    if let Some(plan) = &mut p.score_plan {
        for cue in &mut plan.cues {
            for v in [&mut cue.local_bed_path, &mut cue.local_music_path]
                .into_iter()
                .flatten()
            {
                copy(v, None)?;
            }
        }
    }
    Ok(())
}

pub fn duplicate_project_in(
    root: &Path,
    project_path: &Path,
    new_name: Option<&str>,
) -> Result<ProjectSummary, EditorError> {
    duplicate_selected_project_in(root, project_path, new_name, None)
}

pub(crate) fn duplicate_selected_project_in(
    root: &Path,
    project_path: &Path,
    new_name: Option<&str>,
    expected: Option<&str>,
) -> Result<ProjectSummary, EditorError> {
    let clean_src = dunce::simplified(project_path).to_path_buf();
    let mut proj = load_selection(&clean_src, expected)?;
    let source_snapshot = snapshot_id(&clean_src, &proj)?;
    let new_id = uuid::Uuid::new_v4().to_string();
    let resolved_name = new_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| format!("{} 副本", proj.name));

    proj.project_id = new_id.clone();
    proj.write_seq = Default::default();
    // 副本保留人工锁、剧情事件、关联、词锚、派生来源和必需能力；清除原工程的写入归属与签收。
    let old = std::mem::take(&mut proj.workspace);
    proj.workspace.required = old.required;
    proj.workspace.identities = old.identities;
    proj.workspace.edits = old.edits;
    proj.workspace.edits.reviewed = None;
    proj.workspace.edits.decisions.clear();
    proj.workspace.sound_style = old.sound_style;
    proj.workspace.sound_style.series = None;
    proj.workspace.guidance = old.guidance;
    proj.workspace.versions = old.versions;
    if super::sound_style::used(&proj) {
        super::sound_style::mark(&mut proj);
    }
    if !proj.workspace.guidance.empty() {
        super::words::mark_required(&mut proj);
    }
    if !proj.workspace.edits.empty() {
        super::editorial::mark(&mut proj);
    }
    proj.cloud_binding = None;
    proj.schema_version = super::model::SCHEMA_VERSION.into();
    proj.name = resolved_name;
    proj.revision = 1;
    proj.last_render = None;
    proj.last_delivery = None;
    proj.last_jianying_export = None;
    proj.last_nle_export = None;
    proj.last_stems_export = None;
    proj.last_clips_zip_export = None;
    proj.last_polish_review = None;
    proj.last_contact_sheets.clear();
    proj.pending_drafts.clear();
    proj.undo_stack.clear();
    proj.redo_stack.clear();
    proj.touch();

    let folder_name = format!(
        "{}-{}",
        sanitize_project_folder_prefix(&proj.name),
        &new_id[..8]
    );
    super::workspace::dir(root)?;
    let root = root.canonicalize().map_err(super::workspace::io_error)?;
    let final_dir = root.join(folder_name);
    let pending = tempfile::Builder::new()
        .prefix(".hm-copy-")
        .tempdir_in(&root)
        .map_err(super::workspace::io_error)?;
    let staged = pending.path().join("project.hmproj.json");
    duplicate_local_media(&mut proj, &clean_src, pending.path(), &final_dir)?;
    for v in &proj.workspace.versions {
        super::review::copy_version(&clean_src, &staged, v)?;
    }
    save_project_atomic(&staged, &proj)?;
    if final_dir.try_exists().map_err(super::workspace::io_error)? {
        return Err(super::workspace::conflict());
    }
    // 复制媒体可能持续很久，发布副本前再次核对读取时的工程版本。
    load_selection(&clean_src, Some(&source_snapshot))?;
    fs::rename(pending.path(), &final_dir).map_err(super::workspace::io_error)?;
    let _ = pending.keep();
    let dst_path = final_dir.join("project.hmproj.json");
    summarize_project(&dst_path)
}

pub fn duplicate_project(
    project_path: &Path,
    new_name: Option<&str>,
) -> Result<ProjectSummary, EditorError> {
    let root = projects_root_dir()?;
    duplicate_project_in(&root, project_path, new_name)
}

pub fn delete_project_in(root: &Path, project_path: &Path) -> Result<Value, EditorError> {
    if project_path.file_name().and_then(|s| s.to_str()) != Some("project.hmproj.json") {
        return Err(EditorError::invalid_input(
            "安全保护：只能删除托管的 project.hmproj.json 工程文件",
        ));
    }
    if !root.is_dir() {
        return Err(EditorError::not_found("本地工程根目录不存在"));
    }
    let Some(project_dir) = project_path.parent() else {
        return Err(EditorError::invalid_input("无效的工程目录路径"));
    };
    if !project_dir.is_dir() {
        return Err(EditorError::not_found("目标工程目录不存在"));
    }

    let canon_root = fs::canonicalize(root)
        .map_err(|err| EditorError::io_error(format!("校验工程根目录失败: {err}")))?;
    let canon_dir = fs::canonicalize(project_dir)
        .map_err(|err| EditorError::io_error(format!("校验目标工程目录失败: {err}")))?;

    if canon_dir.parent() != Some(canon_root.as_path()) {
        return Err(EditorError::new(
            "FORBIDDEN_PATH",
            403,
            "安全保护：仅允许删除本地托管目录（~/.huimeng/editor/projects）内的直属工程，且绝不删除原始视频",
        ));
    }

    let freed_project_bytes = super::storage::dir_size_bytes(&canon_dir);
    fs::remove_dir_all(&canon_dir)
        .map_err(|err| EditorError::io_error(format!("删除工程目录失败: {err}")))?;

    Ok(json!({
        "deleted_project_path": dunce::simplified(project_path).display().to_string(),
        "deleted_dir": dunce::simplified(&canon_dir).display().to_string(),
        "freed_project_bytes": freed_project_bytes,
        "total_freed_bytes": freed_project_bytes
    }))
}

pub fn delete_project(project_path: &Path) -> Result<Value, EditorError> {
    let out = super::storage::delete_project_with_options(project_path, false)?;
    Ok(json!({
        "deleted_project_path": out.deleted_project_path,
        "deleted_dir": out.deleted_dir,
        "freed_project_bytes": out.freed_project_bytes,
        "freed_cloud_cache_bytes": out.freed_cloud_cache_bytes,
        "deleted_cloud_cache_files": out.deleted_cloud_cache_files,
        "total_freed_bytes": out.total_freed_bytes
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor_core::model::{init_project_from_media, MediaAsset};

    #[test]
    fn moved_project_uses_its_verified_poster_without_rewriting_the_project() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("original/project.hmproj.json");
        let new = dir.path().join("副本 1/project.hmproj.json");
        let mut p = super::super::phase_one::init(dir.path());
        let media = &mut p.source_media[0];
        let preview_dir = |path: &Path| super::super::rpc::project_work_dir(path)
            .join("preview").join(&media.media_id);
        let orig = preview_dir(&old);
        let copy = preview_dir(&new);
        for home in [&orig, &copy] {
            fs::create_dir_all(home).unwrap();
            fs::write(home.join("poster.jpg"), b"poster").unwrap();
            fs::write(home.join("filmstrip.jpg"), b"filmstrip").unwrap();
        }
        let mut preview = super::super::model::PreviewAssets {
            poster_path: Some(orig.join("poster.jpg").display().to_string()),
            filmstrip_path: Some(orig.join("filmstrip.jpg").display().to_string()),
            filmstrip_frames: 16,
            ..Default::default()
        };
        preview.proof = super::super::ffmpeg::preview_proof(&preview, &media.sha256_prefix);
        media.preview = Some(preview);
        save_project_atomic(&new, &p).unwrap();
        let snapshot = fs::read(&new).unwrap();
        let poster = copy.join("poster.jpg");
        let read = || summarize_project(&new).unwrap().poster_path.map(PathBuf::from);
        let expected = dunce::canonicalize(&poster).unwrap();
        assert_eq!(read(), Some(expected.clone()));
        fs::rename(&orig, dir.path().join("offline")).unwrap();
        assert_eq!(read(), Some(expected));
        fs::write(&poster, b"damaged").unwrap();
        assert_eq!(read(), None);
        fs::rename(&poster, copy.join("archived.jpg")).unwrap();
        assert_eq!(read(), None);
        assert_eq!(fs::read(&new).unwrap(), snapshot);
    }

    #[test]
    fn preview_copy_move_rebuild_and_reopen_are_independent() {
        use super::super::{ffmpeg, rpc, storage};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("projects");
        let original = root.join("原始项目");
        fs::create_dir_all(&original).unwrap();
        let path = original.join("project.hmproj.json");
        let tools = ffmpeg::resolve_ffmpeg_tools().unwrap();
        let mut p = super::super::phase_one::init(&original);
        assert!(ffmpeg::ensure_preview_assets(
            &tools,
            &mut p,
            &rpc::project_work_dir(&path)
        ));
        save_project_atomic(&path, &p).unwrap();
        let snapshot = fs::read(&path).unwrap();
        let copy = duplicate_project_in(&root, &path, None).unwrap();
        assert!(copy.poster_path.is_some(), "副本首次打开前应已有独立封面");
        assert!(copy.last_render_path.is_none());
        let copy_path = PathBuf::from(&copy.project_path);
        // 0.5.7 严格核对工程字段，辅助缓存信息不能引入旧版无法保留的字段。
        for file in [&path, &copy_path] {
            let raw = fs::read_to_string(file).unwrap();
            assert!(!raw.contains("\"poster_proof\""));
        }
        let read = |file: &Path| {
            let p = load_project(file).unwrap();
            let m = &p.source_media[0];
            let media = Path::new(&m.path);
            assert!(
                media.is_file() && media.starts_with(file.parent().unwrap().join("Media")),
                "工程内原片也必须随副本移动"
            );
            let preview = m.preview.as_ref().unwrap();
            for raw in [&preview.poster_path, &preview.filmstrip_path] {
                let f = Path::new(raw.as_ref().unwrap());
                assert!(f.is_file() && f.starts_with(file.parent().unwrap()));
            }
            assert_eq!(
                preview.proof,
                ffmpeg::preview_proof(preview, &m.sha256_prefix)
            );
            p
        };
        read(&copy_path);
        let target = dunce::canonicalize(&root)
            .unwrap()
            .join("移动 # 100% & 工程");
        fs::rename(copy_path.parent().unwrap(), &target).unwrap();
        let moved = target.join("project.hmproj.json");
        let mut q = read(&moved);
        let seq = q.write_seq.get();
        let local = PathBuf::from(&q.source_media[0].path);
        let bytes = fs::read(&local).unwrap();
        fs::write(&local, b"wrong-source").unwrap();
        let invalid = load_project(&moved).unwrap();
        assert_ne!(Path::new(&invalid.source_media[0].path), local);
        fs::write(&local, bytes).unwrap();
        let cache = rpc::project_work_dir(&moved);
        assert!(!ffmpeg::ensure_preview_assets(&tools, &mut q, &cache));
        assert_eq!(seq, q.write_seq.get());
        let poster = PathBuf::from(
            q.source_media[0]
                .preview
                .as_ref()
                .unwrap()
                .poster_path
                .as_ref()
                .unwrap(),
        );
        let sprite = poster.with_file_name("filmstrip.jpg");
        let old = fs::read(&poster).unwrap();
        let stamp = poster.with_file_name("filmstrip.sha256");
        let expected = fs::read(&stamp).unwrap();
        fs::write(&stamp, "0".repeat(64)).unwrap();
        assert!(!ffmpeg::ensure_preview_assets(&tools, &mut q, &cache));
        assert_eq!(fs::read(&stamp).unwrap(), expected);
        fs::write(&sprite, b"broken").unwrap();
        assert_eq!(
            project_poster(&moved, &q).map(PathBuf::from),
            Some(poster.clone())
        );
        assert!(ffmpeg::local_preview(&cache, &q.source_media[0]).is_none());
        fs::write(&stamp, "0".repeat(64)).unwrap();
        assert!(project_poster(&moved, &q).is_none());
        fs::write(&stamp, expected).unwrap();
        fs::write(&poster, b"wrong-poster").unwrap();
        assert!(project_poster(&moved, &q).is_none());
        fs::write(&poster, &old).unwrap();
        ffmpeg::ensure_preview_assets(&tools, &mut q, &cache);
        assert!(fs::metadata(&sprite).unwrap().len() > 6);
        assert_eq!(fs::read(&poster).unwrap(), old);
        fs::rename(cache.join("preview"), cache.join("archived")).unwrap();
        ffmpeg::ensure_preview_assets(&tools, &mut q, &cache);
        save_project_atomic(&moved, &q).unwrap();
        let reopened = read(&moved);
        assert_eq!(reopened.revision, 1);
        assert!(
            storage::inspect_project_cache_targets(&target, Some(&reopened))
                .0
                .iter()
                .all(|f| !poster.starts_with(f) && !sprite.starts_with(f))
        );
        assert_eq!(fs::read(path).unwrap(), snapshot);
    }

    #[test]
    fn copy_without_cache_builds_its_cover_in_the_destination_only() {
        use super::super::{ffmpeg, rpc};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("projects");
        let src = root.join("first");
        fs::create_dir_all(&src).unwrap();
        let p = super::super::phase_one::init(&src);
        let path = src.join("project.hmproj.json");
        save_project_atomic(&path, &p).unwrap();
        let copy = duplicate_project_in(&root, &path, None).unwrap();
        let poster = PathBuf::from(copy.poster_path.unwrap());
        assert!(poster.starts_with(&copy.project_dir));
        assert!(!rpc::project_work_dir(&path).join("preview").exists());
        let dest = PathBuf::from(&copy.project_path);
        let mut project = load_project(&dest).unwrap();
        let cache = rpc::project_work_dir(&dest);
        assert!(ffmpeg::local_preview(&cache, &project.source_media[0]).is_some());
        #[cfg(unix)]
        {
            let old = poster.with_file_name("saved.jpg");
            fs::rename(&poster, &old).unwrap();
            let saved = fs::read(&old).unwrap();
            std::os::unix::fs::symlink(&old, &poster).unwrap();
            assert!(project_poster(&dest, &project).is_none());
            let tools = ffmpeg::resolve_ffmpeg_tools().unwrap();
            ffmpeg::ensure_preview_assets(&tools, &mut project, &cache);
            assert!(project.source_media[0].preview.as_ref().unwrap().poster_path.is_none());
            assert_eq!(fs::read(&old).unwrap(), saved);
        }
    }

    #[test]
    fn project_selection_checks_location_identity_and_same_revision_writes() {
        use super::super::{phase_one, storage};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("projects");
        let folder = root.join("原工程");
        let path = folder.join("project.hmproj.json");
        let p = phase_one::init(dir.path());
        save_project_atomic(&path, &p).unwrap();
        let summary = summarize_project(&path).unwrap();
        let original = Some(summary.snapshot_id.as_str());
        let renamed = rename_selected_project(&path, "同版更新", original).unwrap();
        assert_eq!(renamed.revision, summary.revision);
        assert_ne!(summary.snapshot_id, renamed.snapshot_id);
        assert!(rename_selected_project(&path, "过期", original).is_err());
        let plan = storage::inspect_project_delete_in(dir.path(), &path).unwrap();
        let id = renamed.snapshot_id.as_str();
        fs::rename(&folder, root.join("已移动")).unwrap();
        let moved = root.join("已移动/project.hmproj.json");
        assert!(load_selection(&moved, Some(id)).is_err());
        let mut replacement = p.clone();
        replacement.project_id = uuid::Uuid::new_v4().to_string();
        replacement.write_seq = Default::default();
        save_project_atomic(&path, &replacement).unwrap();
        let cache = folder.join(".hm_cache/render_overlays");
        fs::create_dir_all(&cache).unwrap();
        let sample = cache.join("sentinel.png");
        fs::write(&sample, b"keep").unwrap();
        let saved = fs::read(&path).unwrap();
        assert!(load_selection(&path, Some(id)).is_err());
        assert!(duplicate_selected_project_in(&root, &path, None, Some(id)).is_err());
        assert!(rename_selected_project(&path, "过期", Some(id)).is_err());
        assert!(storage::clear_checked_in(&root, &path, Some(id), None).is_err());
        assert!(storage::delete_checked_in(dir.path(), &path, false, Some((id, &plan))).is_err());
        assert_eq!(fs::read(&sample).unwrap(), b"keep");
        assert_eq!(fs::read(&path).unwrap(), saved);
        let current = summarize_project(&path).unwrap();
        let plan = storage::inspect_project_delete_in(dir.path(), &path).unwrap();
        fs::write(folder.join("新增导出.mp4"), b"new").unwrap();
        assert!(storage::delete_checked_in(
            dir.path(),
            &path,
            false,
            Some((&current.snapshot_id, &plan))
        )
        .is_err());
        assert!(path.is_file());
        assert_eq!(list_projects_in(&root).len(), 2);
    }

    #[test]
    fn lists_renames_duplicates_and_safely_deletes_projects() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("projects");
        fs::create_dir_all(&root).unwrap();

        let raw_video = dir.path().join("raw_source.mp4");
        fs::write(&raw_video, b"raw-video-untouched").unwrap();

        let mut p1 = init_project_from_media(
            Some("短剧第一集".into()),
            MediaAsset {
                media_id: "m1".into(),
                path: raw_video.display().to_string(),
                duration_ms: 4200,
                width: 1080,
                height: 1920,
                fps: 30.0,
                has_audio: true,
                size_bytes: 19,
                sha256_prefix: "1234".into(),
                source_clock: None,
                preview: None,
            },
        );
        p1.subtitles.push(crate::editor_core::model::SubtitleCue {
            words: Vec::new(), avoid_margin_bp: None,
            cue_id: "c1".into(),
            start_ms: 0,
            end_ms: 1500,
            text: "你好世界".into(),
            role: "narrator".into(),
            speaker: None,
            typo_hint: None,
        });
        let p1_path = root.join("ep1").join("project.hmproj.json");
        save_project_atomic(&p1_path, &p1).unwrap();

        let listed = list_projects_in(&root);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "短剧第一集");
        assert_eq!(listed[0].subtitle_count, 1);

        let renamed = rename_project(&p1_path, "冲破天地桎梏 EP1").unwrap();
        assert_eq!(renamed.name, "冲破天地桎梏 EP1");

        let dup = duplicate_project_in(&root, &p1_path, None).unwrap();
        assert_eq!(dup.name, "冲破天地桎梏 EP1 副本");
        assert_ne!(dup.project_id, renamed.project_id);
        assert_eq!(list_projects_in(&root).len(), 2);

        // Reject deletion outside managed root even if named project.hmproj.json.
        let outside_dir = dir.path().join("outside");
        fs::create_dir_all(&outside_dir).unwrap();
        let outside_proj = outside_dir.join("project.hmproj.json");
        // 已有磁盘基准的快照不得作为新工程直接写入另一位置。
        assert_eq!(save_project_atomic(&outside_proj, &p1).unwrap_err().code,"PROJECT_CHANGED");
        fs::copy(&p1_path,&outside_proj).unwrap();
        let err = delete_project_in(&root, &outside_proj).unwrap_err();
        assert_eq!(err.code, "FORBIDDEN_PATH");
        assert!(outside_proj.is_file());

        // Safe delete removes duplicate folder only, leaving raw video & p1 untouched.
        delete_project_in(&root, Path::new(&dup.project_path)).unwrap();
        assert!(!Path::new(&dup.project_path).exists());
        assert_eq!(list_projects_in(&root).len(), 1);
        assert!(p1_path.is_file());
        assert!(raw_video.is_file());
    }
}
