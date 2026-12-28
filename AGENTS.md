# AGENTS.md

本檔提供 Claude Code / Codex 在本 repo 工作時的指引；CLAUDE.md 是本檔的 symlink。

claudecat 放進共用 Turso 的表一律 `claudecat_` 前綴；本機 SQLite 不在此限。

## 部署前要在 Mac 上測

GitHub 的 CI 只跑 Ubuntu，**CI 綠了不代表 Mac 測過**。部署前兩項都要過：

1. 連到艦隊自己的 Mac 跑完整測試，0 失敗，測的內容要和部署的 commit 相同。在 gpu 上執行 `~/a/claudecat-work/mactest.sh <worktree>`。Mac 連不上或太忙就等它，不要跳過。
2. 同一個 commit 的 CI 三個值 `format_exit`、`clippy_exit`、`tests_exit` 都是 0。

只改文件、測試或 CI 而不部署時，不用跑第 1 項。
