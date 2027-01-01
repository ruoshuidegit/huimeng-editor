//! 定格和倒放使用有限、无声的派生片。预览、再拆分、交接和成片共享同一媒体时钟。
use super::{delivery, editorial, ffmpeg, media_index, model::*, render, workspace as ws};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, LazyLock, Mutex,
    },
};
type Result<T> = std::result::Result<T, EditorError>;
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Origin {
    pub parent: String,
    pub sha256: String,
    pub derived_sha256: String,
    pub source_in_ms: u64,
    pub source_end_ms: u64,
    pub frame_ms: u64,
    pub still: Option<PathBuf>,
    pub still_sha256: Option<String>,
    pub chunks: u64,
    /// 仅记录偏离恒定帧格的采样点，键是正向采样序号，值是原片毫秒。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub frame_positions: Vec<(u64, u64)>,
}
impl Origin {
    pub(super) fn position(&self, t: u64, m: &MediaAsset) -> u64 {
        if self.still.is_some() {
            self.source_in_ms
        } else {
            // 反查对应帧的起点。先量化帧号，避免 1001 分母帧率逐帧累加误差。
            let frame = ((t as f64 + 0.5) * m.fps / 1000.).floor();
            let frames = (self.source_end_ms.saturating_sub(self.source_in_ms) as f64 * m.fps
                / 1000.)
                .round();
            let index = (frames - frame - 1.).max(0.) as u64;
            match self.frame_positions.binary_search_by_key(&index, |v| v.0) {
                Ok(i) => self.frame_positions[i].1,
                Err(_) => self
                    .source_in_ms
                    .saturating_add((index as f64 * 1000. / m.fps).round() as u64),
            }
        }
    }
}
pub fn frozen(p: &ProjectFile, c: &TrackClip) -> bool {
    let mut id = &c.media_id;
    for _ in 0..=p.workspace.guidance.derived.len() {
        if let Some(o) = p.workspace.edits.picture.get(id) {
            return o.still.is_some() && p.workspace.identities.get(id) == Some(&o.derived_sha256);
        }
        let Some(derived) = p.workspace.guidance.derived.get(id) else {
            break;
        };
        id = &derived.parent;
    }
    false
}
pub(super) fn original<'a>(
    p: &'a ProjectFile,
    mut id: &'a str,
    mut t: u64,
) -> Result<(&'a str, u64)> {
    for _ in 0..=p.workspace.edits.picture.len() + p.workspace.guidance.derived.len() {
        if let Some(d) = p.workspace.guidance.derived.get(id) {
            let map = super::time_map::TimeMap {
                start: d.source_start,
                end: d
                    .source_start
                    .checked_add(d.source_length)
                    .ok_or_else(ws::conflict)?,
                output: 0,
                duration: d.duration,
                points: &d.points,
            };
            t = map.source_at(t).ok_or_else(ws::conflict)?;
            id = &d.parent;
            continue;
        }
        let Some(o) = p.workspace.edits.picture.get(id) else {
            return Ok((id, t));
        };
        let m = p.find_media(&o.parent).ok_or_else(ws::conflict)?;
        if media_index::content_identity(p, m)? != o.sha256 {
            return Err(ws::conflict());
        }
        let derived = p.find_media(id).ok_or_else(ws::conflict)?;
        if media_index::content_identity(p, derived)? != o.derived_sha256 {
            return Err(ws::conflict());
        }
        t = o.position(t, m);
        id = &o.parent;
    }
    Err(ws::conflict())
}
static RUNS: LazyLock<Mutex<BTreeMap<String, Arc<AtomicBool>>>> = LazyLock::new(Default::default);
static ENCODER: Mutex<()> = Mutex::new(());
struct Run(String, Arc<AtomicBool>, Option<PathBuf>);
impl Drop for Run {
    fn drop(&mut self) {
        RUNS.lock().unwrap().remove(&self.0);
    }
}
impl Run {
    fn start(key: &str) -> Result<Self> {
        let mut runs = RUNS.lock().unwrap();
        if runs.contains_key(key) {
            return Err(ws::conflict());
        }
        let flag = Arc::new(AtomicBool::new(false));
        runs.insert(key.into(), flag.clone());
        Ok(Self(key.into(), flag, None))
    }
    fn check(&self) -> Result<()> {
        if self.1.load(Ordering::Relaxed) || self.2.as_ref().is_some_and(|v| v.is_file()) {
            return Err(EditorError::new(
                "CANCELLED",
                409,
                "操作已取消，已完成的分块可复用",
            ));
        }
        Ok(())
    }
    fn execute(&self, cmd: &mut Command) -> Result<()> {
        self.check()?;
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(ws::io_error)?;
        loop {
            if let Err(e) = self.check() {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e);
            }
            if let Some(status) = child.try_wait().map_err(ws::io_error)? {
                return if status.success() {
                    Ok(())
                } else {
                    Err(EditorError::io_error(
                        "派生媒体生成失败，请检查源片解码与可用空间",
                    ))
                };
            }
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
    }
}
pub(super) fn chunk_size(w: u32, h: u32) -> Result<u64> {
    let bytes = u64::from(w).saturating_mul(h.into()).saturating_mul(8);
    if bytes == 0 || bytes > 256 * 1024 * 1024 {
        return Err(EditorError::invalid_input("解码尺寸超出倒放预算"));
    }
    Ok((256 * 1024 * 1024 / bytes).min(600))
}
fn encoder(t: &ffmpeg::FfmpegTools) -> Command {
    let mut c = ffmpeg::make_command(&t.ffmpeg_bin);
    c.args([
        "-nostdin",
        "-loglevel",
        "error",
        "-threads",
        "2",
        "-filter_threads",
        "1",
    ]);
    c
}
fn movie<'a>(cmd: &'a mut Command, out: &Path) -> &'a mut Command {
    cmd.args([
        "-an",
        "-c:v",
        "libx264",
        "-preset",
        "ultrafast",
        "-profile:v",
        "high",
        "-qp",
        "1",
        "-threads",
        "2",
        "-pix_fmt",
        "yuv420p",
    ])
    .arg(out);
    cmd
}
/// 使用显示时间定位裁剪边界，避免 30 fps 第 2 帧被毫秒入点 67 向后推一帧。
pub(super) fn video_pts(tools: &ffmpeg::FfmpegTools, path: &Path) -> Result<Vec<i64>> {
    let mut probe = ffmpeg::make_command(&tools.ffprobe_bin);
    probe
        .args([
            "-v",
            "error",
            "-select_streams",
            "V:0",
            "-show_entries",
            "packet=pts_time",
            "-of",
            "csv=p=0",
        ])
        .arg(path);
    let bytes = super::regression::small_output(probe)?;
    let mut pts = String::from_utf8_lossy(&bytes)
        .lines()
        .filter_map(|line| line.split(',').next()?.trim().parse::<f64>().ok())
        .filter(|t| t.is_finite())
        .map(|t| (t * 1e6).round() as i64)
        .collect::<Vec<_>>();
    pts.sort_unstable();
    if pts.is_empty() {
        return Err(EditorError::invalid_input("无法核实原片画面时间戳"));
    }
    Ok(pts)
}

struct Slice {
    zero: i64,
    start: i64,
    end: i64,
    ticks: Vec<i64>,
}
impl Slice {
    fn new(t: &ffmpeg::FfmpegTools, m: &MediaAsset, c: &TrackClip) -> Result<Self> {
        let mut ticks = video_pts(t, Path::new(&m.path))?;
        let zero = ticks[0];
        let limit = |ms: u64| -> Result<i64> {
            i64::try_from(ms)
                .ok()
                .and_then(|x| x.checked_mul(1000))
                .and_then(|x| zero.checked_add(x))
                .and_then(|x| x.checked_sub(500))
                .ok_or_else(ws::conflict)
        };
        let begin = limit(c.source_in_ms)?;
        let end = limit(
            c.source_in_ms
                .checked_add(c.source_used_ms())
                .ok_or_else(ws::conflict)?,
        )?;
        ticks.retain(|&ts| begin <= ts && ts < end);
        let start = *ticks
            .first()
            .ok_or_else(|| EditorError::invalid_input("所选区间没有可解码的源帧"))?;
        Ok(Self {
            zero,
            start,
            end,
            ticks,
        })
    }
    fn at(&self, frame: u64, fps: f64) -> i64 {
        let edge = self.start + (1e6 * (frame as f64 + 0.5) / fps).ceil() as i64;
        let index = self
            .ticks
            .partition_point(|&ts| ts < edge)
            .saturating_sub(1);
        self.ticks[index]
    }
    fn ms(&self, frame: u64, fps: f64) -> u64 {
        (self.at(frame, fps).abs_diff(self.zero) + 500) / 1000
    }
}
fn reverse(
    run: &Run,
    t: &ffmpeg::FfmpegTools,
    m: &MediaAsset,
    c: &TrackClip,
    dir: &Path,
    out: &Path,
    frame_positions: &mut Vec<(u64, u64)>,
) -> Result<u64> {
    let n = (c.source_used_ms() as f64 * m.fps / 1000.).round().max(1.) as u64;
    let size = chunk_size(m.width, m.height)?;
    if n > 8_640_000 {
        return Err(EditorError::invalid_input("片段过长，请先分段倒放"));
    }
    let slice = Slice::new(t, m, c)?;
    let tick = |i: u64| (i as f64 * 1e6 / m.fps).round() as i64;
    for i in 0..n {
        let actual = slice.ms(i, m.fps);
        if c.source_in_ms + ((tick(i) + 500) / 1000) as u64 != actual {
            frame_positions.push((i, actual))
        }
    }
    let mut list = String::new();
    // 先统一有限区间的采样时钟，再对每块独立倒序。缓存以计划摘要隔离，恢复时逐块校验。
    for i in (0..n.div_ceil(size)).rev() {
        run.check()?;
        let start = size * i;
        let count = size.min(n - start);
        let name = format!("part-{i}.mp4");
        let done = dir.join(&name);
        let proof = dir.join(format!("{name}.json"));
        if done.is_symlink() || proof.is_symlink() {
            return Err(ws::conflict());
        }
        if !done.is_file()
            || !proof.is_file()
            || ws::read::<String>(&proof)? != delivery::fingerprint(&done)?
        {
            let tmp = dir.join(format!("{}.mp4", uuid::Uuid::new_v4()));
            // 逐块从前一关键帧解码。所有块使用同一个绝对采样起点，倒序之前先限制帧数。
            let begin = slice.at(start, m.fps);
            let offset = slice.start + tick(start);
            let mut cmd = encoder(t);
            cmd.args(["-copyts","-noaccurate_seek","-seek_timestamp","1","-ss",&format!("{:.6}",(begin-500_000).max(slice.zero)as f64/1e6),
                "-i",&m.path,"-map","0:V:0","-vf",&format!("settb=AVTB,trim=start_pts={begin}:end_pts={},setpts=PTS-({offset}),fps=fps={:.9}:start_time=0,trim=end_frame={count},reverse,setpts=N",slice.end,m.fps)]);
            run.execute(movie(&mut cmd, &tmp))?;
            if video_pts(t, &tmp)?.len() as u64 != count {
                return Err(EditorError::invalid_input("倒放分块缺帧，请检查源区间"));
            }
            fs::rename(tmp, &done).map_err(ws::io_error)?;
            ws::write(&proof, &delivery::fingerprint(&done)?)?;
        }
        // MP4 容器时长只能精确到毫秒。按累计帧数给 concat 写入微秒边界。
        let end = n - start;
        let duration = (tick(end) - tick(end - count)) as f64 / 1e6;
        list.push_str(&format!("file '{name}'\nduration {duration:.6}\n"));
    }
    let manifest = dir.join("parts.txt");
    ws::atomic(&manifest, list.as_bytes())?;
    run.execute(
        encoder(t)
            .args(["-f", "concat", "-safe", "1", "-i"])
            .arg(manifest)
            .args(["-c", "copy", "-an"])
            .arg(out),
    )?;
    let pts = video_pts(t, out)?;
    if pts.len() as u64 != n
        || pts
            .iter()
            .enumerate()
            .any(|(i, v)| v.abs_diff(tick(i as u64)) > 500)
    {
        return Err(EditorError::invalid_input("倒放拼接帧时钟不连续"));
    }
    Ok(n.div_ceil(size))
}
fn freeze(
    run: &Run,
    t: &ffmpeg::FfmpegTools,
    p: &ProjectFile,
    m: &MediaAsset,
    c: &TrackClip,
    local: u64,
    duration: u64,
    still: &Path,
    out: &Path,
) -> Result<()> {
    let fps = p.fps;
    let target = (c.duration_ms as f64 * fps / 1000.).round().max(1.) as u64;
    let frame = (((local as f64 + 0.5) * fps / 1000.).floor() as u64).min(target - 1);
    let trim = super::speed_media::picture_trim(
        c.source_in_ms as f64 / 1000.,
        (c.source_in_ms + c.source_used_ms()) as f64 / 1000.,
    );
    let sampling = render::picture_sampling(c, m.fps, fps, target);
    let clips = &p.primary_video_track().unwrap().clips;
    let index = clips
        .iter()
        .position(|x| x.clip_id == c.clip_id)
        .ok_or_else(ws::conflict)?;
    let filter=format!("{trim},{sampling}{},scale={}:{}:force_original_aspect_ratio=decrease,pad={}:{}:(ow-iw)/2:(oh-ih)/2,setsar=1,tpad=stop=2:stop_mode=clone,trim=end_frame={target},setpts=PTS-STARTPTS{}{},select=eq(n\\,{frame})",render::clip_transform_filter(c),p.width,p.height,p.width,p.height,render::build_flashback_video_filter(c),render::build_seam_transition_filter(clips,index,c.duration_ms as f64/1000.));
    run.execute(
        encoder(t)
            .args([
                "-i",
                &m.path,
                "-map",
                "0:V:0",
                "-vf",
                &filter,
                "-frames:v",
                "1",
            ])
            .arg(still),
    )?;
    let mut cmd = encoder(t);
    cmd.args(["-loop", "1", "-framerate", &fps.to_string(), "-i"])
        .arg(still)
        .args(["-t", &format!("{:.6}", duration as f64 / 1000.)]);
    run.execute(movie(&mut cmd, out))
}
pub fn handle(p: &mut ProjectFile, path: &Path, method: &str, a: &Value) -> Result<Value> {
    if method == "clip.cancel" {
        let key = media_index::required(a, "plan")?;
        if key.len() != 64 || !key.bytes().all(|v| v.is_ascii_hexdigit()) {
            return Err(ws::conflict());
        }
        if let Some(run) = RUNS.lock().unwrap().get(key) {
            run.store(true, Ordering::Relaxed);
        } else {
            // 独立无头 CLI 的第二个进程按当前锁和随机运行号取消，重试不会读到旧取消标记。
            let dir = ws::root(path).join("picture").join(key);
            let lock = dir.join("encode.lock");
            if !dir.is_dir() || dir.is_symlink() || lock.is_symlink() {
                return Err(ws::conflict());
            }
            let handle = fs::File::open(lock).map_err(ws::io_error)?;
            if !matches!(handle.try_lock(), Err(fs::TryLockError::WouldBlock)) {
                return Err(EditorError::not_found("没有正在执行的操作"));
            }
            let current: String = ws::read(&dir.join("running.json"))?;
            ws::atomic(
                &dir.join(format!("cancel-{}", ws::checked_id(&current)?)),
                b"1",
            )?;
        }
        return Ok(json!({"cancel_requested":true}));
    }
    let id = media_index::required(a, "clip_id")?;
    let track = p.primary_video_track().ok_or_else(ws::conflict)?;
    let c = track
        .clips
        .iter()
        .find(|c| c.clip_id == id)
        .ok_or_else(ws::conflict)?
        .clone();
    if track.locked || c.locked {
        return Err(EditorError::locked_target("片段或主轨已锁定"));
    }
    let hold = method == "clip.freeze_frame";
    let at = if hold {
        a["at_ms"]
            .as_u64()
            .filter(|v| *v >= c.start_ms && *v < c.end_ms())
            .ok_or_else(|| EditorError::invalid_input("播放头需位于所选片段内（工程毫秒）"))?
    } else {
        c.start_ms
    };
    let duration = if !hold {
        c.duration_ms
    } else if a.get("duration_ms").is_none() {
        2000
    } else {
        a["duration_ms"]
            .as_u64()
            .filter(|d| (100..=60000).contains(d))
            .ok_or_else(|| EditorError::invalid_input("定格时长应在 100–60000 毫秒"))?
    };
    if !hold && (frozen(p, &c) || editorial::protects(p, c.start_ms, c.end_ms())) {
        return Err(EditorError::invalid_input("不能倒放定格或必保事件"));
    }
    let m = p.find_media(&c.media_id).ok_or_else(ws::conflict)?.clone();
    let sha = media_index::identity(p, &m)?;
    if !(1.0..=240.).contains(&m.fps)
        || !(1.0..=240.).contains(&p.fps)
        || !(0.25..=4.).contains(&c.speed)
        || c.duration_ms == 0
        || c.source_in_ms.saturating_add(c.source_used_ms()) > m.duration_ms.saturating_add(100)
    {
        return Err(ws::conflict());
    }
    let step = (1000. / m.fps).round() as u64;
    // 播放头位于一帧内部时，右段必须从该帧恢复。边缘不足 40 ms 时保留整段并披露插入点。
    let sampled_frame = (((at - c.start_ms) as f64 + 0.5) * p.fps / 1000.).floor() as u64;
    let mut cut_at = c
        .start_ms
        .saturating_add((sampled_frame as f64 * 1000. / p.fps).round() as u64);
    if cut_at.saturating_sub(c.start_ms) < 40 {
        cut_at = c.start_ms
    } else if c.end_ms().saturating_sub(cut_at) < 40 {
        cut_at = c.end_ms()
    }
    let source = c.source_in_ms
        + if hold {
            ((((at - c.start_ms) as f64 + 0.5) * p.fps / 1000.).floor() * 1000. / p.fps * c.speed)
                .round() as u64
        } else {
            0
        };
    let key = ws::digest(&(
        "picture-encode-v4",
        method,
        &p.project_id,
        p.revision,
        p.write_seq.get(),
        &sha,
        &c,
        at,
        duration,
        p.width,
        p.height,
        p.fps,
    ))?;
    let (original_id, original_time) = original(p, &m.media_id, source)?;
    let mut info = json!({"plan":key,"clip_id":id,"cut_at_ms":cut_at,"source_ms":original_time,"source_media_id":original_id,"derived_ms":source,"duration_ms":duration,"mute_original":true,"independent_audio":"保留独立声轨与分离对白，不倒放；定格后关联层按主轨联动","affected_audio":p.audio_clips.iter().filter(|v|v.end_ms()>cut_at && (hold || v.start_ms<c.end_ms())).map(|v|&v.clip_id).collect::<Vec<_>>()});
    check_clip_capacity(
        &track.track_id,
        track.clips.len(),
        if hold {
            1 + usize::from(cut_at > c.start_ms && cut_at < c.end_ms())
        } else {
            0
        },
    )?;
    let mut next = p.clone();
    push_project_snapshot(&mut next, if hold { "定格" } else { "倒放" });
    next.undo_stack.last_mut().unwrap().source_state = Some(ws::SourceState::capture(p));
    if hold && cut_at > c.start_ms && cut_at < c.end_ms() {
        super::draft::split_for_hold(&mut next, id, cut_at)?;
    }
    let mut clips = next.primary_video_track().unwrap().clips.clone();
    let media_id = format!("pic_{key}");
    if hold {
        for x in &mut clips {
            if x.start_ms >= cut_at {
                x.start_ms = x.start_ms.checked_add(duration).ok_or_else(ws::conflict)?;
            }
        }
        let mut still = c.clone();
        still.clip_id = format!("hold_{}", &key[..16]);
        still.media_id = media_id.clone();
        still.label = format!("定格 · {}", c.label);
        still.start_ms = cut_at;
        if cut_at == c.end_ms() {
            for jump in next.time_jumps.iter_mut().filter(|j| j.after_clip_id == id) {
                jump.after_clip_id = still.clip_id.clone()
            }
        }
        still.duration_ms = duration;
        still.source_in_ms = 0;
        still.speed = 1.;
        still.reverse = false;
        still.muted = true;
        still.visual_effect = None;
        still.flashback_spans = None;
        still.rotation = 0;
        still.flip_horizontal = false;
        still.fade_in_ms = 0;
        still.fade_out_ms = 0;
        still.transition = None;
        still.transition_duration_ms = None;
        clips.push(still);
        clips.sort_by_key(|v| v.start_ms);
        let old = next.clone();
        editorial::link_layers(&mut next, &old, &clips, &BTreeMap::new())?;
    } else {
        let x = clips.iter_mut().find(|x| x.clip_id == id).unwrap();
        x.reverse = !x.reverse;
        x.media_id = media_id.clone();
        x.source_in_ms = 0;
        x.muted = true;
    }
    editorial::put_track(&mut next, clips);
    if !hold {
        // 倒放没有执行音乐重排，不能自动把旧决定重新标为匹配。
        next.score_plan.clone_from(&p.score_plan);
    }
    // 锁定层和关联音频在预览时就必须核对，避免耗时编码后才发现无法应用。
    editorial::validate(p, &next)?;
    info["audio_changes"]=json!(p.audio_clips.iter().filter(|v|v.end_ms()>cut_at && (hold || v.start_ms<c.end_ms())).map(|c|{
        let after=next.audio_clips.iter().find(|n|n.clip_id==c.clip_id);
        json!({"clip_id":c.clip_id,"track_id":c.track_id,"before_ms":c.start_ms,"after_ms":after.map(|n|n.start_ms),
            "separated":c.stem_origin.as_deref()==Some("separated"),"reversed":false})
    }).collect::<Vec<_>>());
    if a["confirm"] != true {
        return Ok(info);
    }
    if a["plan"] != key {
        return Err(ws::conflict());
    }
    let mut run = Run::start(&key)?;
    let _permit = loop {
        run.check()?;
        match ENCODER.try_lock() {
            Ok(lock) => break lock,
            Err(std::sync::TryLockError::WouldBlock) => {
                std::thread::sleep(std::time::Duration::from_millis(30))
            }
            Err(std::sync::TryLockError::Poisoned(_)) => return Err(ws::conflict()),
        }
    };
    run.check()?;
    let dir = ws::root(path).join("picture").join(&key);
    ws::dir(&dir)?;
    let lock = dir.join("encode.lock");
    if lock.is_symlink() {
        return Err(ws::conflict());
    }
    let _guard = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock)
        .map_err(ws::io_error)?;
    _guard
        .try_lock()
        .map_err(|_| EditorError::new("BUSY", 409, "相同操作已在处理，请先核对原任务"))?;
    let remaining = super::queue::available(&dir)?;
    if remaining < 16 * 1024 * 1024 {
        return Err(EditorError::io_error("派生素材磁盘空间不足"));
    }
    let tools = ffmpeg::resolve_ffmpeg_tools()?;
    let base = uuid::Uuid::new_v4();
    ws::write(&dir.join("running.json"), &base.to_string())?;
    run.2 = Some(dir.join(format!("cancel-{base}")));
    let out = dir.join(format!("{base}.mp4"));
    let still = dir.join(format!("{base}.png"));
    let mut frame_positions = Vec::new();
    let chunks = if hold {
        freeze(
            &run,
            &tools,
            p,
            &m,
            &c,
            at - c.start_ms,
            duration,
            &still,
            &out,
        )?;
        1
    } else {
        reverse(&run, &tools, &m, &c, &dir, &out, &mut frame_positions)?
    };
    run.check()?;
    let mut derived = ffmpeg::probe_media(&tools, &out)?;
    if derived.has_audio
        || derived
            .duration_ms
            .abs_diff(if hold { duration } else { c.source_used_ms() })
            > step.max((1000. / p.fps).ceil() as u64) + 2
        || media_index::identity(p, &m)? != sha
    {
        return Err(ws::conflict());
    }
    derived.media_id = media_id.clone();
    let fingerprint = delivery::fingerprint(&out)?;
    next.workspace
        .identities
        .insert(media_id.clone(), fingerprint.clone());
    let origin = Origin {
        parent: m.media_id,
        sha256: sha,
        derived_sha256: fingerprint,
        source_in_ms: source,
        source_end_ms: c.source_in_ms + c.source_used_ms(),
        frame_ms: step,
        still_sha256: if hold {
            Some(delivery::fingerprint(&still)?)
        } else {
            None
        },
        still: hold.then_some(still),
        chunks,
        frame_positions,
    };
    info["origin"] = json!(origin);
    next.workspace.edits.picture.insert(media_id, origin);
    next.source_media.push(derived);
    editorial::validate(p, &next)?;
    editorial::mark(&mut next);
    if !next.workspace.required.iter().any(|s| s == "picture-v1") {
        next.workspace.required.push("picture-v1".into());
    }
    next.revision += 1;
    next.touch();
    info["revision"] = json!(next.revision);
    run.check()?;
    *p = next;
    Ok(info)
}
pub(super) fn ending(
    t: &ffmpeg::FfmpegTools,
    p: &ProjectFile,
    c: &TrackClip,
    duration: u64,
    dir: &Path,
    out: &Path,
) -> Result<()> {
    let run = Run::start(&uuid::Uuid::new_v4().to_string())?;
    let m = p.find_media(&c.media_id).ok_or_else(ws::conflict)?;
    freeze(
        &run,
        t,
        p,
        m,
        c,
        c.duration_ms.saturating_sub(1),
        duration,
        &dir.join("end.png"),
        out,
    )
}
