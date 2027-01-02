use std::fs::{self, File};
use std::io::BufWriter;
use std::path::Path;
use std::sync::OnceLock;

use ab_glyph::{Font, FontRef, PxScale, ScaleFont};
use serde::{Deserialize, Serialize};

use super::ffmpeg::{make_command, FfmpegTools};
use super::model::{safe_zone_margins, EditorError, NineGridAnchor, ProjectFile, ShotSegment};

struct LoadedFontData {
    bytes: Vec<u8>,
    index: u32,
}

static CJK_FONT_DATA: OnceLock<LoadedFontData> = OnceLock::new();

pub(super) fn read_font_file(name: &str) -> std::io::Result<Vec<u8>> {
    #[cfg(target_os = "windows")]
    {
        let system = ["SystemRoot", "WINDIR"]
            .into_iter()
            .filter_map(std::env::var_os)
            .map(std::path::PathBuf::from)
            .find(|root| root.is_absolute())
            .unwrap_or_else(|| std::path::PathBuf::from(r"C:\Windows"));
        fs::read(system.join("Fonts").join(name))
    }
    #[cfg(not(target_os = "windows"))]
    fs::read(name)
}

fn load_system_font_data() -> Option<&'static LoadedFontData> {
    if let Some(data) = CJK_FONT_DATA.get() {
        return Some(data);
    }
    #[cfg(target_os = "macos")]
    let candidates: &[(&str, u32)] = &[
        ("/System/Library/Fonts/STHeiti Medium.ttc", 0),
        ("/System/Library/Fonts/Hiragino Sans GB.ttc", 0),
        ("/System/Library/Fonts/Supplemental/Arial Unicode.ttf", 0),
        ("/System/Library/Fonts/STHeiti Light.ttc", 0),
        ("/System/Library/Fonts/Supplemental/Arial.ttf", 0),
    ];
    #[cfg(target_os = "windows")]
    let candidates: &[(&str, u32)] = &[
        ("msyhbd.ttc", 0),
        ("msyh.ttc", 0),
        ("simhei.ttf", 0),
        ("arial.ttf", 0),
    ];
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let candidates: &[(&str, u32)] = &[
        ("/usr/share/fonts/opentype/noto/NotoSansCJK-Bold.ttc", 0),
        ("/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc", 0),
        ("/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf", 0),
    ];

    for &(path, index) in candidates {
        if let Ok(bytes) = read_font_file(path) {
            if FontRef::try_from_slice_and_index(&bytes, index).is_ok() {
                return Some(CJK_FONT_DATA.get_or_init(|| LoadedFontData { bytes, index }));
            }
        }
    }
    None
}

pub fn system_font() -> Option<FontRef<'static>> {
    let data = load_system_font_data()?;
    FontRef::try_from_slice_and_index(&data.bytes, data.index).ok()
}

#[derive(Clone, Copy)]
pub struct Rgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Rgba {
    pub const fn new(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }
}

pub fn parse_hex_color(hex: &str, fallback: Rgba) -> Rgba {
    let s = hex.trim().trim_start_matches('#');
    if s.len() == 6 && s.is_ascii() {
        if let (Ok(r), Ok(g), Ok(b)) = (
            u8::from_str_radix(&s[0..2], 16),
            u8::from_str_radix(&s[2..4], 16),
            u8::from_str_radix(&s[4..6], 16),
        ) {
            return Rgba::new(r, g, b, 255);
        }
    }
    fallback
}

pub struct Canvas {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

impl Canvas {
    pub fn new(width: u32, height: u32, fill: Rgba) -> Self {
        let mut data = vec![0u8; (width as usize) * (height as usize) * 4];
        for px in data.chunks_exact_mut(4) {
            px[0] = fill.r;
            px[1] = fill.g;
            px[2] = fill.b;
            px[3] = fill.a;
        }
        Self {
            width,
            height,
            data,
        }
    }

    pub fn blend_pixel(&mut self, x: i32, y: i32, color: Rgba) {
        if x < 0 || y < 0 || x >= self.width as i32 || y >= self.height as i32 || color.a == 0 {
            return;
        }
        let idx = ((y as u32 * self.width + x as u32) * 4) as usize;
        if color.a == 255 {
            self.data[idx] = color.r;
            self.data[idx + 1] = color.g;
            self.data[idx + 2] = color.b;
            self.data[idx + 3] = 255;
            return;
        }
        let sa = color.a as f32 / 255.0;
        let da = self.data[idx + 3] as f32 / 255.0;
        let out_a = sa + da * (1.0 - sa);
        if out_a <= 0.0001 {
            return;
        }
        let blend = |sc: u8, dc: u8| -> u8 {
            let v = (sc as f32 * sa + dc as f32 * da * (1.0 - sa)) / out_a;
            v.round().clamp(0.0, 255.0) as u8
        };
        self.data[idx] = blend(color.r, self.data[idx]);
        self.data[idx + 1] = blend(color.g, self.data[idx + 1]);
        self.data[idx + 2] = blend(color.b, self.data[idx + 2]);
        self.data[idx + 3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
    }

    pub fn fill_rect(&mut self, x: i32, y: i32, w: i32, h: i32, color: Rgba) {
        let x0 = x.max(0);
        let y0 = y.max(0);
        let x1 = (x + w).min(self.width as i32);
        let y1 = (y + h).min(self.height as i32);
        for py in y0..y1 {
            for px in x0..x1 {
                self.blend_pixel(px, py, color);
            }
        }
    }

    pub fn fill_rounded_rect(&mut self, x: i32, y: i32, w: i32, h: i32, radius: i32, color: Rgba) {
        let r = radius.max(0).min(w / 2).min(h / 2);
        let x0 = x.max(0);
        let y0 = y.max(0);
        let x1 = (x + w).min(self.width as i32);
        let y1 = (y + h).min(self.height as i32);

        for py in y0..y1 {
            for px in x0..x1 {
                let lx = px - x;
                let ly = py - y;
                let in_corner = if r > 0 {
                    let cx = if lx < r {
                        Some(r - lx)
                    } else if lx >= w - r {
                        Some(lx - (w - r - 1))
                    } else {
                        None
                    };
                    let cy = if ly < r {
                        Some(r - ly)
                    } else if ly >= h - r {
                        Some(ly - (h - r - 1))
                    } else {
                        None
                    };
                    if let (Some(dx), Some(dy)) = (cx, cy) {
                        dx * dx + dy * dy <= r * r
                    } else {
                        true
                    }
                } else {
                    true
                };
                if in_corner {
                    self.blend_pixel(px, py, color);
                }
            }
        }
    }

    pub fn stroke_rect(&mut self, x: i32, y: i32, w: i32, h: i32, thickness: i32, color: Rgba) {
        self.fill_rect(x, y, w, thickness, color);
        self.fill_rect(x, y + h - thickness, w, thickness, color);
        self.fill_rect(x, y, thickness, h, color);
        self.fill_rect(x + w - thickness, y, thickness, h, color);
    }

    pub fn blit(&mut self, dst_x: i32, dst_y: i32, src: &Canvas) {
        for sy in 0..src.height as i32 {
            for sx in 0..src.width as i32 {
                let idx = ((sy as u32 * src.width + sx as u32) * 4) as usize;
                let c = Rgba::new(src.data[idx], src.data[idx + 1], src.data[idx + 2], src.data[idx + 3]);
                self.blend_pixel(dst_x + sx, dst_y + sy, c);
            }
        }
    }

    pub fn downsample_2x(&self) -> Canvas {
        let nw = (self.width / 2).max(1);
        let nh = (self.height / 2).max(1);
        let mut out = Canvas::new(nw, nh, Rgba::new(0, 0, 0, 0));
        for y in 0..nh {
            for x in 0..nw {
                let mut r_sum = 0u32;
                let mut g_sum = 0u32;
                let mut b_sum = 0u32;
                let mut a_sum = 0u32;
                for dy in 0..2 {
                    for dx in 0..2 {
                        let sx = (x * 2 + dx).min(self.width - 1);
                        let sy = (y * 2 + dy).min(self.height - 1);
                        let idx = ((sy * self.width + sx) * 4) as usize;
                        let a = self.data[idx + 3] as u32;
                        r_sum += self.data[idx] as u32 * a;
                        g_sum += self.data[idx + 1] as u32 * a;
                        b_sum += self.data[idx + 2] as u32 * a;
                        a_sum += a;
                    }
                }
                let out_idx = ((y * nw + x) * 4) as usize;
                let avg_a = (a_sum + 2) / 4;
                if a_sum > 0 {
                    out.data[out_idx] = (r_sum / a_sum).min(255) as u8;
                    out.data[out_idx + 1] = (g_sum / a_sum).min(255) as u8;
                    out.data[out_idx + 2] = (b_sum / a_sum).min(255) as u8;
                    out.data[out_idx + 3] = avg_a.min(255) as u8;
                }
            }
        }
        out
    }

    pub fn save_png(&self, path: &Path) -> Result<(), EditorError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|err| EditorError::io_error(format!("创建 PNG 目录失败: {err}")))?;
        }
        let file = File::create(path)
            .map_err(|err| EditorError::io_error(format!("创建 PNG 文件失败: {err}")))?;
        self.write_png(BufWriter::new(file))
    }

    pub fn write_png(&self, writer: impl std::io::Write) -> Result<(), EditorError> {
        let mut encoder = png::Encoder::new(writer, self.width, self.height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut png_writer = encoder
            .write_header()
            .map_err(|err| EditorError::io_error(format!("写入 PNG 头失败: {err}")))?;
        png_writer
            .write_image_data(&self.data)
            .map_err(|err| EditorError::io_error(format!("写入 PNG 像素失败: {err}")))?;
        Ok(())
    }

    pub fn load_png(path: &Path) -> Result<Canvas, EditorError> {
        let file = File::open(path)
            .map_err(|err| EditorError::io_error(format!("读取 PNG 文件失败: {err}")))?;
        let mut decoder = png::Decoder::new(file);
        decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
        let mut reader = decoder
            .read_info()
            .map_err(|err| EditorError::io_error(format!("解析 PNG 信息失败: {err}")))?;
        let mut buf = vec![0u8; reader.output_buffer_size()];
        let info = reader
            .next_frame(&mut buf)
            .map_err(|err| EditorError::io_error(format!("解码 PNG 帧失败: {err}")))?;
        let src = &buf[..info.buffer_size()];
        let mut rgba = Vec::with_capacity((info.width * info.height * 4) as usize);
        match info.color_type {
            png::ColorType::Rgba => rgba.extend_from_slice(src),
            png::ColorType::Rgb => {
                for px in src.chunks_exact(3) {
                    rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
                }
            }
            png::ColorType::GrayscaleAlpha => {
                for px in src.chunks_exact(2) {
                    rgba.extend_from_slice(&[px[0], px[0], px[0], px[1]]);
                }
            }
            png::ColorType::Grayscale => {
                for &g in src {
                    rgba.extend_from_slice(&[g, g, g, 255]);
                }
            }
            png::ColorType::Indexed => {
                return Err(EditorError::io_error("不支持未展开的索引色 PNG"));
            }
        }
        Ok(Canvas {
            width: info.width,
            height: info.height,
            data: rgba,
        })
    }
}

pub fn measure_text(text: &str, px_size: f32) -> (i32, i32) {
    if let Some(font) = system_font() {
        let scale = PxScale::from(px_size);
        let scaled = font.as_scaled(scale);
        let mut width = 0.0f32;
        let mut prev = None;
        for ch in text.chars() {
            let gid = font.glyph_id(ch);
            if let Some(p) = prev {
                width += scaled.kern(p, gid);
            }
            width += scaled.h_advance(gid);
            prev = Some(gid);
        }
        let height = (scaled.ascent() - scaled.descent()).ceil() as i32;
        return (width.ceil() as i32, height.max(px_size.ceil() as i32));
    }
    let scale = (px_size / 8.0).round().max(1.0) as i32;
    ((text.chars().count() as i32) * 6 * scale, 8 * scale)
}

pub fn draw_text(canvas: &mut Canvas, text: &str, x: i32, y: i32, px_size: f32, color: Rgba) {
    if let Some(font) = system_font() {
        let scale = PxScale::from(px_size);
        let scaled = font.as_scaled(scale);
        let baseline = y as f32 + scaled.ascent();
        let mut cursor_x = x as f32;
        let mut prev = None;
        for ch in text.chars() {
            let gid = font.glyph_id(ch);
            if let Some(p) = prev {
                cursor_x += scaled.kern(p, gid);
            }
            let glyph = gid.with_scale_and_position(scale, ab_glyph::point(cursor_x, baseline));
            if let Some(outlined) = font.outline_glyph(glyph) {
                let bounds = outlined.px_bounds();
                outlined.draw(|gx, gy, cov| {
                    if cov > 0.02 {
                        let a = ((color.a as f32) * cov).round().clamp(0.0, 255.0) as u8;
                        canvas.blend_pixel(
                            bounds.min.x as i32 + gx as i32,
                            bounds.min.y as i32 + gy as i32,
                            Rgba::new(color.r, color.g, color.b, a),
                        );
                    }
                });
            }
            cursor_x += scaled.h_advance(gid);
            prev = Some(gid);
        }
        return;
    }

    // Minimal 5x7 ASCII bitmap fallback when no OS font is available.
    let scale = (px_size / 8.0).round().max(1.0) as i32;
    let mut cx = x;
    for ch in text.chars() {
        if let Some(rows) = ascii_glyph_5x7(ch) {
            for (ry, row) in rows.iter().enumerate() {
                for rx in 0..5 {
                    if (row >> (4 - rx)) & 1 == 1 {
                        canvas.fill_rect(cx + rx * scale, y + ry as i32 * scale, scale, scale, color);
                    }
                }
            }
        }
        cx += 6 * scale;
    }
}

fn ascii_glyph_5x7(ch: char) -> Option<[u8; 7]> {
    Some(match ch.to_ascii_uppercase() {
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x06, 0x08, 0x10, 0x1F],
        '3' => [0x0E, 0x11, 0x01, 0x06, 0x01, 0x11, 0x0E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        '#' => [0x0A, 0x0A, 0x1F, 0x0A, 0x1F, 0x0A, 0x0A],
        ':' => [0x00, 0x04, 0x04, 0x00, 0x04, 0x04, 0x00],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x04, 0x04],
        'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        _ => return None,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContactSheetTile {
    pub shot_index: usize,
    pub start_ms: u64,
    pub end_ms: u64,
    pub mid_ms: u64,
    pub sheet_path: String,
    pub col: usize,
    pub row: usize,
}

// 只定位托管缓存内的接触表，显式导出目录不改。兼容旧扁平目录和跨平台路径。
fn sheet_cache_suffix(raw: &str) -> Option<std::path::PathBuf> {
    let mut parts = raw.rsplit(['/', char::from(92)]);
    let file = parts.next()?;
    let number = file.strip_prefix("contact_sheet_")?.strip_suffix(".png")?;
    if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut suffix = std::path::PathBuf::from("contact_sheets");
    let parent = parts.next()?;
    if parent != "contact_sheets" {
        uuid::Uuid::parse_str(parent).ok()?;
        if parts.next()? != "contact_sheets" {
            return None;
        }
        suffix.push(parent);
    }
    let mut cache = parts.next()?;
    if cache.len() == 24 && cache.bytes().all(|b| b.is_ascii_hexdigit()) {
        cache = parts.next()?;
    }
    (cache == ".hm_cache").then(|| suffix.join(file))
}

pub(super) fn rebase_contact_sheets(cache: &Path, sheets: &mut [super::model::ContactSheetInfo]) {
    for sheet in sheets {
        let Some(suffix) = sheet_cache_suffix(&sheet.sheet_path) else {
            continue;
        };
        let local = cache.join(suffix);
        sheet.sheet_path = dunce::simplified(&local).display().to_string();
        sheet.index_json_path =
            dunce::simplified(&local.with_file_name("contact_sheet_index.json"))
                .display()
                .to_string();
    }
}

/// Extract per-shot keyframes across all timeline clips, draw safe-zone + 9-grid ruler (`UL..LR`), and compose contact sheets.
pub fn extract_contact_sheets(
    tools: &FfmpegTools,
    project: &ProjectFile,
    shots: &[ShotSegment],
    out_dir: &Path,
    max_frames: usize,
) -> Result<(Vec<super::model::ContactSheetInfo>, Vec<ContactSheetTile>), EditorError> {
    let video_track = project
        .primary_video_track()
        .ok_or_else(|| EditorError::invalid_input("当前工程没有主视频轨"))?;
    if video_track.clips.is_empty() {
        return Err(EditorError::invalid_input("当前视频轨道为空"));
    }
    let mut ordered_clips = video_track.clips.clone();
    ordered_clips.sort_by_key(|c| c.start_ms);

    super::workspace::dir(out_dir)?;

    let fallback: Vec<ShotSegment>;
    let shots = if shots.is_empty() {
        fallback = ordered_clips
            .iter()
            .enumerate()
            .map(|(idx, clip)| ShotSegment {
                shot_index: idx + 1,
                start_ms: clip.start_ms,
                end_ms: clip.end_ms(),
                duration_ms: clip.duration_ms,
                mid_ms: clip.start_ms + clip.duration_ms / 2,
            })
            .collect();
        fallback.as_slice()
    } else {
        shots
    };
    let cap = max_frames.clamp(1, 48);
    let mut sampled: Vec<ShotSegment> = if shots.len() <= cap {
        shots.to_vec()
    } else if cap == 1 {
        vec![shots[0].clone()]
    } else {
        let step = (shots.len() - 1) as f64 / (cap - 1) as f64;
        (0..cap)
            .map(|i| shots[((i as f64 * step).round() as usize).min(shots.len() - 1)].clone())
            .collect()
    };
    sampled.dedup_by_key(|s| s.shot_index);

    let tile_dir = out_dir.join("tiles");
    super::workspace::dir(&tile_dir)?;

    let mut tile_canvases: Vec<(ShotSegment, Canvas)> = Vec::with_capacity(sampled.len());
    for shot in sampled {
        let clip = ordered_clips
            .iter()
            .find(|c| shot.mid_ms >= c.start_ms && shot.mid_ms < c.end_ms())
            .or_else(|| {
                ordered_clips.iter().min_by_key(|c| {
                    if shot.mid_ms < c.start_ms {
                        c.start_ms - shot.mid_ms
                    } else {
                        shot.mid_ms.saturating_sub(c.end_ms())
                    }
                })
            })
            .ok_or_else(|| EditorError::invalid_input("无法定位镜头对应视频片段"))?;
        let asset = project
            .find_media(&clip.media_id)
            .ok_or_else(|| EditorError::not_found(format!("缺少源媒体 {}", clip.media_id)))?;
        let media_path = Path::new(&asset.path);
        if !media_path.is_file() {
            return Err(EditorError::not_found(format!(
                "源视频不存在: {}",
                asset.path
            )));
        }
        let rel_ms = shot
            .mid_ms
            .saturating_sub(clip.start_ms)
            .min(clip.duration_ms);
        let src_ms = clip
            .source_in_ms
            .saturating_add(((rel_ms as f64) * clip.speed.max(0.1)).round() as u64);

        let tile_path = tile_dir.join(format!("shot_{:03}.png", shot.shot_index));
        let ss_sec = format!("{:.3}", src_ms as f64 / 1000.0);
        let out = make_command(&tools.ffmpeg_bin)
            .args([
                "-y",
                "-hide_banner",
                "-loglevel",
                "error",
                "-ss",
                &ss_sec,
                "-i",
            ])
            .arg(dunce::simplified(media_path))
            .args([
                "-frames:v",
                "1",
                "-vf",
                "scale=360:-2",
                "-c:v",
                "png",
                "-f",
                "image2pipe",
                "pipe:1",
            ])
            .output()
            .map_err(|err| EditorError::io_error(format!("抽帧失败: {err}")))?;
        // FFmpeg 在片尾取不到帧也可能返回 0，不得复用同名旧图或漏掉失败的镜头。
        if !out.status.success() || !out.stdout.starts_with(b"\x89PNG\r\n\x1a\n") {
            return Err(EditorError::io_error(format!(
                "第 {} 个镜头未取得有效画面，请检查素材和时间范围",
                shot.shot_index
            )));
        }
        super::workspace::atomic(&tile_path, &out.stdout)?;
        let mut canvas = Canvas::load_png(&tile_path)?;
        annotate_tile_with_nine_grid(&mut canvas, &shot, &project.platform_safe_zone);
        tile_canvases.push((shot, canvas));
    }

    if tile_canvases.is_empty() {
        return Err(EditorError::io_error("未能从视频抽取有效关键帧"));
    }

    let columns = 4usize.min(tile_canvases.len());
    // 横竖素材混排时保留每个镜头的完整画面。
    let tile_w = tile_canvases.iter().map(|(_, c)| c.width).max().unwrap();
    let tile_h = tile_canvases.iter().map(|(_, c)| c.height).max().unwrap();
    let per_sheet = 12usize;
    let gap = 12u32;

    let mut sheet_infos = Vec::new();
    let mut tile_records = Vec::new();
    let index_json_path = out_dir.join("contact_sheet_index.json");

    for (sheet_idx, chunk) in tile_canvases.chunks(per_sheet).enumerate() {
        let rows = chunk.len().div_ceil(columns);
        let sheet_w = gap + (columns as u32) * (tile_w + gap);
        let sheet_h = gap + (rows as u32) * (tile_h + gap);
        let mut sheet = Canvas::new(sheet_w, sheet_h, Rgba::new(20, 22, 29, 255));

        let sheet_path = out_dir.join(format!("contact_sheet_{}.png", sheet_idx + 1));
        for (i, (shot, tile)) in chunk.iter().enumerate() {
            let col = i % columns;
            let row = i / columns;
            let dx = gap + (col as u32) * (tile_w + gap);
            let dy = gap + (row as u32) * (tile_h + gap);
            sheet.blit(
                (dx + (tile_w - tile.width) / 2) as i32,
                (dy + (tile_h - tile.height) / 2) as i32,
                tile,
            );
            tile_records.push(ContactSheetTile {
                shot_index: shot.shot_index,
                start_ms: shot.start_ms,
                end_ms: shot.end_ms,
                mid_ms: shot.mid_ms,
                sheet_path: dunce::simplified(&sheet_path).display().to_string(),
                col,
                row,
            });
        }
        let mut png = Vec::new();
        sheet.write_png(&mut png)?;
        super::workspace::atomic(&sheet_path, &png)?;
        sheet_infos.push(super::model::ContactSheetInfo {
            sheet_path: dunce::simplified(&sheet_path).display().to_string(),
            index_json_path: dunce::simplified(&index_json_path).display().to_string(),
            shot_count: chunk.len(),
            columns,
            tile_width: tile_w,
            tile_height: tile_h,
        });
    }

    let idx_payload = serde_json::to_string_pretty(&serde_json::json!({
        "project_name": project.name,
        "platform_safe_zone": project.platform_safe_zone,
        "sheets": sheet_infos,
        "tiles": tile_records
    }))
    .map_err(|err| EditorError::io_error(format!("序列化接触表索引失败: {err}")))?;
    super::workspace::atomic(&index_json_path, idx_payload.as_bytes())?;

    Ok((sheet_infos, tile_records))
}

/// 局部时间窗加密抽帧（默认 8fps，窗口 <= 15s / 最多 48 帧），供精卡动作与情绪反转切点。
pub fn extract_dense_window_sheet(
    tools: &FfmpegTools,
    project: &ProjectFile,
    out_dir: &Path,
    start_ms: u64,
    end_ms: u64,
    fps: u32,
) -> Result<(Vec<super::model::ContactSheetInfo>, Vec<ContactSheetTile>), EditorError> {
    let total = project.total_duration_ms();
    let s = start_ms.min(total);
    let e = end_ms.min(total).min(s.saturating_add(15_000));
    if e <= s.saturating_add(80) {
        return Err(EditorError::invalid_input("局部抽帧时间窗口无效（需大于 80ms）"));
    }
    let safe_fps = fps.clamp(1, 8);
    let step_ms = (1000 / u64::from(safe_fps)).max(125);
    let mut shots = Vec::new();
    let mut t = s;
    let mut idx = 1usize;
    while t < e && shots.len() < 48 {
        shots.push(ShotSegment {
            shot_index: idx,
            start_ms: t,
            end_ms: (t + step_ms).min(e),
            duration_ms: step_ms.min(e - t),
            mid_ms: t,
        });
        t = t.saturating_add(step_ms);
        idx += 1;
    }
    extract_contact_sheets(tools, project, &shots, out_dir, 48)
}

fn annotate_tile_with_nine_grid(canvas: &mut Canvas, shot: &ShotSegment, platform_safe_zone: &str) {
    let w = canvas.width as i32;
    let h = canvas.height as i32;
    let (lm, rm, tm, bm) = safe_zone_margins(canvas.width, canvas.height, platform_safe_zone);
    let safe_w = (w - lm - rm).max(12);
    let safe_h = (h - tm - bm).max(12);

    // Safe zone outer guide (amber).
    canvas.stroke_rect(lm, tm, safe_w, safe_h, 2, Rgba::new(247, 201, 72, 185));

    // Inner 3x3 grid lines.
    let grid_color = Rgba::new(255, 255, 255, 95);
    for step in [1, 2] {
        let gx = lm + (safe_w * step) / 3;
        let gy = tm + (safe_h * step) / 3;
        canvas.fill_rect(gx, tm, 1, safe_h, grid_color);
        canvas.fill_rect(lm, gy, safe_w, 1, grid_color);
    }

    // Label each 9-grid cell with compact badge.
    let anchors = [
        [NineGridAnchor::UpperLeft, NineGridAnchor::TopCenter, NineGridAnchor::UpperRight],
        [NineGridAnchor::MiddleLeft, NineGridAnchor::Center, NineGridAnchor::MiddleRight],
        [NineGridAnchor::LowerLeft, NineGridAnchor::BottomCenter, NineGridAnchor::LowerRight],
    ];
    for (r, row_anchors) in anchors.iter().enumerate() {
        for (c, anchor) in row_anchors.iter().enumerate() {
            let cx = lm + (safe_w * c as i32) / 3 + 4;
            let cy = tm + (safe_h * r as i32) / 3 + 4;
            canvas.fill_rect(cx, cy, 24, 14, Rgba::new(10, 12, 18, 155));
            draw_text(
                canvas,
                anchor.as_code(),
                cx + 3,
                cy + 2,
                10.0,
                Rgba::new(247, 201, 72, 235),
            );
        }
    }

    // Shot header badge at top-left.
    let header = format!("#{:02} {:.1}s", shot.shot_index, shot.mid_ms as f64 / 1000.0);
    let (tw, _) = measure_text(&header, 13.0);
    canvas.fill_rect(6, 6, tw + 12, 20, Rgba::new(10, 12, 18, 210));
    draw_text(
        canvas,
        &header,
        12,
        9,
        13.0,
        Rgba::new(235, 240, 255, 255),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contact_sheet_cache_is_scoped_on_windows_and_unix() {
        let id = "b48021b0-ac20-4d7d-b5f4-36780761ac7a";
        let leaf = "contact_sheet_1.png";
        for root in [
            r"C:\剪辑 # 12%\项目",
            r"\\?\C:\测试",
            r"\\server\share\项目",
            r"\\?\UNC\server\share\项目",
            "/tmp/工程",
        ] {
            let old = format!(r"{root}\.hm_cache\contact_sheets\{leaf}");
            assert_eq!(
                sheet_cache_suffix(&old).unwrap(),
                Path::new("contact_sheets").join(leaf)
            );
            let moved =
                format!("{root}/.hm_cache/0123456789abcdef01234567/contact_sheets/{id}/{leaf}");
            assert_eq!(
                sheet_cache_suffix(&moved).unwrap(),
                Path::new("contact_sheets").join(id).join(leaf)
            );
        }
        for other in [
            r"D:\contact_sheets\contact_sheet_1.png",
            r"C:\.hm_cache\contact_sheets\..\contact_sheet_1.png",
            "/x/.hm_cache/contact_sheets/contact_sheet_1.png:other",
            "/x/.hm_cache/contact_sheets/foreign.png",
        ] {
            assert!(sheet_cache_suffix(other).is_none());
        }
    }

    #[test]
    fn contact_sheet_no_stale_tile_and_half_open_end() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = super::super::phase_one::init(dir.path());
        let tools = super::super::ffmpeg::resolve_ffmpeg_tools().unwrap();
        let out = dir.path().join("缓存 # 100%");
        let (sheets, tiles) = extract_dense_window_sheet(&tools, &p, &out, 1750, 2000, 8).unwrap();
        assert_eq!(tiles.len(), 2);
        assert_eq!(tiles.last().unwrap().end_ms, 2000);
        assert!(Canvas::load_png(Path::new(&sheets[0].sheet_path)).is_ok());
        let single = dir.path().join("单张");
        let shots = [1750, 1875]
            .into_iter()
            .enumerate()
            .map(|(i, t)| ShotSegment {
                shot_index: i + 1,
                start_ms: t,
                end_ms: t + 125,
                duration_ms: 125,
                mid_ms: t,
            })
            .collect::<Vec<_>>();
        let (_, selected) = extract_contact_sheets(&tools, &p, &shots, &single, 1).unwrap();
        assert_eq!(selected.len(), 1);
        let before = fs::read(&sheets[0].sheet_path).unwrap();
        p.tracks[0].clips[0].source_in_ms = 4_000;
        assert!(extract_dense_window_sheet(&tools, &p, &out, 1750, 2000, 8).is_err());
        assert_eq!(fs::read(&sheets[0].sheet_path).unwrap(), before);
    }

    #[test]
    fn contact_sheet_regeneration_survives_project_move() {
        use super::super::{
            model::{load_project, save_project_atomic},
            rpc,
        };
        use serde_json::json;
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("source");
        fs::create_dir_all(&from).unwrap();
        let mut p = super::super::phase_one::init(dir.path());
        let path = from.join("project.hmproj.json");
        let mut extract = || {
            rpc::execute_on_loaded_project(
                "media.extract_frames",
                &json!({"start_ms":0,"end_ms":200,"fps":1}),
                &mut p,
                &path,
            )
            .unwrap();
            p.last_contact_sheets[0].clone()
        };
        let a = extract();
        let b = extract();
        assert_ne!(a.sheet_path, b.sheet_path);
        assert!(Path::new(&a.sheet_path).is_file());
        save_project_atomic(&path, &p).unwrap();
        let to = dir.path().join("新位置 # 80%");
        fs::rename(&from, &to).unwrap();
        let read = load_project(&to.join("project.hmproj.json")).unwrap();
        let sheet = &read.last_contact_sheets[0];
        for file in [&sheet.sheet_path, &sheet.index_json_path] {
            assert!(Path::new(file).starts_with(&to) && Path::new(file).is_file());
        }
    }

    #[test]
    fn styled_png_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("card.png");
        let image = Canvas::new(100, 40, Rgba::new(25, 38, 116, 172));
        image.save_png(&path).unwrap();
        assert_eq!(Canvas::load_png(&path).unwrap().data, image.data);
    }
}
