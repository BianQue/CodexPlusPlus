import type { CommandResult } from "./app-types";

export type EvidenceRequest = {
  range: { startMs: number; endMs: number };
  providerId?: string;
};

export type EvidenceSummary = {
  recordCount: number;
  firstTsMs: number | null;
  lastTsMs: number | null;
  earliestAvailableTsMs: number | null;
  truncated: boolean;
};

export type EvidencePreview = { request: EvidenceRequest; summary: EvidenceSummary };
type EvidenceResult = CommandResult<EvidenceSummary>;
export type EvidenceInvoke = (command: string, args: EvidenceRequest & { path?: string }) => Promise<EvidenceResult>;

function evidenceSummary(result: EvidenceResult): EvidenceSummary {
  const { status, message, ...summary } = result;
  if (status !== "ok") throw new Error(message);
  return summary;
}

export async function previewEvidence(invoke: EvidenceInvoke, request: EvidenceRequest): Promise<EvidencePreview> {
  return { request, summary: evidenceSummary(await invoke("preview_multi_agent_evidence", request)) };
}

export function evidenceLocalDateTime(timestampMs: number): string {
  const date = new Date(timestampMs);
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())}T${pad(date.getHours())}:${pad(date.getMinutes())}:${pad(date.getSeconds())}`;
}

export async function saveEvidence(
  invoke: EvidenceInvoke,
  saveDialog: (options: { title: string; defaultPath: string; filters: Array<{ name: string; extensions: string[] }> }) => Promise<string | null>,
  title: string,
  preview: EvidencePreview,
  nowMs = Date.now(),
): Promise<EvidenceSummary | null> {
  if (!preview.summary.recordCount) return null;
  const path = await saveDialog({
    title,
    defaultPath: `multi-agent-evidence-${evidenceLocalDateTime(nowMs).slice(0, 10)}.jsonl`,
    filters: [{ name: "JSONL", extensions: ["jsonl"] }],
  });
  if (!path) return null;
  return evidenceSummary(await invoke("export_multi_agent_evidence", { ...preview.request, path }));
}

export function evidenceProvider(
  filter: { id: string; unknown?: boolean } | null,
  pool: ReadonlyArray<{ id: string; name: string }> | undefined,
) {
  if (!filter?.id || filter.unknown) return undefined;
  return pool?.find((provider) => provider.id === filter.id);
}

function parseLocalTime(value: string): number {
  const timestampMs = new Date(value).getTime();
  if (!Number.isFinite(timestampMs)) return NaN;
  // Date 会把不存在的本地日期或夏令时跳过的时间向后推。
  const canonical = value.length === 16 ? `${value}:00` : value;
  return evidenceLocalDateTime(timestampMs) === canonical ? timestampMs : NaN;
}

export function evidenceRequest(start: string, end: string, provider?: { id: string }): EvidenceRequest | null {
  const startMs = parseLocalTime(start);
  const endMs = parseLocalTime(end);
  if (!(startMs >= 0 && startMs < endMs)) return null;
  return provider ? { range: { startMs, endMs }, providerId: provider.id } : { range: { startMs, endMs } };
}
