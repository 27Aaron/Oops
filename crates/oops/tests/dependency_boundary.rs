use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::Command;

use serde_json::Value;

fn load_workspace_metadata() -> Value {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let Some(workspace_root) = manifest_dir.parent().and_then(|path| path.parent()) else {
        panic!("crates/oops should live under workspace root");
    };

    let output = match Command::new(env!("CARGO"))
        .args(["metadata", "--no-deps", "--format-version", "1"])
        .current_dir(workspace_root)
        .output()
    {
        Ok(output) => output,
        Err(err) => panic!("cargo metadata should run: {err}"),
    };
    assert!(
        output.status.success(),
        "cargo metadata failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    match serde_json::from_slice(&output.stdout) {
        Ok(value) => value,
        Err(err) => panic!("cargo metadata output should be valid JSON: {err}"),
    }
}

fn package_by_name<'a>(packages: &'a [Value], name: &str) -> &'a Value {
    packages
        .iter()
        .find(|pkg| pkg["name"].as_str() == Some(name))
        .unwrap_or_else(|| panic!("workspace package `{name}` should exist"))
}

fn dependency_names(pkg: &Value, normal_only: bool) -> BTreeSet<&str> {
    let Some(deps) = pkg["dependencies"].as_array() else {
        panic!("package should have dependencies array");
    };
    deps.iter()
        .filter(|dep| !normal_only || dep["kind"].is_null())
        .filter_map(|dep| dep["name"].as_str())
        .collect()
}

#[test]
fn workspace_dependency_boundaries_stay_strictly_one_way() {
    let metadata = load_workspace_metadata();
    let packages = metadata["packages"]
        .as_array()
        .expect("metadata should include workspace packages");
    let workspace_crates: BTreeSet<&str> = packages
        .iter()
        .filter_map(|pkg| pkg["name"].as_str())
        .collect();

    assert_eq!(
        workspace_crates,
        BTreeSet::from(["oops-proto", "oops-agent", "oops"]),
        "update layer boundary assertions when adding or removing a workspace crate"
    );

    // 1. `oops-proto`: 零 workspace 依赖，且生产依赖禁止引入运行时、I/O、TOML、serde_json 或 UI 库。
    let proto_pkg = package_by_name(packages, "oops-proto");
    let proto_all_deps = dependency_names(proto_pkg, false);
    let proto_normal_deps = dependency_names(proto_pkg, true);
    let proto_ws_deps: BTreeSet<&str> = proto_all_deps
        .intersection(&workspace_crates)
        .copied()
        .collect();
    assert!(
        proto_ws_deps.is_empty(),
        "oops-proto must not depend on any workspace crate: {proto_ws_deps:?}"
    );
    for forbidden in [
        "tokio",
        "tokio-util",
        "reqwest",
        "toml",
        "serde_json",
        "clap",
        "ratatui",
        "crossterm",
        "dirs",
        "ignore",
        "globset",
        "regex",
        "similar",
        "futures-util",
    ] {
        assert!(
            !proto_normal_deps.contains(forbidden),
            "oops-proto production dependencies must not contain `{forbidden}`: {proto_normal_deps:?}"
        );
    }
    for forbidden_anywhere in [
        "tokio",
        "tokio-util",
        "reqwest",
        "clap",
        "ratatui",
        "crossterm",
    ] {
        assert!(
            !proto_all_deps.contains(forbidden_anywhere),
            "oops-proto must not depend on `{forbidden_anywhere}` even in dev-dependencies: {proto_all_deps:?}"
        );
    }

    // 2. `oops-agent`: 仅允许依赖 `oops-proto`，且全量依赖禁止引入 CLI/TUI 库。
    let agent_pkg = package_by_name(packages, "oops-agent");
    let agent_all_deps = dependency_names(agent_pkg, false);
    let agent_ws_deps: BTreeSet<&str> = agent_all_deps
        .intersection(&workspace_crates)
        .copied()
        .collect();
    assert_eq!(
        agent_ws_deps,
        BTreeSet::from(["oops-proto"]),
        "oops-agent must depend only on oops-proto within the workspace"
    );
    for forbidden in ["clap", "ratatui", "crossterm"] {
        assert!(
            !agent_all_deps.contains(forbidden),
            "oops-agent must remain free of CLI/TUI dependency `{forbidden}`: {agent_all_deps:?}"
        );
    }

    // 3. `oops`: 薄前端入口，单向消费 `oops-agent` 与 `oops-proto`。
    let bin_pkg = package_by_name(packages, "oops");
    let bin_all_deps = dependency_names(bin_pkg, false);
    let bin_ws_deps: BTreeSet<&str> = bin_all_deps
        .intersection(&workspace_crates)
        .copied()
        .collect();
    assert_eq!(
        bin_ws_deps,
        BTreeSet::from(["oops-agent", "oops-proto"]),
        "oops must consume oops-agent and oops-proto"
    );
}
