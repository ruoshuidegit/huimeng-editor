use std::collections::{BTreeSet, HashMap};
use std::path::Path;

use serde_json::{json, Value};

use super::draft::{execute_ops, merge_intervals, propose_draft, sanitize_gain_points};
use super::ffmpeg::{make_command, FfmpegTools};
use super::model::{
    push_project_snapshot, AudioClip, AudioMixSettings, EditOp, EditorError, GainPoint,
    ProjectFile, MAX_GAIN_POINTS,
};

#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct ScoringMixPatch {
    pub bgm_volume: f64,
    pub music_attack_ms: u64,
    pub music_release_ms: u64,
    pub music_bridge_gap_ms: u64,
    pub music_duck_db: f64,
}

/// 同步 `audio_mix` 核心总线音量/静音至 `audio_tracks`（a1/a2/a3），消除两处真源脱节。
pub(crate) fn sync_audio_tracks_from_mix(project: &mut ProjectFile) {
    if let Some(a1) = project.audio_tracks.iter_mut().find(|t| t.track_id == "a1") {
        a1.muted = project.audio_mix.mute_original_audio;
        a1.volume = project.audio_mix.original_volume;
    }
    if let Some(a2) = project.audio_tracks.iter_mut().find(|t| t.track_id == "a2") {
        a2.volume = project.audio_mix.dub_volume;
    }
    if let Some(a3) = project.audio_tracks.iter_mut().find(|t| t.track_id == "a3") {
        a3.volume = project.audio_mix.bgm_volume;
    }
}

/// 单一混音预设真源：为 `automix`、`story_music`、`scoring` 统一推导安全平滑的 `audio_mix` 参数。
/// 保留用户已显式调过的合理数值，仅在未设置 / 旧默认抽吸值 / 越界时标准化。
pub(crate) fn resolve_scoring_mix_defaults(
    mix: &AudioMixSettings,
    has_vocal_a3: bool,
    explicit_duck_db: Option<f64>,
) -> ScoringMixPatch {
    let bgm_volume = if (0.36..=1.35).contains(&mix.bgm_volume) {
        mix.bgm_volume
    } else {
        0.46
    };
    let music_attack_ms = mix.music_attack_ms.unwrap_or(500).clamp(250, 800);
    let music_release_ms = if mix.music_release_ms == 720 || mix.music_release_ms == 900 {
        1_200
    } else {
        mix.music_release_ms.clamp(200, 2000)
    };
    let music_bridge_gap_ms = mix.music_bridge_gap_ms.unwrap_or(4_500).clamp(1_500, 8_000);
    let music_duck_db = if let Some(explicit) = explicit_duck_db {
        explicit.clamp(2.0, 18.0)
    } else if mix.music_duck && mix.music_duck_db >= 9.0 {
        if has_vocal_a3 { 6.5 } else { 4.8 }
    } else if !has_vocal_a3 && mix.music_duck_db >= 6.4 {
        4.8
    } else {
        mix.music_duck_db.clamp(2.0, 18.0)
    };
    ScoringMixPatch {
        bgm_volume,
        music_attack_ms,
        music_release_ms,
        music_bridge_gap_ms,
        music_duck_db,
    }
}

fn is_auto_arranged_a3_clip(c: &AudioClip) -> bool {
    c.track_id == "a3"
        && (c.provider.as_deref() == Some("local_story_match")
            || c.stem_origin.as_deref().is_some_and(|s| {
                s.starts_with("dramatic_bgm:")
                    || s.starts_with("diegetic_music:")
                    || s.starts_with("vocal_song_")
            }))
}

pub(crate) fn original_music_spans_of(project: &ProjectFile) -> Vec<(u64, u64)> {
    project
        .last_analysis
        .as_ref()
        .and_then(|a| a.audio_classification.as_ref())
        .filter(|c| c.original_music_suspected)
        .map(|c| c.original_music_spans.clone())
        .unwrap_or_default()
}

pub(crate) fn build_original_music_conflict_points(
    clip_start_ms: u64,
    duration_ms: u64,
    original_music_spans: &[(u64, u64)],
) -> Vec<GainPoint> {
    if original_music_spans.is_empty() || duration_ms == 0 {
        return Vec::new();
    }
    let c_end = clip_start_ms.saturating_add(duration_ms);
    let mut raw_ov: Vec<(u64, u64)> = original_music_spans
        .iter()
        .copied()
        .filter_map(|(os, oe)| {
            let lo = clip_start_ms.max(os);
            let hi = c_end.min(oe);
            (hi > lo.saturating_add(500)).then(|| (lo - clip_start_ms, hi - clip_start_ms))
        })
        .collect();
    raw_ov.sort_by_key(|v| v.0);
    let mut overlaps: Vec<(u64, u64)> = Vec::new();
    for (rs, re) in raw_ov {
        if let Some(last) = overlaps
            .last_mut()
            .filter(|v| rs <= v.1.saturating_add(600))
        {
            last.1 = last.1.max(re);
        } else {
            overlaps.push((rs, re));
        }
    }
    if overlaps.is_empty() {
        return Vec::new();
    }
    let mut pts: Vec<(u64, f64)> = Vec::new();
    if overlaps[0].0 > 0 {
        pts.push((0, 1.0));
    }
    for (rs, re) in overlaps {
        let ramp_in = rs.saturating_sub(250);
        let ramp_out = (re.saturating_add(300)).min(duration_ms);
        if ramp_in > 0 && pts.last().is_none_or(|p| ramp_in > p.0) {
            pts.push((ramp_in, 1.0));
        }
        pts.push((rs, 0.28));
        pts.push((re, 0.28));
        if ramp_out < duration_ms {
            pts.push((ramp_out, 1.0));
        }
    }
    pts.push((duration_ms, 1.0));
    pts.sort_by_key(|(t_ms, _)| *t_ms);
    let mut dedup: Vec<(u64, f64)> = Vec::new();
    for (t_ms, lvl) in pts {
        if let Some(last) = dedup.last_mut().filter(|p| p.0 == t_ms) {
            last.1 = last.1.min(lvl);
        } else {
            dedup.push((t_ms, lvl));
        }
    }
    if dedup.len() > 24 {
        let last_pt = dedup.pop().unwrap();
        dedup.truncate(23);
        dedup.push(last_pt);
    }
    dedup
        .into_iter()
        .map(|(time_ms, level)| GainPoint { time_ms, level })
        .collect()
}

fn merge_conflict_gain_points(
    base: Vec<GainPoint>,
    conflict: &[GainPoint],
    audible_dur: u64,
) -> Vec<GainPoint> {
    if conflict.is_empty() {
        return base;
    }
    let mut ts = BTreeSet::new();
    for p in &base {
        ts.insert(p.time_ms.min(audible_dur));
    }
    for p in conflict {
        ts.insert(p.time_ms.min(audible_dur));
    }
    let sampled: Vec<GainPoint> = ts
        .into_iter()
        .map(|t| {
            let g_new = eval_gain_points_at(&base, t);
            let g_conf = eval_gain_points_at(conflict, t);
            let g = g_new.min(g_conf);
            GainPoint {
                time_ms: t,
                level: ((g * 1000.0).round() / 1000.0).clamp(0.0, 2.0),
            }
        })
        .collect();
    let capped = if sampled.len() <= MAX_GAIN_POINTS {
        sampled
    } else {
        (0..MAX_GAIN_POINTS)
            .map(|k| sampled[(k * (sampled.len() - 1)) / (MAX_GAIN_POINTS - 1)].clone())
            .collect()
    };
    sanitize_gain_points(capped, audible_dur).unwrap_or(base)
}

fn calibrate_clip_volume_for_bed(
    cur_clip_vol: f64,
    target_a3_bus_vol: f64,
    bgm_ref_db: f64,
    dlg_db: f64,
    is_diegetic: bool,
) -> Option<f64> {
    let bus = target_a3_bus_vol.max(0.05);
    let target_bed_db = if is_diegetic {
        (dlg_db - 5.5).clamp(-33.0, -19.0)
    } else {
        (dlg_db - 8.0).clamp(-35.5, -21.0)
    };
    let cur_bed_db = bgm_ref_db + 20.0 * (cur_clip_vol.max(0.05) * bus).log10();
    let delta_db = target_bed_db - cur_bed_db;
    if delta_db.abs() <= 0.6 {
        return None;
    }
    let adj_db = delta_db.clamp(-16.0, 10.0);
    // Clamp in effective total-gain space [0.06, 0.72] so bed loudness stays invariant across bgm_volume [0.36, 1.35]
    let min_clip_vol = (0.06 / bus).clamp(0.05, 0.18);
    let max_clip_vol = (0.72 / bus).clamp(0.65, 1.50);
    let v = (cur_clip_vol * 10f64.powf(adj_db / 20.0)).clamp(min_clip_vol, max_clip_vol);
    Some((v * 1000.0).round() / 1000.0)
}

fn apply_resolved_conflict_dips(
    gain_points: Vec<GainPoint>,
    clip: &AudioClip,
    audible_dur: u64,
    orig_music_spans: &[(u64, u64)],
) -> Vec<GainPoint> {
    let is_diegetic = clip
        .stem_origin
        .as_deref()
        .is_some_and(|s| s.starts_with("diegetic_music"));
    if is_auto_arranged_a3_clip(clip) {
        if !is_diegetic && !orig_music_spans.is_empty() {
            let conflict =
                build_original_music_conflict_points(clip.start_ms, audible_dur, orig_music_spans);
            return merge_conflict_gain_points(gain_points, &conflict, audible_dur);
        }
        return gain_points;
    }
    if !orig_music_spans.is_empty() {
        let conflict =
            build_original_music_conflict_points(clip.start_ms, audible_dur, orig_music_spans);
        merge_conflict_gain_points(gain_points, &conflict, audible_dur)
    } else if clip.gain_points.iter().any(|p| p.level <= 0.30) {
        let mut ts = BTreeSet::new();
        for p in &gain_points {
            ts.insert(p.time_ms.min(audible_dur));
        }
        for p in &clip.gain_points {
            ts.insert(p.time_ms.min(audible_dur));
        }
        let sampled: Vec<GainPoint> = ts
            .into_iter()
            .map(|t| {
                let g_new = eval_gain_points_at(&gain_points, t);
                let g_old = eval_gain_points_at(&clip.gain_points, t);
                let g = if g_old <= 0.30 { g_new.min(g_old) } else { g_new };
                GainPoint {
                    time_ms: t,
                    level: ((g * 1000.0).round() / 1000.0).clamp(0.0, 2.0),
                }
            })
            .collect();
        let capped = if sampled.len() <= MAX_GAIN_POINTS {
            sampled
        } else {
            (0..MAX_GAIN_POINTS)
                .map(|k| sampled[(k * (sampled.len() - 1)) / (MAX_GAIN_POINTS - 1)].clone())
                .collect()
        };
        sanitize_gain_points(capped, audible_dur).unwrap_or(gain_points)
    } else {
        gain_points
    }
}

/// 当 `audio_mix.music_duck` 从 `false` 切换为 `true` 时，消除先跑 `score arrange` 烘焙的对白闪避关键帧
/// 与后续动态闪避叠加导致的双重衰减（`BGM_INAUDIBLE_IN_MP4`）及抽吸起伏（`BGM_PUMPING_BURSTS`）。
pub(crate) fn on_music_duck_enabled(
    project: &mut ProjectFile,
    explicit_bgm_vol: bool,
    explicit_duck_db: bool,
) {
    let has_vocal_a3 = project.audio_clips.iter().any(|c| {
        c.track_id == "a3"
            && !c.muted
            && c.stem_origin
                .as_deref()
                .is_some_and(|s| s.starts_with("vocal_song_"))
    });
    if !explicit_duck_db && !has_vocal_a3 && project.audio_mix.music_duck_db >= 6.4 {
        project.audio_mix.music_duck_db = 4.8;
    }
    project.audio_mix.music_release_ms = project.audio_mix.music_release_ms.max(1_200);
    project.audio_mix.music_bridge_gap_ms = Some(
        project
            .audio_mix
            .music_bridge_gap_ms
            .unwrap_or(4_500)
            .max(4_500),
    );
    let has_baked_candidates = project
        .audio_clips
        .iter()
        .any(|c| is_auto_arranged_a3_clip(c) && !c.muted && !c.locked && !c.gain_points.is_empty());
    if !has_baked_candidates {
        sync_audio_tracks_from_mix(project);
        return;
    }
    let has_media_on_disk = project.audio_clips.iter().any(|c| {
        is_auto_arranged_a3_clip(c) && !c.muted && !c.locked && Path::new(&c.path).is_file()
    });
    if has_media_on_disk {
        if let Ok(tools) = super::ffmpeg::resolve_ffmpeg_tools() {
            let saved_bgm_vol = project.audio_mix.bgm_volume;
            let duck_db = project.audio_mix.music_duck_db;
            for clip in project
                .audio_clips
                .iter_mut()
                .filter(|c| is_auto_arranged_a3_clip(c) && !c.muted && !c.locked)
            {
                clip.gain_points.clear();
            }
            calibrate_a3_clips_in_place(&tools, project, Some(duck_db));
            if explicit_bgm_vol {
                project.audio_mix.bgm_volume = saved_bgm_vol;
                sync_audio_tracks_from_mix(project);
            }
            return;
        }
    }
    let orig_music_spans = original_music_spans_of(project);
    for clip in project
        .audio_clips
        .iter_mut()
        .filter(|c| is_auto_arranged_a3_clip(c) && !c.muted && !c.locked)
    {
        if clip.gain_points.len() >= 2 {
            let min_lvl = clip
                .gain_points
                .iter()
                .map(|p| p.level)
                .fold(f64::INFINITY, f64::min);
            let max_lvl = clip
                .gain_points
                .iter()
                .map(|p| p.level)
                .fold(f64::NEG_INFINITY, f64::max);
            if min_lvl <= 0.65 && max_lvl >= 0.80 {
                let is_diegetic = clip
                    .stem_origin
                    .as_deref()
                    .is_some_and(|s| s.starts_with("diegetic_music"));
                if !is_diegetic && !orig_music_spans.is_empty() {
                    clip.gain_points = build_original_music_conflict_points(
                        clip.start_ms,
                        clip.duration_ms,
                        &orig_music_spans,
                    );
                } else {
                    clip.gain_points.clear();
                }
            }
        }
    }
    sync_audio_tracks_from_mix(project);
}

pub(crate) fn apply_scoring_mix_patch(project: &mut ProjectFile, patch: &ScoringMixPatch) {
    project.audio_mix.bgm_volume = patch.bgm_volume;
    project.audio_mix.music_attack_ms = Some(patch.music_attack_ms);
    project.audio_mix.music_release_ms = patch.music_release_ms;
    project.audio_mix.music_bridge_gap_ms = Some(patch.music_bridge_gap_ms);
    if project.audio_mix.music_duck {
        project.audio_mix.music_duck_db = patch.music_duck_db;
    }
    sync_audio_tracks_from_mix(project);
}

pub(super) fn eval_gain_points_at(pts: &[GainPoint], t_ms: u64) -> f64 {
    if pts.is_empty() {
        return 1.0;
    }
    if t_ms <= pts[0].time_ms {
        return pts[0].level.clamp(0.0, 2.0);
    }
    if t_ms >= pts[pts.len() - 1].time_ms {
        return pts[pts.len() - 1].level.clamp(0.0, 2.0);
    }
    for w in pts.windows(2) {
        if t_ms >= w[0].time_ms && t_ms <= w[1].time_ms {
            let span = (w[1].time_ms.saturating_sub(w[0].time_ms)).max(1) as f64;
            let frac = (t_ms.saturating_sub(w[0].time_ms) as f64) / span;
            return (w[0].level + (w[1].level - w[0].level) * frac).clamp(0.0, 2.0);
        }
    }
    1.0
}

/// 裁剪并平移包络关键帧至相对窗口 `[win_start_ms, win_end_ms]`，在两端做精确线性插值避免边界阶跃。
pub fn slice_gain_points_window(
    pts: &[GainPoint],
    win_start_ms: u64,
    win_end_ms: u64,
) -> Vec<GainPoint> {
    if pts.is_empty() || win_end_ms <= win_start_ms {
        return Vec::new();
    }
    let dur = win_end_ms.saturating_sub(win_start_ms);
    let mut sorted = pts.to_vec();
    sorted.sort_by_key(|p| p.time_ms);
    let mut out = Vec::with_capacity(sorted.len().min(MAX_GAIN_POINTS) + 2);
    out.push(GainPoint {
        time_ms: 0,
        level: ((eval_gain_points_at(&sorted, win_start_ms) * 1000.0).round() / 1000.0).clamp(0.0, 2.0),
    });
    for pt in &sorted {
        if pt.time_ms > win_start_ms && pt.time_ms < win_end_ms {
            out.push(GainPoint {
                time_ms: pt.time_ms.saturating_sub(win_start_ms),
                level: ((pt.level * 1000.0).round() / 1000.0).clamp(0.0, 2.0),
            });
        }
    }
    out.push(GainPoint {
        time_ms: dur,
        level: ((eval_gain_points_at(&sorted, win_end_ms) * 1000.0).round() / 1000.0).clamp(0.0, 2.0),
    });
    if out.len() > MAX_GAIN_POINTS {
        let mut trimmed = Vec::with_capacity(MAX_GAIN_POINTS);
        for k in 0..MAX_GAIN_POINTS {
            let idx = (k * (out.len() - 1)) / (MAX_GAIN_POINTS - 1);
            trimmed.push(out[idx].clone());
        }
        out = trimmed;
    }
    sanitize_gain_points(out, dur).unwrap_or_default()
}

fn k_weight_biquad_step(samples: &[f32], stride: usize, offset: usize) -> Vec<f64> {
    const FS: f64 = 16_000.0;
    let f0_hs = 1681.97445_f64;
    let gain_db_hs = 3.99984_f64;
    let q_hs = 0.707175_f64;
    let a_hs = 10.0_f64.powf(gain_db_hs / 40.0);
    let w0_hs = 2.0 * std::f64::consts::PI * f0_hs / FS;
    let cos_hs = w0_hs.cos();
    let alpha_hs = w0_hs.sin() / (2.0 * q_hs);
    let two_sqrt_a_alpha = 2.0 * a_hs.sqrt() * alpha_hs;
    let hs_a0 = (a_hs + 1.0) - (a_hs - 1.0) * cos_hs + two_sqrt_a_alpha;
    let hs_b0 = (a_hs * ((a_hs + 1.0) + (a_hs - 1.0) * cos_hs + two_sqrt_a_alpha)) / hs_a0;
    let hs_b1 = (-2.0 * a_hs * ((a_hs - 1.0) + (a_hs + 1.0) * cos_hs)) / hs_a0;
    let hs_b2 = (a_hs * ((a_hs + 1.0) + (a_hs - 1.0) * cos_hs - two_sqrt_a_alpha)) / hs_a0;
    let hs_a1 = (2.0 * ((a_hs - 1.0) - (a_hs + 1.0) * cos_hs)) / hs_a0;
    let hs_a2 = ((a_hs + 1.0) - (a_hs - 1.0) * cos_hs - two_sqrt_a_alpha) / hs_a0;

    let f0_hp = 38.13547_f64;
    let q_hp = 0.500327_f64;
    let w0_hp = 2.0 * std::f64::consts::PI * f0_hp / FS;
    let cos_hp = w0_hp.cos();
    let alpha_hp = w0_hp.sin() / (2.0 * q_hp);
    let hp_a0 = 1.0 + alpha_hp;
    let hp_b0 = ((1.0 + cos_hp) * 0.5) / hp_a0;
    let hp_b1 = (-(1.0 + cos_hp)) / hp_a0;
    let hp_b2 = ((1.0 + cos_hp) * 0.5) / hp_a0;
    let hp_a1 = (-2.0 * cos_hp) / hp_a0;
    let hp_a2 = (1.0 - alpha_hp) / hp_a0;

    let (mut hs_x1, mut hs_x2, mut hs_y1, mut hs_y2) = (0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64);
    let (mut hp_x1, mut hp_x2, mut hp_y1, mut hp_y2) = (0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64);
    let frames = samples.len() / stride;
    let mut out = Vec::with_capacity(frames);
    for f in 0..frames {
        let x = samples[f * stride + offset] as f64;
        let y1 = hs_b0 * x + hs_b1 * hs_x1 + hs_b2 * hs_x2 - hs_a1 * hs_y1 - hs_a2 * hs_y2;
        hs_x2 = hs_x1;
        hs_x1 = x;
        hs_y2 = hs_y1;
        hs_y1 = y1;
        let y2 = hp_b0 * y1 + hp_b1 * hp_x1 + hp_b2 * hp_x2 - hp_a1 * hp_y1 - hp_a2 * hp_y2;
        hp_x2 = hp_x1;
        hp_x1 = y1;
        hp_y2 = hp_y1;
        hp_y1 = y2;
        out.push(y2);
    }
    out
}

/// Decode stereo 16kHz audio and return ITU-R BS.1770 dual-channel (`z_L + z_R`) 250ms loudness bins
/// referenced to `origin_ms`, eliminating the up-to-3dB mono downmix bias on wide stereo BGM.
pub fn decode_clip_k_weighted_bins_250ms(
    tools: &FfmpegTools,
    path: &Path,
    source_in_ms: u64,
    duration_ms: u64,
    origin_ms: u64,
    gain: f64,
    speed: f64,
) -> Vec<(u64, f64)> {
    const CHUNK_SAMPLES: usize = 4000;
    let clean = dunce::simplified(path);
    if !clean.is_file() || duration_ms == 0 || !gain.is_finite() || gain <= 0.0 {
        return Vec::new();
    }
    let spd = speed.clamp(0.25, 4.0);
    let src_in_s = source_in_ms as f64 / 1000.0;
    let dur_s = (duration_ms as f64 / 1000.0).clamp(0.05, 600.0);
    let Ok(out) = make_command(&tools.ffmpeg_bin)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-ss",
            &format!("{src_in_s:.3}"),
            "-t",
            &format!("{dur_s:.3}"),
            "-i",
        ])
        .arg(clean)
        .args(["-vn", "-ac", "2", "-ar", "16000", "-f", "s16le", "pipe:1"])
        .output()
    else {
        return Vec::new();
    };
    if !out.status.success() || out.stdout.len() < 4 {
        return Vec::new();
    }
    let scale = (gain / 32768.0) as f32;
    let samples: Vec<f32> = out
        .stdout
        .chunks_exact(2)
        .map(|c| i16::from_le_bytes([c[0], c[1]]) as f32 * scale)
        .collect();
    let zl = k_weight_biquad_step(&samples, 2, 0);
    let zr = k_weight_biquad_step(&samples, 2, 1);
    let frames = zl.len().min(zr.len());
    (0..frames)
        .step_by(CHUNK_SAMPLES)
        .map(|start| {
            let end = (start + CHUNK_SAMPLES).min(frames);
            let n = (end - start).max(1) as f64;
            let sum_l: f64 = zl[start..end].iter().map(|v| v * v).sum();
            let sum_r: f64 = zr[start..end].iter().map(|v| v * v).sum();
            // BS.1770 dual-channel sum: z_L + z_R (center-panned L=R matches stereo LUFS accurately)
            let mean_sq = (sum_l + sum_r) / n;
            let db = if mean_sq <= 1e-10 {
                -100.0
            } else {
                (-0.691 + 10.0 * mean_sq.log10()).clamp(-96.0, 12.0)
            };
            let src_off_ms = (start as f64) * 1000.0 / 16_000.0;
            let tl_off_ms = (src_off_ms / spd).round() as u64;
            (
                origin_ms.saturating_add(tl_off_ms),
                (db * 10.0).round() / 10.0,
            )
        })
        .collect()
}

/// Decode up to 600s of clip audio into 16kHz mono signed-16 PCM samples via FFmpeg pipe.
pub fn decode_clip_pcm_16k(
    tools: &FfmpegTools,
    path: &Path,
    source_in_ms: u64,
    duration_ms: u64,
) -> Vec<i16> {
    let clean = dunce::simplified(path);
    if !clean.is_file() || duration_ms == 0 {
        return Vec::new();
    }
    let src_in_s = source_in_ms as f64 / 1000.0;
    let dur_s = (duration_ms as f64 / 1000.0).clamp(0.05, 600.0);
    let ss_arg = format!("{src_in_s:.3}");
    let t_arg = format!("{dur_s:.3}");

    let Ok(out) = make_command(&tools.ffmpeg_bin)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-ss",
            &ss_arg,
            "-t",
            &t_arg,
            "-i",
        ])
        .arg(clean)
        .args(["-vn", "-ac", "1", "-ar", "16000", "-f", "s16le", "pipe:1"])
        .output()
    else {
        return Vec::new();
    };
    if !out.status.success() || out.stdout.len() < 2 {
        return Vec::new();
    }
    out.stdout
        .chunks_exact(2)
        .map(|c| i16::from_le_bytes([c[0], c[1]]))
        .collect()
}

/// Compute 250ms RMS energy bins in dBFS referenced to `origin_ms`.
pub fn compute_energy_bins_250ms(samples: &[i16], origin_ms: u64, gain: f64) -> Vec<(u64, f64)> {
    const CHUNK_SAMPLES: usize = 4000; // 250ms @ 16kHz
    if samples.is_empty() || !gain.is_finite() || gain <= 0.0 {
        return Vec::new();
    }
    let scale = gain / 32768.0;
    samples
        .chunks(CHUNK_SAMPLES)
        .enumerate()
        .map(|(i, chunk)| {
            let sum_sq: f64 = chunk
                .iter()
                .map(|&s| {
                    let v = (s as f64) * scale;
                    v * v
                })
                .sum();
            let mean_sq = sum_sq / (chunk.len().max(1) as f64);
            let db = 10.0 * (mean_sq + 1e-10).log10();
            (origin_ms.saturating_add((i as u64) * 250), (db * 10.0).round() / 10.0)
        })
        .collect()
}

/// Compute 250ms ITU-R BS.1770 K-weighted perceptual loudness bins (approx. LUFS)
/// referenced to `origin_ms`, eliminating bass/bright jumpiness across mixed BGM tracks.
pub fn compute_k_weighted_energy_bins_250ms(
    samples: &[i16],
    origin_ms: u64,
    gain: f64,
) -> Vec<(u64, f64)> {
    const CHUNK_SAMPLES: usize = 4000; // 250ms @ 16kHz
    if samples.is_empty() || !gain.is_finite() || gain <= 0.0 {
        return Vec::new();
    }
    const FS: f64 = 16_000.0;
    // Stage 1: High-shelf pre-emphasis (+4 dB above ~1.68 kHz, Audio EQ Cookbook bilinear transform)
    let f0_hs = 1681.97445_f64;
    let gain_db_hs = 3.99984_f64;
    let q_hs = 0.707175_f64;
    let a_hs = 10.0_f64.powf(gain_db_hs / 40.0);
    let w0_hs = 2.0 * std::f64::consts::PI * f0_hs / FS;
    let cos_hs = w0_hs.cos();
    let sin_hs = w0_hs.sin();
    let alpha_hs = sin_hs / (2.0 * q_hs);
    let two_sqrt_a_alpha = 2.0 * a_hs.sqrt() * alpha_hs;
    let hs_a0 = (a_hs + 1.0) - (a_hs - 1.0) * cos_hs + two_sqrt_a_alpha;
    let hs_b0 = (a_hs * ((a_hs + 1.0) + (a_hs - 1.0) * cos_hs + two_sqrt_a_alpha)) / hs_a0;
    let hs_b1 = (-2.0 * a_hs * ((a_hs - 1.0) + (a_hs + 1.0) * cos_hs)) / hs_a0;
    let hs_b2 = (a_hs * ((a_hs + 1.0) + (a_hs - 1.0) * cos_hs - two_sqrt_a_alpha)) / hs_a0;
    let hs_a1 = (2.0 * ((a_hs - 1.0) - (a_hs + 1.0) * cos_hs)) / hs_a0;
    let hs_a2 = ((a_hs + 1.0) - (a_hs - 1.0) * cos_hs - two_sqrt_a_alpha) / hs_a0;

    // Stage 2: RLB high-pass (~38.1 Hz) removing sub-audible rumble
    let f0_hp = 38.13547_f64;
    let q_hp = 0.500327_f64;
    let w0_hp = 2.0 * std::f64::consts::PI * f0_hp / FS;
    let cos_hp = w0_hp.cos();
    let alpha_hp = w0_hp.sin() / (2.0 * q_hp);
    let hp_a0 = 1.0 + alpha_hp;
    let hp_b0 = ((1.0 + cos_hp) * 0.5) / hp_a0;
    let hp_b1 = (-(1.0 + cos_hp)) / hp_a0;
    let hp_b2 = ((1.0 + cos_hp) * 0.5) / hp_a0;
    let hp_a1 = (-2.0 * cos_hp) / hp_a0;
    let hp_a2 = (1.0 - alpha_hp) / hp_a0;

    let (mut hs_x1, mut hs_x2, mut hs_y1, mut hs_y2) = (0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64);
    let (mut hp_x1, mut hp_x2, mut hp_y1, mut hp_y2) = (0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64);
    let scale = gain / 32768.0;

    samples
        .chunks(CHUNK_SAMPLES)
        .enumerate()
        .map(|(i, chunk)| {
            let mut sum_sq = 0.0_f64;
            for &s in chunk {
                let x = (s as f64) * scale;
                let y1 = hs_b0 * x + hs_b1 * hs_x1 + hs_b2 * hs_x2 - hs_a1 * hs_y1 - hs_a2 * hs_y2;
                hs_x2 = hs_x1;
                hs_x1 = x;
                hs_y2 = hs_y1;
                hs_y1 = y1;

                let y2 = hp_b0 * y1 + hp_b1 * hp_x1 + hp_b2 * hp_x2 - hp_a1 * hp_y1 - hp_a2 * hp_y2;
                hp_x2 = hp_x1;
                hp_x1 = y1;
                hp_y2 = hp_y1;
                hp_y1 = y2;

                sum_sq += y2 * y2;
            }
            let mean_sq = sum_sq / (chunk.len().max(1) as f64);
            let db = if mean_sq <= 1e-10 {
                -100.0
            } else {
                (-0.691 + 10.0 * mean_sq.log10()).clamp(-96.0, 12.0)
            };
            (
                origin_ms.saturating_add((i as u64) * 250),
                (db * 10.0).round() / 10.0,
            )
        })
        .collect()
}

/// Resolve discrete dialogue focus intervals for non-destructive BGM ducking & beat splits.
/// Prefer explicit `subtitles` + active `a2` dubbing clips; only fall back to sparse (`<85%`)
/// raw non-silent spans when no explicit dialogue cues exist (avoiding continuous foley lockouts).
pub fn dialogue_focus_spans(project: &ProjectFile) -> Vec<(u64, u64)> {
    let mut explicit: Vec<(u64, u64)> = Vec::new();
    for c in &project.audio_clips {
        // 排除全长分离人声干声，避免把整集静音/伴奏误当成 100% 连续对白
        if c.track_id == "a2"
            && !c.muted
            && c.duration_ms > 0
            && c.stem_origin.as_deref() != Some("separated")
        {
            explicit.push((c.start_ms, c.end_ms()));
        }
    }
    for sub in &project.subtitles {
        if sub.end_ms > sub.start_ms {
            explicit.push((sub.start_ms, sub.end_ms));
        }
    }
    if !explicit.is_empty() {
        return merge_intervals(explicit);
    }

    if !project.audio_mix.mute_original_audio {
        if let Some(analysis) = &project.last_analysis {
            let merged = merge_intervals(
                analysis
                    .non_silent_spans
                    .iter()
                    .copied()
                    .filter(|(s, e)| e > s)
                    .collect(),
            );
            let total_dur = project.total_duration_ms();
            let covered: u64 = merged.iter().map(|(s, e)| e - s).sum();
            if total_dur > 0 && (covered as f64) < (total_dur as f64) * 0.85 {
                return merged;
            }
        }
    }
    Vec::new()
}

pub fn collect_timeline_sound_context(
    tools: &FfmpegTools,
    project: &ProjectFile,
) -> (Vec<(u64, u64)>, Vec<(u64, f64)>) {
    let speech_spans = dialogue_focus_spans(project);

    let mut background_db: Vec<(u64, f64)> = Vec::new();
    if !project.audio_mix.mute_original_audio && project.audio_mix.original_volume > 0.01 {
        let orig_vol = project.audio_mix.original_volume.max(0.0);
        if let Some(v_track) = project.primary_video_track() {
            if !v_track.muted && v_track.volume > 0.01 {
                for clip in &v_track.clips {
                    if clip.muted || clip.duration_ms == 0 || clip.volume <= 0.01 {
                        continue;
                    }
                    let Some(asset) = project.find_media(&clip.media_id) else {
                        continue;
                    };
                    if !asset.has_audio {
                        continue;
                    }
                    let src_dur = clip.source_used_ms();
                    let gain = orig_vol * v_track.volume.max(0.0) * clip.volume.max(0.0);
                    background_db.extend(decode_clip_k_weighted_bins_250ms(
                        tools,
                        Path::new(&asset.path),
                        clip.source_in_ms,
                        src_dur,
                        clip.start_ms,
                        gain,
                        clip.speed,
                    ));
                }
            }
        }
    }

    let dub_vol = project.audio_mix.dub_volume.max(0.0);
    if dub_vol > 0.01 {
        for clip in &project.audio_clips {
            if clip.track_id == "a2" && !clip.muted && clip.duration_ms > 0 && clip.volume > 0.01
            {
                let gain = dub_vol * clip.volume.max(0.0);
                background_db.extend(decode_clip_k_weighted_bins_250ms(
                    tools,
                    Path::new(&clip.path),
                    clip.source_in_ms,
                    clip.effective_source_duration_ms(),
                    clip.start_ms,
                    gain,
                    clip.speed,
                ));
            }
        }
    }

    (speech_spans, background_db)
}

/// Generate up to `MAX_GAIN_POINTS` (32) piecewise-linear keyframes with early speech
/// attenuation (-160ms attack, +280ms recovery), ambient responsiveness, and pre-impact dip.
/// 按实际截取乐段测算门限参考响度与 2.3s 慢速起伏限幅（[-4.0, +2.6] dB），避免前奏过轻、副歌炸麦。
pub fn compute_phrase_swell_envelope_from_bins_250ms(bins: &[(u64, f64)]) -> (f64, Vec<f64>) {
    if bins.is_empty() {
        return (-18.0, Vec::new());
    }
    let dbs: Vec<f64> = bins.iter().map(|(_, db)| *db).collect();
    let powers: Vec<f64> = dbs.iter().map(|&db| 10.0_f64.powf(db / 10.0)).collect();
    let mean_pow = powers.iter().sum::<f64>() / powers.len() as f64;
    let active_pows: Vec<f64> = powers
        .iter()
        .copied()
        .filter(|&p| p > 1e-7 && p > mean_pow * 0.1)
        .collect();
    let ref_pow = if active_pows.is_empty() {
        mean_pow.max(1e-7)
    } else {
        active_pows.iter().sum::<f64>() / active_pows.len() as f64
    };
    let ref_db = 10.0 * ref_pow.log10();

    // 17 格 × 250ms ≈ 4.25s 宏观乐句滑窗 + 仅抑制 > +3.2 dB 极端合奏炸峰，保留音乐原本的律动与呼吸
    let half = 8usize;
    let trims: Vec<f64> = (0..dbs.len())
        .map(|i| {
            let lo = i.saturating_sub(half);
            let hi = (i + half + 1).min(dbs.len());
            let local_pow = powers[lo..hi].iter().sum::<f64>() / (hi - lo) as f64;
            let local_db = 10.0 * local_pow.max(1e-7).log10();
            let mut trim = ((ref_db - local_db) * 0.46).clamp(-4.2, 1.6);

            let f_lo = i.saturating_sub(1);
            let f_hi = (i + 2).min(dbs.len());
            let fast_pow = powers[f_lo..f_hi].iter().sum::<f64>() / (f_hi - f_lo) as f64;
            let fast_db = 10.0 * fast_pow.max(1e-7).log10();
            if fast_db > ref_db + 3.2 {
                trim -= ((fast_db - (ref_db + 3.2)) * 0.65).min(3.2);
            }
            trim.clamp(-5.5, 1.6)
        })
        .collect();
    (ref_db, trims)
}

pub fn compute_phrase_swell_envelope_250ms(bgm_pcm_16k: &[i16]) -> (f64, Vec<f64>) {
    let bins = compute_k_weighted_energy_bins_250ms(bgm_pcm_16k, 0, 1.0);
    compute_phrase_swell_envelope_from_bins_250ms(&bins)
}

pub fn build_bgm_envelope_curve(
    duration_ms: u64,
    clip_start_ms: u64,
    background_db: &[(u64, f64)],
    speech_spans: &[(u64, u64)],
    profile: &str,
    duck_db: f64,
    impact_ms: Option<u64>,
) -> (u64, u64, Vec<GainPoint>) {
    build_bgm_envelope_curve_with_options(
        duration_ms,
        clip_start_ms,
        background_db,
        speech_spans,
        profile,
        duck_db,
        impact_ms,
        false,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn build_bgm_envelope_curve_with_options(
    duration_ms: u64,
    clip_start_ms: u64,
    background_db: &[(u64, f64)],
    speech_spans: &[(u64, u64)],
    profile: &str,
    duck_db: f64,
    impact_ms: Option<u64>,
    is_vocal_song: bool,
    phrase_swell_trim_db: Option<&[f64]>,
) -> (u64, u64, Vec<GainPoint>) {
    if duration_ms < 40 {
        return (0, 0, Vec::new());
    }

    let is_acute = profile == "acute";
    let (rise_cap, fall_cap, low, high) = match profile {
        "calm" => (800u64, 600u64, 0.40_f64, 0.90_f64),
        "acute" => (120u64, 320u64, 0.55_f64, 1.12_f64),
        _ => (400u64, 480u64, 0.48_f64, 1.00_f64),
    };
    let rise_ms = (duration_ms / 3).min(rise_cap);
    let fall_ms = (duration_ms / 3).min(fall_cap);
    let clean_duck_db = duck_db.clamp(2.0, 18.0);

    // 稳态戏剧 BGM 模式：开启动态避让时（speech_spans 为空），使用全时长自适应步长 + 贪心误差抽样，
    // 在 MAX_GAIN_POINTS (32) 上限内完整覆盖 0..duration_ms，杜绝 60s 后包络截断。
    if speech_spans.is_empty() {
        let fade_in_ms = rise_ms.min(600).min(duration_ms);
        let fade_out_ms = fall_ms.min(800).min(duration_ms.saturating_sub(fade_in_ms));
        let Some(trims) = phrase_swell_trim_db.filter(|t| !t.is_empty()) else {
            return (fade_in_ms, fade_out_ms, Vec::new());
        };
        let n_bins = trims.len();
        let sample_times: Vec<u64> = {
            let mut ts = Vec::new();
            let grid_step_ms = (duration_ms / 120).max(250);
            let mut t = 0u64;
            while t < duration_ms {
                ts.push(t);
                t = t.saturating_add(grid_step_ms);
            }
            ts.push(duration_ms);
            ts
        };
        let sample_levels: Vec<f64> = sample_times
            .iter()
            .map(|&t| {
                let bin = if duration_ms == 0 || n_bins <= 1 {
                    0
                } else {
                    let frac = (t as f64 / duration_ms as f64).clamp(0.0, 1.0);
                    ((frac * (n_bins - 1) as f64).round() as usize).min(n_bins - 1)
                };
                let db = trims[bin].clamp(-4.8, 1.6);
                (10.0_f64.powf(db / 20.0)).clamp(0.52, 1.20)
            })
            .collect();
        let n = sample_times.len();
        let mut keep: BTreeSet<usize> = BTreeSet::new();
        keep.insert(0);
        if n > 1 {
            keep.insert(n - 1);
        }
        // 先均匀播种 8 个锚点确保长曲尾段必有采样，再以最大误差贪心补足到 MAX_GAIN_POINTS
        if n > 2 {
            let seed_anchors = 8usize.min(MAX_GAIN_POINTS - 2);
            for k in 1..seed_anchors {
                let idx = (k * (n - 1)) / seed_anchors;
                keep.insert(idx);
            }
        }
        while keep.len() < MAX_GAIN_POINTS && keep.len() < n {
            let keys: Vec<usize> = keep.iter().copied().collect();
            let mut best_idx = 0usize;
            let mut max_err = -1.0_f64;
            for seg in keys.windows(2) {
                let (k0, k1) = (seg[0], seg[1]);
                let (t0, t1) = (sample_times[k0] as f64, sample_times[k1] as f64);
                let (v0, v1) = (sample_levels[k0], sample_levels[k1]);
                let span = (t1 - t0).max(1.0);
                for idx in (k0 + 1)..k1 {
                    let interp = v0 + (v1 - v0) * ((sample_times[idx] as f64 - t0) / span);
                    let err = (sample_levels[idx] - interp).abs();
                    if err > max_err {
                        max_err = err;
                        best_idx = idx;
                    }
                }
            }
            if max_err <= 0.015 {
                break;
            }
            keep.insert(best_idx);
        }
        let macro_pts: Vec<GainPoint> = keep
            .into_iter()
            .map(|idx| GainPoint {
                time_ms: sample_times[idx],
                level: ((sample_levels[idx] * 1000.0).round() / 1000.0).clamp(0.52, 1.20),
            })
            .collect();
        let clean_pts = sanitize_gain_points(macro_pts, duration_ms).unwrap_or_default();
        return (fade_in_ms, fade_out_ms, clean_pts);
    }

    let mut times_set: BTreeSet<u64> = BTreeSet::new();
    times_set.insert(0);
    times_set.insert(duration_ms);
    times_set.insert(rise_ms);
    times_set.insert(duration_ms.saturating_sub(fall_ms));

    let mut grid_t = 0u64;
    while grid_t <= duration_ms {
        times_set.insert(grid_t);
        grid_t = grid_t.saturating_add(250);
    }

    let clip_end_abs = clip_start_ms.saturating_add(duration_ms);
    for &(s, e) in speech_spans {
        if e.saturating_add(300) < clip_start_ms || s > clip_end_abs.saturating_add(200) {
            continue;
        }
        let rel_s = s.saturating_sub(clip_start_ms).min(duration_ms);
        let rel_e = e.saturating_sub(clip_start_ms).min(duration_ms);
        times_set.insert(rel_s.saturating_sub(280));
        times_set.insert(rel_s.saturating_sub(140));
        times_set.insert(rel_s);
        times_set.insert(rel_e);
        times_set.insert(rel_e.saturating_add(280).min(duration_ms));
    }

    if let Some(imp) = impact_ms {
        if imp < duration_ms {
            for off in [420u64, 180, 60, 0] {
                times_set.insert(imp.saturating_sub(off));
            }
        }
    }

    let mut noise_bins: HashMap<u64, f64> = HashMap::new();
    let mut bin_dbs: Vec<f64> = Vec::new();
    for &(t_bin, db) in background_db {
        if t_bin.saturating_add(250) < clip_start_ms || t_bin > clip_end_abs.saturating_add(250) {
            continue;
        }
        let bucket = t_bin / 250;
        noise_bins
            .entry(bucket)
            .and_modify(|prev| *prev = prev.max(db))
            .or_insert(db);
        if db > -70.0 {
            bin_dbs.push(db);
        }
    }
    bin_dbs.sort_by(|a, b| a.total_cmp(b));
    // 估计本段持续环境底噪基线（p25），防止暴雨/引擎等稳态环境声把整段 BGM 永久压死在低音量。
    let ambient_floor_db = if bin_dbs.len() >= 8 {
        bin_dbs[bin_dbs.len() / 4].max(-44.0)
    } else {
        -44.0
    };

    let times: Vec<u64> = times_set.into_iter().collect();
    let mut raw_eff_dbs: Vec<f64> = Vec::with_capacity(times.len());

    for &t in &times {
        let abs_t = clip_start_ms.saturating_add(t);
        let db = [-100i64, 0, 150]
            .iter()
            .filter_map(|&off| {
                let q = (abs_t as i64 + off).max(0) as u64 / 250;
                noise_bins.get(&q).copied()
            })
            .fold(-100.0_f64, f64::max);
        // 仅对显著高出稳态环境底噪（+6 dB 以上）的瞬态动作冲击做温和让位（最高 0.35 权重），
        // 持续雨声/引擎声本身不触发常态降音量；人声对白仍保持 1.0 完整闪避权重。
        let foreground_surge = ((db - (ambient_floor_db + 6.0)) / 18.0).clamp(0.0, 1.0);
        let voice = speech_spans
            .iter()
            .any(|&(s, e)| abs_t.saturating_add(280) >= s && abs_t <= e.saturating_add(280));
        let weight = (0.35 * foreground_surge).max(if voice { 1.0 } else { 0.0 });
        // 轻声台词自适应加深闪避（0 ~ +2.3 dB）；人声歌曲段偶发短台词额外多让 3.0 dB
        let soft_extra_db = if voice && db > -70.0 && db < -22.0 {
            ((-22.0 - db) * 0.36).clamp(0.0, 2.3)
        } else {
            0.0
        };
        let vocal_extra_db = if voice && is_vocal_song { 3.0 } else { 0.0 };
        let swell_db = phrase_swell_trim_db
            .and_then(|trims| trims.get((t / 250) as usize).copied())
            .unwrap_or(0.0);
        raw_eff_dbs.push(-(clean_duck_db + soft_extra_db + vocal_extra_db) * weight + swell_db);
    }

    // 5-tap 高斯核 [0.05, 0.20, 0.50, 0.20, 0.05] 平滑闪避曲线，消除呼吸抽吸感
    const GAUSS: [f64; 5] = [0.05, 0.20, 0.50, 0.20, 0.05];
    let n_eff = raw_eff_dbs.len();
    let mut values: Vec<f64> = Vec::with_capacity(n_eff);
    let mut env = 1.0_f64;
    for (i, &t) in times.iter().enumerate() {
        let mut smooth_eff_db = 0.0_f64;
        for (k, &w) in GAUSS.iter().enumerate() {
            let idx = (i as isize + k as isize - 2).clamp(0, n_eff.saturating_sub(1) as isize) as usize;
            smooth_eff_db += w * raw_eff_dbs[idx];
        }
        let target = 10.0_f64.powf(smooth_eff_db.clamp(-24.0, 4.0) / 20.0);
        env = target.min(env + 0.14);
        let mut point = high * env;

        if let Some(imp) = impact_ms {
            if imp < duration_ms && t < imp && (imp - t) < 420 {
                let dip = if is_acute { 0.34 } else { 0.22 };
                let ratio = ((420 - (imp - t)) as f64 / 220.0).min(1.0);
                point *= 1.0 - dip * ratio;
            }
        }
        if !speech_spans.is_empty() {
            if rise_ms > 0 && t < rise_ms {
                point *= low / high + (1.0 - low / high) * (t as f64 / rise_ms as f64);
            }
            if fall_ms > 0 && t > duration_ms - fall_ms {
                point *= 1.0 - 0.65 * ((t - (duration_ms - fall_ms)) as f64 / fall_ms as f64);
            }
        }
        values.push(point.clamp(0.05, 2.0));
    }

    let n = times.len();
    let mut keep: BTreeSet<usize> = BTreeSet::new();
    keep.insert(0);
    if n > 1 {
        keep.insert(n - 1);
    }

    while keep.len() < MAX_GAIN_POINTS && keep.len() < n {
        let keys: Vec<usize> = keep.iter().copied().collect();
        let mut best_idx = 0usize;
        let mut max_err = -1.0_f64;

        for seg in keys.windows(2) {
            let k0 = seg[0];
            let k1 = seg[1];
            let t0 = times[k0] as f64;
            let t1 = times[k1] as f64;
            let v0 = values[k0];
            let v1 = values[k1];
            let span = (t1 - t0).max(1.0);
            for idx in (k0 + 1)..k1 {
                let frac = (times[idx] as f64 - t0) / span;
                let interp = v0 + (v1 - v0) * frac;
                let err = (values[idx] - interp).abs();
                if err > max_err {
                    max_err = err;
                    best_idx = idx;
                }
            }
        }

        if max_err <= 0.025 {
            break;
        }
        keep.insert(best_idx);
    }

    let raw_pts: Vec<GainPoint> = keep
        .into_iter()
        .map(|idx| GainPoint {
            time_ms: times[idx],
            level: ((values[idx] * 1000.0).round() / 1000.0).clamp(0.0, 2.0),
        })
        .collect();
    let clean_pts = sanitize_gain_points(raw_pts, duration_ms).unwrap_or_default();

    let fade_in_ms = rise_ms.min(600).min(duration_ms);
    let fade_out_ms = fall_ms.min(800).min(duration_ms.saturating_sub(fade_in_ms));
    (fade_in_ms, fade_out_ms, clean_pts)
}

pub fn run_project_automix(
    tools: &FfmpegTools,
    project: &mut ProjectFile,
    params: &Value,
) -> Result<Value, EditorError> {
    let profile = params["profile"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("tense")
        .to_ascii_lowercase();
    if !matches!(profile.as_str(), "calm" | "tense" | "acute") {
        return Err(EditorError::invalid_input(format!(
            "不支持的混音强度档位 {profile}，仅支持 calm / tense / acute"
        )));
    }
    let explicit_duck_db = params
        .get("duck_db")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())
        .map(|v| v.clamp(2.0, 18.0));
    let has_vocal_a3 = project.audio_clips.iter().any(|c| {
        c.track_id == "a3"
            && !c.muted
            && c.stem_origin
                .as_deref()
                .is_some_and(|s| s.starts_with("vocal_song_"))
    });
    let mix_patch = resolve_scoring_mix_defaults(&project.audio_mix, has_vocal_a3, explicit_duck_db);
    let applied_duck_db = if project.audio_mix.music_duck {
        mix_patch.music_duck_db
    } else {
        explicit_duck_db.unwrap_or(project.audio_mix.music_duck_db).clamp(2.0, 18.0)
    };
    let seamless_bgm = project.audio_mix.bgm_seamless_non_overlap == Some(true);
    let effective_duck_db = if seamless_bgm {
        let floor_cap = project.audio_mix.bgm_floor_db.unwrap_or(-7.0).abs().clamp(2.0, 18.0);
        applied_duck_db.min(floor_cap)
    } else {
        applied_duck_db
    };
    let impact_abs_ms = params["impact_ms"].as_u64();
    let apply = params["apply"].as_bool().unwrap_or(false);
    let req_clip_id = params["clip_id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let targets: Vec<_> = if let Some(cid) = req_clip_id {
        let clip = project
            .audio_clips
            .iter()
            .find(|c| c.clip_id == cid)
            .ok_or_else(|| EditorError::not_found(format!("未找到音频片段: {cid}")))?;
        if clip.track_id != "a3" {
            return Err(EditorError::invalid_input("智能配乐混音只作用于 A3"));
        }
        if clip.locked {
            return Err(EditorError::locked_target(format!(
                "音频片段 {cid} 已锁定，无法执行智能混音"
            )));
        }
        vec![clip.clone()]
    } else {
        let all_bgm: Vec<_> = project
            .audio_clips
            .iter()
            .filter(|c| c.track_id == "a3")
            .cloned()
            .collect();
        if all_bgm.is_empty() {
            return Err(EditorError::invalid_input(
                "请先向 A3 轨道导入 BGM 配乐，再运行智能自动混音",
            ));
        }
        let unlocked: Vec<_> = all_bgm.into_iter().filter(|c| !c.locked).collect();
        if unlocked.is_empty() {
            return Err(EditorError::locked_target(
                "A3 轨道上的配乐片段均已锁定，请先解锁后再自动混音",
            ));
        }
        unlocked
    };

    let (speech_spans, background_db) = collect_timeline_sound_context(tools, project);
    let normalize_bed = params["normalize_bed"].as_bool().unwrap_or(true);
    let dialogue_med_db: Option<f64> = {
        let mut active_dbs: Vec<f64> = background_db
            .iter()
            .filter(|&&(t, db)| {
                db > -50.0 && speech_spans.iter().any(|&(s, e)| t + 250 > s && t < e)
            })
            .map(|&(_, db)| db)
            .collect();
        if active_dbs.len() >= 4 {
            active_dbs.sort_by(|a, b| a.total_cmp(b));
            Some(active_dbs[active_dbs.len() / 2].clamp(-36.0, -13.0))
        } else {
            None
        }
    };
    let (_, cur_a3_bus_vol, _) = super::model::effective_audio_track_export_state(project, "a3");
    // 关键修复：始终以目标总线增益计算每段 clip.volume，消除“先读旧 0.28 再改 0.40”导致的 +3.1dB 超调与复跑漂移
    let target_a3_bus_vol = if cur_a3_bus_vol > 0.001 {
        mix_patch.bgm_volume.max(0.05)
    } else {
        0.05
    };
    let all_active_a3: Vec<AudioClip> = project
        .audio_clips
        .iter()
        .filter(|c| c.track_id == "a3" && !c.muted)
        .cloned()
        .collect();
    let orig_music_spans = original_music_spans_of(project);
    let total_dur = project.total_duration_ms();
    let mut ops: Vec<EditOp> = Vec::with_capacity(targets.len());
    let mut updated_clips: Vec<Value> = Vec::with_capacity(targets.len());

    for clip in &targets {
        let audible_dur = if total_dur > clip.start_ms {
            clip.duration_ms.min(total_dur - clip.start_ms).max(40)
        } else {
            clip.duration_ms
        };
        let src_span_ms = ((audible_dur as f64) * clip.speed.clamp(0.25, 4.0)).round() as u64;
        let rel_impact = impact_abs_ms.and_then(|t| {
            (t >= clip.start_ms && t < clip.start_ms.saturating_add(audible_dur))
                .then(|| t - clip.start_ms)
        });
        let is_vocal_song = clip
            .stem_origin
            .as_deref()
            .is_some_and(|s| s.starts_with("vocal_song_"));
        let bgm_bins = if Path::new(&clip.path).is_file() {
            decode_clip_k_weighted_bins_250ms(
                tools,
                Path::new(&clip.path),
                clip.source_in_ms,
                src_span_ms.min(600_000),
                0,
                1.0,
                clip.speed,
            )
        } else {
            Vec::new()
        };
        let (bgm_ref_option, swell_trims) = if bgm_bins.len() >= 2 {
            let (r, t) = compute_phrase_swell_envelope_from_bins_250ms(&bgm_bins);
            (Some(r), Some(t))
        } else {
            (None, None)
        };
        let new_volume: Option<f64> = if normalize_bed {
            if let (Some(dlg_db), Some(bgm_ref_db)) = (dialogue_med_db, bgm_ref_option) {
                let is_diegetic = clip
                    .stem_origin
                    .as_deref()
                    .is_some_and(|s| s.starts_with("diegetic_music"));
                calibrate_clip_volume_for_bed(
                    clip.volume,
                    target_a3_bus_vol,
                    bgm_ref_db,
                    dlg_db,
                    is_diegetic,
                )
            } else {
                None
            }
        } else {
            None
        };
        let (fade_in_ms, fade_out_ms, gain_points) = build_bgm_envelope_curve_with_options(
            audible_dur,
            clip.start_ms,
            &background_db,
            // 开启动态避让时，不把同一段对白再烘焙进手动关键帧。
            if project.audio_mix.music_duck { &[] } else { &speech_spans },
            &profile,
            effective_duck_db,
            rel_impact,
            is_vocal_song,
            swell_trims.as_deref(),
        );
        // 仅按真实 original_music_spans 或手动深度谷值（<=0.30）幂等融合，绝不把旧对白闪避乘平方成 -16dB 深坑
        let gain_points = apply_resolved_conflict_dips(
            gain_points,
            clip,
            audible_dur,
            &orig_music_spans,
        );
        let (fade_in_ms, fade_out_ms, gain_points) = if seamless_bgm {
            let fi_t = project.audio_mix.bgm_fade_in_ms.unwrap_or(600).clamp(500, 800);
            let fo_t = project.audio_mix.bgm_fade_out_ms.unwrap_or(600).clamp(500, 800);
            let floor_lin = 10f64.powf(-project.audio_mix.bgm_floor_db.unwrap_or(-7.0).abs().clamp(2.0, 18.0) / 20.0);
            let clamped_pts: Vec<GainPoint> = gain_points
                .into_iter()
                .map(|p| GainPoint { time_ms: p.time_ms, level: p.level.max(floor_lin) })
                .collect();
            (fi_t.min(audible_dur / 2), fo_t.min(audible_dur / 2), clamped_pts)
        } else {
            // 若与相邻 A3 片段（全轨，而非仅 targets）存在叠化交叉（crossfade），保留平滑交叉淡入淡出时长
            let overlaps_prev = all_active_a3
                .iter()
                .any(|o| o.clip_id != clip.clip_id && o.start_ms < clip.start_ms && o.end_ms() > clip.start_ms);
            let overlaps_next = all_active_a3
                .iter()
                .any(|o| o.clip_id != clip.clip_id && o.start_ms < clip.end_ms() && o.start_ms > clip.start_ms);
            let fi = if overlaps_prev {
                fade_in_ms.max(clip.fade_in_ms.min(1_200)).min(audible_dur / 2)
            } else {
                fade_in_ms
            };
            let fo = if overlaps_next {
                fade_out_ms.max(clip.fade_out_ms.min(1_400)).min(audible_dur / 2)
            } else {
                fade_out_ms
            };
            (fi, fo, gain_points)
        };
        updated_clips.push(json!({
            "clip_id": clip.clip_id,
            "label": clip.label,
            "volume": new_volume.unwrap_or(clip.volume),
            "fade_in_ms": fade_in_ms,
            "fade_out_ms": fade_out_ms,
            "keypoint_count": gain_points.len()
        }));
        ops.push(EditOp::SetAudioEnvelope {
            clip_id: clip.clip_id.clone(),
            volume: new_volume,
            fade_in_ms: Some(fade_in_ms),
            fade_out_ms: Some(fade_out_ms),
            gain_points: Some(gain_points),
        });
    }

    let profile_cn = match profile.as_str() {
        "calm" => "柔和叙事",
        "acute" => "高能冲击",
        _ => "紧张推进",
    };
    let summary = format!(
        "智能自动混音（{profile_cn} · 避让 -{applied_duck_db:.1}dB · {} 段对白锚定 · {} 条配乐）",
        speech_spans.len(),
        targets.len()
    );

    if apply {
        // 先克隆拍撤销快照再改 audio_mix + ops，保障 ⌘Z 完整恢复 audio_mix 且失败时零脏状态
        let mut candidate = project.clone();
        push_project_snapshot(&mut candidate, &summary);
        execute_ops(&mut candidate, &ops)?;
        apply_scoring_mix_patch(&mut candidate, &mix_patch);
        candidate.revision = candidate.revision.saturating_add(1);
        candidate.touch();
        *project = candidate;
        Ok(json!({
            "applied": true,
            "revision": project.revision,
            "profile": profile,
            "duck_db": applied_duck_db,
            "audio_mix_patch": mix_patch,
            "speech_spans_count": speech_spans.len(),
            "updated_clips": updated_clips
        }))
    } else {
        let draft = propose_draft(
            project,
            project.revision,
            "automix",
            "automix",
            &summary,
            ops,
        )?;
        Ok(json!({
            "applied": false,
            "revision": project.revision,
            "profile": profile,
            "duck_db": applied_duck_db,
            "audio_mix_patch": mix_patch,
            "speech_spans_count": speech_spans.len(),
            "draft": draft,
            "updated_clips": updated_clips
        }))
    }
}

/// 供 `story_music::plan` 与 `scoring.rs` 复用的统一 A3 响度校准与包络生成入口：
/// 先确定目标 `audio_mix`，再用立体声 K-weighted 响度把每段 A3 精准锁定在对话之下，
/// 保留既有 `original_music_spans` 深度避让谷值。
pub(crate) fn calibrate_a3_clips_in_place(
    tools: &FfmpegTools,
    project: &mut ProjectFile,
    explicit_duck_db: Option<f64>,
) {
    let has_vocal_a3 = project.audio_clips.iter().any(|c| {
        c.track_id == "a3"
            && !c.muted
            && c.stem_origin
                .as_deref()
                .is_some_and(|s| s.starts_with("vocal_song_"))
    });
    let mix_patch = resolve_scoring_mix_defaults(&project.audio_mix, has_vocal_a3, explicit_duck_db);
    apply_scoring_mix_patch(project, &mix_patch);
    let target_a3_bus_vol = mix_patch.bgm_volume.max(0.05);
    let (speech_spans, background_db) = collect_timeline_sound_context(tools, project);
    let dialogue_med_db: Option<f64> = {
        let mut active_dbs: Vec<f64> = background_db
            .iter()
            .filter(|&&(t, db)| {
                db > -50.0 && speech_spans.iter().any(|&(s, e)| t + 250 > s && t < e)
            })
            .map(|&(_, db)| db)
            .collect();
        if active_dbs.len() >= 4 {
            active_dbs.sort_by(|a, b| a.total_cmp(b));
            Some(active_dbs[active_dbs.len() / 2].clamp(-36.0, -13.0))
        } else {
            None
        }
    };
    let orig_music_spans = original_music_spans_of(project);
    let total_dur = project.total_duration_ms();
    let seamless_bgm = project.audio_mix.bgm_seamless_non_overlap == Some(true);
    let all_a3_bounds: Vec<(String, u64, u64)> = project
        .audio_clips
        .iter()
        .filter(|c| c.track_id == "a3" && !c.muted)
        .map(|c| (c.clip_id.clone(), c.start_ms, c.end_ms()))
        .collect();

    for clip in project
        .audio_clips
        .iter_mut()
        .filter(|c| c.track_id == "a3" && !c.muted && !c.locked && c.duration_ms >= 40)
    {
        let audible_dur = if total_dur > clip.start_ms {
            clip.duration_ms.min(total_dur - clip.start_ms).max(40)
        } else {
            clip.duration_ms
        };
        let src_span_ms = ((audible_dur as f64) * clip.speed.clamp(0.25, 4.0)).round() as u64;
        let bgm_bins = if Path::new(&clip.path).is_file() {
            decode_clip_k_weighted_bins_250ms(
                tools,
                Path::new(&clip.path),
                clip.source_in_ms,
                src_span_ms.min(600_000),
                0,
                1.0,
                clip.speed,
            )
        } else {
            Vec::new()
        };
        let (bgm_ref_option, swell_trims) = if bgm_bins.len() >= 2 {
            let (r, t) = compute_phrase_swell_envelope_from_bins_250ms(&bgm_bins);
            (Some(r), Some(t))
        } else {
            (None, None)
        };
        if let (Some(dlg_db), Some(bgm_ref_db)) = (dialogue_med_db, bgm_ref_option) {
            let is_diegetic = clip
                .stem_origin
                .as_deref()
                .is_some_and(|s| s.starts_with("diegetic_music"));
            if let Some(v) = calibrate_clip_volume_for_bed(
                clip.volume,
                target_a3_bus_vol,
                bgm_ref_db,
                dlg_db,
                is_diegetic,
            ) {
                clip.volume = v;
            }
        }
        let is_vocal_song = clip
            .stem_origin
            .as_deref()
            .is_some_and(|s| s.starts_with("vocal_song_"));
        let eff_duck = if seamless_bgm {
            mix_patch
                .music_duck_db
                .min(project.audio_mix.bgm_floor_db.unwrap_or(-7.0).abs().clamp(2.0, 18.0))
        } else {
            mix_patch.music_duck_db
        };
        let (fi_auto, fo_auto, gain_points) = build_bgm_envelope_curve_with_options(
            audible_dur,
            clip.start_ms,
            &background_db,
            if project.audio_mix.music_duck { &[] } else { &speech_spans },
            "tense",
            eff_duck,
            None,
            is_vocal_song,
            swell_trims.as_deref(),
        );
        let mut gain_points = apply_resolved_conflict_dips(
            gain_points,
            clip,
            audible_dur,
            &orig_music_spans,
        );
        if seamless_bgm {
            let floor_lin = 10f64.powf(-project.audio_mix.bgm_floor_db.unwrap_or(-7.0).abs().clamp(2.0, 18.0) / 20.0);
            for pt in &mut gain_points {
                pt.level = pt.level.max(floor_lin);
            }
        } else {
            let overlaps_prev = all_a3_bounds
                .iter()
                .any(|(id, s, e)| id != &clip.clip_id && *s < clip.start_ms && *e > clip.start_ms);
            let overlaps_next = all_a3_bounds
                .iter()
                .any(|(id, s, _)| id != &clip.clip_id && *s < clip.end_ms() && *s > clip.start_ms);
            if clip.fade_in_ms == 0 && !overlaps_prev {
                clip.fade_in_ms = fi_auto;
            }
            if clip.fade_out_ms == 0 && !overlaps_next {
                clip.fade_out_ms = fo_auto;
            }
        }
        clip.gain_points = gain_points;
    }
}

/// P1-B: 7 类剧情提示音目标峰值参考表（dBFS）。
pub fn cue_sfx_target_peak_dbfs(category: &str) -> (&'static str, f64) {
    let raw = category.trim().to_ascii_lowercase();
    let orig = category.trim();
    if raw == "whoosh_transition" || raw.contains("whoosh") || orig.contains("转场") || orig.contains("挥风") {
        ("whoosh_transition", -8.5)
    } else if raw == "tension_riser" || raw.contains("riser") || raw.contains("tension") || orig.contains("紧张") || orig.contains("拉升") {
        ("tension_riser", -7.2)
    } else if raw == "heartbeat_pulse" || raw.contains("heartbeat") || orig.contains("心跳") {
        ("heartbeat_pulse", -6.5)
    } else if raw == "sting_reversal" || raw.contains("sting") || raw.contains("reversal") || orig.contains("反转") || orig.contains("悬疑") {
        ("sting_reversal", -5.6)
    } else if raw == "slap_hit" || raw.contains("slap") || raw.contains("hit") || orig.contains("巴掌") || orig.contains("重击") {
        ("slap_hit", -4.6)
    } else if raw == "climax_boom" || raw.contains("boom") || raw.contains("climax") || orig.contains("高潮") || orig.contains("重音") {
        ("climax_boom", -3.6)
    } else {
        ("ui_reveal", -8.0)
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CueSfxRequest {
    pub cue_id: String,
    pub category: String,
    pub at_ms: u64,
    pub duration_ms: u64,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub stem_origin: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CueSfxPlacement {
    pub cue_id: String,
    pub category: String,
    pub target_peak_dbfs: f64,
    pub status: String, // "placed" | "shifted" | "shortened" | "skipped"
    pub reason: String,
    pub placed_start_ms: Option<u64>,
    pub placed_duration_ms: u64,
    pub shift_ms: Option<i64>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CueSfxCalibration {
    pub category: String,
    pub target_peak_dbfs: f64,
    pub initial_gain_db: f64,
    pub final_gain_db: f64,
    pub gain_linear: f64,
    pub projected_peak_dbfs: f64,
    pub projected_rms_dbfs: f64,
    pub suggested_bed_duck_db: f64,
}

fn subtract_occupied_windows(windows: &[(u64, u64)], occupied: &[(u64, u64)]) -> Vec<(u64, u64)> {
    if occupied.is_empty() {
        return windows.to_vec();
    }
    let busy = merge_intervals(occupied.to_vec());
    let mut out = Vec::new();
    for &(ws, we) in windows {
        let mut cursor = ws;
        for &(bs, be) in &busy {
            if be <= cursor {
                continue;
            }
            if bs >= we {
                break;
            }
            if bs > cursor {
                out.push((cursor, bs));
            }
            cursor = cursor.max(be);
            if cursor >= we {
                break;
            }
        }
        if cursor < we {
            out.push((cursor, we));
        }
    }
    out
}

/// 剧情提示音避对白窗口自动吸附：`[prev_speech_end + 70ms, next_speech_start - 100ms]`。
pub fn plan_cue_sfx_placements(
    speech_spans: &[(u64, u64)],
    total_duration_ms: u64,
    requests: &[CueSfxRequest],
    max_shift_ms: u64,
    min_duration_ms: u64,
) -> Vec<CueSfxPlacement> {
    if total_duration_ms == 0 || requests.is_empty() {
        return Vec::new();
    }
    let merged = merge_intervals(speech_spans.iter().copied().filter(|(a, b)| b > a).collect());
    let mut base_windows: Vec<(u64, u64)> = Vec::new();
    if merged.is_empty() {
        base_windows.push((0, total_duration_ms));
    } else {
        let head_end = merged[0].0.saturating_sub(100).min(total_duration_ms);
        if head_end > 0 {
            base_windows.push((0, head_end));
        }
        for pair in merged.windows(2) {
            let gs = pair[0].1.saturating_add(70);
            let ge = pair[1].0.saturating_sub(100).min(total_duration_ms);
            if ge > gs {
                base_windows.push((gs, ge));
            }
        }
        let tail_start = merged.last().unwrap().1.saturating_add(70);
        if total_duration_ms > tail_start {
            base_windows.push((tail_start, total_duration_ms));
        }
    }

    let mut order: Vec<usize> = (0..requests.len()).collect();
    order.sort_by_key(|&i| (requests[i].at_ms, i));
    let mut occupied: Vec<(u64, u64)> = Vec::new();
    let mut out: Vec<Option<CueSfxPlacement>> = vec![None; requests.len()];

    for idx in order {
        let req = &requests[idx];
        let (canonical, target_peak) = cue_sfx_target_peak_dbfs(&req.category);
        let req_start = req.at_ms;
        let req_dur = req.duration_ms.max(1);
        let req_end = req_start.saturating_add(req_dur);
        let available = subtract_occupied_windows(&base_windows, &occupied);

        if available.iter().any(|&(ws, we)| ws <= req_start && req_end <= we) {
            occupied.push((req_start, req_end));
            out[idx] = Some(CueSfxPlacement {
                cue_id: req.cue_id.clone(),
                category: canonical.to_string(),
                target_peak_dbfs: target_peak,
                status: "placed".to_string(),
                reason: "exact_safe_window".to_string(),
                placed_start_ms: Some(req_start),
                placed_duration_ms: req_dur,
                shift_ms: Some(0),
            });
            continue;
        }

        let mut best_shift: Option<(u64, u64)> = None;
        for &(ws, we) in &available {
            if we.saturating_sub(ws) < req_dur {
                continue;
            }
            let cand = req_start.clamp(ws, we - req_dur);
            let shift = cand.abs_diff(req_start);
            if shift <= max_shift_ms && best_shift.is_none_or(|(b, _)| shift < b) {
                best_shift = Some((shift, cand));
            }
        }
        if let Some((_, cand)) = best_shift {
            occupied.push((cand, cand + req_dur));
            out[idx] = Some(CueSfxPlacement {
                cue_id: req.cue_id.clone(),
                category: canonical.to_string(),
                target_peak_dbfs: target_peak,
                status: "shifted".to_string(),
                reason: "snapped_to_pause".to_string(),
                placed_start_ms: Some(cand),
                placed_duration_ms: req_dur,
                shift_ms: Some(cand as i64 - req_start as i64),
            });
            continue;
        }

        let mut best_short: Option<(u64, u64, u64)> = None;
        for &(ws, we) in &available {
            let avail_len = we.saturating_sub(ws);
            if avail_len < min_duration_ms {
                continue;
            }
            let fit_dur = req_dur.min(avail_len);
            let cand = req_start.clamp(ws, we - fit_dur);
            let shift = cand.abs_diff(req_start);
            if shift <= max_shift_ms
                && best_short.is_none_or(|(bs, bd, _)| shift < bs || (shift == bs && fit_dur > bd))
            {
                best_short = Some((shift, fit_dur, cand));
            }
        }
        if let Some((_, fit_dur, cand)) = best_short {
            occupied.push((cand, cand + fit_dur));
            out[idx] = Some(CueSfxPlacement {
                cue_id: req.cue_id.clone(),
                category: canonical.to_string(),
                target_peak_dbfs: target_peak,
                status: "shortened".to_string(),
                reason: "trimmed_to_pause".to_string(),
                placed_start_ms: Some(cand),
                placed_duration_ms: fit_dur,
                shift_ms: Some(cand as i64 - req_start as i64),
            });
            continue;
        }

        out[idx] = Some(CueSfxPlacement {
            cue_id: req.cue_id.clone(),
            category: canonical.to_string(),
            target_peak_dbfs: target_peak,
            status: "skipped".to_string(),
            reason: "insufficient_pause_gap".to_string(),
            placed_start_ms: None,
            placed_duration_ms: 0,
            shift_ms: None,
        });
    }

    out.into_iter().flatten().collect()
}

/// 两级电平校准：峰值初始化 + 相对底声 `[-55ms, +120ms]` RMS 校准（+6~+9 dB）。
pub fn calibrate_cue_sfx_gain(
    category: &str,
    measured_peak_dbfs: f64,
    measured_rms_dbfs: f64,
    bed_rms_dbfs: Option<f64>,
) -> CueSfxCalibration {
    let (canonical, target_peak_dbfs) = cue_sfx_target_peak_dbfs(category);
    if !measured_peak_dbfs.is_finite() || measured_peak_dbfs <= -90.0 {
        return CueSfxCalibration {
            category: canonical.to_string(),
            target_peak_dbfs,
            initial_gain_db: 0.0,
            final_gain_db: 0.0,
            gain_linear: 1.0,
            projected_peak_dbfs: -120.0,
            projected_rms_dbfs: -120.0,
            suggested_bed_duck_db: 0.0,
        };
    }
    let initial_gain_db = target_peak_dbfs - measured_peak_dbfs;
    let mut final_gain_db = initial_gain_db;
    let peak_ceiling = (target_peak_dbfs + 1.5).min(-1.2);
    let mut suggested_bed_duck_db = 0.0;

    if let Some(bed_db) = bed_rms_dbfs.filter(|v| v.is_finite() && *v > -80.0) {
        let est_rms = measured_rms_dbfs + initial_gain_db;
        let min_rms = bed_db + 6.0;
        let max_rms = bed_db + 9.0;
        if est_rms < min_rms {
            let desired = (bed_db + 7.5) - measured_rms_dbfs;
            final_gain_db = desired.min(peak_ceiling - measured_peak_dbfs);
            let proj_rms = measured_rms_dbfs + final_gain_db;
            if proj_rms < min_rms {
                let deficit = (min_rms - proj_rms).clamp(1.0, 3.0);
                suggested_bed_duck_db = -(deficit * 100.0).round() / 100.0;
            }
        } else if est_rms > max_rms {
            final_gain_db = (bed_db + 7.5) - measured_rms_dbfs;
        }
    }

    let mut proj_peak = measured_peak_dbfs + final_gain_db;
    if proj_peak > peak_ceiling {
        final_gain_db = peak_ceiling - measured_peak_dbfs;
        proj_peak = measured_peak_dbfs + final_gain_db;
    }
    let proj_rms = measured_rms_dbfs + final_gain_db;
    final_gain_db = (final_gain_db.clamp(-24.0, 18.0) * 100.0).round() / 100.0;
    let gain_linear = (10f64.powf(final_gain_db / 20.0).clamp(0.0, 5.0) * 10000.0).round() / 10000.0;

    CueSfxCalibration {
        category: canonical.to_string(),
        target_peak_dbfs,
        initial_gain_db: (initial_gain_db * 100.0).round() / 100.0,
        final_gain_db,
        gain_linear,
        projected_peak_dbfs: (proj_peak * 100.0).round() / 100.0,
        projected_rms_dbfs: (proj_rms * 100.0).round() / 100.0,
        suggested_bed_duck_db,
    }
}

/// P1-C: 强制 A3 BGM 片段 0ms 重叠、独立 500–800ms 淡入淡出及基础推子下限保护。
pub fn enforce_bgm_seamless_non_overlap(
    clips: &mut Vec<super::model::AudioClip>,
    mix: &super::model::AudioMixSettings,
) {
    if mix.bgm_seamless_non_overlap != Some(true) {
        return;
    }
    let fade_in_t = mix.bgm_fade_in_ms.unwrap_or(600).clamp(500, 800);
    let fade_out_t = mix.bgm_fade_out_ms.unwrap_or(600).clamp(500, 800);
    let floor_db = mix.bgm_floor_db.unwrap_or(-7.0).abs().clamp(2.0, 18.0);
    let floor_lin = 10f64.powf(-floor_db / 20.0);

    let mut idxs: Vec<usize> = clips
        .iter()
        .enumerate()
        .filter(|(_, c)| c.track_id == "a3" && !c.muted && c.duration_ms > 0)
        .map(|(i, _)| i)
        .collect();
    idxs.sort_by(|&a, &b| {
        clips[a]
            .start_ms
            .cmp(&clips[b].start_ms)
            .then_with(|| clips[a].clip_id.cmp(&clips[b].clip_id))
    });

    let mut dropped = std::collections::HashSet::new();
    let mut prev_idx: Option<usize> = None;
    for idx in idxs {
        let cur_start = clips[idx].start_ms;
        if let Some(pi) = prev_idx {
            let prev_start = clips[pi].start_ms;
            let prev_end = clips[pi].end_ms();
            if cur_start < prev_end {
                let trimmed = cur_start.saturating_sub(prev_start);
                if trimmed >= 100 {
                    let old_dur = clips[pi].duration_ms;
                    clips[pi].duration_ms = trimmed;
                    clips[pi].fade_in_ms = fade_in_t.min(trimmed / 2);
                    clips[pi].fade_out_ms = fade_out_t.min(trimmed / 2);
                    if !clips[pi].gain_points.is_empty() {
                        clips[pi].gain_points = slice_gain_points_window(
                            &clips[pi].gain_points,
                            0,
                            trimmed.min(old_dur),
                        );
                    }
                    for pt in &mut clips[pi].gain_points {
                        pt.level = pt.level.max(floor_lin);
                    }
                } else {
                    let shift = prev_end.saturating_sub(cur_start);
                    let speed = clips[idx].speed.max(0.25);
                    let next_src_in = clips[idx]
                        .source_in_ms
                        .saturating_add((shift as f64 * speed).round() as u64);
                    let occluded = shift >= clips[idx].duration_ms
                        || clips[idx].duration_ms.saturating_sub(shift) < 100
                        || (clips[idx].source_duration_ms > 0
                            && next_src_in >= clips[idx].source_duration_ms);
                    if occluded {
                        dropped.insert(idx);
                        continue;
                    }
                    let old_dur = clips[idx].duration_ms;
                    clips[idx].start_ms = prev_end;
                    clips[idx].source_in_ms = next_src_in;
                    clips[idx].duration_ms = old_dur.saturating_sub(shift);
                    if !clips[idx].gain_points.is_empty() {
                        clips[idx].gain_points = slice_gain_points_window(
                            &clips[idx].gain_points,
                            shift,
                            old_dur,
                        );
                    }
                }
            }
        }
        let dur = clips[idx].duration_ms;
        if clips[idx].fade_in_ms == 0 || clips[idx].fade_in_ms > dur / 2 {
            clips[idx].fade_in_ms = fade_in_t.min(dur / 2);
        }
        if clips[idx].fade_out_ms == 0 || clips[idx].fade_out_ms > dur / 2 {
            clips[idx].fade_out_ms = fade_out_t.min(dur / 2);
        }
        for pt in &mut clips[idx].gain_points {
            pt.level = pt.level.max(floor_lin);
        }
        prev_idx = Some(idx);
    }
    if !dropped.is_empty() {
        let mut i = 0usize;
        clips.retain(|_| {
            let keep = !dropped.contains(&i);
            i += 1;
            keep
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn k_weighting_boosts_presence_over_sub_bass() {
        let mk_sine = |freq: f64| -> Vec<i16> {
            (0..16000)
                .map(|i| {
                    let t = i as f64 / 16000.0;
                    ((2.0 * std::f64::consts::PI * freq * t).sin() * 12000.0) as i16
                })
                .collect()
        };
        let sub_bins = compute_k_weighted_energy_bins_250ms(&mk_sine(55.0), 0, 1.0);
        let pres_bins = compute_k_weighted_energy_bins_250ms(&mk_sine(2500.0), 0, 1.0);
        assert_eq!(sub_bins.len(), 4);
        assert_eq!(pres_bins.len(), 4);
        let k_55 = sub_bins[2].1;
        let k_2500 = pres_bins[2].1;
        assert!(
            k_2500 > k_55 + 5.0,
            "expected 2.5kHz K-weighted loudness ({k_2500}) > 55Hz ({k_55}) + 5 dB"
        );
    }

    #[test]
    fn energy_bins_distinguish_silence_and_sine_wave() {
        let silent = vec![0i16; 8000];
        let s_bins = compute_energy_bins_250ms(&silent, 1000, 1.0);
        assert_eq!(s_bins.len(), 2);
        assert_eq!(s_bins[0].0, 1000);
        assert_eq!(s_bins[1].0, 1250);
        assert!(s_bins[0].1 < -90.0);

        let loud: Vec<i16> = (0..8000)
            .map(|i| ((i as f64 * 0.1).sin() * 16000.0) as i16)
            .collect();
        let l_bins = compute_energy_bins_250ms(&loud, 0, 1.0);
        assert_eq!(l_bins.len(), 2);
        assert!(l_bins[0].1 > -12.0);
    }

    #[test]
    fn bgm_envelope_caps_at_32_keypoints_ducks_speech_and_dips_before_impact() {
        let speech = vec![
            (3_000, 6_000),
            (18_000, 24_000),
            (45_000, 52_000),
            (80_000, 90_000),
        ];
        let bg = vec![(3500, -14.0), (19000, -15.0), (46000, -13.0)];
        let (fade_in, fade_out, pts) =
            build_bgm_envelope_curve(120_000, 0, &bg, &speech, "tense", 8.0, Some(60_000));

        assert!(fade_in > 0 && fade_in <= 600);
        assert!(fade_out > 0 && fade_out <= 800);
        assert!(pts.len() <= MAX_GAIN_POINTS);
        assert!(pts.len() >= 6);
        assert!(pts.windows(2).all(|w| w[1].time_ms > w[0].time_ms));

        let eval_at = |t_ms: u64| -> f64 {
            if t_ms <= pts[0].time_ms {
                return pts[0].level;
            }
            if t_ms >= pts.last().unwrap().time_ms {
                return pts.last().unwrap().level;
            }
            for w in pts.windows(2) {
                if t_ms >= w[0].time_ms && t_ms <= w[1].time_ms {
                    let frac = (t_ms - w[0].time_ms) as f64 / (w[1].time_ms - w[0].time_ms) as f64;
                    return w[0].level + (w[1].level - w[0].level) * frac;
                }
            }
            1.0
        };

        // Duck level inside speech (~4.5s) is much quieter than clear recovery (~12s).
        let level_during_speech = eval_at(4_500);
        let level_in_gap = eval_at(12_000);
        assert!(
            level_during_speech < level_in_gap * 0.65,
            "speech={level_during_speech}, gap={level_in_gap}"
        );

        // Pre-impact dip right before 60_000ms (< 60_000ms) stays attenuated below nominal.
        let level_pre_impact = eval_at(59_900);
        assert!(
            level_pre_impact < 0.85,
            "expected pre-impact breath dip < 0.85, got {level_pre_impact}"
        );
    }

    #[test]
    fn dialogue_focus_spans_prefers_subtitles_and_ignores_continuous_ambience() {
        use crate::editor_core::model::{init_project_from_media, AnalysisSummary, MediaAsset, SubtitleCue};

        let mut proj = init_project_from_media(
            Some("对白区间".into()),
            MediaAsset {
                media_id: "m1".into(),
                path: "/tmp/a.mp4".into(),
                duration_ms: 20_000,
                width: 854,
                height: 480,
                fps: 24.0,
                has_audio: true,
                size_bytes: 1024,
                sha256_prefix: "aaaa".into(),
                source_clock: None,
                preview: None,
            },
        );
        // Sparse non_silent_spans (<85%) used when no explicit dialogue exists.
        proj.last_analysis = Some(AnalysisSummary {
            analyzed_at: "2026-12-18T00:00:00Z".into(),
            shots: vec![],
            non_silent_spans: vec![(1_000, 3_000), (8_000, 10_000)],
            measured_lufs: None,
            measured_true_peak_dbtp: None,
            protected_ranges_count: 2,
            safe_waste_count: 0,
            ..Default::default()
        });
        assert_eq!(dialogue_focus_spans(&proj), vec![(1_000, 3_000), (8_000, 10_000)]);

        // Continuous ambient sound (>=85%) ignored when no explicit subtitles exist.
        proj.last_analysis.as_mut().unwrap().non_silent_spans = vec![(0, 20_000)];
        assert!(dialogue_focus_spans(&proj).is_empty());

        // When explicit subtitles exist, preserve exact subtitle gaps regardless of non_silent_spans.
        proj.subtitles.push(SubtitleCue {
            words: Vec::new(), avoid_margin_bp: None,
            cue_id: "c1".into(),
            start_ms: 2_000,
            end_ms: 4_000,
            text: "第一句".into(),
            role: "dialogue".into(),
            speaker: None,
            typo_hint: None,
        });
        assert_eq!(dialogue_focus_spans(&proj), vec![(2_000, 4_000)]);
    }

    #[test]
    fn p1_cue_sfx_placement_calibration_and_bgm_non_overlap() {
        let (_, peak_w) = cue_sfx_target_peak_dbfs("whoosh_transition");
        let (_, peak_b) = cue_sfx_target_peak_dbfs("高潮重音");
        assert!((peak_w - (-8.5)).abs() < 1e-6);
        assert!((peak_b - (-3.6)).abs() < 1e-6);

        let speech = vec![(500, 1500), (2200, 3500)];
        let reqs = vec![
            CueSfxRequest {
                cue_id: "shift".into(),
                category: "反转".into(),
                at_ms: 1520,
                duration_ms: 200,
                path: None,
                label: None,
                stem_origin: None,
            },
            CueSfxRequest {
                cue_id: "exact".into(),
                category: "whoosh_transition".into(),
                at_ms: 1800,
                duration_ms: 250,
                path: None,
                label: None,
                stem_origin: None,
            },
            CueSfxRequest {
                cue_id: "skip".into(),
                category: "climax_boom".into(),
                at_ms: 900,
                duration_ms: 300,
                path: None,
                label: None,
                stem_origin: None,
            },
        ];
        let placed = plan_cue_sfx_placements(&speech, 4000, &reqs, 350, 120);
        assert!(placed[0].status == "shifted" || placed[0].status == "shortened");
        let s = placed[0].placed_start_ms.unwrap();
        assert!(s >= 1570 && s + placed[0].placed_duration_ms <= 2100);
        assert_eq!(placed[1].status, "placed");
        assert_eq!(placed[2].status, "skipped");

        let cal = calibrate_cue_sfx_gain("whoosh_transition", -1.0, -18.0, Some(-19.0));
        assert!(cal.projected_peak_dbfs <= -1.2);
        assert!(cal.suggested_bed_duck_db <= -1.0 && cal.suggested_bed_duck_db >= -3.0);

        let mut clips = vec![
            crate::editor_core::model::AudioClip {
                word_anchor: None,
                clip_id: "b1".into(),
                track_id: "a3".into(),
                label: "B1".into(),
                path: "/tmp/b1.wav".into(),
                start_ms: 0,
                duration_ms: 2500,
                source_in_ms: 0,
                source_duration_ms: 3000,
                speed: 1.0,
                volume: 0.5,
                muted: false,
                locked: false,
                fade_in_ms: 0,
                fade_out_ms: 0,
                gain_points: vec![GainPoint { time_ms: 500, level: 0.1 }],
                subtitle_cue_id: None,
                voice_name: None,
                provider: None,
                stem_origin: None,
                waveform_peaks: Vec::new(),
            },
            crate::editor_core::model::AudioClip {
                word_anchor: None,
                clip_id: "b2".into(),
                track_id: "a3".into(),
                label: "B2".into(),
                path: "/tmp/b2.wav".into(),
                start_ms: 2000,
                duration_ms: 2500,
                source_in_ms: 0,
                source_duration_ms: 3000,
                speed: 1.0,
                volume: 0.5,
                muted: false,
                locked: false,
                fade_in_ms: 0,
                fade_out_ms: 0,
                gain_points: Vec::new(),
                subtitle_cue_id: None,
                voice_name: None,
                provider: None,
                stem_origin: None,
                waveform_peaks: Vec::new(),
            },
        ];
        let mix = crate::editor_core::model::AudioMixSettings {
            bgm_seamless_non_overlap: Some(true),
            bgm_fade_in_ms: Some(600),
            bgm_fade_out_ms: Some(700),
            bgm_floor_db: Some(-7.0),
            ..Default::default()
        };
        enforce_bgm_seamless_non_overlap(&mut clips, &mix);
        assert_eq!(clips[0].end_ms(), clips[1].start_ms);
        assert!((500..=800).contains(&clips[0].fade_in_ms));
        assert!((500..=800).contains(&clips[0].fade_out_ms));
        let floor = 10f64.powf(-7.0 / 20.0);
        assert!(clips[0].gain_points[0].level >= floor - 1e-4);
    }

    #[test]
    fn scoring_mix_defaults_preserve_valid_bgm_and_smooth_instrumental_duck() {
        let mix = AudioMixSettings {
            bgm_volume: 0.85,
            music_duck: true,
            music_duck_db: 6.5,
            music_release_ms: 900,
            music_bridge_gap_ms: None,
            ..Default::default()
        };
        let inst = resolve_scoring_mix_defaults(&mix, false, None);
        assert!((inst.bgm_volume - 0.85).abs() < 1e-6);
        assert!((inst.music_duck_db - 4.8).abs() < 1e-6);
        assert_eq!(inst.music_release_ms, 1_200);
        assert_eq!(inst.music_bridge_gap_ms, 4_500);

        let vocal = resolve_scoring_mix_defaults(
            &AudioMixSettings {
                music_duck_db: 10.0,
                ..mix.clone()
            },
            true,
            None,
        );
        assert!((vocal.music_duck_db - 6.5).abs() < 1e-6);

        let oob = resolve_scoring_mix_defaults(
            &AudioMixSettings {
                bgm_volume: 0.20,
                ..mix
            },
            false,
            None,
        );
        assert!((oob.bgm_volume - 0.46).abs() < 1e-6);
    }

    #[test]
    fn on_music_duck_enabled_strips_baked_speech_dips_and_preserves_locked_clips() {
        use crate::editor_core::model::{init_project_from_media, MediaAsset};
        let mut proj = init_project_from_media(
            Some("防双重闪避".into()),
            MediaAsset {
                media_id: "m1".into(),
                path: "/tmp/nonexistent_vid_for_duck_test.mp4".into(),
                duration_ms: 10_000,
                width: 854,
                height: 480,
                fps: 24.0,
                has_audio: true,
                size_bytes: 1024,
                sha256_prefix: "bbbb".into(),
                source_clock: None,
                preview: None,
            },
        );
        proj.audio_mix.music_duck = true;
        proj.audio_mix.music_duck_db = 6.5;
        proj.audio_mix.music_release_ms = 900;
        let baked_pts = vec![
            GainPoint { time_ms: 0, level: 0.98 },
            GainPoint { time_ms: 2000, level: 0.38 },
            GainPoint { time_ms: 5000, level: 0.95 },
        ];
        proj.audio_clips = vec![
            AudioClip {
                word_anchor: None,
                clip_id: "auto_unlocked".into(),
                track_id: "a3".into(),
                label: "BGM".into(),
                path: "/tmp/nonexistent_bgm_1.mp3".into(),
                start_ms: 0,
                duration_ms: 5000,
                source_in_ms: 0,
                source_duration_ms: 5000,
                speed: 1.0,
                volume: 0.3,
                muted: false,
                locked: false,
                fade_in_ms: 200,
                fade_out_ms: 200,
                gain_points: baked_pts.clone(),
                subtitle_cue_id: None,
                voice_name: None,
                provider: Some("local_story_match".into()),
                stem_origin: Some("dramatic_bgm:standoff".into()),
                waveform_peaks: Vec::new(),
            },
            AudioClip {
                word_anchor: None,
                clip_id: "auto_locked".into(),
                track_id: "a3".into(),
                label: "LOCKED".into(),
                path: "/tmp/nonexistent_bgm_2.mp3".into(),
                start_ms: 5000,
                duration_ms: 5000,
                source_in_ms: 0,
                source_duration_ms: 5000,
                speed: 1.0,
                volume: 0.3,
                muted: false,
                locked: true,
                fade_in_ms: 200,
                fade_out_ms: 200,
                gain_points: baked_pts,
                subtitle_cue_id: None,
                voice_name: None,
                provider: Some("local_story_match".into()),
                stem_origin: Some("dramatic_bgm:epic".into()),
                waveform_peaks: Vec::new(),
            },
        ];
        on_music_duck_enabled(&mut proj, false, false);
        assert!((proj.audio_mix.music_duck_db - 4.8).abs() < 1e-6);
        assert_eq!(proj.audio_mix.music_release_ms, 1_200);
        assert_eq!(proj.audio_mix.music_bridge_gap_ms, Some(4_500));
        assert!(proj.audio_clips[0].gain_points.is_empty());
        assert_eq!(proj.audio_clips[1].gain_points.len(), 3);
    }

    #[test]
    fn calibrate_and_on_music_duck_enabled_eliminate_baked_speech_potholes_and_preserve_real_conflicts() {
        use crate::editor_core::model::{
            init_project_from_media, AnalysisSummary, AudioSceneClassification, MediaAsset,
        };
        let Ok(tools) = super::super::ffmpeg::resolve_ffmpeg_tools() else {
            return;
        };
        let make_proj = |orig_spans: Vec<(u64, u64)>| {
            let mut proj = init_project_from_media(
                Some("幂等校准测试".into()),
                MediaAsset {
                    media_id: "m1".into(),
                    path: "/tmp/nonexistent_vid_calib.mp4".into(),
                    duration_ms: 10_000,
                    width: 854,
                    height: 480,
                    fps: 24.0,
                    has_audio: true,
                    size_bytes: 1024,
                    sha256_prefix: "cccc".into(),
                    source_clock: None,
                    preview: None,
                },
            );
            proj.audio_mix.music_duck = true;
            proj.audio_mix.music_duck_db = 4.8;
            proj.audio_mix.music_release_ms = 1_200;
            if !orig_spans.is_empty() {
                proj.last_analysis = Some(AnalysisSummary {
                    audio_classification: Some(AudioSceneClassification {
                        original_music_suspected: true,
                        original_music_spans: orig_spans,
                        ..Default::default()
                    }),
                    ..Default::default()
                });
            }
            proj.audio_clips = vec![AudioClip {
                word_anchor: None,
                clip_id: "auto_1".into(),
                track_id: "a3".into(),
                label: "BGM".into(),
                path: "/tmp/nonexistent_bgm_calib.mp3".into(),
                start_ms: 0,
                duration_ms: 10_000,
                source_in_ms: 0,
                source_duration_ms: 10_000,
                speed: 1.0,
                volume: 0.35,
                muted: false,
                locked: false,
                fade_in_ms: 200,
                fade_out_ms: 200,
                gain_points: vec![
                    GainPoint { time_ms: 0, level: 0.98 },
                    GainPoint { time_ms: 2500, level: 0.35 },
                    GainPoint { time_ms: 5000, level: 0.35 },
                    GainPoint { time_ms: 8000, level: 0.95 },
                ],
                subtitle_cue_id: None,
                voice_name: None,
                provider: Some("local_story_match".into()),
                stem_origin: Some("dramatic_bgm:standoff".into()),
                waveform_peaks: Vec::new(),
            }];
            proj
        };

        // Case 1: no original_music_spans -> baked speech dips disappear and second call is identical.
        let mut p1 = make_proj(vec![]);
        calibrate_a3_clips_in_place(&tools, &mut p1, Some(4.8));
        assert!(
            p1.audio_clips[0].gain_points.iter().all(|pt| pt.level > 0.45),
            "expected no potholes <= 0.45, got {:?}",
            p1.audio_clips[0].gain_points
        );
        let as_pairs = |pts: &[GainPoint]| -> Vec<(u64, f64)> {
            pts.iter().map(|p| (p.time_ms, p.level)).collect()
        };
        let first_pass = as_pairs(&p1.audio_clips[0].gain_points);
        calibrate_a3_clips_in_place(&tools, &mut p1, Some(4.8));
        assert_eq!(as_pairs(&p1.audio_clips[0].gain_points), first_pass);

        // Case 2: real original_music_spans (2000..4000) -> ~0.28 valley inside, >=0.80 outside, idempotent.
        let mut p2 = make_proj(vec![(2000, 4000)]);
        calibrate_a3_clips_in_place(&tools, &mut p2, Some(4.8));
        let in_valley = eval_gain_points_at(&p2.audio_clips[0].gain_points, 3000);
        let out_early = eval_gain_points_at(&p2.audio_clips[0].gain_points, 500);
        let out_late = eval_gain_points_at(&p2.audio_clips[0].gain_points, 7500);
        assert!(
            (0.24..=0.32).contains(&in_valley),
            "expected valley ~0.28 inside 2000..4000ms, got {in_valley}"
        );
        assert!(out_early >= 0.80 && out_late >= 0.80, "early={out_early}, late={out_late}");
        calibrate_a3_clips_in_place(&tools, &mut p2, Some(4.8));
        let in_valley_2 = eval_gain_points_at(&p2.audio_clips[0].gain_points, 3000);
        assert!(
            (in_valley_2 - in_valley).abs() < 1e-3,
            "second calibration squared valley: {in_valley} -> {in_valley_2}"
        );
    }

    #[test]
    fn bed_volume_calibration_is_invariant_across_high_and_default_bgm_bus_volumes() {
        let v_default = calibrate_clip_volume_for_bed(0.50, 0.46, -10.5, -22.0, false)
            .expect("hot track at default bus should adjust");
        let v_high = calibrate_clip_volume_for_bed(0.50, 1.10, -10.5, -22.0, false)
            .expect("hot track at high bus should adjust");
        assert!(v_high < 0.18, "high bus clip volume must go below old 0.18 floor, got {v_high}");
        let eff_default = v_default * 0.46;
        let eff_high = v_high * 1.10;
        assert!(
            (eff_default - eff_high).abs() < 0.005,
            "effective gain should be invariant: default={eff_default}, high={eff_high}"
        );
        let resulting_bed_db = -10.5 + 20.0 * eff_high.log10();
        assert!(
            (resulting_bed_db - (-30.0)).abs() <= 0.3,
            "expected bed ~ -30.0 dB, got {resulting_bed_db}"
        );

        let v_quiet = calibrate_clip_volume_for_bed(0.50, 0.46, -26.0, -18.0, false)
            .expect("quiet track should boost");
        assert!(v_quiet > 0.50 && v_quiet <= 1.50, "got {v_quiet}");
    }
}
