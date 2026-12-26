mod interactive;
mod render;
mod repl;
mod run;
mod serve;
#[cfg(test)]
mod test_support;
mod tui;

use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand};
use oops_agent::{
    ConfigOverrides, SessionConfig, SessionStore, WorkspaceRoot, build_provider,
    load_provider_config, try_load_workspace_instructions,
};
use oops_proto::{PermissionMode, ProviderKind, SessionId};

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
    #[arg(
        long,
        global = true,
        value_name = "PATH",
        help = "Explicit global config TOML path (overrides OOPS_CONFIG and XDG_CONFIG_HOME)"
    )]
    config: Option<PathBuf>,

    #[arg(
        long,
        global = true,
        value_name = "NAME",
        help = "Profile name from config.toml (overrides OOPS_PROFILE)"
    )]
    profile: Option<String>,

    #[arg(
        long,
        global = true,
        value_name = "PROVIDER",
        help = "Model wire protocol: anthropic | openai-responses | openai-chat"
    )]
    provider: Option<ProviderKind>,

    #[arg(
        long,
        global = true,
        value_name = "URL",
        help = "Provider API base URL (overrides OOPS_BASE_URL and provider env vars)"
    )]
    base_url: Option<String>,

    #[arg(
        long,
        global = true,
        value_name = "MODEL",
        help = "Model identifier (overrides OOPS_MODEL and profile model)"
    )]
    model: Option<String>,

    #[arg(
        long,
        global = true,
        value_name = "VAR",
        help = "Environment variable holding the API key"
    )]
    api_key_env: Option<String>,

    #[arg(
        long,
        global = true,
        value_name = "TOKENS",
        help = "Maximum output tokens per completion"
    )]
    max_tokens: Option<u32>,

    #[arg(
        long,
        global = true,
        value_name = "TOKENS",
        help = "Reasoning token budget (mapped to effort on OpenAI protocols)"
    )]
    thinking_budget: Option<u32>,

    #[arg(
        long,
        global = true,
        value_name = "SESSION_ID",
        conflicts_with = "no_session",
        help = "Resume an existing persisted session by ID"
    )]
    resume: Option<SessionId>,

    #[arg(
        long,
        global = true,
        conflicts_with = "resume",
        help = "Disable JSONL session persistence"
    )]
    no_session: bool,

    #[arg(
        long,
        global = true,
        value_name = "MODE",
        conflicts_with = "yolo",
        help = "Permission mode: default | auto-edit | yolo"
    )]
    permission_mode: Option<PermissionMode>,

    #[arg(
        long,
        global = true,
        conflicts_with = "permission_mode",
        help = "Shortcut for --permission-mode yolo"
    )]
    yolo: bool,
}

impl ProviderArgs {
    fn effective_permission_mode(&self) -> PermissionMode {
        if self.yolo {
            PermissionMode::Yolo
        } else {
            self.permission_mode.unwrap_or(PermissionMode::Default)
        }
    }
}

#[derive(Debug, Subcommand)]
enum Commands {
    #[command(about = "Execute a single headless prompt and stream output")]
    Run {
        #[arg(help = "User prompt to execute")]
        prompt: String,
        #[arg(long, help = "Emit the full Event stream as NDJSON")]
        json: bool,
    },
    #[command(about = "Start a line-oriented interactive REPL")]
    Repl,
    #[command(about = "Start a headless stdio JSON-RPC 2.0 server")]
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
        config_path: cli.provider.config,
        profile: cli.provider.profile,
        provider: cli.provider.provider,
        base_url: cli.provider.base_url,
        model: cli.provider.model,
        api_key_env: cli.provider.api_key_env,
        api_key: None,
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
    use clap::CommandFactory;
    use oops_agent::spawn_session;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};

    use super::*;
    use crate::test_support::{TestDir, make_session_config, spawn_mock_provider, sse_text_body};

    #[test]
    fn parses_permission_mode_yolo_and_config_flags() {
        let cli = Cli::try_parse_from([
            "oops",
            "--config",
            "/tmp/custom.toml",
            "--api-key-env",
            "CUSTOM_API_KEY",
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
            cli.provider.config.as_deref(),
            Some(std::path::Path::new("/tmp/custom.toml"))
        );
        assert_eq!(cli.provider.api_key_env.as_deref(), Some("CUSTOM_API_KEY"));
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
        assert_eq!(
            default_tui.provider.effective_permission_mode(),
            PermissionMode::Default
        );
    }

    #[test]
    fn rejects_conflicting_flags_removed_api_key_flag_and_keeps_help_english_only() {
        assert!(
            Cli::try_parse_from(["oops", "--no-session", "--resume", "sess-1", "run", "hi"])
                .is_err()
        );
        assert!(
            Cli::try_parse_from(["oops", "--yolo", "--permission-mode", "default", "repl"])
                .is_err()
        );
        assert!(
            Cli::try_parse_from(["oops", "--yolo", "--permission-mode", "yolo", "repl"]).is_err()
        );
        assert!(Cli::try_parse_from(["oops", "--api-key", "sk-secret", "repl"]).is_err());

        let mut cmd = Cli::command();
        let mut help_texts = vec![cmd.render_long_help().to_string()];
        for sub in cmd.get_subcommands_mut() {
            help_texts.push(sub.render_long_help().to_string());
        }
        let combined = help_texts.join("\n");
        assert!(combined.contains("--api-key-env"));
        assert!(combined.contains("--config"));
        assert!(!combined.contains("--api-key "));
        assert!(
            !combined
                .chars()
                .any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)),
            "CLI --help must be pure English, got:\n{combined}"
        );

        let cli_doc_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../docs/reference/0001-cli-and-env.md");
        let cli_doc = std::fs::read_to_string(&cli_doc_path).unwrap();

        let expected_global_flags: std::collections::BTreeSet<String> = cmd
            .get_arguments()
            .filter_map(|arg| arg.get_long())
            .filter(|&name| name != "help" && name != "version")
            .map(|name| format!("--{name}"))
            .collect();
        let documented_global_flags: std::collections::BTreeSet<String> = cli_doc
            .lines()
            .filter_map(|line| {
                let rest = line.trim_start().strip_prefix("| `--")?;
                let end = rest.find([' ', '`'])?;
                Some(format!("--{}", &rest[..end]))
            })
            .collect();
        assert_eq!(
            documented_global_flags, expected_global_flags,
            "docs/reference/cli-and-env.md global flags out of sync with Cli"
        );

        for sub in cmd.get_subcommands() {
            let sub_name = sub.get_name();
            if sub_name == "help" {
                continue;
            }
            let sub_marker = format!("oops [全局参数] {sub_name}");
            assert!(
                cli_doc.contains(&sub_marker),
                "docs/reference/cli-and-env.md missing subcommand `{sub_marker}`"
            );
            for arg in sub.get_arguments() {
                if let Some(long) = arg.get_long()
                    && long != "help"
                    && long != "version"
                {
                    let flag = format!("--{long}");
                    assert!(
                        cli_doc.contains(&flag),
                        "docs/reference/cli-and-env.md missing `{sub_name}` flag `{flag}`"
                    );
                }
            }
        }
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
