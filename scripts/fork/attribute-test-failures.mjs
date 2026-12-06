#!/usr/bin/env node
// 同步上游后给 cargo 测试失败归因：把 fork 全量测试日志里失败的用例，在当前检出和纯上游 tag 上各串行单跑一次。
//
// 用法：node scripts/fork/attribute-test-failures.mjs <cargo-test.log> --tag vX.Y.Z --log-commit <日志对应的提交>
//         [--worktree DIR] [--skip-tag] [--dry-run]
//
// 日志要连 stderr 一起存（`cargo test ... 2>&1 | tee 日志`），`Running` 行在 stderr 里。
// 当前检出必须就是日志对应的提交（--log-commit 校验），否则已修好的失败会被误判为不稳定。
//
// 归因：
//   当前单跑通过           → 不稳定（并行才失败）
//   当前失败、上游也失败   → 上游
//   当前失败、上游通过     → 本 fork
//   编译失败、崩溃或没跑到 → 未知
//
// 上游 tag 检出到独立 worktree（默认与仓库同级的 <仓库名>-wt-<tag>），首次要完整编译。
// 编译前从当前仓库复制两样不入库的前置物：target/sherpa-onnx-prebuilt（sherpa-onnx-sys 的预编译库）
// 和 apps/codex-plus-manager/dist（tauri 的 generate_context! 要求它存在）。脚本不删 worktree，结束时打印删除命令。

import { spawnSync } from "node:child_process";
import { cpSync, existsSync, readFileSync } from "node:fs";
import { basename, dirname, join, resolve } from "node:path";
import { pathToFileURL } from "node:url";

const SEEDS = ["target/sherpa-onnx-prebuilt", "apps/codex-plus-manager/dist"];
const MAX_ARGS_CHARS = 24000; // Windows 命令行上限 32767，留余量

function parseArgs(argv) {
  const opts = { log: null, tag: null, logCommit: null, worktree: null, skipTag: false, dryRun: false };
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (a === "--tag") opts.tag = argv[++i];
    else if (a === "--log-commit") opts.logCommit = argv[++i];
    else if (a === "--worktree") opts.worktree = argv[++i];
    else if (a === "--skip-tag") opts.skipTag = true;
    else if (a === "--dry-run") opts.dryRun = true;
    else if (!opts.log) opts.log = a;
    else throw new Error(`多余参数：${a}`);
  }
  if (!opts.log || !opts.logCommit || (!opts.tag && !opts.skipTag)) {
    throw new Error("用法：attribute-test-failures.mjs <cargo-test.log> --tag vX.Y.Z --log-commit <提交> [--worktree DIR] [--skip-tag] [--dry-run]");
  }
  return opts;
}

// PowerShell 5.1 的 `>` 默认写 UTF-16LE。
export function readLog(path) {
  const buf = readFileSync(path);
  if (buf[0] === 0xff && buf[1] === 0xfe) return buf.subarray(2).toString("utf16le");
  return buf.toString("utf8");
}

// 每个 `Running ... (…\deps\<target>-<hash>.exe)` 之后的失败属于该测试程序。
export function parseFailures(text) {
  const failures = [];
  const seen = new Set();
  let target = null;
  for (const line of text.split(/\r?\n/)) {
    const run = line.match(/^\s+Running .*[\\/]deps[\\/]([A-Za-z0-9_]+)-[0-9a-f]+(?:\.exe)?\)\s*$/);
    if (run) {
      target = run[1];
      continue;
    }
    const fail = line.match(/^test (\S+) \.\.\. FAILED\s*$/);
    if (fail && target && !seen.has(`${target} ${fail[1]}`)) {
      seen.add(`${target} ${fail[1]}`);
      failures.push({ target, name: fail[1] });
    }
  }
  return failures;
}

// 串行运行时子进程可能把输出插进 `test NAME ... ` 和结果之间，所以不靠同一行判断：
// 名字出现在 `test NAME ...` 里算跑过，出现在末尾 `failures:` 名单或 `---- NAME stdout ----` 里算失败。
export function parseResults(out, names) {
  const results = new Map();
  for (const name of names) {
    const esc = name.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
    const ran = new RegExp(`^test ${esc} \\.\\.\\. `, "m").test(out);
    if (!ran) continue;
    if (new RegExp(`^test ${esc} \\.\\.\\. ignored`, "m").test(out)) results.set(name, "ignored");
    else if (new RegExp(`^---- ${esc} stdout ----$|^    ${esc}\\s*$`, "m").test(out)) results.set(name, "FAILED");
    else results.set(name, "ok");
  }
  return results;
}

function run(cmd, args, cwd) {
  const r = spawnSync(cmd, args, { cwd, encoding: "utf8", maxBuffer: 256 * 1024 * 1024 });
  if (r.error) throw r.error;
  return { status: r.status, stdout: r.stdout ?? "", out: `${r.stdout}\n${r.stderr}` };
}

function git(args, cwd) {
  const r = run("git", args, cwd);
  if (r.status !== 0) throw new Error(`git ${args.join(" ")} 失败：\n${r.out}`);
  return r.stdout.trim();
}

function cargoTargets(cwd) {
  const r = run("cargo", ["metadata", "--no-deps", "--format-version", "1"], cwd);
  if (r.status !== 0) throw new Error(`cargo metadata 失败：\n${r.out}`);
  const meta = JSON.parse(r.stdout);
  const map = new Map();
  for (const pkg of meta.packages) {
    for (const t of pkg.targets) {
      const key = t.name.replace(/-/g, "_");
      const sel = t.kind.includes("test") ? ["--test", t.name]
        : t.kind.includes("bin") ? ["--bin", t.name]
        : t.kind.some((k) => /lib/.test(k)) ? ["--lib"] : null;
      if (!sel) continue;
      if (!map.has(key)) map.set(key, []);
      map.get(key).push({ pkg: pkg.name, sel });
    }
  }
  return map;
}

function chunk(names) {
  const out = [];
  let cur = [], len = 0;
  for (const n of names) {
    if (cur.length && len + n.length + 1 > MAX_ARGS_CHARS) {
      out.push(cur);
      cur = [];
      len = 0;
    }
    cur.push(n);
    len += n.length + 1;
  }
  if (cur.length) out.push(cur);
  return out;
}

// 按测试程序分组；同名测试程序在多个包里都有时（如 tests/all）每个包都跑，结果按组分开存。
function plan(failures, targets) {
  const groups = new Map();
  for (const f of failures) {
    const owners = targets.get(f.target);
    if (!owners) throw new Error(`日志里的测试程序 ${f.target} 在 cargo metadata 里找不到`);
    f.groups = [];
    for (const o of owners) {
      const key = `${o.pkg} ${o.sel.join(" ")}`;
      if (!groups.has(key)) groups.set(key, { key, ...o, names: [] });
      groups.get(key).names.push(f.name);
      f.groups.push(key);
    }
  }
  const cmds = [];
  for (const g of groups.values()) {
    for (const names of chunk(g.names)) {
      cmds.push({ key: g.key, names, args: ["test", "-p", g.pkg, ...g.sel, "--no-fail-fast", "--", "--exact", "--test-threads=1", ...names] });
    }
  }
  return cmds;
}

function runSide(cmds, cwd, dryRun) {
  const results = new Map(); // key -> Map(name -> 结果)
  for (const c of cmds) {
    console.error(`[${cwd}] cargo ${c.args.join(" ")}`);
    if (dryRun) continue;
    const r = run("cargo", c.args, cwd);
    const got = parseResults(r.out, c.names);
    if (!results.has(c.key)) results.set(c.key, new Map());
    const into = results.get(c.key);
    for (const [n, v] of got) into.set(n, v);
    if (r.status !== 0) {
      const label = /error(\[E\d+\])?: /.test(r.out) && got.size === 0 ? "编译失败" : "崩溃或没跑到";
      for (const n of c.names) if (!got.has(n)) into.set(n, label);
      if (got.size < c.names.length) {
        console.error(r.out.split(/\r?\n/).filter((l) => /^error/.test(l)).slice(0, 5).join("\n"));
      }
    }
  }
  return results;
}

function lookup(results, f) {
  let fallback;
  for (const key of f.groups) {
    const v = results.get(key)?.get(f.name);
    if (v === "ok" || v === "FAILED" || v === "ignored") return v;
    fallback ??= v;
  }
  return fallback;
}

function ensureWorktree(repo, tagCommit, tag, dir) {
  if (!existsSync(dir)) git(["worktree", "add", "--detach", dir, tagCommit], repo);
  const head = git(["rev-parse", "HEAD"], dir);
  if (head !== tagCommit) throw new Error(`${dir} 不在 ${tag}（HEAD ${head}，应为 ${tagCommit}）`);
  for (const rel of SEEDS) {
    const from = join(repo, rel), to = join(dir, rel);
    if (existsSync(from) && !existsSync(to)) {
      console.error(`复制前置物 ${rel}`);
      cpSync(from, to, { recursive: true });
    }
  }
}

function verdict(head, tag) {
  if (head === "ok") return "不稳定（单跑通过）";
  if (head !== "FAILED") return `未知（当前：${head ?? "没跑到"}）`;
  if (tag === "FAILED") return "上游";
  if (tag === "ok") return "本 fork";
  return `未知（上游：${tag ?? "没跑到"}）`;
}

function main() {
  const opts = parseArgs(process.argv.slice(2));
  const repo = git(["rev-parse", "--show-toplevel"], process.cwd());
  const head = git(["rev-parse", "HEAD"], repo);
  const logCommit = git(["rev-parse", `${opts.logCommit}^{commit}`], repo);
  if (head !== logCommit) throw new Error(`当前检出 ${head} 不是日志对应的提交 ${logCommit}；先切到那个提交再跑`);
  // 先校验 tag，免得当前一侧跑完几个小时才发现 tag 写错。
  const tagCommit = opts.skipTag ? null : git(["rev-parse", `${opts.tag}^{commit}`], repo);

  const failures = parseFailures(readLog(opts.log));
  if (failures.length === 0) {
    console.log("日志里没有失败的测试。（日志是否连 stderr 一起存了？没有 `Running` 行就认不出失败属于哪个测试程序。）");
    return;
  }
  const cmds = plan(failures, cargoTargets(repo));

  let wt = null;
  if (!opts.skipTag) {
    wt = resolve(opts.worktree ?? join(dirname(repo), `${basename(repo)}-wt-${opts.tag}`));
    if (!opts.dryRun) ensureWorktree(repo, tagCommit, opts.tag, wt);
  }
  const headRes = runSide(cmds, repo, opts.dryRun);
  const tagRes = opts.skipTag ? new Map() : runSide(cmds, wt, opts.dryRun);
  if (opts.dryRun) return;

  console.log(`| 测试 | 测试程序 | 当前单跑 | ${opts.skipTag ? "上游" : opts.tag} 单跑 | 归因 |`);
  console.log("|---|---|---|---|---|");
  for (const f of failures) {
    const h = lookup(headRes, f), t = opts.skipTag ? "跳过" : lookup(tagRes, f);
    console.log(`| \`${f.name}\` | ${f.target} | ${h ?? "-"} | ${t ?? "-"} | ${verdict(h, t)} |`);
  }
  if (wt) console.error(`\n上游 worktree 保留在 ${wt}；不再需要时：git worktree remove --force "${wt}"`);
}

if (process.argv[1] && import.meta.url === pathToFileURL(resolve(process.argv[1])).href) main();
