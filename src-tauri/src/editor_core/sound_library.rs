//! 持久化本地配乐与歌曲库引擎：
//! - 多目录零拷贝挂载，严格只读，所有配置与索引缓存落盘于 `editor_data_root()`；
//! - Stage-0 快速目录扫描 + 同大小分桶快速哈希去重 + 跨目录标签并集 + 单调不漂移 `bank_id`；
//! - 双防火墙：
//!   1) 硬剔除全部音效/拟音/环境/底噪目录与 `< 15s` 短过门（绝不进入自动配乐池）；
//!   2) 四档人声属性（`Instrumental` / `VocalForeignOrHum` / `VocalChinese` / 同目录成对伴奏绑定），
//!      供剧情配乐引擎按对白密度与高光/集尾钩子智能路由；
//! - Stage-1 按需懒解码（10ms 包络剥离曲首空白、BPM、自然乐句入点、副歌高潮锚点 `chorus_entry_ms`、
//!   内嵌歌词标签检测与 PCM 内容哈希去重）。
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::UNIX_EPOCH;

use regex::Regex;
use rustfft::{num_complex::Complex, FftPlanner};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::automix::{compute_k_weighted_energy_bins_250ms, decode_clip_pcm_16k};
use super::ffmpeg::{make_command, FfmpegTools};
use super::model::{editor_data_root, now_iso, EditorError};
use super::rhythm::{detect_pcm_onsets, fit_comb_tempo_candidates};

pub const CONFIG_FILE_NAME: &str = "sound_library_config.json";
pub const INDEX_FILE_NAME: &str = "sound_library_index.json";
pub const MIN_AUTO_MUSIC_DURATION_MS: u64 = 15_000;
const INDEX_SCHEMA_VERSION: u32 = 2;
pub const CURRENT_PROBE_VERSION: u32 = 2;
const FAST_HASH_CHUNK: u64 = 8 * 1024;
const PROBE_DECODE_MAX_MS: u64 = 180_000;

const AUDIO_EXTS: &[&str] = &[
    "mp3", "wav", "wave", "m4a", "flac", "aac", "ogg", "opus", "aif", "aiff", "wma",
];
const ENCRYPTED_EXTS: &[&str] = &["kgg", "kgm", "ncm", "qmc0", "qmc3", "qmcflac", "mflac"];
const ARCHIVE_EXTS: &[&str] = &["zip", "rar", "7z"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum LibraryRootPolicy {
    #[default]
    AutoAndManual,
    HighlightAndManualOnly,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LibraryRootEntry {
    pub path: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub policy: LibraryRootPolicy,
    #[serde(default)]
    pub label: String,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SoundLibraryConfig {
    #[serde(default = "default_schema_v1")]
    pub schema_version: u32,
    #[serde(default)]
    pub roots: Vec<LibraryRootEntry>,
}

fn default_schema_v1() -> u32 {
    INDEX_SCHEMA_VERSION
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AssetKind {
    #[default]
    Music,
    ExcludedSfx,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum VocalClass {
    #[default]
    Instrumental,
    VocalForeignOrHum,
    VocalChinese,
}

impl VocalClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Instrumental => "instrumental",
            Self::VocalForeignOrHum => "vocal_foreign_or_hum",
            Self::VocalChinese => "vocal_chinese",
        }
    }

    pub fn is_vocal(self) -> bool {
        !matches!(self, Self::Instrumental)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SoundAssetEntry {
    pub bank_id: usize,
    pub path: String,
    #[serde(default)]
    pub root_path: String,
    #[serde(default)]
    pub root_policy: LibraryRootPolicy,
    pub title: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    pub size_bytes: u64,
    pub mtime_ms: u64,
    #[serde(default = "default_true")]
    pub online: bool,
    #[serde(default)]
    pub asset_kind: AssetKind,
    #[serde(default)]
    pub vocal_class: VocalClass,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paired_bank_id: Option<usize>,
    #[serde(default)]
    pub is_short_stinger: bool,
    #[serde(default)]
    pub mood_tags: Vec<String>,
    #[serde(default)]
    pub era: Option<String>,
    #[serde(default)]
    pub channel: Option<String>,
    #[serde(default)]
    pub instruments: Vec<String>,
    #[serde(default)]
    pub intensity_bias: Option<String>,
    #[serde(default)]
    pub is_motif: bool,
    #[serde(default)]
    pub is_official_fallback: bool,
    #[serde(default)]
    pub is_managed_ai: bool,
    #[serde(default)]
    pub user_removed: bool,
    // Stage-1 懒解码声学缓存字段
    #[serde(default)]
    pub probed: bool,
    #[serde(default)]
    pub probe_version: u32,
    #[serde(default)]
    pub probe_size_bytes: u64,
    #[serde(default)]
    pub probe_mtime_ms: u64,
    #[serde(default)]
    pub duration_ms: u64,
    #[serde(default)]
    pub active_start_ms: u64,
    #[serde(default)]
    pub active_end_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bpm: Option<f64>,
    #[serde(default)]
    pub energy_mean: f64,
    #[serde(default)]
    pub energy_peak: f64,
    #[serde(default)]
    pub climax_ms: u64,
    #[serde(default)]
    pub chorus_entry_ms: u64,
    #[serde(default)]
    pub pre_chorus_ms: u64,
    #[serde(default)]
    pub entries_ms: Vec<u64>,
    #[serde(default)]
    pub loop_start_ms: u64,
    #[serde(default)]
    pub loop_end_ms: u64,
    #[serde(default)]
    pub has_embedded_lyrics: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pcm_hash_prefix: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LibraryDiagnostics {
    pub scanned_files: usize,
    pub deduped_copies: usize,
    pub excluded_sfx_count: usize,
    pub unplayable_encrypted_count: usize,
    pub unextracted_archive_count: usize,
    pub skipped_symlink_count: usize,
    pub offline_roots: Vec<String>,
    pub scan_duration_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SoundLibraryIndex {
    #[serde(default = "default_schema_v1")]
    pub schema_version: u32,
    #[serde(default)]
    pub updated_at: String,
    #[serde(default)]
    pub entries: Vec<SoundAssetEntry>,
    #[serde(default)]
    pub diagnostics: LibraryDiagnostics,
}

impl Default for SoundLibraryIndex {
    fn default() -> Self {
        Self {
            schema_version: INDEX_SCHEMA_VERSION,
            updated_at: String::new(),
            entries: Vec::new(),
            diagnostics: LibraryDiagnostics::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LibrarySummary {
    pub roots: Vec<LibraryRootEntry>,
    pub total_entries: usize,
    pub total_music: usize,
    pub instrumental_count: usize,
    pub vocal_cn_count: usize,
    pub vocal_foreign_count: usize,
    pub paired_song_count: usize,
    pub excluded_sfx_count: usize,
    pub short_stinger_count: usize,
    pub offline_count: usize,
    #[serde(default)]
    pub managed_ai_count: usize,
    pub diagnostics: LibraryDiagnostics,
}

pub fn default_managed_library_dir(data_root: &Path) -> PathBuf {
    data_root.join("sound-library")
}

pub fn config_path_for(data_root: &Path) -> PathBuf {
    data_root.join(CONFIG_FILE_NAME)
}

pub fn index_path_for(data_root: &Path) -> PathBuf {
    data_root.join(INDEX_FILE_NAME)
}

fn config_io_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn with_cross_process_lock<T>(lock_path: &Path, f: impl FnOnce() -> Result<T, EditorError>) -> Result<T, EditorError> {
    if let Some(parent) = lock_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let start = std::time::Instant::now();
    loop {
        match fs::OpenOptions::new().write(true).create_new(true).open(lock_path) {
            Ok(mut lf) => {
                let _ = write!(lf, "{}", std::process::id());
                drop(lf);
                let res = f();
                let _ = fs::remove_file(lock_path);
                return res;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                // 清理超过 30s 的僵死锁文件
                if let Ok(meta) = fs::metadata(lock_path) {
                    if let Ok(mod_t) = meta.modified() {
                        if mod_t.elapsed().is_ok_and(|d| d.as_secs() > 30) {
                            let _ = fs::remove_file(lock_path);
                            continue;
                        }
                    }
                }
                if start.elapsed().as_secs() > 15 {
                    return f();
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            Err(_) => return f(),
        }
    }
}

fn write_json_atomic<T: Serialize>(path: &Path, val: &T, pretty: bool) -> Result<(), EditorError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| EditorError::io_error(format!("创建音库配置目录失败: {e}")))?;
    }
    let tmp = path.with_extension(format!("json.{}.tmp", uuid::Uuid::new_v4().simple()));
    let body = if pretty {
        serde_json::to_vec_pretty(val)
    } else {
        serde_json::to_vec(val)
    }
    .map_err(|e| EditorError::io_error(format!("序列化音库数据失败: {e}")))?;
    let mut f = File::create(&tmp)
        .map_err(|e| EditorError::io_error(format!("创建临时索引文件失败: {e}")))?;
    f.write_all(&body)
        .map_err(|e| EditorError::io_error(format!("写入索引内容失败: {e}")))?;
    let _ = f.sync_all();
    drop(f);
    if let Err(err) = fs::rename(&tmp, path) {
        // Windows 下目标文件存在时 rename 可能失败，回退移除再替换
        #[cfg(target_os = "windows")]
        {
            let _ = fs::remove_file(path);
            if fs::rename(&tmp, path).is_ok() {
                return Ok(());
            }
        }
        let _ = fs::remove_file(&tmp);
        return Err(EditorError::io_error(format!("原子更新音库文件失败: {err}")));
    }
    Ok(())
}

pub fn load_config_at(data_root: &Path) -> SoundLibraryConfig {
    let p = config_path_for(data_root);
    let Ok(raw) = fs::read_to_string(&p) else {
        return SoundLibraryConfig::default();
    };
    match serde_json::from_str(&raw) {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("[sound_library] 配置文件解析失败（保留备份避免误删挂载）: {err}");
            let _ = fs::copy(&p, p.with_extension("json.corrupt.bak"));
            SoundLibraryConfig::default()
        }
    }
}

pub fn save_config_at(data_root: &Path, cfg: &SoundLibraryConfig) -> Result<(), EditorError> {
    let p = config_path_for(data_root);
    let lock = p.with_extension("lock");
    with_cross_process_lock(&lock, || write_json_atomic(&p, cfg, true))
}

pub fn load_index_at(data_root: &Path) -> SoundLibraryIndex {
    let mut index=raw_index_at(data_root);
    for entry in &mut index.entries{super::library_tags::hydrate(data_root,entry);}
    index
}
pub(super) fn raw_index_at(data_root: &Path) -> SoundLibraryIndex {
    let p = index_path_for(data_root);
    let Ok(raw) = fs::read_to_string(&p) else {
        return SoundLibraryIndex::default();
    };
    match serde_json::from_str(&raw) {
        Ok(idx) => idx,
        Err(err) => {
            eprintln!("[sound_library] 索引文件解析失败（保留备份）: {err}");
            let _ = fs::copy(&p, p.with_extension("json.corrupt.bak"));
            SoundLibraryIndex::default()
        }
    }
}

pub fn save_index_at(data_root: &Path, idx: &SoundLibraryIndex) -> Result<(), EditorError> {
    let p = index_path_for(data_root);
    let lock = p.with_extension("lock");
    with_cross_process_lock(&lock, || write_json_atomic(&p, idx, false))
}

fn is_unc_path(raw: &str) -> bool {
    raw.starts_with("\\\\") || raw.starts_with("//")
}

pub fn validate_library_root(raw: &str, data_root: &Path) -> Result<PathBuf, EditorError> {
    let trimmed = raw.trim().trim_matches('"').trim();
    if trimmed.is_empty() {
        return Err(EditorError::invalid_input("音库目录路径不能为空"));
    }
    if is_unc_path(trimmed) {
        return Err(EditorError::invalid_input("暂不支持挂载网络共享目录，请选择本机磁盘目录"));
    }
    let path = PathBuf::from(trimmed);
    if !path.is_absolute() {
        return Err(EditorError::invalid_input("请选择本机音库文件夹的绝对路径"));
    }
    let meta = fs::symlink_metadata(&path)
        .map_err(|_| EditorError::not_found(format!("音库目录不存在或不可访问: {trimmed}")))?;
    if meta.file_type().is_symlink() {
        return Err(EditorError::invalid_input("出于安全考虑，暂不支持直接挂载符号链接目录"));
    }
    if !meta.is_dir() {
        return Err(EditorError::invalid_input("请选择文件夹而不是单个文件"));
    }
    let canon = fs::canonicalize(&path)
        .map_err(|e| EditorError::io_error(format!("解析音库路径失败: {e}")))?;
    let clean = dunce::simplified(&canon).to_path_buf();
    if clean.parent().is_none() {
        return Err(EditorError::invalid_input("请勿直接挂载整个磁盘根目录"));
    }
    let projects_dir = data_root.join("projects");
    let projects_canon = fs::canonicalize(&projects_dir)
        .map(|p| dunce::simplified(&p).to_path_buf())
        .unwrap_or(projects_dir);
    if clean.starts_with(&projects_canon) || projects_canon.starts_with(&clean) {
        return Err(EditorError::invalid_input(
            "音库目录不能与工程输出目录重叠，避免把导出文件误扫入曲库",
        ));
    }
    for (dir_name, msg) in [
        (
            "sound-library",
            "托管 AI 配乐目录会自动纳入本地曲库，无需重复挂载",
        ),
        (
            "scoring-jobs",
            "在线配乐任务目录存放临时回执与切片，请勿直接挂载为曲库目录",
        ),
    ] {
        let reserved = data_root.join(dir_name);
        let reserved_canon = fs::canonicalize(&reserved)
            .map(|p| dunce::simplified(&p).to_path_buf())
            .unwrap_or(reserved);
        if clean.starts_with(&reserved_canon) || reserved_canon.starts_with(&clean) {
            return Err(EditorError::invalid_input(msg));
        }
    }
    Ok(clean)
}

pub fn summarize_index(cfg: &SoundLibraryConfig, idx: &SoundLibraryIndex) -> LibrarySummary {
    let mut total_music = 0usize;
    let mut instrumental_count = 0usize;
    let mut vocal_cn_count = 0usize;
    let mut vocal_foreign_count = 0usize;
    let mut paired_song_count = 0usize;
    let mut excluded_sfx_count = 0usize;
    let mut short_stinger_count = 0usize;
    let mut offline_count = 0usize;
    let mut managed_ai_count = 0usize;
    for e in &idx.entries {
        if !e.online {
            offline_count += 1;
            continue;
        }
        if e.asset_kind == AssetKind::ExcludedSfx {
            excluded_sfx_count += 1;
            continue;
        }
        if e.is_short_stinger {
            short_stinger_count += 1;
            continue;
        }
        total_music += 1;
        if e.is_managed_ai {
            managed_ai_count += 1;
        }
        match e.vocal_class {
            VocalClass::Instrumental => instrumental_count += 1,
            VocalClass::VocalChinese => vocal_cn_count += 1,
            VocalClass::VocalForeignOrHum => vocal_foreign_count += 1,
        }
        if e.paired_bank_id.is_some() && e.vocal_class.is_vocal() {
            paired_song_count += 1;
        }
    }
    LibrarySummary {
        roots: cfg.roots.clone(),
        total_entries: idx.entries.len(),
        total_music,
        instrumental_count,
        vocal_cn_count,
        vocal_foreign_count,
        paired_song_count,
        excluded_sfx_count,
        short_stinger_count,
        offline_count,
        managed_ai_count,
        diagnostics: idx.diagnostics.clone(),
    }
}

pub fn sanitize_display_title(raw: &str) -> String {
    static COPY_RE: OnceLock<Regex> = OnceLock::new();
    let copy_re = COPY_RE.get_or_init(|| {
        Regex::new(r"(?i)(?:_爱给网_aigei_com|_aigei_com|-\s*副本|\s*\(\d+\)\s*$|\s*（\d+）\s*$|\s+copy\s*$)")
            .unwrap()
    });
    let mut s = raw
        .replace("&quot;", "\"")
        .replace("&amp;", "&")
        .replace("&#39;", "'")
        .trim()
        .to_string();
    loop {
        let next = copy_re.replace_all(&s, "").trim().to_string();
        if next == s {
            break;
        }
        s = next;
    }
    if s.is_empty() {
        raw.trim().to_string()
    } else {
        s
    }
}

fn normalize_pair_stem(raw: &str) -> (String, bool) {
    static INST_SUFFIX_RE: OnceLock<Regex> = OnceLock::new();
    let re = INST_SUFFIX_RE.get_or_init(|| {
        Regex::new(r"(?i)[\s\-_]*[\(（【\[]?\s*(?:伴奏版?|纯音乐版?|无人声版?|instrumental|inst\.?|off[\s_\-]*vocal)\s*[\)）】\]]?\s*$")
            .unwrap()
    });
    let clean = sanitize_display_title(raw);
    if let Some(m) = re.find(&clean) {
        let base = clean[..m.start()].trim().to_lowercase();
        if !base.is_empty() {
            return (base, true);
        }
    }
    (clean.to_lowercase(), false)
}

fn fast_file_fingerprint(path: &Path, size_bytes: u64) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let mut hasher = Sha256::new();
    hasher.update(size_bytes.to_le_bytes());
    let mut buf = vec![0u8; FAST_HASH_CHUNK as usize];

    if size_bytes <= FAST_HASH_CHUNK * 3 {
        loop {
            let n = file.read(&mut buf).ok()?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
    } else {
        let mut read_at = |offset: u64| -> Option<()> {
            file.seek(SeekFrom::Start(offset)).ok()?;
            let n = file.read(&mut buf).ok()?;
            hasher.update(&buf[..n]);
            Some(())
        };
        read_at(0)?;
        read_at((size_bytes / 2).saturating_sub(FAST_HASH_CHUNK / 2))?;
        read_at(size_bytes.saturating_sub(FAST_HASH_CHUNK))?;
    }
    Some(hex::encode(&hasher.finalize()[..8]))
}

struct TaxonomyPatterns {
    sfx_dir: Regex,
    sfx_stem: Regex,
    #[allow(dead_code)]
    music_dir: Regex,
    vocal_dir: Regex,
    vocal_stem: Regex,
    inst_stem: Regex,
    hum_stem: Regex,
    motif_re: Regex,
    high_int: Regex,
    low_int: Regex,
    era_guzhuang: Regex,
    era_modern: Regex,
    era_period: Regex,
    moods: Vec<(&'static str, Regex)>,
    instruments: Vec<(&'static str, Regex)>,
    neg_re: Regex,
}

fn taxonomy() -> &'static TaxonomyPatterns {
    static TAX: OnceLock<TaxonomyPatterns> = OnceLock::new();
    TAX.get_or_init(|| {
        let re = |p: &str| Regex::new(p).expect("invalid sound library regex");
        TaxonomyPatterns {
            sfx_dir: re(r"(?i)(?:音效|拟音|环境[声音]?|底噪|开头音效|转场音?|提示音|打脸|打架时?|走路|门声|水声|枪声|汽车|写字声|东西掉落|能量汇聚|物品声|手机|衣服等|人声底噪|笑声|铃声|来电|sfx|foley|ambien(?:ce|t)|sound[\s_-]*effects?)"),
            sfx_stem: re(r"(?i)(?:音效|拟音|叮咚|提示音|门铃|巴掌|拳击|爆炸|枪声|脚步声?|皮鞋|落水|泼水|雨滴|雨声|风声|海浪|雷雨|暴雨|流水|火焰|人群|雷声|打雷|刮玻璃|摔碎|关门|开门|敲门|心跳声?|耳鸣|刀剑|挥剑|马蹄|尖叫|哭声|喘息|掌声|笑声|警笛|刹车|电流|钟声|时钟|滴答|打脸|打架|底噪|环境音|铃声|来电|电话铃|闹钟|微信提示|旁白|独白|台词|配音|念白|语音播报|片头曲?短|片尾短|过门|转场音|15秒|30秒|sfx|foley|whoosh|swoosh|impact|boom|riser|beep|chime|footstep|gunshot|rain|wind|thunder|crowd|scream|laugh|siren|alarm|clock|ticking|glitch|ringtone|dialogue|speech|narration|bumper|stinger|jingle)"),
            music_dir: re(r"(?i)^(?:\d+[\s._-]*)?(?:bgm|music|score|ost|soundtracks?|背景音乐|音乐|配乐|纯配乐|纯音乐|伴奏|原声音乐|原声配乐|个人音乐包|短剧音乐|精选配乐库|男频|女频|古风|古装|现代都市|通用情绪|钢琴曲)"),
            vocal_dir: re(r"(?i)(?:歌曲|歌词|人声歌曲?|演唱|流行歌曲?|热歌|华语流行|影视插曲|高光歌曲|红果热歌|插曲|古风虐恋与影视插曲|现代抒情与外语热歌|songs?|vocals?|lyrics?)"),
            vocal_stem: re(r"(?i)(?:插曲|片尾曲|片头曲|主题曲|翻自|演唱版?|带人声|有人声|合唱|歌词版?|同人|cp组|feat\.?|ft\.?|vocal|lyrics?|karaoke)"),
            inst_stem: re(r"(?i)(?:纯音乐|纯伴奏|伴奏|无人声|器乐版?|钢琴版|管弦版|无词版?|instrumental|inst\.?|off[\s_-]*vocal|\borchestral(?:\s+music)?\b)"),
            hum_stem: re(r"(?i)(?:吟唱|哼唱|空灵女声|女声吟唱|vocalise|humming|chant)"),
            motif_re: re(r"(?i)(?:主旋律|人物主题|主题音乐|爱情主题|宿命感?|leitmotif)"),
            high_int: re(r"(?i)(?:重鼓版?|强节奏|高燃|快节奏|激烈|爆发|战斗|追逐|燃)"),
            low_int: re(r"(?i)(?:弱版|舒缓|安静|柔和|平静|轻柔|慢版|轻缓|空灵|小甜曲)"),
            era_guzhuang: re(r"(?i)(?:古装|古风|国风|古代|王朝|大乾|大雍|大秦|秦代|赵高|皇上|朕|殿下|王爷|丞相|奴才|将军|末将|陛下|太后|皇后|御书房|仙侠|修仙|武侠|宫廷|宫斗|宅斗|江湖|朝堂|墨雨云间|卿卿日常|莲花楼|琅琊榜|庆余年|延禧攻略|骊歌行|将夜|海上牧云记|一念关山|绝代双骄|步步惊心|古相思曲|媚者无疆|大奉打更人|春闺梦里人|大梦归离|仙剑|凤凰于飞|宫女扶摇录|天降锦鲤旺全家|珍馐记)"),
            era_modern: re(r"(?i)(?:现代|都市|职场|总裁|豪门|霸总|科幻|机甲|校园|异能|公路|国道|规则怪谈|医院|警察|手机|微信|外卖|高铁|汽车|教授|宿舍|同学|公司|老板|科技|赛博|电子|电音|electronic|edm|synth|dubstep|techno|cyberpunk|hiphop|hip[\s_-]*hop|trap|竞赛音乐|激烈竞争|竞技|电竞|体育|运动会|广告|宣传片|企业宣传|狂飙|人民警察|漂白|杀人依赖|非自然死亡|顶楼|不会恋爱的我们|西红柿首富|红果)"),
            era_period: re(r"(?i)(?:年代|民国|谍战|乡村|农村|田园|渔村|伪装者|追风者|父母爱情|大山的荣耀|八零|九零|七零|知青|大院|军婚|生产队|公社|供销社|粮票|赶海|林场|北大荒|村口)"),
            moods: vec![
                ("reversal", re(r"(?i)(?:反转|逆转|打脸|护短|高能|破局|惊变|震惊|揭穿|装逼|装x|爽剧|爽感|出场|神武|护国|帅|reversal|reveal|drop|epic)")),
                ("suspense", re(r"(?i)(?:悬疑|悬念|潜伏|阴谋|诡秘|迷雾|推理|谜团|暗藏|怀疑|不安|惊悚|恐怖|阴森|诡异|鬼魅|宅斗|宫斗|陷害|非遗|民俗|悬疑篇|mystery|suspense|thriller|horror|eerie|noir)")),
                ("vigilance", re(r"(?i)(?:紧张|紧绷|紧迫|小心翼翼|警惕|戒备|担心|焦虑|压抑|危机前夕|tension|tense|anxious|vigilance|urgent)")),
                ("standoff", re(r"(?i)(?:对峙|压迫感?|对抗|冲突|僵持|狭路相逢|暗涌|警告|冷峻|黑帮|犯罪|权谋|局势|冷宫|standoff|oppressive|dark|drone|ominous)")),
                ("chase", re(r"(?i)(?:追逐|追击|奔跑|逃亡|疾驰|战斗碰撞|打斗|激战|动作|刺杀|战斗|高燃|快节奏|强节奏|男频强节奏|chase|action|combat|battle|fight|escape|pursuit)")),
                ("ambush", re(r"(?i)(?:危急|危机加剧|危机|突袭|爆发|惊险|午夜惊雷|危险|险情|抢险|灾难|ambush|danger|crisis|disaster)")),
                ("lament", re(r"(?i)(?:悲伤|悲情|悲凉|悲痛|伤感|虐恋|囚爱|苦情|催泪|孤独|失落|心痛|离别|遗憾|眼泪|死亡|虐|宿命|sad|lament|sorrow|tragic|melancho|tear|farewell)")),
                ("resolve", re(r"(?i)(?:宿命感?|坚定|决心|不屈|励志|希望|奋进|积极|成长|梦想|逆袭|东山再起|重生|希望|resolve|hope|inspir|uplift|motivat)")),
                ("quiet", re(r"(?i)(?:温柔|温情|温暖|温馨|亲情|家庭|回忆|治愈|救赎|守护|抒情|安静|舒缓|平静|宁静|小甜曲|甜宠|亲密暧昧|暧昧|甜蜜|浪漫|恋爱|心动|初恋|女频甜蜜|warm|tender|romance|romantic|love|calm|gentle|soft|serene|peaceful|memories|piano)")),
                ("daily", re(r"(?i)(?:日常|生活|轻松|平淡|悠闲|闲适|叙事|通用|中性|田园|daily|neutral|casual|slice|pastoral)")),
                ("lively", re(r"(?i)(?:轻快|欢快|明快|活泼|欢乐|开心|喜悦|丰收|庆功|庆祝|诙谐|搞笑|喜剧|轻喜|幽默|俏皮|调皮|滑稽|反差|装傻|萌宝|宴会|吃肉肉|巴洛克谐谑|happy|lively|comedy|funny|playful|cheerful|quirky|pizzicato|upbeat)")),
                ("epic", re(r"(?i)(?:史诗|大气|恢弘|壮阔|磅礴|宏大|传奇|觉醒|修仙|仙界|奇迹|奇幻|奇遇|空灵|玄幻|梦幻|出场|神武|护国|大圣|浪淘沙|epic|heroic|cinematic|majestic|fantasy|ethereal|magical)")),
            ],
            instruments: vec![
                ("钢琴", re(r"(?i)(?:钢琴|piano)")),
                ("弦乐", re(r"(?i)(?:弦乐|低弦|弦群|弦组|小提琴|大提琴|提琴|拨弦|strings|violin|\bcello\b|pizzicato)")),
                ("管弦乐", re(r"(?i)(?:管弦|交响|orchestr|symphon)")),
                ("铜管", re(r"(?i)(?:铜管|圆号|小号|长号|brass|horn|trumpet)")),
                ("竖琴", re(r"(?i)(?:竖琴|harp)")),
                ("手风琴", re(r"(?i)(?:手风琴|accordion)")),
                ("古筝", re(r"(?i)(?:古筝|筝曲|guzheng)")),
                ("古琴", re(r"(?i)(?:古琴|琴箫|guqin)")),
                ("琵琶", re(r"(?i)(?:琵琶|pipa)")),
                ("笛箫", re(r"(?i)(?:长笛|笛|箫|flute|dizi)")),
                ("二胡", re(r"(?i)(?:二胡|中胡|低胡|erhu)")),
                ("唢呐", re(r"(?i)(?:唢呐|suona)")),
                ("口琴", re(r"(?i)(?:口琴|harmonica)")),
                ("吉他", re(r"(?i)(?:木吉他|吉他|吉它|曼陀林|guitar|mandolin)")),
                ("鼓点", re(r"(?i)(?:战鼓|鼓点|鼓声|大鼓|重鼓|堂鼓|定音鼓|革鼓|打击乐|drum|percussion)")),
                ("电子", re(r"(?i)(?:电子|电音|合成器|赛博|synth|electronic|edm)")),
                ("爵士", re(r"(?i)(?:爵士|jazz)")),
                ("民乐", re(r"(?i)(?:民乐|国乐|民族乐|低笙|云锣|大阮|扬琴)")),
            ],
            neg_re: re(r"(?:不要|不用|别用|禁用|避免|排除|拒绝|去掉|不含|不使用)([^，,。;；、\s]{1,12})"),
        }
    })
}

fn contains_cjk(text: &str) -> bool {
    text.chars().any(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c))
}

fn contains_hangul(text: &str) -> bool {
    text.chars().any(|c| ('\u{AC00}'..='\u{D7AF}').contains(&c))
}

fn classify_vocal_language(title: &str, has_cjk_lyrics: Option<bool>) -> VocalClass {
    let stripped_paren = title.split('(').next().unwrap_or(title).split('（').next().unwrap_or(title);
    if contains_hangul(title) {
        return VocalClass::VocalForeignOrHum;
    }
    if has_cjk_lyrics == Some(true) || contains_cjk(stripped_paren) {
        return VocalClass::VocalChinese;
    }
    if stripped_paren.chars().any(|c| c.is_ascii_alphabetic()) || has_cjk_lyrics == Some(false) {
        VocalClass::VocalForeignOrHum
    } else {
        VocalClass::VocalChinese
    }
}

fn classify_vocal_from_text(
    title: &str,
    rel_folders: &[String],
    has_lrc: bool,
    root_policy: LibraryRootPolicy,
) -> VocalClass {
    let t = taxonomy();
    let is_explicit_inst = t.inst_stem.is_match(title) && !title.contains("翻自") && !title.contains("同人");
    if is_explicit_inst {
        return VocalClass::Instrumental;
    }
    if t.hum_stem.is_match(title) {
        return VocalClass::VocalForeignOrHum;
    }
    let in_vocal_dir = rel_folders.iter().any(|f| t.vocal_dir.is_match(f));
    let is_song_like = in_vocal_dir
        || has_lrc
        || t.vocal_stem.is_match(title)
        || (root_policy == LibraryRootPolicy::HighlightAndManualOnly && !is_explicit_inst);
    if !is_song_like {
        return VocalClass::Instrumental;
    }
    classify_vocal_language(title, None)
}

fn classify_asset_kind(title: &str, rel_folders: &[String]) -> AssetKind {
    let t = taxonomy();
    // 任意祖先目录命中音效目录（排除综合顶层伞目录）时，绝对优先判定为 ExcludedSfx，
    // 彻底堵死 `音效库/古风/刀剑碰撞.mp3` 借子目录名绕过反音效防火墙。
    for folder in rel_folders {
        let is_mixed_umbrella = matches!(
            folder.trim(),
            "音乐音效" | "配乐音效" | "音乐与音效" | "配乐与音效" | "音频库"
        );
        if !is_mixed_umbrella && t.sfx_dir.is_match(folder) {
            return AssetKind::ExcludedSfx;
        }
    }
    if t.sfx_stem.is_match(title) {
        return AssetKind::ExcludedSfx;
    }
    AssetKind::Music
}

/// 用统一分类器与人声防火墙校验裸文件路径是否适合作为自动纯配乐候选。
pub(crate) fn is_safe_local_music_candidate(path: &Path) -> bool {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let mut rel_folders: Vec<String> = Vec::new();
    for anc in path.ancestors().skip(1).take(4) {
        if let Some(name) = anc.file_name().and_then(|s| s.to_str()) {
            rel_folders.push(name.to_string());
        }
    }
    if classify_asset_kind(stem, &rel_folders) != AssetKind::Music {
        return false;
    }
    let has_lrc = path.with_extension("lrc").is_file();
    classify_vocal_from_text(stem, &rel_folders, has_lrc, LibraryRootPolicy::AutoAndManual)
        == VocalClass::Instrumental
}

fn extract_tags(text: &str) -> (Vec<String>, Option<String>, Option<String>, Vec<String>, Option<String>, bool) {
    let t = taxonomy();
    let mut moods = Vec::new();
    for (id, rx) in &t.moods {
        if rx.is_match(text) {
            moods.push((*id).to_string());
        }
    }
    // 复合伞目录名“现代都市年代”同时含“现代都市”与“年代”：仅当曲名或子目录另含明确年代/民国/乡村特征时才归 period，
    // 否则让现代都市纯配乐正常归入 modern（修复 900+ 首都市配乐被误标为 period 的问题）。
    let period_text = text.replace("现代都市年代", "现代都市");
    let era = if t.era_guzhuang.is_match(text) {
        Some("guzhuang".to_string())
    } else if t.era_period.is_match(&period_text) {
        Some("period".to_string())
    } else if t.era_modern.is_match(text) {
        Some("modern".to_string())
    } else {
        None
    };
    let channel = if text.contains("女频") {
        Some("female".to_string())
    } else if text.contains("男频") {
        Some("male".to_string())
    } else {
        None
    };
    let mut instruments = Vec::new();
    for (name, rx) in &t.instruments {
        if rx.is_match(text) {
            instruments.push((*name).to_string());
        }
    }
    let intensity_bias = if t.high_int.is_match(text) {
        Some("high".to_string())
    } else if t.low_int.is_match(text) {
        Some("low".to_string())
    } else {
        None
    };
    let is_motif = t.motif_re.is_match(text);
    (moods, era, channel, instruments, intensity_bias, is_motif)
}

fn merge_tag_union(target: &mut SoundAssetEntry, other_text: &str) {
    let (m, era, ch, inst, intb, motif) = extract_tags(other_text);
    for id in m {
        if !target.mood_tags.contains(&id) {
            target.mood_tags.push(id);
        }
    }
    if target.era.is_none() {
        target.era = era;
    }
    if target.channel.is_none() {
        target.channel = ch;
    }
    for name in inst {
        if !target.instruments.contains(&name) {
            target.instruments.push(name);
        }
    }
    if target.intensity_bias.is_none() {
        target.intensity_bias = intb;
    }
    target.is_motif |= motif;
}

struct DiscoveredFile {
    canon_path: PathBuf,
    root_path: String,
    root_policy: LibraryRootPolicy,
    is_official: bool,
    is_managed_ai: bool,
    rel_folders: Vec<String>,
    stem: String,
    size_bytes: u64,
    mtime_ms: u64,
    has_lrc: bool,
}

fn walk_root(
    root: &Path,
    dir: &Path,
    root_policy: LibraryRootPolicy,
    is_official: bool,
    is_managed_ai: bool,
    out: &mut Vec<DiscoveredFile>,
    diag: &mut LibraryDiagnostics,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut children = Vec::new();
    let mut lrc_stems = HashSet::new();
    for entry in entries.flatten() {
        let p = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || name.starts_with('~') {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&p) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            diag.skipped_symlink_count += 1;
            continue;
        }
        if meta.is_file() {
            if p.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("lrc"))
            {
                if let Some(st) = p.file_stem().and_then(|s| s.to_str()) {
                    lrc_stems.insert(st.to_lowercase());
                }
            }
        }
        children.push((p, meta));
    }
    children.sort_by(|a, b| a.0.cmp(&b.0));

    let root_str = dunce::simplified(root).display().to_string();
    for (p, meta) in children {
        if meta.is_dir() {
            walk_root(root, &p, root_policy, is_official, is_managed_ai, out, diag);
            continue;
        }
        if !meta.is_file() || meta.len() == 0 {
            continue;
        }
        let ext = p
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();
        if ENCRYPTED_EXTS.contains(&ext.as_str()) {
            diag.unplayable_encrypted_count += 1;
            continue;
        }
        if ARCHIVE_EXTS.contains(&ext.as_str()) {
            diag.unextracted_archive_count += 1;
            continue;
        }
        if !AUDIO_EXTS.contains(&ext.as_str()) {
            continue;
        }
        diag.scanned_files += 1;
        let rel = p.strip_prefix(root).unwrap_or(&p);
        let mut rel_folders: Vec<String> = Vec::new();
        if !is_official {
            if let Some(rn) = root.file_name().map(|s| s.to_string_lossy().into_owned()) {
                if !matches!(rn.as_str(), "sound-library" | "music-library") {
                    rel_folders.push(rn);
                }
            }
        }
        if let Some(par) = rel.parent() {
            rel_folders.extend(
                par.components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned()),
            );
        }
        let stem = p
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mtime_ms = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_millis() as u64);
        let has_lrc = lrc_stems.contains(&stem.to_lowercase());
        let canon = dunce::simplified(&p).to_path_buf();
        out.push(DiscoveredFile {
            canon_path: canon,
            root_path: root_str.clone(),
            root_policy,
            is_official,
            is_managed_ai,
            rel_folders,
            stem,
            size_bytes: meta.len(),
            mtime_ms,
            has_lrc,
        });
    }
}

pub fn discover_official_fallback_dirs(data_root: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let packs_dir = data_root.join("sound-packs");
    if packs_dir.is_dir() {
        dirs.push(packs_dir);
    }
    let legacy_dir = data_root.join("music-library");
    if legacy_dir.is_dir() {
        dirs.push(legacy_dir);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            for candidate in [
                parent.join("resources").join("starter-sound-pack"),
                parent.join("../Resources/starter-sound-pack"),
            ] {
                if candidate.is_dir() {
                    dirs.push(candidate);
                }
            }
        }
    }
    dirs
}

/// 进程内曲库索引互斥锁：严禁在持有该锁时执行 `walk_root` 或 FFmpeg 转码/解码子进程。
fn index_io_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// 将无锁阶段完成的 Stage-1 探测结果安全合并回磁盘索引（仅覆盖探测相关字段，避免 lost-update）。
pub fn persist_probed_entries_at(
    data_root: &Path,
    probed_entries: &[SoundAssetEntry],
) -> Result<(), EditorError> {
    if probed_entries.is_empty() {
        return Ok(());
    }
    let _guard = index_io_lock().lock().unwrap_or_else(|e| e.into_inner());
    let _file_guard=super::workspace::lock(&data_root.join("library-merge.lock"))?;
    let mut disk = raw_index_at(data_root);
    let mut changed = false;
    for upd in probed_entries {
        let pos = disk
            .entries
            .iter()
            .position(|e| e.bank_id == upd.bank_id && e.path == upd.path);
        let Some(pos) = pos else {
            continue;
        };
        let dst = &mut disk.entries[pos];
        if dst.size_bytes!=upd.size_bytes||dst.mtime_ms!=upd.mtime_ms||dst.user_removed ||
            (upd.probed&&(upd.probe_version!=CURRENT_PROBE_VERSION||upd.probe_size_bytes!=dst.size_bytes||upd.probe_mtime_ms!=dst.mtime_ms)){
            continue;
        }
        if !upd.online {
            if dst.online && !Path::new(&dst.path).is_file() {
                dst.online = false;
                changed = true;
            }
            continue;
        }
        // 节拍人工层可能已覆盖查询视图中的 BPM，不允许把视图或失效任务回灌到基础探测。
        if !upd.probed || (dst.probed&&dst.probe_version==CURRENT_PROBE_VERSION
            &&dst.probe_size_bytes==dst.size_bytes&&dst.probe_mtime_ms==dst.mtime_ms){continue;}
        let field_changed = dst.probed != upd.probed
            || dst.probe_version != upd.probe_version
            || dst.probe_size_bytes != upd.probe_size_bytes
            || dst.probe_mtime_ms != upd.probe_mtime_ms
            || dst.duration_ms != upd.duration_ms
            || dst.active_start_ms != upd.active_start_ms
            || dst.active_end_ms != upd.active_end_ms
            || dst.is_short_stinger != upd.is_short_stinger
            || dst.bpm != upd.bpm
            || dst.energy_mean != upd.energy_mean
            || dst.energy_peak != upd.energy_peak
            || dst.climax_ms != upd.climax_ms
            || dst.chorus_entry_ms != upd.chorus_entry_ms
            || dst.pre_chorus_ms != upd.pre_chorus_ms
            || dst.entries_ms != upd.entries_ms
            || dst.loop_start_ms != upd.loop_start_ms
            || dst.loop_end_ms != upd.loop_end_ms
            || dst.has_embedded_lyrics != upd.has_embedded_lyrics
            || dst.pcm_hash_prefix != upd.pcm_hash_prefix
            || dst.vocal_class != upd.vocal_class;
        if field_changed {
            dst.probed = upd.probed;
            dst.probe_version = upd.probe_version;
            dst.probe_size_bytes = upd.probe_size_bytes;
            dst.probe_mtime_ms = upd.probe_mtime_ms;
            dst.duration_ms = upd.duration_ms;
            dst.active_start_ms = upd.active_start_ms;
            dst.active_end_ms = upd.active_end_ms;
            dst.is_short_stinger = upd.is_short_stinger;
            dst.bpm = upd.bpm;
            dst.energy_mean = upd.energy_mean;
            dst.energy_peak = upd.energy_peak;
            dst.climax_ms = upd.climax_ms;
            dst.chorus_entry_ms = upd.chorus_entry_ms;
            dst.pre_chorus_ms = upd.pre_chorus_ms;
            dst.entries_ms = upd.entries_ms.clone();
            dst.loop_start_ms = upd.loop_start_ms;
            dst.loop_end_ms = upd.loop_end_ms;
            dst.has_embedded_lyrics = upd.has_embedded_lyrics;
            dst.pcm_hash_prefix = upd.pcm_hash_prefix.clone();
            dst.vocal_class = upd.vocal_class;
            changed = true;
        }
    }
    if changed {
        disk.updated_at = now_iso();
        save_index_at(data_root, &disk)?;
    }
    Ok(())
}

/// Stage-0 快速全库扫描：仅遍历目录与同大小分桶哈希去重，不解码音频，保持已有 `bank_id` 单调不漂移。
pub fn rescan_library_at(data_root: &Path) -> Result<SoundLibraryIndex, EditorError> {
    let started = std::time::Instant::now();
    let cfg = {
        let _cg = config_io_lock().lock().unwrap_or_else(|e| e.into_inner());
        load_config_at(data_root)
    };
    let cfg_enabled_roots: HashSet<String> = cfg
        .roots
        .iter()
        .filter(|r| r.enabled)
        .map(|r| r.path.clone())
        .collect();
    let mut diag = LibraryDiagnostics::default();

    let mut scan_roots: Vec<(PathBuf, LibraryRootPolicy, bool, bool)> = Vec::new();
    let managed = default_managed_library_dir(data_root);
    if managed.is_dir() {
        scan_roots.push((managed, LibraryRootPolicy::AutoAndManual, false, true));
    }
    let mut user_roots: Vec<(PathBuf, LibraryRootPolicy, bool, bool)> = Vec::new();
    for entry in &cfg.roots {
        if !entry.enabled {
            continue;
        }
        let p = PathBuf::from(&entry.path);
        if p.is_dir() {
            user_roots.push((p, entry.policy, false, false));
        } else {
            diag.offline_roots.push(entry.path.clone());
        }
    }
    user_roots.sort_by_key(|(p, _, _, _)| std::cmp::Reverse(p.components().count()));
    scan_roots.extend(user_roots);
    for off in discover_official_fallback_dirs(data_root) {
        if !scan_roots.iter().any(|(r, _, _, _)| r == &off) {
            scan_roots.push((off, LibraryRootPolicy::AutoAndManual, true, false));
        }
    }

    let mut discovered: Vec<DiscoveredFile> = Vec::new();
    for (root, policy, is_official, is_managed_ai) in &scan_roots {
        walk_root(
            root,
            root,
            *policy,
            *is_official,
            *is_managed_ai,
            &mut discovered,
            &mut diag,
        );
    }

    // 1. 预判资产类型并按字节大小分桶，仅对包含音乐候选且同字节数的文件做头中尾快速 SHA-256 去重
    let asset_kinds: Vec<AssetKind> = discovered
        .iter()
        .map(|df| classify_asset_kind(&df.stem, &df.rel_folders))
        .collect();
    let mut size_buckets: HashMap<u64, Vec<usize>> = HashMap::new();
    for (i, f) in discovered.iter().enumerate() {
        size_buckets.entry(f.size_bytes).or_default().push(i);
    }
    let music_dup_sizes: HashSet<u64> = size_buckets
        .iter()
        .filter(|(_, idxs)| idxs.len() > 1 && idxs.iter().any(|&i| asset_kinds[i] == AssetKind::Music))
        .map(|(&sz, _)| sz)
        .collect();

    // 保持旧条目的 bank_id 与已缓存声学探测结果，仅在合并与写盘阶段持有索引锁
    let _guard = index_io_lock().lock().unwrap_or_else(|e| e.into_inner());
    let _file_guard=super::workspace::lock(&data_root.join("library-merge.lock"))?;
    let mut prev_idx = raw_index_at(data_root);
    let mut by_path: HashMap<String, usize> = HashMap::with_capacity(prev_idx.entries.len());
    for (i, e) in prev_idx.entries.iter_mut().enumerate() {
        e.online = false;
        e.paired_bank_id = None;
        by_path.insert(e.path.clone(), i);
    }

    // hash_key -> canonical index in `prev_idx.entries`
    let mut dedup_primary: HashMap<String, usize> = HashMap::new();
    let mut seen_paths_this_scan: HashSet<String> = HashSet::new();
    let mut dir_members: HashMap<PathBuf, Vec<(usize, String, bool)>> = HashMap::new();

    for (i, df) in discovered.iter().enumerate() {
        let path_str = df.canon_path.display().to_string();
        if !seen_paths_this_scan.insert(path_str.clone()) {
            continue;
        }
        let asset_kind = asset_kinds[i];
        let fast_sig = if music_dup_sizes.contains(&df.size_bytes) {
            fast_file_fingerprint(&df.canon_path, df.size_bytes)
        } else {
            None
        };

        let tag_context = if asset_kind == AssetKind::Music {
            Some(format!("{} {}", df.rel_folders.join(" "), df.stem))
        } else {
            None
        };
        if let Some(sig) = &fast_sig {
            if let Some(&primary_idx) = dedup_primary.get(sig) {
                diag.deduped_copies += 1;
                let primary = &mut prev_idx.entries[primary_idx];
                if !primary.aliases.contains(&path_str) && primary.path != path_str {
                    primary.aliases.push(path_str);
                }
                // 跨目录标签并集：例如同时存在于《墨雨云间》和“女频紧张”时同时保留两套标签
                if let Some(ctx) = &tag_context {
                    merge_tag_union(primary, ctx);
                }
                // 严禁去重时把 ExcludedSfx 反向升级为 Music；相反，任一副本命中音效则保持 ExcludedSfx
                if asset_kind == AssetKind::ExcludedSfx {
                    primary.asset_kind = AssetKind::ExcludedSfx;
                }
                if df.root_policy == LibraryRootPolicy::HighlightAndManualOnly {
                    primary.root_policy = LibraryRootPolicy::HighlightAndManualOnly;
                }
                if asset_kind == AssetKind::Music && primary.vocal_class == VocalClass::Instrumental {
                    let alt_title = sanitize_display_title(&df.stem);
                    let alt_vocal = classify_vocal_from_text(
                        &alt_title,
                        &df.rel_folders,
                        df.has_lrc,
                        df.root_policy,
                    );
                    if alt_vocal != VocalClass::Instrumental {
                        primary.vocal_class = alt_vocal;
                    }
                }
                // 即使命中跨目录去重，也将该副本所在目录成员关系登记到配对表，防止“原唱+(伴奏)”配对断裂
                if asset_kind == AssetKind::Music {
                    let (base_key, is_inst_suffix) = normalize_pair_stem(&df.stem);
                    if let Some(parent) = df.canon_path.parent() {
                        dir_members
                            .entry(parent.to_path_buf())
                            .or_default()
                            .push((primary_idx, base_key, is_inst_suffix));
                    }
                }
                continue;
            }
        }

        if asset_kind == AssetKind::ExcludedSfx {
            diag.excluded_sfx_count += 1;
        }
        let title = sanitize_display_title(&df.stem);
        let vocal_class = if asset_kind == AssetKind::Music {
            classify_vocal_from_text(&title, &df.rel_folders, df.has_lrc, df.root_policy)
        } else {
            VocalClass::Instrumental
        };
        let (mood_tags, era, channel, instruments, intensity_bias, is_motif) =
            if let Some(ctx) = &tag_context {
                extract_tags(ctx)
            } else {
                (Vec::new(), None, None, Vec::new(), None, false)
            };

        let idx_pos = if let Some(&existing_idx) = by_path.get(&path_str) {
            let e = &mut prev_idx.entries[existing_idx];
            e.online = true;
            e.root_path = df.root_path.clone();
            e.root_policy = df.root_policy;
            e.title = title;
            e.aliases.clear();
            e.size_bytes = df.size_bytes;
            e.mtime_ms = df.mtime_ms;
            e.asset_kind = asset_kind;
            e.is_official_fallback = df.is_official;
            e.is_managed_ai = df.is_managed_ai;
            e.user_removed = false;
            // 若文件字节/mtime 变更或探测算法版本过旧，必须作废并清空全部旧声学字段
            let still_valid_probe = e.probed
                && e.probe_version == CURRENT_PROBE_VERSION
                && e.probe_size_bytes == df.size_bytes
                && e.probe_mtime_ms == df.mtime_ms;
            if !still_valid_probe {
                e.probed = false;
                e.probe_version = 0;
                e.probe_size_bytes = 0;
                e.probe_mtime_ms = 0;
                e.duration_ms = 0;
                e.active_start_ms = 0;
                e.active_end_ms = 0;
                e.bpm = None;
                e.energy_mean = 0.0;
                e.energy_peak = 0.0;
                e.climax_ms = 0;
                e.chorus_entry_ms = 0;
                e.pre_chorus_ms = 0;
                e.entries_ms.clear();
                e.loop_start_ms = 0;
                e.loop_end_ms = 0;
                e.has_embedded_lyrics = false;
                e.pcm_hash_prefix = None;
                e.is_short_stinger = false;
                e.vocal_class = vocal_class;
            } else if e.has_embedded_lyrics && vocal_class == VocalClass::Instrumental {
                e.vocal_class = classify_vocal_language(&e.title, None);
            } else {
                e.vocal_class = vocal_class;
            }
            e.mood_tags = mood_tags;
            e.era = era;
            e.channel = channel;
            e.instruments = instruments;
            e.intensity_bias = intensity_bias;
            e.is_motif = is_motif;
            existing_idx
        } else {
            let bank_id = prev_idx.entries.len();
            let entry = SoundAssetEntry {
                bank_id,
                path: path_str.clone(),
                root_path: df.root_path.clone(),
                root_policy: df.root_policy,
                title,
                aliases: Vec::new(),
                size_bytes: df.size_bytes,
                mtime_ms: df.mtime_ms,
                online: true,
                asset_kind,
                vocal_class,
                paired_bank_id: None,
                is_short_stinger: false,
                mood_tags,
                era,
                channel,
                instruments,
                intensity_bias,
                is_motif,
                is_official_fallback: df.is_official,
                is_managed_ai: df.is_managed_ai,
                user_removed: false,
                probed: false,
                probe_version: 0,
                probe_size_bytes: 0,
                probe_mtime_ms: 0,
                duration_ms: 0,
                active_start_ms: 0,
                active_end_ms: 0,
                bpm: None,
                energy_mean: 0.0,
                energy_peak: 0.0,
                climax_ms: 0,
                chorus_entry_ms: 0,
                pre_chorus_ms: 0,
                entries_ms: Vec::new(),
                loop_start_ms: 0,
                loop_end_ms: 0,
                has_embedded_lyrics: false,
                pcm_hash_prefix: None,
            };
            by_path.insert(path_str.clone(), bank_id);
            prev_idx.entries.push(entry);
            bank_id
        };

        if let Some(sig) = fast_sig {
            dedup_primary.insert(sig, idx_pos);
        }
        if asset_kind == AssetKind::Music {
            let (base_key, is_inst_suffix) = normalize_pair_stem(&df.stem);
            if let Some(parent) = df.canon_path.parent() {
                dir_members
                    .entry(parent.to_path_buf())
                    .or_default()
                    .push((idx_pos, base_key, is_inst_suffix));
            }
        }
        let _ = i;
    }

    // 2. 同目录“X + X (伴奏)”多格式成对绑定，确保原版（mp3/flac 等全部格式）均标记为人声
    for (_dir, items) in dir_members {
        let mut by_base: HashMap<String, (Vec<usize>, Vec<usize>)> = HashMap::new();
        for (entry_idx, base_key, is_inst) in items {
            let slot = by_base.entry(base_key).or_default();
            if is_inst {
                if !slot.1.contains(&entry_idx) {
                    slot.1.push(entry_idx);
                }
            } else if !slot.0.contains(&entry_idx) {
                slot.0.push(entry_idx);
            }
        }
        for (_base, (vocals, insts)) in by_base {
            let (Some(&first_v), Some(&first_i)) = (vocals.first(), insts.first()) else {
                continue;
            };
            let v_bank = prev_idx.entries[first_v].bank_id;
            let i_bank = prev_idx.entries[first_i].bank_id;
            for &ii in &insts {
                if vocals.contains(&ii) {
                    continue;
                }
                prev_idx.entries[ii].vocal_class = VocalClass::Instrumental;
                prev_idx.entries[ii].paired_bank_id = Some(v_bank);
            }
            for &vi in &vocals {
                if vi == first_i {
                    continue;
                }
                let v_title = prev_idx.entries[vi].title.clone();
                prev_idx.entries[vi].vocal_class = classify_vocal_language(&v_title, None);
                prev_idx.entries[vi].paired_bank_id = Some(i_bank);
            }
        }
    }
    // 复核并发移除的根目录，防止已移除目录在 rescan 写回前复活
    let live_cfg = {
        let _cg = config_io_lock().lock().unwrap_or_else(|e| e.into_inner());
        load_config_at(data_root)
    };
    let live_enabled: HashSet<String> = live_cfg
        .roots
        .iter()
        .filter(|r| r.enabled)
        .map(|r| r.path.clone())
        .collect();
    if live_enabled != cfg_enabled_roots {
        for e in &mut prev_idx.entries {
            if !e.is_managed_ai && !e.is_official_fallback && !live_enabled.contains(&e.root_path) {
                e.online = false;
            }
        }
    }

    diag.scan_duration_ms = started.elapsed().as_millis() as u64;
    prev_idx.schema_version = INDEX_SCHEMA_VERSION;
    prev_idx.updated_at = now_iso();
    prev_idx.diagnostics = diag;
    save_index_at(data_root, &prev_idx)?;
    for e in &mut prev_idx.entries{super::library_tags::hydrate(data_root,e);}
    Ok(prev_idx)
}

pub fn add_root_at(
    data_root: &Path,
    raw_path: &str,
    policy: LibraryRootPolicy,
    label: Option<&str>,
) -> Result<(SoundLibraryConfig, SoundLibraryIndex), EditorError> {
    let valid = validate_library_root(raw_path, data_root)?;
    let path_str = valid.display().to_string();
    {
        let _cg = config_io_lock().lock().unwrap_or_else(|e| e.into_inner());
        let mut cfg = load_config_at(data_root);
        let default_label = valid
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| path_str.clone());
        if let Some(existing) = cfg.roots.iter_mut().find(|r| r.path == path_str) {
            existing.enabled = true;
            existing.policy = policy;
            if let Some(l) = label.filter(|s| !s.trim().is_empty()) {
                existing.label = l.trim().to_string();
            }
        } else {
            cfg.roots.push(LibraryRootEntry {
                path: path_str,
                enabled: true,
                policy,
                label: label
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&default_label)
                    .to_string(),
            });
        }
        save_config_at(data_root, &cfg)?;
    }
    let idx = rescan_library_at(data_root)?;
    let cfg = load_config_at(data_root);
    Ok((cfg, idx))
}

pub fn remove_root_at(
    data_root: &Path,
    raw_path: &str,
) -> Result<(SoundLibraryConfig, SoundLibraryIndex), EditorError> {
    let target = dunce::simplified(Path::new(raw_path.trim())).display().to_string();
    {
        let _cg = config_io_lock().lock().unwrap_or_else(|e| e.into_inner());
        let mut cfg = load_config_at(data_root);
        cfg.roots.retain(|r| r.path != target && r.path != raw_path.trim());
        save_config_at(data_root, &cfg)?;
    }
    let idx = rescan_library_at(data_root)?;
    let cfg = load_config_at(data_root);
    Ok((cfg, idx))
}

pub fn set_root_state_at(
    data_root: &Path,
    raw_path: &str,
    enabled: Option<bool>,
    policy: Option<LibraryRootPolicy>,
) -> Result<(SoundLibraryConfig, SoundLibraryIndex), EditorError> {
    let target = dunce::simplified(Path::new(raw_path.trim())).display().to_string();
    {
        let _cg = config_io_lock().lock().unwrap_or_else(|e| e.into_inner());
        let mut cfg = load_config_at(data_root);
        let root = cfg
            .roots
            .iter_mut()
            .find(|r| r.path == target || r.path == raw_path.trim())
            .ok_or_else(|| EditorError::not_found("未找到指定的已挂载音库目录"))?;
        if let Some(en) = enabled {
            root.enabled = en;
        }
        if let Some(pol) = policy {
            root.policy = pol;
        }
        save_config_at(data_root, &cfg)?;
    }
    let idx = rescan_library_at(data_root)?;
    let cfg = load_config_at(data_root);
    Ok((cfg, idx))
}

pub(super) fn probe_duration_and_lyrics(tools: &FfmpegTools, path: &Path) -> Option<(u64, bool)> {
    let out = make_command(&tools.ffprobe_bin)
        .args([
            "-v",
            "error",
            "-protocol_whitelist",
            "file,pipe",
            "-show_entries",
            "format=duration:format_tags:stream_tags",
            "-of",
            "json",
        ])
        .arg(dunce::simplified(path))
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let val: Value = serde_json::from_slice(&out.stdout).ok()?;
    let dur_s: f64 = val["format"]["duration"]
        .as_str()
        .and_then(|s| s.parse().ok())
        .or_else(|| val["format"]["duration"].as_f64())?;
    if !dur_s.is_finite() || dur_s <= 0.1 {
        return None;
    }
    let lyric_lang_flag = |obj: &Value| -> Option<bool> {
        let map = obj.as_object()?;
        for (k, v) in map {
            let kl = k.to_lowercase();
            if kl.contains("lyrics") || kl.contains("uslt") || kl.contains("歌词") {
                if let Some(txt) = v.as_str().filter(|s| s.trim().len() >= 12) {
                    return Some(contains_cjk(txt));
                }
            }
        }
        None
    };
    let mut lyric_cjk = lyric_lang_flag(&val["format"]["tags"]);
    if lyric_cjk.is_none() {
        if let Some(streams) = val["streams"].as_array() {
            for st in streams {
                if let Some(flag) = lyric_lang_flag(&st["tags"]) {
                    lyric_cjk = Some(flag);
                    break;
                }
            }
        }
    }
    let has_lyrics = lyric_cjk.is_some();
    Some(((dur_s * 1000.0).round() as u64, has_lyrics))
}

/// 500–3200 Hz 语音频带归一化能量（每 250ms 一格），用于定位歌曲副歌人声爆发锚点。
fn compute_vocal_band_250ms(pcm_16k: &[i16]) -> Vec<f64> {
    const HOP: usize = 4000; // 250ms @ 16kHz
    const FFT_N: usize = 512; // df = 31.25 Hz -> 500..3200 Hz ≈ bins 16..=102
    let mut planner = FftPlanner::<f32>::new();
    let fft = planner.plan_fft_forward(FFT_N);
    let mut buf = vec![Complex::new(0.0f32, 0.0f32); FFT_N];
    let window: Vec<f32> = (0..FFT_N)
        .map(|i| 0.5 - 0.5 * (2.0 * std::f32::consts::PI * i as f32 / FFT_N as f32).cos())
        .collect();
    let mut out = Vec::new();
    for chunk in pcm_16k.chunks(HOP) {
        if chunk.len() < FFT_N {
            out.push(0.0);
            continue;
        }
        // 取每 250ms 中间的 512 点短帧计算人声共振峰能量，保持高速且低内存
        let start = (chunk.len() - FFT_N) / 2;
        for i in 0..FFT_N {
            buf[i] = Complex::new((chunk[start + i] as f32 / 32768.0) * window[i], 0.0);
        }
        fft.process(&mut buf);
        let energy: f64 = buf[16..=102]
            .iter()
            .map(|c| (c.re as f64).powi(2) + (c.im as f64).powi(2))
            .sum();
        out.push((energy / 87.0).sqrt());
    }
    out
}

/// 在粗粒度 250ms `active_start_ms` 基础上做 20ms 精确定位，剥离 MP3 首部 60–240ms 死静音，
/// 避免短淡入前半程浪费在数字静音上导致真实起音处发生硬切跳变（`MUSIC_HARD_JUMP`）。
pub(crate) fn refine_active_start_20ms(
    pcm_16k: &[i16],
    coarse_start_ms: u64,
    peak_db: f64,
    max_start_ms: u64,
) -> u64 {
    const HOP: usize = 320; // 20ms @ 16kHz
    if pcm_16k.len() < HOP {
        return coarse_start_ms.min(max_start_ms);
    }
    let gate_db = (peak_db - 28.0).max(-48.0);
    let start_frame = (coarse_start_ms as usize) / 20;
    let end_frame = ((coarse_start_ms.saturating_add(260) as usize) / 20)
        .min(pcm_16k.len() / HOP);
    for f in start_frame..end_frame {
        let slice = &pcm_16k[f * HOP..(f + 1) * HOP];
        let mean_sq: f64 = slice
            .iter()
            .map(|&s| {
                let x = s as f64 / 32768.0;
                x * x
            })
            .sum::<f64>()
            / HOP as f64;
        let db = 10.0 * mean_sq.max(1e-12).log10();
        if db >= gate_db {
            return ((f as u64) * 20).min(max_start_ms);
        }
    }
    coarse_start_ms.min(max_start_ms)
}

/// Stage-1 按需懒解码单个条目：10ms 起音剥离、`<15s` 短过门剔除、副歌高潮锚点及 PCM 指纹。
pub fn probe_entry_in_place(tools: &FfmpegTools, entry: &mut SoundAssetEntry) -> bool {
    let p = Path::new(&entry.path);
    if !p.is_file() {
        entry.online = false;
        return false;
    }
    let Ok(meta) = fs::metadata(p) else {
        entry.online = false;
        return false;
    };
    let size = meta.len();
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as u64);
    if entry.probed
        && entry.probe_version == CURRENT_PROBE_VERSION
        && entry.probe_size_bytes == size
        && entry.probe_mtime_ms == mtime
    {
        return true;
    }

    let Some((dur_ms, has_lyrics)) = probe_duration_and_lyrics(tools, p) else {
        return false;
    };
    let decode_ms = dur_ms.min(PROBE_DECODE_MAX_MS);
    let pcm = decode_clip_pcm_16k(tools, p, 0, decode_ms);
    if pcm.len() < 1600 {
        return false;
    }

    let onsets = detect_pcm_onsets(&pcm, 16000);
    let bpm = fit_comb_tempo_candidates(&onsets, 56.0, 178.0, 1)
        .first()
        .filter(|c| c.confidence >= 0.15)
        .map(|c| c.bpm);

    let bins = compute_k_weighted_energy_bins_250ms(&pcm, 0, 1.0);
    // 与 story_music::inspect_track 一致的 250ms K-weighted 响度门限 `(peak_db - 24).max(-45)`
    let peak_db = bins
        .iter()
        .map(|&(_, db)| db)
        .fold(-96.0_f64, f64::max);
    let gate_db = (peak_db - 24.0).max(-45.0);
    let first_bin = bins.iter().position(|&(_, db)| db >= gate_db).unwrap_or(0);
    let last_bin = bins
        .iter()
        .rposition(|&(_, db)| db >= gate_db)
        .unwrap_or(bins.len().saturating_sub(1));
    let coarse_start_ms = (first_bin as u64 * 250).min(dur_ms.saturating_sub(100));
    let active_start_ms =
        refine_active_start_20ms(&pcm, coarse_start_ms, peak_db, dur_ms.saturating_sub(100));
    let active_end_ms = if dur_ms > PROBE_DECODE_MAX_MS {
        dur_ms.saturating_sub(100)
    } else {
        (((last_bin as u64) + 1) * 250).min(dur_ms)
    };
    let active_len_ms = active_end_ms.saturating_sub(active_start_ms);
    let is_short_stinger = active_len_ms < MIN_AUTO_MUSIC_DURATION_MS;

    let energy: Vec<f64> = bins
        .into_iter()
        .map(|(_, db)| ((db + 45.0) / 36.0).clamp(0.0, 1.0))
        .collect();
    let energy_mean = if energy.is_empty() {
        0.5
    } else {
        energy.iter().sum::<f64>() / energy.len() as f64
    };
    let energy_peak = energy.iter().copied().fold(0.0_f64, f64::max);

    // 4 秒（16 格）滑窗高潮 + 500–3200Hz 人声共振峰跃升定位副歌入口 `chorus_entry_ms`
    let vocal_band = compute_vocal_band_250ms(&pcm);
    let v_max = vocal_band.iter().copied().fold(1e-6_f64, f64::max);
    let win = 16usize.min(energy.len().max(1));
    let min_chorus_bin = (8_000 / 250usize).min(energy.len().saturating_sub(win));
    let mut best_climax_idx = 0usize;
    let mut best_climax_val = -1.0_f64;
    let mut best_chorus_idx = min_chorus_bin;
    let mut best_chorus_val = -1.0_f64;
    for i in 0..=energy.len().saturating_sub(win) {
        let e_avg = energy[i..i + win].iter().sum::<f64>() / win as f64;
        if e_avg > best_climax_val {
            best_climax_val = e_avg;
            best_climax_idx = i;
        }
        if i >= min_chorus_bin && i + win <= vocal_band.len() {
            let v_avg = vocal_band[i..i + win].iter().sum::<f64>() / (win as f64 * v_max);
            let prev_lo = i.saturating_sub(8);
            let prev_e = if i > prev_lo {
                energy[prev_lo..i].iter().sum::<f64>() / (i - prev_lo) as f64
            } else {
                e_avg
            };
            let rise = (e_avg - prev_e).max(0.0);
            let chorus_score = e_avg * 0.55 + v_avg * 0.35 + rise * 0.45;
            if chorus_score > best_chorus_val {
                best_chorus_val = chorus_score;
                best_chorus_idx = i;
            }
        }
    }
    let climax_ms = (best_climax_idx as u64 * 250).max(active_start_ms).min(dur_ms);
    let chorus_entry_ms = if dur_ms > 20_000 {
        (best_chorus_idx as u64 * 250).max(active_start_ms).min(dur_ms.saturating_sub(3_000))
    } else {
        active_start_ms
    };
    let beat_ms = bpm.map(|b| (60_000.0 / b).round() as u64).unwrap_or(500).max(250);
    let bar_ms = beat_ms * 4;
    let pre_chorus_ms = chorus_entry_ms.saturating_sub(bar_ms).max(active_start_ms);

    // 提取最多 12 个强拍前小低谷作为自然乐句入点（4 格窗口差并按时间升序排列）
    let mut entries_ms = vec![active_start_ms];
    if energy.len() >= 20 {
        let mut jumps: Vec<(usize, f64)> = (4..energy.len().saturating_sub(4))
            .map(|i| {
                let prev_avg = energy[i - 4..i].iter().sum::<f64>() / 4.0;
                let next_avg = energy[i..i + 4].iter().sum::<f64>() / 4.0;
                (i, next_avg - prev_avg)
            })
            .filter(|(_, d)| *d > 0.08)
            .collect();
        jumps.sort_by(|a, b| b.1.total_cmp(&a.1));
        for (idx, _) in jumps.into_iter().take(24) {
            let dip_i = idx.saturating_sub(1);
            let t_ms = (dip_i as u64 * 250).max(active_start_ms);
            if t_ms + 3_000 < active_end_ms
                && entries_ms.iter().all(|&e| e.abs_diff(t_ms) >= 3_000)
            {
                entries_ms.push(t_ms);
                if entries_ms.len() >= 12 {
                    break;
                }
            }
        }
        entries_ms.sort_unstable();
    }

    let loop_start_ms = if dur_ms > bar_ms * 3 {
        bar_ms.min(dur_ms / 6).max(active_start_ms)
    } else {
        active_start_ms
    };
    let usable_bars = active_end_ms.saturating_sub(loop_start_ms + beat_ms) / bar_ms.max(1);
    let loop_end_ms = if usable_bars >= 2 {
        (loop_start_ms + usable_bars * bar_ms).min(active_end_ms)
    } else {
        active_end_ms.saturating_sub(250).max(loop_start_ms + 500).min(dur_ms)
    };

    // 前 22s 活跃区 PCM 内容指纹，用于跨格式（如 mp3 vs flac）去重
    let mut hasher = Sha256::new();
    let sample_limit = (22 * 16_000usize).min(pcm.len());
    for &s in &pcm[..sample_limit] {
        hasher.update(s.to_le_bytes());
    }
    let pcm_hash_prefix = hex::encode(&hasher.finalize()[..8]);

    entry.probed = true;
    entry.probe_version = CURRENT_PROBE_VERSION;
    entry.probe_size_bytes = size;
    entry.probe_mtime_ms = mtime;
    entry.duration_ms = dur_ms;
    entry.active_start_ms = active_start_ms;
    entry.active_end_ms = active_end_ms;
    entry.is_short_stinger = is_short_stinger;
    entry.bpm = bpm;
    entry.energy_mean = (energy_mean * 1000.0).round() / 1000.0;
    entry.energy_peak = (energy_peak * 1000.0).round() / 1000.0;
    entry.climax_ms = climax_ms;
    entry.chorus_entry_ms = chorus_entry_ms;
    entry.pre_chorus_ms = pre_chorus_ms;
    entry.entries_ms = entries_ms;
    entry.loop_start_ms = loop_start_ms;
    entry.loop_end_ms = loop_end_ms;
    entry.has_embedded_lyrics = has_lyrics;
    entry.pcm_hash_prefix = Some(pcm_hash_prefix);

    if has_lyrics && entry.vocal_class == VocalClass::Instrumental {
        entry.vocal_class = classify_vocal_language(&entry.title, None);
    }
    true
}

pub fn parse_negative_terms(style: &str, query: &str) -> (String, HashSet<String>) {
    let t = taxonomy();
    let combined = format!("{style} {query}");
    let mut veto_words = HashSet::new();
    let mut cleaned = combined.clone();
    for cap in t.neg_re.captures_iter(&combined) {
        if let Some(m) = cap.get(1) {
            let w = m.as_str().trim().to_lowercase();
            if !w.is_empty() {
                veto_words.insert(w);
            }
        }
        if let Some(full) = cap.get(0) {
            cleaned = cleaned.replace(full.as_str(), " ");
        }
    }
    (cleaned, veto_words)
}

fn entry_matches_veto(entry: &SoundAssetEntry, veto_words: &HashSet<String>) -> bool {
    if veto_words.is_empty() {
        return false;
    }
    let hay = format!(
        "{} {} {} {} {}",
        entry.title,
        entry.path,
        entry.mood_tags.join(" "),
        entry.instruments.join(" "),
        entry.vocal_class.as_str()
    )
    .to_lowercase();
    for w in veto_words {
        if w == "人声" || w == "唱歌" || w == "歌曲" {
            if entry.vocal_class.is_vocal() {
                return true;
            }
        }
        if hay.contains(w) {
            return true;
        }
    }
    false
}

pub struct SearchRequest<'a> {
    pub query: &'a str,
    pub style: &'a str,
    pub mood_filter: Option<&'a str>,
    pub vocal_filter: Option<&'a str>, // "all" | "instrumental" | "vocal" | "vocal_chinese" | "vocal_foreign"
    pub era_hint: Option<&'a str>,
    pub limit: usize,
    pub include_highlight_only_roots: bool,
}

/// 在万级本地库中先内存粗排、再按需懒解码 top 候选并做 PCM 指纹去重。
pub fn search_music_library_at(
    data_root: &Path,
    tools: Option<&FfmpegTools>,
    req: &SearchRequest<'_>,
) -> Result<Vec<SoundAssetEntry>, EditorError> {
    let mut idx = load_index_at(data_root);
    if idx.entries.is_empty() {
        return Ok(Vec::new());
    }
    let (pos_text, veto_words) = parse_negative_terms(req.style, req.query);
    let (req_moods, req_era, _, req_inst, _, _) = extract_tags(&pos_text);
    let target_era = req.era_hint.filter(|s| !s.is_empty()).or(req_era.as_deref());
    let query_tokens: Vec<String> = req
        .query
        .split(|c: char| c.is_whitespace() || matches!(c, '，' | ',' | '、' | ';' | '；' | '/' | '|'))
        .map(|s| s.trim().to_lowercase())
        .filter(|s| s.len() >= 2 && !veto_words.contains(s))
        .collect();

    // 银行编号精准直查
    let trimmed_q = req.query.trim();
    if let Some(num_str) = trimmed_q
        .strip_prefix('#')
        .or_else(|| trimmed_q.strip_prefix("bank:"))
        .or_else(|| trimmed_q.strip_prefix("编号:"))
        .or_else(|| trimmed_q.strip_prefix("编号："))
        .or(if !trimmed_q.is_empty() && trimmed_q.bytes().all(|b| b.is_ascii_digit()) {
            Some(trimmed_q)
        } else {
            None
        })
    {
        if let Ok(bid) = num_str.trim().parse::<usize>() {
            if let Some(pos) = idx.entries.iter().position(|e| e.bank_id == bid && e.online && e.asset_kind == AssetKind::Music) {
                if let Some(ff) = tools {
                    let was_probed = idx.entries[pos].probed;
                    let old_size = idx.entries[pos].probe_size_bytes;
                    let old_mtime = idx.entries[pos].probe_mtime_ms;
                    let old_online = idx.entries[pos].online;
                    let ok = probe_entry_in_place(ff, &mut idx.entries[pos]);
                    if (ok
                        && (!was_probed
                            || idx.entries[pos].probe_size_bytes != old_size
                            || idx.entries[pos].probe_mtime_ms != old_mtime))
                        || idx.entries[pos].online != old_online
                    {
                        let _ = persist_probed_entries_at(data_root, &[idx.entries[pos].clone()]);
                    }
                }
                return Ok(vec![idx.entries[pos].clone()]);
            }
            return Ok(Vec::new());
        }
    }

    let tense_set = ["suspense", "vigilance", "standoff", "chase", "ambush"];
    let light_set = ["lively", "quiet", "daily"];
    let focused_tense = req_moods.iter().any(|m| tense_set.contains(&m.as_str()));
    let focused_light = req_moods.iter().any(|m| light_set.contains(&m.as_str()));

    let mut scored: Vec<(f64, usize)> = Vec::new();
    for (pos, e) in idx.entries.iter().enumerate() {
        if !e.online || e.asset_kind != AssetKind::Music || e.is_short_stinger {
            continue;
        }
        if !req.include_highlight_only_roots
            && e.root_policy == LibraryRootPolicy::HighlightAndManualOnly
            && req.vocal_filter != Some("vocal")
            && req.vocal_filter != Some("vocal_chinese")
            && req.vocal_filter != Some("vocal_foreign")
        {
            // 除非显式搜索歌曲，否则将仅高光/手动目录排除在常规检索之外
            continue;
        }
        if let Some(vf) = req.vocal_filter {
            match vf {
                "instrumental" if e.vocal_class != VocalClass::Instrumental => continue,
                "vocal" if !e.vocal_class.is_vocal() => continue,
                "vocal_chinese" if e.vocal_class != VocalClass::VocalChinese => continue,
                "vocal_foreign" if e.vocal_class != VocalClass::VocalForeignOrHum => continue,
                _ => {}
            }
        }
        if let Some(mf) = req.mood_filter.filter(|s| !s.is_empty() && *s != "all") {
            if !e.mood_tags.iter().any(|m| m == mf) {
                continue;
            }
        }
        if entry_matches_veto(e, &veto_words) {
            continue;
        }

        let low_title = e.title.to_lowercase();
        let low_path = e.path.to_lowercase();
        let named_hits = query_tokens
            .iter()
            .filter(|tok| low_title.contains(tok.as_str()) || low_path.contains(tok.as_str()))
            .count();
        let mood_hits = req_moods
            .iter()
            .filter(|m| e.mood_tags.contains(*m))
            .count();
        let inst_hits = req_inst
            .iter()
            .filter(|ins| e.instruments.contains(*ins))
            .count();
        if !query_tokens.is_empty() && named_hits == 0 && mood_hits == 0 && inst_hits == 0 {
            continue;
        }

        let mut score = if e.is_official_fallback { -2.5 } else { 0.0 };
        score += named_hits as f64 * 24.0;
        score += mood_hits as f64 * 10.0;
        score += inst_hits as f64 * 8.0;
        if let Some(era) = target_era {
            if e.era.as_deref() == Some(era) {
                score += 7.0;
            } else if e.era.is_some() {
                score -= 6.0;
            }
        }
        if focused_tense && !focused_light && e.mood_tags.iter().any(|m| m == "lively") {
            score -= 17.0;
        } else if focused_light && !focused_tense && e.mood_tags.iter().any(|m| m == "ambush" || m == "suspense") {
            score -= 17.0;
        }
        if e.paired_bank_id.is_some() && e.vocal_class == VocalClass::Instrumental {
            score += 2.0;
        }
        if !e.mood_tags.is_empty() {
            score += 2.0;
        }
        scored.push((score, pos));
    }

    scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

    // 同目录多样性衰减
    let mut dir_counts: HashMap<String, usize> = HashMap::new();
    let mut reranked: Vec<(f64, usize)> = scored
        .into_iter()
        .take(req.limit.saturating_mul(6).max(60))
        .map(|(s, pos)| {
            let parent = Path::new(&idx.entries[pos].path)
                .parent()
                .map(|p| p.display().to_string())
                .unwrap_or_default();
            let c = *dir_counts.get(&parent).unwrap_or(&0);
            dir_counts.insert(parent, c + 1);
            (s - (c as f64 * 1.5).min(10.0), pos)
        })
        .collect();
    reranked.sort_by(|a, b| b.0.total_cmp(&a.0));

    let mut probed_updates: Vec<SoundAssetEntry> = Vec::new();
    let mut seen_pcm: HashSet<String> = HashSet::new();
    let mut out = Vec::with_capacity(req.limit);
    for (_, pos) in reranked {
        if out.len() >= req.limit {
            break;
        }
        if let Some(ff) = tools {
            let was_probed = idx.entries[pos].probed;
            let old_size = idx.entries[pos].probe_size_bytes;
            let old_mtime = idx.entries[pos].probe_mtime_ms;
            let old_online = idx.entries[pos].online;
            let ok = probe_entry_in_place(ff, &mut idx.entries[pos]);
            if (ok
                && (!was_probed
                    || idx.entries[pos].probe_size_bytes != old_size
                    || idx.entries[pos].probe_mtime_ms != old_mtime))
                || idx.entries[pos].online != old_online
            {
                probed_updates.push(idx.entries[pos].clone());
            }
            if !ok || idx.entries[pos].is_short_stinger {
                continue;
            }
            if req.vocal_filter == Some("instrumental") && idx.entries[pos].vocal_class.is_vocal() {
                continue;
            }
            if let Some(ref h) = idx.entries[pos].pcm_hash_prefix {
                if !seen_pcm.insert(h.clone()) {
                    continue;
                }
            }
        }
        out.push(idx.entries[pos].clone());
    }
    if !probed_updates.is_empty() {
        let _ = persist_probed_entries_at(data_root, &probed_updates);
    }
    Ok(out)
}

fn is_incompatible_for_era(entry: &SoundAssetEntry, era_hint: Option<&str>) -> bool {
    let Some(req) = era_hint else {
        return false;
    };
    if entry.era.is_some() && entry.era.as_deref() != Some(req) {
        return true;
    }
    match req {
        "guzhuang" => {
            if entry.instruments.iter().any(|i| i == "电子" || i == "爵士") {
                return true;
            }
            let low = entry.title.to_lowercase();
            [
                "electronic", "edm", "synth", "dubstep", "techno", "cyber", "hiphop", "hip-hop",
                "竞赛", "激烈竞争", "电竞", "体育", "广告", "宣传片", "赛博", "电音",
            ]
            .iter()
            .any(|kw| low.contains(kw))
        }
        "period" => entry.instruments.iter().any(|i| i == "电子"),
        _ => false,
    }
}

/// 为整集自动配乐精准预筛最多 `max_candidates` 首多元候选（含强时代隔离、跨集冷却轮换、探测淘汰实时补位与人声复检）。
pub fn select_pool_for_episode_at(
    data_root: &Path,
    tools: &FfmpegTools,
    needed_profiles: &[&str],
    era_hint: Option<&str>,
    include_vocals: bool,
    max_candidates: usize,
) -> Vec<SoundAssetEntry> {
    select_pool_for_episode_at_with_context(
        data_root,
        tools,
        needed_profiles,
        era_hint,
        include_vocals,
        max_candidates,
        0,
        &HashSet::new(),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn select_pool_for_episode_at_with_context(
    data_root: &Path,
    tools: &FfmpegTools,
    needed_profiles: &[&str],
    era_hint: Option<&str>,
    include_vocals: bool,
    max_candidates: usize,
    rotation_seed: u64,
    cooldown_paths: &HashSet<String>,
) -> Vec<SoundAssetEntry> {
    let mut idx = load_index_at(data_root);
    if idx.entries.is_empty() {
        return Vec::new();
    }
    let profiles: Vec<&str> = if needed_profiles.is_empty() {
        vec!["suspense", "standoff", "reversal", "chase", "lament", "quiet", "lively"]
    } else {
        needed_profiles.to_vec()
    };
    let cap = max_candidates.clamp(6, 48);
    let inst_cap = if include_vocals { cap.saturating_sub(8).max(8) } else { cap };
    let mut picked_positions: BTreeSet<usize> = BTreeSet::new();
    let mut seen_pcm: HashSet<String> = HashSet::new();
    let mut probed_updates: Vec<SoundAssetEntry> = Vec::new();
    let mut folder_used: HashMap<String, usize> = HashMap::new();
    let mut result: Vec<SoundAssetEntry> = Vec::with_capacity(cap);

    let tie_hash = |bank_id: usize| -> u64 {
        let h = Sha256::digest(format!("{rotation_seed}:{bank_id}").as_bytes());
        u64::from_le_bytes([h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]])
    };
    let era_score = |e: &SoundAssetEntry| -> f64 {
        let Some(req) = era_hint else {
            return 0.0;
        };
        if e.era.as_deref() == Some(req) {
            6.0
        } else if e.era.is_some() {
            // 严禁跨时代串曲（如古装宫廷 OST 灌入现代科幻/公路剧）
            -12.0
        } else {
            0.0
        }
    };
    let dur_score = |e: &SoundAssetEntry| -> f64 {
        if !e.probed || e.duration_ms == 0 {
            0.0
        } else if e.duration_ms >= 48_000 {
            3.5
        } else if e.duration_ms < 30_000 {
            -4.0
        } else {
            0.0
        }
    };
    let try_probe_and_accept = |pos: usize,
                                require_instrumental: bool,
                                idx: &mut SoundLibraryIndex,
                                probed_updates: &mut Vec<SoundAssetEntry>,
                                seen_pcm: &mut HashSet<String>|
     -> bool {
        let was_probed = idx.entries[pos].probed;
        let old_ver = idx.entries[pos].probe_version;
        let old_size = idx.entries[pos].probe_size_bytes;
        let old_mtime = idx.entries[pos].probe_mtime_ms;
        let old_online = idx.entries[pos].online;
        let ok = probe_entry_in_place(tools, &mut idx.entries[pos]);
        if (ok
            && (!was_probed
                || idx.entries[pos].probe_version != old_ver
                || idx.entries[pos].probe_size_bytes != old_size
                || idx.entries[pos].probe_mtime_ms != old_mtime))
            || idx.entries[pos].online != old_online
        {
            probed_updates.push(idx.entries[pos].clone());
        }
        if !ok || idx.entries[pos].is_short_stinger || idx.entries[pos].asset_kind != AssetKind::Music {
            return false;
        }
        if require_instrumental
            && (idx.entries[pos].vocal_class.is_vocal() || idx.entries[pos].has_embedded_lyrics)
        {
            return false;
        }
        if let Some(ref h) = idx.entries[pos].pcm_hash_prefix {
            if !seen_pcm.insert(h.clone()) {
                return false;
            }
        }
        true
    };

    // 1. 每个剧情情绪预建排序队列，按轮询（round-robin）配额边探测边补位，杜绝情绪饿死与人声漏入
    let mut mood_queues: Vec<Vec<usize>> = profiles
        .iter()
        .map(|prof| {
            let mut cands: Vec<(f64, u64, usize)> = idx
                .entries
                .iter()
                .enumerate()
                .filter(|(_, e)| {
                    e.online
                        && e.asset_kind == AssetKind::Music
                        && !e.is_short_stinger
                        && e.vocal_class == VocalClass::Instrumental
                        && e.root_policy == LibraryRootPolicy::AutoAndManual
                        && e.mood_tags.iter().any(|m| m == prof)
                        && !is_incompatible_for_era(e, era_hint)
                })
                .map(|(i, e)| {
                    let mut sc = if e.is_official_fallback { -3.0 } else { 3.0 };
                    sc += era_score(e) + dur_score(e);
                    if cooldown_paths.contains(&e.path) {
                        sc -= 7.0;
                    }
                    // 纯剧集 BGM 槽位不偏向流行歌曲伴奏，优先真正的影视原声配乐
                    if e.paired_bank_id.is_some() {
                        sc -= 1.0;
                    }
                    (sc, tie_hash(e.bank_id), i)
                })
                .collect();
            cands.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
            cands.into_iter().map(|(_, _, pos)| pos).collect()
        })
        .collect();

    for round in 0..3 {
        if result.len() >= inst_cap {
            break;
        }
        for q in &mut mood_queues {
            if result.len() >= inst_cap {
                break;
            }
            let _ = round;
            let mut probes_tried = 0usize;
            while let Some(pos) = q.first().copied() {
                q.remove(0);
                if !picked_positions.insert(pos) {
                    continue;
                }
                let parent = Path::new(&idx.entries[pos].path)
                    .parent()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default();
                if *folder_used.get(&parent).unwrap_or(&0) >= 3 && !q.is_empty() {
                    continue;
                }
                probes_tried += 1;
                if try_probe_and_accept(pos, true, &mut idx, &mut probed_updates, &mut seen_pcm) {
                    *folder_used.entry(parent).or_insert(0) += 1;
                    result.push(idx.entries[pos].clone());
                    break;
                }
                if probes_tried >= 6 {
                    break;
                }
            }
        }
    }

    // 2. 若允许高光/集尾歌曲，额外挑时代匹配且文件夹分散的高光歌曲及合法伴奏
    if include_vocals && result.len() < cap {
        let mut vcands: Vec<(f64, u64, usize)> = idx
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| {
                e.online
                    && e.asset_kind == AssetKind::Music
                    && !e.is_short_stinger
                    && e.vocal_class.is_vocal()
                    && !is_incompatible_for_era(e, era_hint)
            })
            .map(|(i, e)| {
                let mut sc = if e.is_official_fallback { -3.0 } else { 2.0 };
                if e.paired_bank_id.is_some() {
                    sc += 2.5;
                }
                if profiles.iter().any(|p| e.mood_tags.iter().any(|m| m == p)) {
                    sc += 4.0;
                }
                sc += era_score(e) + dur_score(e);
                if cooldown_paths.contains(&e.path) {
                    sc -= 7.0;
                }
                if e.vocal_class == VocalClass::VocalForeignOrHum {
                    sc += 1.0;
                }
                (sc, tie_hash(e.bank_id), i)
            })
            .collect();
        vcands.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        let mut vfolder_used: HashMap<String, usize> = HashMap::new();
        let mut v_added = 0usize;
        for (_, _, pos) in vcands {
            if result.len() >= cap || v_added >= 6 {
                break;
            }
            if !picked_positions.insert(pos) {
                continue;
            }
            let parent = Path::new(&idx.entries[pos].path)
                .parent()
                .map(|p| p.display().to_string())
                .unwrap_or_default();
            if *vfolder_used.get(&parent).unwrap_or(&0) >= 2 {
                continue;
            }
            if !try_probe_and_accept(pos, false, &mut idx, &mut probed_updates, &mut seen_pcm) {
                continue;
            }
            *vfolder_used.entry(parent).or_insert(0) += 1;
            let twin_opt = idx.entries[pos].paired_bank_id;
            result.push(idx.entries[pos].clone());
            v_added += 1;
            if let Some(twin_bank) = twin_opt {
                if let Some(twin_pos) = idx.entries.iter().position(|e| {
                    e.bank_id == twin_bank
                        && e.online
                        && e.asset_kind == AssetKind::Music
                        && !e.is_short_stinger
                        && e.root_policy == LibraryRootPolicy::AutoAndManual
                }) {
                    if result.len() < cap
                        && picked_positions.insert(twin_pos)
                        && try_probe_and_accept(twin_pos, true, &mut idx, &mut probed_updates, &mut seen_pcm)
                    {
                        result.push(idx.entries[twin_pos].clone());
                    }
                }
            }
        }
    }

    // 3. 若候选仍稀疏，补充通用在线纯器乐兜底（严格限定 AutoAndManual + 无时代冲突）
    if result.len() < 12 {
        let mut fb: Vec<(f64, u64, usize)> = idx
            .entries
            .iter()
            .enumerate()
            .filter(|(pos, e)| {
                !picked_positions.contains(pos)
                    && e.online
                    && e.asset_kind == AssetKind::Music
                    && !e.is_short_stinger
                    && e.vocal_class == VocalClass::Instrumental
                    && e.root_policy == LibraryRootPolicy::AutoAndManual
                    && (era_hint.is_none() || e.era.is_none() || e.era.as_deref() == era_hint)
            })
            .map(|(pos, e)| {
                let sc = if e.is_official_fallback { -3.0 } else { 2.0 } + era_score(e) + dur_score(e);
                (sc, tie_hash(e.bank_id), pos)
            })
            .collect();
        fb.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        for (_, _, pos) in fb {
            if result.len() >= cap.min(18) {
                break;
            }
            if picked_positions.insert(pos)
                && try_probe_and_accept(pos, true, &mut idx, &mut probed_updates, &mut seen_pcm)
            {
                result.push(idx.entries[pos].clone());
            }
        }
    }

    if !probed_updates.is_empty() {
        let _ = persist_probed_entries_at(data_root, &probed_updates);
    }
    result
}

pub fn lookup_bank_entry_at(data_root: &Path, bank_id: usize) -> Option<SoundAssetEntry> {
    load_index_at(data_root)
        .entries
        .into_iter()
        .find(|e| e.bank_id == bank_id && e.online)
}

pub struct GeneratedMusicArchiveInput<'a> {
    pub source_wav_path: &'a Path,
    pub fingerprint_seed: &'a str,
    pub series_title: Option<&'a str>,
    pub cue_title: Option<&'a str>,
    pub profile_id: Option<&'a str>,
    pub tension: Option<&'a str>,
    pub context_text: &'a str,
}

fn sanitize_archive_segment(raw: &str, max_chars: usize) -> String {
    let cleaned = raw.replace("翻自", "");
    let mut out = String::new();
    let mut pending_dash = false;
    for c in cleaned.chars() {
        let is_sep = c.is_whitespace()
            || c.is_control()
            || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '\0' | '_');
        if is_sep {
            if !out.is_empty() {
                pending_dash = true;
            }
            continue;
        }
        if pending_dash && !out.ends_with('-') {
            out.push('-');
        }
        pending_dash = false;
        out.push(c);
    }
    out.trim_matches(|c: char| c == '-' || c == '.' || c.is_whitespace())
        .chars()
        .take(max_chars)
        .collect::<String>()
        .trim_matches(|c: char| c == '-' || c == '.' || c.is_whitespace())
        .to_string()
}

fn archive_mood_folder(profile_id: Option<&str>) -> (&'static str, &'static str) {
    match profile_id {
        Some("reversal") => ("反转_reversal", "危局反转"),
        Some("suspense") => ("悬疑_suspense", "悬疑试探"),
        Some("vigilance") => ("戒备_vigilance", "戒备加深"),
        Some("standoff") => ("对峙_standoff", "对峙压迫"),
        Some("chase") => ("追逐_chase", "追逼交锋"),
        Some("ambush") => ("突袭_ambush", "危机突袭"),
        Some("lament") => ("悲伤_lament", "悲意告别"),
        Some("resolve") => ("坚定_resolve", "坚定展望"),
        Some("quiet") => ("温情_quiet", "温柔回忆"),
        Some("daily") => ("日常_daily", "日常叙事"),
        Some("lively") => ("欢快_lively", "欢快诙谐"),
        Some("epic") => ("史诗_epic", "史诗恢弘"),
        _ => ("通用_bgm", "剧情配乐"),
    }
}

fn prune_empty_managed_ancestors(start_dir: &Path, root_dir: &Path) {
    let Ok(canon_root) = fs::canonicalize(root_dir) else {
        return;
    };
    let mut cur = start_dir.to_path_buf();
    while let Ok(canon_cur) = fs::canonicalize(&cur) {
        if canon_cur == canon_root || !canon_cur.starts_with(&canon_root) {
            break;
        }
        let is_empty = fs::read_dir(&cur)
            .map(|mut rd| rd.next().is_none())
            .unwrap_or(false);
        if !is_empty || fs::remove_dir(&cur).is_err() {
            break;
        }
        match cur.parent() {
            Some(p) => cur = p.to_path_buf(),
            None => break,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ArchiveGeneratedOutcome {
    pub entry: SoundAssetEntry,
    pub newly_archived: bool,
}

pub struct PreparedGeneratedMusicArchive {
    tmp_path: PathBuf,
    target_path: PathBuf,
    target_dir: PathBuf,
    suffix_token: String,
    entry: SoundAssetEntry,
}

pub fn archive_suffix_token(source_wav_path: &Path, fingerprint_seed: &str) -> String {
    let seed = fingerprint_seed.trim();
    let hash10 = if !seed.is_empty() {
        hex::encode(Sha256::digest(seed.as_bytes()))[..10].to_string()
    } else {
        let src_len = fs::metadata(source_wav_path)
            .map(|m| m.len())
            .unwrap_or(0);
        if let Some(fp) = fast_file_fingerprint(source_wav_path, src_len) {
            fp.chars().take(10).collect()
        } else {
            let fallback_src = format!(
                "{}:{src_len}",
                dunce::simplified(source_wav_path).display()
            );
            hex::encode(Sha256::digest(fallback_src.as_bytes()))[..10].to_string()
        }
    };
    format!("_{hash10}.m4a")
}

/// 无锁准备阶段：校验 WAV（>= 15s，排除 `*_aligned.wav`）、转码 M4A 256kbps 至临时文件并执行 Stage-1 探测。
pub fn prepare_generated_music_archive(
    data_root: &Path,
    tools: &FfmpegTools,
    input: &GeneratedMusicArchiveInput<'_>,
) -> Result<Option<PreparedGeneratedMusicArchive>, EditorError> {
    if !input.source_wav_path.is_file() {
        return Ok(None);
    }
    if input
        .source_wav_path
        .file_stem()
        .and_then(|s| s.to_str())
        .is_some_and(|st| st.ends_with("_aligned"))
    {
        return Ok(None);
    }
    let Some((src_dur_ms, _)) = probe_duration_and_lyrics(tools, input.source_wav_path) else {
        return Ok(None);
    };
    if src_dur_ms < MIN_AUTO_MUSIC_DURATION_MS {
        return Ok(None);
    }
    let suffix_token = archive_suffix_token(input.source_wav_path, input.fingerprint_seed);
    let hash10 = suffix_token
        .trim_start_matches('_')
        .trim_end_matches(".m4a");

    let (inferred_moods, inferred_era, inferred_channel, inferred_insts, _, _) =
        extract_tags(input.context_text);
    let effective_profile = input
        .profile_id
        .map(str::trim)
        .filter(|p| !p.is_empty() && *p != "silence")
        .or_else(|| inferred_moods.first().map(String::as_str));
    let era_dir = match inferred_era.as_deref() {
        Some("guzhuang") => "古装国风",
        Some("period") => "年代民国",
        Some("modern") => "现代都市",
        _ => "通用题材",
    };
    let (mood_dir, mood_cn) = archive_mood_folder(effective_profile);

    let series_part = input
        .series_title
        .map(|s| sanitize_archive_segment(s, 16))
        .unwrap_or_default();
    let raw_title_part = input
        .cue_title
        .map(|s| sanitize_archive_segment(s, 20))
        .unwrap_or_default();
    let title_part = if raw_title_part.is_empty() {
        mood_cn.to_string()
    } else {
        raw_title_part
    };
    let inst_part: String = inferred_insts
        .iter()
        .take(2)
        .map(|s| sanitize_archive_segment(s, 8))
        .collect::<Vec<_>>()
        .join("");
    let ch_part = match inferred_channel.as_deref() {
        Some("female") => "女频",
        Some("male") => "男频",
        _ => "",
    };
    let tension_part = match input.tension {
        Some("acute") => "高燃",
        Some("calm") => "舒缓",
        _ => "",
    };
    let mut name_parts: Vec<String> = Vec::new();
    for part in [
        series_part,
        title_part,
        inst_part,
        ch_part.to_string(),
        tension_part.to_string(),
    ] {
        if !part.is_empty() {
            name_parts.push(part);
        }
    }
    let stem = format!("{}_纯配乐_{hash10}", name_parts.join("_"));
    let file_name = format!("{stem}.m4a");

    let managed_root = default_managed_library_dir(data_root);
    let target_dir = managed_root.join("纯配乐_AI生成").join(era_dir).join(mood_dir);
    fs::create_dir_all(&target_dir)
        .map_err(|e| EditorError::io_error(format!("创建托管配乐归档目录失败: {e}")))?;
    let target_path = target_dir.join(&file_name);
    let tmp_path = target_dir.join(format!(".tmp_{}.m4a", uuid::Uuid::new_v4().simple()));

    let out = make_command(&tools.ffmpeg_bin)
        .args(["-y", "-hide_banner", "-loglevel", "error", "-i"])
        .arg(dunce::simplified(input.source_wav_path))
        .args([
            "-vn",
            "-ar",
            "48000",
            "-ac",
            "2",
            "-c:a",
            "aac",
            "-b:a",
            "256k",
            "-movflags",
            "+faststart",
            "-f",
            "mp4",
        ])
        .arg(dunce::simplified(&tmp_path))
        .output()
        .map_err(|e| {
            let _ = fs::remove_file(&tmp_path);
            prune_empty_managed_ancestors(&target_dir, &managed_root);
            EditorError::io_error(format!("转码 AI 配乐至 M4A 失败: {e}"))
        })?;
    if !out.status.success()
        || fs::metadata(&tmp_path).map(|m| m.len()).unwrap_or(0) == 0
    {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let _ = fs::remove_file(&tmp_path);
        prune_empty_managed_ancestors(&target_dir, &managed_root);
        return Err(EditorError::io_error(format!(
            "转码 AI 配乐至 M4A 失败: {}",
            stderr.trim()
        )));
    }

    let meta = fs::metadata(&tmp_path).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        prune_empty_managed_ancestors(&target_dir, &managed_root);
        EditorError::io_error(format!("读取归档配乐属性失败: {e}"))
    })?;
    let mtime_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as u64);
    let (mut mood_tags, era, channel, instruments, intensity_bias, is_motif) =
        extract_tags(&format!("纯配乐_AI生成 {era_dir} {mood_dir} {stem}"));
    if let Some(prof) = effective_profile {
        if !mood_tags.iter().any(|m| m == prof) {
            mood_tags.push(prof.to_string());
        }
    }

    let clean_tmp = dunce::simplified(&tmp_path).to_path_buf();
    let root_str = dunce::simplified(&managed_root).display().to_string();
    let mut entry = SoundAssetEntry {
        bank_id: 0,
        path: clean_tmp.display().to_string(),
        root_path: root_str,
        root_policy: LibraryRootPolicy::AutoAndManual,
        title: sanitize_display_title(&stem),
        aliases: Vec::new(),
        size_bytes: meta.len(),
        mtime_ms,
        online: true,
        asset_kind: AssetKind::Music,
        vocal_class: VocalClass::Instrumental,
        paired_bank_id: None,
        is_short_stinger: false,
        mood_tags,
        era,
        channel,
        instruments,
        intensity_bias,
        is_motif,
        is_official_fallback: false,
        is_managed_ai: true,
        user_removed: false,
        probed: false,
        probe_version: 0,
        probe_size_bytes: 0,
        probe_mtime_ms: 0,
        duration_ms: 0,
        active_start_ms: 0,
        active_end_ms: 0,
        bpm: None,
        energy_mean: 0.0,
        energy_peak: 0.0,
        climax_ms: 0,
        chorus_entry_ms: 0,
        pre_chorus_ms: 0,
        entries_ms: Vec::new(),
        loop_start_ms: 0,
        loop_end_ms: 0,
        has_embedded_lyrics: false,
        pcm_hash_prefix: None,
    };

    let probed_ok = probe_entry_in_place(tools, &mut entry);
    entry.vocal_class = VocalClass::Instrumental;
    if !probed_ok || entry.is_short_stinger {
        let _ = fs::remove_file(&tmp_path);
        prune_empty_managed_ancestors(&target_dir, &managed_root);
        return Ok(None);
    }

    Ok(Some(PreparedGeneratedMusicArchive {
        tmp_path,
        target_path,
        target_dir,
        suffix_token,
        entry,
    }))
}

/// 持锁批量提交已准备好的归档文件，确保整个批次仅重读与写回一次 `sound_library_index.json`。
pub fn commit_prepared_archives_at(
    data_root: &Path,
    prepared: Vec<PreparedGeneratedMusicArchive>,
) -> Result<Vec<ArchiveGeneratedOutcome>, EditorError> {
    if prepared.is_empty() {
        return Ok(Vec::new());
    }
    let managed_root = default_managed_library_dir(data_root);
    let _guard = index_io_lock().lock().unwrap_or_else(|e| e.into_inner());
    let _file_guard=super::workspace::lock(&data_root.join("library-merge.lock"))?;
    let mut idx = raw_index_at(data_root);
    let mut outcomes = Vec::with_capacity(prepared.len());
    let mut dirty = false;

    let mut iter = prepared.into_iter();
    let cleanup_rest = |rest: std::vec::IntoIter<PreparedGeneratedMusicArchive>| {
        for r in rest {
            let _ = fs::remove_file(&r.tmp_path);
            prune_empty_managed_ancestors(&r.target_dir, &managed_root);
        }
    };

    while let Some(mut prep) = iter.next() {
        let dup_by_suffix = idx
            .entries
            .iter()
            .find(|e| {
                e.is_managed_ai
                    && e.online
                    && e.path.ends_with(&prep.suffix_token)
                    && Path::new(&e.path).is_file()
            })
            .cloned();
        let target_str = dunce::simplified(&prep.target_path).display().to_string();
        let dup_by_pcm = if dup_by_suffix.is_none() {
            prep.entry.pcm_hash_prefix.as_deref().and_then(|pcm_hash| {
                idx.entries
                    .iter()
                    .find(|e| {
                        e.online
                            && e.is_managed_ai
                            && e.path != target_str
                            && e.pcm_hash_prefix.as_deref() == Some(pcm_hash)
                            && Path::new(&e.path).is_file()
                    })
                    .cloned()
            })
        } else {
            None
        };
        if let Some(dup) = dup_by_suffix.or(dup_by_pcm) {
            let _ = fs::remove_file(&prep.tmp_path);
            prune_empty_managed_ancestors(&prep.target_dir, &managed_root);
            outcomes.push(ArchiveGeneratedOutcome {
                entry: dup,
                newly_archived: false,
            });
            continue;
        }

        if let Err(e) = fs::create_dir_all(&prep.target_dir) {
            let _ = fs::remove_file(&prep.tmp_path);
            prune_empty_managed_ancestors(&prep.target_dir, &managed_root);
            cleanup_rest(iter);
            return Err(EditorError::io_error(format!(
                "创建托管配乐归档目录失败: {e}"
            )));
        }
        if let Err(e) = fs::rename(&prep.tmp_path, &prep.target_path) {
            let _ = fs::remove_file(&prep.tmp_path);
            prune_empty_managed_ancestors(&prep.target_dir, &managed_root);
            cleanup_rest(iter);
            return Err(EditorError::io_error(format!(
                "写入托管 AI 配乐文件失败: {e}"
            )));
        }
        let meta = match fs::metadata(&prep.target_path) {
            Ok(m) => m,
            Err(e) => {
                let _ = fs::remove_file(&prep.target_path);
                prune_empty_managed_ancestors(&prep.target_dir, &managed_root);
                cleanup_rest(iter);
                return Err(EditorError::io_error(format!(
                    "读取归档配乐属性失败: {e}"
                )));
            }
        };
        let mtime_ms = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_millis() as u64);

        prep.entry.path = target_str.clone();
        prep.entry.online = true;
        prep.entry.user_removed = false;
        prep.entry.size_bytes = meta.len();
        prep.entry.mtime_ms = mtime_ms;
        prep.entry.probe_size_bytes = meta.len();
        prep.entry.probe_mtime_ms = mtime_ms;

        if let Some(pos) = idx.entries.iter().position(|e| e.path == target_str) {
            prep.entry.bank_id = idx.entries[pos].bank_id;
            idx.entries[pos] = prep.entry.clone();
        } else {
            prep.entry.bank_id = idx.entries.len();
            idx.entries.push(prep.entry.clone());
        }
        dirty = true;
        outcomes.push(ArchiveGeneratedOutcome {
            entry: prep.entry,
            newly_archived: true,
        });
    }

    if dirty {
        idx.schema_version = INDEX_SCHEMA_VERSION;
        idx.updated_at = now_iso();
        save_index_at(data_root, &idx)?;
    }
    Ok(outcomes)
}

/// 将符合条件的在线 AI 生成原始母带 WAV（>= 15s，排除 `*_aligned.wav`）以 M4A 256kbps
/// 原子归档至 `<data_root>/sound-library/纯配乐_AI生成/...`，并增量探针入库。
pub fn archive_generated_music_at(
    data_root: &Path,
    tools: &FfmpegTools,
    input: &GeneratedMusicArchiveInput<'_>,
) -> Result<Option<ArchiveGeneratedOutcome>, EditorError> {
    if !input.source_wav_path.is_file() {
        return Ok(None);
    }
    if input
        .source_wav_path
        .file_stem()
        .and_then(|s| s.to_str())
        .is_some_and(|st| st.ends_with("_aligned"))
    {
        return Ok(None);
    }
    let suffix_token = archive_suffix_token(input.source_wav_path, input.fingerprint_seed);
    {
        let _guard = index_io_lock().lock().unwrap_or_else(|e| e.into_inner());
    let _file_guard=super::workspace::lock(&data_root.join("library-merge.lock"))?;
        let idx = raw_index_at(data_root);
        if let Some(existing) = idx.entries.iter().find(|e| {
            e.is_managed_ai
                && e.online
                && e.path.ends_with(&suffix_token)
                && Path::new(&e.path).is_file()
        }) {
            return Ok(Some(ArchiveGeneratedOutcome {
                entry: existing.clone(),
                newly_archived: false,
            }));
        }
    }
    let Some(prep) = prepare_generated_music_archive(data_root, tools, input)? else {
        return Ok(None);
    };
    let mut outcomes = commit_prepared_archives_at(data_root, vec![prep])?;
    Ok(outcomes.pop())
}

/// 安全移除自动归档的 AI 配乐条目（绝不触碰外部只读挂载目录，且拒绝删除被工程引用的文件）。
pub fn remove_managed_entry_at(
    data_root: &Path,
    bank_id: usize,
) -> Result<(SoundLibraryConfig, SoundLibraryIndex), EditorError> {
    let cfg = load_config_at(data_root);
    let _guard = index_io_lock().lock().unwrap_or_else(|e| e.into_inner());
    let _file_guard=super::workspace::lock(&data_root.join("library-merge.lock"))?;
    let mut idx = raw_index_at(data_root);
    let Some(pos) = idx
        .entries
        .iter()
        .position(|e| e.bank_id == bank_id && e.online)
    else {
        return Err(EditorError::not_found("未找到指定的在线曲库曲目"));
    };
    let managed_root = default_managed_library_dir(data_root);
    let entry_path = PathBuf::from(&idx.entries[pos].path);
    if !idx.entries[pos].is_managed_ai
        || !super::storage::is_strictly_within(&managed_root, &entry_path)
    {
        return Err(EditorError::invalid_input(
            "仅支持移除自动归档的 AI 配乐，外部挂载曲库目录严格只读",
        ));
    }
    let (refs, unreadable) =
        super::storage::collect_other_projects_refs_in(&data_root.join("projects"), None);
    if unreadable > 0 {
        return Err(EditorError::invalid_input(
            "存在无法读取的本地工程，为避免误删引用音频已暂停移除操作",
        ));
    }
    if fs::canonicalize(&entry_path).is_ok_and(|c| refs.contains(&c)) {
        return Err(EditorError::invalid_input(
            "该 AI 配乐正被本地工程引用，请先从相关工程时间轴移除后再删除",
        ));
    }
    fs::remove_file(&entry_path)
        .map_err(|e| EditorError::io_error(format!("删除归档配乐文件失败: {e}")))?;
    if let Some(parent) = entry_path.parent() {
        prune_empty_managed_ancestors(parent, &managed_root);
    }
    idx.entries[pos].online = false;
    idx.entries[pos].user_removed = true;
    idx.updated_at = now_iso();
    save_index_at(data_root, &idx)?;
    Ok((cfg, idx))
}

const MAX_LAZY_PROBES_PER_CUE: usize = 12;

fn rank_and_pick_instrumental_in_index(
    idx: &mut SoundLibraryIndex,
    candidate_positions: Vec<usize>,
    tools: Option<&FfmpegTools>,
    target_era: &Option<String>,
    target_ch: &Option<String>,
    target_insts: &[String],
    usage_counts: &HashMap<String, usize>,
    seed: &str,
    is_split_cont: bool,
) -> (Option<(String, u64)>, Vec<SoundAssetEntry>) {
    if candidate_positions.is_empty() {
        return (None, Vec::new());
    }
    let mut ranked: Vec<(f64, [u8; 32], usize)> = candidate_positions
        .into_iter()
        .map(|pos| {
            let e = &idx.entries[pos];
            let mut sc = if e.is_official_fallback { -3.0 } else { 3.0 };
            if e.probed {
                if e.duration_ms >= 48_000 {
                    sc += 3.5;
                } else if e.duration_ms > 0 && e.duration_ms < 30_000 {
                    sc -= 4.0;
                }
            }
            if let Some(ref era) = target_era {
                if e.era.as_deref() == Some(era.as_str()) {
                    sc += 6.0;
                } else if e.era.is_some() {
                    sc -= 12.0;
                }
            }
            if let Some(ref ch) = target_ch {
                if e.channel.as_deref() == Some(ch.as_str()) {
                    sc += 2.0;
                }
            }
            let inst_hits = target_insts
                .iter()
                .filter(|ti| e.instruments.iter().any(|ei| ei == *ti))
                .count();
            sc += inst_hits as f64 * 3.0;
            let used = *usage_counts.get(&e.path).unwrap_or(&0);
            sc -= used as f64 * 4.0;
            let tie: [u8; 32] = Sha256::digest(format!("{seed}:{}", e.bank_id).as_bytes()).into();
            (sc, tie, pos)
        })
        .collect();
    ranked.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

    let mut probed_updates = Vec::new();
    let mut probe_attempts = 0usize;
    for (_, _, pos) in ranked {
        if let Some(ff) = tools {
            let was_probed = idx.entries[pos].probed;
            let old_size = idx.entries[pos].probe_size_bytes;
            let old_mtime = idx.entries[pos].probe_mtime_ms;
            let old_online = idx.entries[pos].online;
            if !was_probed && probe_attempts >= MAX_LAZY_PROBES_PER_CUE {
                continue;
            }
            if !was_probed {
                probe_attempts += 1;
            }
            let ok = probe_entry_in_place(ff, &mut idx.entries[pos]);
            if (ok
                && (!was_probed
                    || idx.entries[pos].probe_size_bytes != old_size
                    || idx.entries[pos].probe_mtime_ms != old_mtime))
                || idx.entries[pos].online != old_online
            {
                probed_updates.push(idx.entries[pos].clone());
            }
            if !ok {
                continue;
            }
        } else if !Path::new(&idx.entries[pos].path).is_file() {
            continue;
        }
        let chosen = &idx.entries[pos];
        if !chosen.online
            || chosen.is_short_stinger
            || chosen.vocal_class != VocalClass::Instrumental
            || chosen.has_embedded_lyrics
        {
            continue;
        }
        let uses = *usage_counts.get(&chosen.path).unwrap_or(&0);
        let source_in_ms = if uses == 0 && !is_split_cont {
            chosen.active_start_ms
        } else if chosen.entries_ms.len() > 1 {
            chosen.entries_ms[uses.max(1) % chosen.entries_ms.len()]
        } else if chosen.duration_ms > 12_000 {
            let cap = chosen.duration_ms.saturating_sub(10_000);
            let offset = if is_split_cont || uses == 1 {
                6_000.min(cap)
            } else {
                11_000.min(cap)
            };
            chosen.active_start_ms.saturating_add(offset).min(cap)
        } else {
            chosen.active_start_ms
        };
        return (Some((chosen.path.clone(), source_in_ms)), probed_updates);
    }
    (None, probed_updates)
}

/// 在已加载索引内严格高置信检索纯器乐（供 `library_first` 批量规划使用，避免重复读写索引并对候选惰性探测）。
#[allow(clippy::too_many_arguments)]
pub fn pick_strict_instrumental_in_index(
    idx: &mut SoundLibraryIndex,
    tools: Option<&FfmpegTools>,
    profile_id: &str,
    palette_line: &str,
    prev_path: Option<&str>,
    usage_counts: &HashMap<String, usize>,
    seed: &str,
    is_split_cont: bool,
) -> (Option<(String, u64)>, Vec<SoundAssetEntry>) {
    if idx.entries.is_empty() {
        return (None, Vec::new());
    }
    let (_, target_era, target_ch, target_insts, _, _) = extract_tags(palette_line);
    let pool: Vec<usize> = idx
        .entries
        .iter()
        .enumerate()
        .filter(|(_, e)| {
            if !e.online
                || e.asset_kind != AssetKind::Music
                || e.is_short_stinger
                || e.vocal_class != VocalClass::Instrumental
                || e.has_embedded_lyrics
                || e.root_policy != LibraryRootPolicy::AutoAndManual
                || e.is_official_fallback
            {
                return false;
            }
            if !e.mood_tags.iter().any(|m| m == profile_id) {
                return false;
            }
            if let Some(ref req_era) = target_era {
                if e.era
                    .as_deref()
                    .is_some_and(|cand_era| cand_era != req_era.as_str())
                {
                    return false;
                }
            }
            if !is_split_cont {
                if prev_path == Some(e.path.as_str()) {
                    return false;
                }
                if *usage_counts.get(&e.path).unwrap_or(&0) >= 2 {
                    return false;
                }
            }
            Path::new(&e.path).is_file()
        })
        .map(|(pos, _)| pos)
        .collect();
    rank_and_pick_instrumental_in_index(
        idx,
        pool,
        tools,
        &target_era,
        &target_ch,
        &target_insts,
        usage_counts,
        seed,
        is_split_cont,
    )
}

/// 跨剧集严格高置信检索纯器乐（供 `library_first`「曲库优先，缺口才生成」模式）：
/// 仅命中精确情绪标签、无年代冲突、非官方兜底，且非拆分续段时避开相邻重复与 >=2 次复用。
pub fn pick_strict_instrumental_for_cue_at(
    data_root: &Path,
    profile_id: &str,
    palette_line: &str,
    prev_path: Option<&str>,
    usage_counts: &HashMap<String, usize>,
    seed: &str,
    is_split_cont: bool,
) -> Option<(String, u64)> {
    let mut idx = load_index_at(data_root);
    let tools = super::ffmpeg::resolve_ffmpeg_tools().ok();
    let (picked, updates) = pick_strict_instrumental_in_index(
        &mut idx,
        tools.as_ref(),
        profile_id,
        palette_line,
        prev_path,
        usage_counts,
        seed,
        is_split_cont,
    );
    if !updates.is_empty() {
        let _ = persist_probed_entries_at(data_root, &updates);
    }
    picked
}

/// 在已加载索引内跨剧集检索最匹配的纯器乐条目（供 `library_only` 批量规划使用，避免重复读写索引并对候选惰性探测）。
#[allow(clippy::too_many_arguments)]
pub fn pick_best_instrumental_in_index(
    idx: &mut SoundLibraryIndex,
    tools: Option<&FfmpegTools>,
    profile_id: &str,
    fallback_profiles: &[&str],
    palette_line: &str,
    prev_path: Option<&str>,
    usage_counts: &HashMap<String, usize>,
    seed: &str,
    is_split_cont: bool,
) -> (Option<(String, u64)>, Vec<SoundAssetEntry>) {
    if idx.entries.is_empty() {
        return (None, Vec::new());
    }
    let (_, target_era, target_ch, target_insts, _, _) = extract_tags(palette_line);
    let eligible: Vec<usize> = idx
        .entries
        .iter()
        .enumerate()
        .filter(|(_, e)| {
            e.online
                && e.asset_kind == AssetKind::Music
                && !e.is_short_stinger
                && e.vocal_class == VocalClass::Instrumental
                && !e.has_embedded_lyrics
                && e.root_policy == LibraryRootPolicy::AutoAndManual
        })
        .map(|(pos, _)| pos)
        .collect();
    if eligible.is_empty() {
        return (None, Vec::new());
    }

    let mut all_updates = Vec::new();
    let mut roles: Vec<&str> = vec![profile_id];
    roles.extend_from_slice(fallback_profiles);
    for role in roles {
        let matched: Vec<usize> = eligible
            .iter()
            .copied()
            .filter(|&pos| idx.entries[pos].mood_tags.iter().any(|m| m == role))
            .collect();
        if matched.is_empty() {
            continue;
        }
        let non_adj: Vec<usize> = matched
            .iter()
            .copied()
            .filter(|&pos| prev_path != Some(idx.entries[pos].path.as_str()))
            .collect();
        let pool = if is_split_cont || non_adj.is_empty() {
            matched
        } else {
            non_adj
        };
        let (picked, updates) = rank_and_pick_instrumental_in_index(
            idx,
            pool,
            tools,
            &target_era,
            &target_ch,
            &target_insts,
            usage_counts,
            seed,
            is_split_cont,
        );
        all_updates.extend(updates);
        if picked.is_some() {
            return (picked, all_updates);
        }
    }
    (None, all_updates)
}

/// 跨剧集检索本地持久化曲库中最匹配的纯器乐条目（供整集配乐 `library_only` 零积分复用）。
#[allow(clippy::too_many_arguments)]
pub fn pick_best_instrumental_for_cue_at(
    data_root: &Path,
    profile_id: &str,
    fallback_profiles: &[&str],
    palette_line: &str,
    prev_path: Option<&str>,
    usage_counts: &HashMap<String, usize>,
    seed: &str,
    is_split_cont: bool,
) -> Option<(String, u64)> {
    let mut idx = load_index_at(data_root);
    let tools = super::ffmpeg::resolve_ffmpeg_tools().ok();
    let (picked, updates) = pick_best_instrumental_in_index(
        &mut idx,
        tools.as_ref(),
        profile_id,
        fallback_profiles,
        palette_line,
        prev_path,
        usage_counts,
        seed,
        is_split_cont,
    );
    if !updates.is_empty() {
        let _ = persist_probed_entries_at(data_root, &updates);
    }
    picked
}

pub fn status_summary_json() -> Result<Value, EditorError> {
    let root = editor_data_root()?;
    let cfg = load_config_at(&root);
    let idx = load_index_at(&root);
    let summary = summarize_index(&cfg, &idx);
    serde_json::to_value(summary)
        .map_err(|e| EditorError::io_error(format!("序列化音库摘要失败: {e}")))
}

/// 拼盘试听：把多条候选音频按 `bank_id@offset_ms` 各切 `seconds` 秒并插入 500ms 静音间隔，
/// 合成为一条 24kHz 单声道 48kbps MP3，供多模态 Agent 一次听完比选。
pub fn render_bank_audition_mp3(
    data_root: &Path,
    tools: &FfmpegTools,
    items: &[String],
    seconds: f64,
    out_path: &Path,
) -> Result<Value, EditorError> {
    if items.is_empty() || items.len() > 12 {
        return Err(EditorError::invalid_input("试听条目数须在 1 到 12 条之间"));
    }
    if !seconds.is_finite() {
        return Err(EditorError::invalid_input("试听时长必须为有效数字"));
    }
    let clip_s = seconds.clamp(1.0, 30.0);
    let mut idx = load_index_at(data_root);
    let mut resolved: Vec<(PathBuf, f64, Value)> = Vec::new();
    let mut probed_updates: Vec<SoundAssetEntry> = Vec::new();

    for raw in items {
        let (bid_str, off_str) = raw.trim().split_once('@').unwrap_or((raw.trim(), ""));
        let bank_id: usize = bid_str
            .trim()
            .parse()
            .map_err(|_| EditorError::invalid_input(format!("无效的曲库编号: {raw}")))?;
        let pos = idx
            .entries
            .iter()
            .position(|e| e.bank_id == bank_id && e.online)
            .ok_or_else(|| EditorError::not_found(format!("未找到在线曲库编号 {bank_id}")))?;
        let was_probed = idx.entries[pos].probed;
        let old_ver = idx.entries[pos].probe_version;
        let old_size = idx.entries[pos].probe_size_bytes;
        let old_mtime = idx.entries[pos].probe_mtime_ms;
        let old_online = idx.entries[pos].online;
        let ok = probe_entry_in_place(tools, &mut idx.entries[pos]);
        if !ok {
            return Err(EditorError::invalid_input(format!(
                "曲库编号 {bank_id} 音频损坏或无法解码，无法生成试听"
            )));
        }
        if !was_probed
            || idx.entries[pos].probe_version != old_ver
            || idx.entries[pos].probe_size_bytes != old_size
            || idx.entries[pos].probe_mtime_ms != old_mtime
            || idx.entries[pos].online != old_online
        {
            probed_updates.push(idx.entries[pos].clone());
        }
        let e = &idx.entries[pos];
        let offset_ms: u64 = if off_str.trim().is_empty() {
            if e.vocal_class.is_vocal() && e.chorus_entry_ms > 0 {
                e.chorus_entry_ms
            } else {
                e.active_start_ms
            }
        } else {
            let parsed: u64 = off_str
                .trim()
                .parse()
                .map_err(|_| EditorError::invalid_input(format!("无效的偏移毫秒: {raw}")))?;
            if e.duration_ms > 0 && parsed >= e.duration_ms {
                return Err(EditorError::invalid_input(format!(
                    "试听偏移 {parsed}ms 超出曲目总时长 {}ms",
                    e.duration_ms
                )));
            }
            parsed
        };
        let p = PathBuf::from(&e.path);
        if !p.is_file() {
            return Err(EditorError::not_found(format!("音频文件不存在: {}", e.path)));
        }
        resolved.push((
            p,
            offset_ms as f64 / 1000.0,
            json!({
                "bank_id": e.bank_id,
                "title": e.title,
                "vocal_class": e.vocal_class.as_str(),
                "offset_ms": offset_ms,
                "duration_ms": (clip_s * 1000.0).round() as u64
            }),
        ));
    }
    if !probed_updates.is_empty() {
        let _ = persist_probed_entries_at(data_root, &probed_updates);
    }
    if let Some(parent) = out_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| EditorError::io_error(format!("创建试听目录失败: {e}")))?;
    }

    let mut cmd = make_command(&tools.ffmpeg_bin);
    cmd.args(["-y", "-hide_banner", "-loglevel", "error"]);
    let mut filter_parts = Vec::new();
    let mut concat_tags = Vec::new();
    let mut in_idx = 0usize;
    for (i, (p, off_s, _)) in resolved.iter().enumerate() {
        cmd.args([
            "-ss",
            &format!("{off_s:.3}"),
            "-t",
            &format!("{clip_s:.3}"),
            "-i",
        ])
        .arg(dunce::simplified(p));
        filter_parts.push(format!(
            "[{in_idx}:a]aresample=24000,asetpts=PTS-STARTPTS,aformat=sample_fmts=fltp:channel_layouts=mono,apad=whole_dur={clip_s:.3},atrim=0:{clip_s:.3}[c{i}]"
        ));
        concat_tags.push(format!("[c{i}]"));
        in_idx += 1;
        if i + 1 < resolved.len() {
            filter_parts.push(format!("anullsrc=r=24000:cl=mono:d=0.500[g{i}]"));
            concat_tags.push(format!("[g{i}]"));
        }
    }
    let filter = format!(
        "{};{}concat=n={}:v=0:a=1[out]",
        filter_parts.join(";"),
        concat_tags.concat(),
        concat_tags.len()
    );
    let tmp_out = out_path.with_extension(format!("tmp.{}.mp3", uuid::Uuid::new_v4().simple()));
    cmd.args(["-filter_complex", &filter, "-map", "[out]", "-ar", "24000", "-ac", "1", "-f", "mp3", "-c:a", "libmp3lame", "-b:a", "48k"])
        .arg(dunce::simplified(&tmp_out));
    let out = cmd
        .output()
        .map_err(|e| {
            let _ = fs::remove_file(&tmp_out);
            EditorError::io_error(format!("生成拼盘试听 MP3 失败: {e}"))
        })?;
    let valid_len = fs::metadata(&tmp_out).map_or(0, |m| m.len());
    if !out.status.success() || valid_len == 0 {
        let _ = fs::remove_file(&tmp_out);
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(EditorError::io_error(format!("生成拼盘试听失败: {}", stderr.trim())));
    }
    if let Err(err) = fs::rename(&tmp_out, out_path) {
        let _ = fs::remove_file(&tmp_out);
        return Err(EditorError::io_error(format!("落盘试听 MP3 失败: {err}")));
    }
    let total_ms = ((resolved.len() as f64 * clip_s + resolved.len().saturating_sub(1) as f64 * 0.5) * 1000.0).round() as u64;
    Ok(json!({
        "output_path": dunce::simplified(out_path).display().to_string(),
        "duration_ms": total_ms,
        "item_count": resolved.len(),
        "items": resolved.into_iter().map(|(_, _, meta)| meta).collect::<Vec<_>>()
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dedupes_size_buckets_merges_tags_excludes_sfx_and_binds_paired_songs() {
        let tmp = tempfile::tempdir().unwrap();
        let data_root = tmp.path().join("data");
        let lib_root = tmp.path().join("lib");
        let sfx_dir = lib_root.join("音乐音效/音效/打脸");
        let ost_a = lib_root.join("5.原声音乐/《墨雨云间》");
        let ost_b = lib_root.join("女频紧张");
        let pop_dir = lib_root.join("红果短剧BGM");
        fs::create_dir_all(&sfx_dir).unwrap();
        fs::create_dir_all(&ost_a).unwrap();
        fs::create_dir_all(&ost_b).unwrap();
        fs::create_dir_all(&pop_dir).unwrap();

        let shared_payload = vec![0x42u8; 4096];
        fs::write(sfx_dir.join("清脆巴掌_爱给网_aigei_com.mp3"), b"sfx-bytes").unwrap();
        fs::write(ost_a.join("井胧 - 墨雨云间.mp3"), b"vocal-song-payload").unwrap();
        fs::write(ost_a.join("井胧 - 墨雨云间 (伴奏).mp3"), b"inst-twin-payload!!").unwrap();
        fs::write(ost_a.join("杨阔 - 危机前夕.mp3"), &shared_payload).unwrap();
        fs::write(ost_b.join("杨阔 - 危机前夕 (1).mp3"), &shared_payload).unwrap();
        fs::write(pop_dir.join("PSYCHO.m4a"), b"foreign-pop").unwrap();
        fs::write(pop_dir.join("加密歌曲.kgm"), b"encrypted").unwrap();
        fs::write(pop_dir.join("音效包.zip"), b"archive").unwrap();
        fs::write(pop_dir.join("缓存.pek"), b"peak-cache").unwrap();

        let (_, idx1) = add_root_at(
            &data_root,
            &lib_root.display().to_string(),
            LibraryRootPolicy::AutoAndManual,
            Some("测试库"),
        )
        .unwrap();

        assert_eq!(idx1.diagnostics.excluded_sfx_count, 1);
        assert_eq!(idx1.diagnostics.deduped_copies, 1);
        assert_eq!(idx1.diagnostics.unplayable_encrypted_count, 1);
        assert_eq!(idx1.diagnostics.unextracted_archive_count, 1);

        // 危机前夕跨目录去重并合并了古装（墨雨云间）+ 女频 + 紧张 标签
        let dup_merged = idx1
            .entries
            .iter()
            .find(|e| e.title.contains("危机前夕"))
            .unwrap();
        assert_eq!(dup_merged.aliases.len(), 1);
        assert_eq!(dup_merged.era.as_deref(), Some("guzhuang"));
        assert_eq!(dup_merged.channel.as_deref(), Some("female"));
        assert!(dup_merged.mood_tags.iter().any(|m| m == "vigilance" || m == "ambush"));

        // 《墨雨云间》人声原版与（伴奏）双胞胎绑定
        let vocal = idx1
            .entries
            .iter()
            .find(|e| e.title == "井胧 - 墨雨云间")
            .unwrap();
        let inst = idx1
            .entries
            .iter()
            .find(|e| e.title == "井胧 - 墨雨云间 (伴奏)")
            .unwrap();
        assert_eq!(vocal.vocal_class, VocalClass::VocalChinese);
        assert_eq!(inst.vocal_class, VocalClass::Instrumental);
        assert_eq!(vocal.paired_bank_id, Some(inst.bank_id));
        assert_eq!(inst.paired_bank_id, Some(vocal.bank_id));

        // 单调保号：追加新文件后，旧文件 bank_id 保持完全不变
        let old_id = dup_merged.bank_id;
        fs::write(ost_b.join("新增悬疑.mp3"), b"brand-new-track-bytes").unwrap();
        let idx2 = rescan_library_at(&data_root).unwrap();
        let still_same = idx2
            .entries
            .iter()
            .find(|e| e.title.contains("危机前夕"))
            .unwrap();
        assert_eq!(still_same.bank_id, old_id);

        // 否定词排除测试
        let (clean, vetoes) = parse_negative_terms("古装悬疑，不要电音，不用唢呐", "");
        assert!(vetoes.contains("电音"));
        assert!(vetoes.contains("唢呐"));
        assert!(!clean.contains("不要电音"));

        // 否定词实际拦截
        fs::write(ost_b.join("电音紧张.mp3"), b"edm-tense-track").unwrap();
        let _ = rescan_library_at(&data_root).unwrap();
        let hits = search_music_library_at(
            &data_root,
            None,
            &SearchRequest {
                query: "",
                style: "紧张 不要电音",
                mood_filter: None,
                vocal_filter: Some("instrumental"),
                era_hint: None,
                limit: 20,
                include_highlight_only_roots: true,
            },
        )
        .unwrap();
        assert!(!hits.iter().any(|h| h.title.contains("电音")));

        // 子目录单独挂载为仅高光/手动时，策略优先于父目录且可被排除开关过滤
        let (_, idx3) = add_root_at(
            &data_root,
            &pop_dir.display().to_string(),
            LibraryRootPolicy::HighlightAndManualOnly,
            Some("红果短剧BGM"),
        )
        .unwrap();
        let psycho = idx3
            .entries
            .iter()
            .find(|e| e.title.contains("PSYCHO"))
            .unwrap();
        assert_eq!(psycho.root_policy, LibraryRootPolicy::HighlightAndManualOnly);
        assert_eq!(psycho.era.as_deref(), Some("modern"));
        let without_hl = search_music_library_at(
            &data_root,
            None,
            &SearchRequest {
                query: "PSYCHO",
                style: "",
                mood_filter: None,
                vocal_filter: None,
                era_hint: None,
                limit: 20,
                include_highlight_only_roots: false,
            },
        )
        .unwrap();
        assert!(!without_hl.iter().any(|h| h.title.contains("PSYCHO")));
    }

    #[test]
    fn real_local_library_smoke_test_if_present() {
        let candidate = Path::new("/Users/ruoshui/学习/字字动画/配音库");
        if !candidate.is_dir() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let (_, idx) = add_root_at(
            tmp.path(),
            &candidate.display().to_string(),
            LibraryRootPolicy::AutoAndManual,
            Some("真实配音库"),
        )
        .unwrap();
        assert!(
            idx.diagnostics.scan_duration_ms < 15_000,
            "Stage-0 scan took too long: {}ms",
            idx.diagnostics.scan_duration_ms
        );
        assert!(idx.diagnostics.deduped_copies > 0, "expected duplicate OST/BGM files deduped");
        assert!(idx.diagnostics.excluded_sfx_count > 0, "expected SFX folder excluded");
        let summary = summarize_index(&load_config_at(tmp.path()), &idx);
        assert!(summary.paired_song_count > 0, "expected paired song+instrumental entries");
        assert!(summary.instrumental_count > 100);
        assert!(summary.vocal_cn_count > 0 || summary.vocal_foreign_count > 0);
        // 确认没有任何音效目录的条目被标成 Music
        assert!(!idx
            .entries
            .iter()
            .any(|e| e.asset_kind == AssetKind::Music && e.path.contains("/音乐音效/音效/")));
        eprintln!(
            "[sound_library smoke] total={} music={} inst={} vocal_cn={} vocal_foreign={} paired={} excluded_sfx={} deduped={} encrypted={} archives={} scan_ms={}",
            summary.total_entries,
            summary.total_music,
            summary.instrumental_count,
            summary.vocal_cn_count,
            summary.vocal_foreign_count,
            summary.paired_song_count,
            summary.excluded_sfx_count,
            idx.diagnostics.deduped_copies,
            idx.diagnostics.unplayable_encrypted_count,
            idx.diagnostics.unextracted_archive_count,
            idx.diagnostics.scan_duration_ms
        );
    }

    fn write_test_tone_wav(path: &Path, seconds: u32) {
        let rate: u32 = 16000;
        let samples = rate * seconds;
        let data_bytes = samples * 2;
        let mut buf = Vec::with_capacity(44 + data_bytes as usize);
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        buf.extend_from_slice(b"WAVEfmt ");
        buf.extend_from_slice(&16u32.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&rate.to_le_bytes());
        buf.extend_from_slice(&(rate * 2).to_le_bytes());
        buf.extend_from_slice(&2u16.to_le_bytes());
        buf.extend_from_slice(&16u16.to_le_bytes());
        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&data_bytes.to_le_bytes());
        for i in 0..samples {
            let v = ((i as f32 * 0.05).sin() * 6000.0) as i16;
            buf.extend_from_slice(&v.to_le_bytes());
        }
        fs::write(path, buf).unwrap();
    }

    #[test]
    fn archive_generated_music_transcodes_tags_dedupes_and_safely_removes() {
        use crate::editor_core::model::{init_project_from_media, save_project_atomic, AudioClip, MediaAsset};
        let tools = crate::editor_core::ffmpeg::resolve_ffmpeg_tools().unwrap_or(FfmpegTools {
            ffmpeg_bin: PathBuf::from("ffmpeg"),
            ffprobe_bin: PathBuf::from("ffprobe"),
            encoder: "libx264".into(),
        });
        let tmp = tempfile::tempdir().unwrap();
        let data_root = tmp.path().join("data");
        let src_dir = tmp.path().join("src");
        let ext_dir = tmp.path().join("ext");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&ext_dir).unwrap();

        let master_wav = src_dir.join("job_abc.wav");
        let short_wav = src_dir.join("short.wav");
        let aligned_wav = src_dir.join("job_abc_aligned.wav");
        write_test_tone_wav(&master_wav, 16);
        write_test_tone_wav(&short_wav, 8);
        write_test_tone_wav(&aligned_wav, 16);

        // < 15s and *_aligned.wav must be skipped
        assert!(archive_generated_music_at(
            &data_root,
            &tools,
            &GeneratedMusicArchiveInput {
                source_wav_path: &short_wav,
                fingerprint_seed: "short-seed",
                series_title: Some("剧集A"),
                cue_title: Some("短过门"),
                profile_id: Some("suspense"),
                tension: Some("uneasy"),
                context_text: "古装仙侠 古琴 箫",
            },
        )
        .unwrap()
        .is_none());
        assert!(archive_generated_music_at(
            &data_root,
            &tools,
            &GeneratedMusicArchiveInput {
                source_wav_path: &aligned_wav,
                fingerprint_seed: "aligned-seed",
                series_title: Some("剧集A"),
                cue_title: Some("对齐版"),
                profile_id: Some("suspense"),
                tension: Some("uneasy"),
                context_text: "古装仙侠 古琴 箫",
            },
        )
        .unwrap()
        .is_none());

        // Valid >= 15s raw master archives as M4A with preserved tags
        let first_out = archive_generated_music_at(
            &data_root,
            &tools,
            &GeneratedMusicArchiveInput {
                source_wav_path: &master_wav,
                fingerprint_seed: "master-fp-1",
                series_title: Some("仙途迷踪"),
                cue_title: Some("暗流试探"),
                profile_id: Some("suspense"),
                tension: Some("uneasy"),
                context_text: "古装仙侠 古琴 箫",
            },
        )
        .unwrap()
        .expect("expected archived entry");
        assert!(first_out.newly_archived);
        let first = first_out.entry;
        assert!(first.is_managed_ai);
        assert_eq!(first.vocal_class, VocalClass::Instrumental);
        assert_eq!(first.era.as_deref(), Some("guzhuang"));
        assert!(first.mood_tags.iter().any(|m| m == "suspense"));
        assert!(first.instruments.iter().any(|i| i == "古琴"));
        assert!(first.instruments.iter().any(|i| i == "笛箫"));
        assert!(first.path.ends_with(".m4a"));
        assert!(first.path.contains("纯配乐_AI生成"));
        assert!(first.path.contains("古装国风"));
        assert!(first.path.contains("悬疑_suspense"));
        assert!(Path::new(&first.path).is_file());

        // Idempotent second call returns exact same bank_id with newly_archived = false
        let second_out = archive_generated_music_at(
            &data_root,
            &tools,
            &GeneratedMusicArchiveInput {
                source_wav_path: &master_wav,
                fingerprint_seed: "master-fp-1",
                series_title: Some("仙途迷踪"),
                cue_title: Some("暗流试探"),
                profile_id: Some("suspense"),
                tension: Some("uneasy"),
                context_text: "古装仙侠 古琴 箫",
            },
        )
        .unwrap()
        .unwrap();
        assert!(!second_out.newly_archived);
        let second = second_out.entry;
        assert_eq!(second.bank_id, first.bank_id);
        assert_eq!(second.path, first.path);

        // Full rescan preserves is_managed_ai and tags
        let rescanned = rescan_library_at(&data_root).unwrap();
        let found = rescanned
            .entries
            .iter()
            .find(|e| e.bank_id == first.bank_id)
            .unwrap();
        assert!(found.online);
        assert!(found.is_managed_ai);
        assert_eq!(found.vocal_class, VocalClass::Instrumental);
        assert_eq!(found.era.as_deref(), Some("guzhuang"));
        assert!(found.mood_tags.iter().any(|m| m == "suspense"));
        assert!(found.instruments.iter().any(|i| i == "古琴"));
        assert!(found.instruments.iter().any(|i| i == "笛箫"));
        assert_eq!(
            summarize_index(&load_config_at(&data_root), &rescanned).managed_ai_count,
            1
        );

        // Manual mount of managed sound-library or scoring-jobs is rejected
        assert!(validate_library_root(&default_managed_library_dir(&data_root).display().to_string(), &data_root).is_err());
        assert!(validate_library_root(&data_root.join("scoring-jobs").display().to_string(), &data_root).is_err());

        // External mounted track cannot be removed via remove_managed_entry_at
        let ext_mp3 = ext_dir.join("外部纯音乐.mp3");
        fs::write(&ext_mp3, b"external-readonly-audio").unwrap();
        let (_, idx_ext) = add_root_at(
            &data_root,
            &ext_dir.display().to_string(),
            LibraryRootPolicy::AutoAndManual,
            Some("外部库"),
        )
        .unwrap();
        let ext_entry = idx_ext
            .entries
            .iter()
            .find(|e| e.path.ends_with("外部纯音乐.mp3"))
            .unwrap();
        assert!(!ext_entry.is_managed_ai);
        assert!(remove_managed_entry_at(&data_root, ext_entry.bank_id).is_err());
        assert!(ext_mp3.is_file());

        // Deletion blocked while referenced by a project
        let proj_dir = data_root.join("projects/ep1");
        let raw_mp4 = tmp.path().join("ep1.mp4");
        fs::write(&raw_mp4, b"mp4").unwrap();
        let mut proj = init_project_from_media(
            Some("EP1".into()),
            MediaAsset {
                media_id: "m1".into(),
                path: raw_mp4.display().to_string(),
                duration_ms: 20_000,
                width: 854,
                height: 480,
                fps: 24.0,
                has_audio: true,
                size_bytes: 3,
                sha256_prefix: "p1".into(),
                source_clock: None,
                preview: None,
            },
        );
        proj.audio_clips.push(AudioClip {
            word_anchor: None,
            clip_id: "c1".into(),
            track_id: "a3".into(),
            label: "AI配乐".into(),
            path: first.path.clone(),
            start_ms: 0,
            duration_ms: 16_000,
            source_in_ms: 0,
            source_duration_ms: 16_000,
            speed: 1.0,
            volume: 1.0,
            muted: false,
            locked: false,
            fade_in_ms: 0,
            fade_out_ms: 0,
            gain_points: Vec::new(),
            subtitle_cue_id: None,
            voice_name: None,
            provider: Some("seed_audio_1_5".into()),
            stem_origin: Some("generated".into()),
            waveform_peaks: Vec::new(),
        });
        save_project_atomic(&proj_dir.join("project.hmproj.json"), &proj).unwrap();
        assert!(remove_managed_entry_at(&data_root, first.bank_id).is_err());
        assert!(Path::new(&first.path).is_file());

        // Unreference project and verify safe removal marks offline
        proj.audio_clips.clear();
        save_project_atomic(&proj_dir.join("project.hmproj.json"), &proj).unwrap();
        let (_, idx_after) = remove_managed_entry_at(&data_root, first.bank_id).unwrap();
        assert!(!Path::new(&first.path).exists());
        let removed = idx_after
            .entries
            .iter()
            .find(|e| e.bank_id == first.bank_id)
            .unwrap();
        assert!(!removed.online);
        assert!(removed.user_removed);
    }

    #[test]
    fn era_incompatibility_blocks_electronic_and_competition_cues_for_guzhuang() {
        let mk = |title: &str, era: Option<&str>, instruments: &[&str]| SoundAssetEntry {
            bank_id: 1,
            path: "/tmp/x.mp3".into(),
            root_path: "/tmp".into(),
            root_policy: LibraryRootPolicy::AutoAndManual,
            title: title.into(),
            aliases: vec![],
            size_bytes: 100,
            mtime_ms: 0,
            online: true,
            asset_kind: AssetKind::Music,
            vocal_class: VocalClass::Instrumental,
            paired_bank_id: None,
            is_short_stinger: false,
            mood_tags: vec!["epic".into()],
            era: era.map(ToString::to_string),
            channel: None,
            instruments: instruments.iter().map(|s| (*s).to_string()).collect(),
            intensity_bias: None,
            is_motif: false,
            is_official_fallback: false,
            is_managed_ai: false,
            user_removed: false,
            probed: false,
            probe_version: 0,
            probe_size_bytes: 0,
            probe_mtime_ms: 0,
            duration_ms: 90_000,
            active_start_ms: 0,
            active_end_ms: 90_000,
            bpm: None,
            energy_mean: 0.5,
            energy_peak: 0.8,
            climax_ms: 30_000,
            chorus_entry_ms: 30_000,
            pre_chorus_ms: 26_000,
            entries_ms: vec![],
            loop_start_ms: 0,
            loop_end_ms: 88_000,
            has_embedded_lyrics: false,
            pcm_hash_prefix: None,
        };
        assert!(is_incompatible_for_era(
            &mk("Collateral Damage (Epic Electronic Heroic Orchestral Music)", None, &["管弦乐", "电子"]),
            Some("guzhuang")
        ));
        assert!(is_incompatible_for_era(
            &mk("60秒战斗音乐_竞赛音乐-紧张刺激充满挑战", Some("guzhuang"), &[]),
            Some("guzhuang")
        ));
        assert!(!is_incompatible_for_era(
            &mk("[凤凰于飞] 危机与真相", Some("guzhuang"), &[]),
            Some("guzhuang")
        ));
    }

    #[test]
    fn refine_active_start_20ms_strips_sub_250ms_encoder_silence() {
        let mut pcm = vec![0i16; 8000]; // 500ms @ 16kHz
        for (i, s) in pcm.iter_mut().enumerate().skip(2240) {
            let t = i as f64 / 16_000.0;
            *s = ((2.0 * std::f64::consts::PI * 440.0 * t).sin() * 0.25 * 32767.0) as i16;
        }
        assert_eq!(refine_active_start_20ms(&pcm, 0, -15.0, 400), 140);

        let pcm_immediate: Vec<i16> = (0..8000)
            .map(|i| {
                let t = i as f64 / 16_000.0;
                ((2.0 * std::f64::consts::PI * 440.0 * t).sin() * 0.25 * 32767.0) as i16
            })
            .collect();
        assert_eq!(refine_active_start_20ms(&pcm_immediate, 0, -15.0, 400), 0);
    }

    #[test]
    fn compound_modern_period_umbrella_folder_classifies_modern_vs_period_accurately() {
        let (_, era_modern, _, _, _, _) =
            extract_tags("02_现代都市年代_纯配乐 01_悬疑潜伏 [漂白] 胡小鸥 - 促");
        assert_eq!(era_modern.as_deref(), Some("modern"));

        let (_, era_period_show, _, _, _, _) =
            extract_tags("02_现代都市年代_纯配乐 01_悬疑潜伏 [伪装者] 孟可 - 急促");
        assert_eq!(era_period_show.as_deref(), Some("period"));

        let (_, era_period_rural, _, _, _, _) =
            extract_tags("02_现代都市年代_纯配乐 07_温情甜宠 八零知青大院口琴");
        assert_eq!(era_period_rural.as_deref(), Some("period"));

        let (moods, era_gz, _, insts, _, _) =
            extract_tags("05_92部爆款提取_纯配乐 01_古装仙侠_纯配乐 09_史诗大气_觉醒决心 战鼓铜管弦乐长笛");
        assert_eq!(era_gz.as_deref(), Some("guzhuang"));
        assert!(moods.iter().any(|m| m == "epic"));
        assert!(insts.iter().any(|i| i == "鼓点"));
        assert!(insts.iter().any(|i| i == "铜管"));
        assert!(insts.iter().any(|i| i == "弦乐"));
        assert!(insts.iter().any(|i| i == "笛箫"));
    }

    #[test]
    fn extracted_92_drama_pure_ost_paths_classify_cleanly_as_instrumental_music() {
        let folders = vec![
            "05_92部爆款提取_纯配乐".to_string(),
            "02_现代都市_纯配乐".to_string(),
            "07_温情甜宠".to_string(),
        ];
        let stem = "微光暖忆_钢琴柔和弦乐";
        assert_eq!(classify_asset_kind(stem, &folders), AssetKind::Music);
        assert_eq!(
            classify_vocal_from_text(stem, &folders, false, LibraryRootPolicy::AutoAndManual),
            VocalClass::Instrumental
        );
    }
}
