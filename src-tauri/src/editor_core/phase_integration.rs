//! T0–T5 跨阶段故障注入。仅使用临时目录、合成字节、人工标注及 FFmpeg 测试图。
use super::{draft, editorial, model::*, rpc, workspace as ws};
use serde_json::{json, Value};
use std::{fs, path::Path};

fn sample(dir: &Path) -> ProjectFile {
    let path = dir.join("input.mp4");
    fs::write(&path, b"sample").unwrap();
    let m = MediaAsset {
        media_id: "m".into(),
        path: path.to_string_lossy().into_owned(),
        duration_ms: 2000,
        width: 256,
        height: 144,
        fps: 25.,
        has_audio: false,
        size_bytes: 6,
        sha256_prefix: ws::hash(b"sample"),
        source_clock: None,
        preview: None,
    };
    init_project_from_media_list(None, vec![m.clone(), m]).unwrap()
}
fn call(p: &mut ProjectFile, path: &Path, m: &str, a: Value) -> Value {
    rpc::execute_on_loaded_project(m, &a, p, path).unwrap()
}
fn apply(p: &mut ProjectFile, path: &Path, m: &str, mut a: Value) -> Value {
    let preview = call(p, path, m, a.clone());
    a["confirm"] = json!(true);
    a["plan"] = preview["plan"].clone();
    call(p, path, m, a)
}
fn audio(p: &ProjectFile, id: &str, track: &str, start: u64, len: u64) -> AudioClip {
    serde_json::from_value(
        json!({"track_id":track,"clip_id":id,"path":p.source_media[0].path,
  "start_ms":start,"duration_ms":len,"source_duration_ms":4000,"label":id}),
    )
    .unwrap()
}
fn protect(p: &mut ProjectFile) {
    p.workspace.edits.protected.push(editorial::Event {
        id: "beat".into(),
        clip_id: "clip_2".into(),
        start_ms: 2500,
        end_ms: 3000,
        kind: "story".into(),
        reason: "必须保留".into(),
    });
    p.workspace.edits.story_order.push("beat".into());
    editorial::mark(p);
}
#[test]
fn lost_locks_cannot_be_hidden_by_direct_draft_or_replay() {
    let d = tempfile::tempdir().unwrap();
    let file = d.path().join("p.json");
    let mut p = sample(d.path());
    p.audio_clips.push(audio(&p, "fx", "a6", 2300, 400));
    p.audio_tracks
        .push(serde_json::from_value(json!({"track_id":"a6","locked":true})).unwrap());
    for (m, a) in [
        ("audio.remove", json!({"clip_id":"fx"})),
        (
            "draft.propose",
            json!({"expected_revision":p.revision,"author":"test","ops":[{"op":"remove_audio_clip","clip_id":"fx"}]}),
        ),
        (
            "draft.propose",
            json!({"expected_revision":p.revision,"author":"test","ops":[{"op":"delete_range","start_ms":300,"end_ms":700,"reason":"无声"}]}),
        ),
    ] {
        let old = json!(p);
        let err = rpc::execute_on_loaded_project(m, &a, &mut p, &file).expect_err(m);
        assert_eq!(err.code, "LOCKED_TARGET", "{m}");
        assert_eq!(old, json!(p));
    }
}
#[test]
fn trim_twice_maps_protected_events_from_the_same_baseline() {
    let d = tempfile::tempdir().unwrap();
    let mut p = sample(d.path());
    protect(&mut p);
    for n in [1600, 1800, 2000] {
        draft::apply_direct_op(
            &mut p,
            "收边",
            EditOp::TrimClip {
                clip_id: "clip_1".into(),
                new_start_ms: None,
                new_source_in_ms: None,
                new_duration_ms: n,
            },
        )
        .unwrap();
        let ev = &p.workspace.edits.protected[0];
        assert_eq!((ev.start_ms, ev.end_ms), (n + 500, n + 1000));
    }
}
#[test]
fn duplicate_keeps_dependencies_and_holds_without_inheriting_approval() {
    let d = tempfile::tempdir().unwrap();
    let home = d.path().join("managed");
    let source_dir = home.join("first");
    fs::create_dir_all(&source_dir).unwrap();
    let path = source_dir.join("project.hmproj.json");
    let mut p = super::phase_one::init(d.path());
    let id = p.tracks[0].clips[0].clip_id.clone();
    apply(
        &mut p,
        &path,
        "clip.freeze_frame",
        json!({"clip_id":id,"at_ms":800}),
    );
    let child = p.tracks[0].clips[2].clip_id.clone();
    p.workspace.edits.protected.push(editorial::Event {
        id: "required".into(),
        clip_id: child.clone(),
        start_ms: 3000,
        end_ms: 3400,
        kind: "story".into(),
        reason: "确认事件".into(),
    });
    p.workspace.edits.story_order.push("required".into());
    p.workspace
        .edits
        .links
        .insert("overlay:first".into(), child);
    p.workspace.edits.reviewed = Some(editorial::picture_key(&p).unwrap());
    p.workspace
        .acceptance
        .insert("package:otio".into(), json!({"status":"passed"}));
    p.workspace
        .sound_style
        .manual
        .insert("first".into(), vec!["text".into()]);
    super::sound_style::mark(&mut p);
    save_project_atomic(&path, &p).unwrap();
    let copy = super::projects::duplicate_project_in(&home, &path, None).unwrap();
    let q = load_project(Path::new(&copy.project_path)).unwrap();
    assert_ne!(p.project_id, q.project_id);
    assert_eq!(q.workspace.edits.protected, p.workspace.edits.protected);
    assert_eq!(q.workspace.edits.links, p.workspace.edits.links);
    assert_eq!(
        q.workspace.sound_style.manual,
        p.workspace.sound_style.manual
    );
    assert!(
        q.workspace.edits.reviewed.is_none()
            && q.workspace.acceptance.is_empty()
            && q.cloud_binding.is_none()
    );
    assert!(super::picture::frozen(&q, &q.tracks[0].clips[1]));
    assert!(q.workspace.required.iter().any(|s| s == "picture-v1"));
    fs::rename(&source_dir, home.join("offline")).unwrap();
    assert!(super::media_index::sources(&q).is_ok());
    assert!(q
        .workspace
        .edits
        .picture
        .values()
        .all(|o| o.still.as_ref().is_some_and(|f| f.is_file())));
}
#[test]
fn portable_keeps_creative_state_without_old_nle_receipts() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("p.json");
    let mut p = sample(d.path());
    protect(&mut p);
    p.last_nle_export = Some(json!({"latest":"otio","otio":{"directory":"outside/delivery"}}));
    p.workspace
        .acceptance
        .insert("package:otio".into(), json!({"status":"passed"}));
    save_project_atomic(&path, &p).unwrap();
    let out =
        super::media_index::copy_project(&path, &p, &json!({"directory":d.path()}), true).unwrap();
    let q = load_project(Path::new(out["project_path"].as_str().unwrap())).unwrap();
    assert!(q.last_nle_export.is_none());
    assert!(q.workspace.acceptance.is_empty());
    assert_eq!(p.workspace.edits.protected, q.workspace.edits.protected);
}
#[test]
fn reverted_split_restores_binding_and_story_not_only_picture() {
    let d = tempfile::tempdir().unwrap();
    let mut p = sample(d.path());
    protect(&mut p);
    let path = d.path().join("p.json");
    p.audio_clips.push(audio(&p, "fx", "a6", 2600, 200));
    p.workspace
        .edits
        .links
        .insert("audio:fx".into(), "clip_2".into());
    let orig = p.workspace.edits.clone();
    let rev = p.revision;
    let ask = call(
        &mut p,
        &path,
        "draft.propose",
        json!({"expected_revision":rev,"author":"test","ops":[{"op":"split_clip","clip_id":"clip_2","at_ms":2400}]}),
    );
    let id = ask["draft"]["draft_id"].clone();
    call(
        &mut p,
        &path,
        "draft.apply",
        json!({"draft_id":id,"expected_revision":rev}),
    );
    assert_ne!(p.workspace.edits.links, orig.links);
    save_project_atomic(&path, &p).unwrap();
    let mut p = load_project(&path).unwrap();
    apply(&mut p, &path, "history.revert", json!({"id":id}));
    assert_eq!(p.workspace.edits.links, orig.links);
    assert_eq!(p.workspace.edits.protected, orig.protected);
    editorial::validate(&p, &p).unwrap();
}

#[test]
fn clock_ignores_attached_art_and_preserves_large_signed_pts_and_original_rate() {
    let doc = json!([
     {"index":0,"codec_type":"video","disposition":{"attached_pic":1},"time_base":"1/25","avg_frame_rate":"25/1"},
     {"index":1,"codec_type":"audio","time_base":"1/48000","start_pts":-960},
     {"index":2,"codec_type":"video","time_base":"1/30000","start_pts":9007199254740993i64,"avg_frame_rate":"30000/1001"}
    ]);
    let values = doc.as_array().unwrap();
    assert!(super::ffmpeg::source_clock(&values[..2]).is_err());
    let clock = super::ffmpeg::source_clock(values).unwrap();
    assert_eq!(clock.video.stream_index, 2);
    assert_eq!(clock.video.first_pts.as_deref(), Some("9007199254740993"));
    assert_eq!(clock.audio.unwrap().first_pts.as_deref(), Some("-960"));
    assert_eq!(clock.fps_num.zip(clock.fps_den), Some((30000, 1001)));
    assert_eq!(super::time_map::rate_pair(29.97), (2997, 100));
    assert_eq!(super::time_map::rate_pair(30000. / 1001.), (30000, 1001));
    let d = tempfile::tempdir().unwrap();
    let mut p = sample(d.path());
    p.tracks[0].clips[1].start_ms += 400;
    let segs = super::post_finish::plan_cut_isolated_segments(&p);
    assert_eq!(segs.len(), 3);
    assert!(!segs[1].allow_interpolate);
    assert!(
        p.planned_picture_spans().is_empty(),
        "手工留空不能自动签收黑帧"
    );
}
#[cfg(not(feature = "commercial-gui"))]
#[test]
fn probed_rate_survives_project_edit_render_seal_and_interchange() {
    let d = tempfile::tempdir().unwrap();
    let src = d.path().join("raw.mp4");
    let path = d.path().join("p.json");
    let tools = super::ffmpeg::resolve_ffmpeg_tools().unwrap();
    assert!(super::ffmpeg::make_command(&tools.ffmpeg_bin)
        .args([
            "-nostdin",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=256x144:r=30000/1001:d=2",
            "-an",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast"
        ])
        .arg(&src)
        .status()
        .unwrap()
        .success());
    let m = super::ffmpeg::probe_media(&tools, &src).unwrap();
    let mut p = init_project_from_media(None, m);
    assert_eq!(p.fps, 30000. / 1001.);
    p.audio_mix.music_duck = false;
    save_project_atomic(&path, &p).unwrap();
    let mut p = load_project(&path).unwrap();
    let clip_id = p.tracks[0].clips[0].clip_id.clone();
    apply(&mut p, &path, "clip.reverse", json!({"clip_id":clip_id}));
    save_project_atomic(&path, &p).unwrap();
    let out = d.path().join("done.mp4");
    call(&mut p, &path, "render.mp4", json!({"output_path":out}));
    save_project_atomic(&path, &p).unwrap();
    let actual = super::ffmpeg::probe_media(&tools, &out).unwrap();
    assert_eq!(actual.fps, 30000. / 1001.);
    let version = call(&mut p, &path, "version.seal", json!({}));
    save_project_atomic(&path, &p).unwrap();
    let a = json!({"version_id":version["id"],"expected_project_id":p.project_id,"expected_write_seq":p.write_seq.get(),"expected_revision":p.revision,"overlay_mode":"skip"});
    let nle = call(&mut p, &path, "export.fcpxml", a);
    save_project_atomic(&path, &p).unwrap();
    let doc = fs::read_to_string(nle["output_path"].as_str().unwrap()).unwrap();
    assert!(doc.contains("frameDuration=\"1001/30000s\""));
    assert_eq!(super::joint_qc::packages(&p)["fcpxml"]["status"], "pending");
    fs::write(src, b"changed").unwrap();
    assert_eq!(super::joint_qc::packages(&p)["fcpxml"]["status"], "stale");
    assert_eq!(super::delivery::inspect(&p)["status"], "stale");
}

#[test]
fn interior_delete_keeps_separated_words_denoise_and_gain_on_correct_source() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("p.json");
    let mut p = sample(d.path());
    let mut line = audio(&p, "line", "a2", 0, 2000);
    line.stem_origin = Some("separated".into());
    line.gain_points = vec![
        GainPoint {
            time_ms: 0,
            level: 0.2,
        },
        GainPoint {
            time_ms: 2000,
            level: 1.2,
        },
    ];
    p.audio_clips.push(line);
    p.audio_clips.push(audio(&p, "fx", "a6", 1500, 200));
    p.workspace
        .edits
        .links
        .insert("audio:line".into(), "clip_1".into());
    p.workspace
        .edits
        .links
        .insert("audio:fx".into(), "clip_1".into());
    let voice = call(&mut p, &path, "words.source", json!({"media_id":"a2_line"}));
    call(
        &mut p,
        &path,
        "transcript.record",
        json!({"media_id":"a2_line","source_version":voice["source_version"],"confirm":true,
  "words":[{"word_id":"tail","text":"继续","start_ms":1500,"end_ms":1700}]}),
    );
    let word = call(&mut p, &path, "words.list", json!({}))["projected"][0]["source"].clone();
    call(
        &mut p,
        &path,
        "anchor.set",
        json!({"target_type":"audio","target_id":"fx","anchor":{"clip_instance_id":"line","start_word":word,"offset_ms":0}}),
    );
    p.audio_mix.audio_finish_preset = Some("gentle_denoise".into());
    p.audio_mix.denoise_backend = Some("ffmpeg".into());
    p.audio_mix
        .denoise_windows
        .push(super::dialogue_finish::Window {
            track_id: "a2".into(),
            clip_id: "line".into(),
            start_ms: 200,
            end_ms: 1850,
            sha256: ws::hash(b"sample"),
            protected: vec![(1550, 1600)],
            reviewer: "test".into(),
            reason: "人工对白窗".into(),
        });
    let old = json!(p.audio_clips);
    draft::apply_direct_op(
        &mut p,
        "删除内段",
        EditOp::DeleteRange {
            start_ms: 600,
            end_ms: 1000,
            reason: "无声".into(),
            force_speech_cut: false,
        },
    )
    .unwrap();
    let lines = p
        .audio_clips
        .iter()
        .filter(|v| v.track_id == "a2")
        .collect::<Vec<_>>();
    assert_eq!(lines.len(), 2);
    assert_eq!(
        (
            lines[1].start_ms,
            lines[1].source_in_ms,
            lines[1].duration_ms
        ),
        (600, 1000, 1000)
    );
    assert!((lines[1].gain_points[0].level - 0.7).abs() < 1e-6);
    let fx = p.audio_clips.iter().find(|c| c.clip_id == "fx").unwrap();
    assert_eq!(fx.start_ms, 1100);
    assert_eq!(
        fx.word_anchor.as_ref().unwrap().clip_instance_id,
        lines[1].clip_id
    );
    assert_eq!(
        p.workspace.edits.links["audio:fx"],
        p.tracks[0].clips[1].clip_id
    );
    assert_eq!(p.audio_mix.denoise_windows.len(), 2);
    assert_eq!(p.audio_mix.denoise_windows[1].protected, vec![(1550, 1600)]);
    super::dialogue_finish::validate(&p).unwrap();
    draft::undo_last(&mut p).unwrap();
    assert_eq!(old, json!(p.audio_clips));
}

#[test]
fn publication_validates_the_entire_batch_before_the_first_file() {
    let d = tempfile::tempdir().unwrap();
    let p = sample(d.path());
    let path = d.path().join("p.json");
    save_project_atomic(&path, &p).unwrap();
    let before = fs::read(&path).unwrap();
    let (a, first) = ws::stage(&d.path().join("out.mp4")).unwrap();
    let (b, second) = ws::stage(&d.path().join("out.verified.json")).unwrap();
    fs::write(&a, b"movie").unwrap();
    fs::write(&b, b"check").unwrap();
    ws::enqueue(&p, &a, &first).unwrap();
    ws::enqueue(&p, &b, &second).unwrap();
    fs::write(&b, b"other").unwrap();
    assert!(save_project_atomic(&path, &p).is_err());
    assert!(!first.exists() && !second.exists());
    assert_eq!(fs::read(&path).unwrap(), before);
    assert!(!ws::root(&path).join("publication.json").exists());
    fs::write(&b, b"check").unwrap();
    save_project_atomic(&path, &p).unwrap();
    assert!(first.exists() && second.exists());
}
#[cfg(not(feature = "commercial-gui"))]
#[test]
fn copy_packages_recheck_source_before_commit() {
    let d = tempfile::tempdir().unwrap();
    let mut p = super::phase_one::init(d.path());
    let path = d.path().join("p.json");
    save_project_atomic(&path, &p).unwrap();
    let dest = d.path().join("shots.zip");
    call(
        &mut p,
        &path,
        "export.clips_zip",
        json!({"output_path":dest,"include_audio":false}),
    );
    let original = fs::read(&p.source_media[0].path).unwrap();
    let mut changed = original.clone();
    *changed.last_mut().unwrap() ^= 1;
    fs::write(&p.source_media[0].path, changed).unwrap();
    assert!(save_project_atomic(&path, &p).is_err());
    assert!(!dest.exists());
    assert!(load_project(&path).unwrap().last_clips_zip_export.is_none());
    fs::write(&p.source_media[0].path, original).unwrap();
    save_project_atomic(&path, &p).unwrap();
    assert!(dest.is_file());
}

#[test]
fn index_tracks_original_through_reversal_split_hold_and_reopen() {
    let d = tempfile::tempdir().unwrap();
    let mut p = super::phase_one::init(d.path());
    let path = d.path().join("p.json");
    let id = p.tracks[0].clips[0].clip_id.clone();
    let media = p.source_media[0].media_id.clone();
    apply(&mut p, &path, "clip.reverse", json!({"clip_id":id}));
    apply(
        &mut p,
        &path,
        "clip.freeze_frame",
        json!({"clip_id":id,"at_ms":800}),
    );
    save_project_atomic(&path, &p).unwrap();
    let mut p = load_project(&path).unwrap();
    let v = call(&mut p, &path, "media.query", json!({"media_id":media}));
    assert_eq!(v["instances"].as_array().unwrap().len(), 3);
    assert_eq!(v["used"], json!([[1200, 2000], [1160, 1200], [0, 1200]]));
    assert_eq!(v["unused"], json!([]));
    assert_eq!(v["instances"][1]["held"], true);
    for at in [0, 799, 800, 1000, 2799, 2800, 3999] {
        let trace = call(&mut p, &path, "trace.output", json!({"at_ms":at}));
        assert_eq!(trace["media_id"], media);
        let row = v["instances"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["clip_id"] == trace["clip_id"])
            .unwrap();
        let src = trace["source_ms"].as_u64().unwrap();
        assert!(
            row["source_in_ms"].as_u64().unwrap() <= src
                && src < row["source_end_ms"].as_u64().unwrap()
        );
    }
}
#[test]
fn manual_template_locks_and_unlock_only_transactions_are_distinct() {
    let d = tempfile::tempdir().unwrap();
    let mut p = super::phase_one::init(d.path());
    p.workspace
        .sound_style
        .manual
        .insert("first".into(), vec!["anchor".into()]);
    let old = json!(p);
    let rev = p.revision;
    let op = EditOp::MoveOverlay {
        overlay_id: "first".into(),
        anchor: NineGridAnchor::LowerRight,
    };
    assert_eq!(
        draft::propose_draft(&mut p, rev, "agent", "fixture", "移位", vec![op.clone()])
            .unwrap_err()
            .code,
        "LOCKED_TARGET"
    );
    assert_eq!(
        draft::apply_direct_op(&mut p, "移位", op).unwrap_err().code,
        "LOCKED_TARGET"
    );
    assert_eq!(json!(p), old);
    let id = p.tracks[0].clips[0].clip_id.clone();
    for locked in [true, false] {
        draft::apply_direct_op(
            &mut p,
            "切换锁",
            EditOp::SetClipLock {
                clip_id: id.clone(),
                locked,
            },
        )
        .unwrap();
        assert_eq!(p.tracks[0].clips[0].locked, locked);
    }
}
#[test]
fn draft_rejected_if_lock_added_after_preview_and_reopen() {
    let d = tempfile::tempdir().unwrap();
    let mut p = sample(d.path());
    let rev = p.revision;
    p.audio_clips.push(audio(&p, "fx", "a5", 2100, 200));
    let proposal = draft::propose_draft(
        &mut p,
        rev,
        "agent",
        "fixture",
        "删除",
        vec![EditOp::RemoveAudioClip {
            clip_id: "fx".into(),
        }],
    )
    .unwrap();
    p.audio_tracks
        .push(serde_json::from_value(json!({"track_id":"a5","locked":true})).unwrap());
    let path = d.path().join("p.json");
    save_project_atomic(&path, &p).unwrap();
    let mut p = load_project(&path).unwrap();
    let before = json!(p);
    assert_eq!(
        draft::apply_draft(&mut p, &proposal.draft_id, Some(rev))
            .unwrap_err()
            .code,
        "LOCKED_TARGET"
    );
    assert_eq!(before, json!(p));
}

#[test]
fn upgraded_legacy_edits_never_bypass_story_or_move_independent_objects() {
    let d = tempfile::tempdir().unwrap();
    let mut p = sample(d.path());
    let path = d.path().join("p.json");
    p.main_track_magnet = None;
    protect(&mut p);
    let old = json!(p);
    assert!(rpc::execute_on_loaded_project(
        "clip.remove",
        &json!({"clip_id":"clip_2"}),
        &mut p,
        &path
    )
    .is_err());
    assert_eq!(old, json!(p));
    p.subtitles.push(
        serde_json::from_value(
            json!({"cue_id":"s","start_ms":2700,"end_ms":3000,"text":"独立","role":"dialogue"}),
        )
        .unwrap(),
    );
    let mut a = audio(&p, "voice", "a2", 2700, 300);
    a.subtitle_cue_id = Some("s".into());
    p.audio_clips.push(a);
    p.markers.push(
        serde_json::from_value(json!({"marker_id":"mark","label":"独立","at_ms":2700})).unwrap(),
    );
    for key in ["audio:voice", "marker:mark"] {
        p.workspace
            .edits
            .links
            .insert(key.into(), "independent".into());
    }
    draft::apply_direct_op(
        &mut p,
        "剪头",
        EditOp::DeleteRange {
            start_ms: 0,
            end_ms: 400,
            force_speech_cut: false,
            reason: "无声".into(),
        },
    )
    .unwrap();
    assert_eq!(p.subtitles[0].start_ms, 2700);
    assert_eq!(p.markers[0].at_ms, 2700);
    assert_eq!(p.audio_clips[0].start_ms, 2700);
    assert_eq!(p.workspace.edits.protected[0].start_ms, 2100);
    assert_eq!(p.main_track_magnet, None);
}
#[test]
fn reversed_picture_cannot_silently_reapprove_score() {
    let d = tempfile::tempdir().unwrap();
    let mut p = super::phase_one::init(d.path());
    let path = d.path().join("p.json");
    let key = compute_score_source_key(&p);
    p.score_plan=Some(serde_json::from_value(json!({"source_key":key,"cues":[{"title":"旧决定","action":"keep","start_ms":0,"end_ms":2000}]})).unwrap());
    let id = p.tracks[0].clips[0].clip_id.clone();
    apply(&mut p, &path, "clip.reverse", json!({"clip_id":id}));
    assert_eq!(p.score_plan.as_ref().unwrap().source_key, key);
    assert_ne!(compute_score_source_key(&p), key);
    draft::undo_last(&mut p).unwrap();
    assert_eq!(compute_score_source_key(&p), key);
}

#[test]
fn text_permission_never_turns_extra_fields_into_attachment_channels() {
    use super::review_windows::validate_scope;
    for value in [
        json!({"frames_b64":"unapproved"}),
        json!({"cast_reference_images":{"name":"x"}}),
        json!({"context":{"POSTER_PATH":"local"}}),
        json!({"note":"D:/folder/frame.png"}),
        json!({"note":r"\\shared\review\img.png"}),
        json!({"extra":"data:audio/wav;base64,AA=="}),
        json!({"ATTACHMENT":{"name":"extra"}}),
    ] {
        assert_eq!(
            validate_scope(&value, "text").unwrap_err().code,
            "REVIEW_CONSENT_REQUIRED"
        );
    }
    assert!(validate_scope(&json!({"subtitles":["今天是 1/3，继续。"]}), "text").is_ok());
}

#[test]
fn import_does_not_assign_an_unrelated_speaker_or_duck_outside_a_clip() {
    let d = tempfile::tempdir().unwrap();
    let mut p = sample(d.path());
    for (clip, speaker) in p.tracks[0].clips.iter_mut().zip(["甲", "乙"]) {
        clip.cloud_ref = Some(CloudClipRef {
            speakers: vec![speaker.into()],
            ..Default::default()
        });
    }
    let srt = "1\n00:00:00,120 --> 00:00:00,800\n早\n\n2\n00:00:01,880 --> 00:00:02,400\n出发\n\n3\n00:00:03,100 --> 00:00:03,500\n好\n";
    call(
        &mut p,
        &d.path().join("p.json"),
        "subtitle.import",
        json!({"srt_content":srt}),
    );
    let speakers: Vec<_> = p.subtitles.iter().map(|c| c.speaker.as_deref()).collect();
    assert_eq!(speakers, [Some("甲"), Some("乙"), Some("乙")]);
    assert!(
        super::automix::build_original_music_conflict_points(3000, 1000, &[(100, 900)]).is_empty()
    );
}

#[test]
fn stale_note_updates_leave_memory_and_disk_unchanged() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("p.json");
    let mut p = sample(d.path());
    let added = call(
        &mut p,
        &path,
        "review.add",
        json!({"start_ms":120,"comment":"检查位置"}),
    );
    save_project_atomic(&path, &p).unwrap();
    let before = json!(p);
    let file = fs::read(&path).unwrap();
    for method in ["review.update", "review.resolve"] {
        let args = json!({"note_id":added["note"]["note_id"], "expected_note_seq":999, "status":"dismissed","comment":"过期"});
        let err = rpc::execute_on_loaded_project(method, &args, &mut p, &path).unwrap_err();
        assert_eq!(err.code, "PROJECT_CHANGED");
        assert_eq!(before, json!(p));
        assert_eq!(file, fs::read(&path).unwrap());
    }
}

#[cfg(not(feature = "commercial-gui"))]
fn silent_chart(dir: &Path, index: usize, filter: &str) -> MediaAsset {
    let file = dir.join(format!("镜头 {index}.mp4"));
    let tools = super::ffmpeg::resolve_ffmpeg_tools().unwrap();
    let input = format!("testsrc2=size=256x144:rate=25:duration=6,{filter}");
    assert!(super::ffmpeg::make_command(&tools.ffmpeg_bin)
        .args([
            "-nostdin",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            &input,
            "-an",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast"
        ])
        .arg(&file)
        .status()
        .unwrap()
        .success());
    let media = super::ffmpeg::probe_media(&tools, &file).unwrap();
    assert!(!media.has_audio);
    media
}

#[cfg(not(feature = "commercial-gui"))]
#[test]
fn clean_reopen_and_reanalyze_respect_approved_picture_holds() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("project.hmproj.json");
    let m = silent_chart(d.path(), 1, "tpad=start=15:color=black");
    let mut p = init_project_from_media(None, m);
    p.audio_mix.music_duck = false;
    let srt = "1\n00:00:01,600 --> 00:00:02,400\n出发\n";
    call(&mut p, &path, "subtitle.import", json!({"srt_content":srt}));
    let result = call(&mut p, &path, "media.analyze", json!({"auto_draft":true}));
    let auto = result["auto_draft"]["draft_id"].as_str().unwrap();
    let mut locked = p.clone();
    locked.tracks[0].locked = true;
    assert!(draft::build_auto_clean_draft(&mut locked)
        .unwrap()
        .is_none());
    let mut audio_lock = p.clone();
    audio_lock
        .audio_clips
        .push(audio(&p, "cue", "a6", 3000, 200));
    audio_lock
        .audio_tracks
        .push(serde_json::from_value(json!({"track_id":"a6","locked":true})).unwrap());
    assert!(draft::build_auto_clean_draft(&mut audio_lock)
        .unwrap()
        .is_none());
    audio_lock
        .workspace
        .edits
        .links
        .insert("audio:cue".into(), "independent".into());
    assert!(draft::build_auto_clean_draft(&mut audio_lock)
        .unwrap()
        .is_some());
    draft::apply_draft(&mut p, auto, None).unwrap();
    assert_eq!(p.subtitles[0].start_ms, 1000);
    let id = p.tracks[0].clips[0].clip_id.clone();
    apply(
        &mut p,
        &path,
        "clip.freeze_frame",
        json!({"clip_id":id,"at_ms":3200,"duration_ms":800}),
    );
    save_project_atomic(&path, &p).unwrap();
    let mut p = load_project(&path).unwrap();
    assert!(super::picture::frozen(&p, &p.tracks[0].clips[1]));
    let again = call(&mut p, &path, "media.analyze", json!({"auto_draft":true}));
    assert!(again["auto_draft"].is_null(), "{again}");
    assert!(!draft::can_auto_remove(&p, 3200, 4000));

    let mut black = super::phase_one::init(d.path());
    assert!(!black.source_media[0].has_audio);
    let flagged = call(
        &mut black,
        &path,
        "media.analyze",
        json!({"auto_draft":true}),
    );
    assert!(flagged["auto_draft"].is_null());
    assert_eq!(flagged["findings"][0]["suggested_action"], "review_only");
    assert_eq!(flagged["analysis"]["safe_waste_count"], 0);
}

#[cfg(not(feature = "commercial-gui"))]
#[test]
fn direct_finish_checks_the_stage_clock_and_persists_only_its_own_receipt() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("project.hmproj.json");
    let media = vec![
        silent_chart(d.path(), 1, "null"),
        silent_chart(d.path(), 2, "negate"),
    ];
    let audio = d.path().join("时间标尺.wav");
    let tools = super::ffmpeg::resolve_ffmpeg_tools().unwrap();
    assert!(super::ffmpeg::make_command(&tools.ffmpeg_bin)
        .args([
            "-nostdin",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "anoisesrc=color=pink:sample_rate=48000:amplitude=0.35:duration=12:seed=127",
            "-af",
            "volume='0.1+0.8*abs(sin(t*3.65))':eval=frame",
            "-ac",
            "2",
            "-c:a",
            "pcm_s16le"
        ])
        .arg(&audio)
        .status()
        .unwrap()
        .success());
    let mut p = init_project_from_media_list(None, media).unwrap();
    p.audio_mix.music_duck = false;
    call(
        &mut p,
        &path,
        "audio.add",
        json!({"track_id":"a2","path":audio,"label":"标尺"}),
    );
    assert!(p.audio_clips[0].stem_origin.is_none());
    save_project_atomic(&path, &p).unwrap();
    let execute = |m: &str, args: Value| rpc::execute_headless(m, &args, Some(&path)).unwrap();
    for burn in [false, true] {
        if burn {
            execute(
                "subtitle.import",
                json!({"srt_content":"1\n00:00:05,600 --> 00:00:06,400\n出发\n"}),
            );
            execute(
                "structure.set_time_jumps",
                json!({"time_jumps":[{
                    "insert_id":"black","after_clip_id":p.tracks[0].clips[0].clip_id,"black_duration_ms":520,"time_text":"次日"
                }]}),
            );
            execute(
                "structure.set_ending_preset",
                json!({"ending_preset":{"enabled":true,"freeze_duration_ms":600}}),
            );
        }
        let out = d.path().join(format!("精修 {burn}.mp4"));
        let fps = if burn { 30000. / 1001. } else { 30. };
        let report = execute(
            "render.post_finish",
            json!({"output_path":out,"config":{"interpolate_mode":"fps","target_fps":fps}}),
        );
        assert_eq!(report["target_lufs"], p.target_lufs);
        let measured = report["integrated_lufs"].as_f64().unwrap();
        assert_eq!(
            report["loudness_passed"],
            (measured - p.target_lufs).abs() <= 2.5
        );
        assert!(report["true_peak_dbtp"].is_number());
        let probed = super::ffmpeg::probe_media(&tools, &out).unwrap();
        assert_eq!(probed.fps, fps);
        assert_eq!(report["actual_fps"], fps);
        assert_eq!(report["segment_count"], if burn { 4 } else { 2 });
        let active = load_project(&path).unwrap();
        let receipt = json!(active.last_delivery);
        assert_eq!(
            receipt["technical_evidence"]["integrated_lufs"],
            report["integrated_lufs"]
        );
        let hash = receipt["finish"]["clock_sha256"].as_str().unwrap();
        assert_ne!(receipt["sha256"], hash);
        let bytes = fs::read(&path).unwrap();
        let stale = json!({"video_path":out,"expected_revision":active.revision+1});
        assert!(rpc::execute_headless("qc.check", &stale, Some(&path)).is_err());
        assert_eq!(bytes, fs::read(&path).unwrap());
        let args = json!({"video_path":out,"expected_revision":active.revision});
        let qc = if burn {
            let live = super::server::start_local_server_ephemeral(std::sync::Arc::new(|_, _| {}))
                .unwrap();
            live.set_active_project(path.clone(), active.clone());
            let run = |params| super::server::dispatch_live_rpc(&live, "qc.check", params);
            assert!(run(&stale).is_err());
            let wrong =
                json!({"video_path":out,"expected_project_path":d.path().join("other.json")});
            assert_eq!(run(&wrong).unwrap_err().code, "ACTIVE_PROJECT_MISMATCH");
            assert_eq!(bytes, fs::read(&path).unwrap());
            let result = run(&args).unwrap();
            let current = live.snapshot().1.unwrap();
            assert_eq!(super::delivery::inspect(&current)["av_passed"], true);
            assert_eq!(
                current.last_delivery,
                load_project(&path).unwrap().last_delivery
            );
            live.shutdown_bridge();
            result
        } else {
            execute("qc.check", args.clone())
        };
        assert_eq!(qc["status"], "aligned", "{qc}");
        assert_eq!(qc["audit"]["frames"], if burn { 393 } else { 360 });
        if burn {
            assert_eq!(qc["audit"]["dialogue_spans"], 4);
            let cuts = qc["audit"]["shots"].as_array().unwrap();
            for frame in [195, 375] {
                assert!(cuts.iter().any(|s| s["start_frame"] == frame), "{cuts:?}");
            }
        }
        assert!(qc["audit"]["shots"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["start_frame"] == 180));
        assert_eq!(
            super::delivery::inspect(&load_project(&path).unwrap())["av_passed"],
            true
        );
        let reopened = load_project(&path).unwrap();
        let saved = super::delivery::saved_sync(&reopened, &path);
        assert_eq!(saved["report"], qc);
        let mut stale = reopened.clone();
        stale.revision += 1;
        assert_eq!(
            super::delivery::saved_sync(&stale, &path)["status"],
            "stale"
        );
        let v = execute("version.seal", json!({}));
        let digest = json!(reopened.last_delivery)["av_report_digest"]
            .as_str()
            .unwrap()
            .to_owned();
        let report_path = ws::root(&path)
            .join("sync-reports")
            .join(format!("{digest}.json"));
        fs::write(report_path, b"{}").unwrap();
        let missing = super::delivery::saved_sync(&reopened, &path);
        assert!(missing["report"].is_null());
        assert_eq!(missing["missing_report"], true);
        let check = execute("qc.joint", json!({"version_id":v["id"],"standalone":true}));
        let gaps = check["gaps"].as_array().unwrap();
        assert!(gaps.iter().any(|g| g["code"] == "missing_av_report"));
        assert!(gaps.iter().all(|g| g["code"] != "missing_loudness"));
        assert_eq!(
            gaps.iter()
                .filter(|g| g["code"] == "human_coverage")
                .count(),
            7
        );
        assert_eq!(check["layers"]["cross_episode"]["status"], "not_applicable");
        let sealed = super::review::version_dir(&path, v["id"].as_str().unwrap())
            .unwrap()
            .join("clock.mov");
        assert_eq!(super::delivery::fingerprint(&sealed).unwrap(), hash);
        let cache = rpc::project_work_dir(&path)
            .join("finish-clocks")
            .join(format!("{}.mov", receipt["artifact_id"].as_str().unwrap()));
        fs::rename(&cache, d.path().join(format!("旧参考-{burn}.mov"))).unwrap();
        assert_eq!(execute("sync.check", args.clone())["status"], "aligned");
        if burn {
            fs::write(sealed, b"invalid reference").unwrap();
            let file = fs::read(&path).unwrap();
            assert!(rpc::execute_headless("qc.check", &args, Some(&path)).is_err());
            assert_eq!(file, fs::read(&path).unwrap());
        }
    }
}

#[test]
fn gain_edit_keeps_stereo_samples_outside_the_transition() {
    let d = tempfile::tempdir().unwrap();
    let p = sample(d.path());
    let mut bed = audio(&p, "bed", "a3", 0, 4000);
    let tools = super::ffmpeg::resolve_ffmpeg_tools().unwrap();
    let render = |c: &AudioClip| {
        let filter = format!("aformat=sample_fmts=fltp:channel_layouts=stereo{},highpass=f=40,equalizer=f=2050:t=q:w=0.82:g=-2.15,volume=0.28,alimiter=limit=0.98:level=0:latency=1,volume=12dB,{}",
            super::render::build_audio_automation_filter(c,4.),super::render::build_post_loudnorm_tp_ceiling_filter());
        let out = super::ffmpeg::make_command(&tools.ffmpeg_bin)
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "anoisesrc=color=pink:sample_rate=48000:duration=4:amplitude=0.2:seed=127",
                "-af",
                &filter,
                "-ac",
                "2",
                "-ar",
                "48000",
                "-f",
                "s16le",
                "-",
            ])
            .output()
            .unwrap();
        assert!(out.status.success());
        assert_eq!(out.stdout.len(), 4 * 48000 * 4);
        out.stdout
    };
    let original = render(&bed);
    bed.gain_points = [(940, 1.), (1000, 0.70795), (2000, 0.70795), (2060, 1.)]
        .into_iter()
        .map(|(time_ms, level)| GainPoint { time_ms, level })
        .collect();
    let changed = render(&bed);
    let second = 48000 * 4;
    let max_delta = |range: std::ops::Range<usize>| {
        let samples = |bytes: &[u8]| i16::from_le_bytes([bytes[0], bytes[1]]);
        original[range.clone()]
            .chunks_exact(2)
            .zip(changed[range].chunks_exact(2))
            .map(|(a, b)| samples(a).abs_diff(samples(b)))
            .max()
            .unwrap()
    };
    assert_eq!(max_delta(0..second / 2), 0);
    assert!(max_delta(second..second * 2) > 100);
    // 递归均衡器经单精度计算后，尾段量化为 i16 允许相差一个最低有效位。
    assert!(max_delta(second * 3..original.len()) <= 1);
}

#[test]
fn joint_review_uses_only_the_changed_part_of_a_music_envelope() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("p.json");
    let mut p = sample(d.path());
    let bed = audio(&p, "bed", "a3", 200, 3600);
    p.audio_clips.push(bed);
    let mut points = Vec::new();
    for (i, start) in [500u64, 2500].into_iter().enumerate() {
        let note = call(
            &mut p,
            &path,
            "review.add",
            json!({"start_ms":0,"comment":"局部配乐调整"}),
        );
        let revision = p.revision;
        for (t, level) in [
            (start - 60, 1.),
            (start, 0.7),
            (start + 400, 0.7),
            (start + 460, 1.),
        ] {
            points.push(json!({"time_ms":t,"level":level}));
        }
        let prop = call(
            &mut p,
            &path,
            "draft.propose",
            json!({
                "source":"review","author":"human","summary":"调整增益","expected_revision":revision,
                "resolves_note_ids":[note["note"]["note_id"]],
                "ops":[{"op":"set_audio_envelope","clip_id":"bed","gain_points":points}]
            }),
        );
        call(
            &mut p,
            &path,
            "draft.apply",
            json!({
                "draft_id":prop["draft"]["draft_id"],"plan_digest":prop["plan_digest"],"expected_revision":revision
            }),
        );
        assert_eq!(
            super::review::gain_review_range(&p, &p.review_notes[i]),
            Some([start + 140, start + 660])
        );
    }
    assert_eq!(
        super::review::gain_review_range(&p, &p.review_notes[0]),
        Some([640, 1160])
    );
    p.review_notes[0].update_seq += 1;
    assert!(super::review::gain_review_range(&p, &p.review_notes[0]).is_none());
}

#[test]
fn joint_audit_preserves_loudness_limits_and_missing_listening_is_not_a_bad_track() {
    use super::{delivery, render::loudness_passed};
    assert!(loudness_passed(true, Some(-18.5), -16.));
    assert!(!loudness_passed(true, Some(-18.501), -16.));
    assert!(!loudness_passed(true, Some(-24.25), -16.));
    assert!(!loudness_passed(true, None, -16.));
    let d = tempfile::tempdir().unwrap();
    let mut p = sample(d.path());
    let out = d.path().join("mix.mp4");
    fs::write(&out, b"fixture").unwrap();
    let mut receipt =
        delivery::DeliveryReceipt::record(&p, "render.mp4", &out, true, None).unwrap();
    let mut report = json!({"passed":false,"stage_status":{"timeline_written_ok":true,"audio_rendered_ok":true,"audition_receipt_passed":false},
        "anomalies":[{"code":"AUDITION_RECEIPT_MISSING","severity":"error"}]});
    receipt.set_music(&report);
    p.last_delivery = Some(receipt.clone());
    assert!(delivery::inspect(&p)["music_passed"].is_null());
    assert_eq!(delivery::inspect(&p)["status"], "pending");
    report["anomalies"]
        .as_array_mut()
        .unwrap()
        .push(json!({"code":"COVERAGE_BELOW_TARGET","severity":"error"}));
    receipt.set_music(&report);
    p.last_delivery = Some(receipt);
    assert_eq!(delivery::inspect(&p)["music_passed"], false);
}
