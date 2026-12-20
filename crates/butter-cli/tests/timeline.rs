mod common;

use common::TestRepo;
use serde_json::{Value, json};

fn claude(repo: &TestRepo, payload: Value) {
    let (ok, stderr) = repo.hook(&["claude-code"], &payload.to_string());
    assert!(ok && stderr.is_empty(), "{stderr}");
}

fn timeline(repo: &TestRepo) -> Vec<Value> {
    let output = repo.butter(&["timeline", "--json"]);
    serde_json::from_str::<Value>(&output)
        .unwrap()
        .as_array()
        .unwrap()
        .clone()
}

#[test]
fn records_a_claude_code_session() {
    let repo = TestRepo::new();
    let cwd = repo.root.to_str().unwrap();
    let common = |event: &str| json!({"session_id": "ses_1", "cwd": cwd, "hook_event_name": event});

    repo.write("notes.txt", "written by hand before the prompt");
    let mut prompt = common("UserPromptSubmit");
    prompt["prompt"] = json!("Add a greeting");
    claude(&repo, prompt);

    repo.write("hello.txt", "hello");
    let mut tool = common("PostToolUse");
    tool["tool_name"] = json!("Write");
    tool["tool_input"] = json!({"file_path": "hello.txt", "content": "hello"});
    tool["tool_response"] = json!({"secret": "tool output is never recorded"});
    claude(&repo, tool);

    let mut stop = common("Stop");
    stop["last_assistant_message"] = json!("I added hello.txt.");
    claude(&repo, stop);

    // Events butter doesn't record are ignored.
    claude(&repo, common("Notification"));

    let events = timeline(&repo);
    let kinds: Vec<&str> = events.iter().map(|e| e["kind"].as_str().unwrap()).collect();
    assert_eq!(
        kinds,
        ["edit", "marker", "prompt", "tool", "edit", "reply"],
        "{events:#?}"
    );

    assert_eq!(events[0]["actor"]["type"], "person");
    assert_eq!(events[0]["files"][0]["path"], "notes.txt");
    assert_eq!(events[2]["text"], "Add a greeting");
    assert_eq!(events[2]["actor"]["name"], "Test User");
    assert_eq!(events[3]["tool"], "Write");
    assert_eq!(events[3]["actor"]["harness"], "claude-code");
    assert_eq!(events[3]["actor"]["session"], "ses_1");
    assert_eq!(events[4]["actor"]["type"], "agent");
    assert_eq!(events[4]["files"][0]["path"], "hello.txt");
    assert_eq!(events[5]["text"], "I added hello.txt.");
    let all = serde_json::to_string(&events).unwrap();
    assert!(!all.contains("never recorded"), "tool output leaked: {all}");

    let text = repo.butter(&["timeline"]);
    assert!(
        text.contains("Person: Test User <test@example.com>"),
        "{text}"
    );
    assert!(text.contains("Agent:  claude-code, ses_1"), "{text}");
    assert!(text.contains("── turn ──"), "{text}");
    assert!(text.contains("tool: Write {"), "{text}");
    assert!(text.contains("edit: A hello.txt"), "{text}");
}

#[test]
fn records_butter_events_from_plugins() {
    let repo = TestRepo::new();
    repo.butter(&[
        "workspace",
        "add",
        "agent1",
        "--agent",
        "Builder",
        "--model",
        "gpt-6",
    ]);
    let path = repo.butter(&["w", "path", "agent1"]);
    let cwd = path.trim_end();

    let send = |payload: Value| {
        let (ok, stderr) = repo.hook(&["event"], &payload.to_string());
        assert!(ok && stderr.is_empty(), "{stderr}");
    };
    send(
        json!({"event": "prompt", "text": "Refactor", "harness": "opencode", "session": "s9", "cwd": cwd}),
    );
    std::fs::write(format!("{cwd}/lib.rs"), "fn main() {}").unwrap();
    send(
        json!({"event": "tool", "tool": "edit", "input": {"path": "lib.rs"}, "harness": "opencode", "cwd": cwd}),
    );
    send(json!({"event": "reply", "text": "Done", "harness": "opencode", "cwd": cwd}));

    let output = repo.butter(&["-R", cwd, "timeline", "--json"]);
    let events: Vec<Value> = serde_json::from_str(&output).unwrap();
    let kinds: Vec<&str> = events.iter().map(|e| e["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["marker", "prompt", "tool", "edit", "reply"]);
    // The workspace's recorded agent fills in what the plugin didn't send.
    assert_eq!(events[2]["actor"]["name"], "Builder");
    assert_eq!(events[2]["actor"]["model"], "gpt-6");
    assert_eq!(events[2]["actor"]["harness"], "opencode");
    assert_eq!(events[2]["input"], "{\"path\":\"lib.rs\"}");

    // The default workspace's timeline is untouched.
    assert!(timeline(&repo).is_empty());
}

#[test]
fn hooks_never_fail_the_agent() {
    let repo = TestRepo::empty();
    let outside = json!({"cwd": repo.root.to_str().unwrap(), "hook_event_name": "Stop"});
    let (ok, stderr) = repo.hook(&["claude-code"], &outside.to_string());
    assert!(ok && stderr.is_empty(), "{stderr}");

    let repo = TestRepo::new();
    let (ok, stderr) = repo.hook(&["claude-code"], "not json");
    assert!(ok);
    assert!(stderr.contains("isn't JSON"), "{stderr}");
    let (ok, stderr) = repo.hook(&["event"], &json!({"event": "dance"}).to_string());
    assert!(ok);
    assert!(stderr.contains("unknown event"), "{stderr}");
}

#[test]
fn notes_and_marks_go_in_the_timeline() {
    let repo = TestRepo::new();
    repo.butter(&["mark", "step one"]);
    repo.write("a.txt", "a");
    repo.butter(&["note", "Wrote a"]);
    let events = timeline(&repo);
    let kinds: Vec<&str> = events.iter().map(|e| e["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["marker", "edit", "summary"]);
    assert_eq!(events[2]["text"], "Wrote a");

    let text = repo.butter(&["timeline"]);
    assert!(text.contains("── step one ──"), "{text}");
}

#[test]
fn setup_prints_instructions_for_each_harness() {
    let repo = TestRepo::new();
    for (harness, needle) in [
        ("claude-code", "\"args\": [\"hook\", \"claude-code\"]"),
        ("codex", "butter hook codex"),
        ("opencode", "Plugin.define"),
        ("pi", "pi.on(\"agent_end\""),
    ] {
        let output = repo.butter(&["hook", "setup", harness]);
        assert!(output.contains(needle), "{harness}: {output}");
    }
}

#[test]
fn agent_events_dont_get_in_the_way_of_undo() {
    let repo = TestRepo::new();
    repo.butter(&["describe", "-m", "Mine"]);
    let stop = json!({
        "cwd": repo.root.to_str().unwrap(),
        "hook_event_name": "Stop",
        "last_assistant_message": "Finished."
    });
    claude(&repo, stop);

    let output = repo.butter(&["undo"]);
    assert!(output.contains("describe commit"), "{output}");
    assert!(!repo.butter(&["log"]).contains("Mine"));
    // The timeline still shows what the agent said.
    let kinds: Vec<String> = timeline(&repo)
        .iter()
        .map(|e| e["kind"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(kinds, ["reply"]);
}

fn tool_events(repo: &TestRepo) -> Vec<Value> {
    timeline(repo)
        .into_iter()
        .filter(|event| event["kind"] == "tool")
        .collect()
}

#[test]
fn edit_tools_record_paths_but_never_file_contents() {
    let repo = TestRepo::new();
    repo.write(".butterignore", ".env\n");
    let cwd = repo.root.to_str().unwrap();
    repo.write(".env", "SECRET=abc");
    claude(
        &repo,
        json!({
            "cwd": cwd, "hook_event_name": "PostToolUse", "tool_name": "Write",
            "tool_input": {"file_path": ".env", "content": "SECRET=abc"}
        }),
    );
    claude(
        &repo,
        json!({
            "cwd": cwd, "hook_event_name": "PostToolUse", "tool_name": "MultiEdit",
            "tool_input": {"file_path": "a.rs", "edits": [{"old_string": "TOKEN=1", "new_string": "TOKEN=2"}]}
        }),
    );
    let patch = "*** Begin Patch\n*** Add File: new.rs\n+API_KEY=xyz\n*** Update File: old.rs\n*** End Patch";
    let (ok, stderr) = repo.hook(
        &["codex"],
        &json!({
            "cwd": cwd, "hook_event_name": "PostToolUse", "tool_name": "apply_patch",
            "tool_input": {"command": patch}
        })
        .to_string(),
    );
    assert!(ok && stderr.is_empty(), "{stderr}");

    let tools = tool_events(&repo);
    let all = serde_json::to_string(&tools).unwrap();
    for secret in ["SECRET=abc", "TOKEN=", "API_KEY"] {
        assert!(!all.contains(secret), "{secret} leaked: {all}");
    }
    let write: Value = serde_json::from_str(tools[0]["input"].as_str().unwrap()).unwrap();
    assert_eq!(write, json!({"file_path": ".env", "content": "<10 bytes>"}));
    let patch_input: Value = serde_json::from_str(tools[2]["input"].as_str().unwrap()).unwrap();
    assert_eq!(
        patch_input["files"],
        json!([{"action": "add", "path": "new.rs"}, {"action": "update", "path": "old.rs"}])
    );
}

#[test]
fn long_tool_input_stays_valid_json() {
    let repo = TestRepo::new();
    let command = "x".repeat(50_000);
    claude(
        &repo,
        json!({
            "cwd": repo.root.to_str().unwrap(), "hook_event_name": "PostToolUse",
            "tool_name": "Bash", "tool_input": {"command": command, "description": "build"},
            "tool_response": {"stdout": "y".repeat(20_000_000)}
        }),
    );
    let tools = tool_events(&repo);
    let input: Value = serde_json::from_str(tools[0]["input"].as_str().unwrap()).unwrap();
    assert_eq!(input["description"], "build");
    assert!(input["command"].as_str().unwrap().len() <= 2048);
}

#[test]
#[cfg(unix)]
fn a_timeline_failure_never_fails_the_command() {
    use std::os::unix::fs::PermissionsExt;

    let repo = TestRepo::new();
    let timelines = repo.root.join(".butter/timelines");
    std::fs::create_dir(&timelines).unwrap();
    std::fs::set_permissions(&timelines, std::fs::Permissions::from_mode(0o500)).unwrap();

    repo.write("file", "x");
    let output = repo.command(&["status"]).output().unwrap();
    std::fs::set_permissions(&timelines, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("couldn't update the timeline"), "{stderr}");
    // The snapshot was recorded even though its timeline entry wasn't.
    assert_eq!(repo.butter(&["diff", "--summary"]), "A file\n");
}

#[test]
fn contents_are_stripped_from_tools_butter_doesnt_know() {
    let repo = TestRepo::new();
    let cwd = repo.root.to_str().unwrap();
    for (tool, input) in [
        ("write_file", json!({"path": "a", "content": "SECRET=1"})),
        (
            "str_replace_based_edit_tool",
            json!({"path": "a", "old_str": "x", "new_str": "SECRET=2"}),
        ),
        (
            "Update",
            json!({"file_path": "a", "new_string": "SECRET=3"}),
        ),
    ] {
        claude(
            &repo,
            json!({"cwd": cwd, "hook_event_name": "PostToolUse", "tool_name": tool, "tool_input": input}),
        );
    }
    let send = json!({
        "event": "tool", "tool": "apply_patch", "harness": "opencode", "cwd": cwd,
        "input": {"patchText": "*** Begin Patch\n*** Update File: b.rs\n+SECRET=4\n*** End Patch"}
    });
    let (ok, stderr) = repo.hook(&["event"], &send.to_string());
    assert!(ok && stderr.is_empty(), "{stderr}");

    let tools = tool_events(&repo);
    let all = serde_json::to_string(&tools).unwrap();
    assert!(!all.contains("SECRET"), "{all}");
    let patch: Value = serde_json::from_str(tools[3]["input"].as_str().unwrap()).unwrap();
    assert_eq!(
        patch["files"],
        json!([{"action": "update", "path": "b.rs"}])
    );
}

#[test]
fn large_tool_input_always_fits_as_valid_json() {
    let repo = TestRepo::new();
    let todos: Vec<Value> = (0..20)
        .map(|index| json!({"content": format!("{index}"), "activeForm": "y".repeat(1500)}))
        .collect();
    claude(
        &repo,
        json!({
            "cwd": repo.root.to_str().unwrap(), "hook_event_name": "PostToolUse",
            "tool_name": "TodoWrite", "tool_input": {"todos": todos},
            "session_id": "s".repeat(2_000_000)
        }),
    );
    let tools = tool_events(&repo);
    assert_eq!(tools.len(), 1, "the event was recorded");
    let input = tools[0]["input"].as_str().unwrap();
    assert!(input.len() <= 16 * 1024, "{}", input.len());
    let parsed: Value = serde_json::from_str(input).unwrap();
    assert!(parsed["todos"].is_array());
    assert!(tools[0]["actor"]["session"].as_str().unwrap().len() <= 256);

    // A later event still records, so the journal wasn't damaged.
    claude(
        &repo,
        json!({"cwd": repo.root.to_str().unwrap(), "hook_event_name": "Stop", "last_assistant_message": "ok"}),
    );
    assert_eq!(timeline(&repo).len(), 2);
}

#[test]
fn secrets_in_prompts_and_tool_input_are_shown_redacted() {
    let repo = TestRepo::new();
    let cwd = repo.root.to_str().unwrap();
    let token = "ghp_8xZq2Lm4Rt7Vw1Ny5Kb9Pc3Hd6Fj0Sg2Ue4A";
    claude(
        &repo,
        json!({"cwd": cwd, "hook_event_name": "UserPromptSubmit", "prompt": format!("use {token} please")}),
    );
    claude(
        &repo,
        json!({
            "cwd": cwd, "hook_event_name": "PostToolUse", "tool_name": "Bash",
            "tool_input": {"command": format!("curl -H 'Authorization: token {token}' https://api.github.com")}
        }),
    );

    let human = repo.butter(&["timeline"]);
    assert!(!human.contains(token), "{human}");
    assert!(
        human.contains("use [auto-redacted: github-pat] please"),
        "{human}"
    );
    let events = timeline(&repo);
    let all = serde_json::to_string(&events).unwrap();
    assert!(!all.contains(token), "{all}");
    let prompt = events
        .iter()
        .find(|event| event["kind"] == "prompt")
        .unwrap();
    assert_eq!(prompt["redacted"], json!(["github-pat"]));
    let tool = events.iter().find(|event| event["kind"] == "tool").unwrap();
    assert!(
        tool["input"].as_str().unwrap().contains("[auto-redacted: "),
        "{tool}"
    );
}

#[test]
fn secrets_in_shell_commands_and_cut_input_are_never_shown() {
    let repo = TestRepo::new();
    let cwd = repo.root.to_str().unwrap();
    let bearer = ["xq7Lm2Rt9Vw4Ny8Kb3Pc6", "Hd1Fj5Sg0Ue2AzQwErT"].concat();
    claude(
        &repo,
        json!({
            "cwd": cwd, "hook_event_name": "PostToolUse", "tool_name": "Bash",
            "tool_input": {"command": format!("curl -H \"Authorization: Bearer {bearer}\" https://example.com")}
        }),
    );
    // A secret recognized by its key, in input large enough to be cut.
    let api_key = "8xZq2Lm4Rt7Vw1Ny5Kb9Pc3Hd6Fj0Sg2Ue4A";
    claude(
        &repo,
        json!({
            "cwd": cwd, "hook_event_name": "PostToolUse", "tool_name": "Deploy",
            "tool_input": {
                "env": {"API_KEY": format!("{}{api_key}", "p".repeat(2030))},
                "notes": "n".repeat(30_000)
            }
        }),
    );

    let human = repo.butter(&["timeline"]);
    let json = serde_json::to_string(&timeline(&repo)).unwrap();
    for shown in [&human, &json] {
        assert!(!shown.contains(&bearer[..12]), "{shown}");
        assert!(!shown.contains(&api_key[..12]), "{shown}");
    }
}

#[test]
fn project_rules_add_redactions_but_cant_remove_them() {
    let repo = TestRepo::new();
    repo.write(
        ".butter.toml",
        "[[secrets.rules]]\nid = \"acme-token\"\nregex = 'acme_[a-z0-9]{12}'\nkeywords = [\"acme_\"]\n\n\
         [secrets]\ndisabled = [\"github-pat\"]\n",
    );
    let token = ["ghp_8xZq2Lm4Rt7Vw1Ny5K", "b9Pc3Hd6Fj0Sg2Ue4A"].concat();
    claude(
        &repo,
        json!({
            "cwd": repo.root.to_str().unwrap(), "hook_event_name": "UserPromptSubmit",
            "prompt": format!("use acme_a1b2c3d4e5f6 and {token}")
        }),
    );
    let human = repo.butter(&["timeline"]);
    assert!(
        human.contains("[auto-redacted: project:acme-token]"),
        "{human}"
    );
    assert!(human.contains("[auto-redacted: github-pat]"), "{human}");
}

#[test]
fn a_secret_whole_after_a_cut_that_took_what_identified_it_is_never_shown() {
    let repo = TestRepo::new();
    // Found only with the `;` after it.
    repo.write(
        ".butter.toml",
        "[[secrets.rules]]\nid = \"tail-token\"\nregex = 'tok=([a-z0-9]{24});'\nsecretGroup = 1\nkeywords = [\"tok=\"]\n",
    );
    let secret = "a1b2c3d4e5f6g7h8i9j0k1l2";
    let marker = "… (truncated)";
    // Each cut lands right after the secret, before its `;`.
    let ending_at = |cut: usize| {
        let end = cut - marker.len();
        format!(
            "{}tok={secret};{}",
            "x".repeat(end - 4 - secret.len()),
            "y".repeat(100)
        )
    };
    let cwd = repo.root.to_str().unwrap();
    claude(
        &repo,
        json!({"cwd": cwd, "hook_event_name": "UserPromptSubmit", "prompt": ending_at(64 * 1024)}),
    );
    claude(
        &repo,
        json!({
            "cwd": cwd, "hook_event_name": "PostToolUse", "tool_name": "Deploy",
            "tool_input": {"command": ending_at(2048), "notes": "n".repeat(30_000)}
        }),
    );

    let human = repo.butter(&["timeline"]);
    let json = serde_json::to_string(&timeline(&repo)).unwrap();
    for shown in [&human, &json] {
        assert!(
            !shown.contains(&secret[..12]),
            "{}",
            &shown[..shown.len().min(400)]
        );
    }
    // The human view shortens long text; in full, both are redacted.
    assert_eq!(
        json.matches("[auto-redacted: project:tail-token]").count(),
        2,
        "{json}"
    );
}

#[test]
fn diff_shows_each_edit_with_secrets_redacted() {
    let repo = TestRepo::new();
    let cwd = repo.root.to_str().unwrap();
    let token = "ghp_8xZq2Lm4Rt7Vw1Ny5Kb9Pc3Hd6Fj0Sg2Ue4A";
    let tool = |path: &str| {
        json!({
            "cwd": cwd, "hook_event_name": "PostToolUse", "tool_name": "Write",
            "tool_input": {"file_path": path}
        })
    };
    claude(
        &repo,
        json!({"cwd": cwd, "hook_event_name": "UserPromptSubmit", "prompt": "Add a greeting"}),
    );
    repo.write("hello.txt", "hello\n");
    repo.write("token.txt", &format!("{token}\n"));
    claude(&repo, tool("hello.txt"));
    // The agent changes its greeting and deletes the token: the commit never
    // has it, but the first edit does.
    repo.write("hello.txt", "hello, world\n");
    std::fs::remove_file(repo.root.join("token.txt")).unwrap();
    claude(&repo, tool("hello.txt"));

    let plain = repo.butter(&["timeline"]);
    assert!(!plain.contains("+hello"), "{plain}");

    let diff = repo.butter(&["timeline", "--diff"]);
    assert!(!diff.contains(token), "{diff}");
    assert!(diff.contains("    +[auto-redacted: github-pat]"), "{diff}");
    assert!(diff.contains("    +hello\n"), "{diff}");
    assert!(diff.contains("    -hello\n    +hello, world\n"), "{diff}");
}
