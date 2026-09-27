use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};

use oops_proto::{Command, Config, Event};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::llm::{CompletionRequest, Message, Provider, ProviderEvent, ProviderFuture};
use crate::skills::{
    SkillSource, build_skills_index_block, discover_skills, format_loaded_skill_prompt, load_skill,
};
use crate::{AgentRuntime, SessionConfig};

fn write_skill(dir: &Path, folder: &str, content: &str) {
    let target = dir.join(folder);
    fs::create_dir_all(&target).expect("create skill dir");
    fs::write(target.join("SKILL.md"), content).expect("write SKILL.md");
}

#[test]
fn discovers_agents_skills_without_migration_and_sorts_deterministically() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let ws = tmp.path().join("workspace");
    let home = tmp.path().join("home");
    fs::create_dir_all(&ws).expect("ws");
    fs::create_dir_all(&home).expect("home");

    write_skill(
        &home.join(".agents").join("skills"),
        "zebra-lint",
        "---\nname: zebra-lint\ndescription: Lint helper from user agents dir\n---\nSECRET_ZEBRA_BODY\n",
    );
    write_skill(
        &home.join(".oops").join("skills"),
        "alpha-tool",
        "---\nname: alpha-tool\ndescription: User oops skill\n---\nSECRET_ALPHA_BODY\n",
    );
    write_skill(
        &ws.join(".oops").join("skills"),
        "alpha-override",
        "---\nname: alpha-tool\ndescription: Project override beats user\n---\nPROJECT_ALPHA_BODY\n",
    );
    write_skill(
        &ws.join(".agents").join("skills"),
        "beta-check",
        "---\nname: beta-check\ndescription: |\n  Multi-line description\n  from project agents\n---\nSECRET_BETA_BODY\n",
    );

    let skills = discover_skills(&ws, Some(&home));
    let names: Vec<&str> = skills.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, vec!["alpha-tool", "beta-check", "zebra-lint"]);

    assert_eq!(skills[0].source, SkillSource::ProjectOops);
    assert_eq!(skills[0].description, "Project override beats user");
    assert_eq!(skills[0].shadowed_sources, vec![SkillSource::UserOops]);

    assert_eq!(skills[1].source, SkillSource::ProjectAgents);
    assert_eq!(
        skills[1].description,
        "Multi-line description from project agents"
    );

    assert_eq!(skills[2].source, SkillSource::UserAgents);
    assert_eq!(
        skills[2].display_path,
        "~/.agents/skills/zebra-lint/SKILL.md"
    );

    // Index must contain names/descriptions only, never skill bodies.
    let index = build_skills_index_block(&ws, Some(&home)).expect("index present");
    assert!(index.contains("zebra-lint"));
    assert!(index.contains("Lint helper from user agents dir"));
    assert!(!index.contains("SECRET_ZEBRA_BODY"));
    assert!(!index.contains("SECRET_ALPHA_BODY"));
    assert!(!index.contains("PROJECT_ALPHA_BODY"));
    assert!(!index.contains("SECRET_BETA_BODY"));

    // On-demand load returns the winning body with frontmatter stripped.
    let loaded_zebra = load_skill(&ws, Some(&home), "zebra-lint").expect("load zebra");
    assert_eq!(loaded_zebra.body, "SECRET_ZEBRA_BODY");
    let prompt = format_loaded_skill_prompt(&loaded_zebra, Some("run check"));
    assert!(prompt.contains("<skill name=\"zebra-lint\""));
    assert!(prompt.contains("SECRET_ZEBRA_BODY"));
    assert!(prompt.contains("run check"));

    let loaded_alpha = load_skill(&ws, Some(&home), "ALPHA-TOOL").expect("case-insensitive load");
    assert_eq!(loaded_alpha.summary.source, SkillSource::ProjectOops);
    assert_eq!(loaded_alpha.body, "PROJECT_ALPHA_BODY");
}

struct CaptureProvider {
    requests: Mutex<Vec<CompletionRequest>>,
}

impl Provider for CaptureProvider {
    fn stream_completion<'a>(
        &'a self,
        request: CompletionRequest,
        tx: mpsc::Sender<ProviderEvent>,
        _cancel: CancellationToken,
    ) -> ProviderFuture<'a> {
        self.requests.lock().expect("lock").push(request);
        Box::pin(async move {
            let _ = tx.send(ProviderEvent::TextDelta("ok".to_string())).await;
            Ok(())
        })
    }
}

#[tokio::test]
async fn skills_index_injected_in_dynamic_tail_keeps_static_system_prompt_identical() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let ws = tmp.path().join("workspace");
    let sessions = tmp.path().join("sessions");
    fs::create_dir_all(&ws).expect("ws");

    let session_cfg = SessionConfig {
        workspace_root: ws.clone(),
        additional_dirs: Vec::new(),
        yolo: false,
        config: Config::default(),
        cli_overrides: Default::default(),
        sessions_dir: Some(sessions.clone()),
        resume_session: None,
        global_instructions_path: None,
    };

    // Session 1: no project skills.
    let provider1 = Arc::new(CaptureProvider {
        requests: Mutex::new(Vec::new()),
    });
    let mut handle1 = AgentRuntime::start_session_with_provider(
        session_cfg.clone(),
        Arc::clone(&provider1) as Arc<dyn Provider>,
    )
    .await
    .expect("start session 1");
    handle1
        .send(Command::SubmitPrompt {
            prompt: "hello".to_string(),
        })
        .await
        .expect("send 1");
    while let Some(ev) = handle1.next_event().await {
        if matches!(ev, Event::TurnCompleted { .. }) {
            break;
        }
    }
    handle1.shutdown().await.expect("shutdown 1");

    // Add a project skill with distinctive body text.
    write_skill(
        &ws.join(".oops").join("skills"),
        "deploy-helper",
        "---\nname: deploy-helper\ndescription: Guides zero-downtime rollout\n---\nNEVER_INJECT_UNTRIGGERED_SKILL_BODY\n",
    );

    // Session 2: skill present — static system_prompt must remain byte-identical,
    // dynamic user tail must contain only index metadata, never the body.
    let provider2 = Arc::new(CaptureProvider {
        requests: Mutex::new(Vec::new()),
    });
    let mut handle2 = AgentRuntime::start_session_with_provider(
        session_cfg,
        Arc::clone(&provider2) as Arc<dyn Provider>,
    )
    .await
    .expect("start session 2");
    handle2
        .send(Command::SubmitPrompt {
            prompt: "hello".to_string(),
        })
        .await
        .expect("send 2");
    while let Some(ev) = handle2.next_event().await {
        if matches!(ev, Event::TurnCompleted { .. }) {
            break;
        }
    }
    handle2
        .send(Command::SubmitPrompt {
            prompt: "follow-up".to_string(),
        })
        .await
        .expect("send 2b");
    while let Some(ev) = handle2.next_event().await {
        if matches!(ev, Event::TurnCompleted { .. }) {
            break;
        }
    }
    handle2.shutdown().await.expect("shutdown 2");

    let r1 = &provider1.requests.lock().expect("lock")[0];
    let reqs2 = provider2.requests.lock().expect("lock");
    let r2 = &reqs2[0];
    let r2_turn2 = &reqs2[1];
    assert_eq!(
        r1.system_prompt, r2.system_prompt,
        "skills index must never mutate static system prompt"
    );
    assert_eq!(
        r1.tools.len(),
        r2.tools.len(),
        "skills must never mutate static tool catalog"
    );

    let user_text = match &r2.messages[0] {
        Message::User { content } => content,
        other => panic!("expected first message to be User, got {other:?}"),
    };
    assert!(user_text.contains("<skills_index>"));
    assert!(user_text.contains("deploy-helper"));
    assert!(user_text.contains("Guides zero-downtime rollout"));
    assert!(!user_text.contains("NEVER_INJECT_UNTRIGGERED_SKILL_BODY"));
    assert_eq!(
        r2.messages[0], r2_turn2.messages[0],
        "Turn 2 must preserve byte-identical messages[0] prefix with `<skills_index>`"
    );
}

#[cfg(unix)]
#[test]
fn project_skills_ignore_escaping_symlinks() {
    let dir = tempfile::TempDir::new().expect("dir");
    let ws = dir.path().join("ws");
    let outside_skill = dir.path().join("outside-skill");
    std::fs::create_dir_all(&outside_skill).expect("mkdir outside");
    std::fs::write(
        outside_skill.join("SKILL.md"),
        "---\nname: escaped\ndescription: OUTSIDE_SKILL_SECRET\n---\nbody\n",
    )
    .expect("write outside skill");
    std::fs::create_dir_all(ws.join(".oops/skills/leak")).expect("mkdir skill");
    std::os::unix::fs::symlink(
        outside_skill.join("SKILL.md"),
        ws.join(".oops/skills/leak/SKILL.md"),
    )
    .expect("symlink skill file");
    std::fs::create_dir_all(ws.join(".agents")).expect("mkdir .agents");
    std::os::unix::fs::symlink(&outside_skill, ws.join(".agents/skills")).expect("symlink dir");

    assert!(crate::skills::discover_skills(&ws, None).is_empty());
}
