//! 封存审片与逐字段撤回。封存文件、批准记录与可重建裁图分开存放。
use super::media_index::required;
use super::{model::*, workspace as ws};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};
type Result<T> = std::result::Result<T, EditorError>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rect {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
}
impl Rect {
    pub fn valid(&self) -> bool {
        self.w > 0
            && self.h > 0
            && self.x as u32 + self.w as u32 <= 10000
            && self.y as u32 + self.h as u32 <= 10000
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Region {
    pub rect: Rect,
    pub version_id: String,
    pub frame_ms: u64,
    pub width: u32,
    pub height: u32,
    pub crop_id: String,
    #[serde(default)]
    pub sha256: Option<String>,
    #[serde(default)]
    pub clip_instance_id: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Version {
    pub id: String,
    pub artifact_id: String,
    pub revision: u64,
    pub sha256: String,
    pub timeline: String,
    pub parent: Option<String>,
    pub created_at: String,
    pub width: u32,
    pub height: u32,
    pub duration_ms: u64,
    #[serde(default)]
    pub fps: f64,
    #[serde(default)]
    pub has_audio: Option<bool>,
    #[serde(default)]
    pub time_jumps: Vec<(u64, u64)>,
    pub sources: BTreeMap<String, String>,
    pub manifest_hash: String,
}
pub fn version_dir(path: &Path, id: &str) -> Result<PathBuf> {
    let d = ws::root(path).join("versions").join(ws::checked_id(id)?);
    ws::dir(&d)?;
    Ok(d)
}
pub fn version<'a>(p: &'a ProjectFile, id: &str) -> Result<&'a Version> {
    p.workspace
        .versions
        .iter()
        .find(|v| v.id == id)
        .ok_or_else(|| EditorError::not_found("未找到对应的封存版本"))
}
pub fn movie(path: &Path, v: &Version) -> Result<PathBuf> {
    let d = version_dir(path, &v.id)?;
    let media = d.join("movie.mp4");
    let manifest = d.join("manifest.json");
    if media.is_symlink()
        || manifest.is_symlink()
        || super::delivery::fingerprint(&media)? != v.sha256
        || super::delivery::fingerprint(&manifest)? != v.manifest_hash
    {
        return Err(EditorError::new(
            "SEALED_VERSION_CHANGED",
            409,
            "封存文件缺失或发生变化",
        ));
    }
    let info: Value = ws::read(&manifest)?;
    if info["id"] != v.id
        || info["artifact"]["sha256"] != v.sha256
        || info["parent"]!=json!(v.parent)
        || info["sources"]!=json!(v.sources)
        || info["artifact"]["project_id"]!=info["project_id"]
        || info["artifact"]["revision"]!=v.revision
        || info["revision"] != v.revision
        || info["timeline"] != v.timeline
        || info["artifact"]["artifact_id"] != v.artifact_id
        || info["width"] != v.width
        || info["height"] != v.height
        || info["duration_ms"] != v.duration_ms
        || (v.fps > 0. && (info["fps"] != v.fps || info["time_jumps"] != json!(v.time_jumps)))
    {
        return Err(ws::conflict());
    }
    if let Some(expected)=info["artifact"]["finish"]["clock_sha256"].as_str(){
        if info["clock"]!=expected||v.sha256==expected{return Err(ws::conflict())}
    }
    if let Some(sha) = info["clock"].as_str() {
        let clock = d.join("clock.mov");
        if clock.is_symlink() || super::delivery::fingerprint(&clock)? != sha {
            return Err(ws::conflict());
        }
    }
    Ok(media)
}
pub fn copy_version(from: &Path, to: &Path, v: &Version) -> Result<()> {
    movie(from, v)?;
    let src = version_dir(from, &v.id)?;
    let dir = version_dir(to, &v.id)?;
    for name in ["movie.mp4", "manifest.json", "clock.mov"] {
        let f = src.join(name);
        if f.is_file() && !f.is_symlink() {
            fs::copy(f, dir.join(name)).map_err(ws::io_error)?;
        }
    }
    movie(to, v)?;
    Ok(())
}
fn seal(path: &Path, p: &mut ProjectFile, args: &Value) -> Result<Value> {
    let receipt = p
        .last_delivery
        .as_ref()
        .ok_or_else(|| EditorError::invalid_input("请先导出当前版本的 MP4"))?;
    let source = Path::new(&receipt.output_path);
    if super::delivery::for_file(p, source).is_none() {
        return Err(ws::conflict());
    }
    if let Some(existing) = p
        .workspace
        .versions
        .iter()
        .find(|v| v.artifact_id == receipt.artifact_id)
    {
        movie(path, existing)?;
        return Ok(json!(existing));
    }
    let id = uuid::Uuid::new_v4().to_string();
    let d = version_dir(path, &id)?;
    let dest = d.join("movie.mp4");
    fs::copy(source, &dest).map_err(ws::io_error)?;
    if super::delivery::fingerprint(&dest)? != receipt.sha256 {
        return Err(ws::conflict());
    }
    let tools = super::ffmpeg::resolve_ffmpeg_tools()?;
    let meta = super::ffmpeg::probe_media(&tools, &dest)?;
    let sources = super::media_index::sources(p)?;
    let timeline = hex::encode(super::av_sync::timeline_key(p)?);
    let parent = p.workspace.versions.last().map(|v| v.id.clone());
    let clock = super::render_store::copy_basis(p, path, &receipt.sha256, &d)?;
    let manifest = json!({"schema":1,"project_id":p.project_id,"revision":p.revision,"id":id,
        "parent":parent,"artifact":receipt,"write_seq":p.write_seq.get(),
        "decisions":p.workspace.decisions,"editorial":p.workspace.edits,"sound_style":p.workspace.sound_style,"episodes":p.workspace.episodes,"project_fps":p.fps,
        "guidance":p.workspace.guidance,"analysis":p.last_analysis,"review":p.review_notes,"render":p.last_render,
        "source_maps":p.pending_drafts.iter().filter(|d|d.status==DraftStatus::Applied).collect::<Vec<_>>(),"clock":clock,"timeline":timeline,"sources":sources,"media":p.source_media,
        "fps":meta.fps,"width":meta.width,"height":meta.height,"duration_ms":meta.duration_ms,
        "tracks":p.tracks,"overlays":p.overlays,"subtitles":p.subtitles,"audio_clips":p.audio_clips,
        "time_jumps":p.time_jump_shifts_ms(),"timing":super::post_finish::plan_cut_isolated_segments(p),
        "packaging":p.packaging,"audio_mix":p.audio_mix,"target_lufs":p.target_lufs,
        "engine":env!("CARGO_PKG_VERSION"),"encoder":tools.encoder,"ffmpeg":super::render_store::digest(&tools.ffmpeg_bin)?,
        "score_rules":ws::hash(include_bytes!("score_rules.json")),"expect":args["expect"]});
    ws::write(&d.join("manifest.json"), &manifest)?;
    let v = Version {
        id,
        revision: p.revision,
        artifact_id: receipt.artifact_id.clone(),
        sha256: receipt.sha256.clone(),
        timeline,
        parent,
        created_at: now_iso(),
        width: meta.width,
        height: meta.height,
        duration_ms: meta.duration_ms,
        fps: meta.fps,
        has_audio: Some(meta.has_audio),
        time_jumps: p.time_jump_shifts_ms(),
        sources,
        manifest_hash: super::delivery::fingerprint(&d.join("manifest.json"))?,
    };
    p.workspace.versions.push(v.clone());
    p.touch();
    Ok(json!(v))
}
/// 区域使用封存成片坐标，可编辑对象使用工程坐标。中间插黑没有对应的原片。
pub fn check_target(p: &ProjectFile, r: &Region, kind: &str, id: &str) -> Result<()> {
    let v = version(p, &r.version_id)?;
    if v.revision != p.revision || v.timeline != hex::encode(super::av_sync::timeline_key(p)?) {
        return Err(ws::conflict());
    }
    let mut t = r.frame_ms;
    for (cut, added) in p.time_jump_shifts_ms() {
        if t < cut {
            break;
        }
        if t - cut < added {
            return Err(EditorError::invalid_input("插黑画面不对应可编辑对象"));
        }
        t -= added;
    }
    let ok = match kind {
        "clip" => p
            .tracks
            .iter()
            .flat_map(|t| &t.clips)
            .any(|c| c.clip_id == id && c.start_ms <= t && t < c.end_ms()),
        "subtitle" => p
            .subtitles
            .iter()
            .any(|c| c.cue_id == id && c.start_ms <= t && t < c.end_ms),
        "marker" => p.markers.iter().any(|m| m.marker_id == id),
        "score_cue" => p.score_plan.as_ref().is_some_and(|plan| {
            plan.cues
                .iter()
                .enumerate()
                .any(|(i, c)| i.to_string() == id && c.start_ms <= t && t < c.end_ms)
        }),
        "overlay" | "region" => p.overlays.iter().any(|c| {
            c.overlay_id == id
                && p.shift_interval_for_time_jumps(c.start_ms, c.end_ms)
                    .is_some_and(|(a, b)| a <= r.frame_ms && r.frame_ms < b)
        }),
        _ => false,
    };
    if ok {
        Ok(())
    } else {
        Err(EditorError::invalid_input("所选对象与封存帧不匹配"))
    }
}

pub fn region(path: &Path, p: &ProjectFile, raw: &Value) -> Result<Region> {
    let version_id = required(raw, "version_id")?;
    let v = version(p, version_id)?;
    movie(path, v)?;
    let rect: Rect = serde_json::from_value(raw["rect"].clone())
        .map_err(|_| EditorError::invalid_input("画面坐标格式无效"))?;
    let frame_ms = raw["frame_ms"]
        .as_u64()
        .filter(|t| *t < v.duration_ms)
        .ok_or_else(|| EditorError::invalid_input("画面时间超出版本"))?;
    if !rect.valid() {
        return Err(EditorError::invalid_input("框选区域越界"));
    }
    let clip_instance_id = if v.revision == p.revision {
        match super::time_map::picture_at(p, frame_ms) {
            Some(super::time_map::PicturePosition::Clip { clip_id, .. }) => Some(clip_id.into()),
            _ => None,
        }
    } else {
        None
    };
    let mut r = Region {
        rect,
        version_id: v.id.clone(),
        frame_ms,
        width: v.width,
        height: v.height,
        sha256: None,
        crop_id: uuid::Uuid::new_v4().to_string(),
        clip_instance_id,
    };
    r.sha256 = Some(ws::hash(&crop(path, p, &r)?));
    Ok(r)
}
pub fn crop(path: &Path, p: &ProjectFile, r: &Region) -> Result<Vec<u8>> {
    let v = version(p, &r.version_id)?;
    let media = movie(path, v)?;
    if !r.rect.valid() || r.frame_ms >= v.duration_ms || r.width != v.width || r.height != v.height
    {
        return Err(ws::conflict());
    }
    let home = super::rpc::project_work_dir(path)
        .join("review_crops")
        .join(ws::checked_id(&r.version_id)?);
    ws::dir(&home)?;
    let file = home.join(format!(
        "{}-{}.png",
        ws::checked_id(&r.crop_id)?,
        ws::digest(&(&v.sha256, r.frame_ms, &r.rect))?
    ));
    if file.is_symlink() {
        return Err(ws::conflict());
    }
    if !file.is_file()
        || r.sha256
            .as_ref()
            .is_none_or(|sha| super::delivery::fingerprint(&file).ok().as_ref() != Some(sha))
    {
        let tools = super::ffmpeg::resolve_ffmpeg_tools()?;
        let mut cmd = super::ffmpeg::make_command(&tools.ffmpeg_bin);
        let left = r.rect.x as u64 * v.width as u64 / 10000;
        let top = r.rect.y as u64 * v.height as u64 / 10000;
        let w = ((r.rect.x as u64 + r.rect.w as u64) * v.width as u64).div_ceil(10000) - left;
        let h = ((r.rect.y as u64 + r.rect.h as u64) * v.height as u64).div_ceil(10000) - top;
        // 播放器显示的是当前位置所在的帧。直接按帧内时间寻址会跳到下一帧，片尾还可能取空。
        let pts = if v.fps > 0. {
            (r.frame_ms as f64 * v.fps / 1000.).floor() / v.fps
        } else {
            r.frame_ms as f64 / 1000.
        };
        cmd.args([
            "-v",
            "error",
            "-nostdin",
            "-ss",
            &format!("{:.6}", (pts * 1e6).floor() / 1e6),
            "-i",
        ])
        .arg(media)
        .args([
            "-frames:v",
            "1",
            "-vf",
            &format!("format=rgb24,crop={w}:{h}:{left}:{top},scale='min(640,iw)':-1"),
            "-c:v",
            "png",
            "-f",
            "image2pipe",
            "pipe:1",
        ]);
        let bytes = super::regression::small_output(cmd)?;
        if !bytes.starts_with(b"\x89PNG") {
            return Err(EditorError::invalid_input("未能提取合成帧"));
        }
        if r.sha256.as_ref().is_some_and(|v| *v != ws::hash(&bytes)) {
            return Err(ws::conflict());
        }
        ws::atomic(&file, &bytes)?;
    }
    if file.metadata().map_err(ws::io_error)?.len() > 4_000_000 {
        return Err(ws::conflict());
    }
    let bytes = fs::read(file).map_err(ws::io_error)?;
    if r.sha256.as_ref().is_some_and(|v| *v != ws::hash(&bytes)) {
        return Err(ws::conflict());
    }
    Ok(bytes)
}

/// 撤回操作本身也能撤销。只记录本次修改的决定与批注状态，不用历史批注列表替换现状。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReviewDelta {
    decisions: Vec<(String, u64, bool)>,
    notes: Vec<(String, u64, String, Option<String>)>,
}

// 只有经过原序号校验的复核、撤销和重做能延续草案对批注的关联。
// 手动改写后的序号与原记录不匹配，后续撤回不应再改变其状态。
pub(super) fn advance_resolution(p: &mut ProjectFile, draft: &str, id: &str, old: u64, new: u64) {
    for snap in &mut p.undo_stack {
        if snap.applied_draft_id.as_deref() == Some(draft) {
            if let Some(seq) = snap.addressed_versions.get_mut(id).filter(|v| **v == old) {
                *seq = new;
            }
        }
    }
    for change in p
        .workspace
        .decisions
        .iter_mut()
        .filter(|c| !c.reverted && c.draft_id == draft)
    {
        if let Some(seq) = change.resolved.get_mut(id).filter(|v| **v == old) {
            *seq = new;
        }
    }
}

impl ReviewDelta {
    pub(super) fn restore(&self, p: &mut ProjectFile) -> Self {
        let mut inverse = Self::default();
        for (id, rev, reverted) in &self.decisions {
            if let Some(d) = p
                .workspace
                .decisions
                .iter_mut()
                .find(|d| d.draft_id == *id && d.revision == *rev)
            {
                inverse.decisions.push((id.clone(), *rev, d.reverted));
                d.reverted = *reverted;
            }
        }
        for (id, seq, status, resolved) in &self.notes {
            if let Some(n) = p
                .review_notes
                .iter_mut()
                .find(|n| n.note_id == *id && n.update_seq == *seq)
            {
                n.update_seq += 1;
                inverse.notes.push((
                    id.clone(),
                    n.update_seq,
                    n.status.clone(),
                    n.resolved_by_draft_id.clone(),
                ));
                n.status = status.clone();
                n.resolved_by_draft_id = resolved.clone();
                n.verification = None;
                n.updated_at = now_iso();
                if let Some(draft) = resolved.as_deref().filter(|_| status == "addressed") {
                    let new = n.update_seq;
                    advance_resolution(p, draft, id, seq.saturating_sub(1), new);
                }
            }
        }
        inverse
    }
    pub(super) fn applied(d: &Change) -> Self {
        Self {
            decisions: vec![(d.draft_id.clone(), d.revision, true)],
            notes: vec![],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Patch {
    kind: String,
    id: String,
    field: String,
    before: Option<Value>,
    after: Option<Value>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Change {
    pub draft_id: String,
    pub turn: String,
    pub author: String,
    pub revision: u64,
    pub ops: Vec<Patch>,
    pub resolved: BTreeMap<String, u64>,
    pub reverted: bool,
    #[serde(default)]
    pub dependencies: String,
}
fn objects(p: &ProjectFile) -> BTreeMap<(String, String), Value> {
    let mut rows = BTreeMap::new();
    for c in &p.overlays {
        rows.insert(("overlays".into(), c.overlay_id.clone()), json!(c));
    }
    for c in &p.subtitles {
        rows.insert(("subtitles".into(), c.cue_id.clone()), json!(c));
    }
    for c in &p.audio_clips {
        rows.insert(("audio_clips".into(), c.clip_id.clone()), json!(c));
    }
    for c in &p.markers {
        rows.insert(("markers".into(), c.marker_id.clone()), json!(c));
    }
    for (key, v) in [
        ("tracks", json!(p.tracks)),
        // 分割和变速还会改变跨轨归属、事件所在实例及词锚家族。只回退本次修改的字段。
        ("workspace_edits",json!(p.workspace.edits)),
        ("guidance_links",json!({"parents":p.workspace.guidance.parents,"derived":p.workspace.guidance.derived})),
        ("platform_safe_zone",json!(p.platform_safe_zone)),
        ("score_plan", json!(p.score_plan)),
        ("time_jumps", json!(p.time_jumps)),
        ("script_context", json!(p.script_context)),
        ("audio_tracks", json!(p.audio_tracks)),
        ("target_lufs", json!(p.target_lufs)),
        ("packaging", json!(p.packaging)),
        ("audio_mix", json!(p.audio_mix)),
        ("ending_preset", json!(p.ending_preset)),
    ] {
        rows.insert((key.into(), String::new()), v);
    }
    rows
}
fn dependency_key(p: &ProjectFile) -> String {
    let media: Vec<_> = p
        .source_media
        .iter()
        .map(|m| (&m.media_id, &m.sha256_prefix))
        .collect();
    ws::hash(
        json!([
            media,
            p.workspace.episodes,
            p.fps,
            p.width,
            p.height,
            ws::hash(include_bytes!("score_rules.json"))
        ])
        .to_string()
        .as_bytes(),
    )
}

fn clip_fields(left: &Value, right: &Value) -> Option<Vec<Patch>> {
    let mut a = left.clone();
    let mut b = right.clone();
    let mut patches = vec![];
    for (x, y) in a.as_array_mut()?.iter_mut().zip(b.as_array_mut()?) {
        for (c, d) in x["clips"]
            .as_array_mut()?
            .iter_mut()
            .zip(y["clips"].as_array_mut()?)
        {
            if c["clip_id"] != d["clip_id"] {
                return None;
            }
            for key in [
                "volume",
                "muted",
                "fade_in_ms",
                "fade_out_ms",
                "flip_horizontal",
                "rotation",
                "visual_effect",
            ] {
                if c.get(key) == d.get(key) {
                    continue;
                }
                let id = c["clip_id"].as_str()?.to_string();
                patches.push(Patch {
                    kind: "video_clip".into(),
                    id,
                    field: key.into(),
                    before: c.as_object_mut()?.remove(key),
                    after: d.as_object_mut()?.remove(key),
                });
            }
        }
    }
    (a == b).then_some(patches)
}
pub fn record(old: &ProjectFile, p: &mut ProjectFile, d: &EditDraft, turn: &str) {
    let a = objects(old);
    let b = objects(p);
    let mut ops = Vec::new();
    for k in a.keys().chain(b.keys()).collect::<BTreeSet<_>>() {
        let (left, right) = (a.get(k), b.get(k));
        if left == right {
            continue;
        }
        if k.0 == "tracks" {
            if let Some(parts) = left.zip(right).and_then(|(x, y)| clip_fields(x, y)) {
                ops.extend(parts);
                continue;
            }
        }
        let mut add = |field: String, before: Option<&Value>, after: Option<&Value>| {
            if before != after {
                ops.push(Patch {
                    kind: k.0.clone(),
                    id: k.1.clone(),
                    field,
                    before: before.cloned(),
                    after: after.cloned(),
                })
            }
        };
        if let (Some(Value::Object(x)), Some(Value::Object(y))) = (left, right) {
            for field in x.keys().chain(y.keys()).collect::<BTreeSet<_>>() {
                add(field.clone(), x.get(field), y.get(field));
            }
        } else {
            add(String::new(), left, right)
        }
    }
    let resolved = p
        .review_notes
        .iter()
        .filter(|n| n.resolved_by_draft_id.as_ref() == Some(&d.draft_id))
        .map(|n| (n.note_id.clone(), n.update_seq))
        .collect();
    let dependencies = dependency_key(p);
    p.workspace.decisions.push(Change {
        dependencies,
        draft_id: d.draft_id.clone(),
        turn: turn.into(),
        author: d.author.clone(),
        revision: p.revision,
        ops,
        resolved,
        reverted: false,
    });
}
fn revert(p: &mut ProjectFile, args: &Value) -> Result<Value> {
    let id = required(args, "id")?;
    let mut rows = objects(p);
    let mut conflicts = vec![];
    let mut restored = vec![];
    let mut reopen = vec![];
    let mut selected = vec![];
    let dependencies = dependency_key(p);
    for (index, change) in p
        .workspace
        .decisions
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, d)| !d.reverted && (d.draft_id == id || d.turn == id))
    {
        if !change.dependencies.is_empty() && change.dependencies != dependencies {
            conflicts.push(format!("{} 来源或规则已变化", change.draft_id));
            continue;
        }
        selected.push(index);
        for op in change.ops.iter().rev() {
            if op.kind == "video_clip" {
                let tracks = rows
                    .get_mut(&("tracks".into(), String::new()))
                    .and_then(Value::as_array_mut)
                    .ok_or_else(ws::conflict)?;
                let mut matches = tracks
                    .iter_mut()
                    .filter(|t| t["locked"] != true)
                    .flat_map(|t| t["clips"].as_array_mut().into_iter().flatten())
                    .filter(|c| c["clip_id"] == op.id && c["locked"] != true);
                let label = format!("视频 / {} / {}", op.id, op.field);
                if let Some(clip) = matches
                    .next()
                    .filter(|c| c.get(&op.field) == op.after.as_ref() && matches.next().is_none())
                {
                    let fields = clip.as_object_mut().ok_or_else(ws::conflict)?;
                    if let Some(old) = &op.before {
                        fields.insert(op.field.clone(), old.clone());
                    } else {
                        fields.remove(&op.field);
                    }
                    restored.push(label);
                } else {
                    conflicts.push(label);
                }
                continue;
            }
            let k = (op.kind.clone(), op.id.clone());
            let obj = rows.get(&k);
            let actual = if op.field.is_empty() {
                obj
            } else {
                obj.and_then(|x| x.get(&op.field))
            };
            let locked = obj.is_some_and(|o| o["locked"] == true)
                || (op.kind == "audio_clips"
                    && p.audio_tracks.iter().any(|a| {
                        a.locked
                            && obj
                                .or(op.before.as_ref())
                                .is_some_and(|v| v["track_id"] == a.track_id)
                    }))
                || (op.kind == "overlays"
                    && p.tracks
                        .iter()
                        .any(|t| t.locked && (t.kind == "overlay" || t.track_id == "t1")))
                || (op.kind == "subtitles"
                    && p.tracks.iter().any(|t| t.locked && t.kind == "subtitle"))
                || (op.kind == "audio_tracks" && p.audio_tracks.iter().any(|t| t.locked))
                || (op.kind == "score_plan"
                    && p.score_plan
                        .as_ref()
                        .is_some_and(|s| s.cues.iter().any(|c| c.locked)))
                || (op.kind == "tracks"
                    && p.tracks
                        .iter()
                        .any(|t| t.locked || t.clips.iter().any(|c| c.locked)));
            let label = format!("{} / {} / {}", op.kind, op.id, op.field);
            // 工程可选字段的显式 null 在 Option<Value> 重开后会变成 None。
            let root_value = op.id.is_empty() && op.field.is_empty();
            if locked
                || (actual != op.after.as_ref()
                    && !(root_value && actual == Some(&Value::Null) && op.after.is_none()))
            {
                conflicts.push(label);
                continue;
            }
            if op.field.is_empty() {
                if let Some(x) = &op.before {
                    rows.insert(k, x.clone());
                } else if root_value {
                    rows.insert(k, Value::Null);
                } else {
                    rows.remove(&k);
                }
            } else if let Some(Value::Object(target)) = rows.get_mut(&k) {
                if let Some(x) = &op.before {
                    target.insert(op.field.clone(), x.clone());
                } else {
                    target.remove(&op.field);
                }
            } else {
                conflicts.push(label);
                continue;
            }
            restored.push(label);
        }
        reopen.extend(
            change
                .resolved
                .iter()
                .map(|(n, v)| (n.clone(), *v, change.draft_id.clone())),
        );
    }
    if selected.is_empty() && conflicts.is_empty() {
        return Err(EditorError::not_found("找不到可撤回的操作"));
    }
    let token = ws::digest(&(
        &p.project_id,
        p.write_seq.get(),
        id,
        &restored,
        &conflicts,
        &p.workspace.decisions,
    ))?;
    if args["confirm"] == true {
        if required(args, "plan")? != token || restored.is_empty() {
            return Err(ws::conflict());
        }
        let mut next = p.clone();
        push_project_snapshot(&mut next, "撤回指定修改");
        let mut raw = json!(&next);
        for (name, field) in [
            ("overlays", "overlay_id"),
            ("subtitles", "cue_id"),
            ("markers", "marker_id"),
            ("audio_clips", "clip_id"),
        ] {
            if raw[name].is_null() {
                raw[name] = json!([]);
            }
            let items = raw[name].as_array_mut().ok_or_else(ws::conflict)?;
            let mut merged = vec![];
            for item in items.iter() {
                if let Some(v) = rows.remove(&(name.into(), required(item, field)?.into())) {
                    merged.push(v)
                }
            }
            merged.extend(
                rows.iter()
                    .filter(|((kind, _), _)| kind == name)
                    .map(|(_, v)| v.clone()),
            );
            *items = merged;
        }
        for ((k,key),v) in rows{
            if !key.is_empty(){continue}
            match k.as_str(){
                "workspace_edits"=>raw["workspace"]["edits"]=v,
                "guidance_links"=>{
                    if !raw["workspace"]["guidance"].is_null()||["parents","derived"].iter().any(|f|v[*f].as_object().is_some_and(|m|!m.is_empty())){
                        for field in ["parents","derived"]{raw["workspace"]["guidance"][field]=v[field].clone();}
                    }
                }
                _=>raw[&k]=v,
            }
        }
        let mut merged: ProjectFile = serde_json::from_value(raw).map_err(|_| ws::conflict())?;
        merged.write_seq = p.write_seq.clone();
        let mut delta = ReviewDelta::default();
        for i in selected {
            let change = &mut merged.workspace.decisions[i];
            delta
                .decisions
                .push((change.draft_id.clone(), change.revision, change.reverted));
            change.reverted = true;
        }
        if conflicts.is_empty() {
            for (id, seq, draft) in reopen {
                if let Some(n) = merged.review_notes.iter_mut().find(|n| {
                    n.note_id == id
                        && n.update_seq == seq
                        && n.resolved_by_draft_id.as_ref() == Some(&draft)
                }) {
                    delta.notes.push((
                        id,
                        n.update_seq + 1,
                        n.status.clone(),
                        n.resolved_by_draft_id.clone(),
                    ));
                    n.updated_at = now_iso();
                    n.status = "open".into();
                    n.resolved_by_draft_id = None;
                    n.verification = None;
                    n.update_seq += 1;
                }
            }
        }
        merged
            .undo_stack
            .last_mut()
            .ok_or_else(ws::conflict)?
            .review_delta = Some(delta);
        if json!(p.tracks)!=json!(merged.tracks)||p.workspace.edits!=merged.workspace.edits{
            super::editorial::validate(p,&merged)?;
            let owners=&merged.primary_video_track().ok_or_else(ws::conflict)?.clips;
            if merged.workspace.edits.links.iter().any(|(key,id)|id!="independent" &&
                !owners.iter().any(|c|&c.clip_id==id)&&p.workspace.edits.links.get(key)!=Some(id)){
                return Err(ws::conflict())
            }
        }
        check_project_capacity(&merged)?;
        merged.revision += 1;
        merged.touch();
        *p = merged;
    }
    Ok(json!({"plan":token,"kept":conflicts,"restored":restored,"revision":p.revision}))
}

/// 早期配乐批注只记下打标时的播放头。仅在一条批注唯一对应一次包络修改时，
/// 用前后曲线实际不同的区间（含过渡）提示复核。不能据此自动确认批注。
pub(super) fn gain_review_range(p: &ProjectFile, note: &ReviewNote) -> Option<[u64; 2]> {
    let draft = note.resolved_by_draft_id.as_ref()?;
    let change = p.workspace.decisions.iter().find(|c| {
        !c.reverted
            && c.draft_id == *draft
            && c.resolved.len() == 1
            && c.resolved.get(&note.note_id) == Some(&note.update_seq)
    })?;
    let [op] = change.ops.as_slice() else {
        return None;
    };
    if op.kind != "audio_clips" || op.field != "gain_points" {
        return None;
    }
    let clip = p
        .audio_clips
        .iter()
        .find(|c| c.clip_id == op.id && c.track_id == "a3")?;
    let mut before = clip.clone();
    let mut after = clip.clone();
    before.gain_points = serde_json::from_value(op.before.clone()?).ok()?;
    after.gain_points = serde_json::from_value(op.after.clone()?).ok()?;
    let mut times = vec![0, clip.duration_ms];
    times.extend(
        before
            .gain_points
            .iter()
            .chain(&after.gain_points)
            .map(|g| g.time_ms)
            .filter(|t| *t <= clip.duration_ms),
    );
    times.sort_unstable();
    times.dedup();
    let changed = |t| {
        (super::dialogue::manual_gain(&before, t) - super::dialogue::manual_gain(&after, t)).abs()
            > 1e-6
    };
    let mut diff = times
        .windows(2)
        .filter(|pair| changed(pair[0]) || changed(pair[1]));
    let first = diff.next()?;
    let last = diff.next_back().unwrap_or(first);
    Some([
        clip.start_ms.checked_add(first[0])?,
        clip.start_ms.checked_add(last[1])?,
    ])
}

fn note<'a>(p: &'a ProjectFile, args: &Value) -> Result<&'a ReviewNote> {
    let id = required(args, "note_id")?;
    p.review_notes
        .iter()
        .find(|n| n.note_id == id)
        .ok_or_else(|| EditorError::not_found("批注不存在"))
}
fn grant_key(path: &Path, p: &ProjectFile, n: &ReviewNote, recipient: &str) -> Result<String> {
    ws::digest(&(
        path.canonicalize().map_err(ws::io_error)?,
        &p.project_id,
        &n.note_id,
        &n.region,
        n.update_seq,
        recipient,
    ))
}
#[derive(Clone, Copy)]
struct Grant {
    at: std::time::Instant,
    read: bool,
}
fn grants() -> &'static std::sync::Mutex<BTreeMap<String, Grant>> {
    static G: std::sync::OnceLock<std::sync::Mutex<BTreeMap<String, Grant>>> =
        std::sync::OnceLock::new();
    G.get_or_init(Default::default)
}
pub fn revoke_all() {
    grants().lock().unwrap().clear();
}
/// 仅限本机工作台的确认操作，不能由回环 RPC 授权自身。
pub(crate) fn local_attachment(
    p: &ProjectFile,
    path: &Path,
    args: &Value,
    op: &str,
) -> Result<Value> {
    use base64::Engine;
    let n = note(p, args)?;
    let r = n
        .region
        .as_ref()
        .ok_or_else(|| EditorError::invalid_input("批注未关联画面"))?;
    if op == "image" || op == "receive" {
        let denied = || {
            EditorError::new(
                "ATTACHMENT_NOT_AUTHORIZED",
                403,
                "请在桌面审片页确认本次附件",
            )
        };
        let ticket = if op == "receive" {
            let key = grant_key(path, p, n, required(args, "recipient")?)?;
            let g = grants().lock().unwrap();
            let grant = g
                .get(&key)
                .filter(|v| !v.read && v.at.elapsed().as_secs() < 300)
                .ok_or_else(denied)?;
            Some((key, grant.at))
        } else {
            None
        };
        let bytes = crop(path, p, r)?;
        if let Some((key, started)) = ticket {
            // 裁图可能需要重新解码。交付前再次确认未撤销，只有成功领取才消耗这次授权。
            let mut g = grants().lock().unwrap();
            let grant = g
                .get_mut(&key)
                .filter(|v| !v.read && v.at == started && v.at.elapsed().as_secs() < 300)
                .ok_or_else(denied)?;
            grant.read = true;
        }
        return Ok(
            json!({"note_id":n.note_id,"version_id":r.version_id,"image":format!("data:image/png;base64,{}",base64::engine::general_purpose::STANDARD.encode(bytes))}),
        );
    }
    let who = required(args, "recipient")?;
    if who.chars().count() > 80 {
        return Err(EditorError::invalid_input("接收方名称过长"));
    }
    let key = grant_key(path, p, n, who)?;
    if op == "grant" {
        movie(path, version(p, &r.version_id)?)?;
    }
    let mut g = grants().lock().unwrap();
    g.retain(|_, t| t.at.elapsed().as_secs() < 300);
    if op == "grant_status" {
        let status = match g.get(&key) {
            Some(v) if v.read => "裁图已由本地接口读取",
            Some(_) => "已授权，尚未读取",
            None => "没有有效授权",
        };
        return Ok(
            json!({"recipient":who,"status":status,"read":g.get(&key).is_some_and(|v|v.read)}),
        );
    }
    if op == "grant" {
        g.insert(
            key,
            Grant {
                at: std::time::Instant::now(),
                read: false,
            },
        );
    } else {
        g.remove(&key);
    }
    Ok(json!({"granted":op=="grant","recipient":who}))
}
pub fn handle(method: &str, args: &Value, p: &mut ProjectFile, path: &Path) -> Result<Value> {
    match method {
        "version.seal" => seal(path, p, args),
        "version.list" => {
            Ok(json!({"versions":p.workspace.versions,"changes":p.workspace.decisions}))
        }
        "history.revert" => revert(p, args),
        "review.attachment" => local_attachment(p, path, args, "receive"),
        "review.verify" => {
            let id = required(args, "note_id")?;
            let v = version(p, required(args, "version_id")?)?;
            if !p.last_delivery.as_ref().is_some_and(|r|
                r.artifact_id == v.artifact_id && r.sha256 == v.sha256 && r.matches(p))
                || v.revision != p.revision
                || v.timeline != hex::encode(super::av_sync::timeline_key(p)?)
                || v.sources != super::media_index::sources(p)?
            {
                return Err(ws::conflict());
            }
            movie(path, v)?;
            let result = required(args, "result")?;
            if !matches!(result, "passed" | "failed" | "incomplete") {
                return Err(EditorError::invalid_input("无效的复核结果"));
            }
            let label = format!("{}:{result}", v.id);
            let region = note(p, args)?.region.as_ref();
            if result == "passed" && region.is_some() && args["comparison_id"].as_str().is_none() {
                return Err(EditorError::invalid_input(
                    "区域批注须先完成与原封存版的画面对照",
                ));
            }
            if result == "passed" && region.is_none() && v.parent.is_some() {
                super::joint_qc::comparison(p,path,v,args)
                    .map_err(|_|EditorError::invalid_input("请先完成本版与上一封存版的画面和声音对照，再复核返修。"))?;
            } else if result == "passed" && args.get("comparison_id").is_some() {
                let id = ws::checked_id(required(args, "comparison_id")?)?;
                let mut report: Value = ws::read(
                    &ws::root(path)
                        .join("comparisons")
                        .join(format!("{id}.json")),
                )?;
                report
                    .as_object_mut()
                    .ok_or_else(ws::conflict)?
                    .remove("comparison_id");
                if let Some(r) = region {
                    let baseline = version(p, &r.version_id)?;
                    movie(path, baseline)?;
                    if !super::regression::covers_region(&report, r) {
                        return Err(EditorError::invalid_input("对照结果没有覆盖批注的原帧和区域，请核对预期变化范围"));
                    }
                    if report["before"] != r.version_id
                        || report["frames_compared"].as_u64().unwrap_or(0) == 0
                        || report["digests"] != json!([baseline.sha256, v.sha256])
                    {
                        return Err(ws::conflict());
                    }
                }
                if report["after"] != v.id
                    || report["status"] != "passed"
                    || ws::digest(&report)? != id
                {
                    return Err(ws::conflict());
                }
            }
            let n = p
                .review_notes
                .iter_mut()
                .find(|n| n.note_id == id)
                .ok_or_else(ws::conflict)?;
            if n.status != "addressed" || args["expected_note_seq"].as_u64() != Some(n.update_seq) {
                return Err(ws::conflict());
            }
            let prior_seq=n.update_seq;
            n.verification = Some(label);
            n.update_seq += 1;
            n.updated_at = now_iso();
            if result == "failed" {
                n.status = "open".into();
                n.resolved_by_draft_id = None;
            }
            let note = n.clone();
            if let Some(draft) = &note.resolved_by_draft_id {
                advance_resolution(p, draft, id, prior_seq, note.update_seq);
            }
            Ok(json!({"note":note}))
        }
        _ => Err(EditorError::invalid_input("未知审片操作")),
    }
}
