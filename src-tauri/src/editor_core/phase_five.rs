//! 只使用合成色块、计数画面与测试音，不启动宿主、不请求模型。
use super::{ffmpeg, model::*, rpc, workspace as ws};
use serde_json::{json, Value};
use std::{fs, path::Path};
fn call(p: &mut ProjectFile, path: &Path, k: &str, a: Value) -> Value {
    rpc::execute_on_loaded_project(k, &a, p, path).unwrap()
}
fn apply(p: &mut ProjectFile, path: &Path, k: &str, mut a: Value) -> Value {
    let before = json!(p);
    let preview = call(p, path, k, a.clone());
    assert_eq!(before, json!(p));
    a["confirm"] = json!(true);
    a["plan"] = preview["plan"].clone();
    call(p, path, k, a)
}
fn frame(file: &str, at: f64) -> Vec<u8> {
    let tools = ffmpeg::resolve_ffmpeg_tools().unwrap();
    let mut cmd = ffmpeg::make_command(&tools.ffmpeg_bin);
    cmd.args([
        "-nostdin",
        "-v",
        "error",
        "-ss",
        &at.to_string(),
        "-i",
        file,
        "-frames:v",
        "1",
        "-pix_fmt",
        "yuv420p",
        "-f",
        "rawvideo",
        "-",
    ]);
    let v = super::regression::small_output(cmd).unwrap();
    assert!(!v.is_empty());
    v
}
fn same_frame(a: &[u8], b: &[u8]) {
    assert_eq!(a.len(), b.len());
    let diff = a
        .iter()
        .zip(b)
        .map(|(a, b)| a.abs_diff(*b) as f64)
        .sum::<f64>()
        / a.len() as f64;
    assert!(diff < 0.2, "派生帧误差过大 {diff}");
}
fn sample(dir: &Path, audio: bool) -> ProjectFile {
    let tools = ffmpeg::resolve_ffmpeg_tools().unwrap();
    let mut cmd = ffmpeg::make_command(&tools.ffmpeg_bin);
    let path = dir.join("中文 # % &.mp4");
    cmd.args([
        "-nostdin",
        "-v",
        "error",
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=256x144:rate=25:duration=2",
    ]);
    if audio {
        cmd.args([
            "-f",
            "lavfi",
            "-i",
            "anullsrc=r=48000:cl=stereo:d=2",
            "-c:a",
            "aac",
        ]);
    }
    assert!(cmd
        .args(["-c:v", "libx264", "-crf", "0", "-preset", "ultrafast"])
        .arg(&path)
        .status()
        .unwrap()
        .success());
    let mut p = init_project_from_media(None, ffmpeg::probe_media(&tools, &path).unwrap());
    p.audio_mix.mute_original_audio = false;
    p.audio_mix.music_duck = false;
    p
}
fn args(p: &ProjectFile, k: &str) -> Value {
    json!({"expected_project_id":p.project_id,"expected_revision":p.revision,"expected_write_seq":p.write_seq.get(),"format":k,"start_frame":90})
}
#[test]
fn picture_silent_direction_frame_history_and_qc() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("p.json");
    let mut p = sample(d.path(), false);
    let old = p.source_media[0].path.clone();
    let id = p.primary_video_track().unwrap().clips[0].clip_id.clone();
    assert!(json!(p)["tracks"][0]["clips"][0].get("reverse").is_none());
    assert!(super::picture::chunk_size(3840, 2160).unwrap() <= 5);
    let stale = json!({"clip_id":id,"confirm":true,"plan":"stale"});
    assert!(rpc::execute_on_loaded_project("clip.reverse", &stale, &mut p, &path).is_err());
    apply(&mut p, &path, "clip.reverse", json!({"clip_id":id}));
    assert!(p.primary_video_track().unwrap().clips[0].reverse);
    let reversed = p.source_media.last().unwrap().path.clone();
    same_frame(&frame(&old, 1.96), &frame(&reversed, 0.));
    same_frame(&frame(&old, 0.), &frame(&reversed, 1.96));
    let rec = apply(
        &mut p,
        &path,
        "clip.freeze_frame",
        json!({"clip_id":id,"at_ms":800}),
    );
    assert!(Path::new(rec["origin"]["still"].as_str().unwrap()).is_file());
    let clips = &p.primary_video_track().unwrap().clips;
    assert_eq!(clips.len(), 3);
    assert!(clips[2].reverse);
    assert_eq!(clips[2].source_in_ms, 800);
    let frozen = p.find_media(&clips[1].media_id).unwrap();
    assert!(!frozen.has_audio);
    let first = frame(&frozen.path, 0.);
    same_frame(&first, &frame(&frozen.path, 1.92));
    assert_eq!(p.total_duration_ms(), 4000);
    let where_from = call(&mut p, &path, "trace.output", json!({"at_ms":1600}));
    assert_eq!(where_from["source_ms"], 1160);
    assert_eq!(where_from["held"], true);
    let plans = super::post_finish::plan_cut_isolated_segments(&p);
    assert!(!plans[1].allow_interpolate && plans[2].allow_interpolate);
    let spans = p.planned_picture_spans();
    assert_eq!((spans[0].start_ms, spans[0].end_ms), (800, 2800));
    let make = |start_ms, end_ms| super::shot_qc::Issue {
        kind: "freeze_frame".into(),
        start_ms,
        end_ms,
        ..Default::default()
    };
    assert_eq!(
        super::shot_qc::filter_planned_picture_issues(
            vec![make(800, 2800), make(800, 2801), make(2800, 3150)],
            &spans
        )
        .len(),
        2
    );
    save_project_atomic(&path, &p).unwrap();
    let mut p = load_project(&path).unwrap();
    super::draft::undo_last(&mut p).unwrap();
    assert_eq!(p.total_duration_ms(), 2000);
    assert_eq!(p.source_media.len(), 2);
    assert!(
        super::storage::collect_project_referenced_paths(&p).contains(
            &Path::new(rec["origin"]["still"].as_str().unwrap())
                .canonicalize()
                .unwrap()
        )
    );
    super::draft::redo_last(&mut p).unwrap();
    assert_eq!(p.source_media.len(), 3);
}
#[test]
fn explicit_format_guard_and_version() {
    let d = tempfile::tempdir().unwrap();
    let mut p = sample(d.path(), false);
    for k in ["otio", "fcpxml", "premiere_xml"] {
        let m = format!("export.{k}");
        for f in ["", "mp4", "jianying", "bad"] {
            assert!(rpc::validate_export_format(&m, &json!({"format":f})).is_err())
        }
        let mut a = args(&p, k);
        a["expected_revision"] = json!(999);
        assert!(rpc::execute_on_loaded_project(&m, &a, &mut p, &d.path().join("p.json")).is_err());
        let mut a = args(&p, k);
        a["burn_subtitles"] = json!(true);
        a["overlay_mode"] = json!("skip");
        assert!(rpc::execute_on_loaded_project(&m, &a, &mut p, &d.path().join("p.json")).is_err());
    }
}
#[cfg(not(feature = "commercial-gui"))]
#[test]
fn three_real_packages_copy_link_and_freshness() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("目录 # % &");
    fs::create_dir(&root).unwrap();
    let mut p = sample(&root, true);
    let path = root.join("p.json");
    p.markers.push(TimelineMarker {
        marker_id: "m".into(),
        at_ms: 160,
        label: "标记<&>".into(),
        color: "red".into(),
    });
    let mut sub: SubtitleCue = serde_json::from_value(
        json!({"cue_id":"subtitle","start_ms":400,"end_ms":1200,"text":"中文","role":"dialogue"}),
    )
    .unwrap();
    sub.text = "字幕".into();
    p.subtitles.push(sub);
    let other = root.join("other");
    fs::create_dir(&other).unwrap();
    let m = sample(&other, false);
    let mut c = m.primary_video_track().unwrap().clips[0].clone();
    c.start_ms = 2400;
    c.clip_id = "second".into();
    c.media_id = "other".into();
    c.speed = 2.;
    c.duration_ms = 1000;
    let mut media = m.source_media[0].clone();
    media.media_id = "other".into();
    p.source_media.push(media);
    p.primary_video_track_mut().unwrap().clips.push(c);
    save_project_atomic(&path, &p).unwrap();
    for (i, fps) in [24., 25., 30., 60., 24000. / 1001., 30000. / 1001.]
        .into_iter()
        .enumerate()
    {
        p.fps = fps;
        for k in ["otio", "fcpxml", "premiere_xml"] {
            let mut a = args(&p, k);
            let link = i % 2 == 0;
            a["media_mode"] = json!(if link { "link" } else { "copy" });
            a["overlay_mode"] = json!("skip");
            if i == 5 && k == "fcpxml" {
                a["fcpxml_version"] = json!("1.11")
            }
            let r = call(&mut p, &path, &format!("export.{k}"), a);
            let file = Path::new(r["output_path"].as_str().unwrap());
            assert!(!file.exists());
            save_project_atomic(&path, &p).unwrap();
            let doc = fs::read_to_string(file).unwrap();
            assert_eq!(r["actual_format"], k);
            let report: Value = ws::read(Path::new(r["report_path"].as_str().unwrap())).unwrap();
            assert_eq!(report["media"].as_array().unwrap().len(), 2);
            assert_eq!(report["media"][0]["channels"], 2);
            assert!(fs::read_to_string(file.with_extension("srt"))
                .unwrap()
                .contains("字幕"));
            for asset in report["media"].as_array().unwrap() {
                let path = Path::new(asset["path"].as_str().unwrap());
                assert!(path.is_file());
                assert_eq!(asset["relative"].is_null(), link);
            }
            match k {
                "otio" => {
                    assert!(!doc.contains("file://"));
                    assert!(
                        doc.contains("Gap.1")
                            && doc.contains("LinearTimeWarp.1")
                            && doc.contains("中文 # %")
                    );
                }
                "fcpxml" => {
                    assert!(
                        doc.contains("<gap ")
                            && doc.contains("<timeMap>")
                            && doc.contains("lane=\"-1\"")
                            && doc.contains("%23")
                            && doc.contains("%25")
                    );
                    if i == 5 {
                        assert!(doc.contains("1001/30000s") && doc.contains("version=\"1.11\""))
                    }
                }
                _ => {
                    assert!(
                        doc.contains("<xmeml")
                            && doc.contains("<linkclipref>")
                            && doc.contains("<start>0</start>")
                            && doc.contains("timeremap")
                            && doc.contains("%23")
                    );
                    assert_eq!(doc.contains("<ntsc>TRUE"), i >= 4);
                }
            }
            assert_eq!(super::joint_qc::packages(&p)[k]["status"], "pending");
            if i == 5 {
                fs::write(file, "changed").unwrap();
                assert_eq!(super::joint_qc::packages(&p)[k]["status"], "stale")
            }
        }
    }
}
#[cfg(not(feature = "commercial-gui"))]
#[test]
fn alpha_and_ending() {
    let dir = tempfile::tempdir().unwrap();
    let mut p = super::phase_one::init(dir.path());
    p.overlays.truncate(1);
    p.ending_preset = Some(EpisodeEndingPreset {
        enabled: true,
        ..Default::default()
    });
    let path = dir.path().join("p.json");
    save_project_atomic(&path, &p).unwrap();
    let a = args(&p, "fcpxml");
    let r = call(&mut p, &path, "export.fcpxml", a);
    save_project_atomic(&path, &p).unwrap();
    let doc: Value = ws::read(Path::new(r["report_path"].as_str().unwrap())).unwrap();
    let layer = doc["media"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["alpha"] == true)
        .unwrap();
    let tools = ffmpeg::resolve_ffmpeg_tools().unwrap();
    let mut cmd = ffmpeg::make_command(&tools.ffmpeg_bin);
    cmd.args([
        "-v",
        "error",
        "-ss",
        "0.5",
        "-i",
        layer["path"].as_str().unwrap(),
        "-vf",
        "alphaextract",
        "-frames:v",
        "1",
        "-f",
        "rawvideo",
        "-",
    ]);
    let alpha = super::regression::small_output(cmd).unwrap();
    assert!(
        alpha.contains(&0)
            && alpha.iter().any(|&v| v > 220)
            && alpha.iter().any(|&v| v > 0 && v < 210)
    );
    assert_eq!(doc["prerendered"].as_array().unwrap().len(), 2);
}

#[test]
fn hosts_are_metadata_only_and_sessions_exclusive() {
    use super::{agent_status as status, server};
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let apps = home.join("Applications");
    let missing = status::hosts(home, &apps);
    assert!(missing.iter().all(|v| v["detected"] == false));
    for (_, name, _) in status::HOSTS {
        let dest = home.join(name).join("skills/huimeng-cli");
        fs::create_dir_all(&dest).unwrap();
        fs::write(dest.join("SKILL.md"), "私有自定义内容").unwrap();
    }
    let rows = status::hosts(home, &apps);
    assert_eq!(rows.len(), 9);
    assert!(rows.iter().all(|v| v["conflict"] == true
        && v["version_verified"] == false
        && v["skill_configured"] == false));
    for (_, name, app) in status::HOSTS {
        let dest = home.join(name).join("skills/huimeng-cli");
        fs::write(
            dest.join(".huimeng-cli-managed.json"),
            r#"{"product":"huimeng-cli","version":"1"}"#,
        )
        .unwrap();
        let mac = apps.join(format!("{app}.app/Contents"));
        fs::create_dir_all(&mac).unwrap();
        let mut doc = plist::Dictionary::new();
        doc.insert("CFBundleName".into(), app.into());
        doc.insert("CFBundleShortVersionString".into(), "2.4.6".into());
        plist::Value::Dictionary(doc)
            .to_file_xml(mac.join("Info.plist"))
            .unwrap();
    }
    let rows = status::hosts(home, &apps);
    assert!(rows
        .iter()
        .all(|v| v["skill_configured"] == true && v["version_verified"] == true));
    assert!(!json!(rows).to_string().contains("私有"));
    let root = home.join(".codex/skills/huimeng-cli");
    fs::write(
        root.join(".huimeng-cli-managed.json"),
        serde_json::to_vec(
            &json!({"product":"huimeng-cli","version":"2","skill_sha256":ws::hash(b"builtin")}),
        )
        .unwrap(),
    )
    .unwrap();
    let changed = status::hosts(home, &apps);
    assert_eq!(changed[0]["conflict"], true);
    assert_eq!(changed[0]["skill_configured"], false);
    fs::write(root.join("SKILL.md"), b"builtin").unwrap();
    assert_eq!(status::hosts(home, &apps)[0]["skill_configured"], true);
    fs::write(apps.join("Codex.app/Contents/Info.plist"), b"broken").unwrap();
    let changed = status::hosts(home, &apps);
    assert_eq!(changed[0]["version_verified"], false);
    assert_eq!(changed[0]["installation"], true);
    let srv = server::start_local_server_ephemeral(std::sync::Arc::new(|_, _| {})).unwrap();
    let token = srv.enable_bridge_for_test(Some(1), Some("https://example.invalid".into()));
    assert_eq!(srv.agents()["operable"], false);
    let path = home.join("p.json");
    let p = sample(home, false);
    save_project_atomic(&path, &p).unwrap();
    srv.set_active_project(path, p);
    for _ in 0..8 {
        srv.record_agent("clip.reverse", true)
    }
    srv.record_agent("未允许的调用", false);
    let view = srv.agents();
    assert_eq!(view["operable"], true);
    assert_eq!(view["recent"].as_array().unwrap().len(), 5);
    assert!(!view.to_string().contains(&token) && !view.to_string().contains("未允许的调用"));
    srv.update_bridge_identity(Some(2), Some("https://example.invalid".into()));
    assert_eq!(srv.agents()["recent"], json!([]));
    assert!(!srv.is_bridge_enabled());
    assert!(srv.active_token_string().is_none());
}
#[test]
fn approval_digest_is_scoped() {
    let proof = "a".repeat(64);
    let doc = json!({"production_confirmation_fingerprint":proof,"project":{"id":2},"plan":{"stages":["export"],"export_format":"otio"},"local_export_scope":ws::hash(format!("{proof}:8:2:4:otio").as_bytes())});
    assert!(super::nle_export::approved(&doc, &proof, 8, 2, 4, "otio"));
    for (uid, pid, ep, k) in [
        (9, 2, 4, "otio"),
        (8, 3, 4, "otio"),
        (8, 2, 5, "otio"),
        (8, 2, 4, "fcpxml"),
    ] {
        assert!(!super::nle_export::approved(&doc, &proof, uid, pid, ep, k))
    }
}
#[test]
fn reverse_chunks_resume_and_curve_trace() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("p.json");
    let tools = ffmpeg::resolve_ffmpeg_tools().unwrap();
    let file = d.path().join("long.mp4");
    assert!(ffmpeg::make_command(&tools.ffmpeg_bin)
        .args([
            "-nostdin",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=128x96:r=25:d=26",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-qp",
            "0"
        ])
        .arg(&file)
        .status()
        .unwrap()
        .success());
    let mut p = init_project_from_media(None, ffmpeg::probe_media(&tools, &file).unwrap());
    let id = p.primary_video_track().unwrap().clips[0].clip_id.clone();
    let mut a = json!({"clip_id":id});
    let preview = call(&mut p, &path, "clip.reverse", a.clone());
    a["plan"] = preview["plan"].clone();
    a["confirm"] = json!(true);
    let key = preview["plan"].as_str().unwrap();
    let cache = ws::root(&path).join("picture").join(key);
    let old = json!(p);
    let mut other = p.clone();
    let cancel = std::thread::scope(|s| {
        let handle = s.spawn(|| rpc::execute_on_loaded_project("clip.reverse", &a, &mut p, &path));
        let mut sent = false;
        for _ in 0..1500 {
            if handle.is_finished() {
                break;
            }
            if cache.join("part-1.mp4.json").exists() {
                sent = rpc::execute_on_loaded_project(
                    "clip.cancel",
                    &json!({"plan":key}),
                    &mut other,
                    &path,
                )
                .is_ok();
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(sent);
        handle.join().unwrap()
    });
    assert_eq!(cancel.unwrap_err().code, "CANCELLED");
    assert_eq!(json!(p), old);
    let piece = cache.join("part-1.mp4");
    let stamp = super::av_sync::stamp(&piece).unwrap();
    let res = call(&mut p, &path, "clip.reverse", a);
    assert_eq!(res["origin"]["chunks"], 2);
    assert_eq!(super::av_sync::stamp(&piece).unwrap(), stamp);
    let clip = p.primary_video_track().unwrap().clips[0].clone();
    let rev = p.find_media(&clip.media_id).unwrap().clone();
    for n in [0, 49, 50, 649] {
        same_frame(
            &frame(&rev.path, n as f64 / 25.),
            &frame(file.to_str().unwrap(), (649 - n) as f64 / 25.),
        )
    }
    let pts = vec![(0, 1.5), (800, 0.6), (2000, 1.3)];
    let speed =
        super::speed_media::render_curve(&tools, &rev, 400, &pts, 2000, 25., false, d.path())
            .unwrap();
    let media = speed.media_id.clone();
    p.source_media.push(speed);
    super::words::derive(
        &mut p,
        &media,
        super::words::Derived {
            parent: clip.media_id,
            source_start: 400,
            source_length: 2000,
            duration: 2000,
            points: pts,
        },
    );
    let x = &mut p.primary_video_track_mut().unwrap().clips[0];
    x.media_id = media;
    x.duration_ms = 2000;
    let begin = call(&mut p, &path, "trace.output", json!({"at_ms":0}));
    let end = call(&mut p, &path, "trace.output", json!({"at_ms":1960}));
    assert_eq!(begin["source_ms"], 25560);
    assert!(end["source_ms"].as_u64().unwrap() < 24000);
}
#[cfg(not(feature = "commercial-gui"))]
#[test]
fn rendered_and_jianying_material_match_and_jobs_guard() {
    use super::server;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("p.json");
    let mut p = sample(dir.path(), false);
    let id = p.primary_video_track().unwrap().clips[0].clip_id.clone();
    apply(&mut p, &path, "clip.reverse", json!({"clip_id":id}));
    apply(
        &mut p,
        &path,
        "clip.freeze_frame",
        json!({"clip_id":id,"at_ms":800}),
    );
    save_project_atomic(&path, &p).unwrap();
    let jy = super::jianying::export_jianying_draft(&mut p, false, Some(dir.path())).unwrap();
    let jy_dir = Path::new(&jy.draft_dir);
    let origins: Value = ws::read(&jy_dir.join("picture_origins.json")).unwrap();
    assert_eq!(origins.as_array().unwrap().len(), 3);
    let out = dir.path().join("test.mp4");
    call(&mut p, &path, "render.mp4", json!({"output_path":out}));
    save_project_atomic(&path, &p).unwrap();
    let still = p.find_media(&p.tracks[0].clips[1].media_id).unwrap();
    let expected = frame(&still.path, 0.);
    let actual = frame(out.to_str().unwrap(), 1.);
    assert_eq!(expected.len(), actual.len());
    let diff = expected
        .iter()
        .zip(&actual)
        .map(|(a, b)| a.abs_diff(*b) as usize)
        .sum::<usize>()
        / expected.len();
    assert!(diff < 5, "定格画面与成片偏差 {diff}");
    let scan =
        super::shot_qc::planned_scan(&ffmpeg::resolve_ffmpeg_tools().unwrap(), &out, &p).unwrap();
    assert!(scan.iter().all(|i| i.start_ms < 800 || i.end_ms > 2800));
    let srv = server::start_local_server_ephemeral(std::sync::Arc::new(|_, _| {})).unwrap();
    srv.set_active_project(path.clone(), p.clone());
    let submit = |params: Value| {
        server::dispatch_live_rpc(
            &srv,
            "job.start",
            &json!({"method":"export.otio","params":params}),
        )
    };
    let mut a = args(&p, "otio");
    a["expected_write_seq"] = json!(99);
    assert!(submit(a).is_err());
    assert!(!srv.has_active_jobs());
    srv.disable_bridge();
    assert_eq!(
        submit(args(&p, "otio")).unwrap_err().code,
        "BRIDGE_DISABLED"
    );
    assert!(!srv.has_active_jobs());
    srv.enable_bridge_for_test(None, None);
    let job = submit(args(&p, "otio")).unwrap();
    let status =
        || server::dispatch_live_rpc(&srv, "job.status", &json!({"job_id":job["job_id"]})).unwrap();
    for _ in 0..300 {
        if !srv.has_active_jobs() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    let done = status();
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(done["result"]["actual_format"], "otio");
    assert_eq!(done["result"]["receipt"], status()["result"]["receipt"]);
    let mut updated = load_project(&path).unwrap();
    for k in ["fcpxml", "premiere_xml"] {
        let a = args(&updated, k);
        let rec = call(&mut updated, &path, &format!("export.{k}"), a);
        save_project_atomic(&path, &updated).unwrap();
        let report: Value = ws::read(Path::new(rec["report_path"].as_str().unwrap())).unwrap();
        assert_eq!(report["prerendered"].as_array().unwrap().len(), 3);
        for row in origins.as_array().unwrap() {
            assert!(report["media"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v["sha256"] == row["derived_sha256"]))
        }
    }
}

#[test]
fn small_4k_real_chunks_and_profile() {
    let d = tempfile::tempdir().unwrap();
    let src = d.path().join("4k.mp4");
    let path = d.path().join("p.json");
    let tools = ffmpeg::resolve_ffmpeg_tools().unwrap();
    assert!(ffmpeg::make_command(&tools.ffmpeg_bin)
        .args([
            "-nostdin",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=blue:size=3840x2160:rate=24:duration=0.5",
            "-c:v",
            "libx264",
            "-threads",
            "2",
            "-preset",
            "ultrafast"
        ])
        .arg(&src)
        .status()
        .unwrap()
        .success());
    let mut p = init_project_from_media(None, ffmpeg::probe_media(&tools, &src).unwrap());
    let id = p.tracks[0].clips[0].clip_id.clone();
    let result = apply(&mut p, &path, "clip.reverse", json!({"clip_id":id}));
    assert_eq!(result["origin"]["chunks"], 3);
    let media = p.source_media.last().unwrap();
    assert_eq!((media.width, media.height), (3840, 2160));
    let mut probe = ffmpeg::make_command(&tools.ffprobe_bin);
    probe.args([
        "-v",
        "error",
        "-show_entries",
        "stream=profile,nb_frames",
        "-of",
        "json",
        &media.path,
    ]);
    let read: Value =
        serde_json::from_slice(&super::regression::small_output(probe).unwrap()).unwrap();
    assert_eq!(read["streams"][0]["nb_frames"], "12");
    assert!(!read["streams"][0]["profile"]
        .as_str()
        .unwrap()
        .contains("444"));
}

#[cfg(not(feature = "commercial-gui"))]
#[test]
fn six_audio_lanes_and_black_boundary() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("p.json");
    let mut p = sample(dir.path(), true);
    let id = p.tracks[0].clips[0].clip_id.clone();
    super::draft::execute_ops(
        &mut p,
        &[EditOp::SplitClip {
            clip_id: id.clone(),
            at_ms: 1000,
        }],
    )
    .unwrap();
    p.time_jumps.push(serde_json::from_value(json!({"insert_id":"jump","after_clip_id":id,"black_duration_ms":520,"time_text":"第二天"})).unwrap());
    let audio = dir.path().join("test.wav");
    let tools = ffmpeg::resolve_ffmpeg_tools().unwrap();
    assert!(ffmpeg::make_command(&tools.ffmpeg_bin)
        .args([
            "-nostdin",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "anullsrc=r=48000:cl=stereo:d=2",
            "-c:a",
            "pcm_s16le"
        ])
        .arg(&audio)
        .status()
        .unwrap()
        .success());
    for n in 2..=6 {
        p.audio_clips.push(serde_json::from_value(json!({"clip_id":format!("track{n}"),"track_id":format!("a{n}"),"label":"分轨","path":audio,"start_ms":0,"duration_ms":2000,"source_duration_ms":2000})).unwrap())
    }
    save_project_atomic(&path, &p).unwrap();
    for k in ["otio", "fcpxml", "premiere_xml"] {
        let mut a = args(&p, k);
        a["overlay_mode"] = json!("skip");
        let rec = call(&mut p, &path, &format!("export.{k}"), a);
        save_project_atomic(&path, &p).unwrap();
        let report: Value = ws::read(Path::new(rec["report_path"].as_str().unwrap())).unwrap();
        assert_eq!(report["duration_frames"], 63);
        let clips = report["editable"].as_array().unwrap();
        for lane in 1..=6 {
            let parts = clips
                .iter()
                .filter(|c| c["track"] == format!("A{lane}"))
                .collect::<Vec<_>>();
            assert_eq!(parts.len(), 2);
            assert_eq!(parts[0]["end"], 25);
            assert_eq!(parts[1]["start"], 38);
            assert_eq!(parts[1]["source_ms"], 1000);
        }
    }
}

#[cfg(not(feature = "commercial-gui"))]
#[test]
fn variable_rate_source_and_mixed_clock() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("vfr.mp4");
    let path = dir.path().join("p.json");
    let tools = ffmpeg::resolve_ffmpeg_tools().unwrap();
    assert!(ffmpeg::make_command(&tools.ffmpeg_bin)
        .args([
            "-nostdin",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=256x144:r=30:d=2",
            "-vf",
            "select='if(lt(t,1),1,not(mod(n,2)))'",
            "-fps_mode",
            "vfr",
            "-c:v",
            "libx264"
        ])
        .arg(&src)
        .status()
        .unwrap()
        .success());
    let mut p = init_project_from_media(None, ffmpeg::probe_media(&tools, &src).unwrap());
    p.fps = 25.;
    let clip = &mut p.tracks[0].clips[0];
    clip.source_in_ms = 1000;
    clip.duration_ms = 800;
    save_project_atomic(&path, &p).unwrap();
    let a = args(&p, "premiere_xml");
    let r = call(&mut p, &path, "export.premiere_xml", a);
    save_project_atomic(&path, &p).unwrap();
    let report: Value = ws::read(Path::new(r["report_path"].as_str().unwrap())).unwrap();
    assert_eq!(report["media"][0]["frame_pts_us"][30], 1000000);
    let xml = fs::read_to_string(r["output_path"].as_str().unwrap()).unwrap();
    assert!(xml.contains("<in>30</in><out>42</out>"));
    let id = p.tracks[0].clips[0].clip_id.clone();
    apply(&mut p, &path, "clip.reverse", json!({"clip_id":id}));
    let frames =
        super::picture::video_pts(&tools, Path::new(&p.source_media.last().unwrap().path)).unwrap();
    assert!(frames.len() > 10);
    let at = call(&mut p, &path, "trace.output", json!({"at_ms":0}));
    assert_eq!(at["source_ms"], 1733);
}

#[test]
fn t5_nested_cloud_pictures_revalidate_every_parent_and_source_range() {
    use super::sync_preview as sync;
    let dir = tempfile::tempdir().unwrap();
    let mut p = sample(dir.path(), false);
    let sha = p.source_media[0].sha256_prefix.clone();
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
    let id = p.tracks[0].clips[0].clip_id.clone();
    p.tracks[0].clips[0].cloud_ref = Some(CloudClipRef {
        episode_id: 1,
        draft_id: "shot".into(),
        take_id: "take".into(),
        sha256: Some(sha.clone()),
        ..Default::default()
    });
    let board = json!({"episode_id":1,"delivery_fingerprint":"verified","items":[{"draft":"shot","take":"take","sha256":sha,
 "start":0,"end":2000,"selected":true,"proof":{"eligible":true,"approval_event_id":"approved","selection_revision":1}}]});
    sync::init(&mut p, [("1".into(), board)].into()).unwrap();
    let path = dir.path().join("p.json");
    assert!(sync::issues(&p).is_empty());
    apply(&mut p, &path, "clip.reverse", json!({"clip_id":id}));
    apply(
        &mut p,
        &path,
        "clip.freeze_frame",
        json!({"clip_id":id,"at_ms":800}),
    );
    assert!(sync::issues(&p).is_empty(), "二级派生也必须可以交接");
    assert!(super::media_index::sources(&p).is_ok());
    apply(&mut p, &path, "clip.reverse", json!({"clip_id":id}));
    assert!(!p.tracks[0].clips[0].reverse);
    assert!(sync::issues(&p).is_empty());
    p.workspace.episodes.get_mut("1").unwrap()["items"][0]["start"] = json!(500);
    assert!(!sync::issues(&p).is_empty());
    p.workspace.episodes.get_mut("1").unwrap()["items"][0]["start"] = json!(0);
    fs::write(&p.source_media[0].path, b"changed").unwrap();
    assert!(!sync::issues(&p).is_empty());
    assert!(super::media_index::sources(&p).is_err());
}
#[test]
fn t5_preview_checks_locks_before_encoding_and_reports_affected_layers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("p.json");
    let mut p = sample(dir.path(), false);
    let id = p.tracks[0].clips[0].clip_id.clone();
    let mut next = p.tracks[0].clips[0].clone();
    next.start_ms = 2000;
    next.clip_id = "locked".into();
    next.locked = true;
    p.tracks[0].clips.push(next);
    let a = json!({"clip_id":id,"at_ms":800});
    let before = json!(p);
    assert!(rpc::execute_on_loaded_project("clip.freeze_frame", &a, &mut p, &path).is_err());
    assert_eq!(json!(p), before);
    assert!(!ws::root(&path).join("picture").exists());
}

#[test]
fn t5_noninteger_millisecond_boundaries_reverse_exact_original_frames() {
    let d = tempfile::tempdir().unwrap();
    let tools = ffmpeg::resolve_ffmpeg_tools().unwrap();
    let file = d.path().join("frames.mp4");
    assert!(ffmpeg::make_command(&tools.ffmpeg_bin)
        .args([
            "-nostdin",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=128x96:r=30:d=2",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-qp",
            "0"
        ])
        .arg(&file)
        .status()
        .unwrap()
        .success());
    let mut p = init_project_from_media(None, ffmpeg::probe_media(&tools, &file).unwrap());
    let c = &mut p.tracks[0].clips[0];
    c.source_in_ms = 67;
    c.duration_ms = 1000;
    let id = c.clip_id.clone();
    let path = d.path().join("p.json");
    apply(&mut p, &path, "clip.reverse", json!({"clip_id":id}));
    let decode = |file: &Path| {
        let mut cmd = ffmpeg::make_command(&tools.ffmpeg_bin);
        cmd.args(["-nostdin", "-v", "error", "-i"])
            .arg(file)
            .args(["-an", "-pix_fmt", "yuv420p", "-f", "rawvideo", "-"]);
        super::regression::small_output(cmd).unwrap()
    };
    let source = decode(&file);
    let reversed = decode(Path::new(&p.source_media.last().unwrap().path));
    let n = 128 * 96 * 3 / 2;
    assert_eq!(reversed.len(), 30 * n);
    for (i, actual) in reversed.chunks_exact(n).enumerate() {
        same_frame(actual, &source[(31 - i) * n..(32 - i) * n]);
    }
    let pos = call(&mut p, &path, "trace.output", json!({"at_ms":133}));
    assert_eq!(pos["source_ms"], 900);
}

#[test]
fn t5_same_fingerprint_cannot_mask_revoked_take_or_replaced_source() {
    use super::{cloud::*, nle_export::verify_selection, sync_preview};
    let raw = json!({"episode_id":3,"delivery_fingerprint":"same","edition_id":"ed","items":[{
      "draft_id":"scene","take_id":"take","status":"active","eligible":true,"selection_revision":1,
      "approval_event_id":"approved","sha256":"a".repeat(64),"selection":{"take_id":"take","start_ms":10,"end_ms":800},
      "candidates":[{"take_id":"take","video_url":"/v.mp4","status":"ready"}]
    }]});
    let parsed: TakeBoardResponse = serde_json::from_value(raw.clone()).unwrap();
    let accepted = sync_preview::board(
        &parsed,
        &resolve_board_clips(3, 1, &parsed, ClipScope::Selected, false),
    );
    let mut refresh = raw.clone();
    refresh["items"][0]["candidates"][0]["video_url"] = json!("/fresh.mp4");
    verify_selection(&accepted, 3, refresh).unwrap();
    for (key, value) in [
        ("eligible", json!(false)),
        ("sha256", json!("b".repeat(64))),
        ("approval_event_id", Value::Null),
        ("selection_revision", json!(2)),
        ("reasons", json!(["forbidden"])),
    ] {
        let mut changed = raw.clone();
        changed["items"][0][key] = value;
        assert_eq!(
            verify_selection(&accepted, 3, changed).unwrap_err().code,
            "CLOUD_SOURCE_DRIFTED"
        );
    }
    assert!(verify_selection(&accepted, 4, raw).is_err());
}

#[test]
fn t5_real_qc_distinguishes_planned_hold_from_extra_frozen_frames() {
    let dir = tempfile::tempdir().unwrap();
    let mut p = sample(dir.path(), false);
    let path = dir.path().join("p.json");
    let id = p.tracks[0].clips[0].clip_id.clone();
    apply(
        &mut p,
        &path,
        "clip.freeze_frame",
        json!({"clip_id":id,"at_ms":825}),
    );
    assert_eq!(p.tracks[0].clips[1].start_ms, 800);
    assert_eq!(p.tracks[0].clips[2].source_in_ms, 800);
    let tools = ffmpeg::resolve_ffmpeg_tools().unwrap();
    for extra in [0, 15] {
        let file = dir.path().join(format!("hold-{extra}.mp4"));
        let vf = format!(
            "setpts='if(gte(N,21),PTS+{},PTS)',fps=25,trim=end_frame=100",
            49 + extra
        );
        assert!(ffmpeg::make_command(&tools.ffmpeg_bin)
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=256x144:r=25:d=2.2",
                "-vf",
                &vf,
                "-c:v",
                "libx264",
                "-qp",
                "0",
                "-preset",
                "ultrafast"
            ])
            .arg(&file)
            .status()
            .unwrap()
            .success());
        let issues = super::shot_qc::planned_scan(&tools, &file, &p).unwrap();
        if extra == 0 {
            assert!(issues.is_empty(), "{issues:?}")
        } else {
            assert!(
                issues
                    .iter()
                    .any(|v| v.kind == "freeze_frame" && v.end_ms > 2800),
                "{issues:?}"
            )
        }
    }
}
#[test]
fn t5_first_and_last_frames_keep_full_source() {
    for at in [0, 40, 1960] {
        let dir = tempfile::tempdir().unwrap();
        let mut p = sample(dir.path(), false);
        let id = p.tracks[0].clips[0].clip_id.clone();
        let path = dir.path().join("p.json");
        apply(
            &mut p,
            &path,
            "clip.freeze_frame",
            json!({"clip_id":id,"at_ms":at}),
        );
        let clips = &p.tracks[0].clips;
        let still = clips
            .iter()
            .find(|c| super::picture::frozen(&p, c))
            .unwrap();
        assert_eq!(still.start_ms, at);
        assert_eq!(p.total_duration_ms(), 4000);
        assert_eq!(
            clips
                .iter()
                .filter(|c| c.media_id == p.source_media[0].media_id)
                .map(|c| c.duration_ms)
                .sum::<u64>(),
            2000
        );
        let actual = frame(&p.find_media(&still.media_id).unwrap().path, 0.);
        let source = frame(&p.source_media[0].path, at as f64 / 1000.);
        let avg = actual
            .iter()
            .zip(&source)
            .map(|(a, b)| a.abs_diff(*b) as f64)
            .sum::<f64>()
            / source.len() as f64;
        assert!(avg < 4., "{at}: {avg}");
    }
}
