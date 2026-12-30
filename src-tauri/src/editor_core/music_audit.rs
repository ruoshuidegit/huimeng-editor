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
    model::{editor_data_root, effective_audio_track_state, now_iso, EditorError, ProjectFile},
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

    let (src_wide, src_sp, src_ly) = frame_metrics(src_pcm_16k);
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
    let sw_src = smooth(&src_wide, 9);
    let sw_bgm = smooth(&bgm_wide, 9);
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
            let wide_margin = to_db(sw_src[f]) - to_db(sw_bgm[f]) - 3.0;
            let margin = sp_margin.max(wide_margin);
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

    // 2. VOCAL_LYRIC_CLASH（中文唱词歌曲重叠连续 >2.5s 对白）
    let mut lyric_clash_count = 0usize;
    let ly_src = smooth(&src_ly, 9);
    let ly_bgm = smooth(&bgm_ly, 9);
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
            let margin = if !src_pcm_16k.is_empty() && !bgm_pcm_16k.is_empty() && f1 > f0 {
                let mut ms: Vec<f64> = (f0..f1).map(|k| to_db(ly_src[k]) - to_db(ly_bgm[k])).collect();
                ms.sort_by(|a, b| a.total_cmp(b));
                ms[ms.len() / 2]
            } else {
                0.0
            };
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

    // 4. MUSIC_HARD_JUMP（80ms 内前后稳态跳变 > 10 dB）
    let mut hard_jump_count = 0usize;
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
            hard_jump_count += 1;
            flags.push(json!({
                "code": "MUSIC_HARD_JUMP",
                "level": "review",
                "start_ms": ((peak_i as u64).saturating_sub(11)) * 20,
                "end_ms": ((peak_i as u64) + 12) * 20,
                "message": format!("配乐在 80ms 内突然{}，请检查是否缺少淡入淡出或存在硬切", if louder { "变响" } else { "变轻" })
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
                if win_cov[w] && win_db[w] >= -36.0 {
                    let lo = w;
                    while w < n_win && win_cov[w] && win_db[w] >= -36.0 {
                        w += 1;
                    }
                    let hi = w;
                    let len = hi - lo;
                    if (1..=5).contains(&len) && lo >= 4 && hi + 4 <= n_win {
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
        "music_too_short_cue_count": short_cue_count,
        "bgm_pumping_burst_count": pumping_bursts.len(),
        "flag_count": flags.len()
    });
    (flags, metrics)
}

fn synthesize_a3_pcm_16k(
    tools: &FfmpegTools,
    a3_clips: &[&super::model::AudioClip],
    a3_vol: f64,
    duck: Option<&Ducking>,
    total_ms: u64,
) -> Vec<i16> {
    let total_samples = ((total_ms.min(300_000) as usize) * 16).max(0);
    if total_samples == 0 || a3_clips.is_empty() || a3_vol <= 0.001 {
        return Vec::new();
    }
    let mut mix = vec![0.0_f32; total_samples];
    let mut any = false;
    for clip in a3_clips {
        let p = Path::new(&clip.path);
        if !p.is_file() || clip.start_ms >= total_ms.min(300_000) {
            continue;
        }
        let dur = clip
            .duration_ms
            .min(total_ms.min(300_000).saturating_sub(clip.start_ms));
        if dur < 40 {
            continue;
        }
        let pcm = decode_clip_pcm_16k(tools, p, clip.source_in_ms, dur);
        if pcm.is_empty() {
            continue;
        }
        any = true;
        let offset = (clip.start_ms as usize) * 16;
        let base_gain = (clip.volume * a3_vol) as f32;
        let fi = ((clip.fade_in_ms as usize) * 16).max(1);
        let fo = ((clip.fade_out_ms as usize) * 16).max(1);
        let len = pcm.len().min(total_samples.saturating_sub(offset));
        for i in 0..len {
            let rel_ms = (i / 16) as u64;
            let duck_gain = duck.map_or(1.0, |d| d.level(clip.start_ms + rel_ms)) as f32;
            let mut g = base_gain * super::dialogue::manual_gain(clip, rel_ms) as f32 * duck_gain;
            if clip.fade_in_ms > 0 && i < fi {
                let u = (i as f32 / fi as f32).clamp(0.0, 1.0);
                g *= (std::f32::consts::FRAC_PI_2 * u).sin().powf(1.45);
            }
            if clip.fade_out_ms > 0 && i + fo > len {
                let u = ((len - i) as f32 / fo as f32).clamp(0.0, 1.0);
                g *= (std::f32::consts::FRAC_PI_2 * u).sin().powf(1.45);
            }
            mix[offset + i] += (pcm[i] as f32 / 32768.0) * g;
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
    let cap_ms = total_ms.min(300_000);
    if cap_ms == 0 {
        return Vec::new();
    }
    let mut mix = vec![0.0_f32; (cap_ms as usize) * 16];
    let mut any = false;
    if !project.audio_mix.mute_original_audio && project.audio_mix.original_volume > 0.001 {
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
                    let pcm = decode_clip_pcm_16k(tools, Path::new(&asset.path), clip.source_in_ms, dur);
                    if pcm.is_empty() {
                        continue;
                    }
                    any = true;
                    let gain = (project.audio_mix.original_volume * vtrack.volume * clip.volume) as f32;
                    let offset = (clip.start_ms as usize) * 16;
                    let len = pcm.len().min(mix.len().saturating_sub(offset));
                    for i in 0..len {
                        mix[offset + i] += (pcm[i] as f32 / 32768.0) * gain;
                    }
                }
            }
        }
    }
    if project.audio_mix.dub_volume > 0.001 {
        let (a2_muted, a2_vol, _) = effective_audio_track_state(project, "a2");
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
                let pcm = decode_clip_pcm_16k(tools, Path::new(&clip.path), clip.source_in_ms, dur);
                if pcm.is_empty() {
                    continue;
                }
                any = true;
                let gain = (project.audio_mix.dub_volume * a2_vol * clip.volume) as f32;
                let offset = (clip.start_ms as usize) * 16;
                let len = pcm.len().min(mix.len().saturating_sub(offset));
                for i in 0..len {
                    mix[offset + i] += (pcm[i] as f32 / 32768.0) * gain;
                }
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

fn clip_mean_envelope_gain(clip: &super::model::AudioClip) -> f64 {
    if clip.gain_points.is_empty() {
        return 1.0;
    }
    let sum: f64 = clip.gain_points.iter().map(|p| p.level.clamp(0.0, 2.0)).sum();
    (sum / clip.gain_points.len() as f64).clamp(0.0, 2.0)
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
    let rendered_pcm = decode_clip_pcm_16k(tools, video_path, 0, total_ms.min(600_000));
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
        let in_speech = speech_spans.iter().any(|&(a, b)| t + 250 > a && t < b);
        let in_bgm = active_a3.iter().any(|c| t + 250 > c.start_ms && t < c.end_ms());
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

    for clip in active_a3 {
        let dur = clip.duration_ms.min(total_ms.saturating_sub(clip.start_ms));
        if dur < 100 {
            continue;
        }
        let b_start = clip.start_ms / 250;
        let b_end = (clip.start_ms + dur).div_ceil(250);
        let mut mp4_seg_dbs = Vec::new();
        for b in b_start..b_end {
            if let Some(&db) = bin_map.get(&b) {
                mp4_seg_dbs.push(db);
            }
        }
        let seg_mean_db = mean_opt(&mp4_seg_dbs).unwrap_or(-96.0);
        let eff_gain = (clip.volume * a3_track_vol * clip_mean_envelope_gain(clip)).clamp(0.0, 5.0);

        // 读取 BGM 源片段，计算源曲可听度及与成片能量的相关性
        let src_path = Path::new(&clip.path);
        let (src_mean_db, energy_corr) = if src_path.is_file() {
            let src_pcm = decode_clip_pcm_16k(
                tools,
                src_path,
                clip.source_in_ms,
                clip.effective_source_duration_ms().min(30_000),
            );
            if !src_pcm.is_empty() {
                let src_bins = compute_energy_bins_250ms(&src_pcm, 0, eff_gain.max(0.01));
                let src_dbs: Vec<f64> = src_bins.iter().map(|(_, db)| *db).collect();
                let sm = mean_opt(&src_dbs).unwrap_or(-96.0);
                let corr = normalized_energy_correlation(&mp4_seg_dbs, &src_dbs);
                (Some(sm), Some(round3(corr)))
            } else {
                (None, None)
            }
        } else {
            (None, None)
        };

        let expected_bgm_db = src_mean_db.unwrap_or(-32.0);
        // 判定该段配乐在成片中是否实际可听：
        // 1) 渲染成片在该段非静音 (> -46 dBFS)，2) 源曲叠加有效增益本身可听 (> -44 dBFS)，3) 有效增益 > 0.04。
        let seg_audible = eff_gain >= 0.04 && seg_mean_db > -46.0 && expected_bgm_db > -44.0;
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
            "mp4_mean_dbfs": seg_mean_db,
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
        "bgm_total_segment_count": active_a3.len(),
        "rendered_audible_ms": audible_ms,
        "rendered_audible_coverage_ratio": rendered_audible_ratio,
        "mp4_speech_mean_dbfs": speech_rms,
        "mp4_speech_in_bgm_mean_dbfs": speech_in_bgm_rms,
        "mp4_bgm_window_mean_dbfs": bgm_rms,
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
    mix_spans_ms: Vec<(u64, u64)>,
    #[serde(default)]
    join_revision: Option<u64>,
    #[serde(default)]
    join_heard: bool,
    #[serde(default)]
    updated_at: String,
}

fn audition_receipt_path(project_id: &str) -> Option<PathBuf> {
    let root = editor_data_root().ok()?;
    let safe: String = project_id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    let dir = root.join("audition-receipts");
    let _ = fs::create_dir_all(&dir);
    Some(dir.join(format!("{safe}.json")))
}

fn load_audition_ledger(project_id: &str) -> AuditionReceiptLedger {
    let Some(path) = audition_receipt_path(project_id) else {
        return AuditionReceiptLedger {
            project_id: project_id.to_string(),
            ..Default::default()
        };
    };
    fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| AuditionReceiptLedger {
            project_id: project_id.to_string(),
            ..Default::default()
        })
}

fn save_audition_ledger(ledger: &AuditionReceiptLedger) {
    if let Some(path) = audition_receipt_path(&ledger.project_id) {
        if let Ok(raw) = serde_json::to_string_pretty(ledger) {
            let _ = fs::write(path, raw);
        }
    }
}

pub fn record_audition_raw(project_id: &str, start_ms: u64, end_ms: u64) {
    if end_ms <= start_ms {
        return;
    }
    let mut ledger = load_audition_ledger(project_id);
    ledger.raw_spans_ms.push((start_ms, end_ms));
    ledger.raw_spans_ms = merge_intervals(ledger.raw_spans_ms);
    ledger.updated_at = now_iso();
    save_audition_ledger(&ledger);
}

pub fn record_audition_mix(
    project_id: &str,
    revision: u64,
    start_ms: u64,
    end_ms: u64,
    video_path: Option<&Path>,
) {
    if end_ms <= start_ms {
        return;
    }
    let mut ledger = load_audition_ledger(project_id);
    let canon_video = video_path.map(|p| super::render::canonical_path_key(p));
    if ledger.mix_revision != Some(revision)
        || (canon_video.is_some() && ledger.mix_video_path != canon_video)
    {
        ledger.mix_spans_ms.clear();
        ledger.mix_revision = Some(revision);
        ledger.mix_video_path = canon_video;
    }
    ledger.mix_spans_ms.push((start_ms, end_ms));
    ledger.mix_spans_ms = merge_intervals(ledger.mix_spans_ms);
    ledger.updated_at = now_iso();
    save_audition_ledger(&ledger);
}

pub fn record_audition_join(project_id: &str, revision: u64) {
    let mut ledger = load_audition_ledger(project_id);
    ledger.join_heard = true;
    ledger.join_revision = Some(revision);
    ledger.updated_at = now_iso();
    save_audition_ledger(&ledger);
}

pub fn evaluate_audition_receipt(project: &ProjectFile, rendered_mp4: Option<&Path>) -> Value {
    let ledger = load_audition_ledger(&project.project_id);
    let total_ms = project.total_duration_ms().max(1);
    let raw_heard_ms: u64 = ledger
        .raw_spans_ms
        .iter()
        .map(|&(s, e)| e.min(total_ms).saturating_sub(s.min(total_ms)))
        .sum();
    let raw_coverage_ratio = round3((raw_heard_ms as f64 / total_ms as f64).clamp(0.0, 1.0));
    let video_matches = match (rendered_mp4, ledger.mix_video_path.as_deref()) {
        (Some(vp), Some(recorded)) => super::render::canonical_path_key(vp) == recorded,
        _ => false,
    };
    let revision_matched = ledger.mix_revision == Some(project.revision) || video_matches;
    let mix_spans = if revision_matched {
        ledger.mix_spans_ms.clone()
    } else {
        Vec::new()
    };
    let mix_heard_ms: u64 = mix_spans
        .iter()
        .map(|&(s, e)| e.min(total_ms).saturating_sub(s.min(total_ms)))
        .sum();
    let mix_coverage_ratio = round3((mix_heard_ms as f64 / total_ms as f64).clamp(0.0, 1.0));
    let ready_for_signoff =
        revision_matched && (mix_coverage_ratio >= 0.25 || mix_heard_ms >= 15_000.min(total_ms));

    json!({
        "raw_heard_ms": raw_heard_ms,
        "raw_coverage_ratio": raw_coverage_ratio,
        "mix_revision": ledger.mix_revision,
        "current_revision": project.revision,
        "revision_matched": revision_matched,
        "mix_heard_ms": mix_heard_ms,
        "mix_coverage_ratio": mix_coverage_ratio,
        "mix_spans_ms": mix_spans,
        "join_heard": ledger.join_heard,
        "ready_for_signoff": ready_for_signoff
    })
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
    let total_ms = project.total_duration_ms().max(1_000);
    let safe_start = start_ms.min(total_ms.saturating_sub(500));
    let dur_ms = ((seconds.clamp(2.0, 60.0) * 1000.0).round() as u64)
        .min(total_ms.saturating_sub(safe_start))
        .max(500);
    if let Some(parent) = out_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| EditorError::io_error(format!("创建混音试听目录失败: {e}")))?;
    }
    let resolved_video = video_path
        .map(Path::to_path_buf)
        .filter(|p| p.is_file())
        .or_else(|| {
            project
                .last_render
                .as_ref()
                .map(|r| PathBuf::from(&r.output_path))
                .filter(|p| p.is_file())
        });

    let source_kind;
    if let Some(ref vp) = resolved_video {
        source_kind = "rendered_mp4";
        let ss = format!("{:.3}", safe_start as f64 / 1000.0);
        let t = format!("{:.3}", dur_ms as f64 / 1000.0);
        let out = make_command(&tools.ffmpeg_bin)
            .args([
                "-y", "-hide_banner", "-loglevel", "error", "-ss", &ss, "-t", &t, "-i",
            ])
            .arg(dunce::simplified(vp))
            .args(["-vn", "-ar", "24000", "-ac", "1", "-b:a", "48k"])
            .arg(dunce::simplified(out_path))
            .output()
            .map_err(|e| EditorError::io_error(format!("切片生成混音试听 MP3 失败: {e}")))?;
        if !out.status.success() || !out_path.is_file() {
            return Err(EditorError::io_error("切片生成混音试听 MP3 失败，请确认成片包含音轨"));
        }
    } else {
        source_kind = "timeline_synth";
        let (_, a3_vol, _) = effective_audio_track_state(project, "a3");
        let active_a3: Vec<&super::model::AudioClip> = project
            .audio_clips
            .iter()
            .filter(|c| c.track_id == "a3" && !c.muted && c.duration_ms > 0 && c.volume > 0.001)
            .collect();
        let duck = Ducking::analyze(project, tools).ok();
        let dlg_pcm = decode_source_dialogue_pcm_16k(tools, project, total_ms);
        let bgm_pcm = synthesize_a3_pcm_16k(tools, &active_a3, a3_vol, duck.as_ref(), total_ms);
        let pocket_scale = if project.audio_mix.bgm_vocal_pocket_eq != Some(false) {
            10.0_f32.powf(-2.15 / 20.0)
        } else {
            1.0
        };
        let lo = (safe_start as usize) * 16;
        let n = (dur_ms as usize) * 16;
        let mut raw_bytes = Vec::with_capacity(n * 2);
        for i in 0..n {
            let idx = lo + i;
            let d = dlg_pcm.get(idx).copied().unwrap_or(0) as f32 / 32768.0;
            let b = bgm_pcm.get(idx).copied().unwrap_or(0) as f32 / 32768.0 * pocket_scale;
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
    record_audition_mix(
        &project.project_id,
        project.revision,
        safe_start,
        end_ms,
        resolved_video.as_deref(),
    );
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

    let (a3_muted, a3_vol, _) = effective_audio_track_state(project, "a3");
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
            clip.path.clone()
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

    // 如提供了导出 MP4 路径（或非预览且允许沿用最近导出文件），实测验证成片音轨
    let resolved_video = video_path.map(Path::to_path_buf).or_else(|| {
        if opts.is_preview || opts.ignore_last_render {
            None
        } else {
            project
                .last_render
                .as_ref()
                .map(|r| std::path::PathBuf::from(&r.output_path))
                .filter(|p| p.is_file())
        }
    });
    let mp4_verification = match (tools, resolved_video.as_deref()) {
        (Some(t), Some(vp)) => verify_rendered_mp4_music(t, project, vp, &active_a3, &speech_spans, a3_vol),
        _ => None,
    };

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
    if density != MusicDensity::DiegeticOnly && audible_coverage_ratio < target_min {
        anomalies.push(MusicAuditAnomaly::err(
            "COVERAGE_BELOW_TARGET",
            format!(
                "当前为「{}」模式（建议覆盖率 {:.0}%–{:.0}%），但实际有效可听配乐覆盖率仅 {:.1}%（最长无配乐区间 {:.1}s）",
                density.label_cn(),
                target_min * 100.0,
                target_max * 100.0,
                audible_coverage_ratio * 100.0,
                longest_uncovered_ms as f64 / 1000.0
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
        if audible_coverage_ratio < target_min {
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

    // 异常 4：音乐轨存在但最终成片听不到
    if !active_a3.is_empty() {
        if a3_muted || a3_vol <= 0.01 || audible_bgm_ms == 0 {
            anomalies.push(MusicAuditAnomaly::err(
                "BGM_INAUDIBLE_IN_MP4",
                "A3 轨道存在配乐片段，但轨道静音或有效增益过低导致听不到配乐",
            ));
        } else if let Some(ref mp4) = mp4_verification {
            let detected = mp4["bgm_detected_in_mp4"].as_bool().unwrap_or(false);
            let audible_segs = mp4["bgm_audible_segment_count"].as_u64().unwrap_or(0);
            if !detected || audible_segs == 0 {
                anomalies.push(MusicAuditAnomaly::err(
                    "BGM_INAUDIBLE_IN_MP4",
                    "时间线存在 A3 配乐，但最终导出 MP4 实测听不到有效背景音乐",
                ));
            }
        }
    }

    // 异常 5：音乐被全程过度闪避或包络被环境噪压死
    if !active_a3.is_empty()
        && ((ducked_ratio_in_bgm >= 0.85 && project.audio_mix.music_duck_db > 8.0)
            || mean_clip_env < 0.35)
    {
        anomalies.push(MusicAuditAnomaly::warn(
            "BGM_OVER_DUCKED",
            format!(
                "配乐疑似被过度压低（闪避占比 {:.0}%，平均包络增益 {:.2}），请检查是否受持续环境声影响",
                ducked_ratio_in_bgm * 100.0,
                mean_clip_env
            ),
        ));
    }

    // 异常 6：所有不同情绪使用同一首音乐
    let expected_multi_mood = distinct_script_moods.len() >= 2 || unique_moods.len() >= 2;
    if unique_tracks.len() == 1 && active_a3.len() >= 2 && expected_multi_mood && density != MusicDensity::DiegeticOnly {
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

    let utterance_spans = {
        let raw = super::automix::dialogue_focus_spans(project);
        if raw.is_empty() {
            speech_spans.clone()
        } else {
            raw
        }
    };
    let pocket_db = if project.audio_mix.bgm_vocal_pocket_eq != Some(false) {
        2.15
    } else {
        0.0
    };
    let (micro_flags, micro_metrics) = if let Some(ff) = tools {
        let src_pcm = decode_source_dialogue_pcm_16k(ff, project, total_ms);
        let bgm_pcm = synthesize_a3_pcm_16k(ff, &active_a3, a3_vol, duck_opt.as_ref(), total_ms);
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

    if micro_flags.iter().any(|f| f["code"] == "BGM_PUMPING_BURSTS") {
        anomalies.push(MusicAuditAnomaly::err(
            "BGM_PUMPING_BURSTS",
            "检测到配乐多处突冒 0.5–2.5s 后骤降消失（起伏 ≥ 9 dB），请改用温和闪避（5.2–5.8 dB）与长句间桥接（≥ 2.5s）",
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
    fn audition_receipt_gate_blocks_until_current_revision_is_auditioned() {
        let mut p = make_test_project(60_000);
        p.project_id = format!("test-receipt-{}", uuid::Uuid::new_v4().simple());
        p.audio_clips.push(AudioClip {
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
}
