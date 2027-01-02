//! 只使用临时字节、合成双声道信号、人工时间与矩形。不读取模型或真实曲库。
use super::{
    beat_evidence as beat, dialogue_finish as noise, library_tags as tags, model::*, rpc,
    sound_library as lib, workspace as ws,
};
use serde_json::{json, Value};
use std::{fs, path::Path};

fn call(p: &mut ProjectFile, path: &Path, m: &str, a: Value) -> Value {
    rpc::execute_on_loaded_project(m, &a, p, path).unwrap()
}
fn apply(p: &mut ProjectFile, path: &Path, m: &str, mut args: Value) -> Value {
    let before = json!(p);
    let preview = call(p, path, m, args.clone());
    assert_eq!(before, json!(p), "预览不写入");
    assert_ne!(preview["blocked"], true, "{preview}");
    args["plan"] = preview["plan"].clone();
    args["confirm"] = json!(true);
    call(p, path, m, args)
}
fn local(dir: &Path, id: &str) -> ProjectFile {
    let path = dir.join(format!("{id}.mp4"));
    fs::write(&path, id).unwrap();
    let mut p = init_project_from_media(
        None,
        MediaAsset {
            media_id: "sample".into(),
            size_bytes: id.len() as u64,
            sha256_prefix: ws::hash(id.as_bytes()),
            duration_ms: 40000,
            width: 1280,
            height: 720,
            fps: 25.,
            has_audio: false,
            source_clock: None,
            preview: None,
            path: path.display().to_string(),
        },
    );
    p.project_id = id.into();
    p
}
fn audio(path: &Path, track: &str, id: &str, ms: u64) -> AudioClip {
    serde_json::from_value(json!({"clip_id":id,"path":path,"track_id":track,"label":"标注","start_ms":0,"duration_ms":ms,"source_duration_ms":ms})).unwrap()
}
fn signal() -> Vec<[f32; 2]> {
    let mut seed = 317u32;
    (0..96000)
        .map(|i| {
            let t = i as f32 / 48000.;
            let mut noise = || {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                ((seed >> 16) as f32 / 32768. - 1.) * 0.009
            };
            let dry = if (0.3..0.72).contains(&t) {
                0.09 * (2. * std::f32::consts::PI * 330. * t).sin()
            } else if (1.52..1.8).contains(&t) {
                0.015 * (2. * std::f32::consts::PI * 240. * t).sin()
            } else {
                0.
            };
            let hit = if i == 41000 {
                0.85
            } else if i == 63000 {
                -0.77
            } else {
                0.
            };
            [dry + noise() + hit, dry + noise() - hit * 0.5]
        })
        .collect()
}
fn setup() -> Value {
    json!({"backend":"auto","preset":"gentle_denoise","reviewer":"人工样本","windows":[{"track_id":"a2","clip_id":"voice","start_ms":160,"end_ms":1800,"reason":"人工对白窗","protect":[[1520,1800]]}]})
}
#[test]
fn no_inference_and_no_implicit_fallback() {
    let d = tempfile::tempdir().unwrap();
    let mut p = local(d.path(), "dry");
    let path = d.path().join("p.json");
    assert!(json!(p.audio_mix).get("denoise_backend").is_none());
    let old = json!(p);
    let err = rpc::execute_on_loaded_project(
        "audio.denoise",
        &json!({"backend":"ai","preset":"cinema_vocal","confirm":true,"authorized":true}),
        &mut p,
        &path,
    )
    .unwrap_err();
    assert_eq!(err.code, "MODEL_AUTHORIZATION_REQUIRED");
    assert_eq!(old, json!(p));
    let off = apply(
        &mut p,
        &path,
        "audio.denoise",
        json!({"backend":"ai","preset":"off"}),
    );
    assert_eq!(off["backend"], "off");
    assert_eq!(noise::chain(&p.audio_mix, "a2", "voice", 0, 1000, "t"), "");
    super::draft::undo_last(&mut p).unwrap();
    assert_eq!(p.audio_mix.denoise_backend, None);
}
#[test]
fn stereo_protected_windows_measured_delay_and_cut_guards() {
    let d = tempfile::tempdir().unwrap();
    let file = d.path().join("dry.wav");
    let path = d.path().join("p.json");
    let data = signal();
    super::audio_finish::write_f32_stereo_wav(&file, &data, 48000).unwrap();
    let mut p = local(d.path(), "stereo");
    p.audio_clips.push(audio(&file, "a2", "voice", 2000));
    let result = apply(&mut p, &path, "audio.denoise", setup());
    assert_eq!(result["backend"], "ffmpeg");
    let cmp = call(
        &mut p,
        &path,
        "audio.compare",
        json!({"window":0,"listen":true}),
    );
    assert_eq!(cmp["current"]["samples"], 1640 * 48);
    assert_eq!(cmp["current"]["clipped_samples"], 0);
    assert!(cmp["current"]["side_db"].as_f64().unwrap() > -60.);
    assert!(cmp["current"]["lufs"].is_number());
    assert_eq!(cmp["audio"].as_array().unwrap().len(), 2);
    let tools = super::ffmpeg::resolve_ffmpeg_tools().unwrap();
    let filter = noise::chain(&p.audio_mix, "a2", "voice", 0, 2000, "test");
    let mut cmd = super::ffmpeg::make_command(&tools.ffmpeg_bin);
    cmd.args(["-nostdin", "-v", "error", "-i"])
        .arg(&file)
        .args([
            "-filter_complex",
            &format!("[0:a]anull{filter}[out]"),
            "-map",
            "[out]",
            "-f",
            "f32le",
            "pipe:1",
        ]);
    let out = super::regression::small_output(cmd).unwrap();
    assert_eq!(out.len(), data.len() * 8);
    let read = |i: usize| f32::from_le_bytes(out[i * 8..i * 8 + 4].try_into().unwrap());
    let windows = &result["processed_source_ranges"][0];
    assert_eq!(windows[0][0], 195);
    for i in 0..data.len() {
        let wet = windows.as_array().unwrap().iter().any(|r| {
            (r[0].as_u64().unwrap() * 48..r[1].as_u64().unwrap() * 48).contains(&(i as u64))
        });
        if !wet {
            assert_eq!(read(i), data[i][0], "保护区样本 {i}")
        }
    }
    for i in [41000, 63000, 76000, 85000] {
        assert_eq!(read(i), data[i][0])
    }
    assert!((12000..36000).any(|i| (read(i) - data[i][0]).abs() > 0.0001));
    assert_eq!(
        noise::chain(&p.audio_mix, "a3", "voice", 0, 2000, "bgm"),
        ""
    );
    let changed = call(&mut p, &path, "audio.denoise", setup());
    fs::write(&file, b"new").unwrap();
    assert!(noise::validate(&p).is_err());
    assert!(rpc::execute_on_loaded_project(
        "audio.denoise",
        &json!({"backend":"auto","preset":"gentle_denoise","confirm":true,"plan":changed["plan"]}),
        &mut p,
        &path
    )
    .is_err());
}
#[test]
fn q05_audio_only_render_and_stems() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    let path = dir.join("p.json");
    let file = dir.join("dry.wav");
    let mut p = super::phase_one::init(dir);
    p.overlays.clear();
    assert!(!p.source_media[0].has_audio);
    super::audio_finish::write_f32_stereo_wav(&file, &signal(), 48000).unwrap();
    p.audio_clips.push(audio(&file, "a2", "voice", 2000));
    p.audio_mix.music_duck = false;
    save_project_atomic(&path, &p).unwrap();
    let before = dir.join("before.mp4");
    let after = dir.join("after.mp4");
    call(&mut p, &path, "render.mp4", json!({"output_path":before}));
    save_project_atomic(&path, &p).unwrap();
    apply(&mut p, &path, "audio.denoise", setup());
    save_project_atomic(&path, &p).unwrap();
    p = load_project(&path).unwrap();
    assert_eq!(p.audio_mix.denoise_windows.len(), 1);
    let mut cache = super::stems::PreviewAudio::default();
    let dubs = cache.prepare_dubs(&p, dir).unwrap();
    assert!(dubs["voice"].is_file());
    let preview = super::render_store::preview(&p, &path, None).unwrap();
    call(&mut p, &path, "render.mp4", json!({"output_path":after}));
    save_project_atomic(&path, &p).unwrap();
    assert_eq!(
        super::delivery::fingerprint(&preview).unwrap(),
        super::delivery::fingerprint(&after).unwrap()
    );
    let report = call(
        &mut p,
        &path,
        "qc.diff_regression",
        json!({"before":before,"after":after,"expect":{"visual":[],"audio":[{"before_range":[0,2000],"after_range":[0,2000],"reason":"切窗降噪及整体响度归一"}]}}),
    );
    assert_eq!(report["status"], "passed", "{report}");
    let zip = dir.join("tracks.zip");
    call(
        &mut p,
        &path,
        "export.stems",
        json!({"output_path":zip,"format":"wav"}),
    );
    save_project_atomic(&path, &p).unwrap();
    assert!(zip.is_file());
    assert_eq!(super::joint_qc::packages(&p)["stems"]["status"], "pending");
    let raw = fs::read(&zip).unwrap();
    let stem = &p
        .last_stems_export
        .as_ref()
        .unwrap()
        .stems
        .iter()
        .find(|s| s.filename.contains("A2"))
        .unwrap();
    let pos = raw
        .windows(stem.filename.len())
        .position(|slice| slice == stem.filename.as_bytes())
        .unwrap()
        + stem.filename.len();
    let bytes = &raw[pos..pos + stem.size_bytes as usize];
    assert_eq!(ws::hash(bytes), stem.sha256);
    assert_eq!(
        ws::hash(bytes),
        super::delivery::fingerprint(&dubs["voice"]).unwrap(),
        "A2 预览与分轨的 WAV 不同"
    );
    let tools = super::ffmpeg::resolve_ffmpeg_tools().unwrap();
    let mut cmd = super::ffmpeg::make_command(&tools.ffmpeg_bin);
    cmd.args(["-nostdin", "-v", "error", "-i"])
        .arg(&after)
        .args(["-vn", "-ar", "48000", "-ac", "2", "-f", "f32le", "pipe:1"]);
    let pcm = super::regression::small_output(cmd).unwrap();
    for i in [41000usize, 63000] {
        let peak = (i - 128..=i + 128)
            .max_by_key(|k| {
                (f32::from_le_bytes(pcm[k * 8..k * 8 + 4].try_into().unwrap()).abs() * 100000.)
                    as i32
            })
            .unwrap();
        assert!(peak.abs_diff(i) <= 2, "瞬态时刻 {i} → {peak}");
    }
}
#[test]
fn beat_labels_score_individually_and_map_once() {
    let d = tempfile::tempdir().unwrap();
    let mut p = local(d.path(), "tempo");
    let path = d.path().join("p.json");
    let mut a = audio(&d.path().join("tempo.mp4"), "a3", "theme", 20000);
    a.speed = 1.25;
    a.source_in_ms = 1000;
    a.source_duration_ms = 40000;
    a.start_ms = 500;
    p.audio_clips.push(a);
    let grid = json!({"clip_id":"theme","beats_ms":[500,1000,1500,2000,2450,2850,3250,3700],"downbeats_ms":[1000,2850],"reviewer":"人工节拍"});
    let out = apply(&mut p, &path, "beat.record", grid.clone());
    assert_eq!(out["projection"]["beats_ms"][0], 500);
    assert_eq!(out["projection"]["beats_ms"][1], 900);
    assert_eq!(out["projection"]["downbeats_ms"], json!([500, 1980]));
    p.audio_clips[0].start_ms += 500;
    assert_eq!(beat::query(&p).unwrap()["beats_ms"][0], 1000);
    let mut uncertain = grid;
    uncertain["ambiguous"] = json!(true);
    apply(&mut p, &path, "beat.record", uncertain);
    assert_eq!(beat::query(&p).unwrap()["safe_ms"], json!([]));
    let split = call(
        &mut p,
        &path,
        "rhythm.plan",
        json!({"mode":"beat_cuts","pace":"fast"}),
    );
    assert_eq!(split["split_count"], 0);
    let reference: Vec<_> = (0..64).map(|k| 500 * k).collect();
    let test=beat::evaluate(&json!({"reference":{"beats_ms":reference,"downbeats_ms":[0,2000]},"observed":{"beats_ms":[60,65,425,995,1500],"downbeats_ms":[80,2000]},"actual_ms":[50,490]})).unwrap();
    assert_eq!(test["beats_ms"]["matched"], 3);
    assert_eq!(test["beats_ms"]["false_positives"], 2);
    assert_eq!(test["beats_ms"]["missed"], 61);
    assert_eq!(test["downbeats_ms"]["matched"], 1);
    assert_eq!(test["landing"]["matched"], 2);
    assert!(beat::ambiguous(&[120., 60., 240.].map(|bpm| {
        TempoCandidate {
            bpm,
            t0_s: 0.,
            mean_error_ms: 1.,
            confidence: 0.9,
        }
    })));
}
#[test]
fn template_real_fonts_motion_locks_and_undo() {
    for (width, height) in [(720, 1280), (1280, 720)] {
        let d = tempfile::tempdir().unwrap();
        let mut p = super::phase_one::init(d.path());
        p.overlays.truncate(1);
        p.width = width;
        p.height = height;
        let path = d.path().join("p.json");
        let a = json!({"ids":["first"],"fields":{"text":"陆遥 Rui","title_font":"serif_bold","animation":"slide_left","enter_ms":180,"exit_ms":150,"outline":2.,"shadow":1.},"manual":true,"lock":["text","title_font"],"avoid":true});
        let report = apply(&mut p, &path, "template.apply", a);
        let row = &report["layout"]["rows"][0];
        assert_eq!(row["motion"]["fade_in_ms"], 180.);
        assert_eq!(row["samples"][0]["alpha"], 0.);
        assert_eq!(row["samples"][1]["alpha"], 1.);
        assert!(row["samples"][2]["alpha"].as_f64().unwrap() < 0.01);
        let pos = &row["samples"][1]["box"];
        let hit = call(
            &mut p,
            &path,
            "template.inspect",
            json!({"at_ms":750,"x":pos[0],"y":pos[1]}),
        );
        assert_eq!(hit["selected"], "first");
        let other = call(
            &mut p,
            &path,
            "template.apply",
            json!({"ids":["first"],"fields":{"text":"覆盖","title_font":"sans","pack_code":"gufeng_ink"}}),
        );
        assert_eq!(other["kept"].as_array().unwrap().len(), 2);
        assert_eq!(other["changes"][0]["after"]["text"], "陆遥 Rui");
        save_project_atomic(&path, &p).unwrap();
        let mut p = load_project(&path).unwrap();
        super::draft::undo_last(&mut p).unwrap();
        assert_eq!(p.overlays[0].text, "Test");
        assert!(p.workspace.sound_style.manual.is_empty());
    }
}

#[test]
fn tags_survive_rescan_stale_probe_move_and_undo() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path();
    let music = root.join("clips");
    fs::create_dir(&music).unwrap();
    let path = music.join("piano_lively.wav");
    super::audio_finish::write_f32_stereo_wav(&path, &signal(), 48000).unwrap();
    let (_, idx) = lib::add_root_at(
        root,
        music.to_str().unwrap(),
        lib::LibraryRootPolicy::AutoAndManual,
        None,
    )
    .unwrap();
    let mut e = idx
        .entries
        .iter()
        .find(|e| e.title.contains("piano"))
        .unwrap()
        .clone();
    e.probed = true;
    e.probe_version = lib::CURRENT_PROBE_VERSION;
    e.probe_mtime_ms = e.mtime_ms;
    e.probe_size_bytes = e.size_bytes;
    e.duration_ms = 2000;
    e.bpm = Some(115.);
    e.loop_end_ms = 1760;
    lib::persist_probed_entries_at(root, &[e.clone()]).unwrap();
    let samples = tags::handle(root, &json!({"bank_id":e.bank_id,"action":"sample"})).unwrap();
    assert_eq!(samples["samples"][0]["range"], json!([0, 2000]));
    assert_eq!(samples["samples"][0]["count"], 32000);
    let sha = super::delivery::fingerprint(&path).unwrap();
    let save = |mut v: Value| {
        v["bank_id"] = json!(e.bank_id);
        let preview = tags::handle(root, &v).unwrap();
        v["plan"] = preview["plan"].clone();
        v["confirm"] = json!(true);
        tags::handle(root, &v).unwrap()
    };
    save(
        json!({"action":"suggestions","evidence":{"sha256":sha,"origin":"imported","encoder_version":"fixture","vocabulary_version":"fixture","preprocess_version":"fixture","license":"synthetic","covered":[[0,2000]],"relative_scores":{"warm":0.8,"lively":0.7},"suggestions":{"mood_tags":["warm","lively"]}}}),
    );
    let edit = save(
        json!({"action":"edit","include":{"mood_tags":["warm"]},"exclude":{"mood_tags":["lively"],"instruments":["piano"]},"reviewer":"甲","reason":"实听样本"}),
    );
    assert_eq!(edit["agreement"], 0.5);
    assert!(tags::handle(
        root,
        &json!({"bank_id":e.bank_id,"expected_version":0,"action":"edit","include":{},
        "reviewer":"乙","reason":"过期编辑"})
    )
    .is_err());
    let again = lib::rescan_library_at(root).unwrap();
    let current = &again.entries[e.bank_id];
    assert!(current.probed);
    assert_eq!(current.loop_end_ms, 1760);
    assert_eq!(current.bpm, Some(115.));
    assert!(!current.mood_tags.contains(&"lively".to_string()));
    assert!(current.mood_tags.contains(&"warm".to_string()));
    let extra = save(
        json!({"action":"edit","include":{"instruments":["strings"]},"reviewer":"甲","reason":"补充乐器"}),
    );
    assert_eq!(extra["manual"]["exclude"]["mood_tags"], json!(["lively"]));
    assert_eq!(extra["manual"]["include"]["mood_tags"], json!(["warm"]));
    save(json!({"action":"beats","beats_ms":[0,500,1000,1500],"reviewer":"甲"}));
    let view = lib::load_index_at(root);
    assert_eq!(view.entries[e.bank_id].bpm, Some(120.));
    lib::persist_probed_entries_at(root, &[view.entries[e.bank_id].clone()]).unwrap();
    let mut late = e.clone();
    late.probed = false;
    late.probe_version = 0;
    late.loop_end_ms = 0;
    lib::persist_probed_entries_at(root, &[late]).unwrap();
    let disk = lib::raw_index_at(root);
    assert_eq!(disk.entries[e.bank_id].bpm, Some(115.));
    assert_eq!(disk.entries[e.bank_id].loop_end_ms, 1760);
    let mut stale = e.clone();
    stale.mtime_ms += 1;
    stale.loop_end_ms = 0;
    lib::persist_probed_entries_at(root, &[stale]).unwrap();
    assert_eq!(
        lib::load_index_at(root).entries[e.bank_id].loop_end_ms,
        1760
    );
    let old = tags::handle(root, &json!({"bank_id":e.bank_id,"action":"undo"})).unwrap();
    save(
        json!({"action":"edit","exclude":{"mood_tags":["warm"]},"reviewer":"乙","reason":"重新核对"}),
    );
    assert!(tags::handle(
        root,
        &json!({"bank_id":e.bank_id,"action":"undo","plan":old["plan"],"confirm":true})
    )
    .is_err());
    save(json!({"action":"undo"}));
    fs::rename(&path, music.join("renamed.wav")).unwrap();
    let moved = lib::rescan_library_at(root).unwrap();
    let newest = moved
        .entries
        .iter()
        .find(|e| e.online && e.path.ends_with("renamed.wav"))
        .unwrap();
    assert!(newest.mood_tags.contains(&"warm".to_string()));
    assert!(!newest.mood_tags.contains(&"lively".to_string()));
    assert_eq!(tags::windows(360000).len(), 6);
    assert!(tags::windows(360000).iter().all(|[a, b]| b - a == 10000));
}
#[test]
fn fixed_narrative_is_order_independent_scoped_and_conflict_safe() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    let cue = dir.join("noise.wav");
    fs::write(&cue, b"noise").unwrap();
    let mut eps = vec![];
    for n in 1..=3 {
        let id = format!("local{n}");
        let file = dir.join(format!("{n}.json"));
        let mut p = local(dir, &id);
        p.audio_clips.push(audio(&cue, "a3", "music", 1000));
        save_project_atomic(&file, &p).unwrap();
        eps.push(json!({"episode_id":id,"number":n,"path":file,"facts":{"clip_1":{"characters":["陆遥"],"location":"大厅"}},"role_ids":{"陆遥":"cast-A"}}));
    }
    let rule = |scope: &str, code: &str, locked: bool| {
        json!({"scope":scope,"field":"pack_code","episode_id":"local2","value":code,
    "confirmed":true,"locked":locked,"source":"manual","reason":"审定","version":1})
    };
    let mut args = json!({"series_key":"season","local_series_id":"work","episodes":eps,"selected":["local2"],
    "rules":[rule("series","gufeng_ink",false),rule("episode","modern_urban",false)]});
    let file = dir.join("2.json");
    let mut p = load_project(&file).unwrap();
    let original = call(&mut p, &file, "series.inspect", args.clone());
    args["episodes"].as_array_mut().unwrap().reverse();
    let reverse = call(&mut p, &file, "series.inspect", args.clone());
    assert_eq!(original, reverse);
    assert_eq!(original["drafts"].as_array().unwrap().len(), 1);
    assert_eq!(
        original["episodes"][0]["shots"][0]["first"],
        json!(["陆遥"])
    );
    assert_eq!(original["episodes"][1]["shots"][0]["show_location"], false);
    assert_eq!(original["episodes"][2]["shots"][0]["show_location"], true);
    let parallel: Vec<_> = (0..3)
        .map(|_| {
            let path = file.clone();
            let same = args.clone();
            std::thread::spawn(move || {
                super::series::inspect(&load_project(&path).unwrap(), &path, &same).unwrap()
            })
        })
        .collect();
    for thread in parallel {
        assert_eq!(thread.join().unwrap(), original)
    }
    let mut alternate = args.clone();
    alternate["local_series_id"] = json!("other");
    assert_ne!(
        call(&mut p, &file, "series.inspect", alternate)["scope"],
        original["scope"]
    );
    let mut conflict = args.clone();
    conflict["rules"]
        .as_array_mut()
        .unwrap()
        .push(rule("episode", "gufeng_ink", false));
    let blocked = call(&mut p, &file, "series.plan", conflict.clone());
    assert_eq!(blocked["blocked"], true);
    conflict["plan"] = blocked["plan"].clone();
    conflict["confirm"] = json!(true);
    assert!(rpc::execute_on_loaded_project("series.plan", &conflict, &mut p, &file).is_err());
    args["rules"][0]["locked"] = json!(true);
    apply(&mut p, &file, "series.plan", args.clone());
    assert_eq!(p.packaging.pack_code, "gufeng_ink");
    assert!(super::series::introduced(&p, "陆遥"));
    assert!(super::series::cooling(&p, &cue));
    assert!(super::series::avoid_location(&p, "大厅", 200));
    let rev = p.revision;
    apply(&mut p, &file, "series.plan", args);
    assert_eq!(p.revision, rev);
    assert_eq!(
        load_project(&dir.join("1.json"))
            .unwrap()
            .workspace
            .sound_style
            .series,
        None
    );
    super::draft::undo_last(&mut p).unwrap();
    assert!(p.workspace.sound_style.series.is_none());
}

#[test]
fn current_neighbor_requires_matching_plan_seal_and_audition() {
    let temp = tempfile::tempdir().unwrap();
    let mut setup = vec![];
    let mut episodes = vec![];
    for n in [1, 2] {
        let dir = temp.path().join(n.to_string());
        fs::create_dir(&dir).unwrap();
        let path = dir.join("p.json");
        let mut p = super::phase_one::init(&dir);
        p.overlays.clear();
        p.project_id = format!("unit{n}");
        episodes.push(json!({"number":n,"path":path,"episode_id":p.project_id}));
        save_project_atomic(&path, &p).unwrap();
        setup.push((path, p));
    }
    let args = json!({"series_key":"x","local_series_id":"scope1","episodes":episodes,"selected":["unit1","unit2"],"rules":[]});
    let mut versions = vec![];
    for n in [1, 0] {
        let (path, p) = &mut setup[n];
        apply(p, path, "series.plan", args.clone());
        save_project_atomic(path, p).unwrap();
        let out = path.with_extension("mp4");
        call(p, path, "render.mp4", json!({"output_path":out}));
        save_project_atomic(path, p).unwrap();
        let mut receipt = json!(p.last_delivery);
        // 只模拟签收凭据，不能据此声称完成真人试听。
        for field in [
            "technical_passed",
            "av_passed",
            "music_passed",
            "audition_passed",
        ] {
            receipt[field] = json!(true)
        }
        p.last_delivery = Some(serde_json::from_value(receipt).unwrap());
        super::music_audit::record_fixture_mix(&p);
        versions.push(call(p, path, "version.seal", json!({})));
        save_project_atomic(path, p).unwrap();
    }
    let proof = json!({"adjacent":[{"project_path":setup[1].0,"version_id":versions[0]["id"]}]});
    assert_eq!(
        super::series::adjacent(&setup[0].1, &proof).unwrap()["status"],
        "verified"
    );
    assert!(super::series::adjacent(&setup[0].1, &json!({"standalone":true})).is_err());
    let mut retimed = setup[1].1.clone();
    let music_file = temp.path().join("changed.wav");
    fs::write(&music_file, b"synthetic").unwrap();
    retimed
        .audio_clips
        .push(audio(&music_file, "a3", "music", 1000));
    assert!(super::series::issues(&retimed)
        .iter()
        .any(|i| i["code"] == "series_music_stale"));
    let (path, p) = &mut setup[1];
    let mut r = json!(p.last_delivery);
    r["audition_passed"] = json!(false);
    p.last_delivery = Some(serde_json::from_value(r).unwrap());
    save_project_atomic(path, p).unwrap();
    assert!(super::series::adjacent(&setup[0].1, &proof).is_err());
}
#[test]
fn emphasis_repeated_words_and_face_intersection() {
    let dir = tempfile::tempdir().unwrap();
    let mut p = super::phase_one::init(dir.path());
    p.width = 1280;
    p.height = 720;
    p.overlays.truncate(1);
    let path = dir.path().join("p.json");
    let cue:SubtitleCue=serde_json::from_value(json!({"start_ms":0,"end_ms":1200,"cue_id":"x","text":"快快","role":"dialogue",
    "words":[{"clip_instance_id":"c","text":"快","start_ms":100,"end_ms":310,"timing_source":"manual","trusted":true},
        {"clip_instance_id":"c","text":"快","start_ms":700,"end_ms":980,"timing_source":"manual","trusted":true}]})).unwrap();
    p.packaging.theme_overrides.emphasis_color = Some("#FC0031".into());
    let layers = super::artwork::subtitle_layers(&super::styles::Frame::from(&p), &cue).unwrap();
    assert_eq!(layers.len(), 5);
    assert_eq!((layers[1].start_ms, layers[3].start_ms), (100, 700));
    assert!(layers[1].image.data != layers[3].image.data);
    assert!(layers[0].image.data == layers[4].image.data);
    let id = p.tracks[0].clips[0].clip_id.clone();
    let samples = (0..6)
        .map(|i| super::hard_sub_detect::Sample {
            at_ms: i * 250,
            face: true,
            rect: super::review::Rect {
                x: 0,
                y: 0,
                w: 4900,
                h: 5000,
            },
        })
        .collect();
    super::hard_sub_detect::record(&mut p, &id, samples, 250, "manual", (0, 1500)).unwrap();
    let preview = call(
        &mut p,
        &path,
        "template.apply",
        json!({"fields":{"text":"短句"},"ids":["first"]}),
    );
    assert_eq!(preview["blocked"], true);
    let safe = apply(
        &mut p,
        &path,
        "template.apply",
        json!({"avoid":true,"fields":{"text":"短句","enter_ms":170},"ids":["first"]}),
    );
    assert_ne!(p.overlays[0].anchor, NineGridAnchor::UpperLeft);
    assert!(safe["layout"]["rows"][0]["warnings"]
        .as_array()
        .unwrap()
        .is_empty());
    let long = "长标题 ABC".repeat(30);
    let args = json!({"fields":{"text":long},"ids":["first"]});
    let r = call(&mut p, &path, "template.apply", args.clone());
    assert_eq!(r["blocked"], true);
    let mut confirm = args;
    confirm["plan"] = r["plan"].clone();
    confirm["confirm"] = json!(true);
    assert!(rpc::execute_on_loaded_project("template.apply", &confirm, &mut p, &path).is_err());
    assert_eq!(p.overlays[0].text, "短句");
}
#[test]
fn beat_variation_sparse_and_protected_windows() {
    let d = tempfile::tempdir().unwrap();
    let mut p = local(d.path(), "m");
    let path = d.path().join("test.json");
    let mut a = audio(&d.path().join("m.mp4"), "a3", "first", 40000);
    a.fade_in_ms = 2100;
    p.audio_clips.push(a);
    let mut b = audio(&d.path().join("m.mp4"), "a3", "second", 1500);
    b.start_ms = 6000;
    b.source_duration_ms = 40000;
    p.audio_clips.push(b);
    p.subtitles.push(
        serde_json::from_value(
            json!({"start_ms":3500,"end_ms":4600,"cue_id":"x","text":"停顿","role":"dialogue"}),
        )
        .unwrap(),
    );
    let label: Vec<u64> = (0..65)
        .map(|k| {
            if k <= 30 {
                k * 500
            } else {
                15000 + (k - 30) * 400
            }
        })
        .collect();
    let downs: Vec<_> = label.iter().step_by(4).copied().collect();
    let result = apply(
        &mut p,
        &path,
        "beat.record",
        json!({"beats_ms":label,"downbeats_ms":downs,"clip_id":"first","reviewer":"人工"}),
    );
    let safe = result["projection"]["safe_ms"].as_array().unwrap();
    for ms in [2000, 4000, 6500] {
        assert!(!safe.contains(&json!(ms)))
    }
    assert!(safe.contains(&json!(8000)));
    assert_eq!(result["local_bpm"][0][1], 120.0);
    assert_eq!(result["local_bpm"][44][1], 150.);
    let test=beat::evaluate(&json!({"reference":{"beats_ms":label,"downbeats_ms":downs},"observed":{"beats_ms":label,"downbeats_ms":downs}})).unwrap();
    assert_eq!(test["beats_ms"]["matched"], 65);
    assert_eq!(test["downbeats_ms"]["missed"], 0);
    let sparse: Vec<_> = label.iter().step_by(2).collect();
    let test=beat::evaluate(&json!({"reference":{"beats_ms":label,"downbeats_ms":downs},"observed":{"beats_ms":sparse,"downbeats_ms":[]}})).unwrap();
    assert_eq!(test["beats_ms"]["missed"], 32);
}

#[test]
fn pulse_accuracy_on_fixed_changing_and_broken_patterns() {
    for name in ["fixed", "changing", "broken"] {
        let mut raw = vec![0i16; 16000 * 40];
        let mut labels = vec![];
        let mut heavy = vec![];
        let mut at = 400usize;
        for k in 0..64 {
            if name != "broken" || k % 11 != 9 {
                labels.push(at);
                let strength = if k % 4 == 0 {
                    heavy.push(at);
                    29000.
                } else {
                    14000.
                };
                for offset in 0..320 {
                    let env = (-0.015 * offset as f64).exp();
                    raw[at * 16 + offset] =
                        ((std::f64::consts::TAU * 180. * offset as f64 / 16000.).sin()
                            * env
                            * strength) as i16;
                }
            }
            at += if name == "changing" && k >= 32 {
                400
            } else {
                500
            };
        }
        let grid = beat::Grid::onsets("test".into(), &raw, 0).unwrap();
        let report = beat::evaluate(
            &json!({"reference":{"beats_ms":labels,"downbeats_ms":heavy},
        "observed":{"beats_ms":grid.beats_ms,"downbeats_ms":grid.downbeats_ms}}),
        )
        .unwrap();
        for kind in ["beats_ms", "downbeats_ms"] {
            let r = &report[kind];
            eprintln!(
                "T4 {name} {kind} 命中 {}/{} 误报 {} 漏报 {} P95 {} ms",
                r["matched"], r["reference"], r["false_positives"], r["missed"], r["p95_ms"]
            );
        }
        assert!(report["beats_ms"]["hit_rate"].as_f64().unwrap() > 0.95);
        assert_eq!(report["beats_ms"]["false_positives"], 0);
        assert_eq!(report["downbeats_ms"]["missed"], 0);
        assert_eq!(report["downbeats_ms"]["false_positives"], 0);
    }
}

#[test]
fn verified_a1_cache_and_source_shift_preserve_stereo() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    let file = dir.join("a1.wav");
    super::audio_finish::write_f32_stereo_wav(&file, &signal(), 48000).unwrap();
    let mut p = local(dir, "original");
    let asset = &mut p.source_media[0];
    asset.path = file.display().to_string();
    asset.has_audio = true;
    asset.duration_ms = 2000;
    asset.size_bytes = fs::metadata(&file).unwrap().len();
    asset.sha256_prefix = super::delivery::fingerprint(&file).unwrap();
    let c = &mut p.tracks[0].clips[0];
    c.duration_ms = 1800;
    c.source_in_ms = 100;
    let mut args = setup();
    args["windows"][0]["track_id"] = json!("a1");
    args["windows"][0]["clip_id"] = json!(c.clip_id);
    let path = dir.join("input.json");
    let mut cache = super::stems::PreviewAudio::default();
    let dry = cache.prepare(p.clone(), dir).unwrap().unwrap();
    let old = super::delivery::fingerprint(&dry).unwrap();
    apply(&mut p, &path, "audio.denoise", args.clone());
    let preview = cache.prepare(p.clone(), dir).unwrap().unwrap();
    assert_ne!(old, super::delivery::fingerprint(&preview).unwrap());
    let stem = dir.join("original.wav");
    assert!(super::stems::render_original_wav(
        &super::ffmpeg::resolve_ffmpeg_tools().unwrap(),
        &p,
        &stem
    )
    .unwrap());
    assert_eq!(
        super::delivery::fingerprint(&preview).unwrap(),
        super::delivery::fingerprint(&stem).unwrap()
    );
    let before = json!(p);
    args["windows"][0]["start_ms"] = json!(50);
    assert!(rpc::execute_on_loaded_project("audio.denoise", &args, &mut p, &path).is_err());
    assert_eq!(before, json!(p));
}

#[test]
fn audit_windows_follow_partitions_and_respect_muted_locks() {
    let d = tempfile::tempdir().unwrap();
    let file = d.path().join("dry.wav");
    let path = d.path().join("p.json");
    super::audio_finish::write_f32_stereo_wav(&file, &signal(), 48000).unwrap();
    let mut p = local(d.path(), "voice-cut");
    let media = &mut p.source_media[0];
    media.path = file.display().to_string();
    media.size_bytes = fs::metadata(&file).unwrap().len();
    media.sha256_prefix = super::delivery::fingerprint(&file).unwrap();
    media.has_audio = true;
    media.duration_ms = 2000;
    p.tracks[0].clips[0].duration_ms = 2000;
    let mut args = setup();
    args["windows"][0]["track_id"] = json!("a1");
    args["windows"][0]["clip_id"] = json!("clip_1");
    apply(&mut p, &path, "audio.denoise", args);
    let original = p.audio_mix.denoise_windows.clone();
    apply(
        &mut p,
        &path,
        "timeline.plan",
        json!({"action":"split","clip_id":"clip_1","at_ms":1000}),
    );
    noise::validate(&p).unwrap();
    let parts = &p.audio_mix.denoise_windows;
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0].end_ms, 1000);
    assert_eq!(parts[1].start_ms, 1000);
    assert_eq!(parts[1].clip_id, p.tracks[0].clips[1].clip_id);
    super::draft::undo_last(&mut p).unwrap();
    assert_eq!(p.audio_mix.denoise_windows, original);
    p.tracks[0].clips[0].muted = true;
    p.tracks[0].clips[0].locked = true;
    noise::validate(&p).unwrap();
    let before = json!(p);
    for (m, a) in [
        ("audio.denoise", json!({"preset":"off","backend":"auto"})),
        ("audio.mix", json!({"audio_finish_preset":null})),
    ] {
        assert_eq!(
            rpc::execute_on_loaded_project(m, &a, &mut p, &path)
                .unwrap_err()
                .code,
            "LOCKED_TARGET"
        );
    }
    assert_eq!(before, json!(p));
}
#[test]
fn audit_dub_jump_cannot_steal_approval_by_name() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("p.json");
    let file = d.path().join("line.wav");
    let mut p = local(d.path(), "jump");
    super::audio_finish::write_f32_stereo_wav(&file, &signal(), 48000).unwrap();
    p.audio_clips.push(audio(&file, "a2", "voice", 2000));
    apply(&mut p, &path, "audio.denoise", setup());
    assert!(noise::chain(&p.audio_mix, "a2", "voice__tj1", 0, 2000, "wrong").is_empty());
    p.tracks[0].clips[0].duration_ms = 2000;
    apply(
        &mut p,
        &path,
        "timeline.plan",
        json!({"action":"split","clip_id":"clip_1","at_ms":600}),
    );
    p.time_jumps.push(
        serde_json::from_value(
            json!({"insert_id":"pause","after_clip_id":"clip_1","black_duration_ms":400}),
        )
        .unwrap(),
    );
    let mix = noise::for_output(&p).unwrap();
    assert!(mix.denoise_windows[0].protected.contains(&(520, 635)));
    let parts = p.split_dubs_for_mix(p.audio_clips.clone());
    assert_eq!(parts.len(), 2);
    for part in &parts {
        assert_eq!(part.clip_id, "voice");
        assert!(!noise::chain(
            &mix,
            "a2",
            &part.clip_id,
            part.source_in_ms,
            part.source_in_ms + part.effective_source_duration_ms(),
            "ok"
        )
        .is_empty())
    }
    let ab = call(&mut p, &path, "audio.compare", json!({"window":0}));
    assert_eq!(ab["baseline"], "dry");
}

#[test]
fn audit_beat_focus_clock_and_content_bound_draft() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("test.json");
    let mut p = local(d.path(), "sequence");
    let file = d.path().join("tempo.wav");
    fs::write(&file, b"grid-a").unwrap();
    let mut c = audio(&file, "a3", "first", 6000);
    c.start_ms = 2000;
    c.source_duration_ms = 4000;
    let mut copy = c.clone();
    copy.clip_id = "second".into();
    copy.start_ms = 16000;
    copy.speed = 2.;
    p.audio_clips.extend([c, copy]);
    apply(
        &mut p,
        &path,
        "beat.record",
        json!({"clip_id":"first","beats_ms":[0,500,1000,1500,2000,2500,3000,3500],"reviewer":"人工"}),
    );
    let query = beat::query(&p).unwrap();
    assert_eq!(query["beats_ms"][1], 2500);
    assert_eq!(query["beats_ms"][9], 16250);
    let focused = call(
        &mut p,
        &path,
        "rhythm.analyze",
        json!({"source":"bgm","clip_id":"second"}),
    );
    assert_eq!(focused["beats_ms"].as_array().unwrap().len(), 8);
    let draft = call(&mut p, &path, "rhythm.plan", json!({"mode":"markers"}));
    assert!(draft["landing_ms"]
        .as_array()
        .unwrap()
        .iter()
        .all(|v| v.as_u64().unwrap() >= 16000 && v.as_u64().unwrap() < 18000));
    let id = draft["draft"]["draft_id"].as_str().unwrap();
    save_project_atomic(&path, &p).unwrap();
    let mut p = load_project(&path).unwrap();
    let before = json!(p);
    fs::write(&file, b"grid-b").unwrap();
    assert!(super::draft::apply_draft(&mut p, id, None).is_err());
    assert_eq!(json!(p), before);
    assert!(rpc::execute_on_loaded_project(
        "rhythm.plan",
        &json!({"mode":"beat_cuts"}),
        &mut p,
        &path
    )
    .is_err());
    fs::write(&file, b"grid-a").unwrap();
    super::draft::apply_draft(&mut p, id, None).unwrap();
    assert_eq!(p.markers.len(), 8);
}
#[test]
fn audit_energy_analysis_never_extrapolates_beyond_bgm() {
    let d = tempfile::tempdir().unwrap();
    let mut p = local(d.path(), "clock");
    let file = d.path().join("pulse.wav");
    let path = d.path().join("p.json");
    let mut pcm = vec![[0f32, 0.]; 48000 * 12];
    for i in 1..24 {
        for k in 0..960 {
            let hit = (k as f32 * std::f32::consts::TAU * 180. / 48000.).sin()
                * (-0.005 * k as f32).exp()
                * 0.7;
            pcm[i * 24000 + k] = [hit, hit];
        }
    }
    super::audio_finish::write_f32_stereo_wav(&file, &pcm, 48000).unwrap();
    let mut clip = audio(&file, "a3", "cue", 6000);
    clip.source_duration_ms = 12000;
    clip.source_in_ms = 1000;
    clip.start_ms = 12000;
    clip.speed = 1.5;
    p.audio_clips.push(clip);
    let report = call(&mut p, &path, "rhythm.analyze", json!({"source":"bgm"}));
    let beats = report["beats_ms"].as_array().unwrap();
    assert!(beats.len() >= 15);
    assert!(beats
        .iter()
        .all(|t| (12000..18000).contains(&t.as_u64().unwrap())));
    assert!(
        report["downbeats_ms"].as_array().unwrap().is_empty(),
        "无重音证据时不应编造重拍"
    );
}

#[test]
fn audit_subtitle_field_inheritance_pause_replacement_and_stale_series() {
    let d = tempfile::tempdir().unwrap();
    let file = d.path().join("p.json");
    let mut p = local(d.path(), "story");
    let mut right = p.tracks[0].clips[0].clone();
    right.clip_id = "right".into();
    right.start_ms = 20000;
    right.duration_ms = 20000;
    right.source_in_ms = 20000;
    p.tracks[0].clips[0].duration_ms = 20000;
    p.tracks[0].clips.push(right);
    for (i, t) in [1000, 21500].iter().enumerate() {
        p.subtitles.push(serde_json::from_value(json!({"cue_id":format!("c{i}"),"role":"dialogue","start_ms":t,"end_ms":t+1800,"text":"对白"})).unwrap());
    }
    let rule = |scope: &str, value: Value| {
        json!({"scope":scope,"field":"subtitle_style","episode_id":"story","clip_id":"right","value":value,
    "confirmed":true,"source":"manual","reason":"字幕试样","version":1})
    };
    let mut args = json!({"series_key":"s","local_series_id":"id","episodes":[{"episode_id":"story","number":1}],"selected":["story"],
 "rules":[rule("series",json!({"subtitle_color":"#CDA000","subtitle_font":"sans"})),rule("episode",json!({"subtitle_size_ratio":0.06})),
 rule("shot",json!({"subtitle_font":"serif_bold"})),json!({"scope":"shot","field":"pause","episode_id":"story","clip_id":"right","range":[25001,26000],"value":"keep",
    "confirmed":true,"source":"manual","reason":"停顿","version":1})]});
    apply(&mut p, &file, "series.plan", args.clone());
    save_project_atomic(&file, &p).unwrap();
    let mut p = load_project(&file).unwrap();
    let a = p.packaging.subtitle_for(&p.subtitles[0]).unwrap();
    let b = p.packaging.subtitle_for(&p.subtitles[1]).unwrap();
    assert_eq!(a.font, "sans");
    assert_eq!(b.font, "serif_bold");
    assert_eq!(b.size_ratio, 0.06);
    assert_eq!(b.primary_color, "#CDA000");
    assert!(super::editorial::protects(&p, 25100, 25200));
    assert_eq!(p.workspace.edits.protected.len(), 1);
    args["rules"].as_array_mut().unwrap().reverse();
    let rev = p.revision;
    apply(&mut p, &file, "series.plan", args.clone());
    assert_eq!(p.revision, rev);
    args["rules"]
        .as_array_mut()
        .unwrap()
        .retain(|r| r["scope"] != "shot");
    apply(&mut p, &file, "series.plan", args);
    assert!(p.workspace.edits.protected.is_empty());
    assert_eq!(
        p.packaging.subtitle_for(&p.subtitles[1]).unwrap().font,
        "sans"
    );
    super::draft::undo_last(&mut p).unwrap();
    assert_eq!(p.workspace.edits.protected.len(), 1);
}
#[test]
fn audit_locked_series_rule_cannot_disappear_and_reference_conflicts_block() {
    let d = tempfile::tempdir().unwrap();
    let file = d.path().join("p.json");
    let mut p = local(d.path(), "second");
    let prev = local(d.path(), "first");
    let prev_file = d.path().join("first.json");
    save_project_atomic(&prev_file, &prev).unwrap();
    let mut args = json!({"series_key":"m","local_series_id":"show","episodes":[{"number":1,"episode_id":"first","path":prev_file,"facts":{"clip_1":{"characters":["林"]}},"role_ids":{"林":"actor1"}},
 {"number":2,"episode_id":"second","facts":{"clip_1":{"characters":["林"]}},"role_ids":{"林":"actor1"}}],"selected":["second"],
 "rules":[{"scope":"series","field":"pack_code","value":"gufeng_ink","confirmed":true,"version":1,"source":"manual","reason":"审片","locked":true}]});
    apply(&mut p, &file, "series.plan", args.clone());
    assert!(super::series::introduced(&p, "林"));
    args["rules"] = json!([]);
    let blocked = call(&mut p, &file, "series.plan", args.clone());
    assert_eq!(blocked["blocked"], true);
    args["confirm"] = json!(true);
    args["plan"] = blocked["plan"].clone();
    let original = json!(p);
    assert!(rpc::execute_on_loaded_project("series.plan", &args, &mut p, &file).is_err());
    assert_eq!(original, json!(p));
    p.tracks[0].clips[0].flip_horizontal = true;
    assert!(!super::series::introduced(&p, "林"));
    assert_eq!(super::series::issues(&p)[0]["code"], "series_stale");
}
#[test]
fn audit_punctuation_emphasis_and_subtitle_outline_do_not_restyle_cards() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("test.json");
    let mut p = super::phase_one::init(d.path());
    p.width = 1280;
    p.height = 720;
    p.overlays.truncate(1);
    let card = |p: &ProjectFile| {
        super::artwork::card(&super::styles::Frame::from(p), &p.overlays[0], false)
            .unwrap()
            .image
            .data
    };
    let before = ws::hash(&card(&p));
    apply(
        &mut p,
        &path,
        "template.apply",
        json!({"subtitles":true,"fields":{"emphasis_color":"#E95551","outline":5.0,"shadow":0.}}),
    );
    assert_eq!(ws::hash(&card(&p)), before);
    let mut cue:SubtitleCue=serde_json::from_value(json!({"start_ms":0,"end_ms":1200,"cue_id":"x","text":"快，快！","role":"dialogue",
    "words":[{"clip_instance_id":"c","text":"快","start_ms":100,"end_ms":310,"timing_source":"manual","trusted":true},
        {"clip_instance_id":"c","text":"快","start_ms":700,"end_ms":980,"timing_source":"manual","trusted":true}]})).unwrap();
    assert_eq!(p.packaging.subtitle_for(&cue).unwrap().outline_width, 5.);
    let layers = super::artwork::subtitle_layers(&super::styles::Frame::from(&p), &cue).unwrap();
    assert_eq!(layers.len(), 5);
    assert_ne!(
        ws::hash(&layers[1].image.data),
        ws::hash(&layers[3].image.data)
    );
    cue.text = "快，再快！".into();
    assert_eq!(
        super::artwork::subtitle_layers(&super::styles::Frame::from(&p), &cue)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn audit_append_keeps_approved_audio_and_rejects_overlap() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("p.json");
    let file = d.path().join("voice.wav");
    let mut p = local(d.path(), "append");
    super::audio_finish::write_f32_stereo_wav(&file, &signal(), 48000).unwrap();
    p.audio_clips.push(audio(&file, "a2", "voice", 2000));
    let mut a = setup();
    a["windows"][0]["end_ms"] = json!(800);
    a["windows"][0]["protect"] = json!([]);
    apply(&mut p, &path, "audio.denoise", a.clone());
    a["append"] = json!(true);
    let first = p.audio_mix.denoise_windows[0].clone();
    let before = json!(p);
    assert!(rpc::execute_on_loaded_project("audio.denoise", &a, &mut p, &path).is_err());
    assert_eq!(json!(p), before);
    a["windows"][0]["start_ms"] = json!(1000);
    a["windows"][0]["end_ms"] = json!(1900);
    let response = apply(&mut p, &path, "audio.denoise", a.clone());
    assert_eq!(response["operation"], "append");
    assert_eq!(response["previous_windows"], 1);
    assert_eq!(p.audio_mix.denoise_windows.len(), 2);
    assert_eq!(p.audio_mix.denoise_windows[0], first);
    super::draft::undo_last(&mut p).unwrap();
    assert_eq!(p.audio_mix.denoise_windows, vec![first]);
}
#[test]
fn audit_every_theme_and_slot_uses_the_same_preview_bounds() {
    let d = tempfile::tempdir().unwrap();
    let mut p = super::phase_one::init(d.path());
    p.overlays.truncate(1);
    for code in super::styles::pack_codes() {
        for (width, height) in [(640, 360), (360, 640)] {
            p.width = width;
            p.height = height;
            for slot in [
                "character_intro",
                "plot_caption",
                "callout_badge",
                "chapter_card",
            ] {
                let o = &mut p.overlays[0];
                o.slot_type = slot.into();
                o.text = "测试 A".into();
                let mut design = super::styles::Design::default();
                design.pack_code = Some(code.into());
                design.animation = Some("slide_left".into());
                design.theme_overrides.enter_ms = Some(120);
                design.theme_overrides.exit_ms = Some(160);
                o.design = Some(design);
                let l =
                    super::artwork::card(&super::styles::Frame::from(&p), &p.overlays[0], false)
                        .unwrap();
                let result = super::templates::inspect(&p, &json!({})).unwrap();
                let row = &result["rows"][0];
                assert_eq!(
                    row["samples"][1]["box"],
                    json!([
                        l.x,
                        l.y,
                        l.x + l.image.width as i32,
                        l.y + l.image.height as i32
                    ])
                );
                assert_eq!(row["samples"][0]["alpha"], 0.);
                assert_eq!(row["samples"][1]["alpha"], 1.);
                assert!(row["samples"][2]["alpha"].as_f64().unwrap() < 0.01);
                assert!(
                    row["warnings"].as_array().unwrap().is_empty(),
                    "{code} {width} {slot} {row}"
                );
            }
        }
    }
}
