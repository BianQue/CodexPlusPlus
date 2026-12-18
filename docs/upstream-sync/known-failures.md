# 已知测试失败

本机 Windows 在 `de5bbd43e` 上跑全量 Rust 测试后，仅列出本轮失败。单跑通过表示本轮未稳定复现。此前各版见文件历史。

| 测试 | 归因 | 依据 | 最近一次 |
|---|---|---|---|
| `claude_localization::tests::build_copy_py_prefers_asar_over_placeholder_ion_dir` | 纯上游同现，本机 Python 入口 | 两侧在同机均失败；`python3` 指向 WindowsApps 别名。上一版用真实 Python 复测通过，本轮未换解释器复测 | v2.9.13 |
| `claude_localization::tests::hung_probe_is_terminated_and_reaped_instead_of_timing_out_only_in_ui` | 不稳定（单跑通过） | 本机全量超过 2 秒；同步分支与纯 v2.9.13 单跑均通过 | v2.9.13 |
| `extension_gateway::response_middleware_failures_pass_the_rest_through` | 不稳定（单跑通过） | 本机全量超过 5 秒；同步分支与纯 v2.9.13 单跑均通过 | v2.9.13 |
