//! The daily runner drives Codex per channel, retries only a usage
//! limit hit before any tool ran, gives each channel its policy from
//! config.toml, and sends one report over Matrix.

mod support;

use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use support::*;

/// Codex's stream-json output, scripted by FAKE_MODE and attempt.
const FAKE_CODEX: &str = r#"#!/bin/sh
case "$*" in
  *'mcp_servers.clipy.default_tools_approval_mode="approve"'*) ;;
  *) exit 1 ;;
esac
test -n "$CLIPY_MCP_TOKEN" && test -z "$MATRIX_ACCESS_TOKEN" || exit 1
cat > prompt
n=$(( $(cat attempts 2>/dev/null || echo 0) + 1 ))
echo "$n" > attempts
emit() { printf '%s\n' "$1"; }
limited='{"type":"turn.failed","error":{"message":"You have hit your usage limit."}}'
if [ "$(basename "$PWD")" = observer ]; then
  emit "$limited"
  exit 1
fi
if [ "$FAKE_MODE" = partial ]; then
  emit '{"type":"item.completed","item":{"type":"mcp_tool_call","server":"clipy","tool":"write_notes","status":"completed"}}'
  emit "$limited"
  exit 1
fi
if [ "$n" = 1 ]; then
  emit "$limited"
  exit 1
fi
emit '{"type":"item.completed","item":{"type":"mcp_tool_call","server":"clipy","tool":"read_notes","status":"completed"}}'
emit '{"type":"item.completed","item":{"type":"agent_message","text":"Channel run completed."}}'
emit '{"type":"turn.completed","usage":{"input_tokens":200,"cached_input_tokens":80,"output_tokens":10}}'
"#;

fn daily_run(mode: &str, attempts: &str, succeeds: bool) {
    let runtime = runtime();
    let messages: Arc<Mutex<Vec<Value>>> = Default::default();
    let handler = {
        let messages = messages.clone();
        Arc::new(move |req: Req| {
            if req.path == "/stats" {
                assert_eq!(req.header("authorization"), format!("Bearer {TOKEN}"));
                return Resp::bytes("text/plain", b"Views: **42**".to_vec());
            }
            if req.method == "PUT"
                && req
                    .path
                    .starts_with("/_matrix/client/v3/rooms/%21test%3Alocal/send/m.room.message/")
            {
                messages.lock().unwrap().push(req.json());
                return Resp::json(json!({"event_id": "$test-report"}));
            }
            Resp::status(404, json!({}))
        })
    };
    let providers = providers(&runtime, handler);
    let root = Root::new(CONFIG);
    root.tool("codex", &FAKE_CODEX.replace("$FAKE_MODE", mode));
    let work = root.path().join("work");
    let output = command(&root, None, &["agent", "talks"])
        .env("CLIPY_SERVER", providers.url())
        .env("CLIPY_AGENT_WORK_DIR", &work)
        .env("CLIPY_QUOTA_RETRY_SECONDS", "0")
        .env("MATRIX_HOMESERVER", providers.url())
        .env("MATRIX_ACCESS_TOKEN", "fake")
        .env("MATRIX_ROOM", "!test:local")
        .output()
        .unwrap();
    let log = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.status.success(), succeeds, "{log}");
    assert_eq!(
        std::fs::read_to_string(work.join("talks/attempts"))
            .unwrap()
            .trim(),
        attempts,
        "{log}"
    );
    let prompt = std::fs::read_to_string(work.join("talks/prompt")).unwrap();
    assert!(
        prompt.contains("Channel:\nGoal: watch hours. Speaker: always Example Speaker."),
        "{prompt}"
    );
    let messages = messages.lock().unwrap();
    assert_eq!(messages.len(), 1, "{log}");
    let body = messages[0]["body"].as_str().unwrap();
    assert!(body.starts_with("Views: **42**"), "{body}");
    assert!(
        body.contains("Owner actions: could not be checked automatically"),
        "{body}"
    );
    assert!(
        messages[0]["formatted_body"]
            .as_str()
            .unwrap()
            .contains("<strong>42</strong>")
    );
    if succeeds {
        assert!(
            body.contains("talks: Run: ")
                && body.contains("200 input tokens · 10 output tokens · 1 tool call"),
            "{body}"
        );
    } else {
        assert!(log.contains("mcp: clipy/write_notes (completed)"), "{log}");
    }
}

#[test]
fn usage_limit_before_tools_is_retried() {
    daily_run("recover", "2", true);
}

#[test]
fn usage_limit_after_tools_is_reported_not_retried() {
    daily_run("partial", "1", false);
}
