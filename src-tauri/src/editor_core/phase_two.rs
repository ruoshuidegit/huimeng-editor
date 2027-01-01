//! T2 只使用临时字节、人工时间码、几何标注和手写概率表。无模型、无网络、无系统识别调用。
use super::{
    hard_sub_detect as boxes,
    model::*,
    rpc,
    smart_polish::{SmartDecision, SmartPlan},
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
            sha256_prefix: ws::hash(b"fixture"),
            size_bytes: 7,
            path: file.display().to_string(),
            duration_ms: 4000,
            width: 1280,
            height: 720,
            fps: 25.,
            has_audio: true,
            source_clock: None,
            preview: None,
        },
    );
    p.subtitles.push(serde_json::from_value(json!({"cue_id":"sub","text":"小明小明","start_ms":500,"end_ms":2600,"role":"dialogue"})).unwrap());
    p.overlays.push(serde_json::from_value(json!({"overlay_id":"ov","text":"小明","slot_type":"callout_badge","start_ms":0,"end_ms":200,"anchor":"upper_left","style_preset":"","fg_color":"#ffffff","bg_color":"#000000"})).unwrap());
    p.audio_clips.push(serde_json::from_value(json!({"clip_id":"fx","track_id":"a6","path":file,"label":"点音","start_ms":0,"duration_ms":200,"source_duration_ms":500,"gain_points":[{"time_ms":30,"level":0.5}]})).unwrap());
    p
}
fn call(p: &mut ProjectFile, path: &Path, method: &str, args: Value) -> Value {
    rpc::execute_on_loaded_project(method, &args, p, path).unwrap()
}
fn register(p: &mut ProjectFile, path: &Path, kind: &str) -> Value {
    call(
        p,
        path,
        "transcript.record",
        json!({"timing_source":kind,"source_version":ws::hash(b"fixture"),"media_id":"m","confirm":true,
    "words":[{"word_id":"a","text":"小明","start_ms":800,"end_ms":1100},{"word_id":"b","text":"小明","start_ms":2000,"end_ms":2300}]}),
    )
}
fn bind(p: &mut ProjectFile, path: &Path, clip: &str) {
    let list = call(p, path, "words.list", json!({}));
    let source = |id: &str| {
        list["projected"]
            .as_array()
            .unwrap()
            .iter()
            .find(|w| w["source"]["word_id"] == id && w["clip_instance_id"] == clip)
            .unwrap()["source"]
            .clone()
    };
    let anchor = json!({"clip_instance_id":clip,"start_word":source("a"),"offset_ms":-120,"end_word":source("b"),"end_offset_ms":40});
    call(
        p,
        path,
        "anchor.set",
        json!({"target_type":"overlay","target_id":"ov","anchor":anchor}),
    );
    call(
        p,
        path,
        "anchor.set",
        json!({"target_type":"audio","target_id":"fx","anchor":{"clip_instance_id":clip,"start_word":source("b"),"offset_ms":-120}}),
    );
}
fn expect(p: &ProjectFile, start: u64, end: u64, fx: u64) {
    let o = &p.overlays[0];
    assert_eq!((o.start_ms, o.end_ms), (start, end));
    let c = &p.audio_clips[0];
    assert_eq!((c.start_ms, c.duration_ms), (fx, 200));
    assert_eq!(c.gain_points[0].time_ms, 30);
    assert!(
        p.workspace.guidance.warnings.is_empty(),
        "{:?}",
        p.workspace.guidance.warnings
    );
}
#[test]
fn repeated_words_subtitle_changes_and_undo_are_instance_safe() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("p.json");
    let mut p = project(d.path());
    register(&mut p, &path, "manual");
    bind(&mut p, &path, "clip_1");
    expect(&p, 680, 2340, 1880);
    super::draft::apply_direct_op(
        &mut p,
        "人工断行",
        EditOp::ReplaceSubtitleText {
            cue_id: "sub".into(),
            new_text: "小铭\n小明".into(),
            role: None,
        },
    )
    .unwrap();
    assert_eq!(p.subtitles[0].words.len(), 2);
    super::draft::apply_direct_op(
        &mut p,
        "字幕重建",
        EditOp::UpsertSubtitle {
            cue_id: Some("new".into()),
            start_ms: 500,
            end_ms: 2600,
            text: "改字".into(),
            role: None,
        },
    )
    .unwrap();
    expect(&p, 680, 2340, 1880);
    call(&mut p, &path, "clip.paste", json!({"clip_id":"clip_1"}));
    let second = p.tracks[0].clips[1].clip_id.clone();
    bind(&mut p, &path, &second);
    expect(&p, 4680, 6340, 5880);
    call(&mut p, &path, "clip.paste", json!({"clip_id":"clip_1"}));
    expect(&p, 8680, 10340, 9880);
    let middle = p.tracks[0].clips[1].clip_id.clone();
    assert!(rpc::execute_on_loaded_project("clip.remove",&json!({"clip_id":middle}),&mut p,&path).is_err());
    p.tracks[0].clips.iter_mut().find(|c|c.clip_id==middle).unwrap().muted=true;
    call(&mut p, &path, "clip.remove", json!({"clip_id":middle}));
    expect(&p, 4680, 6340, 5880);
    save_project_atomic(&path, &p).unwrap();
    let mut p = load_project(&path).unwrap();
    super::draft::undo_last(&mut p).unwrap();
    expect(&p, 8680, 10340, 9880);
    super::draft::redo_last(&mut p).unwrap();
    expect(&p, 4680, 6340, 5880);
    // 此处测试无声画面移除后遗留的锚点，已确认原声另有保护。
    p.tracks[0].clips.iter_mut().find(|c|c.clip_id==second).unwrap().muted=true;
    call(&mut p, &path, "clip.remove", json!({"clip_id":second}));
    // 主轨连同花字和音效生成独立副本。第一次粘贴后原件也被手动重绑到同一镜，
    // 删除该镜时两组对象都必须留下并各自报告丢失的词锚。
    let warnings=&p.workspace.guidance.warnings;
    assert_eq!(warnings.len(),4);
    for id in ["ov","fx"]{assert_eq!(warnings.iter().filter(|w|w.target_id==id).count(),1)}
    assert_eq!(p.overlays.len(),2);
    assert_eq!(p.audio_clips.len(),2);
    assert_ne!(p.overlays[0].overlay_id,p.overlays[1].overlay_id);
    assert_ne!(p.audio_clips[0].clip_id,p.audio_clips[1].clip_id);
    assert_eq!(p.overlays[0].start_ms, 4680);
    assert_eq!(p.audio_clips[0].start_ms, 5880);
    call(
        &mut p,
        &path,
        "anchor.detach",
        json!({"target_type":"audio","target_id":"fx"}),
    );
    assert!(p.audio_clips[0].word_anchor.is_none());
    assert_eq!(p.workspace.guidance.warnings.len(),3);
    assert!(p.workspace.guidance.warnings.iter().all(|w|w.target_id!="fx"));
    assert!(p.audio_clips[1].word_anchor.is_some());
}
#[test]
fn explicit_timing_curve_and_fixed_speed_are_mapped_once() {
    for points in [
        vec![(0, 1.25), (4000, 1.25)],
        vec![(0, 1.), (2000, 2.), (4000, 1.)],
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut p = project(dir.path());
        let path = dir.path().join("p.json");
        register(&mut p, &path, "manual");
        bind(&mut p, &path, "clip_1");
        let dur = super::speed_policy::elapsed_ms(&points, 4000.).round() as u64;
        let derived = if points.len() == 3 {
            let mut m = p.source_media[0].clone();
            m.media_id = "speed_test".into();
            m.duration_ms = dur;
            p.source_media.push(m);
            Some("speed_test".into())
        } else {
            None
        };
        let plan = SmartPlan {
            before_ms: 4000,
            duration_ms: dur,
            decisions: vec![SmartDecision {
                clip_id: "clip_1".into(),
                start_ms: 0,
                end_ms: 4000,
                duration_ms: dur,
                points: points.clone(),
                rendered_media_id: derived,
                ..Default::default()
            }],
            ..Default::default()
        };
        push_project_snapshot(&mut p, "变速");
        super::speed_apply::apply(&mut p, &plan).unwrap();
        let at = |t: f64| super::speed_policy::elapsed_ms(&points, t).round() as u64;
        expect(&p, at(800.) - 120, at(2300.) + 40, at(2000.) - 120);
        if points.len() == 2 {
            expect(&p, 520, 1880, 1480)
        }
        super::draft::undo_last(&mut p).unwrap();
        expect(&p, 680, 2340, 1880);
        super::draft::redo_last(&mut p).unwrap();
        expect(&p, at(800.) - 120, at(2300.) + 40, at(2000.) - 120);
    }
}
#[test]
fn cut_and_stale_words_are_never_silently_rebound() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("p.json");
    let mut p = project(d.path());
    register(&mut p, &path, "manual");
    bind(&mut p, &path, "clip_1");
    super::draft::apply_direct_op(
        &mut p,
        "删词",
        EditOp::DeleteRange {
            start_ms: 750,
            end_ms: 1150,
            force_speech_cut: true,
            reason: "测试".into(),
        },
    )
    .unwrap();
    assert_eq!(p.workspace.guidance.warnings[0].reason, "word_cut");
    assert_eq!(p.overlays[0].start_ms, 680);
    assert_eq!(p.audio_clips[0].start_ms, 1480);
    super::draft::undo_last(&mut p).unwrap();
    expect(&p, 680, 2340, 1880);
    register(&mut p, &path, "estimated");
    assert!(p
        .workspace
        .guidance
        .warnings
        .iter()
        .all(|w| w.reason == "stale_transcript"));
    let before = ws::digest(&p).unwrap();
    let w = call(&mut p, &path, "words.list", json!({}))["projected"][0].clone();
    assert_eq!(w["trusted"], false);
    assert!(rpc::execute_on_loaded_project("anchor.set",&json!({"target_type":"audio","target_id":"fx","anchor":{"start_word":w["source"],"clip_instance_id":"clip_1"}}),&mut p,&path).is_err());
    assert_eq!(before, ws::digest(&p).unwrap());
}
#[test]
fn timestamps_and_ctc_are_distinct_from_uniform_estimates() {
    let vocab = ["_", "一", "明"].map(str::to_string);
    let mut logits = vec![];
    for id in [0, 1, 1, 0, 0, 0, 2, 0] {
        for j in 0..3 {
            logits.push(if id == j { 8. } else { -5. });
        }
    }
    let (heard, _) = super::speech_timing::decode(&logits, &vocab, None, 500, 980, 60).unwrap();
    assert_eq!(
        (heard[0].start_ms, heard[0].end_ms, heard[1].start_ms),
        (560, 680, 860)
    );
    let (aligned, report) =
        super::speech_timing::decode(&logits, &vocab, Some(&[1, 1, 2]), 500, 980, 60).unwrap();
    assert_eq!(aligned.len(), 3);
    assert!(aligned[0].end_ms < aligned[1].start_ms);
    assert!(report["differences"]
        .as_array()
        .unwrap()
        .iter()
        .any(|d| d["kind"] == "missing"));
    assert!(aligned.iter().all(|w| !w.start_reliable && !w.end_reliable));
    let mut rows = vec![
        json!({"group":"names","matched":true,"reliable":true,"timing_source":"forced_aligned",
    "start_ms":150,"expected_start_ms":0,"end_ms":280,"expected_end_ms":300});
        20
    ];
    rows[0]["start_ms"] = json!(260);
    let mut input =
        json!({"groups":["names"],"min_samples":19,"min_coverage_bp":9500,"labels":rows});
    assert_eq!(
        super::speech_timing::evaluate(&input).unwrap()["passed"],
        true
    );
    input["labels"][1]["timing_source"] = json!("estimated");
    let eval = super::speech_timing::evaluate(&input).unwrap();
    assert_eq!(eval["groups"][0]["start_p95_ms"], 260);
    assert_eq!(eval["groups"][0]["coverage_bp"], 9500);
    assert_eq!(eval["passed"], false);
    input["groups"] = json!(["overlap"]);
    assert_eq!(
        super::speech_timing::evaluate(&input).unwrap()["passed"],
        false
    );
}
#[test]
fn time_varying_obstacles_move_subtitles_only_after_confirmation() {
    for (w, h) in [(720, 1280), (1280, 720)] {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("p.json");
        let mut p = project(d.path());
        p.width = w;
        p.height = h;
        p.overlays.clear();
        let samples: Vec<_> = [600, 800, 1000]
            .iter()
            .flat_map(|&t| {
                [
                    json!({"at_ms":t,"rect":{"x":1600,"y":7100,"w":7200,"h":2800}}),
                    json!({"at_ms":t,"rect":{"x":600,"y":500,"w":1500,"h":500}}),
                    json!({"at_ms":t,"rect":{"x":t*3,"y":3000,"w":2400,"h":600}}),
                ]
            })
            .collect();
        call(
            &mut p,
            &path,
            "layout.record",
            json!({"confirm":true,"clip_id":"clip_1","source_version":ws::hash(b"fixture"),"samples":samples}),
        );
        let kinds: Vec<_> = p
            .workspace
            .guidance
            .obstacles
            .iter()
            .map(|b| b.kind.as_str())
            .collect();
        assert!(
            kinds.contains(&"hard_subtitle")
                && kinds.contains(&"sign")
                && kinds.contains(&"scrolling")
        );
        let plan = call(&mut p, &path, "layout.preview", json!({}));
        assert!(p.subtitles[0].avoid_margin_bp.is_none());
        call(
            &mut p,
            &path,
            "layout.apply",
            json!({"confirm":true,"plan":plan["plan"]}),
        );
        assert!(p.subtitles[0].avoid_margin_bp.unwrap() >= 2900);
        super::draft::undo_last(&mut p).unwrap();
        assert!(p.subtitles[0].avoid_margin_bp.is_none());
        call(
            &mut p,
            &path,
            "layout.record",
            json!({"confirm":true,"clip_id":"clip_1","source_version":ws::hash(b"fixture"),"samples":[{"at_ms":600,"face":true,"rect":{"x":0,"y":0,"w":10000,"h":10000}}]}),
        );
        assert_eq!(boxes::plan(&p).unwrap().1.len(), 1);
    }
    let mut map = vec![0.; 96];
    for y in 2..5 {
        for x in 2..9 {
            map[y * 12 + x] = 0.92;
        }
    }
    let rects = super::local_analysis::components(&map, 12, 8, 0).unwrap();
    assert_eq!(rects.len(), 1);
    assert!(rects[0].rect.valid());
}

#[test]
fn q03_composite_frame_and_independent_sound_sample() {
    use super::{ffmpeg, regression};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("p.json");
    let mut p = project(dir.path());
    let tools = ffmpeg::resolve_ffmpeg_tools().unwrap();
    let input = dir.path().join("black.mp4");
    let fx = dir.path().join("click.wav");
    assert!(ffmpeg::make_command(&tools.ffmpeg_bin)
        .args([
            "-nostdin",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=black:s=320x180:d=4:r=25",
            "-an",
            "-c:v",
            "libx264",
            "-crf",
            "0"
        ])
        .arg(&input)
        .status()
        .unwrap()
        .success());
    assert!(ffmpeg::make_command(&tools.ffmpeg_bin)
        .args([
            "-nostdin",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=800:duration=0.5:sample_rate=48000",
            "-c:a",
            "pcm_s16le"
        ])
        .arg(&fx)
        .status()
        .unwrap()
        .success());
    let mut asset = ffmpeg::probe_media(&tools, &input).unwrap();
    asset.media_id = "m".into();
    let sha = asset.sha256_prefix.clone();
    p.width = 320;
    p.height = 180;
    p.source_media[0] = asset;
    p.audio_clips[0].path = fx.display().to_string();
    p.subtitles.clear();
    p.packaging.subtitle_enabled = false;
    p.overlays[0].text = "TEST".into();
    p.overlays[0].slot_type = "character_intro".into();
    call(
        &mut p,
        &path,
        "transcript.record",
        json!({"source_version":sha,"media_id":"m","confirm":true,"words":[
 {"word_id":"a","text":"甲","start_ms":800,"end_ms":1100},{"word_id":"b","text":"乙","start_ms":2000,"end_ms":2300}]}),
    );
    bind(&mut p, &path, "clip_1");
    let plan = SmartPlan {
        before_ms: 4000,
        duration_ms: 3200,
        decisions: vec![SmartDecision {
            clip_id: "clip_1".into(),
            start_ms: 0,
            end_ms: 4000,
            duration_ms: 3200,
            points: vec![(0, 1.25), (4000, 1.25)],
            ..Default::default()
        }],
        ..Default::default()
    };
    super::speed_apply::apply(&mut p, &plan).unwrap();
    expect(&p, 520, 1880, 1480);
    save_project_atomic(&path, &p).unwrap();
    let out = dir.path().join("check.mp4");
    call(&mut p, &path, "render.mp4", json!({"output_path":out}));
    save_project_atomic(&path, &p).unwrap();
    let mut cmd = ffmpeg::make_command(&tools.ffmpeg_bin);
    cmd.args(["-nostdin", "-v", "error", "-i"])
        .arg(&out)
        .args(["-an", "-pix_fmt", "gray", "-f", "rawvideo", "pipe:1"]);
    let y = regression::small_output(cmd).unwrap();
    let frames: Vec<_> = y
        .chunks_exact(320 * 180)
        .enumerate()
        .filter_map(|(i, f)| f.iter().any(|x| *x > 24).then_some(i as u64))
        .collect();
    let first = *frames.first().expect("未检测到包装");
    let last = frames.last().unwrap() + 1;
    assert!(
        first.abs_diff(13) <= 1 && last.abs_diff(47) <= 1,
        "首尾帧 {first}–{last}"
    );
    let mut cmd = ffmpeg::make_command(&tools.ffmpeg_bin);
    cmd.args(["-nostdin", "-v", "error", "-i"])
        .arg(&out)
        .args(["-vn", "-ar", "48000", "-ac", "1", "-f", "f32le", "pipe:1"]);
    let wav = regression::small_output(cmd).unwrap();
    let onset = wav
        .chunks_exact(4)
        .position(|v| f32::from_le_bytes(v.try_into().unwrap()).abs() > 0.01)
        .expect("未听到短音效");
    assert!(onset.abs_diff(1480 * 48) <= 1920, "音效首采样 {onset}");
    eprintln!("Q03 合成片实测：首帧 {first}，结束边界 {last}，音效首采样 {onset}。");
}

#[test]
fn dubbing_identity_bounds_and_locks() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("p.json");
    let mut p = project(dir.path());
    let mut voice = p.audio_clips[0].clone();
    voice.clip_id = "line".into();
    voice.track_id = "a2".into();
    voice.start_ms = 600;
    voice.source_in_ms = 100;
    voice.source_duration_ms = 3000;
    voice.duration_ms = 2000;
    voice.voice_name = Some("甲".into());
    p.audio_clips.push(voice);
    let identity = call(&mut p, &path, "words.source", json!({"media_id":"a2_line"}));
    call(
        &mut p,
        &path,
        "transcript.record",
        json!({"media_id":"a2_line","source_version":identity["source_version"],"confirm":true,"words":[
 {"word_id":"a","text":"明","start_ms":200,"end_ms":300},{"word_id":"b","text":"明","start_ms":1300,"end_ms":1500}]}),
    );
    bind(&mut p, &path, "line");
    expect(&p, 580, 2040, 1680);
    let original = p.clone();
    let bad = json!({"target_type":"audio","target_id":"fx","anchor":p.overlays[0].word_anchor});
    assert_eq!(
        rpc::execute_on_loaded_project("anchor.set", &bad, &mut p, &path)
            .unwrap_err()
            .code,
        "ANCHOR_INVALID"
    );
    assert_eq!(ws::digest(&original).unwrap(), ws::digest(&p).unwrap());
    p.audio_clips[1].voice_name = Some("乙".into());
    super::words::reanchor_linked_items(&mut p).unwrap();
    assert_eq!(p.workspace.guidance.warnings.len(), 2);
    assert_eq!(p.audio_clips[0].start_ms, 1680);
    p = original;
    p.audio_clips[0].locked = true;
    assert!(rpc::execute_on_loaded_project(
        "anchor.detach",
        &json!({"target_type":"audio","target_id":"fx"}),
        &mut p,
        &path
    )
    .is_err());
    p.audio_clips[0].locked = false;
    p.audio_clips[0].track_id = "a3".into();
    assert!(rpc::execute_on_loaded_project("anchor.set", &bad, &mut p, &path).is_err());
}

#[test]
fn labelled_layout_metrics_count_misses_false_avoidance_and_motion() {
    let text = json!({"x":0,"y":7100,"w":6000,"h":900});
    let upper = json!({"x":0,"y":3200,"w":6000,"h":900});
    let report = boxes::evaluate(&json!({"frames":[
       {"frame":0,"truth":[text],"detected":[],"baseline":text,"placed":text},
       {"frame":1,"truth":[text],"detected":[text],"baseline":text,"placed":text},
       {"frame":2,"truth":[],"detected":[upper],"baseline":text,"placed":upper},
       {"frame":4,"truth":[text],"detected":[text],"baseline":text,"placed":upper}
    ]}))
    .unwrap();
    assert_eq!(report["missed_boxes"], 1);
    assert_eq!(report["extra_boxes"], 1);
    assert_eq!(report["false_avoidance_frames"], 1);
    assert_eq!(report["longest_occlusion_frames"], 2);
    assert_eq!(report["position_jumps"], 1);
    assert_eq!(report["coverage"], "sampled");
}

#[test]
fn split_relinks_only_unique_full_word_and_keeps_invalid_pair() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("p.json");
    let mut p = project(d.path());
    register(&mut p, &path, "manual");
    bind(&mut p, &path, "clip_1");
    super::draft::apply_direct_op(
        &mut p,
        "分割",
        EditOp::SplitClip {
            clip_id: "clip_1".into(),
            at_ms: 1400,
        },
    )
    .unwrap();
    let child = p.tracks[0].clips[1].clip_id.clone();
    assert_eq!(
        p.workspace.guidance.warnings[0].reason,
        "ambiguous_instance"
    );
    assert_eq!(p.overlays[0].start_ms, 680);
    assert_eq!(
        p.audio_clips[0]
            .word_anchor
            .as_ref()
            .unwrap()
            .clip_instance_id,
        child
    );
    save_project_atomic(&path, &p).unwrap();
    let mut p = load_project(&path).unwrap();
    call(
        &mut p,
        &path,
        "clip.trim",
        json!({"clip_id":child,"new_start_ms":2080,"new_source_in_ms":2080,"new_duration_ms":1920}),
    );
    assert!(p
        .workspace
        .guidance
        .warnings
        .iter()
        .any(|w| w.target_id == "fx" && w.reason == "word_cut"));
    assert_eq!(p.audio_clips[0].start_ms, 1880);
    super::draft::undo_last(&mut p).unwrap();
    super::draft::undo_last(&mut p).unwrap();
    expect(&p, 680, 2340, 1880);
}
#[test]
fn ignored_results_cannot_move_objects_or_advance_edit_revision() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("p.json");
    let mut p = project(d.path());
    let revision = p.revision;
    let result = call(
        &mut p,
        &path,
        "transcript.record",
        json!({"activate":false,"media_id":"m","source_version":ws::hash(b"fixture"),"words":[
 {"word_id":"w1","text":"甲","start_ms":0,"end_ms":500,"confidence_bp":2000}]}),
    );
    assert_eq!(revision, p.revision);
    assert!(p.workspace.guidance.active.is_empty());
    call(
        &mut p,
        &path,
        "transcript.activate",
        json!({"transcript_revision":result["transcript_revision"]}),
    );
    let words = call(&mut p, &path, "words.list", json!({}));
    assert_eq!(words["projected"][0]["trusted"], false);
    let digest = ws::digest(&p).unwrap();
    let request = json!({"media_id":"m","source_version":ws::hash(b"fixture"),"timing_source":"model_native","confirmed":true,"words":[]});
    assert!(rpc::execute_on_loaded_project("transcript.record", &request, &mut p, &path).is_err());
    assert_eq!(ws::digest(&p).unwrap(), digest);
}
#[test]
fn model_routes_do_not_mutate_project_or_require_a_project_to_list() {
    assert!(super::server::DESKTOP_CAPABILITIES.contains(&"model_hub_v1"));
    for op in ["model.list", "model.status"] {
        let r = super::model_hub::query(op, &json!({"id":"ppocr-v4-det"})).unwrap();
        if op == "model.list" {
            assert_eq!(r["items"].as_array().unwrap().len(), 2)
        } else {
            assert_eq!(r["runtime_accepted"], false);
            assert_eq!(r["background_enabled"], false);
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let mut p = project(dir.path());
    let digest = ws::digest(&p).unwrap();
    for method in [
        "model.download",
        "model.install",
        "model.enable",
        "layout.detect",
        "speech.align",
        "speech.transcribe",
    ] {
        assert!(rpc::execute_on_loaded_project(
            method,
            &json!({"confirm":true,"id":"fixture"}),
            &mut p,
            &dir.path().join("p.json")
        )
        .is_err())
    }
    assert_eq!(ws::digest(&p).unwrap(), digest);
}

#[test]
fn manual_audio_copy_detaches_and_changed_source_cannot_reuse_word_evidence() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("p.json");
    let mut p = project(d.path());
    register(&mut p, &path, "manual");
    bind(&mut p, &path, "clip_1");
    let copy = call(
        &mut p,
        &path,
        "clip.paste",
        json!({"clip_id":"fx","kind":"audio","at_ms":3000}),
    );
    let c = p
        .audio_clips
        .iter()
        .find(|c| c.clip_id == copy["clip_id"])
        .unwrap();
    assert!(c.word_anchor.is_none());
    assert_eq!(c.start_ms, 3000);
    assert_eq!(
        p.audio_clips
            .iter()
            .find(|c| c.clip_id == "fx")
            .unwrap()
            .start_ms,
        1880
    );
    fs::write(&p.source_media[0].path, b"changed").unwrap();
    assert!(call(&mut p, &path, "words.list", json!({}))["projected"]
        .as_array()
        .unwrap()
        .is_empty());
}

#[test]
fn model_version_and_layout_guards_reject_stale_inputs() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("p.json");
    let mut p = project(d.path());
    let before = ws::digest(&p).unwrap();
    let invalid = json!({"media_id":"m","source_version":ws::hash(b"fixture"),"words":[
    {"word_id":"a","text":"甲","start_ms":0,"end_ms":500},{"word_id":"a","text":"乙","start_ms":510,"end_ms":700}]});
    assert!(rpc::execute_on_loaded_project("transcript.record", &invalid, &mut p, &path).is_err());
    assert_eq!(before, ws::digest(&p).unwrap());
    let plan = call(&mut p, &path, "layout.preview", json!({}));
    register(&mut p, &path, "manual");
    let after = ws::digest(&p).unwrap();
    assert!(rpc::execute_on_loaded_project(
        "layout.apply",
        &json!({"confirm":true,"plan":plan["plan"]}),
        &mut p,
        &path
    )
    .is_err());
    assert_eq!(after, ws::digest(&p).unwrap());
}

#[test]
fn replacing_take_even_with_identical_bytes_requires_rebinding() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("p.json");
    let mut p = project(dir.path());
    p.tracks[0].clips[0].cloud_ref = Some(CloudClipRef {
        episode_id: 1,
        draft_id: "draft".into(),
        take_id: "a".into(),
        ..Default::default()
    });
    register(&mut p, &path, "manual");
    bind(&mut p, &path, "clip_1");
    expect(&p, 680, 2340, 1880);
    p.tracks[0].clips[0].cloud_ref.as_mut().unwrap().take_id = "b".into();
    super::words::reanchor_linked_items(&mut p).unwrap();
    assert_eq!(p.workspace.guidance.warnings.len(), 2);
    assert!(p
        .workspace
        .guidance
        .warnings
        .iter()
        .all(|w| w.reason == "stale_transcript"));
    bind(&mut p, &path, "clip_1");
    expect(&p, 680, 2340, 1880);
}
#[test]
fn lock_preserves_subtitle_position_and_invalid_media_rejects_layout() {
    let d = tempfile::tempdir().unwrap();
    let mut p = project(d.path());
    let path = d.path().join("p.json");
    p.overlays.clear();
    p.packaging.subtitle_anchor_lock = Some(true);
    p.subtitles[0].avoid_margin_bp = Some(3600);
    assert_eq!(boxes::plan(&p).unwrap().0, vec![Some(3600)]);
    call(
        &mut p,
        &path,
        "layout.record",
        json!({"source_version":ws::hash(b"fixture"),"clip_id":"clip_1","confirm":true,
        "samples":[{"at_ms":600,"rect":{"x":0,"y":5000,"w":10000,"h":3000}}]}),
    );
    let old = call(&mut p, &path, "layout.preview", json!({}));
    fs::write(&p.source_media[0].path, b"changed").unwrap();
    assert!(rpc::execute_on_loaded_project(
        "layout.apply",
        &json!({"confirm":true,"plan":old["plan"]}),
        &mut p,
        &path
    )
    .is_err());
    assert_eq!(p.subtitles[0].avoid_margin_bp, Some(3600));
}

#[test]
fn audit_nested_dialogue_and_unverified_sources_are_not_anchors() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("p.json");
    let mut p = project(d.path());
    call(
        &mut p,
        &path,
        "transcript.record",
        json!({"media_id":"m","source_version":ws::hash(b"fixture"),"confirm":true,
 "words":[{"word_id":"outer","text":"旁白","start_ms":100,"end_ms":2100},
 {"word_id":"one","text":"甲","start_ms":300,"end_ms":500},
 {"word_id":"two","text":"乙","start_ms":700,"end_ms":900}]}),
    );
    let list = call(&mut p, &path, "words.list", json!({}));
    assert!(list["projected"]
        .as_array()
        .unwrap()
        .iter()
        .all(|v| v["trusted"] == false));
    let transcript = &mut p.workspace.guidance.transcripts[0];
    transcript.timing_source = "model_native".into();
    for w in &mut transcript.words {
        w.overlapping = false;
        w.confidence_bp = Some(9999);
    }
    let r = call(&mut p, &path, "words.list", json!({}));
    assert!(r["projected"]
        .as_array()
        .unwrap()
        .iter()
        .all(|v| v["trusted"] == false));
}
#[test]
fn audit_partial_word_does_not_round_back_into_clip() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("p.json");
    let mut p = project(d.path());
    register(&mut p, &path, "manual");
    bind(&mut p, &path, "clip_1");
    let c = &mut p.tracks[0].clips[0];
    c.speed = 3.;
    c.duration_ms = 766;
    c.source_in_ms = 1;
    super::words::reanchor_linked_items(&mut p).unwrap();
    assert!(
        p.workspace
            .guidance
            .warnings
            .iter()
            .any(|w| w.target_id == "fx" && w.reason == "word_cut"),
        "末词超出原片段 1 ms"
    );
    assert_eq!(p.audio_clips[0].start_ms, 1880);
}
#[test]
fn audit_no_reuse_if_derivative_changed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("p.json");
    let mut p = project(dir.path());
    register(&mut p, &path, "manual");
    bind(&mut p, &path, "clip_1");
    let mut m = p.source_media[0].clone();
    m.media_id = "speed_new".into();
    let derived = dir.path().join("derived.mp4");
    fs::write(&derived, b"fixture").unwrap();
    m.path = derived.display().to_string();
    p.source_media.push(m);
    p.tracks[0].clips[0].media_id = "speed_new".into();
    super::words::derive(
        &mut p,
        "speed_new",
        super::words::Derived {
            parent: "m".into(),
            source_start: 0,
            source_length: 4000,
            duration: 4000,
            points: vec![],
        },
    );
    fs::write(&derived, b"changed").unwrap();
    let r = call(&mut p, &path, "words.list", json!({}));
    assert!(r["projected"].as_array().unwrap().is_empty());
    assert!(r["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|w| w["reason"] == "stale_transcript"));
}
#[test]
fn audit_q04_includes_matched_outliers_even_when_not_reliable() {
    let mut rows = vec![
        json!({"group":"digits","matched":true,"reliable":true,"timing_source":"model_native",
 "start_ms":90,"end_ms":250,"expected_start_ms":100,"expected_end_ms":250});
        20
    ];
    for i in [1, 4] {
        rows[i]["reliable"] = json!(false);
        rows[i]["end_ms"] = json!(700);
    }
    let r = super::speech_timing::evaluate(
        &json!({"groups":["digits"],"min_samples":16,"min_coverage_bp":9000,"labels":rows}),
    )
    .unwrap();
    assert_eq!(r["groups"][0]["coverage_bp"], 9000);
    assert_eq!(r["groups"][0]["end_p95_ms"], 450);
    assert_eq!(r["passed"], false);
}
#[test]
fn audit_mark_ranges_and_manual_clips_are_bounded() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("p.json");
    let mut p = project(d.path());
    p.tracks[0].clips[0].source_in_ms = 500;
    p.tracks[0].clips[0].duration_ms = 2000;
    let input = json!({"clip_id":"clip_1","source_version":ws::hash(b"fixture"),"confirm":true,
 "samples":[{"at_ms":600,"rect":{"x":2000,"y":6700,"w":4200,"h":600}}]});
    call(&mut p, &path, "layout.record", input.clone());
    let before = ws::digest(&p).unwrap();
    for (k, v) in [
        ("start_ms", json!(-1)),
        ("step_ms", json!("200")),
        ("end_ms", json!(3000)),
        ("samples", json!([])),
    ] {
        let mut bad = input.clone();
        bad[k] = v;
        assert!(
            rpc::execute_on_loaded_project("layout.record", &bad, &mut p, &path).is_err(),
            "{k} 不应扩大标注范围"
        );
        assert_eq!(before, ws::digest(&p).unwrap());
    }
}
#[test]
fn audit_scrolling_boxes_do_not_block_all_previously_visited_locations() {
    let dir = tempfile::tempdir().unwrap();
    let mut p = project(dir.path());
    let frames: Vec<_> = (0..6)
        .map(|i| boxes::Sample {
            at_ms: 100 * i,
            face: false,
            rect: super::review::Rect {
                x: 500 + i as u16 * 1300,
                y: 6500,
                w: 1600,
                h: 800,
            },
        })
        .collect();
    boxes::record(&mut p, "clip_1", frames, 100, "manual", (0, 600)).unwrap();
    let blocked = boxes::obstacles(&p, &p.tracks[0].clips[0], 510, 590);
    assert!(!blocked.is_empty());
    assert!(blocked.iter().all(|r| r[0] > 500), "滚动文字已经离开左侧");
}
#[test]
fn audit_anchored_label_does_not_follow_unrelated_subtitle_text() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("p.json");
    let mut p = project(d.path());
    register(&mut p, &path, "manual");
    bind(&mut p, &path, "clip_1");
    p.overlays[0].text = p.subtitles[0].text.clone();
    let before = p.overlays[0].text.clone();
    super::draft::apply_direct_op(
        &mut p,
        "修改同文字幕",
        EditOp::ReplaceSubtitleText {
            cue_id: "sub".into(),
            new_text: "其他台词".into(),
            role: None,
        },
    )
    .unwrap();
    assert_eq!(p.overlays[0].text, before);
}
#[test]
fn audit_layout_counts_optimal_matches_regardless_of_truth_order() {
    let a = json!({"x":2200,"y":500,"w":3000,"h":500});
    let b = json!({"x":1400,"y":500,"w":3000,"h":500});
    let c = json!({"x":3200,"y":500,"w":3000,"h":500});
    let r = boxes::evaluate(
        &json!({"frames":[{"frame":1,"truth":[a,b],"detected":[a,c],"baseline":a,"placed":a}]}),
    )
    .unwrap();
    assert_eq!(r["missed_boxes"], 0);
    assert_eq!(r["extra_boxes"], 0);
}

fn interior_cut() -> SmartPlan {
    SmartPlan {
        before_ms: 4000,
        duration_ms: 3000,
        trim_aggressiveness: "aggressive".into(),
        removals: vec![super::smart_polish::Removal {
            start_ms: 1000,
            end_ms: 2000,
            reason: "测试".into(),
        }],
        decisions: vec![(0, 1000), (2000, 4000)]
            .into_iter()
            .map(|(s, e)| SmartDecision {
                clip_id: "clip_1".into(),
                start_ms: s,
                end_ms: e,
                duration_ms: e - s,
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }
}
#[test]
fn audit_existing_removal_guard_respects_confirmed_boundaries_without_subtitles() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("p.json");
    let mut p = project(dir.path());
    p.subtitles.clear();
    register(&mut p, &path, "manual");
    let before = ws::digest(&p).unwrap();
    let outcome = super::speed_apply::apply(&mut p, &interior_cut());
    assert_eq!(outcome.unwrap_err().code, "SPEECH_PROTECTED");
    assert_eq!(before, ws::digest(&p).unwrap());
}
#[test]
fn audit_separated_dialogue_split_keeps_the_speaking_instance() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("p.json");
    let mut p = project(dir.path());
    p.subtitles.clear();
    let mut dub = p.audio_clips[0].clone();
    dub.clip_id = "dub".into();
    dub.track_id = "a2".into();
    dub.stem_origin = Some("separated".into());
    dub.duration_ms = 4000;
    dub.source_duration_ms = 4000;
    p.audio_clips.push(dub);
    let version =
        call(&mut p, &path, "words.source", json!({"media_id":"a2_dub"}))["source_version"].clone();
    call(
        &mut p,
        &path,
        "transcript.record",
        json!({"media_id":"a2_dub","source_version":version,"confirm":true,
    "words":[{"word_id":"a","text":"李","start_ms":2200,"end_ms":2500},{"word_id":"b","text":"明","start_ms":2700,"end_ms":2900}]}),
    );
    bind(&mut p, &path, "dub");
    push_project_snapshot(&mut p, "人工标注后分割独立对白");
    super::speed_apply::apply(&mut p, &interior_cut()).unwrap();
    expect(&p, 1080, 1940, 1580);
    assert_ne!(
        p.audio_clips
            .iter()
            .find(|v| v.clip_id == "fx")
            .unwrap()
            .word_anchor
            .as_ref()
            .unwrap()
            .clip_instance_id,
        "dub"
    );
    save_project_atomic(&path, &p).unwrap();
    let mut reloaded = load_project(&path).unwrap();
    super::draft::undo_last(&mut reloaded).unwrap();
    expect(&reloaded, 2080, 2940, 2580);
}
#[test]
fn audit_manual_deletion_requires_bound_target() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("p.json");
    let mut p = project(dir.path());
    let before = ws::digest(&p).unwrap();
    for (kind, id) in [("overlay", "ov"), ("audio", "fx")] {
        assert!(rpc::execute_on_loaded_project(
            "anchor.remove",
            &json!({"target_type":kind,"target_id":id,"confirm":true}),
            &mut p,
            &path
        )
        .is_err());
    }
    assert_eq!(before, ws::digest(&p).unwrap());
}

#[test]
fn audit_tokenizer_can_backtrack_ambiguous_names_and_keep_fullwidth_digits() {
    let vocab = ["_", "林小", "林", "小明", "1", "2", "▁hi", "hi"].map(str::to_string);
    assert_eq!(
        super::speech_timing::tokenize("林小明 １２ hi", &vocab).unwrap(),
        vec![2, 3, 4, 5, 6]
    );
    assert!(super::speech_timing::tokenize("林小明 未登记", &vocab).is_err());
}
#[test]
fn audit_ctc_retains_heard_word_times_when_script_and_audio_differ() {
    let vocab = ["_", "李", "理", "明", "１", "一"].map(str::to_string);
    let mut logits = vec![];
    for index in [0, 1, 1, 0, 3, 0, 4, 0] {
        for i in 0..vocab.len() {
            logits.push(if i == index { 5. } else { -5. });
        }
    }
    let (_, r) =
        super::speech_timing::decode(&logits, &vocab, Some(&[2, 3, 5]), 1000, 1480, 60).unwrap();
    assert_eq!(r["heard_words"][0]["text"], "李");
    assert_eq!(r["heard_words"][0]["start_ms"], 1060);
    assert_eq!(r["heard_words"][0]["end_ms"], 1180);
    assert_eq!(r["differences"][0]["kind"], "substitution_review");
    assert_eq!(r["differences"][1]["kind"], "normalized");
    assert_eq!(r["calibrated"], false);
}
#[test]
fn audit_legacy_layout_and_unused_sources_do_not_break_enabled_clip() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("p.json");
    let mut p = project(d.path());
    let mut old = p.source_media[0].clone();
    old.media_id = "old".into();
    old.path = d.path().join("offline.mp4").display().to_string();
    p.source_media.push(old);
    p.overlays.clear();
    let legacy = json!({"media_id":"old","source_version":ws::hash(b"fixture"),"transform":"1280x720-0-false","start_ms":0,"end_ms":2000,"rect":{"x":0,"y":6000,"w":9000,"h":3000},"kind":"sign","samples":3,"backend":"manual"});
    p.workspace
        .guidance
        .obstacles
        .push(serde_json::from_value(legacy).unwrap());
    let result = call(&mut p, &path, "layout.preview", json!({}));
    assert!(result["margins_bp"][0].is_null());
}

#[test]
fn audit_legacy_undocumented_audio_length_keeps_known_short_effect_window() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("p.json");
    let mut p = project(dir.path());
    p.audio_clips[0].source_duration_ms = 0;
    register(&mut p, &path, "manual");
    bind(&mut p, &path, "clip_1");
    expect(&p, 680, 2340, 1880);
}
#[test]
fn audit_motion_range_outside_visible_clip_is_rejected_for_manual_timestamps() {
    let dir = tempfile::tempdir().unwrap();
    let mut p = project(dir.path());
    let path = dir.path().join("p.json");
    p.tracks[0].clips[0].source_in_ms = 500;
    p.tracks[0].clips[0].duration_ms = 2000;
    let old = ws::digest(&p).unwrap();
    let request = json!({"source_version":ws::hash(b"fixture"),"media_id":"m","clip_id":"clip_1","start_ms":200,"end_ms":1300,
    "words":[{"word_id":"x","text":"甲","start_ms":300,"end_ms":400}],"confirm":true});
    assert!(rpc::execute_on_loaded_project("transcript.record", &request, &mut p, &path).is_err());
    assert_eq!(ws::digest(&p).unwrap(), old);
}
#[test]
fn audit_mirror_change_requires_reposition_review_instead_of_clearing_margin() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("p.json");
    let mut p = project(dir.path());
    p.overlays.clear();
    call(
        &mut p,
        &path,
        "layout.record",
        json!({"clip_id":"clip_1","source_version":ws::hash(b"fixture"),"confirm":true,
 "samples":[{"at_ms":800,"rect":{"x":300,"y":7000,"w":9500,"h":2900}}]}),
    );
    let plan = call(&mut p, &path, "layout.preview", json!({}));
    call(
        &mut p,
        &path,
        "layout.apply",
        json!({"plan":plan["plan"],"confirm":true}),
    );
    let margin = p.subtitles[0].avoid_margin_bp.unwrap();
    p.tracks[0].clips[0].flip_horizontal = true;
    let plan = call(&mut p, &path, "layout.preview", json!({}));
    assert_eq!(plan["margins_bp"][0], margin);
    assert!(!plan["warnings"].as_array().unwrap().is_empty());
}
