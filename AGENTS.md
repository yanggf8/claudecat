# AGENTS.md

本檔提供 Claude Code / Codex 在本 repo 工作時的指引；CLAUDE.md 是本檔的 symlink。

claudecat 放進共用 Turso 的表一律 `claudecat_` 前綴；本機 SQLite 不在此限。

## 部署條件

部署前兩項都要過，測的內容要和部署的 commit 相同。都在 gpu 上執行，會連過去跑：

1. 紅機（Linux）：`~/a/claudecat-work/redfull.sh <worktree>`，格式、clippy、完整測試都過，最後 `rc=0`。
2. 艦隊自己的 Mac：`~/a/claudecat-work/mactest.sh <worktree>`，clippy 和完整測試都過，0 失敗。

哪台連不上或太忙就等它，不要跳過。

**不等 GitHub 的 CI。** 它每天補跑一次 main 還沒綠過的最新 commit（只有 Ubuntu），也可以手動觸發。紅了就查原因，修好再照上面兩項部署。

只改文件、測試或 CI 而不部署時，不用跑第 2 項。
