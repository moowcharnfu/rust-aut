# 项目级 AI 协作规范

## 用户长期记忆（2026-12-28）
- 禁止开启多个子代理（sub-agent / spawn_agent），所有任务由当前主代理独立完成。
- 禁止在本机执行构建与编译型检查（`cargo build` / `cargo check` / `cargo test` / `cargo clippy` / `cargo fmt` 等一律不在本机运行）；三平台各自的编译与单测验证通过远端 GitHub Actions 矩阵完成，或交由用户在对应目标机器执行。
