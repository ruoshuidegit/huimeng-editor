use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use super::draft::{
    apply_direct_op, build_auto_clean_draft, discard_draft,
    propose_draft_with_notes, redo_last, undo_last,
};
use super::dubbing::{build_dub_status_report, probe_audio_file};
use super::ffmpeg::{
    analyze_project_media, build_doctor_report, ensure_preview_assets, extract_project_light_audio,
    parse_srt, probe_media, resolve_ffmpeg_tools,
};
use super::graphics::extract_contact_sheets;
use super::model::{
    append_media_to_project, default_project_path_for_video, init_project_from_media_list,
    load_project, now_iso, push_project_snapshot, save_project_atomic, stable_uuid,
    validate_review_note_input, AudioClip, EditOp, EditorError, GainPoint, MediaAsset,
    ProjectFile, ReviewNote, MAX_REVIEW_NOTES, MAX_TRACK_CLIPS,
};
use super::render::render_project_mp4;
use super::{automix, projects, rhythm, scoring, stems, storage, toolbox};

fn req_str<'a>(params: &'a Value, key: &str) -> Result<&'a str, EditorError> {
    params[key]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| EditorError::invalid_input(format!("缺少必填字符串参数: {key}")))
}

fn opt_str<'a>(params: &'a Value, key: &str) -> Option<&'a str> {
    params[key].as_str().map(str::trim).filter(|s| !s.is_empty())
}

pub fn project_work_dir(project_path: &Path) -> PathBuf {
    let parent = project_path.parent().unwrap_or_else(|| Path::new("."));
    let cache = parent.join(".hm_cache");
    if project_path.file_name().is_some_and(|n| n=="project.hmproj.json") {
        cache
    } else {
        cache.join(super::workspace::scope(project_path))
    }
}

/// 路由由方法确定，显式提供的格式必须与该方法一致。省略时维持旧版默认值。
pub fn validate_export_format(method: &str, params: &Value) -> Result<(), EditorError> {
    let formats: &[&str] = match method {
        "render.mp4" | "render.post_finish" => &["mp4"],
        "export.otio"=>&["otio"],
        "export.fcpxml"=>&["fcpxml"],
        "export.premiere_xml"=>&["premiere_xml"],
        "export.jianying" => &["jianying", "jianying-zip"],
        "export.stems" => &["wav", "mp3"],
        "export.clips_zip" => &["clips-zip", "zip"],
        _ => return Ok(()),
    };
    for value in [params.get("format"), params["config"].get("format")]
        .into_iter()
        .flatten()
    {
        let valid = value.as_str().is_some_and(|f| {
            formats.contains(&f)
                || (method == "export.stems"
                    && formats
                        .iter()
                        .any(|name| f.trim().eq_ignore_ascii_case(name)))
        });
        if !valid {
            return Err(EditorError::invalid_input(format!(
                "导出格式与 {method} 不匹配"
            )));
        }
    }
    Ok(())
}

/// 即使超限发生在旧工程中，也要在导出文件创建之前拒绝，防止有文件无回执。
pub(super) fn preflight_export(
    method: &str,
    params: &Value,
    project: &ProjectFile,
    project_path: &Path,
) -> Result<(), EditorError> {
    if let Some(k)=super::nle_export::kind(method){
        super::model::check_project_capacity(project)?;
        return super::nle_export::preflight(project,project_path,k,params)
    }
    if !matches!(
        method,
        "render.mp4"
            | "render.post_finish"
            | "export.jianying"
            | "export.stems"
            | "export.clips_zip"
    ) {
        return Ok(());
    }
    super::model::check_project_capacity(project)?;
    if (params["expected_cloud_binding"].is_object()||params["require_approved_selection"]==true)
        && !super::sync_preview::issues(project).is_empty(){
        return Err(EditorError::new("CLOUD_SOURCE_DRIFTED",409,"存在待确认选片、缺镜或本地偏离，请核对本集实际用片"))
    }
    if let Some(output) = opt_str(params, "output_path") {
        let path = Path::new(output);
        if output.to_lowercase().ends_with(".hmproj.json")
            || super::render::canonical_path_key(path)
                == super::render::canonical_path_key(project_path)
            || path
                .canonicalize()
                .is_ok_and(|p| storage::collect_project_referenced_paths(project).contains(&p))
        {
            return Err(EditorError::invalid_input(
                "导出路径与工程或素材冲突，请选择其他位置",
            ));
        }
    }
    Ok(())
}

pub fn collect_video_paths(params: &Value) -> Result<Vec<PathBuf>, EditorError> {
    let mut paths: Vec<PathBuf> = Vec::new();
    if let Some(arr) = params["video_paths"].as_array() {
        for v in arr {
            if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                paths.push(PathBuf::from(s));
            }
        }
    }
    if paths.is_empty() {
        if let Some(single) = opt_str(params, "video_path") {
            paths.push(PathBuf::from(single));
        }
    }
    if paths.is_empty() {
        return Err(EditorError::invalid_input(
            "缺少必填参数: video_path 或 video_paths",
        ));
    }
    Ok(paths)
}

fn ensure_headless_permitted(method: &str) -> Result<(), EditorError> {
    if matches!(method, "doctor" | "project.list") {
        return Ok(());
    }
    if cfg!(all(feature = "commercial-gui", not(feature = "cli-pro"))) {
        return Err(EditorError::new(
            "FORBIDDEN",
            403,
            "当前商业桌面版未启用无头命令行接口",
        ));
    }
    if cfg!(all(feature = "commercial-gui", feature = "cli-pro")) {
        super::entitlement::require_commercial_feature("cli_mcp_access")?;
    }
    Ok(())
}

/// Dispatch to live GUI loopback session when active & matching; otherwise run headless on disk.
pub fn dispatch_smart(
    method: &str,
    params: &Value,
    explicit_project_path: Option<&Path>,
) -> Result<Value, EditorError> {
    validate_export_format(method, params)?;
    if method=="qc.diff_regression"&&!cfg!(feature="commercial-gui")&&explicit_project_path.is_none()
        && ["before","after"].iter().all(|k|params[k].as_str().is_some_and(|s|Path::new(s).is_file())){
        return super::regression::compare_files(params)
    }
    let allow_headless_override = !cfg!(feature = "commercial-gui")
        && std::env::var("HM_EDIT_HEADLESS").ok().as_deref() == Some("1");
    if !allow_headless_override {
        if let Some(session) = super::server::discover_live_session() {
            let should_route_live = if method.starts_with("model.")||matches!(
                method,
                "project.open"
                    | "project.list"
                    | "project.rename"
                    | "project.duplicate"
                    | "project.delete"
                    | "project.clear_cache"
                    | "project.close"
                    | "storage.overview"
                    | "storage.cleanup"
                    | "tool.list"
                    | "tool.run"
                    | "score.status"
                    | "score.config_save"
                    | "score.jobs"
                    | "score.profiles"
                    | "library.status"
                    | "library.configure"
                    | "library.search"
                    | "library.audition"
            ) {
                true
            } else {
                match (explicit_project_path, session.project_path.as_deref()) {
                    (None, _) => true,
                    (Some(exp), Some(active)) => {
                        let c_exp = std::fs::canonicalize(exp).unwrap_or_else(|_| exp.to_path_buf());
                        let c_act = std::fs::canonicalize(active).unwrap_or_else(|_| PathBuf::from(active));
                        c_exp == c_act
                    }
                    (Some(_), None) => false,
                }
            };
            if should_route_live {
                match super::server::call_live_rpc(&session, method, params) {
                    Ok(v) => return Ok(v),
                    Err(e)
                        if method == "library.configure"
                            && matches!(
                                params["action"].as_str(),
                                Some("backfill_ai" | "remove_managed_entry")
                            )
                            && e.message.contains("不支持的音库配置操作") =>
                    {
                        return execute_headless(method, params, explicit_project_path);
                    }
                    Err(e) => return Err(e),
                }
            }
        }
    }
    execute_headless(method, params, explicit_project_path)
}

/// 只将本轮音画证据合入同一产物。期间新增的批注与未采纳草案从最新工程保留。
fn check_headless_delivery(
    path: &Path,
    base: &ProjectFile,
    params: &Value,
) -> Result<Value, EditorError> {
    super::server::validate_project_guard(base, path, params)?;
    let video = Path::new(req_str(params, "video_path")?);
    let expected = super::delivery::for_file(base, video);
    let key = super::av_sync::timeline_key(base)?;
    let current = || {
        let next = load_project(path)?;
        if next.project_id != base.project_id
            || next.last_delivery != base.last_delivery
            || super::av_sync::timeline_key(&next)? != key
        {
            return Err(super::workspace::conflict());
        }
        Ok(next)
    };
    let report = super::av_sync::run(
        Some(base),
        Some(path),
        video,
        None,
        params["apply"] == true,
        || current().map(|_| ()),
    )?;
    if let Some(mut receipt) = expected {
        let mut latest = current()?;
        if super::delivery::for_file(&latest, video).as_ref() != Some(&receipt) {
            return Err(super::workspace::conflict());
        }
        receipt.record_sync(path, &report)?;
        latest.last_delivery = Some(receipt);
        save_project_atomic(path, &latest)?;
    }
    serde_json::to_value(report).map_err(|_| EditorError::io_error("无法读取同步检测结果"))
}

/// Dispatch a command directly in headless mode on disk (`project_path`).
pub fn execute_headless(
    method: &str,
    params: &Value,
    explicit_project_path: Option<&Path>,
) -> Result<Value, EditorError> {
    ensure_headless_permitted(method)?;
    if method.starts_with("model."){return super::model_hub::query(method,params)}
    if method=="layout.evaluate"{return super::hard_sub_detect::evaluate(params)}
    if method=="alignment.evaluate"{return super::speech_timing::evaluate(params)}
    if method=="qc.diff_regression"&&explicit_project_path.is_none()&&params.get("project_path").is_none(){
        return super::regression::compare_files(params)
    }
    match method {
        "doctor" => {
            let report = build_doctor_report(None);
            return serde_json::to_value(report)
                .map_err(|e| EditorError::io_error(format!("序列化诊断报告失败: {e}")));
        }
        "dub.status" => {
            let report = build_dub_status_report();
            return serde_json::to_value(report)
                .map_err(|e| EditorError::io_error(format!("序列化配音状态失败: {e}")));
        }
        "score.status" => {
            return serde_json::to_value(scoring::build_scoring_status_report())
                .map_err(|e| EditorError::io_error(format!("序列化配乐状态失败: {e}")));
        }
        "score.config_save" => {
            let report = scoring::update_scoring_config_from_json(params)?;
            return serde_json::to_value(report)
                .map_err(|e| EditorError::io_error(format!("序列化配乐配置失败: {e}")));
        }
        "score.jobs" => {
            return scoring::list_scoring_receipts();
        }
        "score.profiles" => {
            return Ok(scoring::list_scoring_profiles());
        }
        "library.status" => {
            return super::sound_library::status_summary_json();
        }
        "library.configure" => {
            return handle_library_configure(params);
        }
        "library.tags"=>return super::library_tags::handle(&super::model::editor_data_root()?,params),
        "library.search" => {
            return handle_library_search(params);
        }
        "library.audition" => {
            return handle_library_audition(params);
        }
        "project.list" => {
            return serde_json::to_value(projects::list_projects())
                .map_err(|e| EditorError::io_error(format!("序列化工程列表失败: {e}")));
        }
        "project.rename" => {
            let proj_raw = req_str(params, "project_path")?;
            let new_name = params["name"]
                .as_str()
                .or_else(|| params["new_name"].as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| EditorError::invalid_input("缺少必填字符串参数: name"))?;
            let summary = projects::rename_project(&PathBuf::from(proj_raw), new_name)?;
            return serde_json::to_value(summary)
                .map_err(|e| EditorError::io_error(format!("序列化重命名结果失败: {e}")));
        }
        "project.duplicate" => {
            let proj_raw = req_str(params, "project_path")?;
            let opt_name = params["name"]
                .as_str()
                .or_else(|| params["new_name"].as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let summary = projects::duplicate_project(&PathBuf::from(proj_raw), opt_name)?;
            return serde_json::to_value(summary)
                .map_err(|e| EditorError::io_error(format!("序列化工程副本失败: {e}")));
        }
        "project.delete" => {
            let proj_raw = req_str(params, "project_path")?;
            let purge_cloud = params["delete_cloud_cache"].as_bool().unwrap_or(false);
            let out = storage::delete_project_with_options(&PathBuf::from(proj_raw), purge_cloud)?;
            return serde_json::to_value(out)
                .map_err(|e| EditorError::io_error(format!("序列化删除结果失败: {e}")));
        }
        "project.clear_cache" => {
            let proj_raw = req_str(params, "project_path")?;
            let out = storage::clear_project_cache(&PathBuf::from(proj_raw))?;
            return serde_json::to_value(out)
                .map_err(|e| EditorError::io_error(format!("序列化清理缓存结果失败: {e}")));
        }
        "storage.overview" => {
            let overview = storage::inspect_storage_overview()?;
            return serde_json::to_value(overview)
                .map_err(|e| EditorError::io_error(format!("序列化存储概览失败: {e}")));
        }
        "storage.cleanup" => {
            let req: storage::StorageCleanupRequest = serde_json::from_value(params.clone())
                .map_err(|e| EditorError::invalid_input(format!("清理参数无效: {e}")))?;
            let out = storage::cleanup_storage(&req)?;
            return serde_json::to_value(out)
                .map_err(|e| EditorError::io_error(format!("序列化存储清理结果失败: {e}")));
        }
        "project.close" => {
            return Ok(json!({ "closed": true }));
        }
        "tool.list" => {
            return serde_json::to_value(toolbox::list_mini_tools())
                .map_err(|e| EditorError::io_error(format!("序列化小工具列表失败: {e}")));
        }
        "tool.run" => {
            let tool_id = req_str(params, "tool_id")?;
            let tool_params = if params["params"].is_object() {
                &params["params"]
            } else {
                params
            };
            return toolbox::run_mini_tool(tool_id, tool_params);
        }
        "project.open" => {
            let proj_raw = req_str(params, "project_path")?;
            let target_path = PathBuf::from(proj_raw);
            let proj = load_project(&target_path)?;
            return Ok(json!({
                "project_path": dunce::simplified(&target_path).display().to_string(),
                "project": proj
            }));
        }
        "project.init" => {
            let video_paths = collect_video_paths(params)?;
            let tools = resolve_ffmpeg_tools()?;
            let mut assets: Vec<MediaAsset> = Vec::with_capacity(video_paths.len());
            for vp in &video_paths {
                assets.push(probe_media(&tools, vp)?);
            }
            let target_path = if let Some(p) = explicit_project_path {
                p.to_path_buf()
            } else if let Some(p) = opt_str(params, "project_path") {
                PathBuf::from(p)
            } else {
                default_project_path_for_video(&video_paths[0])?
            };
            let name = opt_str(params, "name").map(ToString::to_string);
            let proj = init_project_from_media_list(name, assets)?;
            save_project_atomic(&target_path, &proj)?;
            return Ok(json!({
                "project_path": dunce::simplified(&target_path).display().to_string(),
                "project": proj
            }));
        }
        _ => {}
    }

    let proj_path = resolve_headless_project_path(params, explicit_project_path)?;
    let mut project = load_project(&proj_path)?;
    if matches!(method,"qc.check"|"sync.check"){
        return check_headless_delivery(&proj_path,&project,params)
    }
    let result = execute_on_loaded_project(method, params, &mut project, &proj_path)?;
    if !should_skip_save(method, params) {
        save_project_atomic(&proj_path, &project)?;
    }
    Ok(result)
}

/// 单一真源：判断 RPC 方法是否不修改工程文件，避免 `execute_headless` 与 `dispatch_live_rpc` 漂移。
pub fn should_skip_save(method: &str, params: &Value) -> bool {
    if method=="clip.cancel" || (matches!(method,"clip.reverse"|"clip.freeze_frame") && params["confirm"]!=true){return true}
    if method.starts_with("model."){return true}
    let is_dry_run = params["dry_run"].as_bool() == Some(true);
    let persist = params["persist"].as_bool() == Some(true);
    let persist_audit = params["persist_audit"].as_bool().unwrap_or_else(||
        method == "music.audit" && opt_str(params,"video_path").is_some());
    matches!(
        method,
        "audio.compare"|"library.tags"|"beat.query"|"beat.evaluate"|"template.inspect"|"series.inspect"| "qc.joint" | "qc.benchmark" | "dialogue.compare" | "candidate.rank" | "layout.evaluate" | "alignment.evaluate" | "layout.preview" | "words.list" | "words.source" | "project.inspect" | "project.upgrade" | "project.portable" | "project.recover"
            | "analysis.request" | "media.query" | "media.inventory" | "observation.record" | "trace.output" | "cut.evaluate"
            | "version.list" | "review.attachment" | "qc.diff_regression" | "queue.submit" | "queue.status" | "queue.cancel" | "queue.resume"
            | "project.summary"
            | "review.list"
            | "overlay.list"
            | "score.cue_sheet"
            | "score.bank"
            | "music.plan"
            | "score.separate_local_status"
            | "library.status"
            | "library.configure"
            | "library.search"
            | "library.audition"
            | "audio.audition_join"
            | "audio.audition_mix"
    ) || (matches!(method,"audio.denoise"|"beat.record"|"beat.detect"|"template.apply"|"series.plan"|"qc.handoff"|"timeline.plan"|"candidate.attach"|"candidate.replace"|"dialogue.reaction"|"polish.select"|"history.revert"|"media.relink") && params["confirm"]!=true)
        || (method == "music.audit" && !persist_audit)
        || (method == "score.auto_plan" && !persist)
        || (is_dry_run && matches!(method, "score.submit" | "score.batch" | "score.separate"))
}

fn delivery_view(
    project: &ProjectFile,
    project_path: &Path,
) -> (Value, super::live::LivePhase, super::live::LiveAuditStatus) {
    let mut delivery = super::delivery::inspect_at(project,project_path);
    let (phase, audit_status) = super::live::current_pointer(project_path, project, &delivery)
        .map(|ptr| (ptr.phase, ptr.audit_status))
        .unwrap_or_else(|| super::delivery::live_state(delivery["status"].as_str().unwrap_or("pending")));
    // 只收紧当前操作的结论，保留上次 MP4 的原始分项回执。
    if delivery["status"] == "passed" && audit_status != super::live::LiveAuditStatus::Passed {
        delivery["status"] = json!("pending");
    }
    (delivery, phase, audit_status)
}

pub fn build_project_summary(project: &ProjectFile, project_path: &Path, engine: &str) -> Value {
    let (delivery, phase, audit_status) = delivery_view(project, project_path);
    let delivery_status = delivery["status"].as_str().unwrap_or("pending");
    let video_clips: usize = project
        .tracks
        .iter()
        .filter(|t| t.kind == "video")
        .map(|t| t.clips.len())
        .sum();
    let score_cues = project
        .score_plan
        .as_ref()
        .map(|sp| sp.cues.len())
        .unwrap_or(0);
    let open_notes = project
        .review_notes
        .iter()
        .filter(|n| n.status == "open")
        .count();
    let pending_drafts = project
        .pending_drafts
        .iter()
        .filter(|d| d.status == super::model::DraftStatus::Pending)
        .count();
    let qc_high = project
        .findings
        .iter()
        .filter(|f| !f.safe_to_trim || f.in_speech)
        .count();
    let qc_medium = project
        .findings
        .iter()
        .filter(|f| f.safe_to_trim && !f.in_speech)
        .count();
    let intro_cards = project
        .overlays
        .iter()
        .filter(|o| o.slot_type == "character_intro")
        .count();
    let plot_cards = project
        .overlays
        .iter()
        .filter(|o| o.slot_type != "character_intro")
        .count();
    let has_script_context = super::script_context::current(project).is_some();
    let cast_count = super::script_context::current(project)
        .map(|ctx| ctx.characters.len())
        .unwrap_or(0);
    let bgm_clips = project
        .audio_clips
        .iter()
        .filter(|c| c.track_id == "a3")
        .count();
    let polish_applied=super::editorial::reviewed(project);
    let name_short: String = project.name.chars().take(64).collect();
    let latest_mp4 = delivery["output_path"].as_str();
    let jianying_dir = project
        .last_jianying_export
        .as_ref()
        .map(|r| r.draft_dir.clone());
    let mut out = json!({
        "schema_version": 1,
        "write_seq": project.write_seq.get(),
        "engine": engine,
        "project_name": name_short,
        "project_path": dunce::simplified(project_path).display().to_string(),
        "revision": project.revision,
        "sealed_versions":project.workspace.versions.len(),
        "main_track_magnet":project.main_track_magnet,
        "review_gaps":project.workspace.edits.gaps,
        "anchor_warnings":project.workspace.guidance.warnings,
        "layout_warnings":project.workspace.guidance.layout_warnings,
        "source_episodes":project.workspace.episodes,
        "selection_issues":super::sync_preview::issues(project),
        "phase": phase,
        "audit_status": audit_status,
        "delivery_status": delivery_status,
        "handoffs":super::joint_qc::packages(project),
        "joint_status":delivery["joint_status"],"technical_status":delivery["technical_status"],
        "polish_current":polish_applied,
        "artifact_id": delivery["artifact_id"],
        "repair": delivery["repair"],
        "post_finish":delivery["post_finish"],
        "duration_ms": project.total_duration_ms(),
        "aspect_ratio": project.aspect_ratio,
        "counts": {
            "video_clips": video_clips,
            "audio_clips": project.audio_clips.len(),
            "bgm_clips": bgm_clips,
            "subtitles": project.subtitles.len(),
            "intro_cards": intro_cards,
            "pending_intro_reviews": project.pending_intro_reviews.len(),
            "plot_cards": plot_cards,
            "cast_count": cast_count,
            "score_cues": score_cues,
            "open_notes": open_notes,
            "pending_drafts": pending_drafts,
            "qc_high": qc_high,
            "qc_medium": qc_medium,
        },
        "pipeline": {
            "script_context": has_script_context,
            "polish_applied": polish_applied,
            "subtitle_enabled": project.packaging.subtitle_enabled && !project.subtitles.is_empty(),
            "has_score": score_cues > 0 || bgm_clips > 0,
            "music_density": project.audio_mix.music_density.as_deref().unwrap_or("standard"),
            "ending_enabled": project.ending_preset.as_ref().is_some_and(|e| e.enabled),
        },
        "outputs": {
            "latest_mp4": latest_mp4,
            "jianying_dir": jianying_dir,
        },
        "pending_intro_reviews": project.pending_intro_reviews,
        "intro_card_audit": super::cast_intro::audit_intro_cards(project),
        "cloud_binding": project.cloud_binding.as_ref().map(|b| json!({
            "project_id": b.project_id,
            "episode_ids": b.episode_ids,
            "delivery_fingerprint": b.delivery_fingerprint,
        })),
        "next_hint": if open_notes > 0 {
            "有待处理审片批注，请读取 review list 后按 ID 局部返修"
        } else {
            "可在桌面端按 C 对比原片与当前版，按 N 添加修改批注"
        },
    });
    if project.workspace.required.iter().any(|v|v=="sound-style-v1"){
        out["sound_style"]=json!({"series_version":project.workspace.sound_style.series.as_ref().and_then(|v|v["version"].as_str()),
        "denoise_backend":super::dialogue_finish::backend(&project.audio_mix).unwrap_or("unavailable"),"beat_sources":project.workspace.sound_style.beats.len()});
    }
    // 大型候选板和逐镜证据留在 project.inspect。精简时先保留当前产物及各项结论。
    let oversized=|v:&Value|serde_json::to_vec(v).is_ok_and(|bytes|bytes.len()>2048);
    if oversized(&out){
        for key in ["source_episodes","review_gaps","anchor_warnings","layout_warnings","selection_issues","pending_intro_reviews"]{
            let count=out[key].as_array().map(Vec::len).or_else(||out[key].as_object().map(|v|v.len())).unwrap_or(0);
            out["counts"][key]=json!(count);
            out.as_object_mut().unwrap().remove(key);
        }
        out.as_object_mut().unwrap().remove("intro_card_audit");
        if let Some(artifacts)=out["handoffs"].as_object_mut(){
            for record in artifacts.values_mut(){*record=json!({"status":record["status"],"artifact_id":record["artifact_id"]})}
        }
        out["next_hint"]=json!("详细证据见 project.inspect");
        for key in ["project_path","repair","post_finish","cloud_binding","outputs","project_name","pipeline","engine"]{
            if !oversized(&out){break}
            out[key]=Value::Null;
        }
        if oversized(&out){
            out=json!({"schema_version":1,"revision":project.revision,"phase":phase,"audit_status":audit_status,
                "delivery_status":delivery_status,"joint_status":delivery["joint_status"],"technical_status":delivery["technical_status"],
                "artifact_id":delivery["artifact_id"].as_str().filter(|s|s.len()<=128),"polish_current":polish_applied,"compact":true});
        }
    }
    out
}

fn resolve_headless_project_path(
    params: &Value,
    explicit: Option<&Path>,
) -> Result<PathBuf, EditorError> {
    if let Some(p) = explicit {
        return Ok(p.to_path_buf());
    }
    if let Some(p) = opt_str(params, "project_path") {
        return Ok(PathBuf::from(p));
    }
    let cwd_default = PathBuf::from("project.hmproj.json");
    if cwd_default.is_file() {
        return Ok(cwd_default);
    }
    Err(EditorError::invalid_input(
        "未指定 --project 路径且当前目录无 project.hmproj.json；请传 --project 或先启动慧梦桌面端本地剪辑窗口",
    ))
}

fn invalidate_v1_edit_caches(project: &mut ProjectFile) {
    project.findings.clear();
    project.last_analysis = None;
    project.last_rhythm = None;
    project.last_contact_sheets.clear();
    project.last_render = None;
    project.last_jianying_export = None;
    if project.score_plan.is_some() {
        let key = super::model::compute_score_source_key(project);
        if let Some(ref mut sp) = project.score_plan {
            sp.source_key = key;
        }
    }
}

fn remap_span_by_clips(
    s: u64,
    e: u64,
    clip_map: &[(u64, u64, u64)],
) -> Option<(u64, u64, u64)> {
    let best = clip_map
        .iter()
        .copied()
        .filter_map(|(os, oe, ns)| {
            let ov = oe.min(e).saturating_sub(os.max(s));
            (ov > 0).then_some((ov, (os, oe, ns)))
        })
        .max_by_key(|(ov, _)| *ov)
        .map(|(_, entry)| entry)?;
    let (os, oe, ns) = best;
    let off = ns as i128 - os as i128;
    let new_s = ((s as i128 + off).max(ns as i128)) as u64;
    let new_e = ((e as i128 + off).min((ns + oe.saturating_sub(os)) as i128)) as u64;
    let head_cut = os.saturating_sub(s);
    (new_e > new_s).then_some((new_s, new_e, head_cut))
}

fn remap_point_by_clips(at: u64, clip_map: &[(u64, u64, u64)]) -> Option<u64> {
    let (os, _, ns) = clip_map
        .iter()
        .copied()
        .find(|&(os, oe, _)| at >= os && at < oe)
        .or_else(|| {
            clip_map
                .iter()
                .copied()
                .find(|&(os, oe, _)| at == oe && oe > os)
        })?;
    Some((at as i128 + (ns as i128 - os as i128)).max(ns as i128) as u64)
}

/// Execute a command against an already-loaded `ProjectFile` (shared by headless & GUI server).
pub fn execute_on_loaded_project(
    method: &str,
    params: &Value,
    project: &mut ProjectFile,
    project_path: &Path,
) -> Result<Value, EditorError> {
    use super::workspace as ws;
    if method.starts_with("model."){return super::model_hub::query(method,params)}
    let key=params["idempotency_key"].as_str().filter(|_|matches!(method,"draft.propose"|"draft.apply"|"review.add"));
    let signature=ws::digest(&(method,params))?;
    if let Some(key)=key{
        ws::checked_id(key)?;
        if let Some(r)=project.workspace.requests.get(key){
            if r.digest!=signature{return Err(EditorError::new("IDEMPOTENCY_CONFLICT",409,"同一请求号不能用于不同操作"))}
            return Ok(r.result.clone())
        }
    }
    if !should_skip_save(method,params){ws::editable(project)?;}
    if params["expected_write_seq"].as_u64().is_some_and(|n|n!=project.write_seq.get()){return Err(ws::conflict())}
    if params["expected_project_id"].as_str().is_some_and(|id|id!=project.project_id){return Err(ws::conflict())}
    if method!="draft.apply" && params["expected_revision"].as_u64().is_some_and(|v|v!=project.revision){
        return Err(EditorError::revision_conflict(params["expected_revision"].as_u64().unwrap(),project.revision))
    }
    let mut candidate=project.clone();
    let mut data=execute_inner(method,params,&mut candidate,project_path)?;
    if let Some(kind)=method.strip_prefix("export.").filter(|k|matches!(*k,"stems"|"clips_zip"|"jianying"|"otio"|"fcpxml"|"premiere_xml")){
        let receipt=super::joint_qc::register_package(&mut candidate,kind)?;
        data["receipt"]=receipt;
    }
    if candidate.revision!=project.revision && !matches!(method,"draft.undo"|"draft.redo"|"history.undo"|"history.redo"){
        if method=="audio.mix"{super::dialogue_finish::guard_mix(project,&candidate)?;}
        if method!="audio.denoise"&&super::dialogue_finish::remap(project,&mut candidate)?&&data.is_object(){
            data["denoise_windows"]=json!(candidate.audio_mix.denoise_windows);
        }
        if matches!(method,"clip.remove"|"clip.paste"|"clip.reorder"){super::words::preserve(project,&mut candidate);}
        super::words::reanchor_linked_items(&mut candidate)?;
        super::editorial::guard_locked(project,&candidate)?;
        if !candidate.workspace.guidance.warnings.is_empty()&&data.is_object(){
            data["anchor_warnings"]=json!(candidate.workspace.guidance.warnings);
        }
    }
    if method=="draft.propose"{
        let draft=candidate.pending_drafts.last().ok_or_else(ws::conflict)?;
        data["plan_digest"]=json!(ws::digest(&draft.ops)?);
    }
    if !should_skip_save(method,params){
        if !matches!(method,"template.apply"|"draft.undo"|"draft.redo"|"history.undo"|"history.redo"){
            super::templates::enforce(project,&candidate)?;
        }
        if super::sound_style::used(&candidate){super::sound_style::mark(&mut candidate);}
        // 只为本次重连、派生或换片真正新增的素材准备图片，避免操作后必须重开才出现预览。
        if matches!(method, "media.relink" | "candidate.attach" | "candidate.replace" |
            "clip.reverse" | "clip.freeze_frame" | "history.revert" | "draft.undo" | "draft.redo" |
            "cloud.sync_apply" | "draft.apply") {
            let mut tools = None;
            for media in &mut candidate.source_media {
                if project.find_media(&media.media_id).is_some_and(|old| {
                    old.path == media.path && old.sha256_prefix == media.sha256_prefix
                }) { continue; }
                if let Some(engine) = tools.get_or_insert_with(||resolve_ffmpeg_tools().ok()) {
                    super::ffmpeg::ensure_media_previews(engine, std::slice::from_mut(media),
                        &project_work_dir(project_path));
                }
            }
        }
        super::model::check_project_capacity(&candidate)?;
        if let Some(key)=key{candidate.workspace.requests.insert(key.into(),ws::Request{digest:signature,result:data.clone()});}
        *project=candidate;
    }
    Ok(data)
}

fn execute_inner(method:&str,params:&Value,project:&mut ProjectFile,project_path:&Path)->Result<Value,EditorError>{
    if matches!(method,"clip.remove"|"clip.reorder") && params.get("kind").is_some_and(|v|v!="video"){
        return Err(EditorError::invalid_input("主画面操作只接受视频片段，请使用对应的音频操作"))
    }
    validate_export_format(method, params)?;
    preflight_export(method, params, project, project_path)?;
    if matches!(
        method,
        "clip.trim"
            | "audio.trim"
            | "music.arrange"
            | "script.apply"
            | "clip.tag_scenes"
            | "overlay.add"
            | "overlay.update"
            | "overlay.delete"
            | "overlay.remove"
    ) {
        if let Some(rev) = params["expected_revision"].as_u64() {
            if rev != project.revision {
                return Err(EditorError::revision_conflict(rev, project.revision));
            }
        }
        if params["project_id"].as_str().is_some_and(|id| id != project.project_id) {
            return Err(EditorError::invalid_input("当前工程已切换，请重新操作"));
        }
    }
    let work_dir = project_work_dir(project_path);

    match method {
        "library.tags"=>super::library_tags::handle(&super::model::editor_data_root()?,params),
        "audio.denoise"|"audio.compare"|"beat.record"|"beat.detect"|"beat.evaluate"|"beat.query"|"template.inspect"|"template.apply"|"series.inspect"|"series.plan"=>super::sound_style::handle(project,project_path,method,params),
        "qc.handoff"|"qc.joint"|"qc.accept"|"qc.record"|"qc.benchmark"=>super::joint_qc::handle(project,project_path,method,params),
        "timeline.plan"|"candidate.rank"|"candidate.attach"|"candidate.replace"|"dialogue.reaction"|"dialogue.compare"|"polish.select"=>super::editorial::handle(project,method,params,project_path),
        "clip.reorder"|"clip.paste"|"clip.remove" if params["kind"]!="audio" &&
            (project.main_track_magnet.is_some()||!project.workspace.edits.empty()||!project.workspace.guidance.empty())=>{
            let mut args=params.clone();args["action"]=json!(&method[5..]);
            super::editorial::apply_plan(project,&args,"timeline",true)
        }
        "layout.evaluate"=>super::hard_sub_detect::evaluate(params),
        "alignment.evaluate"=>super::speech_timing::evaluate(params),
        "layout.record"|"layout.preview"|"layout.apply"=>super::hard_sub_detect::handle(project,method,params),
        "words.list"|"words.source"|"transcript.record"|"transcript.activate"|"anchor.set"|"anchor.detach"|"anchor.remove"=>super::words::handle(method,params,project),
        "version.list"|"version.seal"|"review.verify"|"review.attachment"|"history.revert"=>super::review::handle(method,params,project,project_path),
        "analysis.request"|"media.query"|"media.inventory"|"media.relink"|"trace.output"|"cut.evaluate"|"observation.record"|"project.upgrade"|"project.portable"=>super::media_index::handle(method,params,project,project_path),
        "qc.diff_regression"=>super::regression::compare(project,project_path,params),
        "project.recover"=>super::workspace::recover(project_path),
        "clip.freeze_frame"|"clip.reverse"|"clip.cancel"=>super::picture::handle(project,project_path,method,params),
        "queue.submit"|"queue.status"|"queue.cancel"|"queue.resume"=>super::queue::handle(method,params,project,project_path),
        "cloud.sync_apply"=>super::sync_preview::apply(project,project_path,params),
        "project.inspect" => Ok(json!({
            "series_context":super::series::context(project),
            "polish_current":super::editorial::reviewed(project),
            "handoffs":super::joint_qc::packages(project),
            "delivery": delivery_view(project, project_path).0,
            "project_path": dunce::simplified(project_path).display().to_string(),
            "project": project
        })),
        "project.summary" => {
            let engine = opt_str(params, "engine").unwrap_or("local");
            Ok(build_project_summary(project, project_path, engine))
        }
        "review.list" => {
            let filter_status = opt_str(params, "status");
            let notes: Vec<&ReviewNote> = project
                .review_notes
                .iter()
                .filter(|n| match filter_status {
                    Some(st) if st != "all" => n.status == st,
                    _ => true,
                })
                .collect();
            Ok(json!({
                "revision": project.revision,
                "count": notes.len(),
                "notes": notes
            }))
        }
        "review.add" => {
            if project.review_notes.len() >= MAX_REVIEW_NOTES {
                return Err(EditorError::invalid_input(format!(
                    "单个工程最多保留 {MAX_REVIEW_NOTES} 条审片批注，请先清理已忽略或已处理项"
                )));
            }
            let target_type = opt_str(params, "target_type").unwrap_or(if params["region"].is_object(){"region"}else{"range"});
            let target_id = opt_str(params, "target_id").map(ToString::to_string);
            let start_ms = params["start_ms"]
                .as_u64()
                .ok_or_else(|| EditorError::invalid_input("缺少必填整数参数: start_ms"))?;
            let end_ms = params["end_ms"].as_u64().unwrap_or(start_ms);
            let category = opt_str(params, "category").unwrap_or("other");
            let comment = req_str(params, "comment")?;
            let author = opt_str(params, "author").unwrap_or("human");
            let clean_comment =
                validate_review_note_input(target_type, start_ms, end_ms, category, comment, "open")?;
            let now = now_iso();
            let note_id=uuid::Uuid::new_v4().to_string();
            let region=params.get("region").filter(|v|!v.is_null()).map(|r|super::review::region(project_path,project,r)).transpose()?;
            if let Some(r)=&region{
                if !(start_ms<=r.frame_ms&&r.frame_ms<=end_ms)||end_ms>super::review::version(project,&r.version_id)?.duration_ms{
                    return Err(EditorError::invalid_input("批注区间未覆盖指定画面或已越界"))
                }
                if let Some(id)=&target_id {super::review::check_target(project,r,target_type,id)?;}
            }
            if target_type=="region"&&region.is_none(){return Err(EditorError::invalid_input("区域批注缺少画面"))}
            let note = ReviewNote {
                update_seq: 1, region, verification: None,
                note_id,
                created_revision: project.revision,
                target_type: target_type.to_string(),
                target_id,
                start_ms,
                end_ms,
                category: category.to_string(),
                comment: clean_comment,
                status: "open".to_string(),
                author: author.to_string(),
                resolved_by_draft_id: None,
                created_at: now.clone(),
                updated_at: now,
            };
            project.review_notes.push(note.clone());
            project.touch();
            Ok(json!({
                "revision": project.revision,
                "note": note
            }))
        }
        "review.update" => {
            let region=params.get("region").filter(|v|!v.is_null()).map(|r|super::review::region(project_path,project,r)).transpose()?;
            let note_id = req_str(params, "note_id")?;
            let expected=project.review_notes.iter().find(|n|n.note_id==note_id);
            let prior_region=expected.and_then(|n|n.region.as_ref());
            let updated_region=if params.get("region").is_some(){region.as_ref()}else{prior_region};
            if let Some(r)=updated_region{
                let begin=params["start_ms"].as_u64().or_else(||expected.map(|n|n.start_ms)).unwrap_or(0);
                let end=params["end_ms"].as_u64().or_else(||expected.map(|n|n.end_ms)).unwrap_or(0);
                let v=super::review::version(project,&r.version_id)?;
                if begin>r.frame_ms||end<r.frame_ms||end>v.duration_ms{return Err(EditorError::invalid_input("更新区间未包含批注代表帧"))}
                if ["region","target_id","target_type"].iter().any(|k|params.get(k).is_some()){
                    let target=if params.get("target_id").is_some(){params["target_id"].as_str()}else{expected.and_then(|n|n.target_id.as_deref())};
                    let kind=opt_str(params,"target_type").or_else(||expected.map(|n|n.target_type.as_str())).unwrap_or("region");
                    if let Some(id)=target{super::review::check_target(project,r,kind,id)?;}
                }
            }
            let has_region = updated_region.is_some();
            let Some(note) = project
                .review_notes
                .iter_mut()
                .find(|n| n.note_id == note_id)
            else {
                return Err(EditorError::not_found(format!("未找到批注: {note_id}")));
            };
            if params["expected_note_seq"].as_u64().is_some_and(|n|n!=note.update_seq){return Err(super::workspace::conflict())}
            let next_target_type = opt_str(params, "target_type").unwrap_or(note.target_type.as_str()).to_string();
            let next_start = params["start_ms"].as_u64().unwrap_or(note.start_ms);
            let next_end = params["end_ms"].as_u64().unwrap_or(note.end_ms);
            let next_category = opt_str(params, "category").unwrap_or(note.category.as_str()).to_string();
            let next_comment = opt_str(params, "comment").unwrap_or(note.comment.as_str()).to_string();
            let next_status = opt_str(params, "status").unwrap_or(note.status.as_str()).to_string();
            let clean_comment = validate_review_note_input(
                &next_target_type,
                next_start,
                next_end,
                &next_category,
                &next_comment,
                &next_status,
            )?;
            if next_target_type=="region"&&!has_region{return Err(EditorError::invalid_input("区域批注缺少画面"))}
            if params.get("region").is_some(){note.region=region;}
            if params.get("target_id").is_some(){note.target_id=params["target_id"].as_str().map(str::to_owned);}
            if next_status!="addressed"{note.resolved_by_draft_id=None;}
            note.target_type = next_target_type;
            note.start_ms = next_start;
            note.end_ms = next_end;
            note.category = next_category;
            note.comment = clean_comment;
            note.status = next_status;
            note.update_seq+=1;note.verification=None;
            note.updated_at = now_iso();
            let updated = note.clone();
            project.touch();
            Ok(json!({
                "revision": project.revision,
                "note": updated
            }))
        }
        "review.resolve" => {
            let note_id = req_str(params, "note_id")?;
            let status = opt_str(params, "status").unwrap_or("addressed");
            if !super::model::REVIEW_STATUSES.contains(&status) {
                return Err(EditorError::invalid_input(format!("不支持的批注状态: {status}")));
            }
            let Some(note) = project
                .review_notes
                .iter_mut()
                .find(|n| n.note_id == note_id)
            else {
                return Err(EditorError::not_found(format!("未找到批注: {note_id}")));
            };
            if params["expected_note_seq"].as_u64().is_some_and(|n|n!=note.update_seq){return Err(super::workspace::conflict())}
            note.status = status.to_string();
            if status == "open" {
                note.resolved_by_draft_id = None;
            } else if let Some(draft_id) = opt_str(params, "resolved_by_draft_id") {
                note.resolved_by_draft_id = Some(draft_id.to_string());
            }
            note.update_seq+=1;note.verification=None;
            note.updated_at = now_iso();
            let updated = note.clone();
            project.touch();
            Ok(json!({
                "revision": project.revision,
                "note": updated
            }))
        }
        "media.analyze" => {
            let tools = resolve_ffmpeg_tools()?;
            let summary = analyze_project_media(&tools, project)?;
            let auto_draft = params["auto_draft"].as_bool().unwrap_or(false);
            let draft = if auto_draft {
                build_auto_clean_draft(project)?
            } else {
                None
            };
            Ok(json!({
                "revision": project.revision,
                "analysis": summary,
                "findings": project.findings,
                "auto_draft": draft
            }))
        }
        "media.append" => {
            let tools = resolve_ffmpeg_tools()?;
            let video_paths = collect_video_paths(params)?;
            let mut assets: Vec<MediaAsset> = Vec::with_capacity(video_paths.len());
            for vp in &video_paths {
                assets.push(probe_media(&tools, vp)?);
            }
            let added = append_media_to_project(project, assets)?;
            let _ = ensure_preview_assets(&tools, project, &work_dir);
            let total_clips = project
                .primary_video_track()
                .map(|t| t.clips.len())
                .unwrap_or(0);
            Ok(json!({
                "revision": project.revision,
                "added_clips": added,
                "total_clips": total_clips,
                "total_duration_ms": project.total_duration_ms()
            }))
        }
        "media.extract_frames" => {
            let tools = resolve_ffmpeg_tools()?;
            let frames_dir = opt_str(params, "out_dir")
                .map(PathBuf::from)
                // 每次抽帧独立存放，保留上次结果直到新一批全部成功并保存。
                .unwrap_or_else(|| work_dir.join("contact_sheets").join(uuid::Uuid::new_v4().to_string()));
            let (sheets, tiles) = if let (Some(s_ms), Some(e_ms)) =
                (params["start_ms"].as_u64(), params["end_ms"].as_u64())
            {
                let fps = params["fps"].as_u64().unwrap_or(8).clamp(1, 8) as u32;
                super::graphics::extract_dense_window_sheet(
                    &tools,
                    project,
                    &frames_dir,
                    s_ms,
                    e_ms,
                    fps,
                )?
            } else {
                let shots = if let Some(a) = &project.last_analysis {
                    a.shots.clone()
                } else {
                    let summary = analyze_project_media(&tools, project)?;
                    summary.shots
                };
                let max_frames = params["max_frames"].as_u64().unwrap_or(16).clamp(1, 48) as usize;
                extract_contact_sheets(&tools, project, &shots, &frames_dir, max_frames)?
            };
            project.last_contact_sheets = sheets.clone();
            project.touch();
            Ok(json!({
                "sheets": sheets,
                "tiles": tiles
            }))
        }
        "media.extract_audio" => {
            let tools = resolve_ffmpeg_tools()?;
            let out_mp3 = opt_str(params, "output_path")
                .map(PathBuf::from)
                .unwrap_or_else(|| work_dir.join("asr_audio_16k.mp3"));
            let (written, size_bytes) =
                extract_project_light_audio(&tools, project, &out_mp3)?;
            super::music_audit::record_audition_raw(&project.project_id, 0, project.total_duration_ms())?;
            Ok(json!({
                "audio_path": written.display().to_string(),
                "size_bytes": size_bytes,
                "format": "mp3_16khz_mono_32k"
            }))
        }
        "cast.set_introduced_characters" => {
            let names: Vec<String> = params["names"]
                .as_array()
                .ok_or_else(|| EditorError::invalid_input("请提供 names 数组"))?
                .iter()
                .filter_map(|v| v.as_str().map(ToString::to_string))
                .collect();
            super::model::push_project_snapshot(project, "更新跨集已落牌角色台账");
            super::cast_intro::set_introduced_characters(project, names);
            project.touch();
            Ok(json!({
                "introduced_characters": project.introduced_characters,
                "count": project.introduced_characters.len(),
            }))
        }
        "subtitle.auto" => {
            let drafts_json_path = opt_str(params, "drafts_path").map(PathBuf::from);
            let drafts_json_content = opt_str(params, "drafts_json").map(ToString::to_string);
            let glossary_terms: Vec<String> = params["glossary_terms"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            let enable_vad = params["enable_vad"].as_bool().unwrap_or(true);
            let replace = params["replace"].as_bool().unwrap_or(false);
            let report = super::subtitles::auto_generate_subtitles(
                project,
                super::subtitles::AutoSubtitleOptions {
                    drafts_json_path,
                    drafts_json_content,
                    glossary_terms,
                    enable_vad,
                    replace,
                },
            )?;
            Ok(json!({
                "source": report.source,
                "subtitle_count": report.subtitle_count,
                "vad_aligned_count": report.vad_aligned_count,
                "planned_count": report.planned_count,
                "typo_candidates": report.typo_candidates,
                "kept_existing": report.kept_existing,
                "subtitles": project.subtitles
            }))
        }
        "subtitle.import" => {
            let srt_text = if let Some(raw) = opt_str(params, "srt_content") {
                raw.to_string()
            } else {
                let path = req_str(params, "srt_path")?;
                std::fs::read_to_string(path)
                    .map_err(|err| EditorError::io_error(format!("读取字幕文件失败: {err}")))?
            };
            let glossary: Vec<String> = params["glossary_terms"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            let mut cues = parse_srt(&project.project_id, &srt_text, &glossary)?;
            super::subtitles::backfill_single_clip_speakers(project, &mut cues);
            let typo_count = cues.iter().filter(|c| c.typo_hint.is_some()).count();
            push_project_snapshot(project, "导入字幕");
            let old_subtitles = std::mem::replace(&mut project.subtitles, cues);
            if let Some(ctx) = project.script_context.as_mut() {
                super::script_context::relink_cue_ids(ctx, &old_subtitles, &project.subtitles);
            }
            project.revision = project.revision.saturating_add(1);
            project.touch();
            Ok(json!({
                "revision": project.revision,
                "subtitle_count": project.subtitles.len(),
                "typo_candidates": typo_count,
                "subtitles": project.subtitles
            }))
        }
        "draft.propose" => {
            let expected_revision = params["expected_revision"]
                .as_u64()
                .ok_or_else(|| EditorError::invalid_input("缺少必填整数参数: expected_revision"))?;
            let author = opt_str(params, "author").unwrap_or("agent");
            let source = opt_str(params, "source").unwrap_or("agent");
            let summary = opt_str(params, "summary").unwrap_or("Agent 提交的剪辑包装草案");
            let ops: Vec<EditOp> = serde_json::from_value(params["ops"].clone())
                .map_err(|err| EditorError::invalid_input(format!("ops 格式无效: {err}")))?;
            if ops.iter().any(|op|matches!(op,EditOp::DeleteRange{force_speech_cut:true,..})){
                return Err(EditorError::speech_protected("外部草案不能绕过对白保护，请按原词逐项试听"))
            }
            if ops.iter().any(|op| matches!(op, EditOp::SmartPolish { .. })) {
                return Err(EditorError::invalid_input("请在本地剪辑窗口生成精剪方案"));
            }
            let resolves_note_ids: Vec<String> = params["resolves_note_ids"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(ToString::to_string))
                        .collect()
                })
                .unwrap_or_default();
            let draft = propose_draft_with_notes(
                project,
                expected_revision,
                source,
                author,
                summary,
                ops,
                resolves_note_ids,
            )?;
            Ok(json!({
                "revision": project.revision,
                "draft": draft
            }))
        }
        "draft.apply" => {
            let draft_id = req_str(params, "draft_id")?;
            let expected_revision = params["expected_revision"].as_u64();
            let allow_rebase = params["rebase"].as_bool().unwrap_or(false);
            if let Some(expected)=params["plan_digest"].as_str(){
                if project.workspace.draft_inputs.get(draft_id).map(String::as_str)!=Some(expected){return Err(super::workspace::conflict())}
            }
            let applied =
                super::draft::apply_draft_with_options(project, draft_id, expected_revision, allow_rebase)?;
            if let Some(turn)=params["turn_id"].as_str(){
                super::workspace::checked_id(turn)?;
                if let Some(row)=project.workspace.decisions.last_mut(){row.turn=turn.into();}
            }
            Ok(json!({
                "new_revision": project.revision,
                "applied_draft": applied,
                "total_duration_ms": project.total_duration_ms()
            }))
        }
        "draft.discard" => {
            let draft_id = req_str(params, "draft_id")?;
            let discarded = discard_draft(project, draft_id)?;
            Ok(json!({
                "revision": project.revision,
                "discarded_draft": discarded
            }))
        }
        "draft.undo" => {
            let rev = undo_last(project)?;
            Ok(json!({
                "new_revision": rev,
                "total_duration_ms": project.total_duration_ms()
            }))
        }
        "draft.redo" => {
            let rev = redo_last(project)?;
            Ok(json!({
                "new_revision": rev,
                "total_duration_ms": project.total_duration_ms()
            }))
        }
        "audio.add" => {
            let tools = resolve_ffmpeg_tools()?;
            let raw_track = opt_str(params, "track_id").unwrap_or("a3").to_ascii_lowercase();
            let track_id = match raw_track.as_str() {
                "a2" | "dub" | "dialogue" => "a2".to_string(),
                "a3" | "bgm" => "a3".to_string(),
                "a4" | "ambient" => "a4".to_string(),
                "a5" | "sfx" | "sfx_action" => "a5".to_string(),
                "a6" | "sfx_cue" => "a6".to_string(),
                _ => {
                    return Err(EditorError::invalid_input(format!(
                        "不支持的音轨 {raw_track}，仅支持 a2（配音）、a3（BGM）、a4（环境底声）、a5（动作拟音）或 a6（剧情提示音）"
                    )));
                }
            };
            let raw_path = req_str(params, "path")?;
            let audio_path = Path::new(raw_path);
            if !audio_path.is_file() {
                return Err(EditorError::not_found(format!("音频文件不存在: {raw_path}")));
            }
            let existing_count = project
                .audio_clips
                .iter()
                .filter(|c| c.track_id == track_id)
                .count();
            if existing_count + 1 > MAX_TRACK_CLIPS {
                return Err(EditorError::track_clip_limit(&track_id, existing_count + 1));
            }
            let (probed_ms, waveform_peaks) = probe_audio_file(&tools, audio_path)?;
            let start_ms = params["start_ms"].as_u64().unwrap_or(0);
            let duration_ms = params["duration_ms"].as_u64().unwrap_or(probed_ms).max(40);
            let clean_path = dunce::simplified(audio_path).display().to_string();
            let default_label = audio_path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("音频")
                .to_string();
            let label = opt_str(params, "label")
                .map(ToString::to_string)
                .unwrap_or(default_label);
            let clip_id = stable_uuid(
                &project.project_id,
                &format!("aclip:{track_id}:{start_ms}:{clean_path}:{}", project.revision),
            );
            let clip = AudioClip {
                word_anchor: None,
                clip_id,
                track_id,
                label: label.clone(),
                path: clean_path,
                start_ms,
                duration_ms: duration_ms.min(probed_ms.saturating_sub(params["source_in_ms"].as_u64().unwrap_or(0).min(probed_ms.saturating_sub(40)))).max(40),
                source_in_ms: params["source_in_ms"].as_u64().unwrap_or(0).min(probed_ms.saturating_sub(40)),
                source_duration_ms: probed_ms,
                speed: params["speed"].as_f64().unwrap_or(1.0).clamp(0.25, 4.0),
                volume: params["volume"].as_f64().unwrap_or(1.0).clamp(0.0, 2.0),
                muted: false,
                locked: false,
                fade_in_ms: 0,
                fade_out_ms: 0,
                gain_points: Vec::new(),
                subtitle_cue_id: opt_str(params, "subtitle_cue_id").map(ToString::to_string),
                voice_name: opt_str(params, "voice_name").map(ToString::to_string),
                provider: Some("local_file".to_string()),
                stem_origin: opt_str(params, "stem_origin")
                    .filter(|s| {
                        matches!(
                            *s,
                            "native"
                                | "separated"
                                | "foley"
                                | "library"
                                | "generated"
                                | "dramatic_bgm"
                                | "diegetic_music"
                        ) || s.starts_with("dramatic_bgm:")
                            || s.starts_with("diegetic_music:")
                            || s.starts_with("vocal_song_cn:")
                            || s.starts_with("vocal_song_foreign:")
                    })
                    .map(ToString::to_string),
                waveform_peaks,
            };
            push_project_snapshot(project, format!("导入音频 {label}"));
            project.audio_clips.push(clip.clone());
            project
                .audio_clips
                .sort_by(|a, b| a.track_id.cmp(&b.track_id).then_with(|| a.start_ms.cmp(&b.start_ms)));
            project.revision = project.revision.saturating_add(1);
            project.touch();
            Ok(json!({
                "revision": project.revision,
                "clip": clip,
                "total_audio_clips": project.audio_clips.len()
            }))
        }
        "audio.remove" => {
            let clip_id = req_str(params, "clip_id")?;
            let Some(found) = project.audio_clips.iter().find(|c| c.clip_id == clip_id) else {
                return Err(EditorError::not_found(format!("未找到音频片段: {clip_id}")));
            };
            if found.locked {
                return Err(EditorError::locked_target(format!("音频片段 {clip_id} 已锁定，禁止删除")));
            }
            let label = found.label.clone();
            push_project_snapshot(project, format!("删除音频 {label}"));
            project.audio_clips.retain(|c| c.clip_id != clip_id);
            project.revision = project.revision.saturating_add(1);
            project.touch();
            Ok(json!({
                "revision": project.revision,
                "removed_clip_id": clip_id,
                "total_audio_clips": project.audio_clips.len()
            }))
        }
        "audio.mix" => {
            if params.get("denoise_backend").is_some()||params.get("denoise_windows").is_some(){
                return Err(EditorError::invalid_input("请先用 audio.denoise 预览并确认窗口与后端"))
            }
            push_project_snapshot(project, "更新多轨混音参数");
            let prev_music_duck = project.audio_mix.music_duck;
            let explicit_bgm_vol = params["bgm_volume"].as_f64().is_some();
            let explicit_duck_db = params["music_duck_db"].as_f64().is_some();
            if let Some(enabled) = params["music_duck"].as_bool() {
                project.audio_mix.music_duck = enabled;
            }
            if let Some(db) = params["music_duck_db"].as_f64() {
                project.audio_mix.music_duck_db = db.clamp(2.0, 20.0);
            }
            if params.get("music_attack_ms").is_some() {
                project.audio_mix.music_attack_ms = match &params["music_attack_ms"] {
                    serde_json::Value::Null => None,
                    v => {
                        let ms = v.as_u64().ok_or_else(|| {
                            EditorError::invalid_input("music_attack_ms 必须为整数或 null")
                        })?;
                        Some(ms.clamp(80, 800))
                    }
                };
            }
            if let Some(ms) = params["music_release_ms"].as_u64() {
                project.audio_mix.music_release_ms = ms.clamp(200, 2000);
            }
            if params.get("music_bridge_gap_ms").is_some() {
                project.audio_mix.music_bridge_gap_ms = match &params["music_bridge_gap_ms"] {
                    serde_json::Value::Null => None,
                    v => {
                        let ms = v.as_u64().ok_or_else(|| {
                            EditorError::invalid_input("music_bridge_gap_ms 必须为整数或 null")
                        })?;
                        Some(ms.clamp(0, 12_000))
                    }
                };
            }
            if let Some(v) = params["original_volume"].as_f64() {
                project.audio_mix.original_volume = v.clamp(0.0, 2.0);
            }
            if let Some(v) = params["dub_volume"].as_f64() {
                project.audio_mix.dub_volume = v.clamp(0.0, 2.0);
            }
            if let Some(v) = params["bgm_volume"].as_f64() {
                project.audio_mix.bgm_volume = v.clamp(0.0, 2.0);
            }
            if let Some(d) = params["duck_original_on_dub"].as_bool() {
                project.audio_mix.duck_original_on_dub = d;
            }
            if let Some(g) = params["duck_gain"].as_f64() {
                project.audio_mix.duck_gain = g.clamp(0.0, 1.0);
            }
            if let Some(m) = params["mute_original_audio"].as_bool() {
                project.audio_mix.mute_original_audio = m;
            }
            if params.get("bgm_seamless_non_overlap").is_some() {
                project.audio_mix.bgm_seamless_non_overlap = params["bgm_seamless_non_overlap"].as_bool();
            }
            if let Some(fi) = params["bgm_fade_in_ms"].as_u64() {
                project.audio_mix.bgm_fade_in_ms = Some(fi.clamp(500, 800));
            }
            if let Some(fo) = params["bgm_fade_out_ms"].as_u64() {
                project.audio_mix.bgm_fade_out_ms = Some(fo.clamp(500, 800));
            }
            if let Some(floor) = params["bgm_floor_db"].as_f64() {
                project.audio_mix.bgm_floor_db = Some(floor.clamp(-18.0, -2.0));
            }
            if params.get("audio_finish_preset").is_some() {
                let raw = match &params["audio_finish_preset"] {
                    serde_json::Value::Null => None,
                    serde_json::Value::String(s) => Some(s.as_str()),
                    _ => {
                        return Err(EditorError::invalid_input(
                            "audio_finish_preset 必须为字符串或 null",
                        ))
                    }
                };
                project.audio_mix.audio_finish_preset =
                    super::audio_finish::parse_preset_param(raw)?;
            }
            if params.get("dialogue_space_filter").is_some() {
                let raw = match &params["dialogue_space_filter"] {
                    serde_json::Value::Null => None,
                    serde_json::Value::String(s) => Some(s.as_str()),
                    _ => {
                        return Err(EditorError::invalid_input(
                            "dialogue_space_filter 必须为字符串或 null",
                        ))
                    }
                };
                project.audio_mix.dialogue_space_filter =
                    super::audio_finish::parse_space_filter_param(raw)?;
            }
            if params.get("ambient_bed_lpf_hz").is_some() {
                project.audio_mix.ambient_bed_lpf_hz = match &params["ambient_bed_lpf_hz"] {
                    serde_json::Value::Null => None,
                    v => {
                        let hz = v.as_u64().ok_or_else(|| {
                            EditorError::invalid_input("ambient_bed_lpf_hz 必须为整数或 null")
                        })?;
                        Some((hz as u32).clamp(480, 1000))
                    }
                };
            }
            if params.get("music_density").is_some() {
                let raw = match &params["music_density"] {
                    serde_json::Value::Null => None,
                    serde_json::Value::String(s) => Some(s.as_str()),
                    _ => {
                        return Err(EditorError::invalid_input(
                            "music_density 必须为字符串或 null",
                        ))
                    }
                };
                project.audio_mix.music_density = super::model::parse_music_density_param(raw)?;
            }
            if params.get("vocal_policy").is_some() {
                let raw = match &params["vocal_policy"] {
                    serde_json::Value::Null => None,
                    serde_json::Value::String(s) => Some(s.as_str()),
                    _ => {
                        return Err(EditorError::invalid_input(
                            "vocal_policy 必须为字符串或 null",
                        ))
                    }
                };
                project.audio_mix.vocal_policy = super::model::parse_vocal_policy_param(raw)?;
            }
            if params.get("bgm_vocal_pocket_eq").is_some() {
                project.audio_mix.bgm_vocal_pocket_eq = match &params["bgm_vocal_pocket_eq"] {
                    serde_json::Value::Null => None,
                    serde_json::Value::Bool(b) => Some(*b),
                    _ => {
                        return Err(EditorError::invalid_input(
                            "bgm_vocal_pocket_eq 必须为布尔值或 null",
                        ))
                    }
                };
            }
            if !prev_music_duck && project.audio_mix.music_duck {
                automix::on_music_duck_enabled(project, explicit_bgm_vol, explicit_duck_db);
            }
            if project.audio_mix.bgm_seamless_non_overlap == Some(true) {
                automix::enforce_bgm_seamless_non_overlap(&mut project.audio_clips, &project.audio_mix);
            }
            automix::sync_audio_tracks_from_mix(project);
            project.revision = project.revision.saturating_add(1);
            project.touch();
            Ok(json!({
                "revision": project.revision,
                "audio_mix": project.audio_mix,
                "audio_tracks": project.audio_tracks
            }))
        }
        "audio.track_update" => {
            let track_id = req_str(params, "track_id")?.to_ascii_lowercase();
            let (role_default, name_default) = super::model::audio_track_default_meta(&track_id);
            push_project_snapshot(project, format!("更新音轨 {track_id}"));
            let idx = project
                .audio_tracks
                .iter()
                .position(|t| t.track_id == track_id);
            let entry = if let Some(i) = idx {
                &mut project.audio_tracks[i]
            } else {
                let init_vol = match track_id.as_str() {
                    "a1" => project.audio_mix.original_volume,
                    "a2" => project.audio_mix.dub_volume,
                    "a3" => project.audio_mix.bgm_volume,
                    _ => 1.0,
                };
                let init_muted = track_id == "a1" && project.audio_mix.mute_original_audio;
                project.audio_tracks.push(super::model::AudioTrackMeta {
                    track_id: track_id.clone(),
                    name: name_default.to_string(),
                    role: role_default.to_string(),
                    muted: init_muted,
                    solo: false,
                    locked: false,
                    volume: init_vol,
                });
                project.audio_tracks.last_mut().unwrap()
            };
            if let Some(m) = params["muted"].as_bool() {
                entry.muted = m;
            }
            if let Some(s) = params["solo"].as_bool() {
                entry.solo = s;
            }
            if let Some(l) = params["locked"].as_bool() {
                entry.locked = l;
            }
            if let Some(v) = params["volume"].as_f64() {
                entry.volume = v.clamp(0.0, 2.0);
            }
            if let Some(n) = opt_str(params, "name") {
                entry.name = n.chars().take(48).collect();
            }
            if let Some(r) = opt_str(params, "role") {
                entry.role = r.chars().take(32).collect();
            }
            // 与 audio_mix 双向同步，避免双倍乘积或参数漂移。
            let synced_muted = entry.muted;
            let synced_vol = entry.volume;
            match track_id.as_str() {
                "a1" => {
                    project.audio_mix.mute_original_audio = synced_muted;
                    project.audio_mix.original_volume = synced_vol;
                }
                "a2" => {
                    project.audio_mix.dub_volume = synced_vol;
                }
                "a3" => {
                    project.audio_mix.bgm_volume = synced_vol;
                }
                _ => {}
            }
            project.revision = project.revision.saturating_add(1);
            project.touch();
            Ok(json!({
                "revision": project.revision,
                "audio_tracks": project.audio_tracks,
                "audio_mix": project.audio_mix
            }))
        }
        "script.apply" => {
            let context: super::script_context::ScriptContext = serde_json::from_value(params["context"].clone())
                .map_err(|_| EditorError::invalid_input("剧本分析结果不完整，请重新分析"))?;
            let raw_silence_count = context
                .scenes
                .iter()
                .filter(|s| s.direction.as_ref().is_some_and(|d| d.music_profile == "silence"))
                .count();
            let total_scenes = context.scenes.len();
            super::script_context::apply(project, context, params["pack_code"].as_str())?;
            let planned = super::story_music::plan_episode_scenes(
                project,
                super::story_music::MusicDensity::resolve(
                    None,
                    project.audio_mix.music_density.as_deref(),
                    super::script_context::current(project),
                ),
            );
            let rectified = planned.iter().filter(|s| s.rectified).count();
            Ok(json!({
                "revision": project.revision,
                "scene_count": total_scenes,
                "raw_silence_scenes": raw_silence_count,
                "rectified_silence_scenes": rectified
            }))
        }
        "clip.tag_scenes" => {
            let items = params["clips"]
                .as_array()
                .ok_or_else(|| EditorError::invalid_input("缺少 clips 数组"))?;
            if !project.tracks.iter().any(|t| t.kind == "video") {
                return Err(EditorError::not_found("当前工程缺少主视频轨 V1"));
            }
            if items.is_empty() {
                return Err(EditorError::invalid_input("clips 不能为空"));
            }
            let snapshot_needed = true;
            if snapshot_needed {
                let mut tmp = project.clone();
                let mut updated = 0usize;
                if let Some(vt) = tmp.tracks.iter_mut().find(|t| t.kind == "video") {
                    for item in items {
                        let target = if let Some(cid) = item["clip_id"].as_str() {
                            vt.clips.iter_mut().find(|c| c.clip_id == cid)
                        } else if let Some(idx) = item["index"].as_u64() {
                            vt.clips.get_mut(idx as usize)
                        } else {
                            None
                        };
                        let Some(clip) = target else { continue };
                        if let Some(lbl) = item["label"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                            clip.label = lbl.chars().take(80).collect();
                        }
                        if let Some(sp) = item["scene_position"].as_i64().filter(|&v| v >= 0) {
                            let pos = item["position"].as_i64().unwrap_or(0).max(0);
                            if let Some(ref mut cr) = clip.cloud_ref {
                                cr.scene_position = sp;
                                if item["position"].as_i64().is_some() {
                                    cr.position = pos;
                                }
                            } else {
                                clip.cloud_ref = Some(super::model::CloudClipRef {
                                    episode_id: item["episode_id"].as_i64().unwrap_or(0),
                                    episode_number: item["episode_number"].as_i64().unwrap_or(1),
                                    draft_id: item["draft_id"]
                                        .as_str()
                                        .unwrap_or(&clip.clip_id)
                                        .to_string(),
                                    take_id: item["take_id"]
                                        .as_str()
                                        .unwrap_or(&clip.media_id)
                                        .to_string(),
                                    media_id: item["media_id"].as_i64(),
                                    scene_position: sp,
                                    position: pos,
                                    sha256: item["sha256"].as_str().map(ToString::to_string),
                                    ..Default::default()
                                });
                            }
                        }
                        updated += 1;
                    }
                }
                if updated == 0 {
                    return Err(EditorError::invalid_input("未匹配到任何可标注的视频片段"));
                }
                super::model::push_project_snapshot(project, "标注真实场次锚点");
                project.tracks = tmp.tracks;
                project.revision = project.revision.saturating_add(1);
                project.touch();
                Ok(json!({
                    "revision": project.revision,
                    "updated": updated,
                    "scene_spans": super::script_context::video_scene_spans(project)
                }))
            } else {
                unreachable!()
            }
        }
        "clip.trim" => {
            let clip_id = req_str(params, "clip_id")?;
            let new_duration_ms = params["new_duration_ms"]
                .as_u64()
                .ok_or_else(|| EditorError::invalid_input("缺少必填整数参数: new_duration_ms"))?;
            let new_source_in_ms = params["new_source_in_ms"].as_u64();
            apply_direct_op(
                project,
                format!("修剪视频片段 {clip_id}"),
                EditOp::TrimClip {
                    clip_id: clip_id.to_string(),
                    new_start_ms: Some(params["new_start_ms"].as_u64().ok_or_else(|| {
                        EditorError::invalid_input("缺少必填整数参数: new_start_ms")
                    })?),
                    new_source_in_ms,
                    new_duration_ms,
                },
            )?;
            Ok(json!({
                "revision": project.revision,
                "total_duration_ms": project.total_duration_ms()
            }))
        }
        "clip.transform" => {
            let clip_id = req_str(params, "clip_id")?;
            let Some(vtrack) = project.primary_video_track() else {
                return Err(EditorError::not_found("当前工程缺少主视频轨 V1"));
            };
            if vtrack.locked {
                return Err(EditorError::locked_target("主视频轨已锁定，无法变换片段"));
            }
            let Some(clip) = vtrack.clips.iter().find(|c| c.clip_id == clip_id) else {
                return Err(EditorError::not_found(format!("未找到视频片段: {clip_id}")));
            };
            if clip.locked {
                return Err(EditorError::locked_target("片段已锁定，无法变换"));
            }
            let next_flip = params["flip_horizontal"].as_bool().unwrap_or(clip.flip_horizontal);
            let next_rot = params["rotation"]
                .as_u64()
                .map(|r| match r % 360 {
                    90 => 90u16,
                    180 => 180u16,
                    270 => 270u16,
                    _ => 0u16,
                })
                .unwrap_or(clip.rotation);
            push_project_snapshot(project, format!("变换片段 {clip_id}"));
            if let Some(vt) = project.primary_video_track_mut() {
                if let Some(target) = vt.clips.iter_mut().find(|c| c.clip_id == clip_id) {
                    target.flip_horizontal = next_flip;
                    target.rotation = next_rot;
                }
            }
            project.revision = project.revision.saturating_add(1);
            project.touch();
            Ok(json!({
                "revision": project.revision,
                "clip_id": clip_id,
                "flip_horizontal": next_flip,
                "rotation": next_rot
            }))
        }
        "clip.reorder" => {
            let clip_id = req_str(params, "clip_id")?;
            let target_idx = params["target_index"]
                .as_u64()
                .ok_or_else(|| EditorError::invalid_input("缺少必填参数: target_index"))?
                as usize;
            let Some(vtrack) = project.primary_video_track() else {
                return Err(EditorError::not_found("当前工程缺少主视频轨 V1"));
            };
            if vtrack.locked {
                return Err(EditorError::locked_target("主视频轨已锁定，无法调整顺序"));
            }
            let Some(from_idx) = vtrack.clips.iter().position(|c| c.clip_id == clip_id) else {
                return Err(EditorError::not_found(format!("未找到视频片段: {clip_id}")));
            };
            let clamped = target_idx.min(vtrack.clips.len().saturating_sub(1));
            if from_idx != clamped {
                push_project_snapshot(project, format!("调整片段顺序 {clip_id}"));
                let old_bounds: std::collections::HashMap<String, (u64, u64)> = project
                    .primary_video_track()
                    .map(|vt| {
                        vt.clips
                            .iter()
                            .map(|c| (c.clip_id.clone(), (c.start_ms, c.end_ms())))
                            .collect()
                    })
                    .unwrap_or_default();
                let mut clip_map: Vec<(u64, u64, u64)> = Vec::new();
                let mut last_clip_id: Option<String> = None;
                if let Some(vt) = project.primary_video_track_mut() {
                    let moved = vt.clips.remove(from_idx);
                    vt.clips.insert(clamped, moved);
                    let mut cursor = 0u64;
                    for c in &mut vt.clips {
                        if let Some(&(os, oe)) = old_bounds.get(&c.clip_id) {
                            clip_map.push((os, oe, cursor));
                        }
                        c.start_ms = cursor;
                        cursor = cursor.saturating_add(c.duration_ms);
                    }
                    last_clip_id = vt.clips.last().map(|c| c.clip_id.clone());
                }
                for sub in &mut project.subtitles {
                    if let Some((ns, ne, _)) = remap_span_by_clips(sub.start_ms, sub.end_ms, &clip_map) {
                        sub.start_ms = ns;
                        sub.end_ms = ne;
                    }
                }
                project.subtitles.sort_by_key(|c| (c.start_ms, c.end_ms));
                for ov in &mut project.overlays {
                    if let Some((ns, ne, _)) = remap_span_by_clips(ov.start_ms, ov.end_ms, &clip_map) {
                        ov.start_ms = ns;
                        ov.end_ms = ne;
                    }
                }
                project.overlays.sort_by_key(|o| (o.start_ms, o.end_ms));
                for ac in &mut project.audio_clips {
                    if ac.track_id == "a3" {
                        continue;
                    }
                    if let Some((ns, ne, head_cut)) =
                        remap_span_by_clips(ac.start_ms, ac.end_ms(), &clip_map)
                    {
                        if head_cut > 0 {
                            let src_adv = ((head_cut as f64) * ac.speed.max(0.1)).round() as u64;
                            ac.source_in_ms = ac.source_in_ms.saturating_add(src_adv);
                        }
                        ac.start_ms = ns;
                        ac.duration_ms = ne.saturating_sub(ns).max(1);
                    }
                }
                project
                    .audio_clips
                    .sort_by(|a, b| a.track_id.cmp(&b.track_id).then_with(|| a.start_ms.cmp(&b.start_ms)));
                for m in &mut project.markers {
                    if let Some(new_at) = remap_point_by_clips(m.at_ms, &clip_map) {
                        m.at_ms = new_at;
                    }
                }
                project.markers.sort_by_key(|m| m.at_ms);
                if let Some(ref last_id) = last_clip_id {
                    project.time_jumps.retain(|tj| &tj.after_clip_id != last_id);
                }
                invalidate_v1_edit_caches(project);
                project.revision = project.revision.saturating_add(1);
                project.touch();
            }
            Ok(json!({
                "revision": project.revision,
                "clip_id": clip_id,
                "target_index": clamped,
                "total_duration_ms": project.total_duration_ms()
            }))
        }
        "clip.paste" => {
            let kind = opt_str(params, "kind").unwrap_or("video");
            let clip_id = req_str(params, "clip_id")?;
            if kind == "audio" {
                let Some(src) = project.audio_clips.iter().find(|c| c.clip_id == clip_id).cloned() else {
                    return Err(EditorError::not_found(format!("未找到音频片段: {clip_id}")));
                };
                let count = project.audio_clips.iter().filter(|c| c.track_id == src.track_id).count();
                if count + 1 > MAX_TRACK_CLIPS {
                    return Err(EditorError::track_clip_limit(&src.track_id, count + 1));
                }
                let at_ms = params["at_ms"].as_u64().unwrap_or_else(|| src.end_ms());
                let new_id = stable_uuid(
                    &project.project_id,
                    &format!("acopy:{clip_id}:{at_ms}:{}", project.revision),
                );
                let mut cloned = src;
                cloned.clip_id = new_id.clone();
                cloned.word_anchor=None;
                cloned.start_ms = at_ms;
                cloned.locked = false;
                push_project_snapshot(project, "粘贴音频片段");
                project.audio_clips.push(cloned);
                project.audio_clips.sort_by(|a, b| a.track_id.cmp(&b.track_id).then_with(|| a.start_ms.cmp(&b.start_ms)));
                project.revision = project.revision.saturating_add(1);
                project.touch();
                Ok(json!({ "revision": project.revision, "clip_id": new_id, "kind": "audio" }))
            } else {
                let Some(vtrack) = project.primary_video_track() else {
                    return Err(EditorError::not_found("当前工程缺少主视频轨 V1"));
                };
                if vtrack.locked {
                    return Err(EditorError::locked_target("主视频轨已锁定，无法粘贴片段"));
                }
                if vtrack.clips.len() + 1 > MAX_TRACK_CLIPS {
                    return Err(EditorError::track_clip_limit("v1", vtrack.clips.len() + 1));
                }
                let Some(pos) = vtrack.clips.iter().position(|c| c.clip_id == clip_id) else {
                    return Err(EditorError::not_found(format!("未找到视频片段: {clip_id}")));
                };
                let mut cloned = vtrack.clips[pos].clone();
                let new_id = stable_uuid(
                    &project.project_id,
                    &format!("vcopy:{clip_id}:{}", project.revision),
                );
                cloned.clip_id = new_id.clone();
                cloned.locked = false;
                let ins_at = vtrack.clips[pos].end_ms();
                let ins_dur = cloned.duration_ms;
                push_project_snapshot(project, "粘贴视频片段");
                if let Some(vt) = project.primary_video_track_mut() {
                    vt.clips.insert(pos + 1, cloned);
                    let mut cursor = 0u64;
                    for c in &mut vt.clips {
                        c.start_ms = cursor;
                        cursor = cursor.saturating_add(c.duration_ms);
                    }
                }
                for sub in &mut project.subtitles {
                    if sub.start_ms >= ins_at {
                        sub.start_ms = sub.start_ms.saturating_add(ins_dur);
                        sub.end_ms = sub.end_ms.saturating_add(ins_dur);
                    }
                }
                for ov in &mut project.overlays {
                    if ov.start_ms >= ins_at {
                        ov.start_ms = ov.start_ms.saturating_add(ins_dur);
                        ov.end_ms = ov.end_ms.saturating_add(ins_dur);
                    }
                }
                for ac in &mut project.audio_clips {
                    if ac.start_ms >= ins_at {
                        ac.start_ms = ac.start_ms.saturating_add(ins_dur);
                    }
                }
                for m in &mut project.markers {
                    if m.at_ms >= ins_at {
                        m.at_ms = m.at_ms.saturating_add(ins_dur);
                    }
                }
                if let Some(ref mut sp) = project.score_plan {
                    for cue in &mut sp.cues {
                        if cue.start_ms >= ins_at {
                            cue.start_ms = cue.start_ms.saturating_add(ins_dur);
                            cue.end_ms = cue.end_ms.saturating_add(ins_dur);
                        }
                    }
                }
                invalidate_v1_edit_caches(project);
                project.revision = project.revision.saturating_add(1);
                project.touch();
                Ok(json!({ "revision": project.revision, "clip_id": new_id, "kind": "video", "total_duration_ms": project.total_duration_ms() }))
            }
        }
        "clip.remove" => {
            let clip_id = req_str(params, "clip_id")?;
            let Some(vtrack) = project.primary_video_track() else {
                return Err(EditorError::not_found("当前工程缺少主视频轨 V1"));
            };
            if vtrack.locked {
                return Err(EditorError::locked_target("主视频轨已锁定，无法删除片段"));
            }
            if vtrack.clips.len() <= 1 {
                return Err(EditorError::invalid_input("主画面至少需要保留 1 个视频片段"));
            }
            let Some(pos) = vtrack.clips.iter().position(|c| c.clip_id == clip_id) else {
                return Err(EditorError::not_found(format!("未找到视频片段: {clip_id}")));
            };
            if vtrack.clips[pos].locked {
                return Err(EditorError::locked_target("片段已锁定，请先解锁再删除"));
            }
            let label = vtrack.clips[pos].label.clone();
            let rem_s = vtrack.clips[pos].start_ms;
            let rem_e = vtrack.clips[pos].end_ms();
            let rem_len = rem_e.saturating_sub(rem_s);
            let prev_clip_id = (pos > 0).then(|| vtrack.clips[pos - 1].clip_id.clone());
            push_project_snapshot(project, format!("删除视频片段 {label}"));
            if let Some(vt) = project.primary_video_track_mut() {
                vt.clips.remove(pos);
                let mut cursor = 0u64;
                for c in &mut vt.clips {
                    c.start_ms = cursor;
                    cursor = cursor.saturating_add(c.duration_ms);
                }
            }
            project.subtitles = super::draft::ripple_timed_items(
                &project.subtitles,
                rem_s,
                rem_e,
                |c| (c.start_ms, c.end_ms),
                |c, ns, ne| super::model::SubtitleCue {
                    start_ms: ns,
                    end_ms: ne,
                    ..c.clone()
                },
            );
            project.overlays = super::draft::ripple_timed_items(
                &project.overlays,
                rem_s,
                rem_e,
                |o| (o.start_ms, o.end_ms),
                |o, ns, ne| super::model::OverlayItem {
                    start_ms: ns,
                    end_ms: ne,
                    ..o.clone()
                },
            );
            super::draft::ripple_audio(project,rem_s,rem_e)?;
            if let Some(ref mut sp) = project.score_plan {
                sp.cues = super::draft::ripple_timed_items(
                    &sp.cues,
                    rem_s,
                    rem_e,
                    |c| (c.start_ms, c.end_ms),
                    |c, ns, ne| {
                        let mut next = c.clone();
                        next.start_ms = ns;
                        next.end_ms = ne;
                        next
                    },
                );
            }
            project.markers.retain_mut(|m| {
                if m.at_ms >= rem_s && m.at_ms < rem_e {
                    return false;
                }
                if m.at_ms >= rem_e {
                    m.at_ms = m.at_ms.saturating_sub(rem_len);
                }
                true
            });
            if let Some(ctx) = project.script_context.as_mut() {
                for sc in &mut ctx.scenes {
                    if let Some(ref cid) = sc.cue_id {
                        if !project.subtitles.iter().any(|s| &s.cue_id == cid) {
                            sc.cue_id = None;
                        }
                    }
                }
            }
            let remaining_len = project.primary_video_track().map_or(0, |t| t.clips.len());
            project.time_jumps.retain_mut(|tj| {
                if tj.after_clip_id == clip_id {
                    if pos < remaining_len {
                        if let Some(ref prev_id) = prev_clip_id {
                            tj.after_clip_id = prev_id.clone();
                            return true;
                        }
                    }
                    return false;
                }
                true
            });
            invalidate_v1_edit_caches(project);
            project.revision = project.revision.saturating_add(1);
            project.touch();
            Ok(json!({ "revision": project.revision, "removed_clip_id": clip_id, "total_duration_ms": project.total_duration_ms() }))
        }
        "audio.detach_original" => {
            let tools = resolve_ffmpeg_tools()?;
            let requested_clip = opt_str(params, "clip_id").map(ToString::to_string);
            let Some(vtrack) = project.primary_video_track() else {
                return Err(EditorError::not_found("当前工程缺少主视频轨 V1"));
            };
            if vtrack.locked {
                return Err(EditorError::locked_target("主视频轨已锁定，无法分离音频"));
            }
            let target = match requested_clip {
                Some(ref cid) => vtrack.clips.iter().find(|c| &c.clip_id == cid),
                None => vtrack.clips.iter().find(|c| {
                    !c.muted
                        && project
                            .find_media(&c.media_id)
                            .is_some_and(|m| m.has_audio)
                }),
            }
            .cloned()
            .ok_or_else(|| EditorError::invalid_input("未找到可分离音频的视频片段"))?;
            if target.locked {
                return Err(EditorError::locked_target("片段已锁定，无法分离音频"));
            }
            let asset = project
                .find_media(&target.media_id)
                .ok_or_else(|| EditorError::not_found("找不到对应视频源文件"))?
                .clone();
            if !asset.has_audio {
                return Err(EditorError::invalid_input("该视频片段不包含原声音轨"));
            }
            let out_dir = work_dir.join("detached");
            std::fs::create_dir_all(&out_dir)
                .map_err(|e| EditorError::io_error(format!("创建分离音频目录失败: {e}")))?;
            let out_path = out_dir.join(format!("detach_{}_{}.wav", target.clip_id, project.revision));
            let src_start = format!("{:.3}", target.source_in_ms as f64 / 1000.0);
            let src_dur = format!("{:.3}", (target.source_used_ms() as f64 / 1000.0).max(0.05));
            let status = super::ffmpeg::make_command(&tools.ffmpeg_bin)
                .args([
                    "-y",
                    "-ss",
                    &src_start,
                    "-t",
                    &src_dur,
                    "-i",
                    &asset.path,
                    "-vn",
                    "-ac",
                    "2",
                    "-ar",
                    "48000",
                    "-c:a",
                    "pcm_s16le",
                ])
                .arg(&out_path)
                .status()
                .map_err(|e| EditorError::io_error(format!("调用 FFmpeg 分离音频失败: {e}")))?;
            if !status.success() || !out_path.is_file() {
                return Err(EditorError::io_error("分离原声音频失败，请检查源文件音轨"));
            }
            let (probed_ms, waveform_peaks) = probe_audio_file(&tools, &out_path)?;
            let clean_path = dunce::simplified(&out_path).display().to_string();
            let aclip_id = stable_uuid(
                &project.project_id,
                &format!("detach:{}:{}", target.clip_id, project.revision),
            );
            let audio_clip = AudioClip {
                word_anchor: None,
                clip_id: aclip_id,
                track_id: "a2".to_string(),
                label: format!("原声 · {}", target.label),
                path: clean_path,
                start_ms: target.start_ms,
                duration_ms: target.duration_ms,
                source_in_ms: 0,
                source_duration_ms: probed_ms,
                speed: target.speed,
                volume: target.volume,
                muted: false,
                locked: false,
                fade_in_ms: target.fade_in_ms,
                fade_out_ms: target.fade_out_ms,
                gain_points: Vec::new(),
                subtitle_cue_id: None,
                voice_name: Some("分离原声".to_string()),
                provider: Some("detached".to_string()),
                stem_origin: Some("separated".to_string()),
                waveform_peaks,
            };
            push_project_snapshot(project, format!("分离音频 {}", target.label));
            if let Some(vt) = project.primary_video_track_mut() {
                if let Some(vc) = vt.clips.iter_mut().find(|c| c.clip_id == target.clip_id) {
                    vc.muted = true;
                }
            }
            project.audio_clips.push(audio_clip.clone());
            project.audio_clips.sort_by(|a, b| a.track_id.cmp(&b.track_id).then_with(|| a.start_ms.cmp(&b.start_ms)));
            project.revision = project.revision.saturating_add(1);
            project.touch();
            Ok(json!({
                "revision": project.revision,
                "detached_clip_id": target.clip_id,
                "audio_clip": audio_clip
            }))
        }
        "project.set_aspect" => {
            let ratio = req_str(params, "aspect_ratio")?;
            let (rw, rh) = match ratio {
                "16:9" => (16.0_f64, 9.0_f64),
                "9:16" => (9.0_f64, 16.0_f64),
                "1:1" => (1.0_f64, 1.0_f64),
                "3:4" => (3.0_f64, 4.0_f64),
                "4:3" => (4.0_f64, 3.0_f64),
                "21:9" => (21.0_f64, 9.0_f64),
                _ => return Err(EditorError::invalid_input(format!("不支持的画幅比例: {ratio}"))),
            };
            let long_edge = project.width.max(project.height).max(480) as f64;
            let (new_w, new_h) = if rw >= rh {
                (
                    ((long_edge / 2.0).round() as u32 * 2).max(2),
                    (((long_edge * rh / rw) / 2.0).round() as u32 * 2).max(2),
                )
            } else {
                (
                    (((long_edge * rw / rh) / 2.0).round() as u32 * 2).max(2),
                    ((long_edge / 2.0).round() as u32 * 2).max(2),
                )
            };
            let safe_zone = if rw < rh { "short_drama_vertical" } else { "standard" };
            push_project_snapshot(project, format!("切换画幅 {ratio}"));
            project.aspect_ratio = ratio.to_string();
            project.width = new_w;
            project.height = new_h;
            project.platform_safe_zone = safe_zone.to_string();
            project.revision = project.revision.saturating_add(1);
            project.touch();
            Ok(json!({
                "revision": project.revision,
                "aspect_ratio": project.aspect_ratio,
                "width": project.width,
                "height": project.height,
                "platform_safe_zone": project.platform_safe_zone
            }))
        }
        "audio.trim" => {
            let clip_id = req_str(params, "clip_id")?;
            let new_duration_ms = params["new_duration_ms"]
                .as_u64()
                .ok_or_else(|| EditorError::invalid_input("缺少必填整数参数: new_duration_ms"))?;
            let new_start_ms = params["new_start_ms"].as_u64();
            let new_source_in_ms = params["new_source_in_ms"].as_u64();
            apply_direct_op(
                project,
                format!("修剪音频片段 {clip_id}"),
                EditOp::TrimAudioClip {
                    clip_id: clip_id.to_string(),
                    new_start_ms,
                    new_source_in_ms,
                    new_duration_ms,
                },
            )?;
            let clip = project
                .audio_clips
                .iter()
                .find(|c| c.clip_id == clip_id)
                .cloned();
            Ok(json!({
                "revision": project.revision,
                "clip": clip
            }))
        }
        "audio.envelope" => {
            let clip_id = req_str(params, "clip_id")?;
            let volume = params["volume"].as_f64();
            let fade_in_ms = params["fade_in_ms"].as_u64();
            let fade_out_ms = params["fade_out_ms"].as_u64();
            let gain_points: Option<Vec<GainPoint>> = if params["gain_points"].is_null() {
                None
            } else {
                Some(
                    serde_json::from_value(params["gain_points"].clone()).map_err(|err| {
                        EditorError::invalid_input(format!("gain_points 格式无效: {err}"))
                    })?,
                )
            };
            apply_direct_op(
                project,
                format!("调整音频包络 {clip_id}"),
                EditOp::SetAudioEnvelope {
                    clip_id: clip_id.to_string(),
                    volume,
                    fade_in_ms,
                    fade_out_ms,
                    gain_points,
                },
            )?;
            let clip = project
                .audio_clips
                .iter()
                .find(|c| c.clip_id == clip_id)
                .cloned();
            Ok(json!({
                "revision": project.revision,
                "clip": clip
            }))
        }
        "marker.upsert" => {
            let at_ms = params["at_ms"]
                .as_u64()
                .ok_or_else(|| EditorError::invalid_input("缺少必填整数参数: at_ms"))?;
            let label = opt_str(params, "label").unwrap_or("标记").to_string();
            let marker_id = opt_str(params, "marker_id").map(ToString::to_string);
            let color = opt_str(params, "color").map(ToString::to_string);
            apply_direct_op(
                project,
                format!("设置时间轴标记 {label}"),
                EditOp::UpsertMarker {
                    marker_id,
                    at_ms,
                    label,
                    color,
                },
            )?;
            Ok(json!({
                "revision": project.revision,
                "markers": project.markers
            }))
        }
        "marker.remove" => {
            let marker_id = req_str(params, "marker_id")?;
            apply_direct_op(
                project,
                format!("删除时间轴标记 {marker_id}"),
                EditOp::RemoveMarker {
                    marker_id: marker_id.to_string(),
                },
            )?;
            Ok(json!({
                "revision": project.revision,
                "removed_marker_id": marker_id,
                "markers": project.markers
            }))
        }
        "overlay.list" => {
            let slot_filter = opt_str(params, "slot_type");
            let items: Vec<&super::model::OverlayItem> = project
                .overlays
                .iter()
                .filter(|o| slot_filter.is_none_or(|st| o.slot_type == st))
                .collect();
            Ok(json!({
                "revision": project.revision,
                "pack_code": project.packaging.pack_code,
                "count": items.len(),
                "overlays": items
            }))
        }
        "overlay.add" => {
            if is_overlay_track_locked(project) {
                return Err(EditorError::locked_target("包装轨已锁定，请先解锁"));
            }
            let slot_type = opt_str(params, "slot_type").unwrap_or("plot_caption");
            validate_overlay_slot_type(slot_type)?;
            let text = req_str(params, "text")?;
            let start_ms = params["start_ms"]
                .as_u64()
                .ok_or_else(|| EditorError::invalid_input("缺少必填整数参数: start_ms"))?;
            let end_ms = params["end_ms"]
                .as_u64()
                .or_else(|| {
                    params["duration_ms"]
                        .as_u64()
                        .map(|d| start_ms.saturating_add(d))
                })
                .ok_or_else(|| EditorError::invalid_input("请提供 end_ms 或 duration_ms"))?;
            if end_ms <= start_ms {
                return Err(EditorError::invalid_input("end_ms 必须大于 start_ms"));
            }
            let pack_code = opt_str(params, "pack_code")
                .map(ToString::to_string)
                .unwrap_or_else(|| resolve_default_pack_code(project));
            let anchor = match opt_str(params, "anchor") {
                Some(raw) => parse_nine_grid_anchor(raw)?,
                None => resolve_default_overlay_anchor(&pack_code, slot_type),
            };
            let mut design = super::styles::Design::default();
            design.pack_code = Some(pack_code.clone());
            design.animation = Some(opt_str(params, "animation").unwrap_or("auto").to_string());
            if let Some(fields_obj) = params["fields"].as_object() {
                for (k, v) in fields_obj {
                    if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                        design.fields.insert(k.clone(), s.to_string());
                    }
                }
            }
            if let Some(orient) = opt_str(params, "orientation") {
                design.theme_overrides.orientation = Some(orient.to_string());
            }
            if let Some(scale) = params["scale"].as_f64() {
                if !scale.is_finite() || !(0.5..=2.0).contains(&scale) {
                    return Err(EditorError::invalid_input("scale 必须在 0.5 到 2.0 之间"));
                }
                design.theme_overrides.scale = Some(scale as f32);
            }
            let overlay_id = opt_str(params, "overlay_id").map(ToString::to_string);
            let before_ids: std::collections::HashSet<String> = project
                .overlays
                .iter()
                .map(|o| o.overlay_id.clone())
                .collect();
            apply_direct_op(
                project,
                format!("添加包装「{}」", text.chars().take(24).collect::<String>()),
                EditOp::AddOverlay {
                    overlay_id: overlay_id.clone(),
                    slot_type: Some(slot_type.to_string()),
                    text: text.to_string(),
                    start_ms,
                    end_ms,
                    anchor,
                    design: Some(design),
                    style_preset: Some(pack_code),
                    fg_color: None,
                    bg_color: None,
                },
            )?;
            let added = overlay_id
                .as_deref()
                .and_then(|id| project.overlays.iter().find(|o| o.overlay_id == id))
                .or_else(|| project.overlays.iter().find(|o| !before_ids.contains(&o.overlay_id)))
                .cloned();
            if slot_type == "character_intro" {
                let norm = |s: &str| {
                    s.chars()
                        .filter(|c| !c.is_whitespace())
                        .flat_map(char::to_lowercase)
                        .collect::<String>()
                };
                let added_key = norm(text);
                project
                    .pending_intro_reviews
                    .retain(|item| norm(&item.name) != added_key);
            }
            Ok(json!({
                "revision": project.revision,
                "overlay": added,
                "count": project.overlays.len()
            }))
        }
        "overlay.update" => {
            if is_overlay_track_locked(project) {
                return Err(EditorError::locked_target("包装轨已锁定，请先解锁"));
            }
            let overlay_id = req_str(params, "overlay_id")?;
            let existing = project
                .overlays
                .iter()
                .find(|o| o.overlay_id == overlay_id)
                .cloned()
                .ok_or_else(|| EditorError::not_found(format!("未找到花字包装: {overlay_id}")))?;
            let slot_type = match opt_str(params, "slot_type") {
                Some(st) => {
                    validate_overlay_slot_type(st)?;
                    st.to_string()
                }
                None => existing.slot_type.clone(),
            };
            let text = opt_str(params, "text")
                .map(ToString::to_string)
                .unwrap_or_else(|| existing.text.clone());
            let start_param = params["start_ms"].as_u64();
            let start_ms = start_param.unwrap_or(existing.start_ms);
            let end_ms = if let Some(e) = params["end_ms"].as_u64() {
                e
            } else if let Some(d) = params["duration_ms"].as_u64() {
                start_ms.saturating_add(d)
            } else if start_param.is_some() {
                start_ms.saturating_add(existing.end_ms.saturating_sub(existing.start_ms))
            } else {
                existing.end_ms
            };
            if end_ms <= start_ms {
                return Err(EditorError::invalid_input("end_ms 必须大于 start_ms"));
            }
            let anchor = match opt_str(params, "anchor") {
                Some(raw) => parse_nine_grid_anchor(raw)?,
                None => existing.anchor,
            };
            let mut design = existing.design.clone().unwrap_or_default();
            if let Some(code) = opt_str(params, "pack_code") {
                design.pack_code = Some(code.to_string());
            } else if design.pack_code.is_none() && !existing.style_preset.is_empty() {
                design.pack_code = Some(existing.style_preset.clone());
            }
            if let Some(anim) = opt_str(params, "animation") {
                design.animation = Some(anim.to_string());
            }
            if let Some(fields_obj) = params["fields"].as_object() {
                for (k, v) in fields_obj {
                    match v.as_str() {
                        Some(s) if s.trim().is_empty() => {
                            design.fields.remove(k);
                        }
                        Some(s) => {
                            design.fields.insert(k.clone(), s.trim().to_string());
                        }
                        None if v.is_null() => {
                            design.fields.remove(k);
                        }
                        _ => {}
                    }
                }
            }
            if let Some(orient) = opt_str(params, "orientation") {
                design.theme_overrides.orientation = Some(orient.to_string());
            }
            if let Some(scale) = params["scale"].as_f64() {
                if !scale.is_finite() || !(0.5..=2.0).contains(&scale) {
                    return Err(EditorError::invalid_input("scale 必须在 0.5 到 2.0 之间"));
                }
                design.theme_overrides.scale = Some(scale as f32);
            }
            let preset = design
                .pack_code
                .clone()
                .unwrap_or_else(|| existing.style_preset.clone());
            apply_direct_op(
                project,
                format!("更新包装「{}」", text.chars().take(24).collect::<String>()),
                EditOp::AddOverlay {
                    overlay_id: Some(overlay_id.to_string()),
                    slot_type: Some(slot_type),
                    text,
                    start_ms,
                    end_ms,
                    anchor,
                    design: Some(design),
                    style_preset: Some(preset),
                    fg_color: None,
                    bg_color: None,
                },
            )?;
            let updated = project
                .overlays
                .iter()
                .find(|o| o.overlay_id == overlay_id)
                .cloned();
            Ok(json!({
                "revision": project.revision,
                "overlay": updated,
                "count": project.overlays.len()
            }))
        }
        "overlay.delete" | "overlay.remove" => {
            if is_overlay_track_locked(project) {
                return Err(EditorError::locked_target("包装轨已锁定，请先解锁"));
            }
            let overlay_id = req_str(params, "overlay_id")?;
            apply_direct_op(
                project,
                format!("删除包装 {overlay_id}"),
                EditOp::RemoveOverlay {
                    overlay_id: overlay_id.to_string(),
                },
            )?;
            Ok(json!({
                "revision": project.revision,
                "removed_overlay_id": overlay_id,
                "count": project.overlays.len()
            }))
        }
        "audio.automix" => {
            let tools = resolve_ffmpeg_tools()?;
            automix::run_project_automix(&tools, project, params)
        }
        "audio.plan_cue_sfx" => {
            let requests: Vec<automix::CueSfxRequest> = serde_json::from_value(
                params.get("requests").cloned().unwrap_or_else(|| json!([])),
            )
            .map_err(|e| EditorError::invalid_input(format!("提示音请求参数无效: {e}")))?;
            let speech_spans = automix::dialogue_focus_spans(project);
            let max_shift_ms = params["max_shift_ms"].as_u64().unwrap_or(350);
            let min_duration_ms = params["min_duration_ms"].as_u64().unwrap_or(120);
            let apply = params["apply"].as_bool().unwrap_or(false);
            let placements = automix::plan_cue_sfx_placements(
                &speech_spans,
                project.rendered_total_duration_ms(),
                &requests,
                max_shift_ms,
                min_duration_ms,
            );
            if apply {
                push_project_snapshot(project, "自动落位剧情提示音");
                for (req, pl) in requests.iter().zip(placements.iter()) {
                    let (Some(start_ms), Some(path)) = (pl.placed_start_ms, req.path.as_deref()) else {
                        continue;
                    };
                    if !matches!(pl.status.as_str(), "placed" | "shifted" | "shortened") || pl.placed_duration_ms < 40 {
                        continue;
                    }
                    project.audio_clips.push(AudioClip {
                        word_anchor: None,
                        clip_id: req.cue_id.clone(),
                        track_id: "a6".to_string(),
                        label: req.label.clone().unwrap_or_else(|| pl.category.clone()),
                        path: path.to_string(),
                        start_ms,
                        duration_ms: pl.placed_duration_ms,
                        source_in_ms: 0,
                        source_duration_ms: pl.placed_duration_ms,
                        speed: 1.0,
                        volume: 1.0,
                        muted: false,
                        locked: false,
                        fade_in_ms: 20.min(pl.placed_duration_ms / 4),
                        fade_out_ms: 40.min(pl.placed_duration_ms / 4),
                        gain_points: Vec::new(),
                        subtitle_cue_id: None,
                        voice_name: None,
                        provider: Some("cue_sfx_auto".to_string()),
                        stem_origin: req.stem_origin.clone().or_else(|| Some("library".to_string())),
                        waveform_peaks: Vec::new(),
                    });
                }
                project.revision = project.revision.saturating_add(1);
                project.touch();
            }
            Ok(json!({
                "revision": project.revision,
                "applied": apply,
                "placements": placements
            }))
        }
        "structure.set_time_jumps" => {
            let jumps: Vec<super::model::TimeJumpInsert> = serde_json::from_value(
                params.get("time_jumps").cloned().unwrap_or_else(|| json!([])),
            )
            .map_err(|e| EditorError::invalid_input(format!("跳时转场卡配置无效: {e}")))?;
            push_project_snapshot(project, "更新跳时转场卡");
            project.time_jumps = jumps;
            project.revision = project.revision.saturating_add(1);
            project.touch();
            Ok(json!({
                "revision": project.revision,
                "time_jumps": project.time_jumps,
                "rendered_total_duration_ms": project.rendered_total_duration_ms()
            }))
        }
        "structure.set_ending_preset" => {
            let preset: Option<super::model::EpisodeEndingPreset> = if params.get("ending_preset").is_none_or(|v| v.is_null()) {
                None
            } else {
                Some(
                    serde_json::from_value(params["ending_preset"].clone())
                        .map_err(|e| EditorError::invalid_input(format!("片尾预设配置无效: {e}")))?,
                )
            };
            push_project_snapshot(project, "更新统一分集片尾");
            project.ending_preset = preset;
            project.revision = project.revision.saturating_add(1);
            project.touch();
            Ok(json!({
                "revision": project.revision,
                "ending_preset": project.ending_preset,
                "rendered_total_duration_ms": project.rendered_total_duration_ms()
            }))
        }
        "rhythm.analyze" => {
            let tools = resolve_ffmpeg_tools()?;
            rhythm::analyze_project_rhythm(&tools, project, params)
        }
        "rhythm.plan" => {
            let tools = resolve_ffmpeg_tools()?;
            rhythm::plan_project_rhythm(&tools, project, params)
        }
        "render.mp4" => {
            // 商业版免费用户允许导出带试用水印 MP4；无水印由 render.rs 经 resolve_export_security_policy 裁决。
            let tools = resolve_ffmpeg_tools()?;
            let default_out = project_path
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join(format!("{}_exported.mp4", sanitize_file_stem(&project.name)));
            let output_path = opt_str(params, "output_path")
                .map(PathBuf::from)
                .unwrap_or(default_out);
            let target_lufs = params["target_lufs"].as_f64();
            let (tmp,dest)=super::workspace::stage(&output_path)?;
            let mut report = render_project_mp4(&tools, project, &tmp, &work_dir, target_lufs)?;
            super::workspace::enqueue(project,&tmp,&dest)?;
            report.output_path=dunce::simplified(&dest).display().to_string();
            if let Some(r)=project.last_delivery.as_mut(){r.output_path=report.output_path.clone();}
            project.last_render=Some(report.clone());
            serde_json::to_value(report)
                .map_err(|e| EditorError::io_error(format!("序列化导出报告失败: {e}")))
        }
        "render.post_finish" => {
            super::entitlement::require_commercial_feature("export_clean_mp4")?;
            let tools = resolve_ffmpeg_tools()?;
            let default_out = project_path
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join(format!("{}_finished_30fps.mp4", sanitize_file_stem(&project.name)));
            let output_path = opt_str(params, "output_path")
                .map(PathBuf::from)
                .unwrap_or(default_out);
            let cfg_val = if params["config"].is_object() {
                params["config"].clone()
            } else {
                params.clone()
            };
            let mut cfg: super::post_finish::PostFinishConfig =
                serde_json::from_value(cfg_val).map_err(|_|EditorError::invalid_input("请核对精修帧率、补帧及降噪参数"))?;
            if let Some(fps) = params["target_fps"].as_f64() {
                cfg.target_fps = fps;
            }
            if let Some(lufs) = params["target_lufs"].as_f64() {
                cfg.target_lufs = Some(lufs);
            }
            let (tmp,dest)=super::workspace::stage(&output_path)?;
            let clock_dir=work_dir.join("finish-clocks");
            super::workspace::dir(&clock_dir)?;
            let pending=tempfile::tempdir_in(&clock_dir).map_err(super::workspace::io_error)?;
            let clock=pending.path().join("clock.mov");
            let mut report = super::post_finish::run_with_clock(
                &tools,
                project,
                &tmp,
                &work_dir,
                &cfg,
                Some(&clock),
            )?;
            let mut receipt=super::delivery::DeliveryReceipt::record(project,"render.post_finish",&tmp,report.passed,report.music_audit.as_ref())?;
            super::workspace::enqueue(project,&tmp,&dest)?;
            receipt.output_path=dunce::simplified(&dest).display().to_string();
            report.output_path=receipt.output_path.clone();
            let staged_report=report.verified_json_path.clone().map(PathBuf::from);
            if let Some(old)=report.verified_json_path.clone(){
                let side=dest.with_extension("verified.json");
                if side.exists(){return Err(super::workspace::conflict())}
                report.verified_json_path=Some(dunce::simplified(&side).display().to_string());
                super::workspace::write(Path::new(&old),&report)?;
                super::workspace::enqueue(project,Path::new(&old),&side)?;
            }
            receipt.bind_finish(&cfg,&report,staged_report.as_deref())?;
            let (staged_clock,clock_path)=super::workspace::stage(&clock_dir.join(format!("{}.mov",receipt.artifact_id)))?;
            std::fs::rename(&clock,&staged_clock).map_err(super::workspace::io_error)?;
            receipt.bind_clock(&staged_clock)?;
            super::workspace::enqueue(project,&staged_clock,&clock_path)?;
            project.last_delivery=Some(receipt);
            serde_json::to_value(report)
                .map_err(|e| EditorError::io_error(format!("序列化精修报告失败: {e}")))
        }
        "export.otio"|"export.fcpxml"|"export.premiere_xml"=>super::nle_export::export(project,project_path,&method[7..],params),
        "export.jianying" => {
            super::entitlement::require_commercial_feature("export_jianying")?;
            let write_local = params["write_local"].as_bool().unwrap_or(true);
            let custom_out = opt_str(params, "out_dir").map(PathBuf::from);
            let report = super::jianying::prepare_export(project, write_local, custom_out.as_deref(),
                opt_str(params,"overlay_mode") == Some("rendered_graphic"),true)?;
            serde_json::to_value(report)
                .map_err(|e| EditorError::io_error(format!("序列化剪映导出报告失败: {e}")))
        }
        "music.plan" | "music.arrange" => {
            let tools = resolve_ffmpeg_tools()?;
            super::story_music::plan(project, &tools, params, method == "music.arrange")
        }
        "music.audit" => {
            let tools = resolve_ffmpeg_tools().ok();
            let persist = params["persist_audit"].as_bool() == Some(true);
            let video = opt_str(params,"video_path").map(PathBuf::from).or_else(||
                if persist { super::music_audit::fresh_last_render_path(project) } else { None });
            let density = opt_str(params, "music_density").or_else(|| opt_str(params, "density"));
            let require_audition_receipt = params["require_audition_receipt"]
                .as_bool()
                .unwrap_or(false);
            let evidence = video.as_deref().and_then(|p| super::delivery::for_file(project, p));
            if let Some(id) = params["expected_artifact_id"].as_str() {
                if evidence.as_ref().is_none_or(|r| r.artifact_id != id) {
                    return Err(super::workspace::conflict());
                }
            }
            let mut audit = super::music_audit::audit_project_with_options(
                project,
                tools.as_ref(),
                video.as_deref(),
                density,
                super::music_audit::AuditOptions {
                    require_audition_receipt,
                    ..Default::default()
                },
            );
            let project_density = super::story_music::MusicDensity::resolve(None,
                project.audio_mix.music_density.as_deref(),super::script_context::current(project));
            // 不同密度的临时试听可以查看，不能用宽松档位替换当前项目的正式验收。
            let same_density = audit["music_density"] == project_density.as_str();
            let persist_audit = params["persist_audit"].as_bool().unwrap_or(video.is_some());
            if persist && (evidence.is_none() || !same_density) {
                return Err(EditorError::invalid_input("请核对当前成片和工程配乐密度后再保存质检结果"));
            }
            if persist_audit && !same_density {
                audit["receipt_status"] = json!("different_density");
            }
            if persist_audit && same_density {
                if let (Some(mut receipt), Some(path)) = (evidence, video.as_deref()) {
                    if super::delivery::for_file(project, path).as_ref() != Some(&receipt) {
                        return Err(EditorError::invalid_input("配乐核验期间成片已变更，请重新检查"));
                    }
                    receipt.set_music(&audit);
                    if receipt.kind == "render.mp4" {
                        if let Some(last) = project.last_render.as_mut() {
                            last.music_audit = Some(audit.clone());
                        }
                    }
                    project.last_delivery = Some(receipt);
                }
            }
            Ok(audit)
        }
        "score.cue_sheet" => scoring::build_project_cue_sheet(project, params),
        "score.auto_plan" => {
            let mut result = scoring::plan_episode_cloud_score(project, params)?;
            if params["persist"].as_bool().unwrap_or(false) {
                if let Some(sp) = scoring::score_plan_from_auto_plan(project, &result) {
                    push_project_snapshot(project, "规划并保存整集配乐决策");
                    project.score_plan = Some(sp.clone());
                    project.revision = project.revision.saturating_add(1);
                    project.touch();
                    result["score_plan"] = serde_json::to_value(sp).unwrap_or(Value::Null);
                    result["revision"] = json!(project.revision);
                }
            }
            Ok(result)
        }
        "score.save_plan" => {
            let raw = &params["score_plan"];
            let next_plan: Option<super::model::ScorePlan> = if raw.is_null() {
                None
            } else {
                let mut sp: super::model::ScorePlan = serde_json::from_value(raw.clone())
                    .map_err(|e| EditorError::invalid_input(format!("配乐决策数据无效: {e}")))?;
                super::model::validate_score_plan(&sp)?;
                if sp.source_key.is_empty() {
                    sp.source_key = super::model::compute_score_source_key(project);
                }
                Some(sp)
            };
            push_project_snapshot(
                project,
                if next_plan.is_some() {
                    "保存配乐决策"
                } else {
                    "移除配乐决策"
                },
            );
            project.score_plan = next_plan;
            project.revision = project.revision.saturating_add(1);
            project.touch();
            Ok(json!({
                "revision": project.revision,
                "score_plan": project.score_plan
            }))
        }
        "score.save_profile" => {
            let raw = &params["project_score"];
            let next_ps: Option<super::model::ProjectScore> = if raw.is_null() {
                None
            } else {
                let ps: super::model::ProjectScore = serde_json::from_value(raw.clone())
                    .map_err(|e| EditorError::invalid_input(format!("全剧定调数据无效: {e}")))?;
                super::model::validate_project_score(&ps)?;
                Some(ps)
            };
            push_project_snapshot(project, "保存全剧配乐定调");
            project.project_score = next_ps;
            project.revision = project.revision.saturating_add(1);
            project.touch();
            Ok(json!({
                "revision": project.revision,
                "project_score": project.project_score
            }))
        }
        "score.bank" => scoring::list_series_motif_bank(project, params),
        "score.batch" => {
            let tools = resolve_ffmpeg_tools()?;
            scoring::run_episode_cloud_score_batch(&tools, project, params)
        }
        "score.submit" => {
            let tools = resolve_ffmpeg_tools()?;
            scoring::submit_scoring_job(&tools, Some(project), params)
        }
        "score.import" => {
            let tools = resolve_ffmpeg_tools()?;
            scoring::import_scoring_job_to_project(&tools, project, params)
        }
        "score.separate" => {
            let tools = resolve_ffmpeg_tools()?;
            scoring::separate_project_audio(&tools, project, &work_dir, params)
        }
        "score.separate_local_status" => Ok(super::separation::mrx_model_status()),
        "score.separate_local" => {
            let tools = resolve_ffmpeg_tools()?;
            super::separation::separate_project_audio_local(&tools, project, &work_dir, params)
        }
        "export.stems" | "export.clips_zip" => {
            let tools=resolve_ffmpeg_tools()?;
            let suffix=if method=="export.clips_zip"{"clips"}else if params["mode"]=="jianying_bgm"{"jianying_bgm"}else{"stems"};
            let target=opt_str(params,"output_path").map(PathBuf::from).unwrap_or_else(||{
                project_path.parent().unwrap_or(Path::new(".")).join(format!("{}_{suffix}.zip",stems::sanitize_stem_prefix(&project.name)))
            });
            let (tmp,dest)=super::workspace::stage(&target)?;
            let mut config=params.clone();config["output_path"]=json!(tmp);
            let scratch=tmp.parent().ok_or_else(super::workspace::conflict)?;
            let report=if method=="export.stems"{
                let mut r=stems::export_project_stems(&tools,project,project_path,scratch,&config)?;
                r.zip_path=dunce::simplified(&dest).display().to_string();project.last_stems_export=Some(r.clone());json!(r)
            }else{
                let mut r=stems::export_project_clips_zip(&tools,project,project_path,scratch,&config)?;
                r.zip_path=dunce::simplified(&dest).display().to_string();project.last_clips_zip_export=Some(r.clone());json!(r)
            };
            super::workspace::enqueue(project,&tmp,&dest)?;
            Ok(report)
        }
        "library.status" => super::sound_library::status_summary_json(),
        "library.configure" => handle_library_configure(params),
        "library.search" => handle_library_search(params),
        "library.audition" => handle_library_audition(params),
        "audio.audition_join" => handle_audio_audition_join(project, params),
        "audio.audition_mix" => handle_audio_audition_mix(project, params),
        other => Err(EditorError::invalid_input(format!("未知命令: {other}"))),
    }
}

fn handle_library_configure(params: &Value) -> Result<Value, EditorError> {
    let data_root = super::model::editor_data_root()?;
    let action = opt_str(params, "action").unwrap_or("rescan");
    let parse_policy = |raw: Option<&str>| -> super::sound_library::LibraryRootPolicy {
        match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            Some("highlight_and_manual_only") => {
                super::sound_library::LibraryRootPolicy::HighlightAndManualOnly
            }
            _ => super::sound_library::LibraryRootPolicy::AutoAndManual,
        }
    };
    let (cfg, idx) = match action {
        "add_root" => {
            let path = req_str(params, "path")?;
            let policy = parse_policy(opt_str(params, "policy"));
            let label = opt_str(params, "label");
            super::sound_library::add_root_at(&data_root, path, policy, label)?
        }
        "remove_root" => {
            let path = req_str(params, "path")?;
            super::sound_library::remove_root_at(&data_root, path)?
        }
        "remove_managed_entry" => {
            let bank_id = params["bank_id"]
                .as_u64()
                .ok_or_else(|| EditorError::invalid_input("缺少 bank_id"))? as usize;
            super::sound_library::remove_managed_entry_at(&data_root, bank_id)?
        }
        "backfill_ai" => {
            let tools = resolve_ffmpeg_tools()?;
            let only_adopted = params["only_adopted"].as_bool().unwrap_or(false);
            let rep = scoring::backfill_historical_scoring_jobs_in(
                &data_root,
                &scoring::scoring_jobs_dir()?,
                &tools,
                only_adopted,
            )?;
            let cfg = super::sound_library::load_config_at(&data_root);
            let idx = super::sound_library::load_index_at(&data_root);
            let mut val = serde_json::to_value(super::sound_library::summarize_index(&cfg, &idx))
                .map_err(|e| EditorError::io_error(format!("序列化音库状态失败: {e}")))?;
            val["backfill"] = serde_json::to_value(rep)
                .map_err(|e| EditorError::io_error(format!("序列化历史归档报告失败: {e}")))?;
            return Ok(val);
        }
        "set_root_state" => {
            let path = req_str(params, "path")?;
            let enabled = params["enabled"].as_bool();
            let policy = opt_str(params, "policy").map(|s| parse_policy(Some(s)));
            super::sound_library::set_root_state_at(&data_root, path, enabled, policy)?
        }
        "rescan" => (
            super::sound_library::load_config_at(&data_root),
            super::sound_library::rescan_library_at(&data_root)?,
        ),
        other => {
            return Err(EditorError::invalid_input(format!(
                "不支持的音库配置操作: {other}"
            )))
        }
    };
    serde_json::to_value(super::sound_library::summarize_index(&cfg, &idx))
        .map_err(|e| EditorError::io_error(format!("序列化音库状态失败: {e}")))
}

fn handle_library_search(params: &Value) -> Result<Value, EditorError> {
    let data_root = super::model::editor_data_root()?;
    let tools = resolve_ffmpeg_tools().ok();
    let limit = params["limit"].as_u64().unwrap_or(24).clamp(1, 100) as usize;
    let items = super::sound_library::search_music_library_at(
        &data_root,
        tools.as_ref(),
        &super::sound_library::SearchRequest {
            query: params["query"].as_str().unwrap_or(""),
            style: params["style"].as_str().unwrap_or(""),
            mood_filter: opt_str(params, "mood"),
            vocal_filter: opt_str(params, "vocal_filter"),
            era_hint: opt_str(params, "era"),
            limit,
            include_highlight_only_roots: params["include_highlight_only_roots"]
                .as_bool()
                .unwrap_or(true),
        },
    )?;
    Ok(json!({
        "count": items.len(),
        "items": items
    }))
}

fn prune_audition_scratch(dir: &Path) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let now = std::time::SystemTime::now();
    let max_age = std::time::Duration::from_secs(24 * 3600);
    let mut files: Vec<(PathBuf, std::time::SystemTime)> = Vec::new();
    for entry in rd.flatten() {
        let p = entry.path();
        if !p.is_file() {
            continue;
        }
        let mtime = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(std::time::UNIX_EPOCH);
        if now.duration_since(mtime).is_ok_and(|age| age > max_age) {
            let _ = std::fs::remove_file(&p);
        } else {
            files.push((p, mtime));
        }
    }
    if files.len() > 50 {
        files.sort_by(|a, b| b.1.cmp(&a.1));
        for (p, _) in files.into_iter().skip(50) {
            let _ = std::fs::remove_file(&p);
        }
    }
}

fn handle_library_audition(params: &Value) -> Result<Value, EditorError> {
    let data_root = super::model::editor_data_root()?;
    let tools = resolve_ffmpeg_tools()?;
    let items: Vec<String> = params["items"]
        .as_array()
        .ok_or_else(|| EditorError::invalid_input("缺少 items 数组（格式如 [\"12@0\", \"45@32000\"]）"))?
        .iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();
    let seconds = params["seconds"].as_f64().unwrap_or(8.0);
    let out_dir = data_root.join("scratch").join("auditions");
    prune_audition_scratch(&out_dir);
    let out_path = out_dir.join(format!("bank_{}.mp3", uuid::Uuid::new_v4().simple()));
    let mut res = super::sound_library::render_bank_audition_mp3(
        &data_root,
        &tools,
        &items,
        seconds,
        &out_path,
    )?;
    if params["include_base64"].as_bool() == Some(true) {
        if let Ok(bytes) = std::fs::read(&out_path) {
            use base64::Engine;
            res["base64_mp3"] = json!(base64::engine::general_purpose::STANDARD.encode(bytes));
        }
    }
    Ok(res)
}

fn handle_audio_audition_join(project: &ProjectFile, params: &Value) -> Result<Value, EditorError> {
    let data_root = super::model::editor_data_root()?;
    let tools = resolve_ffmpeg_tools()?;
    let seconds = params["seconds"].as_f64().unwrap_or(8.0).clamp(1.0, 30.0);
    let prev_path = if let Some(vp) = opt_str(params, "prev_video_path") {
        PathBuf::from(vp)
    } else if let Some(pp) = opt_str(params, "prev_project_path") {
        let prev_proj = load_project(Path::new(pp))?;
        let rendered = super::music_audit::fresh_last_render_path(&prev_proj);
        rendered.or_else(|| {
            prev_proj
                .primary_video_track()
                .and_then(|t| t.clips.last())
                .and_then(|c| prev_proj.find_media(&c.media_id))
                .map(|m| PathBuf::from(&m.path))
                .filter(|p| p.is_file())
        }).ok_or_else(|| EditorError::not_found("未找到上一集可试听成片或视频文件"))?
    } else {
        return Err(EditorError::invalid_input("请提供 prev_project_path 或 prev_video_path"));
    };

    let curr_path = super::music_audit::fresh_last_render_path(project)
        .or_else(|| {
            project
                .primary_video_track()
                .and_then(|t| t.clips.first())
                .and_then(|c| project.find_media(&c.media_id))
                .map(|m| PathBuf::from(&m.path))
                .filter(|p| p.is_file())
        })
        .ok_or_else(|| EditorError::not_found("未找到本集可试听成片或视频文件"))?;

    let prev_meta = probe_media(&tools, &prev_path)?;
    let prev_start_s = (prev_meta.duration_ms as f64 / 1000.0 - seconds).max(0.0);
    let out_dir = data_root.join("scratch").join("auditions");
    std::fs::create_dir_all(&out_dir)
        .map_err(|e| EditorError::io_error(format!("创建接缝试听目录失败: {e}")))?;
    prune_audition_scratch(&out_dir);
    let out_path = out_dir.join(format!("join_{}.mp3", uuid::Uuid::new_v4().simple()));

    let filter = format!(
        "[0:a]aresample=24000,aformat=sample_fmts=fltp:channel_layouts=mono[a0];\
         [1:a]aresample=24000,aformat=sample_fmts=fltp:channel_layouts=mono[a1];\
         [a0][a1]concat=n=2:v=0:a=1[out]"
    );
    let out = super::ffmpeg::make_command(&tools.ffmpeg_bin)
        .args(["-y", "-hide_banner", "-loglevel", "error", "-ss", &format!("{prev_start_s:.3}"), "-t", &format!("{seconds:.3}"), "-i"])
        .arg(dunce::simplified(&prev_path))
        .args(["-ss", "0", "-t", &format!("{seconds:.3}"), "-i"])
        .arg(dunce::simplified(&curr_path))
        .args(["-filter_complex", &filter, "-map", "[out]", "-ar", "24000", "-ac", "1", "-b:a", "48k"])
        .arg(dunce::simplified(&out_path))
        .output()
        .map_err(|e| EditorError::io_error(format!("生成跨集接缝试听 MP3 失败: {e}")))?;
    if !out.status.success() || !out_path.is_file() {
        return Err(EditorError::io_error("生成跨集接缝试听失败（请确认两集均包含音轨）"));
    }
    super::music_audit::record_audition_join(&project.project_id, project.revision)?;
    let mut res = json!({
        "output_path": dunce::simplified(&out_path).display().to_string(),
        "prev_path": dunce::simplified(&prev_path).display().to_string(),
        "curr_path": dunce::simplified(&curr_path).display().to_string(),
        "seconds_each": seconds,
        "duration_ms": (seconds * 2000.0).round() as u64
    });
    if params["include_base64"].as_bool() == Some(true) {
        if let Ok(bytes) = std::fs::read(&out_path) {
            use base64::Engine;
            res["base64_mp3"] = json!(base64::engine::general_purpose::STANDARD.encode(bytes));
        }
    }
    Ok(res)
}

fn handle_audio_audition_mix(project: &ProjectFile, params: &Value) -> Result<Value, EditorError> {
    let data_root = super::model::editor_data_root()?;
    let tools = resolve_ffmpeg_tools()?;
    let start_ms = params["start_ms"].as_u64().unwrap_or(0);
    let seconds = params["seconds"].as_f64().unwrap_or(30.0);
    let video = opt_str(params, "video_path").map(PathBuf::from);
    let out_dir = data_root.join("scratch").join("auditions");
    prune_audition_scratch(&out_dir);
    let out_path = out_dir.join(format!("mix_{}.mp3", uuid::Uuid::new_v4().simple()));
    let mut res = super::music_audit::render_mix_audition_mp3(
        &tools,
        project,
        video.as_deref(),
        start_ms,
        seconds,
        &out_path,
    )?;
    if params["include_base64"].as_bool() == Some(true) {
        if let Ok(bytes) = std::fs::read(&out_path) {
            use base64::Engine;
            res["base64_mp3"] = json!(base64::engine::general_purpose::STANDARD.encode(bytes));
        }
    }
    Ok(res)
}

fn is_overlay_track_locked(project: &ProjectFile) -> bool {
    project
        .tracks
        .iter()
        .any(|t| t.locked && (t.track_id == "t1" || t.kind == "overlay"))
}

fn validate_overlay_slot_type(slot_type: &str) -> Result<(), EditorError> {
    if matches!(
        slot_type,
        "character_intro" | "plot_caption" | "chapter_card" | "callout_badge"
    ) {
        Ok(())
    } else {
        Err(EditorError::invalid_input(format!(
            "不支持的包装槽位类型: {slot_type}（仅支持 character_intro、plot_caption、chapter_card、callout_badge）"
        )))
    }
}

fn parse_nine_grid_anchor(raw: &str) -> Result<super::model::NineGridAnchor, EditorError> {
    use super::model::NineGridAnchor::*;
    match raw.trim().to_ascii_lowercase().as_str() {
        "upper_left" | "top_left" => Ok(UpperLeft),
        "top_center" | "upper_center" => Ok(TopCenter),
        "upper_right" | "top_right" => Ok(UpperRight),
        "middle_left" | "center_left" => Ok(MiddleLeft),
        "center" | "middle_center" => Ok(Center),
        "middle_right" | "center_right" => Ok(MiddleRight),
        "lower_left" | "bottom_left" => Ok(LowerLeft),
        "bottom_center" | "lower_center" => Ok(BottomCenter),
        "lower_right" | "bottom_right" => Ok(LowerRight),
        other => Err(EditorError::invalid_input(format!(
            "不支持的锚点位置: {other}"
        ))),
    }
}

fn resolve_default_pack_code(project: &ProjectFile) -> String {
    if project.packaging.pack_code == super::styles::Packaging::default().pack_code {
        super::script_context::current(project)
            .map(|ctx| ctx.recommended_pack.clone())
            .unwrap_or_else(|| project.packaging.pack_code.clone())
    } else {
        project.packaging.pack_code.clone()
    }
}

fn resolve_default_overlay_anchor(pack_code: &str, slot_type: &str) -> super::model::NineGridAnchor {
    use super::model::NineGridAnchor::*;
    let is_vertical = super::styles::config(pack_code)
        .ok()
        .and_then(|cfg| cfg.slots.get(slot_type).map(|s| s.orientation == "vertical"))
        .unwrap_or(false);
    match slot_type {
        "character_intro" => MiddleLeft,
        "plot_caption" => if is_vertical { MiddleLeft } else { UpperLeft },
        "chapter_card" => Center,
        _ => MiddleRight,
    }
}

fn sanitize_file_stem(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' || c as u32 >= 0x4e00 {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.trim_matches('_').is_empty() {
        "output".to_string()
    } else {
        cleaned.trim_matches('_').to_string()
    }
}

#[cfg(test)]
mod overlay_rpc_tests {
    use super::*;
    use crate::editor_core::model::{init_project_from_media, MediaAsset};

    #[test]
    fn overlay_crud_rpcs_add_update_list_delete_and_respect_lock() {
        let mut p = init_project_from_media(
            None,
            MediaAsset {
                media_id: "m1".into(),
                path: "ep1.mp4".into(),
                duration_ms: 20_000,
                width: 1920,
                height: 1080,
                fps: 24.0,
                has_audio: true,
                size_bytes: 0,
                sha256_prefix: "a".into(),
                source_clock: None,
                preview: None,
            },
        );
        p.packaging.pack_code = "gufeng_ink".into();
        let path = Path::new("ep1.hmproj.json");

        let added = execute_on_loaded_project(
            "overlay.add",
            &json!({
                "slot_type": "plot_caption",
                "text": "太官署后堂",
                "start_ms": 200,
                "duration_ms": 2600,
                "fields": { "time_label": "日 · 内" }
            }),
            &mut p,
            path,
        )
        .unwrap();
        let ov_id = added["overlay"]["overlay_id"].as_str().unwrap().to_string();
        assert_eq!(added["count"], 1);
        assert_eq!(added["overlay"]["slot_type"], "plot_caption");

        let listed = execute_on_loaded_project(
            "overlay.list",
            &json!({ "slot_type": "plot_caption" }),
            &mut p,
            path,
        )
        .unwrap();
        assert_eq!(listed["count"], 1);

        let updated = execute_on_loaded_project(
            "overlay.update",
            &json!({
                "overlay_id": ov_id,
                "start_ms": 1000,
                "end_ms": 3800,
                "fields": { "subtitle": "后堂问责" }
            }),
            &mut p,
            path,
        )
        .unwrap();
        assert_eq!(updated["overlay"]["start_ms"], 1000);
        assert_eq!(updated["overlay"]["end_ms"], 3800);
        assert_eq!(updated["overlay"]["design"]["fields"]["time_label"], "日 · 内");
        assert_eq!(updated["overlay"]["design"]["fields"]["subtitle"], "后堂问责");

        // 仅传 start_ms 时保持原卡片时长（2800ms），不会把卡片拉长或报错
        let moved = execute_on_loaded_project(
            "overlay.update",
            &json!({
                "overlay_id": ov_id,
                "start_ms": 1200
            }),
            &mut p,
            path,
        )
        .unwrap();
        assert_eq!(moved["overlay"]["start_ms"], 1200);
        assert_eq!(moved["overlay"]["end_ms"], 4000);

        let bad_scale = execute_on_loaded_project(
            "overlay.update",
            &json!({ "overlay_id": ov_id, "scale": 9.9 }),
            &mut p,
            path,
        )
        .unwrap_err();
        assert!(bad_scale.message.contains("scale"));

        let deleted = execute_on_loaded_project(
            "overlay.delete",
            &json!({ "overlay_id": ov_id }),
            &mut p,
            path,
        )
        .unwrap();
        assert_eq!(deleted["count"], 0);
        assert!(p.overlays.is_empty());
    }
}

#[cfg(all(test, feature = "commercial-gui", not(feature = "cli-pro")))]
mod tests {
    use super::*;

    #[test]
    fn commercial_gui_without_cli_pro_blocks_headless_actions() {
        assert!(ensure_headless_permitted("doctor").is_ok());
        let err = ensure_headless_permitted("render.mp4").unwrap_err();
        assert_eq!(err.code, "FORBIDDEN");
        assert_eq!(err.status, 403);
    }
}
