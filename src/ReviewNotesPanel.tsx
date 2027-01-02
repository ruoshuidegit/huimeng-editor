import type { ProjectFile } from "./LocalEditor";
import { ReviewThumbnail, type Box } from "./ReviewWorkspace";
import { useMemo, useState } from "react";
import { parseExecutableReviewNote, reviewNoteTime, type ExecutableReviewAction } from "./reviewNoteParser";

export interface ReviewNote {
  region?: { rect: Box; frame_ms: number; version_id: string; crop_id: string };
  update_seq?: number;
  verification?: string;
  note_id: string;
  created_revision: number;
  target_type: "range" | "clip" | "subtitle" | "score_cue" | "marker" | string;
  target_id?: string | null;
  start_ms: number;
  end_ms: number;
  category: "pacing" | "cut" | "subtitle" | "audio" | "music" | "visual" | "other" | string;
  comment: string;
  status: "open" | "addressed" | "dismissed" | string;
  author: string;
  resolved_by_draft_id?: string | null;
  created_at: string;
  updated_at: string;
}

interface ReviewNotesPanelProps {
  project: ProjectFile;
  onRegion: (note: ReviewNote) => void;
  notes: ReviewNote[];
  playheadMs: number;
  totalDurationMs?: number;
  defaultRange?: { startMs: number; endMs: number } | null;
  defaultTarget?: { type: string; id: string } | null;
  quickOpen: boolean;
  onCloseQuick: () => void;
  onJumpMs: (ms: number) => void;
  onAddNote: (payload: {
    startMs: number;
    endMs: number;
    targetType: string;
    targetId: string | null;
    category: string;
    comment: string;
  }) => Promise<boolean>;
  onResolveNote: (noteId: string, status: "open" | "addressed" | "dismissed") => Promise<void>;
  onApplyExecutableNotes?: (
    items: Array<{ note: ReviewNote; action: ExecutableReviewAction }>,
  ) => Promise<void>;
  onCopyPendingSummary: (text: string) => void;
  onSendToAi?: (openNotes: ReviewNote[]) => void;
}

const STATUS_LABELS: Record<string, string> = {
  open: "待处理",
  addressed: "已处理",
  dismissed: "已忽略",
};

const CATEGORY_LABELS: Record<string, string> = {
  pacing: "节奏",
  cut: "切点",
  subtitle: "字幕",
  audio: "声音",
  music: "配乐",
  visual: "画面",
  other: "其他",
};

function fmtMs(ms: number): string {
  const sec = Math.floor(ms / 1000);
  const m = Math.floor(sec / 60);
  const s = sec % 60;
  const rem = Math.floor(ms % 1000);
  return `${String(m).padStart(2, "0")}:${String(s).padStart(2, "0")}.${String(rem).padStart(3, "0")}`;
}

export function ReviewNotesPanel({
  project, onRegion,
  notes,
  playheadMs,
  totalDurationMs = 0,
  defaultRange,
  defaultTarget,
  quickOpen,
  onCloseQuick,
  onJumpMs,
  onAddNote,
  onResolveNote,
  onApplyExecutableNotes,
  onCopyPendingSummary,
  onSendToAi,
}: ReviewNotesPanelProps) {
  const [filter, setFilter] = useState<"open" | "addressed" | "dismissed" | "all">("open");
  const [comment, setComment] = useState("");
  const [category, setCategory] = useState("cut");
  const [submitting, setSubmitting] = useState(false);

  const visibleNotes = useMemo(
    () => (filter === "all" ? notes : notes.filter((n) => n.status === filter)),
    [notes, filter],
  );
  const openNotes = useMemo(() => notes.filter((n) => n.status === "open"), [notes]);
  const parsedById = useMemo(() => {
    const map = new Map<string, ReturnType<typeof parseExecutableReviewNote>>();
    for (const n of notes) {
      // 封存帧使用成片时钟，不能把黑场或旧版本中的时间直接当作当前配乐位置。
      if (n.region) continue;
      map.set(
        n.note_id,
        parseExecutableReviewNote(n.comment, {
          startMs: n.start_ms,
          endMs: n.end_ms,
          durationMs: totalDurationMs,
        }),
      );
    }
    return map;
  }, [notes, totalDurationMs]);
  const executableOpen = useMemo(() => {
    const list: Array<{ note: ReviewNote; action: ExecutableReviewAction }> = [];
    for (const n of openNotes) {
      const parsed = parsedById.get(n.note_id);
      if (parsed?.ok) list.push({ note: n, action: parsed.action });
    }
    return list;
  }, [openNotes, parsedById]);

  const handleSubmit = async () => {
    const clean = comment.trim();
    if (!clean || submitting) return;
    setSubmitting(true);
    try {
      const startMs = defaultRange ? defaultRange.startMs : Math.max(0, Math.round(playheadMs));
      const cue = defaultTarget?.type === "subtitle" ? project.subtitles.find(v=>v.cue_id===defaultTarget.id) : undefined;
      const endMs = defaultRange ? Math.max(startMs, defaultRange.endMs)
        : cue && startMs === cue.start_ms ? cue.end_ms : startMs;
      const parsed = parseExecutableReviewNote(clean,{startMs,endMs,durationMs:totalDurationMs});
      const range = parsed.ok && (parsed.action.startMs > 0 || parsed.action.endMs < totalDurationMs)
        ? parsed.action : {startMs,endMs};
      const saved = await onAddNote({
        startMs:range.startMs,
        endMs:range.endMs,
        targetType: defaultTarget?.type || "range",
        targetId: defaultTarget?.id || null,
        category,
        comment: clean,
      });
      if (saved) {
        setComment("");
        onCloseQuick();
      }
    } finally {
      setSubmitting(false);
    }
  };

  const handleCopy = () => {
    const ids = openNotes.map((n) => n.note_id).join(", ");
    onCopyPendingSummary(
      `请使用 huimeng edit review list --status open 读取以下未处理批注并按 ID 提交返修草案：note_ids=[${ids}]`,
    );
  };

  if (!quickOpen && notes.length === 0) {
    return null;
  }

  return (
    <section aria-label="审片批注" className="hm-review-notes">
      <div className="hm-review-notes__head">
        <strong>审片批注（{openNotes.length} 待处理）</strong>
        <div className="hm-review-notes__controls">
          {onApplyExecutableNotes && executableOpen.length > 0 && (
            <button
              type="button"
              className="hm-btn hm-btn-sm hm-btn-primary"
              onClick={() => void onApplyExecutableNotes(executableOpen)}
            >
              ⚡ 应用可执行配乐意见（{executableOpen.length}）
            </button>
          )}
          {onSendToAi && (
            <button
              type="button"
              className="hm-btn hm-btn-sm hm-btn-primary"
              disabled={!openNotes.length}
              onClick={() => onSendToAi(openNotes)}
            >
              复制返修说明（不含图片）
            </button>
          )}
          <button type="button" className="hm-btn hm-btn-sm" disabled={!openNotes.length} onClick={handleCopy}>
            复制待改清单
          </button>
          <select
            aria-label="筛选批注状态"
            className="hm-review-notes__select"
            value={filter}
            onChange={(e) => setFilter(e.target.value as typeof filter)}
          >
            <option value="open">待处理</option>
            <option value="addressed">已处理</option>
            <option value="dismissed">已忽略</option>
            <option value="all">全部</option>
          </select>
        </div>
      </div>

      {quickOpen && (
        <div className="hm-review-note-editor">
          <div className="hm-review-note-editor__meta">
            <span>
              打标位置：{fmtMs(defaultRange ? defaultRange.startMs : playheadMs)}
              {defaultRange && defaultRange.endMs > defaultRange.startMs ? ` - ${fmtMs(defaultRange.endMs)}` : ""}
            </span>
            <select
              aria-label="批注分类"
              className="hm-review-notes__select"
              value={category}
              onChange={(e) => setCategory(e.target.value)}
            >
              {Object.entries(CATEGORY_LABELS).map(([k, v]) => (
                <option key={k} value={k}>
                  {v}
                </option>
              ))}
            </select>
          </div>
          <input
            type="text"
            className="hm-review-note-editor__input"
            autoFocus
            maxLength={500}
            value={comment}
            placeholder="输入修改意见，回车提交（例如：这句结尾空拍太长，收紧 0.3s）"
            onChange={(e) => setComment(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter") {
                e.preventDefault();
                void handleSubmit();
              } else if (e.key === "Escape") {
                e.preventDefault();
                onCloseQuick();
              }
            }}
          />
          <div className="hm-review-note-editor__actions">
            <button type="button" className="hm-btn hm-btn-sm" onClick={onCloseQuick}>
              取消
            </button>
            <button
              type="button"
              className="hm-btn hm-btn-sm hm-btn-primary"
              disabled={!comment.trim() || submitting}
              onClick={() => void handleSubmit()}
            >
              保存批注
            </button>
          </div>
        </div>
      )}

      {visibleNotes.length > 0 && (
        <ul className="hm-review-notes__list">
          {visibleNotes.map((n) => (
            <li key={n.note_id} className="hm-review-note-item">
              <div className="hm-review-note-item__head">
                {n.region && <ReviewThumbnail project={project} note={n} onJump={() => onRegion(n)} />}
                <button
                  type="button"
                  className="hm-review-note-jump"
                  onClick={() => n.region ? onRegion(n) : onJumpMs(reviewNoteTime(n,totalDurationMs))}
                >
                  {n.target_id && <small>{n.target_id} · </small>}
                  {fmtMs(reviewNoteTime(n,totalDurationMs))} · {CATEGORY_LABELS[n.category] || n.category}
                </button>
                <span className={`hm-review-note-status${n.status === "open" ? " is-open" : ""}`}>
                  {STATUS_LABELS[n.status] || n.status}
                </span>
              </div>
              <div className="hm-review-note-comment">{n.comment}</div>
              {n.status === "open" && parsedById.get(n.note_id)?.ok && (
                <div className="hm-review-note-exec">
                  可执行 · {(parsedById.get(n.note_id) as { ok: true; summary: string }).summary}
                </div>
              )}
              <div className="hm-review-note-actions">
                {n.status === "addressed" && <button type="button" className="hm-btn hm-btn-sm"
                  onClick={() => onRegion(n)}>查看封存版并复核</button>}
                {n.status === "open" ? (
                  <>
                    {onApplyExecutableNotes && parsedById.get(n.note_id)?.ok && (
                      <button
                        type="button"
                        className="hm-btn hm-btn-sm hm-btn-primary"
                        onClick={() => {
                          const p = parsedById.get(n.note_id);
                          if (p?.ok) void onApplyExecutableNotes([{ note: n, action: p.action }]);
                        }}
                      >
                        ⚡ 秒级应用
                      </button>
                    )}
                    <button type="button" className="hm-btn hm-btn-sm" onClick={() => void onResolveNote(n.note_id, "addressed")}>
                      标为已处理
                    </button>
                    <button type="button" className="hm-btn hm-btn-sm" onClick={() => void onResolveNote(n.note_id, "dismissed")}>
                      忽略
                    </button>
                  </>
                ) : (
                  <button type="button" className="hm-btn hm-btn-sm" onClick={() => void onResolveNote(n.note_id, "open")}>
                    重新打开
                  </button>
                )}
              </div>
            </li>
          ))}
        </ul>
      )}
    </section>
  );
}
