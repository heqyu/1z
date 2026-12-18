---
name: commit-message
description: 根据当前暂存或工作区的改动，生成清晰、符合约定式提交规范的提交信息。
---

# Commit Message

1. 使用终端工具（`fastsh`，未启用时用 `bash`）读取 `git diff --staged`（没有暂存内容时读取 `git diff`）。
2. 输出一行不超过 72 个字符的标题（如 `feat(ui): add queue controls to composer`），并在下方用要点列出关键变更与影响范围。
