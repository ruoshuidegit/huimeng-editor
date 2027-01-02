//! 仅使用合成音视频、空白工程与模拟选片证明。
use super::{ffmpeg, model::*, review, rpc, sync_preview as sync, workspace as ws};
use serde_json::{json, Value};
use std::{fs, path::Path};
fn movie(file: &Path, filter: &str, af: &str, seconds: usize) {
    let tools = ffmpeg::resolve_ffmpeg_tools().unwrap();
    let mut cmd = ffmpeg::make_command(&tools.ffmpeg_bin);
    cmd.args([
        "-nostdin",
        "-loglevel",
        "error",
        "-f",
        "lavfi",
        "-i",
        &format!("color=c=black:s=256x144:r=25:d={seconds}"),
    ]);
    if !af.is_empty() {
        cmd.args([
            "-f",
            "lavfi",
            "-i",
            &format!("sine=frequency=450:sample_rate=48000:duration={seconds}"),
            "-af",
            af,
            "-c:a",
            "pcm_s16le",
        ]);
    }
    cmd.args([
        "-vf",
        filter,
        "-c:v",
        "libx264",
        "-preset",
        "ultrafast",
        "-crf",
        "0",
        "-pix_fmt",
        "yuv420p",
    ]);
    assert!(cmd.arg(file).status().unwrap().success());
}
pub(super) fn init(dir: &Path) -> ProjectFile {
    let file = dir.join("source.mp4");
    movie(&file, "null", "", 2);
    let tools = ffmpeg::resolve_ffmpeg_tools().unwrap();
    let mut p = init_project_from_media(None, ffmpeg::probe_media(&tools, &file).unwrap());
    for id in ["first", "second"] {
        p.overlays.push(OverlayItem {
            word_anchor: None,
            overlay_id: id.into(),
            slot_type: "character_intro".into(),
            text: "Test".into(),
            start_ms: 0,
            end_ms: 1500,
            anchor: NineGridAnchor::UpperLeft,
            design: None,
            style_preset: "default".into(),
            fg_color: "#ffffff".into(),
            bg_color: "#212121".into(),
        });
    }
    p
}
fn call(p: &mut ProjectFile, path: &Path, method: &str, args: Value) -> Value {
    rpc::execute_on_loaded_project(method, &args, p, path).unwrap()
}
#[test]
fn coverage_identity_relink_and_upgrade() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("p.json");
    let mut p = init(d.path());
    save_project_atomic(&path, &p).unwrap();
    let m = p.source_media[0].clone();
    for (start, end, want) in [
        (0, 1000, json!([[0, 1000]])),
        (500, 1500, json!([[1000, 1500]])),
        (200, 900, json!([])),
        (1185, 1633, json!([[1500, 1633]])),
    ] {
        let report = call(
            &mut p,
            &path,
            "analysis.request",
            json!({"media_id":m.media_id,"start_ms":start,"end_ms":end}),
        );
        assert_eq!(report["computed"], want, "{report}");
    }
    let sample = call(
        &mut p,
        &path,
        "observation.record",
        json!({"media_id":m.media_id,"sha256":m.sha256_prefix,"capability":"text","at_ms":0,"text":"未看见字"}),
    );
    assert_eq!(sample["coverage"], "sampled");
    assert_eq!(sample["unknown"], true);
    let renamed = d.path().join("moved.mp4");
    fs::rename(&m.path, &renamed).unwrap();
    assert_eq!(
        call(&mut p, &path, "media.inventory", json!({}))["items"][0]["status"],
        "offline"
    );
    let plan = call(&mut p, &path, "media.relink", json!({"directory":d.path()}));
    call(
        &mut p,
        &path,
        "media.relink",
        json!({"directory":d.path(),"confirm":true,"plan":plan["plan"]}),
    );
    call(
        &mut p,
        &path,
        "review.add",
        json!({"comment":"保留此条","start_ms":0}),
    );
    save_project_atomic(&path, &p).unwrap();
    let mut raw = json!(p);
    raw["schema_version"] = json!("1.0");
    raw.as_object_mut().unwrap().remove("workspace");
    raw.as_object_mut().unwrap().remove("write_seq");
    let legacy = d.path().join("legacy.json");
    ws::write(&legacy, &raw).unwrap();
    let before = fs::read(&legacy).unwrap();
    let mut original = load_project(&legacy).unwrap();
    assert!(save_project_atomic(&legacy, &original).is_err());
    let dst = call(
        &mut original,
        &legacy,
        "project.upgrade",
        json!({"directory":d.path()}),
    );
    let copy = load_project(Path::new(dst["project_path"].as_str().unwrap())).unwrap();
    assert_eq!(copy.review_notes.len(), 1);
    assert_eq!(copy.undo_stack.len(), p.undo_stack.len());
    assert_eq!(fs::read(&legacy).unwrap(), before);
    let mut bytes = vec![1; 65537];
    fs::write(&renamed, &bytes).unwrap();
    let hash = ffmpeg::compute_sha256_prefix(&renamed).unwrap();
    bytes[65536] = 2;
    fs::write(&renamed, bytes).unwrap();
    assert_ne!(hash, ffmpeg::compute_sha256_prefix(&renamed).unwrap());
    assert!(rpc::execute_on_loaded_project(
        "media.query",
        &json!({"media_id":m.media_id}),
        &mut p,
        &path
    )
    .is_err());
    assert_ne!(rpc::project_work_dir(&path), rpc::project_work_dir(&legacy));
    assert_ne!(ws::root(&path), ws::root(&legacy));
}
#[test]
fn drafts_commit_replay_and_selective_revert() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("project.hmproj.json");
    let mut p = init(d.path());
    save_project_atomic(&path, &p).unwrap();
    let stale = p.clone();
    let request = json!({"expected_revision":p.revision,"author":"agent","idempotency_key":"req1","ops":[
        {"op":"move_overlay","overlay_id":"first","anchor":"upper_right"},{"op":"move_overlay","overlay_id":"second","anchor":"lower_left"}]});
    let a = call(&mut p, &path, "draft.propose", request.clone());
    let mut changed = request.clone();
    changed["ops"][0]["anchor"] = json!("lower_right");
    assert!(rpc::execute_on_loaded_project("draft.propose", &changed, &mut p, &path).is_err());
    changed["idempotency_key"] = json!("req2");
    let b = call(&mut p, &path, "draft.propose", changed);
    assert_ne!(a["draft"]["draft_id"], b["draft"]["draft_id"]);
    assert_eq!(call(&mut p, &path, "draft.propose", request), a);
    save_project_atomic(&path, &p).unwrap();
    assert!(save_project_atomic(&path, &stale).is_err());
    let apply = json!({"draft_id":a["draft"]["draft_id"],"expected_revision":p.revision,"plan_digest":a["plan_digest"],"turn_id":"turn1","idempotency_key":"do1"});
    let done = call(&mut p, &path, "draft.apply", apply.clone());
    save_project_atomic(&path, &p).unwrap();
    let mut p = load_project(&path).unwrap();
    assert_eq!(call(&mut p, &path, "draft.apply", apply), done);
    super::draft::apply_direct_op(
        &mut p,
        "人工改动",
        EditOp::MoveOverlay {
            overlay_id: "first".into(),
            anchor: NineGridAnchor::Center,
        },
    )
    .unwrap();
    call(
        &mut p,
        &path,
        "review.add",
        json!({"comment":"新批注","start_ms":10}),
    );
    let preview = call(&mut p, &path, "history.revert", json!({"id":"turn1"}));
    assert_eq!(preview["kept"].as_array().unwrap().len(), 1);
    call(
        &mut p,
        &path,
        "history.revert",
        json!({"id":"turn1","confirm":true,"plan":preview["plan"]}),
    );
    save_project_atomic(&path, &p).unwrap();
    let p = load_project(&path).unwrap();
    assert_eq!(p.overlays[0].anchor, NineGridAnchor::Center);
    assert_eq!(p.overlays[1].anchor, NineGridAnchor::UpperLeft);
    assert_eq!(p.review_notes.len(), 1);
}
#[test]
fn frame_and_pcm_regression() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("p.json");
    let mut p = init(d.path());
    let a = d.path().join("a.mkv");
    movie(&a, "null", "anull", 9);
    let region = "drawbox=x=4:y=4:w=32:h=24:color=white:t=fill:enable='gte(t,3)*lt(t,5)'";
    let expect = json!({"visual":[{"before_range":[3000,5000],"after_range":[3000,5000],"rects":[{"x":0,"y":0,"w":2200,"h":2400}],"must_change":true}],"audio":[]});
    let music = json!({"visual":[],"audio":[{"before_range":[3000,5000],"after_range":[3000,5000],"must_change":true}]});
    for (i, (vf, af, plan, status)) in [
        (region.to_string(), "anull", expect.clone(), "passed"),
        (
            format!("{region},drawbox=color=red:t=fill:enable='eq(n,200)'"),
            "anull",
            expect.clone(),
            "failed",
        ),
        ("null".into(), "anull", expect, "warning"),
        (
            "null".into(),
            "volume=0:enable='between(t,3.1,4.9)'",
            music.clone(),
            "passed",
        ),
        (
            "null".into(),
            "volume=0:enable='between(t,3.1,4.9)+between(t,8,8.1)'",
            music,
            "failed",
        ),
        (
            "select='not(between(n,50,99))',setpts=N/25/TB".into(),
            "anull",
            json!({"visual":[{"before_range":[2000,4000]}]}),
            "passed",
        ),
        (
            "drawbox=x=4:y=4:w=32:h=24:color=white:t=fill:enable='between(n,75,125)'".into(),
            "anull",
            json!({"visual":[{"before_range":[3000,5001],"after_range":[3000,5001],"must_change":true,
                "rects":[{"x":0,"y":0,"w":2200,"h":2400}]}]}),
            "failed",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let b = d.path().join(format!("v{i}.mkv"));
        movie(&b, &vf, if i == 5 { "" } else { af }, 9);
        let r = call(
            &mut p,
            &path,
            "qc.diff_regression",
            json!({"before":a,"after":b,"expect":plan}),
        );
        assert_eq!(
            r["status"], status,
            "case {i} {} {}",
            r["gaps"], r["issues"][0]
        );
        if i == 6 {
            assert_eq!(r["issues"][0]["kind"], "undeclared_visual_change");
            assert_eq!(r["issues"][0]["start_ms"], 5000);
        }
        assert!(r["frames_compared"].as_u64().unwrap() > 0);
    }
    assert_eq!(
        call(
            &mut p,
            &path,
            "qc.diff_regression",
            json!({"before":a,"after":a,"expect":{"visual":[]}})
        )["status"],
        "insufficient"
    );
}
#[test]
fn sealed_output_crops_and_grants() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("project.hmproj.json");
    let mut p = init(d.path());
    p.overlays.truncate(1);
    save_project_atomic(&path, &p).unwrap();
    let out = d.path().join("review.mp4");
    call(&mut p, &path, "render.mp4", json!({"output_path":out}));
    assert!(!out.exists());
    save_project_atomic(&path, &p).unwrap();
    let a = call(&mut p, &path, "version.seal", json!({}));
    let first_sha = super::delivery::fingerprint(&out).unwrap();
    let note = call(
        &mut p,
        &path,
        "review.add",
        json!({"target_type":"region","target_id":"first","start_ms":200,"comment":"移至右下角",
        "region":{"version_id":a["id"],"frame_ms":200,"rect":{"x":0,"y":0,"w":5000,"h":5000}}}),
    );
    let args = json!({"note_id":note["note"]["note_id"],"recipient":"审片助手"});
    let home = rpc::project_work_dir(&path)
        .join("review_crops")
        .join(a["id"].as_str().unwrap());
    let cached = fs::read_dir(&home).unwrap().next().unwrap().unwrap().path();
    let expected = fs::read(&cached).unwrap();
    fs::rename(&cached, d.path().join("archived.png")).unwrap();
    let rebuilt = review::crop(&path, &p, p.review_notes[0].region.as_ref().unwrap()).unwrap();
    assert_eq!(expected, rebuilt);
    fs::write(&cached, b"wrong").unwrap();
    assert_eq!(
        review::crop(&path, &p, p.review_notes[0].region.as_ref().unwrap()).unwrap(),
        expected
    );
    for op in ["grant", "revoke"] {
        review::local_attachment(&p, &path, &args, op).unwrap();
    }
    assert!(review::local_attachment(&p, &path, &args, "receive").is_err());
    review::local_attachment(&p, &path, &args, "grant").unwrap();
    let image = review::local_attachment(&p, &path, &args, "receive").unwrap();
    assert!(image["image"].as_str().unwrap().len() > 200);
    assert_eq!(
        review::local_attachment(&p, &path, &args, "grant_status").unwrap()["read"],
        true
    );
    assert!(review::local_attachment(&p, &path, &args, "receive").is_err());
    let mut r = p.review_notes[0].region.clone().unwrap();
    for (time, x, hit) in [(200, 4900, true), (200, 5000, false), (201, 0, false)] {
        let sample = json!({"expect":{"visual":[{"before_range":[time,400],"after_range":[time,400],
            "rects":[{"x":x,"y":0,"w":500,"h":500}]}]}});
        assert_eq!(super::regression::covers_region(&sample, &r), hit);
    }
    r.crop_id = "../outside".into();
    assert!(review::crop(&path, &p, &r).is_err());
    let v = p.workspace.versions[0].clone();
    // 先声明原卡片区域、目标和时间，禁止看完结果后放宽预期。
    let expect = json!({"visual":[{"before_range":[0,1520],"after_range":[0,1520],"must_change":true,
        "rects":[{"x":0,"y":0,"w":6000,"h":5200},{"x":4000,"y":4800,"w":6000,"h":5200}]}]});
    let revision = p.revision;
    let prop = call(
        &mut p,
        &path,
        "draft.propose",
        json!({"expected_revision":revision,
        "resolves_note_ids":[args["note_id"]],"ops":[{"op":"move_overlay","overlay_id":"first","anchor":"lower_right"}]}),
    );
    save_project_atomic(&path, &p).unwrap();
    call(
        &mut p,
        &path,
        "draft.apply",
        json!({"draft_id":prop["draft"]["draft_id"],
        "plan_digest":prop["plan_digest"],"expected_revision":revision,"turn_id":"review1"}),
    );
    assert_eq!(p.review_notes[0].status, "addressed");
    save_project_atomic(&path, &p).unwrap();
    let rerendered = call(&mut p, &path, "render.mp4", json!({"output_path":out}));
    save_project_atomic(&path, &p).unwrap();
    let actual = Path::new(rerendered["output_path"].as_str().unwrap());
    assert_eq!(actual.file_name().unwrap(), "review (2).mp4");
    assert_eq!(super::delivery::fingerprint(&out).unwrap(), first_sha);
    let receipt = p.last_delivery.as_ref().unwrap();
    assert_eq!(rerendered["output_path"], receipt.output_path);
    assert_eq!(receipt.sha256, super::delivery::fingerprint(actual).unwrap());
    assert_ne!(receipt.sha256,first_sha);
    assert_ne!(a["artifact_id"], receipt.artifact_id);
    assert!(json!(receipt)["av_passed"].is_null());
    let b = call(&mut p, &path, "version.seal", json!({}));
    save_project_atomic(&path, &p).unwrap();
    let mut p = load_project(&path).unwrap();
    let report = call(
        &mut p,
        &path,
        "qc.diff_regression",
        json!({"before":a["id"],"after":b["id"],"expect":expect}),
    );
    assert_eq!(
        report["status"], "passed",
        "{} {} {}",
        report["issues"][0], report["gaps"], report["warnings"]
    );
    // 总混及外部分轨必须逐窗覆盖。分轨不能用非零计数冒充整段完成。
    let left = d.path().join("left.mkv");
    let right = d.path().join("right.mkv");
    movie(&left, "null", "anull", 2);
    fs::copy(&left, &right).unwrap();
    let mut sound_report = super::regression::compare_files(&json!({
        "before":left, "after":right, "expect":{"visual":[], "audio":[],
        "tracks":[{"track_id":"a3", "before":left, "after":right, "changes":[]}]}
    })).unwrap();
    let mut audio_version = v.clone();
    audio_version.has_audio = Some(true);
    let validate = |r: &Value| super::regression::validate_coverage(r, &audio_version, &audio_version);
    validate(&sound_report).unwrap();
    sound_report["track_reports"][0]["report"]["samples_compared"] = json!(1);
    assert!(validate(&sound_report).is_err());
    let joint =
        json!({"version_id":b["id"],"comparison_id":report["comparison_id"],"standalone":true});
    let choices =
        super::joint_qc::comparison_choices(&p, &path, b["id"].as_str().unwrap()).unwrap();
    assert_eq!(choices["ids"], json!([report["comparison_id"]]));
    let comparison = ws::root(&path).join("comparisons").join(format!(
        "{}.json",
        report["comparison_id"].as_str().unwrap()
    ));
    let original: Value = ws::read(&comparison).unwrap();
    let mut damaged = original.clone();
    damaged["coverage"][0]["windows"] = json!(1);
    damaged["frames_compared"] = json!(1);
    assert!(super::regression::validate_coverage(&damaged, &v, &p.workspace.versions[1]).is_err());
    damaged = original.clone();
    damaged["comparison_id"] = json!("wrong");
    ws::write(&comparison, &damaged).unwrap();
    assert_eq!(
        super::joint_qc::comparison_choices(&p, &path, b["id"].as_str().unwrap()).unwrap()["ids"],
        json!([])
    );
    ws::write(&comparison, &original).unwrap();
    let sealed = super::render_store::sealed_clock(&p, &path, p.last_delivery.as_ref().unwrap())
        .unwrap()
        .unwrap();
    assert!(sealed.is_file());
    let archived = d.path().join("archived.mov");
    fs::rename(&sealed, &archived).unwrap();
    assert!(
        super::render_store::sealed_clock(&p, &path, p.last_delivery.as_ref().unwrap()).is_err()
    );
    assert!(super::joint_qc::comparison_choices(&p, &path, b["id"].as_str().unwrap()).is_err());
    fs::rename(archived, sealed).unwrap();
    // 同一份仅含画面的对照不能为有声版本提供完整的签收依据。
    let mut with_audio = p.clone();
    with_audio.workspace.versions.last_mut().unwrap().has_audio = Some(true);
    let incomplete =
        super::joint_qc::comparison_choices(&with_audio, &path, b["id"].as_str().unwrap()).unwrap();
    assert_eq!(incomplete["ids"], json!([]));
    let first = super::joint_qc::comparison_choices(&p, &path, a["id"].as_str().unwrap()).unwrap();
    assert_eq!(first["ids"], json!([]));
    let pending = call(&mut p, &path, "qc.joint", joint.clone());
    assert_eq!(pending["regression"]["status"], "passed");
    assert!(pending["gaps"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v["code"] == "issue_not_verified"));
    let mut verify = json!({"note_id":args["note_id"],"version_id":a["id"],"expected_note_seq":p.review_notes[0].update_seq,
        "comparison_id":report["comparison_id"],"result":"passed"});
    assert!(rpc::execute_on_loaded_project("review.verify", &verify, &mut p, &path).is_err());
    let mut no_proof = verify.clone();
    no_proof["version_id"] = b["id"].clone();
    no_proof.as_object_mut().unwrap().remove("comparison_id");
    assert!(rpc::execute_on_loaded_project("review.verify", &no_proof, &mut p, &path).is_err());
    verify["version_id"] = b["id"].clone();
    // 文本批注也不能在存在上一封存版时跳过完整对照。
    let mut ordinary=p.clone();
    ordinary.review_notes[0].region=None;
    ordinary.review_notes[0].target_type="subtitle".into();
    assert!(rpc::execute_on_loaded_project("review.verify",&no_proof,&mut ordinary,&path).is_err());
    assert!(ordinary.review_notes[0].verification.is_none());
    call(&mut ordinary,&path,"review.verify",verify.clone());
    assert_eq!(ordinary.review_notes[0].verification.as_deref(),Some(format!("{}:passed",b["id"].as_str().unwrap()).as_str()));
    let mut reexported = p.clone();
    reexported.last_delivery.as_mut().unwrap().artifact_id = "other-export".into();
    assert!(
        rpc::execute_on_loaded_project("review.verify", &verify, &mut reexported, &path).is_err()
    );
    assert!(reexported.review_notes[0].verification.is_none());
    call(&mut p, &path, "review.verify", verify);
    save_project_atomic(&path, &p).unwrap();
    let mut p = load_project(&path).unwrap();
    let mut stale = p.clone();
    let key = format!("review:{}", stale.review_notes[0].note_id);
    stale.workspace.acceptance.get_mut(&key).unwrap()["update_seq"] = json!(0);
    let rejected = call(&mut stale, &path, "qc.joint", joint.clone());
    assert!(rejected["gaps"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v["code"] == "issue_not_verified"));
    let mut unbound = p.clone();
    unbound.workspace.acceptance.remove(&key);
    let rejected = call(&mut unbound, &path, "qc.joint", joint.clone());
    assert!(rejected["gaps"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v["code"] == "issue_not_verified"));
    let reviewed = call(&mut p, &path, "qc.joint", joint);
    assert_eq!(reviewed["regression"]["status"], "passed");
    assert!(reviewed["gaps"]
        .as_array()
        .unwrap()
        .iter()
        .all(|v| v["code"] != "issue_not_verified"));
    assert!(p.review_notes[0]
        .verification
        .as_deref()
        .unwrap()
        .ends_with(":passed"));
    let preview = call(&mut p, &path, "history.revert", json!({"id":"review1"}));
    call(
        &mut p,
        &path,
        "history.revert",
        json!({"id":"review1","confirm":true,"plan":preview["plan"]}),
    );
    save_project_atomic(&path, &p).unwrap();
    let mut p = load_project(&path).unwrap();
    assert_eq!(p.review_notes[0].status, "open");
    assert!(p.review_notes[0].verification.is_none());
    assert_eq!(p.overlays[0].anchor, NineGridAnchor::UpperLeft);
    assert_eq!(p.workspace.versions.len(), 2);
    super::draft::undo_last(&mut p).unwrap();
    assert_eq!(p.review_notes[0].status, "addressed");
    assert!(p.review_notes[0].verification.is_none());
    super::draft::undo_last(&mut p).unwrap();
    assert_eq!(p.review_notes[0].status, "open");
    super::draft::redo_last(&mut p).unwrap();
    assert_eq!(p.review_notes[0].status, "addressed");
    let plan = call(&mut p, &path, "history.revert", json!({"id":"review1"}));
    call(
        &mut p,
        &path,
        "history.revert",
        json!({"id":"review1","confirm":true,"plan":plan["plan"]}),
    );
    assert_eq!(p.review_notes[0].status, "open");
    super::draft::undo_last(&mut p).unwrap();
    call(
        &mut p,
        &path,
        "review.resolve",
        json!({"note_id":args["note_id"],"status":"dismissed"}),
    );
    super::draft::undo_last(&mut p).unwrap();
    assert_eq!(p.review_notes[0].status, "dismissed");
    assert_ne!(a["sha256"], b["sha256"]);
    assert_eq!(
        super::delivery::fingerprint(&review::movie(&path, &v).unwrap()).unwrap(),
        v.sha256
    );
    assert_eq!(super::delivery::fingerprint(&out).unwrap(), v.sha256);
}

#[test]
fn episode_preview_preserves_neighbors_and_manual_edits() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("project.hmproj.json");
    let mut p = init(d.path());
    let mut clip = p.primary_video_track().unwrap().clips[0].clone();
    clip.duration_ms = 400;
    let make = |id: &str, ep: i64, draft: &str, take: &str, at: u64| {
        let mut c = clip.clone();
        c.clip_id = id.into();
        c.start_ms = at;
        c.cloud_ref = Some(CloudClipRef {
            episode_id: ep,
            draft_id: draft.into(),
            take_id: take.into(),
            ..Default::default()
        });
        c
    };
    let other = make("ep2", 2, "s", "a", 1600);
    p.primary_video_track_mut().unwrap().clips = vec![
        make("one", 1, "s", "a", 0),
        make("two", 1, "t", "t", 400),
        make("again", 1, "s", "a", 800),
        other.clone(),
    ];
    let cue = |id: &str, t: u64| SubtitleCue {
        words: Vec::new(), avoid_margin_bp: None,
        cue_id: id.into(),
        start_ms: t,
        end_ms: t + 100,
        text: "初稿".into(),
        role: "dialogue".into(),
        speaker: None,
        typo_hint: None,
    };
    p.subtitles = vec![cue("c", 120), cue("d", 1700)];
    sync::init(&mut p,[("1".into(),json!({"delivery_fingerprint":"A","items":[{"draft":"s","take":"a"},{"draft":"t","take":"t"},{"draft":"removed","take":"x"}]})),
        ("2".into(),json!({"delivery_fingerprint":"other","items":[]}))].into()).unwrap();
    p.subtitles[0].text = "人工改字".into();
    save_project_atomic(&path, &p).unwrap();
    let mut next = p.clone();
    push_project_snapshot(&mut next, "同步");
    next.undo_stack.last_mut().unwrap().source_state = Some(ws::SourceState::capture(&p));
    let mut boards:sync::Boards=[("1".into(),json!({"delivery_fingerprint":"B","items":[
      {"draft":"t","take":"t","start":100,"end":500,"position":0},{"draft":"s","take":"b","start":100,"end":500,"position":1},
      {"draft":"removed","take":"x","position":2}]}))].into();
    let selected = make("new", 1, "s", "b", 0);
    assert_eq!(
        sync::merge(
            &mut next,
            &mut boards,
            &[selected, make("duplicate", 1, "removed", "x", 0)]
        )
        .unwrap(),
        0
    );
    sync::subtitles(
        &mut next,
        &p,
        &mut boards,
        vec![cue("c", 120), cue("d", 1700)],
    )
    .unwrap();
    next.workspace.episodes.extend(boards);
    next.revision += 1;
    let preview = sync::save(&path, &p, &next).unwrap();
    assert_eq!(preview["changes"].as_array().unwrap().len(), 1);
    assert_eq!(
        load_project(&path).unwrap().workspace.episodes["1"]["delivery_fingerprint"],
        "A"
    );
    let mut stale = p.clone();
    stale.touch();
    stale.name = "其他版本".into();
    let accept = json!({"confirm":true,"plan":preview["plan"]});
    assert!(sync::apply(&mut stale, &path, &accept).is_err());
    call(&mut p, &path, "cloud.sync_apply", accept);
    let list = &p.primary_video_track().unwrap().clips;
    assert_eq!(list.len(), 4);
    assert_eq!(list[0].clip_id, "two");
    assert_eq!(list[0].source_in_ms, 100);
    assert_eq!(list[1].clip_id, "one");
    assert_eq!(list[2].clip_id, "again");
    assert!(list[1..3]
        .iter()
        .all(|c| c.cloud_ref.as_ref().unwrap().take_id == "b"));
    assert_eq!(json!(list[3]), json!(other));
    assert_eq!(p.subtitles[0].text, "人工改字");
    assert_eq!(p.subtitles[0].start_ms,520,"人工改字跟随原镜移动一次");
    assert_eq!(p.subtitles[1].start_ms,1700,"其他集不移动");
    assert_eq!(p.subtitles[1].text, "初稿");
    super::draft::undo_last(&mut p).unwrap();
    assert_eq!(p.workspace.episodes["1"]["delivery_fingerprint"], "A");
}
#[test]
fn black_insert_boundaries_and_monitor_solo() {
    let d = tempfile::tempdir().unwrap();
    let mut p = init(d.path());
    p.fps = 25.;
    let c = p.primary_video_track().unwrap().clips[0].clone();
    p.time_jumps.push(
        serde_json::from_value(
            json!({"insert_id":"jump","after_clip_id":c.clip_id,"black_duration_ms":400}),
        )
        .unwrap(),
    );
    p.subtitles = vec![serde_json::from_value(
        json!({"cue_id":"speech","role":"dialogue","text":"跨点","start_ms":1800,"end_ms":2200}),
    )
    .unwrap()];
    p.audio_tracks
        .push(serde_json::from_value(json!({"track_id":"a3","solo":true})).unwrap());
    assert!(effective_audio_track_state(&p, "a2").0);
    assert!(!effective_audio_track_export_state(&p, "a2").0);
    for (gap, delta) in [(0, 400), (200, 400), (400, 0)] {
        let mut next = c.clone();
        next.start_ms = 2000 + gap;
        next.clip_id = "next".into();
        p.primary_video_track_mut().unwrap().clips = vec![c.clone(), next];
        assert_eq!(
            p.shift_interval_for_time_jumps(1800, 2000),
            Some((1800, 2000))
        );
        assert_eq!(p.shift_ms_for_time_jumps(2000), 2000 + delta);
        let audio:AudioClip=serde_json::from_value(json!({"clip_id":"a","track_id":"a2","label":"对白","path":"a.wav","source_in_ms":300,"start_ms":1800,"duration_ms":400})).unwrap();
        let split = p.split_audio_clips_across_time_jumps(vec![audio]);
        assert_eq!(split.iter().map(|a| a.duration_ms).sum::<u64>(), 400);
        assert_eq!(
            p.output_subtitles()
                .iter()
                .map(|c| c.end_ms - c.start_ms)
                .sum::<u64>(),
            400
        );
        if delta > 0 {
            assert_eq!(split[1].source_in_ms, 500);
            assert_eq!(split[1].start_ms, 2400);
            assert_eq!(p.output_subtitles()[1].start_ms, 2400);
        }
    }
}
#[test]
fn publication_interrupted_after_link_is_idempotent() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("p.json");
    let mut p = init(d.path());
    save_project_atomic(&path, &p).unwrap();
    let base = super::delivery::fingerprint(&path).unwrap();
    let (tmp, dest) = ws::stage(&d.path().join("final.mp4")).unwrap();
    fs::write(&tmp, b"sealed").unwrap();
    fs::hard_link(&tmp, &dest).unwrap();
    let home = ws::root(&path);
    let seq = p.write_seq.get();
    p.name = "已完成".into();
    let mut next = json!(p);
    next["write_seq"] = json!(seq + 1);
    ws::write(&home.join("prepared.json"), &next).unwrap();
    let next_hash = super::delivery::fingerprint(&home.join("prepared.json")).unwrap();
    ws::write(&home.join("publication.json"),&json!({"project_id":p.project_id,"id":"replay","state":"published","base_hash":base,"next_hash":next_hash,
        "outputs":[{"staged":tmp,"target":dest,"sha256":ws::hash(b"sealed")}]})).unwrap();
    for _ in 0..2 {
        assert_eq!(ws::recover(&path).unwrap()["state"], "committed");
        assert_eq!(load_project(&path).unwrap().write_seq.get(), seq + 1);
    }
    assert_eq!(fs::read(&dest).unwrap(), b"sealed");
    assert!(home.join("receipt-replay.json").is_file());
}

#[test]
fn move_portable_project_with_manual_observations_and_bad_proxy() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("project.hmproj.json");
    let mut p = init(d.path());
    let poster = d.path().join("poster.jpg");
    fs::write(&poster, b"poster").unwrap();
    let m = &mut p.source_media[0];
    let id = m.media_id.clone();
    let sha = m.sha256_prefix.clone();
    let mut preview = PreviewAssets {
        poster_path: Some(poster.display().to_string()),
        ..Default::default()
    };
    preview.proof = ffmpeg::preview_proof(&preview, &sha);
    m.preview = Some(preview);
    save_project_atomic(&path, &p).unwrap();
    fs::write(poster, b"wrong").unwrap();
    assert_eq!(
        call(&mut p, &path, "media.inventory", json!({}))["items"][0]["status"],
        "proxy_mismatch"
    );
    call(
        &mut p,
        &path,
        "observation.record",
        json!({"media_id":id,"sha256":sha,"capability":"text","at_ms":200,"text":"手工纠正"}),
    );
    let info = call(
        &mut p,
        &path,
        "project.portable",
        json!({"directory":d.path()}),
    );
    let dst = d.path().join("moved");
    fs::rename(
        Path::new(info["project_path"].as_str().unwrap())
            .parent()
            .unwrap(),
        &dst,
    )
    .unwrap();
    let moved = dst.join("project.hmproj.json");
    let mut copy = load_project(&moved).unwrap();
    assert!(Path::new(&copy.source_media[0].path).starts_with(dst.canonicalize().unwrap()));
    assert_eq!(
        super::media_index::sources(&copy).unwrap(),
        super::media_index::sources(&p).unwrap()
    );
    let obs = call(
        &mut copy,
        &moved,
        "media.query",
        json!({"media_id":id,"capability":"text"}),
    );
    assert_eq!(obs["records"][0]["text"], "手工纠正");
    assert_eq!(obs["coverage"], "sampled");
    save_project_atomic(&moved, &copy).unwrap();
}

#[test]
fn render_commit_rebases_note_only_and_rejects_changed_media() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("p.json");
    let mut p = init(d.path());
    save_project_atomic(&path, &p).unwrap();
    let mut task = p.clone();
    let out = d.path().join("merged.mp4");
    call(&mut task, &path, "render.mp4", json!({"output_path":out}));
    call(
        &mut p,
        &path,
        "review.add",
        json!({"comment":"并发批注","start_ms":120}),
    );
    save_project_atomic(&path, &p).unwrap();
    let mut changed = p.clone();
    changed.overlays[0].text = "暂缓导出".into();
    assert!(ws::merge_render(&changed, task.clone()).is_err());
    changed.revision += 1;
    assert!(ws::merge_render(&changed, task.clone()).is_err());
    let merged = ws::merge_render(&p, task).unwrap();
    save_project_atomic(&path, &merged).unwrap();
    let mut current = load_project(&path).unwrap();
    assert_eq!(current.review_notes.len(), 1);
    assert!(out.is_file());
    let next = d.path().join("blocked.mp4");
    call(
        &mut current,
        &path,
        "render.mp4",
        json!({"output_path":next}),
    );
    fs::write(&current.source_media[0].path, b"changed").unwrap();
    assert!(save_project_atomic(&path, &current).is_err());
    assert!(!next.exists());
    assert_eq!(
        load_project(&path).unwrap().last_delivery.unwrap().sha256,
        super::delivery::fingerprint(&out).unwrap()
    );
}

#[test]
fn mapping_retime_missing_tail_and_stem_damage() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("project.hmproj.json");
    let mut p = init(d.path());
    let tools = ffmpeg::resolve_ffmpeg_tools().unwrap();
    let make = |name: &str, vf: &str| {
        let file = d.path().join(name);
        assert!(ffmpeg::make_command(&tools.ffmpeg_bin)
            .args([
                "-loglevel",
                "error",
                "-nostdin",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=160x90:r=25:d=4",
                "-vf",
                vf,
                "-an",
                "-c:v",
                "libx264",
                "-crf",
                "0",
                "-preset",
                "ultrafast"
            ])
            .arg(&file)
            .status()
            .unwrap()
            .success());
        file
    };
    let a = make("a.mp4", "null");
    let map = json!({"visual":[],"mapping":[
        {"before_range":[0,1000],"after_range":[0,1000]},
        {"before_range":[1000,3000],"after_range":[1000,2000]},
        {"before_range":[3000,4000],"after_range":[2000,3000]}]});
    let speed = "select='not(between(n,25,74))+between(n,25,74)*not(mod(n-25,2))',setpts=N/25/TB";
    for (file, filter, want) in [
        ("ok.mp4", speed.to_string(), "passed"),
        (
            "wrong.mp4",
            format!("{speed},drawbox=enable='eq(n,63)':t=fill:c=white"),
            "failed",
        ),
    ] {
        let b = make(file, &filter);
        let result = call(
            &mut p,
            &path,
            "qc.diff_regression",
            json!({"before":a,"after":b,"expect":map}),
        );
        assert_eq!(
            result["status"], want,
            "{} {}",
            result["gaps"], result["issues"][0]
        );
    }
    let short = make("short.mp4", "trim=end_frame=99");
    let result = call(
        &mut p,
        &path,
        "qc.diff_regression",
        json!({"before":a,"after":short,"expect":{"visual":[]}}),
    );
    assert_eq!(result["status"], "failed");
    let one = d.path().join("mix-a.mkv");
    let two = d.path().join("mix-b.mkv");
    movie(&one, "null", "anull", 2);
    movie(&two, "null", "volume=0:enable='between(t,0.6,0.9)'", 2);
    let result = call(
        &mut p,
        &path,
        "qc.diff_regression",
        json!({"before":one,"after":two,"expect":{"visual":[],
        "audio":[{"before_range":[500,1000],"after_range":[500,1000]}],
        "tracks":[{"track_id":"dialogue","before":one,"after":two,"changes":[]}]}}),
    );
    assert_eq!(result["status"], "failed");
    assert_eq!(result["track_reports"][0]["report"]["status"], "failed");
}

#[test]
fn zip_and_draft_are_published_only_after_commit() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("p.json");
    let mut p = init(d.path());
    save_project_atomic(&path, &p).unwrap();
    let dest = d.path().join("shots.zip");
    call(
        &mut p,
        &path,
        "export.clips_zip",
        json!({"output_path":dest,"include_audio":false}),
    );
    let draft =
        super::jianying::prepare_export(&mut p, false, Some(d.path()), false, true).unwrap();
    let folder = Path::new(&draft.draft_dir);
    assert!(!dest.exists() && !folder.exists());
    save_project_atomic(&path, &p).unwrap();
    assert!(fs::read(&dest).unwrap().starts_with(b"PK"));
    assert!(folder.join("draft_content.json").is_file());
    assert_eq!(ws::recover(&path).unwrap()["state"], "committed");
}

#[test]
fn monitoring_a3_does_not_silence_original_audio_in_export() {
    let d = tempfile::tempdir().unwrap();
    let src = d.path().join("with_audio.mov");
    movie(&src, "null", "anull", 2);
    let tools = ffmpeg::resolve_ffmpeg_tools().unwrap();
    let mut p = init_project_from_media(None, ffmpeg::probe_media(&tools, &src).unwrap());
    p.audio_tracks = vec![serde_json::from_value(json!({"track_id":"a3","solo":true})).unwrap()];
    assert!(effective_audio_track_state(&p, "a1").0);
    let path = d.path().join("p.json");
    save_project_atomic(&path, &p).unwrap();
    let out = d.path().join("mix.mp4");
    call(&mut p, &path, "render.mp4", json!({"output_path":out}));
    save_project_atomic(&path, &p).unwrap();
    let mut cmd = ffmpeg::make_command(&tools.ffmpeg_bin);
    cmd.args(["-v", "error", "-nostdin", "-i"])
        .arg(out)
        .args(["-vn", "-ac", "1", "-ar", "48000", "-f", "f32le", "pipe:1"]);
    let pcm = super::regression::small_output(cmd).unwrap();
    let audible = pcm
        .chunks_exact(4)
        .filter(|v| f32::from_le_bytes((*v).try_into().unwrap()).abs() > 0.005)
        .count();
    assert!(audible > 48000, "A1 原声缺失");
}

#[test]
fn proof_is_per_episode_and_pending_billing_blocks_fallback() {
    use super::cloud::*;
    let dir = tempfile::tempdir().unwrap();
    let mut p = init(dir.path());
    let raw = json!({"episode_id":1,"delivery_fingerprint":"approved","items":[{"status":"active","eligible":false,"reasons":["billing_pending"],
        "draft_id":"shot","selection":{"take_id":"t"},"candidates":[{"take_id":"t","status":"ready","video_url":"/t.mp4"}]}]});
    let board: TakeBoardResponse = serde_json::from_value(raw).unwrap();
    for mode in [ClipScope::Selected, ClipScope::PreferSelected] {
        let resolved = resolve_board_clips(1, 1, &board, mode, false);
        assert_eq!(resolved.clip_count, 0);
        let proof = sync::board(&board, &resolved);
        assert_eq!(proof["items"][0]["proof"]["reasons"][0], "billing_pending");
        p.workspace.episodes.insert("1".into(), proof);
    }
    p.cloud_binding = Some(CloudBinding {
        base_url: "http://localhost".into(),
        project_id: 10,
        episode_ids: vec![1, 2],
        episode_numbers: vec![1, 2],
        project_title: "测试".into(),
        clip_scope: "selected".into(),
        pulled_at: now_iso(),
        delivery_fingerprint: None,
    });
    let checks = sync::issues(&p);
    assert!(checks
        .iter()
        .any(|v| v["episode"] == 1 && v["reason"] == "missing_clip"));
    assert!(checks
        .iter()
        .any(|v| v["episode"] == 2 && v["reason"] == "missing_proof"));
    assert!(checks.iter().any(|v| v["reason"] == "outside_scope"));
    assert!(rpc::preflight_export(
        "render.mp4",
        &json!({"require_approved_selection":true}),
        &p,
        Path::new("p.json")
    )
    .is_err());
}

fn repeated_episode(root: &Path) -> ProjectFile {
    let mut p = init(root);
    let base = p.primary_video_track().unwrap().clips[0].clone();
    p.primary_video_track_mut().unwrap().clips = ["a", "b", "a"]
        .iter()
        .enumerate()
        .map(|(i, draft)| TrackClip {
            clip_id: format!("instance-{i}"),
            start_ms: i as u64 * 500,
            duration_ms: 500,
            cloud_ref: Some(CloudClipRef {
                episode_id: 1,
                draft_id: draft.to_string(),
                take_id: draft.to_string(),
                position: i.min(1) as i64,
                ..Default::default()
            }),
            ..base.clone()
        })
        .collect();
    p.subtitles = [("first", 100), ("second", 600)]
        .iter()
        .map(|(id, start)| SubtitleCue {
            words: Vec::new(), avoid_margin_bp: None,
            cue_id: id.to_string(),
            start_ms: *start,
            end_ms: *start + 100,
            text: id.to_string(),
            role: "dialogue".into(),
            speaker: None,
            typo_hint: None,
        })
        .collect();
    sync::init(&mut p,[("1".into(),json!({"items":[{"draft":"a","take":"a","start":0,"end":500,"position":0},{"draft":"b","take":"b","start":0,"end":500,"position":1}]}))].into()).unwrap();
    p
}
#[test]
fn t1_refresh_does_not_compact_repeats_or_drop_unreturned_cues() {
    let dir = tempfile::tempdir().unwrap();
    let mut p = repeated_episode(dir.path());
    let old = p.clone();
    let mut board = p.workspace.episodes.clone();
    sync::merge(&mut p, &mut board, &[]).unwrap();
    let mut cue = old.subtitles[0].clone();
    cue.text = "已校正".into();
    sync::subtitles(&mut p, &old, &mut board, vec![cue]).unwrap();
    assert_eq!(p.subtitles.len(), 2, "只返回一条台词不能删除其他镜的字幕");
    assert_eq!(p.subtitles[0].text, "已校正");
    assert_eq!(
        json!(p.tracks),
        json!(old.tracks),
        "同一板重复刷新不能归并同镜引用"
    );
}
#[test]
fn t1_refresh_keeps_local_trim_across_two_syncs() {
    let dir = tempfile::tempdir().unwrap();
    let mut p = repeated_episode(dir.path());
    let local = &mut p.primary_video_track_mut().unwrap().clips[0];
    local.source_in_ms = 40;
    local.duration_ms = 460;
    for start in [100, 200] {
        let mut board = p.workspace.episodes.clone();
        board.get_mut("1").unwrap()["items"][0]["start"] = json!(start);
        sync::merge(&mut p, &mut board, &[]).unwrap();
        p.workspace.episodes = board;
        let c = &p.primary_video_track().unwrap().clips[0];
        assert_eq!(
            (c.source_in_ms, c.duration_ms),
            (40, 460),
            "后续刷新必须继续保护本地修剪"
        );
    }
}
#[test]
fn t1_rejects_unanchored_replay_and_retains_note_history() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("p.json");
    let mut p = init(dir.path());
    save_project_atomic(&path, &p).unwrap();
    let n = call(
        &mut p,
        &path,
        "review.add",
        json!({"start_ms":1,"comment":"请移动"}),
    )["note"]["note_id"]
        .clone();
    let rev = p.revision;
    let prop = call(
        &mut p,
        &path,
        "draft.propose",
        json!({"expected_revision":rev,"resolves_note_ids":[n],
        "ops":[{"op":"move_overlay","overlay_id":"first","anchor":"lower_right"}]}),
    );
    let id = prop["draft"]["draft_id"].clone();
    call(
        &mut p,
        &path,
        "draft.apply",
        json!({"draft_id":id,"expected_revision":rev,"plan_digest":prop["plan_digest"]}),
    );
    save_project_atomic(&path, &p).unwrap();
    let plan = call(&mut p, &path, "history.revert", json!({"id":id}));
    call(
        &mut p,
        &path,
        "history.revert",
        json!({"id":id,"plan":plan["plan"],"confirm":true}),
    );
    assert_eq!(p.review_notes[0].status, "open");
    call(
        &mut p,
        &path,
        "review.add",
        json!({"start_ms":100,"comment":"保留新批注"}),
    );
    save_project_atomic(&path, &p).unwrap();
    let mut p = load_project(&path).unwrap();
    super::draft::undo_last(&mut p).unwrap();
    assert_eq!(p.overlays[0].anchor, NineGridAnchor::LowerRight);
    assert_eq!(p.review_notes[0].status, "addressed");
    assert!(!p.workspace.decisions[0].reverted);
    assert_eq!(p.review_notes.len(), 2);
    super::draft::redo_last(&mut p).unwrap();
    assert_eq!(p.review_notes[0].status, "open");
    assert!(p.workspace.decisions[0].reverted);
    assert_eq!(p.review_notes.len(), 2);
}
#[test]
fn t1_diff_rejects_duplicate_mapping_and_wrong_old_region() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("p.json");
    let mut p = init(dir.path());
    let before = dir.path().join("before.mp4");
    let after = dir.path().join("after.mp4");
    movie(&before, "null", "", 2);
    movie(&after, "null", "", 2);
    let m = json!({"before_range":[0,2000],"after_range":[0,2000]});
    let r = call(
        &mut p,
        &path,
        "qc.diff_regression",
        json!({"before":before,"after":after,"expect":{"visual":[],"mapping":[m,m]}}),
    );
    assert_eq!(r["status"], "insufficient", "重复映射不能重复计算覆盖率");
    let b = dir.path().join("change.mp4");
    movie(
        &b,
        "drawbox=x=0:y=0:w=30:h=30:c=white:t=fill:enable='eq(n,30)'",
        "",
        2,
    );
    let wrong = json!({"visual":[{"before_range":[0,400],"after_range":[1000,1400]}]});
    let r = call(
        &mut p,
        &path,
        "qc.diff_regression",
        json!({"before":before,"after":b,"expect":wrong}),
    );
    assert_ne!(r["status"], "passed", "原区间指向别处时不得按新区间放行");
}

#[cfg(unix)]
#[test]
fn t1_inventory_read_permission_is_not_replacement() {
    use std::os::unix::fs::PermissionsExt;
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("p.json");
    let mut p = init(d.path());
    let source = p.source_media[0].path.clone();
    let old = fs::metadata(&source).unwrap().permissions();
    fs::set_permissions(&source, fs::Permissions::from_mode(0)).unwrap();
    let denied = fs::File::open(&source).is_err();
    let report = call(&mut p, &path, "media.inventory", json!({}));
    fs::set_permissions(&source, old).unwrap();
    assert_eq!(
        report["items"][0]["status"],
        if denied { "no_permission" } else { "online" }
    );
}
#[test]
fn t1_commit_refuses_same_path_change_during_recovery() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("project.hmproj.json");
    let mut p = init(d.path());
    save_project_atomic(&path, &p).unwrap();
    let base = super::delivery::fingerprint(&path).unwrap();
    let dest = d.path().join("delivery.mp4");
    call(&mut p, &path, "render.mp4", json!({"output_path":dest}));
    let home = ws::root(&path);
    let mut next = json!(p);
    next["write_seq"] = json!(p.write_seq.get() + 1);
    ws::write(&home.join("prepared.json"), &next).unwrap();
    let next_hash = super::delivery::fingerprint(&home.join("prepared.json")).unwrap();
    ws::write(&home.join("publication.json"),&json!({"project_id":p.project_id,"id":"job","state":"prepared","base_hash":base,"next_hash":next_hash,
        "outputs":p.staged.0.lock().unwrap().clone()})).unwrap();
    let src = &p.source_media[0].path;
    let mut changed = fs::read(src).unwrap();
    *changed.last_mut().unwrap() ^= 1;
    fs::write(src, &changed).unwrap();
    assert!(ws::recover(&path).is_err());
    assert_eq!(super::delivery::fingerprint(&path).unwrap(), base);
    assert!(!dest.exists());
    *changed.last_mut().unwrap() ^= 1;
    fs::write(src, changed).unwrap();
    assert_eq!(ws::recover(&path).unwrap()["state"], "committed");
    assert!(dest.is_file());
}
#[test]
fn t1_analysis_does_not_mark_shorter_decode_as_full() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("p.json");
    let mut p = init(d.path());
    p.source_media[0].duration_ms += 40;
    let id = p.source_media[0].media_id.clone();
    save_project_atomic(&path, &p).unwrap();
    let report = call(&mut p, &path, "analysis.request", json!({"media_id":id}));
    assert_ne!(report["coverage"], "full");
    assert_eq!(report["unknown"], true);
}

#[test]
fn t1_real_duplicate_prefix_batch_relink_and_cache_protection() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("project.hmproj.json");
    let a = d.path().join("one.mp4");
    let b = d.path().join("two.mp4");
    movie(&a, "null", "", 2);
    let mut bytes = fs::read(&a).unwrap();
    // 一个合法的 MP4 free box。两份等长视频的差异只在第 64 KiB 之后。
    bytes.extend(65544u32.to_be_bytes());
    bytes.extend(b"free");
    bytes.extend(vec![0; 65536]);
    fs::write(&a, &bytes).unwrap();
    *bytes.last_mut().unwrap() = 1;
    fs::write(&b, &bytes).unwrap();
    assert_eq!(
        ffmpeg::legacy_prefix(&a).unwrap(),
        ffmpeg::legacy_prefix(&b).unwrap()
    );
    let tools = ffmpeg::resolve_ffmpeg_tools().unwrap();
    let ma = ffmpeg::probe_media(&tools, &a).unwrap();
    let mb = ffmpeg::probe_media(&tools, &b).unwrap();
    let external =
        super::regression::compare_files(&json!({"before":a,"after":b,"expect":{"visual":[]}}))
            .unwrap();
    assert_eq!(external["status"], "passed");
    assert!(external.get("comparison_id").is_none());
    let mut p = init_project_from_media_list(None, vec![ma.clone(), mb.clone()]).unwrap();
    assert_eq!(p.source_media.len(), 2);
    save_project_atomic(&path, &p).unwrap();
    call(
        &mut p,
        &path,
        "observation.record",
        json!({"media_id":ma.media_id,"sha256":ma.sha256_prefix,"capability":"text","at_ms":0,"text":"第一份"}),
    );
    assert_eq!(
        call(
            &mut p,
            &path,
            "media.query",
            json!({"capability":"text","media_id":mb.media_id})
        )["coverage"],
        "none"
    );
    let moved = d.path().join("moved");
    fs::create_dir(&moved).unwrap();
    fs::rename(a, moved.join("two.mp4")).unwrap();
    fs::rename(b, moved.join("one.mp4")).unwrap();
    let plan = call(&mut p, &path, "media.relink", json!({"directory":moved}));
    let result = call(
        &mut p,
        &path,
        "media.relink",
        json!({"directory":moved,"confirm":true,"plan":plan["plan"]}),
    );
    assert_eq!(result["relinked"], 2);
    assert_eq!(
        super::media_index::identity(&p, &p.source_media[0]).unwrap(),
        ma.sha256_prefix
    );
    let cache = rpc::project_work_dir(&path);
    let pinned = cache.join("render-test");
    let derived = cache.join("preview-a1-derived");
    fs::create_dir_all(&pinned).unwrap();
    fs::create_dir_all(&derived).unwrap();
    fs::write(pinned.join("receipt.json"), b"{}").unwrap();
    fs::write(pinned.join("clock.mov"), b"reference").unwrap();
    let source = derived.join("segment.mp4");
    fs::write(&source, b"derived").unwrap();
    p.undo_stack[0].source_state.as_mut().unwrap().media[0].path = source.display().to_string();
    let targets = super::storage::inspect_project_cache_targets(d.path(), Some(&p)).0;
    assert!(!targets.contains(&pinned) && !targets.contains(&derived));
}
#[test]
fn t1_legacy_approved_selection_preserves_current_edition() {
    use super::cloud::*;
    let dir = tempfile::tempdir().unwrap();
    let mut p = init(dir.path());
    let sha = p.source_media[0].sha256_prefix.clone();
    let raw:TakeBoardResponse=serde_json::from_value(json!({"episode_id":1,"edition_id":"edition","delivery_fingerprint":"verified","items":[{
        "draft_id":"shot","status":"active","selection_revision":1,"eligible":true,"approval_kind":"legacy","sha256":sha,
        "take_origin_draft_version_id":"original","current_draft_version_id":"original","take_id":"take",
        "selection":{"take_id":"take","start_ms":0,"end_ms":2000},"candidates":[{"take_id":"take","status":"ready","video_url":"/one.mp4"}]
    }]})).unwrap();
    let board = sync::board(
        &raw,
        &resolve_board_clips(1, 1, &raw, ClipScope::Selected, false),
    );
    p.cloud_binding = Some(CloudBinding {
        base_url: "http://localhost".into(),
        project_id: 1,
        episode_ids: vec![1],
        episode_numbers: vec![1],
        project_title: "测试".into(),
        clip_scope: "selected".into(),
        pulled_at: now_iso(),
        delivery_fingerprint: Some("verified".into()),
    });
    p.primary_video_track_mut().unwrap().clips[0].cloud_ref = Some(CloudClipRef {
        episode_id: 1,
        draft_id: "shot".into(),
        take_id: "take".into(),
        sha256: Some(sha),
        ..Default::default()
    });
    sync::init(&mut p, [("1".into(), board)].into()).unwrap();
    assert!(sync::issues(&p).is_empty());
    let proof = &mut p.workspace.episodes.get_mut("1").unwrap()["items"][0]["proof"];
    proof["current_draft_version_id"] = json!("new");
    assert!(!sync::issues(&p).is_empty());
    let proof = &mut p.workspace.episodes.get_mut("1").unwrap()["items"][0]["proof"];
    proof["approved_current_draft_version_id"] = json!("new");
    proof["approval_event_id"] = json!("approved");
    proof["approval_kind"] = json!("review");
    assert!(sync::issues(&p).is_empty());
    p.primary_video_track_mut().unwrap().clips[0].source_in_ms = 40;
    assert_eq!(sync::issues(&p)[0]["reason"], "local_replacement");
}
