export type ExecutableReviewAction =
  | {
      kind: "bgm_gain_db";
      startMs: number;
      endMs: number;
      deltaDb: number;
    }
  | {
      kind: "bgm_mute_range";
      startMs: number;
      endMs: number;
    }
  | {
      kind: "bgm_shift_ms";
      startMs: number;
      endMs: number;
      deltaMs: number;
    };

export type ParsedReviewNote =
  | {
      ok: true;
      action: ExecutableReviewAction;
      summary: string;
    }
  | {
      ok: false;
      reason: string;
    };

const MUSIC_TARGET_RE = /(?:背景音乐|背景配乐|背景乐|背景音|配乐声|音乐声|配乐|音乐|歌曲|插曲|伴奏|bgm)/i;
const FORBIDDEN_TARGET_RE = /(?:字幕|花字|标题|台词|对白|旁白|原声|同期声|人声|画面|镜头|切点|裁剪|收紧|变速|转场|音效|拟音|环境声|环境音|氛围音|sfx|foley)/i;
const NEGATION_OR_QUESTION_RE = /(?:不要|不用|别动|别改|勿|禁止|取消|恢复|保持原样|保持现状|不变|还是|或者|如果|是否|吗|[?？])/;

const NUM_TOKEN = String.raw`(?:\d+(?:\.\d+)?|\.\d+|[零〇一二两三四五六七八九十百千]+(?:点[零〇一二两三四五六七八九]+)?)`;
const SEC_TOKEN = `(?:半秒钟?|${NUM_TOKEN}(?:秒钟?半?|毫秒|ms|s))`;
const CLOCK_TOKEN = `(?:\\d{1,3}:\\d{1,2}(?::\\d{1,2})?(?:\\.\\d{1,3})?|(?:${NUM_TOKEN}分(?:钟)?)?${SEC_TOKEN}|${NUM_TOKEN}分钟)`;
const RANGE_SEP = `(?:到|至|~|-)`;
const TIME_RE = new RegExp(
  `(?:从|在|于)?第?(${CLOCK_TOKEN}|${NUM_TOKEN}(?=${RANGE_SEP}第?${CLOCK_TOKEN}))(?:(?:起)?${RANGE_SEP}第?(${CLOCK_TOKEN}))?(?:这段时间|之间|这段|开始|起|处|时)?`,
  "g",
);
const EDGE_RE = new RegExp(`(开头|片头|前|最后|结尾|片尾)(${SEC_TOKEN})`);
const SHIFT_RE = new RegExp(
  `(提前|提早|前移|往前挪|往前移|向前移|延后|推后|推迟|后移|延迟|往后挪|往后移)(?:进场|进入|入场|进|播放|开始)?(${SEC_TOKEN})(?:进场|进入|入场|进来|进|播放|开始)?`,
  "g",
);
const PLUS_WORDS = "往上调|向上调|提高|提升|调高|调大|放大|增加|增强|加大|增大|升高|抬高|拉高|上调|加|升|增|大|高|响";
const MINUS_WORDS = "往下调|向下调|降低|调低|调小|调轻|减小|减少|减弱|压低|压小|压下|放低|放小|减轻|削弱|下调|降|减|压|小|低|轻|弱";
const VOL_RE = new RegExp(`^(?:(${PLUS_WORDS})|(${MINUS_WORDS}))(${NUM_TOKEN}|半)(?:个)?(?:分贝|db)$`);
const REL_DB_RE = new RegExp(`^(?:增益)?([+正负-])(${NUM_TOKEN})(?:分贝|db)?$`);
const SLIGHT_RE = new RegExp(`^(?:(${PLUS_WORDS})|(${MINUS_WORDS}))(?:一点点|一点儿|一点|点儿|点|一些|些|一档|一下)$`);
const SHIFT_MARKER = "\uE000";

function parseChineseOrArabicNumber(raw: string): number {
  const s = raw.trim();
  if (s === "半") return 0.5;
  if (/^[.\d]+$/.test(s)) return Number(s);
  const digits = "零一二三四五六七八九";
  const [integerPart, fracPart] = s.replace(/两/g, "二").replace(/〇/g, "零").split("点");
  let sum = 0;
  let pending: number | null = null;
  let lastUnit = 10000;
  let sawZero = false;
  for (const ch of integerPart) {
    const d = digits.indexOf(ch);
    if (d === 0 && integerPart.length > 1) {
      if (!sum || sawZero || pending !== null) return NaN;
      sawZero = true;
    } else if (d >= 0) {
      if (pending !== null) return NaN;
      pending = d;
    } else {
      const unit = ch === "十" ? 10 : ch === "百" ? 100 : ch === "千" ? 1000 : 0;
      if (!unit || unit >= lastUnit || (pending === null && !(unit === 10 && !sum))) return NaN;
      sum += (pending === null ? 1 : pending) * unit;
      lastUnit = unit;
      pending = null;
      sawZero = false;
    }
  }
  if ((sawZero && pending === null) || (pending !== null && sum && lastUnit > 10 && !sawZero)) {
    return NaN;
  }
  let value = sum + (pending ?? 0);
  if (fracPart !== undefined) {
    if (!fracPart) return NaN;
    let fracStr = "";
    for (const ch of fracPart) {
      const d = digits.indexOf(ch);
      if (d < 0) return NaN;
      fracStr += String(d);
    }
    value += Number(`0.${fracStr}`);
  }
  return value;
}

function parseTimeToMs(raw: string): number {
  const s = raw.trim();
  if (s.includes(":")) {
    const parts = s.split(":").map(Number);
    if (parts.some((n) => !Number.isFinite(n) || n < 0)) return NaN;
    if (parts.slice(1).some((n) => n >= 60)) return NaN;
    const secs = parts.reduce((acc, v) => acc * 60 + v, 0);
    return Math.round(secs * 1000);
  }
  if (s.includes("分")) {
    const [mins, rest] = s.split(/分钟?/);
    const minVal = parseChineseOrArabicNumber(mins);
    const secMs = rest ? parseTimeToMs(rest.replace(/^[零〇](?=[一二两三四五六七八九]秒)/, "")) : 0;
    if (!Number.isFinite(minVal) || !Number.isFinite(secMs) || secMs >= 60_000) return NaN;
    return Math.round(minVal * 60_000 + secMs);
  }
  if (s.startsWith("半")) return 500;
  const numeric = parseChineseOrArabicNumber(s.replace(/(秒钟?半?|毫秒|ms|s)$/i, ""));
  if (!Number.isFinite(numeric)) return NaN;
  if (/(?:毫秒|ms)$/i.test(s)) return Math.round(numeric);
  const extraHalf = s.endsWith("半") ? 500 : 0;
  return Math.round(numeric * 1000 + extraHalf);
}

function fmtShort(ms: number): string {
  const totalSec = Math.max(0, Math.floor(ms / 1000));
  const m = Math.floor(totalSec / 60);
  const s = totalSec % 60;
  return `${String(m).padStart(2, "0")}:${String(s).padStart(2, "0")}`;
}

export function parseExecutableReviewNote(
  text: string,
  context: { startMs: number; endMs: number; durationMs: number },
): ParsedReviewNote {
  const durationMs = Math.max(0, Math.round(context.durationMs));
  if (durationMs < 100) {
    return { ok: false, reason: "工程时长过短" };
  }
  if (typeof text !== "string" || !text.trim()) {
    return { ok: false, reason: "批注内容为空" };
  }
  if (text.length > 200 || text.includes(SHIFT_MARKER)) {
    return { ok: false, reason: "长意见请交由 AI 协同或人工处理" };
  }

  let s = text
    .normalize("NFKC")
    .toLowerCase()
    .replace(/[−–—－]/g, "-")
    .replace(/[～〜]/g, "~")
    .replace(/(\d)\s+(?=\d)/g, "$1 ")
    .replace(/\s+/g, "");

  if (NEGATION_OR_QUESTION_RE.test(s)) {
    return { ok: false, reason: "含否定、疑问或条件，已转人工/AI 复核" };
  }
  if (FORBIDDEN_TARGET_RE.test(s)) {
    return { ok: false, reason: "涉及非配乐轨道或复杂剪辑，请交由 AI 协同处理" };
  }
  if (!MUSIC_TARGET_RE.test(s)) {
    return { ok: false, reason: "未明确指向配乐/BGM" };
  }

  // 移除配乐目标词
  s = s.replace(new RegExp(MUSIC_TARGET_RE.source, "gi"), "");

  // 提取相对平移
  const shifts: number[] = [];
  s = s.replace(SHIFT_RE, (_whole, dir: string, amount: string) => {
    const ms = parseTimeToMs(amount);
    shifts.push(/前/.test(dir) ? -ms : ms);
    return SHIFT_MARKER;
  });

  // 提取片头/片尾或时间段
  const spans: Array<[number, number]> = [];
  s = s.replace(EDGE_RE, (_whole, prefix: string, val: string) => {
    const ms = parseTimeToMs(val);
    spans.push(/开头|片头|前/.test(prefix) ? [0, ms] : [durationMs - ms, durationMs]);
    return "";
  });
  s = s.replace(TIME_RE, (whole, left: string, right: string | undefined, offset: number, full: string) => {
    if (
      offset > 0 &&
      /静音|消音|静默|关掉|关闭|分贝|db|一点|一些|点儿|大点|小点|\uE000/.test(full.slice(0, offset)) &&
      !/^(?:从|在|于|第)/.test(whole) &&
      !whole.includes(":") &&
      !right
    ) {
      return whole;
    }
    const a = parseTimeToMs(left);
    const b = right ? parseTimeToMs(right) : Math.min(durationMs, a + Math.max(1000, context.endMs - context.startMs));
    spans.push([a, b]);
    return "";
  });

  if (shifts.length > 1 || spans.length > 1) {
    return { ok: false, reason: "包含多处时间段或位移，请拆分批注" };
  }

  let startMs = Math.max(0, Math.min(durationMs, Math.round(context.startMs)));
  let endMs = Math.max(startMs, Math.min(durationMs, Math.round(context.endMs)));
  if (spans.length === 1) {
    const [a, b] = spans[0];
    if (!Number.isFinite(a) || !Number.isFinite(b) || a < 0 || b <= a || b > durationMs + 500) {
      return { ok: false, reason: "时间范围超出片长或起止无效" };
    }
    startMs = Math.max(0, Math.round(a));
    endMs = Math.min(durationMs, Math.round(b));
  } else if (endMs <= startMs) {
    // 无显式范围时默认作用全片或当前选区（至少覆盖 1 秒）
    startMs = 0;
    endMs = durationMs;
  }

  // 清洗修饰词
  s = s.replace(
    /请帮我|麻烦你|麻烦|请|帮我|这一段|这一处|这段时间|当前片段|选中区域|这段|这里|选区|整段|片段|的音量|的声音|音量|声音|把|将|再|给我|的|稍微|稍稍|稍|些许|吧|都|设为|调成|设成|[，,。!！、:;；【】\[\]()（）“”‘’]/g,
    "",
  );

  const rangeLabel = `${fmtShort(startMs)}–${fmtShort(endMs)}`;

  if (s === SHIFT_MARKER && shifts.length === 1) {
    const deltaMs = shifts[0];
    if (!Number.isFinite(deltaMs) || deltaMs === 0 || Math.abs(deltaMs) > 10_000) {
      return { ok: false, reason: "平移量须在 ±10 秒以内且非零" };
    }
    return {
      ok: true,
      action: { kind: "bgm_shift_ms", startMs, endMs, deltaMs },
      summary: `${rangeLabel} 配乐${deltaMs < 0 ? "提前" : "延后"} ${(Math.abs(deltaMs) / 1000).toFixed(2).replace(/\.?0+$/, "")}s`,
    };
  }

  if (/^(?:静音|消音|静默|关掉|关闭|设静音)$/.test(s)) {
    return {
      ok: true,
      action: { kind: "bgm_mute_range", startMs, endMs },
      summary: `${rangeLabel} 配乐静音`,
    };
  }

  let deltaDb = NaN;
  const volM = s.match(VOL_RE);
  const relM = s.match(REL_DB_RE);
  const slightM = s.match(SLIGHT_RE);
  if (volM) {
    deltaDb = (volM[1] ? 1 : -1) * parseChineseOrArabicNumber(volM[3]);
  } else if (relM) {
    deltaDb = (/[+正]/.test(relM[1]) ? 1 : -1) * parseChineseOrArabicNumber(relM[2]);
  } else if (slightM) {
    deltaDb = slightM[1] ? 2 : -2;
  } else {
    return { ok: false, reason: "非单步明确配乐指令，请交给 AI 协同处理" };
  }

  if (!Number.isFinite(deltaDb) || deltaDb === 0 || deltaDb < -24 || deltaDb > 12) {
    return { ok: false, reason: "增益改变量须在 −24 至 +12 dB 且非零" };
  }
  const rounded = Math.round(deltaDb * 100) / 100;
  return {
    ok: true,
    action: { kind: "bgm_gain_db", startMs, endMs, deltaDb: rounded },
    summary: `${rangeLabel} 配乐 ${rounded > 0 ? "+" : ""}${rounded} dB`,
  };
}

// 传入封存后已合成的画布尺寸。旋转与镜像只在渲染时执行一次。
export function framePoint(x: number, y: number, width: number, height: number, mediaWidth: number, mediaHeight: number) {
  if (Math.min(width, height, mediaWidth, mediaHeight) <= 0) return null;
  const scale = Math.min(width / mediaWidth, height / mediaHeight);
  const w = mediaWidth * scale, h = mediaHeight * scale;
  const left = (width - w) / 2, top = (height - h) / 2;
  if (x < left || y < top || x > left + w || y > top + h) return null;
  return { x: Math.round((x - left) / w * 10000), y: Math.round((y - top) / h * 10000) };
}

/** 工程批注使用工程时钟，封存视频已包含跳时黑场。 */
export function projectFrameTime(ms: number, jumps: [number,number][] = []) {
  return jumps.reduce((time, [cut, duration]) => ms >= cut ? time + duration : time, ms);
}

// 封存帧已包含旋转、镜像和跳时。黑场没有可编辑包装。
export function frameProjectTime(frameMs: number, jumps: [number,number][] = []) {
  let time = frameMs;
  for (const [cut, duration] of jumps) {
    if (time < cut) break;
    if (time < cut + duration) return null;
    time -= duration;
  }
  return time;
}

export function overlayMove(text: string, target: string | null | undefined) {
  if (!target || /[?？不别勿莫否或吗]|取消|原片|源片|无需|建议先|能不能|可以吗|禁止|暂缓|可不可以|到底|如何|怎么|怎样|要么|还是|避免移|别动/.test(text)) return null;
  const anchors = { 左上: "upper_left", 右上: "upper_right", 左下: "lower_left", 右下: "lower_right", 顶部居中: "top_center", 底部居中: "bottom_center" };
  const matches = Object.entries(anchors).filter(([key]) => text.includes(key));
  const commands = text.match(/移到|移至|挪到|放到|改到/g);
  if (matches.length !== 1 || commands?.length !== 1) return null;
  if (!text.slice(text.indexOf(commands[0]) + commands[0].length).trimStart().startsWith(matches[0][0])) return null;
  return { op: "move_overlay", overlay_id: target, anchor: matches[0][1] };
}

/** 局部音量修改需在原包络上插值。总混可能另受响度归一化影响，仍须严格对照。 */
export const REVIEW_RAMP_MS = 60;
type Point = {time_ms: number; level: number};
export function reviewGain(points: Point[], duration: number, start: number, end: number, factor: number) {
  if (!(start >= 0 && end > start && end <= duration && factor >= 0)) {
    throw new Error("请核对配乐片段和返修区间。");
  }
  const sorted = [...points].sort((a,b) => a.time_ms - b.time_ms);
  const at = (t: number) => {
    const i = sorted.findIndex(x => x.time_ms >= t);
    if (i < 0) return sorted[sorted.length - 1]?.level ?? 1;
    const right = sorted[i];
    if (!i || right.time_ms === t) return right.level;
    const left = sorted[i - 1];
    return left.level + (right.level - left.level) * (t - left.time_ms) / (right.time_ms - left.time_ms);
  };
  const times = new Set([...sorted.map(p => p.time_ms), start, end,
    Math.max(0,start - REVIEW_RAMP_MS), Math.min(duration,end + REVIEW_RAMP_MS)]);
  const next = [...times].sort((a,b) => a-b).map(time_ms => ({
    time_ms, level: at(time_ms) * (time_ms >= start && time_ms <= end ? factor : 1),
  }));
  if (next.length > 32 || next.some(p => !Number.isFinite(p.level) || p.level < 0 || p.level > 2)) {
    throw new Error("增益或包络点超限，请拆分配乐后重试。");
  }
  return next;
}

export function diffSummary(data: Record<string, unknown>) {
  const status = ({passed:"通过",failed:"未通过",warning:"有警告",insufficient:"证据不足"} as Record<string,string>)[String(data.status)] || "待核对";
  const first = Array.isArray(data.issues) ? data.issues[0] : null;
  const hint = first?.kind === "undeclared_audio_change" ? "预期外的声音变化" :
    first?.kind === "undeclared_visual_change" ? "预期外的画面变化" : first ? "检测到异常" : "";
  return `对照${status} · ${data.frames_compared ?? 0} 帧 · ${data.samples_compared ?? 0} 个采样位置` +
    (hint ? `。首处${hint}在 ${first.start_ms}–${first.end_ms} ms。` : "");
}

// 打标时的播放头可能在 0 秒。执行、回看和标尺应落在明确写出的配乐区间。
export function reviewNoteTime(note: {comment:string; start_ms:number; end_ms:number; region?:{frame_ms:number}|null}, durationMs:number) {
  if (note.region) return note.region.frame_ms;
  const parsed = parseExecutableReviewNote(note.comment, {startMs:note.start_ms, endMs:note.end_ms, durationMs});
  if (!parsed.ok || (parsed.action.startMs === 0 && parsed.action.endMs === durationMs)) return note.start_ms;
  return parsed.action.startMs;
}
