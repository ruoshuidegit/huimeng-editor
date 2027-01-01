use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::json;

use super::model::EditorError;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentTargetPlan {
    pub target: String,
    pub skill_path: String,
    pub mcp_config_path: String,
    pub skill_written: bool,
    pub mcp_config_updated: bool,
    pub snippet: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentSetupResult {
    pub dry_run: bool,
    pub binary_path: String,
    pub skill_markdown: String,
    pub targets: Vec<AgentTargetPlan>,
}

pub fn built_in_skill_markdown(bin_path: &str) -> String {
    format!(
        r#"---
name: hm-edit
description: 操作慧梦本地自动剪辑引擎（hm-edit CLI 与 MCP），对本地视频执行零模型程序化去废片、9 宫格安全区与局部高密度抽帧看图、本地精选配乐库检索与拼盘试听、纯 BGM+高光歌曲智能路由、20ms 微声学体检、跨集衔接试听、避脸花字包装、-16 LUFS 响度归一导出及一键直写剪映草稿/纯配乐单轨。当用户使用 Codex、WorkBuddy 或 Claude Code 剪辑本地视频或与慧梦剪辑实时协同时使用。
---

# 慧梦本地自动剪辑引擎（`hm-edit`）

> 零本地模型、原片不上传、CLI/MCP 与 `huimeng-editor`（慧梦剪辑）本地工作台实时联动。

可执行命令：`{bin_path}`（或直接 `hm-edit`）

## 标准执行流程（严格遵守顺序）

1. **环境检查**：调用 `hm_doctor`（CLI：`hm-edit doctor`），确认 `ffmpeg`/`ffprobe`、本机硬件编码器、剪映草稿目录及慧梦剪辑联机状态（`gui_session_alive`）。
2. **绑定或初始化工程**：
   - 慧梦剪辑已打开视频时，直接 `hm_project_inspect` 读取当前 `revision` 与 `tracks`；
   - 否则用 `hm_project_init --video <绝对路径>` 创建 `.hmproj.json`。
3. **程序去废初筛（0 费用本地）**：
   - 执行 `hm_media_analyze`（建议 `auto_draft: true`），识别切镜头、黑屏、冻结帧、超短夹帧（`<200ms`）、片头/片尾死寂及原始响度；
   - 严禁自动裁剪 `in_speech == true`（跨越人声/对白保护区）的区间。
4. **9 宫格标尺与局部高密度抽帧看画面（核心视觉步骤）**：
   - 调用 `hm_media_extract_frames` 生成带安全区边界和 `UL/TC/UR/ML/C/MR/LL/BC/LR` 标尺的接触表 PNG；
   - 核查具体切点/卡点动作时，传入 `start_ms` + `end_ms` + `fps`（`1..=8`，窗口 `<= 15s`）生成局部高密度连续帧表；
   - **必须直接用多模态读图工具打开接触表 PNG**，亲自确认画面穿帮位置与人物面部占区，再选择与人脸零重叠（IoU=0）的 9 宫格安全锚点添加花字！
5. **字幕与专词纠偏（可选）**：
   - 有外挂字幕时用 `hm_subtitle_import` 导入并传入人物/道具专词表标出近音错字；
   - 无字幕且需识别时，仅调用 `hm_media_extract_audio` 导出 ~240KB/分钟 的 16kHz 单声道轻音频走云端轻量 ASR，绝不上传原视频。
5b. **保留原声、本地精选曲库与智能配乐（可选）**：
   - 默认保留 A1 原视频的人物对白、环境音和音效；字幕用于显示、校对与定位，不根据字幕合成或追加配音。不要自动静音或压低原声。
   - **自动配乐铁律**：自动配乐**只写入 `A3` 背景音乐轨**，绝不自动向 `A4–A6` 铺设音效/拟音/环境底噪；不为填充 A2 生成音频；已有的用户音轨保留。
   - **本地精选曲库管理（零拷贝只读挂载）**：
     - 状态/挂载/重扫：`hm-edit library status`、`hm-edit library add-root --path <DIR> --policy auto_and_manual|highlight_and_manual_only [--label <TEXT>]`、`hm-edit library set-root-state`、`hm-edit library rescan`（自动硬排除音效目录与 `< 15s` 短过门）；
     - 多维与否定词检索：`hm_library_search`（CLI：`hm-edit library search --style "古装悬疑 不要电音" --vocal-filter all|instrumental|vocal [--era guzhuang|modern|period]`），支持 `不要/不用/排除` 负向过滤；
     - 多候选拼盘试听：`hm_library_audition`（CLI：`hm-edit library audition --items "12@0,45@32000" --seconds 8.0`），将多首候选各切 8s 并插入 0.5s 静音拼成单条轻量 MP3，供多模态模型一次试听比选。
   - **纯 BGM + 高光歌曲智能路由**：
     - `hm_music_plan` / `hm_music_arrange`（CLI：`hm-edit music plan|arrange --vocal-policy auto|instrumental_only|prefer_songs_on_highlights [--series-key <KEY>]`）；
     - 密集对白戏拦截中文唱词并路由至纯器乐或同目录成对 `(伴奏)`，按截取乐段 P75 活跃响度自动配平底床；
     - 集尾钩子（`>= 3s` 无词尾段）、低对白抒情蒙太奇及霸气出场可解锁歌曲，自动对齐 `chorus_entry_ms` 副歌高潮（或对白铺 `(伴奏)` → 末句落音切原唱副歌）。
   - **智能自动混音与人声咬字让位 EQ**：
     - `hm_audio_automix`（CLI：`hm-edit audio automix --profile tense --duck-db 8.0 [--apply]`）自动执行对白中位响度底床配平、对白联动 `music_duck_db`、2.25s 乐句起伏平滑与 750ms 突发峰值抑制；微调避让包络参数使用 `hm_audio_mix`（CLI：`hm-edit audio mix [--music-duck|--no-music-duck] [--music-duck-db <DB>] [--music-attack-ms <MS>] [--music-release-ms <MS>] [--music-bridge-gap-ms <MS>]`）；渲染与分轨默认挂载 `2050 Hz` 人声咬字让位 EQ（`bgm_vocal_pocket_eq`）。
   - **20ms 微声学体检、实听凭据闸门与跨集连续性**：
     - `hm_audio_audition_mix`（CLI：`hm-edit audio audition-mix --video <MP4> --start-ms 0 --seconds 30`）切片生成当前版本混音试听 MP3 并写入 `audition_receipt`；交付签收前用 `hm_music_audit` 携带 `require_audition_receipt: true`（CLI：`--require-audition-receipt`）确认已完成当前版本的实听校验；
     - `hm_music_audit`（CLI：`hm-edit music audit --video <MP4>`）除了验证覆盖率与可听度，还输出 20ms 微声学告警（`DIALOGUE_SPECTRAL_MASK` 含建议 `reduce_db`、`VOCAL_LYRIC_CLASH`、`MUSIC_FRAGMENTED`、`MUSIC_HARD_JUMP`）及 `audition_receipt`；
     - `hm_audio_audition_join`（CLI：`hm-edit audio audition-join --prev-project <HMPROJ>|--prev-video <MP4> [--seconds 8]`）将上一集尾与本集头混音拼成单条过渡试听 MP3；配合 `--series-key` 自动维持非主题曲 2 集冷却防疲劳。
   - 导入本地配乐使用 `hm_audio_add`（支持 `source_in_ms`；CLI：`hm-edit audio add --track a3 --file <BGM>`）。
   - 调整音频淡入淡出与分段线性音量包络：`hm_audio_envelope`（CLI：`hm-edit audio envelope --clip-id <ID> --fade-in-ms 150 --fade-out-ms 250 --gain-points '...'`）或修剪音频 `hm-edit audio trim`；
   - 0.01 BPM 节奏检测与避对白自动卡点：`hm_rhythm_analyze` 与 `hm_rhythm_plan`（CLI：`hm-edit rhythm analyze`、`hm-edit rhythm plan --mode beat_cuts --pace natural`）；
   - 云端 Seed Audio 1.5 分段配乐：`hm_score_profiles` 查看 12 套短剧情绪配器模板，`hm_score_cue_sheet` 按剧情/对白/节拍/选区生成提示词，`hm_score_submit` 幂等单次提交（永不自动重试扣费）；
   - 云端音频分离（零本地模型）：`hm_score_separate` 按 `<=60s` 自动切片与台词原话锚点分离人声/BGM/音效；
   - 在时间轴打剧情/节拍标记：`hm_marker_upsert`（CLI：`hm-edit marker add --at-ms <MS> --label <TEXT>` / `hm-edit marker remove <ID>`）。
6. **事务型草案提交（先审后写 + 乐观锁）**：
   - 提交 `hm_draft_propose` 必须携带最新的 `expected_revision` 与 `author`（`codex` / `workbuddy`）；
   - 如果桌面端本地剪辑窗口正开着，草案会实时推入右侧「待审草案」由人类剪辑师试听点击「采纳」；若处于无头批跑模式或用户明确授权，调用 `hm_draft_apply` 原子生效（如遇 `LOCKED_TARGET` 或 `409 REVISION_CONFLICT`，先重新 `inspect` 再协调）。
7. **交付与解码验收**：
   - 导出成品 MP4：`hm_render_mp4`（自动走硬件编码、2× 超采样花字合成、`-16 LUFS` 归一及解码核验）；
   - 导出多轨分轨 ZIP：`hm_export_stems`（CLI：`hm-edit export stems --format wav`，打包 `A1/A2/A3/Mix/SRT/SHA256` 清单）；
   - **剪映纯配乐单轨交接**：`hm_export_stems` 传 `mode: "jianying_bgm"`（CLI：`hm-edit export stems --mode jianying_bgm --output <ZIP>`），导出零帧对齐 `01_全长配乐_BGM.wav` 与 `剪映导入说明.txt`（导出自动忽略 UI 监听 `solo`）；
   - 导出分镜子视频 ZIP：`hm_export_clips_zip`（CLI：`hm-edit export clips-zip`，按 V1 切片输出规范化 MP4 + 清单）；
   - 交接给剪映精修：`hm_export_jianying`（默认直写本机剪映草稿目录，绝不覆盖旧工程）。
   - 30fps 切点隔离精修（CLI）：`hm-edit render post-finish`。

## 速报与审片批注闭环

- **紧凑速报（≤ 2 KB JSON）**：`hm_project_summary`（CLI：`hm-edit project summary`），适合子 Agent 汇报状态与输出路径。
- **结构化审片批注**：`hm_review_list`、`hm_review_add`、`hm_review_resolve`（CLI：`hm-edit review list|add|resolve`）；提交返修草案时传 `resolves_note_ids` 可在应用时自动核销，撤销时精准回滚且不丢失后续新批注。

## 导演级声学与配乐提示词铁律

- **台词 100% 保真与双引号锁定**：待朗读台词原样放在 `“……”` 内，重音与语气写在引号外；不得擅自删改字词或念出画面文字。
- **固有声线与当句动态分离**：括号内只写已知声线与 `@音频1~6`，括号外写当句情绪、停顿、距离或设备失真；绝不脑补未给的性别/年龄。
- **纯配乐护栏与歌曲分窗口调度**：自动配乐仅铺 `A3` 音乐且严禁自动加音效；密集对白走纯器乐或成对 `(伴奏)`，人声歌曲仅投放在集尾钩子/低对白抒情/高光入场并对齐副歌 `chorus_entry_ms`。调用云端生成铺底乐时删除“特写/推拉摇移/8K”等摄影词并锁定 `纯器乐，不要人声`；音频分离死守「正向目标 + 原话锚点 + <=60s 分片」。

## 项目管理与独立小工具

- **浏览本地工程列表**：调用 `hm_project_list`（CLI：`hm-edit project list`），获取所有工程及封面、时长、配音/导出状态；支持 `hm-edit project rename` / `duplicate` / `delete --confirm`。
- **独立运行实用小工具（无需新建工程）**：先调 `hm_tool_list`（CLI：`hm-edit tool list`），再调用 `hm_tool_run`：
  - `extract_audio`（提取 `asr_16k` / `hq_mp3` / `wav`）
  - `normalize_lufs`（视频无损直拷 + EBU R128 响度对齐）
  - `contact_sheet`（生成 9 宫格安全区抽帧大图）
  - `trim_clip`（硬件加速精准裁剪视频片段）
  - `quick_tts`（单句文案直接合成 MP3 配音）
"#
    )
}

pub fn resolve_hm_edit_binary_display() -> String {
    if let Ok(exe) = std::env::current_exe() {
        let clean = dunce::simplified(&exe).to_path_buf();
        if clean
            .file_stem()
            .and_then(|s| s.to_str())
            .is_some_and(|s| s.eq_ignore_ascii_case("hm-edit"))
        {
            return clean.display().to_string();
        }
        if let Some(parent) = clean.parent() {
            #[cfg(target_os = "windows")]
            let sibling = parent.join("hm-edit.exe");
            #[cfg(not(target_os = "windows"))]
            let sibling = parent.join("hm-edit");
            if sibling.is_file() {
                return sibling.display().to_string();
            }
        }
    }
    "hm-edit".to_string()
}

pub fn setup_agents(
    targets: &[String],
    apply: bool,
    bin_override: Option<&str>,
) -> Result<AgentSetupResult, EditorError> {
    let home = dirs::home_dir().ok_or_else(|| EditorError::io_error("无法读取用户主目录"))?;
    setup_agents_in_home(&home, targets, apply, bin_override)
}

pub fn setup_agents_in_home(
    home: &Path,
    targets: &[String],
    apply: bool,
    bin_override: Option<&str>,
) -> Result<AgentSetupResult, EditorError> {
    if apply && cfg!(feature="commercial-gui"){
        return Err(EditorError::invalid_input("商业版只支持统一的 huimeng-cli Skill"))
    }
    let bin_path = bin_override
        .map(|s| s.to_string())
        .unwrap_or_else(resolve_hm_edit_binary_display);
    let skill_md = built_in_skill_markdown(&bin_path);
    let normalized_targets: Vec<String> = if targets.is_empty() {
        vec![
            "codex".to_string(),
            "workbuddy".to_string(),
            "claude".to_string(),
        ]
    } else {
        targets
            .iter()
            .map(|t| t.trim().to_ascii_lowercase())
            .filter(|t| !t.is_empty())
            .collect()
    };

    // 开发版也须在首次写入前检查所有目标，不能覆盖用户自定义 Skill。
    if apply {
        for target in &normalized_targets{
            if !matches!(target.as_str(),"codex"|"workbuddy"|"claude"){return Err(EditorError::invalid_input("未知的宿主"))}
            let base=home.join(format!(".{target}"));
            let dest=base.join("skills/hm-edit/SKILL.md");
            let cfg=match target.as_str(){"codex"=>base.join("config.toml"),"workbuddy"=>base.join("mcp.json"),_=>home.join(".claude.json")};
            let template=built_in_skill_markdown("__HM_BINARY__");
            let (head,tail)=template.split_once("__HM_BINARY__").ok_or_else(||EditorError::invalid_input("内置 Skill 缺少命令位置"))?;
            let managed=||fs::read_to_string(&dest).is_ok_and(|old|
                old.strip_prefix(head).and_then(|s|s.strip_suffix(tail)).is_some_and(|cmd|!cmd.is_empty()&&!cmd.contains(['\n','\r'])));
            if dest.ancestors().take_while(|p|*p!=home).any(Path::is_symlink)||cfg.is_symlink()
                ||dest.exists()&&!managed() {
                return Err(EditorError::invalid_input("存在同名自定义 Skill 或符号链接，请先核对目标"))
            }
        }
    }
    let mut plans = Vec::new();
    for target in normalized_targets {
        match target.as_str() {
            "codex" => {
                let skill_path = home.join(".codex").join("skills").join("hm-edit").join("SKILL.md");
                let cfg_path = home.join(".codex").join("config.toml");
                let escaped_bin = bin_path.replace('\\', "\\\\").replace('"', "\\\"");
                let snippet = format!(
                    "[mcp_servers.hm-edit]\ncommand = \"{escaped_bin}\"\nargs = [\"mcp\"]\n"
                );
                let mut skill_written = false;
                let mut mcp_config_updated = false;
                if apply {
                    write_skill_file(&skill_path, &skill_md)?;
                    skill_written = true;
                    mcp_config_updated = append_codex_mcp_if_absent(&cfg_path, &snippet, &escaped_bin)?;
                }
                plans.push(AgentTargetPlan {
                    target,
                    skill_path: skill_path.display().to_string(),
                    mcp_config_path: cfg_path.display().to_string(),
                    skill_written,
                    mcp_config_updated,
                    snippet,
                });
            }
            "workbuddy" | "claude" => {
                let dir_name = if target == "workbuddy" {
                    ".workbuddy"
                } else {
                    ".claude"
                };
                let skill_path = home.join(dir_name).join("skills").join("hm-edit").join("SKILL.md");
                let cfg_path = if target == "claude" {
                    home.join(".claude.json")
                } else {
                    home.join(".workbuddy").join("mcp.json")
                };
                let snippet_json = json!({
                    "mcpServers": {
                        "hm-edit": {
                            "command": bin_path,
                            "args": ["mcp"]
                        }
                    }
                });
                let snippet = serde_json::to_string_pretty(&snippet_json).unwrap();
                let mut skill_written = false;
                let mut mcp_config_updated = false;
                if apply {
                    write_skill_file(&skill_path, &skill_md)?;
                    skill_written = true;
                    mcp_config_updated = merge_json_mcp_server(&cfg_path, &bin_path)?;
                }
                plans.push(AgentTargetPlan {
                    target,
                    skill_path: skill_path.display().to_string(),
                    mcp_config_path: cfg_path.display().to_string(),
                    skill_written,
                    mcp_config_updated,
                    snippet,
                });
            }
            other => {
                return Err(EditorError::invalid_input(format!(
                    "不支持的接入目标: {other}（支持 codex / workbuddy / claude）"
                )));
            }
        }
    }

    Ok(AgentSetupResult {
        dry_run: !apply,
        binary_path: bin_path,
        skill_markdown: skill_md,
        targets: plans,
    })
}

fn write_skill_file(path: &Path, content: &str) -> Result<(), EditorError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| EditorError::io_error(format!("创建 Skill 目录失败: {err}")))?;
    }
    fs::write(path, content)
        .map_err(|err| EditorError::io_error(format!("写入 SKILL.md 失败: {err}")))
}

fn append_codex_mcp_if_absent(
    cfg_path: &Path,
    snippet: &str,
    escaped_bin: &str,
) -> Result<bool, EditorError> {
    let existing = fs::read_to_string(cfg_path).unwrap_or_default();
    let desired_cmd = format!("command = \"{escaped_bin}\"");
    let header_pos = existing
        .find("[mcp_servers.hm-edit]")
        .or_else(|| existing.find("[mcp_servers.\"hm-edit\"]"));
    if let Some(sec_start) = header_pos {
        let rest = &existing[sec_start..];
        let sec_end = rest[1..]
            .find("\n[")
            .map(|rel| sec_start + 1 + rel + 1)
            .unwrap_or(existing.len());
        let section = &existing[sec_start..sec_end];
        if section.lines().any(|ln| ln.trim() == desired_cmd) {
            return Ok(false);
        }
        let updated_section = if section.lines().any(|ln| ln.trim_start().starts_with("command =")) {
            let mut out = String::with_capacity(section.len() + desired_cmd.len());
            for chunk in section.split_inclusive('\n') {
                let trimmed = chunk.trim_start();
                if trimmed.starts_with("command =") {
                    let indent_len = chunk.len() - trimmed.len();
                    let nl = if chunk.ends_with("\r\n") {
                        "\r\n"
                    } else if chunk.ends_with('\n') {
                        "\n"
                    } else {
                        ""
                    };
                    out.push_str(&chunk[..indent_len]);
                    out.push_str(&desired_cmd);
                    out.push_str(nl);
                } else {
                    out.push_str(chunk);
                }
            }
            out
        } else {
            format!("{snippet}\n")
        };
        let next = format!(
            "{}{}{}",
            &existing[..sec_start],
            updated_section,
            &existing[sec_end..]
        );
        fs::write(cfg_path, next)
            .map_err(|err| EditorError::io_error(format!("更新 Codex config.toml 失败: {err}")))?;
        return Ok(true);
    }
    if let Some(parent) = cfg_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| EditorError::io_error(format!("创建 Codex 配置目录失败: {err}")))?;
    }
    let next = if existing.trim().is_empty() {
        snippet.to_string()
    } else {
        format!("{}\n\n{}", existing.trim_end(), snippet)
    };
    fs::write(cfg_path, next)
        .map_err(|err| EditorError::io_error(format!("更新 Codex config.toml 失败: {err}")))?;
    Ok(true)
}

fn merge_json_mcp_server(cfg_path: &Path, bin_path: &str) -> Result<bool, EditorError> {
    let mut root: serde_json::Value = if cfg_path.is_file() {
        let raw = fs::read_to_string(cfg_path)
            .map_err(|err| EditorError::io_error(format!("读取 MCP 配置失败: {err}")))?;
        serde_json::from_str(&raw).unwrap_or_else(|_| json!({}))
    } else {
        json!({})
    };
    if !root.is_object() {
        root = json!({});
    }
    let obj = root.as_object_mut().unwrap();
    let servers = obj
        .entry("mcpServers")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| EditorError::invalid_input("目标配置文件中的 mcpServers 不是对象"))?;
    let desired = json!({
        "command": bin_path,
        "args": ["mcp"]
    });
    if servers.get("hm-edit") == Some(&desired) {
        return Ok(false);
    }
    servers.insert("hm-edit".to_string(), desired);
    if let Some(parent) = cfg_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| EditorError::io_error(format!("创建 MCP 配置目录失败: {err}")))?;
    }
    fs::write(
        cfg_path,
        serde_json::to_string_pretty(&root).unwrap() + "\n",
    )
    .map_err(|err| EditorError::io_error(format!("写入 MCP 配置失败: {err}")))?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_setup_dry_run_never_writes_and_apply_preserves_existing_keys() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        if cfg!(feature="commercial-gui"){
            assert!(setup_agents_in_home(home,&[],true,None).is_err());
            assert_eq!(fs::read_dir(home).unwrap().count(),0);
            return;
        }
        fs::create_dir_all(home.join(".codex")).unwrap();
        fs::write(
            home.join(".codex/config.toml"),
            "model = \"gpt-5\"\n[mcp_servers.existing]\ncommand = \"foo\"\n",
        )
        .unwrap();
        fs::write(
            home.join(".claude.json"),
            "{\"theme\":\"dark\",\"mcpServers\":{\"other\":{\"command\":\"bar\"}}}",
        )
        .unwrap();

        let dry = setup_agents_in_home(
            home,
            &["codex".into(), "workbuddy".into(), "claude".into()],
            false,
            Some("/usr/local/bin/hm-edit"),
        )
        .unwrap();
        assert!(dry.dry_run);
        assert!(!home.join(".codex/skills/hm-edit/SKILL.md").exists());

        let applied = setup_agents_in_home(
            home,
            &["codex".into(), "workbuddy".into(), "claude".into()],
            true,
            Some("/usr/local/bin/hm-edit"),
        )
        .unwrap();
        assert!(!applied.dry_run);
        assert!(home.join(".codex/skills/hm-edit/SKILL.md").is_file());
        assert!(home.join(".workbuddy/skills/hm-edit/SKILL.md").is_file());
        assert!(home.join(".claude/skills/hm-edit/SKILL.md").is_file());

        let toml = fs::read_to_string(home.join(".codex/config.toml")).unwrap();
        assert!(toml.contains("[mcp_servers.existing]"));
        assert!(toml.contains("[mcp_servers.hm-edit]"));

        let claude: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(home.join(".claude.json")).unwrap()).unwrap();
        assert_eq!(claude["theme"], "dark");
        assert_eq!(claude["mcpServers"]["other"]["command"], "bar");
        assert_eq!(claude["mcpServers"]["hm-edit"]["command"], "/usr/local/bin/hm-edit");

        // Idempotent when binary path matches
        let same = setup_agents_in_home(
            home,
            &["codex".into(), "workbuddy".into(), "claude".into()],
            true,
            Some("/usr/local/bin/hm-edit"),
        )
        .unwrap();
        assert!(same.targets.iter().all(|t| !t.mcp_config_updated));

        let custom=home.join(".claude/skills/hm-edit/SKILL.md");
        let original=fs::read(&custom).unwrap();
        fs::write(&custom,"自定义内容").unwrap();
        assert!(setup_agents_in_home(home,&["codex".into(),"claude".into()],true,Some("/new/hm-edit")).is_err());
        assert_eq!(fs::read_to_string(&custom).unwrap(),"自定义内容");
        assert_eq!(fs::read_to_string(home.join(".codex/config.toml")).unwrap(),toml);
        fs::write(custom,original).unwrap();

        // Updates stale binary path while preserving neighboring keys
        let updated = setup_agents_in_home(
            home,
            &["codex".into(), "workbuddy".into(), "claude".into()],
            true,
            Some("/opt/huimeng/hm-edit"),
        )
        .unwrap();
        assert!(updated.targets.iter().all(|t| t.mcp_config_updated));
        let toml2 = fs::read_to_string(home.join(".codex/config.toml")).unwrap();
        assert!(toml2.contains("[mcp_servers.existing]"));
        assert!(toml2.contains("command = \"/opt/huimeng/hm-edit\""));
        assert!(!toml2.contains("/usr/local/bin/hm-edit"));
        let claude2: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(home.join(".claude.json")).unwrap()).unwrap();
        assert_eq!(claude2["theme"], "dark");
        assert_eq!(claude2["mcpServers"]["other"]["command"], "bar");
        assert_eq!(claude2["mcpServers"]["hm-edit"]["command"], "/opt/huimeng/hm-edit");
    }
}
