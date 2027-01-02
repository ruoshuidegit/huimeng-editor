//! 素材身份、可定位的区间证据、重连与迁移。无模型分析只调用 FFmpeg。
use super::{model::*, workspace as ws};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

type Result<T> = std::result::Result<T, EditorError>;
pub fn required<'a>(v: &'a Value, k: &str) -> Result<&'a str> {
    v[k].as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| EditorError::invalid_input(format!("缺少 {k}")))
}
pub(super) fn content_identity(p: &ProjectFile, media: &MediaAsset) -> Result<String> {
    let path = Path::new(&media.path);
    let sha = super::delivery::fingerprint(path)?;
    if media.size_bytes != fs::metadata(path).map_err(ws::io_error)?.len()
        || (media.sha256_prefix.len() == 64 && media.sha256_prefix != sha)
        || p.workspace
            .identities
            .get(&media.media_id)
            .is_some_and(|old| *old != sha)
    {
        return Err(EditorError::new(
            "SOURCE_CHANGED",
            409,
            "原片已变化，请重新核对或重连",
        ));
    }
    Ok(sha)
}

/// 派生片只改变取材方式。逐级复核实际文件和父子关系，云端始终批准的是原片及其选片区间。
pub(super) fn lineage(
    p: &ProjectFile,
    media: &MediaAsset,
    hash: &str,
) -> Result<(String, Option<(u64, u64)>)> {
    let mut id = media.media_id.as_str();
    let mut sha = hash.to_owned();
    let mut range = None;
    let mut seen = BTreeSet::new();
    while seen.insert(id) {
        let (parent, expected, start, end) = match (
            p.workspace.edits.picture.get(id),
            p.workspace.guidance.derived.get(id),
        ) {
            (Some(o), None) if o.derived_sha256 == sha => {
                if let Some(file) = &o.still {
                    if o.still_sha256.as_ref() != Some(&super::delivery::fingerprint(file)?) {
                        return Err(ws::conflict());
                    }
                }
                (&o.parent, Some(&o.sha256), o.source_in_ms, o.source_end_ms)
            }
            (None, Some(d)) => (
                &d.parent,
                None,
                d.source_start,
                d.source_start
                    .checked_add(d.source_length)
                    .ok_or_else(ws::conflict)?,
            ),
            (None, None) => return Ok((sha, range)),
            _ => return Err(ws::conflict()),
        };
        let source = p.find_media(parent).ok_or_else(ws::conflict)?;
        if start >= end || end > source.duration_ms.saturating_add(1) {
            return Err(ws::conflict());
        }
        sha = content_identity(p, source)?;
        if expected.is_some_and(|h| h != &sha) {
            return Err(ws::conflict());
        }
        id = parent;
        range = Some((start, end));
    }
    Err(ws::conflict())
}

pub fn identity(p: &ProjectFile, media: &MediaAsset) -> Result<String> {
    let sha = content_identity(p, media)?;
    let (root, _) = lineage(p, media, &sha)?;
    for c in p
        .tracks
        .iter()
        .flat_map(|t| &t.clips)
        .filter(|c| c.media_id == media.media_id)
    {
        if let Some(expected) = c
            .cloud_ref
            .as_ref()
            .and_then(|r| r.sha256.as_deref())
            .filter(|v| v.len() == 64)
        {
            if !root.eq_ignore_ascii_case(expected) {
                return Err(ws::conflict());
            }
        }
    }
    Ok(sha)
}

pub fn sources(p: &ProjectFile) -> Result<BTreeMap<String, String>> {
    let mut result = BTreeMap::new();
    for id in p.tracks.iter().flat_map(|t| &t.clips).map(|c| &c.media_id) {
        if result.contains_key(id) {
            continue;
        }
        let m = p.find_media(id).ok_or_else(ws::conflict)?;
        result.insert(id.clone(), identity(p, m)?);
    }
    for clip in p
        .audio_clips
        .iter()
        .filter(|clip| !clip.muted && clip.volume > 0.)
    {
        result.insert(
            format!("audio:{}", clip.clip_id),
            super::delivery::fingerprint(Path::new(&clip.path))?,
        );
    }
    if let Some(path) = p
        .ending_preset
        .as_ref()
        .filter(|e| e.enabled)
        .and_then(|x| x.ending_sfx_path.as_deref())
    {
        result.insert(
            "ending".into(),
            super::delivery::fingerprint(Path::new(path))?,
        );
    }
    Ok(result)
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct Index {
    project: String,
    sha256: String,
    capability: String,
    version: String,
    params: String,
    covered: Vec<(u64, u64)>,
    observations: Vec<Value>,
}
fn gaps(covered: &[(u64, u64)], a: u64, b: u64) -> Vec<(u64, u64)> {
    let mut v = vec![];
    let mut cursor = a;
    for &(s, e) in covered {
        if s >= b {
            break;
        }
        if s > cursor {
            v.push((cursor, s))
        }
        cursor = cursor.max(e);
    }
    if cursor < b {
        v.push((cursor, b))
    }
    v
}
fn scan(
    path: &Path,
    cap: &str,
    fps: f64,
    a: u64,
    b: u64,
    tools: &super::ffmpeg::FfmpegTools,
) -> Result<Value> {
    let mut cmd = super::ffmpeg::make_command(&tools.ffmpeg_bin);
    // 非整帧起点仍要检查覆盖该起点的帧。按实际读到的结束时间判定尾部覆盖。
    let from = if cap == "picture" && fps > 0. {
        ((a as f64 * fps / 1000.).floor() * 1000. / fps).floor() as u64
    } else {
        a
    };
    let from = from.min(a);
    cmd.args([
        "-nostdin",
        "-hide_banner",
        "-nostats",
        "-xerror",
        "-ss",
        &format!("{:.3}", from as f64 / 1000.),
        "-i",
    ])
    .arg(path)
    .args(["-t", &format!("{:.3}", (b - from) as f64 / 1000.)]);
    let duration = format!("{:.3}", (b - from) as f64 / 1000.);
    match cap {
        "picture" => {
            cmd.args([
                "-map","0:V:0","-an",
                "-vf",
                &format!("trim=duration={duration},blackdetect=d=0.04:pix_th=0.1,freezedetect=n=-50dB:d=0.4,showinfo"),
            ]);
        }
        "audio" => {
            cmd.args([
                "-vn",
                "-af",
                &format!("atrim=duration={duration},silencedetect=noise=-42dB:d=0.12,volumedetect,ashowinfo"),
            ]);
        }
        _ => {
            return Err(EditorError::invalid_input(
                "仅支持 picture 与 audio 区间分析，其他能力可登记人工观察",
            ))
        }
    }
    cmd.args(["-f", "null", "-"]);
    let log = super::regression::inspect_log(cmd)?;
    let mut covered_until = 0.0_f64;
    let mut events = vec![];
    for l in log.lines() {
        let field = |key: &str| {
            l.split_once(key)?
                .1
                .split_whitespace()
                .next()?
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite())
        };
        if let Some(pts) = field("pts_time:") {
            let frame_len = if cap == "picture" {
                field("duration_time:")
                    .filter(|n| *n > 0.)
                    .unwrap_or(1. / fps.max(1.))
            } else {
                field("nb_samples:").unwrap_or(0.) / field("rate:").unwrap_or(1.).max(1.)
            };
            if pts > covered_until + 0.001 {
                return Err(EditorError::invalid_input("解码存在时间缺口"));
            }
            covered_until = covered_until.max(pts + frame_len);
        }
        for key in [
            "black_start:",
            "black_end:",
            "freeze_start:",
            "freeze_end:",
            "silence_start:",
            "silence_end:",
            "mean_volume:",
            "max_volume:",
        ] {
            if let Some((_, right)) = l.split_once(key) {
                if let Some(x) = right
                    .split_whitespace()
                    .next()
                    .and_then(|x| x.parse::<f64>().ok())
                    .filter(|x| x.is_finite())
                {
                    events.push(if key.contains("volume") {
                        json!({"kind":key.trim_end_matches(':'),"db":x})
                    } else {
                        json!({"kind":key.trim_end_matches(':'),"at_ms":(from+(x.max(0.)*1000.) as u64).clamp(a,b)})
                    });
                }
            }
        }
    }
    if covered_until <= 0. || (covered_until * 1000.).round() < (b - from) as f64 {
        return Err(EditorError::invalid_input("解码覆盖不足，保留未核区间"));
    }
    Ok(
        json!({"id":uuid::Uuid::new_v4().to_string(),"source":"ffmpeg","start_ms":a,"end_ms":b,"events":events}),
    )
}
/// 求实际实例在指定祖先素材上的半开取材区间。曲线片按控制点反投影，
/// 倒放按显示帧定位，定格的多秒输出只占源素材的一帧。
fn ancestor_range(p: &ProjectFile, c: &TrackClip, requested: &str) -> Result<Option<(u64, u64)>> {
    let mut id = c.media_id.as_str();
    let mut a = c.source_in_ms;
    let mut b = a.checked_add(c.source_used_ms()).ok_or_else(ws::conflict)?;
    for _ in 0..=p.workspace.edits.picture.len() + p.workspace.guidance.derived.len() {
        if a >= b {
            return Ok(None);
        }
        if id == requested {
            return Ok(Some((a, b)));
        }
        if let Some(d) = p.workspace.guidance.derived.get(id) {
            let map = super::time_map::TimeMap {
                start: d.source_start,
                end: d
                    .source_start
                    .checked_add(d.source_length)
                    .ok_or_else(ws::conflict)?,
                output: 0,
                duration: d.duration,
                points: &d.points,
            };
            a = map.source_at(a).ok_or_else(ws::conflict)?;
            b = if b >= d.duration {
                map.end
            } else {
                map.source_at(b).ok_or_else(ws::conflict)?.max(a + 1)
            };
            id = &d.parent;
        } else if let Some(o) = p.workspace.edits.picture.get(id) {
            let m = p.find_media(&o.parent).ok_or_else(ws::conflict)?;
            let first = o.position(a, m);
            let last = o.position(b - 1, m);
            a = last.min(first);
            b = first
                .max(last)
                .saturating_add(o.frame_ms)
                .min(o.source_end_ms);
            id = &o.parent;
        } else {
            return Ok(None);
        }
    }
    Err(ws::conflict())
}

fn index(p: &ProjectFile, path: &Path, method: &str, args: &Value) -> Result<Value> {
    let m = p
        .find_media(required(args, "media_id")?)
        .ok_or_else(|| EditorError::not_found("素材不存在"))?;
    let sha = identity(p, m)?;
    let cap = args["capability"].as_str().unwrap_or("picture");
    ws::checked_id(cap)?;
    if ["start_ms", "end_ms", "offset"]
        .iter()
        .any(|k| args.get(k).is_some_and(|v| !v.is_u64()))
    {
        return Err(EditorError::invalid_input("区间及偏移必须是非负整数"));
    }
    let a = args["start_ms"].as_u64().unwrap_or(0);
    let b = args["end_ms"].as_u64().unwrap_or(m.duration_ms);
    if b <= a || b > m.duration_ms {
        return Err(EditorError::invalid_input("超出素材范围"));
    }
    let params = ws::digest(&args["options"])?;
    let version = if matches!(cap, "audio" | "picture") {
        "ffmpeg-2"
    } else {
        "observed-1"
    };
    let home = ws::root(path).join("index");
    let key = ws::digest(&(&p.project_id, &sha, cap, version, &params))?;
    let file = home.join(format!("{key}.json"));
    let _l = ws::lock(&file.with_extension("lock"))?;
    let mut idx: Index = if file.exists() {
        ws::read(&file)?
    } else {
        // 旧版按固定 120ms 容差记录了覆盖，保留人工证据，机器结果按新规则重验。
        let old_key = ws::digest(&(&p.project_id, &sha, cap, "ffmpeg-1", &params))?;
        let old = home.join(format!("{old_key}.json"));
        let mut observations = vec![];
        if version == "ffmpeg-2" && old.is_file() {
            let prior: Index = ws::read(&old)?;
            if prior.project == p.project_id
                && prior.sha256 == sha
                && prior.capability == cap
                && prior.params == params
            {
                observations = prior
                    .observations
                    .into_iter()
                    .filter(|v| v["source"] == "human")
                    .collect();
            }
        }
        Index {
            project: p.project_id.clone(),
            sha256: sha.clone(),
            capability: cap.into(),
            version: version.into(),
            params: params.clone(),
            observations,
            ..Default::default()
        }
    };
    if idx.project != p.project_id
        || idx.sha256 != sha
        || idx.version != version
        || idx.params != params
        || idx.capability != cap
    {
        return Err(ws::conflict());
    }
    if args["index_revision"]
        .as_str()
        .is_some_and(|rev| ws::digest(&idx).ok().as_deref() != Some(rev))
    {
        return Err(ws::conflict());
    }
    let mut computed = vec![];
    let mut errors = vec![];
    if method == "observation.record" {
        let at = args["at_ms"]
            .as_u64()
            .filter(|t| a <= *t && *t < b)
            .ok_or_else(|| EditorError::invalid_input("请指定观察帧"))?;
        if required(args, "sha256")? != sha {
            return Err(ws::conflict());
        }
        let text = required(args, "text")?;
        if text.chars().count() > 500 {
            return Err(EditorError::invalid_input("单次观察最多 500 字"));
        }
        idx.observations.push(json!({"id":uuid::Uuid::new_v4().to_string(),"source":"human","at_ms":at,"text":text,"corrects":args["corrects"],"recorded_at":now_iso()}));
    } else if method == "analysis.request" {
        let missing = gaps(&idx.covered, a, b);
        if !missing.is_empty() {
            let tools = super::ffmpeg::resolve_ffmpeg_tools()?;
            for (start, end) in missing {
                let mut s = start;
                while s < end {
                    let e = (s + 60000).min(end);
                    match scan(Path::new(&m.path), cap, m.fps, s, e, &tools) {
                        Ok(record) => {
                            idx.covered.push((s, e));
                            idx.observations.push(record);
                            computed.push((s, e));
                        }
                        Err(error) => errors.push(json!({"range":[s,e],"error":error.message})),
                    }
                    s = e;
                }
            }
            idx.covered = super::draft::merge_intervals(idx.covered);
        }
    }
    if method != "media.query" {
        ws::check_base(path, p)?;
        if identity(p, m)? != sha {
            return Err(ws::conflict());
        }
        ws::write(&file, &idx)?;
    }
    let missing = gaps(&idx.covered, a, b);
    let hits: Vec<_> = idx
        .observations
        .iter()
        .filter(|o| {
            if let Some(t) = o["at_ms"].as_u64() {
                a <= t && t < b
            } else {
                o["start_ms"].as_u64().is_some_and(|s| s < b)
                    && o["end_ms"].as_u64().is_some_and(|e| e > a)
            }
        })
        .collect();
    let mut used=vec![];
    let mut instances=vec![];
    let mut checked=BTreeSet::new();
    for c in p.tracks.iter().flat_map(|t|&t.clips){
        let Some((s,e))=ancestor_range(p,c,&m.media_id)? else{continue};
        let e=e.min(m.duration_ms);
        if e<=s{continue}
        if c.media_id!=m.media_id&&checked.insert(&c.media_id){
            identity(p,p.find_media(&c.media_id).ok_or_else(ws::conflict)?)?;
        }
        used.push((s,e));
        let ranges=p.project_interval_across_time_jumps(c.start_ms,c.end_ms()).into_iter().map(|(s,e,_)|[s,e]).collect::<Vec<_>>();
        instances.push(json!({"clip_id":c.clip_id,"media_id":c.media_id,"source_in_ms":s,"source_end_ms":e,
            "start_ms":c.start_ms,"end_ms":c.end_ms(),"output_ranges":ranges,"origin":c.cloud_ref,
            "reverse":c.reverse,"held":super::picture::frozen(p,c)}));
    }
    let coverage = if missing.is_empty() {
        "full"
    } else if missing != [(a, b)] {
        "partial"
    } else if hits.is_empty() {
        "none"
    } else {
        "sampled"
    };
    let rev = ws::digest(&idx)?;
    let offset = args["offset"].as_u64().unwrap_or(0) as usize;
    let view: Vec<_> = hits.iter().skip(offset).take(100).collect();
    Ok(
        json!({"media_id":m.media_id,"sha256":sha,"index_revision":rev,"capability":cap,"version":version,
        "coverage":coverage,"covered":idx.covered,"time_unit":"ms","params_digest":params,
        "stream":{"source_clock":m.source_clock,"fps":m.fps,"width":m.width,"height":m.height,"duration_ms":m.duration_ms,"has_audio":m.has_audio},
        "instances":instances,
        "computed":computed,"gaps":missing,"errors":errors,"records":view,
        "total":hits.len(),"used":used,"unused":gaps(&super::draft::merge_intervals(used.clone()),a,b),
        "unknown":!missing.is_empty(),"candidates":if args["match"]=="candidates"{missing.clone()}else{vec![]}}),
    )
}

fn trace(p: &ProjectFile, t: u64) -> Result<Value> {
    use super::time_map::{picture_at, PicturePosition};
    match picture_at(p, t) {
        Some(PicturePosition::Clip {
            clip_id,
            project_ms,
            held,
        }) => {
            let clip = p
                .primary_video_track()
                .unwrap()
                .clips
                .iter()
                .find(|c| c.clip_id == clip_id)
                .unwrap();
            let mut media_id = clip.media_id.as_str();
            let mut source = clip.source_in_ms
                + ((project_ms - clip.start_ms) as f64 * clip.speed).round() as u64;
            (media_id,source)=super::picture::original(p,media_id,source)?;
            for snap in p.undo_stack.iter().rev() {
                let Some(id) = &snap.polish_draft_id else {
                    continue;
                };
                let Some(d) = p.pending_drafts.iter().find(|d| &d.draft_id == id) else {
                    continue;
                };
                let [EditOp::SmartPolish { plan }] = d.ops.as_slice() else {
                    continue;
                };
                if let Some(choice) = plan
                    .decisions
                    .iter()
                    .find(|c| c.rendered_media_id.as_deref() == Some(media_id))
                {
                    if let Some(old) = snap
                        .tracks
                        .iter()
                        .flat_map(|t| &t.clips)
                        .find(|c| c.clip_id == choice.clip_id)
                    {
                        let map = super::time_map::TimeMap {
                            start: choice.start_ms,
                            end: choice.end_ms,
                            output: 0,
                            duration: choice.duration_ms,
                            points: &choice.points,
                        };
                        let old_time = map.source_at(source).ok_or_else(ws::conflict)?;
                        source = old.source_in_ms
                            + ((old_time - old.start_ms) as f64 * old.speed).round() as u64;
                        (media_id,source)=super::picture::original(p,&old.media_id,source)?;
                    }
                }
            }
            let media = p.find_media(media_id).ok_or_else(ws::conflict)?;
            Ok(
                json!({"kind":"clip","clip_id":clip_id,"media_id":media_id,"sha256":identity(p,media)?,"project_ms":project_ms,"source_ms":source,"held":held||super::picture::frozen(p,clip),"reverse":clip.reverse,"origin":clip.cloud_ref}),
            )
        }
        Some(PicturePosition::Gap) => Ok(json!({"kind":"gap"})),
        Some(PicturePosition::InsertedBlack) => Ok(json!({"kind":"planned_black"})),
        None => Err(EditorError::invalid_input("播放头超出成片范围")),
    }
}

fn files_under(dir: &Path, files: &mut Vec<PathBuf>, depth: usize) -> Result<()> {
    if depth > 24 || files.len() > 50000 {
        return Err(EditorError::invalid_input("目录过大，请缩小重连范围"));
    }
    for e in fs::read_dir(dir).map_err(ws::io_error)? {
        let e = e.map_err(ws::io_error)?;
        let t = e.file_type().map_err(ws::io_error)?;
        if t.is_symlink() || e.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        if t.is_dir() {
            files_under(&e.path(), files, depth + 1)?
        } else if t.is_file()
            && e.path().extension().is_some_and(|v| {
                matches!(
                    v.to_string_lossy().to_ascii_lowercase().as_str(),
                    "mp4"
                        | "mov"
                        | "mkv"
                        | "avi"
                        | "webm"
                        | "m4v"
                        | "mp3"
                        | "wav"
                        | "m4a"
                        | "ogg"
                        | "aac"
                        | "flac"
                )
            })
        {
            files.push(e.path());
        }
    }
    Ok(())
}
fn inventory(p: &ProjectFile) -> Value {
    let items:Vec<_>=p.source_media.iter().map(|m|{
        let path=Path::new(&m.path);
        let mut sha=None;
        let status=match fs::File::open(path){
            Err(e) if e.kind()==std::io::ErrorKind::PermissionDenied=>"no_permission",
            Err(e) if e.kind()==std::io::ErrorKind::NotFound=>"offline",
            Err(_)=>"unreadable",
            Ok(_) =>match identity(p,m){
                Err(e) if matches!(e.code.as_str(),"SOURCE_CHANGED"|"PROJECT_CHANGED")=>"changed",
                Err(_)=>"unreadable",
                Ok(hash)=>{
                    sha=Some(hash);
                    if m.sha256_prefix.len()!=64&&!p.workspace.identities.contains_key(&m.media_id){"unverified"}
                    else if let Some(v)=&m.preview{
                        if v.poster_path.iter().chain(v.filmstrip_path.iter()).any(|f|!Path::new(f).is_file()){"proxy_missing"}
                        else if v.proof.is_none()||v.proof!=super::ffmpeg::preview_proof(v,&m.sha256_prefix){"proxy_mismatch"}
                        else{"online"}
                    }else{"online"}
                }
            }
        };
        json!({"media_id":m.media_id,"file":path.file_name().unwrap_or_default().to_string_lossy(),"status":status,"sha256":sha})
    }).collect();
    json!({"items":items})
}
fn relink(p: &mut ProjectFile, args: &Value) -> Result<Value> {
    let dir = Path::new(required(args, "directory")?)
        .canonicalize()
        .map_err(ws::io_error)?;
    if !dir.is_dir() || dir.parent().is_none() {
        return Err(EditorError::invalid_input("请选择具体素材目录"));
    }
    let mut files = vec![];
    files_under(&dir, &mut files, 0)?;
    files.sort();
    let mut matches = BTreeMap::<String, Vec<PathBuf>>::new();
    let sizes: BTreeSet<_> = p.source_media.iter().map(|m| m.size_bytes).collect();
    for path in files {
        if sizes.contains(&fs::metadata(&path).map_err(ws::io_error)?.len()) {
            matches
                .entry(super::delivery::fingerprint(&path)?)
                .or_default()
                .push(path);
        }
    }
    let mut proposals = vec![];
    let mut moves = BTreeMap::new();
    for m in &p.source_media {
        if Path::new(&m.path).is_file() && identity(p, m).is_ok() {
            continue;
        }
        let expected = p
            .workspace
            .identities
            .get(&m.media_id)
            .unwrap_or(&m.sha256_prefix);
        let choices = matches.get(expected).cloned().unwrap_or_default();
        if choices.len() == 1 {
            moves.insert(m.media_id.clone(), choices[0].clone());
        } else if let Some(i) = args["choices"][&m.media_id].as_u64() {
            moves.insert(
                m.media_id.clone(),
                choices.get(i as usize).ok_or_else(ws::conflict)?.clone(),
            );
        }
        proposals
            .push(json!({"media_id":m.media_id,"choices":choices,"unverified":expected.len()!=64}));
    }
    let token = ws::digest(&(&p.project_id, p.write_seq.get(), &dir, &proposals, &moves))?;
    if args["confirm"] == true {
        if required(args, "plan")? != token || moves.is_empty() {
            return Err(ws::conflict());
        }
        let old = ws::SourceState::capture(p);
        push_project_snapshot(p, "按摘要重连素材");
        p.undo_stack.last_mut().unwrap().source_state = Some(old);
        for media in &mut p.source_media {
            if let Some(path) = moves.get(&media.media_id) {
                media.path = path.display().to_string();
                media.preview = None;
            }
        }
        p.revision += 1;
        p.touch();
    }
    Ok(
        json!({"plan":token,"matches":proposals,"relinked":if args["confirm"]==true{moves.len()}else{0}}),
    )
}

fn media_field(k: &str) -> bool {
    matches!(
        k,
        "path" | "still" | "ending_sfx_path" | "local_bed_path" | "local_music_path" | "portrait_path"
    )
}
/// 换机后只重定位随片媒体，不在其他目录按文件名猜测。
pub fn rebase_copy(path: &Path, p: ProjectFile) -> Result<ProjectFile> {
    fn visit(
        data: &mut Value,
        home: &Path,
        portable: bool,
        verified: &mut BTreeSet<PathBuf>,
    ) -> Result<()> {
        match data {
            Value::Array(a) => {
                for v in a {
                    visit(v, home, portable, verified)?;
                }
            }
            Value::Object(o) => {
                for (k, v) in o {
                    if media_field(k) && v.is_string() {
                        let val = v.as_str().unwrap();
                        let mut parts = val.rsplit(['/', char::from(92)]);
                        let Some(name) = parts.next() else { continue };
                        if parts.next() != Some("Media") {
                            continue;
                        }
                        let Some((sha, ext)) = name.split_once('.') else {
                            continue;
                        };
                        if sha.len() != 64
                            || !sha.bytes().all(|x| x.is_ascii_hexdigit())
                            || !ext.bytes().all(|x| x.is_ascii_alphanumeric())
                        {
                            continue;
                        }
                        let file = home.join("Media").join(name);
                        if !portable
                            && (!file.is_file() || dunce::simplified(Path::new(val)) == file)
                        {
                            continue;
                        }
                        if file.is_symlink() || home.join("Media").is_symlink() {
                            return Err(ws::conflict());
                        }
                        // 普通副本只重连随目录移动、由复制器按完整摘要命名的文件。
                        // 不接管外部原片，不把同名替换当成已验证的随片媒体。
                        if !portable && !verified.contains(&file) {
                            if !super::delivery::fingerprint(&file)
                                .is_ok_and(|digest| digest == sha)
                            {
                                continue;
                            }
                            verified.insert(file.clone());
                        }
                        *v = json!(file);
                    } else {
                        visit(v, home, portable, verified)?;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    if !p.workspace.portable && !parent.join("Media").is_dir() {
        return Ok(p);
    }
    let mut raw = json!(p);
    let mut verified = BTreeSet::new();
    if p.workspace.portable {
        // 随片副本沿用写出时的规范路径格式，避免 Windows 重开后工程摘要改变。
        visit(
            &mut raw,
            &parent.canonicalize().map_err(ws::io_error)?,
            true,
            &mut verified,
        )?;
    } else {
        let home = dunce::canonicalize(parent).map_err(ws::io_error)?;
        // 普通工程只重定位剪辑素材，保留历史签收、封存与交接文件的原始路径。
        for key in [
            "source_media",
            "audio_clips",
            "ending_preset",
            "cloud_characters",
            "score_plan",
            "undo_stack",
            "redo_stack",
        ] {
            if let Some(value) = raw.get_mut(key) {
                visit(value, &home, false, &mut verified)?;
            }
        }
        if let Some(picture) = raw.pointer_mut("/workspace/edits/picture") {
            visit(picture, &home, false, &mut verified)?;
        }
        if verified.is_empty() {
            return Ok(p);
        }
    }
    serde_json::from_value(raw).map_err(|_| ws::conflict())
}

fn transfer_observations(from: &Path, to: &Path, project: &str) -> Result<()> {
    let home = ws::root(from).join("index");
    if !home.is_dir() {
        return Ok(());
    }
    ws::dir(&home)?;
    let dest = ws::root(to).join("index");
    ws::dir(&dest)?;
    for f in fs::read_dir(home).map_err(ws::io_error)? {
        let f = f.map_err(ws::io_error)?;
        if !f.file_type().map_err(ws::io_error)?.is_file()
            || f.path().extension().is_none_or(|e| e != "json")
        {
            continue;
        }
        let idx: Index = ws::read(&f.path())?;
        if idx.project == project && idx.observations.iter().any(|v| v["source"] == "human") {
            ws::write(&dest.join(f.file_name()), &idx)?;
        }
    }
    Ok(())
}

/// 迁移副本中只改写工程已知的路径字段，不能把字幕正文当作路径。
fn paths(value: &mut Value, from: &Path, dest: &Path, portable: bool) -> Result<()> {
    match value {
        Value::Array(a) => {
            for v in a {
                paths(v, from, dest, portable)?
            }
        }
        Value::Object(obj) => {
            for (k, v) in obj {
                if media_field(k) && v.is_string() {
                    let raw = v.as_str().unwrap();
                    if raw.is_empty() {
                        continue;
                    }
                    let src = from.join(raw);
                    if portable {
                        let ext = src.extension().unwrap_or_default().to_string_lossy();
                        if !matches!(
                            ext.to_lowercase().as_str(),
                            "mov"
                                | "mp4"
                                | "webm"
                                | "mkv"
                                | "avi"
                                | "m4v"
                                | "flac"
                                | "wav"
                                | "aac"
                                | "m4a"
                                | "mp3"
                                | "ogg"
                                | "opus"
                                | "jpg"
                                | "jpeg"
                                | "webp"
                                | "png"
                                | "bmp"
                                | "gif"
                        ) {
                            return Err(EditorError::invalid_input(
                                "交接仅复制已识别的音视频和图像素材",
                            ));
                        }
                        let hash = super::delivery::fingerprint(&src)?;
                        let dst = dest.join("Media").join(format!("{hash}.{ext}"));
                        if !dst.exists() {
                            fs::copy(&src, &dst).map_err(ws::io_error)?;
                        }
                        if super::delivery::fingerprint(&dst)? != hash {
                            return Err(ws::conflict());
                        }
                        *v = json!(dst);
                    } else {
                        *v = json!(src);
                    }
                } else if k == "preview" && portable {
                    *v = Value::Null;
                } else {
                    paths(v, from, dest, portable)?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}
pub fn copy_project(path: &Path, p: &ProjectFile, args: &Value, portable: bool) -> Result<Value> {
    let base = path.canonicalize().map_err(ws::io_error)?;
    let target = if let Some(dir) = args["directory"].as_str() {
        PathBuf::from(dir)
    } else {
        super::projects::projects_root_dir()?
    };
    if !target.is_absolute() {
        return Err(EditorError::invalid_input("请指定绝对目录"));
    }
    let home = target.join(format!(
        "{}-{}",
        if portable { "transfer" } else { "upgrade" },
        uuid::Uuid::new_v4()
    ));
    if portable {
        sources(p)?;
    }
    ws::dir(&home.join("Media"))?;
    let home = home.canonicalize().map_err(ws::io_error)?;
    let mut raw = serde_json::to_value(p).map_err(|_| ws::conflict())?;
    if portable {
        raw["workspace"]["requests"] = json!({});
        // 迁移原始证据和历史，不迁移本机交付签收或外部交接目录。
        raw["workspace"].as_object_mut().ok_or_else(ws::conflict)?.remove("acceptance");
        for name in [
            "last_delivery",
            "last_render",
            "last_jianying_export",
            "last_nle_export",
            "last_clips_zip_export",
            "last_stems_export",
            "last_contact_sheets",
        ] {
            raw.as_object_mut().unwrap().remove(name);
        }
    }
    paths(&mut raw, base.parent().unwrap(), &home, portable)?;
    let mut next: ProjectFile = serde_json::from_value(raw).map_err(|_| ws::conflict())?;
    next.schema_version = SCHEMA_VERSION.into();
    next.write_seq = Default::default();
    next.workspace.portable = portable;
    next.workspace.origin = Some(super::render_store::digest(path)?);
    if portable {
        next.last_render = None;
        next.last_delivery = None;
        next.last_jianying_export = None;
        next.last_nle_export = None;
        next.last_clips_zip_export = None;
        next.last_stems_export = None;
        next.last_contact_sheets.clear();
    }
    let mut offline = vec![];
    for m in &mut next.source_media {
        let f = Path::new(&m.path);
        if !f.is_file() {
            offline.push(m.media_id.clone());
            continue;
        }
        if m.sha256_prefix.len() == 24 && super::ffmpeg::legacy_prefix(f)?.1 != m.sha256_prefix {
            return Err(ws::conflict());
        }
        let hash = super::delivery::fingerprint(f)?;
        if m.sha256_prefix.len() == 64 && hash != m.sha256_prefix {
            return Err(ws::conflict());
        }
        m.sha256_prefix = hash.clone();
        next.workspace.identities.insert(m.media_id.clone(), hash);
    }
    let dst = home.join("project.hmproj.json");
    for asset in &mut next.source_media {
        asset.preview = match p.find_media(&asset.media_id) {
            Some(src) if src.sha256_prefix == asset.sha256_prefix =>
                super::ffmpeg::copy_preview(path, &dst, &dst, src, false)?,
            _ => None,
        };
    }
    for version in &next.workspace.versions {
        super::review::copy_version(path, &dst, version)?;
    }
    transfer_observations(path, &dst, &p.project_id)?;
    ws::check_base(path, p)?;
    save_project_atomic(&dst, &next)?;
    let loaded = load_project(&dst)?;
    if ws::digest(&loaded)? != ws::digest(&next)? {
        return Err(EditorError::invalid_input("迁移副本重开后内容不一致"));
    }
    Ok(json!({"project_path":dst,"revision":next.revision,"offline":offline,"opened":false}))
}
pub fn handle(method: &str, args: &Value, p: &mut ProjectFile, path: &Path) -> Result<Value> {
    match method {
        "project.upgrade" | "project.portable" => {
            copy_project(path, p, args, method == "project.portable")
        }
        "media.inventory" => Ok(inventory(p)),
        "media.relink" => relink(p, args),
        "trace.output" => trace(p, args["at_ms"].as_u64().ok_or_else(ws::conflict)?),
        "cut.evaluate" => {
            let t = args["at_ms"].as_u64().ok_or_else(ws::conflict)?;
            let spans = super::draft::speech_protected_spans(p);
            let protected = spans.iter().any(|&(a, b)| a < t && t < b);
            Ok(
                json!({"at_ms":t,"protected":protected,"unknown":spans.is_empty(),"automatic_cut":false}),
            )
        }
        _ => index(p, path, method, args),
    }
}
