# 同步上游

这份文档是把上游发版 tag 合进 fork 集成分支 `fork-integration` 的固定步骤。分支角色见 `AGENTS.md`「提交与合入」，术语见 `GLOSSARY.md`。每次同步按顺序逐条做。

## 步骤

1. **对齐镜像。** 抓取 `origin` 及 tag，本地 `main`、`fork/main` 快进到 `origin/main`。
2. **开同步分支。** 从 `fork-integration` 拉 `sync/vX.Y.Z`，执行 `git merge --no-ff vX.Y.Z`。合的是上游发版 tag，不合 `origin/main`。
3. **解决冲突。** 冲突按上一份同步记录的冲突语义逐项重判，不复用旧冲突块。生成产物不手改：先运行 `node scripts/assemble-provider-editing.mjs`，再运行 `node scripts/assemble-renderer-inject.mjs`。
4. **补齐新字段。** 上游给共享结构体（如 `ProviderInput`、`RelayProfile`）加了字段时，fork 的测试夹具没有文本冲突，但会编译失败。照编译错误补上字段。
5. **核对 fork 改动量。** 对比合并前后 fork 相对上游的改动，`git diff --stat <旧 tag> <合并前>` 对照 `git diff --stat vX.Y.Z <合并后>`。文件数和增删行数应当一致，有差异要逐项说明。
6. **处理在途工作分支。** 还开着的 `feat/*`、`fix/*` 分支，用 `--no-ff` 合进同步分支，按同样方式处理冲突。如果上游已经包含了某个分支的改动，在同步记录里写明，同步完成后删除该分支。
7. **测试。**
   - Rust：`cargo test --workspace --no-fail-fast 2>&1 | tee <日志>`。日志必须连 stderr 一起存。
   - 前端：在 `apps/codex-plus-manager` 下运行 `npm test` 和 `npm run check`（即 `tsc --noEmit`）。
   - 给 cargo 失败归因：在日志对应的提交上运行 `node scripts/fork/attribute-test-failures.mjs <日志> --tag vX.Y.Z --log-commit <该提交>`，把结果和 `known-failures.md` 对照。
   - 归因为本 fork 的失败，在同步分支上修掉，再重跑这一步。
8. **写同步记录。** 在本目录写 `YYYY-MM-DD-<主题>-vX.Y.Z.md`，内容包括固定提交、冲突处理、测试归因、遗留问题。同时更新 `known-failures.md`。
9. **构建。** 推送同步分支，在 `ci/windows-trae-release` 分支上运行 `pr-build.yml`：
   - `source_sha` 填实测提交的完整 40 位小写哈希。
   - `rust_test_filter` 留空，保留全量测试。
   - 如果上游自身的测试在 CI 上失败导致构建中止，把失败记进同步记录，交给用户决定。

   把构建的 run 链接和产物写回同步记录。
10. **交用户确认。** 把合并结果、冲突清单、测试归因、构建结果交给用户，等用户确认。
11. **收尾。** 用户确认后，`fork-integration` 快进到同步分支并推送，然后删除本地和 fork 上的同步分支。
