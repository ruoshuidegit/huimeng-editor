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

import { framePoint, frameProjectTime, projectFrameTime, overlayMove } from "../src/reviewNoteParser.ts";

test("按封存后画布定位，外部黑边不可标注，旋转和镜像不重复应用", () => {
  for (const [w,h] of [[1920,1080],[1080,1920]]) {
    const scale = 600 / Math.max(w,h);
    for (const mirror of [true,false]) {
      const x = mirror ? 1-0.1823 : 0.1823;
      const y = 0.78532;
      const pt = framePoint(300+(x-0.5)*w*scale,300+(y-0.5)*h*scale,600,600,w,h);
      assert.ok(Math.abs(pt.x/10000-x)*w*scale < 1);
      assert.ok(Math.abs(pt.y/10000-y)*h*scale < 1);
      assert.equal(framePoint(1,1,600,600,w,h),null);
    }
  }
});

test("明确选择包装才能生成移动草案", () => {
  assert.equal(overlayMove("人物卡移至右上角","c").anchor,"upper_right");
  for (const s of ["不要移到左上角","移到左上或右下","移到左上角吗","把原片文字移到左上角"])
    assert.equal(overlayMove(s,"c"),null);
  assert.equal(overlayMove("移到左上",null),null);
});

test("框选按封存黑场还原工程时间，否定和歧义不生成草案", () => {
  const jumps = [[2000,400],[3000,200]];
  for (const time of [0,1999,2000,2999,3000,3200,4500]) {
    assert.equal(frameProjectTime(projectFrameTime(time,jumps),jumps),time);
  }
  assert.equal(projectFrameTime(2600,jumps),3000);
  assert.equal(frameProjectTime(1999,jumps),1999);
  assert.equal(frameProjectTime(2000,jumps),null);
  assert.equal(frameProjectTime(2399,jumps),null);
  assert.equal(frameProjectTime(2400,jumps),2000);
  assert.equal(frameProjectTime(3400,jumps),null);
  assert.equal(frameProjectTime(3600,jumps),3000);
  assert.equal(overlayMove("避让字幕，移至右上角","c").anchor,"upper_right");
  for (const t of ["请勿移至右上","右下角的人物卡移到别处","不移到左上","怎么移到右下","移到左上还是放到左上"]) {
    assert.equal(overlayMove(t,"c"),null);
  }
});

test("局部配乐批注保留原有斜坡和相邻关键帧", async () => {
  const {reviewGain, diffSummary} = await import("../src/reviewNoteParser.ts");
  const before = [{time_ms:0,level:0.2},{time_ms:1000,level:0.6}];
  const after = reviewGain(before,1000,200,500,0.5);
  assert.deepEqual(after.map(q=>q.time_ms),[0,140,200,500,560,1000]);
  assert.deepEqual(after.map(q=>Math.round(q.level*1000)),[200,256,140,200,424,600]);
  assert.equal(before.length,2);
  assert.match(diffSummary({status:"failed",issues:[{kind:"undeclared_audio_change",start_ms:40,end_ms:50}]}),/未通过.*声音变化.*40–50/);
});

test("返修跳转优先定位明确的配乐区间，框选批注仍使用封存帧", async () => {
  const {reviewNoteTime} = await import("../src/reviewNoteParser.ts");
  const note = {start_ms:0,end_ms:0,comment:"00:07-00:09 配乐降低三分贝"};
  assert.equal(reviewNoteTime(note,12000),7000);
  assert.equal(reviewNoteTime({...note,region:{frame_ms:1600}},12000),1600);
  assert.equal(reviewNoteTime({...note,start_ms:1300,comment:"检查人物卡"},12000),1300);
});
