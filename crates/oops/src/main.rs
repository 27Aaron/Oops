use std::io::{self, Write};
use std::process::ExitCode;
use std::sync::Arc;

use clap::{Args, Parser, Subcommand};
use oops_agent::{
    AnthropicClient, ConfigOverrides, SessionConfig, WorkspaceRoot, load_provider_config,
    spawn_session,
};
use oops_proto::{Command, Event, ProviderKind, SecretString, StopReason};

#[derive(Debug, Parser)]
#[command(name = "oops", version, about = "Minimal Rust coding agent")]
struct Cli {
    #[command(flatten)]
    provider: ProviderArgs,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Args)]
struct ProviderArgs {
    #[arg(long, global = true)]
    profile: Option<String>,

    #[arg(long, global = true)]
    base_url: Option<String>,

    #[arg(long, global = true)]
    model: Option<String>,

    #[arg(long, global = true)]
    api_key: Option<String>,

    #[arg(long, global = true)]
    max_tokens: Option<u32>,

    #[arg(long, global = true)]
    thinking_budget: Option<u32>,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// 单次无头执行并流式输出结果。
    Run {
        prompt: String,
        /// 按 NDJSON 输出全部 Event 流。
        #[arg(long)]
        json: bool,
    },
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
    let overrides = ConfigOverrides {
        profile: cli.provider.profile,
        base_url: cli.provider.base_url,
        model: cli.provider.model,
        api_key: cli.provider.api_key.map(SecretString::new),
        max_tokens: cli.provider.max_tokens,
        thinking_budget: cli.provider.thinking_budget,
    };

    let resolved = load_provider_config(&cwd, &overrides).map_err(|err| err.to_string())?;
    let provider = match resolved.provider {
        ProviderKind::Anthropic => {
            Arc::new(AnthropicClient::from_config(&resolved).map_err(|err| err.to_string())?)
        }
    };
    let workspace = WorkspaceRoot::new(&cwd).map_err(|err| err.to_string())?;
    let session_cfg = SessionConfig::from_provider_config(&resolved, workspace);

    match cli.command {
        Commands::Run { prompt, json } => run_once(provider, session_cfg, prompt, json).await,
    }
}

async fn run_once(
    provider: Arc<AnthropicClient>,
    config: SessionConfig,
    prompt: String,
    json_mode: bool,
) -> Result<ExitCode, String> {
    let mut handle = spawn_session(provider, config);
    handle
        .commands
        .send(Command::Prompt { text: prompt })
        .await
        .map_err(|_| "session actor terminated unexpectedly".to_owned())?;

    let cancel_tx = handle.commands.clone();
    let ctrl_c_task = tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            let _ = cancel_tx.send(Command::Cancel).await;
        }
    });

    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    let mut renderer = OutputRenderer::new(json_mode);
    let mut exit_code = ExitCode::SUCCESS;

    while let Some(event) = handle.events.recv().await {
        let terminal = renderer
            .render(&event, &mut stdout, &mut stderr)
            .map_err(|err| err.to_string())?;
        match &event {
            Event::Error { .. } => exit_code = ExitCode::FAILURE,
            Event::TurnCompleted {
                stop_reason: StopReason::Cancelled,
                ..
            } => exit_code = ExitCode::from(130),
            _ => {}
        }
        if terminal {
            break;
        }
    }

    ctrl_c_task.abort();
    let _ = handle.commands.send(Command::Shutdown).await;
    Ok(exit_code)
}

struct OutputRenderer {
    json_mode: bool,
    wrote_text: bool,
    ended_with_newline: bool,
}

impl OutputRenderer {
    fn new(json_mode: bool) -> Self {
        Self {
            json_mode,
            wrote_text: false,
            ended_with_newline: false,
        }
    }

    /// 返回 `true` 表示当前轮次已结束，调用方可停止等待事件。
    fn render(
        &mut self,
        event: &Event,
        out: &mut impl Write,
        err: &mut impl Write,
    ) -> io::Result<bool> {
        if self.json_mode {
            let line = serde_json::to_string(event).map_err(io::Error::other)?;
            writeln!(out, "{line}")?;
            out.flush()?;
            return Ok(matches!(
                event,
                Event::TurnCompleted { .. } | Event::Error { .. }
            ));
        }

        match event {
            Event::TextDelta { text } => {
                out.write_all(text.as_bytes())?;
                out.flush()?;
                if !text.is_empty() {
                    self.wrote_text = true;
                    self.ended_with_newline = text.ends_with('\n');
                }
                Ok(false)
            }
            Event::RetryScheduled {
                attempt,
                max_attempts,
                delay_ms,
                reason,
            } => {
                writeln!(
                    err,
                    "[retry {attempt}/{max_attempts} in {delay_ms}ms] {reason}"
                )?;
                Ok(false)
            }
            Event::TurnCompleted {
                stop_reason, usage, ..
            } => {
                if self.wrote_text && !self.ended_with_newline {
                    writeln!(out)?;
                    out.flush()?;
                }
                if *stop_reason == StopReason::Cancelled {
                    writeln!(err, "[cancelled]")?;
                } else if usage.input_tokens > 0 || usage.output_tokens > 0 {
                    writeln!(
                        err,
                        "[usage] in={} out={} cache_read={} cache_write={}",
                        usage.input_tokens,
                        usage.output_tokens,
                        usage.cache_read_input_tokens,
                        usage.cache_creation_input_tokens
                    )?;
                }
                Ok(true)
            }
            Event::Error { message, .. } => {
                if self.wrote_text && !self.ended_with_newline {
                    writeln!(out)?;
                    out.flush()?;
                }
                writeln!(err, "error: {message}")?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }
}

#[cfg(test)]
mod tests {
    use oops_proto::{TokenUsage, TurnId};

    use super::*;

    #[test]
    fn parses_run_subcommand_with_global_overrides() {
        let cli = Cli::try_parse_from([
            "oops",
            "--base-url",
            "http://127.0.0.1:3425",
            "--model",
            "api/grok/grok-4.7",
            "run",
            "hello",
            "--json",
        ])
        .unwrap();

        assert_eq!(
            cli.provider.base_url.as_deref(),
            Some("http://127.0.0.1:3425")
        );
        assert_eq!(cli.provider.model.as_deref(), Some("api/grok/grok-4.7"));
        match cli.command {
            Commands::Run { prompt, json } => {
                assert_eq!(prompt, "hello");
                assert!(json);
            }
        }
    }

    #[test]
    fn renders_plain_text_and_ndjson_modes() {
        let turn_id = TurnId::new("turn-1");
        let events = [
            Event::TurnStarted {
                turn_id: turn_id.clone(),
            },
            Event::TextDelta { text: "hi".into() },
            Event::TurnCompleted {
                turn_id,
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage {
                    input_tokens: 10,
                    output_tokens: 2,
                    ..Default::default()
                },
            },
        ];

        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut plain = OutputRenderer::new(false);
        for ev in &events {
            plain.render(ev, &mut out, &mut err).unwrap();
        }
        assert_eq!(String::from_utf8(out).unwrap(), "hi\n");
        assert!(String::from_utf8(err).unwrap().contains("in=10 out=2"));

        let mut json_out = Vec::new();
        let mut json_err = Vec::new();
        let mut ndjson = OutputRenderer::new(true);
        for ev in &events {
            ndjson.render(ev, &mut json_out, &mut json_err).unwrap();
        }
        let lines: Vec<&str> = std::str::from_utf8(&json_out).unwrap().lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(lines[1].contains(r#""type":"text_delta""#));
    }
}
