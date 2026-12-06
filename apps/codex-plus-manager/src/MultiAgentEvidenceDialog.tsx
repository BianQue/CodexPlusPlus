import { invoke } from "@tauri-apps/api/core";
import { save as saveDialog } from "@tauri-apps/plugin-dialog";
import { X } from "lucide-react";
import { useId, useState } from "react";
import { createPortal } from "react-dom";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { errorText } from "@/lib/utils";
import { getLanguage, t, tf } from "./i18n";
import { evidenceLocalDateTime, evidenceRequest, previewEvidence, saveEvidence, type EvidencePreview } from "./multi-agent-evidence";
import { useModalShell } from "./use-modal-shell";

type EvidenceAction =
  | { kind: "idle" | "previewing" }
  | { kind: "previewed" | "saving"; preview: EvidencePreview }
  | { kind: "saved"; recordCount: number };

function evidenceTime(timestampMs: number | null): string {
  return timestampMs === null ? t("无") : new Date(timestampMs).toLocaleString(getLanguage() === "en" ? "en-US" : "zh-CN");
}

export function MultiAgentEvidenceDialog({ startMs, endMs, provider, onClose }: {
  startMs: number;
  endMs: number;
  provider?: { id: string; name: string };
  onClose: () => void;
}) {
  const titleId = useId();
  const [start, setStart] = useState(() => evidenceLocalDateTime(startMs));
  const [end, setEnd] = useState(() => evidenceLocalDateTime(endMs));
  const [action, setAction] = useState<EvidenceAction>({ kind: "idle" });
  const [error, setError] = useState("");
  const busy = action.kind === "previewing" || action.kind === "saving";
  const preview = "preview" in action ? action.preview : null;
  const summary = preview?.summary;
  const request = evidenceRequest(start, end, provider);
  const title = t("导出 Multi-Agent 实验证据");
  const { backdropProps, dialogProps, requestClose } = useModalShell<HTMLDivElement>({
    labelledBy: titleId,
    onClose: () => { if (!busy) onClose(); },
  });

  const edit = (set: (value: string) => void, value: string) => {
    set(value);
    setError("");
    setAction({ kind: "idle" });
  };

  const loadPreview = async () => {
    if (busy || !request) return;
    setError("");
    setAction({ kind: "previewing" });
    try {
      setAction({ kind: "previewed", preview: await previewEvidence(invoke, request) });
    } catch (cause) {
      setError(errorText(cause) || "预览实验证据失败。");
      setAction({ kind: "idle" });
    }
  };

  const save = async () => {
    if (action.kind !== "previewed" || !action.preview.summary.recordCount) return;
    setError("");
    setAction({ kind: "saving", preview: action.preview });
    try {
      const result = await saveEvidence(invoke, saveDialog, title, action.preview);
      setAction(result ? { kind: "saved", recordCount: result.recordCount } : action);
    } catch (cause) {
      setError(errorText(cause) || "保存实验证据失败。");
      setAction(action);
    }
  };

  return createPortal(
    <div className="gw-modal-backdrop gw-portal" {...backdropProps}>
      <div className="gw-modal" {...dialogProps}>
        <header>
          <strong id={titleId}>{title}</strong>
          <button aria-label={t("取消")} className="gw-icon-button" disabled={busy} onClick={requestClose} type="button"><X className="h-4 w-4" /></button>
        </header>
        <div className="gw-modal-body">
          <p className="field-hint">{t("选择本地时间范围。证据只保存到本机，不会自动上传或分享。")}</p>
          <div className="grid gap-3 sm:grid-cols-2">
            <label className="gw-field">
              <span>{t("起始时间")}</span>
              <Input data-autofocus disabled={busy} onChange={(event) => edit(setStart, event.currentTarget.value)} step={1} type="datetime-local" value={start} />
            </label>
            <label className="gw-field">
              <span>{t("截止时间")}</span>
              <Input disabled={busy} onChange={(event) => edit(setEnd, event.currentTarget.value)} step={1} type="datetime-local" value={end} />
            </label>
          </div>
          <p className="field-hint">{tf("供应商：{0}", [provider?.name ?? t("全部供应商")])}</p>
          {!request ? <p className="field-hint" role="status">{t("请输入有效时间，且起始时间必须早于截止时间。")}</p> : null}
          {error ? <p className="gw-error break-words" role="alert">{t(error)}</p> : null}
          <div aria-live="polite">
            {summary ? (
              <>
                <dl className="grid grid-cols-[auto_1fr] gap-x-4 gap-y-2 text-sm">
                  <dt className="text-muted-foreground">{t("记录条数")}</dt><dd>{summary.recordCount}</dd>
                  <dt className="text-muted-foreground">{t("实际记录范围")}</dt>
                  <dd>{summary.firstTsMs === null || summary.lastTsMs === null ? t("无") : tf("{0} 至 {1}", [evidenceTime(summary.firstTsMs), evidenceTime(summary.lastTsMs)])}</dd>
                  <dt className="text-muted-foreground">{t("最早可用记录")}</dt><dd>{evidenceTime(summary.earliestAvailableTsMs)}</dd>
                  <dt className="text-muted-foreground">{t("截断状态")}</dt><dd>{summary.truncated ? t("已截断") : t("未截断")}</dd>
                </dl>
                {summary.truncated ? <p className="field-hint mt-2">{t("导出可能不包含所选时间范围内的全部记录。")}</p> : null}
                {summary.recordCount === 0 ? <p className="field-hint mt-2">{t("这个时间范围内没有记录。")}</p> : null}
              </>
            ) : null}
            {action.kind === "saved" ? <p>{tf("已将 {0} 条实验证据保存到本机。", [action.recordCount])}</p> : null}
          </div>
        </div>
        <footer className="justify-end">
          <Button disabled={busy} onClick={requestClose} size="sm" type="button" variant="ghost">{action.kind === "saved" ? t("完成") : t("取消")}</Button>
          <Button disabled={busy || !request} onClick={() => void loadPreview()} size="sm" type="button" variant="outline">{action.kind === "previewing" ? t("正在预览…") : t("预览")}</Button>
          <Button disabled={busy || !summary?.recordCount} onClick={() => void save()} size="sm" type="button">{action.kind === "saving" ? t("正在保存…") : t("保存")}</Button>
        </footer>
      </div>
    </div>,
    document.body,
  );
}
