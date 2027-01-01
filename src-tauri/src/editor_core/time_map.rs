//! 左闭右开，所有长度均由绝对边界相减得到。编辑坐标以毫秒表示。
use super::model::{ProjectFile, TimeJumpInsert};
use super::speed_policy::{elapsed_ms, source_ms_at};
use std::collections::BTreeMap;

pub(super) const BLACK_CLOCK_VERSION: &[u8] = b"cumulative-black-frames-v1";

#[derive(Debug, PartialEq, Eq)]
pub enum PicturePosition<'a> {
    Clip {
        clip_id: &'a str,
        project_ms: u64,
        held: bool,
    },
    Gap,
    InsertedBlack,
}

/// 工程空隙占用编辑时间，跳时黑场只占用成片时间，片尾定格引用最后一帧。
/// 返回工程中的片段实例，曲线段再通过对应的 TimeMap 反查原片。
pub fn picture_at(project: &ProjectFile, rendered_ms: u64) -> Option<PicturePosition<'_>> {
    if rendered_ms >= project.rendered_total_duration_ms() {
        return None;
    }
    let mut project_ms = rendered_ms;
    for (cut, black) in project.time_jump_shifts_ms() {
        if project_ms < cut {
            break;
        }
        if project_ms - cut < black {
            return Some(PicturePosition::InsertedBlack);
        }
        project_ms -= black;
    }
    let duration = project.total_duration_ms();
    let held = project_ms >= duration;
    if held {
        let fps = if project.fps > 1.0 { project.fps } else { 30.0 };
        let end_frame = (duration as f64 * fps / 1000.).round() as u64;
        project_ms = (end_frame.saturating_sub(1) as f64 * 1000. / fps).round() as u64;
    }
    let clips = &project.primary_video_track()?.clips;
    Some(
        match clips
            .iter()
            .find(|c| c.start_ms <= project_ms && project_ms < c.end_ms())
        {
            Some(c) => PicturePosition::Clip {
                clip_id: &c.clip_id,
                project_ms,
                held,
            },
            None => PicturePosition::Gap,
        },
    )
}

/// 同一素材可多次使用，调用方以片段实例选段，不能只按 media_id 查时间。
#[derive(Clone, Copy, Debug)]
pub struct TimeMap<'a> {
    pub start: u64,
    pub end: u64,
    pub output: u64,
    pub duration: u64,
    pub points: &'a [(u64, f64)],
}

impl TimeMap<'_> {
    /// 沿用精剪的间隙和已删除段语义。points 是已校验的源时间控制点。
    pub fn at(&self, time: u64) -> u64 {
        if time >= self.end {
            return self
                .output
                .saturating_add(self.duration)
                .saturating_add(time - self.end);
        }
        if self.duration == 0 || time <= self.start {
            return self.output;
        }
        let fraction = (time - self.start) as f64 / (self.end - self.start) as f64;
        let projected = if let Some(&(source, _)) = self.points.last() {
            let total = elapsed_ms(self.points, source as f64);
            self.duration as f64 * elapsed_ms(self.points, source as f64 * fraction) / total
        } else {
            self.duration as f64 * fraction
        };
        self.output
            .saturating_add((projected.round() as u64).min(self.duration))
    }

    /// 反查变速前区间中的位置。空隙、删除段及右端点没有本段来源。
    pub fn source_at(&self, output_ms: u64) -> Option<u64> {
        let offset = output_ms.checked_sub(self.output)?;
        if offset >= self.duration || self.end <= self.start {
            return None;
        }
        let fraction = offset as f64 / self.duration as f64;
        let pos = if let Some(&(source, _)) = self.points.last() {
            let elapsed = elapsed_ms(self.points, source as f64) * fraction;
            source_ms_at(self.points, elapsed) / source as f64
        } else {
            fraction
        };
        let width = self.end - self.start;
        Some(self.start + ((pos * width as f64).round() as u64).min(width - 1))
    }
}

/// 由有理帧率或采样率投影绝对边界。拒绝无效时基和溢出。
pub fn tick_at(ms: u64, numerator: u32, denominator: u32) -> Option<u64> {
    if numerator == 0 || denominator == 0 {
        return None;
    }
    let divisor = u128::from(denominator) * 1000;
    ((u128::from(ms) * u128::from(numerator) + divisor / 2) / divisor)
        .try_into()
        .ok()
}

/// 主画面按整数帧插黑。每次仅取累计时长的差，避免音频和字幕逐镜累积舍入误差。
pub(super) struct BlackInsert {
    pub spec: TimeJumpInsert,
    pub cut_ms: u64,
    pub start_ms: u64,
    pub end_ms: u64,
    pub frames: u64,
}

impl BlackInsert {
    pub fn duration_ms(&self) -> u64 {
        self.end_ms - self.start_ms
    }
}

pub(super) fn black_inserts(project: &ProjectFile) -> BTreeMap<usize, BlackInsert> {
    let mut result = BTreeMap::new();
    let jumps = project.resolved_time_jumps();
    if jumps.is_empty() {
        return result;
    }
    let Some(track) = project.primary_video_track() else {
        return result;
    };
    let mut ordered: Vec<_> = track.clips.iter().collect();
    ordered.sort_by_key(|clip| clip.start_ms);
    let fps = if project.fps > 1.0 { project.fps } else { 30.0 };
    let mut total_frames = 0_u64;
    let mut offset_ms = 0_u64;
    for (idx, spec) in jumps {
        let cut_ms = ordered[idx].end_ms();
        if ordered[idx + 1].start_ms.saturating_sub(cut_ms) >= spec.black_duration_ms {
            continue;
        }
        let frames = (spec.black_duration_ms as f64 * fps / 1000.)
            .round()
            .max(1.) as u64;
        let start_ms = cut_ms.saturating_add(offset_ms);
        total_frames = total_frames.saturating_add(frames);
        offset_ms = (total_frames as f64 * 1000. / fps).round() as u64;
        result.insert(
            idx,
            BlackInsert {
                spec,
                cut_ms,
                start_ms,
                end_ms: cut_ms.saturating_add(offset_ms),
                frames,
            },
        );
    }
    result
}

/// 优先沿用媒体自带的分数。浮点工程时钟只在数值完全相等时采用标准分数，
/// 旧工程的 23.976 和 29.97 保持十进制时钟。
pub(super) fn rate_pair(fps: f64) -> (u32, u32) {
    for n in [24_000, 30_000, 48_000, 60_000, 120_000] {
        if fps == f64::from(n) / 1001. {
            return (n, 1001);
        }
    }
    let scale = 1_000_000u32;
    let n = (fps * scale as f64).round() as u32;
    let (mut a, mut b) = (n, scale);
    while b > 0 {
        (a, b) = (b, a % b);
    }
    ((n / a).max(1), scale / a)
}
pub(super) fn project_rate(p: &ProjectFile) -> (u32, u32) {
    p.source_media
        .iter()
        .filter_map(|m| m.source_clock.as_ref())
        .filter_map(|c| c.fps_num.zip(c.fps_den))
        .find(|&(n, d)| d > 0 && n > 0 && f64::from(n) / f64::from(d) == p.fps)
        .unwrap_or_else(|| rate_pair(if p.fps > 1. { p.fps } else { 30. }))
}
pub(super) fn fps_arg(fps: f64) -> String {
    let (n, d) = rate_pair(fps);
    if d == 1 {
        format!("{n}.000")
    } else {
        format!("{n}/{d}")
    }
}
