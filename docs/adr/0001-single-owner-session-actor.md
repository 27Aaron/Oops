# 单所有者 SessionActor 与有界双工消息通道

Date: 2026-12-26

`oops` 需要同时支撑全屏 TUI、行式 REPL、无头单次执行与 `stdio` JSON-RPC 2.0 四种前端，且运行期存在流式输出、人工审批暂停、中途转向（`Steer`）和取消信号的并发交错。我们决定让单一 Tokio 任务 `SessionActor` 独占全部会话可变状态（`SessionTimeline`、`PermissionPolicy`、回合队列），所有前端仅通过有界 `Command`（容量 32）与 `Event`（容量 256）通道与之交互，禁止跨层共享 `Arc<Mutex<SessionState>>`。这样可以在单一串行事件循环内无锁维护消息配对与持久化顺序，并使四种前端严格共享同一套状态机契约。

## Considered Options

- **`Arc<Mutex<SessionState>>` 共享状态**：前端直接读写历史与权限状态容易在 `.await` 边界引入锁竞争或不一致的中间视图，也无法直接映射为 `oops serve` 的外部进程边界。
- **前端回调 Trait 注入引擎**：会将 UI 阻塞与渲染生命周期耦合进引擎执行栈，难以统一处理取消抢占与队列背压。

## Consequences

- 关闭会话（`SessionHandle::shutdown*`、TUI 退出、`oops serve` 关机）发送 `Command::Shutdown` 时，调用方必须在超时预算内并发消费 `Event` 通道（或冲刷 `stdout`），防止引擎因 `Event` 通道写满阻塞而无法接收关机指令。
