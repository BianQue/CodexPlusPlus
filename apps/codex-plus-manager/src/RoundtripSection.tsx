import { useEffect, useReducer, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { Loader2 } from "lucide-react";
import { Button } from "@/components/ui/button";
import { t, tf } from "./i18n";
import {
  initialRoundtripState, modeLabel, reasonText, reduceRoundtrip, staleText, storedFor,
  verdictLabel, verdictRecommendation, type AttemptOutcome, type RoundtripLookup,
  type RoundtripProgress, type RoundtripResponse, type RoundtripResultsResponse,
} from "./multi-agent-roundtrip";

type ActiveRun = { afterRun: number | null; run: number | null };

function AttemptList({ attempts }: { attempts: AttemptOutcome[] }) {
  if (!attempts.length) return null;
  return (
    <ul className="pt-hints">
      {attempts.map((attempt) => {
        const reason = reasonText(attempt.reason);
        const label = attempt.verdict === "pass" ? t("通过") : attempt.verdict === "native_fail" ? t("未通过") : t("证据不足");
        return (
          <li key={attempt.mode}>
            <div className="pt-status">
              <strong>{t(modeLabel(attempt.mode))}</strong>
              <span className="pt-chip">{label}</span>
            </div>
            {reason.args.length ? tf(reason.text, reason.args) : t(reason.text)}
          </li>
        );
      })}
    </ul>
  );
}

export function RoundtripSection({ providerId, model, keyId, disabled }: {
  providerId: string;
  model: string;
  keyId: string | null;
  disabled: boolean;
}) {
  const [state, dispatch] = useReducer(reduceRoundtrip, initialRoundtripState);
  const [stored, setStored] = useState<RoundtripLookup | null>(null);
  const seq = useRef(0);
  const active = useRef<ActiveRun | null>(null);
  const latestRun = useRef(0);
  const listener = useRef<Promise<UnlistenFn> | null>(null);
  const completed = state.kind === "done" ? state.record : null;

  useEffect(() => {
    let disposed = false;
    void invoke<RoundtripResultsResponse>("load_multi_agent_roundtrip_results", { id: providerId }).then((response) => {
      if (!disposed && response.status === "ok") setStored(storedFor(response.results, model));
    }).catch(() => undefined);
    return () => { disposed = true; };
  }, [providerId, model, completed]);

  useEffect(() => {
    const subscription = listen<RoundtripProgress>("multi-agent-roundtrip-progress", ({ payload }) => {
      latestRun.current = Math.max(latestRun.current, payload.run);
      const task = active.current;
      if (task?.afterRun == null || payload.run <= task.afterRun) return;
      if (task.run === null) {
        // 上一次取消后迟到的 slow / finished 不能占用新一轮的序号。
        if (payload.phase !== "started") return;
        task.run = payload.run;
      }
      dispatch({ type: "progress", progress: payload });
    });
    listener.current = subscription;
    void subscription.catch(() => undefined);
    return () => {
      seq.current += 1;
      void subscription.then((unlisten) => unlisten(), () => undefined);
      if (active.current) {
        active.current = null;
        void invoke("cancel_multi_agent_roundtrip").catch(() => undefined);
      }
    };
  }, []);

  const start = async () => {
    if (disabled || state.kind !== "confirming" || active.current) return;
    const current = ++seq.current;
    const task: ActiveRun = { afterRun: null, run: null };
    active.current = task;
    dispatch({ type: "start" });
    try {
      await listener.current;
      if (current !== seq.current) return;
      task.afterRun = latestRun.current;
      const response = await invoke<RoundtripResponse>("run_multi_agent_roundtrip", { id: providerId, model, keyId });
      if (current === seq.current) dispatch({ type: "response", response });
    } catch (failure) {
      if (current === seq.current) {
        dispatch({ type: "response", response: { status: "failed", message: String(failure), run: task.run ?? 0, record: null } });
      }
    } finally {
      if (current === seq.current) active.current = null;
    }
  };

  const cancel = () => {
    seq.current += 1;
    active.current = null;
    dispatch({ type: "cancel" });
    void invoke("cancel_multi_agent_roundtrip").catch(() => undefined);
  };

  const history = stored?.record.providerId === providerId && stored.record.model === model ? stored : null;
  const checkedAt = history && new Date(history.record.tsMs);
  const stale = history && staleText(history.changed);
  const autoCompatApplied = history?.autoCompatApplied === true && !stale
    && history.record.verdict === "pass_rewrite"
    && (keyId == null || keyId === history.record.fingerprint.keyId);
  const autoCompatLabel = t("已自动开启兼容");
  const ask = () => dispatch({ type: "ask" });

  return (
    <section className="pf-section">
      <h4>{t("父子往返验证")}</h4>
      <p className="pf-note">{t("通过本地服务运行 Codex CLI。验证不会修改供应商设置。")}</p>

      {state.kind === "idle" && history && checkedAt ? (
        <div className="pt-result" data-state="stored">
          <div className="pt-status">
            <strong>{tf("上次验证：{0}", [t(verdictLabel(history.record.verdict))])}</strong>
            {autoCompatApplied ? <span className="pt-chip">{autoCompatLabel}</span> : null}
            <time className="pt-chip" dateTime={checkedAt.toISOString()}>{checkedAt.toLocaleString()}</time>
          </div>
          {stale ? <p className="pf-note">{tf(stale.text, [stale.parts.map((part) => t(part)).join(t("、"))])}</p> : null}
        </div>
      ) : null}

      {state.kind === "confirming" ? (
        <div className="pf-field">
          <p className="pf-note">{t("验证会用这家供应商的 Key 发起真实模型调用。每种模式的父代理和子代理合计约发 4 到 6 次请求，最多验证三种模式，按这家供应商的价格计费。")}</p>
          <p className="pf-note">{t("验证最长约 6 分钟，可随时取消。请先为 Codex 开启本地服务模式。")}</p>
        </div>
      ) : null}

      {state.kind === "running" ? (
        <div className="pt-result" data-state="running">
          <div className="pt-status" role="status">
            <Loader2 aria-hidden="true" className="animate-spin" />
            <strong>{state.slow ? t("仍在运行…") : t("验证中…")}</strong>
            {state.mode ? <span className="pt-chip">{t(modeLabel(state.mode))}</span> : null}
          </div>
          <AttemptList attempts={state.attempts} />
        </div>
      ) : null}

      {state.kind === "done" ? (
        <div className="pt-result" data-state={state.record.verdict.startsWith("pass_") ? "ok" : state.record.verdict === "native_fail" ? "failed" : "unknown"}>
          <div className="pt-status" role="status"><strong>{t(verdictLabel(state.record.verdict))}</strong></div>
          <p className="pf-note">
            {autoCompatApplied && history.record.tsMs === state.record.tsMs
              ? autoCompatLabel : t(verdictRecommendation(state.record.verdict))}
          </p>
          <AttemptList attempts={state.record.details.attempts} />
        </div>
      ) : null}

      {state.kind === "failed" ? (
        <div className="pt-result" data-state="failed" role="alert">
          <div className="pt-status"><strong>{t("验证失败")}</strong></div>
          <div className="pt-block"><pre className="pt-text pt-error">{t(state.message)}</pre></div>
        </div>
      ) : null}

      <div className="pt-status">
        {state.kind === "confirming" ? (
          <>
            <Button disabled={disabled} onClick={() => void start()} size="sm" type="button">{t("确认开始")}</Button>
            <Button onClick={() => dispatch({ type: "back" })} size="sm" type="button" variant="ghost">{t("返回")}</Button>
          </>
        ) : state.kind === "running" ? (
          <Button onClick={cancel} size="sm" type="button" variant="ghost">{t("取消验证")}</Button>
        ) : (
          <Button disabled={disabled} onClick={ask} size="sm" type="button" variant="outline">
            {state.kind === "idle" ? t("验证父子往返") : t("重新验证")}
          </Button>
        )}
      </div>
    </section>
  );
}
