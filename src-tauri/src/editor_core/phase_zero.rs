//! Phase 0 回归。只用结构化工程和合成字节，不调用模型或托管分析。
use super::{
    delivery::{self, DeliveryReceipt},
    draft,
    model::*,
    rpc,
};
use serde_json::json;
use std::{fs, path::Path};

fn sample() -> ProjectFile {
    init_project_from_media(
        Some("基线".into()),
        MediaAsset {
            media_id: "one".into(),
            path: "source.mp4".into(),
            duration_ms: 4000,
            width: 640,
            height: 360,
            fps: 25.,
            has_audio: true,
            size_bytes: 8,
            sha256_prefix: "fixture".into(),
            source_clock: None,
            preview: None,
        },
    )
}

#[test]
fn delivery_requires_current_file_and_all_three_checks() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("same.mp4");
    let file = dir.path().join("project.hmproj.json");
    let mut p = sample();
    p.revision = 8;
    fs::write(&out, b"render-1").unwrap();
    p.source_media[0].path = dir.path().join("source.mp4").display().to_string();
    fs::write(&p.source_media[0].path, b"source-1").unwrap();
    let make = |p: &ProjectFile, kind, passed| {
        DeliveryReceipt::record(
            p,
            kind,
            &out,
            passed,
            Some(&json!({"passed":true,"stage_status":{"audio_rendered_ok":true}})),
        )
        .unwrap()
    };
    p.last_delivery = Some(make(&p, "render.post_finish", false));
    assert_eq!(delivery::inspect(&p)["status"], "failed");
    p.last_delivery = Some(make(&p, "render.mp4", true));
    assert_eq!(delivery::inspect(&p)["status"], "pending");
    let mut report = super::av_sync::classify(Default::default());
    report.status = super::av_sync::SyncStatus::Aligned;
    report.video_path = out.display().to_string();
    report.reference_kind = "project";
    let receipt = p.last_delivery.as_mut().unwrap();
    receipt.apply_sync(&report).unwrap();
    assert_ne!(delivery::inspect(&p)["status"], "passed");
    report.audit = Some(super::shot_qc::Audit {
        passed: true,
        frames: 100,
        reference_frames: 100,
        shots: vec![super::shot_qc::Shot::new(0, 0, 100, 25.)],
        ..Default::default()
    });
    p.last_delivery
        .as_mut()
        .unwrap()
        .apply_sync(&report)
        .unwrap();
    save_project_atomic(&file, &p).unwrap();
    let mut p = load_project(&file).unwrap();
    assert_eq!(delivery::inspect(&p)["technical_status"],"passed");
    assert_eq!(rpc::build_project_summary(&p, &file, "test")["delivery_status"],"pending");
    p.revision = 9;
    assert_eq!(delivery::inspect(&p)["status"], "stale");
    assert_ne!(
        rpc::build_project_summary(&p, &file, "test")["audit_status"],
        "passed"
    );
    p.revision = 8;
    fs::write(&out, b"render-2").unwrap();
    assert!(delivery::for_file(&p, &out).is_none());
    assert_eq!(delivery::inspect(&p)["status"], "stale");
}

#[test]
fn capacity_and_conflicts_are_atomic() {
    let mut p = sample();
    for n in [199, 200] {
        assert!(check_clip_capacity("v1", n, 0).is_ok());
        assert!(check_clip_capacity("v1", n, 2).is_err());
    }
    assert!(check_clip_capacity("v1", 201, 0).is_err());
    assert!(check_clip_capacity("v1", 198, 2).is_ok());
    let points = |n| {
        (0..n)
            .map(|i| GainPoint {
                time_ms: i * 20,
                level: 0.5,
            })
            .collect()
    };
    assert_eq!(
        draft::sanitize_gain_points(points(32), 4000).unwrap().len(),
        32
    );
    assert!(draft::sanitize_gain_points(points(33), 4000).is_err());
    let mut score: ScorePlan = serde_json::from_value(json!({"cues":[]})).unwrap();
    for i in 0..101 {
        score.cues.push(
            serde_json::from_value(json!({"title":"节拍","action":"keep",
            "start_ms":i*20,"end_ms":(i+1)*20}))
            .unwrap(),
        );
        assert_eq!(validate_score_plan(&score).is_ok(), i < 100);
    }
    let note = json!({"start_ms":0,"comment":"保留"});
    let path = Path::new("project.hmproj.json");
    for _ in 0..500 {
        rpc::execute_on_loaded_project("review.add", &note, &mut p, path).unwrap();
    }
    let before = serde_json::to_vec(&p).unwrap();
    assert!(rpc::execute_on_loaded_project("review.add", &note, &mut p, path).is_err());
    assert_eq!(before, serde_json::to_vec(&p).unwrap());
    let op = EditOp::SetTargetLufs { target_lufs: -15. };
    let one =
        draft::propose_draft(&mut p, 1, "local_rule", "human", "一", vec![op.clone()]).unwrap();
    let two = draft::propose_draft(&mut p, 1, "local_rule", "human", "二", vec![op]).unwrap();
    assert_ne!(one.draft_id, two.draft_id);
    draft::apply_draft(&mut p, &one.draft_id, Some(1)).unwrap();
    let after = serde_json::to_vec(&p).unwrap();
    assert!(draft::apply_draft(&mut p, &two.draft_id, Some(1)).is_err());
    assert_eq!(after, serde_json::to_vec(&p).unwrap());
}

fn contract() -> serde_json::Value {
    serde_json::from_str(include_str!("../../tests/fixtures/phase0-contract.json")).unwrap()
}

#[test]
fn frozen_legacy_project_is_read_only_and_forward_fields_are_protected() {
    use sha2::{Digest, Sha256};
    let fixture = include_bytes!("../../tests/fixtures/legacy-0.5.6.hmproj.json");
    let spec = contract();
    assert_eq!(
        hex::encode(Sha256::digest(fixture)),
        spec["baseline"]["sha256"]
    );
    assert_eq!(
        spec["capacity"],
        json!({
            "track_clips":MAX_TRACK_CLIPS,"markers":MAX_TIMELINE_MARKERS,
            "gain_points":MAX_GAIN_POINTS,"score_cues":MAX_SCORE_CUES,
            "notes":MAX_REVIEW_NOTES,"undo":MAX_UNDO_STACK,"live":super::live::MAX_LIVE_VERSIONS
        })
    );
    for n in 1..=14 {
        assert_eq!(
            spec["evaluation"]["metrics"][format!("Q{n:02}")]
                .as_array()
                .unwrap()
                .len(),
            3
        );
    }
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("legacy.hmproj.json");
    fs::write(&file, fixture).unwrap();
    let mut p = load_project(&file).unwrap();
    assert_eq!(p.revision, 9);
    assert_eq!(p.tracks[0].clips[1].start_ms, 4400);
    assert!(p.tracks[0].clips[0].locked);
    assert_eq!(p.subtitles[0].text, "等我回来。");
    assert_eq!(p.undo_stack[0].subtitles[0].text, "等我回来");
    assert_eq!(p.last_jianying_export.as_ref().unwrap().clip_count, 2);
    let sum = rpc::execute_on_loaded_project("project.summary", &json!({}), &mut p, &file).unwrap();
    assert_ne!(sum["audit_status"], "passed");
    assert!(sum["outputs"]["latest_mp4"].is_null());
    assert_eq!(fs::read(&file).unwrap(), fixture);
    let mut newer: serde_json::Value = serde_json::from_slice(fixture).unwrap();
    newer["tracks"][0]["clips"][0]["future_retime"] = json!({"mode":"new"});
    let bytes = serde_json::to_vec(&newer).unwrap();
    fs::write(&file, &bytes).unwrap();
    assert_eq!(
        load_project(&file).unwrap_err().code,
        "PROJECT_UPGRADE_REQUIRED"
    );
    assert!(save_project_atomic(&file, &p).is_err());
    assert_eq!(fs::read(&file).unwrap(), bytes);
}

#[test]
fn selected_range_and_fallback_are_distinct() {
    use super::cloud::{resolve_board_clips, ClipScope, ResolvedBoardEntry, TakeBoardResponse};
    let board: TakeBoardResponse = serde_json::from_value(contract()["selection"].clone()).unwrap();
    let selected = resolve_board_clips(11, 1, &board, ClipScope::Selected, false);
    assert_eq!((selected.clip_count, selected.skipped_count), (1, 1));
    let preferred = resolve_board_clips(11, 1, &board, ClipScope::PreferSelected, false);
    let ResolvedBoardEntry::Clip(a) = &preferred.entries[0] else {
        panic!("缺少已选片")
    };
    assert!(a.from_selection);
    assert_eq!(a.take_id, "chosen");
    assert_eq!(
        (a.selection_start_ms, a.selection_end_ms),
        (Some(200), Some(2200))
    );
    let ResolvedBoardEntry::Clip(b) = &preferred.entries[1] else {
        panic!("缺少候选")
    };
    assert!(!b.from_selection);
    assert_eq!(b.take_id, "candidate");
}

#[test]
fn split_curve_repeated_media_gap_black_and_freeze_share_boundaries() {
    use super::smart_polish::{SmartDecision, SmartPlan};
    use super::time_map::{tick_at, TimeMap};
    let clocks = &contract()["clocks"];
    let src = sample().source_media[0].clone();
    let mut p = init_project_from_media_list(None, vec![src.clone(), src.clone()]).unwrap();
    assert_eq!(p.source_media.len(), 1);
    draft::apply_direct_op(
        &mut p,
        "分割第二次使用的素材",
        EditOp::SplitClip {
            clip_id: "clip_2".into(),
            at_ms: 6000,
        },
    )
    .unwrap();
    assert_eq!(p.tracks[0].clips[2].source_in_ms, 2000);
    for clip in &mut p.tracks[0].clips[1..] {
        clip.start_ms += 400;
    }
    p.markers.push(
        serde_json::from_value(json!({"marker_id":"word","at_ms":2000,"label":"曲线内部"}))
            .unwrap(),
    );
    let curve: Vec<(u64, f64)> = serde_json::from_value(clocks["curve"].clone()).unwrap();
    let mut derived = src;
    derived.media_id = "speed_one".into();
    p.source_media.push(derived);
    let mut plan = SmartPlan {
        before_ms: 8400,
        duration_ms: 8400,
        ..Default::default()
    };
    for c in &p.tracks[0].clips {
        plan.decisions.push(SmartDecision {
            clip_id: c.clip_id.clone(),
            start_ms: c.start_ms,
            end_ms: c.end_ms(),
            duration_ms: c.duration_ms,
            ..Default::default()
        });
    }
    plan.decisions[0].points = curve.clone();
    plan.decisions[0].rendered_media_id = Some("speed_one".into());
    plan.decisions[0].preset = "custom".into();
    let original = capture_project_snapshot(&p, "变速前");
    super::speed_apply::apply(&mut p, &plan).unwrap();
    let ranges = super::speed_apply::audit_clock(&p, &original, &plan)
        .unwrap()
        .unwrap();
    assert_eq!(ranges, [(0, 4000), (4400, 6400), (6400, 8400)]);
    let segment = TimeMap {
        start: 0,
        end: 4000,
        output: 0,
        duration: 4000,
        points: &curve,
    };
    let midpoint = segment.at(2000);
    assert_eq!(midpoint, 1375);
    assert_eq!(p.markers[0].at_ms, midpoint);
    assert_eq!(segment.source_at(midpoint), Some(2000));
    assert_eq!(segment.source_at(4000), None);
    p.time_jumps.push(
        serde_json::from_value(
            json!({"insert_id":"j","after_clip_id":"clip_2","black_duration_ms":400}),
        )
        .unwrap(),
    );
    p.ending_preset = Some(EpisodeEndingPreset {
        enabled: true,
        freeze_duration_ms: 600,
        ..Default::default()
    });
    assert_eq!(p.rendered_total_duration_ms(), 9400);
    use super::time_map::{picture_at, PicturePosition};
    let back = |t| picture_at(&p, t);
    assert_eq!(back(4000), Some(PicturePosition::Gap));
    assert_eq!(back(6400), Some(PicturePosition::InsertedBlack));
    assert_eq!(back(6799), Some(PicturePosition::InsertedBlack));
    assert_eq!(back(9400), None);
    // 原片第 2000 ms 出现两次。第一次应用了曲线，第二次是分割后的右段。
    let source_at = |t| {
        let PicturePosition::Clip {
            clip_id,
            project_ms,
            held,
        } = back(t)?
        else {
            return None;
        };
        let original_clip = original.tracks[0]
            .clips
            .iter()
            .find(|c| c.clip_id == clip_id)?;
        let before = if clip_id == "clip_1" {
            segment.source_at(project_ms)?
        } else {
            project_ms
        };
        Some((
            original_clip.clip_id.as_str(),
            original_clip.source_in_ms + before - original_clip.start_ms,
            held,
        ))
    };
    assert_eq!(source_at(1375), Some(("clip_1", 2000, false)));
    assert_eq!(source_at(4400), Some(("clip_2", 0, false)));
    assert_eq!(source_at(6800), Some(("clip_2_s1", 2000, false)));
    assert_eq!(source_at(8800), Some(("clip_2_s1", 3960, true)));
    assert_eq!(source_at(9399), source_at(8800));
    assert_eq!(
        p.shift_interval_for_time_jumps(4400, 6400),
        Some((4400, 6400))
    );
    assert_eq!(
        p.shift_interval_for_time_jumps(6400, 8400),
        Some((6800, 8800))
    );
    assert_eq!(
        p.project_interval_across_time_jumps(6200, 6600),
        [(6200, 6400, 0), (6800, 7000, 200)]
    );
    let segments = super::post_finish::plan_cut_isolated_segments(&p);
    let actual: Vec<_> = segments
        .iter()
        .map(|s| (s.kind.as_str(), s.start_frame, s.end_frame))
        .collect();
    assert_eq!(
        actual,
        [
            ("clip", 0, 100),
            ("planned_black", 100, 110),
            ("clip", 110, 160),
            ("planned_black", 160, 170),
            ("clip", 170, 220),
            ("planned_freeze", 220, 235)
        ]
    );
    assert_eq!(tick_at(6800, 48000, 1), Some(326400));
    assert_eq!(tick_at(9400, 25, 1), Some(235));
    for rate in clocks["rates"].as_array().unwrap() {
        let n = rate[0].as_u64().unwrap() as u32;
        let d = rate[1].as_u64().unwrap() as u32;
        let mut source = sample().source_media.remove(0);
        source.fps = f64::from(n) / f64::from(d);
        source.duration_ms = 137;
        let long = init_project_from_media_list(None, vec![source; 200]).unwrap();
        let actual = super::post_finish::plan_cut_isolated_segments(&long);
        assert_eq!(actual.len(), 200);
        for (i, segment) in actual.iter().enumerate() {
            assert_eq!(Some(segment.end_frame), tick_at((i as u64 + 1) * 137, n, d));
        }
        let frame = |i| tick_at(i * 137, n, d).unwrap();
        let sum: u64 = (0u64..100_000).map(|i| frame(i + 1) - frame(i)).sum();
        assert_eq!(sum, frame(100_000));
        assert_eq!(tick_at(1000 * d as u64, n, d), Some(n as u64));
    }
}

#[test]
fn repaired_output_never_approves_the_damaged_input() {
    use super::{
        av_sync,
        shot_qc::{Audit, Shot},
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("original.mp4");
    let fixed = dir.path().join("repaired.mp4");
    let mut p = sample();
    p.source_media[0].path = dir.path().join("source.mp4").display().to_string();
    fs::write(&p.source_media[0].path, b"source").unwrap();
    fs::write(&path, b"original").unwrap();
    fs::write(&fixed, b"repaired").unwrap();
    let mut receipt = DeliveryReceipt::record(
        &p,
        "render.mp4",
        &path,
        true,
        Some(&json!({"passed":true,"stage_status":{"audio_rendered_ok":true}})),
    )
    .unwrap();
    let mut report = av_sync::classify(Default::default());
    report.video_path = path.display().to_string();
    report.reference_kind = "project";
    report.output_path = Some(fixed.display().to_string());
    report.status = av_sync::SyncStatus::Corrected;
    report.residual_ms = Some(0.);
    let audit = Audit {
        frames: 100,
        reference_frames: 100,
        shots: vec![Shot::new(0, 0, 100, 25.)],
        ..Default::default()
    };
    report.audit = Some(audit.clone());
    report.post_audit = Some(Audit {
        passed: true,
        ..audit
    });
    receipt.apply_sync(&report).unwrap();
    p.last_delivery = Some(receipt.clone());
    assert_eq!(delivery::inspect(&p)["repair"]["av_passed"], false);
    report.streams_verified = true;
    receipt.apply_sync(&report).unwrap();
    p.last_delivery = Some(receipt);
    let view = delivery::inspect(&p);
    assert_eq!(view["status"], "failed");
    assert_eq!(view["repair"]["av_passed"], true);
    assert_eq!(view["repair"]["status"], "pending");
    fs::write(fixed, b"replaced").unwrap();
    assert_eq!(delivery::inspect(&p)["repair"]["status"], "stale");
}

#[test]
fn loopback_receipt_is_bound_to_project_revision_and_bytes() {
    use super::{
        av_sync, live, server,
        shot_qc::{Audit, Shot},
    };
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("project.hmproj.json");
    let out = dir.path().join("render.mp4");
    let mut p = sample();
    p.source_media[0].path = dir.path().join("source.mp4").display().to_string();
    fs::write(&p.source_media[0].path, b"source").unwrap();
    fs::write(&out, b"version1").unwrap();
    p.last_delivery = Some(
        DeliveryReceipt::record(
            &p,
            "render.mp4",
            &out,
            true,
            Some(&json!({"passed":true,"stage_status":{"audio_rendered_ok":true}})),
        )
        .unwrap(),
    );
    save_project_atomic(&file, &p).unwrap();
    let srv = server::start_local_server_ephemeral(std::sync::Arc::new(|_, _| {})).unwrap();
    srv.set_active_project(file.clone(), p.clone());
    let session: server::SessionInfo = serde_json::from_value(json!({
        "pid":std::process::id(),"port":srv.port,"token":srv.active_token_string().unwrap(),
        "started_at":now_iso()
    }))
    .unwrap();
    let call = |method, params| server::call_live_rpc(&session, method, &params);
    assert!(call(
        "live.publish",
        json!({"phase":"finalized","audit_status":"passed"})
    )
    .is_err());
    assert_eq!(
        call("project.inspect", json!({})).unwrap()["delivery"]["status"],
        "pending"
    );
    call("review.add", json!({"comment":"需要复查","start_ms":5})).unwrap();
    let mut report = av_sync::classify(Default::default());
    report.status = av_sync::SyncStatus::Aligned;
    report.video_path = out.display().to_string();
    report.reference_kind = "project";
    report.audit = Some(Audit {
        passed: true,
        frames: 100,
        reference_frames: 100,
        shots: vec![Shot::new(0, 0, 100, 25.)],
        ..Default::default()
    });
    server::commit_sync(&srv, &file, &p, &report, None).unwrap();
    let saved = load_project(&file).unwrap();
    assert_eq!(saved.review_notes.len(), 1);
    let ptr = live::checked_pointer(&file, &saved).unwrap();
    assert!(ptr.current_job.is_none());
    assert_eq!(ptr.audit_status, live::LiveAuditStatus::Auditing);
    assert_eq!(call("project.inspect",json!({})).unwrap()["delivery"]["technical_status"],"passed");
    assert_eq!(call("project.summary", json!({})).unwrap()["delivery_status"],"pending");
    assert!(server::commit_sync(&srv, &file, &p, &report, None).is_err());
    fs::write(&out, b"version2").unwrap();
    assert_eq!(
        call("project.summary", json!({})).unwrap()["delivery_status"],
        "stale"
    );
    assert_ne!(
        live::checked_pointer(&file, &saved).unwrap().audit_status,
        live::LiveAuditStatus::Passed
    );
    assert!(call("project.inspect", json!({"expected_revision":0})).is_err());
    srv.stop();
}

#[test]
fn track_and_marker_overflow_never_writes_or_truncates() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("project.hmproj.json");
    let asset = sample().source_media.remove(0);
    let mut p = init_project_from_media_list(None, vec![asset; 200]).unwrap();
    p.markers = (0..200)
        .map(|i| {
            serde_json::from_value(json!({"marker_id":format!("m{i}"),
        "at_ms":i*20,"label":"切点"}))
            .unwrap()
        })
        .collect();
    save_project_atomic(&file, &p).unwrap();
    let before = fs::read(&file).unwrap();
    assert!(draft::apply_direct_op(
        &mut p,
        "超限分割",
        EditOp::SplitClip {
            clip_id: "clip_1".into(),
            at_ms: 2000
        }
    )
    .is_err());
    assert_eq!(p.tracks[0].clips.len(), 200);
    assert!(p.undo_stack.is_empty());
    p.markers.push(p.markers[0].clone());
    assert!(save_project_atomic(&file, &p).is_err());
    assert_eq!(fs::read(&file).unwrap(), before);
}

#[test]
fn t0_repeated_black_frames_have_no_cumulative_audio_drift() {
    for fps in [24., 25., 30., 60., 24000. / 1001., 30000. / 1001.] {
        let mut media = sample().source_media.remove(0);
        media.fps = fps;
        media.duration_ms = 1000;
        let mut p = init_project_from_media_list(None, vec![media; 200]).unwrap();
        for clip in &p.tracks[0].clips[..199] {
            p.time_jumps.push(
                serde_json::from_value(json!({
                    "insert_id":clip.clip_id, "after_clip_id":clip.clip_id, "black_duration_ms":200
                }))
                .unwrap(),
            );
        }
        let inserted_frames = (0.2 * fps).round() as u64;
        let mut shift = 0;
        for (i, (cut, delta)) in p.time_jump_shifts_ms().into_iter().enumerate() {
            shift += delta;
            let expected = (((i + 1) as u64 * inserted_frames) as f64 * 1000. / fps).round() as u64;
            assert_eq!(shift, expected, "{fps} fps 第 {} 次插黑", i + 1);
            assert_eq!(p.shift_ms_for_time_jumps(cut), cut + expected);
        }
        assert_eq!(
            p.planned_picture_spans().last().unwrap().end_ms,
            199_000 + shift
        );
        let segments = super::post_finish::plan_cut_isolated_segments(&p);
        assert_eq!(
            segments.last().unwrap().end_frame,
            (200. * fps).round() as u64 + 199 * inserted_frames
        );
        assert_eq!(p.rendered_total_duration_ms(), 200_000 + shift);
    }
}

#[test]
fn t0_cannot_overwrite_newer_revision_or_drop_unknown_empty_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("legacy.hmproj.json");
    let mut p = sample();
    let old = p.clone();
    p.revision += 1;
    save_project_atomic(&file, &p).unwrap();
    let saved = fs::read(&file).unwrap();
    assert!(save_project_atomic(&file, &old).is_err());
    assert_eq!(fs::read(&file).unwrap(), saved);
    for field in [json!(null), json!([]), json!(""), json!(false)] {
        let mut raw = serde_json::to_value(&p).unwrap();
        raw["tracks"][0]["clips"][0]["future_range_lock"] = field;
        let bytes = serde_json::to_vec(&raw).unwrap();
        fs::write(&file, &bytes).unwrap();
        assert!(save_project_atomic(&file, &p).is_err());
        assert_eq!(fs::read(&file).unwrap(), bytes);
    }
}

#[test]
fn t0_unrelated_job_does_not_republish_an_old_pass() {
    use super::live::{self, LiveAuditStatus, LivePhase, LiveVersionEntry};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("project.hmproj.json");
    let output = dir.path().join("movie.mp4");
    fs::write(&output, b"encoded").unwrap();
    let mut p = sample();
    p.source_media[0].path = dir.path().join("source.mp4").display().to_string();
    fs::write(&p.source_media[0].path, b"source").unwrap();
    let r = DeliveryReceipt::record(
        &p,
        "render.mp4",
        &output,
        true,
        Some(&json!({"passed":true,"stage_status":{"audio_rendered_ok":true}})),
    )
    .unwrap();
    let mut saved = serde_json::to_value(r).unwrap();
    saved["av_passed"] = json!(true);
    p.last_delivery = Some(serde_json::from_value(saved).unwrap());
    assert_eq!(delivery::inspect(&p)["technical_status"], "passed");
    for kind in ["score.separate_local", "export.jianying", "draft_snapshot"] {
        live::publish_live_version(
            &path,
            &p.project_id,
            LiveVersionEntry {
                version_id: kind.into(),
                kind: kind.into(),
                label: kind.into(),
                revision: p.revision,
                created_at: now_iso(),
                preview_path: None,
            },
            LivePhase::ReviewReady,
            LiveAuditStatus::Auditing,
            None,
            true,
        )
        .unwrap();
        let ptr = live::checked_pointer(&path, &p).unwrap();
        assert_ne!(ptr.audit_status, LiveAuditStatus::Passed);
        let summary = rpc::build_project_summary(&p, &path, "test");
        assert_ne!(summary["phase"], "finalized");
        assert_ne!(summary["audit_status"], "passed");
        assert_ne!(summary["delivery_status"], "passed");
        let inspected =
            rpc::execute_on_loaded_project("project.inspect", &json!({}), &mut p, &path).unwrap();
        assert_eq!(inspected["delivery"]["status"], summary["delivery_status"]);
        assert_eq!(
            delivery::inspect(&p)["technical_status"],
            "passed",
            "保留已核验的历史产物"
        );
    }
}

#[test]
fn t0_pull_binds_only_server_proof_and_renews_exactly_the_same_selection() {
    use super::cloud::{
        resolve_board_clips, verify_board_source, ClipScope, ResolvedBoardEntry, TakeBoardResponse,
    };
    let mut board: TakeBoardResponse =
        serde_json::from_value(contract()["selection"].clone()).unwrap();
    assert!(verify_board_source(&board, 11, Some("fixture-delivery")).is_ok());
    assert!(verify_board_source(&board, 12, None).is_err());
    assert!(verify_board_source(&board, 11, Some("not-the-current-board")).is_err());
    let mut initial = resolve_board_clips(11, 1, &board, ClipScope::Selected, false);
    board.items[0].candidates[1].video_url = Some("fixture/renewed.mp4".into());
    let renewed = resolve_board_clips(11, 1, &board, ClipScope::PreferSelected, false);
    initial.renew_urls(&renewed).unwrap();
    assert_eq!(initial.clip_count, 1);
    let ResolvedBoardEntry::Clip(selected) = &initial.entries[0] else {
        panic!("缺少原始候选")
    };
    assert_eq!(selected.video_url, "fixture/renewed.mp4");
    let before = initial.entries.clone();
    board.items[0].selection.as_mut().unwrap().start_ms = Some(900);
    let changed = resolve_board_clips(11, 1, &board, ClipScope::Selected, false);
    assert_eq!(
        initial.renew_urls(&changed).unwrap_err().code,
        "CLOUD_SOURCE_DRIFTED"
    );
    assert_eq!(initial.entries, before);
    board.delivery_fingerprint = None;
    assert!(verify_board_source(&board, 11, Some("fixture-delivery")).is_err());
    // 旧端未提供比对目标时仍可拉片，但不补写任何伪造的证明。
    assert!(verify_board_source(&board, 11, None).is_ok());
}

#[test]
fn t0_invalid_render_formats_rejected_before_job_creation() {
    use super::server;
    let srv = server::start_local_server_ephemeral(std::sync::Arc::new(|_, _| {})).unwrap();
    let session: server::SessionInfo = serde_json::from_value(json!({
        "pid":std::process::id(),"port":srv.port,"token":srv.active_token_string().unwrap(),
        "started_at":now_iso()
    }))
    .unwrap();
    for method in ["render.mp4", "render.post_finish", "export.jianying"] {
        for format in [
            json!(""),
            json!("otio"),
            json!(null),
            json!(42),
            json!("fcpxml"),
        ] {
            let args = json!({"method":method,"params":{"format":format}});
            let error = server::call_live_rpc(&session, "job.start", &args).unwrap_err();
            assert_eq!(error.code, "INVALID_INPUT", "{method}: {format}");
            assert!(error.message.contains("格式"));
            assert!(!srv.has_active_jobs());
        }
    }
    let error = server::call_live_rpc(
        &session,
        "job.start",
        &json!({"method":"cloud.pull",
        "params":{"project_id":9,"episode_id":101,"clip_scope":"latest_success"}}),
    )
    .unwrap_err();
    assert_eq!(error.code, "INVALID_INPUT");
    srv.stop();
}

#[test]
fn t0_legacy_render_remains_visible_without_signoff() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("project.hmproj.json");
    let video = dir.path().join("old.mp4");
    let mut raw: serde_json::Value = serde_json::from_str(include_str!(
        "../../tests/fixtures/legacy-0.5.6.hmproj.json"
    ))
    .unwrap();
    raw["last_render"]["output_path"] = json!(video);
    let bytes = serde_json::to_vec(&raw).unwrap();
    fs::write(&project, &bytes).unwrap();
    fs::write(&video, b"history").unwrap();
    let row = super::projects::summarize_project(&project).unwrap();
    assert!(row.has_render, "历史导出仍应出现在已导出筛选中");
    let p = load_project(&project).unwrap();
    let status = rpc::build_project_summary(&p, &project, "test");
    assert_ne!(status["audit_status"], "passed");
    assert!(status["outputs"]["latest_mp4"].is_null());
    assert_eq!(fs::read(&project).unwrap(), bytes);
}

#[test]
fn t0_preflight_keeps_originals_and_existing_output_intact() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("project.hmproj.json");
    let output = dir.path().join("exported.mp4");
    let source = dir.path().join("source.mp4");
    fs::write(&source, b"source").unwrap();
    fs::write(&output, b"existing").unwrap();
    let mut p = sample();
    p.source_media[0].path = source.display().to_string();
    save_project_atomic(&file, &p).unwrap();
    let before = fs::read(&file).unwrap();
    for method in [
        "render.mp4",
        "render.post_finish",
        "export.clips_zip",
        "export.stems",
    ] {
        for target in [&file, &source] {
            let err = rpc::preflight_export(method, &json!({"output_path":target}), &p, &file)
                .unwrap_err();
            assert_eq!(err.code, "INVALID_INPUT");
        }
    }
    let clip = p.tracks[0].clips[0].clone();
    p.tracks[0].clips.resize(201, clip);
    let err =
        rpc::execute_on_loaded_project("render.mp4", &json!({"output_path":output}), &mut p, &file)
            .unwrap_err();
    assert_eq!(err.code, "TRACK_CLIP_LIMIT");
    assert_eq!(fs::read(&output).unwrap(), b"existing");
    assert_eq!(fs::read(&source).unwrap(), b"source");
    assert_eq!(fs::read(&file).unwrap(), before);
}
