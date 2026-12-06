import assert from "node:assert/strict";
import test from "node:test";
import {
  initialRoundtripState,
  reasonText,
  reduceRoundtrip,
  staleText,
  storedFor,
  verdictLabel,
  verdictRecommendation,
  type AttemptOutcome,
  type RoundtripRecord,
  type RoundtripState,
} from "./multi-agent-roundtrip.ts";

const evidence = { spawnEdges: 1, spawnCalls: 1, childrenCompleted: 1, childEchoed: true, returnedToParent: true, parentEchoed: true, gatewayStatuses: [200] };
const nativeFail: AttemptOutcome = { mode: "native", verdict: "native_fail", reason: { code: "child_missed_task" }, elapsedMs: 21_000, evidence };
const rewritePass: AttemptOutcome = { mode: "rewrite", verdict: "pass", reason: { code: "round_trip" }, elapsedMs: 5_000, evidence };
const record: RoundtripRecord = {
  providerId: "relay-a", model: "m", verdict: "pass_rewrite", mode: "rewrite", tsMs: 1,
  fingerprint: { endpoint: "e", keyId: "default", keyDigest: "d", cliVersion: "0.174.0" },
  details: { attempts: [nativeFail, rewritePass] },
};

function play(...events: Parameters<typeof reduceRoundtrip>[1][]): RoundtripState {
  return events.reduce(reduceRoundtrip, initialRoundtripState);
}

test("先看费用提示，确认后才开始；返回不开始", () => {
  assert.deepEqual(play({ type: "ask" }), { kind: "confirming" });
  assert.deepEqual(play({ type: "ask" }, { type: "back" }), { kind: "idle" });
  assert.deepEqual(play({ type: "start" }), { kind: "idle" }, "没确认不能开始");
  assert.deepEqual(play({ type: "ask" }, { type: "start" }), { kind: "running", run: null, mode: null, slow: false, attempts: [] });
});

test("进度按模式推进，过了软超时标「仍在运行」，下一种模式开始时清掉", () => {
  const started = play({ type: "ask" }, { type: "start" }, { type: "progress", progress: { run: 7, phase: "started", mode: "native" } });
  assert.deepEqual(started, { kind: "running", run: 7, mode: "native", slow: false, attempts: [] });
  const slow = reduceRoundtrip(started, { type: "progress", progress: { run: 7, phase: "slow", mode: "native", elapsedMs: 60_000 } });
  assert.equal(slow.kind === "running" && slow.slow, true);
  const finished = reduceRoundtrip(slow, { type: "progress", progress: { run: 7, phase: "finished", attempt: nativeFail } });
  const next = reduceRoundtrip(finished, { type: "progress", progress: { run: 7, phase: "started", mode: "rewrite" } });
  assert.deepEqual(next, { kind: "running", run: 7, mode: "rewrite", slow: false, attempts: [nativeFail] });
});

test("被取消的上一次验证的进度和返回不影响这一次", () => {
  const running = play({ type: "ask" }, { type: "start" }, { type: "progress", progress: { run: 8, phase: "started", mode: "native" } });
  assert.deepEqual(reduceRoundtrip(running, { type: "progress", progress: { run: 7, phase: "finished", attempt: nativeFail } }), running);
  assert.deepEqual(reduceRoundtrip(running, { type: "response", response: { status: "cancelled", message: "", run: 7, record: null } }), running);
});

test("返回结论、没能进行、取消各回到对应状态", () => {
  const running = play({ type: "ask" }, { type: "start" });
  assert.deepEqual(reduceRoundtrip(running, { type: "response", response: { status: "ok", message: "", run: 3, record } }), { kind: "done", record });
  assert.deepEqual(
    reduceRoundtrip(running, { type: "response", response: { status: "failed", message: "验证没能进行：找不到可用的 Codex CLI", run: 3, record: null } }),
    { kind: "failed", message: "验证没能进行：找不到可用的 Codex CLI" },
  );
  assert.deepEqual(reduceRoundtrip(running, { type: "response", response: { status: "cancelled", message: "", run: 3, record: null } }), { kind: "idle" });
  assert.deepEqual(reduceRoundtrip(running, { type: "cancel" }), { kind: "idle" });
  assert.deepEqual(reduceRoundtrip(running, { type: "ask" }), running, "跑着的时候不能再开一次");
});

test("四种结论标签与建议，建议只说该怎么设，不替用户改", () => {
  assert.equal(verdictLabel("pass_native"), "原生透传通过");
  assert.equal(verdictLabel("pass_rewrite"), "兼容改写后通过");
  assert.equal(verdictLabel("pass_v1"), "仅 v1 可用");
  assert.equal(verdictLabel("unknown"), "证据不足");
  assert.match(verdictRecommendation("pass_rewrite"), /打开「子代理兼容」/);
  assert.match(verdictRecommendation("pass_v1"), /设为 v1/);
  assert.match(verdictRecommendation("unknown"), /不据此改设置/);
});

test("原因与过期说明带上参数", () => {
  assert.deepEqual(reasonText({ code: "upstream_http", status: 429 }).args, ["429"]);
  assert.deepEqual(reasonText({ code: "launch_failed", message: "os error 2" }).args, ["os error 2"]);
  assert.equal(staleText([]), null);
  assert.deepEqual(staleText(["credential", "cli_version"])?.parts, ["Key", "Codex CLI 版本"]);
  assert.equal(storedFor([{ record, changed: [] }], "m")?.record, record);
  assert.equal(storedFor([{ record, changed: [] }], "other"), null);
});
