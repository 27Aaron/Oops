use std::str::FromStr;
use std::time::Duration;

use oops_proto::{BranchNode, EntryId, PermissionMode};
use tokio::sync::mpsc;

pub(crate) const SHUTDOWN_SEND_TIMEOUT: Duration = Duration::from_millis(300);

pub(crate) struct CtrlCListener {
    pub(crate) rx: mpsc::Receiver<()>,
    stop_tx: mpsc::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

impl CtrlCListener {
    pub(crate) fn spawn() -> Self {
        let (tx, rx) = mpsc::channel(4);
        let (stop_tx, mut stop_rx) = mpsc::channel(1);
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = stop_rx.recv() => break,
                    res = tokio::signal::ctrl_c() => {
                        if res.is_err() || tx.send(()).await.is_err() {
                            break;
                        }
                    }
                }
            }
        });
        Self { rx, stop_tx, task }
    }

    pub(crate) async fn shutdown(self) {
        drop(self.stop_tx);
        let _ = self.task.await;
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SlashCommand {
    Exit,
    Clear,
    Compact,
    Tree,
    Fork(EntryId),
    Mode(PermissionMode),
    Error(String),
}

/// 统一解析 REPL 与 TUI 的交互式 `/` 命令，确保参数个数校验与 usage 提示一致。
pub(crate) fn parse_slash_command(trimmed: &str, allow_clear: bool) -> Option<SlashCommand> {
    let mut parts = trimmed.split_whitespace();
    match parts.next()? {
        "/exit" | "/quit" => {
            if parts.next().is_some() {
                Some(SlashCommand::Error("usage: /exit".into()))
            } else {
                Some(SlashCommand::Exit)
            }
        }
        "/clear" if allow_clear => {
            if parts.next().is_some() {
                Some(SlashCommand::Error("usage: /clear".into()))
            } else {
                Some(SlashCommand::Clear)
            }
        }
        "/compact" => {
            if parts.next().is_some() {
                Some(SlashCommand::Error("usage: /compact".into()))
            } else {
                Some(SlashCommand::Compact)
            }
        }
        "/tree" => {
            if parts.next().is_some() {
                Some(SlashCommand::Error("usage: /tree".into()))
            } else {
                Some(SlashCommand::Tree)
            }
        }
        "/fork" => match (parts.next(), parts.next()) {
            (Some(target), None) => match EntryId::parse(target) {
                Ok(id) => Some(SlashCommand::Fork(id)),
                Err(err) => Some(SlashCommand::Error(err)),
            },
            _ => Some(SlashCommand::Error("usage: /fork <entry_id>".into())),
        },
        "/mode" => match (parts.next(), parts.next()) {
            (Some(arg), None) => match PermissionMode::from_str(arg) {
                Ok(mode) => Some(SlashCommand::Mode(mode)),
                Err(err) => Some(SlashCommand::Error(err)),
            },
            _ => Some(SlashCommand::Error(
                "usage: /mode <default|auto-edit|yolo>".into(),
            )),
        },
        _ => None,
    }
}

pub(crate) fn format_tree_node(node: &BranchNode) -> String {
    let mark = if node.is_head { "*" } else { " " };
    let parent = node
        .parent_id
        .as_ref()
        .map(|p| p.as_str())
        .unwrap_or("root");
    format!("{mark} {} <- {parent}: {}", node.id, node.preview)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_shared_slash_commands_and_rejects_extra_args() {
        assert_eq!(
            parse_slash_command("/exit", false),
            Some(SlashCommand::Exit)
        );
        assert_eq!(
            parse_slash_command("/quit", false),
            Some(SlashCommand::Exit)
        );
        assert_eq!(
            parse_slash_command("/quit extra", true),
            Some(SlashCommand::Error("usage: /exit".into()))
        );
        assert_eq!(parse_slash_command("/clear", false), None);
        assert_eq!(
            parse_slash_command("/clear", true),
            Some(SlashCommand::Clear)
        );
        assert_eq!(
            parse_slash_command("/clear extra", true),
            Some(SlashCommand::Error("usage: /clear".into()))
        );
        assert_eq!(
            parse_slash_command("/compact", false),
            Some(SlashCommand::Compact)
        );
        assert_eq!(
            parse_slash_command("/tree", false),
            Some(SlashCommand::Tree)
        );
        assert_eq!(
            parse_slash_command("/fork e42", false),
            Some(SlashCommand::Fork(EntryId::parse("e42").unwrap()))
        );
        assert_eq!(
            parse_slash_command("/mode yolo", false),
            Some(SlashCommand::Mode(PermissionMode::Yolo))
        );
        assert!(matches!(
            parse_slash_command("/fork", false),
            Some(SlashCommand::Error(_))
        ));
        assert!(matches!(
            parse_slash_command("/fork a b", false),
            Some(SlashCommand::Error(_))
        ));
        assert!(matches!(
            parse_slash_command("/mode", false),
            Some(SlashCommand::Error(_))
        ));
        assert_eq!(parse_slash_command("hello world", true), None);
    }

    #[test]
    fn formats_tree_node_with_head_marker_and_parent() {
        let root = BranchNode {
            id: EntryId::from_seq(1),
            parent_id: None,
            role: None,
            preview: "first".into(),
            is_head: false,
            is_compaction: false,
        };
        let child = BranchNode {
            id: EntryId::from_seq(2),
            parent_id: Some(EntryId::from_seq(1)),
            role: None,
            preview: "second".into(),
            is_head: true,
            is_compaction: false,
        };
        assert_eq!(format_tree_node(&root), "  e-1 <- root: first");
        assert_eq!(format_tree_node(&child), "* e-2 <- e-1: second");
    }
}
