import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import vm from "node:vm";
import ts from "typescript";
import * as roundtrip from "./multi-agent-roundtrip.ts";

const source = ts.transpileModule(readFileSync(new URL("./RoundtripSection.tsx", import.meta.url), "utf8"), {
  compilerOptions: { module: ts.ModuleKind.CommonJS, jsx: ts.JsxEmit.ReactJSX, target: ts.ScriptTarget.ES2022 },
}).outputText;

const flush = () => new Promise<void>((resolve) => setImmediate(resolve));

type Node = { type: string; props: { children?: unknown; onClick?: () => void } };
function descendants(value: unknown): Node[] {
  if (Array.isArray(value)) return value.flatMap(descendants);
  if (!value || typeof value !== "object") return [];
  const node = value as Node;
  return [node, ...descendants(node.props.children)];
}

function fixture(results: roundtrip.RoundtripLookup[] = [], keyId: string | null = null) {
  const hooks: unknown[] = [];
  const cleanups: Array<() => void> = [];
  const requests: Array<(response: roundtrip.RoundtripResponse) => void> = [];
  let cursor = 0;
  let cancellations = 0;
  let listener: ((event: { payload: roundtrip.RoundtripProgress }) => void) | undefined;
  const jsx = (type: string, props: Node["props"]) => ({ type, props });
  const modules: Record<string, unknown> = {
    react: {
      useReducer: (reducer: typeof roundtrip.reduceRoundtrip, initial: roundtrip.RoundtripState) => {
        const index = cursor++;
        hooks[index] ??= initial;
        return [hooks[index], (event: roundtrip.RoundtripEvent) => { hooks[index] = reducer(hooks[index] as roundtrip.RoundtripState, event); }];
      },
      useState: (initial: unknown) => {
        const index = cursor++;
        hooks[index] ??= initial;
        return [hooks[index], (value: unknown) => { hooks[index] = value; }];
      },
      useRef: (current: unknown) => (hooks[cursor++] ??= { current }),
      useEffect: (effect: () => () => void) => {
        const index = cursor++;
        if (!hooks[index]) { hooks[index] = true; cleanups.push(effect()); }
      },
    },
    "react/jsx-runtime": { jsx, jsxs: jsx, Fragment: "Fragment" },
    "@tauri-apps/api/core": { invoke: (command: string) => {
      if (command === "load_multi_agent_roundtrip_results") return Promise.resolve({ status: "ok", results });
      if (command === "cancel_multi_agent_roundtrip") { cancellations++; return Promise.resolve(); }
      assert.equal(command, "run_multi_agent_roundtrip");
      return new Promise<roundtrip.RoundtripResponse>((resolve) => requests.push(resolve));
    } },
    "@tauri-apps/api/event": { listen: (name: string, handler: typeof listener) => {
      assert.equal(name, "multi-agent-roundtrip-progress");
      listener = handler;
      return Promise.resolve(() => { listener = undefined; });
    } },
    "lucide-react": { Loader2: "Loader2" },
    "@/components/ui/button": { Button: "Button" },
    "./i18n": { t: (value: string) => value, tf: (value: string) => value },
    "./multi-agent-roundtrip": roundtrip,
  };
  const exports = {} as { RoundtripSection: (props: { providerId: string; model: string; keyId: string | null; disabled: boolean }) => Node };
  vm.runInNewContext(source, { exports, require: (name: string) => {
    assert.ok(name in modules, `unexpected import ${name}`);
    return modules[name];
  } });
  const render = () => {
    cursor = 0;
    return descendants(exports.RoundtripSection({ providerId: "relay", model: "model", keyId, disabled: false }));
  };
  const click = (label: string) => {
    const handler = render().find((node) => node.type === "Button" && node.props.children === label)?.props.onClick;
    assert.ok(handler, `missing button: ${label}`);
    handler();
  };
  const start = async () => {
    click("验证父子往返");
    click("确认开始");
    await flush();
  };

  return { render, click, start, requests, cleanups, get cancellations() { return cancellations; }, get listener() { return listener; } };
}

test("已生效的改写结论显示自动开启兼容，不适用于另一把 Key 或过期结果", async () => {
  const result: roundtrip.RoundtripLookup = {
    record: {
      providerId: "relay", model: "model", verdict: "pass_rewrite", mode: "rewrite", tsMs: 1,
      fingerprint: { endpoint: "endpoint", keyId: "verified", keyDigest: "digest", cliVersion: "version" },
      details: { attempts: [] },
    },
    changed: [],
    autoCompatApplied: true,
  };
  for (const [keyId, applied, changed, expected] of [
    ["verified", true, [], true],
    [null, true, [], true],
    ["another-key", true, [], false],
    ["verified", false, [], false],
    ["verified", true, ["endpoint"], false],
  ] as const) {
    const { render } = fixture([{ ...result, changed: [...changed], autoCompatApplied: applied }], keyId);
    render();
    await flush();
    assert.equal(render().some((node) => node.props.children === "已自动开启兼容"), expected);
  }
});

test("取消后可立即重试，旧验证的事件和返回不会覆盖新验证", async () => {
  const f = fixture();
  const { render, click, start, requests, cleanups } = f;
  await start();
  click("取消验证");
  await start();
  assert.equal(requests.length, 2);
  const listener = f.listener;
  assert.ok(listener);
  listener({ payload: { run: 1, phase: "slow", mode: "native", elapsedMs: 60_000 } });
  listener({ payload: { run: 2, phase: "started", mode: "native" } });
  requests[0]({ status: "cancelled", message: "", run: 1, record: null });
  await flush();
  assert.ok(render().some((node) => node.type === "strong" && node.props.children === "验证中…"));
  requests[1]({ status: "failed", message: "fixture failure", run: 2, record: null });
  await flush();
  assert.ok(render().some((node) => node.type === "pre" && node.props.children === "fixture failure"));
  cleanups.forEach((cleanup) => cleanup());
  await flush();
  assert.equal(f.listener, undefined);
  assert.equal(f.cancellations, 1);
});
