mod interactive;
mod render;
mod repl;
mod run;
mod serve;
#[cfg(test)]
mod test_support;
mod tui;

use std::io::{self, Write};
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand};
use oops_agent::{
    ConfigOverrides, SessionConfig, SessionStore, WorkspaceRoot, build_provider,
    load_provider_config, try_load_workspace_instructions,
};
use oops_proto::{PermissionMode, ProviderKind, SecretString, SessionId};

fn parse_secret_string(raw: &str) -> Result<SecretString, std::convert::Infallible> {
    Ok(SecretString::new(raw))
}

#[derive(Debug, Parser)]
#[command(name = "oops", version, about = "Minimal Rust coding agent")]
struct Cli {
    #[command(flatten)]
    provider: ProviderArgs,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Args)]
struct ProviderArgs {
    #[arg(long, global = true)]
    profile: Option<String>,

    /// 模型协议：anthropic | openai-responses | openai-chat
    #[arg(long, global = true)]
    provider: Option<ProviderKind>,

    #[arg(long, global = true)]
    base_url: Option<String>,

    #[arg(long, global = true)]
    model: Option<String>,

    #[arg(long, global = true, value_parser = parse_secret_string)]
    api_key: Option<SecretString>,

    #[arg(long, global = true)]
    max_tokens: Option<u32>,

    #[arg(long, global = true)]
    thinking_budget: Option<u32>,

    /// 按会话 ID 恢复已有会话
    #[arg(long, global = true, conflicts_with = "no_session")]
    resume: Option<SessionId>,

    /// 禁用 JSONL 会话落盘
    #[arg(long, global = true, conflicts_with = "resume")]
    no_session: bool,

    /// 权限模式：default | auto-edit | yolo
    #[arg(long, global = true, default_value = "default")]
    permission_mode: PermissionMode,

    /// 等价于 --permission-mode yolo
    #[arg(long, global = true)]
    yolo: bool,
}

impl ProviderArgs {
    fn effective_permission_mode(&self) -> PermissionMode {
        if self.yolo {
            PermissionMode::Yolo
        } else {
            self.permission_mode
        }
    }
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// 单次无头执行并流式输出结果
    Run {
        prompt: String,
        /// 按 NDJSON 输出全部事件流
        #[arg(long)]
        json: bool,
    },
    /// 纯文本多轮交互 REPL
    Repl,
    /// 启动 stdio JSON-RPC 2.0 无头服务
    Serve,
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    match run_cli(cli).await {
        Ok(code) => code,
        Err(msg) => {
            let _ = writeln!(io::stderr(), "error: {msg}");
            ExitCode::FAILURE
        }
    }
}

async fn run_cli(cli: Cli) -> Result<ExitCode, String> {
    let cwd = std::env::current_dir().map_err(|err| format!("failed to get cwd: {err}"))?;
    let permission_mode = cli.provider.effective_permission_mode();
    let overrides = ConfigOverrides {
        profile: cli.provider.profile,
        provider: cli.provider.provider,
        base_url: cli.provider.base_url,
        model: cli.provider.model,
        api_key: cli.provider.api_key,
        max_tokens: cli.provider.max_tokens,
        thinking_budget: cli.provider.thinking_budget,
    };

    let resolved = load_provider_config(&cwd, &overrides).map_err(|err| err.to_string())?;
    let provider = build_provider(&resolved).map_err(|err| err.to_string())?;
    let workspace = WorkspaceRoot::new(&cwd).map_err(|err| err.to_string())?;
    let instructions = match try_load_workspace_instructions(&workspace) {
        Ok(text) => text,
        Err(err) => {
            let _ = writeln!(io::stderr(), "warning: failed to load AGENTS.md: {err}");
            None
        }
    };
    let mut session_cfg = SessionConfig::from_provider_config_with_instructions(
        &resolved,
        workspace.clone(),
        instructions.as_deref(),
    );
    session_cfg.permission_mode = permission_mode;

    if !cli.provider.no_session {
        let store = SessionStore::default_root().map_err(|err| err.to_string())?;
        session_cfg.timeline = if let Some(resume_id) = cli.provider.resume {
            store
                .open(&workspace, &resume_id)
                .map_err(|err| err.to_string())?
        } else {
            store
                .create(&workspace, resolved.model())
                .map_err(|err| err.to_string())?
        };
    }

    match cli.command {
        Some(Commands::Run { prompt, json }) => {
            run::run_once(provider, session_cfg, prompt, json).await
        }
        Some(Commands::Repl) => repl::run_repl(provider, session_cfg).await,
        Some(Commands::Serve) => serve::run_serve(provider, session_cfg).await,
        None => tui::run_tui(provider, session_cfg, resolved.model().to_owned()).await,
    }
}

#[cfg(test)]
mod tests {
    use oops_agent::spawn_session;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};

    use super::*;
    use crate::test_support::{TestDir, make_session_config, spawn_mock_provider, sse_text_body};

    #[test]
    fn parses_permission_mode_and_yolo_flags() {
        let cli = Cli::try_parse_from([
            "oops",
            "--permission-mode",
            "auto-edit",
            "--resume",
            "sess-1",
            "run",
            "hello",
            "--json",
        ])
        .unwrap();
        assert_eq!(
            cli.provider.effective_permission_mode(),
            PermissionMode::AutoEdit
        );
        assert_eq!(
            cli.provider.resume.as_ref().map(SessionId::as_str),
            Some("sess-1")
        );
        assert!(Cli::try_parse_from(["oops", "--resume", "../escape", "repl"]).is_err());
        assert!(Cli::try_parse_from(["oops", "--resume", "", "repl"]).is_err());

        let yolo = Cli::try_parse_from(["oops", "--yolo", "repl"]).unwrap();
        assert_eq!(
            yolo.provider.effective_permission_mode(),
            PermissionMode::Yolo
        );

        let default_tui = Cli::try_parse_from(["oops"]).unwrap();
        assert!(default_tui.command.is_none());
    }

    #[test]
    fn rejects_conflicting_no_session_and_resume_and_redacts_api_key_debug() {
        let conflict =
            Cli::try_parse_from(["oops", "--no-session", "--resume", "sess-1", "run", "hi"]);
        assert!(conflict.is_err());

        let cli = Cli::try_parse_from(["oops", "--api-key", "sk-super-secret", "repl"]).unwrap();
        let dbg = format!("{cli:?}");
        assert!(!dbg.contains("sk-super-secret"));
        assert!(dbg.contains("[REDACTED]"));
        assert_eq!(
            cli.provider.api_key.as_ref().map(SecretString::expose),
            Some("sk-super-secret")
        );
    }

    #[tokio::test]
    async fn run_serve_end_to_end_with_mock_provider_and_piped_eof() {
        let dir = TestDir::new("serve_e2e");
        let ws = dir.workspace();
        let provider = spawn_mock_provider(vec![
            sse_text_body("serve ok"),
            sse_text_body("follow up ok"),
        ])
        .await;
        let handle = spawn_session(provider, make_session_config(ws, PermissionMode::Default));

        let (mut stdin_w, stdin_r) = tokio::io::duplex(16 * 1024);
        let (stdout_w, mut stdout_r) = tokio::io::duplex(16 * 1024);

        let serve_task = tokio::spawn(async move {
            serve::run_serve_with_io(
                handle,
                BufReader::new(stdin_r),
                stdout_w,
                std::future::pending::<()>(),
            )
            .await
        });

        stdin_w
            .write_all(
                br#"{"jsonrpc":"2.0","id":42,"method":"prompt","params":{"text":"ping"}}
{"jsonrpc":"2.0","id":43,"method":"follow_up","params":{"text":"pong"}}
"#,
            )
            .await
            .unwrap();
        stdin_w.shutdown().await.unwrap();

        let read_task = tokio::spawn(async move {
            let mut out = String::new();
            stdout_r.read_to_string(&mut out).await.unwrap();
            out
        });

        let code = serve_task.await.unwrap().unwrap();
        assert_eq!(code, ExitCode::SUCCESS);
        let out = read_task.await.unwrap();
        assert!(out.contains(r#""id":42"#));
        assert!(out.contains(r#""id":43"#));
        assert!(out.contains("serve ok"));
        assert!(out.contains("follow up ok"));
        assert!(out.contains(r#""type":"turn_completed""#));
    }

    #[test]
    fn try_load_workspace_instructions_surfaces_invalid_agents_md_error() {
        let dir = TestDir::new("agents_md_warn");
        let ws = dir.workspace();
        std::fs::write(dir.join("AGENTS.md"), [0xff, 0xfe]).unwrap();
        assert!(try_load_workspace_instructions(&ws).is_err());

        std::fs::write(dir.join("AGENTS.md"), "valid rules").unwrap();
        assert_eq!(
            try_load_workspace_instructions(&ws).unwrap().as_deref(),
            Some("valid rules")
        );
    }
}
