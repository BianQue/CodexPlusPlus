import assert from "node:assert/strict";
import { execFile, execFileSync, spawn } from "node:child_process";
import { copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";
import { installedExe } from "./relaunch-local-windows.mjs";

const script = fileURLToPath(new URL("./relaunch-local-windows.mjs", import.meta.url));
const exeName = "codex-plus-plus.exe";

function fakeInstall(dir) {
  mkdirSync(dir, { recursive: true });
  writeFileSync(path.join(dir, exeName), "fixture");
  return path.join(dir, exeName);
}

test("优先使用有效的 InstallLocation，找不到再回退到本地应用目录", () => {
  const root = mkdtempSync(path.join(tmpdir(), "codex-relaunch-paths-"));
  const defaultExe = fakeInstall(path.join(root, "Programs", "Codex++"));
  const registered = path.join(root, "自定义安装");
  const registeredExe = fakeInstall(registered);
  const stale = path.join(root, "已卸载");
  assert.equal(installedExe([stale, registered], root), registeredExe);
  assert.equal(installedExe([stale, "relative", null], root), defaultExe);
  assert.throws(() => installedExe([stale], undefined), /InstallLocation/);
});

test("帮助和未知参数不会进入构建或重启路径", () => {
  assert.match(execFileSync(process.execPath, [script, "--help"], { encoding: "utf8" }), /--install/);
  assert.throws(() => execFileSync(process.execPath, [script, "--unknown"], { stdio: "pipe" }), { status: 1 });
});

async function waitFor(predicate) {
  for (let attempt = 0; attempt < 100; attempt++) {
    if (predicate()) return;
    await delay(50);
  }
  assert.fail("等待测试进程超时");
}

test("隔离重启只替换指定路径，启动后的进程收到独立状态与端口", { skip: process.platform !== "win32" }, async () => {
  const root = mkdtempSync(path.join(tmpdir(), "codex-relaunch-"));
  const local = path.join(root, "dist", "local-build");
  const artifact = path.join(root, "target", "release");
  const other = path.join(root, "other-install");
  const fork = path.join(root, "scripts", "fork");
  for (const dir of [local, artifact, other, fork]) mkdirSync(dir, { recursive: true });
  for (const dir of [local, artifact, other]) copyFileSync(process.execPath, path.join(dir, exeName));
  const fixtureScript = path.join(fork, path.basename(script));
  copyFileSync(script, fixtureScript);
  const preload = path.join(root, "preload.cjs");
  writeFileSync(preload, `
    const fs = require('node:fs'), path = require('node:path');
    if (path.basename(process.execPath) === '${exeName}') {
      const root = process.env.RELAUNCH_TEST_ROOT;
      const keys = ['CODEX_PLUS_STATE_DIR', 'CODEX_HOME', 'CODEX_SQLITE_HOME', 'CODEX_ELECTRON_USER_DATA_PATH',
        'WEBVIEW2_USER_DATA_FOLDER', 'CODEX_PLUS_MULTI_INSTANCE', 'CODEX_PLUS_GUARD_PORT',
        'CODEX_PLUS_MANAGER_GUARD_PORT', 'CODEX_PLUS_LAUNCHER_GUARD_PORT', 'CODEX_PLUS_PROTOCOL_PROXY_PORT'];
      fs.writeFileSync(path.join(root, process.pid + '.json'), JSON.stringify(keys.map(key => process.env[key] ?? null)));
      const start = Date.now();
      setInterval(() => {
        if (fs.existsSync(path.join(root, 'stop')) || Date.now() - start > 30000) process.exit();
      }, 30);
    }
  `);
  const env = {
    ...process.env,
    NODE_OPTIONS: `--require "${preload.replaceAll("\\", "/")}"`,
    RELAUNCH_TEST_ROOT: root,
    CARGO_TARGET_DIR: path.join(root, "target"),
    CODEX_PLUS_GUARD_PORT: "57319",
    CODEX_HOME: other,
  };
  const start = (dir) => spawn(path.join(dir, exeName), [], { env, stdio: "ignore", windowsHide: true });
  const old = start(local);
  const unrelated = start(other);
  const marker = (pid) => path.join(root, `${pid}.json`);
  try {
    await waitFor(() => [old.pid, unrelated.pid].every((pid) => existsSync(marker(pid))));
    const { stdout: output } = await promisify(execFile)(process.execPath, [fixtureScript, "--skip-build"], { encoding: "utf8", env, timeout: 15000 });
    const pid = Number(output.match(/PID (\d+)/)?.[1]);
    assert.ok(pid && pid !== old.pid && pid !== unrelated.pid);
    await waitFor(() => old.exitCode !== null && existsSync(marker(pid)));
    assert.equal(unrelated.exitCode, null);
    assert.deepEqual(JSON.parse(readFileSync(marker(pid), "utf8")), [
      path.join(local, "windows-state"), path.join(local, "codex-home"), path.join(local, "codex-sqlite"),
      path.join(local, "codex-desktop"), path.join(local, "webview"), "1", null, "63122", "63123", "63124",
    ]);
    const state = path.join(local, "windows-state");
    assert.equal(JSON.parse(readFileSync(path.join(state, "latest-status.json"), "utf8")).debug_port, 63125);
    assert.deepEqual(JSON.parse(readFileSync(path.join(state, "settings.json"), "utf8")).codexExtraArgs,
      [`--user-data-dir=${path.join(local, "codex-desktop")}`]);
    assert.deepEqual(readdirSync(local).filter((name) => name.endsWith(".pending")), []);
  } finally {
    writeFileSync(path.join(root, "stop"), "");
  }
});
