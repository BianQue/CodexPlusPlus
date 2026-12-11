# 已知测试失败

这份清单记录同步上游时本机（Windows）`cargo test --workspace --no-fail-fast` 里已经归因的失败。每次同步跑完测试后对照它：清单里没有的失败要先归因，再补进来；已经不再失败的条目要删掉。

| 测试 | 归因 | 依据 | 最近一次 |
|---|---|---|---|
| `claude_localization::tests::build_copy_py_prefers_asar_over_placeholder_ion_dir` | 上游 | 纯 v2.9.11 上也失败 | v2.9.11 |
| `computer_use::tests::server_entry_is_stable` | 上游/不稳定 | 纯 v2.9.7 上失败；v2.9.11 单跑通过 | v2.9.11 |
| `connect::app_server::tests::selected_project_read_failure_preserves_contact_mapping` | 上游 | 纯 v2.9.7 上也失败 | v2.9.7 |
| `multi_worker::tests::absence_image_missing_installation_does_not_block_native_neighbor_ports` | 上游 | 纯 v2.9.7 上也失败 | v2.9.7 |
| `multi_worker::windows_process_tree::native_tests::stopped_receipt_scope_preserves_neighbor_ports_but_rejects_same_data_replacement` | 上游/本机环境 | Windows 基线 `a4c54a2f` 同样失败 | feat/multi-agent-verifier 2026-12-07 |
| `windows_integration::listener_owner_tests::native_loopback_listener_owner_is_captured_by_handle_and_checked_against_image` | 上游 | 纯 v2.9.7 上也失败 | v2.9.7 |
| `agent_collaboration::executor::tests::antigravity_cancellation_and_timeout_stop_owned_descendants` | 不稳定 | 单独重跑通过 | v2.9.7 |
| `history_turn_recovery::tests::scheduling_returns_without_waiting_for_the_frontend_result` | 不稳定 | 单独重跑通过 | v2.9.7 |
| `extension_gateway::response_middleware_failures_pass_the_rest_through` | 不稳定 | 单独重跑通过 | v2.9.7 |
| `dsh_plugins::dsh_events_and_system_prompt_run_through_companion_extension` | 不稳定 | 单独重跑通过 | v2.9.7 |
| `computer_use::tests::custom_status_follows_the_custom_file` | 不稳定 | 单独重跑通过 | v2.9.11 |
| `skills::tests::moving_directory_supports_long_windows_paths` | 不稳定 | 单独重跑通过 | fork-integration 2026-12-06 |
| `skills::tests::shared_source_with_different_state_paths_invalidates_old_download` | 不稳定 | 单独重跑通过 | fork-integration 2026-12-06 |
| `commands::tests::multi_instance_missing_receipt_uses_native_birth_scan_and_port_ownership_checks`（manager） | 未知 | 单独跑也失败；未在纯上游对照，推断是本机端口环境问题 | v2.9.7 |
| `claude_hooks::tests::devin_events_only_install_stop` | 不稳定 | 纯 v2.9.7 上也失败；2026-12-07 单独重跑通过 | v2.9.7 |
| `computer_use::tests::install_and_uninstall_claude_json` | 不稳定 | 纯 v2.9.7 上也失败；v2.9.11 单跑通过 | v2.9.11 |
| `claude_localization::tests::hung_probe_is_terminated_and_reaped_instead_of_timing_out_only_in_ui` | 不稳定 | 纯 v2.9.7 上也失败；v2.9.11 单跑通过 | v2.9.11 |
| `computer_use::tests::devin_servers_live_under_mcp_servers` | 不稳定 | 单独重跑通过 | v2.9.11 |
| `connect::tests::unanswered_polls_trigger_health_retry_and_recover` | 不稳定 | 单独重跑通过 | v2.9.11 |
| `remote_control::chat_notifications::tests::delivers_json_and_reports_application_errors_even_when_http_succeeds` | 不稳定 | 单独重跑通过 | v2.9.11 |
| `multi_worker::windows_process_tree::native_tests::already_exited_root_is_a_successful_stop_without_adopting_other_processes` | 不稳定 | 单独重跑通过 | v2.9.11 |

不同次运行的失败集合会变。在 v2.9.7 同步时，不带 `--no-fail-fast` 的一次运行还出现过其它几个 `computer_use`、`multi_worker` 和 `skills` 失败。
