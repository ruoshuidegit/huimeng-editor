interface Version {
  project_id: string;
  revision: number;
  write_seq?: number;
}

interface Snapshot {
  project: Version | null;
  project_path: string | null;
}

// 列表加载、启动快照和用户刷新共享顺序；较晚完成的旧请求不能覆盖新结果。
export class LatestRequest {
  private seq = 0;
  begin() {
    const seq = ++this.seq;
    return () => seq === this.seq;
  }
}

export function editorTarget(project: Version | null, path: string | null) {
  if (!project || !path) return null;
  return {project_id: project.project_id, project_path: path, revision: project.revision, write_seq: project.write_seq ?? 0};
}

export function sameEditor(a: Snapshot, b: Snapshot): boolean {
  return a.project_path === b.project_path && a.project?.project_id === b.project?.project_id;
}

// 同一写入会先后通过桌面事件和命令回执到达。批注和草案可能只推进 write_seq。
export function alreadyLoaded(active: Snapshot, incoming: Snapshot): boolean {
  if (!active.project || !incoming.project || !active.project_path ||
      active.project_path !== incoming.project_path || active.project.project_id !== incoming.project.project_id) return false;
  return active.project.revision >= incoming.project.revision &&
    (active.project.write_seq ?? 0) >= (incoming.project.write_seq ?? 0);
}

export function analysisMessage(result: {
  project: { pending_drafts: {draft_id: string; status: string}[] };
  data: Record<string, unknown>;
}): string {
  const draft = result.data.auto_draft as { draft_id?: string } | undefined;
  if (!result.data.analysis || !Array.isArray(result.data.findings)) {
    throw new Error("未取得完整的粗剪质检结果，请重新分析。");
  }
  if (draft) {
    if (!result.project.pending_drafts.some(d => d.draft_id === draft.draft_id && d.status === "pending")) {
      throw new Error("未找到本次粗剪草案，请重新打开工程核对。");
    }
    return "已生成去废草案，请在「AI 协同」预览并采纳。时间轴尚未修改。";
  }
  return result.data.findings.length
    ? "已完成质检，疑点需人工复核，已保留原片。"
    : "已完成质检，未发现需要去除的片段。";
}

type ExportFormat = {fps?:number; width:number; height:number};

export function incompatibleVersions(a?: ExportFormat, b?: ExportFormat): boolean {
  if (!a || !b) return false;
  return a.width !== b.width || a.height !== b.height ||
    (!!a.fps && !!b.fps && Math.abs(a.fps - b.fps) > 0.001);
}

// 仅解释已有检查结果，界面不重新计算签收结论。
export function findingDetail(code:string, evidence:unknown): string {
  if (code === "quiet_hf_hiss" && typeof evidence === "number") return "P10 " + evidence + " dBFS";
  if (code === "audition_receipt" && typeof evidence === "number") return "本版已试听 " + evidence + " ms";
  if (!evidence || typeof evidence !== "object") return "";
  const e = evidence as Record<string, unknown>;
  if (code === "missing_regression") {
    if (e.incompatible_format === true) return "封存规格不一致（" + e.before_fps + " → " + e.after_fps + " fps），需同规格核对";
    return e.requires_audio ? "须同时核对画面和声音" : "须核对画面";
  }
  if (code === "technical_passed") {
    const lines:string[] = [];
    if (typeof e.integrated_lufs === "number" && typeof e.target_lufs === "number") {
      lines.push("响度 " + e.integrated_lufs + " LUFS，目标 " + e.target_lufs + " ± " + e.tolerance_lu + " LU");
    } else if (e.loudness_passed === false) lines.push("缺少有效响度读数");
    if (e.actual_duration_ms !== e.expected_duration_ms && typeof e.actual_duration_ms === "number") {
      lines.push("实测时长 " + e.actual_duration_ms + " ms，预期 " + e.expected_duration_ms + " ms");
    }
    return lines.join("。");
  }
  if (code === "music_passed") {
    const lines:string[] = [];
    if (typeof e.audible_ms === "number" && typeof e.duration_ms === "number" && Array.isArray(e.target_coverage_range)) {
      lines.push("达标 " + e.audible_ms + " / " + e.duration_ms + " ms，目标覆盖 " +
        e.target_coverage_range.map(x => Math.round(x * 100) + "%").join("–"));
    }
    if (e.has_audio === false) lines.push("未检出成片音轨");
    if (Number(e.weak_source) > 0) lines.push("源配乐电平不足或无法解码");
    if (Number(e.weak_output) > 0) lines.push("成片对应区间电平不足");
    if (Number(e.weak_gain) > 0) lines.push("配乐增益过低");
    if (e.detected === false) lines.push("成片配乐检出未通过");
    return lines.join("。");
  }
  return "";
}
