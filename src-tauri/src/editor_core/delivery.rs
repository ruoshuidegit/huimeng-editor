//! 交付检查只认可同一工程、版本、文件内容的独立证据。任务成功不等于成片通过。
use super::{
    av_sync::{self, SyncReport, SyncStatus},
    live::{LiveAuditStatus, LivePhase},
    model::{EditorError, ProjectFile},
    render::canonical_path_key,
    render_store,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeliveryReceipt {
    pub project_id: String,
    pub revision: u64,
    pub artifact_id: String,
    pub kind: String,
    pub output_path: String,
    pub sha256: String,
    input_key: String,
    technical_passed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    technical_evidence: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    music_evidence: Option<Value>,
    av_passed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    av_report_digest: Option<String>,
    music_passed: Option<bool>,
    #[serde(default)]
    audition_passed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    finish: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    repair: Option<RepairReceipt>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct RepairReceipt {
    output_path: String,
    sha256: String,
    av_passed: bool,
}

pub(super) fn fingerprint(path: &Path) -> Result<String, EditorError> {
    let before = av_sync::stamp(path)?;
    let digest = render_store::digest(path)?;
    if av_sync::stamp(path)? != before {
        return Err(EditorError::invalid_input("核验期间成片已变更"));
    }
    Ok(digest)
}

pub(super) fn input_key(project: &ProjectFile, legacy: bool) -> Result<String, EditorError> {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(av_sync::timeline_key(project)?);
    // 旧算法逐段取整的黑场在长片上可能漂移，不能沿用旧时钟的签收。
    if !project.time_jumps.is_empty() {
        h.update(super::time_map::BLACK_CLOCK_VERSION);
    }
    let sources = av_sync::snapshot(project)?;
    for file in sources.keys() {
        let actual=fingerprint(file)?;
        if project.source_media.iter().any(|m|Path::new(&m.path)==file &&
                (m.sha256_prefix.len()==64 && m.sha256_prefix!=actual ||
                 project.workspace.identities.get(&m.media_id).is_some_and(|sha|sha!=&actual)))
            || project.workspace.edits.picture.values().any(|o|o.still.as_ref()==Some(file)&&o.still_sha256.as_ref()!=Some(&actual)){
            return Err(EditorError::new("SOURCE_CHANGED",409,"原片、派生片或定格静帧已变化，请复核素材"))
        }
        h.update(actual);
    }
    av_sync::recheck(&sources)?;
    if legacy {
        // 兼容早期回执的文件戳校验，不放宽已有签收条件。
        serde_json::to_writer(&mut h, &sources)
            .map_err(|_| EditorError::invalid_input("无法核对来源版本"))?;
        return Ok(hex::encode(h.finalize()));
    }
    // 修改时间和 inode 仅用于检查读取过程是否稳定，内容恢复后可以续交原任务。
    super::scoring::update_delivery_rules(&mut h);
    h.update(super::workspace::digest(&project.workspace.episodes)?);
    Ok(format!("content-v2-{}", hex::encode(h.finalize())))
}

fn audit_passed(audit: &super::shot_qc::Audit) -> bool {
    audit.passed
        && !audit.shots.is_empty()
        && audit.issues.is_empty()
        && audit.frames > 0
        && audit.frames == audit.reference_frames
        && !audit.has_content_repair()
}

// 仅保留核验数据，避免把临时输出路径、曲库文件名与完整报告重复写入工程。
fn music_evidence(report: &Value) -> Value {
    let errors = report["anomalies"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| row["severity"] == "error")
        .filter_map(|row| row["code"].as_str())
        .collect::<Vec<_>>();
    let mp4 = &report["mp4_verification"];
    let rejected = mp4["segments"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|s| s["audible"] == false);
    let weak_source = rejected
        .clone()
        .filter(|s| {
            s["source_level_ok"] == false
                || (s["source_level_ok"].is_null()
                    && s["expected_bgm_dbfs"].as_f64().is_some_and(|db| db <= -44.))
        })
        .count();
    let weak_output = rejected
        .clone()
        .filter(|s| s["mp4_level_ok"] == false)
        .count();
    let weak_gain = rejected.filter(|s| s["gain_ok"] == false).count();
    json!({
        "weak_source":weak_source, "weak_output":weak_output, "weak_gain":weak_gain,
        "longest_inaudible_ms":report["longest_inaudible_ms"],
        "errors":errors, "target_coverage_range":report["target_coverage_range"],
        "timeline_ms":report["bgm_covered_ms"], "audible_ms":report["audible_bgm_covered_ms"],
        "coverage":report["audible_bgm_coverage_ratio"], "duration_ms":report["total_duration_ms"],
        "has_audio":mp4["mp4_has_audio"], "detected":mp4["bgm_detected_in_mp4"],
        "audible_segments":mp4["bgm_audible_segment_count"],"segments":mp4["bgm_total_segment_count"],
        "mix_heard_ms":report["audition_receipt"]["mix_heard_ms"],
        "mix_spans_ms":report["audition_receipt"]["mix_spans_ms"],
        "density":report["music_density"]
    })
}

fn music_result(report: &Value) -> Option<bool> {
    // 强制试听缺失单列为证据缺口。只有其他落轨、声轨和成片检查均通过才作此区分。
    let stage = &report["stage_status"];
    if stage["audio_rendered_ok"] == true
        && stage["timeline_written_ok"] == true
        && stage["audition_receipt_passed"] == false
        && report["anomalies"].as_array().is_some_and(|rows| {
            rows.iter().any(|a| a["code"] == "AUDITION_RECEIPT_MISSING")
                && rows
                    .iter()
                    .all(|a| a["severity"] != "error" || a["code"] == "AUDITION_RECEIPT_MISSING")
        })
    {
        return None;
    }
    // 仅时间轴评估为真也不代表成片存在可听配乐。
    match (
        report["passed"].as_bool(),
        report["stage_status"]["audio_rendered_ok"].as_bool(),
    ) {
        (Some(false), _) | (_, Some(false)) => Some(false),
        (Some(true), Some(true)) => Some(true),
        _ => None,
    }
}

impl DeliveryReceipt {
    pub(super) fn record(
        project: &ProjectFile,
        kind: &str,
        output: &Path,
        technical_passed: bool,
        music: Option<&Value>,
    ) -> Result<Self, EditorError> {
        Ok(Self {
            project_id: project.project_id.clone(),
            revision: project.revision,
            artifact_id: uuid::Uuid::new_v4().to_string(),
            kind: kind.into(),
            output_path: output.display().to_string(),
            sha256: fingerprint(output)?,
            input_key: input_key(project, false)?,
            technical_passed,
            technical_evidence: None,
            music_evidence: music.map(music_evidence),
            av_passed: None,
            av_report_digest: None,
            music_passed: music.and_then(music_result),
            audition_passed: false,
            finish: None,
            repair: None,
        })
    }

    pub(super) fn bind_render(
        &mut self,
        report: &super::model::RenderReport,
        target: f64,
        duration: u64,
    ) {
        self.technical_evidence = Some(json!({
            "actual_duration_ms":report.decoded_duration_ms, "expected_duration_ms":duration,
            "target_lufs":target, "integrated_lufs":report.integrated_lufs,
            "tolerance_lu":super::render::LOUDNESS_TOLERANCE_LU, "true_peak_dbtp":report.true_peak_dbtp,
            "hiss_warning":report.hf_hiss_warning.is_some(), "quiet_hf_hiss_p10_dbfs":report.quiet_hf_hiss_p10_dbfs,
            "phase_warnings":report.mono_phase_warnings.len()
        }));
    }

    pub(super) fn bind_finish(
        &mut self,
        cfg: &super::post_finish::PostFinishConfig,
        report: &super::post_finish::VerifiedReport,
        staged: Option<&Path>,
    ) -> Result<(), EditorError> {
        if self.kind != "render.post_finish"
            || report.project_id != self.project_id
            || report.output_path != self.output_path
            || report.passed != self.technical_passed
            || cfg.target_fps != report.target_fps
            || cfg.write_verified_json != staged.is_some()
            || staged.is_some() != report.verified_json_path.is_some()
        {
            return Err(super::workspace::conflict());
        }
        let sha = staged.map(fingerprint).transpose()?;
        self.technical_evidence = Some(json!({
            "actual_duration_ms":report.decoded_duration_ms, "expected_duration_ms":report.expected_duration_ms,
            "target_lufs":report.target_lufs, "integrated_lufs":report.integrated_lufs,
            "tolerance_lu":super::render::LOUDNESS_TOLERANCE_LU, "true_peak_dbtp":report.true_peak_dbtp,
            "loudness_passed":report.loudness_passed,
            "hiss_warning":report.hf_hiss_warning.is_some(), "quiet_hf_hiss_p10_dbfs":report.quiet_hf_hiss_p10_dbfs,
            "phase_warnings":report.mono_phase_warnings.len()
        }));
        self.finish = Some(
            json!({"target_fps":report.target_fps,"actual_fps":report.actual_fps,
            "requested_mode":cfg.interpolate_mode,"mode":report.interpolate_mode_used,
            "degraded":report.interpolate_mode_used!=cfg.interpolate_mode,
            "verified_json_path":report.verified_json_path,"verified_sha256":sha,
            "report_digest":super::workspace::digest(report)?,"passed":report.passed,
            "cut_isolation":report.cut_isolation_enforced,"expected_duration_ms":report.expected_duration_ms,
            "actual_duration_ms":report.decoded_duration_ms,"width":report.width,"height":report.height}),
        );
        Ok(())
    }
    pub(super) fn bind_clock(&mut self, path: &Path) -> Result<(), EditorError> {
        let digest = fingerprint(path)?;
        if self.kind != "render.post_finish" || digest == self.sha256 {
            return Err(super::workspace::conflict());
        }
        self.finish
            .as_mut()
            .ok_or_else(super::workspace::conflict)?["clock_sha256"] = json!(digest);
        Ok(())
    }
    pub(super) fn target_lufs(&self) -> Option<f64> {
        self.technical_evidence.as_ref()?.get("target_lufs")?.as_f64()
    }

    pub(super) fn clock_digest(&self) -> Option<&str> {
        self.finish.as_ref()?.get("clock_sha256")?.as_str()
    }
    fn finish_matches(&self) -> bool {
        let Some(proof) = &self.finish else {
            return true;
        };
        if self.kind != "render.post_finish" || proof["passed"] != self.technical_passed {
            return false;
        }
        match (
            proof["verified_json_path"].as_str(),
            proof["verified_sha256"].as_str(),
        ) {
            (None, None) => true,
            (Some(path), Some(sha)) => {
                let path = Path::new(path);
                !path.is_symlink()
                    && path == Path::new(&self.output_path).with_extension("verified.json")
                    && fingerprint(path).is_ok_and(|current| current == sha)
            }
            _ => false,
        }
    }

    pub(super) fn inputs_match(&self, project: &ProjectFile) -> bool {
        self.project_id == project.project_id
            && self.revision == project.revision
            && !self.artifact_id.trim().is_empty()
            && matches!(self.kind.as_str(), "render.mp4" | "render.post_finish")
            && input_key(project, !self.input_key.starts_with("content-v2-"))
                .is_ok_and(|key| key == self.input_key)
    }

    pub(super) fn matches(&self, project: &ProjectFile) -> bool {
        self.inputs_match(project)
            && self.finish_matches()
            && fingerprint(Path::new(&self.output_path)).is_ok_and(|hash| hash == self.sha256)
    }

    fn status(&self) -> &'static str {
        if !self.technical_passed
            || self.av_passed == Some(false)
            || self.music_passed == Some(false)
        {
            "failed"
        } else if self.av_passed == Some(true) && self.music_passed == Some(true) {
            "passed"
        } else {
            "pending"
        }
    }

    pub(super) fn apply_sync(&mut self, report: &SyncReport) -> Result<(), EditorError> {
        if report.reference_kind != "project"
            || canonical_path_key(Path::new(&report.video_path))
                != canonical_path_key(Path::new(&self.output_path))
        {
            return Err(EditorError::invalid_input("音画检查对象与当前成片不一致"));
        }
        self.av_report_digest = None;
        self.av_passed = match report.status {
            SyncStatus::Uncertain => None,
            SyncStatus::Aligned => report.audit.as_ref().map(audit_passed),
            _ => Some(false),
        };
        if report.status == SyncStatus::Corrected {
            let integrity = match report.audit.as_ref() {
                Some(pre) if pre.has_content_repair() => {
                    pre.can_repair
                        && report.video_reencoded == (pre.frame_repairs > 0)
                        && report.audio_reencoded == (pre.audio_repairs > 0)
                }
                _ => report.streams_verified,
            };
            if let Some(path) = report.output_path.as_deref().filter(|p| {
                canonical_path_key(Path::new(p))
                    != canonical_path_key(Path::new(&report.video_path))
            }) {
                self.repair = Some(RepairReceipt {
                    output_path: path.into(),
                    sha256: fingerprint(Path::new(path))?,
                    av_passed: integrity
                        && report.residual_ms.is_some_and(f64::is_finite)
                        && report.post_audit.as_ref().is_some_and(audit_passed)
                        && report
                            .post_audit
                            .as_ref()
                            .zip(report.audit.as_ref())
                            .is_some_and(|(post, pre)| post.shots.len() == pre.shots.len()),
                });
            }
        }
        Ok(())
    }

    // 单独保存逐镜明细，工程只携带摘要。旧回执仍可展示原有判定。
    pub(super) fn record_sync(
        &mut self,
        path: &Path,
        report: &SyncReport,
    ) -> Result<(), EditorError> {
        use super::workspace as ws;
        self.apply_sync(report)?;
        let record = json!({"artifact_id":self.artifact_id, "sha256":self.sha256, "report":report});
        let digest = ws::digest(&record)?;
        let dir = ws::root(path).join("sync-reports");
        ws::dir(&dir)?;
        ws::write(&dir.join(format!("{digest}.json")), &record)?;
        self.av_report_digest = Some(digest);
        Ok(())
    }

    pub(super) fn set_music(&mut self, audit: &Value) {
        self.music_passed = music_result(audit);
        self.music_evidence = Some(music_evidence(audit));
        self.audition_passed = audit["stage_status"]["audition_receipt_passed"] == true
            && audit["audition_receipt"]["ready_for_signoff"] == true;
    }

    /// 已核过内容的快照可用于发布状态，不能从未复核的历史记录直接恢复「通过」。
    pub(super) fn live_state(&self) -> (LivePhase, LiveAuditStatus) {
        live_state(if self.status() == "passed" {
            "pending"
        } else {
            self.status()
        })
    }
}

pub(crate) fn live_state(status: &str) -> (LivePhase, LiveAuditStatus) {
    match status {
        "passed" => (LivePhase::Finalized, LiveAuditStatus::Passed),
        "failed" | "stale" => (LivePhase::ReviewReady, LiveAuditStatus::IssuesFound),
        _ => (LivePhase::ReviewReady, LiveAuditStatus::Auditing),
    }
}

/// 核验发生在操作前和写回前，防止相同路径被重新导出覆盖。
pub(crate) fn for_file(project: &ProjectFile, path: &Path) -> Option<DeliveryReceipt> {
    project
        .last_delivery
        .as_ref()
        .filter(|r| {
            canonical_path_key(Path::new(&r.output_path)) == canonical_path_key(path)
                && r.matches(project)
        })
        .cloned()
}

pub(crate) fn inspect(project: &ProjectFile) -> Value {
    let Some(r) = &project.last_delivery else {
        return Value::Null;
    };
    if !r.matches(project) {
        return json!({"status": "stale"});
    }
    let mut evidence = r.music_evidence.clone();
    let audition_passed = if r.audition_passed
        || evidence
            .as_ref()
            .is_some_and(|e| e["mix_heard_ms"].as_u64().unwrap_or(0) > 0)
    {
        let heard =
            super::music_audit::evaluate_audition_receipt(project, Some(Path::new(&r.output_path)));
        let actual = heard["mix_heard_ms"].as_u64().unwrap_or(0);
        let enough = evidence.as_ref().is_none_or(|e| {
            let covered = heard["mix_spans_ms"].as_array();
            actual >= e["mix_heard_ms"].as_u64().unwrap_or(0)
                && e["mix_spans_ms"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .all(|sample| {
                        covered.is_some_and(|spans| {
                            spans.iter().any(|s| {
                                s[0].as_u64()
                                    .zip(sample[0].as_u64())
                                    .is_some_and(|(x, a)| x <= a)
                                    && s[1]
                                        .as_u64()
                                        .zip(sample[1].as_u64())
                                        .is_some_and(|(y, b)| b <= y)
                            })
                        })
                    })
        });
        if !enough {
            if let Some(e) = evidence.as_mut() {
                e["mix_heard_ms"] = heard["mix_heard_ms"].clone();
                e["mix_spans_ms"] = heard["mix_spans_ms"].clone();
            }
        }
        r.audition_passed && enough && heard["ready_for_signoff"] == true
    } else {
        false
    };
    let repair = r.repair.as_ref().map(|copy| {
        let fresh = fingerprint(Path::new(&copy.output_path)).is_ok_and(|sha| sha == copy.sha256);
        json!({"output_path": copy.output_path, "sha256": copy.sha256,
            "av_passed": fresh && copy.av_passed,
            "status": if fresh { "pending" } else { "stale" }})
    });
    json!({
        "project_id": r.project_id, "revision": r.revision,
        "artifact_id": r.artifact_id, "kind": r.kind, "output_path": r.output_path,
        "sha256": r.sha256, "technical_status":r.status(),"joint_status":"insufficient",
        "status": if r.status()=="passed"{"pending"}else{r.status()}, "technical_passed": r.technical_passed,
        "technical_evidence":r.technical_evidence, "music_evidence":evidence,
        "post_finish":r.finish,"av_passed": r.av_passed, "audition_passed":audition_passed, "music_passed": r.music_passed, "repair": repair,
    })
}

/// 从已复核的同一份成片回执恢复界面。缺少明细时仍允许重新检测，不触发隐式渲染。
pub(crate) fn saved_sync(project: &ProjectFile, path: &Path) -> Value {
    let Some(r) = &project.last_delivery else {
        return Value::Null;
    };
    let mut data = inspect(project);
    if data["artifact_id"] != r.artifact_id {
        return data;
    }
    if let Some(report) = verified_report(r, path, &data) {
        data["report"] = report;
    } else if r.av_report_digest.is_some() {
        data["missing_report"] = json!(true);
    }
    data
}

fn verified_report(r: &DeliveryReceipt, path: &Path, data: &Value) -> Option<Value> {
    use super::workspace as ws;
    let id = r.av_report_digest.as_ref()?;
    let dir = ws::root(path).join("sync-reports");
    if dir.is_symlink() || id.len() != 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let row: Value = ws::read(&dir.join(format!("{id}.json"))).ok()?;
    if ws::digest(&row).ok()? != *id
        || row["artifact_id"] != r.artifact_id
        || row["sha256"] != r.sha256
        || row["report"]["reference_kind"] != "project"
        || row["report"]["video_path"].as_str().is_none_or(|file| {
            canonical_path_key(Path::new(file)) != canonical_path_key(Path::new(&r.output_path))
        })
        || (r.av_passed == Some(true) && !verified_original(&row["report"]))
        || (row["report"]["status"] == "corrected" && data["repair"]["status"] == "stale")
    {
        return None;
    }
    Some(row["report"].clone())
}

fn verified_original(report: &Value) -> bool {
    report["status"] == "aligned"
        && report["output_path"].is_null()
        && report["post_audit"].is_null()
        && serde_json::from_value::<super::shot_qc::Audit>(report["audit"].clone())
            .is_ok_and(|audit| audit_passed(&audit))
}

// 只作历史说明，不补造任何缺失的测量。精修绝不能沿用同 revision 普通版的数据。
fn legacy_details(p: &ProjectFile, r: &DeliveryReceipt) -> Option<Value> {
    match r.kind.as_str() {
        "render.mp4" => {
            let old = p.last_render.as_ref().filter(|o| {
                o.output_path == r.output_path && o.rendered_revision == Some(p.revision)
            })?;
            Some(json!(old))
        }
        "render.post_finish" => {
            let proof = r.finish.as_ref()?;
            let bytes = std::fs::read(proof["verified_json_path"].as_str()?).ok()?;
            if super::workspace::hash(&bytes) != proof["verified_sha256"].as_str()? {
                return None;
            }
            serde_json::from_slice(&bytes).ok()
        }
        _ => None,
    }
}

/// 签收与界面恢复使用同一个校验入口。旧布尔值可展示为历史，但签收要求有逐镜证据。
pub(super) fn for_audit(project: &ProjectFile, path: &Path) -> Value {
    let mut data = inspect(project);
    let Some(r) = &project.last_delivery else {
        return data;
    };
    if data["artifact_id"] != r.artifact_id {
        return data;
    }
    if r.technical_evidence.is_none() {
        if let Some(old) = legacy_details(project, r) {
            data["technical_evidence"] = json!({
                "hiss_warning":old["hf_hiss_warning"].is_string(),
                "quiet_hf_hiss_p10_dbfs":old["quiet_hf_hiss_p10_dbfs"],
                "phase_warnings":old["mono_phase_warnings"].as_array().map(Vec::len)
            });
            if r.music_evidence.is_none()
                && old["music_audit"].is_object()
                && music_result(&old["music_audit"]) == r.music_passed
            {
                data["music_evidence"] = music_evidence(&old["music_audit"]);
            }
        }
    }
    // 旧的精修报告未绑定最终响度。保持历史初检值，但不能当作完整的新签收证明。
    if r.kind == "render.post_finish"
        && data["technical_evidence"]["loudness_passed"].is_null()
        && data["technical_status"] == "passed"
    {
        data["technical_status"] = json!("pending");
    }
    if verified_report(r, path, &data).is_some() {
        data["av_report_digest"] = json!(r.av_report_digest);
    } else if r.av_report_digest.is_some() || r.av_passed == Some(true) {
        data["missing_report"] = json!(true);
        if r.av_passed == Some(true) {
            data["av_passed"] = Value::Null;
            if data["technical_status"] == "passed" {
                data["technical_status"] = json!("pending");
            }
        }
    }
    data
}

pub(crate) fn inspect_at(project: &ProjectFile, path: &Path) -> Value {
    let mut raw = for_audit(project, path);
    super::joint_qc::inspect(project, path, &mut raw);
    raw
}
