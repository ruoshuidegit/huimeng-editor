export type LibraryRootPolicy = "auto_and_manual" | "highlight_and_manual_only";

export interface LibraryRootSummary {
  path: string;
  enabled: boolean;
  policy: LibraryRootPolicy;
  label: string;
}

export interface LibraryDiagnostics {
  scanned_files: number;
  deduped_copies: number;
  excluded_sfx_count: number;
  unplayable_encrypted_count: number;
  unextracted_archive_count: number;
  skipped_symlink_count: number;
  offline_roots: string[];
  scan_duration_ms: number;
}

export interface LocalLibraryStatus {
  roots: LibraryRootSummary[];
  total_entries?: number;
  total_music: number;
  instrumental_count: number;
  vocal_cn_count: number;
  vocal_foreign_count: number;
  paired_song_count: number;
  excluded_sfx_count: number;
  short_stinger_count?: number;
  offline_count: number;
  managed_ai_count?: number;
  diagnostics?: LibraryDiagnostics;
}

export interface LocalSoundEntry {
  bank_id: number;
  path: string;
  root_path?: string;
  root_policy?: LibraryRootPolicy;
  title: string;
  vocal_class: "instrumental" | "vocal_foreign_or_hum" | "vocal_chinese" | string;
  paired_bank_id?: number | null;
  duration_ms: number;
  active_start_ms: number;
  chorus_entry_ms: number;
  bpm?: number | null;
  mood_tags: string[];
  era?: string | null;
  instruments?: string[];
  is_managed_ai?: boolean;
}

export type LocalVocalFilter =
  | "all"
  | "instrumental"
  | "vocal"
  | "vocal_chinese"
  | "vocal_foreign";

export interface LocalBackfillReport {
  scanned_done_receipts: number;
  newly_archived_count: number;
  already_archived_count: number;
  skipped_short_count: number;
  skipped_removed_count?: number;
  failed_count?: number;
}

export interface LocalLibrarySearchResponse {
  count: number;
  items: LocalSoundEntry[];
}

export type LocalLibraryBackfillResponse = LocalLibraryStatus & {
  backfill?: LocalBackfillReport;
};

export const VOCAL_FILTER_OPTIONS: ReadonlyArray<readonly [LocalVocalFilter, string]> = [
  ["all", "全部音乐"],
  ["instrumental", "纯器乐 BGM"],
  ["vocal", "歌曲 / 插曲"],
  ["vocal_chinese", "华语歌曲"],
  ["vocal_foreign", "外语/吟唱"],
];

export const MOOD_FILTER_OPTIONS: ReadonlyArray<readonly [string, string]> = [
  ["", "全部情绪"],
  ["suspense", "悬疑"],
  ["vigilance", "紧张"],
  ["standoff", "对峙"],
  ["chase", "追逐/高燃"],
  ["ambush", "危机"],
  ["reversal", "反转"],
  ["lament", "悲伤"],
  ["resolve", "励志"],
  ["quiet", "温情/抒情"],
  ["daily", "日常"],
  ["lively", "轻快/喜剧"],
  ["epic", "史诗"],
];

export const ERA_FILTER_OPTIONS: ReadonlyArray<readonly [string, string]> = [
  ["", "全部年代"],
  ["guzhuang", "古风/古装"],
  ["modern", "现代/都市"],
  ["period", "年代/民国"],
];

const MOOD_LABELS: Record<string, string> = {
  suspense: "悬疑",
  vigilance: "紧张",
  standoff: "对峙",
  chase: "追逐/高燃",
  ambush: "危机",
  reversal: "反转",
  lament: "悲伤",
  resolve: "励志",
  quiet: "温情/抒情",
  daily: "日常",
  lively: "轻快/喜剧",
  epic: "史诗",
};

const ERA_LABELS: Record<string, string> = {
  guzhuang: "古风",
  modern: "现代",
  period: "年代",
};

export function formatMoodTag(id: string): string {
  return MOOD_LABELS[id] || id;
}

export function formatEraTag(era?: string | null): string {
  if (!era) return "";
  return ERA_LABELS[era] || "";
}

export function formatVocalClassLabel(vocalClass: string): string {
  if (vocalClass === "vocal_chinese") return "中文歌";
  if (vocalClass === "vocal_foreign_or_hum") return "外语/吟唱";
  return "纯BGM";
}

export function formatRootPolicyLabel(policy: LibraryRootPolicy): string {
  return policy === "auto_and_manual" ? "主力自动" : "仅高光/手动";
}

export function formatBackfillSummary(b: LocalBackfillReport): string {
  const extraShort = b.skipped_short_count ? `，跳过短曲 ${b.skipped_short_count} 首` : "";
  const extraRemoved = b.skipped_removed_count ? `，跳过已删 ${b.skipped_removed_count} 首` : "";
  const extraFail = b.failed_count ? `，失败 ${b.failed_count} 首` : "";
  return `已扫描 ${b.scanned_done_receipts} 条：新入库 ${b.newly_archived_count} 首，已在库 ${b.already_archived_count} 首${extraShort}${extraRemoved}${extraFail}`;
}

export function previewSeekMsForEntry(
  entry: Pick<LocalSoundEntry, "vocal_class" | "chorus_entry_ms" | "active_start_ms">,
): number {
  if (entry.vocal_class !== "instrumental" && entry.chorus_entry_ms > 0) {
    return entry.chorus_entry_ms;
  }
  return entry.active_start_ms > 0 ? entry.active_start_ms : 0;
}

export function basenameFromPath(path: string): string {
  const segments = path.split(/[\\/]+/).filter((part) => part.length > 0);
  return segments.length > 0 ? segments[segments.length - 1] : path;
}
