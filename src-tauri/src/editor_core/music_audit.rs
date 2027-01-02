//! 自动配乐结果验收引擎：同时核验时间线规划/编排与最终导出 MP4 实测听感，
//! 明确区分算法执行成功、素材匹配成功、时间线写入成功、声音渲染成功和实际听感验收通过。
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{
    automix::{compute_energy_bins_250ms, decode_clip_pcm_16k},
    dialogue::Ducking,
    draft::merge_intervals,
    ffmpeg::{make_command, FfmpegTools},
    model::{effective_audio_track_export_state, now_iso, EditorError, ProjectFile},
    story_music::{self, MusicDensity, SoundRole},
};

#[derive(Debug, Clone)]
pub struct MusicAuditAnomaly {
    pub code: &'static str,
    pub severity: &'static str, // "error" | "warning"
    pub message: String,
}

impl MusicAuditAnomaly {
    fn err(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            severity: "error",
            message: message.into(),
        }
    }

    fn warn(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            severity: "warning",
            message: message.into(),
        }
    }

    fn to_json(&self) -> Value {
        json!({
            "code": self.code,
            "severity": self.severity,
            "message": self.message
        })
    }
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn parse_clip_role_and_profile(stem_origin: Option<&str>, label: &str) -> (SoundRole, Option<String>) {
    if let Some(raw) = stem_origin {
        if let Some(rest) = raw.strip_prefix("diegetic_music:") {
            return (SoundRole::DiegeticMusic, Some(rest.to_string()));
        }
        if raw == "diegetic_music" {
            return (SoundRole::DiegeticMusic, None);
        }
        for prefix in ["dramatic_bgm:", "vocal_song_cn:", "vocal_song_foreign:"] {
            if let Some(rest) = raw.strip_prefix(prefix) {
                return (SoundRole::DramaticBgm, Some(rest.to_string()));
            }
        }
        if raw == "dramatic_bgm" {
            return (SoundRole::DramaticBgm, None);
        }
    }
    if story_music::looks_like_diegetic_track_name(label) {
        (SoundRole::DiegeticMusic, None)
    } else {
        (SoundRole::DramaticBgm, None)
    }
}

fn is_chinese_vocal_song_clip(clip: &super::model::AudioClip) -> bool {
    clip.stem_origin
        .as_deref()
        .is_some_and(|s| s.starts_with("vocal_song_cn"))
}

/// 20ms (50 FPS, 320 samples @ 16kHz) 微观声学体检：
/// - `DIALOGUE_SPECTRAL_MASK`：200–4500 Hz 语音频带 + 宽频双证据遮蔽检测，给出 `reduce_db`；
/// - `VOCAL_LYRIC_CLASH`：中文唱词歌曲与连续 >2.5s 对白重叠时的 800–3500 Hz 唱词冲突检测；
/// - `MUSIC_FRAGMENTED`：16s 内 >=5 次入点或 >=3 段不足 4s 的配乐碎片化检测；
/// - `MUSIC_HARD_JUMP`：80ms 内前后稳态跳变 >10 dB 的硬切/缺淡入淡出检测。
pub fn analyze_micro_acoustics_from_pcm(
    src_pcm_16k: &[i16],
    bgm_pcm_16k: &[i16],
    speech_spans: &[(u64, u64)],
    a3_clips: &[&super::model::AudioClip],
    total_ms: u64,
) -> (Vec<Value>, Value) {
    analyze_micro_acoustics_inner(src_pcm_16k, bgm_pcm_16k, speech_spans, a3_clips, total_ms, 0.0)
}

fn analyze_micro_acoustics_inner(
    src_pcm_16k: &[i16],
    bgm_pcm_16k: &[i16],
    speech_spans: &[(u64, u64)],
    a3_clips: &[&super::model::AudioClip],
    total_ms: u64,
    pocket_eq_cut_db: f64,
) -> (Vec<Value>, Value) {
    use rustfft::{num_complex::Complex, FftPlanner};
    const HOP: usize = 320; // 20ms @ 16kHz (50 FPS)
    const FPS: f64 = 50.0;
    let total_frames = (total_ms as usize).div_ceil(20).max(1);
    let n_frames = total_frames
        .min(src_pcm_16k.len().max(bgm_pcm_16k.len()).div_ceil(HOP).max(1));

    let mut flags: Vec<Value> = Vec::new();
    let mut planner = FftPlanner::<f32>::new();
    let fft = planner.plan_fft_forward(HOP);
    let window: Vec<f32> = (0..HOP)
        .map(|i| 0.5 - 0.5 * (2.0 * std::f32::consts::PI * i as f32 / HOP as f32).cos())
        .collect();
    let win_energy: f64 = window.iter().map(|&w| (w as f64) * (w as f64)).sum::<f64>() * HOP as f64;
    let mut buf = vec![Complex::new(0.0f32, 0.0f32); HOP];

    let mut frame_metrics = |pcm: &[i16]| -> (Vec<f64>, Vec<f64>, Vec<f64>) {
        let mut wide = vec![1e-12_f64; n_frames];
        let mut speech_band = vec![1e-12_f64; n_frames]; // 200-4500 Hz -> bins 4..=90
        let mut lyric_band = vec![1e-12_f64; n_frames]; // 800-3500 Hz -> bins 16..=70
        for f in 0..n_frames {
            let start = f * HOP;
            if start >= pcm.len() {
                break;
            }
            let end = (start + HOP).min(pcm.len());
            let mut sum_sq = 0.0_f64;
            for i in 0..HOP {
                let s = if start + i < end {
                    pcm[start + i] as f32 / 32768.0
                } else {
                    0.0
                };
                sum_sq += (s as f64) * (s as f64);
                buf[i] = Complex::new(s * window[i], 0.0);
            }
            wide[f] = (sum_sq / HOP as f64).max(1e-12);
            if sum_sq > 1e-10 {
                fft.process(&mut buf);
                let mut sp = 0.0_f64;
                let mut ly = 0.0_f64;
                for (k, c) in buf.iter().enumerate().take(91).skip(4) {
                    let p = (c.re as f64) * (c.re as f64) + (c.im as f64) * (c.im as f64);
                    sp += p;
                    if (16..=70).contains(&k) {
                        ly += p;
                    }
                }
                speech_band[f] = (sp / win_energy).max(1e-12);
                lyric_band[f] = (ly / win_energy).max(1e-12);
            }
        }
        (wide, speech_band, lyric_band)
    };

    let (_src_wide, src_sp, src_ly) = frame_metrics(src_pcm_16k);
    let (bgm_wide, bgm_sp, bgm_ly) = frame_metrics(bgm_pcm_16k);

    let smooth = |x: &[f64], w: usize| -> Vec<f64> {
        let half = w / 2;
        (0..x.len())
            .map(|i| {
                let lo = i.saturating_sub(half);
                let hi = (i + half + 1).min(x.len());
                x[lo..hi].iter().sum::<f64>() / (hi - lo) as f64
            })
            .collect()
    };
    let to_db = |p: f64| 10.0 * p.max(1e-12).log10();
    let collect_runs = |mask: &[bool], min_len: usize, max_gap: usize| -> Vec<(usize, usize)> {
        let mut runs = Vec::new();
        let mut cur: Option<(usize, usize)> = None;
        for (i, &hit) in mask.iter().enumerate() {
            if hit {
                match cur {
                    Some((s, last)) if i <= last + max_gap + 1 => cur = Some((s, i)),
                    Some((s, last)) => {
                        if last + 1 - s >= min_len {
                            runs.push((s, last + 1));
                        }
                        cur = Some((i, i));
                    }
                    None => cur = Some((i, i)),
                }
            }
        }
        if let Some((s, last)) = cur {
            if last + 1 - s >= min_len {
                runs.push((s, last + 1));
            }
        }
        runs
    };

    let mut active_speech = vec![false; n_frames];
    for &(s, e) in speech_spans {
        let f0 = (s as usize / 20).min(n_frames);
        let f1 = (e as usize).div_ceil(20).min(n_frames);
        for f in f0..f1 {
            active_speech[f] = true;
        }
    }

    // 1. DIALOGUE_SPECTRAL_MASK
    let ss_src = smooth(&src_sp, 9);
    let ss_bgm = smooth(&bgm_sp, 9);
    let mut mask_hits = vec![false; n_frames];
    let mut gaps_db = vec![99.0_f64; n_frames];
    let mut mask_risk_frames = 0usize;
    if !src_pcm_16k.is_empty() && !bgm_pcm_16k.is_empty() {
        let mut voiced_dbs: Vec<f64> = (0..n_frames)
            .filter(|&f| active_speech[f])
            .map(|f| to_db(ss_src[f]))
            .filter(|&db| db > -48.0)
            .collect();
        voiced_dbs.sort_by(|a, b| a.total_cmp(b));
        let speech_gate_db = voiced_dbs
            .get(voiced_dbs.len() / 2)
            .map(|&med| (med - 13.0).max(-42.0))
            .unwrap_or(-42.0);
        for f in 0..n_frames {
            if !active_speech[f] {
                continue;
            }
            let src_sp_db = to_db(ss_src[f]);
            if src_sp_db < speech_gate_db {
                continue;
            }
            let bgm_sp_db = to_db(ss_bgm[f]) - pocket_eq_cut_db;
            if bgm_sp_db <= -55.0 {
                continue;
            }
            let sp_margin = src_sp_db - bgm_sp_db;
            // 直接使用 200–4500 Hz 语音频段余量，严禁用宽频低音能量 .max(wide_margin) 掩盖人声遮蔽
            let margin = sp_margin;
            gaps_db[f] = margin;
            if margin < 7.0 {
                mask_hits[f] = true;
                mask_risk_frames += 1;
            }
        }
        for (i, j) in collect_runs(&mask_hits, 12, 5) {
            let mut vals: Vec<f64> = (i..j).filter(|&k| mask_hits[k]).map(|k| gaps_db[k]).collect();
            vals.sort_by(|a, b| a.total_cmp(b));
            let med = vals.get(vals.len() / 2).copied().unwrap_or(0.0);
            let reduce_db = ((8.0 - med).clamp(1.5, 12.0) * 10.0).round() / 10.0;
            flags.push(json!({
                "code": "DIALOGUE_SPECTRAL_MASK",
                "level": if med <= 0.0 { "high" } else { "review" },
                "start_ms": (i as u64) * 20,
                "end_ms": (j as u64) * 20,
                "gap_db": (med * 10.0).round() / 10.0,
                "reduce_db": reduce_db,
                "message": format!("200–4500 Hz 语音频段内配乐可能盖住台词（余量 {med:.1} dB），建议压低 {reduce_db:.1} dB")
            }));
        }
    }

    // 2. VOCAL_LYRIC_CLASH（中文唱词歌曲重叠连续 >2.5s 对白；原声静音时不误报，并计入 -3.6 dB 歌曲人声凹槽 EQ）
    let mut lyric_clash_count = 0usize;
    let ly_src = smooth(&src_ly, 9);
    let ly_bgm = smooth(&bgm_ly, 9);
    let vocal_pocket_bonus_db = if pocket_eq_cut_db > 0.0 { 3.60 } else { 0.0 };
    if !src_pcm_16k.is_empty() && !bgm_pcm_16k.is_empty() {
        for clip in a3_clips {
            if !is_chinese_vocal_song_clip(clip) {
                continue;
            }
            for &(s, e) in speech_spans {
                let lo = clip.start_ms.max(s);
                let hi = clip.end_ms().min(e);
                if hi.saturating_sub(lo) < 2_500 {
                    continue;
                }
                let f0 = (lo as usize / 20).min(n_frames);
                let f1 = (hi as usize).div_ceil(20).min(n_frames);
                if f1 <= f0 {
                    continue;
                }
                let mut ms: Vec<f64> = (f0..f1)
                    .map(|k| to_db(ly_src[k]) - (to_db(ly_bgm[k]) - vocal_pocket_bonus_db))
                    .collect();
                ms.sort_by(|a, b| a.total_cmp(b));
                let margin = ms[ms.len() / 2];
                if margin < 10.0 {
                    lyric_clash_count += 1;
                    let reduce_db = ((10.0 - margin).clamp(2.0, 12.0) * 10.0).round() / 10.0;
                    flags.push(json!({
                        "code": "VOCAL_LYRIC_CLASH",
                        "level": if margin < 7.0 { "high" } else { "review" },
                        "start_ms": lo,
                        "end_ms": hi,
                        "gap_db": (margin * 10.0).round() / 10.0,
                        "reduce_db": reduce_db,
                        "message": format!("中文歌曲「{}」与 {:.1}s 连续对白重叠，建议切回同名伴奏/纯配乐或压低 {reduce_db:.1} dB", clip.label, (hi - lo) as f64 / 1000.0)
                    }));
                }
            }
        }
    }

    // 3. MUSIC_FRAGMENTED（16s 窗内 >=5 次入点或 >=3 段不足 4s）
    let mut sorted_clips: Vec<(u64, u64)> = a3_clips
        .iter()
        .map(|c| (c.start_ms, c.end_ms().min(total_ms)))
        .filter(|(a, b)| b > a)
        .collect();
    sorted_clips.sort();
    let mut fragmented_count = 0usize;
    let mut skip_until = 0u64;
    for (i, &(a, _)) in sorted_clips.iter().enumerate() {
        if a < skip_until {
            continue;
        }
        let span: Vec<(u64, u64)> = sorted_clips[i..]
            .iter()
            .copied()
            .take_while(|&(s, _)| s < a + 16_000)
            .collect();
        let short_n = span.iter().filter(|&&(x, y)| y - x < 4_000).count();
        if span.len() >= 5 || (span.len() >= 3 && short_n >= 3) {
            let end_ms = span.last().map(|p| p.1).unwrap_or(a);
            skip_until = end_ms;
            fragmented_count += 1;
            flags.push(json!({
                "code": "MUSIC_FRAGMENTED",
                "level": "review",
                "start_ms": a,
                "end_ms": end_ms,
                "message": format!("16s 内有 {} 次配乐入点（其中 {} 段不足 4s），建议合并或保留连续乐句", span.len(), short_n)
            }));
        }
    }

    // 4. MUSIC_HARD_JUMP（80ms 内前后稳态跳变 > 10 dB；区分剪辑边界/包络阶跃 vs 曲目内部动态重音）
    let mut hard_jump_count = 0usize;
    let mut hard_jump_boundary_count = 0usize;
    if !bgm_pcm_16k.is_empty() && n_frames >= 36 {
        let level_db: Vec<f64> = bgm_wide.iter().map(|&p| to_db(p)).collect();
        let close: Vec<f64> = smooth(&bgm_wide, 3).into_iter().map(to_db).collect();
        let far: Vec<f64> = smooth(&bgm_wide, 9).into_iter().map(to_db).collect();
        let mut jump_mask = vec![false; n_frames];
        let mut jump_val = vec![0.0_f64; n_frames];
        for i in 17..n_frames.saturating_sub(17) {
            let delta = close[i + 2] - close[i - 2];
            let stable = far[i + 5] - far[i - 5];
            if delta * stable <= 0.0 || stable.abs() <= 10.0 || delta.abs() <= 11.0 {
                continue;
            }
            let lo = close[i - 2];
            let hi = close[i + 2];
            if lo.max(hi) < -36.0 {
                continue;
            }
            if (hi - far[i + 5]).abs() > 4.0 || (lo - far[i - 5]).abs() > 4.0 {
                continue;
            }
            let std_of = |xs: &[f64]| -> f64 {
                let mean = xs.iter().sum::<f64>() / xs.len() as f64;
                (xs.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / xs.len() as f64).sqrt()
            };
            let max_step = (i - 2..i + 2)
                .map(|k| (level_db[k + 1] - level_db[k]).abs())
                .fold(0.0_f64, f64::max);
            if max_step >= 7.0
                && std_of(&level_db[i - 17..i - 1]) <= 1.8
                && std_of(&level_db[i + 1..i + 17]) <= 1.8
            {
                jump_mask[i] = true;
                jump_val[i] = delta.abs();
            }
        }
        for (a, b) in collect_runs(&jump_mask, 1, 16) {
            let peak_i = (a..b)
                .max_by(|&x, &y| jump_val[x].total_cmp(&jump_val[y]))
                .unwrap_or(a);
            let louder = close[peak_i + 2] > close[peak_i - 2];
            let jump_ms = (peak_i as u64) * 20;
            let near_clip_edge = a3_clips
                .iter()
                .any(|c| c.start_ms.abs_diff(jump_ms) <= 700 || c.end_ms().abs_diff(jump_ms) <= 700);
            let steep_envelope_step = a3_clips.iter().any(|c| {
                if jump_ms < c.start_ms || jump_ms > c.end_ms() {
                    return false;
                }
                let rel = jump_ms - c.start_ms;
                c.gain_points.windows(2).any(|w| {
                    let (pa, pb) = (&w[0], &w[1]);
                    let in_win = rel >= pa.time_ms.saturating_sub(500)
                        && rel <= pb.time_ms.saturating_add(500);
                    let dt = pb.time_ms.saturating_sub(pa.time_ms);
                    let hi = pa.level.max(pb.level).max(1e-4);
                    let lo = pa.level.min(pb.level).max(1e-4);
                    in_win && dt <= 350 && hi / lo >= 2.0
                })
            });
            let is_cut_or_env_jump = near_clip_edge || steep_envelope_step;
            hard_jump_count += 1;
            if is_cut_or_env_jump {
                hard_jump_boundary_count += 1;
            }
            let dir = if louder { "变响" } else { "变轻" };
            let message = if is_cut_or_env_jump {
                format!("配乐在 80ms 内突然{dir}，请检查是否缺少淡入淡出或存在硬切")
            } else {
                format!("曲目内部在 80ms 内出现明显动态突增/突降（{dir}），如听感突兀可微调包络")
            };
            flags.push(json!({
                "code": "MUSIC_HARD_JUMP",
                "level": if is_cut_or_env_jump { "high" } else { "review" },
                "boundary_jump": is_cut_or_env_jump,
                "start_ms": ((peak_i as u64).saturating_sub(11)) * 20,
                "end_ms": ((peak_i as u64) + 12) * 20,
                "message": message
            }));
        }
    }

    // 5. MUSIC_TOO_SHORT_CUE（长片中出现 < 6.5s 的孤立碎乐段，排除双胞胎伴奏前置）
    let mut short_cue_count = 0usize;
    if total_ms >= 25_000 {
        for clip in a3_clips {
            let is_twin_lead = clip
                .stem_origin
                .as_deref()
                .is_some_and(|s| s.starts_with("dramatic_bgm:"))
                && a3_clips.iter().any(|o| {
                    o.start_ms == clip.end_ms()
                        && o.stem_origin
                            .as_deref()
                            .is_some_and(|s| s.starts_with("vocal_song_"))
                });
            if clip.duration_ms < 6_500 && !is_twin_lead {
                short_cue_count += 1;
                flags.push(json!({
                    "code": "MUSIC_TOO_SHORT_CUE",
                    "level": "review",
                    "start_ms": clip.start_ms,
                    "end_ms": clip.end_ms(),
                    "message": format!("配乐「{}」仅 {:.1}s，过短易显突兀，建议与相邻同情绪场次合并", clip.label, clip.duration_ms as f64 / 1000.0)
                }));
            }
        }
    }

    // 6. BGM_PUMPING_BURSTS（0.5–2.5s 突冒突没：比前后 2s 垫底乐高出 >= 9 dB 且出现 >= 3 次）
    let mut pumping_bursts: Vec<(u64, u64, f64)> = Vec::new();
    if !bgm_pcm_16k.is_empty() && total_ms >= 15_000 {
        const WIN_FRAMES: usize = 25; // 500ms @ 20ms frame
        let n_win = bgm_wide.len() / WIN_FRAMES;
        if n_win >= 12 {
            let mut win_db = vec![-100.0_f64; n_win];
            let mut win_cov = vec![false; n_win];
            for w in 0..n_win {
                let lo = w * WIN_FRAMES;
                let hi = lo + WIN_FRAMES;
                let mean_p = bgm_wide[lo..hi].iter().sum::<f64>() / WIN_FRAMES as f64;
                win_db[w] = to_db(mean_p);
                let mid_ms = (w as u64) * 500 + 250;
                win_cov[w] = a3_clips.iter().any(|c| c.start_ms <= mid_ms && mid_ms <= c.end_ms());
            }
            let median_slice = |s: &[f64]| -> f64 {
                let mut v = s.to_vec();
                v.sort_by(|a, b| a.total_cmp(b));
                v[v.len() / 2]
            };
            let mut w = 4usize;
            while w + 4 < n_win {
                if win_cov[w] && win_db[w] >= -46.0 {
                    let lo = w;
                    while w < n_win && win_cov[w] && win_db[w] >= -46.0 {
                        w += 1;
                    }
                    let hi = w;
                    let len = hi - lo;
                    if (1..=7).contains(&len) && lo >= 4 && hi + 4 <= n_win {
                        let pre_ok = (lo - 4..lo).all(|k| win_cov[k]);
                        let post_ok = (hi..hi + 4).all(|k| win_cov[k]);
                        if pre_ok && post_ok {
                            let pre_med = median_slice(&win_db[lo - 4..lo]);
                            let post_med = median_slice(&win_db[hi..hi + 4]);
                            let peak_db = win_db[lo..hi]
                                .iter()
                                .copied()
                                .fold(-100.0_f64, f64::max);
                            if peak_db - pre_med >= 9.0 && peak_db - post_med >= 9.0 {
                                let delta = (peak_db - pre_med.max(post_med)).max(0.0);
                                pumping_bursts.push((lo as u64 * 500, hi as u64 * 500, delta));
                            }
                        }
                    }
                } else {
                    w += 1;
                }
            }
            if pumping_bursts.len() >= 3 {
                let (s0, _, _) = pumping_bursts[0];
                let (_, e_last, _) = pumping_bursts[pumping_bursts.len() - 1];
                flags.push(json!({
                    "code": "BGM_PUMPING_BURSTS",
                    "level": "high",
                    "start_ms": s0,
                    "end_ms": e_last,
                    "count": pumping_bursts.len(),
                    "message": format!("检测到 {} 处配乐突冒 0.5–2.5s 后骤降消失（起伏 ≥ 9 dB），请降低闪避深度或拉长句间桥接", pumping_bursts.len())
                }));
            }
        }
    }

    let metrics = json!({
        "music_risk_seconds": round2(mask_risk_frames as f64 / FPS),
        "vocal_lyric_clash_count": lyric_clash_count,
        "music_fragmented_count": fragmented_count,
        "music_hard_jump_count": hard_jump_count,
        "music_hard_jump_boundary_count": hard_jump_boundary_count,
        "music_too_short_cue_count": short_cue_count,
        "bgm_pumping_burst_count": pumping_bursts.len(),
        "flag_count": flags.len()
    });
    (flags, metrics)
}

fn apply_vocal_pocket_peaking_16k(samples: &mut [f32], freq_hz: f64, q: f64, gain_db: f64) {
    if samples.is_empty() || gain_db.abs() < 0.05 {
        return;
    }
    const FS: f64 = 16_000.0;
    let a = 10.0_f64.powf(gain_db / 40.0);
    let w0 = 2.0 * std::f64::consts::PI * freq_hz / FS;
    let cos_w0 = w0.cos();
    let alpha = w0.sin() / (2.0 * q);
    let a0 = 1.0 + alpha / a;
    let b0 = (1.0 + alpha * a) / a0;
    let b1 = (-2.0 * cos_w0) / a0;
    let b2 = (1.0 - alpha * a) / a0;
    let a1 = (-2.0 * cos_w0) / a0;
    let a2 = (1.0 - alpha / a) / a0;
    let (mut x1, mut x2, mut y1, mut y2) = (0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64);
    for s in samples.iter_mut() {
        let x = *s as f64;
        let y = b0 * x + b1 * x1 + b2 * x2 - a1 * y1 - a2 * y2;
        x2 = x1;
        x1 = x;
        y2 = y1;
        y1 = y;
        *s = y.clamp(-1.0, 1.0) as f32;
    }
}

fn synthesize_a3_pcm_16k(
    tools: &FfmpegTools,
    a3_clips: &[&super::model::AudioClip],
    a3_vol: f64,
    duck: Option<&Ducking>,
    total_ms: u64,
) -> Vec<i16> {
    let cap_ms = total_ms.min(900_000);
    let total_samples = (cap_ms as usize) * 16;
    if total_samples == 0 || a3_clips.is_empty() || a3_vol <= 0.001 {
        return Vec::new();
    }
    let mut mix = vec![0.0_f32; total_samples];
    let mut any = false;
    for clip in a3_clips {
        let p = Path::new(&clip.path);
        if !p.is_file() || clip.start_ms >= cap_ms {
            continue;
        }
        let dur = clip.duration_ms.min(cap_ms.saturating_sub(clip.start_ms));
        if dur < 40 {
            continue;
        }
        let spd = clip.speed.clamp(0.25, 4.0);
        let src_dur = ((dur as f64) * spd).round() as u64;
        let pcm = decode_clip_pcm_16k(tools, p, clip.source_in_ms, src_dur);
        if pcm.is_empty() {
            continue;
        }
        any = true;
        let offset = (clip.start_ms as usize) * 16;
        let base_gain = (clip.volume * a3_vol) as f32;
        let target_len = ((dur as usize) * 16).min(total_samples.saturating_sub(offset));
        let raw_fi = clip.fade_in_ms.min(dur);
        let raw_fo = clip.fade_out_ms.min(dur);
        let (fi_ms, fo_ms) = if raw_fi.saturating_add(raw_fo) > dur && raw_fi + raw_fo > 0 {
            let scale = dur as f64 / (raw_fi + raw_fo) as f64;
            ((raw_fi as f64 * scale).round() as u64, (raw_fo as f64 * scale).round() as u64)
        } else {
            (raw_fi, raw_fo)
        };
        let fi = ((fi_ms as usize) * 16).max(1);
        let fo = ((fo_ms as usize) * 16).max(1);
        for i in 0..target_len {
            let src_idx = if (spd - 1.0).abs() <= 0.005 {
                i
            } else {
                ((i as f64) * spd).round() as usize
            };
            if src_idx >= pcm.len() {
                break;
            }
            let rel_ms = (i / 16) as u64;
            let duck_gain = duck.map_or(1.0, |d| d.level(clip.start_ms + rel_ms)) as f32;
            let mut g = base_gain * super::dialogue::manual_gain(clip, rel_ms) as f32 * duck_gain;
            if fi_ms > 0 && i < fi {
                let u = (i as f32 / fi as f32).clamp(0.0, 1.0);
                g *= (std::f32::consts::FRAC_PI_2 * u).sin().powf(1.45);
            }
            if fo_ms > 0 && i + fo > target_len {
                let u = ((target_len - i) as f32 / fo as f32).clamp(0.0, 1.0);
                g *= (std::f32::consts::FRAC_PI_2 * u).sin().powf(1.45);
            }
            mix[offset + i] += (pcm[src_idx] as f32 / 32768.0) * g;
        }
    }
    if !any {
        return Vec::new();
    }
    mix.into_iter()
        .map(|v| (v.clamp(-1.0, 1.0) * 32767.0) as i16)
        .collect()
}

fn decode_source_dialogue_pcm_16k(
    tools: &FfmpegTools,
    project: &ProjectFile,
    total_ms: u64,
) -> Vec<i16> {
    let cap_ms = total_ms.min(900_000);
    if cap_ms == 0 {
        return Vec::new();
    }
    let mut mix = vec![0.0_f32; (cap_ms as usize) * 16];
    let mut any = false;
    let (a1_muted, a1_vol, _) = effective_audio_track_export_state(project, "a1");
    if !a1_muted && a1_vol > 0.001 {
        if let Some(vtrack) = project.primary_video_track() {
            if !vtrack.muted && vtrack.volume > 0.001 {
                for clip in &vtrack.clips {
                    if clip.muted || clip.start_ms >= cap_ms || clip.volume <= 0.001 {
                        continue;
                    }
                    let Some(asset) = project.find_media(&clip.media_id) else {
                        continue;
                    };
                    if !asset.has_audio {
                        continue;
                    }
                    let dur = clip.duration_ms.min(cap_ms.saturating_sub(clip.start_ms));
                    let spd = clip.speed.clamp(0.25, 4.0);
                    let src_dur = ((dur as f64) * spd).round() as u64;
                    let pcm = decode_clip_pcm_16k(tools, Path::new(&asset.path), clip.source_in_ms, src_dur);
                    if pcm.is_empty() {
                        continue;
                    }
                    any = true;
                    let gain = (a1_vol * vtrack.volume * clip.volume) as f32;
                    let offset = (clip.start_ms as usize) * 16;
                    let len = ((dur as usize) * 16).min(mix.len().saturating_sub(offset));
                    for i in 0..len {
                        let si = ((i as f64) * spd).round() as usize;
                        if si >= pcm.len() {
                            break;
                        }
                        mix[offset + i] += (pcm[si] as f32 / 32768.0) * gain;
                    }
                }
            }
        }
    }
    let (a2_muted, a2_vol, _) = effective_audio_track_export_state(project, "a2");
    if !a2_muted && a2_vol > 0.001 {
        for clip in &project.audio_clips {
            if clip.track_id != "a2"
                || clip.muted
                || clip.start_ms >= cap_ms
                || clip.volume <= 0.001
            {
                continue;
            }
            let dur = clip.duration_ms.min(cap_ms.saturating_sub(clip.start_ms));
            let spd = clip.speed.clamp(0.25, 4.0);
            let src_dur = ((dur as f64) * spd).round() as u64;
            let pcm = decode_clip_pcm_16k(tools, Path::new(&clip.path), clip.source_in_ms, src_dur);
            if pcm.is_empty() {
                continue;
            }
            any = true;
            // 修复 dub_volume^2 双重相乘：a2_vol 已等于 project.audio_mix.dub_volume
            let gain = (a2_vol * clip.volume) as f32;
            let offset = (clip.start_ms as usize) * 16;
            let len = ((dur as usize) * 16).min(mix.len().saturating_sub(offset));
            for i in 0..len {
                let si = ((i as f64) * spd).round() as usize;
                if si >= pcm.len() {
                    break;
                }
                mix[offset + i] += (pcm[si] as f32 / 32768.0) * gain;
            }
        }
    }
    if any {
        mix.into_iter()
            .map(|v| (v.clamp(-1.0, 1.0) * 32767.0) as i16)
            .collect()
    } else {
        Vec::new()
    }
}

/// 按时间积分计算片段包络均值（取代易失真的关键帧无权算术平均）。
fn clip_mean_envelope_gain(clip: &super::model::AudioClip) -> f64 {
    if clip.gain_points.is_empty() {
        return 1.0;
    }
    let dur = clip.duration_ms.max(1);
    let mut pts = clip.gain_points.clone();
    pts.sort_by_key(|p| p.time_ms);
    let mut area = 0.0_f64;
    if pts[0].time_ms > 0 {
        area += pts[0].level.clamp(0.0, 2.0) * (pts[0].time_ms.min(dur) as f64);
    }
    for w in pts.windows(2) {
        let t0 = w[0].time_ms.min(dur) as f64;
        let t1 = w[1].time_ms.min(dur) as f64;
        if t1 > t0 {
            area += 0.5 * (w[0].level.clamp(0.0, 2.0) + w[1].level.clamp(0.0, 2.0)) * (t1 - t0);
        }
    }
    let last_t = pts.last().unwrap().time_ms.min(dur);
    if last_t < dur {
        area += pts.last().unwrap().level.clamp(0.0, 2.0) * ((dur - last_t) as f64);
    }
    (area / dur as f64).clamp(0.0, 2.0)
}

fn invert_covered(covered: &[(u64, u64)], total_ms: u64) -> Vec<(u64, u64)> {
    let merged = merge_intervals(
        covered
            .iter()
            .copied()
            .filter(|&(a, b)| b > a && a < total_ms)
            .map(|(a, b)| (a, b.min(total_ms)))
            .collect(),
    );
    let mut gaps = Vec::new();
    let mut cursor = 0u64;
    for (s, e) in merged {
        if s > cursor {
            gaps.push((cursor, s));
        }
        cursor = cursor.max(e);
    }
    if total_ms > cursor {
        gaps.push((cursor, total_ms));
    }
    gaps
}

fn normalized_energy_correlation(a: &[f64], b: &[f64]) -> f64 {
    let n = a.len().min(b.len());
    if n < 6 {
        return 0.0;
    }
    let mean_a = a[..n].iter().sum::<f64>() / n as f64;
    let mean_b = b[..n].iter().sum::<f64>() / n as f64;
    let mut num = 0.0f64;
    let mut den_a = 0.0f64;
    let mut den_b = 0.0f64;
    for i in 0..n {
        let da = a[i] - mean_a;
        let db = b[i] - mean_b;
        num += da * db;
        den_a += da * da;
        den_b += db * db;
    }
    let denom = (den_a * den_b).sqrt();
    if denom < 1e-9 {
        0.0
    } else {
        (num / denom).clamp(-1.0, 1.0)
    }
}

fn verify_rendered_mp4_music(
    tools: &FfmpegTools,
    project: &ProjectFile,
    video_path: &Path,
    active_a3: &[&super::model::AudioClip],
    speech_spans: &[(u64, u64)],
    a3_track_vol: f64,
) -> Option<Value> {
    if !video_path.is_file() {
        return None;
    }
    let total_ms = project.rendered_total_duration_ms().max(project.total_duration_ms());
    if total_ms < 200 {
        return None;
    }
    let rendered_pcm = decode_clip_pcm_16k(tools, video_path, 0, total_ms.min(900_000));
    if rendered_pcm.is_empty() {
        return Some(json!({
            "video_path": dunce::simplified(video_path).display().to_string(),
            "mp4_has_audio": false,
            "bgm_detected_in_mp4": false,
            "bgm_audible_segment_count": 0,
            "bgm_total_segment_count": active_a3.len(),
            "rendered_audible_coverage_ratio": 0.0,
            "detail": "最终 MP4 无法解码出有效音轨"
        }));
    }

    // 按跳时黑场投影 A3 与语音区间至成片时钟再与 MP4 对齐
    let projected_a3: Vec<super::model::AudioClip> = project.split_audio_clips_across_time_jumps(
        active_a3.iter().map(|c| (*c).clone()).collect(),
    );
    let projected_speech: Vec<(u64, u64)> = speech_spans
        .iter()
        .flat_map(|&(s, e)| {
            project
                .project_interval_across_time_jumps(s, e)
                .into_iter()
                .map(|(rs, re, _)| (rs, re))
        })
        .collect();

    let rendered_bins = compute_energy_bins_250ms(&rendered_pcm, 0, 1.0);
    let mut bin_map: HashMap<u64, f64> = HashMap::with_capacity(rendered_bins.len());
    for &(t, db) in &rendered_bins {
        bin_map.insert(t / 250, db);
    }

    // 计算对白窗（含全片对白与 BGM 叠加对白）与纯 BGM（非对白）窗的平均响度
    let mut speech_dbs = Vec::new();
    let mut speech_in_bgm_dbs = Vec::new();
    let mut bgm_non_speech_dbs = Vec::new();
    let mut uncovered_non_speech_dbs = Vec::new();
    for &(t, db) in &rendered_bins {
        let in_speech = projected_speech.iter().any(|&(a, b)| t + 250 > a && t < b);
        let in_bgm = projected_a3.iter().any(|c| t + 250 > c.start_ms && t < c.end_ms());
        if in_speech {
            speech_dbs.push(db);
            if in_bgm {
                speech_in_bgm_dbs.push(db);
            }
        } else if in_bgm {
            bgm_non_speech_dbs.push(db);
        } else {
            uncovered_non_speech_dbs.push(db);
        }
    }
    let mean_opt = |xs: &[f64]| -> Option<f64> {
        if xs.is_empty() {
            None
        } else {
            Some(round2(xs.iter().sum::<f64>() / xs.len() as f64))
        }
    };
    let speech_rms = mean_opt(&speech_dbs);
    let speech_in_bgm_rms = mean_opt(&speech_in_bgm_dbs);
    let bgm_rms = mean_opt(&bgm_non_speech_dbs);
    let uncovered_rms = mean_opt(&uncovered_non_speech_dbs);

    let mut audible_segments = 0usize;
    let mut audible_spans: Vec<(u64, u64)> = Vec::new();
    let mut segment_checks = Vec::new();

    for clip in &projected_a3 {
        let dur = clip.duration_ms.min(total_ms.saturating_sub(clip.start_ms));
        if dur < 100 {
            continue;
        }
        let b_start = clip.start_ms / 250;
        let b_end = (clip.start_ms + dur).div_ceil(250);
        let mut mp4_seg_dbs = Vec::new();
        let mut mp4_non_speech_dbs = Vec::new();
        for b in b_start..b_end {
            if let Some(&db) = bin_map.get(&b) {
                mp4_seg_dbs.push(db);
                let bt = b * 250;
                if !projected_speech.iter().any(|&(a, e)| bt + 250 > a && bt < e) {
                    mp4_non_speech_dbs.push(db);
                }
            }
        }
        let seg_mean_db = mean_opt(&mp4_seg_dbs).unwrap_or(-96.0);
        let non_speech_mean_db = mean_opt(&mp4_non_speech_dbs);
        let eff_gain = (clip.volume * a3_track_vol * clip_mean_envelope_gain(clip)).clamp(0.0, 5.0);

        let src_path = Path::new(&clip.path);
        let (src_mean_db, energy_corr) = if src_path.is_file() {
            let src_pcm = decode_clip_pcm_16k(
                tools,
                src_path,
                clip.source_in_ms,
                clip.effective_source_duration_ms().min(90_000),
            );
            if !src_pcm.is_empty() {
                let src_bins = compute_energy_bins_250ms(&src_pcm, 0, eff_gain.max(0.01));
                let src_dbs: Vec<f64> = src_bins.iter().map(|(_, db)| *db).collect();
                let sm = mean_opt(&src_dbs).unwrap_or(-96.0);
                let corr_src: Vec<f64> = if (clip.speed - 1.0).abs() > 0.01 && !src_dbs.is_empty() {
                    (0..mp4_seg_dbs.len())
                        .map(|i| {
                            let idx = ((i as f64) * clip.speed)
                                .round()
                                .clamp(0.0, (src_dbs.len() - 1) as f64)
                                as usize;
                            src_dbs[idx]
                        })
                        .collect()
                } else {
                    src_dbs
                };
                let corr = normalized_energy_correlation(&mp4_seg_dbs, &corr_src);
                (Some(sm), Some(round3(corr)))
            } else {
                (None, None)
            }
        } else {
            (None, None)
        };

        // 源片段无法解码时，不能用假设响度代替实测，也不能把其他音轨认作配乐。
        let source_level_ok = src_mean_db.is_some_and(|db| db > -44.0);
        let mp4_level_ok = if mp4_non_speech_dbs.len() >= 2 {
            non_speech_mean_db.unwrap_or(-96.0) > -46.0
        } else {
            seg_mean_db > -46.0
        };
        let seg_audible = eff_gain >= 0.04 && mp4_level_ok && source_level_ok;
        if seg_audible {
            audible_segments += 1;
            audible_spans.push((clip.start_ms, clip.start_ms + dur));
        }
        segment_checks.push(json!({
            "clip_id": clip.clip_id,
            "label": clip.label,
            "start_ms": clip.start_ms,
            "end_ms": clip.start_ms + dur,
            "effective_gain": round3(eff_gain),
            "gain_ok":eff_gain >= 0.04, "source_level_ok":source_level_ok, "mp4_level_ok":mp4_level_ok,
            "mp4_mean_dbfs": seg_mean_db,
            "mp4_non_speech_mean_dbfs": non_speech_mean_db,
            "expected_bgm_dbfs": src_mean_db,
            "energy_correlation": energy_corr,
            "audible": seg_audible
        }));
    }

    let audible_ms: u64 = merge_intervals(audible_spans)
        .into_iter()
        .map(|(s, e)| e.saturating_sub(s))
        .sum();

    let rendered_audible_ratio = if total_ms > 0 {
        round3((audible_ms as f64 / total_ms as f64).clamp(0.0, 1.0))
    } else {
        0.0
    };
    let bgm_to_dialogue_db = match (bgm_rms, speech_rms) {
        (Some(b), Some(s)) => Some(round2(b - s)),
        _ => None,
    };
    let ducking_contrast_db = match (bgm_rms, speech_in_bgm_rms) {
        (Some(b), Some(sb)) => Some(round2(b - sb)),
        _ => None,
    };

    Some(json!({
        "video_path": dunce::simplified(video_path).display().to_string(),
        "mp4_has_audio": true,
        "bgm_detected_in_mp4": audible_segments > 0,
        "bgm_audible_segment_count": audible_segments,
        "bgm_total_segment_count": projected_a3.len(),
        "rendered_audible_ms": audible_ms,
        "rendered_audible_coverage_ratio": rendered_audible_ratio,
        "mp4_speech_mean_dbfs": speech_rms,
        "mp4_speech_in_bgm_mean_dbfs": speech_in_bgm_rms,
        "mp4_bgm_window_mean_dbfs": bgm_rms,
        "mp4_bgm_window_count": bgm_non_speech_dbs.len(),
        "mp4_uncovered_mean_dbfs": uncovered_rms,
        "bgm_to_dialogue_db_delta": bgm_to_dialogue_db,
        "mp4_ducking_contrast_db": ducking_contrast_db,
        "segments": segment_checks
    }))
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct AuditionReceiptLedger {
    project_id: String,
    #[serde(default)]
    raw_spans_ms: Vec<(u64, u64)>,
    #[serde(default)]
    mix_revision: Option<u64>,
    #[serde(default)]
    mix_video_path: Option<String>,
    #[serde(default)]
    mix_video_mtime_ms: Option<u64>,
    #[serde(default)]
    mix_video_size_bytes: Option<u64>,
    #[serde(default)]
    mix_video_sha256: Option<String>,
    #[serde(default)]
    mix_artifact_id: Option<String>,
    #[serde(default)]
    mix_source_kind: Option<String>,
    #[serde(default)]
    mix_spans_ms: Vec<(u64, u64)>,
    #[serde(default)]
    join_revision: Option<u64>,
    #[serde(default)]
    join_heard: bool,
    #[serde(default)]
    updated_at: String,
}

fn audition_receipt_path(project_id: &str) -> Option<PathBuf> {
    use sha2::{Digest, Sha256};
    #[cfg(not(test))]
    let root = super::model::editor_data_root().ok()?;
    #[cfg(test)]
    let root = {
        thread_local! {static HOME: tempfile::TempDir = tempfile::tempdir().expect("创建测试试听目录");}
        HOME.with(|dir|dir.path().to_path_buf())
    };
    let safe: String = project_id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .take(40)
        .collect();
    let short_hash = hex::encode(&Sha256::digest(project_id.as_bytes())[..6]);
    let dir = root.join("audition-receipts");
    Some(dir.join(format!("{safe}_{short_hash}.json")))
}

fn file_stamp(path: &Path) -> (Option<u64>, Option<u64>) {
    let Ok(meta) = fs::metadata(path) else {
        return (None, None);
    };
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64);
    (mtime, Some(meta.len()))
}

fn read_ledger(path: &Path, project_id: &str) -> AuditionReceiptLedger {
    super::workspace::read::<AuditionReceiptLedger>(path)
        .ok()
        .filter(|l| l.project_id == project_id)
        .unwrap_or_else(|| AuditionReceiptLedger {
            project_id: project_id.to_owned(),
            ..Default::default()
        })
}

// 预览其他视频和工程混音不覆盖正式产物的试听记录。旧项目仍可读取原台账。
fn mix_path(base: &Path, artifact: Option<&str>) -> PathBuf {
    match artifact {
        Some(id) => base.with_extension(format!(
            "mix-{}.json",
            super::workspace::hash(id.as_bytes())
        )),
        None => base.with_extension("preview.json"),
    }
}

enum LedgerScope<'a> {
    Source,
    Mix(Option<&'a str>),
}

fn update_ledger(
    project_id: &str,
    scope: LedgerScope<'_>,
    change: impl FnOnce(&mut AuditionReceiptLedger),
) -> Result<(), EditorError> {
    let base = audition_receipt_path(project_id)
        .ok_or_else(|| EditorError::io_error("无法定位试听记录"))?;
    let _guard = super::workspace::lock(&base.with_extension("lock"))?;
    let file = match scope {
        LedgerScope::Source => base.clone(),
        LedgerScope::Mix(id) => mix_path(&base, id),
    };
    let mut ledger = if file.try_exists().map_err(super::workspace::io_error)? {
        read_ledger(&file, project_id)
    } else {
        read_ledger(&base, project_id)
    };
    change(&mut ledger);
    ledger.updated_at = now_iso();
    super::workspace::write(&file, &ledger)
}

pub fn record_audition_raw(
    project_id: &str,
    start_ms: u64,
    end_ms: u64,
) -> Result<(), EditorError> {
    if end_ms <= start_ms {
        return Ok(());
    }
    update_ledger(project_id, LedgerScope::Source, |ledger| {
        ledger.raw_spans_ms.push((start_ms, end_ms));
        ledger.raw_spans_ms = merge_intervals(std::mem::take(&mut ledger.raw_spans_ms));
    })
}

pub fn record_audition_mix(
    project_id: &str,
    revision: u64,
    start_ms: u64,
    end_ms: u64,
    video_path: Option<&Path>,
) {
    record_mix(project_id, revision, start_ms, end_ms, video_path, None);
}

fn record_mix(
    project_id: &str,
    revision: u64,
    start_ms: u64,
    end_ms: u64,
    video_path: Option<&Path>,
    artifact_id: Option<String>,
) {
    if end_ms <= start_ms {
        return;
    }
    if let Err(error) = record_mix_intervals(
        project_id,
        revision,
        &[(start_ms, end_ms)],
        video_path,
        artifact_id,
    ) {
        eprintln!("无法保存试听记录：{}", error.code);
    }
}

fn record_mix_intervals(
    project_id: &str,
    revision: u64,
    spans: &[(u64, u64)],
    video_path: Option<&Path>,
    artifact_id: Option<String>,
) -> Result<(), EditorError> {
    let expected = artifact_id.clone();
    let canon_video = video_path.map(|p| super::render::canonical_path_key(p));
    let (v_mtime, v_size) = video_path.map(file_stamp).unwrap_or((None, None));
    let digest = video_path.map(super::delivery::fingerprint).transpose()?;
    let src_kind = if video_path.is_some() {
        "rendered_mp4".to_string()
    } else {
        "timeline_synth".to_string()
    };
    update_ledger(
        project_id,
        LedgerScope::Mix(expected.as_deref()),
        |ledger| {
            let reset = ledger.mix_revision != Some(revision)
                || ledger.mix_source_kind.as_deref() != Some(src_kind.as_str())
                || ledger.mix_video_path != canon_video
                || ledger.mix_video_mtime_ms != v_mtime
                || ledger.mix_video_size_bytes != v_size
                || ledger.mix_video_sha256 != digest
                || ledger.mix_artifact_id != artifact_id;
            if reset {
                ledger.mix_spans_ms.clear();
                ledger.mix_revision = Some(revision);
                ledger.mix_video_path = canon_video;
                ledger.mix_video_mtime_ms = v_mtime;
                ledger.mix_video_size_bytes = v_size;
                ledger.mix_video_sha256 = digest;
                ledger.mix_artifact_id = artifact_id;
                ledger.mix_source_kind = Some(src_kind);
            }
            ledger.mix_spans_ms.extend_from_slice(spans);
            ledger.mix_spans_ms = merge_intervals(std::mem::take(&mut ledger.mix_spans_ms));
        },
    )
}

/// 仅供桌面封存播放器使用。登记的是实际播放覆盖，不能替代人工听感或联合签收。
pub(crate) struct PlaybackView {
    pub id: String,
    pub version_id: String,
    pub opened: std::time::Instant,
    playing_since: Option<std::time::Instant>,
    elapsed: std::time::Duration,
    spans: Vec<(u64, u64)>,
}

impl PlaybackView {
    pub(crate) fn new(version_id: String, opened: std::time::Instant) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            version_id,
            opened,
            playing_since: None,
            elapsed: Default::default(),
            spans: vec![],
        }
    }
    // 不能以封存页停留时间替代播放时间。重复的播放或暂停事件均不增加时长。
    pub(crate) fn mark(
        &mut self,
        id: &str,
        playing: bool,
        at: std::time::Instant,
    ) -> Result<(), EditorError> {
        if self.id != id || at < self.opened {
            return Err(super::workspace::conflict());
        }
        if playing {
            self.playing_since.get_or_insert(at);
        } else if let Some(start) = self.playing_since.take() {
            self.elapsed += at.saturating_duration_since(start);
        }
        Ok(())
    }
}

fn checked_intervals(
    spans: Vec<(u64, u64)>,
    duration: u64,
    elapsed_ms: u128,
) -> Result<Vec<(u64, u64)>, EditorError> {
    if spans.is_empty() || spans.iter().any(|&(a, b)| a >= b || b > duration) {
        return Err(EditorError::invalid_input("请先播放当前封存版的有声区间"));
    }
    let merged = merge_intervals(spans);
    let total: u128 = merged.iter().map(|&(a, b)| u128::from(b - a)).sum();
    if total > elapsed_ms {
        return Err(EditorError::invalid_input(
            "播放时长与进度不一致，请正常播放后重试",
        ));
    }
    Ok(merged)
}

pub(crate) fn register_playback(
    p: &ProjectFile,
    path: &Path,
    view: &mut PlaybackView,
    params: &Value,
) -> Result<(), EditorError> {
    let v = super::review::version(p, &view.version_id)?;
    let receipt = p
        .last_delivery
        .as_ref()
        .ok_or_else(super::workspace::conflict)?;
    if params["playback_id"] != view.id
        || params["id"] != v.id
        || params["confirm"] != true
        || v.artifact_id != receipt.artifact_id
        || v.sha256 != receipt.sha256
        || v.has_audio != Some(true)
        || v.revision != p.revision
        || !receipt.matches(p)
        || v.timeline != hex::encode(super::av_sync::timeline_key(p)?)
        || v.sources != super::media_index::sources(p)?
    {
        return Err(super::workspace::conflict());
    }
    super::review::movie(path, v)?;
    let mut times: Vec<(u64, u64)> = serde_json::from_value(params["spans"].clone())
        .map_err(|_| EditorError::invalid_input("试听区间格式错误"))?;
    if times.is_empty() {
        return Err(EditorError::invalid_input("尚未检测到有声播放"));
    }
    times.extend_from_slice(&view.spans);
    if view.playing_since.is_some() {
        return Err(EditorError::invalid_input("请先暂停再登记试听"));
    }
    let spans = checked_intervals(times, v.duration_ms, view.elapsed.as_millis())?;
    record_mix_intervals(
        &p.project_id,
        p.revision,
        &spans,
        Some(Path::new(&receipt.output_path)),
        Some(receipt.artifact_id.clone()),
    )?;
    view.spans = spans;
    Ok(())
}

pub fn record_audition_join(project_id: &str, revision: u64) -> Result<(), EditorError> {
    update_ledger(project_id, LedgerScope::Source, |ledger| {
        ledger.join_revision = Some(revision);
        ledger.join_heard = true;
    })
}

fn current_ledger(project: &ProjectFile, rendered_mp4: Option<&Path>) -> AuditionReceiptLedger {
    let Some(base) = audition_receipt_path(&project.project_id) else {
        return Default::default();
    };
    let common = read_ledger(&base, &project.project_id);
    let bound = project.last_delivery.as_ref().filter(|r| {
        rendered_mp4.is_some_and(|v| {
            super::render::canonical_path_key(v)
                == super::render::canonical_path_key(Path::new(&r.output_path))
        })
    });
    let file = mix_path(&base, bound.map(|r| r.artifact_id.as_str()));
    if file.try_exists().is_ok_and(|exists| !exists) {
        return common;
    }
    let mut mix = read_ledger(&file, &project.project_id);
    mix.raw_spans_ms = common.raw_spans_ms;
    mix.join_revision = common.join_revision;
    mix.join_heard = common.join_heard;
    mix
}

pub fn evaluate_audition_receipt(project: &ProjectFile, rendered_mp4: Option<&Path>) -> Value {
    let ledger=current_ledger(project, rendered_mp4);
    evaluate_ledger(project, rendered_mp4, &ledger)
}

#[cfg(test)]
pub(super) fn record_fixture_mix(p: &ProjectFile) {
    let r = p.last_delivery.as_ref().unwrap();
    record_mix_intervals(
        &p.project_id,
        p.revision,
        &[(0, p.rendered_total_duration_ms())],
        Some(Path::new(&r.output_path)),
        Some(r.artifact_id.clone()),
    )
    .unwrap();
}

pub(crate) fn required_listening_ms(duration_ms: u64) -> u64 {
    duration_ms.max(1).div_ceil(4).min(15_000)
}

fn evaluate_ledger(
    project: &ProjectFile,
    rendered_mp4: Option<&Path>,
    ledger: &AuditionReceiptLedger,
) -> Value {
    let mut total_ms = project
        .rendered_total_duration_ms()
        .max(project.total_duration_ms())
        .max(1);
    if let Some(r) = project.last_delivery.as_ref().filter(|r| {
        rendered_mp4.is_some_and(|v| {
            super::render::canonical_path_key(v)
                == super::render::canonical_path_key(Path::new(&r.output_path))
        })
    }) {
        if let Some(v) = project
            .workspace
            .versions
            .iter()
            .find(|v| v.artifact_id == r.artifact_id && v.sha256 == r.sha256)
        {
            total_ms = total_ms.max(v.duration_ms);
        }
    }
    let raw_heard_ms: u64 = merge_intervals(ledger.raw_spans_ms.clone())
        .iter()
        .map(|&(s, e)| e.min(total_ms).saturating_sub(s.min(total_ms)))
        .sum();
    let raw_coverage_ratio = round3((raw_heard_ms as f64 / total_ms as f64).clamp(0.0, 1.0));
    // 旧凭据缺少内容摘要时，仅保留历史记录，不能据此签收新成片。
    let revision_matched = ledger.project_id == project.project_id
        && ledger.mix_revision == Some(project.revision)
        && if let Some(vp) = rendered_mp4 {
            let (mtime, size) = file_stamp(vp);
            let key = super::render::canonical_path_key(vp);
            let bound = project
                .last_delivery
                .as_ref()
                .filter(|r| super::render::canonical_path_key(Path::new(&r.output_path)) == key);
            ledger.mix_source_kind.as_deref() == Some("rendered_mp4")
                && ledger.mix_video_path.as_deref() == Some(key.as_str())
                && ledger.mix_video_mtime_ms == mtime
                && mtime.is_some()
                && ledger.mix_video_size_bytes == size
                && ledger.mix_artifact_id.as_deref() == bound.map(|r| r.artifact_id.as_str())
                && ledger.mix_video_sha256.as_ref().is_some_and(|expected| {
                    bound.is_none_or(|r| {
                        r.revision == project.revision
                            && r.project_id == project.project_id
                            && &r.sha256 == expected
                    }) && super::delivery::fingerprint(vp).is_ok_and(|actual| &actual == expected)
                })
        } else {
            ledger.mix_source_kind.as_deref() == Some("timeline_synth")
        };
    let mix_spans = if revision_matched {
        merge_intervals(
            ledger
                .mix_spans_ms
                .iter()
                .copied()
                .filter(|&(a, b)| a < b && b <= total_ms)
                .collect(),
        )
    } else {
        Vec::new()
    };
    let mix_heard_ms: u64 = mix_spans
        .iter()
        .map(|&(s, e)| e.min(total_ms).saturating_sub(s.min(total_ms)))
        .sum();
    let mix_coverage_ratio = round3((mix_heard_ms as f64 / total_ms as f64).clamp(0.0, 1.0));
    let ready_for_signoff = revision_matched && mix_heard_ms >= required_listening_ms(total_ms);

    json!({
        "raw_heard_ms": raw_heard_ms,
        "raw_coverage_ratio": raw_coverage_ratio,
        "mix_revision": ledger.mix_revision,
        "mix_source_kind": ledger.mix_source_kind,
        "current_revision": project.revision,
        "revision_matched": revision_matched,
        "mix_heard_ms": mix_heard_ms,
        "mix_coverage_ratio": mix_coverage_ratio,
        "mix_spans_ms": mix_spans,
        "join_heard": ledger.join_heard && ledger.join_revision == Some(project.revision),
        "ready_for_signoff": ready_for_signoff
    })
}

pub(super) fn fresh_last_render_path(project: &ProjectFile) -> Option<PathBuf> {
    if let Some(receipt) = &project.last_delivery {
        let path = PathBuf::from(&receipt.output_path);
        return super::delivery::for_file(project, &path).map(|_| path);
    }
    let report = project.last_render.as_ref()?;
    let path = PathBuf::from(&report.output_path);
    if !path.is_file() {
        return None;
    }
    if let Some(rev) = report.rendered_revision {
        return (rev == project.revision).then_some(path);
    }
    let updated_at_ms = chrono::DateTime::parse_from_rfc3339(&project.updated_at)
        .ok()
        .map(|dt| dt.timestamp_millis().max(0) as u64);
    match (file_stamp(&path).0, updated_at_ms) {
        (Some(mtime), Some(upd)) if mtime.saturating_add(3_000) >= upd => Some(path),
        _ => None,
    }
}

/// 生成供多模态 Agent 实听的混音切片 MP3 并写入试听凭据。
pub fn render_mix_audition_mp3(
    tools: &FfmpegTools,
    project: &ProjectFile,
    video_path: Option<&Path>,
    start_ms: u64,
    seconds: f64,
    out_path: &Path,
) -> Result<Value, EditorError> {
    let total_ms = project
        .rendered_total_duration_ms()
        .max(project.total_duration_ms())
        .max(1_000);
    let safe_start = start_ms.min(total_ms.saturating_sub(500));
    let dur_ms = ((seconds.clamp(2.0, 60.0) * 1000.0).round() as u64)
        .min(total_ms.saturating_sub(safe_start))
        .max(500);
    if let Some(parent) = out_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| EditorError::io_error(format!("创建混音试听目录失败: {e}")))?;
    }
    let resolved_video = video_path.map(Path::to_path_buf).or_else(|| fresh_last_render_path(project));
    let input_stamp = resolved_video.as_deref().map(super::av_sync::stamp).transpose()?;

    let preview=if resolved_video.is_none()&&project.audio_mix.denoise_backend.is_some(){
        let scratch=tempfile::tempdir().map_err(super::workspace::io_error)?;
        let rendered=super::render_store::preview(project,&scratch.path().join("listen.json"),None)?;
        Some((scratch,rendered))
    }else{None};
    let source_kind;
    if let Some(vp) = resolved_video.as_ref().or_else(||preview.as_ref().map(|v|&v.1)) {
        source_kind = if preview.is_some(){"timeline_preview"}else{"rendered_mp4"};
        let ss = format!("{:.3}", safe_start as f64 / 1000.0);
        let t = format!("{:.3}", dur_ms as f64 / 1000.0);
        let out = make_command(&tools.ffmpeg_bin)
            .args([
                "-y", "-hide_banner", "-loglevel", "error", "-ss", &ss, "-t", &t, "-i",
            ])
            .arg(dunce::simplified(vp))
            .args(["-vn", "-ar", "48000", "-ac", "2", "-b:a", "192k"])
            .arg(dunce::simplified(out_path))
            .output()
            .map_err(|e| EditorError::io_error(format!("切片生成混音试听 MP3 失败: {e}")))?;
        if !out.status.success() || !out_path.is_file() {
            return Err(EditorError::io_error("切片生成混音试听 MP3 失败，请确认成片包含音轨"));
        }
    } else {
        source_kind = "timeline_synth";
        let (_, a3_vol, _) = effective_audio_track_export_state(project, "a3");
        let active_a3: Vec<&super::model::AudioClip> = project
            .audio_clips
            .iter()
            .filter(|c| c.track_id == "a3" && !c.muted && c.duration_ms > 0 && c.volume > 0.001)
            .collect();
        let duck = Ducking::analyze(project, tools).ok();
        let dlg_pcm = decode_source_dialogue_pcm_16k(tools, project, total_ms);
        let bgm_pcm = synthesize_a3_pcm_16k(tools, &active_a3, a3_vol, duck.as_ref(), total_ms);
        let mut bgm_f32: Vec<f32> = bgm_pcm.iter().map(|&s| s as f32 / 32768.0).collect();
        if project.audio_mix.bgm_vocal_pocket_eq != Some(false) {
            // 与 render.rs 对齐：使用真实 2050 Hz Q=0.82 -2.15 dB 二阶 peaking 凹槽滤波
            apply_vocal_pocket_peaking_16k(&mut bgm_f32, 2050.0, 0.82, -2.15);
        }
        let lo = (safe_start as usize) * 16;
        let n = (dur_ms as usize) * 16;
        let mut raw_bytes = Vec::with_capacity(n * 2);
        for i in 0..n {
            let idx = lo + i;
            let d = dlg_pcm.get(idx).copied().unwrap_or(0) as f32 / 32768.0;
            let b = bgm_f32.get(idx).copied().unwrap_or(0.0);
            let sample = ((d + b).clamp(-1.0, 1.0) * 32767.0) as i16;
            raw_bytes.extend_from_slice(&sample.to_le_bytes());
        }
        let tmp_pcm = out_path.with_extension("s16le");
        fs::write(&tmp_pcm, &raw_bytes)
            .map_err(|e| EditorError::io_error(format!("写入临时混音 PCM 失败: {e}")))?;
        let enc = make_command(&tools.ffmpeg_bin)
            .args([
                "-y", "-hide_banner", "-loglevel", "error", "-f", "s16le", "-ar", "16000", "-ac",
                "1", "-i",
            ])
            .arg(dunce::simplified(&tmp_pcm))
            .args(["-ar", "24000", "-ac", "1", "-b:a", "48k"])
            .arg(dunce::simplified(out_path))
            .output();
        let _ = fs::remove_file(&tmp_pcm);
        let out = enc.map_err(|e| EditorError::io_error(format!("编码混音试听 MP3 失败: {e}")))?;
        if !out.status.success() || !out_path.is_file() {
            return Err(EditorError::io_error("编码混音试听 MP3 失败"));
        }
    }

    let end_ms = safe_start.saturating_add(dur_ms);
    if resolved_video.as_deref().map(super::av_sync::stamp).transpose()? != input_stamp {
        return Err(EditorError::invalid_input("试听期间成片已变化，请重新试听"));
    }
    let artifact_id = resolved_video.as_deref().and_then(|path| {
        project.last_delivery.as_ref().filter(|r| super::render::canonical_path_key(path)
            == super::render::canonical_path_key(Path::new(&r.output_path))).map(|r| r.artifact_id.clone())
    });
    record_mix_intervals(&project.project_id, project.revision, &[(safe_start, end_ms)],
        resolved_video.as_deref(), artifact_id)?;
    let receipt = evaluate_audition_receipt(project, resolved_video.as_deref());
    Ok(json!({
        "output_path": dunce::simplified(out_path).display().to_string(),
        "source": source_kind,
        "start_ms": safe_start,
        "end_ms": end_ms,
        "duration_ms": dur_ms,
        "audition_receipt": receipt
    }))
}

#[derive(Debug, Clone, Copy, Default)]
pub struct AuditOptions {
    /// 预览模式（如 `music.plan`）：尚未写入真实时间线，也不核验陈旧成片
    pub is_preview: bool,
    /// 忽略工程历史 `last_render`（如刚重新编排 A3、尚未重新导出成片时）
    pub ignore_last_render: bool,
    /// 强制要求当前 revision 的混音试听凭据通过才允许验收 signoff
    pub require_audition_receipt: bool,
}

/// 对当前工程的时间线（以及可选最终导出 MP4）执行完整自动配乐验收审计。
pub fn audit_project(
    project: &ProjectFile,
    tools: Option<&FfmpegTools>,
    video_path: Option<&Path>,
    density_override: Option<&str>,
) -> Value {
    audit_project_with_options(
        project,
        tools,
        video_path,
        density_override,
        AuditOptions::default(),
    )
}

pub fn audit_project_with_options(
    project: &ProjectFile,
    tools: Option<&FfmpegTools>,
    video_path: Option<&Path>,
    density_override: Option<&str>,
    opts: AuditOptions,
) -> Value {
    let total_ms = project.total_duration_ms();
    let density = MusicDensity::resolve(
        density_override,
        project.audio_mix.music_density.as_deref(),
        super::script_context::current(project),
    );
    let (target_min, target_max) = density.coverage_band(super::script_context::current(project));

    let (a3_muted, a3_vol, _) = effective_audio_track_export_state(project, "a3");
    let active_a3: Vec<&super::model::AudioClip> = project
        .audio_clips
        .iter()
        .filter(|c| c.track_id == "a3" && !c.muted && c.duration_ms > 0 && c.volume > 0.001)
        .collect();

    let mut all_bgm_spans: Vec<(u64, u64)> = Vec::new();
    let mut audible_bgm_spans: Vec<(u64, u64)> = Vec::new();
    let mut diegetic_spans: Vec<(u64, u64)> = Vec::new();
    let mut dramatic_spans: Vec<(u64, u64)> = Vec::new();
    let mut unique_tracks: HashSet<String> = HashSet::new();
    let mut unique_moods: HashSet<String> = HashSet::new();
    let mut track_reuse_map: BTreeMap<String, (String, usize, u64, HashSet<String>)> = BTreeMap::new();

    for clip in &active_a3 {
        let s = clip.start_ms.min(total_ms);
        let e = clip.end_ms().min(total_ms);
        if e <= s {
            continue;
        }
        all_bgm_spans.push((s, e));
        let eff_gain = if a3_muted {
            0.0
        } else {
            clip.volume * a3_vol * clip_mean_envelope_gain(clip)
        };
        if eff_gain >= 0.04 {
            audible_bgm_spans.push((s, e));
        }
        let (role, maybe_prof) = parse_clip_role_and_profile(clip.stem_origin.as_deref(), &clip.label);
        match role {
            SoundRole::DiegeticMusic => diegetic_spans.push((s, e)),
            _ => dramatic_spans.push((s, e)),
        }
        let profile_tag = maybe_prof.unwrap_or_else(|| {
            story_music::infer(project, s, e).profile.id.to_string()
        });
        if profile_tag != "silence" {
            unique_moods.insert(profile_tag.clone());
        }
        let track_key = if !clip.path.trim().is_empty() {
            super::render::canonical_path_key(Path::new(&clip.path))
        } else {
            clip.label.clone()
        };
        unique_tracks.insert(track_key.clone());
        let entry = track_reuse_map
            .entry(track_key)
            .or_insert_with(|| (clip.label.clone(), 0, 0, HashSet::new()));
        entry.1 += 1;
        entry.2 = entry.2.saturating_add(e - s);
        entry.3.insert(profile_tag);
    }

    let merged_bgm = merge_intervals(all_bgm_spans);
    let merged_audible = merge_intervals(audible_bgm_spans);
    let merged_diegetic = merge_intervals(diegetic_spans);
    let merged_dramatic = merge_intervals(dramatic_spans);

    let bgm_covered_ms: u64 = merged_bgm.iter().map(|(a, b)| b - a).sum();
    let audible_bgm_ms: u64 = merged_audible.iter().map(|(a, b)| b - a).sum();
    let diegetic_ms: u64 = merged_diegetic.iter().map(|(a, b)| b - a).sum();
    let dramatic_ms: u64 = merged_dramatic.iter().map(|(a, b)| b - a).sum();

    let bgm_coverage_ratio = if total_ms > 0 {
        round3(bgm_covered_ms as f64 / total_ms as f64)
    } else {
        0.0
    };
    let audible_coverage_ratio = if total_ms > 0 {
        round3(audible_bgm_ms as f64 / total_ms as f64)
    } else {
        0.0
    };
    let diegetic_coverage_ratio = if total_ms > 0 {
        round3(diegetic_ms as f64 / total_ms as f64)
    } else {
        0.0
    };
    let dramatic_coverage_ratio = if total_ms > 0 {
        round3(dramatic_ms as f64 / total_ms as f64)
    } else {
        0.0
    };

    let uncovered_raw = invert_covered(&merged_bgm, total_ms);
    let longest_uncovered_ms = uncovered_raw
        .iter()
        .map(|(a, b)| b.saturating_sub(*a))
        .max()
        .unwrap_or(0);
    let uncovered_spans: Vec<Value> = uncovered_raw
        .iter()
        .filter(|(a, b)| b.saturating_sub(*a) >= 500)
        .map(|&(a, b)| {
            json!({
                "start_ms": a,
                "end_ms": b,
                "duration_ms": b - a
            })
        })
        .collect();

    // 分析剧本节点与强冲突未配乐连段
    let mut total_nodes = 0usize;
    let mut silence_nodes = 0usize;
    let mut unjustified_silence_nodes: Vec<String> = Vec::new();
    let mut max_consec_high_conflict_unscored = 0usize;
    let mut cur_consec_high_conflict_unscored = 0usize;
    let mut distinct_script_moods: HashSet<String> = HashSet::new();

    if let Some(ctx) = super::script_context::current(project) {
        let anchors = ctx.anchors(project);
        total_nodes = anchors.len();
        for (i, &(s, sc)) in anchors.iter().enumerate() {
            let e = anchors.get(i + 1).map_or(total_ms, |v| v.0);
            let dir = sc.direction.as_ref();
            let raw_prof = dir.map(|d| d.music_profile.as_str()).unwrap_or("silence");
            let has_bgm_here = merged_bgm.iter().any(|&(bs, be)| bs < e && be > s);
            if !has_bgm_here {
                silence_nodes += 1;
            }
            if raw_prof == "silence" && !has_bgm_here {
                let is_intentional_pause = dir.is_some_and(|d| {
                    let has_reason = d
                        .silence_reason
                        .as_deref()
                        .is_some_and(|r| !r.trim().is_empty() && r.trim() != "无需留白");
                    d.preserve_pause
                        && (matches!(d.silence_kind.as_deref(), Some("full_silence" | "no_bgm"))
                            || has_reason)
                });
                let verdict = story_music::assess_silence_justification(sc, dir);
                if !is_intentional_pause && verdict == story_music::SilenceVerdict::UnjustifiedMixExcuse {
                    unjustified_silence_nodes.push(sc.title.clone());
                }
            }
            let inferred = story_music::infer_scene_emotion_profile(project, sc, s, e);
            if inferred.profile.id != "silence" {
                distinct_script_moods.insert(inferred.profile.id.to_string());
            }
            let high_conflict = inferred.intensity_ref >= 55
                || matches!(
                    inferred.profile.id,
                    "ambush" | "chase" | "reversal" | "standoff" | "vigilance" | "suspense"
                );
            if high_conflict && !has_bgm_here {
                cur_consec_high_conflict_unscored += 1;
                max_consec_high_conflict_unscored =
                    max_consec_high_conflict_unscored.max(cur_consec_high_conflict_unscored);
            } else {
                cur_consec_high_conflict_unscored = 0;
            }
        }
    } else if let Some(sp) = &project.score_plan {
        total_nodes = sp.cues.len();
        for cue in &sp.cues {
            if matches!(cue.action.as_str(), "silence" | "keep" | "focus") {
                silence_nodes += 1;
            }
        }
    }
    let silence_node_ratio = if total_nodes > 0 {
        round3(silence_nodes as f64 / total_nodes as f64)
    } else {
        0.0
    };

    // 评估对白闪避与是否过度压制
    let duck_opt = tools.and_then(|t| Ducking::analyze(project, t).ok());
    let speech_spans: Vec<(u64, u64)> = match &duck_opt {
        Some(d) => d.spans.clone(),
        None => super::automix::dialogue_focus_spans(project),
    };
    let system_spans = super::dialogue::detect_system_broadcast_spans(project);
    let mut ducked_in_bgm_ms = 0u64;
    if project.audio_mix.music_duck && bgm_covered_ms > 0 {
        let all_voice = merge_intervals(
            speech_spans
                .iter()
                .chain(system_spans.iter())
                .copied()
                .collect(),
        );
        for &(bs, be) in &merged_bgm {
            for &(vs, ve) in &all_voice {
                let lo = bs.max(vs);
                let hi = be.min(ve);
                if hi > lo {
                    ducked_in_bgm_ms = ducked_in_bgm_ms.saturating_add(hi - lo);
                }
            }
        }
    }
    let ducked_ratio_in_bgm = if bgm_covered_ms > 0 {
        round3((ducked_in_bgm_ms as f64 / bgm_covered_ms as f64).clamp(0.0, 1.0))
    } else {
        0.0
    };
    let mean_clip_env = if active_a3.is_empty() {
        1.0
    } else {
        round3(
            active_a3.iter().map(|c| clip_mean_envelope_gain(c)).sum::<f64>()
                / active_a3.len() as f64,
        )
    };
    let ducking_active = project.audio_mix.music_duck && (!speech_spans.is_empty() || !system_spans.is_empty());

    // 如提供了导出 MP4 路径（或非预览且允许沿用最近有效导出文件），实测验证成片音轨
    let resolved_video = video_path.map(Path::to_path_buf).or_else(|| {
        if opts.is_preview || opts.ignore_last_render {
            None
        } else {
            fresh_last_render_path(project)
        }
    });
    let mp4_verification = match (tools, resolved_video.as_deref()) {
        (Some(t), Some(vp)) => verify_rendered_mp4_music(t, project, vp, &active_a3, &speech_spans, a3_vol),
        _ => None,
    };

    // 在触发异常 1/2/4 之前先合成真实 A3 PCM 并逐 500ms 窗判定真实可听区间（含 Ducking + gain_points + a3_vol）
    let utterance_spans = {
        let raw = super::automix::dialogue_focus_spans(project);
        if raw.is_empty() {
            speech_spans.clone()
        } else {
            raw
        }
    };
    let synth_bgm_pcm = if !a3_muted && a3_vol > 0.001 && !active_a3.is_empty() {
        tools.map(|ff| synthesize_a3_pcm_16k(ff, &active_a3, a3_vol, duck_opt.as_ref(), total_ms))
    } else {
        None
    };
    let mut audible_gaps = invert_covered(&merged_audible, total_ms);
    let (audible_bgm_ms, audible_coverage_ratio) = if let Some(ref bgm_pcm) = synth_bgm_pcm {
        if !bgm_pcm.is_empty() {
            const W: usize = 8000; // 500ms @ 16kHz
            let mut spans = Vec::new();
            for (wi, chunk) in bgm_pcm.chunks(W).enumerate() {
                let sum_sq: f64 = chunk.iter().map(|&s| (s as f64 / 32768.0).powi(2)).sum();
                let db = 10.0 * (sum_sq / chunk.len().max(1) as f64 + 1e-10).log10();
                if db > -44.0 {
                    let s = (wi as u64) * 500;
                    spans.push((s, (s + 500).min(total_ms)));
                }
            }
            let active = merge_intervals(spans);
            audible_gaps = invert_covered(&active, total_ms);
            let ms: u64 = active.iter().map(|(a, b)| b - a).sum();
            let cov = if total_ms > 0 { round3(ms as f64 / total_ms as f64) } else { 0.0 };
            (ms, cov)
        } else {
            (audible_bgm_ms, audible_coverage_ratio)
        }
    } else {
        (audible_bgm_ms, audible_coverage_ratio)
    };

    let longest_inaudible_ms = audible_gaps.iter().map(|&(a,b)| b.saturating_sub(a)).max().unwrap_or(0);
    // 8 类异常触发器
    let mut anomalies: Vec<MusicAuditAnomaly> = Vec::new();
    let score_plan_exists = project.score_plan.as_ref().is_some_and(|sp| !sp.cues.is_empty());

    // 异常 8：自动配乐标记/规划存在，但有效音乐片段为零
    if active_a3.is_empty() || bgm_covered_ms == 0 {
        anomalies.push(MusicAuditAnomaly::err(
            "ZERO_EFFECTIVE_BGM",
            "时间线 A3 有效配乐片段为零（无任何可听配乐落轨）",
        ));
    }

    // 异常 1：覆盖率低于当前密度档位合理范围
    let low_coverage = (audible_bgm_ms as f64) < target_min * total_ms.max(1) as f64;
    if density != MusicDensity::DiegeticOnly && low_coverage {
        anomalies.push(MusicAuditAnomaly::err(
            "COVERAGE_BELOW_TARGET",
            format!(
                "当前为「{}」模式（建议覆盖率 {:.0}%–{:.0}%），但有效可听配乐覆盖率仅 {:.1}%（最长未达可听阈值区间 {:.1}s）",
                density.label_cn(),
                target_min * 100.0,
                target_max * 100.0,
                audible_coverage_ratio * 100.0,
                longest_inaudible_ms as f64 / 1000.0
            ),
        ));
    }

    // 异常 2：大量剧情节点被设为 silence（克制档位允许最多 70% 节点留白，标准/高密/自适应档位阈值 45%）
    let silence_ratio_threshold = match density {
        MusicDensity::Restrained => 0.72,
        _ => 0.45,
    };
    let max_unjustified_allowed = match density {
        MusicDensity::Restrained => total_nodes / 2 + 1,
        _ => 1,
    };
    if density != MusicDensity::DiegeticOnly
        && total_nodes >= 4
        && (silence_node_ratio >= silence_ratio_threshold
            || unjustified_silence_nodes.len() > max_unjustified_allowed)
    {
        let msg = format!(
            "共 {} 个剧情节点中有 {} 个无配乐（占比 {:.0}%，含 {} 处无正当戏剧理由的静音节点）",
            total_nodes,
            silence_nodes,
            silence_node_ratio * 100.0,
            unjustified_silence_nodes.len()
        );
        if low_coverage {
            anomalies.push(MusicAuditAnomaly::err("EXCESSIVE_SILENCE_NODES", msg));
        } else if !unjustified_silence_nodes.is_empty() {
            anomalies.push(MusicAuditAnomaly::warn("EXCESSIVE_SILENCE_NODES", msg));
        }
    }

    // 异常 3：多个强冲突场景连续没有情绪配乐（克制档位允许最多连续 2 处留白以换取重点突击）
    let conflict_gap_limit = match density {
        MusicDensity::Restrained => 3,
        _ => 2,
    };
    if density != MusicDensity::DiegeticOnly && max_consec_high_conflict_unscored >= conflict_gap_limit {
        anomalies.push(MusicAuditAnomaly::err(
            "HIGH_CONFLICT_UNSCORED",
            format!("存在连续 {max_consec_high_conflict_unscored} 个强冲突/高悬念/反转场景完全缺少情绪配乐"),
        ));
    }

    // 异常 4：音乐轨存在但最终成片听不到（含可听覆盖率低于目标下限与非对白 BGM 窗过低）
    if !active_a3.is_empty() {
        if a3_muted || a3_vol <= 0.01 || audible_bgm_ms == 0 {
            anomalies.push(MusicAuditAnomaly::err(
                "BGM_INAUDIBLE_IN_MP4",
                "A3 轨道存在配乐片段，但轨道静音或实际响度过低导致听不到配乐",
            ));
        } else if let Some(ref mp4) = mp4_verification {
            let detected = mp4["bgm_detected_in_mp4"].as_bool().unwrap_or(false);
            let audible_segs = mp4["bgm_audible_segment_count"].as_u64().unwrap_or(0);
            let ren_cov = mp4["rendered_audible_coverage_ratio"].as_f64().unwrap_or(0.0);
            let win_cnt = mp4["mp4_bgm_window_count"].as_u64().unwrap_or(0);
            let win_db = mp4["mp4_bgm_window_mean_dbfs"].as_f64();
            if !detected || audible_segs == 0 {
                anomalies.push(MusicAuditAnomaly::err(
                    "BGM_INAUDIBLE_IN_MP4",
                    "未能确认成片中的有效配乐，请核对 A3 增益、源片段能量和成片对应区间的电平",
                ));
            } else if density != MusicDensity::DiegeticOnly && mp4["rendered_audible_ms"].as_u64()
                .is_none_or(|ms| (ms as f64) < target_min * project.rendered_total_duration_ms().max(1) as f64) {
                anomalies.push(MusicAuditAnomaly::err(
                    "BGM_INAUDIBLE_IN_MP4",
                    format!(
                        "最终导出 MP4 实测可听配乐覆盖率仅 {:.1}%（低于目标 {:.0}%）",
                        ren_cov * 100.0,
                        target_min * 100.0
                    ),
                ));
            } else if win_cnt >= 8 && win_db.is_some_and(|v| v < -40.0) {
                anomalies.push(MusicAuditAnomaly::err(
                    "BGM_OVER_DUCKED",
                    format!(
                        "最终 MP4 非对白区 BGM 平均响度仅 {:.1} dBFS（低于 -40 dBFS 可听下限）",
                        win_db.unwrap_or(-96.0)
                    ),
                ));
            }
        }
    }

    // 异常 5：音乐被全程过度闪避或包络被压死
    if !active_a3.is_empty() && mean_clip_env < 0.35 {
        anomalies.push(MusicAuditAnomaly::err(
            "BGM_OVER_DUCKED",
            format!("配乐包络增益过低（平均包络增益 {mean_clip_env:.2} < 0.35），请检查是否被持续压死"),
        ));
    } else if !active_a3.is_empty()
        && ducked_ratio_in_bgm >= 0.85
        && project.audio_mix.music_duck_db > 8.0
    {
        anomalies.push(MusicAuditAnomaly::warn(
            "BGM_OVER_DUCKED",
            format!(
                "配乐疑似被过度压低（闪避占比 {:.0}%，深度 {:.1} dB），请核对听感",
                ducked_ratio_in_bgm * 100.0,
                project.audio_mix.music_duck_db
            ),
        ));
    }

    // 异常 6：所有不同情绪使用同一首音乐（单条长曲通篇硬铺 >= 4 种不同剧本情绪同样拦阻）
    let expected_multi_mood = distinct_script_moods.len() >= 2 || unique_moods.len() >= 2;
    let single_clip_monotony = active_a3.len() == 1 && distinct_script_moods.len() >= 4;
    if unique_tracks.len() == 1
        && (active_a3.len() >= 2 || single_clip_monotony)
        && expected_multi_mood
        && density != MusicDensity::DiegeticOnly
    {
        anomalies.push(MusicAuditAnomaly::err(
            "SINGLE_TRACK_MONOTONY",
            format!(
                "本集存在 {} 种不同情绪，但全部 {} 段配乐均强行使用同一首曲目",
                distinct_script_moods.len().max(unique_moods.len()),
                active_a3.len()
            ),
        ));
    }

    // 异常 7：非仅剧情内音乐模式下，只生成了剧情内音乐，没有剧情背景配乐 BGM
    if density != MusicDensity::DiegeticOnly && diegetic_ms > 0 && dramatic_ms == 0 {
        anomalies.push(MusicAuditAnomaly::err(
            "DIEGETIC_ONLY_WITHOUT_DRAMATIC_BGM",
            "仅存在剧情内音乐（如车载舞曲），完全缺失剧情背景情绪配乐 BGM",
        ));
    }

    // 原视频疑似自带音乐冲突检查（仅对未做包络让位的剧情 BGM 告警）
    let original_music_spans = project
        .last_analysis
        .as_ref()
        .and_then(|a| a.audio_classification.as_ref())
        .filter(|c| c.original_music_suspected)
        .map(|c| c.original_music_spans.as_slice())
        .unwrap_or(&[]);
    if !original_music_spans.is_empty() && !project.audio_mix.mute_original_audio {
        let unmitigated_conflict = active_a3.iter().any(|c| {
            let (role, _) = parse_clip_role_and_profile(c.stem_origin.as_deref(), &c.label);
            role == SoundRole::DramaticBgm
                && c.gain_points.is_empty()
                && original_music_spans
                    .iter()
                    .any(|&(os, oe)| oe > c.start_ms && os < c.end_ms())
        });
        if unmitigated_conflict {
            anomalies.push(MusicAuditAnomaly::warn(
                "ORIGINAL_MUSIC_CONFLICT",
                format!(
                    "原视频检测到 {} 段疑似自带背景音乐并与 A3 剧情配乐重叠，建议启用自动避让包络或先分离人声/伴奏",
                    original_music_spans.len()
                ),
            ));
        }
    }

    let pocket_db = if project.audio_mix.bgm_vocal_pocket_eq != Some(false) {
        2.15
    } else {
        0.0
    };
    let (micro_flags, micro_metrics) = if let Some(ff) = tools {
        let src_pcm = decode_source_dialogue_pcm_16k(ff, project, total_ms);
        let bgm_pcm = synth_bgm_pcm.unwrap_or_default();
        analyze_micro_acoustics_inner(
            &src_pcm,
            &bgm_pcm,
            &utterance_spans,
            &active_a3,
            total_ms,
            pocket_db,
        )
    } else {
        analyze_micro_acoustics_inner(&[], &[], &utterance_spans, &active_a3, total_ms, pocket_db)
    };
    if micro_flags.iter().any(|f| f["code"] == "VOCAL_LYRIC_CLASH" && f["level"] == "high") {
        anomalies.push(MusicAuditAnomaly::err(
            "VOCAL_LYRIC_CLASH",
            "存在中文唱词歌曲与长段对白冲突，请切换为同名伴奏/纯配乐或加大避让衰减",
        ));
    } else if micro_flags.iter().any(|f| f["code"] == "VOCAL_LYRIC_CLASH") {
        anomalies.push(MusicAuditAnomaly::warn(
            "VOCAL_LYRIC_CLASH",
            "中文歌曲与对白存在轻度频段叠加，建议复听核对台词清晰度",
        ));
    }
    if micro_flags.iter().any(|f| f["code"] == "DIALOGUE_SPECTRAL_MASK" && f["level"] == "high") {
        anomalies.push(MusicAuditAnomaly::err(
            "DIALOGUE_SPECTRAL_MASK",
            "200–4500 Hz 语音频段内配乐逼近或盖住台词（余量 ≤ 0 dB），请降低配乐底床或加大闪避",
        ));
    }
    if micro_metrics["music_hard_jump_boundary_count"].as_u64().unwrap_or(0) >= 1 {
        anomalies.push(MusicAuditAnomaly::err(
            "MUSIC_HARD_JUMP",
            "检测到 A3 配乐剪辑边界或包络无平滑淡入淡出硬切硬跳，请补齐交叉叠化或淡入淡出",
        ));
    }
    if micro_metrics["music_too_short_cue_count"].as_u64().unwrap_or(0) >= 3 {
        anomalies.push(MusicAuditAnomaly::err(
            "MUSIC_TOO_SHORT_CUE",
            "检测到多处过短碎切配乐片段，请重新按宏观乐章合并排乐",
        ));
    }
    if micro_flags.iter().any(|f| f["code"] == "BGM_PUMPING_BURSTS") {
        anomalies.push(MusicAuditAnomaly::err(
            "BGM_PUMPING_BURSTS",
            "检测到配乐多处突冒 0.5–3.5s 后骤降消失（起伏 ≥ 9 dB），请改用温和闪避与长句间桥接",
        ));
    }

    let audition_receipt = evaluate_audition_receipt(project, resolved_video.as_deref());
    let receipt_ok = audition_receipt["ready_for_signoff"].as_bool().unwrap_or(false);
    if opts.require_audition_receipt && !receipt_ok {
        anomalies.push(MusicAuditAnomaly::err(
            "AUDITION_RECEIPT_MISSING",
            "尚未完成当前版本的混音实听凭据（请先调用 hm_audio_audition_mix / hm-edit audio audition-mix 覆盖 ≥25% 或 ≥15s）",
        ));
    }
    let has_error_anomaly = anomalies.iter().any(|a| a.severity == "error");
    let algorithm_ok = score_plan_exists || !active_a3.is_empty();
    let asset_match_ok = !active_a3.is_empty()
        && active_a3.iter().all(|c| !c.path.trim().is_empty())
        && !anomalies.iter().any(|a| a.code == "SINGLE_TRACK_MONOTONY");
    let timeline_written_ok = !opts.is_preview && !active_a3.is_empty() && !a3_muted && audible_bgm_ms > 0;
    let audio_rendered_ok = if opts.is_preview {
        None
    } else {
        mp4_verification.as_ref().map(|m| {
            m["mp4_has_audio"].as_bool().unwrap_or(false)
                && m["bgm_detected_in_mp4"].as_bool().unwrap_or(false)
        })
    };
    let plan_quality_ok = !active_a3.is_empty() && !a3_muted && audible_bgm_ms > 0 && !has_error_anomaly;
    let listening_audit_passed = !opts.is_preview
        && timeline_written_ok
        && !has_error_anomaly
        && audio_rendered_ok.unwrap_or(true);
    let overall_passed = if opts.is_preview {
        plan_quality_ok
    } else {
        listening_audit_passed
    };

    let track_reuse: Vec<Value> = track_reuse_map
        .into_iter()
        .map(|(path, (name, count, ms, profs))| {
            let mut ps: Vec<String> = profs.into_iter().collect();
            ps.sort();
            json!({
                "name": name,
                "path": path,
                "clip_count": count,
                "total_ms": ms,
                "profiles": ps
            })
        })
        .collect();

    let mut recommendations = Vec::new();
    if has_error_anomaly {
        recommendations.push("建议重新执行自动配乐规划与编排（hm-edit music arrange --density standard --confirm），并确保共享情绪曲库可用".to_string());
    }
    if anomalies.iter().any(|a| a.code == "EXCESSIVE_SILENCE_NODES") {
        recommendations.push("请复核剧本分析中的 silence 节点：雨声、引擎、动作音效与普通对白应由混音和闪避处理，不得整段设为静音".to_string());
    }
    if anomalies.iter().any(|a| a.code == "SINGLE_TRACK_MONOTONY") {
        recommendations.push("请引入多种情绪曲目（悬疑、惊悚、追击、反转、抒情等），不要把剧情内舞曲复用到所有冲突场景".to_string());
    }

    json!({
        "total_duration_ms": total_ms,
        "music_density": density.as_str(),
        "music_density_label": density.label_cn(),
        "target_coverage_range": [target_min, target_max],
        "bgm_covered_ms": bgm_covered_ms,
        "bgm_coverage_ratio": bgm_coverage_ratio,
        "audible_bgm_covered_ms": audible_bgm_ms,
        "audible_bgm_coverage_ratio": audible_coverage_ratio,
        "diegetic_covered_ms": diegetic_ms,
        "diegetic_coverage_ratio": diegetic_coverage_ratio,
        "dramatic_bgm_covered_ms": dramatic_ms,
        "dramatic_bgm_coverage_ratio": dramatic_coverage_ratio,
        "uncovered_spans": uncovered_spans,
        "longest_uncovered_ms": longest_uncovered_ms,
        "longest_inaudible_ms": longest_inaudible_ms,
        "bgm_clip_count": active_a3.len(),
        "unique_track_count": unique_tracks.len(),
        "unique_mood_count": unique_moods.len(),
        "track_reuse": track_reuse,
        "total_node_count": total_nodes,
        "silence_node_count": silence_nodes,
        "silence_node_ratio": silence_node_ratio,
        "unjustified_silence_nodes": unjustified_silence_nodes,
        "consecutive_high_conflict_unscored": max_consec_high_conflict_unscored,
        "ducking": {
            "enabled": project.audio_mix.music_duck,
            "active": ducking_active,
            "duck_db": project.audio_mix.music_duck_db,
            "release_ms": project.audio_mix.music_release_ms,
            "speech_span_count": speech_spans.len(),
            "system_broadcast_span_count": system_spans.len(),
            "ducked_ratio_in_bgm": ducked_ratio_in_bgm,
            "mean_envelope_gain": mean_clip_env,
            "bgm_volume": a3_vol,
            "original_volume": project.audio_mix.original_volume
        },
        "mp4_verification": mp4_verification,
        "audition_receipt": audition_receipt,
        "micro_flags": micro_flags,
        "micro_metrics": micro_metrics,
        "anomalies": anomalies.iter().map(MusicAuditAnomaly::to_json).collect::<Vec<_>>(),
        "stage_status": {
            "algorithm_ok": algorithm_ok,
            "asset_match_ok": asset_match_ok,
            "timeline_written_ok": timeline_written_ok,
            "audio_rendered_ok": audio_rendered_ok,
            "audition_receipt_passed": receipt_ok,
            "listening_audit_passed": listening_audit_passed
        },
        "passed": overall_passed,
        "needs_reevaluation": !overall_passed,
        "recommendations": recommendations
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor_core::model::{init_project_from_media, AudioClip, MediaAsset};
    use crate::editor_core::script_context::{SceneDirection, ScriptContext, ScriptScene};

    fn make_test_project(dur_ms: u64) -> ProjectFile {
        init_project_from_media(
            Some("验收测试".into()),
            MediaAsset {
                media_id: "m1".into(),
                path: "/tmp/demo.mp4".into(),
                duration_ms: dur_ms,
                width: 1280,
                height: 720,
                fps: 24.0,
                has_audio: true,
                size_bytes: 0,
                sha256_prefix: "demo".into(),
                source_clock: None,
                preview: None,
            },
        )
    }

    #[test]
    fn audit_catches_over_silenced_diegetic_only_episode() {
        let mut p = make_test_project(190_000);
        let mk = |pos, title: &str, mood: &str, prof: &str, intensity, reason: &str| ScriptScene {
            title: title.into(),
            mood: mood.into(),
            position: pos,
            cue_id: None,
            scene_position: None,
            location: None,
            time_of_day: None,
            direction: Some(SceneDirection {
                beat: title.into(),
                intent: title.into(),
                pace: "natural".into(),
                edit_hint: reason.into(),
                preserve_pause: prof == "silence",
                music_profile: prof.into(),
                intensity,
                music_reason: reason.into(),
                ..Default::default()
            }),
        };
        p.script_context = Some(ScriptContext {
            source_name: "test".into(),
            analysis_source: "codex".into(),
            episode_arc: "悬疑".into(),
            edit_genre: "suspense".into(),
            recommended_pack: "suspense_noir".into(),
            genre: "悬疑惊悚".into(),
            era: "当代".into(),
            style: "写实".into(),
            tone: "紧张".into(),
            palette: "低频".into(),
            synopsis: "测试".into(),
            pace: "fast".into(),
            characters: vec!["主角".into()],
            cast: vec![],
            scenes: vec![
                mk(0, "片头冲阵", "张扬", "lively", 88, "车载舞曲"),
                mk(1200, "雨夜回忆", "转冷", "silence", 0, "保留雨声和内心旁白，避免音乐遮住说话声"),
                mk(2500, "怪影袭击", "紧张", "silence", 0, "用雨声、金属摩擦与尖叫推动切点"),
                mk(5000, "亮刀抢车", "反转", "silence", 0, "突出钥匙、刀掉落和门锁响声"),
                mk(7000, "音响起舞", "诙谐", "lively", 92, "车载音响开启"),
                mk(8500, "结尾悬念", "不安", "silence", 0, "只留脚步声与呼吸"),
            ],
        });
        p.audio_clips.push(AudioClip {
            word_anchor: None,
            clip_id: "c1".into(),
            track_id: "a3".into(),
            label: "车载舞曲".into(),
            path: "/tmp/drive.wav".into(),
            start_ms: 0,
            duration_ms: 21_000,
            source_in_ms: 0,
            source_duration_ms: 24_000,
            speed: 1.0,
            volume: 0.85,
            muted: false,
            locked: false,
            fade_in_ms: 300,
            fade_out_ms: 300,
            gain_points: vec![],
            subtitle_cue_id: None,
            voice_name: None,
            provider: Some("local_story_match".into()),
            stem_origin: Some("diegetic_music:lively".into()),
            waveform_peaks: vec![],
        });
        p.audio_clips.push(AudioClip {
            word_anchor: None,
            clip_id: "c2".into(),
            track_id: "a3".into(),
            label: "车载舞曲".into(),
            path: "/tmp/drive.wav".into(),
            start_ms: 133_000,
            duration_ms: 13_000,
            source_in_ms: 5_000,
            source_duration_ms: 24_000,
            speed: 1.0,
            volume: 0.85,
            muted: false,
            locked: false,
            fade_in_ms: 100,
            fade_out_ms: 300,
            gain_points: vec![],
            subtitle_cue_id: None,
            voice_name: None,
            provider: Some("local_story_match".into()),
            stem_origin: Some("diegetic_music:lively".into()),
            waveform_peaks: vec![],
        });

        let report = audit_project(&p, None, None, Some("standard"));
        assert_eq!(report["passed"], false);
        assert_eq!(report["needs_reevaluation"], true);
        let codes: HashSet<&str> = report["anomalies"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|a| a["code"].as_str())
            .collect();
        assert!(codes.contains("COVERAGE_BELOW_TARGET"));
        assert!(codes.contains("EXCESSIVE_SILENCE_NODES"));
        assert!(codes.contains("HIGH_CONFLICT_UNSCORED"));
        assert!(codes.contains("DIEGETIC_ONLY_WITHOUT_DRAMATIC_BGM"));
        assert!(codes.contains("SINGLE_TRACK_MONOTONY"));
        assert_eq!(report["stage_status"]["timeline_written_ok"], true);
        assert_eq!(report["stage_status"]["listening_audit_passed"], false);
    }

    #[test]
    fn audit_passes_balanced_diverse_dramatic_episode() {
        let mut p = make_test_project(100_000);
        p.audio_mix.bgm_volume = 0.65;
        let clips = [
            ("c1", "车载舞曲", "/lib/drive.wav", 0, 18_000, "diegetic_music:lively"),
            ("c2", "暗黑悬疑低鸣", "/lib/mystery.mp3", 18_000, 22_000, "dramatic_bgm:suspense"),
            ("c3", "高燃动作追击", "/lib/action.mp3", 48_000, 20_000, "dramatic_bgm:chase"),
            ("c4", "反转蓄力张力", "/lib/reversal.mp3", 68_000, 14_000, "dramatic_bgm:reversal"),
        ];
        for (id, lbl, path, s, d, orig) in clips {
            p.audio_clips.push(AudioClip {
                word_anchor: None,
                clip_id: id.into(),
                track_id: "a3".into(),
                label: lbl.into(),
                path: path.into(),
                start_ms: s,
                duration_ms: d,
                source_in_ms: 0,
                source_duration_ms: 30_000,
                speed: 1.0,
                volume: 0.78,
                muted: false,
                locked: false,
                fade_in_ms: 300,
                fade_out_ms: 400,
                gain_points: vec![],
                subtitle_cue_id: None,
                voice_name: None,
                provider: Some("local_story_match".into()),
                stem_origin: Some(orig.into()),
                waveform_peaks: vec![],
            });
        }
        let report = audit_project(&p, None, None, Some("standard"));
        assert_eq!(report["passed"], true, "report: {report}");
        assert_eq!(report["unique_track_count"], 4);
        assert_eq!(report["stage_status"]["listening_audit_passed"], true);
    }

    #[test]
    fn micro_acoustics_flags_masking_lyric_clash_fragmentation_and_hard_jump() {
        let total_ms = 18_000u64;
        let sr = 16_000usize;
        let n = (total_ms as usize) * sr / 1000;
        let mut src_pcm = vec![0i16; n];
        let mut bgm_pcm = vec![0i16; n];
        // 1. 0..4s: 1 kHz speech vs loud 1 kHz BGM -> DIALOGUE_SPECTRAL_MASK
        // 2. 6..12s: steady quiet BGM jumping sharply (+16 dB) at 9.0s -> MUSIC_HARD_JUMP
        for i in 0..n {
            let t = i as f64 / sr as f64;
            let sine = (2.0 * std::f64::consts::PI * 1000.0 * t).sin();
            if t < 4.0 {
                src_pcm[i] = (sine * 0.12 * 32767.0) as i16;
                bgm_pcm[i] = (sine * 0.15 * 32767.0) as i16;
            } else if (6.0..9.0).contains(&t) {
                bgm_pcm[i] = (sine * 0.03 * 32767.0) as i16;
            } else if (9.0..12.0).contains(&t) {
                bgm_pcm[i] = (sine * 0.25 * 32767.0) as i16;
            }
        }
        let mk = |id: &str, s: u64, d: u64, orig: &str| AudioClip {
            word_anchor: None,
            clip_id: id.into(),
            track_id: "a3".into(),
            label: id.into(),
            path: format!("/tmp/{id}.mp3"),
            start_ms: s,
            duration_ms: d,
            source_in_ms: 0,
            source_duration_ms: d,
            speed: 1.0,
            volume: 0.8,
            muted: false,
            locked: false,
            fade_in_ms: 0,
            fade_out_ms: 0,
            gain_points: vec![],
            subtitle_cue_id: None,
            voice_name: None,
            provider: None,
            stem_origin: Some(orig.into()),
            waveform_peaks: vec![],
        };
        let c_vocal = mk("song", 0, 4_000, "vocal_song_cn:lament");
        let f1 = mk("f1", 5_000, 2_000, "dramatic_bgm:suspense");
        let f2 = mk("f2", 7_500, 2_000, "dramatic_bgm:suspense");
        let f3 = mk("f3", 10_000, 2_000, "dramatic_bgm:suspense");
        let clips = vec![&c_vocal, &f1, &f2, &f3];
        let (flags, metrics) =
            analyze_micro_acoustics_from_pcm(&src_pcm, &bgm_pcm, &[(0, 4_000)], &clips, total_ms);
        let codes: Vec<&str> = flags.iter().filter_map(|f| f["code"].as_str()).collect();
        assert!(codes.contains(&"DIALOGUE_SPECTRAL_MASK"), "flags: {flags:?}");
        assert!(codes.contains(&"VOCAL_LYRIC_CLASH"), "flags: {flags:?}");
        assert!(codes.contains(&"MUSIC_FRAGMENTED"), "flags: {flags:?}");
        assert!(codes.contains(&"MUSIC_HARD_JUMP"), "flags: {flags:?}");
        assert!(metrics["flag_count"].as_u64().unwrap_or(0) >= 4);
    }

    #[test]
    fn t0_audition_gui_only_accepts_watched_intervals_on_movie_clock() {
        let valid =
            checked_intervals(vec![(2000, 4000), (0, 2500), (2000, 4000)], 12000, 4000).unwrap();
        assert_eq!(valid, vec![(0, 4000)]);
        assert!(checked_intervals(vec![], 12000, 12000).is_err());
        assert!(checked_intervals(vec![(0, 12000)], 12000, 3000).is_err());
        assert!(checked_intervals(vec![(0, 12001)], 12000, 15000).is_err());
        assert!(checked_intervals(vec![(1000, 0)], 12000, 5000).is_err());
    }

    #[test]
    fn t0_audition_excludes_idle_and_repeated_player_events() {
        use std::time::{Duration, Instant};
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        assert_eq!(required_listening_ms(12_001), 3001);
        assert_eq!(required_listening_ms(60_001), 15_000);
        let mut view = PlaybackView::new("sealed".into(), start);
        let id = view.id.clone();
        assert!(view.mark("other", true, start).is_err());
        view.mark(&id, false, at(12000)).unwrap();
        assert_eq!(view.elapsed, Duration::ZERO);
        view.mark(&id, true, at(13000)).unwrap();
        view.mark(&id, true, at(13100)).unwrap();
        view.mark(&id, false, at(13792)).unwrap();
        view.mark(&id, false, at(18000)).unwrap();
        assert_eq!(view.elapsed.as_millis(), 792);
        assert!(checked_intervals(vec![(0, 3000)], 12000, view.elapsed.as_millis()).is_err());
        view.mark(&id, true, at(20000)).unwrap();
        view.mark(&id, false, at(22208)).unwrap();
        assert_eq!(view.elapsed.as_millis(), 3000);
    }

    #[test]
    fn t0_audition_rechecks_bound_ledger_after_reopen() {
        use super::super::delivery;
        let dir = tempfile::tempdir().unwrap();
        let mut p = super::super::phase_one::init(dir.path());
        let out = dir.path().join("mix.mp4");
        fs::write(&out, b"fixture").unwrap();
        let mut receipt =
            delivery::DeliveryReceipt::record(&p, "render.mp4", &out, true, None).unwrap();
        let id = receipt.artifact_id.clone();
        receipt.set_music(&json!({"passed":true,"stage_status":{"audio_rendered_ok":true,"audition_receipt_passed":true},
            "audition_receipt":{"ready_for_signoff":true,"mix_heard_ms":500,"mix_spans_ms":[[0,500]]}}));
        p.last_delivery = Some(receipt);
        let heard = || delivery::inspect(&p)["audition_passed"].clone();
        assert_eq!(heard(), false);
        let write = |spans: &[(u64, u64)]| {
            record_mix_intervals(
                &p.project_id,
                p.revision,
                spans,
                Some(&out),
                Some(id.clone()),
            )
            .unwrap()
        };
        write(&[(0, 499), (0, 499)]);
        assert_eq!(heard(), false);
        write(&[(499, 500)]);
        assert_eq!(heard(), true);
        record_audition_mix(&p.project_id, p.revision, 0, 1500, None);
        record_audition_raw(&p.project_id, 0, 50).unwrap();
        record_audition_join(&p.project_id, p.revision).unwrap();
        assert_eq!(heard(), true);
        let audit = evaluate_audition_receipt(&p, Some(&out));
        assert_eq!(audit["raw_heard_ms"], 50);
        assert_eq!(audit["join_heard"], true);
        let base = audition_receipt_path(&p.project_id).unwrap();
        let file = mix_path(&base, Some(&id));
        let mut ledger = read_ledger(&file, &p.project_id);
        ledger.mix_spans_ms = vec![(500, 1000)];
        super::super::workspace::write(&file, &ledger).unwrap();
        assert_eq!(heard(), false);
        ledger.mix_spans_ms = vec![(0, 500)];
        ledger.mix_artifact_id = Some("other".into());
        super::super::workspace::write(&file, &ledger).unwrap();
        assert_eq!(heard(), false);
        write(&[(0, 500)]);
        assert_eq!(heard(), true);
    }

    #[test]
    fn t0_audition_cannot_sign_another_revision_or_missing_file() {
        let mut p = make_test_project(5000);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mix.mp4");
        fs::write(&path, b"mix-a").unwrap();
        let (mtime, size) = file_stamp(&path);
        let mut ledger = AuditionReceiptLedger {
            project_id: p.project_id.clone(),
            mix_revision: Some(p.revision),
            mix_source_kind: Some("rendered_mp4".into()),
            mix_video_path: Some(super::super::render::canonical_path_key(&path)),
            mix_video_mtime_ms: mtime,
            mix_video_size_bytes: size,
            mix_spans_ms: vec![(0, 5000)],
            ..Default::default()
        };
        ledger.mix_video_sha256 = Some(super::super::delivery::fingerprint(&path).unwrap());
        // 1249/5000 虽然显示为 25.0%，原始时长仍未达线。重复听同一区间不能累加。
        ledger.mix_spans_ms = vec![(0,1249),(0,1249),(700,900)];
        let partial = evaluate_ledger(&p, Some(&path), &ledger);
        assert_eq!(partial["mix_heard_ms"],1249);
        assert_eq!(partial["ready_for_signoff"],false);
        ledger.mix_spans_ms.push((1249,1250));
        assert_eq!(
            evaluate_ledger(&p, Some(&path), &ledger)["ready_for_signoff"],
            true
        );
        p.revision += 1;
        assert_eq!(
            evaluate_ledger(&p, Some(&path), &ledger)["ready_for_signoff"],
            false
        );
        p.revision -= 1;
        assert_eq!(
            evaluate_ledger(&p, None, &ledger)["ready_for_signoff"],
            false
        );
        fs::write(&path, b"mix-b").unwrap();
        // 保持统计字段相同，单独验证内容替换。
        ledger.mix_video_mtime_ms = file_stamp(&path).0;
        assert_eq!(
            evaluate_ledger(&p, Some(&path), &ledger)["ready_for_signoff"],
            false
        );
        ledger.mix_video_sha256 = None;
        assert_eq!(
            evaluate_ledger(&p, Some(&path), &ledger)["ready_for_signoff"],
            false
        );
    }

    #[test]
    fn audition_receipt_gate_blocks_until_current_revision_is_auditioned() {
        let mut p = make_test_project(60_000);
        p.project_id = format!("test-receipt-{}", uuid::Uuid::new_v4().simple());
        p.audio_clips.push(AudioClip {
            word_anchor: None,
            clip_id: "b1".into(),
            track_id: "a3".into(),
            label: "悬疑铺底".into(),
            path: "/tmp/s1.mp3".into(),
            start_ms: 0,
            duration_ms: 58_000,
            source_in_ms: 0,
            source_duration_ms: 60_000,
            speed: 1.0,
            volume: 0.7,
            muted: false,
            locked: false,
            fade_in_ms: 200,
            fade_out_ms: 200,
            gain_points: vec![],
            subtitle_cue_id: None,
            voice_name: None,
            provider: None,
            stem_origin: Some("dramatic_bgm:suspense".into()),
            waveform_peaks: vec![],
        });
        let blocked = audit_project_with_options(
            &p,
            None,
            None,
            Some("standard"),
            AuditOptions {
                require_audition_receipt: true,
                ..Default::default()
            },
        );
        assert_eq!(blocked["passed"], false);
        assert_eq!(blocked["stage_status"]["audition_receipt_passed"], false);
        assert!(blocked["anomalies"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["code"] == "AUDITION_RECEIPT_MISSING"));

        record_audition_mix(&p.project_id, p.revision, 0, 16_000, None);
        let allowed = audit_project_with_options(
            &p,
            None,
            None,
            Some("standard"),
            AuditOptions {
                require_audition_receipt: true,
                ..Default::default()
            },
        );
        assert_eq!(allowed["audition_receipt"]["ready_for_signoff"], true);
        assert_eq!(allowed["stage_status"]["audition_receipt_passed"], true);
        if let Some(path) = audition_receipt_path(&p.project_id) {
            let _ = fs::remove_file(path);
        }
    }

    #[test]
    fn micro_acoustics_flags_pumping_bursts_when_bgm_pops_for_short_islands() {
        let total_ms = 26_000u64;
        let sr = 16_000usize;
        let n = (total_ms as usize) * sr / 1000;
        let mut bgm_pcm = vec![0i16; n];
        // Steady quiet bed (~-47 dBFS) with three 1.5s pop-up bursts (~-29 dBFS)
        for i in 0..n {
            let t = i as f64 / sr as f64;
            let burst = (3.5..5.0).contains(&t)
                || (11.0..12.5).contains(&t)
                || (19.0..20.5).contains(&t);
            let amp = if burst { 0.05 } else { 0.006 };
            bgm_pcm[i] = ((2.0 * std::f64::consts::PI * 440.0 * t).sin() * amp * 32767.0) as i16;
        }
        let c = AudioClip {
            word_anchor: None,
            clip_id: "b1".into(),
            track_id: "a3".into(),
            label: "长乐章".into(),
            path: "/tmp/b1.mp3".into(),
            start_ms: 0,
            duration_ms: total_ms,
            source_in_ms: 0,
            source_duration_ms: total_ms,
            speed: 1.0,
            volume: 0.7,
            muted: false,
            locked: false,
            fade_in_ms: 200,
            fade_out_ms: 200,
            gain_points: vec![],
            subtitle_cue_id: None,
            voice_name: None,
            provider: None,
            stem_origin: Some("dramatic_bgm:standoff".into()),
            waveform_peaks: vec![],
        };
        let (flags, metrics) =
            analyze_micro_acoustics_inner(&[], &bgm_pcm, &[], &[&c], total_ms, 0.0);
        assert!(
            flags.iter().any(|f| f["code"] == "BGM_PUMPING_BURSTS"),
            "expected BGM_PUMPING_BURSTS, got flags={flags:?}"
        );
        assert!(metrics["bgm_pumping_burst_count"].as_u64().unwrap_or(0) >= 3);
    }

    #[test]
    fn audit_uses_real_pcm_audible_coverage_for_coverage_below_target() {
        let Ok(tools) = super::super::ffmpeg::resolve_ffmpeg_tools() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let silent_wav = dir.path().join("silent.wav");
        let st = make_command(&tools.ffmpeg_bin)
            .args([
                "-y", "-hide_banner", "-v", "error",
                "-f", "lavfi", "-i", "anullsrc=r=16000:cl=mono:d=10",
            ])
            .arg(&silent_wav)
            .status()
            .unwrap();
        assert!(st.success());

        let mut p = make_test_project(10_000);
        p.audio_mix.bgm_volume = 0.8;
        p.audio_clips.push(AudioClip {
            word_anchor: None,
            clip_id: "s1".into(),
            track_id: "a3".into(),
            label: "静音假配乐".into(),
            path: silent_wav.display().to_string(),
            start_ms: 0,
            duration_ms: 8_500,
            source_in_ms: 0,
            source_duration_ms: 10_000,
            speed: 1.0,
            volume: 0.9,
            muted: false,
            locked: false,
            fade_in_ms: 0,
            fade_out_ms: 0,
            gain_points: vec![],
            subtitle_cue_id: None,
            voice_name: None,
            provider: Some("local_story_match".into()),
            stem_origin: Some("dramatic_bgm:suspense".into()),
            waveform_peaks: vec![],
        });
        let report = audit_project(&p, Some(&tools), None, Some("standard"));
        assert_eq!(report["passed"], false, "silent A3 PCM must fail audit: {report}");
        assert_eq!(report["audible_bgm_coverage_ratio"], 0.0);
        let codes: Vec<&str> = report["anomalies"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|a| a["code"].as_str())
            .collect();
        assert!(
            codes.contains(&"COVERAGE_BELOW_TARGET"),
            "expected COVERAGE_BELOW_TARGET from real PCM, got {codes:?}"
        );
    }

    #[test]
    fn fresh_last_render_path_checks_rendered_revision_and_rejects_stale_edits() {
        let dir = tempfile::tempdir().unwrap();
        let mp4 = dir.path().join("out.mp4");
        fs::write(&mp4, b"dummy").unwrap();
        let mut p = make_test_project(10_000);
        p.revision = 5;
        p.updated_at = "2099-01-01T00:00:00Z".into();
        p.last_render = Some(super::super::model::RenderReport {
            output_path: mp4.display().to_string(),
            decoded_duration_ms: 10_000,
            width: 854,
            height: 480,
            integrated_lufs: Some(-16.0),
            true_peak_dbtp: Some(-1.2),
            encoder_used: "libx264".into(),
            audit_passed: true,
            mono_phase_warnings: vec![],
            quiet_hf_hiss_p10_dbfs: None,
            hf_hiss_warning: None,
            music_audit: None,
            rendered_revision: Some(5),
        });
        assert_eq!(fresh_last_render_path(&p).as_deref(), Some(mp4.as_path()));
        p.revision = 6;
        assert!(fresh_last_render_path(&p).is_none());
    }

    #[test]
    fn verify_rendered_mp4_music_flags_missing_bgm_on_non_speech_bins() {
        let Ok(tools) = super::super::ffmpeg::resolve_ffmpeg_tools() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let src_bgm = dir.path().join("bgm.wav");
        let out_mp4 = dir.path().join("no_bgm_in_mix.mp4");
        let st1 = make_command(&tools.ffmpeg_bin)
            .args([
                "-y", "-hide_banner", "-v", "error",
                "-f", "lavfi", "-i", "sine=frequency=220:sample_rate=16000:duration=6",
            ])
            .arg(&src_bgm)
            .status()
            .unwrap();
        assert!(st1.success());
        let st2 = make_command(&tools.ffmpeg_bin)
            .args([
                "-y", "-hide_banner", "-v", "error",
                "-f", "lavfi", "-i", "color=c=black:s=160x90:r=24:d=6",
                "-f", "lavfi", "-i", "aevalsrc='if(lt(t,2),0.5*sin(2*PI*440*t),0)':s=48000:d=6",
                "-map", "0:v:0", "-map", "1:a:0",
                "-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p",
                "-c:a", "aac", "-ac", "2", "-ar", "48000", "-shortest",
            ])
            .arg(&out_mp4)
            .status()
            .unwrap();
        assert!(st2.success());

        let p = make_test_project(6_000);
        let clip = AudioClip {
            word_anchor: None,
            clip_id: "b1".into(),
            track_id: "a3".into(),
            label: "应有配乐".into(),
            path: src_bgm.display().to_string(),
            start_ms: 0,
            duration_ms: 6_000,
            source_in_ms: 0,
            source_duration_ms: 6_000,
            speed: 1.0,
            volume: 0.8,
            muted: false,
            locked: false,
            fade_in_ms: 0,
            fade_out_ms: 0,
            gain_points: vec![],
            subtitle_cue_id: None,
            voice_name: None,
            provider: None,
            stem_origin: Some("dramatic_bgm:suspense".into()),
            waveform_peaks: vec![],
        };
        let res = verify_rendered_mp4_music(&tools, &p, &out_mp4, &[&clip], &[(0, 2_000)], 0.8)
            .expect("verification result");
        assert_eq!(res["bgm_audible_segment_count"], 0, "res={res}");
        assert_eq!(res["bgm_detected_in_mp4"], false, "res={res}");
    }
}
