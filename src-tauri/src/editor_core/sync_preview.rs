//! 云端按集生成差异，在接纳前不改工程、历史或选片证明。
use super::{cloud::*, model::*, workspace as ws};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};
type Result<T> = std::result::Result<T, EditorError>;
pub type Boards = BTreeMap<String, Value>;

pub fn board(raw: &TakeBoardResponse, resolved: &ResolvedEpisodeBoard) -> Value {
    let mut items = vec![];
    for entry in &resolved.entries {
        let (draft, mut row) = match entry {
            ResolvedBoardEntry::Clip(c) => (
                &c.draft_id,
                json!({"draft":c.draft_id,"take":c.take_id,"media_id":c.media_id,
                "start":c.selection_start_ms,"end":c.selection_end_ms,"sha256":c.sha256,"scene":c.scene_position,"position":c.position,"selected":c.from_selection}),
            ),
            ResolvedBoardEntry::Skipped(c) => (
                &c.draft_id,
                json!({"draft":c.draft_id,"missing":c.reason,"scene":c.scene_position,"position":c.position}),
            ),
        };
        if let Some(i) = raw
            .items
            .iter()
            .find(|i| &i.draft_id == draft && i.status == "active")
        {
            row["candidates"]=json!(i.candidates.iter().map(|c|json!({
                "take":c.effective_take_id(),"media_id":c.media_id,"draft_version_id":c.draft_version_id,
                "sha256":c.sha256.as_deref().or_else(||(row["take"]==c.effective_take_id()&&row["selected"]==true).then(||row["sha256"].as_str()).flatten()).map(|s|s.trim().to_ascii_lowercase()),"duration_ms":c.duration_ms,
                "readable":c.usable_video_url().is_some()&&!i.reasons.iter().any(|v|matches!(v.as_str(),"billing_pending"|"forbidden"|"permission_denied"))
            })).collect::<Vec<_>>());
            row["proof"] = json!({"eligible":i.eligible,"reasons":i.reasons,"selection_revision":i.selection_revision,
                "current_draft_version_id":i.current_draft_version_id,"take_origin_draft_version_id":i.take_origin_draft_version_id,
                "approved_current_draft_version_id":i.approved_current_draft_version_id,"approval_event_id":i.approval_event_id,"approval_kind":i.approval_kind});
        }
        items.push(row);
    }
    items.sort_by_key(|v| (v["scene"].as_i64(), v["position"].as_i64()));
    let missing: Vec<_> = raw
        .missing
        .iter()
        .map(|v| json!({"draft":v["draft_id"],"reasons":v["reasons"]}))
        .collect();
    json!({"episode_id":raw.episode_id,"production_fingerprint":raw.production_fingerprint,"delivery_fingerprint":raw.delivery_fingerprint,"edition_id":raw.edition_id,"items":items,"missing":missing})
}
fn belongs(c: &TrackClip, id: i64) -> bool {
    c.cloud_ref.as_ref().is_some_and(|r| r.episode_id == id)
}
fn clip_at(p: &ProjectFile, t: u64) -> Option<&TrackClip> {
    p.primary_video_track()?
        .clips
        .iter()
        .find(|c| c.start_ms <= t && t < c.end_ms())
}
fn cues(p: &ProjectFile, id: i64) -> Result<Value> {
    let mut map = json!({});
    for c in &p.subtitles {
        if clip_at(p, c.start_ms).is_some_and(|v| belongs(v, id)) {
            map[&c.cue_id] = json!(ws::digest(c)?)
        }
    }
    Ok(map)
}
pub fn init(p: &mut ProjectFile, mut boards: Boards) -> Result<()> {
    for (k, b) in &mut boards {
        let ep = k.parse().map_err(|_| ws::conflict())?;
        b["cues"] = cues(p, ep)?;
        b["instances"] = instances(p, ep);
    }
    p.workspace.episodes = boards;
    Ok(())
}
fn instances(p: &ProjectFile, ep: i64) -> Value {
    let mut out = json!({});
    for c in p
        .primary_video_track()
        .into_iter()
        .flat_map(|v| &v.clips)
        .filter(|c| belongs(c, ep))
    {
        out[&c.clip_id] = json!([
            c.media_id,
            c.source_in_ms,
            c.duration_ms,
            c.speed,
            c.start_ms
        ]);
    }
    out
}
fn entry<'a>(board: &'a Value, draft: &str) -> Option<&'a Value> {
    board["items"]
        .as_array()?
        .iter()
        .find(|c| c["draft"] == draft)
}
fn base_split(prev: &Value, c: &TrackClip, group: &[TrackClip]) -> bool {
    let Some(r) = &c.cloud_ref else { return false };
    prev["instances"][&c.clip_id].is_null()
        && entry(prev, &r.draft_id).is_some()
        && group.iter().any(|other| {
            other
                .cloud_ref
                .as_ref()
                .is_some_and(|cr| cr.draft_id == r.draft_id)
                && (other.source_in_ms != c.source_in_ms || other.duration_ms != c.duration_ms)
        })
}
pub fn merge(p: &mut ProjectFile, boards: &mut Boards, downloads: &[TrackClip]) -> Result<usize> {
    let before=p.clone();
    let mut added = 0;
    for (key, b) in boards.iter_mut() {
        let ep: i64 = key.parse().map_err(|_| ws::conflict())?;
        let prev = p.workspace.episodes.get(key).cloned().unwrap_or_default();
        let mut warnings = vec![];
        let mut deleted: BTreeSet<String> = prev["deleted"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect();
        if !prev["edition_id"].is_null() && b["edition_id"] != prev["edition_id"] {
            return Err(EditorError::new(
                "CLOUD_SOURCE_DRIFTED",
                409,
                "分集版本已切换，请单独核对后拉取新工程",
            ));
        }
        let items = b["items"].as_array().ok_or_else(ws::conflict)?;
        let track = p.primary_video_track().ok_or_else(ws::conflict)?;
        let mut unique = std::collections::BTreeSet::new();
        if items.iter().any(|r| !unique.insert(r["draft"].as_str())) {
            return Err(ws::conflict());
        }
        let old = &track.clips;
        let start = old.iter().position(|c| belongs(c, ep)).unwrap_or(old.len());
        let end = old
            .iter()
            .rposition(|c| belongs(c, ep))
            .map_or(start, |i| i + 1);
        let original_group = old[start..end].to_vec();
        let group = original_group.as_slice();
        let present: BTreeSet<_> = group
            .iter()
            .filter(|c| belongs(c, ep))
            .filter_map(|c| c.cloud_ref.as_ref().map(|r| &r.draft_id))
            .collect();
        for row in prev["items"].as_array().into_iter().flatten() {
            if let Some(draft) = row["draft"].as_str() {
                if row["take"].is_string()
                    && !present.contains(&draft.to_owned())
                    && !prev["deferred"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .any(|v| v == draft)
                {
                    deleted.insert(draft.to_owned());
                }
            }
        }
        deleted.retain(|id| !present.contains(id));
        let mut clips = group.to_vec();
        let mut new = vec![];
        for row in items {
            let draft = row["draft"].as_str().ok_or_else(ws::conflict)?;
            let Some(take) = row["take"].as_str() else {
                warnings.push(format!("{draft} 缺少可用选片，保留原片"));
                continue;
            };
            if row["proof"]["eligible"] != true || row["selected"] != true {
                warnings.push(format!("{draft} 选片资格待核实"))
            }
            let prior = entry(&prev, draft);
            let matches =
                |c: &TrackClip| belongs(c, ep) && c.cloud_ref.as_ref().unwrap().draft_id == draft;
            let downloaded = downloads
                .iter()
                .find(|c| matches(c) && c.cloud_ref.as_ref().unwrap().take_id == take);
            if !group.iter().any(matches) {
                if deleted.contains(draft) {
                    warnings.push(format!("{draft} 已在本地删除，保留删除"));
                    continue;
                }
                if let Some(c) = downloaded {
                    new.push(c.clone())
                } else {
                    warnings.push(format!("{draft} 新镜不可用"))
                }
                continue;
            }
            for c in clips.iter_mut().filter(|c| matches(c)) {
                let r = c.cloud_ref.as_ref().unwrap();
                let replace = r.take_id != take
                    || downloaded.is_some()
                    || row["sha256"]
                        .as_str()
                        .is_some_and(|v| r.sha256.as_deref() != Some(v))
                    || row["media_id"]
                        .as_i64()
                        .is_some_and(|v| r.media_id != Some(v));
                let changed = replace
                    || prior.is_some_and(|v| v["start"] != row["start"] || v["end"] != row["end"])
                    || (prior.is_none() && row["start"].is_number());
                if !changed {
                    continue;
                }
                if base_split(&prev, c, group) {
                    warnings.push(format!("{} 保留本地分割", c.clip_id));
                    continue;
                }
                let base = &prev["instances"][&c.clip_id];
                let edited = base.is_array()
                    && (base[0] != c.media_id
                        || base[1] != c.source_in_ms
                        || base[2] != c.duration_ms
                        || base[3] != c.speed);
                if c.locked || c.reverse || p.workspace.edits.picture.contains_key(&c.media_id)
                    || p.workspace.guidance.derived.contains_key(&c.media_id)
                    || p.workspace.edits.protected.iter().any(|v|v.clip_id==c.clip_id)
                    || track.locked
                    || edited
                    || c.speed != 1.0
                    || c.flashback_spans.is_some()
                    || prior.is_some_and(|v| v["take"].is_string() && v["take"] != r.take_id)
                {
                    warnings.push(format!("{} 锁定或已本地修改，保留", c.clip_id));
                    continue;
                }
                if replace {
                    let Some(d) = downloaded else {
                        warnings.push(format!("{draft} 换片缺失，保留原片"));
                        continue;
                    };
                    if base.is_null()
                        && prior.is_some()
                        && (c.source_in_ms != prior.unwrap()["start"].as_u64().unwrap_or(0)
                            || group.iter().filter(|c| matches(c)).any(|v| {
                                v.duration_ms != c.duration_ms || v.source_in_ms != c.source_in_ms
                            }))
                    {
                        warnings.push(format!("{} 本地分割，待确认", c.clip_id));
                        continue;
                    }
                    c.media_id = d.media_id.clone();
                    c.cloud_ref = d.cloud_ref.clone();
                }
                let m = p
                    .source_media
                    .iter()
                    .find(|m| m.media_id == c.media_id)
                    .ok_or_else(ws::conflict)?;
                (c.source_in_ms, c.duration_ms) = resolve_clip_trim_window(
                    m.duration_ms,
                    row["start"].as_u64(),
                    row["end"].as_u64(),
                );
            }
        }
        for c in group {
            if let Some(r) = &c.cloud_ref {
                if entry(b, &r.draft_id).is_none() {
                    warnings.push(format!("{} 云端已撤回，保留本地", r.draft_id))
                }
            }
        }
        let n = new.len();
        clips.extend(new);
        let rank = |c: &TrackClip| {
            c.cloud_ref
                .as_ref()
                .and_then(|r| items.iter().position(|v| v["draft"] == r.draft_id))
                .unwrap_or(usize::MAX)
        };
        // 重复引用和分割不能当作一次人工改序，只比较每个分镜首次出现的顺序。
        let mut seen = std::collections::BTreeSet::new();
        let order: Vec<_> = group
            .iter()
            .filter_map(|c| c.cloud_ref.as_ref())
            .filter(|r| seen.insert(&r.draft_id))
            .filter_map(|r| {
                prev["items"]
                    .as_array()?
                    .iter()
                    .position(|v| v["draft"] == r.draft_id)
            })
            .collect();
        let local_order = order.windows(2).any(|pair| pair[0] > pair[1]);
        let unsafe_layout = track.locked
            || group.iter().any(|c| !belongs(c, ep))
            || (group.is_empty()
                && p.cloud_binding
                    .as_ref()
                    .is_some_and(|v| v.episode_ids.len() > 1));
        if local_order || group.iter().any(|c| rank(c) == usize::MAX) {
            warnings.push("保留本地顺序，新增镜头待确认".into());
            clips.truncate(group.len());
        } else {
            // 不改序时保留 A、B、A 的引用关系。真正新增的镜头按所属场次插入。
            let mut seen = BTreeSet::new();
            let ranks: Vec<_> = group.iter().map(rank).filter(|r| seen.insert(*r)).collect();
            if ranks.windows(2).any(|pair| pair[0] > pair[1]) {
                clips.sort_by_key(rank);
            } else {
                let mut pending = clips.split_off(group.len());
                pending.sort_by_key(rank);
                for clip in pending {
                    let i = clips
                        .iter()
                        .position(|c| rank(c) > rank(&clip))
                        .unwrap_or(clips.len());
                    clips.insert(i, clip);
                }
            }
        }
        let mut t = group
            .first()
            .map_or_else(|| p.total_duration_ms(), |c| c.start_ms);
        for (i, c) in clips.iter_mut().enumerate() {
            if i > 0 && i < group.len() {
                t = t.saturating_add(group[i].start_ms.saturating_sub(group[i - 1].end_ms()))
            }
            c.start_ms = t;
            t = c.end_ms();
            if let Some(r) = c.cloud_ref.as_mut() {
                if let Some(v) = entry(b, &r.draft_id).filter(|v| {
                    entry(&prev, &r.draft_id).is_none_or(|old| {
                        old["scene"] != v["scene"] || old["position"] != v["position"]
                    })
                }) {
                    r.scene_position = v["scene"].as_i64().unwrap_or(r.scene_position);
                    r.position = v["position"].as_i64().unwrap_or(r.position);
                }
            }
        }
        if unsafe_layout
            || old.get(end).is_some_and(|c| t > c.start_ms)
            || group
                .iter()
                .enumerate()
                .any(|(i, c)| c.locked && json!(c) != json!(clips[i]))
        {
            warnings.push("会移动锁定片段、本地插入或影响其他集，保留原时间线".into());
        } else {
            added += n.min(clips.len() - group.len());
            p.primary_video_track_mut()
                .unwrap()
                .clips
                .splice(start..end, clips);
        }
        let deferred: Vec<_> = items
            .iter()
            .filter_map(|row| {
                row["draft"].as_str().filter(|draft| {
                    row["take"].is_string()
                        && !deleted.contains(*draft)
                        && !p
                            .primary_video_track()
                            .into_iter()
                            .flat_map(|t| &t.clips)
                            .any(|c| {
                                belongs(c, ep) && c.cloud_ref.as_ref().unwrap().draft_id == *draft
                            })
                })
            })
            .map(str::to_owned)
            .collect();
        b["deferred"] = json!(deferred);
        b["deleted"] = json!(deleted);
        b["conflicts"] = json!(warnings);
        b["actual"]=json!(p.primary_video_track().into_iter().flat_map(|t|&t.clips).filter(|c|belongs(c,ep))
            .map(|c|json!({"clip_id":c.clip_id,"media_id":c.media_id,"draft":c.cloud_ref.as_ref().unwrap().draft_id,
                "take":c.cloud_ref.as_ref().unwrap().take_id,"source_in_ms":c.source_in_ms,"duration_ms":c.duration_ms})).collect::<Vec<_>>());
        b["cues"] = prev["cues"].clone();
        let mut baseline = instances(p, ep);
        // 未采纳的本地修剪不能在下一次刷新时冒充云端原始值。
        if let Some(entries) = baseline.as_object_mut() {
            for (id, current) in entries {
                let before = &prev["instances"][id];
                if before.is_array()
                    && group.iter().find(|c| c.clip_id == *id).is_some_and(|c| {
                        before[0] != c.media_id
                            || before[1] != c.source_in_ms
                            || before[2] != c.duration_ms
                            || before[3] != c.speed
                    })
                {
                    *current = before.clone();
                }
            }
        }
        b["instances"] = baseline;
    }
    super::editorial::reconcile_sync(&before,p)?;
    for cue in &before.subtitles {
        let Some(ep)=clip_at(&before,cue.start_ms).and_then(|c|c.cloud_ref.as_ref()).map(|r|r.episode_id.to_string())else{continue};
        let Some(board)=boards.get_mut(&ep)else{continue};
        if board["cues"][&cue.cue_id]==ws::digest(cue)?{
            if let Some(mapped)=p.subtitles.iter().find(|v|v.cue_id==cue.cue_id){
                board["cues"][&cue.cue_id]=json!(ws::digest(mapped)?);
            }
        }
    }
    Ok(added)
}
pub fn subtitles(
    p: &mut ProjectFile,
    old: &ProjectFile,
    boards: &mut Boards,
    incoming: Vec<SubtitleCue>,
) -> Result<()> {
    let mut kept = vec![];
    let mut replacements = vec![];
    for b in boards.values_mut() {
        b["cues"] = json!({});
    }
    for cue in &old.subtitles {
        let mapped=p.subtitles.iter().find(|v|v.cue_id==cue.cue_id).unwrap_or(cue);
        let Some(anchor) = clip_at(old, cue.start_ms) else {
            kept.push(mapped.clone());
            continue;
        };
        let Some(r) = anchor.cloud_ref.as_ref() else {
            kept.push(mapped.clone());
            continue;
        };
        let key = r.episode_id.to_string();
        let Some(board) = boards.get_mut(&key) else {
            kept.push(mapped.clone());
            continue;
        };
        let hash = ws::digest(cue)?;
        if old
            .workspace
            .episodes
            .get(&key)
            .is_some_and(|b| b["cues"][&cue.cue_id] == hash)
        {
            // 接口可能部分返回。同集有其他字幕不能证明本条已撤回。
            board["cues"][&cue.cue_id] = json!(ws::digest(mapped)?);
            replacements.push((key, anchor.clip_id.clone(), mapped.clone()));
        } else {
            if let Some(list) = board["conflicts"].as_array_mut() {
                list.push(json!(format!("保留本地字幕 {}", cue.cue_id)))
            }
            kept.push(mapped.clone());
        }
    }
    let mut candidates = vec![];
    for c in incoming {
        let Some(anchor) = clip_at(p, c.start_ms) else {
            continue;
        };
        let Some(r) = anchor.cloud_ref.as_ref() else {
            continue;
        };
        let key = r.episode_id.to_string();
        if !boards.contains_key(&key) || c.end_ms > anchor.end_ms() || c.end_ms <= c.start_ms {
            continue;
        }
        if kept
            .iter()
            .any(|v| v.cue_id == c.cue_id || v.start_ms < c.end_ms && v.end_ms > c.start_ms)
        {
            continue;
        }
        candidates.push((key, anchor.clip_id.clone(), c));
    }
    for (key, clip, cue) in replacements {
        let replaced = candidates.iter().any(|(ep, id, c)| {
            *ep == key
                && *id == clip
                && (cue.cue_id == c.cue_id || cue.start_ms < c.end_ms && cue.end_ms > c.start_ms)
        });
        if replaced {
            boards.get_mut(&key).unwrap()["cues"]
                .as_object_mut()
                .unwrap()
                .remove(&cue.cue_id);
        } else {
            kept.push(cue)
        }
    }
    for (key, _, c) in candidates {
        if kept
            .iter()
            .any(|v| v.cue_id == c.cue_id || v.start_ms < c.end_ms && v.end_ms > c.start_ms)
        {
            continue;
        }
        boards.get_mut(&key).unwrap()["cues"][&c.cue_id] = json!(ws::digest(&c)?);
        kept.push(c);
    }
    kept.sort_by_key(|v| v.start_ms);
    p.subtitles = kept;
    Ok(())
}
pub fn save(path: &Path, base: &ProjectFile, next: &ProjectFile) -> Result<Value> {
    ws::check_base(path, base)?;
    if base.project_id != next.project_id || base.write_seq.get() != next.write_seq.get() {
        return Err(ws::conflict());
    }
    let mut changes = vec![];
    for (id, v) in &next.workspace.episodes {
        let before = base.workspace.episodes.get(id);
        if Some(v) == before {
            continue;
        }
        changes.push(json!({"episode":id,"previous":before.map(|v|&v["delivery_fingerprint"]),
            "fingerprint":v["delivery_fingerprint"],"actual":v["actual"],"missing":v["missing"],"conflicts":v["conflicts"],"items":v["items"],"previous_items":before.map(|v|&v["items"])}));
    }
    let proposal = json!({"base":ws::digest(base)?,"project":next});
    let plan = ws::digest(&proposal)?;
    ws::write(&ws::root(path).join(format!("sync-{plan}.json")), &proposal)?;
    Ok(json!({"plan":plan,"changes":changes,"revision":base.revision,"preview":true}))
}
pub fn apply(p: &mut ProjectFile, path: &Path, args: &Value) -> Result<Value> {
    let plan = ws::checked_id(super::media_index::required(args, "plan")?)?;
    let proposal: Value = ws::read(&ws::root(path).join(format!("sync-{plan}.json")))?;
    if args["confirm"] != true
        || ws::digest(&proposal)? != plan
        || ws::digest(p)? != proposal["base"]
    {
        return Err(ws::conflict());
    }
    let mut next: ProjectFile =
        serde_json::from_value(proposal["project"].clone()).map_err(|_| ws::conflict())?;
    if next.project_id != p.project_id || next.write_seq.get() != p.write_seq.get() {
        return Err(ws::conflict());
    }
    if let Some(ep) = args["episode_id"].as_i64() {
        if next
            .workspace
            .episodes
            .iter()
            .any(|(id, b)| id != &ep.to_string() && p.workspace.episodes.get(id) != Some(b))
        {
            return Err(ws::conflict());
        }
    }
    if let Some(binding) = &next.cloud_binding {
        let account = super::cloud::current_desktop_session_summary().ok_or_else(ws::conflict)?;
        if !super::cloud::is_same_origin(&binding.base_url, &account.base_url)
            || next.workspace.episodes.values().any(|b| {
                b["account"]
                    .as_i64()
                    .is_some_and(|id| id != account.user_id)
            })
        {
            return Err(EditorError::new(
                "ACTIVE_PROJECT_MISMATCH",
                409,
                "预览后登录身份已变化，请重新核对来源",
            ));
        }
    }
    super::media_index::sources(&next)?;
    if p.main_track_magnet.is_some() || !p.workspace.edits.empty(){
        super::editorial::validate(p,&next)?;
    }
    next.write_seq = p.write_seq.clone();
    *p = next;
    Ok(json!({"revision":p.revision,"plan":plan,"accepted":true}))
}

/// 用实际采用的素材与逐集证明对照。候选预览、未知资格和本地偏离单列。
pub fn issues(p: &ProjectFile) -> Vec<Value> {
    let mut out = vec![];
    let Some(binding) = &p.cloud_binding else {
        return out;
    };
    for c in p.primary_video_track().into_iter().flat_map(|v| &v.clips) {
        if c.cloud_ref
            .as_ref()
            .is_none_or(|r| !binding.episode_ids.contains(&r.episode_id) ||
                p.workspace.episodes.get(&r.episode_id.to_string()).is_none_or(|b|entry(b,&r.draft_id).is_none()||
                    b["episode_id"].as_i64().is_some_and(|id|id!=r.episode_id)))
        {
            out.push(json!({"clip_id":c.clip_id,"reason":"outside_scope"}));
        }
    }
    for id in &binding.episode_ids {
        let Some(b) = p.workspace.episodes.get(&id.to_string()) else {
            out.push(json!({"episode":id,"reason":"missing_proof"}));
            continue;
        };
        let clips: Vec<_> = p
            .primary_video_track()
            .into_iter()
            .flat_map(|v| &v.clips)
            .filter(|c| belongs(c, *id))
            .collect();
        if b["items"].as_array().is_none_or(|items| items.is_empty()) {
            out.push(json!({"episode":id,"reason":"missing_proof"}));
        }
        for missing in b["missing"].as_array().into_iter().flatten() {
            if entry(b, missing["draft"].as_str().unwrap_or("")).is_none() {
                out.push(json!({"episode":id,"draft":missing["draft"],"reason":"missing_clip","details":missing["reasons"]}));
            }
        }
        for item in b["items"].as_array().into_iter().flatten() {
            let draft = &item["draft"];
            let actual: Vec<_> = clips
                .iter()
                .filter_map(|c| c.cloud_ref.as_ref())
                .filter(|r| r.draft_id == *draft)
                .collect();
            let proof = &item["proof"];
            // 后端允许当前分镜版本的历史同版选片无事件，跨版沿用则必须有明确批准。
            let legacy = proof["approval_kind"] == "legacy"
                && proof["take_origin_draft_version_id"].is_string()
                && proof["take_origin_draft_version_id"] == proof["current_draft_version_id"];
            let reason = if !item["missing"].is_null() || actual.is_empty() {
                "missing_clip"
            } else if item["selected"] != true
                || proof["eligible"] != true
                || (!legacy
                    && proof["approval_event_id"]
                        .as_str()
                        .is_none_or(str::is_empty))
                || proof["reasons"].as_array().is_some_and(|a| !a.is_empty())
                || (proof["approved_current_draft_version_id"].is_string()
                    && proof["approved_current_draft_version_id"]
                        != proof["current_draft_version_id"])
                || proof["selection_revision"].is_null()
                || b["delivery_fingerprint"].as_str().is_none_or(str::is_empty)
                || item["sha256"].as_str().is_none_or(|v| v.len() != 64)
            {
                "pending_review"
            } else if clips
                .iter()
                .filter(|c| c.cloud_ref.as_ref().is_some_and(|r| r.draft_id == *draft))
                .any(|c| {
                    if p.workspace.edits.picture.contains_key(&c.media_id) || p.workspace.guidance.derived.contains_key(&c.media_id)
                        || c.media_id.starts_with("speed_") || c.reverse {
                        let Some(m)=p.find_media(&c.media_id) else{return true};
                        let Ok((root,Some((start,end))))=super::media_index::content_identity(p,m)
                            .and_then(|sha|super::media_index::lineage(p,m,&sha)) else{return true};
                        return item["sha256"]!=root || item["start"].as_u64().is_some_and(|s|start<s)
                            || item["end"].as_u64().is_some_and(|e|end>e)
                            || c.source_in_ms.saturating_add(c.source_used_ms())>m.duration_ms.saturating_add(1);
                    }
                    p.find_media(&c.media_id)
                        .is_none_or(|m| m.sha256_prefix != item["sha256"])
                        || item["start"].as_u64().is_some_and(|t| c.source_in_ms < t)
                        || item["end"]
                            .as_u64()
                            .is_some_and(|t| c.source_in_ms.saturating_add(c.source_used_ms()) > t)
                })
            {
                "local_replacement"
            } else if actual.iter().any(|r| {
                r.take_id != item["take"]
                    || item["sha256"]
                        .as_str()
                        .is_some_and(|h| r.sha256.as_deref() != Some(h))
            }) {
                "local_replacement"
            } else {
                continue;
            };
            out.push(
                json!({"episode":id,"draft":draft,"reason":reason,"details":proof["reasons"]}),
            );
        }
        for c in clips {
            if let Some(r) = &c.cloud_ref {
                if entry(b, &r.draft_id).is_none() {
                    out.push(json!({"episode":id,"draft":r.draft_id,"reason":"withdrawn"}));
                }
            }
        }
    }
    out
}
