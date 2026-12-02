use std::path::{Path, PathBuf};

use anyhow::Context as _;
use chrono::DateTime;
use collections::HashMap;
use project::WorktreePaths;
use serde::Deserialize;
use workspace::{PathList, WorkspaceId};

use crate::{TerminalId, terminal_thread_metadata_store::TerminalThreadMetadata};

#[derive(Debug, PartialEq)]
pub(crate) struct HerdrSession {
    pub name: String,
    pub metadata: TerminalThreadMetadata,
    pub status: Option<HerdrThreadStatus>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HerdrThreadStatus {
    Idle,
    Working,
    Waiting,
    Done,
    NeedsAttention,
}

#[derive(Deserialize)]
struct DesktopStatus {
    app: Option<String>,
    state: DesktopStatusState,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum DesktopStatusState {
    Idle,
    Working,
    Done,
    Blocked,
    Error,
    #[serde(other)]
    Unknown,
}

#[derive(Deserialize)]
struct DesktopTerminal {
    address: String,
    labels: HashMap<String, String>,
    cwd: PathBuf,
    last_cwd: Option<PathBuf>,
    title: Option<String>,
    name: Option<String>,
    created_ms: i64,
    state: String,
    status: Option<DesktopStatus>,
    turn: Option<u64>,
}

impl DesktopTerminal {
    fn thread_status(&self) -> Option<HerdrThreadStatus> {
        let status = self.status.as_ref()?;
        let state = &status.state;
        match state {
            DesktopStatusState::Idle | DesktopStatusState::Done => {
                if status.app.as_deref() == Some("claude-code") {
                    match self.labels.get("zed.claude_triage").map(String::as_str) {
                        Some("question") => return Some(HerdrThreadStatus::NeedsAttention),
                        Some("wait") => return Some(HerdrThreadStatus::Waiting),
                        _ => {}
                    }
                }
                let seen = self
                    .labels
                    .get("herdr.seen")
                    .and_then(|seen| seen.parse::<u64>().ok())
                    .unwrap_or_default();
                let unseen_turn = self
                    .turn
                    .map_or(matches!(state, DesktopStatusState::Done), |turn| {
                        turn > seen
                    });
                Some(if unseen_turn {
                    HerdrThreadStatus::Done
                } else {
                    HerdrThreadStatus::Idle
                })
            }
            DesktopStatusState::Working => Some(HerdrThreadStatus::Working),
            DesktopStatusState::Blocked | DesktopStatusState::Error => {
                Some(HerdrThreadStatus::NeedsAttention)
            }
            DesktopStatusState::Unknown => None,
        }
    }
}

#[derive(Deserialize)]
struct CoreSnapshot {
    terminals: HashMap<String, DesktopTerminal>,
}

fn core_directory() -> PathBuf {
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| paths::home_dir().join(".local/state"))
        .join("herdr-core/default")
}

fn terminal_address(address: &str) -> anyhow::Result<&str> {
    anyhow::ensure!(address.strip_prefix('t').is_some_and(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_alphanumeric())), "Invalid Herdr Desktop terminal address");
    Ok(address)
}

pub(crate) async fn read_sessions() -> anyhow::Result<HashMap<TerminalId, HerdrSession>> {
    let path = core_directory().join("terminals.json");
    let contents = match std::fs::read(&path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(HashMap::default()),
        Err(error) => return Err(error.into()),
    };
    desktop_sessions(&contents)
}

fn desktop_sessions(contents: &[u8]) -> anyhow::Result<HashMap<TerminalId, HerdrSession>> {
    let snapshot: CoreSnapshot =
        serde_json::from_slice(contents).context("Could not read Herdr Desktop terminals")?;
    let mut sessions = HashMap::default();
    for terminal in snapshot.terminals.into_values() {
        if terminal.state != "live"
            || !terminal.labels.contains_key("herdr.space")
            || terminal.labels.contains_key("zed.closed")
        {
            continue;
        }
        let address = terminal_address(&terminal.address)?;
        let id = terminal
            .labels
            .get("zed.thread")
            .and_then(|id| TerminalId::from_key_string(id).ok())
            .unwrap_or_else(|| TerminalId::from_herdr_name(address));
        let status = terminal.thread_status();
        let directory = terminal
            .last_cwd
            .filter(|path| path.is_absolute())
            .unwrap_or(terminal.cwd);
        let title = terminal
            .title
            .filter(|title| !title.trim().is_empty())
            .or(terminal.name)
            .unwrap_or_else(|| address.to_owned());
        sessions.insert(
            id,
            HerdrSession {
                name: address.to_owned(),
                status,
                metadata: TerminalThreadMetadata {
                    terminal_id: id,
                    title: title.into(),
                    custom_title: None,
                    created_at: DateTime::from_timestamp_millis(terminal.created_ms)
                        .context("Invalid Herdr Desktop terminal creation time")?,
                    worktree_paths: WorktreePaths::from_folder_paths(&PathList::new(&[&directory])),
                    remote_connection: None,
                    working_directory: Some(directory),
                },
            },
        );
    }
    Ok(sessions)
}

async fn desktop_command(program: &str, arguments: &[&str]) -> anyhow::Result<Vec<u8>> {
    let output = util::command::new_command(program)
        .env_remove("HC_SOCKET")
        .env_remove("HC_TERMINAL_ID")
        .env("HC_SESSION", "default")
        .args(arguments)
        .output()
        .await
        .with_context(|| format!("Could not start {program}"))?;
    anyhow::ensure!(
        output.status.success(),
        "{program} failed: {} {}",
        String::from_utf8_lossy(&output.stderr).trim(),
        String::from_utf8_lossy(&output.stdout).trim()
    );
    Ok(output.stdout)
}

pub(crate) async fn close_thread(address: &str) -> anyhow::Result<()> {
    desktop_command(
        "hc",
        &["label", terminal_address(address)?, "zed.closed=true"],
    )
    .await?;
    Ok(())
}

pub(crate) enum HerdrTerminalSource<'a> {
    Existing(&'a str),
    New,
    Restore,
}

pub(crate) async fn attach_program(
    id: TerminalId,
    workspace_id: Option<WorkspaceId>,
    source: HerdrTerminalSource<'_>,
    directory: Option<&Path>,
    environment: &HashMap<String, String>,
) -> anyhow::Result<task::Shell> {
    let address = match source {
        HerdrTerminalSource::Restore => {
            anyhow::bail!(
                "Could not restore Herdr Desktop terminal {id}: the terminal is no longer available"
            )
        }
        HerdrTerminalSource::Existing(existing) => {
            let address = terminal_address(existing)?;
            verify_mcp_address(
                address,
                environment.get("MIZED_MCP_ADRESS").map(String::as_str),
            )
            .await?;
            address.to_owned()
        }
        HerdrTerminalSource::New => {
            create_herdr_terminal(id, workspace_id, directory, environment).await?
        }
    };
    Ok(task::Shell::WithArguments {
        program: "/usr/bin/env".into(),
        args: vec![
            "-u".into(),
            "HC_SOCKET".into(),
            "HC_SESSION=default".into(),
            "hc".into(),
            "attach".into(),
            address,
        ],
        title_override: None,
    })
}

async fn create_herdr_terminal(
    id: TerminalId,
    workspace_id: Option<WorkspaceId>,
    directory: Option<&Path>,
    environment: &HashMap<String, String>,
) -> anyhow::Result<String> {
    let folder = directory.unwrap_or_else(|| paths::home_dir());
    let folder = folder.to_str().with_context(|| {
        format!(
            "Could not create a Herdr Desktop terminal in folder {}",
            folder.display()
        )
    })?;
    let (action, arguments) = herdr_terminal_arguments(folder, environment).await?;
    let reply = desktop_command("herdr-app", &["do", action, &arguments.to_string()]).await?;
    let address = parse_herdr_terminal_address(&reply, action)?;
    label_herdr_terminal(&address, id, workspace_id, environment).await?;
    Ok(address)
}

fn parse_herdr_terminal_address(reply: &[u8], action: &str) -> anyhow::Result<String> {
    let reply: serde_json::Value = serde_json::from_slice(reply)
        .with_context(|| format!("Could not parse Herdr Desktop {action} response"))?;
    let address = reply["terminal"]
        .as_str()
        .with_context(|| format!("Herdr Desktop {action} did not return a terminal address"))?;
    Ok(terminal_address(address)?.to_owned())
}

async fn herdr_terminal_arguments(
    folder: &str,
    environment: &HashMap<String, String>,
) -> anyhow::Result<(&'static str, serde_json::Value)> {
    let layout = desktop_command("herdr-app", &["ls"]).await?;
    build_herdr_terminal_arguments(&layout, folder, environment)
}

fn build_herdr_terminal_arguments(
    layout: &[u8],
    folder: &str,
    environment: &HashMap<String, String>,
) -> anyhow::Result<(&'static str, serde_json::Value)> {
    let layout: serde_json::Value =
        serde_json::from_slice(layout).context("Could not parse Herdr Desktop spaces")?;
    let spaces = layout
        .get("spaces")
        .unwrap_or(&layout)
        .as_array()
        .context("Could not read Herdr Desktop spaces")?;
    let space = spaces
        .iter()
        .find(|space| {
            space["folder"].as_str() == Some(folder)
                && space["machine"].as_str().unwrap_or_default().is_empty()
        })
        .and_then(|space| space["id"].as_str());
    let mut arguments = serde_json::json!({"folder": folder, "focus": false});
    if !environment.is_empty() {
        arguments["argv"] = serde_json::json!(herdr_shell_arguments(environment));
    }
    if let Some(space) = space {
        arguments["space"] = space.into();
        return Ok(("tab.new", arguments));
    }
    Ok(("space.new", arguments))
}

fn herdr_shell_arguments(environment: &HashMap<String, String>) -> Vec<String> {
    let mut argv = vec!["/usr/bin/env".to_owned()];
    argv.extend(
        environment
            .iter()
            .map(|(name, value)| format!("{name}={value}")),
    );
    argv.push(util::shell::get_system_shell());
    argv.push("-l".to_owned());
    argv
}

async fn label_herdr_terminal(
    address: &str,
    id: TerminalId,
    workspace_id: Option<WorkspaceId>,
    environment: &HashMap<String, String>,
) -> anyhow::Result<()> {
    let thread_label = format!("zed.thread={id}");
    let workspace_label = workspace_id.map(|id| format!("zed.workspace_id={}", i64::from(id)));
    let address_label = environment
        .get("MIZED_MCP_ADRESS")
        .map(|address| format!("zed.mcp_address={address}"));
    let mut labels = vec!["label", address, &thread_label];
    labels.extend(workspace_label.as_deref());
    labels.extend(address_label.as_deref());
    desktop_command("hc", &labels).await?;
    Ok(())
}

async fn verify_mcp_address(terminal: &str, mcp_address: Option<&str>) -> anyhow::Result<()> {
    let reply = desktop_command("hc", &["get", terminal, "--json"]).await?;
    let metadata: serde_json::Value = serde_json::from_slice(&reply)
        .with_context(|| format!("Could not parse Herdr terminal {terminal} metadata"))?;
    let address = metadata["labels"]["zed.mcp_address"].as_str();
    verify_terminal_mcp_address(terminal, address, mcp_address)
}

fn verify_terminal_mcp_address(
    terminal: &str,
    address: Option<&str>,
    mcp_address: Option<&str>,
) -> anyhow::Result<()> {
    if let Some(address) = address {
        anyhow::ensure!(
            Some(address) == mcp_address,
            "Herdr terminal {terminal} uses a different miZed MCP address. Open a new terminal."
        );
    } else {
        anyhow::ensure!(
            mcp_address.is_none(),
            "Herdr terminal {terminal} has no verified miZed MCP address. Open a new terminal."
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_accepts_its_mcp_address() {
        let address = "/tmp/mized-address";
        assert!(verify_terminal_mcp_address("t1", Some(address), Some(address)).is_ok());
    }

    #[test]
    fn terminal_rejects_a_different_mcp_address() {
        assert!(
            verify_terminal_mcp_address("t1", Some("/tmp/first"), Some("/tmp/second")).is_err()
        );
    }

    #[test]
    fn unlabelled_terminal_rejects_a_custom_mcp_address() {
        assert!(verify_terminal_mcp_address("t1", None, Some("/tmp/custom")).is_err());
    }

    #[test]
    fn claude_triage_sets_status_after_completion() {
        for (app, state, triage, expected) in [
            (
                "claude-code",
                "done",
                "question",
                HerdrThreadStatus::NeedsAttention,
            ),
            (
                "claude-code",
                "idle",
                "question",
                HerdrThreadStatus::NeedsAttention,
            ),
            (
                "claude-code",
                "working",
                "question",
                HerdrThreadStatus::Working,
            ),
            ("claude-code", "done", "", HerdrThreadStatus::Done),
            ("claude-code", "done", "wait", HerdrThreadStatus::Waiting),
            ("claude-code", "idle", "wait", HerdrThreadStatus::Waiting),
            ("claude-code", "working", "wait", HerdrThreadStatus::Working),
            (
                "claude-code",
                "blocked",
                "wait",
                HerdrThreadStatus::NeedsAttention,
            ),
            ("codex", "done", "question", HerdrThreadStatus::Done),
        ] {
            let terminal: DesktopTerminal = serde_json::from_value(serde_json::json!({
                "address": "t1",
                "cwd": "/repo",
                "created_ms": 0,
                "labels": { "zed.claude_triage": triage },
                "state": "live",
                "status": { "app": app, "state": state },
                "turn": 1,
            }))
            .unwrap();
            assert_eq!(terminal.thread_status(), Some(expected));
        }
    }

    #[test]
    fn herdr_thread_status_follows_unseen_turns() {
        let cases = [
            (Some("idle"), Some(0), "0", Some(HerdrThreadStatus::Idle)),
            (Some("idle"), Some(4), "3", Some(HerdrThreadStatus::Done)),
            (Some("done"), Some(4), "3", Some(HerdrThreadStatus::Done)),
            (Some("done"), Some(4), "4", Some(HerdrThreadStatus::Idle)),
            (Some("done"), None, "0", Some(HerdrThreadStatus::Done)),
            (
                Some("working"),
                Some(4),
                "3",
                Some(HerdrThreadStatus::Working),
            ),
            (
                Some("blocked"),
                Some(4),
                "4",
                Some(HerdrThreadStatus::NeedsAttention),
            ),
            (
                Some("error"),
                Some(4),
                "4",
                Some(HerdrThreadStatus::NeedsAttention),
            ),
            (Some("unknown"), Some(4), "3", None),
            (None, Some(4), "3", None),
        ];
        for (state, turn, seen, expected) in cases {
            let snapshot = serde_json::json!({
                "terminals": {
                    "t1": {
                        "address": "t1",
                        "cwd": "/repo",
                        "created_ms": 0,
                        "labels": { "herdr.space": "space", "herdr.seen": seen },
                        "state": "live",
                        "status": state.map(|state| serde_json::json!({ "state": state })),
                        "turn": turn,
                    }
                }
            });
            let sessions = desktop_sessions(snapshot.to_string().as_bytes()).unwrap();
            assert_eq!(
                sessions[&TerminalId::from_herdr_name("t1")].status,
                expected,
                "{state:?}, {turn:?}, seen {seen}"
            );
        }
    }
}
