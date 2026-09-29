use std::path::Path;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use oops_proto::{Command, ProviderKind, ReasoningEffort};
use ratatui::Terminal;
use ratatui::backend::TestBackend;

use crate::tui::app::{AppEffect, AppState, TranscriptItem};
use crate::tui::completion::{CompletionKind, ProviderProfileSummary};
use crate::tui::ui;

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn ctrl(ch: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL)
}

fn sample_app_with_profiles() -> AppState {
    let mut app = AppState::new(
        ProviderKind::OpenaiChat,
        "gpt-4o-mini".to_string(),
        Path::new("/tmp/oops-completion"),
        false,
    );
    app.set_provider_profiles(vec![
        ProviderProfileSummary {
            provider: ProviderKind::OpenaiChat,
            model: "gpt-4o-mini".to_string(),
            has_api_key: true,
        },
        ProviderProfileSummary {
            provider: ProviderKind::OpenaiResponses,
            model: "gpt-4.1".to_string(),
            has_api_key: false,
        },
        ProviderProfileSummary {
            provider: ProviderKind::Anthropic,
            model: "claude-sonnet-4".to_string(),
            has_api_key: true,
        },
    ]);
    app.record_recent_model("gpt-4.1-mini");
    app
}

fn buffer_to_string(buf: &ratatui::buffer::Buffer) -> String {
    let mut out = String::new();
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

#[test]
fn slash_level1_completion_handles_fuzzy_matching_alias_typos_and_mid_sentence_paths() {
    let mut app = sample_app_with_profiles();

    // Mid-sentence path with `/` must not trigger slash command completion.
    app.handle_paste("inspect /etc/hosts");
    assert!(app.completion_popup.is_none());

    app.composer.clear();
    app.handle_key(key(KeyCode::Char('/')));
    let popup = app.completion_popup.as_ref().expect("slash popup open");
    assert_eq!(popup.kind, CompletionKind::SlashCommand);
    assert!(popup.items.len() >= 7);

    // Alias `/resume` matches `/sessions`.
    app.handle_paste("res");
    let popup = app.completion_popup.as_ref().expect("alias match");
    assert!(
        popup
            .selected_item()
            .is_some_and(|i| i.label.starts_with("/sessions"))
    );

    // Pressing Enter on no-arg command executes it directly.
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        vec![AppEffect::OpenSessionsPicker]
    );
    assert!(app.completion_popup.is_none());

    // Mistyped command shows empty popup and pressing Enter emits explicit error (never guesses).
    app.handle_paste("/moedl");
    let typo_popup = app.completion_popup.as_ref().expect("typo popup");
    assert!(typo_popup.items.is_empty());
    assert!(app.handle_key(key(KeyCode::Enter)).is_empty());
    assert!(matches!(
        app.transcript.last(),
        Some(TranscriptItem::Error(msg)) if msg.contains("Unknown command `/moedl`")
    ));

    // Esc suppresses popup at the same `/` position.
    app.handle_paste("/cl");
    assert!(app.completion_popup.is_some());
    assert!(app.handle_key(key(KeyCode::Esc)).is_empty());
    assert!(app.completion_popup.is_none());
    app.handle_key(key(KeyCode::Char('e')));
    assert!(app.completion_popup.is_none());
}

#[test]
fn slash_level2_completion_works_for_provider_model_and_effort_without_leaking_secrets() {
    let mut app = sample_app_with_profiles();

    // Typing `/pr` and pressing Enter completes `/provider ` and opens Level-2 provider list.
    app.handle_paste("/pr");
    assert!(app.handle_key(key(KeyCode::Enter)).is_empty());
    assert_eq!(app.composer.text(), "/provider ");

    let l2 = app
        .completion_popup
        .as_ref()
        .expect("level-2 provider popup");
    assert_eq!(
        l2.kind,
        CompletionKind::SlashArg {
            command: "/provider"
        }
    );
    assert_eq!(l2.items.len(), 3);

    let mut term = Terminal::new(TestBackend::new(90, 20)).expect("term");
    term.draw(|frame| ui::render(frame, &mut app))
        .expect("render level-2 popup");
    let rendered = buffer_to_string(term.backend().buffer());
    assert!(rendered.contains("anthropic"));
    assert!(rendered.contains("claude-sonnet-4 (key set)"));
    assert!(rendered.contains("no key"));

    // Navigate with Ctrl+N / BackTab and select `anthropic`, pressing Tab to pick model.
    app.handle_key(ctrl('n'));
    app.handle_key(ctrl('n'));
    assert_eq!(
        app.completion_popup
            .as_ref()
            .and_then(|p| p.selected_item())
            .map(|i| i.label.as_str()),
        Some("anthropic")
    );
    app.handle_key(key(KeyCode::Tab));
    assert_eq!(app.composer.text(), "/provider anthropic ");

    // Second-arg model popup opens for anthropic profile.
    let model_popup = app.completion_popup.as_ref().expect("provider model popup");
    assert_eq!(
        model_popup.selected_item().map(|i| i.label.as_str()),
        Some("claude-sonnet-4")
    );
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        vec![AppEffect::SendCommand(Command::SwitchProvider {
            provider: ProviderKind::Anthropic,
            model: Some("claude-sonnet-4".to_string()),
        })]
    );

    // `/model` supports both suggested models and arbitrary custom model IDs.
    app.handle_paste("/model brand-new-custom-model");
    assert!(
        app.completion_popup
            .as_ref()
            .is_some_and(|p| p.items.is_empty())
    );
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        vec![AppEffect::SendCommand(Command::SwitchModel {
            model: "brand-new-custom-model".to_string(),
        })]
    );

    // `/effort` Level-2 completion completes and submits `high`.
    app.handle_paste("/eff");
    app.handle_key(key(KeyCode::Tab));
    assert_eq!(app.composer.text(), "/effort ");
    app.handle_paste("hi");
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        vec![AppEffect::SendCommand(Command::SwitchReasoningEffort {
            effort: Some(ReasoningEffort::High),
        })]
    );
}

#[test]
fn question_mark_on_empty_composer_toggles_scrollable_help_overlay_without_polluting_transcript() {
    let mut app = sample_app_with_profiles();
    assert!(app.transcript.is_empty());

    // `?` on empty composer opens help modal instead of inserting `?`.
    assert!(app.handle_key(key(KeyCode::Char('?'))).is_empty());
    assert_eq!(
        app.modals.active_kind(),
        Some(crate::tui::modals::ModalKind::Help)
    );
    assert!(app.composer.is_empty());
    assert!(app.transcript.is_empty());

    let mut small = Terminal::new(TestBackend::new(70, 14)).expect("small term");
    small
        .draw(|frame| ui::render(frame, &mut app))
        .expect("draw help modal");
    let screen = buffer_to_string(small.backend().buffer());
    assert!(screen.contains("Oops Help"));
    assert!(screen.contains("/provider"));

    let (_, max_scroll) = app.modals.scroll_state().expect("help");
    assert!(max_scroll > 0);
    app.handle_key(key(KeyCode::Down));
    assert_eq!(app.modals.scroll_state().expect("help").0, 1);
    app.handle_key(key(KeyCode::End));
    assert_eq!(app.modals.scroll_state().expect("help").0, max_scroll);

    // Pressing `?` again closes help modal; typing `?` when non-empty inserts literal `?`.
    app.handle_key(key(KeyCode::Char('?')));
    assert!(!app.modals.is_open());
    app.handle_paste("why");
    app.handle_key(key(KeyCode::Char('?')));
    assert!(!app.modals.is_open());
    assert_eq!(app.composer.text(), "why?");
    assert!(app.transcript.is_empty());
}

#[test]
fn mention_directory_tab_drills_down_and_enter_accepts_directory() {
    let mut app = sample_app_with_profiles();
    app.set_workspace_files(vec![
        "crates/".to_string(),
        "crates/oops/".to_string(),
        "crates/oops/src/main.rs".to_string(),
    ]);

    app.handle_paste("@cra");
    let popup = app.completion_popup.as_ref().expect("dir popup");
    assert_eq!(
        popup.selected_item().map(|i| i.label.as_str()),
        Some("@crates/")
    );
    assert_eq!(
        popup.selected_item().and_then(|i| i.detail.as_deref()),
        Some("dir")
    );

    // Tab inserts `@crates/` without trailing space and reopens popup for child entries.
    assert!(app.handle_key(key(KeyCode::Tab)).is_empty());
    assert_eq!(app.composer.text(), "@crates/");
    let child_popup = app
        .completion_popup
        .as_ref()
        .expect("drill-down popup remains open");
    assert!(
        child_popup
            .items
            .iter()
            .any(|i| i.label == "@crates/oops/src/main.rs")
    );

    // Enter on directory candidate inserts trailing space and closes popup.
    assert!(app.handle_key(key(KeyCode::Enter)).is_empty());
    assert_eq!(app.composer.text(), "@crates/ ");
    assert!(app.completion_popup.is_none());
}

#[tokio::test]
async fn workspace_indexer_refreshes_newly_created_files_and_shuts_down_cleanly() {
    let dir = std::env::temp_dir().join(format!("oops-indexer-refresh-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src")).expect("mkdir src");
    std::fs::write(dir.join("src/first.rs"), "pub fn a() {}\n").expect("write first");

    let mut indexer = crate::tui::WorkspaceIndexer::new(dir.clone());
    let initial = indexer.rx.recv().await.expect("initial scan");
    assert!(initial.contains(&"src/".to_string()));
    assert!(initial.contains(&"src/first.rs".to_string()));

    std::fs::write(dir.join("src/created_later.rs"), "pub fn b() {}\n").expect("write second");
    indexer.spawn_scan();
    let refreshed = indexer.rx.recv().await.expect("refreshed scan");
    assert!(refreshed.contains(&"src/created_later.rs".to_string()));

    indexer.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}
