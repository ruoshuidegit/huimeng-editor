//! 主轨编辑、语义保护和返修共用同一份工程时钟。所有计划先在副本上校验。
use super::{
    media_index::required,
    model::*,
    smart_polish::{SmartDecision, SmartPlan},
    workspace as ws,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};
type Result<T> = std::result::Result<T, EditorError>;
fn bad(msg: &str) -> EditorError {
    EditorError::invalid_input(msg)
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Edits {
    pub links: BTreeMap<String, String>,
    pub protected: Vec<Event>,
    pub story_order: Vec<String>,
    pub replacements: BTreeMap<String, Value>,
    pub gaps: Vec<Value>,
    pub reviewed: Option<String>,
    pub pending: Vec<String>,
    #[serde(skip_serializing_if="BTreeMap::is_empty")]
    pub picture: BTreeMap<String, super::picture::Origin>,
    pub decisions: BTreeMap<String, Value>,
}
impl Edits {
    pub fn empty(&self) -> bool {
        self == &Self::default()
    }
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Event {
    pub id: String,
    pub clip_id: String,
    pub start_ms: u64,
    pub end_ms: u64,
    pub kind: String,
    pub reason: String,
}
pub fn mark(p: &mut ProjectFile) {
    if !p.workspace.required.iter().any(|k| k == "editorial-v1") {
        p.workspace.required.push("editorial-v1".into())
    }
}
pub fn protects(p: &ProjectFile, s: u64, e: u64) -> bool {
    s < e
        && p.workspace
            .edits
            .protected
            .iter()
            .any(|v| v.start_ms < e && s < v.end_ms)
}
fn story_order(p: &ProjectFile) -> Vec<String> {
    let mut events = p
        .workspace
        .edits
        .protected
        .iter()
        .filter(|e| matches!(e.kind.as_str(), "story" | "required" | "action"))
        .collect::<Vec<_>>();
    events.sort_by_key(|e| (e.start_ms, e.end_ms));
    events.into_iter().map(|v| v.id.clone()).collect()
}
pub(super) fn story_order_valid(p: &ProjectFile) -> bool {
    p.workspace.edits.story_order.is_empty() || p.workspace.edits.story_order == story_order(p)
}
pub fn picture_key(p: &ProjectFile) -> Result<String> {
    let clips: Vec<_> = p
        .primary_video_track()
        .into_iter()
        .flat_map(|v| &v.clips)
        .map(|c| {
            let media = p.find_media(&c.media_id);
            (
                &c.clip_id,
                &c.media_id,
                c.start_ms,
                c.duration_ms,
                c.source_in_ms,
                c.speed,
                c.rotation,
                c.flip_horizontal,
                (
                    &c.visual_effect,
                    &c.flashback_spans,
                    c.fade_in_ms,
                    c.fade_out_ms,
                ),
                &c.transition,
                c.transition_duration_ms,
                &c.cloud_ref,
                media.map(|v| &v.sha256_prefix),
            )
        })
        .collect();
    ws::digest(&(
        p.width,
        p.height,
        p.fps,
        clips,
        &p.time_jumps,
        &p.workspace.edits.protected,
        &p.workspace.episodes,
    ))
}
pub fn reviewed(p: &ProjectFile) -> bool {
    p.workspace.edits.gaps.is_empty()
        && p.workspace
            .edits
            .reviewed
            .as_ref()
            .is_some_and(|v| picture_key(p).ok().as_ref() == Some(v))
        && super::smart_polish::verify_media(p).is_ok()
}
fn video(p: &ProjectFile) -> Result<&[TrackClip]> {
    Ok(&p
        .primary_video_track()
        .ok_or_else(|| bad("缺少主视频轨"))?
        .clips)
}
fn clip<'a>(p: &'a ProjectFile, id: &str) -> Result<&'a TrackClip> {
    video(p)?
        .iter()
        .find(|v| v.clip_id == id)
        .ok_or_else(ws::conflict)
}
fn offset(t: u64, by: i128) -> Result<u64> {
    u64::try_from(t as i128 + by).map_err(|_| bad("联动物件将超出时间轴，请先调整其位置"))
}
fn overlaps(s: u64, e: u64, c: &TrackClip) -> u64 {
    e.min(c.end_ms()).saturating_sub(s.max(c.start_ms))
}
pub(super) fn cross_bed(old: &[TrackClip], audio: &AudioClip) -> bool {
    matches!(audio.track_id.as_str(), "a3" | "a4")
        && audio.duration_ms >= 3000
        && old
            .iter()
            .filter(|c| {
                overlaps(audio.start_ms, audio.end_ms(), c) >= 500.min(c.duration_ms.div_ceil(2))
            })
            .take(2)
            .count()
            == 2
}
fn owner<'a>(old: &'a [TrackClip], s: u64, e: u64, keep_cross: bool) -> Option<&'a TrackClip> {
    if s == e {
        return old.iter().find(|c| c.start_ms <= s && s < c.end_ms());
    }
    let mut hit = None;
    let mut best = 0;
    let mut count = 0;
    for c in old {
        let amount = overlaps(s, e, c);
        if amount > 0 && amount >= 500.min(c.duration_ms.div_ceil(2)) {
            count += 1;
        }
        if amount > best {
            hit = Some(c);
            best = amount;
        }
    }
    if keep_cross && count >= 2 {
        None
    } else {
        hit
    }
}
fn key(kind: &str, id: &str) -> String {
    format!("{kind}:{id}")
}
fn paired<'a>(
    p: &'a ProjectFile,
    kind: &str,
    id: &str,
    s: u64,
    e: u64,
    cross: bool,
) -> Option<&'a TrackClip> {
    let old = p.primary_video_track()?.clips.as_slice();
    if let Some(link) = p.workspace.edits.links.get(&key(kind, id)) {
        return old.iter().find(|v| &v.clip_id == link);
    }
    owner(old, s, e, cross)
}
/// 绑定归属跟随原区间切分。归属点恰在边界时交给后段，独立对象不参与。
pub(super) fn remap_links(p: &mut ProjectFile, parts: &[(&str, u64, u64, &str)]) -> Result<()> {
    if p.workspace.edits.links.is_empty() {
        return Ok(());
    }
    let mut starts = BTreeMap::new();
    for c in &p.audio_clips {
        starts.insert(key("audio", &c.clip_id), c.start_ms);
    }
    for o in &p.overlays {
        starts.insert(key("overlay", &o.overlay_id), o.start_ms);
    }
    for c in &p.subtitles {
        starts.insert(key("subtitle", &c.cue_id), c.start_ms);
    }
    for m in &p.markers {
        starts.insert(key("marker", &m.marker_id), m.at_ms);
    }
    for (target, owner) in &mut p.workspace.edits.links {
        if owner == "independent" {
            continue;
        }
        let Some(&at) = starts.get(target) else {
            continue;
        };
        let mut candidates = parts.iter().filter(|part| part.0 == owner);
        let Some(first) = candidates.next() else {
            continue;
        };
        let mut selected = first;
        for part in candidates {
            if at >= part.1 {
                selected = part;
            }
        }
        if selected.3 != owner {
            if p.tracks.iter().any(|t| {
                t.locked
                    && ((target.starts_with("overlay:")
                        && (t.kind == "overlay" || t.track_id == "t1"))
                        || (target.starts_with("subtitle:") && t.kind == "subtitle"))
            }) {
                return Err(EditorError::locked_target("分段会修改锁定物件的配对"));
            }
            if p.audio_clips.iter().any(|a| {
                key("audio", &a.clip_id) == *target
                    && (a.locked
                        || p.audio_tracks
                            .iter()
                            .any(|t| t.track_id == a.track_id && t.locked))
            }) {
                return Err(EditorError::locked_target("分段会修改锁定音频的配对"));
            }
            *owner = selected.3.to_owned();
        }
    }
    Ok(())
}
pub(super) fn independent_cues(p: &ProjectFile) -> BTreeSet<String> {
    let links = &p.workspace.edits.links;
    let mut ids: BTreeSet<_> = p
        .audio_clips
        .iter()
        .filter(|a| {
            a.track_id == "a2"
                && links
                    .get(&key("audio", &a.clip_id))
                    .is_some_and(|v| v == "independent")
        })
        .filter_map(|a| a.subtitle_cue_id.clone())
        .collect();
    ids.extend(
        p.subtitles
            .iter()
            .filter(|c| {
                links
                    .get(&key("subtitle", &c.cue_id))
                    .is_some_and(|v| v == "independent")
            })
            .map(|c| c.cue_id.clone()),
    );
    ids
}
fn voice_owner<'a>(p: &'a ProjectFile, c: &AudioClip) -> Option<&'a TrackClip> {
    if !p
        .workspace
        .edits
        .links
        .contains_key(&key("audio", &c.clip_id))
    {
        if let Some(cue) = c
            .subtitle_cue_id
            .as_ref()
            .and_then(|id| p.subtitles.iter().find(|v| v.cue_id == *id))
        {
            if p.workspace
                .edits
                .links
                .contains_key(&key("subtitle", &cue.cue_id))
            {
                return paired(p, "subtitle", &cue.cue_id, cue.start_ms, cue.end_ms, true);
            }
        }
    }
    paired(p, "audio", &c.clip_id, c.start_ms, c.end_ms(), true)
}
fn mapped(old: &TrackClip, next: &[TrackClip]) -> Option<i128> {
    next.iter()
        .find(|c| c.clip_id == old.clip_id)
        .map(|c| c.start_ms as i128 - old.start_ms as i128)
}
/// 统一核对候选事务的最终效果，包括联动、重锚及配乐重排。单独切换锁不改变对象内容。
pub(super) fn guard_locked(old: &ProjectFile, next: &ProjectFile) -> Result<()> {
    let locked = || EditorError::locked_target("操作会改变锁定的画面、音频、字幕、包装或配乐决定");
    for t in &old.tracks {
        let after = next
            .tracks
            .iter()
            .find(|v| v.track_id == t.track_id)
            .ok_or_else(ws::conflict)?;
        if t.locked
            && (t.clips.len() != after.clips.len()
                || json!(t.clips) != json!(after.clips)
                || t.volume != after.volume
                || t.muted != after.muted
                || t.kind == "subtitle" && json!(old.subtitles) != json!(next.subtitles)
                || (t.kind == "overlay" || t.track_id == "t1")
                    && json!(old.overlays) != json!(next.overlays))
        {
            return Err(locked());
        }
        for c in t.clips.iter().filter(|c| c.locked) {
            let mut same = after
                .clips
                .iter()
                .find(|v| v.clip_id == c.clip_id)
                .ok_or_else(locked)?
                .clone();
            same.locked = c.locked;
            if json!(same) != json!(c) {
                return Err(locked());
            }
        }
    }
    for a in &old.audio_clips {
        if (a.locked
            || old
                .audio_tracks
                .iter()
                .any(|v| v.track_id == a.track_id && v.locked))
            && (old.workspace.edits.links.get(&key("audio", &a.clip_id))
                != next.workspace.edits.links.get(&key("audio", &a.clip_id))
                || !next
                    .audio_clips
                    .iter()
                    .any(|c| c.clip_id == a.clip_id && json!(c) == json!(a)))
        {
            return Err(locked());
        }
    }
    for meta in old.audio_tracks.iter().filter(|t| t.locked) {
        if meta.track_id == "a1" {
            let sound = |p: &ProjectFile| {
                p.primary_video_track()
                    .into_iter()
                    .flat_map(|t| &t.clips)
                    .filter(|c| p.find_media(&c.media_id).is_some_and(|m| m.has_audio))
                    .map(|c| {
                        json!([
                            c.clip_id,
                            c.media_id,
                            c.start_ms,
                            c.duration_ms,
                            c.source_in_ms,
                            c.speed,
                            c.muted,
                            c.volume,
                            c.fade_in_ms,
                            c.fade_out_ms
                        ])
                    })
                    .collect::<Vec<_>>()
            };
            if sound(old) != sound(next) {
                return Err(locked());
            }
        }
        if next
            .audio_clips
            .iter()
            .filter(|c| c.track_id == meta.track_id)
            .count()
            != old
                .audio_clips
                .iter()
                .filter(|c| c.track_id == meta.track_id)
                .count()
        {
            return Err(locked());
        }
    }
    if let Some(plan) = &old.score_plan {
        for q in plan.cues.iter().filter(|q| q.locked) {
            if !next.score_plan.as_ref().is_some_and(|v| v.cues.contains(q)) {
                return Err(locked());
            }
        }
    }
    Ok(())
}

pub fn validate(old: &ProjectFile, next: &ProjectFile) -> Result<()> {
    check_project_capacity(next)?;
    let track = next.primary_video_track().ok_or_else(ws::conflict)?;
    if track.clips.is_empty() {
        return Err(bad("主轨至少保留一个镜头"));
    }
    if !story_order_valid(next) {
        return Err(bad("本次编辑将打乱已确认的必保剧情顺序"));
    }
    for e in &next.workspace.edits.protected {
        if !track.clips.iter().any(|c| {
            c.clip_id == e.clip_id
                && c.start_ms <= e.start_ms
                && e.start_ms < e.end_ms
                && e.end_ms <= c.end_ms()
        }) {
            return Err(EditorError::speech_protected("必保事件已离开对应画面"));
        }
    }
    let mut end = 0;
    let mut ids = BTreeSet::new();
    for (i, c) in track.clips.iter().enumerate() {
        if !ids.insert(&c.clip_id)
            || c.duration_ms < 40
            || c.start_ms < end
            || c.start_ms.checked_add(c.duration_ms).is_none()
        {
            return Err(bad("主轨片段重叠、时长无效或实例重复"));
        }
        if let Some(d) = c.transition_duration_ms.filter(|v| *v > 0) {
            if i == 0
                || d > c.duration_ms / 2
                || d > track.clips[i - 1].duration_ms / 2
                || end != c.start_ms
            {
                return Err(bad("转场缺少相邻画面余量，请先调整转场"));
            }
        }
        end = c.end_ms();
    }
    guard_locked(old,next)?;
    for a in &next.audio_clips {
        if a.gain_points.iter().any(|v| {
            v.time_ms > a.duration_ms || !v.level.is_finite() || !(0.0..=2.).contains(&v.level)
        }) || a
            .gain_points
            .windows(2)
            .any(|w| w[0].time_ms >= w[1].time_ms)
        {
            return Err(bad("音频增益包络超出范围"));
        }
    }
    if let Some(plan) = &next.score_plan {
        if plan.cues.windows(2).any(|w| w[0].end_ms > w[1].start_ms)
            || plan.cues.iter().any(|v| v.end_ms <= v.start_ms)
        {
            return Err(bad("配乐决定发生重叠"));
        }
    }
    Ok(())
}
pub(super) fn link_layers(
    p: &mut ProjectFile,
    old: &ProjectFile,
    next: &[TrackClip],
    copy: &BTreeMap<String, String>,
) -> Result<()> {
    let delta = |c: &TrackClip| mapped(c, next);
    let mut deleted = BTreeSet::new();
    let mut cue_moves = BTreeMap::new();
    let mut copied_cues = BTreeMap::new();
    let mut cues = vec![];
    for s in &old.subtitles {
        let explicit = old.workspace.edits.links.get(&key("subtitle", &s.cue_id));
        let mut dub_owner = None;
        for voice in old
            .audio_clips
            .iter()
            .filter(|v| v.track_id == "a2" && v.subtitle_cue_id.as_deref() == Some(&s.cue_id))
        {
            let owner = voice_owner(old, voice);
            let id = owner.map_or("independent", |v| v.clip_id.as_str());
            if explicit.is_some_and(|v| v != id) || dub_owner.is_some_and(|previous| previous != id)
            {
                return Err(bad("同一字幕与实际对白指向不同画面，请先统一配对"));
            }
            dub_owner = Some(id);
        }
        let c = match dub_owner {
            Some("independent") => None,
            Some(id) => Some(clip(old, id)?),
            None => paired(old, "subtitle", &s.cue_id, s.start_ms, s.end_ms, true),
        };
        let mut cue = s.clone();
        if let Some(c) = c {
            if let Some(d) = delta(c) {
                cue.start_ms = offset(s.start_ms, d)?;
                cue.end_ms = offset(s.end_ms, d)?;
                cue_moves.insert(s.cue_id.clone(), d);
            } else {
                deleted.insert(s.cue_id.clone());
                continue;
            }
            if let Some(child) = copy.get(&c.clip_id) {
                let mut dup = s.clone();
                let shift = next
                    .iter()
                    .find(|v| v.clip_id == *child)
                    .ok_or_else(ws::conflict)?
                    .start_ms as i128
                    - c.start_ms as i128;
                dup.cue_id = stable_uuid(child, &s.cue_id);
                dup.start_ms = offset(s.start_ms, shift)?;
                dup.end_ms = offset(s.end_ms, shift)?;
                copied_cues.insert(s.cue_id.clone(), dup.cue_id.clone());
                p.workspace
                    .edits
                    .links
                    .insert(key("subtitle", &dup.cue_id), child.clone());
                cues.push(dup);
            }
        }
        cues.push(cue);
    }
    cues.sort_by_key(|v| v.start_ms);
    p.subtitles = cues;
    // A2 词锚使用复制后的对白实例。副本继承源词表，实例不能与原件混用。
    let mut voice_copies = BTreeMap::new();
    for a in old.audio_clips.iter().filter(|a| a.track_id == "a2") {
        if let Some(child) = voice_owner(old, a).and_then(|c| copy.get(&c.clip_id)) {
            let dup = stable_uuid(child, &a.clip_id);
            super::words::inherit(p, &a.clip_id, &dup);
            voice_copies.insert(a.clip_id.clone(), (dup, a.start_ms, a.end_ms()));
        }
    }
    let anchor_owner = |id: &str| -> Option<&TrackClip> {
        if voice_copies.contains_key(id) {
            voice_owner(old, old.audio_clips.iter().find(|c| c.clip_id == id)?)
        } else {
            video(old).ok()?.iter().find(|c| c.clip_id == id)
        }
    };
    let mut overlays = vec![];
    for o in &old.overlays {
        let mut v = o.clone();
        let c = if let Some(anchor) = &o.word_anchor {
            anchor_owner(&anchor.clip_instance_id)
        } else {
            paired(old, "overlay", &o.overlay_id, o.start_ms, o.end_ms, true)
        };
        if let Some(c) = c {
            if o.word_anchor.is_none() {
                let Some(d) = delta(c) else { continue };
                v.start_ms = offset(o.start_ms, d)?;
                v.end_ms = offset(o.end_ms, d)?;
            }
            if let Some(child) = copy.get(&c.clip_id) {
                let mut dup = o.clone();
                dup.overlay_id = stable_uuid(child, &o.overlay_id);
                let d = next.iter().find(|v| v.clip_id == *child).unwrap().start_ms as i128
                    - c.start_ms as i128;
                dup.start_ms = offset(o.start_ms, d)?;
                dup.end_ms = offset(o.end_ms, d)?;
                if let Some(a) = dup.word_anchor.as_mut() {
                    a.clip_instance_id = voice_copies
                        .get(&a.clip_instance_id)
                        .map_or(child.clone(), |v| v.0.clone())
                }
                p.workspace
                    .edits
                    .links
                    .insert(key("overlay", &dup.overlay_id), child.clone());
                overlays.push(dup)
            }
        }
        overlays.push(v);
    }
    overlays.sort_by_key(|v| !old.overlays.iter().any(|o| o.overlay_id == v.overlay_id));
    p.overlays = overlays;
    let mut audio = vec![];
    for a in &old.audio_clips {
        let mut v = a.clone();
        let pair = old.workspace.edits.links.get(&key("audio", &a.clip_id));
        if pair.is_some_and(|v| v == "independent") {
            audio.push(v);
            continue;
        }
        let bed = matches!(a.track_id.as_str(), "a3" | "a4") && a.duration_ms >= 3000;
        let c = if let Some(anchor) = &a.word_anchor {
            anchor_owner(&anchor.clip_instance_id)
        } else if a.track_id == "a2" {
            voice_owner(old, a)
        } else {
            paired(
                old,
                "audio",
                &a.clip_id,
                a.start_ms,
                a.end_ms(),
                bed || a.track_id == "a2",
            )
        };
        if a.word_anchor.is_none() {
            let sub_move = a.subtitle_cue_id.as_ref().and_then(|s| cue_moves.get(s));
            if a.track_id == "a2"
                && a.subtitle_cue_id
                    .as_ref()
                    .is_some_and(|s| deleted.contains(s))
            {
                return Err(EditorError::speech_protected(
                    "删除会带走配对对白，请先核实对白",
                ));
            }
            if let Some(d) = sub_move.filter(|_| a.track_id == "a2" && pair.is_none()) {
                v.start_ms = offset(a.start_ms, *d)?;
            } else if let Some(c) = c {
                let Some(d) = delta(c) else {
                    if a.track_id == "a2" {
                        return Err(EditorError::speech_protected("独立对白需先确认保留方式"));
                    }
                    continue;
                };
                v.start_ms = offset(a.start_ms, d)?;
            }
        }
        if let Some((c, child)) = c.and_then(|c| copy.get(&c.clip_id).map(|v| (c, v))) {
            let mut dup = a.clone();
            dup.clip_id = stable_uuid(child, &a.clip_id);
            let d = next.iter().find(|v| v.clip_id == *child).unwrap().start_ms as i128
                - c.start_ms as i128;
            dup.start_ms = offset(a.start_ms, d)?;
            if let Some(anchor) = dup.word_anchor.as_mut() {
                anchor.clip_instance_id = voice_copies
                    .get(&anchor.clip_instance_id)
                    .map_or(child.clone(), |v| v.0.clone());
            }
            if let Some(id) = &a.subtitle_cue_id {
                dup.subtitle_cue_id = copied_cues.get(id).cloned();
            }
            p.workspace
                .edits
                .links
                .insert(key("audio", &dup.clip_id), child.clone());
            audio.push(dup);
        }
        audio.push(v);
    }
    audio.sort_by_key(|v| !old.audio_clips.iter().any(|o| o.clip_id == v.clip_id));
    p.audio_clips = audio;
    let mut markers = vec![];
    for m in &old.markers {
        let mut v = m.clone();
        if let Some(c) = paired(old, "marker", &m.marker_id, m.at_ms, m.at_ms, false) {
            let Some(d) = delta(c) else { continue };
            v.at_ms = offset(m.at_ms, d)?;
            if let Some(child) = copy.get(&c.clip_id) {
                let mut dup = v.clone();
                dup.marker_id = stable_uuid(child, &m.marker_id);
                dup.at_ms = offset(
                    m.at_ms,
                    next.iter().find(|v| v.clip_id == *child).unwrap().start_ms as i128
                        - c.start_ms as i128,
                )?;
                p.workspace
                    .edits
                    .links
                    .insert(key("marker", &dup.marker_id), child.clone());
                markers.push(dup);
            }
        }
        markers.push(v);
    }
    markers.sort_by_key(|v| v.at_ms);
    p.markers = markers;
    if let Some(plan) = p.score_plan.as_mut() {
        let mut cues = vec![];
        for q in &plan.cues {
            let mut v = q.clone();
            if let Some(c) = owner(video(old)?, q.start_ms, q.end_ms, true) {
                let Some(d) = delta(c) else { continue };
                v.start_ms = offset(q.start_ms, d)?;
                v.end_ms = offset(q.end_ms, d)?;
            }
            cues.push(v);
        }
        cues.sort_by_key(|v| v.start_ms);
        plan.cues = cues;
    }
    for event in &mut p.workspace.edits.protected {
        let c = clip(old, &event.clip_id)?;
        let d = delta(c).ok_or_else(|| EditorError::speech_protected("必保事件不能删除"))?;
        event.start_ms = offset(event.start_ms, d)?;
        event.end_ms = offset(event.end_ms, d)?;
    }
    Ok(())
}

/// 增量同步与本地重排共用一次归属计算，随后只补齐云端实际返回的字幕。
pub(super) fn reconcile_sync(old: &ProjectFile, next: &mut ProjectFile) -> Result<()> {
    if old.main_track_magnet.is_none() && old.workspace.edits.empty() {
        return Ok(());
    }
    let clips = video(next)?.to_vec();
    if json!(video(old)?) == json!(clips) {
        return Ok(());
    }
    link_layers(next, old, &clips, &BTreeMap::new())?;
    put_track(next, clips);
    super::words::reanchor_linked_items(next)?;
    validate(old, next)
}

fn selected(args: &Value) -> Result<BTreeSet<String>> {
    let items: Vec<String> = if args["clip_ids"].is_array() {
        serde_json::from_value(args["clip_ids"].clone()).map_err(|_| ws::conflict())?
    } else {
        vec![required(args, "clip_id")?.into()]
    };
    let set: BTreeSet<_> = items.iter().cloned().collect();
    if set.is_empty() || set.len() != items.len() {
        return Err(bad("请选中不重复的片段"));
    }
    Ok(set)
}
pub(super) fn put_track(p: &mut ProjectFile, clips: Vec<TrackClip>) {
    p.time_jumps.retain(|j| {
        clips
            .iter()
            .take(clips.len().saturating_sub(1))
            .any(|c| c.clip_id == j.after_clip_id)
    });
    p.primary_video_track_mut().unwrap().clips = clips;
    if let Some(mut sp) = p.score_plan.take() {
        if !sp.cues.is_empty() {
            sp.source_key = compute_score_source_key(p);
            p.score_plan = Some(sp);
        }
    }
    p.findings.clear();
    p.last_analysis = None;
    p.last_rhythm = None;
    p.last_contact_sheets.clear();
    p.last_render = None;
    p.last_jianying_export = None;
    p.last_clips_zip_export = None;
    p.last_stems_export = None;
}
fn edit_track(p: &mut ProjectFile, args: &Value) -> Result<Value> {
    let action = required(args, "action")?;
    let old = p.clone();
    let mut next = video(p)?.to_vec();
    next.sort_by_key(|v| v.start_ms);
    let mut copies = BTreeMap::new();
    let mut independent = false;
    if action == "insert" {
        if p.cloud_binding.is_some() {
            return Err(bad("请通过分镜候选与增量同步核对新增画面的来源"));
        }
        let m = p
            .find_media(required(args, "media_id")?)
            .ok_or_else(ws::conflict)?;
        super::media_index::identity(p, m)?;
        let at = args["at_ms"].as_u64().unwrap_or(p.total_duration_ms());
        let start = args["source_in_ms"].as_u64().unwrap_or(0);
        let length = args["duration_ms"]
            .as_u64()
            .unwrap_or(m.duration_ms.saturating_sub(start));
        if length < 100 || start.checked_add(length).is_none_or(|t| t > m.duration_ms) {
            return Err(bad("新增画面区间越界"));
        }
        let id = stable_uuid(
            &p.project_id,
            &format!("insert:{}:{}:{at}", p.revision, m.media_id),
        );
        let item = TrackClip {
            clip_id: id,
            media_id: m.media_id.clone(),
            label: "插入画面".into(),
            start_ms: at,
            duration_ms: length,
            source_in_ms: start,
            speed: 1.,
            volume: 1.,
            muted: false,
            locked: false,
            fade_in_ms: 0,
            fade_out_ms: 0,
            flip_horizontal: false,
            rotation: 0,
            cloud_ref: None,
            transition: None,
            transition_duration_ms: None,
            visual_effect: None,
            flashback_spans: None, reverse: false,
        };
        let index = next.partition_point(|v| v.start_ms < at);
        next.insert(index, item);
    } else if action == "magnet" {
        p.main_track_magnet = Some(args["enabled"].as_bool().ok_or_else(ws::conflict)?);
    } else if action == "pair" {
        let kind = required(args, "target_type")?;
        let id = required(args, "target_id")?;
        let to = required(args, "clip_id")?;
        if to != "independent" {
            clip(p, to)?;
        }
        let allowed = match kind {
            "audio" => p.audio_clips.iter().any(|c| {
                c.clip_id == id
                    && !c.locked
                    && c.word_anchor.is_none()
                    && !p
                        .audio_tracks
                        .iter()
                        .any(|t| t.track_id == c.track_id && t.locked)
            }),
            "overlay" => {
                p.overlays
                    .iter()
                    .any(|o| o.overlay_id == id && o.word_anchor.is_none())
                    && !p.tracks.iter().any(|t| t.locked && t.kind == "overlay")
            }
            "marker" => p.markers.iter().any(|v| v.marker_id == id),
            "subtitle" => {
                p.subtitles.iter().any(|v| v.cue_id == id)
                    && !p.tracks.iter().any(|t| t.locked && t.kind == "subtitle")
            }
            _ => false,
        };
        if !allowed {
            return Err(bad("对象不存在、已锁定或优先使用词锚"));
        }
        p.workspace.edits.links.insert(key(kind, id), to.into());
        return Ok(json!({"paired":id,"clip_id":to}));
    } else if action == "protect" {
        let event: Event = serde_json::from_value(args["event"].clone())
            .map_err(|_| bad("请提供必保事件、来源实例及时间范围"))?;
        let c = clip(p, &event.clip_id)?;
        if event.kind.trim().is_empty()
            || event.id.trim().is_empty()
            || event.reason.trim().is_empty()
            || event.start_ms < c.start_ms
            || event.end_ms > c.end_ms()
            || event.start_ms >= event.end_ms
            || p.workspace.edits.protected.iter().any(|e| e.id == event.id)
        {
            return Err(bad("必保事件重复或越界"));
        }
        if !story_order_valid(p) {
            return Err(bad("请先核实已变动的剧情顺序"));
        }
        p.workspace.edits.protected.push(event);
        p.workspace.edits.story_order = story_order(p);
        return Ok(json!({"protected":p.workspace.edits.protected}));
    } else if action == "split" {
        let id = required(args, "clip_id")?;
        let at = args["at_ms"].as_u64().ok_or_else(ws::conflict)?;
        super::draft::execute_ops(
            p,
            &[EditOp::SplitClip {
                clip_id: id.into(),
                at_ms: at,
            }],
        )?;
        let right = video(p)?
            .iter()
            .find(|v| v.start_ms == at)
            .ok_or_else(ws::conflict)?
            .clip_id
            .clone();
        return Ok(json!({"right_clip_id":right}));
    } else if action == "trim" {
        let id = required(args, "clip_id")?;
        let item = clip(p, id)?;
        let dur = args["duration_ms"].as_u64().ok_or_else(ws::conflict)?;
        let source = args["source_in_ms"].as_u64().unwrap_or(item.source_in_ms);
        let removed = (source.saturating_sub(item.source_in_ms) as f64 / item.speed).round() as u64;
        let left = item.start_ms.saturating_add(removed);
        let right = left.saturating_add(dur);
        if protects(p, item.start_ms, left)
            || right < item.end_ms() && protects(p, right, item.end_ms())
        {
            return Err(bad("修边将截断必保事件"));
        }
        let explicit = if args["independent"] == true || p.main_track_magnet != Some(true) {
            Some(args["start_ms"].as_u64().unwrap_or(left))
        } else {
            None
        };
        let before = super::words::cuts(p);
        super::trim::trim_main(p, id, explicit, Some(source), dur)?;
        if !super::words::cuts(p).is_subset(&before) {
            return Err(EditorError::speech_protected("修剪将截断已确认的原词"));
        }
        return Ok(json!({"clip_id":id,"independent":explicit.is_some()}));
    } else {
        let ids = selected(args)?;
        let mut group: Vec<_> = next
            .iter()
            .filter(|c| ids.contains(&c.clip_id))
            .cloned()
            .collect();
        if group.len() != ids.len() {
            return Err(ws::conflict());
        }
        if action == "reorder"
            && args["target_index"].as_u64().is_none()
            && args["at_ms"].as_u64().is_none()
        {
            return Err(bad("请指定重排落点"));
        }
        if group.iter().any(|c| c.locked) || p.primary_video_track().unwrap().locked {
            return Err(EditorError::locked_target("主轨或所选镜头已锁定"));
        }
        let start = group[0].start_ms;
        let last = group.last().unwrap().end_ms();
        let magnetic = p.main_track_magnet == Some(true);
        if action != "paste" {
            next.retain(|c| !ids.contains(&c.clip_id));
        }
        if action == "remove" {
            if super::words::spoken(p)
                .iter()
                .any(|w| w.trusted && ids.contains(&w.clip_instance_id))
            {
                return Err(EditorError::speech_protected(
                    "镜头包含已确认的原声，请先核对发声路径",
                ));
            }
            if group.iter().any(|c| protects(p, c.start_ms, c.end_ms())) {
                return Err(bad("不能删除必保事件"));
            }
        } else if matches!(action, "drag" | "move" | "reorder" | "paste") {
            if action == "paste" {
                for v in &mut group {
                    let id =
                        stable_uuid(&p.project_id, &format!("copy:{}:{}", p.revision, v.clip_id));
                    copies.insert(v.clip_id.clone(), id.clone());
                    v.clip_id = id;
                    v.locked = false;
                }
            }
            if action == "reorder" && !magnetic && args["at_ms"].is_null() {
                // 桌面列表只给目标序号。换序时保留每个位置原有的空隙，不把两镜放在同一起点。
                let mut previous = 0;
                let gaps = video(&old)?
                    .iter()
                    .map(|v| {
                        let gap = v.start_ms.saturating_sub(previous);
                        previous = v.end_ms();
                        gap
                    })
                    .collect::<Vec<_>>();
                let index = (args["target_index"].as_u64().ok_or_else(ws::conflict)? as usize)
                    .min(next.len());
                next.splice(index..index, group);
                let mut cursor = 0u64;
                for (v, gap) in next.iter_mut().zip(gaps) {
                    v.start_ms = cursor.checked_add(gap).ok_or_else(ws::conflict)?;
                    cursor = v
                        .start_ms
                        .checked_add(v.duration_ms)
                        .ok_or_else(ws::conflict)?;
                }
            } else if magnetic {
                let index = args["target_index"]
                    .as_u64()
                    .map(|v| v as usize)
                    .unwrap_or_else(|| {
                        let at = args["at_ms"].as_u64().unwrap_or(last);
                        next.partition_point(|c| c.start_ms < at)
                    })
                    .min(next.len());
                next.splice(index..index, group);
            } else {
                let at = args["at_ms"]
                    .as_u64()
                    .or_else(|| {
                        args["target_index"].as_u64().map(|i| {
                            next.get(i as usize)
                                .map_or(p.total_duration_ms(), |c| c.start_ms)
                        })
                    })
                    .unwrap_or_else(|| p.total_duration_ms());
                for mut v in group {
                    v.start_ms = at
                        .checked_add(v.start_ms - start)
                        .ok_or_else(ws::conflict)?;
                    next.push(v)
                }
                next.sort_by_key(|v| v.start_ms);
            }
        } else {
            return Err(bad("不支持的主轨操作"));
        }
    }
    if p.main_track_magnet == Some(true) {
        let mut cursor = 0u64;
        for c in &mut next {
            c.start_ms = cursor;
            cursor = cursor.checked_add(c.duration_ms).ok_or_else(ws::conflict)?;
        }
    } else {
        independent = true;
    }
    if json!(video(&old)?) != json!(next) {
        if !independent || action != "magnet" {
            link_layers(p, &old, &next, &copies)?;
        }
        put_track(p, next);
    }
    let mut warnings: Vec<_> = p
        .audio_clips
        .iter()
        .filter(|c| c.end_ms() > p.total_duration_ms())
        .map(|c| format!("{} 超出片尾，请核实收尾", c.clip_id))
        .collect();
    let mut cursor = 0;
    for row in video(p)? {
        if row.start_ms > cursor {
            warnings.push(format!(
                "主轨 {cursor}–{} ms 有空隙，请确认是否保留",
                row.start_ms
            ))
        }
        cursor = row.end_ms();
    }
    Ok(
        json!({"clip_id":copies.values().next().map(String::as_str).or_else(||args["clip_id"].as_str()),"copies":copies,"warnings":warnings}),
    )
}
pub fn apply_plan(p: &mut ProjectFile, args: &Value, mode: &str, immediate: bool) -> Result<Value> {
    let mut next = p.clone();
    push_project_snapshot(&mut next, "审查剪辑变更");
    let mut data = match mode {
        "timeline" => edit_track(&mut next, args)?,
        "reaction" => reaction(&mut next, args)?,
        "candidate" => replace(&mut next, args)?,
        "attach" => attach(&mut next, args)?,
        _ => return Err(ws::conflict()),
    };
    super::words::reanchor_linked_items(&mut next)?;
    if super::dialogue_finish::remap(p,&mut next)?{data["denoise_windows"]=json!(next.audio_mix.denoise_windows);}
    validate(p, &next)?;
    let digest = ws::digest(&(
        mode,
        &p.project_id,
        p.revision,
        p.write_seq.get(),
        (&next.tracks, &next.source_media, &next.time_jumps, &data),
        &next.subtitles,
        &next.overlays,
        &next.audio_clips,
        &next.markers,
        &next.score_plan,
        &next.workspace.edits,
        next.main_track_magnet,
    ))?;
    let changes = |before: Value, after: Value, field: &str| {
        let a = before.as_array().unwrap();
        let b = after.as_array().unwrap();
        let mut result = vec![];
        for v in a {
            let item = b.iter().find(|x| x[field] == v[field]);
            let status = match item {
                None => "removed",
                Some(row) if row == v => "kept",
                _ => "changed",
            };
            result.push(json!({"id":v[field],"status":status,"before":v["start_ms"],"after":item.map(|t|&t["start_ms"])}));
        }
        for v in b {
            if !a.iter().any(|x| x[field] == v[field]) {
                result.push(json!({"id":v[field],"status":"added","after":v["start_ms"]}))
            }
        }
        result
    };
    data["changes"] = json!({"video":changes(json!(video(p)?),json!(video(&next)?),"clip_id"),"audio":changes(json!(p.audio_clips),json!(next.audio_clips),"clip_id"),
    "subtitles":changes(json!(p.subtitles),json!(next.subtitles),"cue_id"),"overlays":changes(json!(p.overlays),json!(next.overlays),"overlay_id"),
    "score_changed":p.score_plan!=next.score_plan,"markers_changed":json!(p.markers)!=json!(next.markers)});
    data["planned_duration_ms"] = json!(next.total_duration_ms());
    data["plan"] = json!(digest);
    data["magnet"] = json!(next.main_track_magnet);
    if immediate || args["confirm"] == true {
        if !immediate && required(args, "plan")? != digest {
            return Err(ws::conflict());
        }
        mark(&mut next);
        next.revision += 1;
        next.touch();
        *p = next;
    }
    data["revision"] = json!(p.revision);
    data["total_duration_ms"] = json!(p.total_duration_ms());
    Ok(data)
}
fn reaction(p: &mut ProjectFile, args: &Value) -> Result<Value> {
    let id = required(args, "clip_id")?;
    let at = args["at_ms"].as_u64().ok_or_else(ws::conflict)?;
    let a2 = required(args, "audio_id")?;
    let voice = p
        .audio_clips
        .iter()
        .find(|a| {
            a.clip_id == a2
                && a.track_id == "a2"
                && !a.muted
                && a.volume > 0.
                && a.start_ms < at
                && at < a.end_ms()
        })
        .ok_or_else(|| bad("缺少跨越切点的独立对白，仅建议保留原镜"))?;
    let old = clip(p, id)?.clone();
    let m = p.find_media(&old.media_id).ok_or_else(ws::conflict)?;
    let (muted, gain, _) = effective_audio_track_export_state(p, "a2");
    if muted
        || gain <= 0.001
        || voice.volume <= 0.001
        || !voice.speed.is_finite()
        || !(0.25..=4.).contains(&voice.speed)
        || voice.source_duration_ms == 0
        || voice.effective_source_duration_ms()
            < (voice.duration_ms as f64 * voice.speed).round() as u64
    {
        return Err(bad("对白实际可听范围不足，保留原镜"));
    }
    if voice.locked
        || p.audio_tracks
            .iter()
            .any(|t| t.track_id == "a2" && t.locked)
    {
        return Err(EditorError::locked_target("独立对白静音或锁定"));
    }
    let voice_hash = super::delivery::fingerprint(Path::new(&voice.path))?;
    let voice_id = format!("a2_{}", super::words::root(&p.workspace.guidance, a2));
    if let Some(rev) = p.workspace.guidance.active.get(&voice_id) {
        if !p.workspace.guidance.transcripts.iter().any(|t| {
            t.revision == *rev
                && t.media_id == voice_id
                && super::words::voice_identity(voice).ok().as_ref() == Some(&t.source_version)
        }) {
            return Err(ws::conflict());
        }
    }
    if m.has_audio && !old.muted && old.volume > 0. {
        return Err(bad("混合原声尚未分离，无法可靠去重，请保留原镜"));
    }
    if at <= old.start_ms + 100
        || at.saturating_add(100) >= old.end_ms()
        || protects(p, at, old.end_ms())
    {
        return Err(bad("反应镜头范围不安全"));
    }
    let reaction = required(args, "media_id")?;
    let media = p.find_media(reaction).ok_or_else(ws::conflict)?;
    let source = args["source_in_ms"].as_u64().unwrap_or(0);
    if source.saturating_add(old.end_ms() - at) > media.duration_ms {
        return Err(bad("反应画面余量不足"));
    }
    let hash = super::media_index::identity(p, media)?;
    if p.cloud_binding.is_some() {
        return Err(bad("云端绑定工程须先核实独立反应素材的制作范围"));
    }
    super::draft::execute_ops(
        p,
        &[EditOp::SplitClip {
            clip_id: id.into(),
            at_ms: at,
        }],
    )?;
    let right = p
        .primary_video_track_mut()
        .unwrap()
        .clips
        .iter_mut()
        .find(|c| c.start_ms == at)
        .ok_or_else(ws::conflict)?;
    right.media_id = reaction.into();
    right.source_in_ms = source;
    right.speed = 1.;
    right.muted = true;
    right.cloud_ref = None;
    right.visual_effect = None;
    right.flashback_spans = None;
    p.workspace
        .edits
        .links
        .insert(key("audio", a2), "independent".into());
    Ok(
        json!({"reaction_start":at,"audio":a2,"voice_sha256":voice_hash,"sha256":hash,"continued":true}),
    )
}

pub fn candidates(p: &ProjectFile, args: &Value) -> Result<Value> {
    let id = required(args, "clip_id")?;
    let cur = clip(p, id)?;
    let origin = cur
        .cloud_ref
        .as_ref()
        .ok_or_else(|| bad("当前镜头没有已接纳的分镜来源"))?;
    let board = p
        .workspace
        .episodes
        .get(&origin.episode_id.to_string())
        .ok_or_else(ws::conflict)?;
    let shot = board["items"]
        .as_array()
        .and_then(|v| v.iter().find(|v| v["draft"] == origin.draft_id))
        .ok_or_else(ws::conflict)?;
    let binding = p.cloud_binding.as_ref().ok_or_else(ws::conflict)?;
    if board["delivery_fingerprint"]
        .as_str()
        .is_none_or(str::is_empty)
    {
        return Err(ws::conflict());
    }
    if let Some(owner) = board["account"].as_i64() {
        let session = super::cloud::current_desktop_session_summary().ok_or_else(ws::conflict)?;
        if session.user_id != owner
            || !super::cloud::is_same_origin(&binding.base_url, &session.base_url)
        {
            return Err(ws::conflict());
        }
    }
    if !matches!(binding.clip_scope.as_str(), "selected" | "prefer_selected")
        || board["items"].as_array().is_none_or(|items| {
            items
                .iter()
                .filter(|r| r["draft"] == origin.draft_id)
                .count()
                != 1
        })
        || board["episode_id"]
            .as_i64()
            .is_some_and(|id| id != origin.episode_id)
        || binding
            .episode_ids
            .iter()
            .position(|v| *v == origin.episode_id)
            .and_then(|i| binding.episode_numbers.get(i))
            != Some(&origin.episode_number)
        || (binding.episode_ids.len() == 1
            && binding.delivery_fingerprint.as_deref() != board["delivery_fingerprint"].as_str())
        || args["episode_id"]
            .as_i64()
            .is_some_and(|id| id != origin.episode_id)
        || args["source_draft_id"]
            .as_str()
            .is_some_and(|id| id != origin.draft_id)
    {
        return Err(ws::conflict());
    }
    let only_selected = binding.clip_scope == "selected";
    let mut seen = BTreeSet::new();
    let current_media = p.find_media(&cur.media_id).ok_or_else(ws::conflict)?;
    let digest = super::media_index::identity(p, current_media)?;
    if !cur.media_id.starts_with("speed_")
        && shot["take"] == origin.take_id
        && shot["sha256"]
            .as_str()
            .is_some_and(|expected| !digest.eq_ignore_ascii_case(expected))
    {
        return Err(ws::conflict());
    }
    let blocked = shot["proof"]["reasons"].as_array().is_some_and(|reasons| {
        reasons.iter().any(|r| {
            matches!(
                r.as_str(),
                Some(
                    "billing_pending"
                        | "selected_media_unavailable"
                        | "forbidden"
                        | "permission_denied"
                        | "invalid_duration"
                )
            )
        })
    });
    let locked = cur.locked || p.primary_video_track().unwrap().locked;
    let mut rows = vec![];
    for v in shot["candidates"].as_array().into_iter().flatten() {
        let take = required(v, "take")?;
        if !seen.insert(take) {
            return Err(bad("同一候选存在重复来源，请刷新分镜板"));
        }
        let selected = shot["selected"] == true && shot["take"] == take;
        if selected
            && shot["sha256"].is_string()
            && v["sha256"].is_string()
            && v["sha256"] != shot["sha256"]
        {
            return Err(ws::conflict());
        }
        let allowed = !blocked
            && v["readable"] == true
            && (!only_selected || selected && shot["proof"]["eligible"] == true);
        let asset = p
            .source_media
            .iter()
            .find(|m| allowed && v["sha256"] == m.sha256_prefix && m.sha256_prefix.len() == 64);
        let evidence = &args["evidence"][take];
        let mut reasons = vec![];
        let mut score = 0u64;
        let mut coverage = 0;
        for field in ["story", "picture", "speech", "continuity"] {
            if let Some(points) = evidence[field].as_u64().filter(|n| *n <= 100) {
                score += points;
                coverage += 1;
                reasons.push(format!("{field} {points}/100"));
            } else {
                reasons.push(format!("{field} 未核"))
            }
        }
        let state = if !allowed {
            "out_of_scope"
        } else if v["sha256"]
            .as_str()
            .is_none_or(|v| v.len() != 64 || !v.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            "missing_proof"
        } else if asset.is_none_or(|m| super::media_index::identity(p, m).is_err()) {
            "offline"
        } else if evidence["required_event_missing"] == true
            || asset.unwrap().duration_ms < cur.source_in_ms.saturating_add(cur.source_used_ms())
        {
            "excluded"
        } else if coverage < 4 || evidence["required_event_missing"] != false {
            "incomplete"
        } else {
            "eligible"
        };
        let local = asset.filter(|_| matches!(state, "eligible" | "incomplete" | "excluded"));
        reasons.push(
            match state {
                "out_of_scope" => "当前选片范围或权限不允许读取",
                "offline" => "未找到已核对的本地素材",
                "missing_proof" => "缺少完整内容摘要",
                "excluded" if evidence["required_event_missing"] == true => "缺少必保事件",
                "excluded" => "可用时长不足",
                "incomplete" => "证据尚未核实",
                _ => "已核对素材与四项证据",
            }
            .to_owned(),
        );
        rows.push(json!({"take":take,"current":take==origin.take_id,"selected":selected,"score":score,"coverage":coverage,"status":state,
        "reasons":reasons,"media_id":local.map(|m|&m.media_id),"sha256":allowed.then_some(&v["sha256"]),"cloud_media_id":allowed.then_some(&v["media_id"]),"draft_version_id":allowed.then_some(&v["draft_version_id"])}));
    }
    rows.sort_by_key(|r| {
        (
            r["status"] != "eligible",
            std::cmp::Reverse(r["score"].as_u64()),
            r["current"] != true,
            r["take"].as_str().unwrap_or("").to_string(),
        )
    });
    let preferred=super::series::shot_rule(p,id,"best_take");
    let choice = rows.iter().find(|v|v["status"]=="eligible"&&preferred.is_some_and(|name|v["take"]==name))
        .or_else(||rows.iter().find(|v| v["status"] == "eligible"));
    let recommendation = if locked || shot["selected"] == true {
        rows.iter()
            .find(|r| r["current"] == true && r["status"] == "eligible")
            .map(|_| origin.take_id.clone())
    } else {
        choice.and_then(|c| c["take"].as_str().map(str::to_string))
    };
    Ok(
        json!({"clip_id":id,"episode_id":origin.episode_id,"source_draft_id":origin.draft_id,"fingerprint":board["delivery_fingerprint"],
    "locked":locked,"candidates":rows,"recommended":recommendation,"rule":"equal-4-v1","calibrated":false,
    "reshoot":if choice.is_none(){Some("没有已核实的候选，请补充证据或安排补拍")}else{None::<&str>},"generation_requested":false}),
    )
}
fn attach(p: &mut ProjectFile, args: &Value) -> Result<Value> {
    let report = candidates(p, args)?;
    let take = required(args, "take")?;
    if report["fingerprint"] != args["fingerprint"] {
        return Err(ws::conflict());
    }
    let row = report["candidates"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|v| v["take"] == take && v["status"] == "offline")
        .ok_or_else(ws::conflict)?;
    let sha = required(row, "sha256")?;
    let file = Path::new(required(args, "path")?);
    if sha.len() != 64
        || !file.is_file()
        || file.is_symlink()
        || !matches!(
            file.extension()
                .and_then(|s| s.to_str())
                .map(str::to_ascii_lowercase)
                .as_deref(),
            Some("mp4" | "mov" | "mkv" | "webm" | "m4v")
        )
        || super::delivery::fingerprint(file)? != sha
    {
        return Err(bad("本地文件与分镜候选的内容摘要不一致"));
    }
    let media = super::ffmpeg::probe_media(&super::ffmpeg::resolve_ffmpeg_tools()?, file)?;
    if media.sha256_prefix != sha || p.source_media.iter().any(|v| v.media_id == media.media_id) {
        return Err(ws::conflict());
    }
    let snap = ws::SourceState::capture(p);
    p.undo_stack
        .last_mut()
        .ok_or_else(ws::conflict)?
        .source_state = Some(snap);
    let data = json!({"take":take,"media_id":media.media_id,"duration_ms":media.duration_ms,"sha256":sha,"cloud_written":false});
    p.source_media.push(media);
    Ok(data)
}
fn replace(p: &mut ProjectFile, args: &Value) -> Result<Value> {
    let report = candidates(p, args)?;
    let id = required(args, "clip_id")?;
    let take = required(args, "take")?;
    let reason = required(args, "reason")?;
    if report["locked"] == true {
        return Err(EditorError::locked_target("镜头已锁定"));
    }
    if report["fingerprint"].as_str().is_none_or(str::is_empty)
        || args["fingerprint"] != report["fingerprint"]
    {
        return Err(ws::conflict());
    }
    let current = clip(p, id)?;
    if current.reverse||p.workspace.edits.picture.contains_key(&current.media_id)||p.workspace.guidance.derived.contains_key(&current.media_id){
        return Err(bad("定格、倒放或曲线片须先恢复到原镜再换片，不能将派生入出点套到新素材"))
    }
    if p.workspace.edits.protected.iter().any(|v| v.clip_id == id) {
        return Err(bad("原镜存在人工必保事件，不能沿用旧片的事件标注换片"));
    }
    if current
        .source_in_ms
        .checked_add(current.source_used_ms())
        .is_none()
    {
        return Err(ws::conflict());
    }
    let hit = report["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["take"] == take && v["status"] == "eligible" && v["current"] != true)
        .ok_or_else(|| bad("候选未获准、证据不足或素材不可用"))?;
    let track = p.primary_video_track_mut().unwrap();
    let index = track.clips.iter().position(|c| c.clip_id == id).unwrap();
    let neighbors = track.clips[index.saturating_sub(1)..(index + 2).min(track.clips.len())]
        .iter()
        .map(|c| c.clip_id.clone())
        .collect::<Vec<_>>();
    let c = &mut track.clips[index];
    let old = c.media_id.clone();
    if old.starts_with("speed_") {
        return Err(bad("请先核实曲线变速素材与原片映射，再替换该镜"));
    }
    let reference = c.cloud_ref.as_mut().unwrap();
    let previous = reference.take_id.clone();
    reference.take_id = take.into();
    reference.sha256 = hit["sha256"].as_str().map(str::to_owned);
    reference.media_id = hit["cloud_media_id"].as_i64();
    c.media_id = required(hit, "media_id")?.into();
    let range = [c.start_ms, c.end_ms()];
    let change = json!({"assessment":args["evidence"][take],"sha256":hit["sha256"],"from":previous,"to":take,"original_media":old,"actual_media":c.media_id,"reason":reason,
    "source_draft_id":report["source_draft_id"],"episode_id":report["episode_id"],"draft_version_id":hit["draft_version_id"],"fingerprint":report["fingerprint"],"range":range,"review_clips":neighbors,"cloud_written":false});
    p.workspace
        .edits
        .replacements
        .insert(id.into(), change.clone());
    p.workspace
        .edits
        .pending
        .push(format!("换片 {id} 后需复核邻接转场、对白、介绍卡与配乐"));
    p.last_analysis = None;
    p.last_rhythm = None;
    p.last_contact_sheets.clear();
    p.findings.clear();
    p.last_render = None;
    p.last_jianying_export = None;
    p.last_stems_export = None;
    p.last_clips_zip_export = None;
    // 候选换片没有重做配乐。保留原决策的来源键，以便质检明确列出复核要求。
    Ok(change)
}
fn unchanged(c: &TrackClip, s: u64, e: u64) -> SmartDecision {
    SmartDecision {
        clip_id: c.clip_id.clone(),
        start_ms: s,
        end_ms: e,
        duration_ms: e - s,
        preset: "off".into(),
        reason: "人工选择保留原镜".into(),
        ..Default::default()
    }
}
/// 重建完整的主轨输入分区。拒绝的镜头必须显式还原成原速保留段。
pub(super) fn subset(
    p: &ProjectFile,
    plan: &SmartPlan,
    ids: &BTreeSet<String>,
) -> Result<SmartPlan> {
    if ids.is_empty() {
        return Err(bad("请至少选择一镜"));
    }
    let mut result = plan.clone();
    result.decisions.clear();
    result.removals.clear();
    let mut accepted = 0;
    let mut covered = BTreeSet::new();
    for c in video(p)? {
        let mine: Vec<_> = plan
            .evidence
            .iter()
            .filter(|v| v["clip_id"] == c.clip_id)
            .collect();
        let ranges: Vec<_> = if mine.is_empty() {
            vec![(c.clip_id.clone(), c.start_ms, c.end_ms())]
        } else {
            mine.iter()
                .map(|row| {
                    Ok((
                        required(row, "instance_id")?.to_string(),
                        row["range"][0].as_u64().ok_or_else(ws::conflict)?,
                        row["range"][1].as_u64().ok_or_else(ws::conflict)?,
                    ))
                })
                .collect::<Result<_>>()?
        };
        let mut cursor = c.start_ms;
        for (id, a, b) in ranges {
            if a != cursor || a >= b || b > c.end_ms() {
                return Err(ws::conflict());
            }
            cursor = b;
            if !ids.contains(&id) {
                result.decisions.push(unchanged(c, a, b));
                continue;
            }
            if !covered.insert(id.clone())
                || mine
                    .iter()
                    .any(|r| r["instance_id"] == id && r["verified"] != true)
            {
                return Err(bad("所选镜头缺少可信证据或实例重复，请保留原镜"));
            }
            accepted += 1;
            for d in plan
                .decisions
                .iter()
                .filter(|d| d.clip_id == c.clip_id && d.start_ms < b && a < d.end_ms)
            {
                if d.start_ms < a || d.end_ms > b {
                    return Err(bad("变速段横跨选择边界，请一并核对"));
                }
                result.decisions.push(d.clone());
            }
            for r in &plan.removals {
                let (start, end) = (a.max(r.start_ms), b.min(r.end_ms));
                if start < end {
                    let mut sub = r.clone();
                    sub.start_ms = start;
                    sub.end_ms = end;
                    result.removals.push(sub);
                }
            }
        }
        if cursor != c.end_ms() {
            return Err(ws::conflict());
        }
    }
    if accepted == 0 || covered != *ids {
        return Err(ws::conflict());
    }
    let cut: u64 = result.removals.iter().map(|v| v.end_ms - v.start_ms).sum();
    let delta: i128 = result
        .decisions
        .iter()
        .map(|v| v.duration_ms as i128 - (v.end_ms - v.start_ms) as i128)
        .sum();
    result.duration_ms = offset(plan.before_ms, delta - cut as i128)?;
    // 时间轴变更后原有全片包装预览不能直接套用。
    // 不将整片字幕写入局部草案，但仍须先按原字幕核实所选删除范围。
    super::speed_apply::validate_removals(p, &result)?;
    result.pending_intro_reviews.clear();
    result.intro_cards.clear();
    result.scene_cards.clear();
    result.auto_subtitles.clear();
    result
        .warnings
        .push("仅采纳选中镜头的剪辑，整片包装和自动字幕请重新预览".into());
    Ok(result)
}
fn select(p: &mut ProjectFile, args: &Value) -> Result<Value> {
    let id = required(args, "draft_id")?;
    let d = p
        .pending_drafts
        .iter()
        .find(|v| {
            v.draft_id == id && v.status == DraftStatus::Pending && v.base_revision == p.revision
        })
        .ok_or_else(ws::conflict)?;
    let [EditOp::SmartPolish { plan }] = d.ops.as_slice() else {
        return Err(bad("仅支持独立精剪草案"));
    };
    let ids: BTreeSet<String> =
        serde_json::from_value(args["ids"].clone()).map_err(|_| bad("请选择要采纳的镜头"))?;
    if p.workspace
        .draft_inputs
        .get(id)
        .is_some_and(|stored| ws::digest(&d.ops).ok().as_ref() != Some(stored))
    {
        return Err(ws::conflict());
    }
    let partial = subset(p, plan, &ids)?;
    let ops = vec![EditOp::SmartPolish {
        plan: partial.clone(),
    }];
    let digest = ws::digest(&(&p.project_id, id, p.write_seq.get(), &d.ops, &ids, &ops))?;
    super::smart_polish::verify_plan_inputs(p, plan)?;
    let mut trial = p.clone();
    super::speed_apply::apply(&mut trial, &partial)?;
    validate(p, &trial)?;
    if args["confirm"] != true {
        return Ok(
            json!({"plan":digest,"preview":partial,"duration_ms":trial.total_duration_ms()}),
        );
    }
    if args["plan"] != digest {
        return Err(ws::conflict());
    }
    super::draft::discard_draft(p, id)?;
    let next =
        super::draft::propose_draft(p, p.revision, "smart_polish", "human", "按镜采纳精剪", ops)?;
    let applied = super::draft::apply_draft(p, &next.draft_id, Some(p.revision))?;
    p.workspace.edits.decisions.insert(
        id.into(),
        json!({"selected":ids,"edit_draft_id":applied.draft_id}),
    );
    Ok(json!({"draft":applied,"revision":p.revision,"selected":ids}))
}
pub fn handle(p: &mut ProjectFile, method: &str, args: &Value, _path: &Path) -> Result<Value> {
    if matches!(
        method,
        "candidate.rank" | "candidate.replace" | "candidate.attach"
    ) {
        let origin = clip(p, required(args, "clip_id")?)?
            .cloud_ref
            .as_ref()
            .ok_or_else(ws::conflict)?;
        if p.workspace
            .episodes
            .get(&origin.episode_id.to_string())
            .and_then(|v| v["account"].as_i64())
            .is_none()
        {
            return Err(bad("缺少当前账号的候选来源证明，请重新核对分镜板"));
        }
    }
    match method {
        "dialogue.compare" => compare_lines(p, args),
        "candidate.rank" => candidates(p, args),
        "candidate.attach" => apply_plan(p, args, "attach", false),
        "candidate.replace" => apply_plan(p, args, "candidate", false),
        "timeline.plan" => apply_plan(p, args, "timeline", false),
        "dialogue.reaction" => apply_plan(p, args, "reaction", false),
        "polish.select" => select(p, args),
        _ => Err(bad("未知剪辑操作")),
    }
}

/// 只比较已投影的实听原词。脚本文字和缺句不能变成可操作的对白时间。
pub(super) fn compare_lines(p: &ProjectFile, args: &Value) -> Result<Value> {
    let lines = args["lines"]
        .as_array()
        .filter(|v| !v.is_empty() && v.len() <= 512)
        .ok_or_else(|| bad("请指定分句、剧本和待核区间"))?;
    let spoken = super::words::spoken(p);
    let mut results = vec![];
    let mut ids = BTreeSet::new();
    let mut previous = 0;
    let tokenize = |v: &str| {
        v.chars()
            .filter(|c| c.is_alphanumeric())
            .map(|c| c.to_string())
            .collect::<Vec<_>>()
    };
    for line in lines {
        let id = required(line, "id")?;
        let (a, b) = (
            line["start_ms"].as_u64().ok_or_else(ws::conflict)?,
            line["end_ms"].as_u64().ok_or_else(ws::conflict)?,
        );
        if a >= b || b > p.total_duration_ms() || !ids.insert(id) {
            return Err(ws::conflict());
        }
        let script = required(line, "text")?;
        let words = spoken
            .iter()
            .filter(|w| {
                w.start_ms < b
                    && a < w.end_ms
                    && matches!(w.timing_source.as_str(), "manual" | "model_native")
            })
            .collect::<Vec<_>>();
        let heard = words.iter().map(|w| w.text.as_str()).collect::<String>();
        let reference = tokenize(script);
        let actual = tokenize(&heard);
        if reference.is_empty() || reference.len() > 512 || actual.len() > 1024 {
            return Err(bad("请将台词拆成较短的句子"));
        }
        let deltas = super::speech_timing::differences(&actual, &reference);
        let repeated = words
            .windows(2)
            .filter(|w| w[0].text == w[1].text)
            .map(|w| [w[0].start_ms, w[1].end_ms])
            .collect::<Vec<_>>();
        let events = p
            .workspace
            .edits
            .protected
            .iter()
            .filter(|v| v.start_ms < b && a < v.end_ms)
            .collect::<Vec<_>>();
        let status = if words.is_empty() || words.iter().any(|w| !w.trusted) {
            "unverified"
        } else if !deltas.is_empty() || a < previous || !repeated.is_empty() {
            "review"
        } else {
            "matched"
        };
        results.push(json!({"line":id,"range":[a,b],"script":script,"heard":heard,"words":words,"status":status,"differences":deltas,"out_of_order":a<previous,
        "repeat_ranges":repeated,"mandatory":events,"recommendation":"保留原声，逐句试听后判断口误、语气或有意重复"}));
        previous = a;
    }
    Ok(json!({"lines":results,"auto_delete":false}))
}
