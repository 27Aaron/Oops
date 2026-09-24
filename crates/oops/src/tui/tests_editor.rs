use std::path::Path;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use oops_proto::{Event, ProviderKind, TurnId};

use crate::tui::app::{AppEffect, AppState};
use crate::tui::editor::{
    EditorCommand, TempDraftFile, edit_draft_with_editor, parse_editor_command,
    resolve_editor_command_from,
};
use crate::tui::modals::HelpModal;

fn ctrl(ch: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL)
}

fn new_app() -> AppState {
    AppState::new(
        ProviderKind::OpenaiResponses,
        "gpt-5.4".to_string(),
        Path::new("/tmp/workspace"),
        false,
    )
}

#[test]
fn editor_resolution_and_command_parsing_handle_precedence_args_and_quotes() {
    // VISUAL takes precedence over EDITOR.
    let cmd = resolve_editor_command_from(|key| match key {
        "VISUAL" => Some("code --wait --reuse-window".to_string()),
        "EDITOR" => Some("nano".to_string()),
        _ => None,
    })
    .expect("resolve visual");
    assert_eq!(
        cmd,
        EditorCommand {
            program: "code".to_string(),
            args: vec!["--wait".to_string(), "--reuse-window".to_string()],
        }
    );

    // Falls back to EDITOR when VISUAL is blank.
    let cmd = resolve_editor_command_from(|key| match key {
        "VISUAL" => Some("   ".to_string()),
        "EDITOR" => Some("nvim -u NONE".to_string()),
        _ => None,
    })
    .expect("resolve editor");
    assert_eq!(
        cmd,
        EditorCommand {
            program: "nvim".to_string(),
            args: vec!["-u".to_string(), "NONE".to_string()],
        }
    );

    // Falls back to platform default when neither is set.
    let fallback = resolve_editor_command_from(|_| None).expect("resolve fallback");
    #[cfg(not(windows))]
    assert_eq!(fallback.program, "vi");
    #[cfg(windows)]
    assert_eq!(fallback.program, "notepad");

    // Handles quoted paths with spaces and empty quoted arguments.
    let quoted =
        parse_editor_command(r#""/Applications/My Editor/bin/ed" --flag 'a b' -a ''"#).unwrap();
    assert_eq!(
        quoted,
        EditorCommand {
            program: "/Applications/My Editor/bin/ed".to_string(),
            args: vec![
                "--flag".to_string(),
                "a b".to_string(),
                "-a".to_string(),
                String::new(),
            ],
        }
    );

    // Rejects empty commands, dangling backslash, and unterminated quotes.
    assert!(parse_editor_command("   ").is_err());
    assert!(parse_editor_command("nvim 'unterminated").is_err());
    assert!(parse_editor_command("nvim \\").is_err());
}

#[test]
fn temp_draft_file_sets_private_permissions_and_cleans_up_on_drop() {
    let dir = std::env::temp_dir().join(format!(
        "oops-editor-test-{}",
        oops_proto::EntryId::generate()
    ));
    std::fs::create_dir_all(&dir).expect("create temp test dir");
    let path = {
        let draft = TempDraftFile::create_in(&dir, "secret draft").expect("create draft");
        let p = draft.path().to_path_buf();
        assert_eq!(p.extension().and_then(|e| e.to_str()), Some("md"));
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "secret draft");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "draft temp file must be mode 0600");
        }
        p
    };

    assert!(!path.exists(), "temp draft file must be deleted on drop");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn edit_draft_with_editor_round_trips_edits_and_handles_failures() {
    // Success path: editor appends text to temp draft file.
    let cmd = EditorCommand {
        program: "bash".to_string(),
        args: vec![
            "-c".to_string(),
            r#"printf '\nsecond line\r\n' >> "$1""#.to_string(),
            "_".to_string(),
        ],
    };
    let edited = edit_draft_with_editor(&cmd, "first line")
        .await
        .expect("editor succeeds");
    assert_eq!(edited, "first line\nsecond line\r\n");

    // Composer normalizes CRLF and strips single EOF newline without auto-submitting.
    let mut app = new_app();
    app.composer.apply_external_editor_text(&edited);
    assert_eq!(app.composer.text(), "first line\nsecond line");
    assert_eq!(app.composer.cursor_byte(), app.composer.text().len());

    // Non-zero exit aborts cleanly and reports status.
    let fail_cmd = EditorCommand {
        program: "bash".to_string(),
        args: vec!["-c".to_string(), "exit 1".to_string(), "_".to_string()],
    };
    let err = edit_draft_with_editor(&fail_cmd, "keep me")
        .await
        .expect_err("non-zero exit must error");
    assert!(err.contains("exit status 1"));

    // Spawn failure reports cleanly.
    let missing_cmd = EditorCommand {
        program: "oops-nonexistent-editor-binary-xyz".to_string(),
        args: Vec::new(),
    };
    let spawn_err = edit_draft_with_editor(&missing_cmd, "keep me")
        .await
        .expect_err("missing binary must error");
    assert!(spawn_err.contains("failed to launch"));
}

#[test]
fn ctrl_g_dispatches_only_when_idle_and_no_modals_open() {
    let mut app = new_app();
    app.handle_paste("draft text");

    // Idle with no modal -> emits OpenExternalEditor.
    assert_eq!(
        app.handle_key(ctrl('g')),
        vec![AppEffect::OpenExternalEditor]
    );

    // Ignored when a modal is open.
    app.help_modal = Some(HelpModal::default());
    assert!(app.handle_key(ctrl('g')).is_empty());
    app.help_modal = None;

    // Ignored while busy.
    app.apply_agent_event(Event::TurnStarted {
        turn_id: TurnId::parse("turn-ed-1").unwrap(),
    });
    assert!(app.handle_key(ctrl('g')).is_empty());
    assert!(
        app.footer_notice
            .as_deref()
            .is_some_and(|n| n.contains("external editor"))
    );
}
