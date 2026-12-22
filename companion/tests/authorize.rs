use std::process::Command;

use seatline_companion::config;

const EXE: &str = env!("CARGO_BIN_EXE_seatline-companion");

fn root() -> std::path::PathBuf {
    std::env::temp_dir().join(format!(
        "seatline-authorize-{}",
        &config::random_token().unwrap()[..12]
    ))
}

#[allow(clippy::disallowed_methods)] // Runs the built binary, never provider execution.
fn authorize(root: &std::path::Path, args: &[&str]) -> std::process::Output {
    Command::new(EXE)
        .env("SEATLINE_DATA_DIR", root)
        .arg("authorize")
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn a_mistyped_origin_fails_and_grants_nothing() {
    let root = root();
    let output = authorize(&root, &["my_app", "codex", "http://localhost:5173"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("only https://"));
    assert!(!config::app_path(&root, "my_app").unwrap().exists());
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn provider_default_tools_are_granted_only_with_the_explicit_option() {
    let root = root();
    let plain = authorize(&root, &["my_app", "codex"]);
    assert!(plain.status.success());
    assert!(
        !config::load_grant(&root, "my_app")
            .unwrap()
            .allow_provider_default
    );
    assert!(String::from_utf8_lossy(&plain.stdout).contains("provider-default tools denied"));

    let opted_in = authorize(&root, &["my_app", "codex", "--allow-provider-default"]);
    assert!(opted_in.status.success());
    assert!(
        config::load_grant(&root, "my_app")
            .unwrap()
            .allow_provider_default
    );
    assert!(String::from_utf8_lossy(&opted_in.stdout).contains("provider-default tools allowed"));
    let _ = std::fs::remove_dir_all(root);
}

#[allow(clippy::disallowed_methods)] // Runs the built binary, never provider execution.
fn run(root: &std::path::Path, args: &[&str]) -> (bool, String) {
    let output = Command::new(EXE)
        .env("SEATLINE_DATA_DIR", root)
        .args(args)
        .output()
        .unwrap();
    (
        output.status.success(),
        String::from_utf8(output.stdout).unwrap(),
    )
}

#[test]
fn authorizing_again_says_what_is_no_longer_allowed() {
    let root = root();
    let first = authorize(
        &root,
        &[
            "my_app",
            "codex,claude",
            "https://app.example.com",
            "https://old.example.com",
            "--relay=https://relay.example.com",
            "--allow-provider-default",
        ],
    );
    assert!(first.status.success());
    assert!(!String::from_utf8_lossy(&first.stdout).contains("No longer allowed"));

    let again = authorize(&root, &["my_app", "codex", "https://app.example.com"]);
    let said = String::from_utf8(again.stdout).unwrap();
    assert!(
        said.contains(
            "No longer allowed: claude, https://old.example.com, --relay=https://relay.example.com, --allow-provider-default."
        ),
        "{said}"
    );
    // The same again drops nothing.
    let same = authorize(&root, &["my_app", "codex", "https://app.example.com"]);
    assert!(!String::from_utf8_lossy(&same.stdout).contains("No longer allowed"));
    let _ = std::fs::remove_dir_all(root);
}

/// Stores a linked browser for `app`, as `link` does, without a relay.
fn store_link(root: &std::path::Path, app: &str) -> std::path::PathBuf {
    let token = config::load_grant(root, app).unwrap().token;
    let path = root.join("web").join(format!("{app}.json"));
    let link = serde_json::json!({
        "origin": "https://app.example.com",
        "relay": "https://relay.example.com",
        "id": "a".repeat(64),
        "helper": "SECRET-helper",
        "browser": "SECRET-browser",
        "key": "SECRET-key",
    });
    let stored = serde_json::json!({"token": token, "links": [link]});
    config::write_private(&path, stored.to_string().as_bytes()).unwrap();
    path
}

const WEB_APP: [&str; 4] = [
    "my_app",
    "codex",
    "https://app.example.com",
    "--relay=https://relay.example.com",
];

#[test]
fn list_shows_apps_and_linked_browsers_but_no_secret() {
    let root = root();
    let (ok, empty) = run(&root, &["list"]);
    assert!(ok && empty.contains("No app is authorized."), "{empty}");

    assert!(authorize(&root, &WEB_APP).status.success());
    assert!(authorize(&root, &["other_app", "grok"]).status.success());
    store_link(&root, "my_app");
    std::fs::write(root.join("apps/broken.json"), "{").unwrap();
    let (ok, shown) = run(&root, &["list"]);
    assert!(ok);
    for expected in [
        "my_app\n  providers: codex\n",
        "websites: https://app.example.com",
        "relays: https://relay.example.com",
        "linked browser: https://app.example.com through https://relay.example.com",
        "other_app\n  providers: grok\n",
        "broken\n  cannot be read",
        "Broker: not running",
    ] {
        assert!(shown.contains(expected), "{expected:?} in {shown}");
    }
    let token = config::load_grant(&root, "my_app").unwrap().token;
    assert!(
        !shown.contains("SECRET") && !shown.contains(&token),
        "{shown}"
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn revoking_or_replacing_a_grant_removes_the_keys_of_its_links() {
    let root = root();
    assert!(authorize(&root, &WEB_APP).status.success());
    let stored = store_link(&root, "my_app");
    assert!(run(&root, &["revoke", "my_app"]).0);
    assert!(!stored.exists(), "the key is still on disk");

    // Left by a version that kept them: revoking again clears them, though
    // there is no grant to revoke.
    assert!(authorize(&root, &WEB_APP).status.success());
    let stored = store_link(&root, "my_app");
    std::fs::remove_file(config::app_path(&root, "my_app").unwrap()).unwrap();
    assert!(!run(&root, &["revoke", "my_app"]).0);
    assert!(!stored.exists());

    assert!(authorize(&root, &WEB_APP).status.success());
    let stored = store_link(&root, "my_app");
    let again = authorize(&root, &WEB_APP);
    let said = String::from_utf8(again.stdout).unwrap();
    assert!(said.contains("must be linked again"), "{said}");
    assert!(!stored.exists());
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn asking_for_help_succeeds_and_a_mistyped_command_fails() {
    let root = root();
    for help in ["--help", "-h", "help"] {
        let (ok, shown) = run(&root, &[help]);
        assert!(
            ok && shown.starts_with("usage: seatline-companion"),
            "{help}"
        );
    }
    let (ok, shown) = run(&root, &["autorize"]);
    assert!(!ok && shown.is_empty());
    let _ = std::fs::remove_dir_all(root);
}
