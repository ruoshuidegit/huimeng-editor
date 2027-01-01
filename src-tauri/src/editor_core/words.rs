//! 原词以素材版本、轨道实例、转写版本和词 ID 定位。字幕只保留显示投影。
use super::{media_index::required, model::*, workspace as ws};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};
type Result<T> = std::result::Result<T, EditorError>;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SourceWordRef {
    pub media_id: String,
    pub source_version: String,
    pub transcript_revision: String,
    pub word_id: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WordAnchor {
    pub clip_instance_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection: Option<String>,
    pub start_word: SourceWordRef,
    #[serde(default)]
    pub offset_ms: i64,
    #[serde(default)]
    pub end_word: Option<SourceWordRef>,
    #[serde(default)]
    pub end_offset_ms: i64,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SubtitleWord {
    pub source: Option<SourceWordRef>,
    pub clip_instance_id: String,
    pub text: String,
    pub start_ms: u64,
    pub end_ms: u64,
    pub timing_source: String,
    pub confidence_bp: Option<u16>,
    pub trusted: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Word {
    pub word_id: String,
    pub text: String,
    pub start_ms: u64,
    pub end_ms: u64,
    #[serde(default)]
    pub speaker: Option<String>,
    #[serde(default)]
    pub confidence_bp: Option<u16>,
    #[serde(default)]
    pub start_reliable: bool,
    #[serde(default)]
    pub end_reliable: bool,
    #[serde(default)]
    pub overlapping: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Transcript {
    pub media_id: String,
    pub source_version: String,
    pub stream: String,
    pub revision: String,
    pub timing_source: String,
    pub backend: String,
    pub unit: String,
    pub words: Vec<Word>,
    pub confirmed: bool,
    pub diagnostics: Value,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AnchorWarning {
    pub target_type: String,
    pub target_id: String,
    pub reason: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Derived {
    pub parent: String,
    pub source_start: u64,
    pub source_length: u64,
    pub duration: u64,
    pub points: Vec<(u64, f64)>,
}
#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Guidance {
    pub transcripts: Vec<Transcript>,
    pub active: BTreeMap<String, String>,
    pub parents: BTreeMap<String, String>,
    pub derived: BTreeMap<String, Derived>,
    pub warnings: Vec<AnchorWarning>,
    pub obstacles: Vec<super::hard_sub_detect::Obstacle>,
    pub layout_warnings: Vec<String>,
}
impl Guidance {
    pub fn empty(&self) -> bool {
        self == &Self::default()
    }
    // 原始转写版本只追加。撤销栈保存活动引用，不为每次修剪再复制整份词表。
    pub fn snapshot(&self) -> Self {
        Self {
            transcripts: vec![],
            active: self.active.clone(),
            parents: self.parents.clone(),
            derived: self.derived.clone(),
            warnings: self.warnings.clone(),
            obstacles: self.obstacles.clone(),
            layout_warnings: self.layout_warnings.clone(),
        }
    }
    pub fn restore(&mut self, mut snapshot: Self) {
        let mut archive = std::mem::take(&mut self.transcripts);
        for t in snapshot.transcripts.drain(..) {
            if !archive.iter().any(|v| v.revision == t.revision) {
                archive.push(t);
            }
        }
        snapshot.transcripts = archive;
        *self = snapshot;
    }
}

#[derive(Clone)]
struct Instance {
    selection: Option<String>,
    id: String,
    media: String,
    version: String,
    start: u64,
    end: u64,
    source: u64,
    rate: f64,
    stream: String,
    stale: bool,
}
fn instances(p: &ProjectFile) -> Vec<Instance> {
    let mut out = vec![];
    // 核实从原片到当前派生片的每一段。每次投影同一素材只读一次，
    // 未启用转写时不为普通时间轴编辑扫描媒体。
    let g = &p.workspace.guidance;
    let mut verified = BTreeMap::new();
    let mut is_stale = |id: &str| {
        let mut cur = id;
        let mut relevant = false;
        for _ in 0..=32 {
            if g.active.contains_key(cur) {
                relevant = true;
                break;
            }
            let Some(parent) = g.derived.get(cur) else {
                break;
            };
            cur = &parent.parent;
        }
        if !relevant {
            return false;
        }
        let mut cur = id;
        for _ in 0..=32 {
            if !*verified.entry(cur.to_owned()).or_insert_with(|| {
                p.find_media(cur).is_some_and(|m| {
                    super::media_index::identity(p, m).is_ok_and(|sha| sha == m.sha256_prefix)
                })
            }) {
                return true;
            }
            let Some(parent) = g.derived.get(cur) else {
                return false;
            };
            cur = &parent.parent;
        }
        true
    };
    if let Some(t) = p.primary_video_track() {
        for c in &t.clips {
            if let Some(m) = p.find_media(&c.media_id) {
                out.push(Instance {
                    selection: c
                        .cloud_ref
                        .as_ref()
                        .map(|r| format!("{}:{}:{}", r.episode_id, r.draft_id, r.take_id)),
                    id: c.clip_id.clone(),
                    media: m.media_id.clone(),
                    version: m.sha256_prefix.clone(),
                    start: c.start_ms,
                    end: c.end_ms(),
                    source: c.source_in_ms,
                    rate: c.speed,
                    stream: "a1".into(),
                    stale: !g.active.is_empty() && is_stale(&c.media_id),
                });
            }
        }
    }
    for c in p.audio_clips.iter().filter(|c| c.track_id == "a2") {
        let media = format!("a2_{}", root(g, &c.clip_id));
        if p.workspace.guidance.active.contains_key(&media) {
            let version = voice_identity(c).unwrap_or_default();
            out.push(Instance {
                selection: None,
                id: c.clip_id.clone(),
                media,
                stale: version.is_empty(),
                version,
                start: c.start_ms,
                end: c.end_ms(),
                source: c.source_in_ms,
                rate: c.speed,
                stream: "a2".into(),
            });
        }
    }
    out
}
pub(super) fn voice_identity(c: &AudioClip) -> Result<String> {
    ws::digest(&(
        super::delivery::fingerprint(Path::new(&c.path))?,
        &c.voice_name,
        &c.provider,
        &c.stem_origin,
    ))
}
pub fn source(p: &ProjectFile, media_id: &str) -> Result<(String, u64, String, String)> {
    if let Some(id) = media_id.strip_prefix("a2_") {
        if root(&p.workspace.guidance, id) != id {
            return Err(EditorError::invalid_input(
                "分割的对白须使用原始音频素材 ID",
            ));
        }
        let c = p
            .audio_clips
            .iter()
            .filter(|v| v.track_id == "a2")
            .find(|v| v.clip_id == id)
            .or_else(|| {
                p.audio_clips
                    .iter()
                    .find(|v| v.track_id == "a2" && root(&p.workspace.guidance, &v.clip_id) == id)
            })
            .ok_or_else(|| EditorError::not_found("独立对白片段不存在"))?;
        return Ok((
            voice_identity(c)?,
            if c.source_duration_ms == 0 {
                p.audio_clips
                    .iter()
                    .filter(|v| v.track_id == "a2" && root(&p.workspace.guidance, &v.clip_id) == id)
                    .map(|v| {
                        v.source_in_ms
                            .saturating_add(v.effective_source_duration_ms())
                    })
                    .max()
                    .unwrap_or(0)
            } else {
                c.source_duration_ms
            },
            c.path.clone(),
            "a2".into(),
        ));
    }
    let m = p
        .find_media(media_id)
        .ok_or_else(|| EditorError::not_found("源素材不存在"))?;
    Ok((
        super::media_index::identity(p, m)?,
        m.duration_ms,
        m.path.clone(),
        "a1".into(),
    ))
}

/// 传入实例 ID 后不得把请求扩大到整份素材。没有实例的导入仍按素材原始范围处理。
pub(super) fn source_window(
    p: &ProjectFile,
    media: &str,
    args: &Value,
    duration: u64,
) -> Result<(u64, u64)> {
    let Some(raw) = args.get("clip_id") else {
        return Ok((0, duration));
    };
    let id = raw.as_str().ok_or_else(ws::conflict)?;
    let (start, len) = if let Some(parent) = media.strip_prefix("a2_") {
        let c = p
            .audio_clips
            .iter()
            .find(|c| {
                c.track_id == "a2" && c.clip_id == id && root(&p.workspace.guidance, id) == parent
            })
            .ok_or_else(ws::conflict)?;
        (c.source_in_ms, c.effective_source_duration_ms())
    } else {
        let c = p
            .primary_video_track()
            .and_then(|v| {
                v.clips
                    .iter()
                    .find(|c| c.media_id == media && c.clip_id == id)
            })
            .ok_or_else(ws::conflict)?;
        (c.source_in_ms, c.source_used_ms())
    };
    let end = start.saturating_add(len).min(duration);
    if start >= end {
        return Err(ws::conflict());
    }
    Ok((start, end))
}

pub fn inherit(p: &mut ProjectFile, parent: &str, child: &str) {
    if child != parent {
        let root = p
            .workspace
            .guidance
            .parents
            .get(parent)
            .cloned()
            .unwrap_or_else(|| parent.into());
        p.workspace.guidance.parents.insert(child.into(), root);
    }
}
pub fn derive(p: &mut ProjectFile, media: &str, origin: Derived) {
    p.workspace.guidance.derived.insert(media.into(), origin);
}
fn source_time(g: &Guidance, src: &str, media: &str, t: u64, depth: u8) -> Option<u64> {
    if src == media {
        return Some(t);
    }
    if depth > 32 {
        return None;
    }
    let d = g.derived.get(media)?;
    let old = source_time(g, src, &d.parent, t, depth + 1)?;
    let end = d.source_start.checked_add(d.source_length)?;
    if old < d.source_start || old > end {
        return None;
    }
    Some(
        super::time_map::TimeMap {
            start: d.source_start,
            end,
            output: 0,
            duration: d.duration,
            points: &d.points,
        }
        .at(old),
    )
}
pub(super) fn root<'a>(g: &'a Guidance, id: &'a str) -> &'a str {
    g.parents.get(id).map(String::as_str).unwrap_or(id)
}
fn project_word(g: &Guidance, t: &Transcript, w: &Word, c: &Instance) -> Option<SubtitleWord> {
    if c.stale || c.stream != t.stream || !c.rate.is_finite() || c.rate <= 0. {
        return None;
    }
    if c.media == t.media_id && c.version != t.source_version {
        return None;
    }
    let start = source_time(g, &t.media_id, &c.media, w.start_ms, 0)?;
    let end = source_time(g, &t.media_id, &c.media, w.end_ms, 0)?;
    let source_end = c
        .source
        .saturating_add(((c.end.saturating_sub(c.start)) as f64 * c.rate).round() as u64);
    if start < c.source || end > source_end {
        return None;
    }
    let map = |s: u64| {
        c.start
            .checked_add((s.checked_sub(c.source)? as f64 / c.rate).round() as u64)
    };
    let (a, b) = (map(start)?, map(end)?);
    if a >= b || b > c.end {
        return None;
    }
    // 工程中携带的置信度和 confirmed 不能替代应用自己的后端校准记录。
    // 目前所有模型仍待真实标注集验收，只有经确认的人工边界可驱动编辑。
    let trusted = t.timing_source == "manual"
        && t.backend == "human"
        && t.confirmed
        && w.start_reliable
        && w.end_reliable
        && !w.overlapping
        && w.confidence_bp.is_none_or(|v| v >= 9000);
    Some(SubtitleWord {
        source: Some(SourceWordRef {
            media_id: t.media_id.clone(),
            source_version: t.source_version.clone(),
            transcript_revision: t.revision.clone(),
            word_id: w.word_id.clone(),
        }),
        clip_instance_id: c.id.clone(),
        text: w.text.clone(),
        start_ms: a,
        end_ms: b,
        timing_source: t.timing_source.clone(),
        confidence_bp: w.confidence_bp,
        trusted,
    })
}

fn project_words(p: &ProjectFile, clips: &[Instance]) -> Vec<SubtitleWord> {
    let g = &p.workspace.guidance;
    let mut out = vec![];
    for t in &g.transcripts {
        if g.active.get(&t.media_id) != Some(&t.revision) {
            continue;
        }
        if t.stream == "a1"
            && p.find_media(&t.media_id)
                .is_none_or(|m| m.sha256_prefix != t.source_version)
        {
            continue;
        }
        for clip in clips {
            if clip.stale
                || clip.stream != t.stream
                || (clip.media != t.media_id && !g.derived.contains_key(&clip.media))
            {
                continue;
            }
            for w in &t.words {
                if let Some(word) = project_word(g, t, w, clip) {
                    out.push(word)
                }
            }
        }
    }
    out.sort_by_key(|w| w.start_ms);
    out
}
fn resolve<'a>(
    g: &Guidance,
    clips: &[Instance],
    words: &'a [SubtitleWord],
    instance: &str,
    r: &SourceWordRef,
) -> std::result::Result<&'a SubtitleWord, &'static str> {
    if g.active.get(&r.media_id) != Some(&r.transcript_revision) {
        return Err("stale_transcript");
    }
    let Some(t) = g.transcripts.iter().find(|t| {
        t.revision == r.transcript_revision
            && t.media_id == r.media_id
            && t.source_version == r.source_version
    }) else {
        return Err("stale_transcript");
    };
    if !t.words.iter().any(|w| w.word_id == r.word_id) {
        return Err("missing_word");
    }
    let family = root(g, instance);
    let mut found = words
        .iter()
        .filter(|w| w.source.as_ref() == Some(r) && root(g, &w.clip_instance_id) == family);
    let Some(hit) = found.next() else {
        let same = clips.iter().filter(|c| root(g, &c.id) == family).any(|c| {
            (c.media == t.media_id && c.version == t.source_version)
                || g.derived.contains_key(&c.media)
        });
        let different = clips.iter().any(|c| {
            root(g, &c.id) == family
                && (c.stale || c.media == t.media_id && c.version != t.source_version)
        });
        return Err(if different {
            "stale_transcript"
        } else if same {
            "word_cut"
        } else {
            "missing_word"
        });
    };
    if found.next().is_some() {
        let mut exact=words.iter().filter(|w|w.source.as_ref()==Some(r)&&w.clip_instance_id==instance);
        if let Some(w)=exact.next().filter(|w|w.trusted&&exact.next().is_none()){return Ok(w)}
        return Err("ambiguous_instance");
    }
    if !hit.trusted {
        return Err("untrusted_timing");
    }
    Ok(hit)
}

fn interval(
    g: &Guidance,
    clips: &[Instance],
    words: &[SubtitleWord],
    anchor: &WordAnchor,
    duration: u64,
    total: u64,
) -> std::result::Result<(u64, u64, String), &'static str> {
    let first = resolve(
        g,
        clips,
        words,
        &anchor.clip_instance_id,
        &anchor.start_word,
    )?;
    if clips
        .iter()
        .find(|c| c.id == first.clip_instance_id)
        .is_none_or(|c| c.selection != anchor.selection)
    {
        return Err("stale_transcript");
    }
    let mut start = first.start_ms as i128 + anchor.offset_ms as i128;
    let mut end = if let Some(r) = &anchor.end_word {
        let last = resolve(g, clips, words, &anchor.clip_instance_id, r)?;
        if first.clip_instance_id != last.clip_instance_id || last.start_ms < first.start_ms {
            return Err("ambiguous_instance");
        }
        last.end_ms as i128 + anchor.end_offset_ms as i128
    } else {
        start + duration as i128
    };
    if end <= start || end - start > total as i128 {
        return Err("out_of_bounds");
    }
    if start < 0 {
        end -= start;
        start = 0
    }
    if end > total as i128 {
        start -= end - total as i128;
        end = total as i128
    }
    Ok((start as u64, end as u64, first.clip_instance_id.clone()))
}

/// 已有锚点覆盖磁吸推导值。被裁掉的来源只产生告警，物件和音量曲线原样保留。
pub fn reanchor_linked_items(p: &mut ProjectFile) -> Result<()> {
    if p.workspace.guidance.empty()
        && p.overlays.iter().all(|o| o.word_anchor.is_none())
        && p.audio_clips.iter().all(|a| a.word_anchor.is_none())
    {
        return Ok(());
    }
    let clips = instances(p);
    let projected = project_words(p, &clips);
    apply_projection(p, &clips, &projected)
}

fn apply_projection(
    p: &mut ProjectFile,
    clips: &[Instance],
    projected: &[SubtitleWord],
) -> Result<()> {
    let total = p.total_duration_ms();
    let g = &p.workspace.guidance;
    let mut warnings = vec![];
    let mut warn = |kind: &str, id: &str, reason: &str| {
        warnings.push(AnchorWarning {
            target_type: kind.into(),
            target_id: id.into(),
            reason: reason.into(),
        })
    };
    for cue in &mut p.subtitles {
        cue.words = projected
            .iter()
            .filter(|w| cue.start_ms <= w.start_ms && w.start_ms < cue.end_ms)
            .cloned()
            .collect();
    }
    let locked = p
        .tracks
        .iter()
        .any(|t| t.locked && (t.track_id == "t1" || t.kind == "overlay"));
    for o in &mut p.overlays {
        let Some(a) = &mut o.word_anchor else {
            continue;
        };
        match interval(
            g,
            &clips,
            &projected,
            a,
            o.end_ms.saturating_sub(o.start_ms),
            total,
        ) {
            Ok((s, e, id)) => {
                if locked && (s != o.start_ms || e != o.end_ms || a.clip_instance_id != id) {
                    return Err(EditorError::locked_target("锁定包装不能跟随词锚移动"));
                }
                o.start_ms = s;
                o.end_ms = e;
                a.clip_instance_id = id;
            }
            Err(reason) => warn("overlay", &o.overlay_id, reason),
        }
    }
    for c in &mut p.audio_clips {
        let Some(a) = &c.word_anchor else { continue };
        if !matches!(c.track_id.as_str(), "a5" | "a6")
            || c.stem_origin.as_deref() == Some("separated")
        {
            return Err(EditorError::invalid_input(
                "仅独立 A5/A6 短音效可以绑定词锚",
            ));
        }
        match interval(g, &clips, &projected, a, c.duration_ms, total) {
            Ok((s, e, id)) => {
                if (c.locked
                    || p.audio_tracks
                        .iter()
                        .any(|t| t.track_id == c.track_id && t.locked))
                    && (s != c.start_ms || e - s != c.duration_ms || a.clip_instance_id != id)
                {
                    return Err(EditorError::locked_target("锁定音效不能跟随词锚移动"));
                }
                let len = e - s;
                if len > 10000
                    || len < 40
                    || (c.source_duration_ms == 0 && len > c.duration_ms)
                    || (c.source_duration_ms > 0
                        && c.source_in_ms
                            .saturating_add((len as f64 * c.speed).round() as u64)
                            > c.source_duration_ms)
                    || c.gain_points.iter().any(|pt| pt.time_ms > len)
                    || c.fade_in_ms.saturating_add(c.fade_out_ms) > len
                {
                    warn("audio", &c.clip_id, "out_of_bounds");
                    continue;
                }
                c.start_ms = s;
                c.duration_ms = len;
                c.word_anchor.as_mut().unwrap().clip_instance_id = id;
            }
            Err(reason) => warn("audio", &c.clip_id, reason),
        }
    }
    p.workspace.guidance.warnings = warnings;
    mark_required(p);
    Ok(())
}

pub fn protect(p: &ProjectFile) -> Vec<(u64, u64)> {
    if p.workspace.guidance.active.is_empty() {
        return vec![];
    }
    project_words(p, &instances(p))
        .into_iter()
        .filter(|w| w.trusted)
        .map(|w| (w.start_ms, w.end_ms))
        .collect()
}

pub fn preserve(before: &ProjectFile, after: &mut ProjectFile) {
    for o in before.overlays.iter().filter(|o| o.word_anchor.is_some()) {
        if let Some(v) = after
            .overlays
            .iter_mut()
            .find(|v| v.overlay_id == o.overlay_id)
        {
            v.start_ms = o.start_ms;
            v.end_ms = o.end_ms;
            v.word_anchor = o.word_anchor.clone();
        } else {
            after.overlays.push(o.clone())
        }
    }
    for c in before
        .audio_clips
        .iter()
        .filter(|v| v.word_anchor.is_some())
    {
        if let Some(v) = after
            .audio_clips
            .iter_mut()
            .find(|v| v.clip_id == c.clip_id)
        {
            *v = c.clone();
        } else {
            after.audio_clips.push(c.clone())
        }
    }
}
fn change(p: &mut ProjectFile, label: &str) {
    push_project_snapshot(p, label);
    p.revision = p.revision.saturating_add(1);
    p.touch();
}
pub fn save_transcript(
    p: &mut ProjectFile,
    t: Transcript,
    duration: u64,
    activate: bool,
) -> Result<Value> {
    if t.words.len() > 30000
        || t.words.is_empty()
        || t.words.windows(2).any(|v| v[0].start_ms > v[1].start_ms)
    {
        return Err(EditorError::invalid_input(
            "请按时间顺序提供 1–30000 个来源词",
        ));
    }
    let mut ids = BTreeSet::new();
    for w in &t.words {
        ws::checked_id(&w.word_id)?;
        if !ids.insert(&w.word_id)
            || w.text.trim().is_empty()
            || w.text.len() > 512
            || w.start_ms >= w.end_ms
            || w.end_ms > duration
            || w.confidence_bp.is_some_and(|v| v > 10000)
        {
            return Err(EditorError::invalid_input("原词重复、时间越界或置信度无效"));
        }
    }
    let revision = t.revision.clone();
    ws::checked_id(&revision)?;
    if p.workspace
        .guidance
        .transcripts
        .iter()
        .map(|v| v.words.len())
        .sum::<usize>()
        + t.words.len()
        > 100_000
    {
        return Err(EditorError::invalid_input(
            "工程原词记录已达容量，请按集拆分",
        ));
    }
    if p.workspace
        .guidance
        .transcripts
        .iter()
        .any(|v| v.revision == revision)
    {
        return Err(EditorError::invalid_input("该转写版本已登记，请新建版本"));
    }
    if activate {
        change(p, "保存原词与时间证据");
        p.workspace
            .guidance
            .active
            .insert(t.media_id.clone(), revision.clone());
    }
    p.workspace.guidance.transcripts.push(t);
    if activate {
        reanchor_linked_items(p)?;
    } else {
        mark_required(p);
        p.touch();
    }
    Ok(
        json!({"transcript_revision":revision,"revision":p.revision,"active":activate,"warnings":p.workspace.guidance.warnings}),
    )
}

pub fn handle(method: &str, args: &Value, p: &mut ProjectFile) -> Result<Value> {
    if method == "words.list" {
        let clips = instances(p);
        let projected = project_words(p, &clips);
        // 查询使用本次核实的来源状态，不写回工程或历史。
        let mut preview = p.clone();
        apply_projection(&mut preview, &clips, &projected)?;
        return Ok(
            json!({"revision":p.revision,"active":p.workspace.guidance.active,"transcripts":p.workspace.guidance.transcripts,
            "projected":projected,"warnings":preview.workspace.guidance.warnings}),
        );
    }
    if method == "transcript.record" {
        let media = required(args, "media_id")?;
        let (sha, duration, _, stream) = source(p, media)?;
        if required(args, "source_version")? != sha {
            return Err(ws::conflict());
        }
        let kind = args["timing_source"].as_str().unwrap_or("manual");
        if !matches!(kind, "manual" | "estimated") {
            return Err(EditorError::invalid_input(
                "导入时间只可登记为人工标注或估算",
            ));
        }
        let mut words: Vec<Word> = serde_json::from_value(args["words"].clone())
            .map_err(|_| EditorError::invalid_input("来源词结构无效"))?;
        let confirmed = kind == "manual" && args["confirm"] == true;
        if ["start_ms", "end_ms"]
            .iter()
            .any(|k| args.get(k).is_some_and(|v| !v.is_u64()))
        {
            return Err(EditorError::invalid_input("区间须为非负毫秒数"));
        }
        let (first, stop) = source_window(p, media, args, duration)?;
        let a = args["start_ms"].as_u64().unwrap_or(first);
        let b = args["end_ms"].as_u64().unwrap_or(stop);
        if a < first || a >= b || b > stop || words.iter().any(|w| w.start_ms < a || w.end_ms > b) {
            return Err(EditorError::invalid_input("人工时间不在所选来源区间内"));
        }
        // 嵌套对白可能跨过多条短词，不能只比较相邻两项。
        let mut longest = 0;
        for i in 1..words.len() {
            if words[i].start_ms < words[longest].end_ms {
                words[i].overlapping = true;
                words[longest].overlapping = true;
            }
            if words[i].end_ms > words[longest].end_ms {
                longest = i;
            }
        }
        for w in &mut words {
            w.start_reliable = confirmed;
            w.end_reliable = confirmed;
        }
        let t = Transcript {
            media_id: media.into(),
            source_version: sha,
            stream,
            revision: uuid::Uuid::new_v4().to_string(),
            words,
            timing_source: kind.into(),
            unit: "ms".into(),
            backend: "human".into(),
            confirmed,
            diagnostics: json!({}),
        };
        return save_transcript(p, t, duration, args["activate"] != false);
    }
    if method == "transcript.activate" {
        let rev = required(args, "transcript_revision")?;
        let t = p
            .workspace
            .guidance
            .transcripts
            .iter()
            .find(|v| v.revision == rev)
            .ok_or_else(ws::conflict)?;
        if source(p, &t.media_id)?.0 != t.source_version {
            return Err(ws::conflict());
        }
        let media = t.media_id.clone();
        change(p, "切换转写版本");
        p.workspace.guidance.active.insert(media, rev.into());
        reanchor_linked_items(p)?;
        return Ok(json!({"revision":p.revision,"warnings":p.workspace.guidance.warnings}));
    }
    if method == "words.source" {
        let media = required(args, "media_id")?;
        let (sha, duration, _, stream) = source(p, media)?;
        return Ok(
            json!({"media_id":media,"source_version":sha,"duration_ms":duration,"stream":stream}),
        );
    }
    let kind = required(args, "target_type")?;
    let id = required(args, "target_id")?;
    let remove = method == "anchor.remove";
    if remove && args["confirm"] != true {
        return Err(EditorError::invalid_input("移除物件须确认"));
    }
    let anchor: Option<WordAnchor> = if method == "anchor.set" {
        let mut a: WordAnchor = serde_json::from_value(args["anchor"].clone())
            .map_err(|_| EditorError::invalid_input("词锚格式无效"))?;
        if source(p, &a.start_word.media_id)?.0 != a.start_word.source_version {
            return Err(ws::conflict());
        }
        if let Some(end) = &a.end_word {
            if end.media_id != a.start_word.media_id
                || end.transcript_revision != a.start_word.transcript_revision
                || end.source_version != a.start_word.source_version
            {
                return Err(EditorError::invalid_input("首尾词必须属于相同转写版本"));
            }
        }
        // 初次绑定必须选择该词所在的确切片段，只有已绑定对象才沿分割关系自动重连。
        let clips = instances(p);
        let instance = clips
            .iter()
            .find(|c| c.id == a.clip_instance_id)
            .ok_or_else(ws::conflict)?;
        let projected = project_words(p, &clips);
        if std::iter::once(&a.start_word)
            .chain(a.end_word.iter())
            .any(|r| {
                !projected
                    .iter()
                    .any(|w| w.clip_instance_id == instance.id && w.source.as_ref() == Some(r))
            })
        {
            return Err(EditorError::new(
                "ANCHOR_INVALID",
                409,
                "所选片段不包含完整的首尾词",
            ));
        }
        a.selection = instance.selection.clone();
        Some(a)
    } else {
        None
    };
    change(
        p,
        if remove {
            "确认移除词锚物件"
        } else if anchor.is_some() {
            "绑定来源词"
        } else {
            "保留原位并解除词锚"
        },
    );
    match kind {
        "overlay" => {
            if p.tracks
                .iter()
                .any(|t| t.locked && (t.kind == "overlay" || t.track_id == "t1"))
            {
                return Err(EditorError::locked_target("包装已锁定"));
            }
            let i = p
                .overlays
                .iter()
                .position(|o| o.overlay_id == id)
                .ok_or_else(|| EditorError::not_found("包装不存在"))?;
            if anchor.is_none() && p.overlays[i].word_anchor.is_none() {
                return Err(EditorError::invalid_input("包装没有词锚，请刷新目标"));
            }
            if remove {
                p.overlays.remove(i);
            } else {
                p.overlays[i].word_anchor = anchor;
            }
        }
        "audio" => {
            let i = p
                .audio_clips
                .iter()
                .position(|c| c.clip_id == id)
                .ok_or_else(|| EditorError::not_found("音效不存在"))?;
            let c = &p.audio_clips[i];
            if !matches!(c.track_id.as_str(), "a5" | "a6")
                || c.duration_ms > 10000
                || c.stem_origin.as_deref() == Some("separated")
            {
                return Err(EditorError::invalid_input("仅独立短音效可以绑定词锚"));
            }
            if c.locked
                || p.audio_tracks
                    .iter()
                    .any(|t| t.locked && t.track_id == c.track_id)
            {
                return Err(EditorError::locked_target("音效已锁定"));
            }
            if anchor.is_none() && p.audio_clips[i].word_anchor.is_none() {
                return Err(EditorError::invalid_input("音效没有词锚，请刷新目标"));
            }
            if remove {
                p.audio_clips.remove(i);
            } else {
                p.audio_clips[i].word_anchor = anchor;
            }
        }
        _ => return Err(EditorError::invalid_input("目标须为包装或短音效")),
    }
    reanchor_linked_items(p)?;
    if method == "anchor.set" {
        if let Some(w) = p
            .workspace
            .guidance
            .warnings
            .iter()
            .find(|w| w.target_id == id && w.target_type == kind)
        {
            return Err(EditorError::new(
                "ANCHOR_INVALID",
                409,
                format!("无法绑定，请核对来源、词边界和片段（{}）", w.reason),
            ));
        }
    }
    Ok(json!({"revision":p.revision,"warnings":p.workspace.guidance.warnings}))
}

pub fn project_source_range(
    g: &Guidance,
    src: &str,
    dest: &str,
    a: u64,
    b: u64,
    depth: u8,
) -> Option<(u64, u64)> {
    if src == dest {
        return Some((a, b));
    }
    if depth >= 32 {
        return None;
    }
    let d = g.derived.get(dest)?;
    let (s, e) = project_source_range(g, src, &d.parent, a, b, depth + 1)?;
    let end = d.source_start.checked_add(d.source_length)?;
    if s >= end || e <= d.source_start {
        return None;
    }
    let map = super::time_map::TimeMap {
        start: d.source_start,
        end,
        output: 0,
        duration: d.duration,
        points: &d.points,
    };
    Some((map.at(s.max(d.source_start)), map.at(e.min(end))))
}

pub fn mark_required(p: &mut ProjectFile) {
    if !p
        .workspace
        .required
        .iter()
        .any(|v| v == "timed-evidence-v1")
    {
        p.workspace.required.push("timed-evidence-v1".into())
    }
}

/// 仅检查会被实际混出的音频实例。未分离混音的画面剪点仍是声音剪点。
fn audible(p:&ProjectFile)->Vec<Instance>{
    let mut list=instances(p);
    list.retain(|c|{
        let (muted,gain,_)=effective_audio_track_export_state(p,&c.stream);
        if muted||gain<=0.001||c.stale{return false}
        if c.stream=="a2"{
            p.audio_clips.iter().any(|a|a.clip_id==c.id&&!a.muted&&a.volume>0.001)
        }else{
            p.primary_video_track().is_some_and(|v|v.clips.iter().any(|a|a.clip_id==c.id&&!a.muted&&a.volume>0.001))
        }
    });
    list
}
pub(super) fn spoken(p:&ProjectFile)->Vec<SubtitleWord>{project_words(p,&audible(p))}
pub(super) fn cuts(p:&ProjectFile)->std::collections::BTreeSet<u64>{
    let clips=audible(p);
    let mut out=std::collections::BTreeSet::new();
    let g=&p.workspace.guidance;
    let end=|c:&Instance|c.source.saturating_add(((c.end-c.start)as f64*c.rate).round()as u64);
    for c in &clips{
        for t in g.transcripts.iter().filter(|t|t.stream==c.stream&&t.confirmed&&t.backend=="human"&&t.timing_source=="manual"
            &&g.active.get(&t.media_id)==Some(&t.revision)&&(t.media_id!=c.media||c.version==t.source_version)){
            for w in t.words.iter().filter(|w|w.start_reliable&&w.end_reliable&&!w.overlapping&&w.confidence_bp.is_none_or(|v|v>=9000)){
                let (Some(a),Some(b))=(source_time(g,&t.media_id,&c.media,w.start_ms,0),source_time(g,&t.media_id,&c.media,w.end_ms,0))else{continue};
                for (pos,at,left) in [(c.source,c.start,true),(end(c),c.end,false)]{
                    if a<pos&&pos<b&&!clips.iter().any(|o|o.media==c.media&&o.stream==c.stream&&o.version==c.version&&
                        if left{o.end==at&&end(o)==pos}else{o.start==at&&o.source==pos}){out.insert(at);}
                }
            }
        }
    }
    out
}
