# 追加式树状 JSONL 会话日志作为唯一上下文真值

Date: 2026-12-26

我们决定将持久化会话存储为工作区外部（`$XDG_DATA_HOME/oops/sessions/<workspace_hash>/`）的追加式 JSONL 文件，每条消息与每次上下文压缩均写入带 `id` 与 `parent_id` 的不可变节点；每次模型请求仅由会话固定的 `system_prompt` 加当前活跃分支本地重建，不依赖模型服务端的远端会话状态（如 OpenAI Responses 的 `store` / `previous_response_id`），也不在压缩或分叉时原地改写旧记录。

## Considered Options

- **依赖服务端会话 ID（`previous_response_id`）**：无法跨模型协议（Anthropic / OpenAI Chat）通用，且本地分叉（`/fork`）与离线审计无法还原真实请求上下文。
- **原地覆写单文件 JSON 或在压缩时删除早期记录**：进程崩溃时有损坏整份历史的风险，且压缩后无法切回早期节点探索替代方案。
- **嵌入式关系数据库（如 SQLite）**：引入额外二进制依赖与迁移复杂度，不如纯文本逐行 JSONL 便于外部脚本审查及崩溃末尾半行截断修复。

## Consequences

- `/fork <entry_id>` 仅在内存中移动活跃分支头，只有在新分支产生新节点时才追加写盘；因此切换分支后若未产生新节点即退出，`--resume` 重新打开时会默认停在文件末尾的最后一条节点。
