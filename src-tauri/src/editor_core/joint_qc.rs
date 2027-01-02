//! 同一封存版本的技术回执、确定性问题、语义疑点和人工覆盖分开记录。
use super::{delivery, editorial, media_index::required, model::*, review, workspace as ws};
use serde_json::{json, Value};
use std::{collections::BTreeSet, path::Path};
type Result<T> = std::result::Result<T, EditorError>;
pub(super) const LAYERS: [&str; 8] = [
    "technical",
    "edit",
    "dialogue",
    "story",
    "continuity",
    "packaging",
    "music",
    "cross_episode",
];
fn nonempty(v: &Value) -> bool {
    v.as_str().is_some_and(|s| !s.trim().is_empty())
}
fn issue(layer: &str, code: &str, range: [u64; 2], evidence: Value) -> Value {
    json!({"layer":layer,"code":code,"range":range,"evidence":evidence,
       "triage":super::shot_qc::classify_issue_tier(code,layer=="edit"||layer=="packaging"),"source":"project"})
}
pub(super) fn comparison(p: &ProjectFile, path: &Path, v: &review::Version, args: &Value) -> Result<Value> {
    let Some(parent) = &v.parent else {
        return Ok(json!({"status":"not_applicable"}));
    };
    let old = review::version(p, parent)?;
    review::movie(path, old)?;
    let id = ws::checked_id(required(args, "comparison_id")?)?;
    check_comparison_record(path, old, v, id)?;
    Ok(json!({"status":"passed","before":parent,"after":v.id,"comparison_id":id}))
}

pub(super) fn check_comparison_record(
    path: &Path,
    old: &review::Version,
    v: &review::Version,
    id: &str,
) -> Result<Value> {
    let dir = ws::root(path).join("comparisons");
    if dir.is_symlink()
        || id.len() != 64
        || !id.bytes().all(|b| b.is_ascii_hexdigit())
        || old.id == v.id
    {
        return Err(ws::conflict());
    }
    let mut report: Value = ws::read(&dir.join(format!("{id}.json")))?;
    if report["comparison_id"] != id
        || report["before"] != old.id
        || report["after"] != v.id
        || report["digests"] != json!([old.sha256, v.sha256])
    {
        return Err(ws::conflict());
    }
    report
        .as_object_mut()
        .ok_or_else(ws::conflict)?
        .remove("comparison_id");
    if ws::digest(&report)? != id {
        return Err(ws::conflict());
    }
    super::regression::validate_coverage(&report, old, v)?;
    Ok(report)
}

/// 候选记录须匹配两份完整封存。正式联合质检仍会重新核对工程、成片和所选记录。
pub(crate) fn comparison_choices(p: &ProjectFile, path: &Path, id: &str) -> Result<Value> {
    let v = review::version(p, id)?;
    let Some(parent) = &v.parent else {
        return Ok(json!({"ids":[]}));
    };
    let old = review::version(p, parent)?;
    let dir = ws::root(path).join("comparisons");
    if dir.is_symlink() {
        return Err(ws::conflict());
    }
    let mut ids = Vec::new();
    if dir.try_exists().map_err(ws::io_error)? {
        for entry in std::fs::read_dir(dir).map_err(ws::io_error)? {
            let entry = entry.map_err(ws::io_error)?;
            if !entry.file_type().map_err(ws::io_error)?.is_file() {
                continue;
            }
            let name = entry.file_name();
            let Some(code) = name.to_str().and_then(|s| s.strip_suffix(".json")) else {
                continue;
            };
            if code.len() == 64
                && code.bytes().all(|b| b.is_ascii_hexdigit())
                && check_comparison_record(path, old, v, code).is_ok()
            {
                ids.push(code.to_string());
            }
        }
    }
    if !ids.is_empty() {
        review::movie(path, old)?;
        review::movie(path, v)?;
    }
    ids.sort();
    Ok(json!({"ids":ids, "before":parent,"after":v.id}))
}

fn adjacent(p: &ProjectFile, args: &Value) -> Result<Value> {
    if p.workspace.sound_style.series.is_some(){return super::series::adjacent(p,args)}
    let Some(binding) = &p.cloud_binding else {
        if args["standalone"] == true {
            return Ok(json!({"status":"not_applicable","scope":"standalone"}));
        }
        return Err(ws::conflict());
    };
    let mut ids = BTreeSet::new();
    let mut versions = vec![];
    for a in args["adjacent"].as_array().ok_or_else(ws::conflict)? {
        let path = Path::new(required(a, "project_path")?);
        let other = load_project(path)?;
        let b = other.cloud_binding.as_ref().ok_or_else(ws::conflict)?;
        let version = review::version(&other, required(a, "version_id")?)?;
        let owner = p
            .workspace
            .episodes
            .values()
            .filter_map(|v| v["account"].as_i64())
            .next()
            .ok_or_else(ws::conflict)?;
        if other.workspace.episodes.is_empty()
            || other
                .workspace
                .episodes
                .values()
                .chain(p.workspace.episodes.values())
                .any(|v| v["account"] != owner)
        {
            return Err(ws::conflict());
        }
        if other.project_id == p.project_id
            || binding.project_id != b.project_id
            || !super::cloud::is_same_origin(&b.base_url, &binding.base_url)
            || other.revision != version.revision
            || !other.last_delivery.as_ref().is_some_and(|r| {
                r.artifact_id == version.artifact_id
                    && r.sha256 == version.sha256
                    && r.matches(&other)
            })
            || !binding
                .episode_numbers
                .iter()
                .any(|x| b.episode_numbers.iter().any(|y| x.abs_diff(*y) == 1))
            || !ids.insert(other.project_id.clone())
        {
            return Err(ws::conflict());
        }
        review::movie(path, version)?;
        versions.push(json!({"project_id":other.project_id,"version_id":version.id,"sha256":version.sha256,"episodes":b.episode_numbers}));
    }
    if versions.is_empty() {
        return Err(ws::conflict());
    }
    Ok(json!({"status":"verified","versions":versions}))
}
fn current<'a>(
    p: &'a ProjectFile,
    path: &Path,
    args: &Value,
    raw: &Value,
) -> Result<&'a review::Version> {
    let v = review::version(p, required(args, "version_id")?)?;
    if raw["artifact_id"] != v.artifact_id
        || raw["sha256"] != v.sha256
        || v.revision != p.revision
        || v.timeline != hex::encode(super::av_sync::timeline_key(p)?)
        || v.sources != super::media_index::sources(p)?
    {
        return Err(ws::conflict());
    }
    review::movie(path, v)?;
    Ok(v)
}
fn audit(p: &ProjectFile, path: &Path, args: &Value, raw: &Value) -> Result<Value> {
    let v = current(p, path, args, raw)?;
    let range = [0, v.duration_ms];
    let mut defects = vec![];
    let mut doubts = vec![];
    let mut gaps = vec![];
    let adjacent = adjacent(p, args).unwrap_or_else(|_| json!({"status":"insufficient"}));
    if adjacent["status"] == "insufficient" {
        gaps.push(issue(
            "cross_episode",
            "missing_adjacent",
            range,
            Value::Null,
        ))
    }
    let regression =
        comparison(p, path, v, args).unwrap_or_else(|_| json!({"status":"insufficient"}));
    if regression["status"] == "insufficient" {
        let parent = v
            .parent
            .as_deref()
            .and_then(|id| review::version(p, id).ok());
        let mismatch = parent.is_some_and(|old| {
            (v.fps - old.fps).abs() > 0.001 || old.width != v.width || old.height != v.height
        });
        gaps.push(issue("technical", "missing_regression", range, json!({
            "parent":v.parent, "incompatible_format":mismatch,
            "before_fps":parent.map(|old|old.fps), "after_fps":v.fps,
            "requires_audio":v.has_audio != Some(false) || parent.is_some_and(|old|old.has_audio!=Some(false))
        })))
    }
    for (field, layer) in [
        ("technical_passed", "technical"),
        ("av_passed", "technical"),
        ("music_passed", "music"),
    ] {
        let proof = match field {
            "technical_passed" => raw["technical_evidence"].clone(),
            "music_passed" => raw["music_evidence"].clone(),
            _ => Value::Null,
        };
        if field == "music_passed"
            && raw[field].is_null()
            && proof["detected"] == true
            && proof["errors"] == json!(["AUDITION_RECEIPT_MISSING"])
        {
            // 下方统一登记未试听，避免把人工缺口误报为第二个音频缺陷。
            continue;
        }
        if field == "av_passed" && raw["missing_report"] == true {
            gaps.push(issue(layer, "missing_av_report", range, Value::Null));
            if raw[field] != false {
                continue;
            }
        }
        match raw[field].as_bool() {
            Some(false) => defects.push(issue(layer, field, range, proof)),
            None => gaps.push(issue(layer, field, range, proof)),
            _ => {}
        }
    }
    let metrics = &raw["technical_evidence"];
    if metrics["hiss_warning"] == true {
        doubts.push(issue(
            "technical",
            "quiet_hf_hiss",
            range,
            metrics["quiet_hf_hiss_p10_dbfs"].clone(),
        ));
    }
    if metrics["phase_warnings"].as_u64().unwrap_or(0) > 0 {
        doubts.push(issue(
            "technical",
            "mono_phase_cancellation",
            range,
            metrics["phase_warnings"].clone(),
        ));
    }
    if raw["kind"] == "render.post_finish" {
        if metrics["loudness_passed"].as_bool().is_none()
            || (v.has_audio != Some(false)
                && (metrics["target_lufs"].as_f64().is_none()
                    || metrics["integrated_lufs"].as_f64().is_none()))
        {
            gaps.push(issue("technical", "missing_loudness", range, Value::Null));
        }
        let finish = &raw["post_finish"];
        let level_ok = metrics["integrated_lufs"]
            .as_f64()
            .zip(metrics["target_lufs"].as_f64())
            .is_none_or(|(actual, target)| {
                super::render::loudness_passed(true, Some(actual), target)
            });
        if !nonempty(&finish["report_digest"]) || finish["cut_isolation"] != true {
            gaps.push(issue(
                "technical",
                "missing_finish_report",
                range,
                finish.clone(),
            ))
        } else if (finish["passed"] != true && raw["technical_passed"] != false)
            || (raw["technical_passed"] == true
                && (!level_ok || metrics["loudness_passed"] == false))
            || finish["actual_fps"]
                .as_f64()
                .zip(finish["target_fps"].as_f64())
                .is_none_or(|(a, b)| (a - b).abs() > 0.6)
            || finish["width"] != v.width
            || finish["height"] != v.height
        {
            defects.push(issue("technical", "finish_mismatch", range, finish.clone()))
        } else if finish["degraded"] == true {
            doubts.push(issue("technical", "finish_degraded", range, finish.clone()))
        }
    }
    if raw["audition_passed"] != true {
        gaps.push(issue(
            "music",
            "audition_receipt",
            range,
            raw["music_evidence"]["mix_heard_ms"].clone(),
        ))
    }
    for row in super::shot_qc::audit_subtitle_cut_boundaries(p) {
        let hit = issue(
            "dialogue",
            &row.kind,
            [row.start_ms, row.end_ms],
            json!(row.detail),
        );
        if row.kind == "word_boundary_cut" {
            defects.push(hit)
        } else {
            doubts.push(hit)
        }
    }
    for cue in &p.subtitles {
        let span = [cue.start_ms, cue.end_ms];
        if cue.start_ms >= cue.end_ms || cue.end_ms > p.total_duration_ms() {
            defects.push(issue(
                "packaging",
                "subtitle_range",
                span,
                json!(cue.cue_id),
            ))
        }
        if cue.text.chars().count() as u64 * 100 > cue.end_ms.saturating_sub(cue.start_ms) {
            doubts.push(issue("dialogue", "reading_speed", span, json!(cue.cue_id)))
        }
        let heard = cue
            .words
            .iter()
            .filter(|w| w.trusted)
            .map(|w| w.text.as_str())
            .collect::<String>();
        let clean = |s: &str| {
            s.chars()
                .filter(|v| v.is_alphanumeric())
                .collect::<String>()
        };
        if !heard.is_empty() && clean(&heard) != clean(&cue.text) {
            doubts.push(issue(
                "dialogue",
                "heard_text",
                span,
                json!({"heard":heard,"subtitle":cue.text,"speaker":cue.speaker}),
            ))
        }
    }
    for t in &p.workspace.guidance.transcripts {
        if p.workspace.guidance.active.get(&t.media_id) == Some(&t.revision)
            && t.diagnostics["differences"]
                .as_array()
                .is_some_and(|v| !v.is_empty())
        {
            doubts.push(issue(
                "dialogue",
                "script_mismatch",
                range,
                json!({"source":t.media_id,"changes":t.diagnostics["differences"]}),
            ))
        }
    }
    if !editorial::story_order_valid(p) {
        defects.push(issue(
            "story",
            "required_event_order",
            range,
            json!(p.workspace.edits.story_order),
        ))
    }
    for event in &p.workspace.edits.protected {
        if !p.primary_video_track().is_some_and(|t| {
            t.clips.iter().any(|c| {
                c.clip_id == event.clip_id
                    && c.start_ms <= event.start_ms
                    && event.start_ms < event.end_ms
                    && event.end_ms <= c.end_ms()
            })
        }) {
            defects.push(issue(
                "story",
                "required_event_missing",
                [event.start_ms, event.end_ms],
                json!(event),
            ));
        }
    }
    for (ep, board) in &p.workspace.episodes {
        let mut last = None;
        for shot in board["items"].as_array().into_iter().flatten() {
            let found = p.primary_video_track().and_then(|t| {
                t.clips.iter().find(|c| {
                    c.cloud_ref.as_ref().is_some_and(|r| {
                        r.episode_id.to_string() == *ep && shot["draft"] == r.draft_id
                    })
                })
            });
            if let Some(c) = found {
                if last.is_some_and(|ms| ms > c.start_ms) {
                    doubts.push(issue(
                        "story",
                        "shot_order",
                        [c.start_ms, c.end_ms()],
                        json!(c.clip_id),
                    ))
                }
                last = Some(c.start_ms);
            } else {
                doubts.push(issue("story", "shot_missing", range, shot["draft"].clone()))
            }
        }
    }
    // 一条意见实际复核的报告与整片最终选用的报告可能不同。签收时须同时成立。
    let mut note_proofs = std::collections::BTreeMap::new();
    let mut reports = std::collections::BTreeMap::new();
    let mut checked_versions = BTreeSet::new();
    if regression["status"] == "passed" {
        if let Some(parent) = v.parent.as_deref() {
            checked_versions.insert(parent);
        }
    }
    // 没有逐条证据的旧批注只接受原质检记录中的同一对照，不能由后来选择的报告补签。
    let legacy = p.workspace.acceptance.get(&v.artifact_id).filter(|record| {
        let saved = &record["report"];
        saved["version_id"] == v.id
            && saved["sha256"] == v.sha256
            && saved["regression"]["status"] == "passed"
            && saved["regression"] == regression
            && saved["gaps"].is_array()
    });
    for note in &p.review_notes {
        let mut verified = note.verification.as_deref() == Some(&format!("{}:passed", v.id));
        if note.status == "addressed" && verified {
            if let Some(before) = note
                .region
                .as_ref()
                .map(|r| r.version_id.as_str())
                .or(v.parent.as_deref())
            {
                let proof = p
                    .workspace
                    .acceptance
                    .get(&format!("review:{}", note.note_id));
                let proof_id = if let Some(saved) = proof {
                    note_proofs.insert(&note.note_id, saved);
                    (saved["version_id"] == v.id
                        && saved["before"] == before
                        && saved["update_seq"] == note.update_seq)
                        .then(|| saved["comparison_id"].as_str())
                        .flatten()
                } else {
                    legacy.and_then(|record| {
                        let prior = &record["report"];
                        if prior["review_comparisons"].get(&note.note_id).is_some()
                            || prior["gaps"].as_array()?.iter().any(|gap| {
                                gap["code"] == "issue_not_verified" && gap["evidence"] == note.note_id
                            })
                        {
                            return None;
                        }
                        prior["regression"]["comparison_id"].as_str()
                    })
                };
                verified = proof_id.is_some_and(|id| {
                    let data = reports.entry((before, id)).or_insert_with(|| {
                        let old = review::version(p, before).ok()?;
                        if !checked_versions.contains(before) {
                            review::movie(path, old).ok()?;
                            checked_versions.insert(before);
                        }
                        check_comparison_record(path, old, v, id).ok()
                    });
                    data.as_ref().is_some_and(|report| {
                        note.region
                            .as_ref()
                            .is_none_or(|r| super::regression::covers_region(report, r))
                    })
                });
            }
        }
        if note.status == "open" || note.status=="addressed" && !verified {
            let gain = review::gain_review_range(p, note);
            let layer = match note.category.as_str() {
                _ if gain.is_some() => "music",
                "music" => "music",
                "audio" => "technical",
                "subtitle" => "dialogue",
                "visual" => "packaging",
                _ => "edit",
            };
            let mut row = issue(
                layer,
                "issue_not_verified",
                [note.start_ms, note.end_ms],
                json!(note.note_id),
            );
            if note.region.is_none() {
                let cue = p.subtitles.iter().find(|c| note.target_type == "subtitle"
                    && note.target_id.as_deref() == Some(c.cue_id.as_str()) && note.start_ms==note.end_ms);
                let span = gain.or_else(||cue.map(|c|[c.start_ms,c.end_ms])).unwrap_or([note.start_ms, note.end_ms]);
                row["project_range"] = json!(span);
                let parts = p.project_interval_across_time_jumps(span[0], span[1]);
                let start = p.shift_ms_for_time_jumps(span[0]);
                let end = parts.last().map_or(start, |t| t.1);
                row["range"] = json!([start, end]);
                row["output_ranges"] =
                    json!(parts.iter().map(|&(s, e, _)| [s, e]).collect::<Vec<_>>());
            }
            gaps.push(row);
        }
    }
    if !editorial::reviewed(p) {
        doubts.push(issue(
            "edit",
            "picture_review",
            range,
            json!(p.workspace.edits.gaps),
        ))
    }
    if let Some(score) = &p.score_plan {
        if !score.cues.is_empty()
            && (score.source_key != compute_score_source_key(p)
                || score
                    .cues
                    .iter()
                    .any(|cue| cue.end_ms > p.total_duration_ms() || cue.end_ms <= cue.start_ms))
        {
            doubts.push(issue(
                "music",
                "score_source_changed",
                range,
                json!({"cues":score.cues.len()}),
            ))
        }
    }
    for warning in &p.workspace.edits.pending {
        doubts.push(issue(
            "continuity",
            "changed_neighbor",
            range,
            json!(warning),
        ))
    }
    for warning in &p.workspace.guidance.layout_warnings {
        doubts.push(issue("packaging", "layout", range, json!(warning)))
    }
    for warning in &p.workspace.guidance.warnings {
        doubts.push(issue("edit", "anchor", range, json!(warning)))
    }
    for warning in &p.pending_intro_reviews {
        doubts.push(issue("packaging", "intro", range, json!(warning)))
    }
    for row in &p.findings {
        doubts.push(issue(
            "technical",
            "source_finding",
            [row.start_ms, row.end_ms],
            json!(row),
        ))
    }
    for item in super::sync_preview::issues(p) {
        gaps.push(issue("story", "unverified_selection", range, json!(item)));
    }
    // 工程时码不能直接用于含跳时黑场的成片。保留两种时码及跨黑场的所有片段。
    for row in defects.iter_mut().chain(&mut doubts).chain(&mut gaps) {
        if row["range"] != json!(range) && row["code"] != "issue_not_verified" {
            let a = row["range"][0].as_u64().unwrap_or(0);
            let b = row["range"][1].as_u64().unwrap_or(a);
            let ranges = p
                .project_interval_across_time_jumps(a, b)
                .into_iter()
                .map(|(s, e, _)| [s, e])
                .collect::<Vec<_>>();
            row["project_range"] = row["range"].clone();
            row["output_ranges"] = json!(ranges);
            if let (Some(first), Some(last)) = (ranges.first(), ranges.last()) {
                row["range"] = json!([first[0], last[1]]);
            }
        }
    }
    let mapped_events = p
        .workspace
        .edits
        .protected
        .iter()
        .map(|e| {
            let mut row = json!(e);
            row["output_ranges"] = json!(p
                .project_interval_across_time_jumps(e.start_ms, e.end_ms)
                .into_iter()
                .map(|(a, b, _)| [a, b])
                .collect::<Vec<_>>());
            row
        })
        .collect::<Vec<_>>();
    for row in super::series::issues(p) {
        doubts.push(issue(
            "cross_episode",
            row["code"].as_str().unwrap_or("series"),
            range,
            row.clone(),
        ));
    }
    if p.workspace.required.iter().any(|v| v == "sound-style-v1") {
        if super::dialogue_finish::validate(p).is_err() {
            gaps.push(issue("dialogue", "denoise_source", range, Value::Null));
        }
        match super::templates::inspect(p, &json!({})) {
            Ok(report) => {
                for card in report["rows"].as_array().into_iter().flatten() {
                    if card["warnings"].as_array().is_some_and(|v| !v.is_empty()) {
                        doubts.push(issue("packaging", "template_layout", range, card.clone()))
                    }
                }
            }
            Err(_) => gaps.push(issue("packaging", "template_missing", range, Value::Null)),
        }
    }
    let mut layers = json!({});
    for layer in LAYERS {
        let c = &args["checks"][layer];
        let waived = layer == "cross_episode"
            && adjacent["status"] == "not_applicable"
            && !doubts.iter().any(|r| r["layer"] == layer);
        let valid = nonempty(&c["reviewer"])
            && nonempty(&c["reason"])
            && c["range"] == json!(range)
            && c["coverage"] == "full";
        if !valid && !waived {
            gaps.push(issue(layer, "human_coverage", range, c.clone()))
        }
        if c["result"] == "failed" {
            defects.push(issue(layer, "human_defect", range, c.clone()))
        }
        let has = |items: &[Value]| items.iter().any(|r| r["layer"] == layer);
        let status = if has(&defects) {
            "failed"
        } else if has(&gaps) {
            "insufficient"
        } else if waived {
            "not_applicable"
        } else if c["result"] != "passed" || has(&doubts) && c["reviewed_suspicions"] != true {
            "warning"
        } else {
            "passed"
        };
        layers[layer] = json!({"status":status,"confirmation":c,"requires_confirmation":matches!(status,"warning"|"insufficient")});
    }
    let status = if !defects.is_empty() {
        "failed"
    } else if !gaps.is_empty() {
        "insufficient"
    } else if LAYERS.iter().any(|k| layers[k]["status"] == "warning") {
        "warning"
    } else {
        "passed"
    };
    let mut result = json!({"schema":2,"artifact_id":v.artifact_id,"project_id":p.project_id,"revision":p.revision,"version_id":v.id,"sha256":v.sha256,
        "status":status,"layers":layers,"defects":defects,"suspicions":doubts,"gaps":gaps,"regression":regression,"adjacent":adjacent,
        "range":range,"events":mapped_events,"inputs":ws::digest(&(&p.review_notes,&p.workspace.edits,&p.script_context,&p.workspace.guidance,raw))?});
    if !note_proofs.is_empty() {
        result["review_comparisons"]=json!(note_proofs);
    }
    if !p.workspace.sound_style.empty() {
        result["sound_style"] = json!(ws::digest(&p.workspace.sound_style)?);
    }
    Ok(result)
}
pub fn inspect(p: &ProjectFile, path: &Path, raw: &mut Value) {
    let Some(id) = raw["artifact_id"].as_str() else {
        return;
    };
    let Some(record) = p.workspace.acceptance.get(id) else {
        return;
    };
    match audit(p, path, &record["args"], raw) {
        Ok(value) if value == record["report"] => {
            raw["joint_status"] = value["status"].clone();
            if value["status"] == "passed" && raw["technical_status"] == "passed" {
                raw["status"] = json!("passed")
            }
            if value["status"] == "failed" {
                raw["status"] = json!("failed")
            }
        }
        _ => raw["joint_status"] = json!("stale"),
    }
}
pub fn handle(p: &mut ProjectFile, path: &Path, method: &str, args: &Value) -> Result<Value> {
    if method == "qc.handoff" {
        return handoff(p, args);
    }
    if method == "qc.benchmark" {
        return benchmark(args);
    }
    let mut input = json!({"version_id":args["version_id"],"checks":args["checks"],"adjacent":args["adjacent"],"standalone":args["standalone"],"comparison_id":args["comparison_id"]});
    if !input["checks"].is_object() {
        input["checks"] = json!({})
    }
    let report = audit(p, path, &input, &delivery::for_audit(p, path))?;
    let artifact = required(&report, "artifact_id")?;
    // 同版本的质检写入不增加编辑 revision。提交令牌还须绑定上一份人工结论，防止并发覆盖。
    let plan = ws::digest(&(
        &report,
        &input,
        p.write_seq.get(),
        p.workspace.acceptance.get(artifact),
    ))?;
    if method != "qc.joint" {
        if args["confirm"] != true
            || args["plan"] != plan
            || (method == "qc.accept") != (report["status"] == "passed")
        {
            return Err(ws::conflict());
        }
        editorial::mark(p);
        p.workspace.acceptance.insert(
            required(&report, "artifact_id")?.into(),
            json!({"at":now_iso(),"args":input,"report":report}),
        );
    }
    let mut response = report;
    response["plan"] = json!(plan);
    Ok(response)
}
fn benchmark(args: &Value) -> Result<Value> {
    let pairs = args["pairs"].as_array().ok_or_else(ws::conflict)?;
    let mut episodes = BTreeSet::new();
    let mut orders = BTreeSet::new();
    let (mut old, mut new) = (0u128, 0u128);
    let mut failed = vec![];
    let mut distribution = vec![];
    let mut reasons = std::collections::BTreeMap::<String, (usize, u128)>::new();
    let standard = required(args, "standard")?;
    for pair in pairs {
        let id = required(pair, "episode_id")?;
        let order = required(pair, "order")?;
        if !matches!(order, "AB" | "BA") || !episodes.insert(id) || pair["standard"] != standard {
            return Err(ws::conflict());
        }
        orders.insert(order);
        if pair["baseline_passed"] != true || pair["current_passed"] != true {
            reasons
                .entry(required(pair, "reason")?.to_owned())
                .or_default()
                .0 += 1;
            failed.push(json!({"episode_id":id,"reason":required(pair,"reason")?}));
            continue;
        }
        let ms = |key: &str| -> Result<u128> {
            let v = &pair[key];
            Ok(v["edit_ms"].as_u64().ok_or_else(ws::conflict)? as u128
                + v["review_ms"].as_u64().ok_or_else(ws::conflict)? as u128)
        };
        let (a, b) = (ms("baseline")?, ms("current")?);
        old += a;
        new += b;
        if b * 10 > a * 7 {
            let reason = pair["reason"]
                .as_str()
                .filter(|v| !v.trim().is_empty())
                .unwrap_or("未填写返工原因");
            let group = reasons.entry(reason.to_owned()).or_default();
            group.0 += 1;
            group.1 += b;
        }
        distribution.push(json!({"episode_id":id,"baseline_minutes":a as f64/60000.,"current_minutes":b as f64/60000.,"reason":pair["reason"]}));
    }
    let valid = old > 0 && orders.len() == 2 && failed.is_empty();
    let rate = valid.then(|| 1. - new as f64 / old as f64);
    let mut reasons = reasons.into_iter().collect::<Vec<_>>();
    reasons.sort_by_key(|(_, entry)| std::cmp::Reverse(*entry));
    let reasons=reasons.into_iter().map(|(reason,(episodes,ms))|json!({"reason":reason,"episodes":episodes,"minutes":ms as f64/60000.})).collect::<Vec<_>>();
    Ok(
        json!({"standard":standard,"rework":reasons,"distribution":distribution,"failed":failed,"reduction":rate,
        "status":if !valid{"insufficient"}else if new*10<=old*7{"passed"}else{"failed"}}),
    )
}

// 工程交接物按生成时的清单和目录/文件摘要独立核验，不继承成片检查。
fn package(p: &ProjectFile, kind: &str) -> Result<(String, Value)> {
    if super::nle_export::is_format(kind){
        let r=&p.last_nle_export.as_ref().ok_or_else(ws::conflict)?[kind];
        return Ok((r["directory"].as_str().ok_or_else(ws::conflict)?.into(),r.clone()))
    }
    let (path, report) = match kind {
        "jianying" => {
            let r = p.last_jianying_export.as_ref().ok_or_else(ws::conflict)?;
            (&r.draft_dir, json!(r))
        }
        "clips_zip" => {
            let r = p.last_clips_zip_export.as_ref().ok_or_else(ws::conflict)?;
            (&r.zip_path, json!(r))
        }
        "stems" => {
            let r = p.last_stems_export.as_ref().ok_or_else(ws::conflict)?;
            (&r.zip_path, json!(r))
        }
        _ => return Err(ws::conflict()),
    };
    Ok((path.clone(), report))
}
pub fn register_package(p: &mut ProjectFile, kind: &str) -> Result<Value> {
    let artifact_id=uuid::Uuid::new_v4().to_string();
    if super::nle_export::is_format(kind){
        p.last_nle_export.as_mut().ok_or_else(ws::conflict)?[kind]["artifact_id"]=json!(artifact_id);
    }
    let (path, manifest) = package(p, kind)?;
    let (sha, source) = {
        let staged = p.staged.0.lock().map_err(|_| ws::conflict())?;
        let output = staged
            .iter()
            .find(|o| dunce::simplified(&o.target) == dunce::simplified(Path::new(&path)))
            .ok_or_else(ws::conflict)?;
        if output.directory != (kind == "jianying" || super::nle_export::is_format(kind)) {
            return Err(ws::conflict());
        }
        (output.sha256.clone(), output.staged.clone())
    };
    if kind != "jianying" && !super::nle_export::is_format(kind) {
        check_zip(&source, kind, &manifest)?
    }
    let row = json!({"kind":kind,"project_id":p.project_id,"revision":p.revision,"artifact_id":artifact_id,
   "sha256":sha,"manifest":ws::digest(&manifest)?,"inputs":super::delivery::input_key(p,false)?,"status":"pending"});
    editorial::mark(p);
    p.workspace
        .acceptance
        .insert(format!("package:{kind}"), row.clone());
    Ok(row)
}
// 编辑器的 ZIP 固定为无压缩、无注释的经典格式。只遍历目录，整包内容另核 SHA-256。
fn check_zip(file: &Path, kind: &str, report: &Value) -> Result<()> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(file).map_err(ws::io_error)?;
    let size = f.metadata().map_err(ws::io_error)?.len();
    if size < 22 || report["total_size_bytes"] != size {
        return Err(ws::conflict());
    }
    f.seek(SeekFrom::End(-22)).map_err(ws::io_error)?;
    let mut end = [0u8; 22];
    f.read_exact(&mut end).map_err(ws::io_error)?;
    if end[..4] != [80, 75, 5, 6] {
        return Err(ws::conflict());
    }
    let count = u16::from_le_bytes([end[10], end[11]]);
    let pos = u32::from_le_bytes(end[16..20].try_into().unwrap());
    f.seek(SeekFrom::Start(pos.into())).map_err(ws::io_error)?;
    let mut names = BTreeSet::new();
    for _ in 0..count {
        let mut h = [0u8; 46];
        f.read_exact(&mut h).map_err(ws::io_error)?;
        if h[..4] != [80, 75, 1, 2] || h[10..12] != [0, 0] {
            return Err(ws::conflict());
        }
        let len = |i: usize| u16::from_le_bytes([h[i], h[i + 1]]);
        let mut bytes = vec![0; len(28) as usize];
        f.read_exact(&mut bytes).map_err(ws::io_error)?;
        let name = String::from_utf8(bytes).map_err(|_| ws::conflict())?;
        if !names.insert(name) {
            return Err(ws::conflict());
        }
        f.seek(SeekFrom::Current(len(30) as i64 + len(32) as i64))
            .map_err(ws::io_error)?;
    }
    let field = if kind == "stems" { "stems" } else { "clips" };
    let items = report[field].as_array().ok_or_else(ws::conflict)?;
    if !names.contains(&format!("{field}_manifest.json"))
        || items.is_empty()
        || items
            .iter()
            .any(|v| !names.contains(v["filename"].as_str().unwrap_or("")))
    {
        return Err(ws::conflict());
    }
    Ok(())
}
/// 同一事务可同时携带压缩包、剪映和不同格式的 NLE 工程。按最终路径逐件绑定回执。
pub(super) fn check_publication(p: &ProjectFile, out: &ws::Output) -> Result<()> {
    let target = dunce::simplified(&out.target);
    for kind in [
        "jianying",
        "clips_zip",
        "stems",
        "otio",
        "fcpxml",
        "premiere_xml",
    ] {
        let Ok((file, manifest)) = package(p, kind) else {
            continue;
        };
        if dunce::simplified(Path::new(&file)) != target {
            continue;
        }
        let Some(record) = p.workspace.acceptance.get(&format!("package:{kind}")) else {
            // 既有内部剪映暂存调用不创建签收记录。
            return if kind == "jianying" && out.directory {
                Ok(())
            } else {
                Err(ws::conflict())
            };
        };
        if record["kind"] != kind
            || record["project_id"] != p.project_id
            || record["revision"] != p.revision
            || record["sha256"] != out.sha256
            || record["manifest"] != ws::digest(&manifest)?
            || record["inputs"] != delivery::input_key(p, false)?
            || out.directory != (kind == "jianying" || super::nle_export::is_format(kind))
        {
            return Err(ws::conflict());
        }
        return Ok(());
    }
    if out.directory
        || target
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("zip"))
    {
        return Err(ws::conflict());
    }
    Ok(())
}

fn package_status(p: &ProjectFile, kind: &str) -> Result<Value> {
    let record = p
        .workspace
        .acceptance
        .get(&format!("package:{kind}"))
        .ok_or_else(ws::conflict)?;
    let (file, manifest) = package(p, kind)?;
    let path = Path::new(&file);
    if record["kind"]!=kind || !nonempty(&record["artifact_id"]) ||
        (super::nle_export::is_format(kind)&&manifest["artifact_id"]!=record["artifact_id"])
        || record["project_id"] != p.project_id
        || record["revision"] != p.revision
        || record["manifest"] != ws::digest(&manifest)?
        || record["inputs"] != delivery::input_key(p, false)?
        || path.is_symlink()
    {
        return Err(ws::conflict());
    }
    let sha = if kind == "jianying" || super::nle_export::is_format(kind) {
        ws::directory_digest(path)?
    } else {
        check_zip(path, kind, &manifest)?;
        delivery::fingerprint(path)?
    };
    if record["sha256"] != sha {
        return Err(ws::conflict());
    }
    Ok(record.clone())
}
pub fn packages(p: &ProjectFile) -> Value {
    let mut out = json!({});
    for kind in ["jianying", "clips_zip", "stems","otio","fcpxml","premiere_xml"] {
        if p.workspace
            .acceptance
            .contains_key(&format!("package:{kind}"))
        {
            out[kind] = package_status(p, kind).unwrap_or_else(|_| json!({"status":"stale"}));
        }
    }
    out
}
fn handoff(p: &mut ProjectFile, args: &Value) -> Result<Value> {
    let kind = required(args, "kind")?;
    let mut report = package_status(p, kind)?;
    if super::nle_export::is_format(kind){
        report["scope"]=json!("package_only");
        report["native_roundtrip"]=json!("unverified");
    }
    let reviewer = required(args, "reviewer")?;
    let reason = required(args, "reason")?;
    let digest = ws::digest(&(&report, p.write_seq.get(), reviewer, reason))?;
    if args["confirm"] == true {
        if args["plan"] != digest {
            return Err(ws::conflict());
        }
        report["status"] = json!("passed");
        report["confirmation"] = json!({"reviewer":reviewer,"reason":reason,"at":now_iso()});
        p.workspace
            .acceptance
            .insert(format!("package:{kind}"), report.clone());
    } else {
        report["plan"] = json!(digest)
    }
    Ok(report)
}
