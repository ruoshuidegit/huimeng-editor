//! 自动精剪的本地画面测量及曲线变速。保调原声与画面使用同一条源时间曲线。
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

use super::ffmpeg::{compute_sha256_prefix, make_command, probe_media, FfmpegTools};
use super::model::{EditorError, MediaAsset};
use super::speed_policy::{elapsed_ms, source_ms_at};

#[derive(Clone, Debug, Serialize, Default)]
pub struct Motion {
    pub onset_ms: Option<u64>,
    pub peak_ms: Option<u64>,
    pub end_ms: Option<u64>,
    pub strength: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_start_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_end_ms: Option<u64>,
    #[serde(default)]
    pub mean_strength: f64,
    /// 每 100ms 一格的归一化运动强度曲线 [0.0..=1.0]，仅用于本地剪辑决策，不发送云端。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub profile: Vec<f32>,
}

impl Motion {
    /// 返回 `[start_ms, end_ms)` 内的 `(max_motion, mean_motion)`；`profile` 为空时返回 `None`。
    pub fn range_stats(&self, start_ms: u64, end_ms: u64) -> Option<(f32, f32)> {
        if self.profile.is_empty() || end_ms <= start_ms {
            return None;
        }
        let lo = (start_ms / 100) as usize;
        let hi = end_ms.div_ceil(100) as usize;
        let lo = lo.min(self.profile.len());
        let hi = hi.min(self.profile.len());
        if lo >= hi {
            return None;
        }
        let slice = &self.profile[lo..hi];
        let mut max_v = 0.0_f32;
        let mut sum_v = 0.0_f32;
        for &v in slice {
            if v > max_v {
                max_v = v;
            }
            sum_v += v;
        }
        Some((max_v, sum_v / slice.len() as f32))
    }

    /// 扫描运动曲线首尾静态边缘，返回 `(active_head_ms, active_tail_ms)`；全静返回 `Some((duration_ms, 0))`。
    pub fn dead_edges(&self, duration_ms: u64, static_th: f32) -> Option<(u64, u64)> {
        if self.profile.is_empty() {
            return None;
        }
        let Some(first) = self.profile.iter().position(|&v| v >= static_th) else {
            return Some((duration_ms, 0));
        };
        let last = self.profile.iter().rposition(|&v| v >= static_th).unwrap_or(first);
        let active_head_ms = (first as u64 * 100).min(duration_ms);
        let active_tail_ms = (((last + 1) as u64) * 100).min(duration_ms);
        Some((active_head_ms, active_tail_ms))
    }

    /// 在 `profile` 上滑窗选出视觉能量最高且切口尽量避开动作峰值的 `target_ms` 核心窗口。
    pub fn find_best_visual_core(&self, duration_ms: u64, target_ms: u64) -> Option<(u64, u64)> {
        if self.profile.len() < 4 || duration_ms <= target_ms || target_ms < 100 {
            return None;
        }
        let n_bins = self.profile.len();
        let win_bins = ((target_ms + 99) / 100).max(1) as usize;
        if win_bins >= n_bins {
            return None;
        }
        let max_start_ms = duration_ms.saturating_sub(target_ms);
        let mut best_score = f32::NEG_INFINITY;
        let mut best_s = 0_u64;
        let mut s_ms = 0_u64;
        loop {
            let s_clamped = s_ms.min(max_start_ms);
            let e_clamped = (s_clamped + target_ms).min(duration_ms);
            let lo = ((s_clamped / 100) as usize).min(n_bins - 1);
            let hi = ((e_clamped.div_ceil(100)) as usize).min(n_bins).max(lo + 1);
            let mut energy_sum = 0.0_f32;
            let mut peak_val = 0.0_f32;
            for &v in &self.profile[lo..hi] {
                energy_sum += v;
                if v > peak_val {
                    peak_val = v;
                }
            }
            let left_edge_motion = if lo > 0 {
                self.profile[lo].max(self.profile[lo - 1])
            } else {
                0.0
            };
            let right_edge_motion = if hi < n_bins {
                self.profile[hi - 1].max(self.profile[hi])
            } else {
                0.0
            };
            let edge_penalty = left_edge_motion * 1.4 + right_edge_motion * 1.6;
            let tail_trim_bias = -0.08 * (s_clamped as f32 / duration_ms.max(1) as f32);
            let score = energy_sum + peak_val * 2.5 - edge_penalty + tail_trim_bias;
            if score > best_score {
                best_score = score;
                best_s = s_clamped;
            }
            if s_clamped >= max_start_ms {
                break;
            }
            s_ms = s_ms.saturating_add(100);
        }
        Some((best_s, (best_s + target_ms).min(duration_ms)))
    }
}

fn read_error(err: std::io::Error) -> EditorError {
    EditorError::io_error(format!("变速媒体读写失败：{err}"))
}

fn invalid(message: &str) -> EditorError {
    EditorError::new("SPEED_MEDIA_INVALID", 409, message)
}

struct Window {
    begin: f64,
    end: f64,
    video: u64,
    audio: Option<u64>,
}

fn streams(tools: &FfmpegTools, path: &Path) -> Result<Vec<Value>, EditorError> {
    let output = make_command(&tools.ffprobe_bin)
        .args(["-v", "error", "-protocol_whitelist", "file,pipe", "-show_entries",
               "stream=index,codec_type,start_time,duration,nb_frames,sample_rate:stream_disposition=attached_pic",
               "-of", "json"])
        .arg(dunce::simplified(path)).output().map_err(read_error)?;
    let doc: Value =
        serde_json::from_slice(&output.stdout).map_err(|_| invalid("读取媒体时钟失败"))?;
    doc["streams"]
        .as_array()
        .filter(|_| output.status.success())
        .cloned()
        .ok_or_else(|| invalid("无法核对素材音画轨道"))
}

fn seconds(value: &Value) -> Option<f64> {
    value
        .as_str()?
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite())
}

fn window(
    tools: &FfmpegTools,
    asset: &MediaAsset,
    start: u64,
    length: u64,
) -> Result<Window, EditorError> {
    let end = start
        .checked_add(length)
        .ok_or_else(|| invalid("取材区间无效"))?;
    if !(100..=86_400_000).contains(&length)
        || end > asset.duration_ms.saturating_add(1)
        || !(1.0..=240.0).contains(&asset.fps)
    {
        return Err(invalid("取材区间超出原片或帧率不可靠"));
    }
    let path = Path::new(&asset.path);
    let (size, digest) = compute_sha256_prefix(path)?;
    if size != asset.size_bytes || digest != asset.sha256_prefix {
        return Err(invalid("原片已更换，请重新导入后再精剪"));
    }
    let tracks = streams(tools, path)?;
    let mut pictures = tracks
        .iter()
        .filter(|s| s["codec_type"] == "video" && s["disposition"]["attached_pic"] != 1);
    let mut sounds = tracks.iter().filter(|s| s["codec_type"] == "audio");
    let video = pictures.next().ok_or_else(|| invalid("素材中缺少画面"))?;
    let audio = sounds.next();
    if pictures.next().is_some() || sounds.next().is_some() || asset.has_audio != audio.is_some() {
        return Err(invalid("请先确定唯一的画面与原声音轨"));
    }
    let origin = seconds(&video["start_time"]).ok_or_else(|| invalid("无法确认原片起点"))?;
    let begin = origin + start as f64 / 1000.0;
    let finish = origin + end as f64 / 1000.0;
    let index = video["index"]
        .as_u64()
        .ok_or_else(|| invalid("缺少视频流编号"))?;
    // Matroska 常只给容器时长，且该时长可能包含非零起点或音轨尾巴。
    // 用实测视频包核对末端，禁止插值前瞻帧掩盖短源。
    let covered = if let Some(duration) = seconds(&video["duration"]) {
        finish <= origin + duration + 0.001
    } else {
        let interval = format!("{:.6}%{:.6}", (finish - 1.0).max(0.0), finish + 1.0);
        let output = make_command(&tools.ffprobe_bin)
            .args([
                "-v",
                "error",
                "-protocol_whitelist",
                "file,pipe",
                "-select_streams",
                &index.to_string(),
                "-read_intervals",
                &interval,
                "-show_entries",
                "packet=pts_time,duration_time",
                "-of",
                "json",
            ])
            .arg(dunce::simplified(path))
            .output()
            .map_err(read_error)?;
        let packets: Value =
            serde_json::from_slice(&output.stdout).map_err(|_| invalid("未能核对原片尾帧"))?;
        output.status.success()
            && packets["packets"].as_array().is_some_and(|items| {
                items.iter().any(|p| {
                    let duration = seconds(&p["duration_time"]).unwrap_or(1.0 / asset.fps);
                    seconds(&p["pts_time"]).is_some_and(|pts| pts + duration + 0.001 >= finish)
                })
            })
    };
    if !covered {
        return Err(invalid("原片未完整覆盖变速区间"));
    }
    Ok(Window {
        begin,
        end: finish,
        video: index,
        audio: audio.and_then(|s| s["index"].as_u64()),
    })
}

/// 工程用最近的整数毫秒记录画面切点，映回半开区间 [a,b) 时需按相同量化规则
/// 选择 PTS。音频保持真实采样时钟，不能跟随画面向前挪动半毫秒。
pub(super) fn picture_trim(begin: f64, end: f64) -> String {
    format!("trim=start={:.8}:end={:.8}", begin - 0.0005, end - 0.0005)
}

impl Window {
    fn decoder(&self, tools: &FfmpegTools, path: &Path) -> Command {
        let mut cmd = make_command(&tools.ffmpeg_bin);
        cmd.args([
            "-nostdin",
            "-v",
            "error",
            "-xerror",
            "-filter_threads",
            "1",
            "-protocol_whitelist",
            "file,pipe",
            "-copyts",
        ]);
        // 在绝对时钟上定位到之前的关键帧，再按原片 PTS 裁切，避免非零起点被扣两次。
        if self.begin > 0.5 {
            cmd.args([
                "-noaccurate_seek",
                "-seek_timestamp",
                "1",
                "-ss",
                &format!("{:.8}", self.begin - 0.5),
            ]);
        }
        cmd.args(["-threads", "2", "-i"])
            .arg(dunce::simplified(path));
        cmd
    }

    fn trim(&self) -> String {
        picture_trim(self.begin, self.end)
    }
}

// 仅保留当前分析块。提前失败时收回解码子进程，不把原片读入整块内存。
fn decode<T>(
    cmd: &mut Command,
    consume: impl FnOnce(&mut dyn Read) -> Result<T, EditorError>,
) -> Result<T, EditorError> {
    let mut child = cmd
        .arg("pipe:1")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(read_error)?;
    let result = consume(&mut BufReader::new(
        child.stdout.take().expect("piped stdout"),
    ));
    if result.is_err() {
        let _ = child.kill();
    }
    let status = child.wait().map_err(read_error)?;
    let value = result?;
    if !status.success() {
        return Err(invalid("原片不能完整解码，请核对所选区间"));
    }
    Ok(value)
}

const PIXELS: usize = 96 * 64;

fn change(previous: &[u8], frame: &[u8]) -> f64 {
    let diff = previous
        .iter()
        .zip(frame)
        .map(|(&l, &r)| r as i32 - l as i32);
    let bias = (diff.clone().sum::<i32>() as f64 / PIXELS as f64).round() as i32;
    let mut tiles = [0_i32; 96];
    for (i, d) in diff.enumerate() {
        tiles[i / (96 * 8) * 12 + (i % 96) / 8] += ((d - bias).abs() - 5).max(0);
    }
    let mean = tiles.iter().sum::<i32>() as f64 / PIXELS as f64;
    (mean * *tiles.iter().max().unwrap() as f64 / 64.0).sqrt()
}

fn anchors(scores: &[f64], rate: u64, duration_ms: u64) -> Motion {
    if scores.len() < 4 {
        return Motion::default();
    }
    // 抑制孤立跳切及全局曝光变化，保留局部有连续支持的运动峰。
    let n = scores.len();
    let mut clipped = vec![0.0; n + 2];
    for (i, &v) in scores.iter().enumerate() {
        let left = if i > 0 { scores[i - 1] } else { 0.0 };
        let right = scores.get(i + 1).copied().unwrap_or(0.0);
        clipped[i + 1] = v.min(left.max(right) * 1.8);
    }
    let levels: Vec<_> = clipped
        .windows(3)
        .map(|s| (s[0] + 2.0 * s[1] + s[2]) / 4.0)
        .collect();
    let peak = (1..n).fold(0, |p, i| if levels[i] > levels[p] { i } else { p });
    let mut sorted = levels.clone();
    sorted.sort_by(f64::total_cmp);
    let floor = sorted[(n - 1) * 3 / 10];
    let value = levels[peak];
    let n_bins = ((duration_ms + 99) / 100).max(1) as usize;
    let mut profile = vec![0.0_f32; n_bins];
    for (i, &lv) in levels.iter().enumerate() {
        let t_ms = (i as u64 * 1000 + rate / 2) / rate;
        let bin = ((t_ms / 100) as usize).min(n_bins - 1);
        let norm = (lv / 48.0).clamp(0.0, 1.0) as f32;
        if norm > profile[bin] {
            profile[bin] = norm;
        }
    }
    let mean_strength = ((levels.iter().sum::<f64>() / n as f64) / 48.0).clamp(0.0, 1.0);
    let active_th = 2.0_f64.max(floor * 1.25 + 0.8);
    let first_act = levels.iter().position(|&v| v >= active_th);
    let last_act = levels.iter().rposition(|&v| v >= active_th);
    let mut active_start_ms = first_act.map(|i| (i as u64 * 1000 + rate / 2) / rate);
    let mut active_end_ms =
        last_act.map(|i| (((i + 1) as u64 * 1000 + rate / 2) / rate).min(duration_ms));
    let mut result = Motion {
        strength: (value / 48.0).min(1.0),
        mean_strength,
        active_start_ms,
        active_end_ms,
        profile,
        ..Motion::default()
    };
    if value < 2.5_f64.max(floor * 1.35 + 1.0) {
        return result;
    }
    let threshold = floor + (value - floor) * 0.25;
    let (mut left, mut right) = (peak, peak);
    while left > 0 && levels[left - 1] >= threshold {
        left -= 1;
    }
    while right + 1 < n && levels[right + 1] >= threshold {
        right += 1;
    }
    let onset = (left as u64 * 1000 + rate / 2) / rate;
    let peak_at = (peak as u64 * 1000 + 500 + rate / 2) / rate;
    let end = (((right + 1) as u64 * 1000 + rate / 2) / rate).min(duration_ms);
    active_start_ms = Some(active_start_ms.map_or(onset, |a| a.min(onset)));
    active_end_ms = Some(active_end_ms.map_or(end, |a| a.max(end)));
    result.onset_ms = Some(onset);
    result.peak_ms = Some(peak_at);
    result.end_ms = Some(end);
    result.active_start_ms = active_start_ms;
    result.active_end_ms = active_end_ms;
    result
}

pub fn motion(
    tools: &FfmpegTools,
    asset: &MediaAsset,
    start_ms: u64,
    duration_ms: u64,
) -> Result<Motion, EditorError> {
    let segment = window(tools, asset, start_ms, duration_ms)?;
    let rate = (asset.fps.round() as u64).min((1_440_000 / duration_ms).clamp(4, 24));
    let count = (duration_ms * rate + 500) / 1000;
    let mut cmd = segment.decoder(tools, Path::new(&asset.path));
    let vf = format!(
        "{},setpts=PTS-STARTPTS,fps={rate},scale=96:64:flags=fast_bilinear,format=gray",
        segment.trim()
    );
    cmd.args([
        "-map",
        &format!("0:{}", segment.video),
        "-an",
        "-vf",
        &vf,
        "-threads",
        "1",
        "-f",
        "rawvideo",
    ]);
    decode(&mut cmd, |reader| {
        let mut frame = [0; PIXELS];
        let mut previous = [0; PIXELS];
        let mut scores = Vec::new();
        let mut frames = 0u64;
        while reader.read(&mut frame[..1]).map_err(read_error)? > 0 {
            reader.read_exact(&mut frame[1..]).map_err(read_error)?;
            if frames > 0 {
                scores.push(change(&previous, &frame));
            }
            std::mem::swap(&mut previous, &mut frame);
            frames += 1;
        }
        if frames.abs_diff(count) > 1 || frames == 0 {
            return Err(invalid("运动检测未能完整覆盖原片"));
        }
        Ok(anchors(&scores, rate, duration_ms))
    })
}

fn video_filter(
    points: &[(u64, f64)],
    factor: f64,
    fps: f64,
    interpolate: bool,
    frames: u64,
    input_fps: f64,
) -> String {
    let terms: Vec<_> = points.windows(2).map(|pair| {
        let (a, left) = pair[0];
        let (b, right) = pair[1];
        let width = b - a;
        let base = left.recip();
        let delta = right.recip() - base;
        format!("(st(0,clip((PTS*TB*1000-{a})/{width},0,1));{width}*({base:.15}*ld(0)+({delta:.15})*ld(0)^3*(1-ld(0)/2)))")
    }).collect();
    let end = points.last().unwrap().0;
    let pts = format!(
        "(({})*{factor:.15}+max(0,PTS*TB*1000-{end}))/(1000*TB)",
        terms.join("+")
    );
    let frame_rate=super::time_map::fps_arg(fps);
    let sampling = if interpolate {
        format!("minterpolate=fps={frame_rate}:mi_mode=mci:me_mode=bidir:mb_size=16:search_param=8:scd=fdiff")
    } else {
        format!("fps={frame_rate}:round=near")
    };
    // 克隆末帧只用于运动补偿前瞻。真实输出以曲线所需帧数截断。
    // FFmpeg 7.1 按原始时基计算补帧间隔，需在切换到微秒时基前提供前瞻帧。
    let lookahead = 12_u64.max((3.0 * input_fps / fps).ceil() as u64 + 4);
    format!("tpad=stop_mode=clone:stop={lookahead},settb=AVTB,setpts=PTS-STARTPTS,pad=ceil(iw/2)*2:ceil(ih/2)*2,format=yuv420p,setpts='{pts}',{sampling},trim=end_frame={frames},setpts=N")
}

type Stereo = [f32; 2];
const WINDOW: usize = 1920; // 48 kHz、40 ms
const RADIUS: usize = 480;

// 选能量更大的声道做相位搜索，双声道共用位置。先稀疏匹配再在峰值附近逐样本细化。
fn best_overlap(samples: &[Stereo], tail: &[Stereo], anchor: usize) -> usize {
    let mut energy = [0.0; 2];
    for s in tail {
        energy[0] += s[0] * s[0];
        energy[1] += s[1] * s[1];
    }
    let c = usize::from(energy[1] > energy[0]);
    if energy[c] < 1e-10 {
        return anchor;
    }
    let score = |i: usize, stride: usize| {
        let (mut dot, mut power) = (0.0_f32, 0.0_f32);
        for (a, b) in samples[i..].iter().zip(tail).step_by(stride) {
            dot += a[c] * b[c];
            power += a[c] * a[c];
        }
        dot / (power * energy[c] / stride as f32).max(1e-20).sqrt()
            - 0.001 * i.abs_diff(anchor) as f32 / RADIUS as f32
    };
    let last = samples.len() - WINDOW;
    let mut winner = anchor;
    let mut highest = score(anchor, 4);
    for i in (0..=last).step_by(4) {
        let s = score(i, 4);
        if s > highest {
            winner = i;
            highest = s;
        }
    }
    let coarse = winner;
    highest = score(coarse, 1);
    for i in coarse.saturating_sub(3)..=(coarse + 3).min(last) {
        let s = score(i, 1);
        if s > highest {
            winner = i;
            highest = s;
        }
    }
    winner
}

fn write_samples(out: &mut impl Write, samples: &[Stereo]) -> Result<(), EditorError> {
    for sample in samples {
        out.write_all(&sample[0].to_le_bytes())
            .map_err(read_error)?;
        out.write_all(&sample[1].to_le_bytes())
            .map_err(read_error)?;
    }
    Ok(())
}

fn preserve_pitch(
    reader: &mut dyn Read,
    output: &mut impl Write,
    points: &[(u64, f64)],
    duration_ms: u64,
    factor: f64,
) -> Result<(), EditorError> {
    let length = points.last().unwrap().0 as usize * 48;
    let target = duration_ms as usize * 48;
    let hops = (target - WINDOW).div_ceil(WINDOW / 2);
    let mut previous = vec![[0.0; 2]; WINDOW];
    let mut input = Vec::with_capacity(WINDOW + 2 * RADIUS);
    let (mut base, mut pos, mut written) = (0, 0, 0);
    for step in 0..=hops {
        let dest = ((target - WINDOW) * step + hops / 2) / hops;
        let center = (dest + WINDOW / 2) as f64 / (48.0 * factor);
        let anchor = if step == 0 {
            0
        } else if step == hops {
            length - WINDOW
        } else {
            (source_ms_at(points, center) * 48.0 - (WINDOW / 2) as f64)
                .round()
                .clamp(0.0, (length - WINDOW) as f64) as usize
        };
        let low = anchor.saturating_sub(RADIUS).max(pos.min(anchor));
        let high = if step == 0 {
            0
        } else {
            (anchor + RADIUS).min(length - WINDOW)
        };
        // 滑窗只保留下一次搜索所需内容，整段文件不会同时驻留内存。
        let mut raw = [0u8; 8];
        let read_to = base + input.len();
        input.drain(..low.min(read_to) - base);
        for i in read_to..high + WINDOW {
            reader
                .read_exact(&mut raw)
                .map_err(|_| invalid("原声音轨未完整覆盖变速区间"))?;
            if i < low {
                continue;
            }
            let pair = [
                f32::from_le_bytes(raw[..4].try_into().unwrap()),
                f32::from_le_bytes(raw[4..].try_into().unwrap()),
            ];
            if !pair[0].is_finite() || !pair[1].is_finite() {
                return Err(invalid("原声音轨包含异常采样"));
            }
            input.push(pair);
        }
        base = low;
        let step_size = dest - written;
        let at = if step == 0 || step == hops {
            anchor - low
        } else {
            best_overlap(&input, &previous[step_size..], anchor - low)
        };
        let current = &input[at..at + WINDOW];
        write_samples(output, &previous[..step_size])?;
        let overlap = if step == 0 { 0 } else { WINDOW - step_size };
        for i in 0..overlap {
            let alpha = i as f32 / (overlap - 1) as f32;
            for c in 0..2 {
                previous[i][c] = previous[i + step_size][c] * (1.0 - alpha) + current[i][c] * alpha;
            }
        }
        previous[overlap..].copy_from_slice(&current[overlap..]);
        pos = base + at;
        written = dest;
    }
    write_samples(output, &previous)?;
    output.flush().map_err(read_error)
}

struct Staging {
    dir: PathBuf,
    complete: bool,
}

impl Drop for Staging {
    fn drop(&mut self) {
        // 仅释放本次独占目录中的中间产物，绝不递归清理工程或来源目录。
        let _ = fs::remove_file(self.dir.join("original.f32"));
        if !self.complete {
            let _ = fs::remove_file(self.dir.join("curve.mp4"));
            let _ = fs::remove_dir(&self.dir);
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn render_curve(
    tools: &FfmpegTools,
    asset: &MediaAsset,
    source_in_ms: u64,
    points: &[(u64, f64)],
    duration_ms: u64,
    fps: f64,
    interpolate: bool,
    work_dir: &Path,
) -> Result<MediaAsset, EditorError> {
    if !(2..=64).contains(&points.len())
        || points[0].0 != 0
        || !(1.0..=240.0).contains(&fps)
        || !(100..=86_400_000).contains(&duration_ms)
        || points.windows(2).any(|p| p[0].0 >= p[1].0)
        || points.iter().any(|&(_, v)| !(0.25..=4.0).contains(&v))
    {
        return Err(EditorError::invalid_input(
            "请核对变速控制点、帧率和目标时长",
        ));
    }
    let length = points.last().unwrap().0;
    let segment = window(tools, asset, source_in_ms, length)?;
    let source = Path::new(&asset.path);
    let factor = duration_ms as f64 / elapsed_ms(points, length as f64);
    let (n,d)=super::time_map::rate_pair(fps);
    let frames=(duration_ms*u64::from(n)).div_ceil(1000*u64::from(d));
    let interpolate = interpolate
        && points
            .iter()
            .any(|&(_, rate)| rate < 1.0 && rate * asset.fps < fps - 0.01);
    if interpolate && asset.width.min(asset.height) < 32 {
        return Err(invalid("画面尺寸不足以补帧，请关闭补帧后重试"));
    }
    let media_id = format!("speed_{}", Uuid::new_v4().simple());
    fs::create_dir_all(work_dir).map_err(read_error)?;
    let dir = work_dir.join(&media_id);
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&dir).map_err(read_error)?;
    let mut staging = Staging {
        dir,
        complete: false,
    };
    let path = staging.dir.join("curve.mp4");
    let mut cmd = segment.decoder(tools, source);
    if let Some(index) = segment.audio {
        let pcm = staging.dir.join("original.f32");
        let mut decoder = segment.decoder(tools, source);
        let af = format!(
            "aresample=48000,atrim=start={:.8}:end={:.8},asetpts=PTS-STARTPTS",
            segment.begin, segment.end
        );
        decoder.args([
            "-map",
            &format!("0:{index}"),
            "-vn",
            "-af",
            &af,
            "-ac",
            "2",
            "-ar",
            "48000",
            "-f",
            "f32le",
        ]);
        decode(&mut decoder, |reader| {
            let mut writer = BufWriter::new(File::create(&pcm).map_err(read_error)?);
            preserve_pitch(reader, &mut writer, points, duration_ms, factor)
        })?;
        cmd.args(["-f", "f32le", "-ar", "48000", "-ac", "2", "-i"])
            .arg(dunce::simplified(&pcm));
    }
    cmd.args(["-map", &format!("0:{}", segment.video)]);
    if segment.audio.is_some() {
        cmd.args(["-map", "1:a:0", "-c:a", "aac", "-b:a", "192k"]);
    }
    let filter = format!(
        "{},{}",
        segment.trim(),
        video_filter(points, factor, fps, interpolate, frames, asset.fps)
    );
    let timescale = if fps.fract() == 0.0 {
        1000 * fps as u64
    } else {
        u64::from(n)
    };
    let result = cmd
        .args([
            "-vf",
            &filter,
            "-c:v",
            "libx264",
            "-crf",
            "16",
            "-preset",
            "veryfast",
            "-threads",
            "2",
            "-pix_fmt",
            "yuv420p",
            "-r",
            &super::time_map::fps_arg(fps),
            "-fps_mode",
            "cfr",
            "-video_track_timescale",
            &timescale.to_string(),
            "-map_metadata",
            "-1",
            "-movflags",
            "+faststart",
            "-n",
        ])
        .arg(dunce::simplified(&path))
        .output()
        .map_err(read_error)?;
    if !result.status.success() {
        return Err(invalid(if interpolate {
            "运动补帧未完成，请核对 FFmpeg 补帧能力或关闭补帧"
        } else {
            "变速渲染失败，请核对原片与编码器"
        }));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).map_err(read_error)?;
    }
    let mut output = probe_media(tools, &path)?;
    let tracks = streams(tools, &path)?;
    let picture_ok = tracks.iter().any(|s| {
        s["codec_type"] == "video"
            && seconds(&s["start_time"]) == Some(0.0)
            && s["nb_frames"].as_str().and_then(|v| v.parse().ok()) == Some(frames)
    });
    let sound_ok = tracks.iter().any(|s| {
        s["codec_type"] == "audio"
            && seconds(&s["start_time"]) == Some(0.0)
            && s["sample_rate"] == "48000"
            && seconds(&s["duration"])
                .is_some_and(|d| (d * 1000.0 - duration_ms as f64).abs() <= 1.0)
    });
    if !picture_ok
        || asset.has_audio != output.has_audio
        || asset.has_audio != sound_ok
        || (output.fps - fps).abs() > 0.001
        || output.duration_ms.abs_diff(duration_ms) > (1000.0 / fps).ceil() as u64 + 1
    {
        return Err(invalid("变速音画未按计划完整覆盖，请复核原片"));
    }
    if compute_sha256_prefix(source)? != (asset.size_bytes, asset.sha256_prefix.clone()) {
        return Err(invalid("变速期间原片已发生变化，请重新导入"));
    }
    if segment.audio.is_some() {
        fs::remove_file(staging.dir.join("original.f32")).map_err(read_error)?;
    }
    output.media_id = media_id;
    staging.complete = true;
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor_core::ffmpeg::resolve_ffmpeg_tools;

    // 亮度表示帧号，方块位置只在偶数列。慢放后出现的奇数列可区分运动补帧与重复帧。
    fn ruler(tools: &FfmpegTools, root: &Path, vfr: bool, action: bool) -> MediaAsset {
        let path = root.join("原始 时钟.mkv");
        let mut cmd = make_command(&tools.ffmpeg_bin);
        cmd.args([
            "-nostdin", "-v", "error", "-f", "rawvideo", "-pix_fmt", "gray", "-s", "256x64", "-r",
            "24", "-i", "pipe:0", "-an", "-c:v", "ffv1",
        ]);
        if vfr {
            cmd.args([
                "-vf",
                "setpts='if(lt(N,48),N/24/TB,(2+(N-48)/12)/TB)'",
                "-fps_mode",
                "vfr",
            ]);
        }
        let mut process = cmd
            .args(["-output_ts_offset", "1.5"])
            .arg(&path)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = process.stdin.take().unwrap();
        for i in 0..96 {
            let mut frame = vec![if action { 15 } else { 20 + i * 2 }; 256 * 64];
            let phase = ((i as f64 - 36.0) / 24.0).clamp(0.0, 1.0);
            let x = if action {
                10 + (190.0 * phase.powi(2) * (3.0 - 2.0 * phase)).round() as usize
            } else {
                10 + i as usize * 2
            };
            for row in 16..48 {
                frame[row * 256 + x..row * 256 + x + 32].fill(255);
            }
            input.write_all(&frame).unwrap();
        }
        drop(input);
        assert!(process.wait().unwrap().success());
        probe_media(tools, &path).unwrap()
    }

    fn pixels(tools: &FfmpegTools, file: &MediaAsset) -> Vec<u8> {
        let output = make_command(&tools.ffmpeg_bin)
            .args(["-nostdin", "-v", "error", "-i"])
            .arg(&file.path)
            .args(["-an", "-pix_fmt", "gray", "-f", "rawvideo", "pipe:1"])
            .output()
            .unwrap();
        assert!(output.status.success());
        output.stdout
    }

    #[test]
    fn millisecond_cut_keeps_first_frame_and_excludes_the_next_shot() {
        // 24 fps 第 10、13 帧实际为 416.667 和 541.667 ms。精确裁入 10、11、12。
        let tools = resolve_ffmpeg_tools().unwrap();
        let out = make_command(&tools.ffmpeg_bin)
            .args([
                "-nostdin",
                "-v",
                "info",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=96x64:r=24:d=1",
                "-vf",
                &format!(
                    "settb=1/12288,{},showinfo=checksum=0",
                    picture_trim(0.417, 0.542)
                ),
                "-an",
                "-fps_mode",
                "passthrough",
                "-f",
                "null",
                "-",
            ])
            .output()
            .unwrap();
        assert!(out.status.success());
        let re = regex::Regex::new(r"pts:\s*(\d+)\s+pts_time:").unwrap();
        let pts: Vec<_> = re
            .captures_iter(&String::from_utf8_lossy(&out.stderr))
            .map(|c| c[1].parse::<i64>().unwrap())
            .collect();
        assert_eq!(pts, vec![5120, 5632, 6144]);
    }

    #[test]
    fn missing_audio_cannot_be_accepted_as_silence() {
        let mut output = Vec::new();
        let err = preserve_pitch(
            &mut std::io::empty(),
            &mut output,
            &[(0, 1.5), (1000, 0.75)],
            1000,
            1.0,
        )
        .unwrap_err();
        assert_eq!(err.code, "SPEED_MEDIA_INVALID");
        assert!(output.is_empty());
    }

    #[test]
    fn real_motion_uses_source_window_not_container_origin() {
        let tools = resolve_ffmpeg_tools().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let source = ruler(&tools, dir.path(), false, true);
        let m = motion(&tools, &source, 1000, 2000).unwrap();
        assert!((400..=720).contains(&m.onset_ms.unwrap()), "{m:?}");
        assert!((780..=1220).contains(&m.peak_ms.unwrap()), "{m:?}");
        assert!((1280..=1630).contains(&m.end_ms.unwrap()), "{m:?}");
        assert!(m.strength > 0.35);
        assert!(motion(&tools, &source, 0, 1000).unwrap().peak_ms.is_none());
        let idle = motion(&tools, &source, 0, 1000).unwrap();
        assert_eq!(idle.mean_strength, 0.0);
        assert!(idle.active_start_ms.is_none() && idle.active_end_ms.is_none());
        assert!(m.mean_strength > 0.0);
        assert!(!m.profile.is_empty());
        assert!(m.active_start_ms.unwrap() <= m.onset_ms.unwrap());
        assert!(m.active_end_ms.unwrap() >= m.end_ms.unwrap());
        assert!(anchors(&[0.0, 0.0, 90.0, 0.0, 0.0], 24, 250)
            .peak_ms
            .is_none());
    }

    #[test]
    fn motion_profile_range_stats_dead_edges_and_visual_core() {
        // 5000ms (50 bins of 100ms): 0..3200ms static, 3200..4400ms strong action, 4400..5000ms static
        let mut profile = vec![0.01_f32; 50];
        for b in 32..44 {
            profile[b] = 0.45;
        }
        let m = Motion {
            strength: 0.45,
            mean_strength: 0.12,
            profile,
            ..Motion::default()
        };
        let (max_q, mean_q) = m.range_stats(500, 2000).unwrap();
        let (max_a, mean_a) = m.range_stats(3200, 4400).unwrap();
        assert!(max_q < 0.02 && mean_q < 0.02);
        assert!(max_a > 0.4 && mean_a > 0.4);
        assert_eq!(m.dead_edges(5000, 0.05), Some((3200, 4400)));
        // Visual core of 1500ms must lock onto the late action [3000..4500] instead of blind 28% cut [1400..2900]
        let (cs, ce) = m.find_best_visual_core(5000, 1500).unwrap();
        assert!(cs <= 3200 && ce >= 4400, "core [{cs}, {ce}] should cover late action 3200..4400");

        let flat = Motion {
            profile: vec![0.0_f32; 20],
            ..Motion::default()
        };
        assert_eq!(flat.dead_edges(2000, 0.05), Some((2000, 0)));
    }

    #[test]
    fn curve_preserves_source_covers_tail_and_interpolates() {
        let tools = resolve_ffmpeg_tools().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let source = ruler(&tools, dir.path(), false, false);
        let original = fs::read(&source.path).unwrap();
        assert!(render_curve(
            &tools,
            &source,
            2250,
            &[(0, 1.1), (2000, 0.9)],
            2020,
            24.0,
            false,
            dir.path()
        )
        .is_err());
        let points = [(0, 1.8), (600, 0.5), (1150, 0.6), (2000, 1.7)];
        let length = elapsed_ms(&points, 2000.0);
        let mut ids = std::collections::HashSet::new();
        for (fps, interpolate) in [(24.0, false), (24.0, true), (30.0, true), (60.0, true)] {
            let asset = render_curve(
                &tools,
                &source,
                1000,
                &points,
                length.round() as u64,
                fps,
                interpolate,
                dir.path(),
            )
            .unwrap();
            assert!(asset.media_id.starts_with("speed_") && ids.insert(asset.media_id.clone()));
            assert!(!asset.has_audio);
            let data = pixels(&tools, &asset);
            let frames = data.chunks_exact(256 * 64);
            assert_eq!(
                frames.len(),
                (length.round() * fps / 1000.0).ceil() as usize
            );
            let mut intermediate = 0;
            for (i, frame) in frames.enumerate() {
                let time = i as f64 * 1000.0 / fps * length / length.round();
                let expected = 24.0 + source_ms_at(&points, time) * 24.0 / 1000.0;
                let measured = (frame[0] as f64 - 20.0) / 2.0;
                assert!(
                    (measured - expected).abs() < 2.2,
                    "frame {i} expected {expected} got {measured}"
                );
                let x = frame[32 * 256..33 * 256]
                    .iter()
                    .position(|v| *v > 218)
                    .unwrap();
                intermediate += x % 2;
            }
            if interpolate {
                assert!(intermediate >= 5);
            } else {
                assert_eq!(intermediate, 0);
            }
        }
        assert_eq!(fs::read(&source.path).unwrap(), original);
    }

    #[test]
    fn variable_rate_projection_and_invalid_input() {
        let tools = resolve_ffmpeg_tools().unwrap();
        let root = tempfile::tempdir().unwrap();
        let source = ruler(&tools, root.path(), true, false);
        let out = root.path().join("work");
        let points = [(0, 1.1), (1600, 0.75), (3000, 1.8)];
        let duration = elapsed_ms(&points, 3000.0);
        assert!(render_curve(
            &tools,
            &source,
            0,
            &[(0, 1.0), (500, f64::NAN)],
            500,
            24.0,
            false,
            &out
        )
        .is_err());
        assert!(!out.exists());
        let asset = render_curve(
            &tools,
            &source,
            1000,
            &points,
            duration.round() as u64,
            24.0,
            false,
            &out,
        )
        .unwrap();
        let data = pixels(&tools, &asset);
        for (i, frame) in data.chunks_exact(256 * 64).enumerate() {
            let time = i as f64 * 1000.0 / 24.0 * duration / duration.round();
            let seconds = 1.0 + source_ms_at(&points, time) / 1000.0;
            let expected = if seconds < 2.0 {
                seconds * 24.0
            } else {
                48.0 + (seconds - 2.0) * 12.0
            };
            assert!(((frame[0] as f64 - 20.0) / 2.0 - expected).abs() < 2.2);
        }
    }
}
