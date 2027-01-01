export interface LiveJobState {
  job_id: string;
  label: string;
  stage: string;
  progress_pct: number;
  owner_pid: number;
  started_at: string;
  heartbeat_at: string;
  stale: boolean;
}

export interface LiveVersionEntry {
  version_id: string;
  label: string;
  revision: number;
  kind: string;
  created_at: string;
  preview_path?: string | null;
}

export interface LiveFocusHint {
  start_ms: number;
  end_ms: number;
  note_id?: string | null;
}

export interface LivePointer {
  schema_version: number;
  pointer_id: string;
  project_path: string;
  project_id: string;
  active_revision: number;
  delivery_artifact_id?: string | null;
  phase: "preparing" | "review_ready" | "finalized";
  audit_status: "auditing" | "passed" | "issues_found";
  current_job?: LiveJobState | null;
  versions: LiveVersionEntry[];
  focus_hint?: LiveFocusHint | null;
  updated_at: string;
}

interface LiveProgressBarProps {
  pointer: LivePointer | null;
  hasPendingExternalUpdate: boolean;
  pendingRevision?: number | null;
  selectedVersionId?: string | null;
  onSelectVersion?: (entry: LiveVersionEntry) => void;
  onApplyPendingUpdate: () => void;
  onDismissPendingUpdate: () => void;
  onClearStaleJob: () => void;
  onJumpFocusHint?: (ms: number) => void;
}

const PHASE_LABEL: Record<LivePointer["phase"], string> = {
  preparing: "T0 准备中",
  review_ready: "T1 可审片",
  finalized: "T2 成片已签收",
};

const AUDIT_LABEL: Record<LivePointer["audit_status"], string> = {
  auditing: "待完成核验",
  passed: "联合质检通过",
  issues_found: "发现待查项",
};

export function LiveProgressBar({
  pointer,
  hasPendingExternalUpdate,
  pendingRevision,
  selectedVersionId,
  onSelectVersion,
  onApplyPendingUpdate,
  onDismissPendingUpdate,
  onClearStaleJob,
  onJumpFocusHint,
}: LiveProgressBarProps) {
  const job = pointer?.current_job ?? null;
  if (!hasPendingExternalUpdate && !job && !pointer) {
    return null;
  }
  return (
    <div
      role="status"
      aria-live="polite"
      className="hm-live-bar"
    >
      {pointer && (
        <span className="hm-live-bar__phase">
          {PHASE_LABEL[pointer.phase]} · {AUDIT_LABEL[pointer.audit_status]} · rev {pointer.active_revision}
        </span>
      )}
      {job && (
        <span className="hm-live-bar__job">
          <span className={`hm-live-bar__job-label${job.stale ? " is-stale" : ""}`}>
            {job.stale ? "后台任务已中断" : `${job.label} (${job.progress_pct}%)`}
          </span>
          {job.stale && (
            <button type="button" className="hm-btn hm-btn-sm" onClick={onClearStaleJob}>
              清除状态
            </button>
          )}
        </span>
      )}
      {pointer?.focus_hint && onJumpFocusHint && (
        <button
          type="button"
          className="hm-btn hm-btn-sm"
          onClick={() => onJumpFocusHint(pointer.focus_hint!.start_ms)}
        >
          定位变更点
        </button>
      )}
      {pointer?.versions && pointer.versions.length > 0 && onSelectVersion && (
        <select
          aria-label="版本切换"
          className="hm-live-bar__select"
          value={selectedVersionId ?? pointer.versions[pointer.versions.length - 1].version_id}
          onChange={(e) => {
            const hit = pointer.versions.find((v) => v.version_id === e.target.value);
            if (hit) onSelectVersion(hit);
          }}
        >
          {pointer.versions.map((v) => (
            <option key={v.version_id} value={v.version_id}>
              {`${v.label} · rev ${v.revision}${v.preview_path ? " · 可预览" : ""}`}
            </option>
          ))}
        </select>
      )}
      {hasPendingExternalUpdate && (
        <span className="hm-live-bar__pending">
          <span className="hm-live-bar__pending-label">
            外部变更已就绪{pendingRevision ? `（rev ${pendingRevision}）` : ""}
          </span>
          <button type="button" className="hm-btn hm-btn-sm hm-btn-primary" onClick={onApplyPendingUpdate}>
            立即刷新
          </button>
          <button type="button" className="hm-btn hm-btn-sm" onClick={onDismissPendingUpdate}>
            稍后
          </button>
        </span>
      )}
    </div>
  );
}
