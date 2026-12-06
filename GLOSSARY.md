# CodexPlusPlus fork

上游 CodexPlusPlus 的个人 fork，在跟进上游发版的同时维护自己的功能（如 Trae CN 接入）。

## 分支与同步

**上游**：
`BigPizzaV3/CodexPlusPlus`，fork 的来源。
_Avoid_: 原仓库、主仓库

**上游镜像**：
与上游 `main` 完全一致、只快进的分支。
_Avoid_: 主分支

**集成分支**：
装着 fork 全部改动的长期分支，fork 的默认分支。
_Avoid_: 功能分支、主线、main

**同步分支**：
合并一个上游发版 tag 用的临时分支。
_Avoid_: 合并分支

**工作分支**：
一项修复或功能的临时分支，合回集成分支后删除。
_Avoid_: 特性分支

**同步记录**：
一次同步上游的冲突、处理和测试归因说明。
_Avoid_: 合并日志
