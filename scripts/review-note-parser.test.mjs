import { test } from "node:test";
import assert from "node:assert/strict";
import { parseExecutableReviewNote } from "../src/reviewNoteParser.ts";

const CTX = { startMs: 0, endMs: 0, durationMs: 60_000 };

test("parses Chinese BGM gain, mute, and shift commands deterministically", () => {
  const g1 = parseExecutableReviewNote("00:05-00:12 配乐降低三分贝", CTX);
  assert.equal(g1.ok, true);
  if (g1.ok) {
    assert.deepEqual(g1.action, {
      kind: "bgm_gain_db",
      startMs: 5000,
      endMs: 12000,
      deltaDb: -3,
    });
  }

  const g2 = parseExecutableReviewNote("BGM小一点", { startMs: 2000, endMs: 8000, durationMs: 60_000 });
  assert.equal(g2.ok, true);
  if (g2.ok) {
    assert.deepEqual(g2.action, {
      kind: "bgm_gain_db",
      startMs: 2000,
      endMs: 8000,
      deltaDb: -2,
    });
  }

  const g3 = parseExecutableReviewNote("背景音乐提高 2.5 dB", CTX);
  assert.equal(g3.ok, true);
  if (g3.ok) {
    assert.equal(g3.action.kind, "bgm_gain_db");
    assert.equal(g3.action.kind === "bgm_gain_db" ? g3.action.deltaDb : 0, 2.5);
  }

  const m1 = parseExecutableReviewNote("片尾5秒配乐静音", CTX);
  assert.equal(m1.ok, true);
  if (m1.ok) {
    assert.deepEqual(m1.action, {
      kind: "bgm_mute_range",
      startMs: 55_000,
      endMs: 60_000,
    });
  }

  const s1 = parseExecutableReviewNote("配乐提前半秒", { startMs: 10_000, endMs: 20_000, durationMs: 60_000 });
  assert.equal(s1.ok, true);
  if (s1.ok) {
    assert.deepEqual(s1.action, {
      kind: "bgm_shift_ms",
      startMs: 10_000,
      endMs: 20_000,
      deltaMs: -500,
    });
  }
});

test("rejects negations, questions, non-music targets, and ambiguous instructions safely", () => {
  const cases = [
    "配乐不要降低 3 dB",
    "这段配乐保持原样",
    "要不要把配乐静音？",
    "如果情绪不对就降低音乐",
    "字幕错别字修正",
    "人声提前 0.5 秒",
    "这句结尾空拍太长，收紧 0.3s",
    "配乐降低 3 dB，同时音效加一点",
    "这里感觉情绪不够炸裂",
    "00:50-01:20 配乐静音",
    "配乐降低 30 dB",
  ];
  for (const text of cases) {
    const res = parseExecutableReviewNote(text, CTX);
    assert.equal(res.ok, false, `expected reject for: ${text}`);
  }
});
