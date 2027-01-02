//! T3 无权重夹具。除专用导出用例外只用临时文件及人工确认词表。
use super::{
    draft, editorial as ed,
    model::*,
    review_windows as rw, rpc,
    smart_polish::{Removal, SmartDecision, SmartPlan},
    workspace as ws,
};
use serde_json::{json, Value};
use std::{fs, path::Path};
fn project(dir: &Path) -> ProjectFile {
    let file = dir.join("source.mp4");
    fs::write(&file, b"fixture").unwrap();
    let mut p = init_project_from_media(
        None,
        MediaAsset {
            media_id: "m".into(),
            path: file.display().to_string(),
            duration_ms: 4000,
            width: 1280,
            height: 720,
            fps: 25.,
            has_audio: true,
            size_bytes: 7,
            sha256_prefix: ws::hash(b"fixture"),
            source_clock: None,
            preview: None,
        },
    );
    let seed = p.tracks[0].clips[0].clone();
    p.tracks[0].clips = [("A", 0, 2000), ("B", 2000, 2000), ("C", 4000, 4000)]
        .into_iter()
        .map(|(name, start, len)| {
            let mut v = seed.clone();
            v.clip_id = name.into();
            v.start_ms = start;
            v.duration_ms = len;
            v.muted = true;
            v
        })
        .collect();
    p
}
fn call(p: &mut ProjectFile, path: &Path, method: &str, a: Value) -> Value {
    rpc::execute_on_loaded_project(method, &a, p, path).unwrap()
}
fn voice(dir: &Path) -> ProjectFile {
    voiced_project(
        dir,
        project(dir),
        &dir.join("source.mp4"),
        &dir.join("source.mp4"),
    )
}
fn voiced_project(dir: &Path, mut p: ProjectFile, dub: &Path, effect: &Path) -> ProjectFile {
    let path = dir.join("p.json");
    p.subtitles.push(
        serde_json::from_value(
            json!({"cue_id":"sub","text":"继续","start_ms":5500,"end_ms":5800,"role":"dialogue"}),
        )
        .unwrap(),
    );
    p.overlays.push(serde_json::from_value(json!({"overlay_id":"ov","text":"继续","slot_type":"callout_badge","start_ms":0,"end_ms":200,"anchor":"upper_left","style_preset":"","fg_color":"#ffffff","bg_color":"#000000"})).unwrap());
    for (id, track, start, dur) in [("line", "a2", 4000, 4000), ("fx", "a6", 0, 200)] {
        p.audio_clips.push(serde_json::from_value(json!({"clip_id":id,"track_id":track,"path":if track=="a2"{dub}else{effect},"label":"样本","start_ms":start,"duration_ms":dur,"source_duration_ms":4000,"gain_points":[{"time_ms":30,"level":0.5}]})).unwrap());
    }
    let src = call(&mut p, &path, "words.source", json!({"media_id":"a2_line"}));
    call(
        &mut p,
        &path,
        "transcript.record",
        json!({"media_id":"a2_line","source_version":src["source_version"],"confirm":true,"words":[
 {"word_id":"e","text":"继续","start_ms":1500,"end_ms":1800},{"word_id":"f","text":"说","start_ms":2600,"end_ms":2800}]}),
    );
    let w = call(&mut p, &path, "words.list", json!({}))["projected"][0]["source"].clone();
    for (kind, id, offset) in [("overlay", "ov", -120), ("audio", "fx", 0)] {
        call(
            &mut p,
            &path,
            "anchor.set",
            json!({"target_type":kind,"target_id":id,"anchor":{"clip_instance_id":"line","start_word":w,"offset_ms":offset}}),
        );
    }
    p
}
fn decision(id: &str, s: u64, e: u64) -> SmartDecision {
    SmartDecision {
        clip_id: id.into(),
        start_ms: s,
        end_ms: e,
        duration_ms: e - s,
        ..Default::default()
    }
}
fn plan() -> SmartPlan {
    let mut c = decision("C", 4000, 8000);
    c.duration_ms = 3200;
    c.points = vec![(0, 1.25), (4000, 1.25)];
    SmartPlan {
        before_ms: 8000,
        duration_ms: 5200,
        trim_aggressiveness: "aggressive".into(),
        decisions: vec![decision("A", 0, 2000), c],
        removals: vec![Removal {
            start_ms: 2000,
            end_ms: 4000,
            reason: "已核实的无声废段".into(),
        }],
        ..Default::default()
    }
}
fn propose(p: &mut ProjectFile, plan: SmartPlan) -> String {
    draft::propose_draft(
        p,
        p.revision,
        "smart_polish",
        "human",
        "T3",
        vec![EditOp::SmartPolish { plan }],
    )
    .unwrap()
    .draft_id
}
fn apply(p: &mut ProjectFile, mut args: Value, mode: &str) {
    let preview = ed::apply_plan(p, &args, mode, false).unwrap();
    args["plan"] = preview["plan"].clone();
    args["confirm"] = json!(true);
    ed::apply_plan(p, &args, mode, false).unwrap();
}
#[test]
fn t3_1_actual_path_undo_and_locks() {
    let dir = tempfile::tempdir().unwrap();
    let mut p = voice(dir.path());
    let id = propose(&mut p, plan());
    let mut locked = p.clone();
    locked
        .audio_tracks
        .push(serde_json::from_value(json!({"track_id":"a6","locked":true})).unwrap());
    let old = json!(locked);
    assert_eq!(
        draft::apply_draft(&mut locked, &id, None).unwrap_err().code,
        "LOCKED_TARGET"
    );
    assert_eq!(old, json!(locked));
    draft::apply_draft(&mut p, &id, None).unwrap();
    let c = &p.tracks[0].clips[1];
    assert_eq!((c.start_ms, c.end_ms()), (2000, 5200));
    let cid = c.clip_id.clone();
    let w = &super::words::spoken(&p)[0];
    assert_eq!((w.start_ms, w.end_ms), (3200, 3440));
    assert_eq!(p.overlays[0].start_ms, 3080);
    let a = &p.audio_clips[1];
    assert_eq!(a.start_ms * 48, 153600);
    assert_eq!(a.gain_points[0].time_ms, 30);
    let mut reaction = p.clone();
    let args = json!({"at_ms":3280,"clip_id":cid,"audio_id":"line","media_id":"m"});
    let mut mixed = p.clone();
    mixed.tracks[0].clips[1].muted = false;
    assert!(ed::apply_plan(&mut mixed, &args, "reaction", false).is_err());
    apply(&mut reaction, args, "reaction");
    let count = |p: &ProjectFile| {
        super::shot_qc::audit_subtitle_cut_boundaries(p)
            .iter()
            .filter(|i| i.kind == "word_boundary_cut")
            .count()
    };
    assert_eq!(count(&reaction), 0);
    reaction.audio_clips[0].duration_ms = 1280;
    assert_eq!(count(&reaction), 1);
    assert!(super::words::cuts(&reaction).contains(&3280));
    draft::undo_last(&mut p).unwrap();
    assert_eq!(
        (
            p.tracks[0].clips.len(),
            p.overlays[0].start_ms,
            p.audio_clips[1].start_ms
        ),
        (3, 5380, 5500)
    );
    assert!(p.audio_clips[1].word_anchor.is_some());
}
#[test]
fn non_linear_equal_duration_maps_all_words() {
    let dir = tempfile::tempdir().unwrap();
    let mut p = voice(dir.path());
    let mut derived = p.source_media[0].clone();
    derived.media_id = "speed".into();
    p.source_media.push(derived);
    let mut c = decision("C", 4000, 8000);
    c.points = vec![(0, 2.), (4000, 2. / 3.)];
    c.rendered_media_id = Some("speed".into());
    let points = c.points.clone();
    let plan = SmartPlan {
        before_ms: 8000,
        duration_ms: 8000,
        decisions: vec![decision("A", 0, 2000), decision("B", 2000, 4000), c],
        ..Default::default()
    };
    super::speed_apply::apply(&mut p, &plan).unwrap();
    let map = super::time_map::TimeMap {
        start: 4000,
        end: 8000,
        output: 4000,
        duration: 4000,
        points: &points,
    };
    let words = super::words::spoken(&p);
    assert_eq!(words.len(), 2);
    for (w, (s, e)) in words.iter().zip([(5500, 5800), (6600, 6800)]) {
        assert_eq!((w.start_ms, w.end_ms), (map.at(s), map.at(e)));
        assert_ne!(w.start_ms, s);
    }
    assert_eq!(p.overlays[0].start_ms + 120, map.at(5500));
    assert!(super::words::cuts(&p).is_empty());
}
#[test]
fn partial_rebuild_is_single_operation() {
    let dir = tempfile::tempdir().unwrap();
    let mut p = project(dir.path());
    let id = propose(&mut p, plan());
    let path = dir.path().join("p.json");
    let mut args = json!({"draft_id":id,"ids":["C"]});
    let preview = call(&mut p, &path, "polish.select", args.clone());
    assert_eq!(preview["duration_ms"], 7200);
    args["plan"] = preview["plan"].clone();
    args["confirm"] = json!(true);
    let result = call(&mut p, &path, "polish.select", args);
    assert_eq!(result["draft"]["ops"].as_array().unwrap().len(), 1);
    assert_eq!(p.tracks[0].clips[1].duration_ms, 2000);
    assert_eq!(p.tracks[0].clips[2].start_ms, 4000);
}
#[test]
fn windows_have_one_owner_and_no_retry_after_unknown() {
    let dir = tempfile::tempdir().unwrap();
    let mut p = project(dir.path());
    p.subtitles.push(
        serde_json::from_value(
            json!({"cue_id":"sub","text":"别走","start_ms":15500,"end_ms":16500,"role":"dialogue"}),
        )
        .unwrap(),
    );
    let windows: Vec<_> = (0..17).map(|i| (1000 * i, 1000 * (i + 1))).collect();
    assert_eq!(
        rw::partition(&p, &windows, 16).unwrap(),
        [(0, 16), (16, 17)]
    );
    assert_eq!(
        rw::partition(&p, &windows, 10).unwrap(),
        [(0, 10), (10, 17)]
    );
    let prev = rw::neighbors(&p, &windows, 0, 16);
    let left = rw::neighbors(&p, &windows, 16, 17);
    assert_eq!(left[0]["dialogue"], prev[0]["dialogue"]);
    assert_ne!(left[0]["instance_id"], prev[0]["instance_id"]);
    let body = json!({"creative_context":{"review_contract":{"window_id":"w","neighbors":left}},"shots":[{"instance_id":"x","index":0,"start_ms":0,"end_ms":2000}],"frames_b64":["a"],"frame_shots":[{"shot_index":0,"instance_id":"x","at_ms":500}]});
    let mut reply = json!({"window_id":"w","protocol_version":2,"shots":[{"instance_id":"x","index":0,"confidence":98,"observed":true,"purpose":"reaction","risks":["breath"]}]});
    assert_eq!(rw::accept(&body, &reply).unwrap()[0]["preserve"], true);
    let mut mismatch = body.clone();
    mismatch["frame_shots"][0]["instance_id"] = json!("other");
    assert!(rw::accept(&mismatch, &reply).is_err());
    let mut overflow = p.clone();
    overflow.subtitles = vec![p.subtitles[0].clone(); 513];
    let spans = rw::partition(&overflow, &windows, 16).unwrap();
    assert_eq!(spans, [(0, 15), (15, 16), (16, 17)]);
    assert!(!rw::fits(&overflow, 15000, 16000));
    reply["shots"].as_array_mut().unwrap().push(prev[0].clone());
    assert!(rw::accept(&body, &reply).is_err());
    assert!(rw::validate_scope(&body, "text").is_err());
    assert!(rw::validate_scope(&json!({"shots":[{"path":"private"}]}), "frames").is_err());
    let key = ws::digest(&body).unwrap();
    assert!(rw::send_once(dir.path(), &key, &body, |_| Err(ws::conflict())).is_err());
    assert_eq!(
        rw::send_once(dir.path(), &key, &body, |_| panic!("禁止重发"))
            .unwrap_err()
            .code,
        "REVIEW_RESULT_UNKNOWN"
    );
}

#[test]
fn magnet_group_beds_locks_and_boundaries() {
    let dir = tempfile::tempdir().unwrap();
    for enabled in [true, false] {
        let mut p = project(dir.path());
        assert_eq!(p.main_track_magnet, Some(true));
        for (id, track, start, dur) in [
            ("bed", "a3", 0, 8000),
            ("ambient", "a4", 500, 3500),
            ("point", "a5", 4000, 300),
        ] {
            p.audio_clips.push(serde_json::from_value(json!({"clip_id":id,"track_id":track,"path":dir.path().join("source.mp4"),"label":"声效","start_ms":start,"duration_ms":dur,"source_duration_ms":8000})).unwrap());
        }
        apply(
            &mut p,
            json!({"action":"magnet","enabled":enabled}),
            "timeline",
        );
        for op in ["drag", "reorder", "paste"] {
            let mut q = p.clone();
            apply(
                &mut q,
                json!({"action":op,"clip_ids":["B","A"],"at_ms":8000,"target_index":1}),
                "timeline",
            );
            assert_eq!(q.audio_clips[0].start_ms, 0);
            assert_eq!(q.audio_clips[1].start_ms, 500);
            assert_eq!(q.tracks[0].clips.len(), if op == "paste" { 5 } else { 3 });
            if op != "paste" {
                assert_eq!(q.tracks[0].clips[1].clip_id, "A");
                assert_eq!(q.tracks[0].clips[2].clip_id, "B");
                assert_eq!(q.audio_clips[2].start_ms, if enabled { 0 } else { 4000 });
            }
            draft::undo_last(&mut q).unwrap();
            assert_eq!(json!(p.tracks), json!(q.tracks));
        }
        let mut q = p.clone();
        apply(&mut q, json!({"action":"remove","clip_id":"B"}), "timeline");
        assert_eq!(
            q.tracks[0].clips[1].start_ms,
            if enabled { 2000 } else { 4000 }
        );
        apply(
            &mut q,
            json!({"action":"split","clip_id":"A","at_ms":1000}),
            "timeline",
        );
        apply(
            &mut q,
            json!({"action":"trim","clip_id":"A","duration_ms":600,"independent":true}),
            "timeline",
        );
        assert_eq!(q.tracks[0].clips[1].start_ms, 1000);
        p.tracks[0].clips[1].transition_duration_ms = Some(1900);
        p.tracks[0].clips[1].transition = Some("fade".into());
        assert!(ed::apply_plan(
            &mut p,
            &json!({"action":"magnet","enabled":enabled}),
            "timeline",
            false
        )
        .is_err());
    }
    let mut p = project(dir.path());
    apply(
        &mut p,
        json!({"action":"insert","media_id":"m","at_ms":2000,"duration_ms":500}),
        "timeline",
    );
    assert_eq!(p.tracks[0].clips[2].start_ms, 2500);
    draft::undo_last(&mut p).unwrap();
    apply(
        &mut p,
        json!({"action":"protect","event":{"id":"critical","clip_id":"B","start_ms":2100,"end_ms":2300,"reason":"情绪停顿","kind":"pause"}}),
        "timeline",
    );
    assert!(super::speed_apply::apply(&mut p, &plan()).is_err());
    assert!(ed::apply_plan(
        &mut p,
        &json!({"action":"remove","clip_id":"B"}),
        "timeline",
        false
    )
    .is_err());
}
#[test]
fn selected_scope_replacement_rejection_and_reshoot() {
    let dir = tempfile::tempdir().unwrap();
    let mut p = project(dir.path());
    p.cloud_binding=Some(serde_json::from_value(json!({"base_url":"https://example.invalid","project_id":1,"project_title":"例","episode_ids":[1],"episode_numbers":[1],"clip_scope":"prefer_selected","pulled_at":"now","delivery_fingerprint":"fp"})).unwrap());
    p.tracks[0].clips[0].cloud_ref=Some(serde_json::from_value(json!({"episode_id":1,"episode_number":1,"draft_id":"shot","take_id":"manual","scene_position":1,"position":1})).unwrap());
    let mut candidates = vec![];
    for name in ["bad", "better", "unknown", "manual"] {
        let mut m = p.source_media[0].clone();
        if name != "manual" {
            m.media_id = name.into();
            m.sha256_prefix = ws::hash(name.as_bytes());
            m.size_bytes = name.len() as u64;
            m.path = dir.path().join(name).display().to_string();
            fs::write(&m.path, name).unwrap();
            p.source_media.push(m.clone());
        }
        candidates.push(json!({"take":name,"sha256":m.sha256_prefix,"readable":true}));
    }
    p.workspace.episodes.insert("1".into(),json!({"delivery_fingerprint":"fp","items":[{"draft":"shot","take":"manual","selected":true,"candidates":candidates}]}));
    // 手工关联已有本地候选，不改主轨；仅实际内容与候选板摘要相同时允许关联。
    let sub = tempfile::tempdir().unwrap();
    let movie = super::phase_one::init(sub.path()).source_media.remove(0);
    let mut linking = p.clone();
    linking.workspace.episodes.get_mut("1").unwrap()["items"][0]["candidates"]
        .as_array_mut()
        .unwrap()
        .push(json!({"take":"attach","sha256":movie.sha256_prefix,"readable":true}));
    let mut attachment =
        json!({"clip_id":"A","fingerprint":"fp","take":"attach","path":movie.path});
    apply(&mut linking, attachment.clone(), "attach");
    assert_eq!(linking.source_media.len(), p.source_media.len() + 1);
    assert_eq!(json!(p.tracks), json!(linking.tracks));
    draft::undo_last(&mut linking).unwrap();
    assert_eq!(linking.source_media.len(), p.source_media.len());
    attachment["path"] = json!(dir.path().join("source.mp4"));
    assert!(ed::apply_plan(&mut linking, &attachment, "attach", false).is_err());
    let row = |n| json!({"picture":n,"story":90,"speech":90,"continuity":95,"required_event_missing":false});
    let args = json!({"clip_id":"A","fingerprint":"fp","reason":"修正服装跳变","take":"better","evidence":{"bad":row(10),"better":row(99),"manual":row(80)}});
    let mut mismatch = p.clone();
    mismatch.workspace.episodes.get_mut("1").unwrap()["episode_id"] = json!(7);
    assert!(ed::candidates(&mismatch, &args).is_err());
    let mut duplicate = p.clone();
    let takes = duplicate.workspace.episodes.get_mut("1").unwrap()["items"][0]["candidates"]
        .as_array_mut()
        .unwrap();
    takes.push(takes[1].clone());
    assert!(ed::candidates(&duplicate, &args).is_err());
    let mut blocked = p.clone();
    blocked.workspace.episodes.get_mut("1").unwrap()["items"][0]["proof"] =
        json!({"reasons":["billing_pending"]});
    let blocked_rows = ed::candidates(&blocked, &args).unwrap();
    assert!(blocked_rows["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .all(|r| r["status"] == "out_of_scope"
            && r["media_id"].is_null()
            && r["sha256"].is_null()));
    let a = ed::candidates(&p, &args).unwrap();
    assert_eq!(a["candidates"][0]["take"], "better");
    assert_eq!(a["recommended"], "manual");
    assert_eq!(a["candidates"][3]["status"], "incomplete");
    p.cloud_binding.as_mut().unwrap().clip_scope = "selected".into();
    assert!(ed::apply_plan(&mut p, &args, "candidate", false).is_err());
    p.cloud_binding.as_mut().unwrap().clip_scope = "prefer_selected".into();
    p.tracks[0].clips[0].locked = true;
    assert!(ed::apply_plan(&mut p, &args, "candidate", false).is_err());
    p.tracks[0].clips[0].locked = false;
    let original = json!(p);
    ed::apply_plan(&mut p, &args, "candidate", false).unwrap();
    assert_eq!(original, json!(p));
    apply(&mut p, args, "candidate");
    assert_eq!(p.tracks[0].clips[0].media_id, "better");
    assert_eq!(p.workspace.episodes["1"]["items"][0]["take"], "manual");
    let no = ed::candidates(&p, &json!({"clip_id":"A"})).unwrap();
    assert!(no["reshoot"].is_string());
    assert_eq!(no["generation_requested"], false);
}
#[test]
fn sealed_joint_eight_layers_incomplete_fail_pass_and_expire() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("p.json");
    let out = dir.path().join("test.mp4");
    let mut p = super::phase_one::init(dir.path());
    p.overlays.truncate(1);
    save_project_atomic(&path, &p).unwrap();
    call(&mut p, &path, "render.mp4", json!({"output_path":out}));
    save_project_atomic(&path, &p).unwrap();
    let mut receipt = json!(p.last_delivery);
    for key in [
        "av_passed",
        "technical_passed",
        "music_passed",
        "audition_passed",
    ] {
        receipt[key] = json!(true)
    }
    p.last_delivery = Some(serde_json::from_value(receipt).unwrap());
    super::music_audit::record_fixture_mix(&p);
    let version = call(&mut p, &path, "version.seal", json!({}));
    let mut args = json!({"version_id":version["id"],"standalone":true,"checks":{}});
    let legacy = call(&mut p, &path, "qc.joint", args.clone());
    assert!(legacy["gaps"]
        .as_array()
        .unwrap()
        .iter()
        .any(|gap| gap["code"] == "missing_av_report"));
    // 只在隔离单测中构造同版音画证据，用于验证八层互锁。历史布尔值不能作为新签收依据。
    let mut sync = super::av_sync::classify(Default::default());
    sync.reference_kind = "project";
    sync.video_path = out.display().to_string();
    sync.status = super::av_sync::SyncStatus::Aligned;
    sync.audit = Some(super::shot_qc::Audit {
        fps: 25.,
        passed: true,
        frames: 50,
        reference_frames: 50,
        matched_frames: 50,
        shots: vec![super::shot_qc::Shot::new(1, 0, 50, 25.)],
        ..Default::default()
    });
    p.last_delivery
        .as_mut()
        .unwrap()
        .record_sync(&path, &sync)
        .unwrap();
    let report = call(&mut p, &path, "qc.joint", args.clone());
    assert_eq!(report["status"], "insufficient");
    let pass = json!({"range":[0,version["duration_ms"]],"coverage":"full","result":"passed","reviewer":"人工夹具","reason":"检查样本","reviewed_suspicions":true});
    for layer in super::joint_qc::LAYERS {
        args["checks"][layer] = pass.clone();
    }
    for layer in super::joint_qc::LAYERS {
        args["checks"][layer]["result"] = json!("failed");
        let report = call(&mut p, &path, "qc.joint", args.clone());
        assert_eq!(report["layers"][layer]["status"], "failed");
        args["checks"][layer] = pass.clone();
    }
    args["checks"]["edit"]["coverage"] = json!("sampled");
    assert_eq!(
        call(&mut p, &path, "qc.joint", args.clone())["status"],
        "insufficient"
    );
    args["checks"]["edit"] = pass;
    let report = call(&mut p, &path, "qc.joint", args.clone());
    assert_eq!(report["status"], "passed", "{:?}", report["gaps"]);
    assert_ne!(super::delivery::inspect_at(&p, &path)["status"], "passed");
    args["confirm"] = json!(true);
    args["plan"] = report["plan"].clone();
    let mut earlier = args.clone();
    earlier["checks"]["story"]["result"] = json!("failed");
    earlier["plan"] = call(&mut p, &path, "qc.joint", earlier.clone())["plan"].clone();
    call(&mut p, &path, "qc.record", earlier);
    assert!(rpc::execute_on_loaded_project("qc.accept", &args, &mut p, &path).is_err());
    assert_eq!(
        super::delivery::inspect_at(&p, &path)["joint_status"],
        "failed"
    );
    args["plan"] = call(&mut p, &path, "qc.joint", args.clone())["plan"].clone();
    call(&mut p, &path, "qc.accept", args);
    save_project_atomic(&path, &p).unwrap();
    p = load_project(&path).unwrap();
    assert_eq!(super::delivery::inspect_at(&p, &path)["status"], "passed");
    assert_eq!(
        rpc::build_project_summary(&p, &path, "test")["delivery_status"],
        "passed"
    );
    let hash = json!(p.last_delivery)["av_report_digest"]
        .as_str()
        .unwrap()
        .to_owned();
    let file = ws::root(&path)
        .join("sync-reports")
        .join(format!("{hash}.json"));
    fs::write(&file, b"{}").unwrap();
    let bad = super::delivery::inspect_at(&p, &path);
    assert_eq!(bad["joint_status"], "stale");
    assert!(bad["av_passed"].is_null());
    assert_ne!(bad["status"], "passed");
    let damaged = call(
        &mut p,
        &path,
        "qc.joint",
        json!({"version_id":version["id"],"standalone":true}),
    );
    assert!(damaged["gaps"]
        .as_array()
        .unwrap()
        .iter()
        .any(|g| g["code"] == "missing_av_report"));
    fs::write(&out, b"replaced").unwrap();
    assert_eq!(super::delivery::inspect_at(&p, &path)["status"], "stale");
}
#[test]
fn q11_total_effective_time_not_average_and_no_survivorship_bias() {
    let dir = tempfile::tempdir().unwrap();
    let mut p = project(dir.path());
    let pair = |id: &str, order: &str, a, b| json!({"episode_id":id,"order":order,"standard":"T3","baseline_passed":true,"current_passed":true,"baseline":{"edit_ms":a,"review_ms":0},"current":{"edit_ms":b,"review_ms":0}});
    let mut args =
        json!({"standard":"T3","pairs":[pair("one","AB",100,100),pair("two","BA",900,600)]});
    let mut evaluate = |args: Value| call(&mut p, &dir.path().join("p.json"), "qc.benchmark", args);
    assert_eq!(evaluate(args.clone())["status"], "passed");
    args["pairs"][1]["current"]["edit_ms"] = json!(601);
    assert_eq!(evaluate(args.clone())["status"], "failed");
    args["pairs"][1]["current_passed"] = json!(false);
    args["pairs"][1]["reason"] = json!("重剪");
    assert!(evaluate(args)["reduction"].is_null());
    let zero = json!({"standard":"T3","pairs":[pair("a","AB",0,1),pair("b","BA",0,2)]});
    assert!(evaluate(zero)["reduction"].is_null());
}

#[test]
fn script_differences_preserve_actual_repetitions_pauses_and_missing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("p.json");
    let mut p = voice(dir.path());
    let src = call(&mut p, &path, "words.source", json!({"media_id":"a2_line"}));
    call(
        &mut p,
        &path,
        "transcript.record",
        json!({"media_id":"a2_line","source_version":src["source_version"],"confirm":true,
 "words":[{"word_id":"a","text":"嗯","start_ms":1400,"end_ms":1500},{"word_id":"b","text":"嗯","start_ms":1900,"end_ms":2100},{"word_id":"c","text":"来","start_ms":2300,"end_ms":2550}]}),
    );
    apply(
        &mut p,
        json!({"action":"protect","event":{"id":"beat","clip_id":"C","start_ms":5400,"end_ms":6100,"reason":"有意复说","kind":"repeat"}}),
        "timeline",
    );
    let before = json!(p);
    let result = call(
        &mut p,
        &path,
        "dialogue.compare",
        json!({"lines":[{"id":"l1","text":"嗯来吧","start_ms":5000,"end_ms":6700},{"id":"l2","text":"停下","start_ms":2000,"end_ms":3000}]}),
    );
    assert_eq!(result["lines"][0]["heard"], "嗯嗯来");
    assert_eq!(result["lines"][0]["repeat_ranges"][0], json!([5400, 6100]));
    assert_eq!(result["lines"][0]["mandatory"][0]["reason"], "有意复说");
    assert_eq!(result["lines"][1]["status"], "unverified");
    assert_eq!(result["lines"][1]["out_of_order"], true);
    assert_eq!(before, json!(p));
}
#[test]
fn clip_package_rechecks_manifest_independently_of_movie() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("p.json");
    let out = dir.path().join("shots.zip");
    let mut p = super::phase_one::init(dir.path());
    save_project_atomic(&path, &p).unwrap();
    call(
        &mut p,
        &path,
        "export.clips_zip",
        json!({"output_path":out}),
    );
    save_project_atomic(&path, &p).unwrap();
    let mut a = json!({"kind":"clips_zip","reviewer":"样本","reason":"逐个分镜复核"});
    let r = call(&mut p, &path, "qc.handoff", a.clone());
    assert_eq!(r["status"], "pending");
    a["confirm"] = json!(true);
    a["plan"] = r["plan"].clone();
    call(&mut p, &path, "qc.handoff", a);
    assert_eq!(
        super::joint_qc::packages(&p)["clips_zip"]["status"],
        "passed"
    );
    assert!(super::delivery::inspect_at(&p, &path).is_null());
    fs::write(out, b"other").unwrap();
    assert_eq!(
        super::joint_qc::packages(&p)["clips_zip"]["status"],
        "stale"
    );
}

#[test]
fn denied_review_never_creates_transport_receipts() {
    let d = tempfile::tempdir().unwrap();
    let p = project(d.path());
    let path = d.path().join("p.json");
    save_project_atomic(&path, &p).unwrap();
    let server =
        super::server::start_local_server_ephemeral(std::sync::Arc::new(|_, _| {})).unwrap();
    server.set_active_project(path.clone(), p.clone());
    server.set_review_confirm(std::sync::Arc::new(|_| false));
    assert!(rw::authorize(&server, &path, &p, "frames", "breath", &[(0, 2000)]).is_err());
    assert!(!ws::root(&path).join("review-windows").exists());
    server.stop();
}
#[test]
fn independent_voice_and_binding_survive_copy() {
    let dir = tempfile::tempdir().unwrap();
    let mut p = voice(dir.path());
    apply(
        &mut p,
        json!({"action":"paste","clip_id":"C","target_index":3}),
        "timeline",
    );
    assert_eq!(p.overlays.len(), 2);
    let dubs: Vec<_> = p
        .audio_clips
        .iter()
        .filter(|c| c.track_id == "a2")
        .collect();
    assert_eq!(dubs.len(), 2);
    assert_eq!(
        p.overlays[1].word_anchor.as_ref().unwrap().clip_instance_id,
        dubs[1].clip_id
    );
    assert_eq!(p.overlays[1].start_ms, 9380);
    let effects: Vec<_> = p
        .audio_clips
        .iter()
        .filter(|c| c.track_id == "a6")
        .collect();
    assert_eq!(effects[1].start_ms, 9500);
    assert_eq!(effects[0].start_ms, 5500);
    assert!(p.workspace.guidance.warnings.is_empty());
    draft::undo_last(&mut p).unwrap();
    apply(
        &mut p,
        json!({"action":"pair","target_type":"audio","target_id":"line","clip_id":"independent"}),
        "timeline",
    );
    apply(&mut p, json!({"action":"remove","clip_id":"B"}), "timeline");
    assert_eq!(p.audio_clips[0].start_ms, 4000);
    assert_eq!(p.audio_clips[1].start_ms, 5500);
}

#[test]
fn review_clock_ignores_notes_and_music_but_rejects_byte_or_picture_changes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("p.json");
    let mut p = project(dir.path());
    p.workspace.edits.reviewed = Some(ed::picture_key(&p).unwrap());
    assert!(ed::reviewed(&p));
    call(
        &mut p,
        &path,
        "review.add",
        json!({"comment":"标注","start_ms":10}),
    );
    p.audio_mix.bgm_volume = 0.1;
    p.revision += 1;
    assert!(ed::reviewed(&p));
    p.tracks[0].clips[0].flip_horizontal = true;
    assert!(!ed::reviewed(&p));
    p.tracks[0].clips[0].flip_horizontal = false;
    fs::write(dir.path().join("source.mp4"), b"another").unwrap();
    assert!(!ed::reviewed(&p));
}
#[test]
fn legacy_open_does_not_compact_or_apply_unconfirmed_preview() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("p.json");
    let mut p = project(dir.path());
    p.main_track_magnet = None;
    p.tracks[0].clips[2].start_ms = 4600;
    save_project_atomic(&path, &p).unwrap();
    let mut p = load_project(&path).unwrap();
    assert_eq!(p.main_track_magnet, None);
    let args = json!({"action":"magnet","enabled":true});
    let plan = call(&mut p, &path, "timeline.plan", args.clone());
    assert_eq!(plan["changes"]["video"][2]["after"], 4000);
    assert_eq!(p.tracks[0].clips[2].start_ms, 4600);
    p.revision += 1;
    assert!(rpc::execute_on_loaded_project(
        "timeline.plan",
        &json!({"action":"magnet","enabled":true,"confirm":true,"plan":plan["plan"]}),
        &mut p,
        &path
    )
    .is_err());
    assert_eq!(p.main_track_magnet, None);
}

#[test]
fn non_adjacent_required_events_cannot_change_order() {
    let d = tempfile::tempdir().unwrap();
    let mut p = project(d.path());
    for (id, t) in [("C", 4500), ("A", 100)] {
        apply(
            &mut p,
            json!({"action":"protect","event":{"id":id,"clip_id":id,"start_ms":t,"end_ms":t+500,"kind":"story","reason":"剧情因果"}}),
            "timeline",
        );
    }
    assert_eq!(p.workspace.edits.story_order, ["A", "C"]);
    let before = json!(p);
    assert!(ed::apply_plan(
        &mut p,
        &json!({"action":"reorder","clip_id":"C","target_index":0}),
        "timeline",
        false
    )
    .is_err());
    assert_eq!(before, json!(p));
    apply(&mut p, json!({"action":"remove","clip_id":"B"}), "timeline");
    assert!(ed::story_order_valid(&p));
    assert_eq!(p.workspace.edits.protected[0].start_ms, 2500);
}

// 直接读回成片。V1 不含音频，A2 是有明确起止边界的独立人工信号，不需要检测人声。
#[test]
fn audit_t3_render_readback() {
    use super::{ffmpeg, regression};
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    let mut p = project(dir);
    let tools = ffmpeg::resolve_ffmpeg_tools().unwrap();
    let video = dir.join("black.mp4");
    let voice = dir.join("line.wav");
    let fx = dir.join("fx.wav");
    for (file, input, codec) in [
        (&video, "color=c=black:s=256x144:d=4:r=25", "libx264"),
        (
            &voice,
            "aevalsrc=0.04*sin(2*PI*300*t)*between(t\\,1.5\\,1.8):s=48000:d=4",
            "pcm_s16le",
        ),
        (
            &fx,
            "aevalsrc=0.8*cos(2*PI*2400*t):s=48000:d=0.2",
            "pcm_s16le",
        ),
    ] {
        assert!(ffmpeg::make_command(&tools.ffmpeg_bin)
            .args(["-nostdin", "-v", "error", "-f", "lavfi", "-i", input, "-c", codec])
            .arg(file)
            .status()
            .unwrap()
            .success());
    }
    let mut m = ffmpeg::probe_media(&tools, &video).unwrap();
    m.media_id = "m".into();
    p.width = 256;
    p.height = 144;
    p.source_media[0] = m;
    let mut p = voiced_project(dir, p, &voice, &fx);
    p.packaging.subtitle_enabled = false;
    p.overlays[0].text = "TEST".into();
    p.overlays[0].slot_type = "character_intro".into();
    p.audio_clips[1].source_duration_ms = 200;
    let id = propose(&mut p, plan());
    draft::apply_draft(&mut p, &id, None).unwrap();
    let cid = p.tracks[0].clips[1].clip_id.clone();
    apply(
        &mut p,
        json!({"at_ms":3280,"clip_id":cid,"audio_id":"line","media_id":"m"}),
        "reaction",
    );
    let path = dir.join("p.json");
    let out = dir.join("test.mp4");
    save_project_atomic(&path, &p).unwrap();
    call(&mut p, &path, "render.mp4", json!({"output_path":out}));
    save_project_atomic(&path, &p).unwrap();
    let read = |args: &[&str]| {
        let mut cmd = ffmpeg::make_command(&tools.ffmpeg_bin);
        cmd.args(["-nostdin", "-v", "error", "-i"])
            .arg(&out)
            .args(args)
            .arg("pipe:1");
        regression::small_output(cmd).unwrap()
    };
    let y = read(&["-an", "-pix_fmt", "gray", "-f", "rawvideo"]);
    let frames = y.chunks_exact(256 * 144);
    assert_eq!(frames.len(), 130);
    let first = frames
        .into_iter()
        .position(|f| f.iter().any(|v| *v > 24))
        .expect("未检出花字");
    let pcm = read(&["-vn", "-ar", "48000", "-ac", "1", "-f", "f32le"]);
    let wave: Vec<_> = pcm
        .chunks_exact(4)
        .map(|v| f32::from_le_bytes(v.try_into().unwrap()))
        .collect();
    let peak = wave.iter().map(|v| v.abs()).fold(0f32, f32::max);
    let onset = wave
        .iter()
        .position(|v| v.abs() > peak * 0.45)
        .expect("未检出 A6");
    eprintln!("T3-1 实际输出，帧 {first}，A6 首个强信号采样 {onset}");
    assert!(first.abs_diff(77) <= 1);
    assert!(onset.abs_diff(153600) <= 1920);
    // 反应镜头切入时，窄带 A2 信号仍连续存在。
    for start_ms in [3240, 3280, 3320] {
        let x = &wave[start_ms * 48..(start_ms + 20) * 48];
        let energy = |frequency: f32| {
            x.iter()
                .enumerate()
                .map(|(i, a)| *a * (std::f32::consts::TAU * frequency * (i as f32) / 48000.).sin())
                .sum::<f32>()
                .abs()
        };
        let quadrature = x
            .iter()
            .enumerate()
            .map(|(i, a)| *a * (std::f32::consts::TAU * 300. * (i as f32) / 48000.).cos())
            .sum::<f32>()
            .abs();
        assert!(
            energy(300.).hypot(quadrature) > 0.003 * energy(2400.).max(1.),
            "切点附近 A2 缺失 {start_ms}"
        );
    }
}

#[test]
fn audit_split_retargets_explicit_pairs_without_duplicating_fades() {
    let d = tempfile::tempdir().unwrap();
    let mut p = project(d.path());
    p.tracks[0].clips[2].fade_in_ms = 160;
    p.tracks[0].clips[2].fade_out_ms = 120;
    p.markers.push(
        serde_json::from_value(
            json!({"marker_id":"hit","at_ms":6000,"label":"动作","color":"#222222"}),
        )
        .unwrap(),
    );
    apply(
        &mut p,
        json!({"action":"pair","target_type":"marker","target_id":"hit","clip_id":"C"}),
        "timeline",
    );
    apply(
        &mut p,
        json!({"action":"split","clip_id":"C","at_ms":6000}),
        "timeline",
    );
    let clips = &p.tracks[0].clips;
    let right = clips[3].clip_id.clone();
    assert_eq!(clips[2].fade_out_ms, 0);
    assert_eq!(clips[3].fade_in_ms, 0);
    assert_eq!(p.workspace.edits.links["marker:hit"], right);
    apply(
        &mut p,
        json!({"action":"reorder","clip_id":right,"target_index":0}),
        "timeline",
    );
    assert_eq!(p.markers[0].at_ms, 0);
    draft::undo_last(&mut p).unwrap();
    draft::undo_last(&mut p).unwrap();
    assert_eq!(p.workspace.edits.links["marker:hit"], "C");
    assert_eq!(p.tracks[0].clips[2].fade_out_ms, 120);
}
#[test]
fn audit_independent_voice_cue_timing_and_mixed_source() {
    let d = tempfile::tempdir().unwrap();
    let mut p = voice(d.path());
    p.audio_clips[0].subtitle_cue_id = Some("sub".into());
    apply(
        &mut p,
        json!({"action":"pair","clip_id":"independent","target_type":"audio","target_id":"line"}),
        "timeline",
    );
    let mut shrink = plan();
    shrink.removals.clear();
    shrink.decisions.insert(1, decision("B", 2000, 4000));
    shrink.duration_ms = 7200;
    super::speed_apply::apply(&mut p, &shrink).unwrap();
    assert_eq!(p.audio_clips[0].start_ms, 4000);
    assert_eq!(p.subtitles[0].start_ms, 5500);
    assert_eq!(p.overlays[0].start_ms, 5380);
    assert_eq!(p.audio_clips[1].start_ms, 5500);
    let mut p = voice(d.path());
    let a = json!({"clip_id":"C","audio_id":"line","at_ms":5600,"media_id":"m"});
    p.tracks[0].clips[2].muted = false;
    p.audio_mix.mute_original_audio = true;
    assert!(ed::apply_plan(&mut p, &a, "reaction", false).is_err());
    p.tracks[0].clips[2].muted = true;
    p.audio_mix.dub_volume = 0.;
    assert!(ed::apply_plan(&mut p, &a, "reaction", false).is_err());
    p.audio_mix.dub_volume = 1.;
    p.audio_clips[0].source_duration_ms = 1200;
    assert!(ed::apply_plan(&mut p, &a, "reaction", false).is_err());
    p.audio_clips[0].source_duration_ms = 4000;
    fs::write(d.path().join("source.mp4"), b"changed").unwrap();
    assert!(ed::apply_plan(&mut p, &a, "reaction", false).is_err());
}
#[test]
fn audit_partial_rechecks_automatic_subtitles_and_original_digest() {
    let d = tempfile::tempdir().unwrap();
    let mut p = project(d.path());
    let mut proposed = plan();
    proposed.auto_subtitles.push(serde_json::from_value(json!({"cue_id":"protected","start_ms":2300,"end_ms":2500,"text":"别走","role":"dialogue"})).unwrap());
    assert!(ed::subset(&p, &proposed, &["B".into()].into_iter().collect()).is_err());
    let id = propose(&mut p, plan());
    let EditOp::SmartPolish { plan } = &mut p.pending_drafts.last_mut().unwrap().ops[0] else {
        panic!()
    };
    plan.decisions[1].reason = "未确认改动".into();
    let before = json!(p);
    assert!(rpc::execute_on_loaded_project(
        "polish.select",
        &json!({"draft_id":id,"ids":["C"]}),
        &mut p,
        &d.path().join("p.json")
    )
    .is_err());
    assert_eq!(json!(p), before);
}

#[test]
fn audit_post_finish_sidecar_is_bound_to_current_artifact() {
    use super::{delivery, ffmpeg, post_finish};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("p.json");
    let mut p = super::phase_one::init(dir.path());
    p.overlays.clear();
    assert!(!p.source_media[0].has_audio && p.audio_clips.is_empty());
    let file = dir.path().join("finish.mp4");
    let cfg = post_finish::PostFinishConfig {
        interpolate_mode: "fps".into(),
        denoise_strength: 0.,
        sharpen_amount: 0.,
        ..Default::default()
    };
    let tools = ffmpeg::resolve_ffmpeg_tools().unwrap();
    let verified = post_finish::run_post_finish(&tools, &p, &file, dir.path(), &cfg).unwrap();
    let mut receipt = delivery::DeliveryReceipt::record(
        &p,
        "render.post_finish",
        &file,
        verified.passed,
        verified.music_audit.as_ref(),
    )
    .unwrap();
    let side = Path::new(verified.verified_json_path.as_ref().unwrap());
    receipt.bind_finish(&cfg, &verified, Some(side)).unwrap();
    p.last_delivery = Some(receipt);
    save_project_atomic(&path, &p).unwrap();
    let p = load_project(&path).unwrap();
    let view = delivery::inspect_at(&p, &path);
    assert_eq!(view["post_finish"]["actual_fps"], 30.0);
    assert_eq!(view["post_finish"]["mode"], "fps");
    assert_eq!(view["post_finish"]["degraded"], false);
    fs::write(side, b"{}").unwrap();
    assert_eq!(delivery::inspect_at(&p, &path)["status"], "stale");
    assert!(delivery::for_file(&p, &file).is_none());
}

#[test]
fn audit_same_length_replaced_dub_invalidates_review_without_mutation() {
    let dir = tempfile::tempdir().unwrap();
    let mut p = voice(dir.path());
    let new = dir.path().join("dub.wav");
    fs::write(&new, b"voice-a").unwrap();
    p.audio_clips[0].path = new.display().to_string();
    let mut cut = plan();
    cut.reviewed_sources = Some(super::smart_polish::review_sources(&p).unwrap());
    let id = propose(&mut p, cut);
    let before = json!(p);
    fs::write(&new, b"voice-b").unwrap();
    assert!(draft::apply_draft(&mut p, &id, None).is_err());
    assert!(rpc::execute_on_loaded_project(
        "polish.select",
        &json!({"draft_id":id,"ids":["C"]}),
        &mut p,
        &dir.path().join("p.json")
    )
    .is_err());
    assert_eq!(json!(p), before);
}
#[test]
fn audit_reorder_without_magnet_keeps_gaps_and_rejects_locked_pair() {
    let d = tempfile::tempdir().unwrap();
    let mut p = project(d.path());
    p.main_track_magnet = Some(false);
    p.tracks[0].clips[2].start_ms = 4400;
    call(
        &mut p,
        &d.path().join("p.json"),
        "clip.reorder",
        json!({"clip_id":"C","target_index":0}),
    );
    let rows = &p.tracks[0].clips;
    assert_eq!(rows[0].clip_id, "C");
    assert_eq!(
        (rows[0].start_ms, rows[1].start_ms, rows[2].start_ms),
        (0, 4000, 6400)
    );
    let mut p = voice(d.path());
    p.audio_clips[1].word_anchor = None;
    p.workspace
        .edits
        .links
        .insert("audio:fx".into(), "C".into());
    p.audio_clips[1].locked = true;
    let before = json!(p);
    assert_eq!(
        super::speed_apply::apply(&mut p, &plan()).unwrap_err().code,
        "LOCKED_TARGET"
    );
    assert_eq!(json!(p), before);
}
#[test]
fn audit_unanchored_human_speech_blocks_aggressive_removal() {
    let d = tempfile::tempdir().unwrap();
    let mut p = project(d.path());
    p.findings.push(AuditFinding {
        finding_id: "tail".into(),
        kind: FindingKind::BlackFrame,
        start_ms: 3800,
        end_ms: 4100,
        in_speech: true,
        safe_to_trim: false,
        confidence: 1.,
        message: "尾音".into(),
        suggested_action: "keep".into(),
    });
    let before = json!(p);
    assert!(super::speed_apply::apply(&mut p, &plan()).is_err());
    assert_eq!(before, json!(p));
}

#[test]
fn audit_compact_summary_and_noop_magnet_do_not_drop_protection() {
    let d = tempfile::tempdir().unwrap();
    let mut p = project(d.path());
    p.findings.push(AuditFinding {
        finding_id: "dlg".into(),
        kind: FindingKind::BlackFrame,
        start_ms: 4300,
        end_ms: 4800,
        in_speech: true,
        safe_to_trim: false,
        confidence: 1.,
        message: "人声".into(),
        suggested_action: "keep".into(),
    });
    apply(
        &mut p,
        json!({"action":"magnet","enabled":false}),
        "timeline",
    );
    assert!(p.findings[0].in_speech);
    p.workspace.edits.gaps = vec![json!({"reason":"missing_evidence"}); 200];
    p.workspace.episodes.insert(
        "1".into(),
        json!({"items":vec![json!({"draft":"a","take":"sample"});150]}),
    );
    let summary = rpc::build_project_summary(&p, &d.path().join("p.json"), "test");
    assert!(serde_json::to_vec(&summary).unwrap().len() <= 2048);
    assert_eq!(summary["counts"]["review_gaps"], 200);
    assert_eq!(summary["delivery_status"], "pending");
}
