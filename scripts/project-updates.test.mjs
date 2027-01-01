import { test } from "node:test";
import assert from "node:assert/strict";
import { alreadyLoaded, analysisMessage } from "../src/projectUpdates.ts";

test("打开工程的回执消除同次通知，不覆盖同一版本的较新批注", () => {
  const update = (seq, revision = 1, id = "a", path = "a.json") => ({
    project_path: path, project: {project_id: id, revision, write_seq: seq},
  });
  assert.ok(alreadyLoaded(update(4), update(4)));
  assert.ok(alreadyLoaded(update(4), update(3)));
  assert.ok(!alreadyLoaded(update(4), update(5)));
  assert.ok(!alreadyLoaded(update(4), update(4, 2)));
  assert.ok(!alreadyLoaded(update(4), update(4, 1, "b")));
  assert.ok(!alreadyLoaded(update(4), update(4, 1, "a", "b.json")));
});

test("只有本次质检和返回的待审草案一致才提示生成成功", () => {
  const draft = {draft_id: "d", status: "pending"};
  const project = {pending_drafts: [draft]};
  assert.throws(() => analysisMessage({project, data: {opened: true}}));
  const data = {analysis: {}, findings: [{}], auto_draft: draft};
  assert.match(analysisMessage({project, data}), /时间轴尚未修改/);
  assert.throws(() => analysisMessage({project:{pending_drafts:[]}, data}));
  assert.match(analysisMessage({project, data:{...data, auto_draft:null}}), /人工复核/);
  assert.match(analysisMessage({project, data:{...data, auto_draft:null,findings:[]}}), /未发现/);
});

test("联合质检分别解释实际响度、配乐源电平、试听和对照规格", async () => {
  const {findingDetail, incompatibleVersions} = await import("../src/projectUpdates.ts");
  const p = {width:512,height:288,fps:25};
  assert.equal(incompatibleVersions(p,{...p,fps:30}),true);
  assert.equal(incompatibleVersions(p,{...p,width:720}),true);
  assert.equal(incompatibleVersions(p,p),false);
  assert.match(findingDetail("technical_passed",{integrated_lufs:-24.25,target_lufs:-16,tolerance_lu:2.5}),/-24\.25.*-16.*2\.5/);
  const music = findingDetail("music_passed",{audible_ms:3500,duration_ms:12000,target_coverage_range:[0.6,0.8],weak_source:1,weak_output:0,detected:false});
  assert.match(music,/3500.*12000.*60%.*源配乐/);
  assert.doesNotMatch(music,/成片对应区间电平不足/);
  assert.match(findingDetail("audition_receipt",0),/0 ms/);
  assert.equal(findingDetail("technical_passed",false),"");
});
