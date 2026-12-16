# 已知测试失败

本机 Windows 在 `6f36ae305` 上跑全量 Rust 测试后，仅列出本轮失败。单跑通过代表这次没有稳定复现。此前各版见文件历史。

| 测试 | 归因 | 依据 | 最近一次 |
|---|---|---|---|
| `computer_use::tests::devin_servers_live_under_mcp_servers` | 不稳定（单跑通过） | 当前单跑 ok，纯 v2.9.12 单跑 ok | v2.9.12 |
| `computer_use::tests::server_entry_is_stable` | 不稳定（单跑通过） | 当前单跑 ok，纯 v2.9.12 单跑 ok | v2.9.12 |
| `claude_localization::tests::hung_probe_is_terminated_and_reaped_instead_of_timing_out_only_in_ui` | 不稳定（单跑通过） | 当前单跑 ok，纯 v2.9.12 单跑 ok | v2.9.12 |
| `claude_localization::tests::build_copy_py_prefers_asar_over_placeholder_ion_dir` | 上游同现，本机 Python 入口 | 两侧的 WindowsApps `python3` 返回 9009；fork 用 Python 3.14.5 复测通过 | v2.9.12 |
| `extension_gateway::response_middleware_failures_pass_the_rest_through` | 不稳定（单跑通过） | 当前单跑 ok，纯 v2.9.12 单跑 ok | v2.9.12 |
