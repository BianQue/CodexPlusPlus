#!/usr/bin/env node
import { execFileSync, spawn } from "node:child_process";
import { randomUUID } from "node:crypto";
import { constants, copyFileSync, lstatSync, mkdirSync, readFileSync, realpathSync, renameSync, unlinkSync, writeFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const exeName = "codex-plus-plus.exe";
const ports = { manager: 63122, launcher: 63123, gateway: 63124, debug: 63125 };
const usage = `用法：node scripts/fork/relaunch-local-windows.mjs [--skip-build] [--install]
默认构建并重启 dist/local-build 下的隔离实例。
--skip-build  使用已有的 release exe，不重新构建。
--install     完全退出 Codex++ 后替换已安装的 exe，保留备份，不启动。
若需从隔离管理器手动启动 Codex Desktop，请在「高级 → 手动启动」指定 Debug ${ports.debug}、Helper ${ports.gateway}。`;

const processes = String.raw`
$names = @('codex-plus-plus', 'codex-plus-plus-manager')
$processes = @(Get-Process | Where-Object { $_.ProcessName -in $names })
`;
const stopLocal = processes + String.raw`
$target = [IO.Path]::GetFullPath($env:CODEX_PLUS_RELAUNCH_EXE)
foreach ($process in $processes) {
    if (-not [string]::Equals($process.Path, $target, [StringComparison]::OrdinalIgnoreCase)) { continue }
    try {
        # 保留进程句柄再核对路径，避免按已复用的 PID 停掉其他实例。
        $null = $process.Handle
        $process.Refresh()
        if ($process.HasExited -or -not [string]::Equals($process.Path, $target, [StringComparison]::OrdinalIgnoreCase)) { continue }
        $process.Kill()
        if (-not $process.WaitForExit(10000)) { throw "本地进程未退出：$($process.Id)" }
    } catch {
        if (-not $process.HasExited) { throw }
    } finally {
        $process.Dispose()
    }
}
`;
const requireStopped = processes + String.raw`
if ($processes.Count) {
    $running = ($processes | ForEach-Object { "$($_.ProcessName).exe (PID $($_.Id))" }) -join ', '
    throw "请先从系统托盘退出 Codex++，并关闭仍在使用它的子进程：$running"
}
`;
const installLocations = String.raw`
$uninstallPaths = @(
    'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall',
    'HKLM:\Software\Microsoft\Windows\CurrentVersion\Uninstall',
    'HKLM:\Software\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall'
)
$locations = @(foreach ($parent in $uninstallPaths) {
    foreach ($name in @('CodexPlusPlus', 'Codex++')) {
        $key = Join-Path $parent $name
        if (Test-Path -LiteralPath $key) { (Get-Item -LiteralPath $key).GetValue('InstallLocation') }
    }
})
ConvertTo-Json -InputObject $locations -Compress
`;

function powershell(source, extraEnv = {}) {
  const exe = path.join(process.env.SystemRoot, "System32", "WindowsPowerShell", "v1.0", "powershell.exe");
  const command = "$ErrorActionPreference = 'Stop'\n[Console]::OutputEncoding = [Text.Encoding]::UTF8\ntry {\n"
    + source + "\n} catch { [Console]::Error.WriteLine($_.Exception.Message); exit 1 }";
  const encoded = Buffer.from(command, "utf16le").toString("base64");
  return execFileSync(exe, ["-NoProfile", "-NonInteractive", "-EncodedCommand", encoded], {
    env: { ...process.env, ...extraEnv },
    encoding: "utf8",
    stdio: ["ignore", "pipe", "pipe"],
    windowsHide: true,
  }).trim();
}

function entry(file) {
  try {
    return lstatSync(file);
  } catch (error) {
    if (error.code !== "ENOENT") throw error;
  }
}

function ensureDirectory(dir) {
  if (!entry(dir)) mkdirSync(dir);
  if (!lstatSync(dir).isDirectory()) throw new Error(`不是普通目录：${dir}`);
}

function readLocalJson(file) {
  if (!entry(file)?.isFile()) throw new Error(`不是普通文件：${file}`);
  const raw = readFileSync(file, "utf8");
  try {
    const value = JSON.parse(raw);
    if (value && typeof value === "object" && !Array.isArray(value)) return value;
  } catch {
    // JSON.parse 的错误可能包含配置原文。
  }
  throw new Error(`不是有效的 JSON 对象：${file}`);
}

export function installedExe(locations, localAppData) {
  const fallback = localAppData && path.join(localAppData, "Programs", "Codex++");
  for (const dir of [...locations, fallback]) {
    if (typeof dir !== "string" || !path.isAbsolute(dir.trim())) continue;
    const exe = path.join(dir.trim(), exeName);
    if (entry(exe)?.isFile()) return realpathSync(exe);
  }
  throw new Error("未在卸载注册表 InstallLocation 或 %LOCALAPPDATA%\\Programs\\Codex++ 下找到已安装的 exe。");
}

function localEnvironment(localDir) {
  const state = path.join(localDir, "windows-state");
  const codexHome = path.join(localDir, "codex-home");
  const sqliteHome = path.join(localDir, "codex-sqlite");
  const electron = path.join(localDir, "codex-desktop");
  const webview = path.join(localDir, "webview");
  for (const dir of [state, codexHome, sqliteHome, electron, webview]) ensureDirectory(dir);

  const status = path.join(state, "latest-status.json");
  const settings = path.join(state, "settings.json");
  // 管理器会按 latest-status 探测既有 Codex，不能回落到正式实例的默认 CDP 端口。
  if (!entry(status)) {
    writeFileSync(status, JSON.stringify({
      status: "stopped", message: "隔离的 Windows 本地开发实例", started_at_ms: 0,
      debug_port: ports.debug, helper_port: ports.gateway, codex_app: null, aumid: null,
    }, null, 2) + "\n", { flag: "wx" });
  } else {
    const saved = readLocalJson(status);
    const port = saved.debug_port;
    if (typeof saved.status !== "string" || typeof saved.message !== "string" ||
        !Number.isSafeInteger(saved.started_at_ms) || saved.started_at_ms < 0 ||
        !Number.isInteger(port) || port <= 0 || port > 65535 || port === 9229) {
      throw new Error(`隔离实例的状态文件无效或缺少独立的调试端口：${status}`);
    }
  }

  // Windows 打包版从启动参数取独立用户目录，单设 Electron 环境变量不够。
  const saved = entry(settings) ? readLocalJson(settings) : {};
  const args = saved.codexExtraArgs ?? [];
  if (!Array.isArray(args) || args.some((arg) => typeof arg !== "string")) {
    throw new Error(`codexExtraArgs 必须是字符串数组：${settings}`);
  }
  const userDataArg = `--user-data-dir=${electron}`;
  const found = args.map((arg) => arg.trim()).filter((arg) => /^--user-data-dir(?:=|\s|$)/i.test(arg));
  if (found.length && (found.length !== 1 || found[0] !== userDataArg)) {
    throw new Error(`隔离实例的配置包含其他 --user-data-dir：${settings}`);
  }
  if (!found.length) {
    writeFileSync(settings, JSON.stringify({ ...saved, codexExtraArgs: [...args, userDataArg] }, null, 2) + "\n");
  }

  const overrides = {
    CODEX_PLUS_STATE_DIR: state,
    CODEX_HOME: codexHome,
    CODEX_SQLITE_HOME: sqliteHome,
    CODEX_ELECTRON_USER_DATA_PATH: electron,
    CODEX_PLUS_MULTI_INSTANCE: "1",
    WEBVIEW2_USER_DATA_FOLDER: webview,
    CODEX_PLUS_MANAGER_GUARD_PORT: String(ports.manager),
    CODEX_PLUS_LAUNCHER_GUARD_PORT: String(ports.launcher),
    CODEX_PLUS_PROTOCOL_PROXY_PORT: String(ports.gateway),
  };
  const ignored = new Set([
    ...Object.keys(overrides), "CODEX_PLUS_GUARD_PORT", "CODEX_PLUS_GUARD_PORT_OFFSET", "WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS",
  ]);
  const inherited = Object.fromEntries(Object.entries(process.env).filter(([name]) => !ignored.has(name.toUpperCase())));
  return { ...inherited, ...overrides };
}

function powershellLiteral(value) {
  return `'${value.replace(/['‘’‚‛]/g, "$&$&")}'`;
}

function replaceExe(source, target, install) {
  const suffix = `${new Date().toISOString().replace(/[:.]/g, "-")}-${randomUUID()}`;
  const staging = `${target}.${suffix}.pending`;
  copyFileSync(source, staging, constants.COPYFILE_EXCL);
  try {
    let rollback = null;
    if (install) {
      powershell(requireStopped);
      const backup = `${target}.bak-${suffix}`;
      copyFileSync(target, backup, constants.COPYFILE_EXCL);
      console.log(`原 exe 备份：${backup}`);
      rollback = `Copy-Item -LiteralPath ${powershellLiteral(backup)} -Destination ${powershellLiteral(target)} -Force`;
      powershell(requireStopped);
    }
    // 同目录暂存：拷贝未完成或目标仍锁定时，不截断旧 exe。
    renameSync(staging, target);
    if (rollback) console.log(`回滚（完全退出 Codex++ 后，在 PowerShell 执行）：\n${rollback}`);
  } catch (error) {
    try { unlinkSync(staging); } catch {}
    throw error;
  }
}

async function main(args) {
  if (args.some((arg) => !["--install", "--skip-build", "--help", "-h"].includes(arg))) throw new Error(usage);
  if (args.includes("--help") || args.includes("-h")) { console.log(usage); return; }
  if (process.platform !== "win32") throw new Error("此脚本仅支持 Windows。");

  const root = realpathSync(fileURLToPath(new URL("../../", import.meta.url)));
  const localDir = path.join(root, "dist", "local-build");
  const targetDir = process.env.CARGO_TARGET_DIR || process.env.CARGO_BUILD_TARGET_DIR || "target";
  const source = path.resolve(root, targetDir, "release", exeName);
  const install = args.includes("--install");
  const target = install
    ? installedExe(JSON.parse(powershell(installLocations)), process.env.LOCALAPPDATA)
    : path.join(localDir, exeName);
  if (install) {
    const relative = path.relative(localDir, target);
    if (!relative.startsWith(`..${path.sep}`) && !path.isAbsolute(relative)) {
      throw new Error(`拒绝将隔离实例当作正式安装：${target}`);
    }
    powershell(requireStopped);
  }

  if (!args.includes("--skip-build")) {
    const options = { stdio: "inherit" };
    execFileSync(path.join(process.env.SystemRoot, "System32", "cmd.exe"), ["/d", "/c", "npm.cmd run vite:build"], {
      ...options, cwd: path.join(root, "apps", "codex-plus-manager"),
    });
    execFileSync("cargo", ["build", "--release", "-p", "codex-plus-manager", "--bin", "codex-plus-plus"], { ...options, cwd: root });
  }
  if (!entry(source)?.isFile()) throw new Error(`未找到 release exe：${source}`);
  if (realpathSync(source).toLowerCase() === target.toLowerCase()) throw new Error(`构建产物与部署目标相同：${target}`);

  if (install) {
    powershell(requireStopped);
    replaceExe(source, target, true);
    console.log(`已替换 ${target}。请用原快捷方式启动。`);
    return;
  }

  ensureDirectory(path.dirname(localDir));
  ensureDirectory(localDir);
  if (entry(target) && !lstatSync(target).isFile()) throw new Error(`不是普通文件：${target}`);
  powershell(stopLocal, { CODEX_PLUS_RELAUNCH_EXE: target });
  const env = localEnvironment(localDir);
  replaceExe(source, target, false);
  const child = spawn(target, [], { cwd: localDir, env, detached: true, stdio: "ignore", windowsHide: true });
  await new Promise((resolve, reject) => child.once("spawn", resolve).once("error", reject));
  child.unref();
  console.log(`已启动隔离实例 PID ${child.pid}：${target}`);
  console.log(`状态目录：${env.CODEX_PLUS_STATE_DIR}`);
  console.log(`管理器守卫 ${ports.manager}，启动器守卫 ${ports.launcher}，网关 ${ports.gateway}，初始 Codex 调试端口 ${ports.debug}。`);
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  main(process.argv.slice(2)).catch((error) => {
    console.error(error.stderr?.trim() || error.message);
    process.exitCode = 1;
  });
}
