import assert from "node:assert/strict";
import test from "node:test";
import {
  basenameFromPath,
  formatBackfillSummary,
  formatEraTag,
  formatMoodTag,
  formatRootPolicyLabel,
  formatVocalClassLabel,
  previewSeekMsForEntry,
} from "../src/localLibraryModel.ts";

test("formatMoodTag maps known moods and falls back to raw id", () => {
  assert.equal(formatMoodTag("suspense"), "悬疑");
  assert.equal(formatMoodTag("chase"), "追逐/高燃");
  assert.equal(formatMoodTag("quiet"), "温情/抒情");
  assert.equal(formatMoodTag("epic"), "史诗");
  assert.equal(formatMoodTag("custom_mood"), "custom_mood");
});

test("formatEraTag maps supported eras and returns empty for null/unknown", () => {
  assert.equal(formatEraTag("guzhuang"), "古风");
  assert.equal(formatEraTag("modern"), "现代");
  assert.equal(formatEraTag("period"), "年代");
  assert.equal(formatEraTag(null), "");
  assert.equal(formatEraTag(undefined), "");
  assert.equal(formatEraTag("future"), "");
});

test("formatVocalClassLabel handles Chinese, foreign/hum, instrumental, and fallback", () => {
  assert.equal(formatVocalClassLabel("vocal_chinese"), "中文歌");
  assert.equal(formatVocalClassLabel("vocal_foreign_or_hum"), "外语/吟唱");
  assert.equal(formatVocalClassLabel("instrumental"), "纯BGM");
  assert.equal(formatVocalClassLabel("unknown"), "纯BGM");
});

test("formatRootPolicyLabel returns Chinese policy labels", () => {
  assert.equal(formatRootPolicyLabel("auto_and_manual"), "主力自动");
  assert.equal(formatRootPolicyLabel("highlight_and_manual_only"), "仅高光/手动");
});

test("formatBackfillSummary omits zero optional counters and includes non-zero ones", () => {
  assert.equal(
    formatBackfillSummary({
      scanned_done_receipts: 12,
      newly_archived_count: 5,
      already_archived_count: 7,
      skipped_short_count: 0,
    }),
    "已扫描 12 条：新入库 5 首，已在库 7 首",
  );
  assert.equal(
    formatBackfillSummary({
      scanned_done_receipts: 20,
      newly_archived_count: 4,
      already_archived_count: 10,
      skipped_short_count: 3,
      skipped_removed_count: 2,
      failed_count: 1,
    }),
    "已扫描 20 条：新入库 4 首，已在库 10 首，跳过短曲 3 首，跳过已删 2 首，失败 1 首",
  );
});

test("previewSeekMsForEntry uses chorus anchor for vocals and active start otherwise", () => {
  assert.equal(
    previewSeekMsForEntry({
      vocal_class: "vocal_chinese",
      chorus_entry_ms: 42_000,
      active_start_ms: 1_200,
    }),
    42_000,
  );
  assert.equal(
    previewSeekMsForEntry({
      vocal_class: "vocal_foreign_or_hum",
      chorus_entry_ms: 0,
      active_start_ms: 850,
    }),
    850,
  );
  assert.equal(
    previewSeekMsForEntry({
      vocal_class: "instrumental",
      chorus_entry_ms: 30_000,
      active_start_ms: 600,
    }),
    600,
  );
  assert.equal(
    previewSeekMsForEntry({
      vocal_class: "instrumental",
      chorus_entry_ms: 0,
      active_start_ms: 0,
    }),
    0,
  );
});

test("basenameFromPath handles POSIX, trailing slash, and Windows paths", () => {
  assert.equal(basenameFromPath("/Users/alice/Music/BGM"), "BGM");
  assert.equal(basenameFromPath("/Users/alice/Music/BGM/"), "BGM");
  assert.equal(basenameFromPath("D:\\ShortDrama\\Soundtracks\\Epic"), "Epic");
  assert.equal(basenameFromPath("/"), "/");
});
