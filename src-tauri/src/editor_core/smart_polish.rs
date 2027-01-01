//! 桌面一键精剪。只提交待审草案，时间线写入由用户确认后的草案事务完成。
use super::codex_cut::{self, Review};
use super::dialogue::Ducking;
use super::draft::{merge_intervals, overlaps_speech, propose_draft};
use super::ffmpeg::{
    analyze_project_media, resolve_ffmpeg_tools, FfmpegTools,
};
#[cfg(test)]
use super::ffmpeg::compute_sha256_prefix;
use super::model::{EditOp, EditorError, ProjectFile, TrackClip, MAX_TRACK_CLIPS};
use super::speed_media::{self, Motion};
use super::speed_policy::{
    is_aggressive_removable_text, is_conservative, is_dragging_text, is_landscape_16_9,
    plan_speeds_for_frame, SpeedShot, SpeedStrategy,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SmartDecision {
    pub clip_id: String,
    pub start_ms: u64,
    pub end_ms: u64,
    pub duration_ms: u64,
    pub preset: String,
    pub points: Vec<(u64, f64)>,
    pub reason: String,
    pub emotion: String,
    pub action: String,
    pub interpolated: bool,
    pub rendered_media_id: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Removal {
    pub start_ms: u64,
    pub end_ms: u64,
    pub reason: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SmartPlan {
    #[serde(default,skip_serializing_if="Option::is_none")]
    pub reviewed_sources:Option<String>,
    #[serde(default,skip_serializing_if="Option::is_none")]
    pub beat_binding:Option<String>,
    #[serde(default,skip_serializing_if="Vec::is_empty")]
    pub evidence:Vec<Value>,
    #[serde(default,skip_serializing_if="Vec::is_empty")]
    pub gaps:Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_key: Option<String>,
    pub story: String,
    pub mode: String,
    #[serde(default, skip_serializing_if = "is_conservative")]
    pub trim_aggressiveness: String,
    pub before_ms: u64,
    pub duration_ms: u64,
    pub analysis_input: String,
    pub decisions: Vec<SmartDecision>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub intro_cards: Vec<super::cast_intro::Intro>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_intro_reviews: Vec<super::cast_intro::IntroReviewItem>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scene_cards: Vec<super::cast_intro::SceneCard>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub auto_subtitles: Vec<super::model::SubtitleCue>,
    pub removals: Vec<Removal>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone)]
struct Window {
    clip: TrackClip,
    start: u64,
    end: u64,
    protected: bool,
    dialogue: bool,
    dubbed: bool,
}
// 只在本次草案内共享。取材起止变化后按新窗口测量，重复使用的源段只解码一次。
type MotionSamples = HashMap<(String, u64, u64), Option<Motion>>;

impl Window {
    fn needs_motion(&self, strategy: &SpeedStrategy) -> bool {
        (strategy.is_aggressive() || (strategy.mode != "off" && strategy.intensity > 0))
            && !self.protected
            && !self.dubbed
            && (strategy.is_aggressive() || !(strategy.protect_dialogue && self.dialogue))
            && self.end - self.start >= 500
            && self.source_at(self.end) - self.source_at(self.start) >= 500
    }

    fn motion(
        &self,
        samples: &mut MotionSamples,
        measure: impl FnOnce(u64, u64) -> Option<Motion>,
    ) -> Option<Motion> {
        let start = self.source_at(self.start);
        let len = self.source_at(self.end) - start;
        samples
            .entry((self.clip.media_id.clone(), start, len))
            .or_insert_with(|| measure(start, len))
            .clone()
    }

    fn source_at(&self, t: u64) -> u64 {
        self.clip.source_in_ms + ((t - self.clip.start_ms) as f64 * self.clip.speed).round() as u64
    }
}
fn overlaps(a: u64, b: u64, c: u64, d: u64) -> bool {
    a < d && c < b
}

fn windows(
    project: &ProjectFile,
    strategy: &SpeedStrategy,
    voices: &[(u64, u64)],
) -> Result<Vec<Window>, EditorError> {
    let track = project
        .primary_video_track()
        .ok_or_else(|| EditorError::invalid_input("工程缺少视频主轨"))?;
    if track.locked {
        return Err(EditorError::locked_target("主轨已锁定，请先解锁"));
    }
    let mut clips = track.clips.clone();
    clips.sort_by_key(|c| c.start_ms);
    if clips.is_empty()
        || clips.windows(2).any(|p| p[0].end_ms() > p[1].start_ms)
        || clips
            .iter()
            .any(|c| c.duration_ms < 40 || !(0.25..=4.).contains(&c.speed))
    {
        return Err(EditorError::invalid_input(
            "请确认主轨包含可用且不重叠的视频",
        ));
    }
    if strategy
        .exclude_clip_ids
        .iter()
        .any(|id| !clips.iter().any(|c| c.clip_id == *id))
    {
        return Err(EditorError::invalid_input("排除的画面已变化，请重新选择"));
    }
    let freeze_until = clips
        .iter()
        .filter(|c| c.locked)
        .map(TrackClip::end_ms)
        .chain(
            project
                .audio_clips
                .iter()
                .filter(|c| c.locked && c.track_id != "a3")
                .map(|c| c.end_ms()),
        )
        .max()
        .unwrap_or(0);
    let mut result = Vec::new();
    let shots = &project.last_analysis.as_ref().unwrap().shots;
    for clip in clips {
        let protected = clip.start_ms < freeze_until
            || super::picture::frozen(project,&clip)
            || strategy.exclude_clip_ids.contains(&clip.clip_id)
            || (strategy.protect_manual
                && (clip.reverse || clip.speed != 1. || clip.media_id.starts_with("speed_")));
        let mut left = clip.start_ms;
        let mut ends = Vec::new();
        if !protected {
            for shot in shots {
                // 分镜只标识视觉边界，跨镜台词仍保护两侧。应用时会合并连续的原速区间，
                // 不为分析而在同一句对白里新增声音切口。
                if shot.end_ms >= left + 160 && shot.end_ms + 160 <= clip.end_ms() {
                    ends.push(shot.end_ms);
                    left = shot.end_ms;
                }
            }
        }
        ends.push(clip.end_ms());
        left = clip.start_ms;
        let mut bounded = Vec::new();
        for right in ends {
            while right - left > 60_000 {
                left += (right - left).min(120_000) / 2;
                bounded.push(left);
            }
            bounded.push(right);
            left = right;
        }
        left = clip.start_ms;
        for right in bounded {
            let dialogue = voices.iter().any(|&(a, b)| overlaps(left, right, a, b));
            result.push(Window {
                clip: clip.clone(),
                start: left,
                end: right,
                protected,
                dialogue,
                dubbed: project.audio_clips.iter().any(|a| {
                    a.track_id == "a2"
                        && !a.muted
                        && a.volume > 0.001
                        && a.stem_origin.as_deref() != Some("separated")
                        && overlaps(a.start_ms, a.end_ms(), left, right)
                }),
            });
            left = right;
        }
    }
    Ok(result)
}

#[derive(Clone, Debug, Default)]
struct TimelineAcousticBin {
    at_ms: u64,
    db: f64,
    floor_db: f64,
}

#[derive(Clone, Debug, Default)]
struct AggressiveContext {
    energy_bins: Vec<TimelineAcousticBin>,
    audio_anchors: Vec<(u64, u64)>,
    appearance_shots: HashSet<usize>,
}

#[derive(Clone, Debug, Default)]
struct AggressiveAcoustics {
    dialogue_vad: Vec<(u64, u64)>,
    hard_speech_vad: Vec<(u64, u64)>,
    ctx: AggressiveContext,
    loose_subtitle_count: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SceneMoodPace {
    Fast,
    Normal,
    Calm,
}

#[derive(Clone, Copy, Debug)]
struct WindowPacing {
    mood: SceneMoodPace,
    preserve_scene_pause: bool,
    scene_exit_breath: bool,
    head_pad_ms: u64,
    tail_pad_ms: u64,
    min_dialogue_trim_ms: u64,
    core_scale: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CutTier {
    Waste,
    DialogueTighten,
    NonDialogueTrim,
    WholeShotDelete,
}

#[derive(Clone, Debug)]
struct CutCandidate {
    win_idx: usize,
    start_ms: u64,
    end_ms: u64,
    tier: CutTier,
    reason: String,
    ai_suggested: bool,
}

fn local_50ms_floors(
    energy_50ms: &[(u64, f64)],
    voice_spans: &[(u64, u64)],
    fallback_floor: f64,
) -> Vec<f64> {
    let mut floors = vec![fallback_floor; energy_50ms.len()];
    let mut win = Vec::with_capacity(121);
    for (i, out) in floors.iter_mut().enumerate() {
        let lo = i.saturating_sub(60);
        let hi = (i + 61).min(energy_50ms.len());
        win.clear();
        for &(t, db) in &energy_50ms[lo..hi] {
            if !voice_spans.iter().any(|&(a, b)| t < b && t.saturating_add(50) > a) {
                win.push(db.max(-65.0));
            }
        }
        if win.len() >= 4 {
            win.sort_by(|a, b| a.total_cmp(b));
            *out = win[win.len() / 4];
        }
    }
    floors
}

fn bin_is_active(bin: &TimelineAcousticBin) -> bool {
    bin.db > -36.0 && bin.db > bin.floor_db + 8.0
}

fn bin_is_vocal_tail(bin: &TimelineAcousticBin) -> bool {
    bin.db > -38.0 && bin.db > bin.floor_db + 7.0
}

fn bin_is_sharp_sfx(bin: &TimelineAcousticBin) -> bool {
    bin.db > -25.0 && bin.db > bin.floor_db + 18.0
}

fn snap_cut_to_quiet_boundary(
    mut cut_start: u64,
    mut cut_end: u64,
    snap_left: bool,
    snap_right: bool,
    near_speech: bool,
    energy_bins: &[TimelineAcousticBin],
) -> Option<(u64, u64)> {
    if energy_bins.is_empty() {
        return (cut_end > cut_start).then_some((cut_start, cut_end));
    }
    let has_active_near = |t: u64| {
        let lo = t.saturating_sub(50);
        let hi = t.saturating_add(50);
        energy_bins.iter().any(|b| {
            b.at_ms < hi
                && b.at_ms.saturating_add(50) > lo
                && if near_speech {
                    bin_is_vocal_tail(b)
                } else {
                    bin_is_active(b)
                }
        })
    };
    if snap_right {
        for _ in 0..12 {
            if cut_end <= cut_start || !has_active_near(cut_end) {
                break;
            }
            cut_end = cut_end.saturating_sub(50);
        }
    }
    if snap_left {
        for _ in 0..12 {
            if cut_end <= cut_start || !has_active_near(cut_start) {
                break;
            }
            cut_start = cut_start.saturating_add(50);
        }
    }
    if cut_end <= cut_start
        || (snap_right && has_active_near(cut_end))
        || (snap_left && has_active_near(cut_start))
    {
        return None;
    }
    let sfx_spans = merge_intervals(
        energy_bins
            .iter()
            .filter(|b| {
                let bs = b.at_ms;
                let be = bs.saturating_add(50);
                bs < cut_end && be > cut_start && bin_is_sharp_sfx(b)
            })
            .map(|b| (b.at_ms.saturating_sub(100), b.at_ms.saturating_add(150)))
            .collect(),
    );
    if !sfx_spans.is_empty() {
        if !snap_left && snap_right {
            cut_end = cut_end.min(sfx_spans[0].0);
            if cut_end <= cut_start {
                return None;
            }
        } else if snap_left && !snap_right {
            cut_start = cut_start.max(sfx_spans.last().unwrap().1);
            if cut_end <= cut_start {
                return None;
            }
        } else {
            let mut cursor = cut_start;
            let mut best: Option<(u64, u64)> = None;
            for &(ss, se) in &sfx_spans {
                if ss > cursor {
                    let seg = (cursor, ss.min(cut_end));
                    if seg.1 > seg.0
                        && best.is_none_or(|b| seg.1 - seg.0 > b.1 - b.0)
                    {
                        best = Some(seg);
                    }
                }
                cursor = cursor.max(se);
            }
            if cut_end > cursor {
                let seg = (cursor, cut_end);
                if best.is_none_or(|b| seg.1 - seg.0 > b.1 - b.0) {
                    best = Some(seg);
                }
            }
            let Some((best_s, best_e)) = best else {
                return None;
            };
            cut_start = best_s;
            cut_end = best_e;
        }
    }
    let mut total_bins = 0usize;
    let mut active_bins = 0usize;
    for b in energy_bins {
        let bs = b.at_ms;
        let be = bs.saturating_add(50);
        if bs < cut_end && be > cut_start {
            total_bins += 1;
            if bin_is_active(b) {
                active_bins += 1;
            }
        }
    }
    if total_bins > 0 && active_bins * 100 > total_bins * 60 {
        return None;
    }
    Some((cut_start, cut_end))
}

fn overlap_ratio_with_spans(start: u64, end: u64, spans: &[(u64, u64)]) -> f64 {
    let dur = end.saturating_sub(start);
    if dur == 0 || spans.is_empty() {
        return 0.0;
    }
    let ov: u64 = spans
        .iter()
        .filter(|&&(a, b)| overlaps(start, end, a, b))
        .map(|&(a, b)| b.min(end).saturating_sub(a.max(start)))
        .sum();
    ov as f64 / dur as f64
}

fn count_loose_subtitles(subtitles: &[super::model::SubtitleCue], energy_bins: &[TimelineAcousticBin]) -> usize {
    if subtitles.is_empty() || energy_bins.is_empty() {
        return 0;
    }
    let mut loose = 0usize;
    for sub in subtitles {
        if sub.end_ms.saturating_sub(sub.start_ms) < 2500 {
            continue;
        }
        let mut head_quiet = 0_u64;
        let mut tail_quiet = 0_u64;
        let mut sub_bins: Vec<&TimelineAcousticBin> = energy_bins
            .iter()
            .filter(|b| b.at_ms >= sub.start_ms && b.at_ms < sub.end_ms)
            .collect();
        if sub_bins.len() < 20 {
            continue;
        }
        for b in &sub_bins {
            if b.db <= -42.0 || b.db <= b.floor_db + 5.0 {
                head_quiet += 50;
            } else {
                break;
            }
        }
        for b in sub_bins.iter().rev() {
            if b.db <= -42.0 || b.db <= b.floor_db + 5.0 {
                tail_quiet += 50;
            } else {
                break;
            }
        }
        sub_bins.clear();
        if head_quiet >= 900 || tail_quiet >= 900 {
            loose += 1;
        }
    }
    loose
}

fn filter_clip_vad_for_dialogue(
    clip_start: u64,
    clip_end: u64,
    clip_has_dialogue_marker: bool,
    has_script_dialogue_markers: bool,
    raw_spans: &[(u64, u64)],
    clip_bins: &[TimelineAcousticBin],
    orig_music_spans: &[(u64, u64)],
    noise_floor_db: f64,
) -> (Vec<(u64, u64)>, Vec<(u64, u64)>) {
    if clip_has_dialogue_marker {
        return (raw_spans.to_vec(), raw_spans.to_vec());
    }
    let non_music: Vec<(u64, u64)> = raw_spans
        .iter()
        .copied()
        .filter(|&(s, e)| overlap_ratio_with_spans(s, e, orig_music_spans) < 0.60)
        .collect();
    if !has_script_dialogue_markers {
        return (non_music.clone(), non_music);
    }
    let clip_dur = clip_end.saturating_sub(clip_start).max(1);
    let covered: u64 = merge_intervals(non_music.clone())
        .into_iter()
        .map(|(a, b)| b.saturating_sub(a))
        .sum();
    if (covered as f64) / (clip_dur as f64) > 0.78 {
        return (Vec::new(), Vec::new());
    }
    let reliable: Vec<(u64, u64)> = non_music
        .into_iter()
        .filter(|&(s, e)| {
            let peak_db = clip_bins
                .iter()
                .filter(|b| b.at_ms < e && b.at_ms.saturating_add(50) > s)
                .map(|b| b.db)
                .fold(f64::NEG_INFINITY, f64::max);
            peak_db > -26.0 && peak_db >= noise_floor_db + 10.0
        })
        .collect();
    (reliable.clone(), reliable)
}

fn collect_aggressive_acoustics(
    project: &ProjectFile,
    tools: &FfmpegTools,
) -> AggressiveAcoustics {
    let mut dialogue_vad = Vec::new();
    let mut hard_speech_vad = Vec::new();
    let mut energy_bins = Vec::new();
    let orig_music_spans: &[(u64, u64)] = project
        .last_analysis
        .as_ref()
        .and_then(|a| a.audio_classification.as_ref())
        .map(|c| c.original_music_spans.as_slice())
        .unwrap_or(&[]);
    let has_script_dialogue_markers = !project.subtitles.is_empty()
        || project.primary_video_track().is_some_and(|t| {
            t.clips
                .iter()
                .any(|c| c.cloud_ref.as_ref().is_some_and(|r| !r.speakers.is_empty()))
        });
    let (a1_muted, a1_vol, _) = super::model::effective_audio_track_export_state(project, "a1");
    if !a1_muted && a1_vol > 0.001 {
        if let Some(track) = project
            .primary_video_track()
            .filter(|t| !t.muted && t.volume > 0.001)
        {
            for clip in track.clips.iter().filter(|c| !c.muted && c.volume > 0.001) {
                let Some(asset) = project.find_media(&clip.media_id).filter(|a| a.has_audio) else {
                    continue;
                };
                let path = Path::new(&asset.path);
                if !path.is_file() {
                    continue;
                }
                let src_used = clip
                    .source_used_ms()
                    .min(asset.duration_ms.saturating_sub(clip.source_in_ms));
                if src_used < 100 {
                    continue;
                }
                let Ok(profile) = super::dialogue::scan_voice_and_energy_50ms(
                    tools,
                    path,
                    clip.source_in_ms,
                    src_used,
                ) else {
                    continue;
                };
                let rate = clip.speed.max(0.1);
                let local_floors = local_50ms_floors(
                    &profile.energy_50ms,
                    &profile.voice_spans,
                    profile.noise_floor_db,
                );
                let mut clip_bins = Vec::with_capacity(profile.energy_50ms.len());
                for (bin_idx, (off_ms, db)) in profile.energy_50ms.into_iter().enumerate() {
                    let at_ms = clip.start_ms + (off_ms as f64 / rate).round() as u64;
                    if at_ms < clip.end_ms() {
                        clip_bins.push(TimelineAcousticBin {
                            at_ms,
                            db,
                            floor_db: local_floors[bin_idx],
                        });
                    }
                }
                let mapped_vad: Vec<(u64, u64)> = profile
                    .voice_spans
                    .into_iter()
                    .filter_map(|(a, b)| {
                        let s = clip.start_ms + (a as f64 / rate).round() as u64;
                        let e = (clip.start_ms + (b as f64 / rate).round() as u64).min(clip.end_ms());
                        (e > s).then_some((s, e))
                    })
                    .collect();
                let clip_has_dialogue_marker = project
                    .subtitles
                    .iter()
                    .any(|s| overlaps(s.start_ms, s.end_ms, clip.start_ms, clip.end_ms()))
                    || clip
                        .cloud_ref
                        .as_ref()
                        .is_some_and(|r| !r.speakers.is_empty());
                let (d_vad, h_vad) = filter_clip_vad_for_dialogue(
                    clip.start_ms,
                    clip.end_ms(),
                    clip_has_dialogue_marker,
                    has_script_dialogue_markers,
                    &mapped_vad,
                    &clip_bins,
                    orig_music_spans,
                    profile.noise_floor_db,
                );
                dialogue_vad.extend(d_vad);
                hard_speech_vad.extend(h_vad);
                energy_bins.extend(clip_bins);
            }
        }
    }
    let (a2_muted, a2_vol, _) = super::model::effective_audio_track_export_state(project, "a2");
    if !a2_muted && a2_vol > 0.001 {
        for c in project.audio_clips.iter().filter(|c| {
            c.track_id == "a2"
                && !c.muted
                && c.volume > 0.001
                && c.duration_ms > 0
                && c.stem_origin.as_deref() == Some("separated")
        }) {
            let path = Path::new(&c.path);
            if !path.is_file() {
                continue;
            }
            let Ok(profile) = super::dialogue::scan_voice_and_energy_50ms(
                tools,
                path,
                c.source_in_ms,
                c.effective_source_duration_ms(),
            ) else {
                continue;
            };
            let rate = c.speed.max(0.1);
            let local_floors = local_50ms_floors(
                &profile.energy_50ms,
                &profile.voice_spans,
                profile.noise_floor_db,
            );
            let mut clip_bins = Vec::with_capacity(profile.energy_50ms.len());
            for (bin_idx, (off_ms, db)) in profile.energy_50ms.into_iter().enumerate() {
                let at_ms = c.start_ms + (off_ms as f64 / rate).round() as u64;
                if at_ms < c.end_ms() {
                    clip_bins.push(TimelineAcousticBin {
                        at_ms,
                        db,
                        floor_db: local_floors[bin_idx],
                    });
                }
            }
            let mapped_vad: Vec<(u64, u64)> = profile
                .voice_spans
                .into_iter()
                .filter_map(|(a, b)| {
                    let s = c.start_ms + (a as f64 / rate).round() as u64;
                    let e = (c.start_ms + (b as f64 / rate).round() as u64).min(c.end_ms());
                    (e > s).then_some((s, e))
                })
                .collect();
            let clip_has_dialogue_marker = project
                .subtitles
                .iter()
                .any(|s| overlaps(s.start_ms, s.end_ms, c.start_ms, c.end_ms()));
            let (d_vad, h_vad) = filter_clip_vad_for_dialogue(
                c.start_ms,
                c.end_ms(),
                clip_has_dialogue_marker,
                has_script_dialogue_markers,
                &mapped_vad,
                &clip_bins,
                orig_music_spans,
                profile.noise_floor_db,
            );
            dialogue_vad.extend(d_vad);
            hard_speech_vad.extend(h_vad);
            energy_bins.extend(clip_bins);
        }
    }
    energy_bins.sort_by_key(|b| b.at_ms);
    let loose_subtitle_count = count_loose_subtitles(&project.subtitles, &energy_bins);

    let mut anchors: Vec<(u64, u64)> = super::dialogue::detect_system_broadcast_spans(project);
    if let Some(cls) = project
        .last_analysis
        .as_ref()
        .and_then(|a| a.audio_classification.as_ref())
    {
        anchors.extend(cls.action_sfx_spans.iter().copied());
        anchors.extend(cls.system_broadcast_spans.iter().copied());
    }
    for clip in &project.audio_clips {
        if matches!(clip.track_id.as_str(), "a5" | "a6")
            && !clip.muted
            && clip.volume > 0.001
            && clip.duration_ms > 0
        {
            if clip.stem_origin.as_deref() == Some("separated") {
                if clip.track_id == "a5" {
                    let path = Path::new(&clip.path);
                    if path.is_file() {
                        if let Ok(profile) = super::dialogue::scan_voice_and_energy_50ms(
                            tools,
                            path,
                            clip.source_in_ms,
                            clip.effective_source_duration_ms(),
                        ) {
                            let local_floors = local_50ms_floors(
                                &profile.energy_50ms,
                                &profile.voice_spans,
                                profile.noise_floor_db,
                            );
                            let rate = clip.speed.max(0.1);
                            let c_end = clip.end_ms();
                            for (bin_idx, (off_ms, db)) in
                                profile.energy_50ms.into_iter().enumerate()
                            {
                                let at_ms =
                                    clip.start_ms + (off_ms as f64 / rate).round() as u64;
                                if at_ms >= c_end {
                                    break;
                                }
                                let bin = TimelineAcousticBin {
                                    at_ms,
                                    db,
                                    floor_db: local_floors[bin_idx],
                                };
                                if bin_is_sharp_sfx(&bin) {
                                    let s = at_ms.saturating_sub(100).max(clip.start_ms);
                                    let e = at_ms.saturating_add(150).min(c_end);
                                    if e > s {
                                        anchors.push((s, e));
                                    }
                                }
                            }
                        }
                    }
                }
                continue;
            }
            anchors.push((clip.start_ms, clip.end_ms()));
        }
    }
    let audio_anchors = merge_intervals(anchors);
    AggressiveAcoustics {
        dialogue_vad,
        hard_speech_vad,
        ctx: AggressiveContext {
            energy_bins,
            audio_anchors,
            appearance_shots: HashSet::new(),
        },
        loose_subtitle_count,
    }
}

fn scene_loc_for(clips: &[Window], idx: usize) -> Option<&str> {
    clips
        .get(idx)?
        .clip
        .cloud_ref
        .as_ref()?
        .scene_location
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn is_scene_opener(project: &ProjectFile, clips: &[Window], idx: usize) -> bool {
    if idx == 0 {
        return true;
    }
    let prev = &clips[idx - 1];
    let curr = &clips[idx];
    if let (Some(pr), Some(cr)) = (prev.clip.cloud_ref.as_ref(), curr.clip.cloud_ref.as_ref()) {
        if pr.scene_position != cr.scene_position {
            return true;
        }
    }
    if let Some(loc) = scene_loc_for(clips, idx) {
        if scene_loc_for(clips, idx - 1) != Some(loc) {
            return true;
        }
    }
    if project
        .time_jumps
        .iter()
        .any(|tj| tj.after_clip_id == prev.clip.clip_id)
    {
        return true;
    }
    false
}

fn resolve_window_pacing(project: &ProjectFile, clips: &[Window], idx: usize) -> WindowPacing {
    let w = &clips[idx];
    let mid = w.start.saturating_add(w.end.saturating_sub(w.start) / 2);
    let mut mood = SceneMoodPace::Normal;
    let mut preserve_scene_pause = false;
    if let Some(ctx) = super::script_context::current(project) {
        let anchors = ctx.anchors(project);
        let total = project.total_duration_ms();
        let hit = anchors
            .iter()
            .enumerate()
            .rev()
            .find(|(_, &(at, _))| at <= mid);
        if let Some((si, &(scene_s, scene))) = hit {
            let scene_e = anchors.get(si + 1).map_or(total, |v| v.0).max(scene_s);
            if let Some(dir) = scene.direction.as_ref() {
                let in_silence_window = dir.silence_window.as_ref().is_some_and(|sw| {
                    match sw.mode.as_str() {
                        "whole" => true,
                        "head" => {
                            let d = sw.duration_ms.unwrap_or(2000);
                            overlaps(w.start, w.end, scene_s, scene_s.saturating_add(d))
                        }
                        "tail" => {
                            let d = sw.duration_ms.unwrap_or(2000);
                            overlaps(w.start, w.end, scene_e.saturating_sub(d), scene_e)
                        }
                        "range" => {
                            let off = sw.offset_ms.unwrap_or(0);
                            let d = sw.duration_ms.unwrap_or(2000);
                            let s = scene_s.saturating_add(off);
                            overlaps(w.start, w.end, s, s.saturating_add(d))
                        }
                        _ => false,
                    }
                });
                if in_silence_window || (dir.preserve_pause && dir.pace == "calm") {
                    preserve_scene_pause = true;
                    mood = SceneMoodPace::Calm;
                } else if dir.pace == "fast"
                    || dir.conflict_level.is_some_and(|v| v >= 70)
                    || dir.action_level.is_some_and(|v| v >= 70)
                {
                    mood = SceneMoodPace::Fast;
                } else if dir.pace == "calm"
                    || (dir.suspense_level.is_some_and(|v| v >= 75)
                        && dir.conflict_level.unwrap_or(0) < 70
                        && dir.action_level.unwrap_or(0) < 60)
                {
                    mood = SceneMoodPace::Calm;
                }
            }
        }
    }
    let (head_pad_ms, mut tail_pad_ms, min_dialogue_trim_ms, core_scale): (u64, u64, u64, f64) =
        match mood {
            SceneMoodPace::Fast => (80, 110, 200, 0.85),
            SceneMoodPace::Normal => (110, 150, 240, 1.0),
            SceneMoodPace::Calm => (160, 230, 320, 1.35),
        };
    let scene_exit_breath = idx + 1 < clips.len() && is_scene_opener(project, clips, idx + 1);
    if scene_exit_breath {
        tail_pad_ms = tail_pad_ms.saturating_add(140);
    } else if idx + 1 < clips.len() && w.dialogue && clips[idx + 1].dialogue {
        let last_spk = project
            .subtitles
            .iter()
            .filter(|s| overlaps(s.start_ms, s.end_ms, w.start, w.end))
            .max_by_key(|s| s.end_ms)
            .and_then(|s| s.speaker.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let next_spk = project
            .subtitles
            .iter()
            .filter(|s| overlaps(s.start_ms, s.end_ms, clips[idx + 1].start, clips[idx + 1].end))
            .min_by_key(|s| s.start_ms)
            .and_then(|s| s.speaker.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let (Some(a), Some(b)) = (last_spk, next_spk) {
            if a == b || mood == SceneMoodPace::Fast {
                tail_pad_ms = tail_pad_ms.min(100);
            }
        }
    }
    WindowPacing {
        mood,
        preserve_scene_pause,
        scene_exit_breath,
        head_pad_ms,
        tail_pad_ms,
        min_dialogue_trim_ms,
        core_scale,
    }
}

fn protected_effect_spans(w: &Window) -> Vec<(u64, u64)> {
    let mut out = Vec::new();
    if w.start == w.clip.start_ms && w.clip.transition.is_some() {
        let td = w.clip.transition_duration_ms.unwrap_or(300).clamp(100, 1200);
        out.push((w.start, w.start.saturating_add(td).min(w.end)));
    }
    if w.clip.visual_effect.as_deref() == Some("flashback") {
        for sp in super::model::normalize_flashback_spans(&w.clip) {
            if sp.flash_in_ms > 0 {
                let s = w.clip.start_ms.saturating_add(sp.start_ms);
                let e = s.saturating_add(sp.flash_in_ms);
                if overlaps(s, e, w.start, w.end) {
                    out.push((s.max(w.start), e.min(w.end)));
                }
            }
            if sp.flash_out_ms > 0 {
                let e = w.clip.start_ms.saturating_add(sp.end_ms);
                let s = e.saturating_sub(sp.flash_out_ms);
                if overlaps(s, e, w.start, w.end) {
                    out.push((s.max(w.start), e.min(w.end)));
                }
            }
        }
    }
    merge_intervals(out)
}

fn framing_target_ms(w: &Window) -> Option<(u64, u64)> {
    let framings = &w.clip.cloud_ref.as_ref()?.shot_framings;
    if framings.len() != 1 {
        return None;
    }
    let f = framings[0].as_str();
    if ["大特写", "特写", "细节"].iter().any(|k| f.contains(k)) {
        Some((1050, 850))
    } else if ["大远景", "远景", "全景", "航拍"].iter().any(|k| f.contains(k)) {
        Some((1750, 1350))
    } else if ["中近景", "近景", "中景"].iter().any(|k| f.contains(k)) {
        Some((1400, 1100))
    } else {
        None
    }
}

fn motion_on_timeline(w: &Window, m: &Motion) -> Motion {
    let speed = w.clip.speed.max(0.25);
    let abs = |t: u64| (w.start + (t as f64 / speed).round() as u64).clamp(w.start, w.end);
    let profile = if m.profile.is_empty() {
        Vec::new()
    } else if (speed - 1.0).abs() < 1e-4 {
        m.profile.clone()
    } else {
        let dur_ms = w.end.saturating_sub(w.start);
        let n_bins = dur_ms.div_ceil(100).max(1) as usize;
        let mut out = vec![0.0_f32; n_bins];
        for (i, &val) in m.profile.iter().enumerate() {
            let tl_ms = ((i as u64 * 100) as f64 / speed).round() as u64;
            let bin = ((tl_ms / 100) as usize).min(n_bins - 1);
            if val > out[bin] {
                out[bin] = val;
            }
        }
        out
    };
    Motion {
        onset_ms: m.onset_ms.map(abs),
        peak_ms: m.peak_ms.map(abs),
        end_ms: m.end_ms.map(abs),
        strength: m.strength,
        active_start_ms: m.active_start_ms.map(abs),
        active_end_ms: m.active_end_ms.map(abs),
        mean_strength: m.mean_strength,
        profile,
    }
}

fn enforce_window_anti_flash(
    w: &Window,
    is_last_clip: bool,
    dialogue_hit: bool,
    has_protected_edge: impl Fn(u64, u64) -> bool,
    mut cuts: Vec<CutCandidate>,
) -> Vec<CutCandidate> {
    if cuts.is_empty() {
        return cuts;
    }
    // 1. 吸附距首尾 < 240ms 的极短残边，避免产生闪帧头尾。
    for c in &mut cuts {
        if c.tier == CutTier::Waste {
            continue;
        }
        if c.start_ms > w.start
            && c.start_ms - w.start < 240
            && !has_protected_edge(w.start, c.start_ms)
        {
            c.start_ms = w.start;
        }
        if !is_last_clip
            && c.end_ms < w.end
            && w.end - c.end_ms < 240
            && !has_protected_edge(c.end_ms, w.end)
        {
            c.end_ms = w.end;
        }
    }
    cuts.retain(|c| c.end_ms > c.start_ms);

    let min_frag = if dialogue_hit { 550 } else { 750 };
    if w.end.saturating_sub(w.start) < min_frag {
        return cuts;
    }

    // 2. 迭代校验每段保留片段是否 >= min_frag；若过短则撤销相邻非 Waste 裁剪（保留 Waste 与 WholeShotDelete）。
    let is_whole_delete = cuts
        .iter()
        .any(|c| c.tier == CutTier::WholeShotDelete && c.start_ms <= w.start && c.end_ms >= w.end);
    if is_whole_delete {
        return cuts;
    }
    for _ in 0..8 {
        let merged = merge_intervals(cuts.iter().map(|c| (c.start_ms, c.end_ms)).collect());
        let mut short_seg: Option<(u64, u64)> = None;
        let mut pos = w.start;
        for (a, b) in merged {
            if a > pos && a - pos < min_frag {
                short_seg = Some((pos, a));
                break;
            }
            pos = pos.max(b);
        }
        if short_seg.is_none() && w.end > pos && w.end - pos < min_frag {
            short_seg = Some((pos, w.end));
        }
        let Some((ks, ke)) = short_seg else {
            break;
        };
        // 找到与过短保留段紧邻的非 Waste 候选并移除最次要的一个。
        let drop_idx = cuts
            .iter()
            .enumerate()
            .filter(|(_, c)| {
                c.tier != CutTier::Waste && (c.end_ms == ks || c.start_ms == ke)
            })
            .max_by_key(|(_, c)| {
                let tier_rank = match c.tier {
                    CutTier::Waste => 0,
                    CutTier::DialogueTighten => 1,
                    CutTier::NonDialogueTrim => 2,
                    CutTier::WholeShotDelete => 3,
                };
                (tier_rank, c.end_ms.saturating_sub(c.start_ms))
            })
            .map(|(i, _)| i);
        match drop_idx {
            Some(i) => {
                cuts.remove(i);
            }
            None => break,
        }
    }
    cuts
}

fn safe_removals(
    project: &ProjectFile,
    strategy: &SpeedStrategy,
    clips: &[Window],
    review: &Review,
    voices: &[(u64, u64)],
    motions: &[Option<Motion>],
    agg_ctx: &AggressiveContext,
) -> (Vec<Removal>, Vec<String>) {
    if !strategy.is_aggressive() {
        let mut valid = Vec::new();
        for &i in &review.remove {
            let Some(item) = project.findings.get(i) else {
                continue;
            };
            let (a, b) = (item.start_ms, item.end_ms);
            if !item.safe_to_trim
                || item.in_speech
                || b <= a
                || overlaps_speech(project, a, b)
                || project
                    .audio_clips
                    .iter()
                    .any(|c| c.track_id != "a3" && overlaps(a, b, c.start_ms, c.end_ms()))
            {
                continue;
            }
            if clips.iter().zip(&review.shots).any(|(w, o)| {
                overlaps(a, b, w.start, w.end)
                    && (w.protected
                        || w.dialogue
                        || o.preserve_pause
                        || (a as i64..b as i64).contains(&o.action_ms))
            }) {
                continue;
            }
            // 主轨留白不是媒体，跨越空隙的建议只取实际画面交集。
            valid.extend(
                clips
                    .iter()
                    .filter(|w| overlaps(a, b, w.start, w.end))
                    .map(|w| (a.max(w.start), b.min(w.end))),
            );
        }
        let merged = merge_intervals(valid);
        if clips
            .iter()
            .all(|w| merged.iter().any(|&(a, b)| a <= w.start && b >= w.end))
        {
            return (vec![], vec![]);
        }
        let removals = merged
            .into_iter()
            .filter(|&(a, b)| {
                clips.iter().any(|w| overlaps(a, b, w.start, w.end))
                    && !clips.iter().any(|w| {
                        (w.start < a && a < w.start + 100) || (b < w.end && b + 100 > w.end)
                    })
            })
            .map(|(start_ms, end_ms)| Removal {
                start_ms,
                end_ms,
                reason: project
                    .findings
                    .iter()
                    .filter(|f| f.safe_to_trim && overlaps(start_ms, end_ms, f.start_ms, f.end_ms))
                    .map(|f| f.message.clone())
                    .collect::<Vec<_>>()
                    .join("、"),
            })
            .collect();
        return (removals, vec![]);
    }

    let audio_track_locked = |track_id: &str| {
        project
            .audio_tracks
            .iter()
            .any(|t| t.track_id == track_id && t.locked)
    };
    let has_dub = |a: u64, b: u64| {
        project.audio_clips.iter().any(|c| {
            c.track_id == "a2"
                && !c.muted
                && c.volume > 0.001
                && c.stem_origin.as_deref() != Some("separated")
                && overlaps(a, b, c.start_ms, c.end_ms())
        })
    };
    let has_locked_audio = |a: u64, b: u64| {
        project.audio_clips.iter().any(|c| {
            c.track_id != "a3"
                && (c.locked || audio_track_locked(&c.track_id))
                && overlaps(a, b, c.start_ms, c.end_ms())
        })
    };
    let has_overlay = |a: u64, b: u64| {
        strategy.protect_manual
            && project
                .overlays
                .iter()
                .any(|o| overlaps(a, b, o.start_ms, o.end_ms))
    };
    let has_subtitle = |a: u64, b: u64| {
        project
            .subtitles
            .iter()
            .any(|s| overlaps(a, b, s.start_ms, s.end_ms))
    };
    let has_voice = |a: u64, b: u64| voices.iter().any(|&(va, vb)| overlaps(a, b, va, vb));
    let has_speech = |a: u64, b: u64| has_voice(a, b) || has_subtitle(a, b);
    let has_audio_anchor = |a: u64, b: u64| {
        agg_ctx
            .audio_anchors
            .iter()
            .any(|&(aa, ab)| overlaps(a, b, aa, ab))
    };
    let ai_remove_map: HashMap<usize, &str> = review
        .aggressive_remove_shots
        .iter()
        .map(|item| (item.index, item.reason.trim()))
        .collect();
    let ai_trim_map: HashMap<usize, &codex_cut::AggressiveTrimShot> = review
        .aggressive_trim_shots
        .iter()
        .map(|item| (item.index, item))
        .collect();

    let mut candidates: Vec<CutCandidate> = Vec::new();

    // Tier 1: 已审核废片
    for &i in &review.remove {
        let Some(item) = project.findings.get(i) else {
            continue;
        };
        let (a, b) = (item.start_ms, item.end_ms);
        if !item.safe_to_trim
            || item.in_speech
            || b <= a
            || overlaps_speech(project, a, b)
            || has_speech(a, b)
            || has_dub(a, b)
            || has_locked_audio(a, b)
        {
            continue;
        }
        if clips.iter().zip(&review.shots).any(|(w, o)| {
            overlaps(a, b, w.start, w.end)
                && (w.protected
                    || w.dialogue
                    || o.preserve_pause
                    || (a as i64..b as i64).contains(&o.action_ms))
        }) {
            continue;
        }
        for (win_idx, w) in clips.iter().enumerate() {
            if overlaps(a, b, w.start, w.end) {
                let mut cs = a.max(w.start);
                let mut ce = b.min(w.end);
                if cs > w.start && cs - w.start < 100 {
                    if !overlaps_speech(project, w.start, cs)
                        && !has_speech(w.start, cs)
                        && !has_dub(w.start, cs)
                        && !has_locked_audio(w.start, cs)
                    {
                        cs = w.start;
                    } else {
                        continue;
                    }
                }
                if ce < w.end && w.end - ce < 100 {
                    if !overlaps_speech(project, ce, w.end)
                        && !has_speech(ce, w.end)
                        && !has_dub(ce, w.end)
                        && !has_locked_audio(ce, w.end)
                    {
                        ce = w.end;
                    } else {
                        continue;
                    }
                }
                if ce <= cs {
                    continue;
                }
                candidates.push(CutCandidate {
                    win_idx,
                    start_ms: cs,
                    end_ms: ce,
                    tier: CutTier::Waste,
                    reason: item.message.clone(),
                    ai_suggested: false,
                });
            }
        }
    }

    // Tier 2: 极克制整镜删减（AI 建议 + 本地 3A 共享护栏 + 反连续整删）
    let mut whole_delete_picks: HashMap<usize, (bool, f64, u64, String)> = HashMap::new();
    for (idx, w) in clips.iter().enumerate() {
        let Some(o) = review.shots.get(idx) else {
            continue;
        };
        let pacing = resolve_window_pacing(project, clips, idx);
        let is_first_clip = idx == 0;
        let is_last_clip = idx + 1 == clips.len();
        if (clips.len() > 1 && (is_first_clip || is_last_clip))
            || is_scene_opener(project, clips, idx)
            || pacing.preserve_scene_pause
            || w.clip.transition.is_some()
            || w.protected
            || w.dubbed
            || o.preserve_pause
            || has_dub(w.start, w.end)
            || has_locked_audio(w.start, w.end)
            || has_overlay(w.start, w.end)
            || has_audio_anchor(w.start, w.end)
            || agg_ctx.appearance_shots.contains(&idx)
        {
            continue;
        }
        let dialogue_hit = w.dialogue || has_speech(w.start, w.end);
        let action_in_window = (w.start as i64..w.end as i64).contains(&o.action_ms);
        if (strategy.protect_dialogue && dialogue_hit)
            || action_in_window
            || !is_aggressive_removable_text(&o.action, &o.emotion)
        {
            continue;
        }
        let dur = w.end.saturating_sub(w.start);
        let motion = motions.get(idx).and_then(|m| m.as_ref());
        let mean_str = motion.map_or(0.0, |m| m.mean_strength);

        if let Some(&reason) = ai_remove_map.get(&idx) {
            if motion.is_none_or(|m| m.strength < 0.40) {
                whole_delete_picks.insert(
                    idx,
                    (true, mean_str, dur, format!("激进删镜：{reason}")),
                );
                continue;
            }
        }
        if let Some(m) = motion {
            let static_dead = m.strength < 0.06 && m.mean_strength < 0.03 && dur >= 1500;
            let dragging_filler = is_dragging_text(&o.action)
                && m.strength < 0.14
                && m.mean_strength < 0.06
                && dur >= 2200;
            if static_dead || dragging_filler {
                whole_delete_picks.insert(
                    idx,
                    (
                        false,
                        m.mean_strength,
                        dur,
                        "激进删镜：低运动无对白拖沓镜头".into(),
                    ),
                );
            }
        }
    }
    // 反连续整删护栏：相邻两镜同时命中时，仅保留更拖沓者，另一镜降级走 Tier 4 晚进早出。
    let mut picked_indices: Vec<usize> = whole_delete_picks.keys().copied().collect();
    picked_indices.sort_unstable();
    let mut final_whole_deletes: HashSet<usize> = HashSet::new();
    let mut i = 0;
    while i < picked_indices.len() {
        let mut run_end = i;
        while run_end + 1 < picked_indices.len()
            && picked_indices[run_end + 1] == picked_indices[run_end] + 1
        {
            run_end += 1;
        }
        if run_end == i {
            final_whole_deletes.insert(picked_indices[i]);
        } else {
            // 在连续选中段内按隔位贪心保留得分最高（AI 优先 > 低平均运动 > 更长时长）的镜头。
            let mut run: Vec<usize> = picked_indices[i..=run_end].to_vec();
            run.sort_by(|a, b| {
                let pa = &whole_delete_picks[a];
                let pb = &whole_delete_picks[b];
                pb.0.cmp(&pa.0)
                    .then_with(|| pa.1.total_cmp(&pb.1))
                    .then_with(|| pb.2.cmp(&pa.2))
                    .then_with(|| a.cmp(b))
            });
            for cand_idx in run {
                let adj = (cand_idx > 0 && final_whole_deletes.contains(&(cand_idx - 1)))
                    || final_whole_deletes.contains(&(cand_idx + 1));
                if !adj {
                    final_whole_deletes.insert(cand_idx);
                }
            }
        }
        i = run_end + 1;
    }
    for idx in &final_whole_deletes {
        let w = &clips[*idx];
        let (ai_suggested, _, _, ref reason) = whole_delete_picks[idx];
        candidates.push(CutCandidate {
            win_idx: *idx,
            start_ms: w.start,
            end_ms: w.end,
            tier: CutTier::WholeShotDelete,
            reason: reason.clone(),
            ai_suggested,
        });
    }

    // Tier 3 (对白镜首尾气口 + 严格防跳切镜内冷场) & Tier 4 (非对白长镜头景别感知 + 视觉曲线选核)
    let mut consecutive_short_non_dialogue = 0usize;
    for (idx, w) in clips.iter().enumerate() {
        if final_whole_deletes.contains(&idx) {
            continue;
        }
        let Some(o) = review.shots.get(idx) else {
            continue;
        };
        if w.protected
            || w.dubbed
            || o.preserve_pause
            || has_dub(w.start, w.end)
            || has_locked_audio(w.start, w.end)
        {
            continue;
        }
        let pacing = resolve_window_pacing(project, clips, idx);
        let effect_spans = protected_effect_spans(w);
        let dur = w.end.saturating_sub(w.start);
        let is_last_clip = idx + 1 == clips.len();
        let action_in_window = (w.start as i64..w.end as i64).contains(&o.action_ms);
        let tl_motion = motions
            .get(idx)
            .and_then(|m| m.as_ref())
            .map(|m| motion_on_timeline(w, m));
        let mut speech_spans = merge_intervals(
            voices
                .iter()
                .copied()
                .chain(project.subtitles.iter().map(|s| (s.start_ms, s.end_ms)))
                .filter(|&(a, b)| overlaps(a, b, w.start, w.end))
                .map(|(a, b)| (a.max(w.start), b.min(w.end)))
                .collect(),
        );
        let dialogue_hit = !speech_spans.is_empty();

        if dialogue_hit {
            consecutive_short_non_dialogue = 0;
            // Tier 3: 对白窗口首尾气口 + 严格防跳切镜内冷场压实
            let mut keep_start = speech_spans[0]
                .0
                .saturating_sub(pacing.head_pad_ms)
                .max(w.start);
            let mut keep_end = speech_spans
                .last()
                .unwrap()
                .1
                .saturating_add(pacing.tail_pad_ms)
                .min(w.end);
            if action_in_window {
                let act = o.action_ms as u64;
                keep_start = keep_start.min(act.saturating_sub(120).max(w.start));
                keep_end = keep_end.max(act.saturating_add(120).min(w.end));
            }
            if let Some(m) = tl_motion.as_ref() {
                // 仅保护显著高于本镜基线运动的突发性强动作峰值（拔剑/拍案/推门等），
                // 避免常规推拉镜、走位或起立导致整镜首尾留白完全无法压实。
                let is_burst = m.strength >= 0.35
                    && (m.mean_strength <= 0.01 || m.strength >= m.mean_strength * 2.2);
                if is_burst {
                    if let Some(pk) = m.peak_ms {
                        keep_start = keep_start.min(pk.saturating_sub(250).max(w.start));
                        keep_end = keep_end.max(pk.saturating_add(250).min(w.end));
                    } else if let (Some(a_s), Some(a_e)) = (
                        m.active_start_ms.or(m.onset_ms),
                        m.active_end_ms.or(m.end_ms),
                    ) {
                        if a_e.saturating_sub(a_s) <= dur * 60 / 100 {
                            keep_start = keep_start.min(a_s.saturating_sub(150).max(w.start));
                            keep_end = keep_end.max(a_e.saturating_add(150).min(w.end));
                        }
                    }
                }
            }
            for &(aa, ab) in agg_ctx.audio_anchors.iter().chain(effect_spans.iter()) {
                if overlaps(aa, ab, w.start, w.end) {
                    keep_start = keep_start.min(aa.max(w.start).saturating_sub(120).max(w.start));
                    keep_end = keep_end.max(ab.min(w.end).saturating_add(120).min(w.end));
                }
            }
            if strategy.protect_manual {
                for ov in &project.overlays {
                    if overlaps(ov.start_ms, ov.end_ms, w.start, w.end) {
                        keep_start = keep_start.min(ov.start_ms.max(w.start));
                        keep_end = keep_end.max(ov.end_ms.min(w.end));
                    }
                }
            }
            let is_head_bleed_only = speech_spans.len() == 1
                && speech_spans[0].0 == w.start
                && speech_spans[0].1.saturating_sub(w.start) <= 350
                && dur >= 1500;
            let min_survive = if is_head_bleed_only {
                ((1100.0 * pacing.core_scale).round() as u64)
                    .clamp(900, 1400)
                    .min(dur)
            } else {
                550_u64.min(dur)
            };
            if keep_end.saturating_sub(keep_start) < min_survive {
                let need = min_survive - keep_end.saturating_sub(keep_start);
                let add_r = need.min(w.end.saturating_sub(keep_end));
                keep_end = keep_end.saturating_add(add_r);
                let rem = min_survive.saturating_sub(keep_end.saturating_sub(keep_start));
                keep_start = keep_start.saturating_sub(rem).max(w.start);
            }
            let min_trim = pacing.min_dialogue_trim_ms;
            if !pacing.preserve_scene_pause
                && keep_start.saturating_sub(w.start) >= min_trim
                && !has_speech(w.start, keep_start)
            {
                if let Some((cs, ce)) = snap_cut_to_quiet_boundary(
                    w.start,
                    keep_start,
                    false,
                    true,
                    true,
                    &agg_ctx.energy_bins,
                ) {
                    if ce.saturating_sub(cs) >= min_trim.saturating_sub(20).max(180)
                        && !has_speech(cs, ce)
                    {
                        candidates.push(CutCandidate {
                            win_idx: idx,
                            start_ms: cs,
                            end_ms: ce,
                            tier: CutTier::DialogueTighten,
                            reason: "激进精剪：压实镜首无声留白".into(),
                            ai_suggested: false,
                        });
                    }
                }
            }
            if !pacing.preserve_scene_pause
                && !is_last_clip
                && w.end.saturating_sub(keep_end) >= min_trim
                && !has_speech(keep_end, w.end)
            {
                if let Some((cs, ce)) = snap_cut_to_quiet_boundary(
                    keep_end,
                    w.end,
                    true,
                    false,
                    true,
                    &agg_ctx.energy_bins,
                ) {
                    if ce.saturating_sub(cs) >= min_trim.saturating_sub(20).max(180)
                        && !has_speech(cs, ce)
                    {
                        candidates.push(CutCandidate {
                            win_idx: idx,
                            start_ms: cs,
                            end_ms: ce,
                            tier: CutTier::DialogueTighten,
                            reason: if pacing.scene_exit_breath {
                                "激进精剪：压实换场前镜尾留白".into()
                            } else {
                                "激进精剪：压实镜尾无声留白".into()
                            },
                            ai_suggested: false,
                        });
                    }
                }
            }
            // 严格防跳切镜内句间长冷场裁剪：非 Calm 且非剧本留白 + 静止冷场
            if dur >= 2400
                && speech_spans.len() >= 2
                && pacing.mood != SceneMoodPace::Calm
                && !pacing.preserve_scene_pause
            {
                for pair in speech_spans.windows(2) {
                    let prev_end = pair[0].1;
                    let next_start = pair[1].0;
                    let is_head_bleed_gap =
                        pair[0].0 == w.start && prev_end.saturating_sub(w.start) <= 350;
                    let min_gap = if is_head_bleed_gap {
                        1100
                    } else if pacing.mood == SceneMoodPace::Fast {
                        1400
                    } else {
                        1550
                    };
                    if next_start.saturating_sub(prev_end) < min_gap {
                        continue;
                    }
                    let raw_s = prev_end
                        .saturating_add(if is_head_bleed_gap { 200 } else { 250 })
                        .max(w.start.saturating_add(550));
                    let raw_e =
                        next_start.saturating_sub(if is_head_bleed_gap { 180 } else { 200 });
                    let min_raw = if is_head_bleed_gap { 380 } else { 550 };
                    if raw_e.saturating_sub(raw_s) < min_raw {
                        continue;
                    }
                    let gap_is_static = match tl_motion.as_ref().and_then(|m| {
                        m.range_stats(
                            raw_s.saturating_sub(w.start),
                            raw_e.saturating_sub(w.start),
                        )
                    }) {
                        Some((max_m, mean_m)) => max_m < 0.11 && mean_m < 0.075,
                        None => tl_motion
                            .as_ref()
                            .is_none_or(|m| m.mean_strength < 0.06 && m.strength < 0.12),
                    };
                    if !gap_is_static {
                        continue;
                    }
                    let hits_action = action_in_window && {
                        let act = o.action_ms as u64;
                        overlaps(raw_s, raw_e, act.saturating_sub(150), act.saturating_add(150))
                    };
                    let hits_peak = tl_motion.as_ref().is_some_and(|m| {
                        m.strength >= 0.28
                            && m.peak_ms.is_some_and(|p| {
                                overlaps(raw_s, raw_e, p.saturating_sub(150), p.saturating_add(150))
                            })
                    });
                    let hits_effect = effect_spans
                        .iter()
                        .any(|&(ea, eb)| overlaps(raw_s, raw_e, ea, eb));
                    if hits_action
                        || hits_peak
                        || hits_effect
                        || has_audio_anchor(raw_s, raw_e)
                        || has_overlay(raw_s, raw_e)
                        || has_speech(raw_s, raw_e)
                    {
                        continue;
                    }
                    if let Some((cs, ce)) = snap_cut_to_quiet_boundary(
                        raw_s,
                        raw_e,
                        true,
                        true,
                        true,
                        &agg_ctx.energy_bins,
                    ) {
                        let min_snapped = if is_head_bleed_gap { 350 } else { 500 };
                        if ce.saturating_sub(cs) >= min_snapped && !has_speech(cs, ce) {
                            candidates.push(CutCandidate {
                                win_idx: idx,
                                start_ms: cs,
                                end_ms: ce,
                                tier: CutTier::DialogueTighten,
                                reason: "激进精剪：压缩静止句间冷场".into(),
                                ai_suggested: false,
                            });
                        }
                    }
                }
            }
            speech_spans.clear();
        } else if dur >= 1600 && !has_overlay(w.start, w.end) && !pacing.preserve_scene_pause {
            // Tier 4: 非对白长镜头（景别感知时长 + 100ms 运动曲线滑窗选核 + 防机械碎切）
            let removable_text = is_aggressive_removable_text(&o.action, &o.emotion);
            let scene_open = is_scene_opener(project, clips, idx);
            let framing_pair = framing_target_ms(w);
            let (raw_target, raw_min) = if let Some((ft, fm)) = framing_pair {
                if !removable_text {
                    (ft.max(2000), fm.max(1600))
                } else if is_dragging_text(&o.action) && !scene_open {
                    (ft.min(1250), fm.min(950))
                } else if scene_open {
                    (ft.max(1550), fm.max(1200))
                } else {
                    (ft, fm)
                }
            } else if is_dragging_text(&o.action) && removable_text && !scene_open {
                (1100_u64, 900_u64)
            } else if scene_open {
                (1550_u64, 1200_u64)
            } else if !removable_text {
                (2000_u64, 1800_u64)
            } else {
                (1500_u64, 1200_u64)
            };
            let target_core_ms = ((raw_target as f64 * pacing.core_scale).round() as u64).clamp(850, 2800);
            let mut min_keep = ((raw_min as f64 * pacing.core_scale).round() as u64)
                .clamp(850, 2400)
                .min(dur);
            if consecutive_short_non_dialogue >= 3 {
                min_keep = min_keep.max(1500).min(dur);
            }

            let mut core: Option<(u64, u64)> = None;
            let mut ai_suggested = false;
            let mut extend = |s: u64, e: u64| {
                let cs = s.clamp(w.start, w.end);
                let ce = e.clamp(w.start, w.end);
                if ce > cs {
                    core = Some(match core {
                        Some((ps, pe)) => (ps.min(cs), pe.max(ce)),
                        None => (cs, ce),
                    });
                }
            };
            if let Some(trim) = ai_trim_map.get(&idx) {
                extend(trim.keep_start_ms, trim.keep_end_ms);
                ai_suggested = true;
            }
            if action_in_window {
                let act = o.action_ms as u64;
                extend(act.saturating_sub(350), act.saturating_add(450));
            }
            if let Some(m) = tl_motion.as_ref().filter(|m| m.strength >= 0.14) {
                let act_th = (m.mean_strength as f32 * 0.65).max(0.08);
                let max_localized = target_core_ms.max(dur * 70 / 100);
                if let Some((act_h, act_t)) = m.dead_edges(dur, act_th) {
                    if act_t > act_h && act_t.saturating_sub(act_h) <= max_localized {
                        extend(
                            w.start.saturating_add(act_h).saturating_sub(150),
                            w.start.saturating_add(act_t).saturating_add(180),
                        );
                    }
                } else if let (Some(a_s), Some(a_e)) = (
                    m.active_start_ms.or(m.onset_ms),
                    m.active_end_ms.or(m.end_ms),
                ) {
                    if a_e > a_s && a_e.saturating_sub(a_s) <= max_localized {
                        extend(a_s.saturating_sub(180), a_e.saturating_add(220));
                    }
                } else if let Some(pk) = m.peak_ms {
                    extend(pk.saturating_sub(400), pk.saturating_add(400));
                }
            }
            for &(aa, ab) in agg_ctx.audio_anchors.iter().chain(effect_spans.iter()) {
                if overlaps(aa, ab, w.start, w.end) {
                    extend(aa.max(w.start).saturating_sub(150), ab.min(w.end).saturating_add(150));
                }
            }
            if strategy.protect_manual {
                for ov in &project.overlays {
                    if overlaps(ov.start_ms, ov.end_ms, w.start, w.end) {
                        extend(ov.start_ms, ov.end_ms);
                    }
                }
            }
            if agg_ctx.appearance_shots.contains(&idx) {
                let target_len = 1800_u64.min(dur);
                let mid = w.start + dur / 2;
                let s = mid.saturating_sub(target_len / 2).max(w.start);
                extend(s, (s + target_len).min(w.end));
            }

            let mut used_visual_core = false;
            if core.is_none() {
                let min_dur_for_trim = if !removable_text {
                    target_core_ms.saturating_add(800)
                } else {
                    target_core_ms.saturating_add(400)
                };
                if dur >= min_dur_for_trim {
                    if let Some((vs, ve)) = tl_motion
                        .as_ref()
                        .and_then(|m| m.find_best_visual_core(dur, target_core_ms))
                    {
                        core = Some((w.start.saturating_add(vs), w.start.saturating_add(ve)));
                        used_visual_core = true;
                    } else {
                        let slack = dur - target_core_ms;
                        let head_skip = (slack * 20 / 100).min(400);
                        let cs = w.start + head_skip;
                        let ce = (cs + target_core_ms).min(w.end);
                        core = Some((cs, ce));
                    }
                }
            }

            let mut kept_dur = dur;
            if let Some((mut core_s, mut core_e)) = core {
                if core_e.saturating_sub(core_s) < min_keep {
                    let need = min_keep - core_e.saturating_sub(core_s);
                    let add_left = (need / 2).min(core_s.saturating_sub(w.start));
                    core_s -= add_left;
                    let add_right = (need - add_left).min(w.end.saturating_sub(core_e));
                    core_e += add_right;
                    let rem = min_keep.saturating_sub(core_e.saturating_sub(core_s));
                    core_s = core_s.saturating_sub(rem).max(w.start);
                }
                let head_reason = if ai_suggested {
                    format!(
                        "激进精剪：无声镜晚进裁头（{}）",
                        ai_trim_map[&idx].reason.trim()
                    )
                } else if used_visual_core {
                    "激进精剪：按运动曲线裁头保留核心动作".into()
                } else {
                    "激进精剪：无声镜晚进裁头".into()
                };
                let tail_reason = if ai_suggested {
                    format!(
                        "激进精剪：无声镜早出裁尾（{}）",
                        ai_trim_map[&idx].reason.trim()
                    )
                } else if used_visual_core {
                    "激进精剪：按运动曲线裁尾保留核心动作".into()
                } else {
                    "激进精剪：无声镜早出裁尾".into()
                };
                let mut trimmed_ms = 0_u64;
                if core_s.saturating_sub(w.start) >= 300 && !has_speech(w.start, core_s) {
                    if let Some((cs, ce)) = snap_cut_to_quiet_boundary(
                        w.start,
                        core_s,
                        false,
                        true,
                        false,
                        &agg_ctx.energy_bins,
                    ) {
                        if ce.saturating_sub(cs) >= 250 && !has_speech(cs, ce) {
                            trimmed_ms = trimmed_ms.saturating_add(ce.saturating_sub(cs));
                            candidates.push(CutCandidate {
                                win_idx: idx,
                                start_ms: cs,
                                end_ms: ce,
                                tier: CutTier::NonDialogueTrim,
                                reason: head_reason,
                                ai_suggested,
                            });
                        }
                    }
                }
                if !is_last_clip
                    && w.end.saturating_sub(core_e) >= 300
                    && !has_speech(core_e, w.end)
                {
                    if let Some((cs, ce)) = snap_cut_to_quiet_boundary(
                        core_e,
                        w.end,
                        true,
                        false,
                        false,
                        &agg_ctx.energy_bins,
                    ) {
                        if ce.saturating_sub(cs) >= 250 && !has_speech(cs, ce) {
                            trimmed_ms = trimmed_ms.saturating_add(ce.saturating_sub(cs));
                            candidates.push(CutCandidate {
                                win_idx: idx,
                                start_ms: cs,
                                end_ms: ce,
                                tier: CutTier::NonDialogueTrim,
                                reason: tail_reason,
                                ai_suggested,
                            });
                        }
                    }
                }
                kept_dur = dur.saturating_sub(trimmed_ms);
            }
            if kept_dur <= 1150 {
                consecutive_short_non_dialogue += 1;
            } else {
                consecutive_short_non_dialogue = 0;
            }
        } else {
            consecutive_short_non_dialogue = 0;
        }
    }

    // 逐镜防闪帧校验与边缘残片吸附（严禁把声学退让保护下来的活跃声音边又吸回镜首/镜尾）
    let mut by_window: HashMap<usize, Vec<CutCandidate>> = HashMap::new();
    for c in candidates {
        by_window.entry(c.win_idx).or_default().push(c);
    }
    let mut sanitized: Vec<CutCandidate> = Vec::new();
    for (win_idx, list) in by_window {
        let w = &clips[win_idx];
        let is_last_clip = win_idx + 1 == clips.len();
        let dialogue_hit = w.dialogue || has_speech(w.start, w.end);
        let eff_spans = protected_effect_spans(w);
        let guarded = enforce_window_anti_flash(
            w,
            is_last_clip,
            dialogue_hit,
            |a, b| {
                has_speech(a, b)
                    || has_audio_anchor(a, b)
                    || has_overlay(a, b)
                    || eff_spans.iter().any(|&(es, ee)| overlaps(a, b, es, ee))
                    || agg_ctx.energy_bins.iter().any(|bin| {
                        bin.at_ms < b
                            && bin.at_ms.saturating_add(50) > a
                            && if dialogue_hit {
                                bin_is_vocal_tail(bin)
                            } else {
                                bin_is_active(bin)
                            }
                    })
            },
            list,
        );
        sanitized.extend(guarded);
    }

    // 45% 总删减预算上限（Waste 不占预算，优先保住 DialogueTighten > NonDialogueTrim > WholeShotDelete）
    let mut warnings = Vec::new();
    let total_ms: u64 = clips.iter().map(|w| w.end.saturating_sub(w.start)).sum();
    if total_ms >= 6000 {
        let budget_ms = total_ms * 45 / 100;
        let calc_non_waste = |items: &[CutCandidate]| -> u64 {
            let spans = merge_intervals(
                items
                    .iter()
                    .filter(|c| c.tier != CutTier::Waste)
                    .map(|c| (c.start_ms, c.end_ms))
                    .collect(),
            );
            spans.into_iter().map(|(a, b)| b.saturating_sub(a)).sum()
        };
        if calc_non_waste(&sanitized) > budget_ms {
            let mut order: Vec<usize> = sanitized
                .iter()
                .enumerate()
                .filter(|(_, c)| c.tier == CutTier::WholeShotDelete)
                .map(|(i, _)| i)
                .collect();
            order.sort_by(|&a, &b| {
                let ca = &sanitized[a];
                let cb = &sanitized[b];
                ca.ai_suggested
                    .cmp(&cb.ai_suggested)
                    .then_with(|| cb.end_ms.saturating_sub(cb.start_ms).cmp(&ca.end_ms.saturating_sub(ca.start_ms)))
            });
            let mut dropped = HashSet::new();
            for i in order {
                if calc_non_waste(
                    &sanitized
                        .iter()
                        .enumerate()
                        .filter(|(idx, _)| !dropped.contains(idx))
                        .map(|(_, c)| c.clone())
                        .collect::<Vec<_>>(),
                ) <= budget_ms
                {
                    break;
                }
                dropped.insert(i);
            }
            if !dropped.is_empty() {
                sanitized = sanitized
                    .into_iter()
                    .enumerate()
                    .filter(|(idx, _)| !dropped.contains(idx))
                    .map(|(_, c)| c)
                    .collect();
            }
            if calc_non_waste(&sanitized) > budget_ms {
                let mut trim_order: Vec<usize> = sanitized
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| c.tier == CutTier::NonDialogueTrim)
                    .map(|(i, _)| i)
                    .collect();
                trim_order.sort_by_key(|&i| sanitized[i].end_ms.saturating_sub(sanitized[i].start_ms));
                let mut dropped_t = HashSet::new();
                for i in trim_order {
                    if calc_non_waste(
                        &sanitized
                            .iter()
                            .enumerate()
                            .filter(|(idx, _)| !dropped_t.contains(idx))
                            .map(|(_, c)| c.clone())
                            .collect::<Vec<_>>(),
                    ) <= budget_ms
                    {
                        break;
                    }
                    dropped_t.insert(i);
                }
                if !dropped_t.is_empty() {
                    sanitized = sanitized
                        .into_iter()
                        .enumerate()
                        .filter(|(idx, _)| !dropped_t.contains(idx))
                        .map(|(_, c)| c)
                        .collect();
                }
            }
            warnings.push(
                "激进删减已触发 45% 叙事完整度保护上限，优先保留对白压实与首尾修剪".into(),
            );
        }
    }

    let mut clamped = Vec::new();
    for c in &sanitized {
        for w in clips.iter().filter(|w| overlaps(c.start_ms, c.end_ms, w.start, w.end)) {
            let ca = c.start_ms.max(w.start);
            let cb = c.end_ms.min(w.end);
            if cb > ca {
                clamped.push((ca, cb, c.reason.clone()));
            }
        }
    }
    let mut merged = merge_intervals(clamped.iter().map(|&(a, b, _)| (a, b)).collect());
    merged.retain(|&(a, b)| clips.iter().any(|w| overlaps(a, b, w.start, w.end)));
    if !clips.is_empty()
        && clips
            .iter()
            .all(|w| merged.iter().any(|&(a, b)| a <= w.start && b >= w.end))
    {
        // 至少保留第一个主画面镜头，防止激进删减清空整条时间线。
        let keep = (clips[0].start, clips[0].end);
        let mut adjusted = Vec::new();
        for (a, b) in merged {
            if !overlaps(a, b, keep.0, keep.1) {
                adjusted.push((a, b));
            } else {
                if a < keep.0 {
                    adjusted.push((a, keep.0));
                }
                if b > keep.1 {
                    adjusted.push((keep.1, b));
                }
            }
        }
        merged = adjusted;
        warnings.push("激进模式已保留至少 1 个主画面镜头".into());
    }
    // 兜底守卫：剔除任何会在窗口内遗留 < 40ms 碎片的移除段，防止下游 join_unchanged 报 400。
    for _ in 0..8 {
        let mut stub: Option<(u64, u64, u64, u64)> = None;
        'scan: for w in clips {
            let mut pos = w.start;
            for &(a, b) in &merged {
                if !overlaps(a, b, w.start, w.end) {
                    continue;
                }
                let ca = a.max(w.start);
                if ca > pos && ca - pos < 40 {
                    stub = Some((w.start, w.end, pos, ca));
                    break 'scan;
                }
                pos = pos.max(b.min(w.end));
            }
            if w.end > pos && w.end - pos < 40 {
                stub = Some((w.start, w.end, pos, w.end));
                break 'scan;
            }
        }
        let Some((ws, we, ss, se)) = stub else {
            break;
        };
        let mut next = Vec::with_capacity(merged.len());
        let mut changed = false;
        for (a, b) in merged {
            if overlaps(a, b, ws, we) && (a.max(ws) == se || b.min(we) == ss) {
                changed = true;
                if a < ws {
                    next.push((a, ws));
                }
                if b > we {
                    next.push((we, b));
                }
            } else {
                next.push((a, b));
            }
        }
        merged = next;
        if !changed {
            break;
        }
    }
    let removals = merged
        .into_iter()
        .map(|(start_ms, end_ms)| {
            let mut reasons = Vec::new();
            for (ca, cb, reason) in &clamped {
                if overlaps(start_ms, end_ms, *ca, *cb)
                    && !reason.is_empty()
                    && !reasons.contains(reason)
                {
                    reasons.push(reason.clone());
                }
            }
            Removal {
                start_ms,
                end_ms,
                reason: reasons.join("、"),
            }
        })
        .collect();
    (removals, warnings)
}

fn kept_windows(windows: &[Window], cuts: &[Removal]) -> Vec<(usize, Window)> {
    let mut kept = Vec::new();
    for (index, w) in windows.iter().enumerate() {
        let mut pos = w.start;
        for cut in cuts
            .iter()
            .filter(|c| overlaps(c.start_ms, c.end_ms, w.start, w.end))
        {
            if cut.start_ms > pos {
                kept.push((
                    index,
                    Window {
                        start: pos,
                        end: cut.start_ms,
                        ..w.clone()
                    },
                ));
            }
            pos = pos.max(cut.end_ms);
        }
        if pos < w.end {
            kept.push((
                index,
                Window {
                    start: pos,
                    ..w.clone()
                },
            ));
        }
    }
    kept
}

fn music_beats(project: &ProjectFile, tools: &FfmpegTools) -> Vec<u64> {
    use super::rhythm::{detect_pcm_onsets, fit_comb_tempo_candidates};
    if super::beat_evidence::has_grid(project){
        return super::beat_evidence::project(project,None).map(|g|g.safe.into_iter().collect()).unwrap_or_default()
    }
    let (mute,gain,locked)=super::model::effective_audio_track_export_state(project,"a3");
    if mute||gain<=0.001||locked{return vec![]}
    let mut beats = Vec::new();
    let bgm: Vec<_> = project
        .audio_clips
        .iter()
        .filter(|c| c.track_id == "a3" && !c.muted && c.volume > 0.)
        .collect();
    for clip in &bgm {
        if bgm.iter().any(|b| {
            b.clip_id != clip.clip_id
                && overlaps(clip.start_ms, clip.end_ms(), b.start_ms, b.end_ms())
        }) {
            continue;
        }
        let mut offset = 0;
        while offset < clip.effective_source_duration_ms() {
            let span = (clip.effective_source_duration_ms() - offset).min(30_000);
            let samples = super::automix::decode_clip_pcm_16k(
                tools,
                Path::new(&clip.path),
                clip.source_in_ms + offset,
                span,
            );
            let onsets = detect_pcm_onsets(&samples, 16000);
            let candidates=fit_comb_tempo_candidates(&onsets, 60., 180., 6);
            if onsets.len() >= 4 && !super::beat_evidence::ambiguous(&candidates)
                && candidates.first().is_some_and(|t|t.confidence>=0.68)
            {
                beats.extend(
                    onsets
                        .into_iter()
                        .map(|t| {
                            clip.start_ms
                                + ((offset as f64 + t * 1000.) / clip.speed.max(0.25)).round()
                                    as u64
                        })
                        .filter(|&t| t < clip.end_ms()),
                );
            }
            offset += span;
        }
    }
    let protected=super::draft::speech_protected_spans(project);
    beats.retain(|t|!super::beat_evidence::blocked(project,&protected,*t));
    beats.sort_unstable();
    beats.dedup();
    beats
}

pub(super) fn verify_media(project: &ProjectFile) -> Result<(), EditorError> {
    let track = project
        .primary_video_track()
        .ok_or_else(|| EditorError::invalid_input("工程缺少视频主轨"))?;
    let mut seen = HashSet::new();
    for clip in &track.clips {
        if !seen.insert(&clip.media_id) {
            continue;
        }
        let asset = project
            .find_media(&clip.media_id)
            .ok_or_else(|| EditorError::invalid_input("请重新关联主轨素材"))?;
        let hash=super::media_index::identity(project,asset)?;
        if hash != asset.sha256_prefix {
            return Err(EditorError::invalid_input(
                "主轨素材内容已变更，请重新导入后精剪",
            ));
        }
    }
    Ok(())
}

fn build_plan(
    project: &mut ProjectFile,
    tools: &FfmpegTools,
    strategy: &SpeedStrategy,
    windows: &[Window],
    samples: &mut MotionSamples,
    review: Review,
    voices: &[(u64, u64)],
    raw_motions: &[Option<Motion>],
    agg_ctx: &AggressiveContext,
    dir: &Path,
) -> Result<SmartPlan, EditorError> {
    let (mut cuts, cut_warnings) = safe_removals(
        project,
        strategy,
        windows,
        &review,
        voices,
        raw_motions,
        agg_ctx,
    );
    let margin=if strategy.boundary_policy=="compact"{60}else{180};
    let analyzed=project.last_analysis.as_ref().and_then(|v|v.speech_spans.as_deref()).unwrap_or_default();
    cuts.retain(|cut|strategy.boundary_policy!="manual"&&
        !windows.iter().any(|w|w.protected&&overlaps(cut.start_ms,cut.end_ms,w.start,w.end))&&
        !project.findings.iter().any(|f|f.in_speech&&overlaps(cut.start_ms,cut.end_ms,f.start_ms,f.end_ms))&&
        !voices.iter().chain(analyzed.iter()).any(|&(s,e)|overlaps(cut.start_ms,cut.end_ms,s.saturating_sub(margin),e.saturating_add(margin))));
    let parts = kept_windows(windows, &cuts);
    if parts.is_empty() {
        return Err(EditorError::invalid_input(
            "精剪无法保留足够画面，请检查镜头范围",
        ));
    }
    let mut normalized = strategy.clone();
    normalized.exclude_clip_ids.clear(); // 已按原 clip_id 标记保护，同一片段的不同镜头使用各自编号。
    let mut shots = Vec::new();
    let mut indices = Vec::new();
    let mut previous = 0;
    let mut warnings = cut_warnings;
    for (n, (index, w)) in parts.iter().enumerate() {
        let asset = project.find_media(&w.clip.media_id).unwrap();
        let advice = &review.shots[*index];
        let start = w.source_at(w.start);
        let length = w.source_at(w.end) - start;
        let mut protected = w.protected || advice.preserve_pause || w.dubbed || length < 100;
        let motion = if protected || !w.needs_motion(strategy) {
            Motion::default()
        } else {
            let evidence = w.motion(samples, |at, len| {
                speed_media::motion(tools, asset, at, len).ok()
            });
            match evidence {
                Some(m) => m,
                None => {
                    protected = true;
                    warnings.push(format!("镜头 {} 的运动证据不足，保留原速", index + 1));
                    Motion::default()
                }
            }
        };
        let removed = cuts
            .iter()
            .map(|c| {
                c.end_ms
                    .min(w.start)
                    .saturating_sub(c.start_ms.max(previous))
            })
            .sum::<u64>();
        let gap = (w.start - previous).saturating_sub(removed);
        let manual = w.clip.speed != 1.;
        let trimmed_by_polish = cuts.iter().any(|c| {
            overlaps(
                c.start_ms,
                c.end_ms,
                windows[*index].start,
                windows[*index].end,
            )
        });
        let shot = SpeedShot {
            clip_id: format!("shot-{n}"),
            duration_ms: w.end - w.start,
            text: advice.action.clone(),
            emotion: advice.emotion.clone(),
            suggested_preset: advice.preset.clone(),
            dialogue: w.dialogue,
            protected,
            fps: asset.fps * w.clip.speed,
            action_ms: u64::try_from(advice.action_ms)
                .ok()
                .filter(|&t| t >= w.start && t < w.end)
                .map(|t| t - w.start),
            trimmed_by_polish,
            motion: if manual {
                let speed = w.clip.speed.max(0.25);
                let rel = |t: u64| (t as f64 / speed).round() as u64;
                let profile = if motion.profile.is_empty() {
                    Vec::new()
                } else {
                    let dur_ms = w.end.saturating_sub(w.start);
                    let n_bins = dur_ms.div_ceil(100).max(1) as usize;
                    let mut out = vec![0.0_f32; n_bins];
                    for (i, &val) in motion.profile.iter().enumerate() {
                        let tl_ms = ((i as u64 * 100) as f64 / speed).round() as u64;
                        let bin = ((tl_ms / 100) as usize).min(n_bins - 1);
                        if val > out[bin] {
                            out[bin] = val;
                        }
                    }
                    out
                };
                Motion {
                    onset_ms: motion.onset_ms.map(rel),
                    peak_ms: motion.peak_ms.map(rel),
                    end_ms: motion.end_ms.map(rel),
                    strength: motion.strength,
                    active_start_ms: motion.active_start_ms.map(rel),
                    active_end_ms: motion.active_end_ms.map(rel),
                    mean_strength: motion.mean_strength,
                    profile,
                }
            } else {
                motion
            },
        };
        if gap > 0 {
            shots.push(SpeedShot {
                clip_id: format!("gap-{n}"),
                duration_ms: gap,
                protected: true,
                ..shot.clone()
            });
        }
        indices.push(shots.len());
        shots.push(shot);
        previous = w.end;
    }
    let beats = if strategy.mode == "beat" || strategy.preset == "beat" {
        music_beats(project, tools)
    } else {
        vec![]
    };
    let plan = plan_speeds_for_frame(
        &shots,
        &normalized,
        &beats,
        project.fps,
        project.width,
        project.height,
    )?;
    warnings.extend(plan.warnings);
    let mut decisions = Vec::new();
    for ((index, w), n) in parts.iter().zip(indices) {
        let choice = &plan.decisions[n];
        let advice = &review.shots[*index];
        let asset = project.find_media(&w.clip.media_id).unwrap();
        let points: Vec<_> = choice
            .points
            .iter()
            .map(|&(t, v)| {
                (
                    w.source_at(w.start + t) - w.source_at(w.start),
                    v * w.clip.speed,
                )
            })
            .collect();
        if points.iter().any(|&(_, s)| !(0.25..=4.).contains(&s))
            || points.windows(2).any(|p| p[0].0 >= p[1].0)
        {
            return Err(EditorError::invalid_input(
                "当前手动速度与拟用曲线叠加后超限，请保护手动调速或降低强度",
            ));
        }
        let interpolated = strategy.interpolate
            && points
                .iter()
                .any(|&(_, s)| s < 1. && asset.fps * s < project.fps - 0.01);
        let curve = points.windows(2).any(|p| (p[0].1 - p[1].1).abs() > 1e-7);
        let rendered_media_id = if curve || interpolated {
            let rendered = speed_media::render_curve(
                tools,
                asset,
                w.source_at(w.start),
                &points,
                choice.duration_ms,
                project.fps,
                strategy.interpolate,
                dir,
            )?;
            let id = rendered.media_id.clone();
            project.source_media.push(rendered);
            Some(id)
        } else {
            None
        };
        decisions.push(SmartDecision {
            clip_id: w.clip.clip_id.clone(),
            start_ms: w.start,
            end_ms: w.end,
            duration_ms: choice.duration_ms,
            preset: choice.preset.clone(),
            points,
            interpolated,
            rendered_media_id,
            emotion: advice.emotion.clone(),
            action: advice.action.clone(),
            reason: format!(
                "{}。{}",
                advice.reason.trim_end_matches('。'),
                choice.reason
            ),
        });
    }
    if project
        .audio_clips
        .iter()
        .any(|a| a.track_id == "a3" && a.end_ms() > plan.duration_ms)
    {
        warnings.push("配乐保持原速度和位置，请复核画面结束处的收尾".into());
    }
    if strategy.is_aggressive() && !cuts.is_empty() {
        let removed_ms: u64 = cuts
            .iter()
            .map(|c| c.end_ms.saturating_sub(c.start_ms))
            .sum();
        let whole_deleted = windows
            .iter()
            .filter(|w| {
                cuts.iter()
                    .any(|c| c.start_ms <= w.start && c.end_ms >= w.end)
            })
            .count();
        let tightened = cuts.len().saturating_sub(whole_deleted);
        warnings.push(format!(
            "激进删减模式：整删 {whole_deleted} 镜、压实/修剪 {tightened} 处，共 {:.2}s",
            removed_ms as f64 / 1000.0
        ));
    }
    Ok(SmartPlan {
        beat_binding:None,reviewed_sources:None,evidence:vec![],gaps:vec![],
        input_key: None,
        story: review.story,
        mode: strategy.mode.clone(),
        trim_aggressiveness: strategy.trim_aggressiveness.clone(),
        analysis_input: "video".into(),
        before_ms: project.total_duration_ms(),
        duration_ms: plan.duration_ms,
        decisions,
        intro_cards: Vec::new(),
        pending_intro_reviews: Vec::new(),
        scene_cards: Vec::new(),
        auto_subtitles: Vec::new(),
        removals: cuts,
        warnings,
    })
}

fn effective_strategy(project: &ProjectFile, chosen: &SpeedStrategy) -> SpeedStrategy {
    let mut effective = chosen.clone();
    let context = super::script_context::current(project);
    if chosen.genre == "auto" {
        if let Some(ctx) = context {
            effective.genre.clone_from(&ctx.edit_genre);
        }
    }
    if is_landscape_16_9(project.width, project.height)
        && chosen.protect_landscape_speed
        && chosen.mode != "off"
    {
        effective.mode = "off".into();
    }
    effective.auto_intros &= context.is_some_and(|ctx| !ctx.characters.is_empty());
    effective
}

// 只认仍待审且基于同一组输入的精剪草案。派生曲线不参与输入指纹，
// 但复用前须验证每一份派生素材，防止已移走的缓存被误认为可用。
// 画面决定的长期有效性与待审草案的提交条件分开。后者必须重新核对实际对白文件。
pub(super) fn review_sources(p:&ProjectFile)->Result<String,EditorError>{
    let mut voices=Vec::new();
    for a in p.audio_clips.iter().filter(|a|a.track_id=="a2"&&!a.muted&&a.volume>0.001){
        voices.push((a,super::words::voice_identity(a)?));
    }
    super::workspace::digest(&(super::editorial::picture_key(p)?,voices,&p.workspace.guidance.active,
        &p.workspace.edits.links,&p.cloud_binding,&p.script_context,&p.subtitles))
}
pub(super) fn verify_plan_inputs(p:&ProjectFile,plan:&SmartPlan)->Result<(),EditorError>{
    if let Some(beat)=&plan.beat_binding{
        if beat!=&super::beat_evidence::binding(p)?{return Err(super::workspace::conflict())}
    }
    if let Some(key)=&plan.reviewed_sources{
        if &review_sources(p)?!=key{return Err(super::workspace::conflict())}
    }
    Ok(())
}

fn input_key(project: &ProjectFile, strategy: &SpeedStrategy) -> Result<String, EditorError> {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    let media = super::av_sync::snapshot(project)?;
    for file in media.keys(){h.update(super::delivery::fingerprint(file)?)}
    super::av_sync::recheck(&media)?;
    h.update(super::editorial::picture_key(project)?);
    if !project.workspace.sound_style.empty(){h.update(super::workspace::digest(&project.workspace.sound_style)?);}
    h.update(super::workspace::digest(&project.workspace.guidance)?);
    if strategy.data_scope=="frames_and_portraits"{
        for actor in &project.cloud_characters{
            if let Some(path)=&actor.portrait_path{
                h.update(super::workspace::digest(actor)?);
                h.update(super::delivery::fingerprint(Path::new(path)).unwrap_or_else(|_|"missing".into()));
            }
        }
    }
    serde_json::to_writer(
        &mut h,
        &(
            &project.project_id,
            project.revision,
            &project.tracks,
            project.width,
            project.height,
            project.fps,
            &project.audio_clips,
            &project.audio_mix,
            &project.overlays,
            &project.packaging,
            &project.subtitles,
            &project.script_context,
            strategy,
            media,
        ),
    )
    .map_err(|_| EditorError::invalid_input("无法核对精剪输入"))?;
    Ok(hex::encode(h.finalize()))
}

fn reuse_pending(project: &ProjectFile, key: &str) -> Option<Value> {
    project.pending_drafts.iter().rev().find_map(|draft| {
        if draft.status != super::model::DraftStatus::Pending
            || draft.base_revision != project.revision
            || draft.source != "smart_polish"
        {
            return None;
        }
        let [EditOp::SmartPolish { plan }] = draft.ops.as_slice() else {
            return None;
        };
        if plan.input_key.as_deref() != Some(key) {
            return None;
        }
        let mut check = project.clone();
        super::draft::apply_draft(&mut check, &draft.draft_id, Some(project.revision)).ok()?;
        Some(
            json!({"draft":draft,"summary":draft.summary,"warnings":plan.warnings,
            "plan":plan,"reused":true}),
        )
    })
}

/// 仅由本地窗口显式触发，不把模型调用暴露给通用 IPC 或 MCP 的媒体分析命令。
fn generate(
    server:&super::server::LocalServerHandle,
    path:&Path,
    project: &mut ProjectFile,
    strategy: &SpeedStrategy,
    work_dir: &Path,
) -> Result<Value, EditorError> {
    strategy.validate()?;
    let chosen = strategy;
    let effective = effective_strategy(project, chosen);
    let strategy = &effective;
    let key = input_key(project, strategy)?;
    let reviewed_sources=review_sources(project)?;
    let beat_binding=if strategy.mode=="beat"||strategy.preset=="beat"{Some(super::beat_evidence::binding(project)?)}else{None};
    verify_media(project)?;
    if let Some(hit) = reuse_pending(project, &key).filter(|_|strategy.data_scope!="frames_and_portraits") {
        return Ok(hit);
    }
    let tools = resolve_ffmpeg_tools()?;
    let mut next = project.clone();
    verify_media(&next)?;
    if next.primary_video_track().is_some_and(|t| t.locked) {
        return Err(EditorError::locked_target("主轨已锁定，请先解锁"));
    }
    analyze_project_media(&tools, &mut next)?;
    let initial=windows(&next,strategy,&[])?.into_iter().map(|w|(w.start,w.end)).collect::<Vec<_>>();
    let permission=super::review_windows::authorize(server,path,&next,&chosen.data_scope,&chosen.boundary_policy,&initial)?;
    let mut auto_subtitles: Vec<super::model::SubtitleCue> = Vec::new();
    if next.subtitles.is_empty() {
        let ep_ids = super::subtitles::collect_episode_ids(&next);
        let auth = super::cloud::resolve_huimeng_auth();
        if !ep_ids.is_empty() && auth.is_authenticated() {
            let mut merged = super::subtitles::DraftCueBundle::default();
            for ep_id in ep_ids {
                if let Ok(b) = super::subtitles::fetch_episode_cues_from_cloud(&auth, ep_id, None) {
                    merged.merge_from(b);
                }
            }
            if !merged.is_empty() {
                let (cues, _, _) = super::subtitles::project_draft_cues_to_project(
                    &next,
                    &merged,
                    Some(&tools),
                    true,
                    &[],
                );
                auto_subtitles = cues;
            }
        }
    }
    if !auto_subtitles.is_empty() {
        next.subtitles = auto_subtitles.clone();
    }
    let voices = Ducking::analyze(&next, &tools)?;
    let (merged_voices, hard_spans, mut agg_ctx, loose_subtitle_count) = if strategy.is_aggressive() {
        let acc = collect_aggressive_acoustics(&next, &tools);
        let mut d_spans = voices.system_spans.clone();
        d_spans.extend(next.subtitles.iter().map(|s| (s.start_ms, s.end_ms)));
        for c in next.audio_clips.iter().filter(|c| {
            c.track_id == "a2"
                && !c.muted
                && c.volume > 0.001
                && c.duration_ms > 0
                && c.stem_origin.as_deref() != Some("separated")
        }) {
            d_spans.push((c.start_ms, c.end_ms()));
        }
        d_spans.extend(acc.dialogue_vad);
        let mut h_spans = d_spans.clone();
        h_spans.extend(acc.hard_speech_vad);
        (
            merge_intervals(d_spans),
            merge_intervals(h_spans),
            acc.ctx,
            acc.loose_subtitle_count,
        )
    } else {
        let mut d_spans = voices.raw_spans;
        d_spans.extend(voices.system_spans.iter().copied());
        d_spans.extend(next.subtitles.iter().map(|s| (s.start_ms, s.end_ms)));
        let merged = merge_intervals(d_spans);
        (merged.clone(), merged, AggressiveContext::default(), 0)
    };
    let shots = windows(&next, strategy, &merged_voices)?;
    if shots.is_empty() || shots.len() > MAX_TRACK_CLIPS {
        return Err(EditorError::invalid_input(
            "请将工程分为 1–200 个镜头的段落后再精剪",
        ));
    }
    // 在发送分析片前提取动作证据。取材窗口未改变时，决策可直接复用这次测量。
    let mut samples = MotionSamples::new();
    let mut raw_motions = Vec::with_capacity(shots.len());
    let mut motions = Vec::with_capacity(shots.len());
    for w in &shots {
        let motion = if w.needs_motion(strategy) {
            let asset = next.find_media(&w.clip.media_id).unwrap();
            w.motion(&mut samples, |at, len| {
                speed_media::motion(&tools, asset, at, len).ok()
            })
        } else {
            None
        };
        let abs = |t: u64| w.start + (t as f64 / w.clip.speed).round() as u64;
        motions.push(motion.as_ref().map(|m| json!({
            "onset_ms":m.onset_ms.map(abs), "peak_ms":m.peak_ms.map(abs), "end_ms":m.end_ms.map(abs),
            "active_start_ms":m.active_start_ms.map(abs), "active_end_ms":m.active_end_ms.map(abs),
            "strength":m.strength, "mean_strength":m.mean_strength
        })));
        raw_motions.push(motion);
    }
    let ranges: Vec<_> = shots.iter().map(|w| (w.start, w.end)).collect();
    let protected: Vec<_> = shots
        .iter()
        .map(|w| w.protected || w.dubbed || (strategy.protect_dialogue && w.dialogue))
        .collect();
    let names = super::cast_intro::roster(&next, strategy);
    // 在独立副本上按需补齐云端角色定妆图与分镜人物/地点元数据，不改变 next 的 input_key 基线。
    let mut analysis_ctx = next.clone();
    if permission.scope=="frames_and_portraits"{
        permission.check()?;
        let _=super::cloud::hydrate_editing_context_sync(&mut analysis_ctx);
    }
    let (mut review,mut evidence,mut gaps) = codex_cut::analyze(
        &tools,
        &analysis_ctx,
        &ranges,
        &protected,
        &motions,
        &strategy.genre,
        &names,
        &strategy.trim_aggressiveness,
        &permission,
    )?;
    permission.check()?;
    if names.len()>32{gaps.push(json!({"reason":"cast_budget","omitted":names.len()-32}));}
    for row in &mut evidence{
        let start=row["range"][0].as_u64().unwrap_or(0);
        let end=row["range"][1].as_u64().unwrap_or(start);
        row["expected_effect"]=json!(if row["preserve"]==true{"保留原镜与对白"}else{"预览节奏与衔接变化"});
        if end.saturating_sub(start)>15000&&permission.hosted{
            gaps.push(json!({"range":[start,end],"reason":"sparse_frames","sample_ms":row["sample_ms"]}));
            row["preserve"]=json!(true);
            if let Some(index)=row["index"].as_u64().and_then(|n|review.shots.get_mut(n as usize)){index.preserve_pause=true;}
        }
    }
    let mut shots=shots;
    for (i,w) in shots.iter_mut().enumerate(){
        if review.shots[i].preserve_pause||strategy.boundary_policy=="manual"||
            super::editorial::protects(&next,w.start,w.end){
            w.protected=true;
        }
    }
    verify_media(&next)?;
    let sightings: Vec<super::intro_faces::Sighting> = std::mem::take(&mut review.appearances)
        .into_iter()
        .filter_map(|v| serde_json::from_value(v).ok())
        .collect();
    if strategy.is_aggressive() {
        for s in &sightings {
            if s.confidence >= 70 {
                agg_ctx.appearance_shots.insert(s.index);
            }
        }
    }
    let mut plan = build_plan(
        &mut next,
        &tools,
        strategy,
        &shots,
        &mut samples,
        review,
        &hard_spans,
        &raw_motions,
        &agg_ctx,
        work_dir,
    )?;
    plan.evidence=evidence;plan.gaps=gaps;
    plan.analysis_input=permission.scope.clone();
    if !plan.gaps.is_empty(){plan.warnings.push(format!("{} 处证据不足，已保留原镜并暂停签收",plan.gaps.len()));}
    if loose_subtitle_count > 0 {
        plan.warnings.push(format!(
            "检测到 {loose_subtitle_count} 条现有字幕首尾包含较长静音留白，为保护字幕同步未越界裁切；可先校准字幕时间轴后再激进精剪"
        ));
    }
    // 同步 build_plan 生成的变速派生素材引用，确保规划人物/场景卡时可定位 rendered_media_id。
    analysis_ctx.source_media.clone_from(&next.source_media);
    let (cards, pending_reviews, scene_cards, notes) =
        super::speed_apply::plan_intros_and_scenes(&analysis_ctx, &plan, strategy, sightings, &tools)?;
    if !names.is_empty() {
        plan.intro_cards = cards;
        plan.pending_intro_reviews = pending_reviews;
        plan.warnings.extend(notes);
    } else if chosen.auto_intros && super::script_context::current(&next).is_none_or(|ctx| ctx.characters.is_empty()) {
        plan.warnings.push(
            "未导入剧本定调与人物表（script_context），本次精剪未自动生成人物出场介绍卡；请先执行剧本定调（script-analyze）后再精剪".into(),
        );
    } else if strategy.auto_intros
        && next
            .tracks
            .iter()
            .any(|t| t.locked && (t.track_id == "t1" || t.kind == "overlay"))
    {
        plan.warnings.push("包装轨已锁定，保留已有包装".into());
    }
    plan.scene_cards = scene_cards;
    let adjusted = plan
        .decisions
        .iter()
        .filter(|d| !d.points.is_empty())
        .count();
    let mut changes = Vec::new();
    if adjusted > 0 {
        changes.push(format!("变速 {adjusted} 段"));
    }
    if !plan.removals.is_empty() {
        changes.push(format!("拟裁 {} 处", plan.removals.len()));
    }
    if !plan.intro_cards.is_empty() {
        changes.push(format!("人物登场卡 {} 张", plan.intro_cards.len()));
    }
    if !plan.pending_intro_reviews.is_empty() {
        changes.push(format!("待复核人物卡 {} 人", plan.pending_intro_reviews.len()));
    }
    if !plan.scene_cards.is_empty() {
        changes.push(format!("场景介绍卡 {} 张", plan.scene_cards.len()));
    }
    if !auto_subtitles.is_empty() {
        changes.push(format!("台词字幕 {} 条", auto_subtitles.len()));
        // 恢复原空字幕后再校验 input_key 与生成待审草案，避免未确认前污染工程字幕。
        next.subtitles.clear();
    }
    plan.auto_subtitles = auto_subtitles;
    let summary = if changes.is_empty() {
        format!("已分析 {} 镜，建议保留当前剪辑。", ranges.len())
    } else {
        format!("已分析 {} 镜 · {}", ranges.len(), changes.join(" · "))
    };
    if input_key(&next, strategy)? != key {
        return Err(EditorError::invalid_input(
            "分析期间工程素材发生变化，请重新检查",
        ));
    }
    permission.check()?;
    plan.beat_binding=beat_binding;
    plan.reviewed_sources=Some(reviewed_sources);
    verify_plan_inputs(&next,&plan)?;
    plan.input_key = Some(key);
    let rev = next.revision;
    next.workspace.edits.gaps=plan.gaps.clone();
    let draft = if adjusted == 0
        && plan.removals.is_empty()
        && plan.intro_cards.is_empty()
        && plan.scene_cards.is_empty()
        && plan.auto_subtitles.is_empty()
    {
        next.last_polish_review = Some(super::model::PolishReviewRecord {
            revision: rev,
            aggressiveness: strategy.trim_aggressiveness.clone(),
            no_changes: plan.gaps.is_empty(),
            summary: summary.clone(),
            warnings: plan.warnings.clone(),
            reviewed_at: super::model::now_iso(),
        });
        None
    } else {
        next.last_polish_review = None;
        Some(propose_draft(
            &mut next,
            rev,
            "smart_polish",
            "codex",
            &summary,
            vec![EditOp::SmartPolish { plan: plan.clone() }],
        )?)
    };
    if draft.is_none()&&plan.gaps.is_empty(){next.workspace.edits.reviewed=Some(super::editorial::picture_key(&next)?);}
    if draft.is_none(){next.workspace.edits.decisions.insert(format!("review:{rev}"),json!({"evidence":plan.evidence,"gaps":plan.gaps}));}
    super::editorial::mark(&mut next);
    verify_media(&next)?;
    permission.check()?;
    *project = next;
    Ok(json!({"summary":summary,"warnings":plan.warnings,"plan":plan,"draft":draft}))
}

/// 长分析不持有剪辑锁。同时提交的草案不会递增 revision，所以落盘前也逐项核对原工程。
pub fn generate_active(
    server: &super::server::LocalServerHandle,
    id: &str,
    rev: u64,
    strategy: &SpeedStrategy,
) -> Result<(std::path::PathBuf, ProjectFile, Value), EditorError> {
    use std::sync::atomic::{AtomicBool, Ordering};
    static BUSY: AtomicBool = AtomicBool::new(false);
    struct Release;
    impl Drop for Release {
        fn drop(&mut self) {
            BUSY.store(false, Ordering::Release);
        }
    }
    if BUSY.swap(true, Ordering::AcqRel) {
        return Err(EditorError::invalid_input("已有精剪正在分析，请等待完成"));
    }
    let _release = Release;
    let changed = || {
        EditorError::new(
            "PROJECT_CHANGED",
            409,
            "分析期间工程已更新或切换，请重新核对后精剪",
        )
    };
    let (Some(path), Some(mut project)) = server.snapshot() else {
        return Err(changed());
    };
    if project.project_id != id || project.revision != rev {
        return Err(changed());
    }
    let original = serde_json::to_vec(&project).map_err(|_| changed())?;
    let disk = std::fs::read(&path).map_err(|_| changed())?;
    let root = super::rpc::project_work_dir(&path);
    let io = |_| EditorError::io_error("精剪缓存不可写");
    std::fs::create_dir_all(&root).map_err(io)?;
    let dir = tempfile::Builder::new()
        .prefix("smart-cut-")
        .tempdir_in(&root)
        .map_err(io)?;
    let media_count = project.source_media.len();
    let data = generate(server,&path,&mut project, strategy, dir.path())?;
    let mut state = server.state.lock().map_err(|_| changed())?;
    if state.project_path.as_ref() != Some(&path)
        || serde_json::to_vec(state.project.as_ref().ok_or_else(changed)?).map_err(|_| changed())?
            != original
        || std::fs::read(&path).map_err(|_| changed())? != disk
    {
        return Err(changed());
    }
    if data["reused"] == true {
        return Ok((path, project, data));
    }
    super::model::save_project_atomic(&path, &project)?;
    if project.source_media.len() > media_count {
        let _ = dir.keep();
    }
    state.project = Some(project.clone());
    drop(state);
    server.notify_change();
    Ok((path, project, data))
}

#[cfg(test)]
mod tests {
    use super::super::{
        codex_cut::Opinion,
        draft::{apply_draft, undo_last},
        model::*,
    };
    use super::*;

    fn sample(dir: &Path) -> ProjectFile {
        let path = dir.join("test.dat");
        std::fs::write(&path, b"test fixture").unwrap();
        let (size_bytes, sha256_prefix) = compute_sha256_prefix(&path).unwrap();
        let mut project = init_project_from_media(
            None,
            MediaAsset {
                media_id: "m".into(),
                path: path.to_string_lossy().into_owned(),
                duration_ms: 3000,
                width: 160,
                height: 120,
                fps: 24.,
                has_audio: false,
                size_bytes,
                sha256_prefix,
                source_clock: None,
                preview: None,
            },
        );
        project.last_analysis = Some(AnalysisSummary {
            analyzed_at: now_iso(),
            shots: vec![],
            non_silent_spans: vec![],
            measured_lufs: None,
            measured_true_peak_dbtp: None,
            protected_ranges_count: 0,
            safe_waste_count: 1,
            ..Default::default()
        });
        project.findings.push(AuditFinding {
            finding_id: "black".into(),
            kind: FindingKind::BlackFrame,
            start_ms: 0,
            end_ms: 500,
            in_speech: false,
            safe_to_trim: true,
            confidence: 1.,
            message: "黑场".into(),
            suggested_action: "trim_safe".into(),
        });
        project
    }
    #[test]
    fn script_genre_reaches_cut_policy_but_never_overrides_manual_choice() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = sample(dir.path());
        let mut strategy = SpeedStrategy::default();
        assert_eq!(effective_strategy(&p, &strategy).genre, "auto");
        p.script_context = Some(super::super::script_analysis::tests::example(&p));
        assert_eq!(effective_strategy(&p, &strategy).genre, "suspense");
        strategy.genre = "comedy".to_owned();
        assert_eq!(effective_strategy(&p, &strategy).genre, "comedy");
        assert!(effective_strategy(&p, &strategy).protect_dialogue);
    }

    #[test]
    fn intros_require_opt_in_and_an_applied_cast() {
        let dir = tempfile::tempdir().unwrap();
        let mut project = sample(dir.path());
        let mut strategy = SpeedStrategy {
            auto_intros: true,
            ..Default::default()
        };
        assert!(!effective_strategy(&project, &strategy).auto_intros);
        project.script_context = Some(super::super::script_analysis::tests::example(&project));
        assert!(effective_strategy(&project, &strategy).auto_intros);
        strategy.auto_intros = false;
        assert!(!effective_strategy(&project, &strategy).auto_intros);
    }

    #[test]
    fn landscape_16_9_switches_effective_mode_to_off_unless_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let mut project = sample(dir.path());
        project.width = 1920;
        project.height = 1080;
        let mut strategy = SpeedStrategy::default();
        assert_eq!(effective_strategy(&project, &strategy).mode, "off");
        strategy.protect_landscape_speed = false;
        assert_eq!(effective_strategy(&project, &strategy).mode, "smart");
    }

    #[test]
    fn only_measure_adjustable_windows_once_per_source_range() {
        let dir = tempfile::tempdir().unwrap();
        let p = sample(dir.path());
        let mut cfg = SpeedStrategy::default();
        let mut w = windows(&p, &cfg, &[]).unwrap().remove(0);
        assert!(w.needs_motion(&cfg));
        let mut samples = MotionSamples::new();
        w.motion(&mut samples, |start, length| {
            assert_eq!((start, length), (0, 3000));
            Some(Motion::default())
        });
        w.clip.clip_id = "repeat".into();
        w.clip.start_ms = 4000;
        w.start += 4000;
        w.end += 4000;
        assert!(w
            .motion(&mut samples, |_, _| panic!("不应再次采样"))
            .is_some());
        w.start += 400;
        assert!(w
            .motion(&mut samples, |a, b| {
                assert_eq!((a, b), (400, 2600));
                None
            })
            .is_none());
        assert!(w
            .motion(&mut samples, |_, _| panic!("不得重复失败的取材"))
            .is_none());
        w.dialogue = true;
        assert!(!w.needs_motion(&cfg));
        cfg.protect_dialogue = false;
        assert!(w.needs_motion(&cfg));
        w.dubbed = true;
        assert!(!w.needs_motion(&cfg));
        w.dubbed = false;
        cfg.mode = "off".into();
        assert!(!w.needs_motion(&cfg));
        cfg.mode = "smart".into();
        cfg.intensity = 0;
        assert!(!w.needs_motion(&cfg));
    }

    #[test]
    fn card_only_draft_preserves_track_and_can_be_undone_after_reload() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = sample(dir.path());
        p.script_context = Some(super::super::script_analysis::tests::example(&p));
        let old = serde_json::to_value(&p.tracks).unwrap();
        let card = super::super::cast_intro::card(&p, "阿林", 200, 2700).unwrap();
        let plan = SmartPlan {
            before_ms: 3000,
            duration_ms: 3000,
            analysis_input: "video".into(),
            decisions: vec![SmartDecision {
                clip_id: p.tracks[0].clips[0].clip_id.clone(),
                start_ms: 0,
                end_ms: 3000,
                duration_ms: 3000,
                ..Default::default()
            }],
            intro_cards: vec![super::super::cast_intro::Intro {
                item: card,
                output_start_ms: 200,
                output_end_ms: 2700,
                evidence: "清晰的镜头".into(),
                confidence: 95,
            }],
            ..Default::default()
        };
        let mut legacy = serde_json::to_value(&plan).unwrap();
        legacy.as_object_mut().unwrap().remove("intro_cards");
        assert!(serde_json::from_value::<SmartPlan>(legacy)
            .unwrap()
            .intro_cards
            .is_empty());
        let base = p.revision;
        let draft = propose_draft(
            &mut p,
            base,
            "smart_polish",
            "codex",
            "人物卡",
            vec![EditOp::SmartPolish { plan }],
        )
        .unwrap();
        assert!(p.overlays.is_empty());
        p = serde_json::from_slice(&serde_json::to_vec(&p).unwrap()).unwrap();
        apply_draft(&mut p, &draft.draft_id, Some(base)).unwrap();
        assert_eq!(p.overlays[0].text, "阿林");
        assert_eq!(serde_json::to_value(&p.tracks).unwrap(), old);
        assert!(p.last_analysis.is_some());
        assert!(apply_draft(&mut p, &draft.draft_id, Some(base)).is_err());
        undo_last(&mut p).unwrap();
        assert!(p.overlays.is_empty());
        assert_eq!(serde_json::to_value(&p.tracks).unwrap(), old);
    }
    fn review() -> Review {
        Review {
            story: "人物登场".into(),
            appearances: vec![],
            remove: vec![0],
            aggressive_remove_shots: vec![],
            aggressive_trim_shots: vec![],
            shots: vec![Opinion {
                index: 0,
                action: "开门".into(),
                emotion: "从容".into(),
                preserve_pause: false,
                reason: "清理片头黑场".into(),
                action_ms: 1280,
                preset: "auto".into(),
            }],
        }
    }
    #[test]
    fn cross_shot_dialogue_keeps_visual_boundaries_without_cutting_audio() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = sample(dir.path());
        p.last_analysis.as_mut().unwrap().shots = [(0, 1000), (1000, 1800), (1800, 3000)]
            .iter()
            .enumerate()
            .map(|(n, &(a, b))| ShotSegment {
                shot_index: n + 1,
                start_ms: a,
                end_ms: b,
                duration_ms: b - a,
                mid_ms: (a + b) / 2,
            })
            .collect();
        let parts = windows(&p, &SpeedStrategy::default(), &[(200, 1450)]).unwrap();
        assert_eq!(
            parts
                .iter()
                .map(|w| (w.start, w.end, w.dialogue))
                .collect::<Vec<_>>(),
            vec![(0, 1000, true), (1000, 1800, true), (1800, 3000, false)]
        );
    }

    #[test]
    fn codex_cannot_remove_speech_pauses_locked_or_excluded_ranges() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = sample(dir.path());
        let mut cfg = SpeedStrategy::default();
        let w = windows(&p, &cfg, &[]).unwrap();
        let mut r = review();
        let empty = AggressiveContext::default();
        assert_eq!(safe_removals(&p, &cfg, &w, &r, &[], &[], &empty).0.len(), 1);
        r.shots[0].preserve_pause = true;
        assert!(safe_removals(&p, &cfg, &w, &r, &[], &[], &empty).0.is_empty());
        r.shots[0].preserve_pause = false;
        r.shots[0].action_ms = 300;
        assert!(safe_removals(&p, &cfg, &w, &r, &[], &[], &empty).0.is_empty());
        assert!(safe_removals(
            &p,
            &cfg,
            &windows(&p, &cfg, &[(0, 440)]).unwrap(),
            &review(),
            &[(0, 440)],
            &[],
            &empty,
        )
        .0
        .is_empty());
        cfg.exclude_clip_ids.push("clip_1".into());
        assert!(safe_removals(
            &p,
            &cfg,
            &windows(&p, &cfg, &[]).unwrap(),
            &review(),
            &[],
            &[],
            &empty,
        )
        .0
        .is_empty());
        p.tracks[0].locked = true;
        assert!(windows(&p, &cfg, &[]).is_err());
    }
    #[test]
    fn proposal_reopens_reapplies_and_refuses_changed_media() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = sample(dir.path());
        let cfg = SpeedStrategy {
            mode: "off".into(),
            ..Default::default()
        };
        let w = windows(&p, &cfg, &[]).unwrap();
        let tools = FfmpegTools {
            ffmpeg_bin: Default::default(),
            ffprobe_bin: Default::default(),
            encoder: String::new(),
        };
        let mut plan = build_plan(
            &mut p,
            &tools,
            &cfg,
            &w,
            &mut MotionSamples::new(),
            review(),
            &[],
            &[],
            &AggressiveContext::default(),
            dir.path(),
        )
        .unwrap();
        let key = input_key(&p, &cfg).unwrap();
        plan.input_key = Some(key.clone());
        let draft = propose_draft(
            &mut p,
            1,
            "smart_polish",
            "codex",
            "待审",
            vec![EditOp::SmartPolish { plan }],
        )
        .unwrap();
        assert_eq!(p.total_duration_ms(), 3000);
        let file = dir.path().join("test.hmproj.json");
        save_project_atomic(&file, &p).unwrap();
        p = load_project(&file).unwrap();
        assert_eq!(
            reuse_pending(&p, &key).unwrap()["draft"]["draft_id"],
            draft.draft_id
        );
        let mut different = cfg.clone();
        different.mode = "brisk".into();
        assert!(reuse_pending(&p, &input_key(&p, &different).unwrap()).is_none());
        let mut discarded = p.clone();
        discarded.pending_drafts[0].status = DraftStatus::Discarded;
        assert!(reuse_pending(&discarded, &key).is_none());
        assert!(apply_draft(&mut p, &draft.draft_id, Some(2)).is_err());
        apply_draft(&mut p, &draft.draft_id, Some(1)).unwrap();
        assert_eq!(p.total_duration_ms(), 2500);
        assert_eq!(p.tracks[0].clips[0].source_in_ms, 500);
        undo_last(&mut p).unwrap();
        assert_eq!(p.pending_drafts[0].status, DraftStatus::Pending);
        apply_draft(&mut p, &draft.draft_id, Some(3)).unwrap();
        undo_last(&mut p).unwrap();
        std::fs::write(dir.path().join("test.dat"), b"changed").unwrap();
        assert!(apply_draft(&mut p, &draft.draft_id, Some(5)).is_err());
        assert_eq!(p.total_duration_ms(), 3000);
        assert_eq!(p.revision, 5);
    }

    fn multi_clip_project(dir: &Path, durations: &[u64]) -> ProjectFile {
        let path = dir.join("multi.dat");
        std::fs::write(&path, b"multi fixture").unwrap();
        let (size_bytes, sha256_prefix) = compute_sha256_prefix(&path).unwrap();
        let total: u64 = durations.iter().sum();
        let assets: Vec<MediaAsset> = (0..durations.len())
            .map(|i| MediaAsset {
                media_id: format!("m{i}"),
                path: path.to_string_lossy().into_owned(),
                duration_ms: durations[i],
                width: 160,
                height: 120,
                fps: 24.,
                has_audio: false,
                size_bytes,
                sha256_prefix: sha256_prefix.clone(),
                source_clock: None,
                preview: None,
            })
            .collect();
        let mut p = init_project_from_media_list(None, assets).unwrap();
        p.last_analysis = Some(AnalysisSummary {
            analyzed_at: now_iso(),
            shots: vec![],
            non_silent_spans: vec![(0, total)],
            measured_lufs: None,
            measured_true_peak_dbtp: None,
            protected_ranges_count: 0,
            safe_waste_count: 0,
            ..Default::default()
        });
        p
    }

    #[test]
    fn aggressive_mode_deletes_ai_and_local_dragging_shots_with_protections() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = multi_clip_project(dir.path(), &[2000, 2000, 3000, 2000, 2000, 2000]);
        p.subtitles.push(SubtitleCue {
            words: Vec::new(), avoid_margin_bp: None,
            cue_id: "s1".into(),
            start_ms: 5000,
            end_ms: 5600,
            text: "快跑".into(),
            role: "dialogue".into(),
            speaker: None,
            typo_hint: None,
        });
        p.overlays.push(OverlayItem {
            word_anchor: None,
            overlay_id: "ov1".into(),
            slot_type: "label".into(),
            text: "标题".into(),
            start_ms: 11200,
            end_ms: 12000,
            anchor: NineGridAnchor::UpperLeft,
            design: None,
            style_preset: "plain".into(),
            fg_color: "#ffffff".into(),
            bg_color: "#000000".into(),
        });
        let agg = SpeedStrategy {
            trim_aggressiveness: "aggressive".into(),
            ..Default::default()
        };
        let empty = AggressiveContext::default();
        let voices = vec![(5000, 5600)];
        let w = windows(&p, &agg, &voices).unwrap();
        assert_eq!(w.len(), 6);
        let op = |index, action: &str, preserve_pause, action_ms| Opinion {
            index,
            action: action.into(),
            emotion: "平淡".into(),
            preserve_pause,
            reason: "测试".into(),
            action_ms,
            preset: "auto".into(),
        };
        let rev = Review {
            story: "测试多镜".into(),
            appearances: vec![],
            remove: vec![],
            aggressive_remove_shots: vec![codex_cut::AggressiveRemoveShot {
                index: 1,
                reason: "AI判定拖沓".into(),
            }],
            aggressive_trim_shots: vec![],
            shots: vec![
                op(0, "走廊空镜", false, -1),
                op(1, "多余空镜", false, -1),
                op(2, "主角对白", false, -1),
                op(3, "情绪留白", true, -1),
                op(4, "转身动作", false, 9500),
                op(5, "走廊空镜", false, -1),
            ],
        };
        let static_motion = Some(Motion {
            onset_ms: None,
            peak_ms: None,
            end_ms: None,
            strength: 0.01,
            active_start_ms: None,
            active_end_ms: None,
            mean_strength: 0.005,
            profile: Vec::new(),
        });
        let motions = vec![static_motion.clone(); 6];

        // 保守模式零删除
        let cons = SpeedStrategy::default();
        assert!(safe_removals(&p, &cons, &w, &rev, &voices, &motions, &empty)
            .0
            .is_empty());

        // 激进模式（爽剧快节奏）：
        // - 镜 0 是首镜建景：不整删，但晚进早出裁短（保留 0..1450）
        // - 镜 1 是 AI 建议整删：整删 [2000, 4000]
        // - 镜 2 是对白镜：首尾压实 [4000, 4900] 与 [5740, 7000]
        // - 镜 3(preserve_pause)、镜 5(overlay) 均受保护不被删；镜 4 保护 action_ms=9500 并早出裁尾 [10200, 11000]
        let (cuts, _) = safe_removals(&p, &agg, &w, &rev, &voices, &motions, &empty);
        assert!(
            !cuts.iter().any(|c| c.start_ms == 0 && c.end_ms >= 2000),
            "first shot should never be whole-deleted: {cuts:?}"
        );
        assert!(
            cuts.iter().any(|c| c.start_ms <= 2000 && c.end_ms >= 4000),
            "AI shot 1 should be deleted: {cuts:?}"
        );
        assert!(
            cuts.iter().any(|c| c.end_ms == 4890),
            "dialogue head should tighten to 4890 (Normal head_pad=110ms): {cuts:?}"
        );
        assert!(
            cuts.iter().any(|c| c.start_ms == 5750 && c.end_ms == 7000),
            "dialogue tail should tighten from 5750 to 7000 (Normal tail_pad=150ms): {cuts:?}"
        );
        assert!(
            !cuts.iter().any(|c| overlaps(c.start_ms, c.end_ms, 7000, 9000)),
            "protected pause shot 3 should be untouched: {cuts:?}"
        );
        assert!(
            !cuts.iter().any(|c| overlaps(c.start_ms, c.end_ms, 9150, 9950)),
            "shot 4 action beat around 9500ms should be protected: {cuts:?}"
        );
        assert!(
            !cuts.iter().any(|c| overlaps(c.start_ms, c.end_ms, 11000, 13000)),
            "protected overlay shot 5 should be untouched: {cuts:?}"
        );

        // 验证保守 SmartPlan 序列化省略 trim_aggressiveness，激进版保留
        let tools = FfmpegTools {
            ffmpeg_bin: Default::default(),
            ffprobe_bin: Default::default(),
            encoder: String::new(),
        };
        let cons_plan = build_plan(
            &mut p.clone(),
            &tools,
            &cons,
            &w,
            &mut MotionSamples::new(),
            rev.clone(),
            &voices,
            &motions,
            &empty,
            dir.path(),
        )
        .unwrap();
        assert!(serde_json::to_value(&cons_plan)
            .unwrap()
            .get("trim_aggressiveness")
            .is_none());

        // 16:9 横屏开启原速保护时，effective_strategy 仍保留 aggressive，且 needs_motion 在 mode=off 下仍为 true
        let mut land = multi_clip_project(dir.path(), &[2000, 2000]);
        land.width = 1920;
        land.height = 1080;
        let eff = effective_strategy(&land, &agg);
        assert_eq!(eff.mode, "off");
        assert!(eff.is_aggressive());
        let lw = windows(&land, &eff, &[]).unwrap();
        assert!(lw[0].needs_motion(&eff));

        // 全部镜头都为低运动空镜时，首镜建景与尾镜均受叙事护栏保护不被整删，但首镜可晚进早出裁短
        let all_drag = Review {
            story: "全空镜".into(),
            appearances: vec![],
            remove: vec![],
            aggressive_remove_shots: vec![],
            aggressive_trim_shots: vec![],
            shots: vec![op(0, "空镜", false, -1), op(1, "空镜", false, -1)],
        };
        let (guarded_cuts, _) = safe_removals(
            &land,
            &eff,
            &lw,
            &all_drag,
            &[],
            &[static_motion.clone(), static_motion.clone()],
            &empty,
        );
        assert!(
            !guarded_cuts.iter().any(|c| c.start_ms == 0 && c.end_ms >= 2000),
            "opening shot protected from whole delete: {guarded_cuts:?}"
        );
        assert!(
            !guarded_cuts.iter().any(|c| c.start_ms <= 2000 && c.end_ms >= 4000),
            "ending shot protected from whole delete: {guarded_cuts:?}"
        );

        // AI 建议删除全部镜头时仍兜底保护首尾镜
        let all_ai_drag = Review {
            story: "AI全删".into(),
            appearances: vec![],
            remove: vec![],
            aggressive_remove_shots: vec![
                codex_cut::AggressiveRemoveShot {
                    index: 0,
                    reason: "空镜".into(),
                },
                codex_cut::AggressiveRemoveShot {
                    index: 1,
                    reason: "空镜".into(),
                },
            ],
            aggressive_trim_shots: vec![],
            shots: vec![op(0, "空镜", false, -1), op(1, "空镜", false, -1)],
        };
        let (ai_cuts, _) = safe_removals(
            &land,
            &eff,
            &lw,
            &all_ai_drag,
            &[],
            &[static_motion.clone(), static_motion.clone()],
            &empty,
        );
        assert!(
            !ai_cuts.iter().any(|c| c.start_ms <= 2000 && c.end_ms >= 4000),
            "must never delete ending shot: {ai_cuts:?}"
        );

        let mut ending = multi_clip_project(dir.path(), &[2000, 3000]);
        ending.subtitles.push(SubtitleCue {
            words: Vec::new(), avoid_margin_bp: None,
            cue_id: "end_sub".into(),
            start_ms: 2100,
            end_ms: 2800,
            text: "尾声".into(),
            role: "dialogue".into(),
            speaker: None,
            typo_hint: None,
        });
        let ew = windows(&ending, &agg, &[(2100, 2800)]).unwrap();
        let end_rev = Review {
            story: "弹窗与片尾".into(),
            appearances: vec![],
            remove: vec![],
            aggressive_remove_shots: vec![],
            aggressive_trim_shots: vec![],
            shots: vec![
                op(0, "系统奖励弹窗结算", false, -1),
                op(1, "人物收尾对白", false, -1),
            ],
        };
        let (end_cuts, _) = safe_removals(
            &ending,
            &agg,
            &ew,
            &end_rev,
            &[(2100, 2800)],
            &[static_motion.clone(), static_motion],
            &empty,
        );
        assert!(end_cuts.is_empty());
    }

    #[test]
    fn aggressive_fixes_ambient_lockout_dialogue_motion_and_in_shot_dead_air() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = multi_clip_project(dir.path(), &[3000, 4500, 5000, 2000]);
        // 添加 a4 环境底声、a5 音效锚点、separated a2 干声：均不得一票否决整条时间线
        p.audio_clips.push(AudioClip {
            word_anchor: None,
            clip_id: "amb".into(),
            track_id: "a4".into(),
            label: "风雪".into(),
            path: "amb.wav".into(),
            start_ms: 0,
            duration_ms: 14500,
            source_in_ms: 0,
            source_duration_ms: 14500,
            speed: 1.0,
            volume: 0.4,
            muted: false,
            locked: false,
            fade_in_ms: 0,
            fade_out_ms: 0,
            gain_points: vec![],
            subtitle_cue_id: None,
            voice_name: None,
            provider: None,
            stem_origin: Some("library".into()),
            waveform_peaks: vec![],
        });
        p.audio_clips.push(AudioClip {
            word_anchor: None,
            clip_id: "sep".into(),
            track_id: "a2".into(),
            label: "分离人声".into(),
            path: "sep.wav".into(),
            start_ms: 0,
            duration_ms: 14500,
            source_in_ms: 0,
            source_duration_ms: 14500,
            speed: 1.0,
            volume: 1.0,
            muted: false,
            locked: false,
            fade_in_ms: 0,
            fade_out_ms: 0,
            gain_points: vec![],
            subtitle_cue_id: None,
            voice_name: None,
            provider: Some("local_mrx_onnx".into()),
            stem_origin: Some("separated".into()),
            waveform_peaks: vec![],
        });
        // 镜 2 (7500..12500) 内两句台词相隔 2.5s (8000..8800 与 11300..12100)
        p.subtitles.push(SubtitleCue {
            words: Vec::new(), avoid_margin_bp: None,
            cue_id: "d1".into(),
            start_ms: 8000,
            end_ms: 8800,
            text: "站住".into(),
            role: "dialogue".into(),
            speaker: None,
            typo_hint: None,
        });
        p.subtitles.push(SubtitleCue {
            words: Vec::new(), avoid_margin_bp: None,
            cue_id: "d2".into(),
            start_ms: 11300,
            end_ms: 12100,
            text: "别动".into(),
            role: "dialogue".into(),
            speaker: None,
            typo_hint: None,
        });
        let agg = SpeedStrategy {
            trim_aggressiveness: "aggressive".into(),
            ..Default::default()
        };
        let voices = vec![(8000, 8800), (11300, 12100)];
        let w = windows(&p, &agg, &voices).unwrap();
        // separated a2 不标记 dubbed，对白镜在 aggressive 下仍测 motion
        assert!(!w[2].dubbed);
        assert!(w[2].dialogue);
        assert!(w[2].needs_motion(&agg));

        let op = |index, action: &str| Opinion {
            index,
            action: action.into(),
            emotion: "平淡".into(),
            preserve_pause: false,
            reason: "测试".into(),
            action_ms: -1,
            preset: "auto".into(),
        };
        let rev = Review {
            story: "晚进早出与冷场".into(),
            appearances: vec![],
            remove: vec![],
            aggressive_remove_shots: vec![],
            aggressive_trim_shots: vec![],
            shots: vec![
                op(0, "开场远景"),
                op(1, "走路过场"),
                op(2, "双句对白"),
                op(3, "收尾"),
            ],
        };
        // 镜 1 (3000..7500) 有中段显著动作峰 (source 1800..2600 -> timeline 4800..5600)
        let motions = vec![
            Some(Motion {
                strength: 0.02,
                mean_strength: 0.01,
                ..Motion::default()
            }),
            Some(Motion {
                onset_ms: Some(1800),
                peak_ms: Some(2200),
                end_ms: Some(2600),
                active_start_ms: Some(1700),
                active_end_ms: Some(2700),
                strength: 0.35,
                mean_strength: 0.12,
                profile: Vec::new(),
            }),
            Some(Motion {
                strength: 0.05,
                mean_strength: 0.02,
                ..Motion::default()
            }),
            Some(Motion {
                strength: 0.02,
                mean_strength: 0.01,
                ..Motion::default()
            }),
        ];
        // 镜 1 5500ms 处存在音效锚点，应被扩展保护
        let ctx = AggressiveContext {
            energy_bins: vec![],
            audio_anchors: vec![(5500, 6200)],
            appearance_shots: HashSet::new(),
        };
        let (cuts, _) = safe_removals(&p, &agg, &w, &rev, &voices, &motions, &ctx);
        // 镜 1 晚进早出裁头裁尾（跨镜合并后覆盖 3000..4520），但完整保护 4600..6300 动作与音效
        assert!(
            cuts.iter().any(|c| c.start_ms <= 3000 && c.end_ms >= 4000 && c.end_ms <= 4620),
            "shot 1 head should trim before action: {cuts:?}"
        );
        assert!(
            !cuts.iter().any(|c| overlaps(c.start_ms, c.end_ms, 4600, 6300)),
            "shot 1 motion + sfx anchor must be protected: {cuts:?}"
        );
        // 镜 2 压缩句间 2.5s 冷场 (8800..11300 -> 裁约 9020..11120)
        assert!(
            cuts.iter().any(|c| c.start_ms >= 8800 && c.end_ms <= 11300 && c.end_ms - c.start_ms >= 1500),
            "in-shot dead air should be compressed: {cuts:?}"
        );
    }

    #[test]
    fn aggressive_guards_acoustic_valley_consecutive_deletes_scene_opener_and_budget() {
        let dir = tempfile::tempdir().unwrap();
        // 1. 声学谷值吸附：镜 0 (0..3000) 对白字幕标为 1200..2000，但 950..1200 仍有高能量发声 -> 不吞字
        let mut p = multi_clip_project(dir.path(), &[3000, 2000]);
        p.subtitles.push(SubtitleCue {
            words: Vec::new(), avoid_margin_bp: None,
            cue_id: "s1".into(),
            start_ms: 1200,
            end_ms: 2000,
            text: "快走".into(),
            role: "dialogue".into(),
            speaker: None,
            typo_hint: None,
        });
        let agg = SpeedStrategy {
            trim_aggressiveness: "aggressive".into(),
            ..Default::default()
        };
        let w = windows(&p, &agg, &[(1200, 2000)]).unwrap();
        let rev = Review {
            story: "声学防吞字".into(),
            appearances: vec![],
            remove: vec![],
            aggressive_remove_shots: vec![],
            aggressive_trim_shots: vec![],
            shots: vec![
                Opinion {
                    index: 0,
                    action: "对白".into(),
                    emotion: "平淡".into(),
                    preserve_pause: false,
                    reason: "测试".into(),
                    action_ms: -1,
                    preset: "auto".into(),
                },
                Opinion {
                    index: 1,
                    action: "尾镜".into(),
                    emotion: "平淡".into(),
                    preserve_pause: false,
                    reason: "测试".into(),
                    action_ms: -1,
                    preset: "auto".into(),
                },
            ],
        };
        let mut bins = Vec::new();
        for t in (0..3000).step_by(50) {
            let db = if (950..2000).contains(&t) { -18.0 } else { -55.0 };
            bins.push(TimelineAcousticBin {
                at_ms: t,
                db,
                floor_db: -55.0,
            });
        }
        let ctx = AggressiveContext {
            energy_bins: bins,
            audio_anchors: vec![],
            appearance_shots: HashSet::new(),
        };
        let (cuts, _) = safe_removals(&p, &agg, &w, &rev, &[(1200, 2000)], &[None, None], &ctx);
        assert!(
            cuts.iter().any(|c| c.start_ms == 0 && c.end_ms <= 950),
            "acoustic valley snap must protect active speech starting at 950ms: {cuts:?}"
        );
        assert!(
            !cuts.iter().any(|c| overlaps(c.start_ms, c.end_ms, 950, 2000)),
            "acoustic valley snap must not overlap active speech 950..2000ms: {cuts:?}"
        );

        // 2. 反连续整删 + 新场景首镜保护 + 45% 预算上限
        let mut p2 = multi_clip_project(dir.path(), &[2000, 2500, 2500, 2500, 2000]);
        // 镜 1 为新场景首镜
        p2.tracks[0].clips[1].cloud_ref = Some(CloudClipRef {
            scene_location: Some("大殿".into()),
            ..Default::default()
        });
        let w2 = windows(&p2, &agg, &[]).unwrap();
        let op2 = |index, action: &str| Opinion {
            index,
            action: action.into(),
            emotion: "平淡".into(),
            preserve_pause: false,
            reason: "测试".into(),
            action_ms: -1,
            preset: "auto".into(),
        };
        let rev2 = Review {
            story: "护栏与预算".into(),
            appearances: vec![],
            remove: vec![],
            aggressive_remove_shots: vec![
                codex_cut::AggressiveRemoveShot {
                    index: 1,
                    reason: "场景首镜不可整删".into(),
                },
                codex_cut::AggressiveRemoveShot {
                    index: 2,
                    reason: "连续拖沓A".into(),
                },
                codex_cut::AggressiveRemoveShot {
                    index: 3,
                    reason: "连续拖沓B".into(),
                },
            ],
            aggressive_trim_shots: vec![],
            shots: vec![
                op2(0, "开场空镜"),
                op2(1, "大殿空镜"),
                op2(2, "走廊空镜"),
                op2(3, "走廊空镜"),
                op2(4, "片尾"),
            ],
        };
        let static_m = Some(Motion {
            strength: 0.01,
            mean_strength: 0.005,
            ..Motion::default()
        });
        let (cuts2, warns2) = safe_removals(
            &p2,
            &agg,
            &w2,
            &rev2,
            &[],
            &vec![static_m; 5],
            &AggressiveContext::default(),
        );
        // 镜 1 (2000..4500) 为新场景首镜，不得被整删
        assert!(
            !cuts2.iter().any(|c| c.start_ms <= 2000 && c.end_ms >= 4500),
            "scene opener must not be whole-deleted: {cuts2:?}"
        );
        // 镜 2 (4500..7000) 与镜 3 (7000..9500) 不得同时被整删
        let del2 = cuts2.iter().any(|c| c.start_ms <= 4500 && c.end_ms >= 7000);
        let del3 = cuts2.iter().any(|c| c.start_ms <= 7000 && c.end_ms >= 9500);
        assert!(!(del2 && del3), "adjacent shots must not both be whole-deleted: {cuts2:?}");
        // 总删减比例不得突破 45% (11500 * 0.45 = 5175ms)
        let total_removed: u64 = cuts2.iter().map(|c| c.end_ms - c.start_ms).sum();
        assert!(
            total_removed <= 11500 * 45 / 100,
            "total removed {total_removed} exceeds 45% cap; warnings={warns2:?}"
        );
    }

    #[test]
    fn aggressive_round2_director_rules_pacing_framing_transitions_and_vad_filter() {
        let dir = tempfile::tempdir().unwrap();
        let agg = SpeedStrategy {
            trim_aggressiveness: "aggressive".into(),
            ..Default::default()
        };
        let op = |index, action: &str| Opinion {
            index,
            action: action.into(),
            emotion: "平淡".into(),
            preserve_pause: false,
            reason: "测试".into(),
            action_ms: -1,
            preset: "auto".into(),
        };

        // 1. 景别感知（特写比远景裁得更紧）+ 视觉曲线滑窗锁定后段动作 + 换场/time_jumps/转场保护
        let mut p = multi_clip_project(dir.path(), &[4000, 4000, 5000, 3000, 2000]);
        p.tracks[0].clips[0].cloud_ref = Some(CloudClipRef {
            scene_position: 0,
            shot_framings: vec!["特写".into()],
            ..Default::default()
        });
        p.tracks[0].clips[1].cloud_ref = Some(CloudClipRef {
            scene_position: 1,
            shot_framings: vec!["远景".into()],
            ..Default::default()
        });
        p.tracks[0].clips[2].cloud_ref = Some(CloudClipRef {
            scene_position: 1,
            ..Default::default()
        });
        // 镜 3 带 fadewhite 转场，禁裁镜首且禁整删；并在镜 1 后加 time_jump 保护镜 2
        p.tracks[0].clips[3].transition = Some("fadewhite".into());
        p.tracks[0].clips[3].transition_duration_ms = Some(300);
        let c1_id = p.tracks[0].clips[1].clip_id.clone();
        p.time_jumps.push(super::super::model::TimeJumpInsert {
            insert_id: "tj1".into(),
            after_clip_id: c1_id,
            mode: "short_black_card".into(),
            black_duration_ms: 500,
            card_duration_ms: 0,
            time_text: "次日".into(),
            location_text: String::new(),
            dedupe_scene_card: true,
        });
        // 镜 2 有后段强动作曲线 (3200..4400 -> timeline 11200..12400)
        let mut late_profile = vec![0.01_f32; 50];
        for b in 32..44 {
            late_profile[b] = 0.45;
        }
        let motions = vec![
            Some(Motion { strength: 0.02, mean_strength: 0.01, ..Motion::default() }),
            Some(Motion { strength: 0.02, mean_strength: 0.01, ..Motion::default() }),
            Some(Motion { strength: 0.45, mean_strength: 0.12, profile: late_profile, ..Motion::default() }),
            Some(Motion { strength: 0.01, mean_strength: 0.005, ..Motion::default() }),
            Some(Motion { strength: 0.01, mean_strength: 0.005, ..Motion::default() }),
        ];
        let w = windows(&p, &agg, &[]).unwrap();
        let rev = Review {
            story: "景别与视觉核心".into(),
            appearances: vec![],
            remove: vec![],
            aggressive_remove_shots: vec![
                codex_cut::AggressiveRemoveShot { index: 1, reason: "换场首镜不可整删".into() },
                codex_cut::AggressiveRemoveShot { index: 3, reason: "带转场不可整删".into() },
            ],
            aggressive_trim_shots: vec![],
            shots: vec![
                op(0, "主角眼神"),
                op(1, "府邸全景"),
                op(2, "拔刀动作"),
                op(3, "回忆闪白"),
                op(4, "尾镜"),
            ],
        };
        let (cuts, _) = safe_removals(&p, &agg, &w, &rev, &[], &motions, &AggressiveContext::default());
        let kept_len = |s: u64, e: u64| {
            let cut_sum: u64 = cuts
                .iter()
                .filter(|c| overlaps(c.start_ms, c.end_ms, s, e))
                .map(|c| c.end_ms.min(e).saturating_sub(c.start_ms.max(s)))
                .sum();
            e - s - cut_sum
        };
        let closeup_kept = kept_len(0, 4000);
        let wide_kept = kept_len(4000, 8000);
        assert!(
            closeup_kept < wide_kept,
            "close-up ({closeup_kept}ms) should be trimmed tighter than wide establishing shot ({wide_kept}ms): {cuts:?}"
        );
        // 换场首镜 1 不可整删
        assert!(wide_kept >= 1200, "scene opener shot 1 must not be whole-deleted: {cuts:?}");
        // 镜 2 后段动作 11200..12400 必须保留
        assert!(
            !cuts.iter().any(|c| overlaps(c.start_ms, c.end_ms, 11200, 12400)),
            "late action in shot 2 (11200..12400) must be preserved: {cuts:?}"
        );
        // 镜 3 (13000..16000) 带 fadewhite 转场：头 300ms 不得裁切且不得整删
        assert!(
            !cuts.iter().any(|c| overlaps(c.start_ms, c.end_ms, 13000, 13300)),
            "transition head must be protected: {cuts:?}"
        );
        assert!(is_scene_opener(&p, &w, 2), "shot after time_jump must be scene opener");

        // 2. 严格防跳切镜内冷场：1.3s 间隔不裁；>=1.6s 但冷场内有运动不裁；>=1.6s 且真正静态才裁
        let mut p_gap = multi_clip_project(dir.path(), &[5000, 5000, 2000]);
        p_gap.subtitles = vec![
            // 镜 0 (0..5000): 间隔 1300ms (1000..2300) -> 不裁
            SubtitleCue { words: Vec::new(), avoid_margin_bp: None, cue_id: "g1".into(), start_ms: 400, end_ms: 1000, text: "甲".into(), role: "dialogue".into(), speaker: None, typo_hint: None },
            SubtitleCue { words: Vec::new(), avoid_margin_bp: None, cue_id: "g2".into(), start_ms: 2300, end_ms: 3000, text: "乙".into(), role: "dialogue".into(), speaker: None, typo_hint: None },
            // 镜 1 (5000..10000): 间隔 2000ms (6000..8000) 但内部有运动 0.12 -> 不裁
            SubtitleCue { words: Vec::new(), avoid_margin_bp: None, cue_id: "g3".into(), start_ms: 5400, end_ms: 6000, text: "丙".into(), role: "dialogue".into(), speaker: None, typo_hint: None },
            SubtitleCue { words: Vec::new(), avoid_margin_bp: None, cue_id: "g4".into(), start_ms: 8000, end_ms: 8800, text: "丁".into(), role: "dialogue".into(), speaker: None, typo_hint: None },
        ];
        let mut moving_gap = vec![0.01_f32; 50];
        moving_gap[18] = 0.12;
        let wg = windows(&p_gap, &agg, &[(400, 1000), (2300, 3000), (5400, 6000), (8000, 8800)]).unwrap();
        let rev_g = Review {
            story: "防跳切".into(),
            appearances: vec![],
            remove: vec![],
            aggressive_remove_shots: vec![],
            aggressive_trim_shots: vec![],
            shots: vec![op(0, "对白"), op(1, "对白运动"), op(2, "尾")],
        };
        let (cuts_g, _) = safe_removals(
            &p_gap,
            &agg,
            &wg,
            &rev_g,
            &[(400, 1000), (2300, 3000), (5400, 6000), (8000, 8800)],
            &[
                Some(Motion { strength: 0.01, mean_strength: 0.01, profile: vec![0.01; 50], ..Motion::default() }),
                Some(Motion { strength: 0.12, mean_strength: 0.02, profile: moving_gap, ..Motion::default() }),
                None,
            ],
            &AggressiveContext::default(),
        );
        assert!(
            !cuts_g.iter().any(|c| overlaps(c.start_ms, c.end_ms, 1000, 2300)),
            "1.3s gap inside shot must not jump-cut: {cuts_g:?}"
        );
        assert!(
            !cuts_g.iter().any(|c| overlaps(c.start_ms, c.end_ms, 6000, 8000)),
            "moving gap inside shot must not jump-cut: {cuts_g:?}"
        );

        // 3. 防闪帧吸附绝不推翻声学谷值退让（活跃轻尾音在距镜首 150ms 处仍被保护）
        let mut p_ac = multi_clip_project(dir.path(), &[3000, 2000]);
        p_ac.subtitles.push(SubtitleCue {
            words: Vec::new(), avoid_margin_bp: None,
            cue_id: "ac1".into(),
            start_ms: 400,
            end_ms: 1500,
            text: "轻声起".into(),
            role: "dialogue".into(),
            speaker: None,
            typo_hint: None,
        });
        let w_ac = windows(&p_ac, &agg, &[(400, 1500)]).unwrap();
        let mut bins_ac = Vec::new();
        for t in (0..3000).step_by(50) {
            let db = if (100..400).contains(&t) { -35.0 } else { -55.0 };
            bins_ac.push(TimelineAcousticBin { at_ms: t, db, floor_db: -55.0 });
        }
        let rev_ac = Review {
            story: "防推翻声学退让".into(),
            appearances: vec![],
            remove: vec![],
            aggressive_remove_shots: vec![],
            aggressive_trim_shots: vec![],
            shots: vec![op(0, "对白"), op(1, "尾")],
        };
        let (cuts_ac, _) = safe_removals(
            &p_ac,
            &agg,
            &w_ac,
            &rev_ac,
            &[(400, 1500)],
            &[None, None],
            &AggressiveContext { energy_bins: bins_ac, ..Default::default() },
        );
        assert!(
            !cuts_ac.iter().any(|c| overlaps(c.start_ms, c.end_ms, 100, 400)),
            "anti-flash must not overwrite vocal tail protection in 100..400ms: {cuts_ac:?}"
        );

        // 4. 场次自适应节奏（Fast vs Calm & preserve_pause）+ ScriptContext 绑定
        let mut p_pace = multi_clip_project(dir.path(), &[3000, 3000, 2000]);
        let mut sc = super::super::script_analysis::tests::example(&p_pace);
        sc.scenes = vec![
            super::super::script_context::ScriptScene {
                title: "急促冲突".into(),
                mood: "激烈".into(),
                position: 0,
                direction: Some(super::super::script_context::SceneDirection {
                    beat: "争吵".into(),
                    intent: "逼问".into(),
                    pace: "fast".into(),
                    edit_hint: "紧凑".into(),
                    preserve_pause: false,
                    music_profile: "standoff".into(),
                    intensity: 80,
                    music_reason: "冲突".into(),
                    conflict_level: Some(85),
                    ..Default::default()
                }),
                ..Default::default()
            },
            super::super::script_context::ScriptScene {
                title: "沉静留白".into(),
                mood: "凝重".into(),
                position: 3750,
                direction: Some(super::super::script_context::SceneDirection {
                    beat: "沉默".into(),
                    intent: "余韵".into(),
                    pace: "calm".into(),
                    edit_hint: "保留".into(),
                    preserve_pause: true,
                    music_profile: "silence".into(),
                    intensity: 0,
                    music_reason: "留白".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
        ];
        p_pace.script_context = Some(sc);
        assert!(
            super::super::script_context::current(&p_pace).is_some(),
            "test script_context must be valid codex context"
        );
        p_pace.subtitles = vec![
            SubtitleCue { words: Vec::new(), avoid_margin_bp: None, cue_id: "p1".into(), start_ms: 600, end_ms: 1400, text: "说".into(), role: "dialogue".into(), speaker: None, typo_hint: None },
        ];
        let wp = windows(&p_pace, &agg, &[(600, 1400)]).unwrap();
        let pf0 = resolve_window_pacing(&p_pace, &wp, 0);
        let pf1 = resolve_window_pacing(&p_pace, &wp, 1);
        assert_eq!(pf0.mood, SceneMoodPace::Fast);
        assert!(pf1.preserve_scene_pause && pf1.mood == SceneMoodPace::Calm);
        assert!(pf0.head_pad_ms < pf1.head_pad_ms);
        let rev_p = Review {
            story: "场次节奏".into(),
            appearances: vec![],
            remove: vec![],
            aggressive_remove_shots: vec![codex_cut::AggressiveRemoveShot { index: 1, reason: "留白不可删".into() }],
            aggressive_trim_shots: vec![],
            shots: vec![op(0, "急促"), op(1, "空镜"), op(2, "尾")],
        };
        let (cuts_p, _) = safe_removals(&p_pace, &agg, &wp, &rev_p, &[(600, 1400)], &[None, None, None], &AggressiveContext::default());
        assert!(
            !cuts_p.iter().any(|c| overlaps(c.start_ms, c.end_ms, 3000, 6000)),
            "scene preserve_pause must block trimming & deleting shot 1: {cuts_p:?}"
        );

        // 5. 防连续机械碎切：4 个连续过场镜不会全部压到 <= 1150ms
        let p_run = multi_clip_project(dir.path(), &[1800, 3000, 3000, 3000, 3000, 2000]);
        let wr = windows(&p_run, &agg, &[]).unwrap();
        let rev_r = Review {
            story: "防机械碎切".into(),
            appearances: vec![],
            remove: vec![],
            aggressive_remove_shots: vec![],
            aggressive_trim_shots: vec![],
            shots: vec![
                op(0, "开场"),
                op(1, "走廊过场"),
                op(2, "走廊过场"),
                op(3, "走廊过场"),
                op(4, "走廊过场"),
                op(5, "尾镜"),
            ],
        };
        let (cuts_r, _) = safe_removals(
            &p_run,
            &agg,
            &wr,
            &rev_r,
            &[],
            &vec![Some(Motion { strength: 0.2, mean_strength: 0.1, ..Motion::default() }); 6],
            &AggressiveContext::default(),
        );
        let kept_durs: Vec<u64> = (1..=4)
            .map(|i| {
                let (s, e) = (wr[i].start, wr[i].end);
                let c: u64 = cuts_r
                    .iter()
                    .filter(|cut| overlaps(cut.start_ms, cut.end_ms, s, e))
                    .map(|cut| cut.end_ms.min(e).saturating_sub(cut.start_ms.max(s)))
                    .sum();
                e - s - c
            })
            .collect();
        let short_count = kept_durs.iter().filter(|&&d| d <= 1150).count();
        assert!(
            short_count < 4,
            "consecutive non-dialogue shots must not all be chopped <=1150ms: {kept_durs:?}"
        );

        // 6. 非对白镜 AI 配乐 VAD 抗误判：带字幕工程中，持续高覆盖底噪或配乐重叠不污染为对白
        let clip_bins: Vec<TimelineAcousticBin> = (0..3000)
            .step_by(50)
            .map(|t| TimelineAcousticBin { at_ms: t, db: -29.0, floor_db: -42.0 })
            .collect();
        let (d_vad_music, h_vad_music) = filter_clip_vad_for_dialogue(
            0,
            3000,
            false,
            true,
            &[(200, 1200)],
            &clip_bins,
            &[(0, 3000)],
            -42.0,
        );
        assert!(d_vad_music.is_empty() && h_vad_music.is_empty());

        let (d_vad_cov, h_vad_cov) = filter_clip_vad_for_dialogue(
            0,
            3000,
            false,
            true,
            &[(0, 2600)],
            &clip_bins,
            &[],
            -42.0,
        );
        assert!(d_vad_cov.is_empty() && h_vad_cov.is_empty());

        // 若是标记了对白的镜头，则完整保留全部 VAD 做零吞字保护
        let (d_vad_marked, h_vad_marked) = filter_clip_vad_for_dialogue(
            0,
            3000,
            true,
            true,
            &[(200, 1200)],
            &clip_bins,
            &[(0, 3000)],
            -42.0,
        );
        assert_eq!(d_vad_marked, vec![(200, 1200)]);
        assert_eq!(h_vad_marked, vec![(200, 1200)]);
    }

    #[test]
    fn fast_scene_with_preserve_pause_stays_fast_and_allows_non_dialogue_trim() {
        let dir = tempfile::tempdir().unwrap();
        let agg = SpeedStrategy {
            trim_aggressiveness: "aggressive".into(),
            ..Default::default()
        };
        let mut p = multi_clip_project(dir.path(), &[1800, 4200, 2000]);
        let mut sc = super::super::script_analysis::tests::example(&p);
        sc.scenes = vec![super::super::script_context::ScriptScene {
            title: "高潮冲突".into(),
            mood: "激昂".into(),
            position: 0,
            direction: Some(super::super::script_context::SceneDirection {
                beat: "当庭反击".into(),
                intent: "爽点推进".into(),
                pace: "fast".into(),
                edit_hint: "紧凑凌厉".into(),
                preserve_pause: true,
                music_profile: "standoff".into(),
                intensity: 95,
                music_reason: "高冲突对抗".into(),
                conflict_level: Some(98),
                action_level: Some(90),
                ..Default::default()
            }),
            ..Default::default()
        }];
        p.script_context = Some(sc);
        assert!(super::super::script_context::current(&p).is_some());

        let ws = windows(&p, &agg, &[]).unwrap();
        let pacing = resolve_window_pacing(&p, &ws, 1);
        assert_eq!(pacing.mood, SceneMoodPace::Fast);
        assert!(!pacing.preserve_scene_pause);

        let op = |index: usize, action: &str, preserve_pause: bool| Opinion {
            index,
            action: action.into(),
            emotion: "平淡".into(),
            preserve_pause,
            reason: "测试".into(),
            action_ms: -1,
            preset: "auto".into(),
        };
        let rev = Review {
            story: "高潮节奏".into(),
            appearances: vec![],
            remove: vec![],
            aggressive_remove_shots: vec![],
            aggressive_trim_shots: vec![],
            shots: vec![
                op(0, "开场", false),
                op(1, "拖沓走廊空镜", false),
                op(2, "尾镜", false),
            ],
        };
        let (cuts, _) = safe_removals(
            &p,
            &agg,
            &ws,
            &rev,
            &[],
            &[
                None,
                Some(Motion { strength: 0.2, mean_strength: 0.1, ..Motion::default() }),
                None,
            ],
            &AggressiveContext::default(),
        );
        assert!(
            cuts.iter().any(|c| overlaps(c.start_ms, c.end_ms, ws[1].start, ws[1].end)),
            "fast scene with preserve_pause=true must still allow Tier 4 trim on non-dialogue shot: {cuts:?}"
        );

        let rev_shot_pause = Review {
            shots: vec![
                op(0, "开场", false),
                op(1, "拖沓走廊空镜", true),
                op(2, "尾镜", false),
            ],
            ..rev
        };
        let (cuts_shot_pause, _) = safe_removals(
            &p,
            &agg,
            &ws,
            &rev_shot_pause,
            &[],
            &[
                None,
                Some(Motion { strength: 0.2, mean_strength: 0.1, ..Motion::default() }),
                None,
            ],
            &AggressiveContext::default(),
        );
        assert!(
            !cuts_shot_pause
                .iter()
                .any(|c| overlaps(c.start_ms, c.end_ms, ws[1].start, ws[1].end)),
            "per-shot preserve_pause=true must still protect shot 1: {cuts_shot_pause:?}"
        );
    }

    #[test]
    fn framing_target_ms_requires_single_framing_entry() {
        let dir = tempfile::tempdir().unwrap();
        let agg = SpeedStrategy {
            trim_aggressiveness: "aggressive".into(),
            ..Default::default()
        };
        let make_window = |framings: Vec<&str>| {
            let mut p = multi_clip_project(dir.path(), &[3000]);
            p.tracks[0].clips[0].cloud_ref = Some(CloudClipRef {
                episode_id: 7376,
                episode_number: 1,
                draft_id: "d1".into(),
                take_id: "t1".into(),
                shot_framings: framings.into_iter().map(String::from).collect(),
                ..Default::default()
            });
            windows(&p, &agg, &[]).unwrap().into_iter().next().unwrap()
        };

        assert_eq!(framing_target_ms(&make_window(vec!["大远景"])), Some((1750, 1350)));
        assert_eq!(framing_target_ms(&make_window(vec!["特写"])), Some((1050, 850)));
        assert_eq!(framing_target_ms(&make_window(vec!["大远景", "中近景"])), None);
        assert_eq!(framing_target_ms(&make_window(vec![])), None);
    }

    #[test]
    fn aggressive_walking_dialogue_trims_head_while_burst_peak_is_protected() {
        let dir = tempfile::tempdir().unwrap();
        let agg = SpeedStrategy {
            trim_aggressiveness: "aggressive".into(),
            ..Default::default()
        };
        let op = |index: usize, action: &str| Opinion {
            index,
            action: action.into(),
            emotion: "平淡".into(),
            preserve_pause: false,
            reason: "测试".into(),
            action_ms: -1,
            preset: "auto".into(),
        };
        // 镜 0: 3500ms 持续走位对白镜，subtitle 在 1000..3000 -> 应裁镜首留白
        // 镜 1: 3500ms 爆发动作对白镜，peak_ms=300 (绝对 3800)，subtitle 在 1200..3000 (4700..6500) -> 保护峰值不裁镜首
        let mut p = multi_clip_project(dir.path(), &[3500, 3500, 2000]);
        p.subtitles = vec![
            SubtitleCue {
                words: Vec::new(), avoid_margin_bp: None,
                cue_id: "w1".into(),
                start_ms: 1000,
                end_ms: 3000,
                text: "边走边说".into(),
                role: "dialogue".into(),
                speaker: None,
                typo_hint: None,
            },
            SubtitleCue {
                words: Vec::new(), avoid_margin_bp: None,
                cue_id: "w2".into(),
                start_ms: 4700,
                end_ms: 6500,
                text: "拔剑喝问".into(),
                role: "dialogue".into(),
                speaker: None,
                typo_hint: None,
            },
        ];
        let ws = windows(&p, &agg, &[(1000, 3000), (4700, 6500)]).unwrap();
        let rev = Review {
            story: "走位与爆发".into(),
            appearances: vec![],
            remove: vec![],
            aggressive_remove_shots: vec![],
            aggressive_trim_shots: vec![],
            shots: vec![op(0, "边走边说"), op(1, "拔剑"), op(2, "尾镜")],
        };
        let motions = vec![
            Some(Motion {
                strength: 0.45,
                mean_strength: 0.35,
                profile: vec![0.35; 35],
                ..Motion::default()
            }),
            Some(Motion {
                strength: 0.65,
                mean_strength: 0.08,
                peak_ms: Some(300),
                ..Motion::default()
            }),
            None,
        ];
        let (cuts, _) = safe_removals(
            &p,
            &agg,
            &ws,
            &rev,
            &[(1000, 3000), (4700, 6500)],
            &motions,
            &AggressiveContext::default(),
        );
        assert!(
            cuts.iter().any(|c| c.start_ms == 0 && c.end_ms >= 700),
            "walking dialogue shot should trim head dead air: {cuts:?}"
        );
        assert!(
            !cuts.iter().any(|c| overlaps(c.start_ms, c.end_ms, 3550, 4050)),
            "burst peak at 3800ms must remain protected: {cuts:?}"
        );
    }

    #[test]
    fn aggressive_cross_shot_bleed_only_keeps_safe_head_and_trims_tail() {
        let dir = tempfile::tempdir().unwrap();
        let agg = SpeedStrategy {
            trim_aggressiveness: "aggressive".into(),
            ..Default::default()
        };
        let op = |index: usize, action: &str| Opinion {
            index,
            action: action.into(),
            emotion: "平淡".into(),
            preserve_pause: false,
            reason: "测试".into(),
            action_ms: -1,
            preset: "auto".into(),
        };
        let mut p = multi_clip_project(dir.path(), &[2800, 2000]);
        p.subtitles = vec![SubtitleCue {
            words: Vec::new(), avoid_margin_bp: None,
            cue_id: "b1".into(),
            start_ms: 0,
            end_ms: 150,
            text: "尾音".into(),
            role: "dialogue".into(),
            speaker: None,
            typo_hint: None,
        }];
        let ws = windows(&p, &agg, &[(0, 150)]).unwrap();
        let rev = Review {
            story: "跨镜尾音".into(),
            appearances: vec![],
            remove: vec![],
            aggressive_remove_shots: vec![],
            aggressive_trim_shots: vec![],
            shots: vec![op(0, "走位尾镜"), op(1, "尾镜")],
        };
        let (cuts, _) = safe_removals(
            &p,
            &agg,
            &ws,
            &rev,
            &[(0, 150)],
            &[None, None],
            &AggressiveContext::default(),
        );
        let tail_cut = cuts
            .iter()
            .find(|c| overlaps(c.start_ms, c.end_ms, 0, 2800))
            .expect("head-bleed-only shot should trim dead tail");
        assert!(
            tail_cut.start_ms >= 900,
            "surviving head must be >= 900ms (no flash frame): {tail_cut:?}"
        );
        assert!(
            tail_cut.end_ms - tail_cut.start_ms >= 1000,
            "dead tail cut should remove >= 1000ms: {tail_cut:?}"
        );
    }

    #[test]
    fn aggressive_continuous_motion_non_dialogue_uses_visual_core() {
        let dir = tempfile::tempdir().unwrap();
        let agg = SpeedStrategy {
            trim_aggressiveness: "aggressive".into(),
            ..Default::default()
        };
        let op = |index: usize, action: &str| Opinion {
            index,
            action: action.into(),
            emotion: "平淡".into(),
            preserve_pause: false,
            reason: "测试".into(),
            action_ms: -1,
            preset: "auto".into(),
        };
        let p = multi_clip_project(dir.path(), &[1800, 2600, 2000]);
        let mut prof = vec![0.20_f32; 26];
        for b in 10..16 {
            prof[b] = 0.40;
        }
        let ws = windows(&p, &agg, &[]).unwrap();
        let rev = Review {
            story: "持续运动非对白".into(),
            appearances: vec![],
            remove: vec![],
            aggressive_remove_shots: vec![],
            aggressive_trim_shots: vec![],
            shots: vec![op(0, "开场"), op(1, "拖沓过场"), op(2, "尾镜")],
        };
        let (cuts, _) = safe_removals(
            &p,
            &agg,
            &ws,
            &rev,
            &[],
            &[
                None,
                Some(Motion {
                    strength: 0.40,
                    mean_strength: 0.25,
                    active_start_ms: Some(0),
                    active_end_ms: Some(2600),
                    peak_ms: Some(1200),
                    profile: prof,
                    ..Motion::default()
                }),
                None,
            ],
            &AggressiveContext::default(),
        );
        assert!(
            cuts.iter().any(|c| overlaps(c.start_ms, c.end_ms, ws[1].start, ws[1].end)),
            "continuous-motion non-dialogue shot should fall through to find_best_visual_core: {cuts:?}"
        );
    }

    #[test]
    fn snap_cut_protects_interior_sharp_sfx_without_creating_jump_cuts() {
        let mut bins = Vec::new();
        for t in (88_000..90_000).step_by(50) {
            let db = if t == 88_700 || t == 88_750 {
                -23.0
            } else {
                -49.0
            };
            bins.push(TimelineAcousticBin {
                at_ms: t,
                db,
                floor_db: -52.0,
            });
        }

        // 1. Interior gap (snap both sides): avoids 88_600..88_900, picks longer right side 88_900..89_293.
        let r1 = snap_cut_to_quiet_boundary(88_593, 89_293, true, true, true, &bins)
            .expect("right quiet side should survive");
        assert!(
            !overlaps(r1.0, r1.1, 88_600, 88_900),
            "interior cut must not touch transient SFX guard zone: {r1:?}"
        );
        assert_eq!(r1, (88_900, 89_293));

        // 2. Head trim (snap_left=false, snap_right=true): stays anchored to 88_400, clamps end <= 88_600.
        let r2 = snap_cut_to_quiet_boundary(88_400, 89_293, false, true, true, &bins)
            .expect("head trim before SFX should survive");
        assert_eq!(r2, (88_400, 88_600));

        // 3. Tail trim (snap_left=true, snap_right=false): stays anchored to 89_400, clamps start >= 88_900.
        let r3 = snap_cut_to_quiet_boundary(88_593, 89_400, true, false, true, &bins)
            .expect("tail trim after SFX should survive");
        assert_eq!(r3, (88_900, 89_400));

        // 4. Transient centered so neither quiet side survives.
        let r4 = snap_cut_to_quiet_boundary(88_650, 88_850, true, true, true, &bins);
        assert!(r4.is_none(), "expected None when SFX consumes entire gap, got {r4:?}");
    }

    #[test]
    fn snap_cut_rejects_boundary_still_inside_active_speech_after_backoff() {
        // 800ms continuous active speech (exceeds 600ms backoff limit) followed by 600ms silence.
        let bins: Vec<TimelineAcousticBin> = (0..28)
            .map(|i| {
                let t = i * 50;
                TimelineAcousticBin {
                    at_ms: t,
                    db: if t < 800 { -18.0 } else { -50.0 },
                    floor_db: -52.0,
                }
            })
            .collect();
        // Tail trim snapping left starts at 0ms (deep inside 800ms speech): must reject rather than cut mid-speech.
        assert!(
            snap_cut_to_quiet_boundary(0, 1_400, true, false, true, &bins).is_none(),
            "must reject cut whose snapped left boundary stays inside active speech"
        );
        // Same if right edge stays inside >600ms active speech.
        let bins_r: Vec<TimelineAcousticBin> = (0..28)
            .map(|i| {
                let t = i * 50;
                TimelineAcousticBin {
                    at_ms: t,
                    db: if t >= 600 { -18.0 } else { -50.0 },
                    floor_db: -52.0,
                }
            })
            .collect();
        assert!(
            snap_cut_to_quiet_boundary(0, 1_400, false, true, true, &bins_r).is_none(),
            "must reject cut whose snapped right boundary stays inside active speech"
        );
    }

    #[test]
    fn aggressive_ignores_separated_a5_full_span_anchor_and_respects_preserve_scene_pause() {
        use super::super::script_context::{SceneDirection, ScriptScene};
        use super::super::model::AudioClip;

        let dir = tempfile::tempdir().unwrap();
        let mut p = multi_clip_project(dir.path(), &[4_000, 4_000]);
        p.subtitles = vec![SubtitleCue {
            words: Vec::new(), avoid_margin_bp: None,
            cue_id: "s1".into(),
            start_ms: 1_200,
            end_ms: 2_200,
            text: "这是一句台词".into(),
            role: "dialogue".into(),
            speaker: None,
            typo_hint: None,
        }];
        // Add full-episode MRX separated a5 clip: collect_aggressive_acoustics must NOT treat it as full anchor.
        p.audio_clips.push(AudioClip {
            word_anchor: None,
            clip_id: "sep_a5".into(),
            track_id: "a5".into(),
            label: "分离环境音效 (本地 MRX)".into(),
            path: "/tmp/nonexistent_sep_sfx.wav".into(),
            start_ms: 0,
            duration_ms: 8_000,
            source_in_ms: 0,
            source_duration_ms: 8_000,
            speed: 1.0,
            volume: 1.0,
            muted: false,
            locked: false,
            fade_in_ms: 0,
            fade_out_ms: 0,
            gain_points: vec![],
            subtitle_cue_id: None,
            voice_name: None,
            provider: Some("local_mrx_onnx".into()),
            stem_origin: Some("separated".into()),
            waveform_peaks: vec![],
        });
        let tools = super::super::ffmpeg::FfmpegTools {
            ffmpeg_bin: "ffmpeg".into(),
            ffprobe_bin: "ffprobe".into(),
            encoder: "libx264".into(),
        };
        let acoustics = collect_aggressive_acoustics(&p, &tools);
        assert!(
            !acoustics.ctx.audio_anchors.iter().any(|&(a, b)| a == 0 && b >= 7_500),
            "separated a5 stem must not produce a full-episode anchor: {:?}",
            acoustics.ctx.audio_anchors
        );

        // Preserve-scene-pause dialogue shot must NOT have its head or tail silence tightened in Tier 3.
        let mut sc = super::super::script_analysis::tests::example(&p);
        sc.scenes = vec![ScriptScene {
            title: "留白场".into(),
            mood: "悲伤".into(),
            position: 0,
            cue_id: None,
            scene_position: None,
            location: None,
            time_of_day: None,
            direction: Some(SceneDirection {
                beat: "留白".into(),
                intent: "余韵".into(),
                pace: "calm".into(),
                edit_hint: "保留".into(),
                preserve_pause: true,
                music_profile: "silence".into(),
                intensity: 0,
                music_reason: "留白".into(),
                ..Default::default()
            }),
        }];
        p.script_context = Some(sc);
        assert!(super::super::script_context::current(&p).is_some());
        let agg = SpeedStrategy {
            trim_aggressiveness: "aggressive".into(),
            ..Default::default()
        };
        let op = |index, action: &str| Opinion {
            index,
            action: action.into(),
            emotion: "平淡".into(),
            preserve_pause: false,
            reason: "测试".into(),
            action_ms: -1,
            preset: "auto".into(),
        };
        let wp = windows(&p, &agg, &[(1_200, 2_200)]).unwrap();
        assert!(resolve_window_pacing(&p, &wp, 0).preserve_scene_pause);
        let rev = Review {
            story: "留白保护".into(),
            appearances: vec![],
            remove: vec![],
            aggressive_remove_shots: vec![],
            aggressive_trim_shots: vec![],
            shots: vec![op(0, "对白"), op(1, "尾镜")],
        };
        let (cuts, _) = safe_removals(&p, &agg, &wp, &rev, &[(1_200, 2_200)], &[None, None], &acoustics.ctx);
        assert!(
            !cuts.iter().any(|c| overlaps(c.start_ms, c.end_ms, 0, 4_000)),
            "preserve_scene_pause must protect dialogue head/tail silence: {cuts:?}"
        );
    }

    #[test]
    fn aggressive_waste_edge_stub_never_produces_sub_40ms_decision() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = multi_clip_project(dir.path(), &[3_000, 3_000]);
        p.findings = vec![super::super::model::AuditFinding {
            finding_id: "f1".into(),
            kind: super::super::model::FindingKind::LeadingSilence,
            start_ms: 25,
            end_ms: 900,
            in_speech: false,
            safe_to_trim: true,
            confidence: 0.95,
            message: "片头静音".into(),
            suggested_action: "trim".into(),
        }];
        let agg = SpeedStrategy {
            trim_aggressiveness: "aggressive".into(),
            ..Default::default()
        };
        let op = |index, action: &str| Opinion {
            index,
            action: action.into(),
            emotion: "平淡".into(),
            preserve_pause: false,
            reason: "测试".into(),
            action_ms: -1,
            preset: "auto".into(),
        };
        let wp = windows(&p, &agg, &[]).unwrap();
        let rev = Review {
            story: "废片边缘".into(),
            appearances: vec![],
            remove: vec![0],
            aggressive_remove_shots: vec![],
            aggressive_trim_shots: vec![],
            shots: vec![op(0, "静音头"), op(1, "后续")],
        };
        let (cuts, _) = safe_removals(&p, &agg, &wp, &rev, &[], &[None, None], &AggressiveContext::default());
        assert!(
            cuts.iter().any(|c| c.start_ms == 0 && c.end_ms >= 900),
            "25ms left edge stub should snap to window start 0: {cuts:?}"
        );
        let kept = kept_windows(&wp, &cuts);
        for (_, kw) in &kept {
            assert!(
                kw.end - kw.start >= 40,
                "kept window must never be < 40ms: {kept:?}"
            );
        }
    }
}
