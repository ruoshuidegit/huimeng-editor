//! 离线剧情情绪配乐引擎：
//! 1. 独立区分三类声音：剧情背景配乐 BGM / 剧情内音乐(diegetic) / 环境与动作音效；
//! 2. 反过度静音纠偏与局部留白窗口（避免因雨声/对白/音效把大量剧情段整段静音）；
//! 3. 五档独立配乐密度（与剪辑力度解耦）：diegetic_only / restrained / standard / dense / adaptive；
//! 4. 15+ 剧情功能曲库深度分析（BPM、能量、高潮点、循环点）、多样性反单调与缺失曲风报告。
use super::{
    automix::{compute_k_weighted_energy_bins_250ms, decode_clip_pcm_16k},
    dialogue::Ducking,
    dubbing::probe_audio_file,
    ffmpeg::FfmpegTools,
    model::{
        push_project_snapshot, stable_uuid, AudioClip, EditorError, ProjectFile, ScoreCue,
        ScorePlan, MAX_TRACK_CLIPS,
    },
    rhythm::{detect_pcm_onsets, fit_comb_tempo_candidates},
    scoring::{scoring_profiles, ScoringProfileSpec},
    script_context::{SceneDirection, ScriptContext, ScriptScene},
    sound_library::{self, SoundAssetEntry, VocalClass},
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    path::Path,
    sync::{Mutex, OnceLock},
    time::UNIX_EPOCH,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MusicDensity {
    DiegeticOnly,
    Restrained,
    Standard,
    Dense,
    Adaptive,
}

impl MusicDensity {
    pub fn from_str_opt(raw: Option<&str>) -> Option<Self> {
        match raw.map(str::trim)?.to_ascii_lowercase().as_str() {
            "diegetic_only" => Some(Self::DiegeticOnly),
            "restrained" => Some(Self::Restrained),
            "standard" => Some(Self::Standard),
            "dense" => Some(Self::Dense),
            "adaptive" => Some(Self::Adaptive),
            _ => None,
        }
    }

    pub fn resolve(
        override_raw: Option<&str>,
        project_setting: Option<&str>,
        _ctx: Option<&ScriptContext>,
    ) -> Self {
        Self::from_str_opt(override_raw)
            .or_else(|| Self::from_str_opt(project_setting))
            .unwrap_or(Self::Standard)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::DiegeticOnly => "diegetic_only",
            Self::Restrained => "restrained",
            Self::Standard => "standard",
            Self::Dense => "dense",
            Self::Adaptive => "adaptive",
        }
    }

    pub fn label_cn(self) -> &'static str {
        match self {
            Self::DiegeticOnly => "仅剧情内音乐",
            Self::Restrained => "克制配乐",
            Self::Standard => "标准短剧配乐",
            Self::Dense => "高密度配乐",
            Self::Adaptive => "AI 自适应",
        }
    }

    pub fn coverage_band(self, ctx: Option<&ScriptContext>) -> (f64, f64) {
        match self {
            Self::DiegeticOnly => (0.0, 1.0),
            Self::Restrained => (0.30, 0.50),
            Self::Standard => (0.60, 0.80),
            Self::Dense => (0.80, 0.95),
            Self::Adaptive => {
                let genre_text = ctx
                    .map(|c| {
                        format!("{} {} {} {}", c.edit_genre, c.genre, c.era, c.tone).to_lowercase()
                    })
                    .unwrap_or_default();
                // 92部爆款短剧实测覆盖率分档：
                // 甜宠/言情/豪门救赎 > 古装/权谋/动作/史诗 > 轻喜/年代 > 悬疑/惊悚/民俗(留20%+呼吸) > 都市快对白
                if ["甜宠", "言情", "恋爱", "豪门", "治愈", "救赎", "萌宝", "romance", "sweet"]
                    .iter()
                    .any(|k| genre_text.contains(k))
                {
                    (0.70, 0.90)
                } else if [
                    "古装", "古风", "权谋", "仙侠", "武侠", "宫廷", "宫斗", "动作", "史诗",
                    "action", "guofeng", "epic",
                ]
                .iter()
                .any(|k| genre_text.contains(k))
                {
                    (0.60, 0.82)
                } else if [
                    "suspense", "悬疑", "惊悚", "恐怖", "民俗", "规则", "怪谈", "犯罪", "推理",
                    "刑侦",
                ]
                .iter()
                .any(|k| genre_text.contains(k))
                {
                    (0.48, 0.72)
                } else if ["喜剧", "轻喜", "搞笑", "诙谐", "年代", "乡村", "家庭", "comedy"]
                    .iter()
                    .any(|k| genre_text.contains(k))
                {
                    (0.52, 0.75)
                } else if ["逆袭", "商战", "职场", "打脸", "都市", "现代", "urban", "modern"]
                    .iter()
                    .any(|k| genre_text.contains(k))
                {
                    (0.45, 0.68)
                } else {
                    (0.52, 0.75)
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SoundRole {
    DramaticBgm,
    DiegeticMusic,
    AmbientSfx,
    Silence,
}

impl SoundRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DramaticBgm => "dramatic_bgm",
            Self::DiegeticMusic => "diegetic_music",
            Self::AmbientSfx => "ambient_sfx",
            Self::Silence => "silence",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SilenceVerdict {
    ExplicitScriptSilence,
    LocalizedPause,
    OptionalBreath,
    UnjustifiedMixExcuse,
}

pub struct InferredEmotion {
    pub profile: &'static ScoringProfileSpec,
    pub dramatic_function: &'static str,
    pub intensity_ref: u8,
    pub feeling: String,
    pub evidence: String,
}

#[derive(Clone)]
pub struct PlannedEpisodeScene {
    pub start_ms: u64,
    pub end_ms: u64,
    pub music_start_ms: u64,
    pub music_end_ms: u64,
    pub title: String,
    pub feeling: String,
    pub profile: &'static ScoringProfileSpec,
    pub dramatic_function: &'static str,
    pub intensity_ref: u8,
    pub sound_role: SoundRole,
    pub silence_kind: &'static str,
    pub silence_reason: String,
    pub evidence: String,
    pub original_was_silence: bool,
    pub rectified: bool,
    pub local_silence_tail_ms: u64,
    pub local_silence_head_ms: u64,
}

fn signals(id: &str) -> &'static [&'static str] {
    match id {
        "lament" => &[
            "对不起", "求你", "求求", "舍不得", "再见", "难过", "痛苦", "失去", "委屈", "连守住",
            "懒得", "可怜", "后悔", "无奈", "低声", "绝望", "崩溃", "离别", "哭", "悲伤", "心疼",
            "伤心", "虐恋", "钢琴", "sad", "farewell", "emotional", "piano",
        ],
        "quiet" => &[
            "想念", "想你", "口粮", "父亲", "母亲", "爹娘", "儿时", "想家", "回家", "我爱", "拥抱",
            "别怕", "小时候", "往事", "喜欢你", "思念", "温暖", "温情", "治愈", "甜宠", "恋爱",
            "从前", "曾经", "warm", "romantic", "romance",
        ],
        "standoff" => &[
            "住手", "可恶", "逼我", "放开", "别动", "敢", "滚", "威胁", "闭嘴", "混蛋", "你欺",
            "可笑", "太甚", "废物", "废柴", "也配", "怒", "讨债", "没用", "嘲讽", "愤恨", "压迫",
            "警告", "禁止", "规则", "僵持", "对峙", "暗黑", "阴谋", "低鸣", "恐怖", "angry",
            "drone", "oppressive", "dark",
        ],
        "suspense" => &[
            "为什么", "怎么会", "怎么可能", "是谁", "到底", "难道", "诡异", "究竟", "不对劲",
            "怀疑", "不安", "？", "疑惑", "悬疑", "惊悚", "神秘", "白雾", "迷雾", "雨夜", "转冷",
            "回忆", "光幕", "怪影", "黑泥", "后视镜", "调查", "脉冲", "mystery", "suspense",
            "pulse", "thriller", "eerie", "horror",
        ],
        "vigilance" => &[
            "害怕", "小心", "冷静", "有人", "暴露", "不能让", "灭口", "忍住", "恐惧", "紧张",
            "忍。", "恐慌", "慌张", "警惕", "戒备", "招手", "来客", "车尾", "脚步声", "结尾悬念",
            "暗藏", "fear", "vigilance", "tension",
        ],
        "resolve" => &[
            "一定要", "一定会", "坚持", "必须", "继续忍", "我发誓", "路就在", "必定", "绝不",
            "不会再", "我要", "我能", "终于", "不认命", "记住", "决不", "发誓", "我来", "振作",
            "坚决", "不放弃", "hope", "resolve",
        ],
        "chase" => &[
            "快跑", "别跑", "追上", "冲啊", "杀啊", "快走", "拦住", "跑不了", "激动", "急促",
            "提速", "摆脱", "袭车", "袭击", "追逐", "追击", "动作", "高燃", "热血", "冲阵",
            "卡点", "飙车", "action", "chase", "pursuit",
        ],
        "ambush" => &[
            "救命", "快躲", "快闪", "来袭", "突变", "来不及", "爆炸", "惊慌", "突发", "危急关头",
            "亮刀", "持刀", "抢车", "求救", "尖叫", "撞击", "吞没", "突袭", "危机", "险境",
            "danger", "ambush", "crisis",
        ],
        "reversal" => &[
            "居然", "竟然", "没想到", "突破", "瓶颈", "意外", "原来是", "真相", "居然是",
            "反击", "报仇", "复仇", "血债", "逆转", "震惊", "惊讶", "反杀", "反转", "打脸",
            "爽剧", "高能", "破解", "破局", "另辟蹊径", "收刀", "拔下钥匙", "reveal", "reversal",
        ],
        "epic" => &[
            "发现", "奇迹", "珍贵", "宝藏", "奇遇", "惊喜", "传说", "觉醒", "降临", "天地",
            "壮阔", "震撼", "惊叹", "史诗", "异界", "宏大", "epic",
        ],
        "lively" => &[
            "开心", "太好了", "高兴", "哈哈", "快乐", "好笑", "笑声", "喜悦", "兴奋", "俏皮",
            "诙谐", "张扬", "搞笑", "喜剧", "反差", "舞曲", "起舞", "机智", "嘴硬", "笑请",
            "happy", "comedy", "lively", "dance",
        ],
        _ => &["平静", "闲聊", "轻松", "日常", "daily"],
    }
}

fn relevance(text: &str, p: &ScoringProfileSpec) -> u32 {
    p.keywords
        .iter()
        .chain(signals(p.id))
        .filter(|v| text.contains(**v))
        .map(|v| if v.chars().count() == 1 { 1 } else { 3 })
        .sum()
}

pub fn looks_like_diegetic_track_name(name: &str) -> bool {
    let low = name.to_ascii_lowercase();
    const DIEGETIC_TRACK_HINTS: &[&str] = &[
        "drive", "舞曲", "社会摇", "车载", "片头冲阵", "电台", "收音机", "酒吧", "dj", "disco",
        "bgm_diegetic", "diegetic", "喇叭",
    ];
    DIEGETIC_TRACK_HINTS.iter().any(|k| low.contains(k))
}

pub fn is_diegetic_scene(scene: &ScriptScene, dir: Option<&SceneDirection>) -> bool {
    if let Some(d) = dir {
        if d.sound_role.as_deref() == Some("diegetic_music") {
            return true;
        }
        if d.sound_role.as_deref() == Some("dramatic_bgm") {
            return false;
        }
    }
    let text = format!(
        "{} {} {} {} {}",
        scene.title,
        scene.mood,
        dir.map(|d| d.beat.as_str()).unwrap_or(""),
        dir.map(|d| d.edit_hint.as_str()).unwrap_or(""),
        dir.map(|d| d.music_reason.as_str()).unwrap_or(""),
    )
    .to_lowercase();
    const DIEGETIC_SCENE_HINTS: &[&str] = &[
        "车载音响", "车载舞曲", "开音响", "音响开启", "车顶响起舞曲", "响起舞曲", "社会摇",
        "随拍起舞", "随音乐起舞", "跟着鼓点", "收音机", "酒吧音乐", "放歌", "播放音乐",
        "现场乐队", "角色播放", "diegetic", "dj",
    ];
    DIEGETIC_SCENE_HINTS.iter().any(|k| text.contains(k))
}

pub fn assess_silence_justification(
    scene: &ScriptScene,
    dir: Option<&SceneDirection>,
) -> SilenceVerdict {
    let Some(d) = dir else {
        return SilenceVerdict::OptionalBreath;
    };
    if d.silence_kind.as_deref() == Some("full_silence") {
        return SilenceVerdict::ExplicitScriptSilence;
    }
    if let Some(ref win) = d.silence_window {
        if win.mode == "whole" {
            return SilenceVerdict::ExplicitScriptSilence;
        }
        if matches!(win.mode.as_str(), "head" | "tail" | "range") {
            return SilenceVerdict::LocalizedPause;
        }
    }
    let combined = format!(
        "{} {} {} {} {} {}",
        scene.title,
        scene.mood,
        d.beat,
        d.edit_hint,
        d.music_reason,
        d.silence_reason.as_deref().unwrap_or(""),
    );
    const EXPLICIT_FORBID: &[&str] = &[
        "剧本明确要求无配乐",
        "明确要求无配乐",
        "强制无配乐",
        "纯静音",
        "禁止配乐",
        "完全静音",
    ];
    if EXPLICIT_FORBID.iter().any(|k| combined.contains(k)) {
        return SilenceVerdict::ExplicitScriptSilence;
    }

    // 仅以混音/音效/对白冲突作为理由（如雨声、引擎、脚步、金属摩擦、刀/钥匙声、避免遮住对白/旁白/字幕）
    // 属于混音与人声闪避职责，不是把整场设为 silence 的正当理由。
    const MIX_EXCUSES: &[&str] = &[
        "保留雨声",
        "避免音乐遮住",
        "遮住说话",
        "遮住对白",
        "内心旁白",
        "多余字幕",
        "计时表",
        "金属摩擦",
        "推动切点",
        "突出钥匙",
        "门锁响声",
        "刀掉落",
        "撞击声",
        "嘴硬台词",
        "台词连续",
        "保留原声",
    ];
    const PAUSE_CUES: &[&str] = &[
        "音乐退下",
        "保留停顿",
        "反转前停顿",
        "惊吓前",
        "制造真空",
        "只留脚步声",
        "呼吸",
        "突然停掉",
        // 92部爆款短剧实测物理音效切歌/留白触发器：
        "碎瓷",
        "捏碎",
        "关门闷响",
        "摔盆",
        "砸椅",
        "拍桌",
        "踹门",
        "拔刀",
        "出鞘",
        "顿地",
        "闪白",
        "骤停",
        "心跳重低音",
        "真空留白",
    ];

    let has_mix_excuse = MIX_EXCUSES.iter().any(|k| combined.contains(k));
    let has_pause_cue = PAUSE_CUES.iter().any(|k| combined.contains(k));
    if d.silence_kind.as_deref() == Some("no_bgm") && !has_mix_excuse {
        let has_reason = d
            .silence_reason
            .as_deref()
            .is_some_and(|r| !r.trim().is_empty() && r.trim() != "无需留白");
        if has_reason {
            return SilenceVerdict::ExplicitScriptSilence;
        }
    }
    let has_high_drama = d.conflict_level.unwrap_or(0) >= 45
        || d.suspense_level.unwrap_or(0) >= 50
        || d.action_level.unwrap_or(0) >= 45
        || [
            "紧张", "反转", "压迫", "惊悚", "恐怖", "危机", "追", "袭", "亮刀", "抢", "诡异",
            "不安", "警惕", "悬疑", "转冷", "杀", "怒", "险",
        ]
        .iter()
        .any(|k| scene.mood.contains(k) || d.beat.contains(k) || scene.title.contains(k));

    if has_pause_cue {
        // 明确要求“音乐退下 + 保留停顿”的短停顿或系统宣读转场可作呼吸留白；
        // 带有悬疑/不安/脚步/呼吸的结尾或长段则优先用“局部留白窗口”（保留前段铺垫 + 尾段骤停留呼吸）。
        if combined.contains("音乐退下") && d.preserve_pause {
            return SilenceVerdict::OptionalBreath;
        }
        return SilenceVerdict::LocalizedPause;
    }

    if d.preserve_pause
        && !has_high_drama
        && (scene.title.contains("留白") || scene.mood.contains("留白") || scene.mood.contains("静默"))
    {
        return SilenceVerdict::OptionalBreath;
    }

    if has_mix_excuse || has_high_drama {
        return SilenceVerdict::UnjustifiedMixExcuse;
    }

    if d.preserve_pause && d.pace == "calm" {
        SilenceVerdict::OptionalBreath
    } else {
        SilenceVerdict::UnjustifiedMixExcuse
    }
}

pub fn dramatic_function_for(profile_id: &str, text: &str, is_ending: bool) -> &'static str {
    if is_ending
        && ["不安", "悬疑", "诡异", "后视镜", "缓缓", "走向", "阴影", "尾声", "未完", "冷笑", "眼神"]
            .iter()
            .any(|k| text.contains(k))
    {
        return "结尾悬念";
    }
    // 明确欢快/舞曲/搞笑/反差基调时，不被台词中顺带提及的“诡异/怪物”抢占为惊悚
    if profile_id == "lively"
        && ["欢快", "搞笑", "诙谐", "反差", "舞曲", "起舞", "俏皮", "喜剧", "潮"]
            .iter()
            .any(|k| text.contains(k))
    {
        if ["危局", "诡异", "冲阵", "怪影", "黑泥", "丧尸"]
            .iter()
            .any(|k| text.contains(k))
        {
            return "反差喜剧";
        }
        return "搞笑";
    }
    if ["恐怖", "黑泥", "空壳", "怪影", "厉鬼", "阴森", "毛骨悚然"]
        .iter()
        .any(|k| text.contains(k))
    {
        return "恐怖";
    }
    if ["惊悚", "诡异", "招手", "脚步声", "呼吸", "毛骨"]
        .iter()
        .any(|k| text.contains(k))
    {
        return "惊悚";
    }
    if ["亮刀", "持刀", "求救", "抢车", "危机", "吞没", "险境", "绝境"]
        .iter()
        .any(|k| text.contains(k))
    {
        return "危机";
    }
    if ["压迫", "禁止", "警告", "规则", "倒计时", "对峙"]
        .iter()
        .any(|k| text.contains(k))
    {
        return "压迫";
    }
    if ["白雾", "迷雾", "异界", "神秘", "光幕", "消失"]
        .iter()
        .any(|k| text.contains(k))
    {
        return "神秘";
    }
    match profile_id {
        "suspense" => "悬疑",
        "vigilance" => if is_ending { "结尾悬念" } else { "惊悚" },
        "ambush" => "危机",
        "chase" => if text.contains("热血") { "热血" } else { "追逐" },
        "standoff" => "压迫",
        "reversal" => "反转",
        "lively" => "搞笑",
        "lament" => "悲伤",
        "quiet" => "温情",
        "epic" => "史诗",
        "resolve" => "热血",
        _ => "日常",
    }
}

fn is_light_comedy_or_satire_tone(p: &ProjectFile) -> bool {
    let ctx_text = p
        .script_context
        .as_ref()
        .map(|c| format!("{} {} {} {}", c.edit_genre, c.genre, c.tone, c.style).to_lowercase())
        .unwrap_or_default();
    let combined = format!("{ctx_text} {}", p.name.to_lowercase());
    let is_light = p
        .script_context
        .as_ref()
        .is_some_and(|c| c.edit_genre == "comedy")
        || [
            "轻喜", "喜剧", "搞笑", "诙谐", "俏皮", "沙雕", "年代爽剧", "反差打脸", "comedy",
        ]
        .iter()
        .any(|k| combined.contains(k));
    let is_dark_genre = ["惊悚", "恐怖", "规则怪谈", "凶案", "悬疑惊悚", "暗黑", "虐恋"]
        .iter()
        .any(|k| combined.contains(k));
    is_light && !is_dark_genre
}

fn has_genuine_tragedy_cue(text: &str) -> bool {
    [
        "死亡", "丧母", "丧父", "去世", "抢救", "诀别", "葬礼", "灵堂", "血案", "殉职", "绝症",
        "病危", "祭奠", "遗书", "殉情", "阴阳两隔",
    ]
    .iter()
    .any(|k| text.contains(k))
}

pub fn infer_scene_emotion_profile(
    p: &ProjectFile,
    scene: &ScriptScene,
    start_ms: u64,
    end_ms: u64,
) -> InferredEmotion {
    let profiles = scoring_profiles();
    let dir = scene.direction.as_ref();
    let total = p.total_duration_ms().max(1);
    let is_ending = end_ms >= total.saturating_sub(2_000) && start_ms >= total * 70 / 100;

    // 汇总场次标题、情绪、节拍、意图、剪辑提示、转折、台词与标记
    let mut text = format!(
        "{} {} {} {} {} {} {} {}",
        scene.title,
        scene.mood,
        dir.map(|d| d.beat.as_str()).unwrap_or(""),
        dir.map(|d| d.intent.as_str()).unwrap_or(""),
        dir.map(|d| d.edit_hint.as_str()).unwrap_or(""),
        dir.map(|d| d.music_reason.as_str()).unwrap_or(""),
        dir.and_then(|d| d.story_function.as_deref()).unwrap_or(""),
        dir.and_then(|d| d.emotion_turn.as_deref()).unwrap_or(""),
    );
    let mut emphasis = 0u32;
    for cue in p
        .subtitles
        .iter()
        .filter(|s| s.start_ms < end_ms && s.end_ms > start_ms)
    {
        text.push(' ');
        text.push_str(&cue.text);
        if cue.text.contains(['！', '!']) {
            emphasis += 1;
        }
    }
    for m in p.markers.iter().filter(|m| m.at_ms >= start_ms && m.at_ms < end_ms) {
        text.push(' ');
        text.push_str(&m.label);
    }
    let low = text.to_lowercase();

    // 若剧本原本就给出了非 silence 的有效 profile，优先尊重它并补充 dramatic_function。
    if let Some(d) = dir {
        if d.music_profile != "silence" {
            if let Some(sp) = profiles.iter().find(|v| v.id == d.music_profile) {
                let df = dramatic_function_for(sp.id, &text, is_ending);
                return InferredEmotion {
                    profile: sp,
                    dramatic_function: df,
                    intensity_ref: d.intensity.clamp(15, 100),
                    feeling: scene.mood.clone(),
                    evidence: format!("剧本 · {} · {}", scene.title, d.music_reason),
                };
            }
        }
    }

    // 针对被错误标为 silence（或缺失 direction）的场次，按剧情语义、张力与节奏推断真实情绪画像。
    let mut weights = vec![0u32; profiles.len()];
    for (i, sp) in profiles.iter().enumerate() {
        weights[i] += relevance(&low, sp) * 2;
        weights[i] += relevance(&scene.mood.to_lowercase(), sp) * 5;
        weights[i] += relevance(&scene.title.to_lowercase(), sp) * 3;
    }
    let mut boost = |pid: &str, w: u32| {
        if let Some(idx) = profiles.iter().position(|sp| sp.id == pid) {
            weights[idx] += w;
        }
    };

    // 语义组合加权（通用剧情模式，非针对单一剧本）
    if ["袭车", "袭击", "摆脱", "追击", "追逐", "狂奔", "逃命", "飙车"]
        .iter()
        .any(|k| text.contains(k))
    {
        boost("chase", 18);
    }
    if ["亮刀", "持刀", "抢车", "偷袭", "突袭", "致命", "暗算"]
        .iter()
        .any(|k| text.contains(k))
    {
        boost("reversal", 16);
        boost("ambush", 14);
    }
    if ["反转", "反杀", "拔下钥匙", "关门", "破局", "破解", "另辟蹊径", "收刀"]
        .iter()
        .any(|k| text.contains(k))
    {
        if ["笑请", "嘴硬", "诙谐", "机智", "搞笑", "逗趣", "反差"]
            .iter()
            .any(|k| text.contains(k))
        {
            boost("lively", 10);
            boost("vigilance", 12);
        } else {
            boost("reversal", 18);
        }
    }
    if ["禁止", "警告", "压迫", "对峙", "僵持", "威胁", "规则"]
        .iter()
        .any(|k| text.contains(k))
    {
        boost("standoff", 14);
        boost("suspense", 8);
    }
    if ["转冷", "雨夜", "白雾", "迷雾", "光幕", "回忆", "不安", "悬疑", "诡异", "招手"]
        .iter()
        .any(|k| text.contains(k))
    {
        boost("suspense", 14);
    }
    if is_ending && ["不安", "悬疑", "诡异", "后视镜", "缓缓", "走向", "阴影"]
        .iter()
        .any(|k| text.contains(k))
    {
        boost("vigilance", 20);
    }

    // 结合显式冲突/悬念/动作数值加权
    if let Some(d) = dir {
        if d.action_level.unwrap_or(0) >= 70 {
            boost("chase", 10);
            boost("ambush", 8);
        }
        if d.conflict_level.unwrap_or(0) >= 75 {
            boost("reversal", 8);
            boost("standoff", 8);
        }
        if d.suspense_level.unwrap_or(0) >= 65 {
            boost("suspense", 10);
            boost("vigilance", 8);
        }
    }

    // 叙事基调优先于单句词面（92部短剧及 19 集直审规则）：
    // 轻喜/反差打脸剧即使出现争吵斥责字眼，非真实生死悲剧不得误切入悲情苦情或压抑对峙。
    if is_light_comedy_or_satire_tone(p) && !has_genuine_tragedy_cue(&text) {
        let has_lethal = ["杀意", "持刀", "亮刀", "灭口", "暗算", "血案", "致命", "刺杀"]
            .iter()
            .any(|k| text.contains(k));
        if !has_lethal {
            if ["打脸", "反转", "反杀", "装傻", "护短", "吃瘪", "揭穿", "亮明身份"]
                .iter()
                .any(|k| text.contains(k))
            {
                boost("reversal", 12);
                boost("lively", 10);
            } else {
                boost("lively", 12);
            }
        }
        if let Some(idx) = profiles.iter().position(|sp| sp.id == "lament") {
            weights[idx] = 0;
        }
        if !has_lethal {
            if let Some(idx) = profiles.iter().position(|sp| sp.id == "standoff") {
                weights[idx] /= 3;
            }
        }
    }

    let best_idx = weights
        .iter()
        .enumerate()
        .filter(|(_, &w)| w > 0)
        .max_by_key(|(_, &w)| w)
        .map(|(i, _)| i)
        .unwrap_or_else(|| {
            // 仍无命中时，按题材与叙事位置平滑回退
            let genre = p
                .script_context
                .as_ref()
                .map(|c| c.edit_genre.as_str())
                .unwrap_or("drama");
            let fallback_id = match genre {
                "suspense" => if is_ending { "vigilance" } else { "suspense" },
                "action" => "chase",
                "comedy" => "lively",
                "romance" => "quiet",
                _ => "suspense",
            };
            profiles
                .iter()
                .position(|sp| sp.id == fallback_id)
                .unwrap_or(profiles.len() - 1)
        });
    let profile = &profiles[best_idx];
    let dramatic_function = dramatic_function_for(profile.id, &text, is_ending);

    // 推算情绪强度参考值（不等同于音量！）
    let base_intensity: u8 = match profile.id {
        "ambush" => 88,
        "chase" => 85,
        "reversal" => 82,
        "standoff" => 60,
        "vigilance" => if is_ending { 76 } else { 58 },
        "suspense" => if text.contains("雨夜") || text.contains("回忆") || text.contains("转冷") {
            32
        } else if text.contains("光幕") || text.contains("规则") {
            40
        } else {
            55
        },
        "epic" => 78,
        "lively" => 65,
        "resolve" => 64,
        "lament" => 35,
        "quiet" => 32,
        _ => 42,
    };
    let max_metric = dir
        .map(|d| {
            d.conflict_level
                .unwrap_or(0)
                .max(d.suspense_level.unwrap_or(0))
                .max(d.action_level.unwrap_or(0))
        })
        .unwrap_or(0);
    let pace_adj: i32 = match dir.map(|d| d.pace.as_str()) {
        Some("fast") => 6,
        Some("calm") => -8,
        _ => 0,
    };
    let intensity_ref = if max_metric > 0 {
        ((base_intensity as i32 + max_metric as i32) / 2 + pace_adj).clamp(20, 96) as u8
    } else {
        (base_intensity as i32 + pace_adj + (emphasis.min(2) as i32) * 3).clamp(20, 96) as u8
    };

    InferredEmotion {
        profile,
        dramatic_function,
        intensity_ref,
        feeling: scene.mood.clone(),
        evidence: format!(
            "情绪曲线纠偏 · {} · {}（{}，参考强度 {}）",
            scene.title, dramatic_function, profile.name, intensity_ref
        ),
    }
}

pub struct Mood {
    pub profile: &'static ScoringProfileSpec,
    pub intensity: f64,
    pub evidence: String,
    pub feeling: String,
}

const SILENCE: ScoringProfileSpec = ScoringProfileSpec {
    id: "silence",
    name: "留白 · 仅原声",
    tempo: "",
    default_tension: "",
    texture: "",
    players: "",
    colour: "",
    keywords: &[],
};

pub fn infer(p: &ProjectFile, start: u64, end: u64) -> Mood {
    let profiles = scoring_profiles();
    // 单段查询保持与现有单测兼容：剧本已明确类别时直接返回；整集规划由 plan_episode_scenes 做全局反过度静音纠偏。
    if let Some(scene) = super::script_context::current(p).and_then(|s| s.scene_at(p, start)) {
        if let Some(direction) = &scene.direction {
            let profile = profiles
                .iter()
                .find(|v| v.id == direction.music_profile)
                .unwrap_or(&SILENCE);
            return Mood {
                profile,
                intensity: f64::from(direction.intensity) / 100.,
                feeling: scene.mood.clone(),
                evidence: format!("剧本 · {} · {}", scene.title, direction.music_reason),
            };
        }
    }
    // 无剧本时沿用素材模式；这里不读取任何剧本文本。
    let mut weights = vec![0u32; profiles.len()];
    let mut evidence = vec![];
    let mut window_text = String::new();
    let mut emphasis = 0;
    let mut line_count = 0;
    let mut add = |raw: &str, weight: u32| {
        let text = raw.to_lowercase();
        for (i, profile) in profiles.iter().enumerate() {
            weights[i] += relevance(&text, profile) * weight;
        }
    };
    for cue in p
        .subtitles
        .iter()
        .filter(|s| s.start_ms < end && s.end_ms > start)
    {
        window_text.push(' ');
        window_text.push_str(&cue.text);
        line_count += 1;
        let punct = cue.text.contains(['！', '!']);
        if punct {
            emphasis += 1;
        }
        add(
            &cue.text,
            if punct {
                4
            } else if cue.role == "narration" {
                1
            } else {
                2
            },
        );
        if cue.text.contains("？！") || cue.text.contains("！？") {
            add("震惊", 4);
        }
    }
    if line_count > 0 {
        evidence.push(format!("{line_count} 句台词"));
    }
    let mut overlay = false;
    for ov in p
        .overlays
        .iter()
        .filter(|o| o.start_ms < end && o.end_ms > start)
    {
        add(&ov.text, 5);
        if let Some(design) = &ov.design {
            for v in design.fields.values() {
                add(v, 2);
            }
        }
        overlay = true;
    }
    if overlay {
        evidence.push("剧情包装".to_string());
    }
    let mut marker = false;
    for m in p
        .markers
        .iter()
        .filter(|m| m.at_ms >= start && m.at_ms < end)
    {
        add(&m.label, 7);
        marker = true;
    }
    if marker {
        evidence.push("标记".to_string());
    }
    let shots = p.last_analysis.as_ref().map_or(0, |a| {
        a.shots
            .iter()
            .filter(|s| s.start_ms >= start && s.start_ms < end)
            .count()
    });
    let rapid = shots > 1 && end.saturating_sub(start) / (shots as u64) < 2200;
    if rapid {
        add("追逐", 1);
        evidence.push("快切".to_string());
    }
    if emphasis >= 2 && line_count >= 3 {
        add("激动", 1);
    }
    if is_light_comedy_or_satire_tone(p) && !has_genuine_tragedy_cue(&window_text) {
        if let Some(idx) = profiles.iter().position(|sp| sp.id == "lament") {
            weights[idx] = 0;
        }
        let has_lethal = ["杀意", "持刀", "亮刀", "灭口", "暗算", "血案", "致命", "刺杀"]
            .iter()
            .any(|k| window_text.contains(k));
        if !has_lethal {
            if let Some(idx) = profiles.iter().position(|sp| sp.id == "standoff") {
                if weights[idx] > 0 {
                    weights[idx] /= 3;
                    if ["打脸", "反转", "反杀", "装傻", "护短", "吃瘪", "揭穿", "亮明身份"]
                        .iter()
                        .any(|k| window_text.contains(k))
                    {
                        if let Some(r_idx) = profiles.iter().position(|sp| sp.id == "reversal") {
                            weights[r_idx] += 8;
                        }
                    } else if let Some(l_idx) = profiles.iter().position(|sp| sp.id == "lively") {
                        weights[l_idx] += 8;
                    }
                }
            }
        }
    }
    if weights.iter().all(|v| *v == 0) {
        for (i, profile) in profiles.iter().enumerate() {
            weights[i] = relevance(&p.name, profile);
        }
        if weights.iter().any(|v| *v > 0) {
            evidence.push("片名".to_string());
        }
    }
    let total_dur = p.total_duration_ms().max(1);
    let fallback_idx = if weights.iter().all(|v| *v == 0) {
        // 无关键词对白严禁回落到喜剧 `daily`，改按题材与叙事弧推进保持整集连贯基调
        let preferred = if rapid {
            "chase"
        } else {
            infer_default_dramatic_profile(p, start, total_dur)
        };
        evidence.push("叙事基调推进".to_string());
        profiles
            .iter()
            .position(|sp| sp.id == preferred)
            .unwrap_or(profiles.len() - 1)
    } else {
        profiles.len() - 1
    };
    let index = weights
        .iter()
        .enumerate()
        .filter(|(_, v)| **v > 0)
        .max_by_key(|(_, v)| **v)
        .map(|(idx, _)| idx)
        .unwrap_or(fallback_idx);
    let profile = &profiles[index];
    let energy: f64 = match profile.id {
        "lament" | "quiet" => 0.19,
        "suspense" | "vigilance" => 0.36,
        "resolve" | "lively" => 0.62,
        "epic" | "reversal" => 0.81,
        "ambush" | "chase" => 0.94,
        "standoff" => 0.68,
        _ => 0.41,
    };
    if evidence.is_empty() {
        evidence.push("缺少情绪线索 · 中性铺底".to_string());
    }
    let feeling = match profile.id {
        "quiet" => "思念",
        "lament" => "失落",
        "standoff" => "愤怒",
        "ambush" => "惊慌",
        "chase" => "急切",
        "suspense" => "疑虑",
        "vigilance" => "警惕",
        "epic" => "震撼",
        "lively" => "欣喜",
        "reversal" => "惊愕",
        "resolve" => "坚定",
        _ => "平静",
    };
    Mood {
        profile,
        feeling: feeling.to_owned(),
        intensity: (energy + 0.045 * (emphasis.min(3) as f64)).min(1.),
        evidence: evidence.join(" · "),
    }
}

/// 综合剧本（era/genre/style/tone/title）、项目名与字幕前 40 句识别题材时代，
/// 修复“科幻校园/机甲校园/公路怪谈/无剧本秦宫/大乾战争”时代识别失效导致的跨年代串曲。
pub fn infer_era_hint(p: &ProjectFile, script: Option<&ScriptContext>) -> Option<&'static str> {
    let mut parts: Vec<String> = vec![p.name.clone()];
    if let Some(sc) = script {
        parts.push(sc.era.clone());
        parts.push(sc.genre.clone());
        parts.push(sc.style.clone());
        parts.push(sc.tone.clone());
        for scene in sc.scenes.iter().take(12) {
            parts.push(scene.title.clone());
        }
    }
    for sub in p.subtitles.iter().take(40) {
        parts.push(sub.text.clone());
    }
    let text = parts.join(" ").to_lowercase();
    const GUZHUANG_KW: &[&str] = &[
        "古装", "仙侠", "修仙", "古风", "宫廷", "宫斗", "武侠", "宅斗", "古代", "朝堂",
        "皇上", "朕", "殿下", "王爷", "丞相", "奴才", "将军", "末将", "陛下", "太后",
        "皇后", "御书房", "江湖", "大乾", "大秦", "大雍", "赵高", "李斯", "悍卒", "世子",
        "娘娘", "公公", "朕旨", "宗门", "炼丹",
    ];
    const PERIOD_KW: &[&str] = &[
        "年代", "民国", "乡村", "农村", "谍战", "军阀", "八零", "七零", "九零", "知青", "大帅",
        "督军", "大院", "生产队", "公社", "供销社", "粮票", "彩礼", "赶海", "林场", "北大荒",
        "军婚", "村口", "乡土",
    ];
    const MODERN_KW: &[&str] = &[
        "现代", "都市", "总裁", "豪门", "霸总", "科幻", "机甲", "校园", "异能", "公路",
        "国道", "规则怪谈", "职场", "医院", "警察", "手机", "微信", "外卖", "高铁", "汽车",
        "教授", "宿舍", "同学", "公司", "老板", "赛博", "太空", "飞船", "警局", "直播间",
    ];
    let gz_hits = GUZHUANG_KW.iter().filter(|k| text.contains(**k)).count();
    let pe_hits = PERIOD_KW.iter().filter(|k| text.contains(**k)).count();
    let mo_hits = MODERN_KW.iter().filter(|k| text.contains(**k)).count();
    if mo_hits > gz_hits && mo_hits >= pe_hits && mo_hits > 0 {
        Some("modern")
    } else if gz_hits > mo_hits && gz_hits >= pe_hits && gz_hits > 0 {
        Some("guzhuang")
    } else if pe_hits > 0 {
        Some("period")
    } else {
        None
    }
}

fn looks_like_ancient_track_name(name: &str) -> bool {
    let low = name.to_lowercase();
    [
        "古风", "古装", "国风", "宫廷", "宫斗", "宅斗", "仙侠", "修仙", "武侠", "江湖",
        "凤凰于飞", "一念关山", "大梦归离", "墨雨云间", "卿卿日常", "莲花楼", "琅琊榜",
        "庆余年", "延禧攻略", "古相思曲", "大奉打更人", "春闺梦里人", "宫女扶摇录",
    ]
    .iter()
    .any(|kw| low.contains(kw))
}

fn looks_like_modern_pop_track_name(name: &str) -> bool {
    let low = name.to_lowercase();
    [
        "che'nelle", "destiny", "remix", "edm", "dj", "电音", "赛博", "hiphop", "hip-hop", "rap",
        "electronic", "synth", "cyber", "techno", "dubstep", "trap",
        "竞赛", "激烈竞争", "竞技", "电竞", "体育", "运动", "广告", "宣传片", "科技", "未来",
        "抖音", "神曲", "热歌", "社会摇", "蹦迪",
    ]
    .iter()
    .any(|kw| low.contains(kw))
}

fn infer_default_dramatic_profile(p: &ProjectFile, start: u64, total_dur: u64) -> &'static str {
    let ratio = start as f64 / total_dur.max(1) as f64;
    let name_low = p.name.to_lowercase();
    let is_light_show = ["甜宠", "喜剧", "轻喜", "搞笑", "萌宝", "日常"]
        .iter()
        .any(|kw| name_low.contains(kw))
        && !["惊悚", "恐怖", "怪谈", "权谋", "战", "悍卒", "赵高", "悬疑"]
            .iter()
            .any(|kw| name_low.contains(kw));
    if is_light_show {
        if ratio < 0.20 { "daily" } else { "lively" }
    } else if ratio < 0.18 {
        "vigilance"
    } else if ratio < 0.42 {
        "suspense"
    } else if ratio < 0.68 {
        "standoff"
    } else if ratio < 0.85 {
        "reversal"
    } else {
        "resolve"
    }
}

/// 整集全剧情绪曲线规划 + 反过度静音纠偏 + 五档配乐密度校准 + 局部留白窗口。
pub fn plan_episode_scenes(p: &ProjectFile, density: MusicDensity) -> Vec<PlannedEpisodeScene> {
    let total = p.total_duration_ms();
    if total == 0 {
        return Vec::new();
    }
    let ctx = super::script_context::current(p);
    let (min_cov, max_cov) = density.coverage_band(ctx);

    let mut items: Vec<(PlannedEpisodeScene, SilenceVerdict, bool)> = Vec::new();
    if let Some(script) = ctx {
        let anchors = script.anchors(p);
        let raw_silence_count = anchors
            .iter()
            .filter(|(_, sc)| sc.direction.as_ref().is_some_and(|d| d.music_profile == "silence"))
            .count();
        let over_silenced_script = anchors.len() >= 4 && raw_silence_count * 10 >= anchors.len() * 4;

        for (i, &(start_ms, sc)) in anchors.iter().enumerate() {
            let end_ms = anchors.get(i + 1).map_or(total, |v| v.0).min(total);
            if end_ms <= start_ms {
                continue;
            }
            let dir = sc.direction.as_ref();
            let orig_silence = dir.is_some_and(|d| d.music_profile == "silence");
            let diegetic = is_diegetic_scene(sc, dir);
            let verdict = if orig_silence {
                assess_silence_justification(sc, dir)
            } else {
                SilenceVerdict::UnjustifiedMixExcuse
            };
            let inferred = infer_scene_emotion_profile(p, sc, start_ms, end_ms);
            let span = end_ms - start_ms;

            if density == MusicDensity::DiegeticOnly {
                if diegetic && !orig_silence {
                    items.push((
                        PlannedEpisodeScene {
                            start_ms,
                            end_ms,
                            music_start_ms: start_ms,
                            music_end_ms: end_ms,
                            title: sc.title.clone(),
                            feeling: inferred.feeling,
                            profile: inferred.profile,
                            dramatic_function: inferred.dramatic_function,
                            intensity_ref: inferred.intensity_ref,
                            sound_role: SoundRole::DiegeticMusic,
                            silence_kind: "keep_diegetic",
                            silence_reason: String::new(),
                            evidence: inferred.evidence,
                            original_was_silence: false,
                            rectified: false,
                            local_silence_tail_ms: 0,
                            local_silence_head_ms: 0,
                        },
                        SilenceVerdict::ExplicitScriptSilence,
                        true,
                    ));
                } else {
                    items.push((
                        PlannedEpisodeScene {
                            start_ms,
                            end_ms,
                            music_start_ms: start_ms,
                            music_end_ms: start_ms,
                            title: sc.title.clone(),
                            feeling: sc.mood.clone(),
                            profile: &SILENCE,
                            dramatic_function: "留白",
                            intensity_ref: 0,
                            sound_role: SoundRole::Silence,
                            silence_kind: "no_bgm",
                            silence_reason: "仅剧情内音乐模式：保留原声与环境声".into(),
                            evidence: format!("仅剧情内音乐 · {} · 无画内源乐", sc.title),
                            original_was_silence: orig_silence,
                            rectified: false,
                            local_silence_tail_ms: 0,
                            local_silence_head_ms: 0,
                        },
                        SilenceVerdict::ExplicitScriptSilence,
                        false,
                    ));
                }
                continue;
            }

            if !orig_silence {
                let role = if diegetic {
                    SoundRole::DiegeticMusic
                } else {
                    SoundRole::DramaticBgm
                };
                // 完整支持显式局部留白窗口（whole / head / tail / range + offset_ms）
                let (mut head_sil, mut tail_sil) = (0u64, 0u64);
                let mut explicit_sil_reason = String::new();
                if let Some(win) = dir.and_then(|d| d.silence_window.as_ref()) {
                    let dur = win.duration_ms.unwrap_or(2_000).min(span / 2);
                    match win.mode.as_str() {
                        "whole" => {
                            items.push((
                                PlannedEpisodeScene {
                                    start_ms,
                                    end_ms,
                                    music_start_ms: start_ms,
                                    music_end_ms: start_ms,
                                    title: sc.title.clone(),
                                    feeling: sc.mood.clone(),
                                    profile: &SILENCE,
                                    dramatic_function: "留白",
                                    intensity_ref: 0,
                                    sound_role: SoundRole::Silence,
                                    silence_kind: "full_silence",
                                    silence_reason: "剧本显式整场留白".into(),
                                    evidence: format!("剧本显式留白 · {}", sc.title),
                                    original_was_silence: true,
                                    rectified: false,
                                    local_silence_tail_ms: 0,
                                    local_silence_head_ms: 0,
                                },
                                SilenceVerdict::ExplicitScriptSilence,
                                false,
                            ));
                            continue;
                        }
                        "head" => {
                            head_sil = dur;
                            explicit_sil_reason = "剧本显式前段留白".into();
                        }
                        "tail" => {
                            tail_sil = dur;
                            explicit_sil_reason = "剧本显式尾段留白".into();
                        }
                        "range" => {
                            let off = win.offset_ms.unwrap_or(0).min(span);
                            if off <= span / 4 {
                                head_sil = off.saturating_add(dur).min(span / 2);
                            } else {
                                tail_sil = span.saturating_sub(off).min(span / 2).max(dur.min(span / 3));
                            }
                            explicit_sil_reason = "剧本显式区间留白".into();
                        }
                        _ => {}
                    }
                }
                let ms = start_ms.saturating_add(head_sil);
                let me = end_ms.saturating_sub(tail_sil).max(ms);
                items.push((
                    PlannedEpisodeScene {
                        start_ms,
                        end_ms,
                        music_start_ms: ms,
                        music_end_ms: me,
                        title: sc.title.clone(),
                        feeling: inferred.feeling,
                        profile: inferred.profile,
                        dramatic_function: inferred.dramatic_function,
                        intensity_ref: inferred.intensity_ref,
                        sound_role: role,
                        silence_kind: if diegetic { "keep_diegetic" } else { "duck_bgm" },
                        silence_reason: explicit_sil_reason,
                        evidence: inferred.evidence,
                        original_was_silence: false,
                        rectified: false,
                        local_silence_tail_ms: tail_sil,
                        local_silence_head_ms: head_sil,
                    },
                    SilenceVerdict::UnjustifiedMixExcuse,
                    diegetic,
                ));
            } else {
                // 原本标为 silence：按留白正当性分级决策！
                match verdict {
                    SilenceVerdict::ExplicitScriptSilence => {
                        items.push((
                            PlannedEpisodeScene {
                                start_ms,
                                end_ms,
                                music_start_ms: start_ms,
                                music_end_ms: start_ms,
                                title: sc.title.clone(),
                                feeling: sc.mood.clone(),
                                profile: &SILENCE,
                                dramatic_function: "留白",
                                intensity_ref: 0,
                                sound_role: SoundRole::Silence,
                                silence_kind: "full_silence",
                                silence_reason: dir
                                    .and_then(|d| d.silence_reason.clone())
                                    .unwrap_or_else(|| dir.map(|d| d.music_reason.clone()).unwrap_or_default()),
                                evidence: format!(
                                    "剧本明确无配乐 · {} · {}",
                                    sc.title,
                                    dir.map(|d| d.music_reason.as_str()).unwrap_or("")
                                ),
                                original_was_silence: true,
                                rectified: false,
                                local_silence_tail_ms: 0,
                                local_silence_head_ms: 0,
                            },
                            verdict,
                            false,
                        ));
                    }
                    SilenceVerdict::OptionalBreath if !over_silenced_script || density != MusicDensity::Dense => {
                        items.push((
                            PlannedEpisodeScene {
                                start_ms,
                                end_ms,
                                music_start_ms: start_ms,
                                music_end_ms: start_ms,
                                title: sc.title.clone(),
                                feeling: sc.mood.clone(),
                                profile: &SILENCE,
                                dramatic_function: "留白",
                                intensity_ref: 0,
                                sound_role: SoundRole::Silence,
                                silence_kind: "keep_ambient",
                                silence_reason: dir
                                    .and_then(|d| d.silence_reason.clone())
                                    .unwrap_or_else(|| dir.map(|d| d.music_reason.clone()).unwrap_or_else(|| "情绪停顿留白".into())),
                                evidence: format!(
                                    "合理戏剧留白 · {} · {}",
                                    sc.title,
                                    dir.map(|d| d.music_reason.as_str()).unwrap_or("保留停顿")
                                ),
                                original_was_silence: true,
                                rectified: false,
                                local_silence_tail_ms: 0,
                                local_silence_head_ms: 0,
                            },
                            verdict,
                            false,
                        ));
                    }
                    SilenceVerdict::LocalizedPause => {
                        let win_opt = dir.and_then(|d| d.silence_window.as_ref());
                        let w_mode = win_opt.map(|w| w.mode.as_str()).unwrap_or("tail");
                        let w_dur = win_opt
                            .and_then(|w| w.duration_ms)
                            .unwrap_or_else(|| if span >= 16_000 { 3_500 } else { 2_000 })
                            .min((span / 2).max(500));
                        let (head_sil, tail_sil) = match w_mode {
                            "head" => (w_dur, 0),
                            "range" => {
                                let off = win_opt.and_then(|w| w.offset_ms).unwrap_or(0).min(span);
                                if off <= span / 4 {
                                    (off.saturating_add(w_dur).min(span / 2), 0)
                                } else {
                                    (0, span.saturating_sub(off).min(span / 2).max(w_dur.min(span / 3)))
                                }
                            }
                            _ => (0, w_dur),
                        };
                        let music_start = start_ms.saturating_add(head_sil).min(end_ms);
                        let music_end = end_ms.saturating_sub(tail_sil).max(music_start).min(end_ms);
                        let pause_s = (head_sil.max(tail_sil)) as f64 / 1000.0;
                        items.push((
                            PlannedEpisodeScene {
                                start_ms,
                                end_ms,
                                music_start_ms: music_start,
                                music_end_ms: music_end,
                                title: sc.title.clone(),
                                feeling: inferred.feeling,
                                profile: inferred.profile,
                                dramatic_function: inferred.dramatic_function,
                                intensity_ref: inferred.intensity_ref,
                                sound_role: if diegetic { SoundRole::DiegeticMusic } else { SoundRole::DramaticBgm },
                                silence_kind: "keep_ambient",
                                silence_reason: format!("剧本显式局部留白 {pause_s:.1}s"),
                                evidence: format!("{}（局部留白 {pause_s:.1}s）", inferred.evidence),
                                original_was_silence: true,
                                rectified: true,
                                local_silence_tail_ms: tail_sil,
                                local_silence_head_ms: head_sil,
                            },
                            verdict,
                            diegetic,
                        ));
                    }
                    _ => {
                        // 反过度静音纠偏：将仅因雨声/引擎/音效/对白恐惧而被整段静音的剧情场次恢复为情绪 BGM（保留 Diegetic 角色）！
                        items.push((
                            PlannedEpisodeScene {
                                start_ms,
                                end_ms,
                                music_start_ms: start_ms,
                                music_end_ms: end_ms,
                                title: sc.title.clone(),
                                feeling: inferred.feeling,
                                profile: inferred.profile,
                                dramatic_function: inferred.dramatic_function,
                                intensity_ref: inferred.intensity_ref,
                                sound_role: if diegetic { SoundRole::DiegeticMusic } else { SoundRole::DramaticBgm },
                                silence_kind: if diegetic { "keep_diegetic" } else { "duck_bgm" },
                                silence_reason: String::new(),
                                evidence: inferred.evidence,
                                original_was_silence: true,
                                rectified: true,
                                local_silence_tail_ms: 0,
                                local_silence_head_ms: 0,
                            },
                            verdict,
                            diegetic,
                        ));
                    }
                }
            }
        }
    } else if density == MusicDensity::DiegeticOnly {
        items.push((
            PlannedEpisodeScene {
                start_ms: 0,
                end_ms: total,
                music_start_ms: 0,
                music_end_ms: 0,
                title: "保留原声".into(),
                feeling: "平静".into(),
                profile: &SILENCE,
                dramatic_function: "留白",
                intensity_ref: 0,
                sound_role: SoundRole::Silence,
                silence_kind: "no_bgm",
                silence_reason: "仅剧情内音乐模式（无剧本）：保留原声与环境声".into(),
                evidence: "仅剧情内音乐模式 · 无剧本源乐标记".into(),
                original_was_silence: true,
                rectified: false,
                local_silence_tail_ms: 0,
                local_silence_head_ms: 0,
            },
            SilenceVerdict::ExplicitScriptSilence,
            false,
        ));
    } else {
        // 无 ScriptContext 时按镜头场次边界分段并结合真实字幕文本判断戏剧功能
        let boundaries = cuts(p);
        for (idx, pair) in boundaries.windows(2).enumerate() {
            let (s, e) = (pair[0], pair[1]);
            if e <= s {
                continue;
            }
            let m = infer(p, s, e);
            let seg_sub: String = p
                .subtitles
                .iter()
                .filter(|sub| sub.end_ms > s && sub.start_ms < e)
                .map(|sub| sub.text.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            let ctx_text = if seg_sub.is_empty() { &m.evidence } else { &seg_sub };
            let is_end = e >= total.saturating_sub(2_000);
            let df = dramatic_function_for(m.profile.id, ctx_text, is_end);
            items.push((
                PlannedEpisodeScene {
                    start_ms: s,
                    end_ms: e,
                    music_start_ms: s,
                    music_end_ms: e,
                    title: format!("第{}段", idx + 1),
                    feeling: m.feeling,
                    profile: m.profile,
                    dramatic_function: df,
                    intensity_ref: (m.intensity * 100.0).round().clamp(20.0, 95.0) as u8,
                    sound_role: if m.profile.id == "silence" {
                        SoundRole::Silence
                    } else {
                        SoundRole::DramaticBgm
                    },
                    silence_kind: "duck_bgm",
                    silence_reason: String::new(),
                    evidence: m.evidence,
                    original_was_silence: m.profile.id == "silence",
                    rectified: false,
                    local_silence_tail_ms: 0,
                    local_silence_head_ms: 0,
                },
                SilenceVerdict::OptionalBreath,
                false,
            ));
        }
    }

    if density != MusicDensity::DiegeticOnly && !items.is_empty() {
        let calc_cov = |list: &[(PlannedEpisodeScene, SilenceVerdict, bool)]| -> f64 {
            let cov_ms: u64 = list
                .iter()
                .filter(|(s, _, _)| s.profile.id != "silence" && s.music_end_ms > s.music_start_ms)
                .map(|(s, _, _)| s.music_end_ms - s.music_start_ms)
                .sum();
            cov_ms as f64 / total as f64
        };

        // 1) 若覆盖率低于当前密度档位下限：按戏剧张力从高到低激活非显式禁乐的留白段
        if calc_cov(&items) < min_cov {
            let mut silent_idxs: Vec<usize> = items
                .iter()
                .enumerate()
                .filter(|(_, (s, v, _))| {
                    s.profile.id == "silence" && *v != SilenceVerdict::ExplicitScriptSilence
                })
                .map(|(i, _)| i)
                .collect();
            // 优先恢复时长较长或更具剧情张力的段落
            silent_idxs.sort_by_key(|&i| std::cmp::Reverse(items[i].0.end_ms - items[i].0.start_ms));
            for idx in silent_idxs {
                if calc_cov(&items) >= min_cov {
                    break;
                }
                let s_ms = items[idx].0.start_ms;
                let e_ms = items[idx].0.end_ms;
                let fallback = ctx
                    .and_then(|c| c.scene_at(p, s_ms))
                    .map(|sc| infer_scene_emotion_profile(p, sc, s_ms, e_ms));
                if let Some(inf) = fallback {
                    let row = &mut items[idx].0;
                    row.profile = inf.profile;
                    row.dramatic_function = inf.dramatic_function;
                    row.intensity_ref = inf.intensity_ref;
                    row.music_start_ms = s_ms;
                    row.music_end_ms = e_ms;
                    row.sound_role = SoundRole::DramaticBgm;
                    row.silence_kind = "duck_bgm";
                    row.silence_reason.clear();
                    row.evidence = inf.evidence;
                    row.rectified = true;
                }
            }
        }

        // 2) 若覆盖率高于当前密度档位上限：
        // - restrained 模式：按用户明确克制偏好，从低张力场次开始腾出呼吸空间；
        // - standard / adaptive / dense 模式：仅对原本被标为 silence 后刚纠偏的候选场次择优留出 1-2 处合理呼吸，
        //   绝不擅自删除剧本原本明确指定了情绪配乐的非 silence 场次！
        if calc_cov(&items) > max_cov && items.len() >= 3 {
            let allow_trim_explicit = density == MusicDensity::Restrained || ctx.is_none();
            let item_count = items.len();
            let mut candidates: Vec<(usize, u32)> = items
                .iter()
                .enumerate()
                .filter(|(i, (s, v, is_diegetic))| {
                    // 92部短剧集尾钩子保护（古装末3秒46.5%/41.1%末帧带乐）：
                    // 非 Restrained 模式下，保护非呼吸留白的集尾情绪段不被顺手裁成空静音。
                    let protect_ending_hook = density != MusicDensity::Restrained
                        && *i + 1 == item_count
                        && s.end_ms >= total.saturating_sub(2_000)
                        && s.intensity_ref >= 35
                        && *v != SilenceVerdict::OptionalBreath;
                    !*is_diegetic
                        && !protect_ending_hook
                        && s.profile.id != "silence"
                        && s.music_end_ms > s.music_start_ms
                        && !s.silence_reason.starts_with("剧本显式")
                        && (allow_trim_explicit || s.original_was_silence)
                        // 保护核心强冲突/动作/反转/结尾悬念，不随意砍掉关键高能段
                        && s.intensity_ref < 78
                        && !matches!(s.profile.id, "ambush" | "chase" | "reversal")
                        && s.dramatic_function != "结尾悬念"
                })
                .map(|(i, (s, v, _))| {
                    // 分数越低越优先留作合理呼吸段（preserve_pause/低强度/过渡段优先）
                    let mut keep_priority = u32::from(s.intensity_ref) * 10;
                    if *v == SilenceVerdict::OptionalBreath {
                        keep_priority = keep_priority.saturating_sub(250);
                    }
                    if s.original_was_silence {
                        keep_priority = keep_priority.saturating_sub(150);
                    }
                    if s.title.contains("规则")
                        || s.title.contains("过渡")
                        || s.title.contains("来客")
                        || s.title.contains("禁止")
                        || s.title.contains("系统")
                    {
                        keep_priority = keep_priority.saturating_sub(120);
                    }
                    (i, keep_priority)
                })
                .collect();
            candidates.sort_by_key(|&(_, prio)| prio);
            for (idx, _) in candidates {
                let cur_cov = calc_cov(&items);
                if cur_cov <= max_cov {
                    break;
                }
                let seg_ratio =
                    (items[idx].0.music_end_ms - items[idx].0.music_start_ms) as f64 / total as f64;
                // 如果整段留白会跌破下限，改为段尾局部呼吸留白而不整段置空
                if cur_cov - seg_ratio < min_cov {
                    let excess_ms = ((cur_cov - max_cov) * total as f64).round() as u64;
                    let span = items[idx].0.music_end_ms - items[idx].0.music_start_ms;
                    if span >= 10_000 {
                        let trim = excess_ms.min(span / 3).max(2_000);
                        items[idx].0.music_end_ms = items[idx].0.music_end_ms.saturating_sub(trim);
                        items[idx].0.local_silence_tail_ms =
                            items[idx].0.end_ms.saturating_sub(items[idx].0.music_end_ms);
                        items[idx].0.silence_reason = format!(
                            "按「{}」密度留出局部尾段呼吸 {:.1}s",
                            density.label_cn(),
                            trim as f64 / 1000.0
                        );
                    }
                    continue;
                }
                let row = &mut items[idx].0;
                row.profile = &SILENCE;
                row.dramatic_function = "留白";
                row.intensity_ref = 0;
                row.music_end_ms = row.music_start_ms;
                row.sound_role = SoundRole::Silence;
                row.silence_kind = "keep_ambient";
                row.silence_reason = format!(
                    "按「{}」留出节奏呼吸与关键台词/系统信息空间",
                    density.label_cn()
                );
                row.evidence = format!("节奏留白 · {} · 保留原声与呼吸感", row.title);
                row.rectified = !row.original_was_silence;
            }
        }
    }

    let mut out: Vec<PlannedEpisodeScene> = items.into_iter().map(|(s, _, _)| s).collect();
    snap_scene_boundaries_to_visual_cuts(p, &mut out);
    out
}

/// 将内部配乐切换边界对齐至附近真实画面切点（±1,250 ms），避免切在字幕句中或导致过短乐段；
/// 同时将局部留白起止点对齐至 ±500 ms 内不切字幕的画面硬切点。
fn snap_scene_boundaries_to_visual_cuts(p: &ProjectFile, scenes: &mut [PlannedEpisodeScene]) {
    let total = p.total_duration_ms();
    if scenes.is_empty() || total == 0 {
        return;
    }
    let mut visual_cuts: BTreeSet<u64> = BTreeSet::new();
    if let Some(vt) = p.primary_video_track() {
        if vt.clips.len() >= 2 {
            for c in &vt.clips {
                if c.start_ms > 0 && c.start_ms < total {
                    visual_cuts.insert(c.start_ms);
                }
            }
        }
    }
    if let Some(analysis) = &p.last_analysis {
        for s in &analysis.shots {
            if s.start_ms > 0 && s.start_ms < total {
                visual_cuts.insert(s.start_ms);
            }
        }
    }
    if visual_cuts.is_empty() {
        return;
    }
    for i in 0..scenes.len().saturating_sub(1) {
        if scenes[i].sound_role == SoundRole::DiegeticMusic
            || scenes[i + 1].sound_role == SoundRole::DiegeticMusic
            || scenes[i].silence_reason.starts_with("剧本显式")
            || scenes[i + 1].silence_reason.starts_with("剧本显式")
        {
            continue;
        }
        let b = scenes[i].end_ms;
        if scenes[i + 1].start_ms != b {
            continue;
        }
        let best_cut = visual_cuts
            .iter()
            .copied()
            .filter(|&cut| b.abs_diff(cut) <= 1_250)
            .filter(|&cut| cut >= scenes[i].start_ms + 3_200 && scenes[i + 1].end_ms >= cut + 3_200)
            .filter(|&cut| {
                !p.subtitles
                    .iter()
                    .any(|sub| sub.start_ms + 120 < cut && cut + 120 < sub.end_ms)
            })
            .min_by_key(|&cut| b.abs_diff(cut));
        if let Some(cut) = best_cut {
            scenes[i].end_ms = cut;
            if scenes[i].profile.id == "silence" || scenes[i].music_end_ms <= scenes[i].music_start_ms {
                scenes[i].music_start_ms = scenes[i].start_ms;
                scenes[i].music_end_ms = scenes[i].start_ms;
            } else {
                scenes[i].music_end_ms = cut
                    .saturating_sub(scenes[i].local_silence_tail_ms)
                    .max(scenes[i].music_start_ms);
            }
            scenes[i + 1].start_ms = cut;
            if scenes[i + 1].profile.id == "silence"
                || scenes[i + 1].music_end_ms <= scenes[i + 1].music_start_ms
            {
                scenes[i + 1].music_start_ms = cut;
                scenes[i + 1].music_end_ms = cut;
            } else {
                scenes[i + 1].music_start_ms =
                    (cut + scenes[i + 1].local_silence_head_ms).min(scenes[i + 1].end_ms);
            }
        }
    }

    // 92部短剧切点对齐律（±0.5s）：局部 head/tail 留白形成的内部进出乐点也对齐至附近非句中画面硬切点
    for sc in scenes.iter_mut() {
        if sc.sound_role == SoundRole::DiegeticMusic
            || sc.profile.id == "silence"
            || sc.music_end_ms <= sc.music_start_ms
            || sc.silence_reason.starts_with("剧本显式")
        {
            continue;
        }
        if sc.local_silence_head_ms > 0 && sc.music_start_ms > sc.start_ms {
            let target = sc.music_start_ms;
            if let Some(cut) = visual_cuts
                .iter()
                .copied()
                .filter(|&cut| target.abs_diff(cut) <= 500)
                .filter(|&cut| cut >= sc.start_ms + 500 && sc.music_end_ms >= cut + 2_000)
                .filter(|&cut| {
                    !p.subtitles
                        .iter()
                        .any(|sub| sub.start_ms + 120 < cut && cut + 120 < sub.end_ms)
                })
                .min_by_key(|&cut| target.abs_diff(cut))
            {
                sc.music_start_ms = cut;
                sc.local_silence_head_ms = cut.saturating_sub(sc.start_ms);
            }
        }
        if sc.local_silence_tail_ms > 0 && sc.music_end_ms < sc.end_ms {
            let target = sc.music_end_ms;
            if let Some(cut) = visual_cuts
                .iter()
                .copied()
                .filter(|&cut| target.abs_diff(cut) <= 500)
                .filter(|&cut| cut >= sc.music_start_ms + 2_000 && sc.end_ms >= cut + 500)
                .filter(|&cut| {
                    !p.subtitles
                        .iter()
                        .any(|sub| sub.start_ms + 120 < cut && cut + 120 < sub.end_ms)
                })
                .min_by_key(|&cut| target.abs_diff(cut))
            {
                sc.music_end_ms = cut;
                sc.local_silence_tail_ms = sc.end_ms.saturating_sub(cut);
            }
        }
    }
}

/// 根据最终宏观乐章与实际落轨 A3 片段生成 `ScorePlan`（保障 `score_plan.cues` 与 A3 轨严格一致）。
pub fn build_score_plan_from_movements(
    p: &ProjectFile,
    movements: &[PlannedEpisodeScene],
    clips: &[AudioClip],
) -> Option<ScorePlan> {
    if movements.is_empty() {
        return None;
    }
    let ctx = super::script_context::current(p);
    let mut cues = Vec::new();
    let mut prev_end = 0u64;
    let total = p.total_duration_ms();

    for (idx, sc) in movements.iter().enumerate() {
        let start_ms = sc.start_ms.max(prev_end);
        let end_ms = sc.end_ms.min(total);
        if end_ms <= start_ms {
            continue;
        }
        let is_silent = sc.profile.id == "silence" || sc.music_end_ms <= sc.music_start_ms;
        if is_silent {
            let title: String = if sc.title.trim().is_empty() {
                format!("第{}段留白", idx + 1)
            } else {
                sc.title.trim().chars().take(80).collect()
            };
            cues.push(ScoreCue {
                title,
                reason: if sc.silence_reason.is_empty() {
                    sc.evidence.chars().take(300).collect()
                } else {
                    sc.silence_reason.chars().take(300).collect()
                },
                music_prompt: String::new(),
                action: "silence".into(),
                start_ms,
                end_ms,
                locked: false,
                bed_id: None,
                bed_in_ms: 0,
                music_id: None,
                music_in_ms: 0,
                auto_mix: false,
                gain: 0.0,
                fade_in_ms: 0,
                return_ms: 0,
                local_bed_path: None,
                local_music_path: None,
                local_source: Some(sc.silence_kind.to_string()),
            });
            prev_end = end_ms;
            continue;
        }

        let m_start = sc.music_start_ms.max(start_ms).min(end_ms);
        let m_end = sc.music_end_ms.max(m_start).min(end_ms);
        if m_end > m_start {
            let matched_clip = clips
                .iter()
                .filter(|c| c.start_ms < m_end && c.end_ms() > m_start)
                .max_by_key(|c| c.end_ms().min(m_end).saturating_sub(c.start_ms.max(m_start)));
            let gain = matched_clip
                .map(|c| (c.volume * p.audio_mix.bgm_volume).clamp(0.05, 0.95))
                .unwrap_or_else(|| (0.18 + (f64::from(sc.intensity_ref) / 100.0) * 0.24).clamp(0.18, 0.44));
            let prompt = if let Some(c) = ctx {
                format!("{} {} {} · {}", c.era, c.tone, sc.dramatic_function, sc.profile.name)
            } else {
                format!("{} · {}", sc.dramatic_function, sc.profile.name)
            };
            let title: String = if sc.title.trim().is_empty() {
                format!("第{}场", idx + 1)
            } else {
                sc.title.trim().chars().take(80).collect()
            };
            cues.push(ScoreCue {
                title,
                reason: sc.evidence.chars().take(300).collect(),
                music_prompt: prompt.chars().take(800).collect(),
                action: "add".into(),
                start_ms: m_start,
                end_ms: m_end,
                locked: false,
                bed_id: None,
                bed_in_ms: 0,
                music_id: None,
                music_in_ms: matched_clip.map_or(0, |c| c.source_in_ms),
                auto_mix: true,
                gain,
                fade_in_ms: matched_clip.map_or(400, |c| c.fade_in_ms),
                return_ms: matched_clip.map_or(400, |c| c.fade_out_ms),
                local_bed_path: None,
                local_music_path: matched_clip.map(|c| c.path.clone()),
                local_source: Some(sc.sound_role.as_str().to_string()),
            });
        }
        prev_end = end_ms;
    }

    if cues.is_empty() {
        return None;
    }
    let plan = ScorePlan {
        cues,
        source_key: super::model::compute_score_source_key(p),
        materialized: Some(false),
        created_track_ids: None,
    };
    super::model::validate_score_plan(&plan).ok()?;
    Some(plan)
}

/// 根据整集情绪曲线生成 `ScorePlan`（供 `script.apply` 等外部入口使用，复用宏乐章合并保持一致）。
pub fn build_score_plan_from_episode(
    p: &ProjectFile,
    density: MusicDensity,
) -> Option<ScorePlan> {
    let planned = plan_episode_scenes(p, density);
    let jump_cuts: Vec<u64> = p.time_jump_shifts_ms().into_iter().map(|(c, _)| c).collect();
    let movements = merge_scenes_into_musical_movements_with_guards(&planned, &jump_cuts, &HashSet::new());
    build_score_plan_from_movements(p, &movements, &[])
}

// 优先用明确转折、画面边界或镜头切点；避免在一句对白正中换曲。
fn cuts(p: &ProjectFile) -> Vec<u64> {
    let total = p.total_duration_ms();
    if let Some(ctx) = super::script_context::current(p) {
        let mut points: Vec<u64> = ctx.anchors(p).into_iter().map(|(t, _)| t).collect();
        points.push(total);
        return points;
    }
    let real_spans = super::script_context::video_scene_spans(p);
    if real_spans.len() >= 2 {
        let mut pts = vec![0u64];
        for &(_, s, _) in &real_spans {
            if s > 0 && s < total && s.saturating_sub(*pts.last().unwrap()) >= 18_000 {
                pts.push(s);
            }
        }
        if total.saturating_sub(*pts.last().unwrap()) >= 6_000 {
            pts.push(total);
        } else if pts.len() >= 2 {
            *pts.last_mut().unwrap() = total;
        } else {
            pts.push(total);
        }
        return pts;
    }
    // 显式剧情转折锚点（markers / overlays）在无剧本时也应按 >= 6s 步距尊重，杜绝忽略用户/导演打点
    let mut explicit_turns: Vec<u64> = p
        .markers
        .iter()
        .map(|m| m.at_ms)
        .chain(p.overlays.iter().map(|o| o.start_ms))
        .filter(|&t| t >= 6_000 && t + 3_500 < total)
        .collect();
    explicit_turns.sort_unstable();
    explicit_turns.dedup();
    if !explicit_turns.is_empty() {
        let mut pts = vec![0u64];
        for t in explicit_turns {
            if t.saturating_sub(*pts.last().unwrap()) >= 6_000 {
                pts.push(t);
            }
        }
        pts.push(total);
        return pts;
    }
    let mut anchors: Vec<u64> = p
        .primary_video_track()
        .into_iter()
        .flat_map(|t| t.clips.iter().map(|c| c.start_ms))
        .collect();
    anchors.sort_unstable();
    let mut out = vec![0];
    let mut at = 0;
    // 无剧本时按 28–52s 宏观乐段自然分段，杜绝 14s 机械碎切
    while total.saturating_sub(at) > 30_000 {
        let mut next = anchors
            .iter()
            .copied()
            .filter(|t| *t >= at + 22_000 && *t <= at + 52_000 && *t + 12_000 < total)
            .min_by_key(|t| t.abs_diff(at + 36_000))
            .unwrap_or_else(|| {
                if total - at < 52_000 {
                    return total;
                }
                p.last_analysis
                    .iter()
                    .flat_map(|a| &a.shots)
                    .map(|s| s.start_ms)
                    .filter(|t| *t > at + 24_000 && *t < at + 48_000)
                    .min_by_key(|t| t.abs_diff(at + 36_000))
                    .unwrap_or(at + 36_000)
            });
        if next >= total {
            break;
        }
        if let Some(cue) = p
            .subtitles
            .iter()
            .find(|s| s.start_ms < next && s.end_ms > next)
        {
            let best = if next - cue.start_ms < cue.end_ms - next {
                cue.start_ms
            } else {
                cue.end_ms
            };
            if best > at + 16_000 && best + 8_000 < total && best.abs_diff(next) < 2_500 {
                next = best;
            }
        }
        if next <= at {
            break;
        }
        out.push(next);
        at = next;
    }
    out.push(total);
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VocalPolicy {
    Auto,
    InstrumentalOnly,
    PreferSongsOnHighlights,
}

impl VocalPolicy {
    pub fn from_str_opt(raw: Option<&str>) -> Option<Self> {
        match raw.map(str::trim)?.to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "instrumental_only" => Some(Self::InstrumentalOnly),
            "prefer_songs_on_highlights" => Some(Self::PreferSongsOnHighlights),
            _ => None,
        }
    }

    pub fn resolve(override_raw: Option<&str>, project_setting: Option<&str>) -> Self {
        Self::from_str_opt(override_raw)
            .or_else(|| Self::from_str_opt(project_setting))
            .unwrap_or(Self::Auto)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::InstrumentalOnly => "instrumental_only",
            Self::PreferSongsOnHighlights => "prefer_songs_on_highlights",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SongWindowKind {
    DenseDialogue,
    SwaggerEntrance,
    EmotionalMontage,
    CliffhangerHook,
    StandardScene,
}

impl SongWindowKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DenseDialogue => "dense_dialogue",
            Self::SwaggerEntrance => "swagger_entrance",
            Self::EmotionalMontage => "emotional_montage",
            Self::CliffhangerHook => "cliffhanger_hook",
            Self::StandardScene => "standard_scene",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SeriesTailRecord {
    pub episode_index: u32,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bank_id: Option<usize>,
    pub profile_id: String,
    pub end_source_offset_ms: u64,
    pub vocal_class: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SeriesEpisodeUsage {
    pub episode_index: u32,
    pub used_paths: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SeriesContinuityLedger {
    pub series_id: String,
    #[serde(default)]
    pub style: String,
    #[serde(default)]
    pub motif_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tail: Option<SeriesTailRecord>,
    #[serde(default)]
    pub tails:std::collections::BTreeMap<u32,SeriesTailRecord>,
    #[serde(default)]
    pub history: Vec<SeriesEpisodeUsage>,
}

fn sanitize_series_id(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' || c as u32 >= 0x4e00 {
                c
            } else {
                '_'
            }
        })
        .collect::<String>()
        .trim_matches('_')
        .to_string()
}

pub fn load_series_continuity(data_root: &Path, series_id: &str) -> SeriesContinuityLedger {
    let safe = sanitize_series_id(series_id);
    if safe.is_empty() {
        return SeriesContinuityLedger::default();
    }
    let path = data_root.join("series-continuity").join(format!("{safe}.json"));
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| SeriesContinuityLedger {
            series_id: safe,
            ..Default::default()
        })
}

pub fn save_series_continuity(data_root: &Path, ledger: &SeriesContinuityLedger) -> Result<(), EditorError> {
    let safe = sanitize_series_id(&ledger.series_id);
    if safe.is_empty() {
        return Ok(());
    }
    let dir = data_root.join("series-continuity");
    std::fs::create_dir_all(&dir)
        .map_err(|e| EditorError::io_error(format!("创建剧集连续性目录失败: {e}")))?;
    let target = dir.join(format!("{safe}.json"));
    let tmp = target.with_extension(format!("json.{}.tmp", uuid::Uuid::new_v4().simple()));
    let body = serde_json::to_vec_pretty(ledger)
        .map_err(|e| EditorError::io_error(format!("序列化剧集连续性账本失败: {e}")))?;
    std::fs::write(&tmp, body)
        .map_err(|e| EditorError::io_error(format!("写入剧集连续性账本失败: {e}")))?;
    std::fs::rename(&tmp, &target).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        EditorError::io_error(format!("更新剧集连续性账本失败: {e}"))
    })?;
    Ok(())
}

pub fn classify_song_window(
    scene: &PlannedEpisodeScene,
    speech_spans: &[(u64, u64)],
    system_spans: &[(u64, u64)],
    is_last_active_scene: bool,
) -> (SongWindowKind, f64, Option<u64>, u64) {
    let s = scene.music_start_ms;
    let e = scene.music_end_ms;
    let span = e.saturating_sub(s).max(1);
    let mut covered = 0u64;
    let mut last_speech_end: Option<u64> = None;
    let mut cursor = s;
    let mut max_gap = 0u64;
    let mut overlapping: Vec<(u64, u64)> = speech_spans
        .iter()
        .copied()
        .filter(|&(a, b)| b > s && a < e)
        .map(|(a, b)| (a.max(s), b.min(e)))
        .collect();
    overlapping.sort_by_key(|p| p.0);
    for (a, b) in overlapping {
        if a > cursor {
            max_gap = max_gap.max(a - cursor);
        }
        if b > cursor {
            covered = covered.saturating_add(b - a.max(cursor));
            cursor = b;
        }
        last_speech_end = Some(last_speech_end.map_or(b, |prev| prev.max(b)));
    }
    if e > cursor {
        max_gap = max_gap.max(e - cursor);
    }
    let ratio = (covered as f64 / span as f64).clamp(0.0, 1.0);
    let tail_unspoken = last_speech_end.map_or(span, |end| e.saturating_sub(end));
    let has_sys = system_spans.iter().any(|&(a, b)| b > s && a < e);

    let kind = if has_sys || ratio > 0.35 {
        SongWindowKind::DenseDialogue
    } else if is_last_active_scene
        && span >= 6_500
        && tail_unspoken >= 3_000
        && (scene.intensity_ref >= 55
            || matches!(
                scene.profile.id,
                "lament" | "reversal" | "resolve" | "suspense" | "epic" | "quiet"
            ))
    {
        SongWindowKind::CliffhangerHook
    } else if span >= 6_000
        && (ratio <= 0.22 || max_gap >= 4_500)
        && matches!(
            scene.profile.id,
            "lament" | "quiet" | "resolve" | "epic" | "reversal"
        )
    {
        SongWindowKind::EmotionalMontage
    } else if ratio <= 0.35
        && matches!(scene.profile.id, "epic" | "reversal" | "chase" | "lively")
    {
        SongWindowKind::SwaggerEntrance
    } else {
        SongWindowKind::StandardScene
    };
    (kind, ratio, last_speech_end, tail_unspoken)
}

#[derive(Clone)]
struct Track {
    path: String,
    name: String,
    duration: u64,
    analyzed_duration: u64,
    bpm: Option<f64>,
    peaks: Vec<f32>,
    energy: Vec<f64>,
    energy_mean: f64,
    energy_peak: f64,
    sustained_continuity: f64,
    climax_ms: u64,
    active_start_ms: u64,
    chorus_entry_ms: u64,
    pre_chorus_ms: u64,
    entries_ms: Vec<u64>,
    loop_start_ms: u64,
    loop_end_ms: u64,
    mood_tags: Vec<String>,
    instruments: Vec<String>,
    is_diegetic_candidate: bool,
    vocal_class: VocalClass,
    root_policy: sound_library::LibraryRootPolicy,
    bank_id: Option<usize>,
    paired_bank_id: Option<usize>,
    is_motif: bool,
    era: Option<String>,
    is_official_fallback: bool,
}

fn infer_track_mood_tags(name: &str, bpm: Option<f64>, energy_mean: f64) -> Vec<String> {
    let low = name.to_lowercase();
    let mut tags = Vec::new();
    for sp in scoring_profiles() {
        if relevance(&low, sp) > 0 {
            tags.push(sp.id.to_string());
        }
    }
    if tags.is_empty() {
        if energy_mean >= 0.65 || bpm.is_some_and(|b| b >= 118.0) {
            tags.push("chase".into());
            tags.push("lively".into());
        } else if energy_mean <= 0.35 {
            tags.push("suspense".into());
            tags.push("lament".into());
        } else {
            tags.push("standoff".into());
            tags.push("suspense".into());
        }
    }
    tags
}

type LibraryCache = Mutex<HashMap<(String, u64, u64), Track>>;
fn inspect_track(tools: &FfmpegTools, path: &Path) -> Result<Track, EditorError> {
    static CACHE: OnceLock<LibraryCache> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    let meta = path
        .metadata()
        .map_err(|_| EditorError::not_found("配乐素材不存在，请重新选择"))?;
    let canon_str = dunce::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .display()
        .to_string();
    let key = (
        canon_str,
        meta.len(),
        meta.modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_millis() as u64),
    );
    if let Some(hit) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
        return Ok(hit.clone());
    }
    let (duration, peaks) = probe_audio_file(tools, path)?;
    if duration < 1000 {
        return Err(EditorError::invalid_input("匹配曲目不能短于一秒"));
    }
    let analyzed_duration = duration.min(180_000);
    let pcm = decode_clip_pcm_16k(tools, path, 0, analyzed_duration);
    if pcm.is_empty() {
        return Err(EditorError::io_error("无法解码候选配乐"));
    }
    let onsets = detect_pcm_onsets(&pcm, 16000);
    let tempos = fit_comb_tempo_candidates(&onsets, 56., 178., 1);
    let bpm = tempos
        .first()
        .filter(|c| c.confidence >= 0.15)
        .map(|c| c.bpm);
    let bins = compute_k_weighted_energy_bins_250ms(&pcm, 0, 1.);
    let peak_db = bins.iter().map(|(_, v)| *v).fold(-100.0_f64, f64::max);
    let gate_db = (peak_db - 24.0).max(-45.0);
    let coarse_start_ms = bins
        .iter()
        .position(|&(_, db)| db >= gate_db)
        .map_or(0, |idx| (idx as u64 * 250).min(duration.saturating_sub(1_000)));
    let active_start_ms = sound_library::refine_active_start_20ms(
        &pcm,
        coarse_start_ms,
        peak_db,
        duration.saturating_sub(1_000),
    );
    let energy: Vec<f64> = bins
        .into_iter()
        .map(|(_, v)| ((v + 45.) / 36.).clamp(0., 1.))
        .collect();
    // 自然乐句换气入点（强起跳前 250ms 气口，避免往回退 1.25s 掉进静音断层）
    let mut entries_ms = vec![active_start_ms];
    if energy.len() >= 10 {
        for i in 4..energy.len().saturating_sub(5) {
            let prev = energy[i - 4..i].iter().sum::<f64>() / 4.0;
            let next = energy[i..i + 4].iter().sum::<f64>() / 4.0;
            if next - prev >= 0.09 {
                let pickup_idx = i.saturating_sub(1);
                let cand_ms = (pickup_idx as u64) * 250;
                if cand_ms >= active_start_ms
                    && entries_ms.iter().all(|&e| e.abs_diff(cand_ms) >= 3_000)
                {
                    entries_ms.push(cand_ms);
                    if entries_ms.len() >= 12 {
                        break;
                    }
                }
            }
        }
        entries_ms.sort_unstable();
    }
    let energy_mean = if energy.is_empty() {
        0.5
    } else {
        energy.iter().sum::<f64>() / energy.len() as f64
    };
    let energy_peak = energy.iter().copied().fold(0.0_f64, f64::max);
    let cont_start = ((active_start_ms / 250) as usize).min(energy.len());
    let cont_end = ((duration.saturating_sub(1_000) / 250) as usize)
        .max(cont_start)
        .min(energy.len());
    let body = &energy[cont_start..cont_end];
    let sustained_continuity = if body.len() >= 8 {
        let floor_c = (energy_mean * 0.48).max(0.16);
        let mut active_win = 0usize;
        let mut total_win = 0usize;
        for chunk in body.chunks(2) {
            total_win += 1;
            let mx = chunk.iter().copied().fold(0.0_f64, f64::max);
            if mx >= floor_c {
                active_win += 1;
            }
        }
        active_win as f64 / total_win.max(1) as f64
    } else {
        1.0
    };
    // 2 秒滑窗定位高潮位置
    let win = 8usize.min(energy.len().max(1));
    let mut best_climax_idx = 0usize;
    let mut best_climax_val = -1.0_f64;
    if !energy.is_empty() {
        for i in 0..=energy.len().saturating_sub(win) {
            let avg = energy[i..i + win].iter().sum::<f64>() / win as f64;
            if avg > best_climax_val {
                best_climax_val = avg;
                best_climax_idx = i;
            }
        }
    }
    let climax_ms = (best_climax_idx as u64 * 250).min(duration);
    // 节拍对齐循环点（严格保证 loop_start_ms >= active_start_ms，避开曲首静音与曲尾淡出边缘）
    let beat_ms = bpm.map(|b| (60_000.0 / b).round() as u64).unwrap_or(500).max(250);
    let bar_ms = beat_ms * 4;
    let loop_start_ms = if duration > bar_ms * 3 {
        bar_ms.min(duration / 6).max(active_start_ms)
    } else {
        active_start_ms
    };
    let tail_trim_ms = if duration > 20_000 { 2_500u64 } else { 500u64 };
    let usable_end = duration.saturating_sub(tail_trim_ms).max(loop_start_ms + 1_000).min(duration);
    let usable_bars = usable_end.saturating_sub(loop_start_ms) / bar_ms.max(1);
    let loop_end_ms = if usable_bars >= 2 {
        (loop_start_ms + usable_bars * bar_ms).min(usable_end)
    } else {
        usable_end
    };
    let name = path
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let mood_tags = infer_track_mood_tags(&name, bpm, energy_mean);
    let is_diegetic_candidate = looks_like_diegetic_track_name(&name);
    let t = Track {
        path: key.0.clone(),
        name,
        duration,
        analyzed_duration,
        bpm,
        peaks,
        energy,
        energy_mean,
        energy_peak,
        sustained_continuity,
        climax_ms,
        active_start_ms,
        chorus_entry_ms: climax_ms,
        pre_chorus_ms: climax_ms.saturating_sub(bar_ms),
        entries_ms,
        loop_start_ms,
        loop_end_ms,
        mood_tags,
        instruments: Vec::new(),
        is_diegetic_candidate,
        vocal_class: VocalClass::Instrumental,
        root_policy: sound_library::LibraryRootPolicy::AutoAndManual,
        bank_id: None,
        paired_bank_id: None,
        is_motif: false,
        era: None,
        is_official_fallback: false,
    };
    let mut entries = cache.lock().unwrap_or_else(|e| e.into_inner());
    if entries.len() >= 64 {
        entries.clear();
    }
    entries.insert(key, t.clone());
    Ok(t)
}

impl Track {
    fn best_section(&self, intensity: f64, len: u64, previous: Option<u64>) -> (u64, f64) {
        let bins = ((len / 250) as usize).max(1).min(self.energy.len());
        if bins == 0 {
            return (0, 0.5);
        }
        let mut prefix = vec![0.];
        for v in &self.energy {
            prefix.push(prefix.last().unwrap() + v);
        }
        let mut best = (0, f64::MAX);
        for i in (0..=self.energy.len() - bins).step_by(2) {
            let off = i as u64 * 250;
            if off + len > self.duration {
                break;
            }
            let mean = (prefix[i + bins] - prefix[i]) / bins as f64;
            let cost = (mean - (0.28 + intensity * 0.59)).abs()
                + if previous.is_some_and(|t| t.abs_diff(off) < 1800) {
                    0.08
                } else {
                    0.
                };
            if cost < best.1 {
                best = (off, cost);
            }
        }
        best
    }

    fn section_cost_at(&self, offset_ms: u64, intensity: f64, len: u64, previous: Option<u64>) -> f64 {
        let bins = ((len / 250) as usize).max(1).min(self.energy.len());
        if bins == 0 {
            return 0.5;
        }
        let start = ((offset_ms / 250) as usize).min(self.energy.len().saturating_sub(bins));
        let mean = self.energy[start..start + bins].iter().sum::<f64>() / bins as f64;
        (mean - (0.28 + intensity * 0.59)).abs()
            + if previous.is_some_and(|t| t.abs_diff(offset_ms) < 1800) {
                0.08
            } else {
                0.
            }
    }

    fn snap_to_phrase_valley(&self, target_ms: u64, behind_ms: u64, ahead_ms: u64, span_ms: u64) -> u64 {
        let max_start = self
            .duration
            .saturating_sub(span_ms.min(self.duration))
            .max(self.active_start_ms);
        let t = target_ms.clamp(self.active_start_ms, max_start);
        if let Some(&valley) = self
            .entries_ms
            .iter()
            .filter(|&&e| e >= self.active_start_ms && e <= max_start)
            .filter(|&&e| e >= t.saturating_sub(behind_ms) && e <= t.saturating_add(ahead_ms))
            .min_by_key(|&&e| e.abs_diff(t))
        {
            return valley;
        }
        if self.energy.is_empty() {
            return t;
        }
        let lo = (t.saturating_sub(1_250) / 250) as usize;
        let hi = ((t.saturating_add(500).min(max_start)) / 250) as usize;
        let lo = lo.min(self.energy.len().saturating_sub(1));
        let hi = hi.max(lo).min(self.energy.len().saturating_sub(1));
        let min_idx = (lo..=hi)
            .min_by(|&a, &b| self.energy[a].total_cmp(&self.energy[b]))
            .unwrap_or(lo);
        ((min_idx as u64) * 250).clamp(self.active_start_ms, max_start)
    }

    fn advance_past_quiet_lead_in(&self, offset_ms: u64, span_ms: u64) -> u64 {
        if self.energy.len() < 4 {
            return offset_ms;
        }
        let max_start = self
            .duration
            .saturating_sub(span_ms.min(self.duration))
            .max(self.active_start_ms);
        let floor_e = (self.energy_mean * 0.62).max(0.22).min(self.energy_peak * 0.70);
        let base_idx = ((offset_ms / 250) as usize).min(self.energy.len() - 1);
        // 最多允许 1 格（250ms）前置气口；若连续 >= 500ms 都偏静音，向后推进到真正起音前 250ms
        if self.energy[base_idx] >= floor_e
            || self.energy.get(base_idx + 1).copied().unwrap_or(0.0) >= floor_e
        {
            return offset_ms.clamp(self.active_start_ms, max_start);
        }
        let search_hi = (base_idx + 24).min(self.energy.len().saturating_sub(2));
        for k in (base_idx + 1)..=search_hi {
            if self.energy[k] >= floor_e && self.energy[k + 1] >= floor_e * 0.85 {
                let pickup_ms = (k.saturating_sub(1) as u64) * 250;
                if pickup_ms <= max_start {
                    return pickup_ms.max(self.active_start_ms);
                }
                break;
            }
        }
        offset_ms.clamp(self.active_start_ms, max_start)
    }

    fn slice_continuity_and_max_hole_ms(&self, start_ms: u64, span_ms: u64) -> (f64, u64) {
        self.slice_continuity_and_max_hole_ms_with_delicate(start_ms, span_ms, false)
    }

    fn slice_continuity_and_max_hole_ms_with_delicate(
        &self,
        start_ms: u64,
        span_ms: u64,
        delicate: bool,
    ) -> (f64, u64) {
        if self.energy.is_empty() || span_ms == 0 {
            return (1.0, 0);
        }
        // 严格限定在 analyzed_duration 内，绝不拿 179.75s 的单一末格伪造 3:00–4:00 连续性
        let max_ms = self.analyzed_duration.max(250);
        if start_ms >= max_ms {
            return (0.0, span_ms);
        }
        let end_ms = start_ms.saturating_add(span_ms).min(max_ms);
        let lo = ((start_ms / 250) as usize).min(self.energy.len() - 1);
        let hi = (end_ms.div_ceil(250) as usize)
            .max(lo + 1)
            .min(self.energy.len());
        let floor_e = if delicate {
            (self.energy_mean * 0.32).clamp(0.10, 0.22)
        } else {
            (self.energy_mean * 0.48).clamp(0.18, 0.30)
        };
        let mut active_bins = 0usize;
        let mut cur_hole = 0usize;
        let mut max_hole = 0usize;
        for &e in &self.energy[lo..hi] {
            if e >= floor_e {
                active_bins += 1;
                cur_hole = 0;
            } else {
                cur_hole += 1;
                max_hole = max_hole.max(cur_hole);
            }
        }
        (
            active_bins as f64 / (hi - lo).max(1) as f64,
            (max_hole as u64) * 250,
        )
    }

    fn find_first_sustained_entry(&self, span_ms: u64) -> Option<u64> {
        let cap_dur = self.analyzed_duration.min(self.duration);
        let fit_len = span_ms.min(cap_dur);
        let max_start = cap_dur
            .saturating_sub(fit_len)
            .max(self.active_start_ms);
        let start_bin = (self.active_start_ms / 250) as usize;
        let end_bin = (max_start / 250) as usize;
        let head_check_ms = fit_len.min(24_000);
        for b in (start_bin..=end_bin).step_by(2) {
            let cand_ms = (b as u64) * 250;
            let (head_cont, head_hole) =
                self.slice_continuity_and_max_hole_ms(cand_ms, head_check_ms);
            if head_cont >= 0.84 && head_hole <= 1_000 {
                let (full_cont, full_hole) =
                    self.slice_continuity_and_max_hole_ms(cand_ms, fit_len);
                if full_cont >= 0.80 && full_hole <= 1_500 {
                    return Some(self.advance_past_quiet_lead_in(cand_ms, span_ms));
                }
            }
        }
        None
    }

    /// 结合高潮倒推与自然乐句换气低谷吸附，确保器乐入点不砍在乐句半截且不落在静音断层。
    fn choose_musical_entry(
        &self,
        profile_id: &str,
        intensity: f64,
        span_ms: u64,
        impact_offset_ms: Option<u64>,
        previous: Option<u64>,
    ) -> (u64, f64) {
        let fit_len = span_ms.min(self.duration);
        // 长线宏观乐章（≥ 25s）优先从首个连续无断层乐段自然起音，跳过“咚—静音—咚”类稀疏前奏
        if span_ms >= 25_000
            && !self.vocal_class.is_vocal()
            && !(matches!(profile_id, "reversal" | "epic") && intensity >= 0.85)
        {
            if let Some(sustained_open) = self.find_first_sustained_entry(span_ms) {
                if previous.map_or(true, |p| p.abs_diff(sustained_open) >= 4_000) {
                    let cost =
                        self.section_cost_at(sustained_open, intensity, fit_len, previous) * 0.65;
                    return (sustained_open, cost);
                }
            }
        }
        let target_burst_ms = match profile_id {
            "ambush" | "chase" if span_ms >= 4_500 => {
                Some(impact_offset_ms.unwrap_or_else(|| (span_ms * 22 / 100).clamp(1_500, 4_250)))
            }
            "reversal" | "epic" if span_ms >= 7_500 => Some(
                impact_offset_ms
                    .unwrap_or_else(|| (span_ms * 68 / 100).clamp(2_500, span_ms.saturating_sub(2_200))),
            ),
            _ => impact_offset_ms.filter(|&imp| imp >= 1_500 && imp + 1_500 <= span_ms),
        };
        let (mut chosen_off, mut chosen_cost) = if let Some(lead_ms) = target_burst_ms {
            if self.climax_ms >= self.active_start_ms.saturating_add(lead_ms)
                && self.climax_ms - lead_ms + fit_len <= self.duration
            {
                let raw_entry = self.climax_ms - lead_ms;
                let snapped = self.advance_past_quiet_lead_in(
                    self.snap_to_phrase_valley(raw_entry, 1_750, 1_000, span_ms),
                    span_ms,
                );
                let cost =
                    (self.section_cost_at(snapped, intensity, fit_len, previous) - 0.10).max(0.0);
                (snapped, cost)
            } else {
                let (base_off, base_cost) = self.best_section(intensity, fit_len, previous);
                let base_clamped = base_off.max(self.active_start_ms);
                let snapped = self.advance_past_quiet_lead_in(
                    self.snap_to_phrase_valley(base_clamped, 1_500, 1_000, span_ms),
                    span_ms,
                );
                let snapped_cost = self.section_cost_at(snapped, intensity, fit_len, previous);
                if snapped_cost <= base_cost + 0.14 {
                    (snapped, snapped_cost)
                } else {
                    (self.advance_past_quiet_lead_in(base_clamped, span_ms), base_cost)
                }
            }
        } else {
            let (base_off, base_cost) = self.best_section(intensity, fit_len, previous);
            let base_clamped = base_off.max(self.active_start_ms);
            let snapped = self.advance_past_quiet_lead_in(
                self.snap_to_phrase_valley(base_clamped, 1_500, 1_000, span_ms),
                span_ms,
            );
            let snapped_cost = self.section_cost_at(snapped, intensity, fit_len, previous);
            if snapped_cost <= base_cost + 0.14 {
                (snapped, snapped_cost)
            } else {
                (self.advance_past_quiet_lead_in(base_clamped, span_ms), base_cost)
            }
        };
        if span_ms >= 20_000 && !self.vocal_class.is_vocal() {
            let (_, hole) = self.slice_continuity_and_max_hole_ms(chosen_off, fit_len);
            if hole > 1_500 {
                if let Some(sustained_open) = self.find_first_sustained_entry(span_ms) {
                    chosen_off = sustained_open;
                    chosen_cost =
                        (self.section_cost_at(sustained_open, intensity, fit_len, previous) - 0.05)
                            .max(0.0);
                }
            }
        }
        (chosen_off, chosen_cost)
    }

    fn section_active_p75_dbfs(&self, start_ms: u64, duration_ms: u64) -> f64 {
        if self.energy.is_empty() || start_ms >= self.analyzed_duration {
            return (self.energy_mean * 36.0 - 45.0).clamp(-38.0, -8.0);
        }
        let s = (start_ms / 250) as usize;
        let e = start_ms
            .saturating_add(duration_ms)
            .min(self.analyzed_duration)
            .div_ceil(250) as usize;
        let lo = s.min(self.energy.len().saturating_sub(1));
        let hi = e.max(lo + 1).min(self.energy.len());
        let mut active: Vec<f64> = self.energy[lo..hi]
            .iter()
            .copied()
            .filter(|&v| v > 0.06)
            .map(|v| v * 36.0 - 45.0)
            .collect();
        if active.is_empty() {
            return (self.energy_mean * 36.0 - 45.0).clamp(-38.0, -8.0);
        }
        active.sort_by(|a, b| a.total_cmp(b));
        let idx = ((active.len() - 1) * 3) / 4;
        active[idx].clamp(-38.0, -6.0)
    }
}

#[cfg(test)]
fn choose(
    pool: &[Track],
    script: Option<&ScriptContext>,
    mood: &Mood,
    duration: u64,
    last: Option<(usize, u64)>,
) -> Option<(usize, u64)> {
    if mood.profile.id == "silence" {
        return None;
    }
    let mut best = None;
    let mut low = f64::MAX;
    let numbers: Vec<f64> = mood
        .profile
        .tempo
        .split('–')
        .filter_map(|n| n.parse().ok())
        .collect();
    let tempo = if numbers.len() == 2 {
        (numbers[0] + numbers[1]) / 2.
    } else {
        100.
    };
    for (i, t) in pool.iter().enumerate() {
        let matching = relevance(&t.name.to_lowercase(), mood.profile);
        let previous = last.filter(|(idx, _)| *idx == i).map(|(_, t)| t);
        let (off, cost) = t.best_section(mood.intensity, duration.min(t.duration), previous);
        let err = t.bpm.map_or(0.45, |b| (b - tempo).abs() / 90.);
        let penalty = if t.duration < duration { 0.35 } else { 0. };
        let score = cost + err + penalty + if previous.is_some() { 0.12 } else { 0. }
            - matching.min(4) as f64 * 0.45
            - script.map_or(0., |s| s.track_bonus(&t.name));
        if score < low {
            best = Some((i, off));
            low = score;
        }
    }
    best
}

fn enrich_track_from_library(t: &mut Track, entry: &SoundAssetEntry) {
    t.name = entry.title.clone();
    t.is_diegetic_candidate = looks_like_diegetic_track_name(&t.name);
    t.vocal_class = entry.vocal_class;
    t.root_policy = entry.root_policy;
    // 仅当音库探测算法版本最新且非零时才复用，绝不用旧版/未探测的 0ms 覆盖新鲜 K-weighted 计算
    if entry.probed && entry.probe_version == sound_library::CURRENT_PROBE_VERSION {
        if entry.active_start_ms > t.active_start_ms && entry.active_start_ms + 3_000 < t.duration {
            t.active_start_ms = entry.active_start_ms;
        }
        if entry.chorus_entry_ms > t.active_start_ms {
            t.chorus_entry_ms = entry.chorus_entry_ms;
        }
        if entry.pre_chorus_ms > t.active_start_ms {
            t.pre_chorus_ms = entry.pre_chorus_ms;
        }
        if entry.entries_ms.len() > t.entries_ms.len() {
            t.entries_ms = entry.entries_ms.clone();
        }
    }
    if let Some(bpm)=super::library_tags::trusted_bpm(Path::new(&entry.path)){t.bpm=Some(bpm);}
    t.bank_id = Some(entry.bank_id);
    t.paired_bank_id = entry.paired_bank_id;
    t.is_motif = entry.is_motif;
    t.era = entry.era.clone();
    t.instruments = entry.instruments.clone();
    t.is_official_fallback = entry.is_official_fallback;
    for tag in &entry.mood_tags {
        if !t.mood_tags.contains(tag) {
            t.mood_tags.push(tag.clone());
        }
    }
    super::library_tags::filter_track(Path::new(&entry.path),&mut t.mood_tags);
}

#[cfg(test)]
fn choose_diverse(
    pool: &[Track],
    script: Option<&ScriptContext>,
    scene: &PlannedEpisodeScene,
    duration: u64,
    last: Option<(usize, u64, &'static str)>,
    used_moods_by_track: &HashMap<usize, HashSet<&'static str>>,
    track_scene_counts: &HashMap<usize, usize>,
) -> Option<(usize, u64, &'static str)> {
    choose_diverse_routed(
        pool,
        script,
        scene,
        duration,
        last,
        used_moods_by_track,
        track_scene_counts,
        VocalPolicy::Auto,
        SongWindowKind::StandardScene,
        0.25,
        &HashSet::new(),
        None,
        None,
    )
}

fn detect_scene_impact_offset_ms(p: &ProjectFile, scene: &PlannedEpisodeScene) -> Option<u64> {
    let lo = scene.music_start_ms.saturating_add(1_500);
    let hi = scene.music_end_ms.saturating_sub(1_500);
    if hi <= lo {
        return None;
    }
    for m in &p.markers {
        if m.at_ms >= lo && m.at_ms <= hi {
            let lbl = m.label.as_str();
            if [
                "高潮", "反转", "爆发", "爆点", "冲击", "震惊", "?!", "？！", "！？", "!",
                "碎瓷", "捏碎", "拍桌", "踹门", "拔刀", "出鞘", "摔盆", "砸椅", "闪白",
                "打脸", "揭穿", "亮相",
            ]
            .iter()
            .any(|k| lbl.contains(k))
            {
                return Some(m.at_ms - scene.music_start_ms);
            }
        }
    }
    for sub in &p.subtitles {
        if sub.start_ms >= lo && sub.start_ms <= hi
            && (sub.text.contains("？！") || sub.text.contains("！？"))
        {
            return Some(sub.start_ms - scene.music_start_ms);
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn choose_diverse_routed(
    pool: &[Track],
    script: Option<&ScriptContext>,
    scene: &PlannedEpisodeScene,
    duration: u64,
    last: Option<(usize, u64, &'static str)>,
    used_moods_by_track: &HashMap<usize, HashSet<&'static str>>,
    track_scene_counts: &HashMap<usize, usize>,
    vocal_policy: VocalPolicy,
    song_window: SongWindowKind,
    speech_ratio: f64,
    cooldown_paths: &HashSet<String>,
    impact_offset_ms: Option<u64>,
    era_hint: Option<&str>,
) -> Option<(usize, u64, &'static str)> {
    if scene.profile.id == "silence" || pool.is_empty() {
        return None;
    }
    let has_non_diegetic_tracks = pool.iter().any(|t| !t.is_diegetic_candidate);
    let has_auto_tracks = pool
        .iter()
        .any(|t| t.root_policy == sound_library::LibraryRootPolicy::AutoAndManual);
    let is_light_mood = matches!(scene.profile.id, "lively" | "daily" | "quiet")
        || (script.is_some_and(|s| s.edit_genre == "comedy")
            && !matches!(scene.profile.id, "ambush" | "chase" | "standoff" | "suspense" | "lament" | "vigilance"));
    let is_dark_or_tense = matches!(
        scene.profile.id,
        "ambush" | "chase" | "standoff" | "suspense" | "vigilance" | "lament"
    );
    let is_delicate_mood = matches!(scene.profile.id, "quiet" | "lament" | "suspense");
    let is_sad_or_dark = |t: &Track| -> bool {
        let ln = t.name.to_lowercase();
        t.mood_tags.iter().any(|tag| tag == "lament")
            || [
                "虐恋", "悲伤", "伤心", "催泪", "苦情", "sad", "lament", "tragic", "horror",
                "暗黑", "恐怖",
            ]
            .iter()
            .any(|kw| ln.contains(kw))
    };
    let is_cheerful_track = |t: &Track| -> bool {
        let ln = t.name.to_lowercase();
        (t.mood_tags.iter().any(|tag| tag == "lively")
            && !t.mood_tags.iter().any(|tag| matches!(tag.as_str(), "suspense" | "ambush" | "standoff" | "chase" | "lament")))
            || ["轻快", "欢快", "搞笑", "喜剧", "吃肉肉", "小甜曲", "playful", "comedy", "happy"]
                .iter()
                .any(|kw| ln.contains(kw))
    };
    let has_non_sad_tracks = pool.iter().any(|t| !is_sad_or_dark(t));
    let has_non_cheerful_tracks = pool.iter().any(|t| !is_cheerful_track(t));
    let has_full_length_ost = pool
        .iter()
        .any(|x| !x.is_official_fallback && x.duration >= 55_000 && x.sustained_continuity >= 0.72);
    let numbers: Vec<f64> = scene
        .profile
        .tempo
        .split('–')
        .filter_map(|n| n.parse().ok())
        .collect();
    let tempo = if numbers.len() == 2 {
        (numbers[0] + numbers[1]) / 2.
    } else {
        100.
    };
    let intensity = f64::from(scene.intensity_ref) / 100.0;
    let is_diegetic_scene = scene.sound_role == SoundRole::DiegeticMusic;

    let mut best: Option<(usize, u64, &'static str)> = None;
    let mut low = f64::MAX;

    for (i, t) in pool.iter().enumerate() {
        // 人声歌曲与高光策略防火墙（InstrumentalOnly 绝对硬拦截，即使池中暂无纯器乐也不偷偷放行人声）
        if t.vocal_class.is_vocal() {
            if vocal_policy == VocalPolicy::InstrumentalOnly {
                continue;
            }
            if matches!(song_window, SongWindowKind::DenseDialogue | SongWindowKind::StandardScene)
                && (t.vocal_class == VocalClass::VocalChinese || speech_ratio > 0.35)
            {
                continue;
            }
        }
        // HighlightAndManualOnly 目录严禁泄露到普通对白/背景铺底
        if has_auto_tracks
            && t.root_policy == sound_library::LibraryRootPolicy::HighlightAndManualOnly
            && !matches!(
                song_window,
                SongWindowKind::CliffhangerHook | SongWindowKind::EmotionalMontage
            )
        {
            continue;
        }

        let low_name = t.name.to_lowercase();
        let exact_match = relevance(&low_name, scene.profile);
        let func_match = if low_name.contains(scene.dramatic_function) { 3u32 } else { 0 };
        let previous_off = last.filter(|(idx, _, _)| *idx == i).map(|(_, off, _)| off);
        let (mut off, cost) = t.choose_musical_entry(
            scene.profile.id,
            intensity,
            duration,
            impact_offset_ms,
            previous_off,
        );
        off = off.max(t.active_start_ms);
        if t.vocal_class.is_vocal()
            && matches!(
                song_window,
                SongWindowKind::CliffhangerHook | SongWindowKind::EmotionalMontage
            )
            && t.chorus_entry_ms > t.active_start_ms
            && t.chorus_entry_ms + 8_000 <= t.duration
        {
            off = t.chorus_entry_ms;
        }
        // 倍频/半速等距节拍匹配：避免慢速低鸣/钢琴曲因能量包络测出倍速 BPM 被错误重罚
        let err = t.bpm.map_or(0.42, |b| {
            (b - tempo)
                .abs()
                .min((b * 0.5 - tempo).abs())
                .min((b * 2.0 - tempo).abs())
                / 90.0
        });
        let short_pen = if t.duration.saturating_sub(off) >= duration {
            0.0 // 单段完整覆盖整场，零循环接缝
        } else if t.duration.saturating_sub(t.active_start_ms) >= duration {
            0.22
        } else {
            0.68 + ((duration.saturating_sub(t.duration)) as f64 / duration.max(1) as f64).clamp(0.0, 0.52)
        };
        let bumper_or_sparse_pen = if has_full_length_ost {
            let (slice_cont, slice_hole_ms) = if duration >= 18_000 {
                t.slice_continuity_and_max_hole_ms_with_delicate(off, duration, is_delicate_mood)
            } else {
                (t.sustained_continuity, 0)
            };
            let min_cont = if is_delicate_mood { 0.72 } else { 0.82 };
            let hole_limit = if is_delicate_mood { 2_250 } else { 1_250 };
            let sparse = if slice_cont < min_cont {
                (min_cont - slice_cont) * 4.5
            } else {
                0.0
            } + if slice_hole_ms > hole_limit {
                ((slice_hole_ms - hole_limit) as f64 / 1_000.0).min(3.0) * 0.75
            } else {
                0.0
            };
            let bumper = if t.duration < 48_000
                || low_name.contains("30秒")
                || low_name.contains("15秒")
                || low_name.contains("片头")
            {
                1.8
            } else if low_name.contains("60秒") || low_name.contains("60s") {
                1.2
            } else {
                0.0
            };
            sparse + bumper
        } else {
            0.0
        };
        // 时代强隔离惩罚与同年代亲和加权：避免古装剧落入无年代标签的英文电子/竞赛曲目
        let has_guzhuang_tracks = pool
            .iter()
            .any(|x| x.era.as_deref() == Some("guzhuang") || looks_like_ancient_track_name(&x.name));
        let has_modern_tracks = pool.iter().any(|x| x.era.as_deref() == Some("modern"));
        let has_period_tracks = pool.iter().any(|x| x.era.as_deref() == Some("period"));
        let has_cjk_name = t.name.chars().any(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c));
        let has_modern_inst = t.instruments.iter().any(|ins| ins == "电子" || ins == "爵士");
        let era_penalty = match era_hint {
            Some("modern")
                if t.era.as_deref() == Some("guzhuang") || looks_like_ancient_track_name(&t.name) =>
            {
                12.0
            }
            Some("modern") if has_modern_tracks && t.era.as_deref() == Some("modern") => -0.85,
            Some("guzhuang")
                if t.era.as_deref() == Some("modern")
                    || has_modern_inst
                    || looks_like_modern_pop_track_name(&t.name) =>
            {
                12.0
            }
            Some("guzhuang")
                if has_guzhuang_tracks
                    && (t.era.as_deref() == Some("guzhuang")
                        || looks_like_ancient_track_name(&t.name)) =>
            {
                -1.15
            }
            Some("guzhuang") if has_guzhuang_tracks && t.era.is_none() && !has_cjk_name => 0.85,
            Some("period")
                if (t.era.as_deref() == Some("guzhuang") && looks_like_ancient_track_name(&t.name))
                    || has_modern_inst =>
            {
                8.0
            }
            Some("period") if has_period_tracks && t.era.as_deref() == Some("period") => -0.95,
            _ => 0.0,
        };

        // 声音分层强隔离：剧情内舞曲优先给剧情内音乐段，严禁强套到悬疑/恐怖/危机/反转剧情 BGM！
        let role_adj = if is_diegetic_scene {
            if t.is_diegetic_candidate { -1.8 } else { 0.35 }
        } else if t.is_diegetic_candidate && has_non_diegetic_tracks {
            2.6
        } else {
            0.0
        };

        // 智能歌曲窗口加权
        let vocal_adj = if is_diegetic_scene {
            0.0
        } else {
            match (vocal_policy, song_window, t.vocal_class) {
                (VocalPolicy::PreferSongsOnHighlights, SongWindowKind::CliffhangerHook | SongWindowKind::EmotionalMontage, VocalClass::VocalChinese | VocalClass::VocalForeignOrHum) => -2.4,
                (VocalPolicy::Auto, SongWindowKind::CliffhangerHook, VocalClass::VocalChinese | VocalClass::VocalForeignOrHum) => -1.8,
                (VocalPolicy::Auto, SongWindowKind::EmotionalMontage, VocalClass::VocalChinese | VocalClass::VocalForeignOrHum) => -1.25,
                (VocalPolicy::Auto | VocalPolicy::PreferSongsOnHighlights, SongWindowKind::SwaggerEntrance, VocalClass::VocalForeignOrHum) => -1.1,
                (_, SongWindowKind::StandardScene, VocalClass::VocalChinese) => 1.6,
                (_, SongWindowKind::DenseDialogue, VocalClass::VocalForeignOrHum) => 1.4,
                _ => 0.0,
            }
        };

        // 剧集冷却与主题曲复现
        let continuity_adj = if t.is_motif {
            -0.65
        } else if cooldown_paths.contains(&t.path) && pool.len() >= 3 {
            1.4
        } else {
            0.0
        };
        let has_user_tracks = pool.iter().any(|x| !x.is_official_fallback);
        let fallback_adj = if has_user_tracks && t.is_official_fallback { 2.5 } else { 0.0 };

        // 反单调多样性约束：不同情绪场次尽量选不同曲目，相邻场次避免连播同一首曲目，适度轮换候选情绪库。
        let cross_mood_penalty = match used_moods_by_track.get(&i) {
            Some(used) if !used.is_empty() && !used.contains(scene.profile.id) && pool.len() >= 2 => {
                0.95
            }
            _ => 0.0,
        };
        let adj_change_penalty = match last {
            Some((prev_i, _, _)) if prev_i == i && !is_diegetic_scene && pool.len() >= 2 => 0.85,
            Some((prev_i, _, _)) if prev_i == i => 0.14,
            _ => 0.0,
        };
        let reuse_fatigue = if !is_diegetic_scene && pool.len() >= 3 {
            (*track_scene_counts.get(&i).unwrap_or(&0) as f64) * 0.28
        } else {
            0.0
        };

        let tag_hit = if t.mood_tags.iter().any(|tag| tag == scene.profile.id) { 1u32 } else { 0 };
        let match_bonus = (exact_match + func_match + tag_hit).min(6) as f64 * 0.48;
        let polarity_penalty = if (is_light_mood && has_non_sad_tracks && is_sad_or_dark(t))
            || (is_dark_or_tense && has_non_cheerful_tracks && is_cheerful_track(t))
        {
            8.0
        } else {
            0.0
        };
        let score = cost
            + err
            + short_pen
            + bumper_or_sparse_pen
            + era_penalty
            + role_adj
            + vocal_adj
            + continuity_adj
            + fallback_adj
            + cross_mood_penalty
            + adj_change_penalty
            + reuse_fatigue
            + polarity_penalty
            - match_bonus
            - script.map_or(0., |s| s.track_bonus(&t.name));

        let quality = if (is_diegetic_scene && t.is_diegetic_candidate) || exact_match >= 3 || func_match > 0 {
            "exact"
        } else if exact_match > 0 || tag_hit > 0 {
            "compatible"
        } else {
            "fallback"
        };

        if score < low {
            best = Some((i, off, quality));
            low = score;
        }
    }
    best
}

pub fn discover_local_music_paths(dirs: &[std::path::PathBuf]) -> Vec<String> {
    let mut found = Vec::new();
    let mut seen = HashSet::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        let mut files: Vec<_> = entries
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && p.extension()
                        .and_then(|x| x.to_str())
                        .is_some_and(|ext| matches!(ext.to_ascii_lowercase().as_str(), "mp3" | "wav" | "m4a" | "flac"))
            })
            .collect();
        files.sort();
        for f in files {
            let s = dunce::simplified(&f).display().to_string();
            if seen.insert(s.clone()) {
                found.push(s);
                if found.len() >= 24 {
                    return found;
                }
            }
        }
    }
    found
}

fn suggest_licensed_library_for_mood(profile_id: &str) -> &'static str {
    match profile_id {
        "reversal" => "内置授权库：反转蓄力张力（Reversal Tension）",
        "suspense" => "内置授权库：悬疑紧迫脉冲（Suspense Pulse）",
        "vigilance" | "standoff" => "内置授权库：暗黑悬疑低鸣（Mystery Drone）",
        "chase" | "ambush" | "epic" => "内置授权库：高燃动作追击（Action Chase）",
        "lament" | "resolve" => "内置授权库：虐恋情绪钢琴（Emotional Piano）",
        "quiet" | "daily" => "内置授权库：甜宠温暖旋律（Warm Romance）",
        "lively" => "内置授权库：轻快温暖旋律（Warm Romance / Comedy）",
        _ => "内置授权库：暗黑悬疑低鸣（Mystery Drone）",
    }
}

fn mood_family(profile_id: &str) -> u8 {
    match profile_id {
        "silence" => 0,
        "ambush" | "chase" | "standoff" | "vigilance" | "suspense" => 1, // 危机/对峙/悬疑张力群
        "reversal" | "resolve" | "epic" => 2,                            // 破局/反转/史诗高潮群
        "lament" | "quiet" => 3,                                         // 悲怆/抒情群
        "lively" | "daily" => 4,                                         // 轻快/日常/喜剧群
        _ => 1,
    }
}

/// 将相邻剧情节拍合并为 45–95s 完整整曲宏观乐章（1–3 首贯穿全集），
/// 严格隔离情绪家族（悲伤/抒情 Family 3 绝不与危机/高燃 Family 1/2 混并）、
/// 绝不跨越 `time_jumps` / `DiegeticMusic` / 剧本显式留白 / 受保护高光歌曲窗口。
#[cfg(test)]
fn merge_scenes_into_musical_movements(scenes: &[PlannedEpisodeScene]) -> Vec<PlannedEpisodeScene> {
    merge_scenes_into_musical_movements_with_guards(scenes, &[], &HashSet::new())
}

pub(crate) fn merge_scenes_into_musical_movements_with_guards(
    scenes: &[PlannedEpisodeScene],
    time_jump_cuts: &[u64],
    protected_indices: &HashSet<usize>,
) -> Vec<PlannedEpisodeScene> {
    let crosses_time_jump = |a_end: u64, b_start: u64| -> bool {
        time_jump_cuts
            .iter()
            .any(|&cut| cut >= a_end.saturating_sub(250) && cut <= b_start.saturating_add(250))
    };
    let families_compatible = |a_id: &str, b_id: &str| -> bool {
        let fa = mood_family(a_id);
        let fb = mood_family(b_id);
        match (fa, fb) {
            (0, _) | (_, 0) => false,
            (1 | 2, 1 | 2) => true,
            (3, 3) => true,
            (4, 4) => true,
            _ => false,
        }
    };
    let is_explicit_pause = |s: &PlannedEpisodeScene| -> bool {
        s.silence_reason.starts_with("剧本显式")
    };
    let has_tail_explicit_pause = |s: &PlannedEpisodeScene| -> bool {
        is_explicit_pause(s) && s.local_silence_tail_ms > 0
    };
    let has_head_explicit_pause = |s: &PlannedEpisodeScene| -> bool {
        is_explicit_pause(s) && s.local_silence_head_ms > 0
    };

    let mut bridged = scenes.to_vec();
    for k in 0..bridged.len().saturating_sub(1) {
        if crosses_time_jump(bridged[k].end_ms, bridged[k + 1].start_ms)
            || protected_indices.contains(&k)
            || protected_indices.contains(&(k + 1))
        {
            continue;
        }
        if bridged[k].sound_role == SoundRole::DramaticBgm
            && bridged[k + 1].sound_role == SoundRole::DramaticBgm
            && bridged[k].profile.id != "silence"
            && bridged[k + 1].profile.id != "silence"
            && families_compatible(bridged[k].profile.id, bridged[k + 1].profile.id)
            && bridged[k].end_ms == bridged[k + 1].start_ms
            && bridged[k + 1].local_silence_head_ms == 0
            && bridged[k].local_silence_tail_ms > 0
            && bridged[k].local_silence_tail_ms <= 3_500
            && bridged[k].silence_reason.starts_with("按「")
            && !is_explicit_pause(&bridged[k])
        {
            bridged[k].music_end_ms = bridged[k].end_ms;
            bridged[k].local_silence_tail_ms = 0;
            bridged[k].silence_reason.clear();
        }
    }

    let fold_title = |a: &str, b: &str| -> String {
        let first = a.split(" → ").next().unwrap_or(a);
        let last = b.split(" → ").last().unwrap_or(b);
        let s = if first == last {
            first.to_string()
        } else {
            format!("{first} → {last}")
        };
        s.chars().take(72).collect()
    };
    let fold_into = |cur: &mut PlannedEpisodeScene, sc: &PlannedEpisodeScene| {
        let cur_span = cur.music_end_ms.saturating_sub(cur.music_start_ms);
        let next_span = sc.music_end_ms.saturating_sub(sc.music_start_ms);
        cur.end_ms = sc.end_ms;
        cur.music_end_ms = sc.music_end_ms;
        cur.local_silence_tail_ms = sc.local_silence_tail_ms;
        if sc.local_silence_tail_ms > 0 {
            cur.silence_reason = sc.silence_reason.clone();
        } else if cur.local_silence_head_ms == 0 {
            cur.silence_reason.clear();
        }
        cur.rectified |= sc.rectified;
        cur.title = fold_title(&cur.title, &sc.title);
        if sc.intensity_ref > cur.intensity_ref.saturating_add(6)
            || (next_span > cur_span && sc.intensity_ref >= cur.intensity_ref)
        {
            cur.profile = sc.profile;
            cur.dramatic_function = sc.dramatic_function;
            cur.feeling = sc.feeling.clone();
        }
        cur.intensity_ref = cur.intensity_ref.max(sc.intensity_ref);
    };
    let compat = |a: &PlannedEpisodeScene, b: &PlannedEpisodeScene| -> bool {
        a.sound_role == SoundRole::DramaticBgm
            && b.sound_role == SoundRole::DramaticBgm
            && a.profile.id != "silence"
            && b.profile.id != "silence"
            && a.music_end_ms == b.music_start_ms
            && !has_tail_explicit_pause(a)
            && !has_head_explicit_pause(b)
            && !crosses_time_jump(a.end_ms, b.start_ms)
            && families_compatible(a.profile.id, b.profile.id)
    };
    // 二次孤立短乐段收口专用：温情 `quiet` 与低强度 `lament`(<72) 绝不与危机/动作混并，
    // 仅允许高强度悲壮转折 `lament`(>=72) 并入相邻 Family 1/2 戏剧乐章避免 12s 碎切。
    let compat_short_fold = |a: &PlannedEpisodeScene, b: &PlannedEpisodeScene| -> bool {
        if compat(a, b) {
            return true;
        }
        let base_ok = a.sound_role == SoundRole::DramaticBgm
            && b.sound_role == SoundRole::DramaticBgm
            && a.profile.id != "silence"
            && b.profile.id != "silence"
            && a.music_end_ms == b.music_start_ms
            && !has_tail_explicit_pause(a)
            && !has_head_explicit_pause(b)
            && !crosses_time_jump(a.end_ms, b.start_ms);
        if !base_ok {
            return false;
        }
        let is_intense_tragic = |s: &PlannedEpisodeScene| s.profile.id == "lament" && s.intensity_ref >= 72;
        let is_dramatic_12 = |s: &PlannedEpisodeScene| matches!(mood_family(s.profile.id), 1 | 2);
        (is_intense_tragic(a) && is_dramatic_12(b)) || (is_dramatic_12(a) && is_intense_tragic(b))
    };

    let total_end = bridged.last().map_or(0, |s| s.end_ms);
    let mut movements: Vec<PlannedEpisodeScene> = Vec::with_capacity(bridged.len());
    let mut movement_protected: Vec<bool> = Vec::with_capacity(bridged.len());
    for (idx, sc) in bridged.iter().enumerate() {
        let cur_prot = protected_indices.contains(&idx);
        let should_merge = if let Some(cur) = movements.last() {
            let prev_prot = movement_protected.last().copied().unwrap_or(false);
            if cur_prot || prev_prot || !compat(cur, sc) {
                false
            } else {
                let cur_span = cur.music_end_ms.saturating_sub(cur.music_start_ms);
                let next_span = sc.music_end_ms.saturating_sub(sc.music_start_ms);
                let combined = cur_span.saturating_add(next_span);
                let remaining_after_cur = total_end.saturating_sub(cur.music_end_ms);
                let major_turn = mood_family(cur.profile.id) != mood_family(sc.profile.id)
                    && ((sc.intensity_ref >= 78 && sc.intensity_ref >= cur.intensity_ref.saturating_add(12))
                        || (cur.intensity_ref >= 78 && cur.intensity_ref >= sc.intensity_ref.saturating_add(18)));
                let start_new_act = (cur_span >= 40_000 && remaining_after_cur >= 30_000 && combined > 92_000)
                    || (major_turn && cur_span >= 24_000 && next_span >= 24_000 && remaining_after_cur >= 24_000);
                !start_new_act && combined <= 96_000
            }
        } else {
            false
        };
        if should_merge {
            fold_into(movements.last_mut().unwrap(), sc);
        } else {
            movements.push(sc.clone());
            movement_protected.push(cur_prot);
        }
    }
    // 二次收口：任何 < 24s 的非受保护孤立短乐段优先并入相邻较短的兼容乐章（≤ 110s）
    let mut i = 0usize;
    while i < movements.len() {
        let span = movements[i].music_end_ms.saturating_sub(movements[i].music_start_ms);
        if !movement_protected[i]
            && movements[i].sound_role == SoundRole::DramaticBgm
            && movements[i].profile.id != "silence"
            && span < 24_000
        {
            let can_prev = i > 0
                && !movement_protected[i - 1]
                && compat_short_fold(&movements[i - 1], &movements[i])
                && movements[i - 1]
                    .music_end_ms
                    .saturating_sub(movements[i - 1].music_start_ms)
                    + span
                    <= 110_000;
            let can_next = i + 1 < movements.len()
                && !movement_protected[i + 1]
                && compat_short_fold(&movements[i], &movements[i + 1])
                && movements[i + 1]
                    .music_end_ms
                    .saturating_sub(movements[i + 1].music_start_ms)
                    + span
                    <= 110_000;
            let pick_prev = match (can_prev, can_next) {
                (true, true) => {
                    let ps = movements[i - 1].music_end_ms - movements[i - 1].music_start_ms;
                    let ns = movements[i + 1].music_end_ms - movements[i + 1].music_start_ms;
                    ps <= ns
                }
                (true, false) => true,
                (false, true) => false,
                (false, false) => {
                    i += 1;
                    continue;
                }
            };
            let cur = movements.remove(i);
            movement_protected.remove(i);
            if pick_prev {
                fold_into(&mut movements[i - 1], &cur);
                i = i.saturating_sub(1);
            } else {
                let mut merged = cur;
                fold_into(&mut merged, &movements[i]);
                movements[i] = merged;
            }
            continue;
        }
        i += 1;
    }
    // 三次收口：长片中清理 < 6.5s 孤立短乐段（bridge 短局部停顿 / 吸收紧邻残尾 / 孤立极短转留白）
    if total_end >= 25_000 {
        let can_bridge_short_pair = |a: &PlannedEpisodeScene, b: &PlannedEpisodeScene| -> bool {
            let gap = b.music_start_ms.saturating_sub(a.music_end_ms);
            let is_intense_tragic =
                |s: &PlannedEpisodeScene| s.profile.id == "lament" && s.intensity_ref >= 72;
            let is_dramatic_12 =
                |s: &PlannedEpisodeScene| matches!(mood_family(s.profile.id), 1 | 2);
            let family_ok = families_compatible(a.profile.id, b.profile.id)
                || (is_intense_tragic(a) && is_dramatic_12(b))
                || (is_dramatic_12(a) && is_intense_tragic(b));
            a.sound_role == SoundRole::DramaticBgm
                && b.sound_role == SoundRole::DramaticBgm
                && a.profile.id != "silence"
                && b.profile.id != "silence"
                && a.end_ms == b.start_ms
                && !crosses_time_jump(a.end_ms, b.start_ms)
                && gap <= 3_500
                && family_ok
                && b.music_end_ms.saturating_sub(a.music_start_ms) <= 115_000
        };
        let mut i = 0usize;
        while i < movements.len() {
            let span = movements[i]
                .music_end_ms
                .saturating_sub(movements[i].music_start_ms);
            if movements[i].sound_role == SoundRole::DramaticBgm
                && movements[i].profile.id != "silence"
                && span < 6_500
            {
                if i > 0 && can_bridge_short_pair(&movements[i - 1], &movements[i]) {
                    movements[i - 1].music_end_ms = movements[i - 1].end_ms;
                    movements[i - 1].local_silence_tail_ms = 0;
                    let cur = movements.remove(i);
                    movement_protected.remove(i);
                    fold_into(&mut movements[i - 1], &cur);
                    i = i.saturating_sub(1);
                    continue;
                }
                if i + 1 < movements.len() && can_bridge_short_pair(&movements[i], &movements[i + 1]) {
                    movements[i].music_end_ms = movements[i].end_ms;
                    movements[i].local_silence_tail_ms = 0;
                    movements[i + 1].music_start_ms = movements[i + 1].start_ms;
                    movements[i + 1].local_silence_head_ms = 0;
                    let cur = movements.remove(i);
                    movement_protected.remove(i);
                    let mut merged = cur;
                    fold_into(&mut merged, &movements[i]);
                    movements[i] = merged;
                    continue;
                }
                if span < 5_000 {
                    let can_prev = i > 0
                        && movements[i - 1].sound_role == SoundRole::DramaticBgm
                        && movements[i - 1].profile.id != "silence"
                        && movements[i - 1].music_end_ms == movements[i].music_start_ms
                        && !crosses_time_jump(movements[i - 1].end_ms, movements[i].start_ms)
                        && movements[i]
                            .music_end_ms
                            .saturating_sub(movements[i - 1].music_start_ms)
                            <= 115_000;
                    let can_next = i + 1 < movements.len()
                        && movements[i + 1].sound_role == SoundRole::DramaticBgm
                        && movements[i + 1].profile.id != "silence"
                        && movements[i].music_end_ms == movements[i + 1].music_start_ms
                        && !crosses_time_jump(movements[i].end_ms, movements[i + 1].start_ms)
                        && movements[i + 1]
                            .music_end_ms
                            .saturating_sub(movements[i].music_start_ms)
                            <= 115_000;
                    let pick_prev = match (can_prev, can_next) {
                        (true, true) => {
                            let ps = movements[i - 1]
                                .music_end_ms
                                .saturating_sub(movements[i - 1].music_start_ms);
                            let ns = movements[i + 1]
                                .music_end_ms
                                .saturating_sub(movements[i + 1].music_start_ms);
                            ps <= ns
                        }
                        (true, false) => true,
                        (false, true) => false,
                        (false, false) => false,
                    };
                    if can_prev || can_next {
                        let cur = movements.remove(i);
                        movement_protected.remove(i);
                        if pick_prev {
                            fold_into(&mut movements[i - 1], &cur);
                            i = i.saturating_sub(1);
                        } else {
                            let mut merged = cur;
                            fold_into(&mut merged, &movements[i]);
                            movements[i] = merged;
                        }
                        continue;
                    }
                }
                if span < 4_500 {
                    movements[i].profile = &SILENCE;
                    movements[i].dramatic_function = "留白";
                    movements[i].intensity_ref = 0;
                    movements[i].music_start_ms = movements[i].start_ms;
                    movements[i].music_end_ms = movements[i].start_ms;
                    movements[i].sound_role = SoundRole::Silence;
                    movements[i].silence_kind = "keep_ambient";
                    movements[i].silence_reason = "过短孤立乐段转为自然留白".into();
                    movements[i].local_silence_head_ms = 0;
                    movements[i].local_silence_tail_ms = 0;
                }
            }
            i += 1;
        }
    }
    movements
}

pub fn plan(
    p: &mut ProjectFile,
    tools: &FfmpegTools,
    params: &Value,
    apply: bool,
) -> Result<Value, EditorError> {
    let total = p.total_duration_ms();
    if total < 100 {
        return Err(EditorError::invalid_input("请先导入视频"));
    }
    let density_param = params["music_density"]
        .as_str()
        .or_else(|| params["density"].as_str());
    let density = if let Some(raw) = density_param {
        MusicDensity::from_str_opt(Some(raw)).ok_or_else(|| {
            EditorError::invalid_input(format!(
                "不支持的配乐密度档位 {raw}，仅支持 diegetic_only / restrained / standard / dense / adaptive"
            ))
        })?
    } else {
        MusicDensity::resolve(None, p.audio_mix.music_density.as_deref(), super::script_context::current(p))
    };

    let vocal_policy = VocalPolicy::resolve(
        params["vocal_policy"].as_str(),
        p.audio_mix.vocal_policy.as_deref(),
    );
    // 双兼容 CLI `series_key` 与 RPC/MCP `series_id`
    let series_id = params["series_id"]
        .as_str()
        .or_else(|| params["series_key"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let fixed=p.workspace.sound_style.series.as_ref();
    let series_key=series_id.map(|v|super::series::music_scope(p,v)).transpose()?;
    let series_id=series_key.as_deref();
    let episode_index = fixed.and_then(|v|v["number"].as_u64()).or_else(||params["episode_index"].as_u64())
        .and_then(|v| u32::try_from(v).ok())
        .filter(|&v| v >= 1)
        .unwrap_or(1);
    let continue_tail = params["continue_tail"].as_bool().unwrap_or(false);
    let ledger = series_id.filter(|_|fixed.is_none()).and_then(|sid| {
        super::model::editor_data_root()
            .ok()
            .map(|root| {
                let mut ledger=load_series_continuity(&root,sid);
                ledger.tail=ledger.tails.get(&episode_index.saturating_sub(1)).cloned()
                    .or_else(||ledger.tail.filter(|v|v.episode_index.checked_add(1)==Some(episode_index)));
                ledger
            })
    });
    let mut cooldown_paths: HashSet<String> = ledger
        .as_ref()
        .map(|l| {
            l.history
                .iter()
                .filter(|h| h.episode_index < episode_index && episode_index.saturating_sub(h.episode_index) <= 2)
                .flat_map(|h| h.used_paths.iter().cloned())
                .collect()
        })
        .unwrap_or_default();

    let script = super::script_context::current(p);
    let planned_scenes = plan_episode_scenes(p, density);
    let needed_profiles: Vec<&str> = {
        let mut s = HashSet::new();
        let mut v = Vec::new();
        for sc in &planned_scenes {
            if sc.profile.id != "silence" && s.insert(sc.profile.id) {
                v.push(sc.profile.id);
            }
        }
        v
    };
    let era_hint: Option<&str> = infer_era_hint(p, script);
    let rotation_seed: u64 = {
        use sha2::{Digest, Sha256};
        let key = format!("{}:{}:{episode_index}", p.project_id, series_id.unwrap_or(""));
        let h = Sha256::digest(key.as_bytes());
        u64::from_le_bytes([h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]])
    };

    let spoken = Ducking::analyze(p, tools)?;
    let mut paths = Vec::new();
    let mut explicit_paths = false;
    if let Some(values) = params["paths"].as_array() {
        for v in values {
            let path = v
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| EditorError::invalid_input("曲目路径不能为空"))?;
            paths.push(path.to_owned());
        }
        explicit_paths = !paths.is_empty();
    }
    let has_script_ctx = script.is_some();
    let vocal_policy = if vocal_policy == VocalPolicy::Auto
        && !has_script_ctx
        && p.subtitles.is_empty()
        && !explicit_paths
    {
        VocalPolicy::InstrumentalOnly
    } else {
        vocal_policy
    };
    let strict_paths = params["strict_paths"].as_bool().unwrap_or(false);
    let mut library_meta_by_path: HashMap<String, SoundAssetEntry> = HashMap::new();
    if !strict_paths {
        // 若用户显式传入 music_dir，优先使用指定目录而非被全局音库静默忽略
        if !explicit_paths {
            if let Some(dir) = params["music_dir"].as_str().filter(|s| !s.trim().is_empty()) {
                let search_dirs = vec![
                    std::path::PathBuf::from(dir).join("配乐素材"),
                    std::path::PathBuf::from(dir),
                ];
                paths.extend(discover_local_music_paths(&search_dirs));
            }
        }
        // 优先从持久化本地音库中按时代/冷却/轮换种子预筛最多 36 首多元纯器乐 + 高光歌曲
        if !explicit_paths && paths.is_empty() {
            if let Ok(root) = super::model::editor_data_root() {
                let lib_entries = sound_library::select_pool_for_episode_at_with_context(
                    &root,
                    tools,
                    &needed_profiles,
                    era_hint,
                    vocal_policy != VocalPolicy::InstrumentalOnly,
                    36,
                    rotation_seed,
                    &cooldown_paths,
                );
                for entry in lib_entries {
                    if Path::new(&entry.path).is_file() {
                        paths.push(entry.path.clone());
                        library_meta_by_path.insert(entry.path.clone(), entry);
                    }
                }
            }
            // 若已挂载真实本地音库，则仅保留剧情内音乐（如车载舞曲），避免旧示范曲目占坑；
            // 未挂载时保留原 A3 有效素材兼容单测与离线环境。
            for clip in p
                .audio_clips
                .iter()
                .filter(|v| v.track_id == "a3" && !v.muted && Path::new(&v.path).is_file())
            {
                let is_diegetic = clip
                    .stem_origin
                    .as_deref()
                    .is_some_and(|s| s.starts_with("diegetic_music"))
                    || looks_like_diegetic_track_name(&clip.label);
                if library_meta_by_path.is_empty() || is_diegetic {
                    paths.push(clip.path.clone());
                }
            }
        }
        // 若需要跨集续接且上集尾音曲目不在池中，显式补入候选池
        if continue_tail {
            if let Some(ref prev_tail) = ledger.as_ref().and_then(|l| l.tail.as_ref()) {
                if episode_index > prev_tail.episode_index && Path::new(&prev_tail.path).is_file() {
                    paths.push(prev_tail.path.clone());
                }
            }
        }
        // 兼容旧 music-library 目录兜底（仅当显式传入路径不足或未挂载全局音库）
        if paths.len() < 12 && !explicit_paths {
            if let Ok(root) = super::model::editor_data_root() {
                paths.extend(discover_local_music_paths(&[root.join("music-library")]));
            }
        }
    }
    let mut seen = HashSet::new();
    paths.retain(|p| seen.insert(p.clone()));
    let pool_cap = if library_meta_by_path.is_empty() { 24 } else { 40 };
    if paths.len() > pool_cap {
        paths.truncate(pool_cap);
    }

    let mut pool = Vec::new();
    let mut skipped_corrupt_tracks = 0usize;
    for path in &paths {
        // 单首损坏或 <1s 文件跳过而不中断整集配乐规划
        let mut track = match inspect_track(tools, Path::new(path)) {
            Ok(t) => t,
            Err(_) => {
                skipped_corrupt_tracks += 1;
                continue;
            }
        };
        if let Some(meta) = library_meta_by_path.get(path) {
            enrich_track_from_library(&mut track, meta);
        }
        if let Some(clip) = p
            .audio_clips
            .iter()
            .find(|c| c.track_id == "a3" && c.path == *path && !c.label.trim().is_empty())
        {
            // 仅当未从音库拿到元数据时回退 clip 标签，避免用户重命名抹掉曲库情绪词
            if !library_meta_by_path.contains_key(path) {
                track.name = clip.label.clone();
            }
            if clip.stem_origin.as_deref().is_some_and(|s| s.starts_with("diegetic_music")) {
                track.is_diegetic_candidate = true;
            }
        }
        if super::series::cooling(p,Path::new(path)){cooldown_paths.insert(path.clone());}
        super::library_tags::filter_track(Path::new(path),&mut track.mood_tags);
        pool.push(track);
    }
    let _ = skipped_corrupt_tracks;

    // 关键修复：先用未桥接的原始语音区间识别受保护高光歌曲窗口，再做宏观乐章合并，
    // 既杜绝合并稀释对白占比误杀高光歌曲，又彻底根除 music_bridge_gap_ms 写回导致的二次运行不幂等。
    let last_raw_active = planned_scenes
        .iter()
        .rposition(|sc| sc.profile.id != "silence" && sc.music_end_ms > sc.music_start_ms);
    let mut protected_highlights: HashSet<usize> = HashSet::new();
    for (idx, sc) in planned_scenes.iter().enumerate() {
        let (wk, _, _, _) = classify_song_window(
            sc,
            &spoken.raw_spans,
            &spoken.system_spans,
            Some(idx) == last_raw_active,
        );
        if matches!(
            wk,
            SongWindowKind::CliffhangerHook | SongWindowKind::EmotionalMontage
        ) {
            protected_highlights.insert(idx);
        }
    }
    let jump_cuts: Vec<u64> = p.time_jump_shifts_ms().into_iter().map(|(c, _)| c).collect();
    let movement_scenes = merge_scenes_into_musical_movements_with_guards(
        &planned_scenes,
        &jump_cuts,
        &protected_highlights,
    );
    let first_active_scene_idx = movement_scenes
        .iter()
        .position(|sc| sc.profile.id != "silence" && sc.music_end_ms > sc.music_start_ms);
    let last_active_scene_idx = movement_scenes
        .iter()
        .rposition(|sc| sc.profile.id != "silence" && sc.music_end_ms > sc.music_start_ms);
    let original_music_spans = super::automix::original_music_spans_of(p);
    let mut rows = vec![];
    let mut clips: Vec<AudioClip> = Vec::new();
    let mut twin_vocal_seams: HashSet<u64> = HashSet::new();
    let mut prev: Option<(usize, u64, &'static str)> = None;
    let mut used_moods_by_track: HashMap<usize, HashSet<&'static str>> = HashMap::new();
    let mut track_scene_counts: HashMap<usize, usize> = HashMap::new();
    let mut matched_moods: Vec<Value> = Vec::new();
    let mut missing_moods: Vec<Value> = Vec::new();
    let mut missing_seen: HashSet<String> = HashSet::new();
    let rectified_count = planned_scenes.iter().filter(|sc| sc.rectified).count();

    for (sc_idx, sc) in movement_scenes.iter().enumerate() {
        if sc.profile.id == "silence" {
            prev = None;
        }
        let (song_window, speech_ratio, last_speech_end_ms, _tail_unspoken_ms) =
            classify_song_window(
                sc,
                &spoken.raw_spans,
                &spoken.system_spans,
                Some(sc_idx) == last_active_scene_idx,
            );
        let mut picks: Vec<Value> = vec![];
        if sc.profile.id != "silence" && sc.music_end_ms > sc.music_start_ms && !pool.is_empty() {
            let scene_span = sc.music_end_ms - sc.music_start_ms;
            let impact_off = detect_scene_impact_offset_ms(p, sc);
            let mut chosen = choose_diverse_routed(
                &pool,
                script,
                sc,
                scene_span,
                prev,
                &used_moods_by_track,
                &track_scene_counts,
                vocal_policy,
                song_window,
                speech_ratio,
                &cooldown_paths,
                impact_off,
                era_hint,
            );
            // 跨集尾音续接：匹配首个非静音段、验证集号递增且严守人声防火墙
            if continue_tail && Some(sc_idx) == first_active_scene_idx {
                if let Some(ref prev_tail) = ledger.as_ref().and_then(|l| l.tail.as_ref()) {
                    if episode_index > prev_tail.episode_index
                        && prev_tail.profile_id == sc.profile.id
                    {
                        if let Some(ti) = pool.iter().position(|t| t.path == prev_tail.path) {
                            let vocal_ok = !pool[ti].vocal_class.is_vocal()
                                || (vocal_policy != VocalPolicy::InstrumentalOnly
                                    && !matches!(
                                        song_window,
                                        SongWindowKind::DenseDialogue | SongWindowKind::StandardScene
                                    ));
                            if vocal_ok && prev_tail.end_source_offset_ms + 3_000 < pool[ti].duration {
                                chosen = Some((ti, prev_tail.end_source_offset_ms, "continuity"));
                            }
                        }
                    }
                }
            }
            let mut at = sc.music_start_ms;
            let mut seg_idx = 0usize;
            if let Some((idx, mut first_source_in, match_quality)) = chosen {
                let t = &pool[idx];
                // 集尾钩子配歌曲 + 伴奏双胞胎时：前段台词循环铺满伴奏，台词落音后再切入副歌人声版！
                if song_window == SongWindowKind::CliffhangerHook && t.vocal_class.is_vocal() {
                    if let Some(last_sp) = last_speech_end_ms {
                        let lead_ms = last_sp.saturating_sub(sc.music_start_ms);
                        if lead_ms >= 3_500 && last_sp + 2_500 <= sc.music_end_ms {
                            if let Some(twin_bank) = t.paired_bank_id {
                                if let Some(twin) = pool.iter().find(|c| c.bank_id == Some(twin_bank)) {
                                    let mut rem_lead = lead_ms;
                                    let mut twin_seg = 0usize;
                                    while rem_lead >= 1_200 && clips.len() < MAX_TRACK_CLIPS {
                                        let src_in = if twin_seg == 0 {
                                            twin.active_start_ms
                                        } else {
                                            twin.loop_start_ms.max(twin.active_start_ms)
                                        };
                                        let avail = twin.duration.saturating_sub(src_in);
                                        if avail < 500 {
                                            break;
                                        }
                                        let inst_dur = rem_lead.min(avail);
                                        let id = stable_uuid(
                                            &p.project_id,
                                            &format!("story:{}:{at}:twin{twin_seg}", p.revision),
                                        );
                                        clips.push(AudioClip {
                                            word_anchor: None,
                                            clip_id: id,
                                            track_id: "a3".into(),
                                            path: twin.path.clone(),
                                            label: twin.name.clone(),
                                            start_ms: at,
                                            duration_ms: inst_dur,
                                            source_in_ms: src_in,
                                            source_duration_ms: twin.duration,
                                            speed: 1.,
                                            volume: 0.68,
                                            muted: false,
                                            locked: false,
                                            fade_in_ms: if twin_seg == 0 { 260.min(inst_dur / 4) } else { 180.min(inst_dur / 4) },
                                            fade_out_ms: 280.min(inst_dur / 4),
                                            gain_points: Vec::new(),
                                            subtitle_cue_id: None,
                                            voice_name: None,
                                            provider: Some("local_story_match".into()),
                                            stem_origin: Some(format!("dramatic_bgm:{}", sc.profile.id)),
                                            waveform_peaks: twin.peaks.clone(),
                                        });
                                        at += inst_dur;
                                        rem_lead = rem_lead.saturating_sub(inst_dur);
                                        twin_seg += 1;
                                    }
                                    if twin_seg > 0 {
                                        twin_vocal_seams.insert(at);
                                        first_source_in = t.chorus_entry_ms.max(t.active_start_ms);
                                    }
                                }
                            } else if t.chorus_entry_ms > lead_ms {
                                first_source_in = t.chorus_entry_ms.saturating_sub(lead_ms).max(t.active_start_ms);
                            }
                        }
                    }
                }
                while at < sc.music_end_ms {
                    let remaining = sc.music_end_ms - at;
                    if seg_idx > 0 && remaining < 1_800 {
                        if let Some(last_clip) = clips.last_mut() {
                            if last_clip.source_in_ms + last_clip.duration_ms + remaining
                                <= last_clip.source_duration_ms
                            {
                                last_clip.duration_ms += remaining;
                                if sc.local_silence_tail_ms > 0 {
                                    last_clip.fade_out_ms = 180.min(last_clip.duration_ms / 4);
                                }
                                if let Some(last_pick) = picks.last_mut() {
                                    last_pick["duration_ms"] = json!(last_clip.duration_ms);
                                }
                                break;
                            }
                        }
                        if remaining < 600 {
                            break;
                        }
                    }
                    let source_in = if seg_idx == 0 {
                        first_source_in
                    } else if t.loop_end_ms > t.loop_start_ms + 1_000 {
                        t.loop_start_ms.max(t.active_start_ms)
                    } else {
                        t.active_start_ms
                    };
                    // 若该段后续仍需循环，则在 loop_end_ms 处切环（跳过曲尾自然淡出静音区）
                    let avail_to_end = t.duration.saturating_sub(source_in);
                    let avail_dur = if remaining > avail_to_end && t.loop_end_ms > source_in + 1_000 {
                        t.loop_end_ms - source_in
                    } else {
                        avail_to_end
                    };
                    let duration = remaining.min(avail_dur);
                    if duration < 40 {
                        break;
                    }
                    if clips.len() >= MAX_TRACK_CLIPS {
                        return Err(EditorError::track_clip_limit("a3", clips.len() + 1));
                    }
                    let id = stable_uuid(&p.project_id, &format!("story:{}:{at}:{idx}", p.revision));
                    let base_vol = if sc.sound_role == SoundRole::DiegeticMusic {
                        (0.76 + (f64::from(sc.intensity_ref) / 100.0) * 0.16).clamp(0.72, 0.94)
                    } else {
                        (0.58 + (f64::from(sc.intensity_ref) / 100.0) * 0.30).clamp(0.56, 0.88)
                    };
                    let sec_p75_db = t.section_active_p75_dbfs(source_in, duration);
                    let (target_raw_db, min_trim, max_trim) = if sc.sound_role == SoundRole::DiegeticMusic {
                        (-15.0, -5.5, 4.0)
                    } else {
                        (-17.5, -7.0, 4.0)
                    };
                    let trim_db = (target_raw_db - sec_p75_db).clamp(min_trim, max_trim);
                    let clip_volume = (base_vol * 10f64.powf(trim_db / 20.0)).clamp(0.26, 1.05);
                    let is_last_part = at + duration >= sc.music_end_ms.saturating_sub(600);
                    let fade_out = if is_last_part && sc.local_silence_tail_ms > 0 {
                        180.min(duration / 4)
                    } else {
                        420.min(duration / 4)
                    };
                    // 若原视频疑似自带音乐且与本段剧情 BGM 重叠，复用 automix 统一生成平滑避让包络
                    let conflict_gain_points =
                        if sc.sound_role == SoundRole::DramaticBgm && !original_music_spans.is_empty() {
                            super::automix::build_original_music_conflict_points(
                                at,
                                duration,
                                &original_music_spans,
                            )
                        } else {
                            Vec::new()
                        };
                    let stem_tag = if sc.sound_role == SoundRole::DiegeticMusic {
                        format!("diegetic_music:{}", sc.profile.id)
                    } else {
                        match t.vocal_class {
                            VocalClass::VocalChinese => format!("vocal_song_cn:{}", sc.profile.id),
                            VocalClass::VocalForeignOrHum => format!("vocal_song_foreign:{}", sc.profile.id),
                            VocalClass::Instrumental => format!("dramatic_bgm:{}", sc.profile.id),
                        }
                    };
                    let enters_from_silence =
                        at > 0 && clips.last().is_none_or(|c| c.end_ms() < at);
                    let default_fade_in = if seg_idx == 0 {
                        if enters_from_silence {
                            480.min(duration / 4)
                        } else {
                            360.min(duration / 4)
                        }
                    } else {
                        180.min(duration / 4)
                    };
                    let clip = AudioClip {
                        word_anchor: None,
                        clip_id: id,
                        track_id: "a3".into(),
                        path: t.path.clone(),
                        label: t.name.clone(),
                        start_ms: at,
                        duration_ms: duration,
                        source_in_ms: source_in,
                        source_duration_ms: t.duration,
                        speed: 1.,
                        volume: (clip_volume * 1000.0).round() / 1000.0,
                        muted: false,
                        locked: false,
                        fade_in_ms: default_fade_in,
                        fade_out_ms: fade_out,
                        gain_points: conflict_gain_points,
                        subtitle_cue_id: None,
                        voice_name: None,
                        provider: Some("local_story_match".into()),
                        stem_origin: Some(stem_tag),
                        waveform_peaks: t.peaks.clone(),
                    };
                    picks.push(json!({
                        "name": t.name,
                        "bank_id": t.bank_id,
                        "vocal_class": t.vocal_class.as_str(),
                        "song_window": song_window.as_str(),
                        "offset_ms": source_in,
                        "bpm": t.bpm.map(|v| v.round()),
                        "duration_ms": duration,
                        "match_quality": match_quality,
                        "loudness_trim_db": (trim_db * 10.0).round() / 10.0,
                        "climax_ms": t.climax_ms,
                        "chorus_entry_ms": t.chorus_entry_ms
                    }));
                    if seg_idx == 0 {
                        used_moods_by_track.entry(idx).or_default().insert(sc.profile.id);
                        *track_scene_counts.entry(idx).or_insert(0) += 1;
                        if match_quality == "fallback" {
                            let key = format!("{}:{}", sc.profile.id, sc.dramatic_function);
                            if missing_seen.insert(key) {
                                missing_moods.push(json!({
                                    "profile_id": sc.profile.id,
                                    "dramatic_function": sc.dramatic_function,
                                    "fallback_track_used": t.name,
                                    "licensed_library_suggestion": suggest_licensed_library_for_mood(sc.profile.id)
                                }));
                            }
                        } else {
                            matched_moods.push(json!({
                                "profile_id": sc.profile.id,
                                "dramatic_function": sc.dramatic_function,
                                "track": t.name,
                                "match_quality": match_quality
                            }));
                        }
                    }
                    clips.push(clip);
                    at += duration;
                    seg_idx += 1;
                    prev = Some((idx, source_in, sc.profile.id));
                }
            }
        } else if sc.profile.id != "silence" && pool.is_empty() {
            let key = format!("{}:{}", sc.profile.id, sc.dramatic_function);
            if missing_seen.insert(key) {
                missing_moods.push(json!({
                    "profile_id": sc.profile.id,
                    "dramatic_function": sc.dramatic_function,
                    "fallback_track_used": Value::Null,
                    "licensed_library_suggestion": suggest_licensed_library_for_mood(sc.profile.id)
                }));
            }
        }

        rows.push(json!({
            "title": sc.title,
            "start_ms": sc.start_ms,
            "end_ms": sc.end_ms,
            "music_start_ms": sc.music_start_ms,
            "music_end_ms": sc.music_end_ms,
            "profile": sc.profile.id,
            "name": sc.profile.name,
            "dramatic_function": sc.dramatic_function,
            "sound_role": sc.sound_role.as_str(),
            "silence_kind": sc.silence_kind,
            "silence_reason": sc.silence_reason,
            "local_silence_tail_ms": sc.local_silence_tail_ms,
            "local_silence_head_ms": sc.local_silence_head_ms,
            "rectified_from_silence": sc.rectified,
            "emotion": sc.feeling,
            "intensity": f64::from(sc.intensity_ref) / 100.0,
            "intensity_ref": sc.intensity_ref,
            "evidence": sc.evidence,
            "picks": picks
        }));
    }

    // 宏观乐章间与同曲循环接缝采用等功率交叉叠化过渡，严禁跨越 time_jumps / diegetic / twin->vocal 边界，
    // 且仅当实际有 >=160ms 重叠余量时才拉大 fade_out/fade_in（杜绝 2.2s V 形掉静坑）
    if p.audio_mix.bgm_seamless_non_overlap != Some(true) && clips.len() >= 2 {
        for k in 0..clips.len() - 1 {
            let a_end = clips[k].end_ms();
            let b_start = clips[k + 1].start_ms;
            if a_end != b_start
                || clips[k].duration_ms < 2_500
                || clips[k + 1].duration_ms < 2_500
                || twin_vocal_seams.contains(&b_start)
                || jump_cuts.iter().any(|&c| c >= b_start.saturating_sub(250) && c <= b_start.saturating_add(250))
            {
                continue;
            }
            let a_dieg = clips[k].stem_origin.as_deref().is_some_and(|s| s.starts_with("diegetic_music"));
            let b_dieg = clips[k + 1].stem_origin.as_deref().is_some_and(|s| s.starts_with("diegetic_music"));
            if a_dieg != b_dieg {
                continue;
            }
            let same_track = clips[k].path == clips[k + 1].path;
            let is_macro = clips[k].duration_ms >= 25_000 && clips[k + 1].duration_ms >= 25_000;
            let max_xfade = if same_track { 550 } else if is_macro { 1_100 } else { 380 };
            let (fo_min, fi_min) = if same_track {
                (550, 500)
            } else if is_macro {
                (1_200, 1_000)
            } else {
                (580, 480)
            };
            let headroom = clips[k]
                .source_duration_ms
                .saturating_sub(clips[k].source_in_ms.saturating_add(clips[k].duration_ms));
            let xfade = headroom.min(max_xfade);
            if xfade >= 160 {
                clips[k].duration_ms += xfade;
                clips[k].fade_out_ms = clips[k].fade_out_ms.max(fo_min).min(clips[k].duration_ms / 3);
                clips[k + 1].fade_in_ms = clips[k + 1]
                    .fade_in_ms
                    .max(fi_min)
                    .min(clips[k + 1].duration_ms / 3);
            }
        }
    }

    let library_coverage = json!({
        "available_tracks": pool.iter().map(|t| json!({
            "name": t.name,
            "duration_ms": t.duration,
            "bpm": t.bpm.map(|b| (b * 10.0).round() / 10.0),
            "energy_mean": (t.energy_mean * 1000.0).round() / 1000.0,
            "energy_peak": (t.energy_peak * 1000.0).round() / 1000.0,
            "climax_ms": t.climax_ms,
            "suitable_duration_ms": t.duration,
            "loop_start_ms": t.loop_start_ms,
            "loop_end_ms": t.loop_end_ms,
            "mood_tags": t.mood_tags,
            "is_diegetic_candidate": t.is_diegetic_candidate
        })).collect::<Vec<_>>(),
        "matched_moods": matched_moods,
        "missing_moods": missing_moods,
        "ai_generation_option": {
            "needed": !missing_moods.is_empty(),
            "requires_user_approval": true,
            "estimated_credits_per_cue": if missing_moods.is_empty() { 0.0 } else { 25.0 },
            "estimated_total_credits": (missing_moods.len() as f64) * 25.0,
            "note": "仅在用户明确允许并设定预算上限后，才使用 AI 原创配乐补齐缺失情绪素材"
        }
    });

    let arranged_clip_count = clips.len();
    let (audit, updated_ducking) = if apply {
        if clips.is_empty() {
            return Err(EditorError::invalid_input(
                if rows.iter().all(|row| row["profile"] == "silence") {
                    "当前配乐策略建议保留原声，未替换当前配乐"
                } else {
                    "请先选择或配置本地情绪配乐库"
                },
            ));
        }
        if p.audio_clips.iter().any(|a| a.track_id == "a3" && a.locked) {
            return Err(EditorError::locked_target("配乐片段已锁定，未更改 A3"));
        }
        let keep = p
            .audio_clips
            .iter()
            .filter(|a| a.track_id == "a3" && a.muted)
            .count();
        if keep + clips.len() > MAX_TRACK_CLIPS {
            return Err(EditorError::track_clip_limit("a3", keep + clips.len()));
        }
        push_project_snapshot(p, "按剧情与人物情绪匹配配乐");
        p.audio_clips.retain(|a| a.track_id != "a3" || a.muted);
        p.audio_clips.extend(clips);
        p.audio_clips
            .sort_by_key(|c| (c.track_id.clone(), c.start_ms));
        p.audio_mix.music_density = Some(density.as_str().to_string());
        p.audio_mix.vocal_policy = Some(vocal_policy.as_str().to_string());
        // 统一调用 automix 单一真源完成立体声 K-weighted 响度校准、包络平滑与混音预设同步
        super::automix::calibrate_a3_clips_in_place(tools, p, None);
        let active_a3: Vec<AudioClip> = p
            .audio_clips
            .iter()
            .filter(|c| c.track_id == "a3" && !c.muted)
            .cloned()
            .collect();
        let last_tail_clip = active_a3.last().cloned();
        let used_paths_ep: Vec<String> = {
            let mut s = HashSet::new();
            active_a3
                .iter()
                .filter(|c| s.insert(c.path.clone()))
                .map(|c| c.path.clone())
                .collect()
        };
        if let Some(sid) = series_id.filter(|_|p.workspace.sound_style.series.is_none()) {
            let root=super::model::editor_data_root()?;
            {
                let _guard=super::workspace::lock(&root.join("series-continuity").join(format!("{sid}.lock")))?;
                let mut next_ledger = load_series_continuity(&root, sid);
                next_ledger.series_id = sid.to_string();
                next_ledger.history.retain(|h| h.episode_index != episode_index);
                next_ledger.history.push(SeriesEpisodeUsage {
                    episode_index,
                    used_paths: used_paths_ep,
                });
                next_ledger.history.sort_by_key(|e|e.episode_index);
                next_ledger.tails.remove(&episode_index);
                next_ledger.tail=None;
                if let Some(tc) = last_tail_clip {
                    if tc.end_ms() >= total.saturating_sub(6_000) {
                        let origin = tc.stem_origin.as_deref().unwrap_or("");
                        let prof_id = origin.split(':').nth(1).unwrap_or("suspense").to_string();
                        let bank_id = library_meta_by_path.get(&tc.path).map(|m| m.bank_id);
                        next_ledger.tail = Some(SeriesTailRecord {
                            episode_index,
                            path: tc.path,
                            bank_id,
                            profile_id: prof_id,
                            end_source_offset_ms: tc.source_in_ms.saturating_add((tc.duration_ms as f64*tc.speed).round()as u64),
                            vocal_class: if origin.starts_with("vocal_song_") { "vocal".into() } else { "instrumental".into() },
                        });
                    }
                }
                if let Some(tail)=next_ledger.tail.take(){next_ledger.tails.insert(episode_index,tail);}
                next_ledger.tail=next_ledger.tails.values().next_back().cloned();
                save_series_continuity(&root,&next_ledger)?;
            }
        }
        if let Some(mut sp) = build_score_plan_from_movements(p, &movement_scenes, &active_a3) {
            sp.materialized = Some(true);
            sp.created_track_ids = Some(vec!["a3".into()]);
            p.score_plan = Some(sp);
        }
        p.revision += 1;
        p.touch();
        let fresh_duck = Ducking::analyze(p, tools).unwrap_or_else(|_| spoken.clone());
        let aud = super::music_audit::audit_project_with_options(
            p,
            Some(tools),
            None,
            Some(density.as_str()),
            super::music_audit::AuditOptions {
                is_preview: false,
                ignore_last_render: true,
                require_audition_receipt: false,
            },
        );
        (aud, fresh_duck)
    } else {
        // 预览与落轨严格执行完全相同的混音校准与乐章 score_plan 构建，彻底消除预览/落轨审计反转
        let mut preview = p.clone();
        preview.last_render = None;
        preview.audio_clips.retain(|a| a.track_id != "a3" || a.muted);
        preview.audio_clips.extend(clips);
        preview.audio_clips.sort_by_key(|c| (c.track_id.clone(), c.start_ms));
        preview.audio_mix.music_density = Some(density.as_str().to_string());
        preview.audio_mix.vocal_policy = Some(vocal_policy.as_str().to_string());
        super::automix::calibrate_a3_clips_in_place(tools, &mut preview, None);
        let preview_a3: Vec<AudioClip> = preview
            .audio_clips
            .iter()
            .filter(|c| c.track_id == "a3" && !c.muted)
            .cloned()
            .collect();
        if let Some(sp) = build_score_plan_from_movements(&preview, &movement_scenes, &preview_a3) {
            preview.score_plan = Some(sp);
        }
        let fresh_duck = Ducking::analyze(&preview, tools).unwrap_or_else(|_| spoken.clone());
        let aud = super::music_audit::audit_project_with_options(
            &preview,
            Some(tools),
            None,
            Some(density.as_str()),
            super::music_audit::AuditOptions {
                is_preview: true,
                ignore_last_render: true,
                require_audition_receipt: false,
            },
        );
        (aud, fresh_duck)
    };

    Ok(json!({
        "project_id": p.project_id,
        "revision": p.revision,
        "music_density": density.as_str(),
        "music_density_label": density.label_cn(),
        "vocal_policy": vocal_policy.as_str(),
        "era_hint": era_hint,
        "rectified_silence_count": rectified_count,
        "arranged_clip_count": arranged_clip_count,
        "ducking": updated_ducking,
        "scenes": rows,
        "tracks": pool.len(),
        "library_coverage": library_coverage,
        "music_audit": audit
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor_core::model::{
        init_project_from_media, AnalysisSummary, MediaAsset, ShotSegment, SubtitleCue,
        TimelineMarker,
    };
    fn project() -> ProjectFile {
        init_project_from_media(
            None,
            MediaAsset {
                media_id: "v".into(),
                path: "scene.mp4".into(),
                duration_ms: 25000,
                width: 1280,
                height: 720,
                fps: 25.,
                has_audio: true,
                size_bytes: 0,
                sha256_prefix: "test".into(),
                source_clock: None,
                preview: None,
            },
        )
    }

    fn mk_track(name: &str, bpm: f64, energy: f64) -> Track {
        Track {
            path: format!("/lib/{name}.mp3"),
            name: name.to_owned(),
            duration: 24_000,
            analyzed_duration: 24_000,
            bpm: Some(bpm),
            peaks: vec![],
            energy: vec![energy; 96],
            energy_mean: energy,
            energy_peak: energy,
            sustained_continuity: 1.0,
            climax_ms: 12_000,
            active_start_ms: 0,
            chorus_entry_ms: 0,
            pre_chorus_ms: 0,
            entries_ms: vec![0],
            loop_start_ms: 2_000,
            loop_end_ms: 22_000,
            mood_tags: infer_track_mood_tags(name, Some(bpm), energy),
            is_diegetic_candidate: looks_like_diegetic_track_name(name),
            vocal_class: VocalClass::Instrumental,
            root_policy: sound_library::LibraryRootPolicy::AutoAndManual,
            bank_id: None,
            paired_bank_id: None,
            is_motif: false,
            era: None,
            instruments: vec![],
            is_official_fallback: false,
        }
    }

    #[test]
    fn script_drives_scene_music_and_survives_reload_without_touching_tracks() {
        use crate::editor_core::{draft::undo_last, rpc::execute_on_loaded_project};
        let mut p = project();
        p.subtitles.push(SubtitleCue {
            words: Vec::new(), avoid_margin_bp: None,
            cue_id: "line".into(),
            text: "到了。".into(),
            role: "dialogue".into(),
            start_ms: 11000,
            end_ms: 12000,
            speaker: None,
            typo_hint: None,
        });
        let tracks = serde_json::to_value(&p.tracks).unwrap();
        let mut ctx = super::super::script_analysis::tests::example(&p);
        ctx.scenes[1].cue_id = Some("line".into());
        let params = json!({
            "project_id":p.project_id, "expected_revision":p.revision,
            "pack_code":"suspense_noir", "context":ctx
        });
        let path = Path::new("story.hmproj.json");
        execute_on_loaded_project("script.apply", &params, &mut p, path).unwrap();
        assert!(execute_on_loaded_project("script.apply", &params, &mut p, path).is_err());
        p = serde_json::from_slice(&serde_json::to_vec(&p).unwrap()).unwrap();
        assert_eq!(p.packaging.pack_code, "suspense_noir");
        assert_eq!(cuts(&p), vec![0, 11000, 25000]);
        assert_eq!(infer(&p, 0, 11000).profile.id, "lament");
        assert_eq!(infer(&p, 11000, 25000).profile.id, "chase");
        assert_eq!(serde_json::to_value(&p.tracks).unwrap(), tracks);
        assert!(p.audio_clips.is_empty());
        undo_last(&mut p).unwrap();
        assert!(p.script_context.is_none());
        assert_eq!(p.packaging.pack_code, "modern_urban");
    }

    #[test]
    fn local_match_uses_story_turns_and_actor_emotion_without_reading_lines_aloud() {
        let mut project = project();
        project.subtitles.push(SubtitleCue {
            words: Vec::new(), avoid_margin_bp: None,
            cue_id: "s".into(),
            text: "我舍不得你……".into(),
            role: "monologue".into(),
            start_ms: 2000,
            end_ms: 4100,
            speaker: None,
            typo_hint: None,
        });
        project.markers.push(TimelineMarker {
            marker_id: "m".into(),
            label: "追逐".into(),
            at_ms: 12500,
            color: "#ffffff".into(),
        });
        let cues = cuts(&project);
        assert_eq!(cues, vec![0, 12500, 25000]);
        let loss = infer(&project, 0, 12500);
        let chase = infer(&project, 12500, 25000);
        assert_eq!(loss.profile.id, "lament");
        assert_eq!(chase.profile.id, "chase");
        assert!(loss.intensity < chase.intensity);
        let setting = ScriptContext {
            genre: "仙侠".into(),
            palette: "古筝".into(),
            ..Default::default()
        };
        let same_energy = [mk_track("都市", 88., 0.3), mk_track("古筝", 88., 0.3)];
        assert_eq!(
            choose(&same_energy, Some(&setting), &loss, 12500, None)
                .unwrap()
                .0,
            1
        );
        let pool = [mk_track("剧情·追逐", 137., 0.84), mk_track("伤感", 88., 0.35)];
        assert_eq!(choose(&pool, None, &loss, 12500, None).unwrap().0, 1);
        assert_eq!(choose(&pool, None, &chase, 12500, None).unwrap().0, 0);
    }

    #[test]
    fn codex_subtext_drives_energy_selection_and_silence_even_with_misleading_words() {
        let mut p = project();
        let mut ctx = super::super::script_analysis::tests::example(&p);
        ctx.scenes[0].mood = "兴奋、开心、热血、快跑！".to_owned();
        ctx.scenes[1].position = 1000;
        p.script_context = Some(ctx.clone());
        assert_eq!(cuts(&p), vec![0, 2500, 25000]);
        let low = infer(&p, 0, 2500);
        let high = infer(&p, 2500, 25000);
        assert_eq!(low.profile.id, "lament");
        assert_eq!(low.intensity, 0.19);
        assert_eq!(high.intensity, 0.92);
        let track = Track {
            path: String::new(),
            name: "无标签曲目".to_owned(),
            duration: 10000,
            analyzed_duration: 10000,
            bpm: None,
            peaks: vec![],
            energy: [vec![0.19; 20], vec![0.92; 20]].concat(),
            energy_mean: 0.55,
            energy_peak: 0.92,
            sustained_continuity: 1.0,
            climax_ms: 5000,
            active_start_ms: 0,
            chorus_entry_ms: 0,
            pre_chorus_ms: 0,
            entries_ms: vec![0],
            loop_start_ms: 0,
            loop_end_ms: 10000,
            mood_tags: vec![],
            is_diegetic_candidate: false,
            vocal_class: VocalClass::Instrumental,
            root_policy: sound_library::LibraryRootPolicy::AutoAndManual,
            bank_id: None,
            paired_bank_id: None,
            is_motif: false,
            era: None,
            instruments: vec![],
            is_official_fallback: false,
        };
        let pool = [track];
        assert_eq!(choose(&pool, Some(&ctx), &low, 5000, None), Some((0, 1500)));
        assert_eq!(
            choose(&pool, Some(&ctx), &high, 5000, None),
            Some((0, 4500))
        );
        let d = ctx.scenes[1].direction.as_mut().unwrap();
        d.music_profile = "silence".to_owned();
        d.intensity = 0;
        p.script_context = Some(ctx.clone());
        let silent = infer(&p, 2500, 25000);
        assert_eq!(silent.profile.id, "silence");
        assert!(choose(&pool, Some(&ctx), &silent, 5000, None).is_none());
    }

    #[test]
    fn a_single_piece_matches_existing_energy_sections_without_overrun() {
        let track = Track {
            path: String::new(),
            name: "测试".into(),
            duration: 10000,
            analyzed_duration: 10000,
            bpm: None,
            peaks: vec![],
            energy: [vec![0.35; 20], vec![0.87; 20]].concat(),
            energy_mean: 0.61,
            energy_peak: 0.87,
            sustained_continuity: 1.0,
            climax_ms: 5000,
            active_start_ms: 0,
            chorus_entry_ms: 0,
            pre_chorus_ms: 0,
            entries_ms: vec![0],
            loop_start_ms: 0,
            loop_end_ms: 10000,
            mood_tags: vec![],
            is_diegetic_candidate: false,
            vocal_class: VocalClass::Instrumental,
            root_policy: sound_library::LibraryRootPolicy::AutoAndManual,
            bank_id: None,
            paired_bank_id: None,
            is_motif: false,
            era: None,
            instruments: vec![],
            is_official_fallback: false,
        };
        assert_eq!(track.best_section(0.1, 5000, None).0, 0);
        assert_eq!(track.best_section(1., 5000, None).0, 5000);
    }

    #[test]
    fn discovers_sorted_audio_files_from_shared_music_library() {
        let dir = tempfile::tempdir().unwrap();
        let lib = dir.path().join("music-library");
        std::fs::create_dir_all(&lib).unwrap();
        std::fs::write(lib.join("b.mp3"), b"mp3").unwrap();
        std::fs::write(lib.join("a.wav"), b"wav").unwrap();
        std::fs::write(lib.join("notes.txt"), b"ignore").unwrap();
        let got = discover_local_music_paths(&[lib]);
        assert_eq!(got.len(), 2);
        assert!(got[0].ends_with("a.wav"));
        assert!(got[1].ends_with("b.mp3"));
    }

    #[test]
    fn raw_timeline_fallback_varies_profile_across_narrative_arc() {
        let mut p = project();
        p.tracks[0].clips[0].duration_ms = 120_000;
        let opening = infer(&p, 0, 15_000);
        let middle = infer(&p, 55_000, 70_000);
        let climax = infer(&p, 85_000, 100_000);
        let ending = infer(&p, 105_000, 120_000);
        assert_eq!(opening.profile.id, "vigilance");
        assert_eq!(middle.profile.id, "standoff");
        assert_eq!(climax.profile.id, "reversal");
        assert_eq!(ending.profile.id, "resolve");
    }

    #[test]
    fn anti_over_silence_rectifies_thriller_and_respects_all_density_modes() {
        let mut p = init_project_from_media(
            Some("悬疑测试".into()),
            MediaAsset {
                media_id: "v".into(),
                path: "ep1.mp4".into(),
                duration_ms: 190_000,
                width: 1280,
                height: 720,
                fps: 24.0,
                has_audio: true,
                size_bytes: 0,
                sha256_prefix: "test".into(),
                source_clock: None,
                preview: None,
            },
        );
        let mk = |pos, title: &str, mood: &str, beat: &str, hint: &str, pace: &str, prof: &str, intensity: u8| ScriptScene {
            title: title.into(),
            mood: mood.into(),
            position: pos,
            cue_id: None,
            scene_position: None,
            location: None,
            time_of_day: None,
            direction: Some(SceneDirection {
                beat: beat.into(),
                intent: title.into(),
                pace: pace.into(),
                edit_hint: hint.into(),
                preserve_pause: pace == "calm",
                music_profile: prof.into(),
                intensity,
                music_reason: hint.into(),
                ..Default::default()
            }),
        };
        p.script_context = Some(ScriptContext {
            source_name: "ep1".into(),
            analysis_source: "codex".into(),
            episode_arc: "悬疑惊悚与反差喜剧".into(),
            edit_genre: "suspense".into(),
            recommended_pack: "suspense_noir".into(),
            genre: "公路规则惊悚与黑色喜剧".into(),
            era: "当代中国".into(),
            style: "写实悬疑".into(),
            tone: "冷峻紧张".into(),
            palette: "低频脉冲".into(),
            synopsis: "测试".into(),
            pace: "fast".into(),
            characters: vec!["主角".into()],
            cast: vec![],
            scenes: vec![
                mk(0, "开场冲阵", "张扬", "重卡冲入，车顶响起舞曲", "欢快重拍衬托危局", "fast", "lively", 88),
                mk(1121, "雨夜回忆", "转冷", "暴雨中误入公路", "保留雨声和内心旁白，避免音乐遮住说话声", "natural", "silence", 0),
                mk(1877, "规则光幕", "不安", "系统光幕说明离舱时限", "三页光幕上不出现多余字幕，计时表读数清楚", "calm", "silence", 0),
                mk(3513, "怪影袭车", "紧张", "提速摆脱纠缠，听见求救", "用雨声、金属摩擦与尖叫推动切点", "fast", "silence", 0),
                mk(5042, "亮刀抢车", "反转", "陌生人亮刀，拔钥匙关门", "突出钥匙、刀掉落和门锁响声", "fast", "silence", 0),
                mk(6384, "禁止鸣笛", "压迫", "系统警告禁止鸣笛", "单独保留系统播报，听完再反问", "natural", "silence", 0),
                mk(6802, "随拍起舞", "诙谐", "车载音响开启，怪影起舞", "首拍与开关对齐", "fast", "lively", 94),
                mk(7474, "路肩来客", "悬疑", "老人招手，系统宣布搭载规则", "音乐退下，保持系统声线统一，保留停顿", "calm", "silence", 0),
                mk(7989, "机智破局", "警惕", "收刀打开货厢笑请坐后面", "嘴硬台词连续，不提前揭示身份", "natural", "silence", 0),
                mk(9575, "后视镜结尾", "不安", "老人缓缓走向车尾", "只留脚步声、雨声与呼吸", "calm", "silence", 0),
            ],
        });

        let cov_of = |scenes: &[PlannedEpisodeScene]| -> f64 {
            let ms: u64 = scenes
                .iter()
                .filter(|s| s.profile.id != "silence")
                .map(|s| s.music_end_ms.saturating_sub(s.music_start_ms))
                .sum();
            ms as f64 / 190_000.0
        };

        // 1. Standard mode: 60%-80% coverage, separates diegetic vs dramatic BGM, rectifies false silences!
        let std_plan = plan_episode_scenes(&p, MusicDensity::Standard);
        let std_cov = cov_of(&std_plan);
        assert!(
            (0.60..=0.82).contains(&std_cov),
            "standard coverage should be ~60%-80%, got {:.1}%",
            std_cov * 100.0
        );
        let diegetic_cnt = std_plan.iter().filter(|s| s.sound_role == SoundRole::DiegeticMusic).count();
        let dramatic_cnt = std_plan.iter().filter(|s| s.sound_role == SoundRole::DramaticBgm).count();
        assert_eq!(diegetic_cnt, 2, "expected 2 diegetic dance scenes");
        assert!(dramatic_cnt >= 4, "expected >=4 rectified dramatic BGM scenes, got {dramatic_cnt}");
        // 结尾悬念保留局部尾段留白，不是整段死静音
        let ending = std_plan.last().unwrap();
        assert_ne!(ending.profile.id, "silence");
        assert!(ending.local_silence_tail_ms >= 1_500);

        // 2. DiegeticOnly mode: strictly only the 2 diegetic scenes
        let dieg_plan = plan_episode_scenes(&p, MusicDensity::DiegeticOnly);
        assert_eq!(
            dieg_plan.iter().filter(|s| s.profile.id != "silence").count(),
            2
        );

        // 3. Restrained mode: 30%-50%
        let rest_plan = plan_episode_scenes(&p, MusicDensity::Restrained);
        let rest_cov = cov_of(&rest_plan);
        assert!(
            (0.28..=0.55).contains(&rest_cov),
            "restrained coverage should be ~30%-50%, got {:.1}%",
            rest_cov * 100.0
        );

        // 4. Dense mode: >= 80%
        let dense_plan = plan_episode_scenes(&p, MusicDensity::Dense);
        let dense_cov = cov_of(&dense_plan);
        assert!(
            dense_cov >= 0.80,
            "dense coverage should be >=80%, got {:.1}%",
            dense_cov * 100.0
        );

        // 5. Diverse track selection never slaps diegetic dance track onto suspense/action/reversal!
        let pool = vec![
            mk_track("野狼号·片头冲阵", 128.0, 0.85),
            mk_track("暗黑悬疑低鸣 · Mystery Drone", 90.0, 0.35),
            mk_track("悬疑紧迫脉冲 · Suspense Pulse", 98.0, 0.55),
            mk_track("高燃动作追击 · Action Chase", 124.0, 0.85),
            mk_track("反转蓄力张力 · Reversal Tension", 112.0, 0.78),
        ];
        let mut used = HashMap::new();
        let mut scene_counts = HashMap::new();
        let mut last = None;
        let mut chosen_tracks = HashSet::new();
        for sc in &std_plan {
            if sc.profile.id == "silence" {
                continue;
            }
            let (idx, off, _) = choose_diverse(
                &pool,
                p.script_context.as_ref(),
                sc,
                sc.music_end_ms - sc.music_start_ms,
                last,
                &used,
                &scene_counts,
            )
            .unwrap();
            if sc.sound_role == SoundRole::DiegeticMusic {
                assert_eq!(idx, 0, "diegetic scene {} should pick dance track", sc.title);
            } else {
                assert_ne!(idx, 0, "dramatic scene {} must NOT pick diegetic dance track", sc.title);
            }
            used.entry(idx).or_default().insert(sc.profile.id);
            *scene_counts.entry(idx).or_insert(0) += 1;
            chosen_tracks.insert(idx);
            last = Some((idx, off, sc.profile.id));
        }
        assert!(chosen_tracks.len() >= 4, "expected >=4 diverse tracks, got {}", chosen_tracks.len());
    }

    #[test]
    fn multi_genre_regression_avoids_hardcoding_across_romance_wuxia_and_comedy() {
        let mk_proj = |name: &str, dur_ms: u64, ctx: ScriptContext| {
            let mut p = init_project_from_media(
                Some(name.into()),
                MediaAsset {
                    media_id: "v".into(),
                    path: "ep.mp4".into(),
                    duration_ms: dur_ms,
                    width: 1280,
                    height: 720,
                    fps: 24.0,
                    has_audio: true,
                    size_bytes: 0,
                    sha256_prefix: "multi".into(),
                    source_clock: None,
                    preview: None,
                },
            );
            p.script_context = Some(ctx);
            p
        };
        let mk_sc = |pos, title: &str, mood: &str, beat: &str, hint: &str, pace: &str, prof: &str, intensity: u8| ScriptScene {
            title: title.into(),
            mood: mood.into(),
            position: pos,
            cue_id: None,
            scene_position: None,
            location: None,
            time_of_day: None,
            direction: Some(SceneDirection {
                beat: beat.into(),
                intent: title.into(),
                pace: pace.into(),
                edit_hint: hint.into(),
                preserve_pause: pace == "calm",
                music_profile: prof.into(),
                intensity,
                music_reason: hint.into(),
                ..Default::default()
            }),
        };

        // 题材 1：现代都市言情（咖啡馆音响画内音乐 + 误会争吵 + 虐心告别 + 温暖重逢）
        let romance = mk_proj(
            "都市言情测试",
            150_000,
            ScriptContext {
                source_name: "romance_ep1".into(),
                analysis_source: "cloud".into(),
                episode_arc: "从甜蜜相遇经误会分离到雨后重逢".into(),
                edit_genre: "romance".into(),
                recommended_pack: "modern_urban".into(),
                genre: "现代都市温暖言情".into(),
                era: "当代".into(),
                style: "温暖治愈".into(),
                tone: "细腻抒情".into(),
                palette: "柔和钢琴".into(),
                synopsis: "两人在咖啡馆重逢后解开多年心结。".into(),
                pace: "natural".into(),
                characters: vec!["沈清".into(), "顾言".into()],
                cast: vec![],
                scenes: vec![
                    mk_sc(0, "咖啡馆初遇", "温暖", "咖啡馆音响放着轻快老歌，两人擦肩", "保留店内音乐氛围", "natural", "lively", 55),
                    mk_sc(2000, "旧信曝光", "心酸", "发现当年未寄出的信件，眼眶发红", "保留翻纸声和呼吸声", "calm", "silence", 0),
                    mk_sc(4000, "雨夜争执", "崩溃", "情绪爆发质问当年真相", "突出对话情绪，避免遮挡台词", "fast", "silence", 0),
                    mk_sc(6000, "街角泪别", "悲伤", "转身离开，雨滴打湿肩膀", "保留雨声和抽泣", "calm", "silence", 0),
                    mk_sc(8000, "天台和解", "温情", "递上热茶微笑拥抱，解开心结", "温柔收束", "calm", "silence", 0),
                ],
            },
        );
        let rom_plan = plan_episode_scenes(&romance, MusicDensity::Standard);
        let rom_cov: f64 = rom_plan
            .iter()
            .filter(|s| s.profile.id != "silence")
            .map(|s| s.music_end_ms.saturating_sub(s.music_start_ms))
            .sum::<u64>() as f64
            / 150_000.0;
        assert!(
            (0.60..=0.88).contains(&rom_cov),
            "romance standard coverage should be 60%-88%, got {:.1}%",
            rom_cov * 100.0
        );
        assert!(
            rom_plan.iter().any(|s| s.profile.id == "lament" || s.profile.id == "quiet" || s.profile.id == "resolve"),
            "romance should pick emotional/warm profiles, got {:?}",
            rom_plan.iter().map(|s| s.profile.id).collect::<Vec<_>>()
        );
        assert!(
            rom_plan.iter().any(|s| s.sound_role == SoundRole::DramaticBgm),
            "romance must generate dramatic_bgm beyond coffee-shop diegetic song"
        );

        // 题材 2：古风武侠动作（酒楼琵琶画内音乐 + 竹林突袭 + 拔剑对峙 + 反转破局 + 悲壮收尾）
        let wuxia = mk_proj(
            "古风武侠测试",
            160_000,
            ScriptContext {
                source_name: "wuxia_ep1".into(),
                analysis_source: "cloud".into(),
                episode_arc: "酒楼暗潮涌动，竹林伏击生死对决，绝境反转".into(),
                edit_genre: "action".into(),
                recommended_pack: "gufeng_ink".into(),
                genre: "古风武侠动作".into(),
                era: "古代".into(),
                style: "硬派凌厉".into(),
                tone: "肃杀燃情".into(),
                palette: "急促打击与低沉弦乐".into(),
                synopsis: "侠客护送密信突围。".into(),
                pace: "fast".into(),
                characters: vec!["谢尘".into()],
                cast: vec![],
                scenes: vec![
                    mk_sc(0, "醉仙楼听曲", "闲适", "台上乐师拨动琵琶弹奏小调", "保留酒楼乐曲", "natural", "lively", 60),
                    mk_sc(2000, "暗箭来袭", "紧张", "刺客破窗突袭，刀光骤起", "只留刀剑碰撞声和破风声", "fast", "silence", 0),
                    mk_sc(4000, "竹林死斗", "激烈", "连环追击与招式对拼", "突出打斗音效", "fast", "silence", 0),
                    mk_sc(6000, "密信反转", "震撼", "当众揭穿幕后主谋真身", "保留台词爆发力", "fast", "silence", 0),
                    mk_sc(8000, "残阳立誓", "悲壮", "拭剑望向京城，大战将启", "留风声与脚步声", "calm", "silence", 0),
                ],
            },
        );
        let wx_plan = plan_episode_scenes(&wuxia, MusicDensity::Standard);
        let wx_dramatic = wx_plan.iter().filter(|s| s.sound_role == SoundRole::DramaticBgm).count();
        assert!(wx_dramatic >= 3, "wuxia should rectify combat/reversal scenes into dramatic_bgm, got {wx_dramatic}");
        assert!(
            wx_plan.iter().any(|s| matches!(s.profile.id, "chase" | "ambush" | "reversal" | "standoff")),
            "wuxia should infer action/reversal/standoff moods, got {:?}",
            wx_plan.iter().map(|s| s.profile.id).collect::<Vec<_>>()
        );

        // 题材 3：职场轻喜剧（剧本明确要求冷场静音保留，其余情绪场次正常配乐）
        let comedy = mk_proj(
            "职场喜剧测试",
            120_000,
            ScriptContext {
                source_name: "comedy_ep1".into(),
                analysis_source: "cloud".into(),
                episode_arc: "乌龙提案引发冷场，随即脑洞反转赢得满堂彩".into(),
                edit_genre: "comedy".into(),
                recommended_pack: "modern_urban".into(),
                genre: "现代职场轻喜剧".into(),
                era: "当代".into(),
                style: "明快俏皮".into(),
                tone: "轻松反差".into(),
                palette: "轻快弹拨".into(),
                synopsis: "实习生把方案放错却歪打正着。".into(),
                pace: "fast".into(),
                characters: vec!["小周".into()],
                cast: vec![],
                scenes: vec![
                    mk_sc(0, "早高峰狂奔", "搞笑", "抱电脑冲进电梯差点掉鞋", "轻快节奏", "fast", "lively", 72),
                    mk_sc(2500, "错放表情包", "冷场", "会议室鸦雀无声", "剧本明确要求无配乐，制造三秒冷场笑点", "calm", "silence", 0),
                    mk_sc(5000, "急中生智", "反转", "顺势把表情包讲成年轻化营销方案", "保留快速口播", "fast", "silence", 0),
                    mk_sc(7500, "老板拍板", "欢快", "全员鼓掌，直接晋升项目组长", "保留掌声与欢呼", "fast", "silence", 0),
                ],
            },
        );
        let com_plan = plan_episode_scenes(&comedy, MusicDensity::Standard);
        // 明确要求无配乐的冷场节点必须保持 silence
        assert_eq!(com_plan[1].profile.id, "silence", "explicit script-forbids-music punchline must remain silence");
        assert!(
            com_plan[2].profile.id != "silence" || com_plan[3].profile.id != "silence",
            "comedy reversal/climax scenes should be rectified into upbeat/reversal BGM"
        );
    }

    #[test]
    fn smart_vocal_routing_blocks_cn_vocals_on_dense_dialogue_and_unlocks_chorus_on_cliffhanger() {
        let profiles = scoring_profiles();
        let lament = profiles.iter().find(|p| p.id == "lament").unwrap();
        let mk_scene = |s: u64, e: u64| PlannedEpisodeScene {
            start_ms: s,
            end_ms: e,
            music_start_ms: s,
            music_end_ms: e,
            title: "情感戏".into(),
            feeling: "虐恋".into(),
            profile: lament,
            dramatic_function: "情感催泪",
            intensity_ref: 75,
            sound_role: SoundRole::DramaticBgm,
            silence_kind: "none",
            silence_reason: String::new(),
            evidence: String::new(),
            original_was_silence: false,
            rectified: false,
            local_silence_tail_ms: 0,
            local_silence_head_ms: 0,
        };
        let dense = mk_scene(0, 10_000);
        let (wk_dense, ratio_dense, _, _) = classify_song_window(&dense, &[(0, 6_000)], &[], false);
        assert_eq!(wk_dense, SongWindowKind::DenseDialogue);
        assert!(ratio_dense > 0.35);

        let cliff = mk_scene(10_000, 22_000);
        let (wk_cliff, _, last_sp, tail_gap) = classify_song_window(&cliff, &[(10_000, 14_000)], &[], true);
        assert_eq!(wk_cliff, SongWindowKind::CliffhangerHook);
        assert_eq!(last_sp, Some(14_000));
        assert_eq!(tail_gap, 8_000);

        let inst_track = Track {
            path: "/lib/lament_inst.mp3".into(),
            name: "虐恋纯音乐".into(),
            duration: 60_000,
            analyzed_duration: 60_000,
            bpm: Some(72.0),
            peaks: vec![],
            energy: vec![0.5; 240],
            energy_mean: 0.5,
            energy_peak: 0.7,
            sustained_continuity: 1.0,
            climax_ms: 30_000,
            active_start_ms: 500,
            chorus_entry_ms: 30_000,
            pre_chorus_ms: 26_000,
            entries_ms: vec![500],
            loop_start_ms: 4_000,
            loop_end_ms: 52_000,
            mood_tags: vec!["lament".into()],
            is_diegetic_candidate: false,
            vocal_class: VocalClass::Instrumental,
            root_policy: sound_library::LibraryRootPolicy::AutoAndManual,
            bank_id: Some(1),
            paired_bank_id: Some(2),
            is_motif: false,
            era: None,
            instruments: vec![],
            is_official_fallback: false,
        };
        let vocal_track = Track {
            path: "/lib/lament_song.mp3".into(),
            name: "虐恋插曲".into(),
            vocal_class: VocalClass::VocalChinese,
            bank_id: Some(2),
            paired_bank_id: Some(1),
            chorus_entry_ms: 28_000,
            ..inst_track.clone()
        };
        let pool = vec![inst_track, vocal_track];
        let empty_used = HashMap::new();
        let empty_counts = HashMap::new();
        let empty_cool = HashSet::new();

        // 密集对白强制选纯器乐伴奏
        let (pick_dense, _, _) = choose_diverse_routed(
            &pool,
            None,
            &dense,
            10_000,
            None,
            &empty_used,
            &empty_counts,
            VocalPolicy::Auto,
            wk_dense,
            ratio_dense,
            &empty_cool,
            None,
            None,
        )
        .unwrap();
        assert_eq!(pick_dense, 0);

        // 集尾钩子解锁中文歌曲并直接切入副歌锚点 28_000ms
        let (pick_cliff, off_cliff, _) = choose_diverse_routed(
            &pool,
            None,
            &cliff,
            12_000,
            None,
            &empty_used,
            &empty_counts,
            VocalPolicy::Auto,
            wk_cliff,
            0.33,
            &empty_cool,
            None,
            None,
        )
        .unwrap();
        assert_eq!(pick_cliff, 1);
        assert_eq!(off_cliff, 28_000);
    }

    #[test]
    fn phrase_valley_snap_and_climax_back_alignment_avoid_mid_phrase_cuts() {
        let mut energy = vec![0.45_f64; 160]; // 40s
        energy[40] = 0.08; // 10.0s 乐句换气低谷
        energy[72] = 0.12; // 18.0s 乐句换气低谷
        let track = Track {
            path: "/lib/action.mp3".into(),
            name: "追击动作".into(),
            duration: 40_000,
            analyzed_duration: 40_000,
            bpm: Some(128.0),
            peaks: vec![],
            energy,
            energy_mean: 0.45,
            energy_peak: 0.92,
            sustained_continuity: 1.0,
            climax_ms: 21_000, // 21.0s 高潮
            active_start_ms: 1_000,
            chorus_entry_ms: 21_000,
            pre_chorus_ms: 18_000,
            entries_ms: vec![1_000, 10_000, 18_000],
            loop_start_ms: 2_000,
            loop_end_ms: 38_000,
            mood_tags: vec!["chase".into(), "reversal".into()],
            is_diegetic_candidate: false,
            vocal_class: VocalClass::Instrumental,
            root_policy: sound_library::LibraryRootPolicy::AutoAndManual,
            bank_id: Some(1),
            paired_bank_id: None,
            is_motif: false,
            era: None,
            instruments: vec![],
            is_official_fallback: false,
        };
        // chase 15s -> lead ~= 3.3s -> 21_000 - 3_300 = 17_700ms -> 应吸附至换气低谷 18_000ms
        let (chase_off, _) = track.choose_musical_entry("chase", 0.85, 15_000, None, None);
        assert_eq!(chase_off, 18_000);
        // reversal 16s -> lead ~= 10.88s -> 21_000 - 10_880 = 10_120ms -> 应吸附至换气低谷 10_000ms
        let (rev_off, _) = track.choose_musical_entry("reversal", 0.85, 16_000, None, None);
        assert_eq!(rev_off, 10_000);
    }

    #[test]
    fn shot_cut_snapping_aligns_scene_transitions_without_splitting_subtitles() {
        let mut p = init_project_from_media(
            Some("切点吸附".into()),
            MediaAsset {
                media_id: "m1".into(),
                path: "/tmp/a.mp4".into(),
                duration_ms: 20_000,
                width: 1080,
                height: 1920,
                fps: 30.0,
                has_audio: true,
                size_bytes: 100,
                sha256_prefix: "abcd".into(),
                source_clock: None,
                preview: None,
            },
        );
        p.last_analysis = Some(AnalysisSummary {
            shots: vec![
                ShotSegment {
                    shot_index: 0,
                    start_ms: 0,
                    end_ms: 9_400,
                    duration_ms: 9_400,
                    mid_ms: 4_700,
                },
                ShotSegment {
                    shot_index: 1,
                    start_ms: 9_400,
                    end_ms: 20_000,
                    duration_ms: 10_600,
                    mid_ms: 14_700,
                },
            ],
            ..Default::default()
        });
        let mk_scene = |s: u64, e: u64, id: &'static str| PlannedEpisodeScene {
            start_ms: s,
            end_ms: e,
            music_start_ms: s,
            music_end_ms: e,
            title: id.into(),
            feeling: "".into(),
            profile: scoring_profiles().iter().find(|sp| sp.id == id).unwrap(),
            dramatic_function: "冲突",
            intensity_ref: 60,
            sound_role: SoundRole::DramaticBgm,
            silence_kind: "duck_bgm",
            silence_reason: String::new(),
            evidence: String::new(),
            original_was_silence: false,
            rectified: false,
            local_silence_tail_ms: 0,
            local_silence_head_ms: 0,
        };
        let mut scenes = vec![mk_scene(0, 10_000, "suspense"), mk_scene(10_000, 20_000, "chase")];
        snap_scene_boundaries_to_visual_cuts(&p, &mut scenes);
        assert_eq!(scenes[0].end_ms, 9_400);
        assert_eq!(scenes[1].start_ms, 9_400);

        // 若切点 9_400 位于字幕 9_000..9_900 中间，不得强行切断对白
        p.subtitles.push(SubtitleCue {
            words: Vec::new(), avoid_margin_bp: None,
            cue_id: "c1".into(),
            start_ms: 9_000,
            end_ms: 9_900,
            text: "别动".into(),
            role: "dialogue".into(),
            speaker: None,
            typo_hint: None,
        });
        let mut scenes_blocked = vec![mk_scene(0, 10_000, "suspense"), mk_scene(10_000, 20_000, "chase")];
        snap_scene_boundaries_to_visual_cuts(&p, &mut scenes_blocked);
        assert_eq!(scenes_blocked[0].end_ms, 10_000);
    }

    #[test]
    fn short_adjacent_dramatic_beats_coalesce_into_sustained_movements() {
        let mk_sc = |s: u64, e: u64, id: &'static str, intensity: u8, role: SoundRole| {
            PlannedEpisodeScene {
                start_ms: s,
                end_ms: e,
                music_start_ms: s,
                music_end_ms: if id == "silence" { s } else { e },
                title: id.into(),
                feeling: String::new(),
                profile: scoring_profiles().iter().find(|sp| sp.id == id).unwrap_or(&SILENCE),
                dramatic_function: "推进",
                intensity_ref: intensity,
                sound_role: role,
                silence_kind: "duck_bgm",
                silence_reason: String::new(),
                evidence: String::new(),
                original_was_silence: false,
                rectified: false,
                local_silence_tail_ms: 0,
                local_silence_head_ms: 0,
            }
        };
        let beats = vec![
            mk_sc(0, 12_000, "ambush", 76, SoundRole::DramaticBgm),
            mk_sc(12_000, 24_000, "standoff", 82, SoundRole::DramaticBgm),
            mk_sc(24_000, 36_000, "resolve", 63, SoundRole::DramaticBgm),
            mk_sc(36_000, 48_000, "reversal", 71, SoundRole::DramaticBgm),
            mk_sc(48_000, 60_000, "standoff", 74, SoundRole::DramaticBgm),
            // 2s intentional rest gap between 60s and 62s
            PlannedEpisodeScene {
                music_end_ms: 60_000,
                local_silence_tail_ms: 2_000,
                ..mk_sc(60_000, 62_000, "silence", 0, SoundRole::Silence)
            },
            mk_sc(62_000, 74_000, "vigilance", 78, SoundRole::DramaticBgm),
            mk_sc(74_000, 88_000, "reversal", 91, SoundRole::DramaticBgm),
            mk_sc(88_000, 100_000, "suspense", 74, SoundRole::DramaticBgm),
            mk_sc(100_000, 112_000, "lament", 86, SoundRole::DramaticBgm),
            mk_sc(112_000, 130_000, "epic", 98, SoundRole::DramaticBgm),
        ];
        let movs = merge_scenes_into_musical_movements(&beats);
        let active: Vec<_> = movs.iter().filter(|m| m.profile.id != "silence").collect();
        assert!(
            (2..=4).contains(&active.len()),
            "expected 2-4 sustained movements, got {}",
            active.len()
        );
        for m in &active {
            assert!(
                m.music_end_ms - m.music_start_ms >= 25_000,
                "movement {} too short: {}ms",
                m.title,
                m.music_end_ms - m.music_start_ms
            );
        }
        // Intentional silence gap preserved!
        assert!(movs.iter().any(|m| m.profile.id == "silence"));
    }

    #[test]
    fn tail_explicit_pause_does_not_block_head_merge_and_short_tail_stub_absorbs() {
        let mk_sc = |s: u64, e: u64, id: &'static str, tail_sil: u64, sil_reason: &str| {
            PlannedEpisodeScene {
                start_ms: s,
                end_ms: e,
                music_start_ms: s,
                music_end_ms: e.saturating_sub(tail_sil),
                title: id.into(),
                feeling: String::new(),
                profile: scoring_profiles().iter().find(|sp| sp.id == id).unwrap_or(&SILENCE),
                dramatic_function: "推进",
                intensity_ref: 75,
                sound_role: SoundRole::DramaticBgm,
                silence_kind: "duck_bgm",
                silence_reason: sil_reason.into(),
                evidence: String::new(),
                original_was_silence: false,
                rectified: false,
                local_silence_tail_ms: tail_sil,
                local_silence_head_ms: 0,
            }
        };
        // Case A: tail pause on b must not block merging a into b's head, while keeping pause before c.
        let beats_a = vec![
            mk_sc(0, 10_000, "ambush", 0, ""),
            mk_sc(10_000, 45_000, "standoff", 2_000, "剧本显式尾段留白"),
            mk_sc(45_000, 80_000, "epic", 0, ""),
        ];
        let movs_a = merge_scenes_into_musical_movements(&beats_a);
        assert_eq!(movs_a.len(), 2, "got {} movements", movs_a.len());
        assert_eq!(movs_a[0].start_ms, 0);
        assert_eq!(movs_a[0].end_ms, 45_000);
        assert_eq!(movs_a[0].music_end_ms, 43_000);
        assert_eq!(movs_a[0].local_silence_tail_ms, 2_000);
        assert_eq!(movs_a[0].silence_reason, "剧本显式尾段留白");
        assert_eq!(movs_a[1].start_ms, 45_000);
        assert_eq!(movs_a[1].end_ms, 80_000);

        // Case B: EP2 pattern — 3.48s tail stub after 2s tail pause absorbs cleanly.
        let beats_b = vec![
            mk_sc(53_859, 87_992, "standoff", 2_000, "剧本显式尾段留白"),
            mk_sc(87_992, 91_468, "resolve", 0, ""),
        ];
        let movs_b = merge_scenes_into_musical_movements(&beats_b);
        assert_eq!(movs_b.len(), 1, "expected short tail stub to merge, got {}", movs_b.len());
        assert_eq!(movs_b[0].music_start_ms, 53_859);
        assert_eq!(movs_b[0].music_end_ms, 91_468);
    }

    #[test]
    fn build_score_plan_from_movements_matches_max_overlap_clip_across_crossfade() {
        let mut p = project();
        p.tracks[0].clips[0].duration_ms = 90_000;
        let mk_sc = |s: u64, e: u64, id: &'static str| PlannedEpisodeScene {
            start_ms: s,
            end_ms: e,
            music_start_ms: s,
            music_end_ms: e,
            title: id.into(),
            feeling: String::new(),
            profile: scoring_profiles().iter().find(|sp| sp.id == id).unwrap(),
            dramatic_function: "推进",
            intensity_ref: 70,
            sound_role: SoundRole::DramaticBgm,
            silence_kind: "duck_bgm",
            silence_reason: String::new(),
            evidence: String::new(),
            original_was_silence: false,
            rectified: false,
            local_silence_tail_ms: 0,
            local_silence_head_ms: 0,
        };
        let movements = vec![
            mk_sc(58_585, 72_001, "lively"),
            mk_sc(72_001, 83_995, "standoff"),
        ];
        let clips = vec![
            AudioClip {
                word_anchor: None,
                clip_id: "c0".into(),
                track_id: "a3".into(),
                path: "/lib/lively.mp3".into(),
                label: "lively".into(),
                start_ms: 58_585,
                duration_ms: 13_796, // crossfades to 72_381
                source_in_ms: 0,
                source_duration_ms: 30_000,
                speed: 1.0,
                volume: 0.45,
                muted: false,
                locked: false,
                fade_in_ms: 260,
                fade_out_ms: 580,
                gain_points: vec![],
                subtitle_cue_id: None,
                voice_name: None,
                provider: None,
                stem_origin: Some("dramatic_bgm:lively".into()),
                waveform_peaks: vec![],
            },
            AudioClip {
                word_anchor: None,
                clip_id: "c1".into(),
                track_id: "a3".into(),
                path: "/lib/tense.mp3".into(),
                label: "tense".into(),
                start_ms: 72_001,
                duration_ms: 11_994,
                source_in_ms: 0,
                source_duration_ms: 30_000,
                speed: 1.0,
                volume: 0.25,
                muted: false,
                locked: false,
                fade_in_ms: 480,
                fade_out_ms: 180,
                gain_points: vec![],
                subtitle_cue_id: None,
                voice_name: None,
                provider: None,
                stem_origin: Some("dramatic_bgm:standoff".into()),
                waveform_peaks: vec![],
            },
        ];
        let sp = build_score_plan_from_movements(&p, &movements, &clips).unwrap();
        assert_eq!(sp.cues.len(), 2);
        assert_eq!(sp.cues[0].local_music_path.as_deref(), Some("/lib/lively.mp3"));
        assert_eq!(sp.cues[1].local_music_path.as_deref(), Some("/lib/tense.mp3"));
    }

    #[test]
    fn guzhuang_scoring_rejects_electronic_and_competition_tracks_and_prefers_authentic_ost() {
        let profiles = scoring_profiles();
        let epic = profiles.iter().find(|p| p.id == "epic").unwrap();
        let standoff = profiles.iter().find(|p| p.id == "standoff").unwrap();
        let mk_sc = |prof: &'static ScoringProfileSpec| PlannedEpisodeScene {
            start_ms: 0,
            end_ms: 30_000,
            music_start_ms: 0,
            music_end_ms: 30_000,
            title: "宫廷对峙".into(),
            feeling: "肃杀".into(),
            profile: prof,
            dramatic_function: "高潮",
            intensity_ref: 80,
            sound_role: SoundRole::DramaticBgm,
            silence_kind: "duck_bgm",
            silence_reason: String::new(),
            evidence: String::new(),
            original_was_silence: false,
            rectified: false,
            local_silence_tail_ms: 0,
            local_silence_head_ms: 0,
        };
        let mut t_elec = mk_track("Collateral Damage (Epic Electronic Heroic Orchestral Music)", 120.0, 0.72);
        t_elec.duration = 120_000;
        t_elec.analyzed_duration = 120_000;
        t_elec.era = None;
        t_elec.instruments = vec!["管弦乐".into(), "电子".into()];
        t_elec.mood_tags = vec!["epic".into()];

        let mut t_comp = mk_track("60秒战斗音乐_竞赛音乐-紧张刺激充满挑战", 120.0, 0.72);
        t_comp.duration = 60_000;
        t_comp.analyzed_duration = 60_000;
        t_comp.era = Some("guzhuang".into());
        t_comp.mood_tags = vec!["standoff".into()];

        let mut t_ost = mk_track("[海上牧云记] 宿命", 100.0, 0.72);
        t_ost.duration = 120_000;
        t_ost.analyzed_duration = 120_000;
        t_ost.era = Some("guzhuang".into());
        t_ost.mood_tags = vec!["epic".into(), "standoff".into()];

        let pool = vec![t_elec, t_comp, t_ost];
        let used = HashMap::new();
        let counts = HashMap::new();
        let cool = HashSet::new();

        let (epic_idx, _, _) = choose_diverse_routed(
            &pool,
            None,
            &mk_sc(epic),
            30_000,
            None,
            &used,
            &counts,
            VocalPolicy::InstrumentalOnly,
            SongWindowKind::StandardScene,
            0.25,
            &cool,
            None,
            Some("guzhuang"),
        )
        .unwrap();
        assert_eq!(epic_idx, 2);

        let (standoff_idx, _, _) = choose_diverse_routed(
            &pool,
            None,
            &mk_sc(standoff),
            30_000,
            None,
            &used,
            &counts,
            VocalPolicy::InstrumentalOnly,
            SongWindowKind::StandardScene,
            0.25,
            &cool,
            None,
            Some("guzhuang"),
        )
        .unwrap();
        assert_eq!(standoff_idx, 2);
    }

    #[test]
    fn adaptive_coverage_band_matches_92_drama_genre_hierarchy() {
        let mk_ctx = |edit_genre: &str, genre: &str, era: &str| ScriptContext {
            edit_genre: edit_genre.into(),
            genre: genre.into(),
            era: era.into(),
            ..Default::default()
        };
        let sweet = MusicDensity::Adaptive.coverage_band(Some(&mk_ctx("romance", "豪门甜宠", "现代")));
        let costume = MusicDensity::Adaptive.coverage_band(Some(&mk_ctx("drama", "古装权谋", "古代")));
        let comedy = MusicDensity::Adaptive.coverage_band(Some(&mk_ctx("comedy", "年代轻喜", "八零年代")));
        let suspense = MusicDensity::Adaptive.coverage_band(Some(&mk_ctx("suspense", "民俗悬疑", "现代")));
        let urban = MusicDensity::Adaptive.coverage_band(Some(&mk_ctx("drama", "都市逆袭商战", "现代")));

        assert_eq!(sweet, (0.70, 0.90));
        assert_eq!(costume, (0.60, 0.82));
        assert_eq!(comedy, (0.52, 0.75));
        assert_eq!(suspense, (0.48, 0.72));
        assert_eq!(urban, (0.45, 0.68));
        assert!(sweet.0 > costume.0 && costume.0 > suspense.0 && suspense.0 > urban.0);
    }

    #[test]
    fn light_comedy_narrative_tone_prevents_scolding_lines_from_hijacking_to_lament() {
        let mut p = project();
        p.name = "八零年代爽剧_反差打脸".into();
        p.script_context = Some(ScriptContext {
            edit_genre: "comedy".into(),
            genre: "现代轻喜反差打脸".into(),
            tone: "诙谐俏皮".into(),
            ..Default::default()
        });
        let scolding_scene = ScriptScene {
            title: "婆婆刁难被反将一军".into(),
            mood: "委屈吵架".into(),
            position: 0,
            cue_id: None,
            scene_position: None,
            location: None,
            time_of_day: None,
            direction: Some(SceneDirection {
                beat: "假装委屈装傻，当众打脸吃瘪".into(),
                music_profile: "silence".into(),
                ..Default::default()
            }),
        };
        let inf = infer_scene_emotion_profile(&p, &scolding_scene, 0, 12_000);
        assert_ne!(inf.profile.id, "lament");
        assert!(
            matches!(inf.profile.id, "lively" | "reversal"),
            "expected lively/reversal for comedy slap scene, got {}",
            inf.profile.id
        );

        // 无 direction 的 raw infer 同样不让轻喜剧吵架词误落 lament
        p.subtitles.push(SubtitleCue {
            words: Vec::new(), avoid_margin_bp: None,
            cue_id: "c1".into(),
            start_ms: 0,
            end_ms: 5_000,
            text: "你逼我？可怜委屈极了，滚出去！".into(),
            role: "dialogue".into(),
            speaker: None,
            typo_hint: None,
        });
        let raw_mood = infer(&p, 0, 5_000);
        assert_ne!(raw_mood.profile.id, "lament");

        // 真实生死悲剧仍正常允许切入 lament
        let tragedy_scene = ScriptScene {
            title: "母亲病危诀别".into(),
            mood: "悲伤崩溃".into(),
            position: 0,
            cue_id: None,
            scene_position: None,
            location: None,
            time_of_day: None,
            direction: Some(SceneDirection {
                beat: "抢救无效去世，灵堂哭别".into(),
                music_profile: "silence".into(),
                ..Default::default()
            }),
        };
        let trag_inf = infer_scene_emotion_profile(&p, &tragedy_scene, 0, 12_000);
        assert_eq!(trag_inf.profile.id, "lament");
    }

    #[test]
    fn physical_sfx_triggers_localized_pause_impact_and_500ms_visual_cut_snap() {
        let sc = ScriptScene {
            title: "大堂摔杯".into(),
            mood: "紧张".into(),
            position: 0,
            cue_id: None,
            scene_position: None,
            location: None,
            time_of_day: None,
            direction: Some(SceneDirection {
                beat: "碎瓷落地的瞬间骤停切入反转".into(),
                music_profile: "silence".into(),
                ..Default::default()
            }),
        };
        assert_eq!(
            assess_silence_justification(&sc, sc.direction.as_ref()),
            SilenceVerdict::LocalizedPause
        );

        let mut p = project();
        p.tracks[0].clips[0].duration_ms = 20_000;
        p.markers.push(TimelineMarker {
            marker_id: "m1".into(),
            label: "拍桌拔刀".into(),
            at_ms: 8_500,
            color: "#fff".into(),
        });
        let planned = PlannedEpisodeScene {
            start_ms: 0,
            end_ms: 20_000,
            music_start_ms: 0,
            music_end_ms: 17_000,
            title: "拔刀".into(),
            feeling: "紧张".into(),
            profile: scoring_profiles().iter().find(|sp| sp.id == "standoff").unwrap(),
            dramatic_function: "压迫",
            intensity_ref: 75,
            sound_role: SoundRole::DramaticBgm,
            silence_kind: "keep_ambient",
            silence_reason: "按「标准短剧配乐」密度留出局部尾段呼吸 3.0s".into(),
            evidence: String::new(),
            original_was_silence: false,
            rectified: false,
            local_silence_tail_ms: 3_000,
            local_silence_head_ms: 0,
        };
        assert_eq!(detect_scene_impact_offset_ms(&p, &planned), Some(8_500));

        // 局部尾段留白在 17_000ms，附近 16_700ms（±500ms内）有画面硬切 -> 应吸附至 16_700ms
        p.last_analysis = Some(AnalysisSummary {
            shots: vec![
                ShotSegment {
                    shot_index: 0,
                    start_ms: 0,
                    end_ms: 16_700,
                    duration_ms: 16_700,
                    mid_ms: 8_350,
                },
                ShotSegment {
                    shot_index: 1,
                    start_ms: 16_700,
                    end_ms: 20_000,
                    duration_ms: 3_300,
                    mid_ms: 18_350,
                },
            ],
            ..Default::default()
        });
        let mut scenes = vec![planned];
        snap_scene_boundaries_to_visual_cuts(&p, &mut scenes);
        assert_eq!(scenes[0].music_end_ms, 16_700);
        assert_eq!(scenes[0].local_silence_tail_ms, 3_300);
    }

    #[test]
    fn period_era_detection_and_affinity_bonus_prefer_period_tracks() {
        let mut p = project();
        p.name = "七零赶海供销社军婚大院".into();
        assert_eq!(infer_era_hint(&p, None), Some("period"));

        let profiles = scoring_profiles();
        let quiet = profiles.iter().find(|sp| sp.id == "quiet").unwrap();
        let sc = PlannedEpisodeScene {
            start_ms: 0,
            end_ms: 24_000,
            music_start_ms: 0,
            music_end_ms: 24_000,
            title: "院口重逢".into(),
            feeling: "温暖".into(),
            profile: quiet,
            dramatic_function: "温情",
            intensity_ref: 45,
            sound_role: SoundRole::DramaticBgm,
            silence_kind: "duck_bgm",
            silence_reason: String::new(),
            evidence: String::new(),
            original_was_silence: false,
            rectified: false,
            local_silence_tail_ms: 0,
            local_silence_head_ms: 0,
        };
        let mut t_neutral = mk_track("温柔钢琴曲", 92.0, 0.45);
        t_neutral.era = None;
        t_neutral.mood_tags = vec!["quiet".into()];

        let mut t_period = mk_track("年代温柔口琴", 92.0, 0.45);
        t_period.era = Some("period".into());
        t_period.mood_tags = vec!["quiet".into()];

        let pool = vec![t_neutral, t_period];
        let used = HashMap::new();
        let counts = HashMap::new();
        let cool = HashSet::new();
        let (idx, _, _) = choose_diverse_routed(
            &pool,
            None,
            &sc,
            24_000,
            None,
            &used,
            &counts,
            VocalPolicy::InstrumentalOnly,
            SongWindowKind::StandardScene,
            0.2,
            &cool,
            None,
            Some("period"),
        )
        .unwrap();
        assert_eq!(idx, 1, "period drama should prefer period-tagged track via affinity bonus");
    }

    #[test]
    fn ending_hook_scene_is_protected_from_coverage_trimming() {
        let mut p = init_project_from_media(
            Some("古装权谋测试".into()),
            MediaAsset {
                media_id: "v".into(),
                path: "ep.mp4".into(),
                duration_ms: 100_000,
                width: 1080,
                height: 1920,
                fps: 24.0,
                has_audio: true,
                size_bytes: 0,
                sha256_prefix: "endhook".into(),
                source_clock: None,
                preview: None,
            },
        );
        let mk_sc = |pos, title: &str, mood: &str, beat: &str| ScriptScene {
            title: title.into(),
            mood: mood.into(),
            position: pos,
            cue_id: None,
            scene_position: None,
            location: None,
            time_of_day: None,
            direction: Some(SceneDirection {
                beat: beat.into(),
                intent: title.into(),
                pace: "natural".into(),
                edit_hint: "保留原声".into(),
                preserve_pause: false,
                music_profile: "silence".into(),
                intensity: 0,
                music_reason: "保留原声".into(),
                ..Default::default()
            }),
        };
        p.script_context = Some(ScriptContext {
            edit_genre: "drama".into(),
            genre: "古装权谋".into(),
            era: "古代".into(),
            scenes: vec![
                mk_sc(0, "日常寒暄", "平淡", "大殿等候"),
                mk_sc(2500, "过渡议事", "紧张", "权臣互相试探"),
                mk_sc(5000, "密信对峙", "压迫", "冷宫质问逼迫"),
                mk_sc(7500, "大殿尾声", "坚定", "女主抬眼立誓，皇上冷冷注视"),
            ],
            ..Default::default()
        });
        let plan = plan_episode_scenes(&p, MusicDensity::Adaptive);
        let last = plan.last().unwrap();
        assert_ne!(
            last.profile.id, "silence",
            "ending hook scene in costume drama must not be trimmed to silence"
        );
    }
}
