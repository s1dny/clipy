//! The daily unattended runs: for each channel, one Codex session
//! driving that channel's MCP endpoint; then an observer session that reads
//! them all and writes the owner's actions, sent over Matrix as one message
//! under the stats header from the server. The channels' sessions run side
//! by side; one failing does not stop the rest.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

struct Settings {
    server: String,
    token: String,
    work: PathBuf,
    prompts: PathBuf,
    config: crate::config::Config,
    model: String,
    effort: Option<String>,
    retry: Duration,
    note: Option<String>,
}

impl Settings {
    fn from_env(home: &Path) -> Result<Self> {
        let env = |key: &str| std::env::var(key).ok().filter(|v| !v.is_empty());
        Ok(Self {
            server: env("CLIPY_SERVER").unwrap_or_else(|| "http://127.0.0.1:8000".into()),
            token: env("CLIPY_MCP_TOKEN").context("CLIPY_MCP_TOKEN is not set")?,
            work: env("CLIPY_AGENT_WORK_DIR")
                .map_or_else(|| PathBuf::from("/tmp/agent"), PathBuf::from),
            prompts: home.join("agent"),
            config: crate::config::Config::load(
                &env("CLIPY_CONFIG").map_or_else(|| home.join("config.toml"), PathBuf::from),
            )?,
            model: model(),
            effort: env("CLIPY_EFFORT"),
            retry: Duration::from_secs(
                env("CLIPY_QUOTA_RETRY_SECONDS")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(900),
            ),
            note: env("CLIPY_AGENT_NOTE"),
        })
    }
}

/// What one Codex session did.
#[derive(Default)]
struct Run {
    log: Vec<String>,
    used_tools: bool,
    clipy_calls: usize,
    message: String,
    error: Option<String>,
    usage: Option<Value>,
    seconds: u64,
}

impl Run {
    fn complete(&self) -> bool {
        self.usage.is_some() && self.error.is_none() && !self.message.trim().is_empty()
    }
    fn succeeded(&self) -> bool {
        self.clipy_calls > 0 && self.complete()
    }

    fn retryable(&self) -> bool {
        !self.used_tools
            && self.error.as_ref().is_some_and(|message| {
                let text = message.to_lowercase();
                text.contains("usage limit")
                    || text.contains("429")
                    || text.contains("hit your limit")
            })
    }

    fn final_message(&self) -> String {
        if self.complete() {
            self.message.clone()
        } else {
            format!(
                "Run failed: {}",
                self.error
                    .as_deref()
                    .unwrap_or("Codex produced no final message.")
            )
        }
    }

    fn footer(&self, with_calls: bool) -> String {
        let count = |key: &str| {
            self.usage
                .as_ref()
                .and_then(|u| u[key].as_i64())
                .unwrap_or(0)
        };
        // Codex counts cached tokens in input_tokens.
        let input = count("input_tokens");
        let (minutes, seconds) = (self.seconds / 60, self.seconds % 60);
        let duration = if minutes > 0 {
            format!("{minutes}m {seconds:02}s")
        } else {
            format!("{seconds}s")
        };
        let mut footer = format!(
            "Run: {duration} · {} input tokens · {} output tokens",
            crate::app::thousands(input),
            crate::app::thousands(count("output_tokens"))
        );
        if with_calls {
            let n = self.clipy_calls;
            footer += &format!(" · {n} tool call{}", if n == 1 { "" } else { "s" });
        }
        footer
    }
}

pub(crate) fn model() -> String {
    std::env::var("CLIPY_MODEL")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "gpt-6.3-astra".into())
}

/// The only writable capabilities are the tools explicitly supplied for this run.
pub(crate) fn codex(work: &Path, model: &str) -> tokio::process::Command {
    let mut command = tokio::process::Command::new("codex");
    command
        .current_dir(work)
        .args([
            "exec",
            "--json",
            "--ephemeral",
            "--skip-git-repo-check",
            "--ignore-user-config",
            "--sandbox",
            "read-only",
            "--disable",
            "shell_tool",
            "--disable",
            "unified_exec",
            "--disable",
            "multi_agent",
            "--model",
            model,
            "-c",
            "approval_policy=\"never\"",
            "-c",
            "forced_login_method=\"chatgpt\"",
        ])
        .env_clear();
    for key in [
        "HOME",
        "PATH",
        "CODEX_HOME",
        "TMPDIR",
        "SSL_CERT_FILE",
        "NIX_SSL_CERT_FILE",
        "LANG",
    ] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true);
    command
}

/// One headless Codex session with a single MCP server named clipy.
/// Its console lines carry `name`, since channels run side by side.
async fn session(
    settings: &Settings,
    name: &str,
    work: &Path,
    endpoint: &str,
    prompt: &str,
) -> Result<Run> {
    tokio::fs::create_dir_all(work).await?;
    let mut command = codex(work, &settings.model);
    let url = serde_json::to_string(&format!("{}{endpoint}", settings.server))?;
    command
        .args([
            "--disable",
            "image_generation",
            "-c",
            &format!("mcp_servers.clipy.url={url}"),
            "-c",
            "mcp_servers.clipy.bearer_token_env_var=\"CLIPY_MCP_TOKEN\"",
            "-c",
            "mcp_servers.clipy.required=true",
            // This channel's authenticated endpoint is the unattended runner's
            // only MCP server. Codex otherwise rejects writes in exec mode.
            "-c",
            "mcp_servers.clipy.default_tools_approval_mode=\"approve\"",
            "-c",
            "mcp_servers.clipy.tool_timeout_sec=1024",
            "-c",
            "tool_output_token_limit=65536",
            "-c",
            "web_search=\"live\"",
        ])
        .env("CLIPY_MCP_TOKEN", &settings.token);
    if let Some(effort) = &settings.effort {
        command.args([
            "-c",
            &format!("model_reasoning_effort={}", serde_json::to_string(effort)?),
        ]);
    }
    let mut child = command.arg("-").spawn().context("could not start codex")?;
    let mut stdin = child.stdin.take().context("stdin")?;
    stdin.write_all(prompt.as_bytes()).await?;
    drop(stdin);
    let mut events = tokio::fs::File::create(work.join("events.jsonl")).await?;
    let mut lines = BufReader::new(child.stdout.take().context("stdout")?).lines();
    let mut run = Run::default();

    let say = |run: &mut Run, line: String| {
        println!("[{name}] {line}");
        run.log.push(line);
    };
    while let Some(line) = lines.next_line().await? {
        events.write_all(format!("{line}\n").as_bytes()).await?;
        let Ok(event) = serde_json::from_str::<Value>(&line) else {
            say(&mut run, line);
            continue;
        };
        let item = &event["item"];
        match event["type"].as_str() {
            Some("item.started" | "item.completed") => {
                match item["type"].as_str() {
                    Some("agent_message") if event["type"] == "item.completed" => {
                        run.message = item["text"].as_str().unwrap_or_default().to_owned();
                    }
                    Some("agent_message" | "reasoning") => (),
                    _ => run.used_tools = true,
                }
                if event["type"] == "item.completed"
                    && item["type"] == "mcp_tool_call"
                    && item["server"] == "clipy"
                {
                    let tool = item["tool"].as_str().unwrap_or_default();
                    let ok = item["status"] == "completed"
                        && item["error"].is_null()
                        && item["result"]["isError"] != true
                        && item["result"]["is_error"] != true;
                    run.clipy_calls += usize::from(ok);
                    say(
                        &mut run,
                        format!(
                            "mcp: clipy/{tool} ({})",
                            if ok { "completed" } else { "failed" }
                        ),
                    );
                }
            }
            Some("turn.completed") => {
                run.usage = Some(event["usage"].clone());
                run.error = None;
            }
            Some("turn.failed" | "error") => {
                let message = event["error"]["message"]
                    .as_str()
                    .or_else(|| event["message"].as_str())
                    .unwrap_or("Codex failed");
                run.error = Some(message.into());
                say(&mut run, format!("error: {message}"));
            }
            _ => {}
        }
    }
    let status = child.wait().await?;
    if !status.success() && run.error.is_none() {
        run.error = Some(format!("codex exited with {status}"));
    }
    Ok(run)
}

async fn run_channel(settings: &Settings, channel: &str) -> Result<Run> {
    let mut prompt = std::fs::read_to_string(settings.prompts.join("prompt.md"))?;
    prompt += &settings
        .config
        .channel(channel, &Default::default())?
        .policy;
    if let Some(note) = &settings.note {
        prompt += &format!(
            "\nOne-off instruction from the owner for this run (it overrides the rules above where they conflict):\n{note}\n"
        );
    }
    let started = Instant::now();
    let mut attempt = 1;
    loop {
        let mut run = session(
            settings,
            channel,
            &settings.work.join(channel),
            &format!("/mcp/{channel}"),
            &prompt,
        )
        .await?;
        if attempt >= 3 || !run.retryable() {
            run.seconds = started.elapsed().as_secs();
            return Ok(run);
        }
        println!(
            "[{channel}] Codex usage limit before any tools ran; retrying in {} minutes (attempt {}/3).",
            settings.retry.as_secs() / 60,
            attempt + 1
        );
        tokio::time::sleep(settings.retry).await;
        attempt += 1;
    }
}

fn summary(channel: &str, run: &Run) -> String {
    let log: String = run.log.iter().map(|line| format!("    {line}\n")).collect();
    let mut footer = run.footer(true);
    if !run.succeeded() {
        footer += "\nThis run failed.";
    }
    format!(
        "### {channel}\n\nLog:\n{log}\nFinal message:\n{}\n\n{footer}\n",
        run.final_message()
    )
}

pub async fn run(home: &Path, channels: &[String]) -> Result<bool> {
    let settings = Settings::from_env(home)?;
    let http = crate::app::http_client(Duration::from_secs(300))?;
    // Channels are independent, so their agents run side by side; the
    // server still renders one source at a time.
    let runs = futures::future::join_all(channels.iter().map(|channel| {
        let settings = &settings;
        async move {
            let run = match run_channel(settings, channel).await {
                Ok(run) => run,
                Err(error) => Run {
                    log: vec![format!("error: {error:#}")],
                    ..Default::default()
                },
            };
            println!("[{channel}] {}", run.footer(true));
            (channel.clone(), run)
        }
    }))
    .await;

    // The server builds the stats header, since only it holds the analytics.
    let stats = async {
        let response = http
            .get(format!("{}/stats", settings.server))
            .bearer_auth(&settings.token)
            .send()
            .await?;
        Ok::<_, anyhow::Error>(response.error_for_status()?.text().await?)
    }
    .await
    .unwrap_or_else(|_| "(The stats header is unavailable: the server did not answer.)".into());
    let mut prompt = std::fs::read_to_string(settings.prompts.join("observer.md"))?;
    prompt += &format!("{stats}\n\nRuns:\n\n");
    for (channel, run) in &runs {
        prompt += &format!("{}\n", summary(channel, run));
    }
    let started = Instant::now();
    let mut observer = session(
        &settings,
        "observer",
        &settings.work.join("observer"),
        "/observer",
        &prompt,
    )
    .await
    .unwrap_or_else(|error| Run {
        log: vec![format!("error: {error:#}")],
        ..Default::default()
    });
    observer.seconds = started.elapsed().as_secs();
    let actions = if observer.complete() {
        observer.final_message()
    } else {
        "Owner actions: could not be checked automatically (report generation failed).".into()
    };
    let mut report = format!("{stats}\n\n---\n\n{actions}\n\n---\n");
    for (channel, run) in &runs {
        report += &format!("{channel}: {}  \n", run.footer(true));
    }
    report += &format!("observer: {}", observer.footer(false));
    println!("{report}");
    std::fs::create_dir_all(&settings.work)?;
    std::fs::write(settings.work.join("report.md"), &report)?;
    // A Matrix outage never fails the run.
    if std::env::var("MATRIX_ACCESS_TOKEN").is_ok_and(|t| !t.is_empty())
        && let Err(error) = crate::matrix::send(&http, &report).await
    {
        eprintln!("clipy: Matrix report failed: {error:#}");
    }
    Ok(runs.iter().all(|(_, run)| run.succeeded()))
}
