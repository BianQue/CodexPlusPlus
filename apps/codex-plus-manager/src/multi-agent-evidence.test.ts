import assert from "node:assert/strict";
import test from "node:test";
import { evidenceProvider, evidenceRequest, previewEvidence, saveEvidence, type EvidenceInvoke } from "./multi-agent-evidence.ts";

const range = { startMs: 1_796_601_600_000, endMs: 1_796_688_000_000 };
const request = { range, providerId: "relay-1" };
const summary = { recordCount: 2, firstTsMs: range.startMs + 100, lastTsMs: range.endMs, earliestAvailableTsMs: range.startMs + 100, truncated: true };

function mockEvidence(response = { ...summary, status: "ok", message: "" }) {
  const calls: Array<Parameters<EvidenceInvoke>> = [];
  const invoke: EvidenceInvoke = async (...call) => {
    calls.push(call);
    return response;
  };
  return { invoke, calls };
}

test("预览只读取选定时段和精确的供应商，并返回后端的记录范围和截断信息", async () => {
  const backend = mockEvidence();
  assert.deepEqual(await previewEvidence(backend.invoke, request), { request, summary });
  assert.deepEqual(backend.calls, [["preview_multi_agent_evidence", request]]);
});

test("保存先打开 JSONL 选择框，选中路径才用原预览参数导出", async () => {
  const backend = mockEvidence();
  const preview = { request, summary };
  const path = "C:\Users\test\evidence.jsonl";
  assert.deepEqual(await saveEvidence(backend.invoke, async (options) => {
    assert.equal(backend.calls.length, 0);
    assert.deepEqual(options, {
      title: "保存证据",
      defaultPath: "multi-agent-evidence-2026-12-08.jsonl",
      filters: [{ name: "JSONL", extensions: ["jsonl"] }],
    });
    return path;
  }, "保存证据", preview, new Date(2026, 11, 8, 10).getTime()), summary);
  assert.deepEqual(backend.calls, [["export_multi_agent_evidence", { ...request, path }]]);
});

test("取消原生保存框或预览无记录时不导出", async () => {
  const backend = mockEvidence();
  assert.equal(await saveEvidence(backend.invoke, async () => null, "保存证据", { request, summary }), null);
  const emptySummary = { ...summary, recordCount: 0, firstTsMs: null, lastTsMs: null };
  assert.equal(await saveEvidence(backend.invoke, async () => assert.fail("空预览不应打开保存框"), "保存证据", { request, summary: emptySummary }), null);
  assert.deepEqual(backend.calls, []);
});

test("预览使用本地时间；没有确切存在的供应商时省略 providerId", () => {
  const start = "2026-12-08T13:10";
  const end = "2026-12-08T13:20:30";
  const localRange = {
    startMs: new Date(2026, 11, 8, 13, 10).getTime(),
    endMs: new Date(2026, 11, 8, 13, 20, 30).getTime(),
  };
  const providers = [{ id: "relay-1", name: "Example" }];
  assert.deepEqual(evidenceRequest(start, end, evidenceProvider({ id: "relay-1" }, providers)), { range: localRange, providerId: "relay-1" });
  for (const filter of [null, { id: "relay-1", unknown: true }, { id: "Example" }, { id: "missing" }]) {
    assert.deepEqual(evidenceRequest(start, end, evidenceProvider(filter, providers)), { range: localRange });
  }
  for (const [from, to] of [["", end], [end, start], [start, start], ["2026-02-30T13:10", end]]) {
    assert.equal(evidenceRequest(from, to), null);
  }
});

test("后端失败不产生可保存的预览", async () => {
  const backend = mockEvidence({ ...summary, status: "failed", message: "The evidence journal could not be read." });
  await assert.rejects(previewEvidence(backend.invoke, request), { message: "The evidence journal could not be read." });
});
