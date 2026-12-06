/** 「测试供应商」里的父子往返验证：后端结果的类型、结论与建议的文案、弹窗里这一节的状态机。
 *
 * 这里不直接翻译（便于 node 测试）：文案以「中文原文 + 参数」返回，界面用 `t` / `tf` 显示。
 * 验证只给建议，不改任何设置。 */

export type ProbeMode = "native" | "rewrite" | "v1";
export type AttemptVerdict = "pass" | "native_fail" | "unknown";
export type RoundtripVerdict = "pass_native" | "pass_rewrite" | "pass_v1" | "native_fail" | "unknown";
export type FingerprintPart = "endpoint" | "credential" | "cli_version";

/** 与 Rust 的 `Reason` 一一对应（`code` 区分）。 */
export type RoundtripReason =
  | { code: "round_trip" }
  | { code: "agent_message_rejected" }
  | { code: "upstream_http"; status: number }
  | { code: "inherited_history" }
  | { code: "child_missed_task" }
  | { code: "timeout" }
  | { code: "timeout_after_return" }
  | { code: "no_spawn" }
  | { code: "spawn_failed" }
  | { code: "parent_did_not_wait" }
  | { code: "return_lost" }
  | { code: "launch_failed"; message: string }
  | { code: "inconclusive" };

export type AttemptOutcome = {
  mode: ProbeMode;
  verdict: AttemptVerdict;
  reason: RoundtripReason;
  elapsedMs: number;
  evidence: {
    spawnEdges: number;
    spawnCalls: number;
    childrenCompleted: number;
    childEchoed: boolean;
    returnedToParent: boolean;
    parentEchoed: boolean;
    gatewayStatuses: number[];
    clientError?: string;
  };
};

export type RoundtripRecord = {
  providerId: string;
  model: string;
  fingerprint: { endpoint: string; keyId: string; keyDigest: string; cliVersion: string };
  verdict: RoundtripVerdict;
  mode: ProbeMode | null;
  tsMs: number;
  details: { attempts: AttemptOutcome[] };
};

export type RoundtripLookup = { record: RoundtripRecord; changed: FingerprintPart[]; autoCompatApplied?: boolean };

/** `multi-agent-roundtrip-progress` 事件。`run` 是后端给这次验证的序号。 */
export type RoundtripProgress = { run: number } & (
  | { phase: "started"; mode: ProbeMode }
  | { phase: "slow"; mode: ProbeMode; elapsedMs: number }
  | { phase: "finished"; attempt: AttemptOutcome }
);

/** `run_multi_agent_roundtrip` 的返回。 */
export type RoundtripResponse = { status: string; message: string; run: number; record: RoundtripRecord | null };
/** `load_multi_agent_roundtrip_results` 的返回。 */
export type RoundtripResultsResponse = { status: string; message: string; results: RoundtripLookup[]; cliVersion: string };

export type Text = { text: string; args: string[] };
const text = (value: string, args: string[] = []): Text => ({ text: value, args });

export function verdictLabel(verdict: RoundtripVerdict): string {
  switch (verdict) {
    case "pass_native": return "原生透传通过";
    case "pass_rewrite": return "兼容改写后通过";
    case "pass_v1": return "仅 v1 可用";
    case "native_fail": return "三种模式都没通过";
    default: return "证据不足";
  }
}

/** 按结论给的建议。只是建议：验证不改设置。 */
export function verdictRecommendation(verdict: RoundtripVerdict): string {
  switch (verdict) {
    case "pass_native":
      return "子代理任务能原样送达并取回：保持 Multi-Agent v2，不需要打开「子代理兼容」。";
    case "pass_rewrite":
      return "原生透传时任务被吞或被拒，改写成普通消息后往返成功：建议给这家打开「子代理兼容」，保持 Multi-Agent v2。";
    case "pass_v1":
      return "v2 原生和改写都没能往返，v1 可以：建议把这个模型的 Multi-Agent 版本设为 v1。";
    case "native_fail":
      return "三种模式都没能完成父子往返：这个组合暂不建议使用子代理。";
    default:
      return "没能得出结论，不据此改设置：排除下面的原因后再验证一次。";
  }
}

export function modeLabel(mode: ProbeMode): string {
  if (mode === "rewrite") return "v2 兼容改写";
  if (mode === "v1") return "v1";
  return "v2 原生透传";
}

export function reasonText(reason: RoundtripReason): Text {
  switch (reason.code) {
    case "round_trip": return text("子代理收到任务并回显挑战串，结果回到了父代理。");
    case "agent_message_rejected": return text("上游拒收了带子代理消息（agent_message）的请求（HTTP 400）。");
    case "upstream_http": return text("上游返回 HTTP {0}（认证、限流或上游故障），和子代理无关。", [String(reason.status)]);
    case "inherited_history": return text("子代理继承了父代理的上下文，这次的回显不能证明任务送达。");
    case "child_missed_task": return text("子代理跑完了，却没看到任务（上游吞掉了子代理消息）。");
    case "timeout": return text("超时没有结束。");
    case "timeout_after_return": return text("子代理结果已回到父代理，但父代理没在时限内给出最终回答。");
    case "no_spawn": return text("父代理没有派生子代理（模型没按要求调用，或没有这个工具）。");
    case "spawn_failed": return text("调用了派生，但一个子代理都没派生出来。");
    case "parent_did_not_wait": return text("子代理还没跑完，父代理就结束了。");
    case "return_lost": return text("子代理回答了，父代理却没收到（回程丢了）。");
    case "launch_failed": return text("没能启动 Codex CLI：{0}", [reason.message]);
    default: return text("证据不足以下结论。");
  }
}

/** 存过的结论为什么过期了：说明原文和变了的各项（各自翻译后再用顿号连起来填进 `{0}`）。没过期返回 null。 */
export function staleText(changed: FingerprintPart[]): { text: string; parts: string[] } | null {
  if (!changed.length) return null;
  return {
    text: "上次的结论已过期（{0}变了），建议重新验证。",
    parts: changed.map((part) => (part === "endpoint" ? "地址或协议" : part === "credential" ? "Key" : "Codex CLI 版本")),
  };
}

/** 这一节的状态：没跑 → 看费用提示 → 跑着 → 有结论 / 没能进行。 */
export type RoundtripState =
  | { kind: "idle" }
  | { kind: "confirming" }
  | { kind: "running"; run: number | null; mode: ProbeMode | null; slow: boolean; attempts: AttemptOutcome[] }
  | { kind: "done"; record: RoundtripRecord }
  | { kind: "failed"; message: string };

export type RoundtripEvent =
  | { type: "ask" }
  | { type: "back" }
  | { type: "start" }
  | { type: "progress"; progress: RoundtripProgress }
  | { type: "response"; response: RoundtripResponse }
  | { type: "cancel" };

export const initialRoundtripState: RoundtripState = { kind: "idle" };

export function reduceRoundtrip(state: RoundtripState, event: RoundtripEvent): RoundtripState {
  switch (event.type) {
    case "ask":
      return state.kind === "running" ? state : { kind: "confirming" };
    case "back":
      return state.kind === "confirming" ? { kind: "idle" } : state;
    case "start":
      return state.kind === "confirming" ? { kind: "running", run: null, mode: null, slow: false, attempts: [] } : state;
    case "cancel":
      return state.kind === "running" ? { kind: "idle" } : state;
    case "progress": {
      if (state.kind !== "running") return state;
      const progress = event.progress;
      // 只认这次验证的进度：第一条进度定下序号，之后别的序号（被取消的上一次）一律忽略。
      if (state.run !== null && progress.run !== state.run) return state;
      const running = { ...state, run: progress.run };
      if (progress.phase === "started") return { ...running, mode: progress.mode, slow: false };
      if (progress.phase === "slow") return progress.mode === state.mode ? { ...running, slow: true } : running;
      return { ...running, slow: false, attempts: [...state.attempts, progress.attempt] };
    }
    case "response": {
      if (state.kind !== "running") return state;
      const response = event.response;
      if (state.run !== null && response.run !== state.run) return state;
      if (response.status === "cancelled") return { kind: "idle" };
      if (response.status === "ok" && response.record) return { kind: "done", record: response.record };
      return { kind: "failed", message: response.message };
    }
  }
}

/** 某个模型存过的结论（同一供应商的结果列表里按模型找）。 */
export function storedFor(results: RoundtripLookup[], model: string): RoundtripLookup | null {
  return results.find((item) => item.record.model === model) ?? null;
}
