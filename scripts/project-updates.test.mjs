import { test } from "node:test";
import assert from "node:assert/strict";
import { alreadyLoaded, analysisMessage, editorTarget, LatestRequest, sameEditor } from "../src/projectUpdates.ts";
import { registeredMediaUrl, registerMediaHandle } from "../src/editorTools.ts";

test("首页封面只用受控媒体句柄，新增与重取句柄后不携带缓存路径", () => {
  const base = "http://127.0.0.1:1234/media";
  const path = "/临时工程 #1/.hm_cache/preview/素材/poster.jpg";
  assert.equal(registeredMediaUrl(base, "", path), "");
  for (const handle of ["a".repeat(32), "b".repeat(32)]) {
    registerMediaHandle(path, handle);
    const url = new URL(registeredMediaUrl(base, "", path));
    assert.equal(url.pathname, "/media/h/" + handle + "/poster.jpg");
    assert.equal(url.searchParams.has("path"), false);
  }
});

test("列表与启动快照乱序返回时只发布最新结果，最新读取失败也不能退回过期列表", async () => {
  const requests = new LatestRequest();
  let items = ["original"];
  async function scan(reply) {
    const current = requests.begin();
    const value = await reply;
    if (current()) items = value;
  }
  const first = Promise.withResolvers();
  const second = Promise.withResolvers();
  const bootstrap = scan(first.promise);
  const refresh = scan(second.promise);
  second.resolve(["new"]);
  await refresh;
  first.resolve(["stale"]);
  await bootstrap;
  assert.deepEqual(items, ["new"]);
  const delayed = Promise.withResolvers();
  const prior = scan(delayed.promise);
  await assert.rejects(scan(Promise.reject(new Error("read error"))));
  delayed.resolve(["old path"]);
  await prior;
  assert.deepEqual(items, ["new"]);
});

test("返修和导出绑定点击时的工程，后续写入使用新回执中的序号", () => {
  const project = {project_id:"same", revision:2, write_seq:7};
  const first = editorTarget(project, "/项目 A");
  project.write_seq++;
  assert.deepEqual(first, {project_id:"same", project_path:"/项目 A", revision:2, write_seq:7});
  assert.equal(editorTarget(project, "/项目 A").write_seq, 8);
  assert.notDeepEqual(first, editorTarget(project, "/项目 B"));
  assert.equal(editorTarget(project, null), null);
  assert.equal(editorTarget(null, "/项目 A"), null);
});

test("工程身份同时核对标识和路径，同路径替换或移动均视作切换", () => {
  const snap = (id,path) => ({project:{project_id:id,revision:1},project_path:path});
  const a = snap("a","one");
  assert.ok(sameEditor(a,snap("a","one")));
  assert.ok(!sameEditor(a,snap("b","one")));
  assert.ok(!sameEditor(a,snap("a","two")));
  assert.ok(!sameEditor(a,{project:null,project_path:null}));
});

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

test("Windows 盘符、UNC 与扩展路径的预览仅通过句柄请求，特殊字符不截断文件名", () => {
  const base = "http://127.0.0.1:4321/media/";
  const roots = [String.raw`D:\剪辑工程`, String.raw`\\server\share`,
    String.raw`\\?\E:\工程`, String.raw`\\?\UNC\server\share`];
  for (const [index, root] of roots.entries()) {
    const leaf = "接触表 #100% & 1.png";
    const path = [root, "移动后", ".hm_cache", "contact_sheets", leaf].join("\\");
    const handle = String(index + 1).repeat(32);
    assert.equal(registeredMediaUrl(base, "", path), "");
    registerMediaHandle(path, handle);
    const url = new URL(registeredMediaUrl(base, "", path));
    assert.equal(decodeURIComponent(url.pathname), "/media/h/" + handle + "/" + leaf);
    assert.equal(url.hash, "");
    assert.equal(url.searchParams.has("path"), false);
  }
});
